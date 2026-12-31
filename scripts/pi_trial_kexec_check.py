#!/usr/bin/env python3
"""Hardware check: a kexec out of a Pi 5 tryboot trial must not affect the next boot.

A person first puts a current kernel into the Pi's trial (`remote.py pi-deploy`, `pi-promote`, `pi-card stage`,
`pi-card try`) without committing it. Then, with LEANDROS_REMOTE=pi:<address>:

    python3 scripts/pi_trial_kexec_check.py [--wait SECONDS]

It kexecs into the good slot, waits past the trial's 900 s deadline, reboots with `reboot 1` and looks at what
booted. It does not write the card. Exit 0 PASS, 1 FAIL, 3 no verdict (the Pi was not in the state the check needs).
`--wait` below 1000 proves nothing about the deadline and is for trying the script only.
"""
import argparse
import os
import sys
import time

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))

PASS, FAIL, NOVERDICT = 0, 1, 3
STATE_CMD = "cat /proc/tryboot"
# The command line holds the Wi-Fi password: only counts leave the Pi.
MARKER_CMD = "grep -cw leandros.tryboot=1 /proc/cmdline; true"
ARMED_CMD = "dmesg | grep -c 'deadline armed'; true"
FIRMWARE_CMD = "dmesg | grep -F '[pifw] firmware boot:' | tail -n 1; true"
UPTIME_CMD = "cat /proc/uptime"


def state_of(text):
    """The fields of /proc/tryboot."""
    return dict(f.split("=", 1) for f in text.split() if "=" in f)


def run(pi, wait, say=print, sleep=time.sleep):
    """`pi` answers out(cmd) -> text, has_good() -> bool, kexec_good() -> bool and reboot1() -> bool."""
    failed = []

    def check(name, ok, seen):
        say(f"  {'ok  ' if ok else 'FAIL'} {name} ({seen})")
        if not ok:
            failed.append(name)

    def num(cmd):
        return int(pi.out(cmd).split()[0])

    st = state_of(pi.out(STATE_CMD))
    if st.get("state") != "armed" or num(MARKER_CMD) == 0:
        say("NO VERDICT: this is not an armed trial boot. Run `pi-card stage` and `pi-card try`, do not commit.")
        return NOVERDICT
    if int(st.get("left_s", 0)) < 180:
        say("NO VERDICT: less than 3 minutes of the trial's deadline are left. Run `pi-card try` again.")
        return NOVERDICT
    if not pi.has_good():
        say("NO VERDICT: the root has no good slot (`pi-deploy`, then `pi-promote`).")
        return NOVERDICT
    say(f"trial boot: {pi.out(FIRMWARE_CMD).strip() or 'no firmware line'}")

    say("kexec into the good slot")
    if not pi.kexec_good():
        say("NO VERDICT: the kexec did not come back. Power-cycle the Pi.")
        return NOVERDICT
    check("the kexec'd kernel has no trial marker", num(MARKER_CMD) == 0, "count of leandros.tryboot=1")
    check("it armed no deadline", num(ARMED_CMD) == 0 and state_of(pi.out(STATE_CMD)).get("state") == "off",
          pi.out(STATE_CMD).strip())

    say(f"waiting {wait} s, past the trial's deadline")
    start = float(pi.out(UPTIME_CMD).split()[0])
    sleep(wait)
    up = float(pi.out(UPTIME_CMD).split()[0])
    check("no reset while waiting", up >= start + wait - 5, f"uptime {start:.0f} s, now {up:.0f} s")

    say("reboot 1: the card's committed kernel should boot, not the trial")
    if not pi.reboot1():
        check("LeandrOS answers after `reboot 1`", False, "nothing answered; see whether Raspberry Pi OS came up")
        return FAIL
    line = pi.out(FIRMWARE_CMD).strip()
    state = state_of(pi.out(STATE_CMD)).get("state")
    check("the next boot is no trial", num(MARKER_CMD) == 0 and state == "off", f"state={state}; {line or 'no firmware line'}")
    if "tryboot=" in line:
        check("the firmware saw no tryboot flag", "tryboot=0" in line.split(), line)
    else:
        say("  (the card's committed kernel is too old to print the firmware line)")
    say("RESULT: " + ("FAIL: " + ", ".join(failed) if failed else f"PASS (kernel now: {pi.out('uname -v').strip()})"))
    return FAIL if failed else PASS


class Pi:
    def __init__(self, timeout):
        import remote
        self.r, self.timeout = remote, timeout
        spec = os.environ.get("LEANDROS_REMOTE", "")
        if not spec.startswith("pi"):
            remote.die("set LEANDROS_REMOTE=pi:<address>")
        self.t = remote.Target(spec)

    def out(self, cmd):
        return self.t.out(cmd, timeout=60)

    def has_good(self):
        return self.t.run("test -s /boot/pi/good/kernel && test -s /boot/pi/good/initrd", check=False).returncode == 0

    def kexec_good(self):
        return self.r.pi_kexec(self.t, "good", None, self.timeout)

    def reboot1(self):
        self.t.run("echo remdbg > /tmp/.remdbg-alive && sync", check=False, timeout=60)
        self.t.run("/bin/reboot 1", check=False, timeout=30, master=False)
        self.t.close_master()
        end = time.time() + self.timeout
        while time.time() < end:
            r = self.r.probe(self.t, "test -e /tmp/.remdbg-alive")
            if r is not None and r != 0:  # answers, and /tmp is new
                return True
            time.sleep(3)
        return False


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--wait", type=int, default=1200)
    ap.add_argument("--timeout", type=int, default=240, help="for the Pi to come back")
    a = ap.parse_args()
    sys.exit(run(Pi(a.timeout), a.wait))


if __name__ == "__main__":
    main()
