//! Message queues.
//!
//! A message goes from hand to hand: a waiting receiver finds the message in its entry when it is woken, and the message of a
//! waiting sender lies in the sender's entry until there is room and whoever made the room puts it in the queue. So nobody
//! overtakes a thread that waits, and a woken thread never has to wait again.

use super::*;
use core::fmt::Write;
use core::ptr;
use spin::MutexGuard;

const E2BIG: isize = -7;
const ENOMSG: isize = -42;
const CAP_SYS_RESOURCE: u32 = 24;

/// Result for a waiter that has to start again: the queue's owner or mode has changed.
const AGAIN: i32 = 2;

pub struct Msg { next: *mut Msg, pub mtype: i64, pub data: Vec<u8>, _mem: Charge }

impl Msg {
    /// `len` zero bytes, to be filled.
    pub fn new(mtype: i64, len: usize) -> Result<Box<Msg>, isize> {
        let mem = Charge::take(len + core::mem::size_of::<Msg>())?;
        let mut data = Vec::new();
        data.try_reserve_exact(len).map_err(|_| ENOMEM)?;
        data.resize(len, 0);
        fscore::synth::try_box(Msg { next: ptr::null_mut(), mtype, data, _mem: mem }).ok_or(ENOMEM)
    }
}

/// Which message a receiver wants.
#[derive(Clone, Copy)]
pub enum Want {
    First,
    Type(i64),
    Not(i64),
    /// The first one of the lowest type that is not above this.
    UpTo(i64),
    /// A copy of the message at this place (MSG_COPY).
    Nth(i64),
}
impl Want {
    fn fits(&self, m: &Msg) -> bool {
        match *self {
            Want::First | Want::Nth(_) => true,
            Want::Type(t) => m.mtype == t,
            Want::Not(t) => m.mtype != t,
            Want::UpTo(t) => m.mtype <= t,
        }
    }
}

struct Sender { links: Links<Sender>, msg: *mut Msg, len: usize, tid: u32, tgid: u32, result: AtomicI32 }
struct Receiver { links: Links<Receiver>, want: Want, max: usize, msg: *mut Msg, tid: u32, tgid: u32, result: AtomicI32 }
impl Entry for Sender { fn links(&mut self) -> &mut Links<Sender> { &mut self.links } }
impl Entry for Receiver { fn links(&mut self) -> &mut Links<Receiver> { &mut self.links } }

struct MsgQueue {
    /// The messages, oldest first; each came from a Box.
    head: *mut Msg,
    tail: *mut Msg,
    /// The first message no waiting receiver was asked about yet. No waiting receiver wants one before it.
    fresh: *mut Msg,
    count: u64,
    bytes: u64,
    /// Limit of `bytes`, and of `count`.
    max: u64,
    senders: Queue<Sender>,
    receivers: Queue<Receiver>,
    /// Removed; only here until every waiter has been told.
    dead: bool,
    stime: i64, rtime: i64, ctime: i64,
    lspid: u32, lrpid: u32,
    _mem: Charge,
}
// SAFETY: messages belong to the queue; waiters are only touched under the lock of `QUEUES`, and stay valid while linked.
unsafe impl Send for MsgQueue {}

impl Drop for MsgQueue {
    fn drop(&mut self) {
        let mut p = self.head;
        while !p.is_null() {
            // SAFETY: every message in the list is a leaked Box that only the list owns.
            let m = unsafe { Box::from_raw(p) };
            p = m.next;
        }
    }
}

impl MsgQueue {
    fn room_for(&self, len: usize) -> bool { self.bytes + len as u64 <= self.max && self.count + 1 <= self.max }

    fn append(&mut self, m: *mut Msg, tgid: u32) {
        // SAFETY: `m` is a leaked Box given to the queue; the tail is one of its own.
        unsafe {
            (*m).next = ptr::null_mut();
            if self.tail.is_null() { self.head = m } else { (*self.tail).next = m }
            self.bytes += (*m).data.len() as u64;
        }
        self.tail = m;
        if self.fresh.is_null() { self.fresh = m; }
        self.count += 1;
        self.lspid = tgid;
        self.stime = now();
    }

    /// The message `want` asks for, and the one before it.
    fn find(&self, want: Want) -> Option<(*mut Msg, *mut Msg)> {
        let (mut prev, mut p) = (ptr::null_mut(), self.head);
        let mut best: Option<(*mut Msg, *mut Msg, i64)> = None;
        let mut i = 0;
        while !p.is_null() {
            // SAFETY: a message of the list, under the lock.
            let m = unsafe { &*p };
            match want {
                Want::Nth(n) => if i == n { return Some((prev, p)) },
                Want::UpTo(t) => if m.mtype <= t && best.map_or(true, |b| m.mtype < b.2) { best = Some((prev, p, m.mtype)); },
                _ => if want.fits(m) { return Some((prev, p)) },
            }
            i += 1;
            prev = p;
            p = m.next;
        }
        best.map(|b| (b.0, b.1))
    }

    /// Take `m`, which comes after `prev`, out for process `tgid`.
    fn take(&mut self, prev: *mut Msg, m: *mut Msg, tgid: u32) {
        // SAFETY: both are of the list, under the lock.
        unsafe {
            let next = (*m).next;
            if prev.is_null() { self.head = next } else { (*prev).next = next }
            if next.is_null() { self.tail = prev }
            if self.fresh == m { self.fresh = next }
            self.bytes -= (*m).data.len() as u64;
        }
        self.count -= 1;
        self.lrpid = tgid;
        self.rtime = now();
    }

    fn answer(&mut self, r: *mut Receiver, msg: *mut Msg, result: i32, wakes: &mut Wakes) {
        self.receivers.unlink(r);
        // SAFETY: it was linked, and its thread cannot leave before the lock is released.
        unsafe { wakes.add((*r).tid); (*r).msg = msg; (*r).result.store(result, Ordering::Release); }
    }
    /// Take a sender out with its result, and its message if that is in the queue now.
    fn dismiss(&mut self, s: *mut Sender, result: i32, wakes: &mut Wakes) {
        self.senders.unlink(s);
        // SAFETY: as above.
        unsafe {
            if result == 0 { (*s).msg = ptr::null_mut(); }
            wakes.add((*s).tid);
            (*s).result.store(result, Ordering::Release);
        }
    }

    /// Offer the new messages to the waiting receivers. False: `wakes` is full and there may be more to do.
    fn offer(&mut self, wakes: &mut Wakes) -> bool {
        'next: while !self.fresh.is_null() {
            let m = self.fresh;
            let mut r = self.receivers.head;
            while !r.is_null() {
                // SAFETY: a message of the list and a linked receiver, under the lock.
                let (fits, small, next, tgid) = unsafe { ((*r).want.fits(&*m), (*m).data.len() > (*r).max, (*r).links.next, (*r).tgid) };
                if fits {
                    if wakes.full() { return false; }
                    if !small {
                        // The one before it: messages ahead of `fresh` may still be there.
                        let mut prev = ptr::null_mut();
                        let mut p = self.head;
                        // SAFETY: as above.
                        while p != m { prev = p; p = unsafe { (*p).next }; }
                        self.take(prev, m, tgid);
                        self.answer(r, m, 0, wakes);
                        continue 'next;
                    }
                    self.answer(r, ptr::null_mut(), E2BIG as i32, wakes);
                }
                r = next;
            }
            // SAFETY: as above.
            self.fresh = unsafe { (*m).next };
        }
        true
    }

    /// After a change: hand out new messages, and let in those of waiting senders that fit now, until neither goes on or
    /// `wakes` is full; then the caller sends those and comes back.
    fn update(&mut self, wakes: &mut Wakes) {
        if !self.offer(wakes) { return; }
        let mut s = self.senders.head;
        while !s.is_null() {
            // SAFETY: linked, so valid, under the lock.
            let (len, msg, next, tgid) = unsafe { ((*s).len, (*s).msg, (*s).links.next, (*s).tgid) };
            if self.room_for(len) {
                if wakes.full() { return; }
                self.append(msg, tgid);
                self.dismiss(s, 0, wakes);
                if !self.offer(wakes) { return; }
            }
            s = next;
        }
    }
}

static QUEUES: Mutex<PerNs<Table<MsgQueue>>> = Mutex::new(PerNs::new());

fn live(g: &mut PerNs<Table<MsgQueue>>, ns: NsId, id: i32) -> Option<&mut Obj<MsgQueue>> { g.find(ns)?.get(id).filter(|o| !o.t.dead) }

/// Release the lock, wake, and go on with the queue until nothing more moves.
fn settle_queue(mut g: MutexGuard<'static, PerNs<Table<MsgQueue>>>, ns: NsId, id: i32, mut wakes: Wakes) {
    loop {
        let more = wakes.full();
        drop(g);
        wakes.send();
        if !more { return; }
        g = QUEUES.lock();
        match live(&mut g, ns, id) { Some(o) => o.t.update(&mut wakes), None => return }
    }
}

pub(super) fn take_ns(ns: NsId) -> Option<impl Sized> { QUEUES.lock().remove(ns) }

/// msgget(2).
pub fn get(c: &Caller, key: i32, flags: u32) -> Result<i32, isize> {
    let existing = |t: &mut Table<MsgQueue>| -> Option<Result<i32, isize>> {
        let id = t.find_key(key)?;
        let o = t.get(id)?;
        Some(if flags & (IPC_CREAT | IPC_EXCL) == IPC_CREAT | IPC_EXCL { Err(EEXIST) }
            else if !o.perm.allows(c, flags) { Err(EACCES) }
            else { Ok(id) })
    };
    if key != IPC_PRIVATE {
        if let Some(r) = QUEUES.lock().find(c.ns).and_then(existing) { return r; }
        if flags & IPC_CREAT == 0 { return Err(ENOENT); }
    }
    let l = ctl::limits(c.ns);
    let q = MsgQueue { head: ptr::null_mut(), tail: ptr::null_mut(), fresh: ptr::null_mut(), count: 0, bytes: 0, max: l.msgmnb as u64,
                       senders: Queue::new(), receivers: Queue::new(), dead: false, stime: 0, rtime: 0, ctime: now(), lspid: 0, lrpid: 0,
                       _mem: Charge::take(core::mem::size_of::<Obj<MsgQueue>>())? };
    let o = fscore::synth::try_box(Obj { perm: Perm::new(c, key, flags), t: q }).ok_or(ENOMEM)?;
    let mut g = QUEUES.lock();
    let r = (|| {
        let t = match g.make(c.ns, Table::new) { Ok(t) => t, Err(e) => return (Err(e), Some(o)) };
        if let Some(r) = existing(t) { return (r, Some(o)); }
        match t.insert(o, l.msgmni as usize) { Ok(id) => (Ok(id), None), Err((e, o)) => (Err(e), Some(o)) }
    })();
    drop(g);
    r.0
}

/// msgsnd(2). EINTR: a signal came first (the call starts again when no handler runs).
pub fn send(c: &Caller, id: i32, msg: Box<Msg>, nowait: bool) -> Result<(), isize> {
    let (tid, len) = (sched::current_pid(), msg.data.len());
    // Ours again whenever it is not in the queue: dropped at the end of the call, after the lock.
    struct Held(*mut Msg);
    impl Drop for Held {
        fn drop(&mut self) {
            // SAFETY: not null only while the message, once a Box, is this call's.
            if !self.0.is_null() { drop(unsafe { Box::from_raw(self.0) }); }
        }
    }
    let mut msg = Held(Box::into_raw(msg));
    let mut gone = EINVAL;
    loop {
        let mut g = QUEUES.lock();
        let o = live(&mut g, c.ns, id).ok_or(gone)?;
        gone = EIDRM;
        if !o.perm.allows(c, WRITE) { return Err(EACCES); }
        if o.t.room_for(len) {
            o.t.append(core::mem::replace(&mut msg.0, ptr::null_mut()), c.tgid);
            let mut wakes = Wakes::new();
            o.t.update(&mut wakes);
            settle_queue(g, c.ns, id, wakes);
            return Ok(());
        }
        if nowait { return Err(EAGAIN); }
        let mut s = Sender { links: Links::new(), msg: msg.0, len, tid, tgid: c.tgid, result: AtomicI32::new(PENDING) };
        let s: *mut Sender = &mut s;
        // From here until it is out of the queue the thread cannot be taken away: others use its stack.
        let _stay = Stay::new();
        o.t.senders.push(s);
        drop(g);
        // SAFETY: the entry is this call's own; others only write its result while it is waiting.
        let why = park(unsafe { &(*s).result }, tid, u64::MAX);
        let mut g = QUEUES.lock();
        // SAFETY: as above, and the lock is held.
        let r = unsafe { msg.0 = (*s).msg; (*s).result.load(Ordering::Acquire) };
        match r {
            0 => return Ok(()),
            AGAIN => {}
            PENDING => {
                // Still linked, so the queue is still there: a removed one goes only after all of its waiters.
                if let Some(o) = g.find(c.ns).and_then(|t| t.get(id)) { o.t.senders.unlink(s); }
                return Err(why);
            }
            e => return Err(e as isize),
        }
    }
}

/// msgrcv(2): the message, taken out of the queue (or a copy of it, for [`Want::Nth`]). It may be longer than `max` with `cut`.
/// EINTR as for [`send`].
pub fn receive(c: &Caller, id: i32, want: Want, max: usize, cut: bool, nowait: bool) -> Result<Box<Msg>, isize> {
    let tid = sched::current_pid();
    let mut gone = EINVAL;
    let mut copy: Option<Box<Msg>> = None;
    loop {
        let mut g = QUEUES.lock();
        let o = live(&mut g, c.ns, id).ok_or(gone)?;
        gone = EIDRM;
        if !o.perm.allows(c, READ) { return Err(EACCES); }
        if let Some((prev, m)) = o.t.find(want) {
            // SAFETY: a message of the list, under the lock.
            let len = unsafe { (*m).data.len() };
            if len > max && !cut { return Err(E2BIG); }
            if let Want::Nth(_) = want {
                match copy.take() {
                    Some(mut to) if to.data.len() == len => {
                        // SAFETY: as above.
                        unsafe { to.mtype = (*m).mtype; to.data.copy_from_slice(&(*m).data); }
                        return Ok(to);
                    }
                    _ => { drop(g); gone = EINVAL; copy = Some(Msg::new(0, len)?); continue; }
                }
            }
            o.t.take(prev, m, c.tgid);
            let mut wakes = Wakes::new();
            o.t.update(&mut wakes);
            settle_queue(g, c.ns, id, wakes);
            // SAFETY: out of the list, so ours alone; it was a Box.
            return Ok(unsafe { Box::from_raw(m) });
        }
        if nowait { return Err(ENOMSG); }
        let mut r = Receiver { links: Links::new(), want, max: if cut { usize::MAX } else { max }, msg: ptr::null_mut(), tid, tgid: c.tgid,
                               result: AtomicI32::new(PENDING) };
        let r: *mut Receiver = &mut r;
        // As in `send`.
        let _stay = Stay::new();
        o.t.receivers.push(r);
        drop(g);
        // SAFETY: as in `send`.
        let why = park(unsafe { &(*r).result }, tid, u64::MAX);
        let mut g = QUEUES.lock();
        // SAFETY: as in `send`.
        let (res, m) = unsafe { ((*r).result.load(Ordering::Acquire), (*r).msg) };
        match res {
            // SAFETY: given to this thread; it was a Box.
            0 => return Ok(unsafe { Box::from_raw(m) }),
            AGAIN => {}
            PENDING => {
                if let Some(o) = g.find(c.ns).and_then(|t| t.get(id)) { o.t.receivers.unlink(r); }
                return Err(why);
            }
            e => return Err(e as isize),
        }
    }
}

pub struct Stat {
    pub id: i32, pub perm: Perm, pub stime: i64, pub rtime: i64, pub ctime: i64, pub bytes: u64, pub count: u64, pub max: u64,
    pub lspid: u32, pub lrpid: u32,
}
fn stat_of(id: i32, o: &Obj<MsgQueue>) -> Stat {
    let q = &o.t;
    Stat { id, perm: o.perm, stime: q.stime, rtime: q.rtime, ctime: q.ctime, bytes: q.bytes, count: q.count, max: q.max, lspid: q.lspid, lrpid: q.lrpid }
}

/// IPC_STAT, MSG_STAT and MSG_STAT_ANY, as `shm::stat`.
pub fn stat(c: &Caller, id: i32, index: bool, any: bool) -> Result<Stat, isize> {
    let mut g = QUEUES.lock();
    let t = g.find(c.ns).ok_or(EINVAL)?;
    let (id, o) = if index { t.at(id as usize % IPCMNI) } else { t.get(id).map(|o| (id, o)) }.filter(|(_, o)| !o.t.dead).ok_or(EINVAL)?;
    if !any && !o.perm.allows(c, READ) { return Err(EACCES); }
    Ok(stat_of(id, o))
}

/// Tell the first `n` waiters, receivers before senders, `result`, or all with `n` None. They are told in rounds, because the wakes need the lock released.
fn tell(ns: NsId, id: i32, result: i32, mut n: Option<usize>) {
    loop {
        let mut wakes = Wakes::new();
        let mut g = QUEUES.lock();
        let Some(o) = g.find(ns).and_then(|t| t.get(id)) else { return };
        let more = loop {
            if n == Some(0) { break false; }
            if wakes.full() { break true; }
            if !o.t.receivers.head.is_null() { let r = o.t.receivers.head; o.t.answer(r, ptr::null_mut(), result, &mut wakes); }
            else if !o.t.senders.head.is_null() { let s = o.t.senders.head; o.t.dismiss(s, result, &mut wakes); }
            else { break false; }
            if let Some(n) = n.as_mut() { *n -= 1; }
        };
        drop(g);
        wakes.send();
        if !more { return; }
    }
}

/// IPC_SET, with a new limit for the bytes in the queue. Waiting receivers look again whether they still may read it, and
/// waiting senders go on if there is room now.
pub fn set(c: &Caller, id: i32, n: &NewPerm, max: u64) -> Result<(), isize> {
    let raise = max > ctl::limits(c.ns).msgmnb as u64 && !sched::caps::capable_snap(c.cred.userns, c.cred.euid, c.cred.caps[0], 0, CAP_SYS_RESOURCE);
    let waiting = {
        let mut g = QUEUES.lock();
        let o = live(&mut g, c.ns, id).ok_or(EINVAL)?;
        if !o.perm.owned(c) || raise { return Err(EPERM); }
        o.perm.set(n);
        o.t.max = max;
        o.t.ctime = now();
        let (mut n, mut r) = (0, o.t.receivers.head);
        // SAFETY: linked, so valid, under the lock.
        while !r.is_null() { n += 1; r = unsafe { (*r).links.next }; }
        n
    };
    tell(c.ns, id, AGAIN, Some(waiting));
    let mut g = QUEUES.lock();
    if let Some(o) = live(&mut g, c.ns, id) {
        let mut wakes = Wakes::new();
        o.t.update(&mut wakes);
        settle_queue(g, c.ns, id, wakes);
    }
    Ok(())
}

/// IPC_RMID: the messages are lost, every waiter gets EIDRM.
pub fn remove(c: &Caller, id: i32) -> Result<(), isize> {
    {
        let mut g = QUEUES.lock();
        let o = live(&mut g, c.ns, id).ok_or(EINVAL)?;
        if !o.perm.owned(c) { return Err(EPERM); }
        o.t.dead = true;
        o.perm.key = IPC_PRIVATE;
    }
    // Nobody can start to wait any more.
    tell(c.ns, id, EIDRM as i32, None);
    let gone = QUEUES.lock().find(c.ns).and_then(|t| t.remove(id));
    drop(gone);
    Ok(())
}

pub fn max_index(c: &Caller) -> i32 { QUEUES.lock().find(c.ns).map_or(0, |t| t.max_index()) }

fn rows(ns: NsId) -> Result<Vec<Stat>, isize> {
    snapshot(|| QUEUES.lock().find(ns).map_or(0, |t| t.used), |v: &mut Vec<Stat>| {
        let mut g = QUEUES.lock();
        let Some(t) = g.find(ns) else { return };
        for (id, o) in t.iter().filter(|(_, o)| !o.t.dead).take(v.capacity()) { v.push(stat_of(id, o)); }
    })
}
/// MSG_INFO: queues, messages, bytes.
pub fn usage(c: &Caller) -> Result<(usize, u64, u64), isize> {
    let v = rows(c.ns)?;
    Ok((v.len(), v.iter().map(|q| q.count).sum(), v.iter().map(|q| q.bytes).sum()))
}

pub(super) fn proc_show(ns: NsId, u: &sched::ns::IdView, pns: NsId, w: &mut W) -> Result<(), isize> {
    let v = rows(ns)?;
    let _ = w.write_str("       key      msqid perms      cbytes       qnum lspid lrpid   uid   gid  cuid  cgid      stime      rtime      ctime\n");
    for s in &v {
        let p = &s.perm;
        let _ = write!(w, "{:10} {:10}  {:4o}  {:10} {:10} {:5} {:5} {:5} {:5} {:5} {:5} {:10} {:10} {:10}\n",
            p.key, s.id, p.mode, s.bytes, s.count, sched::pidns::to_v_live(pns, s.lspid), sched::pidns::to_v_live(pns, s.lrpid),
            u.from_k_munged(0, p.uid), u.from_k_munged(1, p.gid), u.from_k_munged(0, p.cuid), u.from_k_munged(1, p.cgid),
            s.stime, s.rtime, s.ctime);
    }
    Ok(())
}
