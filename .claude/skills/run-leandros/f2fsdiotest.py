#!/usr/bin/env python3
"""f2fsdiotest.py [aarch64|x86_64] [--dev virtio|nvme] [--bps N] [--zcwrite] [--keep]

Blocks freed under a running O_DIRECT read, in its own boot (run id `<caller>-f2fsdio-<dev>`).

A fresh 64 MiB f2fs volume on an extra disk whose READS are throttled (default 512 KiB/s, so one direct read of 24 MiB
runs for 48 s if nothing ends it). virtio reads through a bounce buffer, nvme by DMA into the user's pages.

  <op>       for punch, zero, trunc: `f2fstest odreuse /mnt/dio prep` (nearly fills the volume), remount (cold caches),
             `f2fstest odreuse /mnt/dio <op>`: frees the file's blocks under the read and writes another file into them.
             PASS needs FIEMAP to show that blocks were reused; exit code 2 / `NO VERDICT` is a failure of this suite.
  renamedir  `f2fstest renamedir /mnt/dio`: a directory replaced by rename while open gives its blocks back
  fsck       after QEMU exits: scripts/fsck-f2fs.py --strict-leaks on the image

--zcwrite: instead, `f2fstest odirect` and `odwrite` with `f2fs.diozc=1` and no throttle, and bytes must have gone to the
           disk without a copy (`dio_zc_bytes` of /proc/f2fsstat over `odwrite`).

Without the wait in the f2fs server, punch and zero fail with "foreign data in the buffer of a running direct read".
Exit 0 iff all PASS.
"""
import os
import re
import subprocess
import sys

import f2fsgctest as gc
import hostclean

LABEL = "f2fsdio-test"
MNT = "/mnt/dio"


def main(argv):
    arch, dev, bps, keep = os.environ.get("LEANDROS_TEST_ARCH", "aarch64"), "virtio", 512 * 1024, False
    zcwrite = False
    i = 0
    while i < len(argv):
        a = argv[i]
        if a in ("aarch64", "x86_64"):
            arch = a
        elif a == "--dev" and argv[i + 1] in ("virtio", "nvme"):
            dev = argv[i + 1]; i += 1
        elif a == "--bps":
            bps = int(argv[i + 1]); i += 1
        elif a == "--zcwrite":
            zcwrite, dev = True, "nvme"
        elif a == "--keep":
            keep = True
        else:
            sys.exit(__doc__)
        i += 1
    caller = os.environ.get("LEANDROS_RUN_ID", "")
    gc.stop_caller_vm(caller)
    run_id = f"{caller}-f2fsdio-{dev}" if caller else f"f2fsdio-{dev}"
    out = f"/tmp/f2fsdio-{dev}-{arch}{('-' + caller) if caller else ''}"
    os.makedirs(out, exist_ok=True)
    hostclean.track(out, glob="/tmp/f2fsdio-*")
    img = os.path.join(out, "dio.img")
    if os.path.exists(img):
        os.unlink(img)
    subprocess.run([sys.executable, os.path.join(gc.REPO, "scripts", "mkfs-f2fs-home.py"), "create", img,
                    "--size", "64M"], check=True, stdout=subprocess.DEVNULL)
    gc.LABEL = LABEL
    gc.relabel(img)

    env = dict(os.environ, LEANDROS_RUN_ID=run_id)
    boot_copy = None
    if dev == "nvme":
        dv = "-device nvme,id=nvd,serial=f2fsdio -device nvme-ns,bus=nvd,drive=diodisk,nsid=1"
        boot_copy = os.path.join(out, f"boot-{arch}.img")  # NVMe disks are read-only without nvme.rw=1
        if os.path.exists(boot_copy):
            os.unlink(boot_copy)
        gc.imgclone.clone_file(os.path.join(gc.REPO, f"leandros-limine-{arch}.img"), boot_copy)
        subprocess.run([os.path.join(gc.REPO, "scripts", "set-image-cmdline.sh"), boot_copy, "nvme.rw=1" + (" f2fs.diozc=1" if zcwrite else "")],
                       check=True, stdout=subprocess.DEVNULL)
        env["LEANDROS_DISK_IMAGE"] = boot_copy
    else:
        dv = "-device virtio-blk-pci,drive=diodisk" + (",disable-legacy=on" if arch == "aarch64" else "")
    extra = f"-drive if=none,id=diodisk,format=raw,file={img},throttling.bps-read={0 if zcwrite else bps} {dv}"
    env["LEANDROS_QEMU_EXTRA"] = (env.get("LEANDROS_QEMU_EXTRA", "") + " " + extra).strip()

    results = {}

    def verdict(name, ok, detail=""):
        results[name] = ok
        print(f"{name}: {'PASS' if ok else 'FAIL'} {detail}".rstrip(), flush=True)

    def drv(*args, timeout=600):
        return subprocess.run([sys.executable, gc.DRV, *args], env=env, capture_output=True, text=True, errors="replace",
                              timeout=timeout)

    def run(cmd, timeout):
        r = drv("run", cmd, str(timeout), arch, timeout=timeout + 120)
        tail = "\n".join(r.stdout.strip().splitlines()[-8:])
        print(f"--- {cmd}\n{tail}", flush=True)
        return r.returncode == 0, r.stdout

    mount = f"mount -t f2fs LABEL={LABEL} {MNT}"
    drv("stop", timeout=60)
    st = drv("start", arch, timeout=600)
    if st.returncode != 0:
        print(st.stdout[-2000:], st.stderr[-2000:])
        verdict("boot", False)
        return 1
    try:
        if drv("login", "root", "root", "180", timeout=400).returncode != 0:
            verdict("boot", False, "(no root login)")
            return 1
        ok, _ = run(f"mkdir -p {MNT} && {mount}", 120)
        verdict("mount", ok)
        if ok and zcwrite:
            ok, o = run(f"/bin/f2fstest odirect {MNT}", 300)
            verdict("odirect", ok and "PASS odirect" in o)
            ok, o = run(f"cat /proc/f2fsstat; /bin/f2fstest odwrite {MNT}; r=$?; cat /proc/f2fsstat; [ $r = 0 ]", 600)
            zc = [int(n) for n in re.findall(r"^dio_zc_bytes\D*(\d+)", o, re.M)]
            zc = zc[1] - zc[0] if len(zc) == 2 else -1
            # (the direct reads of the test are 2 MiB at most)
            verdict("odwrite", ok and "PASS odwrite" in o and zc > 64 << 20, f"({zc} bytes without a copy)")
        for op in ("punch", "zero", "trunc") if ok and not zcwrite else ():
            ok, o = run(f"/bin/f2fstest odreuse {MNT} prep && umount {MNT} && {mount}", 300)
            if not (ok and "PASS odreuse prep" in o):
                verdict(op, False, "(prep)")
                break
            ok, o = run(f"/bin/f2fstest odreuse {MNT} {op}", 300)
            verdict(op, ok and f"PASS odreuse {op}" in o, "(no verdict)" if "NO VERDICT" in o else "")
        if "trunc" in results:
            ok, o = run(f"/bin/f2fstest renamedir {MNT}", 120)
            verdict("renamedir", ok and "PASS renamedir" in o)
        if results["mount"]:
            ok, _ = run(f"umount {MNT}", 120)
            verdict("umount", ok)
    finally:
        if not keep:
            drv("stop", timeout=120)
    if not keep:
        fk = subprocess.run([sys.executable, os.path.join(gc.REPO, "scripts", "fsck-f2fs.py"), img, "--strict-leaks"],
                            capture_output=True, text=True, errors="replace", timeout=600)
        print(fk.stdout[-2000:].rstrip())
        verdict("fsck", fk.returncode == 0)
        if boot_copy and os.path.exists(boot_copy):
            os.unlink(boot_copy)
    allok = all(results.values()) and ("odwrite" if zcwrite else "renamedir") in results
    print(f"f2fsdiotest --dev {dev}: {'PASS' if allok else 'FAIL'}")
    return 0 if allok else 1


if __name__ == "__main__":
    sys.exit(hostclean.run(main, sys.argv[1:]))
