#!/usr/bin/env python3
"""uevtesttest.py -- NETLINK_KOBJECT_UEVENT receive semantics (MSG_CTRUNC, ENOBUFS on overflow).
A usb-mouse is present at boot (an xhci with no device at boot never sees a hot-add); the test
hot-adds/removes a usb-kbd over QMP while /bin/uevtest listens.
Usage: LEANDROS_RUN_ID=<id> python3 uevtesttest.py [x86_64|aarch64]
"""
import json, os, subprocess, sys, time
HERE = os.path.dirname(os.path.abspath(__file__))
REPO = os.path.abspath(os.path.join(HERE, "..", "..", ".."))
DRV = [sys.executable, os.path.join(HERE, "driver.py")]
CYCLES = 36  # 2 events each: > MAX_QUEUED (64)

def drv(*a, timeout=200, env=None):
    p = subprocess.run(DRV + list(a), capture_output=True, text=True, errors="replace", timeout=timeout, env=env, cwd=REPO)
    return p.returncode, p.stdout + p.stderr
def sh(c, t=60): return drv("run", c, str(t), timeout=t + 60)[1]
def qmp(op, **kw): return drv("qmp", op, json.dumps(kw), timeout=60)[1]
def wait_for(path, text, secs=120):
    """The guest's file once it holds `text`: the guest may be paused for long at any point."""
    end = time.time() + secs
    while True:
        r = sh(f"cat {path}", 60)
        if text in r or time.time() > end: return r
        time.sleep(1)
def plug(i): qmp("device_add", driver="usb-kbd", bus="xhs.0", id=f"hk{i}"); time.sleep(1.5)
def unplug(i): qmp("device_del", id=f"hk{i}"); time.sleep(1.5)

arch = sys.argv[1] if len(sys.argv) > 1 else os.environ.get("LEANDROS_TEST_ARCH", "x86_64")
env = dict(os.environ)
env["LEANDROS_QEMU_EXTRA"] = "-device qemu-xhci,id=xhs -device usb-mouse,bus=xhs.0,id=m0"
ok = True
try:
    drv("stop", timeout=60)
    rc, out = drv("start", arch, timeout=300, env=env)
    if rc: ok = False; print("FAIL boot", out[-500:]); sys.exit(1)
    rc, out = drv("login", "root", "root", "240", timeout=400, env=env)
    if rc: ok = False; print("FAIL login", out[-500:]); sys.exit(1)
    r = sh("uevtest user", 30)
    print(r.strip()[-400:])
    if "uevtest user: PASS" not in r: ok = False; print("FAIL user")
    sh("rm -f /tmp/uevgo /tmp/ct.log /tmp/ov.log; (uevtest ctrunc 600 >/tmp/ct.log 2>&1 &) ; (uevtest overflow 1200 >/tmp/ov.log 2>&1 &) ; true", 20)
    for f in ("ct", "ov"): wait_for(f"/tmp/{f}.log", "listening")
    plug(0)
    r = wait_for("/tmp/ct.log", "ctrunc: n=")
    print(r.strip()[-200:])
    if "ctrunc: n=" not in r or "PASS" not in r: ok = False; print("FAIL ctrunc")
    unplug(0)
    for i in range(1, CYCLES + 1): plug(i); unplug(i)
    sh("touch /tmp/uevgo", 60)
    r = wait_for("/tmp/ov.log", "overflow:")
    print(r.strip()[-300:])
    if "overflow:" not in r or "PASS" not in r: ok = False; print("FAIL overflow")
finally:
    drv("stop", timeout=60)
    print("RESULT", "PASS" if ok else "FAIL")
sys.exit(0 if ok else 1)
