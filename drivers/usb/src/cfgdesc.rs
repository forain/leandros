//! The one check of a device's configuration descriptor, done at enumeration
//! before any driver looks at it.
//!
//! [`clean`] returns a copy that holds only what the rest of the kernel may
//! rely on, after the rules of Linux's `drivers/usb/core/config.c`:
//!
//!   * the walk ends at the first descriptor that is shorter than 2 bytes or
//!     runs past `wTotalLength` (or past what the device sent);
//!   * an interface descriptor needs 9 bytes, an (interface, alternate
//!     setting) pair exists once, and there are at most [`MAX_INTERFACES`];
//!   * an endpoint needs 7 bytes, a number other than 0, a packet size other
//!     than 0 (isochronous alternate setting 0 may have 0), and an address
//!     that no other interface and no earlier endpoint of the same alternate
//!     setting uses. More endpoints than `bNumEndpoints` are not taken;
//!   * packet size and interval are brought into the range of the speed and
//!     the transfer type, the SuperSpeed companion into that of its endpoint.
//!
//! A dropped interface or endpoint goes with the class descriptors behind it.
//! The counts and lengths are corrected, so a correct descriptor comes out
//! byte for byte as it went in.
//!
//! Dependency-free (alloc only): also built by the host tests.

use alloc::vec::Vec;

const DT_DEVICE: u8 = 1;
const DT_CONFIG: u8 = 2;
const DT_INTERFACE: u8 = 4;
const DT_ENDPOINT: u8 = 5;
const DT_IAD: u8 = 0x0B;
const DT_SS_COMPANION: u8 = 0x30;

/// Linux: USB_MAXINTERFACES, USB_MAXALTSETTING, USB_MAXENDPOINTS.
pub const MAX_INTERFACES: usize = 32;
const MAX_ALTS: usize = 128;
const MAX_ENDPOINTS: u8 = 30;

const CTRL: u8 = 0;
const ISOC: u8 = 1;
const BULK: u8 = 2;
const INTR: u8 = 3;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Speed { Low, Full, High, Super }

/// Largest packet of a transfer type (0 = the speed does not have it).
fn max_packet(speed: Speed, ty: u8) -> u16 {
    let t: [u16; 4] = match speed { // control, isochronous, bulk, interrupt
        Speed::Low => [8, 0, 0, 8],
        Speed::Full => [64, 1023, 64, 64],
        Speed::High => [64, 1024, 512, 1024],
        Speed::Super => [512, 1024, 1024, 1024],
    };
    t[(ty & 3) as usize]
}

/// Endpoint 0's packet size from `bMaxPacketSize0` (from SuperSpeed on it is
/// an exponent); `None` when it is none. As lenient as Linux: sizes that the
/// speed's specification does not have, but that devices use, are taken.
pub fn ep0_packet(speed: Speed, b: u8) -> Option<u16> {
    match (speed, b) {
        (Speed::Low, 8) | (Speed::Full | Speed::High, 8 | 16 | 32 | 64) => Some(b as u16),
        (Speed::Super, 0..=15) => Some(1 << b),
        _ => None,
    }
}

struct Seen { iface: u8, alt: u8, addr: u8, ctrl: bool }

/// Check and correct one endpoint descriptor. `false`: it cannot be used.
fn fix_endpoint(d: &mut [u8], speed: Speed, alt: u8) -> bool {
    d[2] &= 0x8F; // reserved bits
    if d[2] & 0x0F == 0 { return false; }
    if speed == Speed::Low && d[3] & 3 == BULK {
        // Some low-speed devices declare bulk endpoints, which do not exist
        // at that speed: they work as interrupt endpoints.
        d[3] |= INTR;
        d[6] = 1;
    }
    let ty = d[3] & 3;

    // Interval: periodic endpoints only.
    let ival = d[6];
    let (max, fallback) = match (ty, speed) {
        (INTR, Speed::Low | Speed::Full) => (255, 32),
        // Often written in milliseconds as for full speed: convert that.
        (INTR, _) => (16, if ival == 0 { 7 } else { (8 - ival.leading_zeros() as u8 + 3).min(16) }),
        (ISOC, Speed::High) => (16, 7),
        (ISOC, _) => (16, 4),
        _ => (255, ival),
    };
    if matches!(ty, INTR | ISOC) && (ival == 0 || ival > max) { d[6] = fallback; }

    // Packet size: bits 12:11 (more transactions per microframe) exist only
    // for periodic high-speed endpoints.
    let raw = u16::from_le_bytes([d[4], d[5]]);
    let size = raw & 0x7FF;
    if size == 0 {
        if ty != ISOC || alt != 0 { return false; }
    }
    let max = max_packet(speed, ty);
    if max == 0 { return false; }
    let mult = if speed == Speed::High && matches!(ty, INTR | ISOC) { raw & 0x1800 } else { 0 };
    let v = size.min(max) | mult;
    if v != raw { d[4..6].copy_from_slice(&v.to_le_bytes()); }
    true
}

/// Bring a SuperSpeed companion into the range its endpoint `ep` allows.
fn fix_companion(d: &mut [u8], ep: &[u8]) {
    let ty = ep[3] & 3;
    let burst = if ty == CTRL { 0 } else { d[2].min(15) };
    d[2] = burst;
    let mut mult = 0;
    if ty == ISOC {
        if d[3] & 3 == 3 { d[3] = d[3] & !3 | 2; }
        mult = (d[3] & 3) as u32;
    }
    if matches!(ty, INTR | ISOC) {
        let size = (u16::from_le_bytes([ep[4], ep[5]]) & 0x7FF) as u32;
        let most = size * (burst as u32 + 1) * (mult + 1); // <= 1024 * 16 * 3
        if u16::from_le_bytes([d[4], d[5]]) as u32 > most {
            d[4..6].copy_from_slice(&(most as u16).to_le_bytes());
        }
    }
}

/// What the walk does with the descriptors behind the current one.
struct Cur { iface: u8, alt: u8, at: usize, claimed: u8, kept: u8 }

/// The checked copy of configuration descriptor `raw` (the bytes the device
/// sent), or `None` when it does not start with a configuration header (or there is no memory).
pub fn clean(raw: &[u8], speed: Speed) -> Option<Vec<u8>> {
    let head = *raw.first()? as usize;
    if head < 9 || raw.len() < head || raw[1] != DT_CONFIG { return None; }
    let total = u16::from_le_bytes([raw[2], raw[3]]) as usize;
    if total < head { return None; }
    let raw = &raw[..raw.len().min(total)];

    let mut out: Vec<u8> = Vec::new();
    out.try_reserve_exact(raw.len()).ok()?; // up to 64 KiB
    out.extend_from_slice(&raw[..head]);
    let mut ifaces: Vec<(u8, u8)> = Vec::new();
    let mut nums: Vec<u8> = Vec::new();
    let mut eps: Vec<Seen> = Vec::new();
    let mut cur: Option<Cur> = None;
    // The interface or endpoint these descriptors belong to was dropped.
    let mut skip = false;
    // Where the endpoint directly before this descriptor starts in `out`.
    let mut last_ep: Option<usize> = None;
    let mut i = head;
    while i + 2 <= raw.len() {
        let len = raw[i] as usize;
        if len < 2 || i + len > raw.len() { break; }
        let d = &raw[i..i + len];
        i += len;
        let after_ep = last_ep.take();
        match d[1] {
            DT_INTERFACE => {
                if let Some(c) = cur.take() { out[c.at + 4] = c.kept; }
                skip = true;
                if len < 9 { continue; }
                let (n, alt) = (d[2], d[3]);
                if ifaces.contains(&(n, alt)) { continue; }
                if ifaces.iter().filter(|x| x.0 == n).count() >= MAX_ALTS { continue; }
                if !nums.contains(&n) {
                    if nums.len() >= MAX_INTERFACES { continue; }
                    nums.push(n);
                }
                ifaces.push((n, alt));
                skip = false;
                cur = Some(Cur { iface: n, alt, at: out.len(), claimed: d[4].min(MAX_ENDPOINTS), kept: 0 });
                out.extend_from_slice(d);
            }
            DT_ENDPOINT => {
                let Some(c) = cur.as_mut() else { continue };
                skip = true;
                if len < 7 || c.kept >= c.claimed { continue; }
                let at = out.len();
                out.extend_from_slice(d);
                let e = &mut out[at..];
                let ok = fix_endpoint(e, speed, c.alt);
                let (addr, ctrl) = (e[2], e[3] & 3 == CTRL);
                // Alternate settings of one interface may share an address,
                // because only one of them is active.
                let taken = eps.iter().any(|s| (s.iface != c.iface || s.alt == c.alt)
                    && (s.addr == addr || ((s.ctrl || ctrl) && s.addr & 0x0F == addr & 0x0F)));
                if !ok || taken { out.truncate(at); continue; }
                eps.push(Seen { iface: c.iface, alt: c.alt, addr, ctrl });
                c.kept += 1;
                skip = false;
                last_ep = Some(at);
            }
            DT_SS_COMPANION => {
                // Counts only directly behind its endpoint.
                let Some(ep) = after_ep else { continue };
                if len < 6 { continue; }
                let at = out.len();
                out.extend_from_slice(d);
                if speed == Speed::Super {
                    let (a, b) = out.split_at_mut(at);
                    fix_companion(b, &a[ep..]);
                }
            }
            DT_DEVICE | DT_CONFIG => {}
            DT_IAD => out.extend_from_slice(d),
            _ => if !skip { out.extend_from_slice(d); },
        }
    }
    if let Some(c) = cur { out[c.at + 4] = c.kept; }
    let n = out.len() as u16; // <= wTotalLength
    out[2..4].copy_from_slice(&n.to_le_bytes());
    out[4] = nums.len() as u8;
    Some(out)
}

/// One endpoint descriptor of an interface alternate setting.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EpDesc { pub addr: u8, pub attr: u8, pub mps: u16, pub interval: u8, pub burst: u8 }

/// The endpoints of interface `iface` in a configuration descriptor: of alternate setting `alt`, or of
/// all its settings (`None`).
pub fn scan_eps(cfg: &[u8], iface: u8, alt: Option<u8>) -> Vec<EpDesc> {
    let mut out: Vec<EpDesc> = Vec::new();
    let (mut i, mut inside) = (0usize, false);
    while i + 2 <= cfg.len() {
        let len = cfg[i] as usize;
        if len < 2 || i + len > cfg.len() { break; }
        let d = &cfg[i..i + len];
        match d[1] {
            0x04 if len >= 9 => inside = d[2] == iface && alt.map_or(true, |a| d[3] == a),
            0x05 if inside && len >= 7 => out.push(EpDesc {
                addr: d[2], attr: d[3], mps: u16::from_le_bytes([d[4], d[5]]), interval: d[6], burst: 0,
            }),
            0x30 if inside && len >= 3 => { if let Some(e) = out.last_mut() { e.burst = d[2]; } }
            _ => {}
        }
        i += len;
    }
    out
}

/// How many alternate settings interface `iface` has.
pub fn alt_settings(cfg: &[u8], iface: u8) -> usize {
    let (mut i, mut n) = (0usize, 0);
    while i + 2 <= cfg.len() {
        let len = cfg[i] as usize;
        if len < 2 || i + len > cfg.len() { break; }
        if cfg[i + 1] == 4 && len >= 9 && cfg[i + 2] == iface { n += 1; }
        i += len;
    }
    n
}
