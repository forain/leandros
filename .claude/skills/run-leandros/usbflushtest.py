#!/usr/bin/env python3
"""usb-storage durability (lane blkfua): QEMU usb-storage reports DPOFUA, so the driver
must advertise FUA ("[USB-MSC] ... FUA" boot line). A 1 MiB pattern written to the stick
with `dd conv=fsync` (write + SYNCHRONIZE CACHE) must raise no I/O error and must be in
the host image file after the guest is stopped.

Usage: LEANDROS_RUN_ID=<lane> python3 usbflushtest.py [aarch64|x86_64]
"""
import os, subprocess, sys

HERE = os.path.dirname(os.path.abspath(__file__))
REPO = os.path.abspath(os.path.join(HERE, "..", "..", ".."))
DRV = [sys.executable, os.path.join(HERE, "driver.py")]
MIB = 1024 * 1024


def drv(*args, timeout=200, env=None):
    p = subprocess.run(DRV + list(args), capture_output=True, text=True, timeout=timeout, env=env, cwd=REPO)
    return p.returncode, p.stdout + p.stderr


def main():
    arch = sys.argv[1] if len(sys.argv) > 1 else os.environ.get("LEANDROS_TEST_ARCH", "aarch64")
    run_id = os.environ.get("LEANDROS_RUN_ID", "x")
    img = os.path.join(REPO, f"usbflush-{run_id}.img")
    with open(img, "wb") as f:
        f.write(bytes(32 * MIB))
    env = dict(os.environ)
    env["LEANDROS_QEMU_EXTRA"] = (
        "-device qemu-xhci,id=xhs "
        f"-drive if=none,id=st,format=raw,file={img} -device usb-storage,bus=xhs.0,drive=st,id=usbst")
    fails = []
    try:
        drv("stop", timeout=60)
        rc, out = drv("start", arch, timeout=300, env=env)
        if rc != 0:
            print("FAIL: boot\n" + out[-600:]); return 1
        rc, out = drv("login", "root", "root", "240", timeout=400, env=env)
        if rc != 0:
            print("FAIL: login\n" + out[-600:]); return 1
        _, out = drv("run", "dmesg | grep 'USB-MSC' | grep -v 'command line' | grep -c 'byte sectors, FUA'", "30", timeout=60)
        if "1" not in out.split():
            fails.append("no FUA advertised: " + out.strip()[-120:])
        _, out = drv("run", "yes A | head -c 1048576 | dd of=/dev/sda bs=64k seek=32 conv=fsync 2>&1; sync; echo DDDONE", "90", timeout=150)
        if "DDDONE" not in out:
            fails.append("dd conv=fsync failed: " + out.strip()[-160:])
        _, out = drv("run", "dmesg | grep -v 'command line' | grep -E 'USB-MSC.*(write|flush) failed' | head -3; echo SCANDONE", "30", timeout=60)
        if "failed" in out.replace("SCANDONE", ""):
            fails.append("driver reported I/O failure: " + out.strip()[-160:])
    finally:
        try: drv("stop", timeout=60)
        except subprocess.TimeoutExpired: pass
    try:
        with open(img, "rb") as f:
            f.seek(32 * 64 * 1024)
            got = f.read(MIB)
        if got != b"A\n" * (MIB // 2):
            fails.append("pattern not in the host image after stop")
    finally:
        try: os.unlink(img)
        except OSError: pass
    for m in fails:
        print("FAIL: " + m)
    print("PASS usbflush" if not fails else "FAIL usbflush")
    return 1 if fails else 0


if __name__ == "__main__":
    sys.exit(main())
