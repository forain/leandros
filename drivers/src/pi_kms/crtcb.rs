//! CRTC B for `pi.kms=2`: HDMI1 as a DRM output, as Linux vc4 exposes it (connector HDMI-A-2,
//! HVS channel 1, pixelvalve 1 with its own vblank IRQ, GIC SPI 110 = bcm2712.dtsi
//! `brcm,bcm2712-pixelvalve1`). The DRM core drives it through `gpu_kms::KmsPipe` (`v3d_scanout`
//! forwards); the hardware bring-up / teardown is the `hdmi1test` path in `hotplug.rs`.
//!
//! Policy in `bpolicy.rs`: only modes the sink lists whose pixel clock equals the live HDMI0
//! clock run (HSM/BVB are shared and never retuned under HDMI0); everything else fails the
//! atomic check. The primary plane is unity XRGB8888 with its UPM buffer (pitch <= 16384) reserved at
//! modeset. Two overlay planes and a cursor plane (`plane::SlotSet`, as CRTC A) follow it in the same
//! list: every flip or plane change writes one fresh list (primary + visible planes) on channel 1,
//! UPM blocks come from the allocator CRTC A shares, a cursor move rewrites only POS0 of the live
//! entry. Knobs `pi.kms.overlays=0` / `pi.kms.cursor=0` apply to both CRTCs.
//! Events complete at the vblank (PV1 IRQ) that latched the list; a 2 ms timer polls as safety.
//! An unplug tears the pipe down (`on_down`): pending events complete, the CRTC reads inactive.
//! The PV1 interrupt is requested at the first modeset, never at boot.

use crate::fx16::Fx16;
use super::*;
use super::bpolicy;
use super::hotplug;
use super::modeset::fmt_mode;
use super::timing::Mode;

struct B {
    mode: Mode,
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
    /// Overlay + cursor planes of this CRTC, the UPM blocks of hidden / grown ones (base, handle, frame
    /// count then; freed two vblanks later), and the primary the newest list shows.
    slots: plane::SlotSet,
    /// Overlay planes of the commit being applied (as CRTC A's).
    staged: plane::Staged,
    upm_stale: Vec<(u32, u32, u32)>,
    last_prim: Option<Prim>,
    pend_len: usize,
    cur_ov: [u32; plane::SLOTS],
    pend_ov: [u32; plane::SLOTS],
    cur_cursor: Option<(usize, plane::Placed)>,
    pend_cursor: Option<(usize, plane::Placed)>,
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
static OVL_SETS: AtomicU64 = AtomicU64::new(0);
static PLANE_LISTS: AtomicU64 = AtomicU64::new(0);
static CURSOR_SETS: AtomicU64 = AtomicU64::new(0);
static CURSOR_MOVES: AtomicU64 = AtomicU64::new(0);
static CURSOR_REBUILDS: AtomicU64 = AtomicU64::new(0);
/// Phys of CRTC B's two cursor image buffers (CURSOR_BYTES each); 0 when none.
static CURSOR_BUF_B: AtomicU64 = AtomicU64::new(0);
static CURSOR_ACTIVE_B: AtomicUsize = AtomicUsize::new(0);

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
    if CURSOR_KNOB.load(Ordering::Relaxed) {
        if let Some(phys) = mm::buddy::alloc(7) {
            unsafe { core::ptr::write_bytes(mm::phys_to_virt(phys) as *mut u8, 0, 2 * CURSOR_BYTES); }
            dc_clean(mm::phys_to_virt(phys), 2 * CURSOR_BYTES);
            CURSOR_BUF_B.store(phys as u64, Ordering::Release);
        } else { log("[pikms] crtcb: no memory for the cursor buffers: no hardware cursor on HDMI-A-2\n"); }
    }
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
    *BS.lock() = Some(B { mode: sink, upm, cur: head, cur_len: 1, cur_obj: 0, pend: 0, pend_obj: 0, pending: false, ev: 0, issued_ns: 0,
        extra: Vec::new(), stale: Vec::new(), retire: Vec::new(), frames: 0, last_hd: hd1_count(),
        slots: plane::SlotSet::new(), staged: plane::Staged::new(), upm_stale: Vec::new(), last_prim: None, pend_len: 0, cur_ov: [0; plane::SLOTS], pend_ov: [0; plane::SLOTS],
        cur_cursor: None, pend_cursor: None });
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
    let (m, reqs, objs, staged) = BS.lock().as_ref().map(|b| (b.mode, b.slots.req, b.slots.obj, b.staged)).ok_or(DriverError::NotFound)?;
    teardown("console restore relight");
    modeset(&m)?;
    // The planes the compositor set stay set across the blank.
    if let Some(b) = BS.lock().as_mut() { b.slots.req = reqs; b.slots.obj = objs; b.staged = staged; }
    Ok(())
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
    if b.pending { lists.push((b.pend, b.pend_len)); }
    for (h, len) in lists.into_iter().filter(|x| x.0 != 0) { free_list(h, len); }
    let ovs = b.cur_ov.iter().chain(b.pend_ov.iter()).copied();
    for o in [b.cur_obj, b.pend_obj].into_iter().chain(ovs).filter(|&o| o != 0).chain(b.retire.iter().map(|x| x.0)) { dri::v3d_scanout_unref(o); }
    if let Some(s) = STATE.lock().as_mut() {
        s.upm.free(b.upm.0, b.upm.2);
        for u in b.slots.blocks() { s.upm.free(u.0, u.2); }
        for u in b.upm_stale.iter() { s.upm.free(u.0, u.1); }
    }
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
                for o in core::mem::replace(&mut b.cur_ov, core::mem::take(&mut b.pend_ov)) { if o != 0 { b.retire.push((o, b.frames)); } }
                b.cur = b.pend;
                b.cur_len = b.pend_len;
                b.cur_obj = b.pend_obj;
                b.cur_cursor = b.pend_cursor.take();
                b.pending = false;
                LATCHED.fetch_add(1, Ordering::Relaxed);
                if now.wrapping_sub(b.issued_ns) > 40_000_000 { LATE.fetch_add(1, Ordering::Relaxed); }
                complete(core::mem::take(&mut b.ev), b.frames, now);
            }
            Latch::TimedOut => {
                // Nothing latched: complete the event so userspace is not stuck, keep the old list on screen.
                b.pending = false;
                log(&format!("[pikms] crtcb: list at {} never became active (lact={:#x}); flip dropped\n", b.pend, lact));
                b.stale.push((b.pend, b.frames, b.pend_len));
                if b.pend_obj != 0 { b.retire.push((b.pend_obj, b.frames)); }
                for o in core::mem::take(&mut b.pend_ov) { if o != 0 { b.retire.push((o, b.frames)); } }
                b.pend_cursor = None;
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
    if !b.upm_stale.is_empty() {
        if let Some(mut g) = STATE.try_lock() {
            let frames = b.frames;
            let (done, keep): (Vec<_>, Vec<_>) = core::mem::take(&mut b.upm_stale).into_iter().partition(|u| frames.wrapping_sub(u.2) >= 2);
            if let Some(s) = g.as_mut() { for u in done { s.upm.free(u.0, u.1); } }
            b.upm_stale = keep;
        }
    }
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
    else if !b.stale.is_empty() || !b.retire.is_empty() || !b.upm_stale.is_empty() { arm(now + 20_000_000); }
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

/// The refusals `queue` raises before it waits or touches the list: pipe present, framebuffer
/// within the scanout policy. Pure; used by the commit pre-check.
pub fn precheck(phys: u64, w: u32, h: u32, pitch: u32) -> Result<(), DriverError> {
    if !available() { return Err(DriverError::NotFound); }
    if !bpolicy::fb_ok(w, h, phys, pitch) { return Err(DriverError::InvalidParameter); }
    Ok(())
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
    let p = Prim { obj, phys, pitch, w, h };
    // The commit's overlay planes go into the same list as its primary.
    let (old, _) = apply_staged(b);
    let comp = match compose(b, &p) { Ok(c) => c, Err(e) => { b.slots.undo(&old); return Err(e); } };
    b.staged = plane::Staged::new();
    let comp_head = comp.head;
    install(b, comp, &p, false);
    b.ev = ev;
    PENDING_B.store(true, Ordering::Release);
    let n = FLIPS.fetch_add(1, Ordering::Relaxed) + 1;
    drop(g);
    update_inten();
    arm(sched::monotonic_ns() + 2_000_000);
    if crate::kms_v3d::flip_log_due(n) { log(&format!("[pikms] crtcb flip {} list={} ptr={:#x} pitch={}\n", n, comp_head, phys, pitch)); }
    Ok(())
}

// ---- list composition: primary + overlay/cursor planes ---------------------------------------------

#[derive(Clone, Copy)]
struct Prim { obj: u32, phys: u64, pitch: u32, w: u32, h: u32 }

/// A composed list written to dlist RAM, not yet pointed at.
struct Comp {
    head: usize,
    len: usize,
    ov: [u32; plane::SLOTS],
    cursor: Option<(usize, plane::Placed)>,
}

/// Hide slot `i`; its HVS memory is freed once the HVS has surely left it.
fn hide_slot(b: &mut B, i: usize) {
    let B { slots, upm_stale, frames, .. } = b;
    slots.hide(i, &mut |base, h| upm_stale.push((base, h, *frames)));
}

/// Write a list showing `p` plus every visible plane; takes one BO reference per plane (and the primary).
fn compose(b: &mut B, p: &Prim) -> Result<Comp, DriverError> {
    if p.obj != 0 && !dri::v3d_scanout_ref_obj(p.obj) { return Err(DriverError::NotFound); }
    let (cw, chh) = (b.mode.hdisplay, b.mode.vdisplay);
    let (vw, vh) = (p.w.min(cw), p.h.min(chh));
    let req = plane::Req { fb: plane::Fb { phys: p.phys, pitch: p.pitch, w: p.w, h: p.h, argb: false, yuv: None }, src: [Fx16::ZERO, Fx16::ZERO, Fx16::px(vw), Fx16::px(vh)], x: 0, y: 0, w: vw, h: vh, alpha: 0xffff, blend: 2, ..Default::default() };
    let placed = match plane::place(&req, cw, chh) {
        Ok(Some(pl)) => pl,
        _ => { if p.obj != 0 { dri::v3d_scanout_unref(p.obj); } return Err(DriverError::InvalidParameter); }
    };
    let prim_words = plane::encode(&req, &placed, b.upm.0, b.upm.2);
    let frames = b.frames;
    let mut retired: Vec<(u32, u32)> = Vec::new();
    let mut g = STATE.lock();
    let Some(s) = g.as_mut() else {
        if p.obj != 0 { dri::v3d_scanout_unref(p.obj); }
        return Err(DriverError::NotFound);
    };
    let c = b.slots.compose(&prim_words, cw, chh, &mut s.upm, &mut |base, h| retired.push((base, h)),
        &mut |_, o| dri::v3d_scanout_ref_obj(o));
    if c.no_mem { proc::set_err("crtcb: no HVS memory for a plane"); }
    b.upm_stale.extend(retired.into_iter().map(|(base, h)| (base, h, frames)));
    let head = s.alloc.alloc(c.len, |at, n| (0..n).all(|i| { let x = dl_word(at + i); x == DLIST_FREE || x == 0 }));
    drop(g);
    let Some(head) = head else {
        if p.obj != 0 { dri::v3d_scanout_unref(p.obj); }
        for &o in &c.ov { if o != 0 { dri::v3d_scanout_unref(o); } }
        proc::set_err("crtcb: no free dlist RAM");
        return Err(DriverError::Io);
    };
    for (i, wd) in c.out[..c.len].iter().enumerate() { wr(DLIST_OFF + (head + i) * 4, *wd); }
    unsafe { core::arch::asm!("dsb sy", options(nostack, preserves_flags)); }
    Ok(Comp { head, len: c.len, ov: c.ov, cursor: c.cursor.map(|(o, pl)| (head + o, pl)) })
}

/// Point channel 1 at a composed list. `replace`: a list still waiting to latch is dropped in favour of
/// this one (its event stays queued and completes when this one latches).
fn install(b: &mut B, c: Comp, p: &Prim, replace: bool) {
    if replace && b.pending {
        b.stale.push((b.pend, b.frames, b.pend_len));
        if b.pend_obj != 0 { b.retire.push((b.pend_obj, b.frames)); }
        for o in core::mem::take(&mut b.pend_ov) { if o != 0 { b.retire.push((o, b.frames)); } }
    }
    b.pend = c.head;
    b.pend_len = c.len;
    b.pend_obj = p.obj;
    b.pend_ov = c.ov;
    b.pend_cursor = c.cursor;
    b.last_prim = Some(*p);
    b.pending = true;
    b.issued_ns = sched::monotonic_ns();
    wr(ch(1, CH_LPTRS), c.head as u32);
}

/// Show the current planes again (a plane changed): a fresh list for the primary that is up, replacing a
/// pending one. Nothing before the first flip (the planes are picked up by it) or while blanked.
fn rebuild(g: &mut spin::MutexGuard<'static, Option<B>>) -> Result<(), DriverError> {
    let b = g.as_mut().ok_or(DriverError::NotFound)?;
    let Some(p) = b.last_prim else { return Ok(()) };
    if BLANKED.load(Ordering::Acquire) { return Ok(()); }
    let comp = compose(b, &p)?;
    install(b, comp, &p, true);
    PENDING_B.store(true, Ordering::Release);
    PLANE_LISTS.fetch_add(1, Ordering::Relaxed);
    Ok(())
}

fn after_rebuild() {
    update_inten();
    arm(sched::monotonic_ns() + 2_000_000);
}

// ---- overlay planes ---------------------------------------------------------------------------------

/// Overlay planes of CRTC B (the same two as CRTC A, same knob).
pub fn overlay_count() -> usize {
    if available() && OVL_KNOB.load(Ordering::Relaxed) && is_live() { plane::OVERLAYS } else { 0 }
}

/// Atomic check (TEST_ONLY and real commits). The CRTC may not be lit yet (a commit lighting it and
/// showing a plane at once): then the rectangle is checked against the largest mode (the real clip
/// happens when the list is written).
pub fn overlay_check(idx: usize, r: &plane::Req) -> Result<(), DriverError> {
    if idx >= plane::OVERLAYS || !available() { return Err(DriverError::InvalidParameter); }
    let (cw, chh, slots) = match BS.lock().as_ref() {
        Some(b) => (b.mode.hdisplay, b.mode.vdisplay, b.slots),
        None => (4096, 4096, plane::SlotSet::new()),
    };
    let mut g = STATE.lock();
    let s = g.as_mut().ok_or(DriverError::NotFound)?;
    slots.check(idx, r, cw, chh, &s.upm).map_err(|_| DriverError::InvalidParameter)?;
    match s.alloc.alloc(plane::LIST_MAX, |at, n| (0..n).all(|i| { let x = dl_word(at + i); x == DLIST_FREE || x == 0 })) {
        Some(at) => { s.alloc.free(at); Ok(()) }
        None => { proc::set_err("crtcb overlay check: no free dlist RAM"); Err(DriverError::InvalidParameter) }
    }
}

/// Note what the commit being applied asks of overlay `idx` (as `pi_kms::overlay_stage`).
pub fn overlay_stage(idx: usize, plane_req: Option<(u32, plane::Req)>, zpos: Option<u32>) -> Result<(), DriverError> {
    if idx >= plane::OVERLAYS { return Err(DriverError::InvalidParameter); }
    let mut g = BS.lock();
    let Some(b) = g.as_mut() else {
        // Hiding a plane of a CRTC that is off is already true.
        return if plane_req.is_none() { Ok(()) } else { Err(DriverError::NotFound) };
    };
    b.staged.set(idx, plane_req, zpos);
    OVL_SETS.fetch_add(1, Ordering::Relaxed);
    Ok(())
}

/// The commit failed before anything of it was shown.
pub fn overlay_drop() {
    if let Some(b) = BS.lock().as_mut() { b.staged = plane::Staged::new(); }
}

fn apply_staged(b: &mut B) -> (plane::Saved, bool) {
    let B { slots, staged, upm_stale, frames, .. } = b;
    slots.apply(staged, &mut |base, h| upm_stale.push((base, h, *frames)))
}

/// Show the staged planes with the primary that is up; nothing to do when the commit's flip took them.
pub fn overlay_show() -> Result<(), DriverError> {
    let mut g = BS.lock();
    let Some(b) = g.as_mut() else { return Ok(()) };
    if b.staged.is_empty() { return Ok(()); }
    let (old, changed) = apply_staged(b);
    b.staged = plane::Staged::new();
    if !changed { return Ok(()); }
    let r = rebuild(&mut g);
    if r.is_err() { if let Some(b) = g.as_mut() { b.slots.undo(&old); } }
    drop(g);
    after_rebuild();
    r
}

// ---- cursor plane -----------------------------------------------------------------------------------

pub fn cursor_available() -> bool { available() && CURSOR_KNOB.load(Ordering::Relaxed) && CURSOR_BUF_B.load(Ordering::Acquire) != 0 && is_live() }

/// Load a `size` x `size` ARGB8888 image from `src_phys` and show it at (x, y) on CRTC B.
pub fn cursor_set(src_phys: u64, pitch: u32, size: u32, x: i32, y: i32) -> bool {
    let buf = CURSOR_BUF_B.load(Ordering::Acquire);
    if !cursor_available() || src_phys == 0 || !matches!(size, 64 | 128 | 256) || pitch < size * 4 { return false; }
    if BS.lock().is_none() { return false; }
    // The buffer written next is not on screen once the list that used it has latched.
    let _ = wait_idle(50_000_000);
    let next = 1 - CURSOR_ACTIVE_B.load(Ordering::Relaxed);
    let dst_phys = buf + (next * CURSOR_BYTES) as u64;
    let row = size as usize * 4;
    let (dst, src) = (mm::phys_to_virt(dst_phys as usize) as *mut u8, mm::phys_to_virt(src_phys as usize) as *const u8);
    unsafe { for r in 0..size as usize { core::ptr::copy_nonoverlapping(src.add(r * pitch as usize), dst.add(r * row), row); } }
    dc_clean(dst as usize, row * size as usize);
    CURSOR_ACTIVE_B.store(next, Ordering::Relaxed);
    let mut g = BS.lock();
    let Some(b) = g.as_mut() else { return false };
    b.slots.req[plane::CURSOR] = Some(plane::Req {
        fb: plane::Fb { phys: dst_phys, pitch: size * 4, w: size, h: size, argb: true, yuv: None },
        src: [Fx16::ZERO, Fx16::ZERO, Fx16::px(size), Fx16::px(size)], x, y, w: size, h: size, alpha: 0xffff, blend: 0, ..Default::default()
    });
    b.slots.obj[plane::CURSOR] = 0;
    CURSOR_SETS.fetch_add(1, Ordering::Relaxed);
    let ok = rebuild(&mut g).is_ok();
    drop(g);
    after_rebuild();
    ok
}

/// Same image, new position: POS0 of the live list when only the position changed, else a new list.
pub fn cursor_move(x: i32, y: i32) {
    let mut g = BS.lock();
    let Some(b) = g.as_mut() else { return };
    let Some(mut req) = b.slots.req[plane::CURSOR] else { return };
    req.x = x;
    req.y = y;
    b.slots.req[plane::CURSOR] = Some(req);
    let now = plane::place(&req, b.mode.hdisplay, b.mode.vdisplay).ok().flatten();
    let newest = if b.pending { b.pend_cursor } else { b.cur_cursor };
    if let (Some(n), Some((_, old))) = (now, newest) {
        if n.w == old.w && n.h == old.h && n.phys == old.phys {
            let word = plane::pos0(n.x, n.y);
            let pend = b.pending;
            for c in [b.pend_cursor.as_mut().filter(|_| pend), b.cur_cursor.as_mut()].into_iter().flatten() {
                wr(DLIST_OFF + (c.0 + 1) * 4, word);
                c.1.x = n.x;
                c.1.y = n.y;
            }
            CURSOR_MOVES.fetch_add(1, Ordering::Relaxed);
            return;
        }
    } else if now.is_none() && newest.is_none() {
        return; // off screen before and after
    }
    CURSOR_REBUILDS.fetch_add(1, Ordering::Relaxed);
    let _ = rebuild(&mut g);
    drop(g);
    after_rebuild();
}

pub fn cursor_hide() {
    let mut g = BS.lock();
    let Some(b) = g.as_mut() else { return };
    if b.slots.req[plane::CURSOR].is_none() { return; }
    hide_slot(b, plane::CURSOR);
    let _ = rebuild(&mut g);
    drop(g);
    after_rebuild();
}

pub fn text(out: &mut String) {
    use core::fmt::Write;
    if !AVAIL.load(Ordering::Relaxed) { return; }
    let (up, mode) = match BS.try_lock() {
        Some(g) => match g.as_ref() { Some(b) => (true, fmt_mode(&b.mode)), None => (false, String::from("-")) },
        None => (true, String::from("?")),
    };
    let _ = writeln!(out, "pikms: crtcb: {}{} mode={} modesets={} flips={} latched={} events={} irqs={} refused={} late={} irq={} fenced={} fence_late={} fence_dropped={} restores={} restore_skipped={} ovl_sets={} plane_lists={} cursor_sets={} cursor_moves={} cursor_rebuilds={}",
        if up { "on" } else { "off" }, if BLANKED.load(Ordering::Relaxed) { " (blanked)" } else { "" }, mode, MODESETS.load(Ordering::Relaxed), FLIPS.load(Ordering::Relaxed), LATCHED.load(Ordering::Relaxed),
        EVENTS.load(Ordering::Relaxed), IRQS.load(Ordering::Relaxed), REFUSED.load(Ordering::Relaxed), LATE.load(Ordering::Relaxed),
        if IRQ_OK_B.load(Ordering::Relaxed) { "pv1" } else { "none" },
        FENCED_N.load(Ordering::Relaxed), FENCED_LATE.load(Ordering::Relaxed), FENCED_DROPPED.load(Ordering::Relaxed),
        RESTORES.load(Ordering::Relaxed), RESTORE_SKIPPED.load(Ordering::Relaxed),
        OVL_SETS.load(Ordering::Relaxed), PLANE_LISTS.load(Ordering::Relaxed), CURSOR_SETS.load(Ordering::Relaxed), CURSOR_MOVES.load(Ordering::Relaxed), CURSOR_REBUILDS.load(Ordering::Relaxed));
}
