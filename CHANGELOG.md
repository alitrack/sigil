# Changelog — sigil (phase history)

Per-phase engineering log, moved out of the README on 2026-11-26 to keep the README focused on current behavior. Entries are frozen history: they are not rewritten when current behavior changes.

## v0.3.0 — 2026-11-26 (tag)
Release cut from 116 commits after v0.2.0: default loop guardrails (no-progress
stop, finite step budget, per-turn cost lines), resume restores the working
directory, safety hardening (single SIGIL_FREEZE chokepoint, write-scope
policy, credential-read denylist, cwd-anchored relative paths), daemon
approvals over the socket (fail closed), deep-cut compaction, configurable
bash timeout, MCP Windows env passthrough fix, and the subtraction round
(EDG bypass removed, ACP client removed, delegate message bus dropped,
plan DSL frozen behind a non-default feature). 376 tests.


### Phase 82 — 2026-12-25 (experience index: refinement history now feeds back into proposals)

Closes the loop the 2026-12-25 Harness² comparison flagged as sigil's
missing "harnessing-level" layer (wiki savvy-harness2-jev-combo-20261225.md
§6; paper ablation: w/o library −3.1 points on WorkBuddy-Bench): the
refinement audit log existed since P73 but never flowed back into the
context that generates new proposals.

- `src/tools/evolve.rs`: `experience_index` renders the merged
  (local+global) refinement history as a compact index section —
  `reason` lines for harness writes, tool-name/evolution fallbacks for
  promote/rollback/predream events; capped at 16 entries / 1536 bytes
  with an explicit "(+N older entries omitted)" marker (caps are never
  silent); empty section when there is no history.
- `PromptState.experience`: the index is pre-rendered at load / refresh
  time only — never per turn — so the Phase-65 prefix-cache discipline
  holds; it changes exactly when the harness itself changes.
- Injection point: `system_prompt_for` appends it after the skills
  sections; `harness_fingerprint` now also covers refinements.jsonl so
  cross-process edits (predream approve, another session) trigger the
  sync reload. The `run()` inline refresh closure now delegates to the
  shared `refresh_prompt_state` (the fourth refresh path — caught in
  review, it had drifted from the shared helper).
- Honest boundary: v1 is a chronological tail, not the retrieval-ranked
  EXPERIENCE.md selection of the paper; keyword-conditioned selection
  and lesson dedup/retirement are future work. Tests: renderer caps +
  fallbacks + prompt injection + cross-turn byte stability.
- Review round 2 (pi): rendered lines are flattened (control chars →
  space) so model-authored `reason` text cannot fabricate index entries;
  scalar fields accept numeric `evolution`/`cases` (what real promote
  events write); `max_entries=0` returns an empty section.

### Phase 81 — 2026-12-03 (pre-dream lane: nightly trajectory → synthesized candidates → human review)

Truffle¹-inspired offline evolution lane (research note #2026120302):
the versioned asset tree sigil already had (P22 versions + P73 chain);
the missing piece was **pre-dreaming** — distilling the day's real usage
into checkable improvement candidates instead of waiting for in-session
inspiration.

- Phase A, `src/evolution/trajectory.rs`: deterministic digest over the
  newest N session JSONLs — three audit-grade signal families, each with
  `session_id:line` evidence pointers: `tool_failures` (same tool failing
  ≥3 times consecutively — a within-session property: runs reset on
  success and at session boundaries), `repeated_calls` (identical
  (tool, args) ≥3 times — the exploration tax), `user_correction` (≥2
  approval rejections of the same tool).
- Phase B, `src/evolution/predream.rs` `run_once`: ONE completion call
  with a self-contained system prompt; the model returns fenced
  ```predream JSON blocks (name/code/rationale) with **no tools attached**
  — it cannot write anything itself. Proposals are pre-validated
  fail-closed (sanitized name, `-- schema:` header present + valid, ≥2
  distinct declared cases) before staging via the existing `stage()`;
  survivors land in `evolution/candidates/` with a human-readable
  `.diff.md` + provenance `.meta.json` under `evolution/predream/`. An
  empty digest produces a "no candidates" report — never an empty
  candidate. `--dry-run` scans and prints the digest without a model call
  or any write.
- Phase C human review gate: `sigil predream list|approve|reject`.
  Approve re-runs the full battery (schema gate → fresh sandbox → cases
  double-run) and promotes through the existing chain (versioned rollback
  point, Evolution #NNNN report, audit lines); reject archives under
  `evolution/predream/rejected/` and records the reason in
  `refinements.jsonl` (`predream_approve` / `predream_reject` actions).
  Pre-dream candidates carry an extra human gate the in-session
  `create_lua_tool` path does not have: offline batch synthesis is
  higher-risk than a single in-session proposal.
- Phase D scheduling: `sigil predream schedule --interval-hours N` writes
  a `kind: "predream"` job into the daemon's cron store (`cron::update`,
  dir-locked); the daemon tick runs the lane as deterministic code —
  never a model turn — and records the run. Known limitation: the daemon
  lane reads the default harness/tools layout (custom
  `--harness-dir`/`--tools-dir` are not threaded through `serve()`).
- Safety: `SIGIL_FREEZE=1` disables the entire lane (run / reject /
  approve all bail).
- Docs deviation from the spec: the synthesis prompt is a module constant,
  not a harness skill file — the lane must not depend on (or mutate) the
  global harness to run.
- Tests: 13 new (trajectory 6, predream 7); raw total **482 green**.

### Phase 80 — 2026-12-02 (auto context budget: probe `max_model_len`, share 0.75; industry threshold survey)

Root fix for the Phase 79 finding. When no explicit budget is set
( neither `--max-context-tokens` nor `[agent].max_context_tokens` ), the
agent now probes the endpoint's `/v1/models` and derives the budget as
`max_model_len × 0.75`; gateways that strip the field (gpt-load) and any
probe failure fall back to the historical 48k. Explicit values always
win; the effective budget is printed to stderr when probed.

Industry survey behind the 0.75 share (asked for by the user):
- Hermes: ratio-based by default — `threshold: 0.50` with a raise-only
  floor at 0.75 for sub-512K windows; per-model overrides 0.70-0.85;
  `_MIN_CTX_TRIGGER_RATIO = 0.85`; approach-warning at 0.90. Its config
  comment states the design rule outright: "no single count suits
  windows from 64K to 1M+, so the ratio decides" — absolute caps are
  opt-in (`threshold_tokens`), exactly the trap sigil's 48k default
  walked into.
- pi: `context_window ?? 128000` from the provider catalog +
  autoCompaction switch.
- Claude Code: auto-compact around ~92% of the window (public behavior,
  no source at hand).
=> 0.75 (Hermes' floor) leaves 25% headroom for tool schemas, the
completion, and sigil's estimation drift; conservative side of the
0.75-0.92 industry band.

Implementation: `src/context_probe.rs` (parse + derive + best-effort
async probe, 3s timeout, `.no_proxy()` per the loopback rule) wired in
main.rs ahead of the AgentConfig literal. Live smokes: 8018 (vLLM)
probes 262144 → 196,608 with a stderr line; gpt-load (no field) falls
back silently; `--max-context-tokens 100000` still wins over the probe.
469 tests green (+3 probe unit tests), fmt/clippy clean. Review notes
(non-blocking, recorded verbatim-in-substance): survey values should be
version-pinned (Hermes/pi move); the `.no_proxy()` rationale lives in
this changelog, not the code comment; and the probe sits ahead of
subcommand dispatch, so model-less subcommands (`sigil session list`
etc.) pay one best-effort GET (normally ~10ms, capped at 3s) — moving
it behind dispatch is the obvious future polish.

### Phase 79 — 2026-12-02 (--max-context-tokens CLI flag; the 48k default measured as a real cost)

Mechanism audit of the "compaction fires too early" hypothesis
(previously UNVERIFIED): the budget is NOT hardcoded —
`[agent].max_context_tokens` has always been configurable with a 48000
default — but the default is what's wrong for large-window endpoints:
against the 262k-context deployments this harness targets, 48000 spends
18% of the window, and the per-turn usage calibration
(`PromptBudget::observe`, scale = actual/estimated) amplifies the
misfire — once real tokens run ahead of the chars/4 cold estimate the
scaled transcript crosses the limit and old history gets folded, so the
model re-derives state it recently had.

Fix shipped: `--max-context-tokens <TOKENS>` (global, CLI wins over the
config file, same precedence as the other global flags). 466 tests
green.

Measured cost of the default (T4 fn-rename, same task, n=1, 27B):

| budget | steps | prompt | cache-hit | verdict |
|---|---|---|---|---|
| default 48k | 7 | 106,877 | 88,000 | PASS |
| --max-context-tokens 200000 | 5 | 54,616 | 52,000 | PASS |

The raised budget cut prompt tokens **49%** and 2 steps on the identical
task — the strongest single-lever result in this campaign. Boundaries:
n=1, one task shape, one endpoint; the optimal default probably scales
with the endpoint window, which the OpenAI-compatible API does not
expose, so the flag (not a new magic default) is the honest move for
now. **Cross-model re-check (same day, glm-5.3 via the Mac gpt-load
gateway, same T4 task)**: the two arms came out identical (7 steps /
104,778 vs 104,816 prompt tokens, 0.04% apart) — the 49% saving is
qwen3.8-27b-specific, not a universal lever. Reading: glm-5.3's token
profile keeps the chars/4 estimate closer to reality, so the 48k budget
never triggers premature folding on this task; qwen3.8's estimation
drift plus exploratory behavior is what made the budget binding. The
flag stays valuable as an escape hatch; the default 48k stays safe
across models. Known notes from review (non-blocking): passing 0 hits the
compact_with "token axis disabled" path (see help wording gap); a raised
budget also lifts the sub-agent's default since it inherits the agent
config — intended for long tasks, untested separately. docs note in
both changelogs only; README flag list unchanged (global flags are
documented via --help).

### Phase 78 — 2026-12-02 (formal coding A/B at 20 steps: the lean face wins, task-dependently)

Re-run of the Phase 77 experiment with the design flaws fixed
(--max-steps 20, 6-task pool incl. rename/locate/annotate shapes, fresh
sandbox per run, mechanical grading). 12/12 PASS. Per-cell n=1, 27B:

| task | full face | lean (−edit,−search) | delta |
|---|---|---|---|
| T1 probe-line edit | 3 st / 36,158 | 4 st / 47,082 | full −23% |
| T2 const rename ×4 | 7 st / 107,663 | 5 st / 53,012 | **lean −51%** |
| T3 trait-decl doc line | 6 st / 66,959 | 5 st / 53,691 | lean −20% |
| T4 fn rename ×2 | 9 st / 144,511 | 7 st / 104,528 | **lean −28%** |
| T5 locate struct + doc | 4 st / 43,917 | 4 st / 42,341 | ≈even |
| T6 two-file `//!` append | 4 st / 40,154 | 4 st / 38,387 | ≈even |

Totals: full 439k vs lean 339k prompt tokens — the lean face saved ~23%
overall. Read with the Phase 77 lesson (tool-face deltas were noise at
10 steps) this is the first run where a real gap shows, and it points
the *other* way from the pi-1.6.0-inspired hypothesis: for this model on
small edits, bash+sed/grep paths beat the dedicated edit tool (whose
read-then-edit protocol adds a turn) on batch renames, and even on
locate-then-annotate tasks where `search` was expected to pay off.
Full-face wins only the single-point insertion (T1). completion tokens
went the other way (full 3.9k vs lean 2.9k, +34% — the edit protocol's
smaller diffs), but prompt dominates. Honest boundaries: single model,
n=1 per cell, small-edit tasks only; the edit tool's hypothesized edge
on large-file precise surgery (avoiding whole-file rewrites) is
untested here. Net change to defaults: none — both faces stay available
via --disable-tools; the CHANGELOG Phase 75 A/B precedent (headline
overturns) now has a second instance. No code changed in this phase;
data recorded from /tmp/coding_ab2/results.txt.

### Phase 77 — 2026-12-02 (--disable-tools flag + first coding A/B: the bottleneck is steps, not tooling)

`--disable-tools <names>` unregisters tools at startup (A/B runs and
minimal faces). Smoke-verified: the model's tool list drops the named
tools, unknown names warn on stderr.

First coding A/B (sandbox clone of this repo, 3 tasks x 2 arms — full
face vs the same face minus edit+search (31 of 33 tools remained: git,
memory, delegate, evolution all still present), 27B, --max-steps 10, n=1
per cell):

| task | arm | steps | prompt | completion | verdict |
|---|---|---|---|---|---|
| T1 probe-line edit | full | 10 | 145,011 | 1,410 | PASS |
| T1 | −edit,−search | 10 | 154,930 | 2,062 | PASS |
| T2 constant rename (4 sites) | full | 10 | 140,291 | 1,246 | PASS |
| T2 | −edit,−search | 10 | 137,250 | 1,471 | PASS |
| T3 find trait decl, add doc line | full | 10 | 119,594 | 1,358 | FAIL |
| T3 | −edit,−search | 10 | 132,500 | 1,072 | FAIL |

Findings, stated honestly: every run hit the 10-step ceiling, so prompt
tokens measure the step budget more than tool-face efficiency — the
headline numbers (T1 −6.4% full, T2 +2%) are inside run-to-run noise.
Pass rate was identical (T1/T2 pass, T3 fails both arms; working
hypothesis: the task needs distinguishing a trait declaration from
impls, which 27B did not manage — the losing-arm state was overwritten
by the next clone, so the failure mode is unrecoverable). completion
tokens were lower with the full face on 2 of 3 tasks. The one
qualitative observation (n=1, and both arms had bash, so this is
behavior, not capability): the −edit,−search arm's T3 model used bash to
delete the sandbox's entire worktree (git status all-D afterwards).
Real measurement of edit/search savings needs a higher step budget
(16-20), a 5-8 task pool, and task-shaped constraints; this round's
deliverable is the flag and the honest baseline.

### Phase 76 — 2026-12-02 (search tool: ripgrep via `rg --json`, grep fallback)

`bash` could already run rg; the dedicated tool buys capped, structured
output (`path:line: text`, default 50 hits, per-file `--max-count`), smart
case, glob filtering, and no shell quoting for the model to get wrong.
Implementation spawns the system `rg --json` binary (30s timeout) and parses
only `match` events; when rg is missing the same call falls back to
`grep -rnI` so the model never hits a dead end. Read-only ring
(`safety::ring_of`); the search root passes `authorize_read` AND every hit
line is re-filtered through the credential-path denylist — a recursive
search descends past the root, so per-hit filtering is what keeps
`~/.ssh`-style matches out of the transcript (pi review round 1 caught the
root-only gap as a P1). Both rg and grep are capped (default 50 hits,
per-file `--max-count`), timed out at 30s, and killed on drop.
10 unit tests (rg-hit, no-match, smart-case, glob, denylist-per-hit,
grep-path-prefix filter, parser incl. fallback semantics, caps); suite at
466 green. Model smoke: located a fn definition + distinguished it from
call sites in 2 steps. Known carryover (both reviewers, non-blocking,
next increment): on native Windows the per-hit credential filter can be
bypassed (rg paths with backslashes don't hit the `/.ssh/`-style
fragments; grep splits the drive-letter colon into the path prefix) —
Linux/WSL, the primary platform, is unaffected.

### Phase 75 — 2026-12-02 (skills payload: configurable inline budget + A/B PoC)

The index+inline mechanism already existed (keyword-overlap top-N inlining,
full index always shown, bodies >2KB never inlined) but the budget was
hardcoded to 3 and its net benefit had never been measured. Changes:

- `--max-inline-skills <N>` CLI flag (default 3; 0 = index only).
- Skill index now lists each skill's file name, so on-demand `read_file`
  needs no path guessing; dropped the stale reference to a `list_skills`
  tool that does not exist as a standalone tool (it is only an
  `improve_harness` action).

A/B PoC (single knapsack-style task, 27B endpoint, n=1 — directional only).
Four arms, all solved correctly:

| arm | steps | prompt tokens | cache hit |
|---|---|---|---|
| no skills at all | 3 | 18,301 | 11,200 |
| index only (0) | **4** | 32,274 | 29,600 |
| inline-3 (default) | 3 | 33,966 | 21,600 |
| inline-99 | 3 | 33,860 | 32,000 |

Headline: index-only ≈ inline-3 (−5% prompt, +1 step) — on this task the
on-demand round-trip (index text + one extra read_file carrying the body
back into the transcript) eats the savings, so the *net* benefit of radical
indexing is negative here. The earlier "46% cheaper" impression came from
measuring the no-skills arm under an index-only label — a semantics bug
pi's review caught: `max_inline_skills == 0` used to skip the index too.
That is fixed: 0 now renders the full index and inlines nothing.
inline-3 ≈ inline-99: with accurate relevance ranking, inlining more adds
nothing here. Default stays 3. Honest boundary: single task, solvable
without skill bodies; the trade-off can flip on tasks the model cannot
start without a skill (where index-only's extra step still terminates —
the mechanism works, it just isn't free).

### Phase 74 — 2026-12-02 (edit tool: exact-match replacement)

The tool face had read_file and write_file but nothing between them: to
change one line the model had to ship the whole file through the transcript.
`edit` names the exact old text and its replacement — matches must be exact
(whitespace included) and unique; ambiguity is rejected *with a count* so the
model can add context or pass `replace_all=true`. Empty `old_string` and
no-op edits are rejected. Both read and write safety policies apply (the
read check keeps credential stores out of the transcript). 9 unit tests;
suite at 456 green. Coding-agent A/B (tokens/task vs write_file) is pending —
the tool is delivered, the win is not yet measured.

### Phase 73 — 2026-12-01 (automatic evolution chain: candidate → evaluate → promote → rollback)
Phase 72 closed the schema hole. This closes the *process* hole around it:
`create_lua_tool` still wrote a file and hot-registered it in one step, so
"the model wrote it" and "every future request advertises it" were the same
instant, and the only gate was the schema header. Now a tool goes through a
staged chain, and `rollback` is a first-class action instead of a side door.

- **New `evolution` module**: `stage` (write under
  `<harness>/evolution/candidates/<NNNN>-<name>.lua`, id allocated with
  `create_new` so concurrent instances cannot collide), `evaluate` (mechanical
  battery), `promote` (re-runs the battery on the *staged file*, then writes
  live, archives the previous version, hot-registers, writes an
  `Evolution #NNNN` report and an audit line), `rollback` (restores the newest
  archived version and archives the one it replaced, so a wrong rollback is
  itself reversible), `newest_candidate`.
- **The battery is mechanical, and fail-closed**: schema gate → load in a
  *fresh* `LuaRuntime` (so results never depend on session state) → every
  declared case run **twice** (outputs must be byte-identical; a tool whose
  output drifts is not promotable) and must contain the declared `expect`
  substring. At least **two** `-- test:` cases are required — one case would
  let a constant stub pass.
- **`create`/`update` now route through the chain** by default, so there is no
  unverified path to a live tool. `force_unverified: true` remains as the
  documented escape hatch for tools whose behaviour cannot be asserted
  (side-effect probes); it is the only way to bypass the battery, and it is
  explicit in the request.
- **`candidate` / `promote` / `rollback` actions** on the existing tool — no
  new tool in the schema, because every extra tool is a permanent prompt tax
  (measured on the same endpoint: 8 registered tools cost 6,837 prompt tokens
  vs 4,998 with 4; full comparison in the claw workspace wiki,
  `wiki/raw/articles/research/pi-vs-sigil-full-comparison-20261201.md`).
- **Audit**: `refinements.jsonl` gains `action: promote` / `action: rollback`
  events with the evolution id and case count; reports land in
  `<harness>/evolution/reports/Evolution-NNNN.md` with the rollback command in
  the header.
- Tests: 26 new; raw `cargo test --offline --bin sigil` = **447 passed / 0
  failed** (earlier entries in this file were counted through a wrapper that
  reads one higher than raw — its 422 ≙ 421 raw; the +26 delta is
  counter-consistent).
- Live E2E on the 8017 endpoint: the model wrote `add_two` with two declared
  cases → `Evolution 0001`, battery `schema=ok load=ok cases=2/2`, hot
  registered, call returned `42`, report + audit on disk.
- **Honest boundaries**: the battery guards the `create_lua_tool` road only —
 `write_file`/`bash`/Lua `host.write_file` can still land files in the tools
 dir (the known porous-sandbox boundary; AGENTS.md). The determinism check
 runs each case twice in the *same* sandbox, so a tool that caches its answer
 in `_G` can still appear deterministic; semantic quality of model-authored
 tests is what the held-out Round-4 battery is for, not this gate. `rollback`
 steps one version (ping-pong between the last two); arbitrary older
 versions remain reachable through `skill_rollback kind=tools`.

### Phase 72 — 2026-12-01 (schema gate: the poisoning class is closed)
The 2026-11-23 review's first recommendation ("schema gate before promotion")
landed on both write paths. `-- schema:` headers used to be repaired only at
load time (`sanitize_schema`), which missed exactly what killed Round-3 s3: a
model filling `pattern` with prose, plus the neighbouring silent killers (bad
`type` names, `required` naming a property that does not exist, empty `enum`).
Any of those makes every request that advertises the tool fail at the
endpoint, so one bad tool erased the rest of the run.

- **New `tools/schema_check`**: structural validation with path-prefixed
  errors — object root (or absent, which is legal), real JSON Schema type
  names, `properties` as objects, `required` ⊆ `properties`, non-empty
  `enum`, `pattern` compiles, `items` and `anyOf`/`oneOf`/`allOf` branches
  recursed, depth cap 12.
- **Two rules for `pattern`**, both from the incident: it must compile
  (catches broken regexes) and it may not contain literal whitespace (a real
  constraint never needs a literal space — `\s` exists — while prose always
  has one; compilation alone cannot catch prose because "the name of the
  tool" is a valid regex that simply never matches). The whitespace rule is
  a heuristic, stated as such in the code.
- **`create_lua_tool`** validates the header *before* anything is written:
  the model gets an actionable error and can fix it next turn, and a good
  previous version is never clobbered by a bad `update`.
- **`LuaTool::new`** validates after sanitize and refuses the file; the
  registry logs the reason and skips it, so a poisoned tool is never
  advertised.
- `create_lua_tool`'s description now states the rules (the model no longer
  has to learn them from a rejection).
- 33 new tests (422 total, all green); fmt + clippy -D warnings clean; live
  check: the 12 scripted tools on this machine still load, no skips.

### Phase 48 — 2026-08-10 (external research landing: smolagents + OpenHands)
Four mechanisms borrowed from the research round landed:
- **Parallel tool execution** (OpenHands' ParallelToolExecutor): when
  the model issues several tool calls in one response, they execute
  concurrently; results are re-inserted in the original call order.
  Unknown-tool errors now flow back to the model as tool output
  instead of aborting the turn (matching ToolRegistry's contract).
- **Reactive compaction** (OpenHands' condenser): a provider
  context-window / malformed-history error triggers one compaction
  retry (transcript halved) before giving up — complements the
  proactive budget check, which a single huge tool output can still
  outrun.
- **Planning checkpoints** (smolagents' planning_interval): every N
  agent-loop steps the model restates its plan; stale checkpoints are
  stripped so the history never re-answers them. `AgentConfig.planning_interval`
  (0 = off).
- **Sub-agent report template** (smolagents' managed agents): spawned
  sub-agents are asked to end with `<final_answer>` / `<key_steps>`
  tags; `delegate result` labels the parsed structure.
- 125 tests; ratchet 12/12; E2E: parallel turn writes two files,
  delegate report carries the sub-agent's answer + steps.
- **Daemon stress round** (c3): 16 concurrent senders, reconnect
  keeps the session context, RSS flat over turns — and it caught a
  real deadlock: the daemon's per-connection delta writer used a
  blocking std mpsc `recv()` inside a tokio task, occupying one
  worker per connection and freezing the whole daemon once
  connections outnumbered workers (N=8 on an 8-core box, while N≤6
  passed). Fixed by switching to `tokio::sync::mpsc::unbounded`
  (async `recv().await`); N=16 now passes 16/16.

### Phase 71 — 2026-08-11 (cron jobs — prime-agent cron-jobs.ts, minimal)
- Daemon frames manage persisted scheduled turns:
  `{"type":"cron","action":"add","kind":"interval|once",
  "interval_secs":N|"at":unix,"prompt":...,"session":?}` and
  `list|pause|resume|remove` by id. Jobs live in
  `<sessions_dir>/cron.json` (atomic write-then-rename).
- A 30s scheduler loop in the daemon fires due jobs into their target
  session exactly like a user turn (appended, run, answered,
  recorded), then reschedules: interval jobs refire every
  `interval_secs` after the last run, once jobs become `completed`.
  Firing is serialized through `loop_lock` like any other turn.
- New `src/cron.rs` (job struct, load/save/due/after_run, unix-time
  based, no chrono). Tests 174 → 179 (interval refire, once
  completion, paused/completed never fire, due window, persistence
  round-trip).
- E2E: an interval-5s job was added (c00001), the scheduler fired it,
  and the session file shows the injected prompt/answer turns with
  run_count/next_run_at/last_run_at tracked.

### Phase 70 — 2026-08-11 (side questions — prime-agent side-question.ts)
- A daemon frame `{"type":"side_question","text":...,"id":...}` lets
  the user ask the agent a question against the current conversation
  WITHOUT touching the session: the answer is computed from a clone
  of the session messages, with NO tools (`ToolRegistry::default()`)
  and a single-turn budget (`max_steps: 1`), streamed as
  `side_delta` and returned as `side_answer` (echoing `id`).
  Memory and the on-disk session file are never written.
- Serial like a regular turn (waits for any in-flight turn — the
  sigil daemon model is single-runtime; prime-agent streams side
  questions in parallel).
- E2E: after one main turn (a Chinese-language question, e.g. asking
  for the capital of China), a side question (asking what the previous
  turn had said) was answered correctly while the
  session file kept exactly the two main turns.

### Phase 69 — 2026-08-11 (nesting depth cap — prime-agent RLM_MAX_DEPTH)
- prime-agent's `RLM_MAX_DEPTH` defaults to 1: a top-level agent may
  delegate, but a delegated sub-agent cannot delegate again. sigil
  previously had no nesting limit — a sub-agent's tool registry
  shared the parent's `DelegateTool` instance, so delegation could
  nest arbitrarily deep.
- Now each `DelegateTool` carries a `depth` (0 = top level). A
  sub-agent's registry gets a `depth + 1` copy (`with_depth`) in
  place of the shared instance; spawn/delegate refuse once
  `depth >= MAX_SUBAGENT_DEPTH` (`check_depth`, "nesting depth limit
  (1) reached"). Read-only actions (status/result/list/delete) stay
  available at any depth.
- Tests 173 → 174 (depth-0 spawn passes; depth-1 spawn/delegate/
  resume all refused). E2E: a sub-agent tried to delegate twice, got
  rejected both times, and verified via `delegate list` that no
  grandchild was created.

### Phase 68 — 2026-08-11 (per-agent condenser — OpenHands definition.condenser)
- `spawn` and every `delegate` batch task now accept optional
  `max_context_messages` / `max_context_tokens`: the sub-agent's
  context budget (the sigil analogue of OpenHands' per-definition
  `condenser`) overrides the parent's global settings for that
  sub-agent only; `resume` carries the overrides too.
- Plumbing: `spawn_subagent` gained the two optional knobs (now 9
  args — `#[allow(clippy::too_many_arguments)]` on the private
  function), schema documents them at the top level and inside each
  task object.
- Tests 172 → 173 (spawn + batch with condenser overrides pass).
  E2E: the model spawned a sub-agent with
  `max_context_messages: 4` / `max_context_tokens: 3000`, polled it,
  collected the result — answered correctly under the tight budget.
- This closes the last OpenHands-derived candidate: delegate batch
  concurrency (P65), per-delegate metrics (P66), max_children (P67),
  per-agent condenser (P68) are all landed.

### Phase 67 — 2026-08-11 (max_children cap — OpenHands=5)
- At most 5 sub-agents may run at once (`MAX_ACTIVE_SUBAGENTS`, mirrors
  OpenHands' `max_children`). Both `delegate spawn` and the blocking
  `delegate` batch check the cap up front: running sub-agents eat into
  the budget, finished (completed/failed) ones free it, and a batch
  that would exceed the cap is rejected with a "split into smaller
  batches" hint before anything spawns.
- Combined check for batches: `tasks.len() + already-running <= 5`, so
  a 3-task batch is fine with nothing running but rejected when 3
  sub-agents are already active.
- Tests 170 → 172 (spawn cap incl. completed-frees-slot; batch cap
  incl. running-eats-budget). E2E: the model tried a 6-task batch, got
  `delegate batch has 6 tasks but at most 5 sub-agents may run at
  once; split into smaller batches`, and re-planned into a 3-task
  batch that completed with correct answers.

### Phase 66 — 2026-08-11 (delegate metrics + loopback proxy fix)
- New `delegate` `action=metrics` (OpenHands' `usage_to_metrics`
  view): one line per sub-agent with its own prompt/completion usage
  plus a grand total, so the parent sees the whole delegation bill at
  a glance. Usage is recorded once on completion (replace, never
  merged) — resumed handles never double-count. Running sub-agents
  with no usage yet are skipped, not miscounted.
- Fixed a real bug the new tests surfaced: the reqwest clients (LLM
  provider and `sigil doctor` probe) now set `no_proxy()`. With an
  `http_proxy` env var set, loopback requests to local endpoints were
  being routed through the proxy, which answered 502 — breaking local
  LLM endpoints and the endpoint-fallback tests (3 tests flaked
  exactly this way when the proxy env appeared).
- Tests 169 → 170 (metrics aggregation, incl. running-sub-agent
  exclusion). E2E: the model called `action=metrics` and reported the
  true totals (21,128 prompt = 10560+10568 from the previous E2E's
  delegates).

### Phase 65 — 2026-08-11 (delegate blocking batch — OpenHands delegate)
- New `delegate` action (OpenHands' blocking `delegate` semantics): pass
  a `tasks` array `[{task, name?, subagent_type?, model?}, ...]` and the
  tool spawns every sub-agent concurrently (each runs in its own tokio
  task, so the batch is truly parallel) and blocks until all of them
  finish, returning aggregated results in one call:
  `- d00001 [completed] math-agent (2 steps) (… tokens) — <final_answer>`.
- Optional `timeout` (seconds, default 600): on expiry still-running
  sub-agents are reported as `[running]` instead of erroring — their
  background tasks keep going and can be collected later with
  `action=result`, so the parent's turn is never stuck on a hung
  sub-agent (improvement over OpenHands' unbounded join).
- Each task may override `name` (≤64 chars, trimmed, mirrors spawn),
  `subagent_type`, and `model` per sub-task (rlm.find_models-style).
- Tests 167 → 169 (aggregate-when-all-done + partial-after-timeout).
  E2E: the model delegated two tasks in one `delegate` call and
  reported both answers (1+1=2 / Beijing); both delegates landed
  `Completed` with their own name, steps and token usage on disk.

### Phase 64 — 2026-08-11 (daemon multi-session — herdr pane model)
- The daemon now hosts parallel sessions ("panes" in herdr terms):
  `DaemonState` grew from one message list to a `HashMap<id,
  SessionState>`; each session has its own history and persists
  independently under `sessions_dir`.
- `sigil send --session <id>` / `sigil attach --session <id>` target a
  session; an unknown id starts a fresh session (persisted as
  `<id>.jsonl` via the new `session::start_with_id`) and later sends
  keep appending to it — no `--resume` juggling for side conversations.
- New socket frames: `{"type":"session","action":"list"}` replies with
  `{"type":"sessions","sessions":[{id,turns,preview},...]}`;
  `{"type":"session","action":"new"}` starts a pane and replies
  `{"type":"session_created","id":...}`.
- Turns stay serialized across sessions (one `loop_lock`, herdr's
  single-runtime model) — no concurrent agent loops.
- Tests 165 → 167 (session frame targeting + resolve_session fallback/
  fresh-start). E2E: pane-math (1+1=2, remembers its own context) and
  pane-geo (Paris) stay isolated; `list` shows all three sessions.

### Phase 63 — 2026-08-11 (delegate spawn name validation)
- `delegate spawn` gained an optional `name` argument (rlm
  `session_name` semantics, mirroring prime-agent's
  `normalizeRequestedRlmSubagentSessionName`): must be a string,
  trimmed, non-empty, at most 64 characters. The trimmed value is
  recorded on the handle and preserved across `resume` (the
  continuation keeps the original name instead of regenerating it
  from the new task).
- Default name stays the first 40 chars of the task.
- Tests 164 → 165: reject empty/65-char names, trim + record, name
  survives resume. E2E: model passes `name` from the description and
  it lands in meta.json.

### Phase 62 — 2026-08-11 (compaction driven by real token usage)
- `compact_messages_with_budget` gained a `recent_prompt_tokens`
  parameter: the most recent LLM call's real `prompt_tokens` usage
  (prime-agent uses actual `usage.totalTokens`, falling back to
  chars/4). It (a) drives the over-budget trigger and (b) calibrates
  the per-message estimate by the real/estimated ratio while walking
  the retained tail — the heuristic underestimates CJK-heavy
  transcripts by ~4x, so an uncalibrated walk kept far too little.
- The budget check runs every loop iteration: the first step uses the
  heuristic, every step after uses measured usage.
- Tests 162 → 164: trigger-by-real-usage (estimate under budget, real
  usage over), calibration trims more. E2E: multi-tool run completes
  normally with usage flowing through the loop.

### Phase 61 — 2026-08-11 (token usage accounting)
- Parse the provider's `usage` block from the streaming SSE (final
  chunk) **and** the tool-call replay completions; accumulate across
  the whole run into `RunResult.tokens` (`TokenUsage { prompt,
  completion }`).
- Persist usage on the delegate handle (meta.json) and show it in
  `delegate status` / `delegate list` (`N prompt + M completion
  tokens`). E2E: a sub-agent run reported 10598 prompt + 328
  completion tokens end-to-end.
- The "metrics" gap in the rlm comparison was a parsing gap, not an
  upstream one — the OpenAI-compatible endpoint already returned
  `usage`; sigil just dropped it.

### Phase 60 — 2026-08-11 (parent→child messaging)
- `delegate send` (id, text) queues a message to a sub-agent's inbox
  (`DelegateState.inbox`, bounded to 50, persisted to meta.json) —
  the other half of rlm `agent_message.send`.
- Every sub-agent gets a `check_parent_messages` tool (consumes the
  queue exactly once, oldest-first) plus an injected COMMUNICATION
  RULES block in its task asking it to check at the start of every
  step.
- `resume` transfers the queued messages to the new handle
  (`transfer_inbox`): a continuation keeps seeing the parent's
  messages and the old record never consumes them twice.
- 2 new tests: queue/persist/consume-once + send action; resume
  inbox transfer (both meta.jsons updated).

### Phase 59 — 2026-08-11 (child→parent messaging)
- Every sub-agent gets a `child_message` tool (the rlm
  `agent_message.send` semantics — the last semantic gap): the text
  lands in `DelegateState.messages`, bounded to the most recent 50
  and persisted to meta.json; the parent reads them via
  `delegate status` ("messages from sub-agent").
- Registered *after* the sub-agent type's allowlist filter, so the
  tool survives every type.
- 1 new test: queue is bounded (60 pushes → 50 kept, oldest
  dropped), persisted, unknown ids ignored, status surfaces them.

### Phase 58 — 2026-08-11 (per-sub-task model pick)
- `delegate spawn` (and `resume`) accept an optional `model` override —
  the rlm.find_models idea, applied per sub-task. Since
  `ChatRequest.model` is a per-request field, the sub-agent's config
  is overridden before it runs (no provider plumbing needed).
- The handle records which model actually ran: `DelegateState.model`
  (`#[serde(default)]`, legacy meta.json keeps loading) and
  `delegate list` shows it as `(model: …)`.
- Tests extended: model override persists to meta.json, legacy files
  default to None, list shows the model when present.

### Phase 57 — 2026-08-11 (delegate delete: rlm registry completion)
- `delegate delete` (id): removes a finished sub-agent's record and
  frees its handle — the last gap in the prime-agent `rlm` registry
  semantics (spawn/status/result/resume/list were already aligned).
- `DelegateRegistry::remove` deletes the in-memory entry **and** its
  `<dir>/<id>/` directory on disk, keeping memory and disk in sync;
  unknown ids produce a clear error, and running sub-agents are
  refused (their background task would still be updating the entry).
- 1 new test: delete removes the record and the disk dir, unknown id
  errors, running delegate survives delete.

### Phase 56 — 2026-08-11 (sub-agent step visibility)
- The delegate registry records how many agent steps each sub-agent
  took: `DelegateState.steps: Option<usize>` with `#[serde(default)]`
  so legacy `meta.json` files (written before this field) keep
  loading.
- Sub-agents now run through `run_messages` (instead of `run_turn`)
  so the RunResult metadata — the step count — is captured and
  written to the registry on completion; `delegate list` shows it as
  `(N steps)` for finished sub-agents. A first slice of the metrics
  backlog.
- 2 new tests: steps survive persistence + legacy files default to
  None; list shows step counts only when present.

### Phase 55 — 2026-08-11 (refinement audit ids + merged history)
- Every `refinements.jsonl` event now carries a stable id:
  `action:FNV-1a(content fingerprint)` (FNV-1a is used instead of
  std's `DefaultHasher`, which seeds randomly per process — ids must
  match across restarts and across the local/global files). Scope is
  deliberately not part of the id, so the same improvement keeps one
  id when it moves local → global.
- New `sigil refinements` command prints the audit log (timestamp,
  scope, action, id, reason); `--merged` merges the session-local
  history in via `load_merged_refinements` (the prime-agent
  `mergeRefinementHistory` pattern): dedup by id, local entries win,
  order follows first appearance, and legacy id-less lines get a
  content-derived fallback id so they are never collapsed together.
- 5 new tests: id stability/scope-independence, bad-line skipping,
  local-wins dedup, ordering, legacy-line preservation.

### Phase 54 — 2026-08-11 (sub-agent typing: AgentDefinition pattern)
- New `src/tools/subagent.rs`: a sub-agent type is a Markdown file
  with an optional TOML frontmatter (`description`, optional `tools`
  allowlist; TOML instead of OpenHands' YAML — no new dependency);
  the body becomes the system-prompt suffix.
- Types are discovered from `<harness-dir>/agents/` (project, higher
  priority) then `~/.sigil/agents/` (user fallback); within a
  directory first-wins by name, README.md is skipped.
- `delegate spawn` takes `subagent_type`: the body is appended to a
  **deep copy** of the parent's prompt state (the shared Arc is never
  mutated), and tools outside the type's allowlist are dropped from
  the sub-agent's registry. Unknown types error with the available
  list; `resume` accepts it too.
- The delegate tool description dynamically lists the available
  types (the OpenHands get_factory_info pattern): name, description
  and per-type tool allowlist.
- 8 new tests: frontmatter parsing (+ missing/malformed/empty-list
  cases), project-over-user shadowing, README skip, unknown-type
  error, and the apply logic (prompt suffix, parent untouched, tool
  filtering).

### Phase 53 — 2026-08-11 (sub-agent resume + delegate registry persistence)
- Delegate state is persisted as `~/.sigil/delegates/<id>/meta.json`
  (or `--delegates-dir`; atomic tmp+rename) on every insert/update and
  recovered on startup — sub-agents survive process restarts, and the
  next handle id is re-indexed above recovered ones.
- New `delegate` action `resume` (id + task): continues a
  finished/failed sub-agent with a new instruction; the original task
  and the earlier run's final report/error are fed back as context
  (the OpenHands partial-result pattern). Running sub-agents are
  refused; unknown ids error clearly. `list` shows the lineage
  ("resumed from <id>").
- 3 new tests: meta.json persistence; registry recovery from disk +
  handle re-indexing; resume rejects running/unknown ids.

### Phase 52 — 2026-08-11 (local/global dual-track, step 2: scope strategy)
- With a local layer configured (--local-harness-dir), improve_harness
  **defaults to scope=local**: experiments land in the session layer
  automatically; scope=global stays available but becomes the explicit
  cross-session decision. No local layer → default stays global
  (backward compatible; ratchet's live_prompt_edit untouched).
- Tool description/params now state the strategy: global is the
  reviewed, cross-session surface — reserve it for durable,
  generally-useful improvements.
- 2 new tests: default-scope-is-local with a local layer; explicit
  global write bypasses the local default (local stays untouched).

### Phase 51 — 2026-08-11 (improve_harness local/global dual-track, step 1)
- `--local-harness-dir` loads a **merged view** of global + session-local
  harness layers: a local `system_prompt.md` overrides the global one;
  local skills **shadow** same-named global skills (others merge).
  `Harness::load_with_local` does the merge.
- `improve_harness` gains a `scope` parameter (`global` default | `local`):
  local writes land in the session-local dir (own dir lock + own
  refinements.jsonl audit, events carry a scope field) — the global
  harness stays untouched, so the model can run session experiments
  (borrowed from prime-agent's Continual Harness local/global dual-track).
- PromptState refreshes to the merged view after writes (load_with_local
  reload) — live on the very next turn.
- 6 new tests: merge semantics (prompt override / skill shadow / no-local
  fallback) + scope=local write & isolation + missing-local-dir rejection
  + merged-view refresh.

### Phase 50 — 2026-08-11 (Lua sandbox hardening: authorized_imports)
- The `io`/`os` standard libraries are **no longer exposed to scripted
  tools**. The stdlib previously included `S::IO | S::OS` (the doc
  comment claimed "NOT exposed" but they were live), letting scripts
  bypass the host boundary with raw `io.open` / `os.execute`. File,
  env, and date access now all go through `host` helpers.
- **`require` allowlist** (smolagents' `authorized_imports` pattern):
  only built-in modules load (`ffi`/`string`/`table`/`math`/`bit`/
  `jit`/`coroutine`); anything else (e.g. `require('io')`) errors with
  a clear message — and the filesystem loaders can no longer read
  arbitrary `.lua` files off disk (a file-read side channel before).
- **New `host.date(fmt)`** replaces `os.date`: Howard Hinnant's civil
  date algorithm (no chrono dependency), `%Y %m %d %H %M %S`
  placeholders. `test-tools/whoami.lua` migrated.
- `create_lua_tool`'s description now tells the model the sandbox
  boundary.
- Tests +4: `io_and_os_not_exposed`,
  `require_allowlist_blocks_dangerous_modules`,
  `require_allowlist_still_loads_ffi`, `host_date_formats_civil_date`.

### Phase 49 — 2026-08-11 (structured run results + UTF-8 log fix)
- `run_messages` now returns `RunResult { output, steps, state }`
  (borrowed from smolagents' `RunResult`) instead of a bare String —
  callers can tell a normal answer from a budget-exhausted run
  without parsing error text.
- **Step budget no longer aborts the turn** (smolagents'
  `provide_final_answer`): when `max_steps` is hit, the loop runs one
  final *tool-less* LLM call asking for a wrap-up summary and returns
  it tagged `RunState::StepLimitReached`. Previously this was
  `bail!` — REPL showed an error and the daemon's `done` frame was
  never sent.
- The daemon's `done` frame now carries a `state` field (`"ok"` /
  `"step_limit"`); the REPL prints a yellow notice when the answer is
  a step-limit summary.
- Fixed a daemon crash on multi-byte log truncation: the "user turn"
  / "turn done" preview sliced bytes with `&s[..len.min(40)]`,
  panicking when 40 landed inside a UTF-8 char (Chinese text). Now
  truncated char-safe via `truncate_log`.
- 126 tests; clippy 0; fmt clean; ratchet 12/12; E2E: daemon send in
  Chinese no longer crashes and the answer round-trips.

### Phase 47 — 2026-08-10 (CLI consistency)
- **Pipe mode honors `--resume`**: `sigil prompt --resume latest "…"`
  loads the most recent session's transcript as context and appends
  the new prompt (previously `--resume` was silently ignored in pipe
  mode). `latest` resolves like the REPL/daemon; the resumed session
  id and turn count are printed to stderr.
- **`session list` shows last-activity timestamps** (YYYY-DDD-HHMMSS,
  newest first), alongside turn count and first-message preview —
  picking a session to resume is now easy.
- `turns_to_messages` moved to session.rs (shared by REPL, daemon and
  pipe); the now-dead `run_turn_with_approver` wrapper removed.
- 120 tests; ratchet 12/12; E2E: daemon writes a session → pipe
  `--resume latest` answers from that context (42), no-resume run
  doesn't.

### Phase 46 — 2026-08-10 (daemon UX polish)
- **`attach` is now a persistent session**: multi-turn chat with the
  daemon — after each turn the prompt comes back. `/quit` (or Ctrl-D)
  exits, `/help` lists commands; local commands never reach the daemon.
- **`send --timeout <secs>`**: bounds the wait for the daemon's reply
  (default 300, 0 = forever); on timeout the error notes the turn
  keeps running in the daemon.
- **Daemon startup banner** shows pid, socket path and ready-to-use
  `attach`/`send` commands; connecting to a dead socket now prints
  "is the daemon running? start it with `sigil daemon …`".
- 120 tests; ratchet 12/12; E2E: attach multi-turn (42 → 43),
  /quit exit, friendly down-daemon error — green.

### Phase 45 — 2026-08-10
- **Ratchet in CI**: `ratchet.py --check-only` is a deterministic,
  no-LLM validation (task schema + source-anchor drift detection) —
  wired into the CI pipeline. Catches the P44-style failure where a
  changed source line silently broke a file-anchored assertion.
- **Goal turn-budgets**: `manage_goals add` accepts an optional
  `turn_budget` (one LLM call = one turn). Active goals show
  `(turns N/M)` in the injected block and `manage_goals list`; the
  goal auto-pauses once the budget is spent and stops being injected.
  Pre-budget goals.jsonl files load unchanged (serde defaults).
- 120 tests; ratchet 12/12; E2E: goal-budget flow (add → 2 turns →
  auto-pause persisted → no further injection) green.

### Phase 44r — 2026-08-10 (review fixes)
Systematic review of Phases 41–44 (compression, refinement gate,
goals, async delegation, daemon). Three real bugs found and fixed,
plus one doc correction:
- **Goals duplicated every agent-loop iteration**: the injection ran
  unconditionally inside the tool loop, so a multi-tool turn stacked
  an extra `## Active goals` system message per iteration. Now
  keyed by `GOALS_MARKER` — re-injection *replaces* the previous
  block in place (`inject_goals_block`, regression-tested).
- **Delegate registry silently dropped updates**: `insert`/`update`/
  `snapshot` used `try_lock()` and discarded the result on lock
  contention — a sub-agent finishing while the main agent polled
  could lose its result forever. Now `lock().await` (async methods,
  regression-tested with 8 concurrent sub-agent updates).
- **Daemon `--resume latest` not resolved**: the daemon loaded a
  session literally named "latest" (error). Now resolves to the most
  recently active session, matching the REPL (E2E: daemon#1 → 42,
  restart with `--resume latest` → 43).
- `record_refinement` doc corrected (append-only via O_APPEND, not
  the dir lock).
- 117 tests; ratchet 12/12; E2E: goals flow, delegate flow, daemon
  resume — all green.

### Phase 44 — 2026-08-10
- **Background daemon** (herdr-inspired: "the runtime your coding
  agents live on"): `sigil daemon` serves the agent loop on a Unix
  socket (`~/.sigil/daemon.sock` by default); `sigil attach` is the
  interactive client, `sigil send "message"` the one-shot client —
  CLI and socket speak the same JSON-line surface. The daemon owns
  the loop: a client can disconnect mid-run and the task keeps
  going; multi-turn context is carried across connections; every
  turn is appended to the session file (resumable with
  `--resume <id>` when the daemon restarts). Turns are serialized
  with a loop lock (FIFO across concurrent clients); deltas stream
  to the requesting client via a channel.
  - Also fixed: the REPL never sent the system prompt (multi-turn
    history only); the daemon always sends
    `system_prompt_for(user)` + history + the new turn.
  - Tests: 115 total — role mapping, one-shot protocol parsing
    (delta + done), daemon lifecycle E2E.
  - E2E: daemon up → `sigil send` replies "42" → second `send`
    replies "43" (context carried across connections) → daemon
    killed → session file has 4 turns (user/assistant × 2).

### Phase 43 — 2026-08-10
- **Async sub-agent delegation** (mirrors prime-agent's `rlm(...)`
  handle semantics): `delegate` gained a registry — `action=spawn`
  starts the sub-agent and returns a handle (`d00000`) immediately;
  it keeps running in the background (tokio task) while the main
  agent works. `action=status` polls running/completed/failed,
  `action=result` collects the final summary, `action=list`
  enumerates all sub-agents. The result still never pollutes the
  main conversation — only the summary text does.
  - Tests: 113 total — delegate schema (4 actions), registry
    lifecycle tracking.
  - E2E: model spawns a sub-agent → handle returned immediately; the
    next turn polls status and collects the result (echo via bash).

### Phase 42 — 2026-08-10
- **Persistent goals** (inspired by prime-agent's `GoalState`):
  `manage_goals` lets the model declare long-running objectives
  (add/complete/pause/resume/list/clear). Active goals are injected
  into the system context every turn right after the first system
  message (never folded away by compaction), and persisted to
  `harness_dir/goals.jsonl` under the directory lock (atomic tmp +
  rename), so goals survive restarts and are shared across sigil
  instances. Completed goals stop being injected.
  - Quality gates: objectives must be ≥ 8 chars (one clear sentence);
    unknown ids and unknown actions are rejected; corrupt jsonl lines
    degrade gracefully.
  - Tests: 112 total — goals roundtrip, active-block formatting,
    add/list/complete/pause/resume flow, noise rejection.
  - E2E: a model adds a goal → `goals.jsonl` on disk; a fresh sigil
    process sees it injected into its context; completing it stops
    the injection.

### Phase 41 — 2026-08-10
- **Harness refinement gate** (inspired by prime-agent's `/refine`):
  `improve_harness` writes (`edit_prompt` / `add_skill`) now require a
  `reason` field — one sentence of evidence why the change is a
  durable, generally-useful improvement — and pass deterministic
  quality gates: empty content, identical-to-current rewrites,
  too-short prompts (< 100 chars), header-less skills and duplicate
  skills are all rejected before any write. Every accepted edit is
  appended to `harness_dir/refinements.jsonl` (ts / action / name /
  reason / result) for audit, inside the existing directory lock.
- **Token-budget compression**. `compact_messages_with_budget` adds a
  chars/4 token budget (default 64k) on top of the message-count
  budget: the kept tail is chosen by walking backwards accumulating
  token estimates. The summary now also tracks `Files read:` /
  `Files modified:` from `read_file`/`write_file` tool calls, so a
  compressed session tells the model which files it touched
  (prime-agent tracks the same via `CompactionEntry.details`).
  - Tests: 107 total — token-budget compression, file-op tracking,
    refinement gate (missing reason / noop rewrite / noise shape /
    audit log).
  - E2E: a model calling `improve_harness` without `reason` is
    rejected and the prompt file stays untouched; with `reason` the
    skill is written and `refinements.jsonl` grows.

### Phase 40 — 2026-08-10
- **Tool timeouts**. `bash` and `git` ran `tokio::process::Command`
  with no wall-clock budget — a model asking for `sleep 10000` (or a
  hung git fetch) hung the agent loop forever. Both now go through
  `run_with_timeout` (60s budget, `kill_on_drop` so no orphan keeps
  running) and a timeout is reported to the model as a normal tool
  output (`[bash: command timed out after 60s — process killed]`),
  letting the loop continue. Lua instruction/deadline limits were added
  in the 2026-10-10 review fixes; see Capabilities for their scope.
- **Context compression**. REPL sessions grew the transcript without
  bound — every turn re-sent the whole history. `compact_messages`
  folds the oldest turns into one deterministic summary `system`
  message (role-tagged one-line excerpts, no LLM call) once the
  transcript exceeds `max_context_messages` (default 40, `0` disables).
  Cutting only happens at safe boundaries (a `user` or tool-free
  `assistant` message), so the kept tail never orphans a `tool` result
  from its tool-call message.
- **Atomic session export**. `session export` wrote the archive with a
  plain `fs::write` — a crash mid-write left a truncated file. It now
  writes to `<name>.json.tmp` then renames over the target (atomic on
  the same filesystem), cleaning the temp file on error.
  - Tests: `run_with_timeout_returns_output_for_fast_command`,
    `run_with_timeout_kills_slow_command`, `compact_*` ×4, tmp-leak
    assertion in export roundtrip. 100 total.
  - E2E: bash `sleep 120` returns the timeout note in ~60s without
    hanging; export roundtrip valid JSON, no `.tmp` leftover.

### Phase 39 — 2026-08-10
- **Memory write safety**. `remember` and `delete` were plain
  read-modify-write (`read_to_string` → edit → whole-file `write`):
  two concurrent sigil instances appending facts could lose each
  other's entries (last writer wins). Both now run their full
  read-check-append-write / read-edit-write sequence under the Phase 32
  cross-process directory lock (`with_dir_lock` on the memory file's
  parent, falling back to `.` for a bare filename). Reads (`recall`,
  `list`) stay lock-free.
  - Tests: `concurrent_remembers_lose_nothing` (2×25 interleaved
    appends, all 50 facts survive), `concurrent_delete_and_remember_are_consistent`
    (append vs delete race keeps the file valid). 94 total.
  - E2E: two real pipe-mode sigil processes racing 10 remembers each —
    all 20 facts present, zero loss.

### Phase 38 — 2026-08-10
- **LLM failover**. The OpenAI-compatible provider now holds an endpoint
  chain: the primary plus optional fallbacks. On transient failures
  (connection error, 5xx, 429) it retries the next endpoint with a
  small backoff (300ms × index); 4xx client errors (bad schema, auth,
  unknown model) abort immediately — retrying another endpoint would
  not help. Configure via `[llm] fallbacks = [{ base_url, api_key }]`
  in config.toml or `SIGIL_FALLBACK_BASE_URL` (comma-separated).
  - `OpenAiProvider::with_fallbacks(config, fallbacks)` (replaces `new`);
    `PostError::{Fatal, Transient}` classification; `post_with_fallback`
    chain loop with per-endpoint stderr notice.
  - Tests: `falls_back_to_second_endpoint_when_primary_is_down`,
    `falls_back_on_server_error_but_not_on_client_error`,
    `all_endpoints_down_reports_each_failure` (local TCP fake
    endpoints, no network). 92 total.
  - E2E: dead primary + cc-switch fallback → model answers with the
    `[sigil] primary endpoint failed` notice; live primary → no notice.

### Phase 37 — 2026-08-10
- **Ratchet LLM-variance tolerance**. `live_prompt_edit` occasionally
  fails because the model *claims* completion without calling the tool
  (sampling randomness, seen in Phases 34/36). Instead of relaxing
  assertions, LLM-driven tasks now support per-task retries:
  `retries: N` + `retry_prompt` with explicit "you MUST call the tool"
  phrasing. The main loop retries on assertion miss or timeout; live
  tasks restore the baseline `system_prompt.md` before each retry.
  Invisible when the model passes first try; absorbs sampling variance
  when it doesn't.

### Phase 36 — 2026-08-10
- **Session continuity**. `session list` now renders a summary per
  session (turn count, whitespace-flattened preview of the first user
  turn, last-activity timestamp) ordered newest-first; `--resume latest`
  and `/session latest` continue the most recently active session
  instead of hand-copying nanosecond ids. Legacy sessions (pre-Phase 31,
  no `ts`) fall back to id ordering and never break the sort.
  - `session::SessionSummary` + `session::summaries(dir)` (newest-first
    by last turn `ts`, id fallback) + `session::latest(dir)`.
  - Tests: `summaries_order_by_last_activity_and_preview`,
    `summaries_fallback_to_id_order_for_legacy_sessions` (hand-written
    JSONL — `append` auto-stamps so legacy lines must bypass it),
    `summaries_empty_dir`. 89 total.

### Phase 35 — 2026-08-10
- **Cross-instance knowledge sync**. A running agent loop now
  fingerprints its harness dir every iteration (stat-only: mtime + size
  of `system_prompt.md` and each `skills/*.md`, sorted for
  order-independence) and reloads the live prompt state when another
  sigil process edited it — a concurrent REPL, MCP server or pipe job's
  `improve_harness` / `skill_rollback` is visible on the very next turn,
  no restart. Memory was already shared (every call reads the file).
  - `harness::harness_fingerprint(dir) -> u64` (cheap, deterministic,
    order-independent) + `harness::sync_prompt_state(&RwLock<PromptState>,
    dir) -> io::Result<bool>` (reloads only on change).
  - `AgentConfig.sync_dir` wired in `run_messages` loop head; set from
    `--harness-dir` in main.
  - Tests: `sync_prompt_state_reloads_after_external_edit` (prompt edit
    + skill add picked up; idle = no reload),
    `harness_fingerprint_changes_with_content` (content/skill-add
    change it; identical state is stable). 86 total.

### Phase 34 — 2026-08-10
- **On-demand skill loading**. The system prompt now always carries a
  compact index of every skill (name + description only, no bodies), so
  the model knows the full library exists and reads any skill's body on
  demand via `read_file` / `list_skills`. Per-turn relevance-ranked
  inlining of the top-N bodies is unchanged. The index stays cheap no
  matter how large the library grows — bodies are only ever loaded when
  they are actually inlined or explicitly read.
  - `Harness::skills_index_only_from(&[Skill])` renders the index
    (empty when no skills); wired into `AgentConfig::system_prompt_for`.
  - Tests: `skills_index_only_lists_names_no_bodies` (index has names +
    descriptions, never bodies), `empty_skills_index_is_empty`, plus the
    per-prompt test now asserts the index is always present while only
    relevant bodies are inlined.

### Phase 33 — 2026-08-10
- **Ratchet battery grown to 12 tasks**: new `acp_server_tool_use`
  (drives `sigil acp` over the real protocol — init → session/new →
  prompt → tool use → close — and asserts the model's reply) and
  `session_export_import` (deterministic CLI path: hand-built timestamped
  JSONL → full export → `--since` filter → import → list; every assertion
  must hold, no LLM involved).
- **Ratchet tools-dir isolation**: the battery now runs with its own
  `--tools-dir /tmp/sigil-ratchet-tools` instead of the real
  `~/.sigil/tools`. Previously, tools the model had created in earlier
  sessions leaked into every run — a bad persisted schema 400'd every LLM
  call and failed the whole battery.
- **Scripted-tool schema hardening** (`LuaTool::new`): a model-written
  `-- schema:` header missing the top-level `"type":"object"` now falls
  back to the safe default instead of being advertised verbatim (which
  made the LLM provider reject every tool-bearing request). Covered by
  `malformed_schema_falls_back_to_default` + `valid_schema_is_kept`.

### Phase 32 — 2026-08-10
- **Cross-process directory locks** for self-evolution writes. Concurrent
  sigil instances (REPL + MCP server + pipe jobs) can now safely write the
  same harness/tools dirs: `create_lua_tool`, `improve_harness` and
  `skill_rollback`/`versions_gc` wrap their read-archive-write sequences in
  an advisory `<dir>/.sigil.lock` (fd-lock; flock on Unix, LockFileEx on
  Windows), so two writers never interleave. Reads never lock; list actions
  stay outside the lock.

### Phase 31 — 2026-08-10
- **Timestamped turns**: every turn written to a session JSONL now carries a
  nanosecond `ts` field (auto-stamped on append; legacy untimestamped lines
  still load fine via `#[serde(default)]`).
- **`session export --since <cutoff>`**: export only the turns written at or
  after the cutoff (same format as turn timestamps). Untimestamped legacy
  turns are always kept; an export that would be empty fails cleanly.
