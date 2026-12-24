#!/usr/bin/env python3
"""fastboot.py make|check DIR: volumes as a real Linux with the mount option `fastboot` leaves them when the power goes, for the f2fs host test.

make    Linux (linuxtool.py's guest) writes files, changes a third of them, makes a checkpoint, writes and fsyncs one more file (with
        `fastboot` every fsync is a checkpoint), and stops the volume. A deleted file is open meanwhile, so the checkpoint has an
        orphan, and LeandrOS mounts it for writing. DIR/normal.img: made by mkfs-f2fs-home.py, whose logs are in reused segments, so
        the pack has a summary block per log. DIR/compact.img: made by mkfs.f2fs, the summaries are compacted.
        F2FS_LINUX_FASTBOOT=DIR cargo test -p f2fs-server ...   mounts both, compares the files, leaves DIR/<kind>.out
check   fsck.f2fs of the .out files
"""
import os
import struct
import subprocess
import sys

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, os.path.join(HERE, "..", "..", ".claude", "skills", "run-leandros"))
import linuxtool  # noqa: E402

WRITE = """cd /mnt/t; mkdir d
i=1; while [ $i -le 60 ]; do echo "file $i" > d/f$i; i=$((i+1)); done; sync
i=3; while [ $i -le 60 ]; do echo "changed $i" > d/f$i; i=$((i+3)); done; sync
exec 3> gone; head -c 9000 /dev/zero >&3; rm gone
head -c 12288 /dev/zero | tr '\\0' x > d/after && f2fs_io fsync d/after && cd / && f2fs_io shutdown 2 /mnt/t"""
UMOUNT, ORPHAN, COMPACT, FASTBOOT = 1, 2, 4, 0x20


def flags(img):
    """ckpt_flags of the newest checkpoint."""
    with open(img, "rb") as f:
        sb = f.read(4096)[1024:]
        at = struct.unpack_from("<I", sb, 76)[0]
        packs = []
        for k in (0, 512):
            f.seek((at + k) * 4096)
            packs.append(f.read(4096))
    return struct.unpack_from("<I", max(packs, key=lambda b: struct.unpack_from("<Q", b)[0]), 132)[0]


def make(d):
    os.makedirs(d, exist_ok=True)
    for kind, want in (("normal", FASTBOOT | ORPHAN), ("compact", FASTBOOT | ORPHAN | COMPACT)):
        p = os.path.join(d, kind + ".img")
        if kind == "normal":
            subprocess.run([sys.executable, os.path.join(HERE, "..", "mkfs-f2fs-home.py"), "create", p, "--size", "64M"], check=True, stdout=subprocess.DEVNULL)
        else:
            with open(p, "wb") as f:
                f.truncate(64 << 20)
            r = linuxtool.run(["mkfs.f2fs", "-q", "-f", p], [p], writable=True)
            if r.rc:
                sys.exit(f"mkfs.f2fs: {r.stdout}{r.stderr}")
        r = linuxtool.mount_run(p, "f2fs", WRITE, options="fastboot,noinline_data,noinline_dentry")
        got = flags(p) & (UMOUNT | ORPHAN | COMPACT | FASTBOOT)
        if r.rc or got != want:
            sys.exit(f"{kind}: rc {r.rc}, checkpoint flags {got:#x} instead of {want:#x}: {r.stdout}{r.stderr}")
        print("made", kind)
    return 0


def check(d):
    bad = 0
    for kind in ("normal", "compact"):
        p = os.path.join(d, kind + ".out")
        r = linuxtool.run(["fsck.f2fs", "--dry-run", p], [p])
        ok = r.rc == 0 and not any(x in r.stdout for x in ("[Fail]", "ASSERT", "[FIX]"))
        bad += not ok
        print(f"{kind}: {'PASS' if ok else 'FAIL'}")
    return 1 if bad else 0


if __name__ == "__main__":
    if len(sys.argv) != 3 or sys.argv[1] not in ("make", "check"):
        sys.exit(__doc__)
    sys.exit((make if sys.argv[1] == "make" else check)(sys.argv[2]))
