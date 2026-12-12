#!/usr/bin/env python3
"""stampdiff.py before.txt after.txt [N]: diff two /proc/lockstat reads, print prof_stamp pairs (cycles/op per N iterations, min 0.5 us)."""
import sys, collections
def rd(p):
    d = collections.defaultdict(lambda: [0, 0])
    for l in open(p):
        f = l.split()
        if f and f[0] == "prof_stamp" and len(f) == 6:
            k = (f[2], f[3]); d[k][0] += int(f[4]); d[k][1] += int(f[5])
    return d
a, b = rd(sys.argv[1]), rd(sys.argv[2]); n = int(sys.argv[3]) if len(sys.argv) > 3 else 1
ghz = float(sys.argv[4]) if len(sys.argv) > 4 else 2.0
rows = []
for k, (c, y) in b.items():
    dc, dy = c - a[k][0], y - a[k][1]
    if dc > 0: rows.append((dy / n, dc / n, k))
rows.sort(reverse=True)
print("pair count/op cycles/op")
for y, c, k in rows[:int(sys.argv[5]) if len(sys.argv) > 5 else 25]:
    print(f"{k[0]:>12}->{k[1]:<12} {c:6.2f} {y:10.0f}")
