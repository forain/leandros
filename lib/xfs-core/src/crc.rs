//! CRC32c (Castagnoli, reflected polynomial 0x82F63B78) as used by XFS metadata
//! (book: "Metadata Integrity"). The block is checksummed with the 4-byte CRC field treated as
//! zero; the result (init 0xffffffff, final inversion) is stored little endian in that field.

const fn make_table() -> [u32; 256] {
    let mut t = [0u32; 256];
    let mut i = 0;
    while i < 256 {
        let mut c = i as u32;
        let mut k = 0;
        while k < 8 {
            c = if c & 1 != 0 { (c >> 1) ^ 0x82F6_3B78 } else { c >> 1 };
            k += 1;
        }
        t[i] = c;
        i += 1;
    }
    t
}
/// Slicing-by-8 tables: `T[0]` is the plain byte table, `T[k][i]` the CRC of byte `i` followed by `k` zero bytes.
const fn make_tables() -> [[u32; 256]; 8] {
    let mut t = [[0u32; 256]; 8];
    t[0] = make_table();
    let mut k = 1;
    while k < 8 {
        let mut i = 0;
        while i < 256 {
            let p = t[k - 1][i];
            t[k][i] = (p >> 8) ^ t[0][(p & 0xff) as usize];
            i += 1;
        }
        k += 1;
    }
    t
}
static TABLES: [[u32; 256]; 8] = make_tables();

/// Plain CRC32c of `data` (init and final xor 0xffffffff).
pub fn crc32c(data: &[u8]) -> u32 {
    !crc32c_raw(!0, data)
}

fn crc32c_raw(mut c: u32, data: &[u8]) -> u32 {
    let t = &TABLES;
    let mut chunks = data.chunks_exact(8);
    for ch in &mut chunks {
        let lo = u32::from_le_bytes([ch[0], ch[1], ch[2], ch[3]]) ^ c;
        let hi = u32::from_le_bytes([ch[4], ch[5], ch[6], ch[7]]);
        c = t[7][(lo & 0xff) as usize] ^ t[6][((lo >> 8) & 0xff) as usize] ^ t[5][((lo >> 16) & 0xff) as usize] ^ t[4][(lo >> 24) as usize]
            ^ t[3][(hi & 0xff) as usize] ^ t[2][((hi >> 8) & 0xff) as usize] ^ t[1][((hi >> 16) & 0xff) as usize] ^ t[0][(hi >> 24) as usize];
    }
    for &b in chunks.remainder() {
        c = t[0][((c ^ b as u32) & 0xff) as usize] ^ (c >> 8);
    }
    c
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

#[cfg(test)]
mod tests {
    use super::*;

    fn bytewise(data: &[u8]) -> u32 {
        let mut c = !0u32;
        for &b in data {
            c = TABLES[0][((c ^ b as u32) & 0xff) as usize] ^ (c >> 8);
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
