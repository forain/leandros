//! Names of a read-write mount (lane W8 of orch/designs/xfsrw-wiring.md, first half): create, mkdir, mknod, symlink, link,
//! unlink, rmdir, rename, extended attributes and ACLs over `xfs_log::ops_ns`, and what the readers need because of them.
//!
//! * A change runs in ONE hold of the transaction mutex, its checks included (does the name exist, is the directory empty, would
//!   the rename make a loop), so two changes can never mix: the mutex is the namespace lock.
//! * Readers use snapshots: the inodes in `XMount::icache`, the directories here. A snapshot is put in only under the mutex, and
//!   [`change`] drops those of everything it touches BEFORE its first step, so a stale one can never land after it. What a
//!   snapshot is made of comes from the log writer: the home blocks of a directory or a symlink are old until the log pushes them.
//! * `gen` moves at the start and at the end of a change: a lookup that saw it move between the name and the inode starts over
//!   (the inode may have been freed and be another file by now).
//! * An inode without links lives as long as something has it open or mapped ([`Life`]); then [`reap`] frees it, its pages and its
//!   snapshots in the same hold, before its number can be given out again. munmap tells no file system, so a tick asks again.
use super::*;
use fscore::{Attr, Cx, DirSink, Entry, Errno, Ino, NewNode, PostAttrs, RenameFlags, SetAttr, XattrNs, R};
use xfs_core::util::{be16, be32};
use xfs_log::dir::{DEnt, Dir, Form};
use xfs_log::ops_ns::{self, Creds, NsCfg};

const CFG: NsCfg = NsCfg { read_only: false };
/// Directory snapshots kept. Only of the forms below the node form, which end near 500 entries; a larger directory is never copied
/// as a whole, its names are looked up in the log writer's blocks.
const DIRS_MAX: usize = 64;
/// Block maps of large directories among them: a map has 24 bytes for every extent, and a badly fragmented directory has many.
const LARGE_MAX: usize = 4;
/// Data blocks of a large directory listed in one hold of the mutex: the list of their names (up to 504) fits in one block of the
/// pool (32 KiB).
const SCAN_BLOCKS: usize = 2;
/// A readdir cookie that is a place in a large directory (`Dir::scan`), not a listing and an index.
const PLACE: u64 = 1 << 62;
/// Listings in progress kept per mount and per directory.
const LISTS_MAX: usize = 128;
const LISTS_PER_DIR: usize = 8;
/// Ticks of the periodic flusher (5 s each) until a change nobody synced goes to the log: 30 s, as Linux's xfssyncd.
const FORCE_TICKS: usize = 6;
/// How often the end of a mount tries to free the unlinked inodes when there is no memory, and the pause in between.
const END_TRIES: u32 = 5;
const END_PAUSE_MS: u64 = 64;

/// A directory as the last change left it.
pub(crate) struct Snap { parent: u64, ents: Vec<DEnt> }

/// A directory as the cache holds it.
#[derive(Clone)]
enum Loaded {
    Small(Arc<Snap>),
    /// The node form: only its block map and its parent are in memory. Its blocks are read under the transaction mutex.
    Large(Arc<Dir>),
}

/// What a getdents sequence walks: the directory as it was when the sequence started.
struct Listing { dir: u64, id: u32, list: Arc<Snap> }

#[derive(Default)]
struct Life {
    opens: BTreeMap<u64, u32>,
    /// No links left, still held (or not yet freed): on the volume's unlinked list.
    orphans: alloc::collections::BTreeSet<u64>,
    /// Being freed right now: an open must not find it.
    freeing: alloc::collections::BTreeSet<u64>,
    /// Among the orphans: made without a name (O_TMPFILE), so they may still get one. The number counts the rounds of the flusher
    /// until the inode may be freed: between its creation and its open nothing holds it.
    unnamed: BTreeMap<u64, u8>,
}
/// Rounds of the flusher (5 s each) an unnamed file waits for its first open.
const UNNAMED_ROUNDS: u8 = 3;

pub(crate) struct Names {
    gen: AtomicU64,
    /// Most recent last. Reserved at mount: nothing is allocated under the spin lock.
    dirs: Mutex<Vec<(u64, Loaded)>>,
    lists: kenv::TxMutex<Vec<Listing>>,
    list_id: AtomicUsize,
    /// A sleeping lock: its maps allocate.
    life: kenv::TxMutex<Life>,
    pub pages: kenv::Pages,
    /// 0: everything is in the log. Else 1 + the ticks since the first change that is not.
    age: AtomicUsize,
    /// An inode that could not be freed was reported.
    reap_logged: core::sync::atomic::AtomicBool,
}

impl Names {
    /// None: no memory.
    pub(crate) fn new() -> Option<Names> {
        let mut dirs = Vec::new();
        dirs.try_reserve_exact(DIRS_MAX).ok()?;
        Some(Names {
            gen: AtomicU64::new(0), dirs: Mutex::new(dirs), lists: kenv::TxMutex::new(Vec::new()), list_id: AtomicUsize::new(0),
            life: kenv::TxMutex::new(Life::default()), pages: kenv::Pages::new(), age: AtomicUsize::new(0),
            reap_logged: core::sync::atomic::AtomicBool::new(false),
        })
    }
    /// No unlinked inode waits to be freed or is being freed.
    pub(crate) fn none_unlinked(&self) -> bool { let l = self.life.lock(); l.orphans.is_empty() && l.freeing.is_empty() }
    pub(crate) fn is_open(&self, ino: u64) -> bool { self.life.lock().opens.contains_key(&ino) }
    /// Something was changed that is not in the log yet.
    pub(crate) fn note_change(&self) { let _ = self.age.compare_exchange(0, 1, Ordering::Relaxed, Ordering::Relaxed); }
    fn dir_get(&self, dir: u64) -> Option<Loaded> { self.dirs.lock().iter().find(|e| e.0 == dir).map(|e| e.1.clone()) }
    fn dir_forget(&self, dir: u64) {
        let mut g = self.dirs.lock();
        let at = g.iter().position(|x| x.0 == dir);
        let old = at.map(|i| g.remove(i));
        drop(g);
        drop(old);
    }
    /// (One at a time: the list keeps its memory, and each snapshot is freed without the lock.)
    pub(crate) fn drop_dirs(&self) -> usize {
        (0..DIRS_MAX).take_while(|_| { let old = self.dirs.lock().pop(); old.is_some() }).count()
    }
}

fn e(r: i32) -> Errno { Errno(-r) }

/// The inode as the log has it, as a snapshot in the cache. Under the transaction mutex. A free inode is ESTALE: whoever has
/// its number read it before the file went.
pub(crate) fn view(m: &XMount, xl: &XLog<rw::KDev>, ino: u64) -> core::result::Result<Arc<Inode>, LogError> {
    let raw = match xl.inode_view(ino) {
        Ok(r) => r,
        // its whole chunk may be gone, and the blocks be anything now
        Err(LogError::Corrupt(_)) if matches!(ops_ns::inode_allocated(xl, ino), Ok(false)) => return Err(LogError::Invalid("ESTALE")),
        Err(err) => return Err(err),
    };
    if be16(&raw, 2) == 0 { return Err(LogError::Invalid("ESTALE")); }
    let ip = Arc::new(Inode::from_view(&xl.sb, ino, raw)?);
    m.cache_put(ino, ip.clone());
    Ok(ip)
}

/// ESTALE for the number of an inode that was freed since the caller looked it up: a change must not touch what is there now.
pub(crate) fn live(xl: &XLog<rw::KDev>, ino: u64) -> core::result::Result<(), LogError> {
    if be16(&xl.inode_view(ino)?, 2) == 0 { return Err(LogError::Invalid("ESTALE")); }
    Ok(())
}

/// EAGAIN when owner, group or mode are not what the caller's rights were checked with (`IF_SAME`). In the hold that makes the change.
pub(crate) fn as_seen(xl: &XLog<rw::KDev>, ino: u64, seen: &SetAttr) -> core::result::Result<(), LogError> {
    if seen.mask & fscore::sa::IF_SAME != 0 {
        let d = Inode::from_view(&xl.sb, ino, xl.inode_view(ino)?).map_err(LogError::from)?.d;
        if !seen.same(d.uid, d.gid, d.mode as u32) { return Err(LogError::Busy); }
    }
    Ok(())
}

/// The inode `ino`, under the transaction mutex: what the cache holds is what the log has.
fn iget(m: &XMount, xl: &XLog<rw::KDev>, ino: u64) -> core::result::Result<Arc<Inode>, LogError> {
    let hit = m.icache.lock().get(&ino).cloned();
    match hit { Some(ip) => Ok(ip), None => view(m, xl, ino) }
}

fn load(rw: &rw::Rw, xl: &XLog<rw::KDev>, dir: u64) -> core::result::Result<Loaded, LogError> {
    if let Some(l) = rw.names.dir_get(dir) { return Ok(l); }
    let d = Dir::load(xl, dir)?;
    let large = d.form == Form::Node;
    let l = if large { Loaded::Large(Arc::new(d)) } else { Loaded::Small(Arc::new(Snap { parent: d.parent, ents: d.list(xl)? })) };
    let mut g = rw.names.dirs.lock();
    let is_large = |e: &(u64, Loaded)| matches!(e.1, Loaded::Large(_));
    let out = if large && g.iter().filter(|e| is_large(e)).count() >= LARGE_MAX { g.iter().position(is_large) } else if g.len() >= DIRS_MAX { Some(0) } else { None };
    let old = out.map(|i| g.remove(i));
    g.push((dir, l.clone()));
    drop(g);
    drop(old);
    Ok(l)
}

/// The inode `name` has in `s`.
fn find(s: &Snap, dir: u64, name: &[u8]) -> Option<u64> {
    match name {
        b"." => Some(dir),
        b".." => Some(s.parent),
        _ => s.ents.iter().find(|x| x.name == name).map(|x| x.ino),
    }
}

/// The inode `name` has in `dir`, under the transaction mutex.
fn find_now(rw: &rw::Rw, xl: &XLog<rw::KDev>, dir: u64, name: &[u8]) -> core::result::Result<Option<u64>, LogError> {
    Ok(match load(rw, xl, dir)? {
        Loaded::Small(s) => find(&s, dir, name),
        Loaded::Large(d) => match name {
            b"." => Some(dir),
            b".." => Some(d.parent),
            _ => d.lookup(xl, name)?.map(|x| x.ino),
        },
    })
}

pub(crate) fn lookup(m: &XMount, rw: &rw::Rw, dir: u64, name: &[u8]) -> R<Arc<Inode>> {
    for _ in 0..4 {
        let g0 = rw.names.gen.load(Ordering::Acquire);
        let Some(Loaded::Small(s)) = rw.names.dir_get(dir) else { break };
        let r = find(&s, dir, name).ok_or(fscore::ENOENT).and_then(|ino| m.iget(ino).map_err(e));
        if rw.names.gen.load(Ordering::Acquire) == g0 { return r; }
    }
    // no snapshot, or the directory tree keeps changing: with the changes held off
    rw.read(|xl| iget(m, xl, find_now(rw, xl, dir, name)?.ok_or(LogError::NotFound)?)).map_err(e)
}

/// The entries of a large directory from the place `at` on, `skip` of them left out. False: nothing was handed over because the
/// directory is not (or no longer) large.
fn scan(rw: &rw::Rw, dir: u64, mut at: u64, mut skip: usize, sink: &mut dyn DirSink) -> R<bool> {
    let mut any = false;
    loop {
        // (the sink may write to user memory: not under the mutex)
        let Some((ents, next)) = rw.read(|xl| match load(rw, xl, dir)? { Loaded::Large(d) => d.scan(xl, at, SCAN_BLOCKS), Loaded::Small(_) => Ok(None) }).map_err(e)? else { return Ok(any) };
        for (behind, x) in &ents {
            if skip > 0 { skip -= 1; continue; }
            if !sink.push(&x.name, Ino(x.ino), fsimpl::dirkind(x.ftype), PLACE | behind, None) { return Ok(true); }
            any = true;
        }
        match next { Some(n) => at = n, None => return Ok(true) }
    }
}

/// The cookie of an entry is `listing << 32 | index of the next one`. The listing stays what it was when the sequence began, so
/// a task that removes what it lists (rm -r) misses nothing; one that was dropped goes on in the directory as it is now.
/// In a large directory it is the place behind the entry, which stays valid while the directory is large. One that shrinks below
/// that during a sequence is listed from its start again: names can come twice then, none is missed.
pub(crate) fn readdir(rw: &rw::Rw, dir: u64, cookie: u64, sink: &mut dyn DirSink) -> R<()> {
    let n = &rw.names;
    let place = cookie & PLACE != 0;
    if place && scan(rw, dir, cookie & (PLACE - 1), 0, sink)? { return Ok(()); }
    let (mut id, mut i) = if place { (0, 0) } else { ((cookie >> 32) as u32, cookie as u32 as usize) };
    let held = if id == 0 { None } else { n.lists.lock().iter().find(|l| l.dir == dir && l.id == id).map(|l| l.list.clone()) };
    let s = match held {
        Some(l) => l,
        None => loop {
            let small = match n.dir_get(dir) {
                Some(Loaded::Small(s)) => Some(s),
                Some(Loaded::Large(_)) => None,
                None => rw.read(|xl| Ok(match load(rw, xl, dir)? { Loaded::Small(s) => Some(s), Loaded::Large(_) => None })).map_err(e)?,
            };
            let Some(s) = small else {
                if scan(rw, dir, 0, i, sink)? { return Ok(()); }
                continue; // it shrank in between
            };
            // positive as an off_t, never 0, below PLACE
            id = (n.list_id.fetch_add(1, Ordering::Relaxed) as u32 & 0x1fff_ffff) + 1;
            let mut g = n.lists.lock();
            let same = g.iter().filter(|x| x.dir == dir).count();
            let out = if same >= LISTS_PER_DIR { g.iter().position(|x| x.dir == dir) } else if g.len() >= LISTS_MAX { Some(0) } else { None };
            let old = out.map(|k| g.remove(k));
            g.push(Listing { dir, id, list: s.clone() });
            drop(g);
            drop(old);
            break s;
        }
    };
    loop {
        let (name, ino, ft): (&[u8], u64, u8) = match i {
            0 => (&b"."[..], dir, xfs_core::dir::FT_DIR),
            1 => (&b".."[..], s.parent, xfs_core::dir::FT_DIR),
            _ => match s.ents.get(i - 2) { Some(x) => (&x.name[..], x.ino, x.ftype), None => break },
        };
        i += 1;
        if !sink.push(name, Ino(ino), fsimpl::dirkind(ft), (id as u64) << 32 | i as u64, None) { break; }
    }
    Ok(())
}

pub(crate) fn readlink(rw: &rw::Rw, ino: u64) -> R<Vec<u8>> { rw.read(|xl| ops_ns::readlink(xl, ino)).map_err(e) }

// ── open inodes ───────────────────────────────────────────────────────────────────────────────

/// An open handle on `ino`. ESTALE: the inode went (or is another file by now, `gen`) since the caller looked its name up.
pub(crate) fn open(m: &XMount, rw: &rw::Rw, ino: u64, gen: Option<u32>) -> R<Arc<Inode>> {
    // (a task killed between the locks would leave its count behind)
    let _whole = kenv::Finish::new();
    {
        let mut l = rw.names.life.lock();
        if l.freeing.contains(&ino) { return Err(fscore::ESTALE); }
        *l.opens.entry(ino).or_insert(0) += 1;
        if let Some(n) = l.unnamed.get_mut(&ino) { *n = 0; }
    }
    let r = m.iget(ino).map_err(e).and_then(|ip| {
        let bad = gen.map_or(false, |g| g != ip.d.gen) || (ip.d.nlink == 0 && !rw.names.life.lock().orphans.contains(&ino));
        if bad { Err(fscore::ESTALE) } else { Ok(ip) }
    });
    if r.is_err() { close(m, rw, ino); }
    r
}

pub(crate) fn close(m: &XMount, rw: &rw::Rw, ino: u64) {
    let _whole = kenv::Finish::new();
    let gone = {
        let mut l = rw.names.life.lock();
        let last = match l.opens.get_mut(&ino) { Some(n) if *n > 1 => { *n -= 1; false } Some(_) => { l.opens.remove(&ino); true } None => false };
        if !last { return; }
        l.orphans.contains(&ino)
    };
    let mut g = rw.names.lists.lock();
    let old: Vec<Listing> = g.extract_if(.., |x| x.dir == ino).collect();
    drop(g);
    drop(old);
    if gone { reap(m, rw, ino, false); } else if kenv::can_noscope() || kenv::in_noscope() {
        // (what fails here is tried again by the flusher)
        if let Ok(f) = data::File::new(m, ino) { let _ = f.finish(); }
    }
}

/// Free `ino` if it has no links and nothing holds it (`end`: the mount ends, nothing can hold it). True: there was no memory.
fn reap(m: &XMount, rw: &rw::Rw, ino: u64, end: bool) -> bool {
    // a task that may not sleep leaves it to the tick
    if !kenv::in_noscope() && !kenv::can_noscope() && !end { return false; }
    let n = &rw.names;
    // An inode in `freeing` cannot be opened: a task killed between the locks would leave it there.
    let _whole = kenv::Finish::new();
    {
        let mut l = n.life.lock();
        if !end && (l.opens.contains_key(&ino) || l.unnamed.get(&ino).is_some_and(|n| *n != 0)) { return false; }
        // Another task (the flusher) may be on its way to free it: whoever comes first to the mutex does. An unlink that went back
        // here before that would leave a full volume full for the next caller.
        if !l.orphans.remove(&ino) && !l.freeing.contains(&ino) { return false; }
        l.freeing.insert(ino);
    }
    // Asked after the inode is closed to new opens: a mapping needs an open file.
    if !end && n.pages.mapped(ino) {
        let mut l = n.life.lock();
        // (another task may have found it unmapped meanwhile and freed it)
        if l.freeing.remove(&ino) { l.orphans.insert(ino); }
        return false;
    }
    let mut ran = false;
    let mut free = || rw.with(|xl| {
        ran = true;
        // the end of the mount took it over and freed it
        if !n.life.lock().freeing.contains(&ino) { return Ok(()); }
        // the number may stand for a newer file by now, unlinked and still mapped
        if !end && n.pages.mapped(ino) {
            let mut l = n.life.lock();
            if l.freeing.remove(&ino) { l.orphans.insert(ino); }
            return Ok(());
        }
        n.gen.fetch_add(1, Ordering::AcqRel);
        m.cache_forget(ino);
        n.dir_forget(ino);
        if let Some(d) = &rw.data { d.forget(xl, ino); }
        let r = ops_ns::release(xl, &CFG, ino);
        // before the mutex goes: the next create may get this number
        n.pages.forget(ino);
        rw.publish(xl);
        n.gen.fetch_add(1, Ordering::AcqRel);
        let mut l = n.life.lock();
        l.freeing.remove(&ino);
        // nothing was changed, or a part of the blocks is free and the inode still on the unlinked list: the tick goes on
        if r.is_err() { l.orphans.insert(ino); } else { l.unnamed.remove(&ino); }
        r
    });
    let r = match &rw.data { Some(d) => d.blocks_go(free), None => free() };
    let Err(err) = r else { return false };
    if !ran {
        let mut l = n.life.lock();
        if l.freeing.remove(&ino) { l.orphans.insert(ino); }
    }
    if err != ENOMEM && err != EAGAIN && !n.reap_logged.swap(true, Ordering::Relaxed) {
        kenv::log("[XFS] an unlinked inode could not be freed, trying again later\n");
    }
    err == ENOMEM
}

/// Free every unlinked inode nothing holds any more. True: none is left, and no other task is just freeing one.
pub(crate) fn reap_all(m: &XMount, rw: &rw::Rw, end: bool) -> bool { reap_some(m, rw, end, END_TRIES) }

/// `tries`: at the end of a mount no tick comes any more, so a lack of memory is waited for here.
fn reap_some(m: &XMount, rw: &rw::Rw, end: bool, tries: u32) -> bool {
    let list: Vec<u64> = {
        let mut l = rw.names.life.lock();
        // what another task is just freeing: whoever comes first to the mutex does it
        if end { let mut f = core::mem::take(&mut l.freeing); l.orphans.append(&mut f); }
        l.orphans.iter().copied().collect()
    };
    let mut short = false;
    for ino in list { short |= reap(m, rw, ino, end); }
    if short && end && tries > 1 {
        rw.wait_for_memory(END_PAUSE_MS);
        return reap_some(m, rw, end, tries - 1);
    }
    rw.names.none_unlinked()
}

/// The periodic flusher's round.
pub(crate) fn tick(m: &XMount, rw: &rw::Rw) -> R<()> {
    for n in rw.names.life.lock().unnamed.values_mut() { *n = n.saturating_sub(1); }
    reap_all(m, rw, false);
    let r = data::settle_all(m, rw, false);
    let a = rw.names.age.load(Ordering::Relaxed);
    if a == 0 { return r; }
    if a <= FORCE_TICKS { let _ = rw.names.age.compare_exchange(a, a + 1, Ordering::Relaxed, Ordering::Relaxed); return r; }
    r.and(force(rw))
}

/// Everything changed so far goes to the log, durably.
pub(crate) fn force(rw: &rw::Rw) -> R<()> {
    // (a task killed in between would leave changes nobody writes when their time is over)
    let _whole = kenv::Finish::new();
    let a = rw.names.age.swap(0, Ordering::AcqRel);
    let r = rw.force().map_err(e);
    if r.is_err() && a != 0 { rw.names.note_change(); }
    r
}

// ── changes ───────────────────────────────────────────────────────────────────────────────────

/// Run `f`, which changes the directories `dirs` and the inode `ino`, as one change of the namespace.
fn change<T>(m: &XMount, rw: &rw::Rw, dirs: &[u64], ino: Option<u64>, f: impl FnOnce(&mut XLog<rw::KDev>) -> core::result::Result<T, LogError>) -> R<T> {
    let n = &rw.names;
    rw.with(|xl| {
        n.gen.fetch_add(1, Ordering::AcqRel);
        for &d in dirs { m.cache_forget(d); n.dir_forget(d); }
        if let Some(i) = ino { m.cache_forget(i); }
        let r = f(xl);
        if let Some(i) = xl.unfreed.take() { n.life.lock().orphans.insert(i); }
        // `f` may have read a directory into a snapshot before it changed it
        for &d in dirs { n.dir_forget(d); }
        rw.publish(xl);
        n.gen.fetch_add(1, Ordering::AcqRel);
        r
    }).map_err(e)
}

/// The time of the last write of `ino` goes into the inode before a change with a later one.
pub(crate) fn log_stamp(m: &XMount, rw: &rw::Rw, xl: &mut XLog<rw::KDev>, ino: u64) -> core::result::Result<(), LogError> {
    match &rw.data { Some(d) => d.log_stamp(m, xl, ino), None => Ok(()) }
}

/// The inode `name` has now, with its snapshot dropped because the change is about it.
fn victim(m: &XMount, rw: &rw::Rw, xl: &mut XLog<rw::KDev>, dir: u64, name: &[u8]) -> core::result::Result<Option<u64>, LogError> {
    let i = find_now(rw, xl, dir, name)?;
    if let Some(i) = i { log_stamp(m, rw, xl, i)?; m.cache_forget(i); rw.names.dir_forget(i); }
    Ok(i)
}

/// After a name of `ino` went: its attributes while it lives, and note it for `reap` when that was the last one.
fn after_unlink(m: &XMount, rw: &rw::Rw, xl: &XLog<rw::KDev>, ino: u64) -> core::result::Result<Option<(u64, Attr)>, LogError> {
    let ip = view(m, xl, ino)?;
    if ip.d.nlink != 0 { return Ok(Some((ino, fsimpl::attr_of(m, &ip)))); }
    let mut l = rw.names.life.lock();
    l.orphans.insert(ino);
    Ok(l.opens.contains_key(&ino).then(|| (ino, fsimpl::attr_of(m, &ip))))
}

fn attr(m: &XMount, xl: &XLog<rw::KDev>, ino: u64) -> Option<Attr> { view(m, xl, ino).ok().map(|ip| fsimpl::attr_of(m, &ip)) }

pub(crate) fn create(m: &XMount, rw: &rw::Rw, dir: u64, name: &[u8], node: NewNode<'_>, mode: u32, cx: &Cx) -> R<(Entry, PostAttrs)> {
    let (perm, umask) = xattr::unpack_create_mode(mode as u64);
    // the target may be user memory: not touched under the mutex
    let target: Vec<u8> = match &node {
        NewNode::Symlink(t) => {
            let mut v = Vec::new();
            v.try_reserve_exact(t.len()).map_err(|_| fscore::ENOMEM)?;
            v.extend_from_slice(t);
            v
        }
        _ => Vec::new(),
    };
    let now = kenv::realtime();
    let n = &rw.names;
    change(m, rw, &[dir], None, |xl| {
        let dip = xl.inode_view(dir)?;
        let (dmode, dgid) = (be16(&dip, 2) as u32, be32(&dip, 12));
        let cr = Creds { uid: cx.fsuid, gid: cx.fsgid, umask };
        // a set-gid program for a group the caller is not in
        let strip = |ty: u32| (cx.strip_sgid(ty | perm as u32, dmode, dgid) & 0o7777) as u16;
        let dev = |ty: u32, d: u64| ((ty as u16) | strip(ty), kenv::dev_major_minor(d));
        let ino = match node {
            NewNode::Reg => ops_ns::create_file(xl, &CFG, dir, name, strip(fscore::S_IFREG), &cr, None, now)?,
            NewNode::Dir => ops_ns::mkdir(xl, &CFG, dir, name, perm & 0o1777, &cr, None, now)?,
            NewNode::Symlink(_) => ops_ns::symlink(xl, &CFG, dir, name, &target, &cr, now)?,
            NewNode::Tmpfile => {
                let ino = ops_ns::tmpfile(xl, &CFG, dir, strip(fscore::S_IFREG), &cr, now)?;
                let mut l = n.life.lock();
                l.orphans.insert(ino);
                l.unnamed.insert(ino, UNNAMED_ROUNDS);
                ino
            }
            NewNode::Chr(d) => { let (md, dv) = dev(fscore::S_IFCHR, d); ops_ns::mknod(xl, &CFG, dir, name, md, dv, &cr, now)? }
            NewNode::Whiteout => { let (md, dv) = dev(fscore::S_IFCHR, 0); ops_ns::mknod(xl, &CFG, dir, name, md, dv, &cr, now)? }
            NewNode::Blk(d) => { let (md, dv) = dev(fscore::S_IFBLK, d); ops_ns::mknod(xl, &CFG, dir, name, md, dv, &cr, now)? }
            NewNode::Fifo => { let (md, dv) = dev(fscore::S_IFIFO, 0); ops_ns::mknod(xl, &CFG, dir, name, md, dv, &cr, now)? }
            NewNode::Sock => { let (md, dv) = dev(fscore::S_IFSOCK, 0); ops_ns::mknod(xl, &CFG, dir, name, md, dv, &cr, now)? }
        };
        let ip = view(m, xl, ino)?;
        Ok((fsimpl::entry_of(m, &ip), PostAttrs { dir: attr(m, xl, dir), ..PostAttrs::NONE }))
    })
}

pub(crate) fn link(m: &XMount, rw: &rw::Rw, ino: u64, dir: u64, name: &[u8]) -> R<(Entry, PostAttrs)> {
    let now = kenv::realtime();
    change(m, rw, &[dir], Some(ino), |xl| {
        log_stamp(m, rw, xl, ino)?;
        // (the generic layer refuses it for a file opened with O_EXCL)
        if rw.names.life.lock().unnamed.contains_key(&ino) {
            ops_ns::link_tmpfile(xl, &CFG, dir, name, ino, now)?;
            let mut l = rw.names.life.lock();
            l.unnamed.remove(&ino);
            l.orphans.remove(&ino);
        } else { ops_ns::link(xl, &CFG, dir, name, ino, now)?; }
        let ip = view(m, xl, ino)?;
        Ok((fsimpl::entry_of(m, &ip), PostAttrs { dir: attr(m, xl, dir), ..PostAttrs::NONE }))
    })
}

pub(crate) fn unlink(m: &XMount, rw: &rw::Rw, dir: u64, name: &[u8], rmdir: bool) -> R<PostAttrs> {
    let now = kenv::realtime();
    let (ino, pa) = change(m, rw, &[dir], None, |xl| {
        victim(m, rw, xl, dir, name)?;
        let ino = if rmdir { ops_ns::rmdir(xl, &CFG, dir, name, now)? } else { ops_ns::unlink(xl, &CFG, dir, name, now)?.0 };
        let victim = after_unlink(m, rw, xl, ino)?;
        Ok((ino, PostAttrs { dir: attr(m, xl, dir), dir2: None, victim }))
    })?;
    reap(m, rw, ino, false);
    Ok(pa)
}

pub(crate) fn rename(m: &XMount, rw: &rw::Rw, od: u64, on: &[u8], nd: u64, nn: &[u8], f: RenameFlags) -> R<PostAttrs> {
    let now = kenv::realtime();
    let (over, pa) = change(m, rw, &[od, nd], None, |xl| {
        // (a directory that moves gets another "..")
        let src = victim(m, rw, xl, od, on)?;
        let dst = victim(m, rw, xl, nd, nn)?;
        ops_ns::rename(xl, &CFG, od, on, nd, nn, f.0, now)?;
        let over = dst.filter(|d| Some(*d) != src);
        if let Some(d) = over { after_unlink(m, rw, xl, d)?; }
        Ok((over, PostAttrs { dir: attr(m, xl, od), dir2: if nd != od { attr(m, xl, nd) } else { None }, victim: None }))
    })?;
    if let Some(d) = over { reap(m, rw, d, false); }
    Ok(pa)
}

/// Set (`Some`) or remove an extended attribute; an ACL comes in the user-space form with kernel ids. Only while the
/// inode is as in `seen` ([`as_seen`]).
pub(crate) fn xattr(m: &XMount, rw: &rw::Rw, ino: u64, ns: XattrNs, name: &[u8], v: Option<(&[u8], u32)>, seen: &SetAttr) -> R<()> {
    let pre: &[u8] = match ns { XattrNs::User => b"user.", XattrNs::Trusted => b"trusted.", XattrNs::Security => b"security.", XattrNs::System => b"system." };
    let mut full = Vec::new();
    full.try_reserve_exact(pre.len() + name.len()).map_err(|_| fscore::ENOMEM)?;
    full.extend_from_slice(pre);
    full.extend_from_slice(name);
    let now = kenv::realtime();
    change(m, rw, &[], Some(ino), |xl| {
        live(xl, ino)?;
        as_seen(xl, ino, seen)?;
        log_stamp(m, rw, xl, ino)?;
        match v {
            Some((val, flags)) => {
                // Set-gid goes first, and comes back if the ACL is refused: ended in between, the file has a bit too few and
                // never one too many. (The permission bits stay, so an ACL that is there is not touched by this.)
                let mode = be16(&xl.inode_view(ino)?, 2);
                let kept = mode & !(seen.acl_drops() as u16);
                let bits = |m: u16| ops_ns::SetAttr { mode: Some(m & 0o7777), ..Default::default() };
                if kept != mode { ops_ns::setattr(xl, &CFG, ino, &bits(kept), now)?; }
                let r = ops_ns::xattr_set(xl, &CFG, ino, &full, val, flags, now);
                if r.is_err() && kept != mode { let _ = ops_ns::setattr(xl, &CFG, ino, &bits(mode), now); }
                r
            }
            None => ops_ns::xattr_remove(xl, &CFG, ino, &full, now),
        }
    })
}
