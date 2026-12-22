//! SMBIOS parsing with synthetic tables (fake values only).
use boot::dmi::*;

fn st(ty: u8, formatted: &[u8], strs: &[&str]) -> Vec<u8> {
    let mut v = vec![ty, (formatted.len() + 4) as u8, 0, 0];
    v.extend_from_slice(formatted);
    if strs.is_empty() { v.extend_from_slice(&[0, 0]); }
    for s in strs { v.extend_from_slice(s.as_bytes()); v.push(0); }
    if !strs.is_empty() { v.push(0); }
    v
}

fn table() -> Vec<u8> {
    let mut t = vec![];
    // type 0: vendor=1 version=2 (start seg) date=3
    let mut b0 = vec![0u8; 0x18 - 4];
    b0[0] = 1; b0[1] = 2; b0[4] = 3;
    b0[0x14 - 4] = 1; b0[0x15 - 4] = 7; b0[0x16 - 4] = 0xFF; b0[0x17 - 4] = 0xFF;
    t.extend(st(0, &b0, &["TestVendor", "  1.2.3 ", "01/02/2020"]));
    // type 1: mfr=1 prod=2 ver=3 serial=4 uuid wake sku=5 family=6
    let mut b1 = vec![0u8; 0x1b - 4];
    b1[0] = 1; b1[1] = 2; b1[2] = 3; b1[3] = 4;
    let uuid: [u8; 16] = [0x78, 0x56, 0x34, 0x12, 0xbc, 0x9a, 0xf0, 0xde, 0x01, 0x23, 0x45, 0x67, 0x89, 0xab, 0xcd, 0xef];
    b1[4..20].copy_from_slice(&uuid);
    b1[0x19 - 4] = 5; b1[0x1a - 4] = 6;
    t.extend(st(1, &b1, &["FakeCo", "Fake Model", "v1", "TESTSERIAL0001", "SKU-1", "FakeFamily"]));
    let mut b2 = vec![0u8; 8 - 4 + 1];
    b2[0] = 1; b2[1] = 2; b2[2] = 0; b2[3] = 3; b2[4] = 0;
    t.extend(st(2, &b2, &["BoardCo", "BoardName", "BSERIAL"]));
    let mut b3 = vec![0u8; 9 - 4 + 1];
    b3[0] = 1; b3[1] = 0x8A; b3[2] = 0; b3[3] = 2;
    t.extend(st(3, &b3, &["ChassisCo", "CSERIAL"]));
    t.extend(st(4, &[0; 4], &["ignored"]));
    t.extend(st(127, &[], &[]));
    t
}

#[test]
fn fields_and_uuid() {
    let d = parse(0x0308, &table());
    assert_eq!(d.field(BIOS_VENDOR), Some(&b"TestVendor"[..]));
    assert_eq!(d.field(BIOS_VERSION), Some(&b"1.2.3"[..])); // trimmed
    assert_eq!(d.field(BIOS_DATE), Some(&b"01/02/2020"[..]));
    assert_eq!(d.bios_rel, Some((1, 7)));
    assert_eq!(d.ec_rel, None);
    assert_eq!(d.field(SYS_VENDOR), Some(&b"FakeCo"[..]));
    assert_eq!(d.field(PRODUCT_NAME), Some(&b"Fake Model"[..]));
    assert_eq!(d.field(PRODUCT_SERIAL), Some(&b"TESTSERIAL0001"[..]));
    assert_eq!(d.field(PRODUCT_SKU), Some(&b"SKU-1"[..]));
    assert_eq!(d.field(PRODUCT_FAMILY), Some(&b"FakeFamily"[..]));
    assert_eq!(d.field(BOARD_VENDOR), Some(&b"BoardCo"[..]));
    assert_eq!(d.field(BOARD_VERSION), Some(&b""[..])); // string index 0 = empty but present
    assert_eq!(d.field(BOARD_SERIAL), Some(&b"BSERIAL"[..]));
    assert_eq!(d.field(CHASSIS_VENDOR), Some(&b"ChassisCo"[..]));
    assert_eq!(d.chassis_type, Some(0x0A));
    assert_eq!(d.field(CHASSIS_SERIAL), Some(&b"CSERIAL"[..]));
    let mut u = [0u8; 36];
    assert!(d.uuid_text(&mut u));
    assert_eq!(&u, b"12345678-9ABC-DEF0-0123-456789ABCDEF");
    // SMBIOS < 2.6: plain big-endian order
    let old = parse(0x0205, &table());
    assert!(old.uuid_text(&mut u));
    assert_eq!(&u, b"78563412-BC9A-F0DE-0123-456789ABCDEF");
}

#[test]
fn short_structures_hide_fields() {
    let mut t = st(1, &[1, 2], &["A", "B"]); // formatted area ends before the version
    t.extend(st(127, &[], &[]));
    let d = parse(0x0300, &t);
    assert_eq!(d.field(SYS_VENDOR), Some(&b"A"[..]));
    assert_eq!(d.field(PRODUCT_SERIAL), None);
    assert_eq!(d.field(PRODUCT_SKU), None);
    assert!(d.uuid.is_none());
    assert_eq!(d.field(BIOS_VENDOR), None);
}

/// Make the bytes of `b` sum to 0, with the checksum at `at`.
fn seal(b: &mut [u8], at: usize) {
    b[at] = 0;
    b[at] = b.iter().fold(0u8, |a, x| a.wrapping_add(*x)).wrapping_neg();
}

#[test]
fn entry_points() {
    let mut e3 = vec![0u8; 24];
    e3[..5].copy_from_slice(b"_SM3_");
    e3[6] = 24; e3[7] = 3; e3[8] = 4;
    e3[12..16].copy_from_slice(&0x200u32.to_le_bytes());
    e3[16..24].copy_from_slice(&0x7000_0000u64.to_le_bytes());
    assert_eq!(entry(&e3), None, "no checksum");
    seal(&mut e3, 5);
    assert_eq!(entry(&e3), Some((0x0304, 0x7000_0000, 0x200)));
    let mut e2 = vec![0u8; 31];
    e2[..4].copy_from_slice(b"_SM_");
    e2[5] = 31; e2[6] = 2; e2[7] = 8;
    e2[16..21].copy_from_slice(b"_DMI_");
    e2[22..24].copy_from_slice(&0x100u16.to_le_bytes());
    e2[24..28].copy_from_slice(&0x1000u32.to_le_bytes());
    seal(&mut e2, 4);
    assert_eq!(entry(&e2), None, "no checksum over the _DMI_ part");
    seal(&mut e2[16..], 5);
    seal(&mut e2, 4);
    assert_eq!(entry(&e2), Some((0x0208, 0x1000, 0x100)));
    assert_eq!(entry(&[0u8; 32]), None);
}

#[test]
fn blob_roundtrip_and_malformed() {
    let d = parse(0x0308, &table());
    let mut buf = [0u8; BLOB_MAX];
    let n = d.encode(&mut buf);
    let r = Dmi::decode(&buf[..n]).expect("decodes");
    assert_eq!(r.ver, d.ver);
    assert_eq!(r.uuid, d.uuid);
    assert_eq!(r.chassis_type, d.chassis_type);
    assert_eq!(r.bios_rel, d.bios_rel);
    assert_eq!(r.ec_rel, d.ec_rel);
    for f in 0..NFIELDS { assert_eq!(r.field(f), d.field(f)); }
    // Truncated at every length: never panics, never half-decodes.
    for k in 0..n { assert!(Dmi::decode(&buf[..k]).is_none(), "len {k}"); }
}
