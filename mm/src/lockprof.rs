//! Contention counters for the memory manager's global locks (lane lockprof).
//!
//! Off by default (`sched.prof=1` turns it on through `sched::prof`). Off, a
//! [`lock`] is the plain `Mutex::lock` plus one relaxed load. On, it first
//! tries the lock and only a failed try is counted and timed, so the
//! uncontended path adds no shared-cache-line write.

use core::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};

pub static ON: AtomicBool = AtomicBool::new(false);

pub const FREE_LISTS: usize = 0;
pub const PAGE_REFS: usize = 1;
pub const COW_LOCK: usize = 2;
pub const N: usize = 3;
pub static NAMES: [&str; N] = ["BUDDY_FREE_LISTS", "PAGE_REFS", "COW_LOCK"];
pub static CONT: [AtomicU64; N] = [const { AtomicU64::new(0) }; N];
pub static CONT_NS: [AtomicU64; N] = [const { AtomicU64::new(0) }; N];

#[inline]
pub fn lock<T>(m: &spin::Mutex<T>, id: usize) -> spin::MutexGuard<'_, T> {
    if !ON.load(Relaxed) { return m.lock(); }
    if let Some(g) = m.try_lock() { return g; }
    let t0 = crate::paging::tlbstat::now_ns();
    let g = m.lock();
    CONT[id].fetch_add(1, Relaxed);
    CONT_NS[id].fetch_add(crate::paging::tlbstat::now_ns().saturating_sub(t0), Relaxed);
    g
}

/// mmapmt lane: per-segment ns counters (temporary instrumentation).
pub static SEG: [AtomicU64; 16] = [const { AtomicU64::new(0) }; 16];
#[inline] pub fn t() -> u64 { if ON.load(Relaxed) { crate::paging::tlbstat::now_ns() } else { 0 } }
#[inline] pub fn seg(i: usize, t0: u64) { if t0 != 0 { SEG[i].fetch_add(crate::paging::tlbstat::now_ns().saturating_sub(t0), Relaxed); } }
