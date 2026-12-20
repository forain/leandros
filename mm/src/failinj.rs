//! Test-only fault injection for the fallible mm allocations (VMA table,
//! PageVec, written bitmap, split, fork, fault bounce buffer).
//!
//! Off unless the kernel boots with `mm.failinj=1`, which makes
//! `/proc/sys/vm/failnth` appear. Writing `N` (> 0) there arms a one-shot
//! failure of the N-th following mm allocation made while the writer's
//! address space is the current one; `0` disarms. Reading prints the
//! allocations left before the failure (0 = disarmed) and then the failures
//! fired so far per site: pagevec fork written split bounce.
//! Disarmed, each site costs one relaxed load of `ARMED`.

use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed};

pub const PAGEVEC: usize = 0;
pub const FORK: usize = 1;
pub const WRITTEN: usize = 2;
pub const SPLIT: usize = 3;
pub const BOUNCE: usize = 4;
pub const NSITES: usize = 5;

/// `mm.failinj=2` at boot (test only): every fallible allocation of the background page-cache task
/// ([`bg_enter`]..[`bg_leave`]) fails, so the task must make progress with no memory at all.
static BG_ALL: AtomicBool = AtomicBool::new(false);
static BG_ACTIVE: AtomicBool = AtomicBool::new(false);
static BG_ROOT: AtomicUsize = AtomicUsize::new(0);
pub fn set_bg_all(on: bool) { BG_ALL.store(on, Relaxed); }
pub fn bg_enter() { if BG_ALL.load(Relaxed) { BG_ROOT.store(crate::paging::get_current_root(), Relaxed); BG_ACTIVE.store(true, Relaxed); } }
pub fn bg_leave() { BG_ACTIVE.store(false, Relaxed); }
/// Should this background-task allocation fail now?
#[inline(always)]
pub fn bg_fail() -> bool { BG_ALL.load(Relaxed) && BG_ACTIVE.load(Relaxed) && crate::paging::get_current_root() == BG_ROOT.load(Relaxed) }

/// `mm.failinj=1` at boot: the control file exists.
pub static ENABLED: AtomicBool = AtomicBool::new(false);
static ARMED: AtomicBool = AtomicBool::new(false);
static ROOT: AtomicUsize = AtomicUsize::new(0);
static LEFT: AtomicUsize = AtomicUsize::new(0);
static FIRED: [AtomicUsize; NSITES] = [const { AtomicUsize::new(0) }; NSITES];

/// Should the allocation at `site` fail now? Call right before it.
#[inline(always)]
pub fn fail(site: usize) -> bool { ARMED.load(Relaxed) && hit(site) }

#[cold]
#[inline(never)]
fn hit(site: usize) -> bool {
    if crate::paging::get_current_root() != ROOT.load(Relaxed) { return false; }
    match LEFT.fetch_update(Relaxed, Relaxed, |l| l.checked_sub(1)) {
        Ok(1) => {
            ARMED.store(false, Relaxed);
            FIRED[site % NSITES].fetch_add(1, Relaxed);
            true
        }
        _ => false,
    }
}

/// Arm (`n` > 0) for the address space rooted at `root`, or disarm (`n` = 0).
pub fn arm(root: usize, n: usize) {
    ARMED.store(false, Relaxed);
    ROOT.store(root, Relaxed);
    LEFT.store(n, Relaxed);
    if n != 0 && root != 0 { ARMED.store(true, Relaxed); }
}

/// `left pagevec fork written split bounce`.
pub fn status() -> [usize; NSITES + 1] {
    let mut s = [0usize; NSITES + 1];
    s[0] = if ARMED.load(Relaxed) { LEFT.load(Relaxed) } else { 0 };
    for i in 0..NSITES { s[i + 1] = FIRED[i].load(Relaxed); }
    s
}
