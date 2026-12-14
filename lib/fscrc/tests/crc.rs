use fscrc::*;

#[test]
fn known_vectors() {
    assert_eq!(crc32c_sum(b"123456789"), 0xE306_9283);
    assert_eq!(crc32c_sum(b""), 0);
    assert_eq!(!crc32c_sw(!0, b"123456789"), 0xE306_9283);
    // 32 zero bytes (iSCSI test vector)
    assert_eq!(crc32c_sum(&[0u8; 32]), 0x8A91_36AA);
}

#[test]
fn hw_equals_sw_random() {
    let mut x: u64 = 0x1234_5678_9abc_def1;
    let mut rnd = move || {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        x
    };
    let buf: Vec<u8> = (0..9000).map(|_| rnd() as u8).collect();
    for _ in 0..4000 {
        let off = (rnd() % 64) as usize;
        let len = (rnd() % 5000) as usize;
        let seed = rnd() as u32;
        let s = &buf[off..off + len];
        assert_eq!(crc32c(seed, s), crc32c_sw(seed, s), "off {off} len {len}");
    }
    assert_eq!(crc32c(!0, &buf[..4096]), crc32c_sw(!0, &buf[..4096]));
}
