#!/usr/bin/env python3
"""fsabitest - the file-system module ABI end to end (lane kfsabi).

hellofs is a tiny read-only file system built as a loadable module (modules/hellofs). Like kmodsuitetest this makes a
private CONFIG_MODULES=y variant of the tree (KMOD_EXTRA=hellofs) and boots it with an extra NVMe disk. In the guest:
  load        kmodctl load hellofs registers the type: listed in /proc/filesystems
  mount       mount -t hellofs -o ro: read a file (page cache fill through the module's read_run), list, readlink, subdir
  refuse      a read-write mount is EROFS; a bad option is refused by the module
  EBUSY       rmmod while mounted is refused and the module stays Live
  device      the module's second type, hellobdev, needs a block device: mounted on the NVMe disk, block0 is the disk's first sector (kapi_blk_raw_read / kapi_blk_info);
              hellofs itself takes none, whatever its source is called
  unload      umount, rmmod, type gone from /proc/filesystems, reload x3 with a mount each time
  autoload    (lane fsautoload) mount -t hellofs with the module NOT loaded loads it through the `fs hellofs hellofs` alias and
              mounts; fsopen does the same; an unknown / unaliased type name (nosuchfs, jfs, a path-like name) loads nothing
              and is ENODEV; /proc/filesystems lists the autoloaded type; char alias: opening an unclaimed 10:230 node loads
              hellofs; a second boot with modules.blacklist=hellofs refuses the autoload (ENODEV, module not loaded)
  setting     module hello's setting in /sys/module/hello/parameters: shown, changed while the module runs, a value the module refuses
              and one over the maximum change nothing, gone with the module
  whole run   no panic / oops / data abort / Zombie in the console log
Usage: fsabitest.py [arch]   (default $LEANDROS_TEST_ARCH)
"""
import glob
import os
import re
import shutil
import subprocess
import sys

HERE = os.path.dirname(os.path.abspath(__file__))
REPO = os.path.abspath(os.path.join(HERE, "..", "..", ".."))
arch = sys.argv[1] if len(sys.argv) > 1 else os.environ.get("LEANDROS_TEST_ARCH", "x86_64")
rid = os.environ.get("LEANDROS_RUN_ID", "x").replace("/", "_")
VAR = f"{REPO}-fsabivar-{arch}-{os.getpid()}"
import vartree  # noqa: E402
vartree.guard(VAR, REPO, arch, keep=False)
MAGIC = b"FSABI-NVME-SECTOR0-OK"
fails = []


def check(name, ok, detail=""):
    print(f"  {'ok  ' if ok else 'FAIL'} {name} {detail}", flush=True)
    if not ok:
        try:
            with open("/tmp/kmodsuite-diag.txt", "a") as fh:
                fh.write(f"FAIL {name}\n{detail}\n")
        except OSError:
            pass
    if not ok:
        fails.append(name)


def build_id(path):
    """GNU build-id (hex) of an ELF, or None."""
    r = subprocess.run(["readelf", "-n", path], capture_output=True, text=True, errors="replace")
    m = re.search(r"Build ID:\s*([0-9a-f]+)", r.stdout)
    return m.group(1) if m else None


def build():
    # In a runtests shard REPO is a view of symlinks into the real checkout; copying it with cp -a would copy
    # the symlinks, so the variant build would write (and the stale-kernel delete would hit) the base tree.
    # Copy the real checkout instead.
    src = os.path.dirname(os.path.realpath(os.path.join(REPO, "scripts")))
    # The farm's rw tree also holds logs/ (with every shard's tree and this variant's own directory): skip it.
    os.makedirs(VAR, exist_ok=True)
    ents = [os.path.join(src, n) for n in sorted(os.listdir(src)) if n != "logs" and not n.startswith(".busy")]
    r = subprocess.run(["cp", "-a", "--reflink=auto", *ents, VAR + "/"], capture_output=True, text=True, errors="replace")
    if r.returncode:
        print("FAIL: cp of tree: " + r.stderr[-300:])
        return False
    # A copied final kernel must never survive a failed rebuild and masquerade as the variant's.
    if os.path.realpath(os.path.join(VAR, "target")) != os.path.join(VAR, "target"):
        print("FAIL: variant tree shares its target dir with another tree")
        return False
    for stale in glob.glob(os.path.join(VAR, "target", f"final-{arch}", "kernel*")):
        os.unlink(stale)
    with open(os.path.join(VAR, ".config"), "w") as f:
        f.write("CONFIG_MODULES=y\n")
    env = dict(os.environ, KMOD_ONLY="1", KMOD_EXTRA="hellofs hello", LEANDROS_RUN_ID=f"{rid}-var")
    env.pop("KMOD_TEST", None)
    with open(os.path.join(VAR, "kmodsuite-build.log"), "w") as lg:
        r = subprocess.run(["./scripts/build-all.sh", "--arch", arch], cwd=VAR, env=env, stdout=lg,
                           stderr=subprocess.STDOUT)
    if r.returncode:
        print(f"FAIL: variant build rc={r.returncode}")
        print(subprocess.run(["tail", "-n", "25", os.path.join(VAR, "kmodsuite-build.log")],
                             capture_output=True, text=True, errors="replace").stdout)
        return False
    return True


def main():
    if not build():
        return 1
    nv = os.path.join(VAR, "fsabi-nvme.img")
    with open(nv, "wb") as f:
        f.truncate(4 << 20)
        f.write(MAGIC)
    env = dict(os.environ, LEANDROS_RUN_ID=f"{rid}-var",
               LEANDROS_DISK_IMAGE=os.path.join(VAR, f"leandros-limine-{arch}.img"),
               LEANDROS_ROOT_IMAGE=os.path.join(VAR, f"f2fs-data0-{arch}.img"),
               LEANDROS_VARS_FD=os.path.join(VAR, f"{arch}_vars.fd"),
               LEANDROS_QEMU_EXTRA=f"-drive if=none,id=fsnv,format=raw,file={nv} -device nvme,drive=fsnv,serial=fsabi")
    drv = [sys.executable, os.path.join(VAR, ".claude/skills/run-leandros/driver.py")]

    def d(*a, timeout=300):
        p = subprocess.run(drv + list(a), capture_output=True, text=True, errors="replace", timeout=timeout, env=env, cwd=VAR)
        return p.returncode, p.stdout + p.stderr

    def run(cmd, to=120):
        o = d("run", cmd, str(to), timeout=to + 60)[1]
        o = "\n".join(l for l in o.splitlines() if not re.match(r"^\[\s*\d+\.\d+\]", l))
        print("    | " + o.strip().replace("\n", " / ")[-400:], flush=True)
        return o

    try:
        rc, out = d("start", arch, timeout=300)
        if rc:
            print("FAIL: boot\n" + out[-600:])
            return 1
        rc, out = d("login", "root", "root", "180", timeout=400)
        if rc:
            print("FAIL: login\n" + out[-600:])
            return 1
        vb = build_id(os.path.join(VAR, "target", f"final-{arch}", "kernel"))
        o = run("dmesg 2>/dev/null | grep -a 'kmod. build-id'; cat /proc/version", 60)
        m = re.search(r"build-id ([0-9a-f]{40})", o)
        check("booted kernel is the variant's kernel", bool(vb) and m is not None and m.group(1) == vb, f"variant={vb} booted={m.group(1) if m else None}")
        o = run("grep -c hellofs /proc/filesystems; echo PRE_END")
        check("hellofs not listed before the load", "\n0" in "\n" + o.replace("\r", ""), o.strip()[-80:])
        o = run("kmodctl load hellofs; echo LD_RC=$?; grep hellofs /proc/filesystems; echo LD_END")
        check("kmodctl load hellofs", "LD_RC=0" in o, o.strip()[-160:])
        check("type listed in /proc/filesystems as nodev", re.search(r"nodev\s+hellofs", o) is not None, o.strip()[-160:])
        o = run("cat /sys/module/hellofs/initstate; ls /sys/module | grep -cx hellofs; ls /sys/module/hellofs/parameters >/dev/null; echo SM_RC=$?; echo SM_END")
        check("/sys/module/hellofs is live with a parameters dir while loaded", "live" in o and "SM_RC=0" in o, o.strip()[-160:])
        o = run("mkdir -p /mnt/h; mount -t hellofs -o rw none /mnt/h; echo RWMNT_RC=$?; mount -t hellofs -o ro,bogus none /mnt/h; echo BADOPT_RC=$?; grep -c ' /mnt/h ' /proc/mounts; echo REF_END")
        check("read-write mount is refused", re.search(r"RWMNT_RC=[1-9]", o) is not None, o.strip()[-200:])
        check("module refuses an unknown option", re.search(r"BADOPT_RC=[1-9]", o) is not None, o.strip()[-200:])
        o = run("mount -t hellofs -o ro none /mnt/h; echo MNT_RC=$?; cat /mnt/h/hello.txt; ls /mnt/h | tr '\\n' ' '; echo; readlink /mnt/h/lnk; "
                "cat /mnt/h/lnk; cat /mnt/h/dir/inner; stat -c '%s %F' /mnt/h/hello.txt; echo M_END")
        check("mount -t hellofs -o ro", "MNT_RC=0" in o, o.strip()[-300:])
        check("file content served through the module", "hello from a file-system module" in o, o.strip()[-300:])
        check("directory listing", "hello.txt" in o and "lnk" in o and "dir" in o and "block0" not in o, o.strip()[-300:])
        check("readlink and symlink follow", "hello.txt" in o.split("readlink")[-1], o.strip()[-300:])
        check("file in a subdirectory", "inner file" in o, o.strip()[-300:])
        check("stat size and type", "32 regular file" in o, o.strip()[-300:])
        o = run("kmodctl rmmod hellofs; echo BUSY_RC=$?; grep '^hellofs ' /proc/modules; echo B_END")
        check("rmmod refused while mounted", re.search(r"BUSY_RC=[1-9]", o) is not None, o.strip()[-200:])
        check("module still Live after the refusal", re.search(r"^hellofs .*Live", o, re.M) is not None, o.strip()[-200:])
        o = run("mkdir /mnt/h/new 2>&1; echo MKDIR_RC=$?; cat /mnt/h/hello.txt; echo S_END")
        check("write is EROFS and the file system still serves", re.search(r"MKDIR_RC=[1-9]", o) is not None and "hello from" in o, o.strip()[-200:])
        # lane fusekapi: the generic module kapi set (kstore page cache, user copy, cred, poll wait, Serve callbacks) through /dev/hellochr
        o = run("echo selftest > /dev/hellochr; echo W_RC=$?; dd if=/dev/hellochr bs=64 count=1 2>/dev/null; echo; echo K_END")
        check("kapi selftest: kstore + copy + cred + poll wait + Serve callbacks", "W_RC=0" in o and re.search(r"\nok serve\s", o.replace("\r", "")) is not None, o.strip()[-300:])
        o = run("umount /mnt/h; echo UM_RC=$?; mount -t hellofs -o ro /dev/nvme0n1 /mnt/h; echo NODEV_RC=$? NODEV_BLOCK0=$(ls /mnt/h | grep -c block0); umount /mnt/h; mount -t hellobdev -o ro /dev/nvme0n1 /mnt/h; echo DEVMNT_RC=$?; ls /mnt/h | tr '\\n' ' '; echo; head -c %d /mnt/h/block0; echo; echo D_END" % len(MAGIC))
        check("umount", "UM_RC=0" in o, o.strip()[-200:])
        check("a type that needs no device takes none, also when its source is called like one",
              "NODEV_RC=0 NODEV_BLOCK0=0" in o, o.strip()[-300:])
        check("mount on the NVMe disk", "DEVMNT_RC=0" in o, o.strip()[-300:])
        check("block0 is the disk's first sector (kapi_blk_raw_read)", MAGIC.decode() in o, o.strip()[-300:])
        # fd -> connection kapi and the chrdev busy kind
        o = run("mkdir -p /mnt/h2 /mnt/h3; exec 3<>/dev/hellochr; mount -t hellofs -o ro,fd=3 none /mnt/h2; echo FD_RC=$?; cat /mnt/h2/hello.txt; "
                "mount -t hellofs -o ro,fd=77 none /mnt/h3; echo FDBAD_RC=$?; mount -t hellofs -o ro,fd=0 none /mnt/h3; echo FD0_RC=$?; "
                "umount /mnt/h2; umount /mnt/h; echo UMX_RC=$?; kmodctl rmmod hellofs; echo CBUSY_RC=$?; grep '^hellofs ' /proc/modules; "
                "exec 3>&-; mount -t hellobdev -o ro /dev/nvme0n1 /mnt/h; echo REMNT_RC=$?; echo FD_END")
        check("mount(fd=N): a /dev/hellochr descriptor resolves to its open file description", "FD_RC=0" in o and "hello from" in o, o.strip()[-300:])
        check("mount(fd=N): a bad fd and a non-hellochr fd are refused", re.search(r"FDBAD_RC=[1-9]", o) is not None and re.search(r"FD0_RC=[1-9]", o) is not None, o.strip()[-300:])
        check("rmmod refused (chrdev busy) while /dev/hellochr is open and nothing is mounted", "UMX_RC=0" in o and re.search(r"CBUSY_RC=[1-9]", o) is not None and re.search(r"^hellofs .*Live", o, re.M) is not None, o.strip()[-300:])
        check("device mount again after the descriptor closed", "REMNT_RC=0" in o, o.strip()[-200:])
        o = run("kmodctl rmmod hellofs; echo BUSY2_RC=$?; umount /mnt/h; echo UM2_RC=$?; kmodctl rmmod hellofs; echo RM_RC=$?; grep -c hellofs /proc/filesystems; grep -c '^hellofs ' /proc/modules; echo U_END")
        check("device mount: rmmod refused", re.search(r"BUSY2_RC=[1-9]", o) is not None, o.strip()[-300:])
        check("umount then rmmod", "UM2_RC=0" in o and "RM_RC=0" in o, o.strip()[-300:])
        check("type gone and module unlisted after rmmod", re.search(r"RM_RC=0\s*\n?\s*0\s*\n?\s*0", o.replace("\r", "")) is not None, o.strip()[-200:])
        o = run("ls /sys/module | grep -cx hellofs; test -e /sys/module/hellofs; echo SM_RC=$?; echo SMG_END")
        check("/sys/module/hellofs is gone after rmmod", re.search(r"^0\s*$", o, re.M) is not None and "SM_RC=1" in o, o.strip()[-160:])
        o = run("mount -t hellofs -o ro none /mnt/h; echo GONE_MNT_RC=$?; umount /mnt/h; kmodctl rmmod hellofs; echo GONE_RM_RC=$?; echo G_END")
        check("mount after unload autoloads the type again (fs alias)", "GONE_MNT_RC=0" in o and "GONE_RM_RC=0" in o, o.strip()[-200:])
        for i in range(1, 4):
            o = run("kmodctl load hellofs; echo LD_RC=$?; mount -t hellofs -o ro none /mnt/h; echo MNT_RC=$?; cat /mnt/h/hello.txt; kmodctl rmmod hellofs; echo BUSY_RC=$?; "
                    "umount /mnt/h; echo UM_RC=$?; kmodctl rmmod hellofs; echo RM_RC=$?; echo CY_END")
            check(f"reload cycle #{i}", "LD_RC=0" in o and "MNT_RC=0" in o and "hello from" in o and re.search(r"BUSY_RC=[1-9]", o) is not None
                  and "UM_RC=0" in o and "RM_RC=0" in o, o.strip()[-300:])
        # lane fsautoload: autoload on mount of an unregistered known type.
        o = run("grep -c '^hellofs ' /proc/modules; mount -t hellofs -o ro none /mnt/h; echo AL_RC=$?; cat /mnt/h/hello.txt; grep '^hellofs ' /proc/modules | cut -d' ' -f1,5; grep hellofs /proc/filesystems; echo AL_END")
        check("mount of an unloaded known type autoloads it (alias fs hellofs hellofs)", "AL_RC=0" in o and "hello from" in o, o.strip()[-300:])
        check("autoloaded type listed in /proc/filesystems", re.search(r"nodev\s+hellofs", o) is not None, o.strip()[-200:])
        # modsplit W0: modules.softdep (hellofs -> hello) loaded the soft dependency first.
        o = run("grep -c '^hello ' /proc/modules; echo SD_END")
        check("autoload loaded the softdep module first (modules.softdep)", re.search(r"(^|\n)1\s", o.replace("\r", "")) is not None, o.strip()[-120:])
        o = run("P=/sys/module/hello/parameters/level; echo PWAS=$(cat $P) MODE=$(stat -c %a $P); echo 5 > $P; echo PSET=$? PIS=$(cat $P); "
                "(echo 7 > $P) 2>/dev/null; echo PREF=$? PIS2=$(cat $P); (echo 10 > $P) 2>/dev/null; echo PMAX=$? PIS3=$(cat $P); "
                "kmodctl rmmod hello; echo HRM=$?; test -e $P; echo PGONE=$?; kmodctl load hello; echo PNEW=$(cat $P); echo P_END")
        check("a loadable module's setting is shown, mode 0644", "PWAS=1 MODE=644" in o, o.strip()[-300:])
        check("and can be changed while the module runs", "PSET=0 PIS=5" in o, o.strip()[-300:])
        check("a value the module refuses changes nothing", re.search(r"PREF=[1-9]\d* PIS2=5", o) is not None, o.strip()[-300:])
        check("a value over the maximum changes nothing", re.search(r"PMAX=[1-9]\d* PIS3=5", o) is not None, o.strip()[-300:])
        check("the setting goes with the module and starts anew", "HRM=0" in o and "PGONE=1" in o and "PNEW=1" in o, o.strip()[-300:])
        o = run("umount /mnt/h; kmodctl rmmod hellofs; echo RM_RC=$?; grep -c hellofs /proc/filesystems; mkdir -p /mnt/nx; mount -t nosuchfs none /mnt/nx; echo NX_RC=$?; "
                "mount -t jfs none /mnt/nx; echo JFS_RC=$?; mount -t '../hellofs' none /mnt/nx; echo PATH_RC=$?; mount -t 'hellofs;x' none /mnt/nx; echo CHR_RC=$?; "
                "grep -c '^hellofs ' /proc/modules; grep -c nosuchfs /proc/filesystems; echo NX_END")
        check("rmmod after autoload", "RM_RC=0" in o, o.strip()[-300:])
        check("unknown / unaliased / path-like type names are refused", all(re.search(k + r"=[1-9]", o) for k in ("NX_RC", "JFS_RC", "PATH_RC", "CHR_RC")), o.strip()[-300:])
        check("no module loaded by the refused names", re.search(r"CHR_RC=\d+\s*\n?\s*0\s*\n?\s*0", o.replace("\r", "")) is not None, o.strip()[-200:])
        # A mount namespace of its own loads the module too; the type itself can only be mounted in the initial one (EINVAL).
        o = run("grep -c '^hellofs ' /proc/modules; /bin/busybox.static unshare -m mount -t hellofs -o ro none /mnt/nx; echo NS_RC=$?; grep -c '^hellofs ' /proc/modules; "
                "/bin/busybox.static unshare -m mount -t nosuchfs none /mnt/nx 2>&1 | tail -n 1; kmodctl rmmod hellofs; echo NSRM_RC=$?; echo NS_END")
        check("mount in a mount namespace loads the type's module", re.search(r"\n1\s*\n", o.split("NS_RC=")[-1].replace("\r", "")) is not None and "NSRM_RC=0" in o, o.strip()[-300:])
        check("unknown type in a mount namespace is ENODEV", re.search(r"No such device", o, re.I) is not None, o.strip()[-300:])
        o = run("mknod /tmp/fsal c 10 230; cat /tmp/fsal 2>&1 | head -c 20; echo; grep -c '^hellofs ' /proc/modules; grep -c hellofs /proc/filesystems; echo CH_END")
        check("char alias: open of unclaimed 10:230 loads the module", re.search(r"\n1\s*\n1\s*\nCH_END", o.replace("\r", "")) is not None, o.strip()[-300:])
        o = run("mknod /tmp/fsal2 c 10 231; cat /tmp/fsal2 2>&1 | head -c 20; echo; kmodctl rmmod hellofs; echo RM2_RC=$?; cat /tmp/fsal2 2>&1 | head -c 20; echo; grep -c '^hellofs ' /proc/modules; echo CH2_END")
        check("char alias: an unaliased minor (10:231) loads nothing", "RM2_RC=0" in o and re.search(r"\n0\s*\nCH2_END", o.replace("\r", "")) is not None, o.strip()[-300:])
        # Second boot: modules.blacklist=hellofs must stop the autoload.
        d("stop", timeout=60)
        img = os.path.join(VAR, f"leandros-limine-{arch}.img")
        rc = subprocess.run([os.path.join(VAR, "scripts", "set-image-cmdline.sh"), img, "modules.blacklist=hellofs"], capture_output=True, text=True, errors="replace")
        check("set blacklist cmdline", rc.returncode == 0, rc.stderr[-200:])
        rc, out = d("start", arch, timeout=300)
        if rc:
            check("boot with blacklist", False, out[-300:])
        else:
            rc, out = d("login", "root", "root", "180", timeout=400)
            o = run("cat /proc/cmdline | tr ' ' '\\n' | grep blacklist; mkdir -p /mnt/h; mount -t hellofs -o ro none /mnt/h; echo BL_RC=$?; grep -c '^hellofs ' /proc/modules; grep -c hellofs /proc/filesystems; echo BL_END")
            check("blacklisted module: mount is ENODEV, nothing loaded", re.search(r"BL_RC=[1-9]", o) is not None and re.search(r"BL_RC=\d+\s*\n?\s*0\s*\n?\s*0", o.replace("\r", "")) is not None, o.strip()[-300:])
        log = d("log", timeout=60)[1]
        bad = [l for l in log.splitlines() if re.search(r"panic|PANIC|Oops|Data abort|ZOMBIE|STALE REACHED", l)]
        for l in [l for l in log.splitlines() if "[kmod]" in l or "hellofs" in l][-30:]:
            print("    kmod-log: " + l.strip()[:200])
        check("no panic / oops / data abort / Zombie in the console log", not bad, "; ".join(bad[:3]))
    finally:
        try:
            d("stop", timeout=60)
        except subprocess.TimeoutExpired:
            pass
        shutil.rmtree(VAR, ignore_errors=True)
    print(("FAIL fsabi_" + arch + ": " + ", ".join(fails)) if fails else f"PASS fsabi_{arch}")
    return 1 if fails else 0


if __name__ == "__main__":
    sys.exit(main())
