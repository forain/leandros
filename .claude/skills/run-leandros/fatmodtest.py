#!/usr/bin/env python3
"""fatmodtest - vfat and exfat as the loadable module fat.ko, CONFIG_FAT_FS=m (lane fatread; as fsmodtest does for xfs).

Private CONFIG_MODULES=y CONFIG_FAT_FS=m variant of the tree. A FAT32 and an exFAT image (fatimg.py) are attached as virtio disks. In the guest:
  no fat         at boot: no fat in /proc/modules, no vfat/exfat in /proc/filesystems
  autoload       mount -t vfat -o ro loads fat.ko (aliases `fs vfat`, `fs exfat`); the tree hash is right; mount -t exfat works; both listed
  EBUSY          rmmod while mounted; after `umount -l` with an open fd; module stays Live each time
  unload         once the holder is gone the detached mount dies and rmmod works; types gone from /proc/filesystems
  reload x3      load / mount / hash / umount / rmmod, three times, same hash
  race           200x mount/read/umount of both types, memory back; then 200x load/rmmod
  blacklist      second boot with modules.blacklist=fat: mount is ENODEV, nothing loaded
  whole run      no panic / oops / data abort / Zombie in the console log
Then fatrotest.py and fatrwtest.py run on the same variant tree (every mount there autoloads the module).
Usage: fatmodtest.py [arch]   (default $LEANDROS_TEST_ARCH)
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
VAR = os.environ.get("FATMOD_VAR") or f"{REPO}-fatmodvar-{arch}-{os.getpid()}"
KEEP = bool(os.environ.get("FATMOD_KEEP"))  # debugging: keep the variant tree; FATMOD_VAR=<dir> reuses a kept one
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
    if os.environ.get("FATMOD_VAR") and os.path.exists(os.path.join(VAR, "target", f"final-{arch}", "kernel")):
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
        f.write("CONFIG_MODULES=y\nCONFIG_FAT_FS=m\n")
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
    import hashlib
    sys.path.insert(0, HERE)
    import fatimg
    from fatimg import Dir, File, Gen
    t_b = time.time()
    if not build():
        return 1
    print(f"variant build+copy: {time.time() - t_b:.0f}s", flush=True)
    tr = {"HELLO.TXT": File(b"hello\n"), "Long Name.bin": File(Gen(200000, b"a")), "d": Dir({"x": File(Gen(70000, b"b"), frag=True)}),
          "many": Dir({"f%03d.txt" % i: File(b"%d\n" % i) for i in range(300)})}
    fi, xi = os.path.join(VAR, "fatmod-f.img"), os.path.join(VAR, "fatmod-x.img")
    fatimg.build_fat(fi, tr, 32, 512, 1, 40, marker=b"FATRO-f")
    fatimg.build_exfat(xi, tr, 512, 8, 40, marker=b"FATRO-x")
    env = dict(os.environ, LEANDROS_RUN_ID=f"{rid}-var",
               LEANDROS_DISK_IMAGE=os.path.join(VAR, f"leandros-limine-{arch}.img"),
               LEANDROS_ROOT_IMAGE=os.path.join(VAR, f"f2fs-data0-{arch}.img"),
               LEANDROS_VARS_FD=os.path.join(VAR, f"{arch}_vars.fd"),
               LEANDROS_QEMU_EXTRA=(f"-drive if=none,id=fatf,format=raw,file={fi} -device virtio-blk-pci,drive=fatf,disable-legacy=on "
                                    f"-drive if=none,id=fatx,format=raw,file={xi} -device virtio-blk-pci,drive=fatx,disable-legacy=on"))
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
        o = run("for x in /dev/vd?; do echo \"DEVMARK $x $(head -c 414 $x 2>/dev/null | tail -c 14 | tr -d '\\000')\"; done; echo MK_END")
        dv = {m.group(2): m.group(1) for m in re.finditer(r"DEVMARK (/dev/vd\w) FATRO-(\w)", o)}
        check("both FAT images are attached", set(dv) == {"f", "x"}, str(dv))
        if set(dv) != {"f", "x"}:
            return 1
        fdev, xdev = dv["f"], dv["x"]
        o = run("mkdir -p /mnt/x; echo P1=$(grep -c '^fat ' /proc/modules) P2=$(grep -c -E 'vfat|exfat' /proc/filesystems); echo PRE_END")
        check("no fat in /proc/modules, no vfat/exfat in /proc/filesystems at boot", "P1=0 P2=0" in o, o.strip()[-80:])
        o = run(f"mount -t vfat -o ro,bogusopt {fdev} /mnt/x; echo BAD_RC=$?; echo BAD_END")
        check("unknown option refused (the type autoloaded)", re.search(r"BAD_RC=[1-9]", o) is not None, o.strip()[-120:])
        o = run("kmodctl rmmod fat; echo RM0_RC=$?; grep -c '^fat ' /proc/modules; echo RM0_END")
        check("rmmod of the idle autoloaded module works", "RM0_RC=0" in o, o.strip()[-120:])
        o = run(f"mount -t vfat -o ro {fdev} /mnt/x; echo MNT_RC=$?; grep '^fat ' /proc/modules | cut -d' ' -f1,5; grep -E 'vfat|exfat' /proc/filesystems | tr '\\n' ' '; echo; "
                f"{HASHFN}; treehash; umount /mnt/x; mount -t exfat -o ro {xdev} /mnt/x; echo XMNT_RC=$?; treehash; echo MNT_END", 300)
        check("mount -t vfat autoloads fat.ko; mount -t exfat works with the same module", "MNT_RC=0" in o and "XMNT_RC=0" in o and re.search(r"^fat Live", o, re.M) is not None, o.strip()[-200:])
        hs = re.findall(r"^([0-9a-f]{64})\s*-?$", o, re.M)
        tf = re.findall(r"^TH_F=([0-9a-f]{64})", o, re.M)
        check("vfat and exfat trees hash the same (same content in both images)", len(hs) == 2 and len(tf) == 2 and tf[0] == tf[1], str(len(hs)) + " " + str(tf))
        check("the tree hash covers all 303 files, not empty output", re.findall(r"TH_N=(\d+)", o) == ["303", "303"], str(re.findall(r"TH_N=(\d+)", o)))
        h0 = hs[0] if hs else None
        check("both types listed while loaded", "vfat" in o.split("Live", 1)[-1] and "exfat" in o.split("Live", 1)[-1], "")
        o = run("kmodctl rmmod fat; echo BUSY_RC=$?; grep '^fat ' /proc/modules | cut -d' ' -f1,5; echo B_END")
        check("rmmod is EBUSY while mounted, module stays Live", re.search(r"BUSY_RC=[1-9]", o) is not None and "fat Live" in o, o.strip()[-160:])
        o = run("mount -o remount,ro /mnt/x; echo RO_RC=$?; mount -o remount,rw /mnt/x; echo RW_RC=$?; cat /mnt/x/Long\\ Name.bin > /dev/null; echo RD_RC=$?")
        check("remount of a module's mount: ro works, rw is refused, the files stay readable", "RO_RC=0" in o and re.search(r"RW_RC=[1-9]", o) is not None and "RD_RC=0" in o, o.strip()[-200:])
        run("umount /mnt/x")
        o = run(f"mount -t vfat -o ro {fdev} /mnt/x; echo M_RC=$?; rm -f /tmp/hold-fd; /bin/fsmodhold fd /mnt/x/Long\\ Name.bin > /tmp/hold-fd 2>&1 & HK=$!; /bin/fsmodhold wait /tmp/hold-fd; cat /tmp/hold-fd; "
                "kmodctl rmmod fat; echo EB_RC=$?; grep '^fat ' /proc/modules | cut -d' ' -f1,5; umount /mnt/x; echo UM_RC=$?; /bin/fsmodhold umountl /mnt/x; echo UL_RC=$?; "
                "kmodctl rmmod fat; echo LZ_RC=$?; grep '^fat ' /proc/modules | cut -d' ' -f1,5; echo EB_END")
        check("open fd: rmmod EBUSY, plain umount EBUSY, umount -l works and the detached mount pins the module",
              "M_RC=0" in o and re.search(r"EB_RC=[1-9]", o) is not None and re.search(r"UM_RC=[1-9]", o) is not None and "UL_RC=0" in o and re.search(r"LZ_RC=[1-9]", o) is not None and "fat Live" in o, o.strip()[-300:])
        o = run("kill $HK; sleep 2; kmodctl rmmod fat; echo RM2_RC=$?; grep -c '^fat ' /proc/modules; grep -c -E 'vfat|exfat' /proc/filesystems; echo RM2_END")
        check("holder gone: the detached mount is torn down, rmmod works, module and types gone", re.search(r"RM2_RC=0", o) is not None and re.search(r"RM2_RC=\d+\s*\n0\s*\n0", o) is not None, o.strip()[-200:])
        for i in range(3):
            o = run(f"kmodctl load fat; echo LD_RC=$?; mount -t vfat -o ro {fdev} /mnt/x; echo MNT_RC=$?; {HASHFN}; treehash; kmodctl rmmod fat; echo BUSY_RC=$?; umount /mnt/x; echo UM_RC=$?; "
                    "kmodctl rmmod fat; echo RM_RC=$?; grep -c -E 'vfat|exfat' /proc/filesystems; echo CY_END", 300)
            hh = re.findall(r"^[0-9a-f]{64}", o, re.M)
            check(f"reload cycle {i + 1}: load, mount, same tree hash, EBUSY, umount, rmmod", "LD_RC=0" in o and "MNT_RC=0" in o and re.search(r"BUSY_RC=[1-9]", o) is not None
                  and "UM_RC=0" in o and "RM_RC=0" in o and "TH_N=303" in o and bool(hh) and bool(h0) and hh[0] == h0, o.strip()[-260:])
        MEMFN = "memfree() { set -- $(grep MemFree /proc/meminfo); echo $2; }"
        o = run(f"{MEMFN}; kmodctl load fat; for i in 1 2 3; do mount -t vfat -o ro {fdev} /mnt/x; ls /mnt/x >/dev/null; umount /mnt/x; mount -t exfat -o ro {xdev} /mnt/x; ls /mnt/x >/dev/null; umount /mnt/x; done; m0=$(memfree); i=0; "
                f"while [ $i -lt 200 ]; do i=$((i+1)); mount -t vfat -o ro {fdev} /mnt/x; ls /mnt/x >/dev/null; head -c 8192 /mnt/x/Long\\ Name.bin >/dev/null; umount /mnt/x; "
                f"mount -t exfat -o ro {xdev} /mnt/x; ls /mnt/x >/dev/null; umount /mnt/x; done; m1=$(memfree); echo MNT_DELTA_KB=$((m0-m1)); echo MN_END", 600)
        dm = re.search(r"MNT_DELTA_KB=(-?\d+)", o)
        check("200x mount/read/umount of both types with the module loaded: memory back (< 2 MiB)", dm is not None and int(dm.group(1)) < 2048, dm.group(0) if dm else o.strip()[-100:])
        # Freed kernel stacks stay in a cache of up to 64 (mm/src/kstack.rs, 128 KiB each), and every load and unload runs
        # processes and a kernel thread: what the cache holds is not lost. It is counted out, and the growth is shown after
        # 50, 100 and 200 cycles: a cache levels off, a leak goes on with the cycles. The verdict is the one after 200.
        LRFN = ("cached() { set -- $(grep '^cached ' /proc/kstackstat); echo $2; }; sample() { echo 3 > /proc/sys/vm/drop_caches; m=$(memfree); c=$(cached); }; "
                "upto() { while [ $i -lt $1 ]; do i=$((i+1)); kmodctl load fat >/dev/null || break; kmodctl rmmod fat >/dev/null || break; done; sample; "
                "echo LR_AT=$i RAW_KB=$((m0-m)) STACKS=$((c-c0)) LR_DELTA_KB=$((m0-m-(c-c0)*128)); }")
        o = run(f"{MEMFN}; {LRFN}; kmodctl rmmod fat; sample; m0=$m; c0=$c; i=0; upto 50; upto 100; upto 200; echo LR_END", 600)
        at = {int(m.group(1)): int(m.group(2)) for m in re.finditer(r"LR_AT=(\d+) RAW_KB=-?\d+ STACKS=-?\d+ LR_DELTA_KB=(-?\d+)", o)}
        print("    | " + " / ".join(l for l in o.splitlines() if l.startswith("LR_AT=")))
        check("200x load/rmmod: memory back (< 1 MiB, cached kernel stacks counted out)", sorted(at) == [50, 100, 200] and at[200] < 1024, str(at))
        d("stop", timeout=60)
        img = os.path.join(VAR, f"leandros-limine-{arch}.img")
        rc = subprocess.run([os.path.join(VAR, "scripts", "set-image-cmdline.sh"), img, "modules.blacklist=fat"], capture_output=True, text=True, errors="replace")
        check("set blacklist cmdline", rc.returncode == 0, rc.stderr[-200:])
        rc, out = d("start", arch, timeout=300)
        if rc:
            check("boot with blacklist", False, out[-300:])
        else:
            d("login", "root", "root", "180", timeout=400)
            o = run(f"mkdir -p /mnt/x; mount -t vfat -o ro {fdev} /mnt/x; echo BL_RC=$?; grep -c '^fat ' /proc/modules; grep -c -E 'vfat|exfat' /proc/filesystems; echo BL_END")
            check("blacklisted module: mount fails, nothing loaded", re.search(r"BL_RC=[1-9]", o) is not None and re.search(r"BL_RC=\d+\s*\n0\s*\n0", o) is not None, o.strip()[-160:])
        log = d("log", timeout=60)[1]
        bad = [l for l in log.splitlines() if re.search(r"panic|PANIC|Oops|Data abort|ZOMBIE|STALE REACHED", l)]
        check("no panic / oops / data abort / Zombie in the console log", not bad, "; ".join(bad[:3]))
        d("stop", timeout=60)
        subprocess.run([os.path.join(VAR, "scripts", "set-image-cmdline.sh"), img, ""], capture_output=True, text=True, errors="replace")
        e = dict(os.environ, LEANDROS_RUN_ID=f"{rid}-fatro-var", LEANDROS_TEST_ARCH=arch, FATRO_MODULE="1")
        p = subprocess.run([sys.executable, os.path.join(VAR, ".claude/skills/run-leandros", "fatrotest.py"), arch], capture_output=True, text=True, errors="replace", env=e, cwd=VAR, timeout=3600)
        alll = (p.stdout + p.stderr).strip().splitlines()
        for l in [l for l in alll if re.match(r"^(FAIL|PASS|  FAIL)", l)][-12:]:
            print("    | " + l[:200])
        check("fatrotest passes with fat=m", p.returncode == 0 and any(l.startswith("PASS fatro") for l in alll), "\n".join(alll[-3:])[-300:])
        e = dict(os.environ, LEANDROS_RUN_ID=f"{rid}-fatrw-var", LEANDROS_TEST_ARCH=arch, FATRW_MODULE="1")
        p = subprocess.run([sys.executable, os.path.join(VAR, ".claude/skills/run-leandros", "fatrwtest.py"), arch], capture_output=True, text=True, errors="replace", env=e, cwd=VAR, timeout=1800)
        alll = (p.stdout + p.stderr).strip().splitlines()
        for l in [l for l in alll if re.match(r"^\s*(FAIL|PASS)", l)][-12:]:
            print("    | " + l[:200])
        check("fatrwtest passes with fat=m", p.returncode == 0 and any(l.startswith("PASS fatrw") for l in alll), "\n".join(alll[-3:])[-300:])
    finally:
        try:
            d("stop", timeout=60)
        except subprocess.TimeoutExpired:
            pass
        if not KEEP:
            shutil.rmtree(VAR, ignore_errors=True)
    print(("FAIL fatmod_" + arch + ": " + ", ".join(fails)) if fails else f"PASS fatmod_{arch}")
    return 1 if fails else 0


if __name__ == "__main__":
    sys.exit(main())
