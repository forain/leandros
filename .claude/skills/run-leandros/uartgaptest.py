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

    LEANDROS_RUN_ID=x python3 uartgaptest.py
"""
import os
import re
import subprocess
import sys
import threading
import time

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
# SELF_BOOTS: one fresh VM per sample, under our own run id (as reboottest.py).
os.environ["LEANDROS_RUN_ID"] = f"{os.environ.get('LEANDROS_RUN_ID', 'x')}-uartgap"
os.environ.pop("LEANDROS_NO_REBOOT", None)
import driver  # noqa: E402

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
        r = driver.serial_run("cat /proc/sysstat", timeout=30, arch=arch, ser=ser)
        out = r.get("output", "")
        m = re.search(r"# uart txgap_us (\d+) irqlate_us (\d+) rescued (\d+) overruns (\d+)", out)
        return m, out
    finally:
        ser.close()


def reboot(arch):
    """Stop any VM of our run id, boot a fresh one and log in."""
    drv = os.path.join(HERE, "driver.py")
    env = dict(os.environ)
    arch = arch or "aarch64"
    subprocess.run([sys.executable, drv, "stop"], env=env, capture_output=True, timeout=120)
    r = subprocess.run([sys.executable, drv, "start", arch], env=env, capture_output=True, text=True, errors="replace", timeout=900)
    if r.returncode != 0:
        return False
    lg = subprocess.run([sys.executable, drv, "login", "root", "root", str(int(120 * driver.wait_scale(arch, "uefi")))],
                        env=env, capture_output=True, text=True, errors="replace", timeout=1200)
    return lg.returncode == 0


def main():
    arch = os.environ.get("LEANDROS_TEST_ARCH")
    fails = []
    # txgap_us is wall time between UART FIFO writes: under TCG the host
    # scheduler/translation stalls dominate it (aarch64 TCG box 1656us, Mac
    # 10856us, both with 0 overruns), so only KVM guests are held
    # to the FIFO budget; every guest must still lose no byte (overruns 0).
    tcg = driver.accel_kind(arch) != "kvm"  # HVF on a shared Mac is as noisy as TCG (9347us seen)
    # On KVM a descheduled vCPU inflates txgap (Pi 5: 3/18 runs over the
    # bound, overruns always 0), so the gate is the MINIMUM over up to 3
    # boots: a host-noise outlier cannot fail it, a real regression slows all.
    # overruns 0 gates EVERY boot.
    samples = []
    ok = True
    for attempt in range(3):
        if not reboot(arch):
            ok = False
            print("uartgap_txgap_bounded: FAIL (re-boot for re-measure failed)")
            break
        m, out = measure(arch)
        # the PL011 gap counter is aarch64-only (x86 reads 0)
        good = m is not None and (int(m.group(1)) > 0 or arch != "aarch64") and m.group(4) == "0"
        if not good:
            ok = False
            print(f"uartgap_txgap_bounded: FAIL ({m.group(0) if m else 'no # uart line: ' + out.strip()[-200:]})")
            break
        samples.append(int(m.group(1)))
        if tcg or int(m.group(1)) <= LIMIT_US:
            break
    subprocess.run([sys.executable, os.path.join(HERE, "driver.py"), "stop"], env=dict(os.environ), capture_output=True, timeout=120)
    if ok:
        mn = min(samples)
        ok = tcg or mn <= LIMIT_US
        print(f"uartgap_txgap_bounded: {'PASS' if ok else 'FAIL'} "
              f"(txgap min={mn} samples={samples}, overruns 0, limit {'none (not KVM)' if tcg else LIMIT_US})")
    if not ok:
        fails.append("txgap")
    print("uartgap", "FAIL" if fails else "PASS")
    return 1 if fails else 0


if __name__ == "__main__":
    sys.exit(main())
