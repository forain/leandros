//! Bounded MSB-first bit reader with Exp-Golomb support.
use crate::{Error, Result};

/// Bit reader over an RBSP (emulation prevention already removed).
/// Every read is bounds-checked and fails with [`Error::Overrun`].
#[derive(Clone, Copy, Debug)]
pub struct BitReader<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> BitReader<'a> {
    /// Start reading at bit 0 of `data`.
    pub const fn new(data: &'a [u8]) -> Self {
        BitReader { data, pos: 0 }
    }
    /// Current bit position.
    pub fn bit_pos(&self) -> usize {
        self.pos
    }
    /// Remaining bits.
    pub fn bits_left(&self) -> usize {
        self.data.len().saturating_mul(8).saturating_sub(self.pos)
    }
    /// True when the position is on a byte boundary.
    pub fn is_byte_aligned(&self) -> bool {
        self.pos & 7 == 0
    }
    /// Current byte position (rounded down).
    pub fn byte_pos(&self) -> usize {
        self.pos >> 3
    }
    /// Read one bit.
    pub fn bit(&mut self) -> Result<u32> {
        let b = *self.data.get(self.pos >> 3).ok_or(Error::Overrun)?;
        let sh = 7 - (self.pos & 7);
        self.pos += 1;
        Ok(u32::from((b >> sh) & 1))
    }
    /// Read a one-bit flag.
    pub fn flag(&mut self) -> Result<bool> {
        Ok(self.bit()? != 0)
    }
    /// `u(n)` for n <= 32.
    pub fn u(&mut self, n: u32) -> Result<u32> {
        if n > 32 {
            return Err(Error::Invalid);
        }
        if self.bits_left() < n as usize {
            return Err(Error::Overrun);
        }
        let mut v: u64 = 0;
        for _ in 0..n {
            v = (v << 1) | u64::from(self.bit()?);
        }
        Ok(v as u32)
    }
    /// Skip `n` bits.
    pub fn skip(&mut self, n: usize) -> Result<()> {
        if self.bits_left() < n {
            return Err(Error::Overrun);
        }
        self.pos += n;
        Ok(())
    }
    /// `ue(v)`; values above 2^32-2 are rejected.
    pub fn ue(&mut self) -> Result<u32> {
        let mut lz = 0u32;
        while self.bit()? == 0 {
            lz += 1;
            if lz >= 32 {
                return Err(Error::Invalid);
            }
        }
        if lz == 0 {
            return Ok(0);
        }
        let suffix = u64::from(self.u(lz)?);
        let v = (1u64 << lz) - 1 + suffix;
        u32::try_from(v).map_err(|_| Error::Invalid)
    }
    /// `ue(v)` validated against an inclusive maximum.
    pub fn ue_max(&mut self, max: u32) -> Result<u32> {
        let v = self.ue()?;
        if v > max {
            Err(Error::Invalid)
        } else {
            Ok(v)
        }
    }
    /// `se(v)`; values not representable in i32 are rejected.
    pub fn se(&mut self) -> Result<i32> {
        let k = i64::from(self.ue()?);
        let mag = (k + 1) >> 1;
        let v = if k & 1 == 1 { mag } else { -mag };
        i32::try_from(v).map_err(|_| Error::Invalid)
    }
    /// `se(v)` validated against an inclusive range.
    pub fn se_range(&mut self, min: i32, max: i32) -> Result<i32> {
        let v = self.se()?;
        if v < min || v > max {
            Err(Error::Invalid)
        } else {
            Ok(v)
        }
    }
    /// `more_rbsp_data()`: true if payload bits remain before the rbsp_trailing_bits.
    pub fn more_rbsp_data(&self) -> bool {
        let mut last = self.data.len();
        while last > 0 {
            match self.data.get(last - 1) {
                Some(0) => last -= 1,
                _ => break,
            }
        }
        if last == 0 {
            return false;
        }
        let b = self.data.get(last - 1).copied().unwrap_or(0);
        let stop = (last - 1) * 8 + 7 - b.trailing_zeros() as usize;
        self.pos < stop
    }
    /// Consume `byte_alignment()` / `rbsp_trailing_bits()`: a one bit then zeros to
    /// the byte boundary.
    pub fn byte_alignment(&mut self) -> Result<()> {
        if self.bit()? != 1 {
            return Err(Error::Invalid);
        }
        while !self.is_byte_aligned() {
            if self.bit()? != 0 {
                return Err(Error::Invalid);
            }
        }
        Ok(())
    }
}
