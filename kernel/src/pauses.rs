//! Waits measured without the pauses of the whole virtual machine (or of the CPU that held the lock), for the time limits of
//! ktest.rs. A pause is a gap in the clock while interrupts are masked: nothing of this kernel can have run in between, so the host
//! did not run the CPU. Pure code, also compiled by sched/edge-tests.
use alloc::vec::Vec;

/// From and to, in ns.
pub type Span = (u64, u64);

/// Spans that overlap or touch become one; the result is in order.
pub fn joined(mut v: Vec<Span>) -> Vec<Span> {
    v.sort_unstable();
    let mut out: Vec<Span> = Vec::with_capacity(v.len());   // bounded: a test's five lists of 2048 at most
    for (a, b) in v {
        match out.last_mut() {
            Some(l) if a <= l.1 => l.1 = l.1.max(b),
            _ => out.push((a, b)),
        }
    }
    out
}

/// The length of `wait` without the parts that lie in `pauses` (from `joined`).
pub fn without(wait: Span, pauses: &[Span]) -> u64 {
    let lost: u64 = pauses.iter().map(|p| p.1.min(wait.1).saturating_sub(p.0.max(wait.0))).sum();
    wait.1.saturating_sub(wait.0).saturating_sub(lost)
}

/// The longest wait, each without its pauses.
pub fn longest(waits: &[Span], pauses: Vec<Span>) -> u64 {
    let pauses = joined(pauses);
    waits.iter().map(|w| without(*w, &pauses)).max().unwrap_or(0)
}
