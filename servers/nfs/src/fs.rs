//! `NfsFs`: the node table (file handle <-> inode number), attribute and ACCESS caches, and the namespace operations.
//!
//! The server decides who may do what: directories are gated (`ATTR_GATED`), so that a walk through cached names still asks ACCESS.
//! `st` is a spin lock over plain data; it is never held across a request, a call into `Serve` or a page-cache call.
use alloc::boxed::Box;
use alloc::collections::BTreeMap;
use alloc::sync::{Arc, Weak};
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering::*};
use fscore::filemap::Mappings;
use fscore::*;
use nfs4::attr::{at, Attrs, SetAttrs, SetTime};
use nfs4::client::Config;
use nfs4::ops::Kind;
use nfs4::proto::{acc, ft, st as nst, valid_name, OPEN_READ, OPEN_WRITE};
use nfs4::{Client, Cred, Env, Error, Event, FileHandle, Locks, Open};
use spin::Mutex;

use crate::kenv::{self, MAX_NODES};
use crate::opts::Opts;

pub const NFS_MAGIC: u32 = 0x6969;
/// Nodes forgotten in one go when there are too many.
const TRIM: usize = 2048;
/// Longest link target that is kept with its node.
const LINK_KEPT: usize = 256;
/// Page-cache keys have 40 bits for the inode number. Numbers from here on are ours, for files whose own number is larger, is taken,
/// or belongs to another file system of the server.
const PRIV_BASE: u64 = 1 << 39;
const O_ACCMODE: u32 = 3;
const ALL_ACCESS: u32 = acc::READ | acc::LOOKUP | acc::MODIFY | acc::EXTEND | acc::DELETE | acc::EXECUTE;
/// ACCESS answers kept per node.
const ACC_CACHE: usize = 8;

/// An open file or directory of `Serve`.
pub(crate) struct Hd {
    pub open: Option<Arc<Open>>, pub cred: Cred,
    pub wr: bool,
    /// Opened for writing without permission to read: the page cache cannot be used.
    pub direct: bool,
    pub since: u32,
}
/// Size and mtime of data the server has not got yet.
#[derive(Clone, Copy)]
pub(crate) struct Local { pub size: u64, pub mtime_ns: i64 }

/// A file to remove: directory, name, and who removed it first.
type Silly = (FileHandle, Vec<u8>, Cred);

pub(crate) struct Node {
    pub fh: FileHandle, pub kind: u32,
    /// Last use for a request.
    used: u64,
    attr: Attr, change: u64, expires: u64, life: u64,
    /// When the attributes were applied; an answer asked for earlier than that is old.
    stamp: u64,
    /// We changed the object: the next change number is expected to be another one.
    mine: bool,
    access: Vec<(Cred, u32, u64)>,
    /// Where the object was found last. For directories also `..`.
    name: Option<(u64, Box<[u8]>)>,
    link: Option<Vec<u8>>,
    verf: [u8; 8],
    pub handles: BTreeMap<u64, Hd>,
    /// The open that writes back what is still dirty after the last writer closed.
    pub keep: Option<Arc<Open>>,
    pub local: Option<Local>,
    /// The record locks the server holds for us, and whether some of them have to be given back.
    pub locks: Option<Arc<Locks>>,
    pub lock_due: bool,
    /// Has pages in the cache.
    pub cached: bool,
    /// Renamed instead of removed while open: (directory, name) to remove after the last close.
    silly: Option<Silly>,
}
impl Node { fn idle(&self) -> bool { self.handles.is_empty() && self.keep.is_none() && self.local.is_none() && self.locks.is_none() && self.silly.is_none() } }

pub(crate) struct St { pub nodes: BTreeMap<u64, Node>, by_fh: BTreeMap<FileHandle, u64>, next_priv: u64, next_fh: u64, removals: Vec<Silly>,
    /// More nodes than this: some are forgotten.
    trim_at: usize }

/// Shared with the flush thread, which must not keep the mount alive.
pub(crate) struct Flusher {
    pub ev: Event,
    /// Write back everything dirty, not only what the last writer left.
    all: AtomicBool,
    stop: AtomicBool, running: AtomicBool,
}

pub struct NfsFs {
    pub(crate) c: Arc<Client>,
    pub(crate) env: Arc<dyn Env>,
    pub(crate) o: Opts,
    pub(crate) st: Mutex<St>,
    pub sv: kenv::ServeBind,
    pub(crate) maps: Mappings,
    pub(crate) gates: Mutex<alloc::collections::BTreeSet<u64>>,
    pub(crate) gate_ev: Event,
    pub(crate) fl: Arc<Flusher>,
    root: u64, fsid: (u64, u64),
    /// Last time a name was removed or replaced: older attributes of files with several names may show a wrong link count.
    unlinked: AtomicU64,
    /// Open files that the server would not keep after their removal.
    fragile: AtomicUsize,
    down: AtomicBool,
}

pub(crate) fn eno(e: Error) -> Errno { Errno(e.errno()) }
fn kind_of(t: u32) -> u32 { match t { ft::REG => S_IFREG, ft::DIR => S_IFDIR, ft::BLK => S_IFBLK, ft::CHR => S_IFCHR, ft::LNK => S_IFLNK, ft::SOCK => S_IFSOCK, _ => S_IFIFO } }
fn name_err(n: &[u8]) -> R<()> { if n.len() > 255 { Err(ENAMETOOLONG) } else if valid_name(n) { Ok(()) } else { Err(EINVAL) } }
/// The generation tells apart files that had the same number one after the other.
fn gen_of(fh: &FileHandle) -> u32 { fh.as_bytes().iter().fold(0x811c_9dc5u32, |h, b| (h ^ *b as u32).wrapping_mul(0x0100_0193)) | 1 }

fn attr_of(a: &Attrs, gen: u32) -> Attr {
    let kind = kind_of(a.ftype);
    let dev = matches!(kind, S_IFBLK | S_IFCHR);
    Attr {
        mode: kind | a.mode, nlink: a.nlink, uid: a.uid, gid: a.gid, rdev: if dev { kenv::makedev(a.rawdev.0, a.rawdev.1) } else { 0 }, size: a.size,
        blocks: if a.has(at::SPACE_USED) { a.space_used.div_ceil(512) } else { a.size.div_ceil(512) }, blksize: 4096, gen,
        atime_ns: a.atime_ns, mtime_ns: a.mtime_ns, ctime_ns: a.ctime_ns, btime_ns: a.btime_ns,
        // Directories are gated for searching, device nodes and FIFOs because `Serve` opens them without asking us.
        attributes: ATTR_NO_ACL | if dev || matches!(kind, S_IFDIR | S_IFIFO) { ATTR_GATED } else { 0 },
    }
}

impl NfsFs {
    pub fn mount(env: Arc<dyn Env>, o: Opts) -> R<Arc<NfsFs>> {
        let _f = kenv::Finish::new();
        let r = kenv::random();
        let mut owner = b"LeandrOS NFSv4.2 ".to_vec();
        for b in r { owner.extend_from_slice(&[b"0123456789abcdef"[(b >> 4) as usize], b"0123456789abcdef"[(b & 15) as usize]]); }
        let mut verifier = [0; 8];
        verifier.copy_from_slice(&r[..8]);
        let cfg = Config { owner, verifier, machine: kenv::machine_name(), timeo_ns: o.timeo_ns, soft: o.soft.then_some(o.retrans), rsize: o.rsize, wsize: o.wsize, leave_ns: o.leave_ns };
        let c = Client::start(env.clone(), cfg).map_err(eno)?;
        let (fh, a) = match c.mount_root(&o.path) { Ok(x) => x, Err(e) => { c.stop(); return Err(eno(e)); } };
        let mut fs = NfsFs {
            c, env, o, st: Mutex::new(St { nodes: BTreeMap::new(), by_fh: BTreeMap::new(), next_priv: PRIV_BASE, next_fh: 1, removals: Vec::new(), trim_at: MAX_NODES }),
            sv: kenv::ServeBind::new(), maps: Mappings::counted(), gates: Mutex::new(Default::default()), gate_ev: Event::new(),
            fl: Arc::new(Flusher { ev: Event::new(), all: AtomicBool::new(false), stop: AtomicBool::new(false), running: AtomicBool::new(false) }),
            root: 0, fsid: a.fsid, unlinked: AtomicU64::new(0), fragile: AtomicUsize::new(0), down: AtomicBool::new(false),
        };
        fs.root = fs.enter(&fh, &a, None, 0)?.ino.0;
        let fs = Arc::new(fs);
        let (w, fl, env) = (Arc::downgrade(&fs), fs.fl.clone(), fs.env.clone());
        fl.running.store(true, Release);
        if !fs.env.spawn("nfs-flush", Box::new(move || { flush_loop(&*env, &fl, &w); fl.running.store(false, Release); nfs4::env::signal(&*env, &fl.ev); })) {
            fs.fl.running.store(false, Release);
            return Err(ENOMEM); // Drop ends the client
        }
        Ok(fs)
    }

    pub(crate) fn err(&self, e: Error) -> Errno {
        // Linux: a `soft` mount reports EIO, `softerr` ETIMEDOUT.
        if e == Error::Os(110) && self.o.soft && !self.o.softerr { EIO } else { eno(e) }
    }
    pub(crate) fn cred(cx: &Cx) -> Cred {
        if cx.ngroups > 0 { return Cred::new(cx.fsuid, cx.fsgid, cx.groups()); }
        // Some callers of the generic layer leave the groups out.
        let c = kenv::cred_of(cx.pid);
        let n = (c.ngroups as usize).min(c.groups.len());
        if c.euid == cx.fsuid { Cred::new(cx.fsuid, cx.fsgid, &c.groups[..n]) } else { Cred::new(cx.fsuid, cx.fsgid, &[]) }
    }
    pub(crate) fn cred_now() -> Cred {
        let c = kenv::cred_of(kenv::current_pid());
        Cred::new(c.euid, c.egid, &c.groups[..(c.ngroups as usize).min(c.groups.len())])
    }
    pub(crate) fn node<T>(&self, ino: u64, f: impl FnOnce(&mut Node) -> T) -> R<T> { self.st.lock().nodes.get_mut(&ino).map(f).ok_or(ESTALE) }
    pub(crate) fn fh(&self, ino: Ino) -> R<FileHandle> { let now = self.env.now_ns(); self.node(ino.0, |n| { n.used = now; n.fh }) }
    /// Nodes in the table (tests, statistics).
    pub fn node_count(&self) -> usize { self.st.lock().nodes.len() }
    /// The server no longer knows the object: nothing cached about it is worth keeping.
    pub(crate) fn failed(&self, ino: Ino, e: Error) -> Errno {
        let e = self.err(e);
        if e == ESTALE {
            let _ = self.node(ino.0, |n| { n.expires = 0; n.access.clear(); });
            self.sv.drop_inode(ino.0);
        }
        e
    }

    // ---- attributes ----

    fn life(&self, kind: u32) -> (u64, u64) { if kind == S_IFDIR { self.o.acdir } else { self.o.acreg } }

    /// Take over attributes the server sent for `ino` in answer to a request made at `asked`. `own`: after a change of ours.
    /// Returns them as the caller should see them, and for how long.
    pub(crate) fn refresh(&self, ino: u64, a: &Attrs, asked: u64, own: bool) -> R<(Attr, u64)> {
        let now = self.env.now_ns();
        let (mut foreign, mut changed) = (false, false);
        let (out, ttl, kind, cached) = {
            let mut s = self.st.lock();
            let n = s.nodes.get_mut(&ino).ok_or(ESTALE)?;
            if n.kind != kind_of(a.ftype) { return Err(EIO); }
            if n.stamp > asked && a.change != n.change {
                // Something newer has been applied since; which one is right only another request can tell.
                n.expires = 0;
                n.mine |= own;
            } else {
                let (min, max) = self.life(n.kind);
                if a.change != n.change {
                    changed = true;
                    foreign = !own && !n.mine;
                    n.access.clear();
                    n.link = None;
                    n.life = min;
                } else { n.life = (n.life * 2).clamp(min, max); }
                n.mine = false;
                n.change = a.change;
                n.attr = attr_of(a, gen_of(&n.fh));
                n.expires = now + n.life;
                n.stamp = now;
            }
            (Self::shown(n), n.expires.saturating_sub(now), n.kind, n.cached)
        };
        if foreign && kind == S_IFDIR { self.sv.bump_ns_gen(); }
        if foreign && cached { self.drop_clean_pages(Ino(ino)); }
        if changed { self.sv.drop_inode(ino); }
        Ok((out, ttl))
    }
    fn shown(n: &Node) -> Attr {
        let mut a = n.attr;
        if let Some(l) = n.local { a.size = a.size.max(l.size); a.mtime_ns = l.mtime_ns; a.ctime_ns = l.mtime_ns; }
        a
    }
    /// Attributes that are still valid.
    fn cached_attr(&self, ino: u64) -> R<Option<(Attr, u64)>> {
        let (now, cut) = (self.env.now_ns(), self.unlinked.load(Relaxed));
        self.node(ino, |n| (now < n.expires && !(n.attr.nlink > 1 && n.kind != S_IFDIR && n.stamp <= cut)).then(|| (Self::shown(n), n.expires - now)))
    }
    pub(crate) fn attr(&self, ino: Ino) -> R<(Attr, u64)> {
        if let Some(x) = self.cached_attr(ino.0)? { return Ok(x); }
        self.fetch(ino)
    }
    fn fetch(&self, ino: Ino) -> R<(Attr, u64)> {
        let (fh, t) = (self.fh(ino)?, self.env.now_ns());
        let a = self.c.getattr(&Self::cred_now(), &fh).map_err(|e| self.failed(ino, e))?;
        self.refresh(ino.0, &a, t, false)
    }
    /// The next look at the attributes asks the server; `mine`: the change was ours.
    pub(crate) fn expire(&self, ino: Ino, mine: bool) { let _ = self.node(ino.0, |n| { n.expires = 0; n.mine |= mine; }); }

    /// We changed directory `dir`; `ci` is its change number before and after, if the server vouches for them.
    fn dir_changed(&self, dir: Ino, ci: Option<(u64, u64)>) {
        let same = self.node(dir.0, |n| {
            n.expires = 0;
            match ci { Some((before, after)) if before == n.change => { n.change = after; n.stamp = self.env.now_ns(); true } _ => false }
        });
        if same == Ok(false) { self.sv.bump_ns_gen(); }
    }

    // ---- nodes ----

    /// The node of file handle `fh`, made if needed, with fresh attributes.
    fn enter(&self, fh: &FileHandle, a: &Attrs, name: Option<(u64, &[u8])>, asked: u64) -> R<Entry> {
        if !a.usable() { return Err(EIO); }
        self.trim(false);
        let mut old = None;
        let ino = {
            let mut s = self.st.lock();
            let s = &mut *s;
            let ino = match s.by_fh.get(fh) {
                Some(i) => *i,
                None => {
                    let id = a.fileid;
                    let own = a.has(at::FILEID) && a.fsid == self.fsid && id != 0 && id < PRIV_BASE;
                    let free = match s.nodes.get(&id) { None => true, Some(n) => n.idle() && id != self.root };
                    let ino = if own && free { id } else {
                        // Not in use: the range is far larger than the table.
                        while s.nodes.contains_key(&s.next_priv) { s.next_priv = PRIV_BASE | (s.next_priv + 1) & (PRIV_BASE - 1); }
                        let i = s.next_priv;
                        s.next_priv = PRIV_BASE | (i + 1) & (PRIV_BASE - 1);
                        i
                    };
                    old = s.nodes.remove(&ino);
                    if let Some(o) = &old { s.by_fh.remove(&o.fh); }
                    s.by_fh.insert(*fh, ino);
                    s.nodes.insert(ino, Node { fh: *fh, kind: kind_of(a.ftype), used: asked, attr: attr_of(a, gen_of(fh)), change: a.change, expires: 0, life: 0, stamp: 0, mine: false,
                        access: Vec::new(), name: None, link: None, verf: [0; 8], handles: BTreeMap::new(), keep: None, local: None, locks: None, lock_due: false, cached: false, silly: None });
                    ino
                }
            };
            if let (Some((d, nm)), Some(n)) = (name, s.nodes.get_mut(&ino)) {
                if !matches!(&n.name, Some((x, y)) if *x == d && **y == *nm) { n.name = Some((d, nm.into())); }
            }
            ino
        };
        // The number had another owner before: what is cached under it is the old file's.
        if old.is_some() { self.forget_pages(ino); self.sv.drop_inode(ino); self.sv.bump_ns_gen(); }
        let (attr, ttl) = self.refresh(ino, a, asked, false)?;
        let names = if self.o.cache_pos { self.o.acdir.0 } else { 0 };
        Ok(Entry { ino: Ino(ino), gen: Gen(attr.gen), attr, entry_ttl_ns: names, attr_ttl_ns: ttl })
    }
    /// `enter` for a reply that may lack the attributes.
    fn enter_opt(&self, fh: &FileHandle, a: Option<Attrs>, name: Option<(u64, &[u8])>, asked: u64, cred: &Cred) -> R<Entry> {
        let a = match a { Some(a) => a, None => self.c.getattr(cred, fh).map_err(|e| self.err(e))? };
        self.enter(fh, &a, name, asked)
    }

    /// Forget nodes nobody uses: all but directories, or (over the limit) some of those that were not used for the longest time.
    /// A directory comes back by a new walk: the working directory of a task is a path. An overlay keeps the numbers of the files
    /// it uses and has no other claim on them: below one none is forgotten up to twice the limit, and the roots of its layers never are.
    fn trim(&self, all: bool) {
        let n = { let s = self.st.lock(); if !all && s.nodes.len() <= s.trim_at { return; } s.nodes.len() };
        let stacked = self.sv.stacked();
        if stacked && (all || n <= 2 * MAX_NODES) { return; }
        // The roots of the layers are used now, and what is used from now on stays.
        let (now, mut from) = (self.env.now_ns(), 0);
        while let Some(r) = self.sv.layer_root(from) {
            let _ = self.fh(Ino(r));
            let Some(next) = r.checked_add(1) else { break };
            from = next;
        }
        let gone: Vec<(u64, bool)> = {
            let mut s = self.st.lock();
            if !all && s.nodes.len() <= s.trim_at { return; }
            let useless = |i: u64, n: &Node| i != self.root && n.idle() && !(all && n.kind == S_IFDIR) && !(stacked && n.used >= now);
            let mut v: Vec<(u64, u64)> = Vec::new();
            if v.try_reserve_exact(s.nodes.len()).is_err() {
                drop(s);
                return self.trim_few(all, useless);
            }
            v.extend(s.nodes.iter().filter(|(i, n)| useless(**i, n)).map(|(i, n)| (n.stamp.max(n.used), *i)));
            if !all && v.len() > TRIM { v.select_nth_unstable(TRIM); v.truncate(TRIM); }
            let mut out = Vec::new();
            if out.try_reserve_exact(v.len()).is_err() { drop(s); return self.trim_few(all, useless); }
            for (_, i) in v { if let Some(n) = s.nodes.remove(&i) { s.by_fh.remove(&n.fh); out.push((i, n.cached)); } }
            // Most are in use: do not look through all of them again for each new one.
            s.trim_at = MAX_NODES.max(s.nodes.len() + TRIM / 2);
            // Under the lock: who misses a node finds the epoch moved and looks the name up again.
            if !out.is_empty() { self.sv.bump_ns_gen(); }
            out
        };
        for (i, cached) in gone { if cached { self.forget_pages(i); } }
    }

    /// `trim` without memory for a list: some at a time, in the order of the table.
    fn trim_few(&self, all: bool, useless: impl Fn(u64, &Node) -> bool) {
        loop {
            let mut few = [(0u64, false); 32];
            let mut n = 0;
            {
                let mut s = self.st.lock();
                for (i, x) in s.nodes.iter().filter(|(i, x)| useless(**i, x)).take(few.len()) { few[n] = (*i, x.cached); n += 1; }
                for (i, _) in &few[..n] { if let Some(x) = s.nodes.remove(i) { s.by_fh.remove(&x.fh); } }
                if n != 0 { self.sv.bump_ns_gen(); }
            }
            if n == 0 { return; }
            for (i, cached) in &few[..n] { if *cached { self.forget_pages(*i); } }
            if !all { return; }
        }
    }

    // ---- access ----

    /// May `cred` do all of `want` (`acc` bits) with `ino`? The answer of ACCESS, kept as long as the attributes.
    fn allowed(&self, ino: Ino, cred: &Cred, want: u32) -> R<()> {
        let now = self.env.now_ns();
        let (fh, hit, kind) = self.node(ino.0, |n| (n.fh, n.access.iter().find(|a| a.0 == *cred && a.2 > now).map(|a| a.1), n.kind))?;
        let bits = match hit {
            Some(b) => b,
            None => {
                let (b, a) = self.c.access(cred, &fh, ALL_ACCESS).map_err(|e| self.failed(ino, e))?;
                if let Some(a) = a { self.refresh(ino.0, &a, now, false)?; }
                let until = now + self.life(kind).0;
                let _ = self.node(ino.0, |n| {
                    n.access.retain(|a| a.0 != *cred && a.2 > now);
                    if n.access.len() >= ACC_CACHE { n.access.remove(0); }
                    n.access.push((*cred, b, until));
                });
                b
            }
        };
        if bits & want == want { Ok(()) } else { Err(EACCES) }
    }

    // ---- open files ----

    fn add_handle(&self, ino: Ino, h: Hd) -> R<Fh> {
        let mut s = self.st.lock();
        let id = s.next_fh;
        s.next_fh += 1;
        s.nodes.get_mut(&ino.0).ok_or(ESTALE)?.handles.insert(id, h);
        Ok(Fh(id))
    }
    fn hold(&self, ino: Ino, o: nfs4::client::Opened, cred: Cred, wr: bool, direct: bool) -> R<Fh> {
        let since = self.maps.get(ino).err.sample();
        let open = o.open.clone();
        if !o.keeps_unlinked { self.fragile.fetch_add(1, Relaxed); }
        match self.add_handle(ino, Hd { open: Some(o.open), cred, wr, direct, since }) {
            Ok(fh) => Ok(fh),
            Err(e) => { if !o.keeps_unlinked { self.fragile.fetch_sub(1, Relaxed); } self.c.close_soon(&open); Err(e) }
        }
    }

    fn do_open(&self, ino: Ino, flags: u32, cx: &Cx) -> R<(Fh, OpenFlags)> {
        let cred = Self::cred(cx);
        let (fh, kind, name) = self.node(ino.0, |n| (n.fh, n.kind, n.name.clone()))?;
        if kind == S_IFDIR {
            self.allowed(ino, &cred, acc::READ)?;
            return Ok((self.add_handle(ino, Hd { open: None, cred, wr: false, direct: false, since: 0 })?, OpenFlags(0)));
        }
        if kind != S_IFREG { return Err(ENXIO); }
        let (rd, wr) = (flags & O_ACCMODE != 1, flags & O_ACCMODE != 0);
        if kenv::exec_open() { self.allowed(ino, &cred, acc::EXECUTE)?; }
        // Opening by name notices that the name means another file by now; the first try with this name only.
        let by_name = match &name { Some((d, n)) => self.fh(Ino(*d)).ok().map(|d| (d, &n[..])), None => None };
        let t = self.env.now_ns();
        let ask = |access: u32| match by_name { Some((d, n)) => self.c.open_name(&cred, &d, n, access), None => self.c.open_fh(&cred, &fh, access) };
        // A writer reads as well (pages written in part), if it may.
        let (r, direct) = match ask(if wr { OPEN_READ | OPEN_WRITE } else { OPEN_READ }) {
            Err(Error::Nfs(nst::ACCESS)) if wr && !rd => (ask(OPEN_WRITE), true),
            r => (r, false),
        };
        let other = match &r {
            Ok(o) => o.fh != fh,
            Err(Error::Nfs(nst::NOENT | nst::STALE | nst::SYMLINK | nst::ISDIR | nst::NOTDIR | nst::WRONG_TYPE)) => by_name.is_some(),
            Err(_) => false,
        };
        if other {
            if let Ok(o) = r { self.c.close_soon(&o.open); }
            let _ = self.node(ino.0, |n| n.name = None);
            if let Some((d, n)) = &name { self.sv.inval_entry(*d, n); }
            return Err(ESTALE); // the generic layer looks the name up again
        }
        let o = r.map_err(|e| self.failed(ino, e))?;
        // Close-to-open: what others wrote and closed is seen from here on.
        match o.attrs { Some(a) => { if let Err(e) = self.refresh(ino.0, &a, t, false) { self.c.close_soon(&o.open); return Err(e); } } None => self.expire(ino, false) }
        Ok((self.hold(ino, o, cred, wr, direct)?, OpenFlags(0)))
    }

    fn do_release(&self, ino: Ino, fh: Fh) {
        let dirty = self.dirty(ino);
        let (h, idle) = {
            let mut s = self.st.lock();
            let Some(n) = s.nodes.get_mut(&ino.0) else { return };
            let Some(mut h) = n.handles.remove(&fh.0) else { return };
            // Data left (a mapping, or a close that was interrupted): the flush thread writes it with this open.
            if dirty && h.wr && n.keep.is_none() && !n.handles.values().any(|x| x.wr) { n.keep = h.open.take(); }
            // Locks were set through it that other programs still have: it is closed after the last of them.
            if let (Some(o), Some(l)) = (&h.open, &n.locks) { if l.carries(o) { h.open = None; } }
            (h, n.handles.is_empty())
        };
        if let Some(o) = &h.open { self.c.close_soon(o); }
        if idle { self.reap(ino); }
        if dirty { nfs4::env::signal(&*self.env, &self.fl.ev); }
    }
    /// After the last close and the last write-back: remove a file that was only renamed because it was open.
    pub(crate) fn reap(&self, ino: Ino) {
        let queued = {
            let mut s = self.st.lock();
            let s = &mut *s;
            let Some(n) = s.nodes.get_mut(&ino.0) else { return };
            if !n.handles.is_empty() || n.keep.is_some() || n.locks.is_some() { return; }
            match n.silly.take() { Some(x) => { s.removals.push(x); true } None => false }
        };
        if queued { nfs4::env::signal(&*self.env, &self.fl.ev); }
    }
    pub(crate) fn remove_silly(&self) {
        while let Some((d, n, cred)) = { let mut s = self.st.lock(); s.removals.pop() } {
            let _ = self.c.remove(&cred, &d, &n);
            let ino = self.st.lock().by_fh.get(&d).copied();
            if let Some(i) = ino { self.expire(Ino(i), true); }
        }
    }

    /// `name` is about to disappear: if it is a file somebody has open and the server would drop it, rename it instead. True: done.
    fn silly_rename(&self, dir: Ino, name: &[u8], cred: &Cred) -> R<bool> {
        if self.fragile.load(Relaxed) == 0 { return Ok(false); }
        let d = self.fh(dir)?;
        let t = match self.c.lookup(cred, &d, name) { Ok(n) => n.fh, Err(Error::Nfs(nst::NOENT)) => return Ok(false), Err(e) => return Err(self.failed(dir, e)) };
        let ino = {
            let s = self.st.lock();
            let Some(i) = s.by_fh.get(&t).copied() else { return Ok(false) };
            match s.nodes.get(&i) { Some(n) if n.kind == S_IFREG && !(n.handles.is_empty() && n.keep.is_none()) && n.silly.is_none() => i, _ => return Ok(false) }
        };
        let new = alloc::format!(".nfs{:016x}{:08x}", ino, self.st.lock().next_fh as u32).into_bytes();
        let [ci, _] = self.c.rename(cred, &d, name, &d, &new).map_err(|e| self.failed(dir, e))?;
        self.dir_changed(dir, ci);
        self.expire(Ino(ino), true);
        // Closed in the meantime: `reap` has run already and will not come again.
        if self.node(ino, |n| { n.silly = Some((d, new, *cred)); n.name = None; n.handles.is_empty() })? { self.reap(Ino(ino)); }
        Ok(true)
    }

    fn set_attrs(sa: &SetAttr) -> SetAttrs {
        let m = |b: u32| sa.mask & b != 0;
        SetAttrs {
            mode: m(sa::MODE).then_some(sa.mode & 0o7777), uid: m(sa::UID).then_some(sa.uid), gid: m(sa::GID).then_some(sa.gid), size: m(sa::SIZE).then_some(sa.size),
            atime: if m(sa::ATIME_NOW) { Some(SetTime::Now) } else { m(sa::ATIME).then_some(SetTime::At(sa.atime_ns)) },
            mtime: if m(sa::MTIME_NOW) { Some(SetTime::Now) } else { m(sa::MTIME).then_some(SetTime::At(sa.mtime_ns)) },
        }
    }
    fn do_setattr(&self, ino: Ino, fh: Option<Fh>, sa: &SetAttr, cx: &Cx) -> R<Attr> {
        // The set-id bits of a written file: the server clears them itself.
        if cx._rsvd & CX_KILLPRIV != 0 { return self.attr(ino).map(|x| x.0); }
        let set = Self::set_attrs(sa);
        if set == SetAttrs::default() { return self.attr(ino).map(|x| x.0); }
        let _g = if set.size.is_some() { Some(self.gate_of(ino)?) } else { None };
        // Data first: written afterwards it would undo the times or the size. (What a mapping stores from here to the answer can
        // still be written after the SETATTR, as on Linux.)
        self.flush_inode(ino, None)?;
        let cred = Self::cred(cx);
        let (nfh, open) = self.node(ino.0, |n| {
            let own = fh.and_then(|f| n.handles.get(&f.0)).filter(|h| h.wr);
            (n.fh, own.or_else(|| n.handles.values().find(|h| h.wr && h.cred == cred)).and_then(|h| h.open.clone()))
        })?;
        let t = self.env.now_ns();
        let a = self.c.setattr(&cred, &nfh, open.as_deref(), &set).map_err(|e| self.failed(ino, e))?;
        if let Some(s) = set.size { self.truncated(ino, s); }
        self.sv.drop_inode(ino.0);
        match a {
            Some(a) => { let r = self.refresh(ino.0, &a, t, true)?; Ok(r.0) }
            None => { self.expire(ino, true); self.attr(ino).map(|x| x.0) }
        }
    }

    fn mode_of(mode: u32) -> SetAttrs { SetAttrs::mode((mode & 0o7777) & !((mode >> 16) & 0o777)) }
    fn ro(&self) -> R<()> { if self.o.rdonly { Err(EROFS) } else { Ok(()) } }

    pub(crate) fn is_down(&self) -> bool { self.down.load(Acquire) }
}

/// Writes old dirty data back and removes silly-renamed files; runs without the credentials or the signals of any process.
fn flush_loop(env: &dyn Env, fl: &Flusher, w: &Weak<NfsFs>) {
    loop {
        let seen = fl.ev.seq();
        if fl.stop.load(Acquire) { return; }
        let Some(fs) = w.upgrade() else { return };
        if fl.all.swap(false, AcqRel) { let _ = fs.flush_all(); }
        fs.flush_kept();
        fs.settle_due();
        fs.remove_silly();
        drop(fs);
        env.wait(&fl.ev, seen, env.now_ns() + 30_000_000_000);
    }
}

impl Drop for NfsFs { fn drop(&mut self) { self.teardown(); } }
impl NfsFs {
    /// End of the mount: write back, forget the pages, return the state, stop the threads.
    fn teardown(&self) {
        if self.down.swap(true, AcqRel) { return; }
        // After `umount -l` this is a thread for all file systems, which nobody can kill: a server that is gone must not hold it.
        self.c.finish_within(self.o.last.0, self.o.last.1);
        // (Also what the flush thread lost before, unless syncfs has told of it.)
        if self.flush_all().is_err() || self.maps.sb.pending() { self.env.log("unmounted, but not all data could be written to the server"); }
        self.drop_all_locks();
        self.remove_silly();
        self.fl.stop.store(true, Release);
        nfs4::env::signal(&*self.env, &self.fl.ev);
        let inos: Vec<u64> = self.st.lock().nodes.iter().filter(|(_, n)| n.cached).map(|(i, _)| *i).collect();
        for i in inos { self.forget_pages(i); }
        // Opens are the client's; `stop` returns them with the client ID as far as the server lets it.
        let opens: Vec<Arc<Open>> = { let mut s = self.st.lock(); s.nodes.values_mut().flat_map(|n| core::mem::take(&mut n.handles).into_values().filter_map(|h| h.open).chain(n.keep.take()).collect::<Vec<_>>()).collect() };
        for o in opens { self.c.close_soon(&o); }
        self.c.stop();
        // Interrupts whatever the flush thread was waiting for. It never touches the node table again without a new reference.
        let end = self.env.now_ns() + 5_000_000_000;
        while self.fl.running.load(Acquire) && self.env.now_ns() < end {
            let seen = self.fl.ev.seq();
            if !self.fl.running.load(Acquire) { break; }
            self.env.wait(&self.fl.ev, seen, self.env.now_ns() + 200_000_000);
        }
    }
}

impl SuperOps for NfsFs {
    fn info(&self) -> FsInfo { let _f = kenv::Finish::new();
        let l = self.c.limits();
        let mut f = FsFeatures::REMOTE | FsFeatures::NOPERM | FsFeatures::OWN_SYNC;
        if l.xattr { f |= FsFeatures::XATTR; }
        if self.o.rdonly { f |= FsFeatures::RDONLY; }
        FsInfo { magic: NFS_MAGIC, name: "nfs4", features: FsFeatures(f), wpolicy: WritePolicy::Through, blksize: 4096, max_file: i64::MAX as u64, time_gran_ns: 1, name_max: l.name_max }
    }
    fn root(&self) -> Ino { Ino(self.root) }
    fn statfs(&self) -> R<StatFs> { let _f = kenv::Finish::new();
        let a = self.c.statfs(&Self::cred_now(), &self.fh(Ino(self.root))?).map_err(|e| self.err(e))?;
        Ok(StatFs { magic: NFS_MAGIC, bsize: 4096, blocks: a.space_total / 4096, bfree: a.space_free / 4096, bavail: a.space_avail / 4096, files: a.files_total,
                    ffree: a.files_free, namelen: self.c.limits().name_max, frsize: 4096, flags: 0 })
    }
    /// `wait` = sync(2) and umount. Otherwise the periodic round, shared with other file systems: it must not wait for our server.
    fn sync_fs(&self, wait: bool) -> R<()> { let _f = kenv::Finish::new();
        if wait { return self.flush_all(); }
        self.fl.all.store(true, Release);
        nfs4::env::signal(&*self.env, &self.fl.ev);
        Ok(())
    }
    fn iget(&self, ino: Ino, gen: Gen) -> R<Attr> { let _f = kenv::Finish::new(); let a = self.attr(ino)?.0; if a.gen == gen.0 { Ok(a) } else { Err(ESTALE) } }
    fn trait_mutations(&self) -> bool { true }
    fn has_gate(&self) -> bool { true }
    fn bind_serve(&self, s: Weak<dyn core::any::Any + Send + Sync>) { let _f = kenv::Finish::new(); self.sv.bind(s); }
    fn drop_caches(&self, _level: u32) { let _f = kenv::Finish::new(); self.drop_all_pages(); self.trim(true); }
    fn evict(&self, ino: Ino, _n: u64) { let _f = kenv::Finish::new();
        let cached = {
            let mut s = self.st.lock();
            let Some(n) = s.nodes.get(&ino.0) else { return };
            if ino.0 == self.root || n.kind == S_IFDIR || !n.idle() { return; }
            let (fh, cached) = (n.fh, n.cached);
            s.nodes.remove(&ino.0);
            s.by_fh.remove(&fh);
            cached
        };
        if cached { self.forget_pages(ino.0); }
    }
    fn shutdown(&self) { let _f = kenv::Finish::new(); self.teardown(); }
}

impl InodeOps for NfsFs {
    fn lookup(&self, dir: Ino, name: &[u8], cx: &Cx) -> R<Entry> { let _f = kenv::Finish::new(); match self.lookup2(dir, name, cx)? { Lookup::Pos(e) => Ok(e), Lookup::Neg(_) => Err(ENOENT) } }
    fn lookup2(&self, dir: Ino, name: &[u8], cx: &Cx) -> R<Lookup> { let _f = kenv::Finish::new();
        name_err(name)?;
        let (fh, t) = (self.fh(dir)?, self.env.now_ns());
        match self.c.lookup(&Self::cred(cx), &fh, name) {
            Ok(n) => self.enter(&n.fh, &n.attrs.ok_or(EIO)?, Some((dir.0, name)), t).map(Lookup::Pos),
            Err(Error::Nfs(nst::NOENT)) => Ok(Lookup::Neg(Some(if self.o.cache_neg { self.o.acdir.0 } else { 0 }))),
            Err(e) => Err(self.failed(dir, e)),
        }
    }
    fn getattr(&self, ino: Ino) -> R<Attr> { let _f = kenv::Finish::new(); self.attr(ino).map(|x| x.0) }
    fn getattr_ttl(&self, ino: Ino) -> R<(Attr, u64)> { let _f = kenv::Finish::new(); self.attr(ino) }
    fn setattr(&self, ino: Ino, sa: &SetAttr, cx: &Cx) -> R<Attr> { let _f = kenv::Finish::new(); self.ro()?; self.do_setattr(ino, None, sa, cx) }
    fn setattr_fh(&self, ino: Ino, fh: Fh, sa: &SetAttr, cx: &Cx) -> R<Attr> { let _f = kenv::Finish::new(); self.ro()?; self.do_setattr(ino, Some(fh), sa, cx) }

    fn readdir(&self, dir: Ino, cookie: u64, _plus: bool, sink: &mut dyn DirSink) -> R<()> { let _f = kenv::Finish::new();
        let cred = Self::cred_now();
        let (fh, up, mut verf) = self.node(dir.0, |n| (n.fh, n.name.as_ref().map(|x| x.0), n.verf))?;
        // READDIR has no "." and ".."; the server's cookies are all above 2, so 1 and 2 are free for them.
        if cookie == 0 && !sink.push(b".", dir, DirKind::Dir, 1, None) { return Ok(()); }
        if cookie <= 1 && !sink.push(b"..", Ino(up.unwrap_or(dir.0)), DirKind::Dir, 2, None) { return Ok(()); }
        let mut at = if cookie <= 2 { verf = [0; 8]; 0 } else { cookie };
        struct E { name: Box<[u8]>, ino: u64, kind: DirKind, next: u64, ent: Option<Entry> }
        loop {
            let bytes = sink.room().saturating_mul(400).clamp(8192, 65536);
            let (tok, t) = (self.sv.fill_begin(), self.env.now_ns()); // before the request
            let mut raw: Vec<(Box<[u8]>, u64, Attrs)> = Vec::new();
            let mut nomem = false;
            let r = self.c.readdir(&cred, &fh, at, verf, bytes, &mut |e| {
                if raw.try_reserve(1).is_err() { nomem = true; return false; }
                raw.push((e.name.into(), e.cookie, e.attrs));
                true
            }).map_err(|e| self.failed(dir, e))?;
            if nomem && raw.is_empty() { return Err(ENOMEM); }
            verf = r.verf;
            let _ = self.node(dir.0, |n| n.verf = verf);
            let mut out: Vec<E> = Vec::new();
            out.try_reserve_exact(raw.len()).map_err(|_| ENOMEM)?;
            for (name, next, a) in raw {
                // An entry without its attributes (no permission, a damaged file) is still listed.
                let ent = match a.fh { Some(f) if a.usable() => self.enter(&f, &a, Some((dir.0, &name)), t).ok(), _ => None };
                let ino = match &ent { Some(e) => e.ino.0, None if a.fileid != 0 => a.fileid, None => PRIV_BASE };
                let kind = ent.as_ref().map_or(DirKind::Unknown, |e| DirKind::from_mode(e.attr.mode));
                out.push(E { name, ino, kind, next, ent });
            }
            if let Some(tok) = &tok {
                let v: Vec<(&[u8], &Entry)> = out.iter().filter_map(|e| e.ent.as_ref().filter(|x| x.entry_ttl_ns != 0).map(|x| (&e.name[..], x))).collect();
                self.sv.seed_fill_v(dir.0, &v, tok);
            }
            let some = !out.is_empty();
            for e in &out { if !sink.push(&e.name, Ino(e.ino), e.kind, e.next, e.ent) { return Ok(()); } }
            // The caller takes an empty answer for the end, so go on until there is an entry or really none left.
            if some || r.eof { return Ok(()); }
            if r.last == at { return Err(EIO); }
            at = r.last;
        }
    }
    fn readlink(&self, ino: Ino, out: &mut Vec<u8>) -> R<()> { let _f = kenv::Finish::new();
        self.attr(ino)?; // drops the cached target if the link changed
        let (fh, hit) = self.node(ino.0, |n| (n.fh, n.link.clone()))?;
        let t = match hit {
            Some(t) => t,
            None => {
                let t = self.c.readlink(&Self::cred_now(), &fh).map_err(|e| self.failed(ino, e))?;
                // (Long ones are rare; the limit keeps the memory for one node small.)
                let mut keep = Vec::new();
                if t.len() <= LINK_KEPT && keep.try_reserve_exact(t.len()).is_ok() {
                    keep.extend_from_slice(&t);
                    let _ = self.node(ino.0, |n| n.link = Some(keep));
                }
                t
            }
        };
        out.try_reserve(t.len()).map_err(|_| ENOMEM)?;
        out.extend_from_slice(&t);
        Ok(())
    }
    fn create(&self, dir: Ino, name: &[u8], n: NewNode<'_>, mode: u32, cx: &Cx) -> R<Entry> { let _f = kenv::Finish::new();
        self.ro()?;
        if let NewNode::Reg = n {
            let (e, h) = self.create_open(dir, name, mode, 2, cx)?;
            if let Some((fh, _)) = h { self.do_release(e.ino, fh); }
            return Ok(e);
        }
        name_err(name)?;
        let (fh, cred, t) = (self.fh(dir)?, Self::cred(cx), self.env.now_ns());
        let dev = |d: u64| kenv::splitdev(d);
        let kind = match &n {
            NewNode::Dir => Kind::Dir,
            NewNode::Symlink(t) => Kind::Symlink(t),
            NewNode::Chr(d) => Kind::Chr(dev(*d).0, dev(*d).1),
            NewNode::Blk(d) => Kind::Blk(dev(*d).0, dev(*d).1),
            NewNode::Fifo => Kind::Fifo,
            NewNode::Sock => Kind::Sock,
            NewNode::Reg | NewNode::Whiteout | NewNode::Tmpfile => return Err(EOPNOTSUPP),
        };
        let set = if let NewNode::Symlink(_) = n { SetAttrs::mode(0o777) } else { Self::mode_of(mode) };
        let r = self.c.create(&cred, &fh, name, kind, &set).map_err(|e| self.failed(dir, e))?;
        self.dir_changed(dir, r.cinfo);
        self.enter_opt(&r.fh, r.attrs, Some((dir.0, name)), t, &cred)
    }
    fn create_open(&self, dir: Ino, name: &[u8], mode: u32, flags: u32, cx: &Cx) -> R<(Entry, Option<(Fh, OpenFlags)>)> { let _f = kenv::Finish::new();
        self.ro()?;
        name_err(name)?;
        let (fh, cred, t) = (self.fh(dir)?, Self::cred(cx), self.env.now_ns());
        let wr = flags & O_ACCMODE != 0;
        let o = self.c.open_create(&cred, &fh, name, if wr { OPEN_READ | OPEN_WRITE } else { OPEN_READ }, &Self::mode_of(mode)).map_err(|e| self.failed(dir, e))?;
        self.dir_changed(dir, o.cinfo);
        let e = match self.enter_opt(&o.fh, o.attrs, Some((dir.0, name)), t, &cred) { Ok(e) => e, Err(e) => { self.c.close_soon(&o.open); return Err(e); } };
        Ok((e, Some((self.hold(e.ino, o, cred, wr, false)?, OpenFlags(0)))))
    }
    fn remote_access(&self, ino: Ino, mask: u32, cx: &Cx) -> R<()> { let _f = kenv::Finish::new();
        let dir = self.node(ino.0, |n| n.kind == S_IFDIR)?;
        let mut want = 0;
        if mask & 4 != 0 { want |= acc::READ; }
        if mask & 2 != 0 { if self.o.rdonly { return Err(EROFS); } want |= acc::MODIFY | acc::EXTEND; }
        if mask & 1 != 0 { want |= if dir { acc::LOOKUP } else { acc::EXECUTE }; }
        self.allowed(ino, &Self::cred(cx), want)
    }
    /// The server lets the owner of a file change its size whatever the mode is, for the sake of open files.
    fn may_truncate(&self, ino: Ino, cx: &Cx) -> R<()> { self.remote_access(ino, 2, cx) }
    fn gate(&self, ino: Ino, a: Access, cx: &Cx) -> R<()> { let _f = kenv::Finish::new(); if a == Access::Search { self.allowed(ino, &Self::cred(cx), acc::LOOKUP) } else { Ok(()) } }
    fn link(&self, ino: Ino, dir: Ino, name: &[u8], cx: &Cx) -> R<Entry> { let _f = kenv::Finish::new();
        self.ro()?;
        name_err(name)?;
        let (src, d, cred) = (self.fh(ino)?, self.fh(dir)?, Self::cred(cx));
        let ci = self.c.link(&cred, &src, &d, name).map_err(|e| self.failed(ino, e))?;
        self.dir_changed(dir, ci);
        self.expire(ino, true);
        let t = self.env.now_ns();
        let a = self.c.getattr(&cred, &src).map_err(|e| self.failed(ino, e))?;
        self.enter(&src, &a, Some((dir.0, name)), t)
    }
    fn unlink(&self, dir: Ino, name: &[u8], rmdir: bool, cx: &Cx) -> R<()> { let _f = kenv::Finish::new();
        self.ro()?;
        name_err(name)?;
        let cred = Self::cred(cx);
        if rmdir || !self.silly_rename(dir, name, &cred)? {
            let ci = self.c.remove(&cred, &self.fh(dir)?, name).map_err(|e| self.failed(dir, e))?;
            self.dir_changed(dir, ci);
        }
        self.unlinked.store(self.env.now_ns(), Relaxed);
        Ok(())
    }
    fn rename(&self, od: Ino, on: &[u8], nd: Ino, nn: &[u8], f: RenameFlags, cx: &Cx) -> R<()> { let _f = kenv::Finish::new();
        self.ro()?;
        name_err(on)?;
        name_err(nn)?;
        if f.0 != 0 { return Err(EINVAL); } // the protocol has none of them; Linux answers the same
        let (from, to, cred) = (self.fh(od)?, self.fh(nd)?, Self::cred(cx));
        // Two names of one file: rename(2) does nothing, so the target must not be moved away.
        if self.fragile.load(Relaxed) != 0 && !(od == nd && on == nn) {
            let a = self.c.lookup(&cred, &from, on).map_err(|e| self.failed(od, e))?.fh;
            if !matches!(self.c.lookup(&cred, &to, nn), Ok(b) if b.fh == a) { self.silly_rename(nd, nn, &cred)?; }
        }
        let [a, b] = self.c.rename(&cred, &from, on, &to, nn).map_err(|e| self.failed(od, e))?;
        self.dir_changed(od, a);
        if nd != od { self.dir_changed(nd, b); }
        self.unlinked.store(self.env.now_ns(), Relaxed);
        Ok(())
    }
    fn xattr_get(&self, ino: Ino, ns: XattrNs, name: &[u8], out: &mut Vec<u8>) -> R<usize> { let _f = kenv::Finish::new();
        self.xattr_ok(ns)?;
        let v = self.c.getxattr(&Self::cred_now(), &self.fh(ino)?, name).map_err(|e| self.failed(ino, e))?;
        out.try_reserve(v.len()).map_err(|_| ENOMEM)?;
        out.extend_from_slice(&v);
        Ok(v.len())
    }
    fn xattr_set(&self, ino: Ino, ns: XattrNs, name: &[u8], v: &[u8], flags: u32) -> R<()> { let _f = kenv::Finish::new();
        self.ro()?;
        self.xattr_ok(ns)?;
        self.c.setxattr(&Self::cred_now(), &self.fh(ino)?, name, v, flags & 3).map_err(|e| self.failed(ino, e))?;
        self.expire(ino, true);
        Ok(())
    }
    fn xattr_list(&self, ino: Ino, out: &mut Vec<u8>) -> R<()> { let _f = kenv::Finish::new();
        if !self.c.limits().xattr { return Ok(()); }
        let v = self.c.listxattr(&Self::cred_now(), &self.fh(ino)?, b"user.").map_err(|e| self.failed(ino, e))?;
        out.try_reserve(v.len()).map_err(|_| ENOMEM)?;
        out.extend_from_slice(&v);
        Ok(())
    }
    fn xattr_remove(&self, ino: Ino, ns: XattrNs, name: &[u8]) -> R<()> { let _f = kenv::Finish::new();
        self.ro()?;
        self.xattr_ok(ns)?;
        self.c.removexattr(&Self::cred_now(), &self.fh(ino)?, name).map_err(|e| self.failed(ino, e))?;
        self.expire(ino, true);
        Ok(())
    }
}

impl NfsFs { fn xattr_ok(&self, ns: XattrNs) -> R<()> { if ns == XattrNs::User && self.c.limits().xattr { Ok(()) } else { Err(EOPNOTSUPP) } } }

impl FileOps for NfsFs {
    fn open(&self, ino: Ino, flags: u32, cx: &Cx) -> R<(Fh, OpenFlags)> { let _f = kenv::Finish::new(); self.do_open(ino, flags, cx) }
    fn flush(&self, ino: Ino, fh: Fh) -> R<()> { let _f = kenv::Finish::new();
        let r = if self.node(ino.0, |n| n.handles.get(&fh.0).is_some_and(|h| h.wr))? { self.flush_inode(ino, Some(fh)) } else { Ok(()) };
        self.locks_closed(ino);
        r
    }
    fn flush_pages(&self, ino: Ino) { let _f = kenv::Finish::new(); let _ = self.flush_inode(ino, None); }
    fn release(&self, ino: Ino, fh: Fh) { let _f = kenv::Finish::new(); self.locks_closed(ino); self.do_release(ino, fh) }
    fn server_locks(&self, flock: bool) -> bool { if flock { self.o.lock_flock } else { self.o.lock_posix } }
    fn set_lock(&self, ino: Ino, fh: Fh, start: u64, end: u64, want: Option<bool>, local: &mut dyn LocalLock) -> R<bool> { let _f = kenv::Finish::new(); self.do_set_lock(ino, fh, start, end, want, local) }
    fn test_lock(&self, ino: Ino, fh: Fh, start: u64, end: u64, exclusive: bool) -> R<Option<(u64, u64, bool)>> { let _f = kenv::Finish::new(); self.do_test_lock(ino, fh, start, end, exclusive) }
    fn locks_dropped(&self, ino: Ino) { self.locks_due(ino) }
    /// Changes of directories are on the server's disk when their request is answered; write-back leaves nothing unstable behind.
    fn fsync(&self, ino: Ino, fh: Fh, _datasync: bool) -> R<()> { let _f = kenv::Finish::new(); if self.node(ino.0, |n| n.kind == S_IFREG)? { self.flush_inode(ino, Some(fh)) } else { Ok(()) } }
    fn read_file(&self, ino: Ino, fh: Fh, off: u64, dst: *mut u8, len: usize, _cx: &Cx) -> R<usize> { let _f = kenv::Finish::new(); self.read_at(ino, fh, off, dst, len) }
    fn write_file(&self, ino: Ino, fh: Fh, off: u64, src: *const u8, len: usize, cx: &Cx) -> R<usize> { let _f = kenv::Finish::new();
        self.ro()?;
        let _g = self.gate_of(ino)?;
        self.write_at(ino, fh, off, src, len, cx)
    }
    fn write_append(&self, ino: Ino, fh: Fh, src: *const u8, len: usize, cx: &Cx) -> R<(usize, u64)> { let _f = kenv::Finish::new();
        self.ro()?;
        let _g = self.gate_of(ino)?;
        // The end as the server knows it now: another client may have appended. (What was not written back yet is counted too.)
        let size = self.fetch(ino)?.0.size;
        Ok((self.write_at(ino, fh, size, src, len, cx)?, size))
    }
    fn fallocate_fh(&self, ino: Ino, fh: Fh, mode: u32, off: u64, len: u64, _cx: &Cx) -> R<()> { let _f = kenv::Finish::new();
        self.ro()?;
        // Plain allocation, or a hole that keeps the size: what the protocol has, and Linux offers.
        let punch = match mode { 0 => false, 3 => true, _ => return Err(EOPNOTSUPP) };
        let _g = self.gate_of(ino)?;
        self.flush_inode(ino, None)?;
        let o = self.open_of(ino, fh, true)?;
        self.c.allocate(&o, off, len, punch).map_err(|e| self.failed(ino, e))?;
        if punch { self.drop_clean_pages(ino); }
        self.expire(ino, true);
        self.sv.drop_inode(ino.0);
        Ok(())
    }
    fn copy_file_range(&self, s: Ino, sfh: Fh, so: u64, d: Ino, dfh: Fh, doff: u64, len: u64, _cx: &Cx) -> R<u64> { let _f = kenv::Finish::new();
        self.ro()?;
        // Only one of two gates may be held at a time; the source is flushed before.
        self.flush_inode(s, None)?;
        let _g = self.gate_of(d)?;
        self.flush_inode(d, None)?;
        let (a, b) = (self.open_of(s, sfh, false)?, self.open_of(d, dfh, true)?);
        let n = self.c.copy(&a, so, &b, doff, len).map_err(|e| self.failed(d, e))?;
        self.drop_clean_pages(d);
        self.expire(d, true);
        self.sv.drop_inode(d.0);
        Ok(n)
    }
    fn seek_data_hole(&self, ino: Ino, fh: Fh, off: u64, whence: u32, size: u64, _cx: &Cx) -> R<u64> { let _f = kenv::Finish::new();
        if off >= size { return Err(ENXIO); }
        self.flush_inode(ino, None)?;
        let o = self.open_of(ino, fh, false)?;
        match self.c.seek(&o, off, whence == 4) {
            Ok(Some(x)) if whence == 4 => Ok(x.min(size)),
            Ok(Some(x)) if x < size => Ok(x),
            Ok(_) => Err(ENXIO),
            Err(e) if eno(e) == EOPNOTSUPP => Ok(if whence == 3 { off } else { size }),
            Err(e) => Err(self.failed(ino, e)),
        }
    }
}

impl AddressSpaceOps for NfsFs { fn invalidate(&self, ino: Ino, _off: u64, _len: u64) { let _f = kenv::Finish::new(); self.drop_clean_pages(ino); } }
