//! In-memory log replay: pass 1 (buffer cancel table) and pass 2 (buf, inode, icreate items)
//! into a sector overlay over the read-only device. Nothing is ever written to the device.
//! Intent items are collected (`pending`) for the intent-recovery lane, not executed.
//!
//! The replay rules are written from the book's item descriptions and verified black-box
//! against Linux's mount-time replay of the same images (tests/xfs/logrd-test.sh); where a rule
//! was only learnt from that comparison the comment says "derived".
use crate::items::*;
use crate::log::*;
use crate::*;
use alloc::boxed::Box;
use alloc::collections::BTreeMap;
use alloc::vec;
use alloc::vec::Vec;
use xfs_core::ag::*;
use xfs_core::btree::*;
use xfs_core::crc::update_cksum;
use xfs_core::dir::*;
use xfs_core::attr::*;
use xfs_core::inode::*;
use xfs_core::sb::*;
use xfs_core::util::{be16, be32, be64};

/// Intent that has no matching done item at the head: recovery must finish it.
#[derive(Debug, Clone)]
pub struct Pending {
    pub ty: u16,
    pub id: u64,
    pub tid: u32,
    pub lsn: u64,
    pub regions: Vec<Vec<u8>>,
}

#[derive(Debug, Clone, Default)]
pub struct Stats {
    pub records: u32,
    pub transactions: u32,
    pub items: u32,
    pub bufs: u32,
    pub bufs_skipped_lsn: u32,
    pub bufs_cancelled: u32,
    pub inodes: u32,
    pub inodes_skipped_lsn: u32,
    pub icreates: u32,
    /// Items seen per item type.
    pub types: BTreeMap<u16, u32>,
    /// Records whose header is larger than one block (extended cycle data).
    pub ext_records: u32,
}

/// Result of a replay: the final contents of every touched 512-byte sector.
pub struct Recovered {
    pub head: Pos,
    pub tail: Pos,
    pub clean: bool,
    pub sectors: BTreeMap<u64, Box<[u8; BB]>>,
    pub pending: Vec<Pending>,
    pub stats: Stats,
}

impl Recovered {
    /// Number of non-empty unlinked-inode hash buckets in the AGIs after the replay. Recovery
    /// (lane xfsintent) still has to process those inodes; Linux does so at mount time, which
    /// also changes blocks this replay does not touch.
    pub fn unlinked_buckets<D: BlockDev>(&self, dev: &D, sb: &Superblock) -> Result<u32> {
        let mut n = 0;
        for ag in 0..sb.agcount {
            let mut b = [0u8; BB];
            self.read(dev, sb.agb_daddr(ag, 0) + 2, &mut b)?;
            if be32(&b, 0) != AGI_MAGIC {
                continue;
            }
            for k in 0..AGI_UNLINKED_BUCKETS {
                if be32(&b, 40 + 4 * k) != 0xffff_ffff {
                    n += 1;
                }
            }
        }
        Ok(n)
    }

    /// Bytes of a block range through the overlay, falling back to `dev`.
    pub fn read<D: BlockDev>(&self, dev: &D, daddr: u64, buf: &mut [u8]) -> Result<()> {
        dev.read(daddr, buf)?;
        for (i, c) in buf.chunks_mut(BB).enumerate() {
            if let Some(s) = self.sectors.get(&(daddr + i as u64)) {
                c.copy_from_slice(&s[..c.len()]);
            }
        }
        Ok(())
    }
}

/// Which LSN of a transaction the lsn comparisons use. derived: the on-disk di_lsn Linux stamps
/// into replayed inodes tells which; see `tests/xfs/logrd-test.sh`.
pub const USE_COMMIT_LSN: bool = false;

struct Ctx<'a, D: BlockDev> {
    dev: &'a D,
    sb: &'a Superblock,
    ov: BTreeMap<u64, Box<[u8; BB]>>,
    cancel: BTreeMap<(u64, u32), u32>,
    stats: Stats,
}

/// Replay the log of `dev` (a whole XFS image or device, read only) in memory.
pub fn recover<D: BlockDev>(dev: &D, sb: &Superblock) -> Result<Recovered> {
    let log = Log::new(dev, sb)?;
    let loc = log.locate()?;
    let mut ctx = Ctx { dev, sb, ov: BTreeMap::new(), cancel: BTreeMap::new(), stats: Stats::default() };
    let mut pending: Vec<Pending> = Vec::new();
    if !loc.is_clean() {
        let recs = log.records(&loc)?;
        ctx.stats.records = recs.len() as u32;
        ctx.stats.ext_records = recs.iter().filter(|r| r.hdr.hdr_bb() > 1).count() as u32;
        let trans = transactions(&recs)?;
        ctx.stats.transactions = trans.len() as u32;
        let mut parsed = Vec::with_capacity(trans.len());
        for t in &trans {
            parsed.push(parse_items(&t.regions)?);
        }
        // Pass 1: remember cancelled buffers.
        for items in &parsed {
            for it in items {
                if let Item::Buf(b) = it {
                    if b.flags & BLF_CANCEL != 0 {
                        *ctx.cancel.entry((b.blkno, b.len)).or_insert(0) += 1;
                    }
                }
            }
        }
        // Pass 2.
        for (t, items) in trans.iter().zip(parsed.iter()) {
            let lsn = if USE_COMMIT_LSN { t.commit_lsn } else { t.start_lsn };
            let mut order: Vec<&Item> = items.iter().collect();
            // derived: within one checkpoint the cancel records are applied last (a chunk created
            // and freed in the same checkpoint must not replay), after inode buffers, inode chunk
            // creation, other buffers, inode items, intents.
            order.sort_by_key(|i| match i {
                Item::Buf(b) if b.flags & BLF_CANCEL != 0 => 9,
                Item::Icreate(_) => 1,
                Item::Buf(b) if b.flags & BLF_INODE_BUF == 0 => 2,
                Item::Inode(_) => 3,
                // derived (trace of Linux's recovery of our logs): inode buffers, which only carry
                // unlinked pointers, come after the inode items
                Item::Buf(_) => 4,
                _ => 5,
            });
            ctx.stats.items += items.len() as u32;
            for i in items {
                *ctx.stats.types.entry(i.ty()).or_insert(0) += 1;
            }
            for it in order {
                match it {
                    Item::Buf(b) => ctx.replay_buf(b, lsn)?,
                    Item::Inode(i) => ctx.replay_inode(i, lsn)?,
                    Item::Icreate(c) => ctx.replay_icreate(c, lsn)?,
                    Item::Intent { ty, id, regions } => {
                        pending.push(Pending { ty: *ty, id: *id, tid: t.tid, lsn, regions: regions.clone() })
                    }
                    Item::Done { ty, id } => {
                        let want = *ty - 1; // each done item type is its intent's type + 1
                        if let Some(p) = pending.iter().position(|p| p.id == *id && p.ty == want) {
                            pending.remove(p);
                        }
                    }
                }
            }
        }
    }
    Ok(Recovered {
        head: loc.head,
        tail: loc.tail,
        clean: loc.is_clean(),
        sectors: ctx.ov,
        pending,
        stats: ctx.stats,
    })
}

/// LSN stored in a metadata block header, by magic; None when the block has no LSN field.
pub fn block_lsn(b: &[u8]) -> Option<u64> {
    lsn_off(b).map(|o| be64(b, o))
}

/// Offset of the LSN field of a recognised self-describing block.
pub fn lsn_off(b: &[u8]) -> Option<usize> {
    if b.len() < 4 {
        return None;
    }
    let m = be32(b, 0);
    let off = match m {
        SB_MAGIC => 240,
        AGF_MAGIC => 208,
        AGI_MAGIC => 320,
        AGFL_MAGIC => 24,
        MAGIC_BNOBT | MAGIC_CNTBT | MAGIC_INOBT | MAGIC_FINOBT | MAGIC_RMAPBT | MAGIC_REFCBT => 24,
        MAGIC_BMBT => 32,
        DIR3_BLOCK_MAGIC | DIR3_DATA_MAGIC | DIR3_FREE_MAGIC => 16,
        ATTR_RMT_MAGIC | SYMLINK_RMT_MAGIC => 48,
        _ => match be16(b, 8) {
            DA3_NODE_MAGIC | DIR3_LEAF1_MAGIC | DIR3_LEAFN_MAGIC | ATTR3_LEAF_MAGIC => 24,
            _ => return None,
        },
    };
    if b.len() < off + 8 {
        return None;
    }
    Some(off)
}

/// CRC field offset of a recognised self-describing block.
pub fn crc_off(b: &[u8]) -> Option<usize> {
    if b.len() < 16 {
        return None;
    }
    Some(match be32(b, 0) {
        SB_MAGIC => SB_CRC_OFF,
        AGF_MAGIC => AGF_CRC_OFF,
        AGI_MAGIC => AGI_CRC_OFF,
        AGFL_MAGIC => AGFL_CRC_OFF,
        MAGIC_BNOBT | MAGIC_CNTBT | MAGIC_INOBT | MAGIC_FINOBT | MAGIC_RMAPBT | MAGIC_REFCBT => 52,
        MAGIC_BMBT => 64,
        DIR3_BLOCK_MAGIC | DIR3_DATA_MAGIC | DIR3_FREE_MAGIC => 4,
        ATTR_RMT_MAGIC | SYMLINK_RMT_MAGIC => 12,
        _ => match be16(b, 8) {
            DA3_NODE_MAGIC | DIR3_LEAF1_MAGIC | DIR3_LEAFN_MAGIC | ATTR3_LEAF_MAGIC => 12,
            _ => return None,
        },
    })
}

impl<'a, D: BlockDev> Ctx<'a, D> {
    fn read(&self, daddr: u64, nbb: u32) -> Result<Vec<u8>> {
        let mut v = vec![0u8; nbb as usize * BB];
        self.dev.read(daddr, &mut v)?;
        for (i, c) in v.chunks_mut(BB).enumerate() {
            if let Some(s) = self.ov.get(&(daddr + i as u64)) {
                c.copy_from_slice(&s[..]);
            }
        }
        Ok(v)
    }
    fn write(&mut self, daddr: u64, data: &[u8]) {
        for (i, c) in data.chunks(BB).enumerate() {
            let mut s = Box::new([0u8; BB]);
            s[..c.len()].copy_from_slice(c);
            self.ov.insert(daddr + i as u64, s);
        }
    }

    /// True when a still-open cancel record covers this buffer (replay of it must be skipped).
    fn cancelled(&self, blkno: u64, len: u32) -> bool {
        self.cancel.get(&(blkno, len)).map_or(false, |c| *c > 0)
    }

    /// True when any open cancel record covers sector `sec`. Inode items and inode chunk creation
    /// are cancelled per inode cluster buffer, whose size differs from the item's own buffer, so
    /// those two check sector coverage rather than an exact (blkno, len) match. derived: logs
    /// show 32-block cancels for the two clusters of a chunk whose ICREATE spans 64 blocks.
    fn sector_cancelled(&self, sec: u64) -> bool {
        self.cancel.iter().any(|((b, l), c)| *c > 0 && sec >= *b && sec < *b + *l as u64)
    }

    fn replay_buf(&mut self, b: &BufItem, lsn: u64) -> Result<()> {
        self.stats.bufs += 1;
        if b.flags & BLF_CANCEL != 0 {
            // Reaching the cancel record in pass 2 closes one cancellation.
            if let Some(c) = self.cancel.get_mut(&(b.blkno, b.len)) {
                *c -= 1;
                if *c == 0 {
                    self.cancel.remove(&(b.blkno, b.len));
                }
            }
            return Ok(());
        }
        if self.cancelled(b.blkno, b.len) {
            self.stats.bufs_cancelled += 1;
            return Ok(());
        }
        if b.flags & (BLF_UDQUOT_BUF | BLF_PDQUOT_BUF | BLF_GDQUOT_BUF) != 0 {
            return Err(LogError::Unsupported("quota buffer"));
        }
        let mut buf = self.read(b.blkno, b.len)?;
        if b.flags & BLF_INODE_BUF == 0 {
            if let Some(bl) = block_lsn(&buf) {
                // derived: a block whose LSN field is all ones (remote attribute value blocks are
                // written outside the log and carry no LSN) never wins the comparison: Linux replays
                // over it (xd2-1: a leaf block replayed over a stale remote-value block).
                if bl != u64::MAX && bl >= lsn {
                    self.stats.bufs_skipped_lsn += 1;
                    return Ok(());
                }
            }
        }
        // Copy each logged run into place.
        let mut runs = Vec::new();
        let total = b.map.len() * 32;
        let mut i = 0;
        while i < total {
            if b.map[i / 32] >> (i % 32) & 1 == 1 {
                let s = i;
                while i < total && b.map[i / 32] >> (i % 32) & 1 == 1 {
                    i += 1;
                }
                runs.push(s * BLF_CHUNK);
            } else {
                i += 1;
            }
        }
        if b.flags & BLF_INODE_BUF != 0 {
            // an inode buffer item carries unlinked pointers: only the pointer field of each
            // inode inside a logged run is taken over (derived: Linux's replay)
            let isz = self.sb.inodesize as usize;
            for k in 0..buf.len() / isz {
                let o = k * isz + 96;
                for (off, d) in runs.iter().zip(b.data.iter()) {
                    if o >= *off && o + 4 <= off + d.len() {
                        buf[o..o + 4].copy_from_slice(&d[o - off..o - off + 4]);
                    }
                }
            }
        } else {
            for (off, d) in runs.iter().zip(b.data.iter()) {
                if off + d.len() > buf.len() {
                    return Err(LogError::Corrupt("buf region beyond buffer"));
                }
                buf[*off..*off + d.len()].copy_from_slice(d);
            }
        }
        self.finish_buf(&mut buf, b.flags & BLF_INODE_BUF != 0, lsn);
        self.write(b.blkno, &buf);
        Ok(())
    }

    /// Recompute the CRC of the block types we know (Linux's write verifiers do this when the
    /// recovered buffer goes back to disk; derived: logged copies do not carry a valid CRC).
    fn finish_buf(&self, buf: &mut [u8], inode_buf: bool, lsn: u64) {
        if inode_buf || (buf.len() >= 2 && be16(buf, 0) == DINODE_MAGIC) {
            let isz = self.sb.inodesize as usize;
            for ino in buf.chunks_mut(isz) {
                if ino.len() == isz && be16(ino, 0) == DINODE_MAGIC && ino[4] == 3 {
                    update_cksum(ino, DINODE_CRC_OFF);
                }
            }
            return;
        }
        // derived: Linux leaves the replayed block carrying the LSN of the replayed transaction.
        if let Some(o) = lsn_off(buf) {
            buf[o..o + 8].copy_from_slice(&lsn.to_be_bytes());
        }
        if let Some(o) = crc_off(buf) {
            update_cksum(buf, o);
        }
    }

    fn replay_icreate(&mut self, c: &Icreate, lsn: u64) -> Result<()> {
        self.stats.icreates += 1;
        let sb = self.sb;
        let bpb = sb.blocksize / BB as u32;
        let daddr = sb.agb_daddr(c.ag, c.agbno);
        let nbb = c.length * bpb;
        if c.isize != sb.inodesize as u32 || c.count * c.isize != c.length * sb.blocksize {
            return Err(LogError::Corrupt("icreate geometry"));
        }
        let mut buf = self.read(daddr, nbb)?;
        let orig = buf.clone();
        let isz = c.isize as usize;
        // No LSN guard: an ICREATE at or after the tail is followed in the log by every later
        // change of its inodes, and a torn home write of the cluster may carry newer inodes next
        // to uninitialised ones (found by the inode crash matrix; Linux re-initialises as well).
        let agino0 = c.agbno * sb.inopblock as u32;
        for (k, ino) in buf.chunks_mut(isz).enumerate() {
            ino.fill(0);
            ino[0..2].copy_from_slice(&DINODE_MAGIC.to_be_bytes());
            ino[4] = 3;
            ino[92..96].copy_from_slice(&c.gen.to_be_bytes());
            ino[96..100].copy_from_slice(&[0xff; 4]);
            let n = sb.make_ino(c.ag, agino0 + k as u32);
            ino[152..160].copy_from_slice(&n.to_be_bytes());
            ino[160..176].copy_from_slice(&sb.block_uuid());
            update_cksum(ino, DINODE_CRC_OFF);
        }
        // Sectors of cancelled cluster buffers keep what is on disk.
        for i in 0..nbb as usize {
            if self.sector_cancelled(daddr + i as u64) {
                buf[i * BB..(i + 1) * BB].copy_from_slice(&orig[i * BB..(i + 1) * BB]);
            }
        }
        self.write(daddr, &buf);
        Ok(())
    }

    fn replay_inode(&mut self, it: &InodeItem, lsn: u64) -> Result<()> {
        self.stats.inodes += 1;
        if it.fields & (ILOG_DOWNER | ILOG_AOWNER) != 0 {
            return Err(LogError::Unsupported("inode fork owner change"));
        }
        let sb = self.sb;
        let isz = sb.inodesize as usize;
        if self.sector_cancelled(it.blkno + (it.boff as u64) / BB as u64) {
            return Ok(());
        }
        let mut buf = self.read(it.blkno, it.len)?;
        let off = it.boff as usize;
        if off + isz > buf.len() {
            return Err(LogError::Corrupt("inode offset"));
        }
        {
            let d = &buf[off..off + isz];
            if be16(d, 0) != DINODE_MAGIC {
                return Err(LogError::Corrupt("inode magic on disk"));
            }
            if d[4] == 3 && be64(d, 112) >= lsn {
                self.stats.inodes_skipped_lsn += 1;
                return Ok(());
            }
        }
        let mut ri = it.regions.iter();
        let dip = &mut buf[off..off + isz];
        if it.fields & ILOG_CORE != 0 {
            let core = ri.next().ok_or(LogError::Corrupt("inode core region"))?;
            if core.len() != DINODE_CORE_SIZE {
                return Err(LogError::Unsupported("inode core size (only v3 inodes)"));
            }
            log_core_to_disk(core, &mut dip[..DINODE_CORE_SIZE], lsn);
        }
        let forkoff = dip[82] as usize;
        let dfork_end = if forkoff != 0 { DINODE_CORE_SIZE + forkoff * 8 } else { isz };
        if it.fields & (ILOG_DDATA | ILOG_DEXT | ILOG_DBROOT) != 0 {
            let r = ri.next().ok_or(LogError::Corrupt("data fork region"))?;
            if it.fields & ILOG_DBROOT == 0 && DINODE_CORE_SIZE + r.len() > dfork_end {
                return Err(LogError::Corrupt("data fork too big"));
            }
            if it.fields & ILOG_DBROOT != 0 {
                // in-core root block (72 byte long header, packed keys then pointers) back to the
                // inode's root layout (keys and pointers spaced for the fork's record capacity)
                if r.len() < 72 {
                    return Err(LogError::Corrupt("bmbt root region"));
                }
                let dsz = dfork_end - DINODE_CORE_SIZE;
                let nr = u16::from_be_bytes([r[6], r[7]]) as usize;
                let maxr = (dsz - 4) / 16;
                if nr > maxr || r.len() != 72 + nr * 16 {
                    return Err(LogError::Corrupt("bmbt root record count"));
                }
                let fk = &mut dip[DINODE_CORE_SIZE..dfork_end];
                fk.fill(0);
                fk[0..4].copy_from_slice(&r[4..8]);
                fk[4..4 + nr * 8].copy_from_slice(&r[72..72 + nr * 8]);
                fk[4 + maxr * 8..4 + maxr * 8 + nr * 8].copy_from_slice(&r[72 + nr * 8..]);
            } else {
                dip[DINODE_CORE_SIZE..DINODE_CORE_SIZE + r.len()].copy_from_slice(r);
            }
        } else if it.fields & ILOG_DEV != 0 {
            let dev = rd32(&it.rdev_or_uuid, 0);
            dip[DINODE_CORE_SIZE..DINODE_CORE_SIZE + 4].copy_from_slice(&dev.to_be_bytes());
        } else if it.fields & ILOG_UUID != 0 {
            dip[DINODE_CORE_SIZE..DINODE_CORE_SIZE + 16].copy_from_slice(&it.rdev_or_uuid);
        }
        if it.fields & (ILOG_ADATA | ILOG_AEXT | ILOG_ABROOT) != 0 {
            let r = ri.next().ok_or(LogError::Corrupt("attr fork region"))?;
            if forkoff == 0 {
                return Err(LogError::Corrupt("attr fork logged without forkoff"));
            }
            let s = DINODE_CORE_SIZE + forkoff * 8;
            if s + r.len() > isz {
                return Err(LogError::Corrupt("attr fork too big"));
            }
            dip[s..s + r.len()].copy_from_slice(r);
        }
        update_cksum(dip, DINODE_CRC_OFF);
        self.write(it.blkno, &buf);
        Ok(())
    }
}

/// Convert a logged inode core (host = little endian) to the on-disk big-endian core. derived:
/// the logged core has the on-disk field order and widths (176 bytes for v3); xfs_logprint's
/// "CORE inode" values match the swapped fields, and Linux's replayed dinode matches this
/// conversion on every field (tests/xfs/logrd-test.sh). The reserved CRC is recomputed by the
/// caller; di_lsn is stamped with the transaction LSN.
fn sw(src: &[u8], dst: &mut [u8], o: usize, w: usize) {
    for k in 0..w {
        dst[o + k] = src[o + w - 1 - k];
    }
}

pub fn log_core_to_disk(src: &[u8], dst: &mut [u8], lsn: u64) {
    let flags2 = rd64(src, 120);
    let nr64 = flags2 & DIFLAG2_NREXT64 != 0;
    let big = flags2 & DIFLAG2_BIGTIME != 0;
    for (o, w) in [(0, 2), (2, 2), (6, 2), (8, 4), (12, 4), (16, 4), (20, 2), (22, 2)] {
        sw(src, dst, o, w);
    }
    dst[4] = src[4];
    dst[5] = src[5];
    if nr64 {
        sw(src, dst, 24, 8);
    } else {
        dst[24..30].copy_from_slice(&src[24..30]);
        sw(src, dst, 30, 2);
    }
    for base in [32usize, 40, 48] {
        if big {
            sw(src, dst, base, 8);
        } else {
            sw(src, dst, base, 4);
            sw(src, dst, base + 4, 4);
        }
    }
    sw(src, dst, 56, 8);
    sw(src, dst, 64, 8);
    sw(src, dst, 72, 4);
    sw(src, dst, 76, 4);
    sw(src, dst, 80, 2);
    dst[82] = src[82];
    dst[83] = src[83];
    sw(src, dst, 84, 4);
    sw(src, dst, 88, 2);
    sw(src, dst, 90, 2);
    sw(src, dst, 92, 4);
    sw(src, dst, 96, 4);
    sw(src, dst, 104, 8);
    sw(src, dst, 120, 8);
    sw(src, dst, 128, 4);
    dst[132..144].copy_from_slice(&src[132..144]);
    if big {
        sw(src, dst, 144, 8);
    } else {
        sw(src, dst, 144, 4);
        sw(src, dst, 148, 4);
    }
    sw(src, dst, 152, 8);
    dst[160..176].copy_from_slice(&src[160..176]);
    dst[112..120].copy_from_slice(&lsn.to_be_bytes());
}
