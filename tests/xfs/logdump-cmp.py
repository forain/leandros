# logdump-cmp.py XLOG IMG -- our transaction/item listing (lib/xfs-log example `xlog dump`) must
# equal `xfs_logprint -t` on the same image: same transactions (tid, item count) in the same
# order, and for each the same buf (blkno, len, flags), inode (ino, flags, dsize), inode-create
# and intent/done (type, id) items in the same order. Exit 0 = identical.
import re, subprocess, sys
xlog, img = sys.argv[1], sys.argv[2]
NAMES = {0x1236: "EFI", 0x1237: "EFD", 0x1240: "RUI", 0x1241: "RUD", 0x1242: "CUI", 0x1243: "CUD",
         0x1244: "BUI", 0x1245: "BUD", 0x1246: "ATTRI", 0x1247: "ATTRD", 0x1248: "XMI", 0x1249: "XMD"}
def ours():
    out = []
    for l in subprocess.run([xlog, "dump", img], capture_output=True, text=True, check=True).stdout.splitlines():
        m = re.match(r"TRANS tid (0x[0-9a-f]+) type \d+ #items (\d+)", l)
        if m: out.append("T %s %s" % (m[1], m[2])); continue
        m = re.match(r"\s+BUF blkno (0x[0-9a-f]+) len (\d+) flags (0x[0-9a-f]+)", l)
        if m: out.append("B %s %s %s" % (m[1], m[2], m[3])); continue
        m = re.match(r"\s+INODE ino (0x[0-9a-f]+) fields (0x[0-9a-f]+) dsize (\d+)", l)
        if m: out.append("I %s %s %s" % (m[1], m[2], m[3])); continue
        if re.match(r"\s+ICR ", l): out.append("C"); continue
        m = re.match(r"\s+(INTENT|DONE) (0x[0-9a-f]+) id (0x[0-9a-f]+)", l)
        if m: out.append("%s %s" % (NAMES[int(m[2], 16)], m[3]))
    return out
early = False
def theirs():
    global early
    out = []
    t = subprocess.run(["xfs_logprint", "-t", img], capture_output=True, text=True)
    # xfs_logprint itself fails on some wrapped logs ("failed in xfs_do_recovery_pass"): then only
    # the part it printed is a reference.
    early = t.returncode != 0 or "failed in xfs_do_recovery_pass" in t.stderr + t.stdout
    t = t.stdout
    for l in t.splitlines():
        m = re.match(r"TRANS: tid:(0x[0-9a-f]+)\s+#items:(\d+)", l)
        if m: out.append("T %s %s" % (m[1], m[2])); continue
        m = re.match(r"\s+BUF:\s+#regs:\d+\s+start blkno:(0x[0-9a-f]+)\s+len:(\d+)\s+bmap size:\d+\s+flags:(0x[0-9a-f]+)", l)
        if m: out.append("B %s %s %s" % (m[1], m[2], m[3])); continue
        m = re.match(r"\s+INODE:\s+#regs:\d+\s+ino:(0x[0-9a-f]+)\s+flags:(0x[0-9a-f]+)\s+dsize:(\d+)", l)
        if m: out.append("I %s %s %s" % (m[1], m[2], m[3])); continue
        if re.match(r"\s+ICR:", l): out.append("C"); continue
        m = re.match(r"\s*(EFI|EFD|RUI|RUD|CUI|CUD|BUI|BUD|ATTRI|ATTRD|XMI|XMD):\s+#regs:\s*\d+.*\bid:\s*(0x[0-9a-f]+)", l)
        if m: out.append("%s %s" % (m[1], m[2]))
    return out
a, b = ours(), theirs()
if early and b:
    while b and not b[-1].startswith("T "):
        b.pop()
    b.pop()          # the last transaction may be cut off
    a = a[:len(b)]
if a == b:
    print("LOGDUMP OK lines %d" % len(a)); sys.exit(0)
for i, (x, y) in enumerate(zip(a, b)):
    if x != y:
        print("LOGDUMP DIFF at %d: ours %r theirs %r" % (i, x, y)); break
else:
    print("LOGDUMP DIFF lengths ours %d theirs %d" % (len(a), len(b)))
sys.exit(1)
