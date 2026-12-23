//! The writing side of the jbd2 log: one transaction at a time.
//!
//! Order of a commit: revoke, descriptor and data blocks into the ring; flush (which also covers the file data written before); commit block;
//! flush; the blocks to their homes. The start of the log (journal superblock) moves only when the ring is full, after a flush that
//! makes all homes durable, so what the log still names can always be replayed.
use alloc::vec::Vec;

use super::*;
use crate::journal::{MAGIC, *};

const JSB_FEATURES: usize = 0x28;

pub(super) struct Ring {
    /// (first log block, length, volume block)
    runs: Vec<(u64, u64, u64)>,
    first: u64,
    last: u64,
    /// The next block to write and how many are in use (all transactions since the start of the log).
    head: u64,
    used: u64,
    seq: u32,
    sb: Vec<u8>,
    seed: u32,
    v3: bool,
    wide: bool,
    last_sec: u64,
    /// Most blocks of a transaction.
    pub(super) cap: usize,
}

impl Ring {
    /// Check the journal. The flag: it holds something, or the volume says that it may.
    pub(super) fn open<D: BlockDev>(fs: &Fs<D>) -> Result<(Ring, bool)> {
        let h = journal::head(fs)?;
        if be32(&h.sb, 4)? != SUPER_V2 {
            return Err(Error::Unsupported("version 1 journal"));
        }
        if be32(&h.sb, 0x20)? != 0 {
            return Err(Error::Unsupported("the journal notes an error (run e2fsck)"));
        }
        let (max, first) = (be32(&h.sb, 0x10)? as u64, be32(&h.sb, 0x14)? as u64);
        if max < 1024 {
            return Err(Error::Unsupported("journal too small"));
        }
        let dirty = fs.sb.has_incompat(INCOMPAT_RECOVER);
        if !dirty && be32(&h.sb, 0x1C)? != 0 {
            return Err(Error::Unsupported("the journal holds data the volume does not know of (run e2fsck)"));
        }
        let cap = (((max - first) / 4) as usize).min(TX_MAX);
        // One number is left out, as on Linux: the log may hold parts of a transaction that never got its commit block.
        let seq = h.seq.wrapping_add(fs.replay.transactions).wrapping_add(1);
        let runs = h.log.runs;
        Ok((Ring { runs, first, last: max, head: first, used: 0, seq, seed: 0, v3: fs.sb.metadata_csum(), wide: fs.sb.has_incompat(INCOMPAT_64BIT), sb: h.sb, last_sec: 0, cap }, dirty))
    }
    /// Does the journal own volume block `b`?
    pub(super) fn holds(&self, b: u64) -> bool { self.runs.iter().any(|r| b >= r.2 && b - r.2 < r.1) }
    fn place(&self, l: u64) -> Result<u64> {
        let i = self.runs.partition_point(|r| r.0 <= l);
        match i.checked_sub(1).and_then(|i| self.runs.get(i)) {
            Some(r) if l - r.0 < r.1 => Ok(r.2 + (l - r.0)),
            _ => Err(Error::Corrupt("log block outside the journal")),
        }
    }
    fn tag_size(&self) -> usize { if self.v3 { 16 } else if self.wide { 12 } else { 8 } }
    fn tail(&self) -> usize { if self.v3 { 4 } else { 0 } }
    fn tags_per_block(&self, bs: usize) -> usize { (bs - 12 - 16 - self.tail()) / self.tag_size() }
    fn revokes_per_block(&self, bs: usize) -> usize { (bs - 16 - self.tail()) / if self.wide { 8 } else { 4 } }

    fn header(&self, b: &mut [u8], kind: u32) -> Result<()> {
        b.fill(0);
        putb32(b, 0, MAGIC)?;
        putb32(b, 4, kind)?;
        putb32(b, 8, self.seq)
    }
    fn seal(&self, b: &mut [u8]) -> Result<()> {
        if !self.v3 {
            return Ok(());
        }
        let t = b.len() - 4;
        putb32(b, t, 0)?;
        let c = crc32c(self.seed, b);
        putb32(b, t, c)
    }
}

/// Blocks on their way to the device, neighbours in one request.
struct Out<'a, D> {
    dev: &'a D,
    bits: u32,
    buf: Vec<u8>,
    n: usize,
    at: u64,
}
impl<D: BlockDevMut> Out<'_, D> {
    fn send(&mut self) -> Result<()> {
        if self.n != 0 {
            self.dev.write_at(self.at << self.bits, sub(&self.buf, 0, self.n << self.bits)?)?;
            self.n = 0;
        }
        Ok(())
    }
    /// Room for the content of volume block `p`.
    fn room(&mut self, p: u64) -> Result<&mut [u8]> {
        if self.n != 0 && (self.at + self.n as u64 != p || (self.n + 1) << self.bits > self.buf.len()) {
            self.send()?;
        }
        if self.n == 0 {
            self.at = p;
        }
        self.n += 1;
        wr(&mut self.buf, (self.n - 1) << self.bits, 1 << self.bits)
    }
    /// The next block of the ring.
    fn slot(&mut self, ring: &mut Ring) -> Result<&mut [u8]> {
        let p = ring.place(ring.head)?;
        ring.head = if ring.head + 1 >= ring.last { ring.first } else { ring.head + 1 };
        ring.used += 1;
        self.room(p)
    }
}

impl<D: BlockDevMut> RwFs<D> {
    fn write_jsb(&mut self, start: u64) -> Result<()> {
        let r = &mut self.log;
        putb32(&mut r.sb, 0x18, r.seq)?;
        putb32(&mut r.sb, 0x1C, start as u32)?;
        putb32(&mut r.sb, 0x58, r.head as u32)?;
        if r.v3 {
            putb32(&mut r.sb, 0xFC, 0)?;
            let c = crc32c(!0, sub(&r.sb, 0, 1024)?);
            putb32(&mut r.sb, 0xFC, c)?;
        }
        let at = r.place(0)? << self.fs.sb.block_bits;
        self.dev().write_at(at, &self.log.sb)?;
        self.dev().flush()
    }

    /// Everything the log held is home: empty it and choose the format of what comes.
    pub(super) fn log_init(&mut self) -> Result<()> {
        let r = &mut self.log;
        let f = INC_REVOKE | if r.wide { INC_64BIT } else { 0 } | if r.v3 { INC_CSUM_V3 } else { 0 };
        // the older checksum of whole transactions is not used
        putb32(&mut r.sb, 0x24, 0)?;
        putb32(&mut r.sb, JSB_FEATURES, f)?;
        put(&mut r.sb, 0x50, &[if r.v3 { 4 } else { 0 }])?;
        r.seed = crc32c(!0, sub(&r.sb, 0x30, 16)?);
        self.write_jsb(0)
    }
    /// From here on a recovery reads the ring.
    pub(super) fn log_start(&mut self) -> Result<()> { self.write_jsb(self.log.head) }

    /// All committed blocks become durable at home, then the log forgets them.
    fn checkpoint(&mut self) -> Result<()> {
        self.dev().flush()?;
        self.log.used = 0;
        self.log_start()
    }
    pub(super) fn log_end(&mut self) -> Result<()> {
        self.dev().flush()?;
        self.log.used = 0;
        self.write_jsb(0)
    }
    /// Note an error for the next mount; the log itself stays.
    pub(super) fn log_error(&mut self) -> Result<()> {
        let at = self.log.place(0)? << self.fs.sb.block_bits;
        // the block as it is on the disk: start and sequence number must stay
        let mut b = zeroed(self.bs())?;
        self.dev().read_at(at, &mut b)?;
        putb32(&mut b, 0x20, -5i32 as u32)?;
        if self.log.v3 {
            putb32(&mut b, 0xFC, 0)?;
            let c = crc32c(!0, sub(&b, 0, 1024)?);
            putb32(&mut b, 0xFC, c)?;
        }
        self.dev().write_at(at, &b)?;
        self.dev().flush()
    }

    /// Make every operation so far, and the file data written so far, durable.
    pub fn commit(&mut self) -> Result<()> {
        if self.dead {
            return Err(Error::ReadOnly);
        }
        if self.fs.dev.tx.is_empty() {
            return self.dev().flush().inspect_err(|_| self.dead = true);
        }
        let r = self.commit_tx();
        match r {
            // Nothing of it was written yet, so it can be tried again.
            Err(Error::NoMem) => r,
            Err(_) => {
                self.die();
                r
            }
            Ok(()) => r,
        }
    }

    fn commit_tx(&mut self) -> Result<()> {
        let (fb, fi, t) = (self.free_blocks, self.free_inodes, self.now.sec as u32);
        // the counters belong to the transaction; the one block more has its place (`cap` is a quarter of the ring)
        let (blk, _) = self.super_pos();
        self.log.cap += 1;
        let r = self.edit_super(|b| {
            put32(b, SB_FREE_LO, fb as u32)?;
            put32(b, SB_FREE_HI, (fb >> 32) as u32)?;
            put32(b, SB_FREE_INODES, fi)?;
            put32(b, SB_WTIME, t)
        });
        self.log.cap -= 1;
        let sb = self.fs.dev.op.remove(&blk);
        r?;
        self.fs.dev.tx.insert(blk, sb.ok_or(Error::Invalid)?);
        let bs = self.bs();
        let bits = self.fs.sb.block_bits;
        let mut buf = zeroed((32 << 10).max(bs))?;
        buf.truncate(buf.len() / bs * bs);
        let n = self.fs.dev.tx.len();
        let need = self.revoke.len().div_ceil(self.log.revokes_per_block(bs)) + n.div_ceil(self.log.tags_per_block(bs)) + n + 1;
        // One block stays free, so that a full ring and an empty one differ.
        if self.log.used + need as u64 >= self.log.last - self.log.first {
            self.checkpoint()?;
            if need as u64 >= self.log.last - self.log.first {
                return Err(Error::Corrupt("transaction larger than the journal"));
            }
        }
        let ring = &mut self.log;
        let mut out = Out { dev: &self.fs.dev.dev, bits, buf, n: 0, at: 0 };
        for part in self.revoke.chunks(ring.revokes_per_block(bs)) {
            let (wide, size) = (ring.wide, if ring.wide { 8 } else { 4 });
            let b = out.slot(ring)?;
            ring.header(b, REVOKE)?;
            putb32(b, 12, (16 + part.len() * size) as u32)?;
            for (i, r) in part.iter().enumerate() {
                if wide { put(b, 16 + i * 8, &r.to_be_bytes())? } else { putb32(b, 16 + i * 4, *r as u32)? }
            }
            ring.seal(b)?;
        }
        let mut left = self.fs.dev.tx.iter();
        let per = ring.tags_per_block(bs);
        let mut todo = n;
        while todo > 0 {
            let part = todo.min(per);
            todo -= part;
            let from = left.clone();
            let size = ring.tag_size();
            let uuid: [u8; 16] = bytes(&ring.sb, 0x30)?;
            let b = out.slot(ring)?;
            ring.header(b, DESCRIPTOR)?;
            let mut o = 12;
            for (i, (home, data)) in from.take(part).enumerate() {
                let esc = be32(data, 0)? == MAGIC;
                let flags = if esc { TAG_ESCAPE } else { 0 } | if i > 0 { TAG_SAME_UUID } else { 0 } | if i + 1 == part { TAG_LAST } else { 0 };
                putb32(b, o, *home as u32)?;
                let hi = (*home >> 32) as u32;
                if ring.v3 {
                    let c = crc32c(ring.seed, &ring.seq.to_be_bytes());
                    let c = if esc { crc32c(crc32c(c, &[0; 4]), data.get(4..).unwrap_or(&[])) } else { crc32c(c, data) };
                    putb32(b, o + 4, flags)?;
                    putb32(b, o + 8, hi)?;
                    putb32(b, o + 12, c)?;
                } else {
                    put(b, o + 6, &(flags as u16).to_be_bytes())?;
                    if ring.wide {
                        putb32(b, o + 8, hi)?;
                    }
                }
                o += size;
                if i == 0 {
                    put(b, o, &uuid)?;
                    o += 16;
                }
            }
            ring.seal(b)?;
            for (_, data) in left.by_ref().take(part) {
                let b = out.slot(ring)?;
                b.copy_from_slice(sub(data, 0, bs)?);
                if be32(b, 0)? == MAGIC {
                    putb32(b, 0, 0)?;
                }
            }
        }
        out.send()?;
        out.dev.flush()?;
        // a clock that went back must not make this transaction look older than the one before it
        ring.last_sec = ring.last_sec.max(self.now.sec.max(0) as u64);
        let (sec, nsec) = (ring.last_sec, self.now.nsec);
        let b = out.slot(ring)?;
        ring.header(b, COMMIT)?;
        put(b, 0x30, &sec.to_be_bytes())?;
        putb32(b, 0x38, nsec)?;
        if ring.v3 {
            let c = crc32c(ring.seed, b);
            putb32(b, 16, c)?;
        }
        out.send()?;
        out.dev.flush()?;
        ring.seq = ring.seq.wrapping_add(1);
        // committed; now the homes
        for (home, data) in &self.fs.dev.tx {
            out.room(*home)?.copy_from_slice(sub(data, 0, bs)?);
        }
        out.send()?;
        self.fs.dev.tx.clear();
        if !self.freed.is_empty() {
            self.freed.clear();
            self.free_gen += 1;
        }
        self.revoke.clear();
        Ok(())
    }
}
