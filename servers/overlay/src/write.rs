//! The write side of the overlay (lane ovl2; design-overlay.md sec. 6 and 7): copy-up through the workdir,
//! whiteout and opaque-directory creation, the namespace operations on the merged view. Mutations run with the mounter's
//! credentials on the layers; objects are built in `work/work/#<seq>` and published with one `rename`, so a crash leaves
//! the upper layer consistent (stale `#<seq>` entries are removed at mount).
//!
//! Every layer call may sleep, for as long as it likes on a FUSE layer. So the locks are those of `lock.rs`, one per object as
//! in Linux: names change under the lock of their directory, one thread copies an object up while others that need the copy
//! wait, and what happens to one file does not wait for the daemon that serves another.
use crate::key;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU64, Ordering};

use fscore::*;

use crate::lock::{Held, EINTR};
use crate::{Data, Listing, Node, OvlFs};

const CHUNK: usize = 128 * 1024;

/// What the caller of a copy-up needs of a regular file's data.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Need {
    /// Only the metadata changes: with `metacopy=on` the data stays below.
    Meta,
    /// The file is about to be truncated to nothing.
    Nothing,
    Data,
}

fn ns_split(full: &[u8]) -> Option<(XattrNs, &[u8])> {
    for (p, ns) in [(&b"user."[..], XattrNs::User), (&b"trusted."[..], XattrNs::Trusted), (&b"security."[..], XattrNs::Security),
                    (&b"system."[..], XattrNs::System)] {
        if let Some(rest) = full.strip_prefix(p) { return Some((ns, rest)); }
    }
    None
}

/// A file of a layer that is open for a copy.
struct Opened<'a> { l: &'a fscore::stack::Layer, li: usize, ino: Ino, fh: Fh }
impl Drop for Opened<'_> { fn drop(&mut self) { self.l.reading(|fs| fs.release(self.ino, self.fh)); } }

/// Take the mark of a `volatile` mount away again (`OvlFs::set_volatile`): the mount was made but could not be attached, so
/// nobody has used it. `work` is its workdir layer, `cx` its mounter. (Linux leaves the mark.)
pub fn unmark_volatile(work: &fscore::stack::Layer, cx: &Cx) {
    let fs = &work.fs;
    let mut path: Vec<(Ino, &[u8])> = Vec::new();
    let mut d = work.root;
    for name in [&b"work"[..], b"incompat", b"volatile", b"dirty"] {
        let Ok(e) = fs.lookup(d, name, cx) else { break };
        path.push((d, name));
        d = e.ino;
    }
    // `work` itself stays.
    for &(d, name) in path.iter().skip(1).rev() {
        if fs.unlink(d, name, name != b"dirty", cx).is_err() { return; }
        if let Some(n) = &work.notify { n(d.0, Some(name)); n(d.0, None); }
    }
}

/// Can the file system of `work`, whose server decides what it supports (FUSE), be the writable layer? An overlay needs whiteouts (0:0
/// character devices), its own attributes and file types in directory listings there: tried in the workdir, EINVAL when one is missing.
/// (Linux asks a remote upper layer for the same, and for RENAME_WHITEOUT, which this overlay does not use.)
pub fn check_remote_upper(work: &fscore::stack::Layer, cx: &Cx, userxattr: bool) -> R<()> {
    const NAME: &[u8] = b"#probe";
    let missing = |e: Errno| if e == ENOSYS || e == EOPNOTSUPP || e == EPERM { EINVAL } else { e };
    let told = || if let Some(n) = &work.notify { n(work.root.0, Some(NAME)); n(work.root.0, None); };
    let remove = || work.changing(|fs| fs.unlink(work.root, NAME, false, cx));
    let _ = remove(); // of a mount that was cut short
    let e = work.changing(|fs| fs.create(work.root, NAME, NewNode::Chr(0), 0, cx)).map_err(missing)?;
    let r = (|| {
        if e.attr.kind() != S_IFCHR || e.attr.rdev != 0 { return Err(EINVAL); }
        let (l, r) = Listing::read(work, work.root);
        r.map_err(missing)?;
        if !l.iter().any(|(n, _, k)| n == NAME && k == DirKind::Chr) { return Err(EINVAL); }
        // On a directory: `user.` attributes are for files and directories only.
        remove().map_err(missing)?;
        let d = work.changing(|fs| fs.create(work.root, NAME, NewNode::Dir, 0o700, cx)).map_err(missing)?;
        let ns = if userxattr { XattrNs::User } else { XattrNs::Trusted };
        let r = work.changing(|fs| fs.xattr_set(d.ino, ns, b"overlay.opaque", b"0", 0)).map_err(missing);
        let mut v = Vec::new();
        let r = r.and_then(|_| work.reading(|fs| fs.xattr_get(d.ino, ns, b"overlay.opaque", &mut v)).map_err(missing));
        work.changing(|fs| fs.unlink(work.root, NAME, true, cx)).map_err(missing)?;
        r?;
        if v == b"0" { Ok(()) } else { Err(EINVAL) }
    })();
    if r.is_err() { let _ = remove(); }
    told();
    r
}

/// Of `OvlFs::tmpname`.
static SEQ: AtomicU64 = AtomicU64::new(1);

/// See `OvlFs::changing`.
struct Changing<'a>(&'a Node);
impl Drop for Changing<'_> { fn drop(&mut self) { self.0.changes.fetch_add(1, Ordering::SeqCst); } }

/// Without these a copy would give rights that the original does not: the group bits of a mode with an ACL are the ACL's mask
/// (Linux `ovl_must_copy_xattr`).
fn must_copy(ns: XattrNs, name: &[u8]) -> bool {
    ns == XattrNs::Security || ns == XattrNs::System && (name == b"posix_acl_access" || name == b"posix_acl_default")
}
/// The answers for any other attribute that a file system does not have, or that the mounter may not use.
fn may_lack(e: Errno) -> bool { e == EOPNOTSUPP || e == EPERM }

impl OvlFs {
    fn ufs(&self) -> &Arc<dyn Fs> { &self.layers[0].fs }

    /// The upper layer's own caches forget the dentry `parent/name`.
    pub(crate) fn ne(&self, parent: Ino, name: &[u8]) { if let Some(n) = &self.layers[0].notify { n(parent.0, Some(name)); } }
    /// ... and the cached attributes of `ino`.
    pub(crate) fn nt(&self, ino: Ino) { if let Some(n) = &self.layers[0].notify { n(ino.0, None); } }

    /// Unique among all overlays: one that is unmounted lazily may still remove a name when the workdir is another's.
    fn tmpname(&self) -> Vec<u8> { alloc::format!("#{:x}", SEQ.fetch_add(1, Ordering::Relaxed)).into_bytes() }

    fn hold_dir<'a>(&'a self, n: &'a Node) -> R<Held<'a>> { self.waits.lock(&n.dirl) }
    fn hold_copy<'a>(&'a self, n: &'a Node) -> R<Held<'a>> { self.waits.lock(&n.cpl) }

    /// The names of `dir` change in the layers until the value is dropped. The caller holds `dirl`; before this it has done
    /// what may take long, as lookups in `dir` wait from here on.
    fn changing<'a>(&self, dir: &'a Node) -> Changing<'a> { dir.changes.fetch_add(1, Ordering::SeqCst); Changing(dir) }

    /// The name `name` of directory `dir` has changed in the layers: it now is `now` (None: gone, or for the next lookup to
    /// find). `lost`: the object it was the name of. Within `changing`.
    fn changed(&self, dino: u64, name: &[u8], now: Option<u64>, lost: Option<&Node>) {
        let key = (dino, name.to_vec());
        let mut st = self.st.lock_keyed(&key::ST);
        match now { Some(i) => { st.dents.insert(key, i); } None => { st.dents.remove(&key); } }
        if let Some(n) = lost {
            let p = n.parent.lock_keyed(&key::PARENT);
            if p.0 == dino && p.1 == name { n.gone.store(true, Ordering::SeqCst); }
        }
    }

    /// Is directory `ino` the directory `top` or below it? For a caller that holds `ren`.
    fn is_under(&self, mut ino: u64, top: u64) -> R<bool> {
        loop {
            if ino == top { return Ok(true); }
            let p = self.node(ino)?.parent.lock_keyed(&key::PARENT).0;
            if p == ino { return Ok(false); }
            ino = p;
        }
    }

    /// `work` keeps nothing it inherited from the workdir: the setgid bit would give every new object the workdir's group,
    /// a default ACL its entries (Linux `ovl_workdir_create`).
    pub(crate) fn own_work(&self) -> R<()> {
        for a in [&b"posix_acl_default"[..], b"posix_acl_access"] {
            let _ = self.layers[0].changing(|fs| fs.xattr_remove(self.workd, XattrNs::System, a)); // usually there is none
        }
        if self.layers[0].reading(|fs| fs.getattr(self.workd))?.mode & 0o7000 != 0 {
            self.ufs().setattr(self.workd, &SetAttr { mask: sa::MODE, mode: 0o700, ..SetAttr::default() }, &self.cx)?;
            self.nt(self.workd);
        }
        Ok(())
    }

    /// Remove everything below `work/work` (leftovers of an interrupted copy-up).
    pub(crate) fn clean_work(&self) {
        for (name, _, _) in Listing::read(&self.layers[0], self.workd).0.iter() { self.rm_rf(self.workd, name); }
    }

    /// `work/incompat/<feature>`: a mount that a plain one cannot take over (`volatile`) was here. Linux refuses to mount.
    pub(crate) fn work_incompat(&self) -> R<bool> {
        match self.ufs().lookup(self.workd, b"incompat", &self.cx) {
            Ok(e) if !e.attr.is_dir() => Ok(false),
            Ok(e) => { let (l, r) = Listing::read(&self.layers[0], e.ino); if l.is_empty() { r?; } Ok(!l.is_empty()) }
            Err(e) if e == ENOENT => Ok(false),
            Err(e) => Err(e),
        }
    }

    /// Delete `parent/name` of the upper fs and what is below it. The overlay itself leaves at most a directory of whiteouts in
    /// the workdir; a deeper tree is somebody else's and stays (Linux stops there too), so the recursion ends.
    pub(crate) fn rm_rf(&self, parent: Ino, name: &[u8]) { self.rm_to(parent, name, 3) }

    fn rm_to(&self, parent: Ino, name: &[u8], depth: u32) {
        let fs = self.ufs();
        let Ok(e) = fs.lookup(parent, name, &self.cx) else { return };
        if e.attr.is_dir() {
            if depth > 0 { for (c, _, _) in Listing::read(&self.layers[0], e.ino).0.iter() { self.rm_to(e.ino, c, depth - 1); } }
            let _ = fs.unlink(parent, name, true, &self.cx);
        } else {
            let _ = fs.unlink(parent, name, false, &self.cx);
        }
        // Every name removed below the upper fs's own caches is told to them: the directory's inode number may come
        // back for a new directory, which must not inherit `(dir, name)` dentries of this one.
        self.ne(parent, name); self.nt(parent); self.nt(e.ino);
    }

    /// Does `name` exist (not whited out) in a lower layer of directory `dir`?
    fn lower_has(&self, dir: Ino, name: &[u8]) -> R<bool> {
        self.again(dir.0, || {
            let stack = self.node(dir.0)?.stack.lock_keyed(&key::STACK).copies.clone();
            self.stack_has(&stack, name)
        })
    }
    fn stack_has(&self, stack: &[(u16, Ino)], name: &[u8]) -> R<bool> {
        for &(li, r) in stack {
            if li == 0 { continue; }
            match self.layers[li as usize].fs.lookup(r, name, &self.cx) {
                Ok(e) => return Ok(!self.whited(li, r, &e)),
                Err(e) if e == ENOENT => continue,
                Err(e) => return Err(e),
            }
        }
        Ok(false)
    }

    /// Publish a whiteout at `pup/name` (atomic: built in the workdir, renamed over what is there).
    fn place_whiteout(&self, pup: Ino, name: &[u8]) -> R<()> {
        let t = self.make_whiteout()?;
        self.put_whiteout(&t, pup, name)
    }
    /// A whiteout in the workdir: the part of it that needs space.
    fn make_whiteout(&self) -> R<Vec<u8>> {
        let t = self.tmpname();
        self.ufs().create(self.workd, &t, NewNode::Chr(0), 0, &self.cx)?;
        self.ne(self.workd, &t);
        Ok(t)
    }
    fn put_whiteout(&self, t: &[u8], pup: Ino, name: &[u8]) -> R<()> {
        let fs = self.ufs();
        let r = fs.rename(self.workd, t, pup, name, RenameFlags(0), &self.cx);
        if r.is_err() { let _ = fs.unlink(self.workd, t, false, &self.cx); }
        self.ne(self.workd, t); self.ne(pup, name); self.nt(pup);
        r
    }

    /// Copy the data of `src` to the upper file `dst`. The source is open meanwhile and as long as the answer is kept, and is
    /// the object that was looked up, or this is ESTALE.
    fn copy_data(&self, src: Data, dst: Ino, size: u64) -> R<Opened<'_>> {
        let (li, l) = (src.li as usize, &self.layers[src.li as usize]);
        let held = Opened { l, li, ino: src.ino, fh: l.fs.open(src.ino, 0, &self.cx)?.0 };
        src.check(&l.reading(|fs| fs.getattr(src.ino))?)?;
        let src = src.ino;
        let fs = self.ufs();
        // Reflink first where the upper fs supports it (same fs object, remap ops).
        if Arc::ptr_eq(&l.fs, fs) {
            if let Some(r) = fs.remap() {
                if self.layers[0].changing(|_| r.remap_range(src, 0, dst, 0, size, RemapFlags(RemapFlags::CLONE))).is_ok() {
                    if self.layers[0].reading(|fs| fs.getattr(dst)).map_or(false, |a| a.size == size) { return Ok(held); }
                }
            }
        }
        let (fh, _) = fs.open(dst, 1, &self.cx)?;
        // One page when a larger block cannot be had: a copy-up is slower then, it does not fail.
        let mut buf = Vec::new();
        let chunk = if buf.try_reserve_exact(CHUNK).is_ok() { CHUNK } else { 4096 };
        buf.resize(chunk, 0);
        let mut off = 0u64;
        let r = (|| -> R<()> {
            while off < size {
                if self.waits.killed() { return Err(EINTR); }
                let want = (size - off).min(chunk as u64) as usize;
                let n = l.read_open(src, held.fh, off, buf.as_mut_ptr(), want, &self.cx)?;
                if n == 0 { break; }
                // Holes stay holes: all-zero chunks are skipped (the size is set at the end).
                if buf[..n].iter().any(|&b| b != 0) {
                    let mut done = 0;
                    while done < n {
                        let w = fs.write_file(dst, fh, off + done as u64, unsafe { buf.as_ptr().add(done) }, n - done, &self.cx)?;
                        if w == 0 { return Err(EIO); }
                        done += w;
                    }
                }
                off += n as u64;
            }
            Ok(())
        })();
        self.layers[0].reading(|fs| fs.release(dst, fh));
        r?;
        if self.layers[0].reading(|fs| fs.getattr(dst))?.size != size {
            fs.setattr(dst, &SetAttr { mask: sa::SIZE, size, ..SetAttr::default() }, &self.cx)?;
        }
        Ok(held)
    }

    fn copy_xattrs(&self, li: usize, src: Ino, dst: Ino) -> R<()> {
        let src_l = &self.layers[li];
        let mut raw = Vec::new();
        match src_l.reading(|fs| fs.xattr_list(src, &mut raw)) { Ok(()) => {} Err(e) if e == EOPNOTSUPP => return Ok(()), Err(e) => return Err(e) }
        for full in raw.split(|&b| b == 0).filter(|n| !n.is_empty()) {
            if full.starts_with(b"trusted.overlay.") || full.starts_with(b"user.overlay.") { continue; }
            let Some((ns, rest)) = ns_split(full) else { continue };
            let must = must_copy(ns, rest);
            let mut v = Vec::new();
            match src_l.reading(|fs| fs.xattr_get(src, ns, rest, &mut v)) {
                Ok(_) => {}
                Err(e) if e == ENODATA || !must && may_lack(e) => continue,
                Err(e) => return Err(e),
            }
            match self.layers[0].changing(|fs| fs.xattr_set(dst, ns, rest, &v, 0)) {
                // A mounter in a user namespace may not write file capabilities here. The copy goes without: that takes rights
                // away and gives none (Linux writes them bound to the namespace, a form this kernel does not have).
                Err(e) if e == EPERM && ns == XattrNs::Security && rest == b"capability" => {}
                Err(e) if must || !may_lack(e) => return Err(e),
                _ => {}
            }
        }
        Ok(())
    }

    /// `up` is a new object of the upper layer. Its inode number may be a recycled one: the node of the previous owner (its
    /// merge stack, its parent) must not be found by it.
    fn forget_previous(&self, up: Ino) {
        let old = self.st.lock_keyed(&key::ST).nodes.remove(&self.tag(0, up));
        drop(old);
    }

    /// Give the new object `e` its owner; true when that took a chown. A mounter who may not do that gets EPERM, as on Linux
    /// (checked here: not every file system checks a direct call): the object must not stay the mounter's.
    fn give(&self, e: &Entry, uid: u32, gid: u32) -> R<bool> {
        if (e.attr.uid, e.attr.gid) == (uid, gid) { return Ok(false); }
        let own_group = uid == e.attr.uid && uid == self.cx.fsuid && self.cx.in_group(gid);
        if self.cx.caps & 1 == 0 && !own_group { return Err(EPERM); } // CAP_CHOWN
        self.ufs().setattr(e.ino, &SetAttr { mask: sa::UID | sa::GID, uid, gid, ..SetAttr::default() }, &self.cx)?;
        Ok(true)
    }

    /// Build a copy of lower object (`li`, `rino`; data in `src`) of node `n` in the workdir and publish it at `to` = (upper
    /// directory, name); returns its upper ino and whether it is a metadata-only copy. Without `to` (the object has no name any
    /// more) it stays in the workdir until the next mount.
    fn copy_object(&self, n: &Node, li: usize, rino: Ino, a: &Attr, t: &[u8], to: Option<(Ino, &[u8])>, src: Data, need: Need) -> R<(Ino, bool)> {
        let fs = self.ufs();
        let mut meta_only = false;
        let mut link = Vec::new();
        let kind = a.kind();
        let e = match kind {
            S_IFREG => fs.create(self.workd, t, NewNode::Reg, 0o600, &self.cx)?,
            S_IFDIR => fs.create(self.workd, t, NewNode::Dir, 0o700, &self.cx)?,
            S_IFLNK => {
                self.layers[li].reading(|fs| fs.readlink(rino, &mut link))?;
                fs.create(self.workd, t, NewNode::Symlink(&link), 0o777, &self.cx)?
            }
            S_IFCHR => fs.create(self.workd, t, NewNode::Chr(a.rdev), 0o600, &self.cx)?,
            S_IFBLK => fs.create(self.workd, t, NewNode::Blk(a.rdev), 0o600, &self.cx)?,
            S_IFIFO => fs.create(self.workd, t, NewNode::Fifo, 0o600, &self.cx)?,
            S_IFSOCK => fs.create(self.workd, t, NewNode::Sock, 0o600, &self.cx)?,
            _ => return Err(EIO),
        };
        self.forget_previous(e.ino);
        let r = (|| -> R<()> {
            // A file removed directly from the lower layer keeps its number until this is dropped.
            let mut held = None;
            if kind == S_IFREG && a.size > 0 && need != Need::Nothing {
                if need == Need::Meta && self.metacopy.load(Ordering::Relaxed) {
                    // An upper file system without the xattr gets a full copy.
                    meta_only = self.layers[0].changing(|fs| fs.xattr_set(e.ino, self.opaque_ns(), b"overlay.metacopy", b"", 0)).is_ok();
                }
                if meta_only { fs.setattr(e.ino, &SetAttr { mask: sa::SIZE, size: a.size, ..SetAttr::default() }, &self.cx)?; }
                else { held = Some(self.copy_data(src, e.ino, a.size)?); }
            }
            // The owner first: a chown takes the set-id bits and the file capabilities away. Then the attributes, then the mode,
            // which also has the bits that setting an ACL took.
            self.give(&e, a.uid, a.gid)?;
            self.copy_xattrs(li, rino, e.ino)?;
            if kind != S_IFLNK { fs.setattr(e.ino, &SetAttr { mask: sa::MODE, mode: a.mode & 0o7777, ..SetAttr::default() }, &self.cx)?; }
            let _ = fs.setattr(e.ino, &SetAttr { mask: sa::ATIME | sa::MTIME, atime_ns: a.atime_ns, mtime_ns: a.mtime_ns, ..SetAttr::default() }, &self.cx);
            // Nothing held an object that was not open (the metadata of a file whose data is further down among them): what was
            // read may be another one's.
            if !held.as_ref().is_some_and(|h| h.li == li && h.ino == rino) { Self::same(n, li, &self.layers[li].reading(|fs| fs.getattr(rino))?)?; }
            match to { Some((pup, name)) => fs.rename(self.workd, t, pup, name, RenameFlags(0), &self.cx), None => Ok(()) }
        })();
        if let Err(x) = r { self.rm_rf(self.workd, t); self.ne(self.workd, t); return Err(x); }
        self.ne(self.workd, t); self.nt(e.ino);
        if let Some((pup, name)) = to { self.ne(pup, name); self.nt(pup); }
        Ok((e.ino, meta_only))
    }

    /// Upper file `up` of node `n` is a metadata-only copy: give it the data `need` asks for. The xattr goes last, so after
    /// a crash, an error or a kill the file is still read from below. The caller holds `Node::cpl`.
    fn finish_data(&self, n: &Node, up: Ino, need: Need) -> R<()> {
        let src = n.stack.lock_keyed(&key::STACK).data;
        let Some(src) = src else { return Ok(()) };
        if need == Need::Meta { return Ok(()); }
        let fs = self.ufs();
        let a = self.layers[0].reading(|fs| fs.getattr(up))?;
        if need == Need::Nothing {
            fs.setattr(up, &SetAttr { mask: sa::SIZE, size: 0, ..SetAttr::default() }, &self.cx)?;
        } else {
            // What a write takes away belongs to the file: the copy has had it since its metadata was copied (Linux
            // `ovl_copy_up_meta_inode_data`).
            let mut cap = Vec::new();
            match self.layers[0].reading(|fs| fs.xattr_get(up, XattrNs::Security, b"capability", &mut cap)) {
                Ok(_) => {}
                Err(e) if e == ENODATA || e == EOPNOTSUPP => cap.clear(),
                Err(e) => return Err(e),
            }
            let mut late = fs.late_sample(up);
            self.copy_data(src, up, a.size)?;
            if !cap.is_empty() { self.layers[0].changing(|fs| fs.xattr_set(up, XattrNs::Security, b"capability", &cap, 0))?; }
            if a.mode & 0o6000 != 0 { fs.setattr(up, &SetAttr { mask: sa::MODE, mode: a.mode & 0o7777, ..SetAttr::default() }, &self.cx)?; }
            if !self.is_volatile() {
                let (fh, _) = fs.open(up, 1, &self.cx)?;
                let r = self.layers[0].reading(|fs| fs.fsync(up, fh, true));
                self.layers[0].reading(|fs| fs.release(up, fh));
                r.and(fs.late_error(up, &mut late))?;
            }
            // A link or a rename is not a change of the data.
            let _ = fs.setattr(up, &SetAttr { mask: sa::ATIME | sa::MTIME, atime_ns: a.atime_ns, mtime_ns: a.mtime_ns, ..SetAttr::default() }, &self.cx);
        }
        self.layers[0].changing(|fs| fs.xattr_remove(up, self.opaque_ns(), b"overlay.metacopy"))?;
        n.stack.lock_keyed(&key::STACK).data = None;
        self.nt(up);
        Ok(())
    }

    /// Copy node `ino` (and its parents, topmost first) up to the upper layer; returns its upper ino. The caller holds no
    /// `Node::cpl`, or `ino` is a directory and it holds that of a file. A copy that fails or whose thread is killed leaves
    /// nothing, and the next one who needs it tries again.
    pub(crate) fn copy_up(&self, ino: u64, need: Need) -> R<Ino> {
        if !self.rw { return Err(EROFS); }
        let n = self.node(ino)?;
        let (li, up) = self.top(&n);
        if li == 0 && (need == Need::Meta || n.stack.lock_keyed(&key::STACK).data.is_none()) { return Ok(up); }
        self.with_upper(ino, need, false, |_, up| Ok(up))
    }

    /// Copy node `ino` up as `copy_up` does, and run `f` on it and its upper object while it cannot lose its name: a change that
    /// has found the file by its name reaches it, as the reference to the inode sees to on Linux. `linked`: ENOENT for a file of
    /// a lower layer that has no name any more. `f` takes no lock of `lock.rs`, and
    /// runs once: what a layer has forgotten is looked up again only before it.
    pub(crate) fn with_upper<T>(&self, ino: u64, need: Need, linked: bool, f: impl FnOnce(&Node, Ino) -> R<T>) -> R<T> {
        if !self.rw { return Err(EROFS); }
        let mut f = Some(f);
        // The error of `f` itself goes out inside, so that `again` does not take it for one of the copy.
        self.again(ino, || self.upper_way(ino, need, linked, &mut f))?
    }
    fn upper_way<T>(&self, ino: u64, need: Need, linked: bool, f: &mut Option<impl FnOnce(&Node, Ino) -> R<T>>) -> R<R<T>> {
        let n = self.node(ino)?;
        loop {
            self.parents_up(ino, &n)?;
            let _named = self.hold_copy(&n)?;
            if linked && self.top(&n).0 != 0 && n.gone.load(Ordering::SeqCst) { return Err(ENOENT); }
            self.copy_one(&n, need)?;
            let (li, up) = self.top(&n);
            if li != 0 { continue; }
            self.finish_data(&n, up, need)?;
            return Ok(f.take().map_or(Err(EIO), |f| f(&n, up)));
        }
    }

    /// Copy the directories above `n` (node `ino`) up, topmost first, when it is not in the upper layer itself.
    fn parents_up(&self, ino: u64, n: &Arc<Node>) -> R<()> {
        while self.top(n).0 != 0 {
            // The highest one whose parent is in the upper layer already.
            let (mut at, mut an) = (ino, n.clone());
            loop {
                let p = an.parent.lock_keyed(&key::PARENT).0;
                if p == at { return Err(EIO); }
                let pn = self.node(p)?;
                if self.top(&pn).0 == 0 { break; }
                (at, an) = (p, pn);
            }
            if at == ino { return Ok(()); }
            let _copying = self.hold_copy(&an)?;
            self.copy_one(&an, Need::Meta)?;
        }
        Ok(())
    }

    /// Copy `n` up, unless another thread did or it was moved to a directory that is not in the upper layer. The caller holds
    /// `Node::cpl`.
    fn copy_one(&self, n: &Node, need: Need) -> R<()> {
        let (li, rino) = self.top(n);
        if li == 0 { return Ok(()); }
        // Neither changes while we hold `cpl`: who takes the name away needs it too.
        let ((pino, name), named) = { let p = n.parent.lock_keyed(&key::PARENT); (p.clone(), !n.gone.load(Ordering::SeqCst)) };
        let (pli, pup) = self.top(&*self.node(pino)?);
        if named && pli != 0 { return Ok(()); } // moved to another directory meanwhile: look again
        let a = self.layers[li].reading(|fs| fs.getattr(rino))?;
        Self::same(n, li, &a)?;
        let src = self.data_of(n);
        let t = self.tmpname();
        let (new, meta_only) = self.copy_object(n, li, rino, &a, &t, named.then_some((pup, &name[..])), src, need)?;
        let file = if a.is_dir() { Vec::new() } else { alloc::vec![(0u16, new)] };
        {
            // Both at once: who finds the new top finds where its data is.
            let mut st = n.stack.lock_keyed(&key::STACK);
            if a.is_dir() { st.copies.insert(0, (0, new)); } else { st.copies = file; }
            st.data = meta_only.then_some(src);
        }
        if !named {
            n.nameless.store(true, Ordering::SeqCst);
            *n.scrap.lock_keyed(&key::KEPT) = Some(t);
        }
        // The other names keep the lower file: this one is another file now, and shows so.
        if n.shown.load(Ordering::Relaxed) != 0 { n.shown.store(self.tag(0, new), Ordering::Relaxed); }
        Ok(())
    }

    pub(crate) fn w_setattr(&self, ino: Ino, sa: &SetAttr, cx: &Cx) -> R<Attr> {
        let need = if sa.mask & fscore::sa::SIZE == 0 { Need::Meta } else if sa.size == 0 { Need::Nothing } else { Need::Data };
        let r = self.with_upper(ino.0, need, false, |_, up| {
            // The set-id kill of a write stays the kernel's own change (Serve asks for it with this flag).
            let r = self.ufs().setattr(up, sa, &Cx { _rsvd: cx._rsvd & CX_KILLPRIV, ..self.cx });
            self.nt(up);
            r
        });
        if sa.mask & fscore::sa::SIZE != 0 { self.do_inval(ino.0, 0, 1 << 50); }
        r
    }

    pub(crate) fn w_xattr(&self, ino: Ino, f: impl FnOnce(&Arc<dyn Fs>, Ino) -> R<()>) -> R<()> {
        self.with_upper(ino.0, Need::Meta, false, |_, up| {
            let r = self.layers[0].changing(|fs| f(fs, up));
            self.nt(up);
            r
        })
    }

    /// `n` is about to lose its name. If somebody has it open by way of a lower layer, from before it was copied up, its upper
    /// object would go with the name: it is kept open until they are done. An upper layer that finds its files by path needs a
    /// name for it as long as anybody has it open: it gets one in the workdir. The caller holds `Node::cpl`.
    fn keep(&self, n: &Node) {
        let (li, up) = self.top(n);
        if li == 0 && self.layers[0].by_path && n.opens.load(Ordering::SeqCst) != 0 {
            if n.scrap.lock_keyed(&key::KEPT).is_some() { return; }
            let t = self.tmpname();
            // Where there are no hard links the open handle below has to do.
            if self.layers[0].reading(|fs| fs.getattr(up)).is_ok_and(|a| a.kind() == S_IFREG) && self.ufs().link(up, self.workd, &t, &self.cx).is_ok() {
                self.ne(self.workd, &t);
                *n.scrap.lock_keyed(&key::KEPT) = Some(t);
                return self.unscrap(n); // unless it is still open
            }
        }
        if li != 0 || n.below.load(Ordering::SeqCst) == 0 || n.kept.lock_keyed(&key::KEPT).is_some() { return; }
        if !self.layers[0].reading(|fs| fs.getattr(up)).is_ok_and(|a| a.kind() == S_IFREG) { return; }
        // Without memory for it the name goes all the same.
        let Ok((fh, _)) = self.ufs().open(up, 0, &self.cx) else { return };
        *n.kept.lock_keyed(&key::KEPT) = Some((up, fh));
        if n.below.load(Ordering::SeqCst) == 0 { self.unkeep(n); }
    }
    fn unkeep(&self, n: &Node) {
        let k = {
            let mut k = n.kept.lock_keyed(&key::KEPT);
            // Opened again since the last one was closed: it is for that one now.
            if n.below.load(Ordering::SeqCst) != 0 { return; }
            k.take()
        };
        if let Some((up, fh)) = k { self.layers[0].reading(|fs| fs.release(up, fh)); }
    }
    /// One less has, or is getting, `n` open by way of a lower layer (`Node::below`).
    pub(crate) fn below_done(&self, n: &Node) { if n.below.fetch_sub(1, Ordering::SeqCst) == 1 { self.unkeep(n); } }

    /// Take the name in the workdir away from `n`, unless it is open.
    fn unscrap(&self, n: &Node) {
        let t = {
            let mut t = n.scrap.lock_keyed(&key::KEPT);
            if n.opens.load(Ordering::SeqCst) != 0 { return; }
            t.take()
        };
        if let Some(t) = t { self.rm_rf(self.workd, &t); }
    }
    /// One less has, or is getting, `n` open (`Node::opens`).
    pub(crate) fn open_done(&self, n: &Node) { if n.opens.fetch_sub(1, Ordering::SeqCst) == 1 { self.unscrap(n); } }

    /// The path (`/a/b`, root = empty) at which the lower layers hold directory `ino`: its own redirect when it has one,
    /// else the parent's lower path plus its name.
    fn lower_path(&self, ino: u64) -> R<Vec<u8>> {
        let n = self.node(ino)?;
        let (pino, name) = n.parent.lock_keyed(&key::PARENT).clone();
        if pino == ino { return Ok(Vec::new()); }
        let (li, r) = self.top(&n);
        if self.has_upper && li == 0 {
            if let Some(rd) = self.redirect_of(r)? {
                super::redirect_path(&rd)?;
                if rd[0] == b'/' { return Ok(rd); }
                let mut p = self.lower_path(pino)?;
                p.push(b'/'); p.extend_from_slice(&rd);
                return Ok(p);
            }
        }
        let mut p = self.lower_path(pino)?;
        p.push(b'/'); p.extend_from_slice(&name);
        Ok(p)
    }

    fn dir_empty(&self, ino: u64) -> R<bool> { Ok(self.build_snapshot(ino)?.names() <= 2) }

    /// What a new object in upper directory `pup` gets (Linux `ovl_create_or_link`: `posix_acl_create` with the parent): its
    /// permission bits, and the ACLs to set on it. `mode` is the caller's (`xattr::pack_create_mode`, with the umask). Asked here
    /// because the object is made in the workdir: the upper file system sees neither the parent's default ACL nor the umask.
    fn created(&self, pup: Ino, nn: &NewNode<'_>, mode: u32) -> R<(u32, Vec<(&'static [u8], Vec<u8>)>)> {
        let mut acls = Vec::new();
        if matches!(nn, NewNode::Symlink(_)) { return Ok((0o777, acls)); }
        let mut dacl = Vec::new();
        match self.layers[0].reading(|fs| fs.xattr_get(pup, XattrNs::System, b"posix_acl_default", &mut dacl)) {
            Ok(_) => {}
            Err(e) if e == ENODATA || e == EOPNOTSUPP => dacl.clear(),
            Err(e) => return Err(e),
        }
        let (mode, umask) = xattr::unpack_create_mode(mode as u64);
        let c = xattr::acl_create(Some(&dacl), mode, umask, matches!(nn, NewNode::Dir));
        if c.access_len != 0 { acls.push((&b"posix_acl_access"[..], c.access[..c.access_len].to_vec())); }
        if c.inherit_default { acls.push((&b"posix_acl_default"[..], dacl)); }
        Ok((c.mode as u32, acls))
    }

    pub(crate) fn w_create(&self, dir: Ino, name: &[u8], nn: NewNode<'_>, mode: u32, cx: &Cx) -> R<Entry> {
        if !self.rw { return Err(EROFS); }
        if matches!(nn, NewNode::Tmpfile | NewNode::Whiteout) { return Err(EOPNOTSUPP); }
        let dn = self.node(dir.0)?;
        let _names = self.hold_dir(&dn)?;
        if dn.gone.load(Ordering::SeqCst) { return Err(ENOENT); }
        match self.lookup_nolock(dir, name, cx) { Ok(_) => return Err(EEXIST), Err(e) if e == ENOENT => {} Err(e) => return Err(e) }
        let pup = self.copy_up(dir.0, Need::Meta)?;
        let fs = self.ufs();
        let upstate = fs.lookup(pup, name, &self.cx);
        let (mode, acls) = self.created(pup, &nn, mode)?;
        let had_wh = matches!(&upstate, Ok(e) if self.whited(0, pup, e));
        let (is_dir, is_link) = (matches!(nn, NewNode::Dir), matches!(nn, NewNode::Symlink(_)));
        // In a setgid directory a new object takes the directory's group, a new directory the bit too (Linux
        // `inode_init_owner`): the upper file system sees only the workdir, which has none.
        let da = self.layers[0].reading(|fs| fs.getattr(pup))?;
        let (mut mode, mut gid) = (mode & 0o7777, cx.fsgid);
        if da.mode & 0o2000 != 0 {
            gid = da.gid;
            mode = if is_dir { mode | 0o2000 } else { cx.strip_sgid(mode, da.mode, da.gid) };
        }
        // Asked before anything is made: a lower layer may take its time.
        let opaque = is_dir && (had_wh || self.lower_has(dir, name)?);
        let t = self.tmpname();
        // The caller's file, made with the mounter's rights: no chown, so the mounter needs no CAP_CHOWN (Linux `ovl_setup_cred_for_create`).
        let e = fs.create(self.workd, &t, nn, mode, &Cx { fsuid: cx.fsuid, fsgid: gid, ..self.cx })?;
        self.forget_previous(e.ino);
        let (mut changing, mut parked, mut swapped) = (None, None, false);
        let r = (|| -> R<()> {
            let chowned = self.give(&e, cx.fsuid, gid)?; // nothing to do unless the file system chose other ids
            // A file system may make a directory without the setgid bit, and a chown clears the setid bits of a file.
            if mode & 0o6000 != 0 && !is_link && (chowned || e.attr.mode & 0o6000 != mode & 0o6000) {
                fs.setattr(e.ino, &SetAttr { mask: sa::MODE, mode: e.attr.mode & 0o1777 | mode & 0o6000, ..SetAttr::default() }, &self.cx)?;
            }
            for (acl, v) in &acls { self.layers[0].changing(|fs| fs.xattr_set(e.ino, XattrNs::System, acl, v, 0))?; }
            if opaque {
                self.layers[0].changing(|fs| fs.xattr_set(e.ino, self.opaque_ns(), b"overlay.opaque", b"y", 0))?;
            }
            changing = Some(self.changing(&dn));
            if had_wh && is_dir {
                if self.swap(self.workd, &t, pup, name)? { swapped = true; return Ok(()); }
                parked = Some(self.park(pup, name)?);
            }
            fs.rename(self.workd, &t, pup, name, RenameFlags(0), &self.cx)
        })();
        if let Err(x) = r {
            self.rm_rf(self.workd, &t); self.ne(self.workd, &t); // first: it may be what fills the disk
            if let Some(p) = parked { self.unpark(&p, pup, name); }
            self.ne(pup, name);
            return Err(x);
        }
        self.ne(self.workd, &t); self.ne(pup, name); self.nt(pup); self.nt(e.ino);
        self.changed(dir.0, name, None, None);
        drop(changing);
        if swapped { parked = Some(t); }
        if let Some(p) = parked { self.rm_rf(self.workd, &p); }
        self.lookup_nolock(dir, name, cx)
    }

    /// Exchange directory `d/n` with the whiteout or empty directory `parent/name` in one step, so that a crash cannot leave the
    /// name free for the lower layer. False: the file system cannot, and nothing changed (`park` then).
    fn swap(&self, d: Ino, n: &[u8], parent: Ino, name: &[u8]) -> R<bool> {
        match self.ufs().rename(d, n, parent, name, RenameFlags(RenameFlags::EXCHANGE), &self.cx) {
            Ok(()) => { self.ne(d, n); self.ne(parent, name); self.nt(d); self.nt(parent); Ok(true) }
            Err(e) if e == EINVAL || e == EOPNOTSUPP || e == ENOSYS => Ok(false),
            Err(e) => Err(e),
        }
    }

    /// Make room for a directory at `parent/name`: what is there, a whiteout or an empty directory, goes to the workdir under the
    /// name returned. It is removed after the change, or `unpark` puts it back: that takes no space.
    fn park(&self, parent: Ino, name: &[u8]) -> R<Vec<u8>> {
        let t = self.tmpname();
        self.ufs().rename(parent, name, self.workd, &t, RenameFlags(0), &self.cx)?;
        self.ne(parent, name); self.ne(self.workd, &t); self.nt(parent);
        Ok(t)
    }
    fn unpark(&self, t: &[u8], parent: Ino, name: &[u8]) {
        let _ = self.ufs().rename(self.workd, t, parent, name, RenameFlags(0), &self.cx);
        self.ne(parent, name); self.ne(self.workd, t); self.nt(parent);
    }

    fn lookup_nolock(&self, dir: Ino, name: &[u8], cx: &Cx) -> R<Entry> { InodeOps::lookup(self, dir, name, cx) }

    pub(crate) fn w_unlink(&self, dir: Ino, name: &[u8], rmdir: bool, cx: &Cx) -> R<()> {
        if !self.rw { return Err(EROFS); }
        let dn = self.node(dir.0)?;
        let _names = self.hold_dir(&dn)?;
        let e = self.lookup_nolock(dir, name, cx)?;
        let vn = self.node(e.ino.0)?;
        let isdir = e.attr.is_dir();
        let _inside = if isdir && rmdir { Some(self.hold_dir(&vn)?) } else { None };
        if rmdir {
            if !isdir { return Err(ENOTDIR); }
            if !self.dir_empty(e.ino.0)? { return Err(ENOTEMPTY); }
        } else if isdir { return Err(EISDIR); }
        let pup = self.copy_up(dir.0, Need::Meta)?;
        let _no_copy = self.hold_copy(&vn)?; // a copy-up under way would publish the name again
        if !isdir { self.keep(&vn); }
        let lower = self.lower_has(dir, name)?;
        let fs = self.ufs();
        let up = fs.lookup(pup, name, &self.cx);
        let upper_obj = matches!(&up, Ok(u) if !self.whited(0, pup, u));
        let _changing = self.changing(&dn);
        if upper_obj {
            if isdir {
                let t = self.tmpname();
                fs.rename(pup, name, self.workd, &t, RenameFlags(0), &self.cx)?;
                if lower {
                    if let Err(x) = self.place_whiteout(pup, name) {
                        let _ = fs.rename(self.workd, &t, pup, name, RenameFlags(0), &self.cx);
                        self.ne(self.workd, &t); self.ne(pup, name); self.nt(pup); // a lookup meanwhile saw no `name`
                        return Err(x);
                    }
                }
                self.rm_rf(self.workd, &t);
            } else if lower {
                self.place_whiteout(pup, name)?;
            } else {
                fs.unlink(pup, name, false, &self.cx)?;
            }
        } else if lower {
            self.place_whiteout(pup, name)?;
        } else {
            return Err(ENOENT);
        }
        self.ne(pup, name); self.nt(pup); self.ne(self.workd, b"#");
        if let Ok(u) = &up { self.nt(u.ino); }
        self.changed(dir.0, name, None, Some(&vn));
        Ok(())
    }

    pub(crate) fn w_link(&self, ino: Ino, dir: Ino, name: &[u8], cx: &Cx) -> R<Entry> {
        if !self.rw { return Err(EROFS); }
        let dn = self.node(dir.0)?;
        let _names = self.hold_dir(&dn)?;
        if dn.gone.load(Ordering::SeqCst) { return Err(ENOENT); }
        match self.lookup_nolock(dir, name, cx) { Ok(_) => return Err(EEXIST), Err(e) if e == ENOENT => {} Err(e) => return Err(e) }
        let sn = self.node(ino.0)?;
        let sli = self.top(&sn).0;
        if InodeOps::getattr(self, ino)?.is_dir() { return Err(EPERM); }
        if sli != 0 && sn.gone.load(Ordering::SeqCst) { return Err(ENOENT); }
        let pup = self.copy_up(dir.0, Need::Meta)?;
        self.with_upper(ino.0, Need::Data, true, |sn, up| self.link_upper(sn, up, ino, &dn, dir, pup, name))
    }

    /// The part of `w_link` for which the file keeps its name: upper object `up` of node `sn` gets the name `pup/name` too.
    fn link_upper(&self, sn: &Node, up: Ino, ino: Ino, dn: &Node, dir: Ino, pup: Ino, name: &[u8]) -> R<Entry> {
        // Without a name left there is nothing to link (Linux `vfs_link`), also when a copy of it is in the workdir.
        let scrap = sn.scrap.lock_keyed(&key::KEPT).is_some() as u32;
        if sn.nameless.load(Ordering::SeqCst) || self.layers[0].reading(|fs| fs.getattr(up))?.nlink <= scrap { return Err(ENOENT); }
        let fs = self.ufs();
        let t = self.tmpname();
        fs.link(up, self.workd, &t, &self.cx)?;
        let _changing = self.changing(dn);
        if let Err(x) = fs.rename(self.workd, &t, pup, name, RenameFlags(0), &self.cx) {
            let _ = fs.unlink(self.workd, &t, false, &self.cx);
            self.ne(self.workd, &t); self.nt(up);
            return Err(x);
        }
        self.changed(dir.0, name, Some(ino.0), None);
        self.ne(self.workd, &t); self.ne(pup, name); self.nt(pup); self.nt(up);
        let a = self.layers[0].reading(|fs| fs.getattr(up))?;
        Ok(Entry { ino, gen: Gen(a.gen), attr: a, entry_ttl_ns: TTL_FOREVER, attr_ttl_ns: TTL_FOREVER })
    }

    pub(crate) fn w_rename(&self, od: Ino, on: &[u8], nd: Ino, nn: &[u8], f: RenameFlags, cx: &Cx) -> R<()> {
        if !self.rw { return Err(EROFS); }
        if f.has(RenameFlags::EXCHANGE) || f.has(RenameFlags::WHITEOUT) { return Err(EINVAL); }
        let (odn, ndn) = (self.node(od.0)?, self.node(nd.0)?);
        let across = od != nd;
        let _tree = if across { Some(self.waits.lock(&self.ren)?) } else { None };
        // An ancestor before what is below it; two unrelated ones in any order, as `ren` admits one such pair at a time.
        let (first, second) = if across && !self.is_under(nd.0, od.0)? { (&ndn, &odn) } else { (&odn, &ndn) };
        let _names1 = self.hold_dir(first)?;
        let _names2 = if across { Some(self.hold_dir(second)?) } else { None };
        if ndn.gone.load(Ordering::SeqCst) { return Err(ENOENT); }
        let se = self.lookup_nolock(od, on, cx)?;
        let sn = self.node(se.ino.0)?;
        let isdir = se.attr.is_dir();
        if isdir && across && self.is_under(nd.0, se.ino.0)? { return Err(EINVAL); }
        let de = match self.lookup_nolock(nd, nn, cx) { Ok(d) => Some(d), Err(e) if e == ENOENT => None, Err(e) => return Err(e) };
        let tn = match &de { Some(d) => Some(self.node(d.ino.0)?), None => None };
        let mut _inside = None;
        if let (Some(d), Some(tn)) = (&de, &tn) {
            if d.ino == se.ino { return Ok(()); }
            if f.has(RenameFlags::NOREPLACE) { return Err(EEXIST); }
            if isdir {
                if !d.attr.is_dir() { return Err(ENOTDIR); }
                if across && self.is_under(od.0, d.ino.0)? { return Err(ENOTEMPTY); }
                _inside = Some(self.hold_dir(tn)?);
                if !self.dir_empty(d.ino.0)? { return Err(ENOTEMPTY); }
            } else if d.attr.is_dir() { return Err(EISDIR); }
        }
        let mut redirect: Option<Vec<u8>> = None;
        if isdir {
            // Without redirect_dir=on only a directory that exists in the upper layer alone can move; a merged or lower
            // one moves with an `overlay.redirect` naming where its lower layers hold it.
            let upper_only = { let st = sn.stack.lock_keyed(&key::STACK); st.copies.len() == 1 && st.copies[0].0 == 0 };
            if !upper_only {
                if !self.redirect_on.load(Ordering::Relaxed) { return Err(EXDEV); }
                let p = self.lower_path(se.ino.0)?;
                if p.len() > crate::MAX_PATH { return Err(EXDEV); } // no lookup would follow it
                redirect = Some(p);
            }
        }
        let spup = self.copy_up(od.0, Need::Meta)?;
        let dpup = self.copy_up(nd.0, Need::Meta)?;
        let up = if isdir { if redirect.is_some() { self.copy_up(se.ino.0, Need::Meta)? } else { self.top(&sn).1 } } else { self.copy_up(se.ino.0, Need::Data)? };
        // From here on nobody copies the object up whose name is taken over: it would publish that name again. Nor does anybody change
        // the one that moves. (No other place holds two of these: the smaller number first.)
        let source_first = de.as_ref().map_or(true, |d| se.ino.0 < d.ino.0);
        let _moves = if source_first { Some(self.hold_copy(&sn)?) } else { None };
        let _no_copy = match &tn { Some(t) => Some(self.hold_copy(t)?), None => None };
        let _moves = if source_first { _moves } else { Some(self.hold_copy(&sn)?) };
        if let (Some(t), false) = (&tn, isdir) { self.keep(t); }
        let src_lower = self.lower_has(od, on)?;
        let dst_lower = self.lower_has(nd, nn)?;
        let fs = self.ufs();
        let _changing = (self.changing(&odn), across.then(|| self.changing(&ndn)));
        // What a directory replaces: a whiteout (`Some(true)`: a device node, good at any place) or an empty directory.
        let over = match fs.lookup(dpup, nn, &self.cx) {
            Ok(d) if self.whited(0, dpup, &d) => isdir.then_some(crate::is_whiteout(&d.attr)),
            Ok(d) if d.attr.is_dir() => Some(false),
            _ => None,
        };
        if let Some(r) = &redirect { self.layers[0].changing(|fs| fs.xattr_set(up, self.opaque_ns(), b"overlay.redirect", r, 0))?; }
        else if isdir && dst_lower { self.layers[0].changing(|fs| fs.xattr_set(up, self.opaque_ns(), b"overlay.opaque", b"y", 0))?; }
        // Made before anything moves: this is what fails on a full disk.
        let mut wh = if src_lower { Some(self.make_whiteout()?) } else { None };
        let mut parked = None;
        let r = (|| -> R<bool> {
            if over.is_some() {
                if self.swap(spup, on, dpup, nn)? { return Ok(true); }
                parked = Some(self.park(dpup, nn)?);
            }
            fs.rename(spup, on, dpup, nn, RenameFlags(0), &self.cx)?;
            Ok(false)
        })();
        let swapped = match r {
            Ok(s) => s,
            Err(x) => {
                if let Some(p) = parked { self.unpark(&p, dpup, nn); }
                if let Some(w) = wh { self.rm_rf(self.workd, &w); }
                return Err(x);
            }
        };
        self.ne(spup, on); self.ne(dpup, nn); self.nt(spup); self.nt(dpup); self.nt(up);
        // It has moved. If what is left to do for the old name fails that is reported, but the names are known as they are now.
        let r = (|| -> R<()> {
            // After the exchange a whiteout is where one is needed, or does no harm.
            if swapped && over == Some(true) && src_lower { return Ok(()); }
            if swapped { match self.park(spup, on) { Ok(p) => parked = Some(p), Err(x) => return if over == Some(true) { Ok(()) } else { Err(x) } } }
            match wh.take() { Some(w) => self.put_whiteout(&w, spup, on), None => Ok(()) }
        })();
        let mut to = (nd.0, nn.to_vec());
        core::mem::swap(&mut *sn.parent.lock_keyed(&key::PARENT), &mut to);
        self.changed(od.0, on, None, None);
        self.changed(nd.0, nn, Some(se.ino.0), tn.as_deref());
        for t in [parked, wh].into_iter().flatten() { self.rm_rf(self.workd, &t); }
        r
    }
}
