//! A sleeping lock for KVM's own long sections (Linux uses a mutex there): the holder may fault in guest memory and wait
//! for a disk. Its users are inside `Finish`, so a killed holder still drops the guard. Take it before every spin lock.
//! Waiters poll every millisecond and it is not fair, like `RunLock`: contention needs two threads that change the memory
//! slots or drive the same interrupt controller at once.
use super::*;

pub struct SleepLock(AtomicBool);
pub struct SleepGuard<'a>(&'a SleepLock, core::marker::PhantomData<*mut ()>);

impl SleepLock {
    pub const fn new() -> SleepLock { SleepLock(AtomicBool::new(false)) }

    pub fn try_lock(&self) -> Option<SleepGuard<'_>> {
        self.0.compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed).ok().map(|_| SleepGuard(self, core::marker::PhantomData))
    }

    fn lock_unless(&self, stop: impl Fn() -> bool) -> Option<SleepGuard<'_>> {
        loop {
            if let Some(g) = self.try_lock() { return Some(g); }
            if stop() { return None; }
            kenv::preempt_check(); // a pending signal ends the nap at once
            kenv::block_on_poll_prepare_masked(kenv::monotonic_ns() + 1_000_000, 0);
            kenv::block_on_poll_commit();
        }
    }
    #[cfg(target_arch = "aarch64")]
    /// For KVM_RUN: `None` = a signal or a group stop, return to the run loop with nothing changed.
    pub fn lock_intr(&self) -> Option<SleepGuard<'_>> { self.lock_unless(kenv::signal_pending) }
    /// For the other ioctls: `None` only when the process is dying (EINTR, which nobody sees).
    pub fn lock_killable(&self) -> Option<SleepGuard<'_>> { self.lock_unless(kenv::fatal_signal_pending) }
}
impl Drop for SleepGuard<'_> { fn drop(&mut self) { self.0.0.store(false, Ordering::Release); } }
