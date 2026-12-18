#!/usr/bin/env python3
"""hpdudevtest.py <arch> [tag]: display hotplug reaches cosmic-comp (lane hpdudev).

Boots a GPU session (ffsession.py --nofirefox --noterm --wltrace: cosmic-comp stderr goes to
/tmp/cosmic-comp-<uid>.log), then from the root shell fires two DRM `change` uevents with
`drmsmoke --fire` (root ioctl 0x100B: the record the i915 HPD thread queues on a connector change)
and checks the chain end to end:
  (a) /dev/dri/card0 st_rdev is 226:0 = the devnum the libudev shim gives card0 (smithay's UdevBackend
      keys its devices by stat().st_rdev and matches the event's devnum against it),
  (b) (implied by (c)) the udev crate reads ACTION=change from the shim's event device and smithay's
      devnum matches card0: before the ACTION property fix smithay dropped the event as Unknown,
  (c) cosmic-comp re-reads the connectors: /proc/drm/fence_stats `conn_stats: getres N getconn M`
      grows after each event,
  (d) cosmic-comp is still alive.
Exit 0 iff all pass. Run id `<LEANDROS_RUN_ID or hpdudev>`.
"""
import os
import re
import sys

import driver
import ffsdiag

arch = sys.argv[1] if len(sys.argv) > 1 else os.environ.get("LEANDROS_TEST_ARCH", "x86_64")
tag = sys.argv[2] if len(sys.argv) > 2 else f"hpdudev-{arch}"
out = os.environ.setdefault("FFSESSION_OUT", "/tmp/ffsession")
os.environ.setdefault("LEANDROS_RUN_ID", "hpdudev")
os.environ.setdefault("FFS_UDEV_TRACE", "1")
CL = "/tmp/cosmic-comp-1000.log"
CS = "grep -a conn_stats /proc/drm/fence_stats"
post = (f"echo HPD_RDEV $(stat -c %t:%T /dev/dri/card0); "
        f"echo HPD_CS0 $({CS}); "
        f"/bin/drmsmoke --fire; sleep 8; "
        f"echo HPD_CS1 $({CS}); "
        f"/bin/drmsmoke --fire; sleep 8; "
        f"echo HPD_CS2 $({CS}); "
        
        f"for f in /tmp/cosmic-comp-*.log; do echo HPD_N $f $(grep -ac UDEVSHIM $f) $(grep -ac INFO $f); done; "
        f"grep -a -A10 'action=change' {CL} | head -36; "

        f"for p in /proc/[0-9]*; do case $(cat $p/comm 2>/dev/null) in cosmic-comp) echo HPD_ALIVE;; esac; done; "
        f"echo HPD_DONE")
budget = float(os.environ.get("HPDUDEV_BUDGET", 330 * driver.wait_scale(arch) - 30))
rc, flines, secs = ffsdiag.run(arch, tag, ["--nofirefox", "--noterm", "--wltrace", "--post", post], budget)
try:
    text = open(f"{out}/run-{tag}/post.txt").read()
except OSError:
    text = ""
def val(k):
    m = re.search(r"^HPD_%s (.*)$" % k, text, re.M)
    return m.group(1).strip() if m else ""
def getconn(k):
    m = re.search(r"getconn (\d+)", val(k))
    return int(m.group(1)) if m else -1
def changed(k):
    m = re.match(r"(\d+)", val(k))
    return int(m.group(1)) if m else -1
checks = {
    "(a) card0 rdev 226:0": val("RDEV") == "e2:0",
    "(c) connectors re-read after event 1": getconn("CS1") > getconn("CS0") >= 0,
    "(c) connectors re-read after event 2": getconn("CS2") > getconn("CS1"),
    "(d) cosmic-comp alive": "HPD_ALIVE" in text,
    "post finished": "HPD_DONE" in text,
}
for k, v in checks.items():
    print(f"hpdudev {'PASS' if v else 'FAIL'} {k}")
print("\n".join(l[:170] for l in text.splitlines() if "FORK" not in l and ("HPD_" in l or "UDEVSHIM" in l or "Device changed" in l)))
ok = all(checks.values())
ffsdiag.diag(flines, f"{out}/run-{tag}", ok)
print(f"hpdudevtest.py {arch}: {'PASS' if ok else 'FAIL'} (ffsession rc {rc}, {out}/run-{tag})")
sys.exit(0 if ok else 1)
