#!/usr/bin/env python3
"""virtiomousetest.py -- is a virtio mouse a mouse, and do its events arrive?

Boots a VM of its own with `virtio-mouse-pci` next to the keyboard and tablet,
finds the mouse's evdev node, reads it with `/bin/evtest2 dump` while QMP sends
relative motion and a click, and reads the keyboard node at the same time.

    LEANDROS_RUN_ID=x python3 virtiomousetest.py [aarch64|x86_64]
"""
import os
import re
import sys
import threading
import time

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
import driver  # noqa: E402
from usbunplugtest import boot, drv, sh  # noqa: E402

FAILS = []


def check(name, ok, detail=""):
    print(f"{'PASS' if ok else 'FAIL'}: {name}" + ("" if ok else f"  {detail}"))
    if not ok:
        FAILS.append(name)


def qmp(cmd, args):
    s = driver._qmp_open()
    try:
        return driver._qmp_command(s, cmd, args) or {}
    finally:
        s.close()


def hmp(line):
    return qmp("human-monitor-command", {"command-line": line}).get("return", "")


def main():
    arch = sys.argv[1] if len(sys.argv) > 1 else os.environ.get("LEANDROS_TEST_ARCH", "x86_64")
    env = dict(os.environ)
    env["LEANDROS_QEMU_EXTRA"] = (env.get("LEANDROS_QEMU_EXTRA", "") + " -device virtio-mouse-pci").strip()
    env.pop("LEANDROS_USB_INPUT", None)
    if not boot(arch, env):
        return 1
    try:
        nodes = sh("for d in /dev/input/event*; do /bin/evtest2 info $d; done", 60)
        m = re.search(r"INFO (/dev/input/event\d+) name=QEMU Virtio Mouse bus=6 vid=627", nodes)
        check("the mouse has a node of its own, named by the device", bool(m), nodes[-600:])
        if not m:
            return 1
        node = m.group(1)
        check("the mouse's node is not a fixed one", int(node.rsplit("event", 1)[1]) >= 2, node)
        # QEMU sends relative motion to one mouse; choose this one over the PS/2 mouse.
        mice = hmp("info mice")
        i = re.search(r"Mouse #(\d+): [^\n]*[Vv]irtio[^\n]*[Mm]ouse", mice)
        check("QEMU lists the virtio mouse", bool(i), mice)
        if i:
            hmp(f"mouse_set {i.group(1)}")

        box = {}

        def guest():
            box["r"] = driver.serial_run(
                f"/bin/evtest2 dump /dev/input/event0 > /tmp/kbd.ev & /bin/evtest2 dump {node}; wait; "
                "echo KBD; cat /tmp/kbd.ev", timeout=90, arch=arch)

        t = threading.Thread(target=guest, daemon=True)
        t.start()
        time.sleep(float(os.environ.get("VMOUSE_PRE", "10")) * driver.wait_scale(arch))

        def send(events):
            return "return" in qmp("input-send-event", {"events": events})

        def rel(axis, value):
            return {"type": "rel", "data": {"axis": axis, "value": value}}

        def btn(button, down):
            return {"type": "btn", "data": {"button": button, "down": down}}

        sent = send([rel("x", 7), rel("y", -5)])
        for events in ([btn("left", True)], [btn("left", False)],
                       [btn("wheel-down", True)], [btn("wheel-down", False)]):
            time.sleep(0.3)
            sent &= send(events)
        check("QMP took the events", sent)
        t.join()
        out = box.get("r", {}).get("output", "")
        got, _, kbd = out.partition("KBD")
        ev = [tuple(map(int, e)) for e in re.findall(r"EV (\d+) (\d+) (-?\d+)", got)]
        check("relative motion arrives", (2, 0, 7) in ev and (2, 1, -5) in ev, got[-600:])
        check("the left button arrives", (1, 0x110, 1) in ev and (1, 0x110, 0) in ev, got[-600:])
        check("the wheel arrives", (2, 8, -1) in ev, got[-600:])
        check("the keyboard node gets none of it", "DUMP-END" in kbd and not re.search(r"EV \d", kbd), kbd[-400:])
    finally:
        drv("stop", timeout=60)
    print(f"virtiomousetest: {'FAIL ' + str(len(FAILS)) if FAILS else 'PASS'}")
    return 1 if FAILS else 0


if __name__ == "__main__":
    sys.exit(main())
