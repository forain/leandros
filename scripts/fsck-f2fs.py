#!/usr/bin/env python3
"""fsck-f2fs.py IMG [--churn DIR] [--strict-leaks] [--strict-links] — offline
consistency check of a LeandrOS f2fs volume (the layout
servers/f2fs/src/lib.rs writes; upstream fsck.f2fs rejects these images: a
one-segment SSA, a single NAT/SIT copy, our own checkpoint journal).

Picks the checkpoint the server mounts (lane f2fsync: the newest pack whose
commit block passes its CRC, and in a pack Linux wrote also the last block, journal replayed on top of the home blocks, as
servers/f2fs/src/durable.rs does; roll-forward fsync records are not applied,
so this checks the committed checkpoint). A checkpoint in Linux's own form (mount option `lxcp`) has no journal: its version
bitmaps say which copy of each NAT and SIT block counts. Then it walks the namespace from the root
inode through its NAT and checks, for every inode, dnode,
indirect node, xattr node and data block reachable from it:

  - it lies inside the main area,
  - no other reachable block uses the same address,
  - the SIT marks it valid (else the allocator may hand it out again: data
    loss),
  - every segment's vblocks equals the population of its valid map,
  - every dentry names an inode the NAT maps, and directory link counts.

Volumes use the lx node format (the `LeandrOS lxnode` superblock marker:
Linux's layout, see scripts/f2fslx.py); a legacy LeandrOS-format volume is
refused. It also checks every node footer's ino and
node offset, i_blocks, i_current_depth, inline flags, each dentry's hash and
that the name sits in a block of the bucket Linux would search.

Blocks the SIT marks valid that nothing reaches are reported as leaked (an
error with --strict-leaks). With --churn DIR (a volume path such as
/gc), DIR/MANIFEST written by `f2fstest churn` is read and every file it
lists is checked for size and content, word by word.

Exit 0 iff no errors.
"""
import os
import stat
import struct
import sys
import zlib

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import f2fslx  # noqa: E402

BLOCK = 4096
NAT_ENTRY = 9
NAT_PER_BLK = BLOCK // NAT_ENTRY
SIT_ENTRY = 74
SIT_PER_BLK = BLOCK // SIT_ENTRY
NODE_FOOTER = 4076
S_IFMT, S_IFDIR = 0o170000, 0o040000
F2FS_FT_DIR, F2FS_FT_MAX = 2, 8


class Layout:
    """Node-format offsets of one volume."""
    def __init__(self, lx):
        self.lx = lx
        self.footer, self.per = f2fslx.FOOTER, f2fslx.ADDRS_PER_BLOCK
        self.union, self.nids, self.xattr = f2fslx.I_ADDR, f2fslx.I_NID, f2fslx.I_XATTR_NID


CPJ_MAGIC, CPJ_MAGIC_OFF = 0x314A504C, 3072
CPJ_INCOMPAT_OFF, CPJ_INCOMPAT_KNOWN = 3360, 1   # bit 0 = roll-forward records may be present
# Orphan list (lane f2fsorphan): u32 count, then nids of inodes unlinked while
# open at checkpoint time; the mount reaps them. Old kernels ignore it.
CPJ_ORPHAN_CNT_OFF, CPJ_ORPHAN_OFF, CPJ_ORPHAN_MAX = 3364, 3368, (4092 - 3368) // 4


def cp_crc_ok(b):
    if r32(b, 164) == 4092:
        return linux_crc(b[:4092]) == r32(b, 4092)
    return zlib.crc32(b[:4092]) == r32(b, 4092)


def cp_legacy(b):
    """A commit block from before lane f2fscrc: checksum_offset 0, zlib CRC,
    journal and records may use the whole pack."""
    return r32(b, 164) != 4092


def cp_by_linux(b):
    """Linux or its tools wrote this commit block over one of ours."""
    if cp_legacy(b):
        return False
    sig = r32(b, 2056)
    return r64(b, 2048) != r64(b, 0) or (sig != 0 and sig != linux_crc(b[132:140] + b[0:8]))


LXCP_MARK = 4084    # a magic number, and the CRC of everything in front of that CRC, with its bytes swapped


def cp_lxcp(b):
    """A checkpoint of ours in Linux's own form (servers/f2fs/src/durable/lxcp.rs), unchanged since."""
    return (r32(b, LXCP_MARK) in (0x3143584C, 0x3043584C) and not cp_legacy(b)
            and linux_crc(b[:LXCP_MARK + 4]).to_bytes(4, "big") == b[LXCP_MARK + 4:LXCP_MARK + 8])


F2FS_MAGIC = 0xF2F52010
LINUX_TAIL = 7      # 6 curseg summaries + the cp footer at the end of the pack
LINUX_TAIL_V1 = 6   # lane f2fscrc packs with cp_pack_total_block_count 1


def cp_tail(b):
    """Blocks at the end of the pack the journal and records stay out of."""
    if cp_legacy(b):
        return 0
    return LINUX_TAIL_V1 if r32(b, 136) <= 2 else LINUX_TAIL


def linux_crc(data):
    """Linux f2fs_crc32: crc32_le seeded with the magic, no inversion."""
    return (~zlib.crc32(bytes(data), (~F2FS_MAGIC) & 0xFFFFFFFF)) & 0xFFFFFFFF


def linux_crc_bitwise(data):
    """The same, bit by bit (independent of zlib), for the guard."""
    c = F2FS_MAGIC
    for x in bytes(data):
        c ^= x
        for _ in range(8):
            c = (c >> 1) ^ (0xEDB88320 if c & 1 else 0)
    return c


def r16(b, o): return struct.unpack_from("<H", b, o)[0]
def r32(b, o): return struct.unpack_from("<I", b, o)[0]
def r64(b, o): return struct.unpack_from("<Q", b, o)[0]


def mix(z):
    m = (1 << 64) - 1
    z = ((z ^ (z >> 30)) * 0xBF58476D1CE4E5B9) & m
    z = ((z ^ (z >> 27)) * 0x94D049BB133111EB) & m
    return z ^ (z >> 31)


def pattern(key, off, n):
    m = (1 << 64) - 1
    base = (key * 0x9E3779B97F4A7C15) & m
    w0 = off // 8
    return b"".join(struct.pack("<Q", mix((base + w0 + i) & m)) for i in range((n + 7) // 8))[:n]


class Vol:
    def __init__(self, path):
        self.f = os.fdopen(os.open(path, os.O_RDONLY), "rb")   # never opened for writing
        self.overlay = {}
        sb = self.blk(0)[1024:]
        if r32(sb, 0) != 0xF2F52010:
            raise SystemExit("not an f2fs volume")
        self.lx = (f2fslx.is_lx_superblock(sb)
                   or bytes(sb[f2fslx.SB_INIT_VERSION_OFF:]).startswith(b"Linux version"))
        if not self.lx:
            raise SystemExit("unsupported legacy LeandrOS f2fs format (no lxnode marker): reformat the volume")
        self.L = Layout(self.lx)
        self.bps = 1 << r32(sb, 20)
        self.block_count = r64(sb, 36)
        self.seg_cnt_ckpt = r32(sb, 52)
        self.seg_cnt_sit = r32(sb, 56)
        self.seg_cnt_nat = r32(sb, 60)
        self.seg_cnt_main = r32(sb, 68)
        self.cp_blk = r32(sb, 76)
        self.sit_blk = r32(sb, 80)
        self.nat_blk = r32(sb, 84)
        self.main_blk = r32(sb, 92)
        self.root = r32(sb, 96)
        self.overlay = {}
        self.payload = r32(sb, 1664)    # blocks behind the commit block with the SIT's version bitmap
        pack = (self.seg_cnt_ckpt // 2) * self.bps
        self.pack = pack
        c0, c1 = self.blk(self.cp_blk), self.blk(self.cp_blk + pack)
        ok0, ok1 = self.cp_ok(c0, self.cp_blk), self.cp_ok(c1, self.cp_blk + pack)
        c0, c1 = self.with_private(c0, self.cp_blk, ok0), self.with_private(c1, self.cp_blk + pack, ok1)
        if ok0 and ok1:
            pick1 = r64(c1, 0) > r64(c0, 0)
        elif ok0 or ok1:
            pick1 = ok1
        else:
            print("warning: both checkpoint packs fail their checks")
            pick1 = r64(c1, 0) > r64(c0, 0)
        jn = self.journal(c1 if pick1 else c0, self.cp_blk + (pack if pick1 else 0))
        if jn is None and (ok0 if pick1 else ok1):
            print("warning: the newest checkpoint's journal is corrupt; using the other pack (LeandrOS mounts this read-only)")
            pick1 = not pick1
            jn = self.journal(c1 if pick1 else c0, self.cp_blk + (pack if pick1 else 0))
        cp = c1 if pick1 else c0
        self.journal_blocks = 0
        if jn:
            self.journal_blocks = len(jn)
            self.overlay = jn
        self.cp_ver = r64(cp, 0)
        self.cp_raw = cp
        self.cp_addr = self.cp_blk + (pack if pick1 else 0)
        self.sb_raw = sb
        self.cur_node = (r32(cp, 36), r16(cp, 68))
        self.cur_data = (r32(cp, 84), r16(cp, 116))
        if r32(cp, 164) == 4092:
            # Linux-CRC checkpoint (lane f2fscrc3): the kernel's own log heads
            # live at 3348; the standard fields hold heads Linux accepts.
            self.cur_data = (r32(cp, 3348), r16(cp, 3356))
            self.cur_node = (r32(cp, 3352), r16(cp, 3358))
        self.next_nid = r32(cp, 152)
        self.flags = r32(cp, 132)
        self.incompat = r32(cp, CPJ_INCOMPAT_OFF) if r32(cp, CPJ_MAGIC_OFF) == CPJ_MAGIC else 0
        n_orph = min(r32(cp, CPJ_ORPHAN_CNT_OFF), CPJ_ORPHAN_MAX) if r32(cp, CPJ_MAGIC_OFF) == CPJ_MAGIC else 0
        self.orphans = [r32(cp, CPJ_ORPHAN_OFF + 4 * i) for i in range(n_orph)]
        self.main_end = self.main_blk + self.seg_cnt_main * self.bps
        self.sit_bits = self.nat_bits = b""
        self.lxcp = cp_lxcp(cp)
        if self.lxcp:
            self.cur_data, self.cur_node = (r32(cp, 84), r16(cp, 116)), (r32(cp, 36), r16(cp, 68))
            payload, ns, nn = self.payload, r32(cp, 156), r32(cp, 160)
            at = 192
            if payload:
                self.sit_bits = b"".join(self.raw(self.cp_addr + 1 + k) for k in range(payload))[:ns]
            else:
                self.sit_bits, at = bytes(cp[at:at + ns]), at + ns
            self.nat_bits = bytes(cp[at:at + nn])
            for k in range(1 + payload, r32(cp, 140)) if self.flags & 2 else ():
                b = self.raw(self.cp_addr + k)
                self.orphans += [r32(b, 4 * i) for i in range(min(r32(b, 4088), 1020))]

    @staticmethod
    def second(bits, k):
        """Does copy 1 of table block `k` count? The first block has the highest bit."""
        return bool(k // 8 < len(bits) and bits[k // 8] & (0x80 >> (k % 8)))

    def journal(self, cpb, base):
        """{home: image} of the pack's journal, {} if it has none, None if
        its CRC fails."""
        if r32(cpb, CPJ_MAGIC_OFF) != CPJ_MAGIC:
            return {}
        total, j, nx = r32(cpb, 3076), r32(cpb, 3080), r32(cpb, 3088)
        ext = [r32(cpb, 3092 + 4 * q) for q in range(min(nx, 64))]
        base, cap = base + self.payload, self.pack - self.payload - 1 - cp_tail(cpb)
        h = (j + 1019) // 1020
        if h + j != total or total > cap + 512 * len(ext):
            return None
        def addr(k):
            if k < cap:
                return base + 1 + k
            e = k - cap
            return self.main_blk + ext[e // 512] * self.bps + e % 512
        crc = 0
        homes, imgs = [], []
        for k in range(total):
            b = self.raw(addr(k))
            crc = zlib.crc32(b, crc)
            if k < h:
                if r32(b, 0) != 0x58494A4C:
                    return None
                homes += [r32(b, 16 + 4 * q) for q in range(min(r32(b, 4), 1020))]
            else:
                imgs.append(b)
        if crc != r32(cpb, 3084) or len(homes) != j:
            return None
        return dict(zip(homes, imgs))

    def raw(self, n):
        self.f.seek(n * BLOCK)
        b = self.f.read(BLOCK)
        return b + bytes(BLOCK - len(b))

    def blk(self, n):
        if n in self.overlay:
            return self.overlay[n]
        self.f.seek(n * BLOCK)
        b = self.f.read(BLOCK)
        return b + bytes(BLOCK - len(b))

    def nat_home(self, nid):
        """Block of `nid`'s NAT entry, the copy that counts: the two alternate every 512 blocks (kernel `meta_copy0_addr`)."""
        b = nid // NAT_PER_BLK
        return self.nat_blk + ((b >> 9) << 10) + (b & 511) + (512 if self.second(self.nat_bits, b) else 0)

    def nat(self, nid):
        return r32(self.blk(self.nat_home(nid)), (nid % NAT_PER_BLK) * NAT_ENTRY + 5)

    def nat_ino(self, nid):
        return r32(self.blk(self.nat_home(nid)), (nid % NAT_PER_BLK) * NAT_ENTRY + 1)

    def with_private(self, c, at, ok):
        """With version bitmaps that reach over our private area, that area is in the pack's last block only: take it from there
        (kernel `cp_check`)."""
        if not ok or 192 + r32(c, 156) + r32(c, 160) <= 2048 or cp_legacy(c):
            return c
        c = c[:2048] + self.blk(at + r32(c, 136) - 1)[2048:4092]
        return c + struct.pack("<I", linux_crc(c))

    def cp_ok(self, c, at):
        """Is the pack at `at` with the commit block `c` a finished checkpoint (kernel `cp_check`)? Linux writes the
        commit block first, so in its packs the last block must have the same version."""
        big = 192 + r32(c, 156) + r32(c, 160) > 2048    # the version bitmaps reach into the private area
        if r32(c, 132) & 0x400 and r32(c, 164) == 192:  # CP_LARGE_NAT_BITMAP_FLAG: the CRC is in front of the bitmaps
            crc = lambda b: linux_crc(b[:192] + b[196:]) == r32(b, 192)
            total = r32(c, 136)
            if not crc(c) or not 3 <= total <= self.bps:
                return False
            f = self.blk(at + total - 1)
            return crc(f) and r64(f, 0) == r64(c, 0)
        if cp_legacy(c) and not big:
            return r32(c, CPJ_MAGIC_OFF) != CPJ_MAGIC or cp_crc_ok(c)
        if linux_crc(c[:4092]) != r32(c, 4092):
            return False
        if not big and (self.seg_cnt_sit < 2 or not cp_by_linux(c)):
            return True
        total = r32(c, 136)
        if not 3 <= total <= self.bps:
            return False
        f = self.blk(at + total - 1)
        return linux_crc(f[:4092]) == r32(f, 4092) and r64(f, 0) == r64(c, 0)

    def foreign(self):
        """The checkpoint was written by Linux or its tools (kernel `cp_is_foreign`): NAT blocks may then live in copy 1
        and entries in the checkpoint's NAT journal, which this script does not read."""
        cp = self.cp_raw
        if bytes(self.sb_raw[f2fslx.SB_INIT_VERSION_OFF:]).startswith(b"Linux version"):
            return True
        return cp_by_linux(cp) and not self.lxcp

    def sit_block(self, k):
        return self.blk(self.sit_blk + k + (self.seg_cnt_sit // 2 * self.bps if self.second(self.sit_bits, k) else 0))

    def sit_raw(self, seg):
        b = self.sit_block(seg // SIT_PER_BLK)
        o = (seg % SIT_PER_BLK) * SIT_ENTRY
        return b[o:o + SIT_ENTRY]

    def sit(self, seg):
        b = self.sit_block(seg // SIT_PER_BLK)
        o = (seg % SIT_PER_BLK) * SIT_ENTRY
        return r16(b, o) & 0x3FF, b[o + 2:o + 66]


def inode_addrs(ib, L=None):
    """The inode's i_addr slots, or None for an lx inode whose data or
    dentries are inline (not implemented; never misread them as addresses)."""
    L = L or Layout(False)
    base, end = L.union, L.nids
    if r16(ib, 0) & S_IFMT in (0o020000, 0o060000):     # a device node has its number there
        return []
    if ib[3] & (f2fslx.F2FS_INLINE_DATA | f2fslx.F2FS_INLINE_DENTRY):
        return None
    if ib[3] & f2fslx.F2FS_INLINE_XATTR:
        size = r16(ib, L.union + 2) if ib[3] & 0x20 else 0      # i_inline_xattr_size, 0 without that feature
        end -= 4 * (size or f2fslx.DEFAULT_INLINE_XATTR_ADDRS)
    if ib[3] & 0x20:
        base = L.union + min(r16(ib, L.union) // 4, 64) * 4
    n = max(0, end - base) // 4
    return [r32(ib, base + 4 * i) for i in range(n)]


NEW_ADDR = 0xFFFFFFFF


class Fsck:
    def __init__(self, v):
        self.v = v
        self.errors = []
        self.warnings = []
        self.no_extra = []       # (ino, what Linux takes for i_inline_xattr_size, is it a directory)
        self.owner = {}          # blkaddr -> description
        self.valid = {}          # seg -> valid map bytes
        self.inodes = {}         # ino -> (mode, links, size, data block list)
        self.dir_children = {}
        self.link_errors = []
        self.unknown_links = 0
        self.nodes_seen = 0
        self.lx_ftypes = []      # lx dentries: (dir, name, child, ft) checked against i_mode
        self.lx_checked = 0
        self.reserved = 0        # NEW_ADDR slots (fallocate reservations): in i_blocks and valid_block_count, in no SIT
        self.exp = {}            # blkaddr -> (nid, ofs_in_node, is_node): the SSA owner it needs

    def err(self, m):
        if len(self.errors) < 50:
            print("ERROR:", m)
        self.errors.append(m)

    def is_valid(self, a):
        off = a - self.v.main_blk
        seg, b = divmod(off, self.v.bps)
        m = self.valid[seg]
        return (m[b // 8] >> (7 - b % 8)) & 1

    def ref(self, a, what):
        v = self.v
        if a < v.main_blk or a >= v.main_end:
            self.err(f"{what}: block {a} outside the main area")
            return False
        if a in self.owner:
            self.err(f"{what}: block {a} also used by {self.owner[a]}")
            return False
        self.owner[a] = what
        if not self.is_valid(a):
            self.err(f"{what}: block {a} is in use but the SIT marks it free")
        return True

    def node(self, nid, what, ino=None, ofs=None):
        """The node block of `nid`; on lx volumes its footer must also name
        owner `ino` and node offset `ofs` (Linux get_node_path numbering)."""
        a = self.v.nat(nid)
        if a == 0:
            self.err(f"{what}: nid {nid} has no NAT entry")
            return None
        if not self.ref(a, f"{what} (nid {nid})"):
            return None
        self.nodes_seen += 1
        self.exp[a] = (nid, 0, True)
        b = self.v.blk(a)
        F = self.v.L.footer
        if r32(b, F) != nid:
            self.err(f"{what}: node block {a} footer nid {r32(b, F)} != {nid}")
        if ino is not None:
            _n, fino, fofs, _bits, _cp = f2fslx.footer(b)
            if fino != ino:
                self.err(f"{what}: node block {a} footer ino {fino} != {ino}")
            if self.v.nat_ino(nid) != ino:
                self.err(f"{what}: NAT entry of nid {nid} names ino {self.v.nat_ino(nid)} != {ino}")
            if ofs is not None and fofs != ofs:
                self.err(f"{what}: node block {a} footer ofs {fofs:#x} != {ofs:#x}")
        return b

    def file_blocks(self, ino, ib):
        """Logical-order data block addresses (0 = hole) of inode `ino`."""
        L = self.v.L
        PER = L.per
        out = []
        own = []                 # (nid, ofs_in_node) of every slot in `out`
        addrs = inode_addrs(ib, L)
        if addrs is None:
            self.err(f"ino {ino}: inline data/dentry flags {ib[3]:#x} (not supported)")
            return out
        out.extend(addrs)
        own.extend((ino, k) for k in range(len(addrs)))
        def dnode(nid, tag, ofs):
            if nid == 0:
                out.extend([0] * PER)
                own.extend([(0, 0)] * PER)
                return
            b = self.node(nid, f"ino {ino} {tag}", ino, ofs)
            if b is None:
                out.extend([0] * PER)
                own.extend([(0, 0)] * PER)
                return
            out.extend(r32(b, 4 * i) for i in range(PER))
            own.extend((nid, i) for i in range(PER))
        def indirect(nid, tag, ofs, kid_ofs):
            if nid == 0:
                return False
            b = self.node(nid, f"ino {ino} {tag}", ino, ofs)
            if b is None:
                return False
            kids = [r32(b, 4 * i) for i in range(PER)]
            last = max([i for i, k in enumerate(kids) if k] or [-1])
            for i in range(last + 1):
                dnode(kids[i], f"{tag}[{i}] dnode", kid_ofs(i))
            return True
        nids = [r32(ib, L.nids + 4 * k) for k in range(5)]
        X = f2fslx
        if any(nids):
            dnode(nids[0], "dnode0", X.ofs_dnode(0))
            dnode(nids[1], "dnode1", X.ofs_dnode(1))
            if nids[2] or nids[3] or nids[4]:
                if not indirect(nids[2], "ind0", X.ofs_ind(0), lambda i: X.ofs_ind_child(0, i)):
                    out.extend([0] * PER * PER)
                    own.extend([(0, 0)] * PER * PER)
                if nids[3] or nids[4]:
                    if not indirect(nids[3], "ind1", X.ofs_ind(1), lambda i: X.ofs_ind_child(1, i)):
                        out.extend([0] * PER * PER)
                        own.extend([(0, 0)] * PER * PER)
                    if nids[4]:
                        b = self.node(nids[4], f"ino {ino} dind", ino, X.OFS_DIND)
                        if b is not None:
                            kids = [r32(b, 4 * i) for i in range(PER)]
                            last = max([i for i, k in enumerate(kids) if k] or [-1])
                            for i in range(last + 1):
                                if not indirect(kids[i], f"dind[{i}]", X.ofs_dind_ind(i),
                                                lambda k, j=i: X.ofs_dind_dnode(j, k)):
                                    out.extend([0] * PER * PER)
                                    own.extend([(0, 0)] * PER * PER)
        for i, a in enumerate(out):
            if a == NEW_ADDR:
                self.reserved += 1
                out[i] = a
                continue
            if a and self.ref(a, f"ino {ino} data[{i}]"):
                self.exp[a] = (own[i][0], own[i][1], False)
        return out

    def run(self):
        v = self.v
        for seg in range(v.seg_cnt_main):
            vb, m = v.sit(seg)
            self.valid[seg] = m
            pop = sum(bin(x).count("1") for x in m)
            if vb != pop:
                self.err(f"segment {seg}: vblocks {vb} != valid-map population {pop}")
        todo = [v.root]
        # Listed orphans (still an inode block of that nid with no links) own
        # their blocks until the next mount reaps them: not leaks.
        self.orphans = []
        for o in v.orphans:
            a = v.nat(o)
            if o > v.root and a and self.is_valid(a):
                b = v.blk(a)
                F = v.L.footer
                if r32(b, F) == o and r32(b, F + 4) == o and r32(b, 12) == 0 and r16(b, 0):
                    self.orphans.append(o)
        todo += self.orphans
        seen = set()
        while todo:
            ino = todo.pop()
            if ino in seen:
                continue
            seen.add(ino)
            n0 = self.nodes_seen
            ib = self.node(ino, f"inode {ino}", ino, 0)
            if ib is None:
                continue
            xnid = r32(ib, v.L.xattr)
            if xnid:
                self.node(xnid, f"ino {ino} xattr", ino, f2fslx.XATTR_NODE_OFFSET)
            mode, links, size = r16(ib, 0), r32(ib, 12), r64(ib, 16)
            blocks = self.file_blocks(ino, ib)
            self.inodes[ino] = (mode, links, size, blocks)
            is_dir = mode & S_IFMT == S_IFDIR
            self.lx_checked += 1
            want = (self.nodes_seen - n0) + sum(1 for a in blocks if a)
            if r64(ib, f2fslx.I_BLOCKS) != want:
                self.err(f"ino {ino}: i_blocks {r64(ib, f2fslx.I_BLOCKS)} != {want} "
                         f"(inode + node + data blocks)")
            # FLEXIBLE_INLINE_XATTR: Linux reads i_inline_xattr_size also of an inode without the extra area, where
            # it is the upper half of the first address, and takes that many addresses off the end. With 0 there it reads
            # the file right, until the first block gets another address.
            if r32(v.sb_raw, 2180) & 0x40 and not ib[3] & 0x20:
                self.no_extra.append((ino, r16(ib, v.L.union + 2), is_dir))
            if ib[f2fslx.I_ADVISE] & 0x80:
                self.warnings.append(f"ino {ino}: i_advise bit 0x80 (FADVISE_TRUNC on Linux)")
            if is_dir:
                kids = []
                nblk = (size + BLOCK - 1) // BLOCK
                depth = r32(ib, f2fslx.I_CURRENT_DEPTH)
                dir_level = ib[f2fslx.I_DIR_LEVEL]
                if depth < 1:
                    self.err(f"dir {ino}: i_current_depth {depth} < 1")
                for pgofs, a in enumerate(blocks[:nblk]):
                    if a == 0:
                        continue
                    if f2fslx.block_level(pgofs, dir_level) >= depth:
                        self.err(f"dir {ino}: block {pgofs} lies past i_current_depth {depth}: "
                                 f"Linux never looks there")
                    d = v.blk(a)
                    slot = 0
                    while slot < 214:
                        if not (d[slot // 8] >> (slot % 8)) & 1:
                            slot += 1
                            continue
                        e = 30 + slot * 11
                        child, nlen, ft = r32(d, e + 4), r16(d, e + 8), d[e + 10]
                        name = d[2384 + slot * 8:2384 + slot * 8 + nlen]
                        kids.append((name, child, ft))
                        self.check_lx_dentry(ino, pgofs, dir_level, name, r32(d, e), ft)
                        self.lx_ftypes.append((ino, name, child, ft))
                        slot += max(1, (nlen + 7) // 8)
                self.dir_children[ino] = kids
                for name, child, ft in kids:
                    if name in (b".", b".."):
                        continue
                    if v.nat(child) == 0:
                        self.err(f"dir {ino}: entry {name!r} names inode {child} with no NAT entry")
                        continue
                    todo.append(child)
        # Link counts of directories: 2 + subdirectories.
        def kid_is_dir(c, ft):
            m = self.inodes.get(c)
            return (m[0] & S_IFMT == S_IFDIR) if m else ft == F2FS_FT_DIR
        for ino, kids in self.dir_children.items():
            subdirs = sum(1 for n, c, ft in kids if kid_is_dir(c, ft) and n not in (b".", b".."))
            links = self.inodes[ino][1]
            if links == 1:
                self.unknown_links += 1     # pre-f2fsync mkdir: "unknown"
            elif links != 2 + subdirs:
                self.link_errors.append(f"dir {ino}: i_links {links} != {2 + subdirs}")
        for dino, name, c, ft in self.lx_ftypes:
            m = self.inodes.get(c)
            if m and 0 < ft < F2FS_FT_MAX and ft != f2fslx.mode_to_ft(m[0]):
                self.err(f"dir {dino}: {name!r} file type {ft} != {f2fslx.mode_to_ft(m[0])} "
                         f"(F2FS_FT_* of inode {c}'s i_mode)")
        valid = sum(sum(bin(x).count("1") for x in m) for m in self.valid.values())
        self.leaked = []
        for seg, m in self.valid.items():
            for b in range(v.bps):
                if (m[b // 8] >> (7 - b % 8)) & 1:
                    a = v.main_blk + seg * v.bps + b
                    if a not in self.owner:
                        self.leaked.append(a)
        self.valid_total = valid
        self.lx_ssa_checks()

    def path(self, ino):
        """One name of an inode, from the root of the volume."""
        up = getattr(self, "parents", None)
        if up is None:
            up = self.parents = {c: (d, n) for d, kids in self.dir_children.items() for n, c, _ in kids if n not in (b".", b"..")}
        out, seen = [], set()
        while ino in up and ino not in seen:
            seen.add(ino)
            ino, n = up[ino]
            out.append(n.decode(errors="backslashreplace"))
        return "/" + "/".join(reversed(out)) if out else "(no name)"

    def lx_ssa_checks(self):
        """What fsck.f2fs checks of an lx volume beyond the tree walk: SIT
        segment types, curseg types, SSA owner entries and footers, curseg
        summaries in the cp tail, NAT ino 1/2 and the cp counters."""
        v = self.v
        cp = v.cp_raw
        ssa_blk, bps = r32(v.sb_raw, 88), v.bps
        cur = [r32(cp, 84 + 4 * i) for i in range(3)] + [r32(cp, 36 + 4 * i) for i in range(3)]
        offs = [r16(cp, 116 + 2 * i) for i in range(3)] + [r16(cp, 68 + 2 * i) for i in range(3)]
        segs = {}
        for a, (nid, ofs, isnode) in self.exp.items():
            segs.setdefault((a - v.main_blk) // bps, {})[(a - v.main_blk) % bps] = (nid, ofs, isnode)
        bad = 0

        def e(m):
            nonlocal bad
            bad += 1
            if bad <= 20:
                self.err("lx: " + m)
        for t, seg in enumerate(cur):
            if seg >= v.seg_cnt_main:
                continue
            ty = r16(v.sit_raw(seg), 0) >> 10
            if ty != t:
                e(f"curseg {t} segment {seg}: SIT type {ty} != {t}")
        node_valid = 0
        for seg in range(v.seg_cnt_main):
            vb, _m = v.sit(seg)
            ty = r16(v.sit_raw(seg), 0) >> 10
            ents = segs.get(seg, {})
            kinds = {en[2] for en in ents.values()}
            if len(kinds) > 1:
                e(f"segment {seg} mixes node and data blocks")
            if ty > 5:
                e(f"segment {seg}: SIT type {ty} invalid")
            if 3 <= ty <= 5:
                node_valid += vb
            if kinds and (True in kinds) != (3 <= ty <= 5) :
                e(f"segment {seg}: SIT type {ty} but holds {'node' if True in kinds else 'data'} blocks")
            if not ents:
                continue
            sb = v.blk(ssa_blk + seg)
            want_node = True in kinds
            if sb[4091] != (1 if want_node else 0):
                e(f"segment {seg}: SSA footer type {sb[4091]} not for {'node' if want_node else 'data'} segment")
            for off, (nid, ofs, isnode) in ents.items():
                gnid, gver, gofs = struct.unpack_from("<IBH", sb, off * 7)
                wver = 0 if isnode else v.blk(v.nat_home(nid))[(nid % NAT_PER_BLK) * NAT_ENTRY]
                if (gnid, gofs) != (nid, ofs) or (not isnode and gver != wver):  # fsck.f2fs ignores node versions
                    e(f"segment {seg} off {off}: SSA (nid {gnid} ver {gver} ofs {gofs}) != "
                      f"(nid {nid} ver {wver} ofs {ofs})")
        # curseg summaries in the cp tail, where fsck.f2fs reads them
        # (sum_blk_addr): umount pack: data at total-7, node at total-4;
        # any other pack: data at total-4, node from the SSA area.
        tot, umount = r32(cp, 136), r32(cp, 132) & 1
        foot = v.raw(v.cp_addr + tot - 1) if 2 < tot <= bps else None
        if foot is None or r64(foot, 0) != r64(cp, 0):
            # torn pack: Linux validate_checkpoint rejects it, its tail is stale
            print("note: cp footer version != header: torn pack, cp tail summary checks skipped")
            cur = []
        for t, seg in enumerate(cur):
            if seg >= v.seg_cnt_main or (t >= 3 and not umount):
                continue
            tb = v.raw(v.cp_addr + tot - (7 if umount else 4 + 3 * (t >= 3)) + t)
            if tb[4091] != (1 if t >= 3 else 0):
                e(f"cp tail summary {t}: footer type {tb[4091]} not for {'node' if t >= 3 else 'data'} segment")
            for off, (nid, ofs, isnode) in segs.get(seg, {}).items():
                if off < offs[t] and struct.unpack_from("<IH", tb, off * 7)[0] != nid:
                    e(f"cp tail summary {t} off {off}: nid {struct.unpack_from('<I', tb, off * 7)[0]} != {nid}")
        for n in (1, 2):
            if v.nat(n) == 0 or v.nat_ino(n) != n:
                e(f"NAT entry of ino {n} is empty (block {v.nat(n)}, ino {v.nat_ino(n)})")
        nnodes = sum(1 for en in self.exp.values() if en[2])
        ninodes = len(self.inodes)
        for name, got, want in (("valid_node_count", r32(cp, 144), nnodes),
                                ("SIT node blocks", node_valid, nnodes),
                                ("valid_inode_count", r32(cp, 148), ninodes),
                                ("valid_block_count", r64(cp, 16), self.valid_total + self.reserved)):
            if got != want:
                e(f"{name} {got} != {want}")
        mark = None if v.foreign() or v.lxcp else f2fslx.resv_mark(cp)
        if mark is not None and mark != self.reserved:
            e(f"reservation mark {mark} != {self.reserved}")
        nfree = sum(1 for s_ in range(v.seg_cnt_main) if s_ not in cur and (r16(v.sit_raw(s_), 0) & 0x3FF) == 0)
        if r32(cp, 32) != nfree:
            e(f"free_segment_count {r32(cp, 32)} != {nfree}")
        self.lx_ssa_bad = bad

    def check_lx_dentry(self, dino, pgofs, dir_level, name, h, ft):
        want = f2fslx.dentry_hash(name)
        if h != want:
            self.err(f"dir {dino}: {name!r} hash {h:#010x} != f2fs_dentry_hash {want:#010x}")
            return
        lo, hi = f2fslx.bucket_range(want, pgofs, dir_level)
        if not lo <= pgofs < hi:
            self.err(f"dir {dino}: {name!r} in block {pgofs}, Linux searches blocks [{lo}, {hi})")
        if not 0 < ft < F2FS_FT_MAX:
            self.err(f"dir {dino}: {name!r} file type {ft} is not an F2FS_FT_* value")

    def lookup(self, path):
        ino = self.v.root
        for comp in [c for c in path.split("/") if c]:
            kids = self.dir_children.get(ino, [])
            hit = [c for n, c, ft in kids if n == comp.encode()]
            if not hit:
                return None
            ino = hit[0]
        return ino

    def read_file(self, ino):
        mode, links, size, blocks = self.inodes[ino]
        data = bytearray()
        for i in range((size + BLOCK - 1) // BLOCK):
            a = blocks[i] if i < len(blocks) else 0
            data += self.v.blk(a) if a and a != NEW_ADDR else bytes(BLOCK)
        return bytes(data[:size])

    def churn(self, d):
        dino = self.lookup(d)
        if dino is None:
            self.err(f"--churn: {d} not found")
            return
        kids = {n: c for n, c, ft in self.dir_children.get(dino, [])}
        if b"MANIFEST" not in kids:
            self.err(f"--churn: {d}/MANIFEST not found")
            return
        man = self.read_file(kids[b"MANIFEST"]).decode()
        nfiles = nbytes = 0
        for line in man.split("\n"):
            if not line.strip():
                continue
            slot, gen, size = (int(x) for x in line.split())
            name = f"f{slot}".encode()
            if name not in kids:
                self.err(f"--churn: {name!r} listed but missing")
                continue
            data = self.read_file(kids[name])
            if len(data) != size:
                self.err(f"--churn: {name!r} size {len(data)} != {size}")
                continue
            want = pattern((slot << 32) | gen, 0, size)
            if data != want:
                bad = next(i for i in range(size) if data[i] != want[i])
                self.err(f"--churn: {name!r} content differs from byte {bad}")
                continue
            nfiles += 1
            nbytes += size
        print(f"churn data: {nfiles} files, {nbytes >> 10} KiB match their pattern")


def linux_check(v):
    """What Linux (6.12 f2fs_get_valid_checkpoint, sanity_check_ckpt,
    restore_curseg_summaries, build_sit_entries, sanity_check_curseg) checks
    of the checkpoint it would mount. [] if it would accept it."""
    cp, sb, bps, main = v.cp_raw, v.sb_raw, v.bps, v.seg_cnt_main
    bad = []
    off = r32(cp, 164)
    if off != 4092:
        return [f"invalid crc_offset: {off}"]
    if linux_crc_bitwise(cp[:4092]) != r32(cp, 4092):
        bad.append("invalid crc value")
    total = r32(cp, 136)
    if total <= 2 or total > bps:  # F2FS_CP_PACKS < total <= blocks_per_seg
        bad.append(f"invalid cp_pack_total_block_count: {total}")
    else:
        foot = v.raw(v.cp_addr + total - 1)
        if r64(foot, 0) != r64(cp, 0) or r32(foot, 164) != 4092 or linux_crc(foot[:4092]) != r32(foot, 4092):
            bad.append("cp footer does not match the header")
    segs, ssa, sit, nat, ckpt = r32(sb, 48), r32(sb, 64), r32(sb, 56), r32(sb, 60), r32(sb, 52)
    rsvd, ovp = r32(cp, 24), r32(cp, 28)
    fsmeta = ckpt + sit + nat + rsvd + ssa
    if fsmeta >= segs or fsmeta < 9 or ovp == 0 or rsvd == 0:   # fsck.f2fs F2FS_MIN_SEGMENT
        bad.append(f"Wrong layout (fsmeta {fsmeta}, ovp {ovp}, rsvd {rsvd})")
    # Linux sanity_check_area_boundary: segment_count counts from
    # segment0_blkaddr and must end where the main area ends.
    seg0, mainblk = r32(sb, 72), r32(sb, 92)
    if mainblk + main * bps != seg0 + segs * bps:
        bad.append(f"Fix alignment: segment_count {segs}, {(mainblk + main * bps - seg0) // bps} laid out")
    user, valid = r64(cp, 8), r64(cp, 16)
    if user == 0 or user >= main * bps:
        bad.append(f"Wrong user_block_count: {user}")
    if valid > user:
        bad.append(f"Wrong valid_user_blocks: {valid}, user_block_count: {user}")
    node = [(r32(cp, 36 + 4 * i), r16(cp, 68 + 2 * i)) for i in range(3)]
    data = [(r32(cp, 84 + 4 * i), r16(cp, 116 + 2 * i)) for i in range(3)]
    for name, logs in (("Node", node), ("Data", data)):
        for s_, o in logs:
            if s_ >= main or o >= bps:
                bad.append(f"{name} curseg out of range: ({s_}, {o})")
    segnos = [s_ for s_, _ in node + data]
    if len(set(segnos)) != 6:
        bad.append(f"cursegs share a segment: {segnos}")
    if r32(cp, 156) != ((sit // 2) * bps) // 8 or r32(cp, 160) != ((nat // 2) * bps) // 8:
        bad.append("Wrong bitmap size")
    # Linux 7.2 sanity_check_ckpt: the SIT version bitmap must cover every
    # SIT block, which a single (unmirrored) SIT segment cannot give.
    sit_blk_cnt = -(-main // 55)
    if r32(cp, 156) * 8 < sit_blk_cnt:
        bad.append(f"Wrong bitmap size: sit: {r32(cp, 156)}, sit_blk_cnt:{sit_blk_cnt}")
    if not v.lxcp and 192 + r32(cp, 156) + r32(cp, 160) > 3072:
        bad.append("version bitmaps overlap the LPJ1 extension")
    ss = r32(cp, 140)
    if ss < 1 or ss > bps - 1 - 6:
        bad.append(f"Wrong cp_pack_start_sum: {ss}")
    flags = r32(cp, 132)
    if flags & (0x14 if v.lxcp else 0x16):
        bad.append(f"unsupported ckpt_flags {flags:#x} (orphan/compact/error)")
    base = 6 if flags & 0x401 else 3
    if 0 < total <= bps:
        for t, lim, name in ((0, 38, "nat"), (2, 6, "sit")):
            b = v.raw(v.cp_addr + total - (base + 1) + t)
            if r16(b, 3584) > lim:
                bad.append(f"invalid journal entries ({name} {r16(b, 3584)})")
    nodes = tot = 0
    for seg in range(main):
        e = v.sit_raw(seg)
        vb, ty = r16(e, 0) & 0x3FF, r16(e, 0) >> 10
        tot += vb
        if 3 <= ty <= 5:
            nodes += vb
    if nodes != r32(cp, 144):
        bad.append(f"SIT is corrupted node# {nodes} vs {r32(cp, 144)}")
    if tot > valid:
        bad.append(f"SIT is corrupted data# {tot} vs {valid}")
    for t, (s_, o) in enumerate(data + node):
        at = cp[176 + t]
        if at not in (0, 1) or s_ >= main or o >= bps:
            bad.append(f"curseg {t}: alloc_type {at}") if at not in (0, 1) else None
            continue
        vm = v.sit_raw(s_)[2:66]
        bit = lambda k: vm[k // 8] >> (7 - k % 8) & 1
        if bit(o) or (at == 0 and any(bit(k) for k in range(o + 1, bps))):
            bad.append(f"curseg {t} ({s_}, {o}) points at a valid block")
    return bad


N_IDS = 1018                                  # nids per (double) indirect node
OFS_IND1, OFS_IND2, OFS_DIND, OFS_XATTR = 3, 4 + N_IDS, 5 + 2 * N_IDS, 0x1FFFFFFF


def owner_ref(v, ino, ofs):
    """The nid inode `ino` holds at node offset `ofs` (0: none, or a node on the way is not what it must be)."""
    def node(nid):
        a = v.nat(nid) if 0 < nid < v.max_nid else 0
        if not v.main_blk <= a < v.main_end:
            return None
        b = v.blk(a)
        n, i, _o, _bits, _cp = f2fslx.footer(b)
        return b if n == nid and i == ino else None

    def child(nid, k):
        b = node(nid)
        return r32(b, 4 * k) if b and k < N_IDS else 0
    ib = node(ino)
    if ib is None or v.nat_ino(ino) != ino or f2fslx.footer(ib)[2] != 0:
        return 0
    nids = [r32(ib, f2fslx.I_NID + 4 * k) for k in range(5)]
    if ofs in (1, 2):
        return nids[ofs - 1]
    if ofs == OFS_XATTR:
        return r32(ib, f2fslx.I_XATTR_NID)
    for o, k in ((OFS_IND1, 2), (OFS_IND2, 3), (OFS_DIND, 4)):
        if ofs == o:
            return nids[k]
    if OFS_IND1 < ofs < OFS_IND2:
        return child(nids[2], ofs - OFS_IND1 - 1)
    if OFS_IND2 < ofs < OFS_DIND:
        return child(nids[3], ofs - OFS_IND2 - 1)
    if ofs > OFS_DIND:
        j, k = divmod(ofs - OFS_DIND - 1, N_IDS + 1)
        ind = child(nids[4], j)
        return ind if k == 0 else child(ind, k - 1)
    return 0


def owner_check(v):
    """Read-only (lane f2fsowner). Of the NAT entries that name themselves (ino == nid, what only an inode may do):
    `bad` = the node footer names another inode (the roll-forward bug of 2026-12-16 and before), with whether the owner's
    node tree holds the nid where the footer says (the kernel's condition for a repair); `odd` = the footer does not name
    the nid, or the address is outside the main area. `third` = entries that name another inode than their footer does.
    Returns (inode entries, bad [(nid, footer ino, footer ofs, verified)], odd, third)."""
    v.max_nid = (v.seg_cnt_nat // 2) * v.bps * NAT_PER_BLK
    inodes, bad, odd, third = 0, [], 0, 0
    for nid in range(v.root, min(v.next_nid, v.max_nid)):
        a = v.nat(nid)
        if a == 0:
            continue
        ino = v.nat_ino(nid)
        inodes += ino == nid
        if not v.main_blk <= a < v.main_end:
            odd += 1
            continue
        fnid, fino, fofs, _bits, _cp = f2fslx.footer(v.blk(a))
        if fnid != nid:
            odd += 1
        elif ino == nid and fino != nid:
            bad.append((nid, fino, fofs, fofs != 0 and fino != 0 and owner_ref(v, fino, fofs) == nid))
        elif fino != ino:
            third += 1
    return inodes, bad, odd, third


def mounted_at(path):
    """Mount points of the block device `path` (read from mountinfo; an image file is never mounted by itself)."""
    st = os.stat(path)
    if not stat.S_ISBLK(st.st_mode):
        return []
    dev = f"{os.major(st.st_rdev)}:{os.minor(st.st_rdev)}"
    with open("/proc/self/mountinfo") as f:
        return [w[4] for w in (l.split() for l in f) if w[2] == dev]


def owner_main(path):
    """`--owner-check <image|partition>`: opened O_RDONLY, never written. Exit 0 clean, 1 entries found, 3 not checkable."""
    if mounted_at(path):
        print("owner-check: the device is mounted: unmount it first (its blocks change under the check)")
        return 3
    v = Vol(path)
    if v.foreign():
        print("owner-check: the newest checkpoint was written by Linux: not checked (mount the volume read-write in LeandrOS once)")
        return 3
    inodes, bad, odd, third = owner_check(v)
    print(f"owner-check: {len(bad)} NAT entries name themselves as inode while the node footer names another inode")
    print(f"  of these {sum(b[3] for b in bad)} repairable (the owner's node tree holds the node); other damage {odd}; "
          f"entries naming a third inode {third}; inode entries {inodes}; next nid {v.next_nid}")
    print(f"  checkpoint ver {v.cp_ver} ({'clean' if v.flags & 1 else 'NOT clean'}); metadata area: blocks 0..{v.main_blk - 1} of 4096 bytes")
    for nid, fino, fofs, ok in bad[:20]:
        print(f"  nid {nid} owner (footer) {fino} ofs {fofs:#x}{'' if ok else ' NOT repairable'}")
    return 1 if bad or odd or third else 0


def main(argv):
    if len(argv) == 2 and argv[0] == "--owner-check":
        return owner_main(argv[1])
    if not argv or argv[0] in ("-h", "--help"):
        print(__doc__)
        return 2
    img, churn, strict, strict_links = argv[0], None, False, False
    linux = False
    i = 1
    while i < len(argv):
        if argv[i] == "--churn":
            churn = argv[i + 1]
            i += 2
        elif argv[i] == "--linux":
            linux = True
            i += 1
        elif argv[i] == "--strict-leaks":
            strict = True
            i += 1
        elif argv[i] == "--strict-links":
            strict_links = True
            i += 1
        else:
            print(f"unknown argument {argv[i]}")
            return 2
    v = Vol(img)
    f = Fsck(v)
    f.run()
    if churn:
        f.churn(churn)
    print(f"checkpoint ver {v.cp_ver} ({'clean' if v.flags & 1 else 'NOT clean'}), "
          f"{len(f.inodes)} inodes, {len(f.owner)} blocks in use, SIT valid {f.valid_total}, "
          f"leaked {len(f.leaked)}, next nid {v.next_nid}")
    if v.incompat:
        unk = v.incompat & ~CPJ_INCOMPAT_KNOWN
        print(f"feature mask {v.incompat:#x}: known bits {v.incompat & CPJ_INCOMPAT_KNOWN:#x}, "
              f"unknown bits {unk:#x}" + (" (a kernel mounts this volume read-only)" if unk else ""))
    print(f"node format: lx (Linux layout), {f.lx_checked} inodes checked for footer ofs, "
          f"i_blocks, dentry hash and bucket; SSA/SIT-type/counter problems {f.lx_ssa_bad}")
    if v.orphans:
        print(f"orphan list: {len(v.orphans)} nid(s), {len(f.orphans)} still unlinked inodes (reaped at mount)")
    if v.journal_blocks:
        print(f"checkpoint journal: {v.journal_blocks} block(s) read over the home blocks")
    for w in f.warnings[:10]:
        print("warning:", w)
    for ino, half, is_dir in f.no_extra:
        # (all of them: the list says what is to be copied)
        print(f"{'ERROR' if half else 'warning'}: ino {ino} {f.path(ino)}{'/' if is_dir else ''}: no extra area; Linux "
              + (f"takes {half} as the size of its inline xattrs and reads it wrong" if half else "reads it right only until its next write"))
    if f.no_extra:
        print(f"{len(f.no_extra)} inodes are from a LeandrOS that made them without the extra area. LeandrOS reads them right. What to do, there: "
              "copy each file (cp -a to a new name, then rename it over the old one) and make the directories anew. Do NOT let "
              "fsck.f2fs repair the volume before that: it frees blocks that are still in use.")
        if any(h for _, h, _ in f.no_extra):
            f.errors.append("inodes without the extra area")
    for w in f.link_errors[:10]:
        print("ERROR:" if strict_links else "warning:", w)
    if f.unknown_links:
        print(f"note: {f.unknown_links} directories carry the 'unknown' link count 1")
    if strict_links and f.link_errors:
        f.errors.append("links")
    if f.leaked:
        print(f"{'ERROR' if strict else 'warning'}: {len(f.leaked)} blocks marked valid but unreachable "
              f"(first {f.leaked[:8]})")
        if strict:
            f.errors.append("leaks")
    lbad = linux_check(v)
    for w in lbad[:10]:
        print(("ERROR" if linux else "warning") + ": linux:", w)
    print("linux checkpoint: " + ("ok" if not lbad else f"REJECTED ({len(lbad)})"))
    if linux and lbad:
        f.errors.append("linux")
    print("fsck-f2fs: " + ("PASS" if not f.errors else f"FAIL ({len(f.errors)} errors)"))
    return 0 if not f.errors else 1


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
