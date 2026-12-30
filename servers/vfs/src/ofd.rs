//! Open file descriptions: the identity epoll keys its registrations by.
//!
//! On Linux every `open()`/`pipe()`/`socket()`... creates an *open file
//! description*. `dup`, `fork` and SCM_RIGHTS make more fds naming the same
//! description, and the description dies with its LAST reference, wherever
//! that reference lives. An epoll item is keyed by (description, fd number)
//! and is removed only when the description dies (`eventpoll_release`), so a
//! registered fd that is closed while a forked child (or a dup, or an
//! in-flight SCM_RIGHTS copy) still holds the description keeps reporting.
//!
//! This kernel's fd tables (the VFS's per-process tables, and the net
//! server's socket tables behind their socket entries) store each object's own refcounts (pipe ends, eventfd
//! slots, socket ends...), but had no per-description identity. This module
//! is that identity, shared by both tables: an id handed out when an fd is
//! created from nothing, copied with every fd copy (`get`), and dropped with
//! every fd retirement (`put`). The last `put` of an id that epoll registered
//! (`mark_watched`) calls the release hook the kernel installs, which removes
//! every epoll interest on it.
//!
//! Ids carry a generation in the high 12 bits so a reused slot does not match
//! a stale id. What is kept by an id elsewhere goes when the description does: with the release hook, or for sockets in the
//! net server's `ofd_gone`. Id 0 means "no description" (the table was full): such an fd
//! behaves as before this module, keyed by number.
//!
//! Leaf lock: taken under FD_TABLES / SOCK_TABLES, never held while taking
//! another lock. The release hook runs after it is dropped.

//!
//! Position lock (Linux `f_pos_lock`): [`PosLock`], one per slot, held over every call that uses the file position of
//! a description more than one task can reach (`crate::fd_pos_lock`). It lives outside the table, in chunks that are
//! never freed, so it can be held across a sleep; a holder or waiter pins the slot against reuse.

use spin::Mutex;
use core::sync::atomic::{AtomicBool, AtomicPtr, AtomicU32, AtomicU64, Ordering::{AcqRel, Acquire, Relaxed, Release}};
use alloc::{boxed::Box, vec::Vec};
use fscore::serve::Pin;

/// Slots. A full COSMIC session holds a few thousand fds in total; the
/// table only has to cover the live ones. It grows on demand (`BLOCK` slots
/// at a time) up to this ceiling: lane fdmax lifted the per-process fd limit
/// to RLIMIT_NOFILE, and a fixed 16384 would have handed id 0 (no
/// description) to every fd past it.
///
/// An id is `gen << IDX_BITS | idx`: 20 bits of slot (1 Mi descriptions) and
/// 12 bits of generation, so a reused slot only matches a stale id after 4096
/// reuses of that one slot.
pub const MAX_OFDS: usize = 1 << IDX_BITS;
const IDX_BITS: u32 = 20;
const IDX_MASK: u32 = (1 << IDX_BITS) - 1;
const GEN_MASK: u16 = (1 << (32 - IDX_BITS)) - 1;
/// Slots per block. A block belongs to one shard for good: block `b` to shard `b % SHARDS`, so the shard of an id follows from
/// the id, and slots (and position locks) of different shards share no cache line.
const BLOCK: usize = 256;
/// Every shard has a lock of its own. An open takes a slot from the shard of its CPU, so opens and closes of
/// tasks on different CPUs do not meet.
const SHARDS: usize = 8;
const SHARD_BLOCKS: usize = MAX_OFDS / BLOCK / SHARDS;

/// `pos` is the description's own offset for the objects whose offset lives
/// in neither the object nor its server: a directory's getdents cursor, the position of a
/// static RamFS file, a block device, /dev/mem and the framebuffer (see the VFS's `desc_pos`). A tmpfs
/// file has its own description table (`tmpofd`), a mounted file's offset
/// lives in its filesystem server, keyed per open.
/// `dev`: of a device, the node it was opened through; `name`: that node's path where the kind of the device does not tell it
/// (a node made by mknod; boxed twice to keep the slot small). `pin`: of a FIFO, its file system, which has no open file of it.
struct Slot { refs: u32, gen: u16, watched: bool, mfl: u8, pos: u64, mnt: u32, mns: u16, dev: DevAt, name: Option<Box<Box<[u8]>>>, /** [`alloc_file`] */ wport: u32, pin: Option<Pin> }

const FREE: Slot = Slot { refs: 0, gen: 0, watched: false, mfl: 0, pos: 0, mnt: 0, mns: 0, dev: DevAt::NONE, name: None, wport: 0, pin: None };

/// The inode `ino` (generation `gen`) of the mount served at `port`. `ino` 0: none.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct DevAt { pub port: u32, pub gen: u32, pub ino: u64 }
impl DevAt { pub const NONE: DevAt = DevAt { port: 0, gen: 0, ino: 0 }; }

/// One shard. Aligned, so that two shards share no cache line.
#[repr(align(128))]
struct Shard(Mutex<Table>);

struct Table {
    /// The first `n` are there. Blocks are never freed or moved.
    b:       [Option<Box<[Slot]>>; SHARD_BLOCKS],
    n:       usize,
    /// Next-fit cursor, so allocation does not rescan the busy low slots.
    cursor:  usize,
    /// Slots in use, the reserved slot 0 of shard 0 included.
    live:    usize,
}
impl Table {
    /// Slot `l` of this shard (see [`local`]).
    #[inline]
    fn at(&mut self, l: usize) -> Option<&mut Slot> { self.b.get_mut(l / BLOCK)?.as_mut()?.get_mut(l % BLOCK) }
}

static OFDS: [Shard; SHARDS] =
    [const { Shard(Mutex::new(Table { b: [const { None }; SHARD_BLOCKS], n: 0, cursor: 0, live: 0 })) }; SHARDS];

/// `(shard, slot in it)` of table index `i`, and back.
#[inline]
const fn local(i: usize) -> (usize, usize) {
    let b = i / BLOCK;
    (b % SHARDS, b / SHARDS * BLOCK + i % BLOCK)
}
#[inline]
const fn global(sh: usize, l: usize) -> usize { (l / BLOCK * SHARDS + sh) * BLOCK + l % BLOCK }
const _: () = {
    let mut i = 0;
    while i < MAX_OFDS {
        let (sh, l) = local(i);
        assert!(sh < SHARDS && l < SHARD_BLOCKS * BLOCK && global(sh, l) == i);
        i += BLOCK / 2 + 1;
    }
};

/// `f` on the slot of the live description `id`, under its shard's lock. None: no such description.
#[inline]
fn with_slot<R>(id: u32, f: impl FnOnce(&mut Slot) -> R) -> Option<R> {
    let (i, g) = split(id)?;
    let (sh, l) = local(i);
    let mut t = OFDS[sh].0.lock();
    t.at(l).filter(|e| e.gen == g && e.refs != 0).map(f)
}

pub struct PosLock {
    m: sched::ksync::KRawMutex,
    /// Copy of `Slot::refs`, readable without the table lock.
    refs: AtomicU32,
    /// Running calls with a reference (`FileRef`): the slot is not handed out again before they are gone.
    pins: AtomicU32,
    /// What fcntl(F_SETFL) set last ([`set_status`]); 0: nothing since the description was made.
    status: AtomicU32,
}

/// Locks per chunk: one page, the largest size the allocator has without needing several free pages in a row.
const POS_CHUNK: usize = 4096 / core::mem::size_of::<PosLock>();
static POS: [AtomicPtr<PosLock>; MAX_OFDS / POS_CHUNK + 1] =
    [const { AtomicPtr::new(core::ptr::null_mut()) }; MAX_OFDS / POS_CHUNK + 1];

#[inline]
fn pos_of(i: usize) -> Option<&'static PosLock> {
    let p = POS.get(i / POS_CHUNK)?.load(Acquire);
    if p.is_null() { None } else { Some(unsafe { &*p.add(i % POS_CHUNK) }) }
}

/// Make the locks of the slots `r` exist. False: no memory. No lock needed: of two callers for one chunk, one gives its own back.
fn pos_ensure(r: core::ops::Range<usize>) -> bool {
    for c in POS[r.start / POS_CHUNK..r.end.div_ceil(POS_CHUNK)].iter() {
        if !c.load(Relaxed).is_null() { continue; }
        let mut v: Vec<PosLock> = Vec::new();
        if v.try_reserve_exact(POS_CHUNK).is_err() { return false; }
        for _ in 0..POS_CHUNK {
            v.push(PosLock { m: sched::ksync::KRawMutex::new(), refs: AtomicU32::new(0), pins: AtomicU32::new(0), status: AtomicU32::new(0) });
        }
        let p = Box::into_raw(v.into_boxed_slice());
        if c.compare_exchange(core::ptr::null_mut(), p as *mut PosLock, AcqRel, Relaxed).is_err() {
            // SAFETY: `p` was made above and nobody else has seen it.
            drop(unsafe { Box::from_raw(p) });
        }
    }
    true
}

#[inline]
fn pos_refs(i: usize, n: u32) {
    if let Some(p) = pos_of(i) {
        if n == 0 { p.status.store(0, Relaxed); }
        p.refs.store(n, Release);
    }
}

const STATUS_SET: u32 = 1 << 31;

/// fcntl(F_SETFL) on a descriptor of `id` set the status flags `flags`. Every descriptor has a copy of them, which the
/// caller changes too; a descriptor that is in no table meanwhile (in a socket message) takes them from here ([`status`])
/// when it is received. The caller holds the lock of a table with a descriptor of `id`, so the description is alive.
pub fn set_status(id: u32, flags: u32) {
    if let Some(p) = split(id).and_then(|(i, _)| pos_of(i)) { p.status.store(flags | STATUS_SET, Release); }
}

/// The flags of the last [`set_status`] of `id`, if there was one. The caller has a reference.
pub fn status(id: u32) -> Option<u32> {
    let v = pos_of(split(id)?.0)?.status.load(Acquire);
    if v & STATUS_SET != 0 { Some(v & !STATUS_SET) } else { None }
}

/// Is `id` named by more than one descriptor or queued copy, or in use by a call that is still running (whose own
/// descriptor another thread may have closed meanwhile)? The Acquire makes the pin of such a call visible to who sees
/// the count after that close. Lock-free; the caller holds the fd table lock over a
/// descriptor of `id`, so the description is alive.
#[inline]
pub(crate) fn pos_shared(id: u32) -> bool {
    split(id).and_then(|(i, _)| pos_of(i)).map_or(false, |p| p.refs.load(Acquire) > 1 || p.pins.load(Relaxed) != 0)
}

/// The position lock of `id`. Who takes it keeps the slot meanwhile: with a pin or a descriptor of its own. Caller as
/// for [`pos_shared`], or with a pin.
#[inline]
pub(crate) fn pos_of_id(id: u32) -> Option<&'static PosLock> { pos_of(split(id)?.0) }

/// [`pos_of_id`] with the slot pinned, until [`pos_unpin`]. Caller as for [`pos_shared`].
#[inline]
pub(crate) fn pos_pin(id: u32) -> Option<&'static PosLock> {
    let p = pos_of(split(id)?.0)?;
    p.pins.fetch_add(1, Relaxed);
    Some(p)
}

pub(crate) fn pos_unpin(p: &'static PosLock) { p.pins.fetch_sub(1, Release); }

/// Holds a description's position lock (or nothing, when it was not needed).
pub struct PosGuard(Option<&'static PosLock>);
impl PosGuard { pub const NONE: PosGuard = PosGuard(None); }
impl Drop for PosGuard {
    #[inline]
    fn drop(&mut self) { if let Some(p) = self.0 { p.m.unlock(); } }
}

/// Take the lock [`pos_of_id`] returned. None: the caller was killed while waiting.
pub(crate) fn pos_lock(p: &'static PosLock) -> Option<PosGuard> {
    if !p.m.try_lock() && !p.m.lock_killable() { return None; }
    Some(PosGuard(Some(p)))
}

/// [`pos_lock`] without a wait. None: somebody has it.
pub(crate) fn pos_try_lock(p: &'static PosLock) -> Option<PosGuard> {
    if p.m.try_lock() { Some(PosGuard(Some(p))) } else { None }
}

static RELEASE_HOOK: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);

/// Install the function the last `put` of a watched description calls (the
/// kernel's epoll layer).
pub fn set_release_hook(f: fn(u32)) {
    RELEASE_HOOK.store(f as usize, core::sync::atomic::Ordering::Release);
}

#[inline]
fn split(id: u32) -> Option<(usize, u16)> {
    let idx = (id & IDX_MASK) as usize;
    if id == 0 || idx == 0 { None } else { Some((idx, (id >> IDX_BITS) as u16)) }
}

/// A new description with one reference, or 0 when the table is full.
pub fn alloc() -> u32 { alloc_with(0, 0, DevAt::NONE, None, 0) }

/// [`alloc`] for a device opened through the node `dev`, whose path is `name` if that is not the device's usual one. Without
/// memory for the name neither is recorded: a node is never reported under another one's name.
pub fn alloc_dev(dev: DevAt, name: Option<&[u8]>) -> u32 {
    let name = match name {
        None => None,
        Some(n) => {
            let mut v = Vec::new();
            if v.try_reserve_exact(n.len()).is_err() { return alloc(); }
            v.extend_from_slice(n);
            Some(Box::new(v.into_boxed_slice()))
        }
    };
    PORTS.fetch_or(1 << (dev.port % 64), Release);
    alloc_with(0, 0, dev, name, 0)
}

/// Ports (mod 64) of mounts through whose nodes a device was ever opened.
static PORTS: AtomicU64 = AtomicU64::new(0);

/// In the mount at `port`, `old` became `new` (and with `exchange` the other way round): descriptions of devices opened by such a
/// path, or by one below it, get the new one. `bare`: the inodes that were `old` and `new` where that is the name
/// the kind of the device tells, so that their descriptions have none (else 0). Locks one block of slots at a time.
/// The rename has happened, so there is nobody to tell that memory is short: such a description forgets its node (see
/// [`alloc_dev`]) rather than keep a name that is another file's now.
pub(crate) fn renamed(port: u32, bare: [u64; 2], old: &[u8], new: &[u8], exchange: bool) {
    if PORTS.load(Acquire) & 1 << (port % 64) == 0 { return; }
    // The new name in two parts.
    fn moved<'a>(p: &'a [u8], from: &[u8], to: &'a [u8]) -> Option<(&'a [u8], &'a [u8])> {
        p.strip_prefix(from).filter(|r| r.is_empty() || r[0] == b'/').map(|r| (to, r))
    }
    for s in &OFDS {
        for b in 0..SHARD_BLOCKS {
            // Names are allocated and freed without the lock: `spare` is a buffer for the slot `at`, `gone` what it replaced.
            let (mut at, mut spare) = (0usize, None::<Box<Box<[u8]>>>);
            loop {
                let mut gone = None;
                let (mut need, mut gen) = (0, 0);
                {
                    let mut t = s.0.lock();
                    let Some(slots) = t.b[b].as_mut() else { break };
                    while let Some(e) = slots.get_mut(at) {
                        if e.refs == 0 || e.dev.ino == 0 || e.dev.port != port { at += 1; continue; }
                        let to = match e.name.as_ref() {
                            None if bare[0] == e.dev.ino => Some((new, &b""[..])),
                            None if exchange && bare[1] == e.dev.ino => Some((old, &b""[..])),
                            None => None,
                            Some(n) => moved(n, old, new).or_else(|| if exchange { moved(n, new, old) } else { None }),
                        };
                        let Some((x, y)) = to else { at += 1; continue };
                        (need, gen) = (x.len() + y.len(), e.gen);
                        let Some(mut v) = spare.take_if(|v| v.len() == need) else { break };
                        v[..x.len()].copy_from_slice(x);
                        v[x.len()..].copy_from_slice(y);
                        need = 0;
                        gone = e.name.replace(v);
                        at += 1;
                        break;
                    }
                    if need == 0 && gone.is_none() && at >= slots.len() { break; }
                }
                drop(gone.take());
                if need == 0 { continue; }
                let mut v = Vec::new();
                if v.try_reserve_exact(need).is_ok() {
                    v.resize(need, 0);
                    spare = Some(Box::new(v.into_boxed_slice()));
                } else {
                    let mut t = s.0.lock();
                    if let Some(e) = t.b[b].as_mut().and_then(|x| x.get_mut(at)).filter(|e| e.refs != 0 && e.gen == gen) {
                        e.dev = DevAt::NONE;
                        gone = e.name.take();
                        at += 1;
                    } // else another description has the slot now: look at it again
                    drop(t);
                    drop(gone);
                }
            }
        }
    }
}

/// The node a device's description was opened through.
pub fn dev_of(id: u32) -> Option<DevAt> { with_slot(id, |e| e.dev).filter(|d| d.ino != 0) }

/// The first bytes of the name given to [`alloc_dev`], and its whole length. 0: none was given.
pub fn name_of(id: u32, out: &mut [u8]) -> usize {
    with_slot(id, |e| e.name.as_ref().map_or(0, |n| { let k = n.len().min(out.len()); out[..k].copy_from_slice(&n[..k]); n.len() })).unwrap_or(0)
}

/// The `wport` of a file no mount port serves and that is not in the built-in tmpfs.
pub const WPORT_VFS: u32 = u32::MAX;
/// The `wport` of slot `i` of the built-in tmpfs is this `| i`. No port and no slot is that high.
pub const WPORT_POOL: u32 = 1 << 31;

/// [`alloc`] for an opened file. `wport`: 0, or for a file that is open for writing the port of its mount: remounting that one
/// mount read-only asks for them.
pub fn alloc_file(wport: u32) -> u32 { alloc_with(0, 0, DevAt::NONE, None, wport) }

/// [`alloc_file`] and [`set_mnt`] of `m`, for a descriptor that gets its number afterwards.
pub fn alloc_rec(m: Option<crate::MntRec>, wport: u32) -> u32 {
    let id = alloc_file(wport);
    if let Some((ns, mnt, mfl)) = m { set_mnt(id, ns, mnt, mfl); }
    id
}

/// [`alloc_file`] and [`set_mnt`] of an ns-0 mount `(mnt, mfl)` in one lock round.
pub fn alloc_mnt(mnt: u32, mfl: u8, wport: u32) -> u32 {
    let id = alloc_with(mnt, mfl, DevAt::NONE, None, wport);
    if id != 0 { crate::mnt::ns0::mnt_ref_at(mnt, mfl); }
    id
}

fn alloc_with(mnt: u32, mfl: u8, dev: DevAt, mut name: Option<Box<Box<[u8]>>>, wport: u32) -> u32 {
    let home = unsafe { sched::cpu_id() } % SHARDS;
    // The other shards only when this one is at its limit or cannot grow.
    for k in 0..SHARDS {
        if let Some(id) = alloc_in((home + k) % SHARDS, mnt, mfl, dev, &mut name, wport) { return id; }
    }
    static REPORTED: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);
    if !REPORTED.swap(true, core::sync::atomic::Ordering::Relaxed) {
        crate::report_pool_full("open-file-description", MAX_OFDS);
    }
    0
}

/// A slot of shard `sh`. None: all are busy and there is no more memory, or the shard is at its limit.
fn alloc_in(sh: usize, mnt: u32, mfl: u8, dev: DevAt, name: &mut Option<Box<Box<[u8]>>>, wport: u32) -> Option<u32> {
    loop {
        let have = {
            let mut t = OFDS[sh].0.lock();
            let n = t.n * BLOCK;
            if t.live < n {
                let mut l = if t.cursor < n { t.cursor } else { 0 };
                for _ in 0..n {
                    let next = if l + 1 >= n { 0 } else { l + 1 };
                    let i = global(sh, l);
                    if let Some(e) = t.at(l).filter(|e| e.refs == 0 && pos_of(i).map_or(true, |p| p.pins.load(Acquire) == 0)) {
                        *e = Slot { refs: 1, gen: e.gen, watched: false, pos: 0, mnt, mns: if mnt != 0 { u16::MAX } else { 0 }, mfl, dev, name: name.take(), wport, pin: None };
                        let id = (e.gen as u32) << IDX_BITS | i as u32;
                        pos_refs(i, 1);
                        t.cursor = next;
                        t.live += 1;
                        return Some(id);
                    }
                    l = next;
                }
            }
            t.n
        };
        // Every slot busy: one more block, made with no lock held.
        if have >= SHARD_BLOCKS { return None; }
        let first = global(sh, have * BLOCK);
        let mut v: Vec<Slot> = Vec::new();
        if v.try_reserve_exact(BLOCK).is_err() || !pos_ensure(first..first + BLOCK) { return None; }
        v.resize_with(BLOCK, || FREE);
        // Index 0 is id 0 ("none") and is never handed out: it stays busy.
        if first == 0 { v[0].refs = u32::MAX; }
        let new = v.into_boxed_slice();
        let mut t = OFDS[sh].0.lock();
        // Another task may have added this block meanwhile: then `new` is freed (after the lock) and its slots are used.
        if t.n == have {
            t.b[have] = Some(new);
            t.n = have + 1;
            if first == 0 { t.live += 1; }
            t.cursor = have * BLOCK;
        } else { drop(t); }
    }
}

/// One more fd (or in-flight copy) names `id`.
pub fn get(id: u32) {
    with_slot(id, |e| { e.refs += 1; pos_refs((id & IDX_MASK) as usize, e.refs); });
}

/// One fd naming `id` is gone. The caller must not hold FD_TABLES,
/// SOCK_TABLES or any epoll lock: the last put of a watched description runs
/// the release hook.
pub fn put(id: u32) {
    let (_, watched) = put_deferred(id);
    if watched { release(id); }
}

/// The reference count half of `put`, safe under any lock (this module's own
/// is a leaf): `(last, watched)`. `last`: that was the description's final
/// reference — the object behind a description with no refcount of its own
/// (an inet socket's smoltcp handles) is torn down exactly then, and id 0 (no
/// description, so never shared) is always the last. `watched`: the caller
/// must call `release(id)` once it holds none of the locks `put` names.
pub fn put_deferred(id: u32) -> (bool, bool) {
    let Some((i, g)) = split(id) else { return (true, false) };
    let (sh, l) = local(i);
    let mut t = OFDS[sh].0.lock();
    // A stale id was already released by whoever dropped it to zero.
    let Some(e) = t.at(l) else { return (false, false) };
    if e.gen != g || e.refs == 0 { return (false, false); }
    e.refs -= 1;
    pos_refs(i, e.refs);
    if e.refs != 0 { return (false, false); }
    e.gen = e.gen.wrapping_add(1) & GEN_MASK;
    let w = core::mem::replace(&mut e.watched, false);
    let m = if e.mns == u16::MAX && e.mnt != 0 { Some(e.mnt) } else { None };
    e.mnt = 0; e.mns = 0;
    let name = e.name.take();
    let pin = e.pin.take();
    t.live -= 1;
    drop(t);
    drop(name);
    let unref = || if let Some(m) = m { crate::mnt::ns0::mnt_unref(m); };
    // The file system and the mount count it no longer, both at once.
    match pin { Some(p) => crate::waitpin::counted(|| { drop(p); unref(); }), None => unref() }
    (true, w)
}

/// Run the release hook for `id`, whose last reference `put_deferred` dropped
/// with `watched` set.
pub fn release(id: u32) {
    crate::ofd_locks_dropped(id);
    crate::inotify::released(id);
    crate::block::excl_closed(id);
    crate::block::window_closed(id);
    let f = RELEASE_HOOK.load(core::sync::atomic::Ordering::Acquire);
    if f != 0 {
        let f: fn(u32) = unsafe { core::mem::transmute(f) };
        f(id);
    }
}

/// More than one fd (or in-flight copy) names `id`: a change to the object's
/// state must reach the other holders' copies of it.
pub fn shared(id: u32) -> bool {
    with_slot(id, |e| e.refs > 1).unwrap_or(false)
}

/// How many fds and in-flight copies name `id`; 0 for id 0 or a dead id.
pub fn refs(id: u32) -> u32 {
    with_slot(id, |e| e.refs as u32).unwrap_or(0)
}

/// The description's offset (see `Slot::pos`); None for id 0 or a dead id.
pub fn pos(id: u32) -> Option<u64> {
    with_slot(id, |e| e.pos)
}

/// Set the description's offset. No-op for id 0 or a dead id.
pub fn set_pos(id: u32, pos: u64) {
    with_slot(id, |e| e.pos = pos);
}

/// True while some fd or in-flight copy still names `id`.
pub fn live(id: u32) -> bool {
    with_slot(id, |_| ()).is_some()
}

/// Epoll registered `id`, or it got a file lock: its last `put` must call the release hook. Returns
/// `live(id)` as of the marking (see the kernel's epoll_ctl for the race this
/// closes).
pub fn mark_watched(id: u32) -> bool {
    with_slot(id, |e| e.watched = true).is_some()
}

/// (live descriptions, capacity) for the Ctrl-T census. IRQ context: try_lock.
pub fn census() -> Option<(usize, usize)> {
    // (Slot 0 of shard 0 counts as in use there.)
    OFDS.iter().try_fold((0, 0), |a, s| s.0.try_lock().map(|t| (a.0 + t.live, a.1 + t.n * BLOCK))).map(|(l, n)| (l.saturating_sub(1), n))
}
/// Live descriptions (/proc/sys/fs/file-nr). Task context.
pub fn live_count() -> usize { OFDS.iter().map(|s| s.0.lock().live).sum::<usize>().saturating_sub(1) }

/// Record the mount (namespace, id) an fd was opened through, so
/// fchmod/fchown/futimens can refuse on a read-only mount.
pub fn set_mnt(id: u32, ns: u16, mnt: u32, mfl: u8) {
    let old = with_slot(id, |e| {
        let old = if e.mnt != 0 && e.mns == u16::MAX { Some(e.mnt) } else { None };
        e.mnt = mnt; e.mns = ns; e.mfl = mfl;
        // Under the slot's lock: whoever looked at the slot before this had set the flag before.
        if ns != u16::MAX && SCANNING.load(Relaxed) { note_scanned(mnt); }
        old
    });
    let Some(old) = old else { return };
    // An ns-0 mount lives as long as a description opened under it.
    if ns == u16::MAX { crate::mnt::ns0::mnt_ref_at(mnt, mfl); }
    if let Some(o) = old { crate::mnt::ns0::mnt_unref(o); }
}

/// The description, which is the caller's alone, keeps the file system of its FIFO in use from now on.
pub fn set_pin(id: u32, pin: Pin) { let _old = with_slot(id, |e| e.pin.replace(pin)); }
/// Another pin of the file system that the description `id` keeps in use.
pub fn pin_of(id: u32) -> Option<Pin> { with_slot(id, |e| e.pin.clone()).flatten() }

/// The (namespace, mount id) set by `set_mnt`, if any.
pub fn mnt_of(id: u32) -> Option<(u16, u32)> {
    with_slot(id, |e| (e.mns, e.mnt)).filter(|m| m.1 != 0)
}

/// All that `set_mnt` recorded.
pub fn mnt_rec(id: u32) -> Option<crate::MntRec> {
    with_slot(id, |e| (e.mns, e.mnt, e.mfl)).filter(|m| m.1 != 0)
}

/// The mounts of namespaces that open files belong to. They are collected a block of slots at a time, so that opens and closes
/// go on meanwhile; the mounts that `set_mnt` records while this exists are noted beside, so that one which passes from a
/// description not looked at yet to one behind is not missed. One at a time.
pub struct MountsUsed { ids: Vec<u32> }
static SCANNING: AtomicBool = AtomicBool::new(false);
struct Noted { n: usize, over: bool, ids: [u32; 64] }
/// Taken under a shard's lock, never the other way round.
static NOTED: Mutex<Noted> = Mutex::new(Noted { n: 0, over: false, ids: [0; 64] });

#[cold]
fn note_scanned(mnt: u32) {
    let mut t = NOTED.lock();
    // The end is made under this lock: the next one begins with an empty list.
    if !SCANNING.load(Relaxed) { return; }
    let n = t.n;
    if t.ids[..n].contains(&mnt) { return; }
    if n == t.ids.len() { t.over = true; return; }
    t.ids[n] = mnt;
    t.n = n + 1;
}

impl MountsUsed {
    /// None: no memory, or somebody else is at it.
    pub fn find() -> Option<Self> {
        if SCANNING.swap(true, AcqRel) { return None; }
        let mut u = MountsUsed { ids: Vec::new() }; // its drop ends the noting
        let v = &mut u.ids;
        for sh in OFDS.iter() {
            for k in 0..SHARD_BLOCKS {
                let (mut got, mut n) = ([0u32; BLOCK], 0);
                {
                    let t = sh.0.lock();
                    let Some(b) = &t.b[k] else { break };
                    for e in b.iter().filter(|e| e.refs != 0 && e.mnt != 0 && e.mns != u16::MAX) {
                        if n == 0 || got[n - 1] != e.mnt { got[n] = e.mnt; n += 1; }
                    }
                }
                if v.capacity() - v.len() < n {
                    v.sort_unstable();
                    v.dedup();
                    if v.try_reserve(n.max(v.len())).is_err() { return None; }
                }
                v.extend_from_slice(&got[..n]);
            }
        }
        v.sort_unstable();
        v.dedup();
        Some(u)
    }
    /// `f` with the question whether an open file belongs to a mount. For mounts that are gone, and `f` holds the lock of the
    /// list they are in: a file opened below one before it went is found or noted by then.
    pub fn with<R>(&self, f: impl FnOnce(&dyn Fn(u32) -> bool) -> R) -> R {
        let (over, n, ids) = { let t = NOTED.lock(); (t.over, t.n, t.ids) };
        f(&|m| over || ids[..n].contains(&m) || self.ids.binary_search(&m).is_ok())
    }
}
impl Drop for MountsUsed {
    fn drop(&mut self) {
        let mut t = NOTED.lock();
        SCANNING.store(false, Release);
        t.n = 0;
        t.over = false;
    }
}

/// Is a description opened through mount `mnt` of namespace `ns` still open? (umount asks; ns-0 mounts count theirs in
/// `mnt::ns0`.)
pub fn opened_through(ns: u16, mnt: u32) -> bool { any_open(|e| e.mnt == mnt && e.mns == ns) }

/// Is a description opened through a mount of a mount namespace (not ns-0) whose id `is` one of these still open?
pub(crate) fn opened_in_ns(is: impl Fn(u32) -> bool) -> bool { any_open(|e| e.mnt != 0 && e.mns != 0 && e.mns != u16::MAX && is(e.mnt)) }

/// Is a file open for writing that was opened through mount `mnt` of namespace `ns` (u16::MAX: a bind or alias mount of ns-0)?
pub fn writer_through(ns: u16, mnt: u32) -> bool { any_open(|e| e.wport != 0 && e.mnt == mnt && e.mns == ns) }

/// The same for the mount of ns-0 that the file system on `port` was mounted at: a file opened through it records no mount.
pub fn writer_on_first(port: u32) -> bool {
    any_open(|e| e.wport == port && (e.mnt == 0 || (e.mns == u16::MAX && !crate::mnt::ns0::is_gen(e.mnt) && e.mnt != crate::MNT_GONE.1)))
}

/// The same for a file of the file system on `port` that was opened through the bind or alias mount `mnt` of ns-0 below it.
pub fn writer_on(port: u32, mnt: u32) -> bool { any_open(|e| e.wport == port && e.mns == u16::MAX && e.mnt == mnt) }

/// Is a file of the built-in tmpfs open for writing whose slot `is` one of these?
pub(crate) fn pool_writer(is: impl Fn(usize) -> bool) -> bool {
    any_open(|e| e.wport & WPORT_POOL != 0 && e.wport != WPORT_VFS && is((e.wport & !WPORT_POOL) as usize))
}

/// Does `f` hold for an open description? The table can hold a million slots, so one block of slots is locked at a time.
fn any_open(f: impl Fn(&Slot) -> bool) -> bool {
    OFDS.iter().any(|s| (0..SHARD_BLOCKS).any(|b| s.0.lock().b[b].as_ref().map_or(false, |v| v.iter().any(|e| e.refs != 0 && f(e)))))
}

/// The mount flags recorded by `set_mnt` at open time.
pub fn mnt_flags_of(id: u32) -> Option<u8> {
    with_slot(id, |e| (e.mnt, e.mfl)).filter(|m| m.0 != 0).map(|m| m.1)
}
