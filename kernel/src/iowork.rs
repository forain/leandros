//! Threads that do I/O for a process after the call that asked for it has returned: for Linux AIO (aio.rs) and io_uring
//! (uring.rs).
//!
//! They are threads of the process (`sched::spawn_io_worker`), as the `iou-wrk` threads of Linux are: a transfer has the
//! memory, the limits and the cgroup it would have in the program's own thread, and a kill, a stop, exec and exit treat them
//! like any other thread. Each piece of work brings the credentials of the thread that asked for it and its own reference to
//! the file. A pool belongs to an address space. It has up to [`MOST`] threads that do one piece at a time, and one, the
//! poller, that watches what is not ready yet. A thread without work ends after [`IDLE_NS`].
//!
//! A killed thread is removed where it sleeps. So a worker sleeps for work with nothing in hand, and does the work itself in a
//! `MustFinish` section, which a kill waits for.

use super::*;
use alloc::boxed::Box;
use alloc::collections::VecDeque;
use alloc::sync::Arc;
use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use sched::cred::IoCred;
use sched::ksync::KWaitQueue;
use sched::share::{Limits, Shares};

/// Threads for transfers, at most.
const MOST: usize = 32;
/// The poller's place among the keys of a pool.
const POLLER: usize = 63;
const IDLE_NS: u64 = 5_000_000_000;
const EAGAIN: isize = -11;
const ENOMEM: isize = -12;
const EOPNOTSUPP: isize = -95;
/// Bytes of kernel memory for all work that is queued, done or watched, and one user's part of it.
const HELD: Limits = Limits { max: 64 << 20, reserve: 8 << 20, share: 32 << 20 };

/// Something to do with an open file.
pub struct Work { pub file: vfs::KeptFile, pub cred: IoCred, /** whose, for `cancel` */ pub tag: (u32, u64),
    /** Err: it can't be done any more, the result is this. */ pub run: Box<dyn FnOnce(Result<vfs::FileRef, isize>) + Send>,
    /** bytes of memory it has besides `run` */ pub bytes: usize,
    /** a write the program was told is under way: done also if it ends with exit_group or execve ([`finish_owed`]) or is killed ([`process_ends`]) */ pub owed: bool }

/// Bytes by user. Its lock is the last one taken.
static USERS: spin::Mutex<Shares> = spin::Mutex::new(Shares::new());
/// Memory that a user pays for until this is dropped.
struct Charge { uid: u32, bytes: usize }
impl Charge {
    /// None: the user has its part, or there is none left.
    fn take(bytes: usize) -> Option<Charge> {
        let p = sched::cred::payer();
        let mut u = USERS.lock();
        HELD.check(p, u.of(p.uid) + bytes, u.total() + bytes).ok()?;
        if u.add_n(p.uid, bytes) { Some(Charge { uid: p.uid, bytes }) } else { None }
    }
}
impl Drop for Charge { fn drop(&mut self) { USERS.lock().sub_n(self.uid, self.bytes); } }

/// What the poller does when a descriptor is ready. `Some(self)` back: it was not, go on watching.
pub trait Watched: Send {
    fn ready(self: Box<Self>, events: u32) -> Option<Box<dyn Watched>>;
    /// The descriptor was closed or names another file now, or the program does not want it any more.
    fn gone(self: Box<Self>, why: isize);
}
struct Watch { id: u64, fd: usize, desc: u32, events: u32, tag: (u32, u64), poll: bool, what: Option<Box<dyn Watched>>, _paid: Charge }

/// While there is `work`, `made` has a place for transfers, and while something is `watched`, the poller's: a thread gives its place
/// back only when nothing is left for it, and whoever fails to start the last one ends what was given to it ([`Pool::start`]).
struct State {
    work: VecDeque<(Work, Charge)>,
    /// Sorted by id. `what` is None while the poller has it in hand.
    watched: Vec<Watch>,
    next: u64,
    /// Places of threads there are or that are being started, and of those that sleep for work and have not been called.
    made: u64,
    idle: u64,
    /// Only workers are left of the process.
    stop: bool,
    /// The process ends or has an execve that can't fail any more: what would be owed is done in the call.
    closing: bool,
}
struct Pool { space: u64, serial: u32, st: spin::Mutex<State>, /** Queued or running. Goes up under `st`. */ owed: AtomicU32, quiet: KWaitQueue }

/// One per address space that has used them.
static POOLS: spin::Mutex<Vec<Arc<Pool>>> = spin::Mutex::new(Vec::new());
static USED: AtomicBool = AtomicBool::new(false);

/// With `aio=1` or `io_uring=1`.
pub fn enable() {
    mm::vmm::set_space_end_hook(space_ended);
    sched::set_thread_exit_hook(thread_exits);
    sched::set_process_end_hook(process_ends);
}

fn key(serial: u32, place: usize) -> u64 { sched::poll_key(sched::poll_class::IO_WORKER, serial.wrapping_mul(64) | place as u32) }

/// The caller's pool; with `make` it is made if need be. Whoever gets one must run on until it is dropped. None: there is none,
/// or the process runs in another one's memory and can't have threads of its own there.
fn mine(make: bool) -> Option<Arc<Pool>> {
    static SERIAL: AtomicU32 = AtomicU32::new(1);
    let space = with_current_address_space(|a| a.id)?;
    if make && sched::borrows_mm() { return None; }
    let there = POOLS.lock().iter().find(|p| p.space == space).cloned();
    if there.is_some() || !make { return there; }
    let st = State { work: VecDeque::new(), watched: Vec::new(), next: 0, made: 0, idle: 0, stop: false, closing: false };
    let new = fscore::room::arc(Pool { space, serial: SERIAL.fetch_add(1, Ordering::Relaxed), st: spin::Mutex::new(st), owed: AtomicU32::new(0), quiet: KWaitQueue::new() }).ok()?;
    let mut t = POOLS.lock();
    if let Some(p) = t.iter().find(|p| p.space == space) { return Some(p.clone()); }
    t.try_reserve(1).ok()?;
    t.push(new.clone());
    USED.store(true, Ordering::Release);
    Some(new)
}

/// The hook of the end of an address space. Nobody runs in it any more; what its threads left undone is given up.
fn space_ended(id: u64) {
    if USED.load(Ordering::Acquire) {
        let gone = { let mut t = POOLS.lock(); t.iter().position(|p| p.space == id).map(|i| t.swap_remove(i)) };
        if let Some(p) = gone {
            let left = { let mut s = p.st.lock(); (core::mem::take(&mut s.work), core::mem::take(&mut s.watched)) };
            // Closing a file may sleep, which this place may not.
            if !left.0.is_empty() || !left.1.is_empty() {
                match sched::workqueue::system() { Some(q) => { let _ = q.queue_fn(move || drop(left)); } None => drop(left) }
            }
        }
    }
    aio::space_ended(id);
}

/// The hook of the end of a thread, whatever ends it.
fn thread_exits() {
    if !USED.load(Ordering::Acquire) || !sched::leaves_io_workers() { return; }
    let _end = MustFinish::new();
    let Some(p) = mine(false) else { return };
    let made = { let mut s = p.st.lock(); s.stop = true; s.idle = 0; s.made };
    for i in 0..64 { if made >> i & 1 != 0 { sched::wake_poll_key(key(p.serial, i)); } }
}

/// The caller is about to end its process with exit_group, or to replace its memory: wait for the writes that are owed, as Linux
/// does (`exit_aio`). Only a kill ends the wait early.
pub fn finish_owed() {
    // A vfork child has no part in the work of the process whose memory it uses.
    if !USED.load(Ordering::Acquire) || sched::borrows_mm() { return; }
    let _end = MustFinish::new();
    let Some(p) = mine(false) else { return };
    p.st.lock().closing = true;
    p.quiet.wait_event_killable_deadline(|| p.owed.load(Ordering::Acquire) == 0, u64::MAX);
}

/// The hook of the end of a process: its threads do the writes that are owed and that no worker has begun, as Linux finishes them
/// after a kill. Whoever queued one comes here later, and the last thread after all others, so none stays behind.
fn process_ends() {
    if !USED.load(Ordering::Acquire) || sched::borrows_mm() { return; }
    let _end = MustFinish::new();
    let Some(p) = mine(false) else { return };
    if p.owed.load(Ordering::Acquire) == 0 { return; }
    let own = IoCred::current();
    loop {
        let next = { let mut s = p.st.lock(); s.work.iter().position(|(w, _)| w.owed).and_then(|i| s.work.remove(i)) };
        let Some((w, _paid)) = next else { break };
        w.cred.adopt();
        (w.run)(Ok(w.file.take()));
        p.is_over(true);
    }
    // The parent is told whose process it was.
    if let Some(c) = own { c.adopt(); }
}

impl Pool {
    /// Somebody else than the poller has taken away what it watched. It sleeps without end while there is something: with
    /// nothing left it has to look, to end after its idle time.
    fn taken(&self) {
        let call = { let mut s = self.st.lock(); let none = s.watched.is_empty(); if none { s.idle &= !(1 << POLLER); } none };
        if call { sched::wake_poll_key(key(self.serial, POLLER)); }
    }
    fn is_over(&self, owed: bool) {
        if owed && self.owed.fetch_sub(1, Ordering::Release) == 1 { self.quiet.wake_all(); }
    }
    /// Start the thread for `place`, which the caller has marked as made.
    fn start(&self, place: usize, frame: usize) -> bool {
        // From now on every use of a file has a reference of its own.
        vfs::fd_table_shared(current_pid());
        if sched::spawn_io_worker(frame, worker, (self.serial as usize) << 6 | place) >= 0 { return true; }
        let (mut work, mut watched) = (VecDeque::new(), Vec::new());
        {
            let mut s = self.st.lock();
            s.made &= !(1 << place);
            // Others may have counted on this thread.
            if s.made & !(1 << POLLER) == 0 { core::mem::swap(&mut work, &mut s.work); }
            if place == POLLER { core::mem::swap(&mut watched, &mut s.watched); }
        }
        for (w, _paid) in work { drop(w.file); (w.run)(Err(EAGAIN)); self.is_over(w.owed); }
        for w in watched { if let Some(w) = w.what { w.gone(EAGAIN); } }
        false
    }
}

/// Have `w` done by a worker. Err: there can be none, or too much is queued, and the caller does it. `frame`: the user frame of the call.
pub fn queue(w: Work, frame: usize) -> Result<(), Work> {
    let Some(p) = mine(true) else { return Err(w) };
    let Some(paid) = Charge::take(core::mem::size_of::<(Work, Charge)>() + core::mem::size_of_val(&*w.run) + w.bytes) else { return Err(w) };
    let most = (4 * sched::active_cpu_count()).clamp(4, MOST);
    let mut started = None;
    let mut s = loop {
        let mut s = p.st.lock();
        if w.owed && s.closing || s.work.try_reserve(1).is_err() { return Err(w); }
        let free = (!s.made).trailing_zeros() as usize;
        // Without any thread one has to be started, also if this call has done so before and that one has ended.
        if s.made & !(1 << POLLER) != 0 { if started.is_some() || s.idle & !(1 << POLLER) != 0 || free >= most { break s; } }
        else if started == Some(false) { return Err(w); }
        s.made |= 1 << free;
        drop(s);
        started = Some(p.start(free, frame));
    };
    if w.owed { p.owed.fetch_add(1, Ordering::Relaxed); }
    s.work.push_back((w, paid));
    let i = (s.idle & !(1 << POLLER)).trailing_zeros() as usize;
    if i < 64 { s.idle &= !(1 << i); }
    drop(s);
    if i < 64 { sched::wake_poll_key(key(p.serial, i)); }
    Ok(())
}

/// Watch `fd` while it is the open file description `desc`. `bytes`: of memory that `what` has besides itself. Err: too much is
/// watched (ENOMEM), or there can be no poller.
pub fn watch(fd: usize, desc: u32, events: u32, tag: (u32, u64), poll: bool, what: Box<dyn Watched>, bytes: usize, frame: usize) -> Result<(), (Box<dyn Watched>, isize)> {
    let Some(p) = mine(true) else { return Err((what, EOPNOTSUPP)) };
    let n = core::mem::size_of::<Watch>() + core::mem::size_of_val(&*what) + bytes;
    // A closed ring may still have its part: the close does not wait for it to come back.
    let Some(paid) = Charge::take(n).or_else(|| if uring::end_closed() { Charge::take(n) } else { None }) else { return Err((what, ENOMEM)) };
    let mut s = loop {
        let mut s = p.st.lock();
        if s.made >> POLLER & 1 != 0 { break s; }
        s.made |= 1 << POLLER;
        drop(s);
        // It may end again before the next look, if this thread does not run for long.
        if !p.start(POLLER, frame) { return Err((what, EAGAIN)); }
    };
    if s.watched.try_reserve(1).is_err() { return Err((what, ENOMEM)); }
    s.next += 1;
    let id = s.next;
    s.watched.push(Watch { id, fd, desc, events, tag, poll, what: Some(what), _paid: paid });
    s.idle &= !(1 << POLLER);
    drop(s);
    sched::wake_poll_key(key(p.serial, POLLER));
    Ok(())
}

pub enum Found { No, Busy, Cancelled }

/// Give up one piece of work with this tag that the caller's process has not begun. `poll`: only of those watched as such.
pub fn cancel(tag: (u32, u64), poll: bool) -> Found {
    let Some(p) = mine(false) else { return Found::No };
    let mut s = p.st.lock();
    if let Some(i) = s.watched.iter().position(|w| w.tag == tag && (w.poll || !poll)) {
        if s.watched[i].what.is_none() { return Found::Busy; }
        let w = s.watched.remove(i);
        drop(s);
        p.taken();
        if let Some(w) = w.what { w.gone(-125); }
        return Found::Cancelled;
    }
    let Some(i) = s.work.iter().position(|(w, _)| w.tag == tag && !poll) else { return Found::No };
    let w = s.work.remove(i);
    drop(s);
    drop(w); // says so itself
    Found::Cancelled
}

/// The last descriptor of ring `ring` is gone: nothing is watched for it any more. What the poller has in hand loses its place
/// too, so that the poller drops it instead of putting it back.
pub fn ring_gone(ring: u32) {
    if !USED.load(Ordering::Acquire) { return; }
    // From the last to the first: a pool that goes meanwhile has the last one put in its place, which was seen.
    let mut i = POOLS.lock().len();
    while i > 0 {
        i -= 1;
        let Some(p) = POOLS.lock().get(i).cloned() else { continue };
        loop {
            let w = { let mut s = p.st.lock(); s.watched.iter().rposition(|w| w.tag.0 == ring).map(|i| s.watched.remove(i)) };
            if w.is_none() { break; }
            p.taken();
        }
    }
}

fn find(serial: u32) -> Option<Arc<Pool>> { POOLS.lock().iter().find(|p| p.serial == serial).cloned() }

extern "C" fn worker(arg: usize) -> ! {
    let (serial, place) = ((arg >> 6) as u32, arg & 63);
    let frame = sched::io_worker_frame();
    // Until when to wait for work.
    let mut until = monotonic_ns() + IDLE_NS;
    loop {
        // Ends or stops here with the process.
        sched::signal::check_and_deliver_signals(frame);
        let did = {
            let _end = MustFinish::new();
            match find(serial) {
                None => None,
                Some(p) if place == POLLER => p.look(until),
                Some(p) => p.next(place, until),
            }
        };
        match did {
            None => sched::exit(0),
            Some(true) => until = monotonic_ns() + IDLE_NS,
            Some(false) => {}
        }
        if did == Some(false) && place != POLLER {
            sched::block_on_poll_prepare_tag(until, &sched::PollTag::keyed(&[key(serial, place)], 0));
            let called = { let _end = MustFinish::new(); find(serial).map_or(true, |p| p.st.lock().idle >> place & 1 == 0) };
            if called || interrupted() || sched::signal::stop_or_exit_pending() { sched::block_on_poll_cancel(); } else { sched::block_on_poll_commit(); }
        } else if did == Some(false) {
            watch_wait(serial);
        }
    }
}

impl Pool {
    /// One piece of work. True: done; false: there is none, and the place is marked as idle; None: the thread ends.
    fn next(&self, place: usize, until: u64) -> Option<bool> {
        let (w, _paid) = {
            let mut s = self.st.lock();
            s.idle &= !(1 << place);
            match s.work.pop_front() {
                Some(w) => w,
                None if s.stop || monotonic_ns() >= until => { s.made &= !(1 << place); return None; }
                None => { s.idle |= 1 << place; return Some(false); }
            }
        };
        w.cred.adopt();
        (w.run)(Ok(w.file.take()));
        self.is_over(w.owed);
        Some(true)
    }

    /// What is watched now: id, descriptor, description, events.
    fn list(&self) -> Vec<(u64, usize, u32, u32)> {
        let n = self.st.lock().watched.len();
        let mut v = Vec::new();
        if v.try_reserve(n).is_err() { return v; }
        let s = self.st.lock();
        // What came since is seen in the next round: it calls the poller.
        v.extend(s.watched.iter().take(n).map(|w| (w.id, w.fd, w.desc, w.events)));
        v
    }

    /// One round of the poller over what is watched. True: something was ready; false: nothing; None: the thread ends.
    fn look(&self, until: u64) -> Option<bool> {
        {
            let mut s = self.st.lock();
            if s.stop || s.watched.is_empty() && monotonic_ns() >= until { s.made &= !(1 << POLLER); return None; }
            s.idle |= 1 << POLLER;
        }
        let mut any = false;
        for (id, fd, desc, events) in self.list() {
            let now = probe_fd_events_seq_inner(current_pid(), fd, events, 0, desc).map(|r| r.0);
            if now == Some(0) { continue; }
            let what = { let mut s = self.st.lock(); s.watched.binary_search_by_key(&id, |w| w.id).ok().and_then(|i| s.watched[i].what.take()) };
            let Some(what) = what else { continue };
            any = true;
            let back = match now { Some(ev) => what.ready(ev), None => { what.gone(-125); None } };
            // No place any more: `back` goes, after the lock.
            let mut s = self.st.lock();
            if let Ok(i) = s.watched.binary_search_by_key(&id, |w| w.id) {
                if back.is_some() { s.watched[i].what = back; } else { s.watched.remove(i); }
            }
        }
        Some(any)
    }
}

/// The poller sleeps until one of its descriptors changes or another one comes.
fn watch_wait(serial: u32) {
    let pid = current_pid();
    let gen = poll_gen();
    let mut set = sched::PollSet::new();
    set.add_key(key(serial, POLLER));
    let mut deadline = monotonic_ns() + IDLE_NS;
    let ready = |set: Option<&mut sched::PollSet>| {
        let _end = MustFinish::new();
        let Some(p) = find(serial) else { return (true, 0) };
        let list = p.list();
        let mut set = set;
        for &(_, fd, desc, events) in &list {
            match probe_fd_events_seq_inner(pid, fd, events, 0, desc) {
                Some((0, _, tag)) => if let Some(s) = set.as_deref_mut() { poll_set_add(s, pid, &tag, 0) },
                _ => return (true, 0),
            }
        }
        let called = p.st.lock().idle >> POLLER & 1 == 0;
        (called, list.len())
    };
    let (now, n) = ready(Some(&mut set));
    if now { return; }
    if n > 0 { deadline = u64::MAX; }
    // Nothing is held in the sleep: the thread may be removed there.
    poll_block(deadline == u64::MAX, deadline, Some(set), gen, || ready(None).0 || sched::signal::stop_or_exit_pending());
}
