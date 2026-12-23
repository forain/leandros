//! External outputs (lane lapdisp): the DDI ports beside eDP — HDMI and
//! DP / USB-C (Thunderbolt DP-in) — detected, probed and reported to the DRM
//! layer as extra connectors (`gpu_kms::KmsOutputs`).
//!
//! WHAT IS HERE. Port discovery from the VBT child devices (block 2: dvo_port,
//! DDC pin, AUX channel, device type; DP++ "dual mode" ports become a DP and
//! an HDMI-A connector, as Linux does), else from SFUSE_STRAP. Live hotplug
//! state from the PCH (SDEISR, SPT bits 21..23 = ports B..D). DP: a native AUX
//! read of DPCD 0x000..0x00F (DP_AUX_CH_CTL/DATA, power well 2 requested for
//! the transaction) and EDID over I2C-over-AUX. HDMI: EDID over GMBUS
//! (`GMBUS0..5`). Status is re-probed on GETCONNECTOR whenever the live HPD
//! bit changed (no DRM lock held there); every other path reads the cache.
//!
//! Hotplug: the PCH interrupt feeds the `i915-hpd` thread, which probes, checks
//! DP links and sends the uevent. Lighting an output is `pipeb.rs` / `extpipe.rs`
//! (`i915.extpipe=1`); without it the encoders report possible_crtcs 0.
//!
//! HDMI modes are limited by the port (VBT), a DP++ adaptor (DDC address 0x40)
//! and the sink's EDID, whichever is lowest (`hdmi::port_limit_khz`).
//!
//! Knobs: `i915.extout=1` enables it; `i915.extout_show=1` also reports extras that have no CRTC (debug; default hides them as disconnected); `i915.extout_aux=0` skips the
//! boot-time AUX probe of unplugged ports (the register-path proof).
//! Inert on failure: every probe is bounded, a failure reads "disconnected".

use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use crate::kenv::sched::ksync::KSemaphore;

use crate::kenv::kms::{KmsConnInfo, KmsOutputs, KmsTiming};

use super::{delay_us, ilog, now_ns, opt, Device, Mmio};
use crate::kms_hpd::{self, Hpd, Params, Pulse, Storm, Verdict};

const SFUSE_STRAP: u32 = 0xC2014;
const SDEISR: u32 = 0xC4000;

const PCH_PORT_HOTPLUG: u32 = 0xC4030; // == reg::SHOTPLUG_CTL
const SOUTH_DSPCLK_GATE_D: u32 = 0xC2020;
const GMBUSUNIT_CLK_GATE_DIS: u32 = 1 << 31; // Display WA #0868 (SPT/KBP)
const CDCLK_CTL: u32 = 0x46000;
const LCPLL1_CTL: u32 = 0x46010;
const DPLL_CTRL1: u32 = 0x6C058;

const GMBUS0: u32 = 0xC5100;
const GMBUS1: u32 = 0xC5104;
const GMBUS2: u32 = 0xC5108;
const GMBUS3: u32 = 0xC510C;
const GMBUS4: u32 = 0xC5110;
const GMBUS5: u32 = 0xC5120;

const AUX_CTL_BASE: u32 = 0x64010;
const AUX_BUSY: u32 = 1 << 31;
const AUX_DONE: u32 = 1 << 30;
const AUX_TIMEOUT: u32 = 1 << 28;
const AUX_RCV_ERR: u32 = 1 << 25;

#[derive(Clone, Copy, Default)]
struct Port {
    /// DDI port: 1 = B, 2 = C, 3 = D.
    ddi: u8,
    gmbus_pin: u8,
    /// AUX channel index (0 = A .. 3 = D).
    aux: u8,
    dp: bool,
    hdmi: bool,
    /// VBT hdmi_level_shifter (child byte 7 bits 4:0), None without a VBT.
    level: Option<u8>,
    /// VBT lane reversal and HDMI iboost (`extpipe::vbt_child_phy`).
    lane_rev: bool,
    iboost: Option<u32>,
    /// VBT hdmi_max_data_rate in kHz TMDS (0 = the platform's).
    max_tmds: u32,
    /// The VBT calls it a DP++ port (HDMI through a passive adaptor).
    dual: bool,
}

/// What the extra-pipe sequencer needs to know about a DDI (lane lapmulti-hdmi).
#[derive(Clone, Copy, Debug)]
pub(super) struct PortInfo { pub aux: u8, pub level: Option<u32>, pub max_tmds_khz: u32, pub lane_rev: bool, pub iboost: Option<u32> }

/// The VBT-described port of DDI `ddi` (1 = B, 2 = C).
pub(super) fn port_info(ddi: u8) -> Option<PortInfo> {
    PORTS.lock().iter().find(|p| p.ddi == ddi)
        .map(|p| PortInfo { aux: p.aux, level: p.level.map(|l| l as u32), max_tmds_khz: p.max_tmds, lane_rev: p.lane_rev, iboost: p.iboost })
}

/// The first connected HDMI-capable connector's (index, info) on DDI `ddi`.
pub(super) fn conn_on_ddi(ddi: u8, hdmi: bool) -> Option<(usize, KmsConnInfo)> {
    // CONNS before PORTS, as everywhere here.
    let conns = CONNS.lock();
    let ports = PORTS.lock();
    conns.iter().enumerate()
        .find(|(_, c)| c.is_dp != hdmi && ports.get(c.port).map_or(false, |p| p.ddi == ddi))
        .map(|(i, c)| (i, c.info))
}

#[derive(Clone, Copy, Default)]
struct Conn {
    port: usize,
    is_dp: bool,
    type_id: u32,
    info: KmsConnInfo,
    /// Live HPD at the last probe (u8::MAX = never probed).
    hpd: u8,
    /// Probes that failed or gave no valid EDID while HPD was high.
    fail: u8,
    /// Earliest time of the next re-probe after a failure.
    next_ns: u64,
    /// DP only: sink max link rate (kHz symbol clock) x lanes, from DPCD 0x001/0x002.
    dp_khz: u32,
    /// HDMI only: TMDS limit in kHz of adaptor, cable and sink (`hdmi::port_limit_khz`), 0 = the platform's.
    tmds_khz: u32,
    /// fnv1a of the EDID bytes at the last probe (0 = none).
    edid_hash: u32,
    /// Bumped when presence, EDID, mode list or DP rate changed (Linux `epoch_counter`).
    epoch: u32,
}

static MMIO: AtomicUsize = AtomicUsize::new(0);
static FAKE: AtomicBool = AtomicBool::new(false);
static PROBING: AtomicBool = AtomicBool::new(false);
static PORTS: spin::Mutex<Vec<Port>> = spin::Mutex::new(Vec::new());
static CONNS: spin::Mutex<Vec<Conn>> = spin::Mutex::new(Vec::new());
static VBT_PORTS: spin::Mutex<Vec<Port>> = spin::Mutex::new(Vec::new());

/// PCH_PORT_HOTPLUG pulse status bits latched by the ISR, consumed by `i915-hpd`.
static HPD_PENDING: AtomicU32 = AtomicU32::new(0);
static HPD_WAKE: KSemaphore = KSemaphore::new(0);
/// Raw pulses per port (B, C, D) since the thread last looked: the storm gate counts these.
static HPD_RAW: [AtomicU32; 3] = [AtomicU32::new(0), AtomicU32::new(0), AtomicU32::new(0)];
static HPD_IRQS: AtomicU64 = AtomicU64::new(0);
static HPD_WAKES: AtomicU64 = AtomicU64::new(0);
static HPD_REPROBES: AtomicU64 = AtomicU64::new(0);
static HPD_THREAD: AtomicBool = AtomicBool::new(false);
static HPD_GEN: AtomicU32 = AtomicU32::new(0);

/// QEMU simulator (`i915.pipeb_stub=2|4` on the fake device): bit per DDI (1 = B, 2 = C)
/// with a simulated sink plugged. DDI-B carries a 1080p HDMI sink, DDI-C a DP 1.2 sink
/// (4 x HBR2). `i915.sim_plug=<mask>` plugs at boot; DRM_DEBUG_FAKE_HPD toggles.
static SIM_PLUG: AtomicU32 = AtomicU32::new(0);
/// QEMU simulator: bit per DDI whose DP sink is a branch device (dongle), and bit per DDI
/// with a sink behind it (SINK_COUNT 1). Toggled by fake HPD event 3.
static SIM_BRANCH: AtomicU32 = AtomicU32::new(0);
static SIM_SINKS: AtomicU32 = AtomicU32::new(0);
/// SINK_COUNT seen at the last DP detect, per DDI (u32::MAX = never probed).
static SINK_PREV: [AtomicU32; 4] = [AtomicU32::new(u32::MAX), AtomicU32::new(u32::MAX), AtomicU32::new(u32::MAX), AtomicU32::new(u32::MAX)];

fn sim_on() -> bool { FAKE.load(Ordering::Relaxed) && matches!(opt("i915.pipeb_stub"), Some(2) | Some(4)) }

/// A simulated DP sink sits behind DDI-C, an HDMI sink behind DDI-B; the other
/// connector of each port stays disconnected (a dual-mode port has one sink).
fn sim_kind_ok(is_dp: bool, ddi: u8) -> bool {
    !sim_on() || (ddi == 2) == is_dp
}

/// EDID of the simulated sink: 2 blocks, like a real HDMI monitor. The base block's DTD 0 is
/// 3840x2160 at 594 MHz (over the HDMI 1.4 limit, dropped); the CEA-861 extension offers
/// VICs 16 (1920x1080@60), 4, 3 and 95 (3840x2160@30) plus an HDMI VSDB. DDI-C (DP) gets
/// the same pair. Serial = ddi, "LDR".
fn sim_edid(ddi: u8) -> alloc::vec::Vec<u8> {
    let mut e = [0u8; 256];
    e[..8].copy_from_slice(&[0, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0]);
    e[8] = 0x31; e[9] = 0x92; // "LDR"
    e[10] = 0x01; e[12] = ddi;
    e[17] = 34; e[18] = 3; e[19] = 4; e[20] = 0x80; e[21] = 52; e[22] = 29;
    // DTD 0: 3840x2160, 594000 kHz, htotal 4400, vtotal 2250.
    let d: [u8; 18] = [0x08, 0xe8, 0x00, 0x30, 0xf2, 0x70, 0x5a, 0x80, 0xb0, 0x58, 0x8a, 0x00, 0x78, 0x68, 0x21, 0x00, 0x00, 0x1e];
    e[54..72].copy_from_slice(&d);
    e[126] = 1;
    let sum = e[..127].iter().fold(0u8, |a, b| a.wrapping_add(*b));
    e[127] = 0u8.wrapping_sub(sum);
    let c = &mut e[128..];
    c[0] = 2; c[1] = 3;
    let mut i = 4;
    let svd = [0x90u8, 4, 3, 95];
    c[i] = 2 << 5 | svd.len() as u8; i += 1;
    c[i..i + svd.len()].copy_from_slice(&svd); i += svd.len();
    let vsdb = [0x03u8, 0x0c, 0x00, 0x10, 0x00, 0x00, 0x00, 0x00];
    c[i] = 3 << 5 | vsdb.len() as u8; i += 1;
    c[i..i + vsdb.len()].copy_from_slice(&vsdb); i += vsdb.len();
    c[2] = i as u8;
    let sum = c[..127].iter().fold(0u8, |a, b| a.wrapping_add(*b));
    c[127] = 0u8.wrapping_sub(sum);
    alloc::vec::Vec::from(&e[..])
}

/// DRM_DEBUG_FAKE_HPD with an argument: `ev` 0 unplug, 1 plug, 2 DP short pulse (link
/// loss on the lit sink), 3 dongle: the DDI's DP sink becomes a branch device and the sink
/// behind it toggles (SINK_COUNT 1 <-> 0) with a short pulse only, 4 the lit sink's link breaks for
/// good with a short pulse, or (second time, no pulse) can be trained again. Sets the simulated sink state and raises the same pulse bits
/// the PCH ISR would, so `i915-hpd` runs reprobe -> hpd_event -> uevent as on hardware.
fn sim_hpd(ddi: u32, ev: u32) {
    if (5..=8).contains(&ev) { return force_hpd(ddi, ev); }
    if !sim_on() || !(1..=2).contains(&ddi) { return; }
    let shift = (ddi - 1) * 8;
    match ev {
        0 => { SIM_BRANCH.fetch_and(!(1 << ddi), Ordering::AcqRel); SIM_PLUG.fetch_and(!(1 << ddi), Ordering::AcqRel); HPD_PENDING.fetch_or(2 << shift | 1 << 31, Ordering::AcqRel); }
        1 => { SIM_BRANCH.fetch_and(!(1 << ddi), Ordering::AcqRel); SIM_PLUG.fetch_or(1 << ddi, Ordering::AcqRel); HPD_PENDING.fetch_or(2 << shift | 1 << 31, Ordering::AcqRel); }
        3 => {
            if SIM_BRANCH.fetch_or(1 << ddi, Ordering::AcqRel) & (1 << ddi) == 0 { SIM_SINKS.fetch_or(1 << ddi, Ordering::AcqRel); }
            SIM_SINKS.fetch_xor(1 << ddi, Ordering::AcqRel);
            HPD_PENDING.fetch_or(1 << shift | 1 << 31, Ordering::AcqRel);
        }
        4 => if super::pipeb::sim_break_link(ddi) { HPD_PENDING.fetch_or(1 << shift | 1 << 31, Ordering::AcqRel); }
        _ => { super::pipeb::sim_lose_link(ddi); HPD_PENDING.fetch_or(1 << shift | 1 << 31, Ordering::AcqRel); }
    }
    ilog!("outputs: simulated HPD DDI-{} {} (plug mask 0x{:x})", (b'A' + ddi as u8) as char,
        match ev { 0 => "unplug", 1 => "plug", 3 => "dongle sink toggle (short pulse)", 4 => "link broken / repaired", _ => "short pulse" }, SIM_PLUG.load(Ordering::Relaxed));
    HPD_WAKE.up();
}

/// Forced HPD line (real or fake hardware), like Linux `/sys/class/drm/cardN-*/status`
/// `off|on|detect`: bit `ddi` forces the live bit low, bit `8 + ddi` forces it high.
/// Set by `i915.hpd_force=B:off,C:on` (DDI letters B/C/D) or the root ioctl 0x100B
/// events 5 (force off), 6 (force on), 7 (release), 8 (inject a long pulse, no force).
static HPD_FORCE: AtomicU32 = AtomicU32::new(0);

/// Apply the forced HPD state to a raw live mask (SDEISR bits 21..23).
fn apply_force(raw: u32) -> u32 {
    let f = HPD_FORCE.load(Ordering::Relaxed);
    let mut v = raw;
    for d in 1..4u32 {
        let bit = 1 << (20 + d);
        if f & (1 << d) != 0 { v &= !bit; }
        if f & (1 << (8 + d)) != 0 { v |= bit; }
    }
    v
}

/// Parse `i915.hpd_force` (`B:off`, `C:on`, comma separated) into the force mask.
fn parse_force(s: &str) -> u32 {
    let mut f = 0u32;
    for t in s.split(',') {
        let mut it = t.splitn(2, ':');
        let (Some(p), Some(a)) = (it.next(), it.next()) else { continue };
        let ddi = match p { "B" | "b" => 1u32, "C" | "c" => 2, "D" | "d" => 3, _ => continue };
        match a { "off" => f |= 1 << ddi, "on" => f |= 1 << (8 + ddi), _ => {} }
    }
    f
}

/// Events 5..8 of 0x100B on any device: force off / on / release / inject a pulse.
fn force_hpd(ddi: u32, ev: u32) {
    if !(1..=3).contains(&ddi) { return; }
    let shift = (ddi - 1) * 8;
    let bits = (1 << ddi) | (1 << (8 + ddi));
    match ev {
        5 => { HPD_FORCE.fetch_and(!bits, Ordering::AcqRel); HPD_FORCE.fetch_or(1 << ddi, Ordering::AcqRel); }
        6 => { HPD_FORCE.fetch_and(!bits, Ordering::AcqRel); HPD_FORCE.fetch_or(1 << (8 + ddi), Ordering::AcqRel); }
        7 => { HPD_FORCE.fetch_and(!bits, Ordering::AcqRel); }
        _ => {}
    }
    HPD_PENDING.fetch_or(2 << shift | 1 << 31, Ordering::AcqRel);
    ilog!("outputs: hpd force DDI-{} {} (force mask 0x{:x})", (b'A' + ddi as u8) as char,
        match ev { 5 => "off", 6 => "on", 7 => "release", _ => "inject" }, HPD_FORCE.load(Ordering::Relaxed));
    HPD_WAKE.up();
}

/// (DDI, is_dp) of extra connector `idx`.
pub(super) fn conn_ddi(idx: usize) -> Option<(u8, bool)> {
    let c = *CONNS.lock().get(idx)?;
    PORTS.lock().get(c.port).map(|p| (p.ddi, c.is_dp))
}

/// What an HDMI-A connector's sink allows: (TMDS limit in kHz, 0 = the platform's; it is an HDMI
/// sink, not DVI). Cache only.
pub(super) fn conn_hdmi(idx: usize) -> Option<(u32, bool)> {
    let l = CONNS.lock();
    let c = l.get(idx)?;
    Some((c.tmds_khz, super::hdmi::edid_hdmi_sink(&c.info.edid_vec())))
}

/// Present state of extra connector `idx`: (connected, EDID signature). Cache only.
pub(super) fn conn_sig(idx: usize) -> Option<(bool, u64)> {
    let c = CONNS.lock().get(idx).map(|c| c.info)?;
    Some((c.connected, super::extpipe::sig_of(&c.edid_vec())))
}

/// From the ISR: remember the latched pulse status and wake the thread. No locks.
pub(super) fn hpd_irq(status: u32) {
    HPD_IRQS.fetch_add(1, Ordering::Relaxed);
    for (i, p) in kms_hpd::decode(status).iter().enumerate() { if *p != Pulse::None { HPD_RAW[i].fetch_add(1, Ordering::Relaxed); } }
    HPD_PENDING.fetch_or(status | 1 << 31, Ordering::AcqRel);
    HPD_WAKE.up();
}

static OUTPUTS: KmsOutputs = KmsOutputs { count, info, cached, crtc_mask };

fn mmio() -> Mmio { Mmio { va: MMIO.load(Ordering::Acquire) } }

/// From `probe::log_opregion`: remember the VBT's external DDI ports.
pub(super) fn set_vbt(vbt: &[u8]) {
    let mut out = Vec::new();
    let rd16 = |o: usize| vbt.get(o..o + 2).map(|b| u16::from_le_bytes([b[0], b[1]]) as usize);
    let rd32 = |o: usize| vbt.get(o..o + 4).map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]) as usize);
    let mut parse = || -> Option<()> {
        let bdb = rd32(0x1c)?;
        let mut o = bdb + rd16(bdb + 0x12)?;
        let end = (bdb + rd16(bdb + 0x14)?).min(vbt.len());
        while o + 3 <= end {
            let (id, sz) = (vbt[o], rd16(o + 1)?);
            if id == 2 {
                let d = vbt.get(o + 3..o + 3 + sz)?;
                let cs = *d.get(4)? as usize;
                if cs < 0x1b { return None; }
                for c in d[5..].chunks_exact(cs) {
                    let ty = u16::from_le_bytes([c[2], c[3]]);
                    let ddi = match c[0x10] { 1 | 7 => 1, 2 | 8 => 2, 3 | 9 => 3, _ => continue }; // DVO_PORT_HDMIB..D = 1..3, DPB..D = 7..9
                    if ty == 0 { continue; }
                    let dp = ty & (1 << 2) != 0;
                    let hdmi = ty & (1 << 4) != 0 && ty & (1 << 11) == 0;
                    let aux = match c[0x19] { 0x10 => 1, 0x20 => 2, 0x30 => 3, 0x40 => 0, _ => ddi };
                    // The same DDI can appear as an HDMI-only and a DP child: merge.
                    if let Some(q) = out.iter_mut().find(|q: &&mut Port| q.ddi == ddi) {
                        q.dp |= dp; q.hdmi |= hdmi; q.dual |= super::hdmi::vbt_dual_mode(ty);
                    } else {
                        let (lane_rev, iboost) = super::extpipe::vbt_child_phy(c);
                        let rate = match c[7] >> 5 { 1 => 297_000, 2 => 165_000, 3 => 594_000, 4 => 340_000, 5 => 300_000, _ => 0 };
                        out.push(Port { ddi, gmbus_pin: c[0x13], aux, dp, hdmi, level: Some(c[7] & 0x1F), max_tmds: rate, dual: super::hdmi::vbt_dual_mode(ty), lane_rev, iboost });
                    }
                }
            }
            o += 3 + sz;
        }
        Some(())
    };
    if parse().is_none() { ilog!("outputs: VBT child devices unreadable; SFUSE_STRAP fallback"); }
    *VBT_PORTS.lock() = out;
}

/// From `kms::init`, before the backend registers.
pub(super) fn init(d: &Device) {
    if opt("i915.extout") != Some(1) { ilog!("outputs: external connectors not reported (i915.extout=1 to enable)"); return; }
    MMIO.store(d.mmio.va, Ordering::Release);
    FAKE.store(d.fake, Ordering::Release);
    if sim_on() {
        SIM_PLUG.store(opt("i915.sim_plug").unwrap_or(0) as u32 & 6, Ordering::Release);
    }
    if let Some(w) = super::word("i915.hpd_force") {
        let f = parse_force(w);
        HPD_FORCE.store(f, Ordering::Release);
        ilog!("outputs: i915.hpd_force={} -> force mask 0x{:x}", w, f);
    }
    crate::kenv::kms::register_fake_hpd(sim_hpd);
    let m = d.mmio;
    let mut ports = VBT_PORTS.lock().clone();
    let src = if !ports.is_empty() { "VBT" } else {
        // SFUSE_STRAP bit 2/1/0 = DDI B/C/D present; SKL default GMBUS pins.
        let s = if d.fake { 0b110 } else { m.r(SFUSE_STRAP) };
        for (bit, ddi, pin) in [(2u32, 1u8, 5u8), (1, 2, 4), (0, 3, 6)] {
            if s & (1 << bit) != 0 { ports.push(Port { ddi, gmbus_pin: pin, aux: ddi, dp: true, hdmi: true, level: None, max_tmds: 0, dual: false, lane_rev: false, iboost: None }); }
        }
        if d.fake { "fake device" } else { "SFUSE_STRAP" }
    };
    let mut conns = Vec::new();
    let (mut ndp, mut nhdmi) = (0u32, 0u32);
    for (pi, p) in ports.iter().enumerate() {
        if p.dp { ndp += 1; conns.push(conn(pi, true, ndp)); }
        if p.hdmi { nhdmi += 1; conns.push(conn(pi, false, nhdmi)); }
    }
    conns.truncate(crate::kenv::kms::EXT_MAX);
    let n = conns.len();
    let desc: Vec<alloc::string::String> = ports.iter().map(|p| alloc::format!("DDI-{} (gmbus pin {}, AUX {}{}{})",
        (b'A' + p.ddi) as char, p.gmbus_pin, (b'A' + p.aux) as char, if p.dp { ", DP" } else { "" }, if p.hdmi { ", HDMI" } else { "" })).collect();
    *PORTS.lock() = ports;
    *CONNS.lock() = conns;
    ilog!("outputs: {} ports from {}: {}; {} extra connectors, SDEISR=0x{:08x}",
        desc.len(), src, desc.join(" "), n, if d.fake { 0 } else { m.r(SDEISR) });
    if n == 0 { return; }
    if !d.fake { hpd_enable(&m); }
    // The register-path proof: one AUX transaction on every DP port, plugged
    // or not (an empty port must time out cleanly, never stay busy).
    if !d.fake && opt("i915.extout_aux") != Some(0) {
        let aux_ports = PORTS.lock().clone();
        for p in aux_ports.iter().filter(|p| p.dp) {
            let t0 = now_ns();
            let mut b = [0u8; 1];
            let r = with_pw2(|| aux_native_read(&m, p.aux, 0, &mut b));
            ilog!("outputs: AUX-{} probe: {} in {} us (hpd live={})", (b'A' + p.aux) as char,
                match r { Ok(()) => alloc::format!("DPCD_REV=0x{:02x}", b[0]), Err(e) => alloc::format!("no sink ({})", e) },
                (now_ns() - t0) / 1000, hpd_live(&m, p.ddi));
        }
    }
    for i in 0..n { let _ = reprobe(i); }
    hpd_thread_start(&m, d.fake);
    let l = CONNS.lock();
    let st: Vec<alloc::string::String> = l.iter().map(|c| alloc::format!("{}-{}={}", if c.is_dp { "DP" } else { "HDMI-A" }, c.type_id,
        if c.info.connected { "connected" } else { "disconnected" })).collect();
    drop(l);
    crate::kenv::kms::register_outputs(&OUTPUTS);
    ilog!("outputs: registered {} (no CRTC: hidden from clients unless i915.extout_show=1)", st.join(" "));
}

fn conn(port: usize, is_dp: bool, type_id: u32) -> Conn {
    let info = KmsConnInfo { conn_type: if is_dp { 10 } else { 11 }, type_id, enc_type: 2, ..Default::default() };
    Conn { port, is_dp, type_id, info, hpd: u8::MAX, fail: 0, next_ns: 0, dp_khz: 0, tmds_khz: 0, edid_hash: 0, epoch: 0 }
}

/// Enable PCH hotplug detection for DDI B/C/D (Linux spt_hpd_detection_setup).
/// The status bits are write-1-to-clear: keep them out of the read-modify-write.
fn hpd_enable(m: &Mmio) {
    let v = m.r(PCH_PORT_HOTPLUG);
    let w1c = 3 | 3 << 8 | 3 << 16 | 3 << 24;
    let n = (v & !w1c) | 1 << 4 | 1 << 12 | 1 << 20;
    m.w(PCH_PORT_HOTPLUG, n);
    ilog!("outputs: PCH_PORT_HOTPLUG 0x{:08x} -> 0x{:08x} (HPD B/C/D enabled)", v, m.r(PCH_PORT_HOTPLUG));
}

/// Current CDCLK in kHz (gen9 decode as Linux skl_get_cdclk); None when
/// the PLL is off or the encoding is unknown.
pub(super) fn cdclk_khz(m: &Mmio) -> Option<u32> {
    if FAKE.load(Ordering::Relaxed) || m.r(LCPLL1_CTL) >> 31 == 0 { return None; }
    let vco8640 = match (m.r(DPLL_CTRL1) >> 1) & 7 { 0..=2 => false, 3..=5 => true, _ => return None };
    Some(match ((m.r(CDCLK_CTL) >> 26) & 3, vco8640) {
        (0, false) => 450_000, (0, true) => 432_000,
        (1, _) => 540_000,
        (2, false) => 337_500, (2, true) => 308_571,
        (_, false) => 675_000, (_, true) => 617_143,
    })
}

/// Hardware limits for a mode on this connector (review R6).
fn mode_ok(m: &Mmio, c: &Conn, t: &KmsTiming) -> bool {
    if c.is_dp {
        if c.dp_khz != 0 && t.clock_khz as u64 * 3 > c.dp_khz as u64 { return false; }
    } else if t.clock_khz > if c.tmds_khz != 0 { c.tmds_khz.min(300_000) } else { 300_000 } { return false; }
    match cdclk_khz(m) { Some(cd) => t.clock_khz <= cd, None => true }
}

fn hpd_live(m: &Mmio, ddi: u8) -> bool {
    live_bits(m) & (1 << (20 + ddi as u32)) != 0
}

/// Possible-CRTC mask of extra `i`: 0 until a second pipe can drive the port.
/// DDI-B/C connectors can drive pipe B or C (Linux intel_ddi_init: pipe_mask 0b110 on a
/// 3-pipe gen9); eDP stays on A. 0 until the extra CRTCs are registered (extpipe=1 / sim 4).
fn crtc_mask(_i: usize) -> u32 { crate::kenv::kms::pipe_mask_all() }

fn count() -> usize { CONNS.lock().len() }

fn cached(i: usize) -> Option<KmsConnInfo> { CONNS.lock().get(i).map(|c| c.info) }

/// GETCONNECTOR path: cache-only once the `i915-hpd` thread owns re-probing.
fn info(i: usize) -> Option<KmsConnInfo> {
    if HPD_THREAD.load(Ordering::Acquire) { cached(i) } else { reprobe(i) }
}

/// Re-probe connector `i` when its port's live HPD changed since the last probe.
fn reprobe(i: usize) -> Option<KmsConnInfo> {
    let (c, p) = {
        let l = CONNS.lock();
        let c = *l.get(i)?;
        (c, *PORTS.lock().get(c.port)?)
    };
    let m = mmio();
    let hpd = hpd_live(&m, p.ddi) && sim_kind_ok(c.is_dp, p.ddi);
    if c.hpd == hpd as u8 || PROBING.swap(true, Ordering::Acquire) { return Some(c.info); }
    // A previous probe failed with HPD high: retried by the i915-hpd thread with 100/200/400/800 ms backoff.
    if c.hpd == u8::MAX && c.fail > 0 && (c.fail >= kms_hpd::PROBE_ATTEMPTS || now_ns() < c.next_ns) {
        PROBING.store(false, Ordering::Release);
        return Some(c.info);
    }
    let mut inf = c.info;
    inf.connected = false;
    inf.nmodes = 0;
    let mut dp_khz = 0u32;
    let mut tmds_khz = 0u32;
    let mut clean = true;
    let mut over = 0;
    let mut edid_hash = 0u32;
    let mut gone = false;
    if hpd {
        let mut edid: alloc::vec::Vec<u8> = alloc::vec::Vec::new();
        let ok = if FAKE.load(Ordering::Relaxed) {
            edid = sim_edid(p.ddi);
            if c.is_dp {
                dp_khz = 540_000 * 4;
                let n = if SIM_BRANCH.load(Ordering::Acquire) & (1 << p.ddi) != 0 { (SIM_SINKS.load(Ordering::Acquire) >> p.ddi) & 1 } else { 1 };
                SINK_PREV[p.ddi as usize & 3].store(n, Ordering::Release);
                gone = n == 0;
            }
            true
        } else if c.is_dp {
            let mut dpcd = [0u8; 16];
            with_pw2(|| {
                aux_native_read(&m, p.aux, 0, &mut dpcd).and_then(|_| {
                    dp_khz = match dpcd[1] { 0x06 => 162_000, 0x0a => 270_000, 0x14 => 540_000, _ => 0 } * (dpcd[2] & 0x1f) as u32;
                    let mut sc = [0u8; 1];
                    aux_native_read(&m, p.aux, super::dp_irq::SERVICE_ADDR, &mut sc)?;
                    SINK_PREV[p.ddi as usize & 3].store(super::dp_irq::sink_count(sc[0]) as u32, Ordering::Release);
                    if super::dp_irq::branch_disconnected(dpcd[5], sc[0]) { gone = true; return Ok(()); }
                    super::edid::read_all(|blk, out| aux_i2c_read_block(&m, p.aux, blk, out)).map(|e| edid = e)
                })
            }).is_ok()
        } else {
            // A DP sink on a dual-mode port belongs to the DP connector.
            let dp_sink = p.dp && with_pw2(|| aux_native_read(&m, p.aux, 0, &mut [0u8; 1])).is_ok();
            !dp_sink && gmbus_read_edid(&m, p.gmbus_pin, &mut edid).is_ok()
        };
        let valid = edid.len() >= 128 && edid[..8] == [0, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0]
            && super::edid::checksum_ok(&edid);
        if ok && gone {
            ilog!("outputs: DP-{} branch device with SINK_COUNT 0: disconnected", c.type_id);
        } else if ok {
            inf.connected = true;
            if valid {
                edid_hash = kms_hpd::fnv1a(&edid);
                inf.mm_w = edid[21] as u32 * 10;
                inf.mm_h = edid[22] as u32 * 10;
                inf.set_edid_blocks(&edid);
                if !c.is_dp {
                    let ada = if FAKE.load(Ordering::Relaxed) { 0 } else {
                        let mut r = [0u8; 32];
                        let got = gmbus_read_dual_mode(&m, p.gmbus_pin, &mut r).is_ok();
                        super::hdmi::dual_mode_max_khz(got.then_some(&r), p.dual)
                    };
                    tmds_khz = super::hdmi::port_limit_khz(p.max_tmds, ada, &edid);
                    if tmds_khz != 0 { ilog!("outputs: HDMI-A-{} TMDS limit {} kHz (VBT {}, DP++ adaptor {}, HDMI sink {})", c.type_id, tmds_khz, p.max_tmds, ada, super::hdmi::edid_hdmi_sink(&edid)); }
                }
                let cc = Conn { dp_khz, tmds_khz, ..c };
                let (sel, dropped) = super::edid::select(super::edid::modes(&edid), |t| mode_ok(&m, &cc, &to_timing(t)));
                for t in sel.iter().take(inf.modes.len()) { inf.modes[inf.nmodes] = to_timing(t); inf.nmodes += 1; }
                if let Some(d) = edid.get(54..72) {
                    let (w, h) = (d[12] as u32 | (d[14] as u32 >> 4) << 8, d[13] as u32 | (d[14] as u32 & 0xf) << 8);
                    if d[0] | d[1] != 0 && w > 0 && h > 0 { inf.mm_w = w; inf.mm_h = h; }
                }
                over = dropped;
            } else {
                clean = false;
            }
            if inf.nmodes == 0 { fallback_modes(&mut inf); }
        } else {
            clean = false;
        }
    }
    // Linux i915: HPD still high but the EDID/DDC read failed on a connected connector (a sink
    // that is busy after our modeset): keep the previous state, report nothing, retry later.
    let keep = kms_hpd::keep_previous(hpd, clean, c.info.connected, c.fail + 1);
    if keep {
        inf = c.info;
        edid_hash = c.edid_hash;
        dp_khz = c.dp_khz;
        tmds_khz = c.tmds_khz;
        over = 0;
    }
    {
        let mut l = CONNS.lock();
        if let Some(e) = l.get_mut(i) {
            let old = kms_hpd::ConnSig { connected: c.info.connected, edid_hash: c.edid_hash, nmodes: c.info.nmodes as u32, dp_khz: c.dp_khz };
            let new = kms_hpd::ConnSig { connected: inf.connected, edid_hash, nmodes: inf.nmodes as u32, dp_khz };
            if kms_hpd::epoch_changed(&old, &new) { e.epoch = e.epoch.wrapping_add(1); }
            e.info = inf;
            e.dp_khz = dp_khz;
            e.tmds_khz = tmds_khz;
            e.edid_hash = edid_hash;
            if clean || c.fail + 1 >= kms_hpd::PROBE_ATTEMPTS {
                e.hpd = hpd as u8;
                e.fail = 0;
            } else {
                e.hpd = u8::MAX; // re-probe on a later call
                e.fail = c.fail + 1;
                e.next_ns = now_ns() + kms_hpd::edid_retry_delay_ms(c.fail + 1) * 1_000_000;
            }
        }
    }
    PROBING.store(false, Ordering::Release);
    ilog!("outputs: {}-{} hpd={} -> {} ({} modes{}{}{})", if c.is_dp { "DP" } else { "HDMI-A" }, c.type_id, hpd,
        if inf.connected { "connected" } else { "disconnected" }, inf.nmodes,
        if inf.nmodes > 0 { alloc::format!(", preferred {}x{}", inf.modes[0].h[0], inf.modes[0].v[0]) } else { alloc::string::String::new() },
        if over > 0 { alloc::format!("; {} over limit dropped", over) } else { alloc::string::String::new() },
        if keep { "; EDID read failed with HPD high, kept previous state, will retry" } else if !clean && hpd { "; probe unclean" } else { "" });
    Some(inf)
}

/// The eDP panel's EDID over DDC-on-AUX (DDI-A, AUX channel A, i2c 0x50), the
/// same path the DP outputs use. `None` when the read fails or the EDID is invalid.
pub(super) fn read_edp_edid(d: &Device) -> Option<alloc::vec::Vec<u8>> {
    if d.fake { return None; }
    let m = Mmio { va: d.mmio.va };
    let e = with_pw2(|| super::edid::read_all(|blk, out| aux_i2c_read_block(&m, 0, blk, out))).ok()?;
    if e.len() >= 128 && e[..8] == [0, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0] && super::edid::checksum_ok(&e) { Some(e) } else { None }
}

/// drm_add_modes_noedid: 1024x768, 800x600, 640x480 at 60 Hz (DMT timings).
fn fallback_modes(inf: &mut KmsConnInfo) {
    let t = |clock_khz, h: [u16; 4], v: [u16; 4], flags| KmsTiming { clock_khz, h, v, flags };
    inf.modes[0] = t(65_000, [1024, 1048, 1184, 1344], [768, 771, 777, 806], 10); // NHSYNC | NVSYNC
    inf.modes[1] = t(40_000, [800, 840, 968, 1056], [600, 601, 605, 628], 5);     // PHSYNC | PVSYNC
    inf.modes[2] = t(25_175, [640, 656, 752, 800], [480, 490, 492, 525], 10);
    inf.nmodes = 3;
}

fn to_timing(t: &super::edid::Mode) -> KmsTiming {
    KmsTiming { clock_khz: t.clock_khz, h: t.h, v: t.v, flags: t.flags }
}

/// Run `f` with power well 2 (AUX B..D) on (refcounted by `power`).
fn with_pw2<T>(f: impl FnOnce() -> T) -> T {
    super::power::with(&mmio(), super::power::Dom::Pw2, f)
}

// ── DP AUX ──────────────────────────────────────────────────────────────────

/// One AUX transaction: `tx` bytes out, reply into `rx`; returns the reply length.
pub(super) fn aux_xfer(m: &Mmio, ch: u8, tx: &[u8], rx: &mut [u8; 20]) -> Result<usize, &'static str> {
    let ctl = AUX_CTL_BASE + ch as u32 * 0x100;
    if m.r(ctl) & AUX_BUSY != 0 { return Err("channel busy"); }
    for (i, w) in tx.chunks(4).enumerate() {
        let mut b = [0u8; 4];
        b[..w.len()].copy_from_slice(w);
        m.w(ctl + 4 + 4 * i as u32, u32::from_be_bytes(b));
    }
    m.w(ctl, AUX_BUSY | AUX_DONE | AUX_TIMEOUT | (3 << 26) | AUX_RCV_ERR | (tx.len() as u32) << 20 | (31 << 5) | 31);
    let v = match m.wait(ctl, AUX_BUSY, 0, 10_000) { Ok(_) => m.r(ctl), Err(_) => return Err("stuck busy") };
    m.w(ctl, v | AUX_DONE | AUX_TIMEOUT | AUX_RCV_ERR);
    if v & AUX_TIMEOUT != 0 { return Err("timeout"); }
    if v & AUX_RCV_ERR != 0 { return Err("receive error"); }
    let n = ((v >> 20) & 0x1f) as usize;
    if n == 0 || n > 20 { return Err("bad reply size"); }
    for i in 0..(n + 3) / 4 {
        let w = m.r(ctl + 4 + 4 * i as u32).to_be_bytes();
        for j in 0..4 { if 4 * i + j < 20 { rx[4 * i + j] = w[j]; } }
    }
    Ok(n)
}

/// AUX request with DEFER retries; `Ok(reply data)` on ACK.
fn aux_req(m: &Mmio, ch: u8, cmd: u8, addr: u32, data: &[u8], rlen: usize, out: &mut [u8]) -> Result<usize, &'static str> {
    let mut tx = [0u8; 20];
    tx[0] = cmd << 4 | ((addr >> 16) & 0xf) as u8;
    tx[1] = (addr >> 8) as u8;
    tx[2] = addr as u8;
    let mut n = 3;
    let len = if cmd & 1 != 0 { rlen } else { data.len() };
    if len > 0 { tx[3] = (len - 1) as u8; n = 4; }
    tx[n..n + data.len()].copy_from_slice(data);
    n += data.len();
    let mut timeouts = 0;
    for _ in 0..16 {
        let mut rx = [0u8; 20];
        match aux_xfer(m, ch, &tx[..n], &mut rx) {
            Ok(k) => {
                let native = (rx[0] >> 4) & 3;
                let i2c = (rx[0] >> 6) & 3;
                if native == 2 || (native == 0 && i2c == 2) { delay_us(500); continue; } // DEFER
                if native == 1 { return Err("native NACK"); }
                if i2c == 1 { return Err("i2c NACK"); }
                let got = (k - 1).min(out.len());
                out[..got].copy_from_slice(&rx[1..1 + got]);
                return Ok(got);
            }
            Err("timeout") if timeouts < 2 => { timeouts += 1; delay_us(400); }
            Err(e) => return Err(e),
        }
    }
    Err("deferred too long")
}

/// Native AUX write of up to 16 bytes.
fn aux_native_write(m: &Mmio, ch: u8, addr: u32, data: &[u8]) -> Result<(), &'static str> {
    aux_req(m, ch, 0x8, addr, data, 0, &mut []).map(|_| ())
}

fn aux_native_read(m: &Mmio, ch: u8, addr: u32, out: &mut [u8]) -> Result<(), &'static str> {
    let got = aux_req(m, ch, 0x9, addr, &[], out.len(), out)?;
    if got < out.len() { Err("short read") } else { Ok(()) }
}

/// EDID block `blk` over I2C-over-AUX: E-DDC segment pointer (0x30) for blocks >= 2,
/// word offset 0x80 for odd blocks, slave 0x50.
fn aux_i2c_read_block(m: &Mmio, ch: u8, blk: usize, edid: &mut [u8; 128]) -> Result<(), &'static str> {
    const WRITE_MOT: u8 = 0x4;
    const READ_MOT: u8 = 0x5;
    let r = (|| {
        if blk >= 2 { aux_req(m, ch, WRITE_MOT, 0x30, &[(blk / 2) as u8], 0, &mut [])?; }
        aux_req(m, ch, WRITE_MOT, 0x50, &[(blk % 2) as u8 * 128], 0, &mut [])?;
        let mut off = 0;
        while off < 128 {
            let mut chunk = [0u8; 16];
            let want = 16.min(128 - off);
            let got = aux_req(m, ch, READ_MOT, 0x50, &[], want, &mut chunk[..want])?.min(want);
            if got == 0 { return Err("empty i2c read"); }
            edid[off..off + got].copy_from_slice(&chunk[..got]);
            off += got;
        }
        Ok(())
    })();
    // Stop: address-only READ without MOT.
    let _ = aux_req(m, ch, 0x1, 0x50, &[], 0, &mut []);
    r
}

// ── GMBUS ───────────────────────────────────────────────────────────────────

fn gmbus_read_edid(m: &Mmio, pin: u8, edid: &mut alloc::vec::Vec<u8>) -> Result<(), &'static str> {
    if FAKE.load(Ordering::Relaxed) { return Err("fake device"); }
    gmbus_clocked(m, || super::edid::read_all(|blk, out| gmbus_read_edid_inner(m, pin, blk, out)).map(|e| *edid = e))
}

/// The registers of a DP++ adaptor (DDC address 0x40). Ports without one answer with a NAK.
fn gmbus_read_dual_mode(m: &Mmio, pin: u8, out: &mut [u8; 32]) -> Result<(), &'static str> {
    gmbus_clocked(m, || {
        m.w(GMBUS4, 0);
        m.w(GMBUS5, 0);
        m.w(GMBUS0, pin as u32);
        gmbus_index_read(m, 0x40, 0, out)
    })
}

/// Run `f` with the GMBUS unit's clock gating off.
fn gmbus_clocked<T>(m: &Mmio, f: impl FnOnce() -> T) -> T {
    let gate = m.r(SOUTH_DSPCLK_GATE_D);
    m.w(SOUTH_DSPCLK_GATE_D, gate | GMBUSUNIT_CLK_GATE_DIS);
    let r = f();
    m.w(SOUTH_DSPCLK_GATE_D, gate);
    r
}

/// Wait for HW_RDY (bit 11) or SATOER (bit 10, NAK): a NAK returns at once.
fn gmbus_wait_rdy(m: &Mmio) -> Result<(), &'static str> {
    let t0 = now_ns();
    loop {
        let v = m.r(GMBUS2);
        if v & (1 << 10) != 0 { return Err("NAK (no sink)"); }
        if v & (1 << 11) != 0 { return Ok(()); }
        if now_ns().wrapping_sub(t0) >= 50_000_000 { return Err("timeout"); }
        core::hint::spin_loop();
    }
}

/// One EDID block: E-DDC segment pointer write (0x30, no stop) for blocks >= 2, then an
/// indexed read (offset 0x80 for odd blocks) from 0x50 (Linux gmbus_xfer, i2c msgs
/// [seg write][offset write + read]).
fn gmbus_read_edid_inner(m: &Mmio, pin: u8, blk: usize, edid: &mut [u8; 128]) -> Result<(), &'static str> {
    m.w(GMBUS4, 0);
    m.w(GMBUS5, 0);
    m.w(GMBUS0, pin as u32); // 100 kHz
    if blk >= 2 {
        m.w(GMBUS3, (blk / 2) as u32);
        m.w(GMBUS1, 1 << 30 | 1 << 25 | 1 << 16 | (0x30 << 1));
        let r = gmbus_wait_rdy(m).and_then(|_| m.wait(GMBUS2, 1 << 14, 1 << 14, 50_000).map(|_| ()).map_err(|_| "segment write timeout"));
        if let Err(e) = r {
            m.w(GMBUS1, 1 << 31);
            let _ = m.wait(GMBUS2, 1 << 9, 0, 10_000);
            m.w(GMBUS1, 0);
            m.w(GMBUS0, 0);
            return Err(e);
        }
    }
    gmbus_index_read(m, 0x50, (blk % 2) as u8 * 128, edid)
}

/// Read `buf.len()` (at most 256) bytes from `index` of the device at `addr`, then release the bus. The
/// pin is selected already.
fn gmbus_index_read(m: &Mmio, addr: u32, index: u8, buf: &mut [u8]) -> Result<(), &'static str> {
    // CYCLE_INDEX (offset) + CYCLE_WAIT.
    m.w(GMBUS1, 1 << 30 | 1 << 26 | 1 << 25 | (buf.len() as u32) << 16 | (index as u32) << 8 | addr << 1 | 1);
    let mut r = Ok(());
    for c in buf.chunks_mut(4) {
        if let Err(e) = gmbus_wait_rdy(m) { r = Err(e); break; }
        let w = m.r(GMBUS3).to_le_bytes();
        c.copy_from_slice(&w[..c.len()]);
    }
    if r.is_ok() {
        let _ = m.wait(GMBUS2, 1 << 14, 1 << 14, 50_000);
        m.w(GMBUS1, 1 << 30 | 1 << 27); // SW_RDY | CYCLE_STOP
    } else {
        m.w(GMBUS1, 1 << 31); // SW_CLR_INT
    }
    let _ = m.wait(GMBUS2, 1 << 9, 0, 10_000);
    m.w(GMBUS1, 0);
    m.w(GMBUS0, 0);
    r
}

// ── hotplug: PCH HPD interrupt, `i915-hpd` thread ───────────────────────────

/// Live DDI B/C/D bits of SDEISR (SPT: 21..23).
fn live_bits(m: &Mmio) -> u32 {
    let raw = if FAKE.load(Ordering::Relaxed) { (SIM_PLUG.load(Ordering::Relaxed) & 6) << 20 } else { m.r(SDEISR) & (7 << 21) };
    apply_force(raw)
}

/// Enable the HPD interrupt (unless `i915.hpd=0`) and start `i915-hpd`.
/// Only reached with `i915.extout=1`.
fn hpd_thread_start(m: &Mmio, fake: bool) {
    let irq = if fake || opt("i915.hpd") == Some(0) { None } else { super::vblank::hpd_irq_enable(m) };
    let debounce = opt("i915.hpd_debounce_ms").unwrap_or(100).min(2000);
    if crate::kenv::sched::kthread::spawn("i915-hpd", move || hpd_thread(debounce)).is_none() {
        ilog!("outputs: could not start i915-hpd; connector state probes on GETCONNECTOR");
        return;
    }
    HPD_THREAD.store(true, Ordering::Release);
    match irq {
        Some((imr, ier)) => ilog!("outputs: HPD irq enabled (SDEIMR 0x{:08x} SDEIER 0x{:08x} PCH_PORT_HOTPLUG 0x{:08x} SDEISR live 0x{:x}), kthread i915-hpd, debounce {} ms",
            imr, ier, m.r(PCH_PORT_HOTPLUG), live_bits(m), debounce),
        None => ilog!("outputs: HPD irq off ({}), kthread i915-hpd polls SDEISR every 2 s", if fake { "fake device" } else { "i915.hpd=0 or no display irq" }),
    }
}

/// Connectors whose last probe was unclean with HPD high and whose backoff elapsed: re-probe them.
/// Returns (DDI mask of the retried connectors, whether any changed) and the ms until the next due retry.
fn retry_due() -> (u32, bool, Option<u64>) {
    let now = now_ns();
    let mut due = alloc::vec::Vec::new();
    let mut next: Option<u64> = None;
    {
        let l = CONNS.lock();
        let ports = PORTS.lock();
        for (i, c) in l.iter().enumerate() {
            if c.hpd != u8::MAX || c.fail == 0 || c.fail >= kms_hpd::PROBE_ATTEMPTS { continue; }
            if c.next_ns <= now { if let Some(p) = ports.get(c.port) { due.push((i, p.ddi as u32)); } }
            else { let w = (c.next_ns - now) / 1_000_000 + 1; next = Some(next.map_or(w, |n| n.min(w))); }
        }
    }
    let (mut ddis, mut changed) = (0u32, false);
    for (i, ddi) in due {
        let before = CONNS.lock().get(i).map_or(0, |c| c.epoch);
        HPD_REPROBES.fetch_add(1, Ordering::Relaxed);
        reprobe(i);
        let l = CONNS.lock();
        if let Some(c) = l.get(i) {
            if c.epoch != before { changed = true; ddis |= 1 << ddi; }
            if c.hpd == u8::MAX && c.fail > 0 && c.fail < kms_hpd::PROBE_ATTEMPTS {
                let w = c.next_ns.saturating_sub(now_ns()) / 1_000_000 + 1;
                next = Some(next.map_or(w, |n| n.min(w)));
            }
        }
    }
    (ddis, changed, next)
}

/// Force a re-probe of every connector on the DDIs in `ddis` (bit per DDI index).
/// Returns whether any connector's state, EDID or mode list changed.
fn reprobe_ports(ddis: u32) -> bool {
    let n = CONNS.lock().len();
    let mut changed = false;
    for i in 0..n {
        let before = {
            let mut l = CONNS.lock();
            let Some(c) = l.get_mut(i) else { continue };
            let Some(p) = PORTS.lock().get(c.port).copied() else { continue };
            if ddis & (1 << p.ddi) == 0 { continue }
            c.hpd = u8::MAX; c.fail = 0; c.next_ns = 0;
            c.epoch
        };
        HPD_REPROBES.fetch_add(1, Ordering::Relaxed);
        reprobe(i);
        if CONNS.lock().get(i).map_or(false, |c| c.epoch != before) { changed = true; }
    }
    changed
}

/// Own modeset times (ms + 1, 0 = never) per DDI index, set by `note_modeset`.
/// Resume from sleep: SHOTPLUG_CTL and the SDE mask are lost in S3, so re-arm them and force a
/// reprobe of every port (Linux `intel_hpd_init` + `drm_helper_hpd_irq_event`).
pub(super) fn resume() {
    if !HPD_THREAD.load(Ordering::Acquire) { return; }
    let m = mmio();
    if !FAKE.load(Ordering::Relaxed) { hpd_enable(&m); super::vblank::hpd_irq_enable(&m); }
    HPD_PENDING.fetch_or(0x0002_0202 | 1 << 31, Ordering::AcqRel);
    HPD_WAKE.up();
    ilog!("outputs: hpd re-armed after resume, forced reprobe of all ports");
}

static LAST_MODESET_MS: [AtomicU64; 4] = [AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0)];
static STORMS: AtomicU32 = AtomicU32::new(0);

fn now_ms() -> u64 { now_ns() / 1_000_000 }

/// `pipeb::real_apply` lit extra connector `conn`: its port may drop HPD for a few seconds.
pub(super) fn note_modeset(conn: usize) {
    if let Some((ddi, _)) = conn_ddi(conn) { LAST_MODESET_MS[ddi as usize & 3].store(now_ms() + 1, Ordering::Release); }
}

/// `/proc/i915` lines: per-connector epochs and storm count.
pub(super) fn proc_lines(s: &mut alloc::string::String) {
    use core::fmt::Write;
    let l = CONNS.lock();
    if l.is_empty() { return; }
    let _ = write!(s, "hpd: gen {} storms {} epochs", HPD_GEN.load(Ordering::Relaxed), STORMS.load(Ordering::Relaxed));
    for (i, c) in l.iter().enumerate() { let _ = write!(s, " {}:{}", i, c.epoch); }
    let _ = writeln!(s);
}

/// DP IRQ_HPD on `ddi`: read DPCD 0x200..0x205, ack the service vector, decide (Linux
/// `intel_dp_short_pulse`). Updates the stored SINK_COUNT. HDMI-only ports (no DP sink) ignore it.
fn short_pulse(m: &Mmio, ddi: u32) -> super::dp_irq::Pulse {
    use super::dp_irq::*;
    let prev = SINK_PREV[ddi as usize & 3].load(Ordering::Acquire);
    let prev = if prev == u32::MAX { None } else { Some(prev as u8) };
    let mut st = [0u8; SERVICE_LEN];
    let mut lanes = 0;
    if FAKE.load(Ordering::Relaxed) {
        let n = if SIM_BRANCH.load(Ordering::Acquire) & (1 << ddi) != 0 { ((SIM_SINKS.load(Ordering::Acquire) >> ddi) & 1) as u8 } else { 1 };
        st = [n, 0, 0x77, 0x77, 1, 0];
    } else {
        let Some(ch) = PORTS.lock().iter().find(|p| p.ddi as u32 == ddi && p.dp).map(|p| p.aux) else { return Pulse::Ignore };
        if with_pw2(|| aux_native_read(m, ch, SERVICE_ADDR, &mut st)).is_err() { return Pulse::Retrain; }
        lanes = super::pipeb::dp_lit_lanes(ddi);
    }
    let d = super::dp_irq::short_pulse(prev, &st, lanes);
    SINK_PREV[ddi as usize & 3].store(d.sink_count as u32, Ordering::Release);
    if d.ack != 0 && !FAKE.load(Ordering::Relaxed) {
        if let Some(ch) = PORTS.lock().iter().find(|p| p.ddi as u32 == ddi && p.dp).map(|p| p.aux) {
            let _ = with_pw2(|| aux_native_write(m, ch, IRQ_VECTOR_ADDR, &[d.ack]));
        }
    }
    d.pulse
}

fn hpd_thread(debounce_ms: u64) {
    let m = mmio();
    let mut pol = Hpd::new(Params {
        debounce_ms,
        settle_ms: opt("i915.hpd_settle_ms").unwrap_or(200).min(10000),
        ..Params::DEFAULT
    });
    let mut last_live = live_bits(&m);
    let mut next_report = now_ns() + 300_000_000_000;
    let mut retry_wait_ns = 2_000_000_000u64;
    while !crate::kenv::sched::kthread::should_stop() {
        let woke = HPD_WAKE.down_timeout(retry_wait_ns.min(2_000_000_000));
        HPD_WAKES.fetch_add(1, Ordering::Relaxed);
        super::pipeb::watch_underruns();
        let pend = HPD_PENDING.swap(0, Ordering::AcqRel);
        let live = live_bits(&m);
        let t = now_ms();
        for ddi in 1..4u32 {
            let ms = LAST_MODESET_MS[ddi as usize].load(Ordering::Acquire);
            if ms != 0 { pol.note_modeset(ddi, ms - 1); }
        }
        let rearm = pol.rearm_due(t);
        if rearm != 0 { super::vblank::hpd_irq_mask(rearm, false); ilog!("outputs: hpd storm: pins 0x{:x} re-armed", rearm); }
        let mut ddis = pol.poll_due(t);
        let mut shorts = 0u32;
        let pulses = kms_hpd::decode(pend);
        for ddi in 1..4u32 {
            let name = (b'A' + ddi as u8) as char;
            let pu = pulses[ddi as usize - 1];
            let raw = HPD_RAW[ddi as usize - 1].swap(0, Ordering::AcqRel);
            if pu != Pulse::None || raw != 0 {
                if pol.pulse_n(ddi, raw.max(1), t) == Storm::Masked {
                    STORMS.fetch_add(1, Ordering::Relaxed);
                    super::vblank::hpd_irq_mask(1 << ddi, true);
                    ilog!("outputs: hpd storm on DDI-{}: pin masked, polled every 10 s", name);
                }
            }
            match pu {
                Pulse::Long => {
                    ilog!("outputs: hpd DDI-{} long pulse (PCH_PORT_HOTPLUG status 0x{:08x}) -> reprobe", name, pend & !(1 << 31));
                    ddis |= 1 << ddi;
                }
                Pulse::Short => match short_pulse(&m, ddi) {
                    super::dp_irq::Pulse::FullDetect => {
                        ilog!("outputs: hpd DDI-{} short pulse with SINK_COUNT change: counted as a long pulse -> reprobe", name);
                        ddis |= 1 << ddi;
                    }
                    d => {
                        ilog!("outputs: hpd DDI-{} short pulse (DP IRQ_HPD): link check{}", name, if d == super::dp_irq::Pulse::Retrain { " (link status bad)" } else { "" });
                        shorts |= 1 << ddi;
                    }
                },
                Pulse::None => {}
            }
            if (live ^ last_live) & (1 << (20 + ddi)) != 0 {
                if pu == Pulse::None { ilog!("outputs: hpd DDI-{} live bit changed without a pulse (poll backstop) -> reprobe", name); }
                ddis |= 1 << ddi;
            }
        }
        let mut live_now = live;
        if ddis != 0 {
            crate::kenv::sched::kthread::msleep(debounce_ms);
            let t = now_ms();
            // Only a line that drops right after our own modeset of that port is given the settle
            // time (the sink resyncs); any other low line is a real unplug and is reported now.
            let sampled = live_bits(&m);
            let mut settle = 0u64;
            for d in 1..4u32 {
                if ddis & (1 << d) == 0 { continue; }
                let bit = 1 << (20 + d);
                if let Verdict::Settle { ms } = pol.verdict(d, sampled & bit != 0, last_live & bit != 0, t, false) { settle = settle.max(ms); }
            }
            if FAKE.load(Ordering::Relaxed) { settle = 0; }
            if settle != 0 {
                crate::kenv::sched::kthread::msleep(settle);
                let now = live_bits(&m);
                let t2 = now_ms();
                for d in 1..4u32 {
                    let bit = 1 << (20 + d);
                    if ddis & (1 << d) == 0 { continue; }
                    let was_low = sampled & bit == 0;
                    if was_low && pol.verdict(d, now & bit != 0, last_live & bit != 0, t2, true) == Verdict::Absorbed {
                        ilog!("outputs: hpd drop absorbed: DDI-{} dropped and came back within {} ms of our modeset, not an unplug", (b'A' + d as u8) as char, settle + debounce_ms);
                        ddis &= !(1 << d);
                    }
                }
                live_now = now;
            } else { live_now = sampled; }
        }
        last_live = live_now;
        if ddis != 0 {
            let changed = reprobe_ports(ddis);
            for ddi in 1..4u32 {
                if ddis & (1 << ddi) != 0 { super::extpipe::hpd_event(ddi, true, live_now & (1 << (20 + ddi)) != 0); }
            }
            if changed {
                let g = HPD_GEN.fetch_add(1, Ordering::AcqRel) + 1;
                ilog!("outputs: uevent drm change card0 (gen {})", g);
                crate::kenv::drm_hotplug(0, 0);
            }
        }
        // EDID retries (100/200/400/800 ms) for connectors kept in their previous state.
        let (rd, rchanged, rnext) = retry_due();
        retry_wait_ns = rnext.map_or(2_000_000_000, |ms| ms.max(1) * 1_000_000);
        if rchanged {
            for ddi in 1..4u32 {
                if rd & (1 << ddi) != 0 { super::extpipe::hpd_event(ddi, true, live_now & (1 << (20 + ddi)) != 0); }
            }
            let g = HPD_GEN.fetch_add(1, Ordering::AcqRel) + 1;
            ilog!("outputs: uevent drm change card0 (gen {}, EDID retry)", g);
            crate::kenv::drm_hotplug(0, 0);
        }
        for ddi in 1..4u32 {
            if shorts & (1 << ddi) != 0 { super::extpipe::hpd_event(ddi, false, live_now & (1 << (20 + ddi)) != 0); }
        }
        if !woke && now_ns() >= next_report {
            next_report = now_ns() + 300_000_000_000;
            ilog!("outputs: hpd stats: irqs {} wakes {} reprobes {} gen {} PCH_PORT_HOTPLUG 0x{:08x} SDEISR live 0x{:x}",
                HPD_IRQS.load(Ordering::Relaxed), HPD_WAKES.load(Ordering::Relaxed), HPD_REPROBES.load(Ordering::Relaxed),
                HPD_GEN.load(Ordering::Relaxed), m.r(PCH_PORT_HOTPLUG), live);
        }
    }
}
