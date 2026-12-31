#!/usr/bin/env python3
"""Ping several machines side by side and list when each one did not answer (Linux ping).

    python3 scripts/ping_gaps.py [--seconds 3600] --out DIR HOST...

One ping a second to every host for the same time. The report names the hosts `host 1`, `host 2`, ... in the order
given, so it can be passed on; DIR keeps the raw ping output, which holds the addresses. Exit 0 no ping lost,
1 pings lost, 3 a host never answered (no verdict).
"""
import argparse
import os
import re
import subprocess
import sys
import time

REPLY = re.compile(r"icmp_seq=(\d+) .*time=([\d.]+) ms")


def summarise(lines, sent):
    """(answered, gaps, slowest ms) of one ping's output; a gap is (first, last) of the unanswered sequence numbers."""
    got, slowest = set(), 0.0
    for line in lines:
        m = REPLY.search(line)
        if m:
            got.add(int(m.group(1)))
            slowest = max(slowest, float(m.group(2)))
    gaps = []
    for n in range(1, sent + 1):
        if n in got:
            continue
        if gaps and gaps[-1][1] == n - 1:
            gaps[-1] = (gaps[-1][0], n)
        else:
            gaps.append((n, n))
    return len(got), gaps, slowest


def report(name, lines, sent, start):
    got, gaps, slowest = summarise(lines, sent)
    out = [f"{name}: {got} of {sent} answered, {sent - got} lost, slowest reply {slowest:.1f} ms"]
    for a, b in gaps if got else []:
        out.append(f"  no answer for {b - a + 1} s from {time.strftime('%H:%M:%S', time.localtime(start + a - 1))}")
    return out, 3 if not got else 1 if gaps else 0


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--seconds", type=int, default=3600)
    ap.add_argument("--out", required=True, help="directory for the raw ping output (private: it holds addresses)")
    ap.add_argument("hosts", nargs="+")
    a = ap.parse_args()
    os.makedirs(a.out, exist_ok=True)
    start = time.time()
    files = [os.path.join(a.out, f"ping-host{i}.txt") for i in range(1, len(a.hosts) + 1)]
    procs = []
    try:
        for host, path in zip(a.hosts, files):
            with open(path, "w") as f:
                procs.append(subprocess.Popen(["ping", "-n", "-i", "1", "-c", str(a.seconds), "-W", "2", "--", host],
                                              stdout=f, stderr=subprocess.STDOUT))
        for p in procs:
            p.wait()
    finally:
        for p in procs:
            if p.poll() is None:
                p.terminate()
    worst = 0
    for i, path in enumerate(files, 1):
        with open(path, errors="replace") as f:
            out, rc = report(f"host {i}", f, a.seconds, start)
        print("\n".join(out))
        worst = max(worst, rc)
    return worst


if __name__ == "__main__":
    sys.exit(main())
