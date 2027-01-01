#!/usr/bin/env python3
"""Aggregate ec2bench raw.jsonl (+ boot.jsonl) into a markdown table.

usage: aggregate.py raw.jsonl boot.jsonl <arch> <type> [brief]
Per (benchmark, metric): median and interquartile range of the repetitions on
AL2023 and on LeandrOS, and score = LeandrOS/AL2023 for throughput metrics or
AL2023/LeandrOS for latency/time metrics (> 1.0: LeandrOS wins).
"""
import json
import statistics
import sys
from collections import defaultdict

HIGHER = ("gbit_per_s", "gb_per_s", "iops", "mb_per_s", "mpps", "rate_per_s")
LOWER = ("ns_per", "us_per", "p50_us", "p99_us", "p999_us", "s_to_")
SKIP = {"rep", "os", "case", "bench", "size", "n", "direct", "errno", "errors", "packets", "sent", "role", "type", "cpu_pct", "lost", "send_errors"}


BRIEF = [
    ("syscall_getppid", "ns_per_op"), ("ctxsw_pipe_pinned", "ns_per_switch"), ("ctxsw_pipe_unpinned", "ns_per_switch"),
    ("futex_pingpong", "ns_per_roundtrip"), ("fork_exit_wait", "us_per_op"), ("fork_exec_wait", "us_per_op"),
    ("mmap_munmap_4k", "ns_per_op"), ("page_fault", "ns_per_page"), ("clock_gettime_monotonic", "ns_per_call"),
    ("clock_gettime_syscall", "ns_per_call"), ("sleep_overshoot_50us", "p50_us"), ("sleep_overshoot_1000us", "p99_us"),
    ("memcpy_65536k", "gb_per_s"), ("stream_triad_1t", "gb_per_s"), ("stream_triad_2t", "gb_per_s"),
    ("tcp_tx_P1", "gbit_per_s"), ("tcp_rx_P1", "gbit_per_s"), ("tcp_tx_P4", "gbit_per_s"),
    ("udprr_64", "p50_us"), ("udprr_64", "p99_us"), ("tcprr_64", "p50_us"), ("tcprr_64", "p99_us"),
    ("udp_tx", "mpps"), ("udp_rx", "mpps"),
] + [(f"blk_{m}", k) for m, k in [
    ("randread_4k_j1", "iops"), ("randread_4k_j1", "clat_p50_us"), ("randread_4k_j16", "iops"), ("randread_4k_j16", "clat_p50_us"),
    ("randwrite_4k_j1", "iops"), ("randwrite_4k_j16", "iops"), ("seqread_128k_j4", "mb_per_s"), ("seqwrite_128k_j4", "mb_per_s")]]


def quart(v):
    v = sorted(v)
    if len(v) < 2:
        return v[0], v[0], v[0]
    q = statistics.quantiles(v, n=4, method="inclusive")
    return statistics.median(v), q[0], q[2]


def load(path):
    out = []
    try:
        for line in open(path):
            line = line.strip()
            if line.startswith("{"):
                try:
                    out.append(json.loads(line))
                except ValueError:
                    pass
    except OSError:
        pass
    return out


def fmt(x):
    return f"{x:.0f}" if abs(x) >= 1000 else f"{x:.2f}" if abs(x) < 10 else f"{x:.1f}"


def main():
    raw, boot, arch, itype = load(sys.argv[1]), load(sys.argv[2]), sys.argv[3], sys.argv[4]
    data = defaultdict(lambda: defaultdict(list))
    for r in raw:
        name = r["bench"]
        if r.get("case", "").startswith(("blk_", "udp_", "lo_", "nothp_")):
            name = r["case"] + "/" + name
        for k, v in r.items():
            if k in SKIP or not isinstance(v, (int, float)):
                continue
            data[(name, k)][r["os"]].append(v)
    print(f"### {arch} ({itype})\n")
    if boot:
        print("| boot (s) | to running | to ssh banner | to first command |\n|---|---|---|---|")
        for b in boot:
            print(f"| {b['os']} ({b['role']}) | {b['s_to_running']} | {b['s_to_ssh_banner']} | {b['s_to_ssh_command']} |")
        print()
    print("| benchmark | metric | AL2023 median (IQR) | LeandrOS median (IQR) | score |\n|---|---|---|---|---|")
    brief = len(sys.argv) > 5 and sys.argv[5] == "brief"
    for (name, k), per in sorted(data.items()):
        if brief and (name.split("/")[-1], k) not in BRIEF:
            continue
        cells, med = [], {}
        for os_ in ("al2023", "leandros"):
            v = per.get(os_)
            if not v:
                cells.append("-")
                continue
            m, q1, q3 = quart(v)
            med[os_] = m
            cells.append(f"{fmt(m)} ({fmt(q1)}-{fmt(q3)})")
        score = "-"
        if len(med) == 2 and med["al2023"] > 0 and med["leandros"] > 0:
            if k in HIGHER:
                score = f"{med['leandros'] / med['al2023']:.2f}"
            elif any(k.startswith(p) or p in k for p in LOWER):
                score = f"{med['al2023'] / med['leandros']:.2f}"
        print(f"| {name} | {k} | {cells[0]} | {cells[1]} | {score} |")


main()
