//! `XfsFs`: the read-only XFS volume as an `fscore` filesystem (lane fswalk). Everything the
//! old server did by hand (path walk, permissions, open files, stat, getdents, xattr gates) is
//! `fscore::serve` now; this file only maps trait calls onto `xfs-core`.
use super::*;
use fscore::{
    Attr, DirKind, DirSink, Entry, Errno, FsFeatures, FsInfo, Gen, Ino, StatFs, WritePolicy, XattrNs,
    TTL_FOREVER, R,
};

const SGI_ACL_FILE: &[u8] = b"SGI_ACL_FILE";
const SGI_ACL_DEFAULT: &[u8] = b"SGI_ACL_DEFAULT";
const ATTR_BAD: u8 = ATTR_PARENT | ATTR_INCOMPLETE;

pub(crate) struct XfsFs {
    m: Arc<XMount>,
    /// Recently listed directories keyed by inode (cookie = entry index + 1): a getdents sequence
    /// reads the on-disk directory once, not once per buffer, and one directory being listed does
    /// not evict another's snapshot (cookie 0 refreshes). Small LRU, most recent last.
    dents: Mutex<Vec<(u64, Arc<Vec<xfs_core::read::DirEnt>>)>>,
    /// Parsed inodes the page-cache fills read through (one `read_run` per readahead run: the kernel's
    /// generic read path calls it per run, not once per read). The volume is read-only and fenced, so an
    /// inode never changes while mounted; cleared by drop_caches. Small LRU, most recent last.
    runs: Mutex<Vec<(u64, Arc<Inode>)>>,
}

impl XfsFs {
    pub(crate) fn new(m: &Arc<XMount>) -> XfsFs { XfsFs { m: m.clone(), dents: Mutex::new(Vec::new()), runs: Mutex::new(Vec::new()) } }
    fn mount(&self) -> R<Arc<XMount>> { Ok(self.m.clone()) }
    fn run_inode(&self, ino: Ino) -> R<Arc<Inode>> {
        if let Some(e) = self.runs.lock().iter().find(|e| e.0 == ino.0) { return Ok(e.1.clone()); }
        let ip = self.m.iget(ino.0).map_err(|e| Errno(-e))?;
        let mut g = self.runs.lock();
        if g.len() >= 8 { g.remove(0); }
        g.push((ino.0, ip.clone()));
        Ok(ip)
    }
}

fn ferr(e: Error) -> Errno { Errno(-errno_of(e)) }
fn ns_of(t: xfs_core::inode::Timestamp) -> i64 { t.sec.saturating_mul(1_000_000_000).saturating_add(t.nsec as i64) }

fn attr_of(m: &XMount, ip: &Inode) -> Attr {
    let d = &ip.d;
    let rdev = if matches!(d.mode & S_IFMT, 0o020000 | 0o060000) {
        let (ma, mi) = ip.rdev(&m.fs.sb);
        kenv::makedev(ma, mi)
    } else { 0 };
    Attr {
        mode: d.mode as u32, nlink: d.nlink, uid: d.uid, gid: d.gid, rdev, size: d.size,
        blocks: d.nblocks * (m.fs.sb.blocksize as u64 / 512), blksize: BLOCK as u32,
        atime_ns: ns_of(d.atime), mtime_ns: ns_of(d.mtime), ctime_ns: ns_of(d.ctime), btime_ns: ns_of(d.crtime),
        attributes: 0, gen: d.gen,
    }
}

fn entry_of(m: &XMount, ip: &Inode) -> Entry {
    let attr = attr_of(m, ip);
    Entry { ino: Ino(ip.ino), gen: Gen(attr.gen), attr, entry_ttl_ns: TTL_FOREVER, attr_ttl_ns: TTL_FOREVER }
}

fn dirkind(ftype: u8) -> DirKind {
    match ftype { 1 => DirKind::Reg, 2 => DirKind::Dir, 3 => DirKind::Chr, 4 => DirKind::Blk, 5 => DirKind::Fifo,
                  6 => DirKind::Sock, 7 => DirKind::Lnk, _ => DirKind::Unknown }
}

/// The on-disk attribute that holds (`ns`, `name`) and how a value is turned into the wire form.
fn want_attr(at: &xfs_core::read::AttrEnt, ns: XattrNs, name: &[u8]) -> bool {
    if at.flags & ATTR_BAD != 0 { return false; }
    let root = at.flags & ATTR_ROOT != 0;
    let sec = at.flags & ATTR_SECURE != 0;
    let acl = root && (at.name == SGI_ACL_FILE || at.name == SGI_ACL_DEFAULT);
    match ns {
        XattrNs::User => !root && !sec && at.name == name,
        XattrNs::Security => sec && at.name == name,
        XattrNs::Trusted => root && !acl && at.name == name,
        XattrNs::System => {
            root && ((name == b"posix_acl_access" && at.name == SGI_ACL_FILE)
                  || (name == b"posix_acl_default" && at.name == SGI_ACL_DEFAULT))
        }
    }
}

impl fscore::SuperOps for XfsFs {
    fn info(&self) -> FsInfo {
        FsInfo {
            magic: XFS_SUPER_MAGIC as u32, name: "xfs",
            features: FsFeatures(FsFeatures::RDONLY | FsFeatures::XATTR | FsFeatures::ACL | FsFeatures::EXPORT | FsFeatures::BIGINO | FsFeatures::PCREAD),
            wpolicy: WritePolicy::Through, blksize: BLOCK as u32, max_file: i64::MAX as u64, time_gran_ns: 1, name_max: 255,
        }
    }
    fn root(&self) -> Ino { self.mount().map(|m| Ino(m.fs.sb.rootino)).unwrap_or(Ino(0)) }
    fn statfs(&self) -> R<StatFs> {
        let m = self.mount()?;
        let sb = &m.fs.sb;
        Ok(StatFs {
            magic: XFS_SUPER_MAGIC as u32, bsize: sb.blocksize, blocks: sb.dblocks.max(1),
            bfree: sb.fdblocks.min(sb.dblocks), bavail: sb.fdblocks.min(sb.dblocks),
            files: sb.icount + sb.ifree, ffree: sb.ifree, namelen: 255, frsize: sb.blocksize, flags: 0,
        })
    }
    fn sync_fs(&self, _wait: bool) -> R<()> { Ok(()) }
    fn drop_block_caches(&self) { self.drop_block_caches_counted(); }
    fn drop_block_caches_counted(&self) -> (usize, usize) {
        let mut r = self.runs.lock(); let nr = r.len(); r.clear(); drop(r);
        { self.m.fs.forget_verified(); (self.m.fs.dev().drop_cache() + nr + self.m.drop_icache(), 0) }
    }
    fn iget(&self, ino: Ino, gen: Gen) -> R<Attr> {
        let m = self.mount()?;
        let ip = m.iget(ino.0).map_err(|e| if e == EIO { fscore::ESTALE } else { Errno(-e) })?;
        if ip.d.gen != gen.0 || ip.d.nlink == 0 { return Err(fscore::ESTALE); }
        Ok(attr_of(&m, &ip))
    }
}

impl fscore::InodeOps for XfsFs {
    fn lookup(&self, dir: Ino, name: &[u8], _cx: &fscore::Cx) -> R<Entry> {
        let m = self.mount()?;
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
    fn setattr(&self, _: Ino, _: &fscore::SetAttr, _: &fscore::Cx) -> R<Attr> { Err(fscore::EROFS) }
    fn readdir(&self, dir: Ino, cookie: u64, _plus: bool, sink: &mut dyn DirSink) -> R<()> {
        let m = self.mount()?;
        let cached = if cookie == 0 { None } else { self.dents.lock().iter().find(|c| c.0 == dir.0).map(|c| c.1.clone()) };
        let ents = match cached {
            Some(v) => v,
            None => {
                let ip = m.iget(dir.0).map_err(|e| Errno(-e))?;
                let v = Arc::new(m.fs.readdir(&ip).map_err(ferr)?);
                let mut g = self.dents.lock();
                g.retain(|c| c.0 != dir.0);
                if g.len() >= 16 { g.remove(0); }
                g.push((dir.0, v.clone()));
                v
            }
        };
        let mut i = cookie as usize;
        while i < ents.len() {
            let en = &ents[i];
            if !sink.push(&en.name, Ino(en.ino), dirkind(en.ftype), (i + 1) as u64, None) { break; }
            i += 1;
        }
        Ok(())
    }
    fn readlink(&self, ino: Ino, out: &mut Vec<u8>) -> R<()> {
        let m = self.mount()?;
        let ip = m.iget(ino.0).map_err(|e| Errno(-e))?;
        if !ip.d.is_symlink() { return Err(fscore::EINVAL); }
        *out = m.fs.readlink(&ip).map_err(ferr)?;
        Ok(())
    }
    fn create(&self, _: Ino, _: &[u8], _: fscore::NewNode<'_>, _: u32, _: &fscore::Cx) -> R<Entry> { Err(fscore::EROFS) }
    fn link(&self, _: Ino, _: Ino, _: &[u8], _: &fscore::Cx) -> R<Entry> { Err(fscore::EROFS) }
    fn unlink(&self, _: Ino, _: &[u8], _: bool, _: &fscore::Cx) -> R<()> { Err(fscore::EROFS) }
    fn rename(&self, _: Ino, _: &[u8], _: Ino, _: &[u8], _: fscore::RenameFlags, _: &fscore::Cx) -> R<()> { Err(fscore::EROFS) }

    fn xattr_get(&self, ino: Ino, ns: XattrNs, name: &[u8], out: &mut Vec<u8>) -> R<usize> {
        let m = self.mount()?;
        let ip = m.iget(ino.0).map_err(|e| Errno(-e))?;
        if ip.d.forkoff == 0 { return Err(fscore::ENODATA); }
        let attrs = m.fs.attr_list(&ip).map_err(ferr)?;
        for at in attrs.iter().filter(|a| want_attr(a, ns, name)) {
            let v = if ns == XattrNs::System { fscore::acl::sgi_to_posix_max(&at.value, fscore::acl::SGI_MAX_V5)? } else { at.value.clone() };
            out.clear();
            out.extend_from_slice(&v);
            return Ok(v.len());
        }
        Err(fscore::ENODATA)
    }
    fn xattr_list(&self, ino: Ino, out: &mut Vec<u8>) -> R<()> {
        let m = self.mount()?;
        let ip = m.iget(ino.0).map_err(|e| Errno(-e))?;
        if ip.d.forkoff == 0 { return Ok(()); }
        for at in m.fs.attr_list(&ip).map_err(ferr)? {
            if at.flags & ATTR_BAD != 0 { continue; }
            if at.flags & ATTR_ROOT != 0 && at.name == SGI_ACL_FILE { out.extend_from_slice(b"system.posix_acl_access\0"); continue; }
            if at.flags & ATTR_ROOT != 0 && at.name == SGI_ACL_DEFAULT { out.extend_from_slice(b"system.posix_acl_default\0"); continue; }
            let Some(full) = xattr_full_name(at.flags, &at.name) else { continue };
            out.extend_from_slice(&full);
            out.push(0);
        }
        Ok(())
    }
    fn acl_codec(&self) -> fscore::AclCodec { fscore::AclCodec::SgiAcl }
}

impl fscore::FileOps for XfsFs {
    fn fsync(&self, _: Ino, _: fscore::Fh, _: bool) -> R<()> { Ok(()) }
}

impl fscore::AddressSpaceOps for XfsFs {
    fn read_run(&self, ino: Ino, off: u64, buf: &mut [u8]) -> R<usize> {
        let ip = self.run_inode(ino)?;
        self.m.fs.read_file(&ip, off, buf).map_err(ferr)
    }
}
