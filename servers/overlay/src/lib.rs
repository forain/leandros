//! overlayfs on the fscore traits (lane ovl1; design-overlay.md, fscommon.md row 20).
//!
//! Read side of a merged tree over stacked [`Layer`]s: lookup with whiteouts (chr 0:0) and opaque directories,
//! merged readdir (dedupe, whiteouts hidden, `d_type` of the top copy, stable cookies), attributes from the top copy,
//! reads delegated to the layer that holds the data, `trusted/user.overlay.*` hidden. With a workdir (`new_rw`) the
//! overlay is writable (lane ovl2, `write.rs`): copy-up through the workdir, whiteouts, opaque dirs, the namespace
//! operations. Without one every mutation is EROFS. Layer operations run with the mounter's credentials.
#![cfg_attr(not(test), no_std)]
extern crate alloc;

mod lock;
pub mod opts;
mod snap;
mod write;

use alloc::collections::{BTreeMap, BTreeSet};
use alloc::sync::Arc;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use alloc::vec::Vec;
use spin::Mutex;

/// Kinds for the lock checker: every node and mount has these locks, and each would be a kind of its own.
pub(crate) mod key {
    use spin::held::LockKey;
    pub static STACK: LockKey = LockKey("overlay node stack");
    pub static PARENT: LockKey = LockKey("overlay node parent");
    pub static KEPT: LockKey = LockKey("overlay node kept handle");
    pub static INVAL: LockKey = LockKey("overlay invalidate hook");
    pub static INVAL_SB: LockKey = LockKey("overlay layer invalidate hook");
    pub static ST: LockKey = LockKey("overlay mount state");
}

use fscore::stack::Layer;
use fscore::*;

pub use lock::Waits;
use write::Need;
pub use write::{check_remote_upper, unmark_volatile};
pub use opts::{parse as parse_opts, OvlOpts};

/// `OVERLAYFS_SUPER_MAGIC`.
pub const OVL_MAGIC: u32 = 0x794c_7630;

/// Node numbers of this form are given out by the overlay ([`OvlFs::lookup`] of a lower file with more than one name) and are not
/// what `stat` shows.
const OWN: u64 = INO_ALIAS | 1 << 55;

/// The file of a layer that holds the data of a node.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct Data {
    pub(crate) li: u16,
    pub(crate) ino: Ino,
    /// The object's generation when it was looked up (see `Node::gen`).
    pub(crate) gen: u32,
}
impl Data {
    /// `a` was just read from this file: ESTALE when a lower layer has another object there by now (see `OvlFs::same`).
    pub(crate) fn check(&self, a: &Attr) -> R<()> { if self.li == 0 || a.gen == self.gen { Ok(()) } else { Err(ESTALE) } }
}

/// Where a node's object is in the layers.
pub(crate) struct Stack {
    /// Layers the directory/file exists in and is merged over, top first, never empty: (layer index, real ino).
    pub(crate) copies: Vec<(u16, Ino)>,
    /// The top copy of this regular file is metadata only (`overlay.metacopy`): the file below that holds the data.
    pub(crate) data: Option<Data>,
}

pub(crate) struct Node {
    /// Copy-up rewrites it (the overlay inode number stays).
    pub(crate) stack: Mutex<Stack>,
    /// Generation of the object of a lower layer that this node was made for. Its inode number may belong to another object by now, if the
    /// layer was changed directly (`same`).
    pub(crate) gen: u32,
    /// `st_ino` when it is not the node's number, else 0.
    pub(crate) shown: AtomicU64,
    /// (parent overlay ino, name). A file of a lower layer has just this one: its other hard links are nodes of their own.
    pub(crate) parent: Mutex<(u64, Vec<u8>)>,
    /// The name `parent` was removed: a copy-up (an open descriptor changes the file) has no place to publish the copy at.
    /// Changed with `parent` locked.
    pub(crate) gone: AtomicBool,
    /// Of a directory: odd while its names change in the layers, and another number after it. What a lookup found counts
    /// only when this was even and did not move meanwhile.
    pub(crate) changes: AtomicU32,
    /// Of a directory, held while its names change (Linux: the inode's rwsem). See `lock.rs`.
    pub(crate) dirl: AtomicBool,
    /// Held while the object is copied up or loses its name (Linux: `ovl_inode_lock`), and while a change is made to its upper object.
    pub(crate) cpl: AtomicBool,
    /// Its copy was made when it had no name left, and is in the workdir.
    pub(crate) nameless: AtomicBool,
    /// Open files of it that are of a lower layer, and opens under way.
    pub(crate) below: AtomicU32,
    /// Its upper object, held open for those of `below` since its name is gone: (upper ino, handle).
    pub(crate) kept: Mutex<Option<(Ino, Fh)>>,
    /// Open files of it in any layer, and opens under way.
    pub(crate) opens: AtomicU32,
    /// The name in the workdir that its upper object has as long as it is open, when it has lost its last one here or never had one.
    /// Not counted as a link.
    pub(crate) scrap: Mutex<Option<Vec<u8>>>,
    /// `St::clock` when it was last asked for.
    used: AtomicU64,
    /// A regular file or a directory: an open one is in `St::files`.
    plain: bool,
    /// Mapped by its number here: the mapping needs that also when the file is closed.
    mapped: AtomicBool,
}
impl Node {
    fn new(stack: Vec<(u16, Ino)>, data: Option<Data>, gen: u32, shown: u64, parent: (u64, Vec<u8>), kind: u32) -> Arc<Node> {
        Arc::new(Node { used: AtomicU64::new(0), plain: kind == S_IFREG || kind == S_IFDIR, mapped: AtomicBool::new(false),
             stack: Mutex::new(Stack { copies: stack, data }), gen, shown: AtomicU64::new(shown), parent: Mutex::new(parent), gone: AtomicBool::new(false), changes: AtomicU32::new(0),
            dirl: AtomicBool::new(false), cpl: AtomicBool::new(false), nameless: AtomicBool::new(false), below: AtomicU32::new(0), kept: Mutex::new(None),
            opens: AtomicU32::new(0), scrap: Mutex::new(None) })
    }
    fn is_root(&self) -> bool { self.parent.lock_keyed(&key::PARENT).1.is_empty() }
    fn shows(&self, ino: u64) -> u64 { match self.shown.load(Ordering::Relaxed) { 0 => ino, s => s } }
}

/// `OFile::li` of an open directory, which has no handle in a layer.
const DIR: u16 = u16::MAX;
/// `node`: an open file's node is not forgotten (`OvlFs::trim`). `below`: a file of a lower layer (`Node::below` counts it).
struct OFile { li: u16, rino: Ino, fh: Fh, /** `late_sample` of the layer */ late: u32, node: Arc<Node>, below: bool,
    /// Reads of others that go through this handle now ([`Lent`]). `gone`: closed meanwhile, the last of them ends it.
    lent: u32, gone: bool }

/// The handle of an open file, for a read that knows only the file. Until it is dropped the handle is not released.
struct Lent<'a> { o: &'a OvlFs, id: u64, fh: Fh }
impl Drop for Lent<'_> {
    fn drop(&mut self) {
        let last = {
            let mut st = self.o.st.lock_keyed(&key::ST);
            let end = match st.files.get_mut(&self.id) { Some(f) => { f.lent -= 1; f.gone && f.lent == 0 } None => false };
            if end { st.files.remove(&self.id) } else { None }
        };
        if let Some(f) = last { self.o.end_file(f); }
        self.o.waits.critical(false);
    }
}

#[derive(Default)]
pub(crate) struct St {
    pub(crate) nodes: BTreeMap<u64, Arc<Node>>,
    snaps: snap::Snaps,
    files: BTreeMap<u64, OFile>,
    /// (layer, inode of it, number in `files`) of those a read of another open file may go through.
    readers: BTreeSet<(u16, u64, u64)>,
    next_fh: u64,
    /// Numbers of the form `OWN` given out so far.
    own: u64,
    clock: u64,
    /// So many nodes are the next reason to `trim`; 0: the limit.
    trim_at: usize,
    /// (dir, name) -> overlay ino of the node already handed out (keeps the inode number across copy-up).
    pub(crate) dents: BTreeMap<(u64, Vec<u8>), u64>,
}

/// The limit for the nodes of one overlay (`set_max_nodes`).
const MAX_NODES: usize = 1 << 16;

pub struct OvlFs {
    max_nodes: AtomicUsize,
    /// Tells the generic layer that nodes were forgotten, whose numbers its caches may hold.
    forgot: Mutex<Option<Arc<dyn Fn() + Send + Sync>>>,
    /// Module build: the same with the kernel's superblock handle, armed by `bind_kernel_serve`.
    forgot_sb: Mutex<Option<Arc<dyn Fn(usize) + Send + Sync>>>,
    /// Top first: the upper layer (if any), then the lowers.
    pub(crate) layers: Vec<Layer>,
    pub(crate) has_upper: bool,
    /// Writable: an upper layer and a workdir.
    pub(crate) rw: bool,
    /// The `work` directory inside the workdir (same fs as the upper layer).
    pub(crate) workd: Ino,
    pub(crate) userxattr: bool,
    /// `redirect_dir=on`: renaming a merged/lower directory records `overlay.redirect` instead of failing with EXDEV.
    pub(crate) redirect_on: AtomicBool,
    /// Follow `overlay.redirect` (of any layer but the lowest) in a lookup; otherwise a directory that has one is EPERM.
    pub(crate) redirect_follow: AtomicBool,
    /// `metacopy=on`.
    pub(crate) metacopy: AtomicBool,
    /// `volatile`: nothing is synced, the upper layer is worthless after a crash.
    pub(crate) volatile_: AtomicBool,
    /// See `set_layer_read`.
    layer_read: AtomicBool,
    samefs: bool,
    /// The mounter's credentials: every layer access runs as them.
    pub(crate) cx: Cx,
    pub(crate) st: Mutex<St>,
    /// Who waits for the locks in the nodes and for `ren`. The spin locks here and in the nodes are for the tables only: a
    /// layer call may sleep, so none of them is held across one.
    pub(crate) waits: lock::Waiting,
    /// Held by a rename from one directory to another: the tree of directories stands still.
    pub(crate) ren: AtomicBool,
    /// Drops the cached pages `(ino, off, len)` of the overlay's own page cache (installed by the kernel glue).
    pub(crate) inval: Mutex<Option<Arc<dyn Fn(u64, u64, u64) + Send + Sync>>>,
    /// Module build: `(sb, ino, off, len)` page-cache invalidation through the kernel superblock handle, armed by `bind_kernel_serve`.
    pub(crate) inval_sb: Mutex<Option<Arc<dyn Fn(usize, u64, u64, u64) + Send + Sync>>>,
}

impl OvlFs {
    /// `layers`: top first. `has_upper`: `layers[0]` is the upper layer (writes are EROFS until ovl2).
    pub fn new(layers: Vec<Layer>, has_upper: bool, userxattr: bool, mounter: Cx) -> R<Arc<OvlFs>> {
        Self::build(layers, has_upper, userxattr, mounter, None)
    }

    /// The kernel glue's page-cache invalidation hook: pages of an overlay file written (or truncated) through the
    /// overlay are dropped from the overlay's page cache.
    /// Mount options `redirect_dir=on|follow|off|nofollow` (default: follow, do not create).
    pub fn set_redirect(&self, on: bool, follow: bool) {
        // With `userxattr` everybody who owns an upper directory can write a redirect: none is followed or made (Linux).
        self.redirect_on.store(on && self.rw && !self.userxattr, Ordering::Relaxed);
        self.redirect_follow.store(follow && !self.userxattr, Ordering::Relaxed);
    }

    /// Mount option `metacopy=on` (`trusted.` xattrs only, the caller has refused it with `userxattr`).
    pub fn set_metacopy(&self, on: bool) { self.metacopy.store(on && !self.userxattr, Ordering::Relaxed); }

    /// Reads take the pages that the layer's file has in the page cache, as mappings do, instead of a copy cached for the overlay. To be
    /// called before the overlay is served, and without effect when a layer is read by path or by open file (`VfsFs`, FUSE).
    pub fn set_layer_read(&self, on: bool) {
        self.layer_read.store(on && self.layers.iter().all(|l| l.read.is_some() && !l.by_path), Ordering::Relaxed);
    }

    /// Mount option `volatile`: fsync and syncfs do nothing from now on. `work/incompat/volatile/dirty` is left in the
    /// workdir, which refuses every later mount until somebody has thrown the upper layer or that mark away (Linux). To be
    /// called when nothing can refuse the mount any more; an error here leaves no mark.
    pub fn set_volatile(&self) -> R<()> {
        if !self.rw { return Ok(()); }
        self.mark_volatile().inspect_err(|_| self.rm_rf(self.workd, b"incompat"))?;
        self.volatile_.store(true, Ordering::Relaxed);
        Ok(())
    }

    fn mark_volatile(&self) -> R<()> {
        let fs = &self.layers[0].fs;
        let mut d = self.workd;
        for (name, node) in [(&b"incompat"[..], NewNode::Dir), (&b"volatile"[..], NewNode::Dir), (&b"dirty"[..], NewNode::Reg)] {
            let mode = if matches!(node, NewNode::Dir) { 0o700 } else { 0o600 };
            let e = fs.create(d, name, node, mode, &self.cx)?;
            self.ne(d, name); self.nt(d); self.nt(e.ino);
            d = e.ino;
        }
        Ok(())
    }

    pub(crate) fn is_volatile(&self) -> bool { self.volatile_.load(Ordering::Relaxed) }

    pub fn set_inval(&self, f: Arc<dyn Fn(u64, u64, u64) + Send + Sync>) { *self.inval.lock_keyed(&key::INVAL) = Some(f); }

    /// Module glue: the invalidation routed through the kernel's superblock handle; `bind_kernel_serve(sb)` turns it into `set_inval`.
    pub fn set_inval_sb(&self, f: Arc<dyn Fn(usize, u64, u64, u64) + Send + Sync>) { *self.inval_sb.lock_keyed(&key::INVAL_SB) = Some(f); }

    /// The kernel's sleep and wake-up for the write side's locks; without it (host tests) a thread that must wait spins.
    pub fn set_waits(&self, w: Arc<dyn Waits>) { self.waits.set(w); }

    /// `f` makes every name and attribute cached above the overlay be asked for again. It is called when nodes were forgotten.
    pub fn set_forgot(&self, f: Arc<dyn Fn() + Send + Sync>) { *self.forgot.lock_keyed(&key::INVAL) = Some(f); }
    /// Module glue, as `set_inval_sb`.
    pub fn set_forgot_sb(&self, f: Arc<dyn Fn(usize) + Send + Sync>) { *self.forgot_sb.lock_keyed(&key::INVAL_SB) = Some(f); }
    /// Another limit for the nodes than `MAX_NODES`.
    pub fn set_max_nodes(&self, n: usize) { self.max_nodes.store(n, Ordering::Relaxed); self.st.lock_keyed(&key::ST).trim_at = 0; }
    /// Nodes known now.
    pub fn nodes(&self) -> usize { self.st.lock_keyed(&key::ST).nodes.len() }

    pub(crate) fn do_inval(&self, ino: u64, off: u64, len: u64) {
        let f = self.inval.lock_keyed(&key::INVAL).clone();
        if let Some(f) = f { f(ino, off, len); }
    }

    /// A writable overlay: `layers[0]` is the upper layer, `work` the workdir (same file system as the upper layer).
    /// Stale entries of `work/work` (an interrupted copy-up) are removed.
    pub fn new_rw(layers: Vec<Layer>, userxattr: bool, mounter: Cx, work: Layer) -> R<Arc<OvlFs>> {
        Self::build(layers, true, userxattr, mounter, Some(work))
    }

    /// The mount as asked for. A read-only one with an upper layer is made able to write as well (the mount refuses the changes,
    /// and a remount can end that), unless its work directory cannot be prepared: then it stays read-only for good.
    pub fn new_for(layers: Vec<Layer>, has_upper: bool, userxattr: bool, mounter: Cx, work: Option<Layer>, ro: bool) -> R<Arc<OvlFs>> {
        let Some(w) = work else { return Self::new(layers, has_upper, userxattr, mounter) };
        if !ro { return Self::new_rw(layers, userxattr, mounter, w); }
        match Self::new_rw(layers.clone(), userxattr, mounter, w) {
            Ok(fs) => Ok(fs),
            Err(_) => Self::new(layers, has_upper, userxattr, mounter),
        }
    }

    fn build(layers: Vec<Layer>, has_upper: bool, userxattr: bool, mounter: Cx, work: Option<Layer>) -> R<Arc<OvlFs>> {
        if layers.is_empty() { return Err(EINVAL); }
        let samefs = layers.iter().all(|l| Arc::ptr_eq(&l.fs, &layers[0].fs));
        let mut workd = Ino(0);
        let rw = work.is_some() && has_upper;
        if let Some(w) = &work {
            if !Arc::ptr_eq(&w.fs, &layers[0].fs) { return Err(EINVAL); }
            workd = match w.fs.lookup(w.root, b"work", &mounter) {
                Ok(e) => e.ino,
                Err(e) if e == ENOENT => w.fs.create(w.root, b"work", NewNode::Dir, 0o700, &mounter)?.ino,
                Err(e) => return Err(e),
            };
        }
        let fs = Arc::new(OvlFs { max_nodes: AtomicUsize::new(MAX_NODES), forgot: Mutex::new(None), forgot_sb: Mutex::new(None), layers, has_upper, rw, workd, userxattr, redirect_on: AtomicBool::new(false), redirect_follow: AtomicBool::new(!userxattr), metacopy: AtomicBool::new(false), volatile_: AtomicBool::new(false), layer_read: AtomicBool::new(false), samefs, cx: mounter, st: Mutex::new(St::default()),
            waits: Default::default(), ren: AtomicBool::new(false), inval: Mutex::new(None), inval_sb: Mutex::new(None) });
        if let (true, Some(w)) = (rw, &work) {
            // `work` was made behind the upper fs's dentry cache, which may hold a negative `(workdir, work)`: one left by
            // an earlier directory with the same (recycled) inode number, or by a lookup before this mount.
            fs.ne(w.root, b"work"); fs.nt(w.root);
            if fs.work_incompat()? { return Err(EINVAL); }
            fs.own_work()?;
            fs.clean_work();
        }
        let top = fs.layers[0].root;
        let rino = fs.tag(0, top);
        let stack: Vec<(u16, Ino)> = fs.layers.iter().enumerate().map(|(i, l)| (i as u16, l.root)).collect();
        fs.st.lock_keyed(&key::ST).nodes.insert(rino, Node::new(stack, None, 0, 0, (rino, Vec::new()), S_IFDIR));
        Ok(fs)
    }

    /// The overlay inode number of real inode `real` of layer `li` (stable, equal in stat and readdir).
    pub(crate) fn tag(&self, li: u16, real: Ino) -> u64 { if self.samefs { real.0 } else { real.0 | ((li as u64 + 1) << 56) } }

    pub(crate) fn node(&self, ino: u64) -> R<Arc<Node>> {
        let mut st = self.st.lock_keyed(&key::ST);
        st.clock += 1;
        let n = st.nodes.get(&ino).ok_or(ESTALE)?;
        n.used.store(st.clock, Ordering::Relaxed);
        Ok(n.clone())
    }

    /// Over the limit: forget the nodes not used for longest. A node stays while anybody has it (its `Arc` is only ever taken out of the
    /// table under `st`, and an open file has one), while it is mapped, and while a node below it stays. One that would come back with
    /// another number (copied up, a hard link of a lower file) or that may be open unnoticed (`Node::plain`) goes only when there are
    /// twice as many as the limit. The caller holds no lock.
    fn trim(&self) {
        let max = self.max_nodes.load(Ordering::Relaxed);
        let (n, names) = {
            let st = self.st.lock_keyed(&key::ST);
            if st.nodes.len() <= st.trim_at.max(max) { return; }
            (st.nodes.len(), st.dents.len())
        };
        let (mut above, mut may, mut ids, mut old) = (Vec::new(), Vec::new(), Vec::new(), Vec::new());
        // Without memory the next lookup tries again; so it does when there are many more by now.
        if above.try_reserve_exact(n + names + 512).is_err() || may.try_reserve_exact(n + 256).is_err() || ids.try_reserve_exact(n + 256).is_err()
            || old.try_reserve_exact(n + 256).is_err() { return; }
        {
            let mut st = self.st.lock_keyed(&key::ST);
            let st = &mut *st;
            let have = st.nodes.len();
            if have <= st.trim_at.max(max) || have > n + 256 || st.dents.len() > names + 256 { return; }
            above.extend(st.nodes.values().map(|n| n.parent.lock_keyed(&key::PARENT).0));
            above.extend(st.dents.iter().filter(|(_, i)| st.nodes.contains_key(i)).map(|(k, _)| k.0));
            above.sort_unstable();
            for (&i, n) in &st.nodes {
                if Arc::strong_count(n) > 1 || n.mapped.load(Ordering::Relaxed) || above.binary_search(&i).is_ok() { continue; }
                // Just looked up: whoever did so is about to use it.
                let used = n.used.load(Ordering::Relaxed);
                if st.clock - used < max as u64 / 4 { continue; }
                let (li, r) = self.top(n);
                let hard = !n.plain || n.shown.load(Ordering::Relaxed) != 0 || self.tag(li as u16, r) != i;
                may.push((hard, used, i));
            }
            may.sort_unstable();
            let easy = may.partition_point(|m| !m.0);
            let first = easy.min(have - max / 4 * 3);
            let left = have - first;
            let then = if left > 2 * max { (left - max).min(may.len() - easy) } else { 0 };
            ids.extend(may[..first].iter().chain(&may[easy..easy + then]).map(|m| m.2));
            ids.sort_unstable();
            st.trim_at = (have - ids.len() + max / 4).max(max);
            if ids.is_empty() { return; }
            for i in &ids {
                old.extend(st.nodes.remove(i).map(|n| (n, st.snaps.remove(*i))));
            }
            st.dents.retain(|k, v| ids.binary_search(v).is_err() && ids.binary_search(&k.0).is_err());
        }
        drop(old); // without the lock
        // The number may come back for a file that was put in the place of this one, and nobody could tell then.
        for i in &ids { self.do_inval(*i, 0, 1 << 50); }
        let f = self.forgot.lock_keyed(&key::INVAL).clone();
        if let Some(f) = f { f(); }
    }

    /// `f`, which uses node `ino`, and once more when a layer does not know an object of it any more. A file system whose table of
    /// files is full (FUSE, NFS) forgets those not used for long, and nothing tells it that the overlay still has their numbers.
    /// `f` changes nothing before it has asked the lower layers.
    pub(crate) fn again<T>(&self, ino: u64, mut f: impl FnMut() -> R<T>) -> R<T> {
        match f() { Err(e) if e == ESTALE && self.find_way(ino) => f(), r => r }
    }
    /// Look the forgotten ones among node `ino` and the directories above it up again, topmost first. False: one is not there any
    /// more, or is another object. Takes no lock for longer than a moment: the caller may hold any that sleeps.
    fn find_way(&self, ino: u64) -> bool {
        let mut way = Vec::new();
        let mut at = ino;
        loop {
            let Ok(n) = self.node(at) else { return false };
            let (up, root) = { let p = n.parent.lock_keyed(&key::PARENT); (p.0, p.1.is_empty()) };
            if root { break; } // the directories the layers are rooted at are never forgotten
            if way.len() == 4096 || way.try_reserve(1).is_err() { return false; }
            way.push(n);
            at = up;
        }
        // (a copy-up or a rename meanwhile: look again)
        way.iter().rev().all(|n| (0..3).any(|_| self.find_again(n)))
    }
    fn find_again(&self, n: &Node) -> bool {
        let (old, data) = { let s = n.stack.lock_keyed(&key::STACK); (s.copies.clone(), s.data) };
        let lost = |li: u16, i: Ino| matches!(self.layers[li as usize].reading(|fs| fs.getattr(i)), Err(e) if e == ESTALE);
        if !old.iter().any(|c| lost(c.0, c.1)) && !data.is_some_and(|d| lost(d.li, d.ino)) { return true; }
        let (pino, name) = { let p = n.parent.lock_keyed(&key::PARENT); if n.gone.load(Ordering::SeqCst) { return false; } p.clone() };
        let Ok(dn) = self.node(pino) else { return false };
        let Ok((hit, found, li, e)) = self.lookup_layers(&dn, &name) else { return false };
        // The same object, as far as one can tell (`same`), in the same layers; only what was forgotten may have another number now.
        if (li != 0 || !self.has_upper) && e.attr.gen != n.gen { return false; }
        if old.len() != hit.len() || old.iter().zip(&hit).any(|(a, b)| a.0 != b.0 || (a.1 != b.1 && !lost(a.0, a.1))) { return false; }
        match (data, found) {
            (None, None) => {}
            (Some(a), Some(b)) if a.li == b.li && a.gen == b.gen && (a.ino == b.ino || lost(a.li, a.ino)) => {}
            _ => return false,
        }
        let mut s = n.stack.lock_keyed(&key::STACK);
        if s.copies != old || s.data != data { return false; }
        let before = core::mem::replace(&mut s.copies, hit);
        s.data = found;
        drop(s);
        drop(before); // without the lock
        true
    }

    pub(crate) fn opaque_ns(&self) -> XattrNs { if self.userxattr { XattrNs::User } else { XattrNs::Trusted } }

    /// The `overlay.opaque` value of directory `ino` of layer `li` (`y` = opaque, `x` = not opaque, but the directory may
    /// hold xattr whiteouts), if any.
    fn opaque_val(&self, li: u16, ino: Ino) -> Option<u8> {
        let mut v = Vec::new();
        if self.layers[li as usize].reading(|fs| fs.xattr_get(ino, self.opaque_ns(), b"overlay.opaque", &mut v)).is_ok() { v.first().copied() } else { None }
    }

    fn is_opaque(&self, li: u16, ino: Ino) -> bool { self.opaque_val(li, ino) == Some(b'y') }

    /// A whiteout in directory `parent` of layer `li`: a chr 0:0 node, or (as Linux) a zero-size regular file carrying
    /// `overlay.whiteout` in a directory whose `overlay.opaque` is `x`. `xwh` is the parent's `x` state (`opaque_val == x`).
    pub(crate) fn is_wh(&self, li: u16, xwh: bool, e: &Entry) -> bool {
        if is_whiteout(&e.attr) { return true; }
        if !xwh || e.attr.kind() != S_IFREG || e.attr.size != 0 { return false; }
        let mut v = Vec::new();
        self.layers[li as usize].reading(|fs| fs.xattr_get(e.ino, self.opaque_ns(), b"overlay.whiteout", &mut v)).is_ok()
    }

    /// As `is_wh` for an entry `e` of directory `dir`, whose `x` is only read for a file that may be a whiteout.
    pub(crate) fn whited(&self, li: u16, dir: Ino, e: &Entry) -> bool {
        is_whiteout(&e.attr) || e.attr.kind() == S_IFREG && e.attr.size == 0 && self.is_wh(li, self.dir_xwh(li, dir), e)
    }

    /// The `overlay.redirect` value of upper directory `ino`, if any.
    pub(crate) fn redirect_of(&self, ino: Ino) -> R<Option<Vec<u8>>> { Ok(self.marked(0, ino, b"overlay.redirect")?.filter(|v| !v.is_empty())) }

    /// Xattr `name` of `ino` in layer `li`; None when it has none. Any other error is the caller's: a file whose data is
    /// elsewhere must not pass for one that is complete.
    fn marked(&self, li: u16, ino: Ino, name: &[u8]) -> R<Option<Vec<u8>>> {
        let mut v = Vec::new();
        match self.layers[li as usize].reading(|fs| fs.xattr_get(ino, self.opaque_ns(), name, &mut v)) {
            Ok(_) => Ok(Some(v)),
            Err(e) if e == ENODATA || e == EOPNOTSUPP => Ok(None),
            // `user.` xattrs of a file the mounter may not read, nor then its data (Linux `ovl_check_metacopy_xattr`).
            Err(e) if e == EACCES && self.userxattr => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// Is regular file `ino` of layer `li` a metadata-only copy? (An empty one holds all the data there is.)
    fn is_metacopy(&self, li: u16, ino: Ino, a: &Attr) -> R<bool> {
        if a.kind() != S_IFREG || a.size == 0 { return Ok(false); }
        Ok(self.marked(li, ino, b"overlay.metacopy")?.is_some())
    }

    /// Where the data of `n` is: its top copy, or the layer below a metadata-only one.
    pub(crate) fn data_of(&self, n: &Node) -> Data {
        let s = n.stack.lock_keyed(&key::STACK);
        s.data.unwrap_or(Data { li: s.copies[0].0, ino: s.copies[0].1, gen: n.gen })
    }
    fn data_src(&self, n: &Node) -> (usize, Ino) { let d = self.data_of(n); (d.li as usize, d.ino) }

    /// Attributes of `n`: the top copy's, with the blocks of a metadata-only copy counted where the data is. `check`: ESTALE
    /// when one of the two is not the object that was looked up any more.
    fn attrs(&self, n: &Node, check: bool) -> R<Attr> {
        let ((li, r), d) = { let s = n.stack.lock_keyed(&key::STACK); (s.copies[0], s.data) };
        let mut a = self.layers[li as usize].reading(|fs| fs.getattr(r))?;
        if check { Self::same(n, li as usize, &a)?; }
        if li == 0 && n.scrap.lock_keyed(&key::KEPT).is_some() { a.nlink = a.nlink.saturating_sub(1); }
        if let Some(d) = d {
            match self.layers[d.li as usize].reading(|fs| fs.getattr(d.ino)).and_then(|b| d.check(&b).map(|_| b)) {
                Ok(b) => a.blocks = b.blocks,
                Err(e) if check => return Err(e),
                Err(_) => {}
            }
        }
        Ok(a)
    }

    pub(crate) fn dir_xwh(&self, li: u16, ino: Ino) -> bool { self.opaque_val(li, ino) == Some(b'x') }

    pub(crate) fn top(&self, n: &Node) -> (usize, Ino) { let s = n.stack.lock_keyed(&key::STACK); (s.copies[0].0 as usize, s.copies[0].1) }

    /// `a` was just read from node `n`'s top object, in layer `li`. ESTALE when that is another object of the lower layer than the one looked up:
    /// the layer was changed directly, which nobody supports, but it must not show or copy foreign data. A file system without generations
    /// (always 0) cannot tell.
    pub(crate) fn same(n: &Node, li: usize, a: &Attr) -> R<()> { if li == 0 || a.gen == n.gen || n.is_root() { Ok(()) } else { Err(ESTALE) } }

    pub(crate) fn private(ns: XattrNs, name: &[u8]) -> bool { matches!(ns, XattrNs::User | XattrNs::Trusted) && name.starts_with(b"overlay.") }
}

pub(crate) fn is_whiteout(a: &Attr) -> bool { a.kind() == S_IFCHR && a.rdev == 0 }

impl SuperOps for OvlFs {
    fn bind_kernel_serve(&self, sb: usize) {
        let f = self.inval_sb.lock_keyed(&key::INVAL_SB).clone();
        if let Some(f) = f { self.set_inval(Arc::new(move |ino, off, len| f(sb, ino, off, len))); }
        let f = self.forgot_sb.lock_keyed(&key::INVAL_SB).clone();
        if let Some(f) = f { self.set_forgot(Arc::new(move || f(sb))); }
    }
    fn info(&self) -> FsInfo {
        FsInfo { magic: OVL_MAGIC, name: "overlay", features: FsFeatures(FsFeatures::XATTR | FsFeatures::ACL | if self.rw { 0 } else { FsFeatures::RDONLY }
                | if self.layer_read.load(Ordering::Relaxed) { 0 } else { FsFeatures::PCREAD }),
            wpolicy: WritePolicy::Through, blksize: 4096, max_file: i64::MAX as u64, time_gran_ns: 1, name_max: 255 }
    }
    fn root(&self) -> Ino { Ino(self.tag(0, self.layers[0].root)) }
    fn statfs(&self) -> R<StatFs> {
        // The upper layer's numbers; read-only overlays report the lowest layer (Linux).
        let l = if self.has_upper { &self.layers[0] } else { self.layers.last().unwrap() };
        let mut s = l.reading(|fs| fs.statfs())?;
        s.magic = OVL_MAGIC;
        Ok(s)
    }
    fn sync_fs(&self, _wait: bool) -> R<()> { Ok(()) }
    fn iget(&self, ino: Ino, gen: Gen) -> R<Attr> {
        let a = self.again(ino.0, || self.attrs(&*self.node(ino.0)?, false)).map_err(|e| if e == ENOENT { ESTALE } else { e })?;
        if gen.0 != 0 && a.gen != gen.0 { return Err(ESTALE); }
        Ok(a)
    }
    fn trait_mutations(&self) -> bool { true }
    fn stat_ino(&self, ino: Ino) -> u64 { self.node(ino.0).map_or(ino.0, |n| n.shows(ino.0)) }
}

impl InodeOps for OvlFs {
    fn lookup(&self, dir: Ino, name: &[u8], _cx: &Cx) -> R<Entry> {
        let r = self.again(dir.0, || self.lookup_in(dir, name));
        if r.is_ok() { self.trim(); }
        r
    }
    fn getattr(&self, ino: Ino) -> R<Attr> { self.again(ino.0, || self.attrs(&*self.node(ino.0)?, false)) }
    fn setattr(&self, ino: Ino, sa: &SetAttr, cx: &Cx) -> R<Attr> { self.w_setattr(ino, sa, cx) }
    fn readdir(&self, dir: Ino, cookie: u64, _plus: bool, sink: &mut dyn DirSink) -> R<()> {
        let snap = {
            let cached = if cookie == 0 { None } else { self.st.lock_keyed(&key::ST).snaps.get(dir.0) };
            match cached {
                Some(s) => s,
                None => {
                    let s = Arc::new(self.build_snapshot(dir.0)?);
                    let old = self.st.lock_keyed(&key::ST).snaps.put(dir.0, s.clone());
                    drop(old); // without the lock
                    s
                }
            }
        };
        let mut at = cookie;
        for (i, name, ino, kind) in snap.from(cookie) {
            if !sink.push(name, Ino(ino), kind, i + 1, None) { return Ok(()); }
            at = i + 1;
        }
        // The call that finds nothing more. Another one still in the middle gets a new listing.
        if at == cookie && cookie != 0 { let old = self.st.lock_keyed(&key::ST).snaps.done(dir.0, &snap); drop(old); }
        Ok(())
    }
    fn readlink(&self, ino: Ino, out: &mut Vec<u8>) -> R<()> {
        self.again(ino.0, || {
            let (li, r) = self.top(&*self.node(ino.0)?);
            self.layers[li].reading(|fs| fs.readlink(r, out))
        })
    }
    fn create(&self, d: Ino, n: &[u8], nn: NewNode<'_>, m: u32, cx: &Cx) -> R<Entry> { self.w_create(d, n, nn, m, cx) }
    fn link(&self, i: Ino, d: Ino, n: &[u8], cx: &Cx) -> R<Entry> { self.w_link(i, d, n, cx) }
    fn unlink(&self, d: Ino, n: &[u8], rmdir: bool, cx: &Cx) -> R<()> { self.w_unlink(d, n, rmdir, cx) }
    fn rename(&self, od: Ino, on: &[u8], nd: Ino, nn: &[u8], f: RenameFlags, cx: &Cx) -> R<()> { self.w_rename(od, on, nd, nn, f, cx) }
    fn xattr_get(&self, ino: Ino, ns: XattrNs, name: &[u8], out: &mut Vec<u8>) -> R<usize> {
        if Self::private(ns, name) { return Err(EOPNOTSUPP); }
        self.again(ino.0, || {
            let (li, r) = self.top(&*self.node(ino.0)?);
            self.layers[li].reading(|fs| fs.xattr_get(r, ns, name, out))
        })
    }
    fn xattr_set(&self, i: Ino, ns: XattrNs, name: &[u8], v: &[u8], f: u32) -> R<()> {
        self.xattr_change(i, ns, name, Some(v), f, &SetAttr::default())
    }
    fn xattr_list(&self, ino: Ino, out: &mut Vec<u8>) -> R<()> {
        let mut raw = Vec::new();
        self.again(ino.0, || {
            let (li, r) = self.top(&*self.node(ino.0)?);
            raw.clear();
            self.layers[li].reading(|fs| fs.xattr_list(r, &mut raw))
        })?;
        for nm in raw.split(|&b| b == 0).filter(|n| !n.is_empty()) {
            if nm.starts_with(b"trusted.overlay.") || nm.starts_with(b"user.overlay.") { continue; }
            out.extend_from_slice(nm);
            out.push(0);
        }
        Ok(())
    }
    fn xattr_remove(&self, i: Ino, ns: XattrNs, name: &[u8]) -> R<()> {
        self.xattr_change(i, ns, name, None, 0, &SetAttr::default())
    }
    fn xattr_change(&self, i: Ino, ns: XattrNs, name: &[u8], v: Option<&[u8]>, f: u32, seen: &SetAttr) -> R<()> {
        if Self::private(ns, name) { return Err(EOPNOTSUPP); }
        self.w_xattr(i, |fs, up| fs.xattr_change(up, ns, name, v, f, seen))
    }
}

impl OvlFs {
    fn lookup_in(&self, dir: Ino, name: &[u8]) -> R<Entry> {
        let dn = self.node(dir.0)?;
        // The layers are asked without a lock. An answer from a time when the directory changed may show what is neither the old
        // nor the new state, so it does not count. A directory that keeps changing is asked with its lock held.
        for _ in 0..4 {
            if dn.changes.load(Ordering::SeqCst) & 1 != 0 { break; }
            if let Some(r) = self.lookup_once(&dn, dir, name) { return r; }
        }
        let _names = self.waits.lock(&dn.dirl)?;
        self.lookup_once(&dn, dir, name).unwrap_or(Err(EIO))
    }

    /// The answer to a lookup that finds node `i`.
    fn known(&self, i: u64) -> R<Entry> {
        let a = self.again(i, || self.attrs(&*self.node(i)?, true))?;
        Ok(Entry { ino: Ino(i), gen: Gen(a.gen), attr: a, entry_ttl_ns: TTL_FOREVER, attr_ttl_ns: TTL_FOREVER })
    }

    /// One attempt of `lookup`; None: `dir` changed under it.
    fn lookup_once(&self, dn: &Arc<Node>, dir: Ino, name: &[u8]) -> Option<R<Entry>> {
        let began = dn.changes.load(Ordering::SeqCst);
        if began & 1 != 0 { return None; }
        let mut dead = None;
        if self.rw {
            let key = (dir.0, name.to_vec());
            let cached = self.st.lock_keyed(&key::ST).dents.get(&key).copied();
            if let Some(i) = cached {
                match self.known(i) {
                    Ok(e) => return (dn.changes.load(Ordering::SeqCst) == began).then_some(Ok(e)),
                    Err(e) if e == ENOENT || e == ESTALE => dead = Some(i),
                    Err(e) => return (dn.changes.load(Ordering::SeqCst) == began).then_some(Err(e)),
                }
            }
        }
        let (hit, data, li, mut e) = match self.lookup_layers(dn, name) { Ok(x) => x, Err(e) => return (dn.changes.load(Ordering::SeqCst) == began).then_some(Err(e)) };
        let mut ino = self.tag(li, e.ino);
        let single = !self.rw || li == 0 || e.attr.kind() == S_IFDIR;
        // Without the index a copy-up breaks a hard link (Linux): the name in use gets the copy, the others keep the lower
        // file. So every name of a lower file is a node of its own. They show one inode number until then.
        let mut shown = 0;
        if e.ino.0 >= INO_ALIAS || (!single && e.attr.nlink > 1) { shown = self.tag(li, Ino(self.layers[li as usize].fs.stat_ino(e.ino))); }
        let new = Node::new(hit, data, e.attr.gen, shown, (dir.0, name.to_vec()), e.attr.kind());
        let key = (dir.0, name.to_vec());
        let known = {
            let mut st = self.st.lock_keyed(&key::ST);
            // Under `st`, as `changed`: a change that begins after this test removes the name entered here.
            if dn.changes.load(Ordering::SeqCst) != began { return None; }
            // Another lookup of this name may have been faster, and the file copied up and written since: its node stays, and
            // what we found in the layers may be old.
            let known = st.dents.get(&key).copied().filter(|i| Some(*i) != dead && st.nodes.contains_key(i));
            if known.is_some() {}
            else if ino >= INO_ALIAS || (!single && (e.attr.nlink > 1 || st.nodes.contains_key(&ino))) {
                if shown == 0 { new.shown.store(ino, Ordering::Relaxed); }
                st.own += 1;
                ino = OWN | st.own;
            }
            if known.is_none() {
                // The number of an object removed directly from the lower layer came back, or a metadata-only copy found other data below:
                // nothing known about the old one counts. (An upper file that has lost its `data` was completed since we looked.)
                let reused = st.nodes.get(&ino).is_some_and(|o| {
                    let (o_li, o_data) = { let s = o.stack.lock_keyed(&key::STACK); (s.copies[0].0, s.data) };
                    (o_li != 0 && o.gen != new.gen) || (o_data != data && (o_li != 0 || (o_data.is_some() && data.is_some())))
                });
                let old = if reused {
                    st.dents.retain(|k, v| k.0 != ino && *v != ino);
                    (st.nodes.remove(&ino), st.snaps.remove(ino))
                } else { (None, None) };
                if self.rw || ino >= INO_ALIAS { st.dents.insert(key, ino); }
                st.clock += 1;
                new.used.store(st.clock, Ordering::Relaxed);
                st.nodes.entry(ino).or_insert(new);
                drop(st);
                drop(old);
                if reused { self.do_inval(ino, 0, 1 << 50); } // pages of the old file
            }
            known
        };
        if let Some(i) = known {
            let r = self.known(i);
            return (dn.changes.load(Ordering::SeqCst) == began).then_some(r);
        }
        e.ino = Ino(ino);
        e.entry_ttl_ns = TTL_FOREVER;
        e.attr_ttl_ns = TTL_FOREVER;
        Some(Ok(e))
    }

    /// What the layers hold as `name` in directory `dn`: the copies to merge (top first), where the data of a metadata-only file is, the
    /// layer and entry of the top one. Every layer but the lowest may send the search in those below it elsewhere (Linux `ovl_lookup`).
    fn lookup_layers(&self, dn: &Node, name: &[u8]) -> R<(Vec<(u16, Ino)>, Option<Data>, u16, Entry)> {
        if name.len() > 255 { return Err(ENAMETOOLONG); }
        let (follow, metacopy) = (self.redirect_follow.load(Ordering::Relaxed), self.metacopy.load(Ordering::Relaxed));
        // Where to look: in the copies of the parent, or from the layers' roots on once a redirect said an absolute path.
        let mut dirs: Vec<(u16, Ino)> = dn.stack.lock_keyed(&key::STACK).copies.clone();
        let mut w = Walk { name: name.to_vec(), redirected: false, dir: false, meta: false, stop: false }; // bounded: a name
        let mut hit: Vec<(u16, Ino)> = Vec::new();
        let mut top: Option<(u16, Entry)> = None;
        let (mut data, mut any_meta, mut at_roots, mut i) = (None, false, false, 0);
        while let Some(&(li, base)) = dirs.get(i) {
            // Where redirects are not followed an object that has one is refused (Linux): without its lower part it would look
            // like another one.
            if w.redirected && !follow { return Err(EPERM); }
            let upper = self.has_upper && li == 0;
            let last = !upper && if follow { li as usize + 1 == self.layers.len() } else { i + 1 == dirs.len() };
            let found = self.look_in(li, base, last, &mut w)?;
            any_meta |= w.meta;
            if let Some(e) = found {
                // A copy without its data is refused, never shown as a file of zeros.
                if !upper && any_meta && !metacopy { return Err(EPERM); }
                if top.is_none() { top = Some((li, e)); hit.push((li, e.ino)); }
                else if e.attr.kind() == S_IFDIR { hit.push((li, e.ino)); }
                else if !w.meta { data = Some((Data { li, ino: e.ino, gen: e.attr.gen }, e.attr.blocks)); }
            }
            if w.stop { break; }
            i += 1;
            if !at_roots && w.name.first() == Some(&b'/') {
                (at_roots, i) = (true, 0);
                dirs = (li as usize + 1..self.layers.len()).map(|l| (l as u16, self.layers[l].root)).collect();
            }
        }
        let (li, mut e) = top.ok_or(ENOENT)?;
        if w.meta { return Err(EIO); } // the data is gone
        if let Some((_, blocks)) = data { e.attr.blocks = blocks; }
        Ok((hit, data.map(|d| d.0), li, e))
    }

    /// One layer's part of a lookup: what is at `w.name` in layer `li`, from directory `base` on (the layer's root for an absolute
    /// path). `w` then says what to look for in the layers below, and whether to look there at all. `last`: it is the lowest layer,
    /// so its marks have no meaning. (Linux `ovl_lookup_layer`, `ovl_lookup_single`.)
    fn look_in(&self, li: u16, base: Ino, last: bool, w: &mut Walk) -> R<Option<Entry>> {
        let mut dir = base;
        // Counted from the end: a redirect changes what is before that.
        let mut rest = w.name.len() - (w.name.first() == Some(&b'/')) as usize;
        loop {
            let from = w.name.len() - rest;
            let len = w.name[from..].iter().position(|&c| c == b'/').unwrap_or(rest);
            let (to, end) = (from + len, len == rest);
            if w.redirected { not_dots(&w.name[from..to])?; }
            let e = match self.layers[li as usize].fs.lookup(dir, &w.name[from..to], &self.cx) {
                Ok(e) => e,
                Err(e) if e == ENOENT || e == ENAMETOOLONG => return Ok(None),
                Err(e) => return Err(e),
            };
            // A whiteout, or something that cannot be merged with what is above it or has no names in it: the end of the search.
            let isdir = e.attr.kind() == S_IFDIR;
            if self.whited(li, dir, &e) || (end && w.meta && e.attr.kind() != S_IFREG) || (!isdir && (w.dir || !end)) {
                w.stop = true;
                return Ok(None);
            }
            let mut marks = !last;
            if !isdir {
                w.meta = self.is_metacopy(li, e.ino, &e.attr)?;
                w.stop = !w.meta;
                marks &= w.meta;
            } else {
                w.dir |= end;
                // An opaque directory ends the merge, whatever redirect it has.
                if marks && self.is_opaque(li, e.ino) { w.stop = true; marks = false; }
            }
            if marks {
                if let Some(r) = self.marked(li, e.ino, b"overlay.redirect")? { w.redirect(&r, from, to)?; }
            }
            if end { return Ok(Some(e)); }
            dir = e.ino;
            rest -= len + 1;
        }
    }
}

/// The state of a lookup on its way down the layers.
struct Walk {
    /// What to look for: one name in the copies of the parent directory, or a path from the layers' roots (`/a/b`).
    name: Vec<u8>,
    /// `name` comes from a redirect.
    redirected: bool,
    /// A directory was found: only directories merge with it.
    dir: bool,
    /// The file found last is a metadata-only copy: its data is further down.
    meta: bool,
    /// Nothing below counts.
    stop: bool,
}
impl Walk {
    /// The object at `name[from..to]` has the redirect `r`: in the layers below, its place is there.
    fn redirect(&mut self, r: &[u8], from: usize, to: usize) -> R<()> {
        // It counts from the layers' roots, so an opaque directory further up the path does not hide it.
        if redirect_path(r)? { self.stop = false; }
        let head = if r.starts_with(b"/") { &[][..] } else { &self.name[..from] };
        let len = head.len() + r.len() + self.name.len() - to;
        if len > MAX_PATH { return Err(ENAMETOOLONG); }
        let mut n = Vec::new();
        n.try_reserve_exact(len).map_err(|_| ENOMEM)?;
        for part in [head, r, &self.name[to..]] { n.extend_from_slice(part); }
        self.name = n;
        self.redirected = true;
        Ok(())
    }
}

/// The longest path that a redirect may lead to: each layer can make it longer, and this is kernel memory.
pub(crate) const MAX_PATH: usize = 4096;

/// Most names of one directory, and most bytes in them. A layer may answer for ever (a FUSE server), so whoever reads a
/// directory of a layer stops here with ENOMEM. The kernel pays for the memory.
const MAX_NAMES: usize = 1_000_000;
const MAX_NAME_BYTES: usize = 64 << 20;

/// The names of a directory of one layer.
#[derive(Default)]
pub(crate) struct Listing { bytes: Vec<u8>, ents: Vec<(usize, Ino, DirKind)>, got: usize, next: u64, err: Option<Errno> }
impl Listing {
    /// All names of directory `dir` of `l`, without `.` and `..`. With an error: those read before it.
    pub(crate) fn read(l: &Layer, dir: Ino) -> (Listing, R<()>) {
        let mut c = Listing::default();
        let mut cookie = 0u64;
        loop {
            c.next = cookie;
            if let Err(e) = l.reading(|fs| fs.readdir(dir, cookie, false, &mut c)) { return (c, Err(e)); }
            if let Some(e) = c.err { return (c, Err(e)); }
            // (every entry moves the cookie, `.` and `..` too)
            if c.next == cookie { return (c, Ok(())); }
            cookie = c.next;
        }
    }
    pub(crate) fn is_empty(&self) -> bool { self.ents.is_empty() }
    pub(crate) fn iter(&self) -> impl Iterator<Item = (&[u8], Ino, DirKind)> {
        self.ents.iter().enumerate().map(|(i, &(at, ino, kind))| {
            let end = self.ents.get(i + 1).map_or(self.bytes.len(), |n| n.0);
            (&self.bytes[at..end], ino, kind)
        })
    }
}
impl DirSink for Listing {
    fn push(&mut self, name: &[u8], ino: Ino, kind: DirKind, next: u64, _p: Option<Entry>) -> bool {
        if self.err.is_some() { return false; }
        self.got += 1;
        if self.got > MAX_NAMES { self.err = Some(ENOMEM); return false; }
        if name != b"." && name != b".." {
            if self.bytes.len() + name.len() > MAX_NAME_BYTES
                || self.ents.try_reserve(1).is_err() || self.bytes.try_reserve(name.len()).is_err() {
                self.err = Some(ENOMEM);
                return false;
            }
            self.ents.push((self.bytes.len(), ino, kind));
            self.bytes.extend_from_slice(name);
        }
        self.next = next;
        true
    }
    /// Layers batch a bounded number of entries per call (f2fs 1024): the caller resumes at the last cookie.
    fn room(&self) -> usize { 1024 }
}

/// Is the `overlay.redirect` `r` an absolute path (true), or one name? EINVAL for anything else, as Linux (`ovl_get_redirect_xattr`).
fn redirect_path(r: &[u8]) -> R<bool> {
    let abs = r.first() == Some(&b'/');
    if r[abs as usize..].split(|&c| c == b'/').any(|n| n.is_empty() || n.contains(&0)) || !abs && r.contains(&b'/') { return Err(EINVAL); }
    Ok(abs)
}
/// A name from a redirect is about to be looked up in a layer: `..` is a real entry on some file systems and would lead out of
/// the layer. EACCES for it and for `.`, as Linux (`lookup_noperm`).
fn not_dots(n: &[u8]) -> R<()> { if n == b"." || n == b".." { Err(EACCES) } else { Ok(()) } }

impl OvlFs {
    /// The merged listing of directory `dir` (overlay ino): `.` `..`, then each layer's names top to bottom.
    fn build_snapshot(&self, dir: u64) -> R<snap::Snap> { self.again(dir, || self.list_layers(dir)) }
    fn list_layers(&self, dir: u64) -> R<snap::Snap> {
        let n = self.node(dir)?;
        let parent = n.parent.lock_keyed(&key::PARENT).0;
        let dstack: Vec<(u16, Ino)> = n.stack.lock_keyed(&key::STACK).copies.clone();
        let mut out = snap::Snap::default();
        out.add(b".", dir, DirKind::Dir)?;
        out.add(b"..", parent, DirKind::Dir)?;
        let mut key = (dir, Vec::new());
        for (i, &(li, rino)) in dstack.iter().enumerate() {
            let l = &self.layers[li as usize];
            let (c, r) = Listing::read(l, rino);
            r?;
            let xwh = self.dir_xwh(li, rino);
            for (name, ino, mut kind) in c.iter() {
                if out.above(name) { continue; }
                // A char device (or an fs that does not know d_type) may be a whiteout: ask the layer. In a directory
                // marked `x` a regular file may be an xattr whiteout too.
                if matches!(kind, DirKind::Chr | DirKind::Unknown) || (xwh && kind == DirKind::Reg) {
                    match l.fs.lookup(rino, name, &self.cx) {
                        Ok(e) if self.is_wh(li, xwh, &e) => { out.hide(name)?; continue; }
                        Ok(e) => kind = DirKind::from_mode(e.attr.mode),
                        Err(e) if e == ENOENT => continue,
                        Err(e) => return Err(e),
                    }
                }
                let cached = if self.rw {
                    key.1.clear();
                    key.1.try_reserve(name.len()).map_err(|_| ENOMEM)?;
                    key.1.extend_from_slice(name);
                    let st = self.st.lock_keyed(&key::ST);
                    st.dents.get(&key).map(|i| st.nodes.get(i).map_or(*i, |n| n.shows(*i)))
                } else { None };
                out.add(name, cached.unwrap_or_else(|| self.tag(li, ino)), kind)?;
            }
            // What the next layers have under these names does not show.
            if i + 1 < dstack.len() { out.layer_done()?; }
        }
        out.finish();
        Ok(out)
    }
}

impl FileOps for OvlFs {
    fn open(&self, ino: Ino, flags: u32, _cx: &Cx) -> R<(Fh, OpenFlags)> { self.again(ino.0, || self.open_top(ino, flags)) }
    fn release(&self, _ino: Ino, fh: Fh) {
        let _counted = self.waits.finishing();
        let f = { // the lock is not held in the layer's `release`
            let mut st = self.st.lock_keyed(&key::ST);
            let st = &mut *st;
            if let Some(f) = st.files.get(&fh.0) { st.readers.remove(&(f.li, f.rino.0, fh.0)); }
            match st.files.get_mut(&fh.0) { Some(f) if f.lent != 0 => { f.gone = true; None } _ => st.files.remove(&fh.0) }
        };
        if let Some(f) = f { self.end_file(f); }
    }
    fn backing_fd(&self, fh: Fh) -> Option<(u32, usize)> {
        let f = self.ofile(fh)?;
        self.layers[f.0 as usize].fs.backing_fd(f.2)
    }
    fn flush(&self, _ino: Ino, fh: Fh) -> R<()> {
        match self.ofile(fh) { Some(f) => self.layers[f.0 as usize].reading(|fs| fs.flush(f.1, f.2)), None => Ok(()) }
    }
    fn fsync(&self, _ino: Ino, fh: Fh, datasync: bool) -> R<()> {
        if self.is_volatile() { return Ok(()); }
        let Some((li, r, h)) = self.ofile(fh) else { return Ok(()) };
        let l = &self.layers[li as usize];
        let done = l.reading(|fs| fs.fsync(r, h, datasync));
        done.and(fscore::filemap::late_once(&*l.fs, r, |f| if let Some(x) = self.st.lock_keyed(&key::ST).files.get_mut(&fh.0) { f(&mut x.late) }))
    }
    fn fallocate_fh(&self, _ino: Ino, fh: Fh, mode: u32, off: u64, len: u64, _cx: &Cx) -> R<()> {
        match self.ofile(fh) { Some(f) => self.layers[f.0 as usize].fs.fallocate_fh(f.1, f.2, mode, off, len, &self.cx), None => Err(EBADF) }
    }
    fn seek_data_hole(&self, ino: Ino, fh: Fh, off: u64, whence: u32, size: u64, _cx: &Cx) -> R<u64> {
        let Some(f) = self.ofile(fh) else { return Err(EBADF) };
        let ask = |li: usize, r: Ino, h: Fh| self.layers[li].fs.seek_data_hole(r, h, off, whence, size, &self.cx);
        // Copied up since it was opened: the copy is asked, as in `read_file`.
        let (li, r) = self.data_src(&*self.node(ino.0)?);
        if f.0 == 0 || li != 0 { return ask(f.0 as usize, f.1, f.2); }
        let (h, _) = self.layers[li].fs.open(r, 0, &self.cx)?;
        let x = ask(li, r, h);
        self.layers[li].reading(|fs| fs.release(r, h));
        x
    }
    fn map_target(&self, ino: Ino, fh: Fh, shared: bool) -> R<Option<fscore::stack::RealTarget>> {
        let n = self.node(ino.0)?;
        let (li, r) = self.data_src(&n);
        // The held file's layer handle only when it is on the current top.
        let lfh = match self.ofile(fh) { Some((l, ri, h)) if l as usize == li && ri == r => h, _ => Fh(0) };
        let t = self.layers[li].real.as_ref().and_then(|f| f(r, lfh));
        // Such a one maps this file itself, by its number (also a program on a remote layer).
        let l = &self.layers[li];
        if !shared && (t.is_none() || l.by_path || l.fs.info().features.has(FsFeatures::REMOTE)) { n.mapped.store(true, Ordering::Relaxed); }
        match t { Some(t) => Ok(Some(t)), None if shared => Err(ENODEV), None => Ok(None) }
    }
    fn read_user(&self, ino: Ino, off: u64, dst: *mut u8, len: usize) -> R<usize> {
        self.again(ino.0, || {
            let (li, r) = self.data_src(&*self.node(ino.0)?);
            self.read_layer(li, r, off, dst, len)
        })
    }
    fn read_file(&self, ino: Ino, fh: Fh, off: u64, dst: *mut u8, len: usize, _cx: &Cx) -> R<usize> {
        match self.ofile(fh) {
            // A file copied up since it was opened is read from its copy (Linux `ovl_real_file`).
            Some((li, r, _)) if li == 0 || self.top(&*self.node(ino.0)?).0 != 0 => self.read_layer(li as usize, r, off, dst, len),
            _ => self.read_user(ino, off, dst, len),
        }
    }
    fn write_file(&self, i: Ino, fh: Fh, off: u64, src: *const u8, len: usize, _cx: &Cx) -> R<usize> {
        if !self.rw { return Err(EROFS); }
        match self.ofile(fh) {
            Some((li, r, h)) if li == 0 => {
                let n = self.layers[0].fs.write_file(r, h, off, src, len, &self.cx)?;
                self.nt(r);
                self.do_inval(i.0, off, n as u64);
                Ok(n)
            }
            _ => Err(EBADF),
        }
    }
    fn write_append(&self, i: Ino, fh: Fh, src: *const u8, len: usize, _cx: &Cx) -> R<(usize, u64)> {
        if !self.rw { return Err(EROFS); }
        match self.ofile(fh) {
            Some((li, r, h)) if li == 0 => {
                let (n, at) = self.layers[0].fs.write_append(r, h, src, len, &self.cx)?;
                self.nt(r);
                self.do_inval(i.0, at, n as u64);
                Ok((n, at))
            }
            _ => Err(EBADF),
        }
    }
}

impl OvlFs {
    fn open_top(&self, ino: Ino, flags: u32) -> R<(Fh, OpenFlags)> {
        let n = self.node(ino.0)?;
        let _counted = self.waits.finishing();
        // Counted before it is known which layer it will be: who takes the name away meanwhile keeps the upper object.
        n.below.fetch_add(1, Ordering::SeqCst);
        n.opens.fetch_add(1, Ordering::SeqCst);
        let r = self.open_layer(ino, &n, flags);
        let lower = matches!(&r, Ok(Some((li, ..))) if *li != 0);
        if !lower { self.below_done(&n); }
        if r.is_err() { self.open_done(&n); }
        let (li, rino, fh, of) = r?.unwrap_or((DIR, Ino(0), Fh(0), OpenFlags(0)));
        let l = self.layers.get(li as usize);
        let late = l.map_or(0, |l| l.fs.late_sample(rino));
        let mut st = self.st.lock_keyed(&key::ST);
        st.next_fh += 1;
        let id = st.next_fh;
        if l.is_some_and(|l| l.by_path) && flags & 3 != 1 { st.readers.insert((li, rino.0, id)); }
        st.files.insert(id, OFile { li, rino, fh, late, node: n, below: lower, lent: 0, gone: false });
        Ok((Fh(id), of))
    }
    /// Open the file of a layer that an open of node `n` (`ino`) is for: (layer, its ino there, handle, flags). None: a directory.
    fn open_layer(&self, ino: Ino, n: &Node, mut flags: u32) -> R<Option<(u16, Ino, Fh, OpenFlags)>> {
        let d = self.data_of(n);
        let a = self.layers[d.li as usize].reading(|fs| fs.getattr(d.ino))?;
        if a.is_dir() { return Ok(None); }
        d.check(&a)?;
        if self.is_volatile() { flags &= !0o4010000; } // O_SYNC, O_DSYNC
        if flags & 3 != 0 || flags & 0o1000 != 0 {
            // O_TRUNC discards the data: no need to copy it.
            return self.with_upper(ino.0, if flags & 0o1000 != 0 { Need::Nothing } else { Need::Data }, false, |_, up| {
                let (fh, of) = self.layers[0].fs.open(up, flags, &self.cx)?;
                Ok(Some((0, up, fh, of)))
            });
        }
        let (fh, of) = self.layers[d.li as usize].fs.open(d.ino, flags, &self.cx)?;
        Ok(Some((d.li, d.ino, fh, of)))
    }

    fn end_file(&self, f: OFile) {
        if f.li == DIR { f.node.opens.fetch_sub(1, Ordering::SeqCst); return; }
        let _counted = self.waits.finishing();
        self.layers[f.li as usize].reading(|fs| fs.release(f.rino, f.fh));
        if f.below { self.below_done(&f.node); }
        self.open_done(&f.node);
    }

    /// Read file `r` of layer `li`. A layer that reads by handle does so by one that is open already, whoever opened it: FUSE
    /// would otherwise send an OPEN and a RELEASE around each READ.
    fn read_layer(&self, li: usize, r: Ino, off: u64, dst: *mut u8, len: usize) -> R<usize> {
        let l = &self.layers[li];
        match l.by_path.then(|| self.lend(li, r)).flatten() {
            Some(h) => l.read_open(r, h.fh, off, dst, len, &self.cx),
            None => l.read_at(r, off, dst, len),
        }
    }
    fn lend(&self, li: usize, r: Ino) -> Option<Lent<'_>> {
        self.waits.critical(true);
        let got = {
            let mut st = self.st.lock_keyed(&key::ST);
            let id = st.readers.range((li as u16, r.0, 0)..=(li as u16, r.0, u64::MAX)).next().map(|x| x.2);
            id.and_then(|id| st.files.get_mut(&id).map(|f| { f.lent += 1; (id, f.fh) }))
        };
        match got { Some((id, fh)) => Some(Lent { o: self, id, fh }), None => { self.waits.critical(false); None } }
    }

    /// (layer, real ino, layer fh) of open file `fh`; None for a directory.
    fn ofile(&self, fh: Fh) -> Option<(u16, Ino, Fh)> { self.st.lock_keyed(&key::ST).files.get(&fh.0).filter(|f| f.li != DIR).map(|f| (f.li, f.rino, f.fh)) }
}

impl AddressSpaceOps for OvlFs {
    fn read_run(&self, ino: Ino, off: u64, buf: &mut [u8]) -> R<usize> { self.read_user(ino, off, buf.as_mut_ptr(), buf.len()) }
    /// Serve calls this when it redirects a shared mapping: drop the overlay-key pages.
    fn invalidate(&self, ino: Ino, off: u64, len: u64) { self.do_inval(ino.0, off, len); }
}
