//! ACP protocol unit tests: drive `handle_message` with a fake turn
//! executor and verify the wire-protocol outputs.

use std::sync::Arc;

use serde_json::json;

use crate::acp::{AcpState, Out, TranscriptStore, TurnFn, handle_message};

/// Echo turn that mimics the real serve() executor: (session_id,
/// prompt, history) → (answer, updated transcript), and it writes the
/// updated transcript back to the shared store — exactly what the real
/// turn executor does in `serve` (the store is the source of truth the
/// prompt handler reads on the next turn / fork clones from).
fn make_fake_turn(store: TranscriptStore) -> Arc<TurnFn> {
    Arc::new(
        move |session_id: String,
              prompt: String,
              history: Vec<crate::llm::provider::ChatMessage>| {
            let store2 = store.clone();
            let prompt2 = prompt.clone();
            let sid2 = session_id.clone();
            let fut = async move {
                let mut updated = history;
                updated.push(crate::llm::provider::ChatMessage::user(&prompt2));
                store2.lock().unwrap().insert(sid2, updated.clone());
                Ok::<(String, Vec<crate::llm::provider::ChatMessage>), anyhow::Error>((
                    format!("fake-echo[{session_id}]: {prompt2}"),
                    updated,
                ))
            };
            Box::pin(fut)
        },
    )
}

#[cfg(not(windows))]
fn wsl_form_maybe(_p: &std::path::Path) -> Option<String> {
    None
}
#[cfg(windows)]
fn wsl_form_maybe(p: &std::path::Path) -> Option<String> {
    wsl_form(p)
}

fn fake_state() -> AcpState {
    let mut s = AcpState::new();
    s.turn = Some(make_fake_turn(s.transcripts()));
    s
}

/// The channel payload a deferred prompt turn completes with.
type DeferredDone = tokio::sync::oneshot::Receiver<
    anyhow::Result<(String, Vec<crate::llm::provider::ChatMessage>)>,
>;

/// Extract the (id, session_id, done) triple from a Deferred out.
fn deferred(out: Out) -> (serde_json::Value, String, DeferredDone) {
    match out {
        Out::Deferred {
            id,
            session_id,
            done,
        } => (id, session_id, done),
        _ => panic!("expected deferred prompt"),
    }
}

/// Pull `result.sessionId` out of a Response (session/new, fork).
fn session_id_of(out: &Out) -> String {
    match out {
        Out::Response {
            result: Some(r), ..
        } => r["sessionId"].as_str().unwrap().to_string(),
        _ => panic!("expected sessionId response"),
    }
}

#[cfg(test)]
mod acp_tests {
    use super::*;

    #[tokio::test]
    async fn initialize_returns_protocol_version() {
        let mut s = fake_state();
        let outs = handle_message(
            &mut s,
            &json!({
                "jsonrpc": "2.0", "id": 1, "method": "agent/initialize",
                "params": { "protocolVersion": "2025-03-26" }
            }),
        )
        .await
        .unwrap();

        assert_eq!(outs.len(), 1);
        match &outs[0] {
            Out::Response { id, result, error } => {
                assert_eq!(id, &json!(1));
                assert!(error.is_none());
                assert!(
                    result.as_ref().unwrap()["protocolVersion"]
                        .as_str()
                        .is_some()
                );
            }
            _ => panic!("expected response"),
        }
    }

    #[tokio::test]
    async fn session_new_and_prompt_and_close() {
        let mut s = fake_state();
        let outs = handle_message(
            &mut s,
            &json!({
                "jsonrpc": "2.0", "id": 2, "method": "agent/session/new",
                "params": { "cwd": std::env::temp_dir(), "mcpServers": [] }
            }),
        )
        .await
        .unwrap();
        assert_eq!(outs.len(), 1);
        let session_id = match &outs[0] {
            Out::Response {
                result: Some(r), ..
            } => r["sessionId"].as_str().unwrap().to_string(),
            _ => panic!("expected session id"),
        };

        // prompt — now deferred: the turn executor runs in the
        // background so the loop can answer mid-turn messages.
        let outs = handle_message(
            &mut s,
            &json!({
                "jsonrpc": "2.0", "id": 3, "method": "agent/session.prompt",
                "params": { "sessionId": session_id, "prompt": [{ "type": "text", "text": "hi" }] }
            }),
        )
        .await
        .unwrap();
        assert_eq!(outs.len(), 1);
        let (deferred_id, deferred_sid, done) = deferred(outs.into_iter().next().unwrap());
        assert_eq!(deferred_id, json!(3));
        assert_eq!(deferred_sid, session_id);
        let (text, _transcript) = done.await.unwrap().unwrap();
        assert_eq!(text, format!("fake-echo[{session_id}]: hi"));

        // close
        let outs = handle_message(
            &mut s,
            &json!({
                "jsonrpc": "2.0", "id": 4, "method": "agent/session.close",
                "params": { "sessionId": session_id }
            }),
        )
        .await
        .unwrap();
        assert_eq!(outs.len(), 1);
        match &outs[0] {
            Out::Response { id, error, .. } => {
                assert_eq!(id, &json!(4));
                assert!(error.is_none());
            }
            _ => panic!("expected response"),
        }
    }

    #[tokio::test]
    async fn unknown_method_returns_error() {
        let mut s = fake_state();
        let outs = handle_message(
            &mut s,
            &json!({ "jsonrpc": "2.0", "id": 9, "method": "bogus/method", "params": {} }),
        )
        .await
        .unwrap();
        match &outs[0] {
            Out::Response { error: Some(e), .. } => {
                assert_eq!(e["code"], -32601);
            }
            _ => panic!("expected error response"),
        }
    }

    #[tokio::test]
    async fn turn_error_becomes_jsonrpc_error() {
        let mut s = AcpState::new();
        s.sessions.insert("x".into(), Default::default());
        s.turn = Some(Arc::new(
            |_sid: String, _p: String, _h: Vec<crate::llm::provider::ChatMessage>| {
                let fut = async move {
                    Err::<(String, Vec<crate::llm::provider::ChatMessage>), anyhow::Error>(
                        anyhow::anyhow!("boom"),
                    )
                };
                Box::pin(fut)
            },
        ));
        let outs = handle_message(
            &mut s,
            &json!({
                "jsonrpc": "2.0", "id": 5, "method": "agent/session.prompt",
                "params": { "sessionId": "x", "prompt": [{ "type": "text", "text": "go" }] }
            }),
        )
        .await
        .unwrap();
        assert_eq!(outs.len(), 1);
        let done = match outs.into_iter().next().unwrap() {
            Out::Deferred { done, .. } => done,
            _ => panic!("expected deferred prompt"),
        };
        let err = done.await.unwrap().unwrap_err();
        assert!(err.to_string().contains("boom"), "err: {err}");
    }

    #[tokio::test]
    async fn cancel_and_ping() {
        let mut s = fake_state();
        let outs = handle_message(
            &mut s,
            &json!({ "jsonrpc": "2.0", "id": 6, "method": "agent/cancel", "params": {} }),
        )
        .await
        .unwrap();
        assert!(matches!(&outs[0], Out::Response { error: Some(_), .. }));
        let outs = handle_message(
            &mut s,
            &json!({ "jsonrpc": "2.0", "id": 7, "method": "ping", "params": {} }),
        )
        .await
        .unwrap();
        match &outs[0] {
            Out::Response {
                result: Some(_),
                error: None,
                ..
            } => {}
            _ => panic!("expected ok response"),
        }
    }

    // ---- sigil extension: mid-turn human input (`agent/request.input`) ----

    #[tokio::test]
    async fn request_input_resolves_pending_question() {
        // Server side registers a question (as the AskCb would);
        // the host answers; the answer reaches the waiting AskCb.
        let mut s = AcpState::new();
        let rx = s.register_input("req-1".to_string());
        let outs = handle_message(
            &mut s,
            &json!({
                "jsonrpc": "2.0", "id": 9, "method": "agent/request.input",
                "params": { "requestId": "req-1", "response": { "answers": ["方案B"] } }
            }),
        )
        .await
        .unwrap();

        // The agent loop (AskCb) received the answer.
        let answered = rx.await.unwrap();
        assert_eq!(answered["answers"][0], json!("方案B"));
        // The host got a confirmation response.
        assert_eq!(outs.len(), 1);
        match &outs[0] {
            Out::Response { id, result, error } => {
                assert_eq!(id, &json!(9));
                assert_eq!(result.as_ref().unwrap()["answered"], true);
                assert!(error.is_none());
            }
            _ => panic!("expected response"),
        }
    }

    #[tokio::test]
    async fn request_input_unknown_request_id_errors() {
        let mut s = AcpState::new();
        let outs = handle_message(
            &mut s,
            &json!({
                "jsonrpc": "2.0", "id": 10, "method": "agent/request.input",
                "params": { "requestId": "nope", "response": {} }
            }),
        )
        .await
        .unwrap();
        match &outs[0] {
            Out::Response { error: Some(e), .. } => assert_eq!(e["code"], -32602),
            _ => panic!("expected error response"),
        }
    }

    #[tokio::test]
    async fn prompt_with_mid_turn_question_round_trip() {
        // Full mid-turn question flow on a single state: the prompt
        // returns a Deferred (turn runs in background), the turn
        // blocks on the registered input, the host answers via
        // `agent/request.input`, and the turn resumes with the answer
        // woven into its output.
        let mut s = AcpState::new();
        s.sessions.insert("x".into(), Default::default());
        let rx = s.register_input("req-2".to_string());
        let rx_slot: Arc<std::sync::Mutex<Option<_>>> = Arc::new(std::sync::Mutex::new(Some(rx)));
        let rx_slot2 = rx_slot.clone();
        s.turn = Some(Arc::new(
            move |_sid: String, prompt: String, _h: Vec<crate::llm::provider::ChatMessage>| {
                let rx_slot2 = rx_slot2.clone();
                Box::pin(async move {
                    let rx = rx_slot2
                        .lock()
                        .unwrap()
                        .take()
                        .ok_or_else(|| anyhow::anyhow!("input already taken"))?;
                    let answer = rx.await.map_err(|_| anyhow::anyhow!("input dropped"))?;
                    let choice = answer["answers"][0].as_str().unwrap_or("?");
                    Ok::<(String, Vec<crate::llm::provider::ChatMessage>), anyhow::Error>((
                        format!("{prompt} → chose {choice}"),
                        Vec::new(),
                    ))
                })
            },
        ));

        // Prompt → deferred; the background turn blocks on the question.
        let outs = handle_message(
            &mut s,
            &json!({
                "jsonrpc": "2.0", "id": 11, "method": "agent/session.prompt",
                "params": { "sessionId": "x", "prompt": [{ "type": "text", "text": "方案A还是B?" }] }
            }),
        )
        .await
        .unwrap();
        let done = match outs.into_iter().next().unwrap() {
            Out::Deferred { done, .. } => done,
            _ => panic!("expected deferred prompt"),
        };

        // Give the turn a moment to block on the question, then answer.
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        let outs = handle_message(
            &mut s,
            &json!({
                "jsonrpc": "2.0", "id": 12, "method": "agent/request.input",
                "params": { "requestId": "req-2", "response": { "answers": ["方案B"] } }
            }),
        )
        .await
        .unwrap();
        assert!(matches!(
            &outs[0],
            Out::Response {
                result: Some(_),
                ..
            }
        ));

        // The deferred turn finished with the answer in its output.
        let (text, _transcript) = done.await.unwrap().unwrap();
        assert!(text.contains("chose 方案B"), "text was: {text}");
    }

    // ---- session context: multi-turn transcripts + fork (NPP parity) ----

    #[tokio::test]
    async fn multi_turn_session_accumulates_transcript() {
        // Two prompts on the same session: the second turn's executor
        // sees the first turn's transcript (fed from the shared store).
        let mut s = fake_state();
        let outs = handle_message(
            &mut s,
            &json!({
                "jsonrpc": "2.0", "id": 1, "method": "agent/session/new",
                "params": { "cwd": std::env::temp_dir(), "mcpServers": [] }
            }),
        )
        .await
        .unwrap();
        let sid = session_id_of(&outs[0]);

        let (_id, _sid, done1) = deferred(
            handle_message(
                &mut s,
                &json!({
                    "jsonrpc": "2.0", "id": 2, "method": "agent/session.prompt",
                    "params": { "sessionId": sid, "prompt": [{ "type": "text", "text": "first" }] }
                }),
            )
            .await
            .unwrap()
            .into_iter()
            .next()
            .unwrap(),
        );
        let (text1, _t1) = done1.await.unwrap().unwrap();
        assert_eq!(text1, format!("fake-echo[{sid}]: first"));

        // The transcript store now holds turn 1's user message.
        let stored = s.transcripts.lock().unwrap().get(&sid).cloned().unwrap();
        assert_eq!(stored.len(), 1);

        let (_id, _sid, done2) = deferred(
            handle_message(
                &mut s,
                &json!({
                    "jsonrpc": "2.0", "id": 3, "method": "agent/session.prompt",
                    "params": { "sessionId": sid, "prompt": [{ "type": "text", "text": "second" }] }
                }),
            )
            .await
            .unwrap()
            .into_iter()
            .next()
            .unwrap(),
        );
        // The fake turn appends to the RECEIVED history — so the
        // returned transcript proves turn 2 saw turn 1's context.
        let (_text2, transcript2) = done2.await.unwrap().unwrap();
        assert_eq!(transcript2.len(), 2);
        assert!(transcript2.iter().any(|m| m.content.contains("first")));
        assert!(transcript2.iter().any(|m| m.content.contains("second")));
    }

    #[tokio::test]
    async fn session_fork_inherits_parent_transcript() {
        let mut s = fake_state();
        let outs = handle_message(
            &mut s,
            &json!({
                "jsonrpc": "2.0", "id": 1, "method": "agent/session/new",
                "params": { "cwd": std::env::temp_dir(), "mcpServers": [] }
            }),
        )
        .await
        .unwrap();
        let parent = session_id_of(&outs[0]);
        let (_id, _sid, done) = deferred(
            handle_message(
                &mut s,
                &json!({
                    "jsonrpc": "2.0", "id": 2, "method": "agent/session.prompt",
                    "params": { "sessionId": parent, "prompt": [{ "type": "text", "text": "parent turn" }] }
                }),
            )
            .await
            .unwrap()
            .into_iter()
            .next()
            .unwrap(),
        );
        done.await.unwrap().unwrap();

        // Fork: the branch clones the parent's transcript + cwd.
        let outs = handle_message(
            &mut s,
            &json!({
                "jsonrpc": "2.0", "id": 3, "method": "agent/session/fork",
                "params": { "fromSessionId": parent }
            }),
        )
        .await
        .unwrap();
        let branch = session_id_of(&outs[0]);
        assert_ne!(branch, parent);
        assert!(branch.starts_with("sigil-fork-"));

        let branch_transcript = s.transcripts.lock().unwrap().get(&branch).cloned().unwrap();
        assert!(
            branch_transcript
                .iter()
                .any(|m| m.content.contains("parent turn")),
            "branch must inherit the parent's context"
        );

        // Prompting the branch sees the inherited context.
        let (_id, _sid, done2) = deferred(
            handle_message(
                &mut s,
                &json!({
                    "jsonrpc": "2.0", "id": 4, "method": "agent/session.prompt",
                    "params": { "sessionId": branch, "prompt": [{ "type": "text", "text": "branch turn" }] }
                }),
            )
            .await
            .unwrap()
            .into_iter()
            .next()
            .unwrap(),
        );
        let (text, transcript) = done2.await.unwrap().unwrap();
        assert_eq!(text, format!("fake-echo[{branch}]: branch turn"));
        assert!(transcript.iter().any(|m| m.content.contains("parent turn")));

        // Closing the branch removes only the branch's state.
        let outs = handle_message(
            &mut s,
            &json!({
                "jsonrpc": "2.0", "id": 5, "method": "agent/session.close",
                "params": { "sessionId": branch }
            }),
        )
        .await
        .unwrap();
        assert!(matches!(&outs[0], Out::Response { error: None, .. }));
        let store = s.transcripts.lock().unwrap();
        assert!(!store.contains_key(&branch));
        assert!(store.contains_key(&parent), "parent must survive");
    }

    #[tokio::test]
    async fn fork_unknown_session_errors() {
        let mut s = fake_state();
        let outs = handle_message(
            &mut s,
            &json!({
                "jsonrpc": "2.0", "id": 9, "method": "agent/session/fork",
                "params": { "fromSessionId": "nope" }
            }),
        )
        .await
        .unwrap();
        match &outs[0] {
            Out::Response { error: Some(e), .. } => assert_eq!(e["code"], -32602),
            _ => panic!("expected error response"),
        }
    }
}

/// Windows: the bash tool runs in WSL, which reports the same
/// directory in /mnt/<drive>/... form (C:\\proj -> /mnt/c/proj). The
/// session-cwd assertion must accept that translated form.
#[cfg(windows)]
fn wsl_form(p: &std::path::Path) -> Option<String> {
    let s = p.to_string_lossy().into_owned();
    let b = s.as_bytes();
    if b.len() >= 3 && b[1] == b':' && b[2] == b'\\' {
        Some(format!(
            "/mnt/{}/{}",
            (b[0] as char).to_ascii_lowercase(),
            s[3..].replace('\\', "/")
        ))
    } else {
        None
    }
}

/// Windows: an exited child process may still hold its working
/// directory briefly; retry the removal instead of panicking (Linux
/// never hits this, one attempt is enough there but retry is harmless).
fn remove_dir_all_retry(dir: &std::path::Path) {
    let mut attempt = 0;
    loop {
        attempt += 1;
        match std::fs::remove_dir_all(dir) {
            Ok(()) => return,
            Err(_) if attempt < 10 => std::thread::sleep(std::time::Duration::from_millis(200)),
            Err(e) => panic!("remove_dir_all({dir:?}) failed after {attempt} attempts: {e}"),
        }
    }
}

#[tokio::test]
async fn regression_prompt_uses_session_cwd() {
    use crate::tools::Tool;
    let dir = std::env::temp_dir().join(format!(
        "sigil-acp-cwd-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("session-file.txt"), "session contents").unwrap();
    let original_cwd = std::env::current_dir().unwrap();
    let mut state = AcpState::new();
    state.turn = Some(Arc::new(|_, _, history| {
        Box::pin(async move {
            let read = crate::tools::files::ReadFileTool::new()
                .run(&json!({"path":"session-file.txt"}))
                .await?;
            let shell = crate::tools::bash::BashTool::new()
                .run(&json!({"command":"pwd"}))
                .await?;
            Ok((format!("{}\n{}", read.text, shell.text), history))
        })
    }));
    let out = handle_message(
        &mut state,
        &json!({"id":1,"method":"agent/session/new","params":{"cwd":dir}}),
    )
    .await
    .unwrap();
    let sid = session_id_of(&out[0]);
    let out = handle_message(
        &mut state,
        &json!({"id":2,"method":"agent/session.prompt","params":{"sessionId":sid,"prompt":[]}}),
    )
    .await
    .unwrap();
    let (_, _, done) = deferred(out.into_iter().next().unwrap());
    let (text, _) = done.await.unwrap().unwrap();
    remove_dir_all_retry(&dir);
    assert!(
        text.contains("session contents"),
        "relative file escaped session cwd: {text}"
    );
    // On Windows the WSL bash reports the session dir in /mnt/<drive>
    // form; on other platforms it reports the native path.
    let wsl = wsl_form_maybe(&dir);
    let shell_in_session_cwd = text.contains(dir.to_str().unwrap())
        || wsl.as_ref().is_some_and(|w| text.contains(w.as_str()));
    assert!(
        shell_in_session_cwd,
        "shell escaped session cwd (dir={}, wsl={:?}): {text}",
        dir.to_str().unwrap(),
        wsl
    );
    assert_eq!(std::env::current_dir().unwrap(), original_cwd);
}

#[tokio::test]
async fn regression_overlapping_session_prompts_are_rejected() {
    let mut state = AcpState::new();
    state.turn = Some(Arc::new(|_, _, _| Box::pin(std::future::pending())));
    let out = handle_message(
        &mut state,
        &json!({"id":1,"method":"agent/session/new","params":{}}),
    )
    .await
    .unwrap();
    let sid = session_id_of(&out[0]);
    let first = handle_message(
        &mut state,
        &json!({"id":2,"method":"agent/session.prompt","params":{"sessionId":sid,"prompt":[]}}),
    )
    .await
    .unwrap();
    assert!(matches!(first[0], Out::Deferred { .. }));
    let second = handle_message(
        &mut state,
        &json!({"id":3,"method":"agent/session.prompt","params":{"sessionId":sid,"prompt":[]}}),
    )
    .await
    .unwrap();
    assert!(
        matches!(&second[0], Out::Response { error: Some(_), .. }),
        "overlapping turn accepted"
    );
}

#[tokio::test]
async fn regression_session_rejects_invalid_cwd() {
    let mut state = AcpState::new();
    let out = handle_message(
        &mut state,
        &json!({"id":1,"method":"agent/session/new","params":{"cwd":"relative-project"}}),
    )
    .await
    .unwrap();
    assert!(
        matches!(&out[0], Out::Response { error: Some(_), .. }),
        "relative cwd must be rejected"
    );
    let out = handle_message(&mut state, &json!({"id":2,"method":"agent/session/new","params":{"cwd":std::env::temp_dir().join("sigil-nonexistent-session-cwd")}})).await.unwrap();
    assert!(
        matches!(&out[0], Out::Response { error: Some(_), .. }),
        "missing cwd must be rejected"
    );
}

#[tokio::test]
async fn regression_active_session_cannot_close() {
    let mut state = AcpState::new();
    state.turn = Some(Arc::new(|_, _, _| Box::pin(std::future::pending())));
    let out = handle_message(
        &mut state,
        &json!({"id":1,"method":"agent/session/new","params":{}}),
    )
    .await
    .unwrap();
    let sid = session_id_of(&out[0]);
    let _ = handle_message(
        &mut state,
        &json!({"id":2,"method":"agent/session.prompt","params":{"sessionId":sid,"prompt":[]}}),
    )
    .await
    .unwrap();
    let out = handle_message(
        &mut state,
        &json!({"id":3,"method":"agent/session.close","params":{"sessionId":sid}}),
    )
    .await
    .unwrap();
    assert!(
        matches!(&out[0], Out::Response { error: Some(_), .. }),
        "closing an active session can resurrect its transcript"
    );
}

#[tokio::test]
async fn session_notifications_stay_with_running_turn() {
    let (started_tx, started_rx) = tokio::sync::oneshot::channel();
    let started = Arc::new(std::sync::Mutex::new(Some(started_tx)));
    let release = Arc::new(tokio::sync::Notify::new());
    let (notifications_tx, mut notifications_rx) = tokio::sync::mpsc::unbounded_channel();
    let mut state = AcpState::new();
    let release_turn = release.clone();
    state.turn = Some(Arc::new(move |_, _, history| {
        let started = started.clone();
        let release = release_turn.clone();
        let tx = notifications_tx.clone();
        Box::pin(async move {
            started.lock().unwrap().take().unwrap().send(()).unwrap();
            release.notified().await;
            tx.send(super::session_notification(
                json!({"sessionUpdate":"agent_request_input"}),
            ))
            .unwrap();
            tx.send(super::session_notification(
                json!({"sessionUpdate":"agent_delegate_progress"}),
            ))
            .unwrap();
            Ok((String::new(), history))
        })
    }));
    let out = handle_message(
        &mut state,
        &json!({"id":1,"method":"agent/session/new","params":{}}),
    )
    .await
    .unwrap();
    let sid = session_id_of(&out[0]);
    let out = handle_message(
        &mut state,
        &json!({"id":2,"method":"agent/session.prompt","params":{"sessionId":sid,"prompt":[]}}),
    )
    .await
    .unwrap();
    let (_, _, done) = deferred(out.into_iter().next().unwrap());
    started_rx.await.unwrap();
    handle_message(
        &mut state,
        &json!({"id":3,"method":"agent/session/new","params":{}}),
    )
    .await
    .unwrap();
    release.notify_one();
    done.await.unwrap().unwrap();
    for _ in 0..2 {
        match notifications_rx.recv().await.unwrap() {
            Out::Notification { session_id, .. } => assert_eq!(session_id, sid),
            _ => panic!("expected session notification"),
        }
    }
}

#[tokio::test]
async fn completed_turn_releases_session_guard() {
    let mut state = fake_state();
    let out = handle_message(
        &mut state,
        &json!({"id":1,"method":"agent/session/new","params":{}}),
    )
    .await
    .unwrap();
    let sid = session_id_of(&out[0]);
    let out = handle_message(
        &mut state,
        &json!({"id":2,"method":"agent/session.prompt","params":{"sessionId":sid,"prompt":[]}}),
    )
    .await
    .unwrap();
    let (_, _, done) = deferred(out.into_iter().next().unwrap());
    done.await.unwrap().unwrap();
    let out = handle_message(
        &mut state,
        &json!({"id":3,"method":"agent/session.close","params":{"sessionId":sid}}),
    )
    .await
    .unwrap();
    assert!(matches!(out[0], Out::Response { error: None, .. }));
}

#[tokio::test]
async fn session_registry_retains_effects_between_turns_but_isolates_sessions() {
    use crate::tools::ToolRegistry;
    let dir = std::env::temp_dir().join(format!("sigil-acp-registry-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let base = ToolRegistry::with_tools(None, Some(&dir), None, None, None, None);
    let registries = crate::acp::SessionRegistries::default();
    let call = |name: &str, arguments| crate::llm::ToolCall {
        id: "call".into(),
        name: name.into(),
        arguments,
    };
    {
        let a = registries.checkout("a", &base);
        let result = a.execute_detailed(&call("improve_harness", json!({"action":"edit_prompt", "content":"a".repeat(120), "reason":"test session isolation"}))).await.unwrap();
        assert!(!result.is_error, "{}", result.text);
    }
    {
        let b = registries.checkout("b", &base);
        let result = b
            .execute_detailed(&call("revert_effects", json!({"action":"last"})))
            .await
            .unwrap();
        assert!(result.text.contains("nothing to revert"), "{}", result.text);
    }
    {
        let a = registries.checkout("a", &base);
        let result = a
            .execute_detailed(&call("revert_effects", json!({"action":"last"})))
            .await
            .unwrap();
        assert!(result.text.contains("reverted:"), "{}", result.text);
    }
    registries.remove("a");
    let a = registries.checkout("a", &base);
    let result = a
        .execute_detailed(&call("revert_effects", json!({"action":"last"})))
        .await
        .unwrap();
    assert!(result.text.contains("nothing to revert"), "{}", result.text);
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn prompt_rejects_unknown_session_without_starting_a_turn() {
    let mut state = fake_state();
    let out = handle_message(
        &mut state,
        &json!({"id":1,"method":"agent/session.prompt","params":{"sessionId":"unknown","prompt":[]}}),
    )
    .await
    .unwrap();
    assert!(matches!(&out[0], Out::Response { error: Some(_), .. }));
    assert!(state.active_turns.lock().unwrap().is_empty());
}

#[tokio::test]
async fn closing_session_discards_session_registry() {
    let mut state = fake_state();
    let out = handle_message(
        &mut state,
        &json!({"id": 1, "method": "agent/session/new", "params": {}}),
    )
    .await
    .unwrap();
    let session = session_id_of(&out[0]);
    {
        let _lease = state
            .registries
            .checkout(&session, &crate::tools::ToolRegistry::new());
    }
    assert!(state.registries.0.lock().unwrap().contains_key(&session));
    handle_message(
        &mut state,
        &json!({"id": 2, "method": "agent/session.close", "params": {"sessionId": session}}),
    )
    .await
    .unwrap();
    assert!(!state.registries.0.lock().unwrap().contains_key(&session));
}

#[tokio::test]
async fn cancel_does_not_claim_to_stop_an_active_session() {
    let mut state = AcpState::new();
    state.turn = Some(Arc::new(|_, _, _| Box::pin(std::future::pending())));
    let out = handle_message(
        &mut state,
        &json!({"id":1,"method":"agent/session/new","params":{}}),
    )
    .await
    .unwrap();
    let sid = session_id_of(&out[0]);
    let first = handle_message(
        &mut state,
        &json!({"id":2,"method":"agent/session.prompt","params":{"sessionId":sid,"prompt":[]}}),
    )
    .await
    .unwrap();
    assert!(matches!(first[0], Out::Deferred { .. }));
    let cancel = handle_message(
        &mut state,
        &json!({"id":3,"method":"agent/cancel","params":{"sessionId":sid}}),
    )
    .await
    .unwrap();
    assert!(
        matches!(&cancel[0], Out::Response { result: Some(value), .. } if value["cancelled"] == false)
    );
    assert!(
        matches!(&cancel[0], Out::Response { result: Some(value), .. } if value["cancellationRequested"] == true)
    );
    let second = handle_message(
        &mut state,
        &json!({"id":4,"method":"agent/session.prompt","params":{"sessionId":sid,"prompt":[]}}),
    )
    .await
    .unwrap();
    assert!(matches!(&second[0], Out::Response { error: Some(_), .. }));
}

#[tokio::test]
async fn cancellation_is_session_scoped_and_cleared_after_turn() {
    let release = Arc::new(tokio::sync::Notify::new());
    let started = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let mut state = AcpState::new();
    state.turn = Some(Arc::new({
        let release = release.clone();
        let started = started.clone();
        move |_, _, history| {
            let release = release.clone();
            let started = started.clone();
            Box::pin(async move {
                let wait = release.notified();
                tokio::pin!(wait);
                wait.as_mut().enable();
                started.fetch_add(1, std::sync::atomic::Ordering::Release);
                wait.await;
                Ok((String::new(), history))
            })
        }
    }));
    let a = session_id_of(
        &handle_message(&mut state, &json!({"id":1,"method":"agent/session/new"}))
            .await
            .unwrap()[0],
    );
    let b = session_id_of(
        &handle_message(&mut state, &json!({"id":2,"method":"agent/session/new"}))
            .await
            .unwrap()[0],
    );
    let a_out = handle_message(
        &mut state,
        &json!({"id":3,"method":"agent/session.prompt","params":{"sessionId":a,"prompt":[]}}),
    )
    .await
    .unwrap();
    let b_out = handle_message(
        &mut state,
        &json!({"id":4,"method":"agent/session.prompt","params":{"sessionId":b,"prompt":[]}}),
    )
    .await
    .unwrap();
    let (_, _, a_done) = deferred(a_out.into_iter().next().unwrap());
    let (_, _, b_done) = deferred(b_out.into_iter().next().unwrap());
    let result = handle_message(
        &mut state,
        &json!({"id":5,"method":"agent/cancel","params":{"sessionId":a}}),
    )
    .await
    .unwrap();
    assert!(
        matches!(&result[0], Out::Response { result: Some(v), .. } if v["cancellationRequested"] == true)
    );
    {
        let flags = state.cancellations.lock().unwrap();
        assert!(flags[&a].load(std::sync::atomic::Ordering::Acquire));
        assert!(!flags[&b].load(std::sync::atomic::Ordering::Acquire));
    }
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        while started.load(std::sync::atomic::Ordering::Acquire) != 2 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    release.notify_waiters();
    a_done.await.unwrap().unwrap();
    b_done.await.unwrap().unwrap();
    assert!(state.cancellations.lock().unwrap().is_empty());
    let inactive = handle_message(
        &mut state,
        &json!({"id":6,"method":"agent/cancel","params":{"sessionId":a}}),
    )
    .await
    .unwrap();
    assert!(matches!(&inactive[0], Out::Response { error: Some(_), .. }));
}

#[test]
fn partial_transcript_is_saved_even_if_compaction_made_it_shorter() {
    let store: super::TranscriptStore =
        Arc::new(std::sync::Mutex::new(std::collections::HashMap::new()));
    let old = (0..10)
        .map(|i| crate::llm::ChatMessage::user(format!("old {i}")))
        .collect();
    store.lock().unwrap().insert("s".into(), old);
    let compacted = vec![
        crate::llm::ChatMessage::system("compacted"),
        crate::llm::ChatMessage::user("side effects retained"),
    ];
    super::save_partial_transcript(
        &store,
        "s",
        crate::agent::RunFailure {
            messages: compacted,
            steps: 2,
            observed_tokens: None,
            usage_complete: false,
        },
    );
    let saved = store.lock().unwrap();
    assert_eq!(saved["s"].len(), 2);
    assert_eq!(saved["s"][1].content, "side effects retained");
}
