#!/usr/bin/env python3
"""fatrwtest - suite `fatrw`: writing to FAT12/16/32 and exFAT (kernel command line fat.rw=1).

The host builds images with fatimg.py. The guest mounts each read-write and creates, appends, truncates, renames (also over a file,
between directories and with a change of case only), removes, fills the volume and maps a file; it prints the sha256 of what must be
there. After a remount the guest compares, after the shutdown the host does: every volume must be marked clean and, where
the tools exist, pass fsck.fat -n / fsck.exfat -n. One volume is not unmounted: the guest is killed after an fsync, the synced file must
be complete and fsck may find lost clusters only. Without fat.rw=1 nothing changes: suite `fatro`.

Usage: LEANDROS_RUN_ID=<id> fatrwtest.py [x86_64|aarch64]
"""
import base64
import os
import re
import shutil
import subprocess
import sys

HERE = os.path.dirname(os.path.abspath(__file__))
REPO = os.path.abspath(os.path.join(HERE, "..", "..", ".."))
sys.path.insert(0, HERE)
import fatimg  # noqa: E402
import imgclone  # noqa: E402
from fatimg import Dir, File, Gen  # noqa: E402

DRV = [sys.executable, os.path.join(HERE, "driver.py")]

# The image has cmp and find only in busybox. Without a tool a script ends with an ERR line instead of a wrong result.
# `frename` is rename(2) and nothing else: uutils mv refuses a change of case only ("are the same file"), because both names have one
# device and inode number, as on Linux's vfat.
TOOLS = r'''
for t in cat chmod cp grep head ln ls mkdir mv rm rmdir sha256sum sort stat sync tail touch tr truncate wc dd /bin/busybox.static; do
  command -v $t >/dev/null || { echo "ERR no $t in the image"; exit 1; }
done
for t in cmp find mv; do /bin/busybox.static --list | grep -qx $t || { echo "ERR no $t in busybox"; exit 1; }; done
cmp() { /bin/busybox.static cmp "$@"; }
find() { /bin/busybox.static find "$@"; }
frename() { /bin/busybox.static mv "$1" "$2"; }
'''
# Runs in the guest: $1 = mount point. Prints ERR lines for what went wrong, the hashes of the tree at the end.
WORK = TOOLS + r'''
cd "$1" || { echo "ERR cd"; exit 1; }
err() { echo "ERR $*"; }
mkdir "New Folder" "New Folder/inner" || err mkdir
head -c 300000 /dev/urandom > "New Folder/A long name with spaces.bin" || err write
cp "New Folder/A long name with spaces.bin" copy.bin || err cp
cmp "New Folder/A long name with spaces.bin" copy.bin || err cmp
for i in 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 19 20; do echo "line $i" >> append.txt || err append; done
[ "$(wc -l < append.txt)" = 20 ] || err "append lost lines"
[ "$(cat APPEND.TXT | wc -l)" = 20 ] || err "other spelling"
truncate -s 100 copy.bin || err "truncate down"
truncate -s 70000 copy.bin || err "truncate up"
[ "$(tail -c 60000 copy.bin | tr -d '\000' | wc -c)" = 0 ] || err "old data after a truncate"
h=$(sha256sum < copy.bin); i=$(stat -c %i copy.bin)
frename copy.bin Copy.BIN || err "case rename"
ls | grep -qx Copy.BIN || err "case rename not shown"
ls | grep -qx copy.bin && err "case rename: the old spelling is still there"
[ "$(ls | grep -ic '^copy.bin$')" = 1 ] || err "case rename: $(ls | grep -ic '^copy.bin$') entries"
[ "$(sha256sum < Copy.BIN)" = "$h" ] && [ "$(sha256sum < copy.bin)" = "$h" ] || err "case rename: content"
[ "$(stat -c %i Copy.BIN)" = "$i" ] || err "case rename: another inode"
echo target > target.txt; echo source > source.txt
mv source.txt target.txt || err "rename over"
[ "$(cat target.txt)" = source ] || err "rename over content"
[ -e source.txt ] && err "source still there"
mv "New Folder/inner" moved || err "move dir"
touch moved/x && rm moved/x && rmdir moved || err "rmdir"
rmdir "New Folder" 2>/dev/null && err "rmdir of a full directory"
rm target.txt; [ -e TARGET.TXT ] && err "stale name"
echo again > TARGET.TXT; [ "$(cat target.txt)" = again ] || err "create after remove"
ln append.txt hard 2>/dev/null && err "hard link"
ln -s append.txt soft 2>/dev/null && err "symlink"
touch "a:b" 2>/dev/null && err "bad name"
chmod a-w append.txt; [ -w append.txt ] && [ "$(stat -c %a append.txt)" != 555 ] && err "read-only bit"
chmod a+w append.txt
touch -d '2021-03-04 05:06:08' append.txt; [ "$(stat -c %Y append.txt)" = 1614834368 ] || err "mtime $(stat -c %Y append.txt)"
mkdir many; i=0; while [ $i -lt 300 ]; do echo $i > "many/a longer name for number $i.txt" || { err "many $i"; break; }; i=$((i+1)); done
rm many/*7.txt || err "rm many"
[ "$(ls many | wc -l)" = 270 ] || err "many: $(ls many | wc -l)"
exec 7<>"kept open"; echo "still here" >&7; rm "kept open"; echo "and here" >&7 || err "write to an unlinked file"; exec 7>&-
f0=$(stat -f -c %f .); head -c 200000 /dev/zero > z; rm z; sync; f1=$(stat -f -c %f .); [ "$f0" = "$f1" ] || err "free count $f0 $f1"
sync || err sync
'''
HASH = TOOLS + r'''cd "$1" || exit 1; find . -type f -exec sha256sum {} + | sort -k 2; echo ==HASHED=='''
FULL = TOOLS + r'''
cd "$1" || exit 1
dd if=/dev/zero of=fill bs=64k 2>/dev/null && echo "ERR the volume was never full"
[ "$(stat -f -c %f .)" -lt 4 ] || echo "ERR full at $(stat -f -c %f .)"
echo x > small.txt 2>/dev/null
rm fill small.txt; echo works > after.txt || echo "ERR no room after rm"
sync; rm after.txt; sync
'''


def tree():
    return {
        "HELLO.TXT": File(b"hello world\n"),
        "Long File Name With Spaces.txt": File(b"long name\n" * 500),
        "frag.bin": File(Gen(90000, b"fr"), frag=True),
        "sub": Dir({"in side.txt": File(b"inside\n")}),
    }


def main():
    arch = sys.argv[1] if len(sys.argv) > 1 else os.environ.get("LEANDROS_TEST_ARCH", "x86_64")
    rid = os.environ.get("LEANDROS_RUN_ID", "x").replace("/", "_")
    tmp = os.path.join(REPO, f"fatrw-{rid}")
    shutil.rmtree(tmp, ignore_errors=True)
    os.makedirs(tmp)
    fails = []

    def check(name, ok, detail=""):
        print(f"  {'ok  ' if ok else 'FAIL'} {name} {detail if not ok else ''}", flush=True)
        if not ok:
            fails.append(name)

    specs = {
        "w12": ("vfat", dict(ftype=12, ss=512, spc=4, size_mb=6)),
        "w16": ("vfat", dict(ftype=16, ss=512, spc=4, size_mb=32)),
        "w32": ("vfat", dict(ftype=32, ss=512, spc=1, size_mb=40)),
        "wx": ("exfat", dict(ss=512, spc=8, size_mb=32)),
        "cut32": ("vfat", dict(ftype=32, ss=512, spc=1, size_mb=40)),
        "cutx": ("exfat", dict(ss=512, spc=8, size_mb=32)),
    }
    imgs = {}
    for n, (ty, kw) in specs.items():
        imgs[n] = os.path.join(tmp, n + ".img")
        (fatimg.build_fat if ty == "vfat" else fatimg.build_exfat)(imgs[n], tree(), marker=("FATRO-" + n).encode(), **kw)
    extra = " ".join(f"-drive if=none,id=fat{i},format=raw,cache=writeback,file={p} -device virtio-blk-pci,drive=fat{i},disable-legacy=on" for i, p in enumerate(imgs.values()))
    boot = os.path.join(tmp, "boot.img")
    src = os.path.join(REPO, f"leandros-limine-{arch}.img")
    if subprocess.run([*imgclone.CPC, src, boot]).returncode != 0:
        shutil.copyfile(src, boot)
    subprocess.run([os.path.join(REPO, "scripts", "set-image-cmdline.sh"), boot, "fat.rw=1"], check=True, stdout=subprocess.DEVNULL)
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

    def hashes(o):
        return sorted(re.findall(r"^([0-9a-f]{64})  \./(.*)$", o, re.M), key=lambda x: x[1])

    try:
        if d("start", arch, timeout=400)[0] or d("login", "root", "root", "180", timeout=400)[0]:
            print("FAIL fatrw: boot or login")
            return 1
        o = run("for x in /dev/vd?; do echo \"DEVMARK $x $(head -c 414 $x 2>/dev/null | tail -c 14 | tr -d '\\000')\"; done")
        dev = {m.group(2): m.group(1) for m in re.finditer(r"DEVMARK (/dev/vd\w) FATRO-(\w+)", o)}
        check("all images show up as block devices", set(dev) == set(imgs), str(sorted(dev)))
        if set(dev) != set(imgs):
            return 1
        for n, t in (("work", WORK), ("hash", HASH), ("full", FULL)):
            script(n, t)
        run("mkdir -p /mnt/x")
        for n in ("w12", "w16", "w32", "wx"):
            ty = specs[n][0]
            m = f"mount -t {ty} -o rw {dev[n]} /mnt/x"
            o = run(f"{m}; echo MNT=$?; grep ' /mnt/x ' /proc/mounts; brush /tmp/work.sh /mnt/x; brush /tmp/hash.sh /mnt/x; umount /mnt/x; echo UM=$?", 600)
            check(f"{n}: mounted read-write", "MNT=0" in o and re.search(r"/mnt/x \w+ rw", o) is not None, o[-300:])
            errs = re.findall(r"^ERR .*$", o, re.M)
            check(f"{n}: file operations", not errs and "UM=0" in o, "; ".join(errs) or o[-300:])
            h1 = hashes(o)
            o = run(f"{m}; brush /tmp/hash.sh /mnt/x; brush /tmp/full.sh /mnt/x; brush /tmp/hash.sh /mnt/x; mount -o remount,ro /mnt/x; echo RO=$?; umount /mnt/x; echo UM=$?", 900)
            a, _, b = o.partition("==HASHED==")
            check(f"{n}: same files after a new mount ({len(h1)})", len(h1) > 270 and hashes(a) == h1)
            errs = re.findall(r"^ERR .*$", o, re.M)
            check(f"{n}: full volume, then the same files again", not errs and hashes(b) == h1 and "RO=0" in o and "UM=0" in o, "; ".join(errs) or o[-300:])
        run("mkdir -p /mnt/a /mnt/b; mount -t vfat -o rw %s /mnt/a; mount -t exfat -o rw %s /mnt/b" % (dev["cut32"], dev["cutx"]))
        o = run("for m in /mnt/a /mnt/b; do head -c 500000 /dev/urandom > $m/synced.bin; sync; sha256sum $m/synced.bin; "
                "for i in 1 2 3 4 5 6 7 8 9; do head -c 60000 /dev/urandom > $m/unsynced$i; done; rm $m/HELLO.TXT; done; echo CUT", 300)
        cut = {p: h for h, p in re.findall(r"([0-9a-f]{64})  /mnt/(\w)/synced.bin", o)}
        check("two volumes written and left mounted", len(cut) == 2, o[-300:])
        log = d("log", timeout=60)[1]
        bad = [l for l in log.splitlines() if re.search(r"panic|PANIC|Oops|Data abort|Unhandled|no more changes", l)]
        check("no panic, no write error in the console log", not bad, "; ".join(bad[:3]))
    finally:
        try:
            d("stop", timeout=60)
        except subprocess.TimeoutExpired:
            pass
    for n, (ty, _) in specs.items():
        tool = shutil.which("fsck.fat" if ty == "vfat" else "fsck.exfat")
        with open(imgs[n], "rb") as f:
            boot = f.read(512)
        dirty = boot[106] & 2 if ty == "exfat" else boot[65 if specs[n][1]["ftype"] == 32 else 37] & 1
        if n.startswith("w"):
            check(f"{n}: marked clean", not dirty)
        if tool is None:
            print(f"  SKIP {n}: no fsck for {ty} on this host")
            continue
        if n.startswith("w"):
            p = subprocess.run([tool, "-n", imgs[n]], capture_output=True, text=True, errors="replace")
            check(f"{n}: {os.path.basename(tool)} -n", p.returncode == 0, p.stdout[-400:])
        else:
            check(f"{n}: marked dirty after the cut", bool(dirty))
            subprocess.run([tool, "-y" if ty == "exfat" else "-a", imgs[n]], capture_output=True)
            p = subprocess.run([tool, "-n", imgs[n]], capture_output=True, text=True, errors="replace")
            check(f"{n}: repaired in one run", p.returncode == 0, p.stdout[-400:])
            if ty == "vfat" and shutil.which("mcopy"):
                out = os.path.join(tmp, "synced")
                subprocess.run(["mcopy", "-n", "-i", imgs[n], "::/synced.bin", out], env=dict(os.environ, MTOOLS_SKIP_CHECK="1"))
                import hashlib
                with open(out, "rb") as f:
                    check(f"{n}: the synced file is complete", hashlib.sha256(f.read()).hexdigest() == cut.get("a"))
    if not os.environ.get("FATRW_KEEP"):
        shutil.rmtree(tmp, ignore_errors=True)
    print(("FAIL fatrw_" + arch + ": " + ", ".join(fails)) if fails else f"PASS fatrw_{arch}")
    return 1 if fails else 0


if __name__ == "__main__":
    sys.exit(main())
