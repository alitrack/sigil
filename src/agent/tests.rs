//! Unit tests for the agent loop: SSE parsing, tool-call extraction.

use crate::llm::openai::{parse_stream, parse_tool_calls};

#[cfg(test)]
mod parser_tests {
    use super::*;
    use futures_util::StreamExt;

    #[tokio::test]
    async fn parses_sse_chunks() {
        let sse = "\
data: {\"choices\":[{\"delta\":{\"content\":\"Hello\"},\"finish_reason\":null}]}

data: {\"choices\":[{\"delta\":{\"content\":\" world\"},\"finish_reason\":null}]}

data: {\"choices\":[{\"delta\":{\"content\":\"\"},\"finish_reason\":\"stop\"}]}

data: [DONE]
";
        let mut stream = parse_stream(sse.as_bytes().to_vec());
        let mut text = String::new();
        let mut tool_calls_requested = false;
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.expect("no parse error");
            if !chunk.thinking {
                text.push_str(&chunk.delta);
            }
            tool_calls_requested |= chunk.tool_calls_requested;
            if chunk.done {
                break;
            }
        }
        assert_eq!(text, "Hello world");
        assert!(!tool_calls_requested);
    }

    #[tokio::test]
    async fn parses_reasoning_content_as_thinking() {
        let sse = "\
data: {\"choices\":[{\"delta\":{\"reasoning_content\":\"think hard\"},\"finish_reason\":null}]}

data: {\"choices\":[{\"delta\":{\"content\":\"answer\"},\"finish_reason\":\"stop\"}]}

data: [DONE]
";
        let mut stream = parse_stream(sse.as_bytes().to_vec());
        let mut saw_thinking = false;
        let mut text = String::new();
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.expect("no parse error");
            saw_thinking |= chunk.thinking;
            if !chunk.thinking {
                text.push_str(&chunk.delta);
            }
            if chunk.done {
                break;
            }
        }
        assert!(saw_thinking);
        assert_eq!(text, "answer");
    }

    #[tokio::test]
    async fn signals_tool_call_finish() {
        let sse = "\
data: {\"choices\":[{\"delta\":{\"content\":\"\"},\"finish_reason\":\"tool_calls\"}]}

data: [DONE]
";
        let mut stream = parse_stream(sse.as_bytes().to_vec());
        let mut tool_calls_requested = false;
        let mut done = false;
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.expect("no parse error");
            tool_calls_requested |= chunk.tool_calls_requested;
            done |= chunk.done;
            if chunk.done {
                break;
            }
        }
        assert!(tool_calls_requested);
        assert!(done);
    }

    #[tokio::test]
    async fn bad_chunk_skipped_without_killing_stream() {
        // A malformed data frame must be skipped, not surface as an
        // error — a single bad frame (keep-alive comment, torn frame
        // after a disconnect) must not kill the whole stream.
        let sse = "data: not-json\n\n";
        let mut stream = parse_stream(sse.as_bytes().to_vec());
        let first = stream.next().await;
        assert!(first.is_none(), "malformed frame must be skipped");
    }

    #[test]
    fn parses_native_tool_calls_from_complete_response() {
        let v: serde_json::Value = serde_json::json!({
            "choices": [{
                "message": {
                    "content": "",
                    "tool_calls": [{
                        "id": "call_00_abc",
                        "type": "function",
                        "function": {
                            "name": "bash",
                            "arguments": "{\"command\": \"ls -la\"}"
                        }
                    }]
                }
            }]
        });
        let calls = parse_tool_calls(&v);
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].id, "call_00_abc");
        assert_eq!(calls[0].name, "bash");
        assert_eq!(calls[0].arguments["command"], "ls -la");
    }

    #[test]
    fn no_tool_calls_when_message_has_none() {
        let v: serde_json::Value = serde_json::json!({
            "choices": [{"message": {"content": "hi", "tool_calls": null}}]
        });
        assert!(parse_tool_calls(&v).is_empty());
    }
}

// ---- B1 (review P1): a turn that fails AFTER executing tools must carry the
// partial transcript out (so the caller can advance its session instead of
// re-running completed work) and the partial must be pairing-repaired, i.e.
// safe to feed into the next request.
#[cfg(test)]
mod b1_tests {
    use crate::agent::run_messages;
    use crate::llm::ChatMessage;
    use crate::llm::provider::{
        ChatComplete, ChatRequest, ChatStream, LlmProvider, Role, ToolCall,
    };
    use crate::tools::{Tool, ToolOutput, ToolRegistry};
    use async_trait::async_trait;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// One simple tool so the loop executes a tool round before failing.
    struct FailTool;
    #[async_trait]
    impl Tool for FailTool {
        fn name(&self) -> &str {
            "noop"
        }
        fn description(&self) -> &str {
            "noop for the B1 failure test"
        }
        fn parameters(&self) -> serde_json::Value {
            serde_json::json!({})
        }
        async fn run(&self, _: &serde_json::Value) -> anyhow::Result<ToolOutput> {
            Ok(ToolOutput { text: "ok".into() })
        }
    }

    /// First request: the model calls `noop`. Second request: the provider
    /// hard-fails (4xx/5xx) — exactly the mid-turn failure B1 is about.
    #[derive(Debug)]
    struct FailAfterToolProvider {
        calls: AtomicUsize,
    }
    #[async_trait]
    impl LlmProvider for FailAfterToolProvider {
        fn name(&self) -> &str {
            "fail-after-tool"
        }
        async fn chat_stream(&self, _req: ChatRequest) -> anyhow::Result<ChatStream> {
            let n = self.calls.fetch_add(1, Ordering::SeqCst);
            if n == 0 {
                Ok(Box::new(futures_util::stream::iter(vec![Ok(
                    crate::llm::provider::ChatChunk {
                        delta: String::new(),
                        done: true,
                        tool_calls_requested: true,
                        streamed_tool_calls: vec![ToolCall {
                            id: "c1".into(),
                            name: "noop".into(),
                            arguments: serde_json::Value::Null,
                        }],
                        ..Default::default()
                    },
                )])))
            } else {
                Err(anyhow::anyhow!("provider 4xx on the second request"))
            }
        }
        async fn chat_complete(&self, _: ChatRequest) -> anyhow::Result<ChatComplete> {
            panic!("native calls are not used here")
        }
    }

    #[tokio::test]
    async fn failed_turn_carries_repaired_partial_transcript() {
        let provider = FailAfterToolProvider {
            calls: AtomicUsize::new(0),
        };
        let mut tools = ToolRegistry::new();
        tools.register(std::sync::Arc::new(FailTool));
        let config = crate::agent::parallel_tests::test_config();
        let mut partial: Option<crate::agent::RunFailure> = None;

        let res = run_messages(
            &provider,
            &mut tools,
            &config,
            &[ChatMessage::user("run the noop")],
            None,
            None,
            &mut partial,
        )
        .await;

        // The failure is still surfaced as an error …
        assert!(
            res.is_err(),
            "the 4xx should still be surfaced as an error, got {res:?}"
        );

        // … and it carries the partial transcript out.
        let partial = partial.expect("a mid-turn failure must carry a RunFailure out");
        let msgs = &partial.messages;
        // The transcript must contain the completed tool round: the user
        // prompt, the assistant tool-call, and its tool_result.
        let has_user = msgs.iter().any(|m| matches!(&m.role, Role::User));
        let has_tool_call = msgs
            .iter()
            .filter(|m| matches!(&m.role, Role::Assistant))
            .any(|m| {
                m.tool_calls
                    .as_ref()
                    .map(|v| !v.is_empty())
                    .unwrap_or(false)
            });
        let has_tool_result = msgs.iter().any(|m| matches!(&m.role, Role::Tool));
        assert!(
            has_user,
            "partial transcript lost the user prompt: {msgs:?}"
        );
        assert!(
            has_tool_call,
            "partial transcript lost the assistant tool-call: {msgs:?}"
        );
        assert!(
            has_tool_result,
            "partial transcript lost the tool result: {msgs:?}"
        );

        // The partial must be pairing-repaired: every assistant tool-call id
        // has a matching tool_result, so it is safe to re-request.
        crate::agent::invariant::check_tool_pairing(msgs).expect(
            "the carried partial transcript must be pairing-valid \
             (re-requestable), otherwise the next turn would send a dangling tool-call",
        );

        // The run actually made progress before failing (a tool round ran).
        assert!(
            partial.steps >= 1,
            "the failure should report at least one executed step, got {}",
            partial.steps
        );
    }

    /// A failure always populates the `partial` out-param (callers that don't
    /// need the transcript simply ignore it); the error is surfaced either
    /// way. This pins that the partial is built even for a "fresh" out-param.
    #[tokio::test]
    async fn failed_turn_always_populates_the_partial_out_param() {
        let provider = FailAfterToolProvider {
            calls: AtomicUsize::new(0),
        };
        let mut tools = ToolRegistry::new();
        tools.register(std::sync::Arc::new(FailTool));
        let config = crate::agent::parallel_tests::test_config();
        let mut sink: Option<crate::agent::RunFailure> = None;
        let res = run_messages(
            &provider,
            &mut tools,
            &config,
            &[ChatMessage::user("run the noop")],
            None,
            None,
            &mut sink,
        )
        .await;
        assert!(res.is_err(), "the 4xx should still be surfaced");
        let f = sink.expect("a provider failure must populate the partial out-param");
        // The carried transcript is pairing-valid, so a caller that advances
        // its session to it is never left with a dangling tool-call.
        crate::agent::invariant::check_tool_pairing(&f.messages)
            .expect("partial out-param transcript must be pairing-valid");
    }
}
