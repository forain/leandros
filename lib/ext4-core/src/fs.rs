//! An open volume: block reads (through the replayed log), inodes, file data, counters.
use alloc::vec::Vec;

use crate::error::{Error, Result};
use crate::inode::*;
use crate::journal::{self, Replay};
use crate::map::Kind;
use crate::sb::{self, Super, BG_INODE_UNINIT, INCOMPAT_INLINE_DATA, INCOMPAT_RECOVER, SB_OFFSET, SB_SIZE};
use crate::util::*;
use crate::BlockDev;

pub const ROOT_INO: u32 = 2;

pub struct Fs<D> {
    pub(crate) dev: D,
    pub sb: Super,
    /// What the log would write home, as a map to the log's own copies (empty: clean volume).
    pub(crate) replay: Replay,
}

/// How a volume is opened.
#[derive(Clone, Copy, Debug)]
pub struct Options {
    pub kind: sb::Kind,
    /// Ignore a log that needs a replay (`noload`): the disk as it lies, possibly inconsistent.
    pub noload: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Counts {
    pub blocks: u64,
    pub free: u64,
    pub avail: u64,
    pub inodes: u64,
    pub free_inodes: u64,
}

impl<D: BlockDev> Fs<D> {
    pub fn open(dev: D, o: Options) -> Result<Fs<D>> {
        let sb = read_sb(|off, b| dev.read_at(off, b), dev.len_bytes())?;
        sb.check_kind(o.kind)?;
        let mut fs = Fs { dev, sb, replay: Replay::default() };
        if fs.sb.has_incompat(INCOMPAT_RECOVER) && !o.noload {
            let (replay, fast) = journal::recover(&fs)?;
            fs.replay = replay;
            if !fs.replay.is_empty() {
                // the log may hold a newer superblock (counters, an online resize)
                let new = read_sb(|off, b| fs.read_bytes(off, b), fs.dev.len_bytes())?;
                if new.block_bits != fs.sb.block_bits || new.uuid != fs.sb.uuid {
                    return Err(Error::Corrupt("the log holds another volume's superblock"));
                }
                new.check_kind(o.kind)?;
                fs.sb = new;
            }
            fs.lay_over(fast)?;
        }
        if !fs.inode(ROOT_INO)?.is_dir() {
            return Err(Error::Corrupt("the root inode is no directory"));
        }
        Ok(fs)
    }

    /// Transactions and blocks of the in-memory log replay (0, 0: nothing to replay).
    pub fn replayed(&self) -> (u32, usize) { (self.replay.transactions, self.replay.len()) }
    /// Fast commits laid over the volume after them.
    pub fn fast_commits(&self) -> u32 { self.replay.fast.commits }
    /// The log ended in a transaction with a wrong checksum, which was left out.
    pub fn replay_cut(&self) -> bool { self.replay.cut }

    /// Volume bytes as they are after the replay.
    pub(crate) fn read_bytes(&self, mut off: u64, mut buf: &mut [u8]) -> Result<()> {
        if self.replay.is_empty() {
            return self.dev.read_at(off, buf);
        }
        let bits = self.sb.block_bits;
        let bs = self.sb.block_size() as u64;
        while !buf.is_empty() {
            let blk = off >> bits;
            let (at, limit) = self.replay.find(blk);
            let into = off & (bs - 1);
            // a logged block alone, or everything up to the next logged block
            let room = if at.is_some() { bs - into } else { limit.saturating_sub(blk).saturating_mul(bs) - into };
            let n = room.min(buf.len() as u64) as usize;
            let (a, b) = buf.split_at_mut(n);
            match at {
                None => self.dev.read_at(off, a)?,
                Some((home, escaped)) => {
                    self.dev.read_at((home << bits) + into, a)?;
                    if escaped {
                        for (d, m) in a.iter_mut().zip(journal::MAGIC.to_be_bytes().iter().skip(into as usize)) {
                            *d = *m;
                        }
                    }
                }
            }
            off += n as u64;
            buf = b;
        }
        Ok(())
    }

    /// One checked block.
    pub(crate) fn block(&self, blk: u64) -> Result<Vec<u8>> {
        if !self.sb.block_ok(blk, 1) {
            return Err(Error::Corrupt("block number outside the volume"));
        }
        let mut v = zeroed(self.sb.block_size())?;
        self.read_bytes(blk << self.sb.block_bits, &mut v)?;
        Ok(v)
    }

    fn group(&self, g: u32) -> Result<sb::Group> {
        let (blk, off) = self.sb.desc_pos(g);
        if !self.sb.block_ok(blk, 1) {
            return Err(Error::Corrupt("group descriptor outside the volume"));
        }
        let mut d = [0u8; 1024];
        let d = d.get_mut(..self.sb.desc_size as usize).ok_or(Error::Corrupt("descriptor size"))?;
        self.read_bytes((blk << self.sb.block_bits) + off as u64, d)?;
        self.sb.parse_desc(g, d)
    }

    /// (block, offset in it) of an inode whose slot is in use.
    pub(crate) fn inode_pos(&self, ino: u32) -> Result<(u64, usize)> {
        if ino == 0 || ino > self.sb.inodes_count {
            return Err(Error::Stale);
        }
        let (g, i) = ((ino - 1) / self.sb.inodes_per_group, (ino - 1) % self.sb.inodes_per_group);
        let gd = self.group(g)?;
        if gd.flags & BG_INODE_UNINIT != 0 || i >= self.sb.inodes_per_group.saturating_sub(gd.itable_unused) {
            return Err(Error::Stale);
        }
        let at = i as u64 * self.sb.inode_size as u64;
        Ok((gd.inode_table + (at >> self.sb.block_bits), at as usize & (self.sb.block_size() - 1)))
    }

    /// The stored bytes of an inode (without what fast commits changed).
    pub(crate) fn inode_bytes(&self, ino: u32) -> Result<Vec<u8>> {
        let (blk, off) = self.inode_pos(ino)?;
        let mut b = zeroed(self.sb.inode_size as usize)?;
        self.read_bytes((blk << self.sb.block_bits) + off as u64, &mut b)?;
        Ok(b)
    }

    /// Any inode, reserved ones included.
    pub(crate) fn inode_any(&self, ino: u32) -> Result<Inode> {
        if self.replay.fast.is_empty() {
            return Inode::parse(&self.sb, ino, &self.inode_bytes(ino)?);
        }
        if let Some(ip) = self.fast_inode(ino)? {
            return Ok(ip);
        }
        let mut ip = Inode::parse(&self.sb, ino, &self.inode_bytes(ino)?)?;
        self.fast_links(&mut ip);
        Ok(ip)
    }

    /// An inode a directory may name: the root or a user inode.
    pub fn inode(&self, ino: u32) -> Result<Inode> {
        if ino != ROOT_INO && ino < self.sb.first_ino {
            return Err(Error::Stale);
        }
        let ip = self.inode_any(ino)?;
        if ip.has(FL_EA_INODE) {
            return Err(Error::Corrupt("an attribute value used as a file"));
        }
        Ok(ip)
    }

    /// The content of an inline inode: its first 60 bytes (bounded by the size) and the rest from the attribute area.
    pub(crate) fn inline_rest(&self, ip: &Inode) -> Result<Vec<u8>> {
        if !self.sb.has_incompat(INCOMPAT_INLINE_DATA) {
            return Err(Error::Corrupt("inline data without the feature"));
        }
        self.inline_value(ip)
    }

    fn readable(&self, ip: &Inode) -> Result<()> {
        if ip.has(FL_ENCRYPT) {
            return Err(Error::NoKey);
        }
        if ip.has(FL_COMPR) {
            return Err(Error::Unsupported("compressed file"));
        }
        Ok(())
    }

    /// File content from `off` on; returns the bytes that exist (short at the end of the file).
    pub fn read(&self, ip: &Inode, off: u64, buf: &mut [u8]) -> Result<usize> {
        self.readable(ip)?;
        if off >= ip.size {
            return Ok(0);
        }
        let n = (ip.size - off).min(buf.len() as u64) as usize;
        let buf = buf.get_mut(..n).ok_or(Error::Invalid)?;
        if ip.has(FL_INLINE_DATA) {
            let rest = self.inline_rest(ip)?;
            let mut src = ip.block.iter().chain(rest.iter()).skip(usize::try_from(off).unwrap_or(usize::MAX));
            // a tail that was never stored reads as zeros
            buf.fill_with(|| src.next().copied().unwrap_or(0));
            return Ok(n);
        }
        let bits = self.sb.block_bits;
        let mut done = 0usize;
        while done < n {
            let pos = off + done as u64;
            let into = pos & ((1 << bits) - 1);
            let want = (into + (n - done) as u64).div_ceil(1 << bits);
            let r = self.map(ip, pos >> bits, want)?;
            let m = ((r.len << bits) - into).min((n - done) as u64) as usize;
            let part = buf.get_mut(done..done + m).ok_or(Error::Invalid)?;
            match r.kind {
                Kind::Data(p) => self.read_bytes((p << bits) + into, part)?,
                _ => part.fill(0),
            }
            done += m;
        }
        Ok(n)
    }

    /// The next byte >= `off` that is data (`data`) or in a hole (`!data`); the end of the file counts as a hole. None: no data
    /// follows. The caller made sure that `off` is inside the file.
    pub fn seek(&self, ip: &Inode, off: u64, data: bool) -> Result<Option<u64>> {
        if ip.has(FL_INLINE_DATA) || ip.has(FL_ENCRYPT) {
            return Ok(Some(if data { off } else { ip.size }));
        }
        let bits = self.sb.block_bits;
        let end = ip.size.div_ceil(1 << bits);
        let mut l = off >> bits;
        let mut runs = 0u32;
        while l < end {
            runs += 1;
            if runs > 1 << 20 {
                // Too many pieces to walk in one call: the rest counts as data, which both questions allow.
                return Ok(Some(if data { l << bits } else { ip.size }));
            }
            let r = self.map(ip, l, end - l)?;
            // an unwritten extent holds no data on disk, and nothing can be waiting in memory: the volume is read-only
            if matches!(r.kind, Kind::Data(_)) == data {
                return Ok(Some((l << bits).max(off)));
            }
            l += r.len;
        }
        Ok(if data { None } else { Some(ip.size) })
    }

    pub fn readlink(&self, ip: &Inode) -> Result<Vec<u8>> {
        if !ip.is_symlink() {
            return Err(Error::Invalid);
        }
        self.readable(ip)?;
        let bad = Error::Corrupt("link target");
        if ip.size == 0 || ip.size > self.sb.block_size() as u64 || ip.size > 4096 {
            return Err(bad);
        }
        let ea = if ip.file_acl != 0 { (self.sb.block_size() as u64 >> 9) << self.sb.cluster_bits } else { 0 };
        let mut v = if !ip.has(FL_INLINE_DATA) && ip.blocks == ea {
            // short target: it lies in the inode itself
            copied(ip.block.get(..ip.size as usize).filter(|t| t.len() < 60).ok_or(bad)?)?
        } else {
            let mut v = zeroed(ip.size as usize)?;
            self.read(ip, 0, &mut v)?;
            v
        };
        if let Some(z) = v.iter().position(|c| *c == 0) {
            v.truncate(z);
        }
        if v.is_empty() { Err(bad) } else { Ok(v) }
    }

    /// `statfs` numbers. Reads every group descriptor. `minix`: count the file system's own blocks as well.
    pub fn counts(&self, minix: bool) -> Result<Counts> {
        let (mut free, mut free_inodes) = (0u64, 0u64);
        for g in 0..self.sb.groups {
            let d = self.group(g)?;
            free += (d.free_clusters as u64) << self.sb.cluster_bits;
            free_inodes += d.free_inodes as u64;
        }
        let jblocks = if self.sb.compat & sb::COMPAT_HAS_JOURNAL != 0 && self.sb.journal_inum != 0 {
            self.inode_any(self.sb.journal_inum).map(|j| j.size >> self.sb.block_bits).unwrap_or(0)
        } else {
            0
        };
        let blocks = self.sb.blocks_count - if minix { 0 } else { self.sb.overhead(jblocks) };
        let free = free.min(blocks);
        Ok(Counts {
            blocks,
            free,
            avail: free.saturating_sub(self.sb.r_blocks_count),
            inodes: self.sb.inodes_count as u64,
            free_inodes: free_inodes.min(self.sb.inodes_count as u64),
        })
    }

    pub fn dev(&self) -> &D { &self.dev }
}

pub(crate) fn read_sb(read: impl FnOnce(u64, &mut [u8]) -> Result<()>, dev_bytes: u64) -> Result<Super> {
    if dev_bytes < SB_OFFSET + SB_SIZE as u64 {
        return Err(Error::NotExt);
    }
    let mut b = [0u8; SB_SIZE];
    read(SB_OFFSET, &mut b)?;
    Super::parse(&b, dev_bytes)
}
