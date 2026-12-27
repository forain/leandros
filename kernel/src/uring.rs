//! io_uring: io_uring_setup, io_uring_enter, io_uring_register. Boot option `io_uring=1`; without it ENOSYS, and programs use
//! epoll and threads.
//!
//! A ring is an open file. Its memory, the two queues and the array of requests, are frames of the kernel that the program maps
//! and that the kernel reads and writes through the direct map. Nothing the program can write there is believed: the kernel's
//! own positions ([`State`]) count, each request is copied once, and the program's own positions only say how many entries
//! there are, at most as many as the queue has.
//!
//! A request runs in io_uring_enter if it can end there without a wait. A transfer of a file at a position, and an fsync, goes to
//! a worker of the process (iowork.rs); what waits for a pipe, a socket or the like is watched by the process's poller, and done
//! when the descriptor is ready. A ring is known by a number that is never used again: a request has a reference to the ring but
//! the ring none to a request, and the last close ends what is only watched for it.
//!
//! docs/kernel/syscalls.md says which requests and flags there are.

use super::*;
use super::aio::{no_restart, one, transfer, vector, Bell, Op};
use super::iowork::{self, Found, Watched, Work};
use alloc::boxed::Box;
use alloc::collections::{BTreeMap, VecDeque};
use alloc::sync::Arc;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use sched::cred::IoCred;
use sched::share::{Limits, Shares};

static ON: AtomicBool = AtomicBool::new(false);

/// `io_uring=1`.
pub fn enable() {
    iowork::enable();
    vfs::uring_hooks(hold, poll);
    ON.store(true, Ordering::Release);
}
#[inline]
pub fn on() -> bool { ON.load(Ordering::Acquire) }

const ENOENT: isize = -2;
const EINTR: isize = -4;
const ENXIO: isize = -6;
const EBADF: isize = -9;
const EAGAIN: isize = -11;
const ENOMEM: isize = -12;
const EFAULT: isize = -14;
const EBUSY: isize = -16;
const EINVAL: isize = -22;
const ETIME: isize = -62;
const EOPNOTSUPP: isize = -95;
const EALREADY: isize = -114;
const ECANCELED: isize = -125;

const PAGE: usize = 4096;
/// Pages of all rings together.
const PAGES_MAX: usize = 16384;
const SQ_MOST: u32 = 32768;
const CQ_MOST: u32 = 2 * SQ_MOST;

// Where things are in the first region. The requests are the second one, the array of their numbers comes after the completions.
const SQ_HEAD: usize = 0;
const SQ_TAIL: usize = 64;
const CQ_HEAD: usize = 128;
const CQ_TAIL: usize = 192;
const SQ_MASK: usize = 256;
const CQ_MASK: usize = 260;
const SQ_ENTRIES: usize = 264;
const CQ_ENTRIES: usize = 268;
const SQ_DROPPED: usize = 272;
const SQ_FLAGS: usize = 276;
const CQ_FLAGS: usize = 280;
const CQ_OVERFLOW: usize = 284;
const CQES: usize = 320;
/// In SQ_FLAGS: completions wait for room, call io_uring_enter.
const FLAG_CQ_OVERFLOW: u32 = 2;

struct State {
    /// How far the kernel is: requests taken, completions given.
    sq_head: u32,
    cq_tail: u32,
    dropped: u32,
    /// Completions that found no room, in order. Room for all that are running is made before a request is taken.
    late: VecDeque<[u64; 2]>,
    running: usize,
    bell: Option<Arc<Bell>>,
}

struct Ring {
    id: u32,
    /// Frames of the two regions.
    ring: Vec<usize>,
    sqes: Vec<usize>,
    sq: u32,
    cq: u32,
    /// Where the array is.
    array: usize,
    payer: u32,
    st: spin::Mutex<State>,
    /// Completions so far.
    news: AtomicU64,
}

/// By number; with the count of its descriptors. One with none is closed, and stays until [`end`] is through with it.
static RINGS: spin::Mutex<BTreeMap<u32, (Arc<Ring>, u32)>> = spin::Mutex::new(BTreeMap::new());
/// How many of them are closed.
static CLOSED: AtomicU32 = AtomicU32::new(0);
/// Pages by user.
static USERS: spin::Mutex<Shares> = spin::Mutex::new(Shares::new());

fn key(id: u32) -> u64 { sched::poll_key(sched::poll_class::URING, id) }
/// Whoever gets a ring must run on until it is dropped.
fn get(id: u32) -> Option<Arc<Ring>> { RINGS.lock().get(&id).filter(|r| r.1 > 0).map(|r| r.0.clone()) }

/// The VFS: one more or one fewer descriptor. It may hold the lock of a descriptor table.
fn hold(id: u32, more: bool) {
    {
        let mut t = RINGS.lock();
        let Some(r) = t.get_mut(&id).filter(|r| r.1 > 0) else { return };
        if more { r.1 += 1; return; }
        r.1 -= 1;
        if r.1 > 0 { return; }
        CLOSED.fetch_add(1, Ordering::Release);
    }
    // Whoever waits for it finds that it is closed.
    sched::wake_poll_key(key(id));
    match sched::workqueue::system() { Some(q) => { let _ = q.queue_fn(move || end(id)); } None => end(id) }
}

/// Give back what the closed ring `id` has: what is watched for it, then its pages. May sleep. Two at once do no harm.
fn end(id: u32) {
    iowork::ring_gone(id);
    let gone = RINGS.lock().remove(&id);
    if gone.is_some() { CLOSED.fetch_sub(1, Ordering::Release); }
}

/// Memory is short: do now what the system queue has not come to yet. False: no ring is closed.
pub fn end_closed() -> bool {
    if CLOSED.load(Ordering::Acquire) == 0 { return false; }
    let mut from = 0;
    loop {
        let next = RINGS.lock().range(from..).find(|(_, r)| r.1 == 0).map(|(&id, _)| id);
        let Some(id) = next else { return true };
        end(id);
        from = id + 1;
    }
}

/// The VFS: what poll says, and the count of completions.
fn poll(id: u32) -> (u32, u64) {
    let t = RINGS.lock();
    let Some((r, 1..)) = t.get(&id) else { return (0x20, 0) }; // POLLNVAL
    let s = r.st.lock();
    let mut ev = 0;
    if r.ready(&s) > 0 { ev |= 1; }
    if r.asked(&s) < r.sq { ev |= 4; }
    (ev, r.news.load(Ordering::SeqCst))
}

impl Ring {
    /// The word at `off` of the first region.
    fn word(&self, off: usize) -> &AtomicU32 {
        // SAFETY: a frame of the ring, which lives as long as `self`; `off` is a multiple of 4 inside the region.
        unsafe { &*((mm::phys_to_virt(self.ring[off / PAGE]) + off % PAGE) as *const AtomicU32) }
    }
    /// Requests the program has queued.
    fn asked(&self, s: &State) -> u32 { self.word(SQ_TAIL).load(Ordering::Acquire).wrapping_sub(s.sq_head).min(self.sq) }
    /// Completions in the queue. A head that can't be counts as full.
    fn queued(&self, s: &State) -> u32 { s.cq_tail.wrapping_sub(self.word(CQ_HEAD).load(Ordering::Acquire)).min(self.cq) }
    fn ready(&self, s: &State) -> usize { self.queued(s) as usize + s.late.len() }

    fn put(&self, s: &mut State, e: [u64; 2]) {
        let off = CQES + (s.cq_tail & (self.cq - 1)) as usize * 16;
        // SAFETY: as in `word`; an entry of 16 bytes at a multiple of 16 is in one frame.
        unsafe { core::ptr::write_volatile((mm::phys_to_virt(self.ring[off / PAGE]) + off % PAGE) as *mut [u64; 2], e); }
        s.cq_tail = s.cq_tail.wrapping_add(1);
        self.word(CQ_TAIL).store(s.cq_tail, Ordering::Release);
    }
    /// What waited goes to where there is room now.
    fn flush(&self, s: &mut State) {
        if s.late.is_empty() { return; }
        while self.queued(s) < self.cq { match s.late.pop_front() { Some(e) => self.put(s, e), None => break } }
        if s.late.is_empty() { self.word(SQ_FLAGS).fetch_and(!FLAG_CQ_OVERFLOW, Ordering::SeqCst); }
    }
    /// A request that was taken is over.
    fn post(&self, data: u64, res: isize) {
        let e = [data, res as i32 as u32 as u64];
        let bell = {
            let mut s = self.st.lock();
            s.running -= 1;
            self.flush(&mut s);
            if s.late.is_empty() && self.queued(&s) < self.cq { self.put(&mut s, e); } else {
                s.late.push_back(e);
                self.word(SQ_FLAGS).fetch_or(FLAG_CQ_OVERFLOW, Ordering::SeqCst);
            }
            self.news.fetch_add(1, Ordering::SeqCst);
            s.bell.clone()
        };
        sched::wake_poll_key(key(self.id));
        if let Some(b) = bell { b.ring(); }
    }

    /// The next request, copied. Ok(None): there is none.
    fn next(&self) -> Result<Option<[u64; 8]>, isize> {
        let mut s = self.st.lock();
        self.flush(&mut s);
        if self.asked(&s) == 0 { return Ok(None); }
        // Each running request may leave a completion here.
        let most = s.late.len() + s.running + 1;
        if most > self.cq as usize { return Err(EBUSY); }
        let more = most - s.late.len();
        if s.late.try_reserve(more).is_err() { return Err(EAGAIN); }
        let i = self.word(self.array + (s.sq_head & (self.sq - 1)) as usize * 4).load(Ordering::Relaxed);
        s.sq_head = s.sq_head.wrapping_add(1);
        if i >= self.sq {
            s.dropped = s.dropped.wrapping_add(1);
            self.word(SQ_DROPPED).store(s.dropped, Ordering::Relaxed);
            self.word(SQ_HEAD).store(s.sq_head, Ordering::Release);
            return Ok(None);
        }
        let off = i as usize * 64;
        // SAFETY: as in `word`; a request of 64 bytes at a multiple of 64 is in one frame.
        let e = unsafe { core::ptr::read_volatile((mm::phys_to_virt(self.sqes[off / PAGE]) + off % PAGE) as *const [u64; 8]) };
        self.word(SQ_HEAD).store(s.sq_head, Ordering::Release);
        s.running += 1;
        Ok(Some(e))
    }
}

/// Frames that go when this is dropped.
fn free(v: &[usize]) { for &p in v { mm::pageref::unref_or_free(p, 0); } }
impl Drop for Ring {
    fn drop(&mut self) {
        free(&self.ring);
        free(&self.sqes);
        USERS.lock().sub_n(self.payer, self.ring.len() + self.sqes.len());
    }
}

fn frames(n: usize) -> Result<Vec<usize>, isize> {
    let mut v = Vec::new();
    v.try_reserve_exact(n).map_err(|_| ENOMEM)?;
    for _ in 0..n {
        let Some(p) = mm::buddy::alloc_user(0) else { free(&v); return Err(ENOMEM) };
        // SAFETY: a new frame that nobody else has.
        unsafe { core::ptr::write_bytes(mm::phys_to_virt(p) as *mut u8, 0, PAGE); }
        v.push(p);
    }
    Ok(v)
}

pub fn sys_setup(entries: usize, at: usize) -> isize {
    const CQSIZE: u32 = 8;
    const CLAMP: u32 = 16;
    // SINGLE_MMAP, NODROP, SUBMIT_STABLE, RW_CUR_POS, CUR_PERSONALITY, EXT_ARG.
    const FEATURES: u32 = 1 | 2 | 4 | 8 | 16 | 0x100;
    // struct io_uring_params: sq_entries, cq_entries, flags, sq_thread_cpu, sq_thread_idle, features, wq_fd, resv[3];
    // sq_off, cq_off, ten words each.
    let Some(mut p) = ua::read_user::<[u32; 30]>(at) else { return EFAULT };
    if p[7] | p[8] | p[9] != 0 || p[2] & !(CQSIZE | CLAMP) != 0 { return EINVAL; }
    let clamp = p[2] & CLAMP != 0;
    let size = |n: u32, most: u32| if n == 0 || n > most && !clamp { Err(EINVAL) } else { Ok(n.min(most).next_power_of_two()) };
    let sq = match size(entries as u32, SQ_MOST) { Ok(n) => n, Err(e) => return e };
    let cq = if p[2] & CQSIZE == 0 { 2 * sq } else { match size(p[1], CQ_MOST) { Ok(n) if n >= sq => n, _ => return EINVAL } };
    let array = (CQES + cq as usize * 16).next_multiple_of(64);
    (p[0], p[1], p[5]) = (sq, cq, FEATURES);
    p[10..20].copy_from_slice(&[SQ_HEAD, SQ_TAIL, SQ_MASK, SQ_ENTRIES, SQ_FLAGS, SQ_DROPPED, array, 0, 0, 0].map(|v| v as u32));
    p[20..30].copy_from_slice(&[CQ_HEAD, CQ_TAIL, CQ_MASK, CQ_ENTRIES, CQ_OVERFLOW, CQES, CQ_FLAGS, 0, 0, 0].map(|v| v as u32));
    if !ua::write_user(at, p) { return EFAULT; }

    let _end = MustFinish::new();
    let ring = match create(sq, cq, array) {
        // Closed rings may still have their pages.
        Err(ENOMEM) if end_closed() => create(sq, cq, array),
        r => r,
    };
    let ring = match ring { Ok(r) => r, Err(e) => return e };
    let id = ring.id;
    RINGS.lock().insert(id, (ring, 1));
    let fd = vfs::install_uring(current_pid(), id);
    if fd < 0 { hold(id, false); }
    fd
}

fn create(sq: u32, cq: u32, array: usize) -> Result<Arc<Ring>, isize> {
    static NEXT: AtomicU32 = AtomicU32::new(1);
    let (a, b) = ((array + sq as usize * 4).div_ceil(PAGE), (sq as usize * 64).div_ceil(PAGE));
    let payer = {
        let lim = Limits { max: PAGES_MAX, reserve: PAGES_MAX / 8, share: PAGES_MAX / 2 };
        let p = sched::cred::payer();
        let mut u = USERS.lock();
        lim.check(p, u.of(p.uid) + a + b - 1, u.total() + a + b - 1).map_err(|_| ENOMEM)?;
        if !u.add_n(p.uid, a + b) { return Err(ENOMEM); }
        p.uid
    };
    let give_up = |e| { USERS.lock().sub_n(payer, a + b); e };
    let ring = frames(a).map_err(give_up)?;
    let sqes = match frames(b) { Ok(v) => v, Err(e) => { free(&ring); return Err(give_up(e)); } };
    let st = State { sq_head: 0, cq_tail: 0, dropped: 0, late: VecDeque::new(), running: 0, bell: None };
    // From here on its end gives all of it back.
    let r = Ring { id: NEXT.fetch_add(1, Ordering::Relaxed), ring, sqes, sq, cq, array, payer, st: spin::Mutex::new(st), news: AtomicU64::new(0) };
    for (off, v) in [(SQ_MASK, sq - 1), (CQ_MASK, cq - 1), (SQ_ENTRIES, sq), (CQ_ENTRIES, cq)] { r.word(off).store(v, Ordering::Relaxed); }
    fscore::room::arc(r).map_err(|e| e as isize)
}

/// The frames of a mapping, with a reference each.
pub fn mmap(id: u32, off: usize, len: usize) -> Result<Vec<usize>, isize> {
    let _end = MustFinish::new();
    let r = get(id).ok_or(EBADF)?;
    let from = match off { 0 | 0x800_0000 => &r.ring, 0x1000_0000 => &r.sqes, _ => return Err(EINVAL) };
    let n = len.div_ceil(PAGE);
    if n == 0 || n > from.len() { return Err(EINVAL); }
    let mut v = Vec::new();
    v.try_reserve_exact(n).map_err(|_| ENOMEM)?;
    v.extend_from_slice(&from[..n]);
    mm::pageref::inc_many(&v);
    Ok(v)
}

/// EBADF: closed. EOPNOTSUPP: something else.
fn ring_of(fd: usize) -> Result<u32, isize> {
    match vfs::uring_of_fd(current_pid(), fd) { Some(Some(id)) => Ok(id), Some(None) => Err(EOPNOTSUPP), None => Err(EBADF) }
}

pub fn sys_enter(fd: usize, submit: u32, min: u32, flags: u32, arg: usize, size: usize, frame: usize) -> isize {
    const GETEVENTS: u32 = 1;
    const SQ_WAKEUP: u32 = 2;
    const SQ_WAIT: u32 = 4;
    const EXT_ARG: u32 = 8;
    // Without a thread of the kernel that takes the requests, SQ_WAKEUP and SQ_WAIT have nothing to do.
    if flags & !(GETEVENTS | SQ_WAKEUP | SQ_WAIT | EXT_ARG) != 0 { return EINVAL; }
    let id = match ring_of(fd) { Ok(id) => id, Err(e) => return e };
    let mut done = 0;
    while done < submit {
        let _end = MustFinish::new();
        let Some(r) = get(id) else { return if done > 0 { done as isize } else { EBADF } };
        match r.next() {
            Ok(Some(e)) => { done += 1; if !run(&r, &e, frame) { break; } }
            Ok(None) => break,
            Err(e) if done == 0 => return e,
            Err(_) => break,
        }
        if sched::signal::fatal_signal_pending() { break; }
    }
    if flags & GETEVENTS == 0 || done < submit { return done as isize; }
    let r = wait_args(flags & EXT_ARG != 0, arg, size)
        .map_or_else(|e| e, |(mask, deadline)| masked_timed_wait(mask, 0, 0, || wait(id, min as usize, deadline)));
    if done > 0 { done as isize } else { r }
}

/// The signal mask for the wait and its deadline.
fn wait_args(ext: bool, arg: usize, size: usize) -> Result<(u64, u64), isize> {
    let (mut sig, mut sig_size, mut ts) = (arg, size, 0);
    if ext {
        // struct io_uring_getevents_arg: sigmask; sigmask_sz, min_wait_usec; ts.
        if size != 24 { return Err(EINVAL); }
        let a = ua::read_user::<[u64; 3]>(arg).ok_or(EFAULT)?;
        if a[1] >> 32 != 0 { return Err(EINVAL); }
        (sig, sig_size, ts) = (a[0] as usize, a[1] as usize, a[2] as usize);
    }
    let mask = if sig == 0 { NO_SIGMASK } else { read_user_sigmask(sig, sig_size)? };
    Ok((mask, if ts == 0 { u64::MAX } else { deadline_after_ns(read_user_timespec(ts)?) }))
}

fn wait(id: u32, min: usize, deadline: u64) -> isize {
    let tag = sched::PollTag::keyed(&[key(id)], 0);
    // The count of completions, and are there enough? None: the ring is closed.
    let look = || {
        let _end = MustFinish::new();
        let r = get(id)?;
        let mut s = r.st.lock();
        r.flush(&mut s);
        Some((r.news.load(Ordering::SeqCst), r.ready(&s) >= min.min(r.cq as usize)))
    };
    loop {
        let seen = match look() { None => return EBADF, Some((_, true)) => return 0, Some((n, _)) => n };
        if monotonic_ns() >= deadline { return ETIME; }
        // Nothing of the ring is held in the sleep: the thread may be removed there.
        sched::block_on_poll_prepare_tag(deadline, &tag);
        if look().map_or(true, |(n, enough)| enough || n != seen) || monotonic_ns() >= deadline {
            sched::block_on_poll_cancel();
        } else if interrupted() || sched::signal::stop_or_exit_pending() {
            sched::block_on_poll_cancel();
            return EINTR;
        } else {
            sched::block_on_poll_commit();
        }
    }
}

/// A request that was taken: its completion comes when it is over, or if it is dropped before, says it was cancelled.
struct Flight { ring: Arc<Ring>, data: u64, over: bool }
impl Flight {
    fn done(mut self, res: isize) { self.over = true; self.ring.post(self.data, res); }
}
impl Drop for Flight { fn drop(&mut self) { if !self.over { self.ring.post(self.data, ECANCELED); } } }

const NOP: u8 = 0;
const READV: u8 = 1;
const WRITEV: u8 = 2;
const FSYNC: u8 = 3;
const POLL_ADD: u8 = 6;
const POLL_REMOVE: u8 = 7;
const ASYNC_CANCEL: u8 = 14;
const READ: u8 = 22;
const WRITE: u8 = 23;
const OPS: [u8; 9] = [NOP, READV, WRITEV, FSYNC, POLL_ADD, POLL_REMOVE, ASYNC_CANCEL, READ, WRITE];

/// Begin request `e`. False: it makes no sense, and io_uring_enter takes no more after it.
fn run(ring: &Arc<Ring>, e: &[u64; 8], frame: usize) -> bool {
    const ASYNC: u8 = 16;
    let flight = Flight { ring: ring.clone(), data: e[4], over: false };
    // opcode, flags, ioprio, fd; off; addr; len, flags of the operation; user_data; buf_index, personality, file_index.
    let (code, flags, prio, fd) = (e[0] as u8, (e[0] >> 8) as u8, (e[0] >> 16) as u16, (e[0] >> 32) as i32 as isize as usize);
    let (off, addr, len, rw) = (e[1], e[2], e[3] as u32, (e[3] >> 32) as u32);
    if !OPS.contains(&code) || flags & !ASYNC != 0 || prio != 0 || e[5] != 0 { flight.done(EINVAL); return false; }
    let tag = (ring.id, addr);
    match code {
        NOP => flight.done(0),
        READV | WRITEV | READ | WRITE => {
            let op = Op::new(fd, addr as usize, len as usize, off as i64, rw as usize);
            let iov = if matches!(code, READV | WRITEV) { vector(&op) } else { one(&op) };
            match iov {
                Ok(iov) => rw_begin(flight, op, iov, matches!(code, WRITEV | WRITE), frame),
                Err(e) => flight.done(e),
            }
        }
        FSYNC => {
            if addr != 0 || rw & !1 != 0 { flight.done(EINVAL); return false; }
            fsync(flight, fd, if rw & 1 != 0 { vfs::FSYNC_KIND_DATA } else { vfs::FSYNC_KIND_FILE }, frame);
        }
        POLL_ADD => {
            if len != 0 || off != 0 || addr != 0 { flight.done(EINVAL); return false; }
            let events = rw & 0xffff;
            let desc = vfs::fd_ref(current_pid(), fd).description();
            match probe_fd_events_seq_inner(current_pid(), fd, events, 0, desc) {
                None => flight.done(EBADF),
                Some((ev, ..)) if ev & 0x20 != 0 => flight.done(EBADF), // POLLNVAL
                Some((0, ..)) => watch(fd, desc, events, true, flight.tag(), Box::new(Ready(flight)), 0, frame),
                Some((ev, ..)) => flight.done(ev as isize),
            }
        }
        _ => {
            if len != 0 || rw != 0 || off != 0 { flight.done(EINVAL); return false; }
            flight.done(match iowork::cancel(tag, code == POLL_REMOVE) { Found::Cancelled => 0, Found::Busy => EALREADY, Found::No => ENOENT });
        }
    }
    true
}

impl Flight { fn tag(&self) -> (u32, u64) { (self.ring.id, self.data) } }

fn watch(fd: usize, desc: u32, events: u32, poll: bool, tag: (u32, u64), what: Box<dyn Watched>, bytes: usize, frame: usize) {
    match iowork::watch(fd, desc, events, tag, poll, what, bytes, frame) {
        Err((w, e)) => w.gone(e),
        // Closed by another thread meanwhile: its end may have come before this.
        Ok(()) => if get(tag.0).is_none() { iowork::ring_gone(tag.0); },
    }
}

/// POLL_ADD.
struct Ready(Flight);
impl Watched for Ready {
    fn ready(self: Box<Self>, events: u32) -> Option<Box<dyn Watched>> { self.0.done(events as isize); None }
    fn gone(self: Box<Self>, why: isize) { self.0.done(why); }
}

/// A transfer that waits for its descriptor.
struct Waiting { flight: Flight, op: Op, iov: Vec<[usize; 2]>, write: bool, desc: u32, cred: IoCred }
impl Watched for Waiting {
    fn ready(self: Box<Self>, _: u32) -> Option<Box<dyn Watched>> {
        self.cred.adopt();
        match at_once(&self.op, &self.iov, self.write, self.desc) {
            Some(EAGAIN) => Some(self),
            Some(r) => { self.flight.done(r); None }
            None => { self.flight.done(ECANCELED); None }
        }
    }
    fn gone(self: Box<Self>, why: isize) { self.flight.done(why); }
}

/// Have `f`, which has `bytes` of memory besides itself, done with the file by a worker, or here if there can be none.
fn by_worker(flight: Flight, file: vfs::FileRef, fd: usize, bytes: usize, frame: usize, f: impl FnOnce(&vfs::FileRef) -> isize + Send + 'static) {
    let desc = file.description();
    // In a program with one thread the file has no reference yet.
    let mut file = if file.is_held() { file } else { vfs::fd_ref_held(current_pid(), fd).0 };
    if file.description() != desc { return flight.done(EBADF); }
    let (Some(cred), Some(kept)) = (IoCred::current(), file.keep()) else { return flight.done(EAGAIN) };
    let tag = flight.tag();
    let run = Box::new(move |file: Result<vfs::FileRef, isize>| {
        // Whoever has seen the completion finds the file closed if it has closed it.
        let r = match file { Ok(file) => no_restart(f(&file)), Err(e) => e };
        flight.done(r);
    });
    if let Err(w) = iowork::queue(Work { file: kept, cred, tag, run, bytes, owed: false }, frame) { (w.run)(Ok(w.file.take())); }
}

fn fsync(flight: Flight, fd: usize, kind: u64, frame: usize) {
    let file = vfs::fd_ref(current_pid(), fd);
    let sync = move |file: &vfs::FileRef| vfs_reply_val(&vfs::handle_held(&make_vfs_msg(vfs::VFS_FSYNC, &[fd as u64, kind]), current_pid(), file));
    if file.is_none() || file.path_only() { flight.done(EBADF) }
    else if file.is_file() { by_worker(flight, file, fd, 0, frame, sync) }
    else if file.is_block_dev() { let r = no_restart(sync(&file)); flight.done(r) }
    else { flight.done(EINVAL) }
}

fn rw_begin(flight: Flight, op: Op, iov: Vec<[usize; 2]>, write: bool, frame: usize) {
    let pid = current_pid();
    if op.rw & !RWF_SUPPORTED != 0 { return flight.done(EOPNOTSUPP); }
    if op.rw & RWF_APPEND != 0 && op.rw & RWF_NOAPPEND != 0 { return flight.done(EINVAL); }
    let file = vfs::fd_ref(pid, op.fd);
    if file.path_only() { return flight.done(EBADF); }
    if file.is_file() || file.is_block_dev() {
        if !file.allows(write) { return flight.done(EBADF); }
        if op.off < -1 { return flight.done(EINVAL); }
        if op.off == -1 {
            // The next bytes of the open file: one after the other, as the requests come.
            if op.rw != 0 { return flight.done(EOPNOTSUPP); }
            drop(file);
            let r = no_restart(at_position(op.fd, &iov, write));
            return flight.done(r);
        }
        if file.is_file() {
            let (fd, bytes) = (op.fd, iov.capacity() * 16);
            return by_worker(flight, file, fd, bytes, frame, move |file| transfer(current_pid(), &op, file, &iov, write));
        }
        let r = no_restart(transfer(pid, &op, &file, &iov, write));
        return flight.done(r);
    }
    let desc = file.description();
    drop(file);
    match at_once(&op, &iov, write, desc) {
        None => flight.done(EBADF),
        // O_NONBLOCK does not matter, as on Linux: the program does not wait anyway.
        Some(EAGAIN) if op.rw & RWF_NOWAIT == 0 => {
            let Some(cred) = IoCred::current() else { return flight.done(EAGAIN) };
            let (fd, tag, bytes) = (op.fd, flight.tag(), iov.capacity() * 16);
            watch(fd, desc, if write { 4 } else { 1 }, false, tag, Box::new(Waiting { flight, op, iov, write, desc, cred }), bytes, frame);
        }
        Some(r) => flight.done(sigpipe_if(fd_handle(op.fd), r, 0)),
    }
}

/// read or write of a file at its position, buffer after buffer.
fn at_position(fd: usize, iov: &[[usize; 2]], write: bool) -> isize {
    let mut total = 0;
    for &[base, len] in iov {
        let len = iov_budget(len, total);
        if len == 0 { continue; }
        let r = if write { sys_write(fd, base, len) } else { sys_read(fd, base, len) };
        if r < 0 { return if total > 0 { total as isize } else { r }; }
        total += r as usize;
        if (r as usize) < len { break; }
    }
    total as isize
}

/// The transfer as far as it goes without a wait; EAGAIN: nothing. None: `op.fd` is not the description `desc`.
fn at_once(op: &Op, iov: &[[usize; 2]], write: bool, desc: u32) -> Option<isize> {
    // MSG_DONTWAIT, and MSG_NOSIGNAL: SIGPIPE is the caller's thing, and the poller has nobody to send it to.
    const FLAGS: usize = 0x40;
    const NOSIGNAL: usize = 0x4000;
    let pid = current_pid();
    let (h, held) = fd_handle_held(op.fd);
    let _held = SockHold([held, 0]);
    let file = vfs::fd_ref(pid, op.fd);
    if file.description() != desc { return None; }
    let sock = is_sock_handle(h);
    if sock {
        // One message in several buffers would become several messages.
        if iov.len() > 1 && !net_server::sock_is_stream(pid, h) { return Some(EOPNOTSUPP); }
    } else {
        match vfs::fd_rwf_nowait_capable(pid, op.fd) { None => return Some(EBADF), Some(false) => return Some(EOPNOTSUPP), Some(true) => {} }
        if !file.allows(write) { return Some(EBADF); }
    }
    let mut total = 0usize;
    for (i, &[base, len]) in iov.iter().enumerate() {
        let full = iov_budget(len, total);
        // An empty datagram is one too.
        if full == 0 && !(sock && iov.len() == 1) { continue; }
        let mut len = full;
        if len > 0 {
            if !write && !user_buf_writable(base, len) {
                len = if sock { user_prefix_len(base, len, true) } else { read_prefix_len(pid, op.fd, &file, base, len) };
            }
            if len == 0 || !validate_user_buf(base, len) { return Some(if total > 0 { total as isize } else { EFAULT }); }
            if write { prefault_user_ro(base, len); } else { prefault_user(base, len); }
        }
        let r = no_restart(match (sock, write) {
            (true, true) => sys_sendto(h, base, len, FLAGS | NOSIGNAL, 0, 0),
            (true, false) => sys_recvfrom(h, base, len, FLAGS, 0, 0),
            _ => rw_nowait(op.fd, &file, base, len, write, 0),
        });
        if r < 0 { return Some(if i > 0 && total > 0 { total as isize } else { r }); }
        total += r as usize;
        if (r as usize) < full { break; }
    }
    Some(total as isize)
}

pub fn sys_register(fd: usize, code: u32, arg: usize, nr: u32) -> isize {
    const EVENTFD: u32 = 4;
    const NO_EVENTFD: u32 = 5;
    const PROBE: u32 = 8;
    let id = match ring_of(fd) { Ok(id) => id, Err(e) => return e };
    match code {
        EVENTFD => {
            if nr != 1 { return EINVAL; }
            let Some(efd) = ua::read_user::<i32>(arg) else { return EFAULT };
            let _end = MustFinish::new();
            let Some(r) = get(id) else { return EBADF };
            let slot = match vfs::eventfd_ref_of(current_pid(), efd as isize as usize) { Ok(s) => s, Err(e) => return e as isize };
            let bell = match fscore::room::arc(Bell(slot)) { Ok(b) => b, Err(e) => return e as isize };
            let mut s = r.st.lock();
            if s.bell.is_some() { drop(s); return EBUSY; }
            s.bell = Some(bell);
            0
        }
        NO_EVENTFD => {
            if arg != 0 || nr != 0 { return EINVAL; }
            let _end = MustFinish::new();
            let Some(r) = get(id) else { return EBADF };
            let old = r.st.lock().bell.take();
            if old.is_some() { 0 } else { ENXIO }
        }
        PROBE => {
            // struct io_uring_probe: last_op, ops_len, resv, resv2[3]; then per operation op, resv, flags (1: there is), resv2.
            if nr > 256 { return EINVAL; }
            for i in 0..2 + nr as usize {
                match ua::read_user::<u64>(arg.wrapping_add(i * 8)) { None => return EFAULT, Some(0) => {} Some(_) => return EINVAL }
            }
            let n = nr.min(WRITE as u32 + 1);
            let mut ok = ua::write_user(arg, [WRITE as u64 | (n as u64) << 8, 0]);
            for i in 0..n as usize {
                ok &= ua::write_user(arg.wrapping_add(16 + i * 8), i as u64 | (OPS.contains(&(i as u8)) as u64) << 16);
            }
            if ok { 0 } else { EFAULT }
        }
        _ => EINVAL,
    }
}
