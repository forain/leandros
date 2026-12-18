#!/usr/bin/env python3
"""f2fsogentest.py [aarch64|x86_64]

An open must not return another file that reused the looked-up inode number (lane f2fsogen).
Boots with `f2fs.opendelay_us=1500000` (every f2fs open parks 1.5 s between fscore's lookup and the locked
open) and runs `f2fstest ogen /home`: an unprivileged opener races unlink + sync + create of a private
0600 file that takes the freed nid. PASS = no leak (ESTALE, retried into ENOENT). Exit 0 iff it passes.
"""
import os
import shutil
import subprocess
import sys

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
os.environ.setdefault("LEANDROS_RUN_ID", "f2fsogen")
import driver  # noqa: E402

REPO = os.path.abspath(os.path.join(HERE, "..", "..", ".."))


def main():
    arch = sys.argv[1] if len(sys.argv) > 1 else os.environ.get("LEANDROS_TEST_ARCH", "x86_64")
    out = f"/tmp/f2fsogen-{arch}"
    os.makedirs(out, exist_ok=True)
    boot = os.path.join(out, f"boot-{arch}.img")
    shutil.copyfile(os.path.join(REPO, f"leandros-limine-{arch}.img"), boot)
    subprocess.run([os.path.join(REPO, "scripts", "set-image-cmdline.sh"), boot, "f2fs.opendelay_us=1500000"],
                   check=True, stdout=subprocess.DEVNULL)
    os.environ["LEANDROS_DISK_IMAGE"] = boot
    try:
        driver.cmd_start(arch)
        driver.cmd_login("root", "root", timeout=int(90 * driver.wait_scale(arch)))
        o = driver.serial_run("/bin/f2fstest ogen /home", timeout=int(300 * driver.wait_scale(arch)), arch=arch)["output"]
    finally:
        driver.cmd_stop()
        shutil.rmtree(out, ignore_errors=True)
    ok = "ogen: PASS" in o
    print("f2fsogentest:", "PASS" if ok else "FAIL\n" + "\n".join(l for l in o.splitlines() if "ogen" in l))
    return 0 if ok else 1


if __name__ == "__main__":
    sys.exit(main())
