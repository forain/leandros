#!/usr/bin/env python3
"""fatrwtest - suite `fatrw`: writing to FAT12/16/32 and exFAT (kernel command line fat.rw=1).

The host builds images with fatimg.py. The guest mounts each read-write and creates, appends, truncates, renames (also over a file,
between directories and with a change of case only), removes, fills the volume and maps a file; it prints the sha256 of what must be
there. After a remount the guest compares, after the shutdown the host does: every volume must be marked clean and, where
the tools exist, pass fsck.fat -n / fsck.exfat -n. One volume is not unmounted: the guest is killed after an fsync, the synced file must
be complete and fsck may find lost clusters only. Without fat.rw=1 nothing changes: suite `fatro`.

FATRW_MODULE=1 (set by fatmodtest.py): the kernel has the driver as a module.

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
# sync(2) while two volumes on slow disks are being unmounted: $1 by an umount that is killed, $2 by the last close after umount -l.
LATE = TOOLS + r'''
yes killed | head -c 8000000 > "$1/late.bin"; umount "$1" & p=$!
exec 7> "$2/late.bin"; umount -l "$2" || echo "ERR umount -l"
yes lazy | head -c 8000000 >&7
sleep 0.3; kill -9 $p; exec 7>&-; sync; echo SYNCED
'''
# Volume $1 is mounted at $2 and lazily unmounted 60 times while another process appends to a file there. (For busybox sh.)
RACE = r'''
end=/tmp/race.end; f=$2/race; rm -f $end
up() { j=0; until mount -t vfat -o rw $1 $2 2>/dev/null; do j=$((j+1)); [ $j -lt 100 ] || return 1; sleep 0.1; done; }
( n=0; bad=0
  while [ ! -e $end ]; do if echo line >> $f; then n=$((n+1)); else bad=$((bad+1)); fi; done 2>/dev/null
  echo OPENS=$n; echo BAD=$bad ) & q=$!
i=0; k=0
while [ $i -lt 60 ]; do up $1 $2 && umount -l $2 >/dev/null && k=$((k+1)); i=$((i+1)); done
touch $end; wait $q; rm -f $end; echo ENDS=$k
echo BELOW=$(grep -c '^line$' $f); rm -f $f
up $1 $2; echo ABOVE=$(grep -c '^line$' $f); rm -f $f; umount $2 >/dev/null; echo UM=$?
'''
# Volume $1 is mounted at $2; 40 times an unmount that has zeros to write is killed after 0 to 195 ms, and the volume mounted again. (For busybox sh.)
KILLED = r'''
i=0; busy=0; late=0; lost=0
mount -t vfat -o rw $1 $2 || exit 1
while [ $i -lt 40 ]; do
  truncate -s 12M $2/gap; echo $i > $2/round
  umount $2 2>/dev/null & p=$!
  sleep 0.$(printf %03d $((i*5))); kill -9 $p 2>/dev/null; wait $p 2>/dev/null; r=$?
  umount $2 2>/dev/null || [ $r != 137 ] || late=$((late+1))
  if ! mount -t vfat -o rw $1 $2; then busy=$((busy+1)); n=0; until mount -t vfat -o rw $1 $2 2>/dev/null || [ $n -gt 100 ]; do sleep 0.1; n=$((n+1)); done; fi
  [ "$(cat $2/round)" = $i ] && [ "$(stat -c %s $2/gap)" = 12582912 ] || lost=$((lost+1))
  rm -f $2/gap $2/round; i=$((i+1))
done
umount $2; echo UM=$?; echo ROUNDS=$i BUSY=$busy LATE=$late LOST=$lost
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
        "latek": ("vfat", dict(ftype=32, ss=512, spc=1, size_mb=40)),
        "latel": ("vfat", dict(ftype=32, ss=512, spc=1, size_mb=40)),
    }
    imgs = {}
    for n, (ty, kw) in specs.items():
        imgs[n] = os.path.join(tmp, n + ".img")
        (fatimg.build_fat if ty == "vfat" else fatimg.build_exfat)(imgs[n], tree(), marker=("FATRO-" + n).encode(), **kw)
    slow = lambda n: ",throttling.bps-write=1000000" if n.startswith("late") else ""  # 8 MB are 8 s
    extra = " ".join(f"-drive if=none,id=fat{i},format=raw,cache=writeback,file={p}{slow(n)} -device virtio-blk-pci,drive=fat{i},disable-legacy=on" for i, (n, p) in enumerate(imgs.items()))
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
        for n, t in (("work", WORK), ("hash", HASH), ("full", FULL), ("late", LATE)):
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
        # An unmount that has zeros to write is killed: it ends, and whether it was done by then or not, the file is whole.
        m = f"mount -t vfat -o rw {dev['w32']} /mnt/x"
        # (busybox sh: brush has no `wait` for one process, and no cmp is in the image)
        sh = lambda s, t: run("/bin/busybox.static sh -c '" + s.replace("'", "'\\''") + "'", t)
        o = sh(f"{m}; truncate -s 20M /mnt/x/gap; umount /mnt/x & p=$!; sleep 0.2; kill -9 $p; wait $p; echo KILLED; umount /mnt/x; {m}; echo MNT=$?; "
                "stat -c 'SIZE %s' /mnt/x/gap; head -c 20971520 /dev/zero | /bin/busybox.static cmp - /mnt/x/gap && echo ZEROS; rm /mnt/x/gap; umount /mnt/x; echo UM=$?", 300)
        check("w32: a killed unmount loses nothing", all(x in o for x in ("KILLED", "MNT=0", "SIZE 20971520", "ZEROS", "UM=0")), o[-300:])
        # The same at every moment of the unmount. When umount(2) says that nothing is mounted there, the device can be mounted at once: the
        # killed one may still be writing in the kernel, and mount(2) waits for that. LATE: rounds in which the kill came after the mount left the table.
        script("killed", KILLED)
        o = run(f"/bin/busybox.static sh /tmp/killed.sh {dev['w32']} /mnt/x", 600)
        said = dict(re.findall(r"(ROUNDS|BUSY|LATE|LOST|UM)=(\d+)", o))
        print(f"  w32: killed unmounts: {said}")
        check("w32: a volume can be mounted again right after a killed unmount", [said.get(k) for k in ("ROUNDS", "BUSY", "LOST", "UM")] == ["40", "0", "0", "0"], o[-400:])
        # A file opened while MNT_DETACH writes the zeros keeps the mount: what is written to it afterwards is there.
        # STRAY: the unmount was done first, so the file was opened in the directory below.
        o = sh(f"{m}; echo first > /mnt/x/late; sync; truncate -s 20M /mnt/x/gap; umount -l /mnt/x & p=$!; sleep 0.05; "
                "(sleep 5; echo second) >> /mnt/x/late & q=$!; wait $p; echo UM=$?; wait $q; echo WR=$?; ls /mnt/x/late && echo STRAY; "
                f"rm -f /mnt/x/late; for i in 1 2 3 4 5 6 7 8 9; do {m} && break; sleep 1; done; cat /mnt/x/late; "
                "stat -c 'SIZE %s' /mnt/x/gap; rm /mnt/x/gap /mnt/x/late; umount /mnt/x; echo UM2=$?", 300)
        if "STRAY" in o:
            print("  SKIP w32: umount -l was done before the file was opened")
        else:
            check("w32: a file opened during umount -l is written", all(x in o for x in ("UM=0", "WR=0", "first", "second", "SIZE 20971520", "UM2=0")), o[-300:])
        # The same moment over and over: a file is opened for appending without a pause while the volume comes and goes. Each open is
        # one on the volume or in the directory below, never an error, and what was written is there.
        script("race", RACE)
        o = run(f"/bin/busybox.static sh /tmp/race.sh {dev['w32']} /mnt/x", 300)
        said = dict(re.findall(r"(OPENS|ENDS|BELOW|ABOVE|BAD|UM)=(\d+)", o))
        print(f"  w32: files opened during umount -l: {said}")
        n = {k: int(said.get(k, -1)) for k in ("OPENS", "ENDS", "BELOW", "ABOVE", "BAD", "UM")}
        check("w32: no open fails while the volume is unmounted", n["BAD"] == 0 and n["ENDS"] == 60 and n["UM"] == 0
              and n["BELOW"] > 0 and n["ABOVE"] > 0 and n["BELOW"] + n["ABOVE"] == n["OPENS"], o[-400:])
        # What sync(2) promised is on the disk when it returns, though both volumes had left the mount table. The copy of the images
        # is the power cut: without the wait most of the 8 MB would still be on their way.
        run("mkdir -p /mnt/k /mnt/l; mount -t vfat -o rw %s /mnt/k; mount -t vfat -o rw %s /mnt/l" % (dev["latek"], dev["latel"]))
        o = run("brush /tmp/late.sh /mnt/k /mnt/l", 200)
        late = {n: imgs[n] + ".cut" for n in ("latek", "latel")}
        for n, p in late.items():
            shutil.copyfile(imgs[n], p)
        check("sync during a killed umount and after umount -l returns", "SYNCED" in o and "ERR" not in o, o[-300:])
        for n, word in (("latek", b"killed\n"), ("latel", b"lazy\n")):
            if not shutil.which("mcopy"):
                print(f"  SKIP {n}: no mcopy on this host")
                continue
            out = os.path.join(tmp, n + ".bin")
            subprocess.run(["mcopy", "-n", "-i", late[n], "::/late.bin", out], env=dict(os.environ, MTOOLS_SKIP_CHECK="1"))
            got = open(out, "rb").read() if os.path.exists(out) else b""
            check(f"{n}: the file is complete on the disk when sync returns", got == (word * 8000000)[:8000000], f"{len(got)} bytes")
        # (a killed umount may have left the volume mounted)
        o = run("for i in 1 2 3 4 5 6 7 8 9; do grep -q ' /mnt/k ' /proc/mounts || break; umount /mnt/k; sleep 1; done; echo LEFT=$(grep -c ' /mnt/[kl] ' /proc/mounts)", 60)
        check("both volumes are unmounted", "LEFT=0" in o, o[-300:])
        if os.environ.get("FATRW_MODULE"):  # fatmodtest.py: the writer was fat.ko, and it can go after the last mount
            o = run("grep '^fat ' /proc/modules | cut -d' ' -f1,5; kmodctl rmmod fat; echo RM=$?")
            check("fat.ko served the mounts and unloads", "fat Live" in o and "RM=0" in o, o[-200:])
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
        if not n.startswith("cut"):
            check(f"{n}: marked clean", not dirty)
        if tool is None:
            print(f"  SKIP {n}: no fsck for {ty} on this host")
            continue
        if not n.startswith("cut"):
            p = subprocess.run([tool, "-n", imgs[n]], capture_output=True, text=True, errors="replace")
            check(f"{n}: {os.path.basename(tool)} -n", p.returncode == 0, p.stdout[-400:])
        else:
            # The driver marks a volume clean again once everything is on the disk and nothing happened for a while. On a slow host that
            # comes before the cut: then the volume must be as clean as it says, before any repair.
            if dirty:
                check(f"{n}: marked dirty after the cut", True)
            else:
                p = subprocess.run([tool, "-n", imgs[n]], capture_output=True, text=True, errors="replace")
                check(f"{n}: marked clean after the cut, and it is", p.returncode == 0, p.stdout[-400:])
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
