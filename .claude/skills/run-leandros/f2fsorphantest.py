#!/usr/bin/env python3
"""f2fsorphantest.py [aarch64|x86_64]

Persisted orphan list of f2fs (lane f2fsorphan), on a fresh 64 MiB volume
attached as an extra disk (run id `<caller>-f2fsorph`):

  1. boot, mount; `f2fstest holdorphan` writes a 2 MiB file, unlinks it
     while open, syncs (a checkpoint is cut while the file is unlinked but
     open) and keeps it open; then the machine is powered off (QEMU quit);
  2. fsck of the crashed image passes, and with --strict-leaks too (the
     listed orphan owns its blocks), and it reports the orphan list;
  3. boot, mount: the log shows "orphan inodes reaped at mount: 1"; umount;
  4. fsck --strict-leaks passes: the 2 MiB came back. Before the fix the
     inode survived with no name and its blocks leaked forever.
  5. (lane f2fsorph3) hold a second orphan and power off again; boot, mount
     -o ro, umount: the on-disk list is still "orphan list: 1"; mount -o ro,
     `mount -o remount,rw`, write + sync, umount: the log shows "orphan
     inodes reaped at remount: 1" and fsck --strict-leaks passes. Before the
     fix the first read-write checkpoint dropped the list and the inode leaked.
Exit 0 iff every step passes.
"""
import importlib.util
import os
import hostclean
import struct
import subprocess
import sys
import zlib

HERE = os.path.dirname(os.path.abspath(__file__))
REPO = os.path.abspath(os.path.join(HERE, "..", "..", ".."))
LABEL = "f2fsorph-test"

caller = os.environ.get("LEANDROS_RUN_ID", "")
os.environ["LEANDROS_RUN_ID"] = f"{caller}-f2fsorph" if caller else "f2fsorph"
os.environ.pop("LEANDROS_USB_STICK", None)
sys.path.insert(0, HERE)
import driver  # noqa: E402


def stop_caller_vm(caller):
    """Under `runtests host:` the caller's VM still holds the write lock on the
    root image, so this test's own QEMU would exit at once ("Failed to get
    write lock", seen as "shell prompt not seen"). Stop it first."""
    if caller:
        subprocess.run([sys.executable, os.path.join(os.path.dirname(os.path.abspath(__file__)), "driver.py"), "stop"],
                       env=dict(os.environ, LEANDROS_RUN_ID=caller), capture_output=True, timeout=120)

sys.path.insert(0, os.path.join(REPO, "scripts"))
import f2fslx  # noqa: E402

spec = importlib.util.spec_from_file_location("fsckf2fs", os.path.join(REPO, "scripts", "fsck-f2fs.py"))
fsckmod = importlib.util.module_from_spec(spec)
spec.loader.exec_module(fsckmod)



def relabel(img, label=LABEL):
    name = label.encode("utf-16-le")
    with open(img, "r+b") as f:
        for base in (0, 4096):
            f.seek(base + 1024 + 124)
            f.write(name + bytes(1024 - len(name)))



def fsck_out(img, strict=False):
    r = subprocess.run([sys.executable, os.path.join(REPO, "scripts", "fsck-f2fs.py"), img]
                       + (["--strict-leaks"] if strict else []), capture_output=True, text=True, errors="replace", timeout=600)
    return r.returncode, r.stdout


def main(argv):
    stop_caller_vm(caller)
    arch = os.environ.get("LEANDROS_TEST_ARCH", "aarch64")
    for a in argv:
        if a in ("aarch64", "x86_64"):
            arch = a
        else:
            sys.exit(__doc__)
    out = os.environ.get("F2FSORPH_OUT", f"/tmp/f2fsorph-{arch}{('-' + caller) if caller else ''}")
    os.makedirs(out, exist_ok=True)
    hostclean.track(out, glob="/tmp/f2fsorph-*")
    img = os.path.join(out, "orph.img")
    if os.path.exists(img):
        os.unlink(img)
    subprocess.run([sys.executable, os.path.join(REPO, "scripts", "mkfs-f2fs-home.py"), "create", img,
                    "--size", "64M"], check=True, stdout=subprocess.DEVNULL)
    relabel(img)
    extra0 = os.environ.get("LEANDROS_QEMU_EXTRA", "")
    pci = "virtio-blk-pci,drive=orphdisk" + (",disable-legacy=on" if arch == "aarch64" else "")
    os.environ["LEANDROS_QEMU_EXTRA"] = (os.environ.get("LEANDROS_QEMU_EXTRA", "") +
                                         f" -drive if=none,id=orphdisk,format=raw,file={img} -device {pci}").strip()
    fails = []

    def boot():
        driver.cmd_start(arch)
        driver.cmd_login("root", "root", timeout=int(90 * driver.wait_scale(arch)))

    def run(c, t=120):
        return driver.serial_run(c, timeout=t, arch=arch)["output"]

    def mount(opt=""):
        return run(f"mkdir -p /mnt/op && mount -t f2fs {opt}LABEL={LABEL} /mnt/op && echo MOUNT_OK || echo MOUNT_FAIL", 120)

    def dmesg():
        run("echo SYNC", 10)
        lf = f"/tmp/leandros-{os.environ['LEANDROS_RUN_ID']}-serial-full.log"
        o = open(lf, errors="replace").read() if os.path.exists(lf) else ""
        return "\n".join(l for l in o.splitlines() if driver.full_log_has(l, "F2FS"))

    def check(name, cond, detail=""):
        print(f"{name}: {'PASS' if cond else 'FAIL'} {detail}", flush=True)
        if not cond:
            fails.append(name)

    boot()
    check("mount", "MOUNT_OK" in mount())
    run("( /bin/f2fstest holdorphan /mnt/op > /tmp/ho.log 2>&1 & )", 20)  # the wrapper appends "; ..."
    r = ""
    for _ in range(12):
        r = run("sleep 5; cat /tmp/ho.log", 30)
        if "HELD" in r or "FAIL" in r:
            break
    check("2 MiB file unlinked while open + sync", "HELD" in r, r.strip()[-160:])
    driver.cmd_stop()  # QEMU quit: a power cut, no umount

    rc, o = fsck_out(img)
    check("crashed image: fsck", rc == 0, o.strip()[-200:])
    check("crashed image: orphan list reported", "orphan list: 1" in o, "")
    rc, o = fsck_out(img, strict=True)
    check("crashed image: fsck --strict-leaks", rc == 0, o.strip()[-200:])

    boot()
    check("remount", "MOUNT_OK" in mount())
    log = dmesg()
    check("orphan reaped at mount", driver.full_log_has(log, "orphan inodes reaped at mount: 1"),
          "\n".join(l for l in log.splitlines() if "orphan" in l)[-200:])
    r = run("umount /mnt/op && echo UMOUNT_OK", 120)
    check("umount", "UMOUNT_OK" in r)
    driver.cmd_stop()
    rc, o = fsck_out(img, strict=True)
    check("after remount: fsck --strict-leaks", rc == 0, o.strip()[-200:])

    # Phase 2: the list must survive a read-only mount and be reaped at the
    # read-write remount.
    boot()
    check("ro phase: mount", "MOUNT_OK" in mount())
    run("( /bin/f2fstest holdorphan /mnt/op > /tmp/ho.log 2>&1 & )", 20)
    r = ""
    for _ in range(12):
        r = run("sleep 5; cat /tmp/ho.log", 30)
        if "HELD" in r or "FAIL" in r:
            break
    check("ro phase: orphan held", "HELD" in r, r.strip()[-160:])
    driver.cmd_stop()
    rc, o = fsck_out(img)
    check("ro phase: crashed image lists the orphan", rc == 0 and "orphan list: 1" in o, o.strip()[-200:])

    boot()
    check("ro phase: mount -o ro", "MOUNT_OK" in mount("-o ro "))
    r = run("umount /mnt/op && echo UMOUNT_OK", 120)
    check("ro phase: umount ro", "UMOUNT_OK" in r)
    check("ro phase: mount -o ro again", "MOUNT_OK" in mount("-o ro "))
    r = run("/bin/f2fstest getflags /mnt/op", 30)
    check("ro phase: FS_IOC_GETFLAGS works on a ro mount", "GETFLAGS_OK" in r, r.strip()[-160:])
    r = run("mount -o remount,rw /mnt/op && echo RW_OK; dd if=/dev/zero of=/mnt/op/after bs=4096 count=8 && sync && echo W_OK", 120)
    check("ro phase: remount rw + write", "RW_OK" in r and "W_OK" in r, r.strip()[-160:])
    log = dmesg()
    check("ro phase: orphan reaped at remount", driver.full_log_has(log, "orphan inodes reaped at remount: 1"),
          "\n".join(l for l in log.splitlines() if "orphan" in l)[-200:])
    r = run("umount /mnt/op && echo UMOUNT_OK", 120)
    check("ro phase: umount", "UMOUNT_OK" in r)
    driver.cmd_stop()
    rc, o = fsck_out(img, strict=True)
    check("ro phase: fsck --strict-leaks", rc == 0, o.strip()[-200:])

    # Phase 3 (lane homenotdir): stale orphan ids must not reclaim reused nids.
    # Needs more room than the 64 MiB image: its own 512 MiB disk and label.
    label2 = "f2fsreuse-test"
    img2 = os.path.join(out, "reuse.img")
    if os.path.exists(img2):
        os.unlink(img2)
    subprocess.run([sys.executable, os.path.join(REPO, "scripts", "mkfs-f2fs-home.py"), "create", img2,
                    "--size", "512M"], check=True, stdout=subprocess.DEVNULL)
    relabel(img2, label2)
    pci2 = "virtio-blk-pci,drive=reusedisk" + (",disable-legacy=on" if arch == "aarch64" else "")
    os.environ["LEANDROS_QEMU_EXTRA"] = (extra0 + f" -drive if=none,id=reusedisk,format=raw,file={img2} -device {pci2}").strip()
    boot()
    r = run(f"mkdir -p /mnt/or && mount -t f2fs LABEL={label2} /mnt/or && echo MOUNT_OK || echo MOUNT_FAIL", 120)
    check("orphanreuse: mount", "MOUNT_OK" in r)
    r = run("/bin/f2fstest orphanreuse /mnt/or/orphanreuse; echo RC=$?", 900)
    check("orphanreuse: guest", "orphanreuse: PASS" in r and "FAIL" not in r, r.strip()[-200:])
    r = run("umount /mnt/or && echo UMOUNT_OK", 120)
    check("orphanreuse: umount", "UMOUNT_OK" in r)
    driver.cmd_stop()
    rc, o = fsck_out(img2, strict=True)
    rc2, o2 = subprocess.run([sys.executable, os.path.join(REPO, "scripts", "fsck-f2fs.py"), img2, "--strict-links"],
                             capture_output=True, text=True, errors="replace", timeout=600).returncode, ""
    check("orphanreuse: fsck --strict-leaks", rc == 0, o.strip()[-300:])
    check("orphanreuse: fsck --strict-links", rc2 == 0, "")

    # Phase 4 (lane fsyncbfree): fsync must make a new file durable (power cut
    # right after it returns) and statfs f_bfree must show its blocks at once.
    os.environ["LEANDROS_QEMU_EXTRA"] = (extra0 + f" -drive if=none,id=orphdisk,format=raw,file={img} -device {pci}").strip()
    boot()
    # Same check on the root f2fs, first thing after a fresh boot (lane flakeacct saw f_bfree unchanged here).
    r = run("mkdir -p /root/fdb && /bin/f2fstest fsyncdur_bfree /root/fdb; echo RC=$?", 120)
    check("fsyncdur: root f2fs bfree drops at fsync (fresh boot)", "FSYNCDUR_DONE" in r, r.strip()[-200:])
    check("fsyncdur: mount", "MOUNT_OK" in mount())
    run("( /bin/f2fstest fsyncdur_write /mnt/op > /tmp/fd.log 2>&1 & )", 20)
    r = ""
    for _ in range(12):
        r = run("sleep 3; cat /tmp/fd.log", 30)
        if "SYNCED" in r or "FAIL" in r:
            break
    check("fsyncdur: fsync + bfree dropped", "SYNCED" in r, r.strip()[-200:])
    driver.cmd_stop()  # power cut right after fsync, no sync/umount
    boot()
    check("fsyncdur: remount", "MOUNT_OK" in mount())
    r = run("/bin/f2fstest fsyncdur_verify /mnt/op; echo RC=$?", 120)
    check("fsyncdur: data durable after power cut", "fsyncdur verify: PASS" in r, r.strip()[-200:])
    run("umount /mnt/op", 120)
    driver.cmd_stop()

    # Phase 5 (lane f2fsrange): a fallocate reservation (NEW_ADDR slots) is durable across a power cut
    # after fsync, counts against free space after the remount, and the volume stays fsck-clean.
    boot()
    check("fallocdur: mount", "MOUNT_OK" in mount())
    run("( /bin/f2fstest fallocdur_write /mnt/op > /tmp/fa.log 2>&1 & )", 20)
    r = ""
    for _ in range(12):
        r = run("sleep 3; cat /tmp/fa.log", 30)
        if "SYNCED" in r or "FAIL" in r:
            break
    check("fallocdur: reserve + write + fsync, bfree dropped", "SYNCED" in r, r.strip()[-200:])
    driver.cmd_stop()  # power cut right after fsync, no sync/umount
    boot()
    check("fallocdur: remount", "MOUNT_OK" in mount())
    r = run("/bin/f2fstest fallocdur_verify /mnt/op; echo RC=$?", 120)
    check("fallocdur: reservation durable after power cut", "fallocdur verify: PASS" in r, r.strip()[-200:])
    r = run("umount /mnt/op && echo UMOUNT_OK", 120)
    check("fallocdur: umount", "UMOUNT_OK" in r)
    driver.cmd_stop()
    rc, o = fsck_out(img, strict=True)
    check("fallocdur: fsck --strict-leaks", rc == 0, o.strip()[-300:])

    # Phase 6 (lane f2fsrange): a reservation must survive read-only mount -> remount rw -> checkpoint:
    # the mount-time count (fast path, f2fs.reservecheck=1 cross-checks it against the NAT walk) is the
    # same on a ro mount, and the refunded count after the cycle is exact.
    import imgclone, shutil
    src = os.environ.get("LEANDROS_DISK_IMAGE") or os.path.join(REPO, f"leandros-limine-{arch}.img")
    cimg = os.path.join(out, f"reservecheck-{arch}.img")
    if os.path.exists(cimg):
        os.unlink(cimg)
    if subprocess.run([*imgclone.CPC, src, cimg]).returncode != 0:
        shutil.copyfile(src, cimg)
    subprocess.run([os.path.join(REPO, "scripts", "set-image-cmdline.sh"), cimg, "f2fs.reservecheck=1"],
                   check=True, stdout=subprocess.DEVNULL)
    saved_img = os.environ.get("LEANDROS_DISK_IMAGE")
    os.environ["LEANDROS_DISK_IMAGE"] = cimg
    boot()
    check("rsv: mount", "MOUNT_OK" in mount())
    run("( /bin/f2fstest fallocdur_write /mnt/op > /tmp/fa.log 2>&1 & )", 20)
    r = ""
    for _ in range(12):
        r = run("sleep 3; cat /tmp/fa.log", 30)
        if "SYNCED" in r or "FAIL" in r:
            break
    check("rsv: reserve + fsync", "SYNCED" in r, r.strip()[-200:])
    run("for d in /proc/[0-9]*; do read c < $d/comm; [ \"$c\" = f2fstest ] && kill ${d#/proc/}; done 2>/dev/null; sleep 1", 20)
    r = run("umount /mnt/op && echo UMOUNT_OK", 120)
    check("rsv: umount", "UMOUNT_OK" in r)
    check("rsv: mount -o ro", "MOUNT_OK" in mount("-o ro "))
    r = run("mount -o remount,rw /mnt/op && echo RW_OK; dd if=/dev/zero of=/mnt/op/after bs=4096 count=8 && sync && echo W_OK", 120)
    check("rsv: remount rw + write", "RW_OK" in r and "W_OK" in r, r.strip()[-160:])
    r = run("umount /mnt/op && echo UMOUNT_OK", 120)
    check("rsv: umount after rw", "UMOUNT_OK" in r)
    check("rsv: mount again", "MOUNT_OK" in mount())
    r = run("/bin/f2fstest fallocdur_verify /mnt/op; echo RC=$?", 120)
    check("rsv: reservation count exact after ro->rw cycle", "fallocdur verify: PASS" in r, r.strip()[-200:])
    r = run("umount /mnt/op && echo UMOUNT_OK", 120)
    check("rsv: final umount", "UMOUNT_OK" in r)
    log = dmesg()
    chk = [l for l in log.splitlines() if driver.full_log_has(l, "reserved recount check")]
    check("rsv: fast path agrees with the walk", chk and all(driver.full_log_has(l, "check: ok") for l in chk), "\n".join(chk)[-300:])
    driver.cmd_stop()
    if saved_img is None:
        os.environ.pop("LEANDROS_DISK_IMAGE", None)
    else:
        os.environ["LEANDROS_DISK_IMAGE"] = saved_img
    rc, o = fsck_out(img, strict=True)
    check("rsv: fsck --strict-leaks", rc == 0, o.strip()[-300:])

    # Phase 7 (lane f2fsreserve): the reservation count is kept incrementally (checkpoint surplus over the
    # SIT, then roll-forward and orphan reap adjust it): after a power cut in each reservation state the
    # fast count must equal the NAT walk (f2fs.reservecheck=1 prints both) and the volume must be clean.
    os.environ["LEANDROS_DISK_IMAGE"] = cimg

    def rsv_case(mode, want):
        boot()
        check(f"rsvcut {mode}: mount", "MOUNT_OK" in mount())
        run(f"( /bin/f2fstest rsvcut /mnt/op {mode} > /tmp/rc.log 2>&1 & )", 20)
        r = ""
        for _ in range(12):
            r = run("sleep 3; cat /tmp/rc.log", 30)
            if want in r or "FAIL" in r:
                break
        check(f"rsvcut {mode}: crash image prepared", want in r, r.strip()[-200:])
        driver.cmd_stop()  # power cut, no umount

    # `base`: F2FS lines before the test volume's mount (the root volume prints the same lines at boot,
    # which must not satisfy these checks). `n`: check lines expected from the test volume.
    def rsv_lines(mode, what, base, n=1, rf=False):
        log = dmesg().splitlines()[base:]
        chk = [l for l in log if driver.full_log_has(l, "reserved recount check")]
        check(f"rsvcut {mode}: {what} check line ok", len(chk) >= n and all(driver.full_log_has(l, "check: ok") for l in chk), "\n".join(chk)[-300:])
        check(f"rsvcut {mode}: no NAT walk", not any(driver.full_log_has(l, "recounted from the NAT") for l in log))
        if rf:
            check(f"rsvcut {mode}: fsync record rolled forward", any(driver.full_log_has(l, "fsync record(s)") for l in log), "\n".join(log)[-300:])

    for mode, want in (("new", "SYNCED"), ("inplace", "SYNCED"), ("punch", "SYNCED"), ("multi", "SYNCED"),
                       ("orphan", "HELD")):
        rsv_case(mode, want)
        boot()
        base = len(dmesg().splitlines())
        check(f"rsvcut {mode}: remount", "MOUNT_OK" in mount())
        if mode == "orphan":
            check("rsvcut orphan: reaped at mount", "orphan inodes reaped at mount: 1" in dmesg(), "")
        rsv_lines(mode, "mount", base, rf=mode != "orphan")
        r = run("ls -l /mnt/op | head -20; umount /mnt/op && echo UMOUNT_OK", 120)
        check(f"rsvcut {mode}: umount", "UMOUNT_OK" in r)
        driver.cmd_stop()
        rc, o = fsck_out(img, strict=True)
        check(f"rsvcut {mode}: fsck --strict-leaks", rc == 0, o.strip()[-300:])

    # ro mount of the crashed orphan-with-reservation image, then remount rw reaps it.
    rsv_case("orphan", "HELD")
    boot()
    base = len(dmesg().splitlines())
    check("rsvcut ro: mount -o ro", "MOUNT_OK" in mount("-o ro "))
    r = run("mount -o remount,rw /mnt/op && echo RW_OK; dd if=/dev/zero of=/mnt/op/after2 bs=4096 count=8 && sync && echo W_OK", 120)
    check("rsvcut ro: remount rw + write", "RW_OK" in r and "W_OK" in r, r.strip()[-160:])
    check("rsvcut ro: orphan reaped at remount", "orphan inodes reaped at remount: 1" in dmesg(), "")
    rsv_lines("ro", "mount/remount", base, n=2)
    r = run("umount /mnt/op && echo UMOUNT_OK", 120)
    check("rsvcut ro: umount", "UMOUNT_OK" in r)
    driver.cmd_stop()
    rc, o = fsck_out(img, strict=True)
    check("rsvcut ro: fsck --strict-leaks", rc == 0, o.strip()[-300:])

    # Phase 8 (f2fs-reserve-count-trust): a count that cannot be trusted. The volume holds reservations
    # (the rc-* files) and a clean checkpoint; the commit block is edited as another writer would leave it.
    def cp_edit(how):
        """how: `old` (a kernel that did not count reservations: block count without them, no mark),
        `range` (block count beyond the volume), `low` (count too low, but vouched for), `linux` (Linux wrote it
        after a kernel that vouched for the count), `linuxold` (after one that did not). Returns the
        reservations the untouched checkpoint vouched for."""
        with open(img, "r+b") as f:
            f.seek(1024)
            sb = f.read(100)
            cpb, pack = struct.unpack_from("<I", sb, 76)[0], struct.unpack_from("<I", sb, 52)[0] // 2 * 512

            def rd(n):
                f.seek(n * 4096)
                return bytearray(f.read(4096))
            at = max((cpb, cpb + pack), key=lambda n: struct.unpack_from("<Q", rd(n), 0)[0])
            total = struct.unpack_from("<I", rd(at), 136)[0]
            n = f2fslx.resv_mark(rd(at))
            for blk in (at, at + total - 1):
                b = rd(blk)
                valid = struct.unpack_from("<Q", b, 16)[0]
                if how.startswith("linux"):
                    struct.pack_into("<Q", b, 0, struct.unpack_from("<Q", b, 0)[0] + 1)  # a new version, the rest carried on
                else:
                    struct.pack_into("<Q", b, 16, 1 << 40 if how == "range" else valid - (n or 0))
                if how in ("old", "linuxold"):
                    b[2064:2076] = bytes(12)
                elif how == "low":
                    f2fslx.mark_resv(b, 0)
                f2fslx.seal_cp(b)
                f.seek(blk * 4096)
                f.write(b)
        return n

    for how in ("linux", "linuxold", "old", "range", "low"):
        n = cp_edit(how)
        check(f"resvcount {how}: the checkpoint held reservations", bool(n), str(n))
        boot()
        base = len(dmesg().splitlines())
        check(f"resvcount {how}: mount", "MOUNT_OK" in mount())
        if how == "low":
            # Trusted at mount (reservecheck shows the mismatch); giving the blocks back proves it wrong.
            r = run("rm /mnt/op/rcm-0 && sync && echo RM_OK", 120)
            check("resvcount low: remove a reserved file", "RM_OK" in r, r.strip()[-160:])
            check("resvcount low: underflow reported", "more reserved blocks released" in "\n".join(dmesg().splitlines()[base:]))
        else:
            r = run("echo x > /mnt/op/after-count && sync && echo W_OK", 120)
            check(f"resvcount {how}: write", "W_OK" in r, r.strip()[-160:])
        log = dmesg().splitlines()[base:]
        walks = sum(driver.full_log_has(l, "reservations recounted from the NAT") for l in log)
        if how == "linux":
            check("resvcount linux: taken as Linux wrote it", walks == 0 and any(driver.full_log_has(l, "foreign checkpoint") for l in log), "\n".join(log)[-300:])
            rsv_lines(how, "mount", base)
        else:
            check(f"resvcount {how}: recounted once", walks == 1, "\n".join(log)[-300:])
        check(f"resvcount {how}: umount", "UMOUNT_OK" in run("umount /mnt/op && echo UMOUNT_OK", 120))
        base = len(dmesg().splitlines())
        check(f"resvcount {how}: mount again", "MOUNT_OK" in mount())
        rsv_lines(how, "second mount", base)
        run("umount /mnt/op", 120)
        driver.cmd_stop()
        rc, o = fsck_out(img, strict=True)
        check(f"resvcount {how}: fsck --strict-leaks", rc == 0, o.strip()[-300:])

    # A node block that cannot be read during that walk: the count stays the checkpoint's, and the volume can still be
    # written. The sector is good again at the next boot, which counts.
    def file_inode_block():
        """Block of the inode of a regular file that no mount reads by itself."""
        v = fsckmod.Vol(img)
        for nid in range(4, 455 * 8):
            a = v.nat(nid)
            if a not in (0, 0xffffffff) and v.nat_ino(nid) == nid:
                b = v.blk(a)
                if struct.unpack_from("<H", b, 0)[0] & 0o170000 == 0o100000:
                    return a
        return None

    n = cp_edit("old")
    bad = file_inode_block()
    check("resvcount bad sector: a reservation and an inode to spoil", bool(n) and bool(bad), f"{n} {bad}")
    cfg = img + ".blkdebug"
    with open(cfg, "w") as f:
        f.write(f'[inject-error]\nevent = "read_aio"\niotype = "read"\nsector = "{(bad or 0) * 8}"\nerrno = "5"\n'
                'immediately = "off"\nonce = "off"\n')
    good_drive = os.environ["LEANDROS_QEMU_EXTRA"]
    os.environ["LEANDROS_QEMU_EXTRA"] = (extra0 + f" -drive if=none,id=orphdisk,driver=raw,file.driver=blkdebug,file.config={cfg},"
                                         f"file.image.driver=file,file.image.filename={img} -device {pci}").strip()
    boot()
    check("resvcount bad sector: mount", "MOUNT_OK" in mount())
    log = dmesg()
    check("resvcount bad sector: the walk hit it", driver.full_log_has(log, "reservations could not be counted"), log[-300:])
    r = run("echo x > /mnt/op/after-bad && sync && echo y >> /mnt/op/after-bad && sync && echo W_OK", 120)
    check("resvcount bad sector: still writable", "W_OK" in r, r.strip()[-160:])
    check("resvcount bad sector: not stopped", not any(driver.full_log_has(l, "[F2FS]") and driver.full_log_has(l, "read-only") for l in dmesg().splitlines()))
    check("resvcount bad sector: umount", "UMOUNT_OK" in run("umount /mnt/op && echo UMOUNT_OK", 120))
    driver.cmd_stop()
    os.environ["LEANDROS_QEMU_EXTRA"] = good_drive
    os.unlink(cfg)
    boot()
    base = len(dmesg().splitlines())
    check("resvcount bad sector: mount on a good disk", "MOUNT_OK" in mount())
    check("resvcount bad sector: counted now", any(driver.full_log_has(l, "recounted from the NAT") for l in dmesg().splitlines()[base:]))
    r = run("cat /mnt/op/after-bad | wc -l; umount /mnt/op && echo UMOUNT_OK", 120)
    check("resvcount bad sector: both lines are there", "2" in r.split() and "UMOUNT_OK" in r, r.strip()[-160:])
    driver.cmd_stop()
    rc, o = fsck_out(img, strict=True)
    check("resvcount bad sector: fsck --strict-leaks", rc == 0, o.strip()[-300:])

    # A replay that leaves the volume over-full with reservations still restores every name. With the Linux chain on, an fsync
    # takes a checkpoint before Linux would run out of room, so this state no longer arises there; it still does with
    # f2fs.lxchain=0 and on volumes of older kernels. The crash is made that way, the replay runs with the defaults.
    def cmdline(line):
        subprocess.run([os.path.join(REPO, "scripts", "set-image-cmdline.sh"), cimg, line], check=True, stdout=subprocess.DEVNULL)

    cmdline("f2fs.reservecheck=1 f2fs.lxchain=0")
    rsv_case("full", "SYNCED")
    cmdline("f2fs.reservecheck=1")
    boot()
    base = len(dmesg().splitlines())
    check("rsvcut full: remount", "MOUNT_OK" in mount())
    rsv_lines("full", "mount", base, rf=True)
    r = run("ls /mnt/op/rcf-a /mnt/op/rcf-b > /dev/null && echo BOTH; ls /mnt/op/rcf-d*/new | wc -l", 120)
    check("rsvcut full: reserved files and all 11 new names", "BOTH" in r and "11" in r.split(), r.strip()[-200:])
    r = run("rm /mnt/op/rcf-a /mnt/op/rcf-b && umount /mnt/op && echo UMOUNT_OK", 120)
    check("rsvcut full: remove both and umount", "UMOUNT_OK" in r, r.strip()[-160:])
    driver.cmd_stop()
    rc, o = fsck_out(img, strict=True)
    check("rsvcut full: fsck --strict-leaks", rc == 0, o.strip()[-300:])

    print("f2fsorphantest:", "PASS" if not fails else f"FAIL ({', '.join(fails)})", flush=True)
    return 0 if not fails else 1


if __name__ == "__main__":
    sys.exit(hostclean.run(main, sys.argv[1:]))
