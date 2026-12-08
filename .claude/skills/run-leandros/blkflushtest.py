#!/usr/bin/env python3
"""blkflushtest.py [aarch64|x86_64] [--dev virtio|nvme] [--iters N]

Block-layer durability (lane blkflush): an fsync acknowledged to the caller must
survive a hard kill of the machine, and the driver must really negotiate/issue the
device's flush. Fresh 64 MiB f2fs volume on an extra disk with `cache=writeback`
(virtio-blk: VIRTIO_BLK_F_FLUSH negotiated, T_FLUSH sent; nvme: VWC=1, Flush + FUA).
Each iteration boots, mounts, checks the previous iteration's claim, runs
`f2fstest commitunk` (sync, then create + fsync a file, print CLAIM) and SIGKILLs
QEMU right after the claim. The last boot scans once more. The driver log must show
the negotiated flush (virtio) / the first Flush and FUA write (nvme).
Exit 0 iff every claim survived and the log lines were present.
"""
import imgclone
import os
import hostclean
import signal
import subprocess
import sys
import time

HERE = os.path.dirname(os.path.abspath(__file__))
REPO = os.path.abspath(os.path.join(HERE, "..", "..", ".."))
LABEL = "blkfl-test"

caller = os.environ.get("LEANDROS_RUN_ID", "")
os.environ["LEANDROS_RUN_ID"] = f"{caller}-blkfl" if caller else "blkfl"
os.environ.pop("LEANDROS_USB_STICK", None)
sys.path.insert(0, HERE)
import driver  # noqa: E402


def stop_caller_vm(caller):
    """Under `runtests host:` the caller's VM holds the root image write lock."""
    if caller:
        subprocess.run([sys.executable, os.path.join(HERE, "driver.py"), "stop"],
                       env=dict(os.environ, LEANDROS_RUN_ID=caller), capture_output=True, timeout=120)


def relabel(img):
    name = LABEL.encode("utf-16-le")
    with open(img, "r+b") as f:
        for base in (0, 4096):
            f.seek(base + 1024 + 124)
            f.write(name + bytes(1024 - len(name)))


def main(argv):
    stop_caller_vm(caller)
    arch = os.environ.get("LEANDROS_TEST_ARCH", "aarch64")
    extra_cmd = ""
    dev = "virtio"
    iters = 3
    i = 0
    while i < len(argv):
        if argv[i] in ("aarch64", "x86_64"):
            arch = argv[i]
        elif argv[i] == "--cmdline":
            extra_cmd = argv[i + 1]; i += 1
        elif argv[i] == "--dev":
            dev = argv[i + 1]; i += 1
        elif argv[i] == "--iters":
            iters = int(argv[i + 1]); i += 1
        else:
            sys.exit(__doc__)
        i += 1
    if dev == "nvme" and "nvme.rw=1" not in extra_cmd:
        extra_cmd = (extra_cmd + " nvme.rw=1").strip()
    out = os.environ.get("BLKFL_OUT", f"/tmp/blkfl-{dev}-{arch}{('-' + caller) if caller else ''}")
    os.makedirs(out, exist_ok=True)
    hostclean.track(out, glob="/tmp/blkfl-*")
    img = os.path.join(out, "bf.img")
    if os.path.exists(img):
        os.unlink(img)
    subprocess.run([sys.executable, os.path.join(REPO, "scripts", "mkfs-f2fs-home.py"), "create", img,
                    "--size", "64M"], check=True, stdout=subprocess.DEVNULL)
    relabel(img)
    if dev == "nvme":
        dv = "-device nvme,id=nvc,serial=blkfl -device nvme-ns,bus=nvc,drive=cmdisk,nsid=1"
    else:
        pci = "virtio-blk-pci,drive=cmdisk" + (",disable-legacy=on" if arch == "aarch64" else "")
        dv = f"-device {pci}"
    os.environ["LEANDROS_QEMU_EXTRA"] = (os.environ.get("LEANDROS_QEMU_EXTRA", "") +
                                         f" -drive if=none,id=cmdisk,format=raw,cache=writeback,file={img} {dv}").strip()
    src = os.path.join(REPO, f"leandros-limine-{arch}.img")
    boot_copy = os.path.join(out, f"boot-{arch}.img")
    fails = []

    def boot(cmdline):
        if os.path.exists(boot_copy):
            os.unlink(boot_copy)
        if cmdline:
            subprocess.run([*imgclone.CPC, src, boot_copy], check=False, stderr=subprocess.DEVNULL)
            if not os.path.exists(boot_copy):
                import shutil
                shutil.copyfile(src, boot_copy)
            subprocess.run([os.path.join(REPO, "scripts", "set-image-cmdline.sh"), boot_copy, cmdline],
                           check=True, stdout=subprocess.DEVNULL)
            os.environ["LEANDROS_DISK_IMAGE"] = boot_copy
        else:
            os.environ.pop("LEANDROS_DISK_IMAGE", None)
        driver.cmd_start(arch)
        driver.cmd_login("root", "root", timeout=int(90 * driver.wait_scale(arch)))

    def run(c, t=120):
        return driver.serial_run(c, timeout=t, arch=arch)["output"]

    def check(name, cond, detail=""):
        print(f"{name}: {'PASS' if cond else 'FAIL'} {detail}", flush=True)
        if not cond:
            fails.append(name)

    mnt = "mkdir -p /mnt/cm && mount -t f2fs LABEL=blkfl-test /mnt/cm && echo MOUNT_OK"
    for it in range(iters + 1):
        boot(extra_cmd)
        r = run(mnt, 120)
        check(f"iter{it}: mount", "MOUNT_OK" in r, r[-100:])
        if "MOUNT_OK" not in r:
            driver.cmd_stop()
            break
        if it > 0:
            s = run("/bin/f2fstest commitscan /mnt/cm", 60)
            check(f"iter{it}: acknowledged fsync of iter{it - 1} survived the kill", "SCAN b ok" in s, s.strip()[-80:])
        if it == iters:
            run("umount /mnt/cm", 60)
            driver.cmd_stop()
            break
        ser = driver._Serial()
        try:
            ser.pump(0.2)
            start = len(ser.buf)
            driver._type_line(ser, "/bin/f2fstest commitunk /mnt/cm", 10.0 * driver.wait_scale(arch))
            ser.pump(120, until=lambda b: b"CLAIM b" in b[start:] or b"FAIL" in b[start:] or b"FSYNC b err" in b[start:])
            text = driver._lrc_clean(ser.buf[start:], True)
        finally:
            ser.close()
        if it == 0:
            log = run("dmesg | grep -v 'Kernel command line' | grep -E 'F_FLUSH|first FUA|first Flush|write-through' | head", 30)
            print("  driver log: " + " | ".join(l.strip() for l in log.splitlines() if l.strip())[-300:], flush=True)
            if dev == "virtio":
                check("virtio-blk negotiated F_FLUSH", "F_FLUSH negotiated" in log, log.strip()[-120:])
            else:
                check("nvme sent a Flush command", "first Flush command" in log, log.strip()[-120:])
                check("nvme set FUA on a write", "first FUA write" in log, log.strip()[-120:])
        pid = driver._qemu_pid()
        if pid:
            os.kill(pid, signal.SIGKILL)
            time.sleep(1)
        driver.cmd_stop()
        check(f"iter{it}: the fsync was acknowledged", "CLAIM b" in text, text.strip()[-80:])
    print("blkflushtest: " + ("PASS" if not fails else f"FAIL {fails}"))
    return 0 if not fails else 1


if __name__ == "__main__":
    sys.exit(hostclean.run(main, sys.argv[1:]))
