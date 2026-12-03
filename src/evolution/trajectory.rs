//! Pre-dream Phase A — distill improvement signals from session logs.
//!
//! Scans the session directory (`~/.sigil/sessions/*.jsonl`, the Phase 63
//! typed event stream) and extracts three deterministic, audit-grade signal
//! families:
//!
//! 1. `tool_failures`   — the same tool failing `FAIL_RUN`+ times in a row
//! 2. `repeated_calls`  — the same (tool, args) pair invoked `REPEAT_RUN`+
//!    times (the "exploration tax" the latency-attribution work measured)
//! 3. `user_correction` — approval-gate rejections of the same tool
//!
//! Only mechanically decidable evidence is collected. Every signal carries
//! `session_id:line` pointers into the source JSONL so the human review
//! (Phase C) can verify each claim without trusting the synthesizer
//! (Phase B). Fuzzy "the user sounded annoyed" heuristics are deliberately
//! out of scope — a lane that invents evidence is worse than a quiet one.

use std::collections::HashMap;
use std::path::Path;

use crate::session::Event;

/// Cap evidence pointers per signal — the digest must stay prompt-sized.
pub const MAX_EVIDENCE: usize = 5;
/// Consecutive failures of one tool before it becomes a signal.
pub const FAIL_RUN: usize = 3;
/// Identical (tool, args) repeats before it becomes a signal.
pub const REPEAT_RUN: usize = 3;
/// Approval rejections of one tool before it becomes a signal.
pub const REJECT_RUN: usize = 2;
/// Most recent session files considered by default (names are timestamps,
/// so lexicographic order is chronological).
pub const DEFAULT_SESSION_WINDOW: usize = 20;

/// One distilled signal, with `session_id:line` evidence pointers.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct Signal {
    /// `"tool_failures"` | `"repeated_calls"` | `"user_correction"`.
    pub kind: String,
    /// Tool name the signal is about.
    pub subject: String,
    /// How many times the pattern fired in the scanned window.
    pub count: usize,
    /// One-line human summary (what exactly repeated / why it matters).
    pub detail: String,
    /// `session_id:line` pointers, oldest first, capped at `MAX_EVIDENCE`
    /// (newest kept when capping).
    pub evidence: Vec<String>,
    /// Short excerpts, same order and length as `evidence`.
    pub excerpts: Vec<String>,
}

/// Result of one scan pass over the session directory.
#[derive(Debug, Default, PartialEq, serde::Serialize)]
pub struct Digest {
    /// Number of session files actually parsed (≥1 event understood).
    pub sessions_scanned: usize,
    /// Total JSONL events parsed across those files.
    pub events_scanned: usize,
    pub signals: Vec<Signal>,
}

impl Digest {
    /// A quiet day: nothing worth synthesizing from.
    pub fn is_empty(&self) -> bool {
        self.signals.is_empty()
    }
}

fn excerpt(text: &str, max: usize) -> String {
    let one_line: String = text
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    if one_line.chars().count() <= max {
        return one_line;
    }
    let cut: String = one_line.chars().take(max).collect();
    format!("{cut}…")
}

/// Keep at most `MAX_EVIDENCE` pointers, newest last: drop the OLDEST
/// overflow entries so the evidence window slides toward recent behavior.
fn push_evidence(signal: &mut Signal, sid: &str, line: usize, text: &str) {
    signal.evidence.push(format!("{sid}:{line}"));
    signal.excerpts.push(excerpt(text, 160));
    if signal.evidence.len() > MAX_EVIDENCE {
        signal.evidence.remove(0);
        signal.excerpts.remove(0);
    }
}

/// `(session_id, line_no, excerpt)` — one piece of evidence, pointing at a
/// replayable location in the session JSONL.
type Evidence = Vec<(String, usize, String)>;

/// Scan the `window` newest session files and distill signals.
///
/// Unparseable lines are skipped (legacy or partially written files must
/// not kill the lane); `events_scanned` counts what was understood.
pub fn scan(sessions_dir: &Path, window: usize) -> std::io::Result<Digest> {
    let mut files: Vec<String> = std::fs::read_dir(sessions_dir)?
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().into_string().ok()?;
            name.ends_with(".jsonl").then_some(name)
        })
        .collect();
    files.sort();
    if files.len() > window {
        files.drain(..files.len() - window);
    }

    // tool -> (current consecutive-failure run, evidence so far).
    let mut fail_run: HashMap<String, (usize, Evidence)> = HashMap::new();
    // (tool, args) -> (count, evidence) — identical repeats.
    let mut repeats: HashMap<(String, String), (usize, Evidence)> = HashMap::new();
    // tool -> approval rejections.
    let mut rejects: HashMap<String, Evidence> = HashMap::new();

    let mut digest = Digest::default();
    let mut all_signals: Vec<Signal> = Vec::new();
    for file in &files {
        let sid = file.trim_end_matches(".jsonl").to_string();
        let content = match std::fs::read_to_string(sessions_dir.join(file)) {
            Ok(c) => c,
            Err(_) => continue,
        };
        let mut parsed_here = 0usize;
        for (idx, line) in content.lines().enumerate() {
            if line.trim().is_empty() {
                continue;
            }
            let Ok(event) = serde_json::from_str::<Event>(line) else {
                continue;
            };
            parsed_here += 1;
            let line_no = idx + 1;
            match event {
                Event::ToolResult {
                    name, ok, output, ..
                } => {
                    if ok {
                        fail_run.remove(&name);
                    } else {
                        let entry = fail_run.entry(name.clone()).or_insert((0, Vec::new()));
                        entry.0 += 1;
                        entry
                            .1
                            .push((sid.clone(), line_no, format!("{name} failed: {output}")));
                    }
                }
                Event::ToolCall { name, args, .. } => {
                    let entry = repeats
                        .entry((name.clone(), args.clone()))
                        .or_insert((0, Vec::new()));
                    entry.0 += 1;
                    entry.1.push((
                        sid.clone(),
                        line_no,
                        format!("{name}({})", excerpt(&args, 100)),
                    ));
                }
                Event::Approval {
                    name,
                    decision,
                    reason,
                    args,
                    ..
                } if decision.ends_with("rejected") => {
                    let note =
                        reason.unwrap_or_else(|| format!("rejected: {}", excerpt(&args, 80)));
                    rejects
                        .entry(name.clone())
                        .or_default()
                        .push((sid.clone(), line_no, note));
                }
                _ => {}
            }
        }
        if parsed_here > 0 {
            digest.sessions_scanned += 1;
            digest.events_scanned += parsed_here;
        }
        // Harvest within-session signals NOW: "consecutive" is a
        // within-session property, and leaving the runs in the map until
        // after the loop would silently keep only the last file's state.
        for (name, (run, evidence)) in fail_run.drain() {
            if run >= FAIL_RUN {
                let mut signal = Signal {
                    kind: "tool_failures".into(),
                    subject: name,
                    count: run,
                    detail: format!(
                        "{run} consecutive failures — wrapper/schema/args likely wrong"
                    ),
                    evidence: Vec::new(),
                    excerpts: Vec::new(),
                };
                let skip = evidence.len().saturating_sub(MAX_EVIDENCE);
                for (esid, line, text) in evidence.iter().skip(skip) {
                    push_evidence(&mut signal, esid, *line, text);
                }
                all_signals.push(signal);
            }
        }
    }
    for ((name, args), (count, evidence)) in repeats {
        if count >= REPEAT_RUN {
            let mut signal = Signal {
                kind: "repeated_calls".into(),
                subject: name,
                count,
                detail: format!(
                    "same args ({}) tried {count}× — the tool should remember or ask",
                    excerpt(&args, 60)
                ),
                evidence: Vec::new(),
                excerpts: Vec::new(),
            };
            let skip = evidence.len().saturating_sub(MAX_EVIDENCE);
            for (sid, line, text) in evidence.iter().skip(skip) {
                push_evidence(&mut signal, sid, *line, text);
            }
            all_signals.push(signal);
        }
    }
    for (name, evidence) in rejects {
        if evidence.len() >= REJECT_RUN {
            let mut signal = Signal {
                kind: "user_correction".into(),
                subject: name,
                count: evidence.len(),
                detail: format!(
                    "{} approval rejections — the model keeps proposing something the user vetoes",
                    evidence.len()
                ),
                evidence: Vec::new(),
                excerpts: Vec::new(),
            };
            let skip = evidence.len().saturating_sub(MAX_EVIDENCE);
            for (sid, line, text) in evidence.iter().skip(skip) {
                push_evidence(&mut signal, sid, *line, text);
            }
            all_signals.push(signal);
        }
    }
    // Deterministic order: kind, heaviest first, subject last.
    all_signals.sort_by(|a, b| {
        a.kind
            .cmp(&b.kind)
            .then(b.count.cmp(&a.count))
            .then(a.subject.cmp(&b.subject))
    });
    digest.signals = all_signals;
    Ok(digest)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    /// Temp sessions dir, named after the process so concurrent tests never
    /// collide (same pattern as evolution/tests.rs).
    fn tmp_sessions(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "sigil-predream-trajectory-{tag}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("mkdir");
        dir
    }

    fn write_session(sessions: &Path, name: &str, events: &[String]) {
        let mut f = std::fs::File::create(sessions.join(name)).expect("create");
        for e in events {
            writeln!(f, "{e}").expect("write");
        }
    }

    fn tool_call(id: &str, name: &str, args: &str) -> String {
        format!(r#"{{"e":"tool_call","id":"{id}","name":"{name}","args":{args},"revert_key":""}}"#)
    }

    fn tool_result(name: &str, ok: bool, output: &str) -> String {
        let ok_s = if ok { "true" } else { "false" };
        format!(r#"{{"e":"tool_result","id":"","name":"{name}","ok":{ok_s},"output":"{output}"}}"#)
    }

    fn approval(name: &str, decision: &str, reason: &str) -> String {
        format!(
            r#"{{"e":"approval","name":"{name}","args":"{{}}","decision":"{decision}","reason":"{reason}"}}"#
        )
    }

    #[test]
    fn consecutive_failures_become_a_signal_and_success_resets() {
        let sessions = tmp_sessions("fail-run");
        let mut events = vec![tool_call("1", "flaky", r#""{}""#)];
        for _ in 0..FAIL_RUN {
            events.push(tool_result("flaky", false, "boom"));
        }
        events.push(tool_result("flaky", true, "ok"));
        let tail = tool_result("flaky", false, "boom"); // run of 1 after reset
        write_session(&sessions, "20261201-000001.jsonl", &events);
        let digest = scan(&sessions, DEFAULT_SESSION_WINDOW).expect("scan");
        assert_eq!(digest.sessions_scanned, 1);
        assert!(
            digest.signals.iter().all(|s| s.kind != "tool_failures"),
            "the success must reset the failure run"
        );

        // Replace with the run WITHOUT the success tail → signal fires.
        let _ = std::fs::remove_file(sessions.join("20261201-000001.jsonl"));
        let mut run_only = vec![tool_call("1", "flaky", r#""{}""#)];
        for _ in 0..FAIL_RUN {
            run_only.push(tool_result("flaky", false, "boom"));
        }
        write_session(&sessions, "20261201-000002.jsonl", &run_only);
        write_session(
            &sessions,
            "20261201-000003.jsonl",
            std::slice::from_ref(&tail),
        );
        let digest = scan(&sessions, DEFAULT_SESSION_WINDOW).expect("scan");
        let sig = digest
            .signals
            .iter()
            .find(|s| s.kind == "tool_failures")
            .expect("failure run signal");
        assert_eq!(sig.subject, "flaky");
        assert_eq!(sig.count, FAIL_RUN);
        assert!(sig.evidence.iter().all(|e| e.contains(':')));
        let _ = std::fs::remove_dir_all(&sessions);
    }

    #[test]
    fn identical_repeats_become_a_signal() {
        let sessions = tmp_sessions("repeat");
        let mut events = Vec::new();
        for i in 0..REPEAT_RUN {
            events.push(tool_call(&format!("c{i}"), "search", r#""{\"q\":\"x\"}""#));
            events.push(tool_result("search", true, "hit"));
        }
        write_session(&sessions, "20261202-000001.jsonl", &events);
        let digest = scan(&sessions, DEFAULT_SESSION_WINDOW).expect("scan");
        let sig = digest
            .signals
            .iter()
            .find(|s| s.kind == "repeated_calls")
            .expect("repeat signal");
        assert_eq!(sig.subject, "search");
        assert_eq!(sig.count, REPEAT_RUN);
        let _ = std::fs::remove_dir_all(&sessions);
    }

    #[test]
    fn approval_rejections_become_user_correction_signals() {
        let sessions = tmp_sessions("reject");
        let events = vec![
            approval("bash", "rejected", "too dangerous"),
            approval("bash", "rejected", "still dangerous"),
            approval("bash", "auto_rejected", "policy"),
        ];
        write_session(&sessions, "20261203-000001.jsonl", &events);
        let digest = scan(&sessions, DEFAULT_SESSION_WINDOW).expect("scan");
        let sig = digest
            .signals
            .iter()
            .find(|s| s.kind == "user_correction")
            .expect("correction signal");
        assert_eq!(sig.subject, "bash");
        assert_eq!(sig.count, 3);
        let _ = std::fs::remove_dir_all(&sessions);
    }

    #[test]
    fn quiet_sessions_yield_an_empty_digest() {
        let sessions = tmp_sessions("quiet");
        let events = vec![
            tool_call("1", "ls", r#""{}""#),
            tool_result("ls", true, "files"),
        ];
        write_session(&sessions, "20261203-000002.jsonl", &events);
        let digest = scan(&sessions, DEFAULT_SESSION_WINDOW).expect("scan");
        assert!(digest.is_empty());
        assert_eq!(digest.events_scanned, 2);
        let _ = std::fs::remove_dir_all(&sessions);
    }

    #[test]
    fn window_keeps_only_the_newest_files() {
        let sessions = tmp_sessions("window");
        let old = vec![
            tool_call("1", "old_tool", r#""{}""#),
            tool_result("old_tool", false, "x"),
            tool_result("old_tool", false, "x"),
            tool_result("old_tool", false, "x"),
        ];
        write_session(&sessions, "20261101-000001.jsonl", &old);
        let new = vec![
            tool_call("1", "ls", r#""{}""#),
            tool_result("ls", true, "ok"),
        ];
        write_session(&sessions, "20261203-000003.jsonl", &new);
        let digest = scan(&sessions, 1).expect("scan");
        assert_eq!(digest.sessions_scanned, 1);
        assert!(digest.signals.iter().all(|s| s.subject != "old_tool"));
        let _ = std::fs::remove_dir_all(&sessions);
    }

    #[test]
    fn garbage_lines_are_skipped_not_fatal() {
        let sessions = tmp_sessions("garbage");
        let mut events = vec!["not json at all".to_string(), "{}".to_string()];
        for _ in 0..FAIL_RUN {
            events.push(tool_result("flaky", false, "boom"));
        }
        write_session(&sessions, "20261203-000004.jsonl", &events);
        let digest = scan(&sessions, DEFAULT_SESSION_WINDOW).expect("scan");
        assert_eq!(digest.signals.len(), 1);
        let _ = std::fs::remove_dir_all(&sessions);
    }
}
