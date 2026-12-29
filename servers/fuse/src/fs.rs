//! `FuseFs`: a FUSE connection as an `fscore` filesystem. Node ids are the `Ino`s; the node table
//! counts what the server was told (`nlookup`) so every FORGET is exact, and everything a hostile
//! server sends is checked before it reaches the generic layer (unknown node ids, type changes,
//! generation changes, malformed names, symlink targets with NUL, over-long replies).
use alloc::collections::BTreeMap;
use alloc::sync::Arc;
#[cfg(feature = "kernel")]
use alloc::sync::Weak;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use fscore::*;
use spin::Mutex;

use crate::Cr;
use crate::kenv;
use crate::proto::{self as px, u32_at, u64_at, ATTR_SZ, ENTRY_SZ};
use crate::proto::{ACCESS, BATCH_FORGET, COPY_FILE_RANGE, CREATE, IOCTL, POLL, FALLOCATE, FLUSH, FORGET, FSYNC, FSYNCDIR, GETATTR, GETXATTR, LINK, LISTXATTR, LOOKUP, MKDIR, MKNOD, OPEN, OPENDIR, READ, READDIR, READDIRPLUS, READLINK, RELEASE, RELEASEDIR, REMOVEXATTR, RENAME, RENAME2, RMDIR, SETATTR, SETXATTR, STATFS, SYMLINK, UNLINK, WRITE};
use crate::proto::{F_ATOMIC_O_TRUNC, F_DO_READDIRPLUS, F_SETXATTR_EXT, NOTIFY_DELETE, NOTIFY_INVAL_ENTRY, NOTIFY_INVAL_INODE, NOTIFY_POLL, NOTIFY_RETRIEVE, NOTIFY_STORE};
mod cache;
use cache::Pc;
use fscore::filemap::PageStore;
use crate::transport::{FuseTransport, InitInfo, Wait};

pub const FUSE_MAGIC: u32 = 0x6573_5546;
const MAX_NODES: usize = 1 << 18;
const NAME_MAX: usize = 255;
const PATH_MAX: usize = 4096;
const O_ACCMODE: u32 = 3;
const O_TRUNC: u32 = 0o1000;
const O_APPEND: u32 = 0o2000;

#[derive(Clone, Copy)]
pub struct FuseCfg {
    pub default_perms: bool, pub readdirplus: bool,
    /// Module build: only this (uid, gid) reaches the mount (no `allow_other`); the kernel enforces it at the Serve.
    pub owner: Option<(u32, u32)>,
}

/// `busy`: requests that name the node and are not answered yet; it is not FORGOTten before the last of them. `gone`:
/// [`FuseFs::evict`] wanted it away while it was busy, the last [`Pin`] does it.
struct Node { nlookup: u64, kind: u32, gen: u64, tick: u64, busy: u32, gone: bool }
#[derive(Clone, Copy)]
struct Hd { uid: u32, gid: u32, pid: u32, dir: bool, noop: bool, oflags: u32, wr: bool, since: u32 }
struct St {
    nodes: BTreeMap<u64, Node>,
    handles: BTreeMap<(u64, u64), Vec<Hd>>,
    /// Lookup counter: `Node::tick` of a node answered last (least recently used goes first).
    clock: u64,
    /// How many requests hold a node other than the root (the sum of `Node::busy`).
    held: usize,
    no_access: bool,
    no_create: bool,
    no_open: bool,
    no_opendir: bool,
}

impl St {
    /// A request holds node `id`, or (false) does no longer. None: the node is not known.
    fn hold(&mut self, id: u64, on: bool) -> Option<&mut Node> {
        let n = self.nodes.get_mut(&id)?;
        if on { n.busy += 1 } else { n.busy -= 1 }
        if id != 1 { if on { self.held += 1 } else { self.held -= 1 } }
        Some(n)
    }
}

#[derive(Default)]
pub struct Counters { pub lookups: AtomicU64, pub forgets: AtomicU64, pub forget_msgs: AtomicU64 }

pub struct FuseFs {
    tr: Arc<dyn FuseTransport>,
    cfg: FuseCfg,
    st: Mutex<St>,
    pub(crate) sv: kenv::ServeBind,
    pub ctr: Counters,
    pc: Pc,
    /// The daemon answered ENOSYS: POLL / IOCTL / COPY_FILE_RANGE / FALLOCATE / RENAME2 / GETXATTR are not asked again.
    no_poll: AtomicBool, no_ioctl: AtomicBool, no_copy: AtomicBool, no_falloc: AtomicBool, no_rename2: AtomicBool, no_flush: AtomicBool, no_getxattr: AtomicBool,
    /// Bumped by FUSE_NOTIFY_POLL (the poll edge counter).
    poll_gen: AtomicU64,
}

/// A node a request names, held until the answer is there (see [`Node`]).
struct Pin<'a> { fs: &'a FuseFs, id: u64 }
impl Drop for Pin<'_> {
    fn drop(&mut self) {
        let v = {
            let mut s = self.fs.st.lock();
            let Some(n) = s.hold(self.id, false) else { return };
            if n.busy != 0 || !n.gone || s.handles.range((self.id, 0)..=(self.id, u64::MAX)).next().is_some() { return; }
            s.nodes.remove(&self.id).map(|n| (self.id, n.nlookup))
        };
        if let Some(x) = v { self.fs.pc_forget(Ino(self.id)); self.fs.forget(alloc::vec![x]); }
    }
}

fn eno(e: i32) -> Errno { Errno(if e < 0 { -e } else { e }) }
fn p32(b: &mut [u8], o: usize, v: u32) { b[o..o + 4].copy_from_slice(&v.to_le_bytes()); }
fn p64(b: &mut [u8], o: usize, v: u64) { b[o..o + 8].copy_from_slice(&v.to_le_bytes()); }
fn nul(name: &[u8]) -> Vec<u8> { let mut v = name.to_vec(); v.push(0); v }
fn ttl(sec: u64, nsec: u32) -> u64 { sec.saturating_mul(1_000_000_000).saturating_add(nsec.min(999_999_999) as u64).min(u64::MAX - 1) }
fn kind_ok(mode: u32) -> bool { matches!(mode & S_IFMT, 0o140000 | 0o120000 | 0o100000 | 0o060000 | 0o040000 | 0o020000 | 0o010000) }
fn valid_name(n: &[u8]) -> bool { !n.is_empty() && n.len() <= NAME_MAX && !n.iter().any(|&b| b == b'/' || b == 0) && n != b"." && n != b".." }
fn ns(sec: u64, nsec: u32) -> i64 { (sec as i64).saturating_mul(1_000_000_000).saturating_add(nsec.min(999_999_999) as i64) }

/// `fuse_attr` -> `Attr`, validated.
fn attr_of(b: &[u8], gen: u64) -> R<Attr> {
    if b.len() < ATTR_SZ { return Err(EIO); }
    let a = px::Attr::from(b);
    if !kind_ok(a.mode()) { return Err(EIO); }
    let rd = a.rdev();
    let (at, mt, ct) = (a.atime(), a.mtime(), a.ctime());
    let bs = u32_at(b, 80);
    Ok(Attr {
        mode: a.mode(), nlink: a.nlink(), uid: a.uid(), gid: a.gid(),
        rdev: kenv::makedev(rd >> 8, rd & 0xff), size: a.size().min(i64::MAX as u64), blocks: a.blocks(),
        blksize: if bs == 0 { 4096 } else { bs },
        atime_ns: ns(at.0 as u64, at.1 as u32), mtime_ns: ns(mt.0 as u64, mt.1 as u32), ctime_ns: ns(ct.0 as u64, ct.1 as u32),
        btime_ns: 0, attributes: 0, gen: (gen ^ (gen >> 32)) as u32,
    })
}

impl FuseFs {
    pub fn new(tr: Arc<dyn FuseTransport>, cfg: FuseCfg) -> FuseFs {
        let mut nodes = BTreeMap::new();
        nodes.insert(1, Node { nlookup: 1, kind: S_IFDIR, gen: 0, tick: 0, busy: 0, gone: false });
        FuseFs {
            tr, cfg, sv: kenv::ServeBind::new(), ctr: Counters::default(), pc: Pc::new(),
            no_poll: AtomicBool::new(false), no_ioctl: AtomicBool::new(false), no_copy: AtomicBool::new(false), no_falloc: AtomicBool::new(false), no_rename2: AtomicBool::new(false), no_flush: AtomicBool::new(false), no_getxattr: AtomicBool::new(false), poll_gen: AtomicU64::new(0),
            st: Mutex::new(St { nodes, handles: BTreeMap::new(), clock: 0, held: 0, no_access: false, no_create: false, no_open: false, no_opendir: false }),
        }
    }
    #[cfg(feature = "kernel")]
    pub fn bind(&self, s: Weak<fscore::serve::Serve>) { self.sv.bind(s); }
    fn init(&self) -> InitInfo { self.tr.init() }

    /// The calling task as a context, for operations the traits give no `Cx` (getattr, readdir, ...).
    fn cx_now() -> Cx {
        let pid = kenv::current_pid();
        let c = kenv::cred_of(pid);
        Cx { pid, fsuid: c.euid, fsgid: c.egid, ..Cx::default() }
    }
    /// The pid the daemon is told: the calling task's when the ids are those of a stacking mount (Linux: `override_creds` does
    /// not change `current`).
    fn pid_of(cx: &Cx) -> u32 { if cx.pid >= fscore::types::CX_STACK_PID { kenv::current_pid() } else { cx.pid } }
    fn cr(cx: &Cx) -> Cr { Cr { uid: cx.fsuid, gid: cx.fsgid, pid: Self::pid_of(cx) } }

    /// Hold node `id` for a request that names it; ESTALE when the daemon was already told to forget it.
    fn pin(&self, id: u64) -> R<Pin<'_>> {
        let mut s = self.st.lock();
        let tick = s.clock;
        let n = s.hold(id, true).ok_or(ESTALE)?;
        n.tick = tick;
        Ok(Pin { fs: self, id })
    }

    /// One request and its answer. The node stays known to the daemon until then.
    fn call(&self, op: u32, nodeid: u64, cr: &Cr, parts: &[&[u8]]) -> R<Vec<u8>> {
        // The last requests of a handle reach the daemon also when the caller is being killed.
        let last = matches!(op, FLUSH | RELEASE | RELEASEDIR);
        self.request(op, nodeid, None, cr, parts, &Wait { keep: last, ..Wait::default() })
    }

    /// [`call`](Self::call) of a request whose body names the node `other`.
    fn call2(&self, op: u32, nodeid: u64, other: Ino, cr: &Cr, parts: &[&[u8]]) -> R<Vec<u8>> {
        self.request(op, nodeid, Some(other.0), cr, parts, &Wait::default())
    }

    /// [`call2`](Self::call2) of a rename: the caller learns what the server did, also when it is being killed.
    fn call_sent(&self, op: u32, nodeid: u64, other: Ino, cr: &Cr, parts: &[&[u8]]) -> R<Vec<u8>> {
        self.request(op, nodeid, Some(other.0), cr, parts, &Wait { sent: true, ..Wait::default() })
    }

    /// Both nodes stay held until the daemon has answered, whatever becomes of the caller (`MustFinish`), also when the caller stops waiting before that (`answered`).
    fn request(&self, op: u32, nodeid: u64, other: Option<u64>, cr: &Cr, parts: &[&[u8]], how: &Wait) -> R<Vec<u8>> {
        let _stay = kenv::MustFinish::new();
        // Requests on an open handle go out in any case: the handle holds the node, or did until now.
        let a = match self.pin(nodeid) { Ok(p) => Some(p), Err(_) if matches!(op, FLUSH | RELEASE | RELEASEDIR | WRITE) => None, Err(e) => return Err(e) };
        let b = match other { Some(o) => Some(self.pin(o)?), None => None };
        let id = |p: &Option<Pin<'_>>| p.as_ref().map_or(0, |p| p.id);
        let u = crate::message(op, nodeid, cr, parts).and_then(|m| self.tr.push(m, [id(&a), id(&b)], how)).map_err(eno)?;
        self.tr.wait(u, how).map_err(|f| {
            // The transport has them now.
            if f.left { core::mem::forget((a, b)); }
            eno(f.err)
        })
    }

    /// The daemon answered a request whose caller was gone, or never will: `nodes` are no longer held for it.
    /// Runs in the daemon's own write, so nothing here may wait for the daemon: a node with pages that still have to go to
    /// it stays, until the next `drop_caches` or umount.
    /// `res`: the answer's body.
    pub(crate) fn answered(&self, op: u32, nodes: [u64; 2], unique: u64, res: Result<&[u8], i32>) {
        // (a WRITE: how much was written)
        self.late_done(unique, res.map(|b| if b.len() >= 4 { u32_at(b, 0) } else { 0 }));
        // Before the nodes are let go: a handle goes back while its node is still held.
        if let Ok(b) = res { self.undo(op, nodes[0], b); }
        for id in nodes {
            if id == 0 { continue; }
            let key = self.pc_sb().and_then(|sb| fscore::fast::key_of(sb, id));
            let v = {
                let mut s = self.st.lock();
                let Some(n) = s.hold(id, false) else { continue };
                if n.busy != 0 || !n.gone { continue; }
                if key.map_or(false, |k| kenv::KSTORE.dirty_in(k, k) != 0) { n.gone = false; continue; }
                if s.handles.range((id, 0)..=(id, u64::MAX)).next().is_some() { continue; }
                s.nodes.remove(&id).map(|n| (id, n.nlookup))
            };
            if let Some(k) = key { self.pc_forget_idle(Ino(id), k); }
            if let Some(x) = v { self.forget(alloc::vec![x]); }
        }
        self.finish_closing();
    }

    /// Nobody takes the answer `r` to request `op` on `node` any more. What the daemon handed out with it goes back: the open
    /// handle, and one lookup for each node it named.
    fn undo(&self, op: u32, node: u64, r: &[u8]) {
        let cr = Cr { uid: 0, gid: 0, pid: 0 };
        let release = |pin: Option<Pin<'_>>, op: u32, id: u64, fh: u64| {
            let mut b = [0u8; 24];
            p64(&mut b, 0, fh);
            let _ = self.send_held(pin, op, id, &cr, &[&b]);
        };
        match op {
            OPEN | OPENDIR if r.len() >= 16 => release(self.pin(node).ok(), if op == OPENDIR { RELEASEDIR } else { RELEASE }, node, u64_at(r, 0)),
            CREATE if r.len() >= ENTRY_SZ + 16 && u64_at(r, 0) > 1 => {
                let id = u64_at(r, 0);
                // FORGET follows the answer to RELEASE: the node is held until then, and goes if nobody else looked it up.
                {
                    let mut s = self.st.lock();
                    s.clock += 1;
                    let tick = s.clock;
                    let n = s.nodes.entry(id).or_insert(Node { nlookup: 0, kind: S_IFREG, gen: u64_at(r, 8), tick, busy: 0, gone: true });
                    n.nlookup += 1;
                    s.hold(id, true);
                }
                self.ctr.lookups.fetch_add(1, Relaxed);
                release(Some(Pin { fs: self, id }), RELEASE, id, u64_at(r, ENTRY_SZ));
            }
            LOOKUP | MKDIR | MKNOD | SYMLINK | LINK if r.len() >= ENTRY_SZ && u64_at(r, 0) > 1 => {
                self.ctr.lookups.fetch_add(1, Relaxed);
                self.forget(alloc::vec![(u64_at(r, 0), 1)]);
            }
            READDIRPLUS => {
                let (mut v, mut o) = (Vec::new(), 0usize);
                while o + ENTRY_SZ + 24 <= r.len() {
                    let (id, nl) = (u64_at(r, o), u32_at(r, o + ENTRY_SZ + 16) as usize);
                    let Some(name) = r.get(o + ENTRY_SZ + 24..o + ENTRY_SZ + 24 + nl) else { break };
                    if nl == 0 { break; }
                    if id > 1 && name != b"." && name != b".." { v.push((id, 1)); }
                    o += ENTRY_SZ + ((24 + nl + 7) & !7);
                }
                self.ctr.lookups.fetch_add(v.len() as u64, Relaxed);
                self.forget(v);
            }
            _ => {}
        }
    }

    /// [`call`](Self::call) that nobody waits for.
    pub(super) fn send(&self, op: u32, nodeid: u64, cr: &Cr, parts: &[&[u8]]) -> R<()> {
        self.send_held(self.pin(nodeid).ok(), op, nodeid, cr, parts)
    }
    /// [`send`](Self::send) of a request about the node `p` holds, if it is known.
    fn send_held(&self, p: Option<Pin<'_>>, op: u32, nodeid: u64, cr: &Cr, parts: &[&[u8]]) -> R<()> {
        let m = crate::message(op, nodeid, cr, parts).map_err(eno)?;
        self.tr.push(m, [p.as_ref().map_or(0, |p| p.id), 0], &Wait { nowait: true, ..Wait::default() }).map_err(eno)?;
        core::mem::forget(p); // until `answered`
        Ok(())
    }

    /// As after a LOOKUP that found the regular file `id`.
    #[cfg(all(test, feature = "hosttest"))]
    pub(crate) fn know_file(&self, id: u64) { self.account(id, S_IFREG, 0).unwrap(); }

    fn known(&self, ino: Ino) -> R<()> {
        if self.tr.dead() { return Err(ENOTCONN); }
        if self.st.lock().nodes.contains_key(&ino.0) { Ok(()) } else { Err(ESTALE) }
    }

    /// The server answered an entry for `nodeid`: count it (FORGET must return exactly this many)
    /// and check it against what we know. A type change is EIO and re-binds the node; a
    /// generation change drops every cache of it.
    fn account(&self, nodeid: u64, kind: u32, gen: u64) -> R<()> {
        self.ctr.lookups.fetch_add(1, Relaxed);
        let mut changed = false;
        let mut bad = false;
        {
            let mut s = self.st.lock();
            s.clock += 1;
            let tick = s.clock;
            match s.nodes.get_mut(&nodeid) {
                Some(n) => {
                    n.tick = tick;
                    n.nlookup += 1;
                    n.gone = false;
                    if n.kind != kind { n.kind = kind; n.gen = gen; changed = true; bad = true; }
                    else if n.gen != gen { n.gen = gen; changed = true; }
                }
                None => { s.nodes.insert(nodeid, Node { nlookup: 1, kind, gen, tick, busy: 0, gone: false }); }
            }
        }
        if changed { self.sv.bump_ns_gen(); }
        if bad { Err(EIO) } else { Ok(()) }
    }

    /// Over `MAX_NODES`: FORGET the least recently used half (never the root, `keep`, or a node held by an open
    /// handle or a request in flight) and drop the generic caches that may still name them. Not a full
    /// `drop_caches` on every lookup. An overlay may use any of them (see `drop_caches`): below one it is twice as many, the
    /// directories its layers are rooted at stay, and the daemon is not told. The overlay gets ESTALE for one that is gone and looks
    /// it up again; a daemon that was told could have given the node id to another file by then. It keeps such nodes until the end of the mount.
    fn trim(&self, keep: Ino) {
        if self.st.lock().nodes.len() <= MAX_NODES { return; }
        let stacked = self.sv.stacked();
        let limit = if stacked { 2 * MAX_NODES } else { MAX_NODES };
        if self.st.lock().nodes.len() <= limit { return; }
        // As if just used.
        let mut from = 0;
        while let Some(r) = self.sv.layer_root(from) {
            let mut s = self.st.lock();
            let tick = s.clock;
            if let Some(n) = s.nodes.get_mut(&r) { n.tick = tick; }
            let Some(next) = r.checked_add(1) else { break };
            from = next;
        }
        let v: Vec<(u64, u64)> = {
            let mut s = self.st.lock();
            if s.nodes.len() <= limit { return; }
            let open: alloc::collections::BTreeSet<u64> = s.handles.keys().map(|k| k.0).collect();
            let mut c: Vec<(u64, u64)> = Vec::new();
            if c.try_reserve_exact(s.nodes.len()).is_err() { return; } // the next lookup tries again
            c.extend(s.nodes.iter().filter(|(id, _)| **id != 1 && **id != keep.0 && !open.contains(id)).filter(|(_, n)| n.busy == 0).map(|(id, n)| (n.tick, *id)));
            c.sort_unstable();
            c.truncate(s.nodes.len() - limit / 2);
            let v: Vec<(u64, u64)> = c.into_iter().filter_map(|(_, id)| s.nodes.remove(&id).map(|n| (id, n.nlookup))).collect();
            self.forgotten(&v);
            v
        };
        if v.is_empty() { return; }
        if !stacked { self.forget(v); }
    }

    /// `v` was just taken out of the table, which is still locked: who misses a node there finds the epoch moved and looks the name
    /// up again, and names cached until now no longer lead to it.
    fn forgotten(&self, v: &[(u64, u64)]) { if !v.is_empty() { self.sv.bump_ns_gen(); } }

    fn check_kind(&self, ino: Ino, a: &Attr) -> R<()> {
        let mut s = self.st.lock();
        let Some(n) = s.nodes.get_mut(&ino.0) else { return Err(ESTALE) };
        if n.kind == a.kind() { return Ok(()); }
        n.kind = a.kind();
        drop(s);
        self.sv.bump_ns_gen();
        Err(EIO)
    }

    fn is_dir(&self, ino: Ino) -> bool { self.st.lock().nodes.get(&ino.0).map_or(false, |n| n.kind == S_IFDIR) }

    /// Decode a `fuse_entry_out` (+attr). nodeid 0 = negative entry (only where `neg_ok`).
    fn entry(&self, r: &[u8], neg_ok: bool) -> R<Lookup> {
        if r.len() < ENTRY_SZ { return Err(EIO); }
        let (id, gen) = (u64_at(r, 0), u64_at(r, 8));
        let ev = ttl(u64_at(r, 16), u32_at(r, 32));
        let av = ttl(u64_at(r, 24), u32_at(r, 36));
        if id == 0 { return if neg_ok { Ok(Lookup::Neg(Some(ev))) } else { Err(EIO) }; }
        let attr = match attr_of(&r[40..ENTRY_SZ], gen) {
            Ok(a) => a,
            // The server counted this lookup: give it back at once (the node is not entered in the table).
            Err(e) => { self.ctr.lookups.fetch_add(1, Relaxed); self.forget(alloc::vec![(id, 1)]); return Err(e); }
        };
        // The root is nobody's entry (Linux `invalid_nodeid`); it is never FORGOTten either.
        if id == 1 { return Err(EIO); }
        self.account(id, attr.kind(), gen)?;
        let mut attr = attr;
        self.overlay(id, &mut attr);
        Ok(Lookup::Pos(Entry { ino: Ino(id), gen: Gen(attr.gen), attr, entry_ttl_ns: ev, attr_ttl_ns: av }))
    }
    fn entry_pos(&self, r: &[u8]) -> R<Entry> {
        match self.entry(r, false)? { Lookup::Pos(e) => Ok(e), Lookup::Neg(_) => Err(EIO) }
    }

    fn attr_out(&self, ino: Ino, r: &[u8]) -> R<(Attr, u64)> {
        if r.len() < 16 + ATTR_SZ { return Err(EIO); }
        let t = ttl(u64_at(r, 0), u32_at(r, 8));
        let gen = self.st.lock().nodes.get(&ino.0).map_or(0, |n| n.gen);
        let mut a = attr_of(&r[16..16 + ATTR_SZ], gen)?;
        self.check_kind(ino, &a)?;
        self.note_attr(ino, &a);
        self.overlay(ino.0, &mut a);
        Ok((a, t))
    }

    /// FORGET `v` = (nodeid, nlookup) pairs; BATCH_FORGET once the server speaks >= 7.16.
    fn forget(&self, v: Vec<(u64, u64)>) {
        if v.is_empty() { return; }
        let cr = Cr { uid: 0, gid: 0, pid: 0 };
        for (_, n) in &v { self.ctr.forgets.fetch_add(*n, Relaxed); }
        if v.len() == 1 || self.init().minor < 16 {
            for (id, n) in v { self.ctr.forget_msgs.fetch_add(1, Relaxed); self.tr.post(FORGET, id, &cr, &[&n.to_le_bytes()]); }
            return;
        }
        for ch in v.chunks(2000) { // under 32 KiB: a size the allocator waits for
            let mut b = Vec::with_capacity(8 + ch.len() * 16);
            b.extend_from_slice(&(ch.len() as u32).to_le_bytes());
            b.extend_from_slice(&0u32.to_le_bytes());
            for (id, n) in ch { b.extend_from_slice(&id.to_le_bytes()); b.extend_from_slice(&n.to_le_bytes()); }
            self.ctr.forget_msgs.fetch_add(1, Relaxed);
            self.tr.post(BATCH_FORGET, 0, &cr, &[&b]);
        }
    }

    /// Nodes the server must still be told about: (nodeid, nlookup), without the root and open nodes.
    pub fn outstanding(&self) -> usize { self.st.lock().nodes.len() }

    // ── remote invalidation (FUSE notify), hooks for the generic caches ─────────────────────
    pub fn notify_inval_inode(&self, ino: u64, off: i64, len: i64) {
        if !self.st.lock().nodes.contains_key(&ino) { return; }
        // off < 0: attributes only (no page range); len 0: to the end of the file.
        let o = if off < 0 { u64::MAX } else { off as u64 };
        // Built in, the kernel's Serve calls `invalidate` on this object (pc_invalidate). A module drops the pages here and
        // tells the kernel not to call its `invalidate` slot back (KINV_NOCB, rule U3).
        #[cfg(feature = "module")]
        { self.pc_invalidate(Ino(ino), o, len.max(0) as u64); self.sv.inval_inode_nocb(ino, o, len.max(0) as u64); }
        #[cfg(not(feature = "module"))]
        self.sv.inval_inode(ino, o, len.max(0) as u64);
    }
    pub fn notify_inval_entry(&self, parent: u64, name: &[u8]) {
        if !valid_name(name) || !self.st.lock().nodes.contains_key(&parent) { return; }
        self.sv.inval_entry(parent, name);
    }
    /// Handle one decoded notification message body (`code`, payload after the 16 byte header).
    pub fn notify(&self, code: i32, p: &[u8]) {
        match code {
            NOTIFY_POLL => { self.poll_gen.fetch_add(1, Relaxed); kenv::wake_class(crate::POLL_CLASS, 0); }
            NOTIFY_STORE => self.notify_store(p),
            NOTIFY_RETRIEVE => self.notify_retrieve(p),
            NOTIFY_INVAL_INODE if p.len() >= 24 => self.notify_inval_inode(u64_at(p, 0), u64_at(p, 8) as i64, u64_at(p, 16) as i64),
            NOTIFY_INVAL_ENTRY if p.len() >= 16 => {
                let nl = u32_at(p, 8) as usize;
                if p.len() >= 16 + nl + 1 && p[16 + nl] == 0 { self.notify_inval_entry(u64_at(p, 0), &p[16..16 + nl]); }
            }
            NOTIFY_DELETE if p.len() >= 24 => {
                let nl = u32_at(p, 16) as usize;
                if p.len() >= 24 + nl + 1 && p[24 + nl] == 0 {
                    self.notify_inval_entry(u64_at(p, 0), &p[24..24 + nl]);
                    self.notify_inval_inode(u64_at(p, 8), 0, 0);
                }
            }
            _ => {}
        }
    }

    /// GETATTR for a page fault: a signal goes unmentioned (see [`Wait::quiet`]).
    fn getattr_quiet(&self, ino: Ino) -> R<Attr> {
        let r = self.request(GETATTR, ino.0, None, &Self::cr(&Self::cx_now()), &[&[0u8; 16]], &Wait { quiet: true, ..Wait::default() })?;
        self.attr_out(ino, &r).map(|x| x.0)
    }

    /// `fill`: for the page cache.
    pub(crate) fn rd(&self, ino: Ino, fh: Fh, off: u64, n: usize, cr: &Cr, fill: bool) -> R<Vec<u8>> {
        // Pages that were dropped from the cache while the daemon still has their WRITE.
        self.late_wait(ino, off, off.saturating_add(n as u64), &kenv::fatal)?;
        let mut ri = [0u8; 40];
        p64(&mut ri, 0, fh.0); p64(&mut ri, 8, off); p32(&mut ri, 16, n as u32);
        let r = self.request(READ, ino.0, None, cr, &[&ri], &Wait { quiet: fill, ..Wait::default() })?;
        if r.len() > n { return Err(EIO); }
        Ok(r)
    }
    pub(crate) fn max_io(&self) -> usize { (self.init().max_write as usize).clamp(4096, 1 << 20) }
    /// One WRITE request of a write(2) past the page cache. Nothing waits for it: on such a file a READ may be what lets the daemon
    /// answer it.
    pub(crate) fn wr(&self, ino: Ino, fh: Fh, off: u64, data: &[u8], cr: &Cr) -> R<usize> {
        self.after_writes(ino, off, off.saturating_add(data.len() as u64))?;
        let mut wi = [0u8; 40];
        p64(&mut wi, 0, fh.0); p64(&mut wi, 8, off); p32(&mut wi, 16, data.len() as u32);
        let r = self.call(WRITE, ino.0, cr, &[&wi, data])?;
        let w = u32_at(&r, 0) as usize;
        if r.len() < 8 || w > data.len() { return Err(EIO); }
        Ok(w)
    }
}

impl FuseFs {
    /// Before the last FORGETs of an unmount: give the daemon a short time to answer what nobody waits for (the RELEASE of the
    /// last close), because a node named by an open request is not forgotten. A daemon that does not answer holds up nothing.
    pub(crate) fn settle(&self) {
        let end = kenv::monotonic_ns() + 300_000_000;
        while self.st.lock().held != 0 {
            if self.tr.dead() || kenv::fatal() || kenv::monotonic_ns() > end { return; }
            kenv::poll_prepare_until(kenv::monotonic_ns() + 2_000_000);
            kenv::poll_commit();
        }
    }
}

impl SuperOps for FuseFs {
    fn info(&self) -> FsInfo {
        let mut f = FsFeatures::REMOTE | FsFeatures::XATTR;
        if !self.cfg.default_perms { f |= FsFeatures::NOPERM; }
        FsInfo { magic: FUSE_MAGIC, name: "fuse", features: FsFeatures(f), wpolicy: WritePolicy::Through, blksize: 4096,
                 max_file: i64::MAX as u64, time_gran_ns: 1, name_max: NAME_MAX as u32 }
    }
    fn root(&self) -> Ino { Ino(1) }
    fn statfs(&self) -> R<StatFs> {
        let r = self.call(STATFS, 1, &Self::cr(&Self::cx_now()), &[])?;
        if r.len() < 48 { return Err(EIO); }
        Ok(StatFs {
            magic: FUSE_MAGIC, bsize: u32_at(&r, 40).max(512), blocks: u64_at(&r, 0).max(1), bfree: u64_at(&r, 8), bavail: u64_at(&r, 16),
            files: u64_at(&r, 24), ffree: u64_at(&r, 32), namelen: if u32_at(&r, 44) == 0 { 255 } else { u32_at(&r, 44) },
            frsize: u32_at(&r, 40).max(512), flags: 0,
        })
    }
    /// `wait`: until the daemon has everything; the first error, EINTR when the caller is killed. Else only send what it has
    /// room for: EAGAIN while something is left or not answered.
    fn sync_fs(&self, wait: bool) -> R<()> { self.flush_all(wait, wait) }
    fn umount_begin(&self) { self.tr.abort() }
    fn iget(&self, ino: Ino, gen: Gen) -> R<Attr> {
        self.known(ino)?;
        let a = self.getattr(ino)?;
        if a.gen != gen.0 { return Err(ESTALE); }
        Ok(a)
    }
    fn trait_mutations(&self) -> bool { true }
    fn has_ioctl(&self) -> bool { true }
    fn atomic_trunc(&self) -> bool { self.init().flags & F_ATOMIC_O_TRUNC != 0 }
    /// drop_caches: the generic layer forgot every dentry/inode, so every node the server was told
    /// about (except the root and nodes held by open handles or a request in flight) is FORGOTten with its exact count.
    /// Below an overlay none is: it keeps the node ids of its files, and the next access would be ESTALE (see `trim`). Linux keeps
    /// those the overlay has dentries of, and forgets the others.
    fn drop_caches(&self, _level: u32) {
        self.pc_drop_caches();
        if self.sv.stacked() { return; }
        let v: Vec<(u64, u64)> = {
            let mut s = self.st.lock();
            let open: Vec<u64> = s.handles.keys().map(|k| k.0).collect();
            let ids: Vec<u64> = s.nodes.iter().filter(|(id, n)| **id != 1 && n.busy == 0 && !open.contains(id)).map(|(id, _)| *id).collect();
            let v: Vec<(u64, u64)> = ids.into_iter().filter_map(|id| s.nodes.remove(&id).map(|n| (id, n.nlookup))).collect();
            self.forgotten(&v);
            v
        };
        self.forget(v);
    }
    #[cfg(feature = "module")]
    fn bind_kernel_serve(&self, sb: usize) {
        self.sv.bind_sb(sb);
        if let Some((u, g)) = self.cfg.owner { self.sv.owner_only(u, g); }
    }
    /// The mount goes away: FORGET what the daemon was told about, then the end of the connection (`fuseblk`: DESTROY first).
    #[cfg(feature = "module")]
    fn shutdown(&self) { let _ = self.flush_all(true, false); self.settle(); self.drop_caches(2); self.tr.destroy(); }
    fn evict(&self, ino: Ino, _nlookup: u64) {
        let v = {
            let mut s = self.st.lock();
            if ino.0 == 1 { return; }
            let open = s.handles.range((ino.0, 0)..=(ino.0, u64::MAX)).next().is_some();
            // Only written pages keep it open: it goes with the answer of its RELEASE.
            if open && !self.is_closing(ino) { return; }
            if let Some(n) = s.nodes.get_mut(&ino.0) { if n.busy != 0 || open { n.gone = true; return; } }
            s.nodes.remove(&ino.0).map(|n| (ino.0, n.nlookup))
        };
        if let Some(x) = v { self.pc_forget(ino); self.forget(alloc::vec![x]); }
    }
}

impl InodeOps for FuseFs {
    fn lookup(&self, dir: Ino, name: &[u8], cx: &Cx) -> R<Entry> {
        match self.lookup2(dir, name, cx)? { Lookup::Pos(e) => Ok(e), Lookup::Neg(_) => Err(ENOENT) }
    }
    fn lookup2(&self, dir: Ino, name: &[u8], cx: &Cx) -> R<Lookup> {
        let _stay = kenv::MustFinish::new();
        self.known(dir)?;
        if !valid_name(name) { return Err(if name.len() > NAME_MAX { ENAMETOOLONG } else { EINVAL }); }
        self.trim(dir);
        match self.call(LOOKUP, dir.0, &Self::cr(cx), &[&nul(name)]) {
            // An ENOENT error carries no timeout: not cached (Linux revalidates it every time).
            Err(e) if e == ENOENT => Ok(Lookup::Neg(Some(0))),
            Err(e) => Err(e),
            Ok(r) => match self.entry(&r, true)? {
                // A directory that is its own child (Linux: `d_splice_alias` answers ELOOP).
                Lookup::Pos(e) if e.ino == dir => Err(Errno(40)),
                l => Ok(l),
            },
        }
    }
    fn getattr(&self, ino: Ino) -> R<Attr> { self.getattr_ttl(ino).map(|x| x.0) }
    fn getattr_ttl(&self, ino: Ino) -> R<(Attr, u64)> {
        self.known(ino)?;
        let r = self.call(GETATTR, ino.0, &Self::cr(&Self::cx_now()), &[&[0u8; 16]])?;
        self.attr_out(ino, &r)
    }
    /// fstat: GETATTR with FUSE_GETATTR_FH and the open handle.
    fn getattr_fh(&self, ino: Ino, fh: Fh) -> R<(Attr, u64)> {
        self.known(ino)?;
        let mut b = [0u8; 16];
        p32(&mut b, 0, 1); p64(&mut b, 8, fh.0);
        let r = self.call(GETATTR, ino.0, &Self::cr(&Self::cx_now()), &[&b])?;
        self.attr_out(ino, &r)
    }
    fn setattr(&self, ino: Ino, sa: &SetAttr, cx: &Cx) -> R<Attr> { self.setattr_x(ino, None, sa, cx) }
    fn setattr_fh(&self, ino: Ino, fh: Fh, sa: &SetAttr, cx: &Cx) -> R<Attr> { self.setattr_x(ino, Some(fh), sa, cx) }

    fn readdir(&self, dir: Ino, cookie: u64, _plus: bool, sink: &mut dyn DirSink) -> R<()> {
        let _stay = kenv::MustFinish::new();
        self.known(dir)?;
        let cx = Self::cx_now();
        let cr = Self::cr(&cx);
        // Any open handle of the directory is good for READDIR (the offset is explicit); else a temporary one.
        let held = { self.st.lock().handles.keys().find(|k| k.0 == dir.0).map(|k| k.1) };
        let (fh, tmp) = match held { Some(h) => (h, false), None => (self.do_open(dir, 0, &cx, true)?.0 .0, true) };
        let r = self.readdir_at(dir, fh, cookie, &cr, sink);
        if tmp { self.do_release(dir, Fh(fh), &cx); }
        r
    }
    fn readlink(&self, ino: Ino, out: &mut Vec<u8>) -> R<()> {
        self.known(ino)?;
        let r = self.call(READLINK, ino.0, &Self::cr(&Self::cx_now()), &[])?;
        if r.is_empty() || r.len() > PATH_MAX || r.contains(&0) { return Err(EIO); }
        out.extend_from_slice(&r);
        Ok(())
    }
    fn create(&self, dir: Ino, name: &[u8], n: NewNode<'_>, mode: u32, cx: &Cx) -> R<Entry> {
        let _stay = kenv::MustFinish::new();
        self.known(dir)?;
        if !valid_name(name) { return Err(if name.len() > NAME_MAX { ENAMETOOLONG } else { EINVAL }); }
        let cr = Self::cr(cx);
        let (pm, umask) = self.new_mode(mode);
        let want = match n { NewNode::Dir => S_IFDIR, NewNode::Symlink(_) => S_IFLNK, NewNode::Reg => S_IFREG, NewNode::Chr(_) => S_IFCHR, NewNode::Blk(_) => S_IFBLK,
                             NewNode::Fifo => S_IFIFO, NewNode::Sock => S_IFSOCK, NewNode::Whiteout | NewNode::Tmpfile => return Err(EOPNOTSUPP) };
        let ent = match n {
            NewNode::Dir => {
                let mut h = [0u8; 8];
                p32(&mut h, 0, pm); p32(&mut h, 4, umask);
                self.entry_pos(&self.call(MKDIR, dir.0, &cr, &[&h, &nul(name)])?)?
            }
            NewNode::Symlink(t) => {
                if t.is_empty() || t.len() > PATH_MAX || t.contains(&0) { return Err(EINVAL); }
                self.entry_pos(&self.call(SYMLINK, dir.0, &cr, &[&nul(name), &nul(t)])?)?
            }
            NewNode::Reg => match self.mknod(dir, name, S_IFREG | pm, 0, umask, &cr) {
                Err(e) if e == ENOSYS => {
                    // No MKNOD: CREATE and close the handle again.
                    let (e, h) = self.create_open(dir, name, mode, O_ACCMODE_RW, cx)?;
                    if let Some((fh, _)) = h { self.do_release(e.ino, fh, cx); }
                    e
                }
                r => r?,
            },
            NewNode::Chr(d) => self.mknod(dir, name, S_IFCHR | pm, d, umask, &cr)?,
            NewNode::Blk(d) => self.mknod(dir, name, S_IFBLK | pm, d, umask, &cr)?,
            NewNode::Fifo => self.mknod(dir, name, S_IFIFO | pm, 0, umask, &cr)?,
            NewNode::Sock => self.mknod(dir, name, S_IFSOCK | pm, 0, umask, &cr)?,
            NewNode::Whiteout | NewNode::Tmpfile => return Err(EOPNOTSUPP),
        };
        // Something else than what was asked for (Linux `create_new_entry`).
        if ent.attr.kind() != want { return Err(EIO); }
        Ok(ent)
    }
    fn create_open(&self, dir: Ino, name: &[u8], mode: u32, flags: u32, cx: &Cx) -> R<(Entry, Option<(Fh, OpenFlags)>)> {
        let _stay = kenv::MustFinish::new();
        self.known(dir)?;
        if !valid_name(name) { return Err(if name.len() > NAME_MAX { ENAMETOOLONG } else { EINVAL }); }
        let cr = Self::cr(cx);
        let (pm, umask) = self.new_mode(mode);
        if self.st.lock().no_create { return self.mknod(dir, name, S_IFREG | pm, 0, umask, &cr).map(|e| (e, None)); }
        // The caller's open flags go to the server as they are (O_CREAT/O_EXCL/O_TRUNC/O_APPEND included).
        let mut h = [0u8; 16];
        p32(&mut h, 0, flags); p32(&mut h, 4, S_IFREG | pm); p32(&mut h, 8, umask);
        match self.call(CREATE, dir.0, &cr, &[&h, &nul(name)]) {
            Ok(r) => {
                if r.len() < ENTRY_SZ + 16 { return Err(EIO); }
                let (fh, fl) = (u64_at(&r, ENTRY_SZ), u32_at(&r, ENTRY_SZ + 8));
                let id = Ino(u64_at(&r, 0));
                if id.0 <= 1 || !matches!(attr_of(&r[40..ENTRY_SZ], 0), Ok(a) if a.kind() == S_IFREG) {
                    // The server opened a handle for an entry we refuse: give it back, before a FORGET of the node.
                    let mut b = [0u8; 24];
                    p64(&mut b, 0, fh);
                    if id.0 != 0 { let _ = self.send(RELEASE, id.0, &cr, &[&b]); }
                    return self.entry_pos(&r).and(Err(EIO));
                }
                // The handle belongs to this open: returned directly, never parked by node id. It is in the table before the
                // node is, so that no `drop_caches` finds the node without it.
                self.st.lock().handles.entry((id.0, fh)).or_default().push(Hd { uid: cx.fsuid, gid: cx.fsgid, pid: Self::pid_of(cx), dir: false, noop: false, oflags: fl, wr: flags & O_ACCMODE != 0, since: self.pc.maps.get(id).err.sample() });
                let e = match self.entry_pos(&r) { Ok(e) => e, Err(er) => { self.release_now(id, Fh(fh)); return Err(er); } };
                if fl & 3 == 0 { self.pc_drop_all(e.ino); }
                Ok((e, Some((Fh(fh), open_flags(fl, self.init().flags2 & px::F2_DIRECT_IO_ALLOW_MMAP != 0)))))
            }
            Err(e) if e == ENOSYS => {
                self.st.lock().no_create = true;
                self.mknod(dir, name, S_IFREG | pm, 0, umask, &cr).map(|e| (e, None))
            }
            Err(e) => Err(e),
        }
    }
    fn remote_access(&self, ino: Ino, mask: u32, cx: &Cx) -> R<()> {
        self.known(ino)?;
        if self.st.lock().no_access { return Ok(()); }
        let mut b = [0u8; 8];
        p32(&mut b, 0, mask & 7);
        match self.call(ACCESS, ino.0, &Self::cr(cx), &[&b]) {
            Ok(_) => Ok(()),
            Err(e) if e == ENOSYS => { self.st.lock().no_access = true; Ok(()) }
            Err(e) => Err(e),
        }
    }
    fn link(&self, ino: Ino, dir: Ino, name: &[u8], cx: &Cx) -> R<Entry> {
        let _stay = kenv::MustFinish::new();
        self.known(ino)?; self.known(dir)?;
        if !valid_name(name) { return Err(EINVAL); }
        let r = self.call2(LINK, dir.0, ino, &Self::cr(cx), &[&ino.0.to_le_bytes(), &nul(name)])?;
        self.entry_pos(&r)
    }
    fn unlink(&self, dir: Ino, name: &[u8], rmdir: bool, cx: &Cx) -> R<()> {
        self.known(dir)?;
        if !valid_name(name) { return Err(EINVAL); }
        self.call(if rmdir { RMDIR } else { UNLINK }, dir.0, &Self::cr(cx), &[&nul(name)]).map(|_| ())
    }
    fn rename(&self, od: Ino, on: &[u8], nd: Ino, nn: &[u8], f: RenameFlags, cx: &Cx) -> R<()> {
        self.known(od)?; self.known(nd)?;
        if !valid_name(on) || !valid_name(nn) { return Err(EINVAL); }
        let cr = Self::cr(cx);
        if f.0 == 0 {
            self.call_sent(RENAME, od.0, nd, &cr, &[&nd.0.to_le_bytes(), &nul(on), &nul(nn)]).map(|_| ())
        } else {
            if self.no_rename2.load(Relaxed) { return Err(EINVAL); }
            let mut h = [0u8; 16];
            p64(&mut h, 0, nd.0); p32(&mut h, 8, f.0);
            match self.call_sent(RENAME2, od.0, nd, &cr, &[&h, &nul(on), &nul(nn)]) {
                Err(e) if e == ENOSYS => { self.no_rename2.store(true, Relaxed); Err(EINVAL) }
                r => r.map(|_| ()),
            }
        }
    }
    fn xattr_get(&self, ino: Ino, ns: XattrNs, name: &[u8], out: &mut Vec<u8>) -> R<usize> {
        self.known(ino)?;
        if self.no_getxattr.load(Relaxed) { return Err(EOPNOTSUPP); }
        let full = xname(ns, name);
        let mut h = [0u8; 8];
        p32(&mut h, 0, 1 << 16);
        // (every write asks for the file capabilities)
        let r = self.call(GETXATTR, ino.0, &Self::cr(&Self::cx_now()), &[&h, &nul(&full)]).map_err(|e| if e == ENOSYS { self.no_getxattr.store(true, Relaxed); EOPNOTSUPP } else { e })?;
        if r.len() > 1 << 16 { return Err(EIO); }
        out.extend_from_slice(&r);
        Ok(r.len())
    }
    fn xattr_set(&self, ino: Ino, ns: XattrNs, name: &[u8], v: &[u8], flags: u32) -> R<()> {
        self.known(ino)?;
        let full = xname(ns, name);
        let mut h = [0u8; 16];
        p32(&mut h, 0, v.len() as u32); p32(&mut h, 4, flags);
        let hdr: &[u8] = if self.init().flags & F_SETXATTR_EXT != 0 { &h } else { &h[..8] };
        self.call(SETXATTR, ino.0, &Self::cr(&Self::cx_now()), &[hdr, &nul(&full), v]).map(|_| ()).map_err(|e| if e == ENOSYS { EOPNOTSUPP } else { e })
    }
    fn xattr_list(&self, ino: Ino, out: &mut Vec<u8>) -> R<()> {
        self.known(ino)?;
        let mut h = [0u8; 8];
        p32(&mut h, 0, 1 << 16);
        let r = match self.call(LISTXATTR, ino.0, &Self::cr(&Self::cx_now()), &[&h]) {
            Err(e) if e == ENOSYS => return Ok(()),
            x => x?,
        };
        // Names, each ended by a NUL, none empty (Linux `fuse_verify_xattr_list`).
        if r.len() > 1 << 16 || (!r.is_empty() && (r[0] == 0 || r.last() != Some(&0) || r.windows(2).any(|w| w == [0, 0]))) { return Err(EIO); }
        out.extend_from_slice(&r);
        Ok(())
    }
    fn xattr_remove(&self, ino: Ino, ns: XattrNs, name: &[u8]) -> R<()> {
        self.known(ino)?;
        let full = xname(ns, name);
        self.call(REMOVEXATTR, ino.0, &Self::cr(&Self::cx_now()), &[&nul(&full)]).map(|_| ()).map_err(|e| if e == ENOSYS { EOPNOTSUPP } else { e })
    }
}

const O_ACCMODE_RW: u32 = 2;

fn xname(ns: XattrNs, name: &[u8]) -> Vec<u8> {
    let p: &[u8] = match ns { XattrNs::User => b"user.", XattrNs::Trusted => b"trusted.", XattrNs::Security => b"security.", XattrNs::System => b"system." };
    let mut v = p.to_vec();
    v.extend_from_slice(name);
    v
}

impl FuseFs {
    /// The permissions a request to make a file carries, and the umask: taken off already unless the daemon does that itself.
    fn new_mode(&self, mode: u32) -> (u32, u32) {
        let (perm, umask) = (mode & 0o7777, (mode >> 16) & 0o777);
        (if self.init().flags & px::F_DONT_MASK != 0 { perm } else { perm & !umask }, umask)
    }
    fn mknod(&self, dir: Ino, name: &[u8], mode: u32, dev: u64, umask: u32, cr: &Cr) -> R<Entry> {
        let mut h = [0u8; 16];
        let rd = (((dev >> 8) & 0xfff) as u32) << 8 | (dev & 0xff) as u32;
        p32(&mut h, 0, mode); p32(&mut h, 4, rd); p32(&mut h, 8, umask);
        self.entry_pos(&self.call(MKNOD, dir.0, cr, &[&h, &nul(name)])?)
    }

    /// OPEN / OPENDIR; `dir` forces OPENDIR (internal readdir handle).
    fn do_open(&self, ino: Ino, flags: u32, cx: &Cx, dir: bool) -> R<(Fh, OpenFlags)> {
        let _stay = kenv::MustFinish::new();
        self.known(ino)?;
        // Until the handle is in the table, which holds the node from then on: `drop_caches` may come between the answer and that.
        let _pin = self.pin(ino.0)?;
        let isdir = dir || self.is_dir(ino);
        let atomic = !isdir && flags & O_TRUNC != 0 && self.init().flags & F_ATOMIC_O_TRUNC != 0;
        // The OPEN truncates in the daemon: with a writeback cache, whose size the kernel keeps, writers wait until it is
        // done, as for a truncate (see `setattr_x`). Only then, as on Linux: a daemon may write the same file while it answers.
        let mut _g = if atomic && self.wb_on() { Some(self.gate(ino)?) } else { None };
        // Dirty pages reach the daemon before an O_TRUNC open empties the file under them.
        if !isdir && flags & O_TRUNC != 0 { self.flush_first(ino)?; }
        let mut _w = if _g.is_some() { Some(self.no_writes(ino)?) } else { None };
        let noop = { let s = self.st.lock(); if isdir { s.no_opendir } else { s.no_open } };
        let (fh, fl) = if noop { (0, 0) } else {
            let mut of = if isdir { 0 } else { flags & (O_ACCMODE | O_APPEND) };
            if atomic { of |= O_TRUNC; }
            let mut oi = [0u8; 8];
            p32(&mut oi, 0, of);
            match self.call(if isdir { OPENDIR } else { OPEN }, ino.0, &Self::cr(cx), &[&oi]) {
                Ok(r) => { if r.len() < 16 { return Err(EIO); } (u64_at(&r, 0), u32_at(&r, 8)) }
                Err(e) if e == ENOSYS => {
                    let mut s = self.st.lock();
                    if isdir { s.no_opendir = true } else { s.no_open = true }
                    (0, 0)
                }
                Err(e) => return Err(e),
            }
        };
        let since = if isdir { 0 } else { self.pc.maps.get(ino).err.sample() };
        self.st.lock().handles.entry((ino.0, fh)).or_default().push(Hd { uid: cx.fsuid, gid: cx.fsgid, pid: Self::pid_of(cx), dir: isdir, noop, oflags: fl, wr: !isdir && flags & O_ACCMODE != 0, since });
        // Linux fuse_finish_open: an atomic O_TRUNC open leaves an empty file, one without KEEP_CACHE drops the cached pages
        // (dirty ones are written first: not those that the truncate cut off).
        if atomic {
            // The file is open already, so a signal does not end it here: the size is asked for again anyway.
            if _g.is_none() { _g = self.gate(ino).ok(); }
            self.pc_truncated(ino, 0);
            _w = None;
        }
        if !isdir && !noop && fl & 3 == 0 { self.pc_drop_all(ino); }
        Ok((Fh(fh), open_flags(fl, self.init().flags2 & px::F2_DIRECT_IO_ALLOW_MMAP != 0)))
    }

    fn do_release(&self, ino: Ino, fh: Fh, _cx: &Cx) {
        let _stay = kenv::MustFinish::new();
        // Written pages go to the daemon with a writable handle and its credentials. close(2) waited for them; what is left
        // (the process was killed, or this was a mapping's handle) keeps the handle until the daemon has it.
        if let Some(h) = self.hd_of(ino, fh) {
            if h.wr && !h.dir && !h.noop {
                let _ = self.flush_inode_all(ino, None, false);
                if self.close_later(ino, fh) { return; }
            }
        }
        self.release_now(ino, fh);
    }

    /// The handle goes. Nobody waits for the answer, as on Linux.
    pub(super) fn release_now(&self, ino: Ino, fh: Fh) {
        // The handle held the node; from here on this does, until RELEASE is answered.
        let pin = self.pin(ino.0).ok();
        let dead = self.tr.dead();
        let hd = {
            let mut s = self.st.lock();
            let k = (ino.0, fh.0);
            // A write-back that chose this handle a moment ago (`claim`): not under its hands.
            if !dead && s.handles.get(&k).is_some_and(|v| v.last().is_some_and(|h| h.wr && !h.dir)) && self.late_through(ino, fh) {
                drop(s);
                drop(pin);
                return self.close_after(ino, fh);
            }
            let Some(v) = s.handles.get_mut(&k) else { return };
            let h = v.pop();
            if v.is_empty() { s.handles.remove(&k); }
            h
        };
        let Some(h) = hd else { return };
        if h.noop { return; }
        let cr = Cr { uid: h.uid, gid: h.gid, pid: h.pid };
        let mut b = [0u8; 24];
        p64(&mut b, 0, fh.0);
        let _ = self.send_held(pin, if h.dir { RELEASEDIR } else { RELEASE }, ino.0, &cr, &[&b]);
    }

    fn readdir_at(&self, dir: Ino, fh: u64, cookie: u64, cr: &Cr, sink: &mut dyn DirSink) -> R<()> {
        let _stay = kenv::MustFinish::new();
        let plus = self.cfg.readdirplus && self.init().flags & F_DO_READDIRPLUS != 0;
        let mut ri = [0u8; 40];
        p64(&mut ri, 0, fh); p64(&mut ri, 8, cookie); p32(&mut ri, 16, 65536);
        let ftok = self.sv.fill_begin(); // before the request: the listing is a fill (no token: nothing is cached)
        let r = self.call(if plus { READDIRPLUS } else { READDIR }, dir.0, cr, &[&ri])?;
        if r.len() > 65536 { return Err(EIO); }
        // Parse and account the whole reply first: every entry the server sent counts, even those the
        // caller's buffer cannot take (they are sent again after the cookie).
        struct E { name: Vec<u8>, ino: u64, kind: DirKind, next: u64, ent: Option<Entry> }
        let mut out: Vec<E> = Vec::new();
        let mut o = 0usize;
        let mut err = None;
        while o < r.len() {
            let hdr = if plus { ENTRY_SZ } else { 0 };
            if o + hdr + 24 > r.len() { err = Some(EIO); break; }
            let (ino, off, nl, ty) = (u64_at(&r, o + hdr), u64_at(&r, o + hdr + 8), u32_at(&r, o + hdr + 16) as usize, u32_at(&r, o + hdr + 20));
            if nl == 0 || nl > 1024 || o + hdr + 24 + nl > r.len() { err = Some(EIO); break; }
            let name = &r[o + hdr + 24..o + hdr + 24 + nl];
            let dot = name == b"." || name == b"..";
            if name.iter().any(|&b| b == b'/' || b == 0) { err = Some(EIO); break; }
            let mut ent = None;
            if plus {
                let id = u64_at(&r, o);
                if id > 1 && !dot { // (the root as an entry: listed, nothing cached)
                    match self.entry(&r[o..o + ENTRY_SZ], false) { Ok(Lookup::Pos(e)) => ent = Some(e), _ => { err = Some(EIO); break; } }
                }
            }
            let kind = match ty { 1 => DirKind::Fifo, 2 => DirKind::Chr, 4 => DirKind::Dir, 6 => DirKind::Blk, 8 => DirKind::Reg, 10 => DirKind::Lnk, 12 => DirKind::Sock, _ => DirKind::Unknown };
            // No memory: the entries so far; the reader comes back for the rest.
            let mut nm = Vec::new();
            if out.try_reserve(1).is_err() || nm.try_reserve_exact(nl).is_err() {
                if out.is_empty() { err = Some(ENOMEM); }
                break;
            }
            nm.extend_from_slice(name);
            out.push(E { name: nm, ino, kind, next: off, ent });
            o += hdr + ((24 + nl + 7) & !7);
        }
        if let Some(t) = &ftok {
            let v: Vec<(&[u8], &Entry)> = out.iter().filter_map(|e| e.ent.as_ref().map(|x| (&e.name[..], x))).collect();
            self.sv.seed_fill_v(dir.0, &v, t);
        }
        for e in &out {
            if !sink.push(&e.name, Ino(e.ino), e.kind, e.next, e.ent) { return Ok(()); }
        }
        match err { Some(e) => Err(e), None => Ok(()) }
    }
}

fn open_flags(fl: u32, dio_mmap: bool) -> OpenFlags {
    let mut f = 0;
    if fl & 1 != 0 { f |= OpenFlags::DIRECT_IO; if dio_mmap { f |= OpenFlags::DIO_MMAP; } }
    if fl & 2 != 0 { f |= OpenFlags::KEEP_CACHE; }
    if fl & 4 != 0 { f |= OpenFlags::NONSEEKABLE; }
    if fl & 16 != 0 { f |= OpenFlags::STREAM; }
    OpenFlags(f)
}

impl FileOps for FuseFs {
    fn open(&self, ino: Ino, flags: u32, cx: &Cx) -> R<(Fh, OpenFlags)> { self.do_open(ino, flags, cx, false) }
    fn flush(&self, ino: Ino, fh: Fh) -> R<()> {
        let Some(h) = self.hd_of(ino, fh).filter(|h| !h.dir && !h.noop) else { return Ok(()) };
        self.flush_inode(ino, Some(fh))?;
        if self.no_flush.load(Relaxed) { return Ok(()); }
        let cr = Cr { uid: h.uid, gid: h.gid, pid: h.pid };
        let mut b = [0u8; 24];
        p64(&mut b, 0, fh.0);
        // Nobody reads the result of a close at the end of a process, and the daemon may be that process.
        // Inside `exit()` with `sched.killunwind=1` there is time for the answer, but not for ever.
        let exit = kenv::in_exit().is_some();
        if !exit && kenv::fatal() { return self.send(FLUSH, ino.0, &cr, &[&b]); }
        match self.request(FLUSH, ino.0, None, &cr, &[&b], &Wait { keep: true, exit, ..Wait::default() }) {
            Err(e) if e == ENOSYS => { self.no_flush.store(true, Relaxed); Ok(()) }
            r => r.map(|_| ()),
        }
    }
    /// msync(MS_ASYNC): it only starts.
    fn flush_pages(&self, ino: Ino) { let _ = self.flush_inode_all(ino, None, false); }
    fn map_direct(&self, ino: Ino) { self.pc_drop_all(ino); }
    fn release(&self, ino: Ino, fh: Fh) { self.do_release(ino, fh, &Self::cx_now()) }
    // The daemon may answer every OPEN with the same handle.
    fn late_sample(&self, ino: Ino) -> u32 { self.pc.maps.peek(ino).map_or(0, |m| m.err.sample()) }
    fn late_error(&self, ino: Ino, since: &mut u32) -> R<()> { self.pc.maps.peek(ino).map_or(Ok(()), |m| m.err.check(since)) }
    fn fsync(&self, ino: Ino, fh: Fh, datasync: bool) -> R<()> {
        self.known(ino)?;
        let mut b = [0u8; 16];
        p64(&mut b, 0, fh.0); p32(&mut b, 8, datasync as u32);
        let dir = self.is_dir(ino);
        // (As on Linux the daemon gets no FSYNC then.)
        if !dir && !self.fsync_pages(ino, fh)? { return Ok(()); }
        match self.call(if dir { FSYNCDIR } else { FSYNC }, ino.0, &Self::cr(&Self::cx_now()), &[&b]) {
            Err(e) if e == ENOSYS => Ok(()),
            x => x.map(|_| ()),
        }
    }
    /// The module ABI's `fallocate` slot carries no handle: FUSE_FALLOCATE needs one, so use a writable open handle of the inode.
    #[cfg(feature = "module")]
    fn fallocate(&self, ino: Ino, mode: u32, off: u64, len: u64) -> R<()> {
        let (fh, _) = self.writer_of(ino).ok_or(EBADF)?;
        self.fallocate_fh(ino, fh, mode, off, len, &Self::cx_now())
    }
    fn fallocate_fh(&self, ino: Ino, fh: Fh, mode: u32, off: u64, len: u64, cx: &Cx) -> R<()> {
        const KEEP_SIZE: u32 = 1;
        const PUNCH_HOLE: u32 = 2;
        const ZERO_RANGE: u32 = 0x10;
        self.known(ino)?;
        // Linux fuse_file_fallocate: the modes that move data (COLLAPSE_RANGE, INSERT_RANGE) never reach the daemon.
        if mode & !(KEEP_SIZE | PUNCH_HOLE | ZERO_RANGE) != 0 || self.no_falloc.load(Relaxed) { return Err(EOPNOTSUPP); }
        let mut b = [0u8; 32];
        p64(&mut b, 0, fh.0); p64(&mut b, 8, off); p64(&mut b, 16, len); p32(&mut b, 24, mode);
        // A store through a mapping that is written back before the answer may reach the daemon after the hole, as on Linux, which
        // stops write-back only for a truncate.
        self.flush_first(ino)?;
        self.after_writes(ino, off, off.saturating_add(len))?;
        if let Err(e) = self.call(FALLOCATE, ino.0, &Self::cr(cx), &[&b]) {
            if e != ENOSYS { return Err(e); }
            self.no_falloc.store(true, Relaxed);
            return Err(EOPNOTSUPP);
        }
        // Hole punch and zero range change data under the cache; a size extension changes attributes.
        if mode & (PUNCH_HOLE | ZERO_RANGE) != 0 { self.pc_hole(ino, off, len); }
        self.sv.drop_inode(ino.0);
        Ok(())
    }
    fn write_append(&self, ino: Ino, fh: Fh, src: *const u8, len: usize, cx: &Cx) -> R<(usize, u64)> { self.append(ino, fh, src, len, cx) }
    /// FUSE_POLL with the wakeup request (FUSE_POLL_SCHEDULE_NOTIFY): the daemon sends FUSE_NOTIFY_POLL(kh) when readiness changes.
    fn poll(&self, ino: Ino, fh: Fh, ev: u32) -> R<u32> {
        let dflt = ev & (POLLIN | POLLOUT);
        if self.no_poll.load(Relaxed) { return Ok(dflt); }
        self.known(ino)?;
        let mut b = [0u8; 24];
        p64(&mut b, 0, fh.0); p64(&mut b, 8, fh.0); p32(&mut b, 16, 1); p32(&mut b, 20, ev);
        match self.call(POLL, ino.0, &Self::cr(&Self::cx_now()), &[&b]) {
            Ok(r) if r.len() >= 4 => Ok(u32_at(&r, 0)),
            Ok(_) => Err(EIO),
            Err(e) if e == ENOSYS => { self.no_poll.store(true, Relaxed); Ok(dflt) }
            Err(e) => Err(e),
        }
    }
    fn poll_seq(&self) -> u64 { self.poll_gen.load(Relaxed) }
    /// Restricted ioctl: the in/out sizes come from the command's size field and direction bits.
    fn ioctl(&self, ino: Ino, fh: Fh, cmd: u32, arg: &mut IoctlArg) -> R<i64> {
        if self.no_ioctl.load(Relaxed) { return Err(ENOTTY); }
        self.known(ino)?;
        let (dir, size) = (cmd >> 30, ((cmd >> 16) & 0x3fff) as usize);
        let in_sz = if dir & 1 != 0 { size } else { 0 };
        let out_sz = if dir & 2 != 0 { size } else { 0 };
        let mut b = alloc::vec![0u8; 32 + in_sz];
        p64(&mut b, 0, fh.0);
        p32(&mut b, 8, if self.is_dir(ino) { 16 } else { 0 });
        p32(&mut b, 12, cmd); p64(&mut b, 16, arg.user); p32(&mut b, 24, in_sz as u32); p32(&mut b, 28, out_sz as u32);
        if in_sz > 0 && unsafe { kenv::copy_raw(b.as_mut_ptr().add(32), arg.user as *const u8, in_sz) } != 0 { return Err(EFAULT); }
        let cr = Cr { uid: kenv::cred_of(arg.pid).euid, gid: kenv::cred_of(arg.pid).egid, pid: arg.pid };
        match self.call(IOCTL, ino.0, &cr, &[&b]) {
            Ok(r) => {
                if r.len() < 16 { return Err(EIO); }
                // FUSE_IOCTL_RETRY (the daemon wants other memory of the caller) is for unrestricted ioctls, which only a
                // character device in user space (CUSE) has; on a file it is an error (Linux `fuse_do_ioctl`).
                if u32_at(&r, 4) & 4 != 0 { return Err(EIO); }
                let res = u32_at(&r, 0) as i32;
                let out = &r[16..];
                let n = out.len().min(out_sz);
                if n > 0 && unsafe { kenv::copy_raw(arg.user as *mut u8, out.as_ptr(), n) } != 0 { return Err(EFAULT); }
                Ok(res as i64)
            }
            Err(e) if e == ENOSYS => { self.no_ioctl.store(true, Relaxed); Err(ENOTTY) }
            Err(e) => Err(e),
        }
    }
    fn copy_file_range(&self, s: Ino, sfh: Fh, so: u64, d: Ino, dfh: Fh, doff: u64, len: u64, cx: &Cx) -> R<u64> {
        if self.no_copy.load(Relaxed) { return Err(EOPNOTSUPP); }
        self.known(s)?; self.known(d)?;
        self.flush_first(s)?;
        self.flush_first(d)?;
        let len = len.min(u32::MAX as u64 & !0xfff);
        for (i, o) in [(s, so), (d, doff)] { self.after_writes(i, o, o.saturating_add(len))?; }
        let mut b = [0u8; 56];
        p64(&mut b, 0, sfh.0); p64(&mut b, 8, so); p64(&mut b, 16, d.0); p64(&mut b, 24, dfh.0); p64(&mut b, 32, doff); p64(&mut b, 40, len);
        match self.call2(COPY_FILE_RANGE, s.0, d, &Self::cr(cx), &[&b]) {
            Ok(r) if r.len() >= 4 => {
                let n = u32_at(&r, 0) as u64;
                if n > len { return Err(EIO); }
                self.pc_invalidate(d, doff, n);
                self.sv.drop_inode(d.0);
                Ok(n)
            }
            Ok(_) => Err(EIO),
            Err(e) if e == ENOSYS => { self.no_copy.store(true, Relaxed); Err(EOPNOTSUPP) }
            Err(e) => Err(e),
        }
    }
    fn seek_data_hole(&self, ino: Ino, fh: Fh, off: u64, whence: u32, size: u64, cx: &Cx) -> R<u64> { self.lseek_dh(ino, fh, off, whence, size, cx) }
    fn read_file(&self, ino: Ino, fh: Fh, off: u64, dst: *mut u8, len: usize, cx: &Cx) -> R<usize> {
        self.known(ino)?;
        let len = len.min(1 << 20);
        if let Some(r) = self.cached_read(ino, fh, off, dst, len, cx) { return r; }
        self.read_direct(ino, fh, off, dst, len, cx, false)
    }
    fn read_fault(&self, ino: Ino, fh: Fh, off: u64, dst: *mut u8, len: usize, cx: &Cx) -> R<usize> {
        self.known(ino)?;
        if let Some(r) = self.cached_read_x(ino, fh, off, dst, len.min(1 << 20), cx, true) { return r; }
        self.read_direct(ino, fh, off, dst, len, cx, true)
    }
    fn write_file(&self, ino: Ino, fh: Fh, off: u64, src: *const u8, len: usize, cx: &Cx) -> R<usize> { self.write_file_x(ino, fh, off, src, len, cx, false) }
    /// O_DIRECT (Linux `fuse_direct_IO`): what is dirty goes to the daemon first, then the read comes from it, neither using nor filling the page cache.
    fn read_file_odirect(&self, ino: Ino, fh: Fh, off: u64, dst: *mut u8, len: usize, cx: &Cx) -> R<usize> {
        self.known(ino)?;
        self.flush_inode(ino, None)?;
        self.read_direct(ino, fh, off, dst, len.min(1 << 20), cx, false)
    }
    fn write_file_odirect(&self, ino: Ino, fh: Fh, off: u64, src: *const u8, len: usize, cx: &Cx) -> R<usize> { self.write_file_x(ino, fh, off, src, len, cx, true) }
}

impl FuseFs {
    /// `write_file`; `direct` (O_DIRECT): the write goes to the daemon past the page cache, which drops the range.
    fn write_file_x(&self, ino: Ino, fh: Fh, off: u64, src: *const u8, len: usize, cx: &Cx, direct: bool) -> R<usize> {
        self.known(ino)?;
        // Extending writers serialise like i_rwsem (size read + write are one step), with each other and with a truncate;
        // so does every writer of a writeback-cache file, whose size the kernel keeps.
        let mut size = self.cur_size(ino)?;
        let _g = if self.wb_on() || off.saturating_add(len as u64) > size {
            let g = self.gate(ino)?;
            size = self.cur_size(ino)?;
            Some(g)
        } else { None };
        self.write_at(ino, fh, off, src, len, cx, size, direct)
    }
}

impl FuseFs {
    /// A read past the page cache; `fault`: for a page fault.
    fn read_direct(&self, ino: Ino, fh: Fh, mut off: u64, dst: *mut u8, len: usize, cx: &Cx, fault: bool) -> R<usize> {
        let len = len.min(1 << 20);
        // A DIRECT_IO read of a file that may be shared-mapped sees the mapping's stores (Linux:
        // filemap_write_and_wait_range before a direct read).
        if self.init().flags2 & px::F2_DIRECT_IO_ALLOW_MMAP != 0 && self.hd_of(ino, fh).map_or(false, |h| h.oflags & 1 != 0) {
            self.flush_inode(ino, None)?;
        }
        let cr = Self::cr(cx);
        let mut done = 0usize;
        while done < len {
            let n = (len - done).min(self.max_io());
            let r = match self.rd(ino, fh, off, n, &cr, fault) { Ok(r) => r, Err(e) => { if done > 0 { break; } return Err(e); } };
            if !r.is_empty() && unsafe { kenv::copy_raw(dst.add(done), r.as_ptr(), r.len()) } != 0 {
                return if done > 0 { Ok(done) } else { Err(EFAULT) };
            }
            done += r.len(); off += r.len() as u64;
            if r.len() < n { break; }
        }
        Ok(done)
    }
    fn setattr_x(&self, ino: Ino, fh: Option<Fh>, sa: &SetAttr, cx: &Cx) -> R<Attr> {
        let _stay = kenv::MustFinish::new();
        self.known(ino)?;
        // A size change and the cache's truncate are one step for every writer that can extend the file (Linux: i_rwsem).
        // Without that a write that began before the truncate gave the file its old size back, and the truncate's walk
        // could drop a page that a mapping had dirtied after the file grew again.
        let _g = if sa.mask & sa::SIZE != 0 { Some(self.gate(ino)?) } else { None };
        self.flush_first(ino)?;
        // (Linux: `fuse_set_nowrite`)
        let _w = if sa.mask & sa::SIZE != 0 { Some(self.no_writes(ino)?) } else { None };
        let mut b = [0u8; 88];
        let mut v = 0u32;
        if let Some(h) = fh { v |= 64; p64(&mut b, 8, h.0); }
        let m = sa.mask;
        if m & sa::MODE != 0 { v |= 1; p32(&mut b, 68, sa.mode & 0o7777); }
        if m & sa::UID != 0 { v |= 2; p32(&mut b, 76, sa.uid); }
        if m & sa::GID != 0 { v |= 4; p32(&mut b, 80, sa.gid); }
        if m & sa::SIZE != 0 { v |= 8; p64(&mut b, 16, sa.size); }
        let split = |t: i64| (t.div_euclid(1_000_000_000) as u64, t.rem_euclid(1_000_000_000) as u32);
        if m & sa::ATIME != 0 { v |= 16; let (s, n) = split(sa.atime_ns); p64(&mut b, 32, s); p32(&mut b, 56, n); }
        if m & sa::MTIME != 0 { v |= 32; let (s, n) = split(sa.mtime_ns); p64(&mut b, 40, s); p32(&mut b, 60, n); }
        if m & sa::CTIME != 0 { v |= 1 << 10; let (s, n) = split(sa.ctime_ns); p64(&mut b, 48, s); p32(&mut b, 64, n); }
        if m & sa::ATIME_NOW != 0 { v |= 128; }
        if m & sa::MTIME_NOW != 0 { v |= 256; }
        p32(&mut b, 0, v);
        let r = self.call(SETATTR, ino.0, &Self::cr(cx), &[&b])?;
        let out = self.attr_out(ino, &r).map(|x| x.0)?;
        if m & sa::SIZE != 0 { self.pc_truncated(ino, out.size); }
        Ok(out)
    }
    /// Write at `off` of a file `size` bytes long: through the page cache when the handle allows it,
    /// else straight to the daemon (DIRECT_IO; the cached range is dropped).
    fn write_at(&self, ino: Ino, fh: Fh, mut off: u64, src: *const u8, len: usize, cx: &Cx, size: u64, direct: bool) -> R<usize> {
        if !direct { if let Some(r) = self.cached_write(ino, fh, off, src, len, cx, size) { return r; } }
        self.flush_first(ino)?;
        let cr = Self::cr(cx);
        let start = off;
        let mut done = 0usize;
        while done < len {
            let n = (len - done).min(self.max_io());
            let Some(mut data) = crate::try_zeroed(n) else { if done > 0 { break; } return Err(ENOMEM); };
            if unsafe { kenv::copy_raw(data.as_mut_ptr(), src.add(done), n) } != 0 {
                if done > 0 { break; }
                return Err(EFAULT);
            }
            let w = match self.wr(ino, fh, off, &data, &cr) { Ok(w) => w, Err(e) => { if done > 0 { break; } return Err(e); } };
            done += w; off += w as u64;
            if w < n { break; }
        }
        if done > 0 {
            if let Some(key) = self.pc_sb().and_then(|sb| fscore::fast::key_of(sb, ino.0)) {
                kenv::KSTORE.invalidate_clean_range(key, start / 4096, (start + done as u64 - 1) / 4096);
            }
            self.pc.selfw.lock().insert(ino.0);
        }
        Ok(done)
    }
}

impl AddressSpaceOps for FuseFs {
    fn invalidate(&self, ino: Ino, off: u64, len: u64) { self.pc_invalidate(ino, off, len); }
}
