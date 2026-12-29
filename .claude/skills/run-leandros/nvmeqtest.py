#!/usr/bin/env python3
"""NVMe queueing (lane nvmeq): many commands in flight per controller, QEMU `-device nvme`.

The root file system is on NVMe (controller 0) and a scratch disk sits on a second controller
(`/dev/nvme1n1`, 640 MiB). Boots, in turn:

  queued   default driver: I/O queue pairs per CPU, MSI-X where the platform has it
  serial   `nvme.serial=1`: one request at a time per controller (the pre-queueing behaviour)
  polled   `nvme.msix=0`: queued but polled completion
  nodbbuf  `nvme.dbbuf=0`: plain register doorbells (what a bare-metal drive gets); no "shadow doorbells on"
  irqaff   `nvme.irqaff=1`: queue i's vector interrupts CPU i; more than one queue must see interrupts. An aarch64 guest
           without a GICv3 ITS (HVF, a GICv2 KVM host) has no MSI-X: a skip when asked for alone, a failure otherwise
  fewkick  irqaff with `sched.kwakelocal=1 nvme.park=untimed`: an interrupt that wakes a task onto its own idle CPU kicks no
           other CPU; /proc/nvme must count some kicks left out (`kept`). Skips like irqaff; not in the default list
  timeout  the disk throttled to 2 IOPS with `nvme.io_timeout=1`: commands time out, get aborted
           and the controller is reset with commands in flight; nothing hangs, data stays right

Each boot runs `nvmebench` (userland/nvmebench): a verify pass (per-thread tagged stripes read back
in random order from all threads, plus a 1 MiB = 16-command transfer) and random 4 KiB read / write
IOPS at 1, 4 and 16 threads. Checks: verify ok everywhere; the boot log names several queue pairs;
the power-off statistics show more than one command in flight on a queue; queued 16-thread read IOPS
beat 1-thread; the timeout boot logs a timeout and a reset and still passes verify.

Usage: LEANDROS_RUN_ID=<lane> [LEANDROS_TEST_ARCH=aarch64] python3 nvmeqtest.py [mode ...]
"""
import imgclone
import json, os, re, socket, subprocess, sys, time
import driver

HERE = os.path.dirname(os.path.abspath(__file__))
REPO = os.path.abspath(os.path.join(HERE, "..", "..", ".."))
DRV = [sys.executable, os.path.join(HERE, "driver.py")]
THREADS = (1, 4, 16)
SECS = int(os.environ.get("NVMEQ_SECS", "3"))

MODES = {
    "queued":  dict(cmdline="", throttle=""),
    "serial":  dict(cmdline="nvme.serial=1", throttle=""),
    "polled":  dict(cmdline="nvme.msix=0", throttle=""),
    "nodbbuf": dict(cmdline="nvme.dbbuf=0", throttle=""),
    "irqaff":  dict(cmdline="nvme.irqaff=1", throttle=""),
    "fewkick": dict(cmdline="nvme.irqaff=1 sched.kwakelocal=1 nvme.park=untimed", throttle=""),
    "timeout": dict(cmdline="nvme.io_timeout=1", throttle=",throttling.iops-total=2"),
}


def drv(*args, timeout=200, env=None):
    p = subprocess.run(DRV + list(args), capture_output=True, text=True, errors="replace",
                       timeout=timeout, env=env, cwd=REPO)
    return p.returncode, p.stdout + p.stderr


def qmp(cmd, args=None):
    """One QMP command to the running guest (driver.py keeps the socket path in a file)."""
    tag = os.environ.get("LEANDROS_RUN_ID", "")
    path = open(f"/tmp/leandros{'-' + tag if tag else ''}-qmp-sockpath").read().strip()
    s = socket.socket(socket.AF_UNIX); s.settimeout(10); s.connect(path)
    f = s.makefile("rw"); f.readline()
    for c in ({"execute": "qmp_capabilities"}, {"execute": cmd, "arguments": args or {}}):
        f.write(json.dumps(c) + "\n"); f.flush()
        while True:
            r = json.loads(f.readline())
            if "return" in r or "error" in r: break
    s.close()
    return r


def serial_log(run_id):
    _, log = drv("log", timeout=30)
    try: log += open(f"/tmp/leandros-{run_id}-serial-full.log", errors="replace").read()
    except OSError: pass
    return log


def one_mode(arch, run_id, name, img, base, check, results):
    m = MODES[name]
    boot_img = os.path.join(REPO, f"nvmeq-{run_id}-{name}-boot.img")
    if subprocess.run([*imgclone.CPC, base, boot_img]).returncode != 0:
        import shutil; shutil.copyfile(base, boot_img)
    subprocess.run([os.path.join(REPO, "scripts", "set-image-cmdline.sh"), boot_img,
                    f"nvme.quirks=amzn nvme.rw=1 {m['cmdline']}".strip()], check=True, stdout=subprocess.DEVNULL)
    env = dict(os.environ)
    env["LEANDROS_DISK_IMAGE"] = boot_img
    env["LEANDROS_ROOTFS_BUS"] = "nvme"
    env["LEANDROS_QEMU_EXTRA"] = (
        f"-drive if=none,id=nv,format=raw,file={img}{m['throttle']} -device nvme,id=nvc,serial=nvmeqtest "
        "-device nvme-ns,bus=nvc,drive=nv,nsid=1")
    try:
        drv("stop", timeout=60)
        rc, out = drv("start", arch, timeout=400, env=env)
        if rc != 0:
            check(False, f"{name}: boot", out); return
        rc, out = drv("login", "root", "root", "240", timeout=500, env=env)
        if rc != 0:
            check(False, f"{name}: login", out); return
        # The kernel says nothing about an ITS when there is none; one that did not start is no reason to skip.
        if name in ("irqaff", "fewkick") and arch == "aarch64" and not driver.full_log_has(serial_log(run_id), "[ITS] "):
            return "skip"
        dev = "/dev/nvme1n1"
        vt = "4" if name == "timeout" else "8"
        if name == "timeout":
            # Start the verify run on the 2-IOPS disk, lift the throttle after a couple of seconds:
            # commands in flight time out, get aborted / the controller is reset, and the run still
            # finishes with every block correct.
            import threading
            res = {}
            def lift():
                time.sleep(3)
                res["r"] = qmp("block_set_io_throttle", dict(device="nv", bps=0, bps_rd=0, bps_wr=0, iops=0, iops_rd=0, iops_wr=0))
            th = threading.Thread(target=lift); th.start()
            rc, out = drv("run", f"nvmebench {dev} -v -t {vt}; echo VERIFY_RC=$?", "400", timeout=500)
            th.join()
            check("error" not in res.get("r", {"error": 1}), "timeout: throttle lifted over QMP", res)
            check("VERIFY_RC=0" in out and "ok" in out, f"{name}: verify correct after abort/reset", out)
            results[name] = {}
        else:
            rc, out = drv("run", f"nvmebench {dev} -v -t {vt}; echo VERIFY_RC=$?", "180", timeout=700)
            check("VERIFY_RC=0" in out and "verify" in out and "ok" in out, f"{name}: verify (tagged stripes, 1 MiB transfers) correct", out)
            res = {}
            for mode in ("read", "write"):
                for t in THREADS:
                    rc, out = drv("run", f"nvmebench {dev} -t {t} -s {SECS} -m {mode}", str(SECS + 60), timeout=SECS + 200)
                    mm = re.search(r"mode=%s secs=[\d.]+ ops=\d+ iops=(\d+)" % mode, out)
                    res[(mode, t)] = int(mm.group(1)) if mm else None
                    check(mm, f"{name}: {mode} x{t} threads ran", out)
            rc, out = drv("run", f"nvmebench {dev} -t 4 -s 1 -m write -f", "90", timeout=200)
            check("fsync ok" in out, f"{name}: fsync (Flush) after parallel writes", out)
            results[name] = res
            if name == "fewkick":
                out = drv("run", "cat /proc/nvme", "30", timeout=90)[1]
                mm = re.search(r"kwake calls (\d+) woke (\d+) .*kept (\d+)", out)
                check(mm and int(mm.group(3)) > 0, "fewkick: kicks left out", out)
                if mm: print(f"info: fewkick: {mm.group(0)}")
        drv("run", "poweroff", "10", timeout=60)
        time.sleep(10 if arch == "x86_64" else 20)
        log = serial_log(run_id)
        if name == "queued":
            if driver.full_log_has(log, "shadow doorbells on"): print("info: queued: shadow doorbells (Doorbell Buffer Config) in use")
            else: print("info: queued: no shadow doorbells (controller does not advertise OACS bit 8)")
        if name == "nodbbuf":
            check(not driver.full_log_has(log, "shadow doorbells on"), "nodbbuf: register doorbells (nvme.dbbuf=0 honoured)")
        if name == "irqaff":
            irqs = [int(x) for x in re.findall(r"queue \d+ on vector \d+: (\d+) interrupts", log)]
            check(sum(1 for x in irqs if x > 0) >= 2, "irqaff: interrupts reached more than one queue", str(irqs))
        if name in ("queued", "polled", "nodbbuf", "irqaff", "fewkick"):
            mq = re.findall(r"nvme\d+: (\d+) I/O queue pair\(s\) created", log)
            check(mq and max(int(x) for x in mq) >= 2, f"{name}: several I/O queue pairs", str(mq))
        if name == "queued":
            if re.search(r"MSI-X vector 0 ->", log):
                check(driver.full_log_has(log, "first MSI-X interrupt"), "queued: MSI-X completion interrupts arrived")
            else:
                print("info: queued: platform has no MSI-X here, polled")
        mf = re.findall(r"most commands in flight on a queue (\d+)", log)
        if name in ("queued", "polled", "nodbbuf", "irqaff", "fewkick"):
            check(mf and max(int(x) for x in mf) > 1, f"{name}: more than one command in flight on a queue", str(mf))
        if name == "serial":
            r = results.get("serial", {})
            a, b = r.get(("read", 1)), r.get(("read", 16))
            if a and b: print(f"info: serial: 16-thread read IOPS {b} vs 1-thread {a} (flat expected; host load makes it noisy)")
        if name == "timeout":
            check(driver.full_log_has(log, "TIMED OUT"), "timeout: a command timed out", "")
            check(driver.full_log_has(log, "controller reset"), "timeout: controller reset (abort not answered or still stuck)", "")
            check(driver.full_log_has(log, "controller reset done"), "timeout: reset completed, commands resubmitted", "")
            check(not driver.full_log_has(log, "controller marked dead"), "timeout: controller survived", "")
    finally:
        try: drv("stop", timeout=60)
        except subprocess.TimeoutExpired: pass
        try: os.unlink(boot_img)
        except OSError: pass


def main():
    arch = os.environ.get("LEANDROS_TEST_ARCH") or (sys.argv[1] if len(sys.argv) > 1 and sys.argv[1] in ("x86_64", "aarch64") else "x86_64")
    names = [a for a in sys.argv[1:] if a in MODES] or ["queued", "serial", "polled", "nodbbuf", "irqaff", "timeout"]
    run_id = os.environ.get("LEANDROS_RUN_ID", "x")
    img = os.path.join(REPO, f"nvmeq-{run_id}.img")
    with open(img, "wb") as f: f.truncate(640 * 1024 * 1024)
    base = os.environ.get("LEANDROS_DISK_IMAGE") or os.path.join(REPO, f"leandros-limine-{arch}.img")
    ok = True
    results = {}

    def check(cond, what, detail=""):
        nonlocal ok
        print(("ok   " if cond else "FAIL ") + what + ("" if cond else "  " + str(detail).strip()[-300:]))
        ok = ok and bool(cond)

    try:
        for n in names:
            if one_mode(arch, run_id, n, img, base, check, results) == "skip":
                if names == [n]:
                    print(f"nvmeqtest: SKIP ({n}: this aarch64 guest has no GICv3 ITS, so no MSI-X)")
                    return 0
                check(False, f"{n}: cannot run here (no GICv3 ITS, so no MSI-X); ask for the other modes")
    finally:
        try: os.unlink(img)
        except OSError: pass
    print(f"IOPS ({arch}, 4 KiB random, {SECS} s each)")
    print("mode      " + " ".join(f"{m[0]}x{t:<3}" .ljust(9) for m in ("read", "write") for t in THREADS))
    for n, res in results.items():
        if res: print(n.ljust(10) + " ".join(str(res.get((m, t))).ljust(9) for m in ("read", "write") for t in THREADS))
    q, s = results.get("queued"), results.get("serial")
    if q:
        a, b = q.get(("read", 1)), q.get(("read", 16))
        if a and b:
            if arch == "x86_64": check(b >= 1.3 * a, f"queued: 16-thread read IOPS ({b}) beat 1-thread ({a})")
            else: print(f"info: queued: 16-thread read IOPS {b} vs 1-thread {a} (TCG guest CPU bound)")
    print("PASS nvmeq" if ok else "FAIL nvmeq")
    return 0 if ok else 1


if __name__ == "__main__":
    sys.exit(main())
