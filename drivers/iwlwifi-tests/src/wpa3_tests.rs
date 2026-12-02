//! WPA3 on real radios: SAE authentication frames on the air, the IGTK
//! firmware command layout, SA Query, RSNX parsing and the BIP check.

use crate::iwl_assoc::igtk_cmd;
use crate::wifi_crypto as wc;
use crate::wifi_frame as wf;
use crate::wifi_sae as sae;

const AP: [u8; 6] = [0x02, 0, 0, 0, 0, 1];
const STA: [u8; 6] = [0x02, 0, 0, 0, 0, 2];

fn rng() -> impl FnMut(&mut [u8]) {
    let mut st = 0xdead_beef_0123_4567u64;
    move |b: &mut [u8]| {
        for x in b.iter_mut() {
            st = st.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            *x = (st >> 33) as u8;
        }
    }
}

#[test]
fn sae_auth_frames_on_the_air() {
    let mut r = rng();
    let pwe = sae::pwe_hunt_and_peck(b"pw", &STA, &AP, None, &mut rng()).unwrap();
    let s = sae::Sae::new(pwe, &mut r).unwrap();
    let f = wf::build_auth_frame(&AP, &STA, &sae::commit_frame(0, &[], &s.commit_body()));
    // 24 header + alg/seq/status + group + 96 = 24 + 6 + 2 + 96
    assert_eq!(f.len(), 24 + 6 + 2 + 96);
    assert_eq!(wf::subtype(wf::frame_control(&f).unwrap()), wf::fc::STYPE_AUTH);
    assert_eq!(&f[4..10], &AP);
    assert_eq!(&f[10..16], &STA);
    assert_eq!(&f[16..22], &AP);
    let a = wf::parse_auth(&f).unwrap();
    assert_eq!((a.alg, a.seq, a.status), (3, 1, 0));
    let body = wf::auth_body(&f).unwrap();
    let p = sae::parse_auth(body).unwrap();
    assert_eq!((p.seq, p.status), (1, 0));
    assert_eq!(&p.rest[..2], &19u16.to_le_bytes());
    // Not an authentication frame.
    assert!(wf::auth_body(&wf::build_sa_query(&AP, &STA, true, 1)).is_none());
}

#[test]
fn sae_exchange_through_frames() {
    let mut r = rng();
    let pt = sae::pt_h2e(b"net", b"secret-pw", None).unwrap();
    let mut a = sae::Sae::new(sae::pwe_from_pt(&pt, &STA, &AP).unwrap(), &mut r).unwrap();
    let mut b = sae::Sae::new(sae::pwe_from_pt(&pt, &AP, &STA).unwrap(), &mut r).unwrap();
    let fa = wf::build_auth_frame(&AP, &STA, &sae::commit_frame(sae::STATUS_H2E, &[], &a.commit_body()));
    let fb = wf::build_auth_frame(&STA, &AP, &sae::commit_frame(sae::STATUS_H2E, &[], &b.commit_body()));
    let pa = sae::parse_auth(wf::auth_body(&fb).unwrap()).unwrap();
    a.process_commit(&pa.rest[2..]).unwrap();
    let pb = sae::parse_auth(wf::auth_body(&fa).unwrap()).unwrap();
    b.process_commit(&pb.rest[2..]).unwrap();
    let ca = wf::build_auth_frame(&AP, &STA, &sae::confirm_frame(&a.confirm_body().unwrap()));
    let cb = sae::parse_auth(wf::auth_body(&ca).unwrap()).unwrap();
    assert_eq!(cb.seq, 2);
    b.verify_confirm(cb.rest).unwrap();
    assert_eq!(a.pmk, b.pmk);
    assert_eq!(a.pmkid, b.pmkid);
}

#[test]
fn igtk_command_layout() {
    let key = [0x11u8; 16];
    let (k1, k2) = wc::cmac_subkeys(&key);
    let c = igtk_cmd(0, 4, &key, &k1, &k2, 0x0000_0102_0304);
    assert_eq!(c.len(), 4 + 16 * 3 + 4 + 4 + 8, "v1 command is 68 bytes: key_id precedes sta_id");
    assert_eq!(&c[4..20], &key);
    assert_eq!(&c[20..36], &k1);
    assert_eq!(&c[36..52], &k2);
    assert_eq!(u32::from_le_bytes(c[52..56].try_into().unwrap()), 4, "key_id");
    assert_eq!(u32::from_le_bytes(c[56..60].try_into().unwrap()), 0, "sta_id");
    assert_eq!(u64::from_le_bytes(c[60..68].try_into().unwrap()), 0x0102_0304);
}

#[test]
fn cmac_subkeys_rfc4493() {
    // RFC 4493 section 4: K = 2b7e1516 28aed2a6 abf71588 09cf4f3c.
    let k = [0x2b, 0x7e, 0x15, 0x16, 0x28, 0xae, 0xd2, 0xa6, 0xab, 0xf7, 0x15, 0x88, 0x09, 0xcf, 0x4f, 0x3c];
    let (k1, k2) = wc::cmac_subkeys(&k);
    assert_eq!(k1, [0xfb, 0xee, 0xd6, 0x18, 0x35, 0x71, 0x33, 0x66, 0x7c, 0x85, 0xe0, 0x8f, 0x72, 0x36, 0xa8, 0xde]);
    assert_eq!(k2, [0xf7, 0xdd, 0xac, 0x30, 0x6a, 0xe2, 0x66, 0xcc, 0xf9, 0x0b, 0xc1, 0x1e, 0xe4, 0x6d, 0x51, 0x3b]);
}

#[test]
fn sa_query_roundtrip() {
    let req = wf::build_sa_query(&STA, &AP, false, 0xbeef);
    assert_eq!(wf::parse_sa_query_request(&req), Some(0xbeef));
    let resp = wf::build_sa_query(&AP, &STA, true, 0xbeef);
    assert_eq!(wf::parse_sa_query_request(&resp), None);
    assert_eq!(&resp[24..], &[8, 1, 0xef, 0xbe]);
    assert_eq!(wc::sa_query_response(&req[24..]), Some([8, 1, 0xef, 0xbe]));
}

#[test]
fn rsnx_h2e_detection() {
    assert!(wf::rsnx_h2e(&[0, 3, b'a', b'b', b'c', 244, 1, 0x20]));
    assert!(!wf::rsnx_h2e(&[244, 1, 0x00]));
    assert!(!wf::rsnx_h2e(&[0, 3, b'a', b'b', b'c']));
    assert!(!wf::rsnx_h2e(&[244, 4, 0x20]));
}

#[test]
fn bip_broadcast_deauth() {
    let igtk = [7u8; 16];
    let bc = [0xffu8; 6];
    let fc = wf::fc::STYPE_DEAUTH;
    let body = wc::bip_protect(&igtk, 4, 5, fc, &bc, &AP, &AP, &[7, 0]);
    let mut last = 0;
    assert!(wc::bip_verify(&igtk, 4, &mut last, fc, &bc, &AP, &AP, &body));
    // Replay and forgery are refused.
    assert!(!wc::bip_verify(&igtk, 4, &mut last, fc, &bc, &AP, &AP, &body));
    let mut forged = body.clone();
    forged[0] = 9;
    let mut l2 = 0;
    assert!(!wc::bip_verify(&igtk, 4, &mut l2, fc, &bc, &AP, &AP, &forged));
}

#[test]
fn rsn_ie_for_sae() {
    let pmkid = [3u8; 16];
    let ie = wc::rsn_ie_build(0x000f_ac04, 8, wc::RSN_CAP_MFPC | wc::RSN_CAP_MFPR, Some(&pmkid));
    let r = wf::parse_rsn(&ie[2..]).expect("parse");
    assert_eq!(r.akm, alloc_vec(0x000f_ac08));
    assert_eq!(r.caps & (wc::RSN_CAP_MFPC | wc::RSN_CAP_MFPR), wc::RSN_CAP_MFPC | wc::RSN_CAP_MFPR);
}

fn alloc_vec(v: u32) -> Vec<u32> { vec![v] }
