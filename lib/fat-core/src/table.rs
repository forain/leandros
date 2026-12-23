//! Changes of the file allocation table and of the exFAT allocation bitmap: a window that is read, changed and written back
//! sector by sector, to every copy. Nothing of it stays in memory, so freeing or linking a file of any length needs none.
use crate::dev::BlockDevMut;
use crate::error::{Error, Result};
use crate::fat::{FatGeometry, FatType};

/// Where a table lives.
#[derive(Clone, Copy)]
pub struct Region {
    pub off: u64,
    pub len: u64,
    /// Distance to the second copy, when there is one that is kept equal.
    pub mirror: Option<u64>,
}

pub struct Window<'a, D> {
    dev: &'a D,
    ss: usize,
    r: Region,
    buf: &'a mut [u8],
    /// Offset in the region of the bytes held and their number.
    at: u64,
    have: usize,
    /// Changed bytes of the window.
    lo: usize,
    hi: usize,
}

impl<'a, D: BlockDevMut> Window<'a, D> {
    /// `buf` is a multiple of the sector size `ss` long.
    pub fn new(dev: &'a D, ss: usize, r: Region, buf: &'a mut [u8]) -> Self {
        Window { dev, ss, r, buf, at: 0, have: 0, lo: usize::MAX, hi: 0 }
    }
    fn load(&mut self, off: u64) -> Result<usize> {
        if off >= self.r.len {
            return Err(Error::OutOfRange);
        }
        if self.have == 0 || off < self.at || off >= self.at + self.have as u64 {
            self.flush()?;
            let w = self.buf.len() as u64;
            let at = off / w * w;
            let n = w.min(self.r.len - at) as usize;
            self.have = 0;
            self.dev.read_at(self.r.off + at, self.buf.get_mut(..n).ok_or(Error::OutOfRange)?)?;
            self.at = at;
            self.have = n;
        }
        Ok((off - self.at) as usize)
    }
    /// Replace the bits of `mask` in the little-endian word at byte `off` of the region.
    pub fn set(&mut self, off: u64, val: u32, mask: u32) -> Result<()> {
        for (i, (v, m)) in val.to_le_bytes().iter().zip(mask.to_le_bytes()).enumerate() {
            if m == 0 {
                continue;
            }
            let p = self.load(off + i as u64)?;
            let b = self.buf.get_mut(p).ok_or(Error::OutOfRange)?;
            *b = *b & !m | v & m;
            self.lo = self.lo.min(p);
            self.hi = self.hi.max(p + 1);
        }
        Ok(())
    }
    /// Write what changed.
    pub fn flush(&mut self) -> Result<()> {
        if self.lo < self.hi {
            let (a, b) = (self.lo / self.ss * self.ss, self.hi.div_ceil(self.ss) * self.ss);
            let d = self.buf.get(a..b.min(self.have)).ok_or(Error::OutOfRange)?;
            let to = self.r.off + self.at + a as u64;
            self.dev.write_at(to, d)?;
            if let Some(m) = self.r.mirror {
                self.dev.write_at(to + m, d)?;
            }
        }
        self.lo = usize::MAX;
        self.hi = 0;
        Ok(())
    }
}

/// Where the FAT entry of cluster `c` is, and its value `v` (`None` = end of chain) as (byte offset, word, mask).
pub fn fat_word(t: FatType, c: u32, v: Option<u32>) -> (u64, u32, u32) {
    let c64 = c as u64;
    match t {
        FatType::Fat12 => {
            let v = v.unwrap_or(0xfff) & 0xfff;
            let off = c64 + c64 / 2;
            if c & 1 == 0 { (off, v, 0x0fff) } else { (off, v << 4, 0xfff0) }
        }
        FatType::Fat16 => (c64 * 2, v.unwrap_or(0xffff) & 0xffff, 0xffff),
        // the top four bits are not ours
        FatType::Fat32 => (c64 * 4, v.unwrap_or(0x0fff_ffff) & 0x0fff_ffff, 0x0fff_ffff),
    }
}

/// The FAT to change: copy 0 with its mirror, or only the active copy when mirroring is off.
pub fn fat_region(g: &FatGeometry, mirrored: bool) -> Region {
    Region { off: g.fat_off, len: g.fat_bytes(), mirror: (mirrored && g.num_fats == 2).then(|| g.fat_bytes()) }
}
