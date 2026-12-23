//! A volume that takes changes: ext4 with an internal journal, every change of metadata in a transaction in the format of jbd2.
//!
//! [`RwFs`] has one owner at a time (`&mut self`). Under the reader ([`Fs`]) lies [`Over`], the device with the blocks that changed since
//! the last commit on top, so that every read sees the current state. An operation collects its blocks in `op`; when it is through they
//! join the transaction `tx`, when it fails they are dropped and it never happened. `commit` (log.rs) logs `tx`, then writes it home.
//!
//! File data does not go through the log. The caller writes it to blocks that are still marked unwritten and calls `wrote`
//! afterwards; the commit flushes the device before its commit block, so no crash shows blocks with old contents of the disk.
//!
//! A freed block is not given out again before the commit that frees it (`freed`), because after a crash it belongs to its old owner.
//!
//! After damage or a failed write of metadata the volume takes no more changes (`dead`). The log stays as it is for the next mount.
mod alloc_;
mod dirw;
mod ext;
mod inodew;
mod log;
mod ops;
mod xattrw;

use alloc::collections::BTreeMap;
use alloc::vec::Vec;

use crate::crc::crc32c;
use crate::error::{Error, Result};
use crate::fs::{read_sb, Fs, Options, ROOT_INO};
use crate::inode::{Inode, Time, S_IFREG};
use crate::journal::{self, Replay};
use crate::map::Kind;
use crate::sb::*;
use crate::util::*;
use crate::{BlockDev, BlockDevMut};

pub use ops::{New, Seg, Set};
pub use xattrw::acl_from_posix;

const COMPAT_EXT_ATTR: u32 = 0x8;
const COMPAT_DIR_INDEX: u32 = 0x20;
const COMPAT_ORPHAN_FILE: u32 = 0x1000;
const RO_LARGE_FILE: u32 = 0x2;
const RO_DIR_NLINK: u32 = 0x20;
const RO_ORPHAN_PRESENT: u32 = 0x1_0000;
/// Everything a volume may have and still be written. `COMPAT`: dir_prealloc, has_journal, ext_attr, resize_inode, dir_index, sparse_super2,
/// orphan_file.
const W_COMPAT: u32 = 0x1 | COMPAT_HAS_JOURNAL | COMPAT_EXT_ATTR | 0x10 | COMPAT_DIR_INDEX | COMPAT_SPARSE_SUPER2 | COMPAT_ORPHAN_FILE;
const W_INCOMPAT: u32 = INCOMPAT_FILETYPE | INCOMPAT_RECOVER | INCOMPAT_META_BG | INCOMPAT_EXTENTS | INCOMPAT_64BIT | INCOMPAT_FLEX_BG | INCOMPAT_CSUM_SEED;
/// sparse_super, large_file, huge_file, gdt_csum, dir_nlink, extra_isize, metadata_csum, orphan_present.
const W_RO: u32 = RO_SPARSE_SUPER | RO_LARGE_FILE | RO_HUGE_FILE | RO_GDT_CSUM | RO_DIR_NLINK | 0x40 | RO_METADATA_CSUM | RO_ORPHAN_PRESENT;

/// Superblock fields the writer changes.
const SB_FREE_LO: usize = 0x0C;
const SB_FREE_INODES: usize = 0x10;
const SB_MTIME: usize = 0x2C;
const SB_WTIME: usize = 0x30;
const SB_MNT_COUNT: usize = 0x34;
const SB_STATE: usize = 0x3A;
const SB_INCOMPAT: usize = 0x60;
const SB_LAST_ORPHAN: usize = 0xE8;
const SB_FREE_HI: usize = 0x158;

/// Most blocks of one transaction (a quarter of the ring, if that is less).
const TX_MAX: usize = 1024;

/// The device below the changed blocks.
pub struct Over<D> {
    dev: D,
    bits: u32,
    op: BTreeMap<u64, Vec<u8>>,
    tx: BTreeMap<u64, Vec<u8>>,
}

impl<D: BlockDev> Over<D> {
    fn changed(&self, blk: u64) -> Option<&Vec<u8>> { self.op.get(&blk).or_else(|| self.tx.get(&blk)) }
}
impl<D: BlockDev> BlockDev for Over<D> {
    fn len_bytes(&self) -> u64 { self.dev.len_bytes() }
    fn read_at(&self, mut off: u64, mut buf: &mut [u8]) -> Result<()> {
        if self.op.is_empty() && self.tx.is_empty() {
            return self.dev.read_at(off, buf);
        }
        while !buf.is_empty() {
            let blk = off >> self.bits;
            let into = (off & ((1 << self.bits) - 1)) as usize;
            let (n, src) = match self.changed(blk) {
                Some(b) => (((1usize << self.bits) - into).min(buf.len()), Some(b)),
                None => {
                    let next = [&self.op, &self.tx].iter().filter_map(|m| m.range(blk..).next().map(|e| *e.0)).min();
                    let room = next.map_or(u64::MAX, |x| ((x - blk) << self.bits) - into as u64);
                    (room.min(buf.len() as u64) as usize, None)
                }
            };
            let (a, rest) = buf.split_at_mut(n);
            match src {
                Some(b) => a.copy_from_slice(sub(b, into, n)?),
                None => self.dev.read_at(off, a)?,
            }
            off += n as u64;
            buf = rest;
        }
        Ok(())
    }
}

/// An inode that is in use by the caller.
struct Live {
    users: u32,
    /// The size with the data that is not on the disk yet.
    size: u64,
}

/// Where the arrays that only grow inside an operation were when it started, and the values it may change.
struct Mark {
    freed: usize,
    revoke: usize,
    gone: usize,
    free_blocks: u64,
    free_inodes: u32,
}

pub struct RwFs<D: BlockDevMut> {
    fs: Fs<Over<D>>,
    log: log::Ring,
    /// Blocks of the volume's own structures, as sorted (first, end) ranges: never given out and never freed.
    zones: Vec<(u64, u64)>,
    /// (first, length) of what the running transaction frees.
    freed: Vec<(u64, u64)>,
    /// Freed metadata blocks: older copies in the log must not come back.
    revoke: Vec<u64>,
    free_blocks: u64,
    free_inodes: u32,
    /// The orphan list, newest (its head) last, and its state before the running operation if that changed it.
    orphans: Vec<u32>,
    orphans_before: Option<Vec<u32>>,
    live: BTreeMap<u32, Live>,
    /// Freed inodes, for the caller's caches.
    gone: Vec<u32>,
    now: Time,
    gen_seed: u32,
    /// The caller may use the blocks reserved for root.
    reserve: bool,
    /// The running operation may use the last blocks of the volume.
    nofail: bool,
    /// Counts the times that freed blocks became free for others.
    free_gen: u64,
    dead: bool,
    /// The volume is marked clean, although it is open.
    resting: bool,
    recovered: u32,
}

impl<D: BlockDevMut> RwFs<D> {
    /// Open for writing: check that everything about the volume is known, replay the log home, work off the orphan list. A volume that
    /// is refused (`Unsupported`) was not written to. `now`: the current time.
    pub fn open(dev: D, now: Time) -> Result<RwFs<D>> {
        let sb = read_sb(|off, b| dev.read_at(off, b), dev.len_bytes())?;
        gate(&sb)?;
        let over = Over { dev, bits: sb.block_bits, op: BTreeMap::new(), tx: BTreeMap::new() };
        let fs = Fs::open(over, Options { kind: crate::sb::Kind::Ext4, noload: false })?;
        gate(&fs.sb)?;
        let mut raw = [0u8; SB_SIZE];
        fs.read_bytes(SB_OFFSET, &mut raw)?;
        if le16(&raw, SB_STATE)? & 3 != 1 {
            return Err(Error::Unsupported("the volume is marked as damaged (run e2fsck)"));
        }
        if fs.sb.has_ro(RO_ORPHAN_PRESENT) {
            orphan_file_empty(&fs, le32(&raw, 0x280)?)?;
        }
        let zones = alloc_::zones(&fs)?;
        let (ring, was_dirty) = log::Ring::open(&fs)?;
        // Linux: j_failed_commit, the mount fails. The commit block was written, so later copies of blocks in the log may be home.
        if fs.replay.cut {
            return Err(Error::Unsupported("the last transaction of the log is damaged (run e2fsck)"));
        }
        // `gate` refuses the feature; a journal can name it without the superblock.
        if fs.fast_commits() != 0 {
            return Err(Error::Unsupported("the log ends in fast commits (mount it on Linux once)"));
        }
        let recovered = fs.replay.transactions;
        let mut v = RwFs {
            log: ring, zones, freed: Vec::new(), revoke: Vec::new(), free_blocks: 0, free_inodes: 0, orphans: Vec::new(), orphans_before: None,
            live: BTreeMap::new(), gone: Vec::new(), now, gen_seed: crc32c(now.nsec, &now.sec.to_le_bytes()), reserve: true, nofail: false, free_gen: 0, dead: false, resting: false, recovered, fs,
        };
        // Everything that can refuse the volume is behind us, except for damage. The first writes: the log goes home.
        let homes: Vec<u64> = {
            let mut h = Vec::new();
            for b in v.fs.replay.homes() {
                if v.log.holds(b) {
                    return Err(Error::Corrupt("the log overwrites itself"));
                }
                push(&mut h, b)?;
            }
            h
        };
        for g in 0..v.fs.sb.groups {
            let d = v.desc(g)?;
            v.free_blocks += d.free_blocks as u64;
            v.free_inodes = v.free_inodes.checked_add(d.free_inodes).ok_or(Error::Corrupt("free inode count"))?;
        }
        if was_dirty {
            let mut b = zeroed(v.bs())?;
            for h in homes {
                v.fs.read_bytes(h << v.fs.sb.block_bits, &mut b)?;
                v.dev().write_at(h << v.fs.sb.block_bits, &b)?;
            }
            v.dev().flush()?;
        }
        v.fs.replay = Replay::default();
        v.log_init()?;
        // From here on a crash leaves a log that must be looked at.
        let t = now.sec as u32;
        v.direct_super(|b| {
            put32(b, SB_INCOMPAT, le32(b, SB_INCOMPAT)? | INCOMPAT_RECOVER)?;
            put32(b, SB_MTIME, t)?;
            put32(b, SB_WTIME, t)?;
            put16(b, SB_MNT_COUNT, le16(b, SB_MNT_COUNT)?.saturating_add(1))
        })?;
        v.log_start()?;
        v.work_off_orphans()?;
        Ok(v)
    }

    /// The end of the mount: delete what only its users kept, commit, mark the log as empty. No changes afterwards.
    pub fn close(&mut self) -> Result<()> {
        while let Some((ino, _)) = self.live.pop_first() {
            // (one that cannot be read stays on the orphan list for the next mount)
            if !self.dead && self.is_unlinked(ino).unwrap_or(false) {
                self.delete(ino)?;
            }
        }
        let r = self.rest();
        self.dead = true;
        r
    }

    /// Commit and leave the volume as after an unmount; the next change marks it as in use again.
    pub fn rest(&mut self) -> Result<()> {
        self.commit()?;
        if self.resting {
            return Ok(());
        }
        let r = self.log_end().and_then(|_| {
            let t = self.now.sec as u32;
            self.direct_super(|b| {
                put32(b, SB_INCOMPAT, le32(b, SB_INCOMPAT)? & !INCOMPAT_RECOVER)?;
                put32(b, SB_WTIME, t)
            })
        });
        if r.is_err() {
            self.dead = true;
        }
        self.resting = r.is_ok();
        r
    }
    fn wake(&mut self) -> Result<()> {
        self.direct_super(|b| put32(b, SB_INCOMPAT, le32(b, SB_INCOMPAT)? | INCOMPAT_RECOVER)).and_then(|_| self.log_start()).inspect_err(|_| self.dead = true)?;
        self.resting = false;
        Ok(())
    }

    fn dev(&self) -> &D { &self.fs.dev.dev }
    fn bs(&self) -> usize { self.fs.sb.block_size() }
    fn csum(&self) -> bool { self.fs.sb.metadata_csum() }

    /// The reader over the current state.
    pub fn fs(&self) -> &Fs<Over<D>> { &self.fs }
    pub fn is_dead(&self) -> bool { self.dead }
    /// Transactions the open found in the log.
    pub fn recovered(&self) -> u32 { self.recovered }
    pub fn free_gen(&self) -> u64 { self.free_gen }
    /// Changed blocks that wait for a commit.
    pub fn pending(&self) -> usize { self.fs.dev.tx.len() }
    pub fn take_gone(&mut self) -> Vec<u32> { core::mem::take(&mut self.gone) }
    /// The time for everything that follows; may the caller use the blocks reserved for root?
    pub fn set_caller(&mut self, now: Time, reserve: bool) { (self.now, self.reserve) = (now, reserve); }

    /// Stop writing. The note in the journal superblock makes the next mount (and Linux) ask for e2fsck.
    fn die(&mut self) {
        if !self.dead {
            self.dead = true;
            let _ = self.log_error();
        }
    }

    /// Run one operation: all of its changes or none. It may be started a second time, after a commit.
    fn op<T>(&mut self, mut f: impl FnMut(&mut Self) -> Result<T>) -> Result<T> {
        if self.dead {
            return Err(Error::ReadOnly);
        }
        if self.resting {
            self.wake()?;
        }
        if self.fs.dev.tx.len() >= self.log.cap / 2 || self.revoke.len() >= self.log.cap * 16 {
            self.commit()?;
        }
        let mut again = true;
        loop {
            let m = Mark { freed: self.freed.len(), revoke: self.revoke.len(), gone: self.gone.len(), free_blocks: self.free_blocks, free_inodes: self.free_inodes };
            let r = f(self);
            let e = match r {
                Ok(v) => {
                    self.join(&m);
                    return Ok(v);
                }
                Err(e) => e,
            };
            self.fs.dev.op.clear();
            self.freed.truncate(m.freed);
            self.revoke.truncate(m.revoke);
            self.gone.truncate(m.gone);
            (self.free_blocks, self.free_inodes) = (m.free_blocks, m.free_inodes);
            if let Some(o) = self.orphans_before.take() {
                self.orphans = o;
            }
            match e {
                // a commit makes room in the transaction and gives the freed blocks back
                Error::TxFull if again && !self.fs.dev.tx.is_empty() => {}
                Error::NoSpace if again && !self.freed.is_empty() => {}
                Error::TxFull => return Err(Error::NoSpace),
                Error::Corrupt(_) | Error::BadCrc(_) | Error::Io => {
                    self.die();
                    return Err(e);
                }
                e => return Err(e),
            }
            again = false;
            self.commit()?;
        }
    }

    fn join(&mut self, m: &Mark) {
        self.orphans_before = None;
        let o = &mut self.fs.dev;
        while let Some((k, v)) = o.op.pop_first() {
            o.tx.insert(k, v);
        }
        // nobody needs the last state of a freed block
        for (b, n) in self.freed.iter().skip(m.freed) {
            if *n > o.tx.len() as u64 {
                o.tx.retain(|k, _| *k < *b || *k >= *b + *n);
            } else {
                for k in *b..*b + *n {
                    o.tx.remove(&k);
                }
            }
        }
    }

    /// Change block `blk` inside an operation. No check of the number: block 0 may hold the superblock.
    fn edit<T>(&mut self, blk: u64, f: impl FnOnce(&mut [u8]) -> Result<T>) -> Result<T> {
        if !self.fs.dev.op.contains_key(&blk) {
            let mut b = zeroed(self.bs())?;
            self.fs.dev.read_at(blk << self.fs.sb.block_bits, &mut b)?;
            self.put(blk, b)?;
        }
        f(self.fs.dev.op.get_mut(&blk).ok_or(Error::Invalid)?)
    }
    /// Replace block `blk`.
    fn put(&mut self, blk: u64, b: Vec<u8>) -> Result<()> {
        let o = &mut self.fs.dev;
        if !o.op.contains_key(&blk) && !o.tx.contains_key(&blk) && o.tx.len() + o.op.len() >= self.log.cap {
            return Err(Error::TxFull);
        }
        o.op.insert(blk, b);
        Ok(())
    }
    /// May this operation go on, or should it leave the rest to the next one?
    fn roomy(&self) -> bool { self.fs.dev.op.len() < self.log.cap / 4 }

    fn super_pos(&self) -> (u64, usize) { if self.fs.sb.block_bits == 10 { (1, 0) } else { (0, 1024) } }
    /// Change the superblock inside an operation or right before the commit.
    fn edit_super(&mut self, f: impl FnOnce(&mut [u8]) -> Result<()>) -> Result<()> {
        let csum = self.csum();
        let (blk, off) = self.super_pos();
        self.edit(blk, |b| {
            let s = wr(b, off, SB_SIZE)?;
            f(s)?;
            seal_super(s, csum)
        })
    }
    /// Change the superblock in place. Only while the log is empty.
    fn direct_super(&mut self, f: impl FnOnce(&mut [u8]) -> Result<()>) -> Result<()> {
        let (blk, off) = self.super_pos();
        let mut b = zeroed(self.bs())?;
        self.dev().read_at(blk << self.fs.sb.block_bits, &mut b)?;
        let s = wr(&mut b, off, SB_SIZE)?;
        f(s)?;
        seal_super(s, self.csum())?;
        self.dev().write_at(blk << self.fs.sb.block_bits, &b)?;
        self.dev().flush()
    }
}

fn seal_super(s: &mut [u8], csum: bool) -> Result<()> {
    if csum { put32(s, 0x3FC, crc32c(!0, sub(s, 0, 0x3FC)?)) } else { Ok(()) }
}

/// May this volume be written? An allow list: whatever is not on it, unknown compatible bits included, is a reason to say no.
fn gate(s: &Super) -> Result<()> {
    if s.incompat & !W_INCOMPAT != 0 || s.ro_compat & !W_RO != 0 || s.compat & !W_COMPAT != 0 {
        return Err(Error::Unsupported("features that can only be read"));
    }
    if s.compat & COMPAT_HAS_JOURNAL == 0 || s.journal_inum == 0 {
        return Err(Error::Unsupported("no internal journal"));
    }
    if s.incompat & INCOMPAT_FILETYPE == 0 || s.incompat & INCOMPAT_EXTENTS == 0 || s.ro_compat & RO_LARGE_FILE == 0 {
        return Err(Error::Unsupported("no filetype, extent or large_file feature"));
    }
    if s.block_bits > 12 {
        return Err(Error::Unsupported("blocks larger than 4 KiB"));
    }
    if s.has_ro(RO_GDT_CSUM) && s.metadata_csum() {
        return Err(Error::Unsupported("two kinds of descriptor checksums"));
    }
    Ok(())
}

/// The orphan file (a table that Linux uses in place of the list) must have no entries.
fn orphan_file_empty<D: BlockDev>(fs: &Fs<D>, ino: u32) -> Result<()> {
    if fs.sb.compat & COMPAT_ORPHAN_FILE == 0 {
        return Err(Error::Corrupt("orphan file without its feature"));
    }
    let ip = fs.inode_any(ino)?;
    if ip.mode & crate::inode::S_IFMT != S_IFREG {
        return Err(Error::Corrupt("orphan file"));
    }
    for l in 0..ip.size >> fs.sb.block_bits {
        let Kind::Data(p) = fs.map(&ip, l, 1)?.kind else { return Err(Error::Corrupt("hole in the orphan file")) };
        let b = fs.block(p)?;
        if b.iter().take(b.len() - 8).any(|x| *x != 0) {
            return Err(Error::Unsupported("unfinished deletions in the orphan file (run e2fsck)"));
        }
    }
    Ok(())
}

/// Seconds and nanoseconds as an inode stores them.
fn split_time(t: Time, extra: bool) -> (u32, u32) {
    let sec = t.sec.clamp(i32::MIN as i64, if extra { i32::MAX as i64 + (3 << 32) } else { i32::MAX as i64 });
    let epoch = ((sec - sec as i32 as i64) >> 32) as u32 & 3;
    (sec as u32, epoch | t.nsec.min(999_999_999) << 2)
}

impl<D: BlockDevMut> RwFs<D> {
    /// An inode a directory names, or one that is unlinked and still in use. Its size is that of the caller's cached data.
    pub fn stat(&self, ino: u32) -> Result<Inode> {
        let live = self.live.get(&ino);
        let mut ip = if live.is_some() { Inode::parse_any(&self.fs.sb, ino, &self.fs.inode_bytes(ino)?)? } else { self.fs.inode(ino)? };
        if let Some(l) = live {
            ip.size = l.size;
        }
        Ok(ip)
    }
    pub fn size(&self, ino: u32) -> Result<u64> { self.live.get(&ino).map_or_else(|| self.stat(ino).map(|i| i.size), |l| Ok(l.size)) }
    /// Has `ino` lost its last name (or is it free)? An error says nothing about that.
    pub fn is_unlinked(&self, ino: u32) -> Result<bool> {
        if ino == ROOT_INO {
            return Ok(false);
        }
        match Inode::parse_any(&self.fs.sb, ino, &self.fs.inode_bytes(ino)?) {
            Ok(i) => Ok(i.nlink == 0),
            Err(Error::Stale) => Ok(true),
            Err(e) => Err(e),
        }
    }
}
