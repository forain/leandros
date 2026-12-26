//! LeandrOS patch: held-spinlock accounting hook.
//!
//! Every `SpinMutex` acquire (`lock`, successful `try_lock`) and guard drop
//! calls the hook installed with [`set_hook`] (`true` = acquired, `false` =
//! released). The kernel's scheduler keeps a per-CPU count from it, so
//! `might_sleep()` and the voluntary-switch path can see a plain
//! `spin::Mutex` held across a sleep, and preemption can be deferred while
//! one is held. Without a hook (host builds, early boot) it costs one
//! relaxed load. See LEANDROS-PATCH.md.

use core::sync::atomic::{AtomicUsize, Ordering};

static HOOK: AtomicUsize = AtomicUsize::new(0);

/// Install the accounting hook (once, at boot).
pub fn set_hook(hook: fn(bool)) {
    HOOK.store(hook as usize, Ordering::Release);
}

#[inline(always)]
fn call(acquired: bool) {
    let h = HOOK.load(Ordering::Relaxed);
    if h != 0 {
        let f: fn(bool) = unsafe { core::mem::transmute(h) };
        f(acquired);
    }
}

#[inline(always)]
pub(crate) fn acquired() { call(true) }

#[inline(always)]
pub(crate) fn released() { call(false) }

static RW_HOOK: AtomicUsize = AtomicUsize::new(0);

/// `hook(true)` on every `RwLock` guard made and `Once` initialiser entered, `hook(false)` when it ends.
pub fn set_rw_hook(hook: fn(bool)) {
    RW_HOOK.store(hook as usize, Ordering::Release);
}

#[inline(always)]
pub(crate) fn rw(acquired: bool) {
    let h = RW_HOOK.load(Ordering::Relaxed);
    if h != 0 {
        let f: fn(bool) = unsafe { core::mem::transmute(h) };
        f(acquired);
    }
}

static PARK: AtomicUsize = AtomicUsize::new(0);

/// Install the kexec park hook (called from `RelaxStrategy::relax`).
pub fn set_park_hook(f: fn()) {
    PARK.store(f as usize, Ordering::Release);
}

static RELAX: AtomicUsize = AtomicUsize::new(0);

/// Install a hook run on every relax of a spinning waiter (x86_64 TLB
/// shootdown ack: a CPU spinning with IRQs masked can never take the IPI).
pub fn set_relax_hook(f: fn()) {
    RELAX.store(f as usize, Ordering::Release);
}

/// One relaxed load; calls the park hook if set. Lets a CPU spinning on a
/// lock whose holder already parked reach a park point.
#[inline]
pub fn park_poll() {
    let h = PARK.load(Ordering::Relaxed);
    if h != 0 {
        let f: fn() = unsafe { core::mem::transmute(h) };
        f();
    }
    let r = RELAX.load(Ordering::Relaxed);
    if r != 0 {
        let f: fn() = unsafe { core::mem::transmute(r) };
        f();
    }
}

type LdHook = fn(u8, usize, Option<&'static LockKey>, Option<&'static core::panic::Location<'static>>);
static LD_HOOK: AtomicUsize = AtomicUsize::new(0);

/// Lockdep event: a blocking acquire about to spin (before the CAS).
pub const LD_ENTER: u8 = 0;
/// Lockdep event: a successful try-lock.
pub const LD_TRY: u8 = 1;
/// Lockdep event: a release.
pub const LD_EXIT: u8 = 2;
/// Lockdep event: [`LD_ENTER`] with another lock of the same key held, in an order that the place explains.
pub const LD_NESTED: u8 = 3;

/// What all locks of one kind have in common for the lock checker: a static per kind, given at the acquires (`lock_keyed`), so
/// that nothing is stored in the lock. Without a key every lock is a kind of its own, by its address. The name is for reports.
/// The checker keeps the address of the static, so it must not be in a module that can be unloaded. (It is not: a module has
/// its own copy of this crate, whose lockdep hook nobody sets.)
pub struct LockKey(pub &'static str);

/// Install the lockdep-lite hook (`sched::lockdep`, only with `lockdep=1|strict`):
/// `(event, address of the lock word, its key, call site)`. One relaxed load when unset.
pub fn set_lockdep_hook(f: LdHook) {
    LD_HOOK.store(f as usize, Ordering::Release);
}

#[inline(always)]
pub(crate) fn ld(ev: u8, addr: usize, key: Option<&'static LockKey>, loc: Option<&'static core::panic::Location<'static>>) {
    let h = LD_HOOK.load(Ordering::Relaxed);
    if h != 0 { ld_call(h, ev, addr, key, loc); }
}

/// Out of line: with the checker off, a lock site holds only the load and a branch.
#[cold]
#[inline(never)]
fn ld_call(h: usize, ev: u8, addr: usize, key: Option<&'static LockKey>, loc: Option<&'static core::panic::Location<'static>>) {
    // SAFETY: only `set_lockdep_hook` stores a value other than 0 here, and it stores an `LdHook`.
    let f: LdHook = unsafe { core::mem::transmute(h) };
    f(ev, addr, key, loc);
}
