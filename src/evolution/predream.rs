//! Pre-dream lane (Phases B/C/D): nightly trajectory distillation →
//! model-synthesized tool candidates → human review → existing promote chain.
//!
//! The Truffle¹ research (#2026120302) isolated two mechanisms worth
//! copying: **pre-dreaming** (synthesize training material from the day's
//! trajectories, human-checkable before it lands) and a versioned weight
//! tree. The versioned tree sigil already has (P22 + P73); this module adds
//! the piece that was missing — an offline lane that:
//!
//! 1. distills a [`trajectory::Digest`] from recent session logs,
//! 2. asks the model to propose at most `max_candidates` scripted-tool
//!    candidates **as text** (the model never gets tools or write access),
//! 3. pre-validates each proposal (name, schema header, declared cases)
//!    and stages it via the existing [`stage`] into `evolution/candidates/`,
//!    with a human-readable diff + provenance meta under `evolution/predream/`,
//! 4. waits for a human: `sigil predream approve <id>` re-runs the full
//!    battery and promotes through the existing chain; `reject` archives
//!    and audits.
//!
//! Fail-closed everywhere: frozen mode (`SIGIL_FREEZE=1`) disables the whole
//! lane, an empty digest produces a "no candidates" report (never an empty
//! candidate), and anything that fails pre-validation is skipped with a
//! written note instead of staged.

use std::path::{Path, PathBuf};

use serde_json::{Value, json};

use super::{Candidate, candidates_dir, evaluate, evolution_root, promote, stage};
use crate::llm::provider::{ChatMessage, ChatRequest, LlmProvider};
use crate::tools::evolve::record_refinement;

/// Where the lane reads and writes.
#[derive(Debug, Clone)]
pub struct LanePaths {
    /// Session logs (read-only for the lane).
    pub sessions_dir: PathBuf,
    /// Harness dir (holds `evolution/`).
    pub harness_dir: PathBuf,
    /// Live tools dir (promotion target).
    pub tools_dir: PathBuf,
}

impl LanePaths {
    /// Default layout (XDG config dir). Custom `--tools-dir`/`--harness-dir`
    /// runs should construct this explicitly (the daemon currently uses
    /// defaults — documented limitation, see CHANGELOG Phase 81).
    pub fn from_defaults() -> Self {
        Self {
            sessions_dir: crate::session::default_sessions_dir(),
            harness_dir: crate::harness::default_harness_dir(),
            tools_dir: crate::tools::scripted::default_tools_dir(),
        }
    }
}

/// One run's knobs.
pub struct LaneOptions {
    pub provider: std::sync::Arc<dyn LlmProvider>,
    pub model: String,
    pub reasoning_effort: Option<String>,
    /// How many newest session files to consider.
    pub sessions_window: usize,
    /// Hard cap on candidates synthesized per run.
    pub max_candidates: usize,
    /// Scan + digest only: no model call, no writes.
    pub dry_run: bool,
}

/// Model output contract: one fenced ```predream block per proposal.
#[derive(Debug, Clone, serde::Deserialize)]
pub struct PredreamSpec {
    pub name: String,
    #[serde(default)]
    pub code: String,
    #[serde(default)]
    pub rationale: String,
}

/// The synthesis system prompt. Deliberately a module constant (not a
/// harness skill file): the lane must not depend on — or mutate — the
/// global harness to run.
pub const SYNTH_SYSTEM_PROMPT: &str = "\
You are the pre-dream reviewer inside a self-evolving coding agent. You are \
given a JSON digest of deterministic signals distilled from today's session \
logs: tools that kept failing, identical calls repeated, and tool proposals \
the human kept rejecting via the approval gate.

Propose at most the allowed number of NEW Lua tool candidates that would \
remove the friction the evidence shows. Rules:
- Output each proposal as a fenced block: ```predream ... ``` containing a \
JSON object {\"name\", \"code\", \"rationale\"}. No prose outside blocks.
- `code` must be a complete scripted tool: a leading Lua comment block with \
`-- desc:`, a `-- schema: {\"type\":\"object\", ...}` header, at least two \
DISTINCT `-- test: {\"args\": {...}, \"expect\": \"...\"}` lines, then \
`return function(args) ... end`. The output must be a deterministic string \
(no os/io/ffi, no random, no reading files).
- Only propose a tool when the evidence shows a concrete repeated pattern; \
skip vague hunches. Fewer, well-evidenced proposals beat many speculative \
ones. If nothing is worthwhile, output no blocks at all.
- `rationale` must cite the digest signals (kind + subject) the tool helps \
with.";

/// `evolution/predream/` — diffs, provenance metas, lane reports, archives.
pub fn predream_dir(harness_dir: &Path) -> PathBuf {
    evolution_root(harness_dir).join("predream")
}

/// Keep ascii word chars only (same spirit as create_lua_tool's cleaner).
fn sanitize_name(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '_')
        .collect();
    let cleaned = cleaned.trim_matches('_').to_string();
    if cleaned.chars().next().is_some_and(|c| c.is_ascii_digit()) {
        format!("t_{cleaned}")
    } else {
        cleaned
    }
}

/// Extract every ```predream JSON block. Unparseable blocks are skipped —
/// one malformed proposal must not cost the others.
pub fn parse_blocks(text: &str) -> Vec<PredreamSpec> {
    let mut specs = Vec::new();
    let mut rest = text;
    while let Some(pos) = rest.find("```predream") {
        let after = &rest[pos + "```predream".len()..];
        let after = after.trim_start_matches(['\r', '\n']);
        let Some(end) = after.find("```") else {
            break;
        };
        let body = after[..end].trim();
        if let Ok(spec) = serde_json::from_str::<PredreamSpec>(body) {
            specs.push(spec);
        }
        rest = &after[end + 3..];
    }
    specs
}

fn digest_summary(digest: &super::trajectory::Digest) -> String {
    if digest.is_empty() {
        return "no signals — quiet sessions".into();
    }
    digest
        .signals
        .iter()
        .map(|s| format!("- {} ×{} ({}) — {}", s.kind, s.count, s.subject, s.detail))
        .collect::<Vec<_>>()
        .join("\n")
}

/// Run the lane once: scan → (dry-run?) → synthesize → pre-validate → stage.
///
/// Returns a human summary; details live in the lane report on disk.
pub async fn run_once(paths: &LanePaths, opts: &LaneOptions) -> anyhow::Result<String> {
    if crate::safety::is_frozen() {
        anyhow::bail!("frozen mode (SIGIL_FREEZE=1): the pre-dream lane is disabled");
    }

    // A missing sessions dir is a quiet day, not an error (fresh installs,
    // dry runs on a new machine).
    let digest = if paths.sessions_dir.exists() {
        match super::trajectory::scan(&paths.sessions_dir, opts.sessions_window) {
            Ok(d) => d,
            Err(e) => anyhow::bail!(
                "cannot scan sessions dir {}: {e}",
                paths.sessions_dir.display()
            ),
        }
    } else {
        super::trajectory::Digest::default()
    };

    if opts.dry_run {
        return Ok(format!(
            "dry run — sessions={} events={} signals={}\n{}",
            digest.sessions_scanned,
            digest.events_scanned,
            digest.signals.len(),
            digest_summary(&digest)
        ));
    }

    let stamp = crate::harness::versions::now_stamp();
    let dir = predream_dir(&paths.harness_dir);
    std::fs::create_dir_all(&dir)?;
    let report_path = dir.join(format!("{stamp}-lane.md"));

    let mut report = String::new();
    report.push_str(&format!("# pre-dream lane report — {stamp}\n\n"));
    report.push_str(&format!(
        "- sessions scanned: {} (window {}), events parsed: {}\n",
        digest.sessions_scanned, opts.sessions_window, digest.events_scanned
    ));
    report.push_str(&format!(
        "- promotion target (on approval): {}\n",
        paths.tools_dir.display()
    ));
    report.push_str(&format!(
        "- signals:\n{}\n",
        indent(&digest_summary(&digest))
    ));

    if digest.is_empty() {
        report.push_str("- outcome: **no candidates** (nothing worth synthesizing)\n");
        std::fs::write(&report_path, &report)?;
        return Ok(format!(
            "no signals in the last {} sessions — report: {}",
            opts.sessions_window,
            report_path.display()
        ));
    }

    // Ask the model. The lane prompt is self-contained; the model never
    // sees tools here, so it cannot write anything itself.
    let user = format!(
        "Allowed candidates: at most {}.\n\nDigest:\n{}",
        opts.max_candidates,
        serde_json::to_string(&digest)?
    );
    let req = ChatRequest {
        model: opts.model.clone(),
        messages: vec![
            ChatMessage::system(SYNTH_SYSTEM_PROMPT),
            ChatMessage::user(user),
        ],
        tools: Vec::new(),
        stream: false,
        temperature: Some(0.2),
        reasoning_effort: opts.reasoning_effort.clone(),
    };
    let reply = opts.provider.chat_complete(req).await?;
    let proposals = parse_blocks(&reply.text);

    let mut staged: Vec<String> = Vec::new();
    let mut skipped: Vec<String> = Vec::new();
    for spec in proposals.into_iter().take(opts.max_candidates) {
        let name = sanitize_name(&spec.name);
        if name.is_empty() {
            skipped.push("proposal with empty/unsanitizable name".into());
            continue;
        }
        if spec.code.trim().is_empty() {
            skipped.push(format!("{name}: empty code block"));
            continue;
        }
        // Pre-validation, fail-closed: a candidate that cannot state a
        // schema or declare distinct cases must not enter the pending set.
        let schema = match crate::tools::schema_check::extract_schema_from_code(&spec.code) {
            Ok(s) => s,
            Err(e) => {
                skipped.push(format!("{name}: schema header unparseable ({e})"));
                continue;
            }
        };
        let Some(schema) = schema else {
            skipped.push(format!(
                "{name}: no -- schema: header (a tool without a schema is invisible)"
            ));
            continue;
        };
        if let Err(e) = crate::tools::schema_check::validate(&schema) {
            skipped.push(format!("{name}: schema rejected ({e})"));
            continue;
        }
        if let Err(e) = super::parse_cases(&spec.code) {
            skipped.push(format!("{name}: declared cases invalid ({e})"));
            continue;
        }

        let candidate = match stage(&paths.harness_dir, &name, &spec.code) {
            Ok(c) => c,
            Err(e) => {
                skipped.push(format!("{name}: staging failed ({e})"));
                continue;
            }
        };
        let id = candidate.id;
        let mut diff = format!("# pre-dream candidate {id:04} — `{name}`\n\n");
        diff.push_str(&format!("- staged: {stamp}\n"));
        diff.push_str(&format!(
            "- battery: `sigil predream approve {id}` re-runs it; reject with `sigil predream reject {id} --reason \"...\"`\n\n"
        ));
        diff.push_str("## rationale\n\n");
        diff.push_str(if spec.rationale.trim().is_empty() {
            "(model gave no rationale)\n"
        } else {
            &spec.rationale
        });
        diff.push_str("\n\n## digest evidence\n\n");
        diff.push_str(&indent(&digest_summary(&digest)));
        diff.push('\n');
        std::fs::write(dir.join(format!("{id:04}-{name}.diff.md")), diff)?;
        std::fs::write(
            dir.join(format!("{id:04}-{name}.meta.json")),
            json!({
                "source": "predream",
                "id": id,
                "name": name,
                "staged_at": stamp,
            })
            .to_string(),
        )?;
        staged.push(format!("{id:04}-{name}"));
    }

    report.push_str(&format!(
        "- staged: {}\n",
        if staged.is_empty() {
            "none".into()
        } else {
            staged.join(", ")
        }
    ));
    if !skipped.is_empty() {
        report.push_str(&format!(
            "- skipped at pre-validation (fail-closed):\n{}\n",
            indent(&skipped.join("\n"))
        ));
    }
    report.push_str(
        "- next: `sigil predream list` → `sigil predream approve <id>` or `reject <id> --reason \"...\"`\n",
    );
    std::fs::write(&report_path, &report)?;

    if staged.is_empty() {
        return Ok(format!(
            "no candidates survived pre-validation — report: {}",
            report_path.display()
        ));
    }
    Ok(format!(
        "staged {} pre-dream candidate(s): {} — review with `sigil predream list` (report: {})",
        staged.len(),
        staged.join(", "),
        report_path.display()
    ))
}

/// One pending (staged, un-reviewed, un-promoted) pre-dream candidate.
#[derive(Debug, Clone)]
pub struct Pending {
    pub id: u32,
    pub name: String,
    pub staged_at: String,
    pub candidate_path: PathBuf,
    pub diff_path: Option<PathBuf>,
}

fn promoted_marker(harness_dir: &Path, id: u32) -> PathBuf {
    evolution_root(harness_dir)
        .join("promoted")
        .join(format!("{id:04}.json"))
}

/// List pre-dream candidates awaiting human review.
pub fn pending(harness_dir: &Path) -> anyhow::Result<Vec<Pending>> {
    let dir = predream_dir(harness_dir);
    let mut items = Vec::new();
    let entries = match std::fs::read_dir(&dir) {
        Ok(e) => e,
        Err(_) => return Ok(items),
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("json") {
            continue;
        }
        let Some(stem) = path.file_name().and_then(|f| f.to_str()) else {
            continue;
        };
        if !stem.ends_with(".meta.json") {
            continue;
        }
        let Ok(meta) =
            serde_json::from_str::<Value>(&std::fs::read_to_string(&path).unwrap_or_default())
        else {
            continue;
        };
        if meta.get("source").and_then(Value::as_str) != Some("predream") {
            continue;
        }
        let Some(id) = meta.get("id").and_then(Value::as_u64) else {
            continue;
        };
        let id = id as u32;
        if promoted_marker(harness_dir, id).exists() {
            continue; // approved (and promoted) — no longer pending
        }
        let name = meta
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let candidate_path = candidates_dir(harness_dir).join(format!("{id:04}-{name}.lua"));
        if !candidate_path.exists() {
            continue; // staged file gone (removed by hand) — not reviewable
        }
        let diff_path = {
            let diff = dir.join(format!("{id:04}-{name}.diff.md"));
            diff.exists().then_some(diff)
        };
        items.push(Pending {
            id,
            name,
            staged_at: meta
                .get("staged_at")
                .and_then(Value::as_str)
                .unwrap_or("?")
                .to_string(),
            candidate_path,
            diff_path,
        });
    }
    items.sort_by_key(|p| p.id);
    Ok(items)
}

/// Approve: re-run the full battery and promote through the existing chain.
pub fn approve(
    harness_dir: &Path,
    tools_dir: &Path,
    id: u32,
    register: &(dyn Fn(&str, PathBuf) + Send + Sync),
) -> anyhow::Result<String> {
    let item = pending(harness_dir)?
        .into_iter()
        .find(|p| p.id == id)
        .ok_or_else(|| anyhow::anyhow!("no pending pre-dream candidate {id:04}"))?;

    let code = std::fs::read_to_string(&item.candidate_path)
        .map_err(|e| anyhow::anyhow!("candidate file unreadable: {e}"))?;
    let candidate = Candidate {
        id,
        name: item.name.clone(),
        cases: super::parse_cases(&code).map_err(anyhow::Error::msg)?,
        code: code.clone(),
        path: item.candidate_path.clone(),
    };
    let report = evaluate(&candidate);
    if !report.passed() {
        anyhow::bail!(
            "candidate {id:04} ({}) failed the battery: {} — nothing promoted; reject it or fix the staged file",
            item.name,
            report.summary()
        );
    }
    let message = promote(harness_dir, tools_dir, &candidate, register)?;
    move_aside(harness_dir, id, &item.name, "approved")?;
    record_refinement(
        harness_dir,
        &json!({
            "ts": crate::harness::versions::now_stamp(),
            "action": "predream_approve",
            "asset": "tools",
            "name": item.name,
            "evolution": id,
            "id": crate::tools::evolve::refinement_id("predream_approve", &code),
            "verdict": "pass",
        }),
    );
    Ok(message)
}

/// Reject: archive the candidate and audit the reason.
pub fn reject(harness_dir: &Path, id: u32, reason: &str) -> anyhow::Result<String> {
    if crate::safety::is_frozen() {
        anyhow::bail!("frozen mode (SIGIL_FREEZE=1): review actions are disabled");
    }
    let item = pending(harness_dir)?
        .into_iter()
        .find(|p| p.id == id)
        .ok_or_else(|| anyhow::anyhow!("no pending pre-dream candidate {id:04}"))?;
    move_aside(harness_dir, id, &item.name, "rejected")?;
    std::fs::rename(
        &item.candidate_path,
        predream_dir(harness_dir)
            .join("rejected")
            .join(item.candidate_path.file_name().expect("filename")),
    )?;
    record_refinement(
        harness_dir,
        &json!({
            "ts": crate::harness::versions::now_stamp(),
            "action": "predream_reject",
            "asset": "tools",
            "name": item.name,
            "evolution": id,
            "id": crate::tools::evolve::refinement_id("predream_reject", reason),
            "verdict": "rejected",
            "reason": reason,
        }),
    );
    Ok(format!(
        "rejected pre-dream candidate {id:04} ({}) — archived under evolution/predream/rejected/",
        item.name
    ))
}

/// Move the meta + diff pair into `predream/<aside>/` (approved | rejected).
fn move_aside(harness_dir: &Path, id: u32, name: &str, aside: &str) -> anyhow::Result<()> {
    let dir = predream_dir(harness_dir).join(aside);
    std::fs::create_dir_all(&dir)?;
    for ext in ["meta.json", "diff.md"] {
        let from = predream_dir(harness_dir).join(format!("{id:04}-{name}.{ext}"));
        if from.exists() {
            let to = dir.join(from.file_name().expect("filename"));
            std::fs::rename(from, to)?;
        }
    }
    Ok(())
}

/// Register (or replace) the nightly daemon job: `kind = "predream"` fires
/// the deterministic lane instead of injecting a model turn.
pub fn schedule(sessions_dir: &Path, interval_hours: u64) -> anyhow::Result<String> {
    let path = sessions_dir.join("cron.json");
    let now = crate::cron::now_unix();
    let interval = interval_hours.max(1) * 3600;
    crate::cron::update(&path, |jobs| {
        jobs.retain(|j| j.id != "predream");
        jobs.push(crate::cron::CronJob {
            id: "predream".into(),
            status: "active".into(),
            kind: "predream".into(),
            interval_secs: Some(interval),
            at: None,
            prompt: String::new(),
            session: None,
            created_at: now,
            next_run_at: now, // first run on the daemon's next tick, then every interval
            last_run_at: None,
            run_count: 0,
        });
        Ok(format!(
            "pre-dream job scheduled: first run on the next daemon tick, then every {interval_hours}h (jobs file: {})",
            path.display()
        ))
    })
}

fn indent(text: &str) -> String {
    text.lines()
        .map(|l| format!("  {l}"))
        .collect::<Vec<_>>()
        .join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    const GOOD_TOOL: &str = "\
-- desc: echo x back
-- schema: {\"type\":\"object\",\"properties\":{\"x\":{\"type\":\"number\"}},\"required\":[\"x\"]}
-- test: {\"args\":{\"x\":1},\"expect\":\"x=1\"}
-- test: {\"args\":{\"x\":2},\"expect\":\"x=2\"}
return function(args)
  return \"x=\" .. tostring(args.x)
end
";

    fn no_register() -> impl Fn(&str, PathBuf) + Send + Sync {
        |_name: &str, _path: PathBuf| {}
    }

    #[test]
    fn parse_blocks_reads_json_and_skips_garbage() {
        let text = "prose before\n```predream\n{\"name\":\"echo_x\",\"code\":\"return function() end\",\"rationale\":\"r\"}\n```\nmid prose\n```predream\nnot json\n```\n```predream\n{\"name\":\"second\",\"code\":\"c\"}\n```\n";
        let specs = parse_blocks(text);
        assert_eq!(specs.len(), 2);
        assert_eq!(specs[0].name, "echo_x");
        assert_eq!(specs[0].rationale, "r");
        assert_eq!(specs[1].name, "second");
    }

    #[test]
    fn sanitize_name_strips_junk_and_leading_digits() {
        assert_eq!(sanitize_name("../../evil!name"), "evilname");
        assert_eq!(sanitize_name("7zip_it"), "t_7zip_it");
        assert_eq!(sanitize_name("___"), "");
    }

    /// Deterministic test provider: chat_complete always returns the fixed
    /// reply; chat_stream (unused by the lane) yields one terminal chunk.
    #[derive(Debug)]
    struct FixedReplyProvider {
        reply: String,
    }
    #[async_trait::async_trait]
    impl LlmProvider for FixedReplyProvider {
        fn name(&self) -> &str {
            "fixed-reply-test"
        }
        async fn chat_stream(
            &self,
            _req: ChatRequest,
        ) -> anyhow::Result<crate::llm::provider::ChatStream> {
            Ok(Box::new(futures_util::stream::iter(vec![Ok(
                crate::llm::provider::ChatChunk {
                    delta: self.reply.clone(),
                    thinking: false,
                    done: true,
                    tool_calls_requested: false,
                    streamed_tool_calls: Vec::new(),
                    usage: None,
                },
            )])))
        }
        async fn chat_complete(
            &self,
            _req: ChatRequest,
        ) -> anyhow::Result<crate::llm::provider::ChatComplete> {
            Ok(crate::llm::provider::ChatComplete {
                text: self.reply.clone(),
                tool_calls: Vec::new(),
                usage: None,
            })
        }
    }

    fn fixed_provider(reply: String) -> std::sync::Arc<dyn LlmProvider> {
        std::sync::Arc::new(FixedReplyProvider { reply })
    }

    #[test]
    fn run_once_stages_valid_proposals_and_writes_diff_meta_report() {
        let root = std::env::temp_dir().join(format!("sigil-predream-run-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let harness = root.join("harness");
        let tools = root.join("tools");
        let sessions = root.join("sessions");
        for d in [&harness, &tools, &sessions] {
            std::fs::create_dir_all(d).expect("mkdir");
        }
        // One failing-tool session so the digest is non-empty.
        let mut session = String::from(
            r#"{"e":"tool_call","id":"1","name":"flaky","args":"{}","revert_key":""}"#,
        );
        for _ in 0..3 {
            session.push_str(
                "\n{\"e\":\"tool_result\",\"id\":\"\",\"name\":\"flaky\",\"ok\":false,\"output\":\"boom\"}",
            );
        }
        std::fs::write(sessions.join("20261203-000001.jsonl"), session).expect("session");

        let paths = LanePaths {
            sessions_dir: sessions.clone(),
            harness_dir: harness.clone(),
            tools_dir: tools.clone(),
        };
        let model_reply = format!(
            "here you go\n```predream\n{{\"name\":\"echo_x\",\"code\":{},\"rationale\":\"fixes tool_failures ×3 (flaky)\"}}\n```\n",
            serde_json::to_string(GOOD_TOOL).expect("json")
        );
        let provider: std::sync::Arc<dyn LlmProvider> = fixed_provider(model_reply);
        let opts = LaneOptions {
            provider,
            model: "test".into(),
            reasoning_effort: None,
            sessions_window: 5,
            max_candidates: 3,
            dry_run: false,
        };

        let summary = pollster_block(run_once(&paths, &opts)).expect("run_once");
        assert!(summary.contains("staged 1"), "summary: {summary}");
        let items = pending(&harness).expect("pending");
        assert_eq!(items.len(), 1);
        assert!(items[0].candidate_path.exists());
        assert!(items[0].diff_path.is_some());

        // Approve: battery runs in-process; live file + promoted marker appear.
        let register = no_register();
        let msg = approve(&harness, &tools, items[0].id, &register).expect("approve");
        assert!(msg.contains("promoted tool 'echo_x'"), "msg: {msg}");
        assert!(tools.join("echo_x.lua").exists());
        assert!(evolution_root(&harness).join("promoted").exists());
        assert!(pending(&harness).expect("pending after").is_empty());

        // Audit line landed.
        let audit = std::fs::read_to_string(harness.join("refinements.jsonl")).expect("audit");
        assert!(audit.contains("predream_approve"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn reject_archives_and_audits() {
        let root = std::env::temp_dir().join(format!("sigil-predream-rej-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let harness = root.join("harness");
        let tools = root.join("tools");
        std::fs::create_dir_all(&tools).expect("mkdir");
        let candidate = stage(&harness, "echo_x", GOOD_TOOL).expect("stage");
        std::fs::create_dir_all(predream_dir(&harness)).expect("predream dir");
        std::fs::write(
            predream_dir(&harness).join(format!("{:04}-echo_x.meta.json", candidate.id)),
            json!({"source":"predream","id":candidate.id,"name":"echo_x","staged_at":"t"})
                .to_string(),
        )
        .expect("meta");

        let msg = reject(&harness, candidate.id, "over-engineered").expect("reject");
        assert!(msg.contains("archived"));
        assert!(pending(&harness).expect("pending").is_empty());
        assert!(predream_dir(&harness).join("rejected").exists());
        let audit = std::fs::read_to_string(harness.join("refinements.jsonl")).expect("audit");
        assert!(audit.contains("predream_reject"));
        assert!(audit.contains("over-engineered"));
        // The staged .lua must have left the candidates dir.
        assert!(
            !candidates_dir(&harness).exists()
                || std::fs::read_dir(candidates_dir(&harness))
                    .map(|d| d.count())
                    .unwrap_or(0)
                    == 0
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn dry_run_writes_nothing() {
        let root = std::env::temp_dir().join(format!("sigil-predream-dry-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let harness = root.join("harness");
        std::fs::create_dir_all(&harness).expect("mkdir");
        let paths = LanePaths {
            sessions_dir: root.join("sessions-empty"),
            harness_dir: harness.clone(),
            tools_dir: root.join("tools"),
        };
        let provider: std::sync::Arc<dyn LlmProvider> =
            fixed_provider("should never be called".into());
        let opts = LaneOptions {
            provider,
            model: "test".into(),
            reasoning_effort: None,
            sessions_window: 5,
            max_candidates: 3,
            dry_run: true,
        };
        let summary = pollster_block(run_once(&paths, &opts)).expect("dry run");
        assert!(summary.contains("dry run"));
        assert!(!predream_dir(&harness).exists(), "dry run must not write");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn empty_digest_produces_a_no_candidates_report_never_a_candidate() {
        let root =
            std::env::temp_dir().join(format!("sigil-predream-quiet-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let harness = root.join("harness");
        let sessions = root.join("sessions");
        std::fs::create_dir_all(&sessions).expect("mkdir");
        std::fs::write(
            sessions.join("20261203-000009.jsonl"),
            r#"{"e":"tool_result","id":"","name":"ls","ok":true,"output":"ok"}"#,
        )
        .expect("session");
        let paths = LanePaths {
            sessions_dir: sessions,
            harness_dir: harness.clone(),
            tools_dir: root.join("tools"),
        };
        let provider: std::sync::Arc<dyn LlmProvider> = fixed_provider("nope".into());
        let opts = LaneOptions {
            provider,
            model: "test".into(),
            reasoning_effort: None,
            sessions_window: 5,
            max_candidates: 3,
            dry_run: false,
        };
        let summary = pollster_block(run_once(&paths, &opts)).expect("quiet run");
        assert!(summary.contains("no signals"));
        let report = std::fs::read_dir(predream_dir(&harness)).expect("dir");
        let names: Vec<String> = report
            .flatten()
            .filter_map(|e| e.file_name().into_string().ok())
            .collect();
        assert!(names.iter().any(|n| n.ends_with("-lane.md")));
        assert!(names.iter().all(|n| !n.ends_with(".meta.json")));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn schedule_is_idempotent_and_uses_the_predream_kind() {
        let dir = std::env::temp_dir().join(format!("sigil-predream-sched-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("mkdir");
        let msg1 = schedule(&dir, 24).expect("schedule");
        let msg2 = schedule(&dir, 12).expect("reschedule");
        assert!(msg1.contains("every 24h"));
        assert!(msg2.contains("every 12h"));
        let jobs = crate::cron::load(&dir.join("cron.json"));
        assert_eq!(jobs.len(), 1, "reschedule replaces, never duplicates");
        assert_eq!(jobs[0].kind, "predream");
        assert_eq!(jobs[0].id, "predream");
        assert_eq!(jobs[0].interval_secs, Some(12 * 3600));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Tiny block_on helper: the lane is async, the tests are not. A bare
    /// Handle::block_on inside a tokio runtime panics — these tests never
    /// enter one, so a minimal single-threaded builder is safe here.
    fn pollster_block<T>(fut: impl std::future::Future<Output = T>) -> T {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("rt");
        rt.block_on(fut)
    }
}
