//! Pipe B / DPLL1 / DDB bring-up self-tests (lane lapdispC2a; design
//! artifacts/notes/design-lapdisp2-2026-10-27.md lane C2). Everything is off
//! unless a knob asks, and nothing here lights a display:
//!
//!   `i915.pipeb_test=pll`     program DPLL1 for 148.5 MHz (HDMI 1080p60), wait
//!                             for lock, log the lock time, disable it again.
//!                             No DDI is mapped to the PLL.
//!   `i915.pipeb_test=dryrun`  the same, plus the whole pipe-B HDMI register
//!                             plan (Linux hsw_crtc_enable / intel_ddi_pre_enable_hdmi
//!                             on gen9) computed and LOGGED, never written; the
//!                             power wells it would take are taken and put back.
//!   `i915.pipeb_test=hdmi1|hdmi2`  the light-up (lane lapmulti-hdmi, needs a
//!                             monitor): wait <= 20 s for the HDMI connector on
//!                             DDI-B/C, light pipe B with colour bars and a moving
//!                             bar for 10 s through `extpipe`, then turn it off.
//!                             On the fake device the same sequence runs on the
//!                             register simulator (`sim.rs`) and logs its trace.
//!   `i915.pipeb_mode=WxH`     the self-test mode (default: the sink's first).
//!   `i915.hdmi_dvi=0|1`       0 = HDMI mode with an AVI infoframe (needs a sink
//!                             that takes it), default DVI mode.
//!   `i915.pipeb_stub=2`       QEMU (fake i915): a `KmsPipe2` whose modeset and
//!                             disable run the real sequencer on `SimHw`.
//!   `i915.ddb_test=1`         `kms::ddb_test`: shrink pipe A's DDB to half for
//!                             10 s on the panel alone, underruns must stay 0.
//!   `i915.pipeb_port=1|2`     DDI port for the plan (1 = B, default; 2 = C).
//!   `i915.pipeb_dpll=1|2|3`   the PLL to program (default 1; eDP owns DPLL0).
//!
//! All of it runs in one kthread started at the end of `kms::init`, skipped
//! on the fake device.

use alloc::string::String;

use super::ddb::skl_ddb_plan;
use super::hw::reg;
use super::power::{self, Dom};
use super::wrpll;
use super::{ilog, now_ns, opt, word, Device, Mmio};
use super::disphw::{DispHw, Guard, Pw};
use super::extpipe::{self, ExtPipes, HdmiReq};
use super::sim::SimHw;

use super::dpll::{cfgcr1, cfgcr2, pll_ctl, DPLL_CTRL1, DPLL_CTRL2, DPLL_STATUS, PLL_ENABLE};

use super::extpipe::Timing;
const M1080: Timing = Timing::M1080;

pub(super) fn init(d: &Device) {
    let test = word("i915.pipeb_test");
    let ddb = opt("i915.ddb_test") == Some(1);
    if d.fake && opt("i915.pipeb_stub") == Some(2) { sim_register(); }
    if test.is_none() && !ddb { return; }
    if d.fake && test.map_or(true, |t| !matches!(t, "hdmi1" | "hdmi2")) {
        ilog!("pipeb: i915.pipeb_test/ddb_test: skipped on the fake device (only hdmi1/hdmi2 run there, on the simulator)");
        return;
    }
    let fake = d.fake;
    if crate::kenv::sched::kthread::spawn("i915-pipeb", move || worker(test, ddb, fake)).is_none() {
        ilog!("pipeb: could not start the test thread");
    }
}

fn worker(test: Option<&'static str>, ddb: bool, fake: bool) {
    if ddb { super::kms::ddb_test(); }
    if fake {
        match test { Some("hdmi1") => sim_selftest(1), Some("hdmi2") => sim_selftest(2), _ => {} }
        return;
    }
    let m = super::kms::mmio();
    match test {
        None => {}
        Some("pll") => { let _ = pll_try(&m, opt("i915.pipeb_dpll").unwrap_or(1) as u32, M1080.clock); }
        Some("dryrun") => dryrun(&m),
        Some("hdmi1") => hdmi_selftest(&m, 1),
        Some("hdmi2") => hdmi_selftest(&m, 2),
        Some(t) => ilog!("pipeb: unknown i915.pipeb_test={} (want pll, dryrun, hdmi1, hdmi2)", t),
    }
}

// ---------------------------------------------------------------------------
// Real hardware: `DispHw` on the MMIO

/// The laptop's MMIO behind `DispHw`; always used through `Guard`.
struct KHw { m: Mmio }

fn dom(p: Pw) -> Dom { match p { Pw::Pw2 => Dom::Pw2, Pw::DdiBIo => Dom::DdiBIo, Pw::DdiCIo => Dom::DdiCIo } }

impl DispHw for KHw {
    fn r(&self, reg: u32) -> u32 { self.m.r(reg) }
    fn w(&self, reg: u32, v: u32) { self.m.w(reg, v) }
    fn wait(&self, reg: u32, mask: u32, val: u32, t: u64) -> Result<u64, u32> { self.m.wait(reg, mask, val, t) }
    fn udelay(&self, us: u64) {
        let t0 = now_ns();
        while now_ns().wrapping_sub(t0) < us * 1000 { core::hint::spin_loop(); }
    }
    fn now_ns(&self) -> u64 { now_ns() }
    fn aux(&self, ch: u8, tx: &[u8], rx: &mut [u8; 20]) -> Result<usize, &'static str> { super::outputs::aux_xfer(&self.m, ch, tx, rx) }
    fn pw_get(&self, pw: Pw) -> bool { power::get(&self.m, dom(pw)) }
    fn pw_put(&self, pw: Pw) { power::put(&self.m, dom(pw)) }
    fn pw_refs(&self, pw: Pw) -> u32 { power::refs(dom(pw)) }
    fn a_width(&self) -> u32 { super::kms::a_width() }
    fn a_wm(&self, blocks: u32) -> Option<[u32; 9]> { super::kms::a_wm(blocks) }
    fn plane_wm(&self, clock_khz: u32, htotal: u32, width: u32, blocks: u32) -> Option<[u32; 9]> {
        let lat = super::kms::skl_wm_latency(&self.m)?;
        let w = super::kms::skl_plane_wm(&lat, clock_khz as u64, htotal, width, blocks);
        (w[0] != 0).then_some(w)
    }
    fn ddb_reconfigure_a(&self, plane: (u32, u32), cursor: (u32, u32), wm: Option<[u32; 9]>) -> bool { super::kms::ddb_reconfigure(plane, cursor, wm) }
    fn sagv_off(&self) -> bool { super::kms::sagv_off() }
    fn sagv_restore(&self) { super::kms::sagv_restore() }
    fn log(&self, s: &str) { ilog!("{}", s); }
}

/// The real extra pipes (`i915.extpipe=1` registration in the DRM glue, and
/// the self-test). One lock: modesets are rare and slow.
static EXT: spin::Mutex<ExtPipes> = spin::Mutex::new(ExtPipes::new());

/// `/proc/i915` line while any extra pipe is or was configured.
pub(super) fn proc_line() -> Option<String> {
    let m = super::kms::mmio();
    if m.va == 0 { return None; }
    let x = EXT.try_lock()?;
    if x.ports.iter().all(|p| p.is_none()) && !x.tripped && power::refs(Dom::Pw2) == 0 { return None; }
    Some(x.proc_line(&KHw { m }, false))
}

/// A kernel `KmsTiming` (DRM units) as the sequencer's timing.
fn timing_of(t: &crate::kenv::kms::KmsTiming) -> extpipe::Timing {
    extpipe::Timing { clock: t.clock_khz, hd: t.h[0] as u32, hss: t.h[1] as u32, hse: t.h[2] as u32, ht: t.h[3] as u32,
                      vd: t.v[0] as u32, vss: t.v[1] as u32, vse: t.v[2] as u32, vt: t.v[3] as u32,
                      phsync: t.flags & 1 != 0, pvsync: t.flags & 4 != 0 }
}

/// Fill an XRGB8888 frame: eight colour bars and a 64 px white bar at x.
fn draw(va: usize, w: u32, h: u32, pitch: u32, x: u32) {
    const BARS: [u32; 8] = [0xFFFFFF, 0xFFFF00, 0x00FFFF, 0x00FF00, 0xFF00FF, 0xFF0000, 0x0000FF, 0x101010];
    for y in 0..h {
        let row = (va + (y * pitch) as usize) as *mut u32;
        for px in 0..w {
            let c = if y >= h - 48 && px >= x && px < x + 64 { 0xFFFFFF } else if y >= h - 48 { 0 } else { BARS[(px * 8 / w) as usize] };
            unsafe { row.add(px as usize).write(c); }
        }
    }
}

fn hdmi_selftest(m: &Mmio, ddi: u8) {
    // Wait for the connector (HPD thread reprobes it).
    let t0 = now_ns();
    let info = loop {
        if let Some((_, i)) = super::outputs::conn_on_ddi(ddi, true) { if i.connected && i.nmodes > 0 { break i; } }
        if now_ns().wrapping_sub(t0) > 20_000_000_000 { ilog!("pipeb: hdmi{}: no connected HDMI connector on DDI-{} within 20 s (i915.extout=1 and a monitor needed)", ddi, (b'A' + ddi) as char); return; }
        crate::kenv::sched::kthread::msleep(250);
    };
    let mut t = info.modes[0];
    if let Some(w) = word("i915.pipeb_mode") {
        let mut it = w.split(|c| c == 'x' || c == '@');
        if let (Some(a), Some(b)) = (it.next().and_then(|s| s.parse::<u16>().ok()), it.next().and_then(|s| s.parse::<u16>().ok())) {
            if let Some(&f) = info.modes[..info.nmodes].iter().find(|x| x.h[0] == a && x.v[0] == b) { t = f; }
        }
    }
    let tm = timing_of(&t);
    let pi = super::outputs::port_info(ddi);
    let pitch = (tm.hd * 4 + 255) & !255;
    let size = pitch as u64 * tm.vd as u64;
    let Some(gaddr) = super::kms::selftest_slot() else { ilog!("pipeb: hdmi{}: scanout slot busy", ddi); return };
    if size > super::kms::SLOT_BYTES { ilog!("pipeb: hdmi{}: {}x{} does not fit a scanout slot", ddi, tm.hd, tm.vd); return; }
    let pages = (size + 4095) / 4096;
    let order = (64 - (pages - 1).leading_zeros()) as usize;
    let Some(phys) = crate::kenv::mm::buddy::alloc(order) else { ilog!("pipeb: hdmi{}: out of memory", ddi); return };
    let va = crate::kenv::mm::phys_to_virt(phys) as usize;
    draw(va, tm.hd, tm.vd, pitch, 0);
    super::kms::flush_for_display(phys as u64, size);
    for i in 0..pages { super::kms::gsm_write(gaddr / 4096 + i, super::hw::ggtt_pte(phys as u64 + i * 4096)); }
    let req = HdmiReq {
        pipe: ddi as u32, port: ddi as u32, t: tm, dvi: opt("i915.hdmi_dvi") != Some(0),
        level: pi.and_then(|p| p.level), iboost: None, lane_rev: false,
        surf: gaddr as u32, pitch, max_tmds_khz: pi.map_or(0, |p| p.max_tmds_khz),
        cdclk_khz: super::outputs::cdclk_khz(m).unwrap_or(0), wide: tm.hd * 9 == tm.vd * 16,
    };
    let hw = KHw { m: *m };
    let g = Guard::new(&hw);
    let u0 = super::kms::underruns();
    ilog!("pipeb: hdmi{}: lighting pipe {} on DDI-{} {}x{} {} kHz ({}), fb {} KiB at GGTT 0x{:x}",
          ddi, ['B', 'C'][ddi as usize - 1], (b'A' + ddi) as char, tm.hd, tm.vd, tm.clock, if req.dvi { "DVI mode" } else { "HDMI mode" }, size >> 10, gaddr);
    let r = EXT.lock().enable_hdmi(&g, req);
    match r {
        Err(e) => ilog!("pipeb: hdmi{}: enable failed: {:?}", ddi, e),
        Ok(()) => {
            let f = |pipe: u32| m.r(0x70040 + 0x1000 * pipe);
            let f0 = f(ddi as u32);
            let t0 = now_ns();
            let mut x = 0u32;
            let mut f1 = 0;
            while now_ns().wrapping_sub(t0) < 10_000_000_000 {
                x = (x + 8) % (tm.hd - 64);
                draw(va, tm.hd, tm.vd, pitch, x);
                super::kms::flush_for_display(phys as u64, size);
                m.w(0x7019C + 0x1000 * ddi as u32, gaddr as u32);
                crate::kenv::sched::kthread::msleep(16);
                if f1 == 0 && now_ns().wrapping_sub(t0) >= 1_000_000_000 { f1 = f(ddi as u32).wrapping_sub(f0); }
            }
            let f10 = f(ddi as u32).wrapping_sub(f0);
            ilog!("pipeb: hdmi{}: frames +{} at 1 s, +{} at 10 s; pipe A underruns {}", ddi, f1, f10, super::kms::underruns() - u0);
            let u = super::kms::underruns();
            EXT.lock().disable_pipe(&g, ddi as u32);
            ilog!("pipeb: hdmi{}: off, A underruns {} total; {}", ddi, u, g.violations().len());
        }
    }
    power::report(m, "hdmi self-test, end");
    ilog!("pipeb: hdmi{} done; power: PW2 refs {}; guard violations {}", ddi, power::refs(Dom::Pw2), g.violations().len());
    for i in 0..pages { super::kms::gsm_write(gaddr / 4096 + i, 0); }
    crate::kenv::mm::buddy::free(phys, order);
}

// ---------------------------------------------------------------------------
// QEMU: the real sequencer on the register simulator (`i915.pipeb_stub=2`)

struct SimState { hw: SimHw, x: ExtPipes }
static SIM: spin::Mutex<Option<SimState>> = spin::Mutex::new(None);

fn sim_req(pipe: u32, port: u32, t: extpipe::Timing, surf: u32) -> HdmiReq {
    HdmiReq { pipe, port, t, dvi: true, level: None, iboost: None, lane_rev: false, surf, pitch: t.hd * 4,
              max_tmds_khz: 0, cdclk_khz: 337_500, wide: true }
}

/// `i915.fake=2 i915.pipeb_test=hdmi1|hdmi2`: enable, 2 s of simulated
/// frames, disable; the register trace and the guard/DDB verdicts are logged.
fn sim_selftest(ddi: u8) {
    let hw = SimHw::new();
    let g = Guard::new(&hw);
    let mut x = ExtPipes::new();
    let r = x.enable_hdmi(&g, sim_req(ddi as u32, ddi as u32, M1080, 0x1000_0000));
    ilog!("pipeb: sim hdmi{}: enable {:?}; {} writes; DDB A {:?} B/C {:?}/{:?}; frames {}", ddi, r, hw.trace().len(),
          hw.latched(0), hw.latched(1), hw.latched(2), hw.r(0x70040 + 0x1000 * ddi as u32));
    hw.udelay(2_000_000);
    ilog!("pipeb: sim hdmi{}: frames +{} after 2 s", ddi, hw.r(0x70040 + 0x1000 * ddi as u32));
    if r.is_ok() { x.disable_pipe(&g, ddi as u32); }
    ilog!("pipeb: sim hdmi{}: off; PW2 refs {}; DDB A {:?}; violations {:?} {:?}; trace {} lines", ddi, hw.pw_refs(Pw::Pw2), hw.latched(0),
          hw.violations(), g.violations(), hw.trace().len());
    for l in hw.trace() { ilog!("pipeb: trace {}", l); }
}

static SIM_TICK: crate::kenv::sched::ksync::KSemaphore = crate::kenv::sched::ksync::KSemaphore::new(0);
static SIM_PENDING: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
static SIM_FRAME: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
static SIM_MODE: spin::Mutex<Option<(u32, u32, u32)>> = spin::Mutex::new(None);

fn sim_modeset(conn_idx: usize, t: &crate::kenv::kms::KmsTiming) -> Result<(), crate::DriverError> {
    let mut g = SIM.lock();
    let st = g.as_mut().ok_or(crate::DriverError::NotFound)?;
    if st.x.ports[0].is_some() { st.x.disable_pipe(&Guard::new(&st.hw), 1); }
    let tm = timing_of(t);
    let r = {
        let guard = Guard::new(&st.hw);
        st.x.enable_hdmi(&guard, sim_req(1, 1, tm, 0x1000_0000))
    };
    match r {
        Ok(()) => {
            let tot = tm.ht as u64 * tm.vt as u64;
            *SIM_MODE.lock() = Some((tm.hd, tm.vd, if tot > 0 { ((tm.clock as u64 * 1000 + tot / 2) / tot) as u32 } else { 60 }));
            ilog!("drm: CRTC 2 modeset {}x{} conn 0x{:x} (extpipe on the simulator)", tm.hd, tm.vd, crate::kenv::kms::EXT_CONN_BASE as usize + conn_idx);
            Ok(())
        }
        Err(e) => { ilog!("drm: CRTC 2 modeset failed: {:?}", e); Err(if e.errno() == 22 { crate::DriverError::InvalidParameter } else { crate::DriverError::Io }) }
    }
}

fn sim_disable() {
    if let Some(st) = SIM.lock().as_mut() { st.x.disable_all(&Guard::new(&st.hw)); }
    *SIM_MODE.lock() = None;
}

fn sim_queue(token: u32, _sx: u32, _sy: u32, ev: u32) -> Result<(), crate::DriverError> {
    if let Some(st) = SIM.lock().as_mut() { Guard::new(&st.hw).w(0x7119C, token << 12); }
    sim_event(ev);
    Ok(())
}
fn sim_event(ev: u32) { if ev != 0 { SIM_PENDING.store(ev, core::sync::atomic::Ordering::Release); } }
fn sim_busy() -> bool { SIM_PENDING.load(core::sync::atomic::Ordering::Acquire) != 0 }
fn sim_wait_idle(timeout_ns: u64) -> bool {
    let t0 = now_ns();
    while sim_busy() {
        if now_ns().wrapping_sub(t0) > timeout_ns { return false; }
        let _ = SIM_TICK.down_timeout(1_000_000);
    }
    true
}
fn sim_mode() -> Option<(u32, u32, u32)> { *SIM_MODE.lock() }

static SIMPIPE: crate::kenv::kms::KmsPipe2 = crate::kenv::kms::KmsPipe2 {
    name: "extpipe-sim", modeset: sim_modeset, disable: sim_disable, queue: sim_queue, event: sim_event, busy: sim_busy,
    wait_idle: sim_wait_idle, cursor: None, mode: sim_mode, dumb_ok: true,
};

fn sim_worker() {
    loop {
        let _ = SIM_TICK.down_timeout(16_666_667);
        let seq = SIM_FRAME.fetch_add(1, core::sync::atomic::Ordering::AcqRel) + 1;
        let ev = SIM_PENDING.swap(0, core::sync::atomic::Ordering::AcqRel);
        if ev != 0 { crate::kenv::drm::ext_event_complete(ev, seq, now_ns()); }
    }
}

fn sim_register() {
    *SIM.lock() = Some(SimState { hw: SimHw::new(), x: ExtPipes::new() });
    if crate::kenv::sched::kthread::spawn("i915-pipeb-sim", sim_worker).is_none() { ilog!("drm: pipeb sim: could not start the vblank thread"); return; }
    crate::kenv::kms::register_pipe2(&SIMPIPE);
    ilog!("drm: 2 CRTCs (pipe B: extpipe sequencer on the register simulator)");
}

/// Program DPLL `id` for `clock_khz`, wait for the lock, log it, disable it
/// again and put back the CTRL1 field and CFGCRs. Refuses a PLL anything
/// else uses. Returns the lock time in us.
fn pll_try(m: &Mmio, id: u32, clock_khz: u32) -> Option<u64> {
    if !(1..=3).contains(&id) { ilog!("pipeb: i915.pipeb_dpll={}: want 1..3 (DPLL0 is eDP's)", id); return None; }
    let Some(p) = wrpll::calculate(clock_khz, wrpll::REF_KHZ) else {
        ilog!("pipeb: no WRPLL divider for {} kHz", clock_khz);
        return None;
    };
    let (ctl, c1, c2, st) = (m.r(pll_ctl(id)), m.r(DPLL_CTRL1), m.r(DPLL_CTRL2), m.r(DPLL_STATUS));
    if ctl & PLL_ENABLE != 0 || st & (1 << (id * 8)) != 0 {
        ilog!("pipeb: DPLL{} is in use (ctl 0x{:08x} status 0x{:08x}); not touching it", id, ctl, st);
        return None;
    }
    for port in 0..5u32 {
        if c2 & (1 << (3 * port)) != 0 && (c2 >> (3 * port + 1)) & 3 == id {
            ilog!("pipeb: DPLL{} is mapped to DDI port {} (CTRL2 0x{:08x}); not touching it", id, port, c2);
            return None;
        }
    }
    let (o1, o2) = (m.r(cfgcr1(id)), m.r(cfgcr2(id)));
    let sh = 6 * id;
    // OVERRIDE (bit 0 of the field) | HDMI_MODE (bit 5); rate bits stay 0.
    m.w(DPLL_CTRL1, (c1 & !(0x3F << sh)) | 1 << sh | 1 << (sh + 5));
    m.w(cfgcr1(id), p.cfgcr1());
    m.w(cfgcr2(id), p.cfgcr2());
    let _ = m.r(cfgcr2(id));
    m.w(pll_ctl(id), ctl | PLL_ENABLE);
    let lock = m.wait(DPLL_STATUS, 1 << (id * 8), 1 << (id * 8), 5000);
    m.w(pll_ctl(id), m.r(pll_ctl(id)) & !PLL_ENABLE);
    let off = m.wait(DPLL_STATUS, 1 << (id * 8), 0, 5000).is_ok();
    m.w(DPLL_CTRL1, (m.r(DPLL_CTRL1) & !(0x3F << sh)) | (c1 & (0x3F << sh)));
    m.w(cfgcr1(id), o1);
    m.w(cfgcr2(id), o2);
    match lock {
        Ok(us) => ilog!("pipeb: DPLL{} {} kHz dco {} kHz p {} (p0 {} p1 {} p2 {}) cfgcr1 0x{:08x} cfgcr2 0x{:08x} locked in {} us, disabled{}",
                        id, clock_khz, p.dco_khz, p.p, p.p0, p.p1, p.p2, p.cfgcr1(), p.cfgcr2(), us, if off { "" } else { " (lock bit still set!)" }),
        Err(s) => ilog!("pipeb: DPLL{} {} kHz cfgcr1 0x{:08x} cfgcr2 0x{:08x}: NOT locked in 5 ms (DPLL_STATUS 0x{:08x}), disabled",
                        id, clock_khz, p.cfgcr1(), p.cfgcr2(), s),
    }
    lock.ok()
}

fn dryrun(m: &Mmio) {
    let port = (opt("i915.pipeb_port").unwrap_or(1) as u32).clamp(1, 2);
    let id = opt("i915.pipeb_dpll").unwrap_or(1) as u32;
    let mode = &M1080;
    let Some(p) = wrpll::calculate(mode.clock, wrpll::REF_KHZ) else { ilog!("pipeb: dryrun: no WRPLL divider"); return };
    let wa = (m.r(reg::pipe(reg::PIPESRC_A, 0)) >> 16 & 0x1FFF) + 1;
    let Some(((ps, pe), (cs, ce))) = skl_ddb_plan(super::kms::DDB_SIZE, &[wa, mode.hd], 1, 0) else { ilog!("pipeb: dryrun: no DDB plan"); return };
    let a = skl_ddb_plan(super::kms::DDB_SIZE, &[wa, mode.hd], 0, 0).map(|(pl, c)| (pl.0, c.1)).unwrap_or((0, 0));
    let wm = super::kms::skl_wm_latency(m).map(|lat| super::kms::skl_plane_wm(&lat, mode.clock as u64, mode.ht, mode.hd, pe - ps));
    // 0: power
    let io = Dom::ddi_io(port);
    let up = power::get(m, Dom::Pw2) & io.map_or(true, |d| power::get(m, d));
    power::report(m, "dryrun, wells taken");
    ilog!("pipeb: dryrun {}x{} {} kHz DDI-{} DPLL{}: WRPLL dco {} kHz p {} (p0 {} p1 {} p2 {}); wells up {}; DDB A [{},{}) B [{},{}) (cursor B [{},{})); WM B lvl0 {:08x}",
          mode.hd, mode.vd, mode.clock, (b'A' + port as u8) as char, id, p.dco_khz, p.p, p.p0, p.p1, p.p2, up, a.0, a.1, ps, ce, cs, ce,
          wm.map_or(0, |w| w[0]));
    let req = HdmiReq { pipe: 1, port, t: *mode, dvi: true, level: None, iboost: None, lane_rev: false, surf: 0, pitch: mode.hd * 4,
                        max_tmds_khz: 0, cdclk_khz: 0, wide: true };
    let alloc = extpipe::PlaneAlloc { plane: (ps, pe), cursor: (cs, ce), wm };
    for gr in extpipe::hdmi_enable_groups(&req, id, &p, &alloc) {
        for op in &gr.ops { ilog!("pipeb: plan  {}", op.describe()); }
    }
    let lock = pll_try(m, id, mode.clock);
    if let Some(d) = io { power::put(m, d); }
    power::put(m, Dom::Pw2);
    power::report(m, "dryrun, end");
    ilog!("pipeb: dryrun done: DPLL{} {}; power: PW2 refs {} at end", id, if lock.is_some() { "locked" } else { "not locked" }, power::refs(Dom::Pw2));
}
