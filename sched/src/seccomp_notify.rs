//! seccomp user notification: a filter that answers `SECCOMP_RET_USER_NOTIF` hands the call to whoever holds its listener
//! descriptor (`SECCOMP_FILTER_FLAG_NEW_LISTENER`). The calling thread sleeps in [`ask`] until the holder has answered.
//!
//! A [`Listener`] is held by its filter node and, through [`LISTENERS`], by its descriptors, whose number is counted apart
//! (`refs`): with the last one gone every waiting call is answered ENOSYS, and so is every later one. With the last thread
//! gone that has the filter, the descriptor reports POLLHUP.
//!
//! Everything of a listener lies under its spin lock `st`. Nothing is allocated, copied to user space, dropped or woken
//! while it is held. The calling threads and the holders that pass a descriptor must leave by themselves
//! (`ksync::MustFinish`), as the other side may wait for them; both look at their signals.

use alloc::boxed::Box;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::any::Any;
use core::sync::atomic::{AtomicBool, AtomicI64, AtomicU32, Ordering};

use crate::ksync::{KSpinLock, MustFinish};
use crate::seccomp::SeccompData;

const EINPROGRESS: isize = 115;
const ENOENT: isize = 2;
const ENOMEM: isize = 12;
const EBUSY: isize = 16;
const ESRCH: isize = 3;
const ENOSYS: isize = 38;
/// "Interrupted, run it again" for the caller in the kernel, which never shows it to user space.
pub const ERESTARTSYS: isize = 512;

/// The holder of the listener lets the call run.
pub const FLAG_CONTINUE: u32 = 1;

pub const POLLIN: u32 = 1;
pub const POLLOUT: u32 = 4;
pub const POLLHUP: u32 = 0x10;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    /// Nobody has received it.
    New,
    /// Received; the answer is awaited.
    Sent,
    Answered,
}

/// A call that waits for its answer.
#[derive(Clone, Copy)]
struct Call {
    id: u64,
    tid: u32,
    data: SeccompData,
    phase: Phase,
    /// A descriptor is being passed whose number is the answer: no other answer is taken.
    adding: bool,
    val: i64,
    error: i32,
    flags: u32,
}

const PENDING: i64 = i64::MIN;

/// A descriptor on its way to the thread that waits in call `call`; that thread puts it into its table itself.
struct Add {
    call: u64,
    /// The holder's thread that waits for the result.
    tid: u32,
    file: KSpinLock<Option<Box<dyn Any + Send>>>,
    newfd: Option<u32>,
    cloexec: bool,
    /// The number is the call's answer.
    answers: bool,
    result: AtomicI64,
}

struct State {
    /// No descriptor names it any more.
    closed: bool,
    last_id: u64,
    /// Goes up with every change that a poller may wait for.
    seq: u64,
    calls: Vec<Call>,
    adds: Vec<Arc<Add>>,
}

pub struct Listener {
    id: u32,
    /// `SECCOMP_FILTER_FLAG_WAIT_KILLABLE_RECV`: once received, only a fatal signal ends the wait.
    killable: bool,
    refs: AtomicU32,
    /// No thread has the filter: not yet, or not any more.
    unused: AtomicBool,
    /// The pollers know that.
    told: AtomicBool,
    st: KSpinLock<State>,
}

/// The listeners that have descriptors.
static LISTENERS: KSpinLock<Vec<Arc<Listener>>> = KSpinLock::new(Vec::new());
static NEXT: AtomicU32 = AtomicU32::new(1);
static UNUSED_WORK: crate::workqueue::Work = crate::workqueue::Work::new(tell_unused, 0);

/// Puts a file that a holder passed (`file` of [`add_fd`]) into the calling thread's table: `(file, wanted number,
/// close-on-exec)`, the number or -errno. Set once at boot by the kernel, which knows files.
pub type InstallFn = fn(Box<dyn Any + Send>, Option<u32>, bool) -> isize;
static INSTALL: spin::Once<InstallFn> = spin::Once::new();
pub fn set_install(f: InstallFn) { INSTALL.call_once(|| f); }

fn listener_key(id: u32) -> u64 { crate::poll_key(crate::poll_class::SECCOMP, id) }
fn thread_key(tid: u32) -> u64 { crate::poll_key(crate::poll_class::SECCOMP_THREAD, tid) }
/// What the pollers of listener `id` wait for.
pub fn key(id: u32) -> u64 { listener_key(id) }

/// Room for one more entry in the vector `sel` names; the memory is taken with the lock open. False: there is none.
fn grow<S, T>(l: &KSpinLock<S>, sel: impl Fn(&mut S) -> &mut Vec<T>) -> bool {
    let want = { let mut s = l.lock(); let v = sel(&mut s); if v.len() < v.capacity() { return true; } v.capacity().max(2) * 2 };
    let mut new: Vec<T> = Vec::new();
    if new.try_reserve_exact(want).is_err() { return false; }
    let mut s = l.lock();
    let v = sel(&mut s);
    if v.capacity() < new.capacity() {
        new.append(v); // it has the room: more than the old one's capacity
        core::mem::swap(v, &mut new);
    }
    drop(s);
    true // `new`, the old vector now, goes after the lock
}

/// A listener with one descriptor reference, the caller's, for a filter that is about to be installed.
pub fn create(killable: bool) -> Option<Arc<Listener>> {
    let mut seed = [0u8; 8];
    crate::random::fill(&mut seed);
    let l = Arc::new(Listener {
        id: NEXT.fetch_add(1, Ordering::Relaxed),
        killable,
        refs: AtomicU32::new(1),
        unused: AtomicBool::new(true),
        told: AtomicBool::new(false),
        st: KSpinLock::new(State {
            closed: false, last_id: u64::from_ne_bytes(seed), seq: 0, calls: Vec::new(), adds: Vec::new(),
        }),
    });
    loop {
        if !grow(&LISTENERS, |v| v) { return None; }
        let mut v = LISTENERS.lock();
        if v.len() < v.capacity() { v.push(l.clone()); return Some(l); }
    }
}

/// The listener `id` with one more descriptor reference; [`put`] drops it.
pub fn get(id: u32) -> Option<Arc<Listener>> {
    let v = LISTENERS.lock();
    let l = v.iter().find(|l| l.id == id)?;
    l.refs.fetch_add(1, Ordering::Relaxed);
    Some(l.clone())
}

/// A descriptor of listener `id` is gone. With the last one the waiting calls fail.
pub fn put(id: u32) {
    let l = {
        let mut v = LISTENERS.lock();
        let Some(i) = v.iter().position(|l| l.id == id) else { return };
        if v[i].refs.fetch_sub(1, Ordering::Relaxed) != 1 { return; }
        v.swap_remove(i)
    };
    l.st.lock().closed = true;
    loop {
        let tid = {
            let mut s = l.st.lock();
            let Some(c) = s.calls.iter_mut().find(|c| c.phase != Phase::Answered) else { break };
            (c.phase, c.adding, c.error, c.val, c.flags) = (Phase::Answered, false, -(ENOSYS as i32), 0, 0);
            c.tid
        };
        crate::wake_poll_key(thread_key(tid));
    }
}

/// `(events, sequence number for edges)` of listener `id`.
pub fn poll(id: u32) -> (u32, u64) {
    let v = LISTENERS.lock();
    let Some(l) = v.iter().find(|l| l.id == id) else { return (POLLHUP, 0) };
    let unused = l.unused.load(Ordering::Acquire);
    let s = l.st.lock();
    let mut ev = if unused { POLLHUP } else { 0 };
    for c in &s.calls {
        match c.phase { Phase::New => ev |= POLLIN, Phase::Sent => ev |= POLLOUT, Phase::Answered => {} }
    }
    (ev, s.seq.wrapping_mul(2) | unused as u64)
}

extern "C" fn tell_unused(_: usize) {
    loop {
        let l = LISTENERS.lock().iter()
            .find(|l| l.unused.load(Ordering::Acquire) && !l.told.swap(true, Ordering::AcqRel)).map(|l| l.id);
        match l { Some(id) => crate::wake_poll_key(listener_key(id)), None => return }
    }
}

fn interrupted() -> bool { crate::has_deliverable_signal() || crate::signal::stop_or_exit_pending() }

/// What becomes of the call.
pub enum Answer {
    Run,
    Return(isize),
    /// A signal came first: the call is made again after it, or ends with EINTR.
    Interrupted,
}

impl Listener {
    pub fn id(&self) -> u32 { self.id }

    /// A filter node with this listener is about to be installed.
    pub(crate) fn attach(&self) {
        self.told.store(false, Ordering::Release);
        self.unused.store(false, Ordering::Release);
    }

    /// Its filter node is gone. Any context, with the run queue locked too.
    pub(crate) fn detach(&self) {
        self.unused.store(true, Ordering::Release);
        crate::workqueue::queue_work(&UNUSED_WORK);
    }

    fn wake(&self) { crate::wake_poll_key(listener_key(self.id)); }

    /// The calling thread's call `d`: tell the holder and wait for the answer.
    pub(crate) fn ask(&self, d: &SeccompData) -> Answer {
        let _end = MustFinish::new();
        let tid = crate::current_pid();
        let id = loop {
            if !grow(&self.st, |s| &mut s.calls) { return Answer::Return(-ENOMEM); }
            let mut s = self.st.lock();
            if s.closed { return Answer::Return(-ENOSYS); }
            if s.calls.len() == s.calls.capacity() { continue; }
            s.last_id = s.last_id.wrapping_add(1);
            s.seq += 1;
            let id = s.last_id;
            s.calls.push(Call { id, tid, data: *d, phase: Phase::New, adding: false, val: 0, error: 0, flags: 0 });
            break id;
        };
        self.wake();
        let r = self.wait_answer(id, tid);
        // Descriptors that nobody can put into the table any more.
        loop {
            let a = {
                let mut s = self.st.lock();
                match s.adds.iter().position(|a| a.call == id) { Some(i) => s.adds.remove(i), None => break }
            };
            finish_add(&a, -ESRCH);
        }
        r
    }

    /// Wait for the answer to call `id`, which is out of the list afterwards.
    fn wait_answer(&self, id: u64, tid: u32) -> Answer {
        let tag = crate::PollTag::keyed(&[thread_key(tid)], 0);
        loop {
            // Announced first, looked after that: an answer between the two wakes.
            crate::block_on_poll_prepare_tag(u64::MAX, &tag);
            let mut add = None;
            let mut done = None;
            let mut killable = false;
            {
                let mut s = self.st.lock();
                if let Some(i) = s.adds.iter().position(|a| a.call == id) {
                    add = Some(s.adds.remove(i));
                } else if let Some(i) = s.calls.iter().position(|c| c.id == id) {
                    if s.calls[i].phase == Phase::Answered { done = Some(s.calls.remove(i)); }
                    else { killable = self.killable && s.calls[i].phase == Phase::Sent; }
                }
            }
            if let Some(a) = add {
                crate::block_on_poll_cancel();
                self.take_add(&a);
                continue;
            }
            if let Some(c) = done {
                crate::block_on_poll_cancel();
                if c.flags & FLAG_CONTINUE != 0 { return Answer::Run; }
                return Answer::Return(if c.error != 0 { c.error as isize } else { c.val as isize });
            }
            let stop = if killable { crate::signal::fatal_signal_pending() } else { interrupted() };
            if stop {
                crate::block_on_poll_cancel();
                let mut s = self.st.lock();
                let Some(i) = s.calls.iter().position(|c| c.id == id) else { return Answer::Interrupted };
                // An answer that came in meanwhile counts, and a call received meanwhile may have become killable.
                if s.calls[i].phase == Phase::Answered || s.adds.iter().any(|a| a.call == id)
                    || (!killable && self.killable && s.calls[i].phase == Phase::Sent) { continue; }
                s.calls.remove(i);
                return Answer::Interrupted;
            }
            crate::block_on_poll_commit();
        }
    }

    /// Put a passed descriptor into the calling thread's table.
    fn take_add(&self, a: &Arc<Add>) {
        let file = a.file.lock().take();
        let r = match (file, INSTALL.get()) { (Some(f), Some(install)) => install(f, a.newfd, a.cloexec), _ => -ENOSYS };
        if a.answers {
            let mut s = self.st.lock();
            if let Some(c) = s.calls.iter_mut().find(|c| c.id == a.call && c.phase == Phase::Sent) {
                c.adding = false;
                if r >= 0 { (c.phase, c.val, c.error, c.flags) = (Phase::Answered, r as i64, 0, 0); }
            }
        }
        finish_add(a, r);
    }

    /// The next call nobody has received: `(id, kernel tid, data)`. Waits for one; -ENOENT when no thread has the filter.
    pub fn recv(&self) -> Result<(u64, u32, SeccompData), isize> {
        let tag = crate::PollTag::keyed(&[listener_key(self.id)], 0);
        loop {
            crate::block_on_poll_prepare_tag(u64::MAX, &tag);
            let got = {
                let mut s = self.st.lock();
                let got = s.calls.iter_mut().find(|c| c.phase == Phase::New).map(|c| {
                    c.phase = Phase::Sent;
                    (c.id, c.tid, c.data)
                });
                if got.is_some() { s.seq += 1; }
                got
            };
            let r = if let Some(g) = got { Ok(g) }
                else if self.unused.load(Ordering::Acquire) { Err(-ENOENT) }
                else if interrupted() { Err(-ERESTARTSYS) }
                else { crate::block_on_poll_commit(); continue };
            crate::block_on_poll_cancel();
            if r.is_ok() { self.wake(); } // it can be answered now
            return r;
        }
    }

    /// Call `id` could not be handed over: somebody else may receive it.
    pub fn unrecv(&self, id: u64) {
        {
            let mut s = self.st.lock();
            let Some(c) = s.calls.iter_mut().find(|c| c.id == id && c.phase == Phase::Sent && !c.adding) else { return };
            c.phase = Phase::New;
            s.seq += 1;
        }
        self.wake();
    }

    /// Is call `id` received and still waiting?
    pub fn valid(&self, id: u64) -> bool { self.st.lock().calls.iter().any(|c| c.id == id && c.phase == Phase::Sent) }

    /// The answer to call `id`: 0 or -errno.
    pub fn answer(&self, id: u64, val: i64, error: i32, flags: u32) -> isize {
        let tid = {
            let mut s = self.st.lock();
            let Some(c) = s.calls.iter_mut().find(|c| c.id == id) else { return -ENOENT };
            if c.phase != Phase::Sent || c.adding { return -EINPROGRESS; }
            (c.phase, c.val, c.error, c.flags) = (Phase::Answered, val, error, flags);
            c.tid
        };
        crate::wake_poll_key(thread_key(tid));
        0
    }

    /// Give the thread of call `id` a descriptor for `file`, `newfd` if it says so; `answers`: its number is the answer too.
    /// The number there, or -errno (`ERESTARTSYS` too).
    pub fn add_fd(&self, id: u64, file: Box<dyn Any + Send>, newfd: Option<u32>, cloexec: bool, answers: bool) -> isize {
        let _end = MustFinish::new();
        let me = crate::current_pid();
        let a = Arc::new(Add { call: id, tid: me, file: KSpinLock::new(Some(file)), newfd, cloexec, answers,
                               result: AtomicI64::new(PENDING) });
        let tid = loop {
            if !grow(&self.st, |s| &mut s.adds) { return -ENOMEM; }
            let mut s = self.st.lock();
            let busy = s.adds.iter().any(|a| a.call == id);
            let full = s.adds.len() == s.adds.capacity();
            let Some(c) = s.calls.iter_mut().find(|c| c.id == id) else { return -ENOENT };
            if c.phase != Phase::Sent || c.adding { return -EINPROGRESS; }
            if answers && busy { return -EBUSY; }
            if full { continue; }
            if answers { c.adding = true; }
            let tid = c.tid;
            s.adds.push(a.clone());
            break tid;
        };
        crate::wake_poll_key(thread_key(tid));
        let tag = crate::PollTag::keyed(&[thread_key(me)], 0);
        loop {
            crate::block_on_poll_prepare_tag(u64::MAX, &tag);
            let r = a.result.load(Ordering::Acquire);
            if r != PENDING { crate::block_on_poll_cancel(); return r as isize; }
            if interrupted() {
                let mut s = self.st.lock();
                if let Some(i) = s.adds.iter().position(|x| Arc::ptr_eq(x, &a)) {
                    let mine = s.adds.remove(i);
                    if answers { if let Some(c) = s.calls.iter_mut().find(|c| c.id == id) { c.adding = false; } }
                    drop(s);
                    crate::block_on_poll_cancel();
                    drop(mine);
                    return -ERESTARTSYS;
                }
                // The other thread has it in hand and is about to say how it went.
            }
            crate::block_on_poll_commit();
        }
    }
}

fn finish_add(a: &Add, r: isize) {
    a.result.store(r as i64, Ordering::Release);
    crate::wake_poll_key(thread_key(a.tid));
}
