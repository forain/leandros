#!/usr/bin/env python3
"""Assemble the Raspberry Pi 5 release image from finished parts. No root rights, no loop device.

  mkimage.py --out IMG --version V --variant NAME --kernel kernel-direct.bin --initrd initrd.cpio --root f2fs-root.img
             --boot-dir DIR --cmdline TEXT [--epoch SECONDS] [--boot-mib 512]

Layout (the one scripts/prepare-rpi5-sdcard.sh writes to a card, which is the layout proven on the board):

  MBR
  p1  FAT32 (type 0x0c, active), label RPI5BOOT, 1 MiB .. 1 MiB + --boot-mib
        kernel.img (--kernel), initrd.cpio (--initrd), cmdline.txt (--cmdline) and every file below
        --boot-dir with its relative path (config.txt, the device tree, overlays/, licences/, ...)
  p2  type 0x83, the f2fs root image (--root) byte for byte; the partition is as long as the image

The image is as long as its content: a card or stick of any larger size takes it, and the space behind p2
stays unused (the root file system does not grow, see scripts/release/rpi5/README.md).

The output is the same for the same inputs: the FAT volume id and the MBR disk signature come from
--version and --variant, file times from --epoch (default $SOURCE_DATE_EPOCH, else 0). Nothing in the image
identifies the machine that built it.

@PARTUUID@ in --cmdline becomes the name of p2, <disk signature>-02. An SD image finds its root by the f2fs
label; the USB image has to use the partition's name, because a LeandrOS card in the slot has the same label.
The variant is part of the signature, so the card and the stick of one release have different ones.

Needs mkfs.vfat (dosfstools 4.2 or newer, for --invariant) and mcopy/mmd (mtools 4.0.36 or newer).
"""
import argparse
import hashlib
import os
import shutil
import struct
import subprocess
import sys
import tempfile

SECTOR = 512
MIB = 1 << 20
F2FS_MAGIC = 0xF2F52010
# What the firmware and the kernel need on p1; a missing one is an error here, not on the board.
REQUIRED_BOOT = ("config.txt", "bcm2712-rpi-5-b.dtb", "overlays/overlay_map.dtb", "overlays/bcm2712d0.dtbo")


def die(msg):
    sys.exit("mkimage: " + msg)


def run(cmd, env):
    r = subprocess.run(cmd, env=env, capture_output=True, text=True, errors="replace")
    if r.returncode:
        die("%s failed (%d): %s" % (cmd[0], r.returncode, (r.stdout + r.stderr).strip()[-600:]))


def mbr_entry(active, ptype, start, length):
    chs = b"\xfe\xff\xff"
    return struct.pack("<B3sB3sII", 0x80 if active else 0, chs, ptype, chs, start, length)


def copy_sparse(src, dst, dst_off, chunk=4 * MIB):
    """Copy src into dst at dst_off; runs of zero bytes become holes."""
    with open(src, "rb") as s:
        pos = 0
        while True:
            b = s.read(chunk)
            if not b:
                break
            if b.count(0) != len(b):
                dst.seek(dst_off + pos)
                dst.write(b)
            pos += len(b)


def boot_tree(boot_dir):
    """-> sorted [(path relative to boot_dir with '/', host path)]."""
    out = []
    for d, dirs, files in os.walk(boot_dir):
        dirs.sort()
        for f in sorted(files):
            host = os.path.join(d, f)
            out.append((os.path.relpath(host, boot_dir).replace(os.sep, "/"), host))
    return sorted(out)


def make_fat(path, size, files, volid, epoch):
    """files: [(path in the volume, host path)]."""
    env = dict(os.environ, SOURCE_DATE_EPOCH=str(epoch), TZ="UTC", MTOOLS_SKIP_CHECK="1")
    with open(path, "wb") as f:
        f.truncate(size)
    run(["mkfs.vfat", "--invariant", "-F", "32", "-n", "RPI5BOOT", "-i", volid, path], env)
    dirs = set()
    for rel, _ in files:
        parts = rel.split("/")[:-1]
        for i in range(1, len(parts) + 1):
            dirs.add("/".join(parts[:i]))
    for d in sorted(dirs):
        run(["mmd", "-i", path, "::/" + d], env)
    for rel, host in files:
        run(["mcopy", "-i", path, host, "::/" + rel], env)


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--out", required=True)
    ap.add_argument("--version", required=True)
    ap.add_argument("--variant", required=True)
    ap.add_argument("--kernel", required=True)
    ap.add_argument("--initrd", required=True)
    ap.add_argument("--root", required=True)
    ap.add_argument("--boot-dir", required=True)
    ap.add_argument("--cmdline", required=True)
    ap.add_argument("--epoch", type=int, default=int(os.environ.get("SOURCE_DATE_EPOCH") or 0))
    ap.add_argument("--boot-mib", type=int, default=512)
    a = ap.parse_args()

    for tool in ("mkfs.vfat", "mcopy", "mmd"):
        if not shutil.which(tool):
            die("%s not found (packages dosfstools and mtools)" % tool)
    for p in (a.kernel, a.initrd, a.root):
        if not os.path.isfile(p) or os.path.getsize(p) == 0:
            die("%s is missing or empty" % p)
    with open(a.root, "rb") as f:
        f.seek(1024)
        b = f.read(4)
    if len(b) != 4 or struct.unpack("<I", b)[0] != F2FS_MAGIC:
        die("%s is not an f2fs image" % a.root)
    root_bytes = os.path.getsize(a.root)
    if root_bytes % SECTOR:
        die("%s: size is not a multiple of %d" % (a.root, SECTOR))
    if "\n" in a.cmdline.strip() or "root=" not in a.cmdline:
        die("--cmdline must be one line with root=")
    if a.boot_mib < 64:
        die("--boot-mib below 64: mkfs.vfat makes no FAT32 that small")

    tree = boot_tree(a.boot_dir)
    names = {rel.lower() for rel, _ in tree}
    for need in REQUIRED_BOOT:
        if need.lower() not in names:
            die("%s is missing below %s" % (need, a.boot_dir))
    for own in ("kernel.img", "initrd.cpio", "cmdline.txt"):
        if own in names:
            die("%s below %s: this script writes that file itself" % (own, a.boot_dir))

    seed = hashlib.sha256(("leandros-rpi5-%s-%s" % (a.variant, a.version)).encode()).digest()
    volid = "%08x" % (struct.unpack("<I", seed[:4])[0] or 1)
    sig = struct.unpack("<I", seed[4:8])[0] or 1

    cmdline_text = a.cmdline.strip().replace("@PARTUUID@", "%08x-02" % sig)
    if "@" in cmdline_text:
        die("--cmdline has an unknown @NAME@")

    boot_start = MIB // SECTOR
    boot_len = a.boot_mib * MIB // SECTOR
    root_start = boot_start + boot_len
    root_len = -(-root_bytes // MIB) * MIB // SECTOR
    total = root_start + root_len
    if total > 0xFFFFFFFF:
        die("the image is too long for an MBR")

    with tempfile.TemporaryDirectory(dir=os.path.dirname(os.path.abspath(a.out))) as td:
        cmdline = os.path.join(td, "cmdline.txt")
        with open(cmdline, "w") as f:
            f.write(cmdline_text + "\n")
        files = sorted(tree + [("kernel.img", a.kernel), ("initrd.cpio", a.initrd), ("cmdline.txt", cmdline)])
        fat = os.path.join(td, "boot.fat")
        make_fat(fat, boot_len * SECTOR, files, volid, a.epoch)

        tmp = os.path.join(td, "image")
        with open(tmp, "wb") as f:
            f.truncate(total * SECTOR)
            mbr = bytearray(SECTOR)
            mbr[440:444] = struct.pack("<I", sig)
            mbr[446:462] = mbr_entry(True, 0x0C, boot_start, boot_len)
            mbr[462:478] = mbr_entry(False, 0x83, root_start, root_len)
            mbr[510:512] = b"\x55\xaa"
            f.write(mbr)
            copy_sparse(fat, f, boot_start * SECTOR)
            copy_sparse(a.root, f, root_start * SECTOR)
        os.replace(tmp, a.out)

    print("image %s: %d bytes (%d MiB)" % (a.out, total * SECTOR, total * SECTOR // MIB))
    print("  p1 FAT32 RPI5BOOT  sector %d, %d MiB, volume id %s, %d files" % (boot_start, a.boot_mib, volid, len(files)))
    print("  p2 f2fs root       sector %d, %d MiB" % (root_start, root_len * SECTOR // MIB))
    print("  disk signature %08x" % sig)
    print("  kernel command line: %s" % cmdline_text)


main()
