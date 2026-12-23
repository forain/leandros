//! The three checksums of the format. All are raw updates: the caller passes the seed, nothing is inverted at the end.
pub use fscrc::crc32c;

/// CRC-16 (polynomial 0x8005, reflected) of the group descriptors of `uninit_bg` volumes.
pub fn crc16(mut c: u16, data: &[u8]) -> u16 {
    for b in data {
        c ^= *b as u16;
        for _ in 0..8 {
            c = if c & 1 != 0 { (c >> 1) ^ 0xA001 } else { c >> 1 };
        }
    }
    c
}

const fn be_table() -> [u32; 256] {
    let mut t = [0u32; 256];
    let mut i = 0;
    while i < 256 {
        let mut c = (i as u32) << 24;
        let mut k = 0;
        while k < 8 {
            c = if c & 0x8000_0000 != 0 { (c << 1) ^ 0x04C1_1DB7 } else { c << 1 };
            k += 1;
        }
        t[i] = c;
        i += 1;
    }
    t
}
static BE: [u32; 256] = be_table();

/// CRC-32, most significant bit first: the transaction checksum of old (`COMPAT_CHECKSUM`) journals.
pub fn crc32_be(mut c: u32, data: &[u8]) -> u32 {
    for b in data {
        c = (c << 8) ^ BE[((c >> 24) as u8 ^ *b) as usize];
    }
    c
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn known_answers() {
        assert_eq!(crc16(0, b"123456789"), 0xBB3D);
        assert_eq!(!crc32_be(!0, b"123456789"), 0xFC89_1918); // CRC-32/BZIP2
        assert_eq!(!crc32c(!0, b"123456789"), 0xE306_9283);
    }
}
