#!/usr/bin/env python3
"""fatlinuxcmp - ours against a real Linux mount of the same FAT/exFAT images (lane fatread).

Usage: fatlinuxcmp.py <dir-with-images> [--speed]
  <dir> holds f12 f16 f32 f32k x512 x4k .img as fatrotest.py builds them (FATRO_KEEP=1 keeps its directory).
For each image and option set the same busybox script (find + stat + sha256sum: type, size, mtime, atime, mode, owner, link count,
name, hash of every file; then statfs) runs on a real Linux mount (linuxtool.mount_run: Alpine linux-virt in a tiny VM) and on our
mount in a LeandrOS guest (one boot, all images as virtio disks, /bin/busybox.static). The two outputs must be identical.
--speed: also reads big.bin (300 MiB) and runs `ls -l` over the 5000-file directory, cold, in both and prints the ratio ours/Linux
(both in QEMU KVM with virtio-blk; /proc/uptime in the guest). Prints PASS fatlinuxcmp or FAIL ...
"""
import base64, os, re, subprocess, sys, time, difflib
HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
import linuxtool

REPO = os.path.abspath(os.path.join(HERE, "..", "..", ".."))
IMGDIR = os.path.abspath(sys.argv[1])
SPEED = "--speed" in sys.argv
arch = os.environ.get("LEANDROS_TEST_ARCH", "x86_64")
rid = os.environ.get("LEANDROS_RUN_ID", "fatcmp")
CASES = [("f12", "vfat", ""), ("f16", "vfat", ""), ("f32", "vfat", ""), ("f32k", "vfat", ""), ("x512", "exfat", ""), ("x4k", "exfat", ""),
         ("f32k", "vfat", "uid=1000,gid=100,fmask=177,dmask=077,showexec"), ("x4k", "exfat", "uid=1000,gid=100,fmask=177,dmask=077"),
         ("f32k", "vfat", "time_offset=60"), ("f32k", "vfat", "shortname=lower")]
WALK = r'''PATH=/tmp/bb:$PATH
cd "$1" || exit 9
find . | sort | while IFS= read -r p; do stat -c '%F|%s|%Y|%X|%a|%u|%g|%h|%n' "$p"; done
find . -type f | sort | while IFS= read -r p; do sha256sum "$p"; done
stat -f -c 'statfs %t %S %b %f %a %l' .
'''
SPEEDS = r'''PATH=/tmp/bb:$PATH
cd "$1" || exit 9
up() { cut -d' ' -f1 /proc/uptime; }
echo 3 > /proc/sys/vm/drop_caches
a=$(up); cat big.bin > /dev/null; b=$(up); echo "SPEED big_cold $a $b"
a=$(up); cat big.bin > /dev/null; b=$(up); echo "SPEED big_warm $a $b"
echo 3 > /proc/sys/vm/drop_caches
a=$(up); ls -l many > /dev/null; b=$(up); echo "SPEED ls_cold $a $b"
a=$(up); ls -l many > /dev/null; b=$(up); echo "SPEED ls_warm $a $b"
'''
fails = []


def check(n, ok, d=""):
    print(("  ok   " if ok else "  FAIL ") + n + ("" if ok else f" {d}"), flush=True)
    if not ok:
        fails.append(n)


def b64script(name, text):
    return f"echo {base64.b64encode(text.encode()).decode()} | base64 -d > /tmp/{name}"


def opts(o):
    return ("iocharset=utf8," + o).rstrip(",") if "vfat" else o


def linux_side():
    res, sp = {}, {}
    for n, ty, o in CASES:
        img = os.path.join(IMGDIR, n + ".img")
        op = ("iocharset=utf8," if ty == "vfat" else "") + o
        sc = b64script("w.sh", WALK) + "\nsh /tmp/w.sh /mnt/t\n"
        r = linuxtool.mount_run(img, ty, sc, writable=False, options=op.rstrip(","))
        res[(n, ty, o)] = (r.rc, r.stdout)
    if SPEED:
        for n, ty in (("f32", "vfat"), ("x512", "exfat")):
            r = linuxtool.mount_run(os.path.join(IMGDIR, n + ".img"), ty, b64script("s.sh", SPEEDS) + "\nsh /tmp/s.sh /mnt/t\n", writable=False, options="iocharset=utf8" if ty == "vfat" else "")
            sp[n] = r.stdout
    return res, sp


def ours_side():
    extra = []
    for k, (n, ty, o) in enumerate(dict.fromkeys((c[0], c[1], "") for c in CASES)):
        pass
    names = list(dict.fromkeys(c[0] for c in CASES))
    for n in names:
        extra.append(f"-drive if=none,id=d_{n},format=raw,file={IMGDIR}/{n}.img,readonly=on -device virtio-blk-pci,drive=d_{n},disable-legacy=on"
                     + (",logical_block_size=4096,physical_block_size=4096" if n in ("f32k", "x4k") else ""))
    env = dict(os.environ, LEANDROS_RUN_ID=rid, LEANDROS_QEMU_EXTRA=" ".join(extra))
    DRV = [sys.executable, os.path.join(HERE, "driver.py")]

    def d(*a, timeout=300):
        p = subprocess.run(DRV + list(a), capture_output=True, text=True, errors="replace", timeout=timeout, env=env, cwd=REPO)
        return p.stdout + p.stderr

    def sh(cmd, to=300):
        return d("run", cmd, str(to), timeout=to + 60).replace("\r", "")

    def put(name, text):
        sh("rm -f /tmp/p.b64", 30)
        b = base64.b64encode(text.encode()).decode()
        for i in range(0, len(b), 900):
            sh(f"printf %s '{b[i:i + 900]}' >> /tmp/p.b64", 30)
        sh(f"base64 -d /tmp/p.b64 > /tmp/{name}", 30)

    res, sp = {}, {}
    try:
        d("start", arch, timeout=400)
        d("login", "root", "root", "180", timeout=400)
        o = sh("for x in /dev/vd?; do echo \"DEVMARK $x $(head -c 414 $x 2>/dev/null | tail -c 14 | tr -d '\\000')\"; done; echo END")
        dev = {m.group(2): m.group(1) for m in re.finditer(r"DEVMARK (/dev/vd\w) FATRO-(\w+)", o)}
        check("images attached", set(dev) >= set(names), str(dev) + " " + o[-300:])
        sh("mkdir -p /mnt/x /tmp/bb; for a in sh find sort stat sha256sum cut cat ls; do ln -sf /bin/busybox.static /tmp/bb/$a; done", 30)
        put("w.sh", WALK)
        put("s.sh", SPEEDS)
        for n, ty, o_ in CASES:
            op = ("iocharset=utf8," if ty == "vfat" else "") + o_
            out = sh(f"mount -t {ty} -o ro,{op.rstrip(',')} {dev[n]} /mnt/x; echo MNT_RC=$?; /tmp/bb/sh /tmp/w.sh /mnt/x; umount /mnt/x", 900)
            res[(n, ty, o_)] = out
        if SPEED:
            for n, ty in (("f32", "vfat"), ("x512", "exfat")):
                sp[n] = sh(f"mount -t {ty} -o ro {dev[n]} /mnt/x; /tmp/bb/sh /tmp/s.sh /mnt/x; umount /mnt/x", 900)
    finally:
        try:
            d("stop", timeout=60)
        except subprocess.TimeoutExpired:
            pass
    return res, sp


def norm(text):
    return [l for l in text.replace("\r", "").splitlines() if "|" in l or l.startswith(("statfs", "LT_")) or re.match(r"^[0-9a-f]{64}  ", l)]


def main():
    lres, lsp = linux_side()
    ores, osp = ours_side()
    for k in CASES:
        lrc, lout = lres[k]
        a = [l for l in norm(lout) if not l.startswith("LT_")]
        b = norm(ores[k])
        label = f"{k[0]} {k[1]} {k[2] or 'defaults'}"
        check(f"{label}: Linux mounted it", lrc == 0 and "LT_MOUNT_OK" in lout, lout[-200:])
        # block counts follow the same rules; the free count may differ by the way each side counts, so compare it separately
        sa = [l for l in a if l.startswith("statfs")]
        sb = [l for l in b if l.startswith("statfs")]
        a2 = [l for l in a if not l.startswith("statfs")]
        b2 = [l for l in b if not l.startswith("statfs")]
        ok = a2 == b2
        if k[1] == "exfat" and not ok:   # Linux shows the exFAT root at the mount time (unrepeatable); ours at 1980-01-01
            a3, b3 = [l for l in a2 if not l.endswith("|.")], [l for l in b2 if not l.endswith("|.")]
            ok = a3 == b3
            a2, b2 = a3, b3
        sa_, sb_ = set(a2), set(b2)
        diff = "" if ok else "\n".join(["linux only: " + l for l in [x for x in a2 if x not in sb_][:5]] + ["ours only:  " + l for l in [x for x in b2 if x not in sa_][:5]])
        check(f"{label}: {len(a2)} lines (type, size, times, mode, owner, links, name, sha256) identical to Linux", ok, "\n" + diff)
        check(f"{label}: statfs identical to Linux", sa == sb, f"linux {sa} ours {sb}")
    if SPEED:
        def secs(text):
            return {m.group(1): float(m.group(3)) - float(m.group(2)) for m in re.finditer(r"SPEED (\w+) ([\d.]+) ([\d.]+)", text)}
        for n in ("f32", "x512"):
            L, O = secs(lsp[n]), secs(osp[n])
            for key in ("big_cold", "big_warm", "ls_cold", "ls_warm"):
                if key in L and key in O:
                    print(f"SPEED {n} {key}: linux {L[key]:.2f}s ours {O[key]:.2f}s ratio {O[key] / max(L[key], 0.01):.2f}", flush=True)
                else:
                    print(f"SPEED {n} {key}: missing (linux {L}, ours {O})")
    print(("FAIL fatlinuxcmp: " + ", ".join(fails)) if fails else "PASS fatlinuxcmp")
    return 1 if fails else 0


if __name__ == "__main__":
    sys.exit(main())
