#!/usr/bin/env python3
"""perfab report: median and IQR of the repetitions on Linux (A) and LeandrOS (L), score, EC2 score.

usage: perfab-report.py raw.jsonl [ec2-doc.md [section-regex]]
score = L/A for throughput metrics, A/L for latency/time metrics; below 1.00 means LeandrOS is behind.
The EC2 column is the score of the same row in the docs/hardware/aws-ec2.md baseline (AL2023 vs LeandrOS; t3a.micro, or
t4g.micro for aarch64).
Rows are sorted worst score first. Reps with the same (os, case, bench, metric) are pooled.
"""
import json
import re
import statistics
import sys
from collections import defaultdict

HIGHER = ("gbit_per_s", "gb_per_s", "iops", "mb_per_s", "mpps", "rate_per_s")
LOWER = ("ns_per", "us_per", "p50_us", "p99_us", "p999_us")
SKIP = {"entries", "files", "bytes", "pass", "cached_kb_before", "cached_kb_after", "sectors_hot", "sectors_cold", "drop_err", "rep", "os", "case", "bench", "size", "n", "direct", "errno", "errors", "packets", "sent", "role", "type", "cpu_pct", "lost", "send_errors", "size_mib"}


def quart(v):
    v = sorted(v)
    if len(v) < 2:
        return v[0], v[0], v[0]
    q = statistics.quantiles(v, n=4, method="inclusive")
    return statistics.median(v), q[0], q[2]


def fmt(x):
    return f"{x:.0f}" if abs(x) >= 1000 else f"{x:.2f}" if abs(x) < 10 else f"{x:.1f}"


def ec2_scores(path, section):
    out, on = {}, False
    try:
        for line in open(path):
            if line.startswith("### "):
                on = re.search(section, line) is not None
            elif on and line.startswith("|"):
                c = [x.strip() for x in line.strip().strip("|").split("|")]
                if len(c) == 5 and re.fullmatch(r"[0-9.]+", c[4]):
                    out[(c[0], c[1])] = float(c[4])
    except OSError:
        pass
    return out


def main():
    rows = defaultdict(lambda: defaultdict(list))
    for line in open(sys.argv[1]):
        if not line.startswith("{"):
            continue
        try:
            r = json.loads(line)
        except ValueError:
            continue
        name = r["bench"]
        if r.get("case", "").startswith(("blk_", "udp_", "lo_", "vnet_", "fs_")):
            name = r["case"] + "/" + name
        for k, v in r.items():
            if k not in SKIP and isinstance(v, (int, float)):
                rows[(name, k)][r["os"]].append(v)
    ec2 = ec2_scores(sys.argv[2], sys.argv[3] if len(sys.argv) > 3 else r"t3a\.micro") if len(sys.argv) > 2 else {}
    out = []
    for (name, k), per in rows.items():
        cells, med, n = {}, {}, {}
        for o in ("linux", "leandros"):
            v = per.get(o)
            if v:
                m, q1, q3 = quart(v)
                med[o], n[o] = m, len(v)
                cells[o] = f"{fmt(m)} ({fmt(q1)}-{fmt(q3)})"
            else:
                cells[o] = "-"
        score = None
        if len(med) == 2 and med["linux"] > 0 and med["leandros"] > 0:
            if k in HIGHER:
                score = med["leandros"] / med["linux"]
            elif any(p in k for p in LOWER):
                score = med["linux"] / med["leandros"]
        e = ec2.get((name, k))
        out.append((score if score is not None else 99, name, k, cells["linux"], cells["leandros"], score, e, min(n.values()) if n else 0))
    out.sort()
    print("| benchmark | metric | Linux A median (IQR) | LeandrOS L median (IQR) | score L vs A | EC2 score | reps |")
    print("|---|---|---|---|---|---|---|")
    for _, name, k, ca, cl, s, e, n in out:
        flag = ""
        if s is not None and e is not None and (s / e > 3 or e / s > 3):
            flag = " **!**"
        print(f"| {name} | {k} | {ca} | {cl} | {'-' if s is None else f'{s:.2f}'}{flag} | {'-' if e is None else f'{e:.2f}'} | {n} |")


main()
