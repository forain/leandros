#!/usr/bin/env python3
"""podovlsuitetest.py -- the podman tests with the kernel's overlayfs as podman's default storage.

Runs in the running VM (same LEANDROS_RUN_ID); needs an image built with LEANDROS_IMAGE_ARCHIVE=<alpine-oci.tar>.
Sets driver = "overlay" in /etc/containers/storage.conf, runs podsmoketest, podpausetest, podbridgetest and podpastatest as they
are, and puts the shipped file back. podman's storage of root and of user leandro is emptied before and after.
  conf              storage.conf was changed
  <who>_default     podman of root and of leandro says that its storage driver is overlay, and has the image
  <who>_native      a container started without any storage option has the kernel's overlay as its root, not fuse-overlayfs
  <test>            that test passed, and did not skip; FAIL when it was not started because a check above failed
  <who>_kept        podman still uses overlay after the tests
  <who>_left        no container root is left mounted
Exit status 0 iff every check passed; "podovlsuite: SKIP no alpine image" without the archive.

    LEANDROS_RUN_ID=x python3 podovlsuitetest.py
"""
import os
import re
import shlex
import subprocess
import sys

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
import driver  # noqa: E402

IMG = "alpine:3.21"
CONF = "/etc/containers/storage.conf"
KEEP = CONF + ".shipped"
TESTS = ("podsmoketest.py", "podpausetest.py", "podbridgetest.py", "podpastatest.py")
WHO = (("root", False), ("user", True))


def guest(cmds):
    """Run [(command, as user leandro)] over one console connection, closed afterwards: the tests open their own."""
    arch = os.environ.get("LEANDROS_TEST_ARCH")
    ser = driver._Serial()
    out = []
    try:
        for cmd, user in cmds:
            if user:
                cmd = "su -l leandro -c " + shlex.quote(cmd)
            r = driver.serial_run(cmd, timeout=300, arch=arch, ser=ser)
            lines = [l for l in r.get("output", "").splitlines() if not re.match(r"^(0x)*\[", l)]
            out.append((r.get("rc"), "\n".join(lines)))
    finally:
        try:
            ser.close()
        except Exception:
            pass
    return out


def main():
    res = []

    def check(name, ok, out=""):
        res.append(ok)
        print(f"{name}: {'PASS' if ok else 'FAIL'}", flush=True)
        if not ok:
            for l in out.strip().splitlines()[-40:]:
                print("    " + l[:400])

    if guest([("ls /alpine-oci*.tar", False)])[0][0] != 0:
        print("podovlsuite: SKIP no alpine image in this build")
        return 0
    reset = [("podman system reset -f 2>&1", user) for _, user in WHO]
    name = "podman info --format 'driver={{.Store.GraphDriverName}}' 2>&1"
    try:
        # Emptied with the driver it was filled with: podman keeps to the driver its database names.
        # The guest has no sed. [storage] is the last section of the file, so the line can go to the end.
        rc, out = guest(reset + [(f"{{ test -e {KEEP} || cp -p {CONF} {KEEP}; }} && grep -v '^driver' {KEEP} > {CONF} && "
                                  f"echo 'driver = \"overlay\"' >> {CONF} && grep -q '^.storage' {CONF} && cat {CONF}", False)])[-1]
        check("conf", rc == 0 and re.search(r'^driver = "overlay"\s*$', out, re.M) is not None, out)
        for who, user in WHO:
            (_, drv), (rc, load) = guest([(name, user), (f"podman load -i /alpine-oci*.tar 2>&1 && podman image exists {IMG}", user)])
            check(f"{who}_default", "driver=overlay" in drv and rc == 0, drv + "\n" + load)
            rc, out = guest([(f"podman run --rm --network=none {IMG} sh -c 'grep \" / \" /proc/self/mountinfo' 2>&1", user)])[0]
            check(f"{who}_native", rc == 0 and " - overlay " in out and "fuse" not in out, out)
        ready = all(res)
        for t in TESTS:
            if not ready:
                check(t[:-3], False, "not started: podman does not use overlay by default")
                continue
            try:
                r = subprocess.run([sys.executable, os.path.join(HERE, t)], stdout=subprocess.PIPE, stderr=subprocess.STDOUT,
                                   text=True, errors="replace", timeout=900)
                rc, out = r.returncode, r.stdout
            except subprocess.TimeoutExpired as e:
                o = e.stdout or b""
                rc, out = None, (o if isinstance(o, str) else o.decode(errors="replace")) + "\ntimeout"
            check(t[:-3], rc == 0 and "SKIP no alpine image" not in out, out)
        for who, user in WHO:
            # The mounts of a rootless podman live in the namespace of its pause process: ask there.
            ask = ("podman unshare " if user else "") + "grep '/overlay/.*/merged ' /proc/self/mountinfo"
            (_, drv), _, (rc, left) = guest([(name, user), ("podman rm -af 2>&1", user), (ask, user)])
            check(f"{who}_kept", "driver=overlay" in drv, drv)
            check(f"{who}_left", rc == 1 and "/merged " not in left, left)
    finally:
        guest(reset + [(f"mv -f {KEEP} {CONF}", False)])
    ok = bool(res) and all(res)
    print(f"podovlsuitetest: {'PASS' if ok else 'FAIL'}")
    return 0 if ok else 1


if __name__ == "__main__":
    sys.exit(main())
