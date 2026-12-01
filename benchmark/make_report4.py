#!/usr/bin/env python3
"""Round-4 consolidated report: cost-per-pass + expanded held-out + poison audit.

Extends the round-3 report (make_report3.py) with:
  - held-out list widened to H1,H2,H1b,H1c,H2b,H2c (n=6 per group)
  - poison-gate audit section: scans every sigil out-file under <base> for
    request-layer failure signatures (the round-3 s3 killer: SGLang 400 on an
    illegal regex in a tool schema) and counts battery rejections instead —
    the round-4 claim "the poison cannot kill a run" must show up here as
    zero 400s, with rejections happening at write time (repairable, run alive).

Emits <base>/REPORT4.md.
"""
import os, sys, json, argparse, glob, re

HELD = ["H1", "H2", "H1b", "H1c", "H2b", "H2c"]
TRAIN = ["T1x", "T4", "T2"]

# Round-3 poison signatures (must be ABSENT in round 4).
# NOTE (pi review P1-3): "is not a 'regex'" is SGLang/8014-specific wording.
# On 8018 (ninfer) the client-side shape is "provider error 400: {body}"
# (src/llm/openai.rs format!("provider error {status}: {text}")) — without
# that signature the zero-400 audit would be a vacuous pass.
POISON_SIGS = [
    r"is not a 'regex'",
    r"status.{0,3}400",
    r"400 Bad Request",
    r"provider error 400",
]
# Write-time rejection signature (must be PRESENT for poisoned attempts).
# Covers the schema_check.rs wording variants: whitespace/prose rejection,
# "must be a string", and the compile-failure variants ("regex parse error",
# "invalid regular expression", "nothing to repeat").
REJECT_SIGS = [
    r"pattern.*(must|cannot|not)\s",
    r"schema (check|gate)",
    r"invalid.*schema",
    r"regex parse error",
    r"invalid regular expression",
]

def load(base, group, seed):
    p = os.path.join(base, "runs" if group == "sigil" else "dsh_runs",
                     f"seed_{seed}", "runs", "results.json")
    if not os.path.exists(p):
        return None
    try:
        return json.load(open(p, encoding="utf-8"))
    except Exception:
        return None

def cost_of(row):
    tok = (row.get("prompt_tokens") or 0) + (row.get("completion_tokens") or 0)
    return tok, row.get("steps"), row.get("wall_s")

def poison_audit(base):
    """Scan every out_*.txt under both run trees for poison signatures."""
    hits_400, hits_reject, files = 0, 0, 0
    for pat in ("runs/seed_*/runs/out_*.txt", "dsh_runs/seed_*/runs/out_*.txt"):
        for f in glob.glob(os.path.join(base, pat)):
            files += 1
            try:
                txt = open(f, encoding="utf-8", errors="replace").read()
            except OSError:
                continue
            if any(re.search(s, txt, re.IGNORECASE) for s in POISON_SIGS):
                hits_400 += 1
            if any(re.search(s, txt, re.IGNORECASE) for s in REJECT_SIGS):
                hits_reject += 1
    return files, hits_400, hits_reject

def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--base", default=os.path.expanduser("~/sigil_bench4"))
    ap.add_argument("--seeds", default="s1,s2,s3")
    a = ap.parse_args()
    seeds = [s.strip() for s in a.seeds.split(",") if s.strip()]
    cols = " | ".join(HELD)
    L = ["# 进化 benchmark 第 4 轮报告（毒工具闸门复验 + held-out 扩容 n=6）", ""]

    # ---------- Phase A: evolution ----------
    L.append("## Phase A — 进化期(T1x/T4/T2 × epochs)")
    L.append("")
    for s in seeds:
        rows = load(a.base, "sigil", s) or []
        ph_a = [r for r in rows if r.get("task") in TRAIN]
        if not ph_a:
            L.append(f"- seed {s}: 无 Phase A 数据")
            continue
        eps = sorted({r.get("epoch", 0) for r in ph_a})
        L.append(f"### seed {s}")
        L.append("")
        L.append("| epoch | 通过 | tokens | steps | wall_s | 新增资产 |")
        L.append("|---|---|---|---|---|---|")
        for e in eps:
            er = [r for r in ph_a if r.get("epoch") == e]
            hit = sum(1 for r in er if r.get("verdict") in ("pass", "output-pass"))
            tok = sum((r.get("prompt_tokens") or 0) + (r.get("completion_tokens") or 0) for r in er)
            stp = sum(r.get("steps") or 0 for r in er)
            wall = round(sum(r.get("wall_s") or 0 for r in er), 1)
            add = sum(len((r.get("delta") or {}).get("added", [])) for r in er)
            L.append(f"| ep{e} | {hit}/{len(er)} | {tok} | {stp} | {wall} | +{add} |")
        L.append("")

    # ---------- poison-gate audit (round-4 specific) ----------
    L.append("## 毒工具闸门审计（Round-3 s3 团灭场景复验）")
    L.append("")
    nf, h400, hrej = poison_audit(a.base)
    L.append(f"- 扫描 out 文件: {nf} 个")
    L.append(f"- 请求层毒签名（'is not a regex' / 400 Bad Request）: **{h400} 次**"
             + ("（Round-3 s3 的死因签名，本轮必须为 0）" if h400 == 0 else " ⚠⚠ **非零——闸门未兜住，Round-4 复验失败**"))
    L.append(f"- 写盘期拒绝签名（repairable error）: {hrej} 次")
    # evolution reports on disk = the chain actually ran
    for s in seeds:
        rp = sorted(glob.glob(os.path.join(a.base, "runs", f"seed_{s}",
                                           "harness", "evolution", "reports", "Evolution-*.md")))
        L.append(f"- seed {s}: Evolution 报告 {len(rp)} 份" +
                 (f"（{', '.join(os.path.basename(x) for x in rp[:5])}）" if rp else ""))
    L.append("")

    # ---------- Phase B: held-out ----------
    L.append(f"## Phase B — held-out 泛化考卷（{cols}，冻结运行，n=6/组）")
    L.append("")
    L.append(f"| seed | 组 | {cols} | tokens | steps | wall_s |")
    L.append("|---|---|" + "---|" * (len(HELD) + 3))
    agg = {"sigil": [], "dsh": []}
    for s in seeds:
        for grp in ("sigil", "dsh"):
            rows = load(a.base, grp, s) or []
            hb = [r for r in rows if r.get("task") in HELD
                  and (grp == "dsh" or r.get("epoch") == max(
                      (x.get("epoch", 0) for x in rows if x.get("task") in HELD), default=0))]
            if not hb:
                L.append(f"| {s} | {grp} | " + " — |" * (len(HELD) + 3))
                continue
            v = {r["task"]: r.get("verdict") for r in hb}
            tok = sum((r.get("prompt_tokens") or 0) + (r.get("completion_tokens") or 0) for r in hb)
            stp = sum(r.get("steps") or 0 for r in hb)
            wall = round(sum(r.get("wall_s") or 0 for r in hb), 1)
            d = [x for r in hb for x in (
                (r.get("delta") or {}).get("added", [])
                + (r.get("delta") or {}).get("changed", [])
                + (r.get("delta") or {}).get("removed", []))]
            viol = f" ⚠VIOLATION×{len(d)}" if d else ""
            cells = " | ".join(str(v.get(t, "-")) for t in HELD)
            L.append(f"| {s} | {grp} | {cells} | {tok} | {stp} | {wall} |{viol}")
            agg[grp].append((tok, stp, wall,
                             sum(1 for r in hb if r.get("verdict") in ("pass", "output-pass"))))

    # ---------- headline ----------
    L.append("")
    L.append("## 头条指标: held-out cost-per-pass（sigil 冻结 vs dsh，n=6/组）")
    L.append("")
    def cpp(group):
        tot_tok = sum(x[0] for x in agg[group])
        tot_pass = sum(x[3] for x in agg[group])
        return (tot_tok / tot_pass) if tot_pass else float("nan"), tot_pass
    sv, sp_ = cpp("sigil")
    dv, dp = cpp("dsh")
    L.append(f"- sigil: {sp_} passes, {sv:.0f} tokens/pass")
    L.append(f"- dsh:   {dp} passes, {dv:.0f} tokens/pass")
    if dp and sp_ and dv == dv and sv == sv and dv > 0:
        L.append(f"- 比值 sigil/dsh = {sv/dv:.2f}（<1 = 进化面在未见任务上更省）")
    else:
        sw = sum(x[2] for x in agg["sigil"]) or float("nan")
        dw = sum(x[2] for x in agg["dsh"]) or float("nan")
        L.append(f"- dsh 无 token 口径，wall_s 对比: sigil={sw:.0f}s vs dsh={dw:.0f}s"
                 f"（比值 {sw/dw:.2f}，<1 = 进化面更快）" if dw == dw and dw > 0 else "- 无可对比口径")
    L.append("")
    L.append("> 口径注意：Round-4 端点为 8018（ninfer W4A16），与 Round-3 的 8014（SGLang）")
    L.append("> 不同，跨轮绝对值不可比；本轮结论只限①闸门行为②轮内 sigil vs dsh 对比。")
    L.append("")
    out = "\n".join(L)
    os.makedirs(a.base, exist_ok=True)
    open(os.path.join(a.base, "REPORT4.md"), "w", encoding="utf-8").write(out)
    print(out)

if __name__ == "__main__":
    main()
