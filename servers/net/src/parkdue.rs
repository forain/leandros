//! When the net daemon must look at the loopback stacks again.
//!
//! A loopback send or receive polls its stack itself and needs the daemon only for the timer that
//! poll left. Parked, the daemon is kicked if that timer is due before its deadline. Running, it is
//! not kicked: it reads the earliest such timer before it parks. A kick per poll would restart it once a
//! round trip, to poll the stacks again under the locks the connections need.

use core::sync::atomic::{AtomicU64, Ordering::SeqCst};

pub struct ParkDue {
    /// The deadline the daemon is parked until (monotonic ns); 0 while it runs.
    planned: AtomicU64,
    /// The earliest timer a poll left while the daemon ran.
    due: AtomicU64,
}

impl ParkDue {
    pub const fn new() -> Self { Self { planned: AtomicU64::new(0), due: AtomicU64::new(u64::MAX) } }

    /// The daemon starts a pass, which looks at every stack: it sees the timers noted so far there.
    pub fn running(&self) {
        self.planned.store(0, SeqCst);
        self.due.store(u64::MAX, SeqCst);
    }

    /// The daemon is about to park until `deadline`. The time it must wake at: `deadline`, or an
    /// earlier timer noted since the pass began.
    pub fn park(&self, deadline: u64) -> u64 {
        // First the deadline, then the notes; `note` does it the other way round, so one of the two sees the other.
        self.planned.store(deadline, SeqCst);
        let due = self.due.swap(u64::MAX, SeqCst);
        if due >= deadline { return deadline; }
        self.planned.store(due.max(1), SeqCst);
        due
    }

    /// A poll left a timer due at `due`. True: the daemon is parked for longer and must be kicked.
    pub fn note(&self, due: u64) -> bool {
        let p = self.planned.load(SeqCst);
        if p != 0 { return due < p; }
        self.due.fetch_min(due, SeqCst);
        let p = self.planned.load(SeqCst);
        p != 0 && due < p
    }
}

/// The longest a stack goes without the daemon's upkeep while the daemon makes passes (ns).
pub const UPKEEP_NS: u64 = 10_000_000;

/// What the daemon knows of a loopback shard without its lock. On a cache line of its own: every
/// poll of the shard writes it.
#[repr(align(128))]
pub struct StackDue {
    /// The shard's next timer (monotonic ns, `u64::MAX`: none), written under its stack lock.
    due: AtomicU64,
    /// When the daemon last looked at it.
    seen: AtomicU64,
}

impl StackDue {
    pub const fn new() -> Self { Self { due: AtomicU64::new(0), seen: AtomicU64::new(0) } }

    /// A poll by the shard's own connections left this timer. Before `ParkDue::note`.
    pub fn polled(&self, due: u64) { self.due.store(due, SeqCst); }

    /// The daemon looked at the shard at `now`.
    pub fn looked(&self, now: u64, due: u64) {
        self.due.store(due, SeqCst);
        self.seen.store(now, SeqCst);
    }

    /// The timer of a shard this pass may leave alone, `None` if it must look. A kick says that somebody changed a
    /// stack and did not poll it, so a kicked pass looks at all of them.
    pub fn rests(&self, now: u64, kicked: bool) -> Option<u64> {
        let due = self.due.load(SeqCst);
        (!kicked && now < due && now.wrapping_sub(self.seen.load(SeqCst)) < UPKEEP_NS).then_some(due)
    }
}
