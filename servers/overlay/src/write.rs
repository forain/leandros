//! The write side of the overlay (lane ovl2; design-overlay.md sec. 6 and 7): copy-up through the workdir,
//! whiteout and opaque-directory creation, the namespace operations on the merged view. All mutations run under
//! `OvlFs::mu` with the mounter's credentials on the layers; objects are built in `work/work/#<seq>` and published
//! with one `rename`, so a crash leaves the upper layer consistent (stale `#<seq>` entries are removed at mount).
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::Ordering;
use spin::Mutex;

use fscore::*;

use crate::{Node, OvlFs};

const CHUNK: usize = 128 * 1024;

struct Names(Vec<(Vec<u8>, DirKind)>, u64);
impl DirSink for Names {
    fn push(&mut self, name: &[u8], _ino: Ino, kind: DirKind, next: u64, _p: Option<Entry>) -> bool {
        if name != b"." && name != b".." { self.0.push((name.to_vec(), kind)); }
        self.1 = next;
        true
    }
}

fn ns_split(full: &[u8]) -> Option<(XattrNs, &[u8])> {
    for (p, ns) in [(&b"user."[..], XattrNs::User), (&b"trusted."[..], XattrNs::Trusted), (&b"security."[..], XattrNs::Security),
                    (&b"system."[..], XattrNs::System)] {
        if let Some(rest) = full.strip_prefix(p) { return Some((ns, rest)); }
    }
    None
}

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

    fn tmpname(&self) -> Vec<u8> { alloc::format!("#{:x}", self.seq.fetch_add(1, Ordering::Relaxed)).into_bytes() }

    pub(crate) fn invalidate(&self, dir: u64, name: &[u8]) { self.st.lock().dents.remove(&(dir, name.to_vec())); }

    /// Remove everything below `work/work` (leftovers of an interrupted copy-up).
    pub(crate) fn clean_work(&self) {
        let mut n = Names(Vec::new(), 0);
        let mut cookie = 0;
        loop {
            let before = n.0.len();
            if self.ufs().readdir(self.workd, cookie, false, &mut n).is_err() { break; }
            if n.0.len() == before || n.1 == cookie { break; }
            cookie = n.1;
        }
        for (name, _) in n.0 { self.rm_rf(self.workd, &name); }
    }

    /// Delete `parent/name` of the upper fs, recursively (workdir scrap and emptied directories).
    fn rm_rf(&self, parent: Ino, name: &[u8]) {
        let fs = self.ufs();
        let Ok(e) = fs.lookup(parent, name, &self.cx) else { return };
        if e.attr.is_dir() {
            let mut n = Names(Vec::new(), 0);
            let mut cookie = 0;
            loop {
                let before = n.0.len();
                if fs.readdir(e.ino, cookie, false, &mut n).is_err() { break; }
                if n.0.len() == before || n.1 == cookie { break; }
                cookie = n.1;
            }
            for (c, _) in n.0 { self.rm_rf(e.ino, &c); }
            let _ = fs.unlink(parent, name, true, &self.cx);
        } else {
            let _ = fs.unlink(parent, name, false, &self.cx);
        }
        // Every name removed below the upper fs's own caches is told to them: the directory's inode number may come
        // back for a new directory, which must not inherit `(dir, name)` dentries of this one.
        self.ne(parent, name); self.nt(parent); self.nt(e.ino);
    }

    /// Does `name` exist (not whited out) in a lower layer of directory stack `stack`?
    fn lower_has(&self, stack: &[(u16, Ino)], name: &[u8]) -> R<bool> {
        for &(li, r) in stack {
            if li == 0 { continue; }
            match self.layers[li as usize].fs.lookup(r, name, &self.cx) {
                Ok(e) => return Ok(!self.is_wh(li, self.dir_xwh(li, r), &e)),
                Err(e) if e == ENOENT => continue,
                Err(e) => return Err(e),
            }
        }
        Ok(false)
    }

    /// Publish a whiteout at `pup/name` (atomic: built in the workdir, renamed over what is there).
    fn place_whiteout(&self, pup: Ino, name: &[u8]) -> R<()> {
        let fs = self.ufs();
        let t = self.tmpname();
        fs.create(self.workd, &t, NewNode::Chr(0), 0, &self.cx)?;
        let r = fs.rename(self.workd, &t, pup, name, RenameFlags(0), &self.cx);
        if r.is_err() { let _ = fs.unlink(self.workd, &t, false, &self.cx); }
        self.ne(self.workd, &t); self.ne(pup, name); self.nt(pup);
        r
    }

    fn copy_data(&self, li: usize, src: Ino, dst: Ino, size: u64) -> R<()> {
        let fs = self.ufs();
        // Reflink first where the upper fs supports it (same fs object, remap ops).
        if Arc::ptr_eq(&self.layers[li].fs, fs) {
            if let Some(r) = fs.remap() {
                if r.remap_range(src, 0, dst, 0, size, RemapFlags(RemapFlags::CLONE)).is_ok() {
                    if fs.getattr(dst).map_or(false, |a| a.size == size) { return Ok(()); }
                }
            }
        }
        let (fh, _) = fs.open(dst, 1, &self.cx)?;
        let mut buf = alloc::vec![0u8; CHUNK];
        let mut off = 0u64;
        let r = (|| -> R<()> {
            while off < size {
                let want = ((size - off) as usize).min(CHUNK);
                let n = self.layers[li].read_at(src, off, buf.as_mut_ptr(), want)?;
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
        fs.release(dst, fh);
        r?;
        if fs.getattr(dst)?.size != size {
            fs.setattr(dst, &SetAttr { mask: sa::SIZE, size, ..SetAttr::default() }, &self.cx)?;
        }
        Ok(())
    }

    fn copy_xattrs(&self, li: usize, src: Ino, dst: Ino) -> R<()> {
        let sfs = &self.layers[li].fs;
        let mut raw = Vec::new();
        match sfs.xattr_list(src, &mut raw) { Ok(()) => {} Err(e) if e == EOPNOTSUPP => return Ok(()), Err(e) => return Err(e) }
        for full in raw.split(|&b| b == 0).filter(|n| !n.is_empty()) {
            if full.starts_with(b"trusted.overlay.") || full.starts_with(b"user.overlay.") { continue; }
            let Some((ns, rest)) = ns_split(full) else { continue };
            let must = must_copy(ns, rest);
            let mut v = Vec::new();
            match sfs.xattr_get(src, ns, rest, &mut v) {
                Ok(_) => {}
                Err(e) if e == ENODATA || !must && may_lack(e) => continue,
                Err(e) => return Err(e),
            }
            match self.ufs().xattr_set(dst, ns, rest, &v, 0) {
                // A mounter in a user namespace may not write file capabilities here. The copy goes without: that takes rights
                // away and gives none (Linux writes them bound to the namespace, a form this kernel does not have).
                Err(e) if e == EPERM && ns == XattrNs::Security && rest == b"capability" => {}
                Err(e) if must || !may_lack(e) => return Err(e),
                _ => {}
            }
        }
        Ok(())
    }

    /// Build a copy of lower object (`li`, `rino`) in the workdir and publish it at `pup/name`; returns its upper ino.
    fn copy_object(&self, li: usize, rino: Ino, a: &Attr, pup: Ino, name: &[u8], data: bool) -> R<Ino> {
        let fs = self.ufs();
        let t = self.tmpname();
        let mut link = Vec::new();
        let kind = a.kind();
        let e = match kind {
            S_IFREG => fs.create(self.workd, &t, NewNode::Reg, 0o600, &self.cx)?,
            S_IFDIR => fs.create(self.workd, &t, NewNode::Dir, 0o700, &self.cx)?,
            S_IFLNK => {
                self.layers[li].fs.readlink(rino, &mut link)?;
                fs.create(self.workd, &t, NewNode::Symlink(&link), 0o777, &self.cx)?
            }
            S_IFCHR => fs.create(self.workd, &t, NewNode::Chr(a.rdev), 0o600, &self.cx)?,
            S_IFBLK => fs.create(self.workd, &t, NewNode::Blk(a.rdev), 0o600, &self.cx)?,
            S_IFIFO => fs.create(self.workd, &t, NewNode::Fifo, 0o600, &self.cx)?,
            S_IFSOCK => fs.create(self.workd, &t, NewNode::Sock, 0o600, &self.cx)?,
            _ => return Err(EIO),
        };
        let r = (|| -> R<()> {
            if kind == S_IFREG && data && a.size > 0 { self.copy_data(li, rino, e.ino, a.size)?; }
            self.copy_xattrs(li, rino, e.ino)?;
            // chown first (it clears the setid bits), then the mode, then the times.
            match fs.setattr(e.ino, &SetAttr { mask: sa::UID | sa::GID, uid: a.uid, gid: a.gid, ..SetAttr::default() }, &self.cx) {
                Ok(_) => {}
                Err(x) if x == EPERM => {}
                Err(x) => return Err(x),
            }
            if kind != S_IFLNK {
                fs.setattr(e.ino, &SetAttr { mask: sa::MODE, mode: a.mode & 0o7777, ..SetAttr::default() }, &self.cx)?;
            }
            let _ = fs.setattr(e.ino, &SetAttr { mask: sa::ATIME | sa::MTIME, atime_ns: a.atime_ns, mtime_ns: a.mtime_ns, ..SetAttr::default() }, &self.cx);
            fs.rename(self.workd, &t, pup, name, RenameFlags(0), &self.cx)
        })();
        if let Err(x) = r { self.rm_rf(self.workd, &t); self.ne(self.workd, &t); return Err(x); }
        self.ne(self.workd, &t); self.ne(pup, name); self.nt(pup); self.nt(e.ino);
        Ok(e.ino)
    }

    /// Copy node `ino` (and its parents) up to the upper layer; returns its upper ino. Caller holds `mu`.
    pub(crate) fn copy_up(&self, ino: u64, data: bool) -> R<Ino> {
        if !self.rw { return Err(EROFS); }
        let n = self.node(ino)?;
        let (li, rino) = self.top(&n);
        if li == 0 { return Ok(rino); }
        let (pino, name) = n.parent.lock().clone();
        if pino == ino { return Err(EIO); }
        let pup = self.copy_up(pino, false)?;
        // Another caller may have copied it up while we resolved the parent.
        let (li, rino) = self.top(&n);
        if li == 0 { return Ok(rino); }
        let a = self.layers[li].fs.getattr(rino)?;
        let new = self.copy_object(li, rino, &a, pup, &name, data)?;
        let mut st = n.stack.lock();
        if a.is_dir() { st.insert(0, (0, new)); } else { *st = alloc::vec![(0u16, new)]; }
        Ok(new)
    }

    pub(crate) fn copy_up_locked(&self, ino: u64, data: bool) -> R<Ino> {
        let _g = self.mu.lock();
        self.copy_up(ino, data)
    }

    pub(crate) fn w_setattr(&self, ino: Ino, sa: &SetAttr, _cx: &Cx) -> R<Attr> {
        if !self.rw { return Err(EROFS); }
        let _g = self.mu.lock();
        let data = !(sa.mask & fscore::sa::SIZE != 0 && sa.size == 0);
        let up = self.copy_up(ino.0, data)?;
        let r = self.ufs().setattr(up, sa, &self.cx);
        self.nt(up);
        if sa.mask & fscore::sa::SIZE != 0 { self.do_inval(ino.0, 0, 1 << 50); }
        r
    }

    pub(crate) fn w_xattr(&self, ino: Ino, f: impl FnOnce(&Arc<dyn Fs>, Ino) -> R<()>) -> R<()> {
        if !self.rw { return Err(EROFS); }
        let _g = self.mu.lock();
        let up = self.copy_up(ino.0, true)?;
        let r = f(self.ufs(), up);
        self.nt(up);
        r
    }

    /// The path (`/a/b`, root = empty) at which the lower layers hold directory `ino`: its own redirect when it has one,
    /// else the parent's lower path plus its name.
    fn lower_path(&self, ino: u64) -> R<Vec<u8>> {
        let n = self.node(ino)?;
        let (pino, name) = n.parent.lock().clone();
        if pino == ino { return Ok(Vec::new()); }
        let (li, r) = self.top(&n);
        if self.has_upper && li == 0 {
            if let Some(rd) = self.redirect_of(r) {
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

    fn dir_empty(&self, ino: u64) -> R<bool> { Ok(self.build_snapshot(ino)?.len() <= 2) }

    /// What a new object in upper directory `pup` gets (Linux `ovl_create_or_link`: `posix_acl_create` with the parent): its
    /// permission bits, and the ACLs to set on it. `mode` is the caller's (`xattr::pack_create_mode`, with the umask). Asked here
    /// because the object is made in the workdir: the upper file system sees neither the parent's default ACL nor the umask.
    fn created(&self, pup: Ino, nn: &NewNode<'_>, mode: u32) -> R<(u32, Vec<(&'static [u8], Vec<u8>)>)> {
        let mut acls = Vec::new();
        if matches!(nn, NewNode::Symlink(_)) { return Ok((0o777, acls)); }
        let mut dacl = Vec::new();
        match self.ufs().xattr_get(pup, XattrNs::System, b"posix_acl_default", &mut dacl) {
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
        let _g = self.mu.lock();
        match self.lookup_nolock(dir, name, cx) { Ok(_) => return Err(EEXIST), Err(e) if e == ENOENT => {} Err(e) => return Err(e) }
        let pup = self.copy_up(dir.0, false)?;
        let dn = self.node(dir.0)?;
        let dstack: Vec<(u16, Ino)> = dn.stack.lock().clone();
        let fs = self.ufs();
        let upstate = fs.lookup(pup, name, &self.cx);
        let (mode, acls) = self.created(pup, &nn, mode)?;
        let had_wh = matches!(&upstate, Ok(e) if self.is_wh(0, self.dir_xwh(0, pup), e));
        let is_dir = matches!(nn, NewNode::Dir);
        let t = self.tmpname();
        let e = fs.create(self.workd, &t, nn, mode & 0o7777, &self.cx)?;
        let r = (|| -> R<()> {
            if cx.fsuid != self.cx.fsuid || cx.fsgid != self.cx.fsgid {
                match fs.setattr(e.ino, &SetAttr { mask: sa::UID | sa::GID, uid: cx.fsuid, gid: cx.fsgid, ..SetAttr::default() }, &self.cx) {
                    Ok(_) => {}
                    Err(x) if x == EPERM => {}
                    Err(x) => return Err(x),
                }
            }
            for (acl, v) in &acls { fs.xattr_set(e.ino, XattrNs::System, acl, v, 0)?; }
            if is_dir && (had_wh || self.lower_has(&dstack, name)?) {
                fs.xattr_set(e.ino, self.opaque_ns(), b"overlay.opaque", b"y", 0)?;
            }
            if had_wh && is_dir { fs.unlink(pup, name, false, &self.cx)?; }
            fs.rename(self.workd, &t, pup, name, RenameFlags(0), &self.cx)
        })();
        if let Err(x) = r { self.rm_rf(self.workd, &t); self.ne(self.workd, &t); self.ne(pup, name); return Err(x); }
        self.ne(self.workd, &t); self.ne(pup, name); self.nt(pup); self.nt(e.ino);
        self.invalidate(dir.0, name);
        // A recycled upper inode number: the node of its previous owner (its merge stack, its parent) must not be reused.
        self.st.lock().nodes.remove(&self.tag(0, e.ino));
        self.lookup_nolock(dir, name, cx)
    }

    fn lookup_nolock(&self, dir: Ino, name: &[u8], cx: &Cx) -> R<Entry> { InodeOps::lookup(self, dir, name, cx) }

    pub(crate) fn w_unlink(&self, dir: Ino, name: &[u8], rmdir: bool, cx: &Cx) -> R<()> {
        if !self.rw { return Err(EROFS); }
        let _g = self.mu.lock();
        let e = self.lookup_nolock(dir, name, cx)?;
        let isdir = e.attr.is_dir();
        if rmdir {
            if !isdir { return Err(ENOTDIR); }
            if !self.dir_empty(e.ino.0)? { return Err(ENOTEMPTY); }
        } else if isdir { return Err(EISDIR); }
        let pup = self.copy_up(dir.0, false)?;
        let dn = self.node(dir.0)?;
        let dstack: Vec<(u16, Ino)> = dn.stack.lock().clone();
        let lower = self.lower_has(&dstack, name)?;
        let fs = self.ufs();
        let up = fs.lookup(pup, name, &self.cx);
        let upper_obj = matches!(&up, Ok(u) if !self.is_wh(0, self.dir_xwh(0, pup), u));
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
        self.invalidate(dir.0, name);
        Ok(())
    }

    pub(crate) fn w_link(&self, ino: Ino, dir: Ino, name: &[u8], cx: &Cx) -> R<Entry> {
        if !self.rw { return Err(EROFS); }
        let _g = self.mu.lock();
        match self.lookup_nolock(dir, name, cx) { Ok(_) => return Err(EEXIST), Err(e) if e == ENOENT => {} Err(e) => return Err(e) }
        let sn = self.node(ino.0)?;
        let (sli, sr) = self.top(&sn);
        if self.layers[sli].fs.getattr(sr)?.is_dir() { return Err(EPERM); }
        let up = self.copy_up(ino.0, true)?;
        let pup = self.copy_up(dir.0, false)?;
        let fs = self.ufs();
        let t = self.tmpname();
        fs.link(up, self.workd, &t, &self.cx)?;
        if let Err(x) = fs.rename(self.workd, &t, pup, name, RenameFlags(0), &self.cx) {
            let _ = fs.unlink(self.workd, &t, false, &self.cx);
            self.ne(self.workd, &t); self.nt(up);
            return Err(x);
        }
        {
            let mut st = self.st.lock();
            st.dents.insert((dir.0, name.to_vec()), ino.0);
        }
        self.ne(self.workd, &t); self.ne(pup, name); self.nt(pup); self.nt(up);
        let a = fs.getattr(up)?;
        Ok(Entry { ino, gen: Gen(a.gen), attr: a, entry_ttl_ns: TTL_FOREVER, attr_ttl_ns: TTL_FOREVER })
    }

    pub(crate) fn w_rename(&self, od: Ino, on: &[u8], nd: Ino, nn: &[u8], f: RenameFlags, cx: &Cx) -> R<()> {
        if !self.rw { return Err(EROFS); }
        if f.has(RenameFlags::EXCHANGE) || f.has(RenameFlags::WHITEOUT) { return Err(EINVAL); }
        let _g = self.mu.lock();
        let se = self.lookup_nolock(od, on, cx)?;
        let sn = self.node(se.ino.0)?;
        let isdir = se.attr.is_dir();
        let de = match self.lookup_nolock(nd, nn, cx) { Ok(d) => Some(d), Err(e) if e == ENOENT => None, Err(e) => return Err(e) };
        if let Some(d) = &de {
            if d.ino == se.ino { return Ok(()); }
            if f.has(RenameFlags::NOREPLACE) { return Err(EEXIST); }
            if isdir {
                if !d.attr.is_dir() { return Err(ENOTDIR); }
                if !self.dir_empty(d.ino.0)? { return Err(ENOTEMPTY); }
            } else if d.attr.is_dir() { return Err(EISDIR); }
        }
        let mut redirect: Option<Vec<u8>> = None;
        if isdir {
            // Without redirect_dir=on only a directory that exists in the upper layer alone can move; a merged or lower
            // one moves with an `overlay.redirect` naming where its lower layers hold it.
            let upper_only = { let st = sn.stack.lock(); st.len() == 1 && st[0].0 == 0 };
            if !upper_only {
                if !self.redirect_on.load(Ordering::Relaxed) { return Err(EXDEV); }
                redirect = Some(self.lower_path(se.ino.0)?);
            }
        }
        let spup = self.copy_up(od.0, false)?;
        let dpup = self.copy_up(nd.0, false)?;
        let up = if isdir { if redirect.is_some() { self.copy_up(se.ino.0, false)? } else { self.top(&sn).1 } } else { self.copy_up(se.ino.0, true)? };
        let sdstack: Vec<(u16, Ino)> = self.node(od.0)?.stack.lock().clone();
        let ddstack: Vec<(u16, Ino)> = self.node(nd.0)?.stack.lock().clone();
        let src_lower = self.lower_has(&sdstack, on)?;
        let dst_lower = self.lower_has(&ddstack, nn)?;
        let fs = self.ufs();
        if let Ok(d) = fs.lookup(dpup, nn, &self.cx) {
            if self.is_wh(0, self.dir_xwh(0, dpup), &d) {
                if isdir { fs.unlink(dpup, nn, false, &self.cx)?; self.ne(dpup, nn); self.nt(dpup); }
            } else if d.attr.is_dir() {
                let t = self.tmpname();
                fs.rename(dpup, nn, self.workd, &t, RenameFlags(0), &self.cx)?;
                self.ne(dpup, nn); self.nt(dpup);
                self.rm_rf(self.workd, &t);
            }
        }
        if let Some(r) = &redirect { fs.xattr_set(up, self.opaque_ns(), b"overlay.redirect", r, 0)?; }
        else if isdir && dst_lower { fs.xattr_set(up, self.opaque_ns(), b"overlay.opaque", b"y", 0)?; }
        fs.rename(spup, on, dpup, nn, RenameFlags(0), &self.cx)?;
        self.ne(spup, on); self.ne(dpup, nn); self.nt(spup); self.nt(dpup); self.nt(up);
        if src_lower { self.place_whiteout(spup, on)?; }
        *sn.parent.lock() = (nd.0, nn.to_vec());
        self.invalidate(od.0, on);
        self.invalidate(nd.0, nn);
        self.st.lock().dents.insert((nd.0, nn.to_vec()), se.ino.0);
        Ok(())
    }
}

#[allow(dead_code)]
fn _use(_: &Mutex<()>, _: &Node) {}
