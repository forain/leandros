#!/usr/bin/env python3
"""ps2ledtest - suite `ps2led` (x86_64): the lock LEDs of a PS/2 keyboard follow Caps Lock and Num Lock.

The guest has no keyboard but the one on the i8042. QEMU's trace tells what the keyboard was asked to show. Checked: Num Lock is lit once
at boot, each press of a lock key changes them, keys typed around a change arrive completely and in order, and nothing is sent while
nothing changes.

Usage: LEANDROS_RUN_ID=<id> ps2ledtest.py [x86_64|aarch64]
"""
import json
import os
import re
import struct
import subprocess
import sys
import time

HERE = os.path.dirname(os.path.abspath(__file__))
REPO = os.path.abspath(os.path.join(HERE, "..", "..", ".."))
DRV = [sys.executable, os.path.join(HERE, "driver.py")]
# Keypad, the key beside the left Shift, Menu and Print Screen: QEMU name -> Linux key code.
# Backspace takes the "<" away again: the shell reads these keys too, and "<" would spoil the next command.
MORE = {"kp_7": 71, "kp_decimal": 83, "less": 86, "backspace": 14, "compose": 127, "print": 99}
NUM, CAPS = 2, 4  # bit order of command 0xED
ROUNDS = 12


def main():
    arch = sys.argv[1] if len(sys.argv) > 1 else os.environ.get("LEANDROS_TEST_ARCH", "x86_64")
    if arch != "x86_64":
        print("not applicable: no PS/2 controller on this architecture")
        return 0
    caller = os.environ.get("LEANDROS_RUN_ID", "")
    rid = f"{caller}-ps2led" if caller else "ps2led"
    trace = os.path.join(REPO, f"ps2led-{rid}.log")
    env = dict(os.environ, LEANDROS_RUN_ID=rid, LEANDROS_USB_INPUT="ps2")
    env["LEANDROS_QEMU_EXTRA"] = f"-trace enable=ps2_set_ledstate,file={trace}"
    fails = []

    def d(*a, timeout=200):
        p = subprocess.run(DRV + list(a), capture_output=True, text=True, errors="replace", timeout=timeout, env=env, cwd=REPO)
        return p.returncode, p.stdout + p.stderr

    def sh(c, t=30):
        return d("run", c, str(t), timeout=t + 60)[1].replace("\r", "")

    def check(name, ok, detail=""):
        print(f"  {'ok  ' if ok else 'FAIL'} {name} {detail if not ok else ''}", flush=True)
        if not ok:
            fails.append(name)

    def leds():
        with open(trace, errors="replace") as f:
            return [int(x) for x in re.findall(r"ps2_set_ledstate .*ledstate (\d+)", f.read())]

    def wait_leds(n, secs=20):
        end = time.time() + secs
        while len(leds()) < n and time.time() < end:
            time.sleep(0.2)
        return leds()

    def press(*keys):
        """All keys one after the other, in one go."""
        ev = [{"type": "key", "data": {"down": down, "key": {"type": "qcode", "data": k}}} for k in keys for down in (True, False)]
        d("qmp", "input-send-event", json.dumps({"events": ev}), timeout=60)

    try:
        d("stop", timeout=60)
        if d("start", arch, timeout=300)[0] or d("login", "root", "root", "240", timeout=400)[0]:
            print("FAIL ps2led: boot or login")
            return 1
        # The firmware clears the LEDs; Num Lock starts on in LeandrOS.
        end = time.time() + 20
        while (not leds() or leds()[-1] != NUM) and time.time() < end:
            time.sleep(0.2)
        seen = leds()
        check("boot: Num Lock is lit", seen and seen[-1] == NUM and seen.count(NUM) == 1, str(seen))
        n = len(seen)
        # In keypad application mode Num Lock sends a sequence instead of changing the state, as on Linux. The shell sets that
        # mode with each prompt, so it is left after the prompt has come back.
        sh("(sleep 3; printf '\\033>' >/dev/tty1; printf '\\033>' >/dev/tty0) >/dev/null 2>&1 &")
        time.sleep(5)
        for key, want in (("caps_lock", CAPS | NUM), ("num_lock", CAPS), ("caps_lock", 0), ("num_lock", NUM)):
            press(key)
            seen = wait_leds(n + 1)
            check(f"{key}: LEDs {want}", seen[n:] == [want], str(seen[n:]))
            n = len(seen)
        sh("rm -f /tmp/ev; (timeout 120 cat /dev/input/event0 >/tmp/ev 2>/dev/null &); sleep 1")
        # The reader is ready once a key arrives there; these keys are left out below.
        for _ in range(20):
            press("x")
            if re.search(r"^SZ [1-9]", sh("sleep 1; echo SZ $(wc -c </tmp/ev)"), re.M):
                break
        for key in MORE:  # one by one: the emulated keyboard holds 16 bytes
            press(key)
        for _ in range(ROUNDS):
            press("a", "caps_lock", "b")
        seen = wait_leds(n + ROUNDS)
        check(f"{ROUNDS} changes while typing", seen[n:] == [CAPS | NUM, NUM] * (ROUNDS // 2), str(seen[n:]))
        n = len(seen)
        # Super last: on a text console it means "previous console" (Decr_Console, as on Linux), and the reader gets no keys
        # while its console is not on the screen.
        press("meta_l")
        # Each line carries its offset, so that a line lost on the serial console is not taken for a lost key.
        raw, whole = b"", True
        for off, h in re.findall(r"HX ([0-9a-f]+) ([0-9a-f ]+)$", sh("sleep 1; od -Ax -v -tx1 /tmp/ev | while read l; do echo HX $l; done", 60), re.M):
            whole = whole and int(off, 16) == len(raw)
            raw += bytes.fromhex(h.replace(" ", ""))
        check("the recorded events were read completely", whole and raw and len(raw) % 24 == 0, f"{len(raw)} bytes")
        ev = [struct.unpack_from("<qqHHi", raw, o)[2:] for o in range(0, len(raw) - 23, 24)]
        got = [(c, v) for t, c, v in ev if t == 1 and v != 2 and c != 45]
        want = [(c, v) for c in [*MORE.values()] + [30, 58, 48] * ROUNDS + [125] for v in (1, 0)]
        check("no key is lost or out of order", got == want, f"{len(got)} of {len(want)} events, first difference at {next((i for i, (a, b) in enumerate(zip(got, want)) if a != b), min(len(got), len(want)))}: {got[:12]}")
        time.sleep(5)
        check("nothing is sent while nothing changes", len(leds()) == n, str(leds()[n:]))
    finally:
        d("stop", timeout=60)
        if os.path.exists(trace):
            os.remove(trace)
    print("ps2led: " + (f"FAIL ({len(fails)})" if fails else "PASS"))
    return 1 if fails else 0


if __name__ == "__main__":
    sys.exit(main())
