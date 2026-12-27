//! Generic DRM vblank core (Linux `drm_vblank.c`), one instance per CRTC (0 = A, 1 = B, 2 = C).
//! Every entry point takes the CRTC index; the refcount, interrupt enable, timer and
//! queued events are per CRTC. CRTC 0 sources its counter from `KmsFlip::frame`, an
//! extra CRTC from its `KmsPipe::frame` hook.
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

use crate::drm_device_interface::{ext_event_cancel, ext_event_complete_typed, ext_event_new_vbl, nap_end, vblank_now, wait_interrupted, DRM_EVENT_CRTC_SEQUENCE, DRM_EVENT_VBLANK};
use crate::DriverError;

const EBUSY: i32 = 16;
const EINTR: i32 = 4;
const ENOMEM: i32 = 12;
/// A WAIT_VBLANK sleeps at most this long (Linux: 3 s, then EBUSY).
pub const WAIT_NS: u64 = 3_000_000_000;
const FRAME_NS: u64 = crate::drm_device_interface::SYNTH_VBLANK_NS;
const MAXEV: usize = 64;
/// CRTCs: A, B, C.
pub const NCRTC: usize = 3;

#[derive(Clone, Copy)]
struct VEv { cookie: u32, open: u32, target: u32, ev_type: u32 }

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

const CORE0: KSpinLock<Core> = KSpinLock::new(Core {
    refs: 0, irq_driven: false, frozen: false, hw_last: 0, last_ts: 0, last_handle_ns: 0, off: 0, ev: [None; MAXEV],
});
static CORE: [KSpinLock<Core>; NCRTC] = [CORE0, CORE0, CORE0];
static TIMER: [AtomicPtr<sched::hrtimer::HrTimer>; NCRTC] = [const { AtomicPtr::new(::core::ptr::null_mut()) }; NCRTC];
static WAITERS: [AtomicU32; NCRTC] = [const { AtomicU32::new(0) }; NCRTC];

static N_IRQ: [AtomicU64; NCRTC] = [const { AtomicU64::new(0) }; NCRTC];
static N_POLLED: [AtomicU64; NCRTC] = [const { AtomicU64::new(0) }; NCRTC];
static N_SYNTH: [AtomicU64; NCRTC] = [const { AtomicU64::new(0) }; NCRTC];
static N_TIMER: [AtomicU64; NCRTC] = [const { AtomicU64::new(0) }; NCRTC];
static N_EVENTS: [AtomicU64; NCRTC] = [const { AtomicU64::new(0) }; NCRTC];
static N_WAKES: [AtomicU64; NCRTC] = [const { AtomicU64::new(0) }; NCRTC];

const VBL_ID: u32 = 0x2000_0000;
const fn tag(c: usize) -> u64 { sched::poll_tag(sched::poll_class::DRM, VBL_ID + c as u32) }
const fn key(c: usize) -> u64 { sched::poll_key(sched::poll_class::DRM, VBL_ID + c as u32) }

/// `target` has been reached by `cur` (the 32-bit counter wraps: half the
/// range is "past").
pub fn passed(cur: u32, target: u32) -> bool { cur.wrapping_sub(target) < 0x8000_0000 }

/// The raw counter of CRTC `c`: CRTC 0 the backend's (else the 60 Hz software
/// one), an extra CRTC its pipe's `frame` hook (else the software one).
pub fn src_now(c: usize) -> (u32, u64) {
    if c > 0 {
        if let Some(fr) = crate::gpu_kms::pipe_x(c).and_then(|p| p.frame) { return fr(); }
    }
    vblank_now()
}

fn src_enable(c: usize, on: bool) -> bool {
    let f = if c == 0 { crate::gpu_kms::flip().and_then(|f| f.vblank_enable) } else { crate::gpu_kms::pipe_x(c).and_then(|p| p.vblank_enable) };
    f.map_or(false, |f| f(on))
}

/// The counter (hardware + synthesized frames) and the time of the latest vblank.
pub fn now(c: usize) -> (u32, u64) {
    let (hw, ts) = src_now(c);
    let off = CORE[c].lock().off;
    (hw.wrapping_add(off), ts)
}

fn timer(c: usize) -> Option<&'static sched::hrtimer::HrTimer> {
    unsafe { TIMER[c].load(Ordering::Acquire).as_ref() }
}

/// Create the timer (allocates: task context).
fn ensure_timer(c: usize) {
    if !TIMER[c].load(Ordering::Acquire).is_null() { return; }
    let t = alloc::boxed::Box::into_raw(sched::hrtimer::HrTimer::new(fire, c, sched::hrtimer::TimerMode::Irq));
    if TIMER[c].compare_exchange(::core::ptr::null_mut(), t, Ordering::AcqRel, Ordering::Acquire).is_err() {
        drop(unsafe { alloc::boxed::Box::from_raw(t) });
    }
}

fn arm(c: usize, at: u64) { if let Some(t) = timer(c) { let _ = t.start_at(at, 0); } }

/// Take a vblank reference on CRTC `c` (task context: it may allocate the timer).
pub fn get(c: usize) -> Result<(), DriverError> {
    ensure_timer(c);
    let mut k = CORE[c].lock();
    k.refs += 1;
    if k.refs == 1 {
        k.irq_driven = src_enable(c, true);
        let (hw, ts) = src_now(c);
        let t = sched::monotonic_ns();
        k.hw_last = hw;
        k.last_ts = ts;
        k.last_handle_ns = t;
        k.frozen = false;
        let at = if k.irq_driven { t + FRAME_NS * 3 / 2 } else { (t / FRAME_NS + 1) * FRAME_NS + 100_000 };
        arm(c, at);
    }
    Ok(())
}

/// Drop a vblank reference; the last one turns the interrupt and timer off.
/// Any context.
pub fn put(c: usize) {
    let mut k = CORE[c].lock();
    if k.refs == 0 { return; }
    k.refs -= 1;
    if k.refs == 0 {
        let _ = src_enable(c, false);
        k.irq_driven = false;
        if let Some(t) = timer(c) { t.cancel(); }
    }
}

/// Current reference count of CRTC `c` (diagnostics, tests).
pub fn refs(c: usize) -> u32 { CORE[c].lock().refs }

fn wake(c: usize) {
    if WAITERS[c].load(Ordering::Relaxed) == 0 { return; }
    N_WAKES[c].fetch_add(1, Ordering::Relaxed);
    if !sched::try_wake_poll_key(key(c)) { sched::request_poll_wake_key(key(c)); }
}

/// Complete the queued events that `seq` reaches and wake the sleepers.
fn deliver(c: usize, seq: u32, ts: u64) {
    let mut due = [(0u32, 0u32); MAXEV];
    let mut n = 0;
    {
        let mut k = CORE[c].lock();
        for e in k.ev.iter_mut() {
            if let Some(v) = *e {
                if passed(seq, v.target) { due[n] = (v.cookie, v.ev_type); n += 1; *e = None; }
            }
        }
    }
    for &(cookie, ev_type) in &due[..n] {
        // The reference first: a program that has read its event finds it dropped. The event is out of `ev`, so nobody else drops it.
        N_EVENTS[c].fetch_add(1, Ordering::Relaxed);
        put(c);
        ext_event_complete_typed(cookie, ev_type, seq, ts);
    }
    wake(c);
}

/// `drm_crtc_handle_vblank`: the pipe's vblank happened; `seq` is the hardware
/// counter, `ts` the monotonic time of the vblank start. Any context.
pub fn vblank_handle(crtc: u32, seq: u32, ts: u64) {
    let c = crtc as usize;
    if c >= NCRTC { return; }
    N_IRQ[c].fetch_add(1, Ordering::Relaxed);
    handle_inner(c, seq, ts);
}

fn handle_inner(c: usize, seq: u32, ts: u64) {
    let t = sched::monotonic_ns();
    let total = {
        let mut k = CORE[c].lock();
        if seq != k.hw_last { k.frozen = false; }
        k.hw_last = seq;
        k.last_ts = ts;
        k.last_handle_ns = t;
        seq.wrapping_add(k.off)
    };
    deliver(c, total, ts);
}

extern "C" fn fire(ctx: usize) {
    let c = ctx.min(NCRTC - 1);
    N_TIMER[c].fetch_add(1, Ordering::Relaxed);
    let now = sched::monotonic_ns();
    let (refs, irq, frozen, hw_last, last_ts, last_h) = {
        let k = CORE[c].lock();
        (k.refs, k.irq_driven, k.frozen, k.hw_last, k.last_ts, k.last_handle_ns)
    };
    if refs == 0 { return; }
    let (hw, ts) = src_now(c);
    let next;
    if !irq {
        if hw != hw_last {
            N_POLLED[c].fetch_add(1, Ordering::Relaxed);
            handle_inner(c, hw, ts);
        }
        next = (now / FRAME_NS + 1) * FRAME_NS + 100_000;
    } else if now.saturating_sub(last_h) < FRAME_NS * 3 / 2 {
        next = last_h + FRAME_NS * 3 / 2 + 1_000;
    } else if hw != hw_last {
        if N_POLLED[c].fetch_add(1, Ordering::Relaxed) == 0 {
            crate::pci::serial_debug("[drm_vblank] interrupt silent: polling the frame counter\n");
        }
        handle_inner(c, hw, ts);
        next = now + 2_000_000;
    } else if frozen || now.saturating_sub(last_ts) >= FRAME_NS * 3 {
        // The counter does not move: count from the clock.
        let n = (now.saturating_sub(last_ts) / FRAME_NS) as u32;
        if n > 0 {
            let (total, t2) = {
                let mut k = CORE[c].lock();
                k.frozen = true;
                k.off = k.off.wrapping_add(n);
                k.last_ts = k.last_ts.saturating_add(n as u64 * FRAME_NS);
                k.last_handle_ns = now;
                (k.hw_last.wrapping_add(k.off), k.last_ts)
            };
            N_SYNTH[c].fetch_add(n as u64, Ordering::Relaxed);
            deliver(c, total, t2);
        }
        next = now + 2_000_000;
    } else {
        next = now + 2_000_000;
    }
    if CORE[c].lock().refs > 0 { arm(c, next.max(now + 100_000)); }
}

/// Sleep until CRTC `c`'s counter reaches `target` (a reference must be held):
/// EBUSY after `timeout_ns`, EINTR on a signal.
pub fn wait(c: usize, target: u32, timeout_ns: u64) -> Result<(u32, u64), DriverError> {
    let deadline = sched::monotonic_ns().saturating_add(timeout_ns);
    let _stay = sched::ksync::must_finish(); // counted while it waits; a kill, stop or freeze ends the wait
    WAITERS[c].fetch_add(1, Ordering::AcqRel);
    let r = loop {
        let (cur, ts) = now(c);
        if passed(cur, target) { break Ok((cur, ts)); }
        if sched::monotonic_ns() >= deadline { break Err(DriverError::Errno(EBUSY)); }
        if wait_interrupted() { break Err(DriverError::Errno(EINTR)); }
        sched::block_on_poll_prepare_masked(nap_end(deadline), tag(c));
        let (c2, _) = now(c);
        if passed(c2, target) || sched::monotonic_ns() >= deadline || wait_interrupted() {
            sched::block_on_poll_cancel();
            continue;
        }
        sched::block_on_poll_commit();
    };
    WAITERS[c].fetch_sub(1, Ordering::AcqRel);
    r
}

/// Queue a DRM_EVENT_VBLANK for `open` on CRTC `c` at `target` (the caller's
/// reference is kept for it). ENOMEM when the open has 16 queued or the slots are gone.
pub fn queue_event(c: usize, open: u32, user_data: u64, target: u32) -> Result<(), DriverError> {
    queue_typed(c, open, user_data, target, DRM_EVENT_VBLANK)
}

/// As `queue_event`, for a DRM_EVENT_CRTC_SEQUENCE (CRTC_QUEUE_SEQUENCE).
pub fn queue_seq_event(c: usize, open: u32, user_data: u64, target: u32) -> Result<(), DriverError> {
    queue_typed(c, open, user_data, target, DRM_EVENT_CRTC_SEQUENCE)
}

fn queue_typed(c: usize, open: u32, user_data: u64, target: u32, ev_type: u32) -> Result<(), DriverError> {
    let cookie = ext_event_new_vbl(open, c as u32 + 1, user_data).ok_or(DriverError::Errno(ENOMEM))?;
    {
        let mut k = CORE[c].lock();
        match k.ev.iter_mut().find(|e| e.is_none()) {
            Some(e) => *e = Some(VEv { cookie, open, target, ev_type }),
            None => { drop(k); ext_event_cancel(cookie); return Err(DriverError::Errno(ENOMEM)); }
        }
    }
    // Already reached: deliver now.
    let (seq, ts) = now(c);
    deliver(c, seq, ts);
    Ok(())
}

/// A closing open: drop its queued events and their references.
pub fn release_open(open: u32) {
    for c in 0..NCRTC {
        let mut n = 0;
        {
            let mut k = CORE[c].lock();
            for e in k.ev.iter_mut() {
                if matches!(*e, Some(v) if v.open == open) { *e = None; n += 1; }
            }
        }
        for _ in 0..n { put(c); }
    }
}

/// The `vblank:` line of `/proc/drm/fence_stats` (CRTC 0), then `vblank1:` / `vblank2:`
/// for each registered extra CRTC.
pub fn stats_text(s: &mut alloc::string::String) {
    use ::core::fmt::Write;
    for c in 0..NCRTC {
        if c > 0 && crate::gpu_kms::pipe_x(c).is_none() { continue; }
        let (refs, irq, frozen, queued, off) = {
            let k = CORE[c].lock();
            (k.refs, k.irq_driven, k.frozen, k.ev.iter().filter(|e| e.is_some()).count(), k.off)
        };
        let name = if c == 0 { "vblank" } else if c == 1 { "vblank1" } else { "vblank2" };
        let _ = writeln!(s, "{}: refs {} irq {} frozen {} queued {} off {} irq_handled {} polled {} synth {} timer {} events {} wakes {}",
            name, refs, irq as u8, frozen as u8, queued, off, N_IRQ[c].load(Ordering::Relaxed), N_POLLED[c].load(Ordering::Relaxed),
            N_SYNTH[c].load(Ordering::Relaxed), N_TIMER[c].load(Ordering::Relaxed), N_EVENTS[c].load(Ordering::Relaxed), N_WAKES[c].load(Ordering::Relaxed));
    }
}
