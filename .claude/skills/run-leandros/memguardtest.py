#!/usr/bin/env python3
"""memguardtest.py -- init's memory guard and remote logins.

The VM must be running with sshd and the graphical login (greetd) up, same LEANDROS_RUN_ID. A
program that takes all memory is started over ssh as leandro:
  - the guard must kill exactly that program, not a system service and not the graphical login;
  - sshd and a second ssh login that is open meanwhile must survive.
A program that takes memory as fast as it can, five times: the kernel or the guard ends it, and nobody else goes with it.
Prints `memguard_<step>: PASS|FAIL` and a summary; exit 0 iff all passed.
"""
import os
import re
import sys
import tempfile
import threading
import time

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
import hostclean  # noqa: E402
from sshsmoke import Ssh, target  # noqa: E402
from straysweeptest import serial  # noqa: E402

RESULTS = []


def step(name, ok, detail=""):
    RESULTS.append((name, ok))
    print(f"memguard_{name}: {'PASS' if ok else 'FAIL'} {detail}".rstrip(), flush=True)
    return ok


def wait_for(cmd, pattern, seconds):
    end = time.time() + seconds
    while True:
        out = serial(cmd)[1]
        if re.search(pattern, out) or time.time() > end:
            return out
        time.sleep(3)


def main():
    host, port = target()
    tmp = tempfile.mkdtemp(prefix="memguard-")
    hostclean.track(tmp)
    ssh = Ssh(host, port, tmp)
    user, pw = "leandro", "leandro"
    dm = wait_for("cat /run/greetd-init.pid 2>/dev/null", r"^\d+$", 120)
    if not step("greetd_running", dm.isdigit(), f"pid={dm!r}"):
        return 1
    # -o: serial() leaves out lines that begin with "[", and these begin with "[init]".
    kills = "grep -ao 'MEMORY PRESSURE.*' /var/log/greetd.log"
    before = len(serial(kills)[1].splitlines())
    held = {}
    other = threading.Thread(target=lambda: held.update(r=ssh.run(user, "sleep 45; echo still-here", password=pw, timeout=300)))
    other.start()
    time.sleep(5)
    rc, out, err = ssh.run(user, "memtest hog 256 >/dev/null 2>&1 </dev/null; echo started", password=pw, timeout=120)
    step("hog_started", rc == 0 and "started" in out, f"rc={rc} err={err.strip()[-120:]!r}")
    new = []
    end = time.time() + 180
    while not new and time.time() < end:
        time.sleep(3)
        new = serial(kills)[1].splitlines()[before:]
    step("hog_is_the_victim", len(new) == 1 and "(memtest)" in new[0], f"{new}")
    other.join()
    rc, out, err = held.get("r", (None, "", ""))
    step("other_login_survives", rc == 0 and "still-here" in out, f"rc={rc} err={err.strip()[-120:]!r}")
    rc, out, err = ssh.run(user, "echo again", password=pw, timeout=120)
    step("sshd_answers", rc == 0 and "again" in out, f"rc={rc}")
    now = serial("cat /run/greetd-init.pid 2>/dev/null")[1]
    step("greetd_survives", now == dm, f"{dm} -> {now}")
    others = []
    for _ in range(5):
        before = len(serial(kills)[1].splitlines())
        rc, out, err = ssh.run(user, "/bin/oomtest hog 2>&1", password=pw, timeout=300)
        if "hog: PASS" not in out:
            others.append(f"hog: rc={rc} {out.strip()[-120:]!r}")
        time.sleep(5)  # the guard judges again two seconds after a kill
        others += [k for k in serial(kills)[1].splitlines()[before:] if "(oomtest)" not in k]
    step("fast_hog_goes_alone", not others, f"{others}")
    now = serial("cat /run/greetd-init.pid 2>/dev/null")[1]
    step("greetd_survives_fast_hog", now == dm, f"{dm} -> {now}")
    bad = [n for n, good in RESULTS if not good]
    print(f"MEMGUARD summary: {len(RESULTS) - len(bad)}/{len(RESULTS)} passed" + (f"; failed: {' '.join(bad)}" if bad else ""), flush=True)
    return 0 if not bad else 1


if __name__ == "__main__":
    sys.exit(hostclean.run(main))
