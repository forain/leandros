#!/usr/bin/env python3
"""stoplocktest.py [aarch64|x86_64] [--only gpu,all,panic,fault,nested,restart,cross,resetlog,keptlog,fiq] -- the machine goes down although a stopped CPU holds locks.

Reboot, power-off, kexec and panic stop the other CPUs wherever they are (NMI / SGI). A CPU stopped inside the
virtio-gpu lock used to hang the reboot for good: the next kernel line waited for that lock on its way to the
screen (lane rebootlock). `stop.test_hold=<locks>` (kernel/src/stoptest.rs) makes another CPU take the named locks
right before the stop. Own boots, each on a clone of the images:

  gpu    hold=gpu:                  `reboot` reaches the next login, `poweroff` ends QEMU
  all    hold=gpu,fb,console,heap:  the same after a kexec with the locks held
  panic  hold=heap, then all four:  the panic report is complete on serial, location and backtrace included
         no lock held:              the report is on the screen as well
  fault  the same for a kernel fault outside panic!() (`fault.test`): hold=irqoff (a CPU that spins with interrupts
         masked; aarch64 cannot stop it and names it), all four locks, none. Nothing may be printed after the report:
         the other CPUs used to run on and their watchdog reported the halted one
  nested the same kernel fault, and the way out of it faults too (`stop.test_fault`): before anything is stopped (with a
         CPU stopped the hard way), in the report, and at both places. The other CPUs are stopped and the end is reached
  restart  panic=3 on a panic, panic=-1 on a fault: the report is complete first, then the machine boots again; also with
         every lock held by a stopped CPU, and (x86_64) when the reset itself faults (`stop.test_fault=restart`). (The
         fault part has the opposite: one of its boots runs with panic=0 and must stay.)

  fiq    hold=irqmask with stop.fiq=1 (aarch64, GICv3): a CPU that spins with interrupts masked is stopped too, by a
         kernel fault, a reboot and a power-off, and the report names none. Only with `--only fiq`: a machine with a
         GICv2 (KVM on a Pi 5) has no such interrupt, and there the part is a skip of its own in the summary of runtests

  cross  hold=panic (x86_64):       the reboot's stop NMI hits a CPU that is already panicking: it still reports
  resetlog  ramlog=<free RAM>:      after `reboot` the next boot prints the device hooks' lines as `[prevreset]`, once only
  keptlog  klog.keep=1:             the end of the kernel log is in the next boot's /proc/klog_prev (0400) and in
         /var/log/klog.persist.reset (0600) after a `reboot` and after a panic, and a cold boot and a kexec find none.
         A panic with every lock held by a stopped CPU, and a fault while the panic reports, are kept too

Every step with a hold also requires the kernel's own `[STOPTEST] cpuNN holds <locks>` line: without it nothing was tested.
"""
import glob
import os
import platform
import re
import shutil
import subprocess
import sys
import tempfile
import time

HERE = os.path.dirname(os.path.abspath(__file__))
REPO = os.environ.get("REPO", os.path.abspath(os.path.join(HERE, "../../..")))
sys.path.insert(0, HERE)
import hostclean  # noqa: E402
import imgclone  # noqa: E402

CALLER = os.environ.get("LEANDROS_RUN_ID", "")
RUN_ID = f"{CALLER}-stoplock" if CALLER else "stoplock"
os.environ["LEANDROS_RUN_ID"] = RUN_ID  # before driver: it names its sockets and logs at import
os.environ.pop("LEANDROS_NO_REBOOT", None)
import driver  # noqa: E402

DRV = [sys.executable, os.path.join(HERE, "driver.py")]
PUSH = [sys.executable, os.path.join(REPO, "scripts/pi-serial-push.py"), "--port", "unix:" + driver.SERIAL_SOCK]
ALL = "gpu,fb,console,heap"
KEPT = os.path.splitext(driver.SERIAL_FULL_LOG)[0] + "-failed-"  # + the case + ".log"
RES = []
CASES = ["gpu", "all", "panic", "fault", "nested", "restart", "cross", "resetlog", "keptlog", "fiq"]
SKIPPED = []


def verdict(name, ok, detail=""):
    RES.append((name, bool(ok)))
    print(f"[{'PASS' if ok else 'FAIL'}] {name} {detail}".rstrip(), flush=True)
    return ok


DEADLINE = float("inf")  # keptlog sets it: no wait goes past it


def left(secs):
    return max(5, min(secs, DEADLINE - time.time()))


def drv(*args, timeout=900):
    # A stop always gets its time: the machine must not outlive the test.
    try:
        p = subprocess.run(DRV + list(args), env=os.environ, capture_output=True, text=True, errors="replace",
                           timeout=timeout if args[0] == "stop" else left(timeout), cwd=REPO)
    except subprocess.TimeoutExpired:
        if DEADLINE == float("inf"):
            raise
        return 124, f"driver.py {args[0]}: no time left"
    return p.returncode, p.stdout + p.stderr


def log(mark=0):
    try:
        with open(driver.SERIAL_FULL_LOG, "rb") as f:
            f.seek(mark)
            return f.read().decode("latin-1")
    except OSError:
        return ""


def size():
    try:
        return os.path.getsize(driver.SERIAL_FULL_LOG)
    except OSError:
        return 0


def wait_for(cond, timeout):
    end = min(time.time() + timeout, DEADLINE)
    while time.time() < end:
        v = cond()
        if v:
            return v
        time.sleep(1)
    return cond()


def tail(text):
    return "; last: " + " | ".join(l.strip() for l in text.splitlines() if l.strip())[-300:]


def held(text, hold):
    return re.search(r"\[STOPTEST\] cpu\d\d holds " + re.escape(hold) + r"\r?\n", text) is not None


def stopped(text):
    """The stop took, and the kernel still printed its next line."""
    m = re.search(r"\[POWER\] other CPUs stopped: (\d+) of (\d+)", text)
    return m and m.group(1) == m.group(2) and int(m.group(1)) >= 1 and driver.full_log_has(text[m.end():], "[POWER] phase 6")


def missing(text, hold, stop=False):
    """What the kernel should have said and did not, in words; "" when all is there."""
    out = []
    if hold and not held(text, hold):
        near = [l.strip() for l in text.splitlines() if "STOPT" in l or hold in l and "cmdline" not in l and "stop.test_hold=" not in l]
        out.append(f"no whole line `[STOPTEST] cpuNN holds {hold}`" + (f", but {near[-1][:200]!r}" if near else ""))
    if stop and not stopped(text):
        near = [l.strip() for l in text.splitlines() if "CPUs stopped" in l or "[POWER] phase 6" in l]
        out.append("not every other CPU stopped, or nothing after it: " + (" | ".join(near)[-300:] or "no line about it"))
    return "; ".join(out)


class Vm:
    def __init__(self, arch, cmdline):
        self.arch, self.tmp = arch, tempfile.mkdtemp(prefix="stoplock-")
        hostclean.track(self.tmp)
        img, root = os.path.join(self.tmp, "boot.img"), os.path.join(self.tmp, "root.img")
        for src, dst in ((f"leandros-limine-{arch}.img", img), (f"f2fs-data0-{arch}.img", root)):
            imgclone.clone_file(os.path.join(REPO, src), dst)
        subprocess.run([os.path.join(REPO, "scripts/set-image-cmdline.sh"), img, cmdline], check=True, capture_output=True)
        os.environ.update({"LEANDROS_DISK_IMAGE": img, "LEANDROS_ROOT_IMAGE": root})

    def __enter__(self):
        drv("stop", timeout=120)
        self.rc, self.out = drv("start", self.arch)
        return self

    def __exit__(self, *_):
        try:
            drv("stop", timeout=120)
            keep_log()
        finally:
            shutil.rmtree(self.tmp, ignore_errors=True)


def keep_log():
    """The next case writes over the serial log, so a failed one keeps a copy. runtests puts every log of this run id
    into the evidence of a failed suite."""
    bad = next((n for n, v in RES[keep_log.seen:] if not v), None)
    keep_log.seen = len(RES)
    if bad and size():
        shutil.copyfile(driver.SERIAL_FULL_LOG, KEPT + re.sub(r"\W+", "-", bad) + ".log")


keep_log.seen = 0


def login(scale):
    return drv("login", "root", "root", str(int(left(120 * scale))), timeout=1200)[0] == 0


def send(cmd, arch, scale):
    try:
        driver.serial_run(cmd, timeout=15 * scale, arch=arch)
    except Exception:  # noqa: BLE001  (the shell dies with the system)
        pass


def reboot(name, arch, hold, scale):
    m = size()
    send("reboot", arch, scale)
    ok = wait_for(lambda: driver.full_log_has(log(m), "other CPUs stopped") and driver.full_log_has(driver.full_log_split(log(m), "other CPUs stopped")[1], "login:"), 150 * scale)
    t = log(m)
    # The next cycle writes over the log: say here which line is missing.
    why = missing(t, hold, True)
    if not verdict(f"{name} reboot", ok and not why, why if ok else "no login after the reboot; " + why + tail(t)):
        return False
    # The caller goes on with the power-off only when this is true: a skipped case has to show.
    return login(scale) or verdict(f"{name} login after the reboot", False, "power-off not tried")


def poweroff(name, arch, hold, scale):
    m = size()
    send("poweroff", arch, scale)
    wait_for(lambda: driver._qemu_pid() is None, 60 * scale)
    t = log(m)
    gone = driver._qemu_pid() is None
    why = missing(t, hold, True)
    return verdict(f"{name} poweroff", gone and not why, why if gone else "QEMU still runs; " + why + tail(t))


def kexec(name, arch, hold, append=""):
    env = dict(os.environ, LEANDROS_PI_SERIAL="unix:" + driver.SERIAL_SOCK, LEANDROS_PI_LOGIN="root:root")

    def push(*a):
        r = subprocess.run(PUSH + list(a), capture_output=True, text=True, errors="replace", env=env)
        return r.returncode, r.stdout + r.stderr
    rc, out = push("--timeout", str(int(left(120))), "--cmd",
                   f"/bin/kexec -l /boot/kexec --initrd=/boot/kexec-initrd --reuse-cmdline --append='kexec.gen=1 {append or 'stop.test_hold=' + hold}'")
    if rc != 0:
        return verdict(f"{name} kexec", False, "load: " + out.strip()[-200:])
    m = size()
    rc, out = push("--timeout", str(int(left(240))), "--kexec-exec", "kexec.gen=1")
    t = log(m)
    why = missing(t, hold)
    return verdict(f"{name} kexec", rc == 0 and not why, why if rc == 0 else f"no answer from the new kernel (push: {out.strip()[-200:]}); " + why + tail(t))


def stop_fiq(name, text):
    """Did the kernel turn the stop FIQ on? It says so either way, and no line is a failure. A GICv2 cannot have it."""
    m = re.search(r"\[GIC\] stop FIQ (on|off: [^\r\n]*)", text)
    said = m.group(1) if m else "no line about it"
    if said == "off: no GICv3" and re.search(r"\[GIC\] [^\r\n]*-> GICv2", text):
        SKIPPED.append("this machine has a GICv2, the stop FIQ needs a GICv3")
        print(f"[SKIP] {name}: {SKIPPED[-1]}", flush=True)
        return False
    return verdict(f"{name} stop FIQ on", said == "on", "" if said == "on" else said)


def cycle(name, arch, hold, with_kexec, extra=""):
    with Vm(arch, f"stop.test_hold={hold}{extra}") as vm:
        scale = driver.wait_scale(arch, "uefi")
        if not verdict(f"{name} boot", vm.rc == 0 and login(scale), "" if vm.rc == 0 else vm.out[-200:]):
            return
        if extra and not stop_fiq(name, log()):
            return
        if with_kexec and not kexec(name, arch, hold):
            return
        if reboot(name, arch, hold, scale):
            poweroff(name, arch, hold, scale)


def on_screen(text, ppm, cw=8, ch=16):
    """Is `text` a line of the console in the screenshot? Needs no font: 8x16 cells from column 0 match when two
    of them are equal exactly where the characters are, and the cell after the text is blank."""
    try:
        with open(ppm, "rb") as f:
            m = re.match(rb"P6\s+(\d+)\s+(\d+)\s+255\s", d := f.read())
    except OSError:
        return False
    if not m:
        return False
    w, h, px = int(m.group(1)), int(m.group(2)), d[m.end():]
    want = text + " "
    for y in range(0, h - ch + 1, ch):
        cells = [b"".join(px[((y + r) * w + c * cw) * 3:((y + r) * w + (c + 1) * cw) * 3] for r in range(ch))
                 for c in range(len(want))]
        blank = cells[-1] == cells[-1][:3] * (cw * ch)
        if blank and all((cells[i] == cells[j]) == (want[i] == want[j]) for i in range(len(want)) for j in range(i)):
            return True
    return False


def screen_check(name):
    d = tempfile.mkdtemp(prefix="stoplock-")
    hostclean.track(d)
    ppm = os.path.join(d, "screen.ppm")

    def shot():
        drv("screenshot", ppm, timeout=120)
        return on_screen("--- KERNEL PANIC ---", ppm)
    verdict(f"{name} on screen", wait_for(shot, 20))


def report_end(text):
    return re.compile(re.escape(text) + r".*?Location: .*?bt:( [0-9a-f]{16})+\r?\n-{20}", re.S)


def cross(name, arch):
    with Vm(arch, "stop.test_hold=panic") as vm:
        scale = driver.wait_scale(arch, "uefi")
        if not verdict(f"{name} boot", vm.rc == 0 and login(scale), "" if vm.rc == 0 else vm.out[-200:]):
            return
        m = size()
        send("reboot", arch, scale)
        end = report_end("stop.test_hold=panic: deliberate panic during the stop")
        ok = wait_for(lambda: end.search(log(m)), 60 * scale)
        t = log(m)
        verdict(f"{name} report complete", ok and not missing(t, "panic"), missing(t, "panic") if ok else "report not complete" + tail(t))


def panic(name, arch, hold):
    text = "panic.test: deliberate late panic"
    with Vm(arch, "panic.test=60000" + (f" stop.test_hold={hold}" if hold else "")):
        scale = driver.wait_scale(arch, "uefi")
        end = report_end(text)
        ok = wait_for(lambda: end.search(log()), 240 * scale)
        t = log()
        verdict(f"{name} report complete", ok and not missing(t, hold), missing(t, hold) if ok else "report not complete" + tail(t))
        if ok and not hold:
            screen_check(name)


def fault(name, arch, hold, extra=""):
    # panic=0 must keep the machine where it is; without the option it stays too.
    with Vm(arch, "fault.test=60000" + (" panic=0" if hold == "irqoff" else "") + (f" stop.test_hold={hold}" if hold else "") + extra):
        scale = driver.wait_scale(arch, "uefi")
        what = r"\*\*\* KERNEL EXCEPTION \*\*\*" if arch == "x86_64" else r"\[EXC\] EL1 Sync Fault!"
        end = re.compile(r"fault\.test: deliberate kernel fault.*?--- KERNEL PANIC ---.*?" + what
                         + r".*?bt:( [0-9a-f]{16})+\r?\n-{20}\r?\n", re.S)
        ok = wait_for(lambda: end.search(log()), 240 * scale)
        t = log()
        verdict(f"{name} report complete", ok and not missing(t, hold), missing(t, hold) if ok else "report not complete" + tail(t))
        if not ok:
            return
        named = driver.full_log_has(t, "CPUs that did not stop")
        verdict(f"{name} every CPU stopped or named", named == (hold == "irqoff" and arch == "aarch64"))
        m = end.search(t).end()
        time.sleep(15)
        # The board's reset policy and the log writer may still speak.
        late = [l for l in log()[m:].splitlines() if l.strip() and not l.startswith(("[WDT]", "[KLOG]"))]
        verdict(f"{name} nothing runs afterwards", not late, "; ".join(late[:2]))
        if not hold:
            screen_check(name)


def nested(name, arch, where, hold):
    """`begin`: both faults are reported. `report`: the second one, the first report is what broke. Both: neither."""
    with Vm(arch, f"fault.test=60000 stop.test_fault={where}" + (f" stop.test_hold={hold}" if hold else "")):
        scale = driver.wait_scale(arch, "uefi")
        end = re.compile(r"fault\.test: deliberate kernel fault.*?--- KERNEL PANIC ---(.*?)--- NESTED KERNEL PANIC ---\r?\n", re.S)
        m = wait_for(lambda: end.search(log()), 240 * scale)
        t = log()
        want = [a for w, a in (("begin", "fffffffffffff000"), ("begin", "ffffffffffffe000"), ("report", "ffffffffffffe000")) if where == w]
        gone = [a for a in want if m and a not in m.group(1).lower()]
        why = missing(t, hold) or (f"the report does not name {', '.join(gone)}" if gone else "")
        if not verdict(f"{name} reported", m and not why, why if m else "report not complete; " + why + tail(t)):
            return
        verdict(f"{name} every CPU stopped", not driver.full_log_has(t, "CPUs that did not stop"))
        time.sleep(15)
        late = [l for l in log()[m.end():].splitlines() if l.strip() and not l.startswith(("[WDT]", "[KLOG]"))]
        verdict(f"{name} nothing runs afterwards", not late, "; ".join(late[:2]))


def restart(name, arch, what, secs, hold="", broken=False):
    """panic=<s>: the report is complete, the log is saved, then the machine restarts and boots again."""
    with Vm(arch, f"{what}.test=60000 panic={secs}" + (f" stop.test_hold={hold}" if hold else "")
            + (" stop.test_fault=restart" if broken else "")):
        scale = driver.wait_scale(arch, "uefi")
        order = re.compile(r"--- KERNEL PANIC ---.*?\n-{20}\r?\n.*?\[PANIC\] restart in " + str(max(secs, 0))
                           + r" s.*?\[PANIC\] restarting"
                           + (r".*?--- NESTED KERNEL PANIC ---" if broken else "") + r".*?login:", re.S)
        ok = wait_for(lambda: order.search(log()), 420 * scale)
        t = log()
        verdict(f"{name} restarts after the report", ok and not missing(t, hold), missing(t, hold) if ok else "no report, restart and login in this order" + tail(t))


RAMLOG = {"x86_64": "0x0b000000", "aarch64": "0x4b000000"}


def resetlog(name, arch):
    """What the kernel says after its last flush to the disk reaches the next boot (kexec/prevlog.rs, on by itself on the Pi)."""
    with Vm(arch, f"ramlog={RAMLOG[arch]}") as vm:
        scale = driver.wait_scale(arch, "uefi")
        if not verdict(f"{name} boot", vm.rc == 0 and login(scale), "" if vm.rc == 0 else vm.out[-200:]):
            return
        verdict(f"{name} cold boot shows none", not driver.full_log_has(log(), "[prevreset]"))
        m = size()
        send("reboot", arch, scale)
        wait_for(lambda: re.search(r"\[prevreset\] end[\s\S]*login:", log(m)), 150 * scale)
        t = log(m)
        ok = re.search(r"\[prevreset\] [^\r\n]*device-shutdown: ", t) and re.search(r"\[prevreset\] end", t)
        verdict(f"{name} hooks in the next boot", bool(ok), "" if ok else tail(t))


def kept(text, kind):
    """The lines of the record that this boot found, without the tag; "" when there is none of this kind."""
    m = re.search(r"\[prevreset\] \[klog\.keep\] " + kind + r", record \d+: .*?\[prevreset\] end\r?\n", text, re.S)
    parts = (driver.full_log_split(l, "[prevreset] ") for l in m.group(0).splitlines()) if m else ()
    return "\n".join(p[1] for p in parts if p)


KEPT_NONE = "[prevreset] [klog.keep] no record"
KEPT_FILE = "/var/log/klog.persist.reset"
KEPT_SECS = 1500  # for the whole case; the farm stops the command after about 2500 s
# Free after a boot by the firmware and by kexec, and not the kernel's first choice (KEEP_AT in kernel/src/kexec/prevlog.rs).
KEPT_OTHER = {"x86_64": "0x30000000", "aarch64": "0x58000000"}


def kept_area(text):
    """Has the boot an area? None: it did not say yet. False: it is off, and nothing that follows can work."""
    m = re.search(r"\[early\] klog\.keep: (area at|no area, off)", text)
    return m and m.group(1) == "area at"


def no_area(name, text):
    why = [l.strip() for l in text.splitlines() if "[early] klog.keep:" in l]
    verdict(f"{name} has an area", False, "; ".join(why)[-600:] or "no `[early] klog.keep:` line")


def keptfiles(name, arch, scale, kind, line):
    """The record as root finds it after the login: the kernel's file and the copy on the disk."""
    r = driver.serial_run(f"for i in $(seq 30); do grep -q 'klog.keep. {kind}' {KEPT_FILE} && break; sleep 1; done; "
                          f"ls -l /proc/klog_prev {KEPT_FILE}; [ \"$(cat /proc/klog_prev)\" = \"$(cat {KEPT_FILE})\" ] && echo SAME; "
                          f"echo LINES=$(grep -c '{line}' {KEPT_FILE})", timeout=left(60 * scale), arch=arch)
    o = r["output"]
    ok = "-r--------" in o and "-rw-------" in o and "SAME" in o and re.search(r"LINES=[1-9]", o)
    return verdict(f"{name} in both files", ok, "" if ok else f"{r['status']}: {o[-400:]}")


def keptlog(name, arch):
    """The kernel log's end over a reset, one machine all the way: reboot, kexec, panic (kernel/src/keptlog.rs). The kernel
    after the kexec writes to another address than the boot after its panic would choose. False: no area, nothing to test."""
    with Vm(arch, "klog.keep=1 klog.persist=1") as vm:
        scale = driver.wait_scale(arch, "uefi")
        if not verdict(f"{name} boot", vm.rc == 0 and login(scale), "" if vm.rc == 0 else vm.out[-200:]):
            return True
        if not kept_area(log()):
            no_area(name, log())
            return False
        verdict(f"{name} cold boot finds none", driver.full_log_has(log(), KEPT_NONE))
        m = size()
        send("reboot", arch, scale)
        wait_for(lambda: re.search(r"\[klog\.keep\][\s\S]*\[prevreset\] end[\s\S]*login:", log(m)), 150 * scale)
        rec = kept(log(m), "shutdown")
        want = [w for w in ("device-shutdown: ", "[POWER] phase 6") if not driver.full_log_has(rec, w)]
        if not verdict(f"{name} reboot in the next boot", rec and not want, "" if rec and not want else f"missing {want}" + tail(log(m))):
            return True
        if not login(scale):
            verdict(f"{name} login after the reboot", False)
            return True
        keptfiles(name + " reboot", arch, scale, "shutdown", "device-shutdown: ")
        m = size()
        if not kexec(name, arch, "", f"panic.test=60000 panic=3 ramlog={KEPT_OTHER[arch]}"):
            return True
        if not kept_area(log(m)):
            no_area(name + " kexec", log(m))
            return True
        verdict(f"{name} read only once", driver.full_log_has(log(m), KEPT_NONE))
        wait_for(lambda: re.search(r"\[PANIC\] restarting[\s\S]*\[klog\.keep\][\s\S]*\[prevreset\] end[\s\S]*login:", log(m)), 300 * scale)
        panicked(f"{name} panic", log(m), "panic.test: deliberate late panic")
        moved = f"[klog.keep] the boot before wrote to {KEPT_OTHER[arch]}, this one takes "
        verdict(f"{name} panic found at another address", driver.full_log_has(log(m), moved), "" if driver.full_log_has(log(m), moved) else f"no line `{moved}...`")
        if login(scale):
            keptfiles(name + " panic", arch, scale, "panic", "panic.test: deliberate late panic")
        else:
            verdict(f"{name} login after the panic", False)
    return True


def panicked(name, text, what):
    """The boot after the panic shows its report, whole."""
    after = driver.full_log_split(text, "[PANIC] restarting")
    rec = kept(after[1] if after else text, "panic")
    ok = driver.full_log_has(rec, "--- KERNEL PANIC ---") and driver.full_log_has(rec, what) and ("NESTED" in what or re.search(r"bt:( [0-9a-f]{16})+", rec))
    verdict(f"{name} in the next boot", ok, "" if ok else tail(rec or text))


def keptpanic(name, arch, what, line, extra):
    if time.time() >= DEADLINE:
        verdict(name, False, f"not started: the {KEPT_SECS} s of this case are over")
        return
    with Vm(arch, f"klog.keep=1 {what}.test=60000 panic=3 {extra}"):
        scale = driver.wait_scale(arch, "uefi")
        wait_for(lambda: kept_area(log()) is False
                 or re.search(r"\[PANIC\] restarting[\s\S]*\[klog\.keep\][\s\S]*\[prevreset\] end[\s\S]*login:", log()), 420 * scale)
        t = log()
        if not kept_area(t):
            no_area(name, t)
            return
        panicked(name, t, line)
        if "stop.test_hold" in extra:
            why = missing(t, ALL)
            verdict(f"{name} locks were held", not why, why)


def main(argv):
    arch, only = os.environ.get("LEANDROS_TEST_ARCH", "aarch64"), [c for c in CASES if c != "fiq"]
    it = iter(argv)
    for a in it:
        if a in ("aarch64", "x86_64"):
            arch = a
        elif a == "--only":
            only = next(it).split(",")
            if not set(only) <= set(CASES):
                sys.exit(f"stoplocktest: no such case: {', '.join(sorted(set(only) - set(CASES)))}")
    for old in glob.glob(glob.escape(KEPT) + "*.log"):
        os.unlink(old)
    if "gpu" in only:
        cycle("gpu", arch, "gpu", False)
    if "all" in only:
        cycle("all", arch, ALL, True)
    if "panic" in only:
        panic("panic heap", arch, "heap")
        panic("panic all", arch, ALL)
        panic("panic free", arch, "")
    if "fault" in only:
        fault("fault irqoff", arch, "irqoff")
        fault("fault all", arch, ALL)
        fault("fault free", arch, "")
    if "nested" in only:
        nested("nested begin", arch, "begin", "irqoff" if arch == "x86_64" else ALL)
        nested("nested report", arch, "report", "")
        nested("nested both", arch, "begin,report", "")
    if "restart" in only:
        restart("restart panic", arch, "panic", 3)
        restart("restart fault", arch, "fault", -1)
        restart("restart all", arch, "panic", 1, hold=ALL)
        if arch == "x86_64":  # aarch64 has PSCI alone: a fault there ends in the hardware watchdog, or stays
            restart("restart broken", arch, "fault", -1, broken=True)
    if "fiq" in only and arch == "aarch64":
        cycle("fiq", arch, "irqmask", True, " stop.fiq=1")
        if not SKIPPED:
            fault("fiq fault", arch, "irqmask", " stop.fiq=1")
    if "cross" in only and arch == "x86_64":  # aarch64: the panicking CPU has the stop SGI masked
        cross("cross", arch)
    if "resetlog" in only:
        resetlog("resetlog", arch)
    if "keptlog" in only:
        global DEADLINE
        DEADLINE = time.time() + KEPT_SECS
        if keptlog("keptlog", arch):
            keptpanic("keptlog all", arch, "panic", "panic.test: deliberate late panic", f"stop.test_hold={ALL}")
            keptpanic("keptlog nested", arch, "fault", "--- NESTED KERNEL PANIC ---", "stop.test_fault=report")
        DEADLINE = float("inf")
    if only == ["fiq"] and arch != "aarch64":
        print(f"SKIP stoplocktest.py --only fiq: aarch64 only (this run is {arch})")
        return 0
    ok = bool(RES) and all(v for _, v in RES)
    if ok and SKIPPED and only == ["fiq"]:
        # runtests counts this line as a skip on an aarch64 KVM host alone. QEMU has a GICv3 everywhere else.
        print(f"stoplocktest: SKIP ({SKIPPED[0]})")
        return 0 if platform.machine() == "aarch64" else 1
    print(f"stoplocktest {arch}: {'PASS' if ok else 'FAIL ' + ', '.join(n for n, v in RES if not v)}")
    return 0 if ok else 1


if __name__ == "__main__":
    sys.exit(hostclean.run(main, sys.argv[1:]))
