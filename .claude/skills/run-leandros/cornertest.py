#!/usr/bin/env python3
"""cornertest.py <arch> [tag]: a corner radius or padding larger than the surface must not end the client.

Boots a GPU session (ffsession.py --nofirefox: greeter login as leandro), then runs
`/bin/mintest corner` from the serial root shell against the session's compositor: layer
surfaces (as the panel and the dock use) and windows ask cosmic_corner_radius_manager_v1 for
more than their size allows, at once or by shrinking later. Each must keep its connection and
still get frame callbacks. Exit 0 iff mintest prints PASS.

Without the 0005 patch of ports/cosmic-comp the compositor ends the clients with
"corner radius too large". Takes the QEMU VM; run id `<LEANDROS_RUN_ID or cornertest>`.
"""
import os
import sys

import driver
import ffsdiag

HERE = os.path.dirname(os.path.abspath(__file__))
arch = sys.argv[1] if len(sys.argv) > 1 else os.environ.get("LEANDROS_TEST_ARCH", "aarch64")
tag = sys.argv[2] if len(sys.argv) > 2 else f"cornertest-{arch}"
out = os.environ.setdefault("FFSESSION_OUT", "/tmp/ffsession")
os.environ.setdefault("LEANDROS_RUN_ID", "cornertest")
post = ("XDG_RUNTIME_DIR=/run/user/1000 WAYLAND_DISPLAY=wayland-1 /bin/mintest corner; "
        "echo CORNERTEST_RC=$?")
# runtests gives this script max(300, HOST_TIMEOUTS.get(script, 0)) * driver.wait_scale(arch)
# (cornertest.py is not in HOST_TIMEOUTS); finish ~30 s under it so ffsession is killed
# here (log kept, QEMU stopped) instead of by runtests' timeout.
budget = float(os.environ.get("CORNERTEST_BUDGET", 280 * driver.wait_scale(arch) - 30))
rc, flines, secs = ffsdiag.run(arch, tag, ["--nofirefox", "--noterm", "--post", post], budget)
try:
    text = open(f"{out}/run-{tag}/post.txt").read()
except OSError:
    text = ""
lines = [l for l in text.splitlines() if l.startswith("mintest:") or "CORNERTEST_RC" in l]
print("\n".join(lines))
ok = "mintest: corner PASS" in text
ffsdiag.diag(flines, f"{out}/run-{tag}", ok)
print(f"cornertest.py {arch}: {'PASS' if ok else 'FAIL'} (ffsession rc {rc}, {out}/run-{tag})")
sys.exit(0 if ok else 1)
