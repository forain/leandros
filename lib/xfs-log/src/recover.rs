//! Recovery of a dirty log to the disk, for a read-write mount. Any cut leaves a volume that the next recovery (this one or
//! Linux's) brings to the same state, because the old log stays valid until one record replaces it:
//!
//! 1. [`plan`] replays the log in memory, reads the intents without a done item, and runs the read-write gate on the result.
//!    Nothing is written; whatever cannot be recovered here is refused here.
//! 2. The replayed sectors go home, with the superblock's counters as the AG headers add up (they are not logged while mounted,
//!    and count after a clean end), then a cache flush. A replay after a cut writes the same sectors again.
//! 3. The log blocks behind the head are stamped as old. Records whose predecessors were lost can lie there, complete, and would
//!    pass for new ones once the head has moved up to them.
//! 4. One record ends the old log. Without open intents that is an unmount record. Else it is a checkpoint that holds nothing but
//!    those intents and is its own tail. A record counts only as a whole (CRC), so the old log and the new one never mix.
//! 5. The intents are finished in ordinary transactions, in the order they were logged, and the inodes on the unlinked lists are
//!    freed. The usual rules of the log hold from here on.
//!
//! Shared blocks (only with `Allow::reflink`): changes of reference counts are finished like the others. Blocks that lose their
//! last mapping there are freed after all other operations: the change of their reverse mapping can be one of those. Then the
//! staging extents that Linux keeps for copies under way are given back (`reflink::free_staging`).
use crate::defer::*;
use crate::rwgate::{rw_gate_recovering, Allow, Refusal};
use crate::*;
use alloc::boxed::Box;
use alloc::collections::BTreeMap;
use alloc::vec::Vec;
use xfs_core::sb::Superblock;
use xfs_core::util::be32;

/// Log blocks behind the head that can hold records of the interrupted lap: 8 records of at most 256 KiB are under way at once
/// (Linux's largest log buffers), each with its header blocks.
const STALE_BB: u64 = 8 * (512 + 16);
/// Sectors written home at once: 32 KiB, what the kernel's memory reserve serves in one piece.
const HOME_BB: usize = 64;

/// Deliberate faults for the negative controls of the tests (0: none).
static RECOVER_BREAK: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
/// The old log ends before its changes are home.
pub const RECOVER_BREAK_LOG_FIRST: u32 = 1;
/// Unfinished operations are forgotten.
pub const RECOVER_BREAK_DROP_INTENTS: u32 = 2;
pub fn set_recover_break(v: u32) {
    RECOVER_BREAK.store(v, core::sync::atomic::Ordering::Relaxed);
}

/// What [`plan`] found out about a dirty volume.
pub struct Plan {
    rec: Recovered,
    intents: Vec<Intent>,
    /// The superblock as the replay leaves it.
    pub sb: Superblock,
    allow: Allow,
}

/// What a recovery did.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Done {
    pub transactions: u32,
    pub sectors: usize,
    pub intents: usize,
    pub unlinked: u32,
    /// Staging extents given back.
    pub staging: u32,
}

/// The device with the replayed sectors laid over it.
struct Laid<'a, D> {
    dev: &'a D,
    s: &'a BTreeMap<u64, Box<[u8; BB]>>,
}
impl<D: BlockDev> BlockDev for Laid<'_, D> {
    fn read(&self, daddr: u64, buf: &mut [u8]) -> Result<()> {
        self.dev.read(daddr, buf)?;
        let end = daddr + (buf.len() as u64).div_ceil(BB as u64);
        for (d, s) in self.s.range(daddr..end) {
            let at = (d - daddr) as usize * BB;
            let n = BB.min(buf.len() - at);
            buf[at..at + n].copy_from_slice(&s[..n]);
        }
        Ok(())
    }
}

/// Look at the volume on `dev`. None: its log is clean, there is nothing to recover. Reads only.
pub fn plan<D: BlockDev>(dev: &D, lim: &Limits) -> core::result::Result<Option<Plan>, Refusal> {
    plan_with(dev, lim, Allow::default())
}

/// `plan`; a volume that `allow` names passes the gate (`rwgate::rw_gate_with`).
pub fn plan_with<D: BlockDev>(dev: &D, lim: &Limits, allow: Allow) -> core::result::Result<Option<Plan>, Refusal> {
    let bad = |rule: &'static str| move |e: LogError| Refusal::new(rule, alloc::format!("{e:?}"));
    let mut b = try_zeroed(4096).map_err(bad("superblock"))?;
    dev.read(0, &mut b).map_err(bad("superblock"))?;
    let sb = Superblock::parse(&b).map_err(|e| Refusal::new("superblock", alloc::format!("{e:?}")))?;
    if Log::new(dev, &sb).and_then(|l| l.locate()).map_err(bad("log-unreadable"))?.is_clean() {
        return Ok(None);
    }
    let rec = recover_with(dev, &sb, lim).map_err(bad("log-replay"))?;
    // (the superblock itself can be in the log)
    let sb = rw_gate_recovering(&Laid { dev, s: &rec.sectors }, allow)?;
    let mut intents = Vec::new();
    for p in &rec.pending {
        let i = Intent::parse(&sb, p, allow.reflink).map_err(bad("log-intent"))?;
        try_push(&mut intents, i).map_err(bad("log-intent"))?;
    }
    // (stable: operations of one kind stay in the order of the log)
    intents.sort_by_key(|i| i.rank());
    // they must all fit in one record, with an op header each
    if intents.iter().map(|i| i.bytes() + (1 + i.regions.len()) * OP_HDR_LEN).sum::<usize>() + 4 * OP_HDR_LEN + 16 > ICLOG_BYTES - 1024 {
        return Err(Refusal::new("log-intent", "too many unfinished operations"));
    }
    Ok(Some(Plan { rec, intents, sb, allow }))
}

impl Plan {
    /// Recover the volume. The caller owns `dev`: nobody else writes it. After an error the volume is as recoverable as before.
    pub fn run<D: LogDev>(self, mut dev: D) -> Result<(XLog<D>, Done)> {
        let Plan { mut rec, intents, sb, allow } = self;
        let mut done = Done { transactions: rec.stats.transactions, sectors: rec.sectors.len(), intents: intents.len(), unlinked: 0, staging: 0 };
        let brk = RECOVER_BREAK.load(core::sync::atomic::Ordering::Relaxed);
        let sb0 = counted_sb(&Laid { dev: &dev, s: &rec.sectors }, &sb)?;
        rec.sectors.insert(0, sb0);
        // 2.
        if brk & RECOVER_BREAK_LOG_FIRST == 0 {
            write_home(&mut dev, &rec.sectors)?;
        }
        // 3.
        stamp_stale(&mut dev, &sb, rec.head, rec.tail)?;
        // 4.
        let mut xl = XLog::open_at(dev, sb, rec.head)?;
        xl.parent = allow.parent;
        if intents.is_empty() || brk & RECOVER_BREAK_DROP_INTENTS != 0 {
            xl.end_old_log()?;
            if brk & RECOVER_BREAK_LOG_FIRST != 0 {
                write_home(&mut xl.dev, &rec.sectors)?;
            }
        } else {
            let ids = relog(&mut xl, &intents)?;
            // 5.
            let mut late = Vec::new();
            for (i, id) in intents.into_iter().zip(ids) {
                i.finish(&mut xl, id, &mut late)?;
            }
            for i in late {
                i.finish(&mut xl)?;
            }
            xl.log_force()?;
        }
        if allow.reflink {
            done.staging = crate::reflink::free_staging(&mut xl)?;
        }
        done.unlinked = crate::ops_ns::reclaim_unlinked(&mut xl)?;
        Ok((xl, done))
    }
}

/// The superblock's sector with the counters of inodes, free inodes and free blocks that the AG headers have.
fn counted_sb<D: BlockDev>(dev: &D, sb: &Superblock) -> Result<Box<[u8; BB]>> {
    let (mut n, mut b) = ([0u64; 3], [0u8; BB]);
    for ag in 0..sb.agcount {
        let base = sb.agb_daddr(ag, 0);
        dev.read(base + 1, &mut b)?;
        n[2] += be32(&b, 52) as u64 + be32(&b, 48) as u64 + be32(&b, 60) as u64;
        dev.read(base + 2, &mut b)?;
        n[0] += be32(&b, 16) as u64;
        n[1] += be32(&b, 28) as u64;
    }
    let mut s = Box::new([0u8; BB]);
    dev.read(0, &mut s[..])?;
    for (i, v) in n.iter().enumerate() {
        s[128 + 8 * i..136 + 8 * i].copy_from_slice(&v.to_be_bytes());
    }
    xfs_core::crc::update_cksum(&mut s[..], xfs_core::sb::SB_CRC_OFF);
    Ok(s)
}

/// The replayed sectors to their places, durably.
fn write_home<D: LogDev>(dev: &mut D, sectors: &BTreeMap<u64, Box<[u8; BB]>>) -> Result<()> {
    let mut buf: Vec<u8> = try_with_cap(HOME_BB * BB)?;
    let mut at = 0u64;
    for (d, s) in sectors {
        if !buf.is_empty() && (*d != at + (buf.len() / BB) as u64 || buf.len() == HOME_BB * BB) {
            dev.write(at, &buf, false, false)?;
            buf.clear();
        }
        if buf.is_empty() {
            at = *d;
        }
        buf.extend_from_slice(&s[..]);
    }
    if !buf.is_empty() {
        dev.write(at, &buf, false, false)?;
    }
    dev.flush()
}

/// Stamp the log blocks behind `head`, at most up to `tail`, with the cycle before the one that is written there next.
fn stamp_stale<D: LogDev>(dev: &mut D, sb: &Superblock, head: Pos, tail: Pos) -> Result<()> {
    let (start, n) = {
        let l = Log::new(&*dev, sb)?;
        (l.start, l.blocks as u64)
    };
    let used = if head.cycle == tail.cycle { (head.blk as u64).saturating_sub(tail.blk as u64) } else { (n - tail.blk as u64 + head.blk as u64).min(n) };
    let count = STALE_BB.min(n - used);
    let mut buf = try_zeroed(HOME_BB * BB)?;
    let mut i = 0u64;
    while i < count {
        let blk = head.blk as u64 + i;
        let (blk, cycle) = if blk < n { (blk, head.cycle.saturating_sub(1)) } else { (blk - n, head.cycle) };
        let k = (count - i).min(HOME_BB as u64).min(n - blk);
        for s in buf.chunks_exact_mut(BB).take(k as usize) {
            s[..4].copy_from_slice(&cycle.to_be_bytes());
        }
        dev.write(start + blk, &buf[..k as usize * BB], false, false)?;
        i += k;
    }
    dev.flush()
}

/// Log `intents` again, all in one record. Returns their new ids.
fn relog<D: LogDev>(xl: &mut XLog<D>, intents: &[Intent]) -> Result<Vec<u64>> {
    let mut ids = try_with_cap(intents.len())?;
    let mut tp = xl.trans_alloc(ICLOG_BYTES as u32)?;
    for i in intents {
        let id = xl.new_intent_id();
        let mut rs = try_with_cap(i.regions.len())?;
        for r in &i.regions {
            rs.push(try_bytes(r)?);
        }
        rs[0][8..16].copy_from_slice(&id.to_le_bytes());
        xl.log_raw(&mut tp, Key::Intent(id), rs)?;
        ids.push(id);
    }
    xl.trans_commit(tp)?;
    let before = xl.stats.records;
    xl.log_force()?;
    if xl.stats.records != before + 1 {
        return Err(xl.shutdown("recovery: the intents took more than one record"));
    }
    Ok(ids)
}
