//! MCP client integration tests: connect to the bundled echo server
//! (test-tools/mcp_echo_server.py), discover tools, call one.

use crate::mcp::McpClient;

#[cfg(test)]
mod mcp_tests {
    use super::*;

    fn server_path() -> String {
        // Locate the echo server relative to the crate root.
        let mut path = std::env::current_dir().unwrap_or_default();
        // When running via cargo test, cwd is the crate root.
        if !path.join("test-tools/mcp_echo_server.py").exists() {
            // Fallback: one level up (when running in a subdir).
            path.pop();
        }
        path.join("test-tools/mcp_echo_server.py")
            .to_string_lossy()
            .to_string()
    }

    /// Absolute path to a working Python interpreter, or None to skip.
    /// MCP servers are spawned with `env_clear()`, so a bare name (or a
    /// WindowsApps Store alias) does not resolve in the child: walk PATH
    /// for a real interpreter file and verify it runs. `SIGIL_PYTHON`
    /// (absolute path) overrides the search.
    fn python_cmd() -> Option<String> {
        let mut candidates: Vec<String> = Vec::new();
        if let Some(p) = std::env::var_os("SIGIL_PYTHON") {
            candidates.push(p.to_string_lossy().into_owned());
        }
        for name in ["python3", "python"] {
            if let Some(paths) = std::env::var_os("PATH") {
                for dir in std::env::split_paths(&paths) {
                    if dir
                        .to_string_lossy()
                        .to_ascii_lowercase()
                        .contains("windowsapps")
                    {
                        continue; // Store stubs die under env_clear
                    }
                    let mut cand = dir.join(name);
                    if cfg!(windows) && cand.extension().is_none() {
                        cand.set_extension("exe");
                    }
                    if cand.is_file() {
                        candidates.push(cand.to_string_lossy().into_owned());
                    }
                }
            }
        }
        candidates.into_iter().find(|c| {
            std::process::Command::new(c)
                .arg("--version")
                .output()
                .map(|o| o.status.success())
                .unwrap_or(false)
        })
    }

    #[tokio::test]
    async fn cancelling_unanswered_request_removes_pending_entry() {
        let Some(py) = python_cmd() else { return };
        let script = r#"import json,sys
for line in sys.stdin:
 m=json.loads(line); method=m.get('method'); id=m.get('id')
 if method=='initialize': print(json.dumps({'jsonrpc':'2.0','id':id,'result':{'protocolVersion':'2024-11-05','capabilities':{}}}),flush=True)
 elif method=='tools/list': print(json.dumps({'jsonrpc':'2.0','id':id,'result':{'tools':[]}}),flush=True)
"#;
        let (client, _) = McpClient::connect("silent", &py, &["-c".into(), script.into()])
            .await
            .unwrap();
        let client = std::sync::Arc::new(client);
        let worker = {
            let client = client.clone();
            tokio::spawn(async move { client.request("never", serde_json::json!({})).await })
        };
        let pending = match &client.transport {
            crate::mcp::McpTransport::Stdio { pending, .. } => pending,
            _ => unreachable!(),
        };
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while pending.lock().unwrap().is_empty() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        worker.abort();
        let _ = worker.await;
        assert!(
            pending.lock().unwrap().is_empty(),
            "cancelled request leaked its pending entry"
        );
    }

    #[tokio::test]
    async fn dropping_client_stops_stdio_server() {
        let Some(py) = python_cmd() else { return };
        let path = std::env::temp_dir().join(format!(
            "sigil-mcp-drop-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_file(&path);
        let script = r#"import json,sys,threading,time
def later():
 time.sleep(.6)
 open(sys.argv[1], 'w').write('still running')
threading.Thread(target=later, daemon=True).start()
for line in sys.stdin:
 m=json.loads(line); method=m.get('method'); id=m.get('id')
 if method=='initialize': print(json.dumps({'jsonrpc':'2.0','id':id,'result':{'protocolVersion':'2024-11-05','capabilities':{}}}),flush=True)
 elif method=='tools/list': print(json.dumps({'jsonrpc':'2.0','id':id,'result':{'tools':[]}}),flush=True)
# A server ignoring EOF illustrates why closing stdin alone is insufficient.
time.sleep(2)
"#;
        let (client, _) = McpClient::connect(
            "drop",
            &py,
            &[
                "-c".into(),
                script.into(),
                path.to_string_lossy().into_owned(),
            ],
        )
        .await
        .unwrap();
        drop(client);
        tokio::time::sleep(std::time::Duration::from_millis(900)).await;
        let survived = path.exists();
        let _ = std::fs::remove_file(path);
        assert!(!survived, "server survived client drop");
    }

    #[tokio::test]
    async fn connects_and_discovers_echo_tool() {
        let Some(py) = python_cmd() else {
            eprintln!("skipping: no working python interpreter (set SIGIL_PYTHON)");
            return;
        };
        let (client, tools) = McpClient::connect("echo_test", &py, &[server_path()])
            .await
            .expect("connect to echo server");

        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0].name, "echo");
        assert!(tools[0].description.contains("Echo"));
        assert!(tools[0].schema.get("type").is_some());

        // Call the tool.
        let result = client
            .call_tool("echo", serde_json::json!({"text": "hello sigil"}))
            .await
            .expect("call echo tool");
        assert_eq!(result, serde_json::json!("echo: hello sigil"));
    }

    #[tokio::test]
    async fn multiple_requests_route_correctly() {
        let Some(py) = python_cmd() else {
            eprintln!("skipping: no working python interpreter (set SIGIL_PYTHON)");
            return;
        };
        let (client, _) = McpClient::connect("echo_test2", &py, &[server_path()])
            .await
            .expect("connect");

        let client = std::sync::Arc::new(client);

        // Fire several requests concurrently; each must get its own reply.
        let mut handles = Vec::new();
        for i in 0..5 {
            let c = client.clone();
            handles.push(tokio::spawn(async move {
                c.call_tool("echo", serde_json::json!({"text": format!("msg{i}")}))
                    .await
                    .unwrap()
            }));
        }
        for (i, h) in handles.into_iter().enumerate() {
            let got = h.await.unwrap();
            assert!(got.as_str().unwrap().contains(&format!("msg{i}")));
        }
    }

    #[tokio::test]
    async fn lists_and_reads_resources() {
        let Some(py) = python_cmd() else {
            eprintln!("skipping: no working python interpreter (set SIGIL_PYTHON)");
            return;
        };
        let (client, _) = McpClient::connect("echo_res", &py, &[server_path()])
            .await
            .expect("connect");

        // resources/list → one resource.
        let resources = client.list_resources().await.expect("list resources");
        assert_eq!(resources.len(), 1);
        assert_eq!(
            resources[0].get("uri").and_then(|v| v.as_str()),
            Some("echo://greeting")
        );

        // resources/read → content.
        let text = client
            .read_resource("echo://greeting")
            .await
            .expect("read resource");
        assert!(text.contains("Hello from the echo server resource"));

        // Unknown URI → error.
        let err = client.read_resource("echo://nope").await;
        assert!(err.is_err());
    }

    #[tokio::test]
    async fn lists_and_gets_prompts() {
        let Some(py) = python_cmd() else {
            eprintln!("skipping: no working python interpreter (set SIGIL_PYTHON)");
            return;
        };
        let (client, _) = McpClient::connect("echo_prompt", &py, &[server_path()])
            .await
            .expect("connect");

        // prompts/list → one prompt.
        let prompts = client.list_prompts().await.expect("list prompts");
        assert_eq!(prompts.len(), 1);
        assert_eq!(
            prompts[0].get("name").and_then(|v| v.as_str()),
            Some("greet")
        );

        // prompts/get → rendered messages.
        let text = client.get_prompt("greet").await.expect("get prompt");
        assert!(text.contains("Please greet the user warmly"));

        // Unknown prompt → error.
        let err = client.get_prompt("nope").await;
        assert!(err.is_err());
    }

    mod sse_parse_tests {
        use crate::mcp::parse_sse_messages;
        use serde_json::json;

        #[test]
        fn parses_all_events_and_joins_multiline_data() {
            // Two events; the first carries a JSON payload split across two
            // `data:` lines (SSE multi-line data must be joined with '\n').
            let body = "event: message\n\
                    data: {\"id\": 7, \"result\": {\"a\":\n\
                    data:  1}}\n\n\
                    event: message\n\
                    data: {\"id\": 8, \"result\": {\"b\": 2}}\n\n";
            let msgs = parse_sse_messages(body);
            assert_eq!(msgs.len(), 2, "both events must parse: {msgs:?}");
            assert_eq!(msgs[0], json!({"id": 7, "result": {"a": 1}}));
            assert_eq!(msgs[1], json!({"id": 8, "result": {"b": 2}}));
        }

        #[test]
        fn notifications_before_response_are_separate_messages() {
            // A Streamable-HTTP server may send progress notifications
            // before the JSON-RPC response: callers must be able to pick the
            // response by id (the old first-data:-line parser matched the
            // notification instead).
            let body = "event: message\n\
                    data: {\"jsonrpc\": \"2.0\", \"method\": \"notifications/progress\", \"params\": {\"progress\": 0.5}}\n\n\
                    event: message\n\
                    data: {\"jsonrpc\": \"2.0\", \"id\": 42, \"result\": {\"ok\": true}}\n\n";
            let msgs = parse_sse_messages(body);
            assert_eq!(msgs.len(), 2);
            let resp = msgs
                .iter()
                .find(|m| m.get("id").and_then(serde_json::Value::as_u64) == Some(42))
                .expect("response with id 42 must be findable");
            assert_eq!(resp["result"]["ok"], json!(true));
        }

        #[test]
        fn data_without_space_and_nonjson_payloads() {
            // `data:x` (no leading space) is a valid SSE field; non-JSON
            // payloads (the [DONE] sentinel) are skipped, not fatal.
            let body = "data:{\"id\": 1}\n\ndata: [DONE]\n\n: keep-alive comment\ndata:\n\n";
            let msgs = parse_sse_messages(body);
            assert_eq!(msgs.len(), 1, "only the JSON event must parse: {msgs:?}");
            assert_eq!(msgs[0]["id"], json!(1));
        }

        #[test]
        fn no_data_lines_yields_empty() {
            assert!(parse_sse_messages("").is_empty());
            assert!(parse_sse_messages(": ping\n: ping\n\n").is_empty());
            assert!(parse_sse_messages("event: message\nid: 1\n\n").is_empty());
        }
    }

    /// The MCP child must see the public system-path vars (SystemRoot
    /// et al.) that `connect` passes through on Windows — the WSAEDISTRO
    /// (10106) fix — while NOT seeing a parent secret (env_clear policy).
    /// Live spawn, not a unit stub: the bug this guards was a dropped
    /// rebinding that unit reasoning could not catch.
    #[cfg(windows)]
    #[tokio::test]
    async fn child_sees_systemroot_but_not_parent_secrets() {
        let Some(py) = python_cmd() else {
            eprintln!("skipping: no working python interpreter (set SIGIL_PYTHON)");
            return;
        };
        let probe = r#"
import json, os, sys

def send(msg):
    sys.stdout.write(json.dumps(msg) + "\n")
    sys.stdout.flush()

for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    try:
        msg = json.loads(line)
    except Exception:
        continue
    method = msg.get("method", "")
    rid = msg.get("id")
    if method == "initialize":
        send({"jsonrpc": "2.0", "id": rid, "result": {
            "protocolVersion": "2024-11-05",
            "capabilities": {},
            "serverInfo": {"name": "envprobe", "version": "0"}}})
    elif method == "notifications/initialized":
        pass
    elif method == "tools/list":
        send({"jsonrpc": "2.0", "id": rid, "result": {"tools": [{
            "name": "env_probe", "description": "env probe",
            "inputSchema": {"type": "object", "properties": {}}}]}})
    elif method == "tools/call":
        env = os.environ
        text = "sysroot={0};secret={1}".format(
            "present" if env.get("SystemRoot") else "absent",
            "present" if env.get("SIGIL_MCP_TEST_SECRET") else "absent")
        send({"jsonrpc": "2.0", "id": rid, "result": {
            "content": [{"type": "text", "text": text}]}})
"#;
        let dir = std::env::temp_dir().join(format!("sigil-mcp-envprobe-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let server = dir.join("envprobe.py");
        std::fs::write(&server, probe).unwrap();

        unsafe { std::env::set_var("SIGIL_MCP_TEST_SECRET", "not-a-real-secret") };
        let (client, tools) =
            McpClient::connect("envprobe", &py, &[server.to_string_lossy().into_owned()])
                .await
                .expect("connect to envprobe server");
        let result = client.call_tool("env_probe", serde_json::json!({})).await;
        unsafe { std::env::remove_var("SIGIL_MCP_TEST_SECRET") };
        let _ = std::fs::remove_dir_all(&dir);

        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0].name, "env_probe");
        let value = result.unwrap();
        let text = value.as_str().expect("string tool result");
        assert!(
            text.contains("sysroot=present"),
            "SystemRoot must reach the MCP child (WSAEDISTRO fix): {text}"
        );
        assert!(
            text.contains("secret=absent"),
            "parent secrets must NOT reach the MCP child: {text}"
        );
    }
}

#[tokio::test]
async fn regression_http_sse_response_returns_before_eof() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut buffer = vec![0; 8192];
        let _ = socket.read(&mut buffer).await.unwrap();
        socket.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\n\r\n").await.unwrap();
        let event = "data: {\"method\":\"notifications/progress\"}\r\n\r\n: ping\r\n\r\ndata: {\"jsonrpc\":\"2.0\",\r\ndata: \"id\":1,\"result\":{\"ok\":true,\"text\":\"你好\"}}\r\n\r\n";
        for part in event.as_bytes().chunks(7) {
            socket
                .write_all(format!("{:x}\r\n", part.len()).as_bytes())
                .await
                .unwrap();
            socket.write_all(part).await.unwrap();
            socket.write_all(b"\r\n").await.unwrap();
            tokio::time::sleep(std::time::Duration::from_millis(1)).await;
        }
        std::future::pending::<()>().await;
    });
    let client = McpClient {
        name: "stream-test".into(),
        transport: super::McpTransport::Http {
            client: reqwest::Client::builder().no_proxy().build().unwrap(),
            url,
            token: None,
            session: std::sync::Mutex::new(None),
        },
        next_id: std::sync::atomic::AtomicU64::new(1),
    };
    let result = tokio::time::timeout(
        std::time::Duration::from_secs(1),
        client.request("test", serde_json::json!({})),
    )
    .await;
    server.abort();
    assert_eq!(
        result
            .expect("matching response must return before stream EOF")
            .unwrap(),
        serde_json::json!({"ok":true,"text":"你好"})
    );
}
