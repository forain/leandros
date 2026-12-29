#!/usr/bin/env python3
"""ktest=irqpanic (lane irqleft): a panic raised from an hrtimer IRQ callback reaches the console.

Boots a clone of the Limine image with `ktest=irqpanic lockdep=strict`; the kernel panics from IRQ context 60 s
after boot. Requires the panic text on the serial log, and no lockdep finding before it (the framebuffer panic path
must not block on KERNEL_FB / VIRTIO_GPU, and a strict lockdep boot stays clean). Opt-in suite.
Usage: LEANDROS_RUN_ID=<lane> python3 irqpanictest.py [aarch64|x86_64]
"""
import os, shutil, subprocess, sys, tempfile, time

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
import imgclone, kmodkapitest
import driver
from kmodkapitest import drv, REPO

PANIC = "ktest irqpanic: panic from IRQ context"


def main():
    arch = sys.argv[1] if len(sys.argv) > 1 else os.environ.get("LEANDROS_TEST_ARCH", "aarch64")
    caller = os.environ.get("LEANDROS_RUN_ID", "")
    tmp = tempfile.mkdtemp(prefix="irqpanic-")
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
        r = subprocess.run([os.path.join(REPO, "scripts/set-image-cmdline.sh"), img, "ktest=irqpanic lockdep=strict"], capture_output=True, text=True, errors="replace")
        check("cmdline set", r.returncode == 0, r.stdout + r.stderr)
        rid = f"{caller}-irqpanic" if caller else "irqpanic"
        env.update({"LEANDROS_RUN_ID": rid, "LEANDROS_DISK_IMAGE": img, "LEANDROS_ROOT_IMAGE": root})
        rc, out = drv("start", arch, timeout=400, env=env)
        check("boot", rc == 0, out[-200:])
        log = ""
        end = time.time() + 300
        while time.time() < end:
            try:
                with open(f"/tmp/leandros-{rid}-serial-full.log", "rb") as f:
                    log = f.read().decode("latin1")
            except OSError:
                pass
            if driver.full_log_has(log, PANIC):
                break
            time.sleep(5)
        check("panic text on serial", driver.full_log_has(log, PANIC), log[-200:])
        pre = driver.full_log_pieces(log, PANIC)[0]
        bad = [l for l in pre.splitlines() if driver.full_log_has(l, "[LOCKDEP") and not driver.full_log_has(l, "on (") and not driver.full_log_has(l, "SELFTEST")]
        check("no lockdep finding before the panic", not bad, "; ".join(bad[:2]))
        check("lockdep strict was on", driver.full_log_has(log, "[LOCKDEP] on (strict)"))
    finally:
        try: drv("stop", timeout=60, env=env)
        except Exception: pass
        shutil.rmtree(tmp, ignore_errors=True)
    print(f"ktest irqpanic {arch}: {'PASS' if not fails else 'FAIL ' + ', '.join(fails)}")
    return 1 if fails else 0


if __name__ == "__main__":
    sys.exit(main())
