//! Endian-safe, bounds-checked field readers. On-disk XFS is big endian except for the CRC
//! fields (little endian). Out-of-range reads yield 0; callers validate lengths up front
//! (every parser checks its minimum size first), so this never panics.

#[inline]
pub fn be16(b: &[u8], o: usize) -> u16 {
    match b.get(o..o + 2) {
        Some(s) => u16::from_be_bytes([s[0], s[1]]),
        None => 0,
    }
}
#[inline]
pub fn be32(b: &[u8], o: usize) -> u32 {
    match b.get(o..o + 4) {
        Some(s) => u32::from_be_bytes([s[0], s[1], s[2], s[3]]),
        None => 0,
    }
}
#[inline]
pub fn be64(b: &[u8], o: usize) -> u64 {
    match b.get(o..o + 8) {
        Some(s) => u64::from_be_bytes([s[0], s[1], s[2], s[3], s[4], s[5], s[6], s[7]]),
        None => 0,
    }
}
#[inline]
pub fn le32(b: &[u8], o: usize) -> u32 {
    match b.get(o..o + 4) {
        Some(s) => u32::from_le_bytes([s[0], s[1], s[2], s[3]]),
        None => 0,
    }
}
#[inline]
pub fn u8at(b: &[u8], o: usize) -> u8 {
    b.get(o).copied().unwrap_or(0)
}
#[inline]
pub fn uuid(b: &[u8], o: usize) -> [u8; 16] {
    let mut u = [0u8; 16];
    if let Some(s) = b.get(o..o + 16) {
        u.copy_from_slice(s);
    }
    u
}
/// Sub-slice that returns an empty slice when out of range.
#[inline]
pub fn sub(b: &[u8], o: usize, len: usize) -> &[u8] {
    match o.checked_add(len).and_then(|e| b.get(o..e)) {
        Some(s) => s,
        None => &[],
    }
}
