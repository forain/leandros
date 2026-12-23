//! Stub extra pipes (lanes lapdisp C1, multicrtc).
//!
//! `i915.fake=2 i915.kms=1 i915.pipeb_stub=1`: one stub `KmsPipe` (CRTC 2 / pipe B) whose
//! modeset always succeeds and whose flips complete from a 60 Hz kernel thread.
//! `i915.pipeb_stub=3`: pipes B and C, plus the global `KmsPipes` check/apply, `KmsOutputsX`
//! (connector i sits on DDI i / 2: DP-n + HDMI-A-n share one), an overlay plane per extra CRTC
//! and the per-pipe frame counter / vblank interrupt / IN_FENCE hooks, so the DRM core's
//! multi-CRTC paths run in QEMU. No hardware is touched. (`=2` is the real sequencer on the
//! register simulator, a later lane.)

use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use crate::kenv::sched::ksync::KSemaphore;

use crate::kenv::kms::{KmsOutputsX, KmsOverlay, KmsOverlayReq, KmsPipe, KmsPipeCfg, KmsPipes, KmsTiming};
use crate::DriverError;

use super::{ilog, now_ns, opt};

static TICK: KSemaphore = KSemaphore::new(0);

struct St {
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
        St { pending: AtomicU32::new(0), fenced: spin::Mutex::new(None), frame: AtomicU32::new(0), frame_ns: AtomicU64::new(0),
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
    ilog!("drm: CRTC {} modeset {}x{}@{} conn 0x{:x}", N + 2, t.h[0], t.v[0], rate(t), crate::kenv::kms::EXT_CONN_BASE as usize + conn_idx);
}

fn modeset<const N: usize>(conn_idx: usize, t: &KmsTiming) -> Result<(), DriverError> { light::<N>(conn_idx, t); Ok(()) }

/// A dark pipe flips nothing: a flip still waiting for its in-fences (that may never signal) or for
/// the next vblank is completed now, so the CRTC is not wedged busy.
fn disable<const N: usize>() {
    ST[N].mode_w.store(0, Ordering::Release);
    let ev = ST[N].fenced.lock().take().map_or(0, |f| f.0).max(ST[N].pending.swap(0, Ordering::AcqRel));
    if ev != 0 { crate::kenv::drm::ext_event_complete(ev, ST[N].frame.load(Ordering::Acquire), now_ns()); }
}

fn real() -> bool { super::pipeb::real_on() && !super::pipeb::sim_active() }

/// On the real pipes only a framebuffer the plane can show is accepted; the stub shows nothing.
fn flip_check<const N: usize>(token: u32, sx: u32, sy: u32) -> Result<(), DriverError> {
    if real() { super::pipeb::real_flip_regs(N as u32 + 1, token, sx, sy).map(|_| ()) } else { Ok(()) }
}

fn queue<const N: usize>(token: u32, sx: u32, sy: u32, ev: u32) -> Result<(), DriverError> {
    if real() { super::pipeb::real_flip(N as u32 + 1, token, sx, sy)?; }
    ST[N].flips.fetch_add(1, Ordering::Relaxed);
    event::<N>(ev);
    Ok(())
}

fn queue_fenced<const N: usize>(token: u32, sx: u32, sy: u32, ev: u32, ids: &[u64]) -> Result<(), DriverError> {
    if real() { super::pipeb::real_flip(N as u32 + 1, token, sx, sy)?; }
    ST[N].flips.fetch_add(1, Ordering::Relaxed);
    *ST[N].fenced.lock() = Some((ev, ids.to_vec()));
    Ok(())
}

fn event<const N: usize>(ev: u32) {
    if ev != 0 { ST[N].pending.store(ev, Ordering::Release); }
}

fn busy<const N: usize>() -> bool { ST[N].pending.load(Ordering::Acquire) != 0 || ST[N].fenced.lock().is_some() }

fn wait_idle<const N: usize>(timeout_ns: u64) -> bool {
    let t0 = now_ns();
    while busy::<N>() {
        if now_ns().wrapping_sub(t0) > timeout_ns { return false; }
        let _ = TICK.down_timeout(1_000_000);
    }
    true
}

fn mode<const N: usize>() -> Option<(u32, u32, u32)> {
    let s = &ST[N];
    let w = s.mode_w.load(Ordering::Acquire);
    if w == 0 { None } else { Some((w, s.mode_h.load(Ordering::Acquire), s.mode_r.load(Ordering::Acquire))) }
}

fn frame<const N: usize>() -> (u32, u64) { (ST[N].frame.load(Ordering::Acquire), ST[N].frame_ns.load(Ordering::Acquire)) }

fn vblank_enable<const N: usize>(on: bool) -> bool { ST[N].vbl_on.store(on, Ordering::Release); true }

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

fn ddi_of(idx: usize) -> Option<u32> { Some(idx as u32 / 2) }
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

fn worker() {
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
        crate::kenv::kms::register_overlay(&OVERLAY);
        ilog!("drm: 3 CRTCs (pipes B, C: stub, global apply, 1 overlay each)");
    } else {
        ilog!("drm: 2 CRTCs (pipe B: stub)");
    }
}
