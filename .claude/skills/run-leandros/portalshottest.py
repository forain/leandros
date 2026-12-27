#!/usr/bin/env python3
"""portalshottest.py <arch> [tag]: org.freedesktop.portal.Screenshot in a live COSMIC session.

Boots a GPU session (ffsession.py --nofirefox: greeter login as leandro, cosmic-term),
then, as leandro on the session bus, runs `leandros-sysbus portal screenshot 90`
(ports/sysbus/src/portal_probe.rs): it records the PermissionStore "screenshot" grant
(without it xdg-desktop-portal asks Access.AccessDialog, which nobody answers headless:
no answer, no time limit), calls Screenshot non-interactively and checks response 0 and a
PNG at the returned file uri. This script then re-checks from the guest shell that the
file exists and is non-empty. Exit 0 iff both hold.

PORTALSHOT_TIMEOUT=<s> overrides the probe's wait (1 = red: no response in time).
Takes the QEMU VM (use the qemu lock); run id `<LEANDROS_RUN_ID or portalshot>`.
"""
import os
import re
import sys

import driver
import ffsdiag

HERE = os.path.dirname(os.path.abspath(__file__))
arch = sys.argv[1] if len(sys.argv) > 1 else os.environ.get("LEANDROS_TEST_ARCH", "aarch64")
tag = sys.argv[2] if len(sys.argv) > 2 else f"portalshot-{arch}"
out = os.environ.setdefault("FFSESSION_OUT", "/tmp/ffsession")
os.environ.setdefault("LEANDROS_RUN_ID", "portalshot")
t = os.environ.get("PORTALSHOT_TIMEOUT", "90")
bus = "unix:path=/run/user/1000/bus"
post = (f"su leandro -c 'DBUS_SESSION_BUS_ADDRESS={bus} DBUS_SYSTEM_BUS_ADDRESS={bus} "
        f"XDG_RUNTIME_DIR=/run/user/1000 /usr/libexec/leandros-sysbus portal screenshot {t}' "
        "> /tmp/portalshot.out 2>&1; echo PORTALSHOT_RC=$?; grep -E '^(PASS|FAIL|PORTAL_PROBE)' /tmp/portalshot.out; "
        "ls -l /tmp/screenshot-*.png; "
        # on failure keep the frontend's own stderr (dbus-activated it is lost): run it by hand once
        "if ! grep -q '^PASS Screenshot' /tmp/portalshot.out; then echo PORTALDBG-BEGIN; "
        f"su leandro -c 'DBUS_SESSION_BUS_ADDRESS={bus} XDG_RUNTIME_DIR=/run/user/1000 G_MESSAGES_DEBUG=all "
        "timeout 10 /usr/libexec/xdg-desktop-portal -r -v' 2>&1 | tail -n 40; echo PORTALDBG-END; fi")
# runtests gives this script HOST_TIMEOUTS["portalshottest.py"] (900) * driver.wait_scale(arch);
# finish ~30 s under it so ffsession is killed here (log kept, QEMU stopped).
budget = float(os.environ.get("PORTALSHOT_BUDGET", 900 * driver.wait_scale(arch) - 30))
rc, flines, secs = ffsdiag.run(arch, tag, ["--nofirefox", "--noterm", "--post", post, "--post-timeout", "240"], budget)
try:
    text = open(f"{out}/run-{tag}/post.txt").read()
except OSError:
    text = ""
lines = [l for l in text.splitlines() if re.match(r"(PASS|FAIL|PORTAL_PROBE|PORTALSHOT_RC|-rw)", l)]
print("\n".join(lines))
m = re.search(r"^-\S+\s+\d+\s+\S+\s+\S+\s+(\d+)\s.*/tmp/screenshot-\S+\.png", text, re.M)
ok = ("PORTALSHOT_RC=0" in text and m is not None and int(m.group(1)) > 0
      and re.search(r"^PASS Screenshot\.Screenshot", text, re.M) is not None)
ffsdiag.diag(flines, f"{out}/run-{tag}", ok)
print(f"portalshottest.py {arch}: {'PASS' if ok else 'FAIL'} (ffsession rc {rc}, {out}/run-{tag})")
sys.exit(0 if ok else 1)
