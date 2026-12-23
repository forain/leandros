#!/usr/bin/env python3
"""podovltest.py -- podman on the kernel's own overlayfs (`--storage-driver overlay`), as root and rootless.

Runs in the running VM (same LEANDROS_RUN_ID); needs an image built with LEANDROS_IMAGE_ARCHIVE=<alpine-oci.tar>.
The storage lives in a directory of its own (`--root`/`--runroot`), so the default `vfs` storage is not touched.
For root and for user leandro:
  <who>_load        podman load of the archive into overlay storage
  <who>_native      the container's root is an `overlay` mount, not fuse-overlayfs (mount_program must not be picked)
  <who>_write       a file written over an image file is read back, a deleted image file is gone
  <who>_commit      podman commit of a changed container, and a run of the new image (a diff over two layers)
  <who>_clean       no mount is left after podman rm
On a failure the whole of podman's --log-level=debug error lines is printed, not only their end.
Exit status 0 iff every check passed; "podovl: SKIP no alpine image" without the archive.

    LEANDROS_RUN_ID=x python3 podovltest.py
"""
import os
import re
import shlex
import sys

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
import driver  # noqa: E402

IMG = "alpine:3.21"


def main():
    arch = os.environ.get("LEANDROS_TEST_ARCH")
    ser = driver._Serial()
    res = []

    def run(cmd, user=False, timeout=300):
        if user:
            cmd = "su -l leandro -c " + shlex.quote(cmd)
        r = driver.serial_run(cmd, timeout=timeout, arch=arch, ser=ser)
        lines = [l for l in r.get("output", "").splitlines() if not re.match(r"^(0x)*\[", l)]
        return r.get("rc"), "\n".join(lines)

    def check(name, ok, out=""):
        res.append(ok)
        print(f"{name}: {'PASS' if ok else 'FAIL'}", flush=True)
        if not ok:
            for l in out.strip().splitlines()[:40]:
                print("    " + l[:400])

    try:
        rc, _ = run("ls /alpine-oci*.tar")
        if rc != 0:
            print("podovl: SKIP no alpine image in this build")
            return 0
        for who, user, root, runroot in (("root", False, "/var/lib/podovl", "/run/podovl"),
                                         ("user", True, "/home/leandro/.podovl", "/tmp/podovl-run")):
            pod = f"podman --root {root} --runroot {runroot} --storage-driver overlay"
            run(f"{pod} rm -af >/dev/null 2>&1; {pod} rmi -af >/dev/null 2>&1", user)
            rc, out = run(f"{pod} load -i /alpine-oci*.tar 2>&1 && {pod} image exists {IMG}", user)
            check(f"{who}_load", rc == 0, out)
            if rc != 0:
                _, out = run(f"{pod} --log-level=debug info 2>&1 | grep -i 'overlay\\|mount\\|error' | head -40", user)
                print("\n".join("    " + l[:400] for l in out.splitlines()))
                continue
            rc, out = run(f"{pod} run --rm --network=none {IMG} sh -c 'grep \" / \" /proc/self/mountinfo' 2>&1", user)
            check(f"{who}_native", rc == 0 and " - overlay " in out and "fuse" not in out, out)
            rc, out = run(f"{pod} run --rm --network=none {IMG} sh -c "
                          "'echo new > /etc/motd && cat /etc/motd && rm /etc/hostname /etc/issue; "
                          "test ! -e /etc/issue && ls /etc | grep -c issue; echo DONE' 2>&1", user)
            check(f"{who}_write", rc == 0 and re.search(r"^new\s*$", out, re.M) is not None and "DONE" in out
                  and re.search(r"^0\s*$", out, re.M) is not None, out)
            rc, out = run(f"{pod} run --name ovlc --network=none {IMG} sh -c 'echo layer > /layer; rm -r /srv /etc/issue' 2>&1 && "
                          f"{pod} commit ovlc ovlimg 2>&1 && "
                          f"{pod} run --rm --network=none ovlimg sh -c 'cat /layer; test ! -e /srv && test ! -e /etc/issue && echo GONE' 2>&1", user, 600)
            check(f"{who}_commit", rc == 0 and re.search(r"^layer\s*$", out, re.M) is not None and "GONE" in out, out)
            run(f"{pod} rm -af 2>&1", user)
            # The rootless mounts live in the pause process's namespace: ask there.
            rc, out = run((f"{pod} unshare " if user else "") + "grep podovl /proc/self/mountinfo", user)
            left = [l for l in out.splitlines() if "/merged " in l]
            check(f"{who}_clean", not left, "\n".join(left))
            run(f"{pod} rmi -af >/dev/null 2>&1", user)
    finally:
        try:
            ser.close()
        except Exception:
            pass
    ok = bool(res) and all(res)
    print(f"podovltest: {'PASS' if ok else 'FAIL'}")
    return 0 if ok else 1


if __name__ == "__main__":
    sys.exit(main())
