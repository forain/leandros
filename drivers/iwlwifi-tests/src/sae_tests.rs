//! WPA3-Personal SAE: P-256 known answers (NIST, RFC 5903, RFC 9380 SSWU) and
//! full exchanges, hunt-and-peck and hash-to-element.

use crate::wifi_sae::*;

fn rng() -> impl FnMut(&mut [u8]) {
    let mut st = 0x1234_5678_9abc_def0u64;
    move |b: &mut [u8]| {
        for x in b.iter_mut() {
            st = st.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            *x = (st >> 33) as u8;
        }
    }
}

#[test]
fn sae_selftest() {
    let mut r = rng();
    assert_eq!(selftest(&mut r), Ok(()));
}

#[test]
fn auth_frames() {
    let mut r = rng();
    let pwe = pwe_hunt_and_peck(b"pw", &[1; 6], &[2; 6], None, &mut rng()).unwrap();
    let s = Sae::new(pwe, &mut r).unwrap();
    let f = commit_frame(0, &[], &s.commit_body());
    let a = parse_auth(&f).unwrap();
    assert_eq!((a.seq, a.status), (1, 0));
    assert_eq!(a.rest.len(), 2 + 96);
    let t = anti_clogging_frame(&make_token(&[7; 32], &[1; 6]));
    assert_eq!(parse_auth(&t).unwrap().status, STATUS_ANTI_CLOGGING);
}

#[test]
fn bip_and_sa_query() {
    use crate::wifi_crypto::*;
    let k = [9u8; 16];
    let (a1, a2) = ([0xff; 6], [1, 2, 3, 4, 5, 6]);
    let body = [0x03u8, 0x00]; // reason 3 stub
    let fc = 0x00c0;
    let p = bip_protect(&k, 4, 5, fc, &a1, &a2, &a2, &body);
    let mut last = 0;
    assert!(bip_verify(&k, 4, &mut last, fc, &a1, &a2, &a2, &p));
    assert_eq!(last, 5);
    assert!(!bip_verify(&k, 4, &mut last, fc, &a1, &a2, &a2, &p), "replay");
    let mut t = p.clone(); t[0] ^= 1;
    let mut l2 = 0;
    assert!(!bip_verify(&k, 4, &mut l2, fc, &a1, &a2, &a2, &t), "tampered");
    assert!(!bip_verify(&[8; 16], 4, &mut l2, fc, &a1, &a2, &a2, &p), "wrong key");
    assert_eq!(sa_query_response(&sa_query_frame(false, 0x1234)), Some(sa_query_frame(true, 0x1234)));
    let ie = rsn_ie_build(0x000f_ac04, 8, RSN_CAP_MFPC | RSN_CAP_MFPR, Some(&[1; 16]));
    assert_eq!(ie[1] as usize, ie.len() - 2);
    assert_eq!(ie.len(), 2 + 2 + 4 + 6 + 6 + 2 + 2 + 16 + 4);
}

fn unhex(s: &str) -> Vec<u8> {
    let v = |c: u8| -> u8 { match c { b'0'..=b'9' => c - b'0', _ => c - b'a' + 10 } };
    s.as_bytes().chunks(2).map(|p| v(p[0]) << 4 | v(p[1])).collect()
}

#[test]
fn hkdf_rfc5869_vectors() {
    use crate::wifi_crypto::{hkdf_expand_sha256, hkdf_extract_sha256};
    // Test case 1.
    let ikm = [0x0bu8; 22];
    let salt: Vec<u8> = (0u8..=0x0c).collect();
    let info: Vec<u8> = (0xf0u8..=0xf9).collect();
    let prk = hkdf_extract_sha256(&salt, &[&ikm]);
    assert_eq!(prk.to_vec(), unhex("077709362c2e32df0ddc3f0dc47bba6390b6c73bb50f9c3122ec844ad7c2b3e5"));
    let mut okm = [0u8; 42];
    hkdf_expand_sha256(&prk, &info, &mut okm);
    assert_eq!(okm.to_vec(), unhex("3cb25f25faacd57a90434f64d0362f2a2d2d0a90cf1a5a4c5db02d56ecc4c5bf34007208d5b887185865"));
    // Test case 3 (empty salt and info); ikm split across two parts.
    let prk = hkdf_extract_sha256(&[], &[&ikm[..10], &ikm[10..]]);
    assert_eq!(prk.to_vec(), unhex("19ef24a32c717b167f33a91d6f648bdf96596776afdb6377ac434c1c293ccb04"));
    hkdf_expand_sha256(&prk, &[], &mut okm);
    assert_eq!(okm.to_vec(), unhex("8da4e775a563c18f715f802a063c5a31b8a11f5c5ee1879ec3454e5f3c738d2d9d201395faa4b61a96c8"));
}

#[test]
fn h2e_matches_annex_j_pwe() {
    // 802.11-2020 Annex J.10 H2E vector (hostapd sae_tests): PT -> PWE.
    let pt = pt_h2e(b"byteme", b"mekmitasdigoat", Some(b"psk4internet")).unwrap();
    let pwe = pwe_from_pt(&pt, &[0x00, 0x09, 0x5b, 0x66, 0xec, 0x1e], &[0x00, 0x0b, 0x6b, 0xd9, 0x02, 0x46]).unwrap();
    assert_eq!(pwe.x.to_vec(), unhex("c93049b9e64000f848201649e999f2b5c22dea69b5632c9df4d633b8aa1f6c1e"));
    assert_eq!(pwe.y.to_vec(), unhex("73634e94b53d82e7383a8d258199d9dc1a5ee8269d060382ccbf33e614ff59a0"));
    // The order of the two MAC addresses does not matter.
    let swapped = pwe_from_pt(&pt, &[0x00, 0x0b, 0x6b, 0xd9, 0x02, 0x46], &[0x00, 0x09, 0x5b, 0x66, 0xec, 0x1e]).unwrap();
    assert_eq!(pwe, swapped);
}

#[test]
fn peer_scalar_one_rejected() {
    let mut r = rng();
    let pwe = pwe_hunt_and_peck(b"pw", &[1; 6], &[2; 6], None, &mut rng()).unwrap();
    let mut a = Sae::new(pwe, &mut r).unwrap();
    let b = Sae::new(pwe, &mut r).unwrap();
    let mut body = b.commit_body();
    body[..32].fill(0);
    body[31] = 1;
    assert_eq!(a.process_commit(&body), Err(SaeErr::BadScalar));
    body[31] = 0;
    assert_eq!(a.process_commit(&body), Err(SaeErr::BadScalar));
    assert_eq!(a.process_commit(&b.commit_body()), Ok(()));
}

#[test]
fn hunt_and_peck_is_deterministic_and_blinding_independent() {
    let a = pwe_hunt_and_peck(b"pw", &[1; 6], &[2; 6], Some(b"id"), &mut rng()).unwrap();
    let mut other = |b: &mut [u8]| { for (i, x) in b.iter_mut().enumerate() { *x = (i as u8).wrapping_mul(13).wrapping_add(5); } };
    let b = pwe_hunt_and_peck(b"pw", &[2; 6], &[1; 6], Some(b"id"), &mut other).unwrap();
    assert_eq!(a, b);
}

#[test]
fn scalar_mul_matches_known_multiples() {
    // The blinded double-and-add-always ladder: (n-1)*G = -G, 2*G known.
    let mut nm1 = [0u8; 32];
    nm1.copy_from_slice(&unhex("ffffffff00000000ffffffffffffffffbce6faada7179e84f3b9cac2fc632550"));
    let p = base_mul(&nm1).unwrap();
    let g = base_mul(&{ let mut o = [0u8; 32]; o[31] = 1; o }).unwrap();
    assert_eq!(p.x, g.x);
    assert_ne!(p.y, g.y);
}

#[test]
fn h2e_token_rides_in_a_container_after_the_commit() {
    let mut r = rng();
    let pwe = pwe_hunt_and_peck(b"pw", &[1; 6], &[2; 6], None, &mut rng()).unwrap();
    let s = Sae::new(pwe, &mut r).unwrap();
    let tok = [0xabu8; 32];
    for h2e in [false, true] {
        let st = if h2e { STATUS_H2E } else { STATUS_SUCCESS };
        let f = commit_frame(st, &tok, &s.commit_body());
        let a = parse_auth(&f).unwrap();
        let (t, c) = split_commit(h2e, a.rest).unwrap();
        assert_eq!(t, &tok[..]);
        assert_eq!(c, &s.commit_body()[..]);
        let none = commit_frame(st, &[], &s.commit_body());
        assert_eq!(split_commit(h2e, parse_auth(&none).unwrap().rest).unwrap().0.len(), 0);
        let req = anti_clogging_frame_for(h2e, &tok);
        assert_eq!(clog_request_token(h2e, parse_auth(&req).unwrap().rest), Some(&tok[..]));
        // Every truncation parses without panicking.
        for n in 0..=f.len() { if let Some(a) = parse_auth(&f[..n]) { let _ = split_commit(h2e, a.rest); } }
        for n in 0..=req.len() { if let Some(a) = parse_auth(&req[..n]) { let _ = clog_request_token(h2e, a.rest); } }
    }
    assert_eq!(commit_frame(STATUS_H2E, &tok, &s.commit_body())[8 + 96..][..3], [255, 33, 93]);
}

#[test]
fn commit_with_trailing_elements_is_parsed_not_guessed() {
    let mut r = rng();
    let pwe = pwe_hunt_and_peck(b"pw", &[1; 6], &[2; 6], None, &mut rng()).unwrap();
    let s = Sae::new(pwe, &mut r).unwrap();
    let body = s.commit_body();
    // Password Identifier (ext 33) and Rejected Groups (ext 92) after the commit element.
    let mut trail = vec![255u8, 5, EXT_PASSWORD_ID, b'a', b'b', b'c', b'd'];
    trail.extend_from_slice(&[255, 3, EXT_REJECTED_GROUPS, 20, 0]);
    for h2e in [false, true] {
        let mut rest = GROUP.to_le_bytes().to_vec();
        rest.extend_from_slice(&body);
        rest.extend_from_slice(&trail);
        let (t, c) = split_commit(h2e, &rest).unwrap();
        assert!(t.is_empty());
        assert_eq!(c, &body[..]);
        // With a token as well: hunt-and-peck in front, H2E as a container in the tail.
        let tok = [0x5au8; 32];
        let mut rest = GROUP.to_le_bytes().to_vec();
        if !h2e { rest.extend_from_slice(&tok); }
        rest.extend_from_slice(&body);
        rest.extend_from_slice(&trail);
        if h2e { rest.extend_from_slice(&[255, 33, EXT_TOKEN_CONTAINER]); rest.extend_from_slice(&tok); }
        let (t, c) = split_commit(h2e, &rest).unwrap();
        assert_eq!(t, &tok[..]);
        assert_eq!(c, &body[..]);
        // A malformed trailing element is refused.
        let mut bad = GROUP.to_le_bytes().to_vec();
        bad.extend_from_slice(&body);
        bad.extend_from_slice(&[255, 9, 33, 1]);
        if h2e { assert!(split_commit(h2e, &bad).is_none()); } // hunt-and-peck cannot tell junk from a token prefix
    }
}
