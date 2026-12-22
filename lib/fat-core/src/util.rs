//! Bounds-checked little-endian field reads and small allocation helpers.
use crate::error::{Error, Result};
use alloc::vec::Vec;

#[inline]
pub fn u16le(b: &[u8], o: usize) -> u16 {
    match b.get(o..o.wrapping_add(2)) {
        Some(s) => u16::from_le_bytes([s[0], s[1]]),
        None => 0,
    }
}
#[inline]
pub fn u32le(b: &[u8], o: usize) -> u32 {
    match b.get(o..o.wrapping_add(4)) {
        Some(s) => u32::from_le_bytes([s[0], s[1], s[2], s[3]]),
        None => 0,
    }
}
#[inline]
pub fn u64le(b: &[u8], o: usize) -> u64 {
    match b.get(o..o.wrapping_add(8)) {
        Some(s) => u64::from_le_bytes([s[0], s[1], s[2], s[3], s[4], s[5], s[6], s[7]]),
        None => 0,
    }
}
#[inline]
pub fn byte(b: &[u8], o: usize) -> u8 {
    b.get(o).copied().unwrap_or(0)
}

/// A zeroed Vec of `n` bytes, failing (instead of aborting) when memory is short or `n` is above `cap`.
pub fn zeroed(n: usize, cap: usize) -> Result<Vec<u8>> {
    if n > cap {
        return Err(Error::TooLarge);
    }
    let mut v = Vec::new();
    v.try_reserve_exact(n).map_err(|_| Error::NoMem)?;
    v.resize(n, 0);
    Ok(v)
}

/// Rotating 32-bit checksum used by the exFAT boot region and upcase table.
#[inline]
pub fn rot_sum32(sum: u32, b: u8) -> u32 {
    (sum << 31 | sum >> 1).wrapping_add(b as u32)
}
