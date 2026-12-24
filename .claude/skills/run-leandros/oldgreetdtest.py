#!/usr/bin/env python3
"""oldgreetdtest.py -- a new kernel, login and sshd with a greetd that knows no login ids.

Such a greetd neither writes /proc/self/loginuid nor holds its session's terminal in
graphics mode. Its user's session must keep the input devices it has open, and be able to
open them again, when somebody logs in over ssh; the ssh login itself gets none.

The VM must be running (same LEANDROS_RUN_ID) without a greeter, and nothing before may have
begun a graphical session, /bin/vttest included: the kernel changes its rule then. The old
greetd is the image's own with the two path names replaced by ones that do not exist, with
ripgrep and dd: the image has no sed. Its
session is `vttest kbdhold` in place of a compositor, so no GPU is needed.
Prints `oldgreetd_<step>: PASS|FAIL`; exit 0 iff all passed.
"""
import os
import re
import sys
import tempfile
import time

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
import driver  # noqa: E402
import hostclean  # noqa: E402
from sshsmoke import Ssh, target  # noqa: E402

D = "/tmp/oldgreetd"
CONF = f"""[terminal]
vt = "none"
switch = false
[general]
source_profile = false
runfile = "{D}/run"
[default_session]
command = "/bin/sleep 86400"
user = "root"
[initial_session]
command = "/bin/vttest kbdhold {D}/state/kbd"
user = "leandro"
"""
# Shell: what follows runs for each session process, as /proc/<pid> in $p.
EACH = ("for p in /proc/[0-9]*; do [ \"$(tr '\\0' ' ' < $p/cmdline 2>/dev/null | cut -d' ' -f1,2)\" = "
        "'/bin/vttest kbdhold' ] && ")
# Shell: the pids of what the test started: greetd with its workers, and both sessions.
OURS = ("for p in /proc/[0-9]*; do echo \"${p#/proc/} $(readlink $p/exe 2>/dev/null) $(tr '\\0' ' ' < $p/cmdline 2>/dev/null)\"; done "
        f"| /usr/bin/rg -N '^[0-9]+ ({D}/greetd|[^ ]* (/bin/vttest kbdhold|/bin/sleep 86400) )' | cut -d' ' -f1")
FAILS = []


def step(name, ok, detail=""):
    if not ok:
        FAILS.append(name)
    print(f"oldgreetd_{name}: {'PASS' if ok else 'FAIL'} {detail}".rstrip(), flush=True)
    return ok


def serial(cmd, timeout=60):
    return driver.serial_run(cmd, timeout=timeout)["output"] or ""


def places(name, path):
    """Shell: the offset of each `name` in the program `path`."""
    return f"/usr/bin/rg -a -o -b -N -F {name} {path} | cut -d: -f1"


def state():
    """The last whole line the session wrote: {n, first, revoked, again}, or {}."""
    m = re.findall(r"n=(\d+) first=(-?\d+) revoked=(-?\d+) again=(-?\d+)", serial(f"tail -n 2 {D}/state/kbd"))
    return dict(zip(("n", "first", "revoked", "again"), map(int, m[-1]))) if m else {}


def works(s):
    return bool(s) and (s["first"], s["revoked"], s["again"]) == (0, 0, 0)


def later(than, secs=120):
    """The state some rounds after round `than`. It may take long: on a slow disk of the host one read of greetd's program took 6 s."""
    end = time.time() + secs
    s = state()
    while time.time() < end and s.get("n", 0) < than + 3:
        time.sleep(1)
        s = state()
    return s if s.get("n", 0) >= than + 3 else {}


def run():
    out = serial(f"rm -rf {D}; mkdir -p {D}/state; chmod 777 {D}/state; "
                 f"cp /bin/greetd {D}/greetd; chmod 755 {D}/greetd; echo SIZES $(wc -c < /bin/greetd) $(wc -c < {D}/greetd)")
    m = re.search(r"SIZES (\d+) (\d+)", out)
    if not step("made", bool(m) and m[1] == m[2] != "0", m[0] if m else out[-200:]):
        return
    # The name, and which of its bytes becomes an x.
    for name, at in (("self/loginuid", 12), ("dev/tty", 5)):
        out = serial(f"n=0; for o in $({places(name, '/bin/greetd')}); do printf x | dd of={D}/greetd bs=1 seek=$((o + {at})) "
                     f"conv=notrunc 2> {D}/dd || cat {D}/dd; n=$((n + 1)); done; "
                     f"echo CHANGED $n LEFT $({places(name, f'{D}/greetd')} | wc -l) SIZE $(wc -c < {D}/greetd)", 120)
        c = re.search(r"CHANGED (\d+) LEFT +(\d+) SIZE +(\d+)", out)
        if not step(f"without_{name.split('/')[1]}", bool(c) and c[1] != "0" and c[2] == "0" and c[3] == m[1], c[0] if c else out[-300:]):
            return
    for line in CONF.splitlines():
        serial(f"echo '{line}' >> {D}/conf")
    serial(f"/bin/vttest nologin {D}/pid {D}/greetd -s {D}/sock -c {D}/conf < /dev/null > {D}/log 2>&1")
    t = time.time()
    s = later(0)
    if not step("session_has_keyboard", works(s), f"{s} after {time.time() - t:.0f} s"):
        return
    ids = re.findall(r"^ID (\d+) (\d+)", serial(EACH + "echo ID $(cat $p/loginuid) $(cat $p/sessionid); done"), re.M)
    step("session_has_no_login_id", bool(ids) and all(i == ("4294967295",) * 2 for i in ids), str(ids))

    tmp = tempfile.mkdtemp(prefix="oldgreetd-")
    hostclean.track(tmp)
    ssh = Ssh(*target(), tmp)
    rc, got, err = ssh.run("leandro", "cat /proc/self/sessionid; echo; /bin/vttest kbd", password="leandro")
    m = re.search(r"^(\d+)\s+vttest kbd: (\d+)", got)
    step("ssh_login_has_id", rc == 0 and bool(m) and m[1] != "4294967295", f"rc={rc} {got.split()} {err.strip()[-120:]}")
    step("ssh_login_gets_no_keyboard", bool(m) and m[2] == "13", m[2] if m else "")
    s2 = later(s["n"] + 3)
    step("session_keeps_keyboard", works(s2), str(s2))


def why():
    """What a failed run has to say: greetd's log, its processes with their terminal, session and login, and what the
    keyboard answers, to the session and to somebody of this login."""
    for what, cmd in (("log", f"tail -n 40 {D}/log"), ("session", f"tail -n 2 {D}/state/kbd"),
                      ("processes (pid, name, state, parent, group, sid, tty; login uid, session id)",
                       f"for p in $({OURS}); do echo $(cut -d' ' -f1-7 /proc/$p/stat) LOGIN $(cat /proc/$p/loginuid) $(cat /proc/$p/sessionid); done"),
                      ("keyboard", "ls -l /dev/input/event0; /bin/vttest kbd; cat /proc/self/sessionid"),
                      ("kernel", "dmesg | /usr/bin/rg -i 'evdev|input:|login' | tail -n 15")):
        print(f"--- {what}\n{serial(cmd).strip()[-3000:]}", flush=True)


def clean_up():
    """End what the test started, however far it came: greetd first, or it would begin its next session."""
    out = serial(f"[ -s {D}/pid ] && kill $(cat {D}/pid); for i in 1 2 3 4 5 6 7 8 9 10; do sleep 1; l=$({OURS}); "
                 f"[ -z \"$l\" ] && break; [ $i -gt 2 ] && kill -9 $l; done; echo LEFT $({OURS}) END; rm -rf {D}", 120)
    m = re.search(r"LEFT ([\d ]*)END", out)
    step("nothing_left", bool(m) and not m[1].strip(), m[0] if m else out[-200:])


def main():
    try:
        run()
    finally:
        if FAILS:
            why()
        clean_up()
    print("oldgreetd", "FAIL" if FAILS else "PASS")
    return 1 if FAILS else 0


if __name__ == "__main__":
    sys.exit(hostclean.run(main))
