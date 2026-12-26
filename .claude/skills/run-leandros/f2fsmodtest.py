#!/usr/bin/env python3
"""f2fsmodtest - f2fs as the loadable module f2fs.ko, CONFIG_F2FS_FS=m, the root file system included.

Private CONFIG_MODULES=y CONFIG_F2FS_FS=m variant of the tree; its init (the private copy, see CYCLE) unloads the module three times
before it mounts the root for good.
  reload x3      in the initrd: mount the root volume read-write, write to it, unmount, unload f2fs; the mount loads it again
  root           / is f2fs, read-write, served by the module (in /proc/modules)
  in use         rmmod is refused while a volume is mounted, and the module stays Live
  second volume  mount, files, xattr, mmap, a further mount, umount, and the same content after a new mount; a read-only mount refuses writes
  f2fstest       odirect, odwrite, umountbusy, romap, trunc_cold, orphanreuse, mmaporphan, mountkill, fsx-like stress
  power cut      files whose fsync returned are whole after SIGKILL of the machine; fsck-f2fs.py finds both images clean before and after
  reboot         a clean poweroff leaves a clean-unmount checkpoint
  whole run      no panic / oops / data abort / Zombie in the console log
Usage: f2fsmodtest.py [arch]   (default $LEANDROS_TEST_ARCH)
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
VAR = os.environ.get("F2FSMOD_VAR") or f"{REPO}-f2fsmodvar-{arch}-{os.getpid()}"
KEEP = bool(os.environ.get("F2FSMOD_KEEP"))  # debugging: keep the variant tree; F2FSMOD_VAR=<dir> reuses a kept one
import vartree  # noqa: E402
vartree.guard(VAR, REPO, arch, keep=KEEP)
fails = []

# init of the variant: the module comes and goes before the root is mounted, which nothing does afterwards.
ANCHOR = "    if !mount_root() {\n"
CYCLE = ("    f2fsmod_cycle();\n", """
unsafe fn f2fsmod_cycle() {
    #[cfg(target_arch = "x86_64")] const NR: (usize, usize) = (166, 176);
    #[cfg(target_arch = "aarch64")] const NR: (usize, usize) = (39, 106);
    for i in 0..3u32 {
        if !mount_root() { write_str("F2FSMOD no root\\n"); return; }
        let fd = open(b"/mnt/f2fsmod.cycle\\0".as_ptr(), 0o1101, 0o644);
        let w = if fd >= 0 { let n = write(fd, b"cycle".as_ptr(), 5); close(fd); n as isize } else { -1 };
        let busy = syscall2(NR.1, b"f2fs\\0".as_ptr() as usize, 0o4000);
        let um = syscall2(NR.0, b"/mnt\\0".as_ptr() as usize, 0);
        let rm = syscall2(NR.1, b"f2fs\\0".as_ptr() as usize, 0o4000);
        write_str("F2FSMOD cycle "); write_u32(i);
        write_str(if w == 5 { " wrote" } else { " NOWRITE" });
        write_str(if (busy as isize) < 0 { " busy" } else { " NOTBUSY" });
        write_str(if um as isize == 0 { " unmounted" } else { " NOUMOUNT" });
        write_str(if rm as isize == 0 { " unloaded\\n" } else { " NOUNLOAD\\n" });
    }
}
""")

F2FSTEST = [("odirect /home", 300), ("odwrite /home", 300), ("umountbusy /home", 300), ("romap /home", 300), ("trunc_cold /home", 300),
            ("orphanreuse /home/orphanreuse", 300), ("mmaporphan /root", 300), ("mountkill /home", 400), ("stress /home 30 8", 300)]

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
    if os.environ.get("F2FSMOD_VAR") and os.path.exists(os.path.join(VAR, "target", f"final-{arch}", "kernel")):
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
    p = os.path.join(VAR, "userland/init/src/main.rs")
    s = open(p).read()
    if s.count(ANCHOR) != 1:
        print("FAIL: the place in init where the root is mounted has changed")
        return False
    with open(p, "w") as f:
        f.write(s.replace(ANCHOR, CYCLE[0] + ANCHOR) + CYCLE[1])
    with open(os.path.join(VAR, ".config"), "w") as f:
        f.write("CONFIG_MODULES=y\nCONFIG_F2FS_FS=m\n")
    env = dict(os.environ, KMOD_ONLY="1", LEANDROS_RUN_ID=f"{rid}-var")
    env.pop("KMOD_TEST", None)
    # KMOD_ONLY takes the userland as it is, so init is built here, with the flags of scripts/build-userland.sh.
    if not os.path.realpath(os.path.join(VAR, "userland", "target")).startswith(os.path.realpath(VAR) + "/"):
        print("FAIL: variant tree shares its userland target dir with another tree")
        return False
    with open(os.path.join(VAR, "init-build.log"), "w") as lg:
        r = subprocess.run(["cargo", "build", "--manifest-path", "userland/Cargo.toml", "-p", "leandros-init", "--target", f"{arch}-unknown-none", "--release"],
                           cwd=VAR, stdout=lg, stderr=subprocess.STDOUT, env=dict(
                               {k: v for k, v in env.items() if k != "CARGO_TARGET_DIR"},
                               RUSTFLAGS="-C link-arg=--entry=_start -C link-arg=-static -C linker=rust-lld -C relocation-model=static"))
    with open(os.path.join(VAR, "userland", "target", f"{arch}-unknown-none", "release", "init"), "rb") as f:
        built = b"F2FSMOD cycle" in f.read()
    if r.returncode or not built:
        print(f"FAIL: build of the variant's init rc={r.returncode}, new={built}")
        with open(os.path.join(VAR, "init-build.log"), errors="replace") as f:
            print(f.read()[-2000:])
        return False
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
    os.environ["LEANDROS_RUN_ID"] = f"{rid}-var"  # read when the driver is imported
    sys.path.insert(0, os.path.join(VAR, ".claude/skills/run-leandros"))
    import driver
    import f2fscrashtest as cr
    root, img = os.path.join(VAR, f"f2fs-data0-{arch}.img"), os.path.join(VAR, "f2fsmod-2.img")
    subprocess.run([sys.executable, os.path.join(REPO, "scripts", "mkfs-f2fs-home.py"), "create", img, "--size", "256M"], check=True, stdout=subprocess.DEVNULL)
    cr.relabel(img)
    os.environ.update({
        "LEANDROS_DISK_IMAGE": os.path.join(VAR, f"leandros-limine-{arch}.img"), "LEANDROS_ROOT_IMAGE": root,
        "LEANDROS_VARS_FD": os.path.join(VAR, f"{arch}_vars.fd"),
        "LEANDROS_QEMU_EXTRA": f"-drive if=none,id=f2x,format=raw,file={img} -device virtio-blk-pci,drive=f2x,disable-legacy=on"})
    sc = driver.wait_scale(arch)

    def run(cmd, to=120):
        o = driver.serial_run(cmd, timeout=int(to * sc), arch=arch)["output"].replace("\r", "")
        o = "\n".join(l for l in o.splitlines() if not re.match(r"^\[\s*\d+\.\d+\]", l))
        print("    | " + o.strip().replace("\n", " / ")[-400:], flush=True)
        return o

    def boot():
        driver.cmd_start(arch)
        driver.cmd_login("root", "root", timeout=int(180 * sc))

    def fsck(name, p):
        ok, tail = cr.fsck(p, False)
        check(f"fsck of {name}", ok, tail[-300:])

    def console():
        with open(driver.SERIAL_LOG, "rb") as f:
            return f.read().decode("utf-8", errors="replace").replace("\r", "")

    logs = []
    MNT = f"mount -t f2fs LABEL={cr.LABEL} /mnt/ud"
    # 4 files at the top, 200 small ones less two, 2 in d/e (the image has no find, xargs or cmp)
    HASH = ("sha256sum /mnt/ud/big /mnt/ud/sl /mnt/ud/hl /mnt/ud/two /mnt/ud/d/f* /mnt/ud/d/e/* > /tmp/f2fsmod.sums; "
            "echo FILES=$(wc -l < /tmp/f2fsmod.sums); sha256sum < /tmp/f2fsmod.sums")
    try:
        boot()
        vb = build_id(os.path.join(VAR, "target", f"final-{arch}", "kernel"))
        o = run("dmesg 2>/dev/null | grep -a 'kmod. build-id'", 60)
        m = re.search(r"build-id ([0-9a-f]{40})", o)
        check("booted kernel is the variant's kernel", bool(vb) and m is not None and m.group(1) == vb, f"variant={vb}")
        cyc = re.findall(r"F2FSMOD (cycle \d.*|no root)", console())
        check("reload x3 in the initrd: write, refused while mounted, unmount, unload",
              [c.strip() for c in cyc] == [f"cycle {i} wrote busy unmounted unloaded" for i in range(3)], str(cyc))
        o = run("grep ' / ' /proc/mounts; grep '^f2fs ' /proc/modules | cut -d' ' -f1,5; cat /f2fsmod.cycle; echo; touch /root/w && echo ROOT_W")
        check("the root is a read-write f2fs of the module", re.search(r" / f2fs rw", o) is not None and "f2fs Live" in o and "ROOT_W" in o and "cycle" in o, o.strip()[-200:])
        o = run("kmodctl rmmod f2fs; echo RM_RC=$?; grep '^f2fs ' /proc/modules | cut -d' ' -f1,5")
        check("rmmod is refused while the root is mounted", re.search(r"RM_RC=[1-9]", o) is not None and "f2fs Live" in o, o.strip()[-160:])

        o = run(f"mkdir -p /mnt/ud /mnt/ud2; {MNT}; echo M_RC=$?; mkdir -p /mnt/ud/d/e; i=0; while [ $i -lt 200 ]; do echo $i > /mnt/ud/d/f$i; i=$((i+1)); done; "
                "head -c 9000000 /dev/urandom > /mnt/ud/big; cp /mnt/ud/big /mnt/ud/d/e/copy; ln -s big /mnt/ud/sl; ln /mnt/ud/big /mnt/ud/hl; mv /mnt/ud/d/f7 /mnt/ud/d/e/moved; rm /mnt/ud/d/f8; "
                "truncate -s 5000 /mnt/ud/d/e/copy; [ \"$(head -c 5000 /mnt/ud/big | sha256sum)\" = \"$(sha256sum < /mnt/ud/d/e/copy)\" ] && echo CMP_OK; "
                f"mount -t f2fs LABEL={cr.LABEL} /mnt/ud2; echo M2_RC=$?; echo two > /mnt/ud2/two; cat /mnt/ud/two; umount /mnt/ud2; echo U2_RC=$?; {HASH}; echo END_A", 400)
        h0 = re.search(r"^[0-9a-f]{64}", o, re.M)
        check("second volume: files, links, rename, truncate; a further mount shows the same files",
              all(x in o for x in ("M_RC=0", "CMP_OK", "M2_RC=0", "U2_RC=0", "FILES=204")) and re.search(r"^two$", o, re.M) is not None and h0 is not None, o.strip()[-200:])
        o = run(f"umount /mnt/ud; echo U_RC=$?; {MNT} -o ro; echo RO_RC=$?; touch /mnt/ud/no; echo T_RC=$?; {HASH}; umount /mnt/ud; echo U_RC=$?; echo END_B", 200)
        h1 = re.search(r"^[0-9a-f]{64}", o, re.M)
        check("the same content after unmount and a read-only mount, which refuses writes",
              o.count("U_RC=0") == 2 and "RO_RC=0" in o and "FILES=204" in o and re.search(r"T_RC=[1-9]", o) is not None and h1 and h0 and h1.group(0) == h0.group(0), o.strip()[-200:])
        o = run(f"{MNT}; echo M_RC=$?; mount -o remount,ro /mnt/ud; echo RR_RC=$?; touch /mnt/ud/no; echo T_RC=$?; umount /mnt/ud; echo U_RC=$?; echo END_C", 200)
        check("remount read-only", "M_RC=0" in o and "RR_RC=0" in o and re.search(r"T_RC=[1-9]", o) is not None and "U_RC=0" in o, o.strip()[-200:])
        for t, to in F2FSTEST:
            o = run(f"/bin/f2fstest {t}; echo FT_RC=$?", to)
            check(f"f2fstest {t}", "FT_RC=0" in o and "FAIL" not in o, o.strip()[-300:])

        # power cut: every round is synced file by file; what was acknowledged must be there
        o = run(f"{MNT}; echo M_RC=$?; mkdir -p /mnt/ud/cut /root/cut; i=0; while [ $i -lt 60 ]; do for d in /mnt/ud/cut /root/cut; do head -c 30000 /dev/zero | tr '\\000' x > $d/$i; sync $d/$i || echo SYNC_BAD; done; i=$((i+1)); done; "
                "(while :; do echo y > /mnt/ud/cut/un; rm /mnt/ud/cut/un; echo y > /root/cut/un; rm /root/cut/un; done) > /dev/null 2>&1 & echo CUT_READY", 400)
        check("files written and synced one by one", "CUT_READY" in o and "SYNC_BAD" not in o and "M_RC=0" in o, o.strip()[-160:])
        logs.append(console())
        time.sleep(3)
        why = driver.hard_kill()
        check("the machine ran until the power cut", why is None, why or "")
        fsck("the root after the power cut", root)
        fsck("the second volume after the power cut", img)
        boot()
        o = run(f"{MNT}; echo M_RC=$?; W=$(head -c 30000 /dev/zero | tr '\\000' x | sha256sum); n=0; for d in /mnt/ud/cut /root/cut; do i=0; while [ $i -lt 60 ]; do [ \"$(sha256sum < $d/$i)\" = \"$W\" ] && n=$((n+1)); i=$((i+1)); done; done; echo WHOLE=$n; "
                "umount /mnt/ud; echo U_RC=$?", 400)
        check("all 120 synced files are whole after the power cut", "M_RC=0" in o and "WHOLE=120" in o and "U_RC=0" in o, o.strip()[-160:])
        logs.append(console())
        run(f"{MNT}; echo last > /mnt/ud/last; echo last > /root/last; (sleep 1; poweroff) > /dev/null 2>&1 & echo OFF", 60)
        for _ in range(int(90 * sc)):
            if not driver._qemu_pid():
                break
            time.sleep(1)
        check("poweroff ends the machine", not driver._qemu_pid())
        fsck("the root after poweroff", root)
        fsck("the second volume after poweroff", img)
        bad = [l for t in logs for l in t.splitlines() if re.search(r"panic|PANIC|Oops|[Dd]ata abort|ZOMBIE|STALE REACHED", l)]
        check("no panic / oops / data abort / Zombie in the kernel log", not bad, "; ".join(bad[:3]))
    finally:
        try:
            driver.cmd_stop()
        except BaseException:  # noqa: BLE001  (SystemExit: nothing runs any more)
            pass
        if not KEEP:
            shutil.rmtree(VAR, ignore_errors=True)
    print(("FAIL f2fsmod_" + arch + ": " + ", ".join(fails)) if fails else f"PASS f2fsmod_{arch}")
    return 1 if fails else 0


if __name__ == "__main__":
    sys.exit(main())
