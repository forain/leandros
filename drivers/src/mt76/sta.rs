// SPDX-License-Identifier: BSD-3-Clause-Clear
//! MT7921 as a Wi-Fi station: joining a network, the keys, the data path and
//! block-ack sessions, on top of the firmware interface in `mcu.rs`, the rings
//! in `dma.rs` and the shared connection rules in `wifi_sta.rs`.
//!
//! Translated from Linux's mt76: `mt7921/main.c` (`mt7921_mgd_prepare_tx`,
//! `mt7921_mac_sta_add/_event/_remove`, `mt7921_bss_info_changed`,
//! `mt7921_set_key`, `mt7921_ampdu_action`), `mt7921/mac.c`
//! (`mt7921_mac_fill_rx`), `mt792x_mac.c` (`mt792x_mac_set_timeing`),
//! `mt76_connac_mcu.c` (`mt76_connac_mcu_sta_cmd`, `_sta_ba`),
//! `mt76_connac_mac.c` (`mt76_connac2_mac_write_txwi`) and `mac80211.c`
//! (`mt76_rx_release_burst`).
//!
//! Copyright (C) MediaTek Inc., Lorenzo Bianconi, Felix Fietkau. Licensed under
//! the Clear BSD License (BSD-3-Clause-Clear): the full notice, conditions and
//! disclaimer are in drivers/src/mt76/LICENSE.mt76 and apply to this file.
//!
//! One thread owns the card and polls it; `Env` is everything the system adds
//! (clock, random numbers, the frame queues to and from the network stack), so
//! the host tests run the same code against `sim.rs`.
//!
//! Left out: 802.11ax, 6 GHz, 160 MHz, scanning while connected, power save,
//! rate power limits, EDCA or protection changes of a running network, and the
//! TKIP countermeasures. A-MSDUs inside an A-MPDU are declined until the way
//! the card splits them was seen on a real one.

use alloc::collections::VecDeque;
use alloc::format;
use alloc::vec::Vec;

use super::bus::{DmaPool, Mmio};
use super::dma::{parse_rx_normal, parse_txs, parse_txs_record, Dev, DmaErr, RxFrame, TxStatus, PACKET_ID_FIRST, PACKET_ID_LAST, TXD_LEN};
use super::mcu::{self, ce, event, uni, BssLink, McuRxd, RxClass};
use super::op::{self, STA_VIF};
use super::regs::*;
use crate::iwl_sae::SaeWait;
use crate::wifi_crypto as wc;
use crate::wifi_frame as wf;
use crate::wifi_ht as ht;
use crate::wifi_sta::{self as ws, AssocInfo, FailKind, HsRx, Session, StaCfg, StaFail, StaHw};

/// What the system around the radio provides.
pub trait Env {
    fn now_ms(&self) -> u64;
    fn random(&self, out: &mut [u8]);
    fn log(&self, msg: &str);
    /// A received Ethernet frame for the network stack.
    fn rx(&self, eth: Vec<u8>);
    /// The next Ethernet frame to send.
    fn tx(&self) -> Option<Vec<u8>>;
    /// Sleep up to `ms`; a frame to send may end it early.
    fn sleep(&self, ms: u64);
}

/// Table entries: the AP, and the group frames of its network.
pub const AP_WCID: u16 = 1;
pub const GROUP_WCID: u16 = 19;
/// `muar_idx` of a table entry without a peer.
const MUAR_GROUP: u8 = 0xe;

/// `MT_LMAC_ALTX0`: the queue of management frames.
const LMAC_ALTX0: u8 = 0x10;
/// Frames handed to the card and not reported back yet, at most.
const TX_INFLIGHT: usize = 512;
/// A card that is full and reports nothing sent for this long has stopped.
const TX_STALL_MS: u64 = 5000;
/// Without any frame of the AP for this long the link is over, whatever the firmware says.
const SILENCE_MS: u64 = 10_000;
/// The same from the firmware's report of lost beacons on.
const BEACON_LOSS_MS: u64 = 2000;
/// The firmware may keep the beacons to itself, so an idle link can be silent: after this long
/// the AP is asked with an empty frame, which it has to acknowledge ...
const PROBE_AFTER_MS: u64 = 3000;
/// ... and again this much later while it does not.
const PROBE_EVERY_MS: u64 = 500;
const ROC_MS: u32 = 1000;
/// A channel time with less than this left is renewed before a frame goes out: answers take up to 500 ms.
const ROC_LEFT_MS: u64 = 600;
const MGMT_MAX: usize = 64;
const EARLY_MAX: usize = 8;
const EAPOL_MAX: usize = 32;
/// Longest A-MSDU put together again.
const AMSDU_MAX: usize = 12 * 1024;
const SCAN_POLLS: u32 = 15_000;
const SCAN_BSS_MAX: usize = 256;

pub const RATES_24: [u8; 12] = [2, 4, 11, 22, 12, 18, 24, 36, 48, 72, 96, 108];
pub const RATES_5: [u8; 8] = [12, 18, 24, 36, 48, 72, 96, 108];

/// The rates of `rates` as a bit mask in mac80211's order for the band.
fn rate_bits(rates: &[u8], two_ghz: bool, basic_only: bool) -> u16 {
    let table: &[u8] = if two_ghz { &RATES_24 } else { &RATES_5 };
    let mut m = 0;
    for r in rates.iter().filter(|r| !basic_only || **r & 0x80 != 0) {
        if let Some(i) = table.iter().position(|t| *t == r & 0x7f) {
            m |= 1 << i;
        }
    }
    m
}

/// `mt76_connac2_mac_tx_rate_val`: the lowest basic rate, for frames that are not rate controlled.
fn lowest_rate(rates: &[u8], two_ghz: bool) -> u16 {
    const OFDM: [u16; 8] = [11, 15, 10, 14, 9, 13, 8, 12];
    let basic = rate_bits(rates, two_ghz, true);
    let i = basic.trailing_zeros() as usize;
    let i = if basic == 0 { 0 } else { i };
    match (two_ghz, i) {
        (true, 0..=3) => i as u16,
        (true, _) => 1 << 6 | OFDM[(i - 4) & 7],
        (false, _) => 1 << 6 | OFDM[i & 7],
    }
}

/// How one frame is sent.
#[derive(Clone, Copy, Debug, Default)]
pub struct TxInfo {
    /// `MT_LMAC_*`.
    pub queue: u8,
    pub wcid: u16,
    pub tid: u8,
    pub protect: bool,
    /// Fixed rate (`mode << 6 | index`) instead of the firmware's rate control.
    pub rate: Option<u16>,
    /// An ADDBA request: the hardware fills in the starting sequence number.
    pub addba: bool,
    /// Ask for a status report (`TxStatus`) under this packet id.
    pub report: Option<u8>,
}

/// `mt76_connac2_mac_write_txwi` for an 802.11 frame.
pub fn build_txd(frame: &[u8], t: &TxInfo) -> [u8; TXD_LEN] {
    let fc = wf::frame_control(frame).unwrap_or(0);
    let (ty, sub) = ((fc >> 2 & 3) as u32, (fc >> 4 & 0xf) as u32);
    let mut w = [0u32; TXD_LEN / 4];
    w[0] = (frame.len() + TXD_LEN) as u32 & 0xffff | (t.queue as u32) << 25;
    w[1] = 1 << 31 | t.wcid as u32 & 0x3ff | 2 << 16 | (wf::hdr_len(fc) as u32 / 2) << 11 | (t.tid as u32 & 7) << 20;
    w[2] = ty << 4 | sub;
    if frame.get(4).is_some_and(|a| a & 1 != 0) {
        w[2] |= 1 << 10;
    }
    w[3] = 15 << 11;
    if t.protect {
        w[3] |= 1 << 1;
    }
    w[5] = match t.report {
        Some(pid) => pid as u32 | 1 << 10,
        None => 1, // packet id: no status report
    };
    if t.addba {
        w[5] |= 1 << 14;
    }
    if let Some(r) = t.rate {
        w[2] |= 1 << 31 | 1 << 13;
        w[3] |= 1 << 28;
        w[6] = 1 << 2 | (r as u32) << 16;
    }
    w[7] = ty << 20 | sub << 16;
    let mut o = [0u8; TXD_LEN];
    for (i, v) in w.iter().enumerate() {
        o[i * 4..i * 4 + 4].copy_from_slice(&v.to_le_bytes());
    }
    o
}

/// The channel a network runs on, as far as we use it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Chan {
    pub primary: u8,
    pub center: u8,
    /// `CMD_CBW_*`.
    pub bw: u8,
}

impl Chan {
    fn two_ghz(&self) -> bool {
        self.primary <= 14
    }
    /// nl80211 band number.
    fn band(&self) -> u8 {
        !self.two_ghz() as u8
    }
}

/// 20 MHz on 2.4 GHz, what the network runs (up to 80 MHz) on 5 GHz.
pub fn channel_of(primary: u8, b: &ht::BssHt) -> Chan {
    let narrow = Chan { primary, center: primary, bw: mcu::CMD_CBW_20MHZ };
    if primary <= 14 || b.wmm.is_none() || b.ht_cap.is_none() {
        return narrow;
    }
    if let Some(c) = b.vht_cap.and(b.vht_op).and_then(|o| o.center80(primary)) {
        return Chan { center: c, bw: mcu::CMD_CBW_80MHZ, ..narrow };
    }
    match b.ht_op.and_then(|o| o.ht40_offset()) {
        Some(1) => Chan { center: primary + 2, bw: mcu::CMD_CBW_40MHZ, ..narrow },
        Some(-1) => Chan { center: primary - 2, bw: mcu::CMD_CBW_40MHZ, ..narrow },
        _ => narrow,
    }
}

/// Time on a channel from the firmware (`mt7921_set_roc`).
struct Roc {
    token: u8,
    granted: bool,
    until: u64,
}

/// A received frame behind the key check: `h` bytes of security header follow the MAC header.
struct Item {
    frame: Vec<u8>,
    h: usize,
}

/// The transmit block-ack session of TID 0.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct TxBa {
    on: bool,
    tries: u8,
    dialog: u8,
    next_ms: u64,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Counters {
    pub rx: u64,
    pub tx: u64,
    pub tx_failed: u64,
    pub tx_dropped: u64,
    pub rx_bad: u64,
    /// Encrypted frames the card could not decrypt.
    pub rx_undecrypted: u64,
    /// Refused: address, key, replay or duplicate.
    pub rx_refused: u64,
}

pub struct Station<B: Mmio, P: DmaPool, E: Env> {
    pub dev: Dev<B, P>,
    pub env: E,
    pub mac: [u8; 6],
    nss: u8,
    /// A failure after which only a restart of the firmware helps.
    pub broken: bool,
    pub count: Counters,
    scan_seq: u8,
    roc_token: u8,
    roc: Option<Roc>,
    // the network
    bssid: [u8; 6],
    chan: Chan,
    rates: Vec<u8>,
    rssi: i8,
    peer: ht::BssHt,
    qos: bool,
    aid: u16,
    joined: bool,
    assoc: bool,
    secured: bool,
    pmf: bool,
    ptk: bool,
    port: bool,
    last_heard: u64,
    /// When the firmware reported lost beacons; `None` once the AP was heard again.
    beacon_loss: Option<u64>,
    /// Packet id of the last empty frame, and when the next may go out.
    probe_pid: u8,
    probe_next: u64,
    // receive
    guard: Option<wf::RxGuard>,
    /// Data frames of the AP that came before the association was set up here (message 1).
    early: Vec<Vec<u8>>,
    agg: ht::RxAgg<Item>,
    burst: Option<(u16, Item)>,
    mgmt: VecDeque<(Vec<u8>, bool)>,
    mgmt_pn: u64,
    eapol: VecDeque<Vec<u8>>,
    // transmit
    gtk: Option<(u8, [u8; 16])>,
    eapol_token: Option<u16>,
    tx_ba: TxBa,
    last_done: u64,
    last_poll: u64,
    last_busy: u64,
}

fn sta_err(broken: &mut bool, e: DmaErr) -> StaFail {
    match e {
        DmaErr::NoMem | DmaErr::QueueFull | DmaErr::NoToken | DmaErr::BadFrame => StaFail::new(FailKind::Other, format!("frame not sent: {e:?}")),
        DmaErr::McuRet { .. } => StaFail::new(FailKind::FwError, format!("the firmware refused a command: {e:?}")),
        _ => {
            *broken = true;
            StaFail::fw_assert(format!("the firmware stopped: {e:?}"))
        }
    }
}

impl<B: Mmio, P: DmaPool, E: Env> Station<B, P, E> {
    /// A card after `op::bring_up`.
    pub fn new(dev: Dev<B, P>, env: E, info: &op::HwInfo) -> Self {
        Station {
            dev, env, mac: info.mac, nss: info.nss.clamp(1, 2), broken: false, count: Counters::default(), scan_seq: 0, roc_token: 0, roc: None,
            bssid: [0; 6], chan: Chan::default(), rates: Vec::new(), rssi: 0, peer: ht::BssHt::default(), qos: false, aid: 0,
            joined: false, assoc: false, secured: false, pmf: false, ptk: false, port: false, last_heard: 0, beacon_loss: None,
            probe_pid: 0, probe_next: 0,
            guard: None, early: Vec::new(), agg: ht::RxAgg::default(), burst: None, mgmt: VecDeque::new(), mgmt_pn: 0, eapol: VecDeque::new(),
            gtk: None, eapol_token: None, tx_ba: TxBa::default(), last_done: 0, last_poll: 0, last_busy: 0,
        }
    }

    /// The firmware was started again: nothing of the old state is left in it.
    pub fn restarted(&mut self) {
        self.broken = false;
        self.roc = None;
        self.forget_link();
        self.joined = false;
    }

    fn forget_link(&mut self) {
        self.assoc = false;
        self.port = false;
        self.ptk = false;
        self.pmf = false;
        self.guard = None;
        self.early = Vec::new();
        self.agg = ht::RxAgg::default();
        self.burst = None;
        self.mgmt.clear();
        self.eapol.clear();
        self.mgmt_pn = 0;
        self.gtk = None;
        self.eapol_token = None;
        self.tx_ba = TxBa::default();
        self.beacon_loss = None;
        self.probe_next = 0;
    }

    pub fn connected(&self) -> bool {
        self.port
    }

    /// The strength of the AP's last beacon.
    pub fn signal(&self) -> Option<i8> {
        (self.assoc && self.rssi != 0).then_some(self.rssi)
    }

    fn fail(&mut self, e: DmaErr) -> StaFail {
        sta_err(&mut self.broken, e)
    }

    /// A firmware that stopped is not asked again: every command would wait for its timeout.
    fn alive(&self) -> Result<(), StaFail> {
        if self.broken { Err(StaFail::fw_assert("the firmware stopped")) } else { Ok(()) }
    }

    fn uni(&mut self, id: u32, p: &[u8]) -> Result<(), StaFail> {
        self.alive()?;
        match self.dev.mcu_cmd(mcu::mcu_uni_cmd(id), p) {
            Ok(_) => Ok(()),
            Err(e) => Err(self.fail(e)),
        }
    }

    fn ce(&mut self, id: u32, p: &[u8]) -> Result<(), StaFail> {
        self.alive()?;
        match self.dev.mcu_send(mcu::mcu_ce_cmd(id), p, false) {
            Ok(_) => Ok(()),
            Err(e) => Err(self.fail(e)),
        }
    }

    // ---- scan ----------------------------------------------------------------------------

    /// Every network the card hears; the ones in `hidden` are also asked for by name.
    /// `None`: stopped by `stop`.
    pub fn scan(&mut self, hidden: &[Vec<u8>], stop: &dyn Fn() -> bool) -> Result<Option<Vec<(wf::Bss, i8)>>, StaFail> {
        let mut out: Vec<(wf::Bss, i8)> = Vec::new();
        let mut names: Vec<Vec<u8>> = alloc::vec![Vec::new()];
        names.extend(hidden.iter().filter(|s| !s.is_empty() && s.len() <= 32).take(3).cloned());
        // The rates both bands know; the firmware puts the name in front.
        let mut ies = alloc::vec![1, RATES_5.len() as u8];
        ies.extend_from_slice(&RATES_5);
        for ssid in names {
            let req = mcu::ScanReq { active: true, ssid, chans: op::world_channels(), ies: ies.clone() };
            let r = op::scan_frames(&mut self.dev, &mut self.scan_seq, &req, SCAN_POLLS, stop, &mut |f, chan, rssi| {
                let Some(mut b) = wf::parse_beacon(f, chan) else { return };
                b.rssi = rssi;
                match out.iter().position(|e| e.0.bssid == b.bssid) {
                    Some(i) => {
                        let e = &mut out[i];
                        // A probe response names a hidden network.
                        if b.ssid.is_empty() {
                            b.ssid = core::mem::take(&mut e.0.ssid);
                        }
                        *e = (b, e.1.max(rssi));
                    }
                    None if out.len() < SCAN_BSS_MAX => out.push((b, rssi)),
                    None => {}
                }
            });
            match r {
                Ok(true) => {}
                Ok(false) => return Ok(None),
                Err(op::OpErr::Dma(e)) => return Err(self.fail(e)),
                Err(e) => return Err(StaFail::new(FailKind::Other, format!("scan: {e:?}"))),
            }
        }
        Ok(Some(out))
    }

    // ---- receive -------------------------------------------------------------------------

    /// Take what the card has: firmware events, finished transmissions, frames.
    fn pump(&mut self) -> Result<(), StaFail> {
        self.dev.irq_poll();
        self.dev.service_rx();
        let now = self.env.now_ms();
        while let Some(d) = self.dev.tx_done.pop_front() {
            self.last_done = now;
            if d.status != 0 {
                self.count.tx_failed += 1;
            }
        }
        while let Some(p) = self.dev.txs.pop_front() {
            for s in parse_txs(&p) {
                self.on_tx_status(s, now);
            }
        }
        while let Some(ev) = self.dev.unsol.pop_front() {
            self.on_event(&ev, now);
        }
        while let Some(p) = self.dev.frames.pop_front() {
            self.on_frame(&p, now);
        }
        if self.dev.fw_assert {
            return Err(self.fail(DmaErr::FwAssert));
        }
        Ok(())
    }

    fn on_event(&mut self, ev: &[u8], now: u64) {
        let Ok(rxd) = McuRxd::parse(ev) else { return };
        // The two kinds of events have their own numbers: 0x27 is also a debug message.
        let class = mcu::classify_rx_event(&rxd);
        if class == RxClass::UniUnsolicited && rxd.eid == event::UNI_ROC {
            if let (Ok(Some(g)), Some(r)) = (mcu::parse_roc_grant(ev), self.roc.as_mut()) {
                if g.token == r.token && g.status == 0 {
                    r.granted = true;
                    let ms = if g.max_interval_ms == 0 { ROC_MS } else { g.max_interval_ms.min(ROC_MS) };
                    r.until = now + ms as u64;
                }
            }
        } else if class == RxClass::Unsolicited && rxd.eid == event::BSS_BEACON_LOSS {
            if mcu::parse_beacon_loss(ev).is_ok_and(|(bss, _)| bss == STA_VIF.bss_idx) {
                self.beacon_loss.get_or_insert(now);
            }
        } else if class == RxClass::Unsolicited && rxd.eid == event::TX_DONE {
            // `mt7921_mcu_tx_done_event`: the same record at the end of the event.
            if let Some(s) = ev.get(mcu::MCU_RXD_LEN + 28..).and_then(parse_txs_record) {
                self.on_tx_status(s, now);
            }
        }
    }

    /// The AP acknowledged the last empty frame: it is there.
    fn on_tx_status(&mut self, s: TxStatus, now: u64) {
        if self.assoc && s.acked && s.wcid == AP_WCID && s.pid == self.probe_pid {
            self.last_heard = now;
            self.beacon_loss = None;
        }
    }

    fn on_frame(&mut self, p: &[u8], now: u64) {
        let Ok(rx) = parse_rx_normal(p) else { self.count.rx_bad += 1; return };
        if rx.fcs_err || rx.icv_err || rx.mic_err || rx.hdr_trans {
            self.count.rx_bad += 1;
            return;
        }
        let f = rx.frame(p);
        let Some(fc) = wf::frame_control(f) else { return };
        if f.len() < wf::hdr_len(fc) || !self.joined {
            return;
        }
        let from_ap = wf::addr2(f) == Some(self.bssid);
        if from_ap {
            self.last_heard = now;
            self.beacon_loss = None;
        }
        if wf::is_mgmt(fc) {
            if from_ap {
                self.on_mgmt(f, fc, &rx);
            }
        } else if wf::is_data(fc) {
            if self.guard.is_some() {
                self.on_data(f, fc, &rx);
            } else if from_ap && wf::addr1(f) == Some(self.mac) && self.early.len() < EARLY_MAX {
                self.early.extend(copy(p));
            }
        } else if fc & wf::fc::TYPE_MASK == wf::fc::TYPE_CTL {
            self.on_bar(f);
        }
    }

    fn on_mgmt(&mut self, f: &[u8], fc: u16, rx: &RxFrame) {
        let st = wf::subtype(fc);
        if st == wf::fc::STYPE_BEACON || st == wf::fc::STYPE_PROBE_RESP {
            if let Some(r) = rx.rssi {
                self.rssi = r[0].max(r[1]);
            }
            return;
        }
        let (frame, verified) = if self.pmf && self.ptk {
            let ccm = rx.decrypted && f.get(4).is_some_and(|a| a & 1 == 0);
            let full = if ccm {
                // The card removed header and MIC; the check wants the frame as it was.
                let Some(mut v) = with_sec_hdr(f, fc, rx, 0) else { return };
                v.extend_from_slice(&[0; 8]);
                v
            } else {
                f.to_vec() // bounded: a frame or a command
            };
            match wc::pmf_rx_mgmt(&full, ccm, &mut self.mgmt_pn) {
                wc::MgmtVerdict::Protected(v) => (v, true),
                wc::MgmtVerdict::Pass | wc::MgmtVerdict::Unprotected => (full, false),
                wc::MgmtVerdict::Drop => {
                    self.count.rx_refused += 1;
                    return;
                }
            }
        } else if fc & wf::fc::PROTECTED != 0 {
            self.count.rx_undecrypted += 1;
            return;
        } else {
            (f.to_vec(), false) // bounded: a frame or a command
        };
        if self.mgmt.len() >= MGMT_MAX {
            self.mgmt.pop_front();
        }
        self.mgmt.push_back((frame, verified));
    }

    fn on_data(&mut self, f: &[u8], fc: u16, rx: &RxFrame) {
        // Null data frames carry nothing.
        if fc & 0x0040 != 0 {
            return;
        }
        let Some(g) = self.guard.as_ref() else { return };
        // Behind the header of an A-MSDU's subframe the card leaves two bytes of padding.
        let pad = if rx.amsdu != 0 { 2 } else { 0 };
        let item = if rx.decrypted {
            with_sec_hdr(f, fc, rx, pad).map(|frame| Item { frame, h: 8 })
        } else if fc & wf::fc::PROTECTED != 0 {
            None
        } else {
            without(f, wf::hdr_len(fc), pad).map(|frame| Item { frame, h: 0 })
        };
        let Some(item) = item else { self.count.rx_undecrypted += 1; return };
        let key = if item.h != 0 { wf::rx_key_id(&item.frame) } else { None };
        if g.check_addr(&item.frame).and_then(|()| g.check_key(&item.frame, key)).is_err() {
            self.count.rx_refused += 1;
            return;
        }
        self.rejoin(rx.amsdu, item);
    }

    /// `mt76_rx_release_burst`: the subframes of an A-MSDU come as packets with the same sequence
    /// number; they are one frame for the replay check and the reorder buffer.
    fn rejoin(&mut self, pos: u8, item: Item) {
        let Some((_, sn)) = (if pos != 0 { ht::qos_tid_seq(&item.frame) } else { None }) else {
            self.release_burst();
            self.reorder(item);
            return;
        };
        let (first, last) = (pos == 3, pos == 1);
        match self.burst.as_mut() {
            Some((s, head)) if !first && *s == sn && head.h == item.h => {
                let hl = wf::hdr_len(wf::frame_control(&item.frame).unwrap_or(0)) + item.h;
                if !append_subframe(&mut head.frame, hl, &item.frame) {
                    self.count.rx_bad += 1;
                    self.burst = None;
                    return;
                }
            }
            _ => {
                self.release_burst();
                self.burst = Some((sn, item));
            }
        }
        if last {
            self.release_burst();
        }
    }

    fn release_burst(&mut self) {
        if let Some((_, it)) = self.burst.take() {
            self.reorder(it);
        }
    }

    fn reorder(&mut self, item: Item) {
        if let Some((tid, sn)) = ht::qos_tid_seq(&item.frame) {
            if let Some(Some(r)) = self.agg.tids.get_mut(tid as usize) {
                match r.fast(sn) {
                    Some(ht::Fate::Direct) | Some(ht::Fate::PreSession) => {}
                    Some(_) => return,
                    None => {
                        let mut out = Vec::new();
                        r.rx(sn, item, self.env.now_ms(), &mut out);
                        self.deliver_all(out);
                        return;
                    }
                }
            }
        }
        self.deliver(item);
    }

    /// A Block Ack Request: the AP gave up on the frames before its number.
    fn on_bar(&mut self, f: &[u8]) {
        let Some((ta, tid, ssn)) = ht::parse_bar(f) else { return };
        if !self.assoc || ta != self.bssid || ht::ctl_ra(f) != Some(self.mac) {
            return;
        }
        self.release_burst();
        let mut out = Vec::new();
        if let Some(Some(r)) = self.agg.tids.get_mut(tid as usize) {
            r.bar(ssn, self.env.now_ms(), &mut out);
        }
        self.deliver_all(out);
    }

    fn deliver_all(&mut self, items: Vec<Item>) {
        for it in items {
            self.deliver(it);
        }
    }

    /// A data frame in sequence order: replay check, then Ethernet.
    fn deliver(&mut self, it: Item) {
        let Some(g) = self.guard.as_mut() else { return };
        if g.check_seq(&it.frame, it.h != 0).is_err() {
            self.count.rx_refused += 1;
            return;
        }
        let mut eths: Vec<Vec<u8>> = Vec::new();
        if wf::is_amsdu(&it.frame) {
            wf::amsdu_to_ethernet(&it.frame, it.h, 0, &mut |e| {
                if let Some(v) = copy(e) {
                    eths.push(v);
                }
            });
        } else {
            let mut v = Vec::new();
            if v.try_reserve_exact(it.frame.len() + 14).is_err() {
                return;
            }
            v.resize(it.frame.len() + 14, 0);
            if let Some(n) = wf::data_to_ethernet(&it.frame, it.h, 0, &mut v) {
                v.truncate(n);
                eths.push(v);
            }
        }
        for e in eths {
            if wf::is_eapol(&e) {
                if g.eapol_for_us(&e) && self.eapol.len() < EAPOL_MAX {
                    self.eapol.push_back(e);
                }
            } else if self.port {
                self.count.rx += 1;
                self.last_busy = self.env.now_ms();
                self.env.rx(e);
            }
        }
    }

    // ---- transmit ------------------------------------------------------------------------

    /// The access category of a priority, moved down past those that need admission
    /// (which we never ask for): the priority to use and its hardware queue.
    fn queue_for(&self, tid: u8) -> (u8, u8) {
        const DOWN: [(usize, u8, u8); 4] = [(ht::ACI_VO, 6, 3), (ht::ACI_VI, 5, 2), (ht::ACI_BE, 0, 1), (ht::ACI_BK, 1, 0)];
        let ac = self.peer.wmm.map(|w| w.params().ac);
        let aci = ht::tid_to_aci(tid);
        let at = DOWN.iter().position(|d| d.0 == aci).unwrap_or(2);
        for (i, d) in DOWN.iter().enumerate().skip(at) {
            if ac.map_or(true, |a| !a[d.0].acm) {
                return (if i == at { tid } else { d.1 }, d.2);
            }
        }
        (tid, DOWN[at].2)
    }

    /// Send one Ethernet frame to the AP.
    fn tx_eth(&mut self, eth: &[u8], eapol: bool) -> Result<u16, DmaErr> {
        if self.secured && !self.ptk && !eapol {
            return Err(DmaErr::BadFrame);
        }
        let (tid, queue) = self.queue_for(if eapol { 7 } else { priority(eth) });
        let mut f = Vec::new();
        let max = eth.len() + 26;
        f.try_reserve_exact(max).map_err(|_| DmaErr::NoMem)?;
        f.resize(max, 0);
        let n = wf::ethernet_to_data(eth, &self.bssid, &self.mac, self.qos.then_some(tid), &mut f).ok_or(DmaErr::BadFrame)?;
        f.truncate(n);
        if self.ptk {
            f[1] |= (wf::fc::PROTECTED >> 8) as u8;
        }
        let rate = eapol.then(|| lowest_rate(&self.rates, self.chan.two_ghz()));
        let t = TxInfo { queue, wcid: AP_WCID, tid: if self.qos { tid } else { 0 }, protect: self.ptk, rate, ..Default::default() };
        self.dev.tx_data(&build_txd(&f, &t), &f)
    }

    fn tx_mgmt_frame(&mut self, frame: &[u8]) -> Result<u16, DmaErr> {
        let fc = wf::frame_control(frame).ok_or(DmaErr::BadFrame)?;
        let st = wf::subtype(fc);
        let robust = match st {
            wf::fc::STYPE_DEAUTH | wf::fc::STYPE_DISASSOC => true,
            wf::fc::STYPE_ACTION => frame.get(24).is_some_and(|c| wc::robust_action_category(*c)),
            _ => false,
        };
        let protect = robust && self.pmf && self.ptk;
        let mut f = copy(frame).ok_or(DmaErr::NoMem)?;
        if protect {
            f[1] |= (wf::fc::PROTECTED >> 8) as u8;
        }
        let req = match ht::parse_back_action(frame) {
            Some(ht::BackAction::AddbaReq { params, .. }) => Some(params.tid),
            _ => None,
        };
        let rate = Some(lowest_rate(&self.rates, self.chan.two_ghz()));
        let t = TxInfo { queue: LMAC_ALTX0, wcid: AP_WCID, tid: req.unwrap_or(0), protect, rate, addba: req.is_some(), report: None };
        self.dev.tx_data(&build_txd(&f, &t), &f)
    }

    /// An empty frame the AP has to acknowledge (`ieee80211_send_nullfunc`), with a report on it.
    fn tx_probe(&mut self) -> Result<u16, DmaErr> {
        let (tid, queue) = self.queue_for(7);
        let st = if self.qos { wf::fc::STYPE_QOS_NULLFUNC } else { wf::fc::STYPE_NULLFUNC };
        let mut f = [0u8; 26];
        f[..2].copy_from_slice(&(st | wf::fc::TO_DS).to_le_bytes());
        f[4..10].copy_from_slice(&self.bssid);
        f[10..16].copy_from_slice(&self.mac);
        f[16..22].copy_from_slice(&self.bssid);
        f[24] = tid;
        let f = &f[..if self.qos { 26 } else { 24 }];
        self.probe_pid = if (PACKET_ID_FIRST..PACKET_ID_LAST).contains(&self.probe_pid) { self.probe_pid + 1 } else { PACKET_ID_FIRST };
        let rate = Some(lowest_rate(&self.rates, self.chan.two_ghz()));
        let t = TxInfo { queue, wcid: AP_WCID, tid: if self.qos { tid } else { 0 }, rate, report: Some(self.probe_pid), ..Default::default() };
        self.dev.tx_data(&build_txd(f, &t), f)
    }

    /// Wait until the card reported `token` sent (or gave up on it).
    fn wait_sent(&mut self, token: u16, ms: u64) {
        let end = self.env.now_ms() + ms;
        while self.dev.token_wcid(token).is_some() && self.env.now_ms() < end {
            if self.pump().is_err() {
                return;
            }
            self.env.sleep(1);
        }
    }

    // ---- channel time --------------------------------------------------------------------

    /// Time on the network's channel while there is no association (`mt7921_set_roc`).
    fn ensure_roc(&mut self) -> Result<(), StaFail> {
        if self.roc.as_ref().is_some_and(|r| r.granted && self.env.now_ms() + ROC_LEFT_MS <= r.until) {
            return Ok(());
        }
        self.end_roc();
        self.roc_token = self.roc_token.wrapping_add(1);
        let c = self.chan;
        let m = mcu::roc_acquire(STA_VIF.bss_idx, self.roc_token, c.primary, c.primary, c.band() + 1, mcu::MT7921_ROC_REQ_JOIN, ROC_MS);
        self.uni(uni::ROC, &m)?;
        self.roc = Some(Roc { token: self.roc_token, granted: false, until: 0 });
        let end = self.env.now_ms() + ROC_MS as u64;
        loop {
            self.pump()?;
            if self.roc.as_ref().is_some_and(|r| r.granted) {
                return Ok(());
            }
            if self.env.now_ms() >= end {
                self.end_roc();
                return Err(StaFail::new(FailKind::Timeout, "the firmware gave no time on the channel"));
            }
            self.env.sleep(1);
        }
    }

    fn end_roc(&mut self) {
        if let Some(r) = self.roc.take().filter(|_| !self.broken) {
            // The firmware may have ended it by itself; its status says nothing new.
            if let Err(e) = self.dev.mcu_send(mcu::mcu_uni_cmd(uni::ROC), &mcu::roc_abort(STA_VIF.bss_idx, r.token), true) {
                self.fail(e);
            }
        }
    }

    // ---- station records -----------------------------------------------------------------

    /// `mt76_connac_mcu_sta_cmd` for the AP. `assoc`: with what the association settled.
    fn send_ap_record(&mut self, assoc: bool) -> Result<(), StaFail> {
        const STATE_NONE: u8 = 0;
        const STATE_ASSOC: u8 = 2;
        let two = self.chan.two_ghz();
        let basic = rate_bits(&self.rates, two, true);
        let hc = self.peer.ht_cap.filter(|_| assoc && self.qos);
        let vc = self.peer.vht_cap.filter(|_| hc.is_some() && !two);
        let wide = self.chan.bw != mcu::CMD_CBW_20MHZ;
        let cap = hc.map_or(0, |h| if wide { h.cap } else { h.cap & !(ht::htcap::SUP_WIDTH_20_40 | ht::htcap::SGI_40) });
        let mut phy = if two { mcu::PHY_TYPE_HR_DSSS | mcu::PHY_TYPE_ERP } else { mcu::PHY_TYPE_OFDM };
        let mut mask = [0u8; 10];
        let mut tlvs = alloc::vec![mcu::sta_rec_basic_ap(self.aid, &self.bssid, self.qos && assoc, mcu::CONN_STATE_PORT_SECURE, !assoc)];
        if let Some(h) = hc {
            phy |= mcu::PHY_TYPE_HT;
            mask[..self.nss as usize].copy_from_slice(&h.rx_mask[..self.nss as usize]);
            tlvs.push(mcu::sta_rec_ht(cap));
        }
        let mut streams = if mask[1] != 0 { 2 } else { 1 };
        if let Some(v) = vc {
            phy |= mcu::PHY_TYPE_VHT;
            // Not more streams than we have.
            let cut = if self.nss == 1 { 0xfffc } else { 0xfff0 };
            streams = v.rx_streams().clamp(1, self.nss);
            tlvs.push(mcu::sta_rec_vht(v.cap, v.rx_mcs | cut, v.tx_mcs | cut));
        }
        let (af, density) = hc.map_or((0, 0), |h| (h.ampdu_factor, h.ampdu_density));
        let rcpi = (2 * self.rssi as i32 + 220).clamp(0, 255) as u8;
        tlvs.push(mcu::sta_rec_phy(basic, phy, af, density, rcpi));
        tlvs.push(mcu::sta_rec_ra(two, rate_bits(&self.rates, two, false), &mask));
        let opmode = if assoc { self.chan.bw | (streams - 1) << 4 } else { 0 };
        tlvs.push(mcu::sta_rec_state(if assoc { STATE_ASSOC } else { STATE_NONE }, opmode));
        let mut w = mcu::wtbl_generic(&self.bssid, STA_VIF.omac_idx, self.qos && assoc, self.aid).to_vec(); // bounded: a frame or a command
        w.push(mcu::wtbl_hdr_trans());
        if hc.is_some() {
            w.extend(mcu::wtbl_ht(cap, af, density, vc.map(|v| v.cap)));
        } else {
            w.push(mcu::wtbl_smps());
        }
        tlvs.push(mcu::sta_rec_wtbl(AP_WCID, mcu::WTBL_RESET_AND_SET, &w));
        self.uni(uni::STA_REC_UPDATE, &mcu::sta_req(STA_VIF.bss_idx, AP_WCID, STA_VIF.omac_idx, &tlvs))
    }

    /// The table entry of the network's group frames.
    fn send_group_record(&mut self) -> Result<(), StaFail> {
        let mut w = mcu::wtbl_generic(&self.bssid, MUAR_GROUP, false, 0).to_vec(); // bounded: a frame or a command
        w.push(mcu::wtbl_hdr_trans());
        let t = mcu::sta_rec_wtbl(GROUP_WCID, mcu::WTBL_RESET_AND_SET, &w);
        self.uni(uni::STA_REC_UPDATE, &mcu::sta_req(STA_VIF.bss_idx, GROUP_WCID, MUAR_GROUP, &[t]))
    }

    fn send_key(&mut self, group: bool, key: Vec<u8>) -> Result<(), StaFail> {
        let (wcid, muar) = if group { (GROUP_WCID, MUAR_GROUP) } else { (AP_WCID, STA_VIF.omac_idx) };
        self.uni(uni::STA_REC_UPDATE, &mcu::sta_req(STA_VIF.bss_idx, wcid, muar, &[key]))
    }

    fn bss_link(&self, dtim: u8, beacon_int: u16) -> BssLink {
        let (phymode, basic_phy) = if self.chan.two_ghz() {
            (mcu::PHY_MODE_B | mcu::PHY_MODE_G | mcu::PHY_MODE_GN, mcu::PHY_TYPE_HR_DSSS | mcu::PHY_TYPE_ERP | mcu::PHY_TYPE_HT)
        } else {
            (mcu::PHY_MODE_A | mcu::PHY_MODE_AN | mcu::PHY_MODE_AC, mcu::PHY_TYPE_OFDM | mcu::PHY_TYPE_HT | mcu::PHY_TYPE_VHT)
        };
        BssLink { bssid: self.bssid, beacon_int, dtim, phymode, basic_phy, qos: self.qos }
    }

    fn clear_adm(&mut self, wcid: u16) {
        self.dev.r.rmw(WTBL_UPDATE, WTBL_UPDATE_WLAN_IDX, wcid as u32 | WTBL_UPDATE_ADM_COUNT_CLEAR);
        self.dev.r.poll(WTBL_UPDATE, WTBL_UPDATE_BUSY, 0, 50);
    }

    /// `mt792x_mac_set_timeing`.
    fn set_timing(&mut self, short_slot: bool) {
        let two = self.chan.two_ghz();
        let slot = if short_slot || !two { 9 } else { 20 };
        let sifs = if two { 10 } else { 16 };
        let r = &mut self.dev.r;
        r.set(ARB_SCR, ARB_SCR_TX_DISABLE | ARB_SCR_RX_DISABLE);
        r.bus.pause();
        r.wr(TMAC_CDTR, 231 | 48 << 16);
        r.wr(TMAC_ODTR, 60 | 28 << 16);
        r.wr(TMAC_ICR0, 360 | 2 << 10 | sifs << 16 | slot << 24);
        r.rmw(AGG_ACR0, AGG_ACR_CFEND_RATE, if slot == 20 { CFEND_RATE_11B } else { CFEND_RATE_DEFAULT });
        r.clear(ARB_SCR, ARB_SCR_TX_DISABLE | ARB_SCR_RX_DISABLE);
    }

    // ---- block ack -----------------------------------------------------------------------

    fn ba_cmds(&mut self, wtbl: Vec<u8>, rec: Vec<u8>) -> Result<(), StaFail> {
        let w = mcu::sta_rec_wtbl(AP_WCID, mcu::WTBL_SET, &[wtbl]);
        for t in [w, rec] {
            self.uni(uni::STA_REC_UPDATE, &mcu::sta_req(STA_VIF.bss_idx, AP_WCID, STA_VIF.omac_idx, &[t]))?;
        }
        Ok(())
    }

    fn rx_ba(&mut self, tid: u8, enable: bool, ssn: u16, win: u16) -> Result<(), StaFail> {
        let peer = self.bssid;
        self.ba_cmds(mcu::wtbl_ba_rx(&peer, tid, enable, win), mcu::sta_rec_ba_rx(tid, enable, ssn, win, false))
    }

    fn set_tx_ba(&mut self, enable: bool, win: u16) -> Result<(), StaFail> {
        self.ba_cmds(mcu::wtbl_ba_tx(0, enable, 0, win), mcu::sta_rec_ba_tx(0, enable, 0, win))
    }

    /// Block-ack management of the AP; false when the frame is something else.
    fn on_back(&mut self, f: &[u8]) -> Result<bool, StaFail> {
        let Some(a) = ht::parse_back_action(f) else { return Ok(false) };
        if !self.assoc || !self.qos || self.peer.ht_cap.is_none() {
            return Ok(true);
        }
        match a {
            ht::BackAction::AddbaReq { dialog, params, timeout, ssn } => {
                let (mut status, mut p) = ht::answer_addba(&params, true, ht::MAX_BA_BUF, false);
                if status == 0 {
                    let mut out = Vec::new();
                    self.release_burst();
                    self.agg.stop(p.tid, &mut out);
                    self.deliver_all(out);
                    match self.rx_ba(p.tid, true, ssn, p.buf_size) {
                        Ok(()) => self.agg.start(p.tid, ssn, p.buf_size, &mut Vec::new()),
                        Err(e) if e.fw_assert => return Err(e),
                        Err(_) => {
                            (status, p) = ht::answer_addba(&params, false, ht::MAX_BA_BUF, false);
                        }
                    }
                }
                let r = ht::build_addba_resp(&self.bssid, &self.mac, &self.bssid, dialog, status, p, timeout);
                let _ = self.tx_mgmt_frame(&r);
            }
            ht::BackAction::AddbaResp { dialog, status, params, .. } => {
                if self.tx_ba.on || self.tx_ba.dialog != dialog || self.tx_ba.tries == 0 || params.tid != 0 {
                    return Ok(true);
                }
                // An answer ends the asking, also a refusal.
                self.tx_ba.tries = u8::MAX;
                if status == 0 {
                    let win = if params.buf_size == 0 { ht::MAX_BA_BUF } else { params.buf_size.min(ht::MAX_BA_BUF) };
                    match self.set_tx_ba(true, win) {
                        Ok(()) => self.tx_ba.on = true,
                        Err(e) if e.fw_assert => return Err(e),
                        Err(e) => {
                            self.env.log(&e.msg);
                            let d = ht::build_delba(&self.bssid, &self.mac, &self.bssid, 0, true, 1);
                            let _ = self.tx_mgmt_frame(&d);
                        }
                    }
                }
            }
            ht::BackAction::Delba { tid, initiator: true, .. } => {
                if self.agg.has(tid) {
                    let mut out = Vec::new();
                    self.agg.stop(tid, &mut out);
                    self.deliver_all(out);
                    self.rx_ba(tid, false, 0, 0).or_else(|e| if e.fw_assert { Err(e) } else { Ok(()) })?;
                }
            }
            ht::BackAction::Delba { tid, .. } => {
                if tid == 0 && self.tx_ba.on {
                    self.tx_ba.on = false;
                    self.set_tx_ba(false, 0).or_else(|e| if e.fw_assert { Err(e) } else { Ok(()) })?;
                }
            }
        }
        Ok(true)
    }

    /// Ask for aggregation of ordinary traffic, three times at most.
    fn offer_tx_ba(&mut self, now: u64) {
        let b = self.tx_ba;
        if !self.port || !self.qos || self.peer.ht_cap.is_none() || b.on || b.tries >= 3 || now < b.next_ms {
            return;
        }
        self.tx_ba = TxBa { on: false, tries: b.tries + 1, dialog: b.dialog.wrapping_add(1).max(1), next_ms: now + 1000 };
        let p = ht::BaParams { amsdu: false, immediate: true, tid: 0, buf_size: ht::MAX_BA_BUF };
        let f = ht::build_addba_req(&self.bssid, &self.mac, &self.bssid, self.tx_ba.dialog, p, 0, 0);
        let _ = self.tx_mgmt_frame(&f);
    }

    /// The next management frame that is not block-ack business.
    fn next_mgmt(&mut self) -> Result<Option<(Vec<u8>, bool)>, StaFail> {
        while let Some(m) = self.mgmt.pop_front() {
            if !self.on_back(&m.0)? {
                return Ok(Some(m));
            }
        }
        Ok(None)
    }

    // ---- the connection ------------------------------------------------------------------

    fn ht_cfg(&self, c: &Chan) -> ht::HtCfg {
        ht::HtCfg {
            rx_streams: self.nss, tx_streams: self.nss, ldpc: true, stbc: true, sgi20: true,
            sm_ps: ht::SM_PS_DISABLED, ht40: c.bw != mcu::CMD_CBW_20MHZ,
        }
    }

    /// Our rates and elements of the association request to `b`.
    pub fn assoc_cfg(&self, b: &wf::Bss) -> (Vec<u8>, Vec<u8>) {
        let p = ht::parse_bss_ies(&b.ies);
        let c = channel_of(b.channel, &p);
        let table: &[u8] = if c.two_ghz() { &RATES_24 } else { &RATES_5 };
        // What the AP calls basic we must call basic, too.
        let rates = table.iter().map(|r| r | b.rates.iter().find(|x| *x & 0x7f == *r).map_or(0, |x| x & 0x80)).collect();
        let mut ies = Vec::new();
        if p.wmm.is_some() {
            if p.ht_cap.is_some() {
                let h = self.ht_cfg(&c);
                ies.extend_from_slice(&ht::ht_cap_ie(&h));
                if p.vht_cap.is_some() && !c.two_ghz() {
                    ies.extend_from_slice(&ht::vht_cap_ie(&h));
                }
            }
            ies.extend_from_slice(&ht::wmm_info_ie(0));
        }
        (rates, ies)
    }

    /// Join `b`. After an error the caller runs `leave`.
    pub fn connect(&mut self, b: &wf::Bss, cfg: &StaCfg, sess: &mut Session, step: &mut dyn FnMut(ws::Phase), stop: &dyn Fn() -> bool) -> Result<(), StaFail> {
        ws::connect(&mut Hw { s: self, stop }, b, cfg, step, sess)
    }

    pub fn leave(&mut self, sess: &mut Session, deauth: bool) {
        ws::teardown(&mut Hw { s: self, stop: &|| false }, sess, deauth);
        self.joined = false;
    }

    /// Run a connection for `budget_ms`, or until `stop`: frames both ways, new keys, block-ack
    /// sessions, the watch over the AP. `Some`: the connection is over.
    pub fn run(&mut self, sess: &mut Session, budget_ms: u64, stop: &dyn Fn() -> bool) -> Option<StaFail> {
        let end = self.env.now_ms() + budget_ms;
        loop {
            if let Err(f) = self.pump() {
                return Some(f);
            }
            while let Some(e) = self.eapol.pop_front() {
                if let Some(f) = ws::on_eapol(&mut Hw { s: self, stop }, sess, &e) {
                    return Some(f);
                }
            }
            loop {
                match self.next_mgmt() {
                    Err(f) => return Some(f),
                    Ok(None) => break,
                    Ok(Some((f, verified))) => {
                        if let ws::Rx::Lost(f) = ws::on_mgmt(&mut Hw { s: self, stop }, sess, &f, verified) {
                            return Some(f);
                        }
                    }
                }
            }
            let now = self.env.now_ms();
            let mut out = Vec::new();
            self.agg.tick(now, &mut out);
            self.deliver_all(out);
            if now >= self.last_poll + 100 {
                self.last_poll = now;
                if let Some(f) = ws::poll_link(&mut Hw { s: self, stop }, sess) {
                    return Some(f);
                }
            }
            self.offer_tx_ba(now);
            while self.dev.tokens_in_flight() < TX_INFLIGHT {
                let Some(e) = self.env.tx() else { break };
                self.last_busy = now;
                match self.tx_eth(&e, false) {
                    Ok(_) => self.count.tx += 1,
                    Err(DmaErr::NoMem | DmaErr::QueueFull | DmaErr::NoToken | DmaErr::BadFrame) => self.count.tx_dropped += 1,
                    Err(e) => return Some(self.fail(e)),
                }
            }
            if self.dev.tokens_in_flight() < TX_INFLIGHT {
                self.last_done = self.last_done.max(now);
            } else if now >= self.last_done + TX_STALL_MS {
                self.broken = true;
                return Some(StaFail::fw_assert("the card sends nothing any more"));
            }
            let quiet = now.saturating_sub(self.last_heard);
            if (quiet > PROBE_AFTER_MS || self.beacon_loss.is_some()) && now >= self.probe_next {
                self.probe_next = now + PROBE_EVERY_MS;
                match self.tx_probe() {
                    Ok(_) | Err(DmaErr::NoMem | DmaErr::QueueFull | DmaErr::NoToken | DmaErr::BadFrame) => {}
                    Err(e) => return Some(self.fail(e)),
                }
            }
            // The report counts from its own time: the last frame may be old by then.
            let lost = self.beacon_loss.is_some_and(|t| now.saturating_sub(t) > BEACON_LOSS_MS);
            if lost || quiet > SILENCE_MS {
                return Some(StaFail::new(FailKind::BeaconLoss, format!("nothing heard from the AP for {quiet} ms")));
            }
            if now >= end || stop() {
                return None;
            }
            self.env.sleep(if now < self.last_busy + 50 || self.dev.tokens_in_flight() != 0 { 1 } else { 5 });
        }
    }

    /// Without a connection: keep the rings empty.
    pub fn idle(&mut self) -> Result<(), StaFail> {
        while self.env.tx().is_some() {}
        self.pump()
    }
}

fn copy(b: &[u8]) -> Option<Vec<u8>> {
    let mut v = Vec::new();
    v.try_reserve_exact(b.len()).ok()?;
    v.extend_from_slice(b);
    Some(v)
}

/// `f` without the `n` bytes at `at`.
fn without(f: &[u8], at: usize, n: usize) -> Option<Vec<u8>> {
    let tail = f.get(at + n..)?;
    let mut v = Vec::new();
    v.try_reserve_exact(f.len()).ok()?;
    v.extend_from_slice(&f[..at]);
    v.extend_from_slice(tail);
    Some(v)
}

/// A decrypted frame with its security header again (`mt76_insert_ccmp_hdr`; the card removes it
/// with the MIC): the replay check reads packet number and key from there. `pad` bytes behind the
/// MAC header are left out. `None`: neither CCMP nor TKIP, or no packet number.
fn with_sec_hdr(f: &[u8], fc: u16, rx: &RxFrame, pad: usize) -> Option<Vec<u8>> {
    let pn = rx.pn?;
    let kid = 0x20 | rx.key_id << 6;
    let iv = match rx.sec_mode {
        4 => [pn[5], pn[4], 0, kid, pn[3], pn[2], pn[1], pn[0]],
        2 | 3 => [pn[4], (pn[4] | 0x20) & 0x7f, pn[5], kid, pn[3], pn[2], pn[1], pn[0]],
        _ => return None,
    };
    let hl = wf::hdr_len(fc);
    let tail = f.get(hl + pad..)?;
    let mut v = Vec::new();
    v.try_reserve_exact(f.len() + 16).ok()?;
    v.extend_from_slice(&f[..hl]);
    v.extend_from_slice(&iv);
    v.extend_from_slice(tail);
    Some(v)
}

/// Append the body (from `hl`) of the next packet of an A-MSDU to `head`, whose last subframe is
/// cut to its length and padded to 4 bytes first.
fn append_subframe(head: &mut Vec<u8>, hl: usize, next: &[u8]) -> bool {
    let mut at = hl;
    loop {
        let Some(h) = head.get(at..at + 14) else { return false };
        let end = at + 14 + u16::from_be_bytes([h[12], h[13]]) as usize;
        let padded = hl + (end - hl + 3) / 4 * 4;
        if end > head.len() {
            return false;
        }
        if padded + 14 <= head.len() {
            at = padded;
            continue;
        }
        let Some(body) = next.get(hl..) else { return false };
        if padded + body.len() > AMSDU_MAX || head.try_reserve(4 + body.len()).is_err() {
            return false;
        }
        head.truncate(end);
        head.resize(padded, 0);
        head.extend_from_slice(body);
        return true;
    }
}

/// The 802.1D priority of an Ethernet frame: the IP precedence.
fn priority(eth: &[u8]) -> u8 {
    match (eth.get(12..14), eth.get(14), eth.get(15)) {
        (Some([0x08, 0x00]), _, Some(tos)) => tos >> 5,
        (Some([0x86, 0xdd]), Some(v), _) => v >> 1 & 7,
        _ => 0,
    }
}

/// The station as the shared connection rules see it. `stop`: a newer command waits.
struct Hw<'a, B: Mmio, P: DmaPool, E: Env> {
    s: &'a mut Station<B, P, E>,
    stop: &'a dyn Fn() -> bool,
}

impl<B: Mmio, P: DmaPool, E: Env> StaHw for Hw<'_, B, P, E> {
    type Err = StaFail;
    fn mac(&self) -> [u8; 6] {
        self.s.mac
    }
    fn now_ms(&self) -> u64 {
        self.s.env.now_ms()
    }
    fn aborted(&self) -> bool {
        (self.stop)()
    }
    fn random(&mut self, out: &mut [u8]) {
        self.s.env.random(out)
    }
    fn log(&self, msg: &str) {
        self.s.env.log(msg)
    }

    fn tx_mgmt(&mut self, frame: &[u8], _channel: u8) -> Result<(), StaFail> {
        let s = &mut *self.s;
        s.alive()?;
        if !s.assoc {
            s.ensure_roc()?;
        }
        let token = match s.tx_mgmt_frame(frame) {
            Ok(t) => t,
            Err(e) => return Err(s.fail(e)),
        };
        // A goodbye must be out before its station goes.
        if wf::frame_control(frame).is_some_and(|fc| matches!(wf::subtype(fc), wf::fc::STYPE_DEAUTH | wf::fc::STYPE_DISASSOC)) {
            s.wait_sent(token, 50);
        }
        Ok(())
    }

    fn wait_mgmt(&mut self, bssid: &[u8; 6], subtype: u16, timeout_ms: u64) -> Result<SaeWait, StaFail> {
        let end = self.now_ms() + timeout_ms;
        loop {
            self.s.pump()?;
            while let Some((f, _)) = self.s.next_mgmt()? {
                if wf::addr3(&f) != Some(*bssid) {
                    continue;
                }
                let st = wf::subtype(wf::frame_control(&f).unwrap_or(0));
                if st == subtype {
                    return Ok(SaeWait::Frame(f));
                }
                if st == wf::fc::STYPE_DEAUTH || st == wf::fc::STYPE_DISASSOC {
                    return Ok(SaeWait::Deauth(wf::parse_deauth_reason(&f).unwrap_or(0)));
                }
            }
            if self.now_ms() >= end || self.aborted() {
                return Ok(SaeWait::Timeout);
            }
            self.s.env.sleep(1);
        }
    }

    fn tx_eapol(&mut self, eth: &[u8]) -> Result<bool, StaFail> {
        match self.s.tx_eth(eth, true) {
            Ok(t) => {
                self.s.eapol_token = Some(t);
                Ok(true)
            }
            Err(DmaErr::NoMem | DmaErr::QueueFull | DmaErr::NoToken | DmaErr::BadFrame) => Ok(false),
            Err(e) => Err(self.s.fail(e)),
        }
    }

    fn wait_handshake(&mut self, timeout_ms: u64) -> Result<HsRx, StaFail> {
        let end = self.now_ms() + timeout_ms;
        loop {
            self.s.pump()?;
            if let Some(e) = self.s.eapol.pop_front() {
                return Ok(HsRx::Eapol(e));
            }
            if let Some((f, _)) = self.s.next_mgmt()? {
                return Ok(HsRx::Mgmt(f));
            }
            if self.now_ms() >= end || self.aborted() {
                return Ok(HsRx::Timeout);
            }
            self.s.env.sleep(1);
        }
    }

    /// Only remembers the network: channel time is taken when the first frame goes out, and
    /// again when it ran out.
    fn join_begin(&mut self, b: &wf::Bss) -> Result<(), StaFail> {
        let s = &mut *self.s;
        s.forget_link();
        s.bssid = b.bssid;
        s.peer = ht::parse_bss_ies(&b.ies);
        s.chan = channel_of(b.channel, &s.peer);
        s.rates = b.rates.clone();
        s.rssi = b.rssi;
        s.qos = s.peer.wmm.is_some();
        s.aid = 0;
        s.joined = true;
        s.last_heard = s.env.now_ms();
        Ok(())
    }

    fn join_end(&mut self) {
        self.s.end_roc();
    }

    fn sta_add(&mut self, _b: &wf::Bss) -> Result<(), StaFail> {
        self.s.clear_adm(AP_WCID);
        self.s.send_ap_record(false)
    }

    fn sta_assoc(&mut self, b: &wf::Bss, a: &AssocInfo) -> Result<(), StaFail> {
        let s = &mut *self.s;
        s.aid = a.aid;
        s.secured = a.secured;
        s.pmf = a.pmf;
        if !a.resp_rates.is_empty() {
            s.rates = a.resp_rates.clone();
        }
        // The answer decides what both sides use; the beacon said what is possible.
        let r = ht::parse_bss_ies(&a.resp_ies);
        s.qos = s.peer.wmm.is_some() && r.wmm.is_some();
        s.peer.wmm = r.wmm.or(s.peer.wmm);
        s.peer.ht_cap = r.ht_cap;
        s.peer.vht_cap = r.vht_cap;
        if !s.qos || s.peer.ht_cap.is_none() {
            s.chan = Chan { center: s.chan.primary, bw: mcu::CMD_CBW_20MHZ, ..s.chan };
        }
        // From here on the AP may send message 1.
        s.guard = Some(wf::RxGuard::new(s.bssid, s.mac, a.secured));
        let now = s.env.now_ms();
        for p in core::mem::take(&mut s.early) {
            s.on_frame(&p, now);
        }
        let link = s.bss_link(b.dtim_period, b.beacon_interval);
        // Set before the first command: a teardown must undo a half-made association, too.
        s.assoc = true;
        s.uni(uni::BSS_INFO_UPDATE, &mcu::uni_bss_link(&STA_VIF, GROUP_WCID, &link, true))?;
        let c = s.chan;
        s.uni(uni::BSS_INFO_UPDATE, &mcu::uni_bss_rlm(STA_VIF.bss_idx, c.primary, c.center, c.bw, c.band(), op::chains(s.nss)))?;
        s.clear_adm(AP_WCID);
        s.send_ap_record(true)?;
        s.set_timing(a.capability & 0x0400 != 0);
        let w = s.peer.wmm.filter(|_| s.qos).map_or(ht::WmmParams::defaults(), |w| w.params());
        let q = |i: usize| mcu::Edca { cw_min: w.ac[i].cw_min, cw_max: w.ac[i].cw_max, txop: w.ac[i].txop, aifs: w.ac[i].aifsn as u16 };
        let ac = [q(ht::ACI_VO), q(ht::ACI_VI), q(ht::ACI_BE), q(ht::ACI_BK)];
        s.ce(ce::SET_EDCA_PARMS, &mcu::set_edca(STA_VIF.bss_idx, STA_VIF.wmm_idx, s.qos, &ac))?;
        s.send_group_record()?;
        s.uni(uni::BSS_INFO_UPDATE, &mcu::uni_bss_bcnft(STA_VIF.bss_idx, b.beacon_interval, b.dtim_period.max(1)))?;
        s.end_roc();
        s.last_heard = s.env.now_ms();
        Ok(())
    }

    fn sta_remove(&mut self) {
        let s = &mut *self.s;
        let was = s.assoc;
        let gone = [
            mcu::sta_rec_basic_ap(s.aid, &s.bssid, s.qos, mcu::CONN_STATE_DISCONNECT, false),
            mcu::sta_rec_wtbl(AP_WCID, mcu::WTBL_RESET_AND_SET, &[]),
        ];
        let mut r = s.uni(uni::STA_REC_UPDATE, &mcu::sta_req(STA_VIF.bss_idx, AP_WCID, STA_VIF.omac_idx, &gone));
        s.clear_adm(AP_WCID);
        if was {
            let link = s.bss_link(0, 0);
            r = r.and(s.uni(uni::BSS_INFO_UPDATE, &mcu::uni_bss_link(&STA_VIF, GROUP_WCID, &link, false)));
            r = r.and(s.ce(ce::SET_BSS_ABORT, &mcu::bss_abort(STA_VIF.bss_idx)));
        }
        s.forget_link();
        if let Err(e) = r {
            // The firmware kept something of this connection: the next one starts it anew.
            s.broken = true;
            s.env.log(&format!("leaving the network: {}", e.msg));
        }
    }

    fn install_ptk(&mut self, tk: [u8; 16]) -> Result<(), StaFail> {
        let s = &mut *self.s;
        if s.ptk {
            // What arrived under the old key goes up first, and message 4 leaves under it.
            if let Some(t) = s.eapol_token.take() {
                s.wait_sent(t, 100);
            }
            s.pump()?;
            s.release_burst();
            let mut out = Vec::new();
            for r in s.agg.tids.iter_mut().flatten() {
                r.flush(&mut out);
            }
            s.deliver_all(out);
        }
        s.send_key(false, mcu::sta_rec_key(mcu::CIPHER_AES_CCMP, 0, &tk))?;
        if let Some(g) = s.guard.as_mut() {
            g.pairwise_key();
        }
        s.mgmt_pn = 0;
        s.ptk = true;
        Ok(())
    }

    fn install_gtk(&mut self, key_id: u8, key: &[u8], rsc: [u8; 8]) -> Result<(), StaFail> {
        let s = &mut *self.s;
        let ccmp: Option<[u8; 16]> = key.try_into().ok();
        let cipher = if ccmp.is_some() { mcu::CIPHER_AES_CCMP } else { mcu::CIPHER_TKIP };
        s.send_key(true, mcu::sta_rec_key(cipher, key_id, key))?;
        s.gtk = ccmp.map(|k| (key_id, k));
        if let Some(g) = s.guard.as_mut() {
            g.set_tkip_group(ccmp.is_none());
            g.group_key(key_id, wc::rsc_pn(&rsc));
        }
        Ok(())
    }

    /// The host checks group management frames itself (`wifi_sta::group_accepts`), so a
    /// firmware that does not take the key is no failure.
    fn install_igtk(&mut self, _key_id: u16, key: [u8; 16], _ipn: u64) -> Result<(), StaFail> {
        let s = &mut *self.s;
        let Some((id, gtk)) = s.gtk else { return Ok(()) };
        match s.send_key(true, mcu::sta_rec_key_bip(id, &gtk, &key)) {
            Err(e) if e.fw_assert => Err(e),
            Err(e) => {
                s.env.log(&e.msg);
                Ok(())
            }
            Ok(()) => Ok(()),
        }
    }

    fn set_port(&mut self, authorized: bool) {
        let s = &mut *self.s;
        s.port = authorized;
        let now = s.env.now_ms();
        s.last_heard = now;
        s.last_done = now;
        s.tx_ba = TxBa { next_ms: now + 500, ..s.tx_ba };
        // Nothing that was queued for an earlier network goes out on this one.
        while s.env.tx().is_some() {}
    }
}
