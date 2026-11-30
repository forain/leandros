//! Takeover / fallback decisions for `pi_kms` (pure, host-tested): the 100 ms latch check that
//! proves a list reached the screen, and the state machine that decides when KMS gives the
//! display back (restore the firmware list, fall back to the old sinks).

/// How long a list may stay unlatched (LPTRS written, DL.LACT not equal) before it is a failure.
pub const LATCH_TIMEOUT_NS: u64 = 100_000_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Latch { Latched, Waiting, TimedOut }

/// `lact`: current DL.LACT; `head`: the list start we wrote; `elapsed_ns` since the write.
pub fn latch_check(lact: u32, head: u32, elapsed_ns: u64) -> Latch {
    if lact & 0xfff == head & 0xfff { Latch::Latched }
    else if elapsed_ns > LATCH_TIMEOUT_NS { Latch::TimedOut }
    else { Latch::Waiting }
}

/// Takeover lifecycle of one adopted channel.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Phase {
    /// Adopted, the firmware list is still on screen (no flip yet).
    Adopted,
    /// Our list was written; the first latch (the proof of takeover) is pending.
    Proving,
    /// At least one of our lists latched: KMS owns the screen.
    Owned,
    /// The firmware list was put back (VT switch, panic, kexec); the next flip re-takes.
    Restored,
    /// A latch failed: the old sinks take over for good.
    Dead,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Event { Flip, Latched, LatchTimeout, Restore }

pub fn next(p: Phase, e: Event) -> Phase {
    match (p, e) {
        (Phase::Dead, _) => Phase::Dead,
        (_, Event::LatchTimeout) => Phase::Dead,
        (Phase::Adopted | Phase::Restored, Event::Flip) => Phase::Proving,
        (Phase::Proving, Event::Latched) => Phase::Owned,
        (_, Event::Restore) => Phase::Restored,
        (p, _) => p,
    }
}

/// Should the firmware list be written back for this transition? (Always on Restore and Dead;
/// `Adopted` has nothing of ours on screen.)
pub fn needs_fw_list(p: Phase) -> bool { matches!(p, Phase::Proving | Phase::Owned) }

/// A flip may be refused (and the caller falls back to the copy path) in these phases.
pub fn flip_allowed(p: Phase) -> bool { p != Phase::Dead }
