//! Samsung LU28R55 (EDID 1.3, DTD0 3840x2160 594 MHz, 1 extension) through the
//! Linux-style read and mode selection (lane hdmiedid).
use super::edid::*;

const BASE_HEX: &str = "00 ff ff ff ff ff ff 00 4c 2d 18 10 00 00 00 00 1e 22 01 03 80 3f 24 78 2a c8 b5 ad 50 44 9e 25 0f 50 54 bf ef 80 71 4f 81 00 81 c0 81 80 95 00 a9 c0 b3 00 01 01 08 e8 00 30 f2 70 5a 80 b0 58 8a 00 78 68 21 00 00 1e 00 00 00 fd 00 28 3c 1e 87 3c 00 0a 20 20 20 20 20 20 00 00 00 fc 00 4c 55 32 38 52 35 35 0a 20 20 20 20 20 00 00 00 ff 00 30 30 30 30 30 30 30 30 30 30 0a 20 20 01 54";

fn fix(b: &mut [u8]) { let s = b[..127].iter().fold(0u8, |a, x| a.wrapping_add(*x)); b[127] = 0u8.wrapping_sub(s); }

fn base() -> Vec<u8> {
    let v: Vec<u8> = BASE_HEX.split_whitespace().map(|x| u8::from_str_radix(x, 16).unwrap()).collect();
    assert_eq!(v.len(), 128);
    assert!(checksum_ok(&v));
    v
}

/// Synthesized CEA-861 block: SVDs 16 (native), 4, 3, 95, 97; HDMI VSDB with one HDMI VIC.
fn cea() -> Vec<u8> {
    let mut b = vec![0u8; 128];
    b[0] = 2; b[1] = 3; b[3] = 0x40; // underscan-free, basic audio no
    let mut i = 4;
    let svd = [0x90u8, 4, 3, 95, 97];
    b[i] = 2 << 5 | svd.len() as u8; i += 1;
    b[i..i + svd.len()].copy_from_slice(&svd); i += svd.len();
    let vsdb = [0x03u8, 0x0c, 0x00, 0x10, 0x00, 0x00, 0x00, 0x20, 0x00, 0x20, 0x01];
    b[i] = 3 << 5 | vsdb.len() as u8; i += 1;
    b[i..i + vsdb.len()].copy_from_slice(&vsdb); i += vsdb.len();
    b[2] = i as u8;
    fix(&mut b);
    b
}

fn edid2() -> Vec<u8> { let mut v = base(); v.extend(cea()); v }

fn limit(m: &Mode) -> bool { m.clock_khz <= 300_000 }

#[test]
fn base_alone_leaves_only_what_fits() {
    let (v, dropped) = select(modes(&base()), limit);
    assert_eq!(dropped, 1, "594 MHz DTD dropped");
    assert!(v.is_empty()); // the bug: nothing but the noedid fallback remains
}

#[test]
fn read_all_reads_the_extension_block() {
    let e = edid2();
    let mut calls = vec![];
    let r = read_all(|b, out| { calls.push(b); out.copy_from_slice(&e[b * 128..b * 128 + 128]); Ok(()) }).unwrap();
    assert_eq!(r, e);
    assert_eq!(calls, vec![0, 1]);
}

#[test]
fn bad_extension_is_retried_then_dropped() {
    let e = edid2();
    let mut tries = 0;
    let r = read_all(|b, out| {
        out.copy_from_slice(&e[b * 128..b * 128 + 128]);
        if b == 1 { tries += 1; out[50] ^= 0xff; }
        Ok(())
    }).unwrap();
    assert_eq!(tries, 4);
    assert_eq!(r.len(), 128);
    assert_eq!(r[126], 0);
    assert!(checksum_ok(&r));
}

#[test]
fn bad_base_block_fails() {
    assert!(read_all(|_, out| { *out = [0u8; 128]; Ok(()) }).is_err());
}

#[test]
fn monitor_offers_1080p60_first() {
    let (v, dropped) = select(modes(&edid2()), limit);
    assert_eq!(dropped, 2, "base DTD0 and VIC 97 (594 MHz)");
    let m = &v[0];
    // Preferred over the limit: highest resolution that fits at its highest refresh = 4K30 (VIC 95).
    assert_eq!((m.h[0], m.v[0], m.vrefresh()), (3840, 2160, 30));
    assert!(m.preferred);
    assert_eq!(m.clock_khz, 297_000);
    assert!(v.iter().any(|m| (m.h[0], m.v[0], m.vrefresh(), m.clock_khz) == (1920, 1080, 60, 148_500)));
    assert!(v.iter().any(|m| (m.h[0], m.v[0], m.vrefresh()) == (1280, 720, 60)));
    assert!(v.iter().any(|m| (m.h[0], m.v[0], m.vrefresh()) == (720, 480, 60)));
    // HDMI VIC 1 == VIC 95 (deduplicated).
    assert_eq!(v.iter().filter(|m| m.h[0] == 3840).count(), 1);
    // VIC 16 timing exact.
    let m = v.iter().find(|m| m.h[0] == 1920).unwrap();
    assert_eq!((m.h, m.v, m.flags), ([1920, 2008, 2052, 2200], [1080, 1084, 1089, 1125], 5));
}

#[test]
fn ycbcr420_only_vics_are_excluded() {
    let mut c = cea();
    // Insert extended tag 14 block listing VIC 95 before the VSDB: rebuild.
    let mut b = vec![0u8; 128];
    b[0] = 2; b[1] = 3;
    let svd = [0x90u8, 4, 3, 95];
    let mut i = 4;
    b[i] = 2 << 5 | 4; i += 1; b[i..i + 4].copy_from_slice(&svd); i += 4;
    b[i] = 7 << 5 | 2; b[i + 1] = 14; b[i + 2] = 95; i += 3;
    b[2] = i as u8;
    fix(&mut b);
    c.copy_from_slice(&b);
    let mut e = base(); e.extend(c);
    let (v, _) = select(modes(&e), limit);
    assert!(v.iter().all(|m| m.h[0] != 3840), "{:?}", v);
    assert_eq!((v[0].h[0], v[0].v[0]), (1920, 1080)); // preferred = best that fits
}

/// A synthetic 1920x1080 eDP panel (DTD0 148.5 MHz, +/+ sync): no real panel's bytes.
fn panel_1080() -> Vec<u8> {
    let mut e = vec![0u8; 128];
    e[..8].copy_from_slice(&[0, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0]);
    e[18] = 1; e[19] = 4;
    let d: [u8; 18] = [0x02, 0x3a, 0x80, 0x18, 0x71, 0x38, 0x2d, 0x40, 0x58, 0x2c, 0x45, 0x00, 0xc4, 0x8e, 0x21, 0x00, 0x00, 0x1e];
    e[54..72].copy_from_slice(&d);
    fix(&mut e);
    e
}

#[test]
fn panel_preferred_matches_native() {
    let e = panel_1080();
    let m = panel_preferred(&e, 1920, 1080).expect("native match");
    assert_eq!((m.h[0], m.v[0], m.clock_khz, m.vrefresh()), (1920, 1080, 148_500, 60));
    assert!(panel_preferred(&e, 1366, 768).is_none(), "size differs from the pipe's mode");
    let mut bad = e.clone(); bad[100] ^= 1;
    assert!(panel_preferred(&bad, 1920, 1080).is_none(), "checksum");
    let mut hdr = e.clone(); hdr[1] = 0; fix(&mut hdr);
    assert!(panel_preferred(&hdr, 1920, 1080).is_none(), "header");
    assert!(panel_preferred(&e[..64], 1920, 1080).is_none());
}
