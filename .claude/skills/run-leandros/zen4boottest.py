#!/usr/bin/env python3
"""Zen 4 desktop readiness (lane zen4boot, 2026-12-06): 32 CPUs on `-cpu host` under KVM.

Boots x86_64 with `-cpu host -smp 32,sockets=1,cores=16,threads=2` (the Ryzen 9
7950X topology; on a Zen 4 KVM host this is the real CPUID, incl. x2APIC) plus
the devices the desktop has: an NVMe namespace, a qemu-xhci controller and an
intel-hda codec. Two boots:

  * `apic.x2apic=0`: xAPIC (APIC IDs <= 254; under a hypervisor the default is now x2APIC);
  * `apic.x2apic=1`: x2APIC MSR mode, as when firmware hands over in x2APIC.

Each must report `[SMP] 32 CPUs online`, no CPU failed or parked, reach the
login prompt, and `nproc` must print 32. The NVMe controller, xHCI and HDA must
probe (log lines) or the test fails; they stand in for the real 1022:15b6/43f7
and 1022:15e3 functions (matched by PCI class, not by ID).

A third boot uses the settings of a first start on the real desktop, `nvme=off
wdt.fch=60`: the NVMe driver must leave the controller alone, and the AMD FCH
watchdog probe must find no such hardware and arm nothing (QEMU emulates no FCH
watchdog, so this shows only that the probe is inert elsewhere). In all three
boots the NVMe image, filled with a pattern, must come out byte for byte as it
went in.

Needs /dev/kvm on an x86_64 host (SKIP otherwise: TCG cannot do `-cpu host`).
x86_64 only. Usage: LEANDROS_RUN_ID=<lane> python3 zen4boottest.py
"""
import os, re, subprocess, sys, time
import driver

PATTERN = bytes(range(256)) * 4096      # 1 MiB
NVME_MIB = 64

HERE = os.path.dirname(os.path.abspath(__file__))
REPO = os.path.abspath(os.path.join(HERE, "..", "..", ".."))
DRV = [sys.executable, os.path.join(HERE, "driver.py")]
SMP = "32,sockets=1,cores=16,threads=2"


def drv(*args, timeout=200, env=None):
    p = subprocess.run(DRV + list(args), capture_output=True, text=True, errors="replace",
                       timeout=timeout, env=env, cwd=REPO)
    return p.returncode, p.stdout + p.stderr


def serial_log(run_id):
    _, log = drv("log", timeout=30)
    try: log += open(f"/tmp/leandros-{run_id}-serial-full.log", errors="replace").read()
    except OSError: pass
    return log


def untouched(path):
    with open(path, "rb") as f:
        return all(f.read(len(PATTERN)) == PATTERN for _ in range(NVME_MIB)) and not f.read(1)


def one_boot(run_id, tag, cmdline, mode, check, safe=False):
    import imgclone, shutil
    base = os.environ.get("LEANDROS_DISK_IMAGE") or os.path.join(REPO, "leandros-limine-x86_64.img")
    boot_img = os.path.join(REPO, f"zen4boot-{run_id}-{tag}-boot.img")
    nvm = os.path.join(REPO, f"zen4boot-{run_id}-{tag}-nvme.img")
    if subprocess.run([*imgclone.CPC, base, boot_img]).returncode != 0:
        shutil.copyfile(base, boot_img)
    with open(nvm, "wb") as f:
        for _ in range(NVME_MIB): f.write(PATTERN)
    if cmdline:
        subprocess.run([os.path.join(REPO, "scripts", "set-image-cmdline.sh"), boot_img, cmdline],
                       check=True, stdout=subprocess.DEVNULL)
    env = dict(os.environ)
    env["LEANDROS_DISK_IMAGE"] = boot_img
    env["LEANDROS_SMP"] = SMP
    env["LEANDROS_SND"] = "hda-duplex"
    # An AMD host needs topoext for threads=2; a later -cpu replaces the driver's.
    topo = "-cpu host,topoext=on " if os.uname().machine == "x86_64" and "AuthenticAMD" in open("/proc/cpuinfo").read() else ""
    env["LEANDROS_QEMU_EXTRA"] = (
        topo + f"-drive if=none,id=zn,format=raw,file={nvm} -device nvme,id=znc,serial=zen4boot "
        "-device nvme-ns,bus=znc,drive=zn,nsid=1 "
        "-device qemu-xhci,id=zxhci -device usb-kbd,bus=zxhci.0")
    try:
        drv("stop", timeout=60)
        rc, out = drv("start", "x86_64", timeout=400, env=env)
        if rc != 0:
            check(False, f"{tag}: boot", out); return
        rc, out = drv("login", "root", "root", "240", timeout=500, env=env)
        check(rc == 0, f"{tag}: reaches the login prompt and logs in", out)
        log = serial_log(run_id)
        m = re.search(r"\[SMP\] (\d+) CPUs online \((x2APIC|xAPIC)\)([^\n]*)", log)
        check(m and m.group(1) == "32", f"{tag}: [SMP] 32 CPUs online", m.group(0) if m else "no [SMP] line")
        check(m and m.group(2) == mode, f"{tag}: {mode} mode", m.group(0) if m else "")
        check(m and " failed" not in m.group(3) and "parked" not in m.group(3), f"{tag}: none failed/parked", m.group(0) if m else "")
        check(not re.search(r"(?i)panic|double fault|unhandled exception", log), f"{tag}: no panic/fault in the log")
        if safe:
            check(driver.full_log_has(log, "driver disabled by nvme.disable=1"), f"{tag}: NVMe driver disabled")
            check(driver.full_log_has(log, "[WDT] fch: no EFCH watchdog"), f"{tag}: FCH watchdog probe is inert")
            check(not driver.full_log_has(log, "[WDT] fch armed"), f"{tag}: FCH watchdog not armed")
        else:
            check(re.search(r"\[NVME\]|nvme\d+: PCI", log), f"{tag}: NVMe probed")
        rc, out = drv("run", "ls /dev/nvme* 2>/dev/null | wc -l", "30", timeout=90)
        want = r"0" if safe else r"[1-9]\d*"
        check(re.search(rf"^\s*{want}\s*$", out, re.M), f"{tag}: {'no' if safe else 'an'} NVMe device node", out)
        check(driver.full_log_has(log, "[XHCI]") and re.search(r"(?i)xhci.*(port|controller|HCIVERSION|bar)|\[XHCI\].*BAR", log), f"{tag}: xHCI probed")
        check(re.search(r"\[HDA\] controller 8086:", log), f"{tag}: HDA probed")
        rc, out = drv("run", "nproc", "30", timeout=90)
        check(re.search(r"^\s*32\s*$", out, re.M), f"{tag}: nproc = 32", out)
        rc, out = drv("run", "grep -c ^processor /proc/cpuinfo", "30", timeout=90)
        check(re.search(r"^\s*32\s*$", out, re.M), f"{tag}: /proc/cpuinfo lists 32 processors", out)
        rc, out = drv("run", "grep -c '^cpu[0-9]' /proc/stat", "30", timeout=90)
        check(re.search(r"^\s*32\s*$", out, re.M), f"{tag}: /proc/stat has 32 cpuN lines", out)
        rc, out = drv("run", "cat /sys/devices/system/cpu/online", "30", timeout=90)
        check(re.search(r"^0-31\s*$", out, re.M), f"{tag}: sysfs cpu/online is 0-31", out)
        drv("run", "poweroff", "10", timeout=60)
        time.sleep(5)
        drv("stop", timeout=60)
        check(untouched(nvm), f"{tag}: the NVMe disk is byte for byte unchanged")
    finally:
        try: drv("stop", timeout=60)
        except subprocess.TimeoutExpired: pass
        for p in (boot_img, nvm):
            try: os.unlink(p)
            except OSError: pass


def main():
    if os.environ.get("LEANDROS_TEST_ARCH") == "aarch64":
        print("SKIP zen4boot: x86_64-only"); return 0
    if not (os.access("/dev/kvm", os.R_OK | os.W_OK) and os.uname().machine == "x86_64"):
        print("SKIP zen4boot: needs /dev/kvm on an x86_64 host (-cpu host)"); return 0
    run_id = os.environ.get("LEANDROS_RUN_ID", "x")
    ok = True

    def check(cond, what, detail=""):
        nonlocal ok
        print(("ok   " if cond else "FAIL ") + what + ("" if cond else "  " + str(detail).strip()[-200:]))
        ok = ok and bool(cond)

    one_boot(run_id, "xapic", "apic.x2apic=0", "xAPIC", check)
    one_boot(run_id, "x2apic", "apic.x2apic=1", "x2APIC", check)
    one_boot(run_id, "firststart", "apic.x2apic=1 nvme=off wdt.fch=60", "x2APIC", check, safe=True)
    print("PASS zen4boot" if ok else "FAIL zen4boot")
    return 0 if ok else 1


if __name__ == "__main__":
    sys.exit(main())
