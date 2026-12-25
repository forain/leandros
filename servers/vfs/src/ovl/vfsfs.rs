//! `VfsFs`: a generic `fscore::Fs` over the VFS's path-based operations (lane ovl2). It lets an overlay use a
//! directory of ANY mounted file system as a layer (the legacy f2fs `/home`, the built-in tmpfs roots, ...),
//! without any file-system-specific hook. An inode is a number made from the real one and bound to the path it was looked
//! up by (a rename moves the binding); a listing gives the same numbers and binds none. Every operation is a VFS message run as the per-mount pseudo-pid, i.e. with the mounter's
//! credentials (`super::register`).

use alloc::collections::BTreeMap;
use alloc::vec::Vec;
use fscore::*;
use spin::Mutex;

use super::real;

/// Kind for the lock checker: one per layer otherwise.
static TK: spin::held::LockKey = spin::held::LockKey("overlay layer inode table");

const O_ACCMODE: u32 = 3;
const O_CREAT: u32 = 0o100;
const O_EXCL: u32 = 0o200;
const O_DIRECTORY: u32 = 0o200000;
const CHUNK: usize = 64 * 1024;

fn zeroed(n: usize) -> R<Vec<u8>> {
    let mut v = Vec::new();
    v.try_reserve_exact(n).map_err(|_| ENOMEM)?;
    v.resize(n, 0);
    Ok(v)
}

/// A copy buffer of `want` bytes, or of one page when a larger block cannot be had.
fn bounce(want: usize) -> R<Vec<u8>> { zeroed(want).or_else(|e| if want > 4096 { zeroed(4096) } else { Err(e) }) }

#[derive(Default)]
struct T {
    by_path: BTreeMap<Vec<u8>, u64>,
    /// The path, and the generation: a number comes back when its object is gone, and is bound again as another one.
    by_ino: BTreeMap<u64, (Vec<u8>, u32)>,
    /// Second names given by `link`, and the number of the file: when the path of that is gone it is the one here.
    links: BTreeMap<Vec<u8>, u64>,
    gen: u32,
    next: u64,
    /// The devices seen, for `num`.
    devs: Vec<u64>,
}

/// Bits of a number that hold the real inode number; those above say which device it is on.
const INO_BITS: u32 = 48;
/// From here on: numbers of objects whose own one is bound to another path (a hard link has several).
const EXTRA: u64 = 1 << 54;
impl T {
    /// The number of real object `ino` on device `dev`: below 2^54, as an overlay needs room for its layer. The same for every
    /// name of it. It may be another object's too (a very big inode number, a server that lies): `bind` tells them apart.
    fn num(&mut self, dev: u64, ino: u64) -> u64 {
        const DEVS: usize = 62;
        let d = match self.devs.iter().position(|&d| d == dev) {
            Some(i) => i,
            None if self.devs.len() < DEVS && self.devs.try_reserve(1).is_ok() => { self.devs.push(dev); self.devs.len() - 1 }
            None => DEVS,
        };
        let lost = ino >> INO_BITS;
        let low = if lost == 0 { ino } else { ino ^ lost.wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 16 };
        (d as u64 + 1) << INO_BITS | low & ((1 << INO_BITS) - 1)
    }
    /// The number bound to `path`, now to that of real object (`dev`, `ino`) when it had none.
    fn bind(&mut self, path: &[u8], dev: u64, ino: u64) -> (u64, u32) {
        if let Some(&i) = self.by_path.get(path) { return (i, self.by_ino.get(&i).map_or(0, |b| b.1)); }
        let mut i = self.num(dev, ino);
        if self.by_ino.contains_key(&i) { i = EXTRA | self.next; self.next += 1; }
        self.by_path.insert(path.to_vec(), i);
        self.gen = self.gen.checked_add(1).unwrap_or(1); // (0: no generation)
        self.by_ino.insert(i, (path.to_vec(), self.gen));
        (i, self.gen)
    }
    /// `path` is gone.
    fn unbind(&mut self, path: &[u8]) {
        // The number of the file that this was a second name of, if it had come down to it.
        if let Some(i) = self.links.remove(path) { if self.by_ino.get(&i).is_some_and(|b| b.0 == path) { self.by_ino.remove(&i); } }
        let Some(i) = self.by_path.remove(path) else { return };
        let other = self.links.iter().find(|(_, &x)| x == i).map(|(p, _)| p.clone());
        match (other, self.by_ino.get_mut(&i)) { (Some(p), Some(b)) => b.0 = p, _ => { self.by_ino.remove(&i); } }
    }
}

pub struct VfsFs {
    pid: u32,
    statfs_path: Mutex<Vec<u8>>,
    t: Mutex<T>,
}

impl VfsFs { /// The pseudo-pid whose fd table holds this adapter's open files.
    pub fn pid(&self) -> u32 { self.pid } }

fn en(e: i32) -> Errno { Errno(e) }

fn join(dir: &[u8], name: &[u8]) -> Vec<u8> {
    let mut v = dir.to_vec();
    if v.last() != Some(&b'/') { v.push(b'/'); }
    v.extend_from_slice(name);
    v
}

fn ns_prefix(ns: XattrNs) -> &'static [u8] {
    match ns { XattrNs::User => b"user.", XattrNs::Trusted => b"trusted.", XattrNs::Security => b"security.", XattrNs::System => b"system." }
}

fn xname(ns: XattrNs, name: &[u8]) -> Vec<u8> { let mut v = ns_prefix(ns).to_vec(); v.extend_from_slice(name); v }

fn ns_of(a: &real::RStat) -> (i64, i64, i64) {
    let t = |p: (i64, i64)| p.0.saturating_mul(1_000_000_000).saturating_add(p.1);
    (t(a.atime), t(a.mtime), t(a.ctime))
}

fn attr_of(s: &real::RStat, gen: u32) -> Attr {
    let (a, m, c) = ns_of(s);
    Attr { mode: s.mode, nlink: s.nlink, uid: s.uid, gid: s.gid, rdev: s.rdev, size: s.size as u64, blocks: s.blocks,
           blksize: 4096, gen, atime_ns: a, mtime_ns: m, ctime_ns: c, btime_ns: 0, attributes: 0 }
}

impl VfsFs {
    /// `pid`: the pseudo-pid registered for the mounter (`super::register`). The namespace root is inode 1.
    pub fn new(pid: u32) -> alloc::sync::Arc<VfsFs> {
        let mut t = T::default();
        t.by_path.insert(b"/".to_vec(), 1);
        t.by_ino.insert(1, (b"/".to_vec(), 0));
        alloc::sync::Arc::new(VfsFs { pid, statfs_path: Mutex::new(b"/".to_vec()), t: Mutex::new(t) })
    }

    pub fn set_statfs_path(&self, p: &[u8]) { *self.statfs_path.lock() = p.to_vec(); }

    /// The inode of the directory at `path`, a layer's root.
    pub fn ino_of(&self, path: &[u8]) -> R<Ino> { Ok(self.entry(path)?.ino) }

    fn path(&self, ino: Ino) -> R<Vec<u8>> { self.bound(ino).map(|b| b.0) }
    fn bound(&self, ino: Ino) -> R<(Vec<u8>, u32)> { self.t.lock_keyed(&TK).by_ino.get(&ino.0).cloned().ok_or(ESTALE) }

    fn forget(&self, path: &[u8]) {
        let mut t = self.t.lock_keyed(&TK);
        let kids: Vec<Vec<u8>> = t.by_path.range(path.to_vec()..).take_while(|(k, _)| k.starts_with(path))
            .filter(|(k, _)| k.len() == path.len() || k[path.len()] == b'/').map(|(k, _)| k.clone()).collect();
        for k in kids { t.unbind(&k); }
    }

    fn moved(&self, from: &[u8], to: &[u8]) {
        self.forget(to);
        let mut t = self.t.lock_keyed(&TK);
        let kids: Vec<(Vec<u8>, u64)> = t.by_path.range(from.to_vec()..).take_while(|(k, _)| k.starts_with(from))
            .filter(|(k, _)| k.len() == from.len() || k[from.len()] == b'/').map(|(k, v)| (k.clone(), *v)).collect();
        for (k, i) in kids {
            t.links.remove(&k);
            t.by_path.remove(&k);
            let mut nk = to.to_vec();
            nk.extend_from_slice(&k[from.len()..]);
            t.by_path.insert(nk.clone(), i);
            if let Some(b) = t.by_ino.get_mut(&i) { b.0 = nk; }
        }
    }

    /// All entries of open directory `fd`: where the name begins in `names`, the kind and the real inode number.
    fn read_names(&self, fd: usize, names: &mut Vec<u8>, all: &mut Vec<(usize, DirKind, u64)>) -> R<()> {
        let mut buf = alloc::vec![0u8; 16384];
        loop {
            let n = real::getdents(self.pid, fd, &mut buf).map_err(en)?;
            if n == 0 { return Ok(()); }
            if sched::signal::fatal_signal_pending() { return Err(Errno(4)); } // EINTR
            let mut o = 0;
            while o + 19 <= n {
                let reclen = u16::from_le_bytes([buf[o + 16], buf[o + 17]]) as usize;
                if reclen < 20 || o + reclen > n { break; }
                let nm = &buf[o + 19..o + reclen];
                let nl = nm.iter().position(|&b| b == 0).unwrap_or(nm.len());
                let kind = match buf[o + 18] { 1 => DirKind::Fifo, 2 => DirKind::Chr, 4 => DirKind::Dir, 6 => DirKind::Blk, 8 => DirKind::Reg, 10 => DirKind::Lnk, 12 => DirKind::Sock, _ => DirKind::Unknown };
                // The other side may be a FUSE server that never ends, and this is kernel memory.
                if all.len() >= 1_000_000 || names.len() + nl > 64 << 20 || all.try_reserve(1).is_err() || names.try_reserve(nl).is_err() { return Err(ENOMEM); }
                all.push((names.len(), kind, u64::from_le_bytes(buf[o..o + 8].try_into().unwrap())));
                names.extend_from_slice(&nm[..nl]);
                o += reclen;
            }
        }
    }

    fn st(&self, path: &[u8]) -> R<real::RStat> { real::lstat(self.pid, path).map_err(en) }

    fn entry(&self, path: &[u8]) -> R<Entry> {
        let s = self.st(path)?;
        let (ino, gen) = self.t.lock_keyed(&TK).bind(path, s.dev, s.ino);
        Ok(Entry { ino: Ino(ino), gen: Gen(gen), attr: attr_of(&s, gen), entry_ttl_ns: 0, attr_ttl_ns: 0 })
    }

    fn read_path(&self, path: &[u8], off: u64, dst: *mut u8, len: usize) -> R<usize> {
        let fd = real::open(self.pid, path, 0, 0).map_err(en)?;
        let r = self.read_fd(fd, off, dst, len);
        let _ = real::close(self.pid, fd);
        r
    }

    fn read_fd(&self, fd: usize, off: u64, dst: *mut u8, len: usize) -> R<usize> {
        let mut done = 0usize;
        let mut buf = bounce(len.min(CHUNK))?;
        while done < len {
            let want = (len - done).min(buf.len());
            let n = real::pread(self.pid, fd, &mut buf[..want], off + done as u64).map_err(en)?;
            if n == 0 { break; }
            // `dst` is a user address of the caller (read(2) through the overlay) or kernel memory: fault-safe copy
            // (a plain store to a user page faults under SMAP/PAN and killed the CPU with IRQs off).
            if unsafe { sched::uaccess::copy_raw(dst.add(done), buf.as_ptr(), n) } != 0 {
                if done == 0 { return Err(EFAULT); }
                break;
            }
            done += n;
            if n < want { break; }
        }
        Ok(done)
    }

    fn write_fd(&self, fd: usize, off: u64, src: *const u8, len: usize) -> R<usize> {
        let mut done = 0usize;
        let mut buf = bounce(len.min(CHUNK))?;
        while done < len {
            let n = (len - done).min(buf.len());
            if unsafe { sched::uaccess::copy_raw(buf.as_mut_ptr(), src.add(done), n) } != 0 {
                if done == 0 { return Err(EFAULT); }
                break;
            }
            let w = real::pwrite(self.pid, fd, &buf[..n], off + done as u64).map_err(en)?;
            done += w;
            if w < n { break; }
        }
        Ok(done)
    }
}

impl SuperOps for VfsFs {
    fn info(&self) -> FsInfo {
        FsInfo { magic: 0, name: "vfsfs", features: FsFeatures(FsFeatures::XATTR), wpolicy: WritePolicy::Through, blksize: 4096,
            max_file: i64::MAX as u64, time_gran_ns: 1, name_max: 255 }
    }
    fn root(&self) -> Ino { Ino(1) }
    fn statfs(&self) -> R<StatFs> {
        let p = self.statfs_path.lock().clone();
        let mut b = [0u8; 120];
        real::statfs(self.pid, &p, &mut b).map_err(en)?;
        let r = |o: usize| u64::from_le_bytes(b[o..o + 8].try_into().unwrap());
        Ok(StatFs { magic: r(0) as u32, bsize: r(8) as u32, blocks: r(16), bfree: r(24), bavail: r(32), files: r(40), ffree: r(48), ..StatFs::default() })
    }
    fn sync_fs(&self, _wait: bool) -> R<()> { Ok(()) }
    fn iget(&self, ino: Ino, gen: Gen) -> R<Attr> {
        let a = self.getattr(ino)?;
        if gen.0 != 0 && a.gen != gen.0 { return Err(ESTALE); }
        Ok(a)
    }
    fn trait_mutations(&self) -> bool { true }
    /// The names of one file have an inode each here; all show the same.
    fn stat_ino(&self, ino: Ino) -> u64 {
        match self.path(ino).and_then(|p| self.st(&p)) { Ok(s) if s.nlink > 1 => self.t.lock_keyed(&TK).num(s.dev, s.ino), _ => ino.0 }
    }
}

impl InodeOps for VfsFs {
    fn lookup(&self, dir: Ino, name: &[u8], _cx: &Cx) -> R<Entry> {
        let d = self.path(dir)?;
        self.entry(&join(&d, name))
    }
    fn getattr(&self, ino: Ino) -> R<Attr> { let (p, gen) = self.bound(ino)?; Ok(attr_of(&self.st(&p)?, gen)) }
    fn setattr(&self, ino: Ino, sa: &SetAttr, _cx: &Cx) -> R<Attr> {
        let p = self.path(ino)?;
        // The first call by path compares in its own hold; the next one compares with what the first made of the file.
        let mut seen = if sa.mask & sa::IF_SAME != 0 { SetAttr { mask: sa::IF_SAME, size: sa.size, ctime_ns: sa.ctime_ns, ..SetAttr::default() } } else { SetAttr::default() };
        if sa.mask & sa::MODE != 0 {
            real::chmod(self.pid, &p, sa.mode & 0o7777, &seen).map_err(en)?;
            seen.ctime_ns = seen.ctime_ns & !0o7777 | (sa.mode & 0o7777) as i64;
        }
        if sa.mask & (sa::UID | sa::GID) != 0 {
            let u = if sa.mask & sa::UID != 0 { sa.uid } else { u32::MAX };
            let g = if sa.mask & sa::GID != 0 { sa.gid } else { u32::MAX };
            real::lchown(self.pid, &p, u, g, &seen).map_err(en)?;
        }
        if sa.mask & sa::SIZE != 0 {
            let fd = real::open(self.pid, &p, 1, 0).map_err(en)?;
            let r = real::ftruncate(self.pid, fd, sa.size);
            let _ = real::close(self.pid, fd);
            r.map_err(en)?;
        }
        if sa.mask & (sa::ATIME | sa::MTIME) != 0 {
            let any = SetAttr::default();
            let sp = |set: u32, is_now: u32, ns: i64| match sa.mask {
                m if m & set == 0 => (0, crate::UTIME_OMIT),
                m if m & is_now != 0 => sched::clock_ts(),
                _ => (ns.div_euclid(1_000_000_000), ns.rem_euclid(1_000_000_000)),
            };
            let (at, mt) = (sp(sa::ATIME, sa::ATIME_NOW, sa.atime_ns), sp(sa::MTIME, sa::MTIME_NOW, sa.mtime_ns));
            real::utimens(self.pid, &p, at, mt, if sa.mask & (sa::MODE | sa::UID | sa::GID) == 0 { &seen } else { &any }).map_err(en)?;
        }
        self.getattr(ino)
    }
    fn readdir(&self, dir: Ino, cookie: u64, _plus: bool, sink: &mut dyn DirSink) -> R<()> {
        let p = self.path(dir)?;
        let fd = real::open(self.pid, &p, O_DIRECTORY, 0).map_err(en)?;
        let (mut names, mut all): (Vec<u8>, Vec<(usize, DirKind, u64)>) = (Vec::new(), Vec::new());
        let r = self.st(&p).and_then(|s| self.read_names(fd, &mut names, &mut all).map(|_| s.dev));
        let _ = real::close(self.pid, fd);
        let dev = r?;
        let mut full = join(&p, b"");
        let dirlen = full.len();
        for (i, &(at, kind, real)) in all.iter().enumerate().skip(cookie as usize) {
            let name = &names[at..all.get(i + 1).map_or(names.len(), |n| n.0)];
            // The number a lookup would give. None is bound: a listing says nothing about who uses what.
            full.truncate(dirlen);
            full.try_reserve(name.len()).map_err(|_| ENOMEM)?;
            full.extend_from_slice(name);
            let ino = { let mut t = self.t.lock_keyed(&TK); match t.by_path.get(&full) { Some(&i) => i, None => t.num(dev, real) } };
            if !sink.push(name, Ino(ino), kind, i as u64 + 1, None) { break; }
        }
        Ok(())
    }
    fn readlink(&self, ino: Ino, out: &mut Vec<u8>) -> R<()> {
        let t = real::readlink(self.pid, &self.path(ino)?).map_err(en)?;
        out.extend_from_slice(&t);
        Ok(())
    }
    fn create(&self, dir: Ino, name: &[u8], n: NewNode<'_>, mode: u32, cx: &Cx) -> R<Entry> {
        let p = join(&self.path(dir)?, name);
        // The overlay has settled the mode (umask, default ACL); a request's umask is only here when somebody else asks.
        let (m, umask) = xattr::unpack_create_mode(mode as u64);
        let perm = (m & !umask) as u32;
        let fixed = matches!(n, NewNode::Symlink(_) | NewNode::Whiteout);
        // The mknod(2) check lives in the system call, which a copy-up does not pass: without this a user's own overlay
        // would copy a root-only device node of a lower layer into a node the user owns.
        if matches!(n, NewNode::Chr(d) if d != 0) || matches!(n, NewNode::Blk(_)) {
            if !super::may_mknod(self.pid) { return Err(EPERM); }
        }
        // The object is the caller's from the start, so the mounter needs no CAP_CHOWN, and no owner is given afterwards to
        // whatever has the name by then.
        let own = real::ids(self.pid) == (cx.fsuid, cx.fsgid);
        let creator = if own { None } else { Some(super::Creator::new(self.pid, cx.fsuid, cx.fsgid).map_err(en)?) };
        let pid = creator.as_ref().map_or(self.pid, |c| c.pid());
        match n {
            NewNode::Reg => {
                let fd = real::open(pid, &p, O_ACCMODE & 1 | O_CREAT | O_EXCL, perm).map_err(en)?;
                let _ = real::close(pid, fd);
            }
            NewNode::Dir => real::mkdir(pid, &p, perm).map_err(en)?,
            NewNode::Symlink(t) => real::symlink(pid, t, &p).map_err(en)?,
            NewNode::Chr(d) => real::mknod_dev(pid, &p, S_IFCHR | perm, d).map_err(en)?,
            NewNode::Whiteout => real::mknod_dev(pid, &p, S_IFCHR, 0).map_err(en)?,
            NewNode::Blk(d) => real::mknod_dev(pid, &p, S_IFBLK | perm, d).map_err(en)?,
            NewNode::Fifo => real::mknod_dev(pid, &p, S_IFIFO | perm, 0).map_err(en)?,
            NewNode::Sock => real::mknod_dev(pid, &p, S_IFSOCK | perm, 0).map_err(en)?,
            NewNode::Tmpfile => return Err(EOPNOTSUPP),
        }
        let e = self.entry(&p)?;
        if fixed || e.attr.mode & 0o7777 == perm { return Ok(e); }
        // The VFS takes the calling thread's umask off for a device, FIFO or socket (Linux: the mode is the overlay's to say).
        // As its owner: the mounter may have no right to change the mode of somebody else's object.
        if let Err(x) = real::chmod(pid, &p, perm, &SetAttr::default()) {
            let _ = if e.attr.is_dir() { real::rmdir(self.pid, &p) } else { real::unlink(self.pid, &p) };
            self.forget(&p);
            return Err(en(x));
        }
        self.entry(&p)
    }
    fn link(&self, ino: Ino, dir: Ino, name: &[u8], _cx: &Cx) -> R<Entry> {
        let src = self.path(ino)?;
        let p = join(&self.path(dir)?, name);
        real::link(self.pid, &src, &p).map_err(en)?;
        let e = self.entry(&p)?;
        self.t.lock_keyed(&TK).links.insert(p, ino.0);
        Ok(e)
    }
    fn unlink(&self, dir: Ino, name: &[u8], rmdir: bool, _cx: &Cx) -> R<()> {
        let p = join(&self.path(dir)?, name);
        if rmdir { real::rmdir(self.pid, &p).map_err(en)?; } else { real::unlink(self.pid, &p).map_err(en)?; }
        self.forget(&p);
        Ok(())
    }
    fn rename(&self, od: Ino, on: &[u8], nd: Ino, nn: &[u8], f: RenameFlags, _cx: &Cx) -> R<()> {
        if f.has(RenameFlags::EXCHANGE) || f.has(RenameFlags::WHITEOUT) { return Err(EINVAL); }
        let o = join(&self.path(od)?, on);
        let n = join(&self.path(nd)?, nn);
        real::rename(self.pid, &o, &n, f.has(RenameFlags::NOREPLACE)).map_err(en)?;
        self.moved(&o, &n);
        Ok(())
    }
    fn xattr_get(&self, ino: Ino, ns: XattrNs, name: &[u8], out: &mut Vec<u8>) -> R<usize> {
        let p = self.path(ino)?;
        let full = xname(ns, name);
        // (a file system that knows no such call has no attributes)
        let n = real::lgetxattr(self.pid, &p, &full, &mut []).map_err(|e| if en(e) == ENOSYS { EOPNOTSUPP } else { en(e) })?;
        let mut b = zeroed(n)?;
        let n = real::lgetxattr(self.pid, &p, &full, &mut b).map_err(en)?;
        b.truncate(n);
        out.extend_from_slice(&b);
        Ok(b.len())
    }
    fn xattr_set(&self, ino: Ino, ns: XattrNs, name: &[u8], v: &[u8], flags: u32) -> R<()> {
        self.xattr_change(ino, ns, name, Some(v), flags, &SetAttr::default())
    }
    fn xattr_change(&self, ino: Ino, ns: XattrNs, name: &[u8], v: Option<&[u8]>, flags: u32, seen: &SetAttr) -> R<()> {
        let (p, n) = (self.path(ino)?, xname(ns, name));
        match v {
            Some(v) => real::lsetxattr(self.pid, &p, &n, v, flags, seen),
            None => real::lremovexattr(self.pid, &p, &n, seen),
        }.map_err(en)
    }
    fn xattr_list(&self, ino: Ino, out: &mut Vec<u8>) -> R<()> {
        let p = self.path(ino)?;
        let n = real::llistxattr(self.pid, &p, &mut []).map_err(en)?;
        if n == 0 { return Ok(()); }
        let mut b = zeroed(n)?;
        let n = real::llistxattr(self.pid, &p, &mut b).map_err(en)?;
        out.extend_from_slice(&b[..n]);
        Ok(())
    }
    fn xattr_remove(&self, ino: Ino, ns: XattrNs, name: &[u8]) -> R<()> {
        self.xattr_change(ino, ns, name, None, 0, &SetAttr::default())
    }
}

impl FileOps for VfsFs {
    fn open(&self, ino: Ino, flags: u32, _cx: &Cx) -> R<(Fh, OpenFlags)> {
        let p = self.path(ino)?;
        if self.st(&p)?.mode & S_IFMT == S_IFDIR { return Ok((Fh(0), OpenFlags(0))); }
        let fd = real::open(self.pid, &p, flags & !(O_CREAT | O_EXCL), 0).map_err(en)?;
        Ok((Fh(fd as u64 + 1), OpenFlags(0)))
    }
    fn backing_fd(&self, fh: Fh) -> Option<(u32, usize)> { (fh.0 != 0).then(|| (self.pid, fh.0 as usize - 1)) }
    fn release(&self, _ino: Ino, fh: Fh) { if fh.0 != 0 { let _ = real::close(self.pid, fh.0 as usize - 1); } }
    fn fsync(&self, _ino: Ino, fh: Fh, _ds: bool) -> R<()> {
        if fh.0 == 0 { return Ok(()); }
        real::fsync(self.pid, fh.0 as usize - 1).map_err(en)
    }
    fn read_user(&self, ino: Ino, off: u64, dst: *mut u8, len: usize) -> R<usize> { self.read_path(&self.path(ino)?, off, dst, len) }
    fn read_file(&self, ino: Ino, fh: Fh, off: u64, dst: *mut u8, len: usize, _cx: &Cx) -> R<usize> {
        if fh.0 == 0 { return self.read_user(ino, off, dst, len); }
        match self.read_fd(fh.0 as usize - 1, off, dst, len) {
            // Opened for writing only, and a page is written in part: the rest of it is read through an open of its own.
            Err(e) if e == EBADF => self.read_user(ino, off, dst, len),
            r => r,
        }
    }
    fn write_file(&self, _ino: Ino, fh: Fh, off: u64, src: *const u8, len: usize, _cx: &Cx) -> R<usize> {
        if fh.0 == 0 { return Err(EBADF); }
        self.write_fd(fh.0 as usize - 1, off, src, len)
    }
}

impl AddressSpaceOps for VfsFs {
    fn read_run(&self, ino: Ino, off: u64, buf: &mut [u8]) -> R<usize> { self.read_user(ino, off, buf.as_mut_ptr(), buf.len()) }
}
