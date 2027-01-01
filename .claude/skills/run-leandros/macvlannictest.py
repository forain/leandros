#!/usr/bin/env python3
"""macvlannictest.py [aarch64|x86_64] [--keep] -- a MACVLAN link on a real NIC's driver: e1000e on QEMU's 82574L.

The NIC drops frames for other addresses than its own until the driver tells it not to, which it does for a MACVLAN link when
the boot option net.rxall=1 is set. Two boots of a copy of the image with LEANDROS_NIC=e1000e:
  refused   without the option `ip link add ... type macvlan` on eth0 fails (EOPNOTSUPP)
  made      with it the link is made, with a MAC address of its own
  answers   ping of the gateway through the link: its answers have the link's MAC address as destination
  below     eth0 still works beside it
  removed   the link goes, eth0 works on
With a kernel built with CONFIG_E1000E=m the same steps test the loadable driver.
Prints `macvlannic_<step>: PASS|FAIL`; exit 0 iff all pass. Run id `<caller>-macvlannic`.
"""
import imgclone
import os
import re
import shutil
import subprocess
import sys
import tempfile
import time

HERE = os.path.dirname(os.path.abspath(__file__))
REPO = os.environ.get("REPO", os.path.abspath(os.path.join(HERE, "../../..")))
DRV = os.path.join(HERE, "driver.py")
STEPS = ("refused", "made", "answers", "below", "removed")


def main(argv):
    arch = next((a for a in argv if a in ("aarch64", "x86_64")), None) or os.environ.get("LEANDROS_TEST_ARCH") or "aarch64"
    keep = "--keep" in argv
    caller = os.environ.get("LEANDROS_RUN_ID", "")
    tmp = tempfile.mkdtemp(prefix="macvlannic-")
    img = os.path.join(tmp, f"boot-{arch}.img")
    root = os.path.join(tmp, f"root-{arch}.img")
    os.environ.update({"LEANDROS_RUN_ID": f"{caller}-macvlannic" if caller else "macvlannic", "LEANDROS_DISK_IMAGE": img,
                       "LEANDROS_ROOT_IMAGE": root, "LEANDROS_NET": "user", "LEANDROS_NIC": "e1000e"})
    sys.path.insert(0, HERE)
    import driver  # noqa: E402
    scale = driver.wait_scale(arch, "uefi")
    res = {}

    def verdict(name, ok, detail=""):
        res[name] = ok
        print(f"macvlannic_{name}: {'PASS' if ok else 'FAIL'} {' | '.join(detail.split(chr(10)))[-300:]}".rstrip(), flush=True)

    def sh(c, t=60):
        r = driver.serial_run(c, timeout=t * scale, arch=arch)
        return r.get("rc"), r.get("output", "") or ""

    def stop():
        subprocess.run([sys.executable, DRV, "stop"], capture_output=True, timeout=120)

    def boot(line):
        """Start with the kernel options `line` and wait for eth0's address. An error text, or None."""
        stop()
        r = subprocess.run([os.path.join(REPO, "scripts/set-image-cmdline.sh"), img, line], capture_output=True, text=True, errors="replace")
        if r.returncode != 0:
            return f"command line: {r.stdout}{r.stderr}"
        for a, t in ((["start", arch], 900), (["login", "root", "root", str(int(120 * scale))], 1200)):
            r = subprocess.run([sys.executable, DRV, *a], capture_output=True, text=True, errors="replace", timeout=t)
            if r.returncode != 0:
                return f"{a[0]}: {r.stdout[-200:]}{r.stderr[-200:]}"
        end, nic = time.time() + 120 * scale, ""
        while time.time() < end:
            nic = sh("cat /proc/net/nic", 30)[1]
            if "driver: e1000e" in nic and "dhcp: bound" in nic:
                return None
            time.sleep(2)
        return f"no address on an e1000e NIC: {nic[-250:]}"

    def ping(dev=""):
        """Answers to three pings of the gateway, sent over `dev` only when it is given, and the output's end."""
        out = sh(f"/bin/busybox.static ping {'-I ' + dev if dev else ''} -c 3 -W 5 10.0.2.2 2>&1", 40)[1]
        m = re.search(r"(\d+) (?:packets )?received", out)
        return int(m.group(1)) if m else 0, out[-200:]

    try:
        for src, dst in ((f"leandros-limine-{arch}.img", img), (f"f2fs-data0-{arch}.img", root)):
            if subprocess.run([*imgclone.CPC, os.path.join(REPO, src), dst], capture_output=True).returncode != 0:
                imgclone.clone_file(os.path.join(REPO, src), dst)
        ip = "/bin/busybox.static ip"  # the image has no other
        add = f"{ip} link add link eth0 name mv0 type macvlan 2>&1"
        err = boot("")
        if err:
            verdict("refused", False, err)
            return 1
        rc, out = sh(add)
        gone = sh("test -e /sys/class/net/mv0")[0]
        verdict("refused", rc not in (0, None) and gone == 1 and re.search(r"not supported", out, re.I) is not None, f"rc={rc} {out}")
        err = boot("net.rxall=1")
        if err:
            verdict("made", False, err)
            return 1
        rc, out = sh(add)
        macs = re.findall(r"^((?:[0-9a-f]{2}:){5}[0-9a-f]{2})\s*$", sh("cat /sys/class/net/eth0/address /sys/class/net/mv0/address")[1], re.M)
        verdict("made", rc == 0 and len(macs) == 2 and macs[0] != macs[1], f"rc={rc} addresses {macs} {out}")
        # The ping is bound to the link: eth0 has the same network, and without that it is the one that sends.
        rc, out = sh(f"{ip} link set mv0 up && {ip} addr add 10.0.2.77/24 dev mv0 2>&1")
        n, pout = ping("mv0")
        got = sh("cat /sys/class/net/mv0/statistics/rx_packets")[1].strip()
        verdict("answers", rc == 0 and n == 3 and got.isdigit() and int(got) >= 3, f"address rc={rc} {out} {n}/3 answers, mv0 received {got} {pout if n != 3 else ''}")
        n, pout = ping()
        verdict("below", n == 3, f"{n}/3 answers through eth0 {pout if n != 3 else ''}")
        rc, out = sh(f"{ip} link del mv0 2>&1")
        gone = sh("test -e /sys/class/net/mv0")[0]
        n, pout = ping()
        verdict("removed", rc == 0 and gone == 1 and n == 3, f"rc={rc} {out} {n}/3 answers through eth0 after it")
    finally:
        try:
            shutil.copyfile(driver.SERIAL_FULL_LOG, f"/tmp/macvlannic-{arch}-serial.log")
        except Exception:  # noqa: BLE001
            pass
        if not keep:
            stop()
            shutil.rmtree(tmp, ignore_errors=True)
    ok = all(res.get(s) for s in STEPS)
    print(f"macvlannictest: {'PASS' if ok else 'FAIL'} {sum(map(bool, res.values()))}/{len(STEPS)} ({arch})", flush=True)
    return 0 if ok else 1


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
