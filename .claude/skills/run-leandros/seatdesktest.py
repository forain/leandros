#!/usr/bin/env python3
"""seatdesktest.py <arch> [out]: the COSMIC desktop with a seat process, `seat=1 greeter=user`.

`leandros-sysbus seat-test` asks the seat process with a client of its own. Here the greeter's and the desktop's own
compositor get their devices from it. Boots --virgl from an image whose kernel command line has both options
(virglsessiontest.py seatdesk makes it), and uses the keyboard as a person does:

  greeter     cosmic-comp runs as the greeter's account, a seat process of root serves it, no compositor is root's
  login       the password typed at the greeter, whose keyboard came from the seat process, starts the desktop
  keyboard    a command typed into cosmic-term arrives
  brokered    another program of the same session, started in that terminal, may not open the keyboard
  switch      what is typed on another terminal does not reach the desktop, and after the return the desktop has its
              keyboard again
  survives    the compositor and its seat process are the same ones as before the switch
  logout      the greeter comes back without root, and the desktop's seat process is gone

Exit 0 iff every step passes.
"""
import os
import re
import subprocess
import sys
import time

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
os.environ.setdefault("LEANDROS_QEMU_MEM", "8G")
import driver  # noqa: E402

STEPS = ("greeter", "login", "keyboard", "brokered", "switch", "survives", "logout")
KEYS = {" ": "spc", "/": "slash", ".": "dot", "-": "minus", ">": "shift-dot"}
SEAT = "leandros-seat"
VERDICT = {}


def parse(text):
    """{(name, uid, pid)} of the PROC lines in `text`."""
    return {(n, int(u), int(p)) for n, u, p in re.findall(r"^PROC (\S+) (\d+) (\d+)\s*$", text, re.M)}


def pids(ps, name, uid):
    return {p for n, u, p in ps if n == name and u == uid}


def at_greeter(ps, account):
    """The greeter's compositor runs as `account`, with a seat process, and no compositor as root."""
    return bool(pids(ps, "cosmic-comp", account) and pids(ps, SEAT, 0) and any(n.startswith("cosmic-greeter") for n, _, _ in ps)
                and not pids(ps, "cosmic-comp", 0))


def on_desktop(ps, uid):
    return bool(pids(ps, "cosmic-comp", uid) and pids(ps, "cosmic-panel", uid) and pids(ps, SEAT, 0))


def step(name, ok, detail=""):
    VERDICT[name] = bool(ok)
    print(f"seatdesk_{name}: {'PASS' if ok else 'FAIL'} {detail}".rstrip(), flush=True)
    return ok


def main(arch, out):
    scale = driver.wait_scale(arch)
    ser = None

    def drv(*a, t=900):
        r = subprocess.run([sys.executable, os.path.join(HERE, "driver.py"), *a], capture_output=True, text=True, errors="replace", timeout=t)
        if r.returncode:
            print(f"driver {a[0]}: rc {r.returncode} {(r.stdout + r.stderr)[-300:]}", flush=True)
        return r.returncode

    def sh(c, t=60):
        return driver.serial_run(c, timeout=t * scale, arch=arch, ser=ser)["output"]

    def key(k):
        driver._monitor_send(f"sendkey {k}")
        time.sleep(0.25)

    def typ(s):
        for ch in s:
            key(f"shift-{ch.lower()}" if ch.isupper() else KEYS.get(ch, ch))
        key("ret")

    def procs():
        return parse(sh("for p in /proc/[0-9]*; do read -r c < $p/comm; case $c in cosmic-*|leandros-seat) while read -r k v r; do "
                        "[ \"$k\" = Uid: ] && echo \"PROC $c $v ${p#/proc/}\"; done < $p/status;; esac; done 2>/dev/null", 90))

    def wait(pred, secs):
        end = time.time() + secs * scale
        while True:
            ps = procs()
            if pred(ps) or time.time() > end:
                return ps
            ser.pump(4)

    def text_of(path, secs=60):
        """The file a command typed on the desktop writes."""
        end = time.time() + secs * scale
        while True:
            t = "\n".join(l for l in sh(f"cat {path} 2>/dev/null", 30).splitlines() if not re.match(r"\s*\[\s*\d+\.\d+\]", l)).strip()
            if t or time.time() > end:
                return t
            ser.pump(2)

    def run():
        m = re.search(r"^cosmic-greeter:[^:]*:(\d+):", sh("cat /etc/passwd"), re.M)
        if not m:
            step("greeter", False, "the image has no account for it")
            return
        greeter = int(m[1])
        ps = wait(lambda p: at_greeter(p, greeter), 240)
        if not step("greeter", greeter != 0 and at_greeter(ps, greeter), str(sorted(ps))):
            return
        ser.pump(5 * scale)
        typ("leandro")
        ps = wait(lambda p: on_desktop(p, 1000), 240)
        if not step("login", on_desktop(ps, 1000), str(sorted(ps))):
            return
        before = (pids(ps, "cosmic-comp", 1000), pids(ps, SEAT, 0))
        ser.pump(8 * scale)
        key("meta_l-t")
        wait(lambda p: pids(p, "cosmic-term", 1000), 90)
        ser.pump(6 * scale)
        typ("echo here > /tmp/seatdesk-1")
        got = text_of("/tmp/seatdesk-1")
        if not step("keyboard", got == "here", got):
            return
        typ("/bin/vttest kbd > /tmp/seatdesk-2")
        got = text_of("/tmp/seatdesk-2")
        step("brokered", got == "vttest kbd: 13", got)
        away = sh("/bin/vttest chvt 2; echo CHVT $?")
        ser.pump(3 * scale)
        typ("echo leak > /tmp/seatdesk-leak")  # the name at the login of that terminal
        ser.pump(3 * scale)
        back = sh("/bin/vttest chvt 1; echo CHVT $?")
        ser.pump(5 * scale)
        typ("echo again > /tmp/seatdesk-3")
        got = text_of("/tmp/seatdesk-3")
        leak = "LEAK" in sh("[ -e /tmp/seatdesk-leak ] && echo LE''AK")
        step("switch", "CHVT 0" in away and "CHVT 0" in back and got == "again" and not leak, f"{got} leak={leak}")
        ps = procs()
        after = (pids(ps, "cosmic-comp", 1000), pids(ps, SEAT, 0))
        step("survives", before == after, f"{before} {after}")
        for p in pids(ps, "cosmic-session", 1000):
            sh(f"kill -TERM {p}")
        ps = wait(lambda p: at_greeter(p, greeter) and not pids(p, "cosmic-comp", 1000) and not before[1] & pids(p, SEAT, 0), 180)
        step("logout", at_greeter(ps, greeter) and not pids(ps, "cosmic-comp", 1000) and not before[1] & pids(ps, SEAT, 0), str(sorted(ps)))

    if drv("start", arch, "--virgl") != 0:
        return 1
    try:
        if drv("login", "root", "root", str(int(120 * scale)), t=1200) != 0:
            return 1
        ser = driver._Serial()
        if step("options", {"seat=1", "greeter=user"} <= set(sh("cat /proc/cmdline").split())):
            run()
        if not (set(STEPS) <= set(VERDICT) and all(VERDICT.values())):
            print("--- greetd.log\n" + sh("tail -n 60 /var/log/greetd.log")[-6000:], flush=True)
            drv("screenshot", os.path.join(out, "failed.ppm"), t=120)
    finally:
        if ser is not None:
            ser.close()
        drv("stop", t=120)
    ok = set(STEPS) <= set(VERDICT) and all(VERDICT.values())
    print("seatdesk", "PASS" if ok else "FAIL")
    return 0 if ok else 1


if __name__ == "__main__":
    sys.exit(main(sys.argv[1], sys.argv[2] if len(sys.argv) > 2 else "/tmp"))
