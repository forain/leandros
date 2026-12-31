#!/usr/bin/env python3
"""lockscreentest.py <arch> <tag> [--gpu virgl|venus] [--scale X]

The lock screen of the COSMIC session, as a user meets it. Boots with a GPU,
logs leandro in at the greeter and checks, each as its own PASS/FAIL line:

  no_lock_at_login    the desktop is up, the lock screen program runs and nothing is locked
  super_escape        Super+Escape locks
  keys_blocked        Super+T on the lock screen starts no terminal
  wrong_password      a wrong password is refused and the session stays locked
  password_unlocks    the account's password unlocks
  menu_call           login1 Session.Lock, the call of the panel's Lock entry, locks
  crash_stays_locked  the lock screen is killed: a new one takes over, still locked; the password unlocks
  loginctl            `loginctl lock-session` locks
  sandbox_refused     `loginctl unlock-session` in a sandbox (bwrap) is refused and the session stays locked; outside it unlocks
  idle                with a screen-off time of 10 s, being idle locks
  typed_not_logged    neither the wrong password nor a line typed in a terminal is in the session log
  fprint_relay        net.reactivated.Fprint answers on the session bus (fprintd of the system bus)

A fingerprint is not tested: a virtual machine has no reader.

Every wait is for a condition. Output: $LOCKSESSION_OUT (default /tmp/lockscreen)/run-<tag>/:
photos of the locked screen, the session log.
"""
import json
import os
import re
import sys

os.environ.setdefault("LEANDROS_RUN_ID", "lockscreen")
os.environ.setdefault("LEANDROS_VNC_BASE", "5946")
os.environ.setdefault("DOOMSESSION_OUT", os.environ.get("LOCKSESSION_OUT", "/tmp/lockscreen"))
HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
import driver  # noqa: E402
import doomsession as ds  # noqa: E402  (key/typ/sh/wait_for helpers)

A = sys.argv
ARCH = A[1]
PASSWORD = "leandro"
WRONG = "notthepassword"
TYPED = "typedinaterminal"
PROOF = "/tmp/lockscreen-typed"
RUN = "/run/user/1000"
LOCKFILE = f"{RUN}/cosmic-greeter-c1.lock"
LOG = f"{RUN}/cosmic-session.log"
IDLE_CONF = "/home/leandro/.config/cosmic/com.system76.CosmicIdle/v1"
VERDICT = {}


def step(name, ok, detail=""):
    VERDICT[name] = bool(ok)
    print(f"lockscreen_{name}: {'PASS' if ok else 'FAIL'} {detail}".rstrip(), flush=True)
    return ok


def wait(name, pred, secs, every=2.0):
    return ds.wait_for(name, pred, secs * ds.SCALE, every=every)


def logged(text):
    """How many lines of the session log hold `text`. The mark keeps the echo of the command out of the answer."""
    m = re.search(r"^N=(\d+)\s*$", ds.sh(f"echo N=$(grep -a -c '{text}' {LOG})", 30), re.M)
    return int(m[1]) if m else 0


def locked_file():
    return re.search(r"^RC=0\s*$", ds.sh(f"[ -e {LOCKFILE} ]; echo RC=$?", 30), re.M) is not None


def locker_pids():
    out = ds.sh('for p in /proc/[0-9]*; do a=$(tr "\\0" "\\n" < $p/cmdline 2>/dev/null | head -n1); '
                'case "$a" in cosmic-greeter|*/cosmic-greeter) echo "LOCKER ${p#/proc/}";; esac; done', 90)
    return set(re.findall(r"^LOCKER (\d+)\s*$", out, re.M))


def as_user(cmd, t=60):
    # su gives no session environment: busctl and loginctl need the session's bus.
    env = f"export XDG_RUNTIME_DIR={RUN} DBUS_SESSION_BUS_ADDRESS=unix:path={RUN}/bus"
    return ds.sh(f"su leandro -c '{env}; {cmd}; echo USER-RC=$?' 2>&1", t)


def typed_line():
    """Whether the terminal has carried out the line; types it again if not (the shell may not have been ready)."""
    if TYPED in ds.sh(f"cat {PROOF}", 30):
        return True
    ds.typ(f"echo {TYPED} > {PROOF}")
    ds.key("ret")
    return False


def in_logs(text):
    """Lines with `text` in both parts of the session log; -1 without an answer."""
    m = re.search(r"^N=(\d+)\s*$", ds.sh(f"echo N=$(cat {LOG} {LOG}.1 2>/dev/null | grep -a -i -c '{text}')", 30), re.M)
    return int(m[1]) if m else -1


class Lock:
    """One lock and its way back, counted in the log: each lock must add one "session locked"."""

    def __init__(self):
        self.locked = logged("session locked")
        self.unlocked = logged("session unlocked")
        self.prompts = logged("prompt_echo_off")

    def is_locked(self, name, secs=60):
        ok = wait(f"{name}-locked", lambda: logged("session locked") > self.locked and locked_file(), secs)
        if ok:
            # The password question is asked once the lock holds.
            ok = wait(f"{name}-prompt", lambda: logged("prompt_echo_off") > self.prompts, 30)
        return ok

    def unlock(self, name):
        ds.typ(PASSWORD)
        ds.key("ret")
        return wait(f"{name}-unlocked", lambda: logged("session unlocked") > self.unlocked and not locked_file(), 90)


def main():
    ds.log(f"lockscreentest arch={ARCH} gpu={ds.GPU} scale={ds.SCALE}")
    if ds.drv("start", ARCH, f"--{ds.GPU}", t=900) != 0:
        sys.exit("boot failed")
    if ds.drv("login", "root", "root", str(int(60 * ds.SCALE)), t=900) != 0:
        sys.exit("serial login failed")
    ds.SER = driver._Serial()
    wait("greeter", ds.have("cosmic-greeter-login"), 180)
    ds.SER.pump(3 * ds.SCALE)
    ds.typ(PASSWORD)
    ds.key("ret")
    up = wait("desktop", ds.have("cosmic-panel"), 180)
    # The lock screen takes its sleep inhibitor when it has reached login1; then it listens.
    # login1 logs the request. (The image's busctl prints no contents of a reply, so ListInhibitors cannot be read.)
    listening = up and wait("locker", lambda: logged('what=sleep who=.COSMIC Greeter.') > 0, 120, every=4)
    step("no_lock_at_login", listening and locker_pids() and not locked_file()
         and logged("session locked") == 0 and logged("locking immediately") == 0)
    if not listening:
        return
    ds.shot("desktop")
    # Password questions of programs: the desktop's own agent (cosmic-osd) must be let in by the check of who registers.
    agent = wait("agent", lambda: in_logs("agent registered: ") > 0, 60)
    refused = in_logs("agent refused: ")
    step("polkit_agent", agent and refused == 0, f"refused: {refused}")

    lock = Lock()
    ds.key("meta_l-esc")
    if not step("super_escape", lock.is_locked("super-escape")):
        return
    ds.shot("locked")
    ds.key("meta_l-t")
    refused = logged("authentication error")
    ds.typ(WRONG)
    ds.key("ret")
    answered = wait("refusal", lambda: logged("authentication error") > refused, 60)
    step("wrong_password", answered and locked_file() and logged("session unlocked") == lock.unlocked)
    # The refusal proves that the compositor has dealt with the keys before it, Super+T among them.
    step("keys_blocked", answered and ds.count("cosmic-term") == 0, f"terminals: {ds.count('cosmic-term')}")
    wait("second-prompt", lambda: logged("prompt_echo_off") > lock.prompts + 1, 30)
    if not step("password_unlocks", lock.unlock("password")):
        return

    lock = Lock()
    as_user("busctl --user call org.freedesktop.login1 /org/freedesktop/login1/session/c1 org.freedesktop.login1.Session Lock")
    ok = lock.is_locked("menu")
    step("menu_call", ok and lock.unlock("menu"))

    lock = Lock()
    as_user("loginctl lock-session")
    if step("loginctl", lock.is_locked("loginctl")):
        old = locker_pids()
        recovered = logged("recovering previous locked state")
        prompts = logged("prompt_echo_off")
        ds.sh(f"kill -9 {' '.join(old)}", 30)
        again = wait("restart", lambda: logged("recovering previous locked state") > recovered
                     and logged("session locked") > lock.locked + 1 and logged("prompt_echo_off") > prompts, 120)
        ds.shot("after-kill")
        still = again and locked_file() and logged("session unlocked") == lock.unlocked
        new = locker_pids()
        ds.SER.pump(2 * ds.SCALE)  # the new lock surfaces take the keyboard
        step("crash_stays_locked", bool(old) and still and new and not (new & old) and lock.unlock("crash"),
             f"locker {sorted(old)} -> {sorted(new)}")

    lock = Lock()
    as_user("loginctl lock-session")
    if lock.is_locked("sandbox"):
        inside = as_user("bwrap --bind / / -- loginctl unlock-session", 90)
        refused = "not from a sandbox" in inside and "USER-RC=1" in inside
        ds.SER.pump(3 * ds.SCALE)  # time to unlock wrongly; that no signal is sent is proved by the lockbus suite
        still = locked_file() and logged("session unlocked") == lock.unlocked
        outside = as_user("loginctl unlock-session", 90)
        opened = wait("loginctl-unlocked", lambda: logged("session unlocked") > lock.unlocked and not locked_file(), 60)
        step("sandbox_refused", refused and still and "USER-RC=0" in outside and opened, inside.strip()[-200:])

    # Idle: the screen goes off, and cosmic-idle then runs the lock action.
    lock = Lock()
    as_user(f"mkdir -p {IDLE_CONF}; echo \"Some(10000)\" > {IDLE_CONF}/screen_off_time")
    ok = wait("idle-locked", lambda: logged("session locked") > lock.locked and locked_file(), 90)
    as_user(f"echo None > {IDLE_CONF}/screen_off_time")
    ds.key("shift")  # wake the screen
    ds.SER.pump(3 * ds.SCALE)
    step("idle", ok and lock.unlock("idle"))

    # Default settings: nobody has set RUST_LOG here. The prompt is the proof that the lock screen's lines are in the log.
    ds.key("meta_l-t")
    typed = wait("terminal", ds.have("cosmic-term"), 90) and wait("typed", typed_line, 120, every=5)
    found = {t: in_logs(t) for t in (WRONG, TYPED, "prompt_echo_off")}
    step("typed_not_logged", typed and found[WRONG] == 0 and found[TYPED] == 0 and found["prompt_echo_off"] > 0, f"lines: {found}")

    out = as_user("busctl --user call net.reactivated.Fprint /net/reactivated/Fprint/Manager net.reactivated.Fprint.Manager GetDevices", 90)
    step("fprint_relay", re.search(r"^ao \d+", out, re.M) and "USER-RC=0" in out, out.strip()[-200:])


if __name__ == "__main__":
    try:
        main()
    finally:
        try:
            open(f"{ds.OUT}/session.log", "w").write(ds.sh(f"grep -a greeter {LOG} | tail -c 20000; echo ----; tail -c 25000 {LOG}", 120))
            json.dump({"verdict": VERDICT, "steps": ds.STEPS}, open(f"{ds.OUT}/analysis.json", "w"), indent=1)
        finally:
            if ds.SER:
                ds.SER.close()  # `stop` reads the session log over the serial line
            ds.drv("stop", t=120)
    wanted = 13
    sys.exit(0 if len(VERDICT) == wanted and all(VERDICT.values()) else 1)
