#!/usr/bin/env python3
"""drop_caches really makes reads cold (lane colddrop, 2026-12-12).

Boots with the xfs `xs` fixture (tests/xfs, from $XFSIMG, default ~/xfsimg) as an extra virtio disk and runs
/bin/droptest f2fs (own files on the rw root) and /bin/droptest xfs (read-only mount of the fixture). A second boot with
mm.kshrink=1 runs /bin/droptest short; in the first one, without the option, nothing of it may run.
Usage: LEANDROS_RUN_ID=<lane> python3 droptest.py [aarch64|x86_64]
"""
import os, re, shutil, subprocess, sys

HERE = os.path.dirname(os.path.abspath(__file__))
REPO = os.path.abspath(os.path.join(HERE, "..", "..", ".."))
DRV = [sys.executable, os.path.join(HERE, "driver.py")]


def drv(*args, timeout=200, env=None):
    p = subprocess.run(DRV + list(args), capture_output=True, text=True, errors="replace", timeout=timeout, env=env, cwd=REPO)
    return p.returncode, p.stdout + p.stderr


def main():
    arch = sys.argv[1] if len(sys.argv) > 1 else os.environ.get("LEANDROS_TEST_ARCH", "aarch64")
    rid = os.environ.get("LEANDROS_RUN_ID", "x")
    src = os.environ.get("XFSIMG", os.path.expanduser("~/xfsimg"))
    if not os.path.exists(f"{src}/xs.img"):
        print(f"FAIL droptest: {src}/xs.img is missing (tests/xfs/factory.sh makes it)")
        return 1
    tmp = os.path.join(REPO, f"droptest-{rid}")
    os.makedirs(tmp, exist_ok=True)
    ok = True
    try:
        subprocess.run(["cp", "--sparse=always", f"{src}/xs.img", f"{tmp}/xs.img"], check=True)
        env = dict(os.environ)
        env["LEANDROS_QEMU_EXTRA"] = f"-drive if=none,id=xf0,format=raw,file={tmp}/xs.img -device virtio-blk-pci,drive=xf0,disable-legacy=on"
        rc, out = drv("start", arch, timeout=300, env=env)
        if rc != 0:
            print("FAIL: boot\n" + out[-800:]); return 1
        rc, out = drv("login", "root", "root", "180", timeout=400, env=env)
        if rc != 0:
            print("FAIL: login\n" + out[-800:]); return 1
        for fs in ("f2fs", "xfs"):
            rc, out = drv("run", f"/bin/droptest {fs}", "600", timeout=700)
            print(out.strip()[-2500:])
            good = f"droptest {fs}: PASS" in out
            print(f"{'PASS' if good else 'FAIL'} droptest {fs}")
            ok &= good
        rc, out = drv("run", "cat /proc/leandros_shrink /proc/vmstat; echo THREAD=$(cat /proc/[0-9]*/comm | grep -c kshrink)", "60", timeout=100)
        print(out.strip()[-800:])
        runs = re.search(r"drop_pagecache \d+ drop_slab \d+ pressure (\d+)", out)
        good = runs is not None and runs[1] == "0" and "THREAD=0" in out
        print(f"{'PASS' if good else 'FAIL'} droptest off by default" + ("" if good else f" [{out.strip()[-200:]}]"))
        ok &= good
        drv("stop", timeout=60)
        img = f"{tmp}/boot.img"
        shutil.copyfile(os.path.join(REPO, f"leandros-limine-{arch}.img"), img)
        subprocess.run([os.path.join(REPO, "scripts", "set-image-cmdline.sh"), img, "mm.kshrink=1"], check=True, stdout=subprocess.DEVNULL)
        env["LEANDROS_DISK_IMAGE"] = img
        rc, out = drv("start", arch, timeout=300, env=env)
        if rc != 0:
            print("FAIL: boot\n" + out[-800:]); return 1
        rc, out = drv("login", "root", "root", "180", timeout=400, env=env)
        if rc != 0:
            print("FAIL: login\n" + out[-800:]); return 1
        rc, out = drv("run", "/bin/droptest short", "600", timeout=700)
        print(out.strip()[-1500:])
        good = "droptest short: PASS" in out
        print(f"{'PASS' if good else 'FAIL'} droptest short")
        ok &= good
    finally:
        try: drv("stop", timeout=60)
        except subprocess.TimeoutExpired: pass
        shutil.rmtree(tmp, ignore_errors=True)
    print("PASS droptest" if ok else "FAIL droptest")
    return 0 if ok else 1


if __name__ == "__main__":
    sys.exit(main())
