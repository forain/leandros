//! Cluster chains, byte streams over them and the 32-byte slot reader shared by both formats.
//! Every walk is bounded by the cluster count of the volume; no cluster number is trusted.
use crate::dev::BlockDev;
use crate::error::{Error, Result};
use alloc::vec::Vec;

/// A FAT entry classified.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fat {
    Free,
    Bad,
    End,
    Next(u32),
}

/// What the generic code needs from a volume.
pub trait Volume {
    type Dev: BlockDev + ?Sized;
    fn dev(&self) -> &Self::Dev;
    /// Valid clusters are 2 ..= cluster_count + 1.
    fn cluster_count(&self) -> u32;
    fn cluster_size(&self) -> u64;
    /// Device byte offset of the first byte of cluster `c` (range checked).
    fn cluster_off(&self, c: u32) -> Result<u64>;
    fn fat_next(&self, c: u32) -> Result<Fat>;
    /// Longest directory this format accepts, in bytes.
    fn dir_cap(&self) -> u64;
}

pub fn check_cluster<V: Volume + ?Sized>(v: &V, c: u32) -> Result<u32> {
    if c >= 2 && (c as u64) < v.cluster_count() as u64 + 2 {
        Ok(c)
    } else {
        Err(Error::BadCluster(c))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Storage {
    /// FAT12/16 root directory: a fixed area at a device offset.
    Fixed { off: u64 },
    /// A cluster chain; `nfc` = exFAT NoFatChain (consecutive clusters, the FAT is not used).
    Chain { start: u32, nfc: bool },
}

/// A byte stream: a file, a directory, or the fixed root.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Stream {
    pub storage: Storage,
    pub len: u64,
    /// Bytes at and beyond this offset read as zero (exFAT valid data length; equal to `len` elsewhere).
    pub valid: u64,
}

/// Position in a chain. `idx` counts clusters from the start.
#[derive(Debug, Clone, Copy)]
pub struct Walker {
    pub cur: u32,
    pub idx: u64,
    nfc: bool,
}

impl Walker {
    pub fn new<V: Volume + ?Sized>(v: &V, start: u32, nfc: bool) -> Result<Walker> {
        check_cluster(v, start)?;
        Ok(Walker { cur: start, idx: 0, nfc })
    }
    /// Move to the next cluster. Ok(false) at the end of the chain.
    pub fn advance<V: Volume + ?Sized>(&mut self, v: &V) -> Result<bool> {
        if self.idx >= v.cluster_count() as u64 {
            // more clusters than the volume has
            return Err(Error::ChainLoop);
        }
        let next = if self.nfc {
            match self.cur.checked_add(1) {
                Some(n) if (n as u64) < v.cluster_count() as u64 + 2 => n,
                _ => return Err(Error::BadCluster(self.cur.wrapping_add(1))),
            }
        } else {
            match v.fat_next(self.cur)? {
                Fat::End => return Ok(false),
                Fat::Free => return Err(Error::FreeInChain(self.cur)),
                Fat::Bad => return Err(Error::BadInChain(self.cur)),
                Fat::Next(n) => check_cluster(v, n)?,
            }
        };
        self.cur = next;
        self.idx += 1;
        Ok(true)
    }
}

/// Cluster number of the `idx`-th cluster of a chain (O(idx) for a FAT chain, O(1) for NoFatChain).
pub fn cluster_at<V: Volume + ?Sized>(v: &V, start: u32, nfc: bool, idx: u64) -> Result<u32> {
    let mut w = Walker::new(v, start, nfc)?;
    while w.idx < idx {
        if !w.advance(v)? {
            return Err(Error::ChainShort);
        }
    }
    Ok(w.cur)
}

/// Number of clusters in a chain (bounded by the cluster count).
pub fn chain_len<V: Volume + ?Sized>(v: &V, start: u32, nfc: bool) -> Result<u64> {
    if nfc {
        // a NoFatChain run has no end of its own: callers use the length
        return Err(Error::Unsupported("chain_len of a NoFatChain run"));
    }
    let mut w = Walker::new(v, start, nfc)?;
    while w.advance(v)? {}
    Ok(w.idx + 1)
}

/// `chain_len` for a directory: more than `dir_cap / cluster_size + 1` clusters is Err(TooLarge), so a crafted
/// chain (a loop, or one as long as the volume) cannot stall a lookup that only wants the size.
pub fn dir_chain_len<V: Volume + ?Sized>(v: &V, start: u32) -> Result<u64> {
    let max = v.dir_cap() / v.cluster_size().max(1) + 1;
    let mut w = Walker::new(v, start, false)?;
    while w.advance(v)? {
        if w.idx + 1 > max {
            return Err(Error::TooLarge);
        }
    }
    Ok(w.idx + 1)
}

/// Remembers where the last read of a stream ended in its FAT chain, so that sequential reads do not walk the
/// chain from the start each time. Per open file; reset (`Hint::default()`) when the chain may have changed.
#[derive(Debug, Clone, Copy, Default)]
pub struct Hint {
    idx: u64,
    cluster: u32,
}

/// Read up to `buf.len()` bytes at `off`. Short at `s.len`. A chain that ends early returns what was read, or
/// Err(ChainShort) when nothing could be.
pub fn read_stream<V: Volume + ?Sized>(v: &V, s: &Stream, off: u64, buf: &mut [u8]) -> Result<usize> {
    read_stream_hint(v, s, off, buf, &mut Hint::default())
}

/// `read_stream` with a position hint (see `Hint`): O(1) per call for sequential reads.
pub fn read_stream_hint<V: Volume + ?Sized>(v: &V, s: &Stream, off: u64, buf: &mut [u8], hint: &mut Hint) -> Result<usize> {
    if off >= s.len || buf.is_empty() {
        return Ok(0);
    }
    let want = core::cmp::min(buf.len() as u64, s.len - off) as usize;
    let real = if off >= s.valid { 0 } else { core::cmp::min(want as u64, s.valid - off) as usize };
    let got = if real > 0 { read_raw(v, s, off, buf.get_mut(..real).ok_or(Error::OutOfRange)?, hint)? } else { 0 };
    if got < real {
        return Ok(got);
    }
    buf.get_mut(real..want).ok_or(Error::OutOfRange)?.fill(0);
    Ok(want)
}

fn read_raw<V: Volume + ?Sized>(v: &V, s: &Stream, off: u64, buf: &mut [u8], hint: &mut Hint) -> Result<usize> {
    if off >= s.len || buf.is_empty() {
        return Ok(0);
    }
    let want = core::cmp::min(buf.len() as u64, s.len - off) as usize;
    let dev = v.dev();
    match s.storage {
        Storage::Fixed { off: base } => {
            let at = base.checked_add(off).ok_or(Error::OutOfRange)?;
            dev.read_at(at, buf.get_mut(..want).ok_or(Error::OutOfRange)?)?;
            Ok(want)
        }
        Storage::Chain { start, nfc } => {
            let cs = v.cluster_size();
            if cs == 0 {
                return Err(Error::BadField("cluster size"));
            }
            let mut w = Walker::new(v, start, nfc)?;
            let first = off / cs;
            if nfc {
                let c = (start as u64).checked_add(first).filter(|c| *c < v.cluster_count() as u64 + 2);
                w.cur = c.ok_or(Error::BadCluster(start))? as u32;
                w.idx = first;
            } else {
                if hint.cluster >= 2 && hint.idx <= first {
                    w.cur = hint.cluster;
                    w.idx = hint.idx;
                }
                while w.idx < first {
                    if !w.advance(v)? {
                        return Err(Error::ChainShort);
                    }
                }
            }
            let mut done = 0usize;
            let mut pos = off;
            loop {
                // One device read per run of adjacent clusters (bounded by the buffer), not per cluster. `w` stands on
                // the first cluster of the run; every cluster added to the run passed `advance`'s checks.
                let within = pos % cs;
                let first = w.cur;
                let mut run = core::cmp::min((want - done) as u64, cs - within) as usize;
                let (mut last, mut last_idx) = (w.cur, w.idx);
                // Ok(true): `w` moved to a cluster that does not follow `last` (or the buffer is full); Ok(false): chain ended.
                let mut stop: Result<bool> = Ok(true);
                while done + run < want {
                    match w.advance(v) {
                        Ok(true) if last.checked_add(1) == Some(w.cur) => {
                            last = w.cur;
                            last_idx = w.idx;
                            run += core::cmp::min((want - done - run) as u64, cs) as usize;
                        }
                        Ok(true) => break,
                        Ok(false) => {
                            stop = Ok(false);
                            break;
                        }
                        Err(e) => {
                            stop = Err(e);
                            break;
                        }
                    }
                }
                let at = v.cluster_off(first)? + within;
                let dst = buf.get_mut(done..done + run).ok_or(Error::OutOfRange)?;
                if let Err(e) = dev.read_at(at, dst) {
                    return if done > 0 { Ok(done) } else { Err(e) };
                }
                done += run;
                pos += run as u64;
                if !nfc {
                    hint.cluster = last;
                    hint.idx = last_idx;
                }
                if done >= want {
                    return Ok(done);
                }
                match stop {
                    Ok(true) => {}
                    Ok(false) => return Ok(done),
                    Err(e) => return if done > 0 { Ok(done) } else { Err(e) },
                }
            }
        }
    }
}

/// A run of adjacent clusters of a file: file cluster `fc` is device cluster `start`, for `len` clusters.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Ext {
    pub fc: u32,
    pub start: u32,
    pub len: u32,
}

/// The clusters of one file or directory as runs, in file order without holes.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ExtMap {
    v: Vec<Ext>,
    total: u32,
}

impl ExtMap {
    pub const fn new() -> ExtMap {
        ExtMap { v: Vec::new(), total: 0 }
    }
    /// Number of clusters.
    pub fn total(&self) -> u32 {
        self.total
    }
    pub fn runs(&self) -> &[Ext] {
        &self.v
    }
    pub fn first(&self) -> Option<u32> {
        self.v.first().map(|e| e.start)
    }
    pub fn last(&self) -> Option<u32> {
        self.v.last().map(|e| e.start + e.len - 1)
    }
    /// Append `len` clusters from `start` on.
    pub fn push(&mut self, start: u32, len: u32) -> Result<()> {
        if len == 0 {
            return Ok(());
        }
        let total = self.total.checked_add(len).ok_or(Error::TooLarge)?;
        match self.v.last_mut() {
            Some(l) if l.start.checked_add(l.len) == Some(start) => l.len += len,
            _ => {
                self.v.try_reserve(1).map_err(|_| Error::NoMem)?;
                self.v.push(Ext { fc: self.total, start, len });
            }
        }
        self.total = total;
        Ok(())
    }
    /// Device cluster of file cluster `idx` and how many clusters follow it without a gap (itself included).
    pub fn get(&self, idx: u32) -> Option<(u32, u32)> {
        let i = self.v.partition_point(|e| e.fc <= idx).checked_sub(1)?;
        let e = self.v.get(i)?;
        let d = idx - e.fc;
        (d < e.len).then(|| (e.start + d, e.len - d))
    }
    /// Keep the first `n` clusters; the runs cut off are handed to `gone` as (first file cluster, start, len).
    pub fn truncate(&mut self, n: u32, mut gone: impl FnMut(u32, u32, u32)) {
        while let Some(e) = self.v.last_mut() {
            if e.fc + e.len <= n {
                break;
            }
            let keep = n.saturating_sub(e.fc);
            gone(e.fc + keep, e.start + keep, e.len - keep);
            if keep > 0 {
                e.len = keep;
                break;
            }
            self.v.pop();
        }
        self.total = self.total.min(n);
    }
}

/// Reads the 32-byte slots of a directory stream in order. A chain that ends before `len` simply ends the
/// directory; a loop, a bad cluster or a directory above the cap is an error (once, then the reader is finished).
pub struct Slots<'a, V: Volume + ?Sized> {
    v: &'a V,
    s: Stream,
    /// The clusters are taken from here instead of from the FAT (a writer's chain that is not on the device yet).
    ext: Option<&'a ExtMap>,
    walker: Option<Walker>,
    off: u64,
    done: bool,
}

impl<'a, V: Volume + ?Sized> Slots<'a, V> {
    pub fn new(v: &'a V, s: Stream) -> Self {
        Slots { v, s, ext: None, walker: None, off: 0, done: false }
    }
    /// The slots of the directory whose clusters are `ext`.
    pub fn over(v: &'a V, ext: &'a ExtMap) -> Self {
        let len = ext.total() as u64 * v.cluster_size();
        let s = Stream { storage: Storage::Chain { start: 0, nfc: false }, len, valid: len };
        Slots { v, s, ext: Some(ext), walker: None, off: 0, done: false }
    }
    /// Index within the directory of the slot `next_slot` returned last.
    pub fn index(&self) -> u32 {
        (self.off / 32).saturating_sub(1) as u32
    }
    /// (cluster size, cluster count) of the volume being read.
    pub fn volume_dims(&self) -> (u64, u32) {
        (self.v.cluster_size(), self.v.cluster_count())
    }
    /// Next slot: (device byte offset, 32 bytes).
    pub fn next_slot(&mut self) -> Result<Option<(u64, [u8; 32])>> {
        if self.done {
            return Ok(None);
        }
        match self.step() {
            Ok(Some(x)) => Ok(Some(x)),
            Ok(None) => {
                self.done = true;
                Ok(None)
            }
            Err(e) => {
                self.done = true;
                Err(e)
            }
        }
    }
    fn step(&mut self) -> Result<Option<(u64, [u8; 32])>> {
        if self.off.checked_add(32).map_or(true, |e| e > self.s.len) {
            return Ok(None);
        }
        if self.off >= self.v.dir_cap() {
            return Err(Error::TooLarge);
        }
        let pos = match (self.s.storage, self.ext) {
            (Storage::Fixed { off }, _) => off.checked_add(self.off).ok_or(Error::OutOfRange)?,
            (_, Some(x)) => {
                let cs = self.v.cluster_size().max(1);
                let (c, _) = x.get((self.off / cs) as u32).ok_or(Error::ChainShort)?;
                self.v.cluster_off(c)? + self.off % cs
            }
            (Storage::Chain { start, nfc }, None) => {
                let cs = self.v.cluster_size();
                if cs == 0 {
                    return Err(Error::BadField("cluster size"));
                }
                match self.walker.as_mut() {
                    None => self.walker = Some(Walker::new(self.v, start, nfc)?),
                    Some(w) => {
                        if self.off % cs == 0 && !w.advance(self.v)? {
                            return Ok(None);
                        }
                    }
                }
                let w = self.walker.as_ref().ok_or(Error::OutOfRange)?;
                self.v.cluster_off(w.cur)? + self.off % cs
            }
        };
        let mut b = [0u8; 32];
        self.v.dev().read_at(pos, &mut b)?;
        self.off += 32;
        Ok(Some((pos, b)))
    }
}
