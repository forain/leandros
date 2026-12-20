//! Test-only fault injection for the fallible mm allocations (VMA table,
//! PageVec, written bitmap, split, fork, fault bounce buffer).
//!
//! Off unless the kernel boots with `mm.failinj=1`, which makes
//! `/proc/sys/vm/failnth` appear. Writing `N` (> 0) there arms a one-shot
//! failure of the N-th following mm allocation made while the writer's
//! address space is the current one; `0` disarms. Reading prints the
//! allocations left before the failure (0 = disarmed) and then the failures
//! fired so far per site: pagevec fork written split bounce heap (heap = a global-allocator request of 64 KiB or more).
//! `N <site>` (pagevec fork written split bounce heap) counts and fails that site only.
//! Disarmed, each site costs one relaxed load of `ARMED`.

use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed};

pub const PAGEVEC: usize = 0;
pub const FORK: usize = 1;
pub const WRITTEN: usize = 2;
pub const SPLIT: usize = 3;
pub const BOUNCE: usize = 4;
pub const HEAP: usize = 5;
pub const NSITES: usize = 6;
/// Every site counts and fails (the default when arming).
pub const ALL: usize = (1 << NSITES) - 1;

/// Site index of a name in the control file (`N <site>` arms one site only).
pub fn site_by_name(s: &[u8]) -> Option<usize> {
    [&b"pagevec"[..], b"fork", b"written", b"split", b"bounce", b"heap"].iter().position(|n| *n == s)
}

/// `mm.failinj=1` at boot: the control file exists.
pub static ENABLED: AtomicBool = AtomicBool::new(false);
static ARMED: AtomicBool = AtomicBool::new(false);
static ROOT: AtomicUsize = AtomicUsize::new(0);
static MASK: AtomicUsize = AtomicUsize::new(ALL);
static LEFT: AtomicUsize = AtomicUsize::new(0);
static FIRED: [AtomicUsize; NSITES] = [const { AtomicUsize::new(0) }; NSITES];

/// Should the allocation at `site` fail now? Call right before it.
#[inline(always)]
pub fn fail(site: usize) -> bool { ARMED.load(Relaxed) && hit(site) }

#[cold]
#[inline(never)]
fn hit(site: usize) -> bool {
    if crate::paging::get_current_root() != ROOT.load(Relaxed) || MASK.load(Relaxed) & (1 << site) == 0 { return false; }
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
pub fn arm(root: usize, n: usize, mask: usize) {
    ARMED.store(false, Relaxed);
    MASK.store(mask, Relaxed);
    ROOT.store(root, Relaxed);
    LEFT.store(n, Relaxed);
    if n != 0 && root != 0 { ARMED.store(true, Relaxed); }
}

/// `left pagevec fork written split bounce heap`.
pub fn status() -> [usize; NSITES + 1] {
    let mut s = [0usize; NSITES + 1];
    s[0] = if ARMED.load(Relaxed) { LEFT.load(Relaxed) } else { 0 };
    for i in 0..NSITES { s[i + 1] = FIRED[i].load(Relaxed); }
    s
}
