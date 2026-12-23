//! Station-side IEEE 802.11 frame handling for the iwlwifi driver.
//!
//! The driver builds and parses these frames itself rather than relying on
//! the firmware's MLME: scan results (beacons and probe responses, 802.11-2016
//! clauses 9.3.3.3 / 9.3.3.11), open-system authentication (9.3.3.12),
//! (re)association (9.3.3.6 - 9.3.3.8), deauthentication and disassociation
//! (9.3.3.13 / 9.3.3.5), and the data path conversion between 802.11 data
//! MPDUs (clause 9.3.2) and Ethernet II frames, including RFC 1042 / 802.1H
//! LLC/SNAP encapsulation and A-MSDU de-aggregation (9.3.2.2).
//!
//! Everything here is pure computation over byte slices: no hardware access,
//! no unsafe code, no floating point. Every parser bounds-checks its input
//! and returns `None` (or an empty result) on malformed or truncated frames
//! instead of panicking. Frames handled are MPDUs without the trailing FCS.

use alloc::string::String;
use alloc::vec::Vec;

/// Frame Control field: type/subtype values and flag bits.
///
/// Follows the Linux convention: the field is the little-endian `u16` of the
/// first two frame bytes, the type mask is `0x000c` and the subtype mask is
/// `0x00f0`. The `STYPE_*` values include the type bits (`fc & 0x00fc`).
pub mod fc {
    pub const TYPE_MASK: u16 = 0x000c;
    pub const STYPE_MASK: u16 = 0x00fc;

    pub const TYPE_MGMT: u16 = 0x0000;
    pub const TYPE_CTL: u16 = 0x0004;
    pub const TYPE_DATA: u16 = 0x0008;

    pub const STYPE_ASSOC_REQ: u16 = 0x0000;
    pub const STYPE_ASSOC_RESP: u16 = 0x0010;
    pub const STYPE_REASSOC_RESP: u16 = 0x0030;
    pub const STYPE_PROBE_REQ: u16 = 0x0040;
    pub const STYPE_PROBE_RESP: u16 = 0x0050;
    pub const STYPE_BEACON: u16 = 0x0080;
    pub const STYPE_DISASSOC: u16 = 0x00a0;
    pub const STYPE_AUTH: u16 = 0x00b0;
    pub const STYPE_DEAUTH: u16 = 0x00c0;
    pub const STYPE_ACTION: u16 = 0x00d0;

    pub const STYPE_DATA: u16 = 0x0008;
    pub const STYPE_NULLFUNC: u16 = 0x0048;
    pub const STYPE_QOS_DATA: u16 = 0x0088;
    pub const STYPE_QOS_NULLFUNC: u16 = 0x00c8;

    pub const TO_DS: u16 = 0x0100;
    pub const FROM_DS: u16 = 0x0200;
    pub const MORE_FRAG: u16 = 0x0400;
    pub const RETRY: u16 = 0x0800;
    pub const PWR_MGT: u16 = 0x1000;
    pub const MORE_DATA: u16 = 0x2000;
    pub const PROTECTED: u16 = 0x4000;
    pub const ORDER: u16 = 0x8000;
}

/// Capability Information bits (9.4.1.4).
pub const CAP_ESS: u16 = 0x0001;
pub const CAP_PRIVACY: u16 = 0x0010;

/// Information element ids used here.
const IE_SSID: u8 = 0;
const IE_RATES: u8 = 1;
const IE_DS_PARAMS: u8 = 3;
const IE_TIM: u8 = 5;
const IE_RSN: u8 = 48;
const IE_ERP: u8 = 42;
const IE_HT_CAPS: u8 = 45;
const IE_EXT_RATES: u8 = 50;
const IE_HT_OP: u8 = 61;
const IE_VHT_CAPS: u8 = 191;
const IE_VENDOR: u8 = 221;

/// Cipher / AKM suite selectors as big-endian `u32` of OUI || type.
const SUITE_CCMP: u32 = 0x000f_ac04;
pub const SUITE_TKIP: u32 = 0x000f_ac02;
const AKM_8021X: u32 = 0x000f_ac01;
const AKM_PSK: u32 = 0x000f_ac02;
const AKM_PSK_SHA256: u32 = 0x000f_ac06;
const AKM_SAE: u32 = 0x000f_ac08;

const BROADCAST: [u8; 6] = [0xff; 6];
const MGMT_HDR_LEN: usize = 24;
const LLC_SNAP_RFC1042: [u8; 6] = [0xaa, 0xaa, 0x03, 0x00, 0x00, 0x00];
const LLC_SNAP_BRIDGE_TUNNEL: [u8; 6] = [0xaa, 0xaa, 0x03, 0x00, 0x00, 0xf8];

// ---------------------------------------------------------------------------
// Frame control and header accessors
// ---------------------------------------------------------------------------

/// Frame Control of a frame, or `None` if shorter than two bytes.
pub fn frame_control(frame: &[u8]) -> Option<u16> {
    let b = frame.get(0..2)?;
    Some(u16::from_le_bytes([b[0], b[1]]))
}

pub fn is_mgmt(fc: u16) -> bool {
    fc & fc::TYPE_MASK == fc::TYPE_MGMT
}

pub fn is_data(fc: u16) -> bool {
    fc & fc::TYPE_MASK == fc::TYPE_DATA
}

/// Type and subtype bits of a Frame Control value (`fc & 0x00fc`).
pub fn subtype(fc: u16) -> u16 {
    fc & fc::STYPE_MASK
}

/// 802.11 MAC header length implied by `fc`: 24 bytes, 30 with Address 4
/// (ToDS and FromDS both set), +2 for QoS Control, +4 for HT Control when
/// the Order bit is set on a QoS data frame.
pub fn hdr_len(fc: u16) -> usize {
    let mut len = 24;
    if is_data(fc) {
        if fc & fc::TO_DS != 0 && fc & fc::FROM_DS != 0 {
            len += 6;
        }
        if fc & 0x0080 != 0 {
            len += 2;
            if fc & fc::ORDER != 0 {
                len += 4;
            }
        }
    }
    len
}

fn mac_at(frame: &[u8], off: usize) -> Option<[u8; 6]> {
    let b = frame.get(off..off + 6)?;
    let mut m = [0u8; 6];
    m.copy_from_slice(b);
    Some(m)
}

pub fn addr1(frame: &[u8]) -> Option<[u8; 6]> {
    mac_at(frame, 4)
}

pub fn addr2(frame: &[u8]) -> Option<[u8; 6]> {
    mac_at(frame, 10)
}

pub fn addr3(frame: &[u8]) -> Option<[u8; 6]> {
    mac_at(frame, 16)
}

/// Sequence Control field (fragment number in bits 0-3, sequence in 4-15).
pub fn seq_ctrl(frame: &[u8]) -> Option<u16> {
    let b = frame.get(22..24)?;
    Some(u16::from_le_bytes([b[0], b[1]]))
}

fn rd16(b: &[u8], off: usize) -> Option<u16> {
    let s = b.get(off..off + 2)?;
    Some(u16::from_le_bytes([s[0], s[1]]))
}

fn rd32be(b: &[u8], off: usize) -> Option<u32> {
    let s = b.get(off..off + 4)?;
    Some(u32::from_be_bytes([s[0], s[1], s[2], s[3]]))
}

// ---------------------------------------------------------------------------
// Information elements
// ---------------------------------------------------------------------------

/// Iterator over the information elements of a frame body.
pub struct IeIter<'a> {
    rest: &'a [u8],
}

impl<'a> Iterator for IeIter<'a> {
    type Item = (u8, &'a [u8]);

    fn next(&mut self) -> Option<Self::Item> {
        if self.rest.len() < 2 {
            self.rest = &[];
            return None;
        }
        let id = self.rest[0];
        let len = self.rest[1] as usize;
        if self.rest.len() < 2 + len {
            // Truncated element: stop here.
            self.rest = &[];
            return None;
        }
        let data = &self.rest[2..2 + len];
        self.rest = &self.rest[2 + len..];
        Some((id, data))
    }
}

/// Iterate `(id, data)` over the IEs of `body`, stopping at the first
/// truncated element.
pub fn ies(body: &[u8]) -> IeIter<'_> {
    IeIter { rest: body }
}

/// Data of the first IE with the given id.
pub fn find_ie(body: &[u8], id: u8) -> Option<&[u8]> {
    ies(body).find(|(i, _)| *i == id).map(|(_, d)| d)
}

/// Data of the first vendor-specific IE (id 221) whose OUI and OUI type
/// match `oui_type` (e.g. `[0x00, 0x50, 0xf2, 0x01]` for WPA1). The returned
/// slice is the data following the four OUI/type bytes.
pub fn find_vendor_ie<'a>(body: &'a [u8], oui_type: [u8; 4]) -> Option<&'a [u8]> {
    ies(body)
        .find(|(i, d)| *i == IE_VENDOR && d.len() >= 4 && d[0..4] == oui_type)
        .map(|(_, d)| &d[4..])
}

// ---------------------------------------------------------------------------
// RSN
// ---------------------------------------------------------------------------

/// Parsed RSN information element (9.4.2.24).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RsnInfo {
    pub version: u16,
    pub group: u32,
    pub pairwise: Vec<u32>,
    pub akm: Vec<u32>,
    pub caps: u16,
}

fn rd_suites(d: &[u8], off: &mut usize) -> Option<Vec<u32>> {
    let n = rd16(d, *off)? as usize;
    *off += 2;
    let mut v = Vec::new();
    for _ in 0..n {
        v.push(rd32be(d, *off)?);
        *off += 4;
    }
    Some(v)
}

/// Parse the data of an RSN IE (after id/length). Absent optional fields take
/// the spec defaults: group CCMP, pairwise CCMP, AKM 802.1X. A field that is
/// present but truncated makes the whole element invalid.
pub fn parse_rsn(ie_data: &[u8]) -> Option<RsnInfo> {
    let version = rd16(ie_data, 0)?;
    let mut off = 2;
    let mut info = RsnInfo {
        version,
        group: SUITE_CCMP,
        pairwise: alloc::vec![SUITE_CCMP],
        akm: alloc::vec![AKM_8021X],
        caps: 0,
    };
    if off == ie_data.len() {
        return Some(info);
    }
    info.group = rd32be(ie_data, off)?;
    off += 4;
    if off == ie_data.len() {
        return Some(info);
    }
    info.pairwise = rd_suites(ie_data, &mut off)?;
    if off == ie_data.len() {
        return Some(info);
    }
    info.akm = rd_suites(ie_data, &mut off)?;
    if let Some(c) = rd16(ie_data, off) {
        info.caps = c;
    }
    Some(info)
}

// ---------------------------------------------------------------------------
// Beacon / probe response
// ---------------------------------------------------------------------------

/// A basic service set discovered by scanning.
#[derive(Clone, Debug)]
pub struct Bss {
    pub bssid: [u8; 6],
    pub ssid: Vec<u8>,
    pub channel: u8,
    pub beacon_interval: u16,
    pub capability: u16,
    pub tsf: u64,
    /// Supported Rates + Extended Supported Rates, raw (basic bit kept).
    pub rates: Vec<u8>,
    pub rsn: Option<RsnInfo>,
    pub wpa1: bool,
    pub ht: bool,
    pub vht: bool,
    pub dtim_period: u8,
    /// ERP element flags (bit 1 Use_Protection, bit 2 Barker preamble);
    /// None without one (5 GHz, 802.11b-only).
    pub erp: Option<u8>,
    /// Filled in by the caller; parsing leaves it 0.
    pub rssi: i8,
    /// The information elements as received (WMM / HT details are parsed
    /// from these by `wifi_ht` when associating).
    pub ies: Vec<u8>,
}

/// Parse a full beacon or probe-response MPDU (header + body, no FCS).
/// Channel comes from the DS Parameter Set IE, else the HT Operation primary
/// channel, else `rx_channel`.
pub fn parse_beacon(frame: &[u8], rx_channel: u8) -> Option<Bss> {
    let fcv = frame_control(frame)?;
    if !is_mgmt(fcv) {
        return None;
    }
    let st = subtype(fcv);
    if st != fc::STYPE_BEACON && st != fc::STYPE_PROBE_RESP {
        return None;
    }
    let bssid = addr3(frame)?;
    let fixed = frame.get(MGMT_HDR_LEN..MGMT_HDR_LEN + 12)?;
    let mut tsf_b = [0u8; 8];
    tsf_b.copy_from_slice(&fixed[0..8]);
    let tsf = u64::from_le_bytes(tsf_b);
    let beacon_interval = u16::from_le_bytes([fixed[8], fixed[9]]);
    let capability = u16::from_le_bytes([fixed[10], fixed[11]]);
    let body = &frame[MGMT_HDR_LEN + 12..];

    let mut bss = Bss {
        bssid,
        ssid: Vec::new(),
        channel: rx_channel,
        beacon_interval,
        capability,
        tsf,
        rates: Vec::new(),
        rsn: None,
        wpa1: false,
        ht: false,
        vht: false,
        dtim_period: 0,
        erp: None,
        rssi: 0,
        ies: body.to_vec(),
    };
    let mut have_ssid = false;
    let mut ds_chan: Option<u8> = None;
    let mut ht_chan: Option<u8> = None;
    for (id, d) in ies(body) {
        match id {
            IE_SSID => {
                if !have_ssid {
                    bss.ssid = d.to_vec();
                    have_ssid = true;
                }
            }
            IE_RATES | IE_EXT_RATES => bss.rates.extend_from_slice(d),
            IE_DS_PARAMS => {
                if let Some(&c) = d.first() {
                    ds_chan.get_or_insert(c);
                }
            }
            IE_TIM => {
                if d.len() >= 2 {
                    bss.dtim_period = d[1];
                }
            }
            IE_HT_CAPS => bss.ht = true,
            IE_ERP => {
                if let Some(&e) = d.first() {
                    bss.erp.get_or_insert(e);
                }
            }
            IE_HT_OP => {
                if let Some(&c) = d.first() {
                    ht_chan.get_or_insert(c);
                }
            }
            IE_VHT_CAPS => bss.vht = true,
            IE_RSN => {
                if bss.rsn.is_none() {
                    bss.rsn = parse_rsn(d);
                }
            }
            IE_VENDOR => {
                if d.len() >= 4 && d[0..4] == [0x00, 0x50, 0xf2, 0x01] {
                    bss.wpa1 = true;
                }
            }
            _ => {}
        }
    }
    if let Some(c) = ds_chan.or(ht_chan) {
        bss.channel = c;
    }
    Some(bss)
}

/// Short human-readable security classification of a BSS.
pub fn security_summary(b: &Bss) -> &'static str {
    if let Some(r) = &b.rsn {
        let has = |s: u32| r.akm.contains(&s);
        let psk = has(AKM_PSK) || has(AKM_PSK_SHA256) || has(0x000f_ac04);
        let sae = has(AKM_SAE) || has(0x000f_ac09);
        let eap = has(AKM_8021X) || has(0x000f_ac03) || has(0x000f_ac05);
        return if psk && sae {
            "WPA2/WPA3-PSK"
        } else if sae {
            "WPA3-SAE"
        } else if psk {
            "WPA2-PSK"
        } else if eap {
            "WPA2-EAP"
        } else {
            "WPA2"
        };
    }
    if b.wpa1 {
        "WPA"
    } else if b.capability & CAP_PRIVACY != 0 {
        "WEP"
    } else {
        "open"
    }
}

/// True when the BSS can be joined with WPA2-PSK + CCMP: an RSN IE with a
/// PSK AKM, CCMP among the pairwise ciphers and CCMP as group cipher.
/// Transition-mode networks advertising PSK next to SAE qualify.
pub fn supports_wpa2_psk_ccmp(b: &Bss) -> bool {
    match &b.rsn {
        Some(r) => {
            (r.akm.contains(&AKM_PSK) || r.akm.contains(&AKM_PSK_SHA256))
                && r.pairwise.contains(&SUITE_CCMP)
                // Group TKIP (WPA/WPA2 mixed mode) is received with a
                // firmware TKIP key; pairwise stays CCMP.
                && (r.group == SUITE_CCMP || r.group == SUITE_TKIP)
        }
        None => false,
    }
}

/// Printable rendering of an SSID: printable ASCII kept, everything else as
/// `\xNN`; an empty SSID is shown as `<hidden>`.
pub fn ssid_display(ssid: &[u8]) -> String {
    if ssid.is_empty() {
        return String::from("<hidden>");
    }
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut s = String::new();
    for &c in ssid {
        if (0x20..0x7f).contains(&c) {
            s.push(c as char);
        } else {
            s.push_str("\\x");
            s.push(HEX[(c >> 4) as usize] as char);
            s.push(HEX[(c & 0xf) as usize] as char);
        }
    }
    s
}

// ---------------------------------------------------------------------------
// Management frame builders / parsers
// ---------------------------------------------------------------------------

fn mgmt_header(out: &mut Vec<u8>, fcv: u16, da: &[u8; 6], sa: &[u8; 6], bssid: &[u8; 6]) {
    out.extend_from_slice(&fcv.to_le_bytes());
    out.extend_from_slice(&[0, 0]); // duration
    out.extend_from_slice(da);
    out.extend_from_slice(sa);
    out.extend_from_slice(bssid);
    out.extend_from_slice(&[0, 0]); // sequence control
}

fn push_ie(out: &mut Vec<u8>, id: u8, data: &[u8]) {
    let n = data.len().min(255);
    out.push(id);
    out.push(n as u8);
    out.extend_from_slice(&data[..n]);
}

/// SSID, Supported Rates (first 8) and Extended Supported Rates (rest).
fn push_ssid_and_rates(out: &mut Vec<u8>, ssid: &[u8], rates: &[u8]) {
    push_ie(out, IE_SSID, &ssid[..ssid.len().min(32)]);
    if !rates.is_empty() {
        let split = rates.len().min(8);
        push_ie(out, IE_RATES, &rates[..split]);
        if rates.len() > split {
            push_ie(out, IE_EXT_RATES, &rates[split..]);
        }
    }
}

/// Open-system authentication request: algorithm 0, sequence 1, status 0.
pub fn build_auth_open(bssid: &[u8; 6], own: &[u8; 6]) -> Vec<u8> {
    let mut v = Vec::with_capacity(30);
    mgmt_header(&mut v, fc::STYPE_AUTH, bssid, own, bssid);
    v.extend_from_slice(&0u16.to_le_bytes());
    v.extend_from_slice(&1u16.to_le_bytes());
    v.extend_from_slice(&0u16.to_le_bytes());
    v
}

/// Authentication frame carrying `body` (algorithm, sequence, status and the
/// rest, as `wifi_sae` builds it) from `own` to the AP: SAE commit / confirm.
pub fn build_auth_frame(bssid: &[u8; 6], own: &[u8; 6], body: &[u8]) -> Vec<u8> {
    let mut v = Vec::with_capacity(24 + body.len());
    mgmt_header(&mut v, fc::STYPE_AUTH, bssid, own, bssid);
    v.extend_from_slice(body);
    v
}

/// The body of an Authentication frame (everything after the MAC header),
/// the input of `wifi_sae::parse_auth`.
pub fn auth_body(frame: &[u8]) -> Option<&[u8]> {
    let fcv = frame_control(frame)?;
    if !is_mgmt(fcv) || subtype(fcv) != fc::STYPE_AUTH || frame.len() < MGMT_HDR_LEN + 6 { return None; }
    Some(&frame[MGMT_HDR_LEN..])
}

/// SA Query action frame (category 8) to the AP; `response` false = request.
pub fn build_sa_query(bssid: &[u8; 6], own: &[u8; 6], response: bool, transaction: u16) -> Vec<u8> {
    let mut v = Vec::with_capacity(28);
    mgmt_header(&mut v, fc::STYPE_ACTION, bssid, own, bssid);
    v.extend_from_slice(&[8, response as u8]);
    v.extend_from_slice(&transaction.to_le_bytes());
    v
}

/// The AP's SA Query request (transaction id) in an action frame, if it is one.
pub fn parse_sa_query_request(frame: &[u8]) -> Option<u16> {
    let fcv = frame_control(frame)?;
    if !is_mgmt(fcv) || subtype(fcv) != fc::STYPE_ACTION || frame.len() < MGMT_HDR_LEN + 4 { return None; }
    let b = &frame[MGMT_HDR_LEN..];
    if b[0] == 8 && b[1] == 0 { Some(u16::from_le_bytes([b[2], b[3]])) } else { None }
}

/// Whether the information elements carry an RSN Extension element (id 244)
/// with the SAE hash-to-element capability (bit 5 of its first octet).
pub fn rsnx_h2e(ies: &[u8]) -> bool {
    let mut i = 0;
    while i + 2 <= ies.len() {
        let (id, n) = (ies[i], ies[i + 1] as usize);
        if i + 2 + n > ies.len() { return false; }
        if id == 244 && n >= 1 { return ies[i + 2] & 0x20 != 0; }
        i += 2 + n;
    }
    false
}

/// Fixed fields of an Authentication frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Auth {
    pub alg: u16,
    pub seq: u16,
    pub status: u16,
}

pub fn parse_auth(frame: &[u8]) -> Option<Auth> {
    let fcv = frame_control(frame)?;
    if !is_mgmt(fcv) || subtype(fcv) != fc::STYPE_AUTH {
        return None;
    }
    Some(Auth {
        alg: rd16(frame, MGMT_HDR_LEN)?,
        seq: rd16(frame, MGMT_HDR_LEN + 2)?,
        status: rd16(frame, MGMT_HDR_LEN + 4)?,
    })
}

/// Association Request: capability, listen interval, SSID, Supported Rates
/// (first 8), Extended Supported Rates (rest), then the RSN IE and any extra
/// IEs appended verbatim.
#[allow(clippy::too_many_arguments)]
pub fn build_assoc_req(
    bssid: &[u8; 6],
    own: &[u8; 6],
    capability: u16,
    listen_interval: u16,
    ssid: &[u8],
    rates: &[u8],
    rsn_ie: Option<&[u8]>,
    extra_ies: Option<&[u8]>,
) -> Vec<u8> {
    let mut v = Vec::with_capacity(64 + ssid.len() + rates.len());
    mgmt_header(&mut v, fc::STYPE_ASSOC_REQ, bssid, own, bssid);
    v.extend_from_slice(&capability.to_le_bytes());
    v.extend_from_slice(&listen_interval.to_le_bytes());
    push_ssid_and_rates(&mut v, ssid, rates);
    if let Some(r) = rsn_ie {
        v.extend_from_slice(r);
    }
    if let Some(e) = extra_ies {
        v.extend_from_slice(e);
    }
    v
}

/// Parsed (Re)Association Response.
#[derive(Clone, Debug)]
pub struct AssocResp {
    pub capability: u16,
    pub status: u16,
    /// Association ID with the two top bits stripped.
    pub aid: u16,
    pub rates: Vec<u8>,
    pub ht: bool,
    /// The response's information elements (the AP's WMM parameters, HT
    /// capabilities and operation).
    pub ies: Vec<u8>,
}

pub fn parse_assoc_resp(frame: &[u8]) -> Option<AssocResp> {
    let fcv = frame_control(frame)?;
    if !is_mgmt(fcv) {
        return None;
    }
    let st = subtype(fcv);
    if st != fc::STYPE_ASSOC_RESP && st != fc::STYPE_REASSOC_RESP {
        return None;
    }
    let capability = rd16(frame, MGMT_HDR_LEN)?;
    let status = rd16(frame, MGMT_HDR_LEN + 2)?;
    let aid = rd16(frame, MGMT_HDR_LEN + 4)? & 0x3fff;
    let body = &frame[MGMT_HDR_LEN + 6..];
    let mut rates = Vec::new();
    let mut ht = false;
    for (id, d) in ies(body) {
        match id {
            IE_RATES | IE_EXT_RATES => rates.extend_from_slice(d),
            IE_HT_CAPS => ht = true,
            _ => {}
        }
    }
    Some(AssocResp { capability, status, aid, rates, ht, ies: body.to_vec() })
}

/// Deauthentication frame from the station to the AP.
pub fn build_deauth(bssid: &[u8; 6], own: &[u8; 6], reason: u16) -> Vec<u8> {
    let mut v = Vec::with_capacity(26);
    mgmt_header(&mut v, fc::STYPE_DEAUTH, bssid, own, bssid);
    v.extend_from_slice(&reason.to_le_bytes());
    v
}

/// Reason code of a deauthentication or disassociation frame.
pub fn parse_deauth_reason(frame: &[u8]) -> Option<u16> {
    let fcv = frame_control(frame)?;
    if !is_mgmt(fcv) {
        return None;
    }
    let st = subtype(fcv);
    if st != fc::STYPE_DEAUTH && st != fc::STYPE_DISASSOC {
        return None;
    }
    rd16(frame, MGMT_HDR_LEN)
}

/// Probe Request to the broadcast address (empty `ssid` = wildcard).
pub fn build_probe_req(own: &[u8; 6], ssid: &[u8], rates: &[u8]) -> Vec<u8> {
    let mut v = Vec::with_capacity(40 + ssid.len() + rates.len());
    mgmt_header(&mut v, fc::STYPE_PROBE_REQ, &BROADCAST, own, &BROADCAST);
    push_ssid_and_rates(&mut v, ssid, rates);
    v
}

// ---------------------------------------------------------------------------
// Data path
// ---------------------------------------------------------------------------

/// Addresses and payload window of a data frame.
struct DataLayout {
    da: [u8; 6],
    sa: [u8; 6],
    start: usize,
    end: usize,
    /// First byte of QoS Control, when the frame is a QoS data frame.
    qos: Option<u8>,
}

/// Locate DA, SA and the payload of a data frame; `None` for non-data,
/// null-function or malformed frames.
fn data_layout(frame: &[u8], crypto_hdr: usize, trailer: usize) -> Option<DataLayout> {
    let fcv = frame_control(frame)?;
    if !is_data(fcv) || fcv & 0x0040 != 0 {
        // Not data, or a null-function variant (no payload).
        return None;
    }
    let hl = hdr_len(fcv);
    let start = hl.checked_add(crypto_hdr)?;
    let end = frame.len().checked_sub(trailer)?;
    if start > end {
        return None;
    }
    let a1 = addr1(frame)?;
    let a2 = addr2(frame)?;
    let a3 = addr3(frame)?;
    let to_ds = fcv & fc::TO_DS != 0;
    let from_ds = fcv & fc::FROM_DS != 0;
    let (da, sa) = match (to_ds, from_ds) {
        (false, false) => (a1, a2),
        (false, true) => (a1, a3),
        (true, false) => (a3, a2),
        (true, true) => (a3, mac_at(frame, 24)?),
    };
    let qos = if fcv & 0x0080 != 0 {
        let off = if to_ds && from_ds { 30 } else { 24 };
        Some(*frame.get(off)?)
    } else {
        None
    };
    Some(DataLayout { da, sa, start, end, qos })
}

/// Convert one MSDU (DA, SA, LLC/SNAP + payload) to an Ethernet II frame.
fn msdu_to_ethernet(da: &[u8; 6], sa: &[u8; 6], llc: &[u8], out: &mut [u8]) -> Option<usize> {
    if llc.len() < 8 {
        return None;
    }
    if llc[0..6] != LLC_SNAP_RFC1042 && llc[0..6] != LLC_SNAP_BRIDGE_TUNNEL {
        return None;
    }
    let payload = &llc[8..];
    let total = 14 + payload.len();
    if out.len() < total {
        return None;
    }
    out[0..6].copy_from_slice(da);
    out[6..12].copy_from_slice(sa);
    out[12] = llc[6];
    out[13] = llc[7];
    out[14..total].copy_from_slice(payload);
    Some(total)
}

/// Convert a received (hardware-decrypted) data frame to an Ethernet II
/// frame written into `out`; returns its length.
///
/// `crypto_hdr` bytes after the 802.11 header and `trailer` bytes at the end
/// (a CCMP header / MIC still present) are skipped. Null-function frames,
/// A-MSDUs (see [`amsdu_to_ethernet`]) and frames without an RFC 1042 or
/// bridge-tunnel LLC/SNAP header yield `None`.
pub fn data_to_ethernet(
    frame: &[u8],
    crypto_hdr: usize,
    trailer: usize,
    out: &mut [u8],
) -> Option<usize> {
    let l = data_layout(frame, crypto_hdr, trailer)?;
    if let Some(q) = l.qos {
        if q & 0x80 != 0 {
            return None;
        }
    }
    msdu_to_ethernet(&l.da, &l.sa, &frame[l.start..l.end], out)
}

/// True for a QoS data frame whose QoS Control marks an A-MSDU.
pub fn is_amsdu(frame: &[u8]) -> bool {
    matches!(data_layout(frame, 0, 0), Some(DataLayout { qos: Some(q), .. }) if q & 0x80 != 0)
}

/// De-aggregate an A-MSDU data frame, passing each subframe converted to
/// Ethernet II to `f`. Returns the number of subframes delivered; a
/// malformed trailing subframe ends the walk.
///
/// As mac80211 (`ieee80211_amsdu_to_8023s`), nothing is taken from a group
/// addressed A-MSDU, from one that begins with an LLC/SNAP header (then it
/// is a single MSDU), and from one of the AP with a subframe for another
/// station.
pub fn amsdu_to_ethernet(
    frame: &[u8],
    crypto_hdr: usize,
    trailer: usize,
    f: &mut dyn FnMut(&[u8]),
) -> usize {
    let Some(l) = data_layout(frame, crypto_hdr, trailer) else {
        return 0;
    };
    match l.qos {
        Some(q) if q & 0x80 != 0 => {}
        _ => return 0,
    }
    let body = &frame[l.start..l.end];
    let from_ap = frame[1] & 0x03 == 0x02;
    if frame[4] & 1 != 0 || body.starts_with(&LLC_SNAP_RFC1042) || body.starts_with(&LLC_SNAP_BRIDGE_TUNNEL) {
        return 0;
    }
    let mut off = 0;
    while let (true, Some(h)) = (from_ap, body.get(off..off + 14)) {
        if h[0] & 1 == 0 && h[..6] != l.da {
            return 0;
        }
        off += (14 + u16::from_be_bytes([h[12], h[13]]) as usize + 3) & !3;
    }
    let mut off = 0;
    let mut count = 0;
    let mut buf: Vec<u8> = Vec::new();
    while off + 14 <= body.len() {
        let mut da = [0u8; 6];
        let mut sa = [0u8; 6];
        da.copy_from_slice(&body[off..off + 6]);
        sa.copy_from_slice(&body[off + 6..off + 12]);
        let len = u16::from_be_bytes([body[off + 12], body[off + 13]]) as usize;
        let data_off = off + 14;
        let Some(sub) = body.get(data_off..data_off + len) else {
            break;
        };
        buf.clear();
        buf.resize(14 + len, 0);
        if let Some(n) = msdu_to_ethernet(&da, &sa, sub, &mut buf) {
            f(&buf[..n]);
            count += 1;
        }
        // Each subframe (14-byte header + MSDU) is padded to a multiple of
        // 4 bytes, except the last.
        off += (14 + len + 3) & !3;
    }
    count
}

/// An Ethernet II frame carrying an IPv4 TCP segment with no payload and
/// none of SYN, FIN, RST: a pure ACK. The TX queue drops these first when
/// it is full (a run of duplicate ACKs for out-of-order segments carries
/// little after the third; an ICMP echo reply or an ARP reply carries all).
pub fn is_pure_tcp_ack(eth: &[u8]) -> bool {
    if eth.len() < 14 + 20 || eth[12] != 0x08 || eth[13] != 0x00 { return false; }
    let ip = &eth[14..];
    if ip[0] >> 4 != 4 || ip[9] != 6 { return false; }
    let ihl = (ip[0] & 0x0f) as usize * 4;
    let total = u16::from_be_bytes([ip[2], ip[3]]) as usize;
    if ihl < 20 || ip.len() < ihl + 20 || total < ihl + 20 || total > ip.len() { return false; }
    // A fragment is not a whole segment.
    if u16::from_be_bytes([ip[6], ip[7]]) & 0x3fff != 0 { return false; }
    let tcp = &ip[ihl..];
    let doff = (tcp[12] >> 4) as usize * 4;
    let flags = tcp[13];
    doff >= 20 && total == ihl + doff && flags & 0x10 != 0 && flags & 0x07 == 0
}

/// Convert an Ethernet II frame to a ToDS 802.11 data frame for the AP.
///
/// Address 1 is the BSSID, address 2 is `own`, address 3 the Ethernet
/// destination. The payload gets an RFC 1042 LLC/SNAP header (bridge-tunnel
/// for ethertypes 0x80f3 and 0x8137, per 802.1H). `qos_tid` of `Some(t)`
/// produces a QoS Data frame with QoS Control = `t`, else a plain Data
/// frame. Returns the MPDU length, or `None` if `out` is too small or `eth`
/// is shorter than an Ethernet header.
pub fn ethernet_to_data(
    eth: &[u8],
    bssid: &[u8; 6],
    own: &[u8; 6],
    qos_tid: Option<u8>,
    out: &mut [u8],
) -> Option<usize> {
    if eth.len() < 14 {
        return None;
    }
    let hl = if qos_tid.is_some() { 26 } else { 24 };
    let total = hl + 8 + (eth.len() - 14);
    if out.len() < total {
        return None;
    }
    let fcv = match qos_tid {
        Some(_) => fc::STYPE_QOS_DATA,
        None => fc::STYPE_DATA,
    } | fc::TO_DS;
    out[0..2].copy_from_slice(&fcv.to_le_bytes());
    out[2..4].copy_from_slice(&[0, 0]);
    out[4..10].copy_from_slice(bssid);
    out[10..16].copy_from_slice(own);
    out[16..22].copy_from_slice(&eth[0..6]);
    out[22..24].copy_from_slice(&[0, 0]);
    if let Some(t) = qos_tid {
        out[24] = t & 0x0f;
        out[25] = 0;
    }
    let ethertype = u16::from_be_bytes([eth[12], eth[13]]);
    let llc = if ethertype == 0x80f3 || ethertype == 0x8137 {
        &LLC_SNAP_BRIDGE_TUNNEL
    } else {
        &LLC_SNAP_RFC1042
    };
    out[hl..hl + 6].copy_from_slice(llc);
    out[hl + 6] = eth[12];
    out[hl + 7] = eth[13];
    out[hl + 8..total].copy_from_slice(&eth[14..]);
    Some(total)
}

/// True if an Ethernet II frame carries EAPOL (ethertype 0x888e).
pub fn is_eapol(eth: &[u8]) -> bool {
    eth.len() >= 14 && eth[12] == 0x88 && eth[13] == 0x8e
}

// ---------------------------------------------------------------------------
// Receive filtering (what mac80211 does between the driver and the stack)
// ---------------------------------------------------------------------------

/// Why [`RxGuard::check`] refused a received data frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RxReject {
    /// Not a FromDS frame from our AP (another BSS, IBSS, WDS, ...).
    Foreign,
    /// A group-addressed frame we sent ourselves, relayed back by the AP.
    Echo,
    /// One fragment of a fragmented MSDU (no reassembly here).
    Fragment,
    /// A retransmission (Retry bit, same Sequence Control) of a frame
    /// already delivered: the AP missed our ACK (802.11-2016 10.3.2.11).
    Duplicate,
    /// CCMP packet number not above the last accepted one (12.5.3.4.4).
    Replay,
    /// Too short to carry the header it claims.
    Malformed,
    /// Not encrypted, on a link that has or is about to get keys.
    Unprotected,
    /// Encrypted, but not with a key that is in use for frames of this kind.
    NoKey,
}

/// TID slots: 0..=15 for QoS data, 16 for non-QoS data.
const RX_TID_SLOTS: usize = 17;

/// Per-association receive state of a station: duplicate detection on the
/// Sequence Control field and the CCMP replay counters. The firmware only
/// decrypts and checks the MIC; both of these are left to the host.
pub struct RxGuard {
    bssid: [u8; 6],
    own: [u8; 6],
    /// The link is encrypted: from the association on, not only once the keys are there.
    secured: bool,
    /// The pairwise key (key index 0) is installed.
    pairwise: bool,
    /// The key indices with a group key, one bit each.
    group: u8,
    last_seq: [Option<u16>; RX_TID_SLOTS],
    /// Highest accepted PN per key index (0 pairwise, 1-3 group) and TID slot.
    pn: [[Option<u64>; RX_TID_SLOTS]; 4],
    /// The group key (key index != 0) is TKIP: its frames carry a TKIP
    /// IV/Extended IV header, whose TSC bytes are ordered differently.
    tkip_group: bool,
}

/// The 48-bit packet number of a CCMP header (PN0 PN1 rsvd keyid PN2..PN5)
/// and its key index.
pub fn ccmp_pn(hdr: &[u8]) -> Option<(u64, u8)> {
    let h = hdr.get(0..8)?;
    let pn = h[0] as u64 | (h[1] as u64) << 8 | (h[4] as u64) << 16 | (h[5] as u64) << 24
        | (h[6] as u64) << 32 | (h[7] as u64) << 40;
    Some((pn, h[3] >> 6))
}

/// The key index of a frame that was decrypted, from the CCMP or TKIP header
/// which is still in it. `None`: there is no such header.
pub fn rx_key_id(frame: &[u8]) -> Option<u8> {
    let iv = frame.get(hdr_len(frame_control(frame)?)..)?.get(..8)?;
    // Both kinds have the Extended IV bit set.
    if iv[3] & 0x20 != 0 { Some(iv[3] >> 6) } else { None }
}

impl RxGuard {
    /// `secured`: the association has an RSN element, so nothing but EAPOL
    /// is taken in the clear. False only for an open network.
    pub fn new(bssid: [u8; 6], own: [u8; 6], secured: bool) -> RxGuard {
        RxGuard { bssid, own, secured, pairwise: false, group: 0, last_seq: [None; RX_TID_SLOTS], pn: [[None; RX_TID_SLOTS]; 4], tkip_group: false }
    }

    /// The group key is TKIP (mixed mode) or CCMP.
    pub fn set_tkip_group(&mut self, tkip: bool) {
        self.tkip_group = tkip;
    }

    /// A new pairwise key (key index 0) is in the hardware: its frames are
    /// taken from now on, and its replay counters restart.
    pub fn pairwise_key(&mut self) {
        self.pairwise = true;
        self.pn[0] = [None; RX_TID_SLOTS];
    }

    /// The same for a new group key at `key_idx`, which the AP has used up to
    /// the packet number `rsc`.
    pub fn group_key(&mut self, key_idx: u8, rsc: u64) {
        self.group |= 1 << (key_idx & 3);
        self.pn[(key_idx & 3) as usize] = [Some(rsc); RX_TID_SLOTS];
    }

    /// Admit or refuse a received data frame. `ccmp` is true when the frame
    /// is protected and the 8-byte CCMP header follows the MAC header (the
    /// firmware decrypted it and verified the MIC). Accepting a frame
    /// records its sequence number and PN. All steps below in one call:
    /// for frames that are not reordered.
    pub fn check(&mut self, frame: &[u8], ccmp: bool) -> Result<(), RxReject> {
        self.check_addr(frame)?;
        self.check_key(frame, if ccmp { Some(rx_key_id(frame).ok_or(RxReject::Malformed)?) } else { None })?;
        self.check_seq(frame, ccmp)
    }

    /// Is the frame encrypted as this link requires (what mac80211 does in
    /// `ieee80211_frame_allowed`)? After [`check_addr`], before a reorder
    /// buffer. `key`: the hardware decrypted the frame with the key of this
    /// index and its integrity check passed; `None`: it did not.
    ///
    /// On an open network only unencrypted frames pass. Otherwise a unicast
    /// frame needs the pairwise key, a group frame an installed group key,
    /// and the one frame taken without is a plain EAPOL frame to us: the
    /// handshake comes before the keys, and its last messages may be
    /// repeated after them. The supplicant checks those itself.
    pub fn check_key(&self, frame: &[u8], key: Option<u8>) -> Result<(), RxReject> {
        let fcv = frame_control(frame).ok_or(RxReject::Malformed)?;
        let group = *frame.get(4).ok_or(RxReject::Malformed)? & 1 != 0;
        let Some(k) = key else {
            if fcv & fc::PROTECTED != 0 { return Err(RxReject::NoKey); }
            let eapol = || {
                let llc = frame.get(hdr_len(fcv)..).and_then(|b| b.get(..8));
                !group && !is_amsdu(frame) && llc.map_or(false, |l| l[..6] == LLC_SNAP_RFC1042 && l[6..] == [0x88, 0x8e])
            };
            return if !self.secured || eapol() { Ok(()) } else { Err(RxReject::Unprotected) };
        };
        let ok = self.secured && fcv & fc::PROTECTED != 0
            && if group { k != 0 && k < 4 && self.group & (1 << k) != 0 } else { k == 0 && self.pairwise };
        if ok { Ok(()) } else { Err(RxReject::NoKey) }
    }

    /// Is this Ethernet frame EAPOL for our supplicant? One with another
    /// destination is nobody's.
    pub fn eapol_for_us(&self, eth: &[u8]) -> bool { is_eapol(eth) && eth[..6] == self.own }

    /// The first half of [`check`]: addresses, fragments, framing. What
    /// can be judged before an RX Block Ack reorder buffer (mac80211 runs
    /// the reorder before duplicate detection and the replay check).
    pub fn check_addr(&self, frame: &[u8]) -> Result<(), RxReject> {
        let fcv = frame_control(frame).ok_or(RxReject::Malformed)?;
        let hl = hdr_len(fcv);
        if frame.len() < hl {
            return Err(RxReject::Malformed);
        }
        let a1 = addr1(frame).ok_or(RxReject::Malformed)?;
        let a2 = addr2(frame).ok_or(RxReject::Malformed)?;
        let a3 = addr3(frame).ok_or(RxReject::Malformed)?;
        if fcv & (fc::TO_DS | fc::FROM_DS) != fc::FROM_DS || a2 != self.bssid {
            return Err(RxReject::Foreign);
        }
        let group = a1[0] & 1 != 0;
        if !group && a1 != self.own {
            return Err(RxReject::Foreign);
        }
        if group && a3 == self.own {
            return Err(RxReject::Echo);
        }
        let seq_ctl = rd16(frame, 22).ok_or(RxReject::Malformed)?;
        if fcv & fc::MORE_FRAG != 0 || seq_ctl & 0x000f != 0 {
            return Err(RxReject::Fragment);
        }
        Ok(())
    }

    /// The second half of [`check`] (after reordering, in sequence order):
    /// duplicate detection and the CCMP replay check. The frame passed
    /// [`check_addr`].
    pub fn check_seq(&mut self, frame: &[u8], ccmp: bool) -> Result<(), RxReject> {
        let fcv = frame_control(frame).ok_or(RxReject::Malformed)?;
        let hl = hdr_len(fcv);
        if frame.len() < hl {
            return Err(RxReject::Malformed);
        }
        let group = frame[4] & 1 != 0;
        let seq_ctl = rd16(frame, 22).ok_or(RxReject::Malformed)?;
        let tid = if fcv & 0x0080 != 0 { (frame[24] & 0x0f) as usize } else { RX_TID_SLOTS - 1 };
        if !group {
            if fcv & fc::RETRY != 0 && self.last_seq[tid] == Some(seq_ctl) {
                return Err(RxReject::Duplicate);
            }
            self.last_seq[tid] = Some(seq_ctl);
        }
        if ccmp {
            let iv = &frame[hl..];
            let tkip = self.tkip_group && iv.len() > 3 && iv[3] >> 6 != 0;
            let (pn, key) = if tkip { crate::wifi_crypto::tkip_tsc(iv) } else { ccmp_pn(iv) }.ok_or(RxReject::Malformed)?;
            let slot = &mut self.pn[key as usize][tid];
            if let Some(last) = *slot {
                if pn <= last {
                    return Err(RxReject::Replay);
                }
            }
            *slot = Some(pn);
        }
        Ok(())
    }
}

fn csum_add(mut sum: u32, data: &[u8]) -> u32 {
    let mut i = 0;
    while i + 1 < data.len() {
        sum += u16::from_be_bytes([data[i], data[i + 1]]) as u32;
        i += 2;
    }
    if i < data.len() {
        sum += (data[i] as u32) << 8;
    }
    sum
}

fn csum_fold(mut sum: u32) -> u16 {
    while sum >> 16 != 0 {
        sum = (sum & 0xffff) + (sum >> 16);
    }
    sum as u16
}

/// Verify the IPv4 header checksum and the TCP/UDP checksum of an Ethernet
/// II frame: `Some(true)` when they hold, `Some(false)` when one does not,
/// `None` when the frame is not (unfragmented) IPv4/IPv6 TCP or UDP, or is
/// truncated. Diagnostics only: the stack verifies these itself.
pub fn inet_checksum_ok(eth: &[u8]) -> Option<bool> {
    let et = u16::from_be_bytes([*eth.get(12)?, *eth.get(13)?]);
    let ip = eth.get(14..)?;
    let (proto, l4, pseudo) = match et {
        0x0800 => {
            let ihl = ((*ip.first()? & 0x0f) as usize) * 4;
            let total = u16::from_be_bytes([*ip.get(2)?, *ip.get(3)?]) as usize;
            if *ip.first()? >> 4 != 4 || ihl < 20 || total < ihl || ip.len() < total {
                return None;
            }
            if csum_fold(csum_add(0, &ip[..ihl])) != 0xffff {
                return Some(false);
            }
            let frag = u16::from_be_bytes([ip[6], ip[7]]);
            if frag & 0x3fff != 0 {
                return None;
            }
            let proto = ip[9];
            let l4 = &ip[ihl..total];
            let mut p = csum_add(0, &ip[12..20]);
            p += proto as u32 + l4.len() as u32;
            (proto, l4, p)
        }
        0x86dd => {
            if ip.len() < 40 || ip[0] >> 4 != 6 {
                return None;
            }
            let plen = u16::from_be_bytes([ip[4], ip[5]]) as usize;
            if ip.len() < 40 + plen {
                return None;
            }
            let proto = ip[6];
            let l4 = &ip[40..40 + plen];
            let mut p = csum_add(0, &ip[8..40]);
            p += proto as u32 + l4.len() as u32;
            (proto, l4, p)
        }
        _ => return None,
    };
    match proto {
        6 if l4.len() >= 20 => {}
        // UDP over IPv4 may omit its checksum.
        17 if l4.len() >= 8 => {
            if et == 0x0800 && l4[6] == 0 && l4[7] == 0 {
                return Some(true);
            }
        }
        _ => return None,
    }
    Some(csum_fold(csum_add(pseudo, l4)) == 0xffff)
}

// ---------------------------------------------------------------------------
// Channels
// ---------------------------------------------------------------------------

/// Center frequency in MHz of a channel (2.4 GHz 1-14, 5 GHz 32-177), or 0
/// for an invalid channel number.
pub fn channel_to_freq(ch: u8) -> u16 {
    match ch {
        1..=13 => 2407 + 5 * ch as u16,
        14 => 2484,
        32..=177 => 5000 + 5 * ch as u16,
        _ => 0,
    }
}

/// Channel number for a center frequency in MHz, or 0 if not a known channel.
pub fn freq_to_channel(freq: u16) -> u8 {
    match freq {
        2412..=2472 if (freq - 2407) % 5 == 0 => ((freq - 2407) / 5) as u8,
        2484 => 14,
        5160..=5885 if freq % 5 == 0 => ((freq - 5000) / 5) as u8,
        _ => 0,
    }
}

/// True for 5 GHz channel numbers (32-177).
pub fn is_5ghz_channel(ch: u8) -> bool {
    (32..=177).contains(&ch)
}
