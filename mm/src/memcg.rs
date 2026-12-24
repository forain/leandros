//! Memory limit of a cgroup (cgroup v2 `memory.max`, `memory.current`, `memory.peak`, `memory.events`): which cgroup each user
//! page was allocated for, and how much each holds. Off unless booted with `memcg=1`.
//!
//! Charged are the pages that page faults and populated mappings give a process (anonymous memory and copies of private
//! pages), shared memory (tmpfs, memfd, shared anonymous and System V), the page cache and page tables, once, to the cgroup of the task that
//! allocated them, until they are freed; moving the process moves no charge, as in Linux. What kind of page it is goes to
//! `memory.stat`. At the limit clean cache pages of the cgroup go first, then changed ones are written back, then the OOM killer
//! runs. Not charged: socket buffers (`net.maxmem_mb` limits those of the whole machine), kernel stacks and other kernel memory.
//!
//! Everything here is atomic: charges are made with an address space locked, releases come from any context.

use core::sync::atomic::{AtomicPtr, AtomicU16, AtomicU32, AtomicUsize, Ordering::*};
use crate::buddy::{self, PAGE_SIZE};

/// Number of cgroups (`sched::cgroup::CG_MAX`). Node 0, the root, is neither charged nor limited.
pub const NODES: usize = 1024;

/// What a charged page is used for, in the upper bits of its tag.
pub const ANON: usize = 0;
pub const FILE: usize = 1;
pub const SHMEM: usize = 2;
/// Page tables of a process, its root included.
pub const TABLE: usize = 3;
pub const KINDS: usize = 4;
const KIND_SHIFT: u32 = 10;
const _: () = assert!(NODES == 1 << KIND_SHIFT);
fn cg_of(tag: u16) -> usize { tag as usize % NODES }
fn kind_of(tag: u16) -> usize { (tag as usize >> KIND_SHIFT).min(KINDS - 1) }

/// One `u16` per frame: the cgroup it is charged to and the kind, 0 for none. The base is 0 while accounting is off.
static TAGS: AtomicUsize = AtomicUsize::new(0);
static FRAMES: AtomicUsize = AtomicUsize::new(0);

/// Pages charged to the node and its descendants, the most there ever were, and the limit.
static USED: [AtomicUsize; NODES] = [const { AtomicUsize::new(0) }; NODES];
/// Pages of each kind charged to the node itself, without its descendants.
static LOCAL: [[AtomicUsize; KINDS]; NODES] = [const { [const { AtomicUsize::new(0) }; KINDS] }; NODES];
static PEAK: [AtomicUsize; NODES] = [const { AtomicUsize::new(0) }; NODES];
static MAX: [AtomicUsize; NODES] = [const { AtomicUsize::new(usize::MAX) }; NODES];
static PARENT: [AtomicU16; NODES] = [const { AtomicU16::new(0) }; NODES];
/// `memory.events`: `max` (a charge met the limit), `oom`, `oom_kill`.
static EV: [[AtomicU32; 3]; NODES] = [const { [const { AtomicU32::new(0) }; 3] }; NODES];
/// Changed page-cache pages of the node and its descendants that were written back; node 0 counts those of the whole machine.
static WRITTEN: [AtomicUsize; NODES] = [const { AtomicUsize::new(0) }; NODES];
/// Pages that may still go into the cache of the node before [`make_cache_room`] looks through it again.
static DRY: [AtomicUsize; NODES] = [const { AtomicUsize::new(0) }; NODES];
const DRY_SKIP: usize = 1024;
pub const EV_MAX: usize = 0;
pub const EV_OOM: usize = 1;
pub const EV_OOM_KILL: usize = 2;

pub struct Hooks {
    /// The cgroup of the running task.
    pub current: fn() -> u16,
    /// The running task is being killed: it may pass the limit to get to its end.
    pub dying: fn() -> bool,
    /// The limit of this node refused the running task a page, and the retry needs room for so many. Node 0: forget that.
    pub refused: fn(u16, usize),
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

fn less(c: &AtomicUsize, pages: usize) { let _ = c.fetch_update(AcqRel, Relaxed, |v| Some(v.saturating_sub(pages))); }
fn sub(n: usize, pages: usize) { less(&USED[n], pages); }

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
pub fn alloc(order: usize, get: impl FnOnce() -> Option<usize>) -> Option<usize> { alloc_kind(ANON, order, get) }

/// [`alloc`] for a page of another kind.
#[inline]
pub fn alloc_kind(kind: usize, order: usize, get: impl FnOnce() -> Option<usize>) -> Option<usize> {
    if !on() { return get(); }
    alloc_charged(kind, order, get)
}

/// A page for a page table; one of a process (`user`) is charged. Refused like any page: the fault or call that needed it fails.
#[inline]
#[track_caller]
pub fn alloc_table(user: bool) -> Option<usize> {
    if !user || !on() { return buddy::alloc_user(0); }
    alloc_charged(TABLE, 0, || buddy::alloc_user(0))
}

fn hooks() -> Option<&'static Hooks> {
    let h = HOOKS.load(Acquire);
    // SAFETY: set once, to a static.
    if h.is_null() { None } else { Some(unsafe { &*h }) }
}

/// Room without which the retry of an access that was refused a page of `kind` fails again. A page fault takes the page first; without
/// a page table for it, it gives the page back. So there is room for one page then, and never for both.
fn retry_needs(kind: usize) -> usize { if kind == TABLE { 2 } else { 1 } }

/// Charge one page the limit of `full` just refused. False: it stays refused, and the task remembers by whom.
fn last_page(h: &Hooks, cg: usize, full: usize, kind: usize) -> bool {
    EV[full][EV_MAX].fetch_add(1, Relaxed);
    if !(h.dying)() { (h.refused)(full as u16, retry_needs(kind)); return false; }
    let _ = charge(cg, 1, true);
    true
}

/// `pages` pages at `phys`, charged before, are `cg`'s.
fn set_tags(phys: usize, pages: usize, cg: usize, kind: usize) {
    LOCAL[cg][kind].fetch_add(pages, AcqRel);
    let v = cg as u16 | (kind as u16) << KIND_SHIFT;
    for i in 0..pages { if let Some(t) = tag(phys / PAGE_SIZE + i) { t.store(v, Release); } }
}

#[inline(never)]
fn alloc_charged(kind: usize, order: usize, get: impl FnOnce() -> Option<usize>) -> Option<usize> {
    let Some(h) = hooks() else { return get() };
    let cg = (h.current)() as usize % NODES;
    if cg == 0 { return get(); }
    let n = 1usize << order;
    if let Err(full) = charge(cg, n, false) {
        if order != 0 || !last_page(h, cg, full, kind) { return None; }
    }
    let Some(p) = get() else { uncharge(cg, n); return None };
    set_tags(p, n, cg, kind);
    Some(p)
}

/// Take a run of up to `want` page-cache pages with `get` (asked for a number of pages, it answers the address and how many it
/// got), charged to the running task's cgroup: as many as its limit has room for. (0, 0): none.
pub fn alloc_run(want: usize, get: impl FnOnce(usize) -> (usize, usize)) -> (usize, usize) {
    if !on() || want == 0 { return get(want); }
    let Some(h) = hooks() else { return get(want) };
    let cg = (h.current)() as usize % NODES;
    if cg == 0 { return get(want); }
    let mut n = want;
    while let Err(full) = charge(cg, n, false) {
        if n == 1 { if last_page(h, cg, full, FILE) { break; } return (0, 0); }
        n /= 2;
    }
    let (p, got) = get(n);
    let got = got.min(n);
    if got < n { uncharge(cg, n - got); }
    if got != 0 { set_tags(p, got, cg, FILE); }
    (p, got)
}

/// Before the running task puts `n` more pages into the page cache: if they would pass a limit, take clean pages of that cgroup
/// out. Normal context only, like `pagecache::make_room`. Looks at a bounded part of the cache, and after a look that found too
/// little not again for the next [`DRY_SKIP`] pages: the limit still refuses what has no room, and who waits then looks everywhere.
pub fn make_cache_room(n: usize) {
    if !on() { return; }
    let Some(h) = hooks() else { return };
    let mut a = (h.current)() as usize % NODES;
    while a != 0 {
        let (used, max) = (USED[a].load(Acquire), MAX[a].load(Acquire));
        if used.saturating_add(n) > max {
            if DRY[a].load(Relaxed) != 0 { less(&DRY[a], n); }
            else {
                let need = (used + n - max).min(1024);
                if stat(a as u16)[FILE] == 0 || crate::pagecache::reclaim_cgroup(a as u16, need + 32, 1 << 14) < need { DRY[a].store(DRY_SKIP, Relaxed); }
            }
        }
        a = parent(a);
    }
}

/// The cache of `cg` gave pages back: [`make_cache_room`] looks through it again.
pub fn cache_gives(cg: u16) { DRY[cg as usize % NODES].store(0, Relaxed); }

/// The changed cache page at `phys` was written back.
pub fn page_written(phys: usize) {
    if !on() { return; }
    WRITTEN[0].fetch_add(1, Relaxed);
    let mut a = tag(phys / PAGE_SIZE).map_or(0, |t| cg_of(t.load(Relaxed)));
    while a != 0 { WRITTEN[a].fetch_add(1, Relaxed); a = parent(a); }
}
pub fn written(cg: u16) -> usize { WRITTEN[cg as usize % NODES].load(Relaxed) }

/// Is `a` the node `top` or below it?
fn below(mut a: usize, top: usize) -> bool {
    // The tree is not deeper than this (`sched::cgroup`).
    for _ in 0..64 {
        if a == top { return true; }
        if a == 0 { return false; }
        a = parent(a);
    }
    false
}

/// Is the page at `phys` charged to `cg` or a cgroup below it?
pub fn charged_below(phys: usize, cg: u16) -> bool {
    let c = tag(phys / PAGE_SIZE).map_or(0, |t| cg_of(t.load(Relaxed)));
    c != 0 && below(c, cg as usize % NODES)
}

/// Pages of each kind charged to `cg` and its descendants.
pub fn stat(cg: u16) -> [usize; KINDS] {
    let mut sum = [0; KINDS];
    if cg == 0 { return sum; }
    for (n, l) in LOCAL.iter().enumerate().skip(1) {
        let v: [usize; KINDS] = core::array::from_fn(|k| l[k].load(Relaxed));
        if v.iter().any(|&p| p != 0) && below(n, cg as usize % NODES) { for (s, p) in sum.iter_mut().zip(v) { *s += p; } }
    }
    sum
}

/// The block at `addr` goes back to the page allocator: whoever was charged for its pages is no longer.
#[inline(always)]
pub(crate) fn release(addr: usize, order: usize) { if on() { release_tags(addr / PAGE_SIZE, 1 << order); } }

#[inline(never)]
fn release_tags(first: usize, n: usize) {
    let give_back = |v: u16, run: usize| if run != 0 {
        less(&LOCAL[cg_of(v)][kind_of(v)], run);
        uncharge(cg_of(v), run);
    };
    let (mut of, mut run) = (0u16, 0usize);
    for f in first..first + n {
        let Some(t) = tag(f) else { break };
        let v = if t.load(Relaxed) == 0 { 0 } else { t.swap(0, AcqRel) };
        if v != of { give_back(of, run); run = 0; }
        of = v;
        if v != 0 { run += 1; }
    }
    give_back(of, run);
}

/// A cgroup is created below `parent`.
pub fn node_new(cg: u16, parent: u16) {
    let c = cg as usize % NODES;
    USED[c].store(0, Release);
    for l in &LOCAL[c] { l.store(0, Release); }
    PEAK[c].store(0, Release);
    WRITTEN[c].store(0, Release);
    DRY[c].store(0, Release);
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
        let v = t.load(Relaxed);
        if cg_of(v) != c { continue; }
        // The root keeps no account. The other ancestors have the page in their sums already.
        let new = if p == 0 { 0 } else { p | v & !(NODES as u16 - 1) };
        if new != 0 { LOCAL[cg_of(new)][kind_of(v)].fetch_add(1, AcqRel); }
        if t.compare_exchange(v, new, AcqRel, Relaxed).is_ok() { less(&LOCAL[c][kind_of(v)], 1); sub(c, 1); }
        else if new != 0 { less(&LOCAL[cg_of(new)][kind_of(v)], 1); }
    }
}

/// Is nothing charged to this node, which belongs to no cgroup? After [`node_gone`] a release that read the old tag may still
/// have to subtract its pages: the node is not used again before that.
pub fn node_idle(cg: u16) -> bool { !on() || USED[cg as usize % NODES].load(Acquire) == 0 }

/// The failure of a refused page was passed on as an error: no page fault will ask which limit it was.
pub fn forget_refusal() {
    if !on() { return; }
    if let Some(h) = hooks() { (h.refused)(0, 0) }
}

pub fn used(cg: u16) -> usize { USED[cg as usize % NODES].load(Acquire) }
pub fn peak(cg: u16) -> usize { PEAK[cg as usize % NODES].load(Acquire) }
/// The limit in pages, `usize::MAX` for none.
pub fn max(cg: u16) -> usize { MAX[cg as usize % NODES].load(Acquire) }
pub fn set_max(cg: u16, pages: usize) { if cg != 0 { MAX[cg as usize % NODES].store(pages, Release); } }
pub fn event(cg: u16, which: usize) -> u32 { EV[cg as usize % NODES][which].load(Relaxed) }
pub fn count(cg: u16, which: usize) { EV[cg as usize % NODES][which].fetch_add(1, Relaxed); }
/// No room for `pages` more in `cg` itself.
pub fn full(cg: u16, pages: usize) -> bool { cg != 0 && used(cg).saturating_add(pages) > max(cg) }

#[cfg(test)]
mod tests {
    use super::*;

    /// The last page before the limit goes to a page whose table then finds no room. Whoever makes room must not take the one page
    /// that is free again for enough: the access would fault for ever.
    #[test]
    fn a_refused_table_needs_room_for_two() {
        let cg = NODES - 1;
        node_new(cg as u16, 0);
        set_max(cg as u16, 100);
        assert!(charge(cg, 99, false).is_ok());
        for _ in 0..3 {
            assert!(charge(cg, 1, false).is_ok(), "the page");
            assert_eq!(charge(cg, 1, false), Err(cg), "its table");
            uncharge(cg, 1);
            assert!(full(cg as u16, retry_needs(TABLE)));
            assert!(!full(cg as u16, retry_needs(ANON)));
        }
        uncharge(cg, 1);
        assert!(!full(cg as u16, retry_needs(TABLE)));
        assert!(charge(cg, 1, false).is_ok() && charge(cg, 1, false).is_ok(), "room for both");
        assert!(full(cg as u16, 1));
        assert_eq!(peak(cg as u16), 100);
    }

    #[test]
    fn a_refused_charge_leaves_nothing_behind() {
        let (top, sub) = (NODES - 2, NODES - 3);
        node_new(top as u16, 0);
        node_new(sub as u16, top as u16);
        set_max(top as u16, 10);
        assert!(charge(sub, 8, false).is_ok());
        assert_eq!(charge(sub, 4, false), Err(top));
        assert_eq!((used(top as u16), used(sub as u16), peak(top as u16)), (8, 8, 8));
        assert!(!full(sub as u16, 1000), "no limit of its own");
    }
}
