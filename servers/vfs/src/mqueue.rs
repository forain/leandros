//! POSIX message queues (mq_open & friends) and the mqueue filesystem.
//!
//! Queues are named per IPC namespace: the table is keyed by
//! `(ipcns id, name)`, so a task in a fresh CLONE_NEWIPC never sees a queue of
//! its parent. A queue is reached through an `mqd` -- an ordinary fd of kind
//! `VnodeKind::Mq { slot }` -- or, for ls/stat/rm/cat, through the path
//! `/dev/mqueue/<name>` (the tree an `mqueue` mount aliases to). Blocking and
//! the syscall ABI live in the kernel (`sys_mq_*`); this module owns the data
//! and the non-blocking primitives, and reports "would block" as EAGAIN.
//!
//! A syscall works on an [`MqRef`]: a reference on the queue, taken in the same hold of the descriptor table's lock as the
//! lookup. Every function finds the queue by its name (`SlotId`), which no later queue gets.

use alloc::vec::Vec;
use spin::Mutex;
use crate::slotid::SlotId;
use crate::{err_reply, ok_reply, O_DIRECTORY, VnodeKind, FdEntry, TblSlot, find_tbl, get_or_create, ofd, exec_regular_only};

pub const MQ_DIR: &[u8] = b"/dev/mqueue";

// A mount shows the queues of the IPC namespace it was made in, whoever looks. Those of the initial one are the directory
// `/dev/mqueue`; the others have one superblock per namespace, with a root in the hidden space (`mnt::SB_ROOT`). It does not keep
// the namespace: once that is gone, the mount is an empty directory in which nothing can be made.

const PREFIX: &[u8] = b"/.leandros-sb/mqueue/";
/// Superblock id, namespace (`sched::ns::key_of`), root (of `ROOTS`).
static INST: Mutex<Vec<(u32, u64, &'static [u8])>> = Mutex::new(Vec::new());

/// A path for a root. Descriptors of the directory name it, so it is never freed, but used again.
struct Place { path: &'static [u8], busy: bool, users: u32, left: u64 }
static ROOTS: Mutex<Vec<Place>> = Mutex::new(Vec::new());
/// So many paths that nobody uses wait before the one that waited longest is used again: a call that is still at the directory of a
/// namespace that has gone finds nothing there.
const WAITING: usize = 64;
fn root_new() -> Result<&'static [u8], i32> {
    static NEXT: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(1);
    {
        let mut t = ROOTS.lock();
        let (mut n, mut first) = (0, None::<(u64, usize)>);
        for (i, p) in t.iter().enumerate().filter(|(_, p)| !p.busy && p.users == 0) {
            n += 1;
            if first.map_or(true, |f| p.left < f.0) { first = Some((p.left, i)); }
        }
        if let Some((_, i)) = first.filter(|_| n > WAITING) { t[i].busy = true; return Ok(t[i].path); }
    }
    let path = crate::mnt::sb_path("mqueue", NEXT.fetch_add(1, core::sync::atomic::Ordering::Relaxed));
    let mut t = fscore::room::lock_room(&ROOTS, 1)?;
    let path: &'static [u8] = path.leak();
    t.push(Place { path, busy: true, users: 0, left: 0 });
    Ok(path)
}
fn root_left(root: &[u8]) {
    static LEFT: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(1);
    let n = LEFT.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
    if let Some(p) = ROOTS.lock().iter_mut().find(|p| p.path == root) { (p.busy, p.left) = (false, n); }
}
/// A descriptor of the directory `path` came or went (also one on its way through a socket).
#[inline]
pub fn dir_used(path: &[u8], more: bool) {
    if !path.starts_with(PREFIX) { return; }
    if let Some(p) = ROOTS.lock().iter_mut().find(|p| p.path == path) { p.users = if more { p.users + 1 } else { p.users.saturating_sub(1) }; }
}

/// The root for a new mount by `pid`, held until the mount has a reference of its own.
pub struct Root { id: u32, path: &'static [u8] }
impl Root {
    pub fn of(pid: u32) -> Result<Root, i32> {
        let ns = ipc_key(pid);
        if ns == sched::ns::key_of(0) { return Ok(Root { id: 0, path: MQ_DIR }); }
        let known = |t: &[(u32, u64, &'static [u8])]| t.iter().find(|e| e.1 == ns).copied()
            .filter(|e| crate::mnt::sb_get_of_path(e.2).is_some()).map(|e| Root { id: e.0, path: e.2 });
        if let Some(r) = known(&INST.lock()) { return Ok(r); }
        let path = root_new()?;
        let id = crate::mnt::sb_create_at("mqueue", path, Some(destroyed)).inspect_err(|_| root_left(path))?;
        crate::mnt::sb_get(id);
        // From here on `r` gives the superblock back; its hook finds no entry when there is none yet.
        let mut r = Root { id, path: MQ_DIR };
        let mut t = fscore::room::lock_room(&INST, 1)?;
        r.path = path;
        t.push((id, ns, path));
        drop(t);
        Ok(r)
    }
    pub fn id(&self) -> u32 { self.id }
    pub fn path(&self) -> &'static [u8] { self.path }
}
impl Drop for Root { fn drop(&mut self) { crate::mnt::sb_put(self.id); } }

fn destroyed(root: &[u8]) {
    INST.lock().retain(|e| e.2 != root);
    root_left(root);
}

/// The root `path` is or lies below, with its namespace and the rest of the path.
fn split(path: &[u8]) -> Option<(u32, u64, &'static [u8], &[u8])> {
    let (root, rest) = if path.starts_with(PREFIX) {
        let n = path[PREFIX.len()..].iter().position(|&c| c == b'/').map_or(path.len(), |i| PREFIX.len() + i);
        path.split_at(n)
    } else if path.starts_with(MQ_DIR) { path.split_at(MQ_DIR.len()) } else { return None };
    if !rest.is_empty() && rest[0] != b'/' { return None; }
    let rest = rest.strip_prefix(b"/").unwrap_or(rest);
    if root == MQ_DIR { return Some((0, sched::ns::key_of(0), MQ_DIR, rest)); }
    INST.lock().iter().find(|e| e.2 == root).map(|e| (e.0, e.1, e.2, rest))
}

/// The superblock of the backing path `path`, unless it is that of `/dev/mqueue`.
pub fn inst_of(path: &[u8]) -> Option<u32> { split(path).map(|s| s.0).filter(|&i| i != 0) }
/// The namespace whose queues the directory `path` shows, and its name for a vnode.
pub fn dir(path: &[u8]) -> Option<(u64, &'static [u8])> { split(path).filter(|s| s.3.is_empty()).map(|s| (s.1, s.2)) }
/// Is `path` the root of one of those superblocks?
pub fn inst_dir(path: &[u8]) -> bool { path.starts_with(PREFIX) && dir(path).is_some() }
/// (mode, uid, gid) of the directory of `ns`.
pub fn dir_stat(ns: u64) -> (u32, u32, u32) { let m = dir_meta(ns); (m.mode as u32, m.uid, m.gid) }
const NAME_MAX: usize = 255;
/// In all namespaces together.
const MAX_QUEUES: usize = 4096;
const O_ACCMODE: u32 = 3;
const O_CREAT: u32 = 0o100;
const O_EXCL: u32 = 0o200;
const O_NONBLOCK: u32 = 0o4000;
const O_CLOEXEC: u32 = 0x8_0000;
const O_PATH: u32 = 0x20_0000;
/// `sched::ns` link kind of an IPC namespace.
const NS_KIND_IPC: usize = 3;
pub const SI_MESGQ: i32 = -3;

// /proc/sys/fs/mqueue/*
pub static MSG_MAX: Mutex<i64> = Mutex::new(10);
pub static MSGSIZE_MAX: Mutex<i64> = Mutex::new(8192);
pub static QUEUES_MAX: Mutex<i64> = Mutex::new(256);
pub static MSG_DEFAULT: Mutex<i64> = Mutex::new(10);
pub static MSGSIZE_DEFAULT: Mutex<i64> = Mutex::new(8192);

struct Msg { prio: u32, data: Vec<u8> }

struct Mq {
    id: SlotId,
    /// `sched::ns::key_of` its IPC namespace.
    ns: u64,
    /// Real uid of the maker, whose RLIMIT_MSGQUEUE it counts for with `charge` bytes.
    payer: u32,
    charge: u64,
    name: Vec<u8>,
    maxmsg: i64,
    msgsize: i64,
    mode: u32,
    uid: u32,
    gid: u32,
    refs: u32,
    unlinked: bool,
    seq: u64,
    bytes: u64,
    msgs: Vec<Msg>, // highest priority first, FIFO within a priority
    recv_waiters: u32,
    /// (who, signo, sigev_value); None = no registration.
    notify: Option<(sched::ProcRef, u32, u64)>,
}

static MQS: Mutex<Vec<Option<Mq>>> = Mutex::new(Vec::new());

pub fn key(id: SlotId) -> u64 { sched::poll_key(sched::poll_class::MQ, id.index() as u32) }

impl Mq {
    fn meta(&self) -> xattr::FileMeta { xattr::FileMeta { mode: (0o100000 | self.mode) as u16, uid: self.uid, gid: self.gid } }
    /// May the caller open it with `oflag`? 0 or -errno. Access mode 3 opens for neither and needs both permissions.
    fn may_open(&self, cred: &xattr::Cred, oflag: u32) -> isize {
        if oflag & O_PATH != 0 { return 0; }
        let mask = match oflag & O_ACCMODE {
            0 => xattr::MAY_READ,
            1 => xattr::MAY_WRITE,
            _ => xattr::MAY_READ | xattr::MAY_WRITE,
        };
        if xattr::may_access(&self.meta(), cred, None, mask) { 0 } else { -13 }
    }
}

/// The caller's IPC namespace.
fn ipc_key(pid: u32) -> u64 { sched::ns::key_of(sched::ns::ipcns_of(pid)) }

/// Remove the queues of IPC namespaces that are gone; the ones still open go with their last descriptor.
pub fn reap() {
    if !sched::ns::take_ipc_gone() { return; }
    let mut from = 0;
    loop {
        let gone = {
            let mut mqs = MQS.lock();
            let Some(i) = mqs.iter().skip(from).position(|q| matches!(q, Some(q) if !q.unlinked && !sched::ns::key_live(q.ns))) else { return };
            from += i + 1;
            let e = &mut mqs[from - 1];
            match e { Some(q) if q.refs != 0 => { q.unlinked = true; None } _ => e.take() }
        };
        if let Some(q) = gone { sched::wake_poll_key(key(q.id)); }
    }
}

/// What a queue counts for in RLIMIT_MSGQUEUE: its messages, each with Linux's `msg_msg` and `posix_msg_tree_node`.
fn charge_of(maxmsg: i64, msgsize: i64) -> Option<u64> {
    const PER_MSG: u64 = 48 + 48;
    (maxmsg as u64).checked_mul((msgsize as u64).checked_add(PER_MSG)?)
}

/// The directory of the queues of IPC namespace `ns`: anybody may make one, only its owner removes it.
fn dir_meta(ns: u64) -> xattr::FileMeta {
    let uid = if sched::ns::key_live(ns) { sched::ns::root_k(sched::ns::owner_userns(NS_KIND_IPC, ns as _)).unwrap_or(0) } else { 0 };
    xattr::FileMeta { mode: 0o041777, uid, gid: uid }
}

fn live(mqs: &mut [Option<Mq>], id: SlotId) -> Option<&mut Mq> { mqs.get_mut(id.index())?.as_mut().filter(|q| q.id == id) }

/// Drop one reference of `id`; `also` runs on the queue. It goes with the last one once it has no name.
fn put(id: SlotId, also: impl FnOnce(&mut Mq), wake: fn(u64)) {
    let gone = {
        let mut mqs = MQS.lock();
        let Some(q) = live(&mut mqs, id) else { return };
        q.refs = q.refs.saturating_sub(1);
        also(q);
        if q.refs != 0 || !(q.unlinked || !sched::ns::key_live(q.ns)) { return; }
        mqs[id.index()].take()
    };
    drop(gone);
    wake(key(id));
}

/// The queue one call works on, with a reference on it. The task runs on until this is dropped, except where the call waits
/// ([`MqRef::pause`]).
pub struct MqRef { id: SlotId, flags: u32, paused: bool, recv: bool }
impl MqRef {
    /// The queue behind the mqd `fd`.
    pub fn of_fd(pid: u32, fd: usize) -> Result<MqRef, isize> {
        let mut tbls = TblSlot::new();
        let tbl = find_tbl(sched::tgid_of(pid), &mut tbls).ok_or(-9isize)?;
        if !tbl.fds.used(fd) { return Err(-9); }
        let VnodeKind::Mq { slot: id } = tbl.fds[fd].kind else { return Err(-9) };
        let flags = tbl.fds[fd].flags;
        if flags & O_PATH != 0 { return Err(-9); }
        sched::ksync::must_finish_begin();
        if !ref_inc(id) { sched::ksync::must_finish_end(); return Err(-9); }
        Ok(MqRef { id, flags, paused: false, recv: false })
    }
    pub fn id(&self) -> SlotId { self.id }
    /// The descriptor's flags at the lookup.
    pub fn flags(&self) -> u32 { self.flags }
    /// The call waits, or copies user memory: a task that is killed there does not run the rest of it, so its scheduler
    /// slot has the reference. `recv`: it waits for a message, and a registered notification is not due.
    pub fn pause(&mut self, recv: bool) {
        if self.paused { return; }
        (self.paused, self.recv) = (true, recv);
        {
            let mut mqs = MQS.lock();
            if let Some(q) = live(&mut mqs, self.id) { q.recv_waiters += recv as u32; }
            // Nothing was there: a call waits for one thing at a time.
            let k = sched::TaskKept::new(kept_drop, self.id.to_bits(), recv as u64);
            if let Some(old) = sched::task_kept_swap(Some(k)) { old.forget(); }
        }
        sched::ksync::must_finish_end();
    }
    /// The call goes on.
    pub fn resume(&mut self) {
        if !self.paused { return; }
        self.paused = false;
        sched::ksync::must_finish_begin();
        let mut mqs = MQS.lock();
        if let Some(k) = sched::task_kept_swap(None) { k.forget(); }
        if let Some(q) = live(&mut mqs, self.id) { q.recv_waiters = q.recv_waiters.saturating_sub(self.recv as u32); }
    }
}
impl Drop for MqRef {
    fn drop(&mut self) {
        self.resume();
        put(self.id, |_| {}, sched::wake_poll_key);
        sched::ksync::must_finish_end();
    }
}
/// A thread was killed while its call was paused. Runs where a dead task is freed: no wake-up at once.
fn kept_drop(id: u64, recv: u64) {
    put(SlotId::from_bits(id), |q| q.recv_waiters = q.recv_waiters.saturating_sub(recv as u32), sched::request_poll_wake_key);
}

/// Live queues, unlinked ones that are still open included (for /proc/kobjcount).
pub fn live_count() -> usize { MQS.lock().iter().flatten().count() }

fn clean_name(name: &[u8]) -> Result<&[u8], isize> {
    let n = name.strip_prefix(b"/").unwrap_or(name);
    if n.is_empty() { return Err(-22); }
    if n == b"." || n == b".." { return Err(-22); }
    if n.contains(&b'/') { return Err(-13); } // EACCES, as Linux
    if n.len() > NAME_MAX { return Err(-36); } // ENAMETOOLONG
    Ok(n)
}

fn find(mqs: &[Option<Mq>], ns: u64, name: &[u8]) -> Option<usize> {
    mqs.iter().position(|q| matches!(q, Some(q) if !q.unlinked && q.ns == ns && q.name == name))
}

/// mq_open (the descriptor is always close-on-exec): look up or create `name` in `pid`'s IPC namespace and install an
/// mqd. `attr` = (mq_maxmsg, mq_msgsize) when the caller passed one.
pub fn open(pid: u32, name: &[u8], oflag: u32, mode: u32, attr: Option<(i64, i64)>) -> isize {
    let name = match clean_name(name) { Ok(n) => n, Err(e) => return e };
    let number = match crate::OpenNumber::take(pid, oflag) { Ok(n) => n, Err(e) => return e as isize };
    let r = open_named(ipc_key(pid), pid, name, oflag | O_CLOEXEC, mode, attr, false, None);
    number.end(r as i64);
    r
}

/// `ask`: asked with the queue there and its rights checked, before there is a descriptor. A refusal leaves a new queue in
/// place, as Linux.
fn open_named(ns: u64, pid: u32, name: &[u8], oflag: u32, mode: u32, attr: Option<(i64, i64)>, by_path: bool, ask: Option<&mut dyn FnMut() -> i32>) -> isize {
    let (cred, umask) = (crate::cred_of(pid), sched::umask(u32::MAX));
    let (payer, limit) = if oflag & O_CREAT == 0 { (0, 0) } else {
        reap();
        (sched::cred_snap_of(pid).map_or(0, |s| s.ruid), sched::rlimit_of(pid, sched::task::RLIMIT_MSGQUEUE))
    };
    // The maker's ids must be known in the user namespace that owns the queues' namespace.
    let view = sched::ns::view_of_ns(sched::ns::owner_userns(NS_KIND_IPC, ns as _));
    let mapped = { let v = xattr::IdView { ns: view.ns, n: view.n, ext: view.ext }; v.maps_k(0, cred.euid) && v.maps_k(1, cred.egid) };
    // Linux reserves the descriptor first: without one nobody is asked and no queue is made.
    if ask.is_some() {
        let mut tbls = TblSlot::new();
        if let Err(e) = get_or_create(pid, &mut tbls).ok_or(-23).and_then(|t| if t.can_open() { Ok(()) } else { Err(t.no_fd) }) { return e as isize; }
    }
    // Before the lock: memory for a queue that may have to be made.
    let mut own = Vec::new();
    if oflag & O_CREAT != 0 {
        if own.try_reserve_exact(name.len()).is_err() { return -12; }
        own.extend_from_slice(name);
    }
    // The descriptor's reference is taken in the hold of the lock that finds the queue, and reaches the descriptor.
    let _f = sched::ksync::MustFinish::new();
    let (id, made) = {
        let mut mqs = MQS.lock();
        match find(&mqs, ns, name).and_then(|s| mqs[s].as_mut()) {
            Some(q) => {
                if oflag & O_CREAT != 0 && oflag & O_EXCL != 0 { return -17; } // EEXIST
                if !by_path && oflag & O_ACCMODE == 3 { return -22; }
                let r = q.may_open(&cred, oflag);
                if r < 0 { return r; }
                q.refs += 1;
                (q.id, false)
            }
            None => {
                if oflag & O_CREAT == 0 { return -2; }
                // Asked under the lock: `reap` takes it after the end of the namespace.
                if !sched::ns::key_live(ns) { return -13; }
                if !mapped { return -75; } // EOVERFLOW
                let (maxmsg, msgsize) = match attr {
                    Some((m, s)) => {
                        if m <= 0 || s <= 0 { return -22; }
                        if m > *MSG_MAX.lock() || s > *MSGSIZE_MAX.lock() { return -22; }
                        (m, s)
                    }
                    None => (*MSG_DEFAULT.lock(), *MSGSIZE_DEFAULT.lock()),
                };
                let (mut here, mut paid) = (0, 0u64);
                for q in mqs.iter().flatten() {
                    here += (q.ns == ns) as i64;
                    if q.payer == payer { paid += q.charge; }
                }
                if here >= *QUEUES_MAX.lock() { return -28; } // ENOSPC
                let Some(charge) = charge_of(maxmsg, msgsize) else { return -75 }; // EOVERFLOW
                if paid.saturating_add(charge) > limit { return -24; } // EMFILE
                let s = match mqs.iter().position(|q| q.is_none()) {
                    Some(s) => s,
                    None => {
                        if mqs.len() >= MAX_QUEUES || mqs.try_reserve(1).is_err() { return -12; }
                        mqs.push(None);
                        mqs.len() - 1
                    }
                };
                let id = SlotId::new(s);
                mqs[s] = Some(Mq {
                    id, ns, payer, charge, name: own, maxmsg, msgsize, mode: mode & 0o7777 & !umask,
                    uid: cred.euid, gid: cred.egid,
                    refs: 1, unlinked: false, seq: 1, bytes: 0, msgs: Vec::new(),
                    recv_waiters: 0, notify: None,
                });
                (id, true)
            }
        }
    };
    if let Some(ask) = ask {
        let r = ask();
        if r != 0 { put(id, |_| {}, sched::wake_poll_key); return r as isize; }
    }
    let r = install_fd(pid, id, oflag);
    // Without a descriptor there is no new queue either.
    if r < 0 { put(id, |q| q.unlinked |= made, sched::wake_poll_key); }
    r
}

/// A descriptor for the queue `id`; the caller's reference goes to it, except on an error.
fn install_fd(pid: u32, id: SlotId, oflag: u32) -> isize {
    // An O_PATH descriptor names the queue only: neither reads nor writes.
    let access = if oflag & O_PATH != 0 { O_PATH } else { oflag & O_ACCMODE };
    let stored = (oflag & (O_NONBLOCK | O_CLOEXEC)) | access;
    let mut tbls = TblSlot::new();
    let fd = match get_or_create(pid, &mut tbls).ok_or(-23).and_then(|t| match t.alloc_opened() { Some(f) => Ok((t, f)), None => Err(t.no_fd) }) {
        Ok((tbl, fd)) => {
            tbl.fds.set(fd, FdEntry { kind: VnodeKind::Mq { slot: id }, flags: stored, in_use: true, ofd: ofd::alloc() });
            fd
        }
        Err(e) => return e as isize, // EMFILE, ENOMEM
    };
    fd as isize
}

/// Open the queue `name` of `ns` by its path (read it for QSIZE).
pub fn open_path(pid: u32, ns: u64, name: &[u8], oflag: u32, mode: u32, ask: Option<&mut dyn FnMut() -> i32>) -> isize {
    if oflag & O_DIRECTORY != 0 { return -20; }
    let name = match clean_name(name) { Ok(n) => n, Err(-22) => return -21, Err(e) => return e };
    // Kernel exec open: never a program, and nothing goes into the process's table.
    if exec_regular_only() { return if find(&MQS.lock(), ns, name).is_some() { -13 } else { -2 }; }
    open_named(ns, pid, name, if oflag & O_PATH != 0 { oflag & !(O_CREAT | O_EXCL) } else { oflag }, mode, None, true, ask)
}

/// One more reference. False: the queue is gone.
pub fn ref_inc(id: SlotId) -> bool { live(&mut MQS.lock(), id).map(|q| q.refs += 1).is_some() }

/// An mqd closed: drop the reference, the notification it registered, and the
/// queue itself once unlinked and unreferenced.
pub fn ref_dec(id: SlotId, pid: u32) {
    let (tg, me) = (sched::tgid_of(pid), sched::ProcRef::current());
    // Closed by the kernel for `tg` rather than by itself: the number has to do.
    let own = |p: sched::ProcRef| p.tgid() == tg && me.map_or(true, |m| m.tgid() != tg || m.same_process(&p));
    put(id, |q| if matches!(q.notify, Some((p, _, _)) if own(p)) { q.notify = None; }, sched::wake_poll_key);
}

/// mq_unlink: by the name in `pid`'s own namespace.
pub fn unlink(pid: u32, name: &[u8]) -> isize { unlink_in(ipc_key(pid), pid, name) }

pub fn unlink_in(ns: u64, pid: u32, name: &[u8]) -> isize {
    let name = match clean_name(name) { Ok(n) => n, Err(e) => return e };
    let (cred, dir) = (crate::cred_of(pid), dir_meta(ns));
    let mut mqs = MQS.lock();
    let Some(e) = find(&mqs, ns, name).and_then(|s| mqs.get_mut(s)) else { return -2 };
    let gone = match e {
        Some(q) => {
            if xattr::sticky_denies_c(&dir, &q.meta(), &cred) { return -1; } q.unlinked = true; if q.refs == 0 { e.take() } else { None } }
        None => None,
    };
    drop(mqs);
    if let Some(q) = gone { sched::wake_poll_key(key(q.id)); }
    0
}

/// The queue's `mq_msgsize` (None when the slot is gone): lets mq_send refuse
/// an oversized message with EMSGSIZE before copying it into the kernel.
pub fn msgsize_of(id: SlotId) -> Option<i64> { live(&mut MQS.lock(), id).map(|q| q.msgsize) }

/// Queue a message, whose bytes are taken from `data`. EAGAIN = full (the caller blocks or fails).
pub fn try_send(id: SlotId, fdflags: u32, data: &mut Vec<u8>, prio: u32) -> Result<(), isize> {
    if !matches!(fdflags & O_ACCMODE, 1 | 2) { return Err(-9); }
    if prio >= 32768 { return Err(-22); }
    let sig = {
        let mut mqs = MQS.lock();
        let Some(q) = live(&mut mqs, id) else { return Err(-9) };
        if data.len() as i64 > q.msgsize { return Err(-90); } // EMSGSIZE
        if q.msgs.len() as i64 >= q.maxmsg { return Err(-11); }
        let at = q.msgs.iter().position(|m| m.prio < prio).unwrap_or(q.msgs.len());
        let was_empty = q.msgs.is_empty();
        if q.msgs.try_reserve(1).is_err() { return Err(-12); }
        q.bytes += data.len() as u64;
        q.msgs.insert(at, Msg { prio, data: core::mem::take(data) });
        q.seq += 1;
        // Notify only an empty queue with nobody blocked in mq_receive;
        // the registration is one-shot.
        if was_empty && q.recv_waiters == 0 { q.notify.take() } else { None }
    };
    sched::wake_poll_key(key(id));
    if let Some((to, signo, val)) = sig {
        if signo != 0 {
            let info = sched::SigInfo {
                si_code: SI_MESGQ, si_pid: sched::current_tgid() as i32, si_uid: sched::current_uid(),
                si_status: 0, si_addr: 0, si_value: val,
            };
            let _ = to.signal(signo, info);
        }
    }
    Ok(())
}

/// Dequeue the best message. EAGAIN = empty, EMSGSIZE = `cap` too small.
pub fn try_recv(id: SlotId, fdflags: u32, cap: usize) -> Result<(Vec<u8>, u32), isize> {
    if !matches!(fdflags & O_ACCMODE, 0 | 2) { return Err(-9); }
    let r = {
        let mut mqs = MQS.lock();
        let Some(q) = live(&mut mqs, id) else { return Err(-9) };
        if (cap as i64) < q.msgsize { return Err(-90); }
        if q.msgs.is_empty() { return Err(-11); }
        let m = q.msgs.remove(0);
        q.bytes -= m.data.len() as u64;
        q.seq += 1;
        (m.data, m.prio)
    };
    sched::wake_poll_key(key(id));
    Ok(r)
}

/// (mq_maxmsg, mq_msgsize, mq_curmsgs)
pub fn attr(id: SlotId) -> (i64, i64, i64) {
    live(&mut MQS.lock(), id).map_or((0, 0, 0), |q| (q.maxmsg, q.msgsize, q.msgs.len() as i64))
}

/// mq_notify: `Some((signo, value))` registers, `None` removes.
pub fn notify(id: SlotId, reg: Option<(u32, u64)>) -> isize {
    let Some(me) = sched::ProcRef::current() else { return -3 };
    let mut mqs = MQS.lock();
    let Some(q) = live(&mut mqs, id) else { return -9 };
    match reg {
        Some((s, v)) => {
            if q.notify.is_some() { return -16; } // EBUSY
            q.notify = Some((me, s, v));
        }
        None => { if matches!(q.notify, Some((p, _, _)) if p.same_process(&me)) { q.notify = None; } }
    }
    0
}

/// Readiness for poll/epoll: (POLLIN?, POLLOUT?, edge seq). A queue that is gone is ready: nobody waits for it.
pub fn readiness(id: SlotId) -> (bool, bool, u64) {
    live(&mut MQS.lock(), id).map_or((true, true, 0), |q| (!q.msgs.is_empty(), (q.msgs.len() as i64) < q.maxmsg, q.seq))
}

/// The text a read of the queue file returns.
pub fn qsize_text(id: SlotId) -> Vec<u8> {
    let (bytes, nt, sg, np) = match live(&mut MQS.lock(), id) {
        Some(q) => match q.notify {
            Some((p, s, _)) => (q.bytes, 1u32, s, p.tgid()),
            None => (q.bytes, 0, 0, 0),
        },
        _ => (0, 0, 0, 0),
    };
    let s = alloc::format!("QSIZE:{:<10} NOTIFY:{:<5} SIGNO:{:<5} NOTIFY_PID:{:<6}\n", bytes, nt, sg, np);
    s.into_bytes()
}

/// Which queue: by its namespace and name ([`path_name`]), or behind a descriptor.
#[derive(Clone, Copy)]
pub enum Which<'a> { Name(u64, &'a [u8]), Id(SlotId) }

/// Run `f` on the queue; None: there is none.
fn with<T>(w: Which, f: impl FnOnce(&mut Mq) -> T) -> Option<T> {
    match w {
        Which::Id(id) => live(&mut MQS.lock(), id).map(f),
        Which::Name(ns, name) => {
            let mut mqs = MQS.lock();
            let s = find(&mqs, ns, name)?;
            mqs[s].as_mut().map(f)
        }
    }
}

/// (mode, uid, gid, inode, size) for stat.
pub fn stat(w: Which) -> Option<(u32, u32, u32, u64, u64)> {
    with(w, |q| (0o100000 | q.mode, q.uid, q.gid, 0x5000_0000 + q.id.index() as u64, q.bytes))
}

/// access(2) with the caller's credentials `cred`.
pub fn access(w: Which, cred: &xattr::Cred, amode: u32) -> ipc::Message {
    match with(w, |q| xattr::may_access(&q.meta(), cred, None, amode as u8 & 7)) {
        None => err_reply(-2),
        Some(false) if amode & 7 != 0 => err_reply(-13),
        _ => ok_reply(),
    }
}

pub fn chmod(pid: u32, w: Which, mode: u32) -> ipc::Message {
    let cred = crate::cred_of(pid);
    with(w, |q| {
        if cred.euid != q.uid && !cred.cap_inode(xattr::CAP_FOWNER, q.uid, q.gid) { return err_reply(-1); }
        q.mode = xattr::chmod_filter_mode_c(&cred, &q.meta(), mode) & 0o7777;
        ok_reply()
    }).unwrap_or_else(|| err_reply(-2))
}

/// `u32::MAX` leaves the owner or the group as it is.
pub fn chown(pid: u32, w: Which, uid: u32, gid: u32) -> ipc::Message {
    let cred = crate::cred_of(pid);
    with(w, |q| {
        if !cred.cap_inode(xattr::CAP_CHOWN, q.uid, q.gid) {
            let own = cred.euid == q.uid && (uid == u32::MAX || uid == q.uid);
            if !own || (gid != u32::MAX && gid != q.gid && !cred.in_group(gid)) { return err_reply(-1); }
        }
        if uid != u32::MAX { q.uid = uid; }
        if gid != u32::MAX { q.gid = gid; }
        ok_reply()
    }).unwrap_or_else(|| err_reply(-2))
}

/// Names of the queues of `ns`, with their inodes.
pub fn list(ns: u64) -> Vec<(Vec<u8>, u64)> {
    let mqs = MQS.lock();
    let mut v: Vec<(Vec<u8>, u64)> = Vec::new();
    for (i, q) in mqs.iter().enumerate() {
        if let Some(q) = q {
            if !q.unlinked && q.ns == ns { v.push((q.name.clone(), 0x5000_0000 + i as u64)); }
        }
    }
    v.sort();
    v
}

/// The namespace and name of the queue with the backing path `path` (None if that is not below a queue directory).
pub fn path_name(path: &[u8]) -> Option<(u64, &[u8])> { split(path).filter(|s| !s.3.is_empty()).map(|s| (s.1, s.3)) }

/// mq_setattr: the only mutable attribute is O_NONBLOCK, of the open queue: every descriptor of it (dup, fork) sees it.
pub fn set_nonblock(pid: u32, fd: usize, on: bool) {
    let pid = sched::tgid_of(pid);
    let mut tbls = TblSlot::new();
    let Some(tbl) = find_tbl(pid, &mut tbls) else { return };
    if !tbl.fds.used(fd) || !matches!(tbl.fds[fd].kind, VnodeKind::Mq { .. }) { return; }
    let f = tbl.fds[fd].flags;
    let f = if on { f | O_NONBLOCK } else { f & !O_NONBLOCK };
    tbl.fds[fd].flags = f;
    let id = tbl.fds[fd].ofd;
    ofd::set_status(id, f & crate::SETFL_MASK);
    drop(tbls);
    crate::status_everywhere(id);
}
