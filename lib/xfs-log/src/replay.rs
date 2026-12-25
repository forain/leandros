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
use alloc::collections::{BTreeMap, VecDeque};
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

/// Bounds on what one recovery may allocate and do. A log is untrusted input: a hostile one is
/// refused with `LimitExceeded` instead of exhausting the heap or spinning in the mount path.
#[derive(Debug, Clone, Copy)]
pub struct Limits {
    /// Bytes held by transactions that are still open while the log streams by.
    pub txn_bytes: usize,
    /// Bytes held by the replay itself: overlay sectors, cancel table, pending intents.
    pub replay_bytes: usize,
    /// Work units (sectors or items touched) the replay may perform.
    pub work: u64,
}
impl Limits {
    /// Bounds sized from the memory the host has free (bytes): a quarter of it for the replay, a
    /// sixteenth for open transactions, never above the defaults (1 GiB / 256 MiB) and never below
    /// a floor (32 MiB / 8 MiB) that still holds the metadata of any log Linux writes for a
    /// filesystem of that scale. A log needing more is refused (mount EUCLEAN), not an OOM.
    pub fn for_free_memory(free_bytes: usize) -> Limits {
        let d = Limits::default();
        Limits {
            txn_bytes: (free_bytes / 16).clamp(8 << 20, d.txn_bytes),
            replay_bytes: (free_bytes / 4).clamp(32 << 20, d.replay_bytes),
            work: d.work,
        }
    }
}
impl Default for Limits {
    fn default() -> Limits {
        Limits { txn_bytes: 256 << 20, replay_bytes: 1 << 30, work: 1 << 27 }
    }
}

/// Heap cost charged per overlay sector (the 512 bytes, the Box and the map node).
const SECTOR_COST: usize = 640;
/// Heap cost charged per distinct cancel record.
const CANCEL_COST: usize = 96;
/// Heap cost charged per pending intent besides its regions.
const PENDING_COST: usize = 160;

/// Open buffer cancellations: (blkno, len) -> count, ordered by blkno so a covering lookup is a
/// bounded range query (a buffer is at most MAX_BUF_BB blocks long).
#[derive(Default)]
struct CancelTab {
    m: BTreeMap<u64, BTreeMap<u32, u32>>,
}
impl CancelTab {
    fn add(&mut self, b: u64, l: u32) -> bool {
        let c = self.m.entry(b).or_default().entry(l).or_insert(0);
        *c += 1;
        *c == 1
    }
    fn close(&mut self, b: u64, l: u32) {
        if let Some(inner) = self.m.get_mut(&b) {
            if let Some(c) = inner.get_mut(&l) {
                *c -= 1;
                if *c == 0 {
                    inner.remove(&l);
                }
            }
            if inner.is_empty() {
                self.m.remove(&b);
            }
        }
    }
    fn exact(&self, b: u64, l: u32) -> bool {
        self.m.get(&b).map_or(false, |i| i.contains_key(&l))
    }
    /// Some open cancel covers sector `sec`.
    fn covers(&self, sec: u64) -> bool {
        let lo = sec.saturating_sub(MAX_BUF_BB as u64 - 1);
        self.m.range(lo..=sec).any(|(b, i)| i.keys().next_back().map_or(false, |l| sec - *b < *l as u64))
    }
    /// Some open cancel covers a sector in [start, start+n).
    fn covers_any(&self, start: u64, n: u64) -> bool {
        self.covers(start) || self.m.range(start.saturating_add(1)..start.saturating_add(n)).next().is_some()
    }
    fn is_empty(&self) -> bool {
        self.m.is_empty()
    }
}

/// Intents without a done item yet, in log order, with O(log n) matching.
#[derive(Default)]
struct PendingSet {
    seq: u64,
    by_seq: BTreeMap<u64, Pending>,
    idx: BTreeMap<(u16, u64), VecDeque<u64>>,
}
impl PendingSet {
    fn add(&mut self, p: Pending) {
        let s = self.seq;
        self.seq += 1;
        self.idx.entry((p.ty, p.id)).or_default().push_back(s);
        self.by_seq.insert(s, p);
    }
    /// Remove the oldest pending intent of this type and id; returns the bytes it held.
    fn done(&mut self, ty: u16, id: u64) -> usize {
        let Some(q) = self.idx.get_mut(&(ty, id)) else { return 0 };
        let s = q.pop_front();
        if q.is_empty() {
            self.idx.remove(&(ty, id));
        }
        s.and_then(|s| self.by_seq.remove(&s)).map_or(0, |p| pending_cost(&p))
    }
}
fn pending_cost(p: &Pending) -> usize {
    PENDING_COST + p.regions.iter().map(|r| r.len() + 48).sum::<usize>()
}

struct Ctx<'a, D: BlockDev> {
    dev: &'a D,
    sb: &'a Superblock,
    lim: Limits,
    /// Sectors of the data device (log items outside it are refused).
    dev_sectors: u64,
    ov: BTreeMap<u64, Box<[u8; BB]>>,
    cancel: CancelTab,
    pend: PendingSet,
    /// Bytes charged against `lim.replay_bytes`.
    mem: usize,
    work: u64,
    stats: Stats,
}

/// Replay the log of `dev` (a whole XFS image or device, read only) in memory.
pub fn recover<D: BlockDev>(dev: &D, sb: &Superblock) -> Result<Recovered> {
    recover_with(dev, sb, &Limits::default())
}

/// `recover` with explicit bounds. The log is streamed twice (pass 1 collects buffer cancels,
/// pass 2 replays): only the open transactions, the overlay and the pending intents are held,
/// never the whole log.
pub fn recover_with<D: BlockDev>(dev: &D, sb: &Superblock, lim: &Limits) -> Result<Recovered> {
    let log = Log::new(dev, sb)?;
    let loc = log.locate()?;
    let bpb = (sb.blocksize / BB as u32) as u64;
    let mut ctx = Ctx {
        dev,
        sb,
        lim: *lim,
        dev_sectors: sb.dblocks.saturating_mul(bpb),
        ov: BTreeMap::new(),
        cancel: CancelTab::default(),
        pend: PendingSet::default(),
        mem: 0,
        work: 0,
        stats: Stats::default(),
    };
    if !loc.is_clean() {
        // Pass 1: remember cancelled buffers.
        let mut asm = TransAsm::new(lim.txn_bytes);
        let (mut nrec, mut next, mut ntrans) = (0u32, 0u32, 0u32);
        log.for_each_record(&loc, |r| {
            nrec = nrec.saturating_add(1);
            if r.hdr.hdr_bb() > 1 {
                next = next.saturating_add(1);
            }
            asm.feed(&r, |t| {
                ntrans = ntrans.saturating_add(1);
                for it in parse_items(&t.regions)? {
                    if let Item::Buf(b) = it {
                        if b.flags & BLF_CANCEL != 0 {
                            ctx.cancel_add(b.blkno, b.len)?;
                        }
                    }
                }
                Ok(())
            })
        })?;
        ctx.stats.records = nrec;
        ctx.stats.ext_records = next;
        ctx.stats.transactions = ntrans;
        // Pass 2.
        let mut asm = TransAsm::new(lim.txn_bytes);
        log.for_each_record(&loc, |r| asm.feed(&r, |t| ctx.apply(&t)))?;
    }
    let pending: Vec<Pending> = core::mem::take(&mut ctx.pend.by_seq).into_values().collect();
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
    if b.len() < 16 {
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
        // an inode cluster: bytes 8..10 are the high half of the first inode's uid, which can hold
        // the number of a directory or attribute block magic
        _ if be16(b, 0) == DINODE_MAGIC => return None,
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

/// Where a recognised self-describing block says what it is: the offsets of its own block address (`None`: an AG
/// header or the superblock, which hold no address) and of the filesystem's uuid. `meta_uuid`: the
/// volume has the META_UUID feature (the superblock then carries the metadata uuid in a field of its own).
pub(crate) fn id_offs(b: &[u8], meta_uuid: bool) -> Option<(Option<usize>, usize)> {
    lsn_off(b)?;
    Some(match be32(b, 0) {
        SB_MAGIC => (None, if meta_uuid { 248 } else { 32 }),
        AGF_MAGIC => (None, 64),
        AGI_MAGIC => (None, 296),
        AGFL_MAGIC => (None, 8),
        MAGIC_BNOBT | MAGIC_CNTBT | MAGIC_INOBT | MAGIC_FINOBT | MAGIC_RMAPBT | MAGIC_REFCBT => (Some(16), 32),
        MAGIC_BMBT => (Some(24), 40),
        DIR3_BLOCK_MAGIC | DIR3_DATA_MAGIC | DIR3_FREE_MAGIC => (Some(8), 24),
        ATTR_RMT_MAGIC | SYMLINK_RMT_MAGIC => (Some(40), 16),
        _ => (Some(16), 32),
    })
}

/// The LSN of the block read from `daddr`, when it really is metadata of this filesystem at this place. A freed
/// block can hold old file data (an image of another XFS volume, or a copy of this one's metadata) that
/// has a known magic: its LSN field says nothing about the change to replay, and trusting it would drop the change.
/// The address is checked as well as the uuid: a block that names another place was not written here by the log. (Stricter than
/// Linux's recovery, which asks for less; a change that is applied although it was home already does no harm.)
fn own_lsn(sb: &Superblock, daddr: u64, b: &[u8]) -> Option<u64> {
    let meta_uuid = sb.features_incompat & xfs_core::feature::INCOMPAT_META_UUID != 0;
    let (bo, uo) = id_offs(b, meta_uuid)?;
    if b.get(uo..uo + 16)? != &sb.block_uuid()[..] || bo.is_some_and(|o| be64(b, o) != daddr) {
        return None;
    }
    block_lsn(b)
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
        _ if be16(b, 0) == DINODE_MAGIC => return None, // see lsn_off
        _ => match be16(b, 8) {
            DA3_NODE_MAGIC | DIR3_LEAF1_MAGIC | DIR3_LEAFN_MAGIC | ATTR3_LEAF_MAGIC => 12,
            _ => return None,
        },
    })
}

impl<'a, D: BlockDev> Ctx<'a, D> {
    fn charge_mem(&mut self, n: usize) -> Result<()> {
        self.mem = self.mem.saturating_add(n);
        if self.mem > self.lim.replay_bytes {
            return Err(LogError::LimitExceeded("replay memory"));
        }
        Ok(())
    }
    fn charge_work(&mut self, n: u64) -> Result<()> {
        self.work = self.work.saturating_add(n);
        if self.work > self.lim.work {
            return Err(LogError::LimitExceeded("replay work"));
        }
        Ok(())
    }
    /// The block range [daddr, daddr + nbb) lies inside the data device.
    fn in_dev(&self, daddr: u64, nbb: u64) -> bool {
        daddr.checked_add(nbb).map_or(false, |e| e <= self.dev_sectors)
    }

    fn read(&self, daddr: u64, nbb: u32) -> Result<Vec<u8>> {
        if !self.in_dev(daddr, nbb as u64) {
            return Err(LogError::Corrupt("buffer beyond the device"));
        }
        let mut v = Vec::new();
        v.try_reserve_exact(nbb as usize * BB).map_err(|_| LogError::NoMemory)?;
        v.resize(nbb as usize * BB, 0);
        self.dev.read(daddr, &mut v)?;
        for (i, c) in v.chunks_mut(BB).enumerate() {
            if let Some(s) = self.ov.get(&(daddr + i as u64)) {
                c.copy_from_slice(&s[..]);
            }
        }
        Ok(v)
    }
    fn write(&mut self, daddr: u64, data: &[u8]) -> Result<()> {
        for (i, c) in data.chunks(BB).enumerate() {
            let k = daddr + i as u64;
            if let Some(s) = self.ov.get_mut(&k) {
                s.fill(0);
                s[..c.len()].copy_from_slice(c);
                continue;
            }
            self.charge_mem(SECTOR_COST)?;
            let mut s = Box::new([0u8; BB]);
            s[..c.len()].copy_from_slice(c);
            self.ov.insert(k, s);
        }
        Ok(())
    }

    fn cancel_add(&mut self, blkno: u64, len: u32) -> Result<()> {
        self.charge_work(1)?;
        if self.cancel.add(blkno, len) {
            self.charge_mem(CANCEL_COST)?;
        }
        Ok(())
    }

    /// True when a still-open cancel record covers this buffer (replay of it must be skipped).
    fn cancelled(&self, blkno: u64, len: u32) -> bool {
        self.cancel.exact(blkno, len)
    }

    /// True when any open cancel record covers sector `sec`. Inode items and inode chunk creation
    /// are cancelled per inode cluster buffer, whose size differs from the item's own buffer, so
    /// those two check sector coverage rather than an exact (blkno, len) match. derived: logs
    /// show 32-block cancels for the two clusters of a chunk whose ICREATE spans 64 blocks.
    fn sector_cancelled(&self, sec: u64) -> bool {
        self.cancel.covers(sec)
    }

    /// Replay one committed transaction (pass 2).
    fn apply(&mut self, t: &Trans) -> Result<()> {
        let items = parse_items(&t.regions)?;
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
        self.stats.items = self.stats.items.saturating_add(items.len() as u32);
        for i in &items {
            let c = self.stats.types.entry(i.ty()).or_insert(0);
            *c = c.saturating_add(1);
        }
        for it in order {
            match it {
                Item::Buf(b) => self.replay_buf(b, lsn)?,
                Item::Inode(i) => self.replay_inode(i, lsn)?,
                Item::Icreate(c) => self.replay_icreate(c, lsn)?,
                Item::Intent { ty, id, regions } => {
                    self.charge_work(1)?;
                    let p = Pending { ty: *ty, id: *id, tid: t.tid, lsn, regions: regions.clone() };
                    self.charge_mem(pending_cost(&p))?;
                    self.pend.add(p);
                }
                Item::Done { ty, id } => {
                    self.charge_work(1)?;
                    // each done item type is its intent's type + 1
                    let freed = self.pend.done(ty.wrapping_sub(1), *id);
                    self.mem = self.mem.saturating_sub(freed);
                }
            }
        }
        Ok(())
    }

    fn replay_buf(&mut self, b: &BufItem, lsn: u64) -> Result<()> {
        self.stats.bufs += 1;
        self.charge_work(1 + b.len as u64)?;
        if b.flags & BLF_CANCEL != 0 {
            // Reaching the cancel record in pass 2 closes one cancellation.
            self.cancel.close(b.blkno, b.len);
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
            if let Some(bl) = own_lsn(self.sb, b.blkno, &buf) {
                // derived: a block whose LSN field is all ones (remote attribute value blocks are
                // written outside the log and carry no LSN) never wins the comparison: Linux replays
                // over it (xd2-1: a leaf block replayed over a stale remote-value block).
                // An equal one does not win either: two small checkpoints that begin in the same record have the same LSN, and
                // the block may carry it from the first of them. Both are in the log, so replaying them in order is right.
                if bl != u64::MAX && bl > lsn {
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
                if off.checked_add(d.len()).map_or(true, |e| e > buf.len()) {
                    return Err(LogError::Corrupt("buf region beyond buffer"));
                }
                buf[*off..*off + d.len()].copy_from_slice(d);
            }
        }
        self.finish_buf(&mut buf, b.flags & BLF_INODE_BUF != 0, lsn);
        self.write(b.blkno, &buf)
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
        let _ = lsn;
        self.stats.icreates += 1;
        let sb = self.sb;
        // Every field comes from the log: validate against the superblock geometry in u64 (a
        // u32 product wraps) before anything is sized from it.
        let isz64 = sb.inodesize as u64;
        let bytes = c.length as u64 * sb.blocksize as u64;
        if c.isize as u64 != isz64
            || c.count == 0
            || c.count > 64
            || c.length == 0
            || c.count as u64 * isz64 != bytes
            || c.ag >= sb.agcount
            || c.agbno as u64 + c.length as u64 > sb.agblocks as u64
        {
            return Err(LogError::Corrupt("icreate geometry"));
        }
        let bpb = sb.blocksize / BB as u32;
        let daddr = sb.agb_daddr(c.ag, c.agbno);
        let nbb = c.length * bpb;
        self.charge_work(nbb as u64)?;
        let agino0 = (c.agbno as u64)
            .checked_mul(sb.inopblock as u64)
            .filter(|v| v + c.count as u64 <= u32::MAX as u64)
            .ok_or(LogError::Corrupt("icreate inode number"))? as u32;
        let mut buf = self.read(daddr, nbb)?;
        let any_cancel = !self.cancel.is_empty() && self.cancel.covers_any(daddr, nbb as u64);
        let orig = if any_cancel { Some(buf.clone()) } else { None };
        let isz = c.isize as usize;
        // No LSN guard: an ICREATE at or after the tail is followed in the log by every later
        // change of its inodes, and a torn home write of the cluster may carry newer inodes next
        // to uninitialised ones (found by the inode crash matrix; Linux re-initialises as well).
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
        if let Some(orig) = orig {
            for i in 0..nbb as usize {
                if self.sector_cancelled(daddr + i as u64) {
                    buf[i * BB..(i + 1) * BB].copy_from_slice(&orig[i * BB..(i + 1) * BB]);
                }
            }
        }
        self.write(daddr, &buf)
    }

    fn replay_inode(&mut self, it: &InodeItem, lsn: u64) -> Result<()> {
        self.stats.inodes += 1;
        if it.fields & (ILOG_DOWNER | ILOG_AOWNER) != 0 {
            return Err(LogError::Unsupported("inode fork owner change"));
        }
        let sb = self.sb;
        let isz = sb.inodesize as usize;
        if isz < DINODE_CORE_SIZE + 16 {
            return Err(LogError::Corrupt("inode size"));
        }
        // ilf_len is the inode cluster buffer in basic blocks: bounded by the largest buffer and
        // it must hold the inode at ilf_boffset.
        if it.len == 0 || it.len > MAX_BUF_BB || (it.boff as u64) + isz as u64 > it.len as u64 * BB as u64 {
            return Err(LogError::Corrupt("inode buffer length"));
        }
        self.charge_work(1 + it.len as u64)?;
        if self.sector_cancelled(it.blkno.saturating_add((it.boff as u64) / BB as u64)) {
            return Ok(());
        }
        let mut buf = self.read(it.blkno, it.len)?;
        let off = it.boff as usize;
        let own = {
            let d = &buf[off..off + isz];
            if be16(d, 0) != DINODE_MAGIC {
                return Err(LogError::Corrupt("inode magic on disk"));
            }
            // an inode of another volume or another place (old file data) has no say, as in `own_lsn`
            let own = d[4] == 3 && be64(d, 152) == it.ino && d[160..176] == sb.block_uuid()[..];
            // (equal: as for buffers, the next checkpoint of the same record)
            if own && be64(d, 112) > lsn {
                self.stats.inodes_skipped_lsn += 1;
                return Ok(());
            }
            own
        };
        let mut ri = it.regions.iter();
        let dip = &mut buf[off..off + isz];
        if it.fields & ILOG_CORE != 0 {
            let core = ri.next().ok_or(LogError::Corrupt("inode core region"))?;
            if core.len() != DINODE_CORE_SIZE {
                return Err(LogError::Unsupported("inode core size (only v3 inodes)"));
            }
            // derived: the link of the unlinked list (96) travels only in the logged cluster buffer. Linux writes "none" into every
            // item, also for an inode in the middle of a list: taken from there, those behind it would be lost.
            let next: [u8; 4] = [dip[96], dip[97], dip[98], dip[99]];
            log_core_to_disk(core, &mut dip[..DINODE_CORE_SIZE], lsn);
            if own {
                dip[96..100].copy_from_slice(&next);
            }
        }
        // forkoff comes from the (logged or on-disk) core: the attribute fork starts there, so it
        // must lie inside the inode, or every fork copy below would run off the buffer.
        let forkoff = dip[82] as usize;
        let dfork_end = if forkoff != 0 { DINODE_CORE_SIZE + forkoff * 8 } else { isz };
        if dfork_end > isz {
            return Err(LogError::Corrupt("data fork offset"));
        }
        if it.fields & (ILOG_DDATA | ILOG_DEXT | ILOG_DBROOT) != 0 {
            let r = ri.next().ok_or(LogError::Corrupt("data fork region"))?;
            if it.fields & ILOG_DBROOT == 0 && DINODE_CORE_SIZE + r.len() > dfork_end {
                return Err(LogError::Corrupt("data fork too big"));
            }
            if it.fields & ILOG_DBROOT != 0 {
                bmbt_root_to_disk(r, &mut dip[DINODE_CORE_SIZE..dfork_end])?;
            } else {
                dip[DINODE_CORE_SIZE..DINODE_CORE_SIZE + r.len()].copy_from_slice(r);
            }
        } else if it.fields & ILOG_DEV != 0 {
            if DINODE_CORE_SIZE + 4 > dfork_end {
                return Err(LogError::Corrupt("device number area"));
            }
            let dev = rd32(&it.rdev_or_uuid, 0);
            dip[DINODE_CORE_SIZE..DINODE_CORE_SIZE + 4].copy_from_slice(&dev.to_be_bytes());
        } else if it.fields & ILOG_UUID != 0 {
            if DINODE_CORE_SIZE + 16 > dfork_end {
                return Err(LogError::Corrupt("uuid area"));
            }
            dip[DINODE_CORE_SIZE..DINODE_CORE_SIZE + 16].copy_from_slice(&it.rdev_or_uuid);
        }
        if it.fields & (ILOG_ADATA | ILOG_AEXT | ILOG_ABROOT) != 0 {
            let r = ri.next().ok_or(LogError::Corrupt("attr fork region"))?;
            if forkoff == 0 {
                return Err(LogError::Corrupt("attr fork logged without forkoff"));
            }
            let s = dfork_end;
            if it.fields & ILOG_ABROOT != 0 {
                bmbt_root_to_disk(r, &mut dip[s..isz])?;
            } else {
                if s + r.len() > isz {
                    return Err(LogError::Corrupt("attr fork too big"));
                }
                dip[s..s + r.len()].copy_from_slice(r);
            }
        }
        update_cksum(dip, DINODE_CRC_OFF);
        self.write(it.blkno, &buf)
    }
}

/// Convert a logged in-core bmap btree root (72 byte long header, then the keys, then the
/// pointers, spaced for the logged region's own record capacity) into the inode fork's root
/// layout (4 byte header, keys, pointers spaced for the fork's record capacity). `fk` is the whole
/// fork area. Used for the data fork and for the attribute fork alike.
fn bmbt_root_to_disk(r: &[u8], fk: &mut [u8]) -> Result<()> {
    if r.len() < 72 || fk.len() < 4 {
        return Err(LogError::Corrupt("bmbt root region"));
    }
    let nr = u16::from_be_bytes([r[6], r[7]]) as usize;
    let maxr_disk = (fk.len() - 4) / 16;
    let maxr_log = (r.len() - 72) / 16;
    if nr > maxr_disk || nr > maxr_log {
        return Err(LogError::Corrupt("bmbt root record count"));
    }
    // only the header, the `nr` keys and the `nr` pointers are written: the rest of the fork keeps what the disk had, as Linux's
    // xfs_bmbt_to_bmdr does (a byte comparison with its replay, tests/xfs/logcmp.sh, sees no difference).
    fk[0..4].copy_from_slice(&r[4..8]);
    fk[4..4 + nr * 8].copy_from_slice(&r[72..72 + nr * 8]);
    let (pd, pl) = (4 + maxr_disk * 8, 72 + maxr_log * 8);
    fk[pd..pd + nr * 8].copy_from_slice(&r[pl..pl + nr * 8]);
    Ok(())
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

#[cfg(test)]
mod root_tests {
    use super::bmbt_root_to_disk;

    /// A logged root with one record (72 byte header, room for 2 records) into a fork of 4 + 11 * 16 bytes that holds old bytes in
    /// its unused key and pointer slots: they stay (Linux does not clear them), the record and its pointer move to the fork's layout.
    #[test]
    fn root_keeps_unused_slots() {
        let mut r = [0u8; 72 + 2 * 16];
        r[4..8].copy_from_slice(&[0, 1, 0, 1]); // level 1, numrecs 1
        r[72..80].copy_from_slice(&7u64.to_be_bytes()); // key 1
        r[72 + 2 * 8..72 + 3 * 8].copy_from_slice(&9u64.to_be_bytes()); // pointer 1
        let mut fk = [0xAAu8; 4 + 11 * 16];
        bmbt_root_to_disk(&r, &mut fk).unwrap();
        assert_eq!(&fk[0..4], &[0, 1, 0, 1]);
        assert_eq!(&fk[4..12], &7u64.to_be_bytes());
        let pd = 4 + 11 * 8;
        assert_eq!(&fk[pd..pd + 8], &9u64.to_be_bytes());
        assert!(fk[12..pd].iter().all(|&b| b == 0xAA), "unused keys cleared");
        assert!(fk[pd + 8..].iter().all(|&b| b == 0xAA), "unused pointers cleared");
    }
}
