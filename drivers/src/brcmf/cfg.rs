//! FullMAC control: the init sequence, escan, WPA2-PSK join through the
//! firmware supplicant, link tracking, disconnect and reconnect. Written
//! only against the frozen [`Fwil`] / [`RxSink`] seam, so it runs the same
//! over the real BCDC/SDPCM stack and over the host tests' mock.
//!
//! The firmware does the MLME. The 4-way handshake runs in the firmware
//! ("sup_wpa" 1, when the firmware has `idsup`) or on the host
//! ([`crate::wifi_crypto::Supplicant`] over EAPOL data frames, keys installed
//! with "wsec_key"); see [`JoinOpts`]. The host configures security, asks to
//! join, and follows the events:
//!
//! * join done = `LINK` with the link flag, plus (keyed networks) `PSK_SUP`
//!   with status FWSUP_COMPLETED;
//! * join failed = `SET_SSID` with a non-success status, a `PSK_SUP` failure,
//!   or a deauth/disassoc/link-down before both of the above;
//! * link lost = `DEAUTH(_IND)`, `DISASSOC(_IND)` or `LINK` without the flag.
//!
//! Every wait is bounded by the caller's timeout and services the bus
//! through [`Fwil::poll`]; nothing here can hang.

use alloc::collections::VecDeque;
use alloc::vec::Vec;

use super::event::{self, ev, status, EventMask};
use super::fwil::{FwError, Fwil, RxSink};

/// WLC ioctl numbers (`BRCMF_C_*`).
pub mod cmd {
    pub const UP: u32 = 2;
    pub const DOWN: u32 = 3;
    pub const GET_RATE: u32 = 12;
    pub const SET_INFRA: u32 = 20;
    pub const SET_AUTH: u32 = 22;
    pub const GET_BSSID: u32 = 23;
    pub const SET_SSID: u32 = 26;
    pub const SET_PASSIVE_SCAN: u32 = 49;
    pub const DISASSOC: u32 = 52;
    /// The two GET numbers are not in Linux' driver, which only sets these.
    pub const GET_ROAM_TRIGGER: u32 = 54;
    pub const SET_ROAM_TRIGGER: u32 = 55;
    pub const GET_ROAM_DELTA: u32 = 56;
    pub const SET_ROAM_DELTA: u32 = 57;
    pub const GET_BCNPRD: u32 = 75;
    pub const GET_DTIMPRD: u32 = 77;
    pub const GET_PM: u32 = 85;
    pub const SET_PM: u32 = 86;
    pub const SET_SCB_AUTHORIZE: u32 = 121;
    pub const GET_RSSI: u32 = 127;
    pub const GET_PKTCNTS: u32 = 137;
    pub const SET_WSEC: u32 = 134;
    pub const SET_WPA_AUTH: u32 = 165;
    pub const SET_WSEC_PMK: u32 = 268;
}

pub const WSEC_NONE: u32 = 0;
pub const WSEC_AES: u32 = 0x4;
pub const WPA_AUTH_DISABLED: u32 = 0;
pub const WPA2_AUTH_PSK: u32 = 0x80;
/// `WPA3_AUTH_SAE_PSK` (AKM 8), Linux brcmfmac.
pub const WPA3_AUTH_SAE_PSK: u32 = 0x40000;
/// `WLC_SET_AUTH` value for SAE (Linux `WL_AUTH_SAE`... brcmf_set_auth_type).
pub const AUTH_SAE: u32 = 3;
/// `brcmf_auth_req_status_le.flags` (Linux BRCMF_EXTAUTH_*).
pub const EXTAUTH_START: u16 = 1;
pub const EXTAUTH_ABORT: u16 = 2;
pub const EXTAUTH_FAIL: u16 = 3;
pub const EXTAUTH_SUCCESS: u16 = 4;
/// AKM 6 (PSK-SHA256), Linux brcmfmac `WPA2_AUTH_PSK_SHA256`.
pub const WPA2_AUTH_PSK_SHA256: u32 = 0x8000;
pub const WSEC_TKIP: u32 = 0x2;
/// `brcmf_wsec_pmk_le.flags`: the key is an ASCII passphrase (the firmware
/// runs PBKDF2 itself).
pub const WSEC_PASSPHRASE: u16 = 1;
pub const PMK_STRUCT_LEN: usize = 70;
/// `brcmf_wsec_key_le` (164 bytes) and its constants.
pub const WSEC_KEY_LEN: usize = 164;
pub const CRYPTO_ALGO_TKIP: u32 = 2;
pub const CRYPTO_ALGO_AES_CCM: u32 = 4;
pub const BRCMF_PRIMARY_KEY: u32 = 1 << 1;
const ETH_P_PAE: [u8; 2] = [0x88, 0x8e];

/// The netctl ifindex wifi0 was registered under (0 before attach). Only for
/// the handshake log line: the EAPOL frames never pass through the IP stack
/// or any netif queue, they go straight to the firmware (BDC ifidx 0) with the
/// firmware's own MAC as source, so a second NIC cannot reroute them.
pub static NETCTL_IFINDEX: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
pub const ESCAN_REQ_VERSION: u32 = 1;
pub const ESCAN_ACTION_START: u16 = 1;
pub const ESCAN_ACTION_ABORT: u16 = 3;
pub const BSS_INFO_MIN: usize = 128;
/// 802.11 reason "leaving" for our own disassociation.
pub const REASON_LEAVING: u32 = 3;
/// What Linux' `brcmf_dongle_roam` sets: beacon timeout in seconds with the firmware's roaming on
/// and off, the RSSI below which it looks for another AP, by how many dB that one must be better,
/// and "all bands".
const BCN_TIMEOUT_ROAM_ON: u32 = 2;
const BCN_TIMEOUT_ROAM_OFF: u32 = 4;
const ROAM_TRIGGER_DBM: i32 = -75;
const ROAM_DELTA_DB: u32 = 20;
const BAND_ALL: u32 = 3;
/// `brcmf_sta_info_le.flags`: the packet counters are valid.
const STA_SCBSTATS: u32 = 0x4000;
/// Arrival times kept of router advertisements.
pub const RA_TIMES: usize = 16;
/// Received data frames held before the net server takes them.
pub const RX_QUEUE_MAX: usize = 256;

/// What the driver needs from its environment (kernel or test).
#[derive(Clone, Copy)]
pub struct Env {
    pub now_ms: fn() -> u64,
    pub sleep_ms: fn(u64),
    /// One line, no `[brcmf]` prefix, no newline. Never given secrets.
    pub log: fn(&str),
    /// Fill with random bytes (the host supplicant's SNonce).
    pub random: fn(&mut [u8]),
}

fn fmt_mac6(m: &[u8; 6]) -> alloc::string::String {
    alloc::format!("{:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}", m[0], m[1], m[2], m[3], m[4], m[5])
}

fn le16(b: &[u8], o: usize) -> u16 { u16::from_le_bytes([b[o], b[o + 1]]) }
fn le32(b: &[u8], o: usize) -> u32 { u32::from_le_bytes([b[o], b[o + 1], b[o + 2], b[o + 3]]) }

// ── scan results ───────────────────────────────────────────────────────────

/// One BSS from an `ESCAN_RESULT` (`brcmf_bss_info_le`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BssEntry {
    pub bssid: [u8; 6],
    pub ssid: Vec<u8>,
    pub channel: u8,
    pub chanspec: u16,
    pub rssi: i8,
    pub capability: u16,
    pub beacon_period: u16,
    pub ies: Vec<u8>,
}

impl BssEntry {
    /// The BSS as a beacon MPDU (header + fixed fields + IEs), so the shared
    /// 802.11 parser (`wifi_frame::parse_beacon`) reads its RSN, rates, HT.
    pub fn beacon_frame(&self) -> Vec<u8> {
        let mut f = Vec::with_capacity(36 + self.ies.len());
        f.extend_from_slice(&[0x80, 0x00, 0, 0]);
        f.extend_from_slice(&[0xff; 6]);
        f.extend_from_slice(&self.bssid);
        f.extend_from_slice(&self.bssid);
        f.extend_from_slice(&[0, 0]);
        f.extend_from_slice(&[0; 8]);
        f.extend_from_slice(&self.beacon_period.to_le_bytes());
        f.extend_from_slice(&self.capability.to_le_bytes());
        f.extend_from_slice(&self.ies);
        f
    }

    /// Encode as `brcmf_bss_info_le` (tests and mocks).
    pub fn to_bss_info(&self) -> Vec<u8> {
        let mut b = alloc::vec![0u8; BSS_INFO_MIN];
        let len = BSS_INFO_MIN + self.ies.len();
        b[0..4].copy_from_slice(&109u32.to_le_bytes());
        b[4..8].copy_from_slice(&(len as u32).to_le_bytes());
        b[8..14].copy_from_slice(&self.bssid);
        b[14..16].copy_from_slice(&self.beacon_period.to_le_bytes());
        b[16..18].copy_from_slice(&self.capability.to_le_bytes());
        let sl = self.ssid.len().min(32);
        b[18] = sl as u8;
        b[19..19 + sl].copy_from_slice(&self.ssid[..sl]);
        b[72..74].copy_from_slice(&self.chanspec.to_le_bytes());
        b[78..80].copy_from_slice(&(self.rssi as i16).to_le_bytes());
        b[88] = self.channel;
        b[116..118].copy_from_slice(&(BSS_INFO_MIN as u16).to_le_bytes());
        b[120..124].copy_from_slice(&(self.ies.len() as u32).to_le_bytes());
        b.extend_from_slice(&self.ies);
        b
    }
}

/// Parse one `brcmf_bss_info_le` record.
pub fn parse_bss_info(r: &[u8]) -> Option<BssEntry> {
    if r.len() < BSS_INFO_MIN { return None; }
    let len = (le32(r, 4) as usize).min(r.len());
    let mut bssid = [0u8; 6];
    bssid.copy_from_slice(&r[8..14]);
    let sl = (r[18] as usize).min(32);
    let chanspec = le16(r, 72);
    let ctl = r[88];
    let ie_off = le16(r, 116) as usize;
    let ie_len = le32(r, 120) as usize;
    let ies = if ie_off >= BSS_INFO_MIN && ie_off.checked_add(ie_len).map_or(false, |e| e <= len) {
        r[ie_off..ie_off + ie_len].to_vec()
    } else {
        Vec::new()
    };
    let rssi = (le16(r, 78) as i16).clamp(-128, 127) as i8;
    Some(BssEntry {
        bssid,
        ssid: r[19..19 + sl].to_vec(),
        channel: if ctl != 0 { ctl } else { (chanspec & 0xff) as u8 },
        chanspec,
        rssi,
        capability: le16(r, 16),
        beacon_period: le16(r, 14),
        ies,
    })
}

/// Parse the data of an `ESCAN_RESULT` event (`brcmf_escan_result_le`):
/// (sync id, the BSSs in it).
pub fn parse_escan(d: &[u8]) -> Option<(u16, Vec<BssEntry>)> {
    if d.len() < 12 { return None; }
    let sync = le16(d, 8);
    let count = le16(d, 10) as usize;
    let mut out = Vec::new();
    let mut off = 12;
    for _ in 0..count {
        let r = match d.get(off..) { Some(r) if r.len() >= BSS_INFO_MIN => r, _ => break };
        let len = le32(r, 4) as usize;
        if len < BSS_INFO_MIN { break; }
        if let Some(b) = parse_bss_info(&r[..len.min(r.len())]) { out.push(b); }
        off += len;
    }
    Some((sync, out))
}

/// Encode an `ESCAN_RESULT` payload (tests and mocks).
pub fn build_escan(sync: u16, bss: &[BssEntry]) -> Vec<u8> {
    let mut recs = Vec::new();
    for b in bss { recs.extend_from_slice(&b.to_bss_info()); }
    let mut d = Vec::new();
    d.extend_from_slice(&((12 + recs.len()) as u32).to_le_bytes());
    d.extend_from_slice(&109u32.to_le_bytes());
    d.extend_from_slice(&sync.to_le_bytes());
    d.extend_from_slice(&(bss.len() as u16).to_le_bytes());
    d.extend_from_slice(&recs);
    d
}

/// Add a BSS to a result list: one entry per BSSID, the strongest sighting
/// wins, and a hidden-SSID sighting never erases a known SSID.
pub fn merge_bss(list: &mut Vec<BssEntry>, b: BssEntry) {
    match list.iter_mut().find(|x| x.bssid == b.bssid) {
        Some(x) => {
            let keep_ssid = if b.ssid.is_empty() { Some(core::mem::take(&mut x.ssid)) } else { None };
            if b.rssi > x.rssi || (x.ies.is_empty() && !b.ies.is_empty()) {
                *x = b;
            }
            if let Some(s) = keep_ssid { if x.ssid.is_empty() { x.ssid = s; } }
        }
        None => list.push(b),
    }
}

// ── request encoders ───────────────────────────────────────────────────────

/// `brcmf_escan_params_le` (version 1): wildcard scan, plus a wildcard and
/// one directed entry per SSID when `ssids` is non-empty; all channels.
pub fn escan_params(sync_id: u16, action: u16, ssids: &[&[u8]]) -> Vec<u8> {
    let mut p = alloc::vec![0u8; 8 + 64];
    p[0..4].copy_from_slice(&ESCAN_REQ_VERSION.to_le_bytes());
    p[4..6].copy_from_slice(&action.to_le_bytes());
    p[6..8].copy_from_slice(&sync_id.to_le_bytes());
    let s = &mut p[8..];
    s[36..42].copy_from_slice(&[0xff; 6]);
    s[42] = 2; // DOT11_BSSTYPE_ANY
    s[43] = 0; // active
    for o in [44, 48, 52, 56] { s[o..o + 4].copy_from_slice(&(-1i32).to_le_bytes()); }
    if ssids.is_empty() { return p; }
    let n = ssids.len() + 1;
    s[60..64].copy_from_slice(&((n as u32) << 16).to_le_bytes());
    let push = |p: &mut Vec<u8>, ssid: &[u8]| {
        let l = ssid.len().min(32);
        p.extend_from_slice(&(l as u32).to_le_bytes());
        let mut b = [0u8; 32];
        b[..l].copy_from_slice(&ssid[..l]);
        p.extend_from_slice(&b);
    };
    push(&mut p, b"");
    for s in ssids { push(&mut p, s); }
    p
}

/// d11ac 20 MHz chanspec of a channel number.
pub fn chanspec20(ch: u8) -> u16 {
    let band = if ch <= 14 { 0x0000 } else { 0xc000 };
    ch as u16 | 0x1000 | band
}

/// "mgmt_frame" iovar (`brcmf_mf_params_le`): an Authentication frame the
/// firmware transmits for the host's SAE exchange. `frame` is the whole 802.11
/// frame; its header is replaced by the 32-byte parameter header (the C struct
/// is not packed: 2 pad bytes after bssid). `channel` is the channel NUMBER,
/// not a chanspec (Linux f2d7c3c380bf; a chanspec gives BAD_CHAN).
pub fn mgmt_frame_params(frame: &[u8], channel: u16, packet_id: u32) -> Option<Vec<u8>> {
    if frame.len() < 24 { return None; }
    let body = &frame[24..];
    let mut p = Vec::with_capacity(32 + body.len());
    p.extend_from_slice(&0u32.to_le_bytes()); // version
    p.extend_from_slice(&4000u32.to_le_bytes()); // dwell time (ms)
    p.extend_from_slice(&(body.len() as u16).to_le_bytes());
    p.extend_from_slice(&frame[0..2]); // frame control
    p.extend_from_slice(&channel.to_le_bytes());
    p.extend_from_slice(&frame[4..10]); // da
    p.extend_from_slice(&frame[16..22]); // bssid
    p.extend_from_slice(&[0, 0]); // padding
    p.extend_from_slice(&packet_id.to_le_bytes());
    p.extend_from_slice(body);
    Some(p)
}

/// "auth_status" iovar (`brcmf_auth_req_status_le`): the host's verdict on the
/// external (SAE) authentication.
pub fn auth_status(flags: u16, peer: [u8; 6], ssid: &[u8], pmkid: &[u8; 16]) -> [u8; 60] {
    let mut p = [0u8; 60];
    p[0..2].copy_from_slice(&flags.to_le_bytes());
    p[2..8].copy_from_slice(&peer);
    let n = ssid.len().min(32);
    p[8..12].copy_from_slice(&(n as u32).to_le_bytes());
    p[12..12 + n].copy_from_slice(&ssid[..n]);
    p[44..60].copy_from_slice(pmkid);
    p
}

/// The 802.11 frame inside an EXT_AUTH_FRAME_RX event (after the 16-byte
/// `wl_event_rx_frame_data`).
pub fn rx_mgmt_frame(data: &[u8]) -> Option<&[u8]> {
    if data.len() <= 16 { None } else { Some(&data[16..]) }
}

fn ssid_le(out: &mut Vec<u8>, ssid: &[u8]) {
    let l = ssid.len().min(32);
    out.extend_from_slice(&(l as u32).to_le_bytes());
    let mut b = [0u8; 32];
    b[..l].copy_from_slice(&ssid[..l]);
    out.extend_from_slice(&b);
}

fn assoc_le(out: &mut Vec<u8>, bssid: Option<[u8; 6]>, channel: u8) {
    out.extend_from_slice(&bssid.unwrap_or([0xff; 6]));
    out.extend_from_slice(&[0, 0]);
    let n: u32 = if channel != 0 { 1 } else { 0 };
    out.extend_from_slice(&n.to_le_bytes());
    out.extend_from_slice(&(if channel != 0 { chanspec20(channel) } else { 0 }).to_le_bytes());
    out.extend_from_slice(&[0, 0]);
}

/// `brcmf_ext_join_params_le` for the "join" iovar (72 bytes).
pub fn ext_join_params(ssid: &[u8], bssid: Option<[u8; 6]>, channel: u8) -> Vec<u8> {
    let mut p = Vec::with_capacity(72);
    ssid_le(&mut p, ssid);
    p.extend_from_slice(&[0xff, 0, 0, 0]); // scan_type -1 (default)
    let (np, act, pas) = if channel != 0 { (8i32, 320i32, 400i32) } else { (-1, -1, -1) };
    for v in [np, act, pas, -1] { p.extend_from_slice(&v.to_le_bytes()); }
    assoc_le(&mut p, bssid, channel);
    p
}

/// `brcmf_join_params` for the WLC_SET_SSID fallback (52 bytes).
pub fn join_params(ssid: &[u8], bssid: Option<[u8; 6]>, channel: u8) -> Vec<u8> {
    let mut p = Vec::with_capacity(52);
    ssid_le(&mut p, ssid);
    assoc_le(&mut p, bssid, channel);
    p
}

/// `brcmf_wsec_pmk_le` (70 bytes) for WLC_SET_WSEC_PMK in the given form:
/// * `Raw`: the 32-byte PSK, flags 0 (Linux `brcmf_set_pmk` since 4.18);
/// * `Hex`: the PSK as 64 hex digits with WSEC_PASSPHRASE (Linux 4.13..4.17);
/// * `Passphrase`: the ASCII passphrase with WSEC_PASSPHRASE (the firmware
///   runs PBKDF2; Linux uses this form only for SAE).
/// None when the form needs a passphrase the key does not have.
pub fn wsec_pmk(key: &Key, ssid: &[u8], form: PmkForm) -> Option<[u8; PMK_STRUCT_LEN]> {
    let mut p = [0u8; PMK_STRUCT_LEN];
    match (key, form) {
        (Key::Open, _) => {}
        (Key::Passphrase(s), PmkForm::Passphrase) => {
            let l = s.len().min(64);
            p[0..2].copy_from_slice(&(l as u16).to_le_bytes());
            p[2..4].copy_from_slice(&WSEC_PASSPHRASE.to_le_bytes());
            p[4..4 + l].copy_from_slice(&s[..l]);
        }
        (Key::Pmk(_), PmkForm::Passphrase) => return None,
        (k, f) => {
            let mut psk = k.psk(ssid)?;
            if f == PmkForm::Hex {
                const HEX: &[u8; 16] = b"0123456789abcdef";
                p[0..2].copy_from_slice(&64u16.to_le_bytes());
                p[2..4].copy_from_slice(&WSEC_PASSPHRASE.to_le_bytes());
                for (i, b) in psk.iter().enumerate() {
                    p[4 + 2 * i] = HEX[(b >> 4) as usize];
                    p[5 + 2 * i] = HEX[(b & 15) as usize];
                }
            } else {
                p[0..2].copy_from_slice(&32u16.to_le_bytes());
                p[4..36].copy_from_slice(&psk);
            }
            for b in psk.iter_mut() { unsafe { core::ptr::write_volatile(b, 0) } }
        }
    }
    Some(p)
}

/// `brcmf_wsec_key_le` for the "wsec_key" iovar: a pairwise key (`ea` = the
/// AP, flags 0) or a group key (`ea` zero, BRCMF_PRIMARY_KEY), as Linux
/// `brcmf_add_keyext` / `brcmf_cfg80211_add_key` send them. A 32-byte TKIP
/// key has its MIC halves swapped (station mode), as brcmfmac does.
pub fn wsec_key(index: u32, key: &[u8], ea: Option<[u8; 6]>) -> [u8; WSEC_KEY_LEN] {
    let mut p = [0u8; WSEC_KEY_LEN];
    let l = key.len().min(32);
    p[0..4].copy_from_slice(&index.to_le_bytes());
    p[4..8].copy_from_slice(&(l as u32).to_le_bytes());
    p[8..8 + l].copy_from_slice(&key[..l]);
    let algo = if l == 32 {
        p[24..32].copy_from_slice(&key[24..32]);
        p[32..40].copy_from_slice(&key[16..24]);
        CRYPTO_ALGO_TKIP
    } else { CRYPTO_ALGO_AES_CCM };
    p[112..116].copy_from_slice(&algo.to_le_bytes());
    let flags = if ea.is_some() { 0 } else { BRCMF_PRIMARY_KEY };
    p[116..120].copy_from_slice(&flags.to_le_bytes());
    if let Some(ea) = ea { p[156..162].copy_from_slice(&ea); }
    p
}

/// `wsec_key` for a group key that the AP has used up to the packet number `seq` (lowest byte
/// first): the firmware takes nothing older (`iv_initialized`, `rxiv`, as `brcmf_cfg80211_add_key`).
/// Zero is where a key starts by itself.
pub fn wsec_group_key(index: u32, key: &[u8], seq: &[u8; 6]) -> [u8; WSEC_KEY_LEN] {
    let mut p = wsec_key(index, key, None);
    if *seq != [0; 6] {
        p[132] = 1;
        p[140..144].copy_from_slice(&seq[2..]);
        p[144..146].copy_from_slice(&seq[..2]);
    }
    p
}

// ── join options (live-tunable over /etc/brcmf.ctl) ────────────────────────

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JoinMethod { Auto, JoinIovar, SetSsid }
/// Who runs the 4-way handshake.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SupMode { Auto, Firmware, Host }
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PmkForm { Auto, Raw, Hex, Passphrase }
/// How auth / wsec / wpa_auth are set.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SecPath { Auto, Ioctl, Iovar }

/// Join knobs. `Auto` = what Linux brcmfmac does, with logged fallbacks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct JoinOpts {
    pub method: JoinMethod,
    pub sup: SupMode,
    pub pmk: PmkForm,
    pub sec: SecPath,
    /// None = set "mfp" 0 only if the firmware advertises `mfp`.
    pub mfp: Option<u32>,
    /// Set "wpaie" (our RSN IE) before joining.
    pub wpaie: bool,
    /// Set "wpaie" again after wpa_auth/auth/wsec/mfp (a fresh firmware drops the early one).
    pub wpaie_late: bool,
    /// AKM suite type we advertise: None = auto (6 if the AP offers it, else 2).
    pub akm: Option<u8>,
    /// RSN capability MFPC / MFPR we advertise: None = auto (MFPC if the AP
    /// has MFPC and the firmware has `mfp`, or with AKM 6; MFPR 0).
    pub mfpc: Option<bool>,
    pub mfpr: Option<bool>,
    /// RSN IE put in message 2: the firmware's association request IE
    /// ("assoc_req_ies") when it reports one (auto/fw), or the IE we built.
    pub msg2ie: Msg2Ie,
    /// WPA3 experiments (brcmfctl `sae=N`): 1 auth 0, 2 no mfp, 4 64-byte event_msgs, 8 wpa_auth SAE|PSK, 16 sae_password iovar, 32 no wpaie, 64 mfp 2 via down/up. PMKSA reuse only: 2048 keep SAE auth, 4096 also WLC_SET_WSEC_PMK with the PMK, 8192 also put the PMKID in the wpaie (the default leaves it out).
    pub sae: u32,
    /// Power save set after each join (WLC_SET_PM: 0 off, 1 max, 2 fast as Linux); None leaves the firmware's own.
    pub pm: Option<u32>,
    /// Bluetooth coexistence mode of the shared radio ("btc_mode"), set after each join; None leaves the firmware's own (1).
    pub btc: Option<u32>,
    /// The firmware's own roaming, set after each join; Auto leaves the firmware's settings.
    pub roam: Roam,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Roam {
    Auto,
    /// Off: the firmware does not leave the channel to look for a better AP.
    Off,
    /// On, with the thresholds Linux sets.
    Linux,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Msg2Ie { Auto, Ours, Fw }

/// The AP's RSN element from the scan, decoded (802.11-2016 9.4.2.25).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ApRsn {
    pub raw: Vec<u8>,
    pub group: u32,
    pub pairwise: Vec<u32>,
    pub akm: Vec<u32>,
    pub caps: u16,
    pub pmkids: usize,
    pub group_mgmt: Option<u32>,
}

impl ApRsn {
    pub fn mfpc(&self) -> bool { self.caps & crate::wifi_crypto::RSN_CAP_MFPC != 0 }
    pub fn mfpr(&self) -> bool { self.caps & crate::wifi_crypto::RSN_CAP_MFPR != 0 }
    pub fn has_akm(&self, t: u8) -> bool { self.akm.contains(&(0x000f_ac00 | t as u32)) }
    pub fn describe(&self) -> alloc::string::String {
        let suite = |v: u32| if v >> 8 == 0x000fac { alloc::format!("{}", v & 0xff) } else { alloc::format!("{:08x}", v) };
        let list = |v: &[u32]| v.iter().map(|x| suite(*x)).collect::<Vec<_>>().join(",");
        alloc::format!("group={} pairwise={} akm={} caps=0x{:04x} mfpc={} mfpr={} pmkids={} group_mgmt={} ie={}",
            suite(self.group), list(&self.pairwise), list(&self.akm), self.caps, self.mfpc() as u8, self.mfpr() as u8,
            self.pmkids, self.group_mgmt.map(suite).unwrap_or_else(|| "absent(6)".into()), hex(&self.raw))
    }
}

pub fn hex(b: &[u8]) -> alloc::string::String {
    use core::fmt::Write;
    let mut s = alloc::string::String::with_capacity(b.len() * 2);
    for x in b { let _ = write!(s, "{:02x}", x); }
    s
}

/// Find the RSN element (id 48) in an IE list; returns the whole element.
pub fn find_rsn_ie(ies: &[u8]) -> Option<&[u8]> {
    let mut p = 0usize;
    while p + 2 <= ies.len() {
        let end = p + 2 + ies[p + 1] as usize;
        if end > ies.len() { return None; }
        if ies[p] == 48 { return Some(&ies[p..end]); }
        p = end;
    }
    None
}

/// Decode a whole RSN element (id, len, body).
pub fn parse_ap_rsn(ie: &[u8]) -> Option<ApRsn> {
    if ie.len() < 4 || ie[0] != 48 { return None; }
    let d = &ie[2..];
    let be32 = |o: usize| d.get(o..o + 4).map(|b| u32::from_be_bytes([b[0], b[1], b[2], b[3]]));
    let le16o = |o: usize| d.get(o..o + 2).map(|b| u16::from_le_bytes([b[0], b[1]]));
    let mut r = ApRsn { raw: ie.to_vec(), group: 0x000f_ac04, pairwise: alloc::vec![0x000f_ac04], akm: alloc::vec![0x000f_ac01],
                        caps: 0, pmkids: 0, group_mgmt: None };
    let mut o = 2;
    if o < d.len() { r.group = be32(o)?; o += 4; }
    let list = |o: &mut usize| -> Option<Vec<u32>> {
        let n = le16o(*o)? as usize; *o += 2;
        let mut v = Vec::new();
        for _ in 0..n { v.push(be32(*o)?); *o += 4; }
        Some(v)
    };
    if o < d.len() { r.pairwise = list(&mut o)?; }
    if o < d.len() { r.akm = list(&mut o)?; }
    if o < d.len() { r.caps = le16o(o)?; o += 2; }
    if o < d.len() { r.pmkids = le16o(o)? as usize; o += 2 + 16 * r.pmkids; }
    if o < d.len() { r.group_mgmt = be32(o); }
    Some(r)
}

impl Default for JoinOpts {
    fn default() -> Self {
        JoinOpts { method: JoinMethod::Auto, sup: SupMode::Auto, pmk: PmkForm::Auto, sec: SecPath::Auto, mfp: None, wpaie: true, wpaie_late: true,
                   akm: None, mfpc: None, mfpr: None, msg2ie: Msg2Ie::Auto, sae: 0, pm: None, btc: None, roam: Roam::Auto }
    }
}

impl JoinOpts {
    /// Apply knob words (`method= supwpa= pmk= sec= mfp= wpaie=`); `reset`
    /// starts from the defaults. Unknown words are returned.
    pub fn apply<'a>(&mut self, words: &[&'a str]) -> Vec<&'a str> {
        let mut bad = Vec::new();
        for w in words {
            let (k, v) = match w.split_once('=') { Some(kv) => kv, None => (*w, "") };
            let ok = match (k, v) {
                ("reset", _) => { *self = JoinOpts::default(); true }
                ("method", "auto") => { self.method = JoinMethod::Auto; true }
                ("method", "joiniovar") | ("method", "join") => { self.method = JoinMethod::JoinIovar; true }
                ("method", "setssid") => { self.method = JoinMethod::SetSsid; true }
                ("supwpa", "auto") => { self.sup = SupMode::Auto; true }
                ("supwpa", "1") | ("sup", "fw") => { self.sup = SupMode::Firmware; true }
                ("supwpa", "0") | ("sup", "host") => { self.sup = SupMode::Host; true }
                ("pmk", "auto") => { self.pmk = PmkForm::Auto; true }
                ("pmk", "raw") => { self.pmk = PmkForm::Raw; true }
                ("pmk", "hex") => { self.pmk = PmkForm::Hex; true }
                ("pmk", "passphrase") => { self.pmk = PmkForm::Passphrase; true }
                ("sec", "auto") => { self.sec = SecPath::Auto; true }
                ("sec", "ioctl") => { self.sec = SecPath::Ioctl; true }
                ("sec", "iovar") => { self.sec = SecPath::Iovar; true }
                ("mfp", "auto") => { self.mfp = None; true }
                ("mfp", n) => match n.parse::<u32>() { Ok(n) if n <= 2 => { self.mfp = Some(n); true } _ => false },
                ("wpaie", "1") | ("wpaie", "early") => { self.wpaie = true; self.wpaie_late = false; true }
                ("wpaie", "0") => { self.wpaie = false; self.wpaie_late = false; true }
                ("wpaie", "late") => { self.wpaie = true; self.wpaie_late = true; true }
                ("akm", "auto") => { self.akm = None; true }
                ("akm", "2") => { self.akm = Some(2); true }
                ("akm", "6") => { self.akm = Some(6); true }
                ("akm", "8") => { self.akm = Some(8); true }
                ("sae", n) => match n.parse::<u32>() { Ok(n) if n < 32768 => { self.sae = n; true } _ => false },
                ("pm", "auto") => { self.pm = None; true }
                ("btc", "auto") => { self.btc = None; true }
                ("btc", n) => match n.parse::<u32>() { Ok(n) if n <= 8 => { self.btc = Some(n); true } _ => false },
                ("pm", n) => match n.parse::<u32>() { Ok(n) if n <= 2 => { self.pm = Some(n); true } _ => false },
                ("roam", "auto") => { self.roam = Roam::Auto; true }
                ("roam", "off") => { self.roam = Roam::Off; true }
                ("roam", "linux") => { self.roam = Roam::Linux; true }
                ("mfpc", "auto") => { self.mfpc = None; true }
                ("mfpc", "0") => { self.mfpc = Some(false); true }
                ("mfpc", "1") => { self.mfpc = Some(true); true }
                ("mfpr", "auto") => { self.mfpr = None; true }
                ("mfpr", "0") => { self.mfpr = Some(false); true }
                ("mfpr", "1") => { self.mfpr = Some(true); true }
                ("msg2ie", "auto") => { self.msg2ie = Msg2Ie::Auto; true }
                ("msg2ie", "ours") => { self.msg2ie = Msg2Ie::Ours; true }
                ("msg2ie", "fw") => { self.msg2ie = Msg2Ie::Fw; true }
                _ => false,
            };
            if !ok { bad.push(*w); }
        }
        bad
    }

    pub fn describe(&self) -> alloc::string::String {
        let m = match self.method { JoinMethod::Auto => "auto", JoinMethod::JoinIovar => "joiniovar", JoinMethod::SetSsid => "setssid" };
        let s = match self.sup { SupMode::Auto => "auto", SupMode::Firmware => "1", SupMode::Host => "0" };
        let p = match self.pmk { PmkForm::Auto => "auto", PmkForm::Raw => "raw", PmkForm::Hex => "hex", PmkForm::Passphrase => "passphrase" };
        let c = match self.sec { SecPath::Auto => "auto", SecPath::Ioctl => "ioctl", SecPath::Iovar => "iovar" };
        let f = match self.mfp { None => alloc::string::String::from("auto"), Some(n) => alloc::format!("{}", n) };
        let ob = |v: Option<bool>| match v { None => "auto", Some(true) => "1", Some(false) => "0" };
        let a = match self.akm { None => alloc::string::String::from("auto"), Some(n) => alloc::format!("{}", n) };
        let i = match self.msg2ie { Msg2Ie::Auto => "auto", Msg2Ie::Ours => "ours", Msg2Ie::Fw => "fw" };
        alloc::format!("method={} supwpa={} pmk={} sec={} mfp={} wpaie={} akm={} mfpc={} mfpr={} msg2ie={} sae={} pm={} roam={}",
                       m, s, p, c, f, if self.wpaie_late { "late" } else if self.wpaie { "early" } else { "0" }, a, ob(self.mfpc), ob(self.mfpr), i, self.sae,
                       match self.pm { None => alloc::string::String::from("auto"), Some(n) => alloc::format!("{}", n) },
                       match self.roam { Roam::Auto => "auto", Roam::Off => "off", Roam::Linux => "linux" })
    }
}

/// `BRCMF_VNDR_IE_ASSOCREQ_FLAG`: the element goes into every (re)association request.
pub const VNDR_IE_ASSOCREQ_FLAG: u32 = 0x20;
/// The RSN Extension element the station sends when it uses SAE hash-to-element:
/// id 244, length 1, bit 5 (SAE H2E).
pub const STA_RSNXE_H2E: [u8; 3] = [244, 1, 0x20];
/// `brcmf_pmk_list_le`: npmk then BRCMF_MAXPMKID (16) entries of bssid[6] + pmkid[16].
pub const PMK_LIST_LEN: usize = 4 + 16 * 22;

/// "vndr_ie" iovar payload as Linux `brcmf_vif_set_mgmt_ie`: the verb (`add`/`del`,
/// NUL terminated), the element count, then per element the packet flag and the raw
/// element (id, length, body).
pub fn vndr_ie_params(verb: &str, flags: u32, ies: &[&[u8]]) -> Vec<u8> {
    let mut v = Vec::new();
    v.extend_from_slice(verb.as_bytes());
    v.push(0);
    v.extend_from_slice(&(ies.len() as u32).to_le_bytes());
    for ie in ies {
        v.extend_from_slice(&flags.to_le_bytes());
        v.extend_from_slice(ie);
    }
    v
}

/// "pmkid_info" payload with no entries: flushes the firmware's PMKSA list (Linux
/// `brcmf_cfg80211_flush_pmksa`, done at the start of every connect).
pub fn pmkid_flush_params() -> Vec<u8> { alloc::vec![0u8; PMK_LIST_LEN] }

/// "pmkid_info" payload with one entry (Linux `brcmf_cfg80211_set_pmksa`: npmk, then bssid + PMKID).
pub fn pmkid_set_params(bssid: &[u8; 6], pmkid: &[u8; 16]) -> Vec<u8> {
    let mut v = alloc::vec![0u8; PMK_LIST_LEN];
    v[..4].copy_from_slice(&1u32.to_le_bytes());
    v[4..10].copy_from_slice(bssid);
    v[10..26].copy_from_slice(pmkid);
    v
}

/// One host PMKSA: what the SAE exchange with `bssid` produced. The firmware keeps the
/// PMKID and may reuse it to associate without a new exchange; the PMK stays here.
struct Pmksa {
    bssid: [u8; 6],
    pmkid: [u8; 16],
    pmk: [u8; 32],
}

impl Drop for Pmksa {
    fn drop(&mut self) { for b in self.pmk.iter_mut() { unsafe { core::ptr::write_volatile(b, 0) } } }
}

/// Host 4-way handshake state for one join (sup_wpa 0).
struct HostSup {
    pmk: [u8; 32],
    rsn_ie: Vec<u8>,
    akm: u8,
    group_tkip: bool,
    sup: Option<crate::wifi_crypto::Supplicant>,
    ap: [u8; 6],
}

impl Drop for HostSup {
    fn drop(&mut self) { for b in self.pmk.iter_mut() { unsafe { core::ptr::write_volatile(b, 0) } } }
}

/// `brcmf_fil_country_le`: abbrev, rev -1 (the firmware's default
/// revision for that country), ccode.
pub fn country_params(cc: [u8; 2]) -> [u8; 12] {
    let mut p = [0u8; 12];
    p[0..2].copy_from_slice(&cc);
    p[4..8].copy_from_slice(&(-1i32).to_le_bytes());
    p[8..10].copy_from_slice(&cc);
    p
}

/// Country from the command line (`brcmf.country=XX`, else the generic
/// `wifi.country=XX`), default "PT". Two ASCII letters, upper-cased.
pub fn country_from_cmdline(cmdline: &str) -> [u8; 2] {
    let val = |k: &str| cmdline.split_ascii_whitespace().filter_map(|t| t.strip_prefix(k).and_then(|r| r.strip_prefix('='))).last();
    let v = val("brcmf.country").or_else(|| val("wifi.country"));
    match v.map(|s| s.as_bytes()) {
        Some(&[a, b]) if a.is_ascii_alphabetic() && b.is_ascii_alphabetic() => [a.to_ascii_uppercase(), b.to_ascii_uppercase()],
        _ => *b"PT",
    }
}

// ── keys and join requests ─────────────────────────────────────────────────

/// What the firmware supplicant gets. Wiped on drop; never logged.
#[derive(Clone, PartialEq, Eq)]
pub enum Key {
    Open,
    /// 8..63 ASCII characters; PBKDF2 runs in the firmware.
    Passphrase(Vec<u8>),
    /// A precomputed PMK (also how a 64-hex-digit PSK arrives).
    Pmk([u8; 32]),
    /// WPA3-Personal: the SAE password, run on the host (external auth).
    Sae(Vec<u8>),
}

impl Key {
    /// The 32-byte PSK (PBKDF2 of a passphrase over the SSID); None if open.
    pub fn psk(&self, ssid: &[u8]) -> Option<[u8; 32]> {
        match self {
            Key::Open | Key::Sae(_) => None,
            Key::Passphrase(p) => Some(crate::wifi_crypto::wpa_psk(p, ssid)),
            Key::Pmk(k) => Some(*k),
        }
    }

    /// Shape of the secret for diagnostics: kind and length, and whether it
    /// has leading/trailing whitespace (a classic provisioning slip). Never the value.
    pub fn describe_shape(&self) -> alloc::string::String {
        match self {
            Key::Open => "open".into(),
            Key::Pmk(_) => "pmk (64 hex digits)".into(),
            Key::Sae(p) => alloc::format!("sae password len={}", p.len()),
            Key::Passphrase(p) => {
                let ws = |c: Option<&u8>| c.is_some_and(|c| c.is_ascii_whitespace() || *c < 0x20);
                alloc::format!("passphrase len={} edge_whitespace={} non_ascii={}", p.len(),
                               (ws(p.first()) || ws(p.last())) as u8, p.iter().any(|c| *c >= 0x7f || *c < 0x20) as u8)
            }
        }
    }

    /// From a netctl secret: empty = open, 64 hex digits = PMK, else passphrase.
    pub fn from_secret(s: &[u8]) -> Key {
        if s.is_empty() { return Key::Open; }
        if s.len() == 64 && s.iter().all(|c| c.is_ascii_hexdigit()) {
            let h = |c: u8| (c as char).to_digit(16).unwrap_or(0) as u8;
            let mut k = [0u8; 32];
            for i in 0..32 { k[i] = (h(s[2 * i]) << 4) | h(s[2 * i + 1]); }
            return Key::Pmk(k);
        }
        Key::Passphrase(s.to_vec())
    }
}

impl Drop for Key {
    fn drop(&mut self) {
        match self {
            Key::Open => {}
            Key::Passphrase(v) | Key::Sae(v) => for b in v.iter_mut() { unsafe { core::ptr::write_volatile(b, 0) } },
            Key::Pmk(k) => for b in k.iter_mut() { unsafe { core::ptr::write_volatile(b, 0) } },
        }
    }
}

impl core::fmt::Debug for Key {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str(match self { Key::Open => "Open", Key::Passphrase(_) => "Passphrase(<redacted>)", Key::Pmk(_) => "Pmk(<redacted>)", Key::Sae(_) => "Sae(<redacted>)" })
    }
}

#[derive(Clone, Debug)]
pub struct JoinReq {
    pub ssid: Vec<u8>,
    pub bssid: Option<[u8; 6]>,
    /// 0 = let the firmware scan for it.
    pub channel: u8,
    pub key: Key,
}

/// Why a join did not complete.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JoinFail {
    Fw(FwError),
    /// `SET_SSID` status NO_NETWORKS: the SSID was not found.
    NoNetwork,
    /// `SET_SSID` failed (auth/assoc refused, timeout) with this event status.
    Assoc { status: u32, reason: u32 },
    /// The handshake did not complete: `msg2` when we were associated (the
    /// AP had started it), `reason` the AP's deauth/disassoc reason.
    Handshake { msg2: bool, reason: Option<u16> },
    /// No outcome within the timeout, before association.
    Timeout,
    /// The caller preempted the attempt.
    Aborted,
}

/// How an established link ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Down {
    /// Deauthenticated (`by_ap` = the _IND form, sent by the AP).
    Deauth { reason: u16, by_ap: bool },
    Disassoc { reason: u16, by_ap: bool },
    /// LINK event without the link flag (beacon loss and similar).
    LinkLost { reason: u32 },
    /// The firmware supplicant failed (e.g. a group rekey).
    SupFailed { status: u32, reason: u32 },
    JoinFailed { status: u32, reason: u32 },
    /// Left for a join of the control file ([`Brcmf::probe_join`]).
    Probe,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Step { Associating, Handshake }

/// Progress and preemption for [`Brcmf::join`].
pub trait JoinObserver {
    fn aborted(&self) -> bool { false }
    fn step(&mut self, _s: Step) {}
}

pub struct NoObserver;
impl JoinObserver for NoObserver {}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Link { Down, Joining, Up }

// ── the event/data sink ────────────────────────────────────────────────────

/// Everything the firmware sends up, folded into state. This is the
/// [`RxSink`] the driver passes to [`Fwil::poll`].
pub struct Rx {
    escan_sync: u16,
    escan_active: bool,
    pub escan_done: Option<u32>,
    pub results: Vec<BssEntry>,
    joining: bool,
    pub assoc_status: Option<u32>,
    pub link_up: bool,
    /// Associated at least once during the current attempt.
    pub link_seen: bool,
    pub keyed: bool,
    pub sup_done: bool,
    /// Furthest supplicant state seen in this attempt.
    pub sup_max: u32,
    pub down: Option<Down>,
    pub bssid: [u8; 6],
    pub rx: VecDeque<Vec<u8>>,
    pub rx_dropped: u64,
    /// The firmware asked for the SAE exchange (EXT_AUTH_REQ) and it is not done.
    pub ext_auth_req: bool,
    /// An SAE join is waiting for EXT_AUTH_REQ: our own DISASSOC/DEAUTH before it is the stale
    /// leave of the previous AP, not an outcome of this join.
    pub sae_join: bool,
    /// A stale own DISASSOC/DEAUTH was swallowed (the firmware dropped the pending join with it).
    pub stale_leave: bool,
    pub ext_peer: [u8; 6],
    /// Authentication frames from the AP (whole 802.11 frames) for the SAE exchange.
    pub auth_rx: VecDeque<Vec<u8>>,
    /// MGMT_FRAME_TXSTATUS (189) results: (packet_id, status), status 0 = ACKed.
    pub tx_status: Vec<(u32, u32)>,
    pub rx_frames: u64,
    pub events: u64,
    pub bad_events: u64,
    pub if_events: u32,
    /// The last 16 events (type, status, reason).
    pub recent: VecDeque<(u32, u32, u32)>,
    /// ESCAN_RESULT events seen since boot (kept out of `recent`).
    pub escan_total: u32,
    /// Data frames to a group address; those of them that are IPv6.
    pub group: u64,
    pub group6: u64,
    /// Router advertisements to a group address, and to this host alone.
    pub ra_group: u32,
    pub ra_unicast: u32,
    /// Arrival (`Env::now_ms`) of the last advertisements, newest last.
    pub ra_ms: VecDeque<u64>,
    /// ROAM events: the firmware changed the AP, or tried to and did not.
    pub roams: u32,
    pub roam_fails: u32,
    now_ms: Option<fn() -> u64>,
}

/// `frame` (Ethernet) is an ICMPv6 router advertisement.
fn is_ra(frame: &[u8]) -> bool {
    frame.len() >= 14 + 40 + 16 && frame[12..14] == [0x86, 0xdd] && frame[14] >> 4 == 6 && frame[20] == 58 && frame[54] == 134
}

impl Rx {
    pub fn new() -> Rx {
        Rx {
            escan_sync: 0, escan_active: false, escan_done: None, results: Vec::new(),
            joining: false, assoc_status: None, link_up: false, link_seen: false, keyed: false, sup_done: false,
            sup_max: 0, down: None, bssid: [0; 6], rx: VecDeque::new(), rx_dropped: 0, ext_auth_req: false, sae_join: false, stale_leave: false, ext_peer: [0; 6], auth_rx: VecDeque::new(), tx_status: Vec::new(), rx_frames: 0,
            events: 0, bad_events: 0, if_events: 0, recent: VecDeque::new(), escan_total: 0,
            group: 0, group6: 0, ra_group: 0, ra_unicast: 0, ra_ms: VecDeque::new(), roams: 0, roam_fails: 0, now_ms: None,
        }
    }

    fn begin_join(&mut self, keyed: bool) {
        self.joining = true;
        self.assoc_status = None;
        self.link_up = false;
        self.link_seen = false;
        self.keyed = keyed;
        self.sup_done = false;
        self.sup_max = 0;
        self.down = None;
        self.ext_auth_req = false;
        self.sae_join = false;
        self.stale_leave = false;
        self.auth_rx.clear();
        self.tx_status.clear();
    }

    /// The join finished: link up and, if keyed, the supplicant done.
    pub fn joined(&self) -> bool { self.link_up && (!self.keyed || self.sup_done) }
}

impl Default for Rx {
    fn default() -> Self { Rx::new() }
}

impl RxSink for Rx {
    fn on_event(&mut self, frame: &[u8]) {
        let e = match event::parse(frame) { Some(e) => e, None => { self.bad_events += 1; return; } };
        self.events += 1;
        if e.event_type == ev::ESCAN_RESULT { self.escan_total += 1; } else {
            if self.recent.len() == 16 { self.recent.pop_front(); }
            self.recent.push_back((e.event_type, e.status, e.reason));
        }
        if e.event_type == ev::IF { self.if_events += 1; return; }
        if e.ifidx != 0 { return; }
        match e.event_type {
            ev::ESCAN_RESULT => {
                if !self.escan_active { return; }
                if e.status == status::PARTIAL {
                    if let Some((sync, list)) = parse_escan(e.data) {
                        if sync != self.escan_sync { return; }
                        for b in list { merge_bss(&mut self.results, b); }
                    }
                } else {
                    self.escan_done = Some(e.status);
                    self.escan_active = false;
                }
            }
            ev::SET_SSID => {
                self.assoc_status = Some(e.status);
                if e.status != status::SUCCESS && self.joining && self.down.is_none() {
                    self.down = Some(Down::JoinFailed { status: e.status, reason: e.reason });
                }
            }
            ev::LINK => {
                if e.flags & event::FLAG_LINK != 0 {
                    self.link_up = true;
                    self.link_seen = true;
                    self.bssid = e.addr;
                } else {
                    if self.sae_join && self.joining && !self.ext_auth_req && !self.link_seen { self.stale_leave = true; return; }
                    let was = self.link_up || self.joining;
                    self.link_up = false;
                    if was && self.down.is_none() { self.down = Some(Down::LinkLost { reason: e.reason }); }
                }
            }
            ev::EXT_AUTH_REQ => {
                if self.joining {
                    self.ext_auth_req = true;
                    // brcmf_auth_req_status_le: peer_mac at data[2..8]; Linux rejects data < 60 bytes
                    // (we keep going with the event's address then).
                    self.ext_peer = if e.data.len() >= 60 { let mut p = [0u8; 6]; p.copy_from_slice(&e.data[2..8]); p } else { e.addr };
                }
            }
            ev::MGMT_FRAME_TXSTATUS => {
                if e.data.len() >= 4 && self.tx_status.len() < 32 {
                    self.tx_status.push((u32::from_le_bytes([e.data[0], e.data[1], e.data[2], e.data[3]]), e.status));
                }
            }
            ev::EXT_AUTH_FRAME_RX => {
                if let Some(f) = rx_mgmt_frame(e.data) { if self.auth_rx.len() < 16 { self.auth_rx.push_back(f.to_vec()); } }
            }
            ev::ROAM => {
                if e.status == status::SUCCESS { self.roams += 1; } else { self.roam_fails += 1; }
                if e.status == status::SUCCESS && e.addr != [0; 6] { self.bssid = e.addr; }
            }
            ev::PSK_SUP => {
                match e.status {
                    status::FWSUP_COMPLETED => { self.sup_done = true; self.sup_max = e.status; }
                    status::FWSUP_WAIT_M1 | status::FWSUP_PREP_M2 | status::FWSUP_WAIT_M3 | status::FWSUP_PREP_M4
                    | status::FWSUP_WAIT_G1 | status::FWSUP_PREP_G2 if e.reason == 0 => {
                        if !self.sup_done { self.sup_max = self.sup_max.max(e.status); }
                    }
                    _ => {
                        if e.status != status::FWSUP_TIMEOUT && e.status != status::FAIL { self.sup_max = self.sup_max.max(e.status); }
                        if (self.joining || self.link_up) && self.down.is_none() {
                            self.down = Some(Down::SupFailed { status: e.status, reason: e.reason });
                        }
                        self.link_up = false;
                    }
                }
            }
            ev::DEAUTH | ev::DEAUTH_IND | ev::DISASSOC | ev::DISASSOC_IND => {
                let by_ap = matches!(e.event_type, ev::DEAUTH_IND | ev::DISASSOC_IND);
                if self.sae_join && self.joining && (!by_ap || e.reason == 8) && !self.ext_auth_req && !self.link_seen { self.stale_leave = true; return; }
                let r = e.reason as u16;
                let d = if matches!(e.event_type, ev::DEAUTH | ev::DEAUTH_IND) {
                    Down::Deauth { reason: r, by_ap }
                } else {
                    Down::Disassoc { reason: r, by_ap }
                };
                if (self.link_up || self.joining) && self.down.is_none() { self.down = Some(d); }
                self.link_up = false;
            }
            _ => {}
        }
    }

    fn on_data(&mut self, frame: &[u8]) {
        self.rx_frames += 1;
        let group = frame.first().map_or(false, |b| b & 1 != 0);
        if group {
            self.group += 1;
            if frame.get(12..14) == Some(&[0x86, 0xdd]) { self.group6 += 1; }
        }
        if is_ra(frame) {
            if group { self.ra_group += 1; } else { self.ra_unicast += 1; }
            if let Some(now) = self.now_ms {
                if self.ra_ms.len() == RA_TIMES { self.ra_ms.pop_front(); }
                self.ra_ms.push_back(now());
            }
        }
        if self.rx.len() >= RX_QUEUE_MAX {
            self.rx.pop_front();
            self.rx_dropped += 1;
        }
        self.rx.push_back(frame.to_vec());
    }
}

/// The radio side of `iwl_sae::sae_auth` over the firmware's external-auth path.
struct SaeLink<'a, F: Fwil> {
    fw: &'a mut F,
    rx: &'a mut Rx,
    obs: &'a mut dyn JoinObserver,
    now_ms: fn() -> u64,
    sleep_ms: fn(u64),
    log_fn: fn(&str),
    channel: u8,
    pid: u32,
}

impl<'a, F: Fwil> crate::iwl_sae::SaeLink<FwError> for SaeLink<'a, F> {
    fn tx(&mut self, frame: &[u8], _channel: u8) -> Result<(), FwError> {
        if self.channel == 0 {
            // Unknown channel: ask the firmware (WLC_GET_CHANNEL, low u16 of hw_channel); never send 0.
            let mut b = [0u8; 12];
            if self.fw.cmd_get(29, &mut b).is_ok() { self.channel = b[0]; }
        }
        let p = mgmt_frame_params(frame, self.channel as u16, self.pid).ok_or(FwError::TooLong)?;
        let pid = self.pid;
        self.pid = self.pid.wrapping_add(1);
        self.fw.iovar_set("mgmt_frame", &p)?;
        // Linux waits up to 4.1 s for the tx status (event 189, or 190 off-channel done).
        // Not fatal when it never comes: log it, the exchange goes on.
        let t0 = (self.now_ms)();
        loop {
            if let Some(&(_, st)) = self.rx.tx_status.iter().find(|(i, _)| *i == pid) {
                (self.log_fn)(&alloc::format!("mgmt_frame pid {} tx status {} ({}) after {} ms", pid, st, if st == 0 { "ACK" } else { "NOACK" }, (self.now_ms)().saturating_sub(t0)));
                break;
            }
            if (self.now_ms)().saturating_sub(t0) >= 1000 {
                (self.log_fn)(&alloc::format!("mgmt_frame pid {}: no tx status within 1 s", pid));
                break;
            }
            let before = self.rx.events;
            self.fw.poll(self.rx, 2_000)?;
            if self.rx.events == before { (self.sleep_ms)(1); }
        }
        Ok(())
    }
    fn wait(&mut self, timeout_ms: u64) -> Result<crate::iwl_sae::SaeWait, FwError> {
        use crate::iwl_sae::SaeWait;
        let t0 = (self.now_ms)();
        loop {
            if let Some(f) = self.rx.auth_rx.pop_front() { return Ok(SaeWait::Frame(f)); }
            if let Some(d) = self.rx.down.take() {
                let r = match d { Down::Deauth { reason, .. } | Down::Disassoc { reason, .. } => reason, _ => 0 };
                return Ok(SaeWait::Deauth(r));
            }
            if (self.now_ms)().saturating_sub(t0) >= timeout_ms { return Ok(SaeWait::Timeout); }
            let before = self.rx.events;
            self.fw.poll(self.rx, 2_000)?;
            if self.rx.events == before { (self.sleep_ms)(1); }
        }
    }
    fn now_ms(&self) -> u64 { (self.now_ms)() }
    fn aborted(&self) -> bool { self.obs.aborted() }
    fn log(&self, msg: &str) { (self.log_fn)(msg) }
}

// ── the driver object ──────────────────────────────────────────────────────

enum Wait { Done, Timeout, Aborted }

/// Counters for /proc/net/nic and the boot line.
#[derive(Clone, Copy, Debug, Default)]
pub struct Stats {
    pub scans: u32,
    pub joins: u32,
    pub join_fails: u32,
    pub link_downs: u32,
    pub tx_frames: u64,
    pub tx_errors: u64,
    pub eapol_rx: u32,
    pub eapol_tx: u32,
}

/// One CYW43455 FullMAC interface over a [`Fwil`].
pub struct Brcmf<F: Fwil> {
    pub fw: F,
    pub rx: Rx,
    env: Env,
    pub mac: [u8; 6],
    pub country: [u8; 2],
    connected: bool,
    /// A link that ended outside the manager's view; the next `poll_link` reports it.
    lost: Option<Down>,
    radio_on: bool,
    sync_id: u16,
    last: Option<JoinReq>,
    pub stats: Stats,
    /// Join knobs (persist across joins; set by `join <knobs>` on the ctl).
    pub opts: JoinOpts,
    /// The firmware's "cap" string, if it answered.
    pub caps: Option<alloc::string::String>,
    /// The last firmware command that refused during a join, with its error.
    pub fail_cmd: alloc::string::String,
    /// Who ran the last keyed join's handshake ("firmware" / "host").
    pub sup_used: &'static str,
    host: Option<HostSup>,
    /// PMKSAs from SAE exchanges, newest last (host copy of what the firmware may reuse).
    pmksa: Vec<Pmksa>,
    /// The BSSID whose cached PMK the current join relies on.
    pmksa_used: Option<[u8; 6]>,
    /// The current SAE join uses hash-to-element (the AP's RSNXE says it can).
    sae_h2e: bool,
    /// BSSs from the last scan (for the AP's RSN element at join time).
    pub last_bss: Vec<BssEntry>,
    /// RSN/EAPOL diagnostics for /proc/net/nic (never key material).
    pub rsn: RsnDiag,
}

/// What the last keyed join negotiated, for /proc/net/nic. Holds element
/// bytes and EAPOL header fields only; never keys, PMK, PTK or the passphrase.
#[derive(Clone, Debug, Default)]
pub struct RsnDiag {
    pub ap: alloc::string::String,
    pub chosen: alloc::string::String,
    pub assoc_ours: alloc::string::String,
    pub assoc_fw: alloc::string::String,
    pub msg2_ie: alloc::string::String,
    pub msg1: alloc::string::String,
    pub last: alloc::string::String,
    pub secret: alloc::string::String,
    /// Host supplicant, this join: EAPOL frames we sent (message 2 first).
    pub eapol_sent: u32,
    /// Host supplicant, this join: EAPOL frames received.
    pub eapol_rx_join: u32,
    /// Host supplicant, this join: message 1 frames received after our
    /// message 2 (the AP retransmitting message 1 = it could not verify the
    /// message 2 MIC, the signature of a wrong PMK).
    pub msg1_after_msg2: u32,
}

impl RsnDiag {
    pub fn lines(&self) -> [(&'static str, &alloc::string::String); 8] {
        [("rsn_ap", &self.ap), ("rsn_chosen", &self.chosen), ("rsn_assoc_ours", &self.assoc_ours),
         ("rsn_assoc_fw", &self.assoc_fw), ("rsn_msg2_ie", &self.msg2_ie), ("eapol_msg1", &self.msg1),
         ("eapol_last", &self.last), ("secret", &self.secret)]
    }
}

impl<F: Fwil> Brcmf<F> {
    pub fn new(fw: F, env: Env) -> Self {
        let mut rx = Rx::new();
        rx.now_ms = Some(env.now_ms);
        Brcmf { fw, rx, env, mac: [0; 6], country: *b"PT", connected: false, lost: None, radio_on: false,
                sync_id: 0, last: None, stats: Stats::default(), opts: JoinOpts::default(), caps: None,
                fail_cmd: alloc::string::String::new(), sup_used: "-", host: None, pmksa: Vec::new(), pmksa_used: None, sae_h2e: false,
                last_bss: Vec::new(), rsn: RsnDiag::default() }
    }

    fn log(&self, s: &str) { (self.env.log)(s) }

    fn set_u32(&mut self, c: u32, v: u32) -> Result<(), FwError> { self.fw.cmd_set(c, &v.to_le_bytes()) }
    fn iovar_u32(&mut self, name: &str, v: u32) -> Result<(), FwError> { self.fw.iovar_set(name, &v.to_le_bytes()) }

    /// The init sequence: MAC, country, mpc 0, txglom off, event mask, UP.
    /// Only the MAC read, the event mask and UP are fatal.
    /// Gives the bus back (for a full re-probe).
    pub fn into_fw(self) -> F { self.fw }

    pub fn init(&mut self, country: [u8; 2]) -> Result<[u8; 6], FwError> {
        let mut b = [0u8; 6];
        let n = self.fw.iovar_get("cur_etheraddr", &mut b)?;
        if n < 6 { return Err(FwError::TooLong); }
        self.mac = b;
        self.country = country;
        let mut cap = [0u8; 512];
        match self.fw.iovar_get("cap", &mut cap) {
            Ok(n) => {
                let n = cap[..n.min(cap.len())].iter().position(|&c| c == 0).unwrap_or(n.min(cap.len()));
                let c = alloc::string::String::from_utf8_lossy(&cap[..n]).trim().into();
                self.log(&alloc::format!("caps: {}", c));
                self.caps = Some(c);
            }
            Err(e) => self.log(&alloc::format!("cap refused: {:?}", e)),
        }
        if let Err(e) = self.fw.iovar_set("country", &country_params(country)) {
            self.log(&alloc::format!("country {}{} refused: {:?}; firmware default kept", country[0] as char, country[1] as char, e));
        }
        if let Err(e) = self.iovar_u32("mpc", 0) { self.log(&alloc::format!("mpc 0 refused: {:?}", e)); }
        if let Err(e) = self.iovar_u32("bus:txglom", 0) { self.log(&alloc::format!("bus:txglom 0 refused: {:?}", e)); }
        // Linux (CYW vendor ops) programs the event mask through `event_msgs_ext`
        // (ver 1, SET_MASK, len 25); the legacy `event_msgs` mask is only 16 bytes
        // there, which would leave 187/188 masked. Legacy is the fallback only.
        match self.fw.iovar_set("event_msgs_ext", &EventMask::station().ext_payload()) {
            Ok(()) => {
                // GET form [ver 1, cmd 0, len 0, maxgetsize 25] is unverified: log the result.
                let mut b = [0u8; 29];
                b[..4].copy_from_slice(&[1, 0, 0, event::MASK_LEN as u8]);
                match self.fw.iovar_get("event_msgs_ext", &mut b) {
                    Ok(n) => {
                        let bit = n >= 4 + 24 && b[4 + 187 / 8] & (1 << (187 % 8)) != 0;
                        self.log(&alloc::format!("event_msgs_ext set ok, get {} bytes, hdr {:02x?}, bit187={}", n, &b[..4], bit));
                    }
                    Err(e) => self.log(&alloc::format!("event_msgs_ext set ok, get refused: {:?}", e)),
                }
            }
            Err(e) => {
                self.log(&alloc::format!("event_msgs_ext refused: {:?}; legacy event_msgs (16 bytes, no SAE events)", e));
                self.fw.iovar_set("event_msgs", &EventMask::station().bytes()[..16])?;
            }
        }
        self.set_u32(cmd::UP, 1)?;
        self.radio_on = true;
        if let Err(e) = self.set_u32(cmd::SET_INFRA, 1) { self.log(&alloc::format!("infra 1 refused: {:?}", e)); }
        // The firmware drops group-addressed frames not in its mcast_list:
        // accept all (mDNS 224.0.0.251, IPv6 ND/RA 33:33:xx), as the other
        // NIC drivers do; the net server filters by joined group.
        self.accept_groups();
        Ok(self.mac)
    }

    fn accept_groups(&mut self) {
        if let Err(e) = self.iovar_u32("allmulti", 1) { self.log(&alloc::format!("allmulti 1 refused: {:?}", e)); }
    }

    pub fn link(&self) -> Link {
        if self.connected && self.rx.link_up { Link::Up } else if self.rx.joining { Link::Joining } else { Link::Down }
    }
    pub fn connected(&self) -> bool { self.connected }
    pub fn bssid(&self) -> Option<[u8; 6]> { if self.connected { Some(self.rx.bssid) } else { None } }
    pub fn last_join(&self) -> Option<&JoinReq> { self.last.as_ref() }

    /// Service the bus once.
    pub fn pump(&mut self, budget_us: u32) -> Result<(), FwError> { self.fw.poll(&mut self.rx, budget_us) }

    fn wait(&mut self, timeout_ms: u64, obs: &mut dyn JoinObserver, done: fn(&Rx) -> bool,
            mut on_poll: impl FnMut(&Rx, &mut dyn JoinObserver)) -> Result<Wait, FwError> {
        let t0 = (self.env.now_ms)();
        loop {
            let before = self.rx.events;
            self.fw.poll(&mut self.rx, 2_000)?;
            self.host_eapol();
            on_poll(&self.rx, obs);
            if done(&self.rx) { return Ok(Wait::Done); }
            if obs.aborted() { return Ok(Wait::Aborted); }
            if (self.env.now_ms)().saturating_sub(t0) >= timeout_ms { return Ok(Wait::Timeout); }
            if self.rx.events == before { (self.env.sleep_ms)(1); }
        }
    }

    /// Escan: wildcard plus directed probes for `ssids`. Returns the BSSs
    /// (one per BSSID, strongest first). A scan that times out is aborted and
    /// returns what it collected.
    pub fn scan(&mut self, ssids: &[&[u8]], timeout_ms: u64, obs: &mut dyn JoinObserver) -> Result<Vec<BssEntry>, FwError> {
        self.sync_id = self.sync_id.wrapping_add(1).max(1);
        self.rx.escan_sync = self.sync_id;
        self.rx.escan_active = true;
        self.rx.escan_done = None;
        self.rx.results.clear();
        let _ = self.set_u32(cmd::SET_PASSIVE_SCAN, 0);
        if let Err(e) = self.fw.iovar_set("escan", &escan_params(self.sync_id, ESCAN_ACTION_START, ssids)) {
            self.rx.escan_active = false;
            return Err(e);
        }
        self.stats.scans += 1;
        let w = self.wait(timeout_ms, obs, |r| r.escan_done.is_some(), |_, _| {})?;
        if !matches!(w, Wait::Done) {
            let _ = self.fw.iovar_set("escan", &escan_params(self.sync_id, ESCAN_ACTION_ABORT, &[]));
            self.rx.escan_active = false;
            if matches!(w, Wait::Timeout) && self.rx.results.is_empty() { return Err(FwError::Timeout); }
        }
        let mut v = core::mem::take(&mut self.rx.results);
        v.sort_by(|a, b| b.rssi.cmp(&a.rssi));
        self.last_bss = v.clone();
        Ok(v)
    }

    /// The firmware supports its own supplicant (`idsup` in "cap").
    pub fn has_cap(&self, c: &str) -> bool {
        self.caps.as_deref().map_or(false, |s| s.split_ascii_whitespace().any(|w| w == c))
    }

    /// One join step: log and remember the exact command when it is refused.
    fn step(&mut self, what: &str, r: Result<(), FwError>) -> Result<(), FwError> {
        if let Err(e) = r {
            self.fail_cmd = alloc::format!("{} -> {:?}", what, e);
            self.log(&alloc::format!("join: {} refused: {:?}", what, e));
        }
        r
    }

    /// auth / wsec / wpa_auth through the WLC ioctl or the iovar Linux uses
    /// ("auth", "wsec", "wpa_auth"; bsscfg 0 = no prefix).
    fn set_sec(&mut self, ioctl: u32, ioctl_name: &str, iovar: &str, v: u32) -> Result<(), FwError> {
        let path = self.opts.sec;
        if path != SecPath::Iovar {
            let r = self.set_u32(ioctl, v);
            let r = self.step(&alloc::format!("{} {}", ioctl_name, v), r);
            if r.is_ok() || path == SecPath::Ioctl { return r; }
        }
        let r = self.iovar_u32(iovar, v);
        self.step(&alloc::format!("iovar {}={}", iovar, v), r)
    }

    /// Security for a join. Returns true when the host runs the handshake.
    /// The target AP's RSN element from the last scan (by BSSID, else the
    /// strongest BSS with the SSID).
    fn bss_for(&self, req: &JoinReq) -> Option<&BssEntry> {
        match req.bssid {
            Some(id) => self.last_bss.iter().find(|b| b.bssid == id),
            None => self.last_bss.iter().find(|b| b.ssid == req.ssid),
        }
    }

    fn ap_rsn(&self, req: &JoinReq) -> Option<ApRsn> {
        parse_ap_rsn(find_rsn_ie(&self.bss_for(req)?.ies)?)
    }

    #[doc(hidden)]
    pub fn set_connected_for_test(&mut self, v: bool) { self.connected = v; }
    /// Number of host PMKSAs (tests, diagnostics).
    pub fn pmksa_count(&self) -> usize { self.pmksa.len() }
    /// The PMKID cached for `bssid`.
    pub fn pmksa_id(&self, bssid: &[u8; 6]) -> Option<[u8; 16]> { self.pmksa.iter().find(|p| &p.bssid == bssid).map(|p| p.pmkid) }
    /// Whether the host supplicant of the current join holds a (non-zero) PMK.
    pub fn host_has_pmk(&self) -> bool { self.host.as_ref().map(|h| h.pmk != [0; 32]).unwrap_or(false) }
    fn pmksa_put(&mut self, bssid: [u8; 6], pmkid: [u8; 16], pmk: [u8; 32]) {
        self.pmksa.retain(|p| p.bssid != bssid);
        if self.pmksa.len() >= 8 { self.pmksa.remove(0); }
        self.pmksa.push(Pmksa { bssid, pmkid, pmk });
    }

    /// The RSN IE we advertise, the AKM, the "mfp" iovar value (if any) and
    /// whether the group cipher is TKIP. Knobs override each auto choice.
    fn choose_rsn(&mut self, ap: Option<&ApRsn>) -> (Vec<u8>, u8, Option<u32>, bool) {
        use crate::wifi_crypto::{rsn_ie_psk_akm, RSN_CAP_MFPC, RSN_CAP_MFPR};
        let o = self.opts;
        let fw_mfp = self.has_cap("mfp");
        let akm = o.akm.unwrap_or(match ap { Some(a) if a.has_akm(6) => 6, _ => 2 });
        // Legacy mfp=N knob maps onto the IE bits unless mfpc/mfpr are set.
        let mfpc = o.mfpc.or(o.mfp.map(|m| m >= 1)).unwrap_or(akm == 6 || (fw_mfp && ap.is_some_and(|a| a.mfpc())));
        let mfpr = o.mfpr.or(o.mfp.map(|m| m == 2)).unwrap_or(false);
        let mfpc = mfpc || mfpr;
        let group_tkip = ap.is_some_and(|a| a.group == 0x000f_ac02);
        let group = if group_tkip { 0x000f_ac02 } else { 0x000f_ac04 };
        let caps = if mfpc { RSN_CAP_MFPC } else { 0 } | if mfpr { RSN_CAP_MFPR } else { 0 };
        let ie = rsn_ie_psk_akm(group, akm, caps).to_vec();
        let mfp = match o.mfp {
            Some(m) => Some(m),
            None if fw_mfp || mfpc => Some(if mfpr { 2 } else if mfpc { 1 } else { 0 }),
            None => None,
        };
        if let Some(a) = ap {
            if !a.has_akm(akm) { self.log(&alloc::format!("join: AKM {} not offered by the AP (akm list {:?})", akm, a.akm)); }
            if a.mfpr() && !mfpc { self.log("join: the AP requires MFP (MFPR) but MFPC is off"); }
            if mfpc && a.group_mgmt.is_some_and(|g| g != 0x000f_ac06) { self.log("join: AP group management cipher is not BIP-CMAC-128"); }
        }
        self.rsn.chosen = alloc::format!("akm={} mfpc={} mfpr={} mfp_iovar={} group={} wpa_auth=0x{:x}",
            akm, mfpc as u8, mfpr as u8, mfp.map(|m| alloc::format!("{}", m)).unwrap_or_else(|| "unset".into()),
            if group_tkip { "tkip" } else { "ccmp" }, if akm == 6 { WPA2_AUTH_PSK_SHA256 } else { WPA2_AUTH_PSK });
        (ie, akm, mfp, group_tkip)
    }

    /// The RSN IE of the association request the firmware sent ("assoc_info"
    /// lengths, then "assoc_req_ies"), as Linux brcmf_get_assoc_ies reads it.
    fn assoc_req_rsn(&mut self) -> Result<Vec<u8>, alloc::string::String> {
        let b = self.assoc_req_ies()?;
        find_rsn_ie(&b).map(|i| i.to_vec()).ok_or_else(|| alloc::format!("no RSN IE in {} bytes", b.len()))
    }

    /// The information elements of the firmware's last association request.
    fn assoc_req_ies(&mut self) -> Result<Vec<u8>, alloc::string::String> {
        // Linux queries with WL_ASSOC_INFO_MAX (512); a short buffer makes the
        // firmware answer BCME_BUFTOOSHORT on every join.
        let mut li = alloc::vec![0u8; 512];
        let n = self.fw.iovar_get("assoc_info", &mut li).map_err(|e| alloc::format!("assoc_info {:?}", e))?;
        if n < 4 { return Err(alloc::format!("assoc_info short {}", n)); }
        let req_len = (le32(&li, 0) as usize).min(512);
        if req_len == 0 { return Err("req_len 0".into()); }
        let mut buf = alloc::vec![0u8; 512];
        let n = self.fw.iovar_get("assoc_req_ies", &mut buf).map_err(|e| alloc::format!("assoc_req_ies {:?}", e))?.min(512);
        let b = &buf[..n.max(req_len).min(512)];
        // Usually the IEs start at 0 (SSID first); some builds keep the fixed
        // fields (capability + listen interval, + current AP for reassoc).
        for off in [0usize, 4, 10] {
            if b.get(off) == Some(&0) && find_rsn_ie(&b[off..]).is_some() { return Ok(b[off..].to_vec()); }
        }
        Err(alloc::format!("no RSN IE in {} bytes", req_len))
    }

    /// WPA3-Personal: the firmware only joins (wpa_auth SAE, MFP required) and asks
    /// the host for the SAE exchange (EXT_AUTH_REQ); the 4-way handshake that
    /// follows runs on the host with the SAE PMK (AKM 8).
    fn configure_sae(&mut self, req: &JoinReq) -> Result<bool, FwError> {
        use crate::wifi_crypto::{rsn_ie_build, RSN_CAP_MFPC, RSN_CAP_MFPR};
        let ap = self.ap_rsn(req);
        self.rsn = RsnDiag::default();
        self.rsn.ap = ap.as_ref().map(|a| a.describe()).unwrap_or_else(|| "unknown (BSS not in the last scan)".into());
        self.rsn.secret = req.key.describe_shape();
        if let Some(a) = ap.as_ref() {
            if !a.has_akm(8) { self.log(&alloc::format!("join: AKM 8 (SAE) not offered by the AP (akm list {:?})", a.akm)); }
        }
        if !self.has_cap("sae_ext") { self.log("join: the firmware does not list sae_ext in its caps; trying anyway"); }
        // PMKSA: a cached PMK for this AP lets the firmware reuse its PMKID (no exchange);
        // otherwise drop the firmware's list so it cannot reuse one the host has no PMK for.
        let target = req.bssid.or_else(|| self.bss_for(req).map(|b| b.bssid));
        let cached = target.and_then(|t| self.pmksa.iter().find(|p| p.bssid == t).map(|p| (p.pmkid, p.pmk)));
        self.pmksa_used = None;
        // The firmware adds the PMKID from its pmkid_info list to the association request itself;
        // a second one from the wpaie makes the AP refuse it (Pi 5: SET_SSID status 1).
        let want_id = cached.as_ref().filter(|_| self.opts.sae & 8192 != 0).map(|c| &c.0);
        let ie = rsn_ie_build(0x000f_ac04, 8, RSN_CAP_MFPC | RSN_CAP_MFPR, want_id);
        if let (Some(c), Some(t)) = (cached.as_ref(), target) {
            self.pmksa_used = target;
            // The firmware reuses only a PMKID it was given (set_pmksa), so install it.
            let r = self.fw.iovar_set("pmkid_info", &pmkid_set_params(&t, &c.0));
            let _ = self.step("iovar pmkid_info (set)", r);
        } else {
            let r = self.fw.iovar_set("pmkid_info", &pmkid_flush_params());
            let _ = self.step("iovar pmkid_info (flush)", r);
        }
        // H2E when the AP's RSNXE says so; then the station's RSNXE goes into the association request.
        self.sae_h2e = self.opts.sae & 1024 == 0 && self.bss_for(req).map(|b| crate::wifi_frame::rsnx_h2e(&b.ies)).unwrap_or(false);
        let _ = self.fw.iovar_set("vndr_ie", &vndr_ie_params("del", VNDR_IE_ASSOCREQ_FLAG, &[&STA_RSNXE_H2E]));
        if self.sae_h2e {
            let r = self.fw.iovar_set("vndr_ie", &vndr_ie_params("add", VNDR_IE_ASSOCREQ_FLAG, &[&STA_RSNXE_H2E]));
            let _ = self.step("iovar vndr_ie (assoc req RSNXE)", r);
        }
        let x = self.opts.sae;
        self.rsn.assoc_ours = hex(&ie);
        self.rsn.chosen = alloc::format!("akm=8 mfpc=1 mfpr=1 mfp_iovar=2 group=ccmp wpa_auth=0x{:x} sae_knob={}", WPA3_AUTH_SAE_PSK, x);
        if x & 4 != 0 {
            let mut m = [0u8; 64];
            m[..EventMask::station().bytes().len()].copy_from_slice(EventMask::station().bytes());
            let r = self.fw.iovar_set("event_msgs", &m);
            let _ = self.step("iovar event_msgs (64 bytes)", r);
        }
        let mut wie = ie.clone();
        if self.sae_h2e && x & 128 != 0 { wie.extend_from_slice(&STA_RSNXE_H2E); }
        if x & 32 == 0 {
            let r = self.fw.iovar_set("wpaie", &wie);
            let _ = self.step("iovar wpaie (RSN SAE AKM 8)", r);
        }
        let wa = if x & 8 != 0 { WPA3_AUTH_SAE_PSK | WPA2_AUTH_PSK } else { WPA3_AUTH_SAE_PSK };
        self.set_sec(cmd::SET_WPA_AUTH, "WLC_SET_WPA_AUTH", "wpa_auth", wa)?;
        // A cached PMKSA is joined with open-system auth, as wpa_supplicant/Linux do (SAE
        // auth would make the firmware wait for an exchange it has no PMKID path for).
        let auth = if x & 1 != 0 || (self.pmksa_used.is_some() && x & 2048 == 0) { 0 } else { AUTH_SAE };
        self.set_sec(cmd::SET_AUTH, "WLC_SET_AUTH", "auth", auth)?;
        if x & 4096 != 0 {
            if let Some(c) = cached.as_ref() {
                // brcmf_wsec_pmk_le: key_len u16, flags u16 (0 = raw PMK), key[64]
                let mut p = [0u8; PMK_STRUCT_LEN];
                p[0..2].copy_from_slice(&32u16.to_le_bytes());
                p[4..36].copy_from_slice(&c.1);
                let r = self.fw.cmd_set(cmd::SET_WSEC_PMK, &p);
                for b in p.iter_mut() { unsafe { core::ptr::write_volatile(b, 0) } }
                let _ = self.step("WLC_SET_WSEC_PMK (cached SAE PMK)", r);
            }
        }
        self.set_sec(cmd::SET_WSEC, "WLC_SET_WSEC", "wsec", WSEC_AES)?;
        // MFP required; a firmware that refuses that value gets 1 (capable), then none:
        // the RSN IE we send still carries MFPC|MFPR.
        if x & 2 == 0 {
            let mut r = self.iovar_u32("mfp", 2);
            if r.is_err() && x & 64 != 0 {
                // BCME_NOTDOWN (-5): this setting may only change while the radio is down.
                // sae=64: down, mfp 2, up, then the security iovars once more (down may reset them).
                let _ = self.step("iovar mfp=2", r);
                let _ = self.set_u32(cmd::DOWN, 0);
                r = self.iovar_u32("mfp", 2);
                let _ = self.set_u32(cmd::UP, 1);
                let _ = self.set_sec(cmd::SET_AUTH, "WLC_SET_AUTH", "auth", if x & 1 != 0 { 0 } else { AUTH_SAE });
                let _ = self.set_sec(cmd::SET_WSEC, "WLC_SET_WSEC", "wsec", WSEC_AES);
            }
            if self.step("iovar mfp=2", r).is_err() {
                let r = self.iovar_u32("mfp", 1);
                let _ = self.step("iovar mfp=1", r);
            }
        }
        if x & 16 != 0 {
            if let Key::Sae(pw) = &req.key {
                let mut s = [0u8; 130];
                let n = pw.len().min(128);
                s[0..2].copy_from_slice(&(n as u16).to_le_bytes());
                s[2..2 + n].copy_from_slice(&pw[..n]);
                let r = self.fw.iovar_set("sae_password", &s);
                for b in s.iter_mut() { unsafe { core::ptr::write_volatile(b, 0) } }
                let _ = self.step("iovar sae_password", r);
            }
        }
        // Linux (brcmf_set_key_mgmt) re-sends wpa_auth after the mfp step, then join_pref
        // (RSSI) precedes the join. No second wpaie, no sup_wpa without the idsup cap.
        self.set_sec(cmd::SET_WPA_AUTH, "WLC_SET_WPA_AUTH", "wpa_auth", wa)?;
        let r = self.fw.iovar_set("join_pref", &[1, 2, 0, 0]);
        let _ = self.step("iovar join_pref (rssi)", r);
        self.host = Some(HostSup { pmk: cached.map(|c| c.1).unwrap_or([0; 32]), rsn_ie: ie, akm: 8, group_tkip: false, sup: None, ap: req.bssid.unwrap_or([0; 6]) });
        self.sup_used = "host";
        Ok(true)
    }

    /// The SAE exchange the firmware asked for (EXT_AUTH_REQ), as Authentication
    /// frames through the "mgmt_frame" iovar and EXT_AUTH_FRAME_RX events, then
    /// the verdict through "auth_status". Leaves the SAE PMK in the host supplicant.
    fn run_sae(&mut self, req: &JoinReq, obs: &mut dyn JoinObserver) -> Result<(), JoinFail> {
        use crate::iwl_sae::{sae_auth, SaeFail};
        use crate::wifi_sae as sae;
        let Key::Sae(pw) = &req.key else { return Err(JoinFail::Aborted) };
        let bssid = req.bssid.unwrap_or(self.rx.ext_peer);
        let channel = if req.channel != 0 { req.channel }
            else { self.last_bss.iter().find(|b| b.bssid == bssid).map(|b| b.channel).unwrap_or(0) };
        let own = self.mac;
        let rnd = self.env.random;
        let mut rng = |b: &mut [u8]| rnd(b);
        let t0 = (self.env.now_ms)();
        let h2e = self.sae_h2e;
        let pwe = if h2e {
            sae::pt_h2e(&req.ssid, pw, None).and_then(|mut pt| { let r = sae::pwe_from_pt(&pt, &own, &bssid); pt.wipe(); r })
        } else { sae::pwe_hunt_and_peck(pw, &own, &bssid, None, &mut rng) };
        let mut pwe = pwe.map_err(|_| JoinFail::Fw(FwError::Status(-1)))?;
        let st = sae::Sae::new(pwe, &mut rng);
        pwe.wipe();
        let mut st = st.map_err(|_| JoinFail::Fw(FwError::Status(-1)))?;
        self.log(&alloc::format!("SAE: external auth requested by the firmware for {}; password element ({}) and commit in {} ms",
                                 fmt_mac6(&bssid), if h2e { "hash-to-element" } else { "hunt-and-peck" }, (self.env.now_ms)() - t0));
        self.rx.ext_auth_req = false;
        let res = {
            let mut link = SaeLink { fw: &mut self.fw, rx: &mut self.rx, obs, now_ms: self.env.now_ms, sleep_ms: self.env.sleep_ms,
                                     log_fn: self.env.log, channel, pid: 1 };
            sae_auth(&mut link, &mut st, &bssid, channel, &own, h2e)
        };
        match res {
            Ok((pmk, pmkid)) => {
                self.log(&alloc::format!("SAE: authenticated with {}", fmt_mac6(&bssid)));
                let ie = crate::wifi_crypto::rsn_ie_build(0x000f_ac04, 8,
                    crate::wifi_crypto::RSN_CAP_MFPC | crate::wifi_crypto::RSN_CAP_MFPR, Some(&pmkid));
                if let Some(h) = self.host.as_mut() { h.pmk = pmk.0; h.rsn_ie = ie.clone(); }
                self.pmksa_put(bssid, pmkid, pmk.0);
                self.rsn.assoc_ours = hex(&ie);
                let mut wie = ie.clone();
                if self.sae_h2e && self.opts.sae & 128 != 0 { wie.extend_from_slice(&STA_RSNXE_H2E); }
                let r = self.fw.iovar_set("wpaie", &wie);
                let _ = self.step("iovar wpaie (with PMKID)", r);
                let r = self.fw.iovar_set("auth_status", &auth_status(EXTAUTH_SUCCESS, bssid, &req.ssid, &pmkid));
                self.step("iovar auth_status (success)", r).map_err(JoinFail::Fw)
            }
            Err(e) => {
                let _ = self.fw.iovar_set("auth_status", &auth_status(EXTAUTH_FAIL, bssid, &req.ssid, &[0; 16]));
                Err(match e {
                    SaeFail::Superseded => JoinFail::Aborted,
                    SaeFail::Rejected(m, s) => { self.log(&alloc::format!("SAE: {}", m)); JoinFail::Assoc { status: status::FAIL, reason: s as u32 } }
                    SaeFail::Deauthed(r) => JoinFail::Assoc { status: status::FAIL, reason: r as u32 },
                    SaeFail::WrongKey => { self.log("SAE: the AP's confirm does not verify (wrong password?)"); JoinFail::Handshake { msg2: true, reason: None } }
                    SaeFail::Timeout { msg, .. } => { self.log(&alloc::format!("SAE: {}", msg)); JoinFail::Timeout }
                    SaeFail::Link(e) => JoinFail::Fw(e),
                })
            }
        }
    }

    fn configure_security(&mut self, req: &JoinReq) -> Result<bool, FwError> {
        let key = &req.key;
        let o = self.opts;
        if *key == Key::Open {
            self.set_sec(cmd::SET_AUTH, "WLC_SET_AUTH", "auth", 0)?;
            self.set_sec(cmd::SET_WSEC, "WLC_SET_WSEC", "wsec", WSEC_NONE)?;
            self.set_sec(cmd::SET_WPA_AUTH, "WLC_SET_WPA_AUTH", "wpa_auth", WPA_AUTH_DISABLED)?;
            let _ = self.iovar_u32("sup_wpa", 0);
            return Ok(false);
        }
        if matches!(key, Key::Sae(_)) { return self.configure_sae(req); }
        // Linux brcmf_cfg80211_connect order: wpaie, wpa_auth, auth, wsec,
        // key mgmt (+ mfp), sup_wpa, PMK, join.
        // The AP's RSN element (scan) decides the AKM and MFP bits we advertise.
        let ap = self.ap_rsn(req);
        self.rsn = RsnDiag::default();
        self.rsn.ap = ap.as_ref().map(|a| a.describe()).unwrap_or_else(|| "unknown (BSS not in the last scan)".into());
        self.rsn.secret = key.describe_shape();
        let (ie, akm, mfp, group_tkip) = self.choose_rsn(ap.as_ref());
        self.rsn.assoc_ours = hex(&ie);
        if o.wpaie {
            let r = self.fw.iovar_set("wpaie", &ie);
            let _ = self.step(&alloc::format!("iovar wpaie (RSN PSK AKM {})", akm), r); // optional
        }
        let wpa_auth = if akm == 6 { WPA2_AUTH_PSK_SHA256 } else { WPA2_AUTH_PSK };
        self.set_sec(cmd::SET_WPA_AUTH, "WLC_SET_WPA_AUTH", "wpa_auth", wpa_auth)?;
        self.set_sec(cmd::SET_AUTH, "WLC_SET_AUTH", "auth", 0)?;
        self.set_sec(cmd::SET_WSEC, "WLC_SET_WSEC", "wsec", if group_tkip { WSEC_AES | WSEC_TKIP } else { WSEC_AES })?;
        if let Some(m) = mfp {
            let r = self.iovar_u32("mfp", m);
            let r = self.step(&alloc::format!("iovar mfp={}", m), r);
            if r.is_err() && (o.mfp.is_some() || o.mfpc.is_some() || o.mfpr.is_some()) { return r.map(|_| false); }
        }
        if o.wpaie && o.wpaie_late {
            let r = self.fw.iovar_set("wpaie", &ie);
            let _ = self.step("iovar wpaie (late)", r); // optional
        }
        let host = match o.sup {
            SupMode::Host => true,
            SupMode::Firmware => {
                let r = self.iovar_u32("sup_wpa", 1);
                self.step("iovar sup_wpa=1", r)?;
                false
            }
            SupMode::Auto => {
                let r = self.iovar_u32("sup_wpa", 1);
                if self.step("iovar sup_wpa=1", r).is_err() {
                    self.log(&alloc::format!("join: no firmware supplicant (idsup {}); running the 4-way handshake on the host",
                                             if self.has_cap("idsup") { "advertised" } else { "not in caps" }));
                    true
                } else { false }
            }
        };
        let Some(pmk) = key.psk(&req.ssid) else { return Ok(false) };
        if host {
            let _ = self.iovar_u32("sup_wpa", 0);
            self.host = Some(HostSup { pmk, rsn_ie: ie, akm, group_tkip, sup: None, ap: req.bssid.unwrap_or([0; 6]) });
            self.sup_used = "host";
            return Ok(true);
        }
        let mut pmk = pmk;
        for b in pmk.iter_mut() { unsafe { core::ptr::write_volatile(b, 0) } }
        self.sup_used = "firmware";
        let forms: &[PmkForm] = match o.pmk {
            PmkForm::Auto => &[PmkForm::Raw, PmkForm::Passphrase, PmkForm::Hex],
            PmkForm::Raw => &[PmkForm::Raw],
            PmkForm::Hex => &[PmkForm::Hex],
            PmkForm::Passphrase => &[PmkForm::Passphrase],
        };
        let mut last = Err(FwError::Status(-1));
        for f in forms {
            let Some(mut p) = wsec_pmk(key, &req.ssid, *f) else { continue };
            let r = self.fw.cmd_set(cmd::SET_WSEC_PMK, &p);
            for b in p.iter_mut() { unsafe { core::ptr::write_volatile(b, 0) } }
            let name = match f { PmkForm::Raw => "raw", PmkForm::Hex => "hex", _ => "passphrase" };
            last = self.step(&alloc::format!("WLC_SET_WSEC_PMK pmk={}", name), r);
            if last.is_ok() { break; }
        }
        last.map(|_| false)
    }

    /// Host supplicant: take EAPOL frames off the RX queue, answer them and
    /// install the keys ("wsec_key"). No-op unless a host-handshake join is active.
    fn host_eapol(&mut self) {
        let Some(mut h) = self.host.take() else { return };
        let mut eap: Vec<Vec<u8>> = Vec::new();
        let mac = self.mac;
        self.rx.rx.retain(|f| {
            if f.len() < 18 || f[12..14] != ETH_P_PAE { return true; }
            if f[..6] == mac { eap.push(f.to_vec()); }
            false
        });
        for f in eap {
            self.stats.eapol_rx += 1;
            self.rsn.eapol_rx_join += 1;
            if h.sup.is_none() {
                let mut ap = [0u8; 6];
                ap.copy_from_slice(&f[6..12]);
                if h.ap == [0; 6] { h.ap = ap; }
                let mut snonce = [0u8; 32];
                (self.env.random)(&mut snonce);
                // Message 2 must carry the RSN IE of the association request
                // byte for byte: take the one the firmware actually sent.
                let fw_ie = match self.assoc_req_rsn() {
                    Ok(i) => { self.rsn.assoc_fw = hex(&i); Some(i) }
                    Err(e) => { self.rsn.assoc_fw = alloc::format!("unavailable ({})", e); None }
                };
                let (ie, src) = match (self.opts.msg2ie, fw_ie) {
                    (Msg2Ie::Ours, _) | (_, None) => (h.rsn_ie.clone(), "ours"),
                    (_, Some(i)) => (i, "fw"),
                };
                if src == "fw" && ie != h.rsn_ie {
                    self.log(&alloc::format!("join: firmware association RSN IE differs from ours (fw {} ours {}); message 2 uses the firmware's",
                                             hex(&ie), hex(&h.rsn_ie)));
                }
                let akm = parse_ap_rsn(&ie).and_then(|r| r.akm.first().copied()).map(|a| (a & 0xff) as u8).unwrap_or(h.akm);
                self.rsn.msg2_ie = alloc::format!("{} akm={} {}", src, akm, hex(&ie));
                self.log(&alloc::format!("host supplicant: message 1 from {}; EAPOL tx via firmware data path (BDC ifidx 0, not the IP stack), own MAC {} (fw cur_etheraddr), wifi0 netctl ifindex {}, data frames rx {} dropped {} (since boot)",
                    fmt_mac6(&h.ap), fmt_mac6(&self.mac), NETCTL_IFINDEX.load(core::sync::atomic::Ordering::Relaxed),
                    self.rx.rx_frames, self.rx.rx_dropped));
                let mut sup = crate::wifi_crypto::Supplicant::new(h.pmk, self.mac, h.ap, ie, snonce);
                sup.set_akm(akm);
                sup.set_group_tkip(h.group_tkip);
                if self.sae_h2e {
                    // Message 2 repeats the association request's RSNXE; take what the firmware sent
                    // (knob sae=256: our own f4 01 20; sae=512: none).
                    let ids = self.assoc_req_ies().ok();
                    if let Some(i) = ids.as_ref() { self.log(&alloc::format!("join: association request elements {}", ie_list(i))); }
                    let fw_x = ids.as_ref().and_then(|i| crate::wifi_crypto::find_element(i, 244).map(|x| x.to_vec()));
                    let own_x = if self.opts.sae & 256 != 0 { Some(STA_RSNXE_H2E.to_vec()) } else if self.opts.sae & 512 != 0 { None } else { fw_x };
                    let ap_ies = self.last_bss.iter().find(|b| b.bssid == h.ap)
                        .and_then(|b| crate::wifi_crypto::find_element(&b.ies, 48).map(|r| (r.to_vec(), crate::wifi_crypto::find_element(&b.ies, 244).map(|x| x.to_vec()))));
                    self.log(&alloc::format!("join: message 2 RSNXE {}", own_x.as_ref().map(|x| hex(x)).unwrap_or_else(|| "none".into())));
                    if let Some((r, ax)) = ap_ies { sup.set_ap_ies(r, ax, own_x); }
                }
                h.sup = Some(sup);
            }
            if let Some(k) = crate::wifi_crypto::parse_eapol_key(&f[14..]) {
                let ki = k.key_info;
                let line = alloc::format!("eapol_ver={} desc={} key_info=0x{:04x} (ver={} pairwise={} install={} ack={} mic={} secure={} encdata={}) key_len={} replay={} key_data_len={}",
                    k.version, k.descriptor_type, ki, ki & 7, (ki >> 3) & 1, (ki >> 6) & 1, (ki >> 7) & 1, (ki >> 8) & 1,
                    (ki >> 9) & 1, (ki >> 12) & 1, k.key_len, u64::from_be_bytes(k.replay_counter), k.key_data.len());
                if ki & 0x0108 == 0x0008 && self.rsn.msg1.is_empty() { self.rsn.msg1 = line.clone(); }
                if ki & 0x0108 == 0x0008 && self.rsn.eapol_sent > 0 { self.rsn.msg1_after_msg2 += 1; }
                self.rsn.last = line;
            }
            if let Some(s) = h.sup.as_mut().filter(|s| s.needs_snonce()) {
                // A new handshake on the running link has a nonce of its own.
                let mut n = [0u8; 32];
                (self.env.random)(&mut n);
                s.set_snonce(n);
            }
            let evs = h.sup.as_mut().map(|s| s.on_eapol(&f[14..])).unwrap_or_default();
            // After a refused group key the AP gets no answer and repeats the message.
            let mut refused = false;
            for e in evs {
                use crate::wifi_crypto::HsEvent;
                match e {
                    HsEvent::Send(_) if refused => {}
                    HsEvent::Send(pdu) => {
                        let mut fr = Vec::with_capacity(14 + pdu.len());
                        fr.extend_from_slice(&h.ap);
                        fr.extend_from_slice(&self.mac);
                        fr.extend_from_slice(&ETH_P_PAE);
                        fr.extend_from_slice(&pdu);
                        match self.fw.tx_data(&fr) {
                            Ok(()) => { self.stats.eapol_tx += 1; self.rsn.eapol_sent += 1; }
                            Err(e) => self.log(&alloc::format!("host supplicant: EAPOL tx failed: {:?}", e)),
                        }
                    }
                    HsEvent::InstallPtk(tk) => {
                        // Message 4 must leave (unencrypted, or under the old key) before the key
                        // is in. The firmware keeps the packet numbers and restarts them with it.
                        let _ = self.fw.poll(&mut self.rx, 2_000);
                        (self.env.sleep_ms)(20);
                        let r = self.fw.iovar_set("wsec_key", &wsec_key(0, &tk, Some(h.ap)));
                        if self.step("iovar wsec_key (pairwise)", r).is_err() && self.connected && self.rx.down.is_none() {
                            // The two sides have different keys now.
                            self.rx.down = Some(Down::SupFailed { status: 0, reason: 0 });
                        }
                    }
                    HsEvent::InstallGtk { key_id, key, rsc } => {
                        let seq = [rsc[0], rsc[1], rsc[2], rsc[3], rsc[4], rsc[5]];
                        let r = self.fw.iovar_set("wsec_key", &wsec_group_key(key_id as u32, &key, &seq));
                        if self.step(&alloc::format!("iovar wsec_key (group {})", key_id), r).is_err() {
                            if let Some(s) = h.sup.as_mut() { s.group_key_refused(key_id); }
                            refused = true;
                        } else {
                            // As the other drivers: a group key change shows in the log.
                            self.log(&alloc::format!("host supplicant: group key {} installed", key_id));
                        }
                    }
                    HsEvent::InstallIgtk { key_id, key, ipn } => {
                        // As Linux brcmfmac: BIP key through "wsec_key" at index 4/5.
                        let r = self.fw.iovar_set("wsec_key", &wsec_group_key(key_id as u32, &key, &ipn));
                        if self.step(&alloc::format!("iovar wsec_key (igtk {})", key_id), r).is_err() {
                            if let Some(s) = h.sup.as_mut() { s.group_key_refused(key_id as u8); }
                            refused = true;
                        }
                    }
                    HsEvent::Complete => {
                        if !self.rx.sup_done { self.log("host supplicant: 4-way handshake complete"); }
                        if !self.rx.sup_done {
                            // No idsup: the firmware keeps the 802.1X port closed (data frames dropped)
                            // until the host authorizes the peer, as Linux change_station AUTHORIZED.
                            let r = self.fw.cmd_set(cmd::SET_SCB_AUTHORIZE, &h.ap);
                            let _ = self.step("WLC_SET_SCB_AUTHORIZE", r);
                        }
                        self.rx.sup_done = true;
                    }
                    HsEvent::Error(m) | HsEvent::Downgrade(m) => {
                        if matches!(e, HsEvent::Downgrade(_)) && self.connected && self.rx.down.is_none() {
                            self.rx.down = Some(Down::SupFailed { status: 0, reason: 0 });
                        }
                        self.rsn.last = alloc::format!("{} -> {}", self.rsn.last, m);
                        self.log(&alloc::format!("host supplicant: {}", m))
                    }
                    HsEvent::TransitionDisable(_) => {}
                }
            }
        }
        self.host = Some(h);
    }

    /// Join `req` (WPA2-PSK through the firmware supplicant, or open) and
    /// wait for the outcome. On success the data path is open.
    /// After a failed keyed join: (message 2 really sent, whether a wrong
    /// PMK is the likely cause). Only the host supplicant sees the EAPOL
    /// exchange; with the firmware one both are unknown (None).
    pub fn handshake_evidence(&self) -> Option<(bool, bool)> {
        if self.sup_used != "host" { return None; }
        Some((self.rsn.eapol_sent > 0, self.rsn.msg1_after_msg2 > 0))
    }

    pub fn join(&mut self, req: JoinReq, obs: &mut dyn JoinObserver, timeout_ms: u64) -> Result<(), JoinFail> {
        // Joining while still associated elsewhere: the firmware disassociates first and the
        // SAE exchange is never requested. Leave and let the DISASSOC event pass before the join.
        if self.connected || self.rx.link_up {
            let _ = self.disconnect();
            let _ = self.wait(400, obs, |r| r.down.is_some(), |_, _| {});
            self.rx.down = None;
        }
        self.connected = false;
        self.lost = None;
        self.stats.joins += 1;
        let keyed = req.key != Key::Open;
        self.rx.begin_join(keyed);
        self.rx.sae_join = matches!(req.key, Key::Sae(_));
        let esc0 = self.rx.escan_total;
        let r = self.join_inner(&req, obs, timeout_ms);
        self.rx.joining = false;
        if r.is_err() { self.host = None; }
        if let Err(JoinFail::Assoc { status, reason }) = &r {
            // Diagnostics for a refused association (first join after boot): the last firmware
            // events as type/status/reason, and whether the SAE exchange had completed.
            let ev: Vec<alloc::string::String> = self.rx.recent.iter().map(|(t, s, r)| alloc::format!("{}/{}/{}", t, s, r)).collect();
            self.log(&alloc::format!("join: association refused status={} reason={} sae_join={} pmksa={} escan_events={} events(type/status/reason)=[{}]",
                status, reason, self.rx.sae_join, self.pmksa_used.is_some(), self.rx.escan_total - esc0, ev.join(" ")));
        }
        if let (Err(JoinFail::Assoc { .. }), Some(b)) = (&r, self.pmksa_used) {
            // The firmware's PMKID association was refused: forget the PMKSA and join again with a
            // full SAE exchange (pmksa_used is cleared, so this recursion happens once).
            self.pmksa.retain(|p| p.bssid != b);
            self.pmksa_used = None;
            let _ = self.fw.iovar_set("pmkid_info", &pmkid_flush_params());
            self.log("join: PMKSA association refused; joining again with a full SAE exchange");
            self.host = None;
            return self.join(req, obs, timeout_ms);
        }
        if let (Err(JoinFail::Handshake { .. }), Some(b)) = (&r, self.pmksa_used) {
            // The cached PMK did not carry the handshake: forget it and the firmware's PMKID.
            self.pmksa.retain(|p| p.bssid != b);
            let _ = self.fw.iovar_set("pmkid_info", &pmkid_flush_params());
        }
        match r {
            Ok(()) => {
                self.connected = true;
                self.last = Some(req);
                Ok(())
            }
            Err(e) => {
                self.stats.join_fails += 1;
                if self.sup_used == "host" {
                    self.log(&alloc::format!("host supplicant: join ended without keys: eapol rx {} tx {} (this join), message 1 after message 2: {}, data frames rx {} dropped {} (since boot)",
                        self.rsn.eapol_rx_join, self.rsn.eapol_sent, self.rsn.msg1_after_msg2, self.rx.rx_frames, self.rx.rx_dropped));
                }
                if matches!(req.key, Key::Sae(_)) {
                    let ev: Vec<alloc::string::String> = self.rx.recent.iter().filter(|r| r.0 != 69).map(|r| alloc::format!("{}/{}/{}", r.0, r.1, r.2)).collect();
                    self.log(&alloc::format!("SAE join ended: ext_auth_req {} auth frames queued {} events(type/status/reason) {}",
                                             self.rx.ext_auth_req as u8, self.rx.auth_rx.len(), ev.join(" ")));
                    // What the firmware really put in its association request, and what it holds.
                    match self.assoc_req_rsn() {
                        Ok(ie) => self.log(&alloc::format!("SAE diag: assoc request RSN IE {}", hex(&ie))),
                        Err(e) => self.log(&alloc::format!("SAE diag: assoc request RSN IE unavailable: {}", e)),
                    }
                    for name in ["mfp", "wpaie"] {
                        let mut b = [0u8; 64];
                        match self.fw.iovar_get(name, &mut b) {
                            Ok(n) => self.log(&alloc::format!("SAE diag: {} = {}", name, hex(&b[..n.min(64)]))),
                            Err(e) => self.log(&alloc::format!("SAE diag: {} get refused: {:?}", name, e)),
                        }
                    }
                }
                let _ = self.fw.cmd_set(cmd::DISASSOC, &scb_val(REASON_LEAVING, [0; 6]));
                self.rx.link_up = false;
                self.rx.down = None;
                // Keep the request for a later reconnect unless it was refused for good.
                self.last = Some(req);
                Err(e)
            }
        }
    }

    fn join_inner(&mut self, req: &JoinReq, obs: &mut dyn JoinObserver, timeout_ms: u64) -> Result<(), JoinFail> {
        self.fail_cmd.clear();
        self.host = None;
        self.sup_used = "-";
        let r = self.set_u32(cmd::SET_INFRA, 1);
        self.step("WLC_SET_INFRA 1", r).map_err(JoinFail::Fw)?;
        self.configure_security(req).map_err(JoinFail::Fw)?;
        self.log(&alloc::format!("join: security set ({}; handshake: {})", self.opts.describe(), self.sup_used));
        obs.step(Step::Associating);
        let method = self.opts.method;
        let mut joined = false;
        if method != JoinMethod::SetSsid {
            let r = self.fw.iovar_set("join", &ext_join_params(&req.ssid, req.bssid, req.channel));
            let r = self.step("iovar join (ext join params)", r);
            if r.is_ok() { joined = true; } else if method == JoinMethod::JoinIovar { return r.map_err(JoinFail::Fw); }
        }
        if !joined {
            let r = self.fw.cmd_set(cmd::SET_SSID, &join_params(&req.ssid, req.bssid, req.channel));
            self.step("WLC_SET_SSID (join params)", r).map_err(JoinFail::Fw)?;
            self.fail_cmd.clear();
        }
        let keyed = self.rx.keyed;
        let mut stepped = false;
        let t_join = (self.env.now_ms)();
        let sae = matches!(req.key, Key::Sae(_));
        let mut w;
        let mut rejoined = false;
        loop {
            let left = timeout_ms.saturating_sub((self.env.now_ms)().saturating_sub(t_join)).max(1);
            w = self.wait(left, obs, |r| r.joined() || r.down.is_some() || r.ext_auth_req || r.stale_leave, |r, o| {
                if keyed && r.link_seen && !stepped { stepped = true; o.step(Step::Handshake); }
            }).map_err(JoinFail::Fw)?;
            if sae && self.rx.stale_leave && !self.rx.ext_auth_req && self.rx.down.is_none() {
                // The leave of the previous AP cancelled our join: issue it once more.
                self.rx.stale_leave = false;
                if !rejoined {
                    rejoined = true;
                    self.log("join: stale leave of the previous AP swallowed; joining again");
                    let r = if joined { self.fw.iovar_set("join", &ext_join_params(&req.ssid, req.bssid, req.channel)) }
                            else { self.fw.cmd_set(cmd::SET_SSID, &join_params(&req.ssid, req.bssid, req.channel)) };
                    self.step("join again after the stale leave", r).map_err(JoinFail::Fw)?;
                }
                continue;
            }
            if sae && self.rx.ext_auth_req && self.rx.down.is_none() { self.run_sae(req, obs)?; continue; }
            break;
        }
        if self.rx.joined() && self.rx.down.is_none() { return Ok(()); }
        let msg2 = self.rx.link_seen && keyed;
        match (w, self.rx.down) {
            (_, Some(Down::JoinFailed { status, .. })) if status == status::NO_NETWORKS => Err(JoinFail::NoNetwork),
            (_, Some(Down::JoinFailed { status, reason })) => Err(JoinFail::Assoc { status, reason }),
            (_, Some(Down::Deauth { reason, by_ap })) | (_, Some(Down::Disassoc { reason, by_ap })) => {
                let kind = match self.rx.down { Some(Down::Deauth { .. }) => "DEAUTH", _ => "DISASSOC" };
                self.log(&alloc::format!("join: {}{} reason {} (after message 2: {})", kind, if by_ap { "_IND from the AP" } else { " by the firmware" }, reason, msg2));
                if keyed && self.rx.link_seen { Err(JoinFail::Handshake { msg2, reason: Some(reason) }) }
                else { Err(JoinFail::Assoc { status: status::FAIL, reason: reason as u32 }) }
            }
            (_, Some(Down::SupFailed { reason, .. })) => {
                Err(JoinFail::Handshake { msg2: msg2 || self.rx.sup_max >= status::FWSUP_WAIT_M3,
                                          reason: if reason != 0 { Some(reason as u16) } else { None } })
            }
            (_, Some(Down::LinkLost { .. } | Down::Probe)) => {
                if keyed { Err(JoinFail::Handshake { msg2, reason: None }) } else { Err(JoinFail::Timeout) }
            }
            (Wait::Aborted, None) => Err(JoinFail::Aborted),
            (_, None) => {
                if keyed && self.rx.link_seen { Err(JoinFail::Handshake { msg2, reason: None }) } else { Err(JoinFail::Timeout) }
            }
        }
    }

    /// A join outside the connection manager: leaves the network again when it worked. A link that
    /// was up before is gone either way, which the next [`Self::poll_link`] reports, so that
    /// the manager connects again.
    pub fn probe_join(&mut self, req: JoinReq, obs: &mut dyn JoinObserver, timeout_ms: u64) -> Result<u32, JoinFail> {
        let had_link = self.connected;
        let r = self.join(req, obs, timeout_ms).map(|()| self.rate_kbps());
        if r.is_ok() { let _ = self.disconnect(); }
        if had_link { self.lost = Some(Down::Probe); }
        r
    }

    /// Rejoin the last network (same SSID, BSSID, key).
    pub fn reconnect(&mut self, obs: &mut dyn JoinObserver, timeout_ms: u64) -> Result<(), JoinFail> {
        match self.last.clone() {
            Some(req) => self.join(req, obs, timeout_ms),
            None => Err(JoinFail::NoNetwork),
        }
    }

    /// Leave the network (WLC_DISASSOC, reason 3). The data path closes at once.
    pub fn disconnect(&mut self) -> Result<(), FwError> {
        let was = self.connected;
        self.connected = false;
        self.lost = None;
        self.host = None;
        self.rx.link_up = false;
        self.rx.down = None;
        if was { self.fw.cmd_set(cmd::DISASSOC, &scb_val(REASON_LEAVING, self.rx.bssid)) } else { Ok(()) }
    }

    /// Associated: service the bus; `Some` when the link went away.
    pub fn poll_link(&mut self, budget_us: u32) -> Result<Option<Down>, FwError> {
        self.fw.poll(&mut self.rx, budget_us)?;
        self.host_eapol();
        if let Some(d) = self.lost.take() {
            self.rx.down = None;
            return Ok(Some(d));
        }
        if self.connected {
            if let Some(d) = self.rx.down.take() {
                self.connected = false;
                self.rx.link_up = false;
                self.stats.link_downs += 1;
                return Ok(Some(d));
            }
        } else {
            self.rx.down = None;
        }
        Ok(None)
    }

    /// Send one 802.3 frame; refused while not connected.
    pub fn tx(&mut self, frame: &[u8]) -> Result<(), FwError> {
        if !self.connected {
            self.stats.tx_errors += 1;
            return Err(FwError::Status(-1));
        }
        match self.fw.tx_data(frame) {
            Ok(()) => { self.stats.tx_frames += 1; Ok(()) }
            Err(e) => { self.stats.tx_errors += 1; Err(e) }
        }
    }

    /// After a join: apply the `pm` knob, then read back what decides whether group-addressed frames
    /// reach the host: power save, beacon and DTIM period, multicast filter, offloads, Bluetooth
    /// coexistence. "-" is a value the firmware does not give.
    pub fn rx_settings(&mut self) -> alloc::string::String {
        use core::fmt::Write;
        if let Some(n) = self.opts.pm {
            if let Err(e) = self.set_u32(cmd::SET_PM, n) { self.log(&alloc::format!("pm {} refused: {:?}", n, e)); }
        }
        if let Some(n) = self.opts.btc {
            if let Err(e) = self.iovar_u32("btc_mode", n) { self.log(&alloc::format!("btc_mode {} refused: {:?}", n, e)); }
        }
        self.apply_roam();
        let mut s = alloc::string::String::new();
        let mut put = |k: &str, r: Result<usize, FwError>, b: &[u8; 4]| {
            let _ = match r { Ok(n) if n >= 4 => write!(s, "{}={} ", k, le32(b, 0)), _ => write!(s, "{}=- ", k) };
        };
        for (k, c) in [("pm", cmd::GET_PM), ("beacon", cmd::GET_BCNPRD), ("dtim", cmd::GET_DTIMPRD)] {
            let mut b = [0u8; 4];
            let r = self.fw.cmd_get(c, &mut b);
            put(k, r, &b);
        }
        for k in ["allmulti", "arpoe", "arp_ol", "ndoe", "btc_mode", "bcn_timeout", "roam_off"] {
            let mut b = [0u8; 4];
            let r = self.fw.iovar_get(k, &mut b);
            put(k, r, &b);
        }
        s.truncate(s.trim_end().len());
        s
    }

    /// The `roam` knob, as Linux' `brcmf_dongle_roam`.
    fn apply_roam(&mut self) {
        let off = match self.opts.roam { Roam::Auto => return, Roam::Off => true, Roam::Linux => false };
        let pair = |v: u32| { let mut b = [0u8; 8]; b[..4].copy_from_slice(&v.to_le_bytes()); b[4..].copy_from_slice(&BAND_ALL.to_le_bytes()); b };
        let r = [
            ("bcn_timeout", self.iovar_u32("bcn_timeout", if off { BCN_TIMEOUT_ROAM_OFF } else { BCN_TIMEOUT_ROAM_ON })),
            ("roam_off", self.iovar_u32("roam_off", off as u32)),
            ("roam trigger", self.fw.cmd_set(cmd::SET_ROAM_TRIGGER, &pair(ROAM_TRIGGER_DBM as u32))),
            ("roam delta", self.fw.cmd_set(cmd::SET_ROAM_DELTA, &pair(ROAM_DELTA_DB))),
        ];
        for (what, r) in r {
            if let Err(e) = r { self.log(&alloc::format!("{} refused: {:?}", what, e)); }
        }
    }

    /// The firmware's own receive counters for the AP, signal and roaming thresholds, read on request
    /// (`brcmfctl rxstat`). "-" is a value the firmware does not give.
    pub fn fw_rx_line(&mut self) -> alloc::string::String {
        use core::fmt::Write;
        let mut s = alloc::format!("at_ms={} rssi={}", (self.env.now_ms)(),
            self.rssi().map_or_else(|| alloc::string::String::from("-"), |v| alloc::format!("{}", v)));
        for (k, c) in [("roam_trigger", cmd::GET_ROAM_TRIGGER), ("roam_delta", cmd::GET_ROAM_DELTA)] {
            // int value, int band: the band of the current channel is asked for in both places.
            let band = if self.last.as_ref().map_or(false, |l| l.channel > 14) { 1u32 } else { 2 };
            let mut b = [0u8; 8];
            b[..4].copy_from_slice(&band.to_le_bytes());
            b[4..].copy_from_slice(&band.to_le_bytes());
            let _ = match self.fw.cmd_get(c, &mut b) {
                Ok(n) if n >= 4 => write!(s, " {}={}", k, le32(&b, 0) as i32),
                _ => write!(s, " {}=-", k),
            };
        }
        // brcmf_pktcnt_le: rx good, rx bad, tx good, tx bad, others' frames.
        let mut b = [0u8; 20];
        let _ = match self.fw.cmd_get(cmd::GET_PKTCNTS, &mut b) {
            Ok(n) if n >= 8 => write!(s, " rx_good={} rx_bad={}", le32(&b, 0), le32(&b, 4)),
            _ => write!(s, " rx_good=- rx_bad=-"),
        };
        // brcmf_sta_info_le of the AP, version 3 and later.
        let mut b = [0u8; 512];
        b[..6].copy_from_slice(&self.rx.bssid);
        let r = if self.connected { self.fw.iovar_get("sta_info", &mut b) } else { Err(FwError::Status(-1)) };
        let _ = match r {
            Ok(n) if n >= 84 && le16(&b, 0) >= 3 && le32(&b, 8) & STA_SCBSTATS != 0 =>
                write!(s, " rx_ucast={} rx_mcast={} decrypt_ok={} decrypt_fail={}", le32(&b, 60), le32(&b, 64), le32(&b, 76), le32(&b, 80)),
            _ => write!(s, " rx_ucast=- rx_mcast=- decrypt_ok=- decrypt_fail=-"),
        };
        s
    }

    /// Group-addressed frames that reached the driver, and what was lost before it, by cause.
    pub fn group_rx_line(&self) -> alloc::string::String {
        use core::fmt::Write;
        let r = &self.rx;
        let mut s = alloc::format!("group {} group6 {} ra {} ra_unicast {} roams {} roam_fails {}",
            r.group, r.group6, r.ra_group, r.ra_unicast, r.roams, r.roam_fails);
        if let Some(b) = self.fw.bus_rx() {
            let _ = write!(s, " bus: frames {} seq_gaps {} glom {} bad_header {} aborted {} refused {} bad_bcdc {} no_room {} event_type {}",
                b.frames, b.seq_gaps, b.glom, b.bad_header, b.aborted, b.refused, b.bad_bcdc, b.no_room, b.event_type);
        }
        s.push_str(" ra_ms");
        for t in &r.ra_ms { let _ = write!(s, " {}", t); }
        s
    }

    /// Next received data frame.
    pub fn take_rx(&mut self) -> Option<Vec<u8>> { self.rx.rx.pop_front() }

    /// RSSI of the associated BSS (dBm).
    pub fn rssi(&mut self) -> Option<i8> {
        if !self.connected { return None; }
        let mut b = [0u8; 10];
        match self.fw.cmd_get(cmd::GET_RSSI, &mut b) {
            Ok(n) if n >= 4 => Some((le32(&b, 0) as i32).clamp(-128, 0) as i8),
            _ => None,
        }
    }

    /// Current TX rate in kbit/s (the firmware reports 500 kbit/s units).
    pub fn rate_kbps(&mut self) -> u32 {
        let mut b = [0u8; 4];
        match self.fw.cmd_get(cmd::GET_RATE, &mut b) { Ok(4) => le32(&b, 0).saturating_mul(500), _ => 0 }
    }

    /// Soft radio switch (WLC_UP / WLC_DOWN).
    pub fn set_radio(&mut self, on: bool) -> Result<(), FwError> {
        if !on && self.connected { let _ = self.disconnect(); }
        self.set_u32(if on { cmd::UP } else { cmd::DOWN }, 1)?;
        self.radio_on = on;
        // As Linux does each time the interface is opened: the firmware need not keep it over DOWN.
        if on { self.accept_groups(); }
        Ok(())
    }
    pub fn radio_on(&self) -> bool { self.radio_on }
}

/// `brcmf_scb_val_le`: reason + peer.
pub fn scb_val(reason: u32, ea: [u8; 6]) -> [u8; 10] {
    let mut b = [0u8; 10];
    b[0..4].copy_from_slice(&reason.to_le_bytes());
    b[4..10].copy_from_slice(&ea);
    b
}

// ── bring-up and control helpers (shared with brcmf_boot / netdev; host-tested) ──

/// `xx:xx:xx:xx:xx:xx` (or `-` separated) as a usable unicast MAC.
pub fn parse_mac(s: &str) -> Option<[u8; 6]> {
    let mut m = [0u8; 6];
    let mut n = 0;
    for part in s.split(|c| c == ':' || c == '-') {
        if n == 6 || part.len() != 2 { return None; }
        m[n] = u8::from_str_radix(part, 16).ok()?;
        n += 1;
    }
    let usable = n == 6 && m[0] & 1 == 0 && m.iter().any(|&b| b != 0) && m.iter().any(|&b| b != 0xff);
    if usable { Some(m) } else { None }
}

/// The Pi's Wi-Fi MAC from its Ethernet MAC: NIC part + 1 (what the Pi
/// firmware assigns; same rule as `bcm2712_otp::wifi_from_eth`).
pub fn wifi_from_eth(e: &[u8; 6]) -> [u8; 6] {
    let nic = (((e[3] as u32) << 16) | ((e[4] as u32) << 8) | e[5] as u32).wrapping_add(1) & 0xff_ffff;
    [e[0], e[1], e[2], (nic >> 16) as u8, (nic >> 8) as u8, nic as u8]
}

/// Wi-Fi MAC from the kernel command line: `brcmf.mac=` as given, else the
/// Pi firmware's `smsc95xx.macaddr=` (the board Ethernet MAC) + 1. Unlike the
/// DTB's `local-mac-address`, the command line survives a kexec
/// (`--reuse-cmdline`); the kexec'd kernel gets a synthetic DTB without the
/// Wi-Fi node.
pub fn mac_from_cmdline(cmdline: &str) -> Option<([u8; 6], &'static str)> {
    let val = |k: &str| cmdline.split_ascii_whitespace().filter_map(|t| t.strip_prefix(k).and_then(|r| r.strip_prefix('='))).last();
    if let Some(m) = val("brcmf.mac").and_then(parse_mac) { return Some((m, "cmdline brcmf.mac")); }
    val("smsc95xx.macaddr").and_then(parse_mac).map(|e| (wifi_from_eth(&e), "cmdline smsc95xx.macaddr+1"))
}

/// One `/etc/brcmf.ctl` command (`seq=<n>` tokens from `brcmfctl` ignored).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CtlCmd<'a> {
    Status,
    Scan,
    /// `join [knobs..] [ssid=<rest of line>]`: ssid None = the wifi.conf
    /// network; knobs as in [`JoinOpts::apply`] (they persist).
    Join { ssid: Option<&'a str>, knobs: alloc::vec::Vec<&'a str> },
    Diag(usize),
    /// `rxstat`: read the firmware's receive counters.
    RxStat,
    /// `retry [knobs]`: the knob words, `seq=` dropped.
    Retry(alloc::vec::Vec<&'a str>),
    /// Anything else (peek/poke, unknown): the command word.
    Other(&'a str),
}

pub fn parse_ctl(text: &str) -> CtlCmd<'_> {
    let mut words = text.split_ascii_whitespace().filter(|w| !w.starts_with("seq="));
    let cmd = words.next().unwrap_or("");
    match cmd {
        "" | "status" => CtlCmd::Status,
        "scan" => CtlCmd::Scan,
        "join" => {
            // Knob words come before `ssid=`, which takes the rest of the line.
            let head = text.find("ssid=").map_or(text, |i| &text[..i]);
            let knobs = head.split_ascii_whitespace().filter(|w| !w.starts_with("seq=")).skip(1).collect();
            CtlCmd::Join { ssid: text.find("ssid=").map(|i| text[i + 5..].trim()).filter(|s| !s.is_empty()), knobs }
        }
        "diag" => CtlCmd::Diag(words.find_map(|w| w.strip_prefix("lines=")).and_then(|v| v.parse().ok()).unwrap_or(32)),
        "rxstat" => CtlCmd::RxStat,
        "retry" => CtlCmd::Retry(words.collect()),
        other => CtlCmd::Other(other),
    }
}

/// The words of `retry` that `set` (key, value) does not take. Asked before the running driver
/// is stopped: a refused `retry` must leave the link as it is.
pub fn bad_knobs<'a>(words: &[&'a str], mut set: impl FnMut(&str, &str) -> bool) -> Vec<&'a str> {
    words.iter().copied().filter(|w| !w.split_once('=').map_or(false, |(k, v)| set(k, v))).collect()
}

impl<F: Fwil> Brcmf<F> {
    /// One status line of driver counters and the last few firmware events
    /// (`type/status/reason`), for /proc/net/nic and `brcmfctl status`.
    pub fn counters_line(&self) -> alloc::string::String {
        use core::fmt::Write;
        let s = &self.stats;
        let r = &self.rx;
        let mut out = alloc::format!("scans {} joins {} join_fails {} link_downs {} events {} bad_events {} if_events {} rx_frames {} rx_dropped {} tx {} tx_err {}",
            s.scans, s.joins, s.join_fails, s.link_downs, r.events, r.bad_events, r.if_events, r.rx_frames, r.rx_dropped,
            s.tx_frames, s.tx_errors);
        out.push_str(&alloc::format!(" eapol_rx {} eapol_tx {} handshake {}", s.eapol_rx, s.eapol_tx, self.sup_used));
        if !r.recent.is_empty() {
            out.push_str(" recent");
            for (t, st, rs) in r.recent.iter().rev().take(8) { let _ = write!(out, " {}/{}/{}", t, st, rs); }
        }
        out
    }
}

// ── data-path bisection knob (lane piwedge) ────────────────────────────────

/// `dp=on`: normal. `dp=off`: keep the association but never raise wifi0's
/// carrier (received data is drained from the bus and dropped, nothing is
/// sent). `dp=rx`: carrier up and frames delivered, but every transmit is
/// dropped (no DHCP/ARP leaves the box).
pub const DP_ON: u8 = 0;
pub const DP_OFF: u8 = 1;
pub const DP_RX: u8 = 2;

/// Parses `dp <on|off|rx> [yield|noyield]` (ctl) or `dp=<..>` (cmdline form).
/// `yield` makes the manager loop sleep 1 ms on every pass. Returns
/// (mode, yield change), or None if `text` is not a dp command.
pub fn parse_dp(text: &str) -> Option<(Option<u8>, Option<bool>)> {
    // brcmfctl prefixes a `seq=<n>` token; `dp=off,yield` is the cmdline form.
    let mut words = text.split_ascii_whitespace().filter(|w| !w.starts_with("seq="))
        .flat_map(|w| w.split(|c: char| c == ',' || c == '=')).filter(|w| !w.is_empty());
    if words.next() != Some("dp") { return None; }
    let mut mode = None;
    let mut y = None;
    for w in words {
        match w {
            "on" => mode = Some(DP_ON),
            "off" => mode = Some(DP_OFF),
            "rx" => mode = Some(DP_RX),
            "yield" => y = Some(true),
            "noyield" => y = Some(false),
            _ => return None,
        }
    }
    Some((mode, y))
}

/// Bytes of each frame `dump` prints.
pub const DUMP_BYTES: usize = 64;
/// Most frames one `dump` arms.
pub const DUMP_MAX: u32 = 64;

/// Parses `dump [N]` (ctl, after an optional `seq=` token): hex-dump the next
/// N received data frames (default 8, at most [`DUMP_MAX`]) to the kernel log.
pub fn parse_dump(text: &str) -> Option<u32> {
    let mut words = text.split_ascii_whitespace().filter(|w| !w.starts_with("seq="));
    if words.next()? != "dump" { return None; }
    let n = match words.next() { Some(w) => w.parse::<u32>().ok()?, None => 8 };
    Some(n.min(DUMP_MAX))
}

/// One `dump` line: `rxdump <idx> len <L> <hex of the first DUMP_BYTES>`.
/// `parse_dump_line` reads it back (host replay tests).
pub fn fmt_dump_line(idx: u32, frame: &[u8]) -> alloc::string::String {
    let mut s = alloc::format!("rxdump {} len {} ", idx, frame.len());
    for b in frame.iter().take(DUMP_BYTES) {
        let d = b"0123456789abcdef";
        s.push(d[(b >> 4) as usize] as char);
        s.push(d[(b & 15) as usize] as char);
    }
    s
}

/// Inverse of [`fmt_dump_line`] (accepts the `[brcmf] ` log prefix):
/// (full length, captured bytes).
pub fn parse_dump_line(line: &str) -> Option<(usize, Vec<u8>)> {
    let i = line.find("rxdump ")?;
    let mut w = line[i..].split_ascii_whitespace();
    w.next()?; w.next()?;
    if w.next()? != "len" { return None; }
    let len = w.next()?.parse().ok()?;
    let hex = w.next().unwrap_or("");
    if hex.len() % 2 != 0 { return None; }
    let bytes = (0..hex.len() / 2).map(|k| u8::from_str_radix(&hex[2 * k..2 * k + 2], 16).ok()).collect::<Option<Vec<u8>>>()?;
    Some((len, bytes))
}

pub fn dp_mode_name(m: u8) -> &'static str {
    match m { DP_OFF => "off", DP_RX => "rx", _ => "on" }
}

#[cfg(test)]
mod dp_tests {
    use super::*;
    #[test]
    fn dp_knob_parses() {
        assert_eq!(parse_dp("dp off"), Some((Some(DP_OFF), None)));
        assert_eq!(parse_dp("dp=rx"), Some((Some(DP_RX), None)));
        assert_eq!(parse_dp("dp on yield"), Some((Some(DP_ON), Some(true))));
        assert_eq!(parse_dp("dp=off,yield"), Some((Some(DP_OFF), Some(true))));
        assert_eq!(parse_dp("dp noyield"), Some((None, Some(false))));
        assert_eq!(parse_dp("dp"), Some((None, None)));
        assert_eq!(parse_dp("dp bogus"), None);
        assert_eq!(parse_dp("diag"), None);
        assert_eq!(parse_dp("dpx off"), None);
        assert_eq!(parse_dp("seq=3.1234 dp off"), Some((Some(DP_OFF), None)));
        assert_eq!(parse_dp("seq=4.9 dp rx yield"), Some((Some(DP_RX), Some(true))));
        assert_eq!(parse_dp("seq=5.1 diag"), None);
    }
}

/// "id:len" of each element, for logs.
fn ie_list(b: &[u8]) -> alloc::string::String {
    let mut o = alloc::string::String::new();
    let mut i = 0;
    while i + 2 <= b.len() {
        let n = b[i + 1] as usize;
        o.push_str(&alloc::format!("{}:{} ", b[i], n));
        i += 2 + n;
    }
    o
}
