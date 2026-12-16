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
#[track_caller]
pub fn lock<T>(m: &spin::Mutex<T>, id: usize) -> spin::MutexGuard<'_, T> {
    if !ON.load(Relaxed) { return m.lock(); }
    if let Some(g) = m.try_lock() { return g; }
    let t0 = crate::paging::tlbstat::now_ns();
    let g = m.lock();
    CONT[id].fetch_add(1, Relaxed);
    CONT_NS[id].fetch_add(crate::paging::tlbstat::now_ns().saturating_sub(t0), Relaxed);
    g
}

// ── Per-stage timers of the cached file-fault / unmap / read paths (lane mmapprof) ──
//
// Same knob as above (`sched.prof=1`). Off, a stage hook is one relaxed load of
// `ON` and a not-taken branch. On, it reads the clock twice and adds to two
// global counters (profiling only; fine for single-thread A/B).

pub const S_FAULT: usize = 0;      // whole cached hit path of plan_user_page_fault
pub const S_LOOKUP: usize = 1;     // pagecache::lookup (first page), incl. its ref inc
pub const S_LOOKUP_RUN: usize = 2; // pagecache::lookup_run, incl. ref inc_many
pub const S_CACHE_HOLD: usize = 3; // CACHE lock held time inside lookup/lookup_run
pub const S_REF_INC: usize = 4;    // pageref inc/inc_many (wait + hold of PAGE_REFS)
pub const S_INSTALL: usize = 5;    // install_cached per page (map + bookkeeping)
pub const S_MAP: usize = 6;        // map_page (PTE walk + write + barrier) per page
pub const S_UNREF: usize = 7;      // pageref unref_or_free per page (unmap/zap/exit)
pub const S_PIN_RUN: usize = 8;    // pagecache::pin_run (read pin path), per call
pub const S_READ_COPY: usize = 9;  // pagecache::read_copy (read(2) hit path), per call
pub const S_REF_DEC: usize = 10;   // pageref::dec per page
pub const NS: usize = 11;
pub static SNAMES: [&str; NS] = ["fault", "lookup", "lookup_run", "cache_hold", "ref_inc",
    "install", "map", "unref", "pin_run", "read_copy", "ref_dec"];
pub static SN: [AtomicU64; NS] = [const { AtomicU64::new(0) }; NS];
pub static SNS: [AtomicU64; NS] = [const { AtomicU64::new(0) }; NS];
/// Pages covered by the stage (calls for per-page stages, frames for run stages).
pub static SPAGES: [AtomicU64; NS] = [const { AtomicU64::new(0) }; NS];
/// PAGE_REFS and CACHE acquisitions while profiling.
pub static ACQ_PAGE_REFS: AtomicU64 = AtomicU64::new(0);

/// Start a stage: the clock, or 0 when profiling is off.
#[inline(always)]
pub fn t0() -> u64 {
    if ON.load(Relaxed) { crate::paging::tlbstat::now_ns() | 1 } else { 0 }
}

/// End a stage started with [`t0`] that covered `pages` pages.
#[inline(always)]
pub fn done(id: usize, t: u64, pages: usize) {
    if t == 0 { return; }
    let d = (crate::paging::tlbstat::now_ns() | 1).saturating_sub(t);
    SN[id].fetch_add(1, Relaxed);
    SNS[id].fetch_add(d, Relaxed);
    SPAGES[id].fetch_add(pages as u64, Relaxed);
}
/// mmapmt lane: per-segment ns counters (temporary instrumentation).
pub static SEG: [AtomicU64; 16] = [const { AtomicU64::new(0) }; 16];
#[inline] pub fn t() -> u64 { if ON.load(Relaxed) { crate::paging::tlbstat::now_ns() } else { 0 } }
#[inline] pub fn seg(i: usize, t0: u64) { if t0 != 0 { SEG[i].fetch_add(crate::paging::tlbstat::now_ns().saturating_sub(t0), Relaxed); } }
