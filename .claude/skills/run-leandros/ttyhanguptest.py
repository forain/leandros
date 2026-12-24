#!/usr/bin/env python3
"""ttyhanguptest.py -- the serial console is hung up at the end of a login session.

Uses runtests' VM and leaves it logged in as root again. `vttest consolehold`
leaves a process with this session's console open; after a logout and a new
login its file must say that every old descriptor is hung up (read, splice both
ways, write, ioctl, poll), and the new session's console must work.

    LEANDROS_RUN_ID=x python3 ttyhanguptest.py
"""
import os
import subprocess
import sys
import time

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
import driver  # noqa: E402

FILE = "/tmp/consolehold.txt"


def main():
    arch = os.environ.get("LEANDROS_TEST_ARCH")
    fails = 0

    def check(name, ok, info=""):
        nonlocal fails
        print(f"{name}: {'PASS' if ok else 'FAIL'} {info}".rstrip(), flush=True)
        fails += not ok

    ser = driver._Serial()
    try:
        r = driver.serial_run(f"/bin/vttest consolehold {FILE}", timeout=60, arch=arch, ser=ser)
        check("ttyhangup_hold", r["rc"] == 0, r["output"].strip()[-200:])
        ser.send(b"exit\r")
        # init waits a second and hangs the console up before it starts the next login, and that drops what was typed
        # until then: a name sent before the new prompt would be lost.
        end = time.time() + 60 * (driver.wait_scale(arch) if arch else 1)
        while not (there := driver.console_at_login()) and time.time() < end:
            time.sleep(0.25)
        check("ttyhangup_login_prompt", there)
    finally:
        ser.close()
    lg = subprocess.run([sys.executable, os.path.join(HERE, "driver.py"), "login", "root", "root", "180"],
                        capture_output=True, text=True, errors="replace", timeout=900)
    check("ttyhangup_new_login", lg.returncode == 0, "" if lg.returncode == 0 else (lg.stdout + lg.stderr)[-300:])
    if lg.returncode == 0:
        r = driver.serial_run(f"for i in 1 2 3 4 5 6 7 8 9 10; do [ -f {FILE} ] && break; sleep 1; done; cat {FILE}",
                              timeout=60, arch=arch)
        check("ttyhangup_old_descriptors", "faults=000 stdio=000" in r["output"], r["output"].strip()[-200:])
        r = driver.serial_run("echo console-$((40 + 2))", timeout=60, arch=arch)
        check("ttyhangup_new_session_works", "console-42" in r["output"], r["output"].strip()[-200:])
    print("ttyhangup", "FAIL" if fails else "PASS")
    return 1 if fails else 0


if __name__ == "__main__":
    sys.exit(main())
