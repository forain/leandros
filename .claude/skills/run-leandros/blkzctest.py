#!/usr/bin/env python3
"""blkzc: fork() racing an in-flight zero-copy raw-disk read (lane blkzc). Boots with a scratch
NVMe disk and runs `blkzctest /dev/nvme1n1` (userland/blkzctest). Passes when every pass finds the
disk data in the parent's buffer. Usage: LEANDROS_RUN_ID=<lane> python3 blkzctest.py [aarch64|x86_64]
"""
import imgclone
import os, subprocess, sys, time

HERE = os.path.dirname(os.path.abspath(__file__))
REPO = os.path.abspath(os.path.join(HERE, "..", "..", ".."))
DRV = [sys.executable, os.path.join(HERE, "driver.py")]


def drv(*args, timeout=200, env=None):
    p = subprocess.run(DRV + list(args), capture_output=True, text=True, errors="replace", timeout=timeout, env=env, cwd=REPO)
    return p.returncode, p.stdout + p.stderr


def phase(arch, run_id, name, drive_fmt, cmds, expect, cmdline=""):
    """One boot with a scratch NVMe disk; `cmds` run in order, every `expect` marker must appear.
    drive_fmt: `-drive` arguments for the disk (with {img} and {cfg} placeholders)."""
    img = os.path.join(REPO, f"blkzc-{run_id}-{name}.img")
    cfg = os.path.join(REPO, f"blkzc-{run_id}-{name}.blkdebug")
    with open(img, "wb") as f: f.truncate(64 * 1024 * 1024)
    with open(cfg, "w") as f:
        f.write('[set-state]\nstate = "1"\nevent = "write_aio"\nnew_state = "2"\n\n'
                '[inject-error]\nevent = "read_aio"\nstate = "2"\nerrno = "5"\nimmediately = "off"\nonce = "off"\n')
    base = os.environ.get("LEANDROS_DISK_IMAGE") or os.path.join(REPO, f"leandros-limine-{arch}.img")
    boot_img = os.path.join(REPO, f"blkzc-{run_id}-{name}-boot.img")
    if subprocess.run([*imgclone.CPC, base, boot_img]).returncode != 0:
        import shutil; shutil.copyfile(base, boot_img)
    subprocess.run([os.path.join(REPO, "scripts", "set-image-cmdline.sh"), boot_img, ("nvme.quirks=amzn nvme.rw=1 " + cmdline).strip()],
                   check=True, stdout=subprocess.DEVNULL)
    env = dict(os.environ)
    env["LEANDROS_DISK_IMAGE"] = boot_img
    env["LEANDROS_ROOTFS_BUS"] = "nvme"
    env["LEANDROS_QEMU_EXTRA"] = (drive_fmt.format(img=img, cfg=cfg) + " -device nvme,id=nvc,serial=blkzctest "
                                  "-device nvme-ns,bus=nvc,drive=nv,nsid=1")
    ok = False
    try:
        drv("stop", timeout=60)
        rc, out = drv("start", arch, timeout=400, env=env)
        if rc != 0: print(f"FAIL {name} boot", out[-300:]); return False
        rc, out = drv("login", "root", "root", "240", timeout=500, env=env)
        if rc != 0: print(f"FAIL {name} login", out[-300:]); return False
        allout = ""
        for c in cmds:
            rc, out = drv("run", c, "240", timeout=400)
            allout += out
        print(allout[-1500:])
        ok = all(m in allout for m in expect)
        drv("run", "poweroff", "10", timeout=60)
        time.sleep(5)
    finally:
        try: drv("stop", timeout=60)
        except subprocess.TimeoutExpired: pass
        for f in (img, cfg, boot_img):
            try: os.unlink(f)
            except OSError: pass
    print(f"{'PASS' if ok else 'FAIL'} blkzc phase {name}")
    return ok


def main():
    arch = os.environ.get("LEANDROS_TEST_ARCH") or (sys.argv[1] if len(sys.argv) > 1 and sys.argv[1] in ("x86_64", "aarch64") else "x86_64")
    run_id = os.environ.get("LEANDROS_RUN_ID", "x")
    slow = "-drive if=none,id=nv,format=raw,file={img},throttling.iops-total=100"
    results = [
        # fork() racing an in-flight zero-copy read keeps the pinned frames with the parent.
        phase(arch, run_id, "fork", slow, [f"blkzctest /dev/nvme1n1 {os.environ.get('BLKZC_MODE', '')}; echo BLKZC_RC=$?"],
              ["PASS blkzctest", "BLKZC_RC=0"]),
        # Error completions unpin (PinnedPages and MemFree return to baseline).
        phase(arch, run_id, "err",
              "-drive if=none,id=nv,driver=raw,file.driver=blkdebug,file.config={cfg},file.image.driver=file,file.image.filename={img}",
              ["blkzctest /dev/nvme1n1 err; echo BLKZC_RC=$?"], ["PASS blkzctest err", "BLKZC_RC=0"]),
        # exit_group while a sibling thread is blocked in a zero-copy read (hung nvme_irq before), and on the bounce path.
        phase(arch, run_id, "xit", slow, ["blkzctest /dev/nvme1n1 xit; echo BLKZC_RC=$?", "echo ALIVE_AFTER_XIT"],
              ["PASS blkzctest xit", "BLKZC_RC=0", "ALIVE_AFTER_XIT"]),
        phase(arch, run_id, "xitb", slow, ["blkzctest /dev/nvme1n1 xit; echo BLKZC_RC=$?", "echo ALIVE_AFTER_XIT"],
              ["PASS blkzctest xit", "BLKZC_RC=0", "ALIVE_AFTER_XIT"], cmdline="nvme.zc=0"),
        # A read that times out on a controller whose reset fails: the controller is cut off the bus, so the pages are
        # given back (PinnedPages returns to its baseline) instead of staying pinned for good. The first 512 KiB read
        # goes through, the second would take 16 s: 2 s timeout, 10 s for the abort, then the reset.
        phase(arch, run_id, "dead", "-drive if=none,id=nv,format=raw,file={img},throttling.bps-read=32768",
              ["blkzctest /dev/nvme1n1 err; echo BLKZC_RC=$?", "dmesg | grep 'controller marked dead'; echo ALIVE_AFTER_DEAD"],
              ["PASS blkzctest err", "BLKZC_RC=0", "failure injected", "ALIVE_AFTER_DEAD"],
              cmdline="nvme.io_timeout=2 nvme.noreset=1"),
    ]
    print("PASS blkzc" if all(results) else "FAIL blkzc")
    return 0 if all(results) else 1


if __name__ == "__main__":
    sys.exit(main())
