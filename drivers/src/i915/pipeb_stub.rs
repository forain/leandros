//! Stub extra pipes (lanes lapdisp C1, multicrtc).
//!
//! `i915.fake=2 i915.kms=1 i915.pipeb_stub=1`: one stub `KmsPipe` (CRTC 2 / pipe B) whose
//! modeset always succeeds and whose flips complete from a 60 Hz kernel thread.
//! `i915.pipeb_stub=3`: pipes B and C, plus the global `KmsPipes` check/apply, `KmsOutputsX`
//! (connector i sits on DDI i / 2: DP-n + HDMI-A-n share one), an overlay plane per extra CRTC
//! and the per-pipe frame counter / vblank interrupt / IN_FENCE hooks, so the DRM core's
//! multi-CRTC paths run in QEMU. No hardware is touched. (`=2` is the real sequencer on the
//! register simulator.)
//!
//! The same objects serve the real pipes (`i915.extpipe=1 i915.extout=1`): a flip waits for its
//! IN fences and its rendering in the worker, is armed there, and completes when the pipe's own
//! frame counter and PLANE_SURFLIVE say so, woken by the pipe's flip-done / vblank interrupt.

use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use crate::kenv::sched::ksync::{KSemaphore, KSpinLock};

use crate::kenv::kms::{KmsOutputsX, KmsOverlay, KmsOverlayReq, KmsPipe, KmsPipeCfg, KmsPipes, KmsTiming};
use crate::DriverError;

use super::{ilog, now_ns, opt};

static TICK: KSemaphore = KSemaphore::new(0);

/// A flip or an owed event on a real pipe.
struct RealFlip {
    ev: u32,
    /// Framebuffer (backend token) and source offset; token 0: event only.
    token: u32, sx: u32, sy: u32,
    ids: Vec<u64>,
    job: u32,
    /// Hardware frame and surface once armed.
    armed: Option<(u32, Option<u32>)>,
    /// The token on the plane before the arm (scanned until the latch).
    prev: u32,
    /// Time of the arm.
    t: u64,
}

struct St {
    /// Real pipes: the commit in flight.
    real: spin::Mutex<Option<RealFlip>>,
    job: AtomicU32,
    /// Real pipes: time of the last interrupt, hardware frame last handed to `drm_vblank`.
    irq_ns: AtomicU64,
    seen: AtomicU32,
    underruns: AtomicU32,
    stuck: AtomicU32,
    /// The pending event cookie (0: none).
    pending: AtomicU32,
    /// A fenced flip waiting for its IN fences: (event, fence ids).
    fenced: spin::Mutex<Option<(u32, Vec<u64>)>>,
    frame: AtomicU32,
    frame_ns: AtomicU64,
    vbl_on: AtomicBool,
    mode_w: AtomicU32,
    mode_h: AtomicU32,
    mode_r: AtomicU32,
    flips: AtomicU64,
    modesets: AtomicU32,
    registered: AtomicBool,
}

impl St {
    const fn new() -> St {
        St { real: spin::Mutex::new(None), job: AtomicU32::new(0), irq_ns: AtomicU64::new(0), seen: AtomicU32::new(0),
             underruns: AtomicU32::new(0), stuck: AtomicU32::new(0), pending: AtomicU32::new(0), fenced: spin::Mutex::new(None), frame: AtomicU32::new(0), frame_ns: AtomicU64::new(0),
             vbl_on: AtomicBool::new(false), mode_w: AtomicU32::new(0), mode_h: AtomicU32::new(0), mode_r: AtomicU32::new(0),
             flips: AtomicU64::new(0), modesets: AtomicU32::new(0), registered: AtomicBool::new(false) }
    }
}

static ST: [St; 2] = [St::new(), St::new()];
/// Overlay requests recorded per (crtc 0..3, idx 0): token.
static OVL: [AtomicU32; 3] = [AtomicU32::new(0), AtomicU32::new(0), AtomicU32::new(0)];
static OVL_SETS: AtomicU32 = AtomicU32::new(0);
static APPLIES: AtomicU32 = AtomicU32::new(0);

fn rate(t: &KmsTiming) -> u32 {
    let tot = t.h[3] as u64 * t.v[3] as u64;
    if tot > 0 { ((t.clock_khz as u64 * 1000 + tot / 2) / tot) as u32 } else { 60 }
}

fn light<const N: usize>(conn_idx: usize, t: &KmsTiming) {
    let s = &ST[N];
    s.mode_w.store(t.h[0] as u32, Ordering::Release);
    s.mode_h.store(t.v[0] as u32, Ordering::Release);
    s.mode_r.store(rate(t), Ordering::Release);
    s.modesets.fetch_add(1, Ordering::Relaxed);
    if real() { vblank_irq(N, s.vbl_on.load(Ordering::Acquire)); }
    ilog!("drm: CRTC {} modeset {}x{}@{} conn 0x{:x}", N + 2, t.h[0], t.v[0], rate(t), crate::kenv::kms::EXT_CONN_BASE as usize + conn_idx);
}

fn modeset<const N: usize>(conn_idx: usize, t: &KmsTiming) -> Result<(), DriverError> { light::<N>(conn_idx, t); Ok(()) }

/// A dark pipe flips nothing: a flip still waiting for its in-fences (that may never signal) or for
/// the next vblank is completed now, so the CRTC is not wedged busy.
fn disable<const N: usize>() {
    ST[N].mode_w.store(0, Ordering::Release);
    let r = ST[N].real.lock().take();
    if let Some(f) = r { complete(N, f.ev); }
    let ev = ST[N].fenced.lock().take().map_or(0, |f| f.0).max(ST[N].pending.swap(0, Ordering::AcqRel));
    if ev != 0 { crate::kenv::drm::ext_event_complete(ev, ST[N].frame.load(Ordering::Acquire), now_ns()); }
}

/// The pipes are the real ones (set once by `init`, before anything is registered).
static REAL: AtomicBool = AtomicBool::new(false);
fn real() -> bool { REAL.load(Ordering::Acquire) }

/// On the real pipes only a framebuffer the plane can show is accepted; the stub shows nothing.
fn flip_check<const N: usize>(token: u32, sx: u32, sy: u32) -> Result<(), DriverError> {
    if real() { super::pipeb::real_flip_regs(N as u32 + 1, token, sx, sy).map(|_| ()) } else { Ok(()) }
}

/// Deliver event cookie `ev` of a commit that is over (0: none was asked for).
fn complete(n: usize, ev: u32) {
    if ev != 0 { crate::kenv::drm::ext_event_complete(ev, hw_frame(n), now_ns()); }
}

/// The frame number of pipe `n` (0 = B): the hardware counter on a real pipe, the tick's else.
fn hw_frame(n: usize) -> u32 {
    if real() && ST[n].mode_w.load(Ordering::Acquire) != 0 { super::pipeb::real_frame(n as u32 + 1) } else { ST[n].frame.load(Ordering::Acquire) }
}

/// Hand a flip (or, with token 0, only an event) of a real pipe to the worker.
fn real_queue(n: usize, token: u32, sx: u32, sy: u32, ev: u32, ids: &[u64]) -> Result<(), DriverError> {
    if token != 0 { super::pipeb::real_flip_regs(n as u32 + 1, token, sx, sy)?; }
    let mut v = Vec::new();
    v.try_reserve_exact(ids.len()).map_err(|_| DriverError::Errno(12))?;
    v.extend_from_slice(ids);
    let s = &ST[n];
    let armed = if token == 0 { Some((hw_frame(n), None)) } else { None };
    let f = RealFlip { ev, token, sx, sy, ids: v, job: s.job.fetch_add(1, Ordering::Relaxed) + 1, armed, prev: 0, t: now_ns() };
    {
        let mut g = s.real.lock();
        if g.is_some() { return Err(DriverError::Errno(16)); }
        *g = Some(f);
    }
    TICK.up();
    Ok(())
}

/// One look at real pipe `n`: arm what is ready, complete what is on screen. Returns how soon the
/// next look is due (the interrupt wakes the worker earlier). Never blocks on a fence, so one
/// pipe's slow frame does not hold up the other's.
fn real_tick(n: usize) -> u64 {
    const IDLE: u64 = 100_000_000;
    let s = &ST[n];
    let pipe = n as u32 + 1;
    let ready = {
        let g = s.real.lock();
        match g.as_ref() {
            Some(f) if f.armed.is_none() =>
                (f.ids.is_empty() || crate::kenv::drm::wait_fences(&f.ids, 0).is_ok()).then_some((f.job, f.token)),
            _ => None,
        }
    };
    if let Some((job, token)) = ready.filter(|r| super::kms::ext_fb_ready(r.1)) {
        // The flush of a whole frame takes a while: not under the lock. A framebuffer destroyed
        // meanwhile takes the flip away (`quiesce`), seen by the job number below.
        super::kms::ext_flip_flush(token);
        let mut shown = false;
        let mut g = s.real.lock();
        if let Some(f) = g.as_mut().filter(|f| f.job == job) {
            f.prev = super::pipeb::on_token(pipe);
            match super::pipeb::real_flip(pipe, f.token, f.sx, f.sy) {
                Ok((frame, surf)) => { f.armed = Some((frame, Some(surf))); f.t = now_ns(); shown = true; }
                // A modeset holds the pipes: next look.
                Err(DriverError::Errno(16)) => {}
                // The pipe went dark (unplug, breaker): nothing to show, the event is owed.
                Err(_) => { f.armed = Some((super::pipeb::real_frame(pipe), None)); f.t = now_ns(); }
            }
        }
        drop(g);
        if shown { super::pipeb::real_crc(pipe, token); }
    }
    let on = s.mode_w.load(Ordering::Acquire) != 0;
    let (done, wait) = {
        let mut g = s.real.lock();
        match g.as_ref() {
            None => (None, IDLE),
            Some(f) => match f.armed {
                None => (None, 1_000_000),
                Some((fr, surf)) => {
                    let st = super::extpipe::flip_state(fr, super::pipeb::real_frame(pipe), surf, super::pipeb::real_surflive(pipe), now_ns().wrapping_sub(f.t));
                    if st == super::extpipe::FlipState::Wait { (None, 4_000_000) } else {
                        if st == super::extpipe::FlipState::Stuck { s.stuck.fetch_add(1, Ordering::Relaxed); }
                        (g.take(), IDLE)
                    }
                }
            },
        }
    };
    if let Some(f) = done {
        // The interrupt's time when it announced this very frame.
        let (irq, now) = (s.irq_ns.load(Ordering::Acquire), now_ns());
        let fr = super::pipeb::real_frame(pipe);
        s.frame.store(fr, Ordering::Release);
        if f.ev != 0 { crate::kenv::drm::ext_event_complete(f.ev, fr, if irq > f.t { irq } else { now }); }
    }
    if on && s.vbl_on.load(Ordering::Acquire) {
        let fr = super::pipeb::real_frame(pipe);
        if s.seen.swap(fr, Ordering::AcqRel) != fr {
            s.frame.store(fr, Ordering::Release);
            let (irq, now) = (s.irq_ns.load(Ordering::Acquire), now_ns());
            crate::kenv::drm::vblank_handle(pipe, fr, if now.wrapping_sub(irq) < 4_000_000 { irq } else { now });
        }
        return wait.min(4_000_000);
    }
    wait
}

/// Unmask / mask the vblank interrupt of real pipe `n` (0 = B). The other bits of the mask are the
/// sequencer's (`extpipe::irq_group`), which writes it only while the pipe has no mode.
fn vblank_irq(n: usize, on: bool) {
    static IMR: KSpinLock<()> = KSpinLock::new(());
    if ST[n].mode_w.load(Ordering::Acquire) == 0 { return; }
    let _g = IMR.lock();
    let m = super::kms::mmio();
    let r = super::extpipe::DE_PIPE_IMR + 0x10 * (n as u32 + 1);
    let v = m.r(r);
    let want = if on { v & !super::extpipe::PIPE_VBLANK } else { v | super::extpipe::PIPE_VBLANK };
    if want != v { m.w(r, want); }
    if on { m.w(super::extpipe::DE_PIPE_IER + 0x10 * (n as u32 + 1), super::extpipe::PIPE_IRQ_MASK | super::extpipe::PIPE_VBLANK); }
}

/// From the display interrupt handler: pipe B / C (`n` 0 / 1) raised `iir`. No locks.
pub(super) fn pipe_irq(n: usize, iir: u32) {
    let s = &ST[n];
    if iir >> 31 != 0 { s.underruns.fetch_add(1, Ordering::Relaxed); }
    if iir & (super::extpipe::PIPE_IRQ_MASK | super::extpipe::PIPE_VBLANK) & !(1 << 31) != 0 {
        s.irq_ns.store(now_ns(), Ordering::Release);
        if s.registered.load(Ordering::Acquire) { TICK.up(); }
    }
}

/// Framebuffer `token` is going away: drop a flip of it that still waits for its fences, wait out
/// an armed one that shows it or moves away from it.
pub(super) fn quiesce(token: u32) {
    for (n, s) in ST.iter().enumerate() {
        let dropped = {
            let mut g = s.real.lock();
            if g.as_ref().map_or(false, |f| f.token == token && f.armed.is_none()) { g.take() } else { None }
        };
        if let Some(f) = dropped { complete(n, f.ev); }
        let t0 = now_ns();
        while s.real.lock().as_ref().map_or(false, |f| f.token != 0 && f.armed.is_some() && (f.token == token || f.prev == token))
            && now_ns().wrapping_sub(t0) < 2 * super::extpipe::FLIP_STUCK_NS {
            crate::kenv::sched::kthread::sleep_ns(500_000);
        }
    }
}

/// `/proc/i915`: interrupts' view of the extra pipes, None on the stub.
pub(super) fn proc_line() -> Option<alloc::string::String> {
    if !real() { return None; }
    let v = |n: usize| (ST[n].flips.load(Ordering::Relaxed), ST[n].stuck.load(Ordering::Relaxed), ST[n].underruns.load(Ordering::Relaxed));
    let (b, c) = (v(0), v(1));
    Some(alloc::format!("extflip: B flips {} stuck {} underrun irqs {}, C flips {} stuck {} underrun irqs {}", b.0, b.1, b.2, c.0, c.1, c.2))
}

fn queue<const N: usize>(token: u32, sx: u32, sy: u32, ev: u32) -> Result<(), DriverError> {
    if real() { real_queue(N, token, sx, sy, ev, &[])?; ST[N].flips.fetch_add(1, Ordering::Relaxed); return Ok(()); }
    ST[N].flips.fetch_add(1, Ordering::Relaxed);
    event::<N>(ev);
    Ok(())
}

fn queue_fenced<const N: usize>(token: u32, sx: u32, sy: u32, ev: u32, ids: &[u64]) -> Result<(), DriverError> {
    if real() { real_queue(N, token, sx, sy, ev, ids)?; ST[N].flips.fetch_add(1, Ordering::Relaxed); return Ok(()); }
    ST[N].flips.fetch_add(1, Ordering::Relaxed);
    *ST[N].fenced.lock() = Some((ev, ids.to_vec()));
    Ok(())
}

fn event<const N: usize>(ev: u32) {
    if ev == 0 { return; }
    if real() && ST[N].mode_w.load(Ordering::Acquire) == 0 { return complete(N, ev); }
    // The core has waited the pipe idle, so the slot is free; a full one delivers at once.
    if real() { if real_queue(N, 0, 0, 0, ev, &[]).is_err() { complete(N, ev); } return; }
    ST[N].pending.store(ev, Ordering::Release);
}

fn busy<const N: usize>() -> bool { ST[N].pending.load(Ordering::Acquire) != 0 || ST[N].fenced.lock().is_some() || ST[N].real.lock().is_some() }

fn wait_idle<const N: usize>(timeout_ns: u64) -> bool {
    let t0 = now_ns();
    while busy::<N>() {
        if now_ns().wrapping_sub(t0) > timeout_ns { return false; }
        // On a real pipe the semaphore's ups are the worker's.
        if real() { crate::kenv::sched::kthread::sleep_ns(500_000); } else { let _ = TICK.down_timeout(1_000_000); }
    }
    true
}

fn mode<const N: usize>() -> Option<(u32, u32, u32)> {
    let s = &ST[N];
    let w = s.mode_w.load(Ordering::Acquire);
    if w == 0 { None } else { Some((w, s.mode_h.load(Ordering::Acquire), s.mode_r.load(Ordering::Acquire))) }
}

fn frame<const N: usize>() -> (u32, u64) {
    if real() { return (hw_frame(N), now_ns()); }
    (ST[N].frame.load(Ordering::Acquire), ST[N].frame_ns.load(Ordering::Acquire))
}

fn vblank_enable<const N: usize>(on: bool) -> bool {
    ST[N].vbl_on.store(on, Ordering::Release);
    // The worker polls the counter while the interrupt is asked for, so it is only told to look.
    if real() { vblank_irq(N, on); if on { TICK.up(); } }
    true
}

macro_rules! pipe { ($n:literal) => { KmsPipe {
    name: "stub", modeset: modeset::<$n>, disable: disable::<$n>, queue: queue::<$n>, event: event::<$n>, busy: busy::<$n>,
    wait_idle: wait_idle::<$n>, cursor: None, mode: mode::<$n>, dumb_ok: true,
    queue_fenced: Some(queue_fenced::<$n>), frame: Some(frame::<$n>), wait_frame: None,
    vblank_enable: Some(vblank_enable::<$n>), console_restore: None, flip_check: Some(flip_check::<$n>),
} }; }
static PIPE_B: KmsPipe = pipe!(0);
static PIPE_C: KmsPipe = pipe!(1);

// The global modeset (stub=3): the whole desired state of B and C at once.
fn pipes_check(cfg: &KmsPipeCfg) -> Result<(), DriverError> {
    if let Some(r) = super::pipeb::sim_check(cfg) { return r; }
    if let Some(r) = super::pipeb::real_check(cfg) { return r; }
    let mut bw = 0u64;
    for e in cfg.iter().flatten() {
        // "A mode over cdclk": a pixel clock beyond the simulated limit.
        if e.1.clock_khz > 594_000 { return Err(DriverError::InvalidParameter); }
        bw += e.1.clock_khz as u64;
    }
    // "WM level 0 does not fit": the sum of both pipes beyond the simulated DDB budget.
    if bw > 1_000_000 { return Err(DriverError::InvalidParameter); }
    Ok(())
}

fn pipes_apply(cfg: &KmsPipeCfg) -> Result<(), DriverError> {
    pipes_check(cfg)?;
    APPLIES.fetch_add(1, Ordering::Relaxed);
    if let Some(r) = super::pipeb::sim_apply(cfg) { r?; }
    if let Some(r) = super::pipeb::real_apply(cfg) { r?; }
    super::pipeb::note_applied(cfg);
    // Disables first, then enables, as the real sequencer does.
    if cfg[0].is_none() && mode::<0>().is_some() { disable::<0>(); }
    if cfg[1].is_none() && mode::<1>().is_some() { disable::<1>(); }
    if let Some((c, t)) = &cfg[0] { light::<0>(*c, t); }
    if let Some((c, t)) = &cfg[1] { light::<1>(*c, t); }
    Ok(())
}
static PIPES: KmsPipes = KmsPipes { check: pipes_check, apply: pipes_apply };

/// The connector list follows the VBT, so the port is asked for; without external outputs (the
/// plain stub) two connectors share one.
fn ddi_of(idx: usize) -> Option<u32> { super::outputs::conn_ddi(idx).map(|d| d.0 as u32).or(Some(idx as u32 / 2)) }
static OUTX: KmsOutputsX = KmsOutputsX { ddi_of };

// One overlay plane on each extra CRTC.
fn ov_count(crtc: usize) -> usize { (crtc > 0 && ST[crtc - 1].registered.load(Ordering::Acquire)) as usize }
fn ov_check(crtc: usize, idx: usize, r: &KmsOverlayReq) -> Result<(), DriverError> {
    if crtc == 0 || idx != 0 || r.crtc_w > 4096 || r.crtc_h > 4096 { return Err(DriverError::InvalidParameter); }
    Ok(())
}
fn ov_set(crtc: usize, idx: usize, r: &KmsOverlayReq) -> Result<(), DriverError> {
    ov_check(crtc, idx, r)?;
    OVL[crtc].store(r.token, Ordering::Release);
    OVL_SETS.fetch_add(1, Ordering::Relaxed);
    Ok(())
}
fn ov_zpos(_crtc: usize, idx: usize) -> u32 { 1 + idx as u32 }
static OVERLAY: KmsOverlay = KmsOverlay { count: ov_count, set: ov_set, check: ov_check, zpos: ov_zpos };

fn real_worker() {
    let mut wait = 0;
    loop {
        let _ = TICK.down_timeout(wait);
        wait = real_tick(0).min(real_tick(1));
    }
}

fn worker() {
    if real() { return real_worker(); }
    loop {
        let _ = TICK.down_timeout(16_666_667);
        let ts = now_ns();
        for n in 0..2 {
            let s = &ST[n];
            if !s.registered.load(Ordering::Acquire) { continue; }
            s.frame_ns.store(ts, Ordering::Release);
            let seq = s.frame.fetch_add(1, Ordering::AcqRel) + 1;
            let mut ev = s.pending.swap(0, Ordering::AcqRel);
            {
                let mut f = s.fenced.lock();
                if let Some((e, ids)) = f.as_ref() {
                    if ids.is_empty() || crate::kenv::drm::wait_fences(ids, 0).is_ok() { ev = *e; *f = None; }
                }
            }
            if s.vbl_on.load(Ordering::Acquire) { crate::kenv::drm::vblank_handle(n as u32 + 1, seq, ts); }
            if ev != 0 { crate::kenv::drm::ext_event_complete(ev, seq, ts); }
        }
    }
}

pub(super) fn init(d: &super::Device) {
    let mut mode_opt = opt("i915.pipeb_stub");
    if !d.fake && super::pipeb::real_on() { mode_opt = Some(4); ilog!("drm: i915.extpipe=1: external pipes on the real sequencer"); }
    let ok = if d.fake { matches!(mode_opt, Some(1) | Some(3) | Some(4)) } else { super::pipeb::real_on() };
    if !ok { return; }
    REAL.store(!d.fake, Ordering::Release);
    ST[0].registered.store(true, Ordering::Release);
    if matches!(mode_opt, Some(3) | Some(4)) { ST[1].registered.store(true, Ordering::Release); }
    if crate::kenv::sched::kthread::spawn("i915-pipeb-stub", worker).is_none() {
        ilog!("drm: pipeb stub: could not start the vblank thread");
        return;
    }
    crate::kenv::kms::register_pipe(1, &PIPE_B);
    if matches!(mode_opt, Some(3) | Some(4)) {
        crate::kenv::kms::register_pipe(2, &PIPE_C);
        crate::kenv::kms::register_pipes(&PIPES);
        crate::kenv::kms::register_outputs_x(&OUTX);
        // The overlay planes are the stub's: on the real pipes they would show nothing.
        if d.fake { crate::kenv::kms::register_overlay(&OVERLAY); }
        ilog!("drm: 3 CRTCs (pipes B, C: {})", if d.fake { "stub, global apply, 1 overlay each" } else { "real, global apply" });
    } else {
        ilog!("drm: 2 CRTCs (pipe B: stub)");
    }
}
