#!/usr/bin/env python3
"""XFS read-only server, gate G1 (lane xfsrosrv, 2026-12-07).

Boots with the factory images xs, xr and xsp (tests/xfs, from $XFSIMG, default ~/xfsimg) and the
oracle manifest disk as extra virtio disks, runs /bin/xfsrotest <image> for each image: mount -t
xfs -o ro, walk the whole tree and compare names, types, modes, owners, sizes, link counts,
mtimes, sha256 of every file, symlinks and xattrs with the Linux manifest, then the write fence
(rw mount refused, creates/unlinks refused, raw writes to the block device under the mount refused).
After the guest stops the host re-hashes every image: not one byte may have changed.

Usage: LEANDROS_RUN_ID=<lane> python3 xfsrotest.py [aarch64|x86_64]
"""
import re
import hashlib, os, shutil, subprocess, sys

HERE = os.path.dirname(os.path.abspath(__file__))
REPO = os.path.abspath(os.path.join(HERE, "..", "..", ".."))
DRV = [sys.executable, os.path.join(HERE, "driver.py")]
IMGS = ["xs", "xr", "xsp"]
WALK = "xw"  # path-walk / ACL / handle fixtures (tests/xfs/walkimg.sh, userland/walktest)


def drv(*args, timeout=200, env=None):
    p = subprocess.run(DRV + list(args), capture_output=True, text=True, errors="replace", timeout=timeout, env=env, cwd=REPO)
    return p.returncode, p.stdout + p.stderr


def sparse_hash(path):
    """sha256 over the allocated extents (offset, bytes) plus the size: cheap on a sparse 32 GiB file."""
    h = hashlib.sha256()
    fd = os.open(path, os.O_RDONLY)
    try:
        size = os.fstat(fd).st_size
        h.update(str(size).encode())
        off = 0
        while off < size:
            try:
                data = os.lseek(fd, off, os.SEEK_DATA)
            except OSError:
                break
            hole = os.lseek(fd, data, os.SEEK_HOLE)
            h.update(b"@%d:%d;" % (data, hole))
            os.lseek(fd, data, os.SEEK_SET)
            left = hole - data
            while left:
                b = os.read(fd, min(left, 1 << 22))
                if not b:
                    break
                h.update(b)
                left -= len(b)
            off = hole
    finally:
        os.close(fd)
    return h.hexdigest()


def main():
    arch = sys.argv[1] if len(sys.argv) > 1 else os.environ.get("LEANDROS_TEST_ARCH", "aarch64")
    rid = os.environ.get("LEANDROS_RUN_ID", "x")
    src = os.environ.get("XFSIMG", os.path.expanduser("~/xfsimg"))
    for n in IMGS:
        if not os.path.exists(f"{src}/{n}.img") or not os.path.isdir(f"{src}/oracle-{n}"):
            print(f"FAIL xfsro: {src}/{n}.img or its oracle directory is missing (tests/xfs/factory.sh makes them)")
            return 1
    # The fixture image is keyed by the create() source: a fixture change makes a new image.
    import hashlib
    with open(os.path.join(REPO, "userland", "walktest", "walktest.c"), "rb") as fh:
        wkey = hashlib.sha1(fh.read()).hexdigest()[:8]
    walk_img = f"{src}/{WALK}-{wkey}.img"
    if not os.path.exists(walk_img):
        part = f"{walk_img}.part{os.getpid()}"
        subprocess.run([os.path.join(REPO, "tests", "xfs", "walkimg.sh"), part], check=True,
                       env=dict(os.environ, XFS_IMG_DIR=src))
        os.replace(part, walk_img)
    tmp = os.path.join(REPO, f"xfsro-{rid}")
    os.makedirs(tmp, exist_ok=True)
    ok = False
    try:
        for n in IMGS:
            subprocess.run(["cp", "--sparse=always", f"{src}/{n}.img", f"{tmp}/{n}.img"], check=True)
        man = os.path.join(tmp, "manifest.img")
        subprocess.run([sys.executable, os.path.join(REPO, "tests", "xfs", "mkmanifest.py"), man]
                       + [f"{n}={src}/oracle-{n}:{tmp}/{n}.img" for n in IMGS], check=True)
        subprocess.run(["cp", "--sparse=always", walk_img, f"{tmp}/{WALK}.img"], check=True)
        before = {n: sparse_hash(f"{tmp}/{n}.img") for n in IMGS + [WALK]}
        extra = []
        for i, f in enumerate([f"{tmp}/{n}.img" for n in IMGS + [WALK]] + [man]):
            extra.append(f"-drive if=none,id=xf{i},format=raw,file={f} -device virtio-blk-pci,drive=xf{i},disable-legacy=on")
        env = dict(os.environ)
        env["LEANDROS_QEMU_EXTRA"] = " ".join(extra)
        rc, out = drv("start", arch, timeout=300, env=env)
        if rc != 0:
            print("FAIL: boot\n" + out[-800:]); return 1
        rc, out = drv("login", "root", "root", "180", timeout=400, env=env)
        if rc != 0:
            print("FAIL: login\n" + out[-800:]); return 1
        allpass = True
        for n in IMGS:
            rc, out = drv("run", f"/bin/xfsrotest {n}", "1500", timeout=1600)
            print(out.strip()[-2500:])
            good = f"xfsrotest {n}: PASS" in out
            print(f"{'PASS' if good else 'FAIL'} xfsro guest {n}")
            allpass &= good
        # lane fswalk: error order matrix, symlinks (abs/rel/loop/`..`), ACL gates, handles on xfs ...
        rc, out = drv("run", "/bin/walktest xfs", "600", timeout=700)
        print(out.strip()[-3500:])
        good = "walktest xfs: PASS" in out
        print(f"{'PASS' if good else 'FAIL'} xfsro walktest xfs")
        allpass &= good
        # lane filemap: cached-read numbers (informational, noisy host)
        rc, out = drv("run", "/bin/walktest xfsread", "300", timeout=400)
        print([l for l in out.splitlines() if "xfsread" in l][-1:] or out.strip()[-300:])
        # lane lazyumount: umount -l (MNT_DETACH) of a busy Serve mount: plain umount is EBUSY, the lazy one drops the path and the
        # /proc/mounts line at once, the open fd keeps reading, and the last close tears the mount down (the device can be mounted again).
        lz = ("mkdir -p /mnt/lz /mnt/lz2; F=; for x in /dev/vd?; do head -c4 $x 2>/dev/null | grep -q XFSB || continue; D=$x; "
              "mount -t xfs -o ro $D /mnt/lz || continue; for q in files/sparse files/frag; do [ -f /mnt/lz/$q ] && F=/mnt/lz/$q && break; done; "
              "[ -n \"$F\" ] && break; umount /mnt/lz; done; echo DEV=$D F=$F; echo M_RC=$([ -n \"$F\" ] && echo 0 || echo 1); "
              "rm -f /tmp/lzhold; /bin/fsmodhold fd $F > /tmp/lzhold 2>&1 & HK=$!; /bin/fsmodhold wait /tmp/lzhold; cat /tmp/lzhold; "
              "umount /mnt/lz; echo PU_RC=$?; grep -c ' /mnt/lz ' /proc/mounts; "
              "/bin/fsmodhold umountl /mnt/lz; echo UL_RC=$?; grep -c ' /mnt/lz ' /proc/mounts; ls /mnt/lz | wc -l; "
              "kill -USR1 $HK; sleep 2; cat /tmp/lzhold; "
              "mount -t xfs -o ro $D /mnt/lz2 2>/dev/null; echo BUSYDEV_RC=$?; "
              "kill $HK; sleep 2; mkdir -p /mnt/lz2; mount -t xfs -o ro $D /mnt/lz2; echo REMNT_RC=$?; ls /mnt/lz2 | wc -l; umount /mnt/lz2; echo LZ_END")
        rc, out = drv("run", lz, "300", timeout=400)
        out = "\n".join(l for l in out.replace("\r", "").splitlines() if not re.match(r"^\[\s*\d+\.\d+\]", l))
        print(out[-1500:])
        good = bool(re.search(r"M_RC=0", out) and "READY" in out and re.search(r"PU_RC=[1-9]", out) and re.search(r"PU_RC=\d+\s*\n1\s*\n", out)
                and re.search(r"UL_RC=0\s*\n0\s*\n0\s*\n", out) and "READ n=64 errno=0" in out and re.search(r"REMNT_RC=0", out))
        print(f"{'PASS' if good else 'FAIL'} xfsro lazy umount (EBUSY, detach, fd reads, teardown at last close)")
        allpass &= good
        # explicit close(2) of the last fd (direct mode): the reaper runs without any other fs activity.
        fc = ("mkdir -p /mnt/lz /mnt/lz2; F=; for x in /dev/vd?; do head -c4 $x 2>/dev/null | grep -q XFSB || continue; D=$x; "
              "mount -t xfs -o ro $D /mnt/lz || continue; for q in files/sparse files/frag; do [ -f /mnt/lz/$q ] && F=/mnt/lz/$q && break; done; "
              "[ -n \"$F\" ] && break; umount /mnt/lz; done; echo M_RC=$([ -n \"$F\" ] && echo 0 || echo 1); "
              "rm -f /tmp/fchold; /bin/fsmodhold fdclose $F > /tmp/fchold 2>&1 & HK=$!; /bin/fsmodhold wait /tmp/fchold; /bin/fsmodhold umountl /mnt/lz; echo UL_RC=$?; "
              "kill -USR1 $HK; sleep 2; cat /tmp/fchold; mount -t xfs -o ro $D /mnt/lz2; echo FCREMNT_RC=$?; umount /mnt/lz2; kill $HK; echo FC_END")
        rc, out = drv("run", fc, "300", timeout=400)
        out = "\n".join(l for l in out.replace("\r", "").splitlines() if not re.match(r"^\[\s*\d+\.\d+\]", l))
        print(out[-600:])
        good = bool(re.search(r"M_RC=0", out) and re.search(r"UL_RC=0", out) and "CLOSED rc=0" in out and re.search(r"FCREMNT_RC=0", out))
        print(f"{'PASS' if good else 'FAIL'} xfsro lazy umount reaped by close(2) alone")
        allpass &= good
        # ... the same matrix on the f2fs root (legacy server), created at run time
        rc, out = drv("run", "mkdir -p /var/walkfix && /bin/walktest create /var/walkfix /var/walkfix && /bin/walktest check /var/walkfix rw subdir f2fs", "600", timeout=700)
        print(out.strip()[-3500:])
        good = "walktest f2fs: PASS" in out
        print(f"{'PASS' if good else 'FAIL'} xfsro walktest f2fs")
        allpass &= good
        # stat/open timing: legacy server (mount option fscore=0) vs fscore::serve, f2fs for scale
        for tag, env in (("legacy", "WALK_MNT_OPTS=fscore=0 "), ("fscore", "")):
            rc, out = drv("run", f"{env}/bin/walktest xfsbench", "600", timeout=700)
            for ln in out.splitlines():
                if "bench" in ln: print(f"BENCH xfs {tag}: {ln.strip()}")
        rc, out = drv("run", "/bin/walktest bench /var/walkfix 20000", "600", timeout=700)
        for ln in out.splitlines():
            if "bench" in ln: print(f"BENCH f2fs: {ln.strip()}")
        try: drv("stop", timeout=60)
        except subprocess.TimeoutExpired: pass
        after = {n: sparse_hash(f"{tmp}/{n}.img") for n in IMGS + [WALK]}
        for n in IMGS + [WALK]:
            same = before[n] == after[n]
            print(f"{'PASS' if same else 'FAIL'} xfsro image {n} unchanged (sha256 {before[n][:16]} -> {after[n][:16]})")
            allpass &= same
        ok = allpass
    finally:
        try: drv("stop", timeout=60)
        except subprocess.TimeoutExpired: pass
        shutil.rmtree(tmp, ignore_errors=True)
    print("PASS xfsro" if ok else "FAIL xfsro")
    return 0 if ok else 1


if __name__ == "__main__":
    sys.exit(main())
