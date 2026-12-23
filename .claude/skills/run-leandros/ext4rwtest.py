#!/usr/bin/env python3
"""ext4rwtest - suite `ext4rw`: writing to ext4 (kernel command line ext4.rw=1).

The host attaches blank disks; the guest makes ext4 volumes on them (1 and 4 KiB blocks, with and without metadata checksums) and mounts
them read-write: files, directories of several thousand names, links, renames, truncates, sparse files, mappings, attributes, ACLs, special files,
a full volume. After each unmount `e2fsck -fn` in the guest must find nothing and a new mount must show the same files. One volume is not
unmounted: the guest is killed after a sync; the host's e2fsck must recover the journal without a repair and find the synced file. An ext3
volume and a request without the feature stay read-only (EROFS). Without ext4.rw=1 nothing changes: suite `ext4ro`.

Usage: LEANDROS_RUN_ID=<id> ext4rwtest.py [x86_64|aarch64]
"""
import base64
import hashlib
import os
import re
import shutil
import subprocess
import sys

HERE = os.path.dirname(os.path.abspath(__file__))
REPO = os.path.abspath(os.path.join(HERE, "..", "..", ".."))
sys.path.insert(0, HERE)
import imgclone  # noqa: E402

DRV = [sys.executable, os.path.join(HERE, "driver.py")]
MIB = 64
VOLS = {
    "e4": "-t ext4 -b 4096 -J size=4",
    "e1": "-t ext4 -b 1024 -J size=1",
    "en": "-t ext4 -b 1024 -J size=1 -O ^metadata_csum,uninit_bg",
    "cut": "-t ext4 -b 4096 -J size=4",
    "e3": "-t ext3 -b 4096",
}

# The image has cmp and fallocate only in busybox, and for attributes and ACLs only its own `xattr` (-w text, -W and -X hexadecimal).
# Without a tool a script ends with an ERR line instead of a wrong result.
TOOLS = r'''
for t in chgrp chown cmp fallocate find sha256sum sort stat; do /bin/busybox.static --list | grep -qx $t || { echo "ERR no $t in busybox"; exit 1; }; done
for t in cat chgrp chmod chown cp dd grep head ln ls mkdir mknod mv readlink rm rmdir stat sync tail touch tr truncate wc /bin/xattr; do
  command -v $t >/dev/null || { echo "ERR no $t in the image"; exit 1; }
done
cmp() { /bin/busybox.static cmp "$@"; }
fallocate() { /bin/busybox.static fallocate "$@"; }
'''
# Runs in the guest: $1 = mount point. Prints ERR lines for what went wrong.
WORK = TOOLS + r'''
cd "$1" || { echo "ERR cd"; exit 1; }
err() { echo "ERR $*"; }
mkdir -p dir/inner || err mkdir
head -c 3000000 /dev/urandom > dir/big || err write
cp dir/big copy || err cp
cmp dir/big copy || err cmp
i=0; while [ $i -lt 20 ]; do echo "line $i" >> append || err append; i=$((i+1)); done
[ "$(wc -l < append)" = 20 ] || err "append lost lines"
truncate -s 100 copy && truncate -s 70000 copy || err truncate
[ "$(tail -c 60000 copy | tr -d '\000' | wc -c)" = 0 ] || err "old data after a truncate"
echo data | dd of=sparse bs=1 seek=5000000 2>/dev/null
[ "$(stat -c %s sparse)" = 5000005 ] && [ "$(stat -c %b sparse)" -lt 100 ] || err "sparse $(stat -c '%s %b' sparse)"
echo target > target; echo source > source; mv source target || err "rename over"
[ "$(cat target)" = source ] && [ ! -e source ] || err "rename over content"
mv dir/inner moved && touch moved/x && rm moved/x && rmdir moved || err "move and remove a directory"
rmdir dir 2>/dev/null && err "rmdir of a full directory"
mkdir a a/b; mv a a/b/c 2>/dev/null && err "a directory into itself"
ln append hard && [ "$(stat -c %h append)" = 2 ] || err "hard link"
ln -s append soft && [ "$(cat soft)" = "$(cat append)" ] || err symlink
L=$(printf 'x/%.0s' 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 19 20 21 22 23 24 25 26 27 28 29 30 31 32 33 34 35 36 37 38 39 40)
ln -s "$L" longlink && [ "$(readlink longlink)" = "$L" ] || err "long symlink"
mknod fifo p && mknod chr c 300 70000 && [ "$(stat -c '%t %T' chr)" = "12c 11170" ] || err "special files $(stat -c '%t %T' chr)"
chmod 4751 append; chown 1000:100000 append; [ "$(stat -c '%a %u %g' append)" = "751 1000 100000" ] || [ "$(stat -c '%a %u %g' append)" = "4751 1000 100000" ] || err "owner $(stat -c '%a %u %g' append)"
touch -d '2101-03-04 05:06:08' soft append; [ "$(stat -c %Y append)" = 4139355968 ] || err "mtime $(stat -c %Y append)"
xattr -w user.note "some text" append && [ "$(xattr -p user.note append)" = "some text" ] || err xattr
mkdir g; chgrp 100 g; chmod 2775 g; touch g/f; mkdir g/d; [ "$(stat -c '%g %a' g/d)" = "100 2755" ] && [ "$(stat -c %g g/f)" = 100 ] || err "set-gid directory $(stat -c '%g %a' g/d)"
# u::rwx, u:1000:rwx, g::r-x, m::rwx, o::r-x
A=0200000001000700ffffffff02000700e803000004000500ffffffff10000700ffffffff20000500ffffffff
xattr -W system.posix_acl_default $A g && mkdir g/e && [ "$(xattr -X system.posix_acl_default g/e | tr 'A-F' 'a-f')" = $A ] || err "default ACL"
mkdir many; i=0; while [ $i -lt 3000 ]; do : > "many/a rather long name for number $i" || { err "many $i"; break; }; i=$((i+1)); done
rm many/*7 || err "rm many"
[ "$(ls many | wc -l)" = 2700 ] || err "many: $(ls many | wc -l)"
exec 7<>kept; echo "still here" >&7; rm kept; echo "and here" >&7 || err "write to an unlinked file"; exec 7>&-
fallocate -l 2000000 pre && [ "$(tr -d '\000' < pre | wc -c)" = 0 ] || err fallocate
sync; f0=$(stat -f -c %f .); head -c 200000 /dev/urandom > z; sync; rm z; sync; f1=$(stat -f -c %f .); [ "$f0" = "$f1" ] || err "free count $f0 $f1"
sync || err sync
'''
LIST = TOOLS + r'''B=/bin/busybox.static; cd "$1" || exit 9
{ $B find . -type f -exec $B sha256sum {} + | $B sort -k2
$B find . -mindepth 1 ! -type d -exec $B stat -c '%n %f %u %g %h %s %Y %t %T' {} + | $B sort
$B find . -mindepth 1 -type d -exec $B stat -c '%n %f %u %g %h' {} + | $B sort; } | $B sha256sum | $B sed 's/^/TREE /'
echo COUNT=$($B find . | $B wc -l)
'''
FULL = TOOLS + r'''
cd "$1" || exit 1
dd if=/dev/zero of=fill bs=64k 2>/dev/null && echo "ERR the volume was never full"
[ "$(stat -c %s fill)" -gt 20000000 ] || echo "ERR full at $(stat -c %s fill)"
sync || echo "ERR sync of a full volume"
[ "$(tr -d '\000' < fill | wc -c)" = 0 ] || echo "ERR content of the full file"
rm fill; echo works > after || echo "ERR no room after rm"
sync; rm after; sync
'''


def main():
    arch = sys.argv[1] if len(sys.argv) > 1 else os.environ.get("LEANDROS_TEST_ARCH", "x86_64")
    rid = os.environ.get("LEANDROS_RUN_ID", "x").replace("/", "_")
    tmp = os.path.join(REPO, f"ext4rw-{rid}")
    shutil.rmtree(tmp, ignore_errors=True)
    os.makedirs(tmp)
    fails = []

    def check(name, ok, detail=""):
        print(f"  {'ok  ' if ok else 'FAIL'} {name} {detail if not ok else ''}", flush=True)
        if not ok:
            fails.append(name)

    imgs = {}
    for n in VOLS:
        imgs[n] = os.path.join(tmp, n + ".img")
        with open(imgs[n], "wb") as f:
            f.write(b"EXT4RW-" + n.encode() + b"\n")
            f.truncate(MIB << 20)
    extra = " ".join(f"-drive if=none,id=ext{i},format=raw,cache=writeback,file={p} -device virtio-blk-pci,drive=ext{i},disable-legacy=on" for i, p in enumerate(imgs.values()))
    boot = os.path.join(tmp, "boot.img")
    src = os.path.join(REPO, f"leandros-limine-{arch}.img")
    if subprocess.run([*imgclone.CPC, src, boot]).returncode != 0:
        shutil.copyfile(src, boot)
    subprocess.run([os.path.join(REPO, "scripts", "set-image-cmdline.sh"), boot, "ext4.rw=1"], check=True, stdout=subprocess.DEVNULL)
    env = dict(os.environ, LEANDROS_RUN_ID=rid, LEANDROS_DISK_IMAGE=boot, LEANDROS_QEMU_EXTRA=extra)

    def d(*a, timeout=300):
        p = subprocess.run(DRV + list(a), capture_output=True, text=True, errors="replace", timeout=timeout, env=env, cwd=REPO)
        return p.returncode, p.stdout + p.stderr

    def run(cmd, to=120):
        o = d("run", cmd, str(to), timeout=to + 60)[1]
        return "\n".join(l for l in o.splitlines() if not re.match(r"^\[\s*\d+\.\d+\]", l)).replace("\r", "")

    def script(name, text):
        b = base64.b64encode(text.encode()).decode()
        run(f"rm -f /tmp/{name}.b64")
        for i in range(0, len(b), 900):
            run(f"printf %s '{b[i:i + 900]}' >> /tmp/{name}.b64")
        run(f"base64 -d /tmp/{name}.b64 > /tmp/{name}.sh")

    cut = None
    try:
        if d("start", arch, timeout=400)[0] or d("login", "root", "root", "180", timeout=400)[0]:
            print("FAIL ext4rw: boot or login")
            return 1
        o = run("for x in /dev/vd?; do echo \"DEVMARK $x $(head -n 1 $x 2>/dev/null | head -c 20 | tr -d '\\000')\"; done")
        dev = {m.group(2): m.group(1) for m in re.finditer(r"DEVMARK (/dev/vd\w) EXT4RW-(\w+)", o)}
        check("all blank disks show up", set(dev) == set(imgs), str(sorted(dev)))
        if set(dev) != set(imgs):
            return 1
        for n, t in (("work", WORK), ("list", LIST), ("full", FULL)):
            script(n, t)
        run("mkdir -p /mnt/x")
        for n, args in VOLS.items():
            o = run(f"mke2fs -q -F {args} {dev[n]}; echo MK=$?", 300)
            check(f"{n}: mke2fs {args}", "MK=0" in o, o[-200:])
        for n in ("e4", "e1", "en"):
            m = f"mount -t ext4 -o rw {dev[n]} /mnt/x"
            fsck = f"e2fsck -fn {dev[n]} > /tmp/ck 2>&1; echo CK=$?; grep '? no' /tmp/ck | head -n 5"
            o = run(f"{m}; echo MNT=$?; grep ' /mnt/x ' /proc/mounts; brush /tmp/work.sh /mnt/x; brush /tmp/list.sh /mnt/x; umount /mnt/x; echo UM=$?; {fsck}", 900)
            check(f"{n}: mounted read-write", "MNT=0" in o and re.search(r"/mnt/x ext4 rw", o) is not None, o[-300:])
            errs = re.findall(r"^ERR .*$", o, re.M)
            check(f"{n}: file operations", not errs and "UM=0" in o, "; ".join(errs) or o[-300:])
            check(f"{n}: e2fsck -fn after the unmount", "CK=0" in o, o[-400:])
            t1 = re.search(r"^TREE (\w+)", o, re.M)
            count = re.search(r"COUNT=(\d+)", o)
            o = run(f"{m}; brush /tmp/list.sh /mnt/x; brush /tmp/full.sh /mnt/x; mount -o remount,ro /mnt/x; echo RO=$?; brush /tmp/list.sh /mnt/x; umount /mnt/x; echo UM=$?; {fsck}", 900)
            t2 = re.findall(r"^TREE (\w+)", o, re.M)
            check(f"{n}: same files after a new mount", t1 is not None and int(count.group(1)) > 2700 and t2[:1] == [t1.group(1)], o[-300:])
            errs = re.findall(r"^ERR .*$", o, re.M)
            check(f"{n}: full volume, then the same files again", not errs and len(t2) == 2 and t2[1] == t2[0] and "RO=0" in o and "UM=0" in o, "; ".join(errs) or o[-300:])
            check(f"{n}: e2fsck -fn after the full volume", "CK=0" in o, o[-400:])
        o = run(f"mount -t ext3 -o rw {dev['e3']} /mnt/x; grep ' /mnt/x ' /proc/mounts; touch /mnt/x/f; umount /mnt/x; echo END")
        check("ext3 is not mounted read-write", re.search(r"/mnt/x ext3 rw", o) is None and "END" in o, o[-300:])
        o = run(f"mount -t ext4 -o rw {dev['cut']} /mnt/x; echo gone > /mnt/x/gone; sync; head -c 5000000 /dev/urandom > /mnt/x/synced; rm /mnt/x/gone; sync; sha256sum /mnt/x/synced; "
                "i=0; while [ $i -lt 200 ]; do head -c 30000 /dev/urandom > /mnt/x/late$i; i=$((i+1)); done; echo CUT", 300)
        cut = re.search(r"([0-9a-f]{64})  /mnt/x/synced", o)
        check("a volume written and left mounted", cut is not None and "CUT" in o, o[-300:])
        log = d("log", timeout=60)[1]
        bad = [l for l in log.splitlines() if re.search(r"panic|PANIC|Oops|Data abort|Unhandled|no more changes", l)]
        check("no panic, no write error in the console log", not bad, "; ".join(bad[:3]))
    finally:
        try:
            d("stop", timeout=60)
        except subprocess.TimeoutExpired:
            pass
    if shutil.which("e2fsck") is None or shutil.which("debugfs") is None:
        print("  SKIP no e2fsprogs on this host: the cut volume is not checked")
    elif cut:
        p = subprocess.run(["e2fsck", "-fy", imgs["cut"]], capture_output=True, text=True, errors="replace", env=dict(os.environ, LC_ALL="C"))
        check("the cut volume needs its journal and no repair", p.returncode <= 1 and "recovering journal" in p.stdout + p.stderr and "? yes" not in p.stdout, p.stdout[-400:])
        out = os.path.join(tmp, "synced")
        subprocess.run(["debugfs", "-R", f"dump /synced {out}", imgs["cut"]], capture_output=True)
        with open(out, "rb") as f:
            check("the synced file is complete", cut is not None and hashlib.sha256(f.read()).hexdigest() == cut.group(1))
        p = subprocess.run(["debugfs", "-R", "stat /gone", imgs["cut"]], capture_output=True, text=True, errors="replace")
        check("the removed file stays removed", "not found" in p.stdout + p.stderr)
    if not os.environ.get("EXT4RW_KEEP"):
        shutil.rmtree(tmp, ignore_errors=True)
    print(("FAIL ext4rw_" + arch + ": " + ", ".join(fails)) if fails else f"PASS ext4rw_{arch}")
    return 1 if fails else 0


if __name__ == "__main__":
    sys.exit(main())
