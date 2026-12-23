//! Real-time signal queue (SIGRTMIN..=SIGRTMAX, signals 32..=64).
//!
//! A standard signal has one pending instance: the `signal_pending` bit plus
//! the payload slot `Task::signal_info[signo - 1]`. A real-time signal must
//! queue: every `sigqueue`/`kill` of it is a separate instance with its own
//! `siginfo` (`si_value` above all), delivered in FIFO order (POSIX, Linux
//! `struct sigqueue`). The instances beyond what the per-task slot holds live
//! here, in one fixed pool, guarded by RUN_QUEUE like every
//! other pending-signal field — no allocation, so a post from IRQ context
//! (a POSIX-timer expiry) is as safe as before.
//!
//! The layout rule, which every producer and consumer of an RT signal keeps:
//!
//! * **thread-private** instances (`shared == false`, `owner` = the thread
//!   id): the oldest is in the thread's `signal_info` slot with its
//!   `signal_pending` bit set, exactly like a standard signal; the newer
//!   ones queue here. Consuming the slot refills it from here
//!   ([`RtQueue::pop`]) and keeps the bit set while anything was refilled.
//! * **process-level** instances (`shared == true`, `owner` = the tgid):
//!   ALL of them queue here, the leader's `shared_signal_pending` bit set
//!   while any remains. The leader's slot is not used for them, because it
//!   is also the leader's own thread-private slot — sharing it is what made a
//!   standard signal's process-level and leader-private instances coalesce.
//!   The bit without an entry is a `kill` that found no room: it is delivered
//!   as `SI_USER` without a sender, as on Linux.
//!
//! A POSIX timer (`SI_TIMER`) never queues a second instance of its own: it
//! owns at most one pending signal and counts further expiries as overruns,
//! as on Linux (`posix_timer_event` re-uses the timer's preallocated
//! sigqueue). Two timers sharing a signal each get theirs.
//!
//! ## Limits
//!
//! Every queued instance is charged to the real user of the receiving task, in its user namespace, and to the creator of each user
//! namespace above it (Linux `ucounts`): the first level may hold RLIMIT_SIGPENDING of the receiving process, the others the default.
//! Above it `sigqueue` gets EAGAIN, and a `kill` still makes the signal pending but adds no instance. A POSIX timer pays for its
//! instance when it is created and keeps the room for it, so an expiry never finds the pool full. The first thread-private instance
//! is in the thread's own slot and takes no room here; it isn't counted, and neither are standard signals.
//!
//! What the namespaces of a creator hold is counted apart from what the creator's own processes hold, and the last part of the pool
//! ([`RESERVE`]) is for root of the initial namespace: the system's daemons get their timers and signals whatever others queue.
//! All namespaces made by one user share one allowance of [`PER_USER`], as on Linux; that goes for containers started by root, too.

use crate::ns::{self, NsId};
use crate::task::{Pid, SigInfo};

/// First real-time signal number (Linux kernel `SIGRTMIN`; libcs reserve the
/// first two or three for themselves and report a higher `SIGRTMIN()`).
pub const SIGRTMIN: u32 = 32;
/// Last signal number (`_NSIG`).
pub const SIGRTMAX: u32 = 64;

/// Queued instances across the whole system.
pub const RTQ_MAX: usize = 16384;
/// Default RLIMIT_SIGPENDING: no single user can fill the pool.
pub const PER_USER: u64 = RTQ_MAX as u64 / 4;
/// Part of the pool that only root of the initial namespace gets.
const RESERVE: usize = RTQ_MAX / 4;
/// Counters of (user namespace, user): one for each instance and one for each namespace creator above them.
const USERS: usize = 2 * RTQ_MAX;
const HASH: usize = 256;

#[inline]
pub const fn is_rt(signo: u32) -> bool { signo >= SIGRTMIN && signo <= SIGRTMAX }

/// Who pays for an instance: user namespace, real uid, and the limit of the receiving process.
pub type Payer = (NsId, u32, u64);

/// Payers that may use the reserve.
fn first(p: Payer) -> bool { p.0 == 0 && p.1 == 0 }
/// Instances the pool may hold when `p` adds one.
fn room(p: Payer) -> usize { if first(p) { RTQ_MAX } else { RTQ_MAX - RESERVE } }

// All-zero is "empty" everywhere below: links are index + 1, 0 is none.
#[derive(Clone, Copy)]
struct RtEntry {
    /// Thread id (private) or tgid (shared).
    owner:  Pid,
    shared: bool,
    sig:    u8,
    /// Posted by a POSIX timer, which has paid for it already.
    timer:  bool,
    /// The user counter charged; 0 for a timer's.
    user:   u16,
    next:   u16,
    info:   SigInfo,
}

#[derive(Clone, Copy)]
struct User {
    ns:   NsId,
    /// The counter of the namespace's creator, charged together with this one.
    up:   u16,
    next: u16,
    uid:  u32,
    n:    u32,
    /// Counts what the namespaces made by this user hold, not its own processes.
    made: bool,
}

struct Store {
    e:     [RtEntry; RTQ_MAX],
    /// Per bucket: the oldest and the newest entry.
    head:  [u16; HASH],
    tail:  [u16; HASH],
    free:  u16,
    /// Entries used at least once; the ones above are free without being linked.
    fresh: u16,
    u:     [User; USERS],
    uhead: [u16; HASH],
    ufree: u16,
    ufresh: u16,
    /// Instances of timers, all others, and timers that hold a reservation.
    timers: usize,
    used:   usize,
    reserved: usize,
    /// User counters in use.
    users: usize,
}

struct Cell(core::cell::UnsafeCell<Store>);
// SAFETY: only `RtQueue` reaches it, and the one `RtQueue` is a field of the run queue, behind RUN_QUEUE.
unsafe impl Sync for Cell {}
/// Outside `RunQueue`, so that it is zeroed memory and not part of the kernel image.
static STORE: Cell = Cell(core::cell::UnsafeCell::new(Store {
    e: [RtEntry { owner: 0, shared: false, sig: 0, timer: false, user: 0, next: 0, info: SigInfo::NONE }; RTQ_MAX],
    head: [0; HASH], tail: [0; HASH], free: 0, fresh: 0,
    u: [User { ns: 0, up: 0, next: 0, uid: 0, n: 0, made: false }; USERS],
    uhead: [0; HASH], ufree: 0, ufresh: 0, timers: 0, used: 0, reserved: 0, users: 0,
}));

/// The system's one real-time signal queue. `new` is for the run queue only.
pub struct RtQueue { _one: () }

#[inline]
fn bucket(owner: Pid, shared: bool, sig: u32) -> usize {
    (((owner as usize) << 6 | (sig as usize & 63)) << 1 | shared as usize).wrapping_mul(0x9E37_79B9) >> 12 & (HASH - 1)
}
#[inline]
fn ubucket(ns: NsId, uid: u32) -> usize { (uid as usize ^ (ns as usize) << 16).wrapping_mul(0x9E37_79B9) >> 12 & (HASH - 1) }

impl RtQueue {
    pub const fn new() -> Self { Self { _one: () } }

    fn st(&mut self) -> &mut Store { unsafe { &mut *STORE.0.get() } } // SAFETY: see `Cell`
    fn sr(&self) -> &Store { unsafe { &*STORE.0.get() } } // SAFETY: see `Cell`

    /// Queue one instance and charge it to `payer`. False when the payer is at its limit or the pool is full.
    pub fn push(&mut self, owner: Pid, shared: bool, sig: u32, info: SigInfo, payer: Payer) -> bool {
        self.push_within(owner, shared, sig, info, payer, room(payer))
    }

    /// Queue again an instance that was popped in the same hold: its place is still free, whoever uses the reserve.
    pub fn push_back(&mut self, owner: Pid, shared: bool, sig: u32, info: SigInfo, (ns, uid, _): Payer) -> bool {
        self.push_within(owner, shared, sig, info, (ns, uid, u64::MAX), RTQ_MAX)
    }

    fn push_within(&mut self, owner: Pid, shared: bool, sig: u32, info: SigInfo, payer: Payer, room: usize) -> bool {
        let s = self.st();
        if owner == 0 || s.used + s.reserved.max(s.timers) >= room { return false; }
        let Some(user) = s.charge(payer) else { return false };
        s.used += 1;
        s.insert(RtEntry { owner, shared, sig: sig as u8, timer: false, user, next: 0, info });
        true
    }

    /// Queue the instance of a timer, which has room for it ([`reserve`](Self::reserve)).
    pub fn push_timer(&mut self, owner: Pid, shared: bool, sig: u32, info: SigInfo) -> bool {
        let s = self.st();
        if owner == 0 || s.used + s.timers >= RTQ_MAX { return false; }
        s.timers += 1;
        s.insert(RtEntry { owner, shared, sig: sig as u8, timer: true, user: 0, next: 0, info });
        true
    }

    /// Room for one timer's instance, charged to `payer`: a token for [`unreserve`](Self::unreserve).
    pub fn reserve(&mut self, payer: Payer) -> Option<u16> {
        let s = self.st();
        if s.used + (s.reserved + 1).max(s.timers) > room(payer) { return None; }
        let user = s.charge(payer)?;
        s.reserved += 1;
        Some(user)
    }

    pub fn unreserve(&mut self, token: u16) {
        if token == 0 { return; }
        let s = self.st();
        s.reserved -= 1;
        s.uncharge(token);
    }

    /// Whether one more instance is within the limits of `payer`.
    pub fn fits(&self, payer: Payer) -> bool { self.sr().chain(payer, &mut [(0, 0); DEPTH]).is_some() }

    /// Instances and timers charged to user `uid` of namespace `ns`.
    pub fn charged(&self, ns: NsId, uid: u32) -> u32 {
        let s = self.sr();
        match s.find_user(ns, uid, false) { 0 => 0, i => s.u[i as usize - 1].n }
    }

    /// Dequeue the oldest instance of `sig` queued for `(owner, shared)`.
    pub fn pop(&mut self, owner: Pid, shared: bool, sig: u32) -> Option<SigInfo> {
        self.st().remove_first(owner, shared, sig, |_| true)
    }

    fn any(&self, owner: Pid, shared: bool, sig: u32, f: impl Fn(&RtEntry) -> bool) -> bool {
        let s = self.sr();
        let mut i = s.head[bucket(owner, shared, sig)];
        while i != 0 {
            let x = &s.e[i as usize - 1];
            if x.owner == owner && x.shared == shared && x.sig as u32 == sig && f(x) { return true; }
            i = x.next;
        }
        false
    }

    /// Whether any instance of `sig` is queued for `(owner, shared)`.
    pub fn has(&self, owner: Pid, shared: bool, sig: u32) -> bool { self.any(owner, shared, sig, |_| true) }

    /// Whether an instance of `sig` from POSIX timer `timerid` is queued for
    /// `(owner, shared)`: a timer keeps at most one pending signal and counts
    /// the rest as overruns.
    pub fn has_timer(&self, owner: Pid, shared: bool, sig: u32, timerid: i32) -> bool {
        self.any(owner, shared, sig, |x| x.timer && x.info.si_pid == timerid)
    }

    /// Drop the instance a deleted timer left behind.
    pub fn drop_timer(&mut self, owner: Pid, shared: bool, sig: u32, timerid: i32) {
        while self.st().remove_first(owner, shared, sig, |x| x.timer && x.info.si_pid == timerid).is_some() {}
    }

    /// Hand every thread-private entry of `from` to `to` (a non-leader exec taking
    /// over the leader's pid: its private queue follows it), in front of what `to` has.
    pub fn rekey(&mut self, from: Pid, to: Pid) {
        let s = self.st();
        if s.used + s.timers == 0 || from == 0 || to == 0 || from == to { return; }
        for sig in SIGRTMIN..=SIGRTMAX {
            let mut old = 0;
            let mut i = s.head[bucket(to, false, sig)];
            while i != 0 {
                let x = &s.e[i as usize - 1];
                if x.owner == to && !x.shared && x.sig as u32 == sig { old += 1; }
                i = x.next;
            }
            let mut moved = false;
            while let Some(i) = s.unlink_first(from, false, sig, |_| true) {
                s.e[i as usize - 1].owner = to;
                s.link(i);
                moved = true;
            }
            if !moved { continue; }
            for _ in 0..old {
                if let Some(i) = s.unlink_first(to, false, sig, |_| true) { s.link(i); }
            }
        }
    }

    /// Drop every entry owned by `owner` (its task slot is being freed: the
    /// pid may be reused, and nothing can dequeue them any more).
    pub fn purge(&mut self, owner: Pid) {
        let s = self.st();
        if owner == 0 { return; }
        for sig in SIGRTMIN..=SIGRTMAX {
            if s.used + s.timers == 0 { return; }
            for shared in [false, true] {
                while s.remove_first(owner, shared, sig, |_| true).is_some() {}
            }
        }
    }
}

/// Counters one instance can be charged to: the user's own, and one for each level of user namespaces.
const DEPTH: usize = ns::MAX_USERNS_LEVEL as usize + 2;

impl Store {
    fn insert(&mut self, x: RtEntry) {
        let i = if self.free != 0 {
            let i = self.free;
            self.free = self.e[i as usize - 1].next;
            i
        } else {
            self.fresh += 1; // the callers have checked that there is one
            self.fresh
        };
        self.e[i as usize - 1] = x;
        self.link(i);
    }

    /// Append entry `i` to the bucket of its owner and signal.
    fn link(&mut self, i: u16) {
        let x = &mut self.e[i as usize - 1];
        x.next = 0;
        let b = bucket(x.owner, x.shared, x.sig as u32);
        match self.tail[b] { 0 => self.head[b] = i, t => self.e[t as usize - 1].next = i }
        self.tail[b] = i;
    }

    fn unlink_first(&mut self, owner: Pid, shared: bool, sig: u32, f: impl Fn(&RtEntry) -> bool) -> Option<u16> {
        let b = bucket(owner, shared, sig);
        let (mut prev, mut i) = (0u16, self.head[b]);
        while i != 0 {
            let x = self.e[i as usize - 1];
            if x.owner == owner && x.shared == shared && x.sig as u32 == sig && f(&x) {
                match prev { 0 => self.head[b] = x.next, p => self.e[p as usize - 1].next = x.next }
                if self.tail[b] == i { self.tail[b] = prev; }
                return Some(i);
            }
            prev = i;
            i = x.next;
        }
        None
    }

    fn remove_first(&mut self, owner: Pid, shared: bool, sig: u32, f: impl Fn(&RtEntry) -> bool) -> Option<SigInfo> {
        let i = self.unlink_first(owner, shared, sig, f)?;
        let x = &mut self.e[i as usize - 1];
        let (info, user, timer) = (x.info, x.user, x.timer);
        x.owner = 0;
        x.next = self.free;
        self.free = i;
        if timer { self.timers -= 1; } else { self.used -= 1; self.uncharge(user); }
        Some(info)
    }

    fn find_user(&self, ns: NsId, uid: u32, made: bool) -> u16 {
        let mut i = self.uhead[ubucket(ns, uid)];
        while i != 0 {
            let u = &self.u[i as usize - 1];
            if u.ns == ns && u.uid == uid && u.made == made { break; }
            i = u.next;
        }
        i
    }

    /// The counters `payer` needs and doesn't have yet, innermost first in `new`, and the first one that exists (0: none).
    /// `None` when one of them is at its limit.
    fn chain(&self, (mut ns, mut uid, limit): Payer, new: &mut [(NsId, u32); DEPTH]) -> Option<(usize, u16)> {
        if limit == 0 { return None; }
        let mut k = 0;
        let top = loop {
            // The first level is the user itself, the others are creators of namespaces.
            let i = self.find_user(ns, uid, k > 0);
            if i != 0 { break i; }
            new[k] = (ns, uid);
            k += 1;
            if ns == 0 || k == DEPTH { break 0; }
            uid = ns::owner(ns).0;
            ns = ns::parent(ns);
        };
        let mut i = top;
        let mut lim = if k == 0 { limit } else { PER_USER };
        while i != 0 {
            let u = &self.u[i as usize - 1];
            if u.n as u64 >= lim { return None; }
            lim = PER_USER;
            i = u.up;
        }
        Some((k, top))
    }

    fn charge(&mut self, payer: Payer) -> Option<u16> {
        let mut new = [(0, 0); DEPTH];
        let (k, top) = self.chain(payer, &mut new)?;
        if self.users + k > if first(payer) { USERS } else { USERS - USERS / 4 } { return None; }
        let mut leaf = top;
        for (level, &(ns, uid)) in new[..k].iter().enumerate().rev() {
            // There is one: `users` counts them.
            let i = if self.ufree != 0 {
                let i = self.ufree;
                self.ufree = self.u[i as usize - 1].next;
                i
            } else {
                self.ufresh += 1;
                self.ufresh
            };
            self.users += 1;
            let b = ubucket(ns, uid);
            self.u[i as usize - 1] = User { ns, up: leaf, next: self.uhead[b], uid, n: 0, made: level > 0 };
            self.uhead[b] = i;
            leaf = i;
        }
        let mut i = leaf;
        while i != 0 { let u = &mut self.u[i as usize - 1]; u.n += 1; i = u.up; }
        Some(leaf)
    }

    /// Along the links made when it was charged: the namespaces themselves may be gone.
    fn uncharge(&mut self, mut i: u16) {
        while i != 0 {
            let u = &mut self.u[i as usize - 1];
            u.n -= 1;
            let (n, up) = (u.n, u.up);
            if n == 0 { self.free_user(i); }
            i = up;
        }
    }

    fn free_user(&mut self, i: u16) {
        let u = self.u[i as usize - 1];
        let b = ubucket(u.ns, u.uid);
        if self.uhead[b] == i {
            self.uhead[b] = u.next;
        } else {
            let mut p = self.uhead[b];
            while p != 0 {
                let next = self.u[p as usize - 1].next;
                if next == i { self.u[p as usize - 1].next = u.next; break; }
                p = next;
            }
        }
        self.u[i as usize - 1].next = self.ufree;
        self.ufree = i;
        self.users -= 1;
    }
}
