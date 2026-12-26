//! What a boot takes from the RAM of the boot before (`kernel/src/keptlog.rs`), and what it must not.
use super::keptlog::*;

/// Bit by bit, not the kernel's table.
fn crc(c: u32, b: &[u8]) -> u32 {
    let mut c = !c;
    for &x in b {
        c ^= x as u32;
        for _ in 0..8 { c = if c & 1 != 0 { 0xEDB8_8320 ^ (c >> 1) } else { c >> 1 }; }
    }
    !c
}

fn put(area: &mut [u8], slot: usize, seq: u32, kind: Kind, text: &[u8]) {
    let s = &mut area[slot * SLOT..][..SLOT];
    open(s);
    s[HDR..HDR + text.len()].copy_from_slice(text);
    seal(s, seq, kind, text.len(), crc);
}

fn noise(n: usize, mut x: u64) -> Vec<u8> {
    (0..n).map(|_| { x ^= x << 13; x ^= x >> 7; x ^= x << 17; x as u8 }).collect()
}

#[test]
fn the_younger_record_is_taken() {
    let mut a = noise(AREA, 1);
    put(&mut a, 1, 1, Kind::Shutdown, b"first\n");
    assert_eq!(newest(&a, crc), Some(Record { seq: 1, kind: Kind::Shutdown, text: b"first\n" }));
    put(&mut a, 0, 2, Kind::Panic, b"second\n");
    assert_eq!(newest(&a, crc), Some(Record { seq: 2, kind: Kind::Panic, text: b"second\n" }));
    put(&mut a, 1, 3, Kind::Panic, &[b'x'; CAP]);
    assert_eq!(newest(&a, crc).map(|r| (r.seq, r.text.len())), Some((3, CAP)));
    // The number may wrap.
    put(&mut a, 0, u32::MAX, Kind::Panic, b"old");
    put(&mut a, 1, 0, Kind::Panic, b"new");
    assert_eq!(newest(&a, crc).unwrap().text, b"new");
}

#[test]
fn garbage_is_no_record() {
    assert_eq!(newest(&vec![0; AREA], crc), None);
    assert_eq!(newest(&vec![0xff; AREA], crc), None);
    for seed in 1..200 {
        let mut a = noise(AREA, seed);
        assert_eq!(newest(&a, crc), None);
        // Even with a good magic: any length, any kind.
        for s in 0..2 { a[s * SLOT..][..8].copy_from_slice(b"LOSKEPT1"); }
        assert_eq!(newest(&a, crc), None);
    }
}

#[test]
fn a_length_or_kind_out_of_range_is_refused_with_a_good_checksum() {
    for (at, v) in [(12, CAP as u32 + 1), (12, u32::MAX), (12, u32::MAX - 63), (16, 0), (16, 3)] {
        let mut a = vec![0; AREA];
        put(&mut a, 0, 1, Kind::Panic, b"text");
        a[at..at + 4].copy_from_slice(&v.to_le_bytes());
        let len = (u32::from_le_bytes(a[12..16].try_into().unwrap()) as usize).min(AREA - HDR);
        let sum = crc(crc(0, &a[..20]), &a[HDR..HDR + len]);
        a[20..24].copy_from_slice(&sum.to_le_bytes());
        assert_eq!(newest(&a, crc), None, "offset {at} value {v}");
    }
}

#[test]
fn every_flipped_bit_is_seen() {
    let mut a = vec![0; AREA];
    put(&mut a, 0, 7, Kind::Panic, b"panicked at");
    for bit in (0..24 * 8).chain(HDR * 8..(HDR + 11) * 8) {
        a[bit / 8] ^= 1 << (bit % 8);
        assert_eq!(newest(&a, crc), None, "bit {bit}");
        a[bit / 8] ^= 1 << (bit % 8);
    }
    assert!(newest(&a, crc).is_some());
}

#[test]
fn a_cut_area_never_reads_past_its_end() {
    let mut a = vec![0; AREA];
    put(&mut a, 0, 1, Kind::Shutdown, &[b'a'; 100]);
    put(&mut a, 1, 2, Kind::Panic, &[b'b'; 100]);
    for n in 0..AREA {
        let want = if n >= SLOT + HDR + 100 { Some(2) } else if n >= HDR + 100 { Some(1) } else { None };
        assert_eq!(newest(&a[..n], crc).map(|r| r.seq), want, "{n} bytes");
    }
}

/// The reset came in the middle of a write: the record before it is still there.
#[test]
fn a_half_written_record_leaves_the_older_one() {
    let mut a = vec![0; AREA];
    put(&mut a, 0, 4, Kind::Panic, &[b'o'; 5000]);
    put(&mut a, 1, 3, Kind::Panic, &[b'p'; 5000]);
    let before = a.clone();
    put(&mut a, 1, 5, Kind::Panic, &[b'q'; 5000]);
    let after = a.clone();
    assert_eq!(newest(&after, crc).unwrap().seq, 5);
    // Header first or text first, up to any byte.
    for n in (0..HDR + 5000).step_by(7).chain(0..24) {
        let mut h = before.clone();
        h[SLOT..SLOT + n].copy_from_slice(&after[SLOT..SLOT + n]);
        let mut t = after.clone();
        t[SLOT..SLOT + n].copy_from_slice(&before[SLOT..SLOT + n]);
        for (what, x) in [("header first", &h), ("text first", &t)] {
            let r = newest(x, crc).unwrap();
            assert!(r.seq == 4 || x[SLOT..] == before[SLOT..] || x[SLOT..] == after[SLOT..], "{what}, {n} bytes: {}", r.seq);
        }
    }
}

/// Read once: the area is wiped, and a record that was opened again is gone.
#[test]
fn stale_records_do_not_come_back() {
    let mut a = vec![0; AREA];
    put(&mut a, 0, 1, Kind::Panic, b"old");
    open(&mut a[..SLOT]);
    assert_eq!(newest(&a, crc), None);
    put(&mut a, 0, 1, Kind::Panic, b"old");
    a.fill(0);
    assert_eq!(newest(&a, crc), None);
}

#[test]
fn only_printable_bytes_leave() {
    for b in 0..=255u8 {
        let p = printable(b);
        assert!(p == b'\n' || p == b'\t' || (0x20..0x7f).contains(&p));
        if (0x20..0x7f).contains(&b) { assert_eq!(p, b); }
    }
    assert_eq!(printable(0x1b), b'?');
}
