//! Trait-routed mutations (filesystems whose `SuperOps::trait_mutations` is true): the generic layer
//! resolves paths and descriptors, checks permissions (skipped for `FsFeatures::NOPERM`), calls the
//! trait method and invalidates exactly what the mutation touched (never a global `bump_ns_gen`).
use super::*;

const O_ACCMODE_: u64 = 3;
const NOW: i64 = (1 << 30) - 1;
const OMIT: i64 = (1 << 30) - 2;

fn fm(v: &IView) -> xattr::FileMeta { xattr::FileMeta { mode: v.attr.mode as u16, uid: v.attr.uid, gid: v.attr.gid } }

impl Serve {
    fn fin(&self, host: &dyn Host, r: Result<i64, Wr>) -> Message {
        match r { Ok(v) => reply(v), Err(w) => self.wr(host, w) }
    }

    /// (parent node, final name) of `full`. `creating`: a bad final name is EEXIST, else EINVAL.
    fn parent_walk(&self, host: &dyn Host, full: &[u8], c: &xattr::Cred, cx: &Cx, creating: bool) -> Result<(Node, Vec<u8>), Wr> {
        let mut t = full;
        while t.len() > 1 && t.last() == Some(&b'/') { t = &t[..t.len() - 1]; }
        let cut = t.iter().rposition(|&x| x == b'/').ok_or(Wr::E(EINVAL))?;
        let name = &t[cut + 1..];
        if name.is_empty() || name == b"." || name == b".." { return Err(Wr::E(if creating { EEXIST } else { EINVAL })); }
        let name_max = if self.info.name_max == 0 { 255 } else { self.info.name_max as usize };
        if name.len() > name_max { return Err(Wr::E(ENAMETOOLONG)); }
        let pf: &[u8] = if cut == 0 { b"/" } else { &t[..cut] };
        let p = self.walk(host, rel(self.prefix, pf), pf, true, c, cx)?;
        if !p.v.attr.is_dir() { return Err(Wr::E(ENOTDIR)); }
        Ok((p, name.to_vec()))
    }

    fn dir_wx(&self, c: &xattr::Cred, p: &Node) -> Result<(), Wr> {
        if !self.mayf(c, &p.v, xattr::MAY_WRITE | xattr::MAY_EXEC) { return Err(Wr::E(EACCES)); }
        Ok(())
    }

    /// Node of a path (`pth`) or open descriptor (`!pth`) argument.
    fn target(&self, host: &dyn Host, msg: &Message, c: &xattr::Cred, cx: &Cx, pth: bool, follow: bool) -> Result<Node, Wr> {
        if pth {
            let full = host.cstr(arg(msg, 0));
            self.walk(host, rel(self.prefix, full), full, follow, c, cx)
        } else {
            let (ino, ..) = self.file_info(arg(msg, 0)).ok_or(Wr::E(EBADF))?;
            Ok(Node { ino, v: self.iview(host, ino, None, None)? })
        }
    }

    fn owner_or_root(&self, c: &xattr::Cred, n: &Node) -> Result<(), Wr> {
        if self.noperm || c.euid == 0 || c.euid == n.v.attr.uid { Ok(()) } else { Err(Wr::E(EPERM)) }
    }

    fn setattr_node(&self, host: &dyn Host, n: &Node, sa: &SetAttr, cx: &Cx) -> Result<i64, Wr> {
        let _ = host;
        let r = self.fs.setattr(Ino(n.ino), sa, cx);
        self.drop_inode(n.ino);
        r?;
        Ok(0)
    }

    pub(super) fn mutate(&self, host: &dyn Host, msg: &Message, c: &xattr::Cred, cx: &Cx) -> Option<Message> {
        let a = |n| arg(msg, n);
        let r: Result<i64, Wr> = match msg.tag {
            VFS_WRITE => return Some(self.m_write(msg, cx)),
            VFS_FSYNC => (|| {
                let (ino, _, fh, ..) = self.file_info(a(0)).ok_or(Wr::E(EBADF))?;
                self.fs.fsync(Ino(ino), fh, a(1) == 2)?;
                Ok(0)
            })(),
            VFS_FTRUNCATE => (|| {
                let (ino, dir, _, _, flags) = self.file_info(a(0)).ok_or(Wr::E(EBADF))?;
                if dir { return Err(Wr::E(EISDIR)); }
                if flags & O_ACCMODE_ == 0 { return Err(Wr::E(EINVAL)); }
                let n = Node { ino, v: self.iview(host, ino, None, None)? };
                self.setattr_node(host, &n, &SetAttr { mask: sa::SIZE, size: a(1), ..SetAttr::default() }, cx)
            })(),
            VFS_FALLOCATE => (|| {
                let (ino, dir, fh, _, flags) = self.file_info(a(0)).ok_or(Wr::E(EBADF))?;
                if dir { return Err(Wr::E(EISDIR)); }
                if flags & O_ACCMODE_ == 0 { return Err(Wr::E(EBADF)); }
                let r = self.fs.fallocate_fh(Ino(ino), fh, a(1) as u32, a(2), a(3), cx);
                self.drop_inode(ino);
                r?;
                Ok(0)
            })(),
            VFS_MKDIR => (|| {
                let full = host.cstr(a(0));
                let (p, name) = self.parent_walk(host, full, c, cx, true)?;
                self.dir_wx(c, &p)?;
                let e = self.fs.create(Ino(p.ino), &name, NewNode::Dir, a(1) as u32, cx);
                self.drop_inode(p.ino);
                let e = e?;
                self.seed(host, p.ino, &name, &e);
                Ok(0)
            })(),
            VFS_SYMLINK => (|| {
                let target = host.cstr(a(0));
                let full = host.cstr(a(1));
                if target.is_empty() { return Err(Wr::E(ENOENT)); }
                let (p, name) = self.parent_walk(host, full, c, cx, true)?;
                self.dir_wx(c, &p)?;
                let e = self.fs.create(Ino(p.ino), &name, NewNode::Symlink(target), 0o777, cx);
                self.drop_inode(p.ino);
                let e = e?;
                self.seed(host, p.ino, &name, &e);
                Ok(0)
            })(),
            VFS_LINK => (|| {
                let (of, nf) = (host.cstr(a(0)), host.cstr(a(1)));
                let src = self.walk(host, rel(self.prefix, of), of, false, c, cx)?;
                if src.v.attr.is_dir() { return Err(Wr::E(EPERM)); }
                let (p, name) = self.parent_walk(host, nf, c, cx, true)?;
                self.dir_wx(c, &p)?;
                if !self.noperm {
                    let rw = Self::may(c, &src.v, xattr::MAY_READ) && Self::may(c, &src.v, xattr::MAY_WRITE);
                    if xattr::hardlink_denied_c(&fm(&src.v), c, rw) { return Err(Wr::E(EPERM)); }
                }
                let e = self.fs.link(Ino(src.ino), Ino(p.ino), &name, cx);
                self.drop_inode(p.ino);
                self.drop_inode(src.ino);
                let e = e?;
                self.seed(host, p.ino, &name, &e);
                Ok(0)
            })(),
            VFS_UNLINK | VFS_RMDIR => (|| {
                let rmdir = msg.tag == VFS_RMDIR;
                let full = host.cstr(a(0));
                let (p, name) = self.parent_walk(host, full, c, cx, false)?;
                self.dir_wx(c, &p)?;
                let child = self.lookup_child(host, p.ino, &name, cx)?;
                let isdir = child.v.attr.is_dir();
                if rmdir && !isdir { return Err(Wr::E(ENOTDIR)); }
                if !rmdir && isdir { return Err(Wr::E(EISDIR)); }
                if !self.noperm && xattr::sticky_denies_c(&fm(&p.v), &fm(&child.v), c) { return Err(Wr::E(EPERM)); }
                let r = self.fs.unlink(Ino(p.ino), &name, rmdir, cx);
                self.inval_entry(p.ino, &name);
                self.drop_inode(p.ino);
                self.drop_inode(child.ino);
                r?;
                self.files_deleted(full);
                Ok(0)
            })(),
            VFS_RENAME => (|| {
                let (of, nf) = (host.cstr(a(0)), host.cstr(a(1)));
                let flags = a(2) as u32;
                let (op, on) = self.parent_walk(host, of, c, cx, false)?;
                let (np, nn) = self.parent_walk(host, nf, c, cx, false)?;
                self.dir_wx(c, &op)?;
                self.dir_wx(c, &np)?;
                let src = self.lookup_child(host, op.ino, &on, cx)?;
                if !self.noperm && xattr::sticky_denies_c(&fm(&op.v), &fm(&src.v), c) { return Err(Wr::E(EPERM)); }
                let dst = self.lookup_child(host, np.ino, &nn, cx).ok();
                if let Some(d) = &dst {
                    if !self.noperm && xattr::sticky_denies_c(&fm(&np.v), &fm(&d.v), c) { return Err(Wr::E(EPERM)); }
                }
                let r = self.fs.rename(Ino(op.ino), &on, Ino(np.ino), &nn, RenameFlags(flags), cx);
                self.inval_entry(op.ino, &on);
                self.inval_entry(np.ino, &nn);
                for i in [op.ino, np.ino, src.ino] { self.drop_inode(i); }
                if let Some(d) = &dst { self.drop_inode(d.ino); }
                r?;
                let ex = flags & RenameFlags::EXCHANGE != 0;
                if !ex && dst.is_some() { self.files_deleted(nf); }
                self.files_renamed(of, nf, ex);
                Ok(0)
            })(),
            VFS_CHMOD | VFS_LCHMOD | VFS_FCHMOD => (|| {
                let n = self.target(host, msg, c, cx, msg.tag != VFS_FCHMOD, msg.tag == VFS_CHMOD)?;
                self.owner_or_root(c, &n)?;
                self.setattr_node(host, &n, &SetAttr { mask: sa::MODE, mode: a(1) as u32 & 0o7777, ..SetAttr::default() }, cx)
            })(),
            VFS_CHOWN | VFS_LCHOWN | VFS_FCHOWN => (|| {
                let n = self.target(host, msg, c, cx, msg.tag != VFS_FCHOWN, msg.tag == VFS_CHOWN)?;
                let (u, g) = (a(1) as u32, a(2) as u32);
                let mut m = 0;
                if u != u32::MAX { m |= sa::UID; }
                if g != u32::MAX { m |= sa::GID; }
                if m == 0 { return Ok(0); }
                if !self.noperm && c.euid != 0 {
                    let uid_ok = u == u32::MAX || u == n.v.attr.uid;
                    let gid_ok = g == u32::MAX || c.in_group(g) || g == n.v.attr.gid;
                    if !(c.euid == n.v.attr.uid && uid_ok && gid_ok) { return Err(Wr::E(EPERM)); }
                }
                self.setattr_node(host, &n, &SetAttr { mask: m, uid: u, gid: g, ..SetAttr::default() }, cx)
            })(),
            VFS_UTIMENS | VFS_LUTIMENS | VFS_FUTIMENS => (|| {
                let n = self.target(host, msg, c, cx, msg.tag != VFS_FUTIMENS, msg.tag == VFS_UTIMENS)?;
                let explicit = a(5) & UTIMENS_EXPLICIT != 0;
                let (as_, an, ms, mn) = (a(1) as i64, a(2) as i64, a(3) as i64, a(4) as i64);
                let mut s = SetAttr::default();
                let mut set_explicit = false;
                if !explicit || an == NOW { s.mask |= sa::ATIME | sa::ATIME_NOW; }
                else if an != OMIT { s.mask |= sa::ATIME; s.atime_ns = as_.saturating_mul(1_000_000_000).saturating_add(an); set_explicit = true; }
                if !explicit || mn == NOW { s.mask |= sa::MTIME | sa::MTIME_NOW; }
                else if mn != OMIT { s.mask |= sa::MTIME; s.mtime_ns = ms.saturating_mul(1_000_000_000).saturating_add(mn); set_explicit = true; }
                if s.mask == 0 { return Ok(0); }
                if set_explicit { self.owner_or_root(c, &n)?; }
                else if !self.noperm && c.euid != 0 && c.euid != n.v.attr.uid && !Self::may(c, &n.v, xattr::MAY_WRITE) { return Err(Wr::E(EACCES)); }
                self.setattr_node(host, &n, &s, cx)
            })(),
            VFS_SETXATTR | VFS_LSETXATTR | VFS_FSETXATTR | VFS_REMOVEXATTR | VFS_LREMOVEXATTR | VFS_FREMOVEXATTR => (|| {
                let set = matches!(msg.tag, VFS_SETXATTR | VFS_LSETXATTR | VFS_FSETXATTR);
                let fform = matches!(msg.tag, VFS_FSETXATTR | VFS_FREMOVEXATTR);
                let follow = matches!(msg.tag, VFS_SETXATTR | VFS_REMOVEXATTR);
                let n = self.target(host, msg, c, cx, !fform, follow)?;
                let want = host.cstr(a(1));
                if want.len() > xattr::XATTR_NAME_MAX { return Err(Wr::E(ERANGE)); }
                let (idx, suf) = xattr::split_name(want).ok_or(Wr::E(EOPNOTSUPP))?;
                if let Err(e) = xattr::may_write_xattr(idx, &fm(&n.v), c, n.v.acl.as_ref().map(|x| &x[..])) { return Err(Wr::E(Errno(e.abs()))); }
                let (ns, name): (XattrNs, &[u8]) = match idx {
                    xattr::IDX_USER => (XattrNs::User, suf),
                    xattr::IDX_TRUSTED => (XattrNs::Trusted, suf),
                    xattr::IDX_SECURITY => (XattrNs::Security, suf),
                    xattr::IDX_ACL_ACCESS => (XattrNs::System, b"posix_acl_access"),
                    _ => (XattrNs::System, b"posix_acl_default"),
                };
                let r = if set {
                    let size = a(3) as usize;
                    if size > 1 << 16 { return Err(Wr::E(E2BIG)); }
                    let val = if size == 0 { Vec::new() } else { host.get(a(2), size).ok_or(Wr::E(EFAULT))? };
                    self.fs.xattr_set(Ino(n.ino), ns, name, &val, a(4) as u32)
                } else { self.fs.xattr_remove(Ino(n.ino), ns, name) };
                self.drop_inode(n.ino);
                r?;
                Ok(0)
            })(),
            _ => return None,
        };
        Some(self.fin(host, r))
    }

    fn m_write(&self, msg: &Message, cx: &Cx) -> Message {
        let a = |n| arg(msg, n);
        let Some((ino, dir, fh, mut pos, flags)) = self.file_info(a(0)) else { return er(EBADF) };
        if dir { return er(EISDIR); }
        if flags & O_ACCMODE_ == 0 { return er(EBADF); }
        let count = (a(2) as usize).min(1 << 24);
        if a(3) != 0 {
            match self.fs.getattr_ttl(Ino(ino)) { Ok((at, _)) => pos = at.size, Err(e) => return er(e) }
        }
        let r = self.fs.write_file(Ino(ino), fh, pos, a(1) as *const u8, count, cx);
        self.drop_inode(ino);
        match r {
            Ok(n) => { self.set_pos(a(0), pos + n as u64); reply(n as i64) }
            Err(e) => er(e),
        }
    }

    /// `open(O_CREAT)` of a missing name on a filesystem with trait mutations.
    pub(super) fn open_create(&self, host: &dyn Host, msg: &Message, c: &xattr::Cred, cx: &Cx) -> Message {
        let a = |n| arg(msg, n);
        let full = host.cstr(a(0));
        let flags = a(1);
        let r: Result<i64, Wr> = (|| {
            let (p, name) = self.parent_walk(host, full, c, cx, true)?;
            self.dir_wx(c, &p)?;
            let e = self.fs.create(Ino(p.ino), &name, NewNode::Reg, a(2) as u32, cx);
            self.drop_inode(p.ino);
            let e = e?;
            self.seed(host, p.ino, &name, &e);
            let (fh, _) = self.fs.open(e.ino, flags as u32 & !(O_CREAT as u32 | O_EXCL as u32), cx)?;
            let f = OFile { ino: e.ino.0, dir: false, pos: 0, path: full.to_vec(), fh, flags };
            let mut g = self.files.lock();
            let slot = match g.iter().position(|x| x.is_none()) {
                Some(i) => { g[i] = Some(f); i }
                None => { if g.len() >= 1 << 16 { return Err(Wr::E(Errno(24))); } g.push(Some(f)); g.len() - 1 }
            };
            Ok(slot as i64)
        })();
        self.fin(host, r)
    }

    /// Open files name the path they were opened by: a rename moves `old` and everything below it.
    fn files_renamed(&self, old: &[u8], new: &[u8], exchange: bool) {
        let moved = |p: &[u8], from: &[u8], to: &[u8]| -> Option<Vec<u8>> {
            if p == from { Some(to.to_vec()) }
            else if p.len() > from.len() && p.starts_with(from) && p[from.len()] == b'/' {
                let mut v = to.to_vec(); v.extend_from_slice(&p[from.len()..]); Some(v)
            } else { None }
        };
        for f in self.files.lock().iter_mut().flatten() {
            if let Some(v) = moved(&f.path, old, new) { f.path = v; }
            else if exchange { if let Some(v) = moved(&f.path, new, old) { f.path = v; } }
        }
    }

    /// `path` was removed: descriptors opened by it read as `<path> (deleted)`.
    fn files_deleted(&self, path: &[u8]) {
        for f in self.files.lock().iter_mut().flatten() {
            if f.path == path && !f.path.ends_with(b" (deleted)") { f.path.extend_from_slice(b" (deleted)"); }
        }
    }
}
