//! Tests for the automatic evolution chain (candidate → evaluate → promote → rollback).

use super::*;
use serde_json::json;

fn tmp(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "sigil-evo-{tag}-{}-{:?}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .subsec_nanos()
    ));
    std::fs::create_dir_all(&dir).expect("mkdir tmp");
    dir
}

const GOOD_TOOL: &str = r#"-- desc: add two numbers
-- schema: {"type":"object","properties":{"a":{"type":"number"},"b":{"type":"number"}},"required":["a","b"]}
-- test: {"args":{"a":1,"b":2},"expect":"3"}
-- test: {"args":{"a":-5,"b":5},"expect":"0"}
return function(args)
  return tostring(args.a + args.b)
end
"#;

#[test]
fn report_finalize_failure_is_reported_after_live_promotion() {
    let dir = tmp("report-finalization");
    let tools = dir.join("tools");
    std::fs::create_dir_all(&tools).unwrap();
    let cand = stage(&dir, "adder", GOOD_TOOL).unwrap();
    let report_path = reports_dir(&dir).join(format!("Evolution-{:04}.md", cand.id));
    std::fs::create_dir_all(&report_path).unwrap();
    let message = promote(&dir, &tools, &cand, &|_, _| {}).unwrap();
    assert_eq!(
        std::fs::read_to_string(tools.join("adder.lua")).unwrap(),
        GOOD_TOOL
    );
    assert!(message.contains("report finalization failed"), "{message}");
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn promotion_report_failure_preserves_live_tool() {
    let dir = tmp("report-failure");
    let tools = dir.join("tools");
    std::fs::create_dir_all(&tools).unwrap();
    let live = tools.join("adder.lua");
    std::fs::write(&live, "old").unwrap();
    let cand = stage(&dir, "adder", GOOD_TOOL).unwrap();
    std::fs::write(reports_dir(&dir), "blocks report directory").unwrap();
    let registered = std::sync::atomic::AtomicBool::new(false);
    assert!(
        promote(&dir, &tools, &cand, &|_, _| {
            registered.store(true, std::sync::atomic::Ordering::SeqCst);
        })
        .is_err()
    );
    assert_eq!(std::fs::read_to_string(live).unwrap(), "old");
    assert!(!registered.load(std::sync::atomic::Ordering::SeqCst));
}

#[test]
fn promotion_backup_failure_preserves_live_tool() {
    let dir = tmp("backup-failure");
    let tools = dir.join("tools");
    std::fs::create_dir_all(&tools).unwrap();
    let live = tools.join("adder.lua");
    std::fs::write(&live, "old").unwrap();
    std::fs::write(tools.join("versions"), "blocks backup directory").unwrap();
    let cand = stage(&dir, "adder", GOOD_TOOL).unwrap();
    assert!(promote(&dir, &tools, &cand, &|_, _| {}).is_err());
    assert_eq!(std::fs::read_to_string(live).unwrap(), "old");
}

#[test]
fn parse_cases_reads_every_declared_case() {
    let cases = parse_cases(GOOD_TOOL).expect("cases");
    assert_eq!(cases.len(), 2);
    assert_eq!(cases[0].expect, "3");
    assert_eq!(cases[1].args, json!({"a": -5, "b": 5}));
}

#[test]
fn parse_cases_refuses_a_candidate_without_tests() {
    let code = "-- desc: untested\nreturn function(args) return \"x\" end\n";
    let err = parse_cases(code).expect_err("must refuse untested tool");
    assert!(err.contains("test: case declared"), "{err}");
}

#[test]
fn parse_cases_requires_two_distinct_cases() {
    let one = "-- test: {\"args\":{},\"expect\":\"x\"}\nreturn function(args) return \"x\" end\n";
    let err = parse_cases(one).expect_err("single case must be refused");
    assert!(err.contains("at least 2"), "{err}");
}

#[test]
fn parse_cases_ignores_test_lines_in_the_body() {
    // A `-- test:` after the first real statement is a comment in the
    // function body, not a declaration.
    let code = "-- test: {\"args\":{},\"expect\":\"a\"}\n-- test: {\"args\":{\"k\":1},\"expect\":\"a\"}\nreturn function(args)\n  -- test: {\"args\":{},\"expect\":\"b\"}\n  return \"a\"\nend\n";
    let cases = parse_cases(code).expect("cases");
    assert_eq!(cases.len(), 2);
    assert_eq!(cases[0].expect, "a");
}

#[test]
fn parse_cases_rejects_duplicate_args() {
    let code = "-- test: {\"args\":{\"x\":1},\"expect\":\"1\"}\n-- test: {\"args\":{\"x\":1},\"expect\":\"1\"}\nreturn function(args) return tostring(args.x) end\n";
    let err = parse_cases(code).expect_err("identical cases must be refused");
    assert!(err.contains("distinct args"), "{err}");
}

#[test]
fn parse_cases_rejects_malformed_json() {
    let code = "-- test: {args:{}}\nreturn function(args) return \"x\" end\n";
    assert!(parse_cases(code).is_err());
}

#[test]
fn parse_cases_rejects_missing_expect() {
    let code = "-- test: {\"args\":{}}\nreturn function(args) return \"x\" end\n";
    let err = parse_cases(code).expect_err("must reject");
    assert!(err.contains("expect"), "{err}");
}

#[test]
fn stage_writes_a_candidate_file_and_keeps_ids_monotonic() {
    let dir = tmp("stage");
    let a = stage(&dir, "adder", GOOD_TOOL).expect("stage a");
    let b = stage(&dir, "adder2", GOOD_TOOL).expect("stage b");
    assert_eq!(a.id, 1);
    assert_eq!(b.id, 2);
    assert!(a.path.exists());
    assert!(a.path.to_string_lossy().contains("0001-adder"));
}

#[test]
fn concurrent_different_names_never_share_candidate_id() {
    let dir = tmp("distinct-id-race");
    let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
    let mut handles = Vec::new();
    for name in ["alpha", "beta"] {
        let barrier = barrier.clone();
        let dir = dir.clone();
        handles.push(std::thread::spawn(move || {
            let mut first = true;
            stage_with_allocation_hook(&dir, name, GOOD_TOOL, || {
                if first {
                    first = false;
                    barrier.wait();
                }
            })
            .unwrap()
        }));
    }
    let a = handles.remove(0).join().unwrap();
    let b = handles.remove(0).join().unwrap();
    assert_ne!(
        a.id, b.id,
        "reports and promotion markers use candidate IDs globally"
    );
    assert_ne!(a.path, b.path);
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn abandoned_id_reservation_is_not_a_candidate_and_is_not_reused() {
    let dir = tmp("abandoned-id");
    let reservations = evolution_root(&dir).join("candidate-ids");
    std::fs::create_dir_all(&reservations).unwrap();
    std::fs::write(reservations.join("0001.claim"), "").unwrap();
    assert!(newest_candidate(&dir, "alpha").is_err());
    let candidate = stage(&dir, "alpha", GOOD_TOOL).unwrap();
    assert_eq!(candidate.id, 2);
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn candidate_id_process_worker() {
    let Some(dir) = std::env::var_os("SIGIL_TEST_ID_RACE_DIR") else {
        return;
    };
    let name = std::env::var("SIGIL_TEST_ID_RACE_NAME").unwrap();
    let root = std::path::PathBuf::from(dir);
    let mut first = true;
    let candidate = stage_with_allocation_hook(&root, &name, GOOD_TOOL, || {
        if !first {
            return;
        }
        first = false;
        std::fs::write(root.join(format!("ready-{name}")), "ready").unwrap();
        let until = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while !(root.join("ready-alpha").exists() && root.join("ready-beta").exists()) {
            assert!(
                std::time::Instant::now() < until,
                "other process never reached reservation"
            );
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
    })
    .unwrap();
    std::fs::write(
        root.join(format!("result-{name}")),
        candidate.id.to_string(),
    )
    .unwrap();
}

#[test]
fn concurrent_processes_reserve_distinct_ids_for_distinct_names() {
    let dir = tmp("process-id-race");
    std::fs::create_dir_all(&dir).unwrap();
    let exe = std::env::current_exe().unwrap();
    let mut children = Vec::new();
    for name in ["alpha", "beta"] {
        children.push(
            std::process::Command::new(&exe)
                .args([
                    "--exact",
                    "evolution::tests::candidate_id_process_worker",
                    "--nocapture",
                ])
                .env("SIGIL_TEST_ID_RACE_DIR", &dir)
                .env("SIGIL_TEST_ID_RACE_NAME", name)
                .stdout(std::process::Stdio::null())
                .spawn()
                .unwrap(),
        );
    }
    for mut child in children {
        assert!(child.wait().unwrap().success());
    }
    let a = std::fs::read_to_string(dir.join("result-alpha")).unwrap();
    let b = std::fs::read_to_string(dir.join("result-beta")).unwrap();
    assert_ne!(a, b);
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn evaluate_passes_a_good_candidate() {
    let dir = tmp("eval-good");
    let cand = stage(&dir, "adder", GOOD_TOOL).expect("stage");
    let report = evaluate(&cand);
    assert!(report.passed(), "{}", report.summary());
    assert_eq!(report.cases.len(), 2);
    assert!(report.cases.iter().all(|c| c.ok));
}

#[test]
fn evaluate_fails_when_output_does_not_match() {
    // expect says 99 but the tool returns 3.
    let code = r#"-- test: {"args":{"a":1,"b":2},"expect":"99"}
-- test: {"args":{"a":2,"b":3},"expect":"5"}
return function(args) return tostring(args.a + args.b) end
"#;
    let dir = tmp("eval-mismatch");
    let cand = stage(&dir, "adder", code).expect("stage");
    let report = evaluate(&cand);
    assert!(!report.passed());
    assert!(
        report.cases[0].detail.contains("expected substring"),
        "{:?}",
        report.cases
    );
}

#[test]
fn evaluate_fails_on_a_poison_schema() {
    // Round-3 class: valid JSON, but `pattern` holds prose.
    let code = r#"-- schema: {"type":"object","properties":{"name":{"type":"string","pattern":"the name of the file"}}}
-- test: {"args":{"name":"x"},"expect":"x"}
-- test: {"args":{"name":"y"},"expect":"y"}
return function(args) return tostring(args.name) end
"#;
    let dir = tmp("eval-schema");
    let cand = stage(&dir, "poison", code).expect("stage");
    let report = evaluate(&cand);
    assert!(!report.schema_ok);
    assert!(!report.passed());
    assert!(
        report.errors.iter().any(|e| e.contains("schema rejected")),
        "{:?}",
        report.errors
    );
}

#[test]
fn evaluate_fails_when_the_tool_does_not_load() {
    let code = "-- test: {\"args\":{},\"expect\":\"x\"}\n-- test: {\"args\":{\"k\":1},\"expect\":\"x\"}\nreturn 42\n";
    let dir = tmp("eval-load");
    // parse_cases ok, but the file does not return a function.
    let cand = stage(&dir, "broken", code).expect("stage");
    let report = evaluate(&cand);
    assert!(!report.passed());
    assert!(
        report.errors.iter().any(|e| e.contains("did not load")),
        "{:?}",
        report.errors
    );
}

#[test]
fn evaluate_fails_on_non_deterministic_output() {
    let code = "-- test: {\"args\":{},\"expect\":\".\"}\n-- test: {\"args\":{\"k\":1},\"expect\":\".\"}\nreturn function(args) return math.random(1, 1000000) end\n";
    let dir = tmp("eval-random");
    let cand = stage(&dir, "rand", code).expect("stage");
    let report = evaluate(&cand);
    assert!(!report.passed(), "{}", report.summary());
}

#[test]
fn promote_writes_live_tool_archives_previous_and_logs() {
    let dir = tmp("promote");
    let tools = dir.join("tools");
    std::fs::create_dir_all(&tools).unwrap();
    std::fs::write(
        tools.join("adder.lua"),
        "return function(args) return 'old' end",
    )
    .unwrap();

    let cand = stage(&dir, "adder", GOOD_TOOL).expect("stage");
    let registered = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let reg = registered.clone();
    let hook = move |name: &str, _p: PathBuf| {
        reg.lock().unwrap().push(name.to_string());
    };
    let text = promote(&dir, &tools, &cand, &hook).expect("promote");

    assert!(text.contains("Evolution 0001"), "{text}");
    let live = std::fs::read_to_string(tools.join("adder.lua")).unwrap();
    assert!(live.contains("tostring(args.a + args.b)"));
    assert_eq!(registered.lock().unwrap().len(), 1);
    // previous version archived under tools/versions/tools/
    let archived = crate::harness::versions::versions_of(&tools, "tools", "adder");
    assert_eq!(archived.len(), 1, "previous content must be archived");
    // report + audit
    let report = reports_dir(&dir).join("Evolution-0001.md");
    assert!(report.exists());
    let body = std::fs::read_to_string(&report).unwrap();
    assert!(body.contains("PROMOTED"));
    assert!(body.contains("rollback: unavailable"));
    let audit = std::fs::read_to_string(dir.join("refinements.jsonl")).unwrap();
    assert!(audit.contains("\"action\":\"promote\""));
}

#[test]
fn promote_refuses_a_failing_candidate_and_writes_nothing() {
    let code = r#"-- test: {"args":{"a":1,"b":2},"expect":"99"}
-- test: {"args":{"a":2,"b":3},"expect":"5"}
return function(args) return tostring(args.a + args.b) end
"#;
    let dir = tmp("promote-fail");
    let tools = dir.join("tools");
    std::fs::create_dir_all(&tools).unwrap();
    let cand = stage(&dir, "adder", code).expect("stage");
    let err = promote(&dir, &tools, &cand, &|_: &str, _p: PathBuf| {}).expect_err("must refuse");
    assert!(err.to_string().contains("failed the battery"), "{err}");
    assert!(!tools.join("adder.lua").exists(), "nothing may be written");
}

#[test]
fn promote_reruns_the_battery_so_a_stale_pass_cannot_smuggle_code() {
    let dir = tmp("promote-stale");
    let tools = dir.join("tools");
    std::fs::create_dir_all(&tools).unwrap();
    let cand = stage(&dir, "adder", GOOD_TOOL).expect("stage");
    // Tamper with the staged file after staging: promote must read disk.
    let broken = GOOD_TOOL.replace("tostring(args.a + args.b)", "\"nope\"");
    std::fs::write(&cand.path, broken).unwrap();
    let err = promote(&dir, &tools, &cand, &|_: &str, _p: PathBuf| {})
        .expect_err("must refuse tampered candidate");
    assert!(err.to_string().contains("failed the battery"), "{err}");
}

#[test]
fn rollback_restores_the_newest_archived_version() {
    let dir = tmp("rollback");
    let tools = dir.join("tools");
    std::fs::create_dir_all(&tools).unwrap();
    std::fs::write(
        tools.join("adder.lua"),
        "return function(args) return 'v1' end",
    )
    .unwrap();
    // Promote v2 (archives v1).
    let cand = stage(&dir, "adder", GOOD_TOOL).expect("stage");
    promote(&dir, &tools, &cand, &|_: &str, _p: PathBuf| {}).expect("promote");

    let restored = rollback(&dir, &tools, "adder", &|_: &str, _p: PathBuf| {}).expect("rollback");
    assert!(restored.contains("rolled back"), "{restored}");
    let live = std::fs::read_to_string(tools.join("adder.lua")).unwrap();
    assert!(
        live.contains("'v1'"),
        "rollback must restore the archived body: {live}"
    );
}

#[test]
fn rollback_without_history_is_an_error() {
    let dir = tmp("rollback-empty");
    let tools = dir.join("tools");
    std::fs::create_dir_all(&tools).unwrap();
    let err = rollback(&dir, &tools, "ghost", &|_: &str, _p: PathBuf| {}).expect_err("must fail");
    assert!(err.to_string().contains("no archived version"), "{err}");
}

#[test]
fn report_is_written_with_a_markdown_table() {
    let dir = tmp("report");
    let cand = stage(&dir, "adder", GOOD_TOOL).expect("stage");
    let report = evaluate(&cand);
    let path = write_report(&dir, cand.id, &cand.name, "EVAL", &report).expect("report");
    let body = std::fs::read_to_string(path).unwrap();
    assert!(body.starts_with("# Evolution 0001"));
    assert!(body.contains("| # | ok | detail |"));
    assert!(body.contains("battery: PASS"));
}
