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
//! a stale id. Id 0 means "no description" (the table was full): such an fd
//! behaves as before this module, keyed by number.
//!
//! Leaf lock: taken under FD_TABLES / SOCK_TABLES, never held while taking
//! another lock. The release hook runs after it is dropped.

//!
//! Position lock (Linux `f_pos_lock`): [`PosLock`], one per slot, held over every call that uses the file position of
//! a description more than one task can reach (`crate::fd_pos_lock`). It lives outside the table, in chunks that are
//! never freed, so it can be held across a sleep; a holder or waiter pins the slot against reuse.

use spin::Mutex;
use core::sync::atomic::{AtomicPtr, AtomicU32, Ordering::{Acquire, Relaxed, Release}};

/// Slots. A full COSMIC session holds a few thousand fds in total; the
/// table only has to cover the live ones. It grows on demand (OFD_GROW slots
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
const OFD_GROW: usize = 1024;

/// `pos` is the description's own offset for the objects whose offset lives
/// in neither the object nor its server: a directory's getdents cursor and a
/// static RamFS file's read position (see the VFS's `desc_pos`). A tmpfs
/// file has its own description table (`TMP_OFDS`), a mounted file's offset
/// lives in its filesystem server, keyed per open.
#[derive(Clone, Copy)]
struct Slot { refs: u32, gen: u16, watched: bool, pos: u64, mnt: u32, mns: u16, mfl: u8, /** [`alloc_file`] */ wport: u32 }

struct Table {
    s:       alloc::vec::Vec<Slot>,
    /// Next-fit cursor, so allocation does not rescan the busy low slots.
    cursor:  usize,
    live:    usize,
}

static OFDS: Mutex<Table> = Mutex::new(Table { s: alloc::vec::Vec::new(), cursor: 0, live: 0 });

pub struct PosLock {
    m: sched::ksync::KRawMutex,
    /// Copy of `Slot::refs`, readable without the table lock.
    refs: AtomicU32,
    /// Running calls with a reference (`FileRef`): the slot is not handed out again before they are gone.
    pins: AtomicU32,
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

/// Make the locks of slots `..n` exist (table lock held). False: no memory.
fn pos_ensure(n: usize) -> bool {
    for c in POS[..n.div_ceil(POS_CHUNK)].iter() {
        if !c.load(Relaxed).is_null() { continue; }
        let mut v: alloc::vec::Vec<PosLock> = alloc::vec::Vec::new();
        if v.try_reserve_exact(POS_CHUNK).is_err() { return false; }
        for _ in 0..POS_CHUNK {
            v.push(PosLock { m: sched::ksync::KRawMutex::new(), refs: AtomicU32::new(0), pins: AtomicU32::new(0) });
        }
        c.store(v.leak().as_mut_ptr(), Release);
    }
    true
}

#[inline]
fn pos_refs(i: usize, n: u32) { if let Some(p) = pos_of(i) { p.refs.store(n, Release); } }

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

/// Take the lock [`pos_of_id`] returned, and whether that took a wait. None: the caller was killed while waiting.
pub(crate) fn pos_lock(p: &'static PosLock) -> Option<(PosGuard, bool)> {
    let waited = !p.m.try_lock();
    if waited && !p.m.lock_killable() { return None; }
    Some((PosGuard(Some(p)), waited))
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
pub fn alloc() -> u32 { alloc_with(0, 0, 0) }

/// The `wport` of a file no mount port serves (the built-in tmpfs).
pub const WPORT_VFS: u32 = u32::MAX;

/// [`alloc`] for an opened file. `wport`: 0, or for a file that is open for writing the port of its mount: remounting that one
/// mount read-only asks for them.
pub fn alloc_file(wport: u32) -> u32 { alloc_with(0, 0, wport) }

/// [`alloc_file`] and [`set_mnt`] of an ns-0 mount `(mnt, mfl)` in one lock round.
pub fn alloc_mnt(mnt: u32, mfl: u8, wport: u32) -> u32 {
    let id = alloc_with(mnt, mfl, wport);
    if id != 0 { crate::mnt::ns0::mnt_ref_at(mnt, mfl); }
    id
}

fn alloc_with(mnt: u32, mfl: u8, wport: u32) -> u32 {
    let mut t = OFDS.lock();
    // Slot 0 is id 0 ("none") and is never handed out: it stays busy.
    if t.s.is_empty() {
        if t.s.try_reserve(OFD_GROW).is_err() || !pos_ensure(1) { return 0; }
        t.s.push(Slot { refs: u32::MAX, gen: 0, watched: false, pos: 0, mnt: 0, mns: 0, mfl: 0, wport: 0 });
    }
    let n = t.s.len();
    // Every slot busy (slot 0 included): grow instead of a full rescan.
    let m = (n + OFD_GROW).min(MAX_OFDS);
    if t.live + 1 >= n && n < MAX_OFDS && t.s.try_reserve(OFD_GROW).is_ok() && pos_ensure(m) {
        t.s.resize(m, Slot { refs: 0, gen: 0, watched: false, pos: 0, mnt: 0, mns: 0, mfl: 0, wport: 0 });
    }
    let n = t.s.len();
    if n > 1 {
        let start = if t.cursor >= 1 && t.cursor < n { t.cursor } else { 1 };
        let mut i = start;
        loop {
            if t.s[i].refs == 0 && pos_of(i).map_or(true, |p| p.pins.load(Acquire) == 0) {
                t.s[i].refs = 1;
                pos_refs(i, 1);
                t.s[i].watched = false;
                t.s[i].pos = 0;
                t.s[i].mnt = mnt; t.s[i].mfl = mfl; t.s[i].wport = wport;
                t.s[i].mns = if mnt != 0 { u16::MAX } else { 0 };
                t.cursor = if i + 1 >= n { 1 } else { i + 1 };
                t.live += 1;
                return (t.s[i].gen as u32) << IDX_BITS | i as u32;
            }
            i = if i + 1 >= n { 1 } else { i + 1 };
            if i == start { break; }
        }
    }
    drop(t);
    static REPORTED: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);
    if !REPORTED.swap(true, core::sync::atomic::Ordering::Relaxed) {
        crate::report_pool_full("open-file-description", MAX_OFDS);
    }
    0
}

/// One more fd (or in-flight copy) names `id`.
pub fn get(id: u32) {
    if let Some((i, g)) = split(id) {
        let mut t = OFDS.lock();
        if let Some(e) = t.s.get_mut(i) { if e.gen == g && e.refs != 0 { e.refs += 1; pos_refs(i, e.refs); } }
    }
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
    let mut t = OFDS.lock();
    // A stale id was already released by whoever dropped it to zero.
    let Some(e) = t.s.get_mut(i) else { return (false, false) };
    if e.gen != g || e.refs == 0 { return (false, false); }
    e.refs -= 1;
    pos_refs(i, e.refs);
    if e.refs != 0 { return (false, false); }
    e.gen = e.gen.wrapping_add(1) & GEN_MASK;
    let w = core::mem::replace(&mut e.watched, false);
    let m = if e.mns == u16::MAX && e.mnt != 0 { Some(e.mnt) } else { None };
    e.mnt = 0; e.mns = 0;
    t.live -= 1;
    drop(t);
    crate::ofd_locks_dropped(id);
    if let Some(m) = m { crate::mnt::ns0::mnt_unref(m); }
    (true, w)
}

/// Run the release hook for `id`, whose last reference `put_deferred` dropped
/// with `watched` set.
pub fn release(id: u32) {
    crate::inotify::released(id);
    let f = RELEASE_HOOK.load(core::sync::atomic::Ordering::Acquire);
    if f != 0 {
        let f: fn(u32) = unsafe { core::mem::transmute(f) };
        f(id);
    }
}

/// More than one fd (or in-flight copy) names `id`: a change to the object's
/// state must reach the other holders' copies of it.
pub fn shared(id: u32) -> bool {
    match split(id) {
        Some((i, g)) => { let t = OFDS.lock(); t.s.get(i).map_or(false, |e| e.gen == g && e.refs > 1) }
        None => false,
    }
}

/// The description's offset (see `Slot::pos`); None for id 0 or a dead id.
pub fn pos(id: u32) -> Option<u64> {
    let (i, g) = split(id)?;
    let t = OFDS.lock();
    t.s.get(i).filter(|e| e.gen == g && e.refs != 0).map(|e| e.pos)
}

/// Set the description's offset. No-op for id 0 or a dead id.
pub fn set_pos(id: u32, pos: u64) {
    if let Some((i, g)) = split(id) {
        let mut t = OFDS.lock();
        if let Some(e) = t.s.get_mut(i) { if e.gen == g && e.refs != 0 { e.pos = pos; } }
    }
}

/// True while some fd or in-flight copy still names `id`.
pub fn live(id: u32) -> bool {
    match split(id) {
        Some((i, g)) => { let t = OFDS.lock(); t.s.get(i).map_or(false, |e| e.gen == g && e.refs != 0) }
        None => false,
    }
}

/// Epoll registered `id`: its last `put` must call the release hook. Returns
/// `live(id)` as of the marking (see the kernel's epoll_ctl for the race this
/// closes).
pub fn mark_watched(id: u32) -> bool {
    match split(id) {
        Some((i, g)) => {
            let mut t = OFDS.lock();
            match t.s.get_mut(i) {
                Some(e) if e.gen == g && e.refs != 0 => { e.watched = true; true }
                _ => false,
            }
        }
        None => false,
    }
}

/// (live descriptions, capacity) for the Ctrl-T census. IRQ context: try_lock.
pub fn census() -> Option<(usize, usize)> {
    OFDS.try_lock().map(|t| (t.live, t.s.len()))
}

/// Record the mount (namespace, id) an fd was opened through, so
/// fchmod/fchown/futimens can refuse on a read-only mount.
pub fn set_mnt(id: u32, ns: u16, mnt: u32, mfl: u8) {
    if let Some((i, g)) = split(id) {
        let mut old = None;
        let mut took = false;
        {
            let mut t = OFDS.lock();
            if let Some(e) = t.s.get_mut(i) { if e.gen == g && e.refs != 0 {
                if e.mnt != 0 && e.mns == u16::MAX { old = Some(e.mnt); }
                e.mnt = mnt; e.mns = ns; e.mfl = mfl; took = ns == u16::MAX;
            } }
        }
        // An ns-0 mount lives as long as a description opened under it.
        if took { crate::mnt::ns0::mnt_ref_at(mnt, mfl); }
        if let Some(o) = old { crate::mnt::ns0::mnt_unref(o); }
    }
}

/// The (namespace, mount id) set by `set_mnt`, if any.
pub fn mnt_of(id: u32) -> Option<(u16, u32)> {
    let (i, g) = split(id)?;
    let t = OFDS.lock();
    t.s.get(i).filter(|e| e.gen == g && e.refs != 0 && e.mnt != 0).map(|e| (e.mns, e.mnt))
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
    any_open(|e| e.wport == port && (e.mnt == 0 || (e.mns == u16::MAX && !crate::mnt::ns0::is_gen(e.mnt))))
}

/// Does `f` hold for an open description? The table can hold a million slots, so the lock is given back in between.
fn any_open(f: impl Fn(&Slot) -> bool) -> bool {
    let mut i = 0;
    loop {
        let t = OFDS.lock();
        if i >= t.s.len() { return false; }
        let end = (i + 4096).min(t.s.len());
        if t.s[i..end].iter().any(|e| e.refs != 0 && f(e)) { return true; }
        i = end;
    }
}

/// The mount flags recorded by `set_mnt` at open time.
pub fn mnt_flags_of(id: u32) -> Option<u8> {
    let (i, g) = split(id)?;
    let t = OFDS.lock();
    t.s.get(i).filter(|e| e.gen == g && e.refs != 0 && e.mnt != 0).map(|e| e.mfl)
}
