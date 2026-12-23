//! Bounds-checked field access: a read outside the slice is `Corrupt`, never a panic.
use alloc::vec::Vec;

use crate::error::{Error, Result};

const SHORT: Error = Error::Corrupt("field outside its structure");

pub fn bytes<const N: usize>(b: &[u8], o: usize) -> Result<[u8; N]> {
    let end = o.checked_add(N).ok_or(SHORT)?;
    b.get(o..end).and_then(|s| s.try_into().ok()).ok_or(SHORT)
}
pub fn u8_at(b: &[u8], o: usize) -> Result<u8> { b.get(o).copied().ok_or(SHORT) }
pub fn le16(b: &[u8], o: usize) -> Result<u16> { Ok(u16::from_le_bytes(bytes(b, o)?)) }
pub fn le32(b: &[u8], o: usize) -> Result<u32> { Ok(u32::from_le_bytes(bytes(b, o)?)) }
pub fn be16(b: &[u8], o: usize) -> Result<u16> { Ok(u16::from_be_bytes(bytes(b, o)?)) }
pub fn be32(b: &[u8], o: usize) -> Result<u32> { Ok(u32::from_be_bytes(bytes(b, o)?)) }
pub fn sub(b: &[u8], o: usize, len: usize) -> Result<&[u8]> { b.get(o..o.checked_add(len).ok_or(SHORT)?).ok_or(SHORT) }

pub fn wr<'a>(b: &'a mut [u8], o: usize, len: usize) -> Result<&'a mut [u8]> { b.get_mut(o..o.checked_add(len).ok_or(SHORT)?).ok_or(SHORT) }
pub fn put(b: &mut [u8], o: usize, v: &[u8]) -> Result<()> {
    wr(b, o, v.len())?.copy_from_slice(v);
    Ok(())
}
pub fn put16(b: &mut [u8], o: usize, v: u16) -> Result<()> { put(b, o, &v.to_le_bytes()) }
pub fn put32(b: &mut [u8], o: usize, v: u32) -> Result<()> { put(b, o, &v.to_le_bytes()) }
pub fn putb32(b: &mut [u8], o: usize, v: u32) -> Result<()> { put(b, o, &v.to_be_bytes()) }

/// A zeroed buffer; the caller bounds `n`.
pub fn zeroed(n: usize) -> Result<Vec<u8>> {
    let mut v = Vec::new();
    v.try_reserve_exact(n).map_err(|_| Error::NoMem)?;
    v.resize(n, 0);
    Ok(v)
}
pub fn copied(s: &[u8]) -> Result<Vec<u8>> {
    let mut v = Vec::new();
    v.try_reserve_exact(s.len()).map_err(|_| Error::NoMem)?;
    v.extend_from_slice(s);
    Ok(v)
}
pub fn push<T>(v: &mut Vec<T>, x: T) -> Result<()> {
    v.try_reserve(1).map_err(|_| Error::NoMem)?;
    v.push(x);
    Ok(())
}
