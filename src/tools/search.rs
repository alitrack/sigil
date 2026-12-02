//! search: content search via the system ripgrep binary (`rg --json`),
//! falling back to `grep -rnI` when rg is not installed.
//!
//! Bash can already run rg, but a dedicated tool buys: structured output
//! (one `path:line: text` hit per line, capped), smart-case + per-file
//! caps by default so a broad pattern cannot flood the transcript, and
//! no shell quoting for the model to get wrong.

use async_trait::async_trait;
use serde_json::{Value, json};

use super::{Tool, ToolOutput};

const DEFAULT_MAX_RESULTS: usize = 50;
const RG_TIMEOUT_SECS: u64 = 30;

pub struct SearchTool;

impl SearchTool {
    pub fn new() -> Self {
        Self
    }
}

impl Default for SearchTool {
    fn default() -> Self {
        Self::new()
    }
}

/// One rendered hit line: `path:line: text`.
fn render_match(path: &str, line: u64, text: &str) -> String {
    let text = text.trim_end_matches(['\r', '\n']);
    format!("{path}:{line}: {text}")
}

/// Parse `rg --json` output into rendered hit lines. Non-match events
/// (begin/end/summary) are ignored; malformed lines are skipped (rg
/// prints exactly one JSON object per line, but be lenient). Hits whose
/// path looks like a credential store are dropped: a recursive search
/// descends past the denylisted search root, so the per-file denylist
/// that read_file enjoys must be re-applied here.
fn render_rg_output(stdout: &str, max_results: usize) -> Vec<String> {
    let mut out = Vec::new();
    for line in stdout.lines() {
        if out.len() >= max_results {
            break;
        }
        let Ok(v) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        if v.get("type").and_then(Value::as_str) != Some("match") {
            continue;
        }
        let (Some(path), Some(line_no)) = (
            v.pointer("/data/path/text").and_then(Value::as_str),
            v.pointer("/data/line_number").and_then(Value::as_u64),
        ) else {
            continue;
        };
        if crate::safety::contains_credential_path(path) {
            continue;
        }
        let text = v
            .pointer("/data/lines/text")
            .and_then(Value::as_str)
            .unwrap_or("");
        out.push(render_match(path, line_no, text));
    }
    out
}

/// grep fallback: `grep -rnI -- {pattern} {path}`, capped, timed out.
/// Output lines `path:lineno:text` are filtered through the same
/// credential-path denylist as rg hits.
async fn run_grep(
    pattern: &str,
    path: &std::path::Path,
    max_results: usize,
) -> anyhow::Result<Vec<String>> {
    let child = tokio::process::Command::new("grep")
        .args(["-rnI", "--"])
        .arg(pattern)
        .arg(path)
        .kill_on_drop(true)
        .output();
    let out =
        match tokio::time::timeout(std::time::Duration::from_secs(RG_TIMEOUT_SECS), child).await {
            Ok(Ok(out)) => out,
            _ => anyhow::bail!("grep fallback timed out after {RG_TIMEOUT_SECS}s"),
        };
    let stdout = String::from_utf8_lossy(&out.stdout);
    Ok(stdout
        .lines()
        .filter(|l| {
            // `path:lineno:text` — check the path prefix only (a pattern
            // like "ssh" must not get hits rejected because the *content*
            // mentions a denylisted fragment).
            match l.splitn(3, ':').next() {
                Some(p) => !crate::safety::contains_credential_path(p),
                None => true,
            }
        })
        .take(max_results)
        .map(|l| l.to_string())
        .collect())
}

#[async_trait]
impl Tool for SearchTool {
    fn name(&self) -> &str {
        "search"
    }

    fn description(&self) -> &str {
        "Search file contents (like ripgrep). Smart case, skips hidden/binary files. Returns up to max_results lines of `path:line: text`. Prefer this over bash grep/rg: output is capped and structured."
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "pattern": { "type": "string", "description": "Regex pattern (Rust regex syntax)" },
                "path": { "type": "string", "description": "File or directory to search (default: current directory)" },
                "glob": { "type": "string", "description": "Only search files matching this glob (e.g. \"*.rs\")" },
                "max_results": { "type": "integer", "description": "Max hit lines returned (default 50)" }
            },
            "required": ["pattern"]
        })
    }

    async fn run(&self, args: &Value) -> anyhow::Result<ToolOutput> {
        let pattern = args
            .get("pattern")
            .and_then(Value::as_str)
            .ok_or_else(|| anyhow::anyhow!("search: missing string 'pattern'"))?;
        if pattern.is_empty() {
            return Ok(ToolOutput {
                text: "error: pattern is empty".into(),
            });
        }
        let path = args.get("path").and_then(Value::as_str).unwrap_or(".");
        let glob = args.get("glob").and_then(Value::as_str);
        let max_results = args
            .get("max_results")
            .and_then(Value::as_u64)
            .unwrap_or(DEFAULT_MAX_RESULTS as u64)
            .clamp(1, 500) as usize;

        // Read-scope policy: a search may look at anything read_file may
        // look at — the denylist (credential stores) applies to the search
        // root; rg/grep still descend into whatever is under it, which is
        // the same exposure read_file has per-file. Denylisted roots are
        // rejected outright.
        let resolved = crate::safety::authorize_read(std::path::Path::new(path))
            .map_err(|e| anyhow::anyhow!("{e}"))?;

        let rg = tokio::process::Command::new("rg")
            .arg("--json")
            .arg("-S")
            .arg("--max-count")
            .arg(max_results.to_string())
            .args(glob.iter().flat_map(|g| ["-g", g]))
            .arg("--")
            .arg(pattern)
            .arg(&resolved)
            .kill_on_drop(true)
            .output();

        let Ok(Ok(out)) =
            tokio::time::timeout(std::time::Duration::from_secs(RG_TIMEOUT_SECS), rg).await
        else {
            // rg missing or timed out — fall back to grep so the model
            // still gets an answer instead of a dead end.
            let hits = run_grep(pattern, &resolved, max_results).await?;
            if hits.is_empty() {
                return Ok(ToolOutput {
                    text: format!("no matches for {pattern:?} in {path} (searched with grep)"),
                });
            }
            return Ok(ToolOutput {
                text: format!(
                    "{} matches (capped at {max_results}, searched with grep):\n{}",
                    hits.len(),
                    hits.join("\n")
                ),
            });
        };

        let stdout = String::from_utf8_lossy(&out.stdout);
        let hits = render_rg_output(&stdout, max_results);
        if hits.is_empty() {
            return Ok(ToolOutput {
                text: format!("no matches for {pattern:?} in {path}"),
            });
        }
        Ok(ToolOutput {
            text: format!(
                "{} matches for {pattern:?} (capped at {max_results}):\n{}",
                hits.len(),
                hits.join("\n")
            ),
        })
    }
}

#[cfg(test)]
mod search_tests {
    use super::*;

    fn temp_dir(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "sigil-search-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn rg_available() -> bool {
        std::process::Command::new("rg")
            .arg("--version")
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false)
    }

    #[tokio::test]
    async fn rg_finds_and_renders_hits() {
        if !rg_available() {
            return; // CI runner without ripgrep exercises the grep path below
        }
        let dir = temp_dir("hit");
        std::fs::write(dir.join("a.rs"), "fn alpha() {}\nfn beta() {}\n").unwrap();
        let tool = SearchTool::new();
        let out = tool
            .run(&json!({"pattern": "alpha", "path": dir}))
            .await
            .unwrap();
        assert!(out.text.contains("a.rs:1: fn alpha"), "{}", out.text);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn no_matches_reports_cleanly() {
        let dir = temp_dir("nomatch");
        std::fs::write(dir.join("a.txt"), "nothing here\n").unwrap();
        let tool = SearchTool::new();
        let out = tool
            .run(&json!({"pattern": "zzz_not_present", "path": dir}))
            .await
            .unwrap();
        assert!(out.text.contains("no matches"), "{}", out.text);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn smart_case_matches_exact_case_only() {
        if !rg_available() {
            return;
        }
        let dir = temp_dir("smartcase");
        std::fs::write(dir.join("w.txt"), "Alpha\nalpha\nALPHA\n").unwrap();
        let tool = SearchTool::new();
        let out = tool
            .run(&json!({"pattern": "alpha", "path": dir}))
            .await
            .unwrap();
        // Smart case: lowercase pattern matches all case variants.
        assert_eq!(out.text.matches("w.txt:").count(), 3, "{}", out.text);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn glob_filters_files() {
        if !rg_available() {
            return;
        }
        let dir = temp_dir("glob");
        std::fs::write(dir.join("keep.rs"), "needle\n").unwrap();
        std::fs::write(dir.join("skip.txt"), "needle\n").unwrap();
        let tool = SearchTool::new();
        let out = tool
            .run(&json!({"pattern": "needle", "path": dir, "glob": "*.rs"}))
            .await
            .unwrap();
        assert!(out.text.contains("keep.rs"), "{}", out.text);
        assert!(!out.text.contains("skip.txt"), "{}", out.text);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn empty_pattern_rejected() {
        let tool = SearchTool::new();
        let out = tool.run(&json!({"pattern": ""})).await.unwrap();
        assert!(out.text.contains("pattern is empty"), "{}", out.text);
    }

    #[tokio::test]
    async fn missing_pattern_bails() {
        let tool = SearchTool::new();
        assert!(tool.run(&json!({})).await.is_err());
    }

    #[tokio::test]
    async fn denylisted_hit_paths_are_filtered() {
        if !rg_available() {
            return;
        }
        // A search root with a .ssh subtree: the recursive search descends
        // past the (allowed) root, but per-hit filtering must drop the
        // credential-store hits — the read_file denylist applies per file.
        let dir = temp_dir("denylist");
        let ssh = dir.join(".ssh");
        std::fs::create_dir_all(&ssh).unwrap();
        std::fs::write(ssh.join("id_rsa"), "PRIVATE KEY MATERIAL\n").unwrap();
        std::fs::write(dir.join("ok.txt"), "PRIVATE KEY MATERIAL\n").unwrap();
        let tool = SearchTool::new();
        let out = tool
            .run(&json!({"pattern": "PRIVATE KEY", "path": dir}))
            .await
            .unwrap();
        assert!(out.text.contains("ok.txt"), "{}", out.text);
        assert!(!out.text.contains(".ssh"), "{}", out.text);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn grep_line_filter_checks_path_prefix_only() {
        // Content mentioning a denylisted fragment must NOT get the hit
        // rejected; a denylisted *path prefix* must.
        let ok_line = "/home/u/notes.txt:3: my ssh keys rotate monthly";
        let denied_line = "/home/u/.ssh/config:2: Host github";
        for (line, keep) in [(ok_line, true), (denied_line, false)] {
            let p = line.splitn(3, ':').next().unwrap();
            assert_eq!(!crate::safety::contains_credential_path(p), keep, "{line}");
        }
    }

    #[tokio::test]
    async fn rg_output_parser_ignores_non_match_events() {
        let stdout = concat!(
            r#"{"type":"begin","data":{"path":{"text":"/x/a.rs"}}}"#,
            "\n",
            r#"{"type":"match","data":{"path":{"text":"/x/a.rs"},"lines":{"text":"needle here\n"},"line_number":7,"submatches":[]}}"#,
            "\n",
            "not json at all\n",
            r#"{"type":"end","data":{"path":{"text":"/x/a.rs"}}}"#,
            "\n",
        );
        let hits = render_rg_output(stdout, 50);
        assert_eq!(hits, vec!["/x/a.rs:7: needle here"]);
    }

    #[tokio::test]
    async fn parser_caps_at_max_results() {
        let mut stdout = String::new();
        for i in 1..=10 {
            stdout.push_str(&format!(
                "{{\"type\":\"match\",\"data\":{{\"path\":{{\"text\":\"f\"}},\"lines\":{{\"text\":\"x\\n\"}},\"line_number\":{i},\"submatches\":[]}}}}\n"
            ));
        }
        assert_eq!(render_rg_output(&stdout, 3).len(), 3);
    }
}
