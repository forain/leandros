//! Memory limit of a cgroup (cgroup v2 `memory.max`, `memory.current`, `memory.peak`, `memory.events`): which cgroup each user
//! page was allocated for, and how much each holds. Off unless booted with `memcg=1`.
//!
//! Charged are the pages that page faults and populated mappings give a process (anonymous memory and copies of private
//! pages), once, to the cgroup of the task that allocated them, until they are freed; moving the process moves no charge, as
//! in Linux. Not charged: page cache, tmpfs and shared memory, sockets, page tables, kernel stacks.
//!
//! Everything here is atomic: charges are made with an address space locked, releases come from any context.

use core::sync::atomic::{AtomicPtr, AtomicU16, AtomicU32, AtomicUsize, Ordering::*};
use crate::buddy::{self, PAGE_SIZE};

/// Number of cgroups (`sched::cgroup::CG_MAX`). Node 0, the root, is neither charged nor limited.
pub const NODES: usize = 1024;

/// One `u16` per frame: the cgroup it is charged to, 0 for none. The base is 0 while accounting is off.
static TAGS: AtomicUsize = AtomicUsize::new(0);
static FRAMES: AtomicUsize = AtomicUsize::new(0);

/// Pages charged to the node and its descendants, the most there ever were, and the limit.
static USED: [AtomicUsize; NODES] = [const { AtomicUsize::new(0) }; NODES];
static PEAK: [AtomicUsize; NODES] = [const { AtomicUsize::new(0) }; NODES];
static MAX: [AtomicUsize; NODES] = [const { AtomicUsize::new(usize::MAX) }; NODES];
static PARENT: [AtomicU16; NODES] = [const { AtomicU16::new(0) }; NODES];
/// `memory.events`: `max` (a charge met the limit), `oom`, `oom_kill`.
static EV: [[AtomicU32; 3]; NODES] = [const { [const { AtomicU32::new(0) }; 3] }; NODES];
pub const EV_MAX: usize = 0;
pub const EV_OOM: usize = 1;
pub const EV_OOM_KILL: usize = 2;

pub struct Hooks {
    /// The cgroup of the running task.
    pub current: fn() -> u16,
    /// The running task is being killed: it may pass the limit to get to its end.
    pub dying: fn() -> bool,
    /// The limit of this node refused the running task a page. 0: forget that.
    pub refused: fn(u16),
}
static HOOKS: AtomicPtr<Hooks> = AtomicPtr::new(core::ptr::null_mut());

#[inline(always)]
pub fn on() -> bool { TAGS.load(Relaxed) != 0 }

/// Switch the accounting on, once at boot. False: no memory for the table (2 bytes per frame).
pub fn init(h: &'static Hooks) -> bool {
    let n = buddy::phys_end() / PAGE_SIZE;
    if n == 0 || on() { return false; }
    let order = (n * 2).div_ceil(PAGE_SIZE).next_power_of_two().trailing_zeros() as usize;
    if order >= buddy::MAX_ORDER { return false; }
    let Some(phys) = buddy::alloc(order) else { return false };
    let base = crate::phys_to_virt(phys);
    // SAFETY: the block is ours and large enough for `n` entries.
    unsafe { core::ptr::write_bytes(base as *mut u8, 0, n * 2); }
    HOOKS.store(h as *const _ as *mut _, Release);
    FRAMES.store(n, Relaxed);
    TAGS.store(base, Release);
    true
}

fn tag(frame: usize) -> Option<&'static AtomicU16> {
    let base = TAGS.load(Acquire);
    // SAFETY: `FRAMES` entries were allocated at `base` and are never freed.
    if base == 0 || frame >= FRAMES.load(Relaxed) { None } else { Some(unsafe { &*((base + frame * 2) as *const AtomicU16) }) }
}

fn parent(n: usize) -> usize { PARENT[n].load(Acquire) as usize % NODES }

fn sub(n: usize, pages: usize) { let _ = USED[n].fetch_update(AcqRel, Relaxed, |v| Some(v.saturating_sub(pages))); }

/// Charge `pages` to `cg` and its ancestors. `Err(node)`: the limit of `node` does not allow it and nothing is charged.
fn charge(cg: usize, pages: usize, force: bool) -> Result<(), usize> {
    let mut a = cg;
    while a != 0 {
        let now = USED[a].fetch_add(pages, AcqRel) + pages;
        if !force && now > MAX[a].load(Acquire) {
            let mut b = cg;
            loop {
                sub(b, pages);
                if b == a { return Err(a); }
                b = parent(b);
            }
        }
        PEAK[a].fetch_max(now, Relaxed);
        a = parent(a);
    }
    Ok(())
}

fn uncharge(cg: usize, pages: usize) {
    let mut a = cg;
    while a != 0 { sub(a, pages); a = parent(a); }
}

/// Take a block of `2^order` user pages with `get`, charged to the running task's cgroup. None: `get` had none, or the limit
/// refuses it. A block larger than a page is an attempt the caller falls back from: its refusal is no event.
#[inline]
pub fn alloc(order: usize, get: impl FnOnce() -> Option<usize>) -> Option<usize> {
    if !on() { return get(); }
    alloc_charged(order, get)
}

#[inline(never)]
fn alloc_charged(order: usize, get: impl FnOnce() -> Option<usize>) -> Option<usize> {
    let h = HOOKS.load(Acquire);
    if h.is_null() { return get(); }
    // SAFETY: set once, to a static.
    let h = unsafe { &*h };
    let cg = (h.current)() as usize % NODES;
    if cg == 0 { return get(); }
    let n = 1usize << order;
    if let Err(full) = charge(cg, n, false) {
        if order != 0 { return None; }
        EV[full][EV_MAX].fetch_add(1, Relaxed);
        if !(h.dying)() { (h.refused)(full as u16); return None; }
        let _ = charge(cg, n, true);
    }
    let Some(p) = get() else { uncharge(cg, n); return None };
    for i in 0..n { if let Some(t) = tag(p / PAGE_SIZE + i) { t.store(cg as u16, Release); } }
    Some(p)
}

/// The block at `addr` goes back to the page allocator: whoever was charged for its pages is no longer.
#[inline(always)]
pub(crate) fn release(addr: usize, order: usize) { if on() { release_tags(addr / PAGE_SIZE, 1 << order); } }

#[inline(never)]
fn release_tags(first: usize, n: usize) {
    let (mut cg, mut run) = (0usize, 0usize);
    for f in first..first + n {
        let Some(t) = tag(f) else { break };
        let v = if t.load(Relaxed) == 0 { 0 } else { t.swap(0, AcqRel) as usize % NODES };
        if v != cg && run != 0 { uncharge(cg, run); run = 0; }
        cg = v;
        if v != 0 { run += 1; }
    }
    if run != 0 { uncharge(cg, run); }
}

/// A cgroup is created below `parent`.
pub fn node_new(cg: u16, parent: u16) {
    let c = cg as usize % NODES;
    USED[c].store(0, Release);
    PEAK[c].store(0, Release);
    MAX[c].store(usize::MAX, Release);
    for e in &EV[c] { e.store(0, Release); }
    PARENT[c].store(parent, Release);
}

/// A cgroup without tasks and children is removed: what is still charged to it (pages its processes shared with others) is
/// charged to its parent alone from now on. Walks the whole table when there is such a page: call without a lock.
pub fn node_gone(cg: u16) {
    let c = cg as usize % NODES;
    if !on() || c == 0 || USED[c].load(Acquire) == 0 { return; }
    let p = PARENT[c].load(Acquire);
    for f in 0..FRAMES.load(Relaxed) {
        // 8 million frames in a machine with 32 GiB.
        if f % 32768 == 32767 { crate::vmm::teardown_resched(); }
        let Some(t) = tag(f) else { break };
        // The ancestors have the page in their sums already.
        if t.load(Relaxed) == cg && t.compare_exchange(cg, p, AcqRel, Relaxed).is_ok() { sub(c, 1); }
    }
}

/// Is nothing charged to this node, which belongs to no cgroup? After [`node_gone`] a release that read the old tag may still
/// have to subtract its pages: the node is not used again before that.
pub fn node_idle(cg: u16) -> bool { !on() || USED[cg as usize % NODES].load(Acquire) == 0 }

/// The failure of a refused page was passed on as an error: no page fault will ask which limit it was.
pub fn forget_refusal() {
    if !on() { return; }
    let h = HOOKS.load(Acquire);
    // SAFETY: set once, to a static.
    if !h.is_null() { unsafe { ((*h).refused)(0) } }
}

pub fn used(cg: u16) -> usize { USED[cg as usize % NODES].load(Acquire) }
pub fn peak(cg: u16) -> usize { PEAK[cg as usize % NODES].load(Acquire) }
/// The limit in pages, `usize::MAX` for none.
pub fn max(cg: u16) -> usize { MAX[cg as usize % NODES].load(Acquire) }
pub fn set_max(cg: u16, pages: usize) { if cg != 0 { MAX[cg as usize % NODES].store(pages, Release); } }
pub fn event(cg: u16, which: usize) -> u32 { EV[cg as usize % NODES][which].load(Relaxed) }
pub fn count(cg: u16, which: usize) { EV[cg as usize % NODES][which].fetch_add(1, Relaxed); }
/// No room for one more page in `cg` itself.
pub fn full(cg: u16) -> bool { cg != 0 && used(cg) >= max(cg) }
