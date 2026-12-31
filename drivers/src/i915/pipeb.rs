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
//!   `i915.pipeb_test=dp1|dp2`  the same on a DP sink (lane lapmulti-dp, also a USB-C
//!                             DP-in sink through DDI-B/C): DPCD caps, link training
//!                             with fallback, 10 s of bars, off. `i915.dp_rate=6|10|20`
//!                             (DPCD code: RBR/HBR/HBR2) and `i915.dp_lanes=1|2|4` force
//!                             the first link config; `i915.dp_tps3=0` forces TPS2. On
//!                             the fake device it runs on SimHw + a simulated sink
//!                             (`i915.dp_simfail=hbr2cr|lane3|eq` makes it fail training
//!                             so the fallback logs show).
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
    DEVID.store(d.func.device_id() as u32, core::sync::atomic::Ordering::Relaxed);
    extpipe::set_hpd_hook(hpd_hook);
    let test = word("i915.pipeb_test");
    let ddb = opt("i915.ddb_test") == Some(1);
    if d.fake && opt("i915.pipeb_stub") == Some(2) { sim_register(); }
    if d.fake && opt("i915.pipeb_stub") == Some(4) { *SIM.lock() = Some(SimState { hw: sim_hw(), x: ExtPipes::new(), sinks: [None, None], cur: [None, None] }); }
    if test.is_none() && !ddb { return; }
    if d.fake && test.map_or(true, |t| !matches!(t, "hdmi1" | "hdmi2" | "dp1" | "dp2")) {
        ilog!("pipeb: i915.pipeb_test/ddb_test: skipped on the fake device (only hdmi1/hdmi2/dp1/dp2 run there, on the simulator)");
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
        match test { Some("hdmi1") => sim_selftest(1), Some("hdmi2") => sim_selftest(2), Some("dp1") => sim_selftest_dp(1), Some("dp2") => sim_selftest_dp(2), _ => {} }
        return;
    }
    let m = super::kms::mmio();
    match test {
        None => {}
        Some("pll") => { let _ = pll_try(&m, opt("i915.pipeb_dpll").unwrap_or(1) as u32, M1080.clock); }
        Some("dryrun") => dryrun(&m),
        Some("hdmi1") => hdmi_selftest(&m, 1),
        Some("hdmi2") => hdmi_selftest(&m, 2),
        Some("dp1") => ext_selftest(&m, 1, true),
        Some("dp2") => ext_selftest(&m, 2, true),
        Some(t) => ilog!("pipeb: unknown i915.pipeb_test={} (want pll, dryrun, hdmi1, hdmi2, dp1, dp2)", t),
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
        let w = super::kms::skl_plane_wm_scanout(&lat, clock_khz as u64, htotal, width, blocks);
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

/// Every extra pipe off (kexec quiesce, system suspend): the next kernel / the
/// resumed one must not inherit a lit DDI-B/C pipe with a live fb scanout.
/// Never blocks (a modeset holding `EXT` is reported, not waited for).
pub(super) fn disable_all_real(why: &str) -> Option<String> {
    if let Some(st) = SIM.try_lock().as_mut().and_then(|g| g.as_mut()) {
        if st.cur.iter().all(|c| c.is_none()) { return None; }
        let g = Guard::new(&st.hw);
        st.x.disable_all(&g);
        st.cur = [None, None];
        return Some(alloc::format!("extpipe: all extra pipes off for {} (sim)", why));
    }
    let m = super::kms::mmio();
    if m.va == 0 || super::kms::fake() { return None; }
    let Some(mut x) = EXT.try_lock() else { return Some(alloc::format!("extpipe: busy, not disabled for {}", why)) };
    if x.ports.iter().all(|p| p.is_none()) { return None; }
    let hw = KHw { m };
    x.disable_all(&Guard::new(&hw));
    if let Some(mut c) = REAL_CUR.try_lock() { *c = [None, None]; }
    Some(alloc::format!("extpipe: all extra pipes off for {}", why))
}

/// What the compositor last committed (hardware config of pipe B / C), kept so
/// suspend can restore it. Written by `pipes_apply` after a successful commit.
static LAST_CFG: spin::Mutex<crate::kenv::kms::KmsPipeCfg> = spin::Mutex::new([None, None]);
/// Pipes lit at suspend: (connector, timing, EDID signature).
static SAVED: spin::Mutex<[Option<(usize, crate::kenv::kms::KmsTiming, u64)>; 2]> = spin::Mutex::new([None, None]);

pub(super) fn note_applied(cfg: &crate::kenv::kms::KmsPipeCfg) { *LAST_CFG.lock() = *cfg; }

/// Connector index lit on each extra pipe (simulator or hardware).
fn lit_conns() -> [Option<usize>; 2] {
    if let Some(st) = SIM.lock().as_ref() { return [st.cur[0].map(|c| c.0), st.cur[1].map(|c| c.0)]; }
    let c = REAL_CUR.lock();
    [c[0].map(|c| c.0), c[1].map(|c| c.0)]
}

/// Suspend: remember the lit pipes (Linux duplicates the atomic state), then turn them off.
pub(super) fn pm_suspend_pipes() -> Option<String> {
    let lit = lit_conns();
    let cfg = *LAST_CFG.lock();
    let mut s = [None, None];
    for p in 0..2 {
        if let (Some(c), Some((cc, t))) = (lit[p], cfg[p]) {
            if c == cc { s[p] = Some((c, t, super::outputs::conn_sig(c).map_or(0, |x| x.1))); }
        }
    }
    *SAVED.lock() = s;
    disable_all_real("suspend")
}

/// Resume: re-enable each saved pipe whose connector shows the same sink; drop the rest
/// (the compositor learns of a change through the hotplug uevent).
pub(super) fn pm_resume_pipes() -> Option<String> {
    let saved = core::mem::replace(&mut *SAVED.lock(), [None, None]);
    if saved.iter().all(|s| s.is_none()) { return None; }
    let keep = extpipe::restore_pipes([saved[0].map(|s| (s.0, s.2)), saved[1].map(|s| (s.0, s.2))], &|c| super::outputs::conn_sig(c));
    let mut cfg: crate::kenv::kms::KmsPipeCfg = [None, None];
    for p in 0..2 { if keep[p] { cfg[p] = saved[p].map(|s| (s.0, s.1)); } }
    if cfg.iter().all(|c| c.is_none()) { return Some(String::from("extpipe: no saved pipe restored (sink changed)")); }
    let r = if sim_active() { sim_apply(&cfg) } else { real_apply(&cfg) };
    Some(alloc::format!("extpipe: restored {}{} -> {}", if cfg[0].is_some() { "B " } else { "" }, if cfg[1].is_some() { "C" } else { "" },
        match r { Some(Ok(())) => "ok", Some(Err(_)) => "failed", None => "not active" }))
}

/// Last close of the DRM node by the extra-pipe owner (compositor exit or crash, Linux
/// lastclose -> fbdev restore) and every `i915-hpd` wake with no master: lit pipes whose
/// connector is disconnected go off (their sink is gone and nobody will ever commit them off).
/// Pipes with a live sink stay lit.
pub(super) fn sweep_dead_pipes(why: &str) -> Option<String> {
    let connected = |c: usize| super::outputs::conn_sig(c).map_or(false, |s| s.0);
    if let Some(st) = SIM.try_lock().as_mut().and_then(|g| g.as_mut()) {
        // `dead` is computed under the lock: a relight cannot slip in between.
        let dead = extpipe::sweep_cur(&mut st.cur, &|c| c.0, &connected);
        if !dead[0] && !dead[1] { return None; }
        let g = Guard::new(&st.hw);
        for p in 0..2 { if dead[p] { st.x.disable_pipe(&g, p as u32 + 1); } }
        return Some(alloc::format!("extpipe: pipes without a sink off for {} (sim)", why));
    }
    let m = super::kms::mmio();
    if m.va == 0 || super::kms::fake() { return None; }
    let (mut x, mut cur) = (EXT.try_lock()?, REAL_CUR.try_lock()?);
    // Decide only now that EXT and REAL_CUR are held: a new master's real_apply may have relit
    // a pipe since the caller last looked, and turning that one off would black the screen.
    let dead = extpipe::sweep_cur(&mut *cur, &|c| c.0, &connected);
    if !dead[0] && !dead[1] { return None; }
    let hw = KHw { m };
    let g = Guard::new(&hw);
    for p in 0..2 {
        if dead[p] { x.disable_pipe(&g, p as u32 + 1); ON_TOKEN[p].store(0, core::sync::atomic::Ordering::Release); }
    }
    Some(alloc::format!("extpipe: pipes without a sink off for {}", why))
}

/// Pipe-A underrun watcher (the `i915-hpd` thread, every wake): the breaker
/// trips once extra pipes are lit and pipe A keeps underrunning.
pub(super) fn watch_underruns() {
    // Unplug with nobody to turn the pipe off (no DRM master): sweep it here.
    if !crate::kenv::any_master() { if let Some(l) = sweep_dead_pipes("unplug, no master") { ilog!("{}", l); } }
    let m = super::kms::mmio();
    if m.va == 0 || super::kms::fake() { return; }
    let Some(mut x) = EXT.try_lock() else { return };
    let hw = KHw { m };
    if x.watch(&Guard::new(&hw), super::kms::underruns()) {
        if let Some(mut c) = REAL_CUR.try_lock() { *c = [None, None]; }
        ilog!("extpipe: pipe A underruns while extra pipes were lit: breaker tripped, extra pipes off");
    }
}

/// `/proc/i915` line while any extra pipe is or was configured.
pub(super) fn proc_line() -> Option<String> {
    if let Some(st) = SIM.try_lock().and_then(|g| g.as_ref().map(|s| s.x.proc_line(&s.hw, false))) { return Some(st); }
    let m = super::kms::mmio();
    if m.va == 0 { return None; }
    let x = EXT.try_lock()?;
    if x.ports.iter().all(|p| p.is_none()) && !x.tripped && power::refs(Dom::Pw2) == 0 { return None; }
    Some(x.proc_line(&KHw { m }, false))
}

/// SimHw whose pipe A DDB moves reach the live cursor, as `kms::ddb_reconfigure` does on hardware.
fn sim_hw() -> SimHw {
    let hw = SimHw::new();
    hw.on_cursor_ddb.set(Some(|c| super::cursor::with_cur(|| super::cursor::set_ddb(super::ddb::ddb_entry(c.0, c.1)))));
    hw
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

fn hdmi_selftest(m: &Mmio, ddi: u8) { ext_selftest(m, ddi, false) }

/// DPCD caps of the sink on DDI `ddi` (wells held around the read) and the
/// knobs `i915.dp_rate` (DPCD code 6/10/20), `dp_lanes`, `dp_tps3`.
fn dp_cfg(g: &Guard<'_, KHw>, ddi: u8, pi: Option<super::outputs::PortInfo>) -> Option<super::dp::DpCfg> {
    if pi.map_or(false, |p| p.aux != ddi) {
        ilog!("pipeb: dp{}: AUX channel {} differs from the DDI (VBT)", ddi, pi.map_or(0, |p| p.aux));
    }
    let ch = pi.map_or(ddi, |p| p.aux);
    let io = Pw::ddi_io(ddi as u32)?;
    g.pw_get(Pw::Pw2);
    g.pw_get(io);
    let caps = super::dp::read_caps(g, ch, ddi as u32);
    g.pw_put(io);
    g.pw_put(Pw::Pw2);
    let caps = match caps { Ok(c) => c, Err(e) => { ilog!("pipeb: dp{}: DPCD caps unreadable ({:?})", ddi, e); return None; } };
    ilog!("pipeb: dp{}: sink DPCD rev 0x{:02x} max rate 0x{:02x} x{} lanes{}{}{}", ddi, caps.rev, caps.max_rate, caps.max_lanes,
          if caps.enhanced { ", enhanced" } else { "" }, if caps.tps3 { ", TPS3" } else { "" }, if caps.dfp { ", branch device" } else { "" });
    Some(super::dp::DpCfg { ch, caps, force_rate: opt("i915.dp_rate").unwrap_or(0) as u8, force_lanes: opt("i915.dp_lanes").unwrap_or(0) as u8,
                            tps3: opt("i915.dp_tps3") != Some(0), normal_late: opt("i915.dp_normal_late") == Some(1), devid: DEVID.load(core::sync::atomic::Ordering::Relaxed) as u16 })
}

static DEVID: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);

/// `i915.pipeb_test=hdmi1|hdmi2|dp1|dp2` on the real hardware.
fn ext_selftest(m: &Mmio, ddi: u8, dp: bool) {
    let kind = if dp { "dp" } else { "hdmi" };
    // Wait for the connector (HPD thread reprobes it).
    let t0 = now_ns();
    let info = loop {
        if let Some((_, i)) = super::outputs::conn_on_ddi(ddi, !dp) { if i.connected && i.nmodes > 0 { break i; } }
        if now_ns().wrapping_sub(t0) > 20_000_000_000 { ilog!("pipeb: {}{}: no connected {} connector on DDI-{} within 20 s (i915.extout=1 and a monitor needed)", kind, ddi, if dp { "DP" } else { "HDMI" }, (b'A' + ddi) as char); return; }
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
    let Some(gaddr) = super::kms::selftest_slot() else { ilog!("pipeb: {}{}: scanout slot busy", kind, ddi); return };
    if size > super::kms::SLOT_BYTES { ilog!("pipeb: {}{}: {}x{} does not fit a scanout slot", kind, ddi, tm.hd, tm.vd); return; }
    let pages = (size + 4095) / 4096;
    let order = (64 - (pages - 1).leading_zeros()) as usize;
    let Some(phys) = crate::kenv::mm::buddy::alloc(order) else { ilog!("pipeb: {}{}: out of memory", kind, ddi); return };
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
    ilog!("pipeb: {}{}: lighting pipe {} on DDI-{} {}x{} {} kHz ({}), fb {} KiB at GGTT 0x{:x}",
          kind, ddi, ['B', 'C'][ddi as usize - 1], (b'A' + ddi) as char, tm.hd, tm.vd, tm.clock, if req.dvi { "DVI mode" } else { "HDMI mode" }, size >> 10, gaddr);
    let r = if dp {
        match dp_cfg(&g, ddi, pi) {
            Some(cfg) => EXT.lock().enable_dp(&g, req, cfg),
            None => { power::report(m, "dp self-test, no sink caps"); return; }
        }
    } else { EXT.lock().enable_hdmi(&g, req) };
    match r {
        Err(e) => ilog!("pipeb: {}{}: enable failed: {:?}", kind, ddi, e),
        Ok(()) => {
            let f = |pipe: u32| m.r(0x70040 + 0x1000 * pipe);
            let f0 = f(ddi as u32);
            let t0 = now_ns();
            let mut x = 0u32;
            let mut f1 = 0;
            while now_ns().wrapping_sub(t0) < 10_000_000_000 {
                if REAL_CUR.lock()[ddi as usize - 1].is_some() { ilog!("pipeb: {}{}: a client took the pipe over; self-test scanout released", kind, ddi); break; }
                x = (x + 8) % (tm.hd - 64);
                draw(va, tm.hd, tm.vd, pitch, x);
                super::kms::flush_for_display(phys as u64, size);
                m.w(0x7019C + 0x1000 * ddi as u32, gaddr as u32);
                crate::kenv::sched::kthread::msleep(16);
                if f1 == 0 && now_ns().wrapping_sub(t0) >= 1_000_000_000 { f1 = f(ddi as u32).wrapping_sub(f0); }
            }
            let f10 = f(ddi as u32).wrapping_sub(f0);
            ilog!("pipeb: {}{}: frames +{} at 1 s, +{} at 10 s; pipe A underruns {}", kind, ddi, f1, f10, super::kms::underruns() - u0);
            let u = super::kms::underruns();
            if REAL_CUR.lock()[ddi as usize - 1].is_none() { EXT.lock().disable_pipe(&g, ddi as u32); }
            ilog!("pipeb: {}{}: off, A underruns {} total; {}", kind, ddi, u, g.violations().len());
        }
    }
    power::report(m, "hdmi self-test, end");
    ilog!("pipeb: {}{} done; power: PW2 refs {}; guard violations {}", kind, ddi, power::refs(Dom::Pw2), g.violations().len());
    for i in 0..pages { super::kms::gsm_write(gaddr / 4096 + i, 0); }
    crate::kenv::mm::buddy::free(phys, order);
}

// ---------------------------------------------------------------------------
// QEMU: the real sequencer on the register simulator (`i915.pipeb_stub=2`)

struct SimState {
    hw: SimHw, x: ExtPipes,
    /// Simulated DP sink behind DDI B / C (created on the first DP enable).
    sinks: [Option<super::sim_sink::SinkHandle>; 2],
    /// What `sim_apply` lit on pipe B / C: (connector index, pixel clock, hdisplay, vdisplay).
    cur: [Option<(usize, u32, u16, u16)>; 2],
}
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

/// `i915.fake=2 i915.pipeb_test=dp1|dp2`: DP enable on the simulator with a
/// simulated sink (4 lanes HBR2), 2 s of frames, a link loss + retrain, disable.
fn sim_selftest_dp(ddi: u8) {
    use super::sim_sink::SimSink;
    use super::dp_train::*;
    let hw = SimHw::new();
    let g = Guard::new(&hw);
    let mut s = SimSink::new(ddi as u32, HBR2, 4);
    let fail = word("i915.dp_simfail");
    match fail {
        Some("hbr2cr") => s.cr_fail_rates = alloc::vec![HBR2],
        Some("lane3") => s.dead_lanes = 1 << 3,
        Some("eq") => s.eq_fail_rates = alloc::vec![HBR2],
        _ => {}
    }
    let mut b = [0u8; 16];
    b.copy_from_slice(&s.dpcd[..16]);
    let h = s.into_handle();
    hw.set_sink(ddi, alloc::boxed::Box::new(h.clone()));
    let cfg = super::dp::DpCfg { ch: ddi, caps: DpCaps::parse(&b), force_rate: opt("i915.dp_rate").unwrap_or(if fail.is_some() { 20 } else { 0 }) as u8,
                                 force_lanes: opt("i915.dp_lanes").unwrap_or(if fail.is_some() { 4 } else { 0 }) as u8, tps3: opt("i915.dp_tps3") != Some(0), normal_late: opt("i915.dp_normal_late") == Some(1), devid: 0x5917 };
    let mut x = ExtPipes::new();
    let r = x.enable_dp(&g, sim_req(ddi as u32, ddi as u32, M1080, 0x1000_0000), cfg);
    let (rate, lanes, fb) = x.ports[ddi as usize - 1].as_ref().and_then(|p| p.dp.as_ref()).map_or((0, 0, 0), |d| (d.link.rate, d.link.lanes, d.fallbacks));
    ilog!("pipeb: sim dp{}: enable {:?}; link 0x{:02x} x{} ({} fallbacks); {} writes; DDB A {:?} B/C {:?}/{:?}; trained {}", ddi, r, rate, lanes, fb,
          hw.trace().len(), hw.latched(0), hw.latched(1), hw.latched(2), h.borrow().trained);
    hw.udelay(2_000_000);
    ilog!("pipeb: sim dp{}: frames +{} after 2 s", ddi, hw.r(0x70040 + 0x1000 * ddi as u32));
    if r.is_ok() {
        h.borrow_mut().lose_link();
        let st = x.hpd(&g, ddi as u32, false, true);
        ilog!("pipeb: sim dp{}: link lost -> {:?}; link_bad {}; retrains {}", ddi, st, x.ddi_bad(ddi as u32),
              x.ports[ddi as usize - 1].as_ref().and_then(|p| p.dp.as_ref()).map_or(0, |d| d.retrains));
        x.disable_pipe(&g, ddi as u32);
    }
    ilog!("pipeb: sim dp{}: off; PW2 refs {}; DDB A {:?}; violations {:?} {:?}; trace {} lines", ddi, hw.pw_refs(Pw::Pw2), hw.latched(0),
          hw.violations(), g.violations(), hw.trace().len());
    for l in hw.trace() { ilog!("pipeb: trace {}", l); }
}

/// Lane count of the lit DP link on `ddi`, 0 when none is up.
pub(super) fn dp_lit_lanes(ddi: u32) -> u32 {
    EXT.lock().ports.get(ddi as usize - 1).and_then(|p| p.as_ref()).and_then(|p| p.dp.as_ref()).map_or(0, |d| d.link.lanes as u32)
}

/// From `extpipe::hpd_event` (the HPD thread): DP short pulses and long pulses
/// check the lit port's link; BAD shows as `link-status`.
fn hpd_hook(ddi: u32, long_pulse: bool, connected: bool) {
    // Whether the link was bad already is read under the lock of the check itself.
    let sim = SIM.lock().as_mut().map(|st| { let g = Guard::new(&st.hw); (st.x.ddi_bad(ddi), st.x.hpd(&g, ddi, long_pulse, connected)) });
    let (was_bad, st) = match sim {
        Some(s) => s,
        None => {
            let m = super::kms::mmio();
            if m.va == 0 { return; }
            let hw = KHw { m };
            let g = Guard::new(&hw);
            let mut x = EXT.lock();
            (x.ddi_bad(ddi), x.hpd(&g, ddi, long_pulse, connected))
        }
    };
    // Linux intel_dp_modeset_retry_work_fn: `link-status` of the connector goes BAD and userspace
    // gets a hotplug uevent, so the compositor sets the mode again. An unplugged sink is reported by
    // the connector probe already.
    if !connected || was_bad || !matches!(st, Some(s) if s != extpipe::LinkState::Good) { return; }
    for c in lit_conns().into_iter().flatten() {
        if super::outputs::conn_ddi(c) == Some((ddi as u8, true)) {
            ilog!("drm: extpipe: DP link of connector {} lost: link-status BAD, uevent", c);
            crate::kenv::drm_link_bad(c);
            crate::kenv::drm_hotplug(0, 0);
        }
    }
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

fn sim_frame() -> (u32, u64) { (SIM_FRAME.load(core::sync::atomic::Ordering::Acquire) as u32, now_ns()) }

static SIMPIPE: crate::kenv::kms::KmsPipe2 = crate::kenv::kms::KmsPipe2 {
    name: "extpipe-sim", modeset: sim_modeset, disable: sim_disable, queue: sim_queue, event: sim_event, busy: sim_busy,
    wait_idle: sim_wait_idle, cursor: None, mode: sim_mode, dumb_ok: true,
    // No fence-gated queue, vblank gating or lock-free console path in the simulator:
    // console_restore None makes the core call `disable` instead.
    queue_fenced: None, frame: Some(sim_frame), wait_frame: None, vblank_enable: None, console_restore: None, flip_check: None,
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
    *SIM.lock() = Some(SimState { hw: sim_hw(), x: ExtPipes::new(), sinks: [None, None], cur: [None, None] });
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
    let wm = super::kms::skl_wm_latency(m).map(|lat| super::kms::skl_plane_wm_scanout(&lat, mode.clock as u64, mode.ht, mode.hd, pe - ps));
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

// ---------------------------------------------------------------------------
// `i915.pipeb_stub=4`: the global KmsPipes apply drives the real sequencer on
// the register simulator, with the simulated sinks that `outputs.rs` plugs.

/// A DP short pulse's link loss on the simulated sink behind DDI `ddi` (1 = B, 2 = C).
pub(super) fn sim_lose_link(ddi: u32) {
    if let Some(st) = SIM.lock().as_mut() {
        if let Some(Some(h)) = st.sinks.get(ddi as usize - 1) { h.borrow_mut().lose_link(); }
    }
}

/// The simulated sink behind DDI `ddi` loses its link and no longer trains at any rate, or (second
/// call) trains again. True when it is broken now.
pub(super) fn sim_break_link(ddi: u32) -> bool {
    let mut g = SIM.lock();
    let Some(Some(h)) = g.as_mut().and_then(|st| st.sinks.get(ddi as usize - 1)) else { return false };
    let mut s = h.borrow_mut();
    if !s.cr_fail_rates.is_empty() { s.cr_fail_rates.clear(); return false; }
    s.cr_fail_rates = alloc::vec![super::dp_train::RBR, super::dp_train::HBR, super::dp_train::HBR2];
    s.lose_link();
    true
}

fn sim_ddi_req(st: &mut SimState, pipe: usize, conn: usize, t: &crate::kenv::kms::KmsTiming) -> Option<(HdmiReq, Option<super::dp::DpCfg>)> {
    use super::dp_train::*;
    let (ddi, is_dp) = super::outputs::conn_ddi(conn)?;
    if !(1..=2).contains(&ddi) { return None; }
    let tm = timing_of(t);
    let req = sim_req(pipe as u32 + 1, ddi as u32, tm, 0x1000_0000);
    if !is_dp { return Some((req, None)); }
    let slot = ddi as usize - 1;
    if st.sinks[slot].is_none() {
        let s = super::sim_sink::SimSink::new(ddi as u32, HBR2, 4);
        let h = s.into_handle();
        st.hw.set_sink(ddi, alloc::boxed::Box::new(h.clone()));
        st.sinks[slot] = Some(h);
    }
    let mut b = [0u8; 16];
    b.copy_from_slice(&st.sinks[slot].as_ref()?.borrow().dpcd[..16]);
    let cfg = super::dp::DpCfg { ch: ddi, caps: DpCaps::parse(&b), force_rate: 0, force_lanes: 0, tps3: true, normal_late: false, devid: 0x5917 };
    Some((req, Some(cfg)))
}

/// `KmsPipes::check` on the simulator: both pipes' requests must pass the plan.
pub(super) fn sim_check(cfg: &crate::kenv::kms::KmsPipeCfg) -> Option<Result<(), crate::DriverError>> {
    let mut g = SIM.lock();
    let st = g.as_mut()?;
    let mut reqs = alloc::vec::Vec::new();
    for (pipe, e) in cfg.iter().enumerate() {
        let Some((conn, t)) = e else { continue };
        let Some(rd) = sim_ddi_req(st, pipe, *conn, t) else { return Some(Err(crate::DriverError::InvalidParameter)); };
        reqs.push(rd);
    }
    if let Err(e) = st.x.check_cfg(&Guard::new(&st.hw), &reqs) { return Some(Err(if e.errno() == 22 { crate::DriverError::InvalidParameter } else { crate::DriverError::Io })); }
    Some(Ok(()))
}

/// `KmsPipes::apply` on the simulator: disables first (a pipe whose connector or mode
/// changed counts as off), then enables, as the real sequencer does.
pub(super) fn sim_apply(cfg: &crate::kenv::kms::KmsPipeCfg) -> Option<Result<(), crate::DriverError>> {
    let mut g = SIM.lock();
    let st = g.as_mut()?;
    for pipe in 0..2 {
        let want = cfg[pipe].map(|(c, t)| (c, t.clock_khz, t.h[0], t.v[0]));
        // A modeset on a connector with a bad DP link trains it again, same mode or not.
        if st.cur[pipe].is_some() && (st.cur[pipe] != want || st.x.link_is_bad(pipe)) {
            st.x.disable_pipe(&Guard::new(&st.hw), pipe as u32 + 1);
            st.cur[pipe] = None;
        }
    }
    for pipe in 0..2 {
        let Some((conn, t)) = cfg[pipe] else { continue };
        if st.cur[pipe].is_some() { continue; }
        let Some((req, dp)) = sim_ddi_req(st, pipe, conn, &t) else { return Some(Err(crate::DriverError::InvalidParameter)); };
        let guard = Guard::new(&st.hw);
        let r = match dp { Some(c) => st.x.enable_dp(&guard, req, c), None => st.x.enable_hdmi(&guard, req) };
        match r {
            Ok(()) => { st.cur[pipe] = Some((conn, t.clock_khz, t.h[0], t.v[0])); }
            Err(e) => { ilog!("drm: extpipe sim: enable pipe {} failed: {:?}", pipe + 1, e); return Some(Err(crate::DriverError::Io)); }
        }
    }
    Some(Ok(()))
}

// ---------------------------------------------------------------------------
// `i915.extout=1 i915.extpipe=1` on the real hardware: the same global KmsPipes
// check/apply as `sim_*`, driving `EXT` through `KHw`. The CRTC objects, events
// and fences are the `pipeb_stub` ones (a flip completes on the pipe's own vblank). An enable lights the pipe on a black buffer
// (the self-test GGTT slot, all PTEs on one zeroed page); a flip writes the plane
// surface address of the client's framebuffer (its pitch must equal hdisplay * 4).

pub(super) fn sim_active() -> bool { SIM.lock().is_some() }

pub(super) fn real_on() -> bool { opt("i915.extpipe") == Some(1) && opt("i915.extout") == Some(1) }

static REAL_CUR: spin::Mutex<[Option<(usize, u32, u16, u16)>; 2]> = spin::Mutex::new([None, None]);
/// (GGTT address of the black buffer, backing page, PTEs written).
static BLACK: spin::Mutex<Option<(u64, u64, u64)>> = spin::Mutex::new(None);

fn black_surf(size: u64) -> Option<u32> {
    if size > super::kms::SLOT_BYTES { return None; }
    let mut b = BLACK.lock();
    if b.is_none() {
        let gaddr = super::kms::selftest_slot()?;
        let phys = crate::kenv::mm::buddy::alloc(0)? as u64;
        let va = crate::kenv::mm::phys_to_virt(phys as usize) as *mut u8;
        // SAFETY: a freshly allocated page of ours.
        unsafe { core::ptr::write_bytes(va, 0, 4096); }
        super::kms::flush_for_display(phys, 4096);
        *b = Some((gaddr, phys, 0));
    }
    let (gaddr, phys, mapped) = b.as_mut()?;
    let pages = (size + 4095) / 4096;
    while *mapped < pages { super::kms::gsm_write(*gaddr / 4096 + *mapped, super::hw::ggtt_pte(*phys)); *mapped += 1; }
    Some(*gaddr as u32)
}

/// The scanout registers of framebuffer `token` on real pipe `pipe`: what a flip needs, resolved
/// without touching the hardware (the pre-check of a commit asks it too).
pub(super) struct ExtFlip { surf: u32, stride: u32, offset: u32, w: u32, h: u32, tiling: super::hw::Tiling, aux: u32 }

/// `token` is the backend framebuffer token (1-based slot), not an address. A framebuffer the plane
/// cannot show is EINVAL, as Linux's skl_plane_check: no such framebuffer (a dumb buffer has no GGTT
/// slot), a stride the register cannot hold, render decompression on pipe C or panned.
pub(super) fn real_flip_regs(pipe: u32, token: u32, sx: u32, sy: u32) -> Result<ExtFlip, crate::DriverError> {
    use super::hw;
    let (surf, pitch, w, h, tiling, aux) = super::kms::ext_fb_regs(token).ok_or(crate::DriverError::InvalidParameter)?;
    if tiling == hw::Tiling::YCcs && (!hw::skl_plane_has_ccs(pipe, 0) || sx != 0 || sy != 0) { return Err(crate::DriverError::InvalidParameter); }
    if sx >= w || sy >= h { return Err(crate::DriverError::InvalidParameter); }
    let stride = hw::plane_stride_reg(pitch, tiling).ok_or(crate::DriverError::InvalidParameter)?;
    Ok(ExtFlip { surf, stride, offset: hw::plane_offset_reg(sx, sy), w: w - sx, h: h - sy, tiling, aux })
}

/// A client flip on real pipe `pipe` (1 = B, 2 = C): point plane 1 at the new surface. Stride, size
/// and offset first, PLANE_SURF last, which arms the others. The framebuffer's rendering is done
/// and flushed (`pipeb_stub::real_tick`). Returns (hardware frame before the arm, surface).
/// EBUSY: a modeset holds the pipes, try again; NotFound: the pipe is off.
pub(super) fn real_flip(pipe: u32, token: u32, sx: u32, sy: u32) -> Result<(u32, u32), crate::DriverError> {
    let m = super::kms::mmio();
    if m.va == 0 { return Err(crate::DriverError::NotFound); }
    let ExtFlip { surf, stride, offset, w: fw, h: fh, tiling: t, aux } = real_flip_regs(pipe, token, sx, sy)?;
    // Held over the writes: the pipe cannot be turned off between them.
    let cur = REAL_CUR.try_lock().ok_or(crate::DriverError::Errno(16))?;
    let (mw, mh) = match cur.get(pipe as usize - 1).copied().flatten() { Some((_, _, w, h)) => (w as u32, h as u32), None => return Err(crate::DriverError::NotFound) };
    let (w, h) = (fw.min(mw), fh.min(mh));
    if (w, h) != (mw, mh) { ilog!("drm: extpipe: pipe {} fb {}x{} vs mode {}x{}: plane cropped to {}x{}", pipe + 1, fw, fh, mw, mh, w, h); }
    let base = 0x70000 + 0x1000 * pipe;
    m.w(base + 0x188, stride);
    m.w(base + 0x190, (h - 1) << 16 | (w - 1));
    m.w(base + 0x1A4, offset);
    m.w(base + (super::hw::PLANE_AUX_DIST_1_A - 0x70000), aux);
    m.w(base + (super::hw::PLANE_AUX_OFFSET_1_A - 0x70000), 0);
    m.w(base + 0x180, (m.r(base + 0x180) & !super::hw::PLANE_CTL_TILING_MASK) | super::hw::plane_ctl_tiling_bits(t));
    let ccs = t == super::hw::Tiling::YCcs;
    let frame = real_frame(pipe);
    if ccs { super::dispdbg::step(|| alloc::format!("ccstrace: pipe {} real_flip CCS pre-SURF fb {} surf 0x{:08x} stride 0x{:x} aux 0x{:08x}", pipe + 1, token, surf, stride, aux)); }
    m.w(base + 0x19C, surf);
    if ccs { super::dispdbg::step(|| alloc::format!("ccstrace: pipe {} real_flip CCS post-SURF", pipe + 1)); }
    ON_TOKEN[pipe as usize - 1].store(token, core::sync::atomic::Ordering::Release);
    Ok((frame, surf))
}

/// `i915.kmscrc=1`: the pipe CRC of the framebuffer just armed. Sleeps for some frames: no lock held.
pub(super) fn real_crc(pipe: u32, token: u32) {
    if let Some((_, pitch, w, h, tiling, _)) = super::kms::ext_fb_regs(token) { super::kms::crc_log_ext(pipe, token, tiling, w, h, pitch); }
}

/// Hardware frame counter and surface on screen of real pipe `pipe` (1 = B, 2 = C).
pub(super) fn real_frame(pipe: u32) -> u32 { super::kms::mmio().r(super::hw::reg::PIPE_FRMCOUNT_A + 0x1000 * pipe) }
pub(super) fn real_surflive(pipe: u32) -> u32 { super::kms::mmio().r(super::kms::PLANE_SURFLIVE_1_A + 0x1000 * pipe) }

/// Backend fb token each extra pipe's plane last got from `real_flip` (0 = the
/// black buffer or off).
static ON_TOKEN: [core::sync::atomic::AtomicU32; 2] = [const { core::sync::atomic::AtomicU32::new(0) }; 2];
pub(super) fn on_token(pipe: u32) -> u32 { ON_TOKEN[pipe as usize - 1].load(core::sync::atomic::Ordering::Acquire) }

/// `kms::fb_destroy` of `token`: an extra pipe still scanning it goes back to the
/// black buffer and one frame is waited out, so the slot's PTEs can be zeroed and the
/// slot reused without the plane reading it (Linux disables the plane in
/// drm_framebuffer_remove; this keeps the CRTC lit, black).
pub(super) fn real_fb_destroy(token: u32) {
    use core::sync::atomic::Ordering::*;
    super::pipeb_stub::quiesce(token);
    for i in 0..2usize {
        if ON_TOKEN[i].compare_exchange(token, 0, AcqRel, Acquire).is_err() { continue; }
        let m = super::kms::mmio();
        if m.va == 0 { continue; }
        let base = 0x70000 + 0x1000 * (i as u32 + 1);
        // The plane's current extent: stride (64 B units) x height lines.
        let (stride, size) = (super::hw::plane_stride_bytes(m.r(base + 0x188), super::hw::plane_tiling(m.r(base + 0x180))) as u64, m.r(base + 0x190));
        let h = ((size >> 16) & 0x1FFF) as u64 + 1;
        let tr = super::hw::tile_rows(super::hw::plane_tiling(m.r(base + 0x180))) as u64;
        let Some(surf) = black_surf(stride * ((h + tr - 1) / tr * tr)) else { ilog!("drm: extpipe: pipe {} fb {} destroyed: no black buffer", i + 2, token); continue };
        // The black buffer has no aux surface: render decompression off first.
        m.w(base + 0x180, m.r(base + 0x180) & !super::hw::PLANE_CTL_RENDER_DECOMP);
        m.w(base + (super::hw::PLANE_AUX_DIST_1_A - 0x70000), 0);
        m.w(base + 0x1A4, 0);
        m.w(base + 0x19C, surf);
        crate::kenv::sched::kthread::msleep(40);
        ilog!("drm: extpipe: pipe {} fb {} destroyed while on screen: plane back to the black buffer", ['B', 'C'][i], token);
    }
}

fn real_req(g: &Guard<'_, KHw>, pipe: usize, conn: usize, t: &crate::kenv::kms::KmsTiming) -> Option<(HdmiReq, Option<super::dp::DpCfg>)> {
    let (ddi, is_dp) = super::outputs::conn_ddi(conn)?;
    if !(1..=2).contains(&ddi) { return None; }
    let tm = timing_of(t);
    let pi = super::outputs::port_info(ddi);
    let pitch = (tm.hd * 4 + 255) & !255;
    let surf = black_surf(pitch as u64 * tm.vd as u64)?;
    let m = super::kms::mmio();
    let sink = super::outputs::conn_hdmi(conn).unwrap_or((0, false));
    let req = HdmiReq {
        pipe: pipe as u32 + 1, port: ddi as u32, t: tm,
        // 1 (default): DVI timing without infoframes; 0: HDMI; 2: as the sink's EDID says (Linux).
        dvi: match opt("i915.hdmi_dvi") { Some(0) => false, Some(2) => !sink.1, _ => true },
        level: pi.and_then(|p| p.level), iboost: pi.and_then(|p| p.iboost), lane_rev: pi.map_or(false, |p| p.lane_rev), surf, pitch,
        max_tmds_khz: [pi.map_or(0, |p| p.max_tmds_khz), sink.0].into_iter().filter(|&v| v != 0).min().unwrap_or(0), cdclk_khz: super::outputs::cdclk_khz(&m).unwrap_or(0), wide: tm.hd * 9 == tm.vd * 16,
    };
    if !is_dp { return Some((req, None)); }
    Some((req, Some(dp_cfg(g, ddi, pi)?)))
}

pub(super) fn real_check(cfg: &crate::kenv::kms::KmsPipeCfg) -> Option<Result<(), crate::DriverError>> {
    if !real_on() || SIM.lock().is_some() { return None; }
    let m = super::kms::mmio();
    if m.va == 0 { return Some(Err(crate::DriverError::NotFound)); }
    let hw = KHw { m };
    let g = Guard::new(&hw);
    let x = EXT.lock();
    let mut reqs = alloc::vec::Vec::new();
    for (pipe, e) in cfg.iter().enumerate() {
        let Some((conn, t)) = e else { continue };
        // Lit as asked (the greeter's pipe, the session's identical commit, a new MODE_ID
        // blob of the same mode): nothing to check. A changed mode is checked as drop + enable.
        let Some(rd) = real_req(&g, pipe, *conn, t) else { return Some(Err(crate::DriverError::InvalidParameter)); };
        reqs.push(rd);
    }
    if let Err(e) = x.check_cfg(&g, &reqs) {
        ilog!("drm: extpipe: check refused: {:?}", e);
        return Some(Err(if e.errno() == 22 { crate::DriverError::InvalidParameter } else { crate::DriverError::Io }));
    }
    Some(Ok(()))
}

pub(super) fn real_apply(cfg: &crate::kenv::kms::KmsPipeCfg) -> Option<Result<(), crate::DriverError>> {
    if !real_on() || SIM.lock().is_some() { return None; }
    let m = super::kms::mmio();
    if m.va == 0 { return Some(Err(crate::DriverError::NotFound)); }
    let hw = KHw { m };
    let g = Guard::new(&hw);
    let mut x = EXT.lock();
    let mut cur = REAL_CUR.lock();
    for pipe in 0..2 {
        let want = cfg[pipe].map(|(c, t)| (c, t.clock_khz, t.h[0], t.v[0]));
        if cur[pipe].is_some() && (cur[pipe] != want || x.link_is_bad(pipe)) { x.disable_pipe(&g, pipe as u32 + 1); cur[pipe] = None; ON_TOKEN[pipe].store(0, core::sync::atomic::Ordering::Release); }
    }
    for pipe in 0..2 {
        let Some((conn, t)) = cfg[pipe] else { continue };
        if cur[pipe].is_some() { continue; }
        // The boot console / self-test owns this pipe: the first client commit takes it over.
        if x.ports[pipe].is_some() { ilog!("drm: extpipe: pipe {} handed from the boot scanout to the client", pipe + 1); x.disable_pipe(&g, pipe as u32 + 1); }
        let Some((req, dp)) = real_req(&g, pipe, conn, &t) else { return Some(Err(crate::DriverError::InvalidParameter)); };
        let r = match dp { Some(c) => x.enable_dp(&g, req, c), None => x.enable_hdmi(&g, req) };
        match r {
            Ok(()) => { super::outputs::note_modeset(conn); cur[pipe] = Some((conn, t.clock_khz, t.h[0], t.v[0])); ON_TOKEN[pipe].store(0, core::sync::atomic::Ordering::Release); }
            Err(e) => { ilog!("drm: extpipe: enable pipe {} failed: {:?}", pipe + 1, e); return Some(Err(crate::DriverError::Io)); }
        }
    }
    Some(Ok(()))
}
