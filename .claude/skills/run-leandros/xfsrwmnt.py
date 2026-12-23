#!/usr/bin/env python3
"""XFS read-write mount, first half of W7 (lane xfsw7a, design orch/designs/xfsrw-wiring.md).

Boots the guest twice with private copies of the boot image and extra virtio disks made here (mkfs.xfs images, never a real device):

  boot 1, `xfs.rw=1 xfs.rw_uuid=<A,C,D>`:
    A   listed, passes the gate. mount rw; chmod, chown, touch work and read back; writing file data is refused (EROFS: write,
        truncate, creating a file for writing, which leaves no name behind); names work: mkdir, rmdir, mknod, ln, ln -s (target in
        the inode and in a block), mv (over a file, of a directory), rm, rm -r of 300 entries, xattrs, an unlinked open file;
        raw writes to the device under the mount refused, a second mount (rw or ro) EBUSY; df works; umount.
        Host afterwards: `xfs_repair -n` clean, the log is clean (valid unmount record), the attributes are on disk (xfs_db), a
        Linux loop mount of the image FILE sees them, the changes are exactly the setattr (tree equal otherwise).
    B   volume UUID not listed: a rw mount is refused (EROFS), the image is byte-identical afterwards, `-o ro` works.
    D   parent pointers (gate rule): rw refused, image identical, `-o ro` works.
    C   `killmt 200 fsmark`: processes killed during changes, syncs and unmounts; remount read-only and umount work afterwards. Then
        chmod + fsync of the file, then the VM is killed (no umount): a Linux loop mount of a COPY replays the log and shows the new
        mode, so the acknowledged fsync reached the log.
    RS  control for the fence: an unmounted volume takes a raw write (the same dd that A refused), so the refusal proves the fence.
    P   write-protected disk, listed: `mountopt protected`: a rw mount is refused by mount(2) and by fsopen/fsconfig, `ro` works through
        fsopen/fsmount, no change to rw.
    V   `mountopt volume-flags`: each mount flag of a read-only mount, shown and in force, at the mount and by a remount.
  boot 2, default command line (xfs.rw=0): P again, and A and B mounted rw are refused (EROFS), `-o ro` works, every image is byte-identical.

After each guest stops the host re-hashes the images. Image FILES only: nothing here touches a block device or /data.
Usage: LEANDROS_RUN_ID=<lane> python3 xfsrwmnt.py [aarch64|x86_64]
"""
import hashlib, os, re, shutil, subprocess, sys

HERE = os.path.dirname(os.path.abspath(__file__))
REPO = os.path.abspath(os.path.join(HERE, "..", "..", ".."))
sys.path.insert(0, HERE)
import linuxtool  # noqa: E402
linuxtool.install_infra_hook()
DRV = [sys.executable, os.path.join(HERE, "driver.py")]
FEAT = "crc=1,finobt=1,rmapbt=1,reflink=1,bigtime=1,inobtcount=1,metadir=0"
CHECKS = []


def drv(*args, timeout=200, env=None):
    p = subprocess.run(DRV + list(args), capture_output=True, text=True, errors="replace", timeout=timeout, env=env, cwd=REPO)
    return p.returncode, p.stdout + p.stderr


def check(name, good, detail=""):
    CHECKS.append(bool(good))
    print(f"{'PASS' if good else 'FAIL'} xfsrwmnt {name}" + ("" if good else f"  [{detail[-300:]}]"))
    return bool(good)


def sparse_hash(path):
    """sha256 over the allocated extents (offset, bytes) plus the size."""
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


def same(a, b):
    """Byte-for-byte equal contents (holes read as zeros, so a file QEMU allocated differently still compares equal)."""
    return subprocess.run(["cmp", "-s", a, b]).returncode == 0


def run(cmd, **kw):
    """A host command (cmp, stat, ...) or, for the Linux file system tools, linuxtool (native or a Linux VM; rc/stdout/stderr
    exact; a tool or VM failure raises InfraError, exit 3). Image files named in the argv are attached to the VM."""
    if cmd[0] in LINUX_TOOLS:
        imgs = [a for a in cmd[1:] if a.endswith((".img", ".loop")) and os.path.isfile(a)]
        return linuxtool.run(cmd, imgs, writable=cmd[0] in WRITERS, env=kw.get("env"), files=kw.get("files"))
    return subprocess.run(cmd, capture_output=True, text=True, errors="replace", **kw)


LINUX_TOOLS = {"mkfs.xfs", "xfs_db", "xfs_repair", "xfs_logprint"}
WRITERS = {"mkfs.xfs"}


def mkimg(path, label, parent=0, size="512M"):
    """A populated volume (files f1 f2, directory d with f3, symlink sl)."""
    if os.path.exists(path):
        os.unlink(path)
    with open(path, "wb") as f:
        f.truncate(int(size[:-1]) << 20)
    r = run(["mkfs.xfs", "-q", "-f", "-L", label, "-m", FEAT, "-i", "sparse=1,nrext64=1,exchange=1", "-n", f"parent={parent},ftype=1",
             "-d", "agcount=4", path])
    assert r.returncode == 0, r.stderr
    # populate with a real Linux mount (Alpine's mkfs.xfs -p crashes under musl, so no prototype file; same in both modes)
    p = linuxtool.mount_run(path, "xfs", "(cd /mnt/t && echo one > f1 && echo two > f2 && mkdir d && echo three > d/f3 && ln -s f1 sl "
                            "&& chmod 644 f1 f2 d/f3 && chmod 755 d)", writable=True)
    assert p.returncode == 0, (p.stdout + p.stderr + p.kernel_log)[-400:]
    u = run(["xfs_db", "-r", "-c", "uuid", path]).stdout.split("=")[-1].strip()
    return u


def linux_attrs(img, tmp):
    """Linux (a real Linux mount of the image FILE, made above) gives `acl` an ACL and `cap` a file capability, both in attribute
    forks too big for the inode (leaf blocks), and `imm` the immutable flag. False on failure."""
    img = os.path.realpath(img)
    assert os.path.isfile(img) and not img.startswith("/dev/") and img.startswith(os.path.realpath(tmp) + os.sep), img
    m = "/mnt/t"
    s = (f"set -e; m={m}; big=$(head -c 900 /dev/zero | tr '\\0' x); for f in acl cap imm; do echo $f > $m/$f; chmod 644 $m/$f; done; "
         "for f in acl cap; do setfattr -n user.big -v $big $m/$f; done; "
         "setfacl -m u:1000:rw,g:1000:rw $m/acl; setfattr -n security.capability -v 0x0100000200200000000000000000000000000000 $m/cap; chattr +i $m/imm")
    r = linuxtool.mount_run(img, "xfs", s, writable=True, options="nouuid")
    if r.returncode:
        print("linux_attrs:", r.stdout, r.stderr, r.kernel_log[-600:])
    return r.returncode == 0


FINDL = 'findl() { for x in /dev/vd?; do [ "$(dd if=$x bs=1 skip=108 count=3 2>/dev/null)" = "$1" ] && echo $x && return; done; }; '


def boot(arch, tmp, name, cmdline, imgs, protected=()):
    """Start QEMU on a private boot image with `cmdline` appended and `imgs` as extra virtio disks (those in `protected` write-protected)."""
    import imgclone
    src = os.path.join(REPO, f"leandros-limine-{arch}.img")
    bi = os.path.join(tmp, f"boot-{name}-{arch}.img")
    if os.path.exists(bi):
        os.unlink(bi)
    if subprocess.run([*imgclone.CPC, src, bi]).returncode != 0:
        shutil.copyfile(src, bi)
    if cmdline:
        subprocess.run([os.path.join(REPO, "scripts", "set-image-cmdline.sh"), bi, cmdline], check=True, stdout=subprocess.DEVNULL)
    extra = [f"-drive if=none,id=xw{i},format=raw,file={f}{',readonly=on' if f in protected else ''} -device virtio-blk-pci,drive=xw{i},disable-legacy=on" for i, f in enumerate(imgs)]
    env = dict(os.environ, LEANDROS_DISK_IMAGE=bi, LEANDROS_QEMU_EXTRA=" ".join(extra))
    rc, out = drv("start", arch, timeout=300, env=env)
    if rc != 0:
        print("FAIL: boot\n" + out[-800:])
        return False
    rc, out = drv("login", "root", "root", "180", timeout=400, env=env)
    if rc != 0:
        print("FAIL: login\n" + out[-800:])
        return False
    return True


def guest(cmd, timeout=240):
    rc, out = drv("run", FINDL + cmd, str(timeout), timeout=timeout + 100)
    out = "\n".join(l for l in out.replace("\r", "").splitlines() if not re.match(r"^\[\s*\d+\.\d+\]", l))
    return out


def val(out, key):
    m = re.search(rf"^{key}=(\S*)", out, re.M)
    return m.group(1) if m else None


def main():
    arch = sys.argv[1] if len(sys.argv) > 1 else os.environ.get("LEANDROS_TEST_ARCH", "aarch64")
    rid = os.environ.get("LEANDROS_RUN_ID", "x")
    tmp = os.path.join(os.environ.get("XFSRW_TMP", REPO), f"xfsrwmnt-{rid}")
    shutil.rmtree(tmp, ignore_errors=True)
    os.makedirs(tmp)
    imgs = {}
    uu = {}
    for n, lab, par in (("a", "rwa", 0), ("b", "rwb", 0), ("c", "rwc", 0), ("d", "rwd", 1), ("s", "rws", 0), ("p", "rwp", 0), ("v", "rwv", 0)):
        imgs[n] = os.path.join(tmp, f"{n}.img")
        uu[n] = mkimg(imgs[n], lab, par)
    assert len({uu[n] for n in uu}) == len(uu), "uuids must differ"
    order = ["a", "b", "c", "d", "s", "p", "v"]
    ok = False
    try:
        check("setup: Linux writes the ACL, capability and immutable files", linux_attrs(imgs["a"], tmp))
        r = linuxtool.mount_run(imgs["v"], "xfs", "cd /mnt/t && echo no program > x && chmod 755 x && mknod -m 666 null c 1 3", writable=True, options="nouuid")
        check("setup: Linux writes the files for the mount flags", r.returncode == 0, r.stdout + r.stderr)
        # ---------------- boot 1: xfs.rw=1 ----------------
        for n in order:
            subprocess.run(["cp", "--sparse=always", imgs[n], imgs[n] + ".orig"], check=True)
        listed = f"{uu['a']},{uu['c']},{uu['d']},{uu['p']}"
        if not boot(arch, tmp, "rw", f"xfs.rw=1 xfs.rw_uuid={listed}", [imgs[n] for n in order], protected=[imgs["p"]]):
            return 1
        out = guest(
            "A=$(findl rwa); mkdir -p /mnt/a /mnt/a2; "
            "mount -t xfs $A /mnt/a; echo A_MNT=$?;echo A_RWFLAG=\"$(grep ' /mnt/a ' /proc/mounts | grep -c ' rw[ ,]')\"; "
            "echo A_READ=\"$(cat /mnt/a/f1)\";echo A_LS=\"$(ls /mnt/a/d)\";echo A_RL=\"$(readlink /mnt/a/sl)\"; "
            "chmod 600 /mnt/a/f1; echo A_CHMOD=$?; chown 1234:2345 /mnt/a/f1; echo A_CHOWN=$?; "
            "touch -t 200109090146.40 /mnt/a/f2; echo A_TOUCH=$?; "
            "stat -c 'A_ST1=%a:%u:%g' /mnt/a/f1; stat -c 'A_ST2=%Y' /mnt/a/f2; stat -c 'A_ST3=%a' /mnt/a/d; "
            "echo x > /mnt/a/f1 2>/dev/null; echo A_WRITE=$?; (echo x > /mnt/a/newf) 2>/dev/null; echo A_CREATW=$?; [ -e /mnt/a/newf ]; echo A_NONAME=$?; "
            "truncate -s 0 /mnt/a/f1 2>/dev/null; echo A_TRUNC=$?; "
            "echo A_READ2=\"$(cat /mnt/a/f1)\"; "
            # attribute forks in leaf blocks: what a chmod / chown changes there must be seen at once, not when the log goes home
            "U='su leandro -c'; $U 'cat /mnt/a/acl' >/dev/null 2>&1; echo A_ACL0=$?; chmod 600 /mnt/a/acl; echo A_ACLCH=$?; "
            "$U 'cat /mnt/a/acl' >/dev/null 2>&1; echo A_ACL1=$?; "
            "xattr -p security.capability /mnt/a/cap >/dev/null 2>&1; echo A_CAP0=$?; chown 1000 /mnt/a/cap; echo A_CAPCH=$?; "
            "xattr -p security.capability /mnt/a/cap >/dev/null 2>&1; echo A_CAP1=$?; xattr -p user.big /mnt/a/cap >/dev/null 2>&1; echo A_BIG=$?; "
            "chmod 600 /mnt/a/imm 2>/dev/null; echo A_IMM=$?; $U 'chmod 777 /mnt/a/f2' 2>/dev/null; echo A_USER=$?; stat -c 'A_ST4=%a' /mnt/a/f2; "
            # names: everything read back at once (nothing of it has gone home yet)
            "N=/mnt/a/n; mkdir $N; echo N_MKDIR=$?; mkdir $N 2>/dev/null; echo N_MKDIR2=$?; mkfifo $N/p; echo N_FIFO=$?; "
            "ln /mnt/a/f1 $N/h; echo N_LN=$?; stat -c 'N_NLINK=%h' /mnt/a/f1; ln -s short $N/s; echo N_SYM=$?; "
            "L=$(printf '%0700d' 7); ln -s $L $N/l; echo N_SYML=$?; [ \"$(readlink $N/l)\" = $L ]; echo N_RLL=$?; echo N_RLS=$(readlink $N/s); "
            "mkdir $N/e $N/g; mv $N/s $N/e/t; echo N_MV=$?; [ -e $N/s ]; echo N_MVOLD=$?; echo N_MVNEW=$(readlink $N/e/t); "
            "mv $N/e $N/g/e; echo N_MVD=$?; echo N_LSG=$(ls $N/g/e); rmdir $N/g 2>/dev/null; echo N_RMFULL=$?; "
            "ln -s old $N/o; ln -s new $N/w; mv -f $N/w $N/o; echo N_OVER=$?; echo N_OVERV=$(readlink $N/o); "
            "ln /mnt/a/f1 $N/u; exec 9<$N/u; rm $N/u $N/h; echo N_RM=$?; echo N_HELD=$(cat <&9); exec 9<&-; stat -c 'N_NLINK2=%h' /mnt/a/f1; "
            "ln -s x $N/z; rm $N/z; ln -s y $N/z; echo N_AGAIN=$(readlink $N/z); "
            "mkdir $N/b; i=0; while [ $i -lt 300 ]; do ln -s t$i $N/b/entry$i; i=$((i+1)); done; echo N_CNT=$(ls $N/b | wc -l); echo N_E299=$(readlink $N/b/entry299); "
            "cp -r $N/b /tmp/xfsrwb; echo N_CNT2=$(ls /tmp/xfsrwb | wc -l); rm -r /tmp/xfsrwb; rm -r $N/b; echo N_RMR=$?; [ -e $N/b ]; echo N_RMRE=$?; "
            "mkdir $N/keep; i=0; while [ $i -lt 120 ]; do mkdir $N/keep/dir$i; i=$((i+1)); done; stat -c 'N_KEEPL=%h' $N/keep; "
            "xattr -w user.k v1 $N/keep; echo N_XW=$?; echo N_XR=$(xattr -p user.k $N/keep); "
            "$U 'mkdir /mnt/a/n/no' 2>/dev/null; echo N_USER=$?; "
            "/bin/memfstest race /mnt/a/f2; echo A_RACE=$?; stat -c 'A_ST5=%a:%u:%g:%Y' /mnt/a/f2; "
            "dd if=/dev/zero of=$A bs=512 count=1 seek=100 conv=notrunc 2>/dev/null; echo A_RAW=$?; "
            "mount -t xfs $A /mnt/a2 2>/dev/null; echo A_SECOND=$?; mount -t xfs -o ro $A /mnt/a2 2>/dev/null; echo A_SECOND_RO=$?; "
            "S=$(findl rws); dd if=/dev/zero of=$S bs=512 count=1 seek=100 conv=notrunc 2>/dev/null; echo S_RAW=$?; "
            "echo A_DF=\"$(df /mnt/a | tail -1)\"; "
            # remount: read-only is real and shown; back to read-write does not exist, so it must fail and the mount still says ro
            "mount -o remount,ro /mnt/a; echo A_RRO=$?; echo A_ROFLAG=\"$(grep ' /mnt/a ' /proc/mounts | grep -c ' ro[ ,]')\"; chmod 644 /mnt/a/f1 2>/dev/null; echo A_ROCHMOD=$?; "
            "mount -o remount,rw /mnt/a 2>/dev/null; echo A_RRW=$?; echo A_ROFLAG2=\"$(grep ' /mnt/a ' /proc/mounts | grep -c ' ro[ ,]')\"; chmod 644 /mnt/a/f1 2>/dev/null; echo A_ROCHMOD2=$?; "
            "umount /mnt/a; echo A_UMNT=$?; "
            # B: volume not listed; D: parent pointers (-o rw: without it mount(8) tries again read-only after EROFS)
            "B=$(findl rwb); mkdir -p /mnt/b; mount -t xfs -o rw $B /mnt/b 2>/dev/null; echo B_RW=$?; mount -t xfs -o ro $B /mnt/b; echo B_RO=$?;echo B_LS=\"$(ls /mnt/b | wc -l)\"; umount /mnt/b; "
            "D=$(findl rwd); mkdir -p /mnt/d; mount -t xfs -o rw $D /mnt/d 2>/dev/null; echo D_RW=$?; mount -t xfs -o ro $D /mnt/d; echo D_RO=$?; umount /mnt/d; "
            "echo K=\"$(dmesg | grep -E 'XFS\\] (mounted|read-write|unmounted)' | grep -v cmdline)\"; echo END_BOOT1",
            timeout=300)
        print(out.strip()[-3500:])
        check("A rw mount succeeds", val(out, "A_MNT") == "0" and val(out, "A_RWFLAG") == "1", out)
        check("A reads work on the rw mount", val(out, "A_READ") == "one" and val(out, "A_LS") == "f3" and val(out, "A_RL") == "f1", out)
        check("A chmod, chown, utimes succeed", val(out, "A_CHMOD") == "0" and val(out, "A_CHOWN") == "0" and val(out, "A_TOUCH") == "0", out)
        check("A attributes read back (mode, owner, group, mtime)", val(out, "A_ST1") == "600:1234:2345" and val(out, "A_ST2") == "1000000000", out)
        check("A chmod of a file with an ACL in a leaf block takes the named user's access away at once",
              val(out, "A_ACL0") == "0" and val(out, "A_ACLCH") == "0" and val(out, "A_ACL1") not in (None, "0"), out)
        check("A chown removes a file capability in a leaf block at once, the other attributes stay",
              val(out, "A_CAP0") == "0" and val(out, "A_CAPCH") == "0" and val(out, "A_CAP1") not in (None, "0") and val(out, "A_BIG") == "0", out)
        check("A chmod of an immutable file, and by a user who is not the owner, is refused",
              val(out, "A_IMM") not in (None, "0") and val(out, "A_USER") not in (None, "0") and val(out, "A_ST4") == "644", out)
        check("A chown against chmod: the new owner's file never gets the set-id bit",
              val(out, "A_RACE") == "0" and val(out, "A_ST5") == "644:0:0:1000000000", out)
        refused = all(val(out, k) not in (None, "0") for k in ("A_WRITE", "A_CREATW", "A_TRUNC", "A_NONAME"))
        check("A write, truncate and creating a file for writing are refused, without leaving a name", refused, out)

        def vals(what, **want):
            bad = {k: val(out, k) for k, v in want.items() if val(out, k) != v}
            check(what, not bad, f"{bad}")
        no = [k for k in ("N_MKDIR2", "N_MVOLD", "N_RMFULL", "N_RMRE", "N_USER") if val(out, k) in (None, "0")]
        check("A names: an existing name, a directory that is not empty and a user without the right are refused, old names are gone", not no, str(no))
        vals("A names: mkdir, mkfifo, ln, ln -s (target in the inode, in a block)", N_MKDIR="0", N_FIFO="0", N_LN="0", N_NLINK="2", N_SYM="0",
             N_SYML="0", N_RLL="0", N_RLS="short")
        vals("A names: mv of a name, of a directory, over another name", N_MV="0", N_MVNEW="short", N_MVD="0", N_LSG="t", N_OVER="0", N_OVERV="new")
        vals("A names: rm; a file unlinked while open is still read; a name can be used again", N_RM="0", N_HELD="one", N_NLINK2="1", N_AGAIN="y")
        vals("A names: 300 entries listed, copied and removed by rm -r", N_CNT="300", N_E299="t299", N_CNT2="300", N_RMR="0")
        vals("A names: 120 directories count as links; an extended attribute reads back", N_KEEPL="122", N_XW="0", N_XR="v1")
        check("A the file is unchanged after the refused writes", val(out, "A_READ2") == "one", out)
        check("A a raw write to the device under the rw mount is refused", val(out, "A_RAW") not in (None, "0"), out)
        check("A a second mount (rw or ro) is refused", val(out, "A_SECOND") not in (None, "0") and val(out, "A_SECOND_RO") not in (None, "0"), out)
        check("control: the same raw write to an unmounted volume works", val(out, "S_RAW") == "0", out)
        check("A remount,ro succeeds, is shown in /proc/mounts and stops changes",
              val(out, "A_RRO") == "0" and val(out, "A_ROFLAG") == "1" and val(out, "A_ROCHMOD") not in (None, "0"), out)
        check("A remount,rw is refused and /proc/mounts still says ro",
              val(out, "A_RRW") not in (None, "0") and val(out, "A_ROFLAG2") == "1" and val(out, "A_ROCHMOD2") not in (None, "0"), out)
        check("A statfs answers", "A_DF=" in out and val(out, "A_UMNT") == "0", out)
        check("B (uuid not listed): rw refused, ro works", val(out, "B_RW") not in (None, "0") and val(out, "B_RO") == "0" and val(out, "B_LS") == "4", out)
        check("D (parent pointers): rw refused, ro works", val(out, "D_RW") not in (None, "0") and val(out, "D_RO") == "0", out)
        out = guest("mkdir -p /mnt/p; V=$(findl rwv); /bin/mountopt volume-flags $V /mnt/p xfs; echo V_RC=$?; P=$(findl rwp); /bin/mountopt protected $P /mnt/p xfs; echo P_RC=$?")
        print("\n".join(l for l in out.splitlines() if "FAIL" in l or "_RC=" in l))
        check("V: every mount flag is shown and in force, at the mount and by a remount", val(out, "V_RC") == "0", out)
        check("P (write-protected, uuid listed): rw refused by mount(2) and by the new mount calls, ro works", val(out, "P_RC") == "0", out)
        # processes killed in the middle of changes and syncs leave a mount that can go read-only and be unmounted
        out = guest("C=$(findl rwc); mkdir -p /mnt/c; mount -t xfs $C /mnt/c; echo M_MNT=$?; /bin/killmt 200 fsmark /mnt/c; echo M_RC=$?; "
                    "grep -c ' /mnt/c ' /proc/mounts; mount -t xfs $C /mnt/c && chmod 644 /mnt/c/f1 /mnt/c/f2; echo M_AGAIN=$?; umount /mnt/c; echo M_UMNT=$?; echo END_M", timeout=400)
        print(out.strip()[-800:])
        check("kills during changes, syncs and unmounts leave the mount usable", val(out, "M_MNT") == "0" and val(out, "M_RC") == "0"
              and val(out, "M_AGAIN") == "0" and val(out, "M_UMNT") == "0", out)
        # C: setattr + fsync, then the VM dies without an umount
        out = guest(
            "C=$(findl rwc); mkdir -p /mnt/c; mount -t xfs $C /mnt/c; echo C_MNT=$?; chmod 751 /mnt/c/f1; echo C_CHMOD=$?; "
            "mkdir /mnt/c/cd; ln -s f1 /mnt/c/cd/cs; mv /mnt/c/d/f3 /mnt/c/cd/f4; echo C_NAMES=$?; "
            "sync /mnt/c/f1; echo C_SYNC=$?; stat -c 'C_ST=%a' /mnt/c/f1; chmod 700 /mnt/c/f2; echo C_CHMOD2=$?; stat -c 'C_ST2=%a' /mnt/c/f2; echo END_C")
        print(out.strip()[-800:])
        check("C chmod + fsync of the file", val(out, "C_MNT") == "0" and val(out, "C_CHMOD") == "0" and val(out, "C_SYNC") == "0" and val(out, "C_ST") == "751", out)
        subprocess.run(["pkill", "-9", "-f", f"qemu.*{tmp}"])  # no umount: the machine dies
        try:
            drv("stop", timeout=60)
        except subprocess.TimeoutExpired:
            pass
        # ---------------- host checks of boot 1 ----------------
        def diff(n):
            r = run(["cmp", "-l", imgs[n] + ".orig", imgs[n]])
            return r.stdout.splitlines()[:6] if r.returncode else []
        check("B image identical after the refused rw mount and the ro mount", same(imgs["b"] + ".orig", imgs["b"]), str(diff("b")))
        check("D image identical after the refused rw mount and the ro mount", same(imgs["d"] + ".orig", imgs["d"]), str(diff("d")))
        check("V image identical after the read-only mounts", same(imgs["v"] + ".orig", imgs["v"]), str(diff("v")))
        check("A image changed (the setattrs)", not same(imgs["a"] + ".orig", imgs["a"]))
        r = run(["xfs_repair", "-n", imgs["a"]])
        check("A: xfs_repair -n clean", r.returncode == 0, r.stdout + r.stderr)
        r = run(["xfs_logprint", "-t", imgs["a"]])
        check("A: the log is clean after umount", "<CLEAN>" in r.stdout, r.stdout + r.stderr)

        def inode_of(img, path):
            r = run(["xfs_db", "-r", "-c", f"path {path}", "-c", "p core.mode core.uid core.gid core.mtime.sec", img])
            return r.stdout
        env = {"TZ": "UTC"}
        t1 = run(["xfs_db", "-r", "-c", "path /f1", "-c", "p core.mode core.uid core.gid", imgs["a"]], env=env).stdout
        t2 = run(["xfs_db", "-r", "-c", "path /f2", "-c", "p core.mtime.sec", imgs["a"]], env=env).stdout
        check("A: xfs_db reads mode 0100600, uid 1234, gid 2345 and the mtime on disk", "0100600" in t1 and "uid = 1234" in t1 and "gid = 2345" in t1 and "2001" in t2, t1 + t2)
        linux = loop_read(imgs["a"], tmp, ["f1", "f2"])
        check("A: a Linux loop mount of the image sees the same", linux is not None and "600 1234 2345" in linux and "1000000000" in linux, str(linux))
        names = linux_sh(imgs["a"], tmp, "cd /mnt/t/n && echo TOP=$(ls | sort | tr '\\n' ,) && echo L=$(readlink l | wc -c) && echo T=$(readlink g/e/t) && echo O=$(readlink o) "
                         "&& echo Z=$(readlink z) && [ -p p ] && echo KEEP=$(ls keep | wc -l):$(stat -c %h keep) && echo X=$(getfattr --only-values -n user.k keep) && echo H=$(stat -c %h ../f1)")
        check("A: a Linux loop mount sees the same names", all(x in names for x in ("TOP=g,keep,l,o,p,z,", "L=701", "T=short", "O=new", "Z=y", "KEEP=120:122", "X=v1", "H=1")), names)
        # the crash image of C: copy, Linux replays the log, the fsynced mode is there
        cc = os.path.join(tmp, "c.crash.img")
        subprocess.run(["cp", "--sparse=always", imgs["c"], cc], check=True)
        cn = linux_sh(cc, tmp, "echo CS=$(readlink /mnt/t/cd/cs) F4=$(cat /mnt/t/cd/f4) D=$(ls /mnt/t/d | wc -l)")
        check("C: the names changed before the fsync are there after the kill", val(out, "C_NAMES") == "0" and "CS=f1 F4=three D=0" in cn, cn + out)
        ln, r = loop_read(cc, tmp, ["f1", "f2"], repair=True)
        check("C: after the kill, Linux replays the log and the fsynced chmod is there", ln is not None and re.search(r"^751 .*f1$", ln or "", re.M), str(ln))
        check("control: a chmod that was NOT fsynced is not in the log (so the fsync is what made the other one durable)", ln is not None and re.search(r"^644 .*f2$", ln or "", re.M) and val(out, "C_CHMOD2") == "0" and val(out, "C_ST2") == "700", str(ln) + out)
        check("C: xfs_repair -n clean after Linux replayed the log", r is not None and r.returncode == 0, (r.stdout + r.stderr) if r else "")
        # ---------------- boot 2: xfs.rw=0 (default) ----------------
        fresh_a = os.path.join(tmp, "a0.img")
        uu["a0"] = mkimg(fresh_a, "rwa", 0)
        fresh_b = imgs["b"]
        for f in (fresh_a, fresh_b):
            subprocess.run(["cp", "--sparse=always", f, f + ".pre"], check=True)
        if not boot(arch, tmp, "ro", "", [fresh_a, fresh_b, imgs["p"]], protected=[imgs["p"]]):
            return 1
        out = guest(
            "A=$(findl rwa); B=$(findl rwb); mkdir -p /mnt/a /mnt/b; "
            "mount -t xfs -o rw $A /mnt/a 2>/dev/null; echo K_A_RW=$?; mount -t xfs -o rw $B /mnt/b 2>/dev/null; echo K_B_RW=$?; "
            "mount -t xfs -o ro,nosuid $A /mnt/a; echo K_A_RO=$?;echo K_READ=\"$(cat /mnt/a/f1)\"; chmod 600 /mnt/a/f1 2>/dev/null; echo K_CHMOD=$?; "
            "mount -o remount,rw /mnt/a 2>/dev/null; echo K_RRW=$?; echo K_ROFLAG=\"$(grep ' /mnt/a ' /proc/mounts | grep -c ' ro,nosuid[ ,]')\"; "
            "mount -o remount,ro /mnt/a; echo K_RRO=$?; echo K_SUID=\"$(grep ' /mnt/a ' /proc/mounts | grep -c nosuid)\"; "
            "mount -o remount,ro,suid /mnt/a; echo K_RSUID=$?; echo K_SUID2=\"$(grep ' /mnt/a ' /proc/mounts | grep -c nosuid)\"; umount /mnt/a; "
            "/bin/mountopt fresh $A /mnt/a xfs sl; echo K_FRESH=$?; "
            "echo K=\"$(dmesg | grep -E 'XFS\\] (mounted|read-write)')\"; echo END_BOOT2", timeout=240)
        print(out.strip()[-1500:])
        pout = guest("mkdir -p /mnt/p; P=$(findl rwp); /bin/mountopt protected $P /mnt/p xfs; echo P_RC=$?")
        check("xfs.rw=0: the write-protected volume is refused rw and works ro, through mount(2) and the new mount calls", val(pout, "P_RC") == "0", pout)
        try:
            drv("stop", timeout=60)
        except subprocess.TimeoutExpired:
            pass
        check("xfs.rw=0: rw mounts are refused, ro works, chmod refused", val(out, "K_A_RW") not in (None, "0") and val(out, "K_B_RW") not in (None, "0")
              and val(out, "K_A_RO") == "0" and val(out, "K_READ") == "one" and val(out, "K_CHMOD") not in (None, "0") and "READ-WRITE" not in out, out)
        check("xfs.rw=0: remount,rw of a ro mount is refused and changes nothing (still ro,nosuid)", val(out, "K_RRW") not in (None, "0") and val(out, "K_ROFLAG") == "1", out)
        # mount(8) adds the options the mount has now to those it is given (util-linux); only `suid` takes nosuid away.
        check("control: mount -o remount,ro keeps nosuid", val(out, "K_RRO") == "0" and val(out, "K_SUID") == "1", out)
        check("control: a remount that succeeds replaces nosuid", val(out, "K_RSUID") == "0" and val(out, "K_SUID2") == "0", out)
        check("a mount made with noatime and nosymfollow shows both and follows no link", val(out, "K_FRESH") == "0", out)
        check("xfs.rw=0: the images are bit-identical afterwards", same(fresh_a + ".pre", fresh_a) and same(fresh_b + ".pre", fresh_b), "")
        ok = all(CHECKS)
    finally:
        try:
            drv("stop", timeout=60)
        except subprocess.TimeoutExpired:
            pass
        shutil.rmtree(tmp, ignore_errors=True)
    print("PASS xfsrwmnt" if ok else "FAIL xfsrwmnt")
    return 0 if ok else 1


def linux_sh(img, tmp, script):
    """Run `script` with a COPY of an image FILE mounted by a real Linux on /mnt/t; its output (the mount's messages when that fails)."""
    img = os.path.realpath(img)
    assert os.path.isfile(img) and not img.startswith("/dev/") and img.startswith(os.path.realpath(tmp) + os.sep), img
    cp = img + ".loop"
    subprocess.run(["cp", "--sparse=always", img, cp], check=True)
    try:
        r = linuxtool.mount_run(cp, "xfs", script, writable=True, options="nouuid,noatime")
    finally:
        os.unlink(cp)
    return r.stdout if r.returncode == 0 else r.stdout + r.stderr + r.kernel_log[-600:]


def loop_read(img, tmp, names, repair=False):
    """Mount a COPY of an image FILE with a real Linux mount (the kernel replays its log), print `mode uid gid mtime name` of `names`. None on failure."""
    img = os.path.realpath(img)
    assert os.path.isfile(img) and not img.startswith("/dev/") and os.path.realpath(img).startswith(os.path.realpath(tmp) + os.sep), img
    cp = img + ".loop"
    subprocess.run(["cp", "--sparse=always", img, cp], check=True)
    try:
        sc = "stat -c '%a %u %g %Y %n' " + " ".join(f"/mnt/t/{n}" for n in names)
        r = linuxtool.mount_run(cp, "xfs", sc, writable=True, options="nouuid,noatime")
        if "LT_MOUNT_OK" not in r.stdout or "LT_UMOUNT_OK" not in r.stdout:
            print("Linux mount failed:", r.stdout, r.stderr, r.kernel_log[-600:])
            return (None, None) if repair else None
        out = "".join(l + "\n" for l in r.stdout.splitlines() if not l.startswith("LT_")).replace("/mnt/t/", "")
        rp = run(["xfs_repair", "-n", cp]) if repair else None
    finally:
        os.unlink(cp)
    return (out, rp) if repair else out


if __name__ == "__main__":
    sys.exit(main())
