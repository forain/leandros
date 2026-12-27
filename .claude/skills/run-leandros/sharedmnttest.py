#!/usr/bin/env python3
"""sharedmnttest - suite `sharedmnt`: one volume at several mount points (kernel command line fs.sharedmnt=1, here with vfat and exfat).

The host builds images with fatimg.py. A second mount of a mounted device shows the volume that is there: same files, same device
number, flags of its own; with the other of `ro` and `rw` it is EBUSY. umount of the first mount leaves the others, also with files
open through them, and is EBUSY for a file opened through itself; a remount is for the volume. With the last mount the device is
free, and the image is marked clean. Without the option the second mount is EBUSY.

Usage: LEANDROS_RUN_ID=<id> sharedmnttest.py [x86_64|aarch64]
"""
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
from fatimg import File  # noqa: E402

DRV = [sys.executable, os.path.join(HERE, "driver.py")]
IMGS = {"sv": "vfat", "sx": "exfat"}


def main():
    arch = sys.argv[1] if len(sys.argv) > 1 else os.environ.get("LEANDROS_TEST_ARCH", "x86_64")
    rid = os.environ.get("LEANDROS_RUN_ID", "x").replace("/", "_")
    tmp = os.path.join(REPO, f"sharedmnt-{rid}")
    shutil.rmtree(tmp, ignore_errors=True)
    os.makedirs(tmp)
    fails = []

    def check(name, ok, detail="", show=400):
        print(f"  {'ok  ' if ok else 'FAIL'} {name} {detail[-show:] if not ok else ''}", flush=True)
        if not ok:
            fails.append(name)

    imgs = {n: os.path.join(tmp, n + ".img") for n in IMGS}
    for n, p in imgs.items():
        kw = dict(ftype=32, ss=512, spc=1, size_mb=40) if IMGS[n] == "vfat" else dict(ss=512, spc=8, size_mb=32)
        (fatimg.build_fat if IMGS[n] == "vfat" else fatimg.build_exfat)(p, {"hello.txt": File(b"hello\n")}, marker=("FATRO-" + n).encode(), **kw)
    extra = " ".join(f"-drive if=none,id=sh{i},format=raw,cache=writeback,file={p} -device virtio-blk-pci,drive=sh{i},disable-legacy=on" for i, p in enumerate(imgs.values()))
    src = os.path.join(REPO, f"leandros-limine-{arch}.img")

    def boot(cmdline, part):
        img = os.path.join(tmp, "boot.img")
        if os.path.exists(img):
            os.unlink(img)
        if subprocess.run([*imgclone.CPC, src, img]).returncode != 0:
            shutil.copyfile(src, img)
        subprocess.run([os.path.join(REPO, "scripts", "set-image-cmdline.sh"), img, cmdline], check=True, stdout=subprocess.DEVNULL)
        env = dict(os.environ, LEANDROS_RUN_ID=rid, LEANDROS_DISK_IMAGE=img, LEANDROS_QEMU_EXTRA=extra)

        def d(*a, timeout=300):
            p = subprocess.run(DRV + list(a), capture_output=True, text=True, errors="replace", timeout=timeout, env=env, cwd=REPO)
            return p.returncode, p.stdout + p.stderr

        def sh(s, to=120):
            o = d("run", "/bin/busybox.static sh -c '" + s.replace("'", "'\\''") + "'", str(to), timeout=to + 60)[1]
            return "\n".join(l for l in o.splitlines() if not re.match(r"^\[\s*\d+\.\d+\]", l)).replace("\r", "")

        try:
            if d("start", arch, timeout=400)[0] or d("login", "root", "root", "180", timeout=400)[0]:
                check(f"boot and login ({cmdline})", False)
                return
            o = sh("for x in /dev/vd?; do echo \"DEVMARK $x $(head -c 414 $x 2>/dev/null | tail -c 14 | tr -d \"\\000\")\"; done; mkdir -p /mnt/a /mnt/b /mnt/c; touch /mnt/file")
            dev = {m.group(2): m.group(1) for m in re.finditer(r"DEVMARK (/dev/vd\w) FATRO-(\w+)", o)}
            check("the images are there", set(dev) == set(imgs), o)
            if set(dev) == set(imgs):
                part(sh, dev)
            bad = [l for l in d("log", timeout=60)[1].splitlines() if re.search(r"panic|PANIC|Oops|Data abort|Unhandled", l)]
            check("no panic in the console log", not bad, "; ".join(bad[:3]))
        finally:
            try:
                d("stop", timeout=60)
            except subprocess.TimeoutExpired:
                pass

    def shared(sh, dev):
        for n, ty in IMGS.items():
            m = f"mount -t {ty} -o rw {dev[n]}"
            o = sh(f"{m} /mnt/a; echo A=$?; {m} -o noexec /mnt/b; echo B=$?; echo new > /mnt/b/x; cat /mnt/a/x; echo DEV $(stat -c %d /mnt/a) $(stat -c %d /mnt/b); "
                   f"grep ' /mnt/[ab] ' /proc/mounts; mount -t {ty} -o ro {dev[n]} /mnt/c; echo RO=$?; {m} /mnt/file; echo FILE=$?")
            check(f"{n}: two mounts, one volume", "A=0" in o and "B=0" in o and re.search(r"^new$", o, re.M) is not None and re.search(r"DEV (\d+) \1$", o, re.M) is not None, o)
            check(f"{n}: each has its line and its flags", re.search(rf"^{dev[n]} /mnt/a {ty} rw(?!.*noexec)", o, re.M) is not None and re.search(rf"^{dev[n]} /mnt/b {ty} rw.*noexec", o, re.M) is not None, o)
            check(f"{n}: refused read-only and on a file", re.search(r"RO=[1-9]", o) is not None and re.search(r"FILE=[1-9]", o) is not None, o)
            # A mount namespace of its own shows the instance it made, no other one.
            o = sh(f"/bin/busybox.static unshare -m {m} /mnt/c; echo NS=$?; grep -c '^{dev[n]} ' /proc/mounts")
            check(f"{n}: refused in another mount namespace, nothing left behind", re.search(r"NS=[1-9]\d*\s+2$", o, re.M) is not None, o)
            o = sh("mount -o remount,ro /mnt/b; echo R=$?; echo n > /mnt/a/y 2>/dev/null && echo WROTE; grep -c ' /mnt/[ab] [a-z]* ro' /proc/mounts; umount /mnt/b; echo UB=$?; umount /mnt/a; echo UA=$?")
            check(f"{n}: umount of the second, then the first", "UB=0" in o and "UA=0" in o, o)
            o = sh(f"{m} /mnt/a; {m} /mnt/b; exec 7<>/mnt/a/x; umount /mnt/a; echo OWN=$?; exec 7>&-; exec 8<>/mnt/b/x; umount /mnt/a; echo FIRST=$?; ls /mnt/a | wc -l; echo late >&8; "
                   "umount /mnt/b; echo LAST=$?; exec 8>&-; cat /mnt/b/x; grep -c ' /mnt/[ab] ' /proc/mounts; umount /mnt/b; echo END=$?")
            check(f"{n}: a file keeps the mount it was opened through", re.search(r"OWN=[1-9]", o) is not None and "FIRST=0" in o and re.search(r"LAST=[1-9]", o) is not None, o)
            check(f"{n}: the second mount takes the place of the first", re.search(r"^late\s+1$", o, re.M) is not None and "END=0" in o, o)
            o = sh(f"{m} /mnt/a; {m} /mnt/b; exec 7<>/mnt/a/x; umount -l /mnt/a; echo L=$?; echo lazy >&7; exec 7>&-; cat /mnt/b/x; umount /mnt/b; echo E=$?")
            check(f"{n}: umount -l of the first", all(x in o for x in ("L=0", "lazy", "E=0")), o)
            # Mounts and unmounts of one volume at once: none is lost, none stays behind, and the device is free at the end.
            # A loss is told with what a second look says: the error, the directory, the mounts, and whether the file is there later.
            lost = ("lost() { e=$(stat -c %d:%i $1/hello.txt 2>&1); echo LOST $1 round $2 stat: $e; echo dir: $(stat -c %d:%i $1 2>&1) holds: $(ls -a $1 2>&1); "
                    "grep \" /mnt/[abc] \" /proc/mounts; sleep 1; if [ -e $1/hello.txt ]; then echo $1 there after 1 s; else echo $1 still not there; fi; }; ")
            o = sh(lost + f"w() {{ i=0; k=0; while [ $i -lt 60 ]; do if {m} $1 2>/dev/null; then [ -e $1/hello.txt ] || lost $1 $i; until umount $1 2>/dev/null; do k=$((k+1)); [ $k -lt 5000 ] || break; done; fi; i=$((i+1)); done; }}; "
                   f"w /mnt/a & w /mnt/b & w /mnt/c & wait; echo LEFT=$(grep -c ' /mnt/[abc] ' /proc/mounts); {m} /mnt/a; echo AGAIN=$?; umount /mnt/a; echo U=$?", 400)
            check(f"{n}: three at once, 60 times", all(x in o for x in ("LEFT=0", "AGAIN=0", "U=0")) and "LOST" not in o, o, 4000)
            o = sh(f"dd if={dev[n]} of=/tmp/s bs=512 count=1 2>/dev/null; dd if=/tmp/s of={dev[n]} bs=512 count=1 conv=notrunc; echo DD=$?")
            check(f"{n}: the device is free again", "DD=0" in o, o)

    def alone(sh, dev):
        for n, ty in IMGS.items():
            o = sh(f"mount -t {ty} -o ro {dev[n]} /mnt/a; echo A=$?; mount -t {ty} -o ro {dev[n]} /mnt/b; echo B=$?; umount /mnt/a; echo U=$?")
            check(f"{n}: without the option a second mount is refused", "A=0" in o and re.search(r"B=[1-9]", o) is not None and "U=0" in o, o)

    boot("fat.rw=1 fs.sharedmnt=1", shared)
    for n, ty in IMGS.items():
        with open(imgs[n], "rb") as f:
            b = f.read(512)
        check(f"{n}: marked clean", not (b[106] & 2 if ty == "exfat" else b[65] & 1))
        tool = shutil.which("fsck.fat" if ty == "vfat" else "fsck.exfat")
        if tool is None:
            print(f"  SKIP {n}: no fsck for {ty} on this host")
        else:
            p = subprocess.run([tool, "-n", imgs[n]], capture_output=True, text=True, errors="replace")
            check(f"{n}: {os.path.basename(tool)} -n", p.returncode == 0, p.stdout)
    boot("fat.rw=1", alone)
    shutil.rmtree(tmp, ignore_errors=True)
    print(("FAIL sharedmnt_" + arch + ": " + ", ".join(fails)) if fails else f"PASS sharedmnt_{arch}")
    return 1 if fails else 0


if __name__ == "__main__":
    sys.exit(main())
