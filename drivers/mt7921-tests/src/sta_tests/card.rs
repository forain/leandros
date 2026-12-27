//! `mt76/sta.rs` end to end: the station code joins the access point of the parent module over
//! `mt76/sim.rs` (rings, firmware commands, descriptors), then frames, keys and block-ack
//! sessions run over the link.
use super::*;
use crate::bus::SharedMem;
use crate::dma::{Dev, Layout};
use crate::fw_tests::{patch_file, ram_file};
use crate::mcu;
use crate::op;
use crate::regs::*;
use crate::sim::{mk_event, mk_rx_frame_ext, mk_tx_free, mk_txs, AirFrame, RxExtra, Sim, SimConfig};
use crate::sta::{build_txd, channel_of, Env, Station, TxInfo, AP_WCID, GROUP_WCID};
use crate::wifi_ht as ht;
use std::cell::{Cell, RefCell};
use std::rc::Rc;

/// Clock and frame queues; time passes only in `sleep`.
#[derive(Clone, Default)]
struct TestEnv {
    clock: Rc<Cell<u64>>,
    tx: Rc<RefCell<VecDeque<Vec<u8>>>>,
    rx: Rc<RefCell<Vec<Vec<u8>>>>,
}
impl Env for TestEnv {
    fn now_ms(&self) -> u64 { self.clock.get() + 1000 }
    fn random(&self, out: &mut [u8]) { rng(self.clock.get() + 0x5eed)(out) }
    fn log(&self, _m: &str) {}
    fn rx(&self, eth: Vec<u8>) { self.rx.borrow_mut().push(eth) }
    fn tx(&self) -> Option<Vec<u8>> { self.tx.borrow_mut().pop_front() }
    fn sleep(&self, ms: u64) { self.clock.set(self.clock.get() + ms.max(1)) }
}

/// The parent's AP on the simulated air.
struct ApAir {
    ap: Rc<RefCell<Fake>>,
    seq: u16,
}
impl ApAir {
    fn replies(&mut self) -> Vec<AirFrame> {
        let mut ap = self.ap.borrow_mut();
        let mut out = Vec::new();
        while let Some(SaeWait::Frame(f)) = ap.q_mgmt.pop_front() { out.push(f); }
        while let Some(HsRx::Eapol(e)) = ap.q_hs.pop_front() {
            self.seq += 1;
            out.push(ht::build_qos_data_from_ap(&e, &AP, 0, self.seq, false).unwrap());
        }
        out.into_iter().map(|frame| AirFrame { frame, rssi: -48 }).collect()
    }
}
impl crate::sim::Air for ApAir {
    fn on_scan_channel(&mut self, band: u8, chan: u8) -> Vec<AirFrame> {
        if (band, chan) != (2, 36) { return vec![]; }
        let mut b = vec![0; 8];
        b.extend_from_slice(&[100, 0, 0x11, 0x04, 0, SSID.len() as u8]);
        b.extend_from_slice(SSID);
        vec![AirFrame { frame: mgmt(wf::fc::STYPE_BEACON, &[0xff; 6], &AP, &b), rssi: -48 }]
    }
    fn on_tx(&mut self, frame: &[u8], chan: u8) -> Vec<AirFrame> {
        assert_eq!(chan, 36, "sent on the network's channel");
        let fc = wf::frame_control(frame).unwrap();
        if wf::is_mgmt(fc) {
            let _ = self.ap.borrow_mut().tx_mgmt(frame, chan);
        } else {
            let body = &frame[wf::hdr_len(fc)..];
            if body.get(6..8) == Some(&[0x88, 0x8e]) { self.ap.borrow_mut().on_msg2_or_4(&body[8..]); }
        }
        self.replies()
    }
}

type St = Station<Sim<SharedMem>, SharedMem, TestEnv>;

struct Rig {
    st: St,
    sess: Session,
    ap: Rc<RefCell<Fake>>,
    env: TestEnv,
    mem: SharedMem,
}

fn rig(cfg: ApCfg) -> Rig {
    let (p, r) = (
        patch_file(&[(300, 0x0020_0000, 300, 0), (4200, 0x0020_1000, 4200, 0x0100_0002)]),
        ram_file(&[(5000, 0x0090_0000, 0x20, 0), (100, 0x0040_0000, 0x03, 0), (64, 0, 0x40, 2)]),
    );
    let mem = SharedMem::new(0x1000_0000, 4 << 20);
    let sim = Sim::new(SimConfig { mac: STA, ..Default::default() }, &p, &r, mem.clone()).unwrap();
    let mut d = Dev::new(sim, mem.clone(), Layout::small());
    let info = op::bring_up(&mut d, &p, &r).unwrap();
    let ap = Rc::new(RefCell::new(Fake::new(cfg)));
    d.r.bus.set_air(Box::new(ApAir { ap: ap.clone(), seq: 0 }));
    let env = TestEnv::default();
    Rig { st: Station::new(d, env.clone(), &info), sess: Session::new(STA), ap, env, mem }
}

/// The parent's network with WMM, HT 40 MHz and VHT 80 MHz.
fn wide(mut b: wf::Bss) -> wf::Bss {
    let h = ht::HtCfg { rx_streams: 2, tx_streams: 2, ldpc: true, stbc: true, sgi20: true, sm_ps: ht::SM_PS_DISABLED, ht40: true };
    b.ies.extend_from_slice(&ht::ht_cap_ie(&h));
    let mut op = vec![61, 22, 36, 0x05];
    op.resize(24, 0);
    b.ies.extend_from_slice(&op);
    b.ies.extend_from_slice(&ht::vht_cap_ie(&h));
    b.ies.extend_from_slice(&[192, 5, 1, 42, 0, 0, 0]);
    b.ies.extend_from_slice(&ht::wmm_info_ie(0));
    b
}

impl Rig {
    fn join(&mut self, sec: Sec) -> Result<(), StaFail> {
        let b = self.ap.borrow().air.cfg.bss();
        self.join_bss(sec, &b)
    }
    fn join_bss(&mut self, sec: Sec, b: &wf::Bss) -> Result<(), StaFail> {
        let mut c = cfg_for(sec);
        (c.rates, c.extra_ies) = self.st.assoc_cfg(b);
        self.st.connect(b, &c, &mut self.sess, &mut |_| {}, &|| false)
    }
    fn run(&mut self, ms: u64) -> Option<StaFail> { self.st.run(&mut self.sess, ms, &|| false) }
    fn sim(&mut self) -> &mut Sim<SharedMem> { &mut self.st.dev.r.bus }
    fn clean(&mut self) {
        let e = self.sim().take_errors();
        assert!(e.is_empty(), "{e:?}");
    }
    /// A data frame of the AP, decrypted by the card when `pn` is given.
    fn from_ap(&mut self, eth: &[u8], tid: u8, seq: u16, key_id: u8, pn: Option<u64>) {
        let mut f = ht::build_qos_data_from_ap(eth, &AP, tid, seq, false).unwrap();
        if pn.is_some() { f[1] |= 0x40; }
        self.inject(&f, key_id, pn, 0);
    }
    fn inject(&mut self, f: &[u8], key_id: u8, pn: Option<u64>, amsdu: u8) {
        let ccmp_pn = pn.map(|p| p.to_be_bytes()[2..].try_into().unwrap());
        let x = RxExtra { group4: true, ccmp_pn, key_id, amsdu, wlan_idx: AP_WCID, ..Default::default() };
        self.sim().inject_rx(mk_rx_frame_ext(f, -48, 36, &x));
    }
    fn received(&self) -> Vec<Vec<u8>> { std::mem::take(&mut *self.env.rx.borrow_mut()) }
}

fn eth(dst: &[u8; 6], src: &[u8; 6], n: u8) -> Vec<u8> {
    let mut v = dst.to_vec();
    v.extend_from_slice(src);
    v.extend_from_slice(&[0x08, 0x00, 0x45, 0]);
    v.extend_from_slice(&[n; 30]);
    v
}

const HOST: [u8; 6] = [0x02, 0, 0, 0, 0, 9];

fn dw(txd: &[u8], i: usize) -> u32 { u32::from_le_bytes(txd[i * 4..i * 4 + 4].try_into().unwrap()) }

#[test]
fn a_scan_finds_the_network() {
    let mut r = rig(ApCfg::new(Sec::Open));
    let l = r.st.scan(&[SSID.to_vec()], &|| false).unwrap().unwrap();
    assert_eq!(l.len(), 1);
    assert_eq!((l[0].0.bssid, l[0].0.channel, l[0].1), (AP, 36, -48));
    assert_eq!(l[0].0.ssid, SSID);
    assert!(r.st.scan(&[], &|| true).unwrap().is_none(), "stopped");
    r.clean();
}

#[test]
fn an_open_network_carries_frames_and_leaves_nothing_behind() {
    let mut r = rig(ApCfg::new(Sec::Open));
    for _ in 0..2 {
        r.join(Sec::Open).unwrap();
        r.clean();
        assert!(r.st.connected());
        let b = r.sim().bss(0).unwrap().clone();
        assert_eq!((b.conn_state, b.bmc_wlan_idx), (0, GROUP_WCID));
        let s = r.sim().sta(AP_WCID).unwrap().clone();
        assert_eq!((s.peer, s.aid, s.state), (AP, 7, 2));
        assert_eq!(r.sim().sta(GROUP_WCID).unwrap().peer, AP);
        r.env.tx.borrow_mut().push_back(eth(&HOST, &STA, 1));
        r.from_ap(&eth(&STA, &HOST, 2), 0, 1, 0, None);
        assert!(r.run(10).is_none());
        assert_eq!(r.received(), [eth(&STA, &HOST, 2)]);
        let t = r.sim().tx_frames.last().unwrap().clone();
        assert_eq!(wf::addr3(&t.frame), Some(HOST));
        assert_eq!(dw(&t.txd, 3) & 2, 0, "not encrypted");
        assert!(r.st.signal().is_none() || r.st.signal() == Some(-50));
        r.st.leave(&mut r.sess, true);
        let t = r.sim().tx_frames.last().unwrap().clone();
        assert_eq!(wf::subtype(wf::frame_control(&t.frame).unwrap()), wf::fc::STYPE_DEAUTH);
        assert!(r.sim().sta(AP_WCID).is_none());
        assert_eq!(r.sim().bss(0).unwrap().conn_state, 1);
        assert_eq!(r.st.dev.tokens_in_flight(), 0);
        assert!(!r.st.broken && !r.st.connected());
        r.clean();
        // What comes now is for nobody.
        r.from_ap(&eth(&STA, &HOST, 3), 0, 2, 0, None);
        r.st.idle().unwrap();
        assert!(r.received().is_empty());
    }
    op::shutdown(&mut r.st.dev).unwrap();
    assert_eq!(r.mem.live_bytes(), 0);
}

#[test]
fn wpa2_installs_both_keys_and_takes_only_fresh_encrypted_frames() {
    let mut r = rig(ApCfg::new(Sec::Psk));
    r.join(Sec::Psk).unwrap();
    r.clean();
    assert!(r.ap.borrow().air.msg4_seen);
    let tk = r.ap.borrow().air.ptk.as_ref().unwrap().tk;
    let k = r.sim().sta(AP_WCID).unwrap().keys.clone();
    assert_eq!((k.len(), k[0].cipher_id, k[0].key_id, &k[0].key[..]), (1, mcu::CIPHER_AES_CCMP, 0, &tk[..]));
    let k = r.sim().sta(GROUP_WCID).unwrap().keys.clone();
    assert_eq!((k.len(), k[0].key_id, &k[0].key[..]), (1, 1, &[0x77u8; 16][..]));

    // Message 4 left in the clear at a fixed rate; data goes out encrypted at the firmware's rate.
    let last = r.sim().tx_frames.last().unwrap().clone();
    assert_eq!(last.frame[1] & 0x40, 0);
    assert_ne!(dw(&last.txd, 2) & 1 << 31, 0);
    r.env.tx.borrow_mut().push_back(eth(&HOST, &STA, 1));
    assert!(r.run(5).is_none());
    let t = r.sim().tx_frames.last().unwrap().clone();
    assert_ne!(t.frame[1] & 0x40, 0);
    assert_ne!(dw(&t.txd, 3) & 2, 0);
    assert_eq!(dw(&t.txd, 2) & 1 << 31, 0);

    let me = eth(&STA, &HOST, 5);
    r.from_ap(&me, 0, 10, 0, Some(5));
    r.from_ap(&eth(&STA, &HOST, 6), 0, 11, 0, Some(5)); // replayed number
    r.from_ap(&eth(&STA, &HOST, 7), 0, 12, 0, None); // in the clear
    r.from_ap(&eth(&STA, &HOST, 8), 0, 13, 1, Some(9)); // unicast under the group key
    assert!(r.run(5).is_none());
    assert_eq!(r.received(), [me]);
    // A group frame needs the group key.
    let all = eth(&[0xff; 6], &HOST, 9);
    let mut f = ht::build_qos_data_from_ap(&all, &AP, 0, 14, false).unwrap();
    f[1] |= 0x40;
    r.inject(&f, 1, Some(1), 0);
    r.inject(&f, 2, Some(2), 0);
    assert!(r.run(5).is_none());
    assert_eq!(r.received(), [all]);
    r.clean();
}

#[test]
fn a_group_key_change_puts_the_new_key_into_the_card() {
    let mut r = rig(ApCfg::new(Sec::Psk));
    r.join(Sec::Psk).unwrap();
    let m = r.ap.borrow().group_msg1([0x88; 16]);
    r.from_ap(&m, 0, 20, 0, Some(1));
    assert!(r.run(5).is_none());
    let k = r.sim().sta(GROUP_WCID).unwrap().keys.clone();
    assert_eq!(k.iter().map(|k| (k.key_id, k.key[0])).collect::<Vec<_>>(), [(1, 0x77), (2, 0x88)]);
    // The answer goes out encrypted.
    let t = r.sim().tx_frames.last().unwrap().clone();
    assert_ne!(t.frame[1] & 0x40, 0);
    r.clean();
}

#[test]
fn protected_management_ignores_a_forged_goodbye_and_believes_a_real_one() {
    for sec in [Sec::PskPmf, Sec::Sae] {
        let mut r = rig(ApCfg::new(sec));
        r.join(sec).unwrap();
        r.clean();
        let k = r.sim().sta(GROUP_WCID).unwrap().keys.clone();
        assert!(k.iter().any(|k| k.cipher_id == mcu::CIPHER_BIP_CMAC_128 && k.key[..] == [0x42; 16]));
        let mut f = mgmt(wf::fc::STYPE_DEAUTH, &STA, &AP, &[7, 0]);
        r.inject(&f, 0, None, 0);
        assert!(r.run(20).is_none(), "{sec:?}: forged");
        // It asks the AP whether we are still known, encrypted.
        let t = r.sim().tx_frames.last().unwrap().clone();
        assert_eq!((t.frame[0], t.frame[24]), (0xd0, 8));
        assert_ne!(t.frame[1] & 0x40, 0);
        f[1] |= 0x40;
        r.inject(&f, 0, Some(1), 0);
        let e = r.run(20).unwrap();
        assert_eq!((e.kind, e.ieee_reason), (FailKind::DeauthByAp, 7));
        r.st.leave(&mut r.sess, false);
        r.clean();
    }
}

#[test]
fn a_wrong_passphrase_ends_as_a_handshake_failure_and_cleans_up() {
    let mut cfg = ApCfg::new(Sec::Psk);
    cfg.pw = b"other horse".to_vec();
    let mut r = rig(cfg);
    let e = r.join(Sec::Psk).unwrap_err();
    assert_eq!(e.kind, FailKind::Handshake);
    assert!(e.msg2_sent && !e.fw_assert);
    r.st.leave(&mut r.sess, true);
    assert!(r.sim().sta(AP_WCID).is_none());
    assert!(!r.st.broken);
    r.clean();
}

#[test]
fn a_silent_ap_and_a_firmware_without_channel_time_are_timeouts() {
    let mut cfg = ApCfg::new(Sec::Open);
    cfg.silent = true;
    let mut r = rig(cfg);
    assert_eq!(r.join(Sec::Open).unwrap_err().kind, FailKind::Timeout);
    r.st.leave(&mut r.sess, true);
    r.clean();
    let mut r = rig(ApCfg::new(Sec::Open));
    r.sim().faults.roc_never_granted = true;
    assert_eq!(r.join(Sec::Open).unwrap_err().kind, FailKind::Timeout);
    r.st.leave(&mut r.sess, true);
    assert!(!r.st.broken);
    r.clean();
}

#[test]
fn a_firmware_that_stops_ends_the_link_at_once() {
    let mut r = rig(ApCfg::new(Sec::Open));
    r.join(Sec::Open).unwrap();
    r.sim().inject_coredump();
    let e = r.run(1000).unwrap();
    assert!(e.fw_assert && r.st.broken);
    let t0 = r.env.clock.get();
    r.st.leave(&mut r.sess, false);
    assert!(r.env.clock.get() < t0 + 10, "no waiting for a dead firmware");
}

#[test]
fn a_network_that_went_away_is_beacon_loss() {
    let mut r = rig(ApCfg::new(Sec::Open));
    r.join(Sec::Open).unwrap();
    r.sim().faults.no_ack = true;
    r.sim().inject_beacon_loss(0);
    let t0 = r.env.clock.get();
    let e = r.run(60_000).unwrap();
    assert_eq!(e.kind, FailKind::BeaconLoss);
    assert!((2000..2100).contains(&(r.env.clock.get() - t0)));
    // Without a word of the firmware it takes longer.
    r.st.leave(&mut r.sess, false);
    r.join(Sec::Open).unwrap();
    let t0 = r.env.clock.get();
    assert_eq!(r.run(60_000).unwrap().kind, FailKind::BeaconLoss);
    assert!((10_000..10_100).contains(&(r.env.clock.get() - t0)));
    // Beacons kept back by the firmware: its report comes long after the last frame, and
    // still leaves the AP time to answer.
    r.st.leave(&mut r.sess, false);
    r.join(Sec::Open).unwrap();
    assert!(r.run(8000).is_none());
    r.sim().inject_beacon_loss(0);
    r.sim().faults.no_ack = false;
    assert!(r.run(60_000).is_none());
}

/// The empty frames sent since the last call.
fn probes(r: &mut Rig) -> Vec<(Vec<u8>, Vec<u8>)> {
    let sent = std::mem::take(&mut r.sim().tx_frames);
    sent.into_iter().filter(|t| t.frame[0] & 0x7f == 0x48).map(|t| (t.txd, t.frame)).collect()
}

#[test]
fn an_idle_link_stays_as_long_as_the_ap_acknowledges() {
    let mut r = rig(ApCfg::new(Sec::Psk));
    r.join(Sec::Psk).unwrap();
    probes(&mut r);
    assert!(r.run(2900).is_none());
    assert!(probes(&mut r).is_empty(), "nothing to ask yet");
    assert!(r.run(60_000).is_none());
    let p = probes(&mut r);
    assert!((15..=21).contains(&p.len()), "one about every three seconds: {}", p.len());
    // To the AP, not encrypted, at the lowest rate, with a report under a packet id.
    let (txd, f) = &p[0];
    let mut want = vec![0x48, 0x01, 0, 0];
    for a in [AP, STA, AP] { want.extend_from_slice(&a); }
    want.extend_from_slice(&[0, 0]);
    assert_eq!(f, &want);
    assert_eq!((dw(txd, 1) & 0x3ff, dw(txd, 2) >> 31, dw(txd, 3) & 2), (AP_WCID as u32, 1, 0));
    assert_eq!((dw(txd, 5), dw(&p[1].0, 5)), (3 | 1 << 10, 4 | 1 << 10));
    // A report of lost beacons alone does not end it either.
    r.sim().inject_beacon_loss(0);
    assert!(r.run(5000).is_none());
    r.clean();
}

#[test]
fn packet_ids_stay_in_their_range() {
    let mut r = rig(ApCfg::new(Sec::Open));
    r.join(Sec::Open).unwrap();
    assert!(r.run(500_000).is_none());
    let ids: Vec<u32> = probes(&mut r).iter().map(|p| dw(&p.0, 5) & 0xff).collect();
    assert!(ids.len() > 130 && ids.iter().all(|i| (3..=127).contains(i)));
    assert!(ids.contains(&127) && ids.iter().filter(|i| **i == 3).count() == 2);
}

#[test]
fn only_a_report_on_the_last_empty_frame_keeps_the_link() {
    let mut r = rig(ApCfg::new(Sec::Open));
    r.join(Sec::Open).unwrap();
    // The frames leave the card, but nothing says that they were acknowledged.
    r.sim().faults.no_txs = true;
    let t0 = r.env.clock.get();
    let mut lost = None;
    while lost.is_none() && r.env.clock.get() < t0 + 20_000 {
        // Another station, ids nobody used, a failure, cut-off packets, an unknown token.
        let ok = mk_txs(&[(AP_WCID, 3, true)]);
        for p in [mk_txs(&[(GROUP_WCID, 3, true), (AP_WCID, 100, true), (AP_WCID, 1, true), (AP_WCID, 3, false)]), ok[..39].to_vec(), ok[..8].to_vec(), mk_tx_free(&[(AP_WCID, 0x7000, 0, 1)])] {
            r.sim().inject_tx_report(p);
        }
        // An event of that kind that is too short for a record.
        r.sim().inject_event(mk_event(mcu::event::TX_DONE, 0, 0, 0, 0, &[0; 43]));
        // After the second empty frame a report on the first says nothing.
        if r.env.clock.get() > t0 + 4000 { r.sim().inject_tx_report(ok); }
        lost = r.run(200);
    }
    assert_eq!(lost.unwrap().kind, FailKind::BeaconLoss);
    assert!((10_000..10_100).contains(&(r.env.clock.get() - t0)));
}

#[test]
fn a_report_inside_an_event_counts_as_well() {
    let mut r = rig(ApCfg::new(Sec::Open));
    r.join(Sec::Open).unwrap();
    r.sim().faults.no_txs = true;
    for _ in 0..10 {
        probes(&mut r);
        assert!(r.run(3100).is_none());
        let pid = dw(&probes(&mut r).last().unwrap().0, 5) as u8;
        let mut p = vec![0; 28];
        p.extend_from_slice(&mk_txs(&[(AP_WCID, pid, true)])[8..36]);
        p.resize(88, 0);
        r.sim().inject_event(mk_event(mcu::event::TX_DONE, 0, 0, 0, 0, &p));
        assert!(r.run(10).is_none());
    }
}

#[test]
fn events_of_the_other_kind_with_the_same_number_are_not_mixed_up() {
    let mut r = rig(ApCfg::new(Sec::Open));
    // A debug message (0x27) that would read as a grant of channel time.
    r.sim().faults.roc_never_granted = true;
    let mut g = vec![0u8; 24];
    g[6] = 20;
    g[9] = 1;
    g[20..24].copy_from_slice(&1000u32.to_le_bytes());
    for tok in 1..4 {
        g[9] = tok;
        r.sim().inject_event(mk_event(mcu::event::DBG_MSG, 0, 0, 0, 0, &g));
    }
    assert_eq!(r.join(Sec::Open).unwrap_err().kind, FailKind::Timeout);
    r.st.leave(&mut r.sess, true);
    r.sim().faults.roc_never_granted = false;
    r.join(Sec::Open).unwrap();
    // An event of the new kind with the number of the beacon loss, and one cut off.
    r.sim().faults.no_ack = true;
    r.sim().inject_event(mk_event(mcu::event::BSS_BEACON_LOSS, 0, mcu::MCU_UNI_CMD_UNSOLICITED_EVENT, 0, 0, &[0, 1, 0, 0]));
    r.sim().inject_event(mk_event(mcu::event::BSS_BEACON_LOSS, 0, 0, 0, 0, &[0]));
    r.sim().inject_beacon_loss(3);
    assert!(r.run(5000).is_none());
}

/// The parent's association response has no HT; these set up the link as if it had.
fn ht_link() -> Rig {
    let mut r = rig(ApCfg::new(Sec::Open));
    r.ap.borrow_mut().air.cfg.resp_ies = wide(ApCfg::new(Sec::Open).bss()).ies;
    let b = wide(r.ap.borrow().air.cfg.bss());
    r.join_bss(Sec::Open, &b).unwrap();
    r.clean();
    r
}

#[test]
fn an_offered_block_ack_session_is_answered_and_puts_frames_in_order() {
    let mut r = ht_link();
    let p = ht::BaParams { amsdu: true, immediate: true, tid: 0, buf_size: 64 };
    r.inject(&ht::build_addba_req(&STA, &AP, &AP, 5, p, 0, 100), 0, None, 0);
    assert!(r.run(5).is_none());
    let t = r.sim().tx_frames.last().unwrap().clone();
    let Some(ht::BackAction::AddbaResp { dialog, status, params, .. }) = ht::parse_back_action(&t.frame) else { panic!() };
    assert_eq!((dialog, status, params.amsdu, params.buf_size), (5, 0, false, 64));
    for sn in [100u16, 102, 101] { r.from_ap(&eth(&STA, &HOST, sn as u8), 0, sn, 0, None); }
    assert!(r.run(5).is_none());
    assert_eq!(r.received().iter().map(|e| e[20]).collect::<Vec<_>>(), [100, 101, 102]);
    r.clean();
}

#[test]
fn it_asks_for_a_transmit_session_and_stops_after_three_tries() {
    let mut r = ht_link();
    let asks = |r: &mut Rig| r.sim().tx_frames.iter().filter(|t| matches!(ht::parse_back_action(&t.frame), Some(ht::BackAction::AddbaReq { .. }))).count();
    assert!(r.run(700).is_none());
    assert_eq!(asks(&mut r), 1);
    let t = r.sim().tx_frames.last().unwrap().clone();
    assert_ne!(dw(&t.txd, 5) & 1 << 14, 0, "the hardware fills in the sequence number");
    assert!(r.run(6000).is_none());
    assert_eq!(asks(&mut r), 3);
    // Answered: no further question, and the AP can end it.
    let mut r = ht_link();
    assert!(r.run(700).is_none());
    let before = r.sim().cmd_log.len();
    let p = ht::BaParams { amsdu: false, immediate: true, tid: 0, buf_size: 64 };
    r.inject(&ht::build_addba_resp(&STA, &AP, &AP, 1, 0, p, 0), 0, None, 0);
    assert!(r.run(3000).is_none());
    assert_eq!(asks(&mut r), 1);
    assert_eq!(r.sim().cmd_log.len(), before + 2);
    r.inject(&ht::build_delba(&STA, &AP, &AP, 0, false, 1), 0, None, 0);
    assert!(r.run(50).is_none());
    assert_eq!(r.sim().cmd_log.len(), before + 4);
    r.clean();
}

#[test]
fn subframes_of_an_amsdu_come_together_again() {
    let mut r = ht_link();
    let sub = |n: u8| {
        let mut s = STA.to_vec();
        s.extend_from_slice(&HOST);
        s.extend_from_slice(&[0, 13]);
        s.extend_from_slice(&[0xaa, 0xaa, 3, 0, 0, 0, 0x08, 0x00, n, n, n, n, n]);
        s
    };
    let part = |n: u8, seq: u16| {
        let mut f = ht::build_qos_data_from_ap(&eth(&STA, &HOST, 0), &AP, 0, seq, false).unwrap();
        f.truncate(26);
        f[24] |= 0x80; // an A-MSDU
        f.extend_from_slice(&[0, 0]); // the card's padding
        f.extend_from_slice(&sub(n));
        f
    };
    for (n, pos) in [(1, 3u8), (2, 2), (3, 1)] { r.inject(&part(n, 40), 0, None, pos); }
    // One whose first part was lost still gives what came.
    r.inject(&part(4, 41), 0, None, 1);
    assert!(r.run(5).is_none());
    let got = r.received();
    assert_eq!(got.iter().map(|e| (e[14], e.len())).collect::<Vec<_>>(), [(1, 19), (2, 19), (3, 19), (4, 19)]);
}

#[test]
fn the_channel_follows_the_network_up_to_80_mhz() {
    let b = wide(ApCfg::new(Sec::Open).bss());
    let p = ht::parse_bss_ies(&b.ies);
    let c = channel_of(36, &p);
    assert_eq!((c.center, c.bw), (42, mcu::CMD_CBW_80MHZ));
    let c = channel_of(36, &ht::BssHt { vht_op: None, ..p });
    assert_eq!((c.center, c.bw), (38, mcu::CMD_CBW_40MHZ));
    let c = channel_of(36, &ht::BssHt { wmm: None, ..p });
    assert_eq!((c.center, c.bw), (36, mcu::CMD_CBW_20MHZ));
    let c = channel_of(6, &p);
    assert_eq!((c.center, c.bw), (6, mcu::CMD_CBW_20MHZ));
}

#[test]
fn the_mac_runs_again_after_the_timing_was_set() {
    let mut r = rig(ApCfg::new(Sec::Open));
    r.join(Sec::Open).unwrap();
    let d = &mut r.st.dev.r;
    assert_eq!(d.rr(ARB_SCR) & (ARB_SCR_TX_DISABLE | ARB_SCR_RX_DISABLE), 0);
    // EIFS 360, RIFS 2, SIFS 16, slot 9
    assert_eq!(d.rr(TMAC_ICR0), 360 | 2 << 10 | 16 << 16 | 9 << 24);
    assert_eq!(d.unsupported, 0);
}

#[test]
fn transmit_descriptors_have_the_layout_of_the_linux_driver() {
    // QoS data, TID 5 on the video queue, encrypted.
    let mut f = vec![0u8; 126];
    f[0] = 0x88;
    let t = build_txd(&f, &TxInfo { queue: 2, wcid: 1, tid: 5, protect: true, ..Default::default() });
    assert_eq!(
        (0..8).map(|i| dw(&t, i)).collect::<Vec<_>>(),
        [158 | 2 << 25, 0x8000_0000 | 1 | 2 << 16 | 13 << 11 | 5 << 20, 0x28, 15 << 11 | 2, 0, 1, 0, 0x0028_0000]
    );
    // An authentication frame at 6 Mbit/s.
    let mut f = vec![0u8; 30];
    f[0] = 0xb0;
    let t = build_txd(&f, &TxInfo { queue: 0x10, wcid: 1, rate: Some(1 << 6 | 11), ..Default::default() });
    assert_eq!(
        (0..8).map(|i| dw(&t, i)).collect::<Vec<_>>(),
        [62 | 0x10 << 25, 0x8000_0000 | 1 | 2 << 16 | 12 << 11, 0x8000_200b, 15 << 11 | 1 << 28, 0, 1, 4 | 75 << 16, 0x000b_0000]
    );
}
