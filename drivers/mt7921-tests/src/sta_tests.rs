//! `wifi_sta` against a fake `StaHw` with a simulated AP (open / WPA2-PSK / PSK + PMF /
//! WPA3-SAE): the iwlwifi connect scenarios (wpa3, akm6, pmf, teardown) ported onto the
//! shared state machine. The AP side is written from the standard, as in the iwlwifi tests.

use crate::iwl_sae::SaeWait;
use crate::wifi_crypto as wc;
use crate::wifi_crypto::key_info;
use crate::wifi_frame as wf;
use crate::wifi_sae as sae;
use crate::wifi_sta::*;
use alloc::boxed::Box;
use alloc::collections::VecDeque;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;

/// The same access point behind the simulated card (`mt76/sta.rs`).
mod card;

const AP: [u8; 6] = [0x02, 0, 0, 0, 0, 1];
const STA: [u8; 6] = [0x02, 0, 0, 0, 0, 2];
const SSID: &[u8] = b"LeandrOS-Net";
const PSK: &[u8] = b"correct horse";
const CCMP: u32 = 0x000f_ac04;

fn rng(seed: u64) -> impl FnMut(&mut [u8]) {
    let mut st = seed;
    move |b: &mut [u8]| {
        for x in b.iter_mut() {
            st = st.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            *x = (st >> 33) as u8;
        }
    }
}

fn mgmt(st: u16, dst: &[u8; 6], src: &[u8; 6], body: &[u8]) -> Vec<u8> {
    let mut v = st.to_le_bytes().to_vec();
    v.extend_from_slice(&[0, 0]);
    v.extend_from_slice(dst);
    v.extend_from_slice(src);
    v.extend_from_slice(&AP);
    v.extend_from_slice(&[0, 0]);
    v.extend_from_slice(body);
    v
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Sec { Open, Psk, PskPmf, Sae }

struct ApCfg {
    sec: Sec,
    /// The AP's secret (passphrase); the station may have another.
    pw: Vec<u8>,
    auth_status: u16,
    assoc_status: u16,
    /// Never answers authentication.
    silent: bool,
    /// Never sends message 1.
    no_msg1: bool,
    td: Option<u8>,
    /// Further elements of the association response.
    resp_ies: Vec<u8>,
}

impl ApCfg {
    fn new(sec: Sec) -> Self { ApCfg { sec, pw: PSK.to_vec(), auth_status: 0, assoc_status: 0, silent: false, no_msg1: false, td: None, resp_ies: vec![] } }
    fn rsne(&self) -> Vec<u8> {
        match self.sec {
            Sec::Open => vec![],
            Sec::Psk => wc::rsn_ie_psk(CCMP).to_vec(),
            Sec::PskPmf => wc::rsn_ie_build(CCMP, 2, wc::RSN_CAP_MFPC | wc::RSN_CAP_MFPR, None),
            Sec::Sae => wc::rsn_ie_build(CCMP, 8, wc::RSN_CAP_MFPC | wc::RSN_CAP_MFPR, None),
        }
    }
    fn bss(&self) -> wf::Bss {
        let rsn = match self.sec {
            Sec::Open => None,
            Sec::Psk => Some(wf::RsnInfo { version: 1, group: CCMP, pairwise: vec![CCMP], akm: vec![0x000f_ac02], caps: 0 }),
            Sec::PskPmf => Some(wf::RsnInfo { version: 1, group: CCMP, pairwise: vec![CCMP], akm: vec![0x000f_ac02], caps: 0xc0 }),
            Sec::Sae => Some(wf::RsnInfo { version: 1, group: CCMP, pairwise: vec![CCMP], akm: vec![0x000f_ac08], caps: 0xc0 }),
        };
        wf::Bss { bssid: AP, ssid: SSID.to_vec(), channel: 36, beacon_interval: 100, capability: 0x0411, tsf: 0, rates: vec![0x8c, 0x12, 0x98, 0x24],
                  rsn, wpa1: false, ht: false, vht: false, dtim_period: 1, erp: None, rssi: -50, ies: self.rsne() }
    }
}

/// The simulated AP: answers on the air, authenticates the 4-way handshake.
struct Air {
    cfg: ApCfg,
    sae: Option<sae::Sae>,
    pmk: [u8; 32],
    sta_rsne: Vec<u8>,
    ptk: Option<wc::Ptk>,
    an: [u8; 32],
    msg4_seen: bool,
    mic_failures: u32,
}

/// The fake radio.
struct Fake {
    air: Air,
    q_mgmt: VecDeque<SaeWait>,
    q_hs: VecDeque<HsRx>,
    clock: u64,
    abort_after_join: bool,
    joined: bool,
    trace: Vec<String>,
    sent_mgmt: Vec<Vec<u8>>,
    ptk: Option<[u8; 16]>,
    gtks: Vec<(u8, usize)>,
    ptk_refused: bool,
    gtk_refused: bool,
    eapol_sent: u32,
    ap_counter: u64,
    igtk: Option<(u16, [u8; 16], u64)>,
    port: bool,
    assoc: Option<AssocInfo>,
    rnd: Box<dyn FnMut(&mut [u8])>,
}

impl Fake {
    fn new(cfg: ApCfg) -> Fake {
        let mut an = [0u8; 32];
        for i in 0..32 { an[i] = 0xa0 + (i % 16) as u8; }
        let pmk = wc::wpa_psk(&cfg.pw, SSID);
        Fake {
            air: Air { cfg, sae: None, pmk, sta_rsne: vec![], ptk: None, an, msg4_seen: false, mic_failures: 0 },
            q_mgmt: VecDeque::new(), q_hs: VecDeque::new(), clock: 1000, abort_after_join: false, joined: false,
            trace: vec![], sent_mgmt: vec![], ptk: None, gtks: vec![], ptk_refused: false, gtk_refused: false, eapol_sent: 0, ap_counter: 0, igtk: None, port: false, assoc: None,
            rnd: Box::new(rng(0x5eed)),
        }
    }
    fn t(&mut self, s: &str) { self.trace.push(String::from(s)); }
    fn akm_version(&self) -> u16 { if self.air.cfg.sec == Sec::Sae { 0 } else { 2 } }
    fn derive(&self, snonce: &[u8; 32]) -> wc::Ptk {
        match self.air.cfg.sec {
            Sec::Sae => wc::derive_ptk_sha256(&self.air.pmk, &AP, &STA, &self.air.an, snonce),
            _ => wc::derive_ptk(&self.air.pmk, &AP, &STA, &self.air.an, snonce),
        }
    }
    fn eth(&self, pdu: Vec<u8>) -> Vec<u8> {
        let mut f = STA.to_vec();
        f.extend_from_slice(&AP);
        f.extend_from_slice(&wc::ETHERTYPE_EAPOL.to_be_bytes());
        f.extend_from_slice(&pdu);
        f
    }
    fn send_msg1(&mut self) {
        self.ap_counter += 1;
        let m = wc::build_eapol_key(2, self.akm_version() | key_info::TYPE_PAIRWISE | key_info::ACK, 16, &self.ap_counter.to_be_bytes(), &self.air.an, &[]);
        let e = self.eth(m);
        self.q_hs.push_back(HsRx::Eapol(e));
    }
    fn on_msg2_or_4(&mut self, pdu: &[u8]) {
        let k = match wc::parse_eapol_key(pdu) { Some(k) => k, None => return };
        if k.nonce == [0; 32] {
            if self.air.ptk.as_ref().map_or(false, |p| wc::eapol_mic_ok(&p.kck, pdu)) { self.air.msg4_seen = true; }
            return;
        }
        // Message 2: verify the MIC with the PTK from the station's nonce and its RSNE.
        let snonce = k.nonce;
        self.air.sta_rsne = k.key_data.to_vec();
        let ptk = self.derive(&snonce);
        if !wc::eapol_mic_ok(&ptk.kck, pdu) { self.air.mic_failures += 1; return; }
        // Message 3: AP RSNE, GTK, (IGTK), (Transition Disable), wrapped.
        let mut kd = self.air.cfg.rsne();
        kd.extend_from_slice(&[0xdd, 22, 0x00, 0x0f, 0xac, 0x01, 0x01, 0x00]);
        kd.extend_from_slice(&[0x77u8; 16]);
        if matches!(self.air.cfg.sec, Sec::PskPmf | Sec::Sae) {
            kd.extend_from_slice(&[0xdd, 28, 0x00, 0x0f, 0xac, 0x09, 4, 0, 9, 0, 0, 0, 0, 0]);
            kd.extend_from_slice(&[0x42u8; 16]);
        }
        if let Some(bits) = self.air.cfg.td { kd.extend_from_slice(&[0xdd, 5, 0x00, 0x0f, 0xac, 0x20, bits]); }
        kd.push(0xdd);
        while kd.len() % 8 != 0 || kd.len() < 16 { kd.push(0); }
        let wrapped = wc::aes_key_wrap(&ptk.kek, &kd);
        let flags = key_info::TYPE_PAIRWISE | key_info::INSTALL | key_info::ACK | key_info::MIC | key_info::SECURE | key_info::ENCRYPTED_KEY_DATA;
        self.ap_counter += 1;
        let mut m3 = wc::build_eapol_key(2, self.akm_version() | flags, 16, &self.ap_counter.to_be_bytes(), &self.air.an, &wrapped);
        wc::eapol_set_mic(&ptk.kck, &mut m3);
        self.air.ptk = Some(ptk);
        let e = self.eth(m3);
        self.q_hs.push_back(HsRx::Eapol(e));
    }
    /// A group-key handshake message 1 (GTK id 2) from the AP, after the connection.
    fn group_msg1(&self, key: [u8; 16]) -> Vec<u8> { self.group_msg1_at(key, 3) }
    fn group_msg1_at(&self, key: [u8; 16], counter: u64) -> Vec<u8> {
        let ptk = self.air.ptk.as_ref().unwrap();
        let mut kd = vec![0xdd, 22, 0x00, 0x0f, 0xac, 0x01, 0x02, 0x00];
        kd.extend_from_slice(&key);
        kd.push(0xdd);
        while kd.len() % 8 != 0 || kd.len() < 16 { kd.push(0); }
        let wrapped = wc::aes_key_wrap(&ptk.kek, &kd);
        let flags = key_info::ACK | key_info::MIC | key_info::SECURE | key_info::ENCRYPTED_KEY_DATA;
        let mut m = wc::build_eapol_key(2, self.akm_version() | flags, 16, &counter.to_be_bytes(), &[0; 32], &wrapped);
        wc::eapol_set_mic(&ptk.kck, &mut m);
        self.eth(m)
    }
    fn from_ap(&self, st: u16, body: &[u8]) -> Vec<u8> { mgmt(st, &STA, &AP, body) }
}

impl StaHw for Fake {
    type Err = StaFail;
    fn mac(&self) -> [u8; 6] { STA }
    fn now_ms(&self) -> u64 { self.clock }
    fn aborted(&self) -> bool { self.abort_after_join && self.joined }
    fn random(&mut self, out: &mut [u8]) { (self.rnd)(out) }
    fn log(&self, _m: &str) {}
    fn tx_mgmt(&mut self, frame: &[u8], _ch: u8) -> Result<(), StaFail> {
        self.sent_mgmt.push(frame.to_vec());
        let st = wf::subtype(wf::frame_control(frame).unwrap());
        if st == wf::fc::STYPE_AUTH {
            if self.air.cfg.silent { return Ok(()); }
            let alg = u16::from_le_bytes([frame[24], frame[25]]);
            if alg == 0 {
                let mut b = vec![0, 0, 2, 0];
                b.extend_from_slice(&self.air.cfg.auth_status.to_le_bytes());
                let f = self.from_ap(wf::fc::STYPE_AUTH, &b);
                self.q_mgmt.push_back(SaeWait::Frame(f));
            } else if let Some(a) = wf::auth_body(frame).and_then(sae::parse_auth) {
                if a.seq == 1 && self.air.sae.is_none() {
                    let mut r = rng(0xa11ce);
                    let pwe = sae::pwe_hunt_and_peck(&self.air.cfg.pw, &AP, &STA, None, &mut r).unwrap();
                    let mut ap = sae::Sae::new(pwe, &mut r).unwrap();
                    let (_, commit) = sae::split_commit(false, a.rest).unwrap();
                    ap.process_commit(commit).unwrap();
                    let cf = sae::commit_frame(sae::STATUS_SUCCESS, &[], &ap.commit_body());
                    let kf = sae::confirm_frame(&ap.confirm_body().unwrap());
                    self.air.pmk = ap.pmk;
                    self.air.sae = Some(ap);
                    let (c, k) = (self.from_ap(wf::fc::STYPE_AUTH, &cf), self.from_ap(wf::fc::STYPE_AUTH, &kf));
                    self.q_mgmt.push_back(SaeWait::Frame(c));
                    self.q_mgmt.push_back(SaeWait::Frame(k));
                }
            }
        } else if st == wf::fc::STYPE_ASSOC_REQ {
            let mut b = Vec::new();
            b.extend_from_slice(&0x0411u16.to_le_bytes());
            b.extend_from_slice(&self.air.cfg.assoc_status.to_le_bytes());
            b.extend_from_slice(&(0xc000u16 | 7).to_le_bytes());
            b.extend_from_slice(&[1, 4, 0x8c, 0x12, 0x98, 0x24]);
            b.extend_from_slice(&self.air.cfg.resp_ies);
            let f = self.from_ap(wf::fc::STYPE_ASSOC_RESP, &b);
            self.q_mgmt.push_back(SaeWait::Frame(f));
            if self.air.cfg.assoc_status == 0 && self.air.cfg.sec != Sec::Open && !self.air.cfg.no_msg1 { self.send_msg1(); }
        }
        Ok(())
    }
    fn wait_mgmt(&mut self, _b: &[u8; 6], _st: u16, t: u64) -> Result<SaeWait, StaFail> {
        match self.q_mgmt.pop_front() {
            Some(w) => Ok(w),
            None => { self.clock += t; Ok(SaeWait::Timeout) }
        }
    }
    fn tx_eapol(&mut self, eth: &[u8]) -> Result<bool, StaFail> {
        assert_eq!(&eth[0..6], &AP, "to the AP");
        assert_eq!(&eth[6..12], &STA);
        self.eapol_sent += 1;
        self.on_msg2_or_4(&eth[14..]);
        Ok(true)
    }
    fn wait_handshake(&mut self, t: u64) -> Result<HsRx, StaFail> {
        match self.q_hs.pop_front() {
            Some(x) => Ok(x),
            None => { self.clock += t; Ok(HsRx::Timeout) }
        }
    }
    fn join_begin(&mut self, _b: &wf::Bss) -> Result<(), StaFail> { self.joined = true; self.t("join_begin"); Ok(()) }
    fn join_end(&mut self) { self.joined = false; self.t("join_end"); }
    fn sta_add(&mut self, _b: &wf::Bss) -> Result<(), StaFail> { self.t("sta_add"); Ok(()) }
    fn sta_assoc(&mut self, _b: &wf::Bss, a: &AssocInfo) -> Result<(), StaFail> { self.assoc = Some(a.clone()); self.t("sta_assoc"); Ok(()) }
    fn sta_remove(&mut self) { self.t("sta_remove"); }
    fn install_ptk(&mut self, tk: [u8; 16]) -> Result<(), StaFail> {
        if self.ptk_refused { return Err(StaFail::new(FailKind::Other, "refused")); }
        self.ptk = Some(tk); self.t("ptk"); Ok(()) }
    fn install_gtk(&mut self, id: u8, key: &[u8], _rsc: [u8; 8]) -> Result<(), StaFail> {
        if self.gtk_refused { return Err(StaFail::new(FailKind::FwError, "group key")); }
        self.gtks.push((id, key.len()));
        self.t("gtk");
        Ok(())
    }
    fn install_igtk(&mut self, id: u16, key: [u8; 16], ipn: u64) -> Result<(), StaFail> { self.igtk = Some((id, key, ipn)); self.t("igtk"); Ok(()) }
    fn set_port(&mut self, a: bool) { self.port = a; self.t(if a { "port_open" } else { "port_close" }); }
}

fn cfg_for(sec: Sec) -> StaCfg {
    let pmk = wc::wpa_psk(PSK, SSID);
    StaCfg {
        pmk: if matches!(sec, Sec::Psk | Sec::PskPmf) { Some(pmk) } else { None },
        sae_pw: if sec == Sec::Sae { Some(PSK.to_vec()) } else { None },
        pmf_capable: true, h2e_require: false, rates: vec![0x8c, 0x12, 0x98, 0x24], extra_ies: vec![],
    }
}

fn run(hw: &mut Fake, cfg: &StaCfg) -> (Result<(), StaFail>, Session) {
    let b = hw.air.cfg.bss();
    let mut sess = Session::new(STA);
    let mut steps = Vec::new();
    let r = connect(hw, &b, cfg, &mut |p| steps.push(p), &mut sess);
    if r.is_ok() { assert_eq!(steps.last(), if hw.air.cfg.sec == Sec::Open { Some(&Phase::Associating) } else { Some(&Phase::Handshake) }); }
    (r, sess)
}

// ── connect scenarios ───────────────────────────────────────────────────────

#[test]
fn open_network_joins_without_a_handshake() {
    let mut hw = Fake::new(ApCfg::new(Sec::Open));
    let (r, sess) = run(&mut hw, &cfg_for(Sec::Open));
    r.unwrap();
    assert_eq!(hw.trace, ["join_begin", "sta_add", "sta_assoc", "port_open", "join_end"]);
    assert!(hw.ptk.is_none() && hw.gtks.is_empty());
    assert!(!sess.pmf_on);
    assert_eq!(hw.assoc.as_ref().unwrap().aid, 7);
    assert!(!hw.assoc.as_ref().unwrap().secured);
}

#[test]
fn wpa2_psk_handshake_installs_keys_then_opens_the_port() {
    let mut hw = Fake::new(ApCfg::new(Sec::Psk));
    let (r, sess) = run(&mut hw, &cfg_for(Sec::Psk));
    r.unwrap();
    assert_eq!(hw.trace, ["join_begin", "sta_add", "sta_assoc", "ptk", "gtk", "port_open", "join_end"]);
    assert_eq!(hw.ptk.unwrap(), hw.air.ptk.as_ref().unwrap().tk);
    assert_eq!(hw.gtks, [(1u8, 16usize)]);
    assert!(hw.air.msg4_seen);
    assert!(!sess.pmf_on && hw.igtk.is_none());
    assert!(sess.sup.as_ref().unwrap().is_complete());
    // The association RSN element: PSK (akm 2), no PMF capability.
    let resp = hw.assoc.as_ref().unwrap();
    assert!(resp.secured && !resp.pmf);
    assert_eq!(hw.air.sta_rsne, wc::rsn_ie_psk(CCMP).to_vec());
    assert_eq!(sess.prog, Prog { joined: false, sta: true, authed: true, assoc: true, port: true });
}

#[test]
fn wrong_psk_is_a_handshake_failure_after_message_2() {
    let mut cfg = ApCfg::new(Sec::Psk);
    cfg.pw = b"other horse".to_vec();
    let mut hw = Fake::new(cfg);
    let (r, mut sess) = run(&mut hw, &cfg_for(Sec::Psk));
    let f = r.unwrap_err();
    assert_eq!(f.kind, FailKind::Handshake);
    assert!(f.msg2_sent, "our message 2 went out, the AP could not verify it");
    assert_eq!(hw.air.mic_failures, 1);
    assert!(hw.clock >= 1000 + 6000);
    hw.trace.clear();
    teardown(&mut hw, &mut sess, true);
    assert_eq!(wf::subtype(wf::frame_control(hw.sent_mgmt.last().unwrap()).unwrap()), wf::fc::STYPE_DEAUTH);
    assert_eq!(hw.trace, ["sta_remove", "join_end"]);
}

#[test]
fn ap_that_never_starts_the_handshake_is_not_msg2_sent() {
    let mut cfg = ApCfg::new(Sec::Psk);
    cfg.no_msg1 = true;
    let mut hw = Fake::new(cfg);
    let f = run(&mut hw, &cfg_for(Sec::Psk)).0.unwrap_err();
    assert_eq!(f.kind, FailKind::Handshake);
    assert!(!f.msg2_sent);
}

#[test]
fn deauth_during_the_handshake_ends_it_with_the_reason() {
    let mut cfg = ApCfg::new(Sec::Psk);
    cfg.no_msg1 = true;
    let mut hw = Fake::new(cfg);
    let d = hw.from_ap(wf::fc::STYPE_DEAUTH, &15u16.to_le_bytes());
    hw.q_hs.push_back(HsRx::Mgmt(d));
    let (r, sess) = run(&mut hw, &cfg_for(Sec::Psk));
    let f = r.unwrap_err();
    assert_eq!((f.kind, f.ieee_reason), (FailKind::Handshake, 15));
    assert!(!sess.prog.authed, "an AP that deauthenticated us needs no deauthentication from us");
}

#[test]
fn psk_on_a_pmf_required_network_uses_pmf_and_installs_the_igtk() {
    let mut hw = Fake::new(ApCfg::new(Sec::PskPmf));
    let (r, sess) = run(&mut hw, &cfg_for(Sec::PskPmf));
    r.unwrap();
    assert_eq!(hw.trace, ["join_begin", "sta_add", "sta_assoc", "ptk", "gtk", "igtk", "port_open", "join_end"]);
    assert!(sess.pmf_on && hw.assoc.as_ref().unwrap().pmf);
    assert_eq!(hw.igtk, Some((4, [0x42; 16], 9)));
    assert_eq!(sess.igtk[0].map(|g| (g.id, g.ipn)), Some((4, 9)));
    assert_eq!(hw.air.sta_rsne, wc::rsn_ie_build(CCMP, 2, wc::RSN_CAP_MFPC | wc::RSN_CAP_MFPR, None));
}

#[test]
fn pmf_required_but_wpa3_disabled_is_refused_before_any_frame() {
    let mut hw = Fake::new(ApCfg::new(Sec::PskPmf));
    let mut cfg = cfg_for(Sec::PskPmf);
    cfg.pmf_capable = false;
    let f = run(&mut hw, &cfg).0.unwrap_err();
    assert_eq!(f.kind, FailKind::UnsupportedSecurity);
    assert!(hw.trace.is_empty() && hw.sent_mgmt.is_empty());
}

#[test]
fn wpa3_sae_connects_with_pmkid_akm8_and_pmf() {
    let mut hw = Fake::new(ApCfg::new(Sec::Sae));
    let (r, sess) = run(&mut hw, &cfg_for(Sec::Sae));
    r.unwrap();
    assert_eq!(hw.trace, ["join_begin", "sta_add", "sta_assoc", "ptk", "gtk", "igtk", "port_open", "join_end"]);
    assert!(sess.pmf_on);
    // Association RSN: AKM 8 with MFPC|MFPR (and a PMKID); message 2 repeats it.
    let info = wf::parse_rsn(&hw.air.sta_rsne[2..]).unwrap();
    assert_eq!((info.akm.clone(), info.caps), (vec![0x000f_ac08], wc::RSN_CAP_MFPC | wc::RSN_CAP_MFPR));
    assert!(hw.air.msg4_seen && hw.ptk.unwrap() == hw.air.ptk.as_ref().unwrap().tk);
}

#[test]
fn sae_wrong_password_is_wrong_key_and_never_falls_back() {
    let mut cfg = ApCfg::new(Sec::Sae);
    cfg.pw = b"other horse".to_vec();
    let mut hw = Fake::new(cfg);
    let f = run(&mut hw, &cfg_for(Sec::Sae)).0.unwrap_err();
    assert_eq!(f.kind, FailKind::WrongKey);
    assert!(!psk_fallback_ok(&f, 0));
}

#[test]
fn silent_ap_in_sae_allows_psk_fallback_unless_transition_disable_was_seen() {
    let mut cfg = ApCfg::new(Sec::Sae);
    cfg.silent = true;
    let mut hw = Fake::new(cfg);
    let f = run(&mut hw, &cfg_for(Sec::Sae)).0.unwrap_err();
    assert_eq!(f.kind, FailKind::Timeout);
    assert!(f.sae_silent);
    assert!(psk_fallback_ok(&f, 0));
    assert!(!psk_fallback_ok(&f, wc::TD_WPA3_PERSONAL), "Transition Disable forbids the downgrade");
}

#[test]
fn transition_disable_kde_is_kept() {
    let mut cfg = ApCfg::new(Sec::Sae);
    cfg.td = Some(wc::TD_WPA3_PERSONAL);
    let mut hw = Fake::new(cfg);
    let (r, sess) = run(&mut hw, &cfg_for(Sec::Sae));
    r.unwrap();
    assert_eq!(sess.td_bits, wc::TD_WPA3_PERSONAL);
}

#[test]
fn plan_rules() {
    let mut open = ApCfg::new(Sec::Psk).bss();
    open.rsn = None;
    assert_eq!(plan(&open, &cfg_for(Sec::Psk)).unwrap_err().kind, FailKind::UnsupportedSecurity, "no RSN element");
    assert!(plan(&open, &cfg_for(Sec::Open)).is_ok(), "open credentials ignore the RSN question");
    let psk_ap = ApCfg::new(Sec::Psk).bss();
    let p = plan(&psk_ap, &cfg_for(Sec::Psk)).unwrap();
    assert_eq!(p, Plan { secured: true, pmf: false, h2e: false, sae: false, group_tkip: false });
    assert_eq!(plan(&psk_ap, &cfg_for(Sec::Sae)).unwrap_err().kind, FailKind::UnsupportedSecurity, "no SAE AKM");
    let sae_ap = ApCfg::new(Sec::Sae).bss();
    assert_eq!(plan(&sae_ap, &cfg_for(Sec::Psk)).unwrap_err().kind, FailKind::UnsupportedSecurity, "no PSK AKM");
    let mut c = cfg_for(Sec::Sae);
    c.h2e_require = true;
    assert!(plan(&sae_ap, &c).unwrap_err().msg.contains("hash-to-element"));
    let mut h = sae_ap.clone();
    h.ies.extend_from_slice(&[244, 1, 0x20]);
    assert!(plan(&h, &c).unwrap().h2e);
    let mut mixed = psk_ap.clone();
    mixed.rsn.as_mut().unwrap().group = wf::SUITE_TKIP;
    assert!(plan(&mixed, &cfg_for(Sec::Psk)).unwrap().group_tkip);
    assert_eq!(own_rsn(&Plan { secured: true, pmf: false, h2e: false, sae: false, group_tkip: true }, None),
               wc::rsn_ie_psk(wf::SUITE_TKIP).to_vec());
}

#[test]
fn refusals_and_timeouts_in_auth_and_assoc() {
    let mut cfg = ApCfg::new(Sec::Open);
    cfg.auth_status = 13;
    let mut hw = Fake::new(cfg);
    let (r, mut sess) = run(&mut hw, &cfg_for(Sec::Open));
    let f = r.unwrap_err();
    assert_eq!((f.kind, f.ieee_status), (FailKind::AuthRejected, 13));
    // Teardown after an authentication refusal: station and channel go, no deauthentication.
    hw.trace.clear();
    let n = hw.sent_mgmt.len();
    teardown(&mut hw, &mut sess, true);
    assert_eq!(hw.trace, ["sta_remove", "join_end"]);
    assert_eq!(hw.sent_mgmt.len(), n);

    let mut cfg = ApCfg::new(Sec::Open);
    cfg.silent = true;
    let mut hw = Fake::new(cfg);
    let f = run(&mut hw, &cfg_for(Sec::Open)).0.unwrap_err();
    assert_eq!(f.kind, FailKind::Timeout);
    assert_eq!(hw.sent_mgmt.len(), 3, "three attempts");

    let mut cfg = ApCfg::new(Sec::Open);
    cfg.assoc_status = 17;
    let mut hw = Fake::new(cfg);
    let (r, mut sess) = run(&mut hw, &cfg_for(Sec::Open));
    let f = r.unwrap_err();
    assert_eq!((f.kind, f.ieee_status), (FailKind::AssocRejected, 17));
    // Authenticated but not associated: a deauthentication is due.
    hw.trace.clear();
    teardown(&mut hw, &mut sess, true);
    assert_eq!(hw.trace, ["sta_remove", "join_end"]);
    assert_eq!(wf::subtype(wf::frame_control(hw.sent_mgmt.last().unwrap()).unwrap()), wf::fc::STYPE_DEAUTH);
}

#[test]
fn a_newer_command_preempts_the_attempt() {
    let mut hw = Fake::new(ApCfg::new(Sec::Psk));
    hw.abort_after_join = true;
    let f = run(&mut hw, &cfg_for(Sec::Psk)).0.unwrap_err();
    assert_eq!(f.kind, FailKind::Superseded);
    assert!(hw.sent_mgmt.is_empty());
}

// ── teardown ────────────────────────────────────────────────────────────────

#[test]
fn teardown_order() {
    let all = Prog { joined: true, sta: true, authed: true, assoc: true, port: true };
    assert_eq!(teardown_plan(&all, true), [Step::TxDeauth, Step::PortClose, Step::StaRemove, Step::JoinEnd]);
    assert_eq!(teardown_plan(&all, false), [Step::PortClose, Step::StaRemove, Step::JoinEnd]);
    assert_eq!(teardown_plan(&Prog::default(), true), []);
    assert_eq!(teardown_plan(&Prog { joined: true, ..Prog::default() }, true), [Step::JoinEnd]);
}

#[test]
fn leaving_a_connected_link_sends_deauth_closes_the_port_and_removes_the_station() {
    let mut hw = Fake::new(ApCfg::new(Sec::Sae));
    let (r, mut sess) = run(&mut hw, &cfg_for(Sec::Sae));
    r.unwrap();
    hw.trace.clear();
    teardown(&mut hw, &mut sess, true);
    assert_eq!(hw.trace, ["port_close", "sta_remove"]);
    let d = hw.sent_mgmt.last().unwrap();
    assert_eq!(wf::parse_deauth_reason(d), Some(3));
    assert!(!hw.port && sess.sup.is_none() && !sess.pmf_on && sess.prog == Prog::default());
    // A second teardown does nothing.
    hw.trace.clear();
    teardown(&mut hw, &mut sess, true);
    assert!(hw.trace.is_empty());
}

// ── connected: PMF receive policy, SA Query, rekey ──────────────────────────

fn connected(sec: Sec) -> (Fake, Session) {
    let mut hw = Fake::new(ApCfg::new(sec));
    let (r, sess) = run(&mut hw, &cfg_for(sec));
    r.unwrap();
    hw.sent_mgmt.clear();
    (hw, sess)
}

fn deauth_from_ap(dst: &[u8; 6]) -> Vec<u8> { mgmt(wf::fc::STYPE_DEAUTH, dst, &AP, &[3, 0]) }

fn is_sa_query(f: &[u8], resp: bool) -> Option<u16> {
    let st = wf::subtype(wf::frame_control(f)?);
    if st != wf::fc::STYPE_ACTION || f.get(24) != Some(&8) || f.get(25) != Some(&(resp as u8)) { return None; }
    Some(u16::from_le_bytes([f[26], f[27]]))
}

#[test]
fn without_pmf_any_deauth_from_the_ap_ends_the_link() {
    let (mut hw, mut sess) = connected(Sec::Psk);
    match on_mgmt(&mut hw, &mut sess, &deauth_from_ap(&STA), false) {
        Rx::Lost(f) => assert_eq!((f.kind, f.ieee_reason), (FailKind::DeauthByAp, 3)),
        o => panic!("{:?}", o),
    }
    // From someone else: not ours.
    let mut other = deauth_from_ap(&STA);
    other[16..22].copy_from_slice(&[9; 6]);
    assert!(matches!(on_mgmt(&mut hw, &mut sess, &other, false), Rx::Pass));
}

#[test]
fn pmf_ignores_an_unprotected_deauth_and_asks_with_sa_query() {
    let (mut hw, mut sess) = connected(Sec::Sae);
    assert!(matches!(on_mgmt(&mut hw, &mut sess, &deauth_from_ap(&STA), false), Rx::Handled));
    let t = is_sa_query(hw.sent_mgmt.last().expect("SA Query request"), false).unwrap();
    assert!(poll_link(&mut hw, &mut sess).is_none());
    // The AP answers (protected): the association stands.
    let resp = mgmt(wf::fc::STYPE_ACTION, &STA, &AP, &wc::sa_query_frame(true, t));
    assert!(matches!(on_mgmt(&mut hw, &mut sess, &resp, true), Rx::Handled));
    assert!(!sess.saq.active());
    for _ in 0..40 { hw.clock += 50; assert!(poll_link(&mut hw, &mut sess).is_none()); }
}

#[test]
fn pmf_silent_ap_after_a_forged_deauth_times_out_the_link() {
    let (mut hw, mut sess) = connected(Sec::PskPmf);
    on_mgmt(&mut hw, &mut sess, &deauth_from_ap(&STA), false);
    let first = hw.sent_mgmt.len();
    assert_eq!(first, 1);
    let mut lost = None;
    for _ in 0..40 {
        hw.clock += 50;
        if let Some(f) = poll_link(&mut hw, &mut sess) { lost = Some(f); break; }
    }
    let f = lost.expect("the query times out");
    assert_eq!(f.kind, FailKind::DeauthByAp);
    assert!(hw.sent_mgmt.len() > first, "the request is repeated");
}

#[test]
fn pmf_protected_unicast_deauth_ends_the_link() {
    let (mut hw, mut sess) = connected(Sec::Sae);
    assert!(matches!(on_mgmt(&mut hw, &mut sess, &deauth_from_ap(&STA), true), Rx::Lost(_)));
}

#[test]
fn pmf_group_deauth_needs_a_valid_bip_mic() {
    let (mut hw, mut sess) = connected(Sec::Sae);
    let bc = [0xffu8; 6];
    // No MMIE: forged, ignored, and no SA Query for group frames.
    assert!(matches!(on_mgmt(&mut hw, &mut sess, &deauth_from_ap(&bc), false), Rx::Handled));
    assert!(hw.sent_mgmt.is_empty());
    // With the right IGTK (id 4, 0x42..) and a fresh IPN: accepted. A replay: ignored.
    let mut f = deauth_from_ap(&bc);
    let fcv = u16::from_le_bytes([f[0], f[1]]);
    f.truncate(24);
    f.extend_from_slice(&wc::bip_protect(&[0x42; 16], 4, 10, fcv, &bc, &AP, &AP, &[3, 0]));
    let ok = on_mgmt(&mut hw, &mut sess, &f, false);
    assert!(matches!(ok, Rx::Lost(_)), "{:?}", ok);
    assert!(matches!(on_mgmt(&mut hw, &mut sess, &f, false), Rx::Handled), "replayed IPN");
    // The wrong key.
    let mut g = deauth_from_ap(&bc);
    g.truncate(24);
    g.extend_from_slice(&wc::bip_protect(&[0x43; 16], 4, 11, fcv, &bc, &AP, &AP, &[3, 0]));
    assert!(matches!(on_mgmt(&mut hw, &mut sess, &g, false), Rx::Handled));
}

#[test]
fn sa_query_request_from_the_ap_is_answered_only_when_protected() {
    let (mut hw, mut sess) = connected(Sec::Sae);
    let req = mgmt(wf::fc::STYPE_ACTION, &STA, &AP, &wc::sa_query_frame(false, 0x1234));
    assert!(matches!(on_mgmt(&mut hw, &mut sess, &req, false), Rx::Handled));
    assert!(hw.sent_mgmt.is_empty(), "an unprotected request is not answered");
    assert!(matches!(on_mgmt(&mut hw, &mut sess, &req, true), Rx::Handled));
    assert_eq!(is_sa_query(hw.sent_mgmt.last().unwrap(), true), Some(0x1234));
}

#[test]
fn other_action_frames_are_left_to_the_driver() {
    let (mut hw, mut sess) = connected(Sec::Psk);
    let ba = mgmt(wf::fc::STYPE_ACTION, &STA, &AP, &[3, 0, 1, 0]);
    assert!(matches!(on_mgmt(&mut hw, &mut sess, &ba, false), Rx::Pass));
}

#[test]
fn group_rekey_after_completion_installs_the_new_gtk() {
    let (mut hw, mut sess) = connected(Sec::Psk);
    let m = hw.group_msg1([0x55; 16]);
    hw.gtks.clear();
    assert!(on_eapol(&mut hw, &mut sess, &m).is_none());
    assert_eq!(hw.gtks, [(2u8, 16usize)]);
    assert!(sess.sup.is_some(), "the supplicant is kept for the next rekey");
}

#[test]
fn a_refused_group_key_leaves_the_link_and_is_installed_when_repeated() {
    let (mut hw, mut sess) = connected(Sec::Psk);
    hw.gtks.clear();
    hw.eapol_sent = 0;
    hw.gtk_refused = true;
    let m = hw.group_msg1([0x55; 16]);
    assert!(on_eapol(&mut hw, &mut sess, &m).is_none());
    assert!(hw.gtks.is_empty());
    assert_eq!(hw.eapol_sent, 0, "no answer, so that the AP repeats the message");
    hw.gtk_refused = false;
    for counter in 4..6 {
        let m = hw.group_msg1_at([0x55; 16], counter);
        assert!(on_eapol(&mut hw, &mut sess, &m).is_none());
    }
    assert_eq!(hw.gtks, [(2u8, 16usize)], "once");
    assert_eq!(hw.eapol_sent, 2);
}

#[test]
fn beacon_loss_threshold() {
    assert!(on_missed_beacons(10, 29).is_none());
    let f = on_missed_beacons(31, 30).unwrap();
    assert_eq!(f.kind, FailKind::BeaconLoss);
}

/// The AP starts a new 4-way handshake; what the station does with each message.
fn ptk_rekey(hw: &mut Fake, sess: &mut Session, an: [u8; 32]) -> Option<StaFail> {
    hw.air.an = an;
    hw.air.msg4_seen = false;
    hw.send_msg1();
    while let Some(HsRx::Eapol(m)) = hw.q_hs.pop_front() {
        if let Some(f) = on_eapol(hw, sess, &m) { return Some(f); }
    }
    None
}

#[test]
fn pairwise_rekey_replaces_the_key_and_keeps_the_link() {
    for sec in [Sec::Psk, Sec::PskPmf, Sec::Sae] {
        let (mut hw, mut sess) = connected(sec);
        for round in 1..4u8 {
            let old = hw.ptk;
            (hw.trace, hw.gtks) = (vec![], vec![]);
            sess.rx_mgmt_pn = 77;
            assert!(ptk_rekey(&mut hw, &mut sess, [round; 32]).is_none());
            assert!(hw.air.msg4_seen);
            assert_ne!(hw.ptk, old);
            assert_eq!(hw.ptk, hw.air.ptk.as_ref().map(|p| p.tk));
            assert_eq!(hw.trace, ["ptk"], "no group key again, the port stays as it is");
            assert_eq!(sess.rx_mgmt_pn, 0);
        }
    }
}

#[test]
fn a_failed_pairwise_rekey_ends_the_link() {
    let (mut hw, mut sess) = connected(Sec::Psk);
    hw.ptk_refused = true;
    assert!(ptk_rekey(&mut hw, &mut sess, [1; 32]).is_some());
}
