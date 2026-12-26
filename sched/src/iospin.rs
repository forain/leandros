//! The adaptive spin of [`IoMutex`](crate::iolock), apart from the lock so that `sched/iospin-tests` can run this very code
//! through every interleaving with a release, other spinners and sleepers.
//!
//! `KRawMutex::unlock_steal` wakes no sleeper while a spinner is counted: it leaves the lock free for the spinner. So a
//! spinner that gives up owes the sleepers a look at the lock ([`Spin::pass_on`]), and owes it before it can be switched out:
//! it may not run again for a long time. (Linux' mutex and rwsem need no such step, their unlock wakes the first waiter also
//! when there are spinners. That wake is what `unlock_steal` saves.)
//!
//! *Progress: when the lock is free and a sleeper is queued, some CPU is in a section with preemption off that ends that.*
//! Only `unlock_steal` makes that state (a sleeper queues only behind an owner, and every other release hands over). It does
//! so under the mutex' spinlock, having seen a spinner S in the count there. S leaves the count before it takes that spinlock
//! in `pass_on`; had `pass_on` come first, the count would have been seen without S. So the `pass_on` of S is still to come,
//! or S takes the lock itself. `pass_on` finds the lock free and hands it over, or finds an owner, whose release goes through
//! the same argument. This needs no order of memory but that of the spinlock. A plain look at the owner instead of `pass_on` would not do: the release reads the count before it
//! writes the owner, and the look fits in between.
//!
//! *Safety: never two owners.* The owner changes only under the spinlock. `try_lock` and `pass_on` change it only from
//! "none", and `pass_on` gives it to a sleeper that it takes off the queue in the same section, never to the spinner, which
//! goes on to queue like everybody else.

/// What the spin needs of the lock and the CPU.
pub trait Spin {
    fn preempt_disable(&self);
    /// May switch to another task.
    fn preempt_enable(&self);
    /// Enter and leave the count that a release looks at.
    fn count_in(&self);
    fn count_out(&self);
    /// 0 = free.
    fn owner(&self) -> u32;
    fn running_elsewhere(&self, owner: u32) -> bool;
    fn try_lock(&self) -> bool;
    /// If the lock is free and sleepers are queued, hand it to the first one.
    fn pass_on(&self);
    fn now(&self) -> u64;
}

/// Spin for the lock for up to `budget` ns, as long as its owner runs on another CPU. True = taken.
#[inline(always)]
pub fn spin<L: Spin>(l: &L, budget: u64) -> bool {
    l.preempt_disable();
    l.count_in();
    let t0 = l.now();
    let mut got = false;
    loop {
        let o = l.owner();
        if o == 0 {
            if l.try_lock() { got = true; break; }
        } else if !l.running_elsewhere(o) { break; }
        if l.now().saturating_sub(t0) >= budget { break; }
        core::hint::spin_loop();
    }
    l.count_out();
    // In this order, and with preemption off still (see above).
    if !got { l.pass_on(); }
    l.preempt_enable();
    got
}
