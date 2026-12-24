#!/usr/bin/env python3
"""ext4modtest - ext4, ext3 and ext2 as the loadable module ext4.ko, CONFIG_EXT4_FS=m (as fatmodtest does for fat.ko).

Private CONFIG_MODULES=y CONFIG_EXT4_FS=m variant of the tree. Two blank virtio disks are attached; the guest formats them (mke2fs). In the guest:
  no ext4        at boot: no ext4 in /proc/modules, no ext4/ext3/ext2 in /proc/filesystems
  autoload       mount -t ext4 -o ro loads ext4.ko (aliases `fs ext4`, `fs ext3`, `fs ext2`); the tree hash is right; ext2 works; all listed
  EBUSY          rmmod while mounted; after `umount -l` with an open fd; module stays Live each time
  unload         once the holder is gone the detached mount dies and rmmod works; types gone from /proc/filesystems
  reload x3      load / mount / hash / umount / rmmod, three times, same hash
  race           200x mount/read/umount of both types, memory back; then 50x load/rmmod
  blacklist      second boot with modules.blacklist=ext4: mount is ENODEV, nothing loaded
  whole run      no panic / oops / data abort / Zombie in the console log
Then ext4rotest.py runs on the same variant tree.
Usage: ext4modtest.py [arch]   (default $LEANDROS_TEST_ARCH)
"""
import glob
import os
import re
import shutil
import subprocess
import sys
import time

HERE = os.path.dirname(os.path.abspath(__file__))
REPO = os.path.abspath(os.path.join(HERE, "..", "..", ".."))
arch = sys.argv[1] if len(sys.argv) > 1 else os.environ.get("LEANDROS_TEST_ARCH", "x86_64")
rid = os.environ.get("LEANDROS_RUN_ID", "x").replace("/", "_")
VAR = os.environ.get("EXT4MOD_VAR") or f"{REPO}-ext4modvar-{arch}-{os.getpid()}"
KEEP = bool(os.environ.get("EXT4MOD_KEEP"))  # debugging: keep the variant tree; EXT4MOD_VAR=<dir> reuses a kept one
import vartree  # noqa: E402
vartree.guard(VAR, REPO, arch, keep=KEEP)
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
    if os.environ.get("EXT4MOD_VAR") and os.path.exists(os.path.join(VAR, "target", f"final-{arch}", "kernel")):
        return True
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
        f.write("CONFIG_MODULES=y\nCONFIG_EXT4_FS=m\n")
    env = dict(os.environ, KMOD_ONLY="1", LEANDROS_RUN_ID=f"{rid}-var")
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
    t_b = time.time()
    if not build():
        return 1
    print(f"variant build+copy: {time.time() - t_b:.0f}s", flush=True)
    fi, xi = os.path.join(VAR, "ext4mod-f.img"), os.path.join(VAR, "ext4mod-x.img")
    for p, mark in ((fi, b"EXT4MOD-f\n"), (xi, b"EXT4MOD-x\n")):
        with open(p, "wb") as f:
            f.write(mark)
            f.truncate(48 << 20)
    env = dict(os.environ, LEANDROS_RUN_ID=f"{rid}-var",
               LEANDROS_DISK_IMAGE=os.path.join(VAR, f"leandros-limine-{arch}.img"),
               LEANDROS_ROOT_IMAGE=os.path.join(VAR, f"f2fs-data0-{arch}.img"),
               LEANDROS_VARS_FD=os.path.join(VAR, f"{arch}_vars.fd"),
               LEANDROS_QEMU_EXTRA=(f"-drive if=none,id=extf,format=raw,file={fi} -device virtio-blk-pci,drive=extf,disable-legacy=on "
                                    f"-drive if=none,id=extx,format=raw,file={xi} -device virtio-blk-pci,drive=extx,disable-legacy=on"))
    drv = [sys.executable, os.path.join(VAR, ".claude/skills/run-leandros/driver.py")]

    def d(*a, timeout=300):
        p = subprocess.run(drv + list(a), capture_output=True, text=True, errors="replace", timeout=timeout, env=env, cwd=VAR)
        return p.returncode, p.stdout + p.stderr

    def run(cmd, to=120):
        t0 = time.time()
        o = d("run", cmd, str(to), timeout=to + 60)[1]
        print(f"    [{time.time() - t0:.1f}s]", end="", flush=True)
        o = "\n".join(l for l in o.splitlines() if not re.match(r"^\[\s*\d+\.\d+\]", l))
        print("    | " + o.strip().replace("\n", " / ")[-400:], flush=True)
        return o.replace("\r", "")

    # No ( ... | ... ) subshell pipeline here: `(find -exec sha256sum {} + | sort) | sha256sum` blocks forever
    # in the guest on any tree (also /etc, also without the fat module): the exec'd sha256sum sleeps in write(2).
    # The two listings go through files; TH_N is the number of hashed files (303 in the test tree).
    HASHFN = ("treehash() { B=/bin/busybox.static; cd /mnt/x || return; $B find . -type f -exec $B sha256sum {} + | $B sort -k2 > /tmp/th1; "
              "$B find . -mindepth 1 -exec $B stat -c '%n %s %Y %a' {} + | $B sort > /tmp/th2; cd /; echo TH_N=$($B wc -l < /tmp/th1); "
              "echo TH_F=$($B sha256sum < /tmp/th1); $B cat /tmp/th1 /tmp/th2 | $B sha256sum; }")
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
        o = run("dmesg 2>/dev/null | grep -a 'kmod. build-id'", 60)
        m = re.search(r"build-id ([0-9a-f]{40})", o)
        check("booted kernel is the variant's kernel", bool(vb) and m is not None and m.group(1) == vb, f"variant={vb} booted={m.group(1) if m else None}")
        o = run("for x in /dev/vd?; do echo \"DEVMARK $x $(head -n 1 $x 2>/dev/null | head -c 20 | tr -d '\\000')\"; done; echo MK_END")
        dv = {m.group(2): m.group(1) for m in re.finditer(r"DEVMARK (/dev/vd\w) EXT4MOD-(\w)", o)}
        check("both blank disks are attached", set(dv) == {"f", "x"}, str(dv))
        if set(dv) != {"f", "x"}:
            return 1
        fdev, xdev = dv["f"], dv["x"]
        # 303 files: two at the top, one in a directory, 300 in another
        o = run("mkdir -p /tmp/s/d /tmp/s/many; echo hello > /tmp/s/HELLO.TXT; head -c 200000 /dev/urandom > '/tmp/s/Long Name.bin'; head -c 70000 /dev/urandom > /tmp/s/d/x; "
                "i=0; while [ $i -lt 300 ]; do echo $i > /tmp/s/many/f$i.txt; i=$((i+1)); done; "
                f"mke2fs -q -F -t ext4 -d /tmp/s {fdev}; echo MK1_RC=$?; mke2fs -q -F -t ext2 -d /tmp/s {xdev}; echo MK2_RC=$?; sync", 300)
        check("the guest formats and fills both disks", "MK1_RC=0" in o and "MK2_RC=0" in o, o.strip()[-200:])
        o = run("mkdir -p /mnt/x; echo P1=$(grep -c '^ext4 ' /proc/modules) P2=$(grep -c -E '^.(ext4|ext3|ext2)$' /proc/filesystems); echo PRE_END")
        check("no ext4 in /proc/modules, no ext4/ext3/ext2 in /proc/filesystems at boot", "P1=0 P2=0" in o, o.strip()[-80:])
        o = run(f"mount -t ext4 -o ro,bogusopt {fdev} /mnt/x; echo BAD_RC=$?; echo BAD_END")
        check("unknown option refused (the type autoloaded)", re.search(r"BAD_RC=[1-9]", o) is not None, o.strip()[-120:])
        o = run("kmodctl rmmod ext4; echo RM0_RC=$?; grep -c '^ext4 ' /proc/modules; echo RM0_END")
        check("rmmod of the idle autoloaded module works", "RM0_RC=0" in o, o.strip()[-120:])
        o = run(f"mount -t ext4 -o ro {fdev} /mnt/x; echo MNT_RC=$?; grep '^ext4 ' /proc/modules | cut -d' ' -f1,5; grep -E '^.(ext4|ext3|ext2)$' /proc/filesystems | tr '\\n' ' '; echo; "
                f"{HASHFN}; treehash; umount /mnt/x; mount -t ext2 -o ro {xdev} /mnt/x; echo XMNT_RC=$?; treehash; echo MNT_END", 300)
        check("mount -t ext4 autoloads ext4.ko; mount -t ext2 works with the same module", "MNT_RC=0" in o and "XMNT_RC=0" in o and re.search(r"^ext4 Live", o, re.M) is not None, o.strip()[-200:])
        hs = re.findall(r"^([0-9a-f]{64})\s*-?$", o, re.M)
        tf = re.findall(r"^TH_F=([0-9a-f]{64})", o, re.M)
        check("ext4 and ext2 trees hash the same (same content on both disks)", len(hs) == 2 and len(tf) == 2 and tf[0] == tf[1], str(len(hs)) + " " + str(tf))
        check("the tree hash covers all 303 files, not empty output", re.findall(r"TH_N=(\d+)", o) == ["303", "303"], str(re.findall(r"TH_N=(\d+)", o)))
        h0 = hs[0] if hs else None
        check("all types listed while loaded", all(t in o.split("Live", 1)[-1] for t in ("ext4", "ext3", "ext2")), "")
        o = run("kmodctl rmmod ext4; echo BUSY_RC=$?; grep '^ext4 ' /proc/modules | cut -d' ' -f1,5; echo B_END")
        check("rmmod is EBUSY while mounted, module stays Live", re.search(r"BUSY_RC=[1-9]", o) is not None and "ext4 Live" in o, o.strip()[-160:])
        run("umount /mnt/x")
        o = run(f"mount -t ext4 -o ro {fdev} /mnt/x; echo M_RC=$?; rm -f /tmp/hold-fd; /bin/fsmodhold fd /mnt/x/Long\\ Name.bin > /tmp/hold-fd 2>&1 & HK=$!; /bin/fsmodhold wait /tmp/hold-fd; cat /tmp/hold-fd; "
                "kmodctl rmmod ext4; echo EB_RC=$?; grep '^ext4 ' /proc/modules | cut -d' ' -f1,5; umount /mnt/x; echo UM_RC=$?; /bin/fsmodhold umountl /mnt/x; echo UL_RC=$?; "
                "kmodctl rmmod ext4; echo LZ_RC=$?; grep '^ext4 ' /proc/modules | cut -d' ' -f1,5; echo EB_END")
        check("open fd: rmmod EBUSY, plain umount EBUSY, umount -l works and the detached mount pins the module",
              "M_RC=0" in o and re.search(r"EB_RC=[1-9]", o) is not None and re.search(r"UM_RC=[1-9]", o) is not None and "UL_RC=0" in o and re.search(r"LZ_RC=[1-9]", o) is not None and "ext4 Live" in o, o.strip()[-300:])
        o = run("kill $HK; sleep 2; kmodctl rmmod ext4; echo RM2_RC=$?; grep -c '^ext4 ' /proc/modules; grep -c -E '^.(ext4|ext3|ext2)$' /proc/filesystems; echo RM2_END")
        check("holder gone: the detached mount is torn down, rmmod works, module and types gone", re.search(r"RM2_RC=0", o) is not None and re.search(r"RM2_RC=\d+\s*\n0\s*\n0", o) is not None, o.strip()[-200:])
        for i in range(3):
            o = run(f"kmodctl load ext4; echo LD_RC=$?; mount -t ext4 -o ro {fdev} /mnt/x; echo MNT_RC=$?; {HASHFN}; treehash; kmodctl rmmod ext4; echo BUSY_RC=$?; umount /mnt/x; echo UM_RC=$?; "
                    "kmodctl rmmod ext4; echo RM_RC=$?; grep -c -E '^.(ext4|ext3|ext2)$' /proc/filesystems; echo CY_END", 300)
            hh = re.findall(r"^[0-9a-f]{64}", o, re.M)
            check(f"reload cycle {i + 1}: load, mount, same tree hash, EBUSY, umount, rmmod", "LD_RC=0" in o and "MNT_RC=0" in o and re.search(r"BUSY_RC=[1-9]", o) is not None
                  and "UM_RC=0" in o and "RM_RC=0" in o and "TH_N=303" in o and bool(hh) and bool(h0) and hh[0] == h0, o.strip()[-260:])
        MEMFN = "memfree() { set -- $(grep MemFree /proc/meminfo); echo $2; }"
        o = run(f"{MEMFN}; kmodctl load ext4; for i in 1 2 3; do mount -t ext4 -o ro {fdev} /mnt/x; ls /mnt/x >/dev/null; umount /mnt/x; mount -t ext2 -o ro {xdev} /mnt/x; ls /mnt/x >/dev/null; umount /mnt/x; done; m0=$(memfree); i=0; "
                f"while [ $i -lt 200 ]; do i=$((i+1)); mount -t ext4 -o ro {fdev} /mnt/x; ls /mnt/x >/dev/null; head -c 8192 /mnt/x/Long\\ Name.bin >/dev/null; umount /mnt/x; "
                f"mount -t ext2 -o ro {xdev} /mnt/x; ls /mnt/x >/dev/null; umount /mnt/x; done; m1=$(memfree); echo MNT_DELTA_KB=$((m0-m1)); echo MN_END", 600)
        dm = re.search(r"MNT_DELTA_KB=(-?\d+)", o)
        check("200x mount/read/umount of both types with the module loaded: memory back (< 2 MiB)", dm is not None and int(dm.group(1)) < 2048, dm.group(0) if dm else o.strip()[-100:])
        o = run(f"{MEMFN}; kmodctl rmmod ext4; m0=$(memfree); i=0; while [ $i -lt 50 ]; do i=$((i+1)); kmodctl load ext4 || break; kmodctl rmmod ext4 || break; done; m1=$(memfree); echo LR_CYC=$i; echo LR_DELTA_KB=$((m0-m1)); echo LR_END", 300)
        dm = re.search(r"LR_DELTA_KB=(-?\d+)", o)
        check("50x load/rmmod: memory back (< 1 MiB)", "LR_CYC=50" in o and dm is not None and int(dm.group(1)) < 1024, o.strip()[-100:])
        d("stop", timeout=60)
        img = os.path.join(VAR, f"leandros-limine-{arch}.img")
        rc = subprocess.run([os.path.join(VAR, "scripts", "set-image-cmdline.sh"), img, "modules.blacklist=ext4"], capture_output=True, text=True, errors="replace")
        check("set blacklist cmdline", rc.returncode == 0, rc.stderr[-200:])
        rc, out = d("start", arch, timeout=300)
        if rc:
            check("boot with blacklist", False, out[-300:])
        else:
            d("login", "root", "root", "180", timeout=400)
            o = run(f"mkdir -p /mnt/x; mount -t ext4 -o ro {fdev} /mnt/x; echo BL_RC=$?; grep -c '^ext4 ' /proc/modules; grep -c -E '^.(ext4|ext3|ext2)$' /proc/filesystems; echo BL_END")
            check("blacklisted module: mount fails, nothing loaded", re.search(r"BL_RC=[1-9]", o) is not None and re.search(r"BL_RC=\d+\s*\n0\s*\n0", o) is not None, o.strip()[-160:])
        log = d("log", timeout=60)[1]
        bad = [l for l in log.splitlines() if re.search(r"panic|PANIC|Oops|Data abort|ZOMBIE|STALE REACHED", l)]
        check("no panic / oops / data abort / Zombie in the console log", not bad, "; ".join(bad[:3]))
        d("stop", timeout=60)
        subprocess.run([os.path.join(VAR, "scripts", "set-image-cmdline.sh"), img, ""], capture_output=True, text=True, errors="replace")
        e = dict(os.environ, LEANDROS_RUN_ID=f"{rid}-ext4ro-var", LEANDROS_TEST_ARCH=arch, EXT4RO_MODULE="1")
        p = subprocess.run([sys.executable, os.path.join(VAR, ".claude/skills/run-leandros", "ext4rotest.py"), arch], capture_output=True, text=True, errors="replace", env=e, cwd=VAR, timeout=3600)
        alll = (p.stdout + p.stderr).strip().splitlines()
        for l in [l for l in alll if re.match(r"^(FAIL|PASS|  FAIL)", l)][-12:]:
            print("    | " + l[:200])
        check("ext4rotest passes with ext4=m", p.returncode == 0 and any(l.startswith("PASS ext4ro") for l in alll), "\n".join(alll[-3:])[-300:])
    finally:
        try:
            d("stop", timeout=60)
        except subprocess.TimeoutExpired:
            pass
        if not KEEP:
            shutil.rmtree(VAR, ignore_errors=True)
    print(("FAIL ext4mod_" + arch + ": " + ", ".join(fails)) if fails else f"PASS ext4mod_{arch}")
    return 1 if fails else 0


if __name__ == "__main__":
    sys.exit(main())
