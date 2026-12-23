//! The jbd2 log, replayed in memory. Nothing is written and no block content is kept: the result is a sorted map from
//! volume block to the log block that holds its newest committed copy, and every later read of the volume goes through it.
//!
//! The rules are those of a Linux mount. The log ends at the first block that does not continue the sequence; a transaction
//! without a (valid) commit block never happened. Damage inside a committed transaction is an error: the volume is not shown.
use alloc::vec::Vec;

use crate::crc::{crc32_be, crc32c};
use crate::error::{Error, Result};
use crate::fastcommit::{self, Overlay};
use crate::fs::Fs;
use crate::map::Kind;
use crate::util::*;
use crate::BlockDev;

pub const MAGIC: u32 = 0xC03B_3998;

pub(crate) const DESCRIPTOR: u32 = 1;
pub(crate) const COMMIT: u32 = 2;
const SUPER_V1: u32 = 3;
pub(crate) const SUPER_V2: u32 = 4;
pub(crate) const REVOKE: u32 = 5;

const COMPAT_CHECKSUM: u32 = 1;
pub(crate) const INC_REVOKE: u32 = 1;
pub(crate) const INC_64BIT: u32 = 2;
const INC_ASYNC: u32 = 4;
const INC_CSUM_V2: u32 = 8;
pub(crate) const INC_CSUM_V3: u32 = 0x10;
const INC_FAST_COMMIT: u32 = 0x20;

pub(crate) const TAG_ESCAPE: u32 = 1;
pub(crate) const TAG_SAME_UUID: u32 = 2;
pub(crate) const TAG_LAST: u32 = 8;

const ESCAPED: u64 = 1 << 63;
/// Most revoke records kept (16 MiB); each one stands for a freed metadata block.
const REVOKES_MAX: usize = 1 << 20;
/// Most logged blocks followed: a full journal of 4 GiB with blocks of 4 KiB. Reading such a log takes up to 72 MiB, revoke records
/// included, and 16 MiB stay. The size of the log comes from the volume, the memory must not.
const LOGGED_MAX: usize = (32 << 20) / core::mem::size_of::<Logged>();
/// Most pieces the journal file may be in (1.5 MiB).
const RUNS_MAX: usize = 1 << 16;

#[derive(Default)]
pub struct Replay {
    /// (volume block, log block on the volume | ESCAPED), sorted by the first.
    map: Vec<(u64, u64)>,
    pub transactions: u32,
    /// The last transaction has a commit block, but its checksums are wrong, and it was left out. Its blocks may be home already, and
    /// older copies of them may be in `map`: good enough to read the volume, never to write it.
    pub cut: bool,
    /// What the fast commits after the last transaction change (`fastcommit`).
    pub(crate) fast: Overlay,
}

impl Replay {
    pub fn is_empty(&self) -> bool { self.map.is_empty() }
    /// The logged volume blocks, ascending.
    pub(crate) fn homes(&self) -> impl Iterator<Item = u64> + '_ { self.map.iter().map(|e| e.0) }
    pub fn len(&self) -> usize { self.map.len() }
    /// Where the content of `blk` is, if the log has it (block, first four bytes escaped), and the next logged block from `blk` on.
    pub fn find(&self, blk: u64) -> (Option<(u64, bool)>, u64) {
        let i = self.map.partition_point(|e| e.0 < blk);
        match self.map.get(i) {
            Some(e) if e.0 == blk => (Some((e.1 & !ESCAPED, e.1 & ESCAPED != 0)), blk),
            Some(e) => (None, e.0),
            None => (None, u64::MAX),
        }
    }
}

struct Logged {
    home: u64,
    /// Log block on the volume, ESCAPED.
    at: u64,
    csum: u32,
    /// Transaction, counted from the start of the log.
    tx: u32,
}

pub(crate) struct Log<'a, D> {
    fs: &'a Fs<D>,
    /// (first log block, length, volume block)
    pub(crate) runs: Vec<(u64, u64, u64)>,
    first: u64,
    /// One past the last block of the ring.
    last: u64,
    features: u32,
    compat: u32,
    seed: u32,
}

impl<D: BlockDev> Log<'_, D> {
    fn v23(&self) -> bool { self.features & (INC_CSUM_V2 | INC_CSUM_V3) != 0 }

    fn place(&self, l: u64) -> Result<u64> {
        let i = self.runs.partition_point(|r| r.0 <= l);
        match i.checked_sub(1).and_then(|i| self.runs.get(i)) {
            Some(r) if l - r.0 < r.1 => Ok(r.2 + (l - r.0)),
            _ => Err(Error::Corrupt("log block outside the journal")),
        }
    }
    fn read(&self, l: u64, buf: &mut [u8]) -> Result<()> { self.fs.dev.read_at(self.place(l)? << self.fs.sb.block_bits, buf) }
    fn next(&self, l: u64) -> u64 { if l + 1 >= self.last { self.first } else { l + 1 } }

    /// The checksum at the end of a descriptor or revoke block.
    fn tail_ok(&self, b: &[u8]) -> Result<bool> {
        if !self.v23() {
            return Ok(true);
        }
        let t = b.len() - 4;
        Ok(crc32c(crc32c(self.seed, sub(b, 0, t)?), &[0; 4]) == be32(b, t)?)
    }

    fn commit_ok(&self, b: &[u8], sum: u32) -> Result<bool> {
        if self.v23() {
            let stored = be32(b, 16)?;
            let c = crc32c(crc32c(crc32c(self.seed, sub(b, 0, 16)?), &[0; 4]), b.get(20..).unwrap_or(&[]));
            if c == stored {
                return Ok(true);
            }
            // A power cut may leave only the first sector of the block. Behind the header are zeros, so that is all of it (as Linux).
            let mut c = crc32c(crc32c(crc32c(self.seed, sub(b, 0, 16)?), &[0; 4]), sub(b, 20, 40)?);
            for _ in 60..b.len() {
                c = crc32c(c, &[0]);
            }
            return Ok(c == stored);
        }
        if self.compat & COMPAT_CHECKSUM == 0 {
            return Ok(true);
        }
        let (ty, size, stored) = (u8_at(b, 12)?, u8_at(b, 13)?, be32(b, 16)?);
        Ok((ty == 0 && size == 0 && stored == 0) || (ty == 1 && size == 4 && stored == sum))
    }

    /// The tags of descriptor `b`: (home block, flags, checksum).
    fn tags(&self, b: &[u8], out: &mut Vec<(u64, u32, u32)>) -> Result<()> {
        let wide = self.features & INC_64BIT != 0;
        let v3 = self.features & INC_CSUM_V3 != 0;
        // two bytes of padding came with checksum version 2 and never left the format
        let size = if v3 { 16 } else { 8 + if wide { 4 } else { 0 } + if self.features & INC_CSUM_V2 != 0 { 2 } else { 0 } };
        let end = b.len() - if self.v23() { 4 } else { 0 };
        let mut o = 12;
        while o + size <= end {
            let lo = be32(b, o)? as u64;
            let (flags, hi, csum) = if v3 {
                (be32(b, o + 4)?, be32(b, o + 8)?, be32(b, o + 12)?)
            } else {
                (be16(b, o + 6)? as u32, if wide { be32(b, o + 8)? } else { 0 }, be16(b, o + 4)? as u32)
            };
            push(out, (lo | if wide { (hi as u64) << 32 } else { 0 }, flags, csum))?;
            o += size + if flags & TAG_SAME_UUID == 0 { 16 } else { 0 };
            if flags & TAG_LAST != 0 {
                break;
            }
        }
        Ok(())
    }
}

/// The journal as its superblock describes it.
pub(crate) struct Head<'a, D> {
    pub(crate) log: Log<'a, D>,
    /// The block with the journal superblock.
    pub(crate) sb: Vec<u8>,
    /// Sequence number of the first transaction in the log (or of the next one, when the log is empty).
    pub(crate) seq: u32,
    /// Its first block; 0: the log is empty.
    start: u64,
    /// Blocks at the end that are kept for fast commits.
    fc: u64,
    max: u64,
    first: u64,
}

/// Read and check the superblock and the block map of the internal journal.
pub(crate) fn head<D: BlockDev>(fs: &Fs<D>) -> Result<Head<'_, D>> {
    let bs = fs.sb.block_size();
    if fs.sb.journal_inum == 0 {
        return Err(Error::Unsupported("the external journal needs a recovery"));
    }
    let ip = fs.inode_any(fs.sb.journal_inum)?;
    if !ip.is_reg() {
        return Err(Error::Corrupt("journal inode"));
    }
    // the whole file must be allocated
    let blocks = (ip.size >> fs.sb.block_bits).min(u32::MAX as u64);
    if blocks > fs.sb.blocks_count {
        return Err(Error::Corrupt("journal size"));
    }
    let mut runs: Vec<(u64, u64, u64)> = Vec::new();
    let mut l = 0;
    while l < blocks {
        let r = fs.map(&ip, l, blocks - l)?;
        let Kind::Data(p) = r.kind else { return Err(Error::Corrupt("hole in the journal")) };
        if runs.len() >= RUNS_MAX {
            return Err(Error::Unsupported("the journal is in too many pieces"));
        }
        push(&mut runs, (l, r.len, p))?;
        l += r.len;
    }

    let mut log = Log { fs, runs, first: 1, last: blocks, features: 0, compat: 0, seed: 0 };
    let mut b = zeroed(bs)?;
    log.read(0, &mut b)?;
    let version = be32(&b, 4)?;
    if be32(&b, 0)? != MAGIC || !matches!(version, SUPER_V1 | SUPER_V2) || be32(&b, 12)? as usize != bs {
        return Err(Error::Corrupt("journal superblock"));
    }
    if version == SUPER_V2 {
        log.compat = be32(&b, 0x24)?;
        log.features = be32(&b, 0x28)?;
        let known = INC_REVOKE | INC_64BIT | INC_ASYNC | INC_CSUM_V2 | INC_CSUM_V3 | INC_FAST_COMMIT;
        if log.features & !known != 0 {
            return Err(Error::Unsupported("journal features"));
        }
        if log.features & INC_CSUM_V2 != 0 && log.features & INC_CSUM_V3 != 0 {
            return Err(Error::Corrupt("journal superblock: two checksum versions"));
        }
        log.seed = crc32c(!0, sub(&b, 0x30, 16)?);
        if log.v23() {
            if u8_at(&b, 0x50)? != 4 {
                return Err(Error::Unsupported("journal checksum type"));
            }
            let c = crc32c(crc32c(crc32c(!0, sub(&b, 0, 0xFC)?), &[0; 4]), sub(&b, 0x100, 0x300)?);
            if c != be32(&b, 0xFC)? {
                return Err(Error::BadCrc("journal superblock"));
            }
        }
    }
    let (max, first, seq0, start) = (be32(&b, 0x10)? as u64, be32(&b, 0x14)? as u64, be32(&b, 0x18)?, be32(&b, 0x1C)? as u64);
    let fc = if log.features & INC_FAST_COMMIT != 0 { match be32(&b, 0x54)? { 0 => 256, n => n as u64 } } else { 0 };
    if max > blocks || first == 0 || first + fc + 2 > max {
        return Err(Error::Corrupt("journal superblock: geometry"));
    }
    Ok(Head { log, sb: b, seq: seq0, start, fc, max, first })
}

/// Build the replay map of a volume whose superblock says that the log must be recovered. Also returns the fast commits that count, which
/// the caller lays over the volume once the map is in use.
pub(crate) fn recover<D: BlockDev>(fs: &Fs<D>) -> Result<(Replay, Vec<u8>)> {
    let Head { mut log, seq: seq0, start, fc, max, first, .. } = head(fs)?;
    if start == 0 {
        return Ok(Default::default()); // the log is empty
    }
    (log.first, log.last) = (first, max - fc);
    if start < log.first || start >= log.last {
        return Err(Error::Corrupt("journal superblock: start"));
    }
    let r = walk(&log, seq0, start)?;
    // Fast commits of the transaction after the last full one describe changes (new names, new extents) instead of blocks. Their area
    // begins one block after the end of the ring (Linux: `j_fc_first = j_last + 1`); the block between is not used.
    let from = log.last + 1;
    let area = if fc == 0 { 0 } else { max.saturating_sub(from) };
    let tid = seq0.wrapping_add(r.transactions);
    let fast = fastcommit::scan(|i, b| log.read(from + i, b), area, fs.sb.block_size(), fs.sb.inode_size as usize, tid)?;
    Ok((r, fast))
}

/// Follow the log from block `start`, transaction `seq0`.
fn walk<D: BlockDev>(log: &Log<'_, D>, seq0: u32, start: u64) -> Result<Replay> {
    let fs = log.fs;
    let mut b = zeroed(fs.sb.block_size())?;
    let mut all: Vec<Logged> = Vec::new();
    let mut revoked: Vec<(u64, u32)> = Vec::new(); // (block, transaction)
    let mut tags = Vec::new();
    let (mut tx, mut pos) = (0u32, start);
    // what the current transaction added so far
    let (mut keep, mut keep_rev) = (0, 0);
    let (mut sum, mut damaged) = (!0u32, false);
    let (mut last_time, mut cut) = (0u64, false);
    let mut left = log.last - log.first; // the ring holds no more blocks than this
    let max_home = fs.dev.len_bytes() >> fs.sb.block_bits;
    while left > 0 {
        log.read(pos, &mut b)?;
        if be32(&b, 0)? != MAGIC || be32(&b, 8)? != seq0.wrapping_add(tx) {
            break;
        }
        left -= 1;
        pos = log.next(pos);
        match be32(&b, 4)? {
            DESCRIPTOR => {
                damaged |= !log.tail_ok(&b)?;
                tags.clear();
                log.tags(&b, &mut tags)?;
                let old = !log.v23() && log.compat & COMPAT_CHECKSUM != 0;
                if old {
                    sum = crc32_be(sum, &b);
                }
                for (home, flags, csum) in tags.iter().copied() {
                    if left == 0 {
                        break;
                    }
                    left -= 1;
                    if old {
                        log.read(pos, &mut b)?;
                        sum = crc32_be(sum, &b);
                    }
                    let esc = if flags & TAG_ESCAPE != 0 { ESCAPED } else { 0 };
                    if all.len() >= LOGGED_MAX {
                        return Err(Error::Unsupported("too many blocks in the log"));
                    }
                    push(&mut all, Logged { home, at: log.place(pos)? | esc, csum, tx })?;
                    pos = log.next(pos);
                }
            }
            REVOKE => {
                damaged |= !log.tail_ok(&b)?;
                let size = if log.features & INC_64BIT != 0 { 8 } else { 4 };
                let used = be32(&b, 12)? as usize;
                if used > b.len() - if log.v23() { 4 } else { 0 } {
                    damaged = true;
                    continue;
                }
                for r in b.get(16..used).unwrap_or(&[]).chunks_exact(size) {
                    let blk = r.iter().fold(0u64, |a, x| a << 8 | *x as u64);
                    if revoked.len() >= REVOKES_MAX {
                        return Err(Error::Unsupported("too many revoke records in the log"));
                    }
                    push(&mut revoked, (blk, tx))?;
                }
            }
            COMMIT => {
                let time = (be32(&b, 0x30)? as u64) << 32 | be32(&b, 0x34)? as u64;
                let ok = log.commit_ok(&b, sum)?;
                // An older time: the rest of an older round of the ring, and the log ended before it (as Linux decides it).
                let old = time < last_time;
                if damaged && ok && !old {
                    return Err(Error::BadCrc("log descriptor of a committed transaction"));
                }
                if damaged || !ok {
                    cut = !old;
                    break;
                }
                if all[keep..].iter().any(|e| e.home >= max_home) {
                    return Err(Error::Corrupt("the log names a block outside the device"));
                }
                last_time = time;
                tx += 1;
                (keep, keep_rev) = (all.len(), revoked.len());
                sum = !0;
            }
            _ => break,
        }
    }
    all.truncate(keep);
    revoked.truncate(keep_rev);

    // The newest copy of every block counts, unless the block was revoked in that transaction or a later one.
    revoked.sort_unstable_by_key(|r| (r.0, core::cmp::Reverse(r.1)));
    revoked.dedup_by_key(|r| r.0);
    // later copies of one transaction come later in the log, and the sort keeps their order
    let mut order: Vec<u32> = Vec::new();
    order.try_reserve_exact(all.len()).map_err(|_| Error::NoMem)?;
    order.extend(0..all.len() as u32);
    order.sort_unstable_by_key(|i| (all.get(*i as usize).map_or(0, |e| e.home), *i));
    let mut live: Vec<u32> = Vec::new();
    live.try_reserve_exact(order.len()).map_err(|_| Error::NoMem)?;
    for (n, i) in order.iter().enumerate() {
        let Some(e) = all.get(*i as usize) else { continue };
        if order.get(n + 1).and_then(|j| all.get(*j as usize)).is_some_and(|x| x.home == e.home) {
            continue;
        }
        let dead = revoked.binary_search_by_key(&e.home, |r| r.0).ok().and_then(|k| revoked.get(k)).is_some_and(|r| r.1 >= e.tx);
        if !dead {
            live.push(*i);
        }
    }
    let mut map: Vec<(u64, u64)> = Vec::new();
    map.try_reserve_exact(live.len()).map_err(|_| Error::NoMem)?;
    map.extend(live.iter().filter_map(|i| all.get(*i as usize)).map(|e| (e.home, e.at)));
    if log.v23() {
        live.sort_unstable(); // the order of the log
        verify(log, &all, &live, seq0)?;
    }
    Ok(Replay { map, transactions: tx, cut, fast: Overlay::default() })
}

/// Check the content of the log blocks that will be used, reading neighbours together.
fn verify<D: BlockDev>(log: &Log<'_, D>, all: &[Logged], live: &[u32], seq0: u32) -> Result<()> {
    let bits = log.fs.sb.block_bits;
    let bs = log.fs.sb.block_size();
    let batch = ((256 << 10) / bs).max(1);
    let mut buf = zeroed(batch * bs)?;
    let mut i = 0;
    while i < live.len() {
        let get = |k: usize| live.get(k).and_then(|j| all.get(*j as usize));
        let Some(first) = get(i) else { break };
        let base = first.at & !ESCAPED;
        let mut n = 1;
        while n < batch && get(i + n).is_some_and(|e| e.at & !ESCAPED == base + n as u64) {
            n += 1;
        }
        let part = buf.get_mut(..n * bs).ok_or(Error::NoMem)?;
        log.fs.dev.read_at(base << bits, part)?;
        for (k, c) in part.chunks_exact(bs).enumerate() {
            let Some(e) = get(i + k) else { break };
            let sum = crc32c(crc32c(log.seed, &seq0.wrapping_add(e.tx).to_be_bytes()), c);
            let ok = if log.features & INC_CSUM_V3 != 0 { sum == e.csum } else { sum & 0xffff == e.csum };
            if !ok {
                return Err(Error::BadCrc("log block of a committed transaction"));
            }
        }
        i += n;
    }
    Ok(())
}
