//! CRC32c (Castagnoli, reflected polynomial 0x82F63B78) as used by XFS metadata
//! (book: "Metadata Integrity"). The block is checksummed with the 4-byte CRC field treated as
//! zero; the result (init 0xffffffff, final inversion) is stored little endian in that field.

/// Plain CRC32c of `data` (init and final xor 0xffffffff).
pub use fscrc::crc32c_sum as crc32c;

fn crc32c_raw(c: u32, data: &[u8]) -> u32 {
    fscrc::crc32c(c, data)
}

/// Checksum of `buf` with the 4 bytes at `crc_off` read as zero.
pub fn cksum(buf: &[u8], crc_off: usize) -> u32 {
    if crc_off + 4 > buf.len() {
        return 0;
    }
    let mut c = crc32c_raw(!0, &buf[..crc_off]);
    c = crc32c_raw(c, &[0, 0, 0, 0]);
    c = crc32c_raw(c, &buf[crc_off + 4..]);
    !c
}

/// Checksum of `a` followed by `b` (as if joined), the 4 bytes at `crc_off` (inside `a`) read as zero.
/// Gives `cksum(&[a, b].concat(), crc_off)` without building the joined buffer.
pub fn cksum_parts(a: &[u8], b: &[u8], crc_off: usize) -> u32 {
    if crc_off + 4 > a.len() {
        return 0;
    }
    let mut c = crc32c_raw(!0, &a[..crc_off]);
    c = crc32c_raw(c, &[0, 0, 0, 0]);
    c = crc32c_raw(c, &a[crc_off + 4..]);
    c = crc32c_raw(c, b);
    !c
}

/// True when the stored (little endian) CRC at `crc_off` matches.
pub fn verify_cksum(buf: &[u8], crc_off: usize) -> bool {
    match buf.get(crc_off..crc_off + 4) {
        Some(s) => u32::from_le_bytes([s[0], s[1], s[2], s[3]]) == cksum(buf, crc_off),
        None => false,
    }
}

/// Write the checksum into `buf` at `crc_off` (write verifier half).
pub fn update_cksum(buf: &mut [u8], crc_off: usize) {
    let c = cksum(buf, crc_off);
    if let Some(s) = buf.get_mut(crc_off..crc_off + 4) {
        s.copy_from_slice(&c.to_le_bytes());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bytewise(data: &[u8]) -> u32 {
        let mut c = !0u32;
        for &b in data {
            c ^= b as u32;
            for _ in 0..8 {
                c = if c & 1 != 0 { (c >> 1) ^ 0x82F6_3B78 } else { c >> 1 };
            }
        }
        !c
    }

    #[test]
    fn slicing8_matches_bytewise_random() {
        let mut x = 0x1234_5678_9abc_def1u64;
        let mut next = move || {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x
        };
        let buf: alloc::vec::Vec<u8> = (0..4096 + 16).map(|_| next() as u8).collect();
        for len in 0..=4096usize {
            let off = (next() % 16) as usize;
            let s = &buf[off..off + len];
            assert_eq!(crc32c(s), bytewise(s), "len {len} off {off}");
        }
        assert_eq!(crc32c(b"123456789"), 0xE306_9283);
    }
}
