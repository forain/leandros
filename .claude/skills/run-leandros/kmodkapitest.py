#!/usr/bin/env python3
"""ktest=kmodkapi on both arches (lane kapifix, 2026-11-29).

The module-API self test (kernel/src/ktest.rs t_kmodkapi: the kapi_* exports, registry records, gates) runs in the
kernel when `ktest=kmodkapi` is on the command line. This boots a clone of the Limine image with that knob and
requires `[KTEST] kmodkapi PASS` in the console log, no `[KTEST] ... FAIL` line and no `[WDOG]` tick warning.
Opt-in suite (`runtests.py <arch> kmodkapi --suite kmodkapi`), not in the default run.
Usage: LEANDROS_RUN_ID=<lane> python3 kmodkapitest.py [aarch64|x86_64]
"""
import os, shutil, subprocess, sys, tempfile, time

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
import imgclone
REPO = os.environ.get("REPO", os.path.abspath(os.path.join(HERE, "../../..")))
DRV = [sys.executable, os.path.join(HERE, "driver.py")]


def drv(*args, timeout=200, env=None):
    p = subprocess.run(DRV + list(args), capture_output=True, text=True, timeout=timeout, env=env, cwd=REPO)
    return p.returncode, p.stdout + p.stderr


def main():
    arch = sys.argv[1] if len(sys.argv) > 1 else os.environ.get("LEANDROS_TEST_ARCH", "aarch64")
    caller = os.environ.get("LEANDROS_RUN_ID", "")
    tmp = tempfile.mkdtemp(prefix="kmodkapi-")
    img, root = os.path.join(tmp, "boot.img"), os.path.join(tmp, "root.img")
    fails = []

    def check(name, cond, detail=""):
        print(f"[{'PASS' if cond else 'FAIL'}] {name}" + (f" ({detail})" if detail and not cond else ""))
        if not cond:
            fails.append(name)

    env = dict(os.environ)
    try:
        for src, dst in ((os.path.join(REPO, f"leandros-limine-{arch}.img"), img),
                         (os.path.join(REPO, f"f2fs-data0-{arch}.img"), root)):
            if subprocess.run([*imgclone.CPC, src, dst], capture_output=True).returncode != 0:
                imgclone.clone_file(src, dst)
        r = subprocess.run([os.path.join(REPO, "scripts/set-image-cmdline.sh"), img, "ktest=kmodkapi"], capture_output=True, text=True)
        check("cmdline set", r.returncode == 0, r.stdout + r.stderr)
        env.update({"LEANDROS_RUN_ID": f"{caller}-kmodkapi" if caller else "kmodkapi",
                    "LEANDROS_DISK_IMAGE": img, "LEANDROS_ROOT_IMAGE": root})
        rc, out = drv("start", arch, timeout=400, env=env)
        check("boot", rc == 0, out[-200:])
        log = ""
        end = time.time() + 240
        while time.time() < end:
            _, log = drv("log", timeout=60, env=env)
            if "[KTEST] kmodkapi PASS" in log or "[KTEST] kmodkapi FAIL" in log or "[WDOG]" in log:
                break
            time.sleep(5)
        fails_in_log = [l for l in log.splitlines() if "[KTEST]" in l and "FAIL" in l]
        check("kmodkapi PASS line", "[KTEST] kmodkapi PASS" in log, "; ".join(fails_in_log[:3]) or log[-200:])
        check("no failed check", not fails_in_log, "; ".join(fails_in_log[:3]))
        check("no [WDOG] tick warning during the test", "[WDOG]" not in log)
    finally:
        try: drv("stop", timeout=60, env=env)
        except Exception: pass
        shutil.rmtree(tmp, ignore_errors=True)
    print(f"kmodkapitest {arch}: {'PASS' if not fails else 'FAIL ' + ', '.join(fails)}")
    return 1 if fails else 0


if __name__ == "__main__":
    sys.exit(main())
