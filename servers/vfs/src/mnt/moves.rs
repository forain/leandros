//! Rename of a directory with mounts below it. On Linux a mount stays on the directory it was made on, wherever that goes.
//! Mount points and roots are paths here, so the rename changes them in every namespace, after the filesystem has renamed.
//! In between, a path that was translated to a name below them would lead to the directory that the mount covers. So such a
//! rename has its names for itself while it runs, as on Linux the locks of the directories see to:
//!  1. [`begin`] enters the names into `ACTIVE`. Whoever translates a path notes it first ([`super::callctx_set`]) and then
//!     asks here ([`gate`]): one at the names waits for the end of the rename and is translated again.
//!  2. It waits for the calls that noted such a path before. EBUSY when they take longer than [`WAIT_NS`].
//!  3. The filesystem renames, [`Move::finish`] changes the tables, and the names are free.
//! Only namespaces with a mount at or below the names are concerned: in the others nothing can show that should not.

use super::*;
use core::sync::atomic::{fence, AtomicU64, AtomicUsize};
use sched::ksync::{must_finish_begin, must_finish_end};

/// `old` becomes `new` (backing paths).
pub struct Pair { pub old: Vec<u8>, pub new: Vec<u8> }
impl Pair {
    pub fn has(&self, p: &[u8]) -> bool { under(p, &self.old) || under(p, &self.new) }
    pub fn is(&self, p: &[u8]) -> bool { p == &self.old[..] || p == &self.new[..] }
    fn meets(&self, o: &Pair) -> bool {
        [&self.old, &self.new].iter().any(|x| [&o.old, &o.new].iter().any(|y| under(x, y) || under(y, x)))
    }
}

/// A rename that runs. `nss`, or `all`: the namespaces it concerns.
struct Active { id: u32, pid: u32, pairs: Arc<[Pair]>, exchange: bool, nss: Vec<NsId>, all: bool }
static ACTIVE: Mutex<Vec<Active>> = Mutex::new(Vec::new());
static ACTIVE_N: AtomicUsize = AtomicUsize::new(0);
static NEXT: AtomicU32 = AtomicU32::new(1);

const GENS: usize = 64;
static GEN: [AtomicU64; GENS] = [const { AtomicU64::new(0) }; GENS];
/// Counts the renames that concern namespace `ns`, when they begin and when they are done. A name looked up while this stayed
/// the same, and noted and let through by [`gate`] after that, is right until the note goes.
#[inline]
pub fn gen(ns: NsId) -> u64 { if ns == ANY { &GEN_ANY } else { &GEN[ns as usize % GENS] }.load(Ordering::SeqCst) }
static GEN_ANY: AtomicU64 = AtomicU64::new(0);
/// For [`gen`], [`gate`] and [`pass`]: whatever namespace a rename concerns. For a path that leads through another one than the
/// caller's (below `/proc/PID/root`, or below a descriptor from there).
pub const ANY: NsId = NsId::MAX;
fn bump(nss: &[NsId], all: bool) {
    GEN_ANY.fetch_add(1, Ordering::SeqCst);
    if all { for g in GEN.iter() { g.fetch_add(1, Ordering::SeqCst); } } else { for &n in nss { GEN[n as usize % GENS].fetch_add(1, Ordering::SeqCst); } }
}
/// How often a path is translated again before the call gives up with EBUSY. Each time a rename has to come in between.
pub const TRIES: u32 = 1000;
/// The names of a call are out of date (never seen by user space): translate them again.
pub const VFS_EMOVED: i32 = -4102;
const _: () = assert!(fscore::serve::VFS_ESHUT == VFS_EMOVED, "`handle` repeats an open for both");
/// The same for a path that only the kernel can translate again (it led through `/proc/PID/root`).
pub(crate) const VFS_EMOVED_FAR: i32 = -4103;

/// How long a rename waits for the calls that are at its names.
const WAIT_NS: u64 = 5_000_000_000;
/// Sleep a moment. EINTR when the process is to die.
pub fn pause() -> Result<(), i32> {
    if sched::signal::fatal_signal_pending() { return Err(-4); }
    sched::kthread::msleep(1);
    Ok(())
}

// ── Calls at the names ──────────────────────────────────────────────────────

/// The path a call noted. A noted buffer is a NUL-terminated path of the kernel that does not change and lives as long as the
/// note, which goes first: read it with the shard locked.
fn noted(n: &Noted) -> &[u8] {
    if n.c.ptr < 4096 || n.parked { return b""; }
    unsafe { core::ffi::CStr::from_ptr(n.c.ptr as *const _) }.to_bytes()
}
/// Does thread `pid` have a note at the names, besides that of the buffer `fresh`? Then the rename still waits for it.
fn holds(pid: u32, pairs: &[Pair], fresh: usize) -> bool {
    CALLCTX[pid as usize % CC_SHARDS].m.lock().get(Thread(pid)).map_or(false, |v| v.iter().any(|c| c.c.ptr != fresh && pairs.iter().any(|q| q.has(noted(c)))))
}
/// No rename waits for the paths that the calling thread noted so far: it is going to sleep, and does not use them any more, or
/// translates them again.
pub fn park() {
    let me = sched::current_pid();
    if let Some(v) = CALLCTX[me as usize % CC_SHARDS].m.lock().get_mut(Thread(me)) { for c in v.iter_mut() { c.parked = true; } }
}
/// Does a rename of another thread than `me` have `p` for itself in `ns`?
fn taken(me: u32, ns: NsId, p: &[u8], fresh: usize) -> bool {
    ACTIVE.lock().iter().any(|a| a.pid != me && (a.all || ns == ANY || a.nss.contains(&ns)) && a.pairs.iter().any(|q| q.has(p)) && !holds(me, &a.pairs, fresh))
}
#[cold]
fn wait_off(ns: NsId, p: &[u8], fresh: usize) -> Result<bool, i32> {
    let me = sched::current_pid();
    if !taken(me, ns, p, fresh) { return Ok(false); }
    // The rename may wait for another path of this call.
    park();
    loop {
        pause()?;
        if !taken(me, ns, p, fresh) { break; }
    }
    // Also when it failed: the notes hold nothing up now.
    bump(&[ns], false);
    Ok(true)
}
/// The calling thread has translated a path of `ns` to the backing path `p` and noted it with the buffer `fresh`. True: a
/// rename had the name for itself. It is done now, and the path must be translated again.
#[inline]
pub fn gate(ns: NsId, p: &[u8], fresh: usize) -> Result<bool, i32> {
    fence(Ordering::SeqCst); // the note is seen, or the rename is
    if ACTIVE_N.load(Ordering::SeqCst) == 0 { return Ok(false); }
    wait_off(ns, p, fresh)
}
/// The same for a component on the way, before it is looked at. (Without a note: a rename that begins right after this changes
/// [`gen`], and the walk is done again.) `VFS_EMOVED` instead of true.
#[inline]
pub fn pass(ns: NsId, p: &[u8]) -> Result<(), i32> {
    if ACTIVE_N.load(Ordering::SeqCst) != 0 && wait_off(ns, p, 0)? { return Err(VFS_EMOVED); }
    Ok(())
}

/// Is a call of another thread at the names?
fn calls_at(pairs: &[Pair]) -> bool {
    let me = sched::current_pid();
    CALLCTX.iter().any(|sh| sh.n.load(Ordering::SeqCst) != 0
        && sh.m.lock().iter().any(|(Thread(pid), v)| pid != me && v.iter().any(|c| pairs.iter().any(|q| q.has(noted(c))))))
}

// ── Paths ───────────────────────────────────────────────────────────────────

fn try_box(a: &[u8], b: &[u8]) -> Result<Box<[u8]>, i32> {
    let mut v = Vec::new();
    v.try_reserve_exact(a.len() + b.len()).map_err(|_| -12)?;
    v.extend_from_slice(a);
    v.extend_from_slice(b);
    Ok(v.into_boxed_slice())
}
fn try_push<T>(v: &mut Vec<T>, x: T) -> Result<(), i32> {
    v.try_reserve(1).map_err(|_| -12)?;
    v.push(x);
    Ok(())
}

/// Where `p` is after the rename; None: where it was.
pub(crate) fn place(pairs: &[Pair], exchange: bool, p: &[u8]) -> Result<Option<Box<[u8]>>, i32> {
    for q in pairs {
        if under(p, &q.old) { return try_box(&q.new, &p[q.old.len()..]).map(Some); }
        if exchange && under(p, &q.new) { return try_box(&q.old, &p[q.new.len()..]).map(Some); }
    }
    Ok(None)
}

/// The mount point `at` (a backing path) relative to its parent mount's root. One outside of that is kept as `/` + `at`:
/// no name leads there (`//` is in none), but the directory may come back.
fn rel(at: &[u8], root: &[u8]) -> Result<Box<[u8]>, i32> {
    if !under(at, root) { return try_box(b"/", at); }
    let r = if root == b"/" { at } else { &at[root.len()..] };
    try_box(if r.is_empty() { b"/" } else { r }, b"")
}
/// Is `mp` out of its parent mount (see [`rel`])?
#[inline]
pub(super) fn is_out(mp: &[u8]) -> bool { mp.len() > 1 && mp[1] == b'/' }

/// The two parts of the backing path of a mount point `mp` in a mount with the root `proot`.
fn at_parts<'a>(proot: &'a [u8], mp: &'a [u8]) -> (&'a [u8], &'a [u8]) {
    if is_out(mp) { (&mp[1..], b"") } else if mp == b"/" { (proot, b"") } else if proot == b"/" { (b"", mp) } else { (proot, mp) }
}
/// The parent of `t[i]`; `last` is where the previous one was.
fn parent_of(t: &[Mnt], i: usize, last: &mut usize) -> Option<usize> {
    if t[i].parent == 0 { return None; }
    if t.get(*last).map_or(true, |p| p.id != t[i].parent) { *last = t.iter().position(|p| p.id == t[i].parent)?; }
    Some(*last)
}
/// `buf` = the backing path of the mount point of `t[i]`; returns the index of its parent. None: a root has none.
fn at_of(t: &[Mnt], i: usize, last: &mut usize, buf: &mut Vec<u8>) -> Result<Option<usize>, i32> {
    buf.clear();
    let Some(p) = parent_of(t, i, last) else { return Ok(None) };
    let (a, b) = at_parts(&t[p].root, &t[i].mp);
    buf.try_reserve(a.len() + b.len()).map_err(|_| -12)?;
    buf.extend_from_slice(a);
    buf.extend_from_slice(b);
    Ok(Some(p))
}

// ── Symlinks in the paths of namespace 0 ────────────────────────────────────

/// The last name of `p`.
pub fn last(p: &[u8]) -> &[u8] { &p[p.iter().rposition(|&c| c == b'/').map_or(0, |i| i + 1)..] }
fn has_name(p: &[u8], name: &[u8]) -> bool { !name.is_empty() && p.split(|&c| c == b'/').any(|n| n == name) }

/// Backing path `p` without the symlinks on the way, for a caller with the root directory `floor`; also without one at its end with
/// `end`. The tables of namespace 0 have the names that the mounts were made by, and a call there has the names it was given, so
/// only this form of both can be compared. None: the caller may not look up all of it.
/// (File systems that a process serves are not asked: it need not answer. A path below their mount point stays as it is.)
pub fn straight(p: &[u8], floor: &[u8], end: bool) -> Option<Vec<u8>> {
    if under(p, b"/proc") { return copied(p).ok(); }
    // These are the VFS's own looks, not those of a confined caller.
    let _free = sched::landlock::pause();
    let was = sched::set_strict_links(true);
    let r = straight_of(p, if floor == b"/" { b"" } else { floor }, end);
    sched::set_strict_links(was);
    r
}
fn straight_of(p: &[u8], floor: &[u8], end: bool) -> Option<Vec<u8>> {
    let split = |p: &[u8], todo: &mut Vec<Vec<u8>>| todo.extend(p.split(|&c| c == b'/').filter(|c| !c.is_empty()).rev().map(|c| c.to_vec())); // bounded: PATH_MAX
    let (mut todo, mut cur, mut links): (Vec<Vec<u8>>, Vec<u8>, u32) = (Vec::new(), Vec::new(), 0);
    split(p, &mut todo);
    while let Some(c) = todo.pop() {
        if c == b"." { continue; }
        let save = cur.len();
        if c == b".." {
            if save > floor.len() { cur.truncate(cur.iter().rposition(|&b| b == b'/').unwrap_or(0)); }
            continue;
        }
        cur.push(b'/');
        cur.extend_from_slice(&c);
        if todo.is_empty() && !end { break; }
        // A link led onto a mount: on into what is mounted.
        if links > 0 && !todo.is_empty() && ns0::is_mountpoint(&cur) {
            if let Some(t) = ns0::translate(&cur) { cur = if t == b"/" { Vec::new() } else { t }; continue; }
        }
        let served = crate::find_mount_port(&cur).and_then(fscore::serve::get).is_some_and(|sv| sv.info.features.has(fscore::FsFeatures::REMOTE));
        if served {
            for c in todo.iter().rev() { cur.push(b'/'); cur.extend_from_slice(c); }
            break;
        }
        let t = match crate::backing_link(&cur) { Ok(t) => t, Err(-13) => return None, Err(_) => continue };
        links += 1;
        if links > crate::SYMLINK_MAX_HOPS { return copied(p).ok(); }
        if t.first() == Some(&b'/') { cur.clear(); cur.extend_from_slice(floor); } else { cur.truncate(save); }
        split(&t, &mut todo);
    }
    if cur.is_empty() { cur.push(b'/'); }
    Some(cur)
}
/// May the calling thread look links up? Not inside a call of a stacking file system, which may hold locks and has no links in its paths.
fn may_look() -> bool { !sched::fsctx::Nested::now() }

/// The names of a rename as the tables are asked for them.
pub enum Names {
    /// They are what they say.
    Given,
    /// No mount and no volume has the last name of either on its way. Should one be made meanwhile, it is the last name that tells.
    Loose,
    /// Without symlinks.
    Straight(Vec<u8>, Vec<u8>),
}
/// How to ask for the rename of `o` to `n` by the calling task. Only the way there can have links that are followed, so a last name
/// that is on the way to no mount says that none is concerned, without a look at the links.
pub fn names_of(o: &[u8], n: &[u8]) -> Names {
    if sched::current_mntns() != 0 || !may_look() { return Names::Given; }
    if ![o, n].iter().any(|p| may_name(last(p))) { return Names::Loose; }
    let root = sched::current_root_arc();
    let floor = root.as_deref().unwrap_or(b"/");
    // (Who may not look a directory up may not rename in it either.)
    match (straight(o, floor, false), straight(n, floor, false)) { (Some(o), Some(n)) => Names::Straight(o, n), _ => Names::Given }
}
/// The mounts of namespace 0 whose recorded path leads to one of the names of `q` by a symlink: the directory renamed as that path
/// spells it. One that is a mount point itself is spelled twice.
pub fn spelled(q: &Pair, exchange: bool) -> Vec<Pair> {
    let mut v: Vec<Pair> = Vec::new();
    let Some(linked) = linked() else { return v };
    let dir = |p: &[u8]| p.len() - last(p).len();
    for (s, r) in linked.iter() {
        for (from, to, back) in [(&q.old, &q.new, false), (&q.new, &q.old, true)] {
            if !under(r, from) { continue; }
            // The shortest way to the directory in the path as it was given.
            let ends = s.iter().enumerate().filter(|e| e.0 > 0 && *e.1 == b'/').map(|e| e.0).chain([s.len()]);
            let Some(at) = ends.map(|i| &s[..i]).find(|p| straight(p, b"/", true).is_some_and(|r| r == *from)) else { continue };
            // The same directory by the same way, if its own name is the one that changes and it stays in its directory.
            let same = dir(from) == dir(to) && from[..dir(from)] == to[..dir(to)] && straight(at, b"/", false).is_some_and(|r| r == *from);
            let new = if same { [&at[..dir(at)], last(to)].concat() } else { to.to_vec() }; // bounded: PATH_MAX
            let pair = if !back || exchange { Pair { old: at.to_vec(), new } } // bounded: PATH_MAX
                else if r == from { Pair { old: at.to_vec(), new: at.to_vec() } } else { continue }; // bounded: PATH_MAX
            if !v.iter().any(|x| x.old == pair.old) { v.push(pair); }
        }
    }
    v
}

// ── Does a rename touch any mount? ──────────────────────────────────────────

/// Sorted hashes of the paths that lead to a mount point, a mount root or a mounted volume, and of the names in them. For the state
/// `at`: [`Table::gen`] of the table, [`ns0::gen`] of the mounts of namespace 0, and the count of the registry of volumes.
/// `linked`: the places of namespace 0 that are recorded by a path with symlinks, and that path without them. `partly`: whoever
/// made it could not look all of them up.
struct Index { at: (u64, u64, usize), v: Vec<u64>, linked: Option<Linked>, partly: bool }
static INDEX: Mutex<Index> = Mutex::new(Index { at: (u64::MAX, u64::MAX, usize::MAX), v: Vec::new(), linked: None, partly: false });

/// `f` of the hash of each directory on the way to `a` + `b`, and of the path itself.
fn hashes(a: &[u8], b: &[u8], f: &mut dyn FnMut(u64)) {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    let mut n = 0usize;
    for &c in a.iter().chain(b) {
        if c == b'/' && n > 0 { f(h); }
        h = (h ^ c as u64).wrapping_mul(0x100_0000_01b3);
        n += 1;
    }
    f(h);
}
fn name_hash(name: &[u8]) -> u64 { name.iter().fold(0x8422_2325_cbf2_9ce5, |h, &c| (h ^ c as u64).wrapping_mul(0x100_0000_01b3)) }
/// The same for `p`, and `f` of the hash of each name in it.
fn hashes0(p: &[u8], f: &mut dyn FnMut(u64)) {
    hashes(p, b"", f);
    for n in p.split(|&c| c == b'/').filter(|n| !n.is_empty()) { f(name_hash(n)); }
}
fn all_hashes(t: &BTreeMap<NsId, MntNs>, gone: &GoneTab, f: &mut dyn FnMut(u64)) {
    for n in t.values() {
        let mut last = 0;
        for (i, m) in n.mnts.iter().enumerate() {
            hashes0(&m.root, f);
            if let Some(p) = parent_of(&n.mnts, i, &mut last) {
                let (a, b) = at_parts(&n.mnts[p].root, &m.mp);
                hashes(a, b, f);
                for x in [a, b] { for n in x.split(|&c| c == b'/').filter(|n| !n.is_empty()) { f(name_hash(n)); } }
            }
        }
    }
    for e in gone.iter() { hashes0(&e.root, f); for c in e.covers.iter() { hashes0(c, f); } }
}
/// The places that all mounts of namespace 0 and all volumes are recorded by.
fn places0() -> Result<Vec<Vec<u8>>, i32> {
    let mut v = ns0::places()?;
    // (A reader of the registry must not wait, so it takes no memory.)
    let mut m = Vec::new();
    loop {
        let n = crate::reg().read(|s| { for x in s.iter() { if m.len() < m.capacity() { m.push(x.clone()); } } s.len() });
        if n <= m.len() { break; }
        m = grown(n)?;
    }
    for m in m { try_push(&mut v, copied(&m.prefix)?)?; }
    Ok(v)
}
type Linked = Arc<Vec<(Vec<u8>, Vec<u8>)>>;
/// See [`Index::linked`]; and whether something could not be looked up.
fn links_in(places: &[Vec<u8>]) -> Result<(Option<Linked>, bool), i32> {
    if !may_look() { return Ok((None, true)); }
    let (mut v, mut partly) = (Vec::new(), false);
    for p in places {
        match straight(p, b"/", true) {
            Some(r) if r != *p => try_push(&mut v, (copied(p)?, r))?,
            None => partly = true,
            _ => {}
        }
    }
    Ok(((!v.is_empty()).then(|| Arc::new(v)), partly))
}
/// What `f` says to the index, which is made anew when mounts changed since the last rename. Err: no memory for it.
fn index<R>(f: impl Fn(&Index) -> R) -> Result<R, i32> {
    // Who may look everything up does so where another task could not.
    let good = |ix: &Index| !ix.partly || !may_look() || !(sched::caps::host_capable(1) || sched::caps::host_capable(2));
    // The counts first: what changes from here on makes them differ. What was there before is in the index.
    let (gen0, gen_v) = (ns0::gen(), crate::reg().generation());
    let known = {
        let ix = INDEX.lock();
        if (ix.at.1, ix.at.2) != (gen0, gen_v) { None } else {
            let good = good(&*ix);
            if good && ix.at.0 == NS.gen() { return Ok(f(&*ix)); }
            good.then(|| (ix.linked.clone(), ix.partly))
        }
    };
    let places = places0()?;
    let (linked, partly) = match known { Some(k) => k, None => links_in(&places)? };
    let mut v: Vec<u64> = Vec::new();
    let at = loop {
        let mut n = 0;
        let mut add = |x| { if v.len() < v.capacity() { v.push(x); } n += 1; };
        for p in places.iter().chain(linked.iter().flat_map(|l| l.iter()).map(|l| &l.1)) { hashes0(p, &mut add); }
        let at = {
            let t = NS.lock();
            let g = GONE.lock();
            all_hashes(&t, &g, &mut add);
            NS.gen()
        };
        if n <= v.len() { break at; }
        v = Vec::new();
        v.try_reserve_exact(n + 64).map_err(|_| -12)?;
    };
    v.sort_unstable();
    v.dedup();
    let mut new = Index { at: (at, gen0, gen_v), v, linked, partly };
    let r = f(&new);
    core::mem::swap(&mut *INDEX.lock(), &mut new);
    drop(new); // the old one, without the lock
    Ok(r)
}
/// The places of namespace 0 that are recorded by a path with symlinks, each with that path without them.
pub fn linked() -> Option<Linked> { index(|ix| ix.linked.clone()).ok().flatten() }
fn known(h: u64) -> bool { index(|ix| ix.v.binary_search(&h).is_ok()).unwrap_or(true) }
/// Can a mount point or root be `p` or below it? (One lookup, unless mounts changed since the last rename.)
pub fn may_touch(p: &[u8]) -> bool {
    let mut h = 0;
    hashes(p, b"", &mut |x| h = x);
    known(h)
}
/// Can `name` be in the path of a mount point, a root or a volume?
fn may_name(name: &[u8]) -> bool { known(name_hash(name)) }
/// Does it still hold that the names of a [`Names::Loose`] rename are on the way to no mount?
pub fn still_loose(names: &[&[u8]]) -> bool { !names.iter().any(|p| may_name(last(p))) }

/// The namespaces with a mount point or root at or below the names, and whether a mount that is gone has one there (then any
/// may be concerned). EBUSY when one of the names is a mount point in `own`.
fn concern(pairs: &[Pair], own: NsId) -> Result<(Vec<NsId>, bool), i32> {
    let mut nss = Vec::new();
    if own == 0 && ns0::busy(pairs)? { return Err(-16); }
    if ns0::touches(pairs)? { try_push(&mut nss, 0)?; }
    let mut at: Vec<u8> = Vec::new();
    let g = NS.lock();
    for (&ns, n) in g.iter() {
        let (mut last, mut hit) = (0, false);
        for i in 0..n.mnts.len() {
            hit |= pairs.iter().any(|q| q.has(&n.mnts[i].root));
            if at_of(&n.mnts, i, &mut last, &mut at)?.is_none() { continue; }
            if ns == own && pairs.iter().any(|q| q.is(&at)) { return Err(-16); }
            hit |= pairs.iter().any(|q| q.has(&at));
        }
        if hit { try_push(&mut nss, ns)?; }
    }
    drop(g);
    let all = GONE.lock().iter().any(|e| pairs.iter().any(|q| q.has(&e.root) || e.covers.iter().any(|c| q.has(c))));
    Ok((nss, all))
}

/// `new` gets mounts of namespace `from` (the table is locked): it is concerned by what concerns that one.
pub(super) fn also(from: NsId, new: NsId) {
    if ACTIVE_N.load(Ordering::SeqCst) == 0 { return; }
    for a in ACTIVE.lock().iter_mut().filter(|a| a.nss.contains(&from) && !a.nss.contains(&new)) {
        if a.nss.try_reserve(1).is_ok() { a.nss.push(new); } else { a.all = true; }
    }
}

// ── Mounts being made ───────────────────────────────────────────────────────

/// The names of a rename that runs, whether or not a mount is concerned: slices of the renaming thread's stack or heap that live as
/// long as the entry. `more`: those that do not fit (a volume that is mounted more than once). `loose`: see [`Names::Loose`].
/// `open`: bind mounts may be made below the old name meanwhile ([`Renaming::open`]); `joined`: one was. `dir`: (device, inode) of
/// what is renamed, if it was open.
struct Run { id: u32, pid: u32, loose: bool, open: bool, joined: bool, dir: (u64, u64), names: [(usize, usize); 4], more: Vec<(usize, usize)> }
impl Run {
    /// Is `p` at or below one of the names, or can it be? Call it with the shard locked.
    fn at(&self, p: &[u8]) -> bool { self.names().any(|n| meets(p, n, self.loose)) }
    /// Must a mount at (or of) `p` wait for the rename? `bind`: it is the mount point of a bind mount. Call it with the shard locked.
    fn stops(&self, p: &[u8], bind: bool) -> bool { self.at(p) && !(bind && self.open && self.names().enumerate().all(|(i, n)| below(p, n) == (i == 0) && p != n)) }
    /// Read it with the shard locked.
    fn names(&self) -> impl Iterator<Item = &[u8]> {
        self.names.iter().chain(&self.more).filter(|n| n.1 != 0).map(|n| unsafe { core::slice::from_raw_parts(n.0 as *const u8, n.1) })
    }
}
fn meets(p: &[u8], name: &[u8], loose: bool) -> bool { if loose { has_name(p, last(name)) } else { under(p, name) } }
/// Is `p` below `dir`, and not `dir` itself?
fn below(p: &[u8], dir: &[u8]) -> bool { p != dir && under(p, dir) }
const RUN_SHARDS: usize = 16;
static RUNS: [Mutex<Vec<Run>>; RUN_SHARDS] = [const { Mutex::new(Vec::new()) }; RUN_SHARDS];
/// How it is with a call that makes a mount: it goes on, waits for a rename, or took too long for one that is done now ([`outdated`]).
#[derive(Clone, Copy, PartialEq)]
enum State { Goes, Waits, Outdated }
/// The places (backing paths) that calls which make a mount found for it: (id, thread, places, state).
static PLACES: Mutex<Vec<(u32, u32, Vec<Vec<u8>>, State)>> = Mutex::new(Vec::new());
static PLACES_N: AtomicUsize = AtomicUsize::new(0);

/// A rename that runs, until it is dropped.
#[must_use]
pub struct Renaming<'a>(u32, u32, core::marker::PhantomData<&'a [u8]>);
impl Drop for Renaming<'_> {
    fn drop(&mut self) {
        let mut t = RUNS[self.1 as usize % RUN_SHARDS].lock();
        let gone = t.iter().position(|r| r.id == self.0).map(|i| t.swap_remove(i));
        drop(t);
        drop(gone);
    }
}
impl Renaming<'_> {
    fn edit<R>(&self, f: impl FnOnce(&mut Run) -> R) -> Option<R> { RUNS[self.1 as usize % RUN_SHARDS].lock().iter_mut().find(|r| r.id == self.0).map(f) }
    /// No mount is concerned, so the names are free while the server works, however long that takes. A bind mount in another
    /// namespace than the initial one, whose mount point is below the old name, is made at once from here on, as on Linux, and goes
    /// along by [`late`]. (The others wait: a volume keeps its place, what is at the names themselves may be either directory, and the
    /// source of a bind is looked at once more after the mount is made.)
    /// `dir`: (device, inode) of what has the old name now ([`moved_on`]).
    pub fn open(&self, dir: (u64, u64)) { self.edit(|r| { r.open = !r.loose; r.dir = dir; }); }
    /// The file system is through: mounts wait again, and those being made below the old name are in the tables when this returns.
    /// One that takes longer than 5 s fails with EBUSY. True: there were any, so the old name was that of a directory.
    pub fn close(&self) -> bool {
        self.edit(|r| r.open = false);
        fence(Ordering::SeqCst); // the place is seen here, or `placing` sees that it has to wait
        if PLACES_N.load(Ordering::SeqCst) != 0 {
            let there = || {
                let t = PLACES.lock();
                self.edit(|r| t.iter().any(|p| p.1 != r.pid && p.3 == State::Goes && p.2.iter().any(|p| r.at(p)))).unwrap_or(false)
            };
            let t0 = sched::monotonic_ns();
            while there() {
                if sched::monotonic_ns().saturating_sub(t0) > WAIT_NS {
                    let mut t = PLACES.lock();
                    self.edit(|r| for p in t.iter_mut().filter(|p| p.1 != r.pid && p.3 == State::Goes) { if p.2.iter().any(|p| r.at(p)) { p.3 = State::Outdated; } });
                    break;
                }
                sched::kthread::msleep(1);
            }
        }
        self.edit(|r| r.joined).unwrap_or(false)
    }
}
/// A rename of these names (backing paths) starts. A mount that is being made at or below one of them is waited for: it goes
/// along then. `VFS_EMOVED` after such a wait. EBUSY: it takes too long.
/// The caller must not be reaped before the value goes.
pub fn renaming<'a>(names: &[&'a [u8]], loose: bool) -> Result<Renaming<'a>, i32> {
    let (id, me) = (NEXT.fetch_add(1, Ordering::Relaxed), sched::current_pid());
    let mut n = [(0, 0); 4];
    for (d, s) in n.iter_mut().zip(names) { *d = (s.as_ptr() as usize, s.len()); }
    let mut more = Vec::new();
    for s in names.iter().skip(n.len()) { try_push(&mut more, (s.as_ptr() as usize, s.len()))?; }
    {
        let sh = &RUNS[me as usize % RUN_SHARDS];
        let mut t = fscore::room::lock_room(sh, 1)?;
        t.push(Run { id, pid: me, loose, open: false, joined: false, dir: (0, 0), names: n, more });
    }
    let run = Renaming(id, me, core::marker::PhantomData);
    fence(Ordering::SeqCst); // the place is seen here, or the rename is in `placing`
    if PLACES_N.load(Ordering::SeqCst) == 0 { return Ok(run); }
    let there = || PLACES.lock().iter().any(|p| p.1 != me && p.2.iter().any(|p| names.iter().any(|n| meets(p, n, loose))));
    if !there() { return Ok(run); }
    drop(run);
    park();
    let t0 = sched::monotonic_ns();
    while there() {
        if sched::monotonic_ns().saturating_sub(t0) > WAIT_NS { return Err(-16); }
        pause()?;
    }
    Err(VFS_EMOVED)
}

/// A mount that is being made, until it is dropped.
#[must_use]
pub struct Placing(u32);
impl Drop for Placing {
    fn drop(&mut self) {
        let mut t = PLACES.lock();
        let gone = t.iter().position(|p| p.0 == self.0).map(|i| t.swap_remove(i));
        PLACES_N.store(t.len(), Ordering::SeqCst);
        drop(t);
        drop(gone);
    }
}
/// The calling thread makes a mount at (or of) the directories `at`, backing paths it has just translated. From now on no
/// rename moves them. True: one ran that may have, and the names must be translated again.
/// EBUSY: that rename waits for a server that does not answer. `bind`: it is a bind mount, and `at` begins with its mount point
/// (see [`Renaming::open`]).
pub fn placing(at: &[&[u8]], bind: bool) -> Result<(Placing, bool), i32> {
    let bind = bind && sched::current_mntns() != 0;
    let (id, me) = (NEXT.fetch_add(1, Ordering::Relaxed), sched::current_pid());
    let mut v = Vec::new();
    for p in at { try_push(&mut v, copied(p)?)?; }
    if sched::current_mntns() == 0 && may_look() {
        let root = sched::current_root_arc();
        for p in at { if let Some(r) = straight(p, root.as_deref().unwrap_or(b"/"), true).filter(|r| r[..] != **p) { try_push(&mut v, r)?; } }
    }
    let mut places = Vec::new();
    for p in &v { try_push(&mut places, copied(p)?)?; }
    {
        let mut t = fscore::room::lock_room(&PLACES, 1)?;
        t.push((id, me, places, State::Goes));
        PLACES_N.store(t.len(), Ordering::SeqCst);
    }
    let here = Placing(id);
    fence(Ordering::SeqCst);
    // (`joined` is set in the same step: the rename closes before or after it.)
    let runs = || RUNS.iter().any(|sh| sh.lock().iter_mut().any(|r| {
        let stops = r.pid != me && v.iter().enumerate().any(|(i, p)| r.stops(p, bind && i == 0));
        r.joined |= !stops && r.pid != me && v.iter().any(|p| r.at(p));
        stops
    }));
    if !runs() { return Ok((here, false)); }
    if let Some(p) = PLACES.lock().iter_mut().find(|p| p.0 == id) { p.3 = State::Waits; }
    // A rename that moves mounts waits for the notes of this call, and this call for the rename.
    park();
    let t0 = sched::monotonic_ns();
    while runs() {
        if sched::monotonic_ns().saturating_sub(t0) > WAIT_NS { return Err(-16); }
        pause()?;
    }
    Ok((here, true))
}

/// Was the directory renamed that the calling thread is about to make a mount on? Asked with the trees locked, after their count of
/// changes went up: the rename has either marked the call by then, or it finds the mount.
pub(super) fn outdated() -> bool {
    if PLACES_N.load(Ordering::SeqCst) == 0 { return false; }
    let me = sched::current_pid();
    PLACES.lock().iter().any(|p| p.1 == me && p.3 == State::Outdated)
}

/// The calling thread makes a bind mount below a name that is being renamed, and has looked its mount point up: does another
/// directory have that name by now? The mount would go along with the one that was renamed. So it has to wait for the rename and
/// look its names up again. (With the first directory still there, the mount point was found in it.) `id`: (device, inode) at a
/// path.
pub fn moved_on(id: impl Fn(&[u8]) -> Option<(u64, u64)>) -> bool {
    if PLACES_N.load(Ordering::SeqCst) == 0 { return false; }
    let me = sched::current_pid();
    let Some(at) = PLACES.lock().iter().find(|p| p.1 == me).and_then(|p| p.2.first().cloned()) else { return false }; // bounded: PATH_MAX
    let mut runs: Vec<(Vec<u8>, (u64, u64))> = Vec::new();
    for sh in RUNS.iter() {
        for r in sh.lock().iter().filter(|r| r.joined && r.pid != me) {
            if let Some(old) = r.names().next().filter(|o| below(&at, o)) { runs.push((old.to_vec(), r.dir)); } // bounded: PATH_MAX, renames that run
        }
    }
    runs.iter().any(|(old, dir)| id(old) != Some(*dir))
}

/// Thread `pid` is gone, and what it was mounting with it.
pub(super) fn exit(pid: u32) {
    if PLACES_N.load(Ordering::SeqCst) == 0 { return; }
    let mut out = Vec::new(); // (freed after the lock; empty Vecs allocate nothing)
    let mut t = PLACES.lock();
    for p in t.iter_mut().filter(|p| p.1 == pid) { p.1 = 0; out = core::mem::take(&mut p.2); }
    t.retain(|p| p.1 != 0);
    PLACES_N.store(t.len(), Ordering::SeqCst);
    drop(t);
    drop(out);
}

// ── The upper directories of overlays ───────────────────────────────────────

/// (port, backing path of the upper directory) of each overlay that renames in it by inode, past [`begin`].
static UPPERS: Mutex<Vec<(u32, Vec<u8>)>> = Mutex::new(Vec::new());
static UPPERS_N: AtomicUsize = AtomicUsize::new(0);
pub fn upper_set(port: u32, dir: Vec<u8>) {
    let dir = straight(&dir, sched::current_root_arc().as_deref().unwrap_or(b"/"), true).unwrap_or(dir);
    let mut u = UPPERS.lock();
    u.push((port, dir));
    UPPERS_N.store(u.len(), Ordering::Release);
}
pub fn upper_drop(port: u32) { let mut u = UPPERS.lock(); u.retain(|u| u.0 != port); UPPERS_N.store(u.len(), Ordering::Release); }
/// Is there one at all?
#[inline]
pub fn uppers() -> bool { UPPERS_N.load(Ordering::Acquire) != 0 }
pub fn upper_of(port: u32) -> Option<Vec<u8>> { UPPERS.lock().iter().find(|u| u.0 == port).map(|u| u.1.clone()) }

// ── The rename ──────────────────────────────────────────────────────────────

/// A rename that moves mounts, between [`begin`] and [`Move::finish`], which must follow. The thread is not reaped before that,
/// also when it is killed. `late`: from [`late`].
#[must_use]
pub struct Move { id: u32, late: bool }

/// Changes with every mount and unmount.
#[inline]
pub fn tables() -> (u64, u64) { (NS.gen(), ns0::gen()) }
/// Is the calling thread in a rename that moves mounts?
pub fn mine() -> bool {
    let me = sched::current_pid();
    ACTIVE_N.load(Ordering::SeqCst) != 0 && ACTIVE.lock().iter().any(|a| a.pid == me)
}
/// The directories `pairs` were renamed without [`begin`], as no mount was concerned then; meanwhile one was made there. It
/// goes along now. (One right at a new name stays: it may have been made after the rename.)
pub fn late(pairs: Vec<Pair>, exchange: bool) {
    let me = sched::current_pid();
    let pairs: Arc<[Pair]> = Arc::from(pairs);
    must_finish_begin();
    let id = loop {
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        if enter(&pairs, Active { id, pid: me, pairs: pairs.clone(), exchange, nss: Vec::new(), all: true }).is_ok() { break id; }
        sched::kthread::msleep(1); // another rename had the names, or no memory
    };
    Move { id, late: true }.finish(true);
}

/// A rename of `pairs` (both ways with `exchange`) by the calling task is about to start. None: no mount is concerned, or it is
/// part of one that this thread began (an overlay renames in its upper directory). EBUSY when one of the names is a mount
/// point in the caller's namespace. `VFS_EMOVED`: another rename had the names, translate them again.
pub fn begin(pairs: Vec<Pair>, exchange: bool) -> Result<Option<Move>, i32> {
    let me = sched::current_pid();
    if mine() { return Ok(None); }
    let own = sched::current_mntns();
    let (nss, all) = concern(&pairs, own)?;
    if nss.is_empty() && !all { return Ok(None); }
    let pairs: Arc<[Pair]> = Arc::from(pairs);
    let id = NEXT.fetch_add(1, Ordering::Relaxed);
    must_finish_begin();
    let mut r = enter(&pairs, Active { id, pid: me, pairs: pairs.clone(), exchange, nss, all });
    if r.is_ok() {
        r = clear(id, &pairs, own);
        if r.is_err() { leave(id); }
    }
    // (With a `Move` the section ends in `finish`.)
    if let Err(e) = r { must_finish_end(); return Err(e); }
    Ok(Some(Move { id, late: false }))
}

/// Take the names, or wait until who has them is done.
fn enter(pairs: &[Pair], new: Active) -> Result<(), i32> {
    let met = |a: &[Active]| a.iter().any(|m| m.pairs.iter().any(|p| pairs.iter().any(|q| p.meets(q))));
    {
        let mut a = ACTIVE.lock();
        if !met(&a) {
            a.try_reserve(1).map_err(|_| -12)?;
            a.push(new);
            ACTIVE_N.store(a.len(), Ordering::SeqCst);
            // Last: who reads this count finds the rename.
            if let Some(a) = a.last() { bump(&a.nss, a.all); }
            fence(Ordering::SeqCst);
            return Ok(());
        }
    }
    park();
    loop {
        pause()?;
        if !met(&ACTIVE.lock()) { return Err(VFS_EMOVED); }
    }
}

/// Wait for the calls at the names, and for those of namespaces that get mounts there meanwhile.
fn clear(id: u32, pairs: &[Pair], own: NsId) -> Result<(), i32> {
    let t0 = sched::monotonic_ns();
    loop {
        while calls_at(pairs) {
            if sched::monotonic_ns().saturating_sub(t0) > WAIT_NS { return Err(-16); }
            pause()?;
        }
        let (nss, all) = concern(pairs, own)?;
        let mut g = ACTIVE.lock();
        let Some(a) = g.iter_mut().find(|a| a.id == id) else { return Err(-16) };
        if a.all || (!all && nss.iter().all(|n| a.nss.contains(n))) { return Ok(()); }
        for n in nss { if !a.nss.contains(&n) { try_push(&mut a.nss, n)?; } }
        a.all |= all;
        bump(&a.nss, a.all);
        fence(Ordering::SeqCst);
    }
}

fn leave(id: u32) {
    let mut a = ACTIVE.lock();
    let gone = a.iter().position(|m| m.id == id).map(|i| a.swap_remove(i));
    ACTIVE_N.store(a.len(), Ordering::SeqCst);
    drop(a);
    drop(gone);
}
fn bump_of(id: u32) { if let Some(a) = ACTIVE.lock().iter().find(|a| a.id == id) { bump(&a.nss, a.all); } }

/// `f` until there is memory for it: the directories have moved already.
fn at_last(mut f: impl FnMut() -> Result<(), i32>) { while f().is_err() { sched::kthread::msleep(1); } }

impl Move {
    /// The rename is done (`ok`: the directories are at their new places now), or did not happen.
    pub fn finish(self, ok: bool) {
        let Move { id, late } = self;
        let (mut sbs, mut left, mut dead0): (Vec<SbId>, Vec<Gone>, Vec<Vec<u8>>) = (Vec::new(), Vec::new(), Vec::new());
        let what = ACTIVE.lock().iter().find(|a| a.id == id).map(|a| (a.pairs.clone(), a.exchange));
        if let (true, Some((pairs, exchange))) = (ok, what) {
            at_last(|| trees(id, &pairs, exchange, late, &mut sbs, &mut left, &mut dead0));
            at_last(|| gones(&pairs, exchange));
            at_last(|| lists(&pairs, exchange));
            if !left.is_empty() { gone_room(left.len()); note_gone(left); }
            for d in dead0 { ns0::remove(&d); }
            NS.touch();
            bump_of(id);
            fscore::vfast::bump();
        }
        leave(id);
        must_finish_end();
        for sb in sbs { sb_put(sb); }
        orphan_mark_dirty();
    }
}

/// What goes with the mounts on directories that are replaced: worked out on copies of their trees, without the lock, for the state
/// `gen` of the table.
struct Off { gen: u64, gone: Vec<(NsId, u32)>, sbs: Vec<SbId>, left: Vec<Gone> }

/// The mount trees, and the tables of namespace 0 with them: a copy of a tree is made before or after ([`super::copy`]). All
/// or, without memory, nothing.
fn trees(id: u32, pairs: &[Pair], exchange: bool, late: bool, sbs: &mut Vec<SbId>, left: &mut Vec<Gone>, dead0: &mut Vec<Vec<u8>>) -> Result<(), i32> {
    let mut off: Option<Off> = None;
    let mut at: Vec<u8> = Vec::new();
    loop {
        let mut new: Vec<(NsId, usize, Option<Box<[u8]>>, Option<Box<[u8]>>)> = Vec::new();
        // Mounts of other namespaces on a directory that is replaced.
        let mut dead: Vec<(NsId, u32)> = Vec::new();
        let plan0 = ns0::plan(pairs, exchange, late)?;
        let mut g = NS.edit();
        for (&ns, n) in g.iter() {
            let mut last = 0;
            for i in 0..n.mnts.len() {
                let root = place(pairs, exchange, &n.mnts[i].root)?;
                let mut mp = None;
                if let Some(p) = at_of(&n.mnts, i, &mut last, &mut at)? {
                    if !exchange && !late && pairs.iter().any(|q| at == q.new) { try_push(&mut dead, (ns, n.mnts[i].id))?; continue; }
                    let (new_at, proot) = (place(pairs, exchange, &at)?, place(pairs, exchange, &n.mnts[p].root)?);
                    if new_at.is_some() || proot.is_some() { mp = Some(rel(new_at.as_deref().unwrap_or(&at), proot.as_deref().unwrap_or(&n.mnts[p].root))?); }
                }
                if root.is_some() || mp.is_some() { try_push(&mut new, (ns, i, mp, root))?; }
            }
        }
        // (`edit` counts as a change itself.)
        if !dead.is_empty() && off.as_ref().map_or(true, |o| o.gen + 1 != NS.gen()) {
            let mut trees: Vec<(NsId, Vec<Mnt>)> = Vec::new();
            for &(ns, _) in &dead {
                if trees.iter().any(|t| t.0 == ns) { continue; }
                let mut t = Vec::new();
                for m in g.get(&ns).map_or(&[][..], |n| &n.mnts[..]) { try_push(&mut t, m.try_clone()?)?; }
                try_push(&mut trees, (ns, t))?;
            }
            let gen = NS.gen();
            drop(g);
            off = Some(take_off(gen, trees, new, dead));
            continue;
        }
        // The peer groups of the mounts that go, which may end with them.
        let mut was = Vec::new();
        if prop::on() { for &(ns, id) in off.iter().filter(|_| !dead.is_empty()).flat_map(|o| &o.gone) {
            if let Some(m) = g.get(&ns).and_then(|n| n.mnts.iter().find(|m| m.id == id)).filter(|m| m.group != 0) { try_push(&mut was, (m.group, m.master))?; }
        } }
        // The tables of namespace 0 first: another mount there may have been made since the plan.
        let Some(d) = ns0::moved(plan0) else { return Err(-11) };
        *dead0 = d;
        for (ns, i, mp, root) in new { if let Some(m) = g.get_mut(&ns).and_then(|n| n.mnts.get_mut(i)) { put(m, mp, root); } }
        if let Some(o) = off.filter(|_| !dead.is_empty()) {
            for (&ns, n) in g.iter_mut() { n.mnts.retain(|m| o.gone.binary_search(&(ns, m.id)).is_err()); }
            (*sbs, *left) = (o.sbs, o.left);
            prop::end_groups(&mut g, &was);
        }
        bump_of(id);
        return Ok(());
    }
}
/// The new mount point and root of a mount.
fn put(m: &mut Mnt, mp: Option<Box<[u8]>>, root: Option<Box<[u8]>>) {
    if let Some(p) = mp { m.mp = p; }
    if let Some(r) = root { m.root = r; }
}
/// The mounts `dead` and what is on them, taken off the copies `trees`, in which the others have their new places (`new`) by then.
fn take_off(gen: u64, mut trees: Vec<(NsId, Vec<Mnt>)>, new: Vec<(NsId, usize, Option<Box<[u8]>>, Option<Box<[u8]>>)>, dead: Vec<(NsId, u32)>) -> Off {
    let mut o = Off { gen, gone: Vec::new(), sbs: Vec::new(), left: Vec::new() };
    for (ns, i, mp, root) in new { if let Some(m) = trees.iter_mut().find(|t| t.0 == ns).and_then(|t| t.1.get_mut(i)) { put(m, mp, root); } }
    for (ns, m) in dead {
        let Some(t) = trees.iter_mut().find(|t| t.0 == ns).map(|t| &mut t.1).filter(|t| t.iter().any(|x| x.id == m)) else { continue };
        let was: Vec<u32> = t.iter().map(|x| x.id).collect();
        take_tree(t, m, &mut o.sbs, &mut o.left);
        o.gone.extend(was.into_iter().filter(|i| !t.iter().any(|x| x.id == *i)).map(|i| (ns, i)));
    }
    o.gone.sort_unstable();
    o
}

/// What mounts that are gone cover.
fn gones(pairs: &[Pair], exchange: bool) -> Result<(), i32> {
    // (An `Arc` cannot say that there is no memory: it is made without the lock, for the list that the entry had then.)
    type Covers = Arc<[Box<[u8]>]>;
    let mut found: Vec<(u32, Option<Box<[u8]>>, Covers, Option<Vec<Box<[u8]>>>)> = Vec::new();
    for e in GONE.lock().iter() {
        let root = place(pairs, exchange, &e.root)?;
        let mut covers = None;
        if e.covers.iter().any(|c| pairs.iter().any(|q| q.has(c))) {
            let mut v = Vec::new();
            for c in e.covers.iter() {
                match place(pairs, exchange, c)? {
                    Some(n) => try_push(&mut v, n)?,
                    None if !exchange && pairs.iter().any(|q| under(c, &q.new)) => {} // on what was replaced
                    None => { let c = try_box(c, b"")?; try_push(&mut v, c)?; }
                }
            }
            covers = Some(v);
        }
        if root.is_some() || covers.is_some() { try_push(&mut found, (e.id, root, e.covers.clone(), covers))?; }
    }
    if found.is_empty() { return Ok(()); }
    let mut new: Vec<(u32, Option<Box<[u8]>>, Covers, Option<Covers>)> = found.into_iter().map(|(id, r, was, c)| (id, r, was, c.map(Arc::from))).collect();
    new.sort_unstable_by_key(|n| n.0);
    let mut g = GONE.lock();
    // Another rename, of other names, changed one meanwhile: again, before anything is changed here.
    if g.iter().any(|e| new.binary_search_by_key(&e.id, |n| n.0).is_ok_and(|i| !Arc::ptr_eq(&new[i].2, &e.covers))) { return Err(-11); }
    for e in g.iter_mut() {
        let Ok(i) = new.binary_search_by_key(&e.id, |n| n.0) else { continue };
        if let Some(r) = &mut new[i].1 { core::mem::swap(&mut e.root, r); }
        if let Some(c) = &mut new[i].3 { core::mem::swap(&mut e.covers, c); }
    }
    drop(g);
    Ok(())
}

/// The upper directories of overlays and the hidden names of unlinked files.
fn lists(pairs: &[Pair], exchange: bool) -> Result<(), i32> {
    let (mut u, mut o) = (UPPERS.lock(), ORPHANS.lock());
    let (mut us, mut os): (Vec<(usize, Vec<u8>)>, Vec<(u64, Vec<u8>)>) = (Vec::new(), Vec::new());
    for (i, x) in u.iter().enumerate() { if let Some(n) = place(pairs, exchange, &x.1)? { try_push(&mut us, (i, n.into_vec()))?; } }
    for (&i, x) in o.iter() { if let Some(n) = place(pairs, exchange, &x.0)? { try_push(&mut os, (i, n.into_vec()))?; } }
    for (i, n) in us { u[i].1 = n; }
    for (i, n) in os { if let Some(x) = o.get_mut(&i) { x.0 = n; } }
    Ok(())
}

/// Rows of the kernel self-test, on a tree of its own.
pub(super) fn selftest(out: &mut Vec<(&'static str, bool)>) {
    let ns: NsId = 0xFFF1;
    // A bind of /mvt/a at /b; mounts on /mvt/a/d/m by both ways; a bind of /mvt/a/d/s.
    let mk = |id, parent, mp: &[u8], root: &[u8], sb| mk(id, parent, mp, root, sb).expect("mntselftest");
    let mk4 = || alloc::vec![mk(1, 0, b"/", b"/", 0), mk(2, 1, b"/mvt/a/d/m", b"/srv/1", 0), mk(3, 1, b"/b", b"/mvt/a", 0),
        mk(4, 3, b"/d/m", b"/srv/2", 0), mk(5, 1, b"/s", b"/mvt/a/d/s", 0)];
    NS.edit().insert(ns, MntNs { owner_user: 0, mnts: mk4(), seq: 0 });
    let pair = |o: &[u8], n: &[u8]| alloc::vec![Pair { old: o.to_vec(), new: n.to_vec() }]; // bounded: PATH_MAX
    let at = |p: &[u8]| translate(ns, p).map(|x| x.backing).unwrap_or_default();
    let mv = |o: &[u8], n: &[u8], ok: bool| -> bool {
        let Ok(Some(m)) = begin(pair(o, n), false) else { return false };
        // Others wait at both names, here only, and the thread itself does not.
        let me = sched::current_pid();
        let below = |p: &[u8]| { let mut v = p.to_vec(); v.extend_from_slice(b"/m/f"); v }; // bounded: PATH_MAX
        let waits = taken(0, ns, &below(o), 0) && taken(0, ns, &below(n), 0) && !taken(me, ns, &below(n), 0)
            && !taken(0, ns, b"/mvt/other", 0) && !taken(0, 0xFFF2, &below(o), 0);
        let nested = matches!(begin(pair(o, n), false), Ok(None));
        let g = gen(ns);
        m.finish(ok);
        waits && nested && (gen(ns) != g) == ok && !taken(0, ns, &below(o), 0)
    };
    out.push(("move_index", may_touch(b"/mvt/a") && may_touch(b"/mvt/a/d/s") && !may_touch(b"/mvt/a/x") && !may_touch(b"/mvt/a/d/")));
    out.push(("move_failed", mv(b"/mvt/a/d", b"/mvt/a/e", false) && at(b"/mvt/a/d/m/f") == b"/srv/1/f" && at(b"/mvt/a/e/m/f") == b"/mvt/a/e/m/f"));
    out.push(("move_names_taken", mv(b"/mvt/a/d", b"/mvt/a/e", true)));
    out.push(("move_mount", at(b"/mvt/a/e/m/f") == b"/srv/1/f" && at(b"/mvt/a/d/m/f") == b"/mvt/a/d/m/f"));
    out.push(("move_by_bind", at(b"/b/e/m/f") == b"/srv/2/f"));
    out.push(("move_root", at(b"/s/f") == b"/mvt/a/e/s/f"));
    out.push(("move_out_of_bind", mv(b"/mvt/a/e", b"/mvt/c", true) && at(b"/mvt/c/m/f") == b"/srv/1/f" && at(b"/b/e/m/f") == b"/mvt/a/e/m/f"));
    out.push(("move_back", mv(b"/mvt/c", b"/mvt/a/g", true) && at(b"/b/g/m/f") == b"/srv/2/f"));
    // Another directory replaces the mount point.
    out.push(("move_onto_mount_point", mv(b"/mvt/a/g/s", b"/mvt/a/g/m", true) && at(b"/mvt/a/g/m/f") == b"/mvt/a/g/m/f" && at(b"/s/f") == b"/mvt/a/g/m/f"));
    // Nothing was there when the rename began.
    let before = tables();
    NS.edit().insert(ns, MntNs { owner_user: 0, mnts: mk4(), seq: 0 });
    let noticed = tables() != before && may_touch(b"/mvt/a/d");
    late(pair(b"/mvt/a/d", b"/mvt/a/e"), false);
    out.push(("move_late", noticed && !mine() && at(b"/mvt/a/e/m/f") == b"/srv/1/f" && at(b"/mvt/a/d/m/f") == b"/mvt/a/d/m/f"));
    late(pair(b"/mvt/x", b"/mvt/a/e/m"), false);
    out.push(("move_late_keeps_new", at(b"/mvt/a/e/m/f") == b"/srv/1/f"));
    // The only member of a group goes with the directory it is on: its slave receives from the group above, or from nobody.
    if prop::on() {
        // Numbers that no real mount has.
        const G: u32 = u32::MAX - 4;
        let ends = |up: u32| {
            let mut t = mk4();
            (t[1].group, t[1].master, t[4].master) = (G, up, G);
            NS.edit().insert(ns, MntNs { owner_user: 0, mnts: t, seq: 0 });
            let r = begin(pair(b"/mvt/x", b"/mvt/a/d/m"), false).ok().flatten();
            let ok = r.is_some();
            if let Some(m) = r { m.finish(true); }
            ok && NS.lock().get(&ns).is_some_and(|n| n.mnts.iter().all(|m| m.id != 2) && n.mnts.iter().any(|m| m.id == 5 && m.master == up))
        };
        out.push(("move_ends_group", ends(0) && ends(G + 1)));
    }
    NS.edit().remove(&ns);
    // A mount and a rename that meet, from one thread: each sees the other's entry but its own.
    let r = renaming(&[b"/mvt/p", b"/mvt/q"], false);
    let p = placing(&[b"/mvt/p/d"], false);
    out.push(("move_place", r.is_ok() && matches!(p, Ok((_, false))) && PLACES_N.load(Ordering::SeqCst) != 0));
    // Only a bind mount below the old name of an open rename is made at once.
    if let Ok(r) = &r {
        let stops = |p: &[u8], bind| r.edit(|r| r.stops(p, bind)).unwrap_or(false);
        let shut = stops(b"/mvt/p/d", true);
        r.open((1, 2));
        out.push(("move_place_open", shut && !stops(b"/mvt/p/d", true) && stops(b"/mvt/p/d", false) && stops(b"/mvt/p", true)
            && stops(b"/mvt/q", true) && stops(b"/mvt/q/d", true) && !stops(b"/mvt/pp", true)));
        // One that does not end in time is told.
        if let Some(p) = PLACES.lock().iter_mut().find(|p| p.1 == sched::current_pid()) { p.3 = State::Outdated; }
        out.push(("move_place_outdated", outdated()));
        let joined = r.close();
        out.push(("move_place_closed", !joined && stops(b"/mvt/p/d", true)));
    }
    // An umount takes a mount away only while the tables are those in which its name was looked up. (Others may change them too.)
    let (r, q) = (b"/.mnttest-mv/r", b"/.mnttest-mv/q");
    let add = |p: &[u8]| ns0::add(p, b"/.mnttest-mv/s", "none", b"none").is_ok();
    let old = ns0::gen();
    let kept = add(r) && add(q) && ns0::remove(q) && ns0::remove_at(r, Some(old)).is_none() && ns0::id_at(r).is_some();
    let gone = (0..1000).any(|_| ns0::remove_at(r, Some(ns0::gen())) == Some(Ok(true)));
    out.push(("umount_looks_again", kept && gone && ns0::id_at(r).is_none() && !ns0::remove(r)));
}
