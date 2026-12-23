//! Group descriptors and bitmaps: giving out and taking back blocks and inodes.
use super::*;
use crate::crc::crc16;

const BG_BLOCK_UNINIT: u16 = 2;
/// Groups with some room that are looked at for a run of the wanted length before a shorter one is taken.
const TRIES: u32 = 8;

/// One descriptor, the fields the writer uses.
#[derive(Clone, Copy)]
pub(super) struct Desc {
    pub block_bitmap: u64,
    pub inode_bitmap: u64,
    pub inode_table: u64,
    pub free_blocks: u32,
    pub free_inodes: u32,
    pub dirs: u32,
    pub flags: u16,
    pub unused: u32,
}

fn bit(b: &[u8], i: usize) -> bool { b.get(i / 8).is_none_or(|x| x >> (i % 8) & 1 != 0) }
fn set_bits(b: &mut [u8], from: usize, n: usize) {
    for i in from..from + n {
        if let Some(x) = b.get_mut(i / 8) {
            *x |= 1 << (i % 8);
        }
    }
}
fn zeros(b: &[u8], n: usize) -> u32 { (0..n.div_ceil(8)).map(|i| (b.get(i).copied().unwrap_or(0xff) | if i == n / 8 { !((1u16 << (n % 8)) - 1) as u8 } else { 0 }).count_zeros()).sum() }
/// The first clear bit in `[from, to)`.
fn next_zero(b: &[u8], mut i: usize, to: usize) -> Option<usize> {
    while i < to {
        if i % 8 == 0 && b.get(i / 8) == Some(&0xff) {
            i += 8;
        } else if bit(b, i) {
            i += 1;
        } else {
            return Some(i);
        }
    }
    None
}

/// The ranges that belong to the volume itself, sorted and joined.
pub(super) fn zones<D: BlockDev>(fs: &Fs<D>) -> Result<Vec<(u64, u64)>> {
    let s = &fs.sb;
    let mut v: Vec<(u64, u64)> = Vec::new();
    let dpb = s.descs_per_block();
    let meta = s.has_incompat(INCOMPAT_META_BG);
    let old_gdb = if meta { s.first_meta_bg } else { s.groups.div_ceil(dpb) } as u64;
    let itb = (s.inodes_per_group as u64 * s.inode_size as u64).div_ceil(s.block_size() as u64);
    push(&mut v, (0, s.first_data_block as u64))?;
    for g in 0..s.groups {
        let first = s.group_first_block(g);
        let sup = s.has_super(g);
        if sup {
            push(&mut v, (first, first + 1))?;
        }
        if meta && g / dpb >= s.first_meta_bg {
            if matches!(g % dpb, 0 | 1) || g % dpb == dpb - 1 {
                push(&mut v, (first + sup as u64, first + sup as u64 + 1))?;
            }
        } else if sup {
            push(&mut v, (first + 1, first + 1 + old_gdb + s.reserved_gdt as u64))?;
        }
        let d = read_desc(fs, g)?;
        for (b, n) in [(d.block_bitmap, 1), (d.inode_bitmap, 1), (d.inode_table, itb)] {
            if !s.block_ok(b, n) {
                return Err(Error::Corrupt("group descriptor: outside the volume"));
            }
            push(&mut v, (b, b + n))?;
        }
    }
    let ip = fs.inode_any(s.journal_inum)?;
    let (mut l, n) = (0, ip.size >> s.block_bits);
    while l < n {
        let r = fs.map(&ip, l, n - l)?;
        if let Kind::Data(p) = r.kind {
            push(&mut v, (p, p + r.len))?;
        }
        l += r.len;
    }
    v.sort_unstable();
    let mut o: Vec<(u64, u64)> = Vec::new();
    for (a, b) in v {
        match o.last_mut() {
            Some(l) if a <= l.1 => l.1 = l.1.max(b),
            _ if a < b => push(&mut o, (a, b))?,
            _ => {}
        }
    }
    Ok(o)
}

fn read_desc<D: BlockDev>(fs: &Fs<D>, g: u32) -> Result<Desc> {
    let s = &fs.sb;
    let (blk, off) = s.desc_pos(g);
    let mut raw = [0u8; 1024];
    let d = raw.get_mut(..s.desc_size as usize).ok_or(Error::Corrupt("descriptor size"))?;
    fs.read_bytes((blk << s.block_bits) + off as u64, d)?;
    let gd = s.parse_desc(g, d)?;
    let wide = s.has_incompat(INCOMPAT_64BIT) && d.len() >= 64;
    let hi = |o: usize| -> Result<u64> { if wide { Ok((le32(d, o)? as u64) << 32) } else { Ok(0) } };
    Ok(Desc {
        block_bitmap: le32(d, 0)? as u64 | hi(0x20)?,
        inode_bitmap: le32(d, 4)? as u64 | hi(0x24)?,
        inode_table: gd.inode_table,
        free_blocks: gd.free_clusters,
        free_inodes: gd.free_inodes,
        dirs: le16(d, 0x10)? as u32 | if wide { (le16(d, 0x30)? as u32) << 16 } else { 0 },
        flags: gd.flags,
        unused: gd.itable_unused,
    })
}

impl<D: BlockDevMut> RwFs<D> {
    pub(super) fn desc(&self, g: u32) -> Result<Desc> { read_desc(&self.fs, g) }

    fn group_csums(&self) -> bool { self.fs.sb.has_ro(RO_GDT_CSUM | RO_METADATA_CSUM) }

    /// Store the counters and flags of `d`, and a bitmap's checksum: (is it the inode bitmap, the bitmap).
    fn put_desc(&mut self, g: u32, d: &Desc, bitmap: (bool, &[u8])) -> Result<()> {
        let s = &self.fs.sb;
        let (blk, off) = s.desc_pos(g);
        let (size, seed, uuid) = (s.desc_size as usize, s.csum_seed, s.uuid);
        let wide = s.has_incompat(INCOMPAT_64BIT) && size >= 64;
        let (csum, old_csum) = (s.metadata_csum(), s.has_ro(RO_GDT_CSUM));
        let covered = if bitmap.0 { s.inodes_per_group } else { s.blocks_per_group } as usize / 8;
        let bc = crc32c(seed, sub(bitmap.1, 0, covered)?);
        self.edit(blk, |b| {
            let b = wr(b, off, size)?;
            let mut pair = |lo: usize, hi: usize, v: u32| -> Result<()> {
                put16(b, lo, v as u16)?;
                if wide { put16(b, hi, (v >> 16) as u16) } else { Ok(()) }
            };
            pair(0x0C, 0x2C, d.free_blocks)?;
            pair(0x0E, 0x2E, d.free_inodes)?;
            pair(0x10, 0x30, d.dirs)?;
            if csum {
                if bitmap.0 { pair(0x1A, 0x3A, bc)? } else { pair(0x18, 0x38, bc)? }
            }
            if csum || old_csum {
                pair(0x1C, 0x32, d.unused)?;
                put16(b, 0x12, d.flags)?;
                put16(b, 0x1E, 0)?;
                let c = if csum {
                    crc32c(crc32c(seed, &g.to_le_bytes()), b) as u16
                } else {
                    let c = crc16(crc16(crc16(!0, &uuid), &g.to_le_bytes()), sub(b, 0, 0x1E)?);
                    crc16(c, b.get(0x20..).unwrap_or(&[]))
                };
                put16(b, 0x1E, c)?;
            }
            Ok(())
        })
    }

    fn blocks_in(&self, g: u32) -> usize { (self.fs.sb.blocks_count - self.fs.sb.group_first_block(g)).min(self.fs.sb.blocks_per_group as u64) as usize }

    /// A checked copy of a bitmap; one that mkfs left out is built.
    fn bitmap(&self, g: u32, d: &Desc, inodes: bool) -> Result<Vec<u8>> {
        let s = &self.fs.sb;
        let (blk, all, have, free) = if inodes {
            (d.inode_bitmap, s.inodes_per_group as usize, s.inodes_per_group as usize, d.free_inodes)
        } else {
            (d.block_bitmap, s.blocks_per_group as usize, self.blocks_in(g), d.free_blocks)
        };
        let b = if d.flags & if inodes { BG_INODE_UNINIT } else { BG_BLOCK_UNINIT } != 0 {
            let mut b = zeroed(self.bs())?;
            set_bits(&mut b, have, self.bs() * 8 - have);
            if !inodes {
                let (first, end) = (s.group_first_block(g), s.group_first_block(g) + have as u64);
                let i = self.zones.partition_point(|z| z.1 <= first);
                for z in self.zones.iter().skip(i).take_while(|z| z.0 < end) {
                    let a = z.0.max(first);
                    set_bits(&mut b, (a - first) as usize, (z.1.min(end) - a) as usize);
                }
            }
            b
        } else {
            let b = self.fs.block(blk)?;
            if self.csum() {
                let (blk, off) = s.desc_pos(g);
                let mut raw = [0u8; 64];
                let raw = raw.get_mut(..(s.desc_size as usize).min(64)).ok_or(Error::Invalid)?;
                self.fs.read_bytes((blk << s.block_bits) + off as u64, raw)?;
                let c = crc32c(s.csum_seed, sub(&b, 0, all / 8)?);
                let (lo, hi) = if inodes { (0x1A, 0x3A) } else { (0x18, 0x38) };
                let ok = if s.has_incompat(INCOMPAT_64BIT) && raw.len() >= 64 {
                    c == le16(raw, lo)? as u32 | (le16(raw, hi)? as u32) << 16
                } else {
                    c as u16 == le16(raw, lo)?
                };
                if !ok {
                    return Err(Error::BadCrc("bitmap"));
                }
            }
            b
        };
        if zeros(&b, have) != free {
            return Err(Error::Corrupt("a bitmap and its free count differ"));
        }
        Ok(b)
    }

    pub(super) fn zone_free(&self, a: u64, n: u64) -> Result<()> {
        let i = self.zones.partition_point(|z| z.1 <= a);
        if self.zones.get(i).is_some_and(|z| z.0 < a + n) || !self.fs.sb.block_ok(a, n) {
            return Err(Error::Corrupt("a block of the volume's own structures in use as a file block"));
        }
        Ok(())
    }

    /// Take up to `want` neighbouring blocks, near `goal`. The caller counts them in the inode.
    pub(super) fn alloc_blocks(&mut self, goal: u64, want: u32) -> Result<(u64, u32)> {
        let s = &self.fs.sb;
        // the end of a write needs blocks for the extent tree when nobody else gets one any more
        let kept = if self.nofail { 0 } else { (s.blocks_count / 50).min(256) } + if self.reserve || self.nofail { 0 } else { s.r_blocks_count };
        if self.free_blocks <= kept {
            return Err(Error::NoSpace);
        }
        let want = want.min((self.free_blocks - kept).min(u32::MAX as u64) as u32).max(1) as usize;
        let goal = if goal >= s.first_data_block as u64 && goal < s.blocks_count { goal } else { s.first_data_block as u64 };
        let rel = goal - s.first_data_block as u64;
        let (g0, at) = ((rel / s.blocks_per_group as u64) as u32, (rel % s.blocks_per_group as u64) as usize);
        let groups = s.groups;
        let mut best: Option<(u32, usize, usize)> = None; // (group, first bit, length)
        let mut tries = 0;
        for i in 0..groups {
            let g = ((g0 as u64 + i as u64) % groups as u64) as u32;
            let d = self.desc(g)?;
            if d.free_blocks == 0 {
                continue;
            }
            let have = self.blocks_in(g);
            let mut b = self.bitmap(g, &d, false)?;
            // what the running transaction frees still belongs to its old owner
            let first = self.fs.sb.group_first_block(g);
            for (a, n) in &self.freed {
                let (lo, hi) = ((*a).max(first), (*a + *n).min(first + have as u64));
                if lo < hi {
                    set_bits(&mut b, (lo - first) as usize, (hi - lo) as usize);
                }
            }
            let mut run = |from: usize, to: usize| -> bool {
                let mut x = from;
                while let Some(a) = next_zero(&b, x, to) {
                    let mut n = 1;
                    while n < want && a + n < have && !bit(&b, a + n) {
                        n += 1;
                    }
                    if best.is_none_or(|q| n > q.2) {
                        best = Some((g, a, n));
                    }
                    if n >= want || (i == 0 && a == at) {
                        return true;
                    }
                    x = a + n;
                }
                false
            };
            let from = if i == 0 { at } else { 0 };
            if run(from, have) || (from > 0 && run(0, from)) {
                break;
            }
            tries += 1;
            if best.is_some() && tries >= TRIES {
                break;
            }
        }
        let (g, a, n) = best.ok_or(Error::NoSpace)?;
        let start = self.fs.sb.group_first_block(g) + a as u64;
        self.zone_free(start, n as u64)?;
        let mut d = self.desc(g)?;
        let mut b = self.bitmap(g, &d, false)?;
        set_bits(&mut b, a, n);
        d.free_blocks -= n as u32;
        d.flags &= !BG_BLOCK_UNINIT;
        self.put_desc(g, &d, (false, &b))?;
        self.put(d.block_bitmap, b)?;
        self.free_blocks -= n as u64;
        Ok((start, n as u32))
    }

    /// Give back `n` blocks from `start` on. `meta`: they held metadata, so older copies in the log must not come back.
    pub(super) fn free_blocks(&mut self, start: u64, n: u64, meta: bool) -> Result<()> {
        self.zone_free(start, n)?;
        let (mut at, end) = (start, start + n);
        while at < end {
            let s = &self.fs.sb;
            let g = ((at - s.first_data_block as u64) / s.blocks_per_group as u64) as u32;
            let first = s.group_first_block(g);
            let have = self.blocks_in(g);
            let (a, m) = ((at - first) as usize, (end.min(first + have as u64) - at) as usize);
            let mut d = self.desc(g)?;
            let mut b = self.bitmap(g, &d, false)?;
            for i in a..a + m {
                if !bit(&b, i) {
                    return Err(Error::Corrupt("a block is freed twice"));
                }
                if let Some(x) = b.get_mut(i / 8) {
                    *x &= !(1 << (i % 8));
                }
            }
            d.free_blocks += m as u32;
            d.flags &= !BG_BLOCK_UNINIT;
            self.put_desc(g, &d, (false, &b))?;
            self.put(d.block_bitmap, b)?;
            at += m as u64;
        }
        if meta {
            for b in start..end {
                push(&mut self.revoke, b)?;
            }
        }
        push(&mut self.freed, (start, n))?;
        self.free_blocks += n;
        Ok(())
    }

    /// Take an inode, in the group of `near` if that has one (a directory: in a group that is emptier than the average). Returns the number;
    /// its slot reads as zeros or as the inode that had it before.
    pub(super) fn alloc_inode(&mut self, near: u32, dir: bool) -> Result<u32> {
        let s = &self.fs.sb;
        let (groups, ipg) = (s.groups, s.inodes_per_group);
        let g0 = (near - 1) / ipg;
        let average = self.free_inodes / groups;
        for pass in 0..2 {
            for i in 0..groups {
                let g = ((g0 as u64 + i as u64) % groups as u64) as u32;
                let mut d = self.desc(g)?;
                if d.free_inodes == 0 || (pass == 0 && (d.free_blocks == 0 || (dir && d.free_inodes < average))) {
                    continue;
                }
                let mut b = self.bitmap(g, &d, true)?;
                let n = next_zero(&b, 0, ipg as usize).ok_or(Error::Corrupt("inode bitmap"))?;
                let ino = g * ipg + n as u32 + 1;
                if ino < self.fs.sb.first_ino {
                    return Err(Error::Corrupt("a reserved inode is free"));
                }
                set_bits(&mut b, n, 1);
                if self.group_csums() {
                    let used = if d.flags & BG_INODE_UNINIT != 0 { 0 } else { ipg.saturating_sub(d.unused) as usize };
                    if n > used {
                        return Err(Error::Corrupt("inode bitmap and the used part of the inode table differ"));
                    }
                    if n == used {
                        self.fresh_slot(&d, n)?;
                        d.unused = ipg - n as u32 - 1;
                    }
                }
                d.flags &= !BG_INODE_UNINIT;
                d.free_inodes -= 1;
                d.dirs += dir as u32;
                self.put_desc(g, &d, (true, &b))?;
                self.put(d.inode_bitmap, b)?;
                self.free_inodes = self.free_inodes.checked_sub(1).ok_or(Error::Corrupt("free inode count"))?;
                return Ok(ino);
            }
        }
        Err(Error::NoSpace)
    }

    /// Slot `n` is the first one behind the used part of the table: mkfs may have left anything there, up to the end of the block.
    fn fresh_slot(&mut self, d: &Desc, n: usize) -> Result<()> {
        let size = self.fs.sb.inode_size as usize;
        let at = n * size;
        let bs = self.bs();
        let blk = d.inode_table + (at / bs) as u64;
        if at % bs == 0 {
            let b = zeroed(bs)?;
            return self.put(blk, b);
        }
        self.edit(blk, |b| {
            b.get_mut(at % bs..).ok_or(Error::Invalid)?.fill(0);
            Ok(())
        })
    }

    pub(super) fn free_inode(&mut self, ino: u32, dir: bool) -> Result<()> {
        let ipg = self.fs.sb.inodes_per_group;
        let (g, n) = ((ino - 1) / ipg, ((ino - 1) % ipg) as usize);
        let mut d = self.desc(g)?;
        let mut b = self.bitmap(g, &d, true)?;
        if ino < self.fs.sb.first_ino || !bit(&b, n) {
            return Err(Error::Corrupt("an inode is freed twice"));
        }
        if let Some(x) = b.get_mut(n / 8) {
            *x &= !(1 << (n % 8));
        }
        d.free_inodes += 1;
        d.dirs = d.dirs.checked_sub(dir as u32).ok_or(Error::Corrupt("directory count"))?;
        self.put_desc(g, &d, (true, &b))?;
        self.put(d.inode_bitmap, b)?;
        self.free_inodes += 1;
        Ok(())
    }
}
