//! 802.11w receive policy (forged protected frames, replay, robust action
//! frames, SA Query) and truncation fuzzing of every WPA3 receive parser.

use crate::wifi_crypto as wc;
use crate::wifi_crypto::{MgmtVerdict, SaQuery, SaqAction};
use crate::wifi_frame as wf;
use crate::wifi_sae as sae;

const AP: [u8; 6] = [0x02, 0, 0, 0, 0, 1];
const STA: [u8; 6] = [0x02, 0, 0, 0, 0, 2];

fn hdr(st: u16, protected: bool, a1: &[u8; 6]) -> Vec<u8> {
    let mut fc = st << 4;
    if protected { fc |= 0x4000; }
    let mut v = fc.to_le_bytes().to_vec();
    v.extend_from_slice(&[0, 0]);
    v.extend_from_slice(a1);
    v.extend_from_slice(&AP);
    v.extend_from_slice(&AP);
    v.extend_from_slice(&[0, 0]);
    v
}

/// A protected unicast deauth (reason 3) with CCMP header PN `pn` and a dummy MIC.
fn protected_deauth(pn: u8) -> Vec<u8> {
    let mut f = hdr(12, true, &STA);
    f.extend_from_slice(&[pn, 0, 0, 0x20, 0, 0, 0, 0]); // PN0 PN1 rsvd keyid|ExtIV PN2..PN5
    f.extend_from_slice(&[3, 0]);
    f.extend_from_slice(&[0xaa; 8]);
    f
}

#[test]
fn forged_protected_deauth_without_mic_ok_is_dropped() {
    // The Protected bit alone proves nothing: the firmware hands up MIC-failed frames.
    let f = protected_deauth(1);
    let mut pn = 0;
    assert_eq!(wc::pmf_rx_mgmt(&f, false, &mut pn), MgmtVerdict::Drop);
    assert_eq!(pn, 0, "a rejected frame does not advance the PN");
}

#[test]
fn protected_deauth_is_unwrapped_and_replay_checked() {
    let f = protected_deauth(5);
    let mut pn = 0;
    match wc::pmf_rx_mgmt(&f, true, &mut pn) {
        MgmtVerdict::Protected(v) => {
            assert_eq!(v.len(), 26);
            assert_eq!(wf::frame_control(&v).unwrap() & 0x4000, 0);
            assert_eq!(wf::parse_deauth_reason(&v), Some(3), "reason is read after the CCMP header is gone");
        }
        o => panic!("{:?}", o),
    }
    assert_eq!(pn, 5);
    assert_eq!(wc::pmf_rx_mgmt(&f, true, &mut pn), MgmtVerdict::Drop, "replay");
    assert_eq!(wc::pmf_rx_mgmt(&protected_deauth(4), true, &mut pn), MgmtVerdict::Drop, "older PN");
    assert!(matches!(wc::pmf_rx_mgmt(&protected_deauth(6), true, &mut pn), MgmtVerdict::Protected(_)));
}

#[test]
fn unprotected_frames() {
    let mut pn = 0;
    let mut d = hdr(12, false, &STA);
    d.extend_from_slice(&[3, 0]);
    assert_eq!(wc::pmf_rx_mgmt(&d, false, &mut pn), MgmtVerdict::Unprotected);
    let mut dis = hdr(10, false, &STA);
    dis.extend_from_slice(&[3, 0]);
    assert_eq!(wc::pmf_rx_mgmt(&dis, true, &mut pn), MgmtVerdict::Unprotected);
    // Unprotected robust action frames (SA Query 8, Block Ack 3, WNM 10) are dropped; Public (4) and HT (7) pass.
    for (cat, want_drop) in [(8u8, true), (3, true), (10, true), (0, true), (4, false), (7, false), (11, false)] {
        let mut a = hdr(13, false, &STA);
        a.extend_from_slice(&[cat, 0, 1, 0]);
        let v = wc::pmf_rx_mgmt(&a, false, &mut pn);
        assert_eq!(v == MgmtVerdict::Drop, want_drop, "category {}", cat);
    }
    // Group-addressed action / protected group frames never pass; a group deauth goes on to the BIP check.
    let mut g = hdr(12, false, &[0xff; 6]);
    g.extend_from_slice(&[3, 0]);
    assert_eq!(wc::pmf_rx_mgmt(&g, false, &mut pn), MgmtVerdict::Pass);
    let mut ga = hdr(13, false, &[0xff; 6]);
    ga.extend_from_slice(&[8, 0, 1, 0]);
    assert_eq!(wc::pmf_rx_mgmt(&ga, false, &mut pn), MgmtVerdict::Drop);
    // A group-addressed non-robust action (Public 4, TDLS 12) is not dropped; vendor protected 126 is robust.
    for (cat, want_drop) in [(4u8, false), (12, false), (126, true), (127, false)] {
        let mut gp = hdr(13, false, &[0xff; 6]);
        gp.extend_from_slice(&[cat, 0, 1, 0]);
        assert_eq!(wc::pmf_rx_mgmt(&gp, false, &mut pn) == MgmtVerdict::Drop, want_drop, "group category {}", cat);
    }
    // Other management subtypes are untouched.
    assert_eq!(wc::pmf_rx_mgmt(&hdr(11, false, &STA), false, &mut pn), MgmtVerdict::Pass);
}

#[test]
fn group_deauth_22_byte_frame_does_not_panic() {
    // A group-addressed frame of 22 / 23 bytes used to panic on f[24..].
    let mut f = hdr(12, false, &[0xff; 6]);
    f.truncate(22);
    let mut ipn = 0;
    assert!(!wc::pmf_group_ok(&f, &[1; 16], 4, &mut ipn));
    f.push(0);
    assert!(!wc::pmf_group_ok(&f, &[1; 16], 4, &mut ipn));
}

#[test]
fn group_deauth_bip_roundtrip() {
    let k = [9u8; 16];
    let mut f = hdr(12, false, &[0xff; 6]);
    let fcv = u16::from_le_bytes([f[0], f[1]]);
    let body = wc::bip_protect(&k, 4, 7, fcv, &[0xff; 6], &AP, &AP, &[3, 0]);
    f.extend_from_slice(&body);
    let mut ipn = 0;
    assert!(wc::pmf_group_ok(&f, &k, 4, &mut ipn));
    assert!(!wc::pmf_group_ok(&f, &k, 4, &mut ipn), "replay");
}

#[test]
fn sa_query_state_machine() {
    let mut q = SaQuery::new();
    assert_eq!(q.on_unprotected(1000, 0x1111), SaqAction::Send(0x1111));
    assert_eq!(q.on_unprotected(1010, 0x2222), SaqAction::None, "one query in progress");
    assert_eq!(q.poll(1100, 5), SaqAction::None);
    assert_eq!(q.poll(1200, 0x3333), SaqAction::Send(0x3333));
    assert!(!q.on_response(1250, 0x9999), "a response with an unknown id does not count");
    assert!(q.on_response(1250, 0x3333));
    assert!(!q.active());
    // Too soon after the last one: ignored.
    assert_eq!(q.on_unprotected(2000, 1), SaqAction::None);
    // A silent peer: the query times out at 1 s.
    let mut q = SaQuery::new();
    assert_eq!(q.on_unprotected(5000, 1), SaqAction::Send(1));
    let mut sent = 1;
    let mut t = 5000;
    let end = loop {
        t += 50;
        match q.poll(t, t as u16) {
            SaqAction::Timeout => break t,
            SaqAction::Send(_) => sent += 1,
            SaqAction::None => {}
        }
        assert!(t < 7000);
    };
    assert_eq!(end, 6000);
    assert_eq!(sent, 5, "requests every 200 ms");
    assert_eq!(wc::parse_sa_query_response_body(&[8, 1, 0x34, 0x12]), Some(0x1234));
    assert_eq!(wc::parse_sa_query_response_body(&[8, 0, 0x34, 0x12]), None);
}

#[test]
fn every_truncation_of_every_rx_frame_is_safe() {
    let k = [3u8; 16];
    let mut frames: Vec<Vec<u8>> = Vec::new();
    frames.push(protected_deauth(9));
    let mut d = hdr(12, false, &STA); d.extend_from_slice(&[3, 0]); frames.push(d);
    let mut g = hdr(12, false, &[0xff; 6]);
    let fcv = u16::from_le_bytes([g[0], g[1]]);
    g.extend_from_slice(&wc::bip_protect(&k, 4, 3, fcv, &[0xff; 6], &AP, &AP, &[3, 0]));
    frames.push(g);
    let mut a = hdr(13, false, &STA); a.extend_from_slice(&wc::sa_query_frame(false, 7)); frames.push(a);
    frames.push(wf::build_sa_query(&AP, &STA, true, 5));
    frames.push(wf::build_deauth(&AP, &STA, 3));
    let mut c = 1u32;
    let mut rng = |b: &mut [u8]| for x in b.iter_mut() { c = c.wrapping_mul(1664525).wrapping_add(1013904223); *x = (c >> 24) as u8; };
    let pwe = sae::pwe_hunt_and_peck(b"pw", &STA, &AP, None, &mut rng).unwrap();
    let mut a1 = sae::Sae::new(pwe, &mut rng).unwrap();
    let b1 = sae::Sae::new(pwe, &mut rng).unwrap();
    frames.push(wf::build_auth_frame(&AP, &STA, &sae::commit_frame(sae::STATUS_H2E, &[7; 32], &b1.commit_body())));
    a1.process_commit(&b1.commit_body()).unwrap();
    frames.push(wf::build_auth_frame(&AP, &STA, &sae::confirm_frame(&a1.confirm_body().unwrap())));
    frames.push(wf::build_auth_frame(&AP, &STA, &sae::anti_clogging_frame(&[1; 32])));
    for f in &frames {
        for n in 0..=f.len() {
            let t = &f[..n];
            let mut pn = 0;
            let _ = wc::pmf_rx_mgmt(t, true, &mut pn);
            let _ = wc::pmf_rx_mgmt(t, false, &mut pn);
            let mut ipn = 0;
            let _ = wc::pmf_group_ok(t, &k, 4, &mut ipn);
            let _ = wf::parse_sa_query_request(t);
            let _ = wf::parse_deauth_reason(t);
            let _ = wf::parse_auth(t);
            let _ = wf::parse_assoc_resp(t);
            let _ = wf::parse_beacon(t, 1);
            let _ = wf::frame_control(t);
            let _ = wf::addr1(t); let _ = wf::addr2(t); let _ = wf::addr3(t);
            if let Some(b) = wf::auth_body(t) {
                if let Some(p) = sae::parse_auth(b) {
                    let mut s = sae::Sae::new(pwe, &mut rng).unwrap();
                    let _ = s.process_commit(p.rest);
                    let _ = a1.verify_confirm(p.rest);
                }
            }
            let _ = sae::parse_auth(t);
            let _ = wc::parse_sa_query_response_body(t);
            let _ = wc::find_igtk_kde(t);
            let _ = wc::find_gtk_kde(t);
            let _ = wf::rsnx_h2e(t);
            let _ = wf::parse_rsn(t);
            let _ = wf::find_ie(t, 244);
            let _ = wf::ies(t).count();
        }
    }
    // The RSN / RSNX element parsers over every truncation of a full element set.
    let mut rsn = wc::rsn_ie_build(0x000f_ac04, 8, 0xc0, Some(&[1; 16]));
    rsn.extend_from_slice(&[244, 1, 0x20]);
    for n in 0..=rsn.len() { let _ = wf::rsnx_h2e(&rsn[..n]); let _ = wf::parse_rsn(&rsn[..n]); }
}
