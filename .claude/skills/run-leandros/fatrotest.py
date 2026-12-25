#!/usr/bin/env python3
"""fatrotest - suite `fatro`: the read-only FAT12/16/32 and exFAT server (lane fatread).

The host builds images with fatimg.py (no host tools): FAT12, FAT16, FAT32 (512 and 4096 byte sectors), exFAT (512 and 4096), with long
names, umlauts, emoji, 8.3 aliases, NT case bits, read-only/hidden files, fragmented files, 5000 files in one directory, a 300 MiB file
(FAT32 and exFAT 512), odd timestamps. The guest mounts each one and the host compares EVERY file by sha256, size, mtime and mode with what
it wrote. Then: mount options, case-insensitive lookup and the 8.3 alias, statfs, read-write request falls back to read-only, nothing
written (the images are hashed before and after), EBUSY while a file is open, mmap read, damaged images (no panic, no hang), 200x
mount/umount with a memory check. The module variant (fat.ko) is the suite fatmod part of fatmodtest.py.

Usage: LEANDROS_RUN_ID=<id> fatrotest.py [x86_64|aarch64]
"""
import hashlib
import os
import re
import shutil
import subprocess
import sys
import time

HERE = os.path.dirname(os.path.abspath(__file__))
REPO = os.path.abspath(os.path.join(HERE, "..", "..", ".."))
sys.path.insert(0, HERE)
import fatimg  # noqa: E402
from fatimg import Dir, File, Gen, ATTR_ARC, ATTR_HID, ATTR_RO  # noqa: E402

DRV = [sys.executable, os.path.join(HERE, "driver.py")]
BASE_T = 1700000001  # odd second: FAT keeps 2 s


def tree(big=False, many=True):
    t = {
        "HELLO.TXT": File(b"hello world\n", 1600000000),
        "readme.txt": File(b"lower case, NT case bits\n" * 40, 1600000100),
        "Long File Name With Spaces.txt": File(b"long name\n" * 500, BASE_T),
        "ä-ö-ü ÄÖÜ ß.dat": File(hashlib.shake_256(b"uml").digest(9000), 1500000000),
        "emoji 😀🎉.bin": File(hashlib.shake_256(b"emo").digest(5000), 1500000002),
        "日本語のファイル.txt": File(b"nihongo\n", 1400000000),
        "empty": File(b"", 1300000000),
        "readonly.txt": File(b"ro\n", 1500000000, attr=ATTR_RO | ATTR_ARC),
        "hidden.txt": File(b"hid\n", 1500000000, attr=ATTR_HID | ATTR_ARC),
        "prog.exe": File(b"MZ" + b"\x00" * 100, 1500000000),
        "script.sh": File(b"#!/bin/sh\necho hi\n", 1500000000),
        "y1980.txt": File(b"epoch\n", 315532800 + 86400),
        "frag1.bin": File(Gen(3 << 20, b"f1"), 1600000000, frag=True),
        "frag2.bin": File(Gen(1 << 20, b"f2"), 1600000000, frag=True),
        "odd1.bin": File(Gen(100001, b"o1"), BASE_T),
        "exact4k.bin": File(Gen(4096, b"e4"), 1600000000),
        "UPPER.BIN": File(Gen(70000, b"up"), 1600000000),
        "deep": Dir({}),
    }
    d = t["deep"]
    for i in range(10):
        d.kids["d%d" % i] = Dir({"f.txt": File(b"level %d\n" % i, 1600000000)})
        d = d.kids["d%d" % i]
    t["sub"] = Dir({"in side.txt": File(b"inside\n", 1600000000), "Sub2": Dir({"x.bin": File(Gen(50000, b"s2"), 1600000000)})}, 1600000050)
    if many:
        t["many"] = Dir({("file%04d.txt" % i if i % 2 else "Long Name Number %04d.txt" % i): File(b"%d\n" % i, 1600000000 + i * 2) for i in range(5000)})
    if big:
        t["big.bin"] = File(Gen(300 << 20, b"big"), 1600000000)
    return t


def expect_tree(t, prefix=""):
    """{path: ('d',) | ('f', size, sha, mtime, attr)} for a tree."""
    out = {}
    for name, v in t.items():
        v = fatimg.norm(v)
        p = prefix + "/" + name
        if isinstance(v, Dir):
            out[p] = ("d", v.attr)
            out.update(expect_tree(v.kids, p))
        else:
            h = hashlib.sha256()
            for c in v.chunks():
                h.update(c)
            out[p] = ("f", v.size, h.hexdigest(), fatimg.expect_mtime(v.mtime), v.attr)
    return out


def sha_file(p):
    h = hashlib.sha256()
    with open(p, "rb") as f:
        while True:
            b = f.read(1 << 22)
            if not b:
                break
            h.update(b)
    return h.hexdigest()


def console_text(o):
    """What a command printed, without the kernel's own lines. A kernel line is written whole, also in the middle of a line of
    the command (the head of a checksum line, the kernel text, then its tail): taking the kernel text out, from its `[seconds]` to
    the end of its line, joins the two pieces again."""
    return re.sub(r"\[\s*\d+\.\d+\][^\r\n]*(?:\r?\n)?", "", o).replace("\r", "")


def main():
    arch = sys.argv[1] if len(sys.argv) > 1 else os.environ.get("LEANDROS_TEST_ARCH", "x86_64")
    rid = os.environ.get("LEANDROS_RUN_ID", "x").replace("/", "_")
    tmp = os.path.join(REPO, f"fatro-{rid}")
    shutil.rmtree(tmp, ignore_errors=True)
    os.makedirs(tmp)
    fails = []

    def check(name, ok, detail=""):
        print(f"  {'ok  ' if ok else 'FAIL'} {name} {detail if not ok else ''}", flush=True)
        if not ok:
            fails.append(name)

    t0 = time.time()
    small, full = tree(), tree(big=True)
    # name -> (builder args, tree, mount type)
    specs = {
        "f12": (dict(ftype=12, ss=512, spc=1, size_mb=2), "vfat", {k: small[k] for k in ("HELLO.TXT", "readme.txt", "Long File Name With Spaces.txt", "sub", "empty")}),
        "f16": (dict(ftype=16, ss=512, spc=4, size_mb=64), "vfat", {k: v for k, v in small.items() if k != "many"}),
        "f32": (dict(ftype=32, ss=512, spc=8, size_mb=700), "vfat", full),
        "f32k": (dict(ftype=32, ss=4096, spc=1, size_mb=300), "vfat", small),
        "x512": (dict(ss=512, spc=8, size_mb=700), "exfat", full),
        "x4k": (dict(ss=4096, spc=1, size_mb=300), "exfat", small),
    }
    imgs, info, exp = {}, {}, {}
    for n, (kw, ty, tr) in specs.items():
        p = os.path.join(tmp, n + ".img")
        marker = ("FATRO-" + n).encode()
        if ty == "vfat":
            info[n] = fatimg.build_fat(p, tr, marker=marker, **kw)
        else:
            info[n] = fatimg.build_exfat(p, tr, marker=marker, **kw)
        imgs[n] = p
        exp[n] = expect_tree(tr)
    print(f"images built in {time.time() - t0:.0f}s: " + ", ".join(f"{n} {os.path.getsize(p) >> 20} MiB" for n, p in imgs.items()), flush=True)
    before = {n: sha_file(p) for n, p in imgs.items()}

    # damaged copies (small images only)
    dmg = {}
    f16 = specs["f16"]
    inf = info["f16"]
    def copy(n, src):
        p = os.path.join(tmp, n + ".img")
        shutil.copyfile(imgs[src], p)
        fatimg.mark(p, ("FATRO-" + n).encode(), 4096 if src.endswith("4k") or src.endswith("32k") else 512, src.startswith("x"))
        return p
    p = copy("d_boot", "f32k")
    with open(p, "r+b") as f:
        f.write(b"\x00" * 400)
        f.seek(4096)
    dmg["d_boot"] = ("vfat", "boot sector zeroed")
    p = copy("d_loop", "f16")
    ch = info["f16"]["chains"]["/frag1.bin"]
    with open(p, "r+b") as f:  # the second cluster of frag1 points back to the first: a loop
        f.seek(info["f16"]["fat_off"] + ch[1] * 2)
        f.write(ch[0].to_bytes(2, "little"))
        f.seek(info["f16"]["fat_off"] + info["f16"]["fat_bytes"] + ch[1] * 2)
        f.write(ch[0].to_bytes(2, "little"))
    dmg["d_loop"] = ("vfat", "FAT chain loop")
    p = copy("d_cyc", "f16")
    sub = info["f16"]["chains"]["/sub"][0]
    deep = info["f16"]["chains"]["/sub/Sub2"][0]
    with open(p, "r+b") as f:  # Sub2's first slot (".") ... make the entry of Sub2 point to the directory /sub itself
        d_off = info["f16"]["data_off"] + (sub - 2) * info["f16"]["cluster_bytes"]
        f.seek(d_off)
        blob = bytearray(f.read(info["f16"]["cluster_bytes"]))
        for i in range(0, len(blob), 32):
            e = blob[i:i + 32]
            if e[11] == 0x10 and e[0:5] == b"SUB2 " or (e[11] == 0x10 and e[0:4] == b"SUB2"):
                blob[i + 26:i + 28] = sub.to_bytes(2, "little")
        f.seek(d_off)
        f.write(bytes(blob))
    dmg["d_cyc"] = ("vfat", "directory that contains its own ancestor")
    p = copy("d_trunc", "f32k")
    os.truncate(p, 20 << 20)
    dmg["d_trunc"] = ("vfat", "image shorter than the file system")
    p = copy("d_xsum", "x4k")
    with open(p, "r+b") as f:
        f.seek(11 * 4096)
        f.write(b"\x00" * 16)
    dmg["d_xsum"] = ("exfat", "exFAT boot checksum wrong")
    p = copy("d_xdir", "x4k")
    with open(p, "r+b") as f:  # garbage over the root directory's first clusters
        f.seek(info["x4k"]["heap_off"] + 2 * 4096)
        f.write(os.urandom(4096 * 3))
    dmg["d_xdir"] = ("exfat", "garbage over the heap start")
    p = copy("d_garb", "f16")
    with open(p, "r+b") as f:
        f.seek(info["f16"]["data_off"])
        f.write(os.urandom(info["f16"]["cluster_bytes"] * 4))
    dmg["d_garb"] = ("vfat", "random bytes over the first data clusters")
    for n in dmg:
        imgs[n] = os.path.join(tmp, n + ".img")
    names = list(imgs)
    extra = []
    for i, n in enumerate(names):
        lbs = ",logical_block_size=4096,physical_block_size=4096" if n in ("f32k", "x4k") else ""
        extra.append(f"-drive if=none,id=fat{i},format=raw,file={imgs[n]}{',readonly=on' if False else ''} -device virtio-blk-pci,drive=fat{i},disable-legacy=on{lbs}")
    env = dict(os.environ, LEANDROS_RUN_ID=rid, LEANDROS_QEMU_EXTRA=" ".join(extra))

    def d(*a, timeout=300):
        p = subprocess.run(DRV + list(a), capture_output=True, text=True, errors="replace", timeout=timeout, env=env, cwd=REPO)
        return p.returncode, p.stdout + p.stderr

    def run(cmd, to=120, quiet=False):
        t1 = time.time()
        if len(cmd) > 200:
            # long command lines are cut by the tty: ship them as a script file (base64, short lines) and run that
            import base64
            b = base64.b64encode(cmd.replace("; ", "\n").encode()).decode()
            d("run", "rm -f /tmp/c.b64", "30", timeout=90)
            for i in range(0, len(b), 900):
                d("run", f"printf %s '{b[i:i + 900]}' >> /tmp/c.b64", "30", timeout=90)
            cmd = "base64 -d /tmp/c.b64 > /tmp/c.sh; brush /tmp/c.sh"
        o = d("run", cmd, str(to), timeout=to + 60)[1]
        o = console_text(o)
        if not quiet:
            print(f"    [{time.time() - t1:.1f}s] | " + o.strip().replace("\n", " / ")[-300:], flush=True)
        return o

    try:
        rc, out = d("start", arch, timeout=400)
        if rc:
            print("FAIL fatro: boot\n" + out[-600:])
            return 1
        rc, out = d("login", "root", "root", "180", timeout=400)
        if rc:
            print("FAIL fatro: login\n" + out[-600:])
            return 1
        o = run("for x in /dev/vd?; do echo \"DEVMARK $x $(head -c 414 $x 2>/dev/null | tail -c 14 | tr -d '\\000')\"; done; echo MARK_END")
        dev = {}
        for m in re.finditer(r"DEVMARK (/dev/vd\w) FATRO-(\w+)", o):
            dev[m.group(2)] = m.group(1)
        check("all images show up as block devices", set(dev) == set(imgs), f"found {sorted(dev)}")
        if set(dev) != set(imgs):
            return 1
        run("mkdir -p /mnt/x")
        if os.environ.get("FATRO_MODULE"):   # fat=m: the types appear once the module is loaded
            run("kmodctl load fat")
        o = run("grep -E 'vfat|exfat' /proc/filesystems; echo FS_END")
        check("vfat and exfat listed in /proc/filesystems", "vfat" in o and "exfat" in o, o[-100:])

        WALK = r'''cd "$1" || exit 9
shopt -s dotglob nullglob
all=()
walk() { local p; for p in "$1"/*; do all+=("$p"); [ -d "$p" ] && walk "$p"; done; }
walk .
regs=(); for p in "${all[@]}"; do [ -f "$p" ] && regs+=("$p"); done
echo ==FILES==
n=${#regs[@]}; i=0; while [ $i -lt $n ]; do sha256sum -- "${regs[@]:$i:64}"; i=$((i+64)); done
echo ==STAT==
n=${#all[@]}; i=0; while [ $i -lt $n ]; do stat -c '%F|%s|%Y|%a|%u|%g|%n' -- "${all[@]:$i:64}"; i=$((i+64)); done
echo ==END==
'''
        import base64
        b64 = base64.b64encode(WALK.encode()).decode()
        run("rm -f /tmp/walk.b64", quiet=True)
        for i in range(0, len(b64), 900):
            run(f"printf %s '{b64[i:i + 900]}' >> /tmp/walk.b64", quiet=True)
        o = run("base64 -d /tmp/walk.b64 > /tmp/walk.sh; wc -c /tmp/walk.sh")
        LIST = "brush /tmp/walk.sh /mnt/x"

        def parse(o):
            dirs, files, st = set(), {}, {}
            sec = None
            for l in o.splitlines():
                if l.startswith("==") and l.endswith("=="):
                    sec = {"==FILES==": "f", "==STAT==": "s", "==DIRS==": "d"}.get(l)
                    continue
                if sec == "f":
                    m = re.match(r"^([0-9a-f]{64})  (.*)$", l)
                    if m:
                        files["/" + (m.group(2)[2:] if m.group(2).startswith("./") else m.group(2))] = m.group(1)
                elif sec in ("s", "d") and "|" in l:
                    a = l.split("|", 6)
                    if len(a) == 7:
                        p = "/" + a[6][2:] if a[6].startswith("./") else "/" + a[6]
                        st[p] = a[:6]
                        if a[0] == "directory":
                            dirs.add(p)
            return dirs, files, st

        def compare(n, extra_opts="", mask=(0o022, 0o022), uid=0, gid=0, tshift=0, label=None):
            ty = specs[n][1] if n in specs else dmg[n][0]
            o = run(f"mount -t {ty} -o ro{',' + extra_opts if extra_opts else ''} {dev[n]} /mnt/x; echo MNT_RC=$?; {LIST}; echo WALK_RC=$?; umount /mnt/x; echo UM_RC=$?", 900, quiet=True)
            label = label or n
            check(f"{label}: mounts, walks and unmounts", "MNT_RC=0" in o and "UM_RC=0" in o and "==END==" in o, o.strip()[-200:])
            if "MNT_RC=0" not in o:
                return
            dirs, files, st = parse(o)
            e = exp[n]
            edirs = {p for p, v in e.items() if v[0] == "d"}
            efiles = {p: v for p, v in e.items() if v[0] == "f"}
            check(f"{label}: directory set equals", dirs == edirs, f"missing {sorted(edirs - dirs)[:3]} extra {sorted(dirs - edirs)[:3]}")
            bad = [p for p, v in efiles.items() if files.get(p) != v[2]]
            check(f"{label}: sha256 of all {len(efiles)} files equal", not bad and len(files) == len(efiles), f"{len(bad)} differ, e.g. {bad[:3]}; guest has {len(files)}; guest-only {sorted(set(files) - set(efiles))[:3]!r}")
            badm, badsz, badmode = [], [], []
            for p, v in efiles.items():
                s = st.get(p)
                if not s:
                    badm.append(p)
                    continue
                if int(s[1]) != v[1]:
                    badsz.append(p)
                if int(s[2]) != v[3] + tshift * 0 - tshift:
                    badm.append(p)
                want = (0o777 & ~(0o222 if v[4] & ATTR_RO else 0)) & ~mask[0]
                if "showexec" in extra_opts and not p.lower().endswith((".exe", ".com", ".bat")):
                    want &= ~0o111
                if int(s[3], 8) != want:
                    badmode.append((p, s[3], oct(want)))
                if int(s[4]) != uid or int(s[5]) != gid:
                    badmode.append((p, "owner", s[4], s[5]))
            check(f"{label}: sizes", not badsz, str(badsz[:3]))
            check(f"{label}: mtimes", not badm, str(badm[:3]))
            check(f"{label}: modes/owners", not badmode, str(badmode[:3]))
            dm = [p for p, v in e.items() if v[0] == "d" and (st.get(p) is None or int(st[p][3], 8) != (0o777 & ~mask[1]))]
            check(f"{label}: directory modes", not dm, str(dm[:3]))

        for n in ("f12", "f16", "f32", "f32k", "x512", "x4k"):
            compare(n)

        # ---- one open file, one open directory, shared by threads and by processes: everything exactly once
        for n in ("f32k", "x4k"):
            o = run(f"mount -t {specs[n][1]} -o ro {dev[n]} /mnt/x; fpostest -r /mnt/x/frag1.bin; echo FPR_RC=$?; fpostest -d /mnt/x/many; echo FPD_RC=$?; umount /mnt/x", 300)
            check(f"{n}: shared file position", "FPR_RC=0" in o and "FPD_RC=0" in o, o.strip()[-400:])

        # ---- options on f32
        compare("f32k", "uid=1000,gid=100,umask=027", mask=(0o027, 0o027), uid=1000, gid=100, label="f32k uid,gid,umask")
        compare("f32k", "fmask=133,dmask=022,showexec", mask=(0o133, 0o022), label="f32k fmask,dmask,showexec")
        compare("x4k", "uid=1000,gid=100,fmask=177,dmask=077,iocharset=utf8,errors=remount-ro", mask=(0o177, 0o077), uid=1000, gid=100, label="x4k exfat options")
        compare("f32k", "utf8,iocharset=utf8,codepage=437,tz=UTC,quiet,shortname=mixed,errors=continue,flush", label="f32k udisks-like options")
        compare("f32k", "time_offset=60", tshift=3600, label="f32k time_offset=60")
        for ty, n in (("vfat", "f32k"), ("exfat", "x4k")):
            for bad in ("bogus=1", "codepage=850", "iocharset=koi8-r", "umask=zz", "errors=nonsense", "fmask"):
                o = run(f"mount -t {ty} -o ro,{bad} {dev[n]} /mnt/x; echo BAD_RC=$?; grep -c ' /mnt/x ' /proc/mounts", 60, quiet=True)
                check(f"{ty}: option {bad} is refused", re.search(r"BAD_RC=[1-9]", o) is not None and re.search(r"\n0\s*\n", o) is not None, o.strip()[-100:])
        o = run(f"mount -t exfat -o ro,shortname=lower {dev['x4k']} /mnt/x; echo BAD_RC=$?", 60, quiet=True)
        check("exfat: a FAT-only option (shortname) is refused", re.search(r"BAD_RC=[1-9]", o) is not None, o.strip()[-100:])
        o = run(f"mount -t exfat -o ro {dev['f32k']} /mnt/x; echo W_RC=$?; mount -t vfat -o ro {dev['x4k']} /mnt/x; echo W2_RC=$?", 60, quiet=True)
        check("wrong type for the image is refused", re.search(r"W_RC=[1-9]", o) is not None and re.search(r"W2_RC=[1-9]", o) is not None, o.strip()[-100:])

        # ---- names: case-insensitive lookup, spelling kept, 8.3 alias, shortname display, NT case bits
        o = run(f"mount -t vfat -o ro {dev['f32k']} /mnt/x; echo MNT_RC=$?; cd /mnt/x; ls -a | head -5 | tr '\\n' ' '; echo; "
                "cat hello.txt; cat Hello.Txt; cat HELLO.TXT; cat README.TXT | head -c 8; echo; cat readme.txt | head -c 8; echo; "
                "ls | grep -c -i '^hello.txt$'; ls | grep -x 'HELLO.TXT'; ls | grep -x 'readme.txt'; "
                "stat -c '%i' hello.txt HELLO.TXT | uniq | wc -l; cat 'long file name with spaces.TXT' | head -c 10; cat LONGFI~1.TXT | head -c 10; "
                "ls ÄÖÜ 2>&1 | head -1; cat 'Ä-Ö-Ü äöü SS.dat' 2>&1 | head -c 1; ls -i hello.txt | cut -d' ' -f1; echo CASE_END; cd /; umount /mnt/x", 120)
        check("case-insensitive lookup returns the file under any spelling", o.count("hello world") == 3 and "CASE_END" in o, o.strip()[-300:])
        check("the on-disk spelling is listed (HELLO.TXT upper, readme.txt lower)", "HELLO.TXT" in o and "readme.txt" in o, "")
        check("one inode for both spellings", re.search(r"^1$", o, re.M) is not None, "")
        check("8.3 alias finds the long-named file", o.count("long name") >= 2, o.strip()[-200:])
        check("ls -a lists . and ..", re.search(r"^\. \.\. ", o, re.M) is not None, o.strip()[:100])
        o = run(f"mount -t vfat -o ro,shortname=lower {dev['f32k']} /mnt/x; ls /mnt/x | grep -c '^hello.txt$'; umount /mnt/x; "
                f"mount -t vfat -o ro,shortname=win95 {dev['f32k']} /mnt/x; ls /mnt/x | grep -c '^README.TXT$'; umount /mnt/x", 60)
        check("shortname=lower / win95 change how 8.3-only names are shown", re.findall(r"^1$", o, re.M) == ["1", "1"], o.strip()[-100:])

        # ---- statfs
        for n, ty in (("f32", "vfat"), ("f16", "vfat"), ("x512", "exfat"), ("f32k", "vfat")):
            o = run(f"mount -t {ty} -o ro {dev[n]} /mnt/x; stat -f -c 'SF %b %f %a %S %i %l' /mnt/x; stat -f -c 'T %t' /mnt/x; umount /mnt/x", 300, quiet=True)
            m = re.search(r"SF (\d+) (\d+) (\d+) (\d+)", o)
            ok = m and int(m.group(1)) == info[n]["clusters"] and int(m.group(2)) == info[n]["free"] and int(m.group(4)) == info[n]["cluster_bytes"]
            check(f"{n}: statfs blocks/free/block size equal the image", bool(ok), f"{o.strip()[-120:]} want {info[n]['clusters']} {info[n]['free']} {info[n]['cluster_bytes']}")

        # ---- read-write request: the kernel answers EROFS (as for a read-only device) and mount(8) says so and retries read-only
        o = run(f"mount -t vfat {dev['f32k']} /mnt/x; echo RW_RC=$?; grep ' /mnt/x ' /proc/mounts; ls /mnt/x | wc -l; umount /mnt/x; echo RWUM_RC=$?", 60)
        check("read-write mount request: 'write-protected, mounting read-only', mounted ro", "RW_RC=0" in o and "is write-protected, mounting read-only" in o and re.search(r"/mnt/x vfat ro[, ]", o) is not None and "RWUM_RC=0" in o, o.strip()[-250:])
        o = run(f"mount -t vfat -r {dev['f32k']} /mnt/x; echo RO_RC=$?; grep ' /mnt/x ' /proc/mounts | cut -d' ' -f3,4; touch /mnt/x/newfile; echo TOUCH_RC=$?; "
                f"echo x > /mnt/x/HELLO.TXT; echo WR_RC=$?; mkdir /mnt/x/nd; echo MK_RC=$?; rm /mnt/x/HELLO.TXT; echo RM_RC=$?; mv /mnt/x/HELLO.TXT /mnt/x/H2; echo MV_RC=$?; "
                f"chmod 000 /mnt/x/HELLO.TXT; echo CH_RC=$?; dd if=/dev/zero of={dev['f32k']} bs=512 count=1 seek=100 2>&1 | tail -1; ls /mnt/x/newfile /mnt/x/nd /mnt/x/H2 2>&1 | wc -l; umount /mnt/x; echo UM_RC=$?", 60)
        check("-r mount works and is shown ro", "RO_RC=0" in o and re.search(r"vfat ro", o) is not None, o.strip()[-200:])
        check("create, write, mkdir, rm, mv, chmod all fail", all(re.search(f"{k}_RC=[1-9]", o) for k in ("TOUCH", "WR", "MK", "RM", "MV", "CH")), o.strip()[-300:])
        check("raw write to a mounted device is refused (block fence)", re.search(r"(busy|denied|not permitted|Read-only)", o, re.I) is not None, o.strip()[-200:])

        # ---- EBUSY and mmap
        o = run(f"mount -t exfat -o ro {dev['x4k']} /mnt/x; echo M_RC=$?; rm -f /tmp/hold; /bin/fsmodhold fd /mnt/x/frag1.bin > /tmp/hold 2>&1 & HK=$!; /bin/fsmodhold wait /tmp/hold; cat /tmp/hold; umount /mnt/x; echo UM_RC=$?; kill $HK; sleep 1; umount /mnt/x; echo UM2_RC=$?", 120)
        check("exfat: umount with an open file is EBUSY, then works after close", "M_RC=0" in o and re.search(r"UM_RC=[1-9]", o) is not None and "UM2_RC=0" in o, o.strip()[-250:])
        o = run(f"mount -t vfat -o ro {dev['f32']} /mnt/x; echo M_RC=$?; rm -f /tmp/hold; /bin/fsmodhold mmap /mnt/x/frag1.bin > /tmp/hold 2>&1 & HK=$!; /bin/fsmodhold wait /tmp/hold; cat /tmp/hold; umount /mnt/x; echo UM_RC=$?; kill $HK; sleep 1; umount /mnt/x; echo UM2_RC=$?", 120)
        check("vfat: a mapped file keeps the mount busy; READ through the mapping works", "M_RC=0" in o and "READ" in o and re.search(r"UM_RC=[1-9]", o) is not None and "UM2_RC=0" in o, o.strip()[-250:])

        # ---- the files after the mmap/read path: big file through mmap (hash of a 300 MiB file read twice, cold and warm)
        for n, ty in (("f32", "vfat"), ("x512", "exfat")):
            o = run(f"mount -t {ty} -o ro {dev[n]} /mnt/x; for i in 1 2; do sha256sum /mnt/x/big.bin; done; sha256sum < /mnt/x/frag1.bin; umount /mnt/x", 600, quiet=True)
            want = exp[n]["/big.bin"][2]
            check(f"{n}: 300 MiB file read twice (cold, warm), same hash", o.count(want) == 2, o.strip()[-200:])

        # ---- damaged images
        for n, (ty, what) in dmg.items():
            o = run(f"mount -t {ty} -o ro {dev[n]} /mnt/x; echo MNT_RC=$?; (cd /mnt/x 2>/dev/null && timeout 60 find . -type f -exec cat {{}} + 2>&1 | wc -c; timeout 60 ls -lR 2>&1 | tail -n 2; timeout 60 stat -f . ); echo WALK_DONE; umount /mnt/x 2>&1; "
                    "echo UM_DONE", 300, quiet=True)
            print(f"    {n} ({what}): " + o.strip().replace("\n", " / ")[-160:])
            check(f"damaged image {n} ({what}): errors, no hang", "UM_DONE" in o)
        o = run(f"mount -t vfat -o ro {dev['f32k']} /mnt/x; echo AFTER_RC=$?; ls /mnt/x | wc -l; umount /mnt/x", 60)
        check("a good image still mounts after the damaged ones", "AFTER_RC=0" in o, o.strip()[-100:])
        log = d("log", timeout=60)[1]
        bad = [l for l in log.splitlines() if re.search(r"panic|PANIC|Oops|Data abort|ZOMBIE|STALE REACHED|Unhandled", l)]
        check("no panic / oops / data abort so far", not bad, "; ".join(bad[:3]))

        # ---- 200x mount/umount, memory
        for n, ty in (("f32k", "vfat"), ("x4k", "exfat")):
            MEMFN = "memfree() { set -- $(grep MemFree /proc/meminfo); echo $2; }"
            o = run(f"{MEMFN}; for i in 1 2 3; do mount -t {ty} -o ro {dev[n]} /mnt/x; ls -lR /mnt/x >/dev/null; umount /mnt/x; done; m0=$(memfree); i=0; "
                    f"while [ $i -lt 200 ]; do i=$((i+1)); mount -t {ty} -o ro {dev[n]} /mnt/x || break; ls /mnt/x/sub >/dev/null; head -c 20000 /mnt/x/odd1.bin >/dev/null; umount /mnt/x || break; done; m1=$(memfree); "
                    "echo CYC=$i; echo DELTA_KB=$((m0-m1))", 900)
            dm = re.search(r"DELTA_KB=(-?\d+)", o)
            check(f"{n}: 200x mount/read/umount, memory back (< 2 MiB)", "CYC=200" in o and dm is not None and int(dm.group(1)) < 2048, o.strip()[-100:])
        o = run("dmesg 2>/dev/null | grep -a '\\[FAT\\]' | tail -4 | cut -c1-200")
        log = d("log", timeout=60)[1]
        bad = [l for l in log.splitlines() if re.search(r"panic|PANIC|Oops|Data abort|ZOMBIE|STALE REACHED|Unhandled", l)]
        check("no panic / oops / data abort in the console log", not bad, "; ".join(bad[:3]))
        for l in [l for l in log.splitlines() if "[FAT]" in l][:6]:
            print("    log: " + l.strip()[:190])
    finally:
        try:
            d("stop", timeout=60)
        except subprocess.TimeoutExpired:
            pass
    after = {n: sha_file(imgs[n]) for n in before}
    check("no byte of any image changed (host rehash after the guest stopped)", after == before, str([n for n in before if before[n] != after[n]]))
    if not os.environ.get("FATRO_KEEP"):
        shutil.rmtree(tmp, ignore_errors=True)
    print(("FAIL fatro_" + arch + ": " + ", ".join(fails)) if fails else f"PASS fatro_{arch}")
    return 1 if fails else 0


if __name__ == "__main__":
    sys.exit(main())
