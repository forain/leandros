#!/usr/bin/env python3
"""mkinitrd.py <dir> <out.cpio>: pack <dir> as a newc cpio archive.

The same tree always gives the same bytes: members in name order, numbered from 1, owned by root, time 0. cpio(1) stores
the host's inode numbers, owner and times, so two builds of one commit had different initrds.
"""
import os
import stat
import sys


def member(name, ino, mode, nlink, data):
    raw = name.encode() + b"\0"
    head = "070701" + "".join("%08X" % v for v in (ino, mode, 0, 0, nlink, 0, len(data), 0, 0, 0, 0, len(raw), 0))
    out = head.encode() + raw
    out += b"\0" * (-len(out) % 4) + data
    return out + b"\0" * (-len(out) % 4)


def main(top, dest):
    names = ["."]
    for d, dirs, files in os.walk(top):
        names += [os.path.relpath(os.path.join(d, n), top) for n in dirs + files]
    out = b""
    for ino, name in enumerate(sorted(names), 1):
        p = os.path.join(top, name)
        st = os.lstat(p)
        kind = stat.S_IFMT(st.st_mode)
        if kind == stat.S_IFREG:
            with open(p, "rb") as f:
                data = f.read()
            mode = kind | (0o755 if st.st_mode & 0o100 else 0o644)   # not the umask of the machine
        elif kind == stat.S_IFLNK:
            data, mode = os.readlink(p).encode(), kind | 0o777
        elif kind == stat.S_IFDIR:
            data, mode = b"", kind | 0o755
        else:
            sys.exit("mkinitrd: %s is neither file, link nor directory" % p)
        out += member(name, ino, mode, 2 if kind == stat.S_IFDIR else 1, data)
    out += member("TRAILER!!!", 0, 0, 1, b"")
    out += b"\0" * (-len(out) % 512)
    tmp = "%s.tmp%d" % (dest, os.getpid())
    with open(tmp, "wb") as f:
        f.write(out)
    os.replace(tmp, dest)


if __name__ == "__main__":
    if len(sys.argv) != 3:
        sys.exit(__doc__)
    main(*sys.argv[1:])
