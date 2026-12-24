#!/usr/bin/env python3
"""ext4rotest - suite `ext4ro`: the read-only ext4, ext3 and ext2 server (servers/ext4).

The host only attaches blank disks. The guest makes the volumes with its own e2fsprogs (mke2fs -d of a tree in /tmp, debugfs, e2fsck) and
mounts them: every file by sha256, mode, owner, size, mtime and link target against the source tree, for ext2, ext3 and ext4 with 1, 4 KiB
blocks, inline data, bigalloc, no checksums, hashed directories; extended attributes and an ACL; a log that needs recovery, compared with
e2fsck's own recovery of a copy; statfs; options; type and feature refusals; read-write request falls back to read-only; write fence;
EBUSY and mmap; damaged volumes; 200x mount/umount with a memory check. The disks are hashed before and after the mounts.
Only disks made here are mounted. EXT4RO_MODULE=1: the server is ext4.ko (ext4modtest.py).

Usage: LEANDROS_RUN_ID=<id> ext4rotest.py [x86_64|aarch64]
"""
import base64
import os
import re
import shutil
import subprocess
import sys
import time

HERE = os.path.dirname(os.path.abspath(__file__))
REPO = os.path.abspath(os.path.join(HERE, "..", "..", ".."))
DRV = [sys.executable, os.path.join(HERE, "driver.py")]
BAD_LOG = r"panic|PANIC|Oops|Data abort|ZOMBIE|STALE REACHED|Unhandled"
# disk name -> (type to mount as, mke2fs arguments)
VOLS = {
    "e4": ("ext4", "-t ext4 -b 4096"),
    "e4s": ("ext4", "-t ext4 -b 1024 -O inline_data"),
    "e4c": ("ext4", "-t ext4 -O bigalloc -C 16384"),
    "e4n": ("ext4", "-t ext4 -O ^metadata_csum,uninit_bg"),
    "e3": ("ext3", "-t ext3 -b 4096"),
    "e2": ("ext2", "-t ext2 -b 1024 -I 128"),
}
SPARE = ("log", "chk")  # a dirty log and the copy e2fsck recovers
MIB = 96

SRC = r'''set -e
rm -rf /tmp/src; mkdir -p /tmp/src/sub/deep /tmp/src/many; cd /tmp/src
head -c 3000000 /dev/urandom > sub/deep/big
head -c 5000 /dev/urandom > sub/one; chmod 4755 sub/one
for n in 1 59 60 61 100 150 200; do head -c $n /dev/urandom > tiny$n; done
: > empty; chmod 600 empty
echo umlaut > 'name with spaces äöü 日本'
i=0; while [ $i -lt 1500 ]; do echo $i > "many/entry number $i"; i=$((i+1)); done
head -c 4096 /dev/urandom > sparse; head -c 4096 /dev/urandom | dd of=sparse bs=4096 seek=5000 conv=notrunc 2>/dev/null
ln -s sub/one short; ln -s "$(printf 'x/%.0s' 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 19 20 21 22 23 24 25 26 27 28 29 30 31 32 33 34 35 36 37 38 39 40)" long
ln sub/one hard
mknod fifo p; mknod chr c 300 70000; chown 1000:100 empty tiny60; touch -d '2001-02-03 04:05:06' tiny61
echo SRC_OK
'''
# One line per object; lost+found exists only in the volume, and the root directory's size depends on the block size. The link count of a
# directory is checked by itself (DIRS): the source is on /tmp, whose directories all have the count 1.
LIST = r'''B=/bin/busybox.static; cd "$1" || exit 9
$B find . -type f ! -path './lost+found*' -exec $B sha256sum {} + | $B sort -k2 > "$2"
$B find . -mindepth 1 ! -path './lost+found*' ! -type d -exec $B stat -c '%n %f %u %g %h %s %Y %t %T' {} + | $B sort >> "$2"
$B find . -mindepth 1 ! -path './lost+found*' -type d -exec $B stat -c '%n %f %u %g %Y' {} + | $B sort >> "$2"
$B find . -type l -exec $B readlink {} \; | $B sort >> "$2"
cd /; echo LINES=$($B wc -l < "$2")
'''

# The image has cmp and diff only in busybox, and for attributes and ACLs only its own `xattr` (-p text, -X hexadecimal, no option: names).
TOOLS = ("for t in cmp diff find sha256sum sort stat; do /bin/busybox.static --list | grep -qx $t || echo \"ERR no $t in busybox\"; done; "
         "for t in cat chmod dd grep head ls mkdir mv od rm sha256sum stat tail touch tr wc /bin/xattr /bin/fsmodhold mke2fs debugfs dumpe2fs e2fsck; do "
         "command -v $t > /dev/null || echo \"ERR no $t in the image\"; done; echo TOOLS_END")
CMP = "cmp() { /bin/busybox.static cmp \"$@\"; }; diff() { /bin/busybox.static diff \"$@\"; }; "


def main():
    arch = sys.argv[1] if len(sys.argv) > 1 else os.environ.get("LEANDROS_TEST_ARCH", "x86_64")
    rid = os.environ.get("LEANDROS_RUN_ID", "x").replace("/", "_")
    tmp = os.path.join(REPO, f"ext4ro-{rid}")
    shutil.rmtree(tmp, ignore_errors=True)
    os.makedirs(tmp)
    fails = []

    def check(name, ok, detail=""):
        print(f"  {'ok  ' if ok else 'FAIL'} {name} {detail if not ok else ''}", flush=True)
        if not ok:
            fails.append(name)

    names = list(VOLS) + list(SPARE)
    extra = []
    for i, n in enumerate(names):
        p = os.path.join(tmp, n + ".img")
        with open(p, "wb") as f:
            f.write(b"EXT4RO-" + n.encode() + b"\n")
            f.truncate(MIB << 20)
        extra.append(f"-drive if=none,id=ext{i},format=raw,file={p} -device virtio-blk-pci,drive=ext{i},disable-legacy=on")
    env = dict(os.environ, LEANDROS_RUN_ID=rid, LEANDROS_QEMU_EXTRA=" ".join(extra))

    def d(*a, timeout=300):
        p = subprocess.run(DRV + list(a), capture_output=True, text=True, errors="replace", timeout=timeout, env=env, cwd=REPO)
        return p.returncode, p.stdout + p.stderr

    def script(path, text):
        """Ship a script as short base64 lines: the tty cuts long command lines."""
        b = base64.b64encode(text.encode()).decode()
        d("run", f"rm -f {path}.b64", "30", timeout=90)
        for i in range(0, len(b), 900):
            d("run", f"printf %s '{b[i:i + 900]}' >> {path}.b64", "30", timeout=90)
        d("run", f"base64 -d {path}.b64 > {path}", "30", timeout=90)

    def run(cmd, to=120):
        t1 = time.time()
        if len(cmd) > 200:
            script("/tmp/c.sh", cmd)
            cmd = "brush /tmp/c.sh"
        o = d("run", cmd, str(to), timeout=to + 60)[1]
        o = "\n".join(l for l in o.splitlines() if not re.match(r"^\[\s*\d+\.\d+\]", l)).replace("\r", "")
        print(f"    [{time.time() - t1:.1f}s] | " + o.strip().replace("\n", " / ")[-300:], flush=True)
        return o

    try:
        rc, out = d("start", arch, timeout=400)
        if rc:
            print("FAIL ext4ro: boot\n" + out[-600:])
            return 1
        rc, out = d("login", "root", "root", "180", timeout=400)
        if rc:
            print("FAIL ext4ro: login\n" + out[-600:])
            return 1
        o = run("for x in /dev/vd?; do echo \"DEVMARK $x $(head -n 1 $x 2>/dev/null | head -c 20 | tr -d '\\000')\"; done; echo MARK_END")
        dev = {m.group(2): m.group(1) for m in re.finditer(r"DEVMARK (/dev/vd\w) EXT4RO-(\w+)", o)}
        check("all blank disks show up", set(dev) == set(names), f"found {sorted(dev)}")
        if set(dev) != set(names):
            return 1
        if os.environ.get("EXT4RO_MODULE"):  # ext4=m: the types appear once the module is loaded
            run("kmodctl load ext4")
        o = run(TOOLS)
        check("the image has the tools", "TOOLS_END" in o and not re.search(r"^ERR", o, re.M), o.strip()[-300:])
        o = run("mkdir -p /mnt/x; grep -cE '^.(ext4|ext3|ext2)$' /proc/filesystems; echo FS_END")
        check("ext4, ext3 and ext2 in /proc/filesystems", re.search(r"^3$", o, re.M) is not None, o[-100:])
        script("/tmp/list.sh", LIST)
        script("/tmp/src.sh", SRC)
        o = run("brush /tmp/src.sh; brush /tmp/list.sh /tmp/src /tmp/want", 600)
        m = re.search(r"LINES=(\d+)", o)
        check("source tree made and listed", "SRC_OK" in o and m is not None and int(m.group(1)) > 3000, o.strip()[-200:])

        # ---- every kind of volume against the source tree, plain and with hashed directories
        for n, (ty, args) in VOLS.items():
            x = dev[n]
            o = run(f"mke2fs -q -F {args} -d /tmp/src {x}; echo MK_RC=$?", 300)
            check(f"{n}: mke2fs {args}", "MK_RC=0" in o, o.strip()[-200:])
            for how in ("linear", "hashed"):
                if how == "hashed":
                    o = run(f"e2fsck -fyD {x} > /tmp/fsck.log 2>&1; echo CK_RC=$?", 300)
                    check(f"{n}: e2fsck -D", re.search(r"CK_RC=[01]$", o, re.M) is not None, o.strip()[-200:])
                o = run(CMP + f"sync; H0=$(sha256sum < {x}); mount -t {ty} -o ro {x} /mnt/x; echo MNT_RC=$?; brush /tmp/list.sh /mnt/x /tmp/have; cmp /tmp/want /tmp/have && echo SAME; "
                        f"diff /tmp/want /tmp/have | head -n 4; echo DIRS=$(stat -c %h /mnt/x/many /mnt/x/sub /mnt/x/sub/deep); cat '/mnt/x/many/none' 2>&1 | head -n 1; ls -a /mnt/x/many | wc -l; umount /mnt/x; echo UM_RC=$?; H1=$(sha256sum < {x}); [ \"$H0\" = \"$H1\" ] && echo DISK_SAME", 900)
                check(f"{n} ({ty}, {how}): mounted, every file, attribute and link equals the source", "MNT_RC=0" in o and "UM_RC=0" in o and re.search(r"^SAME$", o, re.M) is not None, o.strip()[-300:])
                check(f"{n} ({how}): link counts of directories", re.search(r"^DIRS=2 3 2$", o, re.M) is not None, o.strip()[-300:])
                check(f"{n} ({how}): 1500 names listed, a missing one is ENOENT", re.search(r"^1502$", o, re.M) is not None and "No such file" in o, o.strip()[-200:])
                check(f"{n} ({how}): the disk did not change", "DISK_SAME" in o, "")
            o = run(f"mount -t {ty} -o ro {x} /mnt/x; stat -f -c 'SF %b %f %S %c %d %t' /mnt/x; umount /mnt/x; mount -t {ty} -o ro,minixdf {x} /mnt/x; stat -f -c 'MF %b' /mnt/x; umount /mnt/x; "
                    f"dumpe2fs -h {x} 2>/dev/null | grep -E '^(Block count|Free blocks|Block size|Inode count|Free inodes|Overhead clusters):'", 120)
            g = {k: int(v) for k, v in re.findall(r"^(Block count|Free blocks|Block size|Inode count|Free inodes|Overhead clusters):\s+(\d+)", o, re.M)}
            s = re.search(r"SF (\d+) (\d+) (\d+) (\d+) (\d+) (\w+)", o)
            ratio = 16384 // g.get("Block size", 1024) if n == "e4c" else 1  # blocks in a cluster (-C 16384); mke2fs picks the block size
            ok = s and len(g) >= 5 and (int(s[2]), int(s[3]), int(s[4]), int(s[5]), s[6]) == (g["Free blocks"], g["Block size"], g["Inode count"], g["Free inodes"], "ef53")
            check(f"{n}: statfs equals dumpe2fs", bool(ok), o.strip()[-300:])
            if ok and "Overhead clusters" in g:
                check(f"{n}: block count without the overhead; minixdf shows all", int(s[1]) == g["Block count"] - g["Overhead clusters"] * ratio and f"MF {g['Block count']}" in o, o.strip()[-300:])

        # ---- extended attributes and an ACL (debugfs writes them; it turns the ACL into its stored form)
        x = dev["e4"]
        o = run(CMP + "printf '\\002\\000\\000\\000\\001\\000\\006\\000\\377\\377\\377\\377\\002\\000\\004\\000\\350\\003\\000\\000\\004\\000\\004\\000\\377\\377\\377\\377\\020\\000\\004\\000\\377\\377\\377\\377\\040\\000\\000\\000\\377\\377\\377\\377' > /tmp/acl; head -c 900 /dev/urandom > /tmp/ea; "
                f"debugfs -w -R 'ea_set /tiny1 user.note hello' {x}; debugfs -w -R 'ea_set -f /tmp/ea /tiny1 trusted.blob' {x}; debugfs -w -R 'ea_set -f /tmp/acl /tiny1 system.posix_acl_access' {x}; "
                f"mount -t ext4 -o ro {x} /mnt/x; xattr -p user.note /mnt/x/tiny1; [ \"$(xattr -X trusted.blob /mnt/x/tiny1)\" = \"$(od -An -v -tx1 /tmp/ea | tr -d ' \\n')\" ] && echo BLOB_OK; echo ACL=$(xattr -X system.posix_acl_access /mnt/x/tiny1); "
                f"umount /mnt/x; mount -t ext4 -o ro,noacl,nouser_xattr {x} /mnt/x; xattr /mnt/x/tiny1 > /tmp/names; echo LIST_RC=$?; grep -c -E 'user.note|posix_acl' /tmp/names; echo NOX_END; umount /mnt/x", 120)
        check("user and trusted attributes", "hello" in o and "BLOB_OK" in o, o.strip()[-300:])
        # u::rw-, u:1000:r--, g::r--, m::r--, o::---
        check("the ACL reads as Linux shows it", "ACL=0200000001000600ffffffff02000400e803000004000400ffffffff10000400ffffffff20000000ffffffff" in o, o.strip()[-300:])
        check("noacl, nouser_xattr hide them", re.search(r"^LIST_RC=0\n0\nNOX_END", o, re.M) is not None, o.strip()[-100:])

        # ---- a log that needs recovery: our replay (memory only) against e2fsck's recovery of a copy
        x, y = dev["log"], dev["chk"]
        o = run(CMP + f"mke2fs -q -F -t ext4 -b 4096 -d /tmp/src {x}; set -- $(debugfs -R 'blocks /sub/deep/big' {x} 2>/dev/null); echo BLK=${{10}},${{11}},${{12}}; head -c 12288 /dev/urandom > /tmp/three; "
                f"printf 'jo -c\\njw -b %s,%s,%s /tmp/three\\njw -b %s /tmp/three\\njc\\n' ${{10}} ${{11}} ${{12}} ${{11}} > /tmp/j.cmd; debugfs -w -f /tmp/j.cmd {x} 2>&1 | tail -n 2; "
                f"sync; dumpe2fs -h {x} 2>/dev/null | grep -c needs_recovery; dd if={x} of={y} bs=1M 2>/dev/null; e2fsck -fy {y} > /tmp/fsck.log 2>&1; echo CK_RC=$?; sync; "
                f"H0=$(sha256sum < {x}); mount -t ext4 -o ro {x} /mnt/x; echo M1_RC=$?; brush /tmp/list.sh /mnt/x /tmp/a; umount /mnt/x; mount -t ext4 -o ro {y} /mnt/x; echo M2_RC=$?; brush /tmp/list.sh /mnt/x /tmp/b; umount /mnt/x; "
                f"cmp /tmp/a /tmp/b && echo REPLAY_SAME; cmp -s /tmp/a /tmp/want || echo DIFFERS_FROM_SOURCE; mount -t ext4 -o ro,noload {x} /mnt/x; brush /tmp/list.sh /mnt/x /tmp/c; umount /mnt/x; cmp /tmp/c /tmp/want && echo NOLOAD_OLD; "
                f"H1=$(sha256sum < {x}); [ \"$H0\" = \"$H1\" ] && echo DISK_SAME", 900)
        check("dirty log: same tree as after e2fsck's recovery", "M1_RC=0" in o and "M2_RC=0" in o and "REPLAY_SAME" in o and "DIFFERS_FROM_SOURCE" in o, o.strip()[-400:])
        check("dirty log: noload shows the old content, the disk keeps its log", "NOLOAD_OLD" in o and "DISK_SAME" in o, o.strip()[-300:])

        # ---- refusals
        x = dev["e4"]
        for opt in ("bogus", "commit=x", "errors=nonsense", "data=none", "acl=1"):
            o = run(f"mount -t ext4 -o ro,{opt} {x} /mnt/x; echo BAD_RC=$?; grep -c ' /mnt/x ' /proc/mounts", 60)
            check(f"option {opt} is refused", re.search(r"BAD_RC=[1-9]", o) is not None and re.search(r"^0$", o, re.M) is not None, o.strip()[-100:])
        o = run(f"mount -t ext4 -o ro,noatime,errors=remount-ro,data=ordered,commit=5,barrier=1,user_xattr,acl {x} /mnt/x; echo OK_RC=$?; umount /mnt/x; mount -t ext3 -o ro {x} /mnt/x; echo T3_RC=$?; mount -t ext2 -o ro {x} /mnt/x; echo T2_RC=$?; "
                f"mount -t ext4 -o ro {dev['e2']} /mnt/x; echo T4_RC=$?; umount /mnt/x", 60)
        check("the usual fstab options work", "OK_RC=0" in o, o.strip()[-200:])
        check("ext3 and ext2 refuse an ext4 volume; ext4 mounts an ext2 one", re.search(r"T3_RC=[1-9]", o) is not None and re.search(r"T2_RC=[1-9]", o) is not None and "T4_RC=0" in o, o.strip()[-200:])

        # ---- read-write request, writes, fence
        o = run(f"mount -t ext4 {x} /mnt/x; echo RW_RC=$?; grep ' /mnt/x ' /proc/mounts | cut -d' ' -f3,4; touch /mnt/x/new; echo TOUCH_RC=$?; echo x > /mnt/x/empty; echo WR_RC=$?; mkdir /mnt/x/nd; echo MK_RC=$?; rm /mnt/x/empty; echo RM_RC=$?; "
                f"mv /mnt/x/empty /mnt/x/e2; echo MV_RC=$?; chmod 000 /mnt/x/empty; echo CH_RC=$?; dd if=/dev/zero of={x} bs=4096 count=1 seek=100 2>&1 | tail -n 1; umount /mnt/x; echo UM_RC=$?", 90)
        check("read-write request ends in a read-only mount", "RW_RC=0" in o and re.search(r"ext4 ro[, ]?", o) is not None and "UM_RC=0" in o, o.strip()[-300:])
        check("create, write, mkdir, rm, mv, chmod all fail", all(re.search(f"{k}_RC=[1-9]", o) for k in ("TOUCH", "WR", "MK", "RM", "MV", "CH")), o.strip()[-300:])
        check("raw write to a mounted device is refused", re.search(r"(busy|denied|not permitted|Read-only)", o, re.I) is not None, o.strip()[-200:])

        # ---- busy and mmap
        o = run(f"mount -t ext4 -o ro {x} /mnt/x; rm -f /tmp/hold; /bin/fsmodhold mmap /mnt/x/sub/deep/big > /tmp/hold 2>&1 & HK=$!; /bin/fsmodhold wait /tmp/hold; cat /tmp/hold; umount /mnt/x; echo UM_RC=$?; kill $HK; sleep 1; umount /mnt/x; echo UM2_RC=$?", 120)
        check("a mapped file keeps the mount busy; reading through the mapping works", "READ" in o and re.search(r"UM_RC=[1-9]", o) is not None and "UM2_RC=0" in o, o.strip()[-250:])

        # ---- damage: overwritten metadata gives errors, not wrong data, a hang or a panic
        for what, cmd in (
            ("superblock checksum", "bs=1 seek=1100 count=4"), ("group descriptors", "bs=1 seek=4096 count=64"), ("2 MiB after the superblock", "bs=4096 seek=1 count=512"),
        ):
            o = run(f"dd if={x} of={dev['chk']} bs=1M 2>/dev/null; dd if=/dev/urandom of={dev['chk']} conv=notrunc {cmd} iflag=fullblock 2>/dev/null; sync; mount -t ext4 -o ro {dev['chk']} /mnt/x; echo MNT_RC=$?; "
                    "timeout 60 ls -lR /mnt/x > /dev/null 2>&1; echo LS_RC=$?; umount /mnt/x 2>/dev/null; echo DMG_END", 400)
            check(f"damage ({what}): an error, no hang", "DMG_END" in o and "LS_RC=124" not in o and (re.search(r"MNT_RC=[1-9]", o) is not None or re.search(r"LS_RC=[1-9]", o) is not None), o.strip()[-200:])

        # ---- 200x mount/umount, memory
        MEMFN = "memfree() { set -- $(grep MemFree /proc/meminfo); echo $2; }"
        o = run(f"{MEMFN}; for i in 1 2 3; do mount -t ext4 -o ro {x} /mnt/x; ls -lR /mnt/x >/dev/null; umount /mnt/x; done; m0=$(memfree); i=0; "
                f"while [ $i -lt 200 ]; do i=$((i+1)); mount -t ext4 -o ro {x} /mnt/x || break; ls /mnt/x/many >/dev/null; head -c 20000 /mnt/x/sub/deep/big >/dev/null; umount /mnt/x || break; done; m1=$(memfree); "
                "echo CYC=$i; echo DELTA_KB=$((m0-m1))", 900)
        dm = re.search(r"DELTA_KB=(-?\d+)", o)
        check("200x mount/read/umount, memory back (< 2 MiB)", "CYC=200" in o and dm is not None and int(dm.group(1)) < 2048, o.strip()[-100:])
        log = d("log", timeout=60)[1]
        bad = [l for l in log.splitlines() if re.search(BAD_LOG, l)]
        check("no panic / oops / data abort in the console log", not bad, "; ".join(bad[:3]))
        for l in [l for l in log.splitlines() if "[EXT4]" in l][:8]:
            print("    log: " + l.strip()[:190])
    finally:
        try:
            d("stop", timeout=60)
        except subprocess.TimeoutExpired:
            pass
        if not os.environ.get("EXT4RO_KEEP"):
            shutil.rmtree(tmp, ignore_errors=True)
    print(("FAIL ext4ro_" + arch + ": " + ", ".join(fails)) if fails else f"PASS ext4ro_{arch}")
    return 1 if fails else 0


if __name__ == "__main__":
    sys.exit(main())
