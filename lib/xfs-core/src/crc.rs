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
