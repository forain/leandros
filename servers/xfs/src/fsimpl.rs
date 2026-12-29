//! `XfsFs`: the read-only XFS volume as an `fscore` filesystem (lane fswalk). Everything the
//! old server did by hand (path walk, permissions, open files, stat, getdents, xattr gates) is
//! `fscore::serve` now; this file only maps trait calls onto `xfs-core`.
use super::*;
use fscore::{
    Attr, Cx, DirKind, DirSink, Entry, Errno, Fh, FsFeatures, FsInfo, Gen, Ino, NewNode, OpenFlags, PostAttrs, RenameFlags, StatFs,
    WritePolicy, XattrNs, TTL_FOREVER, R,
};

const SGI_ACL_FILE: &[u8] = b"SGI_ACL_FILE";
const SGI_ACL_DEFAULT: &[u8] = b"SGI_ACL_DEFAULT";
const ATTR_BAD: u8 = ATTR_PARENT | ATTR_INCOMPLETE;

pub(crate) struct XfsFs {
    m: Arc<XMount>,
    /// The block maps of recently listed directories keyed by inode: a getdents sequence checks the map once, not once per
    /// buffer (read-only mounts, the directory does not change). Small LRU, most recent last.
    dirs: Mutex<Vec<(u64, Arc<ExtentMap>)>>,
    /// Parsed inodes the page-cache fills read through (one `read_run` per readahead run: the kernel's
    /// generic read path calls it per run, not once per read). The volume is read-only and fenced, so an
    /// inode never changes while mounted; cleared by drop_caches. Small LRU, most recent last.
    runs: Mutex<Vec<(u64, Arc<Inode>)>>,
}

impl XfsFs {
    /// The target of link `ino`; with `gen`, ESTALE when the number is another file's by now.
    fn link_text(&self, ino: Ino, gen: Option<u32>, out: &mut Vec<u8>) -> R<()> {
        let m = self.mount()?;
        let ip = m.iget(ino.0).map_err(|e| Errno(-e))?;
        let other = |ip: &Inode| gen.is_some_and(|g| g != ip.d.gen);
        if other(&ip) { return Err(fscore::ESTALE); }
        if !ip.d.is_symlink() { return Err(fscore::EINVAL); }
        *out = match &m.rw {
            // a target in the inode is in the snapshot; one in a block may not be home yet
            Some(rw) if ip.d.format != xfs_core::inode::FMT_LOCAL => {
                let t = names::readlink(rw, ino.0)?;
                // (read by number, after `ip`)
                if gen.is_some() && other(&*m.iget(ino.0).map_err(|e| Errno(-e))?) { return Err(fscore::ESTALE); }
                t
            }
            _ => m.fs.readlink(&ip).map_err(ferr)?,
        };
        Ok(())
    }
    pub(crate) fn new(m: &Arc<XMount>) -> XfsFs { XfsFs { m: m.clone(), dirs: Mutex::new(Vec::new()), runs: Mutex::new(Vec::new()) } }
    fn mount(&self) -> R<Arc<XMount>> { Ok(self.m.clone()) }
    fn rw(&self) -> R<&rw::Rw> { self.m.rw.as_ref().ok_or(fscore::EROFS) }
    /// A file whose data can be written; EROFS on a mount that does not (`xfs.rw_data=0`).
    fn file(&self, ino: Ino) -> R<data::File<'_>> { data::File::new(&self.m, ino.0) }
    fn data(&self) -> bool { self.m.rw.as_ref().is_some_and(|rw| rw.data.is_some()) }
    /// Files may share blocks (`xfs.rw_reflink=1`).
    fn share(&self) -> bool { self.m.rw.as_ref().and_then(|rw| rw.data.as_ref()).is_some_and(|d| d.share) }
    fn run_inode(&self, ino: Ino) -> R<Arc<Inode>> {
        // a read-write mount frees inodes and gives their numbers out again: only the snapshot cache follows that
        if self.m.rw.is_some() { return self.m.iget(ino.0).map_err(|e| Errno(-e)); }
        if let Some(e) = self.runs.lock().iter().find(|e| e.0 == ino.0) { return Ok(e.1.clone()); }
        let ip = self.m.iget(ino.0).map_err(|e| Errno(-e))?;
        let mut g = self.runs.lock();
        if g.len() >= 8 { g.remove(0); }
        g.push((ino.0, ip.clone()));
        Ok(ip)
    }
}

/// Most bytes of attribute names one listing collects. A buffer for them is 64 KiB at most; there is room for names that the caller
/// may not see.
const LIST_MAX: usize = 1 << 20;

/// `f` on the log writer's view of the attributes of `ip`, when they have to come from there (None: read the volume). On a read-write
/// mount an attribute fork outside the inode is read under the transaction mutex: its home blocks are stale until the log pushes
/// them, and a stale ACL or file capability would keep granting what a chmod or chown just took away.
fn attrs<T>(m: &XMount, ip: &Inode, f: impl FnOnce(&XLog<rw::KDev>) -> core::result::Result<T, LogError>) -> R<Option<T>> {
    if let Some(rw) = &m.rw {
        if ip.d.has_attr_fork() && ip.d.aformat != xfs_core::inode::FMT_LOCAL {
            return rw.locked(true, |g| {
                let Some(xl) = g.as_ref() else { return Err(fscore::EIO) };
                match f(xl) {
                    Ok(v) => Ok(Some(v)),
                    // a form the writer does not know (btree fork): it refuses to change it, so the home blocks are current
                    Err(LogError::Unsupported(_)) => Ok(None),
                    Err(e) => Err(Errno(xfs_log::ops_ns::errno(&e))),
                }
            }).map_err(|e| Errno(-e))?;
        }
    }
    Ok(None)
}

fn ferr(e: Error) -> Errno { Errno(-errno_of(e)) }
fn ns_of(t: xfs_core::inode::Timestamp) -> i64 { t.sec.saturating_mul(1_000_000_000).saturating_add(t.nsec as i64) }

pub(crate) fn attr_of(m: &XMount, ip: &Inode) -> Attr {
    let d = &ip.d;
    let rdev = if matches!(d.mode & S_IFMT, 0o020000 | 0o060000) {
        let (ma, mi) = ip.rdev(&m.fs.sb);
        kenv::makedev(ma, mi)
    } else { 0 };
    // (`chattr +i` and `+a` hold on a volume that can be changed)
    let mut attributes = 0;
    if m.rw.is_some() {
        if d.flags & (1 << 3) != 0 { attributes |= fscore::ATTR_IMMUTABLE; }
        if d.flags & (1 << 4) != 0 { attributes |= fscore::ATTR_APPEND; }
    }
    let mut a = Attr {
        mode: d.mode as u32, nlink: d.nlink, uid: d.uid, gid: d.gid, rdev, size: d.size,
        blocks: d.nblocks * (m.fs.sb.blocksize as u64 / 512), blksize: BLOCK as u32,
        atime_ns: ns_of(d.atime), mtime_ns: ns_of(d.mtime), ctime_ns: ns_of(d.ctime), btime_ns: ns_of(d.crtime),
        attributes, gen: d.gen,
    };
    if let Some(d) = m.rw.as_ref().and_then(|rw| rw.data.as_ref()) { d.overlay(ip.ino, &mut a); }
    a
}

pub(crate) fn entry_of(m: &XMount, ip: &Inode) -> Entry {
    let attr = attr_of(m, ip);
    Entry { ino: Ino(ip.ino), gen: Gen(attr.gen), attr, entry_ttl_ns: TTL_FOREVER, attr_ttl_ns: TTL_FOREVER }
}

pub(crate) fn dirkind(ftype: u8) -> DirKind {
    match ftype { 1 => DirKind::Reg, 2 => DirKind::Dir, 3 => DirKind::Chr, 4 => DirKind::Blk, 5 => DirKind::Fifo,
                  6 => DirKind::Sock, 7 => DirKind::Lnk, _ => DirKind::Unknown }
}

/// The namespace flags and the name that (`ns`, `name`) has on the volume; None: such an attribute does not exist.
fn disk_name(ns: XattrNs, name: &[u8]) -> Option<(u8, &[u8])> {
    match ns {
        XattrNs::User => Some((0, name)),
        XattrNs::Security => Some((ATTR_SECURE, name)),
        XattrNs::Trusted => (name != SGI_ACL_FILE && name != SGI_ACL_DEFAULT).then_some((ATTR_ROOT, name)),
        XattrNs::System => match name {
            b"posix_acl_access" => Some((ATTR_ROOT, SGI_ACL_FILE)),
            b"posix_acl_default" => Some((ATTR_ROOT, SGI_ACL_DEFAULT)),
            _ => None,
        },
    }
}

/// Add the full name of an attribute to a listxattr answer.
fn list_name(out: &mut Vec<u8>, flags: u8, name: &[u8]) -> Result<()> {
    if flags & ATTR_BAD != 0 { return Ok(()); }
    let full;
    let n: &[u8] = if flags & ATTR_ROOT != 0 && name == SGI_ACL_FILE { b"system.posix_acl_access" }
        else if flags & ATTR_ROOT != 0 && name == SGI_ACL_DEFAULT { b"system.posix_acl_default" }
        else { match xattr_full_name(flags, name) { Some(f) => { full = f; &full }, None => return Ok(()) } };
    if out.len() + n.len() + 1 > LIST_MAX { return Err(Error::Unsupported("too many attribute names")); }
    out.try_reserve(n.len() + 1).map_err(|_| Error::NoMemory)?;
    out.extend_from_slice(n);
    out.push(0);
    Ok(())
}

impl fscore::SuperOps for XfsFs {
    fn info(&self) -> FsInfo {
        FsInfo {
            magic: XFS_SUPER_MAGIC as u32, name: "xfs",
            features: FsFeatures(if self.m.rw.is_some() { 0 } else { FsFeatures::RDONLY } | FsFeatures::XATTR | FsFeatures::ACL | FsFeatures::EXPORT | FsFeatures::BIGINO | FsFeatures::PCREAD),
            // `Back` on a read-write mount: the periodic flusher and umount call `sync_fs` (without `xfs.rw_data` no page is ever dirty).
            wpolicy: if self.m.rw.is_some() { WritePolicy::Back } else { WritePolicy::Through }, blksize: BLOCK as u32, max_file: i64::MAX as u64, time_gran_ns: 1, name_max: 255,
        }
    }
    fn root(&self) -> Ino { self.mount().map(|m| Ino(m.fs.sb.rootino)).unwrap_or(Ino(0)) }
    fn statfs(&self) -> R<StatFs> {
        let m = self.mount()?;
        let sb = &m.fs.sb;
        if let Some(rw) = &m.rw {
            // live counters, published by the writer after each commit (no mutex)
            let (ic, fr, fd, av) = (rw.icount.load(Ordering::Relaxed), rw.ifree.load(Ordering::Relaxed), rw.fdblocks.load(Ordering::Relaxed), rw.avail.load(Ordering::Relaxed));
            return Ok(StatFs {
                magic: XFS_SUPER_MAGIC as u32, bsize: sb.blocksize, blocks: sb.dblocks.max(1),
                bfree: fd.min(sb.dblocks), bavail: av.min(fd).min(sb.dblocks),
                files: ic, ffree: fr, namelen: 255, frsize: sb.blocksize, flags: 0,
            });
        }
        Ok(StatFs {
            magic: XFS_SUPER_MAGIC as u32, bsize: sb.blocksize, blocks: sb.dblocks.max(1),
            bfree: sb.fdblocks.min(sb.dblocks), bavail: sb.fdblocks.min(sb.dblocks),
            files: sb.icount + sb.ifree, ffree: sb.ifree, namelen: 255, frsize: sb.blocksize, flags: 0,
        })
    }
    fn sync_fs(&self, wait: bool) -> R<()> {
        match &self.m.rw {
            // everything committed goes to the log, durably (sync(2), syncfs, reboot, remount read-only)
            Some(rw) if wait => { let r = data::settle_all(&self.m, rw, true); r.and(names::force(rw)) }
            // the periodic flusher: free what is no longer held, log what nobody synced for a while
            Some(rw) => names::tick(&self.m, rw),
            None => Ok(()),
        }
    }
    fn bind_serve(&self, serve: alloc::sync::Weak<dyn core::any::Any + Send + Sync>) { if let Some(rw) = &self.m.rw { rw.names.pages.bind(serve); } }
    /// Remount read-only and reboot. An unlinked file that is still open would have to be freed later, on a mount that must not
    /// write any more: EBUSY.
    fn finish(&self) -> R<()> {
        let Some(rw) = &self.m.rw else { return Ok(()) };
        // after a shutdown nothing can be freed any more: EIO, not "busy"
        if rw.state.is_shutdown() { return Err(fscore::EIO); }
        if !names::reap_all(&self.m, rw, false) { return Err(fscore::EBUSY); }
        data::settle_all(&self.m, rw, true)?;
        names::force(rw)
    }
    fn trait_mutations(&self) -> bool { self.m.rw.is_some() }
    fn direct_open(&self) -> bool { true }
    fn remap(&self) -> Option<&dyn fscore::RemapOps> { if self.share() { Some(self) } else { None } }
    fn shutdown(&self) {
        if let Some(rw) = &self.m.rw {
            let _whole = kenv::Finish::new();
            let _ = data::settle_all(&self.m, rw, true);
            names::reap_all(&self.m, rw, true); // what is left keeps the log dirty (`rw::end`)
            rw::end(rw);
        }
    }
    fn drop_block_caches(&self) { self.drop_block_caches_counted(); }
    fn drop_block_caches_counted(&self) -> (usize, usize) {
        let dirs = core::mem::take(&mut *self.dirs.lock()); drop(dirs);
        let mut r = self.runs.lock(); let nr = r.len(); r.clear(); drop(r);
        let nr = nr + self.m.rw.as_ref().map_or(0, |rw| rw.names.drop_dirs() + rw.data.as_ref().map_or(0, |d| d.drop_forks()));
        { self.m.fs.forget_verified(); (self.m.fs.dev().drop_cache() + nr + self.m.drop_icache(), 0) }
    }
    fn iget(&self, ino: Ino, gen: Gen) -> R<Attr> {
        let m = self.mount()?;
        if let Some(rw) = &m.rw {
            // a number from outside: the home inode btree does not know what is new or freed
            if !rw.read(|xl| xfs_log::ops_ns::inode_allocated(xl, ino.0)).map_err(|e| Errno(-e))? { return Err(fscore::ESTALE); }
        }
        let ip = m.iget(ino.0).map_err(|e| if e == EIO { fscore::ESTALE } else { Errno(-e) })?;
        if ip.d.gen != gen.0 || ip.d.nlink == 0 { return Err(fscore::ESTALE); }
        Ok(attr_of(&m, &ip))
    }
}

impl fscore::InodeOps for XfsFs {
    fn lookup(&self, dir: Ino, name: &[u8], _cx: &fscore::Cx) -> R<Entry> {
        let m = self.mount()?;
        if let Some(rw) = &m.rw { return names::lookup(&m, rw, dir.0, name).map(|ip| entry_of(&m, &ip)); }
        let dp = m.iget(dir.0).map_err(|e| Errno(-e))?;
        let ent = m.fs.lookup(&dp, name).map_err(ferr)?.ok_or(fscore::ENOENT)?;
        let ip = m.iget(ent.ino).map_err(|e| Errno(-e))?;
        Ok(entry_of(&m, &ip))
    }
    fn getattr(&self, ino: Ino) -> R<Attr> {
        let m = self.mount()?;
        let ip = m.iget(ino.0).map_err(|e| Errno(-e))?;
        Ok(attr_of(&m, &ip))
    }
    /// A pin is an open without a handle: an inode that loses its last name meanwhile stays until the unpin. A kill waits until
    /// the task has given it back.
    fn pin_inode(&self, ino: Ino, gen: Gen) -> R<bool> {
        let Some(rw) = &self.m.rw else { return Ok(false) };
        kenv::must_finish(true);
        let r = names::open(&self.m, rw, ino.0, Some(gen.0)).map(|_| true);
        if r.is_err() { kenv::must_finish(false); }
        r
    }
    fn unpin_inode(&self, ino: Ino) { if let Some(rw) = &self.m.rw { names::close(&self.m, rw, ino.0); kenv::must_finish(false); } }
    fn setattr(&self, ino: Ino, sa: &fscore::SetAttr, cx: &fscore::Cx) -> R<Attr> {
        // The caller's rights (ownership, CAP_FOWNER/CAP_CHOWN, the set-gid rule of chmod, write access for UTIME_NOW) are checked
        // by the generic serve layer before this call; the library applies the change and the set-id kill of a chown.
        use fscore::sa;
        let m = self.mount()?;
        let Some(rw) = &m.rw else { return Err(fscore::EROFS) };
        if sa.mask & sa::SIZE != 0 {
            self.file(ino)?.truncate(sa.size)?;
            if sa.mask & !(sa::SIZE | sa::IF_SAME) == 0 { return self.getattr(ino); }
        }
        let now = kenv::realtime();
        let at = |ns: i64| (ns.div_euclid(1_000_000_000), ns.rem_euclid(1_000_000_000) as u32);
        let chown = sa.mask & (sa::UID | sa::GID) != 0;
        // The bits that a call drops come from the file's present mode, not from the one the caller saw.
        let drops = cx._rsvd & fscore::types::CX_KILLPRIV != 0 && sa.mask & !sa::IF_SAME == sa::MODE;
        let a = xfs_log::ops_ns::SetAttr {
            mode: (sa.mask & sa::MODE != 0 && !drops && !chown).then_some((sa.mode & 0o7777) as u16),
            uid: (sa.mask & sa::UID != 0).then_some(sa.uid),
            gid: (sa.mask & sa::GID != 0).then_some(sa.gid),
            atime: if sa.mask & sa::ATIME_NOW != 0 { Some(now) } else if sa.mask & sa::ATIME != 0 { Some(at(sa.atime_ns)) } else { None },
            mtime: if sa.mask & sa::MTIME_NOW != 0 { Some(now) } else if sa.mask & sa::MTIME != 0 { Some(at(sa.mtime_ns)) } else { None },
            kill_suid: chown || drops,
            ..Default::default()
        };
        let cfg = xfs_log::ops_ns::NsCfg { read_only: false };
        let ip = rw.with(|xl| {
            // The change can be several transactions (capability, ACL, inode). Whatever happened, the snapshot readers see goes
            // before the mutex does: after an error too, because an earlier step may be committed.
            let r = (|| {
                names::live(xl, ino.0)?;
                names::as_seen(xl, ino.0, sa)?;
                names::log_stamp(&m, rw, xl, ino.0)?;
                if chown {
                    // a changed owner removes the file capabilities (Linux does it in the same operation)
                    match xfs_log::ops_ns::xattr_get(xl, ino.0, b"security.capability") {
                        Ok(_) => xfs_log::ops_ns::xattr_remove(xl, &cfg, ino.0, b"security.capability", now)?,
                        Err(LogError::Invalid("ENODATA")) | Err(LogError::NotFound) => {}
                        Err(e) => return Err(e),
                    }
                }
                xfs_log::ops_ns::setattr(xl, &cfg, ino.0, &a, now)?;
                Inode::from_view(&xl.sb, ino.0, xl.inode_view(ino.0)?).map_err(LogError::from)
            })();
            match r {
                Ok(ip) => { let ip = Arc::new(ip); m.cache_put(ino.0, ip.clone()); Ok(ip) }
                Err(e) => { m.cache_forget(ino.0); Err(e) }
            }
        }).map_err(|e| Errno(-e))?;
        Ok(attr_of(&m, &ip))
    }
    fn readdir(&self, dir: Ino, cookie: u64, _plus: bool, sink: &mut dyn DirSink) -> R<()> {
        let m = self.mount()?;
        if let Some(rw) = &m.rw { return names::readdir(rw, dir.0, cookie, sink); }
        let ip = m.iget(dir.0).map_err(|e| Errno(-e))?;
        let cached = self.dirs.lock().iter().find(|c| c.0 == dir.0).map(|c| c.1.clone());
        let map = match cached {
            Some(v) => v,
            None => {
                let v = Arc::new(m.fs.dir_map(&ip).map_err(ferr)?);
                let mut g = self.dirs.lock();
                let old = if g.len() >= 16 { Some(g.remove(0)) } else { None };
                g.push((dir.0, v.clone()));
                drop(g);
                drop(old);
                v
            }
        };
        // the cookie is the place behind an entry
        m.fs.readdir_from(&ip, &map, cookie, |en, behind| sink.push(en.name, Ino(en.ino), dirkind(en.ftype), behind, None)).map_err(ferr)
    }
    fn readlink(&self, ino: Ino, out: &mut Vec<u8>) -> R<()> { self.link_text(ino, None, out) }
    fn readlink_gen(&self, ino: Ino, gen: u32, out: &mut Vec<u8>) -> R<()> { self.link_text(ino, Some(gen), out) }
    fn create(&self, dir: Ino, name: &[u8], n: NewNode<'_>, mode: u32, cx: &Cx) -> R<Entry> { self.create_x(dir, name, n, mode, cx).map(|r| r.0) }
    fn create_x(&self, dir: Ino, name: &[u8], n: NewNode<'_>, mode: u32, cx: &Cx) -> R<(Entry, PostAttrs)> {
        let rw = self.rw()?;
        // an unnamed file is opened for writing
        if matches!(n, NewNode::Tmpfile) && !self.data() { return Err(fscore::EROFS); }
        names::create(&self.m, rw, dir.0, name, n, mode, cx)
    }
    /// Without `xfs.rw_data` opening the new file for writing would fail (see `open_gen`): refused before the name exists.
    fn create_open(&self, dir: Ino, name: &[u8], mode: u32, flags: u32, cx: &Cx) -> R<(Entry, Option<(Fh, OpenFlags)>)> {
        self.create_open_x(dir, name, mode, flags, cx).map(|(e, h, _)| (e, h))
    }
    fn create_open_x(&self, dir: Ino, name: &[u8], mode: u32, flags: u32, cx: &Cx) -> R<(Entry, Option<(Fh, OpenFlags)>, PostAttrs)> {
        if flags as u64 & O_ACCMODE != 0 && !self.data() { return Err(fscore::EROFS); }
        self.create_x(dir, name, NewNode::Reg, mode, cx).map(|(e, pa)| (e, None, pa))
    }
    fn link(&self, ino: Ino, dir: Ino, name: &[u8], cx: &Cx) -> R<Entry> { self.link_x(ino, dir, name, cx).map(|r| r.0) }
    fn link_x(&self, ino: Ino, dir: Ino, name: &[u8], _: &Cx) -> R<(Entry, PostAttrs)> { names::link(&self.m, self.rw()?, ino.0, dir.0, name) }
    fn unlink(&self, dir: Ino, name: &[u8], rmdir: bool, cx: &Cx) -> R<()> { self.unlink_x(dir, name, rmdir, cx).map(|_| ()) }
    fn unlink_x(&self, dir: Ino, name: &[u8], rmdir: bool, _: &Cx) -> R<PostAttrs> { names::unlink(&self.m, self.rw()?, dir.0, name, rmdir) }
    fn rename(&self, od: Ino, on: &[u8], nd: Ino, nn: &[u8], f: RenameFlags, cx: &Cx) -> R<()> { self.rename_x(od, on, nd, nn, f, cx).map(|_| ()) }
    fn rename_x(&self, od: Ino, on: &[u8], nd: Ino, nn: &[u8], f: RenameFlags, _: &Cx) -> R<PostAttrs> {
        names::rename(&self.m, self.rw()?, od.0, on, nd.0, nn, f)
    }

    fn xattr_get(&self, ino: Ino, ns: XattrNs, name: &[u8], out: &mut Vec<u8>) -> R<usize> {
        let m = self.mount()?;
        let ip = m.iget(ino.0).map_err(|e| Errno(-e))?;
        if ip.d.forkoff == 0 { return Err(fscore::ENODATA); }
        let Some((flags, name)) = disk_name(ns, name) else { return Err(fscore::ENODATA) };
        let v = match attrs(&m, &ip, |xl| xfs_log::attr::attr_get(xl, ip.ino, flags, name))? {
            Some(v) => v,
            None => m.fs.attr_get(&ip, flags, name).map_err(ferr)?,
        };
        let v = v.ok_or(fscore::ENODATA)?;
        *out = if ns == XattrNs::System { fscore::acl::sgi_to_posix_max(&v, fscore::acl::SGI_MAX_V5)? } else { v };
        Ok(out.len())
    }
    fn xattr_list(&self, ino: Ino, out: &mut Vec<u8>) -> R<()> {
        let m = self.mount()?;
        let ip = m.iget(ino.0).map_err(|e| Errno(-e))?;
        if ip.d.forkoff == 0 { return Ok(()); }
        let mut names = Vec::new();
        let full = attrs(&m, &ip, |xl| {
            let mut r = Ok(());
            xfs_log::attr::attr_names(xl, ip.ino, &mut |fl, n| { if r.is_ok() { r = list_name(&mut names, fl, n); } Ok(()) })?;
            Ok(r)
        })?;
        let r = match full {
            Some(r) => { out.append(&mut names); r }
            None => m.fs.attr_names(&ip, |name, flags| list_name(out, flags, name)),
        };
        r.map_err(|e| if matches!(e, Error::Unsupported(_)) { fscore::errno::E2BIG } else { ferr(e) })
    }
    fn xattr_set(&self, ino: Ino, ns: XattrNs, name: &[u8], v: &[u8], flags: u32) -> R<()> {
        self.xattr_change(ino, ns, name, Some(v), flags, &fscore::SetAttr::default())
    }
    fn xattr_remove(&self, ino: Ino, ns: XattrNs, name: &[u8]) -> R<()> { self.xattr_change(ino, ns, name, None, 0, &fscore::SetAttr::default()) }
    fn xattr_change(&self, ino: Ino, ns: XattrNs, name: &[u8], v: Option<&[u8]>, flags: u32, seen: &fscore::SetAttr) -> R<()> {
        names::xattr(&self.m, self.rw()?, ino.0, ns, name, v.map(|v| (v, flags)), seen)
    }
    fn acl_codec(&self) -> fscore::AclCodec { fscore::AclCodec::SgiAcl }
}

impl fscore::RemapOps for XfsFs {
    /// FICLONE and FICLONERANGE, and one destination of FIDEDUPERANGE (EBADE: the data differs). The caller has checked both files and written nothing.
    fn remap_range(&self, s: Ino, so: u64, d: Ino, doff: u64, len: u64, f: fscore::RemapFlags) -> R<u64> {
        if f.0 == fscore::RemapFlags::DEDUPE { return self.file(d)?.dedupe_from(s.0, so, doff, len).map(|_| len); }
        if f.0 != fscore::RemapFlags::CLONE { return Err(fscore::errno::EOPNOTSUPP); }
        let (n, r) = self.file(d)?.clone_from(s.0, so, doff, len);
        r.map(|_| n)
    }
    fn remap_check(&self, s: Ino, so: u64, d: Ino, doff: u64, len: u64) -> R<()> { self.file(d)?.clone_check(s.0, so, doff, len).map(|_| ()) }
}

impl fscore::FileOps for XfsFs {
    /// The whole blocks of the range are shared; the caller copies the rest itself. EOPNOTSUPP: nothing was done, it copies all.
    fn copy_file_range(&self, s: Ino, _: Fh, so: u64, d: Ino, _: Fh, doff: u64, len: u64, _: &Cx) -> R<u64> {
        const NO: Errno = fscore::errno::EOPNOTSUPP;
        if !self.share() { return Err(NO); }
        let (ssize, dsize) = (fscore::InodeOps::getattr(self, s)?.size, fscore::InodeOps::getattr(self, d)?.size);
        let mut n = len.min(ssize.saturating_sub(so));
        // a part of a block only where both files end
        if so + n < ssize || doff.saturating_add(n) < dsize { n -= n % BLOCK as u64; }
        if n == 0 { return Err(NO); }
        match self.file(d)?.clone_from(s.0, so, doff, n) {
            (0, Err(e)) if e == fscore::errno::EINTR || e == fscore::EIO => Err(e),
            (0, _) => Err(NO),
            (n, _) => Ok(n),
        }
    }
    /// The generic layer has written the dirty pages. The size and the times follow, then the log is forced and the device flushed:
    /// what was acknowledged before this call is durable when it returns.
    fn fsync(&self, ino: Ino, _: fscore::Fh, datasync: bool) -> R<()> {
        let Some(rw) = &self.m.rw else { return Ok(()) };
        if self.data() { self.file(ino)?.settle(datasync)?; }
        names::force(rw)
    }
    fn open(&self, ino: Ino, flags: u32, cx: &Cx) -> R<(Fh, OpenFlags)> { self.open_gen(ino, flags, None, cx) }
    /// Without `xfs.rw_data` a read-write mount opens regular files for reading only (EROFS). It counts the opens of an inode, so that one without links is freed at its last close.
    fn open_gen(&self, ino: Ino, flags: u32, gen: Option<u32>, _: &Cx) -> R<(Fh, OpenFlags)> {
        if let Some(rw) = &self.m.rw {
            let ip = names::open(&self.m, rw, ino.0, gen)?;
            if flags as u64 & O_ACCMODE != 0 && !ip.d.is_dir() && !self.data() {
                names::close(&self.m, rw, ino.0);
                return Err(fscore::EROFS);
            }
        }
        Ok(Default::default())
    }
    fn release(&self, ino: Ino, _: Fh) { if let Some(rw) = &self.m.rw { names::close(&self.m, rw, ino.0); } }
    fn fallocate(&self, ino: Ino, mode: u32, off: u64, len: u64) -> R<()> { self.file(ino)?.fallocate(mode, off, len) }
    fn write_file(&self, ino: Ino, _: Fh, off: u64, src: *const u8, len: usize, cx: &Cx) -> R<usize> {
        self.file(ino)?.write(Some(off), src, len, cx).map(|r| r.0)
    }
    fn write_append(&self, ino: Ino, _: Fh, src: *const u8, len: usize, cx: &Cx) -> R<(usize, u64)> { self.file(ino)?.write(None, src, len, cx) }
    fn seek_data_hole(&self, ino: Ino, _: Fh, off: u64, whence: u32, size: u64, _: &Cx) -> R<u64> {
        if self.data() { return self.file(ino)?.seek(off, whence != 3, size); }
        if off >= size { return Err(fscore::errno::ENXIO); }
        Ok(if whence == 3 { off } else { size })
    }
}

impl fscore::AddressSpaceOps for XfsFs {
    fn read_run(&self, ino: Ino, off: u64, buf: &mut [u8]) -> R<usize> {
        let ip = self.run_inode(ino)?;
        // (the home blocks of the block map are old until the log pushes them)
        if self.data() && ip.d.is_reg() { return self.file(ino)?.read_run(off, buf); }
        self.m.fs.read_file(&ip, off, buf).map_err(ferr)
    }
    fn writepages(&self, ino: Ino, pages: &[fscore::DirtyPage]) -> R<()> { self.file(ino)?.writepages(pages) }
    fn wants_page_mkwrite(&self) -> bool { self.data() }
    fn page_mkwrite(&self, ino: Ino, pgoff: u64, _: &Cx) -> R<()> { self.file(ino)?.mkwrite(pgoff) }
    fn cur_size(&self, ino: Ino) -> Option<R<u64>> { Some(fscore::InodeOps::getattr(self, ino).map(|a| a.size)) }
}
