//! inotify core (design-inotify.md, lane L1).
//!
//! Watches live here, in the VFS; events are emitted from the VFS's own
//! routing points (see `inotify_hooks` in lib.rs) after an operation succeeds.
//! An instance has a number of its own (`VnodeKind::Inotify { inst }`), so
//! dup/fork/SCM_RIGHTS share it, and lives on the open file description it was
//! made with (`by_ofd`), whose last `ofd::put` frees it (`released`). The number
//! is not the description's id: that comes back after 4096 uses of its slot, and
//! a call still at work on a closed instance would then reach another one's. A
//! number comes back only after 2^31 - 1 others.
//!
//! Lock rule: `STATE` is a leaf lock. It is never held across a wake
//! (`sched::wake_poll_key`) and never takes another lock. The memory for an
//! event is taken before it or, where that cannot be known, is asked for under
//! it with an answer for a refusal: the event is lost, and the queue says so.
//!
//! L1 scope: tmpfs directory-entry events (CREATE, DELETE, MOVED_FROM/TO),
//! DELETE_SELF + IGNORED for a removed watched directory, IGNORED on rm_watch.
//! Watches on other filesystems are accepted and never fire.

use alloc::boxed::Box;
use alloc::collections::VecDeque;
use alloc::sync::Arc;
use alloc::vec::Vec;
use fscore::room::{self, Long};
use fscore::stock::{claim, map, Map, Need};
use mm::hmap::{HMap, Key, Node};
use core::sync::atomic::{AtomicI32, AtomicU32, AtomicU16, AtomicU64, AtomicU8, AtomicUsize, Ordering::{Relaxed, SeqCst}};
use spin::{Mutex, MutexGuard};

pub const IN_ACCESS: u32 = 0x1;
pub const IN_MODIFY: u32 = 0x2;
pub const IN_ATTRIB: u32 = 0x4;
pub const IN_CLOSE_WRITE: u32 = 0x8;
pub const IN_CLOSE_NOWRITE: u32 = 0x10;
pub const IN_OPEN: u32 = 0x20;
pub const IN_MOVED_FROM: u32 = 0x40;
pub const IN_MOVED_TO: u32 = 0x80;
pub const IN_CREATE: u32 = 0x100;
pub const IN_DELETE: u32 = 0x200;
pub const IN_DELETE_SELF: u32 = 0x400;
pub const IN_MOVE_SELF: u32 = 0x800;
pub const IN_UNMOUNT: u32 = 0x2000;
pub const IN_Q_OVERFLOW: u32 = 0x4000;
pub const IN_IGNORED: u32 = 0x8000;
pub const IN_ONLYDIR: u32 = 0x0100_0000;
pub const IN_DONT_FOLLOW: u32 = 0x0200_0000;
pub const IN_MASK_CREATE: u32 = 0x1000_0000;
pub const IN_MASK_ADD: u32 = 0x2000_0000;
pub const IN_ISDIR: u32 = 0x4000_0000;
pub const IN_ONESHOT: u32 = 0x8000_0000;
pub const IN_ALL_EVENTS: u32 = 0xFFF;

/// /proc/sys/fs/inotify/{max_queued_events,max_user_instances,max_user_watches}.
static MAX_QUEUED: AtomicUsize = AtomicUsize::new(16384);
static MAX_USER_INST: AtomicUsize = AtomicUsize::new(128);
static MAX_USER_WATCH: AtomicUsize = AtomicUsize::new(65536);
/// Monotonic counters (read via /proc/sys/fs/inotify/{events_queued,events_coalesced,events_overflow,instances,watches}).
static EV_QUEUED: AtomicUsize = AtomicUsize::new(0);
static EV_COALESCED: AtomicUsize = AtomicUsize::new(0);
static EV_OVERFLOW: AtomicUsize = AtomicUsize::new(0);
/// Safety cap on live instances in the whole system.
const MAX_INSTANCES: usize = 8192;

/// Index of fs/epoll/max_user_watches, which is kept with the inotify limits.
pub const EPOLL: usize = 8;
/// fs/aio-max-nr and fs/aio-nr.
pub const AIO_MAX: usize = 9;
pub const AIO_NOW: usize = 10;
/// 0 = max_queued_events, 1 = max_user_instances, 2 = max_user_watches, [`EPOLL`], [`AIO_MAX`], [`AIO_NOW`].
pub fn limit_get(k: usize) -> usize {
    match k { EPOLL => crate::epoll_max_user_watches(), AIO_MAX => crate::AIO_MAX_NR.load(Relaxed), AIO_NOW => crate::AIO_NR.load(Relaxed), 3 => EV_QUEUED.load(Relaxed), 4 => EV_COALESCED.load(Relaxed), 5 => EV_OVERFLOW.load(Relaxed),
        6 => STATE.lock().insts.len(), 7 => STATE.lock().nwatches, 0 => MAX_QUEUED.load(Relaxed), 1 => MAX_USER_INST.load(Relaxed), _ => MAX_USER_WATCH.load(Relaxed) }
}
pub fn limit_set(k: usize, v: usize) -> Result<(), i32> {
    if k == EPOLL && v <= i32::MAX as usize { crate::EPOLL_MAX.store(v, Relaxed); return Ok(()); } // 0 is allowed
    if k == AIO_MAX && v <= i32::MAX as usize { crate::AIO_MAX_NR.store(v, Relaxed); return Ok(()); }
    if k > 2 || v == 0 || v > i32::MAX as usize { return Err(-22); }
    match k { 0 => MAX_QUEUED.store(v, Relaxed), 1 => MAX_USER_INST.store(v, Relaxed), _ => MAX_USER_WATCH.store(v, Relaxed) }
    Ok(())
}

/// ucounts key: (owning user namespace, kuid). A task is charged at its own
/// (userns, kuid) and, like Linux `inc_ucount`, at each ancestor level under
/// the kuid that created the child namespace.
pub type UKey = (u16, u32);
const BLOOM: usize = 4096;

/// Kill switch: 0 unknown, 1 off, 2 on (default on; `vfs.inotify=0` on the command line turns it off).
static KNOB: AtomicU8 = AtomicU8::new(0);
/// Live watch count. Every hook starts with one load of this.
static ARMED: AtomicU32 = AtomicU32::new(0);
/// Live watches that ask for any inode event (ACCESS/MODIFY/ATTRIB/CLOSE_*/OPEN),
/// for ACCESS alone and for CREATE: the write/read/open hooks cost nothing below them.
static FILEW: AtomicU32 = AtomicU32::new(0);
static ACCESSW: AtomicU32 = AtomicU32::new(0);
static CREATEW: AtomicU32 = AtomicU32::new(0);
const FILE_BITS: u32 = IN_ACCESS | IN_MODIFY | IN_ATTRIB | IN_CLOSE_WRITE | IN_CLOSE_NOWRITE | IN_OPEN;
fn track(old: u32, new: u32) {
    let (o, n) = (old & FILE_BITS != 0, new & FILE_BITS != 0);
    if n && !o { FILEW.fetch_add(1, Relaxed); } else if o && !n { FILEW.fetch_sub(1, Relaxed); }
    let (o, n) = (old & IN_ACCESS != 0, new & IN_ACCESS != 0);
    if n && !o { ACCESSW.fetch_add(1, Relaxed); } else if o && !n { ACCESSW.fetch_sub(1, Relaxed); }
    let (o, n) = (old & IN_CREATE != 0, new & IN_CREATE != 0);
    if n && !o { CREATEW.fetch_add(1, Relaxed); } else if o && !n { CREATEW.fetch_sub(1, Relaxed); }
}
/// Identity for a mount-root path that has no inode record (a built-in tmpfs root).
pub fn path_id(p: &[u8]) -> Id { (0xFFFF_FFFF, fnv(p)) }
pub fn multi_watched() -> bool { MULTI.load(Relaxed) != 0 }
pub fn files_watched() -> bool { FILEW.load(Relaxed) != 0 }
pub fn access_watched() -> bool { ACCESSW.load(Relaxed) != 0 }
pub fn creates_watched() -> bool { CREATEW.load(Relaxed) != 0 }
/// Watches whose inode has (or had) more than one name: their self events are
/// matched by (st_dev, st_ino), so every hook must resolve the identity.
static MULTI: AtomicU32 = AtomicU32::new(0);
/// fanotify mount marks (matched by path prefix).
static FANM: AtomicU32 = AtomicU32::new(0);
/// With IN_OPEN, inside this file: of a device, FIFO or socket. A group whose events come with a descriptor hears of regular files and
/// directories alone, as on Linux.
const NO_FD: u32 = 0x0080_0000;
/// (st_dev, st_ino); (0, 0) = unknown.
pub type Id = (u64, u64);
pub const FAN_ONDIR: u32 = 0x4000_0000;
pub const FAN_ON_CHILD: u32 = 0x0800_0000;
/// Events a fanotify (notification class) group can ask for.
pub const FAN_EVENTS: u32 = IN_ACCESS | IN_MODIFY | IN_CLOSE_WRITE | IN_CLOSE_NOWRITE | IN_OPEN;
pub const FAN_OPEN_PERM: u32 = 0x1_0000;
pub const FAN_ACCESS_PERM: u32 = 0x2_0000;
pub const FAN_OPEN_EXEC_PERM: u32 = 0x4_0000;
pub const FAN_PERM: u32 = FAN_OPEN_PERM | FAN_ACCESS_PERM | FAN_OPEN_EXEC_PERM;
/// Events a FAN_REPORT_FID / FAN_REPORT_DIR_FID group may add.
pub const FAN_FID_EVENTS: u32 = IN_ATTRIB | IN_MOVED_FROM | IN_MOVED_TO | IN_CREATE | IN_DELETE | IN_DELETE_SELF | IN_MOVE_SELF;
pub const FAN_OPEN_EXEC: u32 = 0x1000;
pub const FAN_RENAME: u32 = 0x1000_0000;
pub const FAN_REPORT_TARGET_FID: u32 = 0x1000;
/// Everything a fanotify mark may hold that keeps the mark alive.
pub const FAN_ALLMARK: u32 = FAN_EVENTS | FAN_PERM | FAN_OPEN_EXEC | FAN_RENAME | FAN_FID_EVENTS;
pub const FAN_REPORT_FID: u32 = 0x200;
pub const FAN_REPORT_DIR_FID: u32 = 0x400;
pub const FAN_REPORT_NAME: u32 = 0x800;
pub const FAN_MARK_IGNORED_MASK: u32 = 0x20;
pub const FAN_MARK_IGNORED_SURV_MODIFY: u32 = 0x40;
/// fanotify groups alive whose events come with a descriptor (no FAN_REPORT_FID, whose records tell the name of the time of the event).
static FANFD: AtomicU32 = AtomicU32::new(0);
/// Numbers the events of fanotify groups and the open-file notes.
static STAMP: AtomicU64 = AtomicU64::new(0);
/// Taken before a name is removed or renamed: what has an older number was about the file that had the name until then. What comes
/// during the operation may be about the next file of that name already and is left alone.
pub fn stamp() -> u64 { STAMP.load(SeqCst) }
/// Permission-class fanotify groups alive (gates every permission check).
static PERMG: AtomicU32 = AtomicU32::new(0);
static PERM_ID: AtomicU32 = AtomicU32::new(1);
/// An unanswered permission event is allowed after this long.
const PERM_TIMEOUT_NS: u64 = 30_000_000_000;
static COOKIE: AtomicU32 = AtomicU32::new(1);
/// Counting bloom over the hash of each watch's directory path.
static DIR_BLOOM: [AtomicU16; BLOOM] = [const { AtomicU16::new(0) }; BLOOM];

struct Watch { gen: u32, wd: i32, mask: u32, ignore: u32, surv: bool, ino: Id, isdir: bool, multi: bool, mount: bool, fs: bool, dev: u64, path: Vec<u8>, hash: u64 }
/// What the indexes (and the MULTI/FANM counters) need to forget a watch.
#[derive(Clone, Copy)]
struct Wk { hash: u64, ino: Id, multi: bool, mount: bool }
impl Watch { fn k(&self) -> Wk { Wk { hash: self.hash, ino: self.ino, multi: self.multi, mount: self.mount } } }
/// `gen` (of `ino`) is what the mark recorded, 0 where it did not: the inode may be gone when the event is read.
/// `n`: from [`STAMP`], for fanotify. `name` of a fanotify event without FAN_REPORT_FID is the one its file has now, empty when it
/// has lost it ([`names_gone`], [`queued_renamed`]).
struct Ev { n: Num, gen: u32, ino: Id, wd: i32, mask: u32, cookie: u32, name: Vec<u8> }
// The queue doubles in one piece: with a larger record it holds half as many events when large blocks are refused.
const _: () = assert!(core::mem::size_of::<Ev>() <= 64);
/// A number from [`STAMP`] and, in the lowest bit, whether the event is about a name in the watched directory ("named").
#[derive(Clone, Copy)]
struct Num(u64);
impl Num {
    fn new(n: u64, named: bool) -> Num { Num(n << 1 | named as u64) }
    fn get(self) -> u64 { self.0 >> 1 }
    fn named(self) -> bool { self.0 & 1 != 0 }
    fn set(&mut self, n: u64) { *self = Num::new(n, self.named()); }
}
/// `verdict`: 0 while open, 1 allowed, else the errno as a negative number. The waiter has it too: an answer holds although the group is
/// closed right after it. Changed under the lock only.
struct Pend { id: u32, fd: i32, verdict: Arc<AtomicI32> }
/// `over`: an overflow event is in the queue (Linux keeps one). `heads`: how often the head of the queue went. `seen`: for a group of
/// [`FANFD`], the names in its queue.
struct Instance { seen: Seen, over: bool, heads: u64, fid: u32, fan: bool, perm: bool, pre: bool, owner: u32, pend: Vec<Pend>, evflags: u32, next_wd: i32, queue: VecDeque<Ev>, bytes: usize, seq: u64, watches: Vec<Watch>, charge: Vec<UKey> }
/// Which names may be in a queue, by the hashes of each name and of all directories above it, so that a rename or unlink that is not
/// about any of them need not look at the events, which it would do under the lock. Nothing is taken out until the queue is empty.
struct Seen { bits: Vec<u64>, any: bool }
const SEEN_WORDS: usize = 1024;
impl Seen {
    /// Without the table every name may be there.
    const fn none() -> Seen { Seen { bits: Vec::new(), any: false } }
    fn new() -> Seen {
        let mut bits = Vec::new();
        if bits.try_reserve_exact(SEEN_WORDS).is_ok() { bits.resize(SEEN_WORDS, 0); }
        Seen { bits, any: false }
    }
    fn at(h: u64) -> (usize, u64) { ((h >> 6) as usize % SEEN_WORDS, 1 << (h & 63)) }
    fn add(&mut self, name: &[u8]) {
        if self.bits.is_empty() || name.is_empty() { return; }
        self.any = true;
        let mut h = FNV;
        for (k, &b) in name.iter().enumerate() {
            if b == b'/' && k > 0 { let (w, m) = Self::at(h); self.bits[w] |= m; }
            h = fnv_on(h, b);
        }
        let (w, m) = Self::at(h);
        self.bits[w] |= m;
    }
    /// May the name with the hash `h`, or one below it, be in the queue?
    fn may(&self, h: u64) -> bool { let (w, m) = Self::at(h); self.bits.is_empty() || self.bits[w] & m != 0 }
    fn clear(&mut self) { if self.any { self.bits.fill(0); self.any = false; } }
}
/// Where a watch is found: by the hash of its path or of its inode, then by itself.
#[derive(Clone, Copy, PartialEq, Eq)]
struct At { hash: u64, inst: u32, wd: i32 }
impl Key for At { fn bits(self) -> usize { self.hash as usize } }
type Spot = Box<Node<At, ()>>;
/// The indexes of the watches. An entry is made before the lock, and a rename moves it to its new place.
struct Index { by_path: HMap<At, (), CHAINS>, by_ino: HMap<At, (), CHAINS> }
const CHAINS: usize = 2048;
/// Everything below is changed under one spin lock, where the heap cannot wait for memory: what is needed is taken before.
struct State {
    insts: Map<u32, Instance>,
    /// Open file description -> its instance.
    by_ofd: Map<u32, u32>,
    /// The number given out last.
    last: u32,
    ix: Index,
    nwatches: usize,
    /// (instances, watches) charged per ucounts key.
    uc: Map<UKey, (usize, usize)>,
}
static STATE: Mutex<State> = Mutex::new(State { insts: map(), by_ofd: map(), last: 0, ix: Index { by_path: HMap::new(), by_ino: HMap::new() }, nwatches: 0, uc: map() });

/// Only a new instance can bring a new key.
fn uc_adj(uc: &mut Map<UKey, (usize, usize)>, chain: &[UKey], inst: isize, watch: isize) {
    for k in chain {
        let e = uc.entry(*k).or_insert((0, 0));
        e.0 = (e.0 as isize + inst).max(0) as usize;
        e.1 = (e.1 as isize + watch).max(0) as usize;
        if *e == (0, 0) { uc.remove(k); }
    }
}

/// Resolve the knob from the command line on first use (cached once the
/// command line is known).
pub fn enabled(cmdline: Option<&str>) -> bool {
    match KNOB.load(Relaxed) {
        1 => false,
        2 => true,
        _ => match cmdline {
            Some(c) => {
                let on = c.split_ascii_whitespace().any(|t| t == "vfs.inotify=0");
                let on = !on;
                KNOB.store(if on { 2 } else { 1 }, Relaxed);
                on
            }
            None => false,
        },
    }
}

/// True iff at least one watch exists, or a group of [`FANFD`]: its queue may have events after its last mark went.
#[inline]
pub fn armed() -> bool { ARMED.load(Relaxed) != 0 }

pub fn new_cookie() -> u32 {
    loop { let c = COOKIE.fetch_add(1, Relaxed); if c != 0 { return c; } }
}

pub fn key(inst: u32) -> u64 { sched::poll_key(sched::poll_class::INOTIFY, inst) }

const FNV: u64 = 0xcbf2_9ce4_8422_2325;
fn fnv_on(h: u64, b: u8) -> u64 { (h ^ b as u64).wrapping_mul(0x100_0000_01b3) }
fn fnv(p: &[u8]) -> u64 { p.iter().fold(FNV, |h, &b| fnv_on(h, b)) }

fn bloom_add(h: u64) { DIR_BLOOM[(h as usize) % BLOOM].fetch_add(1, Relaxed); }
fn bloom_del(h: u64) { DIR_BLOOM[(h as usize) % BLOOM].fetch_sub(1, Relaxed); }

fn ino_hash(id: Id) -> u64 { (id.0.rotate_left(32) ^ id.1).wrapping_mul(0x9e37_79b9_7f4a_7c15) >> 16 }
/// Memory for the index entries of a new watch.
fn spots() -> Result<(Spot, Spot), i32> {
    let one = || Node::try_new(At { hash: 0, inst: 0, wd: 0 }, ()).ok_or(-12);
    Ok((one()?, one()?))
}
fn index_add(ix: &mut Index, (mut p, mut n): (Spot, Spot), inst: u32, wd: i32, k: Wk) {
    p.key = At { hash: k.hash, inst, wd };
    ix.by_path.insert(p);
    bloom_add(k.hash);
    if k.ino != (0, 0) { n.key = At { hash: ino_hash(k.ino), inst, wd }; ix.by_ino.insert(n); }
    if k.multi { MULTI.fetch_add(1, Relaxed); }
    if k.mount { FANM.fetch_add(1, Relaxed); }
}
fn index_del(ix: &mut Index, inst: u32, wd: i32, k: Wk) {
    if ix.by_path.take(At { hash: k.hash, inst, wd }).is_some() { bloom_del(k.hash); }
    if k.ino != (0, 0) { ix.by_ino.take(At { hash: ino_hash(k.ino), inst, wd }); }
    if k.multi { MULTI.fetch_sub(1, Relaxed); }
    if k.mount { FANM.fetch_sub(1, Relaxed); }
}
/// The path of a watch has another hash.
fn index_move(ix: &mut Index, inst: u32, wd: i32, old: u64, new: u64) {
    let Some(mut n) = ix.by_path.take(At { hash: old, inst, wd }) else { return };
    n.key.hash = new;
    ix.by_path.insert(n);
    bloom_del(old);
    bloom_add(new);
}

/// What a new watch on `path` needs, and `STATE` locked with room for it in the list of `inst`.
fn watch_room(inst: u32, path: &[u8]) -> Result<(MutexGuard<'static, State>, Vec<u8>, (Spot, Spot)), i32> {
    let (path, spots, mut spare) = (room::copy(path)?, spots()?, Vec::new());
    loop {
        let mut st = STATE.lock();
        let i = st.insts.get_mut(&inst).ok_or(-22)?;
        if room::fits(&mut i.watches, &mut spare, 1) { return Ok((st, path, spots)); }
        let want = i.watches.len() + 1;
        drop(st);
        spare = room::grown(want)?;
    }
}

fn wake(keys: &[u64]) {
    for &k in keys { sched::wake_poll_key(k); }
}

/// Append `ev` to `i`'s queue (tail coalescing, overflow cap). True if the
/// queue changed.
fn push(i: &mut Instance, mut ev: Ev) -> bool {
    if !i.fan { ev.name.truncate(crate::NAME_MAX); } // no longer event than EV_MAX: a reader could never take it
    if i.fan && ev.mask & (FAN_EVENTS | FAN_FID_EVENTS | FAN_PERM | FAN_OPEN_EXEC | FAN_RENAME | IN_Q_OVERFLOW) == 0 { return false; }
    if i.fan { ev.n.set(STAMP.fetch_add(1, SeqCst)); }
    if let Some(t) = i.queue.back_mut() {
        if t.wd == ev.wd && t.mask == ev.mask && t.cookie == ev.cookie && t.name == ev.name { t.n.set(ev.n.get()); EV_COALESCED.fetch_add(1, Relaxed); return false; }
    }
    // This runs under a spin lock, where a large block may be refused at once. A queue that cannot grow is a full queue, as on Linux
    // when an event cannot be allocated. The second slot is the one the overflow event then takes: without one in the queue, a slot is
    // always free (`create`, `perm_queue`).
    let grown = i.queue.try_reserve(2).is_ok();
    if !grown || i.queue.len() >= MAX_QUEUED.load(Relaxed) { return overflow(i); }
    EV_QUEUED.fetch_add(1, Relaxed);
    i.bytes += if i.fan { 24 } else { ev_len(&ev) };
    enqueue(i, ev);
    true
}

/// Put `ev` in the queue, which has room for it.
fn enqueue(i: &mut Instance, ev: Ev) {
    if i.fan && i.fid == 0 {
        if i.queue.is_empty() { i.seen.clear(); }
        i.seen.add(&ev.name);
    }
    i.queue.push_back(ev);
    i.seq += 1;
}

/// An event was lost: the queue tells so once. True if it changed.
fn overflow(i: &mut Instance) -> bool {
    if i.over || i.queue.len() == i.queue.capacity() { return false; }
    EV_OVERFLOW.fetch_add(1, Relaxed);
    i.over = true;
    i.bytes += if i.fan { 24 } else { 16 };
    i.queue.push_back(Ev { n: Num::new(0, false), gen: 0, wd: -1, mask: IN_Q_OVERFLOW, cookie: 0, name: Vec::new(), ino: (0, 0) });
    i.seq += 1;
    true
}

/// [`push`] of `ev` with a copy of `dir`, `/` and `name` as its name (`name` empty: of `dir`).
fn push_named(i: &mut Instance, dir: &[u8], name: &[u8], ev: Ev) -> bool {
    match joined(dir, name) { Some(name) => push(i, Ev { name, ..ev }), None => overflow(i) }
}

/// The path of `name` in `dir`, of `dir` itself when `name` is empty; `dir` empty: `name`. None without memory.
fn joined(dir: &[u8], name: &[u8]) -> Option<Vec<u8>> {
    let mut v = Vec::new();
    v.try_reserve_exact(dir.len() + 1 + name.len()).ok()?;
    v.extend_from_slice(dir);
    if !dir.is_empty() && !name.is_empty() && dir != b"/" { v.push(b'/'); }
    v.extend_from_slice(name);
    Some(v)
}
/// Is `path` what [`joined`] makes of `dir` and `name`?
fn is_joined(path: &[u8], dir: &[u8], name: &[u8]) -> bool {
    let Some(rest) = path.strip_prefix(dir) else { return false };
    if name.is_empty() || dir.is_empty() || dir == b"/" { rest == name } else { rest.split_first().is_some_and(|(s, r)| *s == b'/' && r == name) }
}

/// Take the head of the queue.
fn pop(i: &mut Instance) -> Option<Ev> {
    let e = i.queue.pop_front()?;
    i.heads += 1;
    if e.mask & IN_Q_OVERFLOW != 0 { i.over = false; }
    Some(e)
}

fn name_len(name: &[u8]) -> usize { if name.is_empty() { 0 } else { (name.len() + 1 + 15) & !15 } }
fn ev_len(e: &Ev) -> usize { 16 + name_len(&e.name) }

// ── instances ────────────────────────────────────────────────────────────────

/// The number after `last` that no instance has: never 0 (the stub's), nor with the top bit, which is `pkey`'s.
fn next_number(last: u32, used: impl Fn(u32) -> bool) -> u32 {
    let mut n = last;
    loop {
        n = if n >= 0x7fff_ffff { 1 } else { n + 1 };
        if !used(n) { return n; } // there are at most MAX_INSTANCES
    }
}

/// Create the instance for description `ofd`; its number. EMFILE at the instance limit, ENOMEM.
pub fn create(ofd: u32, chain: &[UKey]) -> Result<u32, i32> {
    // Room for an event and an overflow event from the start.
    let mut queue = VecDeque::new();
    queue.try_reserve(2).map_err(|_| -12)?;
    let mut charge = Vec::new();
    charge.try_reserve_exact(chain.len()).map_err(|_| -12)?;
    charge.extend_from_slice(chain);
    let mut c = None;
    // The memory for the entries is claimed without the lock, again when the maps grew meanwhile.
    let (mut st, _c) = loop {
        let st = STATE.lock();
        if st.insts.len() >= MAX_INSTANCES { return Err(-24); }
        let max = MAX_USER_INST.load(Relaxed);
        if chain.iter().any(|k| st.uc.get(k).map_or(0, |e| e.0) >= max) { return Err(-24); }
        let need = Need::default().insert::<u32, u32>(st.by_ofd.len()).insert::<u32, Instance>(st.insts.len());
        let need = (0..chain.len()).fold(need, |n, k| n.insert::<UKey, (usize, usize)>(st.uc.len() + k));
        match c.take_if(|c: &mut fscore::stock::Claim| c.covers(&need)) { Some(c) => break (st, c), None => drop(st) }
        drop(c.take()); // back into the stock first
        c = Some(claim(need).ok_or(-12)?);
    };
    uc_adj(&mut st.uc, chain, 1, 0);
    let inst = next_number(st.last, |n| st.insts.contains_key(&n));
    st.last = inst;
    st.by_ofd.insert(ofd, inst);
    st.insts.insert(inst, Instance { seen: Seen::none(), over: false, heads: 0, fid: 0, fan: false, perm: false, pre: false, owner: 0, pend: Vec::new(), evflags: 0, next_wd: 1, queue, bytes: 0, seq: 0, watches: Vec::new(), charge });
    Ok(inst)
}

/// The last reference to description `ofd` is gone: drop the instance on it, with its watches.
pub fn released(ofd: u32) {
    if files_watched() || !NOTES.lock().is_empty() { note_closed(ofd); }
    let mut st = STATE.lock();
    let st = &mut *st;
    let Some(inst) = st.by_ofd.remove(&ofd) else { return };
    if let Some(i) = st.insts.remove(&inst) {
        if i.fan && i.fid == 0 { FANFD.fetch_sub(1, Relaxed); ARMED.fetch_sub(1, Relaxed); }
        if i.perm { PERMG.fetch_sub(1, Relaxed); sched::wake_poll_key(pkey(inst)); }
        let n = i.watches.len();
        for w in &i.watches { track(w.mask, 0); index_del(&mut st.ix, inst, w.wd, w.k()); }
        st.nwatches -= n;
        ARMED.fetch_sub(n as u32, Relaxed);
        uc_adj(&mut st.uc, &i.charge, -1, -(n as isize));
    }
}

/// Live (inotify, fanotify) instances (for /proc/kobjcount).
pub fn live_count() -> (usize, usize) {
    let st = STATE.lock();
    let fan = st.insts.values().filter(|i| i.fan).count();
    (st.insts.len() - fan, fan)
}

pub fn exists(inst: u32) -> bool { STATE.lock().insts.contains_key(&inst) }

/// Add (or update) a watch on `path`, whose inode is `id` (`nlink` names).
/// A second name of the same inode finds the existing watch (same wd).
pub fn add(inst: u32, path: &[u8], mask: u32, id: Id, nlink: u64, isdir: bool) -> Result<i32, i32> {
    let path = &*crate::own_path(path);
    let ev_mask = (mask & IN_ALL_EVENTS) | (mask & IN_ONESHOT);
    let (mut st, own, spots) = watch_room(inst, path)?;
    let st = &mut *st;
    let i = match st.insts.get_mut(&inst) { Some(i) => i, None => return Err(-22) };
    if let Some(w) = i.watches.iter_mut().find(|w| !w.mount && if id != (0, 0) && w.ino != (0, 0) { w.ino == id } else { w.path == path }) {
        if mask & IN_MASK_CREATE != 0 { return Err(-17); }
        let nm = if mask & IN_MASK_ADD != 0 { w.mask | ev_mask } else { ev_mask };
        track(w.mask, nm);
        w.mask = nm;
        return Ok(w.wd);
    }
    let maxw = MAX_USER_WATCH.load(Relaxed);
    if i.charge.iter().any(|k| st.uc.get(k).map_or(0, |e| e.1) >= maxw) { return Err(-28); }
    uc_adj(&mut st.uc, &i.charge, 0, 1);
    // Cyclic wd allocation that skips live descriptors.
    let mut wd = i.next_wd;
    while i.watches.iter().any(|w| w.wd == wd) { wd = if wd == i32::MAX { 1 } else { wd + 1 }; }
    i.next_wd = if wd == i32::MAX { 1 } else { wd + 1 };
    let h = fnv(path);
    let w = Watch { gen: 0, wd, mask: ev_mask, ignore: 0, surv: false, ino: id, isdir, multi: nlink > 1 && !isdir, mount: false, fs: false, dev: 0, path: own, hash: h };
    let k = w.k();
    i.watches.push(w);
    st.nwatches += 1;
    ARMED.fetch_add(1, Relaxed);
    track(0, ev_mask);
    index_add(&mut st.ix, spots, inst, wd, k);
    Ok(wd)
}

// ── fanotify marks (a notification-class group is an instance with `fan`) ────

pub const FAN_MARK_ADD: u32 = 1;
pub const FAN_MARK_REMOVE: u32 = 2;
pub const FAN_MARK_MOUNT: u32 = 0x10;
pub const FAN_MARK_FLUSH: u32 = 0x80;

/// Turn the fresh instance `inst` into a fanotify group. `perm`: it has permission events; `pre`: it is of FAN_CLASS_PRE_CONTENT.
pub fn fan_set(inst: u32, evflags: u32, (perm, pre): (bool, bool), owner: u32, fid: u32) {
    let seen = if fid == 0 { Seen::new() } else { Seen::none() };
    if let Some(i) = STATE.lock().insts.get_mut(&inst) { i.seen = seen; i.fid = fid; i.fan = true; i.evflags = evflags; i.perm = perm; i.pre = pre; i.owner = owner; if perm { PERMG.fetch_add(1, Relaxed); } if fid == 0 { FANFD.fetch_add(1, Relaxed); ARMED.fetch_add(1, Relaxed); } }
}
pub fn is_perm_group(inst: u32) -> bool { STATE.lock().insts.get(&inst).map_or(false, |i| i.perm) }
pub fn perm_watched() -> bool { PERMG.load(Relaxed) != 0 }
pub fn is_fan(inst: u32) -> bool { STATE.lock().insts.get(&inst).map_or(false, |i| i.fan) }
pub fn fan_fid(inst: u32) -> u32 { STATE.lock().insts.get(&inst).map_or(0, |i| i.fid) }
pub fn fan_evflags(inst: u32) -> u32 { STATE.lock().insts.get(&inst).map_or(0, |i| i.evflags) }

fn wdrop(st: &mut State, inst: u32, p: usize) {
    let i = st.insts.get_mut(&inst).unwrap();
    let w = i.watches.remove(p);
    track(w.mask, 0);
    index_del(&mut st.ix, inst, w.wd, w.k());
    st.nwatches -= 1;
    ARMED.fetch_sub(1, Relaxed);
    uc_adj(&mut st.uc, &i.charge, 0, -1);
}

/// Is `w` the mark on the inode `id`, or on the mount or file system `dev`?
fn is_mark(w: &Watch, id: Id, mount: bool, fs: bool, dev: u64) -> bool {
    w.mount == mount && if mount { w.fs == fs && w.dev == dev } else { w.ino == id && id != (0, 0) }
}
/// FAN_MARK_REMOVE: needs no memory.
fn fan_unmark(inst: u32, mask: u32, id: Id, mount: bool, fs: bool, dev: u64, ignore: bool) -> Result<(), i32> {
    let mut st = STATE.lock();
    let i = match st.insts.get_mut(&inst) { Some(i) if i.fan => i, _ => return Err(-22) };
    let p = i.watches.iter().position(|w| is_mark(w, id, mount, fs, dev)).ok_or(-2)?;
    let w = &mut i.watches[p];
    if ignore { w.ignore &= !mask; } else { let nm = w.mask & !mask; track(w.mask, nm); w.mask = nm; }
    if w.mask & FAN_ALLMARK == 0 && w.ignore == 0 { wdrop(&mut st, inst, p); }
    Ok(())
}

/// fanotify_mark ADD/REMOVE on an inode (`mount == false`) or on the mount
/// rooted at `path`. `mask` is the fanotify mask (events | ONDIR | ON_CHILD);
/// `gen` the generation of an inode mark's inode, for the handles in its events.
pub fn fan_mark(inst: u32, remove: bool, path: &[u8], mask: u32, id: Id, gen: u32, nlink: u64, isdir: bool, mount: bool, fs: bool, dev: u64, ignore: bool, surv: bool) -> Result<(), i32> {
    let path = &*crate::own_path(path);
    if remove { return fan_unmark(inst, mask, id, mount, fs, dev, ignore); }
    let (mut st, own, spots) = watch_room(inst, path)?;
    let st = &mut *st;
    let i = match st.insts.get_mut(&inst) { Some(i) if i.fan => i, _ => return Err(-22) };
    let found = i.watches.iter().position(|w| is_mark(w, id, mount, fs, dev));
    if let Some(p) = found {
        let w = &mut i.watches[p];
        if ignore {
            w.ignore |= mask & (FAN_EVENTS | FAN_PERM);
            w.mask |= mask & (FAN_ONDIR | FAN_ON_CHILD);
            w.surv = surv;
        } else {
            let nm = w.mask | mask;
            track(w.mask, nm);
            w.mask = nm;
        }
        return Ok(());
    }
    let maxw = MAX_USER_WATCH.load(Relaxed);
    if i.charge.iter().any(|k| st.uc.get(k).map_or(0, |e| e.1) >= maxw) { return Err(-28); }
    uc_adj(&mut st.uc, &i.charge, 0, 1);
    let mut wd = i.next_wd;
    while i.watches.iter().any(|w| w.wd == wd) { wd = if wd == i32::MAX { 1 } else { wd + 1 }; }
    i.next_wd = if wd == i32::MAX { 1 } else { wd + 1 };
    let w = Watch { gen, wd, mask: if ignore { mask & (FAN_ONDIR | FAN_ON_CHILD) } else { mask }, ignore: if ignore { mask & (FAN_EVENTS | FAN_PERM) } else { 0 }, surv: ignore && surv, ino: if mount { (0, 0) } else { id }, isdir, multi: !mount && nlink > 1 && !isdir, mount, fs: mount && fs, dev, path: own, hash: fnv(path) };
    let k = w.k();
    i.watches.push(w);
    st.nwatches += 1;
    ARMED.fetch_add(1, Relaxed);
    track(0, if ignore { 0 } else { mask });
    index_add(&mut st.ix, spots, inst, wd, k);
    Ok(())
}

/// FAN_MARK_FLUSH: drop every mark of the kind (mount or inode).
pub fn fan_flush(inst: u32, mount: bool) {
    let mut st = STATE.lock();
    let st = &mut *st;
    loop {
        let p = match st.insts.get(&inst) { Some(i) if i.fan => i.watches.iter().position(|w| w.mount == mount), _ => None };
        match p { Some(p) => wdrop(st, inst, p), None => break }
    }
}

/// A fanotify event for its reader. `head`: the state of the queue it was seen in.
pub struct FanEv { pub gen: u32, pub mask: u32, pub path: Vec<u8>, pub epid: u32, pub ino: Id, pub named: bool, wd: i32, head: u64 }
impl FanEv {
    /// Id of the pending decision of a permission event, else 0.
    pub fn permid(&self) -> u32 { if self.mask & FAN_PERM != 0 { (-self.wd) as u32 } else { 0 } }
}

/// Take the oldest event. Err(-11) when there is none.
pub fn fan_read(inst: u32) -> Result<FanEv, i32> {
    let mut st = STATE.lock();
    let i = st.insts.get_mut(&inst).ok_or(-22)?;
    let e = pop(i).ok_or(-11)?;
    i.bytes = i.bytes.saturating_sub(24);
    Ok(FanEv { gen: e.gen, mask: e.mask, path: e.name, epid: e.cookie, ino: e.ino, named: e.n.named(), wd: e.wd, head: i.heads })
}

/// A copy of the oldest event, which stays in the queue until [`fan_take`]. Err(-11) when there is none.
pub fn fan_peek(inst: u32) -> Result<FanEv, i32> {
    let st = STATE.lock();
    let i = st.insts.get(&inst).ok_or(-22)?;
    let e = i.queue.front().ok_or(-11)?;
    Ok(FanEv { gen: e.gen, mask: e.mask, path: fscore::room::copy(&e.name)?, epid: e.cookie, ino: e.ino, named: e.n.named(), wd: e.wd, head: i.heads })
}

/// Take the event [`fan_peek`] gave. False: another reader took it meanwhile.
pub fn fan_take(inst: u32, e: &FanEv) -> bool {
    let mut st = STATE.lock();
    let Some(i) = st.insts.get_mut(&inst).filter(|i| i.heads == e.head) else { return false };
    let old = pop(i);
    i.bytes = i.bytes.saturating_sub(24);
    drop(st);
    old.is_some()
}

/// Does mount mark `w` cover an object whose mount is rooted at `root` on
/// filesystem `dev`? MOUNT = that mount only; FILESYSTEM = every mount of the
/// superblock.
fn mnt_match(w: &Watch, _root: &[u8], dev: u64) -> bool { w.dev == dev }

/// `f` for each instance, with `STATE` locked for one at a time, and a wake for those whose queue it changed (true). Takes no
/// memory.
fn each_inst(mut f: impl FnMut(&mut Instance) -> bool) {
    let mut last = 0; // no instance has the number 0
    while let Some(n) = { let mut st = STATE.lock(); let n = st.insts.range_mut(last + 1..).find_map(|(&n, i)| f(i).then_some(n)); n } {
        sched::wake_poll_key(key(n));
        last = n;
    }
}

/// Events on `path` (inode `id`) out of `mask` are lost: the watches that ask for one of them hear of an overflow, as on Linux
/// when there is no memory for an event.
fn lost(path: &[u8], id: Id, mask: u32) {
    let dev = if FANM.load(Relaxed) != 0 { Some(crate::fan_mount_of(path).1) } else { None };
    let own = &*crate::own_path(path);
    let parent = split(own).map(|(p, _)| p);
    each_inst(|i| i.watches.iter().any(|w| w.mask & mask != 0 && hears(w, own, parent, id, dev)) && overflow(i));
}
/// Is the watch `w` on `path` (inode `id`), on its directory `parent`, or on its mount `dev`?
fn hears(w: &Watch, path: &[u8], parent: Option<&[u8]>, id: Id, dev: Option<u64>) -> bool {
    if w.mount { return dev == Some(w.dev); }
    w.path == path || (id != (0, 0) && w.ino == id) || (w.isdir && parent == Some(&w.path[..]))
}

/// Mount marks: an event on `path` reaches every mark whose mount root is a
/// prefix of it. `gone`: the file no longer has the name `path`.
fn fan_mount(path: &[u8], mask: u32, named: bool, gone: bool) {
    let (root, dev) = crate::fan_mount_of(path);
    let own = crate::own_path(path);
    let pid = sched::tgid_of(sched::current_pid()) as u32;
    each_inst(|i| {
        if !i.fan || mask & NO_FD != 0 && i.fid == 0 || i.watches.iter().any(|w| !w.mount && w.path == *own && w.ignore & mask != 0) { return false; }
        for w in i.watches.iter() {
            if w.mount && w.ignore & mask != 0 && mnt_match(w, &root, dev) { return false; }
            if !w.mount || w.mask & mask & (FAN_EVENTS | FAN_FID_EVENTS) == 0 { continue; }
            if mask & IN_ISDIR != 0 && w.mask & FAN_ONDIR == 0 { continue; }
            if !mnt_match(w, &root, dev) { continue; }
            let ev = Ev { n: Num::new(0, named), gen: 0, wd: w.wd, mask: mask & (FAN_EVENTS | FAN_FID_EVENTS | IN_ISDIR), cookie: pid, name: Vec::new(), ino: (0, 0) };
            return push_named(i, if gone && i.fid == 0 { b"" } else { path }, b"", ev);
        }
        false
    });
}

/// A link to `id` was made: its watches now match by identity, and the open
/// descriptions on `path` learn theirs.
pub fn promote(id: Id, path: &[u8]) {
    {
        let mut st = STATE.lock();
        let st = &mut *st;
        for (At { inst, wd, .. }, _) in st.ix.by_ino.like(At { hash: ino_hash(id), inst: 0, wd: 0 }) {
            if let Some(w) = st.insts.get_mut(&inst).and_then(|i| i.watches.iter_mut().find(|w| w.wd == wd && w.ino == id)) {
                if !w.multi && !w.isdir { w.multi = true; MULTI.fetch_add(1, Relaxed); }
            }
        }
    }
    NOTES.lock().each_mut(|_, n| if n.path[..] == *path && n.id == (0, 0) { n.id = id; });
}

/// rm_watch: EINVAL for an unknown wd; queues IN_IGNORED.
pub fn rm(inst: u32, wd: i32) -> Result<(), i32> {
    let k;
    {
        let mut st = STATE.lock();
        let st = &mut *st;
        let i = match st.insts.get_mut(&inst) { Some(i) => i, None => return Err(-22) };
        let p = match i.watches.iter().position(|w| w.wd == wd) { Some(p) => p, None => return Err(-22) };
        let w = i.watches.remove(p);
        track(w.mask, 0);
        push(i, Ev { n: Num::new(0, false), gen: 0, wd, mask: IN_IGNORED, cookie: 0, name: Vec::new(), ino: (0, 0) });
        index_del(&mut st.ix, inst, wd, w.k());
        st.nwatches -= 1;
        ARMED.fetch_sub(1, Relaxed);
        uc_adj(&mut st.uc, &i.charge, 0, -1);
        k = key(inst);
    }
    wake(&[k]);
    Ok(())
}

// ── readiness / read ─────────────────────────────────────────────────────────

/// (queue non-empty, edge seq).
pub fn ready(inst: u32) -> (bool, u64) {
    match STATE.lock().insts.get(&inst) { Some(i) => (!i.queue.is_empty(), i.seq), None => (false, 0) }
}

/// FIONREAD: bytes a read would return.
pub fn nbytes(inst: u32) -> usize {
    STATE.lock().insts.get(&inst).map_or(0, |i| i.bytes)
}

/// The longest event: a name has at most NAME_MAX (255) bytes.
pub const EV_MAX: usize = 16 + 256;

/// Move whole events from the queue to `out`, as many as fit in it and in `max` bytes; their size. `Err(-11)` when the queue is empty,
/// `Err(-22)` when the first event does not fit. The lock is held for one `out` only and no memory is taken under it.
pub fn read(inst: u32, max: usize, out: &mut [u8]) -> Result<usize, i32> {
    let mut st = STATE.lock();
    let i = match st.insts.get_mut(&inst) { Some(i) => i, None => return Err(-22) };
    if i.queue.is_empty() { return Err(-11); }
    let max = max.min(out.len());
    let mut at = 0;
    while let Some(e) = i.queue.front() {
        let n = ev_len(e);
        if at + n > max {
            if at == 0 { return Err(-22); }
            break;
        }
        let Some(e) = pop(i) else { break };
        i.bytes -= n;
        let o = &mut out[at..at + n];
        o[..4].copy_from_slice(&e.wd.to_le_bytes());
        o[4..8].copy_from_slice(&e.mask.to_le_bytes());
        o[8..12].copy_from_slice(&e.cookie.to_le_bytes());
        o[12..16].copy_from_slice(&((n - 16) as u32).to_le_bytes());
        let (name, pad) = o[16..].split_at_mut(e.name.len());
        name.copy_from_slice(&e.name);
        pad.fill(0);
        at += n;
    }
    Ok(at)
}

// ── producers ────────────────────────────────────────────────────────────────

/// A directory-entry event: `name` inside directory `parent` (both backing
/// paths). `mask` carries IN_ISDIR for directory objects.
pub fn dirent(parent: &[u8], name: &[u8], mask: u32, cookie: u32) { dirent_id(parent, name, mask, cookie, None); }

/// `STATE` locked, the candidate (instance, wd) pairs for an event on the path with hash `h` / inode `id`, and room for a wake
/// key of each. The memory is taken without the lock. None: no watch cares.
fn candidates(h: u64, id: Option<Id>) -> Option<(MutexGuard<'static, State>, Vec<(u32, i32)>, Vec<u64>)> {
    let (mut list, mut keys) = (Vec::new(), Vec::new());
    loop {
        let st = STATE.lock();
        let found = || {
            let by_i = id.into_iter().flat_map(|id| st.ix.by_ino.like(At { hash: ino_hash(id), inst: 0, wd: 0 }));
            st.ix.by_path.like(At { hash: h, inst: 0, wd: 0 }).chain(by_i).map(|(a, _)| (a.inst, a.wd))
        };
        let n = found().count();
        if n == 0 { return None; }
        if list.capacity() >= n && keys.capacity() >= n {
            list.extend(found());
            list.sort_unstable();
            list.dedup();
            return Some((st, list, keys));
        }
        drop(st);
        (list, keys) = (Vec::with_capacity(n), Vec::with_capacity(n)); // bounded: the watches on one inode
    }
}

/// Same, with the inode identity of a name-less (self) event: a watch matches
/// by (dev, ino) when it was made on a multiply-linked inode, by path otherwise.
pub fn dirent_id(parent: &[u8], name: &[u8], mask: u32, cookie: u32, id: Option<Id>) { dirent_of(parent, name, mask, cookie, id, false); }

/// `gone`: the file no longer has that name, which serves only to find the watches.
fn dirent_of(parent: &[u8], name: &[u8], mask: u32, cookie: u32, id: Option<Id>, gone: bool) {
    if !armed() { return; }
    if !name.is_empty() && FANM.load(Relaxed) != 0 && mask & (IN_CREATE | IN_DELETE | IN_MOVED_FROM | IN_MOVED_TO) != 0 {
        let mut full = parent.to_vec();
        if full != b"/" { full.push(b'/'); }
        full.extend_from_slice(name);
        fan_mount(&full, mask, true, false);
    }
    let parent = &*crate::own_path(parent);
    let h = fnv(parent);
    let by_i = id.is_some() && MULTI.load(Relaxed) != 0;
    if DIR_BLOOM[(h as usize) % BLOOM].load(Relaxed) == 0 && !by_i { return; }
    let is_self = name.is_empty();
    let pid = sched::tgid_of(sched::current_pid()) as u32;
    let Some((mut st, list, mut keys)) = candidates(h, if by_i { id } else { None }) else { return };
    {
        let st = &mut *st;
        for (inst, wd) in list {
            let i = match st.insts.get_mut(&inst) { Some(i) => i, None => continue };
            if mask & IN_MODIFY != 0 {
                if let Some(w) = i.watches.iter_mut().find(|w| w.wd == wd && w.ignore != 0 && !w.surv) { w.ignore = 0; }
            }
            let w = match i.watches.iter().find(|w| w.wd == wd) { Some(w) => w, None => continue };
            if w.mount { continue; }
            let hit = if is_self { (by_i && id == Some(w.ino) && w.ino != (0, 0)) || (!w.multi && w.path == parent) } else { w.isdir && w.path == parent };
            if !hit || w.mask & mask & IN_ALL_EVENTS == 0 { continue; }
            if i.fan {
                if mask & NO_FD != 0 && i.fid == 0 { continue; }
                if w.ignore & mask != 0 { continue; }
                if !is_self && i.watches.iter().any(|x| !x.mount && x.ignore & mask != 0 && is_joined(&x.path, parent, name)) { continue; }
                if mask & IN_ISDIR != 0 && w.mask & FAN_ONDIR == 0 { continue; }
                if !is_self && w.mask & FAN_ON_CHILD == 0 && mask & (IN_CREATE | IN_DELETE | IN_MOVED_FROM | IN_MOVED_TO) == 0 { continue; }
            }
            let oneshot = w.mask & IN_ONESHOT != 0;
            let wmask = w.mask;
            let (w_ino, w_gen) = (w.ino, w.gen);
            let wk = w.k();
            let changed = if i.fan {
                let (dir, name): (&[u8], &[u8]) = if gone && i.fid == 0 { (b"", b"") } else { (parent, name) };
                push_named(i, dir, name, Ev { n: Num::new(0, !is_self), gen: w_gen, wd, mask: mask & (FAN_EVENTS | FAN_FID_EVENTS | IN_ISDIR), cookie: pid, name: Vec::new(), ino: w_ino })
            } else {
                // Only fanotify says that what moved is a directory (Linux `inotify_handle_inode_event`).
                let mask = if mask & IN_MOVE_SELF != 0 { mask & !IN_ISDIR } else { mask & !NO_FD };
                push_named(i, b"", name, Ev { n: Num::new(0, false), gen: 0, wd, mask, cookie, name: Vec::new(), ino: (0, 0) })
            };
            if changed || oneshot { keys.push(key(inst)); }
            if oneshot {
                track(wmask, 0);
                i.watches.retain(|w| w.wd != wd);
                push(i, Ev { n: Num::new(0, false), gen: 0, wd, mask: IN_IGNORED, cookie: 0, name: Vec::new(), ino: (0, 0) });
                uc_adj(&mut st.uc, &i.charge, 0, -1);
                index_del(&mut st.ix, inst, wd, wk);
                st.nwatches -= 1;
                ARMED.fetch_sub(1, Relaxed);
            }
        }
    }
    drop(st);
    wake(&keys);
}

/// `path` (a directory, or a file whose last name and last open description
/// are gone) was removed: DELETE_SELF + IGNORED for every watch on it, and
/// the watches go away.
pub fn removed(path: &[u8], isdir: bool) { removed_id(path, isdir, None); }

pub fn removed_id(path: &[u8], isdir: bool, id: Option<Id>) {
    if !armed() { return; }
    let path = &*crate::own_path(path);
    let h = fnv(path);
    let by_i = id.is_some() && MULTI.load(Relaxed) != 0;
    if DIR_BLOOM[(h as usize) % BLOOM].load(Relaxed) == 0 && !by_i { return; }
    let pid = sched::tgid_of(sched::current_pid()) as u32;
    let Some((mut st, list, mut keys)) = candidates(h, if by_i { id } else { None }) else { return };
    {
        let st = &mut *st;
        for (inst, wd) in list {
            let i = match st.insts.get_mut(&inst) { Some(i) => i, None => continue };
            let p = match i.watches.iter().position(|w| w.wd == wd && !w.mount
                && ((by_i && id == Some(w.ino) && w.ino != (0, 0)) || (!w.multi && w.path == path))) { Some(p) => p, None => continue };
            let w = i.watches.remove(p);
            track(w.mask, 0);
            let ifan = i.fan;
            // As with IN_MOVE_SELF only fanotify hears that it was a directory (Linux `inotify_handle_inode_event`).
            if w.mask & IN_DELETE_SELF != 0 { push_named(i, if ifan { path } else { b"" }, b"", Ev { n: Num::new(0, false), gen: w.gen, wd, mask: IN_DELETE_SELF | if isdir && ifan { IN_ISDIR } else { 0 }, cookie: if ifan { pid } else { 0 }, name: Vec::new(), ino: w.ino }); }
            push(i, Ev { n: Num::new(0, false), gen: 0, wd, mask: IN_IGNORED, cookie: 0, name: Vec::new(), ino: (0, 0) });
            keys.push(key(inst));
            uc_adj(&mut st.uc, &i.charge, 0, -1);
            index_del(&mut st.ix, inst, wd, w.k());
            st.nwatches -= 1;
            ARMED.fetch_sub(1, Relaxed);
        }
    }
    drop(st);
    wake(&keys);
}

/// A rename of `old` to `new` (`exchange`: and of `new` to `old`).
#[derive(Clone, Copy)]
struct Move<'a> { old: &'a [u8], new: &'a [u8], exchange: bool }
impl<'a> Move<'a> {
    /// The two parts of the path that `p` has then; None when it does not move.
    fn of<'p>(&self, p: &'p [u8]) -> Option<(&'a [u8], &'p [u8])> {
        let to = |from: &[u8], to: &'a [u8]| p.strip_prefix(from).filter(|r| r.is_empty() || r[0] == b'/').map(|r| (to, r));
        to(self.old, self.new).or_else(|| if self.exchange { to(self.new, self.old) } else { None })
    }
    /// Move all paths of a table in one hold of its lock. `walk` calls its argument for each path, always in the same order; what
    /// comes back takes its place. `make(n)`, called without the lock, makes an empty path with room for `n` bytes; when it cannot,
    /// nothing has moved and the result is false.
    fn all<G, T>(&self, lock: impl Fn() -> G, walk: impl Fn(&mut G, &mut dyn FnMut(&[u8]) -> Option<T>), make: impl Fn(usize) -> Option<T>, text: impl Fn(&mut T) -> &mut Vec<u8>) -> bool {
        let len = |p: &[u8]| self.of(p).map(|(a, b)| a.len() + b.len());
        let mut made: Long<T> = Long::with_room(0);
        loop {
            let mut g = lock();
            // Does what was made still fit?
            let (mut n, mut fits) = (0, true);
            {
                let mut have = made.iter_mut();
                walk(&mut g, &mut |p| { if let Some(l) = len(p) { n += 1; fits &= have.next().is_some_and(|v| text(v).capacity() >= l); } None });
            }
            if n == 0 { return true; }
            if fits {
                let mut have = made.into_iter();
                walk(&mut g, &mut |p| {
                    let (a, b) = self.of(p)?;
                    let mut t = have.next()?;
                    let v = text(&mut t);
                    v.extend_from_slice(a);
                    v.extend_from_slice(b);
                    Some(t)
                });
                return true;
            }
            drop(g);
            let lens = room::gather(
                || core::cell::RefCell::new(lock()),
                |g| { let mut n = 0; walk(&mut g.borrow_mut(), &mut |p| { n += len(p).is_some() as usize; None }); n },
                |g, l| walk(g.get_mut(), &mut |p| { if let Some(n) = len(p) { l.push(n); } None }));
            let Some(m) = lens.iter().map(|&n| make(n)).collect() else { return false };
            made = m;
        }
    }
}

/// Counts the renames, each before it goes through the notes: a note that is put in after that sees another number.
static RENAMES: AtomicU32 = AtomicU32::new(0);
/// The number of renames so far. None while there is no watch: nobody counts them then.
pub fn renames() -> Option<u32> { if armed() { Some(RENAMES.load(SeqCst)) } else { None } }
/// The last renames, each with its number, for [`moved_since`].
struct Moved { n: u32, old: Vec<u8>, new: Vec<u8>, exchange: bool }
struct Last([Option<Moved>; 8]);
static LAST: Mutex<Last> = Mutex::new(Last([const { None }; 8]));
impl Last {
    /// What the place held before is for the caller to free, without the lock.
    fn put(&mut self, m: Moved) -> Option<Moved> { let i = m.n as usize % self.0.len(); self.0[i].replace(m) }
    /// The name that `name` has after the renames that came after number `since`, up to `now`. None: the same one, or some of
    /// those renames are no longer here, or there is no memory (it is asked for under the lock).
    fn follow(&self, name: &[u8], since: u32, now: u32) -> Option<Vec<u8>> {
        let count = now.wrapping_sub(since);
        if count as usize > self.0.len() { return None; }
        let mut at: Option<Vec<u8>> = None;
        for k in 1..=count {
            let n = since.wrapping_add(k);
            let m = self.0[n as usize % self.0.len()].as_ref().filter(|m| m.n == n)?;
            let p = at.as_deref().unwrap_or(name);
            let Some((a, b)) = (Move { old: &m.old, new: &m.new, exchange: m.exchange }).of(p) else { continue };
            let mut v = Vec::new();
            v.try_reserve_exact(a.len() + b.len()).ok()?;
            v.extend_from_slice(a);
            v.extend_from_slice(b);
            at = Some(v);
        }
        at.filter(|p| p != name)
    }
}
/// The name that `name` got by the renames since `renames()` was `since`, up to when it was `now`. None: the same one, or not known.
pub fn moved_since(name: &[u8], since: u32, now: u32) -> Option<Vec<u8>> {
    let name = &*crate::own_path(name);
    LAST.lock().follow(name, since, now)
}
/// Count a rename, and remember it while somebody watches. (Without memory it is only counted.)
fn count_rename(old: &[u8], new: &[u8], exchange: bool) {
    let names = if armed() { room::copy(old).and_then(|o| Ok((o, room::copy(new)?))).ok() } else { None };
    let mut last = LAST.lock();
    let n = RENAMES.load(SeqCst).wrapping_add(1);
    let was = names.and_then(|(old, new)| last.put(Moved { n, old, new, exchange }));
    RENAMES.store(n, SeqCst);
    drop(last);
    drop(was);
}

/// `old` (a file or directory) was renamed to `new`: every watch on it or
/// below it keeps following (design §2.2), and so do the open-file notes.
/// `exchange`: `new` became `old` in the same step.
pub fn renamed(old: &[u8], new: &[u8], exchange: bool) {
    let (old, new) = (&*crate::own_path(old), &*crate::own_path(new));
    count_rename(old, new, exchange);
    notes_renamed(old, new, exchange);
    if !armed() { return; }
    let watches = |st: &mut MutexGuard<'static, State>, f: &mut dyn FnMut(&[u8]) -> Option<Vec<u8>>| {
        let st = &mut **st;
        for (&inst, i) in st.insts.iter_mut() {
            for w in i.watches.iter_mut() {
                let Some(p) = f(&w.path) else { continue };
                let h = fnv(&p);
                index_move(&mut st.ix, inst, w.wd, w.hash, h);
                (w.path, w.hash) = (p, h);
            }
        }
    };
    Move { old, new, exchange }.all(|| STATE.lock(), watches, |n| Some(Vec::with_capacity(n)), |v| v); // bounded: PATH_MAX
}


/// The files that had the name `path` when `at` ([`stamp`]) was taken have lost it (`below`: with all names below it, at an unmount).
/// Their queued events, and those still to come from their open descriptions, must not lead to the next file of that name.
pub fn names_gone(path: &[u8], below: bool, at: u64) {
    let own = &*crate::own_path(path);
    let under = |p: &[u8], top: &[u8]| p.strip_prefix(top).is_some_and(|r| r.is_empty() || below && r[0] == b'/');
    let hit = |p: &[u8]| under(p, own) || under(p, path);
    // Also while there is no group: the close may come after one was made.
    NOTES.lock().each_mut(|_, n| if n.n < at && hit(&n.path) { n.gone = true; });
    if FANFD.load(Relaxed) == 0 { return; }
    // An open in the VFS's own tmpfs asks again when the name has got another file: its question is about the name.
    let again = if crate::builtin_tmpfs_path(path) { FAN_OPEN_PERM | FAN_OPEN_EXEC_PERM } else { 0 };
    let hashes = [fnv(own), fnv(path)];
    let mut st = STATE.lock();
    for (_, i) in st.insts.iter_mut().filter(|(_, i)| i.fan && i.fid == 0 && hashes.iter().any(|&h| i.seen.may(h))) {
        for e in i.queue.iter_mut() { if e.n.get() < at && e.mask & again == 0 && hit(&e.name) { e.name = Vec::new(); } }
    }
}

/// The queued events from before `at` ([`stamp`]) follow the rename of `old` to `new` ([`renamed`]). Without memory for the new names
/// they lose their names, as in [`names_gone`].
pub fn queued_renamed(old: &[u8], new: &[u8], exchange: bool, at: u64) {
    if FANFD.load(Relaxed) == 0 { return; }
    let go = |old: &[u8], new: &[u8]| {
        let (ho, hn) = (fnv(old), fnv(new));
        let names = |st: &mut MutexGuard<'static, State>, f: &mut dyn FnMut(&[u8]) -> Option<Vec<u8>>| {
            for (_, i) in st.insts.iter_mut().filter(|(_, i)| i.fan && i.fid == 0 && (i.seen.may(ho) || exchange && i.seen.may(hn))) {
                for e in i.queue.iter_mut().filter(|e| e.n.get() < at) { if let Some(p) = f(&e.name) { i.seen.add(&p); e.name = p; } }
            }
        };
        let m = Move { old, new, exchange };
        let room = |n| { let mut v = Vec::new(); v.try_reserve_exact(n).ok()?; Some(v) };
        if !m.all(|| STATE.lock(), names, room, |v| v) { names(&mut STATE.lock(), &mut |p| m.of(p).map(|_| Vec::new())); }
    };
    // An event has the name it came by, which can be another one than the volume's own.
    let (o, n) = (&*crate::own_path(old), &*crate::own_path(new));
    go(o, n);
    if o != old && n != new { go(old, new); }
}

/// Something was mounted on `at`: the names from there on lead into it now, not to the files that had them.
pub fn mounted_over(at: &[u8]) { if armed() { names_gone(at, true, stamp()); } }

/// Directory component split: ("/a/b/c") -> ("/a/b", "c"); None for "/".
fn split(path: &[u8]) -> Option<(&[u8], &[u8])> {
    if path.len() < 2 { return None; }
    let i = path.iter().rposition(|&b| b == b'/')?;
    Some((if i == 0 { &path[..1] } else { &path[..i] }, &path[i + 1..]))
}

fn bloom_hit(h: u64) -> bool { DIR_BLOOM[(h as usize) % BLOOM].load(Relaxed) != 0 }

/// True if some watch may be on `path` itself or on its parent directory.
pub fn may_watch(path: &[u8]) -> bool {
    if !armed() { return false; }
    let path = &*crate::own_path(path);
    if MULTI.load(Relaxed) != 0 || FANM.load(Relaxed) != 0 { return true; }
    if bloom_hit(fnv(path)) { return true; }
    split(path).map_or(false, |(p, _)| bloom_hit(fnv(p)))
}

/// Is there a watch made on the name `path` or on its parent directory? (`may_watch` is the cheap test before it.)
pub fn on_name(path: &[u8]) -> bool {
    if !armed() { return false; }
    let path = &*crate::own_path(path);
    let on = |p: &[u8]| {
        let hash = fnv(p);
        bloom_hit(hash) && STATE.lock().ix.by_path.like(At { hash, inst: 0, wd: 0 }).next().is_some()
    };
    on(path) || split(path).is_some_and(|(p, _)| on(p))
}

/// An inode event on `path`: the watch on the object itself (no name) and the
/// watch on its parent directory (with the name). `mask` carries IN_ISDIR for
/// directories.
pub fn inode(path: &[u8], mask: u32) {
    if !armed() { return; }
    let id = if MULTI.load(Relaxed) != 0 { crate::inotify_id(path) } else { None };
    inode_id(path, id, mask);
}

/// Same, with the inode identity already resolved (it cannot be once the name
/// is gone).
pub fn inode_id(path: &[u8], id: Option<Id>, mask: u32) { inode_of(path, id, mask, false); }

/// `gone` as in [`dirent_of`].
fn inode_of(path: &[u8], id: Option<Id>, mask: u32, gone: bool) {
    if !armed() { return; }
    let no_fd = mask & (IN_OPEN | IN_ISDIR) == IN_OPEN && FANFD.load(Relaxed) != 0 && crate::is_special(path);
    let mask = if no_fd { mask | NO_FD } else { mask };
    dirent_of(path, b"", mask, 0, id, gone);
    if let Some((par, name)) = split(path) { dirent_of(par, name, mask, 0, None, gone); }
    if FANM.load(Relaxed) != 0 { fan_mount(path, mask, false, gone); }
}

/// The superblock/mount whose backing root is `prefix` went away: UNMOUNT +
/// IGNORED for every watch on or below it, and those watches die.
pub fn unmounted(prefix: &[u8]) {
    if !armed() { return; }
    names_gone(prefix, true, stamp());
    let below = |w: &Watch| w.path.strip_prefix(prefix).is_some_and(|r| r.is_empty() || r[0] == b'/');
    // One instance at a time, so that no list of them is needed.
    let mut last = 0;
    while let Some(inst) = unmounted_next(last, &below) {
        wake(&[key(inst)]);
        last = inst;
    }
}
/// [`unmounted`] for the first instance after `last` that has such a watch; its number.
fn unmounted_next(last: u32, below: &impl Fn(&Watch) -> bool) -> Option<u32> {
    let mut st = STATE.lock();
    let st = &mut *st;
    let (&inst, i) = st.insts.range_mut(last + 1..).find(|(_, i)| i.watches.iter().any(below))?;
    while let Some(p) = i.watches.iter().position(below) {
        let w = i.watches.remove(p);
        track(w.mask, 0);
        for mask in [IN_UNMOUNT, IN_IGNORED] { push(i, Ev { n: Num::new(0, false), gen: 0, wd: w.wd, mask, cookie: 0, name: Vec::new(), ino: (0, 0) }); }
        uc_adj(&mut st.uc, &i.charge, 0, -1);
        index_del(&mut st.ix, inst, w.wd, w.k());
        st.nwatches -= 1;
        ARMED.fetch_sub(1, Relaxed);
    }
    Some(inst)
}

// ── open-file notes (design §2.3, path-keyed) ────────────────────────────────

/// What an armed open file description remembers: the backing path it was
/// opened by (kept current across renames), for MODIFY/CLOSE/ACCESS events.
/// `n`: from [`STAMP`]; `gone`: the name now belongs to another file, or to none ([`names_gone`]).
struct Note { n: u64, gone: bool, path: Arc<Vec<u8>>, id: Id, hash: u64, phash: u64, writable: bool, isdir: bool, unlinked: bool }
static NOTES: Mutex<mm::hmap::HMap<u32, Note, 256>> = Mutex::new(mm::hmap::HMap::new());

/// Without memory there is no note. The next read or write asks for the path again (`note_event` is false), but nothing can tell
/// of the close, or of the removal at the last close: those events are lost, and
/// the watches that would have heard of them get an IN_Q_OVERFLOW instead ([`lost`]).
pub fn note_set(ofd: u32, path: &[u8], id: Id, writable: bool, isdir: bool) {
    let path = &*crate::own_path(path);
    let hash = fnv(path);
    let phash = split(path).map_or(0, |(p, _)| fnv(p));
    // An entry that is there is changed in place (that its file was removed stays), a new one is made before the lock.
    let noted = fscore::room::copy(path).and_then(fscore::room::arc).is_ok_and(|path| {
        let mut note = Note { n: STAMP.fetch_add(1, SeqCst), gone: false, path, id, hash, phash, writable, isdir, unlinked: false };
        let there = NOTES.lock().get_mut(ofd).map(|n| { note.unlinked = n.unlinked; note.gone = n.gone && n.path == note.path; core::mem::swap(n, &mut note); }).is_some();
        there || mm::hmap::try_put(&NOTES, ofd, note).is_ok()
    });
    if !noted { lost(path, id, IN_DELETE_SELF | if writable { IN_CLOSE_WRITE } else { IN_CLOSE_NOWRITE }); }
}

/// Emit `mask` for the description's file. False if it has no note yet.
pub fn note_event(ofd: u32, mask: u32) -> bool {
    let path = {
        let n = NOTES.lock();
        let Some(note) = n.get(ofd) else { return false };
        if MULTI.load(Relaxed) == 0 && FANM.load(Relaxed) == 0
            && !(bloom_hit(note.hash) || (note.phash != 0 && bloom_hit(note.phash))) { return true; }
        (note.path.clone(), if note.isdir { IN_ISDIR } else { 0 }, note.id, note.gone)
    };
    inode_of(&path.0, if path.2 != (0, 0) { Some(path.2) } else { None }, mask | path.1, path.3);
    true
}

/// `path` was unlinked: mark the open descriptions on it. True if any is open
/// (DELETE_SELF then waits for the last close).
pub fn note_unlink(path: &[u8], id: Option<Id>) -> bool {
    let path = &*crate::own_path(path);
    let mut any = false;
    NOTES.lock().each_mut(|_, n| {
        if (n.path[..] == *path || (id.is_some() && id == Some(n.id))) && !n.unlinked { n.unlinked = true; any = true; }
    });
    any
}

fn notes_renamed(old: &[u8], new: &[u8], exchange: bool) {
    let notes = |ns: &mut MutexGuard<'static, HMap<u32, Note, 256>>, f: &mut dyn FnMut(&[u8]) -> Option<Arc<Vec<u8>>>| ns.each_mut(|_, n| {
        let Some(p) = f(&n.path) else { return };
        n.hash = fnv(&p);
        n.phash = split(&p).map_or(0, |(p, _)| fnv(p));
        n.path = p;
    });
    // Nobody else has a path that was just made.
    Move { old, new, exchange }.all(|| NOTES.lock(), notes, |n| Some(Arc::new(Vec::with_capacity(n))), |p| Arc::get_mut(p).unwrap()); // bounded: PATH_MAX
}

/// Last reference to description `ofd` is gone: CLOSE event, and DELETE_SELF
/// if its file was unlinked while open and nothing else holds it.
pub fn note_closed(ofd: u32) {
    let (note, still) = {
        let mut ns = NOTES.lock();
        let Some(note) = ns.remove(ofd) else { return };
        // Only a removed file needs to know, and the search visits every chain of the map.
        let still = note.unlinked && ns.values().any(|o| (o.path == note.path || (o.id != (0, 0) && o.id == note.id)) && o.unlinked);
        (note, still)
    };
    let d = if note.isdir { IN_ISDIR } else { 0 };
    let id = if note.id != (0, 0) { Some(note.id) } else { None };
    inode_of(&note.path, id, d | if note.writable { IN_CLOSE_WRITE } else { IN_CLOSE_NOWRITE }, note.gone);
    if note.unlinked && !still { removed_id(&note.path, note.isdir, id); }
}


// ── fanotify permission events ───────────────────────────────────────────────

/// Wait key of the opener blocked on a verdict of group `inst`.
fn pkey(inst: u32) -> u64 { sched::poll_key(sched::poll_class::INOTIFY, inst | 0x8000_0000) }

/// Ask every permission group marking `path` (an inode mark on it, a
/// directory mark with ON_CHILD on its parent, or a covering mount mark)
/// whether the access `mask` (FAN_OPEN_PERM / FAN_ACCESS_PERM) may proceed.
/// Blocks the caller until each verdict arrives; a group that closes, or
/// stays silent for `PERM_TIMEOUT_NS`, allows. A group whose event finds no memory
/// refuses at once with EPERM, as on Linux. The group's own thread group
/// never waits on it (Linux gives the listener's event fds FMODE_NONOTIFY;
/// here the whole listener process is exempt, which can never deadlock).
/// `before` runs once, without a lock, when there is somebody to ask and before anybody is: its error ends the call.
pub fn fan_perm(path: &[u8], mask: u32, isdir: bool, before: &mut dyn FnMut() -> i32) -> i32 {
    if !perm_watched() { return 0; }
    let pid = sched::tgid_of(sched::current_pid()) as u32;
    let (root, dev) = crate::fan_mount_of(path);
    let own = crate::own_path(path);
    let parent = split(&own).map(|(p, _)| p);
    // An inode mark is on the file, whichever of its names it was made by. (Looked up before the lock, and only when a watched
    // file has several names.)
    let id = if !isdir && multi_watched() { let _root = crate::root_cred_guard(); crate::inotify_id(path).unwrap_or((0, 0)) } else { (0, 0) };
    let on_file = |w: &Watch| w.path == *own || (id != (0, 0) && w.ino == id);
    let ask = room::gather(|| STATE.lock(), |st| st.insts.len(), |st, ask| {
        for (&inst, i) in st.insts.iter() {
            if !i.perm || i.owner == pid { continue; }
            if i.watches.iter().any(|w| !w.mount && on_file(w) && w.ignore & mask != 0) { continue; }
            let hit = i.watches.iter().any(|w| {
                if w.mask & mask == 0 || w.ignore & mask != 0 { return false; }
                if isdir && w.mask & FAN_ONDIR == 0 { return false; }
                if w.mount { return mnt_match(w, &root, dev); }
                on_file(w) || (w.isdir && w.mask & FAN_ON_CHILD != 0 && parent == Some(&w.path[..]))
            });
            if hit { ask.push(inst); }
        }
    });
    // (See `NO_FD`.)
    if ask.iter().next().is_none() || !isdir && crate::is_special(path) { return 0; }
    let r = before();
    if r != 0 { return r; }
    let mut waits: Vec<(u32, u32, Arc<AtomicI32>)> = Vec::with_capacity(ask.iter().count()); // bounded: the groups
    for inst in ask {
        match perm_queue(inst, path, (mask & FAN_PERM) | if isdir { IN_ISDIR } else { 0 }, pid) {
            Ok(Some((id, v))) => waits.push((inst, id, v)),
            Ok(None) => {} // the group is gone
            Err(()) => { for (inst, id, _) in waits { perm_drop(inst, id); } return -1; }
        }
    }
    if waits.is_empty() { return 0; }
    for &(inst, ..) in &waits { sched::wake_poll_key(key(inst)); }
    let mut rc = 0;
    for (inst, id, v) in waits { let e = perm_wait(inst, id, &v); if e != 0 && rc == 0 { rc = e; } }
    rc
}

/// Queue a permission event of `inst`: the id of the decision to wait for and the decision, None when the group is gone, Err without memory. The memory
/// is taken without the lock. One slot more than needed stays free for an overflow event.
fn perm_queue(inst: u32, path: &[u8], mask: u32, pid: u32) -> Result<Option<(u32, Arc<AtomicI32>)>, ()> {
    let name = room::copy(path).map_err(|_| ())?;
    let verdict = room::arc(AtomicI32::new(0)).map_err(|_| ())?;
    let (mut queue, mut pend) = (VecDeque::new(), Vec::new());
    loop {
        let mut st = STATE.lock();
        let Some(i) = st.insts.get_mut(&inst) else { return Ok(None) };
        let want = i.queue.len() + 2;
        if i.queue.capacity() < want && queue.capacity() >= want { queue.append(&mut i.queue); core::mem::swap(&mut queue, &mut i.queue); }
        if i.queue.capacity() >= want && fscore::room::fits(&mut i.pend, &mut pend, 1) {
            let id = loop { let c = PERM_ID.fetch_add(1, Relaxed) & 0x7fff_ffff; if c != 0 { break c; } };
            i.pend.push(Pend { id, fd: -1, verdict: verdict.clone() });
            enqueue(i, Ev { n: Num::new(STAMP.fetch_add(1, SeqCst), false), gen: 0, wd: -(id as i32), mask, cookie: pid, name, ino: (0, 0) });
            i.bytes += 24;
            return Ok(Some((id, verdict)));
        }
        let np = i.pend.len() + 1;
        drop(st);
        queue = VecDeque::from(fscore::room::grown(want).map_err(|_| ())?);
        pend = fscore::room::grown(np).map_err(|_| ())?;
    }
}

/// Verdict of one pending event, once decided. One that has no answer when the group is gone or the event dropped is allowed.
fn perm_poll(inst: u32, id: u32, verdict: &AtomicI32) -> Option<i32> {
    let mut st = STATE.lock();
    let v = verdict.load(Relaxed);
    let pend = st.insts.get_mut(&inst).and_then(|i| { let p = i.pend.iter().position(|e| e.id == id)?; Some((i, p)) });
    if let Some((i, p)) = pend {
        if v == 0 { return None; }
        i.pend.remove(p);
    }
    Some(v.min(0))
}

fn perm_drop(inst: u32, id: u32) {
    let mut st = STATE.lock();
    if let Some(i) = st.insts.get_mut(&inst) {
        i.pend.retain(|e| e.id != id);
        if let Some(p) = i.queue.iter().position(|e| e.wd == -(id as i32) && e.mask & FAN_PERM != 0) { i.queue.remove(p); i.heads += 1; i.bytes = i.bytes.saturating_sub(24); }
    }
}

fn perm_wait(inst: u32, id: u32, verdict: &AtomicI32) -> i32 {
    let deadline = sched::monotonic_ns() + PERM_TIMEOUT_NS;
    let k = pkey(inst);
    loop {
        if let Some(v) = perm_poll(inst, id, verdict) { return v; }
        let now = sched::monotonic_ns();
        if now >= deadline { perm_drop(inst, id); return 0; }
        sched::block_on_poll_prepare_tag(deadline, &sched::PollTag::keyed(&[k], 0));
        if let Some(v) = perm_poll(inst, id, verdict) { sched::block_on_poll_cancel(); return v; }
        // Only a kill ends the wait early, as on Linux.
        if sched::signal::fatal_signal_pending() { sched::block_on_poll_cancel(); perm_drop(inst, id); return -4; }
        sched::block_on_poll_commit();
    }
}

/// The reader opened event fd `fd` (>= 0) for permission event `id`. One that gets no fd cannot be answered: [`fan_refuse`].
pub fn fan_bind(inst: u32, id: u32, fd: i32) {
    if let Some(e) = STATE.lock().insts.get_mut(&inst).and_then(|i| i.pend.iter_mut().find(|e| e.id == id)) { e.fd = fd; }
}

/// The reader did not get permission event `id`: refused with EPERM, unless it is answered already.
pub fn fan_refuse(inst: u32, id: u32) {
    if let Some(e) = STATE.lock().insts.get(&inst).and_then(|i| i.pend.iter().find(|e| e.id == id)) {
        if e.verdict.load(Relaxed) == 0 { e.verdict.store(-1, Relaxed); }
    }
    sched::wake_poll_key(pkey(inst));
}

/// The errnos a FAN_DENY can carry, as on Linux: EPERM, EIO, EAGAIN, EBUSY, ETXTBSY, ENOSPC, EDQUOT.
const DENY_ERRNOS: [i32; 7] = [1, 5, 11, 16, 26, 28, 122];

/// write(group, struct fanotify_response { s32 fd; u32 response }). An errno needs FAN_DENY and a group of FAN_CLASS_PRE_CONTENT.
pub fn fan_verdict(inst: u32, fd: i32, response: u32) -> Result<(), i32> {
    let errno = ((response >> 24) & 0xff) as i32;
    let v = match response & 0x00ff_ffff & !0x10 { 1 => 1, 2 => 2, _ => return Err(-22) };
    if errno != 0 && (v != 2 || !DENY_ERRNOS.contains(&errno)) { return Err(-22); }
    {
        let mut st = STATE.lock();
        let i = st.insts.get_mut(&inst).ok_or(-22)?;
        if !i.perm || (errno != 0 && !i.pre) { return Err(-22); }
        let e = i.pend.iter_mut().find(|e| e.fd == fd && fd >= 0 && e.verdict.load(Relaxed) == 0).ok_or(-2)?;
        e.verdict.store(if v == 1 { 1 } else { -errno.max(1) }, Relaxed);
    }
    sched::wake_poll_key(pkey(inst));
    Ok(())
}

/// FAN_RENAME: one event per FID_NAME group with a directory mark on the old or
/// the new parent (or a filesystem mark covering either). The event name holds
/// `old NUL new`.
pub fn fan_rename(old: &[u8], new: &[u8], isdir: bool) {
    if !armed() { return; }
    let (oo, on) = (crate::own_path(old), crate::own_path(new));
    let (po, pn) = (split(&oo).map(|(p, _)| p), split(&on).map(|(p, _)| p));
    let (ro, dno) = crate::fan_mount_of(old);
    let (rn, dnn) = crate::fan_mount_of(new);
    let mut name = old.to_vec();
    name.push(0);
    name.extend_from_slice(new);
    let pid = sched::tgid_of(sched::current_pid()) as u32;
    each_inst(|i| {
        if !i.fan || i.fid & FAN_REPORT_NAME == 0 { return false; }
        let hit = i.watches.iter().any(|w| {
            if w.mask & FAN_RENAME == 0 || w.ignore & FAN_RENAME != 0 { return false; }
            if isdir && w.mask & FAN_ONDIR == 0 { return false; }
            if w.mount { return mnt_match(w, &ro, dno) || mnt_match(w, &rn, dnn); }
            w.isdir && (Some(&w.path[..]) == po || Some(&w.path[..]) == pn)
        });
        if !hit { return false; }
        let wd = i.watches.iter().find(|w| w.mask & FAN_RENAME != 0).map_or(0, |w| w.wd);
        push_named(i, &name, b"", Ev { n: Num::new(0, true), gen: 0, wd, mask: FAN_RENAME | if isdir { IN_ISDIR } else { 0 }, cookie: pid, name: Vec::new(), ino: (0, 0) })
    });
}

/// FAN_OPEN_EXEC (non-perm): execve of `path` reaches the marks that cover it.
pub fn fan_open_exec(path: &[u8]) {
    if !armed() { return; }
    let parent = split(path).map(|(p, _)| p);
    let (root, dev) = crate::fan_mount_of(path);
    let pid = sched::tgid_of(sched::current_pid()) as u32;
    // An inode mark is on the file, whichever of its names it was made by (as in `fan_perm`).
    let id = if multi_watched() { let _root = crate::root_cred_guard(); crate::inotify_id(path).unwrap_or((0, 0)) } else { (0, 0) };
    let on_file = |w: &Watch| w.path == path || (id != (0, 0) && w.ino == id);
    each_inst(|i| {
        if !i.fan || i.watches.iter().any(|w| !w.mount && on_file(w) && w.ignore & FAN_OPEN_EXEC != 0) { return false; }
        let wd = i.watches.iter().find(|w| {
            if w.mask & FAN_OPEN_EXEC == 0 || w.ignore & FAN_OPEN_EXEC != 0 { return false; }
            if w.mount { return mnt_match(w, &root, dev); }
            on_file(w) || (w.isdir && w.mask & FAN_ON_CHILD != 0 && parent == Some(&w.path[..]))
        }).map(|w| w.wd);
        let Some(wd) = wd else { return false };
        push_named(i, path, b"", Ev { n: Num::new(0, false), gen: 0, wd, mask: FAN_OPEN_EXEC, cookie: pid, name: Vec::new(), ino: (0, 0) })
    });
}

#[cfg(test)]
mod tests {
    /// A name that is compared with is the one an event gets.
    #[test]
    fn names() {
        use super::{is_joined, joined};
        for (dir, name, full) in [(&b"/a"[..], &b"b"[..], &b"/a/b"[..]), (b"/", b"b", b"/b"), (b"/a", b"", b"/a"), (b"", b"b", b"b"), (b"", b"", b"")] {
            assert_eq!(joined(dir, name).as_deref(), Some(full));
            assert!(is_joined(full, dir, name));
            assert!(!is_joined(b"/a/c", dir, name) && !is_joined(b"/ab", dir, name));
        }
    }

    /// A queue may have the names that were put in, and each directory above them, until it is empty.
    #[test]
    fn seen_names() {
        use super::*;
        let mut s = Seen::new();
        let may = |s: &Seen, p: &[u8]| s.may(fnv(p));
        assert!(!may(&s, b"/a/b/c"));
        s.add(b"/a/b/c");
        s.add(b"");
        for p in [&b"/a"[..], b"/a/b", b"/a/b/c"] { assert!(may(&s, p)); }
        for p in [&b"/a/b/c/d"[..], b"/a/c", b"/b", b"/", b"/a/", b""] { assert!(!may(&s, p)); }
        s.clear();
        assert!(!may(&s, b"/a") && !may(&s, b"/a/b/c"));
        let mut none = Seen::none();
        none.add(b"/a");
        assert!(may(&none, b"/b"));
    }

    /// The queues of the watches that an event would have reached say once that it is lost.
    #[test]
    fn lost_events() {
        use super::*;
        let watch = |path: &[u8], ino: Id, isdir: bool, mount: bool| Watch { gen: 0, wd: 1, mask: IN_CLOSE_WRITE, ignore: 0, surv: false, ino, isdir, multi: false, mount, fs: false, dev: 7, path: path.to_vec(), hash: 0 };
        let hit = |w: &Watch| hears(w, b"/d/f", Some(b"/d"), (1, 2), Some(7));
        assert!(hit(&watch(b"/d/f", (0, 0), false, false)) && hit(&watch(b"/d", (0, 0), true, false)));
        assert!(hit(&watch(b"/other", (1, 2), false, false)) && hit(&watch(b"/", (0, 0), true, true)));
        assert!(!hit(&watch(b"/d/g", (1, 3), false, false)) && !hit(&watch(b"/", (0, 0), true, false)));
        assert!(!hears(&watch(b"/", (0, 0), true, true), b"/d/f", Some(b"/d"), (1, 2), Some(8)));
        let mut i = Instance { seen: Seen::none(), over: false, heads: 0, fid: 0, fan: false, perm: false, pre: false, owner: 0, pend: Vec::new(), evflags: 0, next_wd: 1, queue: VecDeque::with_capacity(2), bytes: 0, seq: 0, watches: Vec::new(), charge: Vec::new() };
        assert!(overflow(&mut i) && !overflow(&mut i));
        assert_eq!((i.queue.len(), i.queue[0].mask, i.queue[0].wd), (1, IN_Q_OVERFLOW, -1));
    }

    /// Renames move the paths that lie below, both ways in an exchange, and ask for memory only without the lock.
    #[test]
    fn moves() {
        use super::*;
        let none = Move { old: b"/a", new: b"/b", exchange: false }.all(|| (), |_, f| { assert!(f(b"/a/x").is_none()); }, |_| None, |v: &mut Vec<u8>| v);
        assert!(!none); // no memory
        let t: Mutex<Vec<Vec<u8>>> = Mutex::new([&b"/a"[..], b"/a/x", b"/ab", b"/b/y", b"/c"].iter().map(|p| p.to_vec()).collect());
        let mv = |old: &[u8], new: &[u8], exchange: bool| {
            let walk = |g: &mut MutexGuard<'_, Vec<Vec<u8>>>, f: &mut dyn FnMut(&[u8]) -> Option<Vec<u8>>| for p in g.iter_mut() { if let Some(n) = f(p) { *p = n; } };
            Move { old, new, exchange }.all(|| t.lock(), walk, |n| { assert!(t.try_lock().is_some()); Some(Vec::with_capacity(n)) }, |v| v);
            t.lock().iter().map(|p| core::str::from_utf8(p).unwrap().into()).collect::<Vec<alloc::string::String>>()
        };
        assert_eq!(mv(b"/a", b"/longer", false), ["/longer", "/longer/x", "/ab", "/b/y", "/c"]);
        assert_eq!(mv(b"/longer", b"/b", true), ["/b", "/b/x", "/ab", "/longer/y", "/c"]);
        assert_eq!(mv(b"/none", b"/z", false), ["/b", "/b/x", "/ab", "/longer/y", "/c"]);
    }

    /// A name follows the renames that came after it was read, across the wrap of their number, as long as all are remembered.
    #[test]
    fn follows() {
        use super::*;
        let mut l = Last([const { None }; 8]);
        let put = |l: &mut Last, n, old: &[u8], new: &[u8], exchange| { l.put(Moved { n, old: old.to_vec(), new: new.to_vec(), exchange }); };
        put(&mut l, u32::MAX, b"/s/f", b"/r/f", false);
        put(&mut l, 0, b"/r", b"/q", false);
        put(&mut l, 1, b"/q/f", b"/s/f", true);
        let to = |l: &Last, name: &[u8], since, now| l.follow(name, since, now).map(|p| alloc::string::String::from_utf8(p).unwrap());
        assert_eq!(to(&l, b"/s/f", u32::MAX - 1, u32::MAX).as_deref(), Some("/r/f"));
        assert_eq!(to(&l, b"/s/f", u32::MAX - 1, 0).as_deref(), Some("/q/f"));
        assert_eq!(to(&l, b"/s/f", u32::MAX - 1, 1), None); // back again
        assert_eq!(to(&l, b"/s/f", 0, 1).as_deref(), Some("/q/f"));
        assert_eq!(to(&l, b"/s/f", 1, 1), None);
        assert_eq!(to(&l, b"/s/fg", u32::MAX - 1, 1), None);
        // One that was not remembered, and more than there is room for.
        assert_eq!(to(&l, b"/q/f", 0, 2), None);
        for n in 2..9 { put(&mut l, n, b"/x", b"/y", false); }
        assert_eq!((to(&l, b"/q/f", 0, 8).as_deref(), to(&l, b"/s/f", u32::MAX, 8)), (Some("/s/f"), None));
    }

    /// The index entry of a watch goes along, and the hash of an inode finds its watches.
    #[test]
    fn index() {
        use super::*;
        let mut ix = Index { by_path: HMap::new(), by_ino: HMap::new() };
        let k = |hash| Wk { hash, ino: (3, 4), multi: false, mount: false };
        for wd in 1..4 { index_add(&mut ix, spots().unwrap(), 9, wd, k(5)); }
        index_move(&mut ix, 9, 2, 5, 6);
        let at = |hash| At { hash, inst: 0, wd: 0 };
        assert_eq!((ix.by_path.like(at(5)).count(), ix.by_path.like(at(6)).count(), ix.by_ino.like(at(ino_hash((3, 4)))).count()), (2, 1, 3));
        for (wd, h) in [(1, 5), (2, 6), (3, 5)] { index_del(&mut ix, 9, wd, k(h)); }
        assert!(ix.by_path.is_empty() && ix.by_ino.is_empty());
    }

    #[test]
    fn numbers() {
        use super::next_number;
        assert_eq!(next_number(0, |_| false), 1);
        // One that was closed does not come back at once, and one in use is left out.
        assert_eq!(next_number(5, |n| n == 6), 7);
        // Neither 0 nor the top bit, also after the last one.
        assert_eq!(next_number(0x7fff_fffe, |_| false), 0x7fff_ffff);
        assert_eq!(next_number(0x7fff_ffff, |n| n < 3), 3);
    }
}
