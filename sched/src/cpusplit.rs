//! The arithmetic behind the CPU times of `/proc/stat`: what counts as user, system, idle and stolen time.
//!
//! Stolen time (the host ran something else on the CPU) is a figure of its own, so it must be in none of the others. It comes
//! in the middle of anything: a user stretch, a system call, and above all the end of a nap, because a CPU that is woken
//! from `hlt` waits for the host to run it again. The clock goes on meanwhile, so each stretch has it taken out here.
//!
//! No atomics and nothing of the kernel's in here: sched/cpusplit-tests runs it on the host.

/// One dispatch: `wall` ns by the clock, `stolen` of it, `sys` of it in system calls (by the clock too). Its user and system
/// nanoseconds. Where in the stretch the time was stolen is not known, so system calls bear their share of it.
#[inline]
pub fn ran(wall: u64, stolen: u64, sys: u64) -> (u64, u64) {
    let run = wall.saturating_sub(stolen);
    let sys = if stolen == 0 { sys } else { (sys as u128 * run as u128 / wall.max(1) as u128) as u64 }.min(run);
    (run - sys, sys)
}

/// Set in a CPU's idle time while it naps; the rest is then, modulo 2^63, what `nap_sum` needs to go on from.
pub const NAPPING: u64 = 1 << 63;

/// The idle time of a CPU that begins a nap at `now`: `before` = its sum so far, `steal` = its stolen time so far.
#[inline]
pub fn nap_begin(before: u64, now: u64, steal: u64) -> u64 {
    NAPPING | (before.wrapping_sub(now.wrapping_sub(steal)) & !NAPPING)
}

/// The sum at `now`, with `steal` stolen so far, of a CPU whose idle time reads `v` (`NAPPING` set).
#[inline]
pub fn nap_sum(v: u64, now: u64, steal: u64) -> u64 {
    let sum = v.wrapping_add(now.wrapping_sub(steal)) & !NAPPING;
    // More than there was time for: the first nap began after `now` by the clock of that CPU.
    if sum > now { 0 } else { sum }
}

/// What `/proc/stat` last showed of a CPU, in jiffies, and the counted time that went with it.
#[derive(Clone, Copy)]
pub struct Shown {
    idle: u64,
    steal: u64,
    busy: u64,
    /// The user part of `busy`, in nanoseconds: rounded to jiffies only when shown, or frequent looks would lose the rest.
    user_ns: u64,
    counted: (u64, u64),
}

const JIFFY_NS: u64 = 10_000_000;

impl Shown {
    pub const NEW: Shown = Shown { idle: 0, steal: 0, busy: 0, user_ns: 0, counted: (0, 0) };

    /// `[user, system, idle, steal]` in jiffies. `up`: jiffies since boot; the others are the CPU's sums so far in ns.
    ///
    /// Busy time is what is neither idle nor stolen. What is new of it since the last look is divided as the user and system
    /// time counted meanwhile (the scheduler's own time is in neither). Only what is new: a sum that was a little off once,
    /// from rounding or a look at a moving target, then has no say in what comes later. No figure goes back.
    pub fn look(&mut self, up: u64, idle_ns: u64, steal_ns: u64, user_ns: u64, sys_ns: u64) -> [u64; 4] {
        self.idle = self.idle.max((idle_ns / JIFFY_NS).min(up));
        self.steal = self.steal.max((steal_ns / JIFFY_NS).min(up.saturating_sub(self.idle)));
        let new = up.saturating_sub(self.idle + self.steal).saturating_sub(self.busy);
        if new > 0 {
            let (user, sys) = (user_ns.saturating_sub(self.counted.0), sys_ns.saturating_sub(self.counted.1));
            self.counted = (self.counted.0 + user, self.counted.1 + sys);
            self.busy += new;
            // Nothing counted: only the scheduler ran.
            self.user_ns += ((new * JIFFY_NS) as u128 * user as u128 / (user as u128 + sys as u128).max(1)) as u64;
        }
        let user = self.user_ns / JIFFY_NS;
        [user, self.busy - user, self.idle, self.steal]
    }
}
