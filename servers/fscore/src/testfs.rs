//! Reference in-memory filesystem: the model every later implementation is
//! checked against (`tests/conformance.rs::run_all`). Not a kernel component.
use alloc::collections::BTreeMap;
use alloc::sync::Arc;
use alloc::vec::Vec;
use spin::Mutex;

use crate::errno::*;
use crate::traits::*;
use crate::types::*;

const NAME_MAX: usize = 255;

struct Node {
    attr: Attr,
    parent: u64,
    link: Vec<u8>,
    data: Vec<u8>, // may be shorter than attr.size: the rest reads as zeros
    names: BTreeMap<Vec<u8>, (u64, u64)>, // name -> (seq, ino)
    order: BTreeMap<u64, Vec<u8>>,        // seq -> name
    next_seq: u64,
    xattrs: BTreeMap<(u8, Vec<u8>), Vec<u8>>,
}

struct Inner {
    nodes: BTreeMap<u64, Node>,
    /// Open files; a removed one stays until its last close.
    open: BTreeMap<u64, u32>,
    next_ino: u64,
    next_gen: u32,
    clock: i64,
}

pub struct RamFs { inner: Mutex<Inner>, /** test knob: unlink_x reports this inode (nonzero) as its victim, as if a rename raced the unlink */ pub fake_victim: core::sync::atomic::AtomicU64, /** test knob: run with the new inode number inside create_x/link_x, after the mutation and before it returns */ pub after_create: Mutex<Option<Arc<dyn Fn(u64) + Send + Sync>>>, /** the same inside unlink_x, with the directory's number */ pub after_unlink: Mutex<Option<Arc<dyn Fn(u64) + Send + Sync>>>, /** test knobs of the sync / write-back path */ pub probe: Probe }

/// Test knobs of [`RamFs`]: `back` makes it a `WritePolicy::Back` filesystem; `log` records the order of `writepages` ("wp"),
/// `sync_fs` ("sync(wait)") and `finish` ("finish") calls; `sync_err` / `wp_fail` / `finish_err` make them fail with that errno.
#[derive(Default)]
pub struct Probe { pub back: core::sync::atomic::AtomicBool, pub log: Mutex<Vec<&'static str>>, pub sync_err: core::sync::atomic::AtomicI32, /** steps of a killable sync before it does its work */ pub sync_steps: core::sync::atomic::AtomicU32, pub wp_fail: core::sync::atomic::AtomicI32, pub finish_err: core::sync::atomic::AtomicI32, pub mkwrite_on: core::sync::atomic::AtomicBool, pub mkwrite_err: core::sync::atomic::AtomicI32, pub mkwrite_calls: core::sync::atomic::AtomicUsize, /** n: the n-th rename from now on fails with ENOSPC */ pub rename_full: core::sync::atomic::AtomicU32, /** n: the n-th `create` from now on fails with ENOSPC */ pub create_full: core::sync::atomic::AtomicU32, /** not 0: `getattr` fails with this errno */ pub getattr_err: core::sync::atomic::AtomicI32, /** not 0: `xattr_get` fails with this errno */ pub xattr_err: core::sync::atomic::AtomicI32, /** RENAME_EXCHANGE is not supported */ pub no_exchange: core::sync::atomic::AtomicBool, /** runs inside `sync_fs` */ pub on_sync: Mutex<Option<Arc<dyn Fn() + Send + Sync>>>, /** runs in `lookup` with the name, after the answer was found and before it is given */ pub on_lookup: Mutex<Option<Arc<dyn Fn(&[u8]) + Send + Sync>>>, /** runs inside `writepages` with the inode and the first page number */ pub on_wp: Mutex<Option<Arc<dyn Fn(u64, u64) + Send + Sync>>>, /** `lookup` is EIO, as in a file system on a disk after its `shutdown` */ pub ended: core::sync::atomic::AtomicBool }

fn ns_idx(ns: XattrNs) -> u8 { match ns { XattrNs::User => 0, XattrNs::Trusted => 1, XattrNs::Security => 2, XattrNs::System => 3 } }
fn ns_prefix(i: u8) -> &'static [u8] {
    match i { 0 => b"user.", 1 => b"trusted.", 2 => b"security.", _ => b"system." }
}

impl Inner {
    fn tick(&mut self) -> i64 { self.clock += 1_000; self.clock }
    fn mk(&mut self, mode: u32, parent: u64, cx: &Cx, rdev: u64) -> u64 {
        let ino = self.next_ino;
        self.next_ino += 1;
        self.next_gen += 1;
        let t = self.tick();
        let attr = Attr {
            mode, nlink: if mode & S_IFMT == S_IFDIR { 2 } else { 1 }, uid: cx.fsuid, gid: cx.fsgid,
            rdev, blksize: 4096, atime_ns: t, mtime_ns: t, ctime_ns: t, btime_ns: t, gen: self.next_gen,
            ..Attr::default()
        };
        self.nodes.insert(ino, Node {
            attr, parent, link: Vec::new(), data: Vec::new(), names: BTreeMap::new(), order: BTreeMap::new(),
            next_seq: 1, xattrs: BTreeMap::new(),
        });
        ino
    }
    fn entry(&self, ino: u64) -> Entry {
        let a = self.nodes[&ino].attr;
        Entry { ino: Ino(ino), gen: Gen(a.gen), attr: a, entry_ttl_ns: TTL_FOREVER, attr_ttl_ns: TTL_FOREVER }
    }
    fn dir(&self, d: Ino) -> R<&Node> {
        let n = self.nodes.get(&d.0).ok_or(ESTALE)?;
        if !n.attr.is_dir() { return Err(ENOTDIR); }
        Ok(n)
    }
    fn add(&mut self, dir: u64, name: &[u8], ino: u64) {
        let d = self.nodes.get_mut(&dir).unwrap();
        let seq = d.next_seq;
        d.next_seq += 1;
        d.names.insert(name.to_vec(), (seq, ino));
        d.order.insert(seq, name.to_vec());
    }
    fn del(&mut self, dir: u64, name: &[u8]) -> Option<u64> {
        let d = self.nodes.get_mut(&dir).unwrap();
        let (seq, ino) = d.names.remove(name)?;
        d.order.remove(&seq);
        Some(ino)
    }
    fn touch_dir(&mut self, dir: u64) {
        let t = self.tick();
        let a = &mut self.nodes.get_mut(&dir).unwrap().attr;
        a.mtime_ns = t; a.ctime_ns = t;
    }
    fn is_ancestor(&self, anc: u64, mut d: u64) -> bool {
        loop {
            if d == anc { return true; }
            let p = self.nodes[&d].parent;
            if p == d { return false; }
            d = p;
        }
    }
    fn drop_link(&mut self, ino: u64, was_dir: bool) {
        let n = self.nodes.get_mut(&ino).unwrap();
        if was_dir { n.attr.nlink = 0; } else { n.attr.nlink -= 1; }
        if n.attr.nlink == 0 && !self.open.contains_key(&ino) { self.nodes.remove(&ino); }
    }
}

fn check_name(name: &[u8]) -> R<()> {
    if name.is_empty() || name == b"." || name == b".." || name.contains(&b'/') { return Err(EINVAL); }
    if name.len() > NAME_MAX { return Err(ENAMETOOLONG); }
    Ok(())
}

impl RamFs {
    fn run_after_create(&self, ino: u64) { let h = self.after_create.lock().clone(); if let Some(h) = h { h(ino); } }
    /// Test knob: the next object gets inode number `ino` (a recycled one; the caller made sure it is free). Returns the old value.
    pub fn set_next_ino(&self, ino: u64) -> u64 { core::mem::replace(&mut self.inner.lock().next_ino, ino) }
    pub fn new() -> Arc<RamFs> {
        let mut i = Inner { nodes: BTreeMap::new(), open: BTreeMap::new(), next_ino: 1, next_gen: 0, clock: 1_000_000 };
        let r = i.mk(S_IFDIR | 0o755, 1, &Cx::root(), 0);
        debug_assert_eq!(r, 1);
        Arc::new(RamFs { inner: Mutex::new(i), fake_victim: core::sync::atomic::AtomicU64::new(0), after_create: Mutex::new(None), after_unlink: Mutex::new(None), probe: Probe::default() })
    }
}

impl SuperOps for RamFs {
    fn trait_mutations(&self) -> bool { true }
    fn info(&self) -> FsInfo {
        FsInfo { magic: 0x8584_58f6, name: "ramfs", features: FsFeatures(FsFeatures::XATTR),
                 wpolicy: if self.probe.back.load(core::sync::atomic::Ordering::Relaxed) { WritePolicy::Back } else { WritePolicy::Memory }, blksize: 4096, max_file: u64::MAX >> 1,
                 time_gran_ns: 1, name_max: NAME_MAX as u32 }
    }
    fn root(&self) -> Ino { Ino(1) }
    fn statfs(&self) -> R<StatFs> {
        let n = self.inner.lock().nodes.len() as u64;
        Ok(StatFs { magic: 0x8584_58f6, bsize: 4096, files: n, namelen: NAME_MAX as u32, frsize: 4096, ..StatFs::default() })
    }
    fn sync_fs(&self, wait: bool) -> R<()> {
        self.probe.log.lock().push(if wait { "sync(wait)" } else { "sync(nowait)" });
        let h = self.probe.on_sync.lock().clone();
        if let Some(h) = h { h(); }
        match self.probe.sync_err.load(core::sync::atomic::Ordering::Relaxed) { 0 => Ok(()), e => Err(Errno(e)) }
    }
    fn sync_fs_killable(&self, killed: &dyn Fn() -> bool) -> R<()> {
        for _ in 0..self.probe.sync_steps.load(core::sync::atomic::Ordering::Relaxed) { if killed() { return Err(Errno(4)); } }
        self.sync_fs(true)
    }
    fn finish(&self) -> R<()> {
        self.probe.log.lock().push("finish");
        match self.probe.finish_err.load(core::sync::atomic::Ordering::Relaxed) { 0 => Ok(()), e => Err(Errno(e)) }
    }
    fn iget(&self, ino: Ino, gen: Gen) -> R<Attr> {
        let i = self.inner.lock();
        let n = i.nodes.get(&ino.0).ok_or(ESTALE)?;
        if n.attr.gen != gen.0 { return Err(ESTALE); }
        Ok(n.attr)
    }
}

impl RamFs {
    fn xattr_drop(&self, ino: Ino, ns: XattrNs, name: &[u8], seen: &SetAttr) -> R<()> {
        let mut i = self.inner.lock();
        let n = i.nodes.get_mut(&ino.0).ok_or(ESTALE)?;
        if !seen.same(n.attr.uid, n.attr.gid, n.attr.mode) { return Err(EAGAIN); }
        n.xattrs.remove(&(ns_idx(ns), name.to_vec())).map(|_| ()).ok_or(ENODATA)
    }
}
impl InodeOps for RamFs {
    fn lookup(&self, dir: Ino, name: &[u8], _cx: &Cx) -> R<Entry> {
        let r = {
            let i = self.inner.lock();
            let d = i.dir(dir)?;
            d.names.get(name).map(|(_, ino)| i.entry(*ino)).ok_or(ENOENT)
        };
        let h = self.probe.on_lookup.lock().clone();
        if let Some(h) = h { h(name); }
        if self.probe.ended.load(core::sync::atomic::Ordering::SeqCst) { return Err(EIO); }
        r
    }
    fn getattr(&self, ino: Ino) -> R<Attr> {
        match self.probe.getattr_err.load(core::sync::atomic::Ordering::Relaxed) { 0 => {} e => return Err(Errno(e)) }
        self.inner.lock().nodes.get(&ino.0).map(|n| n.attr).ok_or(ESTALE)
    }
    fn setattr(&self, ino: Ino, sa: &SetAttr, _cx: &Cx) -> R<Attr> {
        let mut i = self.inner.lock();
        let t = i.tick();
        let n = i.nodes.get_mut(&ino.0).ok_or(ESTALE)?;
        if !sa.same(n.attr.uid, n.attr.gid, n.attr.mode) { return Err(EAGAIN); }
        if sa.mask & sa::SIZE != 0 {
            match n.attr.kind() { S_IFREG => {}, S_IFDIR => return Err(EISDIR), _ => return Err(EINVAL) }
            n.attr.size = sa.size;
            n.data.truncate(sa.size as usize);
            n.attr.blocks = (sa.size + 511) / 512;
            n.attr.mtime_ns = t;
        }
        if sa.mask & sa::MODE != 0 { n.attr.mode = (n.attr.mode & S_IFMT) | (sa.mode & 0o7777); }
        // A chown drops the set-id bits and the file capabilities itself, after a mode that comes with it, like the real file systems.
        let chown = sa.mask & (sa::UID | sa::GID) != 0;
        if chown && !n.attr.is_dir() {
            n.attr.mode &= if n.attr.mode & 0o2010 == 0o2010 { !0o6000 } else { !0o4000 };
            n.xattrs.remove(&(ns_idx(XattrNs::Security), b"capability".to_vec()));
        }
        if sa.mask & sa::UID != 0 { n.attr.uid = sa.uid; }
        if sa.mask & sa::GID != 0 { n.attr.gid = sa.gid; }
        if sa.mask & sa::ATIME != 0 { n.attr.atime_ns = sa.atime_ns; }
        if sa.mask & sa::ATIME_NOW != 0 { n.attr.atime_ns = t; }
        if sa.mask & sa::MTIME != 0 { n.attr.mtime_ns = sa.mtime_ns; }
        if sa.mask & sa::MTIME_NOW != 0 { n.attr.mtime_ns = t; }
        n.attr.ctime_ns = if sa.mask & sa::CTIME != 0 { sa.ctime_ns } else { t };
        Ok(n.attr)
    }
    fn readdir(&self, dir: Ino, cookie: u64, plus: bool, sink: &mut dyn DirSink) -> R<()> {
        let i = self.inner.lock();
        let d = i.dir(dir)?;
        for (seq, name) in d.order.range(cookie..) {
            let (_, ino) = d.names[name];
            let e = i.entry(ino);
            let kind = DirKind::from_mode(e.attr.mode);
            if !sink.push(name, Ino(ino), kind, seq + 1, if plus { Some(e) } else { None }) { break; }
        }
        Ok(())
    }
    fn readlink(&self, ino: Ino, out: &mut Vec<u8>) -> R<()> {
        let i = self.inner.lock();
        let n = i.nodes.get(&ino.0).ok_or(ESTALE)?;
        if n.attr.kind() != S_IFLNK { return Err(EINVAL); }
        out.extend_from_slice(&n.link);
        Ok(())
    }
    fn readlink_gen(&self, ino: Ino, gen: u32, out: &mut Vec<u8>) -> R<()> {
        if self.getattr(ino)?.gen != gen { return Err(ESTALE); }
        self.readlink(ino, out)
    }
    fn create(&self, dir: Ino, name: &[u8], n: NewNode<'_>, mode: u32, cx: &Cx) -> R<Entry> {
        // An unnamed file comes with an empty name.
        if !matches!(n, NewNode::Tmpfile) { check_name(name)?; }
        let full = &self.probe.create_full;
        if full.load(core::sync::atomic::Ordering::Relaxed) != 0 && full.fetch_sub(1, core::sync::atomic::Ordering::Relaxed) == 1 { return Err(ENOSPC); }
        let mut i = self.inner.lock();
        if i.dir(dir)?.names.contains_key(name) { return Err(EEXIST); }
        let perm = mode & 0o7777;
        let (fmt, rdev) = match &n {
            NewNode::Reg | NewNode::Tmpfile => (S_IFREG, 0),
            NewNode::Dir => (S_IFDIR, 0),
            NewNode::Symlink(_) => (S_IFLNK, 0),
            NewNode::Chr(r) => (S_IFCHR, *r),
            NewNode::Blk(r) => (S_IFBLK, *r),
            NewNode::Fifo => (S_IFIFO, 0),
            NewNode::Sock => (S_IFSOCK, 0),
            NewNode::Whiteout => (S_IFCHR, 0),
        };
        let perm = if fmt == S_IFLNK { 0o777 } else { perm };
        let ino = i.mk(fmt | perm, dir.0, cx, rdev);
        if let NewNode::Symlink(t) = n {
            let nd = i.nodes.get_mut(&ino).unwrap();
            nd.link = t.to_vec();
            nd.attr.size = t.len() as u64;
        }
        if matches!(n, NewNode::Tmpfile) {
            i.nodes.get_mut(&ino).unwrap().attr.nlink = 0;
        } else {
            i.add(dir.0, name, ino);
            if fmt == S_IFDIR { i.nodes.get_mut(&dir.0).unwrap().attr.nlink += 1; }
            i.touch_dir(dir.0);
        }
        Ok(i.entry(ino))
    }
    // `PostAttrs` hooks (fscore.pattr): the post-op attributes, read right after the mutation (RamFs is test-only).
    fn create_x(&self, dir: Ino, name: &[u8], n: NewNode<'_>, mode: u32, cx: &Cx) -> R<(Entry, PostAttrs)> {
        let tmp = matches!(n, NewNode::Tmpfile);
        let e = self.create(dir, name, n, mode, cx)?;
        self.run_after_create(e.ino.0);
        Ok((e, PostAttrs { dir: if tmp { None } else { self.getattr(dir).ok() }, ..PostAttrs::NONE }))
    }
    fn link_x(&self, ino: Ino, dir: Ino, name: &[u8], cx: &Cx) -> R<(Entry, PostAttrs)> {
        let e = self.link(ino, dir, name, cx)?;
        self.run_after_create(e.ino.0);
        Ok((e, PostAttrs { dir: self.getattr(dir).ok(), ..PostAttrs::NONE }))
    }
    fn unlink_x(&self, dir: Ino, name: &[u8], rmdir: bool, cx: &Cx) -> R<PostAttrs> {
        let v = self.lookup(dir, name, cx).map(|e| e.ino).ok();
        self.unlink(dir, name, rmdir, cx)?;
        let h = self.after_unlink.lock().clone(); if let Some(h) = h { h(dir.0); }
        Ok(PostAttrs { dir: self.getattr(dir).ok(), dir2: None, victim: v.and_then(|v| { let v = match self.fake_victim.load(core::sync::atomic::Ordering::Relaxed) { 0 => v.0, f => f }; self.getattr(Ino(v)).ok().map(|a| (v, a)) }) })
    }
    fn rename_x(&self, od: Ino, on: &[u8], nd: Ino, nn: &[u8], f: RenameFlags, cx: &Cx) -> R<PostAttrs> {
        self.rename(od, on, nd, nn, f, cx)?;
        Ok(PostAttrs { dir: self.getattr(od).ok(), dir2: if nd != od { self.getattr(nd).ok() } else { None }, victim: None })
    }
    fn link(&self, ino: Ino, dir: Ino, name: &[u8], _cx: &Cx) -> R<Entry> {
        check_name(name)?;
        let mut i = self.inner.lock();
        if i.dir(dir)?.names.contains_key(name) { return Err(EEXIST); }
        let t = i.tick();
        let n = i.nodes.get_mut(&ino.0).ok_or(ESTALE)?;
        if n.attr.is_dir() { return Err(EPERM); }
        n.attr.nlink += 1;
        n.attr.ctime_ns = t;
        i.add(dir.0, name, ino.0);
        i.touch_dir(dir.0);
        Ok(i.entry(ino.0))
    }
    fn unlink(&self, dir: Ino, name: &[u8], rmdir: bool, _cx: &Cx) -> R<()> {
        let mut i = self.inner.lock();
        let (_, ino) = *i.dir(dir)?.names.get(name).ok_or(ENOENT)?;
        let tgt = &i.nodes[&ino];
        let is_dir = tgt.attr.is_dir();
        if rmdir {
            if !is_dir { return Err(ENOTDIR); }
            if !tgt.names.is_empty() { return Err(ENOTEMPTY); }
        } else if is_dir {
            return Err(EISDIR);
        }
        i.del(dir.0, name);
        if is_dir { i.nodes.get_mut(&dir.0).unwrap().attr.nlink -= 1; }
        i.touch_dir(dir.0);
        i.drop_link(ino, is_dir);
        Ok(())
    }
    fn rename(&self, od: Ino, on: &[u8], nd: Ino, nn: &[u8], f: RenameFlags, cx: &Cx) -> R<()> {
        check_name(nn)?;
        if f.has(RenameFlags::EXCHANGE) && self.probe.no_exchange.load(core::sync::atomic::Ordering::Relaxed) { return Err(EINVAL); }
        let full = &self.probe.rename_full;
        if full.load(core::sync::atomic::Ordering::Relaxed) != 0 && full.fetch_sub(1, core::sync::atomic::Ordering::Relaxed) == 1 { return Err(ENOSPC); }
        if f.has(RenameFlags::NOREPLACE) && f.has(RenameFlags::EXCHANGE) { return Err(EINVAL); }
        if f.has(RenameFlags::WHITEOUT) && f.has(RenameFlags::EXCHANGE) { return Err(EINVAL); }
        let mut i = self.inner.lock();
        let (_, src) = *i.dir(od)?.names.get(on).ok_or(ENOENT)?;
        i.dir(nd)?;
        let dst = i.nodes[&nd.0].names.get(nn).map(|x| x.1);
        let s_dir = i.nodes[&src].attr.is_dir();
        if dst == Some(src) { return Ok(()); }
        if s_dir && i.is_ancestor(src, nd.0) { return Err(EINVAL); }
        if f.has(RenameFlags::EXCHANGE) {
            let d = dst.ok_or(ENOENT)?;
            let d_dir = i.nodes[&d].attr.is_dir();
            i.del(od.0, on); i.del(nd.0, nn);
            i.add(od.0, on, d); i.add(nd.0, nn, src);
            i.nodes.get_mut(&d).unwrap().parent = od.0;
            i.nodes.get_mut(&src).unwrap().parent = nd.0;
            if od != nd && s_dir != d_dir {
                let (plus, minus) = if s_dir { (od.0, nd.0) } else { (nd.0, od.0) };
                i.nodes.get_mut(&minus).unwrap().attr.nlink += 1;
                i.nodes.get_mut(&plus).unwrap().attr.nlink -= 1;
            }
        } else {
            if let Some(d) = dst {
                if f.has(RenameFlags::NOREPLACE) { return Err(EEXIST); }
                let dn = &i.nodes[&d];
                let d_dir = dn.attr.is_dir();
                if d_dir && !s_dir { return Err(EISDIR); }
                if !d_dir && s_dir { return Err(ENOTDIR); }
                if d_dir && !dn.names.is_empty() { return Err(ENOTEMPTY); }
                i.del(nd.0, nn);
                if d_dir { i.nodes.get_mut(&nd.0).unwrap().attr.nlink -= 1; }
                i.drop_link(d, d_dir);
            }
            i.del(od.0, on);
            i.add(nd.0, nn, src);
            i.nodes.get_mut(&src).unwrap().parent = nd.0;
            if s_dir && od != nd {
                i.nodes.get_mut(&od.0).unwrap().attr.nlink -= 1;
                i.nodes.get_mut(&nd.0).unwrap().attr.nlink += 1;
            }
            if f.has(RenameFlags::WHITEOUT) {
                let w = i.mk(S_IFCHR, od.0, cx, 0);
                i.add(od.0, on, w);
            }
        }
        let t = i.tick();
        i.nodes.get_mut(&src).unwrap().attr.ctime_ns = t;
        i.touch_dir(od.0);
        i.touch_dir(nd.0);
        Ok(())
    }
    fn xattr_get(&self, ino: Ino, ns: XattrNs, name: &[u8], out: &mut Vec<u8>) -> R<usize> {
        match self.probe.xattr_err.load(core::sync::atomic::Ordering::Relaxed) { 0 => {} e => return Err(Errno(e)) }
        let i = self.inner.lock();
        let n = i.nodes.get(&ino.0).ok_or(ESTALE)?;
        let v = n.xattrs.get(&(ns_idx(ns), name.to_vec())).ok_or(ENODATA)?;
        out.extend_from_slice(v);
        Ok(v.len())
    }
    fn xattr_set(&self, ino: Ino, ns: XattrNs, name: &[u8], v: &[u8], flags: u32) -> R<()> {
        self.xattr_change(ino, ns, name, Some(v), flags, &SetAttr::default())
    }
    fn xattr_change(&self, ino: Ino, ns: XattrNs, name: &[u8], v: Option<&[u8]>, flags: u32, seen: &SetAttr) -> R<()> {
        let Some(v) = v else { return self.xattr_drop(ino, ns, name, seen) };
        if name.is_empty() { return Err(EINVAL); }
        if name.len() > NAME_MAX { return Err(ERANGE); }
        let mut i = self.inner.lock();
        let n = i.nodes.get_mut(&ino.0).ok_or(ESTALE)?;
        if !seen.same(n.attr.uid, n.attr.gid, n.attr.mode) { return Err(EAGAIN); }
        let key = (ns_idx(ns), name.to_vec());
        let exists = n.xattrs.contains_key(&key);
        if flags & 1 != 0 && exists { return Err(EEXIST); }
        if flags & 2 != 0 && !exists { return Err(ENODATA); }
        if ns == XattrNs::System && name == b"posix_acl_access" { n.attr.mode &= !seen.acl_drops(); }
        n.xattrs.insert(key, v.to_vec());
        Ok(())
    }
    fn xattr_list(&self, ino: Ino, out: &mut Vec<u8>) -> R<()> {
        let i = self.inner.lock();
        let n = i.nodes.get(&ino.0).ok_or(ESTALE)?;
        for ((ns, name), _) in n.xattrs.iter() {
            out.extend_from_slice(ns_prefix(*ns));
            out.extend_from_slice(name);
            out.push(0);
        }
        Ok(())
    }
    fn xattr_remove(&self, ino: Ino, ns: XattrNs, name: &[u8]) -> R<()> {
        self.xattr_drop(ino, ns, name, &SetAttr::default())
    }
}

impl FileOps for RamFs {
    fn open(&self, ino: Ino, _flags: u32, _cx: &Cx) -> R<(Fh, OpenFlags)> {
        let mut i = self.inner.lock();
        if !i.nodes.contains_key(&ino.0) { return Err(ESTALE); }
        *i.open.entry(ino.0).or_insert(0) += 1;
        Ok((Fh(0), OpenFlags(0)))
    }
    fn release(&self, ino: Ino, _fh: Fh) {
        let mut i = self.inner.lock();
        let Some(n) = i.open.get_mut(&ino.0) else { return };
        *n -= 1;
        if *n == 0 {
            i.open.remove(&ino.0);
            if i.nodes.get(&ino.0).is_some_and(|n| n.attr.nlink == 0) { i.nodes.remove(&ino.0); }
        }
    }
    fn fsync(&self, _ino: Ino, _fh: Fh, _datasync: bool) -> R<()> { self.probe.log.lock().push("fsync"); Ok(()) }
    fn write_file(&self, ino: Ino, _fh: Fh, off: u64, src: *const u8, len: usize, _cx: &Cx) -> R<usize> {
        let mut g = self.inner.lock();
        let t = g.tick();
        let n = g.nodes.get_mut(&ino.0).ok_or(ESTALE)?;
        let end = off as usize + len;
        if n.data.len() < end { n.data.resize(end, 0); }
        // SAFETY: the caller hands `len` readable bytes (host tests only).
        unsafe { core::ptr::copy_nonoverlapping(src, n.data.as_mut_ptr().add(off as usize), len); }
        n.attr.size = n.attr.size.max(end as u64);
        n.attr.mtime_ns = t;
        Ok(len)
    }
    fn read_user(&self, ino: Ino, off: u64, dst: *mut u8, len: usize) -> R<usize> {
        let g = self.inner.lock();
        let n = g.nodes.get(&ino.0).ok_or(ESTALE)?;
        let len = (n.attr.size.saturating_sub(off) as usize).min(len);
        for i in 0..len {
            // SAFETY: `dst` holds `len` bytes (host tests only).
            unsafe { *dst.add(i) = n.data.get(off as usize + i).copied().unwrap_or(0); }
        }
        Ok(len)
    }
}
impl AddressSpaceOps for RamFs {
    fn writepages(&self, ino: Ino, pages: &[DirtyPage]) -> R<()> {
        self.probe.log.lock().push("wp");
        let h = self.probe.on_wp.lock().clone();
        if let Some(h) = h { h(ino.0, pages[0].pgoff); }
        match self.probe.wp_fail.load(core::sync::atomic::Ordering::Relaxed) { 0 => Ok(()), e => Err(Errno(e)) }
    }
    fn wants_page_mkwrite(&self) -> bool { self.probe.mkwrite_on.load(core::sync::atomic::Ordering::Relaxed) }
    fn page_mkwrite(&self, _ino: Ino, _pgoff: u64, _cx: &Cx) -> R<()> {
        self.probe.mkwrite_calls.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
        match self.probe.mkwrite_err.load(core::sync::atomic::Ordering::Relaxed) { 0 => Ok(()), e => Err(Errno(e)) }
    }
}
