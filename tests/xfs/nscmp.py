#!/usr/bin/env python3
# nscmp.py A B [-n] -- compare two "T <line>" tree dumps (ours and Linux's); -n: inode numbers are renamed
# by first appearance (two different allocators), so only the link structure has to agree.
import sys, re
def load(p):
    return [l[2:].rstrip("\n") for l in open(p) if l.startswith("T ")]
a, b = load(sys.argv[1]), load(sys.argv[2])
if "-n" in sys.argv:
    def norm(ls):
        m = {}
        out = []
        for l in ls:
            def r(x):
                return "ino=%d" % m.setdefault(x.group(1), len(m))
            out.append(re.sub(r"ino=(\d+)", r, l))
        return out
    a, b = norm(a), norm(b)
bad = 0
for i in range(max(len(a), len(b))):
    x = a[i] if i < len(a) else "<none>"
    y = b[i] if i < len(b) else "<none>"
    if x != y:
        bad += 1
        if bad <= 12:
            print("DIFF A:", x[:300]); print("     B:", y[:300])
print("tree lines %d/%d, %d differ" % (len(a), len(b), bad))
sys.exit(1 if bad or not a else 0)
