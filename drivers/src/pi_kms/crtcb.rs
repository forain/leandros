//! CRTC B for `pi.kms=2`: HDMI1 as a DRM output, as Linux vc4 exposes it (connector HDMI-A-2,
//! HVS channel 1, pixelvalve 1 with its own vblank IRQ, GIC SPI 110 = bcm2712.dtsi
//! `brcm,bcm2712-pixelvalve1`). The DRM core drives it through `gpu_kms::KmsPipe` (`v3d_scanout`
//! forwards); the hardware bring-up / teardown is the `hdmi1test` path in `hotplug.rs`.
//!
//! Policy in `bpolicy.rs`: only modes the sink lists whose pixel clock equals the live HDMI0
//! clock run (HSM/BVB are shared and never retuned under HDMI0); everything else fails the
//! atomic check. One primary plane (no overlays / cursor yet), unity, XRGB8888, from a single
//! 9-word display list per flip; its UPM buffer (pitch <= 16384) is reserved at modeset.
//! Events complete at the vblank (PV1 IRQ) that latched the list; a 2 ms timer polls as safety.
//! An unplug tears the pipe down (`on_down`): pending events complete, the CRTC reads inactive.
//! The PV1 interrupt is requested at the first modeset, never at boot.

use super::*;
use super::bpolicy;
use super::hotplug;
use super::modeset::fmt_mode;
use super::timing::Mode;

struct B {
    mode: Mode,
    sink_hdmi: bool,
    /// (base, units, handle) of the UPM reservation.
    upm: (u32, u32, u32),
    cur: usize,
    cur_len: usize,
    cur_obj: u32,
    pend: usize,
    pend_obj: u32,
    pending: bool,
    ev: u32,
    issued_ns: u64,
    extra: Vec<(u32, u32)>,
    /// Lists that left the screen: (head, frame count then, words).
    stale: Vec<(usize, u32, usize)>,
    retire: Vec<(u32, u32)>,
    frames: u32,
    last_hd: u32,
}

static BS: Mutex<Option<B>> = Mutex::new(None);
static AVAIL: AtomicBool = AtomicBool::new(false);
static STOPPED: AtomicBool = AtomicBool::new(false);
static PENDING_B: AtomicBool = AtomicBool::new(false);
static VBL_WANT_B: AtomicBool = AtomicBool::new(false);
static IRQ_OK_B: AtomicBool = AtomicBool::new(false);
static IRQ_TRIED: AtomicBool = AtomicBool::new(false);
static LAST_VBL_NS_B: AtomicU64 = AtomicU64::new(0);
static TIMER_B: AtomicPtr<sched::hrtimer::HrTimer> = AtomicPtr::new(core::ptr::null_mut());
static FW_INTEN_B: AtomicU32 = AtomicU32::new(0);
static MODESETS: AtomicU32 = AtomicU32::new(0);
static FLIPS: AtomicU64 = AtomicU64::new(0);
static LATCHED: AtomicU64 = AtomicU64::new(0);
static EVENTS: AtomicU64 = AtomicU64::new(0);
static IRQS: AtomicU64 = AtomicU64::new(0);
static REFUSED: AtomicU32 = AtomicU32::new(0);
static LATE: AtomicU64 = AtomicU64::new(0);
/// `console_restore` blanked the pipe; the next flip lights it again in the same mode.
static BLANKED: AtomicBool = AtomicBool::new(false);
static RESTORES: AtomicU32 = AtomicU32::new(0);
static RESTORE_SKIPPED: AtomicU32 = AtomicU32::new(0);

/// A NONBLOCK commit with IN_FENCE_FD: parked until its fences signal (`fence_worker`).
struct Fenced { obj: u32, phys: u64, w: u32, h: u32, pitch: u32, ev: u32, ids: Vec<u64>, gen: u32 }
static FENCED: Mutex<Option<Fenced>> = Mutex::new(None);
static FENCED_PENDING: AtomicBool = AtomicBool::new(false);
static FGEN: AtomicU32 = AtomicU32::new(0);
static FWORK: sched::ksync::KSemaphore = sched::ksync::KSemaphore::new(0);
static FWORKER: AtomicBool = AtomicBool::new(false);
static FENCED_N: AtomicU64 = AtomicU64::new(0);
static FENCED_LATE: AtomicU64 = AtomicU64::new(0);
static FENCED_DROPPED: AtomicU64 = AtomicU64::new(0);

/// Called from `init` at `pi.kms>=2` (and `pi.kms.crtcb` not 0) once the HPD thread is started.
pub fn init(cmdline: &str) {
    if cmdline.split_ascii_whitespace().any(|t| t == "pi.kms.crtcb=0" || t == "pi.kms.hpd=off") { log("[pikms] crtcb: disabled by knob\n"); return; }
    if PV_VA[1].load(Ordering::Relaxed) == 0 { return; }
    FW_INTEN_B.store(pv1_rd(PV_INTEN), Ordering::Relaxed);
    let tm = alloc::boxed::Box::into_raw(sched::hrtimer::HrTimer::new(tick, 0, sched::hrtimer::TimerMode::Worker));
    TIMER_B.store(tm, Ordering::Release);
    *BS.lock() = None;
    AVAIL.store(true, Ordering::Release);
    log(&format!("[pikms] crtcb: HDMI-A-2 / CRTC B available (ch1, pv1 spi {}, fw pv1 inten={:#x})\n", PV_SPI[1], FW_INTEN_B.load(Ordering::Relaxed)));
}

pub fn available() -> bool { AVAIL.load(Ordering::Acquire) && !STOPPED.load(Ordering::Acquire) }

fn pv1_rd(off: usize) -> u32 { unsafe { ((PV_VA[1].load(Ordering::Relaxed) + off) as *const u32).mmio_read() } }
fn pv1_wr(off: usize, v: u32) { unsafe { <u32 as Mmio>::mmio_write((PV_VA[1].load(Ordering::Relaxed) + off) as *mut u32, v) } }
fn hd1_count() -> u32 { unsafe { ((HD_VA.load(Ordering::Relaxed) + HD_FRAME_COUNT[1]) as *const u32).mmio_read() } }

/// The HDMI-A-2 connector as the DRM core reports it.
pub struct ConnView {
    pub connected: bool,
    pub edid: Vec<u8>,
    pub modes: [Mode; bpolicy::OFFER_MAX],
    pub nmodes: usize,
    pub mm: (u32, u32),
}

pub fn conn() -> ConnView {
    let (conn, raw, list, _) = hotplug::sink_view();
    let ppc = modeset::snapshot().map_or(2, |s| s.ppc);
    let live = modeset::snapshot().map(|s| s.cur);
    let (modes, nmodes) = if conn { bpolicy::offered(&list, live.as_ref(), ppc) } else { ([Mode::default(); bpolicy::OFFER_MAX], 0) };
    let mm = bpolicy::edid_size_mm(&raw);
    ConnView { connected: conn, edid: raw, modes, nmodes, mm }
}

/// Atomic check of a CRTC B mode: the sink's matching mode, or the reason it is refused.
pub fn check(m: &Mode) -> Result<Mode, DriverError> {
    if !available() { return Err(DriverError::NotFound); }
    let (conn, _, list, _) = hotplug::sink_view();
    let snap = modeset::snapshot();
    match bpolicy::check(conn, snap.as_ref().map(|s| &s.cur), &list, m, snap.map_or(2, |s| s.ppc)) {
        Ok(x) => Ok(x),
        Err(why) => { REFUSED.fetch_add(1, Ordering::Relaxed); log(&format!("[pikms] crtcb: mode {} refused: {}\n", fmt_mode(m), why)); Err(DriverError::InvalidParameter) }
    }
}

pub fn mode() -> Option<(u32, u32, u32)> {
    let g = BS.try_lock()?;
    g.as_ref().map(|b| (b.mode.hdisplay, b.mode.vdisplay, (b.mode.refresh_mhz() + 500) / 1000))
}

/// Light HDMI-A-2 with `m` (CRTC B on). The picture arrives with the first flip.
pub fn modeset(m: &Mode) -> Result<(), DriverError> {
    let sink = check(m)?;
    {
        let g = BS.lock();
        if let Some(b) = g.as_ref() { if bpolicy::same_timing(&b.mode, &sink) && !BLANKED.load(Ordering::Acquire) { return Ok(()); } }
    }
    if BS.lock().is_some() { disable(); }
    let hdmi = hotplug::sink_view().3;
    let head = match hotplug::drm_up(sink, hdmi) {
        Ok(h) => h,
        Err(why) => { log(&format!("[pikms] crtcb: modeset {} failed: {}\n", fmt_mode(&sink), why)); return Err(DriverError::Io); }
    };
    let upm = {
        let mut g = STATE.lock();
        g.as_mut().and_then(|s| { let u = plane::upm_units(bpolicy::UPM_PITCH_MAX, 0); s.upm.alloc(u).map(|(b, h)| (b, u, h)) })
    };
    let Some(upm) = upm else {
        log("[pikms] crtcb: no UPM space for the primary plane\n");
        hotplug::drm_down("no UPM space");
        free_list(head, 1);
        return Err(DriverError::Io);
    };
    request_irq_once();
    *BS.lock() = Some(B { mode: sink, sink_hdmi: hdmi, upm, cur: head, cur_len: 1, cur_obj: 0, pend: 0, pend_obj: 0, pending: false, ev: 0, issued_ns: 0,
        extra: Vec::new(), stale: Vec::new(), retire: Vec::new(), frames: 0, last_hd: hd1_count() });
    MODESETS.fetch_add(1, Ordering::Relaxed);
    BLANKED.store(false, Ordering::Release);
    update_inten();
    log(&format!("[pikms] crtcb: CRTC B on: {} ({})\n", fmt_mode(&sink), if hdmi { "hdmi" } else { "dvi" }));
    Ok(())
}

/// Turn CRTC B off: pending events complete, the pipe goes down, lists and BOs are released.
pub fn disable() {
    cancel_fenced();
    teardown("crtc disabled");
}

/// The sink went away (HPD thread): the pipe is already down in hardware.
pub fn on_down(why: &str) {
    cancel_fenced();
    teardown(why);
}

/// `console_restore` for CRTC B (VT switch, panic, kexec; also from task context): blank HDMI1 so
/// it does not keep the compositor's last frame under the console. Only `try_lock`s: when a lock
/// is held by the interrupted context nothing is done (counted). The software state stays; the next
/// flip lights the pipe again in the same mode (`relight`). A fenced commit is cancelled.
pub fn restore() {
    if !AVAIL.load(Ordering::Acquire) { return; }
    let Some(g) = BS.try_lock() else { RESTORE_SKIPPED.fetch_add(1, Ordering::Relaxed); return };
    let lit = g.is_some() && !BLANKED.load(Ordering::Acquire) && hotplug::drm_is_up();
    match bpolicy::restore_plan(lit, true) {
        bpolicy::Restore::Nothing | bpolicy::Restore::Skip => return,
        bpolicy::Restore::Blank => {}
    }
    if !hotplug::drm_down_try("console restore") { RESTORE_SKIPPED.fetch_add(1, Ordering::Relaxed); return; }
    BLANKED.store(true, Ordering::Release);
    RESTORES.fetch_add(1, Ordering::Relaxed);
    drop(g);
    // The hardware is stopped: no latch can come, no vblank. Cancel a parked fenced commit (the
    // worker completes its event in task context) and let the pending flip's latch check time out.
    FGEN.fetch_add(1, Ordering::AcqRel);
    FWORK.up();
    update_inten();
    arm(sched::monotonic_ns() + 2_000_000);
}

/// Light the blanked pipe again in its old mode (the first flip after a console hand-off).
fn relight() -> Result<(), DriverError> {
    let m = BS.lock().as_ref().map(|b| b.mode).ok_or(DriverError::NotFound)?;
    teardown("console restore relight");
    modeset(&m)
}

/// Cancel the parked fenced commit (disable / unplug): its event completes, its BO reference drops.
fn cancel_fenced() {
    FGEN.fetch_add(1, Ordering::AcqRel);
    FWORK.up();
    let f = FENCED.lock().take();
    FENCED_PENDING.store(false, Ordering::Release);
    if let Some(f) = f { drop_fenced(f); }
}

fn drop_fenced(f: Fenced) {
    FENCED_DROPPED.fetch_add(1, Ordering::Relaxed);
    complete(f.ev, 0, sched::monotonic_ns());
    if f.obj != 0 { dri::v3d_scanout_unref(f.obj); }
}

/// IN_FENCE_FD fast path (`KmsPipe::queue_fenced`): returns at once; the worker waits `ids`, then
/// arms the flip. The commit stays pending (`busy`, so the next NONBLOCK commit gets EBUSY, as
/// Linux) until the fences signal; disable / unplug / console hand-off cancel it.
pub fn queue_fenced(obj: u32, phys: u64, w: u32, h: u32, pitch: u32, ev: u32, ids: &[u64]) -> Result<(), DriverError> {
    if !available() { return Err(DriverError::NotFound); }
    let up = BS.lock().is_some();
    bpolicy::fence_admit(ids.len(), FENCED_PENDING.load(Ordering::Acquire), PENDING_B.load(Ordering::Acquire), up).map_err(|e| match e {
        bpolicy::FenceErr::Inval => DriverError::Errno(22),
        bpolicy::FenceErr::Busy => DriverError::Errno(16),
        bpolicy::FenceErr::NoDev => DriverError::NotFound,
    })?;
    if !bpolicy::fb_ok(w, h, phys, pitch) { return Err(DriverError::InvalidParameter); }
    if obj != 0 && !dri::v3d_scanout_ref_obj(obj) { return Err(DriverError::NotFound); }
    {
        let mut g = FENCED.lock();
        if g.is_some() { drop(g); if obj != 0 { dri::v3d_scanout_unref(obj); } return Err(DriverError::Errno(16)); }
        *g = Some(Fenced { obj, phys, w, h, pitch, ev, ids: ids.to_vec(), gen: FGEN.load(Ordering::Acquire) });
        FENCED_PENDING.store(true, Ordering::Release);
    }
    FENCED_N.fetch_add(1, Ordering::Relaxed);
    if !FWORKER.swap(true, Ordering::AcqRel) {
        if sched::kthread::spawn("pikms-bfence", fence_worker).is_none() { FWORKER.store(false, Ordering::Release); log("[pikms] crtcb: fence worker did not start\n"); }
    }
    FWORK.up();
    Ok(())
}

const FENCE_SLICE_NS: u64 = 10_000_000;

fn fence_worker() {
    loop {
        FWORK.down();
        if STOPPED.load(Ordering::Acquire) { return; }
        loop {
            let (gen, ids) = match FENCED.lock().as_ref() { Some(f) => (f.gen, f.ids.clone()), None => break };
            let t0 = sched::monotonic_ns();
            let cur = |g: u32| FGEN.load(Ordering::Acquire) == g;
            let w = loop {
                if !cur(gen) || STOPPED.load(Ordering::Acquire) { break bpolicy::FenceWait::Signalled; }
                match dri::wait_fences(&ids, sched::monotonic_ns() + FENCE_SLICE_NS) {
                    Ok(()) => break bpolicy::FenceWait::Signalled,
                    Err(DriverError::Busy) => if sched::monotonic_ns().wrapping_sub(t0) >= bpolicy::FENCE_TIMEOUT_NS { break bpolicy::FenceWait::TimedOut; },
                    Err(_) => { sched::kthread::sleep_ns(1_000_000); break bpolicy::FenceWait::Interrupted; }
                }
            };
            let live = cur(gen) && !STOPPED.load(Ordering::Acquire) && FENCED.lock().as_ref().map_or(false, |f| f.gen == gen);
            match bpolicy::fence_outcome(live, w) {
                bpolicy::FenceAct::Rewait => continue,
                bpolicy::FenceAct::Drop => {
                    // Cancelled (console hand-off) with the commit still parked: finish it here.
                    let f = { let mut g = FENCED.lock(); if g.as_ref().map_or(false, |f| f.gen == gen) { g.take() } else { None } };
                    FENCED_PENDING.store(false, Ordering::Release);
                    if let Some(f) = f { drop_fenced(f); }
                    break;
                }
                act => {
                    let f = FENCED.lock().take();
                    let Some(f) = f else { break };
                    if act == bpolicy::FenceAct::ArmLate {
                        FENCED_LATE.fetch_add(1, Ordering::Relaxed);
                        log("[pikms] crtcb: in-fence wait timed out; flipping anyway\n");
                    }
                    // The flip takes over `PENDING_B` before the commit stops being "parked".
                    let _ = dri::v3d_scanout_wait(f.obj, 200_000_000);
                    let r = queue(f.obj, f.phys, f.w, f.h, f.pitch, f.ev);
                    FENCED_PENDING.store(false, Ordering::Release);
                    if f.obj != 0 { dri::v3d_scanout_unref(f.obj); }
                    if let Err(e) = r {
                        log(&format!("[pikms] crtcb: fenced flip failed ({:?}); event completed\n", e));
                        complete(f.ev, 0, sched::monotonic_ns());
                    }
                    break;
                }
            }
        }
    }
}

fn teardown(why: &str) {
    let b = BS.lock().take();
    PENDING_B.store(false, Ordering::Release);
    hotplug::drm_down(why);
    update_inten();
    let Some(mut b) = b else { return };
    let now = sched::monotonic_ns();
    if b.ev != 0 { complete(b.ev, b.frames, now); }
    for (e, _) in core::mem::take(&mut b.extra) { complete(e, b.frames, now); }
    // The channel is stopped: every list is free at once.
    let mut lists: Vec<(usize, usize)> = b.stale.iter().map(|x| (x.0, x.2)).collect();
    lists.push((b.cur, b.cur_len));
    if b.pending { lists.push((b.pend, plane::WORDS + 1)); }
    for (h, len) in lists.into_iter().filter(|x| x.0 != 0) { free_list(h, len); }
    for o in [b.cur_obj, b.pend_obj].into_iter().filter(|&o| o != 0).chain(b.retire.iter().map(|x| x.0)) { dri::v3d_scanout_unref(o); }
    if let Some(s) = STATE.lock().as_mut() { s.upm.free(b.upm.0, b.upm.2); }
    log(&format!("[pikms] crtcb: CRTC B off ({})\n", why));
}

pub fn stop() {
    STOPPED.store(true, Ordering::Release);
    FWORK.up();
    PENDING_B.store(false, Ordering::Release);
    if let Some(mut g) = BS.try_lock() { if let Some(b) = g.as_mut() { b.pending = false; } }
}

fn free_list(head: usize, len: usize) {
    for i in 0..len { wr(DLIST_OFF + (head + i) * 4, DLIST_FREE); }
    if let Some(s) = STATE.lock().as_mut() { s.alloc.free(head); }
}

fn complete(ev: u32, seq: u32, now: u64) {
    if ev != 0 { dri::ext_event_complete(ev, seq, now); EVENTS.fetch_add(1, Ordering::Relaxed); }
}

fn request_irq_once() {
    if IRQ_TRIED.swap(true, Ordering::AcqRel) { return; }
    match crate::irq::request_irq(crate::irq::IrqSource::Line(crate::bcm2712_gpio::spi_intid(PV_SPI[1])), isr, 0) {
        Ok(h) => { core::mem::forget(h); IRQ_OK_B.store(true, Ordering::Release); }
        Err(e) => log(&format!("[pikms] crtcb: pv1 irq unavailable ({:?}); the 2 ms safety poll completes flips\n", e)),
    }
}

/// PV1 INTEN: the firmware's bits plus VFP_START while a flip or a vblank client waits and the pipe is up.
fn update_inten() {
    if PV_VA[1].load(Ordering::Relaxed) == 0 || !IRQ_OK_B.load(Ordering::Relaxed) { return; }
    let up = hotplug::drm_is_up();
    let want = up && (PENDING_B.load(Ordering::Acquire) || VBL_WANT_B.load(Ordering::Acquire));
    let fw = FW_INTEN_B.load(Ordering::Relaxed);
    pv1_wr(PV_INTEN, if want { pv::inten_on(fw) } else { pv::inten_off(fw) });
}

fn service(b: &mut B, now: u64) {
    let hd = hd1_count();
    b.frames = b.frames.wrapping_add(pv::frames_between(b.last_hd, hd));
    b.last_hd = hd;
    let lact = rd(ch(1, CH_DL)) & DL_LACT_MASK;
    if b.pending {
        match console::latch_check(lact, b.pend as u32, now.wrapping_sub(b.issued_ns)) {
            Latch::Latched => {
                if b.cur != 0 { b.stale.push((b.cur, b.frames, b.cur_len)); }
                if b.cur_obj != 0 { b.retire.push((b.cur_obj, b.frames)); }
                b.cur = b.pend;
                b.cur_len = plane::WORDS + 1;
                b.cur_obj = b.pend_obj;
                b.pending = false;
                LATCHED.fetch_add(1, Ordering::Relaxed);
                if now.wrapping_sub(b.issued_ns) > 40_000_000 { LATE.fetch_add(1, Ordering::Relaxed); }
                complete(core::mem::take(&mut b.ev), b.frames, now);
            }
            Latch::TimedOut => {
                // Nothing latched: complete the event so userspace is not stuck, keep the old list on screen.
                b.pending = false;
                log(&format!("[pikms] crtcb: list at {} never became active (lact={:#x}); flip dropped\n", b.pend, lact));
                b.stale.push((b.pend, b.frames, plane::WORDS + 1));
                if b.pend_obj != 0 { b.retire.push((b.pend_obj, b.frames)); }
                proc::set_err("crtcb list never latched");
                complete(core::mem::take(&mut b.ev), b.frames, now);
            }
            Latch::Waiting => {}
        }
    }
    if !b.pending {
        let frames = b.frames;
        let (done, keep): (Vec<_>, Vec<_>) = core::mem::take(&mut b.extra).into_iter().partition(|(_, at)| frames != *at);
        b.extra = keep;
        for (e, _) in done { complete(e, frames, now); }
    }
    let frames = b.frames;
    let on_screen = b.cur;
    let mut keep = Vec::new();
    for (h, at, len) in core::mem::take(&mut b.stale) {
        if frames.wrapping_sub(at) >= 2 && h != on_screen && h != lact as usize {
            // dlist RAM is the allocator's: leave the entry for the next sweep if its lock is busy (IRQ context).
            match STATE.try_lock() {
                Some(mut g) => { for i in 0..len { wr(DLIST_OFF + (h + i) * 4, DLIST_FREE); } if let Some(s) = g.as_mut() { s.alloc.free(h); } }
                None => keep.push((h, at, len)),
            }
        } else { keep.push((h, at, len)); }
    }
    b.stale = keep;
    let mut keep = Vec::new();
    for (o, at) in core::mem::take(&mut b.retire) {
        if frames.wrapping_sub(at) >= 2 { dri::v3d_scanout_unref(o); } else { keep.push((o, at)); }
    }
    b.retire = keep;
    PENDING_B.store(b.pending || !b.extra.is_empty(), Ordering::Release);
}

extern "C" fn isr(_ctx: usize) -> crate::irq::IrqReturn {
    use crate::irq::IrqReturn;
    let a = pv::irq_action(pv1_rd(PV_INTSTAT));
    if !a.vblank { return IrqReturn::None; }
    pv1_wr(PV_INTSTAT, a.ack);
    let now = sched::monotonic_ns();
    LAST_VBL_NS_B.store(now, Ordering::Relaxed);
    IRQS.fetch_add(1, Ordering::Relaxed);
    crate::drm_vblank::vblank_handle(1, hd1_count(), now);
    if !STOPPED.load(Ordering::Relaxed) {
        if let Some(mut g) = BS.try_lock() {
            if let Some(b) = g.as_mut() { service(b, now); }
        }
        update_inten();
    }
    IrqReturn::Handled
}

fn arm(at: u64) {
    let p = TIMER_B.load(Ordering::Acquire);
    if p.is_null() { return; }
    let t = unsafe { &*p };
    t.cancel();
    t.start_at(at, 0);
}

extern "C" fn tick(_ctx: usize) {
    if STOPPED.load(Ordering::Relaxed) { return; }
    let now = sched::monotonic_ns();
    let Some(mut g) = BS.try_lock() else { arm(now + 500_000); return };
    let Some(b) = g.as_mut() else { return };
    service(b, now);
    if b.pending || !b.extra.is_empty() { arm(now + 2_000_000); }
    else if !b.stale.is_empty() || !b.retire.is_empty() { arm(now + 20_000_000); }
    drop(g);
    update_inten();
}

pub fn busy() -> bool { PENDING_B.load(Ordering::Acquire) || FENCED_PENDING.load(Ordering::Acquire) }

pub fn wait_idle(timeout_ns: u64) -> bool {
    let t0 = sched::monotonic_ns();
    while busy() {
        if sched::monotonic_ns().wrapping_sub(t0) > timeout_ns { return false; }
        sched::kthread::sleep_ns(500_000);
    }
    true
}

/// A commit that flipped nothing: complete `ev` at the next vblank.
pub fn event(ev: u32) {
    let mut g = BS.lock();
    let Some(b) = g.as_mut() else { complete(ev, 0, sched::monotonic_ns()); return };
    b.extra.push((ev, b.frames));
    PENDING_B.store(true, Ordering::Release);
    drop(g);
    update_inten();
    arm(sched::monotonic_ns() + 2_000_000);
}

pub fn vblank_enable(on: bool) -> bool {
    VBL_WANT_B.store(on, Ordering::Release);
    update_inten();
    IRQ_OK_B.load(Ordering::Relaxed)
}

pub fn frame() -> (u32, u64) {
    let t = LAST_VBL_NS_B.load(Ordering::Relaxed);
    (hd1_count(), if t == 0 { sched::monotonic_ns() } else { t })
}

/// Queue the BO window on channel 1; `ev` (nonzero) completes when the list latched.
pub fn queue(obj: u32, phys: u64, w: u32, h: u32, pitch: u32, ev: u32) -> Result<(), DriverError> {
    if !available() { return Err(DriverError::NotFound); }
    if !bpolicy::fb_ok(w, h, phys, pitch) { return Err(DriverError::InvalidParameter); }
    if BLANKED.load(Ordering::Acquire) { relight()?; }
    let mut g = BS.lock();
    // A list still waiting for its latch: wait it out (bounded), as `pi_kms::queue`.
    let t0 = sched::monotonic_ns();
    loop {
        let b = g.as_mut().ok_or(DriverError::NotFound)?;
        service(b, sched::monotonic_ns());
        if !b.pending { break; }
        if sched::monotonic_ns().wrapping_sub(t0) > 150_000_000 { return Err(DriverError::Io); }
        drop(g);
        sched::kthread::sleep_ns(1_000_000);
        g = BS.lock();
    }
    let b = g.as_mut().ok_or(DriverError::NotFound)?;
    if obj != 0 && !dri::v3d_scanout_ref_obj(obj) { return Err(DriverError::NotFound); }
    let (cw, chh) = (b.mode.hdisplay, b.mode.vdisplay);
    let (vw, vh) = (w.min(cw), h.min(chh));
    let req = plane::Req { fb: plane::Fb { phys, pitch, w, h, argb: false }, src: [0, 0, vw << 16, vh << 16], x: 0, y: 0, w: vw, h: vh, alpha: 0xffff, blend: 2 };
    let placed = match plane::place(&req, cw, chh) {
        Ok(Some(p)) => p,
        _ => { if obj != 0 { dri::v3d_scanout_unref(obj); } return Err(DriverError::InvalidParameter); }
    };
    let words = plane::encode(&req, &placed, b.upm.0, b.upm.2);
    let head = STATE.lock().as_mut().and_then(|s| s.alloc.alloc(plane::WORDS + 1, |at, n| (0..n).all(|i| { let x = dl_word(at + i); x == DLIST_FREE || x == 0 })));
    let Some(head) = head else {
        if obj != 0 { dri::v3d_scanout_unref(obj); }
        proc::set_err("crtcb: no free dlist RAM");
        return Err(DriverError::Io);
    };
    for (i, wd) in words.iter().enumerate() { wr(DLIST_OFF + (head + i) * 4, *wd); }
    wr(DLIST_OFF + (head + plane::WORDS) * 4, CTL0_END);
    unsafe { core::arch::asm!("dsb sy", options(nostack, preserves_flags)); }
    b.pend = head;
    b.pend_obj = obj;
    b.pending = true;
    b.ev = ev;
    b.issued_ns = sched::monotonic_ns();
    PENDING_B.store(true, Ordering::Release);
    wr(ch(1, CH_LPTRS), head as u32);
    let n = FLIPS.fetch_add(1, Ordering::Relaxed) + 1;
    drop(g);
    update_inten();
    arm(sched::monotonic_ns() + 2_000_000);
    if crate::kms_v3d::flip_log_due(n) { log(&format!("[pikms] crtcb flip {} list={} ptr={:#x} pitch={}\n", n, head, phys, pitch)); }
    Ok(())
}

pub fn text(out: &mut String) {
    use core::fmt::Write;
    if !AVAIL.load(Ordering::Relaxed) { return; }
    let (up, mode) = match BS.try_lock() {
        Some(g) => match g.as_ref() { Some(b) => (true, fmt_mode(&b.mode)), None => (false, String::from("-")) },
        None => (true, String::from("?")),
    };
    let _ = writeln!(out, "pikms: crtcb: {}{} mode={} modesets={} flips={} latched={} events={} irqs={} refused={} late={} irq={} fenced={} fence_late={} fence_dropped={} restores={} restore_skipped={}",
        if up { "on" } else { "off" }, if BLANKED.load(Ordering::Relaxed) { " (blanked)" } else { "" }, mode, MODESETS.load(Ordering::Relaxed), FLIPS.load(Ordering::Relaxed), LATCHED.load(Ordering::Relaxed),
        EVENTS.load(Ordering::Relaxed), IRQS.load(Ordering::Relaxed), REFUSED.load(Ordering::Relaxed), LATE.load(Ordering::Relaxed),
        if IRQ_OK_B.load(Ordering::Relaxed) { "pv1" } else { "none" },
        FENCED_N.load(Ordering::Relaxed), FENCED_LATE.load(Ordering::Relaxed), FENCED_DROPPED.load(Ordering::Relaxed),
        RESTORES.load(Ordering::Relaxed), RESTORE_SKIPPED.load(Ordering::Relaxed));
}
