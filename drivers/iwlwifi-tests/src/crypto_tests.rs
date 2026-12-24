//! Standard test vectors for the hand-rolled WPA2 primitives, plus a full
//! 4-way + group key handshake against a minimal in-test authenticator.

use crate::wifi_crypto::*;
use alloc::vec;
use alloc::vec::Vec;

fn unhex(s: &str) -> Vec<u8> {
    let b = s.as_bytes();
    assert!(b.len() % 2 == 0);
    (0..b.len() / 2)
        .map(|i| u8::from_str_radix(&s[2 * i..2 * i + 2], 16).unwrap())
        .collect()
}

#[test]
fn sha1_vectors() {
    assert_eq!(
        sha1(b"abc").to_vec(),
        unhex("a9993e364706816aba3e25717850c26c9cd0d89d")
    );
    assert_eq!(
        sha1(b"").to_vec(),
        unhex("da39a3ee5e6b4b0d3255bfef95601890afd80709")
    );
    assert_eq!(
        sha1(b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq").to_vec(),
        unhex("84983e441c3bd26ebaae4aa1f95129e5e54670f1")
    );
    let mut s = Sha1::new();
    let chunk = [b'a'; 1000];
    for _ in 0..1000 {
        s.update(&chunk);
    }
    assert_eq!(
        s.finish().to_vec(),
        unhex("34aa973cd4c4daa4f61eeb2bdbad27316534016f")
    );
}

#[test]
fn sha1_streaming_matches_one_shot() {
    let data: Vec<u8> = (0..1000u32).map(|i| (i * 7 + 3) as u8).collect();
    for step in [1usize, 3, 7, 13, 63, 64, 65, 129] {
        let mut s = Sha1::new();
        for c in data.chunks(step) {
            s.update(c);
        }
        assert_eq!(s.finish(), sha1(&data), "step {}", step);
    }
    // Lengths around the padding boundaries.
    for n in 50..70 {
        let mut s = Sha1::new();
        s.update(&data[..n / 2]);
        s.update(&data[n / 2..n]);
        assert_eq!(s.finish(), sha1(&data[..n]));
    }
}

#[test]
fn hmac_sha1_rfc2202() {
    assert_eq!(
        hmac_sha1(&[0x0b; 20], &[b"Hi There"]).to_vec(),
        unhex("b617318655057264e28bc0b6fb378c8ef146be00")
    );
    assert_eq!(
        hmac_sha1(b"Jefe", &[b"what do ya ", b"want for nothing?"]).to_vec(),
        unhex("effcdf6ae5eb2fa2d27416d5f184df9c259a7c79")
    );
    assert_eq!(
        hmac_sha1(&[0xaa; 20], &[&[0xdd; 50]]).to_vec(),
        unhex("125d7342b9ac11cd91a39af48aa17b4f63f175d3")
    );
    assert_eq!(
        hmac_sha1(
            &[0xaa; 80],
            &[b"Test Using Larger Than Block-Size Key - Hash Key First"]
        )
        .to_vec(),
        unhex("aa4ae5e15272d00e95705637ce8a3b55ed402112")
    );
}

#[test]
fn pbkdf2_rfc6070() {
    let mut o = [0u8; 20];
    pbkdf2_hmac_sha1(b"password", b"salt", 1, &mut o);
    assert_eq!(o.to_vec(), unhex("0c60c80f961f0e71f3a9b524af6012062fe037a6"));
    pbkdf2_hmac_sha1(b"password", b"salt", 2, &mut o);
    assert_eq!(o.to_vec(), unhex("ea6c014dc72d6f8ccd1ed92ace1d41f0d8de8957"));
    pbkdf2_hmac_sha1(b"password", b"salt", 4096, &mut o);
    assert_eq!(o.to_vec(), unhex("4b007901b765489abead49d926f721d065a429c1"));
    let mut o25 = [0u8; 25];
    pbkdf2_hmac_sha1(
        b"passwordPASSWORDpassword",
        b"saltSALTsaltSALTsaltSALTsaltSALTsalt",
        4096,
        &mut o25,
    );
    assert_eq!(
        o25.to_vec(),
        unhex("3d2eec4fe41c849b80c8d83662c0e44a8b291a964cf2f07038")
    );
}

#[test]
fn wpa_psk_annex_j() {
    assert_eq!(
        wpa_psk(b"password", b"IEEE").to_vec(),
        unhex("f42c6fc52df0ebef9ebb4b90b38a5f902e83fe1b135a70e23aed762e9710a12e")
    );
    assert_eq!(
        wpa_psk(b"ThisIsAPassword", b"ThisIsASSID").to_vec(),
        unhex("0dc0d6eb90555ed6419756b9a15ec3e3209b63df707dd508d14581f8982721af")
    );
}

#[test]
fn prf_sha1_vectors() {
    let mut o = [0u8; 64];
    prf_sha1(&[0x0b; 20], b"prefix", b"Hi There", &mut o);
    assert_eq!(
        o.to_vec(),
        unhex("bcd4c650b30b9684951829e0d75f9d54b862175ed9f00606e17d8da35402ffee75df78c3d31e0f889f012120c0862beb67753e7439ae242edb8373698356cf5a")
    );
    prf_sha1(b"Jefe", b"prefix", b"what do ya want for nothing?", &mut o);
    assert_eq!(
        o.to_vec(),
        unhex("51f4de5b33f249adf81aeb713a3c20f4fe631446fabdfa58244759ae58ef9009a99abf4eac2ca5fa87e692c440eb40023e7babb206d61de7b92f41529092b8fc")
    );
}

#[test]
fn aes128_fips197() {
    let key: [u8; 16] = unhex("000102030405060708090a0b0c0d0e0f").try_into().unwrap();
    let aes = Aes128::new(&key);
    let mut b: [u8; 16] = unhex("00112233445566778899aabbccddeeff").try_into().unwrap();
    aes.encrypt_block(&mut b);
    assert_eq!(b.to_vec(), unhex("69c4e0d86a7b0430d8cdb78070b4c55a"));
    aes.decrypt_block(&mut b);
    assert_eq!(b.to_vec(), unhex("00112233445566778899aabbccddeeff"));
}

#[test]
fn aes_key_wrap_rfc3394() {
    let kek: [u8; 16] = unhex("000102030405060708090A0B0C0D0E0F").try_into().unwrap();
    let plain = unhex("00112233445566778899AABBCCDDEEFF");
    let wrapped = aes_key_wrap(&kek, &plain);
    assert_eq!(
        wrapped,
        unhex("1FA68B0A8112B447AEF34BD8FB5A7B829D3E862371D2CFE5")
    );
    assert_eq!(aes_key_unwrap(&kek, &wrapped), Some(plain));

    for bit in [0usize, 70, 191] {
        let mut bad = wrapped.clone();
        bad[bit / 8] ^= 1 << (bit % 8);
        assert_eq!(aes_key_unwrap(&kek, &bad), None);
    }
    assert_eq!(aes_key_unwrap(&kek, &wrapped[..23]), None);
    assert_eq!(aes_key_unwrap(&kek, &wrapped[..16]), None);
    assert_eq!(aes_key_unwrap(&kek, &[]), None);
}

#[test]
fn ptk_derivation_symmetric_and_consistent() {
    let pmk = [0x42u8; 32];
    let aa = [0x02, 0, 0, 0, 0, 0x10];
    let spa = [0x02, 0, 0, 0, 0, 0x05];
    let mut anonce = [0u8; 32];
    let mut snonce = [0u8; 32];
    for i in 0..32 {
        anonce[i] = (i * 3 + 1) as u8;
        snonce[i] = (i * 5 + 200) as u8;
    }
    let a = derive_ptk(&pmk, &aa, &spa, &anonce, &snonce);
    let b = derive_ptk(&pmk, &spa, &aa, &snonce, &anonce);
    assert_eq!(a.kck, b.kck);
    assert_eq!(a.kek, b.kek);
    assert_eq!(a.tk, b.tk);

    // spa < aa and anonce < snonce here, so the ordered data is explicit.
    let mut data = Vec::new();
    data.extend_from_slice(&spa);
    data.extend_from_slice(&aa);
    data.extend_from_slice(&anonce);
    data.extend_from_slice(&snonce);
    let mut out = [0u8; 48];
    prf_sha1(&pmk, b"Pairwise key expansion", &data, &mut out);
    assert_eq!(a.kck[..], out[0..16]);
    assert_eq!(a.kek[..], out[16..32]);
    assert_eq!(a.tk[..], out[32..48]);
}

#[test]
fn rsn_ie_bytes() {
    assert_eq!(
        rsn_ie_psk_ccmp().to_vec(),
        unhex("30140100000fac040100000fac040100000fac020000")
    );
}

// ---------------------------------------------------------------------------
// Handshake simulation
// ---------------------------------------------------------------------------

const AP: [u8; 6] = [0x02, 0x11, 0x22, 0x33, 0x44, 0x55];
const STA: [u8; 6] = [0x02, 0xaa, 0xbb, 0xcc, 0xdd, 0xee];

fn rc(n: u64) -> [u8; 8] {
    n.to_be_bytes()
}

fn gtk_kde(key_id: u8, gtk: &[u8]) -> Vec<u8> {
    let mut v = vec![0xdd, 6 + gtk.len() as u8, 0x00, 0x0f, 0xac, 0x01, key_id, 0x00];
    v.extend_from_slice(gtk);
    v
}

fn pad_key_data(mut d: Vec<u8>) -> Vec<u8> {
    d.push(0xdd);
    while d.len() % 8 != 0 || d.len() < 16 {
        d.push(0);
    }
    d
}

struct Authenticator {
    pmk: [u8; 32],
    anonce: [u8; 32],
    ptk: Option<Ptk>,
    /// The station's RSN IE (echoed in message 2, repeated in message 3).
    own_rsn: Vec<u8>,
}

impl Authenticator {
    fn msg1(&self, counter: u64) -> Vec<u8> {
        build_eapol_key(
            2,
            2 | key_info::TYPE_PAIRWISE | key_info::ACK,
            16,
            &rc(counter),
            &self.anonce,
            &[],
        )
    }

    /// Verify message 2 and derive the PTK from its SNonce.
    fn on_msg2(&mut self, pdu: &[u8]) { self.check_msg2(pdu, 0) }

    fn check_msg2(&mut self, pdu: &[u8], secure: u16) {
        let k = parse_eapol_key(pdu).expect("msg2 parses");
        assert_eq!(k.key_info & key_info::VERSION_MASK, 2);
        assert_eq!(
            k.key_info & !key_info::VERSION_MASK,
            key_info::TYPE_PAIRWISE | key_info::MIC | secure
        );
        assert_eq!(k.key_data, &self.own_rsn[..]);
        let ptk = derive_ptk(&self.pmk, &AP, &STA, &self.anonce, &k.nonce);
        assert!(eapol_mic_ok(&ptk.kck, pdu), "msg2 MIC");
        self.ptk = Some(ptk);
    }

    fn msg3(&self, counter: u64, gtk: &[u8], rsc: [u8; 8]) -> Vec<u8> {
        let ptk = self.ptk.as_ref().unwrap();
        let mut kd = self.own_rsn.clone();
        kd.extend_from_slice(&gtk_kde(1, gtk));
        let wrapped = aes_key_wrap(&ptk.kek, &pad_key_data(kd));
        let mut m = build_eapol_key(
            2,
            2 | key_info::TYPE_PAIRWISE
                | key_info::INSTALL
                | key_info::ACK
                | key_info::MIC
                | key_info::SECURE
                | key_info::ENCRYPTED_KEY_DATA,
            16,
            &rc(counter),
            &self.anonce,
            &wrapped,
        );
        m[65..73].copy_from_slice(&rsc);
        eapol_set_mic(&ptk.kck, &mut m);
        m
    }

    fn group_msg1(&self, counter: u64, key_id: u8, gtk: &[u8]) -> Vec<u8> {
        let ptk = self.ptk.as_ref().unwrap();
        let wrapped = aes_key_wrap(&ptk.kek, &pad_key_data(gtk_kde(key_id, gtk)));
        let mut m = build_eapol_key(
            2,
            2 | key_info::ACK
                | key_info::MIC
                | key_info::SECURE
                | key_info::ENCRYPTED_KEY_DATA,
            16,
            &rc(counter),
            &[0u8; 32],
            &wrapped,
        );
        eapol_set_mic(&ptk.kck, &mut m);
        m
    }

    fn check_reply(&self, pdu: &[u8], counter: u64, flags: u16) {
        let ptk = self.ptk.as_ref().unwrap();
        let k = parse_eapol_key(pdu).expect("reply parses");
        assert!(eapol_mic_ok(&ptk.kck, pdu), "reply MIC");
        assert_eq!(k.replay_counter, rc(counter));
        assert_eq!(k.key_info, 2 | flags);
        assert_eq!(k.nonce, [0u8; 32]);
        assert!(k.key_data.is_empty());
    }
}

fn setup() -> (Supplicant, Authenticator) {
    let pmk = wpa_psk(b"correct horse", b"LeandrOS-Net");
    let snonce = [0x5au8; 32];
    let mut anonce = [0u8; 32];
    for (i, b) in anonce.iter_mut().enumerate() {
        *b = (255 - i * 2) as u8;
    }
    let sup = Supplicant::new(pmk, STA, AP, rsn_ie_psk_ccmp().to_vec(), snonce);
    let auth = Authenticator {
        pmk,
        anonce,
        ptk: None,
        own_rsn: rsn_ie_psk_ccmp().to_vec(),
    };
    (sup, auth)
}

fn expect_send(ev: &mut Vec<HsEvent>) -> Vec<u8> {
    match ev.remove(0) {
        HsEvent::Send(p) => p,
        _ => panic!("expected Send"),
    }
}

fn handshake_to_complete() -> (Supplicant, Authenticator, [u8; 16]) {
    let (mut sup, mut auth) = setup();
    let mut ev = sup.on_eapol(&auth.msg1(1));
    assert_eq!(ev.len(), 1);
    let msg2 = expect_send(&mut ev);
    auth.on_msg2(&msg2);
    assert!(!sup.is_complete());

    let gtk = [0x77u8; 16];
    let rsc = [1, 2, 3, 4, 5, 6, 0, 0];
    let mut ev = sup.on_eapol(&auth.msg3(2, &gtk, rsc));
    assert_eq!(ev.len(), 4);
    let msg4 = expect_send(&mut ev);
    auth.check_reply(
        &msg4,
        2,
        key_info::TYPE_PAIRWISE | key_info::MIC | key_info::SECURE,
    );
    match ev.remove(0) {
        HsEvent::InstallPtk(tk) => assert_eq!(tk, auth.ptk.as_ref().unwrap().tk),
        _ => panic!("expected InstallPtk"),
    }
    match ev.remove(0) {
        HsEvent::InstallGtk { key_id, key, rsc: r } => {
            assert_eq!(key_id, 1);
            assert_eq!(key, gtk.to_vec());
            assert_eq!(r, rsc);
        }
        _ => panic!("expected InstallGtk"),
    }
    assert!(matches!(ev.remove(0), HsEvent::Complete));
    assert!(sup.is_complete());
    let tk = auth.ptk.as_ref().unwrap().tk;
    (sup, auth, tk)
}

#[test]
fn full_handshake_and_rekey() {
    let (mut sup, auth, _tk) = handshake_to_complete();

    let new_gtk = [0x33u8; 16];
    let mut ev = sup.on_eapol(&auth.group_msg1(3, 2, &new_gtk));
    assert_eq!(ev.len(), 2);
    match ev.remove(0) {
        HsEvent::InstallGtk { key_id, key, .. } => {
            assert_eq!(key_id, 2);
            assert_eq!(key, new_gtk.to_vec());
        }
        _ => panic!("expected InstallGtk"),
    }
    let reply = expect_send(&mut ev);
    auth.check_reply(&reply, 3, key_info::MIC | key_info::SECURE);
}

#[test]
fn tampered_msg3_rejected() {
    let (mut sup, mut auth) = setup();
    let mut ev = sup.on_eapol(&auth.msg1(1));
    let msg2 = expect_send(&mut ev);
    auth.on_msg2(&msg2);

    let mut m3 = auth.msg3(2, &[0x77; 16], [0; 8]);
    let last = m3.len() - 1;
    m3[last] ^= 1;
    let ev = sup.on_eapol(&m3);
    assert!(ev.iter().all(|e| matches!(e, HsEvent::Error(_))));
    assert!(!ev.is_empty());
    assert!(!sup.is_complete());

    // The untampered message still completes afterwards.
    let ev = sup.on_eapol(&auth.msg3(2, &[0x77; 16], [0; 8]));
    assert!(matches!(ev.last(), Some(HsEvent::Complete)));
}

#[test]
fn replayed_messages_rejected_after_completion() {
    let (mut sup, auth, _) = handshake_to_complete();
    let ev = sup.on_eapol(&auth.msg3(2, &[0x77; 16], [0; 8]));
    assert_eq!(ev.len(), 1);
    assert!(matches!(ev[0], HsEvent::Error(_)));

    let ev = sup.on_eapol(&auth.group_msg1(2, 2, &[0x11; 16]));
    assert_eq!(ev.len(), 1);
    assert!(matches!(ev[0], HsEvent::Error(_)));
}

#[test]
fn retransmitted_msg3_is_reacknowledged_without_reinstall() {
    let (mut sup, auth, _) = handshake_to_complete();
    let ev = sup.on_eapol(&auth.msg3(3, &[0x77; 16], [0; 8]));
    assert_eq!(ev.len(), 1);
    assert!(matches!(ev[0], HsEvent::Send(_)));
}

#[test]
fn the_old_tkip_group_key_stays_valid_during_a_key_change() {
    let key = |b: u8| TkipKey::from_gtk(&[b; TKIP_GTK_LEN]).unwrap();
    let iv = |id: u8| [0, 0x20, 0, 0x20 | id << 6, 0, 0, 0, 0];
    let mut k = TkipGroupKeys::default();
    let tk = |k: &mut TkipGroupKeys, id| k.for_frame(&iv(id)).map(|r| r.key.tk[0]);
    assert_eq!(tk(&mut k, 1), None);
    k.install(1, key(0x11), None);
    k.install(2, key(0x22), None);
    assert_eq!((tk(&mut k, 1), tk(&mut k, 2)), (Some(0x11), Some(0x22)));
    // The next change replaces the older of the two; other key ids have no key.
    k.install(1, key(0x33), None);
    assert_eq!((tk(&mut k, 1), tk(&mut k, 2)), (Some(0x33), Some(0x22)));
    assert_eq!((tk(&mut k, 0), tk(&mut k, 3)), (None, None));
    assert!(k.for_frame(&[0; 3]).is_none());
}

#[test]
fn a_group_key_the_hardware_refused_is_installed_from_the_next_message() {
    let (mut sup, auth, _) = handshake_to_complete();
    let new = [0x33u8; 16];
    assert!(matches!(sup.on_eapol(&auth.group_msg1(3, 2, &new))[..], [HsEvent::InstallGtk { key_id: 2, .. }, HsEvent::Send(_)]));
    sup.group_key_refused(2);
    assert!(matches!(sup.on_eapol(&auth.group_msg1(4, 2, &new))[..], [HsEvent::InstallGtk { key_id: 2, .. }, HsEvent::Send(_)]));
    // Accepted this time, and the key of the handshake was never forgotten.
    assert!(matches!(sup.on_eapol(&auth.group_msg1(5, 2, &new))[..], [HsEvent::Send(_)]));
    assert!(matches!(sup.on_eapol(&auth.group_msg1(6, 1, &[0x77; 16]))[..], [HsEvent::Send(_)]));
}

#[test]
fn group_key_in_use_is_not_installed_again() {
    let (mut sup, auth, _) = handshake_to_complete();
    let new = [0x33u8; 16];
    assert!(matches!(sup.on_eapol(&auth.group_msg1(3, 2, &new))[..], [HsEvent::InstallGtk { key_id: 2, .. }, HsEvent::Send(_)]));
    // The AP repeats the message (our answer was lost): an answer only, under any index.
    assert!(matches!(sup.on_eapol(&auth.group_msg1(4, 2, &new))[..], [HsEvent::Send(_)]));
    assert!(matches!(sup.on_eapol(&auth.group_msg1(5, 1, &new))[..], [HsEvent::Send(_)]));
    // The next key is a new one.
    assert!(matches!(sup.on_eapol(&auth.group_msg1(6, 1, &[0x44; 16]))[..], [HsEvent::InstallGtk { key_id: 1, .. }, HsEvent::Send(_)]));
}

#[test]
fn key_data_must_be_encrypted() {
    let (mut sup, auth, _) = handshake_to_complete();
    let ptk = auth.ptk.as_ref().unwrap();
    let mut m = build_eapol_key(2, 2 | key_info::ACK | key_info::MIC | key_info::SECURE, 16, &rc(3), &[0; 32], &gtk_kde(2, &[0x33; 16]));
    eapol_set_mic(&ptk.kck, &mut m);
    assert!(matches!(sup.on_eapol(&m)[..], [HsEvent::Error("group key data is not encrypted")]));
    assert!(matches!(sup.on_eapol(&auth.group_msg1(3, 2, &[0x33; 16]))[..], [HsEvent::InstallGtk { .. }, HsEvent::Send(_)]));
}

#[test]
fn msg1_retransmit_restarts_with_new_anonce() {
    let (mut sup, mut auth) = setup();
    let mut ev = sup.on_eapol(&auth.msg1(1));
    let _ = expect_send(&mut ev);
    auth.anonce = [0x99; 32];
    let mut ev = sup.on_eapol(&auth.msg1(2));
    let msg2 = expect_send(&mut ev);
    auth.on_msg2(&msg2);
    let ev = sup.on_eapol(&auth.msg3(3, &[0x77; 16], [0; 8]));
    assert!(matches!(ev.last(), Some(HsEvent::Complete)));
}

#[test]
fn malformed_input_is_an_error() {
    let (mut sup, auth) = setup();
    assert!(parse_eapol_key(&[0u8; 10]).is_none());
    let m1 = auth.msg1(1);
    assert!(parse_eapol_key(&m1[..m1.len() - 1]).is_none());
    let ev = sup.on_eapol(&m1[..50]);
    assert!(matches!(ev[0], HsEvent::Error(_)));
    // Trailing link-layer padding is tolerated.
    let mut padded = m1.clone();
    padded.extend_from_slice(&[0u8; 7]);
    assert!(parse_eapol_key(&padded).is_some());
}

#[test]
fn gtk_kde_parsing() {
    let mut d = vec![0x30, 0x02, 0xaa, 0xbb];
    d.extend_from_slice(&gtk_kde(3, &[9; 16]));
    let g = find_gtk_kde(&d).unwrap();
    assert_eq!(g.key_id, 3);
    assert!(!g.tx);
    assert_eq!(g.key, vec![9u8; 16]);
    assert!(find_gtk_kde(&[0xdd, 0, 0, 0, 0, 0, 0, 0]).is_none());
    assert!(find_gtk_kde(&[0x30, 0x20, 1]).is_none());
}

/// WPA/WPA2 mixed mode (HomeMix2026): pairwise CCMP, group TKIP. The station
/// echoes group TKIP in its RSN IE, the descriptor stays version 2, and the
/// 32-byte TKIP GTK is unwrapped and handed over with its RSC.
#[test]
fn tkip_group_handshake_installs_32_byte_gtk() {
    let pmk = wpa_psk(b"correct horse", b"HomeMix2026");
    let ie = rsn_ie_psk(0x000f_ac02);
    assert_eq!(&ie[..8], &[0x30, 0x14, 0x01, 0x00, 0x00, 0x0f, 0xac, 0x02]);
    assert_eq!(&ie[8..], &rsn_ie_psk_ccmp()[8..]);
    let mut sup = Supplicant::new(pmk, STA, AP, ie.to_vec(), [0x5a; 32]);
    sup.set_group_tkip(true);
    let mut auth = Authenticator { pmk, anonce: [0x11; 32], ptk: None, own_rsn: ie.to_vec() };
    let mut ev = sup.on_eapol(&auth.msg1(1));
    let m2 = expect_send(&mut ev);
    auth.on_msg2(&m2); // asserts descriptor version 2 and our RSN IE
    let gtk: Vec<u8> = (0..32u8).map(|i| i.wrapping_mul(7) ^ 0x5c).collect();
    let rsc = [0x34, 0x12, 0x78, 0x56, 0x34, 0x12, 0, 0];
    let mut ev = sup.on_eapol(&auth.msg3(2, &gtk, rsc));
    assert_eq!(ev.len(), 4, "msg4, PTK, GTK, complete");
    let m4 = expect_send(&mut ev);
    auth.check_reply(&m4, 2, key_info::TYPE_PAIRWISE | key_info::MIC | key_info::SECURE);
    assert!(matches!(ev.remove(0), HsEvent::InstallPtk(_)));
    match ev.remove(0) {
        HsEvent::InstallGtk { key_id, key, rsc: r } => {
            assert_eq!(key_id, 1);
            assert_eq!(key, gtk);
            assert_eq!(r, rsc);
            let k = TkipKey::from_gtk(&key).unwrap();
            assert_eq!(&k.tk[..], &gtk[..16]);
            assert_eq!(&k.rx_mic[..], &gtk[16..24], "station RX = authenticator TX MIC key");
            let d = k.driver_layout();
            assert_eq!(&d[16..24], &gtk[24..32]);
            assert_eq!(&d[24..32], &gtk[16..24]);
            assert_eq!(tkip_rsc_split(&r), (0x1234_5678, 0x1234));
        }
        _ => panic!("expected InstallGtk"),
    }
    assert!(matches!(ev.remove(0), HsEvent::Complete));
    // Group rekey with a new TKIP GTK.
    let g2 = [0x99u8; 32];
    let mut ev = sup.on_eapol(&auth.group_msg1(3, 2, &g2));
    assert_eq!(ev.len(), 2);
    assert!(matches!(ev.remove(0), HsEvent::InstallGtk { key_id: 2, ref key, .. } if key[..] == g2[..]));
    let reply = expect_send(&mut ev);
    auth.check_reply(&reply, 3, key_info::MIC | key_info::SECURE);
    // A CCMP-length GTK is refused on a TKIP-group network.
    let ev = sup.on_eapol(&auth.group_msg1(4, 1, &[0x42u8; 16]));
    assert!(matches!(ev[..], [HsEvent::Error(_)]));
}

/// A CCMP-group network keeps refusing a 32-byte GTK.
#[test]
fn ccmp_group_refuses_tkip_gtk() {
    let (mut sup, mut auth) = setup();
    let mut ev = sup.on_eapol(&auth.msg1(1));
    let m2 = expect_send(&mut ev);
    auth.on_msg2(&m2);
    let ev = sup.on_eapol(&auth.msg3(2, &[0x77u8; 32], [0; 8]));
    assert!(matches!(ev[..], [HsEvent::Error("unsupported GTK length")]));
}

/// Message 3 with an explicit key data prefix (RSNE [RSNXE]) and trailing KDEs.
fn msg3_with(auth: &Authenticator, counter: u64, head: &[u8], tail: &[u8]) -> Vec<u8> {
    let ptk = auth.ptk.as_ref().unwrap();
    let mut kd = head.to_vec();
    kd.extend_from_slice(&gtk_kde(1, &[0x77; 16]));
    kd.extend_from_slice(tail);
    let wrapped = aes_key_wrap(&ptk.kek, &pad_key_data(kd));
    let mut m = build_eapol_key(
        2,
        2 | key_info::TYPE_PAIRWISE | key_info::INSTALL | key_info::ACK | key_info::MIC | key_info::SECURE | key_info::ENCRYPTED_KEY_DATA,
        16, &rc(counter), &auth.anonce, &wrapped,
    );
    eapol_set_mic(&ptk.kck, &mut m);
    m
}

fn handshake_to_msg3(sup: &mut Supplicant, auth: &mut Authenticator) {
    let mut ev = sup.on_eapol(&auth.msg1(1));
    let msg2 = expect_send(&mut ev);
    let k = parse_eapol_key(&msg2).unwrap();
    let ptk = derive_ptk(&auth.pmk, &AP, &STA, &auth.anonce, &k.nonce);
    auth.ptk = Some(ptk);
}

#[test]
fn msg3_rsne_must_match_the_beacon() {
    let beacon_rsne = rsn_ie_psk_ccmp().to_vec();
    // Matching RSNE (and no RSNXE on either side): completes.
    let (mut sup, mut auth) = setup();
    sup.set_ap_ies(beacon_rsne.clone(), None, None);
    handshake_to_msg3(&mut sup, &mut auth);
    let ev = sup.on_eapol(&msg3_with(&auth, 2, &beacon_rsne, &[]));
    assert!(matches!(ev.last(), Some(HsEvent::Complete)), "{:?}", ev.len());
    // A different RSNE in message 3 (a downgrade the beacon did not show): refused.
    let (mut sup, mut auth) = setup();
    let mut other = beacon_rsne.clone();
    other[8] ^= 1;
    sup.set_ap_ies(other, None, None);
    handshake_to_msg3(&mut sup, &mut auth);
    let ev = sup.on_eapol(&auth.msg3(2, &[0x77; 16], [0; 8]));
    assert!(matches!(ev.as_slice(), [HsEvent::Downgrade(_)]));
    assert!(!sup.is_complete());
    // The beacon had an RSNXE, message 3 has none: refused; with it: fine.
    let rsnxe = vec![244u8, 1, 0x20];
    let (mut sup, mut auth) = setup();
    sup.set_ap_ies(beacon_rsne.clone(), Some(rsnxe.clone()), None);
    handshake_to_msg3(&mut sup, &mut auth);
    assert!(matches!(sup.on_eapol(&msg3_with(&auth, 2, &beacon_rsne, &[])).as_slice(), [HsEvent::Downgrade(_)]));
    let mut head = beacon_rsne.clone();
    head.extend_from_slice(&rsnxe);
    assert!(matches!(sup.on_eapol(&msg3_with(&auth, 3, &head, &[])).last(), Some(HsEvent::Complete)));
    // An RSNXE appearing in message 3 that the beacon did not have: refused.
    let (mut sup, mut auth) = setup();
    sup.set_ap_ies(beacon_rsne.clone(), None, None);
    handshake_to_msg3(&mut sup, &mut auth);
    assert!(matches!(sup.on_eapol(&msg3_with(&auth, 2, &head, &[])).as_slice(), [HsEvent::Downgrade(_)]));
}

#[test]
fn msg2_repeats_our_rsnxe_and_msg3_carries_transition_disable() {
    let (mut sup, mut auth) = setup();
    sup.set_ap_ies(rsn_ie_psk_ccmp().to_vec(), None, Some(vec![244, 1, 0x20]));
    let mut ev = sup.on_eapol(&auth.msg1(1));
    let msg2 = expect_send(&mut ev);
    let k = parse_eapol_key(&msg2).unwrap();
    let mut want = rsn_ie_psk_ccmp().to_vec();
    want.extend_from_slice(&[244, 1, 0x20]);
    assert_eq!(k.key_data, &want[..]);
    auth.ptk = Some(derive_ptk(&auth.pmk, &AP, &STA, &auth.anonce, &k.nonce));
    let td = [0xddu8, 5, 0x00, 0x0f, 0xac, 0x20, 0x01];
    let ev = sup.on_eapol(&msg3_with(&auth, 2, &rsn_ie_psk_ccmp(), &td));
    assert!(ev.iter().any(|e| matches!(e, HsEvent::TransitionDisable(1))));
    assert_eq!(find_td_kde(&td), Some(1));
    assert_eq!(find_td_kde(&[0xdd, 5, 0, 0x0f, 0xac, 0x09, 1]), None);
    for n in 0..td.len() { let _ = find_td_kde(&td[..n]); let _ = find_element(&td[..n], 48); }
}

#[test]
fn msg3_rsne_compare_is_parsed_not_bytewise() {
    // Beacon: SAE (AKM 8), MFPC+MFPR, replay-counter bits 0x0c, a PMKID list is absent.
    let beacon = rsn_ie_build(0x000f_ac04, 8, 0xc0 | 0x0c, None);
    // Message 3: same security parameters, other (non-MFP) capability bits: accepted.
    let m3 = rsn_ie_build(0x000f_ac04, 8, 0xc0, None);
    assert_ne!(beacon, m3);
    let (mut sup, mut auth) = setup();
    sup.set_ap_ies(beacon.clone(), None, None);
    handshake_to_msg3(&mut sup, &mut auth);
    assert!(matches!(sup.on_eapol(&msg3_with(&auth, 2, &m3, &[])).last(), Some(HsEvent::Complete)));
    // AKM 8 stripped (a PSK-only RSNE): refused.
    let psk = rsn_ie_build(0x000f_ac04, 2, 0xc0 | 0x0c, None);
    let (mut sup, mut auth) = setup();
    sup.set_ap_ies(beacon.clone(), None, None);
    handshake_to_msg3(&mut sup, &mut auth);
    assert!(matches!(sup.on_eapol(&msg3_with(&auth, 2, &psk, &[])).as_slice(), [HsEvent::Downgrade(_)]));
    // MFPR/MFPC cleared: refused.
    let nomfp = rsn_ie_build(0x000f_ac04, 8, 0x0c, None);
    assert!(!rsne_equivalent(&beacon, &nomfp));
    // Two RSNEs in the beacon: message 3 may match either.
    let (mut sup, mut auth) = setup();
    sup.set_ap_ies_multi(vec![psk.clone(), beacon.clone()], None, None);
    handshake_to_msg3(&mut sup, &mut auth);
    assert!(matches!(sup.on_eapol(&msg3_with(&auth, 2, &m3, &[])).last(), Some(HsEvent::Complete)));
}

// ── a new 4-way handshake on a running link ─────────────────────────────────

/// Messages 1 and 2 of a new handshake with `anonce`; the AP's old keys.
fn rekey_to_msg2(sup: &mut Supplicant, auth: &mut Authenticator, counter: u64, anonce: [u8; 32], snonce: [u8; 32]) -> Option<Ptk> {
    assert!(sup.needs_snonce());
    sup.set_snonce(snonce);
    auth.anonce = anonce;
    let mut ev = sup.on_eapol(&auth.msg1(counter));
    assert_eq!(ev.len(), 1);
    let msg2 = expect_send(&mut ev);
    assert_eq!(parse_eapol_key(&msg2).unwrap().nonce, snonce);
    let old = auth.ptk.take();
    auth.check_msg2(&msg2, key_info::SECURE);
    assert!(sup.is_complete(), "the link goes on");
    old
}

#[test]
fn pairwise_rekey_installs_the_new_key_once() {
    let (mut sup, mut auth, tk) = handshake_to_complete();
    let old = rekey_to_msg2(&mut sup, &mut auth, 3, [0x99; 32], [0xa5; 32]).unwrap();
    let new_tk = auth.ptk.as_ref().unwrap().tk;
    assert_ne!(new_tk, tk);
    // The group key is the one in use: not installed again.
    let mut ev = sup.on_eapol(&auth.msg3(4, &[0x77; 16], [9; 8]));
    let msg4 = expect_send(&mut ev);
    auth.check_reply(&msg4, 4, key_info::TYPE_PAIRWISE | key_info::MIC | key_info::SECURE);
    assert!(matches!(&ev[..], [HsEvent::InstallPtk(k), HsEvent::Complete] if *k == new_tk));
    // Repeated: answered, nothing installed. Replayed: refused.
    assert!(matches!(sup.on_eapol(&auth.msg3(5, &[0x77; 16], [0; 8]))[..], [HsEvent::Send(_)]));
    assert!(matches!(sup.on_eapol(&auth.msg3(5, &[0x77; 16], [0; 8]))[..], [HsEvent::Error(_)]));
    // The group handshake runs under the new keys only.
    let gtk = [0x33; 16];
    let new = auth.ptk.replace(old);
    assert!(matches!(sup.on_eapol(&auth.group_msg1(6, 2, &gtk))[..], [HsEvent::Error(_)]));
    auth.ptk = new;
    assert!(matches!(sup.on_eapol(&auth.group_msg1(6, 2, &gtk))[..], [HsEvent::InstallGtk { key_id: 2, .. }, HsEvent::Send(_)]));
}

#[test]
fn rekey_can_bring_a_new_group_key() {
    let (mut sup, mut auth, _) = handshake_to_complete();
    rekey_to_msg2(&mut sup, &mut auth, 3, [0x99; 32], [0xa5; 32]);
    let ev = sup.on_eapol(&auth.msg3(4, &[0x55; 16], [0; 8]));
    assert!(matches!(ev[..], [HsEvent::Send(_), HsEvent::InstallPtk(_), HsEvent::InstallGtk { .. }, HsEvent::Complete]));
}

#[test]
fn each_handshake_needs_a_nonce_of_its_own() {
    let (mut sup, mut auth, tk) = handshake_to_complete();
    assert!(sup.needs_snonce());
    assert!(matches!(sup.on_eapol(&auth.msg1(3))[..], [HsEvent::Error("no nonce for a new handshake")]));
    // Even with the ANonce of before the keys are new ones.
    let anonce = auth.anonce;
    rekey_to_msg2(&mut sup, &mut auth, 3, anonce, [0xa5; 32]);
    let ev = sup.on_eapol(&auth.msg3(4, &[0x77; 16], [0; 8]));
    assert!(matches!(&ev[..], [HsEvent::Send(_), HsEvent::InstallPtk(k), HsEvent::Complete] if *k != tk));
    // Message 1 repeated within one handshake has the same answer.
    sup.set_snonce([0xc3; 32]);
    let a = expect_send(&mut sup.on_eapol(&auth.msg1(5)));
    let b = expect_send(&mut sup.on_eapol(&auth.msg1(6)));
    assert_eq!(parse_eapol_key(&a).unwrap().nonce, parse_eapol_key(&b).unwrap().nonce);
}

#[test]
fn message_1_alone_changes_nothing() {
    let (mut sup, auth, _) = handshake_to_complete();
    sup.set_snonce([0xa5; 32]);
    // Not authenticated: its counter counts for nothing.
    let mut other = build_eapol_key(2, 2 | key_info::TYPE_PAIRWISE | key_info::ACK, 16, &rc(u64::MAX), &[0x99; 32], &[]);
    assert!(matches!(sup.on_eapol(&other)[..], [HsEvent::Send(_)]));
    // The keys in use stay: message 3 repeated, group rekey.
    assert!(matches!(sup.on_eapol(&auth.msg3(3, &[0x77; 16], [0; 8]))[..], [HsEvent::Send(_)]));
    assert!(matches!(sup.on_eapol(&auth.group_msg1(4, 2, &[0x33; 16]))[..], [HsEvent::InstallGtk { .. }, HsEvent::Send(_)]));
    // An old counter is refused.
    other = build_eapol_key(2, 2 | key_info::TYPE_PAIRWISE | key_info::ACK, 16, &rc(4), &[0x99; 32], &[]);
    assert!(matches!(sup.on_eapol(&other)[..], [HsEvent::Error("message 1 replayed")]));
}

#[test]
fn rekey_message_3_must_match_the_beacon_too() {
    let (mut sup, mut auth, _) = handshake_to_complete();
    rekey_to_msg2(&mut sup, &mut auth, 3, [0x99; 32], [0xa5; 32]);
    sup.set_ap_ies(vec![48, 2, 1, 0], None, None);
    assert!(matches!(sup.on_eapol(&auth.msg3(4, &[0x77; 16], [0; 8]))[..], [HsEvent::Downgrade(_)]));
}

/// A station and its AP through many rekeys, with repeated and lost messages:
/// no key is used twice with one packet number, and nothing sent under an old
/// key is taken after the change.
#[test]
fn no_packet_number_is_used_twice_with_a_key() {
    use crate::wifi_frame::{fc, RxGuard, RxReject};
    use std::collections::HashSet;
    let (mut sup, mut auth, mut tk) = handshake_to_complete();
    let mut guard = RxGuard::new(AP, STA, true);
    guard.pairwise_key();
    let frame = |pn: u64, seq: u16| {
        let mut f = (0x0208u16 | fc::PROTECTED).to_le_bytes().to_vec();
        f.extend_from_slice(&[0, 0]);
        for a in [STA, AP, AP] { f.extend_from_slice(&a); }
        f.extend_from_slice(&(seq << 4).to_le_bytes());
        let p = pn.to_le_bytes();
        f.extend_from_slice(&[p[0], p[1], 0, 0x20, p[2], p[3], p[4], p[5]]);
        f.extend_from_slice(&[0xaa, 0xaa, 3, 0, 0, 0, 8, 0, 1, 2, 3, 4, 0, 0, 0, 0, 0, 0, 0, 0]);
        f
    };
    let (mut used, mut pn, mut counter, mut seq) = (HashSet::new(), 0u64, 2u64, 0u16);
    for round in 0..50u8 {
        for _ in 0..5 { pn += 1; assert!(used.insert((tk, pn))); }
        for n in 1..=9u64 { seq += 1; assert_eq!(guard.check(&frame(n, seq), true), Ok(())); }
        sup.set_snonce([round ^ 0x5a; 32]);
        auth.anonce = [round; 32];
        let mut m1 = Vec::new();
        for _ in 0..1 + round % 3 { counter += 1; m1 = sup.on_eapol(&auth.msg1(counter)); }
        auth.check_msg2(&expect_send(&mut m1), key_info::SECURE);
        for _ in 0..1 + round % 4 {
            counter += 1;
            for e in sup.on_eapol(&auth.msg3(counter, &[0x77; 16], [0; 8])) {
                match e {
                    HsEvent::InstallPtk(k) => {
                        assert_ne!(k, tk);
                        (tk, pn) = (k, 0);
                        guard.pairwise_key();
                    }
                    HsEvent::Send(_) => { pn += 1; assert!(used.insert((tk, pn))); }
                    HsEvent::Complete => {}
                    _ => panic!("unexpected event"),
                }
            }
        }
        // The first frame under the new key, then the same number again.
        seq += 1;
        assert_eq!(guard.check(&frame(1, seq), true), Ok(()));
        assert_eq!(guard.check(&frame(1, seq + 1), true), Err(RxReject::Replay));
        guard.pairwise_key();
    }
}
