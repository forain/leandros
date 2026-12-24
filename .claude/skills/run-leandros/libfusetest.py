#!/usr/bin/env python3
"""libfusetest.py [sshfs] -- file systems made with libfuse, in the running VM (same LEANDROS_RUN_ID).

Without an argument: fuse-overlayfs of the image (libfuse's low-level interface), as root.
sshfs: sshfs from the package server (libfuse's high-level interface; needs the network), as leandro, whose mount goes through
the set-user-ID fusermount3. Its other end is the image's sftp-server, started directly: this tests FUSE, not the login.
Both: 8 MiB written and read back, append, truncate, rename, symlink, unlink, a directory with 300 names, umount; and what the
directory below holds afterwards.
Exit status 0 iff every check passed. No network for sshfs is a failure: that run says nothing about it.

    LEANDROS_RUN_ID=x python3 libfusetest.py [sshfs]
"""
import os
import re
import shlex
import sys

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
import driver  # noqa: E402

D = "/var/tmp/libfuse"
# Runs in the mounted directory; $S: where the file for comparison is. One line in the end: the serial console sends a long command
# in pieces and checks the echo of each, which a line end in it breaks. The image has no cmp.
WORK = r"""
set -e
head -c 8388608 /dev/urandom > $S/ref
cp $S/ref big; [ "$(sha256sum < big)" = "$(sha256sum < $S/ref)" ]; echo COPY
echo one > a; echo two >> a; [ "$(cat a)" = "$(printf 'one\ntwo')" ]; echo APPEND
truncate -s 5 a; [ "$(stat -c %s a)" = 5 ]; echo TRUNCATE
mv a b; [ ! -e a ]; [ "$(head -c 3 b)" = one ]; echo RENAME
ln -s b l; [ "$(readlink l)" = b ]; [ "$(stat -L -c %s l)" = 5 ]; echo SYMLINK
mkdir d; i=0; while [ $i -lt 300 ]; do : > d/n$i; i=$((i+1)); done; [ "$(ls d | wc -l)" = 300 ]; echo NAMES
rm -r d l; [ ! -e d ]; [ ! -L l ]; echo UNLINK
"""
WORK = "; ".join(WORK.strip().splitlines())
STEPS = ["COPY", "APPEND", "TRUNCATE", "RENAME", "SYMLINK", "NAMES", "UNLINK"]


def main():
    arch = os.environ.get("LEANDROS_TEST_ARCH")
    sshfs = sys.argv[1:] == ["sshfs"]
    if sys.argv[1:] and not sshfs:
        sys.exit(__doc__)
    who = "sshfs" if sshfs else "fuse_overlayfs"
    ser = driver._Serial()
    res = []

    def run(cmd, user=False, timeout=300):
        if user:
            cmd = "su -l leandro -c " + shlex.quote(cmd)
        r = driver.serial_run(cmd, timeout=timeout, arch=arch, ser=ser)
        return r.get("rc"), "\n".join(l for l in r.get("output", "").splitlines() if not re.match(r"^(0x)*\[", l))

    def check(name, ok, out=""):
        res.append(ok)
        print(f"{who}_{name}: {'PASS' if ok else 'FAIL'}", flush=True)
        if not ok:
            print("\n".join("    " + l[:400] for l in out.strip().splitlines()[-20:]))
        return ok

    def tests():
        run(f"umount -l {D}/m 2>/dev/null; rm -rf {D}; mkdir -p {D}/m {D}/low {D}/up {D}/work; echo low > {D}/low/old; echo gone > {D}/low/del")
        if sshfs:
            rc, out = run("command -v sshfs || { apk update; apk add sshfs; } 2>&1; command -v sshfs", timeout=600)
            if not check("install", rc == 0, out):
                return
            run(f"printf '#!/bin/sh\\nexec /usr/lib/ssh/sftp-server\\n' > {D}/ssh; chmod 755 {D}/ssh; chown -R leandro {D}")
            mount = f"sshfs -o ssh_command={D}/ssh host:{D}/up {D}/m"
        else:
            mount = f"fuse-overlayfs -o lowerdir={D}/low,upperdir={D}/up,workdir={D}/work {D}/m"
        rc, out = run(f"{mount} 2>&1; echo RC=$?; grep ' {D}/m ' /proc/mounts", sshfs)
        if not check("mount", "RC=0" in out and re.search(rf" {D}/m fuse", out) is not None, out):
            return
        rc, out = run(f"( cd {D}/m && S={D}; {WORK})", sshfs, 600)
        for s in STEPS:
            check(s.lower(), re.search(rf"^{s}\s*$", out, re.M) is not None, out)
        if not sshfs:
            rc, out = run(f"( cd {D}/m; cat old; echo more >> old; cat old; rm del; ls; cat {D}/low/old {D}/low/del )")
            check("copy_up", out.split() == ["low", "low", "more", "b", "big", "old", "low", "gone"], out)
        rc, out = run(f"fusermount3 -u {D}/m 2>&1; echo RC=$?; grep -c ' {D}/m ' /proc/mounts", sshfs)
        check("umount", re.search(r"RC=0\s*\n0\b", out) is not None, out)
        rc, out = run(f'[ "$(sha256sum < {D}/up/big)" = "$(sha256sum < {D}/ref)" ] && head -c 3 {D}/up/b')
        check("data_below", rc == 0 and out.startswith("one"), out)

    try:
        tests()
    finally:
        try:
            run(f"umount -l {D}/m 2>/dev/null; rm -rf {D}")
            ser.close()
        except Exception:
            pass
    ok = bool(res) and all(res)
    print(f"libfusetest {who}: {'PASS' if ok else 'FAIL'}")
    return 0 if ok else 1


if __name__ == "__main__":
    sys.exit(main())
