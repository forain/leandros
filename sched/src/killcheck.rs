//! Checks and test knobs for group kills that reap a sibling where it sleeps (exit_group, a fatal signal, execve).
//!
//! Always on, shown at the end of `/proc/leandros_asfree`; both must stay 0:
//! * `kill_stale_nodes`: a wait list (`KWaitQueue`, `KSemaphore`, the sleeping locks) named a node whose kernel stack had been
//!   freed. The list is dropped, so that the waker does not walk freed memory;
//! * `kill_pinned_reaped`: a thread was reaped that held a sleeping lock, or whose wait node was still linked.
//!
//! Commands of `/proc/leandros_asfree` (`pthreadtest killwait`), for the thread group `tgid` and at most 2 s:
//! * `forkwait <tgid> <ms>`: its forks sleep before the child is in the run queue, in turn on a wait queue and a semaphore;
//! * `forkyield <tgid> <ms>`: its forks take a counted lock, yield, let go and yield, over and over; and the killer of the
//!   group waits 1 ms between its look at a member and the mark;
//! * `forksleep <tgid> <ms>`: its forks sleep in a `must_finish` section;
//! * `killgone <tgid> <ms>`: once, who sends a fatal signal to one thread of it waits between the mark and the wake of the
//!   others, until that thread is out of the run queue (`kill_gone_hits` counts it if its number no longer names the process);
//! * `killwake <tgid>`: wake whoever is left on that wait queue and semaphore.
//!
//! With nothing armed a fork, a kill and an exit pay the one load of `asfree::any_armed`.

use core::fmt::Write;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering::Relaxed};
use crate::ksync::{KSemaphore, KWaitQueue};
use crate::task::Pid;

static STALE_NODES: AtomicU64 = AtomicU64::new(0);
static PINNED_REAPED: AtomicU64 = AtomicU64::new(0);
static ENTERED: AtomicU64 = AtomicU64::new(0);
static TGID: AtomicU32 = AtomicU32::new(0);
static UNTIL: AtomicU64 = AtomicU64::new(0);
static YIELD: AtomicBool = AtomicBool::new(false);
static HOLD: AtomicBool = AtomicBool::new(false);
static GONE_TGID: AtomicU32 = AtomicU32::new(0);
static GONE_UNTIL: AtomicU64 = AtomicU64::new(0);
static GONE_HITS: AtomicU64 = AtomicU64::new(0);
static WQ: KWaitQueue = KWaitQueue::new();
static SEM: KSemaphore = KSemaphore::new(0);

const MAX_MS: u64 = 2_000;
const GAP_NS: u64 = 1_000_000;

/// A wait list met a node that is no node any more. Any context, under the list's lock.
#[cold]
pub(crate) fn note_stale_node() {
    if STALE_NODES.fetch_add(1, Relaxed) == 0 {
        crate::irqctx::raw_log("[KSYNC] a wait list names a node on a freed kernel stack: the list is dropped\n");
    }
}

/// `t` is reaped in place. Under RUN_QUEUE.
pub(crate) fn note_reap(t: &crate::task::Task) {
    if !crate::ksync::pinned(t) { return; }
    if PINNED_REAPED.fetch_add(1, Relaxed) == 0 {
        crate::irqctx::raw_log("[EXIT] thread "); crate::irqctx::raw_dec(t.pid as u64);
        crate::irqctx::raw_log(" was reaped with a sleeping lock held or a wait node linked\n");
    }
}

fn armed_for(tgid: Pid) -> bool { TGID.load(Relaxed) == tgid && crate::monotonic_ns() < UNTIL.load(Relaxed) }
pub(crate) fn armed() -> bool {
    let now = crate::monotonic_ns();
    TGID.load(Relaxed) != 0 && now < UNTIL.load(Relaxed) || GONE_TGID.load(Relaxed) != 0 && now < GONE_UNTIL.load(Relaxed)
}

/// The forking thread of `tgid`, no lock held. Only after `asfree::any_armed()`.
pub(crate) fn fork_point(tgid: Pid) {
    if !armed_for(tgid) || !crate::irqctx::can_sleep() { return; }
    let until = UNTIL.load(Relaxed);
    let n = ENTERED.fetch_add(1, Relaxed);
    if HOLD.load(Relaxed) {
        crate::ksync::must_finish_begin();
        while crate::monotonic_ns() < until { crate::kthread::sleep_ns(10_000_000); }
        crate::ksync::must_finish_end();
    } else if YIELD.load(Relaxed) {
        while crate::monotonic_ns() < until {
            crate::ksync::must_finish_begin();
            crate::yield_now("killcheck");
            crate::ksync::must_finish_end();
            crate::yield_now("killcheck");
        }
    } else if n % 2 == 0 {
        WQ.wait_event_deadline(|| false, until);
    } else {
        SEM.down_deadline(until);
    }
}

/// The killer of `tgid` between its look at a member and the mark, under RUN_QUEUE. Only after `asfree::any_armed()`.
pub(crate) fn kill_gap(tgid: Pid) {
    if !YIELD.load(Relaxed) || !armed_for(tgid) { return; }
    let t0 = crate::monotonic_ns();
    while crate::monotonic_ns().saturating_sub(t0) < GAP_NS {
        mm::paging::tlb_service_pending();
        core::hint::spin_loop();
    }
}

/// The sender of a fatal signal to thread `tid` of `tgid`, which is marked as dying and not woken yet; RUN_QUEUE is released.
/// Only after `asfree::any_armed()`.
pub(crate) fn sender_gap(tgid: Pid, tid: Pid) {
    let until = GONE_UNTIL.load(Relaxed);
    if GONE_TGID.load(Relaxed) != tgid || crate::monotonic_ns() >= until { return; }
    if GONE_TGID.compare_exchange(tgid, 0, Relaxed, Relaxed).is_err() { return; }
    while crate::monotonic_ns() < until {
        if crate::RUN_QUEUE.lock().find_pid(tid).is_none() {
            // Whoever asks for the process of `tid` only now gets the wrong answer.
            if crate::tgid_of(tid) != tgid { GONE_HITS.fetch_add(1, Relaxed); }
            return;
        }
        if crate::irqctx::can_sleep() { crate::kthread::msleep(1); }
        else { mm::paging::tlb_service_pending(); core::hint::spin_loop(); }
    }
}

fn arm(tgid: Pid, ms: Option<u64>, yields: bool, hold: bool) -> i32 {
    let Some(ms) = ms.filter(|ms| (1..=MAX_MS).contains(ms)) else { return -22 };
    YIELD.store(yields, Relaxed);
    HOLD.store(hold, Relaxed);
    UNTIL.store(crate::monotonic_ns().saturating_add(ms * 1_000_000), Relaxed);
    TGID.store(tgid, Relaxed);
    0
}

/// A command of this file, or None.
pub(crate) fn control(verb: Option<&str>, tgid: Pid, arg: Option<u64>) -> Option<i32> {
    Some(match verb? {
        "forkwait" => arm(tgid, arg, false, false),
        "forkyield" => arm(tgid, arg, true, false),
        "forksleep" => arm(tgid, arg, false, true),
        "killgone" => {
            let Some(ms) = arg.filter(|ms| (1..=MAX_MS).contains(ms)) else { return Some(-22) };
            GONE_UNTIL.store(crate::monotonic_ns().saturating_add(ms * 1_000_000), Relaxed);
            GONE_TGID.store(tgid, Relaxed);
            0
        }
        "killwake" => {
            WQ.wake_all();
            for _ in 0..64 { if SEM.has_waiters() { SEM.up(); } }
            while SEM.try_down() {}
            0
        }
        _ => return None,
    })
}

pub(crate) fn render(s: &mut alloc::string::String) {
    let left = UNTIL.load(Relaxed).saturating_sub(crate::monotonic_ns()) / 1_000_000;
    let hold = if HOLD.load(Relaxed) && left > 0 { TGID.load(Relaxed) } else { 0 };
    let _ = writeln!(s, "kill_hold_for {}\nkill_hold_left_ms {}", hold, left);
    let _ = writeln!(s, "kill_gone_hits {}", GONE_HITS.load(Relaxed));
    let _ = writeln!(s, "kill_stale_nodes {}\nkill_pinned_reaped {}\nkill_fork_waits {}",
                     STALE_NODES.load(Relaxed), PINNED_REAPED.load(Relaxed), ENTERED.load(Relaxed));
}
