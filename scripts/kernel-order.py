#!/usr/bin/env python3
"""kernel-order.py <list> <object or .rlib>... > <symbol ordering file for lld>

The kernel's hot functions in a fixed order, in front of all other code (scripts/kernel-link.sh, LEANDROS_KERNEL_ORDER=<list>).
A change anywhere else then no longer moves them, so it cannot change their speed by moving them over a cache set or a
branch-predictor slot; without this such a move alone gave up to 4 % in the speed tests.

<list> (linkers/hot-order.txt) has one pattern per line, `crate::module::function` with * and ?; # starts a comment. The
order of the output is that of the patterns, and by name within one. Names in the objects are Rust's v0 symbols; the crate
hashes in them, which differ between compilers and hosts, play no part. Generic code carries the names of its types too:
`sched::futex::*`. A pattern without a function is reported on stderr and is no error (the two architectures differ).
"""
import fnmatch
import re
import struct
import sys

TOKEN = re.compile(r"s[0-9A-Za-z]*_|B[0-9A-Za-z]*_|K[a-z]n?[0-9a-f]*_|(\d+)_?|.", re.S)


def path(sym):
    """crate::module::function of a v0 symbol, None for another name."""
    if not sym.startswith("_R"):
        return None
    out, i, s = [], 2, sym.split(".")[0]
    while i < len(s):
        m = TOKEN.match(s, i)
        i = m.end()
        if m.group(1):
            n = int(m.group(1))
            out.append(s[i:i + n])
            i += n
    return "::".join(out)


def members(data):
    """The object itself, or what an archive (.rlib of a build without fat LTO) holds."""
    if data[:8] != b"!<arch>\n":
        yield data
        return
    o = 8
    while o + 60 <= len(data):
        size = int(data[o + 48:o + 58])
        yield data[o + 60:o + 60 + size]
        o += 60 + size + (size & 1)


def functions(data):
    """Names of the functions an ELF64 little-endian object defines, in the object's order."""
    if data[:6] != b"\x7fELF\x02\x01":
        return []
    shoff, = struct.unpack_from("<Q", data, 40)
    entsize, num = struct.unpack_from("<HH", data, 58)
    if not shoff:
        return []
    if num == 0:                                    # more than 65279 sections (one per function): the count is in section 0
        num, = struct.unpack_from("<Q", data, shoff + 32)
    secs = [struct.unpack_from("<IIQQQQIIQQ", data, shoff + i * entsize) for i in range(num)]
    out = []
    for s in secs:
        if s[1] != 2:                               # SHT_SYMTAB
            continue
        names = secs[s[6]]
        for o in range(s[4], s[4] + s[5], 24):
            name, info, _, shndx = struct.unpack_from("<IBBH", data, o)
            if info & 15 == 2 and shndx:            # STT_FUNC, defined here
                a = names[4] + name
                out.append(data[a:data.index(b"\0", a)].decode())
    return out


def order(patterns, names):
    """(names in the order of the patterns, patterns that match nothing)"""
    known = sorted({(path(n), n) for n in names if path(n)})
    out, seen, empty = [], set(), []
    for p in patterns:
        rx = re.compile(fnmatch.translate(p))
        hit = [n for q, n in known if rx.match(q)]
        if not hit:
            empty.append(p)
        for n in hit:
            if n not in seen:
                seen.add(n)
                out.append(n)
    return out, empty


def main(argv):
    if len(argv) < 3:
        sys.exit(__doc__)
    with open(argv[1]) as f:
        patterns = [x for x in (line.split("#")[0].strip() for line in f) if x]
    names = []
    for o in argv[2:]:
        with open(o, "rb") as f:
            for m in members(f.read()):
                names += functions(m)
    out, empty = order(patterns, names)
    if not out:
        sys.exit("kernel-order: no function of %s is in the objects" % argv[1])
    print("kernel-order: %d hot functions first%s" % (len(out), "; nothing matches " + " ".join(empty) if empty else ""), file=sys.stderr)
    print("\n".join(out))


if __name__ == "__main__":
    main(sys.argv)
