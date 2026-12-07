//! Golden vectors for src/wifi_he.rs, derived by hand from Linux's
//! `mt7921_init_he_caps` / `mt76_connac_gen_ppe_thresh` /
//! `mt76_connac_mcu_sta_he_tlv{,_v2}` / `_uni_bss_he_tlv` and the 802.11ax
//! field values of include/linux/ieee80211.h (a 2x2 80 MHz HE station).
use crate::wifi_he::*;

fn h(s: &str) -> Vec<u8> {
    let s: String = s.split_whitespace().collect();
    (0..s.len()).step_by(2).map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap()).collect()
}

// STA, 5 GHz, nss 2, MT7921: mac / phy / MCS map 0xfffa / PPE (nss 2, 4 RUs).
const STA5_BODY: &str = "01 08 00 1a 40 00  44 70 ce 12 0d c0 b3 06 42 3f 00  fa ff fa ff  79 1c c7 71 1c c7 71";

#[test]
fn sta_5g_2x2_caps_element() {
    let c = our_he_cap(Chip::Mt7921, Band::B5g, 2, IfType::Station);
    assert_eq!(he_cap_body(&c), h(STA5_BODY));
    let mut want = h("ff 1d 23");
    want.extend(h(STA5_BODY));
    assert_eq!(he_cap_element(&c), want);
}

#[test]
fn sta_2g_caps_and_ppe() {
    let c = our_he_cap(Chip::Mt7921, Band::B2g, 2, IfType::Station);
    assert_eq!(c.phy[0], 0x22); // 40 MHz in 2G | RU mapping in 2G
    assert_eq!(c.ppe, h("19 1c c7 71")); // 2 RUs x 2 NSS x 6 bits
    assert_eq!(gen_ppe_thresh(1, Band::B5g), h("78 1c c7 71"));
}

#[test]
fn ap_caps_have_no_padding_bits_without_ppe_and_bsr() {
    let c = our_he_cap(Chip::Mt7921, Band::B5g, 2, IfType::Ap);
    assert_eq!(c.mac, [0x01, 0x00, 0x08, 0x1a, 0x44, 0x10]);
    assert_eq!(c.phy[0], 0x04);
    assert_eq!(c.phy[3], 0x12);
    assert_eq!(c.phy[6], 0xa0);
    assert_eq!(c.phy[9], 0x0c);
}

#[test]
fn mt7922_adds_160mhz() {
    let c = our_he_cap(Chip::Mt7922, Band::B5g, 2, IfType::Station);
    assert_eq!(c.phy[0], 0x4c);
    assert_eq!(c.phy[4], 0x6d);
    assert_eq!(c.phy[8], 0x4e);
    assert_eq!((c.rx_mcs_160, c.tx_mcs_160), (0xfffa, 0xfffa));
    let b = he_cap_body(&c);
    assert_eq!(b.len(), 17 + 8 + 7);
    assert_eq!(parse_he_cap(&b).unwrap(), c);
}

#[test]
fn one_stream_map() {
    let c = our_he_cap(Chip::Mt7921, Band::B5g, 1, IfType::Station);
    assert_eq!(c.rx_mcs_80, 0xfffe);
    assert_eq!(c.ppe, h("78 1c c7 71"));
}

#[test]
fn caps_round_trip_and_truncation() {
    for &(chip, band, ift) in &[
        (Chip::Mt7921, Band::B2g, IfType::Station),
        (Chip::Mt7921, Band::B5g, IfType::Ap),
        (Chip::Mt7922, Band::B6g, IfType::Station),
    ] {
        let c = our_he_cap(chip, band, 2, ift);
        let e = he_cap_element(&c);
        let ies = [h("00 04 41 6e 76 61"), e.clone()].concat();
        assert_eq!(find_he_cap(&ies).unwrap(), c);
        let body = &e[3..];
        for n in 0..body.len() {
            assert!(parse_he_cap(&body[..n]).is_none(), "len {n}");
        }
    }
}

#[test]
fn sta_rec_he_golden() {
    // The peer is an AP with our STA capabilities (loopback), 80 MHz.
    let peer = parse_he_cap(&h(STA5_BODY)).unwrap();
    let bits = [0, 3, 4, 6, 7, 8, 9, 10, 13, 14, 17, 18, 19, 20];
    let cap = bits.iter().fold(0u32, |a, b| a | 1 << b);
    let mut want = h("0e 00 1c 00");
    want.extend(cap.to_le_bytes());
    // t_frame_dur 2, max_ampdu_exp 3, bw_set 0x22, class A 1, dcm tx mode 2,
    // tx nss 0, rx mode 2, rx nss 0, dcm_max_ru 1, punc 0, pkt_ext 2, rsv
    want.extend(h("02 03 22 01 02 00 02 00 01 00 02 00"));
    want.extend(h("fa ff 00 00 00 00 00 00"));
    assert_eq!(sta_rec_he(&peer, false), want);
    assert_eq!(want.len(), 28);
}

#[test]
fn sta_rec_he_v2_golden() {
    let peer = parse_he_cap(&h(STA5_BODY)).unwrap();
    let mut want = h("19 00 1c 00");
    want.extend(h("01 08 00 1a 40 00  44 70 ce 12 0d c0 b3 06 42 3f 00"));
    want.push(2);
    want.extend(h("fa ff 00 00 00 00"));
    assert_eq!(sta_rec_he_v2(&peer, false), want);
    assert_eq!(want.len(), 28);
}

#[test]
fn sta_rec_160_uses_peer_160_maps() {
    let mut peer = our_he_cap(Chip::Mt7922, Band::B5g, 2, IfType::Ap);
    peer.rx_mcs_160 = 0xfffa;
    peer.rx_mcs_80 = 0xfffa;
    let t = sta_rec_he(&peer, true);
    assert_eq!(&t[20..26], &h("fa ff fa ff 00 00")[..]);
    let t = sta_rec_he(&peer, false);
    assert_eq!(&t[20..26], &h("fa ff 00 00 00 00")[..]);
    // 80+80 only when the peer advertises it
    peer.phy[0] |= PHY0_80P80MHZ_IN_5G;
    peer.rx_mcs_80p80 = 0xfffe;
    assert_eq!(&sta_rec_he_v2(&peer, true)[22..28], &h("fa ff fa ff fe ff")[..]);
}

#[test]
fn sta_rec_flags_for_bsr_bqr_and_stbc_above_80() {
    let mut peer = our_he_cap(Chip::Mt7921, Band::B5g, 2, IfType::Ap);
    peer.phy[7] |= PHY7_STBC_TX_ABOVE_80MHZ | PHY7_STBC_RX_ABOVE_80MHZ;
    let t = sta_rec_he(&peer, false);
    let cap = u32::from_le_bytes([t[4], t[5], t[6], t[7]]);
    assert!(cap & STA_REC_HE_CAP_BSR != 0 && cap & STA_REC_HE_CAP_BQR != 0);
    assert!(cap & STA_REC_HE_CAP_GT_80M_TX_STBC != 0 && cap & STA_REC_HE_CAP_GT_80M_RX_STBC != 0);
    assert_eq!(cap & STA_REC_HE_CAP_BW20_RU242_SUPPORT, 0); // AP caps carry no RU mapping
}

const OPER: &str = "ff 0a 24 f4 7f 00 05 fc ff 01 2a 00";

#[test]
fn he_oper_parse_and_rebuild() {
    let o = find_he_oper(&h(OPER)).unwrap();
    assert_eq!(o.pe_duration(), 4);
    assert_eq!(o.rts_threshold(), 1023);
    assert_eq!(o.bss_color(), Some(5));
    assert_eq!(o.mcs_nss, 0xfffc);
    assert_eq!(o.vht_oper, Some([1, 0x2a, 0]));
    assert_eq!(he_oper_element(&o), h(OPER));
}

#[test]
fn he_oper_disabled_color_6ghz_and_truncation() {
    // color 0x2a disabled, 6 GHz info present: ch 37, 80 MHz, ccfs 39, 0, min rate 0
    let params: u32 = OPER_6GHZ_OP_INFO | OPER_BSS_COLOR_DISABLED | (0x2a << 24);
    let o = HeOper { params, mcs_nss: 0xfffc, oper6: Some(He6Oper { primary: 37, control: 2, ccfs0: 39, ccfs1: 0, min_rate: 0 }), ..Default::default() };
    let b = he_oper_body(&o);
    assert_eq!(b, h("00 00 02 aa fc ff 25 02 27 00 00"));
    assert_eq!(parse_he_oper(&b).unwrap(), o);
    assert_eq!(o.bss_color(), None);
    for n in 0..b.len() {
        assert!(parse_he_oper(&b[..n]).is_none(), "len {n}");
    }
}

#[test]
fn bss_info_he_golden() {
    let o = find_he_oper(&h(OPER)).unwrap();
    let ours = our_he_cap(Chip::Mt7921, Band::B5g, 2, IfType::Station);
    // rts 1023 (0x03ff), pe 4, su_disable 0, tx 80 0xfffa, 160/80+80 zero.
    let want = h("05 00 10 00 ff 03 04 00 fa ff 00 00 00 00 00 00");
    assert_eq!(bss_info_he(&o, &ours), want);
    let req = bss_info_he_req(3, &o, &ours, true);
    assert_eq!(req.len(), 28);
    assert_eq!(&req[..4], &h("03 00 00 00")[..]);
    assert_eq!(&req[20..], &h("04 00 08 00 01 05 00 00")[..]);
    let off = bss_info_he_req(3, &o, &ours, false);
    assert_eq!(&off[20..], &h("04 00 08 00 00 00 00 00")[..]);
}

#[test]
fn bss_info_he_defaults_when_zero() {
    let o = HeOper { params: OPER_BSS_COLOR_DISABLED, ..Default::default() };
    let ours = our_he_cap(Chip::Mt7922, Band::B5g, 2, IfType::Station);
    let t = bss_info_he(&o, &ours);
    assert_eq!(&t[4..8], &h("ff 03 04 00")[..]);
    assert_eq!(&t[8..14], &h("fa ff fa ff 00 00")[..]);
}

#[test]
fn six_ghz_capa() {
    // density 5 (4 us), A-MPDU exp 7, MPDU 11454 (2), both antenna patterns
    let vht = 2 | (7 << 23) | (1 << 28) | (1 << 29);
    let c = he_6ghz_capa(5, vht);
    assert_eq!(c, 0x0005 | 0x0038 | 0x0080 | 0x1000 | 0x2000);
    assert_eq!(he_6ghz_capa_element(c), h("ff 03 3b bd 30"));
    assert_eq!(sta_rec_he_6g(c), h("17 00 08 00 bd 30 00 00"));
    assert_eq!(sta_rec_he_tlvs(&parse_he_cap(&h(STA5_BODY)).unwrap(), false, Some(c)).len(), 3);
}
