//! Trait-routed mutations (filesystems whose `SuperOps::trait_mutations` is true): the generic layer
//! resolves paths and descriptors, checks permissions (skipped for `FsFeatures::NOPERM`), calls the
//! trait method and invalidates exactly what the mutation touched (never a global `bump_ns_gen`).
use super::*;

const O_ACCMODE_: u64 = 3;
/// End of the path of an unnamed file opened with O_EXCL: `linkat` must not name it.
pub(super) const TMPFILE_EXCL: &[u8] = b"x";
const NOW: i64 = (1 << 30) - 1;
const OMIT: i64 = (1 << 30) - 2;

/// A parent directory resolved for a name operation.
struct Pw { p: Node, name: Vec<u8>, chain: Vec<u64>, trailing: bool, dir: Vec<u8> }

/// A [`Host`] that only knows the clock: for attribute-cache lookups outside a VFS request.
struct ClockHost(u64);
impl Host for ClockHost {
    fn cred(&self, _pid: u32) -> xattr::Cred { xattr::Cred::ROOT }
    fn cstr<'a>(&self, _p: u64) -> &'a [u8] { b"" }
    fn put(&self, _dst: u64, _src: &[u8]) -> bool { false }
    fn write_stat(&self, _ptr: u64, _ino: u64, _a: &Attr) {}
    fn write_statfs(&self, _ptr: u64, _s: &StatFs) {}
    fn now_ns(&self) -> u64 { self.0 }
    fn strict_links(&self) -> bool { false }
    fn redirect(&self, _walked: &[u8], _to: &[u8]) {}
}

/// A fatal signal waits for the calling task.
#[cfg(feature = "kstore")]
fn dying() -> bool { sched::signal::fatal_signal_pending() }
#[cfg(not(feature = "kstore"))]
fn dying() -> bool { false }
pub(super) fn fm(v: &IView) -> xattr::FileMeta { xattr::FileMeta { mode: v.attr.mode as u16, uid: v.attr.uid, gid: v.attr.gid } }

/// An inode the filesystem keeps for the change that runs (see [`Serve::pin`]).
struct Pin<'a>(Option<(&'a dyn Fs, Ino)>);
impl Drop for Pin<'_> { fn drop(&mut self) { if let Some((fs, ino)) = self.0 { fs.unpin_inode(ino); must_finish(false); } } }

/// A task that is killed while it sleeps in the kernel never runs its destructors: between the two calls it is left to finish.
fn must_finish(_on: bool) {
    #[cfg(feature = "kstore")]
    if _on { sched::ksync::must_finish_begin() } else { sched::ksync::must_finish_end() }
}

impl Serve {
    /// Hold `n` while a change that names it by number runs: its number may have been freed and given to another file since the
    /// walk that found it (ESTALE). Taken right before the filesystem call, after everything that can fault or wait for the user.
    fn pin(&self, n: &Node) -> R<Pin<'_>> {
        let ino = Ino(n.ino);
        must_finish(true);
        match self.fs.pin_inode(ino, Gen(n.v.attr.gen)) {
            Ok(true) => Ok(Pin(Some((&*self.fs, ino)))),
            r => {
                must_finish(false);
                // What is cached of the number is wrong or about to be: the second walk asks the filesystem.
                if r.is_err() { self.drop_inode(n.ino); }
                r.map(|_| Pin(None))
            }
        }
    }

    fn fin(&self, host: &dyn Host, r: Result<i64, Wr>) -> Message {
        match r { Ok(v) => reply(v), Err(w) => self.wr(host, w) }
    }

    /// Parent directory of `full` and its final name. `creating`: a bad final name is EEXIST, else
    /// EINVAL. `chain` is the inode chain root..parent (empty unless asked for); `trailing`: `full` ended in `/` (the final name
    /// must then be a directory). `dir`, unless `creating`, is the parent's path in the volume without links.
    fn parent_walk(&self, host: &dyn Host, full: &[u8], c: &xattr::Cred, cx: &Cx, creating: bool) -> Result<Pw, Wr> {
        self.parent_walk_x(host, full, c, cx, creating, false)
    }
    /// `want_chain`: with the inode chain, which only a rename needs; that is the walk that keeps every directory it passed.
    fn parent_walk_x(&self, host: &dyn Host, full: &[u8], c: &xattr::Cred, cx: &Cx, creating: bool, want_chain: bool) -> Result<Pw, Wr> {
        let mut t = full;
        while t.len() > 1 && t.last() == Some(&b'/') { t = &t[..t.len() - 1]; }
        let trailing = t.len() != full.len();
        // The mount point itself (`mkdir /home` where /home is this volume): the name exists.
        if t.len() > 1 && (t == self.pfx().as_bytes() || self.by_door(t) == Some(b"")) { return Err(Wr::E(if creating { EEXIST } else { EBUSY })); }
        let cut = t.iter().rposition(|&x| x == b'/').ok_or(Wr::E(EINVAL))?;
        let name = &t[cut + 1..];
        if name.is_empty() || name == b"." || name == b".." { return Err(Wr::E(if creating { EEXIST } else { EINVAL })); }
        let name_max = if self.info.name_max == 0 { 255 } else { self.info.name_max as usize };
        if name.len() > name_max { return Err(Wr::E(ENAMETOOLONG)); }
        let pf: &[u8] = if cut == 0 { b"/" } else { &t[..cut] };
        let mut chain = Vec::new();
        let mut dir = Vec::new();
        let p = self.walk_for(host, self.rl(pf), pf, true, c, cx, want_chain.then_some(&mut chain), if creating { None } else { Some(&mut dir) }, true)?;
        if !p.v.attr.is_dir() { return Err(Wr::E(ENOTDIR)); }
        Ok(Pw { p, name: name.to_vec(), chain, trailing, dir }) // bounded: name_max above
    }

    /// EBUSY when something is mounted on the name (Linux `is_local_mountpoint`).
    /// `full`: the path that led to `w`.
    fn not_mounted_on(&self, host: &dyn Host, w: &Pw, full: &[u8]) -> Result<(), Wr> {
        let mut at = self.above(full);
        if w.dir != b"/" { at.extend_from_slice(&w.dir); }
        at.push(b'/');
        at.extend_from_slice(&w.name);
        if host.mounted_on(&at) { Err(Wr::E(EBUSY)) } else { Ok(()) }
    }

    /// Strip the set-id bits a write/truncate/fallocate by `c` must drop (Linux `file_remove_privs`),
    /// before the data operation: a SETATTR of the mode, unless the caller holds CAP_FSETID over the
    /// inode. Generic: every filesystem with trait mutations gets it.
    pub fn kill_priv(&self, host: &dyn Host, ino: u64, c: &xattr::Cred, cx: &Cx) -> R<()> {
        self.kill_priv_g(host, ino, c, cx, ModGate::None)
    }
    /// [`kill_priv`](Self::kill_priv) plus the chattr check of a modification through an open descriptor
    /// (`gate`): +i is EPERM for everything, +a for a non-append write and for resizing changes.
    pub fn kill_priv_g(&self, host: &dyn Host, ino: u64, c: &xattr::Cred, cx: &Cx, gate: ModGate) -> R<()> {
        if self.is_ro() { return Ok(()); }
        self.retry_same(&SetAttr::default(), || self.kill_priv_once(host, ino, c, cx, gate).map_err(Wr::E)).map_err(|w| match w { Wr::E(e) => e, Wr::Redirect => EIO })
    }
    fn kill_priv_once(&self, host: &dyn Host, ino: u64, c: &xattr::Cred, cx: &Cx, gate: ModGate) -> R<()> {
        let v = self.iview(host, ino)?;
        let at = v.attr.attributes;
        if at & (ATTR_IMMUTABLE | ATTR_APPEND) != 0 {
            let bad = at & ATTR_IMMUTABLE != 0 && gate != ModGate::None
                || at & ATTR_APPEND != 0 && match gate { ModGate::Write { append, pos } => !append && pos != v.attr.size, ModGate::Resize => true, _ => false };
            if bad { return Err(EPERM); }
        }
        // The file capabilities go whoever writes (Linux `security_inode_killpriv`), the set-id bits unless with CAP_FSETID.
        if v.attr.kind() == S_IFREG { self.drop_caps(ino, &SetAttr::default())?; }
        let k = xattr::setid_kill_bits_c(&fm(&v), c) as u32;
        if k == 0 { return Ok(()); }
        let kcx = Cx { _rsvd: cx._rsvd | crate::types::CX_KILLPRIV, ..*cx };
        let r = self.fs.setattr(Ino(ino), &self.checked(SetAttr { mask: sa::MODE, mode: (v.attr.mode & 0o7777) & !k, ..SetAttr::default() }, &v), &kcx);
        self.drop_inode(ino);
        r.map(|_| ())
    }
    /// Remove the file capabilities of `ino`, which the caller holds (an open file, or `pin`): the one rule for a write, a
    /// truncate and a change of owner on every filesystem with trait mutations. An inode seen without any is remembered, so
    /// that the next write does not ask the filesystem (Linux S_NOSEC); not on a remote one, whose server changes them unseen.
    /// `seen`: only while the inode is as in that (`SetAttr::if_same`), else EAGAIN.
    fn drop_caps(&self, ino: u64, seen: &SetAttr) -> R<()> {
        if self.nocap.has(ino) { return Ok(()); }
        let g = self.nocap.gen(ino);
        match self.fs.xattr_get(Ino(ino), XattrNs::Security, b"capability", &mut Vec::new()) {
            Ok(_) => {
                let r = self.fs.xattr_change(Ino(ino), XattrNs::Security, b"capability", None, 0, seen);
                self.drop_inode(ino);
                match r { Err(e) if e != ENODATA => Err(e), _ => Ok(()) }
            }
            Err(e) => {
                if (e == ENODATA || e == EOPNOTSUPP) && !self.info.features.has(FsFeatures::REMOTE) { self.nocap.put(ino, g); }
                Ok(())
            }
        }
    }
    /// [`kill_priv`](Self::kill_priv) for callers without a `Host` (the direct data path); `now_ns`
    /// is the monotonic clock for the attribute cache.
    pub fn kill_priv_at(&self, ino: u64, c: &xattr::Cred, cx: &Cx, now_ns: u64) -> R<()> {
        self.kill_priv(&ClockHost(now_ns), ino, c, cx)
    }
    /// [`kill_priv_at`](Self::kill_priv_at) for a write: the chattr check with the write's `append` fact.
    pub fn kill_priv_at_w(&self, ino: u64, c: &xattr::Cred, cx: &Cx, now_ns: u64, append: bool, pos: u64) -> R<()> {
        self.kill_priv_g(&ClockHost(now_ns), ino, c, cx, ModGate::Write { append, pos })
    }
    /// Can files of this volume share blocks (FICLONE)?
    pub fn can_remap(&self) -> bool { self.fs.remap().is_some() }
    pub fn is_dir_file(&self, fid: u64) -> bool { self.file_info(fid).is_some_and(|f| f.1) }
    /// `FS_IMMUTABLE_FL | FS_APPEND_FL` bits (0x10 / 0x20) of the inode behind open file `fid`; 0 when unknown.
    pub fn iflags_of_file(&self, fid: u64, now_ns: u64) -> u32 {
        let Some((ino, ..)) = self.file_info(fid) else { return 0 };
        let Ok(v) = self.iview(&ClockHost(now_ns), ino) else { return 0 };
        (if v.attr.attributes & ATTR_IMMUTABLE != 0 { 0x10 } else { 0 }) | (if v.attr.attributes & ATTR_APPEND != 0 { 0x20 } else { 0 })
    }

    /// Linux `filename_create` then `may_create`: search on the parent, the existence probe (EEXIST), then
    /// write + search on the parent. The order is observable (`mkdir /usr` as a user is "File exists").
    fn create_gate(&self, host: &dyn Host, c: &xattr::Cred, cx: &Cx, p: &Node, name: &[u8]) -> Result<(), Wr> {
        if !self.mayf(c, &p.v, xattr::MAY_EXEC) { return Err(Wr::E(EACCES)); }
        match self.lookup_child(host, p.ino, name, cx) {
            Ok(_) => return Err(Wr::E(EEXIST)),
            Err(e) if e == ENOENT => {}
            Err(e) => return Err(Wr::E(e)),
        }
        self.dir_wx(c, p)
    }

    /// What `msg`, a change by path, finds on a read-only mount: Linux looks its names up before it asks whether the mount can be
    /// written, so a name that is there already is EEXIST (`mkdir -p` relies on it) and a path that leads nowhere is ENOENT.
    pub(super) fn refused_ro(&self, host: &dyn Host, msg: &Message, c: &xattr::Cred, cx: &Cx) -> Message {
        let r = (|| -> Result<(), Wr> {
            let follow = matches!(msg.tag, VFS_CHMOD | VFS_CHOWN | VFS_UTIMENS | VFS_SETXATTR | VFS_REMOVEXATTR | VFS_TRUNCATE);
            match msg.tag {
                VFS_MKDIR | VFS_MKNOD | VFS_SYMLINK | VFS_LINK => {
                    let new = host.cstr(arg(msg, matches!(msg.tag, VFS_SYMLINK | VFS_LINK) as usize));
                    let Pw { p, name, .. } = self.parent_walk(host, new, c, cx, true)?;
                    if !self.mayf(c, &p.v, xattr::MAY_EXEC) { return Err(Wr::E(EACCES)); }
                    match self.lookup_child(host, p.ino, &name, cx) { Ok(_) => Err(Wr::E(EEXIST)), Err(e) if e == ENOENT => Ok(()), Err(e) => Err(Wr::E(e)) }
                }
                _ => self.target(host, msg, c, cx, true, follow).map(|_| ()),
            }
        })();
        match r { Ok(()) => er(EROFS), Err(w) => self.wr(host, w) }
    }

    fn dir_wx(&self, c: &xattr::Cred, p: &Node) -> Result<(), Wr> {
        if !self.mayf(c, &p.v, xattr::MAY_WRITE | xattr::MAY_EXEC) { return Err(Wr::E(EACCES)); }
        Ok(())
    }

    /// Node of a path (`pth`) or open descriptor (`!pth`) argument.
    fn target(&self, host: &dyn Host, msg: &Message, c: &xattr::Cred, cx: &Cx, pth: bool, follow: bool) -> Result<Node, Wr> {
        if pth {
            let full = host.cstr(arg(msg, 0));
            self.walk(host, self.rl(full), full, follow, c, cx)
        } else {
            let (ino, ..) = self.file_info(arg(msg, 0)).ok_or(Wr::E(EBADF))?;
            Ok(Node { ino, v: self.iview(host, ino)? })
        }
    }

    /// The owner, or CAP_FOWNER over the inode in the caller's user namespace (Linux `inode_owner_or_capable`).
    fn owner_or_root(&self, c: &xattr::Cred, n: &Node) -> Result<(), Wr> {
        if self.noperm || c.euid == n.v.attr.uid || c.cap_inode(xattr::CAP_FOWNER, n.v.attr.uid, n.v.attr.gid) { Ok(()) } else { Err(Wr::E(EPERM)) }
    }

    /// `sa`, to be made only while the inode is as in `v`, by which the caller's rights were checked. A FUSE server cannot do
    /// that: it gets the plain change.
    fn checked(&self, sa: SetAttr, v: &IView) -> SetAttr {
        if self.info.features.has(FsFeatures::REMOTE) { sa } else { sa.if_same(&v.attr) }
    }
    /// Is `n` still what the sender of `msg` checked the rights for ([`put_seen`])?
    fn as_seen(msg: &Message, n: &Node) -> Result<(), Wr> {
        if seen(msg).same(n.v.attr.uid, n.v.attr.gid, n.v.attr.mode) { Ok(()) } else { Err(Wr::E(EAGAIN)) }
    }
    /// Look, check and change again when a [`checked`](Self::checked) change came too late.
    /// A caller that checked the rights itself (`seen`) is told instead.
    fn retry_same<T>(&self, seen: &SetAttr, f: impl Fn() -> Result<T, Wr>) -> Result<T, Wr> {
        let mut left = if seen.mask != 0 || self.info.features.has(FsFeatures::REMOTE) { 0 } else { 1000 };
        loop {
            match f() {
                Err(Wr::E(EAGAIN)) if dying() => return Err(Wr::E(Errno(4))), // EINTR: nobody sees it
                Err(Wr::E(EAGAIN)) if left > 0 => left -= 1,
                r => return r,
            }
        }
    }

    /// The file handle of an open-descriptor argument (not of a path, `pth`).
    fn fh_arg(&self, msg: &Message, pth: bool) -> Option<Fh> { if pth { None } else { self.file_info(arg(msg, 0)).map(|t| t.2) } }
    fn chmod_node(&self, host: &dyn Host, n: &Node, fh: Option<Fh>, mode: u32, c: &xattr::Cred, cx: &Cx) -> Result<i64, Wr> {
        self.owner_or_root(c, n)?;
        // S_ISGID needs membership of the file's group (or CAP_FSETID).
        let mode = xattr::chmod_filter_mode_c(c, &fm(&n.v), mode & 0o7777);
        self.setattr_node_fh(host, n, fh, &self.checked(SetAttr { mask: sa::MODE, mode, ..SetAttr::default() }, &n.v), cx)
    }
    /// `u32::MAX` leaves the owner or the group.
    fn chown_node(&self, host: &dyn Host, n: &Node, fh: Option<Fh>, (u, g): (u32, u32), c: &xattr::Cred, cx: &Cx) -> Result<i64, Wr> {
        let mut m = 0;
        if u != u32::MAX { m |= sa::UID; }
        if g != u32::MAX { m |= sa::GID; }
        if m != 0 && !self.noperm && !c.cap_inode(xattr::CAP_CHOWN, n.v.attr.uid, n.v.attr.gid) {
            let uid_ok = u == u32::MAX || u == n.v.attr.uid;
            let gid_ok = g == u32::MAX || c.in_group(g) || g == n.v.attr.gid;
            if !(c.euid == n.v.attr.uid && uid_ok && gid_ok) { return Err(Wr::E(EPERM)); }
        }
        // chown drops S_ISUID, and S_ISGID when group-executable (Linux chown_common), on non-directories. One that names
        // no owner and no group too, for those who may change the mode; anyone else gets EPERM when there are such bits.
        let mut mode = 0;
        let mut kcx = *cx;
        if !n.v.attr.is_dir() {
            let cur = n.v.attr.mode & 0o7777;
            let mut k = cur & 0o4000;
            if cur & 0o2010 == 0o2010 { k |= 0o2000; }
            if m == 0 {
                let r = self.owner_or_root(c, n);
                if r.is_err() { return if k != 0 { r.map(|_| 0) } else { Ok(0) }; }
                if n.v.attr.attributes & (ATTR_IMMUTABLE | ATTR_APPEND) != 0 { return if k != 0 { Err(Wr::E(EPERM)) } else { Ok(0) }; }
                // (only the bits, from the mode the file has by then)
                kcx._rsvd |= crate::types::CX_KILLPRIV;
            }
            if k != 0 { m |= sa::MODE; mode = cur & !k; }
            // The file capabilities go too, and first: a failure in between leaves the old owner without them, never
            // the new one with them (Linux `notify_change`).
            if !self.nocap.has(n.ino) {
                let _pin = self.pin(n)?;
                self.drop_caps(n.ino, &self.checked(SetAttr::default(), &n.v))?;
            }
        }
        if m == 0 { return Ok(0); }
        self.setattr_node_fh(host, n, fh, &self.checked(SetAttr { mask: m, mode, uid: u, gid: g, ..SetAttr::default() }, &n.v), &kcx)
    }
    /// fchmod (`Ok`) or fchown (`Err`) by `pid` of the FIFO whose open was answered with `payload`. None: the inode is gone.
    pub fn fifo_change(&self, host: &dyn Host, payload: u64, pid: u32, to: Result<u32, (u32, u32)>) -> Option<i64> {
        match self.fifo_node(host, payload) { Ok(Some(_)) => {} Ok(None) => return None, Err(e) => return Some(e.neg()) }
        let Some(_ch) = self.changing() else { return Some(EROFS.neg()) };
        let c = host.cred(pid);
        let cx = super::mkcx(pid, &c);
        Some(match self.retry_same(&SetAttr::default(), || {
            let n = self.fifo_node(host, payload)?.ok_or(Wr::E(ESTALE))?;
            match to { Ok(mode) => self.chmod_node(host, &n, None, mode, &c, &cx), Err(own) => self.chown_node(host, &n, None, own, &c, &cx) }
        }) {
            Ok(v) => v,
            Err(Wr::E(e)) if e == ESTALE => return None, // gone meanwhile
            Err(Wr::E(e)) => e.neg(),
            Err(Wr::Redirect) => EIO.neg(),
        })
    }

    /// `setattr_node` for a path (`pth`) or open-descriptor argument: the descriptor's handle goes along (FUSE FATTR_FH).
    fn setattr_node_arg(&self, host: &dyn Host, msg: &Message, pth: bool, n: &Node, sa: &SetAttr, cx: &Cx) -> Result<i64, Wr> {
        self.setattr_node_fh(host, n, self.fh_arg(msg, pth), sa, cx)
    }
    fn setattr_node_fh(&self, host: &dyn Host, n: &Node, fh: Option<Fh>, sa: &SetAttr, cx: &Cx) -> Result<i64, Wr> {
        let _ = host;
        // (an open descriptor holds its inode)
        let pin = match fh { Some(_) => Pin(None), None => self.pin(n)? };
        let r = match fh { Some(h) => self.fs.setattr_fh(Ino(n.ino), h, sa, cx), None => self.fs.setattr(Ino(n.ino), sa, cx) };
        drop(pin);
        self.drop_inode(n.ino);
        r?;
        Ok(0)
    }

    /// The mode an inode with `at` keeps when `c` sets its access ACL: set-gid goes unless the caller is in the file's group or has
    /// CAP_FSETID over it (Linux `posix_acl_update_mode`; whether the group may execute does not matter).
    fn acl_mode(&self, at: &Attr, c: &xattr::Cred) -> u32 {
        let cur = at.mode & 0o7777;
        if self.noperm { return cur; }
        xattr::chmod_filter_mode_c(c, &xattr::FileMeta { mode: at.mode as u16, uid: at.uid, gid: at.gid }, cur)
    }
    /// After an access ACL was set by `c`: the same for a filesystem that does not do it with the ACL (`sa::ACL_SGID`: an overlay
    /// over a path, an older module); for the others there is nothing left to do. The mode is read again: the ACL just changed it.
    /// A remote filesystem's server decides that itself.
    fn acl_drop_sgid(&self, n: &Node, c: &xattr::Cred, cx: &Cx) -> R<()> {
        if self.info.features.has(FsFeatures::REMOTE) || self.noperm { return Ok(()); }
        // It repeats by itself: the ACL is set, and a second try of the whole call would find it there (XATTR_CREATE).
        for _ in 0..1000 {
            let at = self.fs.getattr(Ino(n.ino))?;
            // Given away since: a chown has its own rule for the bit, and the caller has no say any more.
            if at.uid != n.v.attr.uid { return Ok(()); }
            let cur = at.mode & 0o7777;
            let mode = self.acl_mode(&at, c);
            if mode == cur { return Ok(()); }
            // (as the caller: who may set the ACL may change the mode, and `CX_KILLPRIV` keeps set-gid without group execute)
            match self.fs.setattr(Ino(n.ino), &SetAttr { mask: sa::MODE, mode, ..SetAttr::default() }.if_same(&at), cx) {
                Err(e) if e == EAGAIN => if dying() { return Err(Errno(4)); }, // EINTR: nobody sees it
                r => return r.map(|_| ()),
            }
        }
        Err(EBUSY) // not EAGAIN: that would start the whole call again
    }

    pub(super) fn mutate(&self, host: &dyn Host, msg: &Message, c: &xattr::Cred, cx: &Cx) -> Option<Message> {
        let again = self.again(1);
        loop {
            let m = self.mutate_once(host, msg, c, cx)?;
            // A file was gone between the walk and the change: the path is walked again, as on Linux.
            let by_path = || matches!(msg.tag, VFS_MKDIR | VFS_MKNOD | VFS_SYMLINK | VFS_LINK | VFS_UNLINK | VFS_RMDIR | VFS_RENAME | VFS_CHMOD | VFS_LCHMOD
                | VFS_CHOWN | VFS_LCHOWN | VFS_UTIMENS | VFS_LUTIMENS | VFS_SETXATTR | VFS_LSETXATTR | VFS_REMOVEXATTR | VFS_LREMOVEXATTR | VFS_TRUNCATE);
            if !is_stale(&m) || !by_path() || !self.retry(&again) { return Some(m); }
        }
    }
    fn mutate_once(&self, host: &dyn Host, msg: &Message, c: &xattr::Cred, cx: &Cx) -> Option<Message> {
        let a = |n| arg(msg, n);
        let cut = core::cell::Cell::new(0u64);
        let r: Result<i64, Wr> = match msg.tag {
            VFS_WRITE | VFS_PWRITE => return Some(self.m_write(host, msg, c, cx)),
            // sync(2) (kind 0, no arguments) and syncfs(2): the whole mount, not the file with id 0. A REMOTE mount (FUSE) keeps its own
            // sync handlers and the old message semantics.
            VFS_FSYNC if (a(1) == FSYNC_KIND_SYNC || a(1) == FSYNC_KIND_SYNCFS)
                && (!self.info.features.has(FsFeatures::REMOTE) || self.info.features.has(FsFeatures::OWN_SYNC)) => (|| { self.sync_msg(msg)?; Ok(0) })(),
            VFS_FSYNC => (|| {
                self.fsync_msg(a(0), a(1) == 2)?;
                Ok(0)
            })(),
            VFS_FTRUNCATE => (|| {
                let (ino, dir, fh, _, flags) = self.file_info(a(0)).ok_or(Wr::E(EBADF))?;
                if dir { return Err(Wr::E(EISDIR)); }
                if !can_write(flags) { return Err(Wr::E(EINVAL)); }
                let n = Node { ino, v: self.iview(host, ino)? };
                self.kill_priv_g(host, ino, c, cx, ModGate::Resize)?;
                self.setattr_node_fh(host, &n, Some(fh), &SetAttr { mask: sa::SIZE, size: a(1), ..SetAttr::default() }, cx)
            })(),
            VFS_TRUNCATE => (|| {
                let n = self.target(host, msg, c, cx, true, true)?;
                match n.v.attr.kind() { S_IFREG => {} S_IFDIR => return Err(Wr::E(EISDIR)), _ => return Err(Wr::E(EINVAL)) }
                if !self.mayf(c, &n.v, xattr::MAY_WRITE) { return Err(Wr::E(EACCES)); }
                if self.noperm { self.fs.may_truncate(Ino(n.ino), cx).map_err(Wr::E)?; }
                // A running program is not written to (Linux get_write_access).
                if crate::textbusy::busy(self.text_key_of(n.ino, n.v.attr.gen)) { return Err(Wr::E(Errno(26))); }
                if a(1) > n.v.attr.size && a(1) > a(2) { return Err(Wr::E(EFBIG)); }
                let _pin = self.pin(&n)?;
                self.kill_priv_g(host, n.ino, c, cx, ModGate::Resize)?;
                cut.set(n.ino);
                self.setattr_node_fh(host, &n, None, &SetAttr { mask: sa::SIZE, size: a(1), ..SetAttr::default() }, cx)
            })(),
            VFS_FALLOCATE => (|| {
                let (ino, dir, fh, _, flags) = self.file_info(a(0)).ok_or(Wr::E(EBADF))?;
                if dir { return Err(Wr::E(EISDIR)); }
                if !can_write(flags) { return Err(Wr::E(EBADF)); }
                let g = if a(1) & !1 != 0 { ModGate::Resize } else { ModGate::Extend };
                self.kill_priv_g(host, ino, c, cx, g)?;
                let r = self.fs.fallocate_fh(Ino(ino), fh, a(1) as u32, a(2), a(3), cx);
                self.drop_inode(ino);
                r?;
                Ok(0)
            })(),
            VFS_COPY_RANGE => (|| {
                let (ino_i, dir_i, fh_i, _, fl_i) = self.file_info(a(0)).ok_or(Wr::E(EBADF))?;
                let (ino_o, dir_o, fh_o, _, fl_o) = self.file_info(a(2)).ok_or(Wr::E(EBADF))?;
                if dir_i || dir_o { return Err(Wr::E(EISDIR)); }
                if matches!(a(6), 2 | 3) {
                    // a dedupe: nothing that a file shows changes, so whoever could write to it may ask (Linux allow_file_dedupe)
                    let m = self.fs.remap().ok_or(Wr::E(EOPNOTSUPP))?;
                    if fl_i & 1 != 0 { return Err(Wr::E(EINVAL)); }
                    if a(6) == 2 && !can_write(fl_o) {
                        let v = self.iview(host, ino_o)?;
                        if c.euid != v.attr.uid && !self.mayf(c, &v, xattr::MAY_WRITE) { return Err(Wr::E(EPERM)); }
                    }
                    return Ok(m.remap_range(Ino(ino_i), a(1), Ino(ino_o), a(3), a(4), crate::types::RemapFlags(crate::types::RemapFlags::DEDUPE))? as i64);
                }
                if fl_i & 1 != 0 || !can_write(fl_o) || fl_o & 0o2000 != 0 { return Err(Wr::E(EBADF)); }
                let clone = if a(6) == 1 { Some(self.fs.remap().ok_or(Wr::E(EOPNOTSUPP))?) } else { None };
                // what is refused leaves the set-ID bits
                if let Some(m) = clone { m.remap_check(Ino(ino_i), a(1), Ino(ino_o), a(3), a(4))?; }
                self.kill_priv_g(host, ino_o, c, cx, ModGate::Write { append: false, pos: a(3) })?;
                let r = match clone {
                    Some(m) => m.remap_range(Ino(ino_i), a(1), Ino(ino_o), a(3), a(4), crate::types::RemapFlags(crate::types::RemapFlags::CLONE)),
                    None => self.fs.copy_file_range(Ino(ino_i), fh_i, a(1), Ino(ino_o), fh_o, a(3), a(4), cx),
                };
                self.drop_inode(ino_o);
                Ok(r? as i64)
            })(),
            VFS_MKDIR => (|| {
                let full = host.cstr(a(0));
                let Pw { p, name, .. } = self.parent_walk(host, full, c, cx, true)?;
                self.create_gate(host, c, cx, &p, &name)?;
                let (sq, iq, ep) = self.seed_pre(p.ino, &name);
                let g0 = self.ig_now(p.ino);
                let pin = self.pin(&p)?;
                let e = self.fs.create_x(Ino(p.ino), &name, NewNode::Dir, a(1) as u32, cx);
                drop(pin);
                self.name_made(host, p.ino, &name, g0, (sq, iq, ep), e.as_ref().ok().and_then(|r| r.1.dir), e.as_ref().ok().map(|r| &r.0));
                e?;
                Ok(0)
            })(),
            VFS_MKNOD => (|| {
                // (path, packed mode|umask, S_IFMT >> 12, dev): FIFO, socket node, device node, regular file.
                let full = host.cstr(a(0));
                let (ft, dev) = ((a(2) as u32) << 12, a(3));
                let Pw { p, name, trailing, .. } = self.parent_walk(host, full, c, cx, true)?;
                if trailing { return Err(Wr::E(ENOENT)); }
                self.create_gate(host, c, cx, &p, &name)?;
                let nn = match ft {
                    S_IFREG => NewNode::Reg, S_IFIFO => NewNode::Fifo, S_IFSOCK => NewNode::Sock,
                    S_IFCHR if dev as u32 == 0 => NewNode::Whiteout,
                    S_IFCHR => NewNode::Chr(dev), S_IFBLK => NewNode::Blk(dev),
                    _ => return Err(Wr::E(EINVAL)),
                };
                // Device nodes need CAP_MKNOD (27); the whiteout 0:0 is exempt (Linux vfs_mknod).
                if matches!(nn, NewNode::Chr(_) | NewNode::Blk(_)) && !self.noperm && c.caps >> 27 & 1 == 0 { return Err(Wr::E(EPERM)); }
                let (sq, iq, ep) = self.seed_pre(p.ino, &name);
                let g0 = self.ig_now(p.ino);
                let pin = self.pin(&p)?;
                let e = self.fs.create_x(Ino(p.ino), &name, nn, a(1) as u32, cx);
                drop(pin);
                self.name_made(host, p.ino, &name, g0, (sq, iq, ep), e.as_ref().ok().and_then(|r| r.1.dir), e.as_ref().ok().map(|r| &r.0));
                e?;
                Ok(0)
            })(),
            VFS_SYMLINK => (|| {
                // A copy: these bytes are the caller's, and the filesystem reads them while the directory is pinned.
                let target = host.cstr(a(0)).to_vec();
                let full = host.cstr(a(1));
                if target.is_empty() { return Err(Wr::E(ENOENT)); }
                let Pw { p, name, trailing, .. } = self.parent_walk(host, full, c, cx, true)?;
                if trailing { return Err(Wr::E(ENOENT)); }
                self.create_gate(host, c, cx, &p, &name)?;
                let (sq, iq, ep) = self.seed_pre(p.ino, &name);
                let g0 = self.ig_now(p.ino);
                let pin = self.pin(&p)?;
                let e = self.fs.create_x(Ino(p.ino), &name, NewNode::Symlink(&target), 0o777, cx);
                drop(pin);
                self.name_made(host, p.ino, &name, g0, (sq, iq, ep), e.as_ref().ok().and_then(|r| r.1.dir), e.as_ref().ok().map(|r| &r.0));
                e?;
                Ok(0)
            })(),
            VFS_LINK => (|| {
                let (of, nf) = (host.cstr(a(0)), host.cstr(a(1)));
                if self.prefix_of(of) != self.prefix_of(nf) { return Err(Wr::E(Errno(18))); } // EXDEV: two mounts of the volume
                // a(2): the open file (+ 1) that is linked, whatever `of` leads to by now. a(3): named by the number alone
                // (AT_EMPTY_PATH), which is for who opened it, or with CAP_DAC_READ_SEARCH in the opener's user namespace.
                let held = match a(2) {
                    0 => None,
                    f => {
                        let (ino, p, by) = self.files.lock(f - 1).get(f as usize - 1).and_then(|f| f.as_ref()).map(|f| (f.ino, f.path.clone(), (f.by.uid, f.by.gid, f.by.ns))).ok_or(Wr::E(EBADF))?;
                        if a(3) != 0 && by != (cx.fsuid, cx.fsgid, cx.userns) && !host.capable_in(cx.pid, by.2, xattr::CAP_DAC_READ_SEARCH) { return Err(Wr::E(ENOENT)); }
                        Some((ino, p))
                    }
                };
                // An unnamed file is reached in this way only: whoever knows what its descriptor reports as path has no right to it by that.
                let tmpf = held.clone().filter(|(ino, p)| unnamed_path(*ino, p));
                let excl = tmpf.as_ref().is_some_and(|(_, p)| p.ends_with(TMPFILE_EXCL));
                let src = match &held {
                    Some((ino, _)) => {
                        let ino = *ino;
                        let n = Node { ino, v: self.iview(host, ino)? };
                        // Its last name is gone.
                        if tmpf.is_none() && n.v.attr.nlink == 0 { return Err(Wr::E(ENOENT)); }
                        n
                    }
                    None => self.walk_for(host, self.rl(of), of, false, c, cx, None, None, true)?,
                };
                if src.v.attr.is_dir() { return Err(Wr::E(EPERM)); }
                let Pw { p, name, trailing, .. } = self.parent_walk(host, nf, c, cx, true)?;
                if trailing { return Err(Wr::E(ENOENT)); }
                self.create_gate(host, c, cx, &p, &name)?;
                // fs.protected_hardlinks holds whoever does the permission checking; without kernel
                // permission checks the caller is taken to be allowed to open the source read-write.
                let rw = self.noperm || (Self::may(c, &src.v, xattr::MAY_READ) && Self::may(c, &src.v, xattr::MAY_WRITE));
                if xattr::hardlink_denied_c(&fm(&src.v), c, rw) { return Err(Wr::E(EPERM)); }
                // Opened with O_TMPFILE|O_EXCL: the file never gets a name.
                if excl { return Err(Wr::E(ENOENT)); }
                let (sq, _, ep) = self.seed_pre(p.ino, &name);
                let (g0, gs) = (self.ig_now(p.ino), self.ig_now(src.ino));
                let pin = (self.pin(&src)?, self.pin(&p)?);
                let e = self.fs.link_x(Ino(src.ino), Ino(p.ino), &name, cx);
                drop(pin);
                self.names_change(|| {
                    self.post_inode_nc(host, p.ino, g0, ep, e.as_ref().ok().and_then(|r| r.1.dir));
                    self.post_inode_nc(host, src.ino, gs, ep, e.as_ref().ok().filter(|r| r.1.dir.is_some()).map(|r| r.0.attr));
                    if let Ok((e, _)) = &e { self.seed_nc(host, p.ino, &name, e, self.seed_exp(sq, 2, 0), ep, Ia::Pre(self.link_ig(gs, p.ino, src.ino))); }
                });
                e?;
                if let Some((_, tp)) = &tmpf {
                    // The descriptor now names the file.
                    let nfull = normalize(nf);
                    self.files.each_mut(|f| { if f.ino == src.ino && &f.path == tp { f.path = nfull.clone(); } });
                }
                Ok(0)
            })(),
            VFS_UNLINK | VFS_RMDIR => (|| {
                let rmdir = msg.tag == VFS_RMDIR;
                let full = host.cstr(a(0));
                let w = self.parent_walk(host, full, c, cx, false)?;
                let Pw { p, name, trailing, .. } = &w;
                let _names = self.hold_names(host, p, p)?;
                // Look the name up (needs search permission on the parent) before the write check:
                // a missing name is ENOENT even in a directory the caller cannot modify.
                if !self.mayf(c, &p.v, xattr::MAY_EXEC) { return Err(Wr::E(EACCES)); }
                let child = self.lookup_child(host, p.ino, name, cx)?;
                self.dir_wx(c, p)?;
                let isdir = child.v.attr.is_dir();
                if rmdir && !isdir { return Err(Wr::E(ENOTDIR)); }
                if !rmdir && isdir { return Err(Wr::E(EISDIR)); }
                if *trailing && !isdir { return Err(Wr::E(ENOTDIR)); }
                if xattr::sticky_denies_c(&fm(&p.v), &fm(&child.v), c) { return Err(Wr::E(EPERM)); }
                self.not_mounted_on(host, &w, full)?;
                let (was, ep) = (self.gone_tk(p.ino, name), self.epoch());
                let (g0, gc) = (self.ig_now(p.ino), self.ig_now(child.ino));
                let pin = self.pin(p)?;
                let r = self.fs.unlink_x(Ino(p.ino), name, rmdir, cx);
                drop(pin);
                self.names_change(|| {
                    self.inval_entry_in(p.ino, name);
                    self.post_inode_nc(host, p.ino, g0, ep, r.as_ref().ok().and_then(|x| x.dir));
                    // The filesystem unlinked by name, without our lookup's lock: a concurrent rename may have put another inode
                    // there. Its attributes belong to that inode, never to `child`: publish only a matching number.
                    let vic = r.as_ref().ok().and_then(|x| x.victim).filter(|(i, _)| *i == child.ino).map(|(_, a)| a);
                    self.post_inode_nc(host, child.ino, gc, ep, vic);
                    // The name is gone: leave a negative dentry (the next lookup of it, a create's own, needs no
                    // filesystem call), unless any other invalidation or a create ran meanwhile (our three moved the counter by 3).
                    // The check is made under the bucket lock (dput_locked), so a create of the name that seeded between
                    // our check and our insert cannot be overwritten by the negative.
                    if r.is_ok() { self.dput_gone(host, p.ino, name, was, Self::exp(host, self.neg_ttl()), ep); }
                });
                r?;
                self.files_deleted(full);
                if !rmdir && self.text_runs(&child) { self.text_moved(full, None, false); }
                Ok(0)
            })(),
            VFS_RENAME => (|| {
                let (of, nf) = (host.cstr(a(0)), host.cstr(a(1)));
                if self.prefix_of(of) != self.prefix_of(nf) { return Err(Wr::E(Errno(18))); } // EXDEV: two mounts of the volume
                let flags = a(2) as u32;
                let (nore, ex) = (flags & RenameFlags::NOREPLACE != 0, flags & RenameFlags::EXCHANGE != 0);
                if flags & !(RenameFlags::NOREPLACE | RenameFlags::EXCHANGE | RenameFlags::WHITEOUT) != 0 || (nore && ex) || (flags & RenameFlags::WHITEOUT != 0 && ex) { return Err(Wr::E(EINVAL)); }
                // RENAME_WHITEOUT needs no CAP_MKNOD (Linux >= 5.8 exempts the 0:0 whiteout).
                let ow = self.parent_walk_x(host, of, c, cx, false, true)?;
                let nw = self.parent_walk_x(host, nf, c, cx, false, true)?;
                let (op, on, np, nn) = (&ow.p, &ow.name, &nw.p, &nw.name);
                let _names = self.hold_names(host, op, np)?;
                if !self.mayf(c, &op.v, xattr::MAY_EXEC) || !self.mayf(c, &np.v, xattr::MAY_EXEC) { return Err(Wr::E(EACCES)); }
                let src = self.lookup_child(host, op.ino, on, cx)?;
                let dst = match self.lookup_child(host, np.ino, nn, cx) {
                    // Another spelling of the source itself (no hard links there): the name changes its case, nothing is replaced.
                    Ok(d) if d.ino == src.ino && !ex && (on != nn || op.ino != np.ino) && self.info.features.has(FsFeatures::CASEFOLD) => None,
                    Ok(d) => Some(d),
                    Err(e) if e == ENOENT => None,
                    Err(e) => return Err(e.into()),
                };
                if host.watched() {
                    let id = |n: &Node| (n.ino, n.v.attr.kind());
                    if !host.renames(id(&src), dst.as_ref().map(id)) { return Err(Wr::E(Errno(4100))); }
                }
                self.dir_wx(c, op)?;
                self.dir_wx(c, np)?;
                let sdir = src.v.attr.is_dir();
                if !sdir && (ow.trailing || (nw.trailing && !ex)) { return Err(Wr::E(ENOTDIR)); }
                match &dst {
                    None if ex => return Err(Wr::E(ENOENT)),
                    Some(d) if ex && nw.trailing && !d.v.attr.is_dir() => return Err(Wr::E(ENOTDIR)),
                    Some(_) if nore => return Err(Wr::E(EEXIST)),
                    Some(d) if !ex => {
                        let ddir = d.v.attr.is_dir();
                        if sdir && !ddir { return Err(Wr::E(ENOTDIR)); }
                        if !sdir && ddir { return Err(Wr::E(EISDIR)); }
                        // Two names of one file: nothing to do.
                        if d.ino == src.ino && !sdir { return Ok(0); }
                    }
                    _ => {}
                }
                // A directory cannot move below itself; and the target cannot be an ancestor of the source.
                if sdir && nw.chain.contains(&src.ino) { return Err(Wr::E(EINVAL)); }
                if let Some(d) = &dst {
                    if d.v.attr.is_dir() {
                        if ex && nw.chain.contains(&src.ino) { return Err(Wr::E(EINVAL)); }
                        if ow.chain.contains(&d.ino) { return Err(Wr::E(if ex { EINVAL } else { ENOTEMPTY })); }
                    }
                }
                // Each file against the directory it leaves, not the one it moves into (Linux `may_delete`).
                if xattr::sticky_denies_c(&fm(&op.v), &fm(&src.v), c) { return Err(Wr::E(EPERM)); }
                if let Some(d) = &dst {
                    if xattr::sticky_denies_c(&fm(&np.v), &fm(&d.v), c) { return Err(Wr::E(EPERM)); }
                }
                // Moving a directory to another parent rewrites its `..`: it needs write permission itself.
                if op.ino != np.ino {
                    if sdir && !self.mayf(c, &src.v, xattr::MAY_WRITE) { return Err(Wr::E(EACCES)); }
                    if ex { if let Some(d) = &dst { if d.v.attr.is_dir() && !self.mayf(c, &d.v, xattr::MAY_WRITE) { return Err(Wr::E(EACCES)); } } }
                }
                self.not_mounted_on(host, &ow, of)?;
                self.not_mounted_on(host, &nw, nf)?;
                let (go, gn, ep) = (self.ig_now(op.ino), self.ig_now(np.ino), self.epoch());
                let pin = (self.pin(op)?, self.pin(np)?);
                let r = self.fs.rename_x(Ino(op.ino), on, Ino(np.ino), nn, RenameFlags(flags), cx);
                drop(pin);
                let pa = r.as_ref().ok().copied().unwrap_or(crate::PostAttrs::NONE);
                self.names_change(|| {
                    self.inval_entry_in(op.ino, on);
                    self.inval_entry_in(np.ino, nn);
                    self.post_inode_nc(host, op.ino, go, ep, pa.dir);
                    if np.ino != op.ino { self.post_inode_nc(host, np.ino, gn, ep, pa.dir2); }
                    self.drop_inode_in(src.ino);
                    if let Some(d) = &dst { self.drop_inode_in(d.ino); }
                });
                r?;
                if !ex && dst.is_some() { self.files_deleted(nf); }
                if !ex && dst.as_ref().map_or(false, |d| self.text_runs(d)) { self.text_moved(nf, None, false); }
                if sdir || self.text_runs(&src) || (ex && dst.as_ref().map_or(false, |d| d.v.attr.is_dir() || self.text_runs(d))) {
                    self.text_moved(of, Some(nf), ex);
                }
                self.files_renamed(of, nf, ex, sdir || (ex && dst.as_ref().map_or(false, |d| d.v.attr.is_dir())));
                // Descriptors of devices are not files of this table.
                let other = dst.as_ref().filter(|_| ex);
                if [Some(&src), other].into_iter().flatten().any(|n| matches!(n.v.attr.kind(), S_IFDIR | S_IFCHR | S_IFBLK)) {
                    host.dev_renamed(self.port.load(Relaxed), [src.ino, other.map_or(0, |d| d.ino)], of, nf, ex);
                }
                Ok(0)
            })(),
            VFS_CHMOD | VFS_LCHMOD | VFS_FCHMOD => self.retry_same(&seen(msg), || {
                let n = self.target(host, msg, c, cx, msg.tag != VFS_FCHMOD, msg.tag == VFS_CHMOD)?;
                if msg.tag != VFS_FCHMOD { Self::as_seen(msg, &n)?; }
                if msg.tag == VFS_LCHMOD && n.v.attr.kind() == S_IFLNK { return Err(Wr::E(EOPNOTSUPP)); }
                self.chmod_node(host, &n, self.fh_arg(msg, msg.tag != VFS_FCHMOD), a(1) as u32, c, cx)
            }),
            VFS_CHOWN | VFS_LCHOWN | VFS_FCHOWN => self.retry_same(&seen(msg), || {
                let n = self.target(host, msg, c, cx, msg.tag != VFS_FCHOWN, msg.tag == VFS_CHOWN)?;
                if msg.tag != VFS_FCHOWN { Self::as_seen(msg, &n)?; }
                self.chown_node(host, &n, self.fh_arg(msg, msg.tag != VFS_FCHOWN), (a(1) as u32, a(2) as u32), c, cx)
            }),
            VFS_UTIMENS | VFS_LUTIMENS | VFS_FUTIMENS => self.retry_same(&seen(msg), || {
                let n = self.target(host, msg, c, cx, msg.tag != VFS_FUTIMENS, msg.tag == VFS_UTIMENS)?;
                if msg.tag != VFS_FUTIMENS { Self::as_seen(msg, &n)?; }
                let explicit = a(5) & UTIMENS_EXPLICIT != 0;
                let (as_, an, ms, mn) = (a(1) as i64, a(2) as i64, a(3) as i64, a(4) as i64);
                if explicit {
                    let bad = |x: i64| x != NOW && x != OMIT && !(0..1_000_000_000).contains(&x);
                    if bad(an) || bad(mn) { return Err(Wr::E(EINVAL)); }
                }
                let mut s = SetAttr::default();
                // Only "both now" goes by write permission; every other pair needs the owner (Linux `vfs_utimes`).
                let set_explicit = explicit && (an, mn) != (NOW, NOW);
                if !explicit || an == NOW { s.mask |= sa::ATIME | sa::ATIME_NOW; }
                else if an != OMIT { s.mask |= sa::ATIME; s.atime_ns = as_.saturating_mul(1_000_000_000).saturating_add(an); }
                if !explicit || mn == NOW { s.mask |= sa::MTIME | sa::MTIME_NOW; }
                else if mn != OMIT { s.mask |= sa::MTIME; s.mtime_ns = ms.saturating_mul(1_000_000_000).saturating_add(mn); }
                if s.mask == 0 { return Ok(0); }
                if set_explicit { self.owner_or_root(c, &n)?; }
                else if !self.noperm && c.euid != n.v.attr.uid && !c.cap_inode(xattr::CAP_FOWNER, n.v.attr.uid, n.v.attr.gid) && !Self::may(c, &n.v, xattr::MAY_WRITE) { return Err(Wr::E(EACCES)); }
                self.setattr_node_arg(host, msg, msg.tag != VFS_FUTIMENS, &n, &self.checked(s, &n.v), cx)
            }),
            VFS_SETXATTR | VFS_LSETXATTR | VFS_FSETXATTR | VFS_REMOVEXATTR | VFS_LREMOVEXATTR | VFS_FREMOVEXATTR => self.retry_same(&seen(msg), || {
                let set = matches!(msg.tag, VFS_SETXATTR | VFS_LSETXATTR | VFS_FSETXATTR);
                let fform = matches!(msg.tag, VFS_FSETXATTR | VFS_FREMOVEXATTR);
                let follow = matches!(msg.tag, VFS_SETXATTR | VFS_REMOVEXATTR);
                let n = self.target(host, msg, c, cx, !fform, follow)?;
                if !fform { Self::as_seen(msg, &n)?; }
                let now = self.checked(SetAttr::default(), &n.v);
                let want = host.cstr(a(1));
                if want.len() > xattr::XATTR_NAME_MAX { return Err(Wr::E(ERANGE)); }
                let want = want.to_vec(); // (read again while the inode is pinned)
                let (idx, suf) = xattr::split_name(&want).ok_or(Wr::E(EOPNOTSUPP))?;
                if let Err(e) = xattr::may_write_xattr(idx, &fm(&n.v), c, n.v.acl.as_ref().map(|x| &x[..])) { return Err(Wr::E(Errno(e.abs()))); }
                let (ns, name): (XattrNs, &[u8]) = match idx {
                    xattr::IDX_USER => (XattrNs::User, suf),
                    xattr::IDX_TRUSTED => (XattrNs::Trusted, suf),
                    xattr::IDX_SECURITY => (XattrNs::Security, suf),
                    xattr::IDX_ACL_ACCESS => (XattrNs::System, b"posix_acl_access"),
                    _ => (XattrNs::System, b"posix_acl_default"),
                };
                let acl = matches!(idx, xattr::IDX_ACL_ACCESS | xattr::IDX_ACL_DEFAULT);
                let r = if set {
                    let size = a(3) as usize;
                    if size > 1 << 16 { return Err(Wr::E(E2BIG)); }
                    if a(4) & !3 != 0 { return Err(Wr::E(EINVAL)); }
                    let mut val = if size == 0 { Vec::new() } else { host.get_errno(a(2), size).map_err(Wr::E)? };
                    if acl {
                        if val.is_empty() { // an empty ACL value removes it
                            let pin = self.pin(&n)?;
                            let r = self.fs.xattr_change(Ino(n.ino), ns, name, None, 0, &now);
                            drop(pin);
                            self.drop_inode(n.ino);
                            return match r { Err(e) if e == ENODATA || e == EOPNOTSUPP => Ok(0), r => r.map(|_| 0).map_err(Wr::from) };
                        }
                        xattr::acl_validate(&val).map_err(|e| Wr::E(Errno(e.abs())))?;
                        let mut kb = [0u8; xattr::ACL_INHERIT_MAX];
                        let k = xattr::acl_to_kernel(c.acl_view(), &val, &mut kb).map_err(|e| Wr::E(Errno(e.abs())))?;
                        val = kb[..k].to_vec();
                    }
                    let _pin = self.pin(&n)?;
                    if ns == XattrNs::Security { self.nocap.forget(n.ino); }
                    let mut now = now;
                    if idx == xattr::IDX_ACL_ACCESS && now.mask & sa::IF_SAME != 0 && self.acl_mode(&n.v.attr, c) != n.v.attr.mode & 0o7777 { now.mask |= sa::ACL_SGID; }
                    let r = self.fs.xattr_change(Ino(n.ino), ns, name, Some(&val), a(4) as u32, &now);
                    if ns == XattrNs::Security { self.nocap.forget(n.ino); }
                    if r.is_ok() && idx == xattr::IDX_ACL_ACCESS { self.acl_drop_sgid(&n, c, cx) } else { r }
                } else {
                    let _pin = self.pin(&n)?;
                    self.fs.xattr_change(Ino(n.ino), ns, name, None, 0, &now)
                };
                self.drop_inode(n.ino);
                r?;
                Ok(0)
            }),
            _ => return None,
        };
        let mut m = self.fin(host, r);
        if msg.tag == VFS_TRUNCATE { m.data[8..16].copy_from_slice(&cut.get().to_le_bytes()); }
        Some(m)
    }

    /// `VFS_WRITE [fid, buf, count, append]`, or `VFS_PWRITE [fid, buf, count, offset, append]`, which leaves the position.
    fn m_write(&self, host: &dyn Host, msg: &Message, c: &xattr::Cred, cx: &Cx) -> Message {
        let a = |n| arg(msg, n);
        let Some((ino, dir, fh, pos, flags)) = self.file_info(a(0)) else { return er(EBADF) };
        if dir { return er(EISDIR); }
        if !can_write(flags) { return er(EBADF); }
        let at = (msg.tag == VFS_PWRITE).then(|| a(3));
        let (pos, append) = (at.unwrap_or(pos), a(if at.is_some() { 4 } else { 3 }) != 0);
        let count = a(2) as usize;
        if count > 0 {
            let g = ModGate::Write { append: append || flags & 0o2000 != 0, pos };
            if let Err(e) = self.kill_priv_g(host, ino, c, cx, g) { return er(e); }
        }
        let r = self.write_pieces(ino, fh, a(1) as *const u8, count, pos, append, flags & 0o40000 != 0, cx);
        self.drop_inode(ino);
        match r {
            Ok((n, end)) => { if at.is_none() { self.set_pos(a(0), end); } reply(n as i64) }
            Err(e) => er(e),
        }
    }

    /// `open(O_CREAT)` of a missing name on a filesystem with trait mutations. `Ok(None)` from the
    /// creation (EEXIST without O_EXCL: the name appeared behind our back) re-runs the open.
    /// `open(dir, O_TMPFILE | O_RDWR/O_WRONLY)`: an unnamed inode (nlink 0) opened for writing. It reads in
    /// the open-file table as `<dir>/#tmpfile:<ino>`, which is no name: the file is reached through the descriptor only.
    /// `linkat` of that descriptor (AT_EMPTY_PATH or /proc/self/fd/N) names it (`VFS_LINK` above). With O_EXCL the path ends
    /// in [`TMPFILE_EXCL`] and `linkat` is ENOENT.
    pub(super) fn open_tmpfile(&self, host: &dyn Host, msg: &Message, full: &[u8], c: &xattr::Cred, cx: &Cx) -> Message {
        let again = self.again(0);
        loop {
            let r = self.tmpfile_in(|| self.walk_for(host, self.rl(full), full, true, c, cx, None, None, true), full.to_vec(), arg(msg, 1), arg(msg, 2) as u32, c, cx); // bounded: PATH_MAX
            match r {
                Err(Wr::E(e)) if e == ESTALE && self.retry(&again) => {}
                Ok(v) => return reply(v),
                Err(w) => return self.wr(host, w),
            }
        }
    }
    /// The same in the directory `dir`, which is called `path`.
    pub(super) fn tmpfile_in(&self, dir: impl FnOnce() -> Result<Node, Wr>, mut path: Vec<u8>, flags: u64, mode: u32, c: &xattr::Cred, cx: &Cx) -> Result<i64, Wr> {
        // Mode 3 passes, as on Linux: it asks for write permission.
        if flags & O_ACCMODE_ == 0 { return Err(Wr::E(EINVAL)); }
        let Some(_ch) = self.changing() else { return Err(Wr::E(EROFS)) };
        if !self.fs.trait_mutations() { return Err(Wr::E(EOPNOTSUPP)); }
        let d = dir()?;
        if !d.v.attr.is_dir() { return Err(Wr::E(ENOTDIR)); }
        self.dir_wx(c, &d)?;
        let pin = self.pin(&d)?;
        let e = self.fs.create(Ino(d.ino), b"", NewNode::Tmpfile, mode, cx);
        drop(pin);
        let e = e?;
        let of = flags & !(0o20000000 | 0o200000 | O_CREAT | O_EXCL | O_TRUNC);
        let (fh, ofl) = match self.fs.open(e.ino, of as u32, cx) { Ok(x) => x, Err(er) => return Err(Wr::E(er)) };
        while path.len() > 1 && path.last() == Some(&b'/') { path.pop(); }
        if path.last() != Some(&b'/') { path.push(b'/'); }
        path.extend_from_slice(alloc::format!("#tmpfile:{}", e.ino.0).as_bytes());
        if flags & O_EXCL != 0 { path.extend_from_slice(TMPFILE_EXCL); }
        let f = OFile { listed: false, held: None, ino: e.ino.0, dir: false, pos: 0, path, fh, flags: of, oflags: ofl.0, sbseq: self.maps.sb.sample(), wbseq: 0, by: By::new(cx), share: None };
        match self.add_file(f) {
            Ok(slot) => Ok(slot as i64),
            Err(er) => { self.fs.release(e.ino, fh); Err(Wr::E(er)) }
        }
    }

    /// The open-file slot of the unnamed file `ino` in the directory `dir` that the file system has just made and opened
    /// (`fh`) for `cx`. After an error that open is still the caller's.
    pub fn adopt_unnamed(&self, dir: &str, ino: Ino, fh: Fh, flags: u64, cx: &Cx) -> Result<u64, Errno> {
        const MARK: &[u8] = b"/#tmpfile:"; // `unnamed_path`
        let (mut num, mut at, mut v) = ([0u8; 20], 20, ino.0);
        loop { at -= 1; num[at] = b'0' + (v % 10) as u8; v /= 10; if v == 0 { break; } }
        let mut path = Vec::new();
        path.try_reserve_exact(dir.len() + MARK.len() + 20 - at).map_err(|_| ENOMEM)?;
        for part in [dir.as_bytes(), MARK, &num[at..]] { path.extend_from_slice(part); }
        let of = flags & !(0o20000000 | 0o200000 | O_CREAT | O_EXCL | O_TRUNC);
        self.add_file(OFile { listed: false, held: None, ino: ino.0, dir: false, pos: 0, path, fh, flags: of, oflags: 0, sbseq: self.maps.sb.sample(), wbseq: 0, by: By::new(cx), share: None })
            .map(|slot| slot as u64)
    }

    /// May `c` make an unnamed file in `d` with an open of `flags`? In the order of `tmpfile_in`.
    pub(super) fn tmpfile_may(&self, d: &Node, flags: u64, c: &xattr::Cred) -> Result<(), Wr> {
        if flags & O_ACCMODE_ == 0 { return Err(Wr::E(EINVAL)); }
        if self.changing().is_none() { return Err(Wr::E(EROFS)); }
        if !self.fs.trait_mutations() { return Err(Wr::E(EOPNOTSUPP)); }
        if !d.v.attr.is_dir() { return Err(Wr::E(ENOTDIR)); }
        self.dir_wx(c, d)?;
        Ok(())
    }

    pub(super) fn open_create(&self, host: &dyn Host, msg: &Message, full: &[u8], c: &xattr::Cred, cx: &Cx, budget: u32) -> Message {
        let a = |n| arg(msg, n);
        let flags = a(1);
        // O_CREAT through a dangling symlink creates its target; O_CREAT|O_EXCL and O_NOFOLLOW never follow one.
        let follow = flags & O_NOFOLLOW == 0 && flags & (O_CREAT | O_EXCL) != (O_CREAT | O_EXCL);
        let mut target: Option<Vec<u8>> = None;
        // The directory or the link was gone at the next step, and nothing is made yet.
        let lost = core::cell::Cell::new(false);
        let made = core::cell::Cell::new(false);
        let again = self.again(0);
        let mut once = || -> Result<Option<i64>, Wr> {
            let _ch = self.changing().ok_or(Wr::E(EROFS))?;
            let Pw { p, name, trailing, .. } = self.parent_walk(host, full, c, cx, true)?;
            if trailing { return Err(Wr::E(EISDIR)); }
            // (The walk that came here has left the name in the cache as missing, unless it is a link.)
            if follow && budget > 0 && !self.known_missing(host, p.ino, &name) {
                if let Ok(l) = self.lookup_child(host, p.ino, &name, cx) {
                    if l.v.attr.kind() == S_IFLNK {
                        let mut t = Vec::new();
                        self.link_target(&l, &mut t).inspect_err(|e| lost.set(*e == ESTALE))?;
                        if t.first() == Some(&b'/') { host.redirect(&normalize(full), &t); return Err(Wr::Redirect); }
                        let mut nf = full[..full.len() - name.len()].to_vec();
                        nf.extend_from_slice(&t);
                        target = Some(nf);
                        return Ok(None);
                    }
                }
            }
            self.dir_wx(c, &p)?;
            let (sq, iq, ep) = self.seed_pre(p.ino, &name);
            let g0 = self.ig_now(p.ino);
            let pin = match self.pin(&p) {
                Err(e) if e == ESTALE && self.stale_tries() > 0 => { lost.set(true); return Err(Wr::E(e)); }
                Err(e) if e == ESTALE && budget > 0 => return Ok(None),
                r => r?,
            };
            let res = self.fs.create_open_x(Ino(p.ino), &name, a(2) as u32, flags as u32, cx);
            drop(pin);
            self.name_made(host, p.ino, &name, g0, (sq, iq, ep), res.as_ref().ok().and_then(|r| r.2.dir), res.as_ref().ok().map(|r| &r.0));
            made.set(res.is_ok());
            let (e, h) = match res.map(|(e, h, _)| (e, h)) {
                Err(er) if er == EEXIST => {
                    self.inval_entry(p.ino, &name);
                    if flags & O_EXCL == 0 && budget > 0 { return Ok(None); }
                    return Err(Wr::E(er));
                }
                x => x?,
            };
            let (fh, ofl) = match h {
                Some(h) => h,
                // (the new name may be removed already, and its number another file's)
                None => match self.fs.open_gen(e.ino, flags as u32 & !(O_CREAT as u32 | O_EXCL as u32), Some(e.attr.gen), cx) {
                    Err(er) if er == ESTALE && flags & O_EXCL == 0 && budget > 0 => { self.inval_entry(p.ino, &name); return Ok(None); }
                    // With O_EXCL the caller wants a file of its own: another one is made (Linux opens the removed one, which it holds).
                    Err(er) if er == ESTALE && self.stale_tries() > 0 => { self.inval_entry(p.ino, &name); lost.set(true); return Err(Wr::E(er)); }
                    r => r?,
                },
            };
            let f = OFile { listed: false, held: None, ino: e.ino.0, dir: false, pos: 0, path: full.to_vec(), fh, flags, oflags: ofl.0, sbseq: self.maps.sb.sample(), wbseq: self.wb_sample(e.ino.0), by: By::new(cx), share: None };
            match self.add_file(f) {
                Ok(slot) => Ok(Some(slot as i64)),
                Err(er) => { self.fs.release(e.ino, fh); Err(Wr::E(er)) }
            }
        };
        let r = loop {
            let r = once();
            // (A remote file system's node may be forgotten at any step up to the request that makes the file.)
            let lost = lost.take() || self.stale_tries() == 0 && !made.get() && matches!(&r, Err(Wr::E(e)) if *e == ESTALE);
            if !lost || !self.retry(&again) { break r; }
        };
        match r {
            Ok(Some(v)) => {
                if a(3) != 0 {
                    let mut canon = Vec::new();
                    // (Unless the new name has another file by now.)
                    let at = self.walk_for(host, self.rl(full), full, false, c, cx, None, Some(&mut canon), false);
                    let mine = matches!((at, self.file_info(v as u64)), (Ok(n), Some(f)) if n.ino == f.0);
                    let name = self.real_path(full, if mine { &canon } else { &[] });
                    // As on Linux the new file stays when the open is refused.
                    let r = if a(3) & OPEN_ASK != 0 { host.may_open(&name, false) } else { 0 };
                    if r != 0 { let _ = self.close_flush(v as u64); return reply(r); }
                    if mine { if let Some(Some(f)) = self.files.lock(v as u64).get_mut(v as usize) { if f.path == full { f.path = name; } } }
                }
                let mut m = reply(v);
                m.data[24..32].copy_from_slice(&OPEN_CREATED.to_le_bytes());
                m
            }
            Ok(None) => self.open_x(host, msg, target.as_deref().unwrap_or(full), c, cx, budget - 1),
            Err(w) => self.wr(host, w),
        }
    }

    /// Open files name the path they were opened by: a rename moves `old` and everything below it.
    /// `below`: a directory moved, so files opened below it are looked for too.
    fn files_renamed(&self, old: &[u8], new: &[u8], exchange: bool, below: bool) {
        if !below && !self.may_be_open(old) && !(exchange && self.may_be_open(new)) { return; }
        self.files.each_mut(|f| {
            if let Some(v) = self.renamed(&f.path, old, new) { f.path = v; }
            else if exchange { if let Some(v) = self.renamed(&f.path, new, old) { f.path = v; } }
        });
    }

    /// Is `n` a running program?
    fn text_runs(&self, n: &Node) -> bool { crate::textbusy::busy(self.text_key_of(n.ino, n.v.attr.gen)) }
    fn text_moved(&self, old: &[u8], new: Option<&[u8]>, exchange: bool) {
        let Some(f) = crate::textbusy::MOVED.get() else { return };
        let (old, new) = (normalize(old), new.map(normalize));
        f(&old, new.as_deref(), exchange);
    }

    /// `path` was removed: descriptors opened by it read as `<path> (deleted)`.
    fn files_deleted(&self, path: &[u8]) {
        if !self.may_be_open(path) { return; }
        let gone = self.name_in(path);
        self.files.each_mut(|f| {
            if self.name_in(&f.path) == gone && !f.path.ends_with(b" (deleted)") { f.path.extend_from_slice(b" (deleted)"); }
        });
    }
}
