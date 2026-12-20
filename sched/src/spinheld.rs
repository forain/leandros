//! Held `spin::Mutex` accounting (lane pools, 2026-10-19).
//!
//! `might_sleep()` used to see only the locks that announce themselves: a
//! `KSpinLock` (`atomic_depth`), a `TrackedMutex` (lockwatch), the AS busy
//! flag. A plain `spin::Mutex` held across a park was invisible, so a sleep
//! with one held went unreported until it deadlocked something. The vendored
//! `spin` crate (vendor/spin, LEANDROS-PATCH.md) now calls [`hook`] on every
//! `SpinMutex` acquire and guard drop, and this module keeps a per-CPU count:
//!
//! * `irqctx::sleep_forbidden_reason` reports it (`might_sleep` logs the
//!   call site once);
//! * `preempt_check` defers a tick preemption while it is non-zero (a holder
//!   switched out by the tick would leave every other task on this CPU that
//!   wants the lock spinning out its whole slice);
//! * `yield_now` — every voluntary switch — logs a switch made with one held
//!   (once per reason) and carries the count with the task across the switch,
//!   so the CPU the task leaves is not left looking atomic and the CPU it
//!   resumes on balances the eventual drop.
//!
//! An IRQ handler's acquire/release pairs are balanced inside the handler,
//! so the count is exact per CPU for everything that does not sleep.

use core::sync::atomic::{AtomicU32, AtomicUsize, Ordering};
use crate::MAX_CPUS;

static HELD: [crate::Pad<AtomicU32>; MAX_CPUS] = [const { crate::Pad(AtomicU32::new(0)) }; MAX_CPUS];
/// Voluntary switches made while a `spin::Mutex` was held (all reasons).
static SWITCH_VIOLATIONS: AtomicU32 = AtomicU32::new(0);

#[inline(always)]
fn cpu() -> usize { (unsafe { crate::cpu_id() }).min(MAX_CPUS - 1) }

/// Count an acquire without an exclusive pair (aarch64 kernels are built without LSE: `fetch_add` is an
/// LL/SC loop). A plain load and store is enough: only this CPU writes the cell, the kernel runs with IRQs
/// masked outside `irq_window`, and an interrupt handler leaves the count as it found it.
#[cfg(not(target_arch = "x86_64"))]
#[inline(always)]
fn add(c: &AtomicU32, n: u32) { c.store(c.load(Ordering::Relaxed).wrapping_add(n), Ordering::Relaxed); }

/// The accounting step of the hook, callable from outside (kmod `kapi_spin_held`).
pub fn account(acquired: bool) {
    let c = &HELD[cpu()];
    if acquired {
        // x86_64: one `add [mem], 1` without LOCK: the line is this CPU's own and an interrupt cannot
        // split a single instruction (a `lock inc` was ~20 cycles on each of ~10 acquires per stat).
        #[cfg(target_arch = "x86_64")]
        unsafe { core::arch::asm!("add dword ptr [{p}], 1", p = in(reg) c.0.as_ptr(), options(nostack)); }
        #[cfg(not(target_arch = "x86_64"))]
        add(c, 1);
    } else {
        // A guard taken before the hook was installed drops after it: the
        // count must saturate at zero rather than wrap.
        let v = c.load(Ordering::Relaxed);
        if v & MUTEX != 0 { c.store(v - 1, Ordering::Relaxed); }
    }
}

/// `HELD` packs two counts so that `yield_now` carries both with one load: held `spin::Mutex`es in the low
/// half, `spin::RwLock` guards and running `spin::Once` initialisers in the high half. The second one only
/// answers the allocator slow path ([`rw_held`]): some holders legitimately sleep (memfs `io`, a served
/// mount's direct calls), so it must not make `might_sleep` complain.
const MUTEX: u32 = 0xffff;
const RW_ONE: u32 = 0x1_0000;
fn account_rw(acquired: bool) {
    let c = &HELD[cpu()];
    if acquired {
        #[cfg(target_arch = "x86_64")]
        unsafe { core::arch::asm!("add dword ptr [{p}], 0x10000", p = in(reg) c.0.as_ptr(), options(nostack)); }
        #[cfg(not(target_arch = "x86_64"))]
        add(c, RW_ONE);
    } else {
        let v = c.load(Ordering::Relaxed);
        if v >= RW_ONE { c.store(v - RW_ONE, Ordering::Relaxed); }
    }
}

/// `spin::RwLock` guards and `spin::Once` initialisers open on this CPU (locks of built-in code only: a
/// loadable module has its own copy of the hook, which is not set).
pub fn rw_held() -> u32 { HELD[cpu()].load(Ordering::Relaxed) >> 16 }

/// Install the hook. Called once, early in boot (before any task runs).
pub fn init() {
    spin::held::set_hook(account);
    spin::held::set_rw_hook(account_rw);
    // x86_64: a spinner with IRQs masked cannot take the shootdown IPI; ack from the relax loop.
    #[cfg(target_arch = "x86_64")]
    spin::held::set_relax_hook(mm::paging::tlb_ack_relax);
    // Self-check, one boot line: the count must read 1 under a held lock and
    // return to where it was after the drop.
    static PROBE: spin::Mutex<()> = spin::Mutex::new(());
    let before = held();
    let inside = { let _g = PROBE.lock(); held() };
    let after = held();
    crate::irqctx::raw_log(if inside == before + 1 && after == before {
        "[KSYNC] spin::Mutex held-count accounting on\n"
    } else {
        "[KSYNC] spin::Mutex held-count accounting BROKEN (self-check failed)\n"
    });
}

/// Plain `spin::Mutex`es held on this CPU right now.
#[inline]
pub fn held() -> u32 { HELD[cpu()].load(Ordering::Relaxed) & MUTEX }

/// Sum of the per-CPU counts (`/proc/lockstat` `spin_held` line). Holds are
/// short, so a quiet system reads near zero; a count that only grows is a
/// leaked acquire (an unbalanced forget/force_unlock), which leaves its CPU
/// looking atomic to `might_sleep` for good.
pub fn held_total() -> u32 { HELD.iter().map(|c| c.load(Ordering::Relaxed) & MUTEX).sum() }

/// Voluntary switches made with a `spin::Mutex` held, since boot.
pub fn switch_violations() -> u32 { SWITCH_VIOLATIONS.load(Ordering::Relaxed) }

const REASONS: usize = 32;
static REPORTED: [AtomicUsize; REASONS] = [const { AtomicUsize::new(0) }; REASONS];

/// Called by `yield_now` before switching away: takes this CPU's count (the
/// task carries it on its own stack) and reports the switch once per reason.
#[inline]
pub(crate) fn switch_out(reason: &str) -> u32 {
    let c = &HELD[cpu()];
    if c.load(Ordering::Relaxed) == 0 { return 0; }
    let n = c.swap(0, Ordering::Relaxed);
    if n & MUTEX == 0 { return n; }
    SWITCH_VIOLATIONS.fetch_add(1, Ordering::Relaxed);
    let key = reason.as_ptr() as usize;
    for s in REPORTED.iter() {
        let v = s.load(Ordering::Relaxed);
        if v == key { return n; }
        if v == 0 && s.compare_exchange(0, key, Ordering::Relaxed, Ordering::Relaxed).is_ok() {
            crate::irqctx::raw_log("[KSYNC] task switched out holding ");
            crate::irqctx::raw_dec((n & MUTEX) as u64);
            crate::irqctx::raw_log(" spin::Mutex (yield reason: ");
            crate::irqctx::raw_log(reason);
            crate::irqctx::raw_log(", pid ");
            crate::irqctx::raw_dec(crate::current_pid() as u64);
            crate::irqctx::raw_log(")\n");
            return n;
        }
    }
    n
}

/// Called by `yield_now` once the task runs again (possibly on another CPU).
#[inline]
pub(crate) fn switch_in(n: u32) {
    if n != 0 { HELD[cpu()].fetch_add(n, Ordering::Relaxed); }
}
