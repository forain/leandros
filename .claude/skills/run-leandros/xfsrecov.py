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

Checks beyond the tree compare (lane xfsharden):
  * the image set must hold XFSRECOV_MIN (default 13: xdirty-1..3, xcr-1..6, xd2-1..4) images; recovimg.sh drops images silently
    (log not dirty, oracle failed) and a thin set must fail, not pass;
  * the console must show the in-memory replay line once more after EACH image's run;
  * parent pointers (not visible through the VFS) are compared on the host: `xlog pptrs` reads them
    from our in-memory replay of each image and must list exactly what Linux's replayed copy
    reports (oracle pptrs.txt); at least one pointer must have been compared in total;
  * negative control: every image is mounted again with the mount option `norecovery`
    (XFSRO_DATA) and the tree compare must then FAIL on every image, with the mount itself
    succeeding: an image whose replay changes nothing visible proves nothing.

Usage: LEANDROS_RUN_ID=<lane> python3 xfsrecov.py [aarch64|x86_64]
"""
import glob, hashlib, os, re, shutil, subprocess, sys

HERE = os.path.dirname(os.path.abspath(__file__))
REPO = os.path.abspath(os.path.join(HERE, "..", "..", ".."))
DRV = [sys.executable, os.path.join(HERE, "driver.py")]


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


def kclean(o):
    """Kernel log lines (`[  1.7] [FORK] ...`) are printed on the console while a command runs and can
    land in the middle of its output, even between the digits of a count: drop them before parsing."""
    return re.sub(r"\[\s*\d+\.\d+\][^\n]*", "", o)


def main():
    arch = sys.argv[1] if len(sys.argv) > 1 else os.environ.get("LEANDROS_TEST_ARCH", "aarch64")
    rid = os.environ.get("LEANDROS_RUN_ID", "x")
    need = int(os.environ.get("XFSRECOV_MIN", "13"))

    def complete(d):
        """oracle dir + image pairs in a set (the images are only read: every use copies them)"""
        return sum(1 for o in glob.glob(f"{d}/oracle-*") if os.path.exists(f"{d}/{os.path.basename(o)[7:]}.img"))

    src = os.environ.get("XFSRECOV_IMG")
    if not src:
        # A private worktree (the fsmod variant tree) has no set of its own: regenerating it needs sudo loop mounts
        # that fail under host contention (images silently dropped), so use a complete shared set when there is one.
        src = os.path.join(REPO, "xfsrecov-img")
        if complete(src) < need:
            # the directory tests/xfs/lib.sh picks: recovimg.sh below takes its factory images from there
            imgdir = os.environ.get("XFS_IMG_DIR") or os.environ.get("XFSIMG") or os.path.expanduser("~/xfsimg")
            for c in (os.path.join(imgdir, "xfsrecov-set"),
                      os.path.join(os.path.expanduser("~"), "code", "leandros", "xfsrecov-img")):
                if complete(c) >= need:
                    src = c
                    break
    for attempt in range(3):
        if complete(src) >= need:
            break
        # recovimg.sh drops an image when its Linux oracle (loop mount + replay) fails: redo the whole set
        # (only a set inside this tree is wiped; a shared or env-given set is left alone)
        if attempt and os.path.abspath(src).startswith(REPO + os.sep):
            for d in glob.glob(f"{src}/oracle-*") + glob.glob(f"{src}/*.img"):
                shutil.rmtree(d, ignore_errors=True) if os.path.isdir(d) else os.unlink(d)
        rc = subprocess.run([os.path.join(REPO, "tests", "xfs", "recovimg.sh"), src], cwd=REPO,
                            env=dict(os.environ, TMPDIR=src)).returncode
        if rc != 0:
            print("FAIL xfsrecov: recovimg.sh failed"); return 1
    IMGS = sorted(os.path.basename(d)[len("oracle-"):] for d in glob.glob(f"{src}/oracle-*")
                  if os.path.exists(f"{src}/{os.path.basename(d)[7:]}.img"))
    if not IMGS:
        print("FAIL xfsrecov: no dirty images"); return 1
    if len(IMGS) < need:
        print(f"FAIL xfsrecov: only {len(IMGS)} images ({' '.join(IMGS)}), need {need} (recovimg.sh dropped some)"); return 1
    # parent pointers: host-side compare of our in-memory replay with the oracle's listing
    host = subprocess.run(["rustc", "-vV"], capture_output=True, text=True, errors="replace").stdout
    host = re.search(r"^host: (.*)$", host, re.M).group(1)
    xlog = os.path.join(REPO, "target", host, "release", "examples", "xlog")
    subprocess.run(["cargo", "build", "-p", "xfs-log", "--example", "xlog", "--release", "--target", host, "-q"], cwd=REPO, check=True)
    npp, ppbad = 0, False
    for n in IMGS:
        pp = f"{src}/oracle-{n}/pptrs.txt"
        if not os.path.exists(pp):
            print(f"FAIL xfsrecov pptrs {n}: oracle has no pptrs.txt"); ppbad = True; continue
        r = subprocess.run([xlog, "pptrs", f"{src}/{n}.img", pp], capture_output=True, text=True, errors="replace")
        m = re.search(r"PPTRS paths (\d+) pointers (\d+) diff (\d+)", r.stdout)
        good = r.returncode == 0 and m is not None and m.group(3) == "0"
        print(f"{'PASS' if good else 'FAIL'} xfsrecov parent pointers {n}: {(m.group(0) if m else r.stdout.strip()[-200:])}")
        ppbad |= not good
        npp += int(m.group(2)) if m else 0
    if ppbad or npp == 0:
        print(f"FAIL xfsrecov: parent pointer compare ({npp} pointers compared)"); return 1
    tmp = os.path.join(REPO, f"xfsrecov-{rid}")
    os.makedirs(tmp, exist_ok=True)
    ok = False
    CRAFT = ["forkoff", "icreate", "blf"]
    # crash images whose replay is invisible to a tree walk (measured on aarch64 and x86_64)
    INVISIBLE = set(os.environ.get("XFSRECOV_INVISIBLE", "xcr-3").split())
    try:
        for n in IMGS:
            subprocess.run(["cp", "--sparse=always", f"{src}/{n}.img", f"{tmp}/{n}.img"], check=True)
        # hostile logs of the xfsint review (inode forkoff=255, wrapping ICREATE, blf_len=65535): the
        # server runs in the kernel, so each must be refused (EUCLEAN) without taking the guest down
        for k in CRAFT:
            subprocess.run(["cp", "--sparse=always", f"{src}/{IMGS[0]}.img", f"{tmp}/craft-{k}.img"], check=True)
            r = subprocess.run([xlog, "craft", f"{tmp}/craft-{k}.img", k], capture_output=True, text=True, errors="replace")
            r2 = subprocess.run([xlog, "refuses", f"{tmp}/craft-{k}.img"], capture_output=True, text=True, errors="replace")
            if r.returncode != 0 or r2.returncode != 0:
                print(f"FAIL xfsrecov: host does not refuse crafted {k}: {r.stderr[-200:]} {r2.stdout}"); return 1
        man = os.path.join(tmp, "manifest.img")
        subprocess.run([sys.executable, os.path.join(REPO, "tests", "xfs", "mkmanifest.py"), man]
                       + [f"{n}={src}/oracle-{n}:{tmp}/{n}.img" for n in IMGS], check=True)
        ALL = IMGS + [f"craft-{k}" for k in CRAFT]
        before = {n: sparse_hash(f"{tmp}/{n}.img") for n in ALL}
        extra = []
        for i, f in enumerate([f"{tmp}/{n}.img" for n in ALL] + [man]):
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

        def dmesg_count(pat, flags=""):
            # a periodic kernel line (the 5 s fslock report) can land in the middle of the typed command
            # and the driver then loses it (status=lost): ask again, a count of -1 only after 3 tries
            for _ in range(3):
                rc, o = drv("run", f"dmesg | grep -c {flags}'{pat}'", "60", timeout=120)
                m = re.findall(r"^\s*(\d+)\s*$", kclean(o), re.M)
                if m:
                    return int(m[-1])
            print(f"dmesg_count({pat!r}) unreadable, last output: {o.strip()[-300:]!r}")
            return -1

        replay_pat = "[d]irty log replayed in memory"
        seen = dmesg_count(replay_pat)
        for i, n in enumerate(IMGS):
            rc, out = drv("run", f"XFSRO_NTH={i} /bin/xfsrotest {n}", "1500", timeout=1600)
            print(out.strip()[-1500:])
            good = f"xfsrotest {n}: PASS" in out
            print(f"{'PASS' if good else 'FAIL'} xfsrecov guest {n}")
            allpass &= good
            now = dmesg_count(replay_pat)
            g2 = seen >= 0 and now > seen
            print(f"{'PASS' if g2 else 'FAIL'} xfsrecov server replayed {n} in memory (replay lines {seen} -> {now})")
            allpass &= g2
            seen = now
        # negative control: without replay the tree of a dirty image must differ from Linux's
        # recovered view, on every image (and the mount itself must work)
        nor_pat = "[r]eading the on-disk state as it lies"
        seen = dmesg_count(nor_pat)
        for i, n in enumerate(IMGS):
            rc, out = drv("run", f"XFSRO_DATA=norecovery XFSRO_NTH={i} /bin/xfsrotest {n}", "1500", timeout=1600)
            mounted = "mount_ro: PASS" in out
            differs = re.search(r"^(tree|hashes|symlinks|xattrs): FAIL", out, re.M) is not None
            now = dmesg_count(nor_pat)
            used = seen >= 0 and now > seen
            seen = now
            good = mounted and differs and used and f"xfsrotest {n}: FAIL" in out
            if mounted and used and not differs and n in INVISIBLE:
                # the replay of this image changes nothing a tree walk sees (measured): the control
                # cannot tell recovery from no recovery here, the other images carry the proof
                good = f"xfsrotest {n}: PASS" in out
                print(f"{'PASS' if good else 'FAIL'} xfsrecov norecovery control {n}: replay invisible to a tree walk (known), tree equal without it")
                allpass &= good
                continue
            print(f"{'PASS' if good else 'FAIL'} xfsrecov norecovery control {n} (mounted {mounted}, tree differs {differs}, norecovery path used {used})")
            if not good:
                print(out.strip()[-600:])
            allpass &= good
        # hostile logs: refused, guest alive afterwards
        for j, k in enumerate(CRAFT):
            n = f"craft-{k}"
            rc, out = drv("run", f"XFSRO_EXPECT_REFUSE=1 XFSRO_NTH={len(IMGS) + j} /bin/xfsrotest {n}", "300", timeout=400)
            good = f"xfsrotest {n}: PASS" in out
            print(f"{'PASS' if good else 'FAIL'} xfsrecov hostile log {k} refused with EUCLEAN, no panic")
            if not good:
                print(out.strip()[-600:])
            allpass &= good
        # Alive = the shell answers a plain command (the same shape as the dmesg counts that work all run;
        # the earlier one-liner with `$((6*7))` and two greps came back status=lost every time), and the
        # panic count read the same way is 0. A guest that never answers, or shows a panic line, fails.
        good = False
        for attempt in range(3):
            rc, out = drv("run", "echo guest-is-alive-ok", "120", timeout=200)
            if re.search(r"^guest-is-alive-ok\s*$", kclean(out), re.M):
                # lower-case patterns only: an upper-case bracket pattern ('[P]ANIC') is lost by the driver on both arches
                c1, c2 = dmesg_count("[p]anicked"), dmesg_count("[k]ernel [p]anic", "-i ")
                good = c1 == 0 and c2 == 0
                print(f"panic line counts: 'panicked at' {c1}, 'KERNEL PANIC' {c2}")
                if not good:
                    print(drv("run", "dmesg | grep -i -e '[p]anicked' -e '[k]ernel [p]anic' | tail -5", "60", timeout=120)[1][-1200:])
                break
            print(f"alive check attempt {attempt + 1}: no answer: {kclean(out).strip()[-120:]!r}")
            try:
                with open(f"/tmp/leandros{os.environ.get('LEANDROS_RUN_ID') and '-' + os.environ['LEANDROS_RUN_ID'] or ''}-serial.log", "rb") as sf:
                    sf.seek(0, 2); sf.seek(max(0, sf.tell() - 1500))
                    print("serial tail:", repr(sf.read().decode("utf-8", "replace")[-1500:]))
            except OSError as e:
                print("serial tail unavailable:", e)
        print(f"{'PASS' if good else 'FAIL'} xfsrecov guest alive after the hostile logs, no panic in dmesg")
        allpass &= good
        try: drv("stop", timeout=60)
        except subprocess.TimeoutExpired: pass
        after = {n: sparse_hash(f"{tmp}/{n}.img") for n in ALL}
        for n in ALL:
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
