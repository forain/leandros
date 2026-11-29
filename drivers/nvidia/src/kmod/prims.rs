//! Module-side stand-ins for the kernel's `sched` primitives nvidia-rm uses by value (heap objects
//! behind `void *`): spin lock, raw mutex, counting semaphore, rwlock, completion, work queue, hrtimer,
//! kthread handle, and the late-start / kexec hook registration. Built over `kapi_*` only.
use alloc::boxed::Box;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, AtomicUsize, Ordering};
use kmod_abi::sys;
use kmod_kapi::ksync::KSpinLock;
use kmod_kapi::nv;

pub fn monotonic_ns() -> u64 { kmod_kapi::sched::monotonic_ns() }

// ---- kernel semaphore handles: the kernel's handle table is permanent, so freed ones are recycled ----
static FREE_SEMS: KSpinLock<Vec<usize>> = KSpinLock::new(Vec::new());

fn sem_get(initial: i64) -> usize {
    let h = FREE_SEMS.lock().pop().unwrap_or_else(|| unsafe { sys::kapi_sem_new(0) });
    for _ in 0..initial.max(0) { unsafe { sys::kapi_sem_up(h) } }
    h
}
fn sem_put(h: usize) {
    while unsafe { sys::kapi_sem_down_timeout(h, 0) } {}
    FREE_SEMS.lock().push(h);
}

/// Counting semaphore. `try_down`/`down_timeout` as the kernel's.
pub struct KSemaphore { h: usize }
impl KSemaphore {
    pub fn new(initial: i64) -> Self { KSemaphore { h: sem_get(initial) } }
    pub fn up(&self) { unsafe { sys::kapi_sem_up(self.h) } }
    pub fn try_down(&self) -> bool { unsafe { sys::kapi_sem_down_timeout(self.h, 0) } }
    pub fn down_timeout(&self, ns: u64) -> bool { unsafe { sys::kapi_sem_down_timeout(self.h, ns) } }
}
impl Drop for KSemaphore { fn drop(&mut self) { sem_put(self.h) } }

/// Mutex without a protected value or owner tracking (a binary semaphore).
pub struct KRawMutex { h: usize }
impl KRawMutex {
    pub fn new() -> Self { KRawMutex { h: sem_get(1) } }
    pub fn try_lock(&self) -> bool { unsafe { sys::kapi_sem_down_timeout(self.h, 0) } }
    /// Absolute `monotonic_ns` deadline. False on timeout.
    pub fn lock_deadline(&self, deadline: u64) -> bool {
        unsafe { sys::kapi_sem_down_timeout(self.h, deadline.saturating_sub(monotonic_ns())) }
    }
    pub fn unlock(&self) { unsafe { sys::kapi_sem_up(self.h) } }
}
impl Drop for KRawMutex { fn drop(&mut self) { sem_put(self.h) } }

pub fn deadline_after(ns: u64) -> u64 { monotonic_ns().saturating_add(ns) }

/// Spin lock that masks IRQs while held.
pub struct RawSpinLock { locked: AtomicBool }
impl RawSpinLock {
    pub const fn new() -> Self { RawSpinLock { locked: AtomicBool::new(false) } }
    pub fn lock_irqsave(&self) -> u64 {
        let f = unsafe { sys::kapi_irq_save() };
        while self.locked.compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed).is_err() { core::hint::spin_loop(); }
        unsafe { sys::kapi_spin_held(true) };
        f
    }
    pub fn unlock_irqrestore(&self, f: u64) {
        unsafe { sys::kapi_spin_held(false) };
        self.locked.store(false, Ordering::Release);
        unsafe { sys::kapi_irq_restore(f) };
    }
}

/// Reader/writer lock: state -1 = writer, n >= 0 = readers. Contended waiters nap (task context).
pub struct KRawRwLock { s: AtomicI32 }
impl KRawRwLock {
    pub const fn new() -> Self { KRawRwLock { s: AtomicI32::new(0) } }
    pub fn try_read(&self) -> bool {
        let c = self.s.load(Ordering::Relaxed);
        c >= 0 && self.s.compare_exchange(c, c + 1, Ordering::Acquire, Ordering::Relaxed).is_ok()
    }
    pub fn try_write(&self) -> bool { self.s.compare_exchange(0, -1, Ordering::Acquire, Ordering::Relaxed).is_ok() }
    fn nap() { if nv::can_sleep() { nv::sleep_ns(20_000) } else { core::hint::spin_loop() } }
    pub fn read(&self) { while !self.try_read() { Self::nap() } }
    pub fn write(&self) { while !self.try_write() { Self::nap() } }
    pub fn read_unlock(&self) { self.s.fetch_sub(1, Ordering::Release); }
    pub fn write_unlock(&self) { self.s.store(0, Ordering::Release); }
}

/// Completion with `complete_all` latching. Waiters poll the latch in short sleeps.
pub struct KCompletion { done: AtomicU32 }
impl KCompletion {
    pub const fn new() -> Self { KCompletion { done: AtomicU32::new(0) } }
    pub fn complete_all(&self) { self.done.store(u32::MAX, Ordering::Release) }
    fn try_take(&self) -> bool {
        self.done.fetch_update(Ordering::AcqRel, Ordering::Acquire, |d| if d == 0 { None } else if d == u32::MAX { Some(d) } else { Some(d - 1) }).is_ok()
    }
    pub fn wait_timeout(&self, ns: u64) -> bool {
        let end = deadline_after(ns);
        loop {
            if self.try_take() { return true; }
            let now = monotonic_ns();
            if now >= end { return false; }
            nv::sleep_ns((end - now).min(50_000));
        }
    }
}

// ---- work queues ----
pub type WorkFn = extern "C" fn(usize);

/// A statically allocated work item (`queue` it any number of times; at most one pending).
pub struct Work { func: WorkFn, ctx: usize, pending: AtomicBool }
impl Work { pub const fn new(func: WorkFn, ctx: usize) -> Self { Work { func, ctx, pending: AtomicBool::new(false) } } }

extern "C" fn work_tramp(p: usize) {
    let w = unsafe { &*(p as *const Work) };
    if w.pending.swap(false, Ordering::AcqRel) { (w.func)(w.ctx) }
}
extern "C" fn fn_tramp(p: usize) {
    let f: Box<Box<dyn FnOnce() + Send>> = unsafe { Box::from_raw(p as *mut Box<dyn FnOnce() + Send>) };
    (*f)();
}

pub mod workqueue {
    use super::*;
    pub use super::{Work, WorkFn};

    enum Kind { Own(nv::WorkQueue), System }
    pub struct WorkQueue(Kind);
    static SYSTEM: WorkQueue = WorkQueue(Kind::System);

    impl WorkQueue {
        pub fn new(name: &'static str) -> Option<Arc<WorkQueue>> { nv::WorkQueue::new(name).map(|q| Arc::new(WorkQueue(Kind::Own(q)))) }
        fn raw(&self, f: extern "C" fn(usize), ctx: usize) -> bool {
            match &self.0 { Kind::Own(q) => q.queue(f, ctx).is_ok(), Kind::System => nv::queue_system(f, ctx).is_ok() }
        }
        pub fn queue(&self, w: &'static Work) -> bool {
            if w.pending.swap(true, Ordering::AcqRel) { return false; }
            if self.raw(work_tramp, w as *const Work as usize) { true } else { w.pending.store(false, Ordering::Release); false }
        }
        pub fn queue_fn<F: FnOnce() + Send + 'static>(&self, f: F) -> bool {
            let p = Box::into_raw(Box::new(Box::new(f) as Box<dyn FnOnce() + Send>)) as usize;
            if self.raw(fn_tramp, p) { true } else { drop(unsafe { Box::from_raw(p as *mut Box<dyn FnOnce() + Send>) }); false }
        }
        /// Drop a still-pending item (its queued trampoline becomes a no-op). True if it was pending.
        pub fn cancel(&self, w: *const Work) -> bool { unsafe { (*w).pending.swap(false, Ordering::AcqRel) } }
        pub fn flush(&self) {
            let _ = match &self.0 { Kind::Own(q) => q.flush(), Kind::System => nv::flush_system() };
        }
    }
    impl Drop for WorkQueue { fn drop(&mut self) { if let Kind::Own(q) = &self.0 { let _ = q.destroy(); } } }
    pub fn system() -> Option<&'static WorkQueue> { Some(&SYSTEM) }
}

// ---- high-resolution timer ----
pub mod hrtimer {
    use super::*;
    #[derive(Clone, Copy, PartialEq, Eq)]
    pub enum TimerMode { Irq, Worker }
    pub struct HrTimer { t: kmod_kapi::ksync::HrTimer, func: extern "C" fn(usize), ctx: usize, period: AtomicUsize, armed: AtomicBool }
    extern "C" fn fire(p: usize) {
        let t = unsafe { &*(p as *const HrTimer) };
        let per = t.period.load(Ordering::Acquire);
        if per != 0 { t.t.arm(per as u64) } else { t.armed.store(false, Ordering::Release) }
        (t.func)(t.ctx);
    }
    impl HrTimer {
        pub fn new(func: extern "C" fn(usize), ctx: usize, mode: TimerMode) -> Box<HrTimer> {
            // The inner timer needs the final address as its context: build, then patch through a second box.
            let mut b = Box::new(HrTimer { t: kmod_kapi::ksync::HrTimer::new(fire, 0, mode == TimerMode::Irq), func, ctx, period: AtomicUsize::new(0), armed: AtomicBool::new(false) });
            let p = &*b as *const HrTimer as usize;
            b.t = kmod_kapi::ksync::HrTimer::new(fire, p, mode == TimerMode::Irq);
            b
        }
        pub fn start(&self, delay_ns: u64, period_ns: u64) -> bool {
            self.period.store(period_ns as usize, Ordering::Release);
            self.armed.store(true, Ordering::Release);
            self.t.arm(delay_ns);
            true
        }
        pub fn start_at(&self, at: u64, period_ns: u64) -> bool { self.start(at.saturating_sub(monotonic_ns()), period_ns) }
        pub fn cancel(&self) -> bool { self.period.store(0, Ordering::Release); self.t.cancel(); self.armed.swap(false, Ordering::AcqRel) }
        pub fn is_armed(&self) -> bool { self.armed.load(Ordering::Acquire) }
    }
}

// ---- kernel threads with a join ----
pub mod kthread {
    use super::*;
    pub use kmod_kapi::sched::kthread::{msleep, should_stop};
    pub struct KThread { done: Arc<AtomicBool> }
    impl KThread {
        pub fn join(&self) { while !self.done.load(Ordering::Acquire) { nv::sleep_ns(100_000) } }
    }
    pub fn spawn<F: FnOnce() + Send + 'static>(name: &str, f: F) -> Option<KThread> {
        let done = Arc::new(AtomicBool::new(false));
        let d2 = done.clone();
        kmod_kapi::sched::kthread::spawn(name, move || { f(); d2.store(true, Ordering::Release); })?;
        Some(KThread { done })
    }
    pub fn sleep_ns(ns: u64) { nv::sleep_ns(ns) }
    pub fn cond_resched() { nv::cond_resched() }
    pub fn yield_now() { unsafe { sys::kapi_yield() } }
}

// ---- hook registries ----
static LATE: AtomicUsize = AtomicUsize::new(0);
extern "C" fn late_tramp() { let f = LATE.load(Ordering::Acquire); if f != 0 { let f: fn() = unsafe { core::mem::transmute(f) }; f() } }
pub fn late_start(f: fn()) { LATE.store(f as usize, Ordering::Release); }

static KEXEC: AtomicUsize = AtomicUsize::new(0);
extern "C" fn kexec_tramp(buf: *mut u8, cap: usize, bdf: *mut u32) -> i32 {
    let f = KEXEC.load(Ordering::Acquire);
    if f == 0 { return 0; }
    let f: fn() -> super::drivers::gpu_hooks::KexecOut = unsafe { core::mem::transmute(f) };
    let o = f();
    if let Some((b, d, n)) = o.force_reset { unsafe { *bdf = (b as u32) << 16 | (d as u32) << 8 | n as u32; } }
    let text = o.lines.join("\n");
    let n = text.len().min(cap);
    unsafe { core::ptr::copy_nonoverlapping(text.as_ptr(), buf, n); }
    n as i32
}
pub fn kexec_unload(f: fn() -> super::drivers::gpu_hooks::KexecOut) { KEXEC.store(f as usize, Ordering::Release); }
/// Register the stored hooks with the kernel (late start runs at once when boot is past it).
pub fn arm_hooks() {
    if LATE.load(Ordering::Acquire) != 0 { let _ = nv::late_start_register(late_tramp); }
    if KEXEC.load(Ordering::Acquire) != 0 { let _ = nv::gpu_kexec_register(kexec_tramp); }
}

/// Reasons are a handful of fixed strings: keep one leaked copy of each distinct one.
static REASONS: KSpinLock<Vec<&'static str>> = KSpinLock::new(Vec::new());
pub fn intern(s: alloc::string::String) -> Option<&'static str> {
    let mut r = REASONS.lock();
    if let Some(&e) = r.iter().find(|&&e| e == s) { return Some(e); }
    let e: &'static str = Box::leak(s.into_boxed_str());
    r.push(e);
    Some(e)
}
