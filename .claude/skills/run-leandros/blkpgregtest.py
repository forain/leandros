#!/usr/bin/env python3
"""Runtime partitions are mountable (lane/blkpgreg, 2026-12-02).

Boots with one extra blank 128 MiB virtio-blk disk and runs /bin/blkpgtest on
it: GPT written at runtime + BLKRRPART, mkfs f2fs (leandros-install mkhome) on
the new partition, mount, write/read, EBUSY while mounted or open, delete the
partition + BLKRRPART (mount fails ENXIO), BLKPG add/del likewise.

Usage: LEANDROS_RUN_ID=<lane> python3 blkpgregtest.py [aarch64|x86_64]
"""
import os, shutil, subprocess, sys

HERE = os.path.dirname(os.path.abspath(__file__))
REPO = os.path.abspath(os.path.join(HERE, "..", "..", ".."))
DRV = [sys.executable, os.path.join(HERE, "driver.py")]
BASE_DISKS = 3  # vda root, vdb, vdc home in the default config


def drv(*args, timeout=200, env=None):
    p = subprocess.run(DRV + list(args), capture_output=True, text=True, errors="replace",
                       timeout=timeout, env=env, cwd=REPO)
    return p.returncode, p.stdout + p.stderr


def main():
    arch = sys.argv[1] if len(sys.argv) > 1 else os.environ.get("LEANDROS_TEST_ARCH", "aarch64")
    rid = os.environ.get("LEANDROS_RUN_ID", "x")
    tmp = os.path.join(REPO, f"blkpgreg-{rid}")
    os.makedirs(tmp, exist_ok=True)
    img = os.path.join(tmp, "spare.img")
    with open(img, "wb") as f:
        f.truncate(128 << 20)
    env = dict(os.environ)
    env["LEANDROS_QEMU_EXTRA"] = (f"-drive if=none,id=bp0,format=raw,file={img} "
                                  "-device virtio-blk-pci,drive=bp0,disable-legacy=on")
    # modern virtio-blk is probed first on x86 (the extra is vda there)
    name = "vd" + chr(ord("a") + (0 if arch == "x86_64" else BASE_DISKS))
    ok = False
    try:
        rc, out = drv("start", arch, timeout=300, env=env)
        if rc != 0:
            print("FAIL: boot\n" + out[-800:]); return 1
        rc, out = drv("login", "root", "root", "180", timeout=400, env=env)
        if rc != 0:
            print("FAIL: login\n" + out[-800:]); return 1
        rc, out = drv("run", f"/bin/blkpgtest {name}", "120", timeout=200)
        print(out.strip()[-1800:])
        ok = "blkpgtest: PASS" in out
    finally:
        try: drv("stop", timeout=60)
        except subprocess.TimeoutExpired: pass
        shutil.rmtree(tmp, ignore_errors=True)
    print("PASS blkpgreg" if ok else "FAIL blkpgreg")
    return 0 if ok else 1


if __name__ == "__main__":
    sys.exit(main())
