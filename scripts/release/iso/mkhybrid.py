#!/usr/bin/env python3
"""mkhybrid.py: turn an ISO 9660 image into the LeandrOS hybrid image (scripts/release/pc-iso.sh).

  mkhybrid.py make  <image.iso> --esp <esp.img> --root <root.f2fs> --seed <text> [--bios-boot]
  mkhybrid.py guids --seed <text>          print "disk=<guid> esp=<guid> root=<guid> bios=<guid>" and stop
  mkhybrid.py check <image.iso>            read the tables back and print the layout

`make` expects an image written by xorriso whose El Torito catalog has a UEFI entry that points at <esp.img>
(a FAT file system stored as a file of the ISO). It then

  1. appends <root.f2fs> at the next MiB boundary after the ISO file system (holes of the source stay holes);
  2. writes a GPT for 512-byte sectors into the ISO's unused system area (the first 32 KiB): partition 1 is the
     extent of <esp.img> inside the ISO, type EFI System; partition 2 is the appended root, type LeandrOS root,
     attribute bit 63 (no automatic mount); with --bios-boot partition 3 is one MiB before the root for the second
     stage of a BIOS boot loader (`limine bios-install` finds it by its type);
  3. writes the protective MBR, and the backup GPT in a last MiB.

So the one file is three things at once:
  * on a USB stick or a virtual disk (512-byte sectors): a GPT disk with an ESP and a root partition;
  * on an optical drive: an ISO 9660 disc with El Torito boot entries; the kernel finds the same GPT through
    drivers/src/partscan.rs gpt_512_on, because both partitions start and end on 2048-byte sectors;
  * for the installer: a boot disk with an ESP and an f2fs root it copies (userland/espctl/src/disks.rs reads the
    GPT by byte offset on any sector size).

The GUIDs come from --seed (the script passes version and input hashes), so the same inputs give the same bytes.
Standard library only.
"""
import argparse
import hashlib
import os
import struct
import sys
import uuid
import zlib

SECTOR = 512
CD = 2048
MIB = 1 << 20
ESP_TYPE = uuid.UUID("C12A7328-F81F-11D2-BA4B-00A0C93EC93B")
ROOT_TYPE = uuid.UUID("3F2D991B-D385-4FFF-9CF1-A0DB03062DE5")   # LeandrOS root (drivers/src/partscan.rs)
BIOS_TYPE = uuid.UUID("21686148-6449-6E6F-744E-656564454649")   # BIOS boot: Limine's second stage
NO_AUTO = 1 << 63
NENT, ESIZE = 128, 128


def die(msg):
    sys.exit(f"mkhybrid: {msg}")


def guid_of(seed, what):
    """A version-4-shaped GUID that depends only on the seed and the name."""
    h = bytearray(hashlib.sha256(f"leandros-pc-iso\0{seed}\0{what}".encode()).digest()[:16])
    h[6] = (h[6] & 0x0F) | 0x40
    h[8] = (h[8] & 0x3F) | 0x80
    return uuid.UUID(bytes=bytes(h))


def guids(seed):
    return {k: guid_of(seed, k) for k in ("disk", "esp", "root", "bios")}


def efi_entry_lba(f):
    """LBA (2048-byte sectors) of the image the El Torito UEFI entry boots."""
    f.seek(17 * CD)
    brvd = f.read(CD)
    if brvd[0] != 0 or brvd[1:6] != b"CD001" or not brvd[7:30].startswith(b"EL TORITO SPECIFICATION"):
        die("no El Torito boot record at sector 17")
    cat_lba = struct.unpack_from("<I", brvd, 0x47)[0]
    f.seek(cat_lba * CD)
    cat = f.read(CD)
    if cat[0] != 1 or cat[30:32] != b"\x55\xaa":
        die("bad El Torito validation entry")
    # Validation entry (platform at byte 1), initial/default entry, then section headers (0x90/0x91) and entries.
    platform = cat[1]
    off = 32
    if platform == 0xEF and cat[off] == 0x88:
        return struct.unpack_from("<I", cat, off + 8)[0]
    off += 32
    while off + 32 <= len(cat):
        ind = cat[off]
        if ind in (0x90, 0x91):
            platform = cat[off + 1]
            n = struct.unpack_from("<H", cat, off + 2)[0]
            for i in range(n):
                e = off + 32 * (i + 1)
                if platform == 0xEF and cat[e] == 0x88:
                    return struct.unpack_from("<I", cat, e + 8)[0]
            off += 32 * (n + 1)
            if ind == 0x91:
                break
        else:
            break
    die("the El Torito catalog has no bootable UEFI entry")


def copy_sparse(src, dst, dst_off):
    """Copy src into dst at dst_off; runs of zero blocks are skipped (dst is extended, never shrunk)."""
    blk = 1 << 20
    zero = bytes(blk)
    pos = 0
    while True:
        b = src.read(blk)
        if not b:
            break
        if b != zero[:len(b)]:
            dst.seek(dst_off + pos)
            dst.write(b)
        pos += len(b)
    return pos


def gpt_tables(total, disk_guid, parts):
    """(mbr, primary header, entries, backup header) for a disk of `total` 512-byte sectors.
    parts: [(type uuid, unique uuid, first, last, attrs, name)]."""
    ents = bytearray(NENT * ESIZE)
    for i, (t, u, first, last, attrs, name) in enumerate(parts):
        struct.pack_into("<16s16sQQQ72s", ents, i * ESIZE, t.bytes_le, u.bytes_le, first, last, attrs,
                         name.encode("utf-16-le"))
    ecrc = zlib.crc32(ents)
    first_usable, last_usable = 34, total - 34

    def header(my, other, ent_lba):
        h = bytearray(92)
        h[0:8] = b"EFI PART"
        struct.pack_into("<IIIIQQQQ", h, 8, 0x00010000, 92, 0, 0, my, other, first_usable, last_usable)
        h[56:72] = disk_guid.bytes_le
        struct.pack_into("<QIII", h, 72, ent_lba, NENT, ESIZE, ecrc)
        struct.pack_into("<I", h, 16, zlib.crc32(h))
        return bytes(h).ljust(SECTOR, b"\0")

    mbr = bytearray(SECTOR)
    # One protective entry, CHS fields at the "use LBA" value. Bytes 0..439 stay free for a boot loader's first stage.
    struct.pack_into("<B3sB3sII", mbr, 446, 0, b"\x00\x02\x00", 0xEE, b"\xfe\xff\xff", 1, min(total - 1, 0xFFFFFFFF))
    mbr[510:512] = b"\x55\xaa"
    return bytes(mbr), header(1, total - 1, 2), bytes(ents), header(total - 1, 1, total - 33)


def cmd_make(a):
    g = guids(a.seed)
    esp_bytes = os.path.getsize(a.esp)
    root_bytes = os.path.getsize(a.root)
    if esp_bytes % CD or root_bytes % 4096:
        die("the ESP image must be a multiple of 2048 bytes and the root image of 4096")
    with open(a.root, "rb") as r:
        r.seek(1024)
        if struct.unpack("<I", r.read(4))[0] != 0xF2F52010:
            die(f"{a.root} is not an f2fs volume")
    with open(a.image, "r+b") as f:
        iso_bytes = f.seek(0, os.SEEK_END)
        if iso_bytes % CD:
            die("the ISO image is not a multiple of 2048 bytes")
        f.seek(SECTOR)
        if any(f.read(34 * SECTOR - SECTOR)):
            die("the ISO's system area already holds a table (xorriso was asked for one?)")
        esp_lba = efi_entry_lba(f)
        esp_off = esp_lba * CD
        # The catalog entry must be the file we were given: same bytes at that place.
        with open(a.esp, "rb") as e:
            f.seek(esp_off)
            pos = 0
            while pos < esp_bytes:
                x, y = e.read(MIB), f.read(MIB)
                if x != y[:len(x)]:
                    die("the El Torito UEFI entry does not point at the given ESP image")
                pos += len(x)
        tail = (iso_bytes + MIB - 1) // MIB * MIB
        bios_off = tail if a.bios_boot else None
        root_off = tail + (MIB if a.bios_boot else 0)
        if a.bios_boot:
            f.truncate(root_off)                                          # zeros: the installer of the stage wants them
        with open(a.root, "rb") as r:
            copy_sparse(r, f, root_off)
        end = (root_off + root_bytes + MIB - 1) // MIB * MIB + MIB        # last MiB: backup GPT
        f.truncate(end)
        total = end // SECTOR
        parts = [
            (ESP_TYPE, g["esp"], esp_off // SECTOR, (esp_off + esp_bytes) // SECTOR - 1, 0, "LEANDROS ESP"),
            (ROOT_TYPE, g["root"], root_off // SECTOR, (root_off + root_bytes) // SECTOR - 1, NO_AUTO, "LEANDROS live root"),
        ]
        if a.bios_boot:
            # Listed third, so the ESP and the root stay partitions 1 and 2.
            parts.append((BIOS_TYPE, g["bios"], bios_off // SECTOR, root_off // SECTOR - 1, 0, "BIOS boot"))
        mbr, hdr, ents, bhdr = gpt_tables(total, g["disk"], parts)
        f.seek(0)
        boot = f.read(440)                       # nothing of ours; kept for whoever wrote it
        f.seek(0)
        f.write(boot + mbr[440:])
        f.write(hdr)
        f.write(ents)
        f.seek((total - 33) * SECTOR)
        f.write(ents)
        f.write(bhdr)
    print(f"mkhybrid: {end >> 20} MiB: ISO 9660 {iso_bytes >> 20} MiB, ESP {esp_bytes >> 20} MiB at {esp_off}, "
          f"root {root_bytes >> 20} MiB at {root_off}")


def read_layout(path):
    with open(path, "rb") as f:
        size = f.seek(0, os.SEEK_END)
        f.seek(0)
        mbr = f.read(SECTOR)
        if mbr[510:512] != b"\x55\xaa" or mbr[450] != 0xEE:
            die("no protective MBR")
        h = f.read(SECTOR)
        if h[:8] != b"EFI PART":
            die("no GPT header at byte 512")
        hh = bytearray(h[:92])
        hh[16:20] = bytes(4)
        if zlib.crc32(hh) != struct.unpack_from("<I", h, 16)[0]:
            die("GPT header CRC")
        ent_lba, n, esz, ecrc = struct.unpack_from("<QIII", h, 72)
        f.seek(ent_lba * SECTOR)
        ents = f.read(n * esz)
        if zlib.crc32(ents) != ecrc:
            die("GPT entries CRC")
        alt = struct.unpack_from("<Q", h, 32)[0]
        f.seek(alt * SECTOR)
        if f.read(8) != b"EFI PART" or (alt + 1) * SECTOR != size:
            die("no backup GPT header in the last sector")
        f.seek(16 * CD)
        pvd = f.read(CD)
        if pvd[1:6] != b"CD001":
            die("no ISO 9660 volume descriptor")
        out = {"size": size, "disk": str(uuid.UUID(bytes_le=h[56:72])), "parts": [],
               "iso_bytes": struct.unpack_from("<I", pvd, 80)[0] * CD, "volume": pvd[40:72].decode().strip()}
        for i in range(n):
            e = ents[i * esz:(i + 1) * esz]
            if e[:16] == bytes(16):
                continue
            first, last = struct.unpack_from("<QQ", e, 32)
            out["parts"].append({"n": i + 1, "type": str(uuid.UUID(bytes_le=e[0:16])), "uuid": str(uuid.UUID(bytes_le=e[16:32])),
                                 "start": first * SECTOR, "bytes": (last + 1 - first) * SECTOR})
        return out


def cmd_check(a):
    lay = read_layout(a.image)
    print(f"size={lay['size']} iso_bytes={lay['iso_bytes']} volume={lay['volume']} disk={lay['disk']}")
    for p in lay["parts"]:
        ok = p["start"] % CD == 0 and p["bytes"] % CD == 0
        print(f"p{p['n']} type={p['type']} uuid={p['uuid']} start={p['start']} bytes={p['bytes']}"
              f"{'' if ok else ' NOT-ON-2048'}")
        if not ok:
            die("a partition does not start and end on a 2048-byte sector")
    root = [p for p in lay["parts"] if p["type"].upper() == str(ROOT_TYPE).upper()]
    if len(root) != 1 or root[0]["start"] % 4096:
        die("want exactly one root partition, on a 4096-byte boundary")


def main():
    ap = argparse.ArgumentParser()
    sub = ap.add_subparsers(dest="cmd", required=True)
    m = sub.add_parser("make")
    m.add_argument("image")
    m.add_argument("--esp", required=True)
    m.add_argument("--root", required=True)
    m.add_argument("--seed", required=True)
    m.add_argument("--bios-boot", action="store_true", help="a 1 MiB BIOS boot partition (p3) before the root")
    m.set_defaults(fn=cmd_make)
    g = sub.add_parser("guids")
    g.add_argument("--seed", required=True)
    g.set_defaults(fn=lambda a: print(" ".join(f"{k}={v}" for k, v in guids(a.seed).items())))
    c = sub.add_parser("check")
    c.add_argument("image")
    c.set_defaults(fn=cmd_check)
    a = ap.parse_args()
    a.fn(a)


if __name__ == "__main__":
    main()
