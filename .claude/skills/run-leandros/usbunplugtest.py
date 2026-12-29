#!/usr/bin/env python3
"""USB mass-storage unplug / re-plug, and background readiness (L8.2).

Phase 1 (unplug): two 32 MiB sticks with distinct random contents on a
second qemu-xhci (root stays on virtio). A loop of reads runs on stick A;
QMP `device_del` removes A while a read is in flight. Expected:
  - the reader fails (non-zero exit) within UNPLUG_EIO_S seconds of the guest's
    clock, plus the time one read of the root disk took meanwhile,
  - A's /dev node disappears, its removal is reported before that of the USB
    device, the shell keeps answering (echo round trip),
  - stick B still reads correctly (the xHCI and the other port are fine),
  - after `blockdev-add` + `device_add` of the same image, a /dev/sd* node
    with A's contents comes back within REPLUG_S seconds.
Phase 2 (not ready, `--notready` or default both): boot with the fault knob
`usbms.notready_ms=12000` (every LUN reports NOT READY / becoming ready for
12 s). The boot must not wait for it; the disk must appear later (logged
"became ready ... in the background") and read correctly.

Usage: LEANDROS_RUN_ID=<lane> python3 usbunplugtest.py [aarch64|x86_64] [<case>[,<case>...]]   (one of CASES, or many; default: all of CASES)
"""
import imgclone
import hashlib, json, os, re, subprocess, sys, time

HERE = os.path.dirname(os.path.abspath(__file__))
REPO = os.path.abspath(os.path.join(HERE, "..", "..", ".."))
DRV = [sys.executable, os.path.join(HERE, "driver.py")]
CASES = ["unplug", "notready", "leak", "fastreplug", "hub", "hid", "emptyhot", "readers", "sysfsinput"]
MIB = 1024 * 1024
UNPLUG_EIO_S = 6.0
STALL_MAX_S = 30.0         # so much of a stall of the host's disk is allowed for on top of it
ROOT_DISK = "/dev/vdb"
REPLUG_S = 20.0
MAX_RTT = 3.0


def drv(*args, timeout=200, env=None):
    p = subprocess.run(DRV + list(args), capture_output=True, text=True, errors="replace",
                       timeout=timeout, env=env, cwd=REPO)
    return p.returncode, p.stdout + p.stderr


def sh(cmd, t=60):
    try:
        return drv("run", cmd, str(t), timeout=t + 60)[1]
    except subprocess.TimeoutExpired:
        return ""


def serial_log(run_id):
    _, log = drv("log", timeout=30)
    try: log += open(f"/tmp/leandros-{run_id}-serial-full.log", errors="replace").read()
    except OSError: pass
    return log


def gl_flags(arch):
    """virgl where this host's QEMU has it; software GL otherwise (the Pi 5 KVM host's QEMU has no virglrenderer)."""
    import driver
    return ["--virgl"] if driver._gl_capable_qemu(f"qemu-system-{arch}") else []


def boot(arch, env, *extra):
    drv("stop", timeout=60)
    rc, out = drv("start", arch, *extra, timeout=300, env=env)
    if rc != 0:
        print("FAIL: boot\n" + out[-800:]); return False
    rc, out = drv("login", "root", "root", "240", timeout=400, env=env)
    if rc != 0:
        print("FAIL: login\n" + out[-800:]); return False
    return True


def node_hashes():
    """{node: sha256 of its first 4 MiB} for every /dev/sd? disk."""
    out = sh("for d in /dev/sd?; do [ -e $d ] && echo \"N $d $(dd if=$d bs=256k count=16 iflag=fullblock 2>/dev/null | sha256sum)\"; done", 90)
    return {m.group(1): m.group(2) for m in re.finditer(r"N (/dev/sd\w) ([0-9a-f]{64})", out)}


def make_img(path):
    data = os.urandom(32 * MIB)
    with open(path, "wb") as f: f.write(data)
    return hashlib.sha256(data[:4 * MIB]).hexdigest()


def rtt_ok():
    t = time.time()
    out = sh("echo PONG", 30)
    dt = time.time() - t
    return "PONG" in out and dt <= MAX_RTT, dt


def guest_clock():
    """Guest uptime minus the host's time.time(), or None. The guest reads its clock before the answer is here, so every sample is
    too small and the largest is the best."""
    best = None
    for _ in range(3):
        m = re.search(r"^(\d+\.\d+) \d+\.\d+\s*$", sh("cat /proc/uptime", 20), re.M)
        d = float(m.group(1)) - time.time() if m else None
        if d is not None and (best is None or d > best): best = d
    return best


def stall(yard, begin, end):
    """The longest of the reads "<from> <to>" in `yard`, counting only what lies between `begin` and `end`."""
    reads = re.findall(r"^(\d+\.\d+) (\d+\.\d+)\s*$", yard, re.M)
    return max([0.0] + [min(float(b), end) - max(float(a), begin) for a, b in reads])


def removals(log):
    """The disks (by name) and "usb_device"s that `uevtest log` saw leave, in order."""
    out = []
    for l in re.findall(r"^UEV (.*ACTION=remove.*?)\s*$", log, re.M):
        kv = dict(x.split("=", 1) for x in l.split("|") if "=" in x)
        if kv.get("SUBSYSTEM") == "block": out.append(os.path.basename(kv.get("DEVNAME", "")))
        elif kv.get("DEVTYPE") == "usb_device": out.append("usb_device")
    return out


def phase_unplug(arch, run_id, env):
    ok = True
    ia, ib = (os.path.join(REPO, f"usbunplug-{x}-{run_id}.img") for x in "ab")
    ha, hb = make_img(ia), make_img(ib)
    env = dict(env)
    env["LEANDROS_QEMU_EXTRA"] = (
        "-device qemu-xhci,id=xhs "
        f"-drive if=none,id=sta,format=raw,file={ia} -device usb-storage,bus=xhs.0,drive=sta,id=usba "
        f"-drive if=none,id=stb,format=raw,file={ib} -device usb-storage,bus=xhs.0,drive=stb,id=usbb")
    try:
        if not boot(arch, env): return False
        h = node_hashes()
        na = next((n for n, x in h.items() if x == ha), None)
        nb = next((n for n, x in h.items() if x == hb), None)
        print(f"nodes before unplug: {sorted(h)} A={na} B={nb}")
        bna = os.path.basename(na)
        if bna not in sh("ls /sys/class/block", 20).split():
            print(f"FAIL: {bna} missing from /sys/class/block while plugged"); return False
        if not na or not nb:
            print("FAIL: sticks not both readable at boot"); return False
        sh(f"sh -c 'rm -f /tmp/src; while :; do dd if={na} of=/dev/null bs=64k 2>/tmp/sd.err || "
           f"{{ S=$?; read U R < /proc/uptime; echo SRC=$S AT=$U > /tmp/src; break; }}; done' </dev/null >/dev/null 2>&1 & true", 20)
        # Meanwhile, how long does one read of the root disk take (4 KiB, each time a place not read before)?
        sh("rm -f /tmp/yard.end; sh -c 'N=1; while [ ! -e /tmp/src ]; do read A R < /proc/uptime; "
           f"dd if={ROOT_DISK} of=/dev/null bs=4k count=1 skip=$((N * 997)) 2>/dev/null && {{ read B R < /proc/uptime; echo $A $B; }}; "
           "N=$((N + 1)); sleep 0.2; done > /tmp/yard; echo end > /tmp/yard.end' </dev/null >/dev/null 2>&1 & true", 20)
        time.sleep(2)
        sh("rm -f /tmp/uev.log; (uevtest log 300 >/tmp/uev.log 2>&1 &); I=0; while ! grep -q listening /tmp/uev.log && [ $I -lt 20 ]; do sleep 0.5; I=$((I + 1)); done", 30)
        ahead = guest_clock()
        t_del = time.time()
        rc, out = drv("qmp", "device_del", json.dumps({"id": "usba"}), timeout=60)
        print(f"device_del rc={rc} {out.strip()[-120:]}")
        src = None
        while time.time() - t_del < 60:
            m = re.search(r"SRC=(\d+) AT=([\d.]+)", sh("cat /tmp/src 2>/dev/null", 20))
            if m: src = int(m.group(1)); break
            time.sleep(0.5)
        # By the guest's clock: a host with a busy disk delays each of the commands that look. What it did to the guest's own
        # disk in that time, the reader's program may have met too, and is added to the limit; the stick has no part in it.
        dt, slow = time.time() - t_del, 0.0
        if m and ahead is not None:
            begin, end = t_del + ahead, float(m.group(2))
            yard = sh("I=0; while [ ! -e /tmp/yard.end ] && [ $I -lt 60 ]; do sleep 0.5; I=$((I + 1)); done; cat /tmp/yard", 90)
            dt, slow = end - begin, stall(yard, begin, end)
        limit = UNPLUG_EIO_S + min(slow, STALL_MAX_S)
        print(f"in-flight reader ended: rc={src} after {dt:.1f} s (slowest read of the root disk meanwhile {slow:.1f} s, limit {limit:.1f} s)")
        if src is None or src == 0 or dt > limit:
            ok = False; print(f"FAIL: reader did not fail with an error within {limit:.1f} s")
        good, rtt = rtt_ok()
        print(f"shell round trip after unplug: {rtt:.1f} s")
        if not good: ok = False; print("FAIL: shell unresponsive after unplug")
        time.sleep(1)
        h = node_hashes()
        print(f"nodes after unplug: {sorted(h)}")
        sysb = sh("ls /sys/class/block", 20).split()
        print(f"/sys/class/block after unplug: {sysb}")
        if bna in sysb or sh(f"test -e /sys/class/block/{bna}/dev && echo yes", 20).strip().endswith("yes"):
            ok = False; print(f"FAIL: {bna} still in /sys/class/block after unplug")
        if na in h or ha in h.values():
            ok = False; print(f"FAIL: {na} still present after unplug")
        if hb not in h.values():
            ok = False; print("FAIL: stick B no longer reads correctly")
        gone = removals(sh("I=0; while ! grep ACTION=remove /tmp/uev.log | grep -q DEVTYPE=usb_device && [ $I -lt 20 ]; do sleep 0.5; I=$((I + 1)); done; "
                           "grep ACTION=remove /tmp/uev.log", 30))
        print(f"removals in the order of their events: {gone}")
        if bna not in gone or "usb_device" not in gone or gone.index(bna) > gone.index("usb_device"):
            ok = False; print(f"FAIL: the removal of {bna} is not reported before the removal of its USB device")
        print("err: " + sh("cat /tmp/sd.err | tail -n 2", 20).strip()[-160:])
        rc1, o1 = drv("qmp", "blockdev-add", json.dumps({"driver": "raw", "node-name": "sta2",
                     "file": {"driver": "file", "filename": ia}}), timeout=60)
        rc2, o2 = drv("qmp", "device_add", json.dumps({"driver": "usb-storage", "bus": "xhs.0",
                     "drive": "sta2", "id": "usba2"}), timeout=60)
        print(f"blockdev-add rc={rc1} device_add rc={rc2} {o2.strip()[-120:]}")
        t_add, back = time.time(), None
        while time.time() - t_add < REPLUG_S:
            h = node_hashes()
            back = next((n for n, x in h.items() if x == ha), None)
            if back: break
            time.sleep(1)
        print(f"after re-plug: A={back} in {time.time() - t_add:.1f} s, nodes {sorted(h)}")
        if back and os.path.basename(back) not in sh("ls /sys/class/block", 20).split():
            ok = False; print(f"FAIL: {os.path.basename(back)} missing from /sys/class/block after re-plug")
        if not back:
            ok = False; print("FAIL: re-plugged stick did not come back readable")
        if hb not in h.values():
            ok = False; print("FAIL: stick B broken after re-plug")
        for l in [l for l in serial_log(run_id).splitlines() if "[USB-MSC]" in l or "[USB]" in l][-8:]:
            print(l.strip()[-160:])
    finally:
        try: drv("stop", timeout=60)
        except subprocess.TimeoutExpired: pass
        for f in (ia, ib):
            try: os.unlink(f)
            except OSError: pass
    return ok


def phase_notready(arch, run_id, env):
    import driver
    ok = True
    ia = os.path.join(REPO, f"usbunplug-nr-{run_id}.img")
    ha = make_img(ia)
    src = os.environ.get("LEANDROS_DISK_IMAGE") or os.path.join(REPO, f"leandros-limine-{arch}.img")
    bimg = os.path.join(REPO, f"usbunplug-boot-{run_id}.img")
    if os.path.exists(bimg): os.unlink(bimg)
    if subprocess.run([*imgclone.CPC, src, bimg]).returncode != 0:
        import shutil; shutil.copyfile(src, bimg)
    subprocess.run([os.path.join(REPO, "scripts", "set-image-cmdline.sh"), bimg, "usbms.notready_ms=12000"],
                   check=True, stdout=subprocess.DEVNULL)
    env = dict(env)
    env["LEANDROS_DISK_IMAGE"] = bimg
    env["LEANDROS_QEMU_EXTRA"] = (
        "-device qemu-xhci,id=xhs "
        f"-drive if=none,id=sta,format=raw,file={ia} -device usb-storage,bus=xhs.0,drive=sta,id=usba")
    try:
        if not boot(arch, env): return False
        back, t0 = None, time.time()
        while time.time() - t0 < 60:
            back = next((n for n, x in node_hashes().items() if x == ha), None)
            if back: break
            time.sleep(2)
        log = serial_log(run_id)
        bg = [l for l in log.splitlines() if driver.full_log_has(l, "in the background")]
        for l in bg[-2:]: print(l.strip()[-160:])
        print(f"not-ready stick readable: {back}")
        if not back:
            ok = False; print("FAIL: not-ready stick never became readable")
        if not any(driver.full_log_has(l, "became ready") for l in bg):
            ok = False; print("FAIL: no background readiness line (boot waited, or the knob is missing)")
    finally:
        try: drv("stop", timeout=60)
        except subprocess.TimeoutExpired: pass
        for f in (ia, bimg):
            try: os.unlink(f)
            except OSError: pass
    return ok


def qmp_multi(cmds, run_id):
    """Send several QMP commands over ONE connection, back-to-back, then read
    the replies. Returns (replies, [send timestamps])."""
    import socket
    path = open(f"/tmp/leandros-{run_id}-qmp-sockpath").read().strip()
    sk = socket.socket(socket.AF_UNIX); sk.settimeout(15); sk.connect(path)
    buf = b""
    def rd():
        nonlocal buf
        while True:
            if b"\n" in buf:
                line, buf = buf.split(b"\n", 1)
                if line.strip(): return json.loads(line)
                continue
            d = sk.recv(65536)
            if not d: raise OSError("qmp closed")
            buf += d
    rd()
    sk.sendall(b'{"execute":"qmp_capabilities"}\n')
    while "return" not in (m := rd()) and "error" not in m: pass
    ts = []
    for c, a in cmds:
        sk.sendall((json.dumps({"execute": c, "arguments": a}) + "\n").encode())
        ts.append(time.time())
    reps = []
    while len(reps) < len(cmds):
        m = rd()
        if "return" in m or "error" in m: reps.append(m)
    sk.close()
    return reps, ts


def phase_fastreplug(arch, run_id, env):
    ok = True
    ia, ib, ic = (os.path.join(REPO, f"usbunplug-fr{x}-{run_id}.img") for x in "abc")
    ha, hb, hc = make_img(ia), make_img(ib), make_img(ic)
    env = dict(env)
    env["LEANDROS_QEMU_EXTRA"] = (
        "-device qemu-xhci,id=xhs "
        f"-drive if=none,id=sta,format=raw,file={ia} -device usb-storage,bus=xhs.0,port=1,drive=sta,id=usba "
        f"-drive if=none,id=stb,format=raw,file={ib} -device usb-storage,bus=xhs.0,port=2,drive=stb,id=usbb")
    try:
        if not boot(arch, env): return False
        h = node_hashes()
        na = next((n for n, x in h.items() if x == ha), None)
        print(f"nodes before swap: {sorted(h)} A={na}")
        if not na or hb not in h.values():
            print("FAIL: sticks not both readable at boot"); return False
        rc, o = drv("qmp", "blockdev-add", json.dumps({"driver": "raw", "node-name": "stc",
                    "file": {"driver": "file", "filename": ic}}), timeout=60)
        print(f"blockdev-add stc rc={rc}")
        reps, ts = qmp_multi([("device_del", {"id": "usba"}),
                              ("device_add", {"driver": "usb-storage", "bus": "xhs.0", "port": "1",
                                              "drive": "stc", "id": "usbc"})], run_id)
        print(f"fast swap gap between device_del and device_add: {(ts[1] - ts[0]) * 1000:.1f} ms; replies {reps}")
        if any("error" in r for r in reps):
            print("FAIL: QEMU rejected the swap commands (test bug)"); return False
        t0, back, h = time.time(), None, {}
        while time.time() - t0 < 20:
            time.sleep(2)
            h = node_hashes()
            back = next((n for n, x in h.items() if x == hc), None)
            if back and ha not in h.values(): break
        print(f"after swap: C={back} A_present={ha in h.values()} B_present={hb in h.values()} nodes {sorted(h)} ({time.time() - t0:.1f} s)")
        if ha in h.values(): ok = False; print("FAIL: stale stick A still readable after swap")
        if not back: ok = False; print("FAIL: stick C never appeared (swap missed)")
        if hb not in h.values(): ok = False; print("FAIL: stick B broken")
        for l in [l for l in serial_log(run_id).splitlines() if "[USB" in l][-8:]:
            print(l.strip()[-160:])
    finally:
        try: drv("stop", timeout=60)
        except subprocess.TimeoutExpired: pass
        for f in (ia, ib, ic):
            try: os.unlink(f)
            except OSError: pass
    return ok


def usb_counts():
    """The usb_* lines of /proc/kobjcount and the input and disk nodes."""
    o = sh("grep ^usb_ /proc/kobjcount; echo IN $(ls /dev/input); echo BLK $(ls /sys/class/block)", 20)
    c = {k: int(v) for k, v in re.findall(r"^(usb_\w+) (\d+)\s*$", o, re.M)}
    for k in ("IN", "BLK"):
        m = re.search(rf"^{k} (.*)$", o, re.M)
        c[k] = tuple(sorted(m.group(1).split())) if m else None
    return c


def phase_leak(arch, run_id, env):
    """A stick, a keyboard and a mouse are plugged in and out six times: after every unplug the kernel holds as many USB
    devices, claimed functions and pipes as before, and the same nodes."""
    img = os.path.join(REPO, f"usbunplug-leak-{run_id}.img")
    make_img(img)
    env = dict(env)
    env["LEANDROS_QEMU_EXTRA"] = "-device qemu-xhci,id=xhs"
    try:
        if not boot(arch, env): return False
        base = usb_counts()
        print(f"before: {base}")
        if "usb_intr" not in base or "usb_bulk" not in base: print("FAIL: no usb_ lines in /proc/kobjcount"); return False
        def settle(cond, secs):
            t0, c = time.time(), usb_counts()
            while not cond(c) and time.time() - t0 < secs:
                time.sleep(1); c = usb_counts()
            return c
        for n in range(6):
            drv("qmp", "blockdev-add", json.dumps({"driver": "raw", "node-name": f"l{n}", "file": {"driver": "file", "filename": img}}), timeout=60)
            for d, extra in (("usb-storage", {"drive": f"l{n}"}), ("usb-kbd", {}), ("usb-mouse", {})):
                rc = drv("qmp", "device_add", json.dumps({"driver": d, "bus": "xhs.0", "id": f"{d}{n}", **extra}), timeout=60)[0]
                if rc: print(f"FAIL: device_add {d}: rc={rc}"); return False
            c = settle(lambda c: c.get("usb_dev") == base["usb_dev"] + 3 and c["BLK"] != base["BLK"] and len(c["IN"] or ()) >= len(base["IN"] or ()) + 2, REPLUG_S)
            if n == 0: print(f"plugged in: {c}")
            if c.get("usb_dev") != base["usb_dev"] + 3 or c["BLK"] == base["BLK"]: print(f"FAIL: round {n + 1}: devices did not all appear: {c}"); return False
            for d in ("usb-storage", "usb-kbd", "usb-mouse"): drv("qmp", "device_del", json.dumps({"id": f"{d}{n}"}), timeout=60)
            c = settle(lambda c: c == base, REPLUG_S)
            if c != base: print(f"FAIL: round {n + 1}: left behind after the unplug: {c}"); return False
            drv("qmp", "blockdev-del", json.dumps({"node-name": f"l{n}"}), timeout=60)
        print("six rounds, counts back every time")
        return True
    finally:
        try: drv("stop", timeout=60)
        except subprocess.TimeoutExpired: pass
        try: os.unlink(img)
        except OSError: pass


def phase_many(arch, run_id, env):
    """One stick with two partitions, plugged in MANY times (3 registry entries each, more than the 128 the driver
    registry has): it must come back every time. A file stays open on the first one: it must keep failing. Not part
    of `all` (about 5 minutes); `usbunplugtest.py <arch> many`."""
    MANY = 60
    ok = True
    img = os.path.join(REPO, f"usbunplug-many-{run_id}.img")
    data = bytearray(os.urandom(32 * MIB))
    data[446:512] = b"".join(bytes([0, 0, 0, 0, 0x83, 0, 0, 0]) + (s * 2048).to_bytes(4, "little") + (4096).to_bytes(4, "little")
                             for s in (1, 4)) + bytes(32) + b"\x55\xaa"
    with open(img, "wb") as f: f.write(data)
    want = hashlib.sha256(bytes(data[2048 * 512:(2048 + 1024) * 512])).hexdigest()
    env = dict(env)
    env["LEANDROS_QEMU_EXTRA"] = "-device qemu-xhci,id=xhs"
    try:
        if not boot(arch, env): return False
        def plug(n):
            a = drv("qmp", "blockdev-add", json.dumps({"driver": "raw", "node-name": f"m{n}", "read-only": True,
                    "file": {"driver": "file", "filename": img, "read-only": True}}), timeout=60)[0]
            b = drv("qmp", "device_add", json.dumps({"driver": "usb-storage", "bus": "xhs.0", "drive": f"m{n}", "id": f"s{n}"}), timeout=60)[0]
            return a == 0 and b == 0
        def wait(there, secs=20):
            t0 = time.time()
            while time.time() - t0 < secs:
                if ("YES" in sh("[ -b /dev/sda2 ] && echo Y''ES || echo N''O", 20)) == there: return True
                time.sleep(0.3)
            return False
        for n in range(MANY):
            if not plug(n) or not wait(True):
                print(f"FAIL: plug-in {n + 1}: /dev/sda2 did not appear"); return False
            if n % 10 == 0 or n == MANY - 1:
                got = sh("dd if=/dev/sda1 bs=512k count=1 iflag=fullblock 2>/dev/null | sha256sum", 30)
                if want not in got: print(f"FAIL: plug-in {n + 1}: wrong data on /dev/sda1: {got.strip()[-120:]}"); return False
            if n == 0:
                sh("sh -c 'exec 9</dev/sda1; while :; do sleep 1; [ -e /tmp/many.go ] && break; done; "
                   "dd bs=512 count=1 <&9 >/dev/null 2>&1; echo OLD=$? > /tmp/many.old' </dev/null >/dev/null 2>&1 & true", 20)
                time.sleep(2)
            if n < MANY - 1:
                drv("qmp", "device_del", json.dumps({"id": f"s{n}"}), timeout=60)
                if not wait(False): print(f"FAIL: unplug {n + 1}: /dev/sda2 still there"); return False
                drv("qmp", "blockdev-del", json.dumps({"node-name": f"m{n}"}), timeout=60)
        sh("touch /tmp/many.go", 20); time.sleep(3)
        m = re.search(r"OLD=(\d+)", sh("cat /tmp/many.old", 20))
        print(f"{MANY} plug-ins; read of the file open since the first one: rc={m and m.group(1)}")
        if not m or m.group(1) == "0": ok = False; print("FAIL: the old descriptor reads the new stick")
    finally:
        try: drv("stop", timeout=60)
        except subprocess.TimeoutExpired: pass
        try: os.unlink(img)
        except OSError: pass
    return ok


def phase_hub(arch, run_id, env):
    ok = True
    ia, ib = (os.path.join(REPO, f"usbunplug-hub{x}-{run_id}.img") for x in "ab")
    ha, hb = make_img(ia), make_img(ib)
    env = dict(env)
    env["LEANDROS_QEMU_EXTRA"] = (
        "-device qemu-xhci,id=xhs "
        "-device usb-hub,bus=xhs.0,port=1,id=hub1 "
        f"-drive if=none,id=sta,format=raw,file={ia} -device usb-storage,bus=xhs.0,port=1.1,drive=sta,id=usba "
        f"-drive if=none,id=stb,format=raw,file={ib} -device usb-storage,bus=xhs.0,port=2,drive=stb,id=usbb")
    try:
        if not boot(arch, env): return False
        h = node_hashes()
        na = next((n for n, x in h.items() if x == ha), None)
        print(f"nodes at boot: {sorted(h)} A(behind hub)={na} B_present={hb in h.values()}")
        if not na:
            print("FAIL: stick behind the hub not readable at boot")
            for l in [l for l in serial_log(run_id).splitlines() if "hub" in l.lower()][-4:]:
                print(l.strip()[-160:])
            return False
        rc, o = drv("qmp", "device_del", json.dumps({"id": "usba"}), timeout=60)
        print(f"device_del rc={rc}")
        t0, gone = time.time(), False
        while time.time() - t0 < 6:
            time.sleep(1)
            h = node_hashes()
            if ha not in h.values(): gone = True; break
        print(f"A gone={gone} after {time.time() - t0:.1f} s")
        if not gone: ok = False; print("FAIL: node behind hub still present after unplug")
        good, rtt = rtt_ok()
        print(f"shell round trip: {rtt:.1f} s")
        if not good: ok = False; print("FAIL: shell unresponsive")
        if hb not in node_hashes().values(): ok = False; print("FAIL: stick B broken")
        rc1, _ = drv("qmp", "blockdev-add", json.dumps({"driver": "raw", "node-name": "sta2",
                     "file": {"driver": "file", "filename": ia}}), timeout=60)
        rc2, o2 = drv("qmp", "device_add", json.dumps({"driver": "usb-storage", "bus": "xhs.0", "port": "1.1",
                     "drive": "sta2", "id": "usba2"}), timeout=60)
        print(f"blockdev-add rc={rc1} device_add rc={rc2} {o2.strip()[-100:]}")
        t_add, back = time.time(), None
        while time.time() - t_add < REPLUG_S:
            h = node_hashes()
            back = next((n for n, x in h.items() if x == ha), None)
            if back: break
            time.sleep(1)
        print(f"after re-plug behind hub: A={back} in {time.time() - t_add:.1f} s")
        if not back: ok = False; print("FAIL: re-plugged stick behind hub did not come back")
        for l in [l for l in serial_log(run_id).splitlines() if "[USB" in l][-6:]:
            print(l.strip()[-160:])
    finally:
        try: drv("stop", timeout=60)
        except subprocess.TimeoutExpired: pass
        for f in (ia, ib):
            try: os.unlink(f)
            except OSError: pass
    return ok


def key_events(run_id, dev, node="all", secs=1.5, inject=True, route=False):
    """Inject key 'a' down/up (no "device": QEMU routes to the newest keyboard handler; `dev` is informational) while a cat in the guest
    records `node` ("all": every /dev/input/eventN -- a USB keyboard with its own node
    reaches userspace only there, event0 then feeds just the kernel console); returns the
    number of bytes captured (24 per input_event)."""
    nodes = [node] if node != "all" else \
        ["/dev/input/" + n for n in re.findall(r"\b(event\d+)\b", sh("ls /dev/input", 20))]
    caps = cap_events(run_id, [(n, 0) for n in nodes], secs=secs, inject=inject, route=route)
    if caps is None: return -1
    return sum(b for b, _ in caps) if all(b >= 0 for b, _ in caps) else -1


def cap_events(run_id, readers, secs=1.5, inject=True, route=False):
    """One `evtest2 cap` per (node, churn) in `readers`, all open at once; inject key 'a'
    down/up; return [(bytes, keys)] per reader (-1 = no report). The reader exits on its
    own deadline and reports what it took off its queue: the old `cat > file &` + kill
    capture lost bytes the reader had already dequeued (census: deliv=4, file 0 bytes)."""
    # All readers start in ONE round trip and each holds its deadline until
    # /tmp/ev.go appears, which is created only once every reader printed
    # CAP-OPEN: with one sh() per reader a slow round trip (~15 s seen once)
    # let the first reader's window end before injection (lane/fdshare).
    sh("rm -f /tmp/ev*.out /tmp/ev.go", 20)
    hold = int(secs + 3)
    launch = " ".join(f"evtest2 cap {n} {hold} {churn} /tmp/ev.go > /tmp/ev{i}.out 2>&1 &"
                      for i, (n, churn) in enumerate(readers))
    if os.environ.get("USBUNPLUG_BROKEN_CAP"):
        # Guard check only: the pre-fix shape (one round trip per reader, no go
        # gate) with a delay as long as the hold, as the ~15 s round trip did.
        for i, (n, churn) in enumerate(readers):
            sh(f"sh -c 'evtest2 cap {n} {hold} {churn} > /tmp/ev{i}.out 2>&1 &' </dev/null >/dev/null 2>&1; true", 20)
            if i + 1 < len(readers): time.sleep(hold + 1)
    else:
        sh(f"sh -c '{launch}' </dev/null >/dev/null 2>&1; true", 20)
    for _ in range(40):
        if sh("cat /tmp/ev*.out 2>/dev/null", 20).count("CAP-OPEN") >= len(readers): break
        time.sleep(0.25)
    else:
        print("  cap_events: not every reader opened its node")
    t0 = time.time()
    sh("touch /tmp/ev.go", 20)
    if time.time() - t0 > 5: print(f"  cap_events: slow sh() round trip {time.time() - t0:.1f} s")
    ev = lambda d: {"type": "key", "data": {"down": d, "key": {"type": "qcode", "data": "a"}}}
    # route=<display id>: send to the console of that display device; a
    # keyboard added with "display": <id> is bound to it (unaddressed events
    # go to virtio-keyboard, not a hot-added usb-kbd).
    tgt = {"device": route} if route else {}
    reps, _ = qmp_multi([("input-send-event", {**tgt, "events": [ev(True)]}),
                         ("input-send-event", {**tgt, "events": [ev(False)]})] if inject else [("query-status", {})], run_id)
    if any("error" in r for r in reps): print(f"  input-send-event error: {reps}"); return None
    time.sleep(hold + 1.5)
    out = []
    for i in range(len(readers)):
        m = re.findall(r"CAP bytes=(\d+) keys=(\d+)", sh(f"cat /tmp/ev{i}.out", 20))
        out.append((int(m[-1][0]), int(m[-1][1])) if m else (-1, -1))
    return out


def mouse_events(run_id, dev, node="/dev/input/event1", secs=1.5):
    sh(f"rm -f /tmp/ms.out; sh -c 'cat {node} > /tmp/ms.out 2>/dev/null & echo $! > /tmp/ms.pid' </dev/null >/dev/null 2>&1; true", 20)
    time.sleep(0.5)
    reps, _ = qmp_multi([("input-send-event", {"events": [
        {"type": "rel", "data": {"axis": "x", "value": 20}},
        {"type": "rel", "data": {"axis": "y", "value": 10}}]})], run_id)
    if any("error" in r for r in reps): print(f"  mouse input-send-event error: {reps}"); return -1
    time.sleep(secs)
    out = sh("kill $(cat /tmp/ms.pid) 2>/dev/null; wc -c < /tmp/ms.out", 20)
    m = re.findall(r"^\s*(\d+)\s*$", out, re.M)
    return int(m[-1]) if m else -1


def hid_log(run_id, words):
    import driver
    return [l.strip()[-160:] for l in serial_log(run_id).splitlines()
            if driver.full_log_has(l, "[USB-HID]") and any(w in l.lower() for w in words)]


def phase_hid(arch, run_id, env):
    import driver
    ok = True
    env = dict(env)
    env["LEANDROS_QEMU_EXTRA"] = ("-device qemu-xhci,id=xhs -device usb-kbd,bus=xhs.0,id=kbd1 "
                                  "-device usb-kbd,bus=xhs.0,id=kbd2 -device usb-mouse,bus=xhs.0,id=mouse1")
    try:
        if not boot(arch, env): return False
        print("input nodes at boot: " + " ".join(sh("ls /dev/input", 20).split()))
        ctl = key_events(run_id, "none", inject=False)
        n1, n2 = key_events(run_id, "kbd1"), key_events(run_id, "kbd2")
        print(f"(a) control (no injection) bytes: {ctl}")
        # a cat of event0 reads a fixed initial burst on open (ctl); injected keys add 24 B/event on top
        if n1 <= ctl or n2 <= ctl:
            print(f"FAIL: baseline keys not delivered (step a) ctl={ctl} n1={n1} n2={n2}"); return False
        print(f"(a) baseline key bytes on event0: kbd1={n1} kbd2={n2}")
        rc, o = drv("qmp", "device_del", json.dumps({"id": "kbd1"}), timeout=60)
        print(f"device_del kbd1 rc={rc}")
        t0, lines = time.time(), []
        while time.time() - t0 < 3:
            time.sleep(0.5)
            lines = hid_log(run_id, ("removed", "disconnected"))
            if lines: break
        print(f"(b) removal log lines: {lines[-2:]}")
        if not lines: ok = False; print("FAIL: no [USB-HID] removed/disconnected log line within 3 s")
        print("input nodes after removal: " + " ".join(sh("ls /dev/input", 20).split()))
        k2 = key_events(run_id, "kbd2")
        print(f"(b) kbd2 after kbd1 removal: {k2}")
        if k2 <= ctl: ok = False; print("FAIL: kbd2 keys lost after kbd1 removal")
        print(f"(b) mouse1 rel motion bytes on event1 (informational): {mouse_events(run_id, 'mouse1')}")
        def kbd_lines():
            return [l.strip()[-120:] for l in serial_log(run_id).splitlines()
                    if driver.full_log_has(l, "Keyboard") and (driver.full_log_has(l, "[USB]") or driver.full_log_has(l, "[USB-HID]")) and not driver.full_log_has(l, "removed")]
        before = len(kbd_lines())
        rc, o = drv("qmp", "device_add", json.dumps({"driver": "usb-kbd", "bus": "xhs.0", "id": "kbd1"}), timeout=60)
        print(f"device_add kbd1 rc={rc} {o.strip()[-100:]}")
        t0, new = time.time(), []
        while time.time() - t0 < 10:
            time.sleep(1)
            new = kbd_lines()[before:]
            if new: break
        print(f"(c) enumeration lines after re-add ({time.time() - t0:.1f} s): {new[-2:]}")
        if not new:
            ok = False; print("FAIL: re-added kbd1 never enumerated (no new keyboard [USB]/[USB-HID] line within 10 s)")
        n1 = key_events(run_id, "kbd1")
        print(f"(c) kbd1 keys after re-add: {n1}")
        if n1 <= ctl: ok = False; print("FAIL: re-added kbd1 keys not delivered")
        # (e) per-device node appears for a new keyboard
        s0 = set(sh("ls /dev/input", 20).split())
        rc, o = drv("qmp", "device_add", json.dumps({"driver": "usb-kbd", "bus": "xhs.0", "id": "kbd3"}), timeout=60)
        print(f"device_add kbd3 rc={rc}")
        t0, node = time.time(), None
        while time.time() - t0 < 10 and not node:
            time.sleep(1)
            cur = [x for x in sh("ls /dev/input", 20).split() if re.fullmatch(r"event\d+", x) and x not in s0]
            if cur: node = "/dev/input/" + sorted(cur)[0]
        if not node:
            ok = False; print("FAIL: (e) no new eventN appeared for kbd3 within 10 s"); return ok
        info = sh(f"evtest2 info {node}", 20)
        print(f"(e) {info.strip()[-160:]}")
        if ("USB Keyboard" in info or "USB HID keyboard" in info) and re.search(r"bus=3\b", info): print(f"PASS: (e) per-device node {node} name/bus")
        else: ok = False; print(f"FAIL: (e) node {node} info lacks 'USB Keyboard'/bus=3")
        # (f) keys on the new node; userspace event0 no longer gets them
        # (the libudev stand-in hotplugs the node into libinput)
        # QEMU routes injected keys to the newest *active* keyboard handler; a
        # usb-kbd becomes active once the guest polls it, so let it settle.
        time.sleep(1.5)
        kn = key_events(run_id, "kbd3", node=node)
        k0 = key_events(run_id, "kbd3", node="/dev/input/event0")
        print(f"(f) kbd3 key bytes: {node}={kn} event0={k0} (ctl={ctl})")
        if kn > 0: print("PASS: (f) keys on per-device node")
        else: ok = False; print("FAIL: (f) no key bytes on per-device node")
        # event0 also carries the serial console's own keystrokes (the harness
        # types its commands there: `ctl`, measured with no injection), so
        # "not mirrored" means no more than that baseline, not zero.
        if 0 <= k0 <= ctl: print("PASS: (f) keys not mirrored to userspace event0")
        else: ok = False; print("FAIL: (f) keys still mirrored on event0")
        # (g) unplug: reader sees ENODEV + POLLHUP, node vanishes
        sh(f"rm -f /tmp/gone.out; sh -c 'evtest2 gone {node} 15 > /tmp/gone.out 2>&1 & ' </dev/null >/dev/null 2>&1; true", 20)
        time.sleep(1)
        rc, o = drv("qmp", "device_del", json.dumps({"id": "kbd3"}), timeout=60)
        print(f"device_del kbd3 rc={rc}")
        gone = ""
        t0 = time.time()
        while time.time() - t0 < 12:
            time.sleep(1)
            gone = sh("cat /tmp/gone.out", 20)
            if "GONE-READ" in gone or "GONE-TIMEOUT" in gone: break
        print(f"(g) {' | '.join(gone.split(chr(10))[-4:])[-200:]}")
        m = re.search(r"GONE-READ errno=19 revents=0x([0-9a-f]+)", gone)
        if m and int(m.group(1), 16) & 0x10: print("PASS: (g) reader got ENODEV and POLLHUP")
        else: ok = False; print("FAIL: (g) expected GONE-READ errno=19 with POLLHUP")
        ls = sh("ls /dev/input", 20).split()
        if os.path.basename(node) not in ls: print("PASS: (g) node absent from /dev/input")
        else: ok = False; print("FAIL: (g) node still listed after unplug")
        info2 = sh(f"evtest2 info {node}", 20)
        if "err=2" in info2: print("PASS: (g) open of removed node ENOENT")
        else: ok = False; print(f"FAIL: (g) info after removal: {info2.strip()[-100:]}")
        # (h) remaining keyboard still delivers
        k0 = key_events(run_id, "kbd2")
        print(f"(h) key bytes after kbd3 removal: {k0} (ctl={ctl})")
        if k0 > ctl: print("PASS: (h) remaining keyboard delivers")
        else: ok = False; print("FAIL: (h) keys lost after kbd3 removal")
    finally:
        try: drv("stop", timeout=60)
        except subprocess.TimeoutExpired: pass
    return ok


def phase_emptyhot(arch, run_id, env):
    """An xHCI with nothing plugged in at boot still sees its first hot-added
    keyboard and stick (lane udevhot2: the hot-plug scan and the HID poll used
    to start only when a device was present at probe)."""
    if not gl_flags(arch):
        # The keyboard binds to the virgl GPU's id; without GL (the Pi 5 KVM host's QEMU has no virglrenderer)
        # there is no such head and the desktop is refused software rendering.
        # main() makes a skip of it when it is the only case, and a failure otherwise: it would read as passed.
        print("SKIP emptyhot: this QEMU has no virgl")
        return None
    ok = True
    ia = os.path.join(REPO, f"usbunplug-e-{run_id}.img")
    ha = make_img(ia)
    env = dict(env)
    env["LEANDROS_QEMU_EXTRA"] = "-device qemu-xhci,id=xhs"
    # virgl: its GPU has the id the hot-added keyboard binds to, so the
    # injected keys reach it and not virtio-keyboard.
    try:
        if not boot(arch, env, *gl_flags(arch)): return False
        s0 = set(sh("ls /dev/input", 20).split())
        rc, o = drv("qmp", "device_add", json.dumps({"driver": "usb-kbd", "bus": "xhs.0", "id": "kbde", "display": "virglgpu"}), timeout=60)
        print(f"device_add usb-kbd rc={rc} {o.strip()[-100:]}")
        rc1, _ = drv("qmp", "blockdev-add", json.dumps({"driver": "raw", "node-name": "ste",
                     "file": {"driver": "file", "filename": ia}}), timeout=60)
        rc2, o2 = drv("qmp", "device_add", json.dumps({"driver": "usb-storage", "bus": "xhs.0",
                     "drive": "ste", "id": "usbe"}), timeout=60)
        print(f"blockdev-add rc={rc1} device_add usb-storage rc={rc2} {o2.strip()[-100:]}")
        t0, node, disk = time.time(), None, None
        while time.time() - t0 < REPLUG_S and not (node and disk):
            time.sleep(1)
            if not node:
                cur = [x for x in sh("ls /dev/input", 20).split() if re.fullmatch(r"event\d+", x) and x not in s0]
                if cur: node = "/dev/input/" + sorted(cur)[0]
            if not disk:
                disk = next((n for n, x in node_hashes().items() if x == ha), None)
        print(f"after {time.time() - t0:.1f} s: keyboard node={node} stick={disk}")
        if node:
            info = sh(f"evtest2 info {node}", 20)
            print(f"  {info.strip()[-120:]}")
            if "USB Keyboard" in info: print("PASS: (emptyhot) hot-added keyboard has its node")
            else: ok = False; print(f"FAIL: (emptyhot) {node} is not the USB keyboard")
            n = key_events(run_id, "kbde", node, route="virglgpu")
            print(f"  keys on {node}: {n} bytes")
            if n > 0: print("PASS: (emptyhot) hot-added keyboard delivers keys")
            else: ok = False; print("FAIL: (emptyhot) no key bytes from the hot-added keyboard")
        else:
            ok = False; print("FAIL: (emptyhot) no eventN for a usb-kbd added to an empty xHCI")
        if disk: print("PASS: (emptyhot) hot-added stick readable")
        else: ok = False; print("FAIL: (emptyhot) usb-storage added to an empty xHCI never appeared")
        for l in [l for l in serial_log(run_id).splitlines() if "[USB" in l or "[XHCI]" in l][-6:]:
            print("  " + l.strip()[-150:])
    finally:
        try: drv("stop", timeout=60)
        except subprocess.TimeoutExpired: pass
        try: os.unlink(ia)
        except OSError: pass
    return ok


def phase_sysfsinput(arch, run_id, env):
    """/sys/class/input is generated from the live evdev registry: a hot-added
    usb-kbd gains eventN/inputN (+ /sys/dev/char/13:M) with its real name, id and
    capabilities, and the entries vanish on unplug (lane sysfsin)."""
    ok = True
    env = dict(env)
    env["LEANDROS_QEMU_EXTRA"] = "-device qemu-xhci,id=xhs"
    try:
        if not boot(arch, env): return False
        s0 = set(sh("ls /sys/class/input", 20).split())
        if not {"event0", "event1", "input0", "input1"} <= s0:
            ok = False; print(f"FAIL: (sysfsinput) fixed nodes missing from /sys/class/input: {sorted(s0)}")
        rc, o = drv("qmp", "device_add", json.dumps({"driver": "usb-kbd", "bus": "xhs.0", "id": "kbds"}), timeout=60)
        print(f"device_add usb-kbd rc={rc}")
        t0, node = time.time(), None
        while time.time() - t0 < REPLUG_S and not node:
            time.sleep(1)
            cur = [x for x in sh("ls /sys/class/input", 20).split() if re.fullmatch(r"event\d+", x) and x not in s0]
            if cur: node = sorted(cur)[0]
        if not node:
            print("FAIL: (sysfsinput) no /sys/class/input/eventN for the hot-added usb-kbd"); return False
        n = int(node[5:]); d = f"/sys/class/input/{node}"
        out = sh(f"cd {d} && echo NAME=$(cat device/name) && echo DEV=$(cat dev) && echo EV=$(cat device/capabilities/ev) "
                 f"&& echo KEY=$(cat device/capabilities/key) && echo BUS=$(cat device/id/bustype) && cat uevent && "
                 f"echo INPUT=$(cat /sys/class/input/input{n}/name) && echo CHAR=$(cat /sys/dev/char/13:{64 + n}/dev) && "
                 f"echo MSC=$(cat device/capabilities/msc); cd /", 30)  # leave the node's dir: the shell outlives it
        print("  " + " | ".join(l.strip() for l in out.splitlines() if "=" in l)[-300:])
        for what, cond in (("name", "NAME=QEMU USB Keyboard" in out), ("dev", f"DEV=13:{64 + n}" in out),
                           ("ev", re.search(r"EV=0*20003\b", out) is not None),
                           ("key", re.search(r"KEY=[0-9a-f]{1,}", out) is not None and "KEY=0\n" not in out),
                           ("bustype", "BUS=0003" in out), ("uevent", f"DEVNAME=input/{node}" in out),
                           ("inputN", "INPUT=QEMU USB Keyboard" in out), ("char", f"CHAR=13:{64 + n}" in out)):
            if cond: print(f"PASS: (sysfsinput) {what}")
            else: ok = False; print(f"FAIL: (sysfsinput) {what}")
        drv("qmp", "device_del", json.dumps({"id": "kbds"}), timeout=60)
        t0, gone = time.time(), False
        while time.time() - t0 < REPLUG_S and not gone:
            time.sleep(1)
            gone = "GONE" in sh(f"test -e /sys/class/input/{node} && echo STILL || echo GONE", 20)
        miss = sh(f"test -e /sys/dev/char/13:{64 + n} && echo STILL || echo GONE", 20)
        if gone and "GONE" in miss: print(f"PASS: (sysfsinput) {node} disappeared after unplug")
        else: ok = False; print(f"FAIL: (sysfsinput) {node} still present after unplug (listed={not gone} char={miss.strip()[-20:]})")
        # The listing settles a moment after the node goes (the unplug is still unwinding).
        t0, s1 = time.time(), set()
        while time.time() - t0 < REPLUG_S and not {"event0", "event1"} <= s1:
            time.sleep(1)
            s1 = set(sh("ls /sys/class/input 2>/dev/null", 20).split())
        if node in s1: ok = False; print(f"FAIL: (sysfsinput) {node} still listed after unplug")
        if {"event0", "event1"} <= s1: print("PASS: (sysfsinput) fixed nodes survive")
        else: ok = False; print(f"FAIL: (sysfsinput) fixed nodes lost: {sorted(s1)}")
    finally:
        try: drv("stop", timeout=60)
        except subprocess.TimeoutExpired: pass
    return ok


def phase_readers(arch, run_id, env):
    """Every open of a USB keyboard's own node gets every key (L11.12): USB-only input
    (LEANDROS_USB_INPUT, so QMP keys reach the usb-kbd), two concurrent readers of its
    node, one of them after open/close churn, three rounds, then the same on a hot-added
    usb-kbd. Each reader must see exactly KEY+SYN, KEY+SYN = 96 bytes, 2 key events."""
    e = dict(env); e["LEANDROS_USB_INPUT"] = "kbd,tablet"
    if not boot(arch, e, *gl_flags(arch)): print("  boot failed"); return False
    ok = True
    try:
        def rounds(tag, node):
            nonlocal ok
            for i in range(3):
                caps = cap_events(run_id, [(node, 0), (node, 6)])
                good = caps is not None and all(c == (96, 2) for c in caps)
                print(f"  {tag} round {i}: {caps} {'ok' if good else 'BAD'}"); ok &= good
        nodes = re.findall(r"\b(event\d+)\b", sh("ls /dev/input", 20))
        if "event2" not in nodes: print(f"  no USB keyboard node: {nodes}"); return False
        rounds("boot", "/dev/input/event2")
        # The keyboard's node is known by its name: the tablet and a PS/2 mouse have nodes of their own.
        def kbd_nodes(want):
            t0 = time.time()
            while True:
                l = re.findall(r"/sys/class/input/(event\d+)/", sh("grep -l 'USB Keyboard' /sys/class/input/event*/device/name", 20))
                if bool(l) == want or time.time() - t0 > REPLUG_S: return l, time.time() - t0
                time.sleep(0.5)
        drv("qmp", "device_del", json.dumps({"id": "usbkbd"}), timeout=60)
        left, t_del = kbd_nodes(False)
        rc, o = drv("qmp", "device_add", json.dumps({"driver": "usb-kbd", "bus": "xhci.0", "id": "kbdh"}), timeout=60)
        hot, t_add = kbd_nodes(True)
        print(f"  keyboard gone after {t_del:.1f} s, back after {t_add:.1f} s as {hot} (device_add rc={rc})")
        if left: ok = False; print(f"  FAIL: the unplugged keyboard kept its node: {left}")
        elif not hot: ok = False; print(f"  FAIL: hot-added keyboard has no node: {o.strip()[-100:]}")
        else: rounds("hot", "/dev/input/" + hot[0])
        if not ok:
            for l in [l for l in serial_log(run_id).splitlines() if re.search(r"\[(USB|XHCI|EVDEV)", l)][-15:]: print("  " + l.strip()[-150:])
    finally:
        drv("stop", timeout=60)
    return ok


def main():
    args = [a for a in sys.argv[1:] if a not in ("aarch64", "x86_64")]
    arch = next((a for a in sys.argv[1:] if a not in args), os.environ.get("LEANDROS_TEST_ARCH", "aarch64"))
    which = args[0].split(",") if args and args[0] != "all" else CASES
    if not set(which) <= {*CASES, "many"}:
        sys.exit(f"usbunplugtest: no such case: {', '.join(sorted(set(which) - {*CASES, 'many'}))}")
    # Own run id: under runtests.py the caller's id is already claimed (and its VM up).
    caller = os.environ.get("LEANDROS_RUN_ID", "")
    run_id = f"{caller}-usbunplug" if caller else "x"
    os.environ["LEANDROS_RUN_ID"] = run_id
    sys.path.insert(0, HERE)
    import driver  # noqa: E402
    driver.claim_run_id("usbunplugtest.py " + ",".join(which), run_id)
    env = dict(os.environ)
    ok = True
    if "unplug" in which:
        r = phase_unplug(arch, run_id, env); ok &= r
        print("unplug phase: " + ("PASS" if r else "FAIL"))
    if "notready" in which:
        r = phase_notready(arch, run_id, env); ok &= r
        print("notready phase: " + ("PASS" if r else "FAIL"))
    for name, fn in (("leak", phase_leak), ("fastreplug", phase_fastreplug), ("hub", phase_hub), ("hid", phase_hid), ("emptyhot", phase_emptyhot),
                     ("readers", phase_readers), ("sysfsinput", phase_sysfsinput)):
        if name in which:
            r = fn(arch, run_id, env)
            if r is None and which == [name]:
                print(f"usbunplugtest: SKIP ({name} cannot run here)")
                return 0
            ok &= bool(r)
            print(f"{name} phase: " + ("PASS" if r else "FAIL" if r is not None else "FAIL (cannot run here; ask for the other cases)"))
    if "many" in which:
        r = phase_many(arch, run_id, env); ok &= r
        print("many phase: " + ("PASS" if r else "FAIL"))
    print("PASS usbunplug" if ok else "FAIL usbunplug")
    return 0 if ok else 1


if __name__ == "__main__":
    sys.exit(main())
