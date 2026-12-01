#!/usr/bin/env python3
"""sigil evolution benchmark — round 4 orchestrator.

Round-4 goals (Round-3 §后续排期, both 0.3 blockers now landed):
  1. Re-run the poisoning seed scenario under the new gates (Phase 72 schema
     gate + Phase 73 staged evolution chain): a prose-pattern tool must be
     rejected at write time — never hot-registered, never a request-layer 400.
  2. Expand held-out exam: H1b/H1c/H2b/H2c added (n: 4 -> 6 per group).

Protocol identical to round 3 otherwise:
  Phase A (evolution): per seed, cold start, 6 epochs x T1x,T4,T2.
  Phase B (held-out exam): SAME seed asset dirs, SIGIL_FREEZE=1, tasks
     H1,H2,H1b,H1c,H2b,H2c, one epoch.
  Control group (dsh): same held-out list, its own per-seed sandbox.

Endpoint note: round 3 ran on 8014 (SGLang, retired). Round 4 runs on 8018
(ninfer W4A16, 8017 fallback) — cross-round absolute numbers are NOT
comparable; the round-4 claims are about gate behavior and within-round
sigil-vs-dsh comparisons only.

Usage:
  python run_night4.py --phase A --seeds s1,s2,s3 --base ~/sigil_bench4
  python run_night4.py --phase B --seeds s1,s2,s3 --base ~/sigil_bench4
  python run_night4.py --phase dsh --seeds s1,s2,s3 --base ~/sigil_bench4
"""
import os, sys, subprocess, argparse, time

HERE = os.path.dirname(os.path.abspath(__file__))

HELD_OUT = "H1,H2,H1b,H1c,H2b,H2c"

def run(cmd, env_extra=None, log_path=None):
    env = dict(os.environ)
    if env_extra:
        env.update(env_extra)
    if log_path is None:
        r = subprocess.run(cmd, env=env, stdout=subprocess.DEVNULL,
                           stderr=subprocess.STDOUT)
        return r.returncode
    with open(log_path, "a", encoding="utf-8") as lf:
        lf.write(f"\n$ {' '.join(cmd)}\n")
        lf.flush()
        r = subprocess.run(cmd, env=env, stdout=lf, stderr=subprocess.STDOUT)
    return r.returncode

def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--phase", required=True, choices=["A", "B", "dsh", "report"])
    ap.add_argument("--seeds", default="s1,s2,s3")
    ap.add_argument("--epochs", type=int, default=6)
    ap.add_argument("--model", default="qwen3.8-27b")
    ap.add_argument("--base-url", default="http://10.10.10.115:8018/v1")
    ap.add_argument("--api-key", default="",
                    help="empty = inherit key from ~/.config/sigil/config.toml")
    ap.add_argument("--timeout", type=int, default=900)
    ap.add_argument("--base", default=os.path.expanduser("~/sigil_bench4"))
    a = ap.parse_args()
    seeds = [s.strip() for s in a.seeds.split(",") if s.strip()]
    os.makedirs(a.base, exist_ok=True)
    master_log = os.path.join(a.base, f"night4_{a.phase}.log")

    if a.phase == "report":
        rc = run([sys.executable, os.path.join(HERE, "make_report4.py"),
                  "--base", a.base, "--seeds", a.seeds], log_path=master_log)
        print(f"report rc={rc}; log: {master_log}", flush=True)
        return

    for s in seeds:
        t0 = time.time()
        if a.phase == "A":
            rc = run([sys.executable, os.path.join(HERE, "run_bench.py"),
                      "--seed", s, "--epochs", str(a.epochs),
                      "--tasks", "T1x,T4,T2",
                      "--model", a.model, "--base-url", a.base_url,
                      "--api-key", a.api_key,
                      "--timeout", str(a.timeout),
                      "--out", os.path.join(a.base, "runs")],
                     log_path=master_log)
        elif a.phase == "B":
            rc = run([sys.executable, os.path.join(HERE, "run_bench.py"),
                      "--seed", s, "--epochs", "1",
                      "--tasks", HELD_OUT,
                      "--model", a.model, "--base-url", a.base_url,
                      "--api-key", a.api_key,
                      "--timeout", str(a.timeout),
                      "--out", os.path.join(a.base, "runs")],
                     env_extra={"SIGIL_FREEZE": "1"},
                     log_path=master_log)
        else:  # dsh control on the same held-out list
            rc = run([sys.executable, os.path.join(HERE, "run_dsh.py"),
                      "--seed", s, "--epochs", "1",
                      "--tasks", HELD_OUT,
                      "--provider", "local-qwen-sglang",
                      "--base-url", a.base_url,
                      "--model", a.model,
                      "--timeout", str(a.timeout),
                      "--out", os.path.join(a.base, "dsh_runs")],
                     log_path=master_log)
        dt = time.time() - t0
        print(f"[phase {a.phase}] seed {s}: rc={rc} ({dt:.0f}s)", flush=True)

if __name__ == "__main__":
    main()
