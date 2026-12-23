//! The block device seen by `fat-core`: byte reads at any offset over the sector-granular block layer.
//!
//! The library reads 2 to 32 bytes at a time for metadata and one cluster at a time for file data, so every
//! small read goes through a bounded cache of 4 KiB chunks (direct mapped, allocated once at mount with
//! `try_reserve`, dropped by `drop_caches`). Reads of 8 KiB and more bypass it: the unaligned head and tail go through
//! the cache, the aligned middle goes to the device. File data arrives here as one buffer per run of adjacent
//! clusters (`fat-core` merges them), sized by the shared file map's read-ahead window; there is no read-ahead here.
//! A read-write mount (kernel build only) writes through [`Blk::write`], which drops the cached copies of what it wrote.
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU64, Ordering};
use fat_core::{BlockDev, Error, Result};
use fscore::{Errno, EINVAL, ENOMEM};
use spin::Mutex;

use crate::kenv;

/// Cache chunk size: a multiple of every sector size FAT allows.
pub const CH: usize = 4096;
const DIRECT_MAX: usize = 1 << 20;

struct Chunks {
    tags: Vec<u64>,
    data: Vec<u8>,
    /// Moves with every write: a read that began before must not fill the cache.
    gen: u64,
}

pub struct Blk {
    dev: usize,
    ss: u64,
    len: u64,
    chunks: Mutex<Chunks>,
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
                    chunks: Mutex::new(Chunks { tags, data, gen: 0 }),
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

    /// Forget every cached chunk (drop_caches, memory pressure). Returns the chunks dropped.
    pub fn drop_caches(&self) -> usize {
        let mut n = 0;
        for t in self.chunks.lock().tags.iter_mut() {
            if *t != u64::MAX {
                n += 1;
            }
            *t = u64::MAX;
        }
        n
    }

    fn chunk(&self, ci: u64, inoff: usize, out: &mut [u8]) -> Result<()> {
        let gen = {
            let c = self.chunks.lock();
            let s = slot(ci, c.tags.len());
            if c.tags.get(s) == Some(&ci) {
                let src = c.data.get(s * CH + inoff..s * CH + inoff + out.len()).ok_or(Error::Io)?;
                out.copy_from_slice(src);
                self.hits.fetch_add(1, Ordering::Relaxed);
                return Ok(());
            }
            c.gen
        };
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
        if c.gen != gen {
            return Ok(());
        }
        let s = slot(ci, c.tags.len());
        if let Some(d) = c.data.get_mut(s * CH..(s + 1) * CH) {
            d.copy_from_slice(&tmp);
            c.tags[s] = ci;
        }
        Ok(())
    }

    /// Write whole sectors as the owner of the device's write fence.
    #[cfg(feature = "kernel")]
    pub fn write(&self, off: u64, buf: &[u8], owner: &kenv::FenceOwner) -> Result<()> {
        let end = off.checked_add(buf.len() as u64).filter(|e| *e <= self.len).ok_or(Error::Io)?;
        if off % self.ss != 0 || end % self.ss != 0 {
            return Err(Error::Io);
        }
        let mut ok = true;
        for (i, part) in buf.chunks(DIRECT_MAX).enumerate() {
            ok = ok && kenv::blk_write(self.dev, off + (i * DIRECT_MAX) as u64, part, owner);
        }
        // whatever the outcome, the cached copies can no longer be trusted
        let mut c = self.chunks.lock();
        c.gen = c.gen.wrapping_add(1);
        let n = c.tags.len();
        for ci in off / CH as u64..end.div_ceil(CH as u64) {
            if let Some(t) = c.tags.get_mut(slot(ci, n)).filter(|t| **t == ci) {
                *t = u64::MAX;
            }
        }
        if ok { Ok(()) } else { Err(Error::Io) }
    }
    #[cfg(feature = "kernel")]
    pub fn flush(&self) -> Result<()> {
        if kenv::blk_flush(self.dev) { Ok(()) } else { Err(Error::Io) }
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
            if !kenv::blk_read(self.dev, pos, dst.get_mut(..n).ok_or(Error::Io)?) {
                return Err(Error::Io);
            }
            self.misses.fetch_add(1, Ordering::Relaxed);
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
        // The direct part is aligned to the chunk size (a multiple of every sector size), not only to the device's:
        // a 4096-byte logical block device behind a 512-byte-sector driver (QEMU logical_block_size=4096) fails
        // requests whose length is not a multiple of 4096. Head and tail go through the chunk cache.
        let ch = CH as u64;
        let head = ((ch - off % ch) % ch).min(buf.len() as u64) as usize;
        let mid = (buf.len() - head) / CH * CH;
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
