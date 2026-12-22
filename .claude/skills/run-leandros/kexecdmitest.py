#!/usr/bin/env python3
"""kexecdmitest.py -- SMBIOS identity (/sys/class/dmi/id) survives kexec (x86_64, fake -smbios values).

gen0 boots from Limine (SMBIOS request), loads /boot/kexec, kexecs to gen1 (multiboot2, no Limine).
Both generations must show the same fake product/board/serial values, with serial and uuid mode 0400.
"""
import os
import subprocess
import sys

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
UUID = "12345678-1234-5678-1234-567812345678"
os.environ["LEANDROS_QEMU_EXTRA"] = (
    "-smbios type=1,manufacturer=FakeCo,product=FakeBox,version=v9,serial=FAKESERIAL42,"
    f"uuid={UUID},sku=FSKU,family=FFam "
    "-smbios type=2,manufacturer=FakeBoard,product=FB1,serial=FAKEBSERIAL")
import driver  # noqa: E402

REPO = driver.REPO_ROOT
PUSH = [sys.executable, os.path.join(REPO, "scripts/pi-serial-push.py"), "--port", "unix:" + driver.SERIAL_SOCK]
ENV = dict(os.environ, LEANDROS_PI_SERIAL="unix:" + driver.SERIAL_SOCK, LEANDROS_PI_LOGIN="root:root")
KX = "/bin/kexec -l /boot/kexec --initrd=/boot/kexec-initrd"
DRV = [sys.executable, os.path.join(HERE, "driver.py")]
D = "/sys/class/dmi/id"


def drv(*a, timeout=300):
    p = subprocess.run(DRV + list(a), capture_output=True, text=True, errors="replace", timeout=timeout, cwd=REPO)
    return p.returncode, p.stdout + p.stderr


def guest(cmd, timeout=120):
    r = subprocess.run(PUSH + ["--timeout", str(timeout), "--cmd", cmd], capture_output=True, text=True, errors="replace", env=ENV)
    return r.returncode, r.stdout + r.stderr


def main():
    if "x86_64" not in (sys.argv[1] if len(sys.argv) > 1 else "x86_64"):
        print("RESULT: SKIP (x86_64 only)")
        return 0
    fails = []

    def check(name, ok, detail=""):
        print(f"  {'ok  ' if ok else 'FAIL'} {name} {detail}", flush=True)
        if not ok:
            fails.append(name)

    files = ["product_name", "sys_vendor", "board_name", "product_serial", "board_serial", "product_uuid"]
    probe = "; ".join(f"echo DMI_{f}=$(cat {D}/{f})" for f in files) + "; " + \
        "; ".join(f"echo MODE_{f}=$(stat -c %a {D}/{f})" for f in ("product_serial", "product_uuid", "product_name"))
    want = {"DMI_product_name": "FakeBox", "DMI_sys_vendor": "FakeCo", "DMI_board_name": "FB1",
            "DMI_product_serial": "FAKESERIAL42", "DMI_board_serial": "FAKEBSERIAL", "DMI_product_uuid": UUID.upper(),
            "MODE_product_serial": "400", "MODE_product_uuid": "400", "MODE_product_name": "444"}

    def verify(gen):
        rc, out = guest(probe)
        got = {}
        for l in out.splitlines():
            if l.startswith(("DMI_", "MODE_")) and "=" in l:
                k, v = l.split("=", 1)
                got[k] = v.strip()
        check(f"{gen} dmi values + modes", got == want, repr({k: v for k, v in got.items() if want.get(k) != v}))

    try:
        rc, out = drv("start", "x86_64")
        check("boot gen0", rc == 0, out[-200:])
        rc, out = drv("login", "root", "root", "180", timeout=400)
        check("login gen0", rc == 0, out[-200:])
        verify("gen0")
        rc, out = guest(f"{KX} --reuse-cmdline --append='kexec.gen=1'")
        check("gen0 load", rc == 0, out.strip()[-80:])
        r = subprocess.run(PUSH + ["--timeout", "240", "--kexec-exec", "kexec.gen=1"], capture_output=True, text=True, errors="replace", env=ENV)
        check("gen0 -> gen1", r.returncode == 0, (r.stdout + r.stderr).strip()[-120:])
        verify("gen1")
    finally:
        try:
            drv("stop", timeout=60)
        except Exception:
            pass
    print("RESULT:", "PASS" if not fails else "FAIL " + ", ".join(fails))
    return 1 if fails else 0


if __name__ == "__main__":
    sys.exit(main())
