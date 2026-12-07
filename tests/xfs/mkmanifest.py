#!/usr/bin/env python3
"""Build the oracle manifest disk read by userland/xfsrotest (lane xfsrosrv).

  mkmanifest.py OUT.img NAME=ORACLE_DIR:IMAGE [NAME=ORACLE_DIR:IMAGE ...]

Sections "@@<name>.<kind> <nbytes>\n<bytes>" (kinds tree, hashes, symlinks, xattrs from the oracle
directory; uuid = the superblock UUID of IMAGE as 32 hex digits), then zero padding to 1 MiB (the block layer reads whole 4 KiB blocks).
"""
import sys

def main():
    out = sys.argv[1]
    with open(out, "wb") as f:
        for spec in sys.argv[2:]:
            name, rest = spec.split("=", 1)
            d, img = rest.split(":", 1)
            with open(img, "rb") as im:
                sb = im.read(64)
            assert sb[:4] == b"XFSB", img
            secs = {"uuid": sb[32:48].hex().encode()}
            for kind in ("tree", "hashes", "symlinks", "xattrs"):
                with open(f"{d}/{kind}.txt", "rb") as g:
                    secs[kind] = g.read()
            for kind, data in secs.items():
                f.write(f"@@{name}.{kind} {len(data)}\n".encode() + data)
        f.write(b"\0" * ((1 << 20) - f.tell() % (1 << 20)))

main()
