#!/usr/bin/env python3
"""XFS read-write mount on the nofail pool (lane xfsnofail, design orch/designs/xfslog-mem.md).

Boots the guest once with `xfs.rw=1 xfs.rw_uuid=<A> kmem.failinj=1` on a private boot image and a mkfs.xfs image made here, mounts the
volume read-write and runs `oomtest xfsnofail`: 300 times chmod + fsync of a file with the buddy refusing every order-0 block to the task
for the duration of the call. Expected: every call ends with 0 or ENOMEM (never EIO, the mount stays alive), the mount's holds of the
transaction mutex are counted by the nofail scope (`oom_nofail_entered`, one per call at least), the umount line reports the largest
hold. Then fstat of the open file after drop_caches (no spin guard may be held on the way to the mutex) and chmod/stat with a pool of
single pages (fragmented memory: they wait, bounded). Afterwards on the host `xfs_repair -n` is clean and the log is clean. Image FILES only.
Usage: LEANDROS_RUN_ID=<lane> python3 xfsnofailtest.py [aarch64|x86_64]
"""
import os, re, shutil, subprocess, sys

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
# SELF_BOOTS: runtests.self_boots() looks for this marker (or '"start"') in the script text; the boot itself is in xfsrwmnt.boot().
import xfsrwmnt as X  # noqa: E402


def main():
    arch = sys.argv[1] if len(sys.argv) > 1 else os.environ.get("LEANDROS_TEST_ARCH", "aarch64")
    rid = os.environ.get("LEANDROS_RUN_ID", "x")
    tmp = os.path.join(os.environ.get("XFSRW_TMP", X.REPO), f"xfsnofail-{rid}")
    shutil.rmtree(tmp, ignore_errors=True)
    os.makedirs(tmp)
    img = os.path.join(tmp, "a.img")
    ok = False
    try:
        uu = X.mkimg(img, "nfa", 0)
        if not X.boot(arch, tmp, "nf", f"xfs.rw=1 xfs.rw_uuid={uu} kmem.failinj=1", [img]):
            return 1
        out = X.guest("A=$(findl nfa); mkdir -p /mnt/a; mount -t xfs $A /mnt/a; echo MNT=$?; "
                      "/bin/oomtest xfsnofail /mnt/a/f1; echo OOMRC=$?; "
                      "umount /mnt/a; echo UMNT=$?; sleep 3; "
                      # "[ ]": the kernel log also holds the console's echo of this command, which must not look like a shutdown
                      # each line behind "K=": X.guest() drops lines that start with a timestamp (the guest has no sed)
                      "dmesg | grep -E 'XFS\\] (mounted|read-write|nofail|unmounted|transaction mutex)|SHUT[ ]DOWN|nofail\\]' | grep -v cmdline "
                      "| while read -r l; do echo \"K=$l\"; done; echo END", timeout=600)
        print(out.strip()[-2500:])
        X.check("rw mount, umount succeed", X.val(out, "MNT") == "0" and X.val(out, "UMNT") == "0", out)
        X.check("oomtest xfsnofail passes (no EIO, holds counted, mount alive)", "xfsnofail: PASS" in out and X.val(out, "OOMRC") == "0", out)
        X.check("the kernel log lines of the mount were read", re.search(r"^K=.*\[XFS\] mounted READ-WRITE", out, re.M) is not None, out)
        X.check("no call reached the transaction mutex from a context that may not sleep (fstat after drop_caches)", "may not sleep" not in out, out)
        X.check("the mount was never shut down", "SHUT DOWN" not in out, out)
        m = re.search(r"nofail pool: largest hold (\d+) pages of (\d+)", out)
        # the umount line comes when the mount object is dropped, which can be later than the umount call: checked when it is there
        X.check("the largest hold of the mount, when reported, is under half of the pool", m is None or int(m.group(1)) <= int(m.group(2)) // 2, out)
        try:
            X.drv("stop", timeout=60)
        except subprocess.TimeoutExpired:
            pass
        r = X.run(["xfs_repair", "-n", img])
        X.check("xfs_repair -n clean", r.returncode == 0, r.stdout + r.stderr)
        r = X.run(["xfs_logprint", "-t", img])
        X.check("the log is clean after umount", "<CLEAN>" in r.stdout, r.stdout + r.stderr)
        ok = all(X.CHECKS)
    finally:
        try:
            X.drv("stop", timeout=60)
        except subprocess.TimeoutExpired:
            pass
        shutil.rmtree(tmp, ignore_errors=True)
    print("PASS xfsnofail" if ok else "FAIL xfsnofail")
    return 0 if ok else 1


if __name__ == "__main__":
    sys.exit(main())
