#!/usr/bin/env python3
"""raw_write_flags + owned write fence (lane xfsw2): `ktest=blkfua`.

The kernel self-test drives `drivers::blkdev::raw_write_flags` on memory disks with a volatile cache
(flush/FUA event order, crash cut, injected flush/write failures, no read-modify-write, owner token
life cycle) and on a real scratch disk: `--dev nvme` (nvme1n1, nvme.rw=1) or `--dev virtio` (vda,
cache=writeback; root stays on NVMe). Usage: LEANDROS_RUN_ID=<lane> [LEANDROS_TEST_ARCH=aarch64]
python3 blkfuatest.py [--dev nvme|virtio]

`ktest=blkreuse` runs in the same boot: 400 plug-ins of a mock disk (block registry slots are reused, old
indices stay dead). Then `vfstest discard` runs on the scratch disk: BLKDISCARD works on NVMe and on virtio-blk, and is
EOPNOTSUPP on a second virtio disk with `discard=off`; `fpostest -t` trims the root volume (f2fs on NVMe) under writes and
discards a part of a loop device. On virtio the same runs on a mounted f2fs volume that is not the root, whose disk must
refuse BLKDISCARD until it is unmounted.
"""
import driver
import imgclone
import os, re, subprocess, sys, time

HERE = os.path.dirname(os.path.abspath(__file__))
REPO = os.path.abspath(os.path.join(HERE, "..", "..", ".."))
DRV = [sys.executable, os.path.join(HERE, "driver.py")]


def drv(*args, timeout=200, env=None):
    p = subprocess.run(DRV + list(args), capture_output=True, text=True, errors="replace", timeout=timeout, env=env, cwd=REPO)
    return p.returncode, p.stdout + p.stderr


def serial_log(run_id):
    _, log = drv("log", timeout=30)
    try: log += open(f"/tmp/leandros-{run_id}-serial-full.log", errors="replace").read()
    except OSError: pass
    return log


def main():
    arch = os.environ.get("LEANDROS_TEST_ARCH") or (sys.argv[1] if len(sys.argv) > 1 and sys.argv[1] in ("x86_64", "aarch64") else "x86_64")
    run_id = os.environ.get("LEANDROS_RUN_ID", "x")
    dev = sys.argv[sys.argv.index("--dev") + 1] if "--dev" in sys.argv else "nvme"
    run_id_img = f"{run_id}-{dev}"
    img = os.path.join(REPO, f"blkfua-{run_id_img}.img")
    img2 = os.path.join(REPO, f"blkfua-{run_id_img}-2.img")
    # Sizes no other disk of the guest has: the scratch disks are found by them, /home may have a name between theirs.
    size = {img: 264 << 20, img2: 260 << 20}
    for p in (img, img2):
        with open(p, "wb") as f: f.truncate(size[p])
    # An f2fs volume that is not the root, on a disk with discard: nobody may discard it while it is mounted.
    img3 = os.path.join(REPO, f"blkfua-{run_id_img}-3.img")
    subprocess.run([sys.executable, os.path.join(REPO, "scripts", "mkfs-f2fs-home.py"), "create", img3, "--size", "256M"], check=True, stdout=subprocess.DEVNULL)
    with open(img3, "r+b") as f:
        for sb in (0, 4096):
            f.seek(sb + 1024 + 124)
            f.write("blkfuamnt".encode("utf-16-le").ljust(1024, b"\0"))
    base = os.environ.get("LEANDROS_DISK_IMAGE") or os.path.join(REPO, f"leandros-limine-{arch}.img")
    boot_img = os.path.join(REPO, f"blkfua-{run_id_img}-boot.img")
    if subprocess.run([*imgclone.CPC, base, boot_img]).returncode != 0:
        import shutil; shutil.copyfile(base, boot_img)
    subprocess.run([os.path.join(REPO, "scripts", "set-image-cmdline.sh"), boot_img,
                    "nvme.quirks=amzn nvme.rw=1 ktest=blkfua,blkreuse ktest.blkdev=" + ("nvme1n1" if dev == "nvme" else "virtio")], check=True, stdout=subprocess.DEVNULL)
    env = dict(os.environ)
    env["LEANDROS_DISK_IMAGE"] = boot_img
    env["LEANDROS_ROOTFS_BUS"] = "nvme"
    if dev == "nvme":
        env["LEANDROS_QEMU_EXTRA"] = (
            f"-drive if=none,id=nv,format=raw,file={img} -device nvme,id=nvc,serial=blkfua "
            "-device nvme-ns,bus=nvc,drive=nv,nsid=1")
    else:
        env["LEANDROS_QEMU_EXTRA"] = (
            f"-drive if=none,id=vb,format=raw,file={img},cache=writeback,discard=unmap -device virtio-blk-pci,drive=vb "
            f"-drive if=none,id=vbo,format=raw,file={img2},cache=writeback -device virtio-blk-pci,drive=vbo,discard=off "
            f"-drive if=none,id=vbm,format=raw,file={img3},cache=writeback,discard=unmap -device virtio-blk-pci,drive=vbm")
    ok = False
    try:
        drv("stop", timeout=60)
        rc, out = drv("start", arch, timeout=400, env=env)
        if rc != 0: print("FAIL boot", out[-300:]); return 1
        log = ""
        for _ in range(60):
            time.sleep(5)
            log = serial_log(run_id)
            if driver.full_log_has(log, "[KTEST] summary:") or driver.full_log_has(log, "--- KERNEL PANIC ---"): break
        if driver.full_log_has(log, "--- KERNEL PANIC ---"):
            print("FAIL kernel panic\n" + ("--- KERNEL PANIC ---" + driver.full_log_split(log, "--- KERNEL PANIC ---")[1])[:1500])
            return 1
        lines = [l for l in log.splitlines() if "[KTEST]" in l and ("blkfua" in l or "blkreuse" in l or "FAIL" in l or "summary" in l)]
        print("\n".join(lines[-30:]))
        # The real-disk half must have run too: without `ktest.blkdev` the kernel test passes on the mocks alone.
        ok = driver.full_log_find(log, "[KTEST] blkfua PASS") is not None and driver.full_log_find(log, "[KTEST] blkreuse PASS") is not None and driver.full_log_has(log, "[KTEST] summary:") and driver.full_log_has(log, "ok   real disk: unfenced write works")
        rc, out = drv("login", "root", "root", "240", timeout=500, env=env)
        of_size = lambda p: f"$(grep -lx {size[p] >> 9} /sys/block/vd*/size | cut -d/ -f4)"
        runs = [f"/bin/vfstest discard {node} {can}" for node, can in
                ([("/dev/nvme1n1", "yes")] if dev == "nvme" else [("/dev/" + of_size(img), "yes"), ("/dev/" + of_size(img2), "no")])]
        runs.append("mkdir -p /home/trim && /bin/fpostest -t /home/trim")
        if dev != "nvme":
            m = "/mnt/blkfuamnt"
            runs.append(f"mkdir -p {m} && mount -t f2fs LABEL=blkfuamnt {m} && /bin/fpostest -t {m} && D=$(grep ' {m} ' /proc/mounts | cut -d' ' -f1) && "
                        f"umount {m} && mount -t f2fs -o discard LABEL=blkfuamnt {m} && /bin/fpostest -T {m} && umount {m} && /bin/vfstest discard $D yes")
        for cmd in runs:
            rc, out = drv("run", f"{cmd}; echo DISCARD_RC=$?", "300", timeout=500, env=env)
            print("\n".join(l for l in out.splitlines() if "discard" in l.lower() or "trim" in l.lower()))
            ok = ok and re.search(r"^DISCARD_RC=0\s*$", out, re.M) is not None
    finally:
        try: drv("stop", timeout=60)
        except subprocess.TimeoutExpired: pass
        for p in (img, img2, img3, boot_img):
            try: os.unlink(p)
            except OSError: pass
    print(f"PASS blkfua {dev}" if ok else f"FAIL blkfua {dev}")
    return 0 if ok else 1


if __name__ == "__main__":
    sys.exit(main())
