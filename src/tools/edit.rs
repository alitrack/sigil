//! edit: exact-match string replacement inside a text file.
//!
//! The middle ground between read_file and write_file: instead of shipping
//! the whole file through the transcript to change one line, the model names
//! the exact old text and its replacement. Matches must be unique unless
//! `replace_all` is set — ambiguity is rejected with a count so the model
//! can add surrounding context and retry, rather than silently editing the
//! wrong hunk.

use async_trait::async_trait;
use serde_json::{Value, json};

use super::{Tool, ToolOutput};

pub struct EditTool {
    fs: crate::agent::provider::ArcFs,
}

impl EditTool {
    pub fn new() -> Self {
        Self {
            fs: crate::agent::provider::default_fs(),
        }
    }

    /// Phase B: 缝隙注入 —— 宿主可换沙箱/远程/审计 fs 实现。
    #[allow(dead_code)]
    pub fn with_fs(fs: crate::agent::provider::ArcFs) -> Self {
        Self { fs }
    }
}

impl Default for EditTool {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl Tool for EditTool {
    fn name(&self) -> &str {
        "edit"
    }

    fn description(&self) -> &str {
        "Exact-match replace inside a text file. old_string must match exactly (whitespace included) and uniquely; multiple matches require replace_all=true or more surrounding context. Cheaper than write_file for targeted changes."
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "path": { "type": "string", "description": "Path to the file" },
                "old_string": { "type": "string", "description": "Exact text to find (include enough surrounding lines to be unique)" },
                "new_string": { "type": "string", "description": "Replacement text (may be empty to delete)" },
                "replace_all": { "type": "boolean", "description": "Replace every occurrence (default false: require a unique match)" }
            },
            "required": ["path", "old_string", "new_string"]
        })
    }

    async fn run(&self, args: &Value) -> anyhow::Result<ToolOutput> {
        let path = args
            .get("path")
            .and_then(Value::as_str)
            .ok_or_else(|| anyhow::anyhow!("edit: missing string 'path'"))?;
        let old_string = args
            .get("old_string")
            .and_then(Value::as_str)
            .ok_or_else(|| anyhow::anyhow!("edit: missing string 'old_string'"))?;
        let new_string = args
            .get("new_string")
            .and_then(Value::as_str)
            .ok_or_else(|| anyhow::anyhow!("edit: missing string 'new_string'"))?;
        let replace_all = args
            .get("replace_all")
            .and_then(Value::as_bool)
            .unwrap_or(false);

        // Model-recoverable rejections go back as tool text (the model reads
        // the reason and retries); only malformed calls bail.
        if old_string.is_empty() {
            return Ok(ToolOutput {
                text: "error: old_string is empty — it would match the whole file; use write_file to overwrite".into(),
            });
        }
        if old_string == new_string {
            return Ok(ToolOutput {
                text: "error: old_string and new_string are identical — nothing to edit".into(),
            });
        }

        // Edit both reads and writes the file, so both policies apply: the
        // read check keeps credential-store contents out of the transcript,
        // the write check keeps the mutation inside approved roots.
        let read_resolved = crate::safety::authorize_read(std::path::Path::new(path))
            .map_err(|e| anyhow::anyhow!("{e}"))?;
        let resolved = crate::safety::authorize_write(std::path::Path::new(path))
            .map_err(|e| anyhow::anyhow!("{e}"))?;

        let content = match self.fs.read_to_string(&read_resolved).await {
            Ok(c) => c,
            Err(e) => {
                return Ok(ToolOutput {
                    text: format!("error reading {path}: {e}"),
                });
            }
        };

        let count = content.matches(old_string).count();
        if count == 0 {
            return Ok(ToolOutput {
                text: format!(
                    "error: old_string not found in {path} — copy it exactly from read_file output (whitespace and line breaks included), or read the file again. Note: read_file renders CRLF files without the \\r, so a multi-line old_string cannot match a CRLF file as displayed."
                ),
            });
        }
        if count > 1 && !replace_all {
            return Ok(ToolOutput {
                text: format!(
                    "error: old_string matches {count} locations in {path} — include more surrounding context to make it unique, or pass replace_all=true to replace all {count}"
                ),
            });
        }

        let replaced = if replace_all {
            content.replacen(old_string, new_string, usize::MAX)
        } else {
            content.replacen(old_string, new_string, 1)
        };

        match self.fs.write(&resolved, &replaced).await {
            Ok(()) => {
                // Line number of the first replacement. Locate the *old*
                // string in the pre-edit content: text before that position
                // is unchanged by the edit, so the line number stays valid.
                // (Locating new_string post-edit would report the first place
                // new_string already existed elsewhere in the file.)
                let line = content
                    .find(old_string)
                    .map(|pos| content[..pos].matches('\n').count() + 1)
                    .unwrap_or(0);
                Ok(ToolOutput {
                    text: format!(
                        "edited {path}: {count} occurrence(s) replaced, first at line {line}, file now {} bytes",
                        replaced.len()
                    ),
                })
            }
            Err(e) => Ok(ToolOutput {
                text: format!("error writing {path}: {e}"),
            }),
        }
    }
}

#[cfg(test)]
mod edit_tests {
    use super::*;

    fn temp_path(tag: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!(
            "sigil-edit-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ))
    }

    #[tokio::test]
    async fn unique_match_replaces_exactly_once() {
        let path = temp_path("unique");
        std::fs::write(&path, "alpha\nbeta\ngamma\n").unwrap();
        let tool = EditTool::new();
        let out = tool
            .run(&json!({"path": path, "old_string": "beta", "new_string": "BETA"}))
            .await
            .unwrap();
        assert!(out.text.contains("1 occurrence(s)"), "{}", out.text);
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "alpha\nBETA\ngamma\n"
        );
        std::fs::remove_file(&path).unwrap();
    }

    #[tokio::test]
    async fn multiline_replacement_preserves_rest_of_file() {
        let path = temp_path("multiline");
        std::fs::write(&path, "fn a() {}\nfn b() {\n    old();\n}\nfn c() {}\n").unwrap();
        let tool = EditTool::new();
        let out = tool
            .run(&json!({
                "path": path,
                "old_string": "fn b() {\n    old();\n}",
                "new_string": "fn b() {\n    if ready {\n        new();\n    }\n}"
            }))
            .await
            .unwrap();
        assert!(out.text.contains("1 occurrence(s)"), "{}", out.text);
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "fn a() {}\nfn b() {\n    if ready {\n        new();\n    }\n}\nfn c() {}\n"
        );
        std::fs::remove_file(&path).unwrap();
    }

    #[tokio::test]
    async fn zero_matches_rejects_without_touching_file() {
        let path = temp_path("nomatch");
        let original = "keep me\n";
        std::fs::write(&path, original).unwrap();
        let tool = EditTool::new();
        let out = tool
            .run(&json!({"path": path, "old_string": "not present", "new_string": "x"}))
            .await
            .unwrap();
        assert!(out.text.contains("not found"), "{}", out.text);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
        std::fs::remove_file(&path).unwrap();
    }

    #[tokio::test]
    async fn ambiguous_match_requires_replace_all() {
        let path = temp_path("ambiguous");
        std::fs::write(&path, "dup\nmid\ndup\n").unwrap();
        let tool = EditTool::new();
        let out = tool
            .run(&json!({"path": path, "old_string": "dup", "new_string": "x"}))
            .await
            .unwrap();
        assert!(out.text.contains("matches 2 locations"), "{}", out.text);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "dup\nmid\ndup\n");

        let out = tool
            .run(
                &json!({"path": path, "old_string": "dup", "new_string": "x", "replace_all": true}),
            )
            .await
            .unwrap();
        assert!(out.text.contains("2 occurrence(s)"), "{}", out.text);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "x\nmid\nx\n");
        std::fs::remove_file(&path).unwrap();
    }

    #[tokio::test]
    async fn identical_and_empty_old_string_rejected() {
        let path = temp_path("degenerate");
        std::fs::write(&path, "same\n").unwrap();
        let tool = EditTool::new();
        let out = tool
            .run(&json!({"path": path, "old_string": "same", "new_string": "same"}))
            .await
            .unwrap();
        assert!(out.text.contains("identical"), "{}", out.text);

        let out = tool
            .run(&json!({"path": path, "old_string": "", "new_string": "x"}))
            .await
            .unwrap();
        assert!(out.text.contains("old_string is empty"), "{}", out.text);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "same\n");
        std::fs::remove_file(&path).unwrap();
    }

    #[tokio::test]
    async fn empty_new_string_deletes_text() {
        let path = temp_path("delete");
        std::fs::write(&path, "head\nDEBUG_LINE\n tail not joined\n").unwrap();
        let tool = EditTool::new();
        let out = tool
            .run(&json!({"path": path, "old_string": "DEBUG_LINE\n", "new_string": ""}))
            .await
            .unwrap();
        assert!(out.text.contains("1 occurrence(s)"), "{}", out.text);
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "head\n tail not joined\n"
        );
        std::fs::remove_file(&path).unwrap();
    }

    #[tokio::test]
    async fn first_line_refers_to_replacement_site_not_earlier_new_string() {
        // Regression (sigil review NOTE-1): new_string already exists earlier
        // in the file; the reported line must be where the OLD string was
        // replaced (line 4), not where new_string first appears (line 2).
        let path = temp_path("linenum");
        std::fs::write(&path, "target\nmore target-ish\nfiller\nanchor\n").unwrap();
        let tool = EditTool::new();
        let out = tool
            .run(&json!({"path": path, "old_string": "anchor", "new_string": "target"}))
            .await
            .unwrap();
        assert!(out.text.contains("first at line 4"), "{}", out.text);
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "target\nmore target-ish\nfiller\ntarget\n"
        );
        std::fs::remove_file(&path).unwrap();
    }

    #[tokio::test]
    async fn missing_file_reports_read_error() {
        let path = temp_path("missing");
        let _ = std::fs::remove_file(&path);
        let tool = EditTool::new();
        let out = tool
            .run(&json!({"path": path, "old_string": "a", "new_string": "b"}))
            .await
            .unwrap();
        assert!(out.text.contains("error reading"), "{}", out.text);
    }

    #[tokio::test]
    async fn malformed_calls_bail() {
        let tool = EditTool::new();
        assert!(
            tool.run(&json!({"old_string": "a", "new_string": "b"}))
                .await
                .is_err()
        );
        assert!(
            tool.run(&json!({"path": "/tmp/x", "new_string": "b"}))
                .await
                .is_err()
        );
        assert!(
            tool.run(&json!({"path": "/tmp/x", "old_string": "a"}))
                .await
                .is_err()
        );
    }
}
