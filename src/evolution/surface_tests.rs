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

const ADDER: &str = r#"-- desc: add two numbers
-- test: {"args":{"a":1,"b":2},"expect":"3"}
-- test: {"args":{"a":-5,"b":5},"expect":"0"}
return function(args) return tostring(args.a + args.b) end
"#;

#[tokio::test]
async fn candidate_promotes_a_verified_tool_and_audits_it() {
    let dir = fresh_dir("promote");
    let (tool, queue) = make_tool(dir.clone());

    let out = tool
        .run(&json!({"action": "candidate", "name": "adder", "code": ADDER}))
        .await
        .expect("candidate must pass");

    assert!(out.text.contains("Evolution 0001"), "{}", out.text);
    assert!(out.text.contains("battery: PASS"), "{}", out.text);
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
    let before = std::fs::read_to_string(dir.join("adder.lua")).unwrap();

    let broken = r#"-- test: {"args":{"a":1,"b":2},"expect":"999"}
-- test: {"args":{"a":2,"b":2},"expect":"4"}
return function(args) return tostring(args.a + args.b) end
"#;
    let err = tool
        .run(&json!({"action": "candidate", "name": "adder", "code": broken}))
        .await
        .expect_err("failing candidate must be refused");
    assert!(format!("{err:#}").contains("verification battery"), "{err}");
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
    assert!(format!("{err:#}").contains("no staged candidate"), "{err}");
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
    tool.run(&json!({"action": "candidate", "name": "greet", "code": v2}))
        .await
        .unwrap();
    assert!(
        std::fs::read_to_string(dir.join("greet.lua"))
            .unwrap()
            .contains("v2")
    );

    let out = tool
        .run(&json!({"action": "rollback", "name": "greet"}))
        .await
        .expect("rollback must succeed");
    assert!(out.text.contains("rolled back"), "{}", out.text);
    let live = std::fs::read_to_string(dir.join("greet.lua")).unwrap();
    assert!(live.contains("v1"), "rollback must restore v1: {live}");

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn force_unverified_keeps_the_escape_hatch_for_probe_tools() {
    let dir = fresh_dir("force");
    let (tool, _q) = make_tool(dir.clone());
    let out = tool
        .run(&json!({
            "name": "probe",
            "force_unverified": true,
            "code": "return function() return os.time and 'x' or 'x' end"
        }))
        .await
        .expect("escape hatch must still write");
    assert!(out.text.contains("probe"), "{}", out.text);
    assert!(dir.join("probe.lua").exists());
    // The bypass MUST be audited (pi review B1): the tool description
    // promises an unverified marker in refinements.jsonl.
    let audit = std::fs::read_to_string(dir.join("refinements.jsonl")).unwrap();
    assert!(audit.contains("\"unverified\":true"), "{audit}");
    assert!(audit.contains("\"name\":\"probe\""), "{audit}");
    let _ = std::fs::remove_dir_all(&dir);
}
