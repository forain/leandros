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
import hashlib, os, shutil, subprocess, sys

HERE = os.path.dirname(os.path.abspath(__file__))
REPO = os.path.abspath(os.path.join(HERE, "..", "..", ".."))
DRV = [sys.executable, os.path.join(HERE, "driver.py")]
IMGS = ["xs", "xr", "xsp"]


def drv(*args, timeout=200, env=None):
    p = subprocess.run(DRV + list(args), capture_output=True, text=True, timeout=timeout, env=env, cwd=REPO)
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
    tmp = os.path.join(REPO, f"xfsro-{rid}")
    os.makedirs(tmp, exist_ok=True)
    ok = False
    try:
        for n in IMGS:
            subprocess.run(["cp", "--sparse=always", f"{src}/{n}.img", f"{tmp}/{n}.img"], check=True)
        man = os.path.join(tmp, "manifest.img")
        subprocess.run([sys.executable, os.path.join(REPO, "tests", "xfs", "mkmanifest.py"), man]
                       + [f"{n}={src}/oracle-{n}:{tmp}/{n}.img" for n in IMGS], check=True)
        before = {n: sparse_hash(f"{tmp}/{n}.img") for n in IMGS}
        extra = []
        for i, f in enumerate([f"{tmp}/{n}.img" for n in IMGS] + [man]):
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
        try: drv("stop", timeout=60)
        except subprocess.TimeoutExpired: pass
        after = {n: sparse_hash(f"{tmp}/{n}.img") for n in IMGS}
        for n in IMGS:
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
