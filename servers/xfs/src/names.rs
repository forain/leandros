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
use fscore::{Attr, Cx, DirSink, Entry, Errno, Ino, NewNode, PostAttrs, RenameFlags, XattrNs, R};
use xfs_core::util::{be16, be32};
use xfs_log::dir::{DEnt, Dir};
use xfs_log::ops_ns::{self, Creds, NsCfg};

const CFG: NsCfg = NsCfg { read_only: false };
/// Directory snapshots kept (the forms the writer knows end near 500 entries).
const DIRS_MAX: usize = 64;
/// Listings in progress kept per mount and per directory.
const LISTS_MAX: usize = 128;
const LISTS_PER_DIR: usize = 8;
/// Ticks of the periodic flusher (5 s each) until a change nobody synced goes to the log: 30 s, as Linux's xfssyncd.
const FORCE_TICKS: usize = 6;

/// A directory as the last change left it.
pub(crate) enum Snap {
    Model { parent: u64, ents: Vec<DEnt> },
    /// A form the writer does not know, so it never changes it: the home blocks are current.
    Home,
}

/// What a getdents sequence walks: the directory as it was when the sequence started.
#[derive(Clone)]
enum List {
    Model(Arc<Snap>),
    Home(Arc<Vec<xfs_core::read::DirEnt>>),
}

struct Listing { dir: u64, id: u32, list: List }

#[derive(Default)]
struct Life {
    opens: BTreeMap<u64, u32>,
    /// No links left, still held (or not yet freed): on the volume's unlinked list.
    orphans: alloc::collections::BTreeSet<u64>,
    /// Being freed right now: an open must not find it.
    freeing: alloc::collections::BTreeSet<u64>,
}

pub(crate) struct Names {
    gen: AtomicU64,
    /// Most recent last.
    dirs: Mutex<Vec<(u64, Arc<Snap>)>>,
    lists: kenv::TxMutex<Vec<Listing>>,
    list_id: AtomicUsize,
    /// A sleeping lock: its maps allocate.
    life: kenv::TxMutex<Life>,
    pub pages: kenv::Pages,
    /// 0: everything is in the log. Else 1 + the ticks since the first change that is not.
    age: AtomicUsize,
}

impl Names {
    pub(crate) fn new() -> Names {
        Names {
            gen: AtomicU64::new(0), dirs: Mutex::new(Vec::new()), lists: kenv::TxMutex::new(Vec::new()), list_id: AtomicUsize::new(0),
            life: kenv::TxMutex::new(Life::default()), pages: kenv::Pages::new(), age: AtomicUsize::new(0),
        }
    }
    /// Something was changed that is not in the log yet.
    pub(crate) fn note_change(&self) { let _ = self.age.compare_exchange(0, 1, Ordering::Relaxed, Ordering::Relaxed); }
    fn dir_get(&self, dir: u64) -> Option<Arc<Snap>> { self.dirs.lock().iter().find(|e| e.0 == dir).map(|e| e.1.clone()) }
    fn dir_forget(&self, dir: u64) {
        let mut g = self.dirs.lock();
        let at = g.iter().position(|x| x.0 == dir);
        let old = at.map(|i| g.remove(i));
        drop(g);
        drop(old);
    }
    pub(crate) fn drop_dirs(&self) -> usize { let old = core::mem::take(&mut *self.dirs.lock()); old.len() }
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

fn load(rw: &rw::Rw, xl: &XLog<rw::KDev>, dir: u64) -> core::result::Result<Arc<Snap>, LogError> {
    if let Some(s) = rw.names.dir_get(dir) { return Ok(s); }
    let s = Arc::new(match Dir::load(xl, dir) {
        Ok(d) => Snap::Model { parent: d.parent, ents: d.try_list()? },
        Err(LogError::Unsupported(_)) => Snap::Home,
        Err(err) => return Err(err),
    });
    let mut g = rw.names.dirs.lock();
    let old = if g.len() >= DIRS_MAX { Some(g.remove(0)) } else { None };
    g.push((dir, s.clone()));
    drop(g);
    drop(old);
    Ok(s)
}

fn snap(rw: &rw::Rw, dir: u64) -> R<Arc<Snap>> {
    if let Some(s) = rw.names.dir_get(dir) { return Ok(s); }
    rw.read(|xl| load(rw, xl, dir)).map_err(e)
}

/// The inode `name` has in `s`; None: the caller must ask the home blocks.
fn find(s: &Snap, dir: u64, name: &[u8]) -> Option<Option<u64>> {
    let Snap::Model { parent, ents } = s else { return None };
    Some(match name {
        b"." => Some(dir),
        b".." => Some(*parent),
        _ => ents.iter().find(|x| x.name == name).map(|x| x.ino),
    })
}

fn find_home(m: &XMount, dp: &Inode, name: &[u8]) -> R<Option<u64>> { Ok(m.fs.lookup(dp, name).map_err(|x| e(errno_of(x)))?.map(|x| x.ino)) }

pub(crate) fn lookup(m: &XMount, rw: &rw::Rw, dir: u64, name: &[u8]) -> R<Arc<Inode>> {
    for _ in 0..4 {
        let g0 = rw.names.gen.load(Ordering::Acquire);
        let r = (|| {
            let s = snap(rw, dir)?;
            let ino = match find(&s, dir, name) { Some(x) => x, None => find_home(m, &*m.iget(dir).map_err(e)?, name)? };
            m.iget(ino.ok_or(fscore::ENOENT)?).map_err(e)
        })();
        if rw.names.gen.load(Ordering::Acquire) == g0 { return r; }
    }
    // the directory tree keeps changing: with the changes held off
    rw.read(|xl| {
        let s = load(rw, xl, dir)?;
        let ino = match find(&s, dir, name) {
            Some(x) => x,
            None => { let dp = view(m, xl, dir)?; m.fs.lookup(&dp, name)?.map(|x| x.ino) }
        };
        view(m, xl, ino.ok_or(LogError::NotFound)?)
    }).map_err(e)
}

/// The cookie of an entry is `listing << 32 | index of the next one`. The listing stays what it was when the sequence began, so
/// a task that removes what it lists (rm -r) misses nothing; one that was dropped goes on in the directory as it is now.
pub(crate) fn readdir(m: &XMount, rw: &rw::Rw, dir: u64, cookie: u64, sink: &mut dyn DirSink) -> R<()> {
    let n = &rw.names;
    let (mut id, mut i) = ((cookie >> 32) as u32, cookie as u32 as usize);
    let held = if cookie == 0 { None } else { n.lists.lock().iter().find(|l| l.dir == dir && l.id == id).map(|l| l.list.clone()) };
    let list = match held {
        Some(l) => l,
        None => {
            let s = snap(rw, dir)?;
            let l = match &*s {
                Snap::Model { .. } => List::Model(s),
                Snap::Home => List::Home(Arc::new(m.fs.readdir(&*m.iget(dir).map_err(e)?).map_err(|x| e(errno_of(x)))?)),
            };
            // positive as an off_t, never 0
            id = (n.list_id.fetch_add(1, Ordering::Relaxed) as u32 & 0x3fff_ffff) + 1;
            let mut g = n.lists.lock();
            let same = g.iter().filter(|x| x.dir == dir).count();
            let out = if same >= LISTS_PER_DIR { g.iter().position(|x| x.dir == dir) } else if g.len() >= LISTS_MAX { Some(0) } else { None };
            let old = out.map(|k| g.remove(k));
            g.push(Listing { dir, id, list: l.clone() });
            drop(g);
            drop(old);
            l
        }
    };
    loop {
        let (name, ino, ft): (&[u8], u64, u8) = match &list {
            List::Home(v) => match v.get(i) { Some(x) => (&x.name[..], x.ino, x.ftype), None => break },
            List::Model(s) => {
                let Snap::Model { parent, ents } = &**s else { break };
                match i {
                    0 => (&b"."[..], dir, xfs_core::dir::FT_DIR),
                    1 => (&b".."[..], *parent, xfs_core::dir::FT_DIR),
                    _ => match ents.get(i - 2) { Some(x) => (&x.name[..], x.ino, x.ftype), None => break },
                }
            }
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
    {
        let mut l = rw.names.life.lock();
        if l.freeing.contains(&ino) { return Err(fscore::ESTALE); }
        *l.opens.entry(ino).or_insert(0) += 1;
    }
    let r = m.iget(ino).map_err(e).and_then(|ip| {
        let bad = gen.map_or(false, |g| g != ip.d.gen) || (ip.d.nlink == 0 && !rw.names.life.lock().orphans.contains(&ino));
        if bad { Err(fscore::ESTALE) } else { Ok(ip) }
    });
    if r.is_err() { close(m, rw, ino); }
    r
}

pub(crate) fn close(m: &XMount, rw: &rw::Rw, ino: u64) {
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
    if gone { reap(m, rw, ino, false); }
}

/// Free `ino` if it has no links and nothing holds it (`end`: the mount ends, nothing can hold it).
fn reap(m: &XMount, rw: &rw::Rw, ino: u64, end: bool) {
    // a task that may not sleep leaves it to the tick
    if !kenv::in_noscope() && !kenv::can_noscope() && !end { return; }
    let n = &rw.names;
    {
        let mut l = n.life.lock();
        if (!end && l.opens.contains_key(&ino)) || !l.orphans.remove(&ino) { return; }
        l.freeing.insert(ino);
    }
    // Asked after the inode is closed to new opens: a mapping needs an open file.
    if !end && n.pages.mapped(ino) {
        let mut l = n.life.lock();
        l.freeing.remove(&ino);
        l.orphans.insert(ino);
        return;
    }
    let r = rw.with(|xl| {
        n.gen.fetch_add(1, Ordering::AcqRel);
        m.cache_forget(ino);
        n.dir_forget(ino);
        let r = ops_ns::release(xl, &CFG, ino);
        // before the mutex goes: the next create may get this number
        n.pages.forget(ino);
        rw.publish(xl);
        n.gen.fetch_add(1, Ordering::AcqRel);
        r
    });
    let mut l = n.life.lock();
    l.freeing.remove(&ino);
    match r {
        Ok(()) => {}
        // nothing was changed, or a part of the blocks is free and the inode still on the unlinked list: the tick goes on
        Err(ENOMEM) | Err(EAGAIN) => { l.orphans.insert(ino); }
        Err(_) => { drop(l); kenv::log("[XFS] an unlinked inode could not be freed\n"); }
    }
}

/// Free every unlinked inode nothing holds any more. True: none is left.
pub(crate) fn reap_all(m: &XMount, rw: &rw::Rw, end: bool) -> bool {
    let list: Vec<u64> = rw.names.life.lock().orphans.iter().copied().collect();
    for ino in list { reap(m, rw, ino, end); }
    rw.names.life.lock().orphans.is_empty()
}

/// The periodic flusher's round.
pub(crate) fn tick(m: &XMount, rw: &rw::Rw) -> R<()> {
    reap_all(m, rw, false);
    let a = rw.names.age.load(Ordering::Relaxed);
    if a == 0 { return Ok(()); }
    if a <= FORCE_TICKS { let _ = rw.names.age.compare_exchange(a, a + 1, Ordering::Relaxed, Ordering::Relaxed); return Ok(()); }
    force(rw)
}

/// Everything changed so far goes to the log, durably.
pub(crate) fn force(rw: &rw::Rw) -> R<()> {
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
        // `f` may have read a directory into a snapshot before it changed it
        for &d in dirs { n.dir_forget(d); }
        rw.publish(xl);
        n.gen.fetch_add(1, Ordering::AcqRel);
        r
    }).map_err(e)
}

/// The inode `name` has now, with its snapshot dropped because the change is about it. None: no such name, or a directory the
/// writer cannot change (it says so itself).
fn victim(m: &XMount, rw: &rw::Rw, xl: &XLog<rw::KDev>, dir: u64, name: &[u8]) -> core::result::Result<Option<u64>, LogError> {
    let s = load(rw, xl, dir)?;
    let i = find(&s, dir, name).flatten();
    if let Some(i) = i { m.cache_forget(i); rw.names.dir_forget(i); }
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
            NewNode::Tmpfile => return Err(LogError::Invalid("EOPNOTSUPP")),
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
        ops_ns::link(xl, &CFG, dir, name, ino, now)?;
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

/// Set (`Some`) or remove an extended attribute; an ACL comes in the user-space form with kernel ids.
pub(crate) fn xattr(m: &XMount, rw: &rw::Rw, ino: u64, ns: XattrNs, name: &[u8], v: Option<(&[u8], u32)>) -> R<()> {
    let pre: &[u8] = match ns { XattrNs::User => b"user.", XattrNs::Trusted => b"trusted.", XattrNs::Security => b"security.", XattrNs::System => b"system." };
    let mut full = Vec::new();
    full.try_reserve_exact(pre.len() + name.len()).map_err(|_| fscore::ENOMEM)?;
    full.extend_from_slice(pre);
    full.extend_from_slice(name);
    let now = kenv::realtime();
    change(m, rw, &[], Some(ino), |xl| {
        live(xl, ino)?;
        match v {
            Some((val, flags)) => ops_ns::xattr_set(xl, &CFG, ino, &full, val, flags, now),
            None => ops_ns::xattr_remove(xl, &CFG, ino, &full, now),
        }
    })
}
