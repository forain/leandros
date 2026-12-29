#!/usr/bin/env python3
"""Block-layer write plug (lane blkbatch): `ktest=blkbatch` against a scratch NVMe disk.

Boots with the root on NVMe and a scratch controller (`/dev/nvme1n1`, 256 MiB, nvme.rw=1); the
kernel self-test merges and batches writes through `drivers::blkdev::Batch` (scrambled adjacent
writes, overlap order, refusals, flush/FUA barrier pattern, 16 MiB batch vs serial) and verifies
every block. Usage: LEANDROS_RUN_ID=<lane> [LEANDROS_TEST_ARCH=aarch64] python3 blkbatchtest.py
"""
import driver
import imgclone
import os, subprocess, sys, time

HERE = os.path.dirname(os.path.abspath(__file__))
REPO = os.path.abspath(os.path.join(HERE, "..", "..", ".."))
DRV = [sys.executable, os.path.join(HERE, "driver.py")]


def drv(*args, timeout=200, env=None):
    p = subprocess.run(DRV + list(args), capture_output=True, text=True, errors="replace", timeout=timeout, env=env, cwd=REPO)
    return p.returncode, p.stdout + p.stderr


def serial_log(run_id):
    _, log = drv("log", timeout=30)
    try: log += open(f"/tmp/leandros-{run_id}-serial-full.log", errors="replace").read()
    except OSError: pass
    return log


def main():
    arch = os.environ.get("LEANDROS_TEST_ARCH") or (sys.argv[1] if len(sys.argv) > 1 and sys.argv[1] in ("x86_64", "aarch64") else "x86_64")
    run_id = os.environ.get("LEANDROS_RUN_ID", "x")
    img = os.path.join(REPO, f"blkbatch-{run_id}.img")
    with open(img, "wb") as f: f.truncate(256 * 1024 * 1024)
    base = os.environ.get("LEANDROS_DISK_IMAGE") or os.path.join(REPO, f"leandros-limine-{arch}.img")
    boot_img = os.path.join(REPO, f"blkbatch-{run_id}-boot.img")
    if subprocess.run([*imgclone.CPC, base, boot_img]).returncode != 0:
        import shutil; shutil.copyfile(base, boot_img)
    subprocess.run([os.path.join(REPO, "scripts", "set-image-cmdline.sh"), boot_img,
                    "nvme.quirks=amzn nvme.rw=1 ktest=blkbatch ktest.blkdev=nvme1n1"], check=True, stdout=subprocess.DEVNULL)
    env = dict(os.environ)
    env["LEANDROS_DISK_IMAGE"] = boot_img
    env["LEANDROS_ROOTFS_BUS"] = "nvme"
    env["LEANDROS_QEMU_EXTRA"] = (
        f"-drive if=none,id=nv,format=raw,file={img} -device nvme,id=nvc,serial=blkbatch "
        "-device nvme-ns,bus=nvc,drive=nv,nsid=1")
    ok = False
    try:
        drv("stop", timeout=60)
        rc, out = drv("start", arch, timeout=400, env=env)
        if rc != 0: print("FAIL boot", out[-300:]); return 1
        log = ""
        for _ in range(60):
            time.sleep(5)
            log = serial_log(run_id)
            if driver.full_log_has(log, "[KTEST] summary:"): break
        lines = [l for l in log.splitlines() if "[KTEST]" in l and ("blkbatch" in l or "FAIL" in l or "summary" in l)]
        print("\n".join(lines[-30:]))
        ok = driver.full_log_find(log, "[KTEST] blkbatch PASS") is not None and driver.full_log_has(log, "[KTEST] summary:")
    finally:
        try: drv("stop", timeout=60)
        except subprocess.TimeoutExpired: pass
        for p in (img, boot_img):
            try: os.unlink(p)
            except OSError: pass
    print("PASS blkbatch" if ok else "FAIL blkbatch")
    return 0 if ok else 1


if __name__ == "__main__":
    sys.exit(main())
