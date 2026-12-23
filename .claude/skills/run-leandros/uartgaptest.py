#!/usr/bin/env python3
"""uartgaptest.py -- console output must not starve serial RX (openbugs #101).

Console writes run with IRQs masked. On the Pi 5 a long one (brush redrawing
its line, a framebuffer scroll + full-screen blit) outlasted the PL011's
32-byte RX FIFO (~2.8 ms at 115200) and a fast-typed line lost ~25 bytes.
QEMU never overruns (the chardev back-pressures), so this asserts on the
kernel's own measurement instead: /proc/sysstat `# uart txgap_us N` is the
longest stretch of any console write without an RX service point. While
the guest floods the console (thousands of lines, so the framebuffer
console scrolls), the host pastes a long line at full speed.

That stretch is wall time, and on a busy host it also holds the time in which
the host did not run the guest's CPU (Pi 5: 1.7-7 ms on an idle kernel, always
0 overruns). So the kernel (`uart.gapcyc=1`) also counts the CPU cycles of the
stretch: under KVM the counter stands still while the guest does not run. The
limit holds for this part, `txgap_cpu_us`, on every boot. One more boot
(`uart.gaptest=6000`: one console write spins 6 ms) proves that a late kernel
goes over the limit.

    LEANDROS_RUN_ID=x python3 uartgaptest.py
"""
import os
import re
import shutil
import subprocess
import sys
import tempfile
import threading
import time

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
SELF_BOOTS = True  # one fresh VM per sample, under our own run id (as reboottest.py).
os.environ["LEANDROS_RUN_ID"] = f"{os.environ.get('LEANDROS_RUN_ID', 'x')}-uartgap"
os.environ.pop("LEANDROS_NO_REBOOT", None)
import driver  # noqa: E402
import imgclone  # noqa: E402

REPO = os.path.abspath(os.path.join(HERE, "..", "..", ".."))
TMP = tempfile.mkdtemp(prefix="uartgap-", dir=os.environ.get("FFSESSION_OUT") or None)

LIMIT_US = 1500  # half the FIFO's 2.8 ms
PASTE = b"#" + bytes((ord("a") + i % 26) for i in range(199)) + b"\r"


def measure(arch):
    """One boot: flood + paste, return (match-or-None, output)."""
    ser = driver._Serial()
    try:
        box = {}

        def guest():
            box["r"] = driver.serial_run("i=0; while [ $i -lt 3000 ]; do echo flood line $i; i=$((i+1)); done", timeout=120, arch=arch, ser=ser)

        t = threading.Thread(target=guest, daemon=True)
        start = len(ser.buf)
        t.start()
        end = time.time() + 60
        while t.is_alive() and time.time() < end and b"flood line 200" not in ser.buf[start:]:
            time.sleep(0.02)
        ser.send(PASTE)
        t.join(110)
        d = driver.serial_run("dmesg | grep 'gapcyc: '", timeout=30, arch=arch, ser=ser).get("output", "")
        print("  " + " / ".join(ln.strip()[:160] for ln in d.splitlines() if "gapcyc: pmcr" in ln))
        r = driver.serial_run("cat /proc/sysstat", timeout=30, arch=arch, ser=ser)
        out = r.get("output", "")
        m = re.search(r"# uart txgap_us (\d+) irqlate_us (\d+) rescued (\d+) overruns (\d+) txgap_cpu_us (\d+)", out)
        return m, out
    finally:
        ser.close()


def reboot(arch, cmdline):
    """Stop any VM of our run id, boot a fresh one with `cmdline` and log in."""
    drv = os.path.join(HERE, "driver.py")
    env = dict(os.environ)
    img = os.path.join(TMP, "boot.img")
    if os.path.exists(img):
        os.unlink(img)
    src = os.environ.get("LEANDROS_DISK_IMAGE") or os.path.join(REPO, f"leandros-limine-{arch}.img")
    if subprocess.run([*imgclone.CPC, src, img], stderr=subprocess.DEVNULL).returncode != 0:
        shutil.copyfile(src, img)
    subprocess.run([os.path.join(REPO, "scripts", "set-image-cmdline.sh"), img, cmdline], check=True, stdout=subprocess.DEVNULL)
    env["LEANDROS_DISK_IMAGE"] = img
    subprocess.run([sys.executable, drv, "stop"], env=env, capture_output=True, timeout=120)
    r = subprocess.run([sys.executable, drv, "start", arch], env=env, capture_output=True, text=True, errors="replace", timeout=900)
    if r.returncode != 0:
        return False
    lg = subprocess.run([sys.executable, drv, "login", "root", "root", str(int(120 * driver.wait_scale(arch, "uefi")))],
                        env=env, capture_output=True, text=True, errors="replace", timeout=1200)
    return lg.returncode == 0


def main():
    arch = os.environ.get("LEANDROS_TEST_ARCH") or "aarch64"
    try:
        return checks(arch)
    finally:
        subprocess.run([sys.executable, os.path.join(HERE, "driver.py"), "stop"], env=dict(os.environ), capture_output=True, timeout=120)
        shutil.rmtree(TMP, ignore_errors=True)


def checks(arch):
    # Without KVM the cycle counter does not leave out the host's share (TCG), or there is none (HVF): no limit
    # there, but every guest must still lose no byte (overruns 0). x86 has no PL011 and reads 0.
    timed = arch == "aarch64" and driver.accel_kind(arch) == "kvm"
    # normal boots: 2 (each must hold); then the boot with a kernel that is late on purpose
    boots = [("txgap_bounded", "uart.gapcyc=1", False)] * (2 if timed else 1)
    if timed:
        boots.append(("txgap_detects_late_kernel", "uart.gapcyc=1 uart.gaptest=6000", True))
    fails = []
    for name, cmdline, late in boots:
        if not reboot(arch, cmdline):
            print(f"uartgap_{name}: FAIL (boot)")
            fails.append(name)
            continue
        m, out = measure(arch)
        if m is None:
            print(f"uartgap_{name}: FAIL (no # uart line: {out.strip()[-200:]})")
            fails.append(name)
            continue
        wall, cpu, overruns = int(m.group(1)), int(m.group(5)), int(m.group(4))
        ok = overruns == 0 and (wall > 0 or arch != "aarch64")
        if timed:
            ok = ok and cpu > 0 and (cpu > LIMIT_US if late else cpu <= LIMIT_US)
        want = "none" if not timed else f"over {LIMIT_US}" if late else f"at most {LIMIT_US}"
        print(f"uartgap_{name}: {'PASS' if ok else 'FAIL'} (longest gap: kernel {cpu} us, wall {wall} us; "
              f"overruns {overruns}; kernel part must be: {want})")
        if not ok:
            fails.append(name)
    print("uartgap", "FAIL" if fails else "PASS")
    return 1 if fails else 0


if __name__ == "__main__":
    sys.exit(main())
