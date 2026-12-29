//! Futex wait/wake implementation.
//!
//! Every futex is named by a [`FutexKey`], computed once per call by
//! [`futex_key`] the way Linux's `get_futex_key` does: a FUTEX_PRIVATE
//! futex, or a shared one in a private mapping, is (thread group, user
//! virtual address) — the threads of a group share one address space, and
//! the same address in another process is a different futex. A shared futex
//! in a `MAP_SHARED` mapping is (backing object, offset): the shared
//! anonymous object, the page-cache file, the memfd/tmpfs object, or (device
//! memory) the physical byte — so two processes, or two mappings of one object at
//! different addresses, meet on the same futex. Kernel addresses (the
//! kernel's own futex-backed mutexes, `mutex.rs`) are global.
//!
//! # SMP race-freedom
//!
//! The classic lost-wake-up race is: CPU A reads `*uaddr == val` and decides to
//! sleep; CPU B changes the value and calls `futex_wake` before A has made
//! itself findable; A then blocks until its timeout (or forever).  Linux closes
//! this by comparing the user word *under* the hash-bucket lock.  We cannot:
//! `*uaddr` is user memory, a read of it can take a demand-paging fault, and
//! `handle_page_fault` re-enters the scheduler — the standing rule from
//! `82d0cc3` is that user memory is never touched under a kernel spinlock.
//!
//! So we register first and look second — the same three-phase protocol as
//! `block_on_port_prepare / re-check / block_on_port_commit` in lib.rs, with a
//! per-`uaddr` registry instead of a single wait-channel (a futex wake targets
//! `n` waiters on one key, which `unblock_port`'s wake-everyone cannot express):
//!
//!  1. **prepare** — take `FUTEX_TABLE`, claim a slot for this task, drop it.
//!     From this instant on, every `futex_wake` on `uaddr` can see us.
//!  2. **re-check** — read `*uaddr` with *no* kernel lock held (so a fault is
//!     serviceable) and compare against `expected`.
//!  3. **commit** — take `FUTEX_TABLE` again.  If our slot was claimed in the
//!     window (`FutexWaiter::woken`), a wake was aimed at us: deregister and
//!     return 0, the wake is *not* dropped.  Otherwise, if the value moved,
//!     deregister and return `EAGAIN`.  Otherwise mark the task `Blocked`
//!     under `RUN_QUEUE` (still inside the `FUTEX_TABLE` hold) and yield.
//!
//! The `woken` flag is also what decides the *return value*: a waiter returns 0
//! iff a wake claimed it, and `-ETIMEDOUT` only when no wake did and the
//! deadline has passed.  Deciding that from the clock alone (the previous
//! behaviour) reported `ETIMEDOUT` for a wake that arrived just after the
//! deadline tick flipped the task `Ready` — a delivered-then-discarded wake,
//! exactly the symptom `smpwaketest` counts as `lost`.
//!
//! Consequently `futex_wake` **claims** slots (`woken = true`) rather than
//! freeing them; the waiter frees its own slot on the way out, on every exit
//! path, and `remove_waiter` covers a thread force-killed while parked.
//! Lock order is always `FUTEX_TABLE → RUN_QUEUE`.

use super::{CURRENT_CTX, SCHEDULER_CTX, RUN_QUEUE, cpu_id, current_pid};
use super::context;
use super::task::TaskState;
use core::sync::atomic::{AtomicU32, AtomicUsize, Ordering};
use spin::Mutex;

/// The identity of a futex (see the module docs and [`futex_key`]).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct FutexKey {
    /// 0: (thread group `a`, address `b`); 1..=3 and 5: shared memory, see
    /// `mm::vmm::AddressSpace::futex_backing`; 4: kernel address `b`.
    kind: u8,
    a:    u64,
    b:    u64,
}

const KEY_MM: u8 = 0;
const KEY_KERNEL: u8 = 4;

impl FutexKey {
    fn kernel(addr: usize) -> Self { FutexKey { kind: KEY_KERNEL, a: 0, b: addr as u64 } }
    fn mm(tgid: u32, addr: usize) -> Self { FutexKey { kind: KEY_MM, a: tgid as u64, b: addr as u64 } }
}

/// The key of the futex at `uaddr` for the calling task, with its
/// FUTEX_PRIVATE_FLAG. A shared futex looks its mapping up (Linux:
/// `get_futex_key`); a physically keyed page not yet present is touched —
/// with no lock held, so the fault is serviced — and looked up again.
/// `Err(-EFAULT)` when no mapping covers `uaddr`.
pub fn futex_key(uaddr: usize, private: bool) -> Result<FutexKey, isize> {
    use mm::vmm::FutexBacking;
    if uaddr >= crate::uaccess::USER_END { return Ok(FutexKey::kernel(uaddr)); }
    // Before any lock: the slow path of current_tgid takes RUN_QUEUE.
    let tgid = super::current_tgid();
    if private { return Ok(FutexKey::mm(tgid, uaddr)); }
    for _ in 0..4 {
        match super::with_current_address_space(|a| a.futex_backing(uaddr)) {
            // A kernel task has no address space: nothing but itself can
            // name the address.
            None => return Ok(FutexKey::kernel(uaddr)),
            Some(FutexBacking::Unmapped) => return Err(-14),
            Some(FutexBacking::Private) => return Ok(FutexKey::mm(tgid, uaddr)),
            Some(FutexBacking::Shared(kind, a, b)) => return Ok(FutexKey { kind, a, b }),
            Some(FutexBacking::NotPresent) => {
                if crate::uaccess::read_user::<u32>(uaddr).is_none() { return Err(-14); }
            }
        }
    }
    Err(-14)
}

#[derive(Clone, Copy)]
struct FutexWaiter {
    pid:   u32,
    /// The user address waited on (diagnostics; the key is what matches).
    uaddr: usize,
    key:   FutexKey,
    /// `PI_*`: a waiter with bit 0 set is a candidate for the hand-off of
    /// FUTEX_UNLOCK_PI, which passes the lock to the first of them instead of
    /// releasing it.
    pi:    u8,
    /// PI hand-off state of a claimed waiter: 0 none, 1 the unlocker is
    /// writing this waiter's TID into the lock word (the waiter must stay
    /// parked), 2 done — the waiter owns the lock. See [`futex_unlock_pi`].
    handoff: u8,
    /// Set by `futex_wake`/`futex_requeue` when this waiter is the target of a
    /// wake.  The waiter — not the waker — clears the slot, so a wake that
    /// lands while the waiter is between "registered" and "Blocked" is still
    /// recorded instead of hitting an empty table.  A claimed slot is invisible
    /// to further wakes, so one `FUTEX_WAKE(n=1)` never consumes two waiters.
    woken: bool,
    /// Set together with `woken` when the waker found the task `Blocked` and
    /// already reset its wait fields (state Ready, `blocked_futex`,
    /// `poll_deadline`, `rt_wait`): the woken waiter then only frees its slot
    /// and skips a second RUN_QUEUE acquisition (lane playcost).
    tidy: bool,
}

/// `FutexWaiter::pi`: not a PI waiter.
const PI_NO: u8 = 0;
/// Queued on a PI lock word by FUTEX_LOCK_PI.
const PI_LOCKER: u8 = 1;
/// In FUTEX_WAIT_REQUEUE_PI, still on the first futex.
const PI_WAIT_RQ: u8 = 2;
/// In FUTEX_WAIT_REQUEUE_PI, moved to the lock word by FUTEX_CMP_REQUEUE_PI.
const PI_REQUEUED: u8 = 3;

// A task takes at most one of these slots, so one slot per task means the
// table can never be full (it answered EAGAIN when full, which user space
// reads as "value changed" and retries: a silent spin). 256 -> MAX_TASKS
// (512) with the task-limit raise; lane procpool 2026-09-27.
const MAX_FUTEX_WAITERS: usize = crate::runqueue::MAX_TASKS;
const NIL: u16 = u16::MAX;
/// Further slots, behind the ones of the plain waiters, for the waits that need
/// more than [`FutexWaiter`] holds (a bit mask, a requeue target) or more than
/// one slot per task (futex_waitv). With none left, or too many of them in use
/// by the caller's user, such a call answers ENOMEM; a plain wait is not affected.
const EXT_WAITERS: usize = 16384;
/// Of the `EXT_WAITERS` slots, those that one user (other than root) can have:
/// 64 threads in a futex_waitv of 128 futexes. Never more than are still free
/// either, so that a few users together don't get them all.
const EXT_PER_USER: usize = 8192;
/// Every user with a slot has a task in the call.
const EXT_USERS: usize = MAX_FUTEX_WAITERS;
const ALL_WAITERS: usize = MAX_FUTEX_WAITERS + EXT_WAITERS;
const _: () = assert!(ALL_WAITERS < NIL as usize && MAX_FUTEX_WAITERS % 64 == 0 && EXT_WAITERS % 64 == 0);
/// FUTEX_BITSET_MATCH_ANY: the mask of every waiter in a plain slot.
pub const MATCH_ANY: u32 = u32::MAX;

/// What a waiter in an `EXT_WAITERS` slot has in addition.
#[derive(Clone, Copy)]
struct WaitAux {
    /// FUTEX_WAIT_BITSET's mask, inverted: FUTEX_WAKE_BITSET skips the waiter if
    /// its own mask has only bits of these.
    unmask: u32,
    /// Whom the slot is counted for: an index into `ExtTable::user`.
    user:   u32,
    /// FUTEX_WAIT_REQUEUE_PI: the lock word it may be requeued to.
    target: FutexKey,
}

const AUX_NONE: WaitAux = WaitAux { unmask: !MATCH_ANY, user: 0, target: FutexKey { kind: 0, a: 0, b: 0 } };

/// What belongs to the `EXT_WAITERS` slots only. All of it starts as zeros, and
/// apart from [`FutexTable`], which doesn't, it takes no room in the kernel image.
struct ExtTable {
    /// Of slot `MAX_FUTEX_WAITERS + i`.
    aux: [WaitAux; EXT_WAITERS],
    /// (uid, slots in use); free without slots.
    user: [(u32, u32); EXT_USERS],
    /// No entry of `user` from here on is in use.
    user_end: usize,
    /// Slots in use.
    used: usize,
}

impl ExtTable {
    /// Count one more slot for `uid`; the index of its entry.
    fn charge(&mut self, uid: u32) -> Option<u32> {
        let mut at = None;
        for (i, &(u, n)) in self.user[..self.user_end].iter().enumerate() {
            if n != 0 && u == uid { at = Some(i); break; }
            if n == 0 && at.is_none() { at = Some(i); }
        }
        let i = at.or((self.user_end < EXT_USERS).then_some(self.user_end))?;
        let n = if i < self.user_end { self.user[i].1 as usize } else { 0 };
        if uid != 0 && n >= EXT_PER_USER.min(EXT_WAITERS - self.used) { return None; }
        self.user[i] = (uid, n as u32 + 1);
        self.user_end = self.user_end.max(i + 1);
        self.used += 1;
        Some(i as u32)
    }

    fn uncharge(&mut self, i: u32) {
        self.user[i as usize].1 -= 1;
        self.used -= 1;
        while self.user_end != 0 && self.user[self.user_end - 1].1 == 0 { self.user_end -= 1; }
    }
}

/// Taken with `FUTEX_TABLE` held, for one access.
static EXT_TABLE: Mutex<ExtTable> = Mutex::new(ExtTable { aux: [AUX_NONE; EXT_WAITERS], user: [(0, 0); EXT_USERS], user_end: 0, used: 0 });

/// Of a slot whose waiter is a locker of a PI lock: the task that has the lock.
/// 0: not known, which is always safe: the end of any task wakes the waiter then.
/// Written with `FUTEX_TABLE` held.
static PI_OWNER: [AtomicU32; ALL_WAITERS] = [const { AtomicU32::new(0) }; ALL_WAITERS];
/// In `PI_OWNER`, with a task: that task has given up its locks by an execve, though it lives. If the word still names it, the
/// lock is the waiter's to take, as a dead owner's.
const OWNER_GONE: u32 = 1 << 31;
/// How many such slots there are: with none, the end of a task costs one load.
/// Written with `FUTEX_TABLE` held. A locker is counted before it looks whether
/// the lock's owner lives, and a task has ended before it looks here.
static PI_QUEUED: AtomicUsize = AtomicUsize::new(0);

/// What a wait needs besides a plain slot.
enum Extra<'a> {
    None,
    /// FUTEX_LOCK_PI: the task that has the lock. The caller may have kept a slot
    /// of an earlier wait (see [`end_wait`]).
    Owner(u32, bool),
    /// An `EXT_WAITERS` slot, counted for this user.
    Ext(&'a WaitAux, u32),
}

/// Hash buckets, keyed by the futex key.
const FUTEX_BUCKETS: usize = 256;

/// The waiter slots plus a FIFO chain per address bucket.
///
/// `FUTEX_WAKE` and requeue used to walk every slot of the table (32 B each,
/// 1024 of them: 32 KiB touched per wake, under the lock that every futex
/// caller in the system takes). They now walk one bucket's chain: the waiters
/// whose address hashes there, in arrival order — so a `FUTEX_WAKE(n=1)` also
/// releases the longest waiter first, as Linux's hash-bucket queue does. A
/// slot's index never changes while its waiter holds it (`futex_wait_intr`
/// keeps the index across the park); the chains are doubly linked so freeing
/// and re-keying a slot are O(1).
struct FutexTable {
    slot: [Option<FutexWaiter>; ALL_WAITERS],
    next: [u16; ALL_WAITERS],
    prev: [u16; ALL_WAITERS],
    head: [u16; FUTEX_BUCKETS],
    tail: [u16; FUTEX_BUCKETS],
    /// Bit `i` set ⇔ `slot[i].is_some()`.
    used: [u64; ALL_WAITERS / 64],
}

#[inline]
fn bucket(k: &FutexKey) -> usize {
    let h = (k.b >> 2) ^ k.a.rotate_left(17) ^ k.kind as u64;
    (h.wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 56) as usize & (FUTEX_BUCKETS - 1)
}

impl FutexTable {
    const fn new() -> Self {
        Self {
            slot: [const { None }; ALL_WAITERS],
            next: [NIL; ALL_WAITERS],
            prev: [NIL; ALL_WAITERS],
            head: [NIL; FUTEX_BUCKETS],
            tail: [NIL; FUTEX_BUCKETS],
            used: [0; ALL_WAITERS / 64],
        }
    }

    fn link_tail(&mut self, i: usize) {
        let b = bucket(&self.slot[i].map_or(FutexKey::kernel(0), |w| w.key));
        let t = self.tail[b];
        self.prev[i] = t;
        self.next[i] = NIL;
        if t == NIL { self.head[b] = i as u16; } else { self.next[t as usize] = i as u16; }
        self.tail[b] = i as u16;
    }

    fn unlink(&mut self, i: usize) {
        let b = bucket(&self.slot[i].map_or(FutexKey::kernel(0), |w| w.key));
        let (p, n) = (self.prev[i], self.next[i]);
        if p == NIL { self.head[b] = n; } else { self.next[p as usize] = n; }
        if n == NIL { self.tail[b] = p; } else { self.prev[n as usize] = p; }
        self.prev[i] = NIL;
        self.next[i] = NIL;
    }

    /// Register `w` at the tail of its bucket; `None` if every slot is taken.
    fn insert(&mut self, w: FutexWaiter) -> Option<usize> {
        let mut found = None;
        for (k, word) in self.used[..MAX_FUTEX_WAITERS / 64].iter().enumerate() {
            if *word != u64::MAX { found = Some(k * 64 + (!*word).trailing_zeros() as usize); break; }
        }
        let i = found?;
        self.used[i / 64] |= 1u64 << (i % 64);
        self.slot[i] = Some(w);
        self.link_tail(i);
        Some(i)
    }

    /// [`insert`](Self::insert) into the slots with a [`WaitAux`], for user
    /// `uid`; `None` also if that one has too many already.
    fn insert_ext(&mut self, w: FutexWaiter, aux: &WaitAux, uid: u32) -> Option<usize> {
        let mut ext = EXT_TABLE.lock();
        let k = (MAX_FUTEX_WAITERS / 64..ALL_WAITERS / 64).find(|&k| self.used[k] != u64::MAX)?;
        let i = k * 64 + (!self.used[k]).trailing_zeros() as usize;
        let user = ext.charge(uid)?;
        ext.aux[i - MAX_FUTEX_WAITERS] = WaitAux { user, ..*aux };
        drop(ext);
        self.used[i / 64] |= 1u64 << (i % 64);
        self.slot[i] = Some(w);
        self.link_tail(i);
        Some(i)
    }

    fn aux_of(&self, i: usize) -> WaitAux {
        if i < MAX_FUTEX_WAITERS { AUX_NONE } else { EXT_TABLE.lock().aux[i - MAX_FUTEX_WAITERS] }
    }

    /// Free slot `i` (no-op if already free).
    fn free(&mut self, i: usize) {
        let Some(w) = self.slot[i] else { return };
        if w.pi & PI_LOCKER != 0 { PI_QUEUED.fetch_sub(1, Ordering::SeqCst); }
        self.unlink(i);
        self.slot[i] = None;
        self.used[i / 64] &= !(1u64 << (i % 64));
        if i >= MAX_FUTEX_WAITERS {
            let mut ext = EXT_TABLE.lock();
            let user = ext.aux[i - MAX_FUTEX_WAITERS].user;
            ext.uncharge(user);
        }
    }

    /// Free the slot that task `pid` kept on the PI lock `key` (see [`end_wait`]).
    /// False if there is none.
    fn leave(&mut self, key: &FutexKey, pid: u32) -> bool {
        let mut i = self.head[bucket(key)];
        while i != NIL {
            let cur = i as usize;
            i = self.next[cur];
            if self.slot[cur].is_some_and(|w| w.pid == pid && w.pi & PI_LOCKER != 0 && w.key == *key) {
                self.free(cur);
                return true;
            }
        }
        false
    }

    /// Free the slot that task `pid` kept, whatever its key: `key`, if the mapping of
    /// the lock is still the same. A task keeps one slot at most.
    fn leave_kept(&mut self, key: Option<&FutexKey>, pid: u32) {
        if key.is_some_and(|k| self.leave(k, pid)) { return; }
        for k in 0..self.used.len() {
            let mut bits = self.used[k];
            while bits != 0 {
                let i = k * 64 + bits.trailing_zeros() as usize;
                bits &= bits - 1;
                if self.slot[i].is_some_and(|w| w.pid == pid && w.pi & PI_LOCKER != 0) { self.free(i); return; }
            }
        }
    }

    /// Record `to(recorded owner)` as the owner of the PI lock `key` for every
    /// locker that is queued on it.
    fn set_owner(&self, key: &FutexKey, to: impl Fn(u32) -> u32) {
        let mut i = self.head[bucket(key)];
        while i != NIL {
            let cur = i as usize;
            i = self.next[cur];
            if self.slot[cur].is_some_and(|w| w.pi & PI_LOCKER != 0 && w.key == *key) {
                PI_OWNER[cur].store(to(PI_OWNER[cur].load(Ordering::Relaxed)), Ordering::Relaxed);
            }
        }
    }

    /// Move waiter `i` to `key2`'s chain (at its tail).
    fn rekey(&mut self, i: usize, key2: FutexKey, uaddr2: usize) {
        self.unlink(i);
        if let Some(w) = self.slot[i].as_mut() { w.key = key2; w.uaddr = uaddr2; }
        self.link_tail(i);
    }
}

static FUTEX_TABLE: Mutex<FutexTable> = Mutex::new(FutexTable::new());

/// Block the current task on `uaddr` until a `futex_wake` targets it, or
/// (if `deadline` is `Some`) until `monotonic_ns() >= deadline`.
///
/// `expected` is compared against `*uaddr` with no kernel lock held, between
/// this task's registration in `FUTEX_TABLE` and its commit to `Blocked` (see
/// the module docs): if the value already changed, returns `-EAGAIN` (-11)
/// without blocking.  `sys_futex` has already validated that `uaddr` is a
/// mapped, aligned user address; a demand-paging fault on the read below is
/// serviceable precisely because no spinlock is held across it.
///
/// Returns 0 on wake-up.  Signal delivery also unblocks the task (via
/// `deliver_signal`'s Blocked → Ready transition); in that case the
/// FUTEX_TABLE entry is cleaned up here so no stale waiter remains.
///
/// Timed and untimed waiters take the SAME register-and-block path: a timed
/// waiter registers in `FUTEX_TABLE` (so a cross-thread `FUTEX_WAKE` reaches
/// it, exactly as Linux wakes timed and untimed waiters identically) AND
/// records its wake `deadline` in `Task::poll_deadline`, so the poll-deadline
/// tick (`service_poll_deadlines` → `wake_due_poll_deadlines`) releases it at
/// timeout even if no `FUTEX_WAKE` ever arrives. The waiter truly blocks
/// (no CPU-burning yield-loop). Returns `-ETIMEDOUT` only when no wake claimed
/// this waiter *and* the deadline has passed.
pub fn futex_wait(uaddr: usize, expected: u32, deadline: Option<u64>) -> isize {
    futex_wait_keyed(uaddr, expected, deadline, false)
}

/// [`futex_wait`] with the caller's FUTEX_PRIVATE_FLAG: a private waiter can
/// only be woken from its own thread group (see [`key_matches`]). A release by
/// signal is reported as a spurious wake (0); callers that restart or fail
/// with EINTR use [`futex_wait_intr`].
pub fn futex_wait_keyed(uaddr: usize, expected: u32, deadline: Option<u64>, private: bool) -> isize {
    match futex_wait_intr(uaddr, expected, deadline, private) {
        FUTEX_INTERRUPTED => 0,
        r => r,
    }
}

/// [`futex_wait_intr`]'s "released by a deliverable signal, no wake claimed
/// us" result. Kernel-internal, never seen by user space: `sys_futex` turns
/// it into -ERESTARTSYS / -ERESTARTNOHAND (the numeric value is Linux's
/// ERESTARTSYS only for recognisability in traces).
pub const FUTEX_INTERRUPTED: isize = -512;

/// [`futex_wait_keyed`] with one authoritative wake reason:
///
/// * `0` — a `futex_wake`/requeue claimed this waiter (always wins, even when
///   a signal is also pending: the wake was counted by the waker, so it must
///   be consumed here, exactly as Linux returns 0 when `unqueue_me` finds the
///   waiter already dequeued), or a stray release with nothing pending;
/// * `-110` — no wake claimed it and the deadline has passed (checked before
///   signals, as Linux does);
/// * [`FUTEX_INTERRUPTED`] — no wake claimed it and a signal is deliverable.
///
/// The claim and the signal test are read in the same `FUTEX_TABLE` hold
/// that frees the slot, so after the verdict no wake can land on this waiter
/// any more: "woken" and "interrupted" can never both be true.
pub fn futex_wait_intr(uaddr: usize, expected: u32, deadline: Option<u64>, private: bool) -> isize {
    match futex_key(uaddr, private) {
        Ok(key) => wait_key(key, uaddr, expected, deadline, None, PI_NO, Extra::None),
        Err(e)  => e,
    }
}

/// [`futex_wait_intr`] of FUTEX_WAIT_BITSET: only a wake whose mask has a bit
/// in common with `mask` (not 0) releases the waiter.
///
/// `rt` is an absolute CLOCK_REALTIME deadline (FUTEX_CLOCK_REALTIME) and
/// replaces `deadline`: it is translated onto the monotonic clock on every
/// pass, and the parked waiter is registered as a wall-clock waiter
/// (`Task::rt_wait`), so a clock step moves it
/// (`crate::realtime_waiters_clock_was_set`) instead of leaving it to expire
/// at the pre-step reading.
pub fn futex_wait_bitset(uaddr: usize, expected: u32, deadline: Option<u64>, rt: Option<u64>, private: bool,
                         mask: u32) -> isize {
    let key = match futex_key(uaddr, private) { Ok(k) => k, Err(e) => return e };
    if mask == MATCH_ANY { return wait_key(key, uaddr, expected, deadline, rt, PI_NO, Extra::None); }
    wait_key(key, uaddr, expected, deadline, rt, PI_NO, Extra::Ext(&WaitAux { unmask: !mask, ..AUX_NONE }, super::ns::charged_uid()))
}

/// [`futex_wait_requeue_pi`]'s "you were moved to the lock word, and nobody
/// handed the lock over: compete for it with FUTEX_LOCK_PI".
pub const FUTEX_REQUEUED: isize = 2;

/// FUTEX_WAIT_REQUEUE_PI: wait on `uaddr` for a [`futex_requeue_pi`] to the PI
/// lock word `uaddr2`, then as a locker of that word.
///
/// [`FUTEX_HANDOFF`]: the caller owns the lock. [`FUTEX_REQUEUED`]: see there.
/// 0: woken by something else than a requeue. A signal gives
/// [`FUTEX_INTERRUPTED`] before the requeue and -EAGAIN after it (the call
/// can't be repeated then). The rest is as for [`futex_wait_bitset`].
pub fn futex_wait_requeue_pi(uaddr: usize, expected: u32, deadline: Option<u64>, rt: Option<u64>, private: bool,
                             uaddr2: usize) -> isize {
    let key = match futex_key(uaddr, private) { Ok(k) => k, Err(e) => return e };
    let target = match futex_key(uaddr2, private) { Ok(k) => k, Err(e) => return e };
    if key == target { return -22; }
    wait_key(key, uaddr, expected, deadline, rt, PI_WAIT_RQ, Extra::Ext(&WaitAux { target, ..AUX_NONE }, super::ns::charged_uid()))
}

/// [`futex_wait_intr`]'s result for a FUTEX_LOCK_PI waiter that
/// FUTEX_UNLOCK_PI handed the lock to: the lock word already names it.
pub const FUTEX_HANDOFF: isize = 1;

/// [`futex_wait_intr`] for FUTEX_LOCK_PI: the waiter is a candidate for
/// [`futex_unlock_pi`]'s hand-off, and returns [`FUTEX_HANDOFF`] when it got
/// the lock that way. `owner` has the lock; the wait ends with 0 when it dies.
/// `kept`: the call has waited before. It ends with [`futex_pi_leave`].
pub fn futex_wait_pi(uaddr: usize, expected: u32, deadline: Option<u64>, private: bool, owner: u32, kept: bool) -> isize {
    match futex_key(uaddr, private) {
        Ok(key) => wait_key(key, uaddr, expected, deadline, None, PI_LOCKER, Extra::Owner(owner, kept)),
        Err(e)  => e,
    }
}

/// What a claimed waiter returns: `ho` its hand-off state, `pi` its `PI_*`.
#[inline]
fn claimed_result(ho: u8, pi: u8) -> isize {
    if ho == 2 { FUTEX_HANDOFF } else if pi == PI_REQUEUED { FUTEX_REQUEUED } else { 0 }
}

/// Switch to the scheduler; returns when this task is dispatched again.
///
/// # Safety
/// The caller has set its state under `RUN_QUEUE` and holds no spin lock.
#[inline(always)]
unsafe fn switch_away() { unsafe {
    let id  = cpu_id();
    let ctx = CURRENT_CTX[id];
    if !ctx.is_null() {
        // The page table is left alone, as on every other blocking path: the
        // scheduler detaches from it (on aarch64 with a64.zeroroot=1; without it
        // a stale TTBR0 is harmless until the next user dispatch loads it and
        // flushes the TLB, see `reap_close_space`). Loading 0 here cost a second full flush.
        let kg = crate::kmodgen::switch_out();
        context::cpu_switch_to_sched(ctx, core::ptr::addr_of!(SCHEDULER_CTX[id]));
        crate::kmodgen::switch_in(kg);
    }
} }

fn wait_key(key: FutexKey, uaddr: usize, expected: u32, mono_deadline: Option<u64>, rt: Option<u64>,
            pi: u8, extra: Extra) -> isize {
    // Each pass is one register / re-check / park round. A release that is
    // neither a claimed wake, nor the deadline, nor a deliverable signal (an
    // ignored signal's Blocked -> Ready, a job-control continue) goes round
    // again instead of returning a spurious 0 — Linux's `goto retry` in
    // futex_wait. The value re-check on the next pass still ends it with
    // EAGAIN if the word moved meanwhile.
    let mut kept = matches!(extra, Extra::Owner(_, true));
    loop { unsafe {
        let pid = current_pid();
        // A wall-clock deadline is re-read every pass (a clock step may
        // have moved it).
        let deadline = match rt {
            Some(r) => Some(super::realtime_to_monotonic_ns(r).max(1)),
            None => mono_deadline,
        };

        // ── Phase 1: prepare ────────────────────────────────────────────────
        // Publish the waiter BEFORE looking at user memory.  Any `futex_wake`
        // from here on either finds us Blocked (and wakes us) or finds us
        // still registered (and claims us via `woken`) — it can never find an
        // empty table while we are on our way to sleep.
        let idx = {
            let mut tbl = FUTEX_TABLE.lock();
            let w = FutexWaiter { pid, uaddr, key, pi, handoff: 0, woken: false, tidy: false };
            match extra {
                Extra::None => match tbl.insert(w) {
                    Some(i) => i,
                    None    => return -11, // table full — let the caller retry
                },
                Extra::Owner(o, _) => match { if kept { tbl.leave_kept(Some(&key), pid); } kept = true; tbl.insert(w) } {
                    Some(i) => {
                        PI_QUEUED.fetch_add(1, Ordering::SeqCst);
                        PI_OWNER[i].store(o, Ordering::Relaxed);
                        // The lock may have been taken in user space since the
                        // others queued. The word may have changed again too,
                        // so where the records differ the owner isn't known.
                        tbl.set_owner(&key, |was| if was & !OWNER_GONE == o { was } else { 0 });
                        i
                    }
                    None    => return -11,
                },
                Extra::Ext(a, uid) => match tbl.insert_ext(w, a, uid) {
                    Some(i) => i,
                    None    => return -12,
                },
            }
        };

        // ── Phase 2: re-check, with NO kernel lock held ─────────────────────
        // This is the read that must not happen under a spinlock: the page can
        // be demand-paged/CoW, and `handle_page_fault` takes RUN_QUEUE and the
        // address-space lock (the `82d0cc3` rule).
        let mut current = crate::uaccess::load_user_u32(uaddr);
        // The owner of a PI lock that died before the slot was there woke nobody.
        let mut gone = false;
        if let Extra::Owner(o, _) = extra { if !owner_alive(o) { gone = true; current = None; } }

        // ── Phase 3: commit ────────────────────────────────────────────────
        let handing = {
            let mut tbl = FUTEX_TABLE.lock();

            // A wake aimed at us during phase 2 must NOT be dropped, and must
            // NOT be reported as EAGAIN either: the caller asked to be woken,
            // it was woken, so this is a plain 0.  (A slot that vanished
            // entirely means `remove_waiter` ran — we are being torn down.)
            let (claimed, ho, pi_now) = match tbl.slot[idx] {
                Some(w) if w.pid == pid => (w.woken, w.handoff, w.pi),
                _                       => (true, 0, PI_NO),
            };
            // A PI hand-off in progress (`handoff == 1`): the unlocker is
            // writing our TID into the lock word and will release us when
            // it is there. Park for it whatever the value, the deadline or
            // a signal say — we own the lock already.
            let handing = claimed && ho == 1;
            if claimed && !handing {
                end_wait(&mut tbl, idx, pid, true);
                return claimed_result(ho, pi_now);
            }

            if !handing && current != Some(expected) {
                end_wait(&mut tbl, idx, pid, false);
                // EFAULT for an unreadable word, else EAGAIN — value
                // changed before we could sleep.
                return if gone { 0 } else if current.is_none() { -14 } else { -11 };
            }

            let mut rq = RUN_QUEUE.lock();

            // Don't park on top of a signal that is already pending.
            //
            // `deliver_signal` only ever performs a `Blocked → Ready` wake. A
            // signal raised while this task was still `Running` therefore set
            // `signal_pending` and woke nothing — correct at the time, because
            // a running task collects its signals on the next return to user
            // space. But if that task then descends straight into an *untimed*
            // futex wait, it parks with the bit still set and nothing will ever
            // wake it: no `futex_wake` is coming (the condition it is waiting
            // on is the signal), and `deliver_signal` has already run. The task
            // sleeps forever, and with it every task waiting on whatever it was
            // supposed to do next.
            //
            // Concretely: tokio's SIGCHLD-driven child reaping. A child that
            // exits in the narrow window after `deliver_signal_process` picked
            // a *running* worker thread but before that worker parks strands
            // the notification permanently — the handler never runs, the signal
            // self-pipe is never written, the reactor never learns the child is
            // gone. A short-lived child (`sleep 0`) lands squarely in that
            // window; a long-lived one (`sleep 1`) exits once the runtime has
            // quiesced, when `deliver_signal_process` finds an already-`Blocked`
            // thread and takes the waking path instead.
            //
            // This must be tested here, under the same `RUN_QUEUE` acquisition
            // that sets `Blocked` — `deliver_signal` mutates `signal_pending`
            // under this lock, so checking it before or after reopens exactly
            // the race being closed. Ignored signals must not count (POSIX), so
            // this uses the disposition-aware predicate rather than a bare
            // `pending & !mask`.
            // A clear sigfast hint proves no pending unmasked signal; it is
            // only ever set under RUN_QUEUE (held here), so it is exact now
            // and saves the task + leader lookups (lane playcost6).
            if !handing && !super::current_sig_quiet()
                && super::signal::has_deliverable_signal_locked(&rq, pid) {
                drop(rq);
                // Un-register: we are not going to sleep after all.
                end_wait(&mut tbl, idx, pid, false);
                // Interrupted before parking. `futex_wait_keyed` reports this
                // as a spurious wake (every futex caller re-checks its own
                // condition), `sys_futex` as a restartable interruption. Either
                // way the retry is bounded: returning to user space runs
                // `check_and_deliver_signals`, which delivers the signal, so
                // the next wait parks normally.
                return FUTEX_INTERRUPTED;
            }

            let ti = rq.find_pid_idx(pid);
            if let Some(t) = ti.and_then(|i| rq.task_at_mut(i, pid)) {
                t.set_state(TaskState::Blocked);
                t.blocked_futex = uaddr;
                // Leave no stale poll-channel registration behind: a thread
                // that previously parked in epoll_wait and was released by a
                // signal (or by `futex_wake`) still carries
                // `blocked_on == Some(POLL_WAIT_CHANNEL)`, and `unblock_port`
                // — which every net/vfs readiness edge calls via `wake_poll`
                // — would then yank this futex waiter off its key for an
                // entirely unrelated reason.
                t.blocked_on    = None;
                // A timed waiter records its wake deadline so the poll-deadline
                // tick releases it at timeout even if no FUTEX_WAKE arrives.
                t.poll_deadline = if handing { u64::MAX } else { deadline.unwrap_or(u64::MAX) };
                t.rt_wait = if handing { 0 } else { rt.map_or(0, super::wait_realtime) };
            }
            if deadline.is_some() && !handing { if let Some(i) = ti { rq.note_timed_wait_idx(i); } }
            handing
        };

        // Publish the deadline hint (lock-free fetch_min) so poll_deadline_tick's
        // fast path knows a timed futex waiter is due — mirrors the poll path.
        if let Some(dl) = deadline {
            if !handing { super::register_poll_deadline(dl); }
        }

        let (was_woken, ho, signalled, pi_now, goes_on) = loop {

        // Yield to scheduler.  A wake racing with this switch only makes the
        // task Ready again; the scheduler's on_cpu claim keeps other CPUs from
        // dispatching it until our registers are fully saved.  (`cpu_id()` is
        // stable across this: syscalls run with IRQs masked, so nothing can
        // preempt or migrate us between here and the switch.)
        switch_away();

        // ── Woken: by futex_wake, by the deadline tick, or by signal delivery.
        // Our own slot says which: only a wake sets `woken`. Free it and take
        // the signal verdict in the same FUTEX_TABLE hold (lock order
        // FUTEX_TABLE -> RUN_QUEUE), so a wake can no longer claim this
        // waiter once it has been judged "interrupted": a signal-woken waiter
        // that a FUTEX_WAKE claimed in the gap before it ran returns 0, and
        // one that no wake claimed is out of the table before it restarts.
        {
            let mut tbl = FUTEX_TABLE.lock();
            let (claimed, ho, tidy, pi_now) = match tbl.slot[idx] {
                Some(w) if w.pid == pid => (w.woken, w.handoff, w.woken && w.tidy, w.pi),
                _                       => (true, 0, false, PI_NO), // reclaimed by remove_waiter
            };
            // Woken by a FUTEX_WAKE/REQUEUE that already reset this task's
            // wait fields under RUN_QUEUE: nothing left to do there.
            if tidy && ho == 0 {
                end_wait(&mut tbl, idx, pid, true);
                crate::playstat::FWAIT_TIDY.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
                break (true, 0, false, pi_now, true);
            }
            let mut rq = RUN_QUEUE.lock();
            if claimed && ho == 1 {
                // Released (deadline tick, signal) while a PI hand-off to us
                // is still being written: park again until the unlocker
                // commits it.
                if let Some(t) = rq.find_pid_mut(pid) {
                    t.set_state(TaskState::Blocked);
                    t.blocked_futex = uaddr;
                    t.blocked_on    = None;
                    t.poll_deadline = u64::MAX;
                }
                drop(rq);
                drop(tbl);
                continue; // back to the switch at the top of this loop
            }
            if let Some(t) = rq.find_pid_mut(pid) {
                t.blocked_futex = 0;
                t.poll_deadline = u64::MAX;
                t.rt_wait = 0;
            }
            let signalled = !claimed && super::signal::has_deliverable_signal_locked(&rq, pid);
            // One that was moved to a lock word and then released by neither a wake, a signal nor its deadline: it asks for the
            // lock now, and stays in the queue for that like one that was woken.
            let goes_on = claimed || (pi_now == PI_REQUEUED && !signalled && {
                let end = match rt { Some(r) => Some(super::realtime_to_monotonic_ns(r).max(1)), None => deadline };
                end.is_none_or(|e| super::monotonic_ns() < e)
            });
            end_wait(&mut tbl, idx, pid, goes_on);
            break (claimed, ho, signalled, pi_now, goes_on);
        }
        };

        // A wake was delivered to us — never report it as a timeout or an
        // interruption, however late this task was rescheduled.
        if was_woken { return claimed_result(ho, pi_now); }
        if goes_on { return FUTEX_REQUEUED; }

        // No wake claimed this waiter: a timed one whose deadline has passed
        // reports ETIMEDOUT, one released with a deliverable signal is
        // interrupted, anything else waits again (see the loop comment).
        // The deadline as it stands now: a clock step during the park moved
        // a wall-clock one.
        let deadline = match rt {
            Some(r) => Some(super::realtime_to_monotonic_ns(r).max(1)),
            None => deadline,
        };
        if let Some(dl) = deadline {
            if super::monotonic_ns() >= dl { return -110; } // ETIMEDOUT
        }
        // Moved to the lock word: the first futex is no longer ours to wait on. (Without a signal: the wall clock was set back
        // since the look above. The slot is gone, and the lock is asked for all the same.)
        if pi_now == PI_REQUEUED { return if signalled { -11 } else { FUTEX_REQUEUED }; }
        if signalled { return FUTEX_INTERRUPTED; }
    } }
}

/// One futex of a futex_waitv(2) call.
#[derive(Clone, Copy)]
pub struct WaitvEntry {
    pub uaddr:   usize,
    pub val:     u32,
    pub private: bool,
    /// Its slot while it is registered.
    idx: u16,
}

impl WaitvEntry {
    pub const EMPTY: Self = Self { uaddr: 0, val: 0, private: false, idx: NIL };
    pub fn new(uaddr: usize, val: u32, private: bool) -> Self { Self { uaddr, val, private, idx: NIL } }
}

/// The last entry of `ents` that a wake claimed, as its index. Linux's
/// `futex_unqueue_multiple` reports the last one too.
fn waitv_woken(tbl: &FutexTable, ents: &[WaitvEntry], pid: u32) -> Option<isize> {
    ents.iter().rposition(|e| e.idx != NIL
        && matches!(tbl.slot[e.idx as usize], Some(w) if w.pid == pid && w.woken)).map(|i| i as isize)
}

/// Take every entry out of the table.
fn waitv_clear(tbl: &mut FutexTable, ents: &mut [WaitvEntry], pid: u32) {
    for e in ents {
        if e.idx != NIL { clear_slot(tbl, e.idx as usize, pid); }
        e.idx = NIL;
    }
}

/// futex_waitv(2): wait until one of `ents` is woken; its index.
///
/// The protocol is [`wait_key`]'s, with one slot per entry: register all, then
/// look at the values with no lock held, then park. -EAGAIN if a value differs,
/// -ENOMEM without free slots, -ETIMEDOUT, or [`FUTEX_INTERRUPTED`]; a wake that
/// claimed an entry goes before each of them. The state is in the table and in
/// `ents` on the caller's stack only, so [`remove_waiter`] is all the cleanup
/// that a task killed in here needs.
pub fn futex_wait_multiple(ents: &mut [WaitvEntry], mono_deadline: Option<u64>, rt: Option<u64>) -> isize {
    let pid = current_pid();
    let uid = super::ns::charged_uid();
    let mut err = 0;
    for e in ents.iter_mut() {
        let key = match futex_key(e.uaddr, e.private) { Ok(k) => k, Err(n) => { err = n; break; } };
        let w = FutexWaiter { pid, uaddr: e.uaddr, key, pi: PI_NO, handoff: 0, woken: false, tidy: false };
        match FUTEX_TABLE.lock().insert_ext(w, &AUX_NONE, uid) {
            Some(i) => e.idx = i as u16,
            None    => { err = -12; break; }
        }
    }
    if err != 0 {
        let mut tbl = FUTEX_TABLE.lock();
        // A wake that claimed an earlier entry meanwhile goes first here too.
        let r = waitv_woken(&tbl, ents, pid).unwrap_or(err);
        waitv_clear(&mut tbl, ents, pid);
        return r;
    }
    let deadline_now = || match rt {
        Some(r) => Some(super::realtime_to_monotonic_ns(r).max(1)),
        None    => mono_deadline,
    };
    loop {
        let mut verdict = 0;
        for e in ents.iter() {
            match crate::uaccess::load_user_u32(e.uaddr) {
                Some(v) if v == e.val => {}
                Some(_) => { verdict = -11; break; }
                None    => { verdict = -14; break; }
            }
        }
        let deadline = deadline_now();
        if verdict == 0 && deadline.is_some_and(|d| super::monotonic_ns() >= d) { verdict = -110; }
        {
            let mut tbl = FUTEX_TABLE.lock();
            if let Some(i) = waitv_woken(&tbl, ents, pid) { verdict = i; }
            else if verdict == 0 {
                let mut rq = RUN_QUEUE.lock();
                // Under the hold that parks, as in wait_key.
                if super::signal::has_deliverable_signal_locked(&rq, pid) {
                    verdict = FUTEX_INTERRUPTED;
                } else {
                    let ti = rq.find_pid_idx(pid);
                    if let Some(t) = ti.and_then(|i| rq.task_at_mut(i, pid)) {
                        t.set_state(TaskState::Blocked);
                        t.blocked_futex = ents[0].uaddr;
                        t.blocked_on    = None;
                        t.poll_deadline = deadline.unwrap_or(u64::MAX);
                        t.rt_wait       = rt.map_or(0, super::wait_realtime);
                    }
                    if deadline.is_some() { if let Some(i) = ti { rq.note_timed_wait_idx(i); } }
                    verdict = PARKED;
                }
            }
            if verdict != PARKED {
                waitv_clear(&mut tbl, ents, pid);
                return verdict;
            }
        }
        if let Some(d) = deadline { super::register_poll_deadline(d); }
        unsafe { switch_away(); }

        let expired = deadline_now().is_some_and(|d| super::monotonic_ns() >= d);
        let mut tbl = FUTEX_TABLE.lock();
        let signalled = {
            let mut rq = RUN_QUEUE.lock();
            if let Some(t) = rq.find_pid_mut(pid) {
                t.blocked_futex = 0;
                t.poll_deadline = u64::MAX;
                t.rt_wait = 0;
            }
            super::signal::has_deliverable_signal_locked(&rq, pid)
        };
        let verdict = match waitv_woken(&tbl, ents, pid) {
            Some(i) => i,
            None if expired   => -110,
            None if signalled => FUTEX_INTERRUPTED,
            // Released for none of these reasons: look again, still registered.
            None => continue,
        };
        waitv_clear(&mut tbl, ents, pid);
        return verdict;
    }
}

/// [`futex_wait_multiple`]: the task is marked `Blocked`; never returned.
const PARKED: isize = isize::MIN;

/// Release slot `idx` if it is still this task's registration.
///
/// Guarded by pid because a slot freed by `remove_waiter` may already have been
/// handed to a different waiter.
#[inline]
fn clear_slot(tbl: &mut FutexTable, idx: usize, pid: u32) {
    if matches!(tbl.slot[idx], Some(w) if w.pid == pid) {
        tbl.free(idx);
    }
}

/// The wait of task `pid` in slot `idx` is over. A locker of a PI lock keeps the
/// slot, claimed, while it looks at the word again: until it has the lock or gives
/// up, a dead owner's lock is being passed on, and [`futex_pi_queued`] must say so.
/// [`futex_pi_leave`] frees it, or the next wait. `goes_on`: a requeued waiter goes on
/// to lock: a wake ended its wait, or nothing that gives it a reason to give up.
fn end_wait(tbl: &mut FutexTable, idx: usize, pid: u32, goes_on: bool) {
    let Some(w) = tbl.slot[idx].as_mut().filter(|w| w.pid == pid) else { return };
    if w.pi == PI_LOCKER || (w.pi == PI_REQUEUED && goes_on && w.handoff == 0) { w.woken = true; } else { tbl.free(idx); }
}

/// The caller's FUTEX_LOCK_PI on `uaddr`, which has waited, ends: free the slot it
/// kept.
pub fn futex_pi_leave(uaddr: usize, private: bool) {
    let pid = current_pid();
    let key = futex_key(uaddr, private);
    FUTEX_TABLE.lock().leave_kept(key.ok().as_ref(), pid);
}

/// Wake up to `n` tasks waiting on `uaddr` (a non-private futex, or a kernel
/// address).  Returns the count woken.
///
/// Pass `n = u32::MAX` to wake all waiters.
///
/// A waiter is *claimed* (`FutexWaiter::woken = true`) rather than removed: the
/// waiter owns its slot and frees it on the way out.  Claiming counts as a wake
/// even when the target is not (or no longer) `Blocked` — it may be mid-flight
/// between registering and parking, or already `Ready` because the deadline
/// tick or a signal released it a moment ago.  In both cases the waiter is
/// about to consult its own slot and will return 0, so the wake is delivered
/// exactly once and never silently dropped.
pub fn futex_wake(uaddr: usize, n: u32) -> u32 {
    futex_wake_keyed(uaddr, n, false).max(0) as u32
}

/// [`futex_wake`] with the caller's FUTEX_PRIVATE_FLAG: the count woken, or
/// -EFAULT when no mapping covers `uaddr`.
pub fn futex_wake_keyed(uaddr: usize, n: u32, private: bool) -> isize {
    match futex_key(uaddr, private) {
        Ok(key) => wake_key::<false>(key, n, MATCH_ANY) as isize,
        Err(e)  => e,
    }
}

/// FUTEX_WAKE_BITSET: [`futex_wake_keyed`] of the waiters whose mask has a bit
/// in common with `mask`.
pub fn futex_wake_bitset(uaddr: usize, n: u32, private: bool, mask: u32) -> isize {
    if mask == MATCH_ANY { return futex_wake_keyed(uaddr, n, private); }
    match futex_key(uaddr, private) {
        Ok(key) => wake_key::<true>(key, n, mask) as isize,
        Err(e)  => e,
    }
}

/// Whether `key`'s bucket holds a waiter that a wake could still claim.
fn bucket_has_waiter(tbl: &FutexTable, key: &FutexKey) -> bool {
    let mut i = tbl.head[bucket(key)];
    while i != NIL {
        let cur = i as usize;
        i = tbl.next[cur];
        if let Some(w) = tbl.slot[cur] { if !w.woken && w.key == *key { return true; } }
    }
    false
}

/// `MASKED`: look at the masks. A plain wake is compiled without that test.
fn wake_key<const MASKED: bool>(key: FutexKey, n: u32, mask: u32) -> u32 {
    let mut woken   = 0u32;
    let mut resched = false;

    // Hold FUTEX_TABLE across collection AND wake-up so this serializes
    // completely against futex_wait's register / commit steps.
    {
        let mut tbl = FUTEX_TABLE.lock();
        // No unclaimed waiter on this key: nothing to wake, so do not take
        // RUN_QUEUE (TASKS) at all (lane playcost). FUTEX_TABLE is held, so
        // no waiter can register in between (futex_wait registers under it).
        if n == 0 || !bucket_has_waiter(&tbl, &key) {
            crate::playstat::FWAKE_EMPTY.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
            return 0;
        }
        crate::playstat::FWAKE_LOCKED.fetch_add(1, core::sync::atomic::Ordering::Relaxed);

        // Pick the targets BEFORE taking RUN_QUEUE (lane playcost6): the
        // bucket walk, key compares and claim bookkeeping only need
        // FUTEX_TABLE, which is held throughout, so the set cannot change.
        // RUN_QUEUE is then held only for the per-task state transitions and
        // the wake placement. A wake of more waiters than fit in `cand`
        // takes the rest in further rounds, still under the same holds.
        let mut cand = [0u16; 16];
        let mut rqg = None;
        let mut i = tbl.head[bucket(&key)];
        loop {
            let mut nc = 0usize;
            while i != NIL && woken as usize + nc < n as usize && nc < cand.len() {
                let cur = i as usize;
                i = tbl.next[cur];
                if let Some(w) = tbl.slot[cur] {
                    if MASKED && !tbl.aux_of(cur).unmask & mask == 0 { continue; }
                    if !w.woken && w.key == key { cand[nc] = cur as u16; nc += 1; }
                }
            }
            if nc == 0 { break; }
            let rq = rqg.get_or_insert_with(|| RUN_QUEUE.lock());
            for &c in &cand[..nc] {
                let cur = c as usize;
                let Some(w) = tbl.slot[cur] else { continue };
                // The task is gone (killed between registering and being
                // reaped): drop the stale slot without spending a wake on it.
                let Some(t) = rq.find_pid_mut(w.pid) else {
                    tbl.free(cur);
                    continue;
                };
                let tidy = t.state == TaskState::Blocked;
                if tidy {
                    t.set_state(TaskState::Ready);
                    t.blocked_futex = 0;
                    t.poll_deadline = u64::MAX;
                    t.rt_wait = 0;
                    resched = true;
                }
                if let Some(slot) = tbl.slot[cur].as_mut() { slot.woken = true; slot.tidy = tidy; }
                woken += 1;
            }
            if i == NIL || woken >= n { break; }
        }
        // Phase 2 (lane percpu): queue the wakee(s) now. A single wakee of a
        // user thread's FUTEX_WAKE goes on the waker's CPU (sync wake: the
        // waker usually blocks next and this CPU then picks it; if not, the
        // deferred kick at its syscall return lets an idle CPU steal it).
        let me = unsafe { super::cpu_id() };
        if let Some(rq) = rqg.as_mut() {
            if resched && woken == 1 && super::current_is_user_task(me) {
                rq.flush_woken_sync(Some(me));
            } else {
                rq.flush_woken();
            }
        }
    }

    if resched {
        // One waiter made Ready by a user thread's FUTEX_WAKE: the classic
        // hand-off (mutex unlock, condvar signal) whose waker often blocks
        // next — defer the idle-CPU kick (lane percpu sync wake).
        if woken == 1 { super::wake_up_an_idle_cpu_sync(); } else { super::wake_up_an_idle_cpu(); }
    }
    woken
}

/// Is any task other than `except` parked (or about to park, unclaimed) on
/// the futex `uaddr` names for a (current task, `private`) caller?
///
/// FUTEX_LOCK_PI asks this when it takes a free PI lock word: if other lockers
/// are still queued it must set FUTEX_WAITERS in the word, so the new owner's
/// unlock comes back to the kernel (FUTEX_UNLOCK_PI) and wakes one of them
/// instead of releasing the word in user space past their heads.
pub fn futex_has_waiters(uaddr: usize, private: bool, except: u32) -> bool {
    let Ok(key) = futex_key(uaddr, private) else { return false };
    let tbl = FUTEX_TABLE.lock();
    let mut i = tbl.head[bucket(&key)];
    while i != NIL {
        if let Some(w) = &tbl.slot[i as usize] {
            if !w.woken && w.pid != except && w.key == key { return true; }
        }
        i = tbl.next[i as usize];
    }
    false
}

/// Is a locker of the PI lock at `uaddr` other than `except` still in the queue,
/// woken or not? Then a dead owner's lock is being passed on.
pub fn futex_pi_queued(uaddr: usize, private: bool, except: u32) -> bool {
    let Ok(key) = futex_key(uaddr, private) else { return false };
    let tbl = FUTEX_TABLE.lock();
    let mut i = tbl.head[bucket(&key)];
    while i != NIL {
        if let Some(w) = &tbl.slot[i as usize] {
            if w.pi & PI_LOCKER != 0 && w.pid != except && w.key == key { return true; }
        }
        i = tbl.next[i as usize];
    }
    false
}

/// The caller took the PI lock at `uaddr`, whose word named nobody or a dead
/// task: those who are queued wait for the caller now. Between the exchange of
/// the word and this the caller must not be killed (`ksync::MustFinish`).
pub fn futex_pi_taken(uaddr: usize, private: bool) {
    let me = current_pid();
    if let Ok(key) = futex_key(uaddr, private) { FUTEX_TABLE.lock().set_owner(&key, |_| me); }
}

/// FUTEX_UNLOCK_PI with ownership hand-off (Linux `wake_futex_pi`): the
/// caller (TID `tid`) must own the lock word at `uaddr` (else -EPERM). If a
/// FUTEX_LOCK_PI waiter is queued, the first one becomes the owner — the word
/// is set to its TID | FUTEX_WAITERS before it runs, so no user-space cas
/// can take the lock past it — and its LOCK_PI returns 0 with the lock held.
/// With none queued the word is released to 0 (and any non-PI waiter on it
/// is woken, as before).
///
/// User memory is never touched under `FUTEX_TABLE`, so the hand-off takes
/// three steps: claim the waiter (`handoff = 1`: it may not leave, and parks
/// again if a deadline or signal releases it), write the word with no lock
/// held, then commit (`handoff = 2`) and make it runnable. A claimed waiter
/// killed before the commit (its slot vanishes) has the lock handed on to
/// the next one, or released, unless somebody has taken it over by then. So
/// the word is only exchanged while it names the caller, or the waiter that the
/// caller wrote there last.
///
/// User space can change the word all the time, so the exchange has a bound.
/// After it the claim is taken back, and the whole is tried again later; -EAGAIN
/// if that doesn't help either, or if the caller is being killed.
pub fn futex_unlock_pi(uaddr: usize, private: bool, tid: u32) -> isize {
    const TID_MASK: u32 = 0x3fff_ffff;
    let key = match futex_key(uaddr, private) { Ok(k) => k, Err(e) => return e };
    // The word is only touched through the fault-tolerant uaccess helpers,
    // with no kernel lock held.
    match crate::uaccess::load_user_u32(uaddr) {
        None => return -14,
        Some(w) if w & TID_MASK != tid => return -1, // EPERM
        Some(_) => {}
    }
    let mut holder = tid;
    for _ in 0..1000 {
        // Killed between the steps, the caller would leave the claimed waiter
        // asleep for good.
        crate::ksync::must_finish_begin();
        let r = unlock_pi_round(uaddr, key, tid, &mut holder);
        crate::ksync::must_finish_end();
        if let Some(r) = r { return r; }
        crate::kthread::cond_resched();
        if super::signal::stop_or_exit_pending() { break; }
    }
    if holder == tid { return -11; }
    // The lock is the caller's no more, but of a waiter that died with it: the
    // others take it from there themselves.
    wake_key::<false>(key, u32::MAX, MATCH_ANY);
    0
}

/// The steps of [`futex_unlock_pi`] by the task `tid`. `holder`: whom the word
/// names, the caller or a waiter that died with the lock. `None`: the word kept
/// changing, and nothing is claimed.
fn unlock_pi_round(uaddr: usize, key: FutexKey, tid: u32, holder: &mut u32) -> Option<isize> {
    const WAITERS: u32 = 0x8000_0000;
    const TID_MASK: u32 = 0x3fff_ffff;
    loop {
        // Step 1: claim the first unclaimed PI waiter.
        let pick = {
            let mut tbl = FUTEX_TABLE.lock();
            let mut found = None;
            let mut i = tbl.head[bucket(&key)];
            while i != NIL {
                let cur = i as usize;
                i = tbl.next[cur];
                if let Some(w) = tbl.slot[cur].as_mut() {
                    if w.pi & PI_LOCKER != 0 && !w.woken && w.key == key {
                        w.woken = true;
                        w.handoff = 1;
                        found = Some((cur, w.pid));
                        break;
                    }
                }
            }
            found
        };
        // Step 2: the word names the new owner (or nobody). Lockers add
        // FUTEX_WAITERS, so retry the cas (up to a bound). FUTEX_OWNER_DIED
        // goes with the old ownership. An unreadable word ends it too: step 3
        // still releases the waiter. A word that names somebody else is no
        // longer ours to give away.
        let heir = match pick { Some((_, p)) => crate::pidns::own_v(p), None => 0 };
        let new = if pick.is_some() { heir | WAITERS } else { 0 };
        let mut taken = false;
        let ended = (0..128).any(|_| {
            let Some(w) = crate::uaccess::load_user_u32(uaddr) else { return true };
            taken = w & TID_MASK != *holder;
            taken || crate::uaccess::cmpxchg_user_u32(uaddr, w, new).is_none_or(|seen| seen == w)
        });
        let done = ended && !taken;
        // Either the caller's own word was changed behind its back, or the dead
        // waiter's lock has a new owner, who will pass it on.
        let lost = if *holder == tid { -1 } else { 0 };
        if done { *holder = heir; }
        let Some((idx, pid)) = pick else {
            if taken { return Some(lost); }
            if !done { return None; }
            wake_key::<false>(key, 1, MATCH_ANY);
            return Some(0);
        };
        // Step 3: commit and release the new owner; or take the claim back, and
        // the waiter, made runnable all the same, queues again.
        let committed = {
            let mut tbl = FUTEX_TABLE.lock();
            let mut rq  = RUN_QUEUE.lock();
            let ours = match tbl.slot[idx].as_mut() {
                Some(w) if w.pid == pid && w.handoff == 1 => {
                    w.woken = done;
                    w.handoff = if done { 2 } else { 0 };
                    true
                }
                _ => false,
            };
            // The others wait for the new owner now.
            if ours && done { tbl.set_owner(&key, |_| pid); }
            if ours {
                if let Some(t) = rq.find_pid_mut(pid) {
                    if t.state == TaskState::Blocked {
                        t.set_state(TaskState::Ready);
                        t.blocked_futex = 0;
                        t.poll_deadline = u64::MAX;
                        t.rt_wait = 0;
                    }
                }
                rq.flush_woken();
            }
            ours
        };
        if committed { super::wake_up_an_idle_cpu(); }
        if taken { return Some(lost); }
        if committed { return done.then_some(0); }
        if !done { return None; }
        // The claimed waiter was torn down before it could take the lock:
        // hand it to the next one.
    }
}

/// Does a task (thread) with this pid/tid exist? FUTEX_LOCK_PI answers ESRCH
/// for a lock word whose owner TID names no task, as Linux does.
pub fn task_exists(pid: u32) -> bool {
    RUN_QUEUE.lock().find_pid(pid).is_some()
}

/// Can task `pid` still give back a PI lock?
pub fn owner_alive(pid: u32) -> bool {
    RUN_QUEUE.lock().find_pid(pid).is_some_and(|t| t.state != TaskState::Zombie)
}

/// Task `pid`, a zombie or gone, may have had PI locks: whoever waits for one of
/// them is woken, and the first to get there takes it (Linux: `exit_pi_state_list`).
/// So does a waiter whose lock's owner isn't known.
pub fn owner_died(pid: u32) { owner_ended(pid, false) }

/// Task `pid` runs a new image after an execve: the PI locks that its old image had, or, for a process that another thread's
/// execve goes on with, its old leader, go to who waits for them (Linux: `futex_exec_release`). The word goes on naming a live
/// task until a waiter takes it, and that task can't take it before (EDEADLK).
pub fn owner_execs(pid: u32) { owner_ended(pid, true) }

/// Does the caller, a locker of the PI lock at `uaddr` that has waited, wait for an `owner` that is [`OWNER_GONE`]?
pub fn futex_pi_owner_gone(uaddr: usize, private: bool, owner: u32) -> bool {
    if PI_QUEUED.load(Ordering::SeqCst) == 0 { return false; }
    let Ok(key) = futex_key(uaddr, private) else { return false };
    let me = current_pid();
    let tbl = FUTEX_TABLE.lock();
    let mut i = tbl.head[bucket(&key)];
    while i != NIL {
        let cur = i as usize;
        i = tbl.next[cur];
        if tbl.slot[cur].is_some_and(|w| w.pid == me && w.pi & PI_LOCKER != 0 && w.key == key) {
            return PI_OWNER[cur].load(Ordering::Relaxed) == owner | OWNER_GONE;
        }
    }
    false
}

fn owner_ended(pid: u32, lives: bool) {
    if PI_QUEUED.load(Ordering::SeqCst) == 0 { return; }
    let mut resched = false;
    {
        let mut tbl = FUTEX_TABLE.lock();
        let mut rq  = RUN_QUEUE.lock();
        // The lockers still to be found.
        let mut left = PI_QUEUED.load(Ordering::SeqCst);
        for k in 0..tbl.used.len() {
            if left == 0 { break; }
            let mut bits = tbl.used[k];
            while bits != 0 {
                let i = k * 64 + bits.trailing_zeros() as usize;
                bits &= bits - 1;
                let Some(w) = tbl.slot[i].as_mut() else { continue };
                if w.pi & PI_LOCKER == 0 { continue; }
                left = left.saturating_sub(1);
                let owner = PI_OWNER[i].load(Ordering::Relaxed);
                if owner != pid && owner != 0 { continue; }
                // Also for one that was woken already and has not looked yet.
                if lives { PI_OWNER[i].store(pid | OWNER_GONE, Ordering::Relaxed); }
                if w.woken { continue; }
                let Some(t) = rq.find_pid_mut(w.pid) else { continue };
                w.woken = true;
                if t.state == TaskState::Blocked {
                    t.set_state(TaskState::Ready);
                    t.blocked_futex = 0;
                    t.poll_deadline = u64::MAX;
                    t.rt_wait = 0;
                    w.tidy = true;
                    resched = true;
                }
            }
        }
        if resched { rq.flush_woken(); }
    }
    if resched { super::wake_up_an_idle_cpu(); }
}

/// Drop any pending wait registration for `pid` (futex_waitv has several)
/// without waking it.
///
/// Used when a thread is force-killed while `Blocked` in `futex_wait` (e.g.
/// a sibling reaped by `exit_group`'s group-kill loop, see
/// `kill_next_group_member` in lib.rs), or reaped by the dispatch loop because
/// the kill came just before its switch — its `FUTEX_TABLE` slot would
/// otherwise linger forever since it will never reach the wake path itself.
///
/// A locker of a PI lock that was woken to take the free lock, and never will,
/// passes that wake on: the next one in the queue has no other. A lock that it
/// was given goes to the others too ([`owner_died`]).
pub fn remove_waiter(pid: u32) {
    let mut pass = None;
    let mut tbl = FUTEX_TABLE.lock();
    for k in 0..tbl.used.len() {
        let mut bits = tbl.used[k];
        while bits != 0 {
            let i = k * 64 + bits.trailing_zeros() as usize;
            bits &= bits - 1;
            let Some(w) = tbl.slot[i] else { continue };
            if w.pid != pid { continue; }
            if w.woken && w.handoff == 0 && w.pi & PI_LOCKER != 0 { pass = Some(w.key); }
            tbl.free(i);
        }
    }
    drop(tbl);
    if let Some(key) = pass { wake_key::<false>(key, 1, MATCH_ANY); }
    owner_died(pid);
}

/// Requeue waiters from `uaddr` to `uaddr2`.
///
/// Wakes up to `val` waiters on `uaddr`, and moves up to `requeue_limit` remaining waiters to `uaddr2`.
/// Returns the total number of waiters woken + requeued.
pub fn futex_requeue(uaddr: usize, uaddr2: usize, val: u32, requeue_limit: u32) -> isize {
    futex_requeue_keyed(uaddr, uaddr2, val, requeue_limit, false)
}

/// [`futex_requeue`] with the caller's FUTEX_PRIVATE_FLAG (see [`futex_key`]).
pub fn futex_requeue_keyed(uaddr: usize, uaddr2: usize, val: u32, requeue_limit: u32, private: bool) -> isize {
    let key  = match futex_key(uaddr, private)  { Ok(k) => k, Err(e) => return e };
    let key2 = match futex_key(uaddr2, private) { Ok(k) => k, Err(e) => return e };
    let mut woken    = 0u32;
    let mut requeued = 0u32;
    let mut resched  = false;
    let mut mixed    = false;

    {
        let mut tbl = FUTEX_TABLE.lock();
        let mut rq  = RUN_QUEUE.lock();

        // Walk the bucket as it stands now: a waiter requeued onto a key in
        // the same bucket is appended after `end` and must not be revisited.
        let b = bucket(&key);
        let end = tbl.tail[b];
        let mut i = tbl.head[b];
        while i != NIL {
            let cur = i as usize;
            i = if i == end { NIL } else { tbl.next[cur] };
            let Some(w) = tbl.slot[cur] else { continue };
            // An already-claimed slot belongs to a waiter that is on its way
            // out; it is neither wakeable nor requeueable a second time.
            if w.woken || w.key != key { continue; }
            // Only FUTEX_CMP_REQUEUE_PI may move a waiter of
            // FUTEX_WAIT_REQUEUE_PI (Linux: EINVAL).
            if w.pi == PI_WAIT_RQ { mixed = true; break; }

            if woken < val {
                let Some(t) = rq.find_pid_mut(w.pid) else {
                    tbl.free(cur);
                    continue;
                };
                let tidy = t.state == TaskState::Blocked;
                if tidy {
                    t.set_state(TaskState::Ready);
                    t.blocked_futex = 0;
                    t.poll_deadline = u64::MAX;
                    t.rt_wait = 0;
                    resched = true;
                }
                if let Some(slot) = tbl.slot[cur].as_mut() { slot.woken = true; slot.tidy = tidy; }
                woken += 1;
            } else if requeued < requeue_limit {
                // Only a waiter that has actually parked can be moved: one
                // still in `futex_wait`'s re-check window is about to compare
                // `*uaddr` against its own `expected`, and re-keying it behind
                // its back would make that comparison meaningless. Leaving it
                // on `uaddr` is always safe — it parks there and a later wake
                // on `uaddr` releases it.
                if let Some(t) = rq.find_pid_mut(w.pid) {
                    if t.state == TaskState::Blocked {
                        t.blocked_futex = uaddr2;
                        tbl.rekey(cur, key2, uaddr2);
                        requeued += 1;
                    }
                }
            }
        }
    }

    if resched {
        super::wake_up_an_idle_cpu();
    }

    if mixed { -22 } else { (woken + requeued) as isize }
}

/// The table side of FUTEX_CMP_REQUEUE_PI: up to `max` waiters of
/// FUTEX_WAIT_REQUEUE_PI on `uaddr` become lockers of the PI lock word
/// `uaddr2`. Returns how many, and -EINVAL in the second place when it stopped
/// at a waiter of another kind or one that waits for another lock word.
///
/// Nobody is made runnable here, and the lock word isn't looked at: the caller
/// does that afterwards, with no lock held (see `futex_cmp_requeue_pi` in the
/// system call layer).
pub fn futex_requeue_pi(uaddr: usize, uaddr2: usize, max: u32, private: bool) -> (u32, isize) {
    let key  = match futex_key(uaddr, private)  { Ok(k) => k, Err(e) => return (0, e) };
    let key2 = match futex_key(uaddr2, private) { Ok(k) => k, Err(e) => return (0, e) };
    if key == key2 { return (0, -22); }
    let mut moved = 0u32;
    let mut tbl = FUTEX_TABLE.lock();
    let mut rq  = RUN_QUEUE.lock();
    // As in futex_requeue_keyed: both keys may share a bucket.
    let b = bucket(&key);
    let end = tbl.tail[b];
    let mut i = tbl.head[b];
    while i != NIL && moved < max {
        let cur = i as usize;
        i = if i == end { NIL } else { tbl.next[cur] };
        let Some(w) = tbl.slot[cur] else { continue };
        if w.woken || w.key != key { continue; }
        if w.pi != PI_WAIT_RQ || tbl.aux_of(cur).target != key2 { return (moved, -22); }
        let Some(t) = rq.find_pid_mut(w.pid) else {
            tbl.free(cur);
            continue;
        };
        let parked = t.state == TaskState::Blocked && t.blocked_futex != 0;
        if parked { t.blocked_futex = uaddr2; }
        tbl.rekey(cur, key2, uaddr2);
        if let Some(slot) = tbl.slot[cur].as_mut() {
            slot.pi = PI_REQUEUED;
            PI_QUEUED.fetch_add(1, Ordering::SeqCst);
            PI_OWNER[cur].store(0, Ordering::Relaxed);
            // One that doesn't sleep (about to park, or just released) takes
            // the news on its way and competes for the lock itself.
            if !parked { slot.woken = true; }
        }
        moved += 1;
    }
    (moved, 0)
}
