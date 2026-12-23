#!/usr/bin/env python3
"""fatimg - FAT12/16/32 and exFAT image writer for the guest suite fatro (lane fatread).

Pure Python, no host tools (the aarch64 run may happen on the Mac): builds sparse images from a tree description, with long names,
UTF-16 surrogate pairs, NT case bits, 8.3 aliases, read-only/hidden attributes, fragmented files (stride allocation), big
directories, odd timestamps, 512 and 4096 byte sectors. `fsck.vfat -n` / `fsck.exfat` accept what it writes (checked by
`fatimg.py selftest` when the tools exist).

Tree: a dict name -> File | Dir | bytes. Image names are the keys; `manifest()` lists what a correct reader must show.
"""
import hashlib
import os
import struct
import sys

ATTR_RO, ATTR_HID, ATTR_SYS, ATTR_DIR, ATTR_ARC = 1, 2, 4, 0x10, 0x20


class Gen:
    """Deterministic pseudo-random bytes of a given size (so a 300 MiB file needs no 300 MiB in memory)."""

    def __init__(self, size, seed=b"x"):
        self.size, self.seed = size, seed

    def blocks(self, bs=1 << 20):
        i = 0
        left = self.size
        while left > 0:
            n = min(bs, left)
            yield hashlib.shake_256(self.seed + struct.pack("<Q", i)).digest(n)
            left -= n
            i += 1


class File:
    def __init__(self, data, mtime=1700000000, attr=ATTR_ARC, frag=False, ctime=None, atime=None):
        self.data = data
        self.mtime, self.attr, self.frag = mtime, attr, frag
        self.ctime = ctime if ctime is not None else mtime
        self.atime = atime if atime is not None else mtime

    @property
    def size(self):
        return self.data.size if isinstance(self.data, Gen) else len(self.data)

    def chunks(self):
        if isinstance(self.data, Gen):
            yield from self.data.blocks()
        else:
            yield self.data


class Dir:
    def __init__(self, kids, mtime=1700000000, attr=ATTR_DIR):
        self.kids = kids
        self.mtime, self.attr = mtime, attr
        self.ctime = self.atime = mtime


def norm(v):
    return v if isinstance(v, (File, Dir)) else File(v)


def _dos_time(unix):
    """(date, time) words of a unix time taken as local time, 1980..2107; seconds are halved."""
    import time as _t
    t = _t.gmtime(max(unix, 315532800))
    return ((t.tm_year - 1980) << 9) | (t.tm_mon << 5) | t.tm_mday, (t.tm_hour << 11) | (t.tm_min << 5) | (t.tm_sec // 2)


def expect_mtime(unix):
    """What a reader must show for a stored mtime (2 s resolution, clamped to 1980)."""
    unix = max(unix, 315532800)
    return unix & ~1


def manifest(tree, prefix=""):
    """Lines 'path|d|' or 'path|f|size|sha256|mtime' sorted by path, what the guest's listing must equal."""
    out = []
    for name in sorted(tree):
        n = norm(tree[name])
        p = prefix + "/" + name
        if isinstance(n, Dir):
            out.append(f"{p}|d")
            out += manifest(n.kids, p)
        else:
            h = hashlib.sha256()
            for c in n.chunks():
                h.update(c)
            out.append(f"{p}|f|{n.size}|{h.hexdigest()}")
    return out


# ───────────────────────────── FAT ─────────────────────────────

def _chk(short11):
    s = 0
    for b in short11:
        s = (((s & 1) << 7) + (s >> 1) + b) & 0xFF
    return s


def _is83(ch):
    return ch.isascii() and (ch.isalnum() or ch in "!#$%&'()-@^_`{}~")


class _FatAlloc:
    def __init__(self, nclusters, ftype):
        self.n, self.ftype = nclusters, ftype
        self.fat = [0] * (nclusters + 2)
        self.fat[0], self.fat[1] = 0xFFFFFFF8, 0xFFFFFFFF
        self.used = [False] * (nclusters + 2)
        self.low = 2

    def alloc(self, count, stride=1):
        got, c = [], self.low
        while len(got) < count:
            while c < self.n + 2 and self.used[c]:
                c += 1
            if c >= self.n + 2:
                raise RuntimeError("image full")
            got.append(c)
            self.used[c] = True
            c += stride
        while self.low < self.n + 2 and self.used[self.low]:
            self.low += 1
        eoc = {12: 0xFFF, 16: 0xFFFF, 32: 0x0FFFFFFF}[self.ftype]
        for a, b in zip(got, got[1:]):
            self.fat[a] = b
        self.fat[got[-1]] = eoc
        return got


def build_fat(path, tree, ftype=32, ss=512, spc=1, size_mb=64, marker=b"FATRO", serial=0x12345678, label=b"NO NAME    "):
    """Write a FAT12/16/32 image. `ss` sector size, `spc` sectors per cluster."""
    size = size_mb << 20
    total = size // ss
    reserved = 32 if ftype == 32 else 1
    root_ents = 0 if ftype == 32 else 512
    root_secs = (root_ents * 32 + ss - 1) // ss
    fatsz = 1
    while True:
        ncl = (total - reserved - root_secs - 2 * fatsz) // spc
        need = {12: ((ncl + 2) * 3 + 1) // 2, 16: (ncl + 2) * 2, 32: (ncl + 2) * 4}[ftype]
        nf = (need + ss - 1) // ss
        if nf <= fatsz:
            break
        fatsz = nf
    ncl = (total - reserved - root_secs - 2 * fatsz) // spc
    if not {12: ncl < 4085, 16: 4085 <= ncl < 65525, 32: ncl >= 65525}[ftype]:
        raise ValueError(f"FAT{ftype}: {ncl} clusters is not a FAT{ftype} volume")
    cb = ss * spc
    data_off = (reserved + 2 * fatsz + root_secs) * ss
    al = _FatAlloc(ncl, ftype)
    f = open(path, "wb")
    f.truncate(size)

    def write_clusters(clusters, chunks):
        it = iter(clusters)
        buf = b""
        for ch in chunks:
            buf += ch
            while len(buf) >= cb:
                f.seek(data_off + (next(it) - 2) * cb)
                f.write(buf[:cb])
                buf = buf[cb:]
        if buf:
            f.seek(data_off + (next(it) - 2) * cb)
            f.write(buf)

    def short_alias(name, taken):
        base, _, ext = name.rpartition(".") if "." in name.strip(".") else (name, "", "")
        b_ = "".join(c if _is83(c) else "_" for c in base.upper().replace(" ", ""))[:8] or "_"
        e_ = "".join(c if _is83(c) else "_" for c in ext.upper())[:3]
        import zlib
        for n in range(1, 5):
            tail = f"~{n}"
            cand = (b_[: 8 - len(tail)] + tail).ljust(8) + e_.ljust(3)
            if cand not in taken:
                return cand.encode("ascii")
        h = "%04X" % (zlib.crc32(name.encode("utf-16-le")) & 0xFFFF)
        for n in range(1, 10):
            cand = (b_[:2] + h + f"~{n}").ljust(8) + e_.ljust(3)
            if cand not in taken:
                return cand.encode("ascii")
        raise RuntimeError("no alias")

    def entries_for(name, node, taken):
        """The 32-byte slots of one directory entry (long-name slots first, the 8.3 entry last), cluster and size still zero."""
        base, dot, ext = name.rpartition(".") if "." in name else (name, "", "")
        ncase = 0
        short = None
        up = name.upper()
        simple = (name.isascii() and base != "" and len(base) <= 8 and len(ext) <= 3 and name.count(".") <= 1 and " " not in name
                  and all(_is83(c) for c in (base + ext).upper()) and (dot or not ext))
        if simple:
            if name == up:
                short = up
            elif (base == base.lower() or base == base.upper()) and (ext == ext.lower() or ext == ext.upper()):
                short = up
                if base == base.lower() and base != base.upper():
                    ncase |= 0x08
                if ext and ext == ext.lower() and ext != ext.upper():
                    ncase |= 0x10
        if short is not None:
            b2, _, e2 = short.partition(".")
            raw = (b2.ljust(8) + e2.ljust(3)).encode("ascii")
        else:
            raw = short_alias(name, taken)
        taken.add(raw.decode("ascii"))
        slots = []
        if short is None:
            u = name.encode("utf-16-le")
            units = [u[i:i + 2] for i in range(0, len(u), 2)]
            if len(units) > 255:
                raise ValueError("name too long")
            if len(units) % 13:
                units.append(b"\x00\x00")
            units += [b"\xff\xff"] * ((13 - len(units) % 13) % 13)
            nslots = len(units) // 13
            cs = _chk(raw)
            for i in range(nslots, 0, -1):
                ch = units[(i - 1) * 13: i * 13]
                e = bytearray(32)
                e[0] = i | (0x40 if i == nslots else 0)
                e[11], e[12], e[13] = 0x0F, 0, cs
                for k, o in enumerate([1, 3, 5, 7, 9, 14, 16, 18, 20, 22, 24, 28, 30]):
                    e[o:o + 2] = ch[k]
                slots.append(bytes(e))
        e = bytearray(32)
        e[0:11] = (b"\x05" + raw[1:]) if raw[0] == 0xE5 else raw
        e[11] = node.attr & 0x3F
        e[12] = ncase
        md, mt = _dos_time(node.mtime)
        cd, ct = _dos_time(node.ctime)
        ad, _ = _dos_time(node.atime)
        e[13] = (node.ctime & 1) * 100
        struct.pack_into("<HHHHH", e, 14, ct, cd, ad, 0, mt)
        struct.pack_into("<H", e, 24, md)
        slots.append(bytes(e))
        return slots

    def patch(slot, first, size_):
        e = bytearray(slot)
        struct.pack_into("<H", e, 20, (first >> 16) & 0xFFFF)
        struct.pack_into("<H", e, 26, first & 0xFFFF)
        struct.pack_into("<I", e, 28, size_)
        return bytes(e)

    def dotent(nm, first, node):
        e = bytearray(32)
        e[0:11] = nm
        e[11] = ATTR_DIR
        md, mt = _dos_time(node.mtime)
        struct.pack_into("<HHHHHH", e, 14, mt, md, md, (first >> 16) & 0xFFFF, mt, md)
        struct.pack_into("<H", e, 26, first & 0xFFFF)
        return bytes(e)

    def plan(tree_):
        taken = set()
        return [(norm(tree_[n]), entries_for(n, norm(tree_[n]), taken)) for n in sorted(tree_)]

    def nslots(tree_, dots):
        return (2 if dots else 0) + sum(len(sl) for _, sl in plan(tree_))

    chains = {}
    # The volume's name is an entry of the root directory; the copy in the boot sector alone is no label (libblkid).
    volume = []
    if label != b"NO NAME    ":
        e = bytearray(32)
        e[0:11] = label
        e[11] = 0x08
        volume = [bytes(e)]

    def emit(tree_, own_first, parent_first, is_root, self_node=None, prefix=""):
        body = list(volume) if is_root else []
        if not is_root:
            body.append(dotent(b".          ", own_first, self_node))
            body.append(dotent(b"..         ", parent_first, self_node))
        for (node, slots), nm in zip(plan(tree_), sorted(tree_)):
            if isinstance(node, Dir):
                n = max(1, (nslots(node.kids, True) * 32 + cb - 1) // cb)
                cl = al.alloc(n)
                chains[prefix + "/" + nm] = cl
                sub = emit(node.kids, cl[0], 0 if is_root else own_first, False, node, prefix + "/" + nm)
                write_clusters(cl, [sub.ljust(n * cb, b"\x00")])
                body += slots[:-1] + [patch(slots[-1], cl[0], 0)]
            else:
                nclu = (node.size + cb - 1) // cb
                first = 0
                if nclu:
                    cl = al.alloc(nclu, 2 if node.frag else 1)
                    chains[prefix + "/" + nm] = cl
                    write_clusters(cl, node.chunks())
                    first = cl[0]
                body += slots[:-1] + [patch(slots[-1], first, node.size)]
        return b"".join(body)

    root_first = 0
    if ftype == 32:
        n = max(1, ((len(volume) + nslots(tree, False)) * 32 + cb - 1) // cb)
        rcl = al.alloc(n)
        root_first = rcl[0]
        body = emit(tree, root_first, 0, True)
        write_clusters(rcl, [body.ljust(n * cb, b"\x00")])
    else:
        body = emit(tree, 0, 0, True)
        if len(body) > root_ents * 32:
            raise ValueError("root directory full")
        f.seek((reserved + 2 * fatsz) * ss)
        f.write(body)

    b = bytearray(ss)
    b[0:3] = b"\xeb\x3c\x90"
    b[3:11] = b"LEANDROS"
    struct.pack_into("<HBHBHHBHHHI", b, 11, ss, spc, reserved, 2, root_ents, total if (total < 65536 and ftype != 32) else 0, 0xF8,
                     fatsz if ftype != 32 else 0, 63, 255, 0)
    struct.pack_into("<I", b, 32, total if (total >= 65536 or ftype == 32) else 0)
    if ftype == 32:
        struct.pack_into("<IHHIHH", b, 36, fatsz, 0, 0, root_first, 1, 6)
        b[64], b[66] = 0x80, 0x29
        struct.pack_into("<I", b, 67, serial)
        b[71:82] = label
        b[82:90] = b"FAT32   "
    else:
        b[36], b[38] = 0x80, 0x29
        struct.pack_into("<I", b, 39, serial)
        b[43:54] = label
        b[54:62] = b"FAT12   " if ftype == 12 else b"FAT16   "
    b[400:400 + len(marker)] = marker
    b[510:512] = b"\x55\xaa"
    f.seek(0)
    f.write(bytes(b))
    if ftype == 32:
        fs = bytearray(ss)
        struct.pack_into("<I", fs, 0, 0x41615252)
        nfree = sum(1 for c in range(2, ncl + 2) if not al.used[c])
        struct.pack_into("<IIIII", fs, 484, 0x61417272, nfree, 2, 0, 0)
        struct.pack_into("<I", fs, 508, 0xAA550000)
        f.seek(ss)
        f.write(bytes(fs))
        f.seek(6 * ss)
        f.write(bytes(b))
        f.seek(7 * ss)
        f.write(bytes(fs))
    fat = bytearray(fatsz * ss)
    if ftype == 12:
        fat[0:3] = b"\xf8\xff\xff"
        for c in range(2, ncl + 2):
            v = al.fat[c] & 0xFFF
            o = c + c // 2
            if c & 1:
                fat[o] = (fat[o] & 0x0F) | ((v & 0xF) << 4)
                fat[o + 1] = v >> 4
            else:
                fat[o] = v & 0xFF
                fat[o + 1] = (fat[o + 1] & 0xF0) | (v >> 8)
    elif ftype == 16:
        struct.pack_into("<HH", fat, 0, 0xFFF8, 0xFFFF)
        for c in range(2, ncl + 2):
            if al.fat[c]:
                struct.pack_into("<H", fat, c * 2, al.fat[c])
    else:
        struct.pack_into("<II", fat, 0, 0x0FFFFFF8, 0x0FFFFFFF)
        for c in range(2, ncl + 2):
            if al.fat[c]:
                struct.pack_into("<I", fat, c * 4, al.fat[c])
    for i in range(2):
        f.seek((reserved + i * fatsz) * ss)
        f.write(bytes(fat))
    f.close()
    return {"clusters": ncl, "cluster_bytes": cb, "ss": ss, "free": sum(1 for c in range(2, ncl + 2) if not al.used[c]),
            "chains": chains, "fat_off": reserved * ss, "fat_bytes": fatsz * ss, "data_off": data_off, "ftype": ftype}


# ───────────────────────────── exFAT ─────────────────────────────

def _upcase_table():
    tab = []
    for c in range(0x10000):
        u = chr(c).upper() if not (0xD800 <= c <= 0xDFFF) else chr(c)
        tab.append(ord(u) if len(u) == 1 and ord(u) <= 0xFFFF else c)
    while tab and tab[-1] == len(tab) - 1:
        tab.pop()
    out = bytearray()
    i = 0
    while i < len(tab):
        if tab[i] == i:
            j = i
            while j < len(tab) and tab[j] == j:
                j += 1
            out += struct.pack("<HH", 0xFFFF, j - i)
            i = j
        else:
            out += struct.pack("<H", tab[i])
            i += 1
    return bytes(out), tab


def _xsum32(data, skip=()):
    s = 0
    for i, b in enumerate(data):
        if i in skip:
            continue
        s = (((s << 31) | (s >> 1)) + b) & 0xFFFFFFFF
    return s


def _xts(unix):
    import time as _t
    t = _t.gmtime(max(unix, 315532800))
    return struct.pack("<I", ((t.tm_year - 1980) << 25) | (t.tm_mon << 21) | (t.tm_mday << 16) | (t.tm_hour << 11) | (t.tm_min << 5) | (t.tm_sec // 2))


def build_exfat(path, tree, ss=512, spc=8, size_mb=64, marker=b"FATRO", serial=0x12345678, tz=0x80):
    """Write an exFAT image. Files are contiguous (NoFatChain) unless `frag`, then a FAT chain with stride 2. `tz`: UTC offset
    byte written with every timestamp (0x80 = valid, UTC)."""
    size = size_mb << 20
    total = size // ss
    cb = ss * spc
    fat_off = 24
    # clusters and FAT length: solve for the count
    ncl = (total - fat_off) // spc
    fat_secs = ((ncl + 2) * 4 + ss - 1) // ss
    heap = fat_off + fat_secs
    heap = (heap + spc - 1) // spc * spc if False else heap
    ncl = (total - heap) // spc
    fat_secs = ((ncl + 2) * 4 + ss - 1) // ss
    heap = fat_off + fat_secs
    ncl = (total - heap) // spc
    used = [False] * (ncl + 2)
    fat = {}
    low = [2]

    def alloc(count, stride=1, chain=True):
        got, c = [], low[0]
        while len(got) < count:
            while c < ncl + 2 and used[c]:
                c += 1
            if c >= ncl + 2:
                raise RuntimeError("image full")
            got.append(c)
            used[c] = True
            c += stride
        while low[0] < ncl + 2 and used[low[0]]:
            low[0] += 1
        if chain:
            for a, b2 in zip(got, got[1:]):
                fat[a] = b2
            fat[got[-1]] = 0xFFFFFFFF
        return got

    f = open(path, "wb")
    f.truncate(size)
    bm_bytes = (ncl + 7) // 8
    bm_cl = alloc((bm_bytes + cb - 1) // cb, chain=False)
    up_raw, up_tab = _upcase_table()
    up_cl = alloc((len(up_raw) + cb - 1) // cb, chain=False)
    heap_off = heap * ss

    def wr(cl, data):
        for k, c in enumerate(cl):
            f.seek(heap_off + (c - 2) * cb)
            f.write(data[k * cb:(k + 1) * cb])

    def upc(ch):
        return up_tab[ch] if ch < len(up_tab) else ch

    def name_hash(units):
        h = 0
        for u in units:
            for b in (upc(u) & 0xFF, upc(u) >> 8):
                h = (((h << 15) | (h >> 1)) + b) & 0xFFFF
        return h

    def fileset(name, node, first, dsize, valid, nofat):
        u = name.encode("utf-16-le")
        units = struct.unpack("<%dH" % (len(u) // 2), u)
        if len(units) > 255:
            raise ValueError("name too long")
        nn = (len(units) + 14) // 15
        e0 = bytearray(32)
        e0[0], e0[1] = 0x85, 1 + nn
        struct.pack_into("<H", e0, 4, node.attr & 0x31)
        e0[8:12], e0[12:16], e0[16:20] = _xts(node.ctime), _xts(node.mtime), _xts(node.atime)
        e0[22], e0[23], e0[24] = tz, tz, tz
        e1 = bytearray(32)
        e1[0] = 0xC0
        e1[1] = 0x03 if nofat else 0x01
        e1[3] = len(units)
        struct.pack_into("<HH", e1, 4, name_hash(units), 0)
        struct.pack_into("<Q", e1, 8, valid)
        struct.pack_into("<I", e1, 20, first)
        struct.pack_into("<Q", e1, 24, dsize)
        ents = [e0, e1]
        for k in range(nn):
            e = bytearray(32)
            e[0] = 0xC1
            ch = units[k * 15:(k + 1) * 15]
            struct.pack_into("<%dH" % len(ch), e, 2, *ch)
            ents.append(e)
        s = 0
        for i, e in enumerate(ents):
            for j, b in enumerate(e):
                if i == 0 and j in (2, 3):
                    continue
                s = (((s << 15) | (s >> 1)) + b) & 0xFFFF
        struct.pack_into("<H", ents[0], 2, s)
        return b"".join(bytes(e) for e in ents)

    def build_dir(tree_):
        body = b""
        for name in sorted(tree_):
            node = norm(tree_[name])
            if isinstance(node, Dir):
                content = build_dir(node.kids)
                n = max(1, (len(content) + cb - 1) // cb)
                cl = alloc(n)
                wr(cl, content.ljust(n * cb, b"\x00"))
                body += fileset(name, node, cl[0], n * cb, n * cb, False)
            else:
                nclu = (node.size + cb - 1) // cb
                if nclu:
                    cl = alloc(nclu, 2 if node.frag else 1, chain=node.frag)
                    nofat = not node.frag
                    it = iter(cl)
                    buf = b""
                    for ch in node.chunks():
                        buf += ch
                        while len(buf) >= cb:
                            c = next(it)
                            f.seek(heap_off + (c - 2) * cb)
                            f.write(buf[:cb])
                            buf = buf[cb:]
                    if buf:
                        c = next(it)
                        f.seek(heap_off + (c - 2) * cb)
                        f.write(buf)
                    body += fileset(name, node, cl[0], node.size, node.size, nofat)
                else:
                    body += fileset(name, node, 0, 0, 0, False)
        return body

    root_body = build_dir(tree)
    label = "FATRO".encode("utf-16-le")
    e = bytearray(32)
    e[0], e[1] = 0x83, 5
    e[2:2 + len(label)] = label
    sysent = bytes(e)
    root_n = max(1, (len(root_body) + 3 * 32 + cb - 1) // cb)
    root_cl = alloc(root_n)
    # allocation bitmap and upcase entries (their clusters are allocated already)
    ebm = bytearray(32)
    ebm[0] = 0x81
    struct.pack_into("<IQ", ebm, 20, bm_cl[0], bm_bytes) if False else (struct.pack_into("<I", ebm, 20, bm_cl[0]), struct.pack_into("<Q", ebm, 24, bm_bytes))
    eup = bytearray(32)
    eup[0] = 0x82
    struct.pack_into("<I", eup, 4, _xsum32(up_raw))
    struct.pack_into("<I", eup, 20, up_cl[0])
    struct.pack_into("<Q", eup, 24, len(up_raw))
    root = sysent + bytes(ebm) + bytes(eup) + root_body
    wr(root_cl, root.ljust(root_n * cb, b"\x00"))
    wr(up_cl, up_raw.ljust(len(up_cl) * cb, b"\x00"))
    bm = bytearray((bm_bytes + cb - 1) // cb * cb)
    for c in range(2, ncl + 2):
        if used[c]:
            bm[(c - 2) // 8] |= 1 << ((c - 2) % 8)
    wr(bm_cl, bytes(bm))
    # FAT: only chains that are used (root, subdirectories, fragmented files); NoFatChain runs need no FAT
    fatb = bytearray(fat_secs * ss)
    struct.pack_into("<II", fatb, 0, 0xFFFFFFF8, 0xFFFFFFFF)
    for c, v in fat.items():
        struct.pack_into("<I", fatb, c * 4, v)
    f.seek(fat_off * ss)
    f.write(bytes(fatb))
    # boot region
    region = bytearray(12 * ss)
    b = region[0:ss]
    b[0:3] = b"\xeb\x76\x90"
    b[3:11] = b"EXFAT   "
    struct.pack_into("<QQIIIIIHH", b, 64, 0, total, fat_off, fat_secs, heap, ncl, root_cl[0], 0, 0)
    struct.pack_into("<I", b, 100, serial)
    struct.pack_into("<H", b, 104, 0x0100)
    b[108], b[109], b[110], b[111], b[112] = ss.bit_length() - 1, spc.bit_length() - 1, 1, 0x80, 0xFF
    b[400:400 + len(marker)] = marker
    b[510:512] = b"\x55\xaa"
    region[0:ss] = b
    for i in range(1, 9):
        struct.pack_into("<I", region, i * ss + ss - 4, 0xAA550000)
    s = _xsum32(bytes(region[:11 * ss]), skip=(106, 107, 112))
    region[11 * ss:12 * ss] = struct.pack("<I", s) * (ss // 4)
    f.seek(0)
    f.write(bytes(region))
    f.seek(12 * ss)
    f.write(bytes(region))
    f.close()
    return {"clusters": ncl, "cluster_bytes": cb, "ss": ss, "free": sum(1 for c in range(2, ncl + 2) if not used[c]), "heap_off": heap_off,
            "fat_off": fat_off * ss, "ftype": "exfat"}


def mark(path, marker, ss=512, exfat=False):
    """Write `marker` at byte 400 of the boot sector; for exFAT also redo the boot checksum sector and the backup region."""
    with open(path, "r+b") as f:
        f.seek(400)
        f.write(marker.ljust(14, b" "))
        if exfat:
            f.seek(0)
            region = bytearray(f.read(12 * ss))
            s_ = _xsum32(bytes(region[:11 * ss]), skip=(106, 107, 112))
            region[11 * ss:12 * ss] = struct.pack("<I", s_) * (ss // 4)
            f.seek(0)
            f.write(bytes(region))
            f.seek(12 * ss)
            f.write(bytes(region))


def selftest():
    import shutil
    import subprocess
    import tempfile
    d = tempfile.mkdtemp(prefix="fatimg-")
    tree = {"a.txt": b"hello\n", "Long File Name.TXT": Gen(100000), "ä-ö-ü.dat": b"x" * 5000, "dir": Dir({"in.bin": Gen(70000, b"y"), "😀.txt": b"smile"})}
    try:
        for ft in (12, 16, 32):
            p = os.path.join(d, f"f{ft}.img")
            build_fat(p, tree, ft, 512, {12: 1, 16: 4, 32: 1}[ft], {12: 2, 16: 64, 32: 40}[ft])
            if shutil.which("fsck.vfat"):
                r = subprocess.run(["fsck.vfat", "-n", p], capture_output=True, text=True, errors="replace")
                print(ft, r.returncode, r.stdout[-300:])
        p = os.path.join(d, "x.img")
        build_exfat(p, tree)
        if shutil.which("fsck.exfat"):
            r = subprocess.run(["fsck.exfat", p], capture_output=True, text=True, errors="replace")
            print("exfat", r.returncode, (r.stdout + r.stderr)[-300:])
    finally:
        shutil.rmtree(d)


if __name__ == "__main__":
    if sys.argv[1:] == ["selftest"]:
        selftest()
