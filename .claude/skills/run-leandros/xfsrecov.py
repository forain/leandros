#!/usr/bin/env python3
"""XFS read-only recovery of dirty logs, gate G2 (lane xfsrecov, 2026-12-07).

Boots with a set of images whose log is DIRTY (tests/xfs/recovimg.sh: the factory's xdirty images,
crash images of the lib/xfs-log writer, dirty2.sh profiles) and the manifest disk of Linux's
recovered view of each, as extra virtio disks. For each image /bin/xfsrotest mounts it read-only
(the server replays the log into an in-memory overlay), walks the whole tree and compares names,
types, modes, owners, sizes, link counts, mtimes, sha256 of every file, symlinks and xattrs with
the manifest taken after LINUX replayed a copy; then the write fence (rw mount refused, creates
refused, raw writes to the device under the mount refused). The guest console must show the
in-memory replay line for every image. After the guest stops the host re-hashes every image:
not one byte may have changed (the replay never wrote the device).

The image set comes from $XFSRECOV_IMG (default ./xfsrecov-img, made by recovimg.sh when missing:
needs sudo for loop mounts of copies and the Linux xfs tools). Images share uuids, so the guest
picks each one by its position among the XFS disks (XFSRO_NTH).

Usage: LEANDROS_RUN_ID=<lane> python3 xfsrecov.py [aarch64|x86_64]
"""
import glob, hashlib, os, re, shutil, subprocess, sys

HERE = os.path.dirname(os.path.abspath(__file__))
REPO = os.path.abspath(os.path.join(HERE, "..", "..", ".."))
DRV = [sys.executable, os.path.join(HERE, "driver.py")]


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
    src = os.environ.get("XFSRECOV_IMG", os.path.join(REPO, "xfsrecov-img"))
    if not glob.glob(f"{src}/oracle-*"):
        rc = subprocess.run([os.path.join(REPO, "tests", "xfs", "recovimg.sh"), src], cwd=REPO,
                            env=dict(os.environ, TMPDIR=src)).returncode
        if rc != 0:
            print("FAIL xfsrecov: recovimg.sh failed"); return 1
    IMGS = sorted(os.path.basename(d)[len("oracle-"):] for d in glob.glob(f"{src}/oracle-*")
                  if os.path.exists(f"{src}/{os.path.basename(d)[7:]}.img"))
    if not IMGS:
        print("FAIL xfsrecov: no dirty images"); return 1
    tmp = os.path.join(REPO, f"xfsrecov-{rid}")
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
        for i, n in enumerate(IMGS):
            rc, out = drv("run", f"XFSRO_NTH={i} /bin/xfsrotest {n}", "1500", timeout=1600)
            print(out.strip()[-1500:])
            good = f"xfsrotest {n}: PASS" in out
            print(f"{'PASS' if good else 'FAIL'} xfsrecov guest {n}")
            allpass &= good
        rc, out = drv("run", "dmesg | grep 'dirty log replayed in memory' | wc -l", "60", timeout=120)
        m = re.findall(r"^\s*(\d+)\s*$", out, re.M)
        replayed = int(m[-1]) if m else 0
        good = replayed >= len(IMGS)
        print(f"{'PASS' if good else 'FAIL'} xfsrecov server replayed {replayed} dirty logs in memory ({len(IMGS)} images)")
        allpass &= good
        try: drv("stop", timeout=60)
        except subprocess.TimeoutExpired: pass
        after = {n: sparse_hash(f"{tmp}/{n}.img") for n in IMGS}
        for n in IMGS:
            same = before[n] == after[n]
            print(f"{'PASS' if same else 'FAIL'} xfsrecov image {n} unchanged (sha256 {before[n][:16]} -> {after[n][:16]})")
            allpass &= same
        ok = allpass
    finally:
        try: drv("stop", timeout=60)
        except subprocess.TimeoutExpired: pass
        shutil.rmtree(tmp, ignore_errors=True)
    print("PASS xfsrecov" if ok else "FAIL xfsrecov")
    return 0 if ok else 1


if __name__ == "__main__":
    sys.exit(main())
