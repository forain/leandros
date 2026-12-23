//! `ExtFs`: an ext2/3/4 volume as an `fscore` file system (read-only).
//!
//! Inode numbers and generations are the volume's own. A directory cookie is the byte position after an entry, so a listing
//! needs no snapshot and can go on at any time. Parsed inodes are cached (bounded); the volume is fenced, so they never change.
use alloc::collections::BTreeMap;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, Ordering};
use ext4_core::fs::{Counts, Options, ROOT_INO};
use ext4_core::inode::{Inode, Time, FL_APPEND, FL_IMMUTABLE, FL_INLINE_DATA};
use ext4_core::sb::Kind;
use ext4_core::{xattr, BlockDev, Error};
use fscore::{
    Attr, Cx, DirKind, DirSink, Entry, Errno, Fh, FsFeatures, FsInfo, Gen, Ino, NewNode, OpenFlags, RenameFlags, SetAttr, StatFs,
    WritePolicy, XattrNs, EEXIST, EFBIG, EINVAL, EIO, EISDIR, ENAMETOOLONG, ENOSPC, ENOTEMPTY, EPERM, ENODATA, ENOENT, ENOMEM, ENOTDIR, ENXIO, EOPNOTSUPP, EROFS, ESTALE, R, S_IFBLK, S_IFCHR,
    TTL_FOREVER, EAGAIN,
};
use spin::Mutex;

use crate::blk::{Blk, BlkRef};
use crate::kenv;
use crate::opts::Opts;
use crate::{kind_name, EUCLEAN};

pub(crate) const MAGIC: u32 = 0xEF53;
/// Inodes kept per mount (about 300 bytes each). A full map is emptied as a whole.
const ICACHE_MAX: usize = 8192;
/// No key for encrypted content.
pub(crate) const ENOKEY: Errno = Errno(126);

pub(crate) struct ExtFs {
    fs: ext4_core::fs::Fs<BlkRef>,
    blk: Arc<Blk>,
    o: Opts,
    name: &'static str,
    icache: Mutex<BTreeMap<u32, Arc<Inode>>>,
    counts: Mutex<Option<Counts>>,
    warned: AtomicBool,
}

pub(crate) fn ns(t: Time) -> i64 {
    t.sec.saturating_mul(1_000_000_000).saturating_add(t.nsec as i64)
}

/// `dev_t` in the Linux encoding (as `vfs_server::makedev`).
fn makedev((major, minor): (u32, u32)) -> u64 {
    let (ma, mi) = (major as u64, minor as u64);
    ((ma & 0xfff) << 8) | (mi & 0xff) | ((mi & !0xff) << 12)
}

pub(crate) fn dir_kind(stored: u8) -> DirKind {
    match stored {
        1 => DirKind::Reg,
        2 => DirKind::Dir,
        3 => DirKind::Chr,
        4 => DirKind::Blk,
        5 => DirKind::Fifo,
        6 => DirKind::Sock,
        7 => DirKind::Lnk,
        _ => DirKind::Unknown,
    }
}

pub(crate) fn errno(e: &Error) -> Errno {
    match e {
        Error::Io => EIO,
        Error::NoMem => ENOMEM,
        Error::NotFound => ENOENT,
        Error::NotDir => ENOTDIR,
        Error::Stale => ESTALE,
        Error::NoKey => ENOKEY,
        Error::Invalid => EINVAL,
        Error::Unsupported(_) => EOPNOTSUPP,
        Error::IsDir => EISDIR,
        Error::Exists => EEXIST,
        Error::NotEmpty => ENOTEMPTY,
        Error::NoSpace | Error::TxFull => ENOSPC,
        Error::NameTooLong => ENAMETOOLONG,
        Error::FileTooBig => EFBIG,
        Error::TooManyLinks => Errno(31),
        Error::Perm => EPERM,
        Error::Again => EAGAIN,
        Error::NoData => ENODATA,
        Error::ReadOnly => EROFS,
        Error::Corrupt(_) | Error::BadCrc(_) | Error::NotExt | Error::Incompat(_) => EUCLEAN,
    }
}

pub(crate) fn attr_of<D: BlockDev>(fs: &ext4_core::fs::Fs<D>, ip: &Inode) -> Attr {
    let mut attributes = 0;
    if fs.no_xattrs(ip) {
        attributes |= fscore::ATTR_NO_ACL;
    }
    if ip.has(FL_IMMUTABLE) {
        attributes |= fscore::ATTR_IMMUTABLE;
    }
    if ip.has(FL_APPEND) {
        attributes |= fscore::ATTR_APPEND;
    }
    // inline content takes no block; Linux reports the sectors it would need, so that no tool takes the file for a hole
    let inline = if ip.has(FL_INLINE_DATA) && ip.is_reg() { ip.size.div_ceil(512) } else { 0 };
    let mode = ip.mode as u32;
    Attr {
        mode,
        nlink: ip.nlink as u32,
        uid: ip.uid,
        gid: ip.gid,
        rdev: if matches!(ip.kind() as u32, S_IFCHR | S_IFBLK) { makedev(ip.rdev()) } else { 0 },
        size: ip.size,
        blocks: ip.blocks.saturating_add(inline),
        blksize: fs.sb.block_size() as u32,
        gen: ip.generation,
        atime_ns: ns(ip.atime),
        mtime_ns: ns(ip.mtime),
        ctime_ns: ns(ip.ctime),
        btime_ns: ns(ip.crtime),
        attributes,
    }
}

/// The stored (index, name) of an attribute; None: this mount does not show the name space.
pub(crate) fn stored<'a>(o: &Opts, space: XattrNs, name: &'a [u8]) -> Option<(u8, &'a [u8])> {
    match space {
        XattrNs::User if o.user_xattr => Some((xattr::USER, name)),
        XattrNs::Trusted => Some((xattr::TRUSTED, name)),
        XattrNs::Security => Some((xattr::SECURITY, name)),
        XattrNs::System if o.acl && name == b"posix_acl_access" => Some((xattr::ACL_ACCESS, b"")),
        XattrNs::System if o.acl && name == b"posix_acl_default" => Some((xattr::ACL_DEFAULT, b"")),
        _ => None,
    }
}

/// Append the names a mount with options `o` shows of `all`.
pub(crate) fn list_xattrs(o: &Opts, all: &[xattr::Xattr], out: &mut Vec<u8>) -> R<()> {
    for x in all {
        let (prefix, name): (&[u8], &[u8]) = match x.index {
            xattr::USER if o.user_xattr => (b"user.", &x.name),
            xattr::TRUSTED => (b"trusted.", &x.name),
            xattr::SECURITY => (b"security.", &x.name),
            xattr::ACL_ACCESS if o.acl => (b"system.posix_acl_access", b""),
            xattr::ACL_DEFAULT if o.acl => (b"system.posix_acl_default", b""),
            _ => continue, // inline data and the encryption context are the file system's own
        };
        out.try_reserve(prefix.len() + name.len() + 1).map_err(|_| ENOMEM)?;
        out.extend_from_slice(prefix);
        out.extend_from_slice(name);
        out.push(0);
    }
    Ok(())
}

impl ExtFs {
    pub(crate) fn open(blk: Arc<Blk>, o: Opts, kind: Kind) -> Result<ExtFs, Error> {
        let fs = ext4_core::fs::Fs::open(BlkRef(blk.clone()), Options { kind, noload: o.noload })?;
        let name = kind_name(kind);
        let sb = &fs.sb;
        let mut line = alloc::format!("[EXT4] {} mounted read-only, {} blocks of {} bytes, {} groups", name, sb.blocks_count, sb.block_size(), sb.groups);
        let (tx, blocks) = fs.replayed();
        if tx != 0 {
            line += &alloc::format!(", log replayed in memory: {} transactions, {} blocks", tx, blocks);
        } else if o.noload && sb.has_incompat(ext4_core::sb::INCOMPAT_RECOVER) {
            line += ", log NOT replayed (noload): files may be inconsistent";
        }
        if fs.fast_commits() != 0 {
            line += &alloc::format!(", {} fast commits", fs.fast_commits());
        }
        if fs.replay_cut() {
            line += ", the last transaction of the log had a wrong checksum and was left out";
        }
        if sb.unknown_ro() != 0 {
            line += &alloc::format!(", unknown read-only-compatible features {:#x}", sb.unknown_ro());
        }
        line += ", device never written\n";
        kenv::log(&line);
        Ok(ExtFs { fs, blk, o, name, icache: Mutex::new(BTreeMap::new()), counts: Mutex::new(None), warned: AtomicBool::new(false) })
    }

    /// The errno of a library error; the first damage found on this mount is logged.
    fn err(&self, e: Error) -> Errno {
        let r = errno(&e);
        if r == EUCLEAN && !self.warned.swap(true, Ordering::Relaxed) {
            kenv::log(&alloc::format!("[EXT4] {}: {}\n", self.name, e));
        }
        r
    }

    fn inode(&self, ino: Ino) -> R<Arc<Inode>> {
        let n = u32::try_from(ino.0).map_err(|_| ESTALE)?;
        if let Some(ip) = self.icache.lock().get(&n) {
            return Ok(ip.clone());
        }
        let ip = Arc::new(self.fs.inode(n).map_err(|e| self.err(e))?);
        let mut g = self.icache.lock();
        // an inode can be as large as a block of 64 KiB on the volume, and is kept as it is there: at most 8 MiB of them
        let max = ICACHE_MAX.min((8 << 20) / (300 + self.fs.sb.inode_size as usize));
        let old = if g.len() >= max { core::mem::take(&mut *g) } else { BTreeMap::new() };
        g.insert(n, ip.clone());
        drop(g);
        drop(old);
        Ok(ip)
    }

    fn attr(&self, ip: &Inode) -> Attr {
        attr_of(&self.fs, ip)
    }

    fn entry(&self, ip: &Inode) -> Entry {
        let attr = self.attr(ip);
        Entry { ino: Ino(ip.ino as u64), gen: Gen(attr.gen), attr, entry_ttl_ns: TTL_FOREVER, attr_ttl_ns: TTL_FOREVER }
    }
}

impl Drop for ExtFs {
    fn drop(&mut self) {
        let (h, m) = (self.blk.hits.load(Ordering::Relaxed), self.blk.misses.load(Ordering::Relaxed));
        kenv::log(&alloc::format!("[EXT4] unmounted (cache hits {} misses {})\n", h, m));
    }
}

impl fscore::SuperOps for ExtFs {
    fn info(&self) -> FsInfo {
        let acl = if self.o.acl { FsFeatures::ACL } else { 0 };
        FsInfo {
            magic: MAGIC,
            name: self.name,
            features: FsFeatures(FsFeatures::RDONLY | FsFeatures::XATTR | FsFeatures::EXPORT | FsFeatures::PCREAD | acl),
            wpolicy: WritePolicy::Through,
            blksize: self.fs.sb.block_size() as u32,
            max_file: (u32::MAX as u64) << self.fs.sb.block_bits,
            time_gran_ns: if self.fs.sb.inode_size > 128 { 1 } else { 1_000_000_000 },
            name_max: 255,
        }
    }
    fn root(&self) -> Ino {
        Ino(ROOT_INO as u64)
    }
    fn statfs(&self) -> R<StatFs> {
        let known = *self.counts.lock();
        let c = match known {
            Some(c) => c,
            None => {
                let c = self.fs.counts(self.o.minixdf).map_err(|e| self.err(e))?;
                *self.counts.lock() = Some(c);
                c
            }
        };
        let bs = self.fs.sb.block_size() as u32;
        Ok(StatFs {
            magic: MAGIC,
            bsize: bs,
            blocks: c.blocks,
            bfree: c.free,
            bavail: c.avail,
            files: c.inodes,
            ffree: c.free_inodes,
            namelen: 255,
            frsize: bs,
            flags: 0,
        })
    }
    fn sync_fs(&self, _wait: bool) -> R<()> {
        Ok(())
    }
    fn iget(&self, ino: Ino, gen: Gen) -> R<Attr> {
        let ip = self.inode(ino)?;
        if ip.generation != gen.0 {
            return Err(ESTALE);
        }
        Ok(self.attr(&ip))
    }
    fn drop_block_caches(&self) {
        self.drop_block_caches_counted();
    }
    fn drop_block_caches_counted(&self) -> (usize, usize) {
        let old = core::mem::take(&mut *self.icache.lock());
        (self.blk.drop_caches() + old.len(), 0)
    }
}

impl fscore::InodeOps for ExtFs {
    fn lookup(&self, dir: Ino, name: &[u8], _cx: &Cx) -> R<Entry> {
        let dp = self.inode(dir)?;
        let n = self.fs.lookup(&dp, name).map_err(|e| self.err(e))?;
        if name != b"." && name != b".." && (n == dp.ino || n == ROOT_INO) {
            // a directory inside itself: a walk over the tree would never end
            return Err(self.err(Error::Corrupt("a directory entry names its own directory or the root")));
        }
        match self.inode(Ino(n as u64)) {
            // the name exists and its inode does not: damage, not a missing file
            Err(e) if e == ESTALE => Err(self.err(Error::Corrupt("a directory entry names a free inode"))),
            r => Ok(self.entry(&*r?)),
        }
    }
    fn getattr(&self, ino: Ino) -> R<Attr> {
        Ok(self.attr(&*self.inode(ino)?))
    }
    fn setattr(&self, _: Ino, _: &SetAttr, _: &Cx) -> R<Attr> {
        Err(EROFS)
    }
    fn readdir(&self, dir: Ino, cookie: u64, _plus: bool, sink: &mut dyn DirSink) -> R<()> {
        let dp = self.inode(dir)?;
        self.fs.readdir(&dp, cookie, &mut |name, ino, ft, next| sink.push(name, Ino(ino as u64), dir_kind(ft), next, None)).map_err(|e| self.err(e))
    }
    fn readlink(&self, ino: Ino, out: &mut Vec<u8>) -> R<()> {
        *out = self.fs.readlink(&*self.inode(ino)?).map_err(|e| self.err(e))?;
        Ok(())
    }
    fn create(&self, _: Ino, _: &[u8], _: NewNode<'_>, _: u32, _: &Cx) -> R<Entry> {
        Err(EROFS)
    }
    fn link(&self, _: Ino, _: Ino, _: &[u8], _: &Cx) -> R<Entry> {
        Err(EROFS)
    }
    fn unlink(&self, _: Ino, _: &[u8], _: bool, _: &Cx) -> R<()> {
        Err(EROFS)
    }
    fn rename(&self, _: Ino, _: &[u8], _: Ino, _: &[u8], _: RenameFlags, _: &Cx) -> R<()> {
        Err(EROFS)
    }
    fn xattr_get(&self, ino: Ino, space: XattrNs, name: &[u8], out: &mut Vec<u8>) -> R<usize> {
        let ip = self.inode(ino)?;
        let (index, name) = stored(&self.o, space, name).ok_or(EOPNOTSUPP)?;
        if self.fs.no_xattrs(&ip) {
            return Err(ENODATA);
        }
        let all = self.fs.xattrs(&ip).map_err(|e| self.err(e))?;
        let x = all.iter().find(|x| x.index == index && x.name == name).ok_or(ENODATA)?;
        let v = self.fs.xattr_value(&ip, x).map_err(|e| self.err(e))?;
        *out = if matches!(space, XattrNs::System) { xattr::acl_to_posix(&v).map_err(|e| self.err(e))? } else { v };
        Ok(out.len())
    }
    fn xattr_list(&self, ino: Ino, out: &mut Vec<u8>) -> R<()> {
        let ip = self.inode(ino)?;
        list_xattrs(&self.o, &self.fs.xattrs(&ip).map_err(|e| self.err(e))?, out)
    }
    fn xattr_set(&self, _: Ino, _: XattrNs, _: &[u8], _: &[u8], _: u32) -> R<()> {
        Err(EROFS)
    }
    fn xattr_remove(&self, _: Ino, _: XattrNs, _: &[u8]) -> R<()> {
        Err(EROFS)
    }
}

impl fscore::FileOps for ExtFs {
    fn open(&self, ino: Ino, flags: u32, _cx: &Cx) -> R<(Fh, OpenFlags)> {
        const O_ACCMODE: u32 = 3;
        const O_TRUNC: u32 = 0o1000;
        let ip = self.inode(ino)?;
        if ip.is_reg() && flags & (O_ACCMODE | O_TRUNC) != 0 {
            return Err(EROFS);
        }
        // Linux refuses the open of an encrypted file without its key, not the first read
        if ip.is_reg() && ip.has(ext4_core::inode::FL_ENCRYPT) {
            return Err(ENOKEY);
        }
        Ok(Default::default())
    }
    fn fsync(&self, _: Ino, _: Fh, _: bool) -> R<()> {
        Ok(())
    }
    fn fallocate(&self, _: Ino, _: u32, _: u64, _: u64) -> R<()> {
        Err(EROFS)
    }
    fn seek_data_hole(&self, ino: Ino, _fh: Fh, off: u64, whence: u32, size: u64, _cx: &Cx) -> R<u64> {
        if off >= size {
            return Err(ENXIO);
        }
        self.fs.seek(&*self.inode(ino)?, off, whence == 3).map_err(|e| self.err(e))?.ok_or(ENXIO)
    }
}

impl fscore::AddressSpaceOps for ExtFs {
    fn read_run(&self, ino: Ino, off: u64, buf: &mut [u8]) -> R<usize> {
        self.fs.read(&*self.inode(ino)?, off, buf).map_err(|e| self.err(e))
    }
}
