#!/usr/bin/env python3
"""inlinesizes.py make|check DIR: volumes of a real Linux with every kind of inline area in their inodes, for the f2fs host test.

make    mkfs.f2fs, and files, entries and xattrs written by Linux (linuxtool.py's guest): DIR/<variant>.img
        F2FS_LINUX_IMAGES=DIR cargo test -p f2fs-server ...   reads them, changes them, leaves DIR/<variant>.out
check   fsck.f2fs and Linux on the .out files: contents, names and xattrs are what both wrote
"""
import hashlib, os, subprocess, sys

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, os.path.join(HERE, "..", "..", ".claude", "skills", "run-leandros"))
import linuxtool  # noqa: E402

FLEX = "extra_attr,inode_checksum,flexible_inline_xattr"
# name -> (mkfs features, mount options)
VARIANTS = {
    "plain": ("", ""), "plain-noxattr": ("", "noinline_xattr"),
    "extra": ("extra_attr", ""), "extra-noxattr": ("extra_attr", "noinline_xattr"),
    "flex": (FLEX, ""), "flex-noxattr": (FLEX, "noinline_xattr"), "flex6": (FLEX, "inline_xattr_size=6"),
    "flex200": (FLEX, "inline_xattr_size=200"), "flex201": (FLEX, "inline_xattr_size=201"),
    "flex300": (FLEX, "inline_xattr_size=300"), "flex903": (FLEX, "inline_xattr_size=903"),
}
SEQ = b"".join(b"%d\n" % i for i in range(1, 700001))
BIG, MID = SEQ[:4096000], SEQ[:2400]
NAMES = [f"n{k}" for k in range(6)] + ["a name of some more letters"]
MAKE = """cd /mnt/t
seq 1 700000 > /tmp/seq; head -c 4096000 /tmp/seq > big; head -c 2400 /tmp/seq > mid; printf 'small file' > small
mkdir d; cd d; for n in n0 n1 n2 n3 n4 n5 'a name of some more letters'; do : > "$n"; done; cd ..
a=$(head -c 700 /dev/zero | tr '\\0' A); b=$(head -c 1500 /dev/zero | tr '\\0' B)
for f in big mid small d; do setfattr -n user.a -v $a $f || exit 5; done; setfattr -n user.b -v $b big || exit 5"""
CHECK = """cd /mnt/t; md5sum big mid small; ls d | sort
for f in big mid small d; do for x in a b c; do echo "$f $x $(getfattr --only-values -n user.$x $f 2>/dev/null | md5sum)"; done; done"""


def md5(b):
    return hashlib.md5(b).hexdigest()


def make(d):
    os.makedirs(d, exist_ok=True)
    for name, (feat, opts) in VARIANTS.items():
        p = os.path.join(d, name + ".img")
        with open(p, "wb") as f:
            f.truncate(64 << 20)
        r = linuxtool.run(["mkfs.f2fs", "-f"] + (["-O", feat] if feat else []) + [p], images=[p], writable=True)
        if r.rc == 0:
            r = linuxtool.mount_run(p, "f2fs", MAKE, options=opts)
        if r.rc:
            print(f"{name}: {r.rc} {r.stdout} {r.stderr}")
            return 1
        print("made", name)
    return 0


def check(d):
    want = [f"{md5(BIG)}  big", f"{md5(MID)}  mid", f"{md5(b'small filemore')}  small"] + sorted(NAMES + ["new"])
    val = {"a": b"A" * 700, "b": b"B" * 1500, "c": b"C" * 300}
    for f in ("big", "mid", "small", "d"):
        for x in "abc":
            has = x == "a" or f == "big" or (f == "small" and x == "c")
            want.append(f"{f} {x} {md5(val[x] if has else b'')}  -")
    bad = 0
    for name in VARIANTS:
        p = os.path.join(d, name + ".out")
        r = linuxtool.run(["fsck.f2fs", "--dry-run", p], images=[p])
        out = r.stdout if isinstance(r.stdout, str) else r.stdout.decode(errors="replace")
        fsck = r.rc == 0 and not any(x in out for x in ("[Fail]", "ASSERT", "[FIX]"))
        r = linuxtool.mount_run(p, "f2fs", CHECK)
        got = [l for l in (r.stdout if isinstance(r.stdout, str) else r.stdout.decode(errors="replace")).splitlines() if not l.startswith("LT_")]
        miss = [l for l in want if l not in got] + [f"unexpected: {l}" for l in got if l not in want]
        ok = fsck and r.rc == 0 and not miss
        bad += not ok
        print(f"{name}: {'PASS' if ok else 'FAIL'}" + ("" if ok else f" fsck {fsck} rc {r.rc} {miss[:6]}"))
    return 1 if bad else 0


if __name__ == "__main__":
    if len(sys.argv) != 3 or sys.argv[1] not in ("make", "check"):
        sys.exit(__doc__)
    sys.exit((make if sys.argv[1] == "make" else check)(sys.argv[2]))
