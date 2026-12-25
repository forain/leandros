//! kapi exports for GPU modules that need more than i915 does (NVIDIA/OpenRM as a module, lane nvkapi):
//! work queues, task info, IRQ-context queries, sleeping helpers, address-space facts, the console/scanout
//! hold, `/proc/nvrm_state`, the late-start and kexec-unload hooks, and a few DRM statistics.
//!
//! Owner rules, in one place. Every `owner` argument is normalised through `gate::owner` (the running
//! generation, never the module-claimed id).
//! - Work queues: handle = queue address, recorded as `RegKind::WORKQ`. queue/flush/destroy answer -1 unless
//!   the caller owns the record. Failed init and unload destroy what is left (`registry::release_all`).
//! - Console/scanout hold: a single holder at a time (-16 for a second owner), only the holder may release (-1);
//!   `RegKind::FBHOLD` hands the hold back on teardown.
//! - `kapi_nvrm_state_*`: only the module named `nvidia` (-1 otherwise), like `kapi_pi5_pins`.
//! - Late-start: one hook per owner; kexec-unload: a single slot. Both are `RegKind::GPUHOOK`, cleared on teardown.
//! - `kapi_atomic_free` refuses a pointer the atomic pool does not own.
//! - Everything else is read-only (task info, IRQ context, address-space facts, stats) and has no owner.
use super::*;
use crate::kmod::gate::{self, Class};
use crate::kmod::registry;
use sched::workqueue::WorkQueue;

const NV_MODULE: &str = "nvidia";

// ── work queues ──────────────────────────────────────────────────────────────

/// Create a private work queue with its own worker thread. Handle (never 0), 0 on failure. Task context.
/// The queue structure is leaked on purpose (like hrtimers): a stale handle then only fails the owner check.
#[no_mangle]
pub extern "C" fn kapi_wq_create(owner: KmodId, name: *const u8, len: usize) -> usize {
    let owner = gate::owner(owner);
    if gate::get(owner).is_none() { return 0; }
    let nm = core::str::from_utf8(unsafe { bytes(name, len.min(15)) }).unwrap_or("kmodwq");
    let nm: &'static str = Box::leak(String::from(nm).into_boxed_str());
    let Some(q) = WorkQueue::new(nm) else { return 0 };
    let h = Arc::into_raw(q) as usize;
    registry::note_registration(owner, RegKind::WORKQ, h as u64);
    h
}

fn wq_of(owner: KmodId, wq: usize) -> Option<&'static WorkQueue> {
    if wq == 0 || !registry::owns(owner, RegKind::WORKQ, wq as u64) { return None; }
    Some(unsafe { &*(wq as *const WorkQueue) })
}

fn queue_on(q: &WorkQueue, owner: KmodId, f: extern "C" fn(usize), ctx: usize) -> i32 {
    let Some(g) = gate::get(owner) else { return -19 };
    if q.queue_fn(move || { g.call(Class::Lower, || f(ctx)); }) { 0 } else { -32 }
}

/// Queue `f(ctx)` on `wq`. 0, -1 not the owner's queue, -22 null `f`, -19 module gone, -32 queue shutting down.
#[no_mangle]
pub extern "C" fn kapi_wq_queue(owner: KmodId, wq: usize, f: Option<extern "C" fn(usize)>, ctx: usize) -> i32 {
    let Some(f) = f else { return -22 };
    let owner = gate::owner(owner);
    match wq_of(owner, wq) { Some(q) => queue_on(q, owner, f, ctx), None => -1 }
}

/// Wait until everything queued before this call ran. 0, -1 not the owner's queue. Task context.
#[no_mangle]
pub extern "C" fn kapi_wq_flush(owner: KmodId, wq: usize) -> i32 {
    let owner = gate::owner(owner);
    match wq_of(owner, wq) { Some(q) => { q.flush(); 0 } None => -1 }
}

/// Run what is queued, stop the worker and drop the record. 0, -1 not the owner's queue. Task context.
#[no_mangle]
pub extern "C" fn kapi_wq_destroy(owner: KmodId, wq: usize) -> i32 {
    let owner = gate::owner(owner);
    let Some(q) = wq_of(owner, wq) else { return -1 };
    registry::drop_registration(owner, RegKind::WORKQ, wq as u64);
    q.destroy();
    0
}

/// Queue on the system work queue (`kworker`). 0, -22 null `f`, -19 module gone or no system queue, -32 refused.
#[no_mangle]
pub extern "C" fn kapi_wq_queue_system(owner: KmodId, f: Option<extern "C" fn(usize)>, ctx: usize) -> i32 {
    let Some(f) = f else { return -22 };
    let owner = gate::owner(owner);
    match sched::workqueue::system() { Some(q) => queue_on(q, owner, f, ctx), None => -19 }
}

/// Flush the system work queue. 0, -19 when it does not exist yet.
#[no_mangle]
pub extern "C" fn kapi_wq_flush_system(owner: KmodId) -> i32 {
    let _ = gate::owner(owner);
    match sched::workqueue::system() { Some(q) => { q.flush(); 0 } None => -19 }
}

/// Failed init / unload: run out and stop a queue (the record is dropped by the caller).
pub fn wq_release(handle: u64) { unsafe { (*(handle as usize as *const WorkQueue)).destroy() } }

// ── sleeping, CPU and clock ──────────────────────────────────────────────────

#[no_mangle]
pub extern "C" fn kapi_sleep_ns(ns: u64) { sched::kthread::sleep_ns(ns) }
#[no_mangle]
pub extern "C" fn kapi_cond_resched() { sched::kthread::cond_resched() }
#[no_mangle]
pub extern "C" fn kapi_active_cpu_count() -> u32 { sched::active_cpu_count() as u32 }
/// TSC rate in kHz (x86_64; 0 elsewhere or before the timer calibrated). Read-only, no owner.
#[no_mangle]
pub extern "C" fn kapi_tsc_khz() -> u64 {
    #[cfg(target_arch = "x86_64")]
    { extern "C" { fn arch_tsc_khz() -> u64; } unsafe { arch_tsc_khz() } }
    #[cfg(not(target_arch = "x86_64"))]
    { 0 }
}
/// Mask (`masked` != 0) or unmask the MSI vector `key` (a `kapi_irq_request_msi` return) the caller holds.
/// 1 done, 0 the function has no per-vector mask, -1 `owner` holds no such vector. Any context.
#[no_mangle]
pub extern "C" fn kapi_msi_set_masked(owner: KmodId, key: u64, masked: u32) -> i32 {
    let owner = gate::owner(owner);
    match crate::kmod::lower::msi_set_masked(owner, key, masked != 0) { Some(true) => 1, Some(false) => 0, None => -1 }
}
/// Wall clock, ns since the Unix epoch.
#[no_mangle]
pub extern "C" fn kapi_realtime_ns() -> u64 { sched::realtime_ns() }

// ── task info (read-only, about the calling task) ────────────────────────────

#[no_mangle]
pub extern "C" fn kapi_current_tgid() -> u32 { sched::current_tgid() as u32 }
#[no_mangle]
pub extern "C" fn kapi_current_euid() -> u32 { sched::current_euid() as u32 }
/// A SIGKILL is pending on the caller's process, or the process is ending.
#[no_mangle]
pub extern "C" fn kapi_fatal_signal_pending() -> bool { sched::signal::fatal_signal_pending_fast() }
/// Does the caller hold Linux capability `cap` (host namespace)?
#[no_mangle]
pub extern "C" fn kapi_host_capable(cap: u32) -> bool { sched::caps::host_capable(cap) }
/// Executable path of the calling process into `buf`: bytes written, -22 bad buffer, -2 unknown.
#[no_mangle]
pub extern "C" fn kapi_exe_path(buf: *mut u8, cap: usize) -> isize {
    if buf.is_null() || cap == 0 { return -22; }
    let s = unsafe { core::slice::from_raw_parts_mut(buf, cap) };
    match sched::exe_path(sched::current_tgid(), s) { Some(n) => n as isize, None => -2 }
}

// ── kills ───────────────────────────────────────────────────────────────────

/// The current task holds something others wait for: a group kill reaps it after the matching end. Task context.
#[no_mangle]
pub extern "C" fn kapi_must_finish_begin() { sched::ksync::must_finish_begin() }
#[no_mangle]
pub extern "C" fn kapi_must_finish_end() { sched::ksync::must_finish_end() }

// ── IRQ context (read-only) ──────────────────────────────────────────────────

#[no_mangle]
pub extern "C" fn kapi_in_irq() -> bool { sched::irqctx::in_irq() }
#[no_mangle]
pub extern "C" fn kapi_atomic_depth() -> u32 { sched::irqctx::atomic_depth() }
/// Why sleeping is forbidden here, as text into `buf`: bytes written, 0 = sleeping is allowed, -22 bad buffer.
#[no_mangle]
pub extern "C" fn kapi_sleep_forbidden_reason(buf: *mut u8, cap: usize) -> isize {
    if buf.is_null() || cap == 0 { return -22; }
    match sched::irqctx::sleep_forbidden_reason() {
        None => 0,
        Some(r) => {
            let n = r.len().min(cap);
            unsafe { core::ptr::copy_nonoverlapping(r.as_ptr(), buf, n); }
            n as isize
        }
    }
}

// ── address space and memory facts (read-only, plus the atomic pool) ─────────

#[no_mangle]
pub extern "C" fn kapi_phys_end() -> u64 { mm::buddy::phys_end() as u64 }
/// Give back up to `want` clean, unmapped page-cache pages below the physical address `limit`; returns how many. Task
/// context, no spin lock held.
#[no_mangle]
pub extern "C" fn kapi_page_reclaim_below(want: usize, limit: u64) -> usize { mm::pagecache::reclaim_below(want, limit as usize) }
/// Buddy orders at or above this are refused by `kapi_page_alloc`.
#[no_mangle]
pub extern "C" fn kapi_max_order() -> u32 { mm::buddy::MAX_ORDER as u32 }
#[no_mangle]
pub extern "C" fn kapi_kva_in_window(va: usize) -> bool { mm::kva::in_window(va) }
/// `mm::kva::stats()` triple into `out[0..3]`.
#[no_mangle]
pub extern "C" fn kapi_kva_stats(out: *mut u64) {
    if out.is_null() { return; }
    let (a, b, c) = mm::kva::stats();
    unsafe { *out = a as u64; *out.add(1) = b as u64; *out.add(2) = c as u64; }
}
/// Small allocation that is safe in IRQ context. Null when the pool is exhausted or the request is too big.
#[no_mangle]
pub extern "C" fn kapi_atomic_alloc(size: usize, align: usize) -> *mut u8 {
    mm::atomic_pool::alloc(size, align).unwrap_or(core::ptr::null_mut())
}
/// Free a `kapi_atomic_alloc` block. False (and nothing freed) for a pointer the pool does not own.
#[no_mangle]
pub extern "C" fn kapi_atomic_free(p: *mut u8) -> bool {
    if p.is_null() || !mm::atomic_pool::owns(p) { return false; }
    mm::atomic_pool::free(p);
    true
}

// ── console / scanout hold ───────────────────────────────────────────────────

/// The module's GPU bring-up thread starts (`on`) or has finished: while it runs `rmmod` answers EAGAIN, as Linux
/// refuses to unload a module that is still in use. 0, -19 no live module.
#[no_mangle]
pub extern "C" fn kapi_nv_bringup(owner: KmodId, on: bool) -> i32 {
    // The bring-up thread may report from a context whose owner id is not the module's: `off` clears whatever owner set it.
    static BRINGUP_OWNER: spin::Mutex<u16> = spin::Mutex::new(0);
    let mut cur = BRINGUP_OWNER.lock();
    if on {
        let owner = gate::owner(owner);
        if gate::get(owner).is_none() { return -19; }
        if *cur != 0 { registry::drop_registration(KmodId(*cur), RegKind::BRINGUP, 1); }
        *cur = owner.0;
        registry::note_registration(owner, RegKind::BRINGUP, 1);
    } else if *cur != 0 {
        registry::drop_registration(KmodId(*cur), RegKind::BRINGUP, 1);
        *cur = 0;
    }
    0
}

static HOLD_OWNER: spin::Mutex<u16> = spin::Mutex::new(0);
static SCANOUT_OWNER: spin::Mutex<u16> = spin::Mutex::new(0);
const HOLD_H: u64 = 1;
const SCANOUT_H: u64 = 2;

/// Start/stop the GPU driver's hold on the console surface. On: 0, -16 another module holds it, -19 no live module.
/// Off: the number of deferred flushes (>= 0), -1 when the caller is not the holder.
#[no_mangle]
pub extern "C" fn kapi_fb_hw_hold(owner: KmodId, on: bool) -> i32 {
    let owner = gate::owner(owner);
    let mut h = HOLD_OWNER.lock();
    if on {
        if gate::get(owner).is_none() { return -19; }
        if *h != 0 && *h != owner.0 { return -16; }
        let fresh = *h == 0;
        *h = owner.0;
        drop(h);
        if fresh { registry::note_registration(owner, RegKind::FBHOLD, HOLD_H); drivers::framebuffer::hw_hold(true); }
        0
    } else {
        if *h == 0 { return 0; }
        if *h != owner.0 { return -1; }
        *h = 0;
        drop(h);
        registry::drop_registration(owner, RegKind::FBHOLD, HOLD_H);
        drivers::framebuffer::hw_hold(false).min(i32::MAX as u32) as i32
    }
}

#[no_mangle]
pub extern "C" fn kapi_fb_hw_held() -> bool { drivers::framebuffer::hw_held() }

/// Take the DRM scanout (the console steps aside). 0, -16 another module holds it, -19 no live module.
#[no_mangle]
pub extern "C" fn kapi_fb_scanout_claim(owner: KmodId, open_id: u32) -> i32 {
    let owner = gate::owner(owner);
    if gate::get(owner).is_none() { return -19; }
    let mut h = SCANOUT_OWNER.lock();
    if *h != 0 && *h != owner.0 { return -16; }
    let fresh = *h == 0;
    *h = owner.0;
    drop(h);
    if fresh { registry::note_registration(owner, RegKind::FBHOLD, SCANOUT_H); }
    drivers::framebuffer::drm_scanout_claim(open_id);
    0
}

/// Give the scanout back (console restored when `open_id` was the scanning-out open, 0 = unconditionally). 0, -1 not the holder.
#[no_mangle]
pub extern "C" fn kapi_fb_scanout_release(owner: KmodId, open_id: u32) -> i32 {
    let owner = gate::owner(owner);
    let mut h = SCANOUT_OWNER.lock();
    if *h == 0 { return 0; }
    if *h != owner.0 { return -1; }
    if open_id == 0 { *h = 0; }
    drop(h);
    drivers::framebuffer::drm_scanout_release(open_id);
    if open_id == 0 { registry::drop_registration(owner, RegKind::FBHOLD, SCANOUT_H); }
    0
}

/// Teardown: hand back whichever hold the failed/unloading owner still has.
pub fn fbhold_release(owner: KmodId, handle: u64) {
    if handle == HOLD_H {
        let mut h = HOLD_OWNER.lock();
        if *h == owner.0 { *h = 0; drop(h); drivers::framebuffer::hw_hold(false); }
    } else {
        let mut h = SCANOUT_OWNER.lock();
        if *h == owner.0 { *h = 0; drop(h); drivers::framebuffer::drm_scanout_release(0); }
    }
}

// ── /proc/nvrm_state ─────────────────────────────────────────────────────────

fn is_nvidia(owner: KmodId) -> bool {
    let name = registry::name_of(gate::owner(owner));
    crate::kmod::name_str(&name) == NV_MODULE
}

/// Set `/proc/nvrm_state` (0 absent, 1 probing, 2 ready, 3 failed). 0, -1 for any module but `nvidia`, -22 bad value.
#[no_mangle]
pub extern "C" fn kapi_nvrm_state_set(owner: KmodId, v: u32) -> i32 {
    if !is_nvidia(owner) { return -1; }
    if v > 3 { return -22; }
    sched::nvrm_state::set(v as u8);
    0
}

/// PROBING -> `to` only if still probing. Same answers as `kapi_nvrm_state_set`.
#[no_mangle]
pub extern "C" fn kapi_nvrm_state_finish_probing(owner: KmodId, to: u32) -> i32 {
    if !is_nvidia(owner) { return -1; }
    if to > 3 { return -22; }
    sched::nvrm_state::finish_probing(to as u8);
    0
}

// ── boot and kexec hooks ─────────────────────────────────────────────────────

/// Run `f` once after userspace init has its pid (at once when that already happened). One hook per owner:
/// 0, -22 null, -19 no live module, -16 already registered.
#[no_mangle]
pub extern "C" fn kapi_late_start_register(owner: KmodId, f: Option<extern "C" fn()>) -> i32 {
    let Some(f) = f else { return -22 };
    let owner = gate::owner(owner);
    let Some(g) = gate::get(owner) else { return -19 };
    let r = drivers::gpu_hooks::register_late_start_owned(owner.0, Box::new(move || { g.call(Class::Lower, || f()); }));
    if r == 0 { registry::note_registration(owner, RegKind::GPUHOOK, 1); }
    r
}

/// The kexec-unload hook. `f(buf, cap, bdf)` writes newline separated `[KEXEC]` lines into `buf`, returns the byte
/// count (< 0 = none) and may set `*bdf` (bus<<16|dev<<8|func) to a function devreset must reset; it is preset to
/// `u32::MAX` (none). Single slot: 0, -22 null, -19 no live module, -16 taken.
#[no_mangle]
pub extern "C" fn kapi_gpu_kexec_register(owner: KmodId, f: Option<extern "C" fn(*mut u8, usize, *mut u32) -> i32>) -> i32 {
    let Some(f) = f else { return -22 };
    let owner = gate::owner(owner);
    let Some(g) = gate::get(owner) else { return -19 };
    let r = drivers::gpu_hooks::register_kexec_owned(owner.0, Box::new(move || {
        let mut buf = alloc::vec![0u8; 4096];
        let mut bdf = u32::MAX;
        let n = g.call(Class::Lower, || f(buf.as_mut_ptr(), buf.len(), &mut bdf)).unwrap_or(-1);
        let lines = if n > 0 {
            core::str::from_utf8(&buf[..(n as usize).min(buf.len())]).unwrap_or("").split('\n')
                .filter(|l| !l.is_empty()).map(String::from).collect()
        } else { alloc::vec::Vec::new() };
        let force_reset = if bdf == u32::MAX { None } else { Some(((bdf >> 16) as u8, (bdf >> 8) as u8, bdf as u8)) };
        drivers::gpu_hooks::KexecOut { lines, force_reset }
    }));
    if r == 0 { registry::note_registration(owner, RegKind::GPUHOOK, 2); }
    r
}

/// Teardown: both hooks of `owner` go.
pub fn gpuhook_release(owner: KmodId) { drivers::gpu_hooks::unregister_owner(owner.0) }

static RSDP: AtomicU64 = AtomicU64::new(0);
/// Boot hook: remember the ACPI RSDP physical address.
pub fn set_rsdp_phys(p: u64) { RSDP.store(p, Ordering::Relaxed) }
/// ACPI RSDP physical address as the bootloader handed it over (0 = none / not recorded).
#[no_mangle]
pub extern "C" fn kapi_rsdp_phys() -> u64 { RSDP.load(Ordering::Relaxed) }
/// Write the persisted kernel log out now.
#[no_mangle]
pub extern "C" fn kapi_klog_flush() { crate::klog::flush_now() }

// ── DRM statistics and ids (no ownership: counters / fresh ids) ──────────────

#[no_mangle]
pub extern "C" fn kapi_alloc_bo_obj() -> u32 { drivers::drm_device_interface::alloc_bo_obj() }
/// `fence_wait_stats_take()` into `out[0..5]`: waits, total ns, max ns, slept, GPU irq hints.
#[no_mangle]
pub extern "C" fn kapi_fence_wait_stats_take(out: *mut u64) {
    if out.is_null() { return; }
    let (a, b, c, d, e) = drivers::drm_device_interface::fence_wait_stats_take();
    unsafe { *out = a; *out.add(1) = b; *out.add(2) = c; *out.add(3) = d; *out.add(4) = e; }
}
/// `ext_frame_stats_take()` into `out`, at most `n` of its 10 u64 fields in declaration order. Returns the count written.
#[no_mangle]
pub extern "C" fn kapi_ext_frame_stats_take(out: *mut u64, n: usize) -> usize {
    if out.is_null() { return 0; }
    let s = drivers::drm_device_interface::ext_frame_stats_take();
    let v = [s.events, s.q2d_ns, s.q2d_max_ns, s.d2c_n, s.d2c_ns, s.d2c_max_ns, s.d2c_idle, s.gap_max_ns, s.active_ns, s.active_n];
    let k = n.min(v.len());
    for (i, x) in v.iter().take(k).enumerate() { unsafe { *out.add(i) = *x; } }
    k
}
#[no_mangle]
pub extern "C" fn kapi_sync_file_pending() -> usize { drivers::sync_file::pending_count() }
