//! Semaphore sets.
//!
//! A `semop` that cannot go on queues a [`Waiter`] that lives on its kernel stack. Whoever changes a semaphore performs the
//! waiting operations that have become possible, in the order of the queue, and then wakes their threads: a woken thread
//! finds its result and never has to try again, so nobody can overtake it. The queue only holds threads that cannot be taken
//! away ([`Caller`]), so a killed one still takes itself out.
//!
//! What SEM_UNDO has to give back is kept in the set, per undo list. A list belongs to a process (its threads share it,
//! as pthread_create asks for with CLONE_SYSVSEM); a thread that was made without that flag or left with unshare(2) has
//! an entry of its own. The last owner's exit applies the list.

use super::*;
use core::fmt::Write;
use spin::MutexGuard;

const EFBIG: isize = -27;
const ERANGE: isize = -34;

/// Largest value of a semaphore, and of an adjustment.
const SEMVMX: i32 = 32767;
const IPC_NOWAIT: u16 = 0o4000;
const SEM_UNDO: u16 = 0x1000;

/// Operations tried in one hold of the lock before others get it.
const ROUND: usize = 1 << 16;

/// `struct sembuf`.
#[derive(Clone, Copy, Default)]
#[repr(C)]
pub struct Op { pub num: u16, pub op: i16, pub flags: u16 }

#[derive(Clone, Copy)]
struct Sem { val: u16, pid: u32 }

struct Undo { list: u64, adj: Vec<i16>, _mem: Charge }

struct Waiter {
    links: Links<Waiter>,
    ops: *const Op,
    nops: usize,
    /// The operation it is stuck at, and the value of its semaphore then: until that changes there is nothing to try.
    at: usize,
    seen: u16,
    tid: u32,
    tgid: u32,
    /// Undo list, 0: none of the operations has SEM_UNDO.
    list: u64,
    result: AtomicI32,
}

impl Entry for Waiter { fn links(&mut self) -> &mut Links<Waiter> { &mut self.links } }

struct Set {
    sems: Vec<Sem>,
    /// By list id.
    undo: Vec<Undo>,
    waiters: Queue<Waiter>,
    /// Removed; only here until every waiter has been told.
    dead: bool,
    otime: i64,
    ctime: i64,
    _mem: Charge,
}
// SAFETY: the waiters are only touched under the lock of `SEMS`, and each stays valid while it is linked (see `op`).
unsafe impl Send for Set {}

/// What came of a list of operations.
enum Tried { Done, Stuck(usize), Range }

/// All of `ops` or nothing. Every number is inside the set.
fn try_ops(sems: &mut [Sem], mut adj: Option<&mut Vec<i16>>, ops: &[Op], tgid: u32) -> Tried {
    let mut r = Tried::Done;
    let mut n = 0;
    for (i, o) in ops.iter().enumerate() {
        let s = &mut sems[o.num as usize];
        let v = s.val as i32 + o.op as i32;
        if v < 0 || o.op == 0 && v != 0 { r = Tried::Stuck(i); break; }
        if v > SEMVMX { r = Tried::Range; break; }
        if o.flags & SEM_UNDO != 0 {
            if let Some(a) = adj.as_deref_mut() {
                match i16::try_from(a[o.num as usize] as i32 - o.op as i32) {
                    Ok(x) => a[o.num as usize] = x,
                    Err(_) => { r = Tried::Range; break; }
                }
            }
        }
        s.val = v as u16;
        n = i + 1;
    }
    if let Tried::Done = r {
        for o in ops { sems[o.num as usize].pid = tgid; }
        return r;
    }
    for o in ops[..n].iter().rev() {
        let s = &mut sems[o.num as usize];
        s.val = (s.val as i32 - o.op as i32) as u16;
        if o.flags & SEM_UNDO != 0 { if let Some(a) = adj.as_deref_mut() { a[o.num as usize] += o.op; } }
    }
    r
}

impl Set {
    fn undo_of(&mut self, list: u64) -> Option<usize> { self.undo.binary_search_by_key(&list, |u| u.list).ok() }

    /// Take `w` out with its result. It may be gone as soon as that is written.
    fn complete(&mut self, w: *mut Waiter, result: i32, wakes: &mut Wakes) {
        self.waiters.unlink(w);
        // SAFETY: it was linked, and its thread cannot leave before the lock is released.
        unsafe { wakes.add((*w).tid); (*w).result.store(result, Ordering::Release); }
    }

    /// After a change: perform what waiting threads can go on with now, first come, first served. True: `wakes` is full or the
    /// lock was held long enough; the caller sends them and comes back ([`settle_set`]). Who was looked at is not tried again
    /// then, unless the value it waits for has changed.
    fn update(&mut self, wakes: &mut Wakes) -> bool {
        let mut p = self.waiters.head;
        let mut tried = 0;
        while !p.is_null() {
            if wakes.full() || tried >= ROUND { return true; }
            // SAFETY: linked, so valid, and only used under the lock; its operations are in its thread's `op` call.
            let (w, ops) = unsafe { let w = &mut *p; (w, core::slice::from_raw_parts((*p).ops, (*p).nops)) };
            let next = w.links.next;
            if self.sems[ops[w.at].num as usize].val == w.seen { p = next; continue; }
            tried += ops.len();
            let i = if w.list == 0 { None } else { self.undo_of(w.list) };
            let adj = i.map(|i| &mut self.undo[i].adj);
            let (mut result, mut again) = (0, false);
            match try_ops(&mut self.sems, adj, ops, w.tgid) {
                Tried::Stuck(i) if ops[i].flags & IPC_NOWAIT == 0 => {
                    w.at = i;
                    w.seen = self.sems[ops[i].num as usize].val;
                    p = next;
                    continue;
                }
                Tried::Stuck(_) => result = EAGAIN as i32,
                Tried::Range => result = ERANGE as i32,
                Tried::Done => {
                    self.otime = now();
                    // Only a larger value or a zero can help one that was looked at before.
                    again = ops.iter().any(|o| o.op > 0 || o.op < 0 && self.sems[o.num as usize].val == 0);
                }
            }
            self.complete(p, result, wakes);
            p = if again { self.waiters.head } else { next };
        }
        false
    }
}

struct Sets { t: Table<Set>, sems: usize }
impl Sets { fn new() -> Sets { Sets { t: Table::new(), sems: 0 } } }

/// Who a list belongs to: `key` is `tgid << 1` for a process, `tid << 1 | 1` for a thread with a list of its own.
struct Owner { key: u64, tgid: u32, /** 0: none yet. */ list: u64 }
struct List { id: u64, owners: u32, sets: Vec<(NsId, i32)> }

struct World {
    ns: PerNs<Sets>,
    /// By key, and by id.
    owners: Vec<Owner>,
    lists: Vec<List>,
    /// Places in `owners` that are promised to threads about to be made.
    promised: usize,
    last_list: u64,
}

static SEMS: Mutex<World> = Mutex::new(World { ns: PerNs::new(), owners: Vec::new(), lists: Vec::new(), promised: 0, last_list: 0 });
/// Entries of `owners`: most systems never have one, and every exit asks.
static OWNERS: AtomicUsize = AtomicUsize::new(0);

fn live(ns: &mut PerNs<Sets>, of: NsId, id: i32) -> Option<&mut Obj<Set>> { ns.find(of)?.t.get(id).filter(|o| !o.t.dead) }

/// Release the lock, wake, and go on with the set's queue until no thread is left that can go on. `more`: what `update` said.
fn settle_set(mut g: MutexGuard<'static, World>, ns: NsId, id: i32, mut wakes: Wakes, mut more: bool) {
    let _stay = Stay::new();
    loop {
        drop(g);
        wakes.send();
        if !more { return; }
        sched::irq_window();
        g = SEMS.lock();
        match live(&mut g.ns, ns, id) { Some(o) => more = o.t.update(&mut wakes), None => return }
    }
}

pub(super) fn take_ns(ns: NsId) -> Option<impl Sized> { SEMS.lock().ns.remove(ns) }

/// semget(2).
pub fn get(c: &Caller, key: i32, nsems: i32, flags: u32) -> Result<i32, isize> {
    let l = ctl::limits(c.ns);
    if nsems < 0 || nsems as u32 > l.sem[0] { return Err(EINVAL); }
    let n = nsems as usize;
    let existing = |s: &mut Sets| -> Option<Result<i32, isize>> {
        let id = s.t.find_key(key)?;
        let o = s.t.get(id)?;
        Some(if flags & (IPC_CREAT | IPC_EXCL) == IPC_CREAT | IPC_EXCL { Err(EEXIST) }
            else if n > o.t.sems.len() { Err(EINVAL) }
            else if !o.perm.allows(c, flags) { Err(EACCES) }
            else { Ok(id) })
    };
    if key != IPC_PRIVATE {
        if let Some(r) = SEMS.lock().ns.find(c.ns).and_then(existing) { return r; }
        if flags & IPC_CREAT == 0 { return Err(ENOENT); }
    }
    if n == 0 { return Err(EINVAL); }
    let full = |s: &Sets| s.sems + n > l.sem[1] as usize;
    if SEMS.lock().ns.find(c.ns).map_or(n > l.sem[1] as usize, |s| full(s)) { return Err(ENOSPC); }
    let mem = Charge::take(c, n * core::mem::size_of::<Sem>() + core::mem::size_of::<Obj<Set>>())?;
    let mut sems = Vec::new();
    sems.try_reserve_exact(n).map_err(|_| ENOMEM)?;
    sems.resize(n, Sem { val: 0, pid: 0 });
    let set = Set { sems, undo: Vec::new(), waiters: Queue::new(), dead: false, otime: 0, ctime: now(), _mem: mem };
    let o = fscore::synth::try_box(Obj { perm: Perm::new(c, key, flags), t: set }).ok_or(ENOMEM)?;
    let mut g = SEMS.lock();
    let r = (|| {
        let s = match g.ns.make(c.ns, Sets::new) { Ok(s) => s, Err(e) => return (Err(e), Some(o)) };
        if let Some(r) = existing(s) { return (r, Some(o)); }
        if full(s) { return (Err(ENOSPC), Some(o)); }
        match s.t.insert(o, l.sem[3] as usize) {
            Ok(id) => { s.sems += n; (Ok(id), None) }
            Err((e, o)) => (Err(e), Some(o)),
        }
    })();
    drop(g);
    r.0
}

impl World {
    /// The undo list the thread uses; made when it has none.
    fn list_for(&mut self, tid: u32, tgid: u32) -> Result<u64, isize> {
        let (thread, process) = ((tid as u64) << 1 | 1, (tgid as u64) << 1);
        let at = match self.owners.binary_search_by_key(&thread, |o| o.key) {
            Ok(i) => i,
            Err(_) => match self.owners.binary_search_by_key(&process, |o| o.key) {
                Ok(i) => i,
                Err(i) => {
                    self.owners.try_reserve(self.promised + 1).map_err(|_| ENOMEM)?;
                    self.owners.insert(i, Owner { key: process, tgid, list: 0 });
                    OWNERS.store(self.owners.len(), Ordering::Release);
                    i
                }
            },
        };
        if self.owners[at].list == 0 {
            self.lists.try_reserve(1).map_err(|_| ENOMEM)?;
            self.last_list += 1;
            self.lists.push(List { id: self.last_list, owners: 1, sets: Vec::new() });
            self.owners[at].list = self.last_list;
        }
        Ok(self.owners[at].list)
    }

    fn list(&mut self, id: u64) -> Option<&mut List> {
        let i = self.lists.binary_search_by_key(&id, |l| l.id).ok()?;
        Some(&mut self.lists[i])
    }

    /// Give the set room for the adjustments of `list`.
    fn add_undo(&mut self, ns: NsId, id: i32, list: u64, u: Undo) -> Result<(), isize> {
        let World { ns: tables, lists, .. } = self;
        let l = lists.binary_search_by_key(&list, |l| l.id).map(|i| &mut lists[i]).map_err(|_| EINVAL)?;
        if l.sets.len() == l.sets.capacity() {
            // Forget the sets that have been removed before asking for more memory.
            l.sets.retain(|&(ns, id)| live(tables, ns, id).is_some());
            l.sets.try_reserve(1).map_err(|_| ENOMEM)?;
        }
        let o = live(tables, ns, id).ok_or(EIDRM)?;
        o.t.undo.try_reserve(1).map_err(|_| ENOMEM)?;
        if let Err(i) = o.t.undo.binary_search_by_key(&list, |u| u.list) {
            o.t.undo.insert(i, u);
            l.sets.push((ns, id));
        }
        Ok(())
    }
}

/// semop(2) and semtimedop(2) up to the time `deadline` (monotonic, `u64::MAX`: none).
pub fn op(c: &Caller, id: i32, ops: &[Op], deadline: u64) -> Result<(), isize> {
    let tid = sched::current_pid();
    let undo = ops.iter().any(|o| o.flags & SEM_UNDO != 0);
    let alter = ops.iter().any(|o| o.op != 0);
    let max = ops.iter().map(|o| o.num).max().ok_or(EINVAL)? as usize;
    let mut room: Option<Undo> = None;
    let mut g;
    let mut list = 0;
    let (set, adj) = loop {
        g = SEMS.lock();
        let n = {
            let o = live(&mut g.ns, c.ns, id).ok_or(EINVAL)?;
            if max >= o.t.sems.len() { return Err(EFBIG); }
            if !o.perm.allows(c, if alter { WRITE } else { READ }) { return Err(EACCES); }
            o.t.sems.len()
        };
        if undo {
            list = g.list_for(tid, c.tgid)?;
            let have = live(&mut g.ns, c.ns, id).and_then(|o| o.t.undo_of(list)).is_some();
            if !have {
                let Some(mut u) = room.take() else {
                    drop(g);
                    let mem = Charge::take(c, 2 * n + core::mem::size_of::<Undo>())?;
                    let mut adj = Vec::new();
                    adj.try_reserve_exact(n).map_err(|_| ENOMEM)?;
                    adj.resize(n, 0i16);
                    room = Some(Undo { list: 0, adj, _mem: mem });
                    continue;
                };
                u.list = list;
                g.add_undo(c.ns, id, list, u)?;
            }
        }
        let o = live(&mut g.ns, c.ns, id).ok_or(EINVAL)?;
        let adj = if undo { o.t.undo_of(list) } else { None };
        break (&mut o.t, adj);
    };
    let stuck = match try_ops(&mut set.sems, adj.map(|i| &mut set.undo[i].adj), ops, c.tgid) {
        Tried::Done => {
            set.otime = now();
            let mut wakes = Wakes::new();
            let more = alter && set.update(&mut wakes);
            settle_set(g, c.ns, id, wakes, more);
            return Ok(());
        }
        Tried::Range => return Err(ERANGE),
        Tried::Stuck(i) if ops[i].flags & IPC_NOWAIT != 0 => return Err(EAGAIN),
        Tried::Stuck(i) => i,
    };
    let mut w = Waiter { links: Links::new(), ops: ops.as_ptr(), nops: ops.len(), at: stuck,
                         seen: set.sems[ops[stuck].num as usize].val, tid, tgid: c.tgid, list: if undo { list } else { 0 }, result: AtomicI32::new(PENDING) };
    let w: *mut Waiter = &mut w;
    // Others use this thread's stack until it is out of the queue; `c` keeps it here.
    set.waiters.push(w);
    drop(g);
    // SAFETY: the node is this call's own; others only write its result while it is waiting.
    let why = park(unsafe { &(*w).result }, tid, deadline);
    let mut g = SEMS.lock();
    // SAFETY: as above, and the lock is held.
    let r = unsafe { (*w).result.load(Ordering::Acquire) };
    if r == PENDING {
        // Still linked, so the set is still there: a removed one goes only after all of its waiters.
        if let Some(o) = g.ns.find(c.ns).and_then(|s| s.t.get(id)) { o.t.waiters.unlink(w); }
        return Err(why);
    }
    if r == 0 { Ok(()) } else { Err(r as isize) }
}

pub struct Stat { pub id: i32, pub perm: Perm, pub nsems: usize, pub otime: i64, pub ctime: i64 }
fn stat_of(id: i32, o: &Obj<Set>) -> Stat { Stat { id, perm: o.perm, nsems: o.t.sems.len(), otime: o.t.otime, ctime: o.t.ctime } }

/// IPC_STAT, SEM_STAT and SEM_STAT_ANY, as `shm::stat`.
pub fn stat(c: &Caller, id: i32, index: bool, any: bool) -> Result<Stat, isize> {
    let mut g = SEMS.lock();
    let s = g.ns.find(c.ns).ok_or(EINVAL)?;
    let (id, o) = if index { s.t.at(id as usize % IPCMNI) } else { s.t.get(id).map(|o| (id, o)) }.filter(|(_, o)| !o.t.dead).ok_or(EINVAL)?;
    if !any && !o.perm.allows(c, READ) { return Err(EACCES); }
    Ok(stat_of(id, o))
}

pub fn set(c: &Caller, id: i32, n: &NewPerm) -> Result<(), isize> {
    let mut g = SEMS.lock();
    let o = live(&mut g.ns, c.ns, id).ok_or(EINVAL)?;
    if !o.perm.owned(c) { return Err(EPERM); }
    o.perm.set(n);
    o.t.ctime = now();
    Ok(())
}

/// IPC_RMID: every waiter gets EIDRM.
pub fn remove(c: &Caller, id: i32) -> Result<(), isize> {
    let mut first = true;
    loop {
        let mut wakes = Wakes::new();
        let gone;
        {
            let mut g = SEMS.lock();
            let s = g.ns.find(c.ns).ok_or(EINVAL)?;
            let o = s.t.get(id).filter(|o| !o.t.dead || !first).ok_or(EINVAL)?;
            if first && !o.perm.owned(c) { return Err(EPERM); }
            first = false;
            o.t.dead = true;
            o.perm.key = IPC_PRIVATE;
            while !o.t.waiters.head.is_null() && !wakes.full() { let w = o.t.waiters.head; o.t.complete(w, EIDRM as i32, &mut wakes); }
            gone = if o.t.waiters.head.is_null() {
                s.sems -= o.t.sems.len();
                s.t.remove(id)
            } else { None };
        }
        wakes.send();
        if gone.is_some() { return Ok(()); }
    }
}

/// One value of semaphore `num`.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Ask { Value, Pid, Waiting { zero: bool } }

pub fn ask(c: &Caller, id: i32, num: i32, what: Ask) -> Result<i32, isize> {
    let mut g = SEMS.lock();
    let o = live(&mut g.ns, c.ns, id).ok_or(EINVAL)?;
    if !o.perm.allows(c, READ) { return Err(EACCES); }
    let s = *usize::try_from(num).ok().and_then(|n| o.t.sems.get(n)).ok_or(EINVAL)?;
    Ok(match what {
        Ask::Value => s.val as i32,
        Ask::Pid => s.pid as i32,
        Ask::Waiting { zero } => {
            let (mut n, mut p) = (0, o.t.waiters.head);
            while !p.is_null() {
                // SAFETY: linked, so valid, and the lock is held.
                let (at, next) = unsafe { (*(*p).ops.add((*p).at), (*p).links.next) };
                if at.num as i32 == num && (at.op == 0) == zero { n += 1; }
                p = next;
            }
            n
        }
    })
}

/// GETALL: the values, 2 bytes each.
pub fn values(c: &Caller, id: i32) -> Result<Vec<u16>, isize> {
    let mut v = Vec::new();
    loop {
        let n = {
            let mut g = SEMS.lock();
            let o = live(&mut g.ns, c.ns, id).ok_or(EINVAL)?;
            if !o.perm.allows(c, READ) { return Err(EACCES); }
            if v.capacity() >= o.t.sems.len() { v.extend(o.t.sems.iter().map(|s| s.val)); return Ok(v); }
            o.t.sems.len()
        };
        v.try_reserve_exact(n).map_err(|_| ENOMEM)?;
    }
}

/// Number of semaphores in a set the caller may change (for SETALL).
pub fn writable_len(c: &Caller, id: i32) -> Result<usize, isize> {
    let mut g = SEMS.lock();
    let o = live(&mut g.ns, c.ns, id).ok_or(EINVAL)?;
    if o.perm.allows(c, WRITE) { Ok(o.t.sems.len()) } else { Err(EACCES) }
}

/// SETVAL (one value, for semaphore `num`) and SETALL (`num` None): nobody's undo knows the old value any more.
pub fn set_values(c: &Caller, id: i32, num: Option<i32>, vals: &[u16]) -> Result<(), isize> {
    if vals.iter().any(|&v| v as i32 > SEMVMX) { return Err(ERANGE); }
    let mut g = SEMS.lock();
    let o = live(&mut g.ns, c.ns, id).ok_or(EINVAL)?;
    let from = match num { Some(n) => usize::try_from(n).map_err(|_| EINVAL)?, None => 0 };
    if num.is_some() && from >= o.t.sems.len() { return Err(EINVAL); }
    if !o.perm.allows(c, WRITE) { return Err(EACCES); }
    let to = from + vals.len();
    if to > o.t.sems.len() { return Err(EINVAL); }
    for (s, &v) in o.t.sems[from..to].iter_mut().zip(vals) { *s = Sem { val: v, pid: c.tgid }; }
    for u in &mut o.t.undo { u.adj[from..to].fill(0); }
    o.t.ctime = now();
    let mut wakes = Wakes::new();
    let more = o.t.update(&mut wakes);
    settle_set(g, c.ns, id, wakes, more);
    Ok(())
}

pub fn max_index(c: &Caller) -> i32 { SEMS.lock().ns.find(c.ns).map_or(0, |s| s.t.max_index()) }
/// SEM_INFO: sets and semaphores.
pub fn usage(c: &Caller) -> (usize, usize) { SEMS.lock().ns.find(c.ns).map_or((0, 0), |s| (s.t.used, s.sems)) }

pub(super) fn proc_show(ns: NsId, u: &sched::ns::IdView, w: &mut W) -> Result<(), isize> {
    let v = snapshot(|| SEMS.lock().ns.find(ns).map_or(0, |s| s.t.used), |v: &mut Vec<Stat>| {
        let mut g = SEMS.lock();
        let Some(s) = g.ns.find(ns) else { return };
        for (id, o) in s.t.iter().filter(|(_, o)| !o.t.dead).take(v.capacity()) { v.push(stat_of(id, o)); }
    })?;
    let _ = w.write_str("       key      semid perms      nsems   uid   gid  cuid  cgid      otime      ctime\n");
    for s in &v {
        let p = &s.perm;
        let _ = write!(w, "{:10} {:10}  {:4o} {:10} {:5} {:5} {:5} {:5} {:10} {:10}\n", p.key, s.id, p.mode, s.nsems,
            u.from_k_munged(0, p.uid), u.from_k_munged(1, p.gid), u.from_k_munged(0, p.cuid), u.from_k_munged(1, p.cgid), s.otime, s.ctime);
    }
    Ok(())
}

// ── Owners of undo lists ─────────────────────────────────────────────────────

/// An owner has gone: with the last one the adjustments are applied, as process `tgid`.
fn release_list(list: u64, tgid: u32) {
    if list == 0 { return; }
    let _stay = Stay::new();
    let mut l = {
        let mut g = SEMS.lock();
        let Ok(i) = g.lists.binary_search_by_key(&list, |l| l.id) else { return };
        g.lists[i].owners -= 1;
        if g.lists[i].owners != 0 { return; }
        g.lists.remove(i)
    };
    while let Some((ns, id)) = l.sets.pop() {
        let mut g = SEMS.lock();
        let Some(o) = live(&mut g.ns, ns, id) else { continue };
        let Some(i) = o.t.undo_of(list) else { continue };
        let u = o.t.undo.remove(i);
        for (s, &a) in o.t.sems.iter_mut().zip(&u.adj) {
            if a != 0 { *s = Sem { val: (s.val as i32 + a as i32).clamp(0, SEMVMX) as u16, pid: tgid }; }
        }
        let mut wakes = Wakes::new();
        let more = o.t.update(&mut wakes);
        settle_set(g, ns, id, wakes, more);
        drop(u);
    }
}

/// The task `pid` has gone: a thread, or with its last thread a process.
pub fn exit(pid: u32) {
    if OWNERS.load(Ordering::Acquire) == 0 { return; }
    loop {
        let o = {
            let mut g = SEMS.lock();
            // Its own entries; for a process also those of threads that went without a word.
            let Some(i) = g.owners.iter().position(|o| o.key >> 1 == pid as u64 || o.tgid == pid) else { return };
            let o = g.owners.remove(i);
            OWNERS.store(g.owners.len(), Ordering::Release);
            o
        };
        release_list(o.list, o.tgid);
    }
}

/// Set in the key of a thread that is about to end the other threads of its process: no thread's number is that large, so
/// the exit of that number, which `execve` gives to the old leader, does not take the entry.
const EXEC: u64 = 1 << 40;

/// Before `execve` ends the other threads of the caller's process: a list of the caller's own stays the caller's when it takes over the
/// number of the leader. If the process ends instead, [`exit`] finds the entry by the process.
pub fn exec_begin() {
    if OWNERS.load(Ordering::Acquire) == 0 { return; }
    let key = (sched::current_pid() as u64) << 1 | 1;
    rekey(key, EXEC | key);
}
/// After it: the caller, which was thread `tid`, is alone and may have another number now. Its list is that of the process, and
/// those of the threads that are gone are applied.
pub fn exec_end(tid: u32) {
    if OWNERS.load(Ordering::Acquire) == 0 { return; }
    let _stay = Stay::new();
    let tgid = sched::current_tgid();
    let (own, process) = (EXEC | (tid as u64) << 1 | 1, (tgid as u64) << 1);
    loop {
        let o = {
            let mut g = SEMS.lock();
            let keep = if g.owners.binary_search_by_key(&own, |o| o.key).is_ok() { own } else { process };
            let Some(i) = g.owners.iter().position(|o| o.tgid == tgid && o.key != keep) else { break };
            let o = g.owners.remove(i);
            OWNERS.store(g.owners.len(), Ordering::Release);
            o
        };
        release_list(o.list, tgid);
    }
    rekey(own, process);
}
/// Give the entry `from`, if there is one, the key `to`, which no entry has.
fn rekey(from: u64, to: u64) {
    let mut g = SEMS.lock();
    let Ok(i) = g.owners.binary_search_by_key(&from, |o| o.key) else { return };
    let o = g.owners.remove(i);
    let (Ok(i) | Err(i)) = g.owners.binary_search_by_key(&to, |o| o.key);
    g.owners.insert(i, Owner { key: to, ..o });
}

/// A place for an owner entry that is made later, where nothing may fail. It lives in one system call of one thread, which
/// is not taken away meanwhile.
pub struct Place {
    /// The list it will have, with a reference that is this value's; 0: a new one of its own.
    list: u64,
    thread: bool,
    open: bool,
    _stay: Stay,
}

/// For a clone: the entry the child will need. None: it needs none (a process with its own list, or a thread that shares its
/// process's).
pub fn clone_place(thread: bool, share: bool) -> Result<Option<Place>, isize> {
    if !thread && !share { return Ok(None); }
    // The usual case, a thread that shares: only a creator with an entry of its own makes a difference.
    if thread && share && OWNERS.load(Ordering::Acquire) == 0 { return Ok(None); }
    let (tid, tgid) = (sched::current_pid(), sched::current_tgid());
    let _stay = Stay::new();
    let mut g = SEMS.lock();
    if thread && share && g.owners.binary_search_by_key(&((tid as u64) << 1 | 1), |o| o.key).is_err() { return Ok(None); }
    let n = g.promised + 1;
    g.owners.try_reserve(n + 1).map_err(|_| ENOMEM)?;
    let list = if share { g.list_for(tid, tgid)? } else { 0 };
    if let Some(l) = g.list(list) { l.owners += 1; }
    g.promised += 1;
    Ok(Some(Place { list, thread, open: true, _stay }))
}

impl Place {
    /// The entry of the new task `pid`, a thread of `tgid` or a process.
    pub fn give(&mut self, pid: u32, tgid: u32) {
        if !core::mem::replace(&mut self.open, false) { return; }
        let mut g = SEMS.lock();
        g.promised -= 1;
        let key = (pid as u64) << 1 | self.thread as u64;
        let i = match g.owners.binary_search_by_key(&key, |o| o.key) { Ok(i) | Err(i) => i };
        g.owners.insert(i, Owner { key, tgid, list: self.list });
        OWNERS.store(g.owners.len(), Ordering::Release);
    }
}
impl Drop for Place {
    fn drop(&mut self) {
        if !self.open { return; }
        SEMS.lock().promised -= 1;
        release_list(self.list, sched::current_tgid());
    }
}

/// For unshare(CLONE_SYSVSEM) and a change of the IPC namespace, before anything is changed: `Ok` can be passed to [`leave`].
pub fn leave_place() -> Result<Place, isize> {
    let _stay = Stay::new();
    let mut g = SEMS.lock();
    let n = g.promised + 1;
    g.owners.try_reserve(n).map_err(|_| ENOMEM)?;
    g.promised += 1;
    Ok(Place { list: 0, thread: true, open: true, _stay })
}
/// The calling thread gives up its undo list. `alone`: it is the only one of its process.
pub fn leave(mut p: Place, alone: bool) {
    let (tid, tgid) = (sched::current_pid(), sched::current_tgid());
    let old = {
        let mut g = SEMS.lock();
        let mut take = |key: u64| g.owners.binary_search_by_key(&key, |o| o.key).ok().map(|i| core::mem::replace(&mut g.owners[i].list, 0));
        match take((tid as u64) << 1 | 1) {
            // It has an entry already, which stays, without a list.
            Some(l) => { drop(g); drop(p); l }
            None if alone => { let l = take((tgid as u64) << 1).unwrap_or(0); drop(g); drop(p); l }
            None => { drop(g); p.give(tid, tgid); 0 }
        }
    };
    release_list(old, tgid);
}
