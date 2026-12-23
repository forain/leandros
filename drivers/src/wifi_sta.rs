//! Station-mode connection rules shared by the Wi-Fi drivers: scan-result security
//! checks, WPA3 / PMF decisions, Authentication (Open System and SAE), (Re)Association,
//! the WPA2 / WPA3 4-way and group handshake hand-off, protected-management-frame receive
//! policy (802.11w, SA Query), teardown order and the PSK-fallback rule.
//!
//! The hardware is behind [`StaHw`]: a driver supplies frame TX / RX, key install and the
//! firmware station state, and this file decides what to send and when. The rules are the
//! ones iwlwifi's `connect_steps` / `monitor_once` carry (iwlwifi itself is not moved over
//! yet, see orch/designs/mt7921.md lane `iwlsta`); the MT7921 driver is the first user.
//!
//! Pure: no kernel API, so a driver and the host tests (drivers/mt7921-tests) share the
//! source. Written from IEEE 802.11-2020 (12.4 SAE, 12.6 4-way, 12.7 keys, 11.13 SA Query)
//! and our own iwlwifi code; no GPL code.
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

use crate::iwl_sae::{self, SaeFail, SaeLink, SaeWait};
use crate::wifi_crypto as wc;
use crate::wifi_frame as wf;
use crate::wifi_sae as sae;

/// AKM suite selectors (00-0f-ac:n) and IEEE reason codes used here.
pub const AKM_PSK: u32 = 0x000f_ac02;
pub const AKM_SAE: u32 = 0x000f_ac08;
pub const REASON_LEAVING: u16 = 3;
pub const REASON_4WAY_TIMEOUT: u16 = 15;

// ── failures ────────────────────────────────────────────────────────────────

/// What kind of failure ended an attempt or a link (the driver maps it to its
/// `netctl_abi::reason` code; names follow that table).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FailKind {
    UnsupportedSecurity,
    AuthRejected,
    AssocRejected,
    Timeout,
    /// SAE confirm mismatch: wrong password.
    WrongKey,
    /// 4-way handshake failed; `msg2_sent` tells a silent AP from a refusing one
    /// (the driver feeds both to `wifi_mgr::handshake_failure`).
    Handshake,
    /// Preempted by a newer command.
    Superseded,
    DeauthByAp,
    BeaconLoss,
    FwError,
    Other,
}

#[derive(Clone, Debug)]
pub struct StaFail {
    pub kind: FailKind,
    /// 802.11 status code (auth / assoc response), 0 = none.
    pub ieee_status: u16,
    /// 802.11 reason code (deauth / disassoc), 0 = none.
    pub ieee_reason: u16,
    /// Handshake: our message 2 went out (the AP heard us).
    pub msg2_sent: bool,
    /// SAE ended with no valid response from the AP (the only SAE failure a transition-mode
    /// fallback to WPA2-PSK may act on).
    pub sae_silent: bool,
    /// The firmware asserted: the radio must be restarted.
    pub fw_assert: bool,
    pub msg: String,
}

impl StaFail {
    pub fn new(kind: FailKind, msg: impl Into<String>) -> StaFail {
        StaFail { kind, ieee_status: 0, ieee_reason: 0, msg2_sent: false, sae_silent: false, fw_assert: false, msg: msg.into() }
    }
    pub fn status(mut self, s: u16) -> StaFail { self.ieee_status = s; self }
    pub fn ieee_reason(mut self, r: u16) -> StaFail { self.ieee_reason = r; self }
    pub fn fw_assert(msg: impl Into<String>) -> StaFail {
        let mut f = StaFail::new(FailKind::FwError, msg);
        f.fw_assert = true;
        f
    }
    pub fn superseded() -> StaFail { StaFail::new(FailKind::Superseded, "preempted by a newer command") }
}

// ── the hardware seam ───────────────────────────────────────────────────────

/// What waiting on the handshake path produced.
pub enum HsRx {
    /// An EAPOL frame as Ethernet II (dst, src, ethertype 0x888e, PDU).
    Eapol(Vec<u8>),
    /// A management frame (802.11, no FCS) from the air while waiting.
    Mgmt(Vec<u8>),
    Timeout,
}

/// What the association established, for the firmware station state.
#[derive(Clone, Debug)]
pub struct AssocInfo {
    pub aid: u16,
    pub capability: u16,
    /// The (Re)Association Response information elements.
    pub resp_ies: Vec<u8>,
    pub resp_rates: Vec<u8>,
    /// Management frame protection negotiated.
    pub pmf: bool,
    pub secured: bool,
}

/// The radio / firmware side of a station connection.
pub trait StaHw {
    type Err: Into<StaFail>;
    fn mac(&self) -> [u8; 6];
    fn now_ms(&self) -> u64;
    /// A newer command is waiting (or the overall deadline passed): stop.
    fn aborted(&self) -> bool;
    fn random(&mut self, out: &mut [u8]);
    fn log(&self, msg: &str);
    /// Send a management frame on `channel`.
    fn tx_mgmt(&mut self, frame: &[u8], channel: u8) -> Result<(), Self::Err>;
    /// Wait for a management frame of `subtype` (`wf::fc::STYPE_*`) from `bssid`; a
    /// deauthentication / disassociation from it ends the wait as `Deauth`.
    fn wait_mgmt(&mut self, bssid: &[u8; 6], subtype: u16, timeout_ms: u64) -> Result<SaeWait, Self::Err>;
    /// Send one EAPOL frame (Ethernet II); false when it could not be queued.
    fn tx_eapol(&mut self, eth: &[u8]) -> Result<bool, Self::Err>;
    /// Wait for the next EAPOL frame or management frame of the handshake.
    fn wait_handshake(&mut self, timeout_ms: u64) -> Result<HsRx, Self::Err>;
    /// Get on the BSS channel and keep the radio there through auth / assoc / handshake
    /// (iwlwifi: PHY context + binding + session-protection time event; MT7921: ROC JOIN).
    fn join_begin(&mut self, bss: &wf::Bss) -> Result<(), Self::Err>;
    /// Release what `join_begin` took (after the port opens, or on failure).
    fn join_end(&mut self);
    /// Create the AP station in the firmware (state NONE).
    fn sta_add(&mut self, bss: &wf::Bss) -> Result<(), Self::Err>;
    /// The association succeeded: station state ASSOC, BSS info, QoS / HT / VHT / HE.
    fn sta_assoc(&mut self, bss: &wf::Bss, a: &AssocInfo) -> Result<(), Self::Err>;
    /// Remove the AP station (the firmware refuses it while still associated).
    fn sta_remove(&mut self);
    /// The pairwise key. On a running link it replaces the old one: take that from the
    /// receiver, deliver what arrived under it, restart the receive packet numbers, then let
    /// key and transmit packet number change together.
    fn install_ptk(&mut self, tk: [u8; 16]) -> Result<(), Self::Err>;
    /// CCMP-128 (16 bytes) or TKIP (`wc::TKIP_GTK_LEN` bytes, KDE layout) group key.
    fn install_gtk(&mut self, key_id: u8, key: &[u8], rsc: [u8; 8]) -> Result<(), Self::Err>;
    /// BIP-CMAC-128 IGTK; the host verifies group management frames itself, hardware that
    /// can take the key too may do so.
    fn install_igtk(&mut self, key_id: u16, key: [u8; 16], ipn: u64) -> Result<(), Self::Err>;
    /// Open (true) or close the controlled port: data flows only once it is open.
    fn set_port(&mut self, authorized: bool);
}

// ── the plan: what the BSS and our credentials allow ───────────────────────

/// What the caller wants.
#[derive(Clone, Debug, Default)]
pub struct StaCfg {
    /// WPA2-PSK: the PMK. Neither this nor `sae_pw`: an open network.
    pub pmk: Option<[u8; 32]>,
    /// WPA3-Personal: the password.
    pub sae_pw: Option<Vec<u8>>,
    /// WPA3 allowed: SAE, and PMF on a PSK network that demands it (`wifi.sae=0` turns it off).
    pub pmf_capable: bool,
    /// `wifi.sae_h2e=require`: refuse an AP without hash-to-element.
    pub h2e_require: bool,
    /// Legacy rates for the Association Request (BSS membership selectors already dropped).
    pub rates: Vec<u8>,
    /// Capability-dependent elements the driver adds (HT / VHT / HE capabilities, WMM
    /// information), already in transmit order.
    pub extra_ies: Vec<u8>,
}

/// The decisions taken from the BSS and the config before any frame is sent.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Plan {
    pub secured: bool,
    /// Management frame protection (802.11w) for this association.
    pub pmf: bool,
    /// SAE hash-to-element.
    pub h2e: bool,
    pub sae: bool,
    /// The AP's group cipher is TKIP (WPA / WPA2 mixed mode).
    pub group_tkip: bool,
}

/// Check the AP's RSN against what we offer and decide PMF / SAE mode.
pub fn plan(b: &wf::Bss, cfg: &StaCfg) -> Result<Plan, StaFail> {
    let unsup = |m: &str| StaFail::new(FailKind::UnsupportedSecurity, m);
    let ap_mfpr = b.rsn.as_ref().map_or(false, |r| r.caps & wc::RSN_CAP_MFPR != 0);
    let sae = cfg.sae_pw.is_some();
    let pmf = sae || (cfg.pmk.is_some() && ap_mfpr);
    let secured = cfg.pmk.is_some() || sae;
    if secured {
        match b.rsn.as_ref() {
            Some(r) => {
                if ap_mfpr && !cfg.pmf_capable {
                    return Err(unsup("the AP requires management frame protection (802.11w); WPA3 is off"));
                }
                if sae {
                    if !r.akm.contains(&AKM_SAE) { return Err(unsup("the AP offers no SAE (00-0f-ac:8) AKM")); }
                } else if !r.akm.contains(&AKM_PSK) {
                    return Err(unsup("the AP offers no plain PSK (00-0f-ac:2) AKM"));
                }
            }
            None => return Err(unsup("the AP has no RSN element (not WPA2)")),
        }
    }
    let h2e = sae && wf::rsnx_h2e(&b.ies);
    if sae && !h2e && cfg.h2e_require {
        return Err(unsup("the AP does not offer SAE hash-to-element (wifi.sae_h2e=require)"));
    }
    let group_tkip = b.rsn.as_ref().map_or(false, |r| r.group == wf::SUITE_TKIP);
    Ok(Plan { secured, pmf, h2e, sae, group_tkip })
}

/// The RSN element of our Association Request.
pub fn own_rsn(plan: &Plan, pmkid: Option<&[u8; 16]>) -> Vec<u8> {
    let group = if plan.group_tkip { wf::SUITE_TKIP } else { 0x000f_ac04 };
    if let Some(p) = pmkid {
        wc::rsn_ie_build(group, 8, wc::RSN_CAP_MFPC | wc::RSN_CAP_MFPR, Some(p))
    } else if plan.pmf {
        wc::rsn_ie_build(group, 2, wc::RSN_CAP_MFPC | wc::RSN_CAP_MFPR, None)
    } else {
        wc::rsn_ie_psk(group).to_vec()
    }
}

/// WPA3 transition mode: may a failed SAE attempt be retried as WPA2-PSK? Only when the AP
/// never answered (`sae_silent`: no valid commit through all retries) and has not told us
/// (Transition Disable KDE of an earlier association) to stop falling back.
pub fn psk_fallback_ok(f: &StaFail, td_bits: u8) -> bool {
    f.sae_silent && td_bits & wc::TD_WPA3_PERSONAL == 0
}

// ── session state ───────────────────────────────────────────────────────────

/// What an attempt did to the firmware (what a teardown must undo).
#[derive(Default, Clone, Copy, Debug, PartialEq, Eq)]
pub struct Prog {
    pub joined: bool,
    pub sta: bool,
    /// 802.11 authenticated (a deauthentication is due when leaving).
    pub authed: bool,
    pub assoc: bool,
    pub port: bool,
}

/// One teardown step.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Step { TxDeauth, PortClose, StaRemove, JoinEnd }

/// Teardown order: tell the AP, close the port, remove the station (after it left the
/// associated state), release the channel. Nothing for what never happened.
pub fn teardown_plan(p: &Prog, send_deauth: bool) -> Vec<Step> {
    let mut v = Vec::new();
    if p.authed && send_deauth { v.push(Step::TxDeauth); }
    if p.port { v.push(Step::PortClose); }
    if p.sta { v.push(Step::StaRemove); }
    if p.joined { v.push(Step::JoinEnd); }
    v
}

/// Progress callback values (the driver maps them to `wifi_state`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Phase { Associating, Handshake }

/// The group management key and its replay counter (BIP check on the host).
#[derive(Clone, Copy)]
pub struct IgtkState { pub key: [u8; 16], pub id: u16, pub ipn: u64 }

/// Everything the rules remember about one association.
pub struct Session {
    pub bssid: [u8; 6],
    pub own: [u8; 6],
    pub channel: u8,
    pub plan: Option<Plan>,
    pub prog: Prog,
    /// PMF active (set when the handshake completed).
    pub pmf_on: bool,
    /// Two slots (key ids 4, 5): a rekey installs the new id next to the old.
    pub igtk: [Option<IgtkState>; 2],
    /// Highest PN accepted on the pairwise key for protected management frames.
    pub rx_mgmt_pn: u64,
    pub saq: wc::SaQuery,
    /// Transition Disable bitmap of message 3.
    pub td_bits: u8,
    /// The completed supplicant, kept for rekeys.
    pub sup: Option<wc::Supplicant>,
    /// Unprotected / forged deauthentications ignored so far.
    pub pmf_dropped: u32,
}

impl Session {
    pub fn new(own: [u8; 6]) -> Session {
        Session {
            bssid: [0; 6], own, channel: 0, plan: None, prog: Prog::default(), pmf_on: false, igtk: [None, None],
            rx_mgmt_pn: 0, saq: wc::SaQuery::new(), td_bits: 0, sup: None, pmf_dropped: 0,
        }
    }
    fn reset_for(&mut self, b: &wf::Bss) {
        *self = Session::new(self.own);
        self.bssid = b.bssid;
        self.channel = b.channel;
    }
}

// ── connect ─────────────────────────────────────────────────────────────────

struct SaeAdapter<'a, H: StaHw> { hw: &'a mut H, bssid: [u8; 6] }
impl<'a, H: StaHw> SaeLink<StaFail> for SaeAdapter<'a, H> {
    fn tx(&mut self, frame: &[u8], channel: u8) -> Result<(), StaFail> { self.hw.tx_mgmt(frame, channel).map_err(Into::into) }
    fn wait(&mut self, t: u64) -> Result<SaeWait, StaFail> { self.hw.wait_mgmt(&self.bssid, wf::fc::STYPE_AUTH, t).map_err(Into::into) }
    fn now_ms(&self) -> u64 { self.hw.now_ms() }
    fn aborted(&self) -> bool { self.hw.aborted() }
    fn log(&self, msg: &str) { self.hw.log(msg) }
}

fn sae_to_fail(e: SaeFail<StaFail>) -> StaFail {
    match e {
        SaeFail::Superseded => StaFail::superseded(),
        SaeFail::Rejected(m, s) => StaFail::new(FailKind::AuthRejected, m).status(s),
        SaeFail::Deauthed(r) => StaFail::new(FailKind::AuthRejected, format!("deauthenticated during SAE (reason {})", r)).status(1).ieee_reason(r),
        SaeFail::WrongKey => StaFail::new(FailKind::WrongKey, "SAE confirm mismatch: wrong password").status(1),
        SaeFail::Timeout { msg, silent } => { let mut f = StaFail::new(FailKind::Timeout, msg); f.sae_silent = silent; f }
        SaeFail::Link(e) => e,
    }
}

/// Authenticate, associate and (with a PMK or password) run the handshake. On `Err` the
/// caller runs [`teardown`] (what was done is in `sess.prog`). `step` reports progress.
pub fn connect<H: StaHw>(hw: &mut H, b: &wf::Bss, cfg: &StaCfg, step: &mut dyn FnMut(Phase), sess: &mut Session) -> Result<(), StaFail> {
    let own = hw.mac();
    sess.own = own;
    sess.reset_for(b);
    let bssid = b.bssid;
    let ch = b.channel;
    let band_24 = ch <= 14;
    let plan = plan(b, cfg)?;
    sess.plan = Some(plan.clone());

    // SAE: the password element and our commit are CPU work; before the channel window.
    let mut sae_st = match cfg.sae_pw.as_deref() {
        Some(pw) => {
            let t0 = hw.now_ms();
            let mut rng = |x: &mut [u8]| hw.random(x);
            let pwe = if plan.h2e {
                sae::pt_h2e(&b.ssid, pw, None).and_then(|mut pt| { let r = sae::pwe_from_pt(&pt, &own, &bssid); pt.wipe(); r })
            } else {
                sae::pwe_hunt_and_peck(pw, &own, &bssid, None, &mut rng)
            };
            let mut pwe = pwe.map_err(|_| StaFail::new(FailKind::AuthRejected, "SAE: no password element"))?;
            let st = sae::Sae::new(pwe, &mut rng);
            pwe.wipe();
            let st = st.map_err(|_| StaFail::new(FailKind::AuthRejected, "SAE: commit generation failed"))?;
            let t1 = hw.now_ms();
            hw.log(&format!("SAE: password element ({}) and commit in {} ms", if plan.h2e { "hash-to-element" } else { "hunt-and-peck" }, t1 - t0));
            Some(st)
        }
        None => None,
    };

    // Channel, then the AP station (state NONE).
    hw.join_begin(b).map_err(Into::into)?;
    sess.prog.joined = true;
    hw.sta_add(b).map_err(Into::into)?;
    sess.prog.sta = true;
    if hw.aborted() { return Err(StaFail::superseded()); }

    // Authentication: SAE (WPA3) or Open System.
    let mut sae_keys: Option<(sae::Secret32, [u8; 16])> = None;
    if let Some(st) = sae_st.as_mut() {
        let t0 = hw.now_ms();
        let mut link = SaeAdapter { hw: &mut *hw, bssid };
        sae_keys = Some(iwl_sae::sae_auth(&mut link, st, &bssid, ch, &own, plan.h2e).map_err(sae_to_fail)?);
        hw.log("authenticated (SAE)");
        hw.log(&format!("SAE with the AP complete in {} ms (AKM 8)", hw.now_ms() - t0));
        sess.prog.authed = true;
    } else {
        let mut authed = false;
        for attempt in 1..=3 {
            hw.tx_mgmt(&wf::build_auth_open(&bssid, &own), ch).map_err(Into::into)?;
            match hw.wait_mgmt(&bssid, wf::fc::STYPE_AUTH, 400).map_err(Into::into)? {
                SaeWait::Frame(f) => match wf::parse_auth(&f) {
                    Some(a) if a.seq == 2 && a.status == 0 => { authed = true; break; }
                    Some(a) => return Err(StaFail::new(FailKind::AuthRejected, format!("authentication refused: status {}, alg {} seq {}", a.status, a.alg, a.seq)).status(a.status)),
                    None => {}
                },
                SaeWait::Timeout => hw.log(&format!("no authentication response (attempt {})", attempt)),
                SaeWait::Deauth(r) => return Err(StaFail::new(FailKind::AuthRejected, format!("deauthenticated during authentication (reason {})", r)).ieee_reason(r)),
            }
            if hw.aborted() { return Err(StaFail::superseded()); }
        }
        if !authed { return Err(StaFail::new(FailKind::Timeout, "authentication timed out")); }
        sess.prog.authed = true;
        hw.log("authenticated (Open System)");
    }
    step(Phase::Associating);
    if hw.aborted() { return Err(StaFail::superseded()); }

    // Association.
    let rsn = own_rsn(&plan, sae_keys.as_ref().map(|k| &k.1));
    if plan.group_tkip && plan.secured { hw.log("WPA/WPA2 mixed mode: pairwise CCMP, group TKIP (receive only)"); }
    let mut extra = cfg.extra_ies.clone();
    // RSN Extension element: we do SAE hash-to-element (bit 5).
    if plan.h2e { extra.extend_from_slice(&[244, 1, 0x20]); }
    let cap = 0x0001 | if plan.secured { 0x0010 } else { 0 } | if band_24 { b.capability & 0x0420 } else { 0 };
    let req = wf::build_assoc_req(&bssid, &own, cap, 10, &b.ssid, &cfg.rates, if plan.secured { Some(&rsn[..]) } else { None },
                                  if extra.is_empty() { None } else { Some(&extra[..]) });
    let mut resp = None;
    for attempt in 1..=3 {
        hw.tx_mgmt(&req, ch).map_err(Into::into)?;
        match hw.wait_mgmt(&bssid, wf::fc::STYPE_ASSOC_RESP, 500).map_err(Into::into)? {
            SaeWait::Frame(f) => { resp = wf::parse_assoc_resp(&f); if resp.is_some() { break; } }
            SaeWait::Timeout => hw.log(&format!("no association response (attempt {})", attempt)),
            SaeWait::Deauth(r) => return Err(StaFail::new(FailKind::AssocRejected, format!("deauthenticated during association (reason {})", r)).ieee_reason(r)),
        }
        if hw.aborted() { return Err(StaFail::superseded()); }
    }
    let resp = resp.ok_or_else(|| StaFail::new(FailKind::Timeout, "association timed out"))?;
    if resp.status != 0 {
        return Err(StaFail::new(FailKind::AssocRejected, format!("association refused: status {}", resp.status)).status(resp.status));
    }
    let info = AssocInfo { aid: resp.aid & 0x3fff, capability: resp.capability, resp_ies: resp.ies.clone(), resp_rates: resp.rates.clone(),
                           pmf: plan.pmf, secured: plan.secured };
    hw.sta_assoc(b, &info).map_err(Into::into)?;
    sess.prog.assoc = true;

    let pmk = match (cfg.pmk.as_ref(), sae_keys.as_ref()) {
        (Some(p), _) => *p,
        (None, Some((p, _))) => p.0,
        (None, None) => {
            hw.log("open network: no handshake");
            hw.set_port(true);
            sess.prog.port = true;
            hw.join_end();
            sess.prog.joined = false;
            return Ok(());
        }
    };

    // The 4-way handshake.
    step(Phase::Handshake);
    let mut snonce = [0u8; 32];
    hw.random(&mut snonce);
    let mut sup = wc::Supplicant::new(pmk, own, bssid, rsn.clone(), snonce);
    sup.set_group_tkip(plan.group_tkip);
    if sae_keys.is_some() { sup.set_akm(8); }
    // Message 3's RSNE / RSNXE must be the AP's beacon / probe response ones (12.7.6.4);
    // our RSNXE (H2E) is repeated in message 2.
    let rsnes = wc::find_all_elements(&b.ies, 48);
    if !rsnes.is_empty() {
        sup.set_ap_ies_multi(rsnes, wc::find_element(&b.ies, 244).map(|x| x.to_vec()),
                             if plan.h2e { Some(alloc::vec![244, 1, 0x20]) } else { None });
    }
    let t1 = hw.now_ms();
    let mut sent = 0u32;
    while !sup.is_complete() {
        if hw.aborted() { return Err(StaFail::superseded()); }
        let left = 6000u64.saturating_sub(hw.now_ms() - t1);
        if left == 0 {
            hw.log(&format!("4-way handshake timed out after {} message(s) to the AP", sent));
            return Err(handshake_fail(sent > 0, None));
        }
        match hw.wait_handshake(left.min(100)).map_err(Into::into)? {
            HsRx::Timeout => continue,
            HsRx::Eapol(eth) => handle_eapol(hw, sess, &mut sup, &eth, &mut sent)?,
            HsRx::Mgmt(f) => {
                let st = wf::subtype(wf::frame_control(&f).unwrap_or(0));
                if (st == wf::fc::STYPE_DEAUTH || st == wf::fc::STYPE_DISASSOC) && wf::addr3(&f) == Some(bssid) {
                    let r = wf::parse_deauth_reason(&f).unwrap_or(0);
                    hw.log(&format!("AP ended the association during the handshake (reason {}){}", r,
                                    if r == REASON_4WAY_TIMEOUT { ": 4-way handshake timeout, likely a wrong passphrase" } else { "" }));
                    sess.prog.authed = false;
                    return Err(handshake_fail(sent > 0, Some(r)));
                }
            }
        }
    }
    hw.log("4-way handshake complete; keys installed");
    if plan.pmf {
        sess.pmf_on = true;
        hw.log(&format!("management frame protection on (PMF, BIP-CMAC-128 IGTK {}); AKM {}",
                        if sess.igtk.iter().any(|g| g.is_some()) { "installed" } else { "missing" },
                        if sae_keys.is_some() { "8 (SAE)" } else { "2 (PSK)" }));
    }
    sess.sup = Some(sup);
    hw.set_port(true);
    sess.prog.port = true;
    hw.join_end();
    sess.prog.joined = false;
    Ok(())
}

/// A failed handshake: no message 2 sent = the AP never started it; a deauthentication
/// with reason 15 (4-way timeout) or 14 (MIC failure) after message 2 = likely a wrong
/// passphrase. The driver turns this into its `wifi_mgr::handshake_failure` verdict.
pub fn handshake_fail(msg2_sent: bool, deauth_reason: Option<u16>) -> StaFail {
    let mut f = StaFail::new(FailKind::Handshake, match deauth_reason {
        Some(r) => format!("4-way handshake ended by the AP (reason {})", r),
        None => String::from("4-way handshake timed out"),
    });
    f.msg2_sent = msg2_sent;
    if let Some(r) = deauth_reason { f.ieee_reason = r; }
    f
}

/// Feed one EAPOL frame (Ethernet II) to the supplicant and act on what it asks for.
/// `sent` counts the EAPOL-Key frames transmitted.
fn handle_eapol<H: StaHw>(hw: &mut H, sess: &mut Session, sup: &mut wc::Supplicant, eth: &[u8], sent: &mut u32) -> Result<(), StaFail> {
    if eth.len() < 14 { return Ok(()); }
    let src = &eth[0..6];
    if sup.needs_snonce() {
        let mut n = [0u8; 32];
        hw.random(&mut n);
        sup.set_snonce(n);
    }
    // A refused group key does not keep the message's other keys out, but the AP gets no answer
    // and repeats the message.
    let mut refused: Option<StaFail> = None;
    for ev in sup.on_eapol(&eth[14..]) {
        use wc::HsEvent;
        match ev {
            HsEvent::Send(_) if refused.is_some() => {}
            HsEvent::Send(pdu) => {
                let mut f = Vec::with_capacity(14 + pdu.len());
                f.extend_from_slice(&eth[6..12]); // to the AP
                f.extend_from_slice(src);         // from us
                f.extend_from_slice(&wc::ETHERTYPE_EAPOL.to_be_bytes());
                f.extend_from_slice(&pdu);
                if hw.tx_eapol(&f).map_err(Into::into)? { *sent += 1; } else { hw.log("EAPOL transmit failed"); }
            }
            HsEvent::InstallPtk(tk) => { hw.install_ptk(tk).map_err(Into::into)?; sess.rx_mgmt_pn = 0; hw.log("pairwise key (CCMP) installed"); }
            HsEvent::InstallGtk { key_id, key, rsc } => {
                if key.len() != 16 && key.len() != wc::TKIP_GTK_LEN { return Err(StaFail::new(FailKind::Other, "group key is neither CCMP-128 nor TKIP")); }
                match hw.install_gtk(key_id, &key, rsc) {
                    Ok(()) => hw.log(&format!("group key {} installed", key_id)),
                    Err(e) => { sup.group_key_refused(key_id); refused = Some(e.into()); }
                }
            }
            HsEvent::InstallIgtk { key_id, key, ipn } => {
                let mut b = [0u8; 8];
                b[..6].copy_from_slice(&ipn);
                let ipn = u64::from_le_bytes(b);
                // Slot by key id (4, 5): the previous IGTK stays valid until its frames stop.
                sess.igtk[(key_id & 1) as usize] = Some(IgtkState { key, id: key_id, ipn });
                match hw.install_igtk(key_id, key, ipn) {
                    Ok(()) => hw.log(&format!("IGTK {} (BIP-CMAC-128) received", key_id)),
                    Err(e) => { sup.group_key_refused(key_id as u8); refused = Some(e.into()); }
                }
            }
            HsEvent::Complete => {}
            HsEvent::TransitionDisable(bits) => {
                sess.td_bits = bits;
                hw.log(&format!("Transition Disable KDE from the AP (bitmap {:#04x})", bits));
            }
            HsEvent::Downgrade(why) => return Err(StaFail::new(FailKind::Other, why)),
            HsEvent::Error(e) => hw.log(&format!("EAPOL: {}", e)),
        }
    }
    refused.map_or(Ok(()), Err)
}

// ── connected: rekeys, PMF receive policy, SA Query ────────────────────

/// An EAPOL frame after completion: a rekey. A failed group rekey is logged and the link
/// stays; after a failed pairwise rekey the two sides have different keys: the link is over.
pub fn on_eapol<H: StaHw>(hw: &mut H, sess: &mut Session, eth: &[u8]) -> Option<StaFail> {
    let mut sup = sess.sup.take()?;
    let mut n = 0;
    let r = handle_eapol(hw, sess, &mut sup, eth, &mut n);
    sess.sup = Some(sup);
    let e = r.err()?;
    let pairwise = eth.get(14..).and_then(wc::parse_eapol_key).is_some_and(|k| k.key_info & wc::key_info::TYPE_PAIRWISE != 0);
    hw.log(&format!("{} rekey failed: {}", if pairwise { "pairwise" } else { "group" }, e.msg));
    pairwise.then_some(e)
}

/// A group-addressed management frame under PMF: its BIP MMIE must verify against an IGTK.
pub fn group_accepts(sess: &mut Session, f: &[u8]) -> bool {
    // The MMIE (last 18 octets) names the IGTK; the slot with that id verifies.
    let kid = f.len().checked_sub(18).and_then(|m| f.get(m + 2..m + 4)).map(|b| u16::from_le_bytes([b[0], b[1]]));
    match sess.igtk.iter_mut().flatten().find(|s| Some(s.id) == kid) {
        Some(g) => wc::pmf_group_ok(f, &g.key, g.id, &mut g.ipn),
        None => false,
    }
}

/// What a received management frame did.
#[derive(Debug)]
pub enum Rx {
    /// Not ours to act on (or ignored); the driver may handle it (Block Ack, ...).
    Pass,
    /// Dealt with (SA Query answered or ignored, forged deauth dropped).
    Handled,
    /// The link is gone.
    Lost(StaFail),
}

/// A management frame from the air while connected. `verified`: the hardware decrypted
/// and MIC-checked it (a protected unicast frame). With PMF a deauthentication /
/// disassociation counts only when protected: unicast ones arrive decrypted, group
/// ones carry a BIP MMIE; forged ones are ignored and raise an SA Query (11.13).
pub fn on_mgmt<H: StaHw>(hw: &mut H, sess: &mut Session, f: &[u8], verified: bool) -> Rx {
    let bssid = sess.bssid;
    let st = wf::subtype(wf::frame_control(f).unwrap_or(0));
    let from_ap = wf::addr3(f) == Some(bssid) && wf::addr2(f) == Some(bssid);
    if (st == wf::fc::STYPE_DEAUTH || st == wf::fc::STYPE_DISASSOC) && from_ap {
        let group = wf::addr1(f).map_or(false, |a| a[0] & 1 != 0);
        let accept = !sess.pmf_on || (if group { group_accepts(sess, f) } else { verified });
        if accept {
            let r = wf::parse_deauth_reason(f).unwrap_or(0);
            return Rx::Lost(StaFail::new(FailKind::DeauthByAp, format!("{} by the AP (reason {})",
                if st == wf::fc::STYPE_DEAUTH { "deauthenticated" } else { "disassociated" }, r)).ieee_reason(r));
        }
        sess.pmf_dropped += 1;
        if sess.pmf_dropped <= 5 { hw.log(&format!("PMF: ignoring an unprotected or forged deauthentication / disassociation ({} so far)", sess.pmf_dropped)); }
        if !group {
            let mut r = [0u8; 2];
            hw.random(&mut r);
            if let wc::SaqAction::Send(t) = sess.saq.on_unprotected(hw.now_ms(), u16::from_le_bytes(r)) {
                hw.log(&format!("PMF: unprotected deauthentication; SA Query (transaction {:#06x})", t));
                let _ = hw.tx_mgmt(&wf::build_sa_query(&bssid, &sess.own, false, t), sess.channel);
            }
        }
        return Rx::Handled;
    }
    if st == wf::fc::STYPE_ACTION && wf::addr3(f) == Some(bssid) {
        if sess.pmf_on && verified {
            if let Some(t) = f.get(24..).and_then(wc::parse_sa_query_response_body) {
                if sess.saq.on_response(hw.now_ms(), t) { hw.log(&format!("SA Query answered by the AP (transaction {:#06x}); the association stands", t)); }
                return Rx::Handled;
            }
        }
        if let Some(t) = wf::parse_sa_query_request(f) {
            // Prove we are still here (PMF frames arrive only protected).
            if sess.pmf_on && verified {
                hw.log(&format!("SA Query request from the AP (transaction {:#06x}); answering", t));
                let _ = hw.tx_mgmt(&wf::build_sa_query(&bssid, &sess.own, true, t), sess.channel);
            }
            return Rx::Handled;
        }
    }
    Rx::Pass
}

/// Periodic link work: the SA Query retries and its timeout (no answer = the AP did
/// drop us). Call it at least every 100 ms while connected.
pub fn poll_link<H: StaHw>(hw: &mut H, sess: &mut Session) -> Option<StaFail> {
    if !sess.pmf_on { return None; }
    let mut r = [0u8; 2];
    hw.random(&mut r);
    match sess.saq.poll(hw.now_ms(), u16::from_le_bytes(r)) {
        wc::SaqAction::Send(t) => { let _ = hw.tx_mgmt(&wf::build_sa_query(&sess.bssid, &sess.own, false, t), sess.channel); None }
        wc::SaqAction::Timeout => Some(StaFail::new(FailKind::DeauthByAp, "no SA Query response after an unprotected deauthentication / disassociation")),
        wc::SaqAction::None => None,
    }
}

/// The firmware reported missed beacons: `since_rx` frames since the last one heard.
pub fn on_missed_beacons(consecutive: u32, since_rx: u32) -> Option<StaFail> {
    if since_rx >= 30 {
        Some(StaFail::new(FailKind::BeaconLoss, format!("{} beacons missed ({} since the last frame)", consecutive, since_rx)))
    } else {
        None
    }
}

// ── teardown ────────────────────────────────────────────────────────────────

/// Undo what `connect` did, in [`teardown_plan`] order; resets the progress. `send_deauth`:
/// tell the AP (not when it deauthenticated us).
pub fn teardown<H: StaHw>(hw: &mut H, sess: &mut Session, send_deauth: bool) {
    for s in teardown_plan(&sess.prog, send_deauth) {
        match s {
            Step::TxDeauth => { let _ = hw.tx_mgmt(&wf::build_deauth(&sess.bssid, &sess.own, REASON_LEAVING), sess.channel); }
            Step::PortClose => hw.set_port(false),
            Step::StaRemove => hw.sta_remove(),
            Step::JoinEnd => hw.join_end(),
        }
    }
    sess.prog = Prog::default();
    sess.pmf_on = false;
    sess.igtk = [None, None];
    sess.sup = None;
}
