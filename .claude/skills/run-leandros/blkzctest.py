#!/usr/bin/env python3
"""blkzc: fork() racing an in-flight zero-copy raw-disk read (lane blkzc). Boots with a scratch
NVMe disk and runs `blkzctest /dev/nvme1n1` (userland/blkzctest). Passes when every pass finds the
disk data in the parent's buffer. Usage: LEANDROS_RUN_ID=<lane> python3 blkzctest.py [aarch64|x86_64]
"""
import imgclone
import os, subprocess, sys, time

HERE = os.path.dirname(os.path.abspath(__file__))
REPO = os.path.abspath(os.path.join(HERE, "..", "..", ".."))
DRV = [sys.executable, os.path.join(HERE, "driver.py")]


def drv(*args, timeout=200, env=None):
    p = subprocess.run(DRV + list(args), capture_output=True, text=True, timeout=timeout, env=env, cwd=REPO)
    return p.returncode, p.stdout + p.stderr


def main():
    arch = os.environ.get("LEANDROS_TEST_ARCH") or (sys.argv[1] if len(sys.argv) > 1 and sys.argv[1] in ("x86_64", "aarch64") else "x86_64")
    run_id = os.environ.get("LEANDROS_RUN_ID", "x")
    img = os.path.join(REPO, f"blkzc-{run_id}.img")
    with open(img, "wb") as f: f.truncate(64 * 1024 * 1024)
    base = os.environ.get("LEANDROS_DISK_IMAGE") or os.path.join(REPO, f"leandros-limine-{arch}.img")
    boot_img = os.path.join(REPO, f"blkzc-{run_id}-boot.img")
    if subprocess.run([*imgclone.CPC, base, boot_img]).returncode != 0:
        import shutil; shutil.copyfile(base, boot_img)
    subprocess.run([os.path.join(REPO, "scripts", "set-image-cmdline.sh"), boot_img, "nvme.quirks=amzn nvme.rw=1"],
                   check=True, stdout=subprocess.DEVNULL)
    env = dict(os.environ)
    env["LEANDROS_DISK_IMAGE"] = boot_img
    env["LEANDROS_ROOTFS_BUS"] = "nvme"
    env["LEANDROS_QEMU_EXTRA"] = (f"-drive if=none,id=nv,format=raw,file={img},throttling.iops-total=100 -device nvme,id=nvc,serial=blkzctest "
                                  "-device nvme-ns,bus=nvc,drive=nv,nsid=1")
    ok = False
    try:
        drv("stop", timeout=60)
        rc, out = drv("start", arch, timeout=400, env=env)
        if rc != 0: print("FAIL boot", out[-300:]); return 1
        rc, out = drv("login", "root", "root", "240", timeout=500, env=env)
        if rc != 0: print("FAIL login", out[-300:]); return 1
        rc, out = drv("run", f"blkzctest /dev/nvme1n1 {os.environ.get('BLKZC_MODE', '')}; echo BLKZC_RC=$?", "240", timeout=400)
        print(out[-1500:])
        ok = "PASS blkzctest" in out and "BLKZC_RC=0" in out
        drv("run", "poweroff", "10", timeout=60)
        time.sleep(5)
    finally:
        try: drv("stop", timeout=60)
        except subprocess.TimeoutExpired: pass
        for f in (img, boot_img):
            try: os.unlink(f)
            except OSError: pass
    print("PASS blkzc" if ok else "FAIL blkzc")
    return 0 if ok else 1


if __name__ == "__main__":
    sys.exit(main())
