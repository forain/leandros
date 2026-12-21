"""Write a disk image as a sparse file.

The image is truncated to its full size and only the non-zero 4 KiB-aligned
runs are written; zero runs become holes (APFS/ext4/xfs all support them), so
the free-space margin of an image costs no disk blocks. The file reads back
byte-identical to a dense write.
"""
import os
import struct
import uuid
import zlib

_BS = 4096
_ZERO = bytes(_BS)


def write_sparse(path, image):
    mv = memoryview(image)
    n = len(mv)
    with open(path, "wb") as f:
        f.truncate(n)
        pos = 0
        while pos < n:
            # skip zero blocks
            while pos < n and mv[pos:pos + _BS] == _ZERO[:min(_BS, n - pos)]:
                pos += _BS
            if pos >= n:
                break
            start = pos
            while pos < n and mv[pos:pos + _BS] != _ZERO[:min(_BS, n - pos)]:
                pos += _BS
            f.seek(start)
            f.write(mv[start:min(pos, n)])


def inject(dst, src, offset):
    """Copy `src` into the existing file `dst` at byte `offset` (dd conv=notrunc
    seek=...), skipping all-zero 4 KiB blocks so holes in `dst` stay holes.
    `offset` must be 4 KiB aligned."""
    assert offset % _BS == 0
    with open(src, "rb") as s, open(dst, "r+b") as d:
        pos = 0
        while True:
            blk = s.read(_BS)
            if not blk:
                break
            if blk != _ZERO[:len(blk)]:
                d.seek(offset + pos)
                d.write(blk)
            pos += len(blk)


_SECT = 512
_ESP = "C12A7328-F81F-11D2-BA4B-00A0C93EC93B"


def _guid_bytes(g):
    return uuid.UUID(str(g)).bytes_le


def write_gpt(path, first=2048, ptype=_ESP, part_guid=None, disk_guid=None,
              seed=None, name=""):
    """Write a protective MBR and a GPT with one partition (`first` to the last
    usable sector) into the existing file `path`, in pure Python (no sync(2),
    unlike macOS sgdisk). Layout matches `sgdisk -n 1:<first>:0 -t 1:<type>`:
    128 entries of 128 bytes, first usable LBA 34, last usable = total - 34.
    GUIDs are random unless `seed` is given (then derived from it)."""
    total = os.path.getsize(path) // _SECT
    if seed is not None:
        import hashlib
        def d(tag):
            return uuid.UUID(bytes=hashlib.sha256(f"{seed}/{tag}".encode()).digest()[:16], version=4)
        disk_guid = disk_guid or d("disk")
        part_guid = part_guid or d("part")
    disk_guid = disk_guid or uuid.uuid4()
    part_guid = part_guid or uuid.uuid4()
    nent, esz = 128, 128
    arr_secs = nent * esz // _SECT
    first_usable, last_usable = 2 + arr_secs, total - 2 - arr_secs
    assert last_usable > first
    ent = (_guid_bytes(ptype) + _guid_bytes(part_guid)
           + struct.pack("<QQQ", first, last_usable, 0)
           + name.encode("utf-16-le")[:72].ljust(72, b"\0"))
    arr = ent.ljust(nent * esz, b"\0")
    acrc = zlib.crc32(arr)

    def header(cur, other, entlba):
        h = struct.pack("<8sIIIIQQQQ16sQIII", b"EFI PART", 0x10000, 92, 0, 0,
                        cur, other, first_usable, last_usable,
                        _guid_bytes(disk_guid), entlba, nent, esz, acrc)
        h = h[:16] + struct.pack("<I", zlib.crc32(h)) + h[20:]
        return h.ljust(_SECT, b"\0")

    mbr = bytearray(_SECT)
    mbr[446:462] = struct.pack("<BBBBBBBBII", 0, 0, 2, 0, 0xEE, 0xFF, 0xFF, 0xFF,
                               1, min(total - 1, 0xFFFFFFFF))
    mbr[510:512] = b"\x55\xaa"
    with open(path, "r+b") as f:
        f.seek(0); f.write(mbr)
        f.seek(_SECT); f.write(header(1, total - 1, 2))
        f.seek(2 * _SECT); f.write(arr)
        f.seek((total - 1 - arr_secs) * _SECT); f.write(arr)
        f.seek((total - 1) * _SECT); f.write(header(total - 1, 1, total - 1 - arr_secs))


if __name__ == "__main__":
    import sys
    if len(sys.argv) == 5 and sys.argv[1] == "inject":
        inject(sys.argv[2], sys.argv[3], int(sys.argv[4]))
    elif len(sys.argv) >= 3 and sys.argv[1] == "gpt":
        # gpt IMG [--type GUID] [--part-guid GUID] [--first LBA] [--seed S]
        import argparse
        ap = argparse.ArgumentParser(prog="sparseimg.py gpt")
        ap.add_argument("img")
        ap.add_argument("--type", default=_ESP)
        ap.add_argument("--part-guid")
        ap.add_argument("--disk-guid")
        ap.add_argument("--first", type=int, default=2048)
        ap.add_argument("--seed", default=os.environ.get("LEANDROS_GPT_SEED"))
        a = ap.parse_args(sys.argv[2:])
        write_gpt(a.img, a.first, a.type, a.part_guid, a.disk_guid, a.seed)
    else:
        sys.exit("usage: sparseimg.py inject DST SRC OFFSET_BYTES | gpt IMG [--type G] [--part-guid G] [--first LBA] [--seed S]")
