//! RED tests: the schema gate must sit on both paths.
//!
//! Path 1 — `create_lua_tool` (model-authored at runtime): a bad
//! `-- schema:` header must be refused *before* the file is written, so
//! the model gets an actionable error and the old (good) version is not
//! clobbered.
//! Path 2 — `LuaTool::new` (files discovered at startup): a file whose
//! schema is still broken after sanitize must not be registered, so it
//! never reaches the LLM endpoint.
//!
//! Docs: evolution-benchmark.md §12 — the Round-3 "poison tool" incident.

use serde_json::json;

use crate::tools::scripted::LuaTool;
use crate::tools::{Tool, evolve::CreateLuaToolTool};

fn fresh_dir(tag: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "sigil-schema-gate-{tag}-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn make_tool(dir: std::path::PathBuf) -> CreateLuaToolTool {
    CreateLuaToolTool {
        tools_dir: dir.clone(),
        harness_dir: Some(dir),
        register: Box::new(|_, _| {}),
        unregister: Box::new(|_| {}),
    }
}

// ---------------------------------------------------------------------------
// Path 1: create_lua_tool refuses a bad schema before writing.
// ---------------------------------------------------------------------------

#[tokio::test]
async fn create_rejects_prose_pattern_and_writes_nothing() {
    let dir = fresh_dir("create-prose");
    let tool = make_tool(dir.clone());

    let err = tool
        .run(&json!({
            "name": "probe",
            "code": concat!(
                "-- schema: {\"type\":\"object\",\"properties\":{\"x\":{\"type\":\"string\",\"pattern\":\"the value to pass\"}}}\n",
                "return function(args) return args.x end\n"
            )
        }))
        .await
        .expect_err("bad pattern must be refused");

    let msg = format!("{err:#}");
    assert!(
        msg.contains("pattern"),
        "error should name the offending field: {msg}"
    );
    assert!(!dir.join("probe.lua").exists(), "no file may be written");

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn create_rejects_unparseable_schema_json() {
    let dir = fresh_dir("create-json");
    let tool = make_tool(dir.clone());

    let err = tool
        .run(&json!({
            "name": "probe2",
            "code": "-- schema: {not json}\nreturn function(args) return 1 end\n"
        }))
        .await
        .expect_err("unparseable schema must be refused");

    let msg = format!("{err:#}").to_lowercase();
    assert!(msg.contains("json"), "error should mention JSON: {msg}");
    assert!(!dir.join("probe2.lua").exists());

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn create_rejects_required_naming_undeclared_property() {
    let dir = fresh_dir("create-required");
    let tool = make_tool(dir.clone());

    let err = tool
        .run(&json!({
            "name": "probe3",
            "code": concat!(
                "-- schema: {\"type\":\"object\",\"properties\":{\"x\":{\"type\":\"string\"}},\"required\":[\"x\",\"y\"]}\n",
                "return function(args) return args.x end\n"
            )
        }))
        .await
        .expect_err("required naming a missing property must be refused");
    assert!(format!("{err:#}").contains('y'));

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn create_accepts_valid_schema_and_writes() {
    let dir = fresh_dir("create-ok");
    let tool = make_tool(dir.clone());

    let out = tool
        .run(&json!({
            "name": "good",
            "code": concat!(
                "-- schema: {\"type\":\"object\",\"properties\":{\"x\":{\"type\":\"string\",\"pattern\":\"^[a-z]+$\"}},\"required\":[\"x\"]}\n",
                "-- test: {\"args\":{\"x\":\"one\"},\"expect\":\"one\"}\n",
                "-- test: {\"args\":{\"x\":\"two\"},\"expect\":\"two\"}\n",
                "return function(args) return args.x end\n"
            )
        }))
        .await
        .expect("valid schema must be accepted");
    assert!(!dir.join("good.lua").exists());
    assert!(crate::evolution::newest_candidate(&dir, "good").is_ok());
    assert!(out.text.contains("good"));

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn update_with_bad_schema_preserves_previous_version() {
    let dir = fresh_dir("update-bad");
    let tool = make_tool(dir.clone());

    // Good v1.
    tool.run(&json!({
        "name": "keeper",
        "code": "-- test: {\"args\":{},\"expect\":\"v1\"}\n-- test: {\"args\":{\"i\":1},\"expect\":\"v1\"}\nreturn function() return 'v1' end"
    }))
    .await
    .unwrap();
    let candidate = crate::evolution::newest_candidate(&dir, "keeper").unwrap();
    crate::evolution::promote(&dir, &dir, &candidate, &*tool.register).unwrap();
    let before = std::fs::read_to_string(dir.join("keeper.lua")).unwrap();

    // Bad v2: prose pattern.
    let err = tool
        .run(&json!({
            "name": "keeper",
            "action": "update",
            "code": concat!(
                "-- schema: {\"type\":\"object\",\"properties\":{\"x\":{\"type\":\"string\",\"pattern\":\"some text here\"}}}\n",
                "return function() return 'v2' end\n"
            )
        }))
        .await
        .expect_err("bad update must be refused");

    assert!(format!("{err:#}").contains("pattern"));
    let after = std::fs::read_to_string(dir.join("keeper.lua")).unwrap();
    assert_eq!(before, after, "the good version must survive a bad update");

    let _ = std::fs::remove_dir_all(&dir);
}

// ---------------------------------------------------------------------------
// Path 2: files discovered at startup whose schema is still broken are
// rejected by LuaTool::new (the registry then logs and skips them).
// ---------------------------------------------------------------------------

fn lua_runtime() -> std::sync::Arc<tokio::sync::Mutex<crate::lua::LuaRuntime>> {
    std::sync::Arc::new(tokio::sync::Mutex::new(
        crate::lua::LuaRuntime::new().unwrap(),
    ))
}

#[test]
fn discovered_tool_with_prose_pattern_is_not_registered() {
    let dir = fresh_dir("load-prose");
    let path = dir.join("poison.lua");
    std::fs::write(
        &path,
        concat!(
            "-- schema: {\"type\":\"object\",\"properties\":{\"q\":{\"type\":\"string\",\"pattern\":\"the search query\"}}}\n",
            "return function(args) return args.q end\n"
        ),
    )
    .unwrap();

    let err = match LuaTool::new("poison", &path, lua_runtime()) {
        Ok(_) => panic!("poison schema must not load"),
        Err(e) => e,
    };
    assert!(format!("{err:#}").contains("pattern"), "error: {err:#}");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn discovered_tool_with_valid_schema_still_loads() {
    let dir = fresh_dir("load-ok");
    let path = dir.join("fine.lua");
    std::fs::write(
        &path,
        concat!(
            "-- schema: {\"type\":\"object\",\"properties\":{\"q\":{\"type\":\"string\",\"pattern\":\"^[a-z_]+$\"}}}\n",
            "return function(args) return args.q end\n"
        ),
    )
    .unwrap();

    let tool = LuaTool::new("fine", &path, lua_runtime()).expect("valid schema loads");
    assert_eq!(
        tool.parameters()
            .pointer("/properties/q/pattern")
            .and_then(serde_json::Value::as_str),
        Some("^[a-z_]+$")
    );

    let _ = std::fs::remove_dir_all(&dir);
}
