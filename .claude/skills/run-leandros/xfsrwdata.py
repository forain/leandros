#!/usr/bin/env python3
"""File data on a read-write XFS mount (xfs.rw_data=1) and recovery on the disk (xfs.rw_recover=1).

  boot 1  volumes A and B (mkfs.xfs images made here, listed in xfs.rw_uuid): on A `f2fstest fsx` (write, read, truncate, mmap, fsync
          against a shadow buffer), a 24 MiB copy, append, truncate, a program copied and run, 400 small files, more attributes on
          one file than a block holds, a full volume; umount. Then `killmt fsmark` on A: processes are killed while they
          write, change modes and sync. On B a directory and an attribute list in the node form are made, a file is written and
          fsynced, then the VM is killed.
  host    A: the log is clean, xfs_repair -n is clean, a Linux mount reads the same sums. B: the log is dirty; Linux
          replays it on a copy and has all of that (control: without the replay it has none of it), xfs_repair -n is clean.
  boot 2  without xfs.rw_recover a rw mount of B is refused; image unchanged.
  boot 3  with it, B mounts read-write, what was fsynced is there, more is written; umount. Host: as for A.
  boot 4  with xfs.rw_reflink=1, on A: `f2fstest clone` (FICLONE, FICLONERANGE, copy_file_range), `f2fstest fsx`; umount.
          Host: xfs_repair -n is clean, Linux reads the same and the clone has the blocks of its source.

Image FILES only. Usage: LEANDROS_RUN_ID=<lane> python3 xfsrwdata.py [aarch64|x86_64]
"""
import hashlib, os, re, shutil, subprocess, sys

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
SELF_BOOTS = True  # in xfsrwmnt.boot()
import xfsrwmnt as x  # noqa: E402

CHECKS = []
# (the guest image has no cmp) `same A B`: both files can be read and have the same contents.
SAME = 'same() { X=$(sha256sum < $1 | cut -c1-64); [ ${#X} = 64 ] && [ "$X" = "$(sha256sum < $2 | cut -c1-64)" ]; }; '


def check(name, good, detail=""):
    CHECKS.append(bool(good))
    print(f"{'PASS' if good else 'FAIL'} xfsrwdata {name}" + ("" if good else f"  [{detail[-300:]}]"))


def stop():
    try:
        x.drv("stop", timeout=60)
    except subprocess.TimeoutExpired:
        pass


NAMES = "big app cut prog again"


def sums_cmd(tag, d):
    """Guest: one line `TAG_name=sum` for each file."""
    return f"for n in {NAMES}; do echo {tag}_$n=$(sha256sum < {d}/$n | cut -c1-64); done; "


def sums(out, tag):
    return {n: x.val(out, f"{tag}_{n}") for n in NAMES.split()}


def other(a, b):
    """The files whose sums are not the same, for the output. (A sum that is not there: see `unread`.)"""
    return [f"{n}: {a[n]} / {b[n]}" for n in NAMES.split() if a[n] and b[n] and a[n] != b[n]]


def unread(**by):
    """The files without a sum: reading them failed, whatever the others say."""
    return [f"{who}: {n}" for who, s in by.items() for n in NAMES.split() if not re.fullmatch("[0-9a-f]{64}", s[n] or "")]


def on_disk(img, name):
    """The blocks of a file as the image has them: [(offset, bytes or None for a hole, unwritten)] by xfs_db, no mount. All in 4096s."""
    ag = int(re.search(r"agblocks = (\d+)", x.run(["xfs_db", "-r", "-c", "sb 0", "-c", "p agblocks", img]).stdout).group(1))
    m = x.run(["xfs_db", "-r", "-c", f"path /{name}", "-c", "bmap", img]).stdout
    blocks, unw = {}, set()
    with open(img, "rb") as f:
        for off, a, b, n, fl in re.findall(r"offset (\d+) startblock \d+ \((\d+)/(\d+)\) count (\d+) flag (\d)", m):
            f.seek((int(a) * ag + int(b)) * 4096)
            for i in range(int(n)):
                blocks[int(off) + i] = f.read(4096)
                if fl == "1":
                    unw.add(int(off) + i)
    return blocks, unw


def places(img, name):
    """{block of the file: where it is in the image} by xfs_db."""
    m = x.run(["xfs_db", "-r", "-c", f"path /{name}", "-c", "bmap", img]).stdout
    return {int(off) + i: (int(ag), int(b) + i) for off, ag, b, n in re.findall(r"offset (\d+) startblock \d+ \((\d+)/(\d+)\) count (\d+)", m)
            for i in range(int(n))}


def what_differs(img, name, ref, size):
    """The first bytes of `name` in the image that are not those of `ref` (up to `size`), how many blocks, and what is there."""
    blocks, unw = on_disk(img, name)
    at = {ref[i:i + 4096]: i // 4096 for i in range(0, len(ref), 4096)}
    bad, kinds, first = [], {}, None
    for b in range((size + 4095) // 4096):
        n = min(4096, size - b * 4096)
        w, d = ref[b * 4096:b * 4096 + n], blocks.get(b)
        if d is not None and b not in unw and d[:n] == w:
            continue
        k = ("hole" if d is None else ("unwritten, " if b in unw else "") + (
            "zeros" if not any(d) else "the right bytes" if d[:n] == w else f"block {at[d] - b:+d} of the file" if d in at else "other data"))
        if first is None:
            o = 0 if d is None or b in unw else next(i for i in range(n) if d[i] != w[i])
            first = f"first other byte {b * 4096 + o}, there: {k}, {d[o:o + 16].hex() if d else '-'}, not {w[o:o + 16].hex()}"
        kinds[k] = kinds.get(k, 0) + 1
        if bad and bad[-1][1] == b:
            bad[-1][1] = b + 1
        else:
            bad.append([b, b + 1])
    return f"{name}: " + ("the image has the right bytes" if first is None else f"{first}; {sum(b - a for a, b in bad)} blocks in runs {bad[:12]}{'...' if len(bad) > 12 else ''}; {kinds}")


NODES, NATTRS = 700, 120  # more names than a leaf directory (some 480) and more attributes than a block hold
COUNT = "echo ND=$(ls nd 2>/dev/null | grep -c '^a-longer-name-') NA=$(getfattr -d nattr 2>/dev/null | grep -c user.n)"


def is_clean(img):
    r = x.run(["xfs_logprint", "-t", img])
    return "<CLEAN>" in r.stdout


def main():
    arch = sys.argv[1] if len(sys.argv) > 1 else os.environ.get("LEANDROS_TEST_ARCH", "aarch64")
    rid = os.environ.get("LEANDROS_RUN_ID", "x")
    tmp = os.path.join(os.environ.get("XFSRW_TMP", x.REPO), f"xfsrwdata-{rid}")
    shutil.rmtree(tmp, ignore_errors=True)
    os.makedirs(tmp)
    a, b = os.path.join(tmp, "a.img"), os.path.join(tmp, "b.img")
    ua, ub = x.mkimg(a, "rda"), x.mkimg(b, "rdb")
    knobs = f"xfs.rw=1 xfs.rw_uuid={ua},{ub} xfs.rw_data=1"
    val = x.val
    try:
        if not x.boot(arch, tmp, "data", knobs, [a, b]):
            return 1
        out = x.guest(
            SAME + "A=$(findl rda); M=/mnt/a; mkdir -p $M; mount -t xfs $A $M; echo MNT=$?; "
            "/bin/f2fstest fsx $M 6000 7 >/tmp/fsx.out 2>&1; echo FSX=$?; tail -2 /tmp/fsx.out; "
            "dd if=/dev/urandom of=/tmp/r bs=1M count=24 iflag=fullblock 2>/dev/null; echo RSIZE=$(wc -c < /tmp/r | tr -d ' '); cp /tmp/r $M/big; echo CP=$?; same /tmp/r $M/big; echo CMP=$?; same /tmp/r /bin/sh; echo CMPNOT=$?; "
            "sync; echo 3 > /proc/sys/vm/drop_caches; same /tmp/r $M/big; echo CMPCOLD=$?; "
            "echo one > $M/app; echo two >> $M/app; echo APP=$(cat $M/app | tr '\\n' ,); "
            # files with less than a sector: two appends, one write, and one that Linux wrote; from the disk
            "echo short > $M/tiny; sync; echo 3 > /proc/sys/vm/drop_caches; echo TINY=$(cat $M/app $M/tiny $M/f1 | tr '\\n' ,); "
            "cp $M/big $M/cut; truncate -s 5000001 $M/cut; truncate -s 9000000 $M/cut; "
            "head -c 5000001 $M/cut > /tmp/c1; head -c 5000001 /tmp/r > /tmp/c2; same /tmp/c1 /tmp/c2; "
            "echo CUT=$?,$(wc -c < /tmp/c1 | tr -d ' '),$(wc -c < $M/cut | tr -d ' '),$(tail -c 3999999 $M/cut | tr -d '\\0' | wc -c | tr -d ' '); "
            # Which byte is the first other one, and from which step on: the copies in /tmp and the file itself against the source, then
            # a second file looked at after each step, and from the disk.
            "T='/bin/f2fstest cmpto'; echo CUTAT=$($T $M/cut /tmp/r 5000001),$($T /tmp/c1 /tmp/r 5000001),$($T /tmp/c2 /tmp/r 5000001); "
            "cp $M/big $M/cut2; S0=$($T $M/cut2 /tmp/r 25165824); truncate -s 5000001 $M/cut2; S1=$($T $M/cut2 /tmp/r 5000001); "
            "truncate -s 9000000 $M/cut2; S2=$($T $M/cut2 /tmp/r 5000001); sync; echo 3 > /proc/sys/vm/drop_caches; "
            "echo CUTSTEPS=$S0,$S1,$S2,$($T $M/cut2 /tmp/r 5000001),$($T $M/cut /tmp/r 5000001); rm $M/cut2; "
            "echo CUTNOT=$($T $M/cut /tmp/r 5000101); "
            "cp /bin/busybox $M/prog 2>/dev/null || cp /bin/sh $M/prog; chmod 755 $M/prog; $M/prog sh -c 'exit 7' 2>/dev/null; R=$?; "
            "[ $R = 7 ] || { $M/prog -c 'exit 7'; R=$?; }; echo PROG=$R; "
            "mkdir $M/s; i=0; while [ $i -lt 400 ]; do echo file $i > $M/s/$i; i=$((i+1)); done; echo SMALL=$(cat $M/s/* | wc -l); "
            "V=$(printf '%0100d' 5); touch $M/attr; i=0; while [ $i -lt 120 ]; do xattr -w user.n$i $V$i $M/attr || break; i=$((i+1)); done; "
            "echo ATTRS=$i ATTR77=$([ \"$(xattr -p user.n77 $M/attr)\" = ${V}77 ]; echo $?); "
            "cp /bin/sh $M/held; exec 9<$M/held; rm $M/held; echo HELD=$(wc -c <&9 | tr -d ' '),$(wc -c < /bin/sh | tr -d ' '); exec 9<&-; "
            "sync; echo END1", timeout=600)
        print(out.strip()[-1500:])
        check("A mounts read-write", val(out, "MNT") == "0", out)
        check("fsx: write, truncate, mmap and fsync agree with a shadow buffer", val(out, "FSX") == "0", out)
        check("the source of the copies is 24 MiB", val(out, "RSIZE") == "25165824", f"RSIZE={val(out, 'RSIZE')}")
        check("a copy reads back, also from the disk", (val(out, "CP"), val(out, "CMP"), val(out, "CMPCOLD")) == ("0", "0", "0"), out)
        check("control: a file with other contents is not taken for the copy", val(out, "CMPNOT") == "1", out)
        check("append", val(out, "APP") == "one,two,", out)
        check("files of a few bytes are read from the disk", val(out, "TINY") == "one,two,short,one,", f"TINY={val(out, 'TINY')}")
        check("a file cut and made longer reads zeros behind the cut", val(out, "CUT") == "0,5000001,9000000,0",
              f"CUT={val(out, 'CUT')} (first other byte: file, its copy, the source's copy) CUTAT={val(out, 'CUTAT')}")
        check("the same bytes before the cut in the file and its copies", val(out, "CUTAT") == "same,same,same", f"CUTAT={val(out, 'CUTAT')}")
        check("a second file after the copy, the cut, the growth, and both from the disk", val(out, "CUTSTEPS") == "same,same,same,same,same",
              f"CUTSTEPS={val(out, 'CUTSTEPS')}")
        check("control: the byte behind the cut is noticed", re.match(r"at=50000\d\d:a=0:", val(out, "CUTNOT") or ""), f"CUTNOT={val(out, 'CUTNOT')}")
        check("a program copied there runs", val(out, "PROG") == "7", out)
        check("400 small files", val(out, "SMALL") == "400", out)
        check("120 attributes on one file", val(out, "ATTRS") == "120" and "ATTR77=0" in out, out)
        held = (val(out, "HELD") or "").split(",")
        check("a file removed while open is still read", len(held) == 2 and held[0] == held[1] != "0", out)
        out = x.guest(
            SAME + "M=/mnt/a; dd if=/dev/zero of=$M/fill bs=1M 2>/dev/null; echo FULL=$?; echo x > $M/s/late 2>/dev/null; sync; echo SYNC=$?; "
            "rm $M/fill; echo RM=$?; sync; cp /tmp/r $M/again; echo AGAIN=$?; same /tmp/r $M/again; echo CMP2=$?; "
            + sums_cmd("W", "$M") + "umount $M; echo UMNT=$?; mount -t xfs $(findl rda) $M; echo REMNT=$?; " + sums_cmd("C", "$M") +
            "/bin/killmt 200 fsmark $M; echo KILLMT=$?; echo LEFT=$(grep -c ' /mnt/a ' /proc/mounts); "
            "mount -t xfs $(findl rda) $M; " + sums_cmd("K", "$M") + "umount $M; echo UMNT2=$?; "
            "N=/mnt/b; mkdir -p $N; mount -t xfs $(findl rdb) $N; echo BMNT=$?; "
            f"mkdir $N/nd; i=0; while [ $i -lt {NODES} ]; do : > $N/nd/a-longer-name-$i || break; i=$((i+1)); done; echo NDN=$i; "
            f"V=$(printf '%0100d' 5); touch $N/nattr; i=0; while [ $i -lt {NATTRS} ]; do xattr -w user.n$i $V$i $N/nattr || break; i=$((i+1)); done; echo NAN=$i; "
            "cp /tmp/r $N/kept; sync $N/kept; echo KEPT=$?; "
            "echo RSUM=$(sha256sum < /tmp/r | cut -c1-64); echo KSUM=$(sha256sum < $N/kept | cut -c1-64); echo more > $N/lost; echo END2", timeout=1000)
        print(out.strip()[-3500:])
        check("a full volume refuses the write, a sync works, the space comes back",
              val(out, "FULL") not in (None, "0") and val(out, "SYNC") == "0" and val(out, "RM") == "0" and val(out, "AGAIN") == "0" and val(out, "CMP2") == "0", out)
        check("umount", val(out, "UMNT") == "0", out)
        check("killmt: processes killed while they write and sync leave a volume that can be unmounted", val(out, "KILLMT") == "0" and val(out, "LEFT") == "0", out)
        check("B: a file is written and fsynced", val(out, "BMNT") == "0" and val(out, "KEPT") == "0" and len(val(out, "KSUM") or "") == 64 and val(out, "KSUM") == val(out, "RSUM"), out)
        check("B: a directory and an attribute list in the node form", (val(out, "NDN"), val(out, "NAN")) == (str(NODES), str(NATTRS)), out)
        ksum, written, cold, killed = val(out, "KSUM"), sums(out, "W"), sums(out, "C"), sums(out, "K")
        check("every file can be read: warm, after a new mount, after the kills", not unread(written=written, cold=cold, killed=killed),
              f"{unread(written=written, cold=cold, killed=killed)} {' '.join(re.findall(r'sha256sum: .*', out)[:3])}")
        check("the copies are the source", written["big"] == written["again"] == ksum, f"{written} {ksum}")
        check("after umount and mount the files are what was written", val(out, "REMNT") == "0" and not other(written, cold), f"{other(written, cold)}")
        check("after the kills too", val(out, "UMNT2") == "0" and not other(cold, killed), f"{other(cold, killed)}")
        subprocess.run(["pkill", "-9", "-f", f"qemu.*{tmp}"])  # no umount: the machine dies
        stop()
        check("A: the log is clean", is_clean(a))
        r = x.run(["xfs_repair", "-n", a])
        check("A: xfs_repair -n clean", r.returncode == 0, r.stdout + r.stderr)
        lx = x.linux_sh(a, tmp, "cd /mnt/t && " + sums_cmd("L", ".") + "echo S=$(cat s/* | wc -l) X=$(getfattr -d attr 2>/dev/null | grep -c user.n)")
        linux = sums(lx, "L")
        check("A: Linux can read every file", not unread(linux=linux), f"{unread(linux=linux)}")
        check("A: Linux reads the same", not other(written, linux), f"{other(written, linux)}")
        check("A: Linux sees the small files and the attributes", re.search(r"S=40[01]\b", lx) and "X=120" in lx, lx)
        check("control: the log of B is dirty", not is_clean(b))
        # Linux replays the log of a copy. Nothing of B went to its place on the disk by itself: without the replay it is not there.
        c = os.path.join(tmp, "b-linux.img")
        subprocess.run(["cp", "--sparse=always", b, c], check=True)
        q = x.linuxtool.mount_run(c, "xfs", "cd /mnt/t && " + COUNT, writable=False, options="norecovery,nouuid")
        check("control: without the replay Linux does not see them", "ND=0 NA=0" in q.stdout, q.stdout + q.stderr + q.kernel_log[-400:])
        q = x.linuxtool.mount_run(c, "xfs", "cd /mnt/t && echo K=$(sha256sum < kept | cut -c1-64) && " + COUNT, options="nouuid")
        check("B: Linux replays our log: the file, the directory and the attributes are there",
              q.returncode == 0 and f"K={ksum}" in q.stdout and f"ND={NODES} NA={NATTRS}" in q.stdout, q.stdout + q.stderr + q.kernel_log[-400:])
        r = x.run(["xfs_repair", "-n", c])
        check("B: xfs_repair -n clean after Linux replayed the log", r.returncode == 0, r.stdout + r.stderr)
        os.unlink(c)
        # ---------------- boot 2: no recovery without the knob ----------------
        subprocess.run(["cp", "--sparse=always", b, b + ".pre"], check=True)
        if not x.boot(arch, tmp, "norec", knobs, [b]):
            return 1
        out = x.guest("mkdir -p /mnt/b; mount -t xfs -o rw $(findl rdb) /mnt/b 2>/dev/null; echo R=$?")
        stop()
        check("without xfs.rw_recover the dirty volume is refused and unchanged", val(out, "R") not in (None, "0") and x.same(b, b + ".pre"), out)
        # ---------------- boot 3 ----------------
        if not x.boot(arch, tmp, "rec", knobs + " xfs.rw_recover=1", [b]):
            return 1
        out = x.guest("N=/mnt/b; mkdir -p $N; mount -t xfs $(findl rdb) $N; echo R=$?; echo RW=$(grep ' /mnt/b ' /proc/mounts | grep -c ' rw[ ,]'); "
                      "echo KSUM=$(sha256sum < $N/kept | cut -c1-64); cp $N/kept $N/copy; echo CP=$?; umount $N; echo UMNT=$?")
        print(out.strip()[-600:])
        stop()
        check("the dirty volume is recovered and mounted read-write", val(out, "R") == "0" and val(out, "RW") == "1", out)
        check("what was fsynced before the kill is there", ksum is not None and val(out, "KSUM") == ksum, out)
        check("it can be written and unmounted", val(out, "CP") == "0" and val(out, "UMNT") == "0", out)
        check("B: the log is clean", is_clean(b))
        r = x.run(["xfs_repair", "-n", b])
        check("B: xfs_repair -n clean", r.returncode == 0, r.stdout + r.stderr)
        lx = x.linux_sh(b, tmp, "cd /mnt/t && echo K=$(sha256sum < kept | cut -c1-64) C=$(sha256sum < copy | cut -c1-64) && " + COUNT)
        check("B: Linux reads the same", f"K={ksum} C={ksum}" in lx and f"ND={NODES} NA={NATTRS}" in lx, lx)
        # ---------------- boot 4: files that share blocks ----------------
        if not x.boot(arch, tmp, "clone", knobs + " xfs.rw_reflink=1", [a]):
            return 1
        out = x.guest("M=/mnt/a; mkdir -p $M; mount -t xfs $(findl rda) $M; echo MNT=$?; /bin/f2fstest clone $M; echo CLONE=$?; "
                      "/bin/f2fstest fsx $M 3000 9 >/tmp/fsx.out 2>&1; echo FSX=$?; cp $M/clone_dst $M/copy; "
                      "for n in clone_src clone_dst clone_part copy; do echo G_$n=$(sha256sum < $M/$n | cut -c1-64); done; "
                      "umount $M; echo UMNT=$?", timeout=600)
        print(out.strip()[-1200:])
        stop()
        check("clones: FICLONE, FICLONERANGE and copy_file_range", x.val(out, "MNT") == "0" and x.val(out, "CLONE") == "0", out)
        check("fsx with the option", x.val(out, "FSX") == "0" and x.val(out, "UMNT") == "0", out)
        r = x.run(["xfs_repair", "-n", a])
        check("A with clones: the log is clean, xfs_repair -n clean", is_clean(a) and r.returncode == 0, r.stdout + r.stderr)
        two = [places(a, n) for n in ("clone_src", "clone_dst")]
        lx = x.linux_sh(a, tmp, "cd /mnt/t && for n in clone_src clone_dst clone_part copy; do echo L_$n=$(sha256sum < $n | cut -c1-64); done")
        names = ("clone_src", "clone_dst", "clone_part", "copy")
        check("Linux reads the clones as the guest did", all(len(x.val(out, "G_" + n) or "") == 64 and x.val(out, "G_" + n) == x.val(lx, "L_" + n) for n in names), out + lx)
        # block 7 was written in the clone, block 9 in the source
        check("the clone has the blocks of the source but the written ones", len(two[0]) == len(two[1]) == 2048
              and sorted(k for k in two[0] if two[0][k] != two[1][k]) == [7, 9], f"{len(two[0])} {len(two[1])}")
        if other(written, linux) or other(written, cold) or other(cold, killed):
            # B/kept is the source of the copies: what stands in A in its place?
            kept, _ = on_disk(b, "kept")
            ref = b"".join(kept[i] for i in sorted(kept))[:25165824]
            print("source from B is whole:", hashlib.sha256(ref).hexdigest() == ksum)
            for n, size, src in (("big", 25165824, ref), ("again", 25165824, ref), ("cut", 9000000, ref[:5000001] + bytes(3999999))):
                print("A on the disk,", what_differs(a, n, src, size))
    finally:
        stop()
        shutil.rmtree(tmp, ignore_errors=True)
    ok = bool(CHECKS) and all(CHECKS)
    print("PASS xfsrwdata" if ok else "FAIL xfsrwdata")
    return 0 if ok else 1


if __name__ == "__main__":
    sys.exit(main())
