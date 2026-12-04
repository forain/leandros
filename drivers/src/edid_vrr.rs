//! Variable refresh rate (Adaptive-Sync) capability from an EDID. Host-testable:
//! included verbatim by drivers/hdmi-probe-tests.
//!
//! Three sources, in the order Linux consults them (amdgpu `parse_amd_vsdb` /
//! `drm_edid` monitor range / HDMI Forum VRR):
//!   1. the AMD FreeSync vendor-specific data block (CTA-861, OUI 00-00-1A):
//!      feature caps bit 0 + min/max refresh;
//!   2. the HDMI Forum VSDB (OUI C4-5D-D8) VRRmin/VRRmax (HDMI 2.1 VRR);
//!   3. the Display Range Limits descriptor (tag 0xFD) with a vertical span
//!      wider than 10 Hz (Linux amdgpu's Adaptive-Sync test for DP sinks).

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum VrrSource { AmdVsdb, HdmiForum, RangeLimits }

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct VrrRange { pub min_hz: u16, pub max_hz: u16, pub source: VrrSource }

/// Display Range Limits descriptor (base block, tag 0xFD): vertical min/max
/// Hz with the EDID 1.4 +255 offset flags applied.
pub fn range_limits(edid: &[u8]) -> Option<(u16, u16)> {
    if edid.len() < 128 || edid[..8] != [0, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0] { return None; }
    for off in [54usize, 72, 90, 108] {
        let d = &edid[off..off + 18];
        if d[0] == 0 && d[1] == 0 && d[2] == 0 && d[3] == 0xfd {
            let (mut min, mut max) = (d[5] as u16, d[6] as u16);
            match d[4] & 3 { 2 => max += 255, 3 => { min += 255; max += 255 } _ => {} }
            if min == 0 || max < min { return None; }
            return Some((min, max));
        }
    }
    None
}

/// Calls `f(tag, block)` for every CTA-861 data block (block includes its
/// header byte) of every CTA extension (tag 0x02).
fn cta_blocks(edid: &[u8], mut f: impl FnMut(u8, &[u8])) {
    if edid.len() < 128 { return; }
    let n = (edid[126] as usize).min(edid.len() / 128 - 1);
    for e in 1..=n {
        let b = &edid[e * 128..e * 128 + 128];
        if b[0] != 0x02 { continue; }
        let end = (b[2] as usize).clamp(4, 127);
        let mut i = 4;
        while i < end {
            let len = (b[i] & 0x1f) as usize;
            if i + 1 + len > end { break; }
            f(b[i] >> 5, &b[i..i + 1 + len]);
            i += 1 + len;
        }
    }
}

pub fn vrr_range(edid: &[u8]) -> Option<VrrRange> {
    let mut found: Option<VrrRange> = None;
    cta_blocks(edid, |tag, b| {
        if tag != 3 || b.len() < 5 { return; }
        // AMD VSDB: hdr, OUI 1A 00 00, version, caps, min, max.
        if b[1..4] == [0x1a, 0x00, 0x00] && b.len() >= 8 && b[5] & 1 != 0 && b[6] != 0 && b[7] >= b[6] {
            if found.map_or(true, |f| f.source != VrrSource::AmdVsdb) {
                found = Some(VrrRange { min_hz: b[6] as u16, max_hz: b[7] as u16, source: VrrSource::AmdVsdb });
            }
        }
        // HDMI Forum VSDB: hdr, OUI D8 5D C4, version, maxTMDS, flags, flags,
        // VRRmin[5:0] | VRRmax msb[7:6], VRRmax lsb.
        if b[1..4] == [0xd8, 0x5d, 0xc4] && b.len() >= 10 && found.is_none() {
            let min = (b[8] & 0x3f) as u16;
            let max = (((b[8] & 0xc0) as u16) << 2) | b[9] as u16;
            if min != 0 && max > min { found = Some(VrrRange { min_hz: min, max_hz: max, source: VrrSource::HdmiForum }); }
        }
    });
    if found.is_some() { return found; }
    let (min, max) = range_limits(edid)?;
    (max - min > 10).then_some(VrrRange { min_hz: min, max_hz: max, source: VrrSource::RangeLimits })
}

/// Range the simulated sink (`drm.vrrsim=1`) reports when the EDID has none.
pub const SIM_RANGE: VrrRange = VrrRange { min_hz: 48, max_hz: 144, source: VrrSource::RangeLimits };
