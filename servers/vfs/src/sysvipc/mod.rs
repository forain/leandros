//! System V IPC: shared memory segments (`shm`), semaphore sets (`sem`), message queues (`msg`) and the limits of a namespace (`ctl`).
//!
//! Every IPC namespace has its own tables and limits. An identifier is `sequence number * 32768 + slot`; the sequence
//! number moves on whenever the slot search starts over, so an old identifier never names the next object in its slot.
//! The system call ABI (user copies, the `*_ds` layouts, mapping a segment) is in the kernel (`sysvipc.rs`); this module
//! owns the objects.
//!
//! Locking: one spin lock per kind. Nothing under it touches user memory, an address space or the scheduler, and what
//! needs much memory is allocated before it is taken. Objects are dropped after it is released.

use alloc::boxed::Box;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicI32, AtomicU64, AtomicUsize, Ordering};
use sched::ns::NsId;
use spin::Mutex;

pub mod ctl;
pub mod msg;
pub mod sem;
pub mod shm;

pub const EPERM: isize = -1;
pub const ENOENT: isize = -2;
pub const EINTR: isize = -4;
pub const EAGAIN: isize = -11;
pub const ENOMEM: isize = -12;
pub const EACCES: isize = -13;
pub const EEXIST: isize = -17;
pub const EINVAL: isize = -22;
pub const ENOSPC: isize = -28;
pub const EIDRM: isize = -43;

pub const IPC_PRIVATE: i32 = 0;
pub const IPC_CREAT: u32 = 0o1000;
pub const IPC_EXCL: u32 = 0o2000;
/// Access asked of [`Perm::allows`].
pub const READ: u32 = 0o444;
pub const WRITE: u32 = 0o222;
/// Slots of a table, and the largest value of its limit (Linux IPCMNI).
pub const IPCMNI: usize = 32768;

pub const CAP_IPC_LOCK: u32 = 14;
const CAP_IPC_OWNER: u32 = 15;
const CAP_SYS_ADMIN: u32 = 21;

/// Who asks, and the namespace the call is about. Every system call here holds one from its first allocation to its last user
/// copy: the thread cannot be taken away meanwhile, which would drop nothing ([`Stay`]).
pub struct Caller {
    pub ns: NsId,
    /// The user namespace that owns `ns`.
    owner: NsId,
    pub tgid: u32,
    egid: u32,
    cred: sched::CredSnap,
    _stay: Stay,
}

impl Caller {
    pub fn current() -> Result<Caller, isize> {
        let _stay = Stay::new();
        let pid = sched::current_pid();
        let ns = sched::ns::ipcns_of(pid);
        settle(ns);
        Ok(Caller { ns, owner: sched::ns::owner_userns(3, ns), tgid: sched::current_tgid(), egid: sched::egid_of(pid),
                    cred: sched::cred_snap_of(pid).ok_or(EPERM)?, _stay })
    }
    /// The user namespace ids are shown and read in.
    pub fn userns(&self) -> NsId { self.cred.userns }
    /// `cap` over the owner of the IPC namespace.
    fn capable(&self, cap: u32) -> bool {
        sched::caps::capable_snap(self.cred.userns, self.cred.euid, self.cred.caps[0], self.owner, cap)
    }
    /// Whose share of the kernel memory the call uses. Inside a user namespace it is that of the user who made the outermost
    /// one, whichever user the caller is there; a namespace the superuser made has a share of its own. None: the superuser.
    fn payer(&self) -> Option<u64> {
        let mut ns = self.cred.userns;
        if ns == 0 { return Some(self.cred.euid as u64).filter(|&u| u != 0); }
        loop {
            match sched::ns::owner_userns(0, ns) { 0 => break, up => ns = up }
        }
        Some(match sched::ns::owner(ns).0 { 0 => 1 << 32 | ns as u64, uid => uid as u64 })
    }
    fn in_group(&self, gid: u32) -> bool {
        self.cred.fsgid == gid || self.cred.groups[..(self.cred.ngroups as usize).min(self.cred.groups.len())].contains(&gid)
    }
}

/// Owner and mode of an object (Linux `kern_ipc_perm`); kernel ids.
#[derive(Clone, Copy)]
pub struct Perm { pub key: i32, pub uid: u32, pub gid: u32, pub cuid: u32, pub cgid: u32, pub mode: u32, pub seq: u16 }

impl Perm {
    fn new(c: &Caller, key: i32, flags: u32) -> Perm {
        let (u, g) = (c.cred.euid, c.egid);
        Perm { key, uid: u, gid: g, cuid: u, cgid: g, mode: flags & 0o777, seq: 0 }
    }
    /// Linux `ipcperms`: `want` has the wanted bits in any or all of the three groups.
    fn allows(&self, c: &Caller, want: u32) -> bool {
        let want = want >> 6 | want >> 3 | want;
        let have = if c.cred.euid == self.cuid || c.cred.euid == self.uid { self.mode >> 6 }
            else if c.in_group(self.cgid) || c.in_group(self.gid) { self.mode >> 3 } else { self.mode };
        want & !have & 7 == 0 || c.capable(CAP_IPC_OWNER)
    }
    /// May the caller change or remove the object?
    fn owned(&self, c: &Caller) -> bool {
        c.cred.euid == self.cuid || c.cred.euid == self.uid || c.capable(CAP_SYS_ADMIN)
    }
    /// IPC_SET.
    fn set(&mut self, n: &NewPerm) {
        self.uid = n.uid;
        self.gid = n.gid;
        self.mode = self.mode & !0o777 | n.mode & 0o777;
    }
}

/// What IPC_SET gives an object, in kernel ids.
pub struct NewPerm { pub uid: u32, pub gid: u32, pub mode: u32 }

pub struct Obj<T> { pub perm: Perm, pub t: T }

/// The objects of one kind in one namespace.
pub struct Table<T> { slots: Vec<Option<Box<Obj<T>>>>, used: usize, last: Option<usize>, seq: u16, free: usize }

impl<T> Table<T> {
    const fn new() -> Table<T> { Table { slots: Vec::new(), used: 0, last: None, seq: 0, free: 0 } }

    fn index(&self, id: i32) -> Option<usize> {
        if id < 0 { return None; }
        let (i, seq) = (id as usize % IPCMNI, (id as usize / IPCMNI) as u16);
        self.slots.get(i)?.as_ref().filter(|o| o.perm.seq == seq).map(|_| i)
    }
    fn get(&mut self, id: i32) -> Option<&mut Obj<T>> {
        let i = self.index(id)?;
        self.slots[i].as_deref_mut()
    }
    /// The object in slot `i`, whatever its sequence number (the *_STAT commands), with its identifier.
    fn at(&mut self, i: usize) -> Option<(i32, &mut Obj<T>)> {
        let o = self.slots.get_mut(i)?.as_deref_mut()?;
        Some((Self::id_of(i, o.perm.seq), o))
    }
    fn id_of(i: usize, seq: u16) -> i32 { (seq as usize * IPCMNI + i) as i32 }
    fn find_key(&self, key: i32) -> Option<i32> {
        if key == IPC_PRIVATE { return None; }
        self.iter().find(|(_, o)| o.perm.key == key).map(|(id, _)| id)
    }
    fn iter(&self) -> impl Iterator<Item = (i32, &Obj<T>)> {
        self.slots.iter().enumerate().filter_map(|(i, o)| o.as_deref().map(|o| (Self::id_of(i, o.perm.seq), o)))
    }
    /// The highest slot in use, 0 for an empty table (the return value of *_INFO).
    fn max_index(&self) -> i32 { self.slots.iter().rposition(|o| o.is_some()).unwrap_or(0) as i32 }

    /// Give `o` a slot; `limit`: objects the namespace may have. On an error the object comes back, to be dropped unlocked.
    fn insert(&mut self, mut o: Box<Obj<T>>, limit: usize) -> Result<i32, (isize, Box<Obj<T>>)> {
        if self.used >= limit.min(IPCMNI) { return Err((ENOSPC, o)); }
        // Every slot below `free` is in use.
        let i = match self.slots[self.free.min(self.slots.len())..].iter().position(|s| s.is_none()) {
            Some(n) => self.free + n,
            None => {
                if self.slots.len() == self.slots.capacity() && self.slots.try_reserve(16).is_err() { return Err((ENOMEM, o)); }
                self.slots.push(None);
                self.slots.len() - 1
            }
        };
        // Two uses of one slot always have a step back of the search between them: the number has moved on.
        if self.last.map_or(false, |l| i <= l) { self.seq = self.seq.wrapping_add(1); }
        self.last = Some(i);
        self.free = i + 1;
        self.used += 1;
        o.perm.seq = self.seq;
        self.slots[i] = Some(o);
        Ok(Self::id_of(i, self.seq))
    }

    fn remove(&mut self, id: i32) -> Option<Box<Obj<T>>> {
        let i = self.index(id)?;
        self.used -= 1;
        self.free = self.free.min(i);
        self.slots[i].take()
    }
}

/// The state of one kind in every namespace that ever used it, by namespace id.
struct PerNs<N> { v: Vec<(NsId, N)> }

impl<N> PerNs<N> {
    const fn new() -> PerNs<N> { PerNs { v: Vec::new() } }
    fn find(&mut self, ns: NsId) -> Option<&mut N> {
        let i = self.v.binary_search_by_key(&ns, |e| e.0).ok()?;
        Some(&mut self.v[i].1)
    }
    fn make(&mut self, ns: NsId, new: fn() -> N) -> Result<&mut N, isize> {
        let i = match self.v.binary_search_by_key(&ns, |e| e.0) {
            Ok(i) => i,
            Err(i) => {
                self.v.try_reserve(1).map_err(|_| ENOMEM)?;
                self.v.insert(i, (ns, new()));
                i
            }
        };
        Ok(&mut self.v[i].1)
    }
    fn remove(&mut self, ns: NsId) -> Option<N> {
        let i = self.v.binary_search_by_key(&ns, |e| e.0).ok()?;
        Some(self.v.remove(i).1)
    }
}

fn now() -> i64 { (sched::realtime_ns() / 1_000_000_000) as i64 }

/// `Vec` of what `each` makes of every object of `t`, with its memory taken while nothing is locked. `count` and `fill` lock.
fn snapshot<R>(count: impl Fn() -> usize, fill: impl Fn(&mut Vec<R>)) -> Result<Vec<R>, isize> {
    let mut v = Vec::new();
    loop {
        let n = count();
        v.try_reserve_exact(n).map_err(|_| ENOMEM)?;
        v.clear();
        // Fills at most the capacity; more objects than that came in between.
        fill(&mut v);
        if count() <= v.capacity() { return Ok(v); }
    }
}

// ── Kernel memory ────────────────────────────────────────────────────────────

/// Bytes of kernel memory in semaphore sets, undo lists, lists of operations and messages, of all namespaces: the sum, and by
/// payer ([`Caller::payer`]) the part of everybody but the superuser. There is no memory cgroup to charge, and hardly any of it goes
/// away with the process that made it, so all together get a sixteenth of the memory, and one payer a quarter of that.
static USED: Mutex<(usize, Vec<(u64, usize)>)> = Mutex::new((0, Vec::new()));

/// A part of [`USED`], given back when dropped.
pub struct Charge { n: usize, payer: Option<u64> }
impl Charge {
    pub fn take(c: &Caller, n: usize) -> Result<Charge, isize> {
        let max = mm::buddy::total_pages() / 16 * mm::buddy::PAGE_SIZE;
        let payer = c.payer();
        let (all, by) = &mut *USED.lock();
        let sum = all.checked_add(n).filter(|&s| s <= max).ok_or(ENOMEM)?;
        if let Some(p) = payer {
            let i = by.binary_search_by_key(&p, |e| e.0);
            let own = i.map_or(0, |i| by[i].1) + n;
            if own > max / 4 { return Err(ENOMEM); }
            match i {
                Ok(i) => by[i].1 = own,
                Err(i) => { by.try_reserve(1).map_err(|_| ENOMEM)?; by.insert(i, (p, own)); }
            }
        }
        *all = sum;
        Ok(Charge { n, payer })
    }
}
impl Drop for Charge {
    fn drop(&mut self) {
        let (all, by) = &mut *USED.lock();
        *all -= self.n;
        let Some(i) = self.payer.and_then(|p| by.binary_search_by_key(&p, |e| e.0).ok()) else { return };
        by[i].1 -= self.n;
        if by[i].1 == 0 { by.remove(i); }
    }
}

// ── Waiting threads ──────────────────────────────────────────────────────────

/// The result of a waiter that has none yet; results are 0 or a negative errno.
const PENDING: i32 = 1;

/// The calling thread cannot be taken away by the end of its process while this lives. A thread that is taken away drops
/// nothing: its memory would stay charged, and others use the stack of one that waits. A signal, a stop or an end of the
/// process still ends a wait at once.
struct Stay;
impl Stay { fn new() -> Stay { sched::ksync::must_finish_begin(); Stay } }
impl Drop for Stay { fn drop(&mut self) { sched::ksync::must_finish_end(); } }

/// A waiting thread's entry, on its own stack, in the queue of the object it waits for.
trait Entry: Sized { fn links(&mut self) -> &mut Links<Self>; }
struct Links<N> { prev: *mut N, next: *mut N }
impl<N> Links<N> { const fn new() -> Links<N> { Links { prev: core::ptr::null_mut(), next: core::ptr::null_mut() } } }

/// Waiting threads, first come first. Every use is under the lock of the kind; an entry stays valid as long as it is linked,
/// because its thread stays in the kernel ([`Caller`]) and takes it out before it leaves.
struct Queue<N> { head: *mut N, tail: *mut N }
impl<N: Entry> Queue<N> {
    const fn new() -> Queue<N> { Queue { head: core::ptr::null_mut(), tail: core::ptr::null_mut() } }
    fn push(&mut self, n: *mut N) {
        // SAFETY: `n` is the caller's own entry, not linked yet; the tail is linked and so valid.
        unsafe {
            *(*n).links() = Links { prev: self.tail, next: core::ptr::null_mut() };
            if self.tail.is_null() { self.head = n } else { (*self.tail).links().next = n }
        }
        self.tail = n;
    }
    fn len(&self) -> usize {
        let (mut n, mut p) = (0, self.head);
        // SAFETY: linked, so valid.
        while !p.is_null() { n += 1; p = unsafe { (*p).links().next }; }
        n
    }
    fn unlink(&mut self, n: *mut N) {
        // SAFETY: `n` is linked, so it and its neighbours are valid.
        unsafe {
            let Links { prev, next } = core::mem::replace((*n).links(), Links::new());
            if prev.is_null() { self.head = next } else { (*prev).links().next = next }
            if next.is_null() { self.tail = prev } else { (*next).links().prev = prev }
        }
    }
}

fn wait_key(tid: u32) -> u64 { sched::poll_key(sched::poll_class::SYSVIPC, tid) }

/// Threads to wake once the lock is released.
struct Wakes { tids: [u32; 32], n: usize }
impl Wakes {
    fn new() -> Wakes { Wakes { tids: [0; 32], n: 0 } }
    fn full(&self) -> bool { self.n == self.tids.len() }
    /// Not when it is full.
    fn add(&mut self, tid: u32) { self.tids[self.n] = tid; self.n += 1; }
    fn send(&mut self) {
        for &t in &self.tids[..self.n] { sched::wake_poll_key(wait_key(t)); }
        self.n = 0;
    }
}

/// Sleep until `result` is there (0), or say why not: EINTR or, from `deadline` (monotonic) on, EAGAIN. A result may come
/// in all the same until the caller has taken itself out of the queue.
fn park(result: &AtomicI32, tid: u32, deadline: u64) -> isize {
    let tag = sched::PollTag::keyed(&[wait_key(tid)], 0);
    loop {
        // Announced first, looked after that: a result between the two wakes.
        sched::block_on_poll_prepare_tag(deadline, &tag);
        let why = if result.load(Ordering::Acquire) != PENDING { Some(0) }
            else if sched::has_deliverable_signal() || sched::signal::stop_or_exit_pending() { Some(EINTR) }
            else if sched::monotonic_ns() >= deadline { Some(EAGAIN) } else { None };
        match why {
            Some(e) => { sched::block_on_poll_cancel(); return e; }
            None => sched::block_on_poll_commit(),
        }
    }
}

// ── Namespaces that have gone ────────────────────────────────────────────────

/// One bit per IPC namespace id whose namespace has gone and whose tables are still there.
static GONE: [AtomicU64; sched::ns::NS_MAX / 64] = [const { AtomicU64::new(0) }; sched::ns::NS_MAX / 64];
static ANY_GONE: AtomicBool = AtomicBool::new(false);
/// Held from the look at a `GONE` bit until its tables are out and the bit is clear: a new namespace with the same id
/// comes past `settle` only after that, so what it makes is never taken for the old one's.
static REAP: Mutex<()> = Mutex::new(());
static REAP_WORK: sched::workqueue::Work = sched::workqueue::Work::new(reap_work, 0);

/// The last reference to a namespace, of any kind, has gone; its id is free after this. Any context.
fn on_ns_gone(ns: NsId) {
    GONE[ns as usize / 64].fetch_or(1 << (ns % 64), Ordering::AcqRel);
    ANY_GONE.store(true, Ordering::Release);
    sched::workqueue::queue_work(&REAP_WORK);
}

fn is_gone(ns: NsId) -> bool { GONE[ns as usize / 64].load(Ordering::Acquire) >> (ns % 64) & 1 != 0 }

/// Before the first use of `ns`: remove what an earlier namespace with that id left.
fn settle(ns: NsId) {
    if !is_gone(ns) { return; }
    let old = {
        let _g = REAP.lock();
        if !is_gone(ns) { return; }
        let old = (ctl::take_ns(ns), shm::take_ns(ns), sem::take_ns(ns), msg::take_ns(ns));
        GONE[ns as usize / 64].fetch_and(!(1 << (ns % 64)), Ordering::AcqRel);
        old
    };
    drop(old);
}

extern "C" fn reap_work(_: usize) {
    if !ANY_GONE.swap(false, Ordering::AcqRel) { return; }
    for w in 0..GONE.len() {
        let mut bits = GONE[w].load(Ordering::Acquire);
        while bits != 0 {
            settle((w * 64) as NsId + bits.trailing_zeros() as NsId);
            bits &= bits - 1;
        }
    }
}

fn stamp() -> (i64, u32) { (now(), sched::cached_tgid()) }

/// Once, at boot.
pub fn init() {
    mm::shmem::set_stamp_hook(stamp);
    sched::ns::add_ns_gone_hook(on_ns_gone);
}

// ── /proc/sysvipc ────────────────────────────────────────────────────────────

pub const PROC_FILES: &[&str] = &["shm", "sem", "msg"];

/// Writes text without allocating a line at a time.
struct W<'a>(&'a mut fscore::text::Text);
impl core::fmt::Write for W<'_> {
    fn write_str(&mut self, s: &str) -> core::fmt::Result { self.0.push_str(s); Ok(()) }
}

/// An open of a file of /proc/sysvipc by `pid`: the token of the namespace it will show, whoever reads it.
pub fn proc_open(pid: u32) -> u64 { sched::ns::token(sched::ns::ipcns_of(pid)) }

/// `/proc/sysvipc/<name>` of the namespace `tok` ([`proc_open`]), with the user and pid numbers of `pid`.
pub fn proc_show(name: &str, pid: u32, tok: u64, out: &mut fscore::text::Text) -> Result<(), isize> {
    let held = sched::ns::by_token(3, tok).ok_or(ENOENT)?;
    let ns = held.id();
    settle(ns);
    let v = sched::ns::view_of(pid);
    let pns = sched::pidns::pidns_of(pid);
    match name {
        "shm" => shm::proc_show(ns, &v, pns, &mut W(out)),
        "sem" => sem::proc_show(ns, &v, &mut W(out)),
        "msg" => msg::proc_show(ns, &v, pns, &mut W(out)),
        _ => Err(ENOENT),
    }
}
