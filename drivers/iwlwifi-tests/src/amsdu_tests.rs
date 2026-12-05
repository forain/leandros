//! TX A-MSDU framing (iwl_agg): subframe layout, padding, length limits.

use crate::iwl_agg::*;
use crate::wifi_frame as wf;

fn eth(n: usize, et: u16, tag: u8) -> Vec<u8> {
    let mut v = vec![0x11, 0x22, 0x33, 0x44, 0x55, tag, 0xa1, 0xa2, 0xa3, 0xa4, 0xa5, tag];
    v.extend_from_slice(&et.to_be_bytes());
    v.extend(core::iter::repeat(tag).take(n));
    v
}

#[test]
fn max_len_from_caps() {
    assert_eq!(amsdu_max_len(Some(0), None), 3839);
    assert_eq!(amsdu_max_len(Some(1 << 11), None), 3839); // bounded by firmware
    assert_eq!(amsdu_max_len(Some(0), Some(0)), 3839);
    assert_eq!(amsdu_max_len(Some(0), Some(2)), 3839);
    assert_eq!(amsdu_max_len(None, None), 0);
}

#[test]
fn eligibility() {
    assert!(amsdu_eligible(&eth(10, 0x0800, 1)));
    assert!(!amsdu_eligible(&eth(10, 0x888e, 1))); // EAPOL
    assert!(!amsdu_eligible(&eth(10, 0x0100, 1))); // 802.3 length
    assert!(!amsdu_eligible(&[0u8; 13]));
}

#[test]
fn layout_and_padding() {
    let mut b = AmsduBuf::default();
    assert!(b.push(&eth(11, 0x0800, 1), 3839, 5)); // sub = 14+8+11 = 33 -> pad to 36
    assert!(b.push(&eth(20, 0x0806, 2), 3839, 5));
    assert_eq!(b.n, 2);
    assert_eq!(b.body.len(), 36 + 14 + 8 + 20);
    // Subframe 1.
    assert_eq!(&b.body[0..6], &[0x11, 0x22, 0x33, 0x44, 0x55, 1]);
    assert_eq!(u16::from_be_bytes([b.body[12], b.body[13]]), 8 + 11);
    assert_eq!(&b.body[14..20], &[0xaa, 0xaa, 0x03, 0, 0, 0]);
    assert_eq!(&b.body[20..22], &0x0800u16.to_be_bytes());
    assert_eq!(&b.body[33..36], &[0, 0, 0]);
    // Subframe 2 starts dword aligned.
    assert_eq!(&b.body[36..42], &[0x11, 0x22, 0x33, 0x44, 0x55, 2]);
    assert_eq!(u16::from_be_bytes([b.body[48], b.body[49]]), 8 + 20);
    // No trailing pad on the last subframe.
    assert_eq!(*b.body.last().unwrap(), 2);
}

#[test]
fn round_trips_through_the_receiver() {
    let mut b = AmsduBuf::default();
    let frames = [eth(11, 0x0800, 1), eth(40, 0x86dd, 2), eth(3, 0x0806, 3)];
    for f in &frames { assert!(b.push(f, 3839, 0)); }
    // A QoS data header (26 bytes) with the A-MSDU bit, then the body.
    let mut mpdu = vec![0u8; 26];
    mpdu[0] = 0x88; mpdu[1] = 0x01; mpdu[24] = QOS_AMSDU_PRESENT;
    mpdu.extend_from_slice(&b.body);
    assert!(wf::is_amsdu(&mpdu));
    let mut got: Vec<Vec<u8>> = Vec::new();
    let n = wf::amsdu_to_ethernet(&mpdu, 0, 0, &mut |e| got.push(e.to_vec()));
    assert_eq!(n, 3);
    for (g, f) in got.iter().zip(frames.iter()) { assert_eq!(g, f); }
}

#[test]
fn length_limit_and_count() {
    let mut b = AmsduBuf::default();
    let big = eth(1500, 0x0800, 1); // sub = 1522
    assert!(b.push(&big, 3839, 0));
    assert!(b.push(&big, 3839, 0)); // 1524 + 1522 = 3046
    assert!(!b.push(&big, 3839, 0)); // 3048 + 1522 > 3839
    assert_eq!(b.n, 2);
    assert!(b.body.len() <= 3839);
    // Count cap.
    let mut c = AmsduBuf::default();
    for i in 0..AMSDU_MAX_SUBFRAMES { assert!(c.push(&eth(4, 0x0800, i as u8), 3839, 0), "{}", i); }
    assert!(!c.push(&eth(4, 0x0800, 9), 3839, 0));
    assert!(c.nearly_full(3839));
}

#[test]
fn ineligible_and_first_kept() {
    let mut b = AmsduBuf::default();
    assert!(!b.push(&eth(4, 0x888e, 1), 3839, 0));
    assert!(b.is_empty());
    let f = eth(30, 0x0800, 7);
    assert!(b.push(&f, 3839, 42));
    assert_eq!(b.first, f);
    assert_eq!(b.since_ms, 42);
    b.clear();
    assert!(b.is_empty() && b.body.is_empty());
}

#[test]
fn bridge_tunnel_llc() {
    let mut b = AmsduBuf::default();
    assert!(b.push(&eth(4, 0x80f3, 1), 3839, 0));
    assert_eq!(&b.body[14..20], &[0xaa, 0xaa, 0x03, 0, 0, 0xf8]);
}
