//! Test-only fault injection for the fallible mm allocations (VMA table,
//! PageVec, written bitmap, split, fork, fault bounce buffer).
//!
//! Off unless the kernel boots with `mm.failinj=1`, which makes
//! `/proc/sys/vm/failnth` appear. Writing `N` (> 0) there arms a one-shot
//! failure of the N-th following mm allocation made while the writer's
//! address space is the current one; `0` disarms. Reading prints the
//! allocations left before the failure (0 = disarmed) and then the failures
//! fired so far per site, in the order of `NAMES` (heap = a global-allocator request of 64 KiB or more).
//! `N <site>` (a name of `NAMES`) counts and fails that site only; `N+ <site>` fails the N-th and every later one until disarmed.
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
/// f2fs write batch: its list of pieces cannot grow.
pub const F2FS_WB: usize = 13;
/// Block write batch (`drivers::batch`): one of its tables cannot grow.
pub const BLK_BATCH: usize = 14;
/// Descriptor tables: a chunk or the list of chunks, the lists fork and unshare make of a table, and the socket and epoll tables.
pub const FDTAB: usize = 15;
/// A copy from user memory with a lock held (`sched::uaccess::copy_raw_nofault`) meets an absent page.
pub const UACCESS: usize = 16;
/// A page of a cached file stays in the hands of another filler (a writer's `pin_run` finds it busy).
pub const PGBUSY: usize = 17;
/// The queue entry of frames whose TLB flush is not acknowledged yet (`vmm::free_after_flush`).
pub const DEFER: usize = 18;
/// A list of the frames an unmap takes out cannot grow (`vmm::Gone`).
pub const UNMAP_LIST: usize = 19;
/// f2fs: a read of a metadata block fails (an I/O error), on the volume mounted last under /mnt/.
pub const F2FS_META: usize = 20;
/// f2fs: a read of a file's data block fails (an I/O error), same volume.
pub const F2FS_DATA: usize = 21;
/// f2fs journal replay at mount: a write home, or the flush after them, fails (an I/O error), same volume.
pub const F2FS_HOME: usize = 22;
/// f2fs: the checksum of an inode read from the disk does not match, same volume.
pub const F2FS_ICSUM: usize = 23;
/// f2fs: the write-back of a dirty page of a file fails (an I/O error), same volume.
pub const F2FS_WBIO: usize = 24;
/// Nothing fails: a store to a clean page of a shared mapping stands still for 200 ms between the file system's permission and the
/// page being dirty, with its address space held (`vmm::mkwrite_gate`).
pub const MKW_STALL: usize = 25;
/// f2fs: the write-back of page 5 of a file fails (an I/O error), same volume.
pub const F2FS_WBPAGE: usize = 26;
/// Nothing fails: fork's copy of a large address space is begun anew, up to three times, as if somebody had used the address space
/// between two parts of it (`sched::clone`).
pub const FORK_REDO: usize = 27;
/// The store of a child's number into its own copy of the memory (CLONE_CHILD_SETTID) finds no memory for the page.
pub const CHILD_TID: usize = 28;
pub const NSITES: usize = 29;
const NAMES: [&[u8]; NSITES] = [b"pagevec", b"fork", b"written", b"split", b"bounce", b"heap", b"f2fstail", b"f2fstailio",
                                b"faultwin", b"epoll", b"epollkids", b"netlisten", b"netudp", b"f2fswb", b"blkbatch", b"fdtab", b"uaccess", b"pgbusy", b"defer", b"unmaplist",
                                b"f2fsmeta", b"f2fsdata", b"f2fshome", b"f2fsicsum", b"f2fswbio", b"mkwstall", b"f2fswbpage", b"forkredo", b"childtid"];
/// The sites that count and fail when no site is named: the mm allocations. The others are armed by name only.
pub const ALL: usize = (1 << F2FS_TAIL) - 1;

/// Site index of a name in the control file (`N <site>` arms one site only).
pub fn site_by_name(s: &[u8]) -> Option<usize> {
    NAMES.iter().position(|n| *n == s)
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
static STICKY: AtomicBool = AtomicBool::new(false);
static ROOT: AtomicUsize = AtomicUsize::new(0);
static MASK: AtomicUsize = AtomicUsize::new(ALL);
static LEFT: AtomicUsize = AtomicUsize::new(0);
static FIRED: [AtomicUsize; NSITES] = [const { AtomicUsize::new(0) }; NSITES];

/// Host tests inject nothing (and have no address space to ask for).
#[cfg(test)]
pub fn fail(_site: usize) -> bool { false }

/// Should the allocation at `site` fail now? Call right before it.
#[cfg(not(test))]
#[inline(always)]
pub fn fail(site: usize) -> bool { ARMED.load(Relaxed) && hit(site) }

#[cfg(not(test))]
#[cold]
#[inline(never)]
fn hit(site: usize) -> bool {
    if crate::paging::get_current_root() != ROOT.load(Relaxed) || MASK.load(Relaxed) & (1 << site) == 0 { return false; }
    match LEFT.fetch_update(Relaxed, Relaxed, |l| l.checked_sub(1)) {
        Ok(1) => {
            if STICKY.load(Relaxed) { LEFT.store(1, Relaxed); } else { ARMED.store(false, Relaxed); }
            FIRED[site % NSITES].fetch_add(1, Relaxed);
            true
        }
        _ => false,
    }
}

/// Arm (`n` > 0) for the address space rooted at `root`, or disarm (`n` = 0).
/// `sticky`: every allocation from the N-th on fails, not only that one.
pub fn arm(root: usize, n: usize, mask: usize, sticky: bool) {
    ARMED.store(false, Relaxed);
    STICKY.store(sticky, Relaxed);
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
