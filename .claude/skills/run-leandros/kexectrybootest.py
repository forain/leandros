#!/usr/bin/env python3
"""kexectrybootest.py -- a kexec'd kernel ignores an inherited tryboot trial marker (lane trybootkexec).

gen0 kexecs into gen1 with `leandros.tryboot=1 tryboot.deadline=20` on the command
line, as a running Pi trial kernel's inherited args would be. gen1 must log
"[tryboot] ignoring inherited trial marker (kexec boot)", report state=off in
/proc/tryboot, and stay up well past the 20 s deadline (no plain reset). gen1 then
loads gen2 with --reuse-cmdline: the userland kexec tool must drop the trial
marker and the deadline from the reused command line.
The VM ends in the kexec'd kernel: run alone (runtests kexectryboot).
"""
import os
import subprocess
import sys
import time

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
import driver  # noqa: E402

REPO = driver.REPO_ROOT
PUSH = [sys.executable, os.path.join(REPO, "scripts/pi-serial-push.py"), "--port", "unix:" + driver.SERIAL_SOCK]
ENV = dict(os.environ, LEANDROS_PI_SERIAL="unix:" + driver.SERIAL_SOCK, LEANDROS_PI_LOGIN="root:root")
KX = "/bin/kexec -l /boot/kexec --initrd=/boot/kexec-initrd"
IGN = "[tryboot] ignoring inherited trial marker (kexec boot)"


def guest(cmd, timeout=120):
    r = subprocess.run(PUSH + ["--timeout", str(timeout), "--cmd", cmd], capture_output=True, text=True, errors="replace", env=ENV)
    return r.returncode, r.stdout + r.stderr


def kexec_exec(extra):
    r = subprocess.run(PUSH + ["--timeout", "240", "--kexec-exec", extra], capture_output=True, text=True, errors="replace", env=ENV)
    return r.returncode


def log_from(mark):
    with open(driver.SERIAL_FULL_LOG, "rb") as f:
        f.seek(mark)
        return f.read().decode("latin-1")


def main():
    fails = []

    def check(name, ok, detail=""):
        print(f"  {'ok  ' if ok else 'FAIL'} {name} {detail}", flush=True)
        if not ok:
            fails.append(name)

    rc, out = guest(f"{KX} --reuse-cmdline --append='kexec.gen=1 leandros.tryboot=1 tryboot.deadline=20'")
    check("gen0 load", rc == 0, out.strip()[-80:])
    m = os.path.getsize(driver.SERIAL_FULL_LOG)
    check("gen0 -> gen1", kexec_exec("kexec.gen=1") == 0)
    _, cl = guest("cat /proc/cmdline")
    check("gen1 carries the trial marker", "leandros.tryboot=1" in cl and "tryboot.deadline=20" in cl)
    check("gen1 logs the ignore line", driver.full_log_has(log_from(m), IGN))
    _, st = guest("cat /proc/tryboot")
    check("gen1 /proc/tryboot state=off", "state=off" in st, st.strip()[-60:])
    time.sleep(40)
    rc, up = guest("echo ALIVE; cat /proc/tryboot; cat /proc/cmdline")
    lg = log_from(m)
    check("gen1 survives the 20 s deadline", rc == 0 and "ALIVE" in up and "kexec.gen=1" in up)
    check("no deadline expiry logged", not driver.full_log_has(lg, "[tryboot] deadline expired") and not driver.full_log_has(lg, "deadline armed"))
    rc, out = guest(f"{KX} --reuse-cmdline --append='kexec.gen=2'")
    check("gen1 load (reuse cmdline)", rc == 0, out.strip()[-80:])
    check("gen1 -> gen2", kexec_exec("kexec.gen=2") == 0)
    _, cl = guest("cat /proc/cmdline")
    check("gen2 cmdline has no trial marker or deadline",
          "kexec.gen=2" in cl and "leandros.tryboot" not in cl and "tryboot.deadline" not in cl, cl.strip()[-100:])
    print("RESULT:", "PASS" if not fails else "FAIL " + ", ".join(fails))
    return 1 if fails else 0


if __name__ == "__main__":
    sys.exit(main())
