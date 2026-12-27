//! Golden vectors derived by hand from the Linux struct layouts and field
//! macros (mt76_connac_mcu.h, mt76_connac2_mac.h); see src/mt76/mcu.rs.
use crate::mcu::*;

fn h(s: &str) -> Vec<u8> {
    let s: String = s.split_whitespace().collect();
    (0..s.len()).step_by(2).map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap()).collect()
}

#[test]
fn command_id_fields() {
    assert_eq!(mcu_cmd(cmd::PATCH_SEM_CONTROL), 0x10);
    assert_eq!(mcu_ext_cmd(ext::STA_REC_UPDATE), 0x2500 | 0xed);
    assert_eq!(mcu_ext_query(ext::EFUSE_ACCESS), 0x1_0000 | 0x0100 | 0xed);
    assert_eq!(mcu_uni_cmd(uni::ROC), 0x2_0027);
    assert_eq!(mcu_uni_query(uni::GET_STAT_INFO), 0x3_0023);
    assert_eq!(mcu_ce_cmd(ce::GET_NIC_CAPAB), 0x4_008a);
    assert_eq!(mcu_ce_query(ce::REG_READ), 0x5_00c0);
    assert_eq!(mcu_wa_cmd(cmd::WA_PARAM), 0x8_00c4);
}

#[test]
fn seq_runs_1_to_15() {
    let mut s = McuSeq::new();
    let v: Vec<u8> = (0..32).map(|_| s.next()).collect();
    assert_eq!(&v[..16], &[1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 1]);
    assert!(v.iter().all(|&x| (1..=15).contains(&x)));
}

#[test]
fn mcu_txd_patch_sem_get() {
    let mut s = McuSeq::new();
    let (b, seq) = fill_message(&mut s, mcu_cmd(cmd::PATCH_SEM_CONTROL), &patch_sem_ctrl(true));
    assert_eq!(seq, 1);
    let mut want = h("44000041 00000180");
    want.extend(vec![0u8; 24]);
    // len=36 pq_id=0x8000 | cid=0x10 pkt=a0 set_query=NA seq=1
    want.extend(h("2400 0080 10 a0 03 01"));
    want.extend(h("00 00 00 00"));
    want.extend(vec![0u8; 20]);
    want.extend(h("01000000"));
    assert_eq!(b, want);
    assert_eq!(b.len(), 68);
}

#[test]
fn mcu_txd_ext_and_ce_set_query() {
    let mut s = McuSeq::new();
    // EXT: ext_cid set, SET, ext_cid_ack = 1
    let (b, _) = fill_message(&mut s, mcu_ext_cmd(ext::DEV_INFO_UPDATE), &[]);
    assert_eq!(&b[36..44], &h("ed a0 01 01 00 2a 00 01")[..]);
    // EXT query
    let (b, _) = fill_message(&mut s, mcu_ext_query(ext::EFUSE_ACCESS), &[]);
    assert_eq!(&b[36..44], &h("ed a0 00 02 00 01 00 01")[..]);
    // CE: no ext_cid, set_query SET, ack 0
    let (b, _) = fill_message(&mut s, mcu_ce_cmd(ce::SET_ROC), &[]);
    assert_eq!(&b[36..44], &h("1c a0 01 03 00 00 00 00")[..]);
    // CE query
    let (b, _) = fill_message(&mut s, mcu_ce_query(ce::GET_NIC_CAPAB), &[]);
    assert_eq!(&b[36..44], &h("8a a0 00 04 00 00 00 00")[..]);
    // WA: s2d H2C
    let (b, _) = fill_message(&mut s, mcu_wa_cmd(cmd::WA_PARAM), &[]);
    assert_eq!(b[42], MCU_S2D_H2C);
    assert_eq!(b[38], MCU_Q_NA);
}

#[test]
fn uni_txd_dev_info() {
    let mut s = McuSeq::new();
    let pl = vec![0xAAu8; 16];
    let (b, seq) = fill_message(&mut s, mcu_uni_cmd(uni::DEV_INFO_UPDATE), &pl);
    assert_eq!(seq, 1);
    let mut want = h("40000041 00000180");
    want.extend(vec![0u8; 24]);
    // len=32 cid=0x0001 | rsv=0 pkt=a0 frag=0 seq=1 | csum=0 s2d=0 option=7 | rsv1
    want.extend(h("2000 0100 00 a0 00 01 0000 00 07 00000000"));
    want.extend(&pl);
    assert_eq!(b, want);
    assert_eq!(b.len(), 64);
}

#[test]
fn fw_scatter_is_raw_but_takes_a_seq() {
    let mut s = McuSeq::new();
    let (b, seq) = fill_message(&mut s, mcu_cmd(cmd::FW_SCATTER), &[1, 2, 3]);
    assert_eq!((b, seq), (vec![1, 2, 3], 1));
    assert_eq!(s.next(), 2);
}

fn rxd(eid: u8, seq: u8, option: u8, ext_eid: u8, tail: &[u8]) -> Vec<u8> {
    let mut v = vec![0u8; 24];
    v.extend_from_slice(&((36 + tail.len()) as u16).to_le_bytes());
    v.extend_from_slice(&0u16.to_le_bytes());
    v.extend_from_slice(&[eid, seq, option, 0, ext_eid, 0, 0, 0]);
    assert_eq!(v.len(), MCU_RXD_LEN);
    v.extend_from_slice(tail);
    v
}

#[test]
fn rxd_parse_and_classify() {
    let e = rxd(event::SCAN_DONE, 5, 0, 0, &[]);
    let r = McuRxd::parse(&e).unwrap();
    assert_eq!((r.eid, r.seq, r.len), (0x0d, 5, 36));
    assert_eq!(classify_rx_event(&r), RxClass::Unsolicited);
    assert_eq!(McuRxd::parse(&e[..35]), Err(McuErr::Short));
    let r = McuRxd::parse(&rxd(0x01, 3, 0, 0, &[])).unwrap();
    assert_eq!(classify_rx_event(&r), RxClass::Response);
    let r = McuRxd::parse(&rxd(0x01, 0, 0, 0, &[])).unwrap();
    assert_eq!(classify_rx_event(&r), RxClass::Unsolicited);
    let r = McuRxd::parse(&rxd(0x27, 0, MCU_UNI_CMD_UNSOLICITED_EVENT, 0, &[])).unwrap();
    assert_eq!(classify_rx_event(&r), RxClass::UniUnsolicited);
    let r = McuRxd::parse(&rxd(0x06, 0, 0, 0, &[])).unwrap();
    assert_eq!(classify_rx_event(&r), RxClass::Response);
    let r = McuRxd::parse(&rxd(0x33, 4, 0, event::EXT_RATE_REPORT, &[])).unwrap();
    assert_eq!(classify_rx_event(&r), RxClass::Unsolicited);
}

#[test]
fn parse_response_rules() {
    let c = mcu_cmd(cmd::PATCH_SEM_CONTROL);
    // data starts at sizeof(rxd) - 4 = 32: the semaphore answer byte
    // (byte 32 is the header's ext_eid slot, which the firmware reuses)
    let e = rxd(event::MT_PATCH_SEM, 2, 0, PATCH_NOT_DL_SEM_SUCCESS as u8, &[]);
    let r = parse_response(c, Some(&e), 2).unwrap();
    assert_eq!(r.ret, PATCH_NOT_DL_SEM_SUCCESS);
    assert_eq!(parse_response(c, Some(&e), 3), Err(McuErr::Again));
    assert_eq!(parse_response(c, None, 2), Err(McuErr::Timeout));

    let uc = mcu_uni_cmd(uni::STA_REC_UPDATE);
    let e = rxd(0x01, 7, 0, 0, &h("03000000 00000000"));
    assert_eq!(parse_response(uc, Some(&e), 7).unwrap().ret, 0);
    let e = rxd(0x01, 7, 0, 0, &h("03000000 02000000"));
    assert_eq!(parse_response(uc, Some(&e), 7).unwrap().ret, 2);
    // an uni event for another command is not ours: the wait goes on
    let e = rxd(0x01, 7, 0, 0, &h("02000000 00000000"));
    assert_eq!(parse_response(uc, Some(&e), 7), Err(McuErr::Again));
    // cut off in the middle
    let e = rxd(0x01, 7, 0, 0, &h("03000000 000000"));
    assert_eq!(parse_response(uc, Some(&e), 7), Err(McuErr::Short));

    let rr = mcu_ce_query(ce::REG_READ);
    let e = rxd(0x05, 1, 0, 0, &h("78563412 efbeadde"));
    assert_eq!(parse_response(rr, Some(&e), 1).unwrap().ret, 0xdeadbeefu32 as i32);

    // default: payload after the RXD
    let e = rxd(0x01, 9, 0, 0, &[1, 2, 3]);
    let r = parse_response(mcu_cmd(cmd::FW_START_REQ), Some(&e), 9).unwrap();
    assert_eq!((r.ret, r.payload), (0, &[1u8, 2, 3][..]));
}

#[test]
fn download_payloads() {
    assert_eq!(patch_sem_ctrl(true), h("01000000"));
    assert_eq!(patch_sem_ctrl(false), h("00000000"));
    assert_eq!(start_patch(), h("00000000"));
    assert_eq!(start_firmware(0x0090_0000, FW_START_OVERRIDE), h("01000000 00009000"));
    let (c, p) = init_download(0x20_0000, 0x1234, DL_MODE_NEED_RSP);
    assert_eq!((c, p), (0x05, h("00002000 34120000 00000080")));
    let (c, _) = init_download(0x90_0000, 1, 0);
    assert_eq!(c, 0x05);
    let (c, p) = init_download(0x7c05_0000, 0x40, DL_MODE_ENCRYPT | DL_MODE_NEED_RSP);
    assert_eq!((c, p), (0x01, h("0000057c 40000000 01000080")));
}

#[test]
fn nic_capab() {
    let mut p = h("0300 0000");
    // MAC_ADDR (7), len 8
    p.extend(h("07000000 08000000 00 11 22 33 44 55 00 00"));
    // 6G (0x18), len 4
    p.extend(h("18000000 04000000 01 00 00 00"));
    // CHIP_CAP (0x20), len 8
    p.extend(h("20000000 08000000 0100000000000080"));
    let n = parse_nic_capab(&p).unwrap();
    assert_eq!(n.mac_addr, Some([0, 0x11, 0x22, 0x33, 0x44, 0x55]));
    assert_eq!(n.has_6ghz, Some(true));
    assert_eq!(n.chip_cap, Some(0x8000_0000_0000_0001));
    // a truncated element ends the walk
    let n = parse_nic_capab(&p[..19]).unwrap();
    assert_eq!(n.mac_addr, None);
    assert_eq!(parse_nic_capab(&p[..3]), Err(McuErr::Short));
    assert_eq!(fw_log_2_host(2), h("02000000"));
}

fn vif() -> VifLink {
    VifLink { bss_idx: 0, omac_idx: 0, band_idx: 0, wmm_idx: 0, link_idx: 0 }
}

#[test]
fn uni_dev_and_bss() {
    let mac = [0x02, 0x11, 0x22, 0x33, 0x44, 0x55];
    assert_eq!(uni_dev_info(&vif(), &mac, true), h("00 00 0000 0000 0c00 01 00 021122334455"));
    let b = uni_bss_basic_sta(&vif(), 0x2a, true);
    assert_eq!(b.len(), 4 + 32);
    assert_eq!(
        b,
        h("00000000 0000 2000 01 00 00 00 01000100 01 00 000000000000 2a00 0000 00 00 2a00 0000 00 00")
    );
}

#[test]
fn sta_rec() {
    let peer = [0x02, 0xaa, 0xbb, 0xcc, 0xdd, 0xee];
    let basic = sta_rec_basic_ap(1, &peer, true, CONN_STATE_CONNECT, true);
    assert_eq!(basic, h("0000 1400 02000100 01 01 0100 02aabbccddee 0300"));
    let st = sta_rec_state(2, 0);
    assert_eq!(st, h("0700 0c00 00000000 02 00 00 00"));
    let none = sta_rec_basic_ap(0, &peer, false, CONN_STATE_DISCONNECT, true);
    assert_eq!(&none[18..], &h("0100")[..]);
    let bc = sta_rec_basic_bc(None, 0, CONN_STATE_CONNECT, true);
    assert_eq!(bc, h("0000 1400 20000100 01 00 0000 ffffffffffff 0300"));
    let req = sta_req(0, 0x2a, 0, &[basic.clone(), st.clone()]);
    assert_eq!(&req[..8], &h("00 2a 0200 01 00 00 00")[..]);
    assert_eq!(req.len(), 8 + basic.len() + st.len());
    let hi = sta_req(1, 0x123, 5, &[]);
    assert_eq!(hi, h("01 23 0000 01 05 01 00"));
}

#[test]
fn roc() {
    // ch 153 (5 GHz) centre 153, JOIN, 100 ms
    let a = roc_acquire(0, 3, 153, 153, 2, MT7921_ROC_REQ_JOIN, 100);
    assert_eq!(
        a,
        h("00000000 0000 1800 00 03 99 00 02 00 99 00 00 99 00 00 64000000 ff000000")
    );
    assert_eq!(a.len(), 4 + 24);
    // control channel below centre: SCA (1), above: SCB (3)
    assert_eq!(roc_acquire(0, 1, 36, 38, 2, 1, 1)[4 + 7], 1);
    assert_eq!(roc_acquire(0, 1, 40, 38, 2, 1, 1)[4 + 7], 3);
    assert_eq!(roc_abort(0, 3), h("00000000 0100 0c00 00 03 ff 00 00 00 00 00"));

    // grant event, tlv at rxd + 4
    let mut tail = vec![0u8; 4];
    tail.extend(h("0000 1400 00 03 00 99 00 02 00 00 00 00 ff 00 64000000"));
    let e = rxd(event::UNI_ROC, 0, MCU_UNI_CMD_UNSOLICITED_EVENT, 0, &tail);
    let g = parse_roc_grant(&e).unwrap().unwrap();
    assert_eq!(
        g,
        RocGrant { bss_idx: 0, token: 3, status: 0, primary_channel: 153, reqtype: 0, max_interval_ms: 100 }
    );
    let mut bad = e.clone();
    bad[MCU_RXD_LEN + 4] = 1;
    assert_eq!(parse_roc_grant(&bad), Ok(None));
    assert_eq!(parse_roc_grant(&e[..50]), Err(McuErr::Short));
}

#[test]
fn beacon_loss_and_chan_domain() {
    let e = rxd(event::BSS_BEACON_LOSS, 0, 0, 0, &h("00 04 0000"));
    assert_eq!(parse_beacon_loss(&e), Ok((0, 4)));
    let d = channel_domain(*b"US", &[(1, 0), (36, 0x10)], 1, 1, 0);
    assert_eq!(d, h("5553 0000 00 03 03 00 01 01 00 00  0100 0000 00000000  2400 0000 10000000"));
}

#[test]
fn hw_scan_request_layout() {
    let chans: Vec<(u8, u8)> = (0..40).map(|i| (1 + (i > 12) as u8, i as u8 + 1)).collect();
    let q = hw_scan(0x85, 0, &ScanReq { active: true, ssid: b"net".to_vec(), chans, ies: vec![1, 2, 0x82, 0x84] });
    assert_eq!(q.len(), 1186);
    assert_eq!(q[..16], h("85 00 01 04 01 02 20 01  03000000 6e6574 00")[..]);
    assert!(q[16..158].iter().all(|&b| b == 0));
    assert_eq!((q[158], q[159]), (4, 32));
    assert_eq!(q[160..162], [1, 1]);
    assert_eq!(q[222..230], h("02 20 0400 01 02 82 84")[..]);
    assert_eq!(q[826..834], h("08 00 0000 02 21 02 22")[..]);
    assert_eq!(q[1110..1116], [0xff; 6]);
    assert_eq!(q[1185], 1);

    let q = hw_scan(1, 0, &ScanReq::default());
    assert_eq!(q[..8], h("01 00 00 01 00 00 20 01")[..], "passive, wildcard");
    assert_eq!((q[158], q[159], q[826], q[1185]), (0, 0, 0, 0));
    assert_eq!(cancel_hw_scan(5), [5, 0, 0, 0]);
    // oversized input is cut, not a panic
    let q = hw_scan(1, 0, &ScanReq { active: true, ssid: vec![7; 40], chans: vec![(1, 1); 65], ies: vec![9; 700] });
    assert_eq!((q.len(), q[8], q[158], q[224], q[225]), (1186, 32, 0, 0x58, 2));
}

#[test]
fn init_commands() {
    assert_eq!(efuse_buffer_mode(), h("00 01 0000"));
    let mut want = h("50050000 00000000");
    want.extend([0; 16]);
    assert_eq!(efuse_access(EE_HW_TYPE), want);
    want[8 + 0xb] = 0x31;
    assert_eq!(parse_efuse_access(&want, EE_HW_TYPE), Some(0x31));
    assert_eq!(parse_efuse_access(&want[..12], EE_HW_TYPE), None);
    assert_eq!(rts_thresh(0x92b, 0), h("01 00 0000 2b090000 02000000"));
    let rule = crate::fw::ClcRule { alpha2: *b"00", kind: *b"-0", data: &[7, 8, 9] };
    let c = set_clc(1, ENVIRON_INDOOR, true, &rule);
    assert_eq!(c.len(), 79);
    assert_eq!(c[..15], h("01 00 4f00 01 01 00 01 3030 2d30 00 ff 00")[..]);
    assert_eq!(c[74..], [0, 0, 7, 8, 9]);
}

#[test]
fn bss_and_edca_requests() {
    assert_eq!(bss_qos(true), h("0f00 0800 01 000000"));
    // channel 36 of an 80 MHz block around 42, two chains
    assert_eq!(uni_bss_rlm(0, 36, 42, CMD_CBW_80MHZ, 1, 3), h("00000000 0200 1000 24 2a 00 02 02 03 01 04 01 01 0000"));
    assert_eq!(uni_bss_rlm(1, 6, 6, CMD_CBW_20MHZ, 0, 1), h("01000000 0200 1000 06 06 00 00 01 01 01 00 00 00 0000"));
    let e = |a, b, c, d| Edca { cw_min: a, cw_max: b, txop: c, aifs: d };
    let q = set_edca(0, 0, true, &[e(3, 7, 47, 2), e(7, 15, 94, 2), e(15, 1023, 0, 3), e(0, 0, 0, 7)]);
    assert_eq!(
        q,
        h("0700 0f00 5e00 0200 0000  0300 0700 2f00 0200 0000  0f00 ff03 0000 0300 0000  0500 0a00 0000 0700 0000  00 01 00 00")
    );
}

#[test]
fn station_capability_tlvs() {
    assert_eq!(sta_rec_ht(0x09ef), h("0900 0800 ef09 0000"));
    assert_eq!(sta_rec_vht(0x0390_59b2, 0xfffa, 0xfffa), h("0a00 1000 b2599003 faff faff 00000000"));
    assert_eq!(sta_rec_hw_amsdu(true), h("0f00 0800 08 01 01 00"));
    assert_eq!(sta_rec_phy(0x150, PHY_TYPE_OFDM | PHY_TYPE_HT | PHY_TYPE_VHT, 3, 5, 0x8c), h("1500 0c00 5001 38 17 00 8c 00 00"));
    let mut m = [0u8; 10];
    m[0] = 0xff;
    m[1] = 0xff;
    // 2.4 GHz: all four CCK and eight OFDM rates; 5 GHz: eight OFDM rates
    assert_eq!(sta_rec_ra(true, 0xfff, &m), h("0100 1000 cf3f ffff 0000000000000000"));
    assert_eq!(sta_rec_ra(false, 0xff, &m), h("0100 1000 c03f ffff 0000000000000000"));
    assert_eq!(sta_rec_ba_rx(5, true, 0x123, 64, true), h("0600 0c00 05 02 01 20 2301 4000"));
}

#[test]
fn key_tlvs() {
    let k = sta_rec_key(CIPHER_AES_CCMP, 1, &[0xaa; 16]);
    assert_eq!(k.len(), 44);
    assert_eq!(k[..12], h("1100 2c00 00 01 0000 05 24 01 10")[..]);
    assert_eq!((&k[12..28], &k[28..]), (&[0xaa; 16][..], &[0; 16][..]));
    let k = sta_rec_key_bip(2, &[0xaa; 16], &[0xbb; 16]);
    assert_eq!(k.len(), 80);
    assert_eq!(k[..12], h("1100 5000 00 02 0000 05 24 02 10")[..]);
    assert_eq!(k[44..48], h("0a 24 00 10")[..]);
    assert_eq!((&k[12..28], &k[48..64]), (&[0xaa; 16][..], &[0xbb; 16][..]));
}

#[test]
fn nested_wtbl_block() {
    let peer = [2, 0xaa, 0, 0, 0, 1];
    let mut n = wtbl_generic(&peer, 0, true, 5).to_vec();
    n.push(wtbl_hdr_trans());
    n.extend(wtbl_ht(0x0001, 2, 5, Some(7 << 23 | 1 << 4)));
    let b = sta_rec_wtbl(0x101, WTBL_RESET_AND_SET, &n);
    let mut want = h("0d00 5400 01 01 0600 01 000000");
    want.extend(h("0000 1400 02aa00000001 00 00 00 01 00 00 0500 00 00"));
    want.extend(h("0100 0c00 00 01 01 01 00000000"));
    want.extend(h("0600 0800 01 00 01 00"));
    want.extend(h("0200 0c00 01 01 07 05 00000000"));
    want.extend(h("0300 0c00 01 00 01 00 00000000"));
    want.extend(h("0d00 0800 00 000000"));
    assert_eq!(b, want);
    let ba = wtbl_ba_rx(&peer, 3, true, 64);
    assert_eq!(ba, h("0800 1c00 03 02 0000 0000 00 00 4000 02aa00000001 03 00 01 00 00000000"));
    assert_eq!(wtbl_ba_rx(&peer, 3, false, 64)[12..14], [0, 0]);
}
