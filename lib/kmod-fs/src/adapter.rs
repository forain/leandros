//! Kernel side: `ModFs`, an `fscore::Fs` rebuilt from a module's `KFsOps` table.
//!
//! The table is copied into kernel memory (only the `size` bytes the module's layout has, the rest
//! is empty). Calls do not take the module gate: the superblock is counted against its module
//! (`pin`, dropped after `kill_sb`), so the module cannot unload while this object lives.
use alloc::boxed::Box;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::any::Any;
use fscore::*;

use crate::abi::*;

pub struct ModFs {
    ops: KFsOps,
    sb: usize,
    info: FsInfo,
    flags: u32,
    /// Dropped after `kill_sb` returned: the kernel's count of live superblocks of the module.
    _pin: Option<Box<dyn Any + Send + Sync>>,
}
unsafe impl Send for ModFs {}
unsafe impl Sync for ModFs {}

/// Copy a module's table into `KFsOps` (slots past its `size` stay empty).
pub fn copy_ops(p: *const KFsOps) -> KFsOps {
    let mut o = KFsOps::EMPTY;
    let n = (unsafe { (*p).size } as usize).min(core::mem::size_of::<KFsOps>());
    unsafe { core::ptr::copy_nonoverlapping(p as *const u8, &mut o as *mut KFsOps as *mut u8, n); }
    o.size = n as u32;
    o
}

impl ModFs {
    /// Wrap the superblock `ksb` a type's `get_tree` produced. `name` is the type's kernel-owned name.
    /// On failure the superblock is released (`kill_sb`) and the pin is dropped.
    pub fn new(name: &'static str, ksb: KSb, pin: Option<Box<dyn Any + Send + Sync>>) -> Result<ModFs, Errno> {
        if ksb.ops.is_null() { return Err(EIO); }
        let ops = copy_ops(ksb.ops);
        let mut fs = ModFs {
            ops, sb: ksb.sb, flags: 0, _pin: pin,
            info: FsInfo { magic: 0, name, features: FsFeatures(0), wpolicy: WritePolicy::Through, blksize: 4096, max_file: i64::MAX as u64, time_gran_ns: 1, name_max: 255 },
        };
        // Dropping `fs` on the early return calls kill_sb.
        let Some(f) = fs.ops.info else { return Err(EIO) };
        let mut k = KFsInfo::default();
        f(fs.sb, &mut k);
        fs.flags = k.flags;
        fs.info = FsInfo {
            magic: k.magic, name, features: FsFeatures(k.features),
            wpolicy: match k.wpolicy { 1 => WritePolicy::Back, 2 => WritePolicy::Memory, _ => WritePolicy::Through },
            blksize: k.blksize, max_file: k.max_file, time_gran_ns: k.time_gran_ns, name_max: k.name_max,
        };
        Ok(fs)
    }
}

impl Drop for ModFs {
    fn drop(&mut self) { if let Some(f) = self.ops.kill_sb { f(self.sb); } }
}

#[inline]
fn e(r: i32) -> Errno { Errno(if r < 0 { -r } else { EIO.0 }) }

extern "C" fn vec_push(ctx: usize, data: *const u8, len: usize) -> i32 {
    let v = unsafe { &mut *(ctx as *mut Vec<u8>) };
    v.extend_from_slice(unsafe { core::slice::from_raw_parts(data, len) });
    0
}
fn with_sink<T>(out: &mut Vec<u8>, f: impl FnOnce(&KSink) -> T) -> T {
    let s = KSink { ctx: out as *mut Vec<u8> as usize, push: vec_push };
    f(&s)
}

extern "C" fn dir_push(ctx: usize, name: *const u8, nlen: usize, ino: u64, kind: u32, next: u64, plus: *const Entry) -> i32 {
    let sink = unsafe { &mut *(ctx as *mut &mut dyn DirSink) };
    let k = match kind { 1 => DirKind::Fifo, 2 => DirKind::Chr, 4 => DirKind::Dir, 6 => DirKind::Blk, 8 => DirKind::Reg, 10 => DirKind::Lnk, 12 => DirKind::Sock, _ => DirKind::Unknown };
    let n = if nlen == 0 { &[][..] } else { unsafe { core::slice::from_raw_parts(name, nlen) } };
    let p = if plus.is_null() { None } else { Some(unsafe { *plus }) };
    sink.push(n, Ino(ino), k, next, p) as i32
}

impl SuperOps for ModFs {
    fn info(&self) -> FsInfo { self.info }
    fn root(&self) -> Ino { Ino(self.ops.root.map_or(1, |f| f(self.sb))) }
    fn statfs(&self) -> R<StatFs> {
        let f = self.ops.statfs.ok_or(EOPNOTSUPP)?;
        let mut o = StatFs::default();
        match f(self.sb, &mut o) { 0 => Ok(o), r => Err(e(r)) }
    }
    fn sync_fs(&self, wait: bool) -> R<()> {
        match self.ops.sync_fs { None => Ok(()), Some(f) => match f(self.sb, wait as u32) { 0 => Ok(()), r => Err(e(r)) } }
    }
    fn iget(&self, ino: Ino, gen: Gen) -> R<Attr> {
        let f = self.ops.iget.ok_or(EOPNOTSUPP)?;
        let mut a = Attr::default();
        match f(self.sb, ino.0, gen.0, &mut a) { 0 => Ok(a), r => Err(e(r)) }
    }
    fn evict(&self, ino: Ino, n: u64) { if let Some(f) = self.ops.evict { f(self.sb, ino.0, n) } }
    fn drop_caches(&self, level: u32) { if let Some(f) = self.ops.drop_caches { f(self.sb, level) } }
    fn drop_block_caches(&self) { if let Some(f) = self.ops.drop_block_caches { f(self.sb) } }
    fn trait_mutations(&self) -> bool { self.flags & KFSI_TRAIT_MUT != 0 }
    fn atomic_trunc(&self) -> bool { self.flags & KFSI_ATOMIC_TRUNC != 0 }
    fn has_ioctl(&self) -> bool { self.flags & KFSI_HAS_IOCTL != 0 }
}

impl InodeOps for ModFs {
    fn lookup(&self, dir: Ino, name: &[u8], cx: &Cx) -> R<Entry> {
        let f = self.ops.lookup.ok_or(ENOENT)?;
        let mut o = core::mem::MaybeUninit::<Entry>::zeroed();
        match f(self.sb, dir.0, name.as_ptr(), name.len(), cx, o.as_mut_ptr()) { 0 => Ok(unsafe { o.assume_init() }), r => Err(e(r)) }
    }
    fn getattr(&self, ino: Ino) -> R<Attr> {
        let f = self.ops.getattr.ok_or(EOPNOTSUPP)?;
        let mut a = Attr::default();
        match f(self.sb, ino.0, &mut a) { 0 => Ok(a), r => Err(e(r)) }
    }
    fn setattr(&self, _: Ino, _: &SetAttr, _: &Cx) -> R<Attr> { Err(EROFS) }
    fn readdir(&self, dir: Ino, cookie: u64, plus: bool, sink: &mut dyn DirSink) -> R<()> {
        let f = self.ops.readdir.ok_or(ENOTDIR)?;
        let mut s: &mut dyn DirSink = sink;
        let k = KDirSink { ctx: &mut s as *mut &mut dyn DirSink as usize, push: dir_push };
        match f(self.sb, dir.0, cookie, plus as u32, &k) { 0 => Ok(()), r => Err(e(r)) }
    }
    fn readlink(&self, ino: Ino, out: &mut Vec<u8>) -> R<()> {
        let f = self.ops.readlink.ok_or(EINVAL)?;
        match with_sink(out, |s| f(self.sb, ino.0, s)) { 0 => Ok(()), r => Err(e(r)) }
    }
    fn create(&self, _: Ino, _: &[u8], _: NewNode<'_>, _: u32, _: &Cx) -> R<Entry> { Err(EROFS) }
    fn link(&self, _: Ino, _: Ino, _: &[u8], _: &Cx) -> R<Entry> { Err(EROFS) }
    fn unlink(&self, _: Ino, _: &[u8], _: bool, _: &Cx) -> R<()> { Err(EROFS) }
    fn rename(&self, _: Ino, _: &[u8], _: Ino, _: &[u8], _: RenameFlags, _: &Cx) -> R<()> { Err(EROFS) }
    fn xattr_get(&self, ino: Ino, ns: XattrNs, name: &[u8], out: &mut Vec<u8>) -> R<usize> {
        let f = self.ops.xattr_get.ok_or(EOPNOTSUPP)?;
        let n = match ns { XattrNs::User => 0, XattrNs::Trusted => 1, XattrNs::Security => 2, XattrNs::System => 3 };
        match with_sink(out, |s| f(self.sb, ino.0, n, name.as_ptr(), name.len(), s)) {
            r if r >= 0 => Ok(r as usize),
            r => Err(Errno((-r) as i32)),
        }
    }
    fn xattr_list(&self, ino: Ino, out: &mut Vec<u8>) -> R<()> {
        let Some(f) = self.ops.xattr_list else { return Ok(()) };
        match with_sink(out, |s| f(self.sb, ino.0, s)) { 0 => Ok(()), r => Err(e(r)) }
    }
    fn acl_codec(&self) -> AclCodec {
        match self.ops.acl_codec.map_or(0, |f| f(self.sb)) { 1 => AclCodec::F2fsCompact, 2 => AclCodec::SgiAcl, _ => AclCodec::LinuxXattr }
    }
}

impl FileOps for ModFs {
    fn open(&self, ino: Ino, flags: u32, cx: &Cx) -> R<(Fh, OpenFlags)> {
        let Some(f) = self.ops.open else { return Ok(Default::default()) };
        let (mut fh, mut of) = (0u64, 0u32);
        match f(self.sb, ino.0, flags, cx, &mut fh, &mut of) { 0 => Ok((Fh(fh), OpenFlags(of))), r => Err(e(r)) }
    }
    fn flush(&self, ino: Ino, fh: Fh) -> R<()> {
        match self.ops.flush { None => Ok(()), Some(f) => match f(self.sb, ino.0, fh.0) { 0 => Ok(()), r => Err(e(r)) } }
    }
    fn release(&self, ino: Ino, fh: Fh) { if let Some(f) = self.ops.release { f(self.sb, ino.0, fh.0) } }
    fn fsync(&self, ino: Ino, fh: Fh, datasync: bool) -> R<()> {
        match self.ops.fsync { None => Ok(()), Some(f) => match f(self.sb, ino.0, fh.0, datasync as u32) { 0 => Ok(()), r => Err(e(r)) } }
    }
}

impl AddressSpaceOps for ModFs {
    fn read_run(&self, ino: Ino, off: u64, buf: &mut [u8]) -> R<usize> {
        let f = self.ops.read_run.ok_or(EOPNOTSUPP)?;
        match f(self.sb, ino.0, off, buf.as_mut_ptr(), buf.len()) {
            r if r >= 0 => Ok(r as usize),
            r => Err(Errno((-r) as i32)),
        }
    }
}

/// Convenience for the kernel: the adapter as the object `Serve` holds.
pub fn into_fs(m: ModFs) -> Arc<dyn Fs> { Arc::new(m) }
