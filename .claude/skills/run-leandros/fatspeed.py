#!/usr/bin/env python3
"""fatspeed - cold read speed of our FAT/exFAT mount against a real Linux mount of the same images (lane fatread).

Usage: fatspeed.py <workdir> [--linux] [--ours]   (default: both)
Builds FAT32 (512 B sectors, 4 KiB clusters) and exFAT images with a 300 MiB contiguous file, a 100 MiB file fragmented on every
cluster (stride 2) and 5000 small files. Each side mounts read-only, drops caches and times (cut /proc/uptime, 10 ms) four cold `cat`s (sum)
of the contiguous file, the fragmented file, and all 5000 small files, then a warm cat of the big file. Our side also prints the
device counters (/proc/diskstats: reads completed and sectors read) around each read, so requests per MiB can be compared.
Output lines `SPEED <img> <row> <seconds>` and, for ours, `DISK <img> <row> <reads> <sectors>`; with both sides the ratios.
Results of the Linux side are cached in <workdir>/linux.txt (same images, same VM type: rerun with --linux to refresh).
"""
import base64, os, re, subprocess, sys
HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
import fatimg
from fatimg import Dir, File, Gen
import linuxtool

REPO = os.path.abspath(os.path.join(HERE, "..", "..", ".."))
WORK = os.path.abspath(sys.argv[1])
want_l, want_o = "--linux" in sys.argv, "--ours" in sys.argv
if not (want_l or want_o):
    want_l = want_o = True
arch = os.environ.get("LEANDROS_TEST_ARCH", "x86_64")
rid = os.environ.get("LEANDROS_RUN_ID", "fatspeed")
IMGS = [("f32", "vfat"), ("x512", "exfat")]
SPEEDS = r'''PATH=/tmp/bb:$PATH
cd "$1" || exit 9
up() { cut -d' ' -f1 /proc/uptime; }
ds() { grep -E " (vd[a-z]|sd[a-z]|nvme[0-9]n[0-9]) " /proc/diskstats | tr -s ' ' | cut -d" " -f5,6,7,8 | tr '\n' ' '; echo; }
row() { echo 3 > /proc/sys/vm/drop_caches; d0=$(ds); a=$(up); for i in 1 2 3 4; do echo 3 > /proc/sys/vm/drop_caches; "$@" > /dev/null; done; b=$(up); d1=$(ds); echo "SPEED $name $a $b"; echo "DISK $name | $d0 | $d1"; }
name=big_cold;  row cat big.bin
name=big_warm;  cat big.bin > /dev/null; a=$(up); for i in 1 2 3 4; do cat big.bin > /dev/null; done; b=$(up); echo "SPEED big_warm $a $b"
name=frag_cold; row cat frag.bin
name=many_cold; row sh -c 'cat many/*'
'''


def tree():
    t = {"big.bin": File(Gen(300 << 20, b"big"), 1600000000), "frag.bin": File(Gen(100 << 20, b"frg"), 1600000000, frag=True)}
    t["many"] = Dir({("f%04d.txt" % i): File(b"%d\n" % i * 100, 1600000000) for i in range(5000)})
    return t


def build():
    os.makedirs(WORK, exist_ok=True)
    for n, ty in IMGS:
        p = os.path.join(WORK, n + ".img")
        if os.path.exists(p):
            continue
        if ty == "vfat":
            fatimg.build_fat(p, tree(), marker=b"FATRO-" + n.encode(), ftype=32, ss=512, spc=8, size_mb=700)
        else:
            fatimg.build_exfat(p, tree(), marker=b"FATRO-" + n.encode(), ss=512, spc=8, size_mb=700)


def b64script(name, text):
    return f"echo {base64.b64encode(text.encode()).decode()} | base64 -d > /tmp/{name}"


def linux_side():
    out = {}
    for n, ty in IMGS:
        r = linuxtool.mount_run(os.path.join(WORK, n + ".img"), ty, b64script("s.sh", SPEEDS) + "\nsh /tmp/s.sh /mnt/t\n", writable=False,
                                options="iocharset=utf8" if ty == "vfat" else "")
        out[n] = r.stdout
    text = "".join(f"== {n}\n{o}\n" for n, o in out.items())
    open(os.path.join(WORK, "linux.txt"), "w").write(text)
    return out


def ours_side():
    extra = [f"-drive if=none,id=d_{n},format=raw,file={WORK}/{n}.img,readonly=on -device virtio-blk-pci,drive=d_{n},disable-legacy=on" for n, _ in IMGS]
    env = dict(os.environ, LEANDROS_RUN_ID=rid, LEANDROS_QEMU_EXTRA=" ".join(extra))
    DRV = [sys.executable, os.path.join(HERE, "driver.py")]

    def d(*a, timeout=300):
        p = subprocess.run(DRV + list(a), capture_output=True, text=True, errors="replace", timeout=timeout, env=env, cwd=REPO)
        return p.stdout + p.stderr

    def sh(cmd, to=300):
        return d("run", cmd, str(to), timeout=to + 60).replace("\r", "")

    res = {}
    try:
        d("start", arch, timeout=400)
        d("login", "root", "root", "180", timeout=400)
        o = sh("for x in /dev/vd?; do echo \"DEVMARK $x $(head -c 414 $x 2>/dev/null | tail -c 14 | tr -d '\\000')\"; done; echo END")
        dev = {m.group(2): m.group(1) for m in re.finditer(r"DEVMARK (/dev/vd\w) FATRO-(\w+)", o)}
        sh("mkdir -p /mnt/x /tmp/bb; for a in sh find sort stat sha256sum cut cat ls grep tr; do ln -sf /bin/busybox.static /tmp/bb/$a; done", 30)
        sh("rm -f /tmp/p.b64", 30)
        b = base64.b64encode(SPEEDS.encode()).decode()
        for i in range(0, len(b), 900):
            sh(f"printf %s '{b[i:i + 900]}' >> /tmp/p.b64", 30)
        sh("base64 -d /tmp/p.b64 > /tmp/s.sh", 30)
        for n, ty in IMGS:
            res[n] = sh(f"mount -t {ty} -o ro {dev[n]} /mnt/x; echo MNT_RC=$?; /tmp/bb/sh /tmp/s.sh /mnt/x; umount /mnt/x; dmesg | grep -a FAT | tail -2", 1800)
    finally:
        try:
            d("stop", timeout=60)
        except subprocess.TimeoutExpired:
            pass
    return res


def secs(text):
    return {m.group(1): float(m.group(3)) - float(m.group(2)) for m in re.finditer(r"SPEED (\w+) ([\d.]+) ([\d.]+)", text)}


def disk(text):
    r = {}
    for m in re.finditer(r"DISK (\w+) \| ([\d ]*)\| ([\d ]*)", text):
        a, b = [int(x) for x in m.group(2).split()], [int(x) for x in m.group(3).split()]
        # per device: reads completed, reads merged, sectors read, ms; sum over devices that changed
        r[m.group(1)] = (sum(b[i] - a[i] for i in range(0, len(a), 4)), sum(b[i] - a[i] for i in range(2, len(a), 4)))
    return r


def main():
    build()
    L = O = None
    if want_l:
        L = linux_side()
    elif os.path.exists(os.path.join(WORK, "linux.txt")):
        L = dict((m.group(1), m.group(2)) for m in re.finditer(r"== (\w+)\n(.*?)(?=\n== |\Z)", open(os.path.join(WORK, "linux.txt")).read(), re.S))
    if want_o:
        O = ours_side()
    for n, _ in IMGS:
        l = secs(L[n]) if L else {}
        o = secs(O[n]) if O else {}
        dk = disk(O[n]) if O else {}
        for k in ("big_cold", "big_warm", "frag_cold", "many_cold"):
            s = f"SPEED {n} {k}:"
            if k in l:
                s += f" linux {l[k]:.2f}s"
            if k in o:
                s += f" ours {o[k]:.2f}s"
            if k in l and k in o:
                s += f" ratio {o[k] / max(l[k], 0.01):.2f}"
            if k in dk:
                s += f" | ours device reads {dk[k][0]} sectors {dk[k][1]}"
            print(s, flush=True)
        if O:
            print(O[n][-300:] if "SPEED" not in O[n] else "", flush=True)


if __name__ == "__main__":
    sys.exit(main())
