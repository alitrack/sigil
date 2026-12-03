//! Automatic evolution chain: candidate → evaluate → promote → rollback.
//!
//! Round-3's poison-tool event showed the gap in the self-evolution loop:
//! `create_lua_tool` wrote the file and hot-registered it in one step, so
//! nothing stood between "the model wrote it" and "every future request
//! advertises it". A single unsound tool schema poisoned the rest of the run.
//!
//! This module inserts the missing stage. A candidate is written to a
//! staging area, must pass a **mechanical** battery (schema gate → load in a
//! fresh sandbox → every declared `-- test:` case, each run twice for
//! determinism), and only then can it be promoted into the live tools dir
//! with a versioned rollback point, a human-readable `Evolution #NNNN`
//! report, and an audit line in `refinements.jsonl`.
//!
//! Everything here is fail-closed: no declared cases means no promotion
//! (an unverifiable tool is not an improvement), a missing expect string
//! means no promotion, and a non-deterministic tool means no promotion.

use std::path::{Path, PathBuf};

use serde_json::{Value, json};

#[cfg(test)]
mod tests;

#[cfg(test)]
mod surface_tests;

pub mod predream;
pub mod trajectory;

/// Upper bound on declared cases per candidate — keeps the battery cheap
/// enough that a model can afford it on every attempt.
pub const MAX_CASES: usize = 8;

/// One declared verification case, parsed from a `-- test:` header line.
#[derive(Debug, Clone, PartialEq)]
pub struct Case {
    pub args: Value,
    /// Substring the tool's output must contain.
    pub expect: String,
}

/// A tool the model wants to add, staged but not live.
#[derive(Debug, Clone)]
pub struct Candidate {
    pub id: u32,
    pub name: String,
    pub code: String,
    pub cases: Vec<Case>,
    pub path: PathBuf,
}

/// Outcome of one case.
#[derive(Debug, Clone)]
pub struct CaseResult {
    pub index: usize,
    pub ok: bool,
    pub detail: String,
}

/// Outcome of the whole battery.
#[derive(Debug, Clone, Default)]
pub struct EvalReport {
    pub schema_ok: bool,
    pub load_ok: bool,
    pub cases: Vec<CaseResult>,
    pub errors: Vec<String>,
}

impl EvalReport {
    /// A candidate is promotable only if every gate passed and at least one
    /// case actually ran (zero cases can never be "all cases passed").
    pub fn passed(&self) -> bool {
        self.schema_ok
            && self.load_ok
            && self.errors.is_empty()
            && !self.cases.is_empty()
            && self.cases.iter().all(|c| c.ok)
    }

    /// One-line verdict used in reports and tool output.
    pub fn summary(&self) -> String {
        let ok = self.cases.iter().filter(|c| c.ok).count();
        let verdict = if self.passed() { "PASS" } else { "FAIL" };
        let mut line = format!(
            "{verdict} — schema={} load={} cases={}/{}",
            if self.schema_ok { "ok" } else { "bad" },
            if self.load_ok { "ok" } else { "bad" },
            ok,
            self.cases.len()
        );
        for e in &self.errors {
            line.push_str(&format!("; {e}"));
        }
        line
    }
}

/// `<harness>/evolution` — candidates, reports, and promoted markers.
pub fn evolution_root(harness_dir: &Path) -> PathBuf {
    harness_dir.join("evolution")
}

pub fn candidates_dir(harness_dir: &Path) -> PathBuf {
    evolution_root(harness_dir).join("candidates")
}

pub fn reports_dir(harness_dir: &Path) -> PathBuf {
    evolution_root(harness_dir).join("reports")
}

/// Highest candidate id already on disk + 1 (1-based, never reuses an id
/// even after the candidate file is promoted — a marker JSON is left under
/// `promoted/`, and `next_id` scans both directories).
pub fn next_id(harness_dir: &Path) -> u32 {
    let mut max = 0u32;
    for dir in [
        candidates_dir(harness_dir),
        evolution_root(harness_dir).join("promoted"),
    ] {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for e in entries.flatten() {
            let owned = e.path();
            let Some(file) = owned.file_name().and_then(|f| f.to_str()) else {
                continue;
            };
            if let Some(id) = file
                .split(['-', '.'])
                .next()
                .and_then(|s| s.parse::<u32>().ok())
            {
                max = max.max(id);
            }
        }
    }
    max + 1
}

/// Parse every `-- test: {"args": {...}, "expect": "..."}` line from the
/// leading comment block. Stops at the first non-empty, non-comment line so
/// a `-- test:` inside the function body is never mistaken for a declaration
/// (same rule as the schema extractor).
pub fn parse_cases(code: &str) -> Result<Vec<Case>, String> {
    let mut cases = Vec::new();
    for line in code.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Some(comment) = trimmed.strip_prefix("--") else {
            break;
        };
        let Some(rest) = comment.trim_start().strip_prefix("test:") else {
            continue;
        };
        let value: Value = serde_json::from_str(rest.trim())
            .map_err(|e| format!("-- test: line is not valid JSON ({e}): {rest}"))?;
        let args = value
            .get("args")
            .cloned()
            .ok_or_else(|| format!("-- test: line is missing 'args': {rest}"))?;
        if !args.is_object() {
            return Err(format!("-- test: 'args' must be a JSON object: {rest}"));
        }
        let expect = value
            .get("expect")
            .and_then(Value::as_str)
            .map(str::to_string)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                format!("-- test: line is missing a non-empty 'expect' string: {rest}")
            })?;
        cases.push(Case { args, expect });
        if cases.len() > MAX_CASES {
            return Err(format!(
                "too many -- test: lines (max {MAX_CASES}); keep the battery cheap"
            ));
        }
    }
    // Distinctness is enforced, not just count: two identical cases plus a
    // constant body would otherwise pass the battery while proving nothing
    // (the error message below promises exactly this).
    for (i, a) in cases.iter().enumerate() {
        for b in cases.iter().skip(i + 1) {
            if a.args == b.args {
                return Err(
                    "-- test: cases must use distinct args — two identical cases let a constant stub pass the battery".to_string(),
                );
            }
        }
    }
    if cases.len() < 2 {
        return Err(format!(
            "only {} -- test: case declared; a promotion gate needs at least 2 (distinct inputs so a constant stub cannot pass). Add lines like\n  -- test: {{\"args\": {{\"x\": 1}}, \"expect\": \"1\"}}\n  -- test: {{\"args\": {{\"x\": 2}}, \"expect\": \"2\"}}",
            cases.len()
        ));
    }
    Ok(cases)
}

/// Stage a candidate: write it under `evolution/candidates/` and parse its
/// declared cases. Nothing live is touched here.
pub fn stage(harness_dir: &Path, name: &str, code: &str) -> anyhow::Result<Candidate> {
    use std::io::Write;
    let cases = parse_cases(code).map_err(anyhow::Error::msg)?;
    let dir = candidates_dir(harness_dir);
    std::fs::create_dir_all(&dir)?;
    // Allocate the id with `create_new` (O_EXCL) instead of trusting a
    // read-then-compute id: two instances staging at the same moment would
    // otherwise pick the same number and silently overwrite each other.
    for _ in 0..64 {
        let id = next_id(harness_dir);
        let path = dir.join(format!("{id:04}-{name}.lua"));
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
        {
            Ok(mut f) => {
                f.write_all(code.as_bytes())?;
                return Ok(Candidate {
                    id,
                    name: name.to_string(),
                    code: code.to_string(),
                    cases,
                    path,
                });
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e.into()),
        }
    }
    anyhow::bail!("could not allocate a candidate id after 64 attempts")
}

/// Run the mechanical battery. The candidate is loaded into a **fresh**
/// sandbox so the result never depends on session state, and every case runs
/// twice: the two outputs must be identical (a tool whose output drifts
/// between two calls is not promotable) and must contain the expect string.
pub fn evaluate(candidate: &Candidate) -> EvalReport {
    let mut report = EvalReport::default();

    // Gate 1 — schema (the poison-tool class).
    match crate::tools::schema_check::extract_schema_from_code(&candidate.code) {
        Err(e) => report
            .errors
            .push(format!("schema header unparseable: {e}")),
        Ok(schema) => match schema {
            Some(schema) => match crate::tools::schema_check::validate(&schema) {
                Ok(()) => report.schema_ok = true,
                Err(e) => report.errors.push(format!("schema rejected: {e}")),
            },
            None => report.schema_ok = true,
        },
    }

    // Gate 2 — load + execute, in an isolated runtime.
    let lua = match crate::lua::LuaRuntime::new() {
        Ok(lua) => lua,
        Err(e) => {
            report.errors.push(format!("could not create sandbox: {e}"));
            return report;
        }
    };
    let path = candidate.path.to_string_lossy().to_string();
    let mut loaded = false;
    for (i, case) in candidate.cases.iter().enumerate() {
        let first = lua.run_file(&path, &case.args.to_string());
        if !loaded {
            match &first {
                Ok(_) => loaded = true,
                Err(e) => {
                    report.errors.push(format!("tool did not load: {e}"));
                    break;
                }
            }
        }
        let second = lua.run_file(&path, &case.args.to_string());
        let result = match (first, second) {
            (Ok(a), Ok(b)) => {
                if a != b {
                    CaseResult {
                        index: i,
                        ok: false,
                        detail: format!(
                            "non-deterministic: run1={:?} run2={:?}",
                            truncate(&a, 120),
                            truncate(&b, 120)
                        ),
                    }
                } else if !a.contains(&case.expect) {
                    CaseResult {
                        index: i,
                        ok: false,
                        detail: format!(
                            "expected substring {:?} not in {:?}",
                            case.expect,
                            truncate(&a, 200)
                        ),
                    }
                } else {
                    CaseResult {
                        index: i,
                        ok: true,
                        detail: truncate(&a, 120),
                    }
                }
            }
            (Ok(_), Err(e)) | (Err(e), _) => CaseResult {
                index: i,
                ok: false,
                detail: format!("execution error: {e}"),
            },
        };
        report.cases.push(result);
    }
    report.load_ok = loaded;
    report
}

/// Newest staged candidate for a given tool name (highest id wins).
///
/// Used by `action=promote`: it re-runs the battery on the *staged file*, so
/// a pass recorded earlier can never authorise a promotion now.
pub fn newest_candidate(harness_dir: &Path, name: &str) -> anyhow::Result<Candidate> {
    let dir = candidates_dir(harness_dir);
    let mut best: Option<Candidate> = None;
    if let Ok(entries) = std::fs::read_dir(&dir) {
        for e in entries.flatten() {
            let path = e.path();
            let Some(file) = path.file_name().and_then(|f| f.to_str()) else {
                continue;
            };
            let Some((id_str, rest)) = file.split_once('-') else {
                continue;
            };
            let Some(stem) = rest.strip_suffix(".lua") else {
                continue;
            };
            if stem != name {
                continue;
            }
            let Ok(id) = id_str.parse::<u32>() else {
                continue;
            };
            if best.as_ref().map(|b| id <= b.id).unwrap_or(false) {
                continue;
            }
            let code = std::fs::read_to_string(&path).unwrap_or_default();
            best = Some(Candidate {
                id,
                name: name.to_string(),
                cases: parse_cases(&code).unwrap_or_default(),
                code,
                path,
            });
        }
    }
    best.ok_or_else(|| {
        anyhow::anyhow!("no staged candidate named '{name}' — run action=candidate first")
    })
}

/// Promote a candidate into the live tools dir. Re-runs the battery first:
/// a pass recorded earlier never authorises a promote now (the code on disk
/// could have been edited in between).
///
/// On success: live file written (previous content archived), tool
/// re-registered, `Evolution #NNNN` report written, audit line appended.
pub fn promote(
    harness_dir: &Path,
    tools_dir: &Path,
    candidate: &Candidate,
    register: &(dyn Fn(&str, PathBuf) + Send + Sync),
) -> anyhow::Result<String> {
    if crate::safety::is_frozen() {
        anyhow::bail!("frozen mode (SIGIL_FREEZE=1): promotion is disabled");
    }
    // Re-read from disk: the staged file is the source of truth.
    let code = std::fs::read_to_string(&candidate.path)
        .map_err(|e| anyhow::anyhow!("candidate file unreadable: {e}"))?;
    let mut check = Candidate {
        code: code.clone(),
        ..candidate.clone()
    };
    check.cases = parse_cases(&code).map_err(anyhow::Error::msg)?;
    let report = evaluate(&check);
    if !report.passed() {
        anyhow::bail!(
            "candidate {} ({}) failed the battery: {}. Nothing was promoted.",
            candidate.id,
            candidate.name,
            report.summary()
        );
    }

    std::fs::create_dir_all(tools_dir)?;
    let live = tools_dir.join(format!("{}.lua", candidate.name));
    if let Ok(old) = std::fs::read_to_string(&live) {
        crate::harness::versions::backup_and_prune(tools_dir, "tools", &candidate.name, &old);
    }
    std::fs::write(&live, &code)?;
    register(&candidate.name, live.clone());

    // Audit + report.
    let report_path = write_report(
        harness_dir,
        candidate.id,
        &candidate.name,
        "PROMOTED",
        &report,
    )?;
    crate::tools::evolve::record_refinement(
        harness_dir,
        &json!({
            "ts": crate::harness::versions::now_stamp(),
            "action": "promote",
            "asset": "tools",
            "name": candidate.name,
            "evolution": candidate.id,
            "id": crate::tools::evolve::refinement_id("promote", &code),
            "verdict": "pass",
            "cases": report.cases.len(),
        }),
    );
    let marker = evolution_root(harness_dir)
        .join("promoted")
        .join(format!("{:04}.json", candidate.id));
    if let Some(parent) = marker.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let _ = std::fs::write(
        &marker,
        json!({
            "id": candidate.id,
            "name": candidate.name,
            "report": report_path.to_string_lossy(),
            "cases": report.cases.len(),
        })
        .to_string(),
    );

    Ok(format!(
        "promoted tool '{}' as Evolution {:04} ({} cases passed). report: {}. undo: create_lua_tool action=rollback name={}",
        candidate.name,
        candidate.id,
        report.cases.len(),
        report_path.display(),
        candidate.name
    ))
}

/// Roll a live tool back to its newest archived version.
///
/// Returns the version stamp that was restored.
pub fn rollback(
    harness_dir: &Path,
    tools_dir: &Path,
    name: &str,
    register: &(dyn Fn(&str, PathBuf) + Send + Sync),
) -> anyhow::Result<String> {
    if crate::safety::is_frozen() {
        anyhow::bail!("frozen mode (SIGIL_FREEZE=1): rollback is disabled");
    }
    let versions = crate::harness::versions::versions_of(tools_dir, "tools", name);
    let Some((stamp, _)) = versions.first() else {
        anyhow::bail!("no archived version of tool '{name}' to roll back to");
    };
    // Archive the version being rolled back FROM, so a wrong rollback is
    // itself reversible (otherwise the newer content is simply lost).
    // Order matters: capture now, restore first, archive after — pruning
    // must never be able to delete the version we are about to restore.
    let live = tools_dir.join(format!("{name}.lua"));
    let current = std::fs::read_to_string(&live).ok();
    let content = crate::harness::versions::restore(tools_dir, "tools", name, stamp)?;
    if let Some(current) = current {
        crate::harness::versions::backup_and_prune(tools_dir, "tools", name, &current);
    }
    register(name, tools_dir.join(format!("{name}.lua")));
    crate::tools::evolve::record_refinement(
        harness_dir,
        &json!({
            "ts": crate::harness::versions::now_stamp(),
            "action": "rollback",
            "asset": "tools",
            "name": name,
            "restored_version": stamp,
            "id": crate::tools::evolve::refinement_id("rollback", &content),
        }),
    );
    Ok(format!(
        "rolled back tool '{name}' to version {stamp} ({} versions still archived)",
        versions.len()
    ))
}

/// Write `Evolution-<NNNN>.md` and return its path.
fn write_report(
    harness_dir: &Path,
    id: u32,
    name: &str,
    verdict: &str,
    report: &EvalReport,
) -> anyhow::Result<PathBuf> {
    let dir = reports_dir(harness_dir);
    std::fs::create_dir_all(&dir)?;
    let path = dir.join(format!("Evolution-{id:04}.md"));
    let mut body = String::new();
    body.push_str(&format!("# Evolution {id:04} — `{name}`\n\n"));
    body.push_str(&format!("- verdict: **{verdict}**\n"));
    body.push_str(&format!("- battery: {}\n", report.summary()));
    body.push_str(&format!(
        "- rollback: `create_lua_tool action=rollback name={name}`\n\n"
    ));
    body.push_str("| # | ok | detail |\n|---|---|---|\n");
    for c in &report.cases {
        body.push_str(&format!(
            "| {} | {} | {} |\n",
            c.index,
            if c.ok { "pass" } else { "FAIL" },
            c.detail.replace('|', "\\|").replace('\n', " ")
        ));
    }
    std::fs::write(&path, body)?;
    Ok(path)
}

fn truncate(s: &str, max: usize) -> String {
    let s = s.trim();
    if s.chars().count() <= max {
        return s.to_string();
    }
    let cut: String = s.chars().take(max).collect();
    format!("{cut}…")
}
