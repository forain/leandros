#!/usr/bin/env python3
"""bigmaptest.py -- `memtest bigmap` in a 768M guest of its own.

The regress guest has 4G: memtest cannot fragment all of that, so its private tmpfs maps get one contiguous block
there and the per-page copy stays untested. In this guest every map must take the per-page path (memtest checks the
count) and a map that cannot fit must be refused before it takes memory.
Usage: LEANDROS_RUN_ID=<lane> python3 bigmaptest.py [aarch64|x86_64]
"""
import os
import subprocess
import sys

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
os.environ["LEANDROS_QEMU_MEM"] = "768M"
import driver  # noqa: E402

DRV = [sys.executable, os.path.join(HERE, "driver.py")]


def drv(*a, timeout=400):
    p = subprocess.run(DRV + list(a), capture_output=True, text=True, errors="replace", timeout=timeout, cwd=driver.REPO_ROOT)
    return p.returncode, p.stdout + p.stderr


def main():
    arch = sys.argv[1] if len(sys.argv) > 1 else os.environ.get("LEANDROS_TEST_ARCH", "aarch64")
    scale = driver.wait_scale(arch)
    drv("stop", timeout=120)
    try:
        for step in (("start", arch), ("login", "root", "root", str(int(60 * scale)))):
            rc, out = drv(*step, timeout=900)
            if rc != 0:
                print(f"FAIL: {step[0]}\n{out[-800:]}")
                try:
                    with open(driver.SERIAL_FULL_LOG, "rb") as f:
                        log = f.read().decode("utf-8", "replace")
                    print("serial: " + (log if len(log) < 5000 else log[:2000] + "\n[...]\n" + log[-3000:]))
                except OSError as e:
                    print(f"no serial log: {e}")
                return 1
        r = driver.serial_run("/bin/memtest bigmap", timeout=300 * scale, arch=arch)
        print(r["output"])
        ok = r["rc"] == 0 and all(n in r["output"] for n in (
            "private_tmpfs_per_page_path", "private_map_refused_early", "two_private_maps_at_once", "private_map_takes_stale_cache"))
        print("RESULT:", "PASS" if ok else f"FAIL (rc {r['rc']}, {r['status']})")
        return 0 if ok else 1
    finally:
        drv("stop", timeout=120)


if __name__ == "__main__":
    sys.exit(main())
