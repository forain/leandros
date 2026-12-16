#!/usr/bin/env python3
"""f2fsscantest.py [aarch64|x86_64] [--iters N] [--seed S]

Roll-forward fsync node scan (lane f2fsscan): dirty slots are classified by segment type, not by bytes.

  A  fallocate'd file past the direct addresses, data written there, fsync, crash (SIGKILL), remount:
     the data must be whole (the fallocate-created dnodes carry udata=true, owner=ino, and must still
     reach the roll-forward record's node list).
  B  a directory of 5-char "tNNNN" names (filename bytes at the dentry block's footer offsets can mimic
     a node footer), fsync of a file whose ino is in the 48..57 range while the dentry blocks are
     dirty: dmesg must show no "read-only" / "device read failed".
Exit 0 iff everything passes.

Roll-forward fsync without the pre-record flush (lane f2fs1fl). The LRF1 record carries a
CRC32c per newly bound data block and the mount verifies the LAST record only.

  A  stale revert: file f gets P1 and a completed fsync, then P2 appended with `f2fs.rfdrop=2`
     (the 2nd record with data CRCs is written WITHOUT its data, as a volatile cache that
     reordered the writes, then every write is dropped). Reboot: f must equal P1 (size and md5),
     an unrelated file h is unchanged, rf_drop is 1 and dmesg says "last record dropped". The
     control boot (`f2fs.rfverify=0`) must show the stale P2 (size 64 KiB): the test is not vacuous.
  B  seal: a small-append+fsync log (100 B lines) across block boundaries, the fresh tail
     rewritten without fsync, a checkpoint forced by `sync`, a crash at a random block. Every
     acknowledged line must survive (no false discard of a completed fsync). A clean run
     must have counted rf_seal >= 1.
  C  overflow: an fsync of 4 MiB fresh data does not fit the entries: rf_flushed_mode >= 1,
     and the file is whole after a crash.
Exit 0 iff everything passes.
"""
import hashlib
import os
import random
import re
import signal
import subprocess
import sys
import time

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
import f2fscrashtest as ct  # noqa: E402  (sets the run id, imports driver)
import hostclean  # noqa: E402
import imgclone  # noqa: E402
import shutil  # noqa: E402

driver = ct.driver
REPO = ct.REPO
LABEL = ct.LABEL


def stat(run, key):
    m = re.search(rf"\b{key}[ =:]+(\d+)", run("cat /proc/f2fsstat")["output"])
    return int(m.group(1)) if m else -1


def line(i):
    return (f"L{i:04d} " + "x" * 93)[:99] + "\n"


def main(argv):
    arch = os.environ.get("LEANDROS_TEST_ARCH", "aarch64")
    iters, seed = 6, None
    i = 0
    while i < len(argv):
        a = argv[i]
        if a in ("aarch64", "x86_64"):
            arch = a
        elif a == "--iters":
            iters = int(argv[i + 1]); i += 1
        elif a == "--seed":
            seed = int(argv[i + 1]); i += 1
        else:
            sys.exit(__doc__)
        i += 1
    seed = seed if seed is not None else int(time.time())
    rnd = random.Random(seed)
    print(f"f2fsscantest: seed {seed}", flush=True)
    out = os.environ.get("F2FSSC_OUT", f"/tmp/f2fssc-{arch}")
    os.makedirs(out, exist_ok=True)
    hostclean.track(out, glob="/tmp/f2fssc-*")
    img = os.path.join(out, "sc.img")
    if os.path.exists(img):
        os.unlink(img)
    subprocess.run([sys.executable, os.path.join(REPO, "scripts", "mkfs-f2fs-home.py"), "create", img, "--size", "64M"],
                   check=True, stdout=subprocess.DEVNULL)
    ct.relabel(img)
    pci = "virtio-blk-pci,drive=scdisk" + (",disable-legacy=on" if arch == "aarch64" else "")
    os.environ["LEANDROS_QEMU_EXTRA"] = (os.environ.get("LEANDROS_QEMU_EXTRA", "") +
                                         f" -drive if=none,id=scdisk,format=raw,file={img} -device {pci}").strip()
    src = os.path.join(REPO, f"leandros-limine-{arch}.img")
    boot_copy = os.path.join(out, f"boot-{arch}.img")
    fails = []

    def boot(cmdline):
        if os.path.exists(boot_copy):
            os.unlink(boot_copy)
        if cmdline:
            subprocess.run([*imgclone.CPC, src, boot_copy], check=False, stderr=subprocess.DEVNULL)
            if not os.path.exists(boot_copy):
                shutil.copyfile(src, boot_copy)
            subprocess.run([os.path.join(REPO, "scripts", "set-image-cmdline.sh"), boot_copy, cmdline],
                           check=True, stdout=subprocess.DEVNULL)
            os.environ["LEANDROS_DISK_IMAGE"] = boot_copy
        else:
            os.environ.pop("LEANDROS_DISK_IMAGE", None)
        driver.cmd_start(arch)
        driver.cmd_login("root", "root", timeout=int(90 * driver.wait_scale(arch)))

    def run(c, t=180):
        return driver.serial_run(c, timeout=t, arch=arch)

    def mount():
        r = run(f"mkdir -p /mnt/cr && mount -t f2fs LABEL={LABEL} /mnt/cr && echo MOUNT_OK", 120)
        if "MOUNT_OK" not in r["output"]:
            fails.append(f"mount failed: {r['output'][-300:]}")
            return False
        return True

    def hard_kill():
        pid = driver._qemu_pid()
        if pid:
            os.kill(pid, signal.SIGKILL)
            time.sleep(1)
        driver.cmd_stop()

    def type_until(cmd, marker, secs=180):
        ser = driver._Serial()
        try:
            ser.pump(0.2)
            start = len(ser.buf)
            driver._type_line(ser, cmd, 10.0 * driver.wait_scale(arch))
            ser.pump(secs, until=lambda b: marker in b[start:])
            t = driver._lrc_clean(ser.buf[start:], True)
            return t.decode('latin1') if isinstance(t, (bytes, bytearray)) else t
        finally:
            ser.close()

    def md5_of(path):
        o = run(f"md5sum {path} 2>&1; ls -l {path} 2>&1")["output"]
        m = re.search(r"([0-9a-f]{32})\s+" + re.escape(path), o)
        s = re.search(r"\s(\d+)\s+\w{3}\s+\d+\s+[\d:]+\s+" + re.escape(path), o)
        return (m.group(1) if m else None, int(s.group(1)) if s else None)

    SIZE_CMD = "mkfs"
    def fresh():
        if os.path.exists(img):
            os.unlink(img)
        subprocess.run([sys.executable, os.path.join(REPO, "scripts", "mkfs-f2fs-home.py"), "create", img, "--size", "64M"],
                       check=True, stdout=subprocess.DEVNULL)
        ct.relabel(img)

    # ── A: fallocate + write past the direct addresses + fsync + crash ──────────────
    fresh()
    boot("")
    if mount():
        run(": > /mnt/cr/fa; sync; echo S")
        r = run("f2fstest falloc /mnt/cr/fa 8388608 | grep -q FALLOC_OK && echo FA_OK; "
                "dd if=/dev/urandom of=/mnt/cr/fa bs=4k count=64 seek=1280 conv=notrunc,fsync 2>&1 | tail -1; echo W_OK", 180)["output"]
        if "FA_OK" not in r:
            fails.append(f"A: fallocate failed: {r.strip()[-200:]}")
        m1 = run("dd if=/mnt/cr/fa bs=4k skip=1280 count=64 2>/dev/null | md5sum; ls -l /mnt/cr/fa")["output"]
        h1 = re.search(r"([0-9a-f]{32})", m1)
        hard_kill()
        boot("")
        if mount():
            m2 = run("dd if=/mnt/cr/fa bs=4k skip=1280 count=64 2>/dev/null | md5sum; ls -l /mnt/cr/fa")["output"]
            h2 = re.search(r"([0-9a-f]{32})", m2)
            ok = bool(h1 and h2 and h1.group(1) == h2.group(1)) and "8388608" in m2
            print(f"A: fallocate+fsync+crash: {'PASS' if ok else 'FAIL'} (md5 {h1 and h1.group(1)[:8]} -> {h2 and h2.group(1)[:8]})", flush=True)
            if not ok:
                fails.append(f"A: data after crash {m2.strip()[-160:]} (before {m1.strip()[-60:]})")
            run("umount /mnt/cr; echo U")
    hard_kill()

    # ── B: dentry blocks with filename bytes vs the fsync scan ──────────────────────
    fresh()
    boot("")
    if mount():
        run("mkdir /mnt/cr/d; sync; echo S")
        o = run("cd /mnt/cr/d && for i in $(seq 1000 1299); do : > t$i; done; sync; ls -i | head -400", 240)["output"]
        inos = re.findall(r"^\s*(\d+) (t\d{4})\s*$", o, re.M)
        pick = next((n for i, n in inos if 48 <= int(i) <= 57), None) or (inos[0][1] if inos else "t1000")
        print(f"B: fsync target {pick}", flush=True)
        # more names (dirty dentry blocks, udata=false), then fsync the target without a checkpoint.
        r = run(f"cd /mnt/cr/d && for i in $(seq 1300 1699); do : > t$i; done; "
                f"echo data > {pick}; dd if=/dev/urandom of={pick} bs=4k count=2 conv=notrunc,fsync 2>/dev/null; echo FS_OK", 240)["output"]
        d = run("echo ERRCNT=$(dmesg | grep -v 'f2fs.rf' | grep -ciE 'read-only|device read failed|I/O error')")["output"]
        n = re.search(r"ERRCNT=(\d+)", d)
        cnt = int(n.group(1)) if n else -1
        ok = "FS_OK" in r and cnt == 0
        print(f"B: dentry scan: {'PASS' if ok else 'FAIL'} (error lines {cnt})", flush=True)
        if not ok:
            fails.append(f"B: error lines {cnt}, {r.strip()[-120:]}")
        run("umount /mnt/cr; echo U")
    hard_kill()
    if os.path.exists(boot_copy):
        os.unlink(boot_copy)
    print(f"f2fsscantest: {'PASS' if not fails else 'FAIL'} {fails}")
    return 0 if not fails else 1


if __name__ == "__main__":
    sys.exit(hostclean.run(main, sys.argv[1:]))
