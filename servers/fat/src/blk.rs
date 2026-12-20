//! The block device seen by `fat-core`: byte reads at any offset over the sector-granular block layer.
//!
//! The library reads 2 to 32 bytes at a time for metadata and one cluster at a time for file data, so every
//! small read goes through a bounded cache of 4 KiB chunks (direct mapped, allocated once at mount with
//! `try_reserve`, dropped by `drop_caches`). Reads of 8 KiB and more bypass it: the unaligned head and tail go through
//! the cache, the aligned middle goes to the device. A read that continues where the last big read ended (sequential
//! file data) is served from a 256 KiB read-ahead window, so a file on 4 KiB clusters is not read 4 KiB at a time.
//! Nothing here writes: the block layer's write calls are not named in this crate.
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU64, Ordering};
use fat_core::{BlockDev, Error, Result};
use fscore::{Errno, EINVAL, ENOMEM};
use spin::Mutex;

use crate::kenv;

/// Cache chunk size: a multiple of every sector size FAT allows.
pub const CH: usize = 4096;
const RA: usize = 256 * 1024;
const DIRECT_MAX: usize = 1 << 20;

struct Chunks {
    tags: Vec<u64>,
    data: Vec<u8>,
}

struct Ra {
    buf: Vec<u8>,
    off: u64,
    len: usize,
    last_end: u64,
}

pub struct Blk {
    dev: usize,
    ss: u64,
    len: u64,
    chunks: Mutex<Chunks>,
    ra: Mutex<Ra>,
    pub hits: AtomicU64,
    pub misses: AtomicU64,
}

fn slot(ci: u64, n: usize) -> usize {
    ((ci.wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 24) % n as u64) as usize
}

impl Blk {
    /// `ss` = logical sector size of the device, `bytes` its length. EINVAL for a sector size FAT cannot have,
    /// ENOMEM when not even a 64 KiB cache can be had.
    pub fn new(dev: usize, ss: u32, bytes: u64, cache_bytes: usize) -> core::result::Result<Blk, Errno> {
        let ss = ss as u64;
        if !(512..=4096).contains(&ss) || !ss.is_power_of_two() {
            return Err(EINVAL);
        }
        let mut size = cache_bytes;
        loop {
            let slots = size / CH;
            let mut tags: Vec<u64> = Vec::new();
            let mut data: Vec<u8> = Vec::new();
            if slots > 0 && tags.try_reserve_exact(slots).is_ok() && data.try_reserve_exact(slots * CH).is_ok() {
                tags.resize(slots, u64::MAX);
                data.resize(slots * CH, 0);
                return Ok(Blk {
                    dev,
                    ss,
                    len: bytes / ss * ss,
                    chunks: Mutex::new(Chunks { tags, data }),
                    ra: Mutex::new(Ra { buf: Vec::new(), off: 0, len: 0, last_end: u64::MAX }),
                    hits: AtomicU64::new(0),
                    misses: AtomicU64::new(0),
                });
            }
            size /= 4;
            if size < 64 * 1024 {
                return Err(ENOMEM);
            }
        }
    }

    pub fn sector_size(&self) -> u32 {
        self.ss as u32
    }

    /// Forget every cached chunk and the read-ahead window (drop_caches, memory pressure). Returns the chunks dropped.
    pub fn drop_caches(&self) -> usize {
        let mut n = 0;
        for t in self.chunks.lock().tags.iter_mut() {
            if *t != u64::MAX {
                n += 1;
            }
            *t = u64::MAX;
        }
        let mut ra = self.ra.lock();
        ra.buf = Vec::new();
        ra.len = 0;
        ra.last_end = u64::MAX;
        n
    }

    fn chunk(&self, ci: u64, inoff: usize, out: &mut [u8]) -> Result<()> {
        {
            let c = self.chunks.lock();
            let s = slot(ci, c.tags.len());
            if c.tags.get(s) == Some(&ci) {
                let src = c.data.get(s * CH + inoff..s * CH + inoff + out.len()).ok_or(Error::Io)?;
                out.copy_from_slice(src);
                self.hits.fetch_add(1, Ordering::Relaxed);
                return Ok(());
            }
        }
        let base = ci * CH as u64;
        let l = self.len.checked_sub(base).ok_or(Error::Io)?.min(CH as u64) as usize;
        let mut tmp: Vec<u8> = Vec::new();
        tmp.try_reserve_exact(CH).map_err(|_| Error::NoMem)?;
        tmp.resize(CH, 0);
        if !kenv::blk_read(self.dev, base, tmp.get_mut(..l).ok_or(Error::Io)?) {
            return Err(Error::Io);
        }
        self.misses.fetch_add(1, Ordering::Relaxed);
        out.copy_from_slice(tmp.get(inoff..inoff + out.len()).ok_or(Error::Io)?);
        let mut c = self.chunks.lock();
        let s = slot(ci, c.tags.len());
        if let Some(d) = c.data.get_mut(s * CH..(s + 1) * CH) {
            d.copy_from_slice(&tmp);
            c.tags[s] = ci;
        }
        Ok(())
    }

    fn read_small(&self, mut off: u64, mut buf: &mut [u8]) -> Result<()> {
        while !buf.is_empty() {
            let ci = off / CH as u64;
            let inoff = (off % CH as u64) as usize;
            let n = buf.len().min(CH - inoff);
            let (a, b) = buf.split_at_mut(n);
            self.chunk(ci, inoff, a)?;
            off += n as u64;
            buf = b;
        }
        Ok(())
    }

    /// `pos` and `dst.len()` are multiples of the sector size.
    fn read_direct(&self, mut pos: u64, mut dst: &mut [u8]) -> Result<()> {
        while !dst.is_empty() {
            let n = dst.len().min(DIRECT_MAX);
            let mut ra = self.ra.lock();
            let hit = ra.len > 0 && pos >= ra.off && pos + n as u64 <= ra.off + ra.len as u64;
            if !hit && pos == ra.last_end && n < RA {
                if ra.buf.is_empty() && ra.buf.try_reserve_exact(RA).is_ok() {
                    ra.buf.resize(RA, 0);
                }
                if ra.buf.len() == RA {
                    let w = (self.len - pos).min(RA as u64) as usize;
                    ra.len = 0;
                    if !kenv::blk_read(self.dev, pos, ra.buf.get_mut(..w).ok_or(Error::Io)?) {
                        return Err(Error::Io);
                    }
                    ra.off = pos;
                    ra.len = w;
                }
            }
            if ra.len > 0 && pos >= ra.off && pos + n as u64 <= ra.off + ra.len as u64 {
                let s = (pos - ra.off) as usize;
                dst.get_mut(..n).ok_or(Error::Io)?.copy_from_slice(ra.buf.get(s..s + n).ok_or(Error::Io)?);
                self.hits.fetch_add(1, Ordering::Relaxed);
            } else {
                if !kenv::blk_read(self.dev, pos, dst.get_mut(..n).ok_or(Error::Io)?) {
                    return Err(Error::Io);
                }
                self.misses.fetch_add(1, Ordering::Relaxed);
            }
            ra.last_end = pos + n as u64;
            drop(ra);
            pos += n as u64;
            dst = &mut dst[n..];
        }
        Ok(())
    }
}

/// The handle `fat-core` volumes own.
#[derive(Clone)]
pub struct BlkRef(pub Arc<Blk>);

impl BlockDev for BlkRef {
    fn len_bytes(&self) -> u64 {
        self.0.len
    }
    fn read_at(&self, off: u64, buf: &mut [u8]) -> Result<()> {
        let b = &*self.0;
        let end = off.checked_add(buf.len() as u64).ok_or(Error::Io)?;
        if end > b.len {
            return Err(Error::Io);
        }
        if buf.len() < 2 * CH {
            return b.read_small(off, buf);
        }
        let head = ((b.ss - off % b.ss) % b.ss) as usize;
        let mid = (buf.len() - head) / b.ss as usize * b.ss as usize;
        let (h, rest) = buf.split_at_mut(head);
        let (m, t) = rest.split_at_mut(mid);
        if !h.is_empty() {
            b.read_small(off, h)?;
        }
        b.read_direct(off + head as u64, m)?;
        if !t.is_empty() {
            b.read_small(off + (head + mid) as u64, t)?;
        }
        Ok(())
    }
}
