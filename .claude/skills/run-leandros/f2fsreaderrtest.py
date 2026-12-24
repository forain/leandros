#!/usr/bin/env python3
"""f2fsreaderrtest.py [aarch64|x86_64] -- f2fs when a block cannot be read, judged by the guest and by Linux.

The guest part is `f2fstest rerr*` (userland/f2fstest/src/rerr.rs), the failures come from /proc/sys/vm/failnth. Boot 1:
  csum    a volume with inode checksums, its files made by Linux: every change of a file or a name while the inodes read
          have a wrong checksum: EIO, the file as before, and the volume goes on
  meta    the same with failing metadata reads: EIO, no more writes, and after umount and mount the volume works
  data    a file with unreadable data: EIO for that read and write only
          and a remount to read-only and an unmount whose write-back fails, a store that is under way while the volume goes
          read-only
  recs, home  files in a checkpoint and files only an fsync made durable; then the machine is killed. In `home` the host
          then wipes the blocks whose images are in the checkpoint's journal, as if the crash had cut the writes home
Boot 2:
  recs    mount(2), read-only and read-write, with each read of it failing in turn: it is there, writable or read-only
          (then for good), all files are there, and the failures change nothing on the volume
  home    the same for the writes of the journal replay and its flush: read-only, with all files
  csum    the same for a volume whose mount counts the reservations in all nodes (the host takes the mark that saves the
          count out of its checkpoint): a node it cannot read there
          leaves the mount writable
  lx      the same for a volume Linux left after a crash, with an orphan and fsync records: read-only mounts cannot be
          remounted read-write (that would drop them), and the first writable mount has everything
Then Linux checks every volume: fsck.f2fs clean, and the files are there.
"""
import hashlib
import os
import re
import shutil
import struct
import subprocess
import sys

HERE = os.path.dirname(os.path.abspath(__file__))
REPO = os.path.abspath(os.path.join(HERE, "..", "..", ".."))
caller = os.environ.get("LEANDROS_RUN_ID", "")
os.environ["LEANDROS_RUN_ID"] = f"{caller}-f2fsrerr" if caller else "f2fsrerr"
sys.path.insert(0, HERE)
import driver  # noqa: E402
import hostclean  # noqa: E402
import imgclone  # noqa: E402
import linuxtool  # noqa: E402
linuxtool.install_infra_hook()
sys.path.insert(0, os.path.join(REPO, "scripts"))
import f2fslx  # noqa: E402

VOLS = ["csum", "meta", "data", "recs", "home", "lx"]
OPS, RECS, LEN = 14, 12, 3 * 4096 + 2000   # userland/f2fstest/src/rerr.rs


def byte(i):
    return (i * 7 + 1) & 0xff


def md5(i):
    return hashlib.md5(bytes([byte(i)]) * LEN).hexdigest()


def make(vol, img):
    if vol == "lx":
        return make_crashed(img)
    if vol != "csum":
        subprocess.run([sys.executable, os.path.join(REPO, "scripts", "mkfs-f2fs-home.py"), "create", img, "--size", "64M"],
                       check=True, stdout=subprocess.DEVNULL)
        raw = f"rerr{vol}".encode("utf-16-le")
        with open(img, "r+b") as f:
            for base in (0, 4096):
                f.seek(base + 1024 + 124)
                f.write(raw + bytes(1024 - len(raw)))
        return
    with open(img, "wb") as f:
        f.truncate(128 << 20)
    r = linuxtool.run(["mkfs.f2fs", "-q", "-f", "-l", "rerrcsum", "-O", "extra_attr,inode_checksum", img], [img], writable=True)
    if r.rc != 0:
        sys.exit("mkfs.f2fs failed: " + (r.stdout + r.stderr)[-200:])
    one = lambda name, i: f"head -c {LEN} /dev/zero | tr '\\000' '\\{byte(i):03o}' > {name}"
    script = "cd /mnt/t && " + " && ".join([one(f"c{i:02}", i) + f" && mkdir d{i:02}" for i in range(OPS)] + [one("o00", 50)])
    m = linuxtool.mount_run(img, "f2fs", script, writable=True)
    if m.rc != 0:
        sys.exit("cannot fill the checksum volume: " + (m.stdout + m.stderr)[-200:])


def make_crashed(img):
    """What a power cut leaves of a volume Linux has mounted: g* and an unlinked open file in the checkpoint, h* only fsynced."""
    live = img + ".live"
    for p in (live, img):
        with open(p, "wb") as f:
            f.truncate(128 << 20)
    r = linuxtool.run(["mkfs.f2fs", "-q", "-f", "-l", "rerrlx", live], [live], writable=True)
    if r.rc != 0:
        sys.exit("mkfs.f2fs failed: " + (r.stdout + r.stderr)[-200:])
    one = lambda name, i, how="": f"head -c {LEN} /dev/zero | tr '\\000' '\\{byte(i):03o}' | dd of={name} bs={LEN} iflag=fullblock {how} 2>/dev/null"
    script = " && ".join(["mkdir -p /mnt/t", "mount -t f2fs /dev/lt0 /mnt/t", "cd /mnt/t"] + [one(f"g{i:02}", i + 1) for i in range(RECS)]
                         + [one("gone", 9), "exec 5<gone", "rm gone", "sync"] + [one(f"h{i:02}", i + 2, "conv=fsync") for i in range(RECS)]
                         + ["dd if=/dev/lt0 of=/dev/lt1 bs=1048576 2>/dev/null", "exec 5<&-", "cd /", "umount /mnt/t", "sync"])
    with linuxtool.Session([live, img], True) as s:
        rc, _, err = s.sh(script)
    if rc != 0:
        sys.exit("cannot make the crashed volume: " + err.decode(errors="replace")[-200:])
    os.unlink(live)
    with open(img, "rb") as f:
        def blk(a):
            f.seek(a * 4096)
            return f.read(4096)
        sb = blk(0)[1024:]
        cp = struct.unpack_from("<I", sb, 76)[0]
        pack = struct.unpack_from("<I", sb, 52)[0] // 2 * 512
        head = max((blk(cp), blk(cp + pack)), key=lambda b: struct.unpack_from("<Q", b, 0)[0])
        flags = struct.unpack_from("<I", head, 132)[0]
    if flags & 3 != 2:   # CP_UMOUNT_FLAG, CP_ORPHAN_PRESENT_FLAG
        sys.exit(f"the crashed volume has checkpoint flags {flags:#x}, not an orphan list without a clean unmount")

def drop_resv_mark(img):
    """Take the mark out of the newest checkpoint that says its count of reservations is good: as a kernel from before the
    mark left it, so the next mounts count. The number it vouched for, or None."""
    with open(img, "r+b") as f:
        def blk(a):
            f.seek(a * 4096)
            return bytearray(f.read(4096))
        sb = blk(0)[1024:]
        pack, cp = struct.unpack_from("<I", sb, 52)[0] // 2 * 512, struct.unpack_from("<I", sb, 76)[0]
        base = max((cp, cp + pack), key=lambda a: struct.unpack_from("<Q", blk(a), 0)[0])
        n = f2fslx.resv_mark(blk(base))
        for a in (base, base + struct.unpack_from("<I", blk(base), 136)[0] - 1):
            b = blk(a)
            b[f2fslx.CP_RESV_CNT:f2fslx.CP_RESV_SIG + 4] = bytes(12)
            f2fslx.seal_cp(b)
            f.seek(a * 4096)
            f.write(b)
        return n


def wipe_homes(img):
    """Zero the home of every block the newest checkpoint's journal holds. How many."""
    with open(img, "r+b") as f:
        def blk(a):
            f.seek(a * 4096)
            return f.read(4096)
        sb = blk(0)[1024:]
        u = lambda o: struct.unpack_from("<I", sb, o)[0]
        pack, cp = u(52) // 2 * 512, u(76)
        payload = struct.unpack_from("<I", sb, 1664)[0]
        base = max((cp, cp + pack), key=lambda a: struct.unpack_from("<Q", blk(a), 0)[0])
        head = blk(base)
        total, count, _crc, ext = struct.unpack_from("<4I", head, 3076)   # CPJ_BLOCKS_OFF (servers/f2fs/src/durable.rs)
        if head[3072:3076] == bytes(4) or ext:
            return 0
        homes = []
        for k in range(total - count):
            ix = blk(base + payload + 1 + k)
            if ix[:4] != b"LJIX":
                return 0
            homes += struct.unpack_from(f"<{struct.unpack_from('<I', ix, 4)[0]}I", ix, 16)
        for h in homes:
            f.seek(h * 4096)
            f.write(bytes(4096))
        return len(homes)


def linux_check(vol, img):
    r = linuxtool.run(["fsck.f2fs", "--dry-run", img], [img])
    bad = []
    if r.rc != 0:
        lines = [l.strip() for l in (r.stdout + r.stderr).splitlines() if re.search(r"ASSERT|Fail|FIX", l)]
        bad.append(f"fsck.f2fs rc {r.rc}: " + " | ".join(lines[:4])[:300])
    m = linuxtool.mount_run(img, "f2fs", 'cd /mnt/t && for f in $(find . -type f); do echo "SUM $f $(md5sum < $f)"; done', writable=True)
    if "LT_MOUNT_OK" not in m.stdout:
        return bad + ["Linux cannot mount it: " + m.kernel_log[-200:]]
    got = dict(re.findall(r"^SUM \./(\S+) ([0-9a-f]{32})", m.stdout, re.M))
    want = {"data": {"z00": md5(5), "z01": md5(4)}}.get(vol)
    if vol in ("csum", "meta"):
        want = {f"k{i:02}": md5(20 + i) for i in range(OPS)}
    elif vol in ("recs", "home", "lx"):
        want = {f"g{i:02}": md5(i + 1) for i in range(RECS)} | {f"h{i:02}": md5(i + 2) for i in range(RECS)}
    wrong = sorted(n for n in want if got.get(n) != want[n])
    if wrong:
        bad.append(f"Linux: {len(wrong)} files missing or wrong {wrong[:3]}")
    return bad


def main():
    arch = next((a for a in sys.argv[1:] if a in ("aarch64", "x86_64")), os.environ.get("LEANDROS_TEST_ARCH", "aarch64"))
    out = f"/tmp/f2fsrerr-{arch}{('-' + caller) if caller else ''}"
    shutil.rmtree(out, ignore_errors=True)
    os.makedirs(out)
    hostclean.track(out, glob="/tmp/f2fsrerr-*")
    extra, imgs = os.environ.get("LEANDROS_QEMU_EXTRA", ""), {}
    for v in VOLS:
        imgs[v] = os.path.join(out, v + ".img")
        make(v, imgs[v])
        pci = "virtio-blk-pci,drive=" + v + (",disable-legacy=on" if arch == "aarch64" else "")
        extra += f" -drive if=none,id={v},format=raw,file={imgs[v]} -device {pci}"
    os.environ["LEANDROS_QEMU_EXTRA"] = extra.strip()
    scale = driver.wait_scale(arch)
    failed, dev = [], {}

    def result(name, bad):
        line = f"readerr {name}: " + ("FAIL " + "; ".join(bad) if bad else "PASS")
        print(line, flush=True)
        if bad:
            failed.append(line)

    def boot():
        img = os.path.join(out, "boot.img")
        if os.path.exists(img):
            os.unlink(img)
        imgclone.clone_file(os.path.join(REPO, f"leandros-limine-{arch}.img"), img)
        subprocess.run([os.path.join(REPO, "scripts", "set-image-cmdline.sh"), img, "mm.failinj=1"], check=True, stdout=subprocess.DEVNULL)
        os.environ["LEANDROS_DISK_IMAGE"] = img
        driver.cmd_start(arch)
        driver.cmd_login("root", "root", timeout=int(90 * scale))

    def guest(v, cmd, last):
        """Run CMD; its RERR lines. LAST: the line that says it got to its end."""
        o = driver.serial_run(cmd, timeout=600 * scale, arch=arch)["output"]
        bad = [l.strip() for l in o.splitlines() if l.startswith("RERR") and "FAIL" in l]
        if not re.search(last + " PASS", o) and not bad:
            bad = ["the guest part did not finish: " + o[-300:]]
        for l in o.splitlines():
            if l.startswith("RERR"):
                print("  " + l.strip(), flush=True)
        return bad

    boot()
    for v in VOLS:
        # (`lx` stays as Linux left it)
        o = driver.serial_run(f"mkdir -p /mnt/{v} && mount -t f2fs {'-o ro ' if v == 'lx' else ''}LABEL=rerr{v} /mnt/{v} && grep ' /mnt/{v} ' /proc/mounts", timeout=60 * scale, arch=arch)["output"]
        m = re.search(r"^(/dev/\S+) /mnt/" + v, o, re.M)
        if not m:
            result(v, ["cannot mount: " + o[-200:]])
            continue
        dev[v] = m.group(1)
        run = f"/bin/f2fstest %s /mnt/{v} {dev[v]}"
        if v == "csum":
            bad = guest(v, run % "rerrops" + " f2fsicsum", "RERR ops")
        elif v == "meta":
            bad = guest(v, run % "rerrfill" + " && " + run % "rerrops" + " f2fsmeta", "RERR ops")
        elif v == "lx":
            bad = []
        elif v == "data":
            bad = guest(v, run % "rerrdata", "RERR data") + guest(v, run % "rerrro", "RERR ro")
            log = driver.serial_run("dmesg | grep -E 'F2FS. (umount|remount read-only refused)'", timeout=60 * scale, arch=arch)["output"]
            for want in ("remount read-only refused, the volume stays read-write: dirty pages could not be written, errno 5",
                         "umount: 1 pages could not be written, their data is lost: errno 5"):
                if want not in log:
                    bad.append(f"not in the log: {want}")
        else:
            bad = guest(v, run % "rerrrecs", "RERR recs")
        if v not in ("recs", "home"):
            u = driver.serial_run(f"umount /mnt/{v} && echo UMOUNTED", timeout=60 * scale, arch=arch)["output"]
            if "UMOUNTED" not in u:
                bad.append("umount failed")
        result(v + " (boot 1)", bad)
    why = driver.hard_kill()
    if why:
        result("hard kill", [why])
    n = wipe_homes(imgs["home"])
    result("wiped homes", [] if n else ["the checkpoint has no journal in its pack"])
    n = drop_resv_mark(imgs["csum"])
    result("dropped the reservation mark", [] if n is not None else ["the checkpoint has no mark"])
    boot()
    for v, how in (("recs", "f2fsmeta all"), ("home", "f2fshome home"), ("csum", "f2fsmeta count"), ("lx", "f2fsmeta linux")):
        if v in dev:
            bad = guest(v, f"mkdir -p /mnt/{v} && /bin/f2fstest rerrmount /mnt/{v} {dev[v]} {how}", "RERR check")
            result(v + " (boot 2)", bad)
    why = driver.hard_kill()
    if why:
        result("hard kill", [why])
    for v in VOLS:
        result(v + " (Linux)", linux_check(v, imgs[v]))
    print("\n".join(failed))
    print("F2FSREADERR: " + ("PASS" if not failed else f"FAIL {len(failed)}"))
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main())
