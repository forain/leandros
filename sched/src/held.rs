//! What the running system calls hold: a few numbers per thread, each naming an object that another thread must not take away
//! before the call ends (the sockets of `net_server::hold`). Holding and letting go touch only the thread's own cache line;
//! the one who closes an object looks through the threads instead. Nothing here allocates.
//!
//! The caller orders [`hold`] against [`note`]: both name an object looked up under one lock, and who closes it takes it out
//! of there first, so no hold appears after the object is out.
//!
//! A thread can be killed in the middle of a call. Its cell stays as it is, and its task slot is not given to a new task
//! (`RunQueue::free_slot`), until the killer lets go for it ([`left_by`], from the group-settled hook).

use core::sync::atomic::{AtomicU32, AtomicU64, AtomicUsize, Ordering};
use crate::runqueue::MAX_TASKS;

/// Set in a hold by [`note`]: the object is being closed, and letting go of it is more than forgetting it.
const NOTED: u64 = 1 << 63;
/// Objects one call holds at most: both ends of a splice, and the descriptor being sent.
const PER_TASK: usize = 4;

#[repr(C, align(64))]
struct Cell { h: [AtomicU64; PER_TASK], tgid: AtomicU32 }

/// Per task slot.
static CELLS: mm::tasktab::TaskArray<Cell, {mm::tasktab::idx::HELD}, MAX_TASKS> = mm::tasktab::TaskArray::new();
/// Every task slot in use so far is below this.
static TOP: AtomicUsize = AtomicUsize::new(0);

pub(crate) fn tasktab_register() { CELLS.register(); }

/// May task slot `i` (mapped) get a new task?
#[inline]
pub(crate) fn slot_free(i: usize) -> bool { CELLS[i].h.iter().all(|h| h.load(Ordering::Acquire) == 0) }

/// Task slot `i` gets a task.
#[inline]
pub(crate) fn slot_used(i: usize) { TOP.fetch_max(i + 1, Ordering::Release); }

/// The calling thread holds `v` (not 0, top bit clear). Returns what [`let_go`] wants, 0 if there is no thread or no room.
/// Called with a spin lock held: that keeps the thread on its CPU (`preempt_check`), so the per-CPU values read here are
/// its own without masking interrupts.
#[inline]
pub fn hold(v: u64) -> usize {
    let cpu = unsafe { crate::cpu_id() };
    let i = crate::CURRENT_SLOT[cpu].load(Ordering::Relaxed);
    if i >= MAX_TASKS { return 0; }
    let tgid = crate::CURRENT_TGID[cpu].load(Ordering::Relaxed);
    let c = &CELLS[i];
    for (k, h) in c.h.iter().enumerate() {
        if h.load(Ordering::Relaxed) == 0 {
            c.tgid.store(tgid, Ordering::Relaxed);
            h.store(v, Ordering::Release);
            return i * PER_TASK + k + 1;
        }
    }
    0
}

#[inline]
fn at(t: usize) -> &'static AtomicU64 { &CELLS[(t - 1) / PER_TASK].h[(t - 1) % PER_TASK] }

/// End of [`hold`]. False: the object is being closed; the hold is still there, for the caller to finish with
/// [`value`] and [`forget`].
#[inline]
pub fn let_go(t: usize) -> bool {
    let v = at(t).load(Ordering::Relaxed);
    v & NOTED == 0 && at(t).compare_exchange(v, 0, Ordering::Release, Ordering::Relaxed).is_ok()
}

/// What hold `t` names now; 0 once forgotten.
pub fn value(t: usize) -> u64 { at(t).load(Ordering::Acquire) & !NOTED }

pub fn forget(t: usize) { at(t).store(0, Ordering::Release); }

fn cells() -> impl Iterator<Item = (usize, &'static Cell)> {
    (0..TOP.load(Ordering::Acquire)).map(|i| (i, &CELLS[i]))
}

/// Replace every hold for which `f` has a new value; true if there was one.
fn update(f: impl Fn(u64) -> Option<u64>) -> bool {
    let mut any = false;
    for h in cells().flat_map(|(_, c)| c.h.iter()) {
        any |= h.fetch_update(Ordering::AcqRel, Ordering::Acquire, |v| if v == 0 { None } else { f(v) }).is_ok();
    }
    any
}

/// `v` is being closed: tell its holders. False: there are none.
pub fn note(v: u64) -> bool { update(|x| (x & !NOTED == v).then_some(v | NOTED)) }

/// Does any call hold `v`?
pub fn is_held(v: u64) -> bool {
    cells().any(|(_, c)| c.h.iter().any(|h| h.load(Ordering::Acquire) & !NOTED == v))
}

/// The objects got other names: `f` gives the new one.
pub fn rename(f: impl Fn(u64) -> Option<u64>) { update(|x| Some(f(x & !NOTED)? | x & NOTED)); }

/// A hold that a thread of group `tgid` left behind. Only when the group's other threads are gone.
pub fn left_by(tgid: u32) -> Option<usize> {
    cells().filter(|(_, c)| c.tgid.load(Ordering::Relaxed) == tgid)
        .find_map(|(i, c)| Some(i * PER_TASK + c.h.iter().position(|h| h.load(Ordering::Acquire) != 0)? + 1))
}
