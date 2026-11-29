//! Generic DRM vblank core (Linux `drm_vblank.c`), CRTC 0.
//!
//! * `get` / `put`: refcounted. 0 -> 1 turns the backend's vblank interrupt on
//!   (`KmsFlip::vblank_enable`) and starts the core timer; 1 -> 0 turns both off.
//! * `vblank_handle(crtc, seq, ts)` (= `drm_crtc_handle_vblank`): the backend's
//!   interrupt reports the hardware counter and the vblank time. Hard-IRQ safe:
//!   the core lock is a `KSpinLock` (IRQs masked), the due events are collected
//!   under it and completed after it is dropped, and the sleepers are woken with
//!   `sched::try_wake_poll_key`, falling back to `request_poll_wake_key` (a
//!   deferred wake) when the run queue is contended: the same IRQ-safe wake the
//!   DRM event queue uses (`drm_event_wake`). `KSemaphore::up` is also an any-
//!   context call, but a semaphore sleeper cannot be interrupted by a signal,
//!   and WAIT_VBLANK must return EINTR.
//! * The timer (`fire`) is the other half:
//!   - a backend with no interrupt (virtio-gpu, nvidia, the i915 fake device)
//!     gets a 60 Hz source: it polls `vblank_now` on every frame boundary;
//!   - a backend with an interrupt: if no `vblank_handle` came for 1.5 frames,
//!     it polls the counter every 2 ms and handles a moved count itself
//!     (`polled`); if the hardware counter is frozen (PSR, pipe off) for 3
//!     frames it counts from the clock (`off` carries the synthesized frames,
//!     so the sequence stays monotonic when the hardware resumes).
//! * Events (`DRM_VBLANK_EVENT`): `queue_event` keeps (cookie, open, target); the
//!   cookie is a backend event slot (`ext_event_new_vbl`, 16 per open). The
//!   reference taken for the ioctl is put when the event is delivered or its
//!   open closes (`release_open`).
//!
//! Lock order: the core lock, then the backend's own (`vblank_enable` runs under
//! the core lock, so a backend must not call `vblank_handle` under its lock).
//! HW_EVENTS is taken only after the core lock is dropped.

use ::core::sync::atomic::{AtomicPtr, AtomicU32, AtomicU64, Ordering};

use sched::ksync::KSpinLock;

use crate::drm_device_interface::{ext_event_cancel, ext_event_complete_typed, ext_event_new_vbl, vblank_now, DRM_CRTC_ID, DRM_EVENT_VBLANK};
use crate::DriverError;

const EBUSY: i32 = 16;
const EINTR: i32 = 4;
const ENOMEM: i32 = 12;
/// A WAIT_VBLANK sleeps at most this long (Linux: 3 s, then EBUSY).
pub const WAIT_NS: u64 = 3_000_000_000;
const FRAME_NS: u64 = crate::drm_device_interface::SYNTH_VBLANK_NS;
const MAXEV: usize = 64;

#[derive(Clone, Copy)]
struct VEv { cookie: u32, open: u32, target: u32 }

struct Core {
    refs: u32,
    /// An interrupt drives `vblank_handle` (the backend said so on enable).
    irq_driven: bool,
    /// The counter was frozen for 3 frames: the clock counts.
    frozen: bool,
    /// Last hardware counter / time handed to `vblank_handle`.
    hw_last: u32,
    last_ts: u64,
    /// Monotonic ns of the last `vblank_handle`.
    last_handle_ns: u64,
    /// Frames synthesized from the clock, added to every hardware count.
    off: u32,
    ev: [Option<VEv>; MAXEV],
}

static CORE: KSpinLock<Core> = KSpinLock::new(Core {
    refs: 0, irq_driven: false, frozen: false, hw_last: 0, last_ts: 0, last_handle_ns: 0, off: 0, ev: [None; MAXEV],
});
static TIMER: AtomicPtr<sched::hrtimer::HrTimer> = AtomicPtr::new(::core::ptr::null_mut());
static WAITERS: AtomicU32 = AtomicU32::new(0);

static N_IRQ: AtomicU64 = AtomicU64::new(0);
static N_POLLED: AtomicU64 = AtomicU64::new(0);
static N_SYNTH: AtomicU64 = AtomicU64::new(0);
static N_TIMER: AtomicU64 = AtomicU64::new(0);
static N_EVENTS: AtomicU64 = AtomicU64::new(0);
static N_WAKES: AtomicU64 = AtomicU64::new(0);

const VBL_ID: u32 = 0x2000_0000;
const TAG: u64 = sched::poll_tag(sched::poll_class::DRM, VBL_ID);
const KEY: u64 = sched::poll_key(sched::poll_class::DRM, VBL_ID);

/// `target` has been reached by `cur` (the 32-bit counter wraps: half the
/// range is "past").
pub fn passed(cur: u32, target: u32) -> bool { cur.wrapping_sub(target) < 0x8000_0000 }

/// The counter (hardware + synthesized frames) and the time of the latest vblank.
pub fn now() -> (u32, u64) {
    let (hw, ts) = vblank_now();
    let off = CORE.lock().off;
    (hw.wrapping_add(off), ts)
}

fn timer() -> Option<&'static sched::hrtimer::HrTimer> {
    unsafe { TIMER.load(Ordering::Acquire).as_ref() }
}

/// Create the timer (allocates: task context).
fn ensure_timer() {
    if !TIMER.load(Ordering::Acquire).is_null() { return; }
    let t = alloc::boxed::Box::into_raw(sched::hrtimer::HrTimer::new(fire, 0, sched::hrtimer::TimerMode::Irq));
    if TIMER.compare_exchange(::core::ptr::null_mut(), t, Ordering::AcqRel, Ordering::Acquire).is_err() {
        drop(unsafe { alloc::boxed::Box::from_raw(t) });
    }
}

fn arm(at: u64) { if let Some(t) = timer() { let _ = t.start_at(at, 0); } }

/// Take a vblank reference (task context: it may allocate the timer).
pub fn get() -> Result<(), DriverError> {
    ensure_timer();
    let mut c = CORE.lock();
    c.refs += 1;
    if c.refs == 1 {
        let on = crate::gpu_kms::flip().and_then(|f| f.vblank_enable);
        c.irq_driven = on.map_or(false, |f| f(true));
        let (hw, ts) = vblank_now();
        let t = sched::monotonic_ns();
        c.hw_last = hw;
        c.last_ts = ts;
        c.last_handle_ns = t;
        c.frozen = false;
        let at = if c.irq_driven { t + FRAME_NS * 3 / 2 } else { (t / FRAME_NS + 1) * FRAME_NS + 100_000 };
        arm(at);
    }
    Ok(())
}

/// Drop a vblank reference; the last one turns the interrupt and timer off.
/// Any context.
pub fn put() {
    let mut c = CORE.lock();
    if c.refs == 0 { return; }
    c.refs -= 1;
    if c.refs == 0 {
        if let Some(f) = crate::gpu_kms::flip().and_then(|f| f.vblank_enable) { let _ = f(false); }
        c.irq_driven = false;
        if let Some(t) = timer() { t.cancel(); }
    }
}

fn wake() {
    if WAITERS.load(Ordering::Relaxed) == 0 { return; }
    N_WAKES.fetch_add(1, Ordering::Relaxed);
    if !sched::try_wake_poll_key(KEY) { sched::request_poll_wake_key(KEY); }
}

/// Complete the queued events that `seq` reaches and wake the sleepers.
fn deliver(seq: u32, ts: u64) {
    let mut due = [0u32; MAXEV];
    let mut n = 0;
    {
        let mut c = CORE.lock();
        for e in c.ev.iter_mut() {
            if let Some(v) = *e {
                if passed(seq, v.target) { due[n] = v.cookie; n += 1; *e = None; }
            }
        }
    }
    for &cookie in &due[..n] {
        ext_event_complete_typed(cookie, DRM_EVENT_VBLANK, seq, ts);
        N_EVENTS.fetch_add(1, Ordering::Relaxed);
        put();
    }
    wake();
}

/// `drm_crtc_handle_vblank`: the pipe's vblank happened; `seq` is the hardware
/// counter, `ts` the monotonic time of the vblank start. Any context.
pub fn vblank_handle(crtc: u32, seq: u32, ts: u64) {
    if crtc != 0 { return; }
    N_IRQ.fetch_add(1, Ordering::Relaxed);
    handle_inner(seq, ts);
}

fn handle_inner(seq: u32, ts: u64) {
    let t = sched::monotonic_ns();
    let total = {
        let mut c = CORE.lock();
        if seq != c.hw_last { c.frozen = false; }
        c.hw_last = seq;
        c.last_ts = ts;
        c.last_handle_ns = t;
        seq.wrapping_add(c.off)
    };
    deliver(total, ts);
}

extern "C" fn fire(_ctx: usize) {
    N_TIMER.fetch_add(1, Ordering::Relaxed);
    let now = sched::monotonic_ns();
    let (refs, irq, frozen, hw_last, last_ts, last_h) = {
        let c = CORE.lock();
        (c.refs, c.irq_driven, c.frozen, c.hw_last, c.last_ts, c.last_handle_ns)
    };
    if refs == 0 { return; }
    let (hw, ts) = vblank_now();
    let next;
    if !irq {
        if hw != hw_last {
            N_POLLED.fetch_add(1, Ordering::Relaxed);
            handle_inner(hw, ts);
        }
        next = (now / FRAME_NS + 1) * FRAME_NS + 100_000;
    } else if now.saturating_sub(last_h) < FRAME_NS * 3 / 2 {
        next = last_h + FRAME_NS * 3 / 2 + 1_000;
    } else if hw != hw_last {
        if N_POLLED.fetch_add(1, Ordering::Relaxed) == 0 {
            crate::pci::serial_debug("[drm_vblank] interrupt silent: polling the frame counter\n");
        }
        handle_inner(hw, ts);
        next = now + 2_000_000;
    } else if frozen || now.saturating_sub(last_ts) >= FRAME_NS * 3 {
        // The counter does not move: count from the clock.
        let n = (now.saturating_sub(last_ts) / FRAME_NS) as u32;
        if n > 0 {
            let (total, t2) = {
                let mut c = CORE.lock();
                c.frozen = true;
                c.off = c.off.wrapping_add(n);
                c.last_ts = c.last_ts.saturating_add(n as u64 * FRAME_NS);
                c.last_handle_ns = now;
                (c.hw_last.wrapping_add(c.off), c.last_ts)
            };
            N_SYNTH.fetch_add(n as u64, Ordering::Relaxed);
            deliver(total, t2);
        }
        next = now + 2_000_000;
    } else {
        next = now + 2_000_000;
    }
    if CORE.lock().refs > 0 { arm(next.max(now + 100_000)); }
}

/// Sleep until the counter reaches `target` (a reference must be held):
/// EBUSY after `timeout_ns`, EINTR on a signal.
pub fn wait(target: u32, timeout_ns: u64) -> Result<(u32, u64), DriverError> {
    let deadline = sched::monotonic_ns().saturating_add(timeout_ns);
    WAITERS.fetch_add(1, Ordering::AcqRel);
    let r = loop {
        let (c, ts) = now();
        if passed(c, target) { break Ok((c, ts)); }
        if sched::monotonic_ns() >= deadline { break Err(DriverError::Errno(EBUSY)); }
        if sched::has_deliverable_signal() { break Err(DriverError::Errno(EINTR)); }
        sched::block_on_poll_prepare_masked(deadline, TAG);
        let (c2, _) = now();
        if passed(c2, target) || sched::monotonic_ns() >= deadline || sched::has_deliverable_signal() {
            sched::block_on_poll_cancel();
            continue;
        }
        sched::block_on_poll_commit();
    };
    WAITERS.fetch_sub(1, Ordering::AcqRel);
    r
}

/// Queue a DRM_EVENT_VBLANK for `open` at `target` (the caller's reference is
/// kept for it). ENOMEM when the open has 16 queued or the slots are gone.
pub fn queue_event(open: u32, user_data: u64, target: u32) -> Result<(), DriverError> {
    let cookie = ext_event_new_vbl(open, DRM_CRTC_ID, user_data).ok_or(DriverError::Errno(ENOMEM))?;
    {
        let mut c = CORE.lock();
        match c.ev.iter_mut().find(|e| e.is_none()) {
            Some(e) => *e = Some(VEv { cookie, open, target }),
            None => { drop(c); ext_event_cancel(cookie); return Err(DriverError::Errno(ENOMEM)); }
        }
    }
    // Already reached: deliver now.
    let (seq, ts) = now();
    deliver(seq, ts);
    Ok(())
}

/// A closing open: drop its queued events and their references.
pub fn release_open(open: u32) {
    let mut n = 0;
    {
        let mut c = CORE.lock();
        for e in c.ev.iter_mut() {
            if matches!(*e, Some(v) if v.open == open) { *e = None; n += 1; }
        }
    }
    for _ in 0..n { put(); }
}

/// The `vblank:` line of `/proc/drm/fence_stats`.
pub fn stats_text(s: &mut alloc::string::String) {
    use ::core::fmt::Write;
    let (refs, irq, frozen, queued, off) = {
        let c = CORE.lock();
        (c.refs, c.irq_driven, c.frozen, c.ev.iter().filter(|e| e.is_some()).count(), c.off)
    };
    let _ = writeln!(s, "vblank: refs {} irq {} frozen {} queued {} off {} irq_handled {} polled {} synth {} timer {} events {} wakes {}",
        refs, irq as u8, frozen as u8, queued, off, N_IRQ.load(Ordering::Relaxed), N_POLLED.load(Ordering::Relaxed),
        N_SYNTH.load(Ordering::Relaxed), N_TIMER.load(Ordering::Relaxed), N_EVENTS.load(Ordering::Relaxed), N_WAKES.load(Ordering::Relaxed));
}
