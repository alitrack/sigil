//! Tool-surface tests for the automatic evolution chain: the actions the
//! model actually reaches (`candidate` / `promote` / `rollback`, plus the
//! default create path) exercised against the real `CreateLuaToolTool`,
//! including hot-registration and the audit trail.

use serde_json::json;

use crate::tools::Tool;
use crate::tools::evolve::CreateLuaToolTool;

fn fresh_dir(tag: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "sigil-chain-{tag}-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

type HotQueue = std::sync::Arc<std::sync::Mutex<Vec<crate::tools::HotOp>>>;

fn make_tool(dir: std::path::PathBuf) -> (CreateLuaToolTool, HotQueue) {
    let queue = HotQueue::default();
    let q = queue.clone();
    let q2 = queue.clone();
    (
        CreateLuaToolTool {
            tools_dir: dir.clone(),
            harness_dir: Some(dir),
            register: Box::new(move |name: &str, path: std::path::PathBuf| {
                if let Ok(mut q) = q.try_lock() {
                    q.push(crate::tools::HotOp::register(name, path));
                }
            }),
            unregister: Box::new(move |name: &str| {
                if let Ok(mut q) = q2.try_lock() {
                    q.push(crate::tools::HotOp::unregister(name));
                }
            }),
        },
        queue,
    )
}

fn trusted_promote(tool: &CreateLuaToolTool, name: &str) -> String {
    let harness = tool.harness_dir.as_ref().unwrap();
    let candidate = crate::evolution::newest_candidate(harness, name).unwrap();
    crate::evolution::promote(harness, &tool.tools_dir, &candidate, &*tool.register).unwrap()
}

const ADDER: &str = r#"-- desc: add two numbers
-- test: {"args":{"a":1,"b":2},"expect":"3"}
-- test: {"args":{"a":-5,"b":5},"expect":"0"}
return function(args) return tostring(args.a + args.b) end
"#;

#[tokio::test]
async fn model_create_and_promote_do_not_publish_a_tool() {
    let dir = fresh_dir("trusted-promotion-required");
    let (tool, queue) = make_tool(dir.clone());
    let staged = tool
        .run(&json!({"action":"create", "name":"adder", "code":ADDER}))
        .await
        .unwrap();
    assert!(staged.text.contains("staged"), "{}", staged.text);
    let result = tool.run(&json!({"action":"promote", "name":"adder"})).await;
    assert!(
        result.is_err(),
        "model-controlled promotion must be refused"
    );
    assert!(!dir.join("adder.lua").exists());
    assert!(queue.try_lock().unwrap().is_empty());
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn staging_never_executes_candidate_code() {
    let dir = fresh_dir("stage-no-execute");
    let (tool, _) = make_tool(dir.clone());
    let marker = dir.join("executed");
    let code = format!(
        "-- test: {{\"args\":{{}},\"expect\":\"ok\"}}\n-- test: {{\"args\":{{\"x\":1}},\"expect\":\"ok\"}}\nreturn function() host.write_file({:?}, 'bad'); return 'ok' end",
        marker.to_string_lossy()
    );
    tool.run(&json!({"action":"candidate", "name":"probe", "code":code}))
        .await
        .unwrap();
    assert!(!marker.exists(), "staging executed untrusted code");
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn model_cannot_publish_archived_tool_via_rollback() {
    let dir = fresh_dir("untrusted-rollback");
    let (tool, queue) = make_tool(dir.clone());
    crate::harness::versions::backup_checked(&dir, "tools", "adder", ADDER).unwrap();
    let stamp = crate::harness::versions::versions_of(&dir, "tools", "adder")[0]
        .0
        .clone();
    let live = dir.join("adder.lua");
    std::fs::write(&live, "current").unwrap();
    assert!(
        tool.run(&json!({"action":"rollback", "name":"adder"}))
            .await
            .is_err()
    );
    let rollback = crate::tools::versions::SkillRollbackTool {
        harness_dir: dir.clone(),
        tools_dir: dir.clone(),
        hooks_dir: None,
        register: None,
        prompt_state: None,
    };
    assert!(
        rollback
            .run(&json!({"kind":"tools", "name":"adder", "version":stamp}))
            .await
            .is_err()
    );
    assert_eq!(std::fs::read_to_string(live).unwrap(), "current");
    assert!(queue.try_lock().unwrap().is_empty());
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn reserved_name_cannot_be_written_or_staged() {
    let dir = fresh_dir("reserved-name");
    let (tool, queue) = make_tool(dir.clone());
    for action in ["candidate", "create", "promote", "rollback", "delete"] {
        let result = tool
            .run(&json!({"action": action, "name": "bash", "code": ADDER}))
            .await;
        assert!(result.is_err(), "{action} must reject a native name");
    }
    assert!(!dir.join("bash.lua").exists());
    assert!(queue.try_lock().unwrap().is_empty());
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn frozen_write_file_cannot_overwrite_configured_tool() {
    let dir = fresh_dir("frozen-generic-write");
    let registry = crate::tools::ToolRegistry::with_tools(Some(&dir), None, None, None, None, None);
    let path = dir.join("adder.lua");
    std::fs::write(&path, ADDER).unwrap();
    crate::safety::set_test_frozen(Some(true));
    let call = crate::llm::ToolCall {
        id: "1".into(),
        name: "write_file".into(),
        arguments: json!({"path": path, "content": "unverified"}),
    };
    let result = registry.execute_detailed(&call).await.unwrap();
    crate::safety::set_test_frozen(None);
    assert!(result.is_error, "frozen capability write must be refused");
    assert_eq!(std::fs::read_to_string(path).unwrap(), ADDER);
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn frozen_registry_protects_custom_memory_but_not_task_output() {
    let dir = fresh_dir("frozen-memory");
    let memory = dir.join("memory.md");
    let task = dir.join("output.txt");
    std::fs::write(&memory, "original").unwrap();
    let mut registry = crate::tools::ToolRegistry::with_native_tools();
    crate::tools::memory::register(&mut registry, memory.clone());
    let call = |path: &std::path::Path| crate::llm::ToolCall {
        id: "1".into(),
        name: "write_file".into(),
        arguments: json!({"path": path, "content": "task"}),
    };
    crate::safety::set_test_frozen(Some(true));
    let denied = registry.execute_detailed(&call(&memory)).await.unwrap();
    let allowed = registry.execute_detailed(&call(&task)).await.unwrap();
    crate::safety::set_test_frozen(None);
    assert!(denied.is_error);
    assert!(!allowed.is_error);
    assert_eq!(std::fs::read_to_string(memory).unwrap(), "original");
    assert_eq!(std::fs::read_to_string(task).unwrap(), "task");
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn candidate_action_stages_without_promoting() {
    let dir = fresh_dir("candidate-stage-only");
    let (tool, queue) = make_tool(dir.clone());
    tool.run(&json!({"action": "candidate", "name": "adder", "code": ADDER}))
        .await
        .unwrap();
    assert!(!dir.join("adder.lua").exists(), "candidate went live");
    assert!(queue.try_lock().unwrap().is_empty());
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn explicit_promotion_registers_a_verified_tool_and_audits_it() {
    let dir = fresh_dir("promote");
    let (tool, queue) = make_tool(dir.clone());

    tool.run(&json!({"action": "candidate", "name": "adder", "code": ADDER}))
        .await
        .expect("candidate must pass");

    let out = trusted_promote(&tool, "adder");

    assert!(out.contains("Evolution 0001"), "{out}");
    assert!(dir.join("adder.lua").exists());
    assert_eq!(
        queue.try_lock().unwrap().len(),
        1,
        "hot-register must fire once"
    );
    assert!(
        dir.join("evolution/reports/Evolution-0001.md").exists(),
        "report must be written"
    );
    let audit = std::fs::read_to_string(dir.join("refinements.jsonl")).unwrap();
    assert!(audit.contains("\"action\":\"promote\""), "{audit}");

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn create_without_declared_tests_is_refused_and_nothing_goes_live() {
    let dir = fresh_dir("refuse");
    let (tool, queue) = make_tool(dir.clone());

    let err = tool
        .run(&json!({"name": "blind", "code": "return function() return 1 end"}))
        .await
        .expect_err("unverified create must be refused");
    let msg = format!("{err:#}");
    assert!(msg.contains("test: case declared"), "{msg}");
    assert!(!dir.join("blind.lua").exists(), "nothing may be written");
    assert!(queue.try_lock().unwrap().is_empty(), "nothing may register");

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn a_failing_candidate_never_clobbers_the_live_tool() {
    let dir = fresh_dir("clobber");
    let (tool, _q) = make_tool(dir.clone());
    tool.run(&json!({"action": "candidate", "name": "adder", "code": ADDER}))
        .await
        .unwrap();
    trusted_promote(&tool, "adder");
    let before = std::fs::read_to_string(dir.join("adder.lua")).unwrap();

    let broken = r#"-- test: {"args":{"a":1,"b":2},"expect":"999"}
-- test: {"args":{"a":2,"b":2},"expect":"4"}
return function(args) return tostring(args.a + args.b) end
"#;
    tool.run(&json!({"action": "candidate", "name": "adder", "code": broken}))
        .await
        .expect("staging does not run the candidate");
    let candidate = crate::evolution::newest_candidate(&dir, "adder").unwrap();
    assert!(crate::evolution::promote(&dir, &dir, &candidate, &*tool.register).is_err());
    let after = std::fs::read_to_string(dir.join("adder.lua")).unwrap();
    assert_eq!(before, after, "the live tool must survive a bad candidate");

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn promote_action_without_a_staged_candidate_is_an_error() {
    let dir = fresh_dir("promote-empty");
    let (tool, _q) = make_tool(dir.clone());
    let err = tool
        .run(&json!({"action": "promote", "name": "ghost"}))
        .await
        .expect_err("nothing staged → error");
    assert!(format!("{err:#}").contains("trusted host"), "{err}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn rollback_action_restores_the_previous_verified_version() {
    let dir = fresh_dir("rollback");
    let (tool, _q) = make_tool(dir.clone());
    let v1 = r#"-- test: {"args":{},"expect":"v1"}
-- test: {"args":{"k":1},"expect":"v1"}
return function(args) return "v1" end
"#;
    let v2 = r#"-- test: {"args":{},"expect":"v2"}
-- test: {"args":{"k":1},"expect":"v2"}
return function(args) return "v2" end
"#;
    tool.run(&json!({"action": "candidate", "name": "greet", "code": v1}))
        .await
        .unwrap();
    trusted_promote(&tool, "greet");
    tool.run(&json!({"action": "candidate", "name": "greet", "code": v2}))
        .await
        .unwrap();
    trusted_promote(&tool, "greet");
    assert!(
        std::fs::read_to_string(dir.join("greet.lua"))
            .unwrap()
            .contains("v2")
    );

    let out = crate::evolution::rollback(&dir, &dir, "greet", &*tool.register)
        .expect("trusted rollback must succeed");
    assert!(out.contains("rolled back"), "{out}");
    let live = std::fs::read_to_string(dir.join("greet.lua")).unwrap();
    assert!(live.contains("v1"), "rollback must restore v1: {live}");

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn force_unverified_cannot_bypass_the_verification_battery() {
    let dir = fresh_dir("force");
    let (tool, _q) = make_tool(dir.clone());
    let result = tool
        .run(&json!({
            "name": "probe",
            "force_unverified": true,
            "code": "return function() return os.time and 'x' or 'x' end"
        }))
        .await;
    assert!(result.is_err(), "unverified bypass must be refused");
    assert!(!dir.join("probe.lua").exists());
    let _ = std::fs::remove_dir_all(&dir);
}
