//! Sleeping synchronisation for kernel code: mutex, rwlock, counting
//! semaphore, wait queue, completion, plus an IRQ-safe spinlock.
//!
//! All sleeping primitives park the task in the scheduler (`KWAIT_CHANNEL`,
//! woken by pid) instead of spinning. Context rules (see `irqctx` for the
//! detection mechanism):
//!
//! | operation | task | task, atomic¹ | hard IRQ | boot² |
//! |---|---|---|---|---|
//! | `KSpinLock::lock`, `RawSpinLock::lock_irqsave` | yes | yes (nests) | yes | yes |
//! | `KMutex::lock`, `KRwLock::read/write`, `KSemaphore::down*`, `KWaitQueue::wait_event*`, `KCompletion::wait*` | **sleeps** | logged once, spins | logged once, spins | spins |
//! | `try_lock`, `try_read`, `try_write`, `try_down`, `KCompletion::done` | yes | yes | yes | yes |
//! | `KMutex` unlock, `KRwLock` unlock | yes | yes | yes³ | yes |
//! | `KSemaphore::up`, `KWaitQueue::wake_one/wake_all`, `KCompletion::complete*` | yes | yes | **yes** | yes |
//!
//! ¹ holding a `KSpinLock`, a lockwatch-tracked lock, or preemption disabled.
//! ² `kernel_main` / `init_task_main`, before `sched::run`: there is no task
//!   to park, so waiting spins (opening IRQ windows when IRQs are masked).
//! ³ only after a successful `try_*` in that same IRQ handler.
//!
//! Wakers never take a lock that is held across a park: a waker takes the
//! primitive's own spinlock (IRQ-off, a few instructions), drops it, then
//! wakes the chosen pid through `kwake`, which only *try*-locks `RUN_QUEUE`
//! and defers to the next tick when that lock is contended. So every wake is
//! safe from interrupt context and never deadlocks.
//!
//! Hand-off semantics: `KSemaphore::up`, `KMutex` unlock and `KRwLock`
//! unlock transfer ownership directly to the first queued waiter (FIFO), so a
//! waiter that is woken owns what it waited for; no thundering herd, no
//! barging past sleepers. Exception: `KRawMutex::reclaim_handoff` (IoMutex
//! adaptive spinning) may take a grant back from a sleeper that has not run
//! yet, at most `MAX_RECLAIMS` times per waiter; the forced anti-starvation
//! hand-off is never reclaimable. A waiter that times out at the same instant it
//! is granted keeps the grant (reports success).
//!
//! Waits are uninterruptible: a signal makes the parked task runnable, the
//! wait loop sees nothing granted and parks again.
//!
//! Held-lock accounting (lane loginhang, 2026-10-10): every task's count of
//! sleeping locks it holds or is queued for (`KMutex`/`KRawMutex`, so
//! `F2FS_MOUNTS` and the USB disk locks, and `KRwLock`) is kept in
//! [`klocks_held`]. A task with a non-zero count is executing kernel code that
//! other tasks depend on — it owns a lock, or its `WaitNode` is linked into a
//! lock's queue from its kernel stack — and must not be reaped in place:
//! `exit_group`'s group kill defers such a sibling until it has left the
//! kernel. Before this, a thread parked in the USB poll loop with the
//! filesystem lock held was reaped off-CPU when its process exited (the
//! greeter at login), the lock stayed owned by a dead pid, and every later
//! filesystem access — logins, exec, the klog flush — slept forever.
//!
//! The node of a semaphore or wait-queue waiter lives on its kernel stack as
//! well: such a task is spared the same way until its wait is over
//! ([`pinned`]). The kill wakes it once, which ends a killable wait.

use core::cell::UnsafeCell;
use core::ops::{Deref, DerefMut};
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
use crate::irqctx;
use crate::task::Pid;
use spin::held::LockKey;

extern "C" {
    fn arch_interrupt_save() -> usize;
    fn arch_interrupt_restore(flags: usize);
}

/// IRQ-state cookie returned by [`irq_save`].
pub type IrqFlags = usize;

/// Per-CPU `irq_save` nesting depth. The outermost save records the hardware
/// IRQ state in `IRQ_SAVED`; only the depth reaching zero restores it, so the
/// restore order of several sections (non-nested pairs, e.g. an `IoMutex`
/// path interleaving a spinlock section) can never turn IRQs back on while
/// another section on the CPU is still active. Only the owning CPU touches
/// its slots, with IRQs masked (same shape as the run-queue depth in `cpuq`).
/// One cache line per CPU holds the save depth, the saved IRQ state and the
/// run-queue lock count (`cpuq`), so an irq_save + RQ lock touches one line.
pub(crate) struct IrqCpu { pub(crate) depth: AtomicU32, pub(crate) rq_held: AtomicU32, pub(crate) saved: AtomicUsize }
pub(crate) static IRQ_CPU: [crate::Pad<IrqCpu>; crate::MAX_CPUS] = [const { crate::Pad(IrqCpu { depth: AtomicU32::new(0), rq_held: AtomicU32::new(0), saved: AtomicUsize::new(0) }) }; crate::MAX_CPUS];

const _: () = assert!(crate::MAX_CPUS.is_power_of_two());
#[inline(always)]
pub(crate) fn me() -> usize { (unsafe { crate::cpu_id() }) & (crate::MAX_CPUS - 1) }

/// Mask interrupts on this CPU and return the previous state (the cookie is
/// kept for API compatibility; restore is by depth).
#[inline(always)]
#[track_caller]
pub fn irq_save() -> IrqFlags { irq_save_cpu().0 }

/// [`irq_save`] that also returns the CPU id (read once, after the mask, so it
/// cannot be stale); pass it to [`irq_restore_cpu`]. The depth slots are only
/// touched by their own CPU with IRQs masked, so plain load+store suffice.
#[inline(always)]
#[track_caller]
pub fn irq_save_cpu() -> (IrqFlags, usize) {
    let f = unsafe { arch_interrupt_save() };
    let cpu = me();
    let d = &IRQ_CPU[cpu].0.depth;
    let n = d.load(Ordering::Relaxed);
    d.store(n.wrapping_add(1), Ordering::Relaxed);
    if n == 0 {
        IRQ_CPU[cpu].0.saved.store(f, Ordering::Relaxed);
        if crate::lockdep::on() { crate::lockdep::note_save(f, core::panic::Location::caller()); }
    }
    (f, cpu)
}

/// Leave one `irq_save` section; the outermost one restores the IRQ state.
/// A restore with no section open (unpaired) falls back to the cookie and is
/// reported once.
#[inline(always)]
#[track_caller]
pub fn irq_restore(f: IrqFlags) { irq_restore_cpu(f, me()) }

#[inline(always)]
#[track_caller]
pub fn irq_restore_cpu(f: IrqFlags, cpu: usize) {
    let d = &IRQ_CPU[cpu].0.depth;
    let n = d.load(Ordering::Relaxed);
    if n == 0 {
        irq_unbalanced(core::panic::Location::caller());
        unsafe { arch_interrupt_restore(f) }
        return;
    }
    if n == 1 {
        // Read the saved state BEFORE the depth reaches 0: an NMI/FIQ handler
        // taking an irq_save section in between would overwrite it.
        let s = IRQ_CPU[cpu].0.saved.load(Ordering::Relaxed);
        d.store(0, Ordering::Relaxed);
        if crate::lockdep::on() { crate::lockdep::note_restore(s, core::panic::Location::caller()); }
        unsafe { arch_interrupt_restore(s) }
    } else {
        d.store(n - 1, Ordering::Relaxed);
    }
}

#[cold]
#[inline(never)]
fn irq_unbalanced(loc: &'static core::panic::Location<'static>) {
    static WARNED: AtomicUsize = AtomicUsize::new(0);
    if WARNED.swap(1, Ordering::Relaxed) == 0 {
        crate::irqctx::raw_log("[KSYNC] irq_restore with no irq_save open at ");
        crate::irqctx::raw_log(loc.file());
        crate::irqctx::raw_log(":");
        crate::irqctx::raw_dec(loc.line() as u64);
        crate::irqctx::raw_log("\n");
    }
}

/// The calling CPU's `irq_save` depth.
#[inline(always)]
pub fn irq_save_depth() -> u32 { IRQ_CPU[me()].0.depth.load(Ordering::Relaxed) }

/// Report (once per call site) and clear a leaked nonzero depth; used where
/// the CPU hands over to another task.
#[cold]
#[inline(never)]
pub(crate) fn irq_depth_leak(site: &'static str) {
    let cpu = me();
    let d = &IRQ_CPU[cpu].0.depth;
    let n = d.load(Ordering::Relaxed);
    if n == 0 { return; }
    static SITES: [AtomicUsize; 4] = [const { AtomicUsize::new(0) }; 4];
    let key = site.as_ptr() as usize;
    for s in SITES.iter() {
        let v = s.load(Ordering::Relaxed);
        if v == key { break; }
        if v == 0 && s.compare_exchange(0, key, Ordering::Relaxed, Ordering::Relaxed).is_ok() {
            crate::irqctx::raw_log("[KSYNC] irq_save depth leaked across ");
            crate::irqctx::raw_log(site);
            crate::irqctx::raw_log(" (depth ");
            crate::irqctx::raw_dec(n as u64);
            crate::irqctx::raw_log("), reset\n");
            break;
        }
    }
    d.store(0, Ordering::Relaxed);
}

/// Leave one `irq_save` section WITHOUT restoring the IRQ state: the caller
/// is about to park and keeps IRQs masked until it resumes (possibly on
/// another CPU, where this CPU's depth means nothing); it then calls
/// [`irq_reattach`] with the cookie.
#[inline(always)]
#[track_caller]
pub fn irq_detach(f: IrqFlags) -> IrqFlags {
    let cpu = me();
    let d = &IRQ_CPU[cpu].0.depth;
    let n = d.load(Ordering::Relaxed);
    if n == 0 { return f; }
    if n > 1 { irq_detach_nested(n); }
    // Saved state is read before the depth reaches 0 (NMI/FIQ race).
    let s = IRQ_CPU[cpu].0.saved.load(Ordering::Relaxed);
    d.store(n - 1, Ordering::Relaxed);
    if n == 1 {
        if crate::lockdep::on() { crate::lockdep::note_restore(s, core::panic::Location::caller()); }
        return s;
    }
    f
}

#[cold]
#[inline(never)]
fn irq_detach_nested(n: u32) {
    static WARNED: AtomicUsize = AtomicUsize::new(0);
    if WARNED.swap(1, Ordering::Relaxed) == 0 {
        crate::irqctx::raw_log("[KSYNC] irq_detach with nested irq_save depth ");
        crate::irqctx::raw_dec(n as u64);
        crate::irqctx::raw_log(" (park with an outer section open)\n");
    }
}

/// Put back the IRQ state from [`irq_detach`] after the park.
#[inline(always)]
pub fn irq_reattach(f: IrqFlags) { unsafe { arch_interrupt_restore(f) } }

// ── RawSpinLock / KSpinLock ──────────────────────────────────────────────────

/// A bare IRQ-safe spinlock. `lock_irqsave` masks IRQs, raises this CPU's
/// atomic depth (so a sleep attempted inside is detected), and spins
/// answering TLB-shootdown requests (IRQs are masked, so the IPI cannot be
/// taken). Not recursive. `#[repr(C)]` and 4 bytes, so a C shim can embed it.
#[repr(C)]
pub struct RawSpinLock {
    locked: AtomicU32,
}

impl RawSpinLock {
    pub const fn new() -> Self { Self { locked: AtomicU32::new(0) } }

    /// Acquire with IRQs masked. Returns the IRQ state to pass to
    /// [`Self::unlock_irqrestore`].
    #[inline]
    #[track_caller]
    pub fn lock_irqsave(&self) -> IrqFlags {
        let f = irq_save();
        irqctx::atomic_inc();
        if crate::lockdep::on() { crate::lockdep::acquire_irqsafe(self as *const _ as usize, true); }
        self.lock_raw();
        f
    }

    /// [`Self::lock_irqsave`] of a lock that is one of many of a kind.
    #[inline]
    #[track_caller]
    pub fn lock_irqsave_keyed(&self, key: &'static LockKey) -> IrqFlags {
        let f = irq_save();
        irqctx::atomic_inc();
        if crate::lockdep::on() { crate::lockdep::acquire_irqsafe_keyed(self as *const _ as usize, key, true); }
        self.lock_raw();
        f
    }

    /// Release and restore the IRQ state from [`Self::lock_irqsave`].
    #[inline]
    pub fn unlock_irqrestore(&self, f: IrqFlags) {
        self.unlock_raw();
        if crate::lockdep::on() { crate::lockdep::release(self as *const _ as usize); }
        irqctx::atomic_dec();
        irq_restore(f);
    }

    /// Drop the lock (and its lockdep/atomic accounting) but keep IRQs masked
    /// for a park sequence. Returns the cookie for [`irq_reattach`].
    #[inline]
    #[track_caller]
    pub fn unlock_for_park(&self, f: IrqFlags) -> IrqFlags {
        self.unlock_raw();
        if crate::lockdep::on() { crate::lockdep::release(self as *const _ as usize); }
        irqctx::atomic_dec();
        irq_detach(f)
    }

    /// Try to acquire (IRQs masked on success; on failure the IRQ state is
    /// unchanged).
    #[inline]
    #[track_caller]
    pub fn try_lock_irqsave(&self) -> Option<IrqFlags> { self.try_lock_irqsave_as(None) }

    /// [`Self::try_lock_irqsave`] of a lock that is one of many of a kind.
    #[inline]
    #[track_caller]
    pub fn try_lock_irqsave_keyed(&self, key: &'static LockKey) -> Option<IrqFlags> { self.try_lock_irqsave_as(Some(key)) }

    #[inline(always)]
    #[track_caller]
    fn try_lock_irqsave_as(&self, key: Option<&'static LockKey>) -> Option<IrqFlags> {
        let f = irq_save();
        if self.locked.compare_exchange(0, 1, Ordering::Acquire, Ordering::Relaxed).is_ok() {
            irqctx::atomic_inc();
            if crate::lockdep::on() {
                match key {
                    Some(k) => crate::lockdep::acquire_irqsafe_keyed(self as *const _ as usize, k, false),
                    None => crate::lockdep::acquire_irqsafe(self as *const _ as usize, false),
                }
            }
            Some(f)
        } else {
            irq_restore(f);
            None
        }
    }

    #[inline]
    fn lock_raw(&self) {
        loop {
            if self.locked.compare_exchange_weak(0, 1, Ordering::Acquire, Ordering::Relaxed).is_ok() {
                return;
            }
            while self.locked.load(Ordering::Relaxed) != 0 {
                mm::paging::tlb_service_pending();
                core::hint::spin_loop();
            }
        }
    }

    #[inline]
    fn unlock_raw(&self) { self.locked.store(0, Ordering::Release); }

    pub fn is_locked(&self) -> bool { self.locked.load(Ordering::Relaxed) != 0 }
}

/// A data-carrying IRQ-safe spinlock: usable from IRQ handlers and task
/// context alike; the guard keeps IRQs masked. Never sleep while holding it
/// (detected: see `irqctx`).
pub struct KSpinLock<T> {
    raw: RawSpinLock,
    data: UnsafeCell<T>,
}
unsafe impl<T: Send> Sync for KSpinLock<T> {}
unsafe impl<T: Send> Send for KSpinLock<T> {}

pub struct KSpinGuard<'a, T> {
    lock: &'a KSpinLock<T>,
    flags: IrqFlags,
}

impl<T> KSpinLock<T> {
    pub const fn new(v: T) -> Self { Self { raw: RawSpinLock::new(), data: UnsafeCell::new(v) } }
    #[inline]
    #[track_caller]
    pub fn lock(&self) -> KSpinGuard<'_, T> {
        let flags = self.raw.lock_irqsave();
        KSpinGuard { lock: self, flags }
    }
    #[inline]
    #[track_caller]
    pub fn try_lock(&self) -> Option<KSpinGuard<'_, T>> {
        self.raw.try_lock_irqsave().map(|flags| KSpinGuard { lock: self, flags })
    }
    #[inline]
    pub fn is_locked(&self) -> bool { self.raw.is_locked() }
}
impl<'a, T> Deref for KSpinGuard<'a, T> {
    type Target = T;
    fn deref(&self) -> &T { unsafe { &*self.lock.data.get() } }
}
impl<'a, T> DerefMut for KSpinGuard<'a, T> {
    fn deref_mut(&mut self) -> &mut T { unsafe { &mut *self.lock.data.get() } }
}
impl<'a, T> Drop for KSpinGuard<'a, T> {
    fn drop(&mut self) { self.lock.raw.unlock_irqrestore(self.flags); }
}

// ── held-lock accounting (lane loginhang) ─────────────────────────────────

/// The task a sleeping lock is counted for (`slot::SchedSlot::klocks`): its slot + 1 in the low half, the slot's generation above.
/// 0 = no task (boot, idle). Not the pid: a non-leader exec changes it, and an index made of it is shared by unrelated tasks,
/// so that one that sleeps for long inside a lock kept another from being reaped, stopped or taken over.
type Holder = u32;

/// The running task as a [`Holder`]. IRQs masked, or the task could be on another CPU by the second load.
#[inline]
fn holder_irqoff() -> Holder {
    match crate::current_slot_idx_irqoff() {
        Some(i) => (crate::slot::SCHED[i].gen.load(Ordering::Relaxed) << 16) | (i as u32 + 1),
        None => 0,
    }
}

#[inline]
fn klock_inc(h: Holder) {
    if h != 0 { crate::slot::SCHED[(h & 0xffff) as usize - 1].klocks.fetch_add(1, Ordering::Relaxed); }
}

/// The holder may be gone (it ended with the lock held): the slot's next task keeps its own count.
#[inline]
fn klock_dec(h: Holder) {
    if h == 0 { return; }
    let s = &crate::slot::SCHED[(h & 0xffff) as usize - 1];
    if s.gen.load(Ordering::Relaxed) as u16 != (h >> 16) as u16 { return; }
    let _ = s.klocks.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |v| v.checked_sub(1));
}

/// Sleeping locks `t` holds or is queued for (see the module comment). Non
/// zero means the task is inside kernel code that must run to completion
/// before the task can be reaped.
#[inline]
pub(crate) fn klocks_held(t: &crate::task::Task) -> u32 {
    if t.slot == crate::slot::NO_SLOT { return 0; }
    crate::slot::SCHED[t.slot as usize].klocks.load(Ordering::Relaxed)
}

/// [`klocks_held`] of the running task.
pub fn current_klocks() -> u32 {
    crate::with_current_slot(|s| s.klocks.load(Ordering::Relaxed)).unwrap_or(0)
}

/// [`current_klocks`] without the sections of [`must_finish_alone_begin`]: what other tasks may be waiting for.
pub(crate) fn current_klocks_awaited() -> u32 {
    crate::with_current_slot(|s| s.klocks.load(Ordering::Relaxed).saturating_sub(s.klocks_alone.load(Ordering::Relaxed))).unwrap_or(0)
}

/// Must `t` leave the kernel by itself before it is reaped, stopped or frozen?
#[inline]
pub(crate) fn pinned(t: &crate::task::Task) -> bool {
    klocks_held(t) != 0 || wait_node_linked(t)
}

/// May a semaphore or a wait queue name a node on `t`'s kernel stack?
#[inline]
pub(crate) fn wait_node_linked(t: &crate::task::Task) -> bool {
    t.slot != crate::slot::NO_SLOT && crate::slot::SCHED[t.slot as usize].wait_node.load(Ordering::Relaxed)
}

/// While this lives, the current task may have a node in the list of a semaphore or a wait queue ([`pinned`]). Not counted
/// in `klocks`: that counts what others wait for, and the hung-task report shows it.
/// Made and dropped with IRQs masked.
struct NodeOnStack(Option<usize>);

impl NodeOnStack {
    fn new() -> Self {
        let i = crate::current_slot_idx_irqoff();
        if let Some(i) = i { crate::slot::SCHED[i].wait_node.store(true, Ordering::Relaxed); }
        NodeOnStack(i)
    }
}

impl Drop for NodeOnStack {
    fn drop(&mut self) {
        if let Some(i) = self.0 { crate::slot::SCHED[i].wait_node.store(false, Ordering::Relaxed); }
    }
}

/// The current task enters kernel code that others wait on and that must
/// run to completion (an f2fs miss read other requests share, lane nostall):
/// counted like a held sleeping lock, so a group kill defers the reap.
/// Pair with `must_finish_end`.
pub fn must_finish_begin() {
    let f = irq_save();
    klock_inc(holder_irqoff());
    irq_restore(f);
}

/// End of a `must_finish_begin` section.
pub fn must_finish_end() {
    let f = irq_save();
    klock_dec(holder_irqoff());
    irq_restore(f);
}

/// [`must_finish_begin`] for a section that only keeps a reference of the task's own (a file in use by one call): a kill waits
/// for it, but no other task does, so a shortage of memory inside it is judged as that of a program (`oom::for_kernel`). Pair
/// with [`must_finish_alone_end`].
pub fn must_finish_alone_begin() {
    let f = irq_save();
    let h = holder_irqoff();
    klock_inc(h);
    if h != 0 { crate::slot::SCHED[(h & 0xffff) as usize - 1].klocks_alone.fetch_add(1, Ordering::Relaxed); }
    irq_restore(f);
}

/// End of a [`must_finish_alone_begin`] section.
pub fn must_finish_alone_end() {
    let f = irq_save();
    let h = holder_irqoff();
    if h != 0 {
        let _ = crate::slot::SCHED[(h & 0xffff) as usize - 1].klocks_alone.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |v| v.checked_sub(1));
    }
    klock_dec(h);
    irq_restore(f);
}

/// A `must_finish_begin` section until it is dropped, for state that others wait for or that is undone only by a `Drop`
/// further on: without it the thread of a killed process that sleeps in between is removed where it is, and no `Drop` runs.
/// Declare it before those guards, so that it goes last. A wait inside must end by itself or look at
/// `signal::fatal_signal_pending` (a pending signal also ends `has_deliverable_signal` waits), else the process cannot be
/// killed. It counts for the task that made it, wherever it is dropped.
#[must_use]
pub struct MustFinish(Holder);
impl MustFinish {
    #[allow(clippy::new_without_default)]
    pub fn new() -> MustFinish {
        let f = irq_save();
        let h = holder_irqoff();
        klock_inc(h);
        irq_restore(f);
        MustFinish(h)
    }
}
pub fn must_finish() -> MustFinish { MustFinish::new() }
impl Drop for MustFinish { fn drop(&mut self) { klock_dec(self.0); } }

// ── waiter list (intrusive, nodes live on the waiters' stacks) ─────────────

const KIND_PLAIN: u8 = 0;
const KIND_READER: u8 = 1;
const KIND_WRITER: u8 = 2;

const CLS_FIFO: u8 = 0;
const CLS_PRIO: u8 = 1;
const CLS_RESUME: u8 = 2;

/// Where [`KRawMutex::lock_class`] queues the caller (lane readfirst: the USB
/// disk lock, reads ahead of queued writes).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum LockClass {
    /// Arrival order, behind everybody already queued.
    Fifo,
    /// Ahead of the queued `Fifo` waiters (behind other `Prio` and `Resume`
    /// waiters). A `Fifo` waiter is overtaken at most `max_bypass` times;
    /// after that later `Prio` waiters queue behind it (no starvation).
    Prio { max_bypass: u16 },
    /// Ahead of every queued `Fifo` waiter, behind queued `Prio`/`Resume`
    /// ones: a holder that let the `Prio` waiters in mid-operation and now
    /// continues (it does not lose its place to later `Fifo` arrivals).
    Resume,
}

/// Per-waiter bound on `reclaim_handoff` taking back its grant.
const MAX_RECLAIMS: u8 = 3;

/// `WaitNode::magic`; a freed kernel stack is cleared (`mm::kstack::free`).
const NODE_MAGIC: u32 = 0x4e4f_4445;

struct WaitNode {
    magic: u32,
    pid: Pid,
    /// The waiter's count, which the lock's owner takes over when it is granted.
    holder: Holder,
    kind: u8,
    /// Queue class (`CLS_*`, [`KRawMutex::lock_class`]); `CLS_FIFO` elsewhere.
    cls: u8,
    /// `CLS_FIFO` nodes: how many classed waiters were queued ahead of it
    /// (the starvation bound of `LockClass::Prio`).
    bypassed: u16,
    /// Times this waiter's grant was taken back by [`KRawMutex::reclaim_handoff`] (bounded by
    /// `MAX_RECLAIMS`, saturated by a forced hand-off): starvation bound for a queued sleeper.
    reclaims: u8,
    /// The waiter spins on `granted` instead of parking (it may not sleep):
    /// the granter must not `kwake` it.
    spin: bool,
    /// `monotonic_ns` when the wait began (hung-task reports).
    t0: u64,
    /// Set by a waker under the list lock: ownership was handed over (locks,
    /// semaphores) or a wake was delivered (wait queues).
    granted: bool,
    linked: bool,
    next: *mut WaitNode,
    prev: *mut WaitNode,
}

impl WaitNode {
    /// IRQs masked (under the list's lock).
    fn new(kind: u8) -> Self {
        Self { magic: NODE_MAGIC, pid: crate::current_pid(), holder: holder_irqoff(), kind, cls: CLS_FIFO, bypassed: 0, reclaims: 0, spin: false,
               t0: crate::monotonic_ns(), granted: false, linked: false,
               next: core::ptr::null_mut(), prev: core::ptr::null_mut() }
    }
}

struct WaitList {
    head: *mut WaitNode,
    tail: *mut WaitNode,
}

impl WaitList {
    const fn new() -> Self { Self { head: core::ptr::null_mut(), tail: core::ptr::null_mut() } }
    fn is_empty(&self) -> bool { self.head.is_null() }
    /// Drop the whole list when `n`, an end of it, is a node no more: its waiter was reaped while it was linked.
    #[inline]
    unsafe fn check(&mut self, n: *mut WaitNode) {
        if !n.is_null() && (*n).magic != NODE_MAGIC {
            crate::killcheck::note_stale_node();
            *self = Self::new();
        }
    }
    unsafe fn push_back(&mut self, n: *mut WaitNode) {
        self.check(self.tail);
        (*n).next = core::ptr::null_mut();
        (*n).prev = self.tail;
        if self.tail.is_null() { self.head = n; } else { (*self.tail).next = n; }
        self.tail = n;
        (*n).linked = true;
    }
    /// Link `n` according to its class (see [`LockClass`]): `CLS_FIFO` at the
    /// tail; `CLS_PRIO` behind every queued `CLS_PRIO`/`CLS_RESUME` node and
    /// every `CLS_FIFO` node already passed `max_bypass` times, ahead of the
    /// other `CLS_FIFO` nodes; `CLS_RESUME` ahead of every `CLS_FIFO` node.
    /// Every `CLS_FIFO` node it lands ahead of counts one more bypass.
    unsafe fn insert_classed(&mut self, n: *mut WaitNode, max_bypass: u16) {
        let cls = (*n).cls;
        if cls == CLS_FIFO { self.push_back(n); return; }
        let mut p = self.head;
        while !p.is_null() {
            if (*p).cls == CLS_FIFO && (cls == CLS_RESUME || (*p).bypassed < max_bypass) { break; }
            p = (*p).next;
        }
        if p.is_null() { self.push_back(n); return; }
        (*n).next = p;
        (*n).prev = (*p).prev;
        if (*p).prev.is_null() { self.head = n; } else { (*(*p).prev).next = n; }
        (*p).prev = n;
        (*n).linked = true;
        while !p.is_null() {
            if (*p).cls == CLS_FIFO { (*p).bypassed = (*p).bypassed.saturating_add(1); }
            p = (*p).next;
        }
    }
    unsafe fn remove(&mut self, n: *mut WaitNode) {
        if !(*n).linked { return; }
        if (*n).prev.is_null() { self.head = (*n).next; } else { (*(*n).prev).next = (*n).next; }
        if (*n).next.is_null() { self.tail = (*n).prev; } else { (*(*n).next).prev = (*n).prev; }
        (*n).next = core::ptr::null_mut();
        (*n).prev = core::ptr::null_mut();
        (*n).linked = false;
    }
    unsafe fn push_front(&mut self, n: *mut WaitNode) {
        (*n).prev = core::ptr::null_mut();
        (*n).next = self.head;
        if self.head.is_null() { self.tail = n; } else { (*self.head).prev = n; }
        self.head = n;
        (*n).linked = true;
    }
    unsafe fn pop_front(&mut self) -> Option<*mut WaitNode> {
        self.check(self.head);
        let n = self.head;
        if n.is_null() { return None; }
        self.remove(n);
        Some(n)
    }
    fn front_kind(&self) -> Option<u8> {
        if self.head.is_null() { None } else { Some(unsafe { (*self.head).kind }) }
    }
}

/// Absolute deadline from a relative timeout (`u64::MAX` = forever).
#[inline]
pub fn deadline_after(timeout_ns: u64) -> u64 {
    if timeout_ns == u64::MAX { u64::MAX } else { crate::monotonic_ns().saturating_add(timeout_ns) }
}

/// One iteration of a non-sleeping wait (IRQ, atomic or boot context).
#[inline]
fn relax() {
    if irqctx::in_interrupt() || irqctx::atomic_depth() != 0 {
        mm::paging::tlb_service_pending();
        // aarch64 kexec park hook, as the spin lock's relax does.
        spin::held::park_poll();
        core::hint::spin_loop();
    } else if crate::irqs_masked() {
        // Let the tick (and on the boot path, device completions) in, but
        // never let it switch tasks: this path runs exactly when the caller
        // may be holding a lock (a tracked one, or with preemption off).
        crate::preempt_disable();
        crate::irq_window();
        crate::preempt_enable_no_resched();
    } else {
        core::hint::spin_loop();
    }
}

/// Park the current task until `node.granted` (read under `lock`) or the
/// deadline. The node must already be linked (or granted). Returns whether it
/// was granted. On timeout the node is unlinked. Caller has IRQs masked.
///
/// `handoff` (a mutex's hand-off slot, else null): cleared once the granted
/// waiter has actually run and taken the ownership, which ends the window in
/// which a spinning arrival may steal the grant (see `KRawMutex::lock_class`).
fn park_until_granted(lock: &RawSpinLock, list: *mut WaitList, node: *mut WaitNode, deadline: u64,
                      handoff: *mut *mut WaitNode) -> bool {
    park_until_granted_or(lock, list, node, deadline, handoff, false)
}

/// [`park_until_granted`]; with `killable` a SIGKILL (or the exit of the thread group) ends the wait like the deadline.
#[inline(always)]
fn park_until_granted_or(lock: &RawSpinLock, list: *mut WaitList, node: *mut WaitNode, deadline: u64,
                         handoff: *mut *mut WaitNode, killable: bool) -> bool {
    loop {
        crate::kwait_prepare(deadline);
        // After the prepare: a kill from here on makes the task runnable again. Takes RUN_QUEUE, so before `lock`.
        let deadline = if killable && crate::signal::fatal_signal_pending() { 0 } else { deadline };
        lock.lock_raw();
        let g = unsafe { (*node).granted };
        if g {
            if !handoff.is_null() && unsafe { *handoff } == node { unsafe { *handoff = core::ptr::null_mut(); } }
            lock.unlock_raw();
            crate::kwait_cancel();
            return true;
        }
        if crate::monotonic_ns() >= deadline {
            unsafe { (*list).remove(node); }
            lock.unlock_raw();
            crate::kwait_cancel();
            return false;
        }
        lock.unlock_raw();
        crate::kwait_commit();
    }
}

/// The short lock inside each sleeping lock and wait queue below. There is one per open file, pipe, buffer and so on. Nobody
/// holds two of them.
static INNER: LockKey = LockKey("ksync inner lock");

// ── KSemaphore ───────────────────────────────────────────────────────────────

/// Counting semaphore. `down*` sleep (task context); `up` is callable from
/// any context, IRQ handlers included, and hands the unit straight to the
/// longest waiter.
pub struct KSemaphore {
    lock: RawSpinLock,
    count: UnsafeCell<i64>,
    waiters: UnsafeCell<WaitList>,
}
unsafe impl Sync for KSemaphore {}
unsafe impl Send for KSemaphore {}

impl KSemaphore {
    pub const fn new(count: i64) -> Self {
        Self { lock: RawSpinLock::new(), count: UnsafeCell::new(count), waiters: UnsafeCell::new(WaitList::new()) }
    }

    /// Take one unit without waiting.
    pub fn try_down(&self) -> bool {
        let f = self.lock.lock_irqsave_keyed(&INNER);
        let c = unsafe { &mut *self.count.get() };
        let ok = *c > 0;
        if ok { *c -= 1; }
        self.lock.unlock_irqrestore(f);
        ok
    }

    /// Take one unit, sleeping as long as needed.
    #[track_caller]
    pub fn down(&self) { let _ = self.down_deadline(u64::MAX); }

    /// Take one unit, sleeping at most `timeout_ns`. Returns false on timeout.
    #[track_caller]
    pub fn down_timeout(&self, timeout_ns: u64) -> bool { self.down_deadline(deadline_after(timeout_ns)) }

    /// Take one unit, sleeping until the absolute `monotonic_ns()` deadline.
    #[track_caller]
    pub fn down_deadline(&self, deadline: u64) -> bool {
        if self.try_down() { return true; }
        if !irqctx::might_sleep() {
            loop {
                if self.try_down() { return true; }
                if crate::monotonic_ns() >= deadline { return false; }
                relax();
            }
        }
        let f = self.lock.lock_irqsave_keyed(&INNER);
        let c = unsafe { &mut *self.count.get() };
        if *c > 0 {
            *c -= 1;
            self.lock.unlock_irqrestore(f);
            return true;
        }
        let on_stack = NodeOnStack::new();
        let mut node = WaitNode::new(KIND_PLAIN);
        let np: *mut WaitNode = &mut node;
        unsafe { (*self.waiters.get()).push_back(np); }
        // Drop the lock but keep IRQs masked until the park sequence is over.
        let pf = self.lock.unlock_for_park(f);
        let ok = park_until_granted(&self.lock, self.waiters.get(), np, deadline, core::ptr::null_mut());
        drop(on_stack);
        irq_reattach(pf);
        ok
    }

    /// Release one unit. Any context.
    pub fn up(&self) {
        let f = self.lock.lock_irqsave_keyed(&INNER);
        let w = unsafe { (*self.waiters.get()).pop_front() };
        let pid = match w {
            Some(n) => unsafe { (*n).granted = true; (*n).pid },
            None => { unsafe { *self.count.get() += 1; } 0 }
        };
        self.lock.unlock_irqrestore(f);
        if pid != 0 { crate::kwake(pid); }
    }

    /// Current count (racy snapshot; negative never, waiters are separate).
    pub fn count(&self) -> i64 {
        let f = self.lock.lock_irqsave_keyed(&INNER);
        let c = unsafe { *self.count.get() };
        self.lock.unlock_irqrestore(f);
        c
    }

    /// True if a task is queued waiting (racy snapshot).
    pub fn has_waiters(&self) -> bool {
        let f = self.lock.lock_irqsave_keyed(&INNER);
        let w = unsafe { !(*self.waiters.get()).is_empty() };
        self.lock.unlock_irqrestore(f);
        w
    }
}

// ── KRawMutex / KMutex ───────────────────────────────────────────────────────

/// A sleeping mutex without data (for C callers and `KMutex<T>`). FIFO
/// hand-off on unlock (`lock_class` can queue ahead, see [`LockClass`]). Not recursive: relocking from the owner is logged
/// once and then deadlocks that task only (as on Linux).
pub struct KRawMutex {
    lock: RawSpinLock,
    /// Owner pid + 1 (boot context owns as pid 0 -> 1); 0 = unlocked.
    owner: UnsafeCell<u32>,
    /// The owner's count, valid while `owner` is set.
    holder: UnsafeCell<Holder>,
    waiters: UnsafeCell<WaitList>,
    /// The sleeper the last `unlock` handed ownership to and that has not run
    /// yet (null once it did). A spinning arrival may take the lock back from
    /// it: the sleeper can be Ready but CPU-less behind the spinner itself.
    handoff: UnsafeCell<*mut WaitNode>,
}
unsafe impl Sync for KRawMutex {}
unsafe impl Send for KRawMutex {}

static RELOCK_WARNED: AtomicBool = AtomicBool::new(false);

impl KRawMutex {
    pub const fn new() -> Self {
        Self { lock: RawSpinLock::new(), owner: UnsafeCell::new(0), holder: UnsafeCell::new(0), waiters: UnsafeCell::new(WaitList::new()),
               handoff: UnsafeCell::new(core::ptr::null_mut()) }
    }

    #[inline]
    fn me() -> u32 { crate::current_pid() + 1 }

    /// The caller owns the mutex from here on. Under `lock`.
    #[inline]
    unsafe fn set_owner_me(&self) {
        let h = holder_irqoff();
        *self.owner.get() = Self::me();
        *self.holder.get() = h;
        klock_inc(h);
    }

    /// Like [`Self::try_lock`] but never waits for the internal spinlock either
    /// (panic path: another CPU may be dead inside it).
    pub fn try_lock_nowait(&self) -> bool {
        let Some(f) = self.lock.try_lock_irqsave_keyed(&INNER) else { return false };
        let ok = unsafe { *self.owner.get() } == 0;
        if ok { unsafe { self.set_owner_me(); } }
        self.lock.unlock_irqrestore(f);
        ok
    }

    #[track_caller]
    pub fn try_lock(&self) -> bool {
        let f = self.lock.lock_irqsave_keyed(&INNER);
        let ok = unsafe { *self.owner.get() } == 0;
        if ok { unsafe { self.set_owner_me(); } }
        self.lock.unlock_irqrestore(f);
        ok
    }

    #[track_caller]
    pub fn lock(&self) { let _ = self.lock_deadline(u64::MAX); }

    /// Owner pid + 1 (0 = free): diagnostics (hung-task reports).
    pub fn owner_raw(&self) -> u32 { unsafe { core::ptr::read_volatile(self.owner.get()) } }

    /// `(waiters, oldest waiter's pid, when it began waiting)` — a snapshot
    /// for hung-task reports. Takes only this mutex's internal spinlock (a few
    /// instructions per waiter), never the mutex itself.
    pub fn waiters_snapshot(&self) -> (usize, Pid, u64) {
        let f = self.lock.lock_irqsave_keyed(&INNER);
        let mut n = 0usize;
        let head = unsafe { (*self.waiters.get()).head };
        let (pid, t0) = if head.is_null() { (0, 0) } else { unsafe { ((*head).pid, (*head).t0) } };
        let mut p = head;
        while !p.is_null() && n < 4096 { n += 1; p = unsafe { (*p).next }; }
        self.lock.unlock_irqrestore(f);
        (n, pid, t0)
    }

    /// Lock, giving up at the absolute deadline. Returns false on timeout.
    #[track_caller]
    pub fn lock_deadline(&self, deadline: u64) -> bool { self.lock_wait(deadline, false) }

    /// Lock, giving up when the caller has been killed (false: not locked; the caller leaves the kernel).
    #[track_caller]
    pub fn lock_killable(&self) -> bool { self.lock_wait(u64::MAX, true) }

    #[track_caller]
    fn lock_wait(&self, deadline: u64, killable: bool) -> bool {
        if self.try_lock() { return true; }
        if self.is_owned_by_me() && !RELOCK_WARNED.swap(true, Ordering::Relaxed) {
            let loc = core::panic::Location::caller();
            irqctx::raw_log("[KSYNC] KMutex relocked by its owner at ");
            irqctx::raw_log(loc.file()); irqctx::raw_log(":"); irqctx::raw_dec(loc.line() as u64);
            irqctx::raw_log("\n");
        }
        if !irqctx::might_sleep() {
            loop {
                if self.try_lock() { return true; }
                if crate::monotonic_ns() >= deadline { return false; }
                relax();
            }
        }
        let f = self.lock.lock_irqsave_keyed(&INNER);
        if unsafe { *self.owner.get() } == 0 {
            unsafe { self.set_owner_me(); }
            self.lock.unlock_irqrestore(f);
            return true;
        }
        let mut node = WaitNode::new(KIND_PLAIN);
        let np: *mut WaitNode = &mut node;
        // Counted from the moment the node is linked: a granted waiter keeps
        // the count as the owner; a timed-out one gives it back below.
        klock_inc(node.holder);
        unsafe { (*self.waiters.get()).push_back(np); }
        let pf = self.lock.unlock_for_park(f);
        let ok = park_until_granted_or(&self.lock, self.waiters.get(), np, deadline, self.handoff.get(), killable);
        if !ok { klock_dec(node.holder); }
        irq_reattach(pf);
        ok
    }

    /// Under `lock`, with no owner any more: hand the mutex to the first waiter, or leave it free if there is none. Returns whom
    /// to `kwake` once `lock` is dropped (0 = nobody). `forced`: the grant may not be taken back (`reclaim_handoff`).
    #[inline(always)]
    unsafe fn grant_head(&self, forced: bool) -> Pid {
        let Some(n) = (*self.waiters.get()).pop_front() else {
            *self.owner.get() = 0;
            *self.handoff.get() = core::ptr::null_mut();
            return 0;
        };
        *self.owner.get() = (*n).pid + 1;
        *self.holder.get() = (*n).holder;
        // Read before `lock` is dropped: a spinning waiter may return (and its node vanish) right after.
        let spin = (*n).spin;
        (*n).granted = true;
        // The anti-starvation hand-off (steal budget spent) must stick.
        if forced { (*n).reclaims = u8::MAX; }
        *self.handoff.get() = if spin { core::ptr::null_mut() } else { n };
        if spin { 0 } else { (*n).pid }
    }

    /// Unlock: hand the mutex to the first waiter, if any.
    ///
    /// # Safety contract (not enforced)
    /// Only the owner may unlock.
    pub fn unlock(&self) {
        let f = self.lock.lock_irqsave_keyed(&INNER);
        // The count belongs to the recorded owner (it may differ from the
        // caller after a non-leader exec exchanged pids).
        let prev = unsafe { *self.owner.get() };
        if prev != 0 { klock_dec(unsafe { *self.holder.get() }); }
        let pid = unsafe { self.grant_head(false) };
        self.lock.unlock_irqrestore(f);
        if pid != 0 { crate::kwake(pid); }
    }

    /// [`Self::unlock`] that, when `allow_steal` and sleepers are queued, frees the mutex WITHOUT
    /// handing it to the head sleeper: a spinning arrival (adaptive spinning, `IoMutex`) may take it
    /// on a running CPU instead of paying a wake + context switch while the lock sits idle. The
    /// queue stays intact; whoever takes the lock next unlocks again and wakes the head. Every
    /// thread counted in `spinners` has preemption off and, if it leaves without the lock, calls
    /// [`Self::pass_on`] after it left the count (`iospin`).
    pub fn unlock_steal(&self, spinners: &core::sync::atomic::AtomicU32, steals: &core::sync::atomic::AtomicU32, max_steals: u32) {
        use core::sync::atomic::Ordering;
        let f = self.lock.lock_irqsave_keyed(&INNER);
        // Decided under the internal spinlock: a spinner that gives up leaves `spinners` first and then
        // takes this spinlock in `pass_on`, so a nonzero count seen here means that its `pass_on` is
        // still to come and finds the lock free (proof: iospin.rs).
        let forced = steals.load(Ordering::Relaxed) >= max_steals;
        let allow_steal = spinners.load(Ordering::Acquire) != 0 && !forced;
        if allow_steal && unsafe { !(*self.waiters.get()).is_empty() } { steals.fetch_add(1, Ordering::Relaxed); } else { steals.store(0, Ordering::Relaxed); }
        let prev = unsafe { *self.owner.get() };
        if prev != 0 { klock_dec(unsafe { *self.holder.get() }); }
        if allow_steal && unsafe { !(*self.waiters.get()).is_empty() } {
            unsafe { *self.owner.get() = 0; *self.handoff.get() = core::ptr::null_mut(); }
            self.lock.unlock_irqrestore(f);
            return;
        }
        let pid = unsafe { self.grant_head(forced) };
        self.lock.unlock_irqrestore(f);
        if pid != 0 { crate::kwake(pid); }
    }

    /// A spinner gives up: if [`Self::unlock_steal`] left the mutex free for it and sleepers are queued, hand it to the first
    /// of them now. The caller has left `spinners` and has preemption off still.
    pub fn pass_on(&self) {
        let f = self.lock.lock_irqsave_keyed(&INNER);
        let idle = unsafe { *self.owner.get() == 0 && !(*self.waiters.get()).is_empty() };
        let pid = if idle { unsafe { self.grant_head(false) } } else { 0 };
        self.lock.unlock_irqrestore(f);
        if pid != 0 { crate::kwake(pid); }
    }

    /// Take back a lock that was handed to a sleeping waiter which has not run yet (lane cu4): the
    /// grantee goes back to the head of the queue (it parks again and is woken by the next
    /// release) and the caller owns the lock. A convoy of sleepers, each handed the lock while
    /// every running CPU queued behind it, costs one wake-up latency per acquisition; taking the
    /// idle lock instead lets running CPUs keep going. False when there is no pending hand-off.
    pub fn reclaim_handoff(&self) -> bool {
        let f = self.lock.lock_irqsave_keyed(&INNER);
        let h = unsafe { *self.handoff.get() };
        let ok = !h.is_null() && unsafe { *self.owner.get() } != 0 && unsafe { (*h).reclaims } < MAX_RECLAIMS;
        if ok {
            unsafe {
                (*h).reclaims += 1;
                (*h).granted = false;
                (*self.waiters.get()).push_front(h);
                *self.handoff.get() = core::ptr::null_mut();
                self.set_owner_me();
            }
        }
        self.lock.unlock_irqrestore(f);
        ok
    }

    /// Lock, queueing as `class` says (see [`LockClass`]), giving up at the
    /// absolute deadline. Unlike [`Self::lock_deadline`], a caller that may
    /// not sleep is queued as well: it spins on its own queue entry (opening
    /// interrupt windows like every non-sleeping wait) and so keeps its place
    /// in the order instead of only winning when nobody is queued.
    #[track_caller]
    pub fn lock_class(&self, class: LockClass, deadline: u64) -> bool {
        if self.try_lock() { return true; }
        let sleep = irqctx::might_sleep_lenient();
        let f = self.lock.lock_irqsave_keyed(&INNER);
        if unsafe { *self.owner.get() } == 0 {
            unsafe { self.set_owner_me(); }
            self.lock.unlock_irqrestore(f);
            return true;
        }
        if !sleep {
            // The owner is a sleeper that was handed the lock but has not run
            // yet: it may be Ready on this very CPU, behind us (atomic
            // context, preemption off), and then never runs. Take the lock
            // back and put it at the head of the queue again.
            let h = unsafe { *self.handoff.get() };
            if !h.is_null() {
                unsafe {
                    (*h).granted = false;
                    (*self.waiters.get()).push_front(h);
                    *self.handoff.get() = core::ptr::null_mut();
                    self.set_owner_me();
                }
                self.lock.unlock_irqrestore(f);
                return true;
            }
        }
        let mut node = WaitNode::new(KIND_PLAIN);
        let (cls, max_bypass) = match class {
            LockClass::Fifo => (CLS_FIFO, 0),
            LockClass::Prio { max_bypass } => (CLS_PRIO, max_bypass),
            LockClass::Resume => (CLS_RESUME, 0),
        };
        node.cls = cls;
        node.spin = !sleep;
        let np: *mut WaitNode = &mut node;
        klock_inc(unsafe { (*np).holder });
        unsafe { (*self.waiters.get()).insert_classed(np, max_bypass); }
        if sleep {
            let pf = self.lock.unlock_for_park(f);
            let ok = park_until_granted(&self.lock, self.waiters.get(), np, deadline, self.handoff.get());
            if !ok { klock_dec(unsafe { (*np).holder }); }
            irq_reattach(pf);
            return ok;
        }
        self.lock.unlock_irqrestore(f);
        loop {
            let f2 = self.lock.lock_irqsave_keyed(&INNER);
            if unsafe { core::ptr::read_volatile(&(*np).granted) } {
                self.lock.unlock_irqrestore(f2);
                return true;
            }
            if crate::monotonic_ns() >= deadline {
                unsafe { (*self.waiters.get()).remove(np); }
                self.lock.unlock_irqrestore(f2);
                klock_dec(unsafe { (*np).holder });
                return false;
            }
            self.lock.unlock_irqrestore(f2);
            relax();
        }
    }

    pub fn is_locked(&self) -> bool { unsafe { core::ptr::read_volatile(self.owner.get()) != 0 } }

    /// True if the current task holds it (RM: `os_is_..._held`-style asserts).
    pub fn is_owned_by_me(&self) -> bool { unsafe { core::ptr::read_volatile(self.owner.get()) == Self::me() } }
}

/// A sleeping mutex protecting `T`.
pub struct KMutex<T> {
    raw: KRawMutex,
    data: UnsafeCell<T>,
}
unsafe impl<T: Send> Sync for KMutex<T> {}
unsafe impl<T: Send> Send for KMutex<T> {}

pub struct KMutexGuard<'a, T> { m: &'a KMutex<T> }

impl<T> KMutex<T> {
    pub const fn new(v: T) -> Self { Self { raw: KRawMutex::new(), data: UnsafeCell::new(v) } }
    #[track_caller]
    pub fn lock(&self) -> KMutexGuard<'_, T> { self.raw.lock(); KMutexGuard { m: self } }
    #[track_caller]
    pub fn try_lock(&self) -> Option<KMutexGuard<'_, T>> {
        if self.raw.try_lock() { Some(KMutexGuard { m: self }) } else { None }
    }
    /// `None`: the caller has been killed and leaves the kernel ([`KRawMutex::lock_killable`]).
    #[track_caller]
    pub fn lock_killable(&self) -> Option<KMutexGuard<'_, T>> {
        if self.raw.lock_killable() { Some(KMutexGuard { m: self }) } else { None }
    }
    /// Lock queueing as `class` says ([`KRawMutex::lock_class`]), no timeout.
    #[track_caller]
    pub fn lock_class(&self, class: LockClass) -> KMutexGuard<'_, T> {
        let _ = self.raw.lock_class(class, u64::MAX);
        KMutexGuard { m: self }
    }
    #[track_caller]
    pub fn lock_timeout(&self, timeout_ns: u64) -> Option<KMutexGuard<'_, T>> {
        if self.raw.lock_deadline(deadline_after(timeout_ns)) { Some(KMutexGuard { m: self }) } else { None }
    }
    pub fn is_locked(&self) -> bool { self.raw.is_locked() }
    /// Owner pid + 1 (0 = free), diagnostics.
    pub fn owner_raw(&self) -> u32 { self.raw.owner_raw() }
    /// See [`KRawMutex::waiters_snapshot`].
    pub fn waiters_snapshot(&self) -> (usize, Pid, u64) { self.raw.waiters_snapshot() }
}
impl<'a, T> Deref for KMutexGuard<'a, T> {
    type Target = T;
    fn deref(&self) -> &T { unsafe { &*self.m.data.get() } }
}
impl<'a, T> DerefMut for KMutexGuard<'a, T> {
    fn deref_mut(&mut self) -> &mut T { unsafe { &mut *self.m.data.get() } }
}
impl<'a, T> Drop for KMutexGuard<'a, T> {
    fn drop(&mut self) { self.m.raw.unlock(); }
}

// ── KRawRwLock / KRwLock ─────────────────────────────────────────────────────

/// Sleeping reader/writer lock without data. Writer-preferring: once a
/// writer queues, new readers queue behind it, so writers cannot starve.
/// Release hands over to the queue head: one writer, or every reader up to
/// the next queued writer.
pub struct KRawRwLock {
    lock: RawSpinLock,
    /// Readers holding it.
    readers: UnsafeCell<u32>,
    /// A writer holds it.
    writer: UnsafeCell<bool>,
    waiters: UnsafeCell<WaitList>,
}
unsafe impl Sync for KRawRwLock {}
unsafe impl Send for KRawRwLock {}

impl KRawRwLock {
    pub const fn new() -> Self {
        Self { lock: RawSpinLock::new(), readers: UnsafeCell::new(0), writer: UnsafeCell::new(false),
               waiters: UnsafeCell::new(WaitList::new()) }
    }

    pub fn try_read(&self) -> bool {
        let f = self.lock.lock_irqsave_keyed(&INNER);
        let ok = unsafe { !*self.writer.get() && (*self.waiters.get()).is_empty() };
        if ok { unsafe { *self.readers.get() += 1; } klock_inc(holder_irqoff()); }
        self.lock.unlock_irqrestore(f);
        ok
    }

    pub fn try_write(&self) -> bool {
        let f = self.lock.lock_irqsave_keyed(&INNER);
        let ok = unsafe { !*self.writer.get() && *self.readers.get() == 0 };
        if ok { unsafe { *self.writer.get() = true; } klock_inc(holder_irqoff()); }
        self.lock.unlock_irqrestore(f);
        ok
    }

    #[track_caller]
    pub fn read(&self) { self.acquire(KIND_READER) }
    #[track_caller]
    pub fn write(&self) { self.acquire(KIND_WRITER) }

    #[track_caller]
    fn acquire(&self, kind: u8) {
        let try_it = |s: &Self| if kind == KIND_READER { s.try_read() } else { s.try_write() };
        if try_it(self) { return; }
        if !irqctx::might_sleep() {
            while !try_it(self) { relax(); }
            return;
        }
        let f = self.lock.lock_irqsave_keyed(&INNER);
        let free = unsafe {
            if kind == KIND_READER { !*self.writer.get() && (*self.waiters.get()).is_empty() }
            else { !*self.writer.get() && *self.readers.get() == 0 }
        };
        if free {
            unsafe { if kind == KIND_READER { *self.readers.get() += 1 } else { *self.writer.get() = true } }
            klock_inc(holder_irqoff());
            self.lock.unlock_irqrestore(f);
            return;
        }
        let mut node = WaitNode::new(kind);
        let np: *mut WaitNode = &mut node;
        klock_inc(node.holder);
        unsafe { (*self.waiters.get()).push_back(np); }
        let pf = self.lock.unlock_for_park(f);
        let _ = park_until_granted(&self.lock, self.waiters.get(), np, u64::MAX, core::ptr::null_mut());
        irq_reattach(pf);
    }

    pub fn read_unlock(&self) {
        let f = self.lock.lock_irqsave_keyed(&INNER);
        klock_dec(holder_irqoff());
        unsafe {
            let r = &mut *self.readers.get();
            if *r > 0 { *r -= 1; }
        }
        self.grant_and_unlock(f);
    }

    pub fn write_unlock(&self) {
        let f = self.lock.lock_irqsave_keyed(&INNER);
        klock_dec(holder_irqoff());
        unsafe { *self.writer.get() = false; }
        self.grant_and_unlock(f);
    }

    /// With the lock held: hand over to the queue head(s), drop the lock, wake.
    fn grant_and_unlock(&self, mut f: IrqFlags) {
        loop {
            let mut pids = [0 as Pid; 16];
            let mut n = 0;
            let mut more = false;
            unsafe {
                let list = &mut *self.waiters.get();
                let writer = &mut *self.writer.get();
                let readers = &mut *self.readers.get();
                if !*writer {
                    match list.front_kind() {
                        Some(KIND_WRITER) if *readers == 0 => {
                            let w = list.pop_front().unwrap();
                            (*w).granted = true;
                            *writer = true;
                            pids[0] = (*w).pid; n = 1;
                        }
                        Some(KIND_READER) => {
                            while n < pids.len() && list.front_kind() == Some(KIND_READER) {
                                let r = list.pop_front().unwrap();
                                (*r).granted = true;
                                *readers += 1;
                                pids[n] = (*r).pid; n += 1;
                            }
                            more = list.front_kind() == Some(KIND_READER);
                        }
                        _ => {}
                    }
                }
            }
            self.lock.unlock_irqrestore(f);
            for &p in &pids[..n] { crate::kwake(p); }
            if !more { return; }
            f = self.lock.lock_irqsave_keyed(&INNER);
        }
    }

    /// Readers currently holding it (snapshot).
    pub fn readers(&self) -> u32 { unsafe { core::ptr::read_volatile(self.readers.get()) } }
    /// Whether a writer holds it (snapshot).
    pub fn write_locked(&self) -> bool { unsafe { core::ptr::read_volatile(self.writer.get()) } }
}

/// A sleeping reader/writer lock protecting `T`.
pub struct KRwLock<T> {
    raw: KRawRwLock,
    data: UnsafeCell<T>,
}
unsafe impl<T: Send + Sync> Sync for KRwLock<T> {}
unsafe impl<T: Send> Send for KRwLock<T> {}

pub struct KReadGuard<'a, T> { l: &'a KRwLock<T> }
pub struct KWriteGuard<'a, T> { l: &'a KRwLock<T> }

impl<T> KRwLock<T> {
    pub const fn new(v: T) -> Self { Self { raw: KRawRwLock::new(), data: UnsafeCell::new(v) } }
    #[track_caller]
    pub fn read(&self) -> KReadGuard<'_, T> { self.raw.read(); KReadGuard { l: self } }
    #[track_caller]
    pub fn write(&self) -> KWriteGuard<'_, T> { self.raw.write(); KWriteGuard { l: self } }
    pub fn try_read(&self) -> Option<KReadGuard<'_, T>> {
        if self.raw.try_read() { Some(KReadGuard { l: self }) } else { None }
    }
    pub fn try_write(&self) -> Option<KWriteGuard<'_, T>> {
        if self.raw.try_write() { Some(KWriteGuard { l: self }) } else { None }
    }
}
impl<'a, T> Deref for KReadGuard<'a, T> {
    type Target = T;
    fn deref(&self) -> &T { unsafe { &*self.l.data.get() } }
}
impl<'a, T> Drop for KReadGuard<'a, T> { fn drop(&mut self) { self.l.raw.read_unlock(); } }
impl<'a, T> Deref for KWriteGuard<'a, T> {
    type Target = T;
    fn deref(&self) -> &T { unsafe { &*self.l.data.get() } }
}
impl<'a, T> DerefMut for KWriteGuard<'a, T> {
    fn deref_mut(&mut self) -> &mut T { unsafe { &mut *self.l.data.get() } }
}
impl<'a, T> Drop for KWriteGuard<'a, T> { fn drop(&mut self) { self.l.raw.write_unlock(); } }

// ── KWaitQueue ───────────────────────────────────────────────────────────────

/// A wait queue: tasks sleep until a condition holds; wakers (any context,
/// IRQ handlers included) call `wake_one` / `wake_all` after making the
/// condition true.
///
/// The condition is evaluated in the waiter's context, after it is
/// registered and marked Blocked, so a wake can never fall between the check
/// and the park. It must be cheap and must not sleep (it runs with IRQs
/// masked). `wake_one` wakes the longest waiter; if waiters on one queue wait
/// for *different* conditions, use `wake_all`.
pub struct KWaitQueue {
    lock: RawSpinLock,
    waiters: UnsafeCell<WaitList>,
}
unsafe impl Sync for KWaitQueue {}
unsafe impl Send for KWaitQueue {}

impl KWaitQueue {
    pub const fn new() -> Self { Self { lock: RawSpinLock::new(), waiters: UnsafeCell::new(WaitList::new()) } }

    /// Sleep until `cond()` is true.
    #[track_caller]
    pub fn wait_event<F: FnMut() -> bool>(&self, cond: F) { let _ = self.wait_event_deadline(cond, u64::MAX); }

    /// Sleep until `cond()` is true or `timeout_ns` elapses. Returns the final
    /// value of `cond()` (true = condition met).
    #[track_caller]
    pub fn wait_event_timeout<F: FnMut() -> bool>(&self, cond: F, timeout_ns: u64) -> bool {
        self.wait_event_deadline(cond, deadline_after(timeout_ns))
    }

    /// As [`Self::wait_event_timeout`] with an absolute `monotonic_ns()` deadline.
    #[track_caller]
    pub fn wait_event_deadline<F: FnMut() -> bool>(&self, cond: F, deadline: u64) -> bool {
        self.wait_inner(cond, deadline, false)
    }

    /// As [`Self::wait_event_deadline`], but a fatal signal (SIGKILL pending on the process or its
    /// group being torn down) ends the wait: Linux's `wait_event_killable`. Returns the final value of
    /// `cond()`; on false the caller checks the deadline / `signal::fatal_signal_pending()` and must
    /// give the job up safely (never free what a device may still write).
    #[track_caller]
    pub fn wait_event_killable_deadline<F: FnMut() -> bool>(&self, cond: F, deadline: u64) -> bool {
        self.wait_inner(cond, deadline, true)
    }

    #[track_caller]
    fn wait_inner<F: FnMut() -> bool>(&self, mut cond: F, deadline: u64, killable: bool) -> bool {
        if cond() { return true; }
        if killable && crate::signal::fatal_signal_pending() { return false; }
        if !irqctx::might_sleep() {
            loop {
                if cond() { return true; }
                if crate::monotonic_ns() >= deadline { return false; }
                relax();
            }
        }
        // IRQs stay masked across the park; the save depth is dropped (see `irq_detach`).
        let f = irq_save();
        let pf = irq_detach(f);
        let on_stack = NodeOnStack::new();
        let mut node = WaitNode::new(KIND_PLAIN);
        let np: *mut WaitNode = &mut node;
        let list = self.waiters.get();
        let result = loop {
            self.lock.lock_raw();
            unsafe { if !(*np).linked { (*np).granted = false; (*list).push_back(np); } }
            self.lock.unlock_raw();
            crate::kwait_prepare(deadline);
            if cond() { crate::kwait_cancel(); break true; }
            if crate::monotonic_ns() >= deadline { crate::kwait_cancel(); break false; }
            // Checked after the park is published: a SIGKILL sent from now on finds the task Blocked.
            if killable && crate::signal::fatal_signal_pending() { crate::kwait_cancel(); break false; }
            // A waker may have taken this node off the list between the link
            // above and the park just published (its kwake then found the
            // task still running and did nothing). Parking unlinked would be
            // a lost wake: nobody can find us any more. Re-link and re-check.
            self.lock.lock_raw();
            let linked = unsafe { (*np).linked };
            self.lock.unlock_raw();
            if !linked { crate::kwait_cancel(); continue; }
            crate::kwait_commit();
        };
        self.lock.lock_raw();
        unsafe { (*list).remove(np); }
        self.lock.unlock_raw();
        drop(on_stack);
        irq_reattach(pf);
        result
    }

    /// Wake the longest-waiting task. Any context. Returns whether one was
    /// queued.
    pub fn wake_one(&self) -> bool {
        let f = self.lock.lock_irqsave_keyed(&INNER);
        let pid = unsafe {
            match (*self.waiters.get()).pop_front() {
                Some(n) => { (*n).granted = true; (*n).pid }
                None => 0,
            }
        };
        self.lock.unlock_irqrestore(f);
        if pid != 0 { crate::kwake(pid); true } else { false }
    }

    /// Wake every queued task. Any context. Returns how many.
    pub fn wake_all(&self) -> usize {
        let mut total = 0;
        loop {
            let mut pids = [0 as Pid; 16];
            let mut n = 0;
            let f = self.lock.lock_irqsave_keyed(&INNER);
            unsafe {
                let list = &mut *self.waiters.get();
                while n < pids.len() {
                    match list.pop_front() {
                        Some(w) => { (*w).granted = true; pids[n] = (*w).pid; n += 1; }
                        None => break,
                    }
                }
            }
            let more = unsafe { !(*self.waiters.get()).is_empty() };
            self.lock.unlock_irqrestore(f);
            for &p in &pids[..n] { crate::kwake(p); }
            total += n;
            if !more || n == 0 { return total; }
        }
    }

    /// True if any task is queued (snapshot).
    pub fn has_waiters(&self) -> bool {
        let f = self.lock.lock_irqsave_keyed(&INNER);
        let w = unsafe { !(*self.waiters.get()).is_empty() };
        self.lock.unlock_irqrestore(f);
        w
    }
}

// ── KCompletion ──────────────────────────────────────────────────────────────

/// One-shot (or counted) event: `complete` from any context, `wait` sleeps
/// until it happened. `complete_all` latches it for every present and future
/// waiter until `reinit`.
pub struct KCompletion {
    done: AtomicU32,
    wq: KWaitQueue,
}

const COMPLETE_ALL: u32 = u32::MAX;

impl KCompletion {
    pub const fn new() -> Self { Self { done: AtomicU32::new(0), wq: KWaitQueue::new() } }

    /// Signal one waiter (or bank one for a future `wait`). Any context.
    pub fn complete(&self) {
        let _ = self.done.fetch_update(Ordering::AcqRel, Ordering::Acquire,
            |d| if d == COMPLETE_ALL { None } else { Some(d.saturating_add(1).min(COMPLETE_ALL - 1)) });
        self.wq.wake_all();
    }

    /// Release every waiter now and later. Any context.
    pub fn complete_all(&self) {
        self.done.store(COMPLETE_ALL, Ordering::Release);
        self.wq.wake_all();
    }

    fn try_take(&self) -> bool {
        self.done.fetch_update(Ordering::AcqRel, Ordering::Acquire,
            |d| if d == 0 { None } else if d == COMPLETE_ALL { Some(d) } else { Some(d - 1) }).is_ok()
    }

    /// True if a `wait` would return immediately (consumes nothing).
    pub fn done(&self) -> bool { self.done.load(Ordering::Acquire) != 0 }

    #[track_caller]
    pub fn wait(&self) { self.wq.wait_event(|| self.try_take()); }

    /// Returns false on timeout.
    #[track_caller]
    pub fn wait_timeout(&self, timeout_ns: u64) -> bool {
        self.wq.wait_event_timeout(|| self.try_take(), timeout_ns)
    }

    pub fn reinit(&self) { self.done.store(0, Ordering::Release); }
}

// ── C-ABI entry points for the RM shim ──────────────────────────────────────
//
// Opaque heap objects. Create/destroy are task context (they allocate); every
// other call follows the table at the top of this file. A NULL handle is
// ignored (`*_create` returns NULL on allocation failure).
pub mod ffi {
    use super::*;
    use alloc::boxed::Box;
    use core::ffi::c_void;

    #[no_mangle] pub extern "C" fn kfacil_spinlock_create() -> *mut RawSpinLock {
        Box::into_raw(Box::new(RawSpinLock::new()))
    }
    #[no_mangle] pub unsafe extern "C" fn kfacil_spinlock_destroy(l: *mut RawSpinLock) {
        if !l.is_null() { drop(Box::from_raw(l)); }
    }
    /// Returns the IRQ flags to hand back to `kfacil_spin_unlock_irqrestore`.
    #[no_mangle] pub unsafe extern "C" fn kfacil_spin_lock_irqsave(l: *mut RawSpinLock) -> usize {
        (*l).lock_irqsave()
    }
    #[no_mangle] pub unsafe extern "C" fn kfacil_spin_unlock_irqrestore(l: *mut RawSpinLock, flags: usize) {
        (*l).unlock_irqrestore(flags)
    }

    #[no_mangle] pub extern "C" fn kfacil_mutex_create() -> *mut KRawMutex { Box::into_raw(Box::new(KRawMutex::new())) }
    #[no_mangle] pub unsafe extern "C" fn kfacil_mutex_destroy(m: *mut KRawMutex) { if !m.is_null() { drop(Box::from_raw(m)); } }
    #[no_mangle] pub unsafe extern "C" fn kfacil_mutex_lock(m: *mut KRawMutex) { (*m).lock() }
    #[no_mangle] pub unsafe extern "C" fn kfacil_mutex_trylock(m: *mut KRawMutex) -> bool { (*m).try_lock() }
    #[no_mangle] pub unsafe extern "C" fn kfacil_mutex_unlock(m: *mut KRawMutex) { (*m).unlock() }
    #[no_mangle] pub unsafe extern "C" fn kfacil_mutex_held_by_me(m: *mut KRawMutex) -> bool { (*m).is_owned_by_me() }

    #[no_mangle] pub extern "C" fn kfacil_rwlock_create() -> *mut KRawRwLock { Box::into_raw(Box::new(KRawRwLock::new())) }
    #[no_mangle] pub unsafe extern "C" fn kfacil_rwlock_destroy(l: *mut KRawRwLock) { if !l.is_null() { drop(Box::from_raw(l)); } }
    #[no_mangle] pub unsafe extern "C" fn kfacil_rwlock_read(l: *mut KRawRwLock) { (*l).read() }
    #[no_mangle] pub unsafe extern "C" fn kfacil_rwlock_write(l: *mut KRawRwLock) { (*l).write() }
    #[no_mangle] pub unsafe extern "C" fn kfacil_rwlock_try_read(l: *mut KRawRwLock) -> bool { (*l).try_read() }
    #[no_mangle] pub unsafe extern "C" fn kfacil_rwlock_try_write(l: *mut KRawRwLock) -> bool { (*l).try_write() }
    #[no_mangle] pub unsafe extern "C" fn kfacil_rwlock_read_unlock(l: *mut KRawRwLock) { (*l).read_unlock() }
    #[no_mangle] pub unsafe extern "C" fn kfacil_rwlock_write_unlock(l: *mut KRawRwLock) { (*l).write_unlock() }

    #[no_mangle] pub extern "C" fn kfacil_sema_create(count: i64) -> *mut KSemaphore { Box::into_raw(Box::new(KSemaphore::new(count))) }
    #[no_mangle] pub unsafe extern "C" fn kfacil_sema_destroy(s: *mut KSemaphore) { if !s.is_null() { drop(Box::from_raw(s)); } }
    #[no_mangle] pub unsafe extern "C" fn kfacil_sema_down(s: *mut KSemaphore) { (*s).down() }
    /// Returns false on timeout. `timeout_ns == u64::MAX` waits forever.
    #[no_mangle] pub unsafe extern "C" fn kfacil_sema_down_timeout(s: *mut KSemaphore, timeout_ns: u64) -> bool { (*s).down_timeout(timeout_ns) }
    #[no_mangle] pub unsafe extern "C" fn kfacil_sema_try_down(s: *mut KSemaphore) -> bool { (*s).try_down() }
    #[no_mangle] pub unsafe extern "C" fn kfacil_sema_up(s: *mut KSemaphore) { (*s).up() }

    #[no_mangle] pub extern "C" fn kfacil_waitq_create() -> *mut KWaitQueue { Box::into_raw(Box::new(KWaitQueue::new())) }
    #[no_mangle] pub unsafe extern "C" fn kfacil_waitq_destroy(q: *mut KWaitQueue) { if !q.is_null() { drop(Box::from_raw(q)); } }
    /// Sleep until `cond(arg)` returns true or the timeout passes; returns the
    /// final condition value. `cond` runs with IRQs masked and must not sleep.
    #[no_mangle] pub unsafe extern "C" fn kfacil_waitq_wait(
        q: *mut KWaitQueue, cond: extern "C" fn(*mut c_void) -> bool, arg: *mut c_void, timeout_ns: u64,
    ) -> bool {
        (*q).wait_event_timeout(|| cond(arg), timeout_ns)
    }
    #[no_mangle] pub unsafe extern "C" fn kfacil_waitq_wake_one(q: *mut KWaitQueue) -> bool { (*q).wake_one() }
    #[no_mangle] pub unsafe extern "C" fn kfacil_waitq_wake_all(q: *mut KWaitQueue) -> usize { (*q).wake_all() }

    #[no_mangle] pub extern "C" fn kfacil_in_irq() -> bool { irqctx::in_irq() }
    #[no_mangle] pub extern "C" fn kfacil_can_sleep() -> bool { irqctx::can_sleep() }
}
