//! HDMI hot-plug for `pi.kms=2`: both ports' `HDMI_HOTPLUG` CONNECTED bit is polled by the
//! `pikms-hpd` thread (policy and debounce in `hpd.rs`); a confirmed change re-reads the port's
//! EDID over its DDC core, updates the port record (`/proc/leandros_hvs`) and raises the DRM
//! `change` uevent (`kenv::hotplug`, `drm_kms_helper_hotplug_event` semantics: userspace re-probes
//! and decides). Nothing is modeset on a plug: as in Linux, a CRTC stays enabled after an unplug
//! until userspace disables it.
//!
//! HDMI1 exerciser (`pi.kms.hdmi1test=<hold seconds>`): when a sink is present on HDMI1 the thread
//! brings up HVS channel 1 + pixelvalve 1 + HDMI1 (vc6 PHY) in the mode HDMI0 runs, if the sink's
//! EDID lists it (the shared HSM/BVB clocks are never retuned under the live HDMI0), scans out an
//! empty display list over the background colour, verifies the pipe and holds it for the given
//! time. An unplug tears the pipe down at once; so does the kexec stop hook.
//!
//! HPD by interrupt: the `aon_intr` l2 controller (SPI 239, `brcm,bcm2711-l2-intc`) carries each
//! port's `hpd-connected` / `hpd-removed` edges (hwirq 7/8 and 14/15, `bcm2712.dtsi`). The handler
//! only counts the edge and wakes the thread; the thread keeps the debounce / storm policy of the
//! poll. While the IRQ is live the poll only samples every `FALLBACK_POLL_NS` (a missed edge is
//! still caught there); a change being debounced keeps the 100 ms cadence. If the controller cannot
//! be claimed, or more than `IRQ_STORM_MAX` edges arrive in one window, the sources are masked and
//! the 100 ms poll is the whole mechanism again.
//!
//! Knobs: `pi.kms.hpd=off` disables the thread; `pi.kms.hpdirq=0` keeps the pure poll.

use super::*;
use super::hpd::{self, Hpd, Out, Port1};
use super::modeset::{fmt_mode, SERIAL};
use super::timing::Mode;

#[derive(Default, Clone)]
struct PortRec {
    connected: bool,
    known: bool,
    edid_ok: bool,
    hdmi: bool,
    blocks: usize,
    modes: String,
    changes: u32,
    uevents: u32,
    /// The sink's EDID blocks and parsed mode list (what the DRM connector reports).
    raw: Vec<u8>,
    list: Vec<Mode>,
}

const REC0: PortRec = PortRec { connected: false, known: false, edid_ok: false, hdmi: false, blocks: 0, modes: String::new(), changes: 0, uevents: 0, raw: Vec::new(), list: Vec::new() };
static RECS: Mutex<[PortRec; 2]> = Mutex::new([REC0, REC0]);
/// The DRM core (CRTC B) brought HDMI1 up: the exerciser's hold timer and bring-up leave it alone.
static DRM_OWNED: AtomicBool = AtomicBool::new(false);
static STORMS: [AtomicU32; 2] = [AtomicU32::new(0), AtomicU32::new(0)];
static STOP: AtomicBool = AtomicBool::new(false);

/// aon_intr hwirqs per port: [hpd-connected, hpd-removed].
const HPD_HWIRQ: [[u32; 2]; 2] = [[7, 8], [14, 15]];
static HPD_WAKE: sched::ksync::KSemaphore = sched::ksync::KSemaphore::new(0);
static HPD_EDGES: [AtomicU64; 2] = [AtomicU64::new(0), AtomicU64::new(0)];
static HPD_IRQ_LIVE: AtomicBool = AtomicBool::new(false);
static HPD_IRQ_STORMS: AtomicU32 = AtomicU32::new(0);
static HPD_FALLBACK_SAMPLES: AtomicU64 = AtomicU64::new(0);

/// aon_intr handler (hard IRQ): count the edge of port `ctx`, wake the thread. Nothing else.
extern "C" fn hpd_isr(ctx: usize) -> crate::irq::IrqReturn {
    if ctx < 2 { HPD_EDGES[ctx].fetch_add(1, Ordering::Relaxed); }
    HPD_WAKE.up();
    crate::irq::IrqReturn::Handled
}

/// Claim the four aon_intr sources. True when every one is routed.
fn hpd_irq_claim() -> bool {
    use crate::bcm2712_gpio::{l2_request, L2Id};
    for n in 0..2 {
        for h in HPD_HWIRQ[n] {
            if let Err(e) = l2_request(L2Id::AonIntr, h, hpd_isr, n) {
                log(&format!("[pikms] hpd: aon_intr hwirq {} unavailable ({:?}); polling only\n", h, e));
                hpd_irq_release();
                return false;
            }
        }
    }
    true
}

fn hpd_irq_release() {
    use crate::bcm2712_gpio::{l2_free, L2Id};
    for n in 0..2 { for h in HPD_HWIRQ[n] { l2_free(L2Id::AonIntr, h); } }
    HPD_IRQ_LIVE.store(false, Ordering::Release);
}
struct P1 {
    port: hdmi::Port,
    up: bool,
    head: usize,
    since_ns: u64,
    mode: Mode,
    ups: u32,
    last_err: String,
}
static PORT1: Mutex<Option<P1>> = Mutex::new(None);
static P1_UP: AtomicBool = AtomicBool::new(false);
/// TMDS rate of the mode HDMI1 was last brought up in; means something only while `P1_UP`.
static P1_TMDS: AtomicU64 = AtomicU64::new(0);

fn opt<'a>(cmdline: &'a str, key: &str) -> Option<&'a str> {
    cmdline.split_ascii_whitespace().find_map(|t| t.strip_prefix(key)?.strip_prefix('='))
}

pub fn text(out: &mut String) {
    use core::fmt::Write;
    let r = RECS.lock();
    for n in 0..2 {
        let p = &r[n];
        let _ = writeln!(out, "pikms: hdmi{}: {} edid={} sink={} blocks={} changes={} uevents={} storms={}{}",
            n, if !p.known { "unknown" } else if p.connected { "connected" } else { "disconnected" },
            if p.edid_ok { "ok" } else { "none" }, if !p.edid_ok { "-" } else if p.hdmi { "hdmi" } else { "dvi" },
            p.blocks, p.changes, p.uevents, STORMS[n].load(Ordering::Relaxed),
            if p.connected && !p.modes.is_empty() { format!(" modes: {}", p.modes) } else { String::new() });
    }
    let _ = writeln!(out, "pikms: hpd irq: {} edges hdmi0={} hdmi1={} storms={} fallback_samples={}",
        if HPD_IRQ_LIVE.load(Ordering::Relaxed) { "aon_intr" } else { "poll" }, HPD_EDGES[0].load(Ordering::Relaxed), HPD_EDGES[1].load(Ordering::Relaxed),
        HPD_IRQ_STORMS.load(Ordering::Relaxed), HPD_FALLBACK_SAMPLES.load(Ordering::Relaxed));
    if let Some(g) = PORT1.try_lock() {
        if let Some(p1) = g.as_ref() {
            let _ = writeln!(out, "pikms: hdmi1 pipe: {} ups={} mode={} last_err={}", if p1.up { "up" } else { "down" }, p1.ups,
                if p1.mode.hdisplay != 0 { fmt_mode(&p1.mode) } else { String::from("-") }, if p1.last_err.is_empty() { "none" } else { p1.last_err.as_str() });
        }
    }
}

fn edid_of(n: usize, ppc: u32) -> (edid::Edid, usize, Vec<u8>) {
    match hdmi::read_edid(n) {
        Some(r) => {
            let blocks: Vec<&[u8]> = (0..r.blocks).map(|i| &r.data[i * 128..(i + 1) * 128]).collect();
            (edid::parse(&blocks, ppc), r.blocks, r.data[..r.blocks * 128].to_vec())
        }
        None => (edid::fallback(ppc), 0, Vec::new()),
    }
}

/// Start the polling thread (and the HDMI1 exerciser when the knob is on).
pub fn start(cmdline: &str, hd: usize) {
    if opt(cmdline, "pi.kms.hpd") == Some("off") { log("[pikms] hpd: thread disabled by pi.kms.hpd=off\n"); return; }
    let hold: Option<u64> = opt(cmdline, "pi.kms.hdmi1test").and_then(|v| v.parse().ok());
    let irq = opt(cmdline, "pi.kms.hpdirq") != Some("0");
    if sched::kthread::spawn("pikms-hpd", move || run(hd, hold, irq)).is_none() { log("[pikms] hpd: thread did not start\n"); }
}

fn run(hd: usize, hold_s: Option<u64>, want_irq: bool) {
    let mut base = [0usize; 2];
    for n in 0..2 {
        match hdmi::map_hdmi_regs(n) { Some(b) => base[n] = b, None => { log("[pikms] hpd: ioremap failed\n"); return; } }
    }
    let ppc = modeset::snapshot().map_or(2, |s| s.ppc);
    let mut st = [Hpd::new(); 2];
    let mut edids: [Option<edid::Edid>; 2] = [None, None];
    let mut last_health = 0u64;
    let mut gate = hpd::IrqGate::new();
    let mut seen_edges = 0u64;
    let mut fast_until = 0u64;
    if want_irq && hpd_irq_claim() {
        HPD_IRQ_LIVE.store(true, Ordering::Release);
        log(&format!("[pikms] hpd: aon_intr irq live (spi 239, hwirq {:?}); poll falls back to every {} ms\n", HPD_HWIRQ, hpd::FALLBACK_POLL_NS / 1_000_000));
    }
    log(&format!("[pikms] hpd: polling both ports every {} ms, debounce {} ms{}\n", hpd::POLL_NS / 1_000_000, hpd::DEBOUNCE_NS / 1_000_000,
        match hold_s { Some(h) => format!(", hdmi1 exerciser armed (hold {} s)", h), None => String::new() }));
    while !STOP.load(Ordering::Acquire) && !DEAD.load(Ordering::Relaxed) {
        let now = sched::monotonic_ns();
        for n in 0..2 {
            let raw = hdmi::hotplug_connected(base[n]);
            let out = st[n].feed(raw, now);
            if out == Out::None { continue; }
            let connected = match out { Out::Initial { connected } | Out::Changed { connected, .. } => connected, Out::None => false };
            if let Out::Changed { uevent, .. } = out {
                if st[n].storming { STORMS[n].fetch_add(1, Ordering::Relaxed); }
                log(&format!("[pikms] hpd: hdmi{} {}{}\n", n, if connected { "connected" } else { "disconnected" }, if uevent { "" } else { " (uevent suppressed: hotplug storm)" }));
            }
            let (e, blocks, raw) = if connected { edid_of(n, ppc) } else { (edid::fallback(ppc), 0, Vec::new()) };
            {
                let mut r = RECS.lock();
                let p = &mut r[n];
                p.known = true;
                p.connected = connected;
                p.edid_ok = connected && e.valid && blocks > 0;
                p.hdmi = e.hdmi;
                p.blocks = blocks;
                p.modes = if p.edid_ok { e.modes().iter().map(fmt_mode).collect::<Vec<_>>().join(" ") } else { String::new() };
                p.raw = if p.edid_ok { raw } else { Vec::new() };
                p.list = if p.edid_ok { e.modes().to_vec() } else { Vec::new() };
                if matches!(out, Out::Changed { .. }) { p.changes += 1; if let Out::Changed { uevent: true, .. } = out { p.uevents += 1; } }
            }
            if matches!(out, Out::Initial { .. }) {
                let r = RECS.lock();
                log(&format!("[pikms] hpd: hdmi{} initial state {} edid={} sink={} blocks={}\n", n, if connected { "connected" } else { "disconnected" },
                    if r[n].edid_ok { "ok" } else { "none" }, if r[n].hdmi { "hdmi" } else { "dvi" }, blocks));
            }
            edids[n] = if connected && e.valid { Some(e) } else { None };
            if let Out::Changed { uevent: true, .. } = out {
                crate::kenv::hotplug(0);
            }
            if n == 1 {
                let up = P1_UP.load(Ordering::Acquire);
                match hpd::port1_action(out, up, hold_s.is_some()) {
                    Port1::BringUp => if let Some(e) = edids[1].as_ref() { port1_up(hd, e); },
                    Port1::TearDown => { port1_down("sink unplugged"); crate::pi_kms::crtcb::on_down("sink unplugged"); }
                    Port1::Idle => {}
                }
            }
        }
        if P1_UP.load(Ordering::Acquire) {
            let since = PORT1.lock().as_ref().map_or(now, |p| p.since_ns);
            if let Some(h) = hold_s.filter(|_| !DRM_OWNED.load(Ordering::Acquire)) { if now.wrapping_sub(since) >= h * 1_000_000_000 { port1_down("hold time elapsed"); } }
            if P1_UP.load(Ordering::Acquire) && now.wrapping_sub(last_health) >= 5_000_000_000 {
                last_health = now;
                if let Some(p1) = PORT1.lock().as_ref() {
                    log(&format!("[pikms] hdmi1 health: frames={} active={} status={:#x} dl={:#x} pv1_stat={:#x}\n", p1.port.frames(), p1.port.active() as u8,
                        rd(ch(1, CH_STATUS)), rd(ch(1, CH_DL)), pv1_rd(PV_STAT)));
                }
            }
        }
        // IRQ accounting: edges seen since the last pass feed the storm gate and keep the fast cadence.
        let edges = HPD_EDGES[0].load(Ordering::Relaxed) + HPD_EDGES[1].load(Ordering::Relaxed);
        let fresh = edges.wrapping_sub(seen_edges);
        if fresh > 0 {
            seen_edges = edges;
            fast_until = now + 2 * hpd::DEBOUNCE_NS;
            if edges <= 16 { log(&format!("[pikms] hpd: aon_intr edge(s) +{} (total hdmi0={} hdmi1={})\n", fresh, HPD_EDGES[0].load(Ordering::Relaxed), HPD_EDGES[1].load(Ordering::Relaxed))); }
            if HPD_IRQ_LIVE.load(Ordering::Acquire) && gate.feed(now, fresh.min(u32::MAX as u64) as u32) == hpd::GateOut::Storm {
                hpd_irq_release();
                HPD_IRQ_STORMS.fetch_add(1, Ordering::Relaxed);
                log(&format!("[pikms] hpd: aon_intr storm ({} edges in one window); sources masked, back to the {} ms poll\n", edges, hpd::POLL_NS / 1_000_000));
            }
        }
        let live = HPD_IRQ_LIVE.load(Ordering::Acquire);
        let settling = st[0].settling() || st[1].settling() || now < fast_until;
        let wait = hpd::next_wait_ns(live, settling);
        if HPD_WAKE.down_timeout(wait) { while HPD_WAKE.try_down() {} }
        else if live { HPD_FALLBACK_SAMPLES.fetch_add(1, Ordering::Relaxed); }
    }
    if HPD_IRQ_LIVE.load(Ordering::Acquire) { hpd_irq_release(); }
}

fn pv1_rd(off: usize) -> u32 { unsafe { ((PV_VA[1].load(Ordering::Relaxed) + off) as *const u32).mmio_read() } }

/// Bring up channel 1 / PV1 / HDMI1 in HDMI0's current mode over an empty list. Logs the outcome.
fn port1_up(hd: usize, e: &edid::Edid) {
    if P1_UP.load(Ordering::Acquire) || DRM_OWNED.load(Ordering::Acquire) { return; }
    let _serial = SERIAL.lock();
    let Some(snap) = modeset::snapshot() else { log("[pikms] hdmi1: no modeset state (HDMI0 mode unknown), not bringing the port up\n"); return };
    let m = snap.cur;
    if !e.modes().iter().any(|x| *x == m) {
        log(&format!("[pikms] hdmi1: the sink's EDID does not list HDMI0's mode {}; not bringing the port up\n", fmt_mode(&m)));
        note_err("sink lacks the hdmi0 mode");
        return;
    }
    let _ = bring_up_locked(hd, snap, m, e.hdmi);
}

/// Channel 1 / PV1 / HDMI1 up in `m` over an empty list (`SERIAL` held). Returns the list head.
fn bring_up_locked(hd: usize, snap: modeset::Snap, m: Mode, sink_hdmi: bool) -> Result<usize, &'static str> {
    let Some(port) = hdmi::map_port(1, hd) else { note_err("ioremap hdmi1"); return Err("ioremap hdmi1") };
    let head = {
        let mut g = STATE.lock();
        let Some(s) = g.as_mut() else { return Err("no state") };
        let Some(h) = s.alloc.alloc(1, |at, len| (0..len).all(|i| { let x = dl_word(at + i); x == DLIST_FREE || x == 0 })) else { drop(g); note_err("no free dlist word"); return Err("no free dlist word") };
        h
    };
    wr(DLIST_OFF + head * 4, CTL0_END);
    unsafe { core::arch::asm!("dsb sy", options(nostack, preserves_flags)); }
    let t0 = sched::monotonic_ns();
    let r = hw_up(&port, &m, snap, head, sink_hdmi);
    match r {
        Ok(()) => {
            log(&format!("[pikms] hdmi1: pipe up in {} ms: {} ({}) regs: {}\n", sched::monotonic_ns().wrapping_sub(t0) / 1_000_000, fmt_mode(&m), if sink_hdmi { "hdmi" } else { "dvi" }, port.summary()));
            let mut g = PORT1.lock();
            let ups = g.as_ref().map_or(0, |p| p.ups) + 1;
            *g = Some(P1 { port, up: true, head, since_ns: sched::monotonic_ns(), mode: m, ups, last_err: String::new() });
            P1_TMDS.store(m.tmds_hz(), Ordering::Relaxed);
            P1_UP.store(true, Ordering::Release);
            Ok(head)
        }
        Err(why) => {
            log(&format!("[pikms] hdmi1: bring-up failed: {}; port torn down\n", why));
            hw_down(&port);
            free_head(head);
            note_err(why);
            Err(why)
        }
    }
}

// ---- CRTC B (the DRM core drives HDMI1; `crtcb.rs`) ----

/// What the HDMI-A-2 connector reports: (connected with a valid EDID, raw EDID blocks, mode list, sink is HDMI).
pub(super) fn sink_view() -> (bool, Vec<u8>, Vec<Mode>, bool) {
    let r = RECS.lock();
    let p = &r[1];
    (p.connected && p.edid_ok, p.raw.clone(), p.list.clone(), p.hdmi)
}
/// What the DRM core reports for HDMI-A-1 (`bpolicy::conn_a`).
pub fn conn_a_connected() -> bool {
    let b = crtcb::available();
    let r = RECS.lock();
    bpolicy::conn_a(r[0].known, r[0].connected, b && r[1].connected && r[1].edid_ok)
}
/// HDMI1's TMDS rate, 0 while the port is off (what HDMI0's modeset must leave the shared clocks able to serve).
pub(super) fn port1_tmds() -> u64 { if P1_UP.load(Ordering::Acquire) { P1_TMDS.load(Ordering::Relaxed) } else { 0 } }
pub(super) fn drm_is_up() -> bool { P1_UP.load(Ordering::Acquire) }
/// Bring HDMI1 up in `m` for the DRM core (an empty list; the first flip shows the picture).
pub(super) fn drm_up(m: Mode, sink_hdmi: bool) -> Result<usize, &'static str> {
    let _serial = SERIAL.lock();
    if P1_UP.load(Ordering::Acquire) { return Err("hdmi1 pipe already up"); }
    let Some(snap) = modeset::snapshot() else { return Err("hdmi0 modeset state unknown") };
    DRM_OWNED.store(true, Ordering::Release);
    let r = bring_up_locked(HD_VA.load(Ordering::Relaxed), snap, m, sink_hdmi);
    if r.is_err() { DRM_OWNED.store(false, Ordering::Release); }
    r
}
/// Take the pipe down for the DRM core (CRTC disabled, mode change). The channel is stopped when it returns.
pub(super) fn drm_down(why: &str) {
    port1_down(why);
    DRM_OWNED.store(false, Ordering::Release);
}

/// Lock-free-ish variant of `drm_down` for the console hand-off (VT switch, panic, kexec): only
/// `try_lock`s, the hardware stop is busy-wait only. False when a lock is held (nothing was done).
/// The list head stays the caller's (`DRM_OWNED`).
pub(super) fn drm_down_try(why: &str) -> bool {
    let Some(_serial) = SERIAL.try_lock() else { return false };
    let Some(mut g) = PORT1.try_lock() else { return false };
    if let Some(p1) = g.as_mut() {
        if p1.up {
            hw_down(&p1.port);
            p1.up = false;
            P1_UP.store(false, Ordering::Release);
            log(&format!("[pikms] hdmi1: pipe blanked ({})\n", why));
        }
    }
    true
}

fn note_err(why: &str) {
    let mut g = PORT1.lock();
    if let Some(p) = g.as_mut() { p.last_err = String::from(why); }
    else if let Some(p) = hdmi::map_port(1, HD_VA.load(Ordering::Relaxed)) {
        *g = Some(P1 { port: p, up: false, head: 0, since_ns: 0, mode: Mode::default(), ups: 0, last_err: String::from(why) });
    }
}

fn free_head(head: usize) {
    wr(DLIST_OFF + head * 4, DLIST_FREE);
    if let Some(s) = STATE.lock().as_mut() { s.alloc.free(head); }
}

fn hw_up(p: &hdmi::Port, m: &Mode, snap: modeset::Snap, head: usize, sink_hdmi: bool) -> Result<(), &'static str> {
    let pv = PV_VA[1].load(Ordering::Relaxed);
    if pv == 0 { return Err("pixelvalve 1 not mapped"); }
    let c0 = ch(1, CH_CTRL0);
    wr(ch(1, CH_LPTRS), head as u32);
    unsafe { core::arch::asm!("dsb sy", options(nostack, preserves_flags)); }
    // vc6_hvs_init_channel on channel 1: reset, background colour, size, enable
    wr(c0, 1 << 30);
    wr(ch(1, CH_BGND0), 0x0030_5090);
    wr(ch(1, CH_BGND1), 0);
    wr(ch(1, CH_CTRL1), (rd(ch(1, CH_CTRL1)) & !1) | 1 << 8);
    wr(c0, CTRL0_ENB | (((m.hdisplay - 1) & 0x1fff) << 16) | ((m.vdisplay - 1) & 0x1fff));
    hdmi::enable(p, pv, m, snap.ppc, sink_hdmi, m.tmds_hz(), snap.cur.tmds_hz(), snap.pv_ctl)?;
    let f0 = p.frames();
    let t0 = sched::monotonic_ns();
    loop {
        let run = (rd(ch(1, CH_STATUS)) >> STATUS_MODE_SHIFT) & 3 == MODE_RUN;
        let latched = (rd(ch(1, CH_DL)) & DL_LACT_MASK) as usize == head;
        let moving = p.frames().wrapping_sub(f0) >= 3;
        if run && latched && moving && (!sink_hdmi || p.active()) { return Ok(()); }
        if sched::monotonic_ns().wrapping_sub(t0) > 400_000_000 {
            log(&format!("[pikms] hdmi1 verify failed: run={} latched={} moving={} active={} status={:#x} dl={:#x}; {}\n", run as u8, latched as u8, moving as u8, p.active() as u8,
                rd(ch(1, CH_STATUS)), rd(ch(1, CH_DL)), p.summary()));
            return Err("the hdmi1 pipe did not come up");
        }
        core::hint::spin_loop();
    }
}

/// Stop video, drop the packets, stop the pixelvalve, disable channel 1, power the PHY down.
fn hw_down(p: &hdmi::Port) {
    let pv = PV_VA[1].load(Ordering::Relaxed);
    if pv == 0 { return; }
    hdmi::disable_pre_hvs(p, pv);
    let c0 = ch(1, CH_CTRL0);
    wr(c0, rd(c0) | 1 << 30);
    wr(c0, rd(c0) & !CTRL0_ENB);
    let t0 = sched::monotonic_ns();
    while (rd(ch(1, CH_STATUS)) >> STATUS_MODE_SHIFT) & 3 != 0 && sched::monotonic_ns().wrapping_sub(t0) < 10_000_000 { core::hint::spin_loop(); }
    hdmi::powerdown(p);
}

fn port1_down(why: &str) {
    let _serial = SERIAL.lock();
    let mut g = PORT1.lock();
    let Some(p1) = g.as_mut() else { return };
    if !p1.up { return; }
    hw_down(&p1.port);
    if !DRM_OWNED.load(Ordering::Acquire) { free_head(p1.head); }
    p1.up = false;
    P1_UP.store(false, Ordering::Release);
    log(&format!("[pikms] hdmi1: pipe torn down ({}); status={:#x} pv1_control={:#x} hdmi0 {}\n", why, rd(ch(1, CH_STATUS)), pv1_rd(PV_CONTROL),
        if modeset::snapshot().is_some() { "unaffected (modeset state intact)" } else { "?" }));
}

/// kexec stop hook: the next kernel finds HDMI1 as the firmware left it (dark).
pub fn stop_for_kexec() {
    STOP.store(true, Ordering::Release);
    HPD_WAKE.up();
    if HPD_IRQ_LIVE.load(Ordering::Acquire) { hpd_irq_release(); }
    crate::pi_kms::crtcb::stop();
    if !P1_UP.load(Ordering::Acquire) { return; }
    let Some(mut g) = PORT1.try_lock() else { return };
    let Some(p1) = g.as_mut() else { return };
    if p1.up { hw_down(&p1.port); p1.up = false; P1_UP.store(false, Ordering::Release); log("[pikms] hdmi1 pipe stopped for kexec\n"); }
}
