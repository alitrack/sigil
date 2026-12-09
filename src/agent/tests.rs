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

    struct BlockingTool {
        started: std::sync::Arc<tokio::sync::Notify>,
        finish: std::sync::Arc<tokio::sync::Notify>,
    }
    #[async_trait]
    impl Tool for BlockingTool {
        fn name(&self) -> &str {
            "noop"
        }
        fn description(&self) -> &str {
            "blocking tool"
        }
        fn parameters(&self) -> serde_json::Value {
            serde_json::json!({})
        }
        async fn run(&self, _: &serde_json::Value) -> anyhow::Result<ToolOutput> {
            self.started.notify_one();
            self.finish.notified().await;
            Ok(ToolOutput {
                text: "completed side effect".into(),
            })
        }
    }

    #[tokio::test]
    async fn cancellation_waits_for_tool_and_records_result_before_stopping() {
        let flag = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let started = std::sync::Arc::new(tokio::sync::Notify::new());
        let finish = std::sync::Arc::new(tokio::sync::Notify::new());
        let mut tools = ToolRegistry::new();
        tools.register(std::sync::Arc::new(BlockingTool {
            started: started.clone(),
            finish: finish.clone(),
        }));
        let turn_flag = flag.clone();
        let task = tokio::spawn(async move {
            let provider = FailAfterToolProvider {
                calls: AtomicUsize::new(0),
            };
            let mut partial = None;
            let config = crate::agent::parallel_tests::test_config();
            let result = crate::agent::with_turn_cancellation(
                turn_flag,
                run_messages(
                    &provider,
                    &mut tools,
                    &config,
                    &[ChatMessage::user("task")],
                    None,
                    None,
                    &mut partial,
                ),
            )
            .await;
            (result, partial, provider.calls.load(Ordering::SeqCst))
        });
        started.notified().await;
        flag.store(true, Ordering::Release);
        tokio::task::yield_now().await;
        assert!(
            !task.is_finished(),
            "an in-flight tool must be allowed to finish"
        );
        finish.notify_one();
        let (result, partial, calls) = task.await.unwrap();
        assert!(result.is_err());
        let partial = partial.unwrap();
        assert!(
            partial
                .messages
                .iter()
                .any(|m| m.content.contains("completed side effect"))
        );
        assert!(crate::agent::invariant::check_tool_pairing(&partial.messages).is_ok());
        assert_eq!(calls, 1, "must not start another completion");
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
                        usage: Some(crate::llm::provider::TokenUsage {
                            prompt_tokens: 100,
                            completion_tokens: 5,
                            prompt_cache_hit_tokens: 0,
                            cache_reported_prompt_tokens: None,
                        }),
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

    #[derive(Debug)]
    struct FailDuringStreamProvider;
    #[async_trait]
    impl LlmProvider for FailDuringStreamProvider {
        fn name(&self) -> &str {
            "fail-during-stream"
        }
        async fn chat_stream(&self, _: ChatRequest) -> anyhow::Result<ChatStream> {
            Ok(Box::new(futures_util::stream::iter(vec![
                Ok(crate::llm::provider::ChatChunk {
                    usage: Some(crate::llm::provider::TokenUsage {
                        prompt_tokens: 23,
                        completion_tokens: 2,
                        prompt_cache_hit_tokens: 0,
                        cache_reported_prompt_tokens: None,
                    }),
                    ..Default::default()
                }),
                Err(anyhow::anyhow!("permanent failure")),
            ])))
        }
        async fn chat_complete(&self, _: ChatRequest) -> anyhow::Result<ChatComplete> {
            panic!("not used")
        }
    }

    #[derive(Debug)]
    struct PendingProvider;
    #[async_trait]
    impl LlmProvider for PendingProvider {
        fn name(&self) -> &str {
            "pending"
        }
        async fn chat_stream(&self, _: ChatRequest) -> anyhow::Result<ChatStream> {
            std::future::pending().await
        }
        async fn chat_complete(&self, _: ChatRequest) -> anyhow::Result<ChatComplete> {
            unreachable!()
        }
    }

    #[tokio::test]
    async fn cancellation_before_request_returns_partial_without_calling_provider() {
        let flag = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
        let mut partial = None;
        let mut tools = ToolRegistry::new();
        let config = crate::agent::parallel_tests::test_config();
        let result = tokio::time::timeout(
            std::time::Duration::from_millis(20),
            crate::agent::with_turn_cancellation(
                flag,
                run_messages(
                    &PendingProvider,
                    &mut tools,
                    &config,
                    &[ChatMessage::user("task")],
                    None,
                    None,
                    &mut partial,
                ),
            ),
        )
        .await;
        assert!(
            result
                .expect("cancelled before starting the provider")
                .is_err()
        );
        assert!(partial.is_some());
    }

    #[tokio::test]
    async fn cancelled_auxiliary_request_is_recorded_as_unknown() {
        let events = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let saved = events.clone();
        let mut config = crate::agent::parallel_tests::test_config();
        config.session_sink = Some(std::sync::Arc::new(move |e| saved.lock().unwrap().push(e)));
        let result = tokio::time::timeout(
            std::time::Duration::from_millis(10),
            crate::agent::tool_less_call(
                &PendingProvider,
                &config,
                &[],
                "test",
                None,
                &crate::agent::context::PromptBudget::default(),
            ),
        )
        .await;
        assert!(result.is_err());
        let events = events.lock().unwrap();
        assert!(events.iter().any(|e| matches!(e, crate::session::Event::RequestUsage { request_kind, usage: None, .. } if request_kind == "tool-less failed")));
    }

    #[tokio::test]
    async fn request_ledger_records_failed_request_start_as_unknown() {
        let provider = FailAfterToolProvider {
            calls: AtomicUsize::new(0),
        };
        let mut tools = ToolRegistry::new();
        tools.register(std::sync::Arc::new(FailTool));
        let mut config = crate::agent::parallel_tests::test_config();
        let events = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let saved = events.clone();
        config.session_sink = Some(std::sync::Arc::new(move |e| saved.lock().unwrap().push(e)));
        let mut partial = None;
        assert!(
            run_messages(
                &provider,
                &mut tools,
                &config,
                &[ChatMessage::user("hello")],
                None,
                None,
                &mut partial
            )
            .await
            .is_err()
        );
        let events = events.lock().unwrap();
        let usage: Vec<_> = events
            .iter()
            .filter_map(|e| match e {
                crate::session::Event::RequestUsage { usage, .. } => Some(*usage),
                _ => None,
            })
            .collect();
        assert_eq!(
            usage.len(),
            2,
            "each attempted completion must be represented"
        );
        assert!(usage[0].is_some());
        assert!(usage[1].is_none());
    }

    #[tokio::test]
    async fn failed_stream_preserves_observed_usage_as_incomplete() {
        let mut partial = None;
        let result = run_messages(
            &FailDuringStreamProvider,
            &mut ToolRegistry::new(),
            &crate::agent::parallel_tests::test_config(),
            &[ChatMessage::user("hello")],
            None,
            None,
            &mut partial,
        )
        .await;
        assert!(result.is_err());
        let partial = partial.unwrap();
        assert_eq!(partial.observed_tokens.unwrap().prompt_tokens, 23);
        assert!(!partial.usage_complete);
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
        assert_eq!(partial.observed_tokens.unwrap().prompt_tokens, 100);
        assert!(!partial.usage_complete, "failed request usage is unknown");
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
