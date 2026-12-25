//! Evolution tools: let the model extend its own toolset and improve
//! its own harness.
//!
//! Phase B 边界说明：本模块的 std::fs 操作对象是 agent 自管理目录
//! （tools_dir / refinements.jsonl / harness 文件）—— 非"执行世界"（用户
//! 项目文件），不走 FsProvider 缝隙（对齐 dsh：seam 覆盖用户世界操作）。
//!
//! `create_lua_tool` — the model stages Lua candidates without executing or
//! publishing them. Promotion and scripted-tool restoration are unavailable
//! through model tool calls.
//!
//! `improve_harness` — the model edits its own instruction layer
//! (system prompt / skills), the AHE loop's second mutation surface.
//!
//! This is the minimal AHE (Agentic Harness Evolution) loop: the agent
//! observes a need → writes a tool or updates its prompt → the harness
//! grows. All persistent, all recompile-free.

use async_trait::async_trait;
use serde_json::{Value, json};

use crate::tools::{Tool, ToolOutput};

/// Runtime hook to hot-register a new scripted tool (used by the agent
/// loop's evolution path). Sends a `HotOp` into the registry's queue.
pub type RegisterHook = Box<dyn Fn(&str, std::path::PathBuf) + Send + Sync>;

/// Runtime hook to hot-unregister a scripted tool at runtime.
pub type UnregisterHook = Box<dyn Fn(&str) + Send + Sync>;

/// File-stem-safe tool name: keep ASCII alphanumerics and underscores,
/// drop everything else (the name becomes the Lua file name).
fn sanitize_name(name: &str) -> String {
    name.chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '_')
        .collect()
}

/// Protect configured capability roots from static symlink escapes. This is
/// not a substitute for OS isolation against concurrent path replacement.
fn checked_asset_path(root: &std::path::Path, path: &std::path::Path) -> anyhow::Result<()> {
    crate::safety::authorize_write_in(path, &[root.to_path_buf()])?;
    match std::fs::symlink_metadata(path) {
        Ok(m) if m.file_type().is_symlink() => {
            anyhow::bail!("refusing symbolic link capability asset")
        }
        Ok(_) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e.into()),
    }
}

fn read_existing(path: &std::path::Path) -> anyhow::Result<Option<String>> {
    match std::fs::read_to_string(path) {
        Ok(content) => Ok(Some(content)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}

fn restore_effect(
    root: &std::path::Path,
    path: &std::path::Path,
    expected: Option<&str>,
    previous: Option<&str>,
) -> anyhow::Result<()> {
    // Both comparison and restoration are protected by the same directory
    // lock as forward writes. Bytes detect ordinary conflicts, not ABA.
    crate::harness::lock::with_dir_lock(root, || {
        if crate::safety::is_frozen() {
            anyhow::bail!("frozen mode: effect restoration disabled");
        }
        checked_asset_path(root, path)?;
        if read_existing(path)?.as_deref() != expected {
            anyhow::bail!("rollback conflict: asset changed since this effect was recorded");
        }
        match previous {
            Some(content) => crate::harness::versions::atomic_write(path, content.as_bytes())?,
            None => std::fs::remove_file(path)?,
        }
        Ok(())
    })
}

/// Tool that manages Lua scripted tools at runtime: create, update
/// (overwrite + hot-refresh), delete, and list.
pub struct CreateLuaToolTool {
    /// Where scripted tools live (hot-loaded by the registry).
    pub tools_dir: std::path::PathBuf,
    /// Harness dir — staging area + reports + audit log live under it.
    /// Falls back to the XDG default when absent.
    pub harness_dir: Option<std::path::PathBuf>,
    /// Runtime handle to hot-register tools without restart.
    #[cfg_attr(not(test), allow(dead_code))]
    pub register: RegisterHook,
    /// Runtime handle to hot-unregister tools without restart. Unused while
    /// model-directed deletion is refused; kept for the future trusted
    /// removal entry point ( unconditional allow: the reads land only in
    /// that future code path, and `cfg_attr(not(test))` would not suppress
    /// dead_code in test builds ).
    #[allow(dead_code)]
    pub unregister: UnregisterHook,
}

#[async_trait]
impl Tool for CreateLuaToolTool {
    fn name(&self) -> &str {
        "create_lua_tool"
    }

    fn description(&self) -> &str {
        "Stage Lua scripted tool candidates with create, update, or candidate. Staging does not execute candidate code or publish a tool. No independent evaluation or trusted host promotion entry point is currently available; this tool cannot publish candidates. List shows existing scripted tools. Deletion, promotion and restoration are not available through model tool calls; they require a trusted host entry point. Lua has a host table with file, environment, date and JSON helpers. Default LuaJIT FFI is available and is not a security sandbox."
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "action": {
                    "type": "string",
                    "enum": ["create", "update", "candidate", "list"],
                    "description": "create/update/candidate stage without executing code. There is currently no independent evaluation or trusted host promotion entry point; this tool cannot publish candidates. Delete, promote and rollback are unavailable to model tool calls; list shows names."
                },
                "name": { "type": "string", "description": "Tool name (alphanumeric + underscore; becomes the Lua file name)" },
                "code": { "type": "string", "description": "Full Lua source. Must return a function(args) -> result. Header comments: -- desc: ..., -- schema: {...}, and at least two -- test: {\"args\": {...}, \"expect\": \"substring\"} lines; these author-supplied checks are not independent evaluation" }
            },
            "required": []
        })
    }

    async fn run(&self, args: &Value) -> anyhow::Result<ToolOutput> {
        let action = args
            .get("action")
            .and_then(Value::as_str)
            .unwrap_or("create")
            .to_string();

        if action == "list" {
            let mut names: Vec<String> = Vec::new();
            if let Ok(entries) = std::fs::read_dir(&self.tools_dir) {
                for e in entries.flatten() {
                    if let Some(stem) = e.path().file_stem().and_then(|s| s.to_str())
                        && e.path().extension().map(|x| x == "lua").unwrap_or(false)
                    {
                        names.push(stem.to_string());
                    }
                }
                names.sort();
            }
            let text = if names.is_empty() {
                "no scripted tools yet".to_string()
            } else {
                format!("scripted tools: {}", names.join(", "))
            };
            return Ok(ToolOutput { text });
        }

        // SIGIL_FREEZE=1 (benchmark Phase B): evolution writes are disabled —
        // the capability surface must stay byte-identical to its Phase-A end
        // state so held-out scores measure transfer, not further evolution.
        if crate::safety::is_frozen() {
            return Err(anyhow::anyhow!(
                "frozen mode (SIGIL_FREEZE=1): create_lua_tool writes are disabled for this run; use existing tools only"
            ));
        }

        // Writes (create/update/delete) take the directory lock so
        // concurrent sigil instances never interleave "read old →
        // archive → write new" on the same tool.
        let harness = self
            .harness_dir
            .clone()
            .unwrap_or_else(crate::harness::default_harness_dir);

        // Staging never executes candidate code. Model-controlled promotion
        // and restoration are disabled pending an independent trusted path.
        if matches!(
            action.as_str(),
            "candidate" | "promote" | "rollback" | "delete"
        ) {
            let name = args
                .get("name")
                .and_then(Value::as_str)
                .filter(|n| !n.is_empty())
                .map(sanitize_name)
                .filter(|n| !n.is_empty())
                .ok_or_else(|| anyhow::anyhow!("{action} requires a non-empty 'name'"))?;

            if crate::tools::scripted_name_reserved(&name) {
                anyhow::bail!("tool name '{name}' is reserved for native or MCP tools");
            }

            if action == "rollback" {
                anyhow::bail!(
                    "scripted tool rollback is unavailable to model tool calls; a trusted host restoration entry point is not yet available"
                );
            }

            if action == "promote" {
                anyhow::bail!(
                    "promotion is unavailable to model tool calls; independent evaluation and a trusted host promotion entry point are not yet available"
                );
            }

            if action == "delete" {
                anyhow::bail!(
                    "scripted tool deletion is unavailable to model tool calls; a trusted host removal entry point is not yet available"
                );
            }
            // Staging must not run candidate code in this process.
            let code = args
                .get("code")
                .and_then(Value::as_str)
                .filter(|c| !c.is_empty())
                .ok_or_else(|| anyhow::anyhow!("candidate requires non-empty 'code'"))?;
            let staged = crate::evolution::stage(&harness, &name, code)
                .map_err(|e| anyhow::anyhow!("candidate rejected: {e}"))?;
            return Ok(ToolOutput {
                text: format!(
                    "candidate {} ({}) staged without execution. Nothing promoted; independent evaluation and a trusted host promotion entry point are not yet available.",
                    staged.id, staged.name
                ),
            });
        }

        crate::harness::lock::with_dir_lock(&self.tools_dir, || {
            let name = args
                .get("name")
                .and_then(Value::as_str)
                .filter(|n| !n.is_empty())
                .ok_or_else(|| anyhow::anyhow!("{} requires a non-empty 'name'", action))?;

            // Sanitize the name into a safe file stem (drop unsafe chars).
            let safe: String = name
                .chars()
                .filter(|c| c.is_ascii_alphanumeric() || *c == '_')
                .collect();
            if safe.is_empty() {
                anyhow::bail!("tool name must contain alphanumerics");
            }
            if crate::tools::scripted_name_reserved(&safe) {
                anyhow::bail!("tool name '{safe}' is reserved for native or MCP tools");
            }
            match action.as_str() {
                "update" | "create" => {
                    let code = args
                        .get("code")
                        .and_then(Value::as_str)
                        .filter(|c| !c.is_empty())
                        .ok_or_else(|| anyhow::anyhow!("{} requires non-empty 'code'", action))?;
                    // Schema gate (Round-3 poison-tool fix): validate the
                    // `-- schema:` header BEFORE anything is written. A
                    // schema that survives sanitize but is still unsound
                    // (bad type names, `required` naming a missing key,
                    // prose in `pattern`) makes every later request that
                    // advertises the tool fail at the endpoint, which
                    // poisons the rest of the run. Refusing it here (a)
                    // hands the model an actionable error it can fix next
                    // turn, and (b) never clobbers a good previous version.
                    if let Some(schema) = crate::tools::schema_check::extract_schema_from_code(code)
                        .map_err(anyhow::Error::msg)?
                    {
                        crate::tools::schema_check::validate(&schema).map_err(|e| {
                            anyhow::anyhow!(
                                "-- schema rejected: {e}. Nothing was written — fix the header and retry."
                            )
                        })?;
                    }
                    if args.get("force_unverified").and_then(Value::as_bool) == Some(true) {
                        anyhow::bail!(
                            "force_unverified is no longer supported; provide verification cases"
                        );
                    }
                    let staged = crate::evolution::stage(&harness, &safe, code)?;
                    Ok(ToolOutput {
                        text: format!(
                            "candidate {} ({safe}) staged without execution. Nothing promoted; independent evaluation and a trusted host promotion entry point are not yet available.",
                            staged.id
                        ),
                    })
                }
                other => anyhow::bail!("unknown action: {other}"),
            }
        })
    }
}

/// Tool that lets the model improve its own harness (prompt + skills).
pub struct ImproveHarnessTool {
    /// Absolute path to the harness dir (system_prompt.md lives here).
    pub harness_dir: std::path::PathBuf,
    /// Session-local harness dir (optional). When set, `scope=local`
    /// writes land here instead of the global dir — the session's
    /// private experiment surface (prime-agent local/global dual-track).
    /// `None` = no local layer; scope=local is rejected with a hint.
    pub local_dir: Option<std::path::PathBuf>,
    /// Live prompt state to update after writes (so the running agent
    /// sees edits immediately). `None` = isolated (tests).
    pub prompt_state: Option<std::sync::Arc<std::sync::RwLock<crate::harness::PromptState>>>,
    /// Agent-loop Lua hooks dir (P-C: the model edits its own policy
    /// modules). `None` = hooks actions rejected with a hint (start
    /// sigil with --hooks-dir to enable).
    pub hooks_dir: Option<std::path::PathBuf>,
    /// Cordis P1: runtime revertible-effect tracker. When set, every write
    /// (edit_prompt / add_skill / edit_hook / delete_hook) registers an
    /// explicit inverse so the change can be rolled back *at runtime* via
    /// the `revert_effects` tool — LIFO, in-process. `None` = no runtime
    /// revert tracking (writes still work and remain covered by the durable
    /// on-disk `skill_rollback` archive).
    pub effects: Option<std::sync::Arc<crate::revertible::EffectTracker>>,
}

/// Re-run the live-prompt refresh from owned/clone-able handles. Identical
/// to the inline `refresh_state` closure in `run`, but taking `&`/owned
/// params so the revertible-effect inverse closures (which must be `'static`)
/// can call it. No-op when `prompt_state` is `None` (isolated/tests) or the
/// lock is poisoned.
fn refresh_prompt_state(
    prompt_state: &Option<std::sync::Arc<std::sync::RwLock<crate::harness::PromptState>>>,
    harness_dir: &std::path::Path,
    local_dir: Option<&std::path::Path>,
) {
    let Some(state) = prompt_state else {
        return;
    };
    let Ok(mut s) = state.write() else {
        return;
    };
    if let Ok(merged) = crate::harness::Harness::load_with_local(Some(harness_dir), local_dir) {
        s.system_prompt = merged.system_prompt;
        s.skills = merged.skills;
        s.experience = experience_index_for(local_dir, harness_dir);
    }
}

/// Require an evidence-backed `reason` for a harness write (the
/// refinement gate). The model must justify why the change is a
/// durable, generally-useful improvement — mirrors prime-agent's
/// `/refine` review gate, minus the extra LLM round-trip.
fn gated_reason(args: &Value) -> anyhow::Result<&str> {
    let reason = args
        .get("reason")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|r| !r.is_empty())
        .ok_or_else(|| {
            anyhow::anyhow!(
                "improve_harness requires 'reason': explain in one sentence why this change is a durable, evidence-backed improvement (noise edits are rejected)"
            )
        })?;
    Ok(reason)
}

/// Append one refinement event to `harness_dir/refinements.jsonl`.
/// Append-only (O_APPEND) so concurrent instances never interleave
/// lines.
pub(crate) fn record_refinement(harness_dir: &std::path::Path, event: &Value) {
    use std::io::Write;
    let path = harness_dir.join("refinements.jsonl");
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
    {
        let line = serde_json::to_string(event).unwrap_or_default();
        let _ = writeln!(f, "{line}");
    }
}

/// Stable refinement id: `action:scope-independent content fingerprint`.
/// Scope is deliberately NOT part of the id — the same improvement
/// applied first as scope=local and later promoted to scope=global
/// keeps one id, so the merged audit can dedupe them (local wins).
pub fn refinement_id(action: &str, fingerprint: &str) -> String {
    format!("{action}:{}", fnv1a_hex(fingerprint))
}

/// FNV-1a 64-bit, first 8 hex chars. Stable across processes (unlike
/// std's DefaultHasher, which seeds randomly per process — ids must
/// survive restarts and match across the local/global files).
fn fnv1a_hex(s: &str) -> String {
    let mut h: u64 = 0xcbf29ce484222325;
    for b in s.as_bytes() {
        h ^= u64::from(*b);
        h = h.wrapping_mul(0x100000001b3);
    }
    format!("{:08x}", h)
}

/// Load every refinement event from one `refinements.jsonl`
/// (bad lines are skipped — append-only logs can be truncated).
pub fn load_refinements(dir: &std::path::Path) -> Vec<Value> {
    let Ok(text) = std::fs::read_to_string(dir.join("refinements.jsonl")) else {
        return Vec::new();
    };
    text.lines()
        .filter_map(|l| serde_json::from_str(l).ok())
        .collect()
}

/// Merge the global and session-local refinement histories into one
/// view (the prime-agent `mergeRefinementHistory` pattern): events
/// are keyed by their stable id, local entries win over same-id
/// global ones, and ordering follows first appearance. Events without
/// an id (legacy lines) get a content-derived fallback id so they are
/// never collapsed onto each other.
pub fn load_merged_refinements(
    local: Option<&std::path::Path>,
    global: &std::path::Path,
) -> Vec<Value> {
    let mut by_id: std::collections::HashMap<String, Value> = std::collections::HashMap::new();
    let mut order: Vec<String> = Vec::new();
    let mut push = |ev: Value| {
        let id = ev
            .get("id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| fnv1a_hex(&serde_json::to_string(&ev).unwrap_or_default()));
        if !by_id.contains_key(&id) {
            order.push(id.clone());
        }
        by_id.insert(id, ev); // later insert (local) wins
    };
    for ev in load_refinements(global) {
        push(ev);
    }
    if let Some(local) = local {
        for ev in load_refinements(local) {
            push(ev);
        }
    }
    order
        .into_iter()
        .filter_map(|id| by_id.remove(&id))
        .collect()
}

/// Cap for the auto-injected refinement index: number of entries.
pub const EXPERIENCE_INDEX_MAX_ENTRIES: usize = 16;
/// Cap for the auto-injected refinement index: bytes of rendered lines.
pub const EXPERIENCE_INDEX_MAX_BYTES: usize = 1536;

/// Render the merged refinement history as a compact, capped index
/// section for the live system prompt — the Harness²-style
/// "experience library guides future proposals" feedback loop
/// (research note: wiki savvy-harness2-jev-combo-20261225.md §6).
///
/// v1 is a chronological tail (newest lessons kept), not the
/// retrieval-ranked selection of the paper. Read failures degrade to
/// an empty section; entries dropped by the caps are stated in an
/// explicit omission line, never silently.
///
/// Cache discipline: callers must bake the result into
/// [`crate::harness::PromptState`] and never re-render per turn — the
/// prompt prefix stays byte-stable across turns and changes only when
/// the harness itself reloads (which already breaks the prefix).
pub fn experience_index(
    local: Option<&std::path::Path>,
    global: &std::path::Path,
    max_entries: usize,
    max_bytes: usize,
) -> String {
    let events = load_merged_refinements(local, global);
    if events.is_empty() || max_entries == 0 {
        return String::new();
    }
    // Newest tail: the last events are the freshest lessons; the head
    // is ancient history and the first to be dropped.
    let skip = events.len().saturating_sub(max_entries);
    let window: &[Value] = &events[skip..];
    let mut lines: Vec<String> = Vec::with_capacity(window.len());
    let mut used = 0usize;
    let mut omitted = skip;
    for ev in window {
        let line = experience_line(ev);
        if !lines.is_empty() && used + line.len() + 1 > max_bytes {
            omitted += window.len() - lines.len();
            break;
        }
        used += line.len() + 1;
        lines.push(line);
    }
    let mut out = String::from("\n\n# Harness refinement history (auto-indexed)\n\n");
    for line in &lines {
        out.push_str(line);
        out.push('\n');
    }
    if omitted > 0 {
        out.push_str(&format!(
            "(+{omitted} older entries omitted — full log: read_file on \
             refinements.jsonl in the harness dir)\n"
        ));
    }
    out.push_str(
        "\nBefore create_lua_tool / improve_harness / edit_hook proposals, scan \
         this list for the same failure mode or a precedent; cite the entry id \
         when repeating or reverting a change.\n",
    );
    out
}

/// Default-capped variant for the prompt-state builders.
pub fn experience_index_for(local: Option<&std::path::Path>, global: &std::path::Path) -> String {
    experience_index(
        local,
        global,
        EXPERIENCE_INDEX_MAX_ENTRIES,
        EXPERIENCE_INDEX_MAX_BYTES,
    )
}

/// Scalar field → text: strings unquoted, numbers/bools via to_string,
/// other shapes (objects/arrays/null) are ignored. Accepts numeric
/// `evolution`/`cases` values, which is what real promote events write.
fn field_text(ev: &Value, key: &str) -> String {
    match ev.get(key) {
        Some(Value::String(s)) => s.clone(),
        Some(v @ (Value::Number(_) | Value::Bool(_))) => v.to_string(),
        _ => String::new(),
    }
}

/// Flatten any control character (newline / tab / CR) to a space so one
/// event always renders as exactly one index line — `reason` is
/// model-authored text and must not be able to fabricate extra lines.
fn one_line(s: &str) -> String {
    s.chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect()
}

/// One index line per refinement event. Harness writes carry the
/// lesson in `reason`; tool-lifecycle events (promote / rollback /
/// predream) fall back to the asset name + evolution id.
fn experience_line(ev: &Value) -> String {
    let mut action = field_text(ev, "action");
    if action.is_empty() {
        action = "refinement".to_string();
    }
    let mut scope = field_text(ev, "scope");
    if scope.is_empty() {
        scope = field_text(ev, "asset");
    }
    let detail = {
        let reason = field_text(ev, "reason");
        if !reason.trim().is_empty() {
            truncate_detail(reason.trim(), 96)
        } else {
            let name = field_text(ev, "name");
            let evolution = field_text(ev, "evolution");
            match (name.is_empty(), evolution.is_empty()) {
                (false, false) => {
                    truncate_detail(&format!("tool '{name}' (evolution {evolution})"), 96)
                }
                (false, true) => truncate_detail(&format!("tool '{name}'"), 96),
                (true, false) => truncate_detail(&format!("evolution {evolution}"), 96),
                (true, true) => field_text(ev, "id"),
            }
        }
    };
    let mut status = field_text(ev, "result");
    if status.is_empty() {
        status = field_text(ev, "verdict");
    }
    let ts = field_text(ev, "ts");
    let head = match (scope.is_empty(), detail.is_empty()) {
        (false, false) => format!("- [{action}] {scope} — {detail}"),
        (false, true) => format!("- [{action}] {scope}"),
        (true, false) => format!("- [{action}] {detail}"),
        (true, true) => format!("- [{action}]"),
    };
    let line = match (status.is_empty(), ts.is_empty()) {
        (false, false) => format!("{head} ({status}, {ts})"),
        (false, true) => format!("{head} ({status})"),
        (true, false) => format!("{head} ({ts})"),
        (true, true) => head,
    };
    one_line(&line)
}

/// Char-cap a detail string, ellipsis-terminated when cut.
fn truncate_detail(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        return s.to_string();
    }
    let mut out: String = s.chars().take(max_chars).collect();
    out.push('…');
    out
}

#[async_trait]
impl Tool for ImproveHarnessTool {
    fn name(&self) -> &str {
        "improve_harness"
    }

    fn description(&self) -> &str {
        "Improve sigil's own harness (the instruction layer). Actions: \
         'edit_prompt' (replace system_prompt.md — content is the new full \
         prompt), 'add_skill' (create a skill markdown file whose first \
         line is '> short description', reusable by future sessions), \
         'list_skills' (list existing skills), \
         'edit_hook' (write an agent-loop Lua hook, e.g. on_tool_result.lua \
         — content is the full Lua source and must return a function; it \
         becomes live from the very next turn, no restart), 'delete_hook' \
         (remove a hook), 'list_hooks' (list hook files). \
         Optional 'scope': 'global' edits the shared harness \
         that persists across sessions; 'local' edits the session-local \
         harness (available when sigil was started with --local-harness-dir). \
         When a local layer exists, the DEFAULT scope is 'local': run \
         experiments in the session layer — the global harness is the \
         reviewed, cross-session surface, so write there only when the \
         change is a durable, generally-useful improvement (and pass \
         scope='global' explicitly). \
         Every write REQUIRES a 'reason' field: one sentence of evidence \
         why this change is a durable, generally-useful improvement. \
         Noise edits (empty/identical content, too-short prompts) are \
         rejected, and every accepted edit is appended to \
         refinements.jsonl for audit. Use sparingly for durable, \
         generally-useful improvements; the harness persists across \
         sessions."
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "action": {
                    "type": "string",
                    "enum": ["edit_prompt", "add_skill", "list_skills", "edit_hook", "delete_hook", "list_hooks"],
                    "description": "What to do"
                },
                "scope": {
                    "type": "string",
                    "enum": ["global", "local"],
                    "description": "Where to write: 'local' (default when a local layer exists, i.e. --local-harness-dir was passed) edits the session-local harness; 'global' edits the shared persistent harness — use it only for durable, cross-session improvements."
                },
                "content": {
                    "type": "string",
                    "description": "For edit_prompt: the new full system prompt text. For add_skill: the full skill markdown (first line: '> short description'). For edit_hook: the full Lua source (must return a function taking the ctx table)."
                },
                "name": {
                    "type": "string",
                    "description": "For add_skill: skill file name (no extension). For edit_hook/delete_hook: hook file name WITH the on_ prefix and .lua extension (e.g. on_tool_result.lua)."
                },
                "reason": {
                    "type": "string",
                    "description": "REQUIRED for edit_prompt/add_skill/edit_hook/delete_hook: one sentence of evidence why this change is a durable improvement. Rejected if missing."
                }
            },
            "required": ["action"]
        })
    }

    /// Cordis P3: this tool's writes are runtime-revertible (P1) when it is
    /// wired with a live `EffectTracker`. Without one (`effects: None`,
    /// e.g. a bare test construction) it does not participate → `None`.
    fn revertible(&self) -> Option<bool> {
        Some(self.effects.is_some())
    }

    async fn run(&self, args: &Value) -> anyhow::Result<ToolOutput> {
        let action = args
            .get("action")
            .and_then(Value::as_str)
            .unwrap_or_default();
        // local/global dual-track: scope=local writes to the session-local
        // harness dir (when one is configured); default is the global dir.
        // With a local layer configured, the DEFAULT scope is "local"
        // (prime-agent semantics: experiments land in the session layer
        // unless the model explicitly asks for global) — global writes
        // are the explicit, cross-session decision.
        let scope =
            args.get("scope")
                .and_then(Value::as_str)
                .unwrap_or(if self.local_dir.is_some() {
                    "local"
                } else {
                    "global"
                });
        let target_dir = match scope {
            "global" => self.harness_dir.clone(),
            "local" => self.local_dir.clone().ok_or_else(|| {
                anyhow::anyhow!(
                    "scope=local requires a session-local harness dir — start sigil with --local-harness-dir <dir>"
                )
            })?,
            other => anyhow::bail!("unknown scope: {other} (expected 'global' or 'local')"),
        };
        // Refresh the live prompt state from the merged global+local
        // view, so the running agent sees this write on the very next
        // turn (global writes show up too — unless a local layer
        // shadows the same asset).
        // DRY: delegate to the shared refresh helper so prompt, skills
        // AND the experience index stay in lockstep on the live write
        // path (Phase 82 — the inline copy here had drifted before).
        let refresh_state = || {
            refresh_prompt_state(
                &self.prompt_state,
                &self.harness_dir,
                self.local_dir.as_deref(),
            );
        };
        // SIGIL_FREEZE=1 (benchmark Phase B): harness writes are disabled.
        // Read-only actions (list_skills / show) stay available below.
        let frozen = crate::safety::is_frozen();
        if frozen && !matches!(action, "list_skills" | "list_hooks") {
            return Err(anyhow::anyhow!(
                "frozen mode (SIGIL_FREEZE=1): improve_harness writes are disabled for this run; list_skills/list_hooks remain available"
            ));
        }
        // Writes (edit_prompt / add_skill) take the directory lock so
        // concurrent sigil instances never interleave "read old →
        // archive → write new" on the harness assets. list_skills is
        // read-only and stays outside the lock. The lock follows the
        // target dir: local writes lock the local dir, global the global.
        let perform = || match action {
            "edit_prompt" => {
                let content = args
                    .get("content")
                    .and_then(Value::as_str)
                    .ok_or_else(|| anyhow::anyhow!("edit_prompt requires 'content'"))?;
                // Refinement gate: evidence-backed edits only. A reason
                // is required so harness changes are auditable and
                // reviewable (mirrors prime-agent's /refine review).
                let reason = gated_reason(args)?;
                let path = target_dir.join("system_prompt.md");
                checked_asset_path(&target_dir, &path)?;
                let old_file = read_existing(&path)?;
                let old = old_file.as_deref().unwrap_or_default();
                // Quality gate: a full prompt replacement must actually
                // change something and stay substantial.
                if content.trim().is_empty() {
                    anyhow::bail!("edit_prompt: content is empty");
                }
                if content.chars().count() < 100 {
                    anyhow::bail!(
                        "edit_prompt: content too short ({} chars, min 100) — a full system prompt is needed; small tweaks belong in the 'reason' or a skill",
                        content.chars().count()
                    );
                }
                if old.trim() == content.trim() {
                    anyhow::bail!(
                        "edit_prompt: content identical to the current prompt — no change. If you meant a small tweak, say what changed in 'reason'"
                    );
                }
                // Snapshot the current prompt before replacing it.
                if let Some(old) = old_file.as_deref() {
                    crate::harness::versions::backup_checked(
                        &target_dir,
                        "prompt",
                        "system_prompt",
                        old,
                    )?;
                }
                crate::harness::versions::atomic_write(&path, content.as_bytes())?;
                crate::harness::versions::gc(
                    &target_dir,
                    "prompt",
                    "system_prompt",
                    crate::harness::versions::AUTO_KEEP,
                );
                refresh_state();
                // Cordis P1: register the inverse so this prompt replacement
                // is revertible at runtime (restore the previous content, or
                // delete the file if there was none).
                if let Some(effects) = &self.effects {
                    let p = path.clone();
                    let root = target_dir.clone();
                    let prev = old_file.clone();
                    let expected = content.to_owned();
                    let ps = self.prompt_state.clone();
                    let hd = self.harness_dir.clone();
                    let ld = self.local_dir.clone();
                    effects.record(crate::revertible::EvolveEffect::new(
                        format!("edit_prompt ({scope}): system_prompt.md"),
                        Box::new(move || {
                            restore_effect(&root, &p, Some(&expected), prev.as_deref())?;
                            refresh_prompt_state(&ps, &hd, ld.as_deref());
                            Ok(())
                        }),
                    ));
                }
                record_refinement(
                    &target_dir,
                    &json!({
                        "ts": crate::session::chrono_like_timestamp(),
                        "id": refinement_id("edit_prompt", content),
                        "action": "edit_prompt",
                        "scope": scope,
                        "reason": reason,
                        "result": "ok",
                    }),
                );
                Ok(ToolOutput {
                    text: format!(
                        "system_prompt.md updated ({} chars). It is live — the very next turn uses it.",
                        content.chars().count()
                    ),
                })
            }
            "add_skill" => {
                let name = args
                    .get("name")
                    .and_then(Value::as_str)
                    .ok_or_else(|| anyhow::anyhow!("add_skill requires 'name'"))?;
                let content = args
                    .get("content")
                    .and_then(Value::as_str)
                    .ok_or_else(|| anyhow::anyhow!("add_skill requires 'content'"))?;
                // Refinement gate: evidence-backed edits only.
                let reason = gated_reason(args)?;
                // Constrain the name to a safe file stem (drop unsafe).
                let safe: String = name
                    .chars()
                    .filter(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
                    .collect();
                if safe.is_empty() {
                    anyhow::bail!("skill name must contain alphanumerics");
                }
                let skills_dir = target_dir.join("skills");
                std::fs::create_dir_all(&skills_dir)?;
                let path = skills_dir.join(format!("{safe}.md"));
                checked_asset_path(&target_dir, &path)?;
                // Quality gate: a skill needs a description header, a
                // real body, and must not be a no-op rewrite.
                if content.trim().is_empty() {
                    anyhow::bail!("add_skill: content is empty");
                }
                if content.chars().count() < 50 {
                    anyhow::bail!(
                        "add_skill: content too short ({} chars, min 50)",
                        content.chars().count()
                    );
                }
                let first_line = content.lines().next().unwrap_or("");
                if !first_line.starts_with("> ") {
                    anyhow::bail!(
                        "add_skill: content must start with '> short description' as its first line"
                    );
                }
                let prev_skill = read_existing(&path)?;
                if let Some(existing) = prev_skill.as_deref()
                    && existing.trim() == content.trim()
                {
                    anyhow::bail!(
                        "add_skill: skill '{safe}' already exists with identical content — no change"
                    );
                }
                // Capture the previous skill content (if any) BEFORE the
                // write, so the revertible-effect inverse can restore it.
                // Snapshot the previous version if this skill exists.
                if let Some(old) = prev_skill.as_deref() {
                    crate::harness::versions::backup_checked(&target_dir, "skills", &safe, old)?;
                }
                crate::harness::versions::atomic_write(&path, content.as_bytes())?;
                crate::harness::versions::gc(
                    &target_dir,
                    "skills",
                    &safe,
                    crate::harness::versions::AUTO_KEEP,
                );
                refresh_state();
                // Cordis P1: register the inverse so this skill write is
                // revertible at runtime (restore the previous skill, or
                // delete the file if it was newly created).
                if let Some(effects) = &self.effects {
                    let p = path.clone();
                    let root = target_dir.clone();
                    let prev = prev_skill.clone();
                    let expected = content.to_owned();
                    let ps = self.prompt_state.clone();
                    let hd = self.harness_dir.clone();
                    let ld = self.local_dir.clone();
                    effects.record(crate::revertible::EvolveEffect::new(
                        format!("add_skill ({scope}): {safe}.md"),
                        Box::new(move || {
                            restore_effect(&root, &p, Some(&expected), prev.as_deref())?;
                            refresh_prompt_state(&ps, &hd, ld.as_deref());
                            Ok(())
                        }),
                    ));
                }
                // Detect dependency cycles across all skills and warn
                // (the write succeeds — a cycle is a quality problem,
                // not a reason to reject the skill).
                let all_skills = crate::harness::load_skills(&skills_dir);
                let cycles = crate::harness::find_dependency_cycles(&all_skills);
                record_refinement(
                    &target_dir,
                    &json!({
                        "ts": crate::session::chrono_like_timestamp(),
                        "id": refinement_id("add_skill", &format!("{safe}\n{content}")),
                        "action": "add_skill",
                        "scope": scope,
                        "name": safe,
                        "reason": reason,
                        "result": "ok",
                    }),
                );
                let mut text = format!(
                    "skill '{safe}' written to {}. It is live — relevant prompts inline it from the very next turn.",
                    path.display()
                );
                if !cycles.is_empty() {
                    let desc: Vec<String> = cycles.iter().map(|c| c.join(" -> ")).collect();
                    text.push_str(&format!(
                        "\n\nWARNING: dependency cycle(s) detected: {}",
                        desc.join("; ")
                    ));
                    text.push_str(" — break the cycle by removing a depends_on line.");
                }
                Ok(ToolOutput { text })
            }
            "list_skills" => {
                let skills_dir = target_dir.join("skills");
                let skills = crate::harness::load_skills(&skills_dir);
                let cycles = crate::harness::find_dependency_cycles(&skills);
                if skills.is_empty() {
                    return Ok(ToolOutput {
                        text: "no skills yet".to_string(),
                    });
                }
                let mut lines = Vec::new();
                for s in &skills {
                    let dep = if s.depends_on.is_empty() {
                        String::new()
                    } else {
                        format!("  depends_on: {}", s.depends_on.join(", "))
                    };
                    lines.push(format!("- {} — {}{}", s.name, s.description, dep));
                }
                if !cycles.is_empty() {
                    let desc: Vec<String> = cycles.iter().map(|c| c.join(" -> ")).collect();
                    lines.push(String::new());
                    lines.push(format!("⚠ dependency cycle(s): {}", desc.join("; ")));
                }
                Ok(ToolOutput {
                    text: lines.join("\n"),
                })
            }
            "list_hooks" => {
                let hooks_dir = self.hooks_dir.clone().ok_or_else(|| {
                    anyhow::anyhow!("list_hooks: no hooks dir — start sigil with --hooks-dir <dir>")
                })?;
                let mut names: Vec<String> = Vec::new();
                if let Ok(entries) = std::fs::read_dir(&hooks_dir) {
                    for e in entries.flatten() {
                        if e.path().extension().map(|x| x == "lua").unwrap_or(false)
                            && let Some(stem) = e.path().file_name().and_then(|s| s.to_str())
                        {
                            names.push(stem.to_string());
                        }
                    }
                    names.sort();
                }
                Ok(ToolOutput {
                    text: if names.is_empty() {
                        "no hooks yet — write one with edit_hook (e.g. on_tool_result.lua)"
                            .to_string()
                    } else {
                        format!("hooks: {}", names.join(", "))
                    },
                })
            }
            "edit_hook" | "delete_hook" => {
                // Hooks are policy modules the model evolves (P-C). Like
                // scripted tools, they reload from disk on every use, so
                // an edit is live from the very next turn — no
                // registration step, no restart.
                let hooks_dir = self.hooks_dir.clone().ok_or_else(|| {
                    anyhow::anyhow!("{action}: no hooks dir — start sigil with --hooks-dir <dir>")
                })?;
                let name = args
                    .get("name")
                    .and_then(Value::as_str)
                    .filter(|n| !n.is_empty())
                    .ok_or_else(|| {
                        anyhow::anyhow!(
                            "{action} requires a non-empty 'name' (e.g. on_tool_result.lua)"
                        )
                    })?;
                // Constrain to a safe file name: hook files are loaded
                // by exact name, so drop path separators and dots.
                // Accept both "on_tool_result" and "on_tool_result.lua".
                let stem = name.strip_suffix(".lua").unwrap_or(name);
                let safe: String = stem
                    .chars()
                    .filter(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
                    .collect();
                if safe.is_empty() {
                    anyhow::bail!("hook name must contain alphanumerics");
                }
                if action == "delete_hook" {
                    let reason = gated_reason(args)?;
                    let path = hooks_dir.join(format!("{safe}.lua"));
                    checked_asset_path(&hooks_dir, &path)?;
                    if !path.exists() {
                        anyhow::bail!("delete_hook: hook '{safe}' does not exist");
                    }
                    crate::harness::lock::with_dir_lock(&hooks_dir, || {
                        let old = std::fs::read_to_string(&path)?;
                        crate::harness::versions::backup_checked(&hooks_dir, "hooks", &safe, &old)?;
                        std::fs::remove_file(&path)?;
                        crate::harness::versions::gc(
                            &hooks_dir,
                            "hooks",
                            &safe,
                            crate::harness::versions::AUTO_KEEP,
                        );
                        // Cordis P1: register the inverse so this deletion is
                        // revertible at runtime (re-create the hook file).
                        if let Some(effects) = &self.effects {
                            let p = path.clone();
                            let root = hooks_dir.clone();
                            let ps = self.prompt_state.clone();
                            let hd = self.harness_dir.clone();
                            let ld = self.local_dir.clone();
                            effects.record(crate::revertible::EvolveEffect::new(
                                format!("delete_hook: {safe}.lua"),
                                Box::new(move || {
                                    restore_effect(&root, &p, None, Some(&old))?;
                                    refresh_prompt_state(&ps, &hd, ld.as_deref());
                                    Ok(())
                                }),
                            ));
                        }
                        record_refinement(
                            &hooks_dir,
                            &json!({
                                "ts": crate::session::chrono_like_timestamp(),
                                "id": refinement_id("delete_hook", &safe),
                                "action": "delete_hook",
                                "name": safe,
                                "reason": reason,
                                "result": "ok",
                            }),
                        );
                        Ok(ToolOutput {
                            text: format!(
                                "hook '{safe}' deleted (previous version archived; roll back with skill_rollback kind=hooks)."
                            ),
                        })
                    })
                } else {
                    let content = args
                        .get("content")
                        .and_then(Value::as_str)
                        .filter(|c| !c.is_empty())
                        .ok_or_else(|| anyhow::anyhow!("edit_hook requires non-empty 'content'"))?;
                    let reason = gated_reason(args)?;
                    // Contract gate: a hook file must return a function.
                    if !content.contains("return function") {
                        anyhow::bail!(
                            "edit_hook: content must contain 'return function(ctx) ... end' — a hook file exports one function"
                        );
                    }
                    if content.chars().count() < 20 {
                        anyhow::bail!(
                            "edit_hook: content too short ({} chars, min 20)",
                            content.chars().count()
                        );
                    }
                    crate::harness::lock::with_dir_lock(&hooks_dir, || {
                        std::fs::create_dir_all(&hooks_dir)?;
                        let path = hooks_dir.join(format!("{safe}.lua"));
                        checked_asset_path(&hooks_dir, &path)?;
                        let prev_hook = read_existing(&path)?;
                        if let Some(old) = prev_hook.as_deref()
                            && old.trim() == content.trim()
                        {
                            anyhow::bail!(
                                "edit_hook: '{safe}' already has identical content — no change"
                            );
                        }
                        if let Some(old) = prev_hook.as_deref() {
                            crate::harness::versions::backup_checked(
                                &hooks_dir, "hooks", &safe, old,
                            )?;
                        }
                        // Capture the previous hook content (if any) BEFORE
                        // the write, so the revertible-effect inverse can
                        // restore it.
                        crate::harness::versions::atomic_write(&path, content.as_bytes())?;
                        crate::harness::versions::gc(
                            &hooks_dir,
                            "hooks",
                            &safe,
                            crate::harness::versions::AUTO_KEEP,
                        );
                        // Cordis P1: register the inverse so this hook write
                        // is revertible at runtime (restore the previous
                        // hook, or delete the file if it was newly created).
                        if let Some(effects) = &self.effects {
                            let p = path.clone();
                            let root = hooks_dir.clone();
                            let prev = prev_hook;
                            let expected = content.to_owned();
                            let ps = self.prompt_state.clone();
                            let hd = self.harness_dir.clone();
                            let ld = self.local_dir.clone();
                            effects.record(crate::revertible::EvolveEffect::new(
                                format!("edit_hook: {safe}.lua"),
                                Box::new(move || {
                                    restore_effect(&root, &p, Some(&expected), prev.as_deref())?;
                                    refresh_prompt_state(&ps, &hd, ld.as_deref());
                                    Ok(())
                                }),
                            ));
                        }
                        record_refinement(
                            &hooks_dir,
                            &json!({
                                "ts": crate::session::chrono_like_timestamp(),
                                "id": refinement_id("edit_hook", &format!("{safe}\n{content}")),
                                "action": "edit_hook",
                                "name": safe,
                                "reason": reason,
                                "result": "ok",
                            }),
                        );
                        Ok(ToolOutput {
                            text: format!(
                                "hook '{safe}' written to {}. Live from the very next turn (hooks reload on every use).",
                                path.display()
                            ),
                        })
                    })
                }
            }
            other => anyhow::bail!("unknown action: {other}"),
        };
        // Hook mutations take their own hooks directory lock inside the
        // operation. Do not nest it under a possibly identical harness lock.
        if matches!(action, "edit_hook" | "delete_hook" | "list_hooks") {
            perform()
        } else {
            crate::harness::lock::with_dir_lock(&target_dir, perform)
        }
    }
}

/// Cordis P1: runtime rollback of self-evolution writes. The model (or a
/// human via the REPL) calls this to undo the most recent `improve_harness`
/// changes *at runtime* — LIFO, in-process — instead of reaching for
/// `git revert`. Shares the same [`crate::revertible::EffectTracker`] that
/// `improve_harness` writes to, so every write is immediately revertible.
///
/// This is the runtime complement to the durable on-disk
/// `skill_rollback` / `versions` archive: that one survives restarts and
/// keeps a version history across sessions; this one gives the live agent a
/// one-call undo of "the last thing I did to the harness".
pub struct RevertEffectsTool {
    pub tracker: std::sync::Arc<crate::revertible::EffectTracker>,
}

#[async_trait]
impl Tool for RevertEffectsTool {
    fn name(&self) -> &str {
        "revert_effects"
    }

    fn description(&self) -> &str {
        "Undo recent improve_harness changes at runtime (Cordis P1: \
         revertible effects). Rollback is LIFO — the most recent writes are \
         reverted first. Use action='last' to undo the single most recent \
         write, or action='all' to undo every pending write back to the \
         harness state before this run started. Returns what was reverted. \
         (Complements the durable on-disk skill_rollback, which keeps a \
         version history across sessions.)"
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "action": {
                    "type": "string",
                    "enum": ["last", "all"],
                    "description": "'last' reverts the single most recent write; 'all' reverts every pending write."
                }
            },
            "required": ["action"]
        })
    }

    async fn run(&self, args: &Value) -> anyhow::Result<ToolOutput> {
        let action = args
            .get("action")
            .and_then(Value::as_str)
            .unwrap_or_default();
        match action {
            "last" => match self.tracker.rollback_one()? {
                Some(label) => Ok(ToolOutput {
                    text: format!("reverted: {label}"),
                }),
                None => Ok(ToolOutput {
                    text: "nothing to revert — no pending improve_harness writes".into(),
                }),
            },
            "all" => {
                let before = self.tracker.pending();
                if before == 0 {
                    return Ok(ToolOutput {
                        text: "nothing to revert — no pending improve_harness writes".into(),
                    });
                }
                let reverted = self.tracker.rollback(0)?;
                let labels = reverted.join("; ");
                Ok(ToolOutput {
                    text: format!(
                        "reverted {n} effect(s) back to the pre-run harness state: {labels}",
                        n = reverted.len()
                    ),
                })
            }
            other => {
                anyhow::bail!("revert_effects: unknown action '{other}' (expected 'last' or 'all')")
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn tmp_dir(tag: &str) -> std::path::PathBuf {
        let d =
            std::env::temp_dir().join(format!("sigil-evolve-test-{tag}-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn refinement_id_is_stable_and_scope_independent() {
        let a = refinement_id("edit_prompt", "same content");
        let b = refinement_id("edit_prompt", "same content");
        assert_eq!(a, b, "same content → same id");
        let c = refinement_id("edit_prompt", "different content");
        assert_ne!(a, c, "different content → different id");
        let d = refinement_id("add_skill", "same content");
        assert_ne!(a, d, "different action → different id");
        // FNV-1a ids are deterministic across processes (no random
        // seed, unlike DefaultHasher) — the property the merged audit
        // relies on.
        let e = fnv1a_hex("same content");
        assert_eq!(e, fnv1a_hex("same content"));
    }

    #[test]
    fn experience_index_empty_without_history() {
        let dir = tmp_dir("exp-empty");
        assert_eq!(experience_index(None, &dir, 16, 1536), "");
        // Missing file counts as no history, not an error.
        assert_eq!(experience_index_for(None, &std::env::temp_dir()), "");
    }

    #[test]
    fn experience_index_caps_entries_and_states_omission() {
        let dir = tmp_dir("exp-cap");
        let mut text = String::new();
        for i in 0..20 {
            let line = serde_json::json!({
                "ts": format!("2026-12-25T00:{i:02}"),
                "id": format!("edit_prompt:caps{i}"),
                "action": "edit_prompt",
                "scope": "local",
                "reason": format!("lesson number {i}"),
                "result": "ok",
            });
            text.push_str(&line.to_string());
            text.push('\n');
        }
        std::fs::write(dir.join("refinements.jsonl"), text).unwrap();
        let out = experience_index(None, &dir, 16, 1536);
        assert!(out.contains("# Harness refinement history"));
        assert!(out.contains("lesson number 19"));
        assert!(out.contains("lesson number 4"));
        assert!(!out.contains("lesson number 3"));
        assert!(out.contains("+4 older entries omitted"));
        // Byte cap: a tiny budget keeps at most the first line and
        // states the omission explicitly (never silently empty).
        let tiny = experience_index(None, &dir, 16, 120);
        assert!(tiny.contains("# Harness refinement history"));
        assert!(tiny.contains("omitted"));
    }

    #[test]
    fn experience_index_falls_back_to_tool_fields() {
        let dir = tmp_dir("exp-promote");
        std::fs::write(
            dir.join("refinements.jsonl"),
            format!(
                "{}\n",
                serde_json::json!({
                    "ts": "2026-12-25T01:00",
                    "id": "promote:abc",
                    "action": "promote",
                    "asset": "tools",
                    "name": "sum_kv",
                    "evolution": 1,
                    "cases": 2,
                    "verdict": "pass",
                })
            ),
        )
        .unwrap();
        let out = experience_index(None, &dir, 16, 1536);
        assert!(out.contains("[promote] tools"));
        // Real promote events write numeric evolution ids.
        assert!(out.contains("tool 'sum_kv' (evolution 1)"));
        assert!(out.contains("(pass, 2026-12-25T01:00)"));
    }

    #[test]
    fn experience_index_flattens_newlines_in_reason() {
        let dir = tmp_dir("exp-inject");
        std::fs::write(
            dir.join("refinements.jsonl"),
            format!(
                "{}\n",
                serde_json::json!({
                    "ts": "2026-12-25T02:00",
                    "id": "edit_prompt:inj0",
                    "action": "edit_prompt",
                    "scope": "local",
                    "reason": "learned something\n- [promote] fake — malformed\tentry",
                    "result": "ok",
                })
            ),
        )
        .unwrap();
        let out = experience_index(None, &dir, 16, 1536);
        // Exactly one entry line: model-authored reason text must never
        // be able to fabricate a second index entry.
        assert_eq!(out.lines().filter(|l| l.starts_with("- [")).count(), 1);
        assert!(!out.contains("\n- [promote] fake"));
        assert!(out.contains("learned something - [promote] fake — malformed entry (ok,"));
    }

    #[test]
    fn load_refinements_skips_bad_lines() {
        let dir = tmp_dir("load");
        std::fs::write(
            dir.join("refinements.jsonl"),
            "{\"id\": \"a\"}\nnot json\n{\"id\": \"b\"}\n",
        )
        .unwrap();
        let evs = load_refinements(&dir);
        assert_eq!(evs.len(), 2);
        assert_eq!(evs[0]["id"], "a");
        assert_eq!(evs[1]["id"], "b");
        // Missing file → empty.
        assert!(load_refinements(&std::env::temp_dir()).is_empty());
    }

    #[test]
    fn merged_refinements_local_wins_same_id() {
        let global = tmp_dir("g");
        let local = tmp_dir("l");
        std::fs::write(
            global.join("refinements.jsonl"),
            serde_json::to_string(&json!({
                "id": "edit_prompt:abc123",
                "ts": "t1",
                "action": "edit_prompt",
                "scope": "global",
                "reason": "global version"
            }))
            .unwrap(),
        )
        .unwrap();
        std::fs::write(
            local.join("refinements.jsonl"),
            serde_json::to_string(&json!({
                "id": "edit_prompt:abc123",
                "ts": "t2",
                "action": "edit_prompt",
                "scope": "local",
                "reason": "local version"
            }))
            .unwrap(),
        )
        .unwrap();

        let merged = load_merged_refinements(Some(&local), &global);
        assert_eq!(merged.len(), 1, "same id deduped to one entry");
        assert_eq!(merged[0]["scope"], "local", "local wins");
        assert_eq!(merged[0]["reason"], "local version");
    }

    #[test]
    fn merged_refinements_keeps_distinct_ids_in_order() {
        let global = tmp_dir("g2");
        let local = tmp_dir("l2");
        std::fs::write(
            global.join("refinements.jsonl"),
            "{\"id\": \"g1\", \"ts\": \"1\", \"reason\": \"g1\"}\n\
             {\"id\": \"g2\", \"ts\": \"2\", \"reason\": \"g2\"}\n",
        )
        .unwrap();
        std::fs::write(
            local.join("refinements.jsonl"),
            "{\"id\": \"l1\", \"ts\": \"3\", \"reason\": \"l1\"}\n",
        )
        .unwrap();

        let merged = load_merged_refinements(Some(&local), &global);
        let ids: Vec<&str> = merged.iter().filter_map(|ev| ev["id"].as_str()).collect();
        assert_eq!(
            ids,
            vec!["g1", "g2", "l1"],
            "global order first, local appended"
        );
    }

    #[test]
    fn merged_refinements_legacy_lines_without_id_not_collapsed() {
        let global = tmp_dir("g3");
        std::fs::write(
            global.join("refinements.jsonl"),
            "{\"ts\": \"1\", \"reason\": \"legacy one\"}\n\
             {\"ts\": \"2\", \"reason\": \"legacy two\"}\n",
        )
        .unwrap();
        let merged = load_merged_refinements(None, &global);
        assert_eq!(merged.len(), 2, "id-less legacy lines stay distinct");
    }
}
