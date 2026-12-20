#!/usr/bin/env python3
"""rwgatepatch.py IMG FIELD=VALUE... -- set fields of the primary superblock of an image FILE (bypassing xfs_db's write
verifier, which refuses the nonsense values the gate tests need) and fix its CRC. FIELD = name below; VALUE = integer.
Offsets: the on-disk superblock layout (xfs-core sb.rs)."""
import struct, sys
F = {"rblocks": (16, ">Q"), "rextents": (24, ">Q"), "logstart": (48, ">Q"), "versionnum": (100, ">H"), "qflags": (176, ">H"),
     "unit": (184, ">I"), "dirblklog": (192, ">B"), "width": (188, ">I"), "features2": (200, ">I"), "bad_features2": (204, ">I"), "features_ro_compat": (212, ">I"),
     "features_incompat": (216, ">I"), "features_log_incompat": (220, ">I"), "lsn": (240, ">Q")}
def crc32c(b):
    t = []
    for i in range(256):
        c = i
        for _ in range(8): c = (c >> 1) ^ (0x82F63B78 if c & 1 else 0)
        t.append(c)
    c = 0xFFFFFFFF
    for x in b: c = t[(c ^ x) & 0xFF] ^ (c >> 8)
    return c ^ 0xFFFFFFFF
def main():
    img = sys.argv[1]
    with open(img, "r+b") as f:
        sb = bytearray(f.read(512))
        assert bytes(sb[:4]) == b"XFSB", "no superblock"
        old = struct.unpack("<I", sb[224:228])[0]
        z = bytearray(sb); z[224:228] = b"\0\0\0\0"
        assert crc32c(z) == old, "crc recipe wrong"
        for a in sys.argv[2:]:
            k, v = a.split("=")
            off, fmt = F[k]
            sb[off:off + struct.calcsize(fmt)] = struct.pack(fmt, int(v, 0))
        z = bytearray(sb); z[224:228] = b"\0\0\0\0"
        sb[224:228] = struct.pack("<I", crc32c(z))
        f.seek(0); f.write(sb)
main()
