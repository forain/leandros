#!/usr/bin/env python3
"""vgbench.py A_TREE B_TREE [--boots 4] [--warmup 1] [--runs 3] [--iters 20000] [--out DIR] [--labels A B]

Interleaved A/B perf gate for the DRM/virtio-gpu path (modsplit-vg.md). A_TREE and B_TREE are built
checkouts (each holding the x86_64 images, e.g. a farm tree /data/lrf-rw/rw-<sha8>-x86_64, or the same
tree twice for a null A/A run). Boots alternate A B A B ...; each boot (virgl, x86_64 KVM) runs
`drmsmoke --bench ITERS` RUNS times and keeps the per-metric median of the runs. Per metric the table shows
the median over boots for each side and the delta (B/A - 1) in percent; the spread column is
max-min over boots as % of the median, per side. Gate: every delta <= +2 %.
Each run uses its own LEANDROS_RUN_ID and FFSESSION_OUT below --out (default $TMPDIR/vgbench-<pid>);
delete --out when done.
"""
import argparse, os, re, statistics, subprocess, sys, tempfile

METRICS = ["getparam", "resource_info", "execbuffer", "dirtyfb", "syncobj_wait", "fence_wait"]
LINE = re.compile(r"^BENCH (\w+) ns_per_op=(\d+) iters=(\d+) errs=(\d+)", re.M)


def boot(tree, tag, out, runs, iters):
    rt = os.path.join(tree, ".claude/skills/run-leandros/runtests.py")
    env = dict(os.environ, LEANDROS_RUN_ID=tag, FFSESSION_OUT=os.path.join(out, tag))
    cmds = [f"/bin/drmsmoke --bench {iters}"] * runs
    p = subprocess.run([sys.executable, rt, "x86_64", tag, "--virgl"] + cmds, cwd=tree, env=env,
                       capture_output=True, text=True, errors="replace")
    text = ""
    for root, _, files in os.walk(os.path.join(out, tag)):
        if "results.txt" in files:
            text += open(os.path.join(root, "results.txt"), errors="replace").read()
    per = {}
    for m in LINE.finditer(text):
        per.setdefault(m.group(1), []).append((int(m.group(2)), int(m.group(4))))
    res = {}
    for k, v in per.items():
        res[k] = (statistics.median(x for x, _ in v), sum(e for _, e in v))
    if p.returncode != 0 or not res:
        print(f"vgbench: boot {tag} rc={p.returncode}, metrics={len(res)}\n{p.stdout[-600:]}", file=sys.stderr)
    return res


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("a"); ap.add_argument("b")
    ap.add_argument("--boots", type=int, default=4, help="measured boots per side (default 4: A B A B ...)")
    ap.add_argument("--warmup", type=int, default=1,
                    help="warm-up boots per side, run first and discarded (first boot of a side is biased; default 1)")
    ap.add_argument("--runs", type=int, default=3)
    ap.add_argument("--iters", type=int, default=20000)
    ap.add_argument("--out", default=None)
    ap.add_argument("--labels", nargs=2, default=["main A", "lane L"])
    a = ap.parse_args()
    out = a.out or tempfile.mkdtemp(prefix=f"vgbench-{os.getpid()}-")
    os.makedirs(out, exist_ok=True)
    got = {0: [], 1: []}
    for i in range(-a.warmup, a.boots):
        for side, tree in ((0, a.a), (1, a.b)):
            tag = f"vgb{os.getpid()}{'AB'[side]}{i if i >= 0 else 'w' + str(-i)}"
            r = boot(tree, tag, out, a.runs, a.iters)
            print(f"vgbench: boot {tag}{' (warm-up, discarded)' if i < 0 else ''}: "
                  + " ".join(f"{k}={int(v[0])}" for k, v in r.items()), file=sys.stderr)
            if i >= 0:
                got[side].append(r)
    la, lb = a.labels
    print(f"{'metric':<14}{la + ' ns':>14}{lb + ' ns':>14}{'delta %':>10}{'spreadA %':>11}{'spreadB %':>11}  errs")
    bad = 0
    for m in METRICS:
        xa = [r[m][0] for r in got[0] if m in r]
        xb = [r[m][0] for r in got[1] if m in r]
        if not xa or not xb:
            print(f"{m:<14}{'SKIP':>14}"); continue
        ma, mb = statistics.median(xa), statistics.median(xb)
        d = (mb / ma - 1) * 100
        sp = lambda x, mm: (max(x) - min(x)) / mm * 100
        errs = sum(r[m][1] for s in got.values() for r in s if m in r)
        flag = "  GATE-FAIL" if d > 2.0 else ""
        bad += d > 2.0
        print(f"{m:<14}{ma:>14.0f}{mb:>14.0f}{d:>+10.2f}{sp(xa, ma):>11.2f}{sp(xb, mb):>11.2f}  {errs}{flag}")
    print(f"out dir: {out}")
    return 1 if bad else 0


if __name__ == "__main__":
    sys.exit(main())
