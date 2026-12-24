#!/usr/bin/env python3
"""f2fsdamagetest.py [aarch64|x86_64] -- f2fs files whose block addresses are wrong, compressed files, inline data.

Linux makes a volume with a few files (linuxtool); this script changes their inodes; the guest part is `f2fstest damage`
(userland/f2fstest/src/damage.rs). Then the block a wrong address names must be as before, and the kernel must have
complained about the two wrong addresses and not about the compressed file.
"""
import os
import re
import shutil
import struct
import subprocess
import sys

HERE = os.path.dirname(os.path.abspath(__file__))
REPO = os.path.abspath(os.path.join(HERE, "..", "..", ".."))
caller = os.environ.get("LEANDROS_RUN_ID", "")
os.environ["LEANDROS_RUN_ID"] = f"{caller}-f2fsdmg" if caller else "f2fsdmg"
sys.path.insert(0, HERE)
import driver  # noqa: E402
import hostclean  # noqa: E402
import imgclone  # noqa: E402
import linuxtool  # noqa: E402
linuxtool.install_infra_hook()

BLOCK, LABEL, COMPRESS = 4096, "f2fsdamage", 0xFFFFFFFE
SIZES = {"bad": 3 * BLOCK, "far": 3 * BLOCK, "comp": 4 * BLOCK, "tail": 1000, "inl": 1000, "good": 3 * BLOCK}


def make(img):
    """The volume, with every inode block of the files changed. The first address behind the main area."""
    with open(img, "wb") as f:
        f.truncate(128 << 20)
    r = linuxtool.run(["mkfs.f2fs", "-q", "-f", "-l", LABEL, img], [img], writable=True)
    if r.rc != 0:
        sys.exit("mkfs.f2fs failed: " + (r.stdout + r.stderr)[-200:])
    script = "cd /mnt/t && " + " && ".join(f"head -c {n} /dev/zero | tr '\\000' '{name[0]}' > {name}" for name, n in SIZES.items())
    m = linuxtool.mount_run(img, "f2fs", script, writable=True)
    if m.rc != 0:
        sys.exit("cannot fill the volume: " + (m.stdout + m.stderr)[-200:])
    found = dict.fromkeys(SIZES, 0)
    with open(img, "r+b") as f:
        sb = f.read(BLOCK)[1024:]
        sit, main_at, segs = (struct.unpack_from("<I", sb, o)[0] for o in (80, 92, 68))
        end = main_at + segs * 512
        if struct.unpack_from("<I", sb, 2180)[0] & 0x20:   # inode checksums: the changed inodes would fail those
            sys.exit("mkfs.f2fs made a volume with inode checksums")
        for a in range(main_at, end):
            f.seek(a * BLOCK)
            b = bytearray(f.read(BLOCK))
            nid, ino = struct.unpack_from("<2I", b, 4072)
            name = bytes(b[92:92 + min(struct.unpack_from("<I", b, 88)[0], 255)]).decode("latin1")
            if nid != ino or nid == 0 or name not in SIZES or struct.unpack_from("<Q", b, 16)[0] != SIZES[name]:
                continue
            if bool(b[3] & 2) != (name in ("tail", "inl")):   # F2FS_INLINE_DATA
                sys.exit(f"{name} is not stored as expected (i_inline {b[3]:#x})")
            slots = 360 + (struct.unpack_from("<H", b, 360)[0] if b[3] & 0x20 else 0)
            if name == "bad":
                struct.pack_into("<I", b, slots + 4, sit)
            elif name == "far":
                struct.pack_into("<I", b, slots + 4, end)
            elif name == "comp":
                struct.pack_into("<I", b, 80, struct.unpack_from("<I", b, 80)[0] | 4)   # FS_COMPR_FL
                struct.pack_into("<I", b, slots, COMPRESS)
            f.seek(a * BLOCK)
            f.write(b)
            found[name] += 1
    if not all(found.values()):
        sys.exit(f"inodes not found: {found}")
    return sit, end


def main():
    arch = next((a for a in sys.argv[1:] if a in ("aarch64", "x86_64")), os.environ.get("LEANDROS_TEST_ARCH", "aarch64"))
    out = f"/tmp/f2fsdmg-{arch}{('-' + caller) if caller else ''}"
    shutil.rmtree(out, ignore_errors=True)
    os.makedirs(out)
    hostclean.track(out, glob="/tmp/f2fsdmg-*")
    img, boot = os.path.join(out, "damage.img"), os.path.join(out, "boot.img")
    sit, end = make(img)
    pci = "virtio-blk-pci,drive=dmg" + (",disable-legacy=on" if arch == "aarch64" else "")
    os.environ["LEANDROS_QEMU_EXTRA"] = (os.environ.get("LEANDROS_QEMU_EXTRA", "") + f" -drive if=none,id=dmg,format=raw,file={img} -device {pci}").strip()
    imgclone.clone_file(os.environ.get("LEANDROS_DISK_IMAGE") or os.path.join(REPO, f"leandros-limine-{arch}.img"), boot)
    os.environ["LEANDROS_DISK_IMAGE"] = boot
    scale = driver.wait_scale(arch)
    failed = []

    def run(c, t=60):
        return driver.serial_run(c, timeout=t * scale, arch=arch)["output"].replace("\r", "")

    try:
        driver.cmd_start(arch)
        driver.cmd_login("root", "root", timeout=int(90 * scale))
        o = run(f"mkdir -p /mnt/dmg && mount -t f2fs LABEL={LABEL} /mnt/dmg && echo MOUNT_OK")
        if "MOUNT_OK" not in o:
            failed.append("cannot mount: " + o[-200:])
        else:
            o = run("/bin/f2fstest damage /mnt/dmg", 180)
            print("\n".join("  " + l for l in o.splitlines() if l.startswith("DAMAGE")), flush=True)
            if "DAMAGE all PASS" not in o:
                failed.append("the guest part failed: " + o[-200:])
            log = run("dmesg | grep 'is outside the main area'; echo LOG_END")
            said = set(re.findall(r"data address (\d+) is outside", log))
            if said != {str(sit), str(end)}:
                failed.append(f"the log names the addresses {sorted(said)}, not {sit} and {end}")
            if "UMOUNTED" not in run("umount /mnt/dmg && echo UMOUNTED"):
                failed.append("umount failed")
    finally:
        driver.cmd_stop()
    with open(img, "rb") as f:
        f.seek(sit * BLOCK)
        if b"w" * 100 in f.read(BLOCK):   # what the guest tried to write
            failed.append("the block behind the wrong address was written")
    for l in failed:
        print("FAIL " + l)
    print("F2FSDAMAGE: " + ("PASS" if not failed else f"FAIL {len(failed)}"))
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main())
