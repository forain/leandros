#!/usr/bin/env python3
"""cadtest.py [aarch64|x86_64]: Ctrl-Alt-Del on a text console.

SELF_BOOTS. On VT 2 the keys (QMP) make init restart the machine in order; after `echo 1 > /proc/sys/kernel/ctrl-alt-del`
the kernel restarts it without init. Without Ctrl and Alt the key does nothing. Boots image clones. Exit 0 iff all passed.
"""
import os
import sys
import time

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import stoplocktest as sl  # noqa: E402  (sets a run id of its own; its VM and log helpers)
import driver  # noqa: E402


def cad(name, want, never, scale):
    m = sl.size()
    sl.drv("chord", "ctrl", "alt", "f2")
    time.sleep(3 * scale)
    sl.drv("chord", "delete")
    time.sleep(3 * scale)
    sl.verdict(f"{name} Del alone does nothing", "Ctrl-Alt-Del" not in sl.log(m))
    sl.drv("chord", "ctrl", "alt", "delete")
    ok = sl.wait_for(lambda: "reboot: Restarting system" in sl.log(m)
                     and "login:" in sl.log(m).split("reboot: Restarting system", 1)[1], 150 * scale)
    t = sl.log(m)
    return sl.verdict(name, ok and want in t and never not in t, "" if ok else sl.tail(t))


def main(argv):
    arch = argv[0] if argv else os.environ.get("LEANDROS_TEST_ARCH", "aarch64")
    with sl.Vm(arch, "") as vm:
        scale = driver.wait_scale(arch, "uefi")
        if sl.verdict("boot", vm.rc == 0 and sl.login(scale), "" if vm.rc == 0 else vm.out[-200:]):
            if cad("init restarts", "[init] Ctrl-Alt-Del: reboot", "[POWER] Ctrl-Alt-Del: restart", scale) \
                    and sl.verdict("login after the restart", sl.login(scale)):
                driver.serial_run("echo 1 > /proc/sys/kernel/ctrl-alt-del", timeout=15 * scale, arch=arch)
                cad("kernel restarts", "[POWER] Ctrl-Alt-Del: restart", "[init] Ctrl-Alt-Del", scale)
    ok = bool(sl.RES) and all(v for _, v in sl.RES)
    print(f"cadtest {arch}: {'PASS' if ok else 'FAIL ' + ', '.join(n for n, v in sl.RES if not v)}")
    return 0 if ok else 1


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
