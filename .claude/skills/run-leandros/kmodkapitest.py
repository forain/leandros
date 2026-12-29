#!/usr/bin/env python3
"""ktest=kmodkapi on both arches (lane kapifix, 2026-11-29).

The module-API self test (kernel/src/ktest.rs t_kmodkapi: the kapi_* exports, registry records, gates) runs in the
kernel when `ktest=kmodkapi` is on the command line. This boots a clone of the Limine image with that knob and
requires `[KTEST] {KT} PASS` in the console log, no `[KTEST] ... FAIL` line and no `[WDOG]` report but
of a CPU that the host did not run (hostpause.py).
Suite `runtests.py <arch> kmodkapi --suite kmodkapi`, and part of the default run.
Usage: LEANDROS_RUN_ID=<lane> python3 kmodkapitest.py [aarch64|x86_64]
"""
import os, re, shutil, subprocess, sys, tempfile, time

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
import driver
import hostpause
import imgclone
REPO = os.environ.get("REPO", os.path.abspath(os.path.join(HERE, "../../..")))
DRV = [sys.executable, os.path.join(HERE, "driver.py")]


KT = os.environ.get("KTEST_NAME", "kmodkapi")
# KTEST_EXPECT=<regex>: a deliberately fatal ktest; success = the regex shows in the console log (no PASS line, no [WDOG]).
EXPECT = os.environ.get("KTEST_EXPECT", "")
# KTEST_SHELL_MAY_DIE=1: the ktest uses up the memory during the boot, which can kill the login shell; its PASS line then counts as booted.
SHELL_MAY_DIE = os.environ.get("KTEST_SHELL_MAY_DIE") == "1"


def drv(*args, timeout=200, env=None):
    p = subprocess.run(DRV + list(args), capture_output=True, text=True, errors="replace", timeout=timeout, env=env, cwd=REPO)
    return p.returncode, p.stdout + p.stderr


def serial_log(env):
    """QEMU's own serial file, which is complete (the driver's accumulated log lags/loses lines); None without one."""
    try:
        with open(f"/tmp/leandros-{env['LEANDROS_RUN_ID']}-serial-full.log", "rb") as f:
            return f.read().decode("latin1")
    except OSError:
        return None


def main():
    arch = next((a for a in sys.argv[1:] if a in ("x86_64", "aarch64")), None) or os.environ.get("LEANDROS_TEST_ARCH", "aarch64")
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
        line = f"ktest={KT} " + os.environ.get("KTEST_CMDLINE", "")
        # So that the report of a silent CPU says whether the host ran it; x86_64 has the NMI for that.
        if arch == "aarch64" and "sched.tickcyc" not in line: line += " sched.tickcyc=1"
        r = subprocess.run([os.path.join(REPO, "scripts/set-image-cmdline.sh"), img, line.strip()], capture_output=True, text=True, errors="replace")
        check("cmdline set", r.returncode == 0, r.stdout + r.stderr)
        env.update({"LEANDROS_RUN_ID": f"{caller}-{KT}" if caller else KT,
                    "LEANDROS_DISK_IMAGE": img, "LEANDROS_ROOT_IMAGE": root})
        try: os.unlink(f"/tmp/leandros-{env['LEANDROS_RUN_ID']}-serial-full.log")  # only this boot's report counts
        except OSError: pass
        rc, out = drv("start", arch, timeout=400, env=env)
        # The ktest runs beside the boot. A fatal one may end the kernel before the shell prompt that `start` waits for.
        ended = rc != 0 and bool(EXPECT) and re.search(EXPECT, serial_log(env) or "") is not None
        if ended: print("the expected report came before the shell prompt")
        if rc != 0 and SHELL_MAY_DIE and f"[KTEST] {KT} PASS" in (serial_log(env) or ""):
            ended = True
            print("no shell prompt: the ktest used up the memory during the boot, and passed")
        check("boot", rc == 0 or ended, out[-200:])
        log = ""
        end = time.time() + 240
        while time.time() < end:
            _, log = drv("log", timeout=60, env=env)
            log = serial_log(env) or log
            if EXPECT and re.search(EXPECT, log):
                break
            faults, silent, _ = hostpause.wdog(log)
            # A CPU that is silent still may be one that the host paused: its next tick tells.
            if faults or (not silent and driver.full_log_find(log, f"[KTEST] {KT} PASS", f"[KTEST] {KT} FAIL")):
                break
            time.sleep(5)
        else:
            # No verdict: slow, hung, or a line that never came out? The name ends in .log and holds the run id,
            # so that runtests keeps the file with the evidence.
            state = f"/tmp/leandros-{env['LEANDROS_RUN_ID']}-state.log"
            _, out = drv("state", state, timeout=120, env=env)
            last = [l for l in log.splitlines() if "KTEST" in l][-4:]
            print(f"no verdict within 240 s; guest state in {state}\n{out.strip()}\nlast [KTEST] lines: {last}")
        if EXPECT:
            m = re.search(EXPECT, log)
            check(f"{KT}: expected report /{EXPECT}/", m is not None, log[-300:])
            # The report ends the CPU's work for good; two seconds later the watchdog rightly says so, and a slow poll reads that too.
            faults, silent, pauses = hostpause.wdog(log[:m.start()] if m else log)
            check("no [WDOG] tick warning before the report", not faults + silent, "; ".join(faults + silent)[:400])
            for p in pauses: print(f"the host paused a CPU: {p[:300]}")
            print(f"ktest {KT} {arch}: {'PASS' if not fails else 'FAIL ' + ', '.join(fails)}")
            return 1 if fails else 0
        for l in log.splitlines():  # a part that could not run here
            if re.search(r"\[KTEST\] \S+: SKIP ", l): print(l.strip()[:300])
        fails_in_log = [l for l in log.splitlines() if re.search(r"\[KTEST\] \S+(: | )FAIL( |$)", l)]
        check(f"{KT} PASS line", driver.full_log_find(log, f"[KTEST] {KT} PASS") is not None, "; ".join(fails_in_log[:3]) or log[-200:])
        check("no failed check", not fails_in_log, "; ".join(fails_in_log[:3]))
        faults, silent, pauses = hostpause.wdog(log)
        check("no [WDOG] tick warning during the test", not faults + silent, "; ".join(faults + silent)[:400])
        for p in pauses: print(f"the host paused a CPU: {p[:300]}")
    finally:
        try: drv("stop", timeout=60, env=env)
        except Exception: pass
        shutil.rmtree(tmp, ignore_errors=True)
    print(f"ktest {KT} {arch}: {'PASS' if not fails else 'FAIL ' + ', '.join(fails)}")
    return 1 if fails else 0


if __name__ == "__main__":
    sys.exit(main())
