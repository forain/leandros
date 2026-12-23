//! Watch over the KVM pvclock records after start-up (pure logic; `pvclock.rs` feeds it).
//!
//! `pvclock::sync_ap` puts all TSCs on one timeline once. A live migration or a host suspend may
//! take that away: the new host does not call its clock stable, or restores the vCPUs' TSCs apart
//! from each other. The host then rewrites every vCPU's record, so the BSP sees it in memory. While
//! it lasts the kernel clock is clamped and user mode does not read the TSC (`tsc_coherent`).
//!
//! Tests: `arch/x86_64/pvwatch-tests` includes this file.

/// `PVCLOCK_TSC_STABLE_BIT`.
pub const FLAG_STABLE: u8 = 1;

/// A consistent copy of one vCPU's record.
#[derive(Clone, Copy)]
pub struct Snap { pub ts: u64, pub st: u64, pub mul: u32, pub shift: i8, pub flags: u8, pub ver: u32 }

/// TSC cycles for a signed nanosecond span at this record's scale (inverse of
/// `ns = ((cycles << shift) * mul) >> 32`).
pub fn ns_to_cycles(ns: i128, s: &Snap) -> i128 {
    if s.mul == 0 { return 0; }
    let c = (ns << 32) / s.mul as i128;
    if s.shift >= 0 { c >> s.shift } else { c << (-(s.shift as i32)) }
}

/// `tsc(cpu0) - tsc(cpu i)` at one instant, in cycles.
pub fn delta(s0: &Snap, si: &Snap) -> i64 {
    let d = (s0.ts.wrapping_sub(si.ts) as i64) as i128
        + ns_to_cycles(si.st.wrapping_sub(s0.st) as i64 as i128, s0);
    d.clamp(i64::MIN as i128, i64::MAX as i128) as i64
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Verdict {
    Coherent,
    /// Two CPUs' TSCs are further apart than the limit.
    Skewed,
    /// The host does not promise one clock for all vCPUs any more.
    Unstable,
}

/// Judge one CPU's record against the BSP's.
pub fn judge(s0: &Snap, si: &Snap, limit_cycles: u64) -> Verdict {
    if s0.flags & si.flags & FLAG_STABLE == 0 { return Verdict::Unstable; }
    if delta(s0, si).unsigned_abs() > limit_cycles { Verdict::Skewed } else { Verdict::Coherent }
}

/// The TSC rate the host states now is more than 1/2000 away from the one at start-up. Smaller steps
/// are the host measuring its own TSC anew (KVM scales the guest's only beyond 250 ppm).
pub fn rate_changed(boot: (u32, i8), now: (u32, i8)) -> bool {
    // ns per cycle, times 2^64: |shift| <= 31 in practice, anything else is no valid record.
    let r = |(m, s): (u32, i8)| if (-31..=31).contains(&s) { (m as u128) << (32 + s as i32) } else { 0 };
    let (a, b) = (r(boot), r(now));
    a != 0 && b != 0 && a.abs_diff(b) > a / 2000
}

/// Skewed checks in a row that count: the host rewrites the records one after the other, so one
/// check can see an old one next to a new one.
pub const BAD: u8 = 3;
/// Coherent checks in a row that end a degraded phase, at the earliest (see `Watch::step`).
pub const GOOD: u8 = 30;

pub struct Watch { bad: u8, good: u8, degraded: bool }

impl Watch {
    pub const fn new() -> Self { Watch { bad: 0, good: 0, degraded: false } }

    /// One check (about once a second). `Some(degraded)` when the state changes. `passed`: has the plain clock gone past
    /// everything the clamped one has returned? Before that the phase does not end, or time would step back.
    pub fn step(&mut self, v: Verdict, passed: impl FnOnce() -> bool) -> Option<bool> {
        if v == Verdict::Coherent {
            self.bad = 0;
            if !self.degraded { return None; }
            self.good = (self.good + 1).min(GOOD);
            if self.good < GOOD || !passed() { return None; }
            self.degraded = false;
            return Some(false);
        }
        self.good = 0;
        if self.degraded { return None; }
        self.bad += 1;
        if v == Verdict::Skewed && self.bad < BAD { return None; }
        self.bad = 0;
        self.degraded = true;
        Some(true)
    }
}
