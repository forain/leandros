#!/usr/bin/env python3
"""NVMe over MSI-X (EC2 lane L8), tested on QEMU `-device nvme` (x86_64, and
aarch64 with a GICv3 ITS).

Two boots with the root file system on NVMe (LEANDROS_ROOTFS_BUS=nvme) and the
Amazon quirks forced (`nvme.quirks=amzn`, so the root is writable):

  * `nvme.msix=1`: the probe log names the vector, the first interrupt is
    logged, data read through a second controller matches, and the power-off
    statistics line `MSI-X interrupts since boot: N` shows N above the number
    of I/O commands the workload issued;
  * `nvme.msix=0`: the probe says polled and no interrupt line is printed
    (polled mode is the fallback and must keep working).

Each boot also runs a suspend cycle without the sleep (`/bin/suspendtest`): the driver shuts the controllers down and sets them
up again, a program that writes during it loses nothing, and the second controller still returns the right data.

Also prints the guest CPU ticks (/proc/stat) of the same read workload in both
modes (informational, not gated). An aarch64 guest without an ITS has no MSI-X:
skipped.

Usage: LEANDROS_RUN_ID=<lane> [LEANDROS_TEST_ARCH=aarch64] python3 nvmemsixtest.py
"""
import imgclone
import hashlib, os, re, subprocess, sys, time

HERE = os.path.dirname(os.path.abspath(__file__))
REPO = os.path.abspath(os.path.join(HERE, "..", "..", ".."))
DRV = [sys.executable, os.path.join(HERE, "driver.py")]
MIB = 1024 * 1024
BLOCKS = 2048
SCALE = 1.0  # guest-paced waits: 3 when the guest is emulated (driver.wait_scale)
# NVMEMSIX_IOPS=<n>: throttle the disk to n IOPS (EBS-like latency) for the CPU comparison.
THROTTLE = f",throttling.iops-total={os.environ['NVMEMSIX_IOPS']}" if os.environ.get("NVMEMSIX_IOPS") else ""
WORKLOAD = f"dd if=/dev/nvme1n1 bs=4k count={BLOCKS} 2>/dev/null | sha256sum"


def drv(*args, timeout=200, env=None):
    p = subprocess.run(DRV + list(args), capture_output=True, text=True, errors="replace",
                       timeout=timeout, env=env, cwd=REPO)
    return p.returncode, p.stdout + p.stderr


def serial_log(run_id):
    _, log = drv("log", timeout=30)
    try: log += open(f"/tmp/leandros-{run_id}-serial-full.log", errors="replace").read()
    except OSError: pass
    return log


def cpu_ticks(text):
    m = re.search(r"cpu\s+([\d ]+)", text)
    if not m: return None
    v = [int(x) for x in m.group(1).split()]
    return sum(v) - v[3] - (v[4] if len(v) > 4 else 0)   # all but idle / iowait


def no_its(arch, run_id):
    """aarch64: does the machine have no GICv3 ITS (a GICv2 KVM host, HVF)? Then there is no MSI-X. The kernel says nothing
    about an ITS then; one that is there but did not start is a failure, not a reason to skip."""
    import driver
    return arch == "aarch64" and not driver.full_log_has(serial_log(run_id), "[ITS] ")


def its_down(arch, run_id):
    """aarch64: the ITS of the machine is not in use."""
    import driver
    log = serial_log(run_id)
    return arch == "aarch64" and (not driver.full_log_has(log, "[ITS] ready") or driver.full_log_has(log, "ITS not used"))


def one_mode(arch, run_id, mode, img, want_hash, base, check):
    import driver
    boot_img = os.path.join(REPO, f"nvmemsix-{run_id}-{mode}-boot.img")
    if subprocess.run([*imgclone.CPC, base, boot_img]).returncode != 0:
        import shutil; shutil.copyfile(base, boot_img)
    subprocess.run([os.path.join(REPO, "scripts", "set-image-cmdline.sh"), boot_img,
                    f"nvme.quirks=amzn nvme.msix={mode}"], check=True, stdout=subprocess.DEVNULL)
    env = dict(os.environ)
    env["LEANDROS_DISK_IMAGE"] = boot_img
    env["LEANDROS_ROOTFS_BUS"] = "nvme"
    env["LEANDROS_QEMU_EXTRA"] = (
        f"-drive if=none,id=nv,format=raw,file={img}{THROTTLE} -device nvme,id=nvc,serial=msixtest "
        "-device nvme-ns,bus=nvc,drive=nv,nsid=1")
    cpu = None
    try:
        drv("stop", timeout=60)
        rc, out = drv("start", arch, timeout=900, env=env)
        if rc != 0:
            check(False, f"msix={mode}: boot", out); return None
        rc, out = drv("login", "root", "root", str(int(180 * SCALE)), timeout=900, env=env)
        if rc != 0:
            check(False, f"msix={mode}: login", out); return None
        if mode == "1" and no_its(arch, run_id): return "skip"
        if mode == "1" and its_down(arch, run_id):
            check(False, f"{mode}: the ITS of this machine did not start", "\n".join(l for l in serial_log(run_id).splitlines() if "[ITS]" in l)); return None
        log = serial_log(run_id)
        if mode == "1":
            check(re.search(r"\[NVME\] nvme\d+: MSI-X vector 0 -> (IDT vector|LPI)", log), "msix=1: probe names the vector")
            check(driver.full_log_has(log, "MSI-X) in"), "msix=1: I/O queue created in MSI-X mode")
        else:
            check(not driver.full_log_has(log, "MSI-X vector 0") and driver.full_log_has(log, ", polled) in"), "msix=0: polled")
        t0 = drv("run", "head -1 /proc/stat", "30", timeout=90)[1]
        out = drv("run", WORKLOAD, str(int(120 * SCALE)), timeout=200 * SCALE)[1]
        check(want_hash in out, f"msix={mode}: data through the controller is correct", out)
        t1 = drv("run", "head -1 /proc/stat", "30", timeout=90)[1]
        a, b = cpu_ticks(t0), cpu_ticks(t1)
        if a is not None and b is not None: cpu = b - a
        out = drv("run", "/bin/suspendtest", str(int(120 * SCALE)), timeout=200 * SCALE)[1]
        check("suspend nvme: ok" in out and re.search(r"resume nvme: ok.*set up again", out), f"msix={mode}: suspend and resume hooks ran", out)
        check("io_during: PASS" in out and "disk_after: PASS" in out, f"msix={mode}: the root works after the suspend cycle", out)
        out = drv("run", "echo 3 > /proc/sys/vm/drop_caches; " + WORKLOAD, str(int(120 * SCALE)), timeout=200 * SCALE)[1]
        check(want_hash in out, f"msix={mode}: data is correct after the suspend cycle", out)
        drv("run", "poweroff", "10", timeout=60)
        t_off = time.time()
        while True:  # the statistics line comes at power-off; with msix=0 there is none to wait for
            time.sleep(8)
            log = serial_log(run_id)
            if mode != "1" or driver.full_log_has(log, "MSI-X interrupts since boot:") or time.time() - t_off > 30 * SCALE: break
        m = re.findall(r"nvme\d+: MSI-X interrupts since boot: (\d+)", log)
        if mode == "1":
            check(m and max(int(x) for x in m) >= BLOCKS // 64, "msix=1: interrupt counter rose", str(m))
            check(driver.full_log_has(log, "first MSI-X interrupt"), "msix=1: first interrupt logged")
        else:
            check(not m and not driver.full_log_has(log, "first MSI-X interrupt"), "msix=0: no interrupts counted", str(m))
    finally:
        try: drv("stop", timeout=60)
        except subprocess.TimeoutExpired: pass
        try: os.unlink(boot_img)
        except OSError: pass
    return cpu


def main():
    global SCALE
    arch = os.environ.get("LEANDROS_TEST_ARCH") or "x86_64"
    sys.path.insert(0, HERE)
    import driver  # noqa: E402
    SCALE = driver.wait_scale(arch)
    run_id = os.environ.get("LEANDROS_RUN_ID", "x")
    img = os.path.join(REPO, f"nvmemsix-{run_id}.img")
    data = os.urandom(8 * MIB)
    open(img, "wb").write(data)
    want = hashlib.sha256(data[:BLOCKS * 4096]).hexdigest()
    base = os.environ.get("LEANDROS_DISK_IMAGE") or os.path.join(REPO, f"leandros-limine-{arch}.img")
    ok = True

    def check(cond, what, detail=""):
        nonlocal ok
        print(("ok   " if cond else "FAIL ") + what + ("" if cond else "  " + str(detail).strip()[-200:]))
        ok = ok and bool(cond)

    try:
        c1 = one_mode(arch, run_id, "1", img, want, base, check)
        if c1 == "skip":
            print("nvmemsixtest: SKIP (this aarch64 guest has no GICv3 ITS, so no MSI-X)")
            return 0
        c0 = one_mode(arch, run_id, "0", img, want, base, check)
        print(f"info: workload CPU ticks msix=1 {c1} vs polled {c0}")
    finally:
        try: os.unlink(img)
        except OSError: pass
    print("PASS nvmemsix" if ok else "FAIL nvmemsix")
    return 0 if ok else 1


if __name__ == "__main__":
    sys.exit(main())
