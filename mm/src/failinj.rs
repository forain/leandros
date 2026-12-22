//! Test-only fault injection for the fallible mm allocations (VMA table,
//! PageVec, written bitmap, split, fork, fault bounce buffer).
//!
//! Off unless the kernel boots with `mm.failinj=1`, which makes
//! `/proc/sys/vm/failnth` appear. Writing `N` (> 0) there arms a one-shot
//! failure of the N-th following mm allocation made while the writer's
//! address space is the current one; `0` disarms. Reading prints the
//! allocations left before the failure (0 = disarmed) and then the failures
//! fired so far per site, in the order of `NAMES` (heap = a global-allocator request of 64 KiB or more).
//! `N <site>` (a name of `NAMES`) counts and fails that site only.
//! Disarmed, each site costs one relaxed load of `ARMED`.

use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed};

pub const PAGEVEC: usize = 0;
pub const FORK: usize = 1;
pub const WRITTEN: usize = 2;
pub const SPLIT: usize = 3;
pub const BOUNCE: usize = 4;
pub const HEAP: usize = 5;
/// f2fs checkpoint: the tail buffer of `cp_prepare` (then the emergency commit runs).
pub const F2FS_TAIL: usize = 6;
/// f2fs emergency commit: a device write of a block of the pack tail fails (an I/O error, not an allocation).
pub const F2FS_TAIL_IO: usize = 7;
/// Fault read buffer: the fault-around window does not fit, one page must do.
pub const FAULT_WIN: usize = 8;
/// epoll_wait snapshot growth: the registrations / the kids of a nested instance.
pub const EPOLL: usize = 9;
pub const EPOLL_KIDS: usize = 10;
/// Network: a listener's table entry / a new UDP socket.
pub const NET_LISTEN: usize = 11;
pub const NET_UDP: usize = 12;
pub const NSITES: usize = 13;
const NAMES: [&[u8]; NSITES] = [b"pagevec", b"fork", b"written", b"split", b"bounce", b"heap", b"f2fstail", b"f2fstailio",
                                b"faultwin", b"epoll", b"epollkids", b"netlisten", b"netudp"];
/// The sites that count and fail when no site is named: the mm allocations. The others are armed by name only.
pub const ALL: usize = (1 << F2FS_TAIL) - 1;

/// Site index of a name in the control file (`N <site>` arms one site only).
pub fn site_by_name(s: &[u8]) -> Option<usize> {
    NAMES.iter().position(|n| *n == s)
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

/// The allocations left, then the failures per site.
pub fn status() -> [usize; NSITES + 1] {
    let mut s = [0usize; NSITES + 1];
    s[0] = if ARMED.load(Relaxed) { LEFT.load(Relaxed) } else { 0 };
    for i in 0..NSITES { s[i + 1] = FIRED[i].load(Relaxed); }
    s
}
