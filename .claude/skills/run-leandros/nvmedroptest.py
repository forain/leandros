#!/usr/bin/env python3
"""NVMe lost-interrupt watchdog (lane nvmepark), QEMU `-device nvme` over MSI-X (x86_64, and aarch64 with a GICv3 ITS).

Two boots with the Amazon quirks forced and `nvme.dropirq=3` (the I/O MSI-X handler skips its reap on every
3rd interrupt, as if the interrupt were lost):

  * `nvme.park=untimed` (opt-in): the read must still finish with the exact data, /proc/nvme `wd` must show
    rescues > 0 (the 2 ms watchdog reaped what the interrupt did not), and the controller's slowest command
    (`max_ns`) stays far below the 30 s I/O timeout;
  * `nvme.park=timed` (the default): same workload, no watchdog thread (wd off), the 2 ms timed park recovers.

An aarch64 guest without an ITS has no MSI-X: skipped.

Usage: LEANDROS_RUN_ID=<lane> [LEANDROS_TEST_ARCH=aarch64] python3 nvmedroptest.py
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
    knobs = f"nvme.park={mode}"
    boot_img = os.path.join(REPO, f"nvmedrop-{run_id}-{mode}-boot.img")
    if subprocess.run([*imgclone.CPC, base, boot_img]).returncode != 0:
        import shutil; shutil.copyfile(base, boot_img)
    subprocess.run([os.path.join(REPO, "scripts", "set-image-cmdline.sh"), boot_img,
                    f"nvme.quirks=amzn nvme.msix=1 nvme.dropirq=3 {knobs}"], check=True, stdout=subprocess.DEVNULL)
    env = dict(os.environ)
    env["LEANDROS_DISK_IMAGE"] = boot_img
    env["LEANDROS_ROOTFS_BUS"] = "nvme"
    env["LEANDROS_QEMU_EXTRA"] = (
        f"-drive if=none,id=nv,format=raw,file={img}{THROTTLE} -device nvme,id=nvc,serial=droptest "
        "-device nvme-ns,bus=nvc,drive=nv,nsid=1")
    try:
        drv("stop", timeout=60)
        rc, out = drv("start", arch, timeout=900, env=env)
        if rc != 0:
            check(False, f"{mode}: boot", out); return None
        rc, out = drv("login", "root", "root", str(int(180 * SCALE)), timeout=900, env=env)
        if rc != 0:
            check(False, f"{mode}: login", out); return None
        if no_its(arch, run_id): return "skip"
        if its_down(arch, run_id):
            check(False, f"{mode}: the ITS of this machine did not start", "\n".join(l for l in serial_log(run_id).splitlines() if "[ITS]" in l)); return None
        t_start = time.time()
        out = drv("run", WORKLOAD, str(int(120 * SCALE)), timeout=200 * SCALE)[1]
        el = time.time() - t_start
        check(want_hash in out, f"{mode}: data correct with every 3rd interrupt lost", out)
        check(el < 90 * SCALE, f"{mode}: workload finished in {el:.0f} s (no hang)", el)
        pn = drv("run", "cat /proc/nvme", "30", timeout=90)[1]
        m = re.search(r"nvme(\d+) wd on (\d) park (\w+) ticks (\d+) rescues (\d+) dropirq (\d+)", pn)
        check(m, f"{mode}: /proc/nvme has the wd line", pn)
        if m:
            check(m.group(3) == mode and m.group(6) == "3", f"{mode}: knobs applied", m.group(0))
            if mode == "untimed":
                check(int(m.group(5)) > 0, f"{mode}: watchdog rescued lost completions", m.group(0))
            else:
                check(m.group(2) == "0", f"{mode}: no watchdog thread started", m.group(0))
        for mm in re.finditer(r"nvme(\d+) reads [^\n]*?max_ns (\d+)", pn):
            # Test disk (nvme1, its image is small and cached): 200 ms (emulated: 600). Root disk (nvme0): its maximum covers the whole
            # boot and its image is read from the host's own disk, which stalls for 250 ms while the host is short of memory.
            # Both stay far below the 30 s I/O timeout that a lost completion without a rescue would run into.
            ctrl, us = mm.group(1), int(mm.group(2)) // 1000
            lim = int((2000 if ctrl == "0" else 200) * SCALE)
            check(us < lim * 1000, f"{mode}: nvme{ctrl}: slowest command {us} us < {lim} ms", mm.group(0))
    finally:
        try: drv("stop", timeout=60)
        except subprocess.TimeoutExpired: pass
        try: os.unlink(boot_img)
        except OSError: pass


def main():
    global SCALE
    arch = os.environ.get("LEANDROS_TEST_ARCH") or "x86_64"
    sys.path.insert(0, HERE)
    import driver  # noqa: E402
    SCALE = driver.wait_scale(arch)
    run_id = os.environ.get("LEANDROS_RUN_ID", "x")
    img = os.path.join(REPO, f"nvmedrop-{run_id}.img")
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
        if one_mode(arch, run_id, "untimed", img, want, base, check) == "skip":
            print("nvmedroptest: SKIP (this aarch64 guest has no GICv3 ITS, so no MSI-X)")
            return 0
        one_mode(arch, run_id, "timed", img, want, base, check)
    finally:
        try: os.unlink(img)
        except OSError: pass
    print("PASS nvmedrop" if ok else "FAIL nvmedrop")
    return 0 if ok else 1


if __name__ == "__main__":
    sys.exit(main())
