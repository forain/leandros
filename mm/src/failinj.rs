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

/// `mm.failinj=2` at boot (test only): the general heap gives the background page-cache task
/// ([`bg_enter`]..[`bg_leave`]) nothing at all (checked in `GlobalAlloc::alloc`, so infallible
/// allocations count too); only its reserve is left. `3`: in addition the write-back buffers of EVERY
/// task (fsync, msync, sync, umount, ...) are refused, so each of them must use its fixed small batch.
static BG_ALL: AtomicBool = AtomicBool::new(false);
static WB_ALL: AtomicBool = AtomicBool::new(false);
static BG_PID: AtomicUsize = AtomicUsize::new(0);
static BG_CUR: AtomicUsize = AtomicUsize::new(0);
/// Allocations refused to the background task / write-back buffers refused, since boot.
pub static BG_HITS: AtomicUsize = AtomicUsize::new(0);
pub static WB_HITS: AtomicUsize = AtomicUsize::new(0);
/// Allocations the reserve served for the background task (real shortage or injected).
pub static BG_RESERVE: AtomicUsize = AtomicUsize::new(0);
pub fn set_bg_all(on: bool) { BG_ALL.store(on, Relaxed); }
pub fn set_wb_all(on: bool) { WB_ALL.store(on, Relaxed); }

/// The calling kernel thread is the background page-cache task (`cur` tells the running task's pid: `mm`
/// sits below `sched`). Until [`bg_leave`] its heap allocations may use the reserve ([`bg_alloc`]).
pub fn bg_enter(cur: fn() -> u32) { BG_CUR.store(cur as usize, Relaxed); BG_PID.store(cur() as usize, core::sync::atomic::Ordering::Release); }
pub fn bg_leave() { BG_PID.store(0, Relaxed); }
#[inline(always)]
fn bg_task() -> bool {
    let pid = BG_PID.load(core::sync::atomic::Ordering::Acquire);
    pid != 0 && is_bg(pid)
}
#[cold]
#[inline(never)]
fn is_bg(pid: usize) -> bool {
    let f = BG_CUR.load(Relaxed);
    // An interrupt taken in the task's own `cond_resched` window runs with its pid but is not the task: it
    // keeps the hard-IRQ rule (atomic pool first), never the slab locks first.
    // SAFETY: `BG_CUR` holds a `fn() -> u32` stored before `BG_PID` was published.
    f != 0 && !crate::atomic_pool::in_irq_context() && unsafe { core::mem::transmute::<usize, fn() -> u32>(f) }() as usize == pid
}
/// Heap allocation of the background page-cache task (Linux PF_MEMALLOC): this task is what gives memory
/// back, so when the heap is empty it gets an object of the atomic pool (<= 4 KiB, returned by `dealloc`).
/// `None`: not that task, or the reserve cannot serve it either: the ordinary path decides.
/// `Some(null)`: injected failure the reserve could not cover.
#[inline(always)]
pub fn bg_alloc(size: usize, align: usize) -> Option<*mut u8> { if bg_task() { bg_alloc_slow(size, align) } else { None } }
#[cold]
#[inline(never)]
fn bg_alloc_slow(size: usize, align: usize) -> Option<*mut u8> {
    let inject = BG_ALL.load(Relaxed);
    if inject { BG_HITS.fetch_add(1, Relaxed); } else if let Some(p) = crate::slab::alloc(size) { return Some(p); }
    if let Some(p) = crate::atomic_pool::alloc(size, align) { BG_RESERVE.fetch_add(1, Relaxed); return Some(p); }
    if inject { Some(core::ptr::null_mut()) } else { None }
}
/// Should a write-back buffer be refused now (its caller then uses the fixed small batch)?
#[inline]
pub fn wb_fail() -> bool {
    let f = WB_ALL.load(Relaxed) || (BG_ALL.load(Relaxed) && bg_task());
    if f { WB_HITS.fetch_add(1, Relaxed); }
    f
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
