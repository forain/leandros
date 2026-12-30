//! The filesystem trait set (fscommon.md sec. 3). One object per superblock
//! implements [`Fs`]; a mount holds one `Arc<dyn Fs>`.
//!
//! Contract: fscore checks permission (MAY_EXEC per component, sticky, ACL)
//! **before** a trait call; a filesystem never re-checks. fscore holds no lock
//! across a trait call except the inode `io_lock` (shared read/DIO, exclusive
//! write/truncate/remap/fallocate) and the directory `dir_lock` for namespace
//! ops; a filesystem may keep its own big lock inside.
use alloc::sync::Arc;
use alloc::vec::Vec;

use crate::errno::*;
use crate::types::*;

pub trait FsType: Send + Sync {
    fn name(&self) -> &'static str;
    fn flags(&self) -> FsTypeFlags;
    fn params(&self) -> &'static [FsParam];
    fn get_tree(&self, ctx: &FsContext) -> R<Arc<dyn Fs>>;
}

pub trait Fs: SuperOps + InodeOps + FileOps + AddressSpaceOps + Send + Sync {}
impl<T: SuperOps + InodeOps + FileOps + AddressSpaceOps + Send + Sync> Fs for T {}

pub trait SuperOps {
    fn info(&self) -> FsInfo;
    fn root(&self) -> Ino;
    fn statfs(&self) -> R<StatFs>;
    fn sync_fs(&self, wait: bool) -> R<()>;
    /// `sync_fs(true)` for a caller who may be killed while it runs (sync, syncfs, the sync before an unmount): one that can take
    /// long asks `killed` between two steps and ends with EINTR. What is left stays for the next sync.
    fn sync_fs_killable(&self, _killed: &dyn Fn() -> bool) -> R<()> { self.sync_fs(true) }
    fn reconfigure(&self, _ctx: &FsContext) -> R<()> { Err(EINVAL) }
    /// Handles: ESTALE on generation mismatch.
    fn iget(&self, ino: Ino, gen: Gen) -> R<Attr>;
    /// Inode release; FUSE FORGET batching.
    fn evict(&self, _ino: Ino, _nlookup: u64) {}
    /// The kernel created the `Serve` of this mount (a `fscore::serve::Serve` behind `Any`). Filesystems that call
    /// back into it (invalidation, seeding) keep it; the default ignores it.
    /// Module superblocks: the kernel created this mount's `Serve`; `sb` is the superblock handle the module passes to
    /// the `kapi_serve_*` callbacks (invalidate, seed, ...). Only called for filesystems loaded as modules.
    fn bind_kernel_serve(&self, _sb: usize) {}
    fn bind_serve(&self, _serve: alloc::sync::Weak<dyn core::any::Any + Send + Sync>) {}
    fn drop_caches(&self, _level: u32) {}
    /// `echo 2 > /proc/sys/vm/drop_caches`: forget the filesystem's own private metadata / block caches
    /// (the page cache and the generic dentry/inode caches are the kernel's). Default: nothing.
    fn drop_block_caches(&self) {}
    /// Same, synchronous, with counts `(dropped, kept)` of its cache slots (kept: dirty/pinned). Default: calls
    /// `drop_block_caches` and reports nothing.
    fn drop_block_caches_counted(&self) -> (usize, usize) { self.drop_block_caches(); (0, 0) }
    fn shutdown(&self) {}
    /// umount(2) with MNT_FORCE (Linux `umount_begin`), before it is known whether the mount is busy: a file system that waits for a
    /// server ends the waiting calls and starts no new ones. Must not wait. Default: nothing, a local one has nobody to wait for.
    fn umount_begin(&self) {}
    /// Finish the volume for reboot, poweroff, kexec and remount read-only: everything dirty is already written back
    /// (the generic layer did `writepages`), now commit it and leave the medium clean (unmount record, log covered).
    /// The mount stays usable read-only afterwards. May sleep. Default: nothing to finish.
    fn finish(&self) -> R<()> { Ok(()) }
    /// The filesystem implements the mutating operations through the traits (`create`, `unlink`,
    /// `rename`, `setattr`, `write_file`, ...) and `fscore::serve` routes mutating requests to them
    /// (no `legacy`). Default false.
    fn trait_mutations(&self) -> bool { false }
    /// `st_ino` of `ino`. A filesystem whose nodes share an inode number, or change it, gives them numbers from [`INO_ALIAS`]
    /// on: only for those `Serve` asks (memory only then, must not sleep). A stacking filesystem asks its layers for any file
    /// with several names.
    fn stat_ino(&self, ino: Ino) -> u64 { ino.0 }
    /// `open` honours `O_TRUNC` itself (FUSE ATOMIC_O_TRUNC): the generic layer does not truncate first.
    fn atomic_trunc(&self) -> bool { false }
    fn remap(&self) -> Option<&dyn RemapOps> { None }
    fn quota(&self) -> Option<&dyn QuotaOps> { None }
    /// The filesystem answers `VFS_IOCTL` itself through `FileOps::ioctl` (else the message goes to `legacy`).
    fn has_ioctl(&self) -> bool { false }
    /// `gate` is implemented and nodes may carry `ATTR_GATED` / `ATTR_GATE_WR` (a loadable module must opt in: `KFSI_GATE`).
    fn has_gate(&self) -> bool { false }
    /// The mount's messages go to `Serve::handle` and nothing else, so the VFS may open, stat and close its files without one
    /// (`Serve::set_direct`; a loadable module says so with `KFSI_DIRECT`).
    fn direct_open(&self) -> bool { false }
    /// TRANSITIONAL: a message not yet served by the traits (migration knob
    /// `fscore.fs=<list>`; xfs/fuse only, f2fs no longer uses it); deleted when the last filesystem is migrated.
    #[cfg(feature = "kernel")]
    fn legacy(&self, _m: &ipc::Message, _cx: &Cx) -> Option<ipc::Message> { None }
}

/// Post-operation attributes a filesystem computed inside the same lock hold as a namespace mutation (`fscore.pattr`):
/// the generic layer replaces its cached copy instead of dropping it and re-fetching through `getattr`. Only ever
/// consulted for an `Ok` result. `None` = the filesystem did not compute it (the cache entry is dropped as before).
#[derive(Clone, Copy, Default, Debug)]
pub struct PostAttrs {
    /// The directory the name was added to / removed from (`dir`; rename: the old parent).
    pub dir: Option<Attr>,
    /// rename only: the new parent (when it differs from the old one).
    pub dir2: Option<Attr>,
    /// The victim of unlink/rmdir as (inode number, attributes), only while the inode survives (a remaining link or an
    /// open file). The generic layer publishes it only when the number is the inode it resolved before the call.
    pub victim: Option<(u64, Attr)>,
}
impl PostAttrs { pub const NONE: PostAttrs = PostAttrs { dir: None, dir2: None, victim: None }; }

pub trait InodeOps {
    /// ENOENT => negative dentry.
    fn lookup(&self, dir: Ino, name: &[u8], cx: &Cx) -> R<Entry>;
    fn getattr(&self, ino: Ino) -> R<Attr>;
    /// `getattr` plus the validity of the answer in ns (`TTL_FOREVER` for local filesystems).
    fn getattr_ttl(&self, ino: Ino) -> R<(Attr, u64)> { self.getattr(ino).map(|a| (a, TTL_FOREVER)) }
    /// `getattr_ttl` plus the access ACL (`system.posix_acl_access` value, None = no ACL) in one call: a
    /// filesystem whose attribute and xattr reads share one lock answers both at once. `None` (default):
    /// the generic layer asks `getattr_ttl` and `xattr_get` separately.
    fn getattr_acl(&self, _ino: Ino) -> Option<R<(Attr, u64, Option<Vec<u8>>)>> { None }
    /// `lookup` that also reports a negative answer with its own TTL (remote filesystems).
    fn lookup2(&self, dir: Ino, name: &[u8], cx: &Cx) -> R<Lookup> {
        match self.lookup(dir, name, cx) { Ok(e) => Ok(Lookup::Pos(e)), Err(e) if e == ENOENT => Ok(Lookup::Neg(None)), Err(e) => Err(e) }
    }
    /// Keep inode number `ino` from being freed and given to another file until [`unpin_inode`](Self::unpin_inode). The serve layer
    /// brackets every change of an inode it knows by number (from a path walk) with the two, so the change cannot reach a file made
    /// since the walk. `Ok(true)`: pinned, unpin is due. `Ok(false)` (the default): the filesystem does not pin. ESTALE: the inode
    /// is gone already, or its number has another generation than `gen`.
    fn pin_inode(&self, _ino: Ino, _gen: Gen) -> R<bool> { Ok(false) }
    fn unpin_inode(&self, _ino: Ino) {}
    fn setattr(&self, ino: Ino, sa: &SetAttr, cx: &Cx) -> R<Attr>;
    /// `setattr` called through open handle `fh` (ftruncate): remote filesystems pass the handle (FUSE FATTR_FH). Default: `setattr`.
    fn setattr_fh(&self, ino: Ino, _fh: Fh, sa: &SetAttr, cx: &Cx) -> R<Attr> { self.setattr(ino, sa, cx) }
    /// `getattr_ttl` called through open handle `fh` (fstat; FUSE GETATTR_FH). Default: `getattr_ttl`.
    fn getattr_fh(&self, ino: Ino, _fh: Fh) -> R<(Attr, u64)> { self.getattr_ttl(ino) }
    /// `cookie` 0 starts; each `push` carries the cookie to resume after it.
    fn readdir(&self, dir: Ino, cookie: u64, plus: bool, sink: &mut dyn DirSink) -> R<()>;
    fn readlink(&self, ino: Ino, out: &mut Vec<u8>) -> R<()>;
    /// `readlink` of the link that a walk found with generation `gen`: ESTALE when its number is another file's by now. Default:
    /// ignore the generation.
    fn readlink_gen(&self, ino: Ino, _gen: u32, out: &mut Vec<u8>) -> R<()> { self.readlink(ino, out) }
    fn create(&self, dir: Ino, name: &[u8], n: NewNode<'_>, mode: u32, cx: &Cx) -> R<Entry>;
    /// `open(O_CREAT)` of a missing regular file: create it and (remote filesystems, one round trip)
    /// open it with the caller's `flags` (O_ACCMODE|O_CREAT|O_EXCL|O_TRUNC|O_APPEND as sent by the
    /// caller). `None` handle: the generic layer opens it afterwards. EEXIST without `O_EXCL` makes the
    /// generic layer drop its negative dentry and open the existing file. Default: `create` only.
    fn create_open(&self, dir: Ino, name: &[u8], mode: u32, _flags: u32, cx: &Cx) -> R<(Entry, Option<(Fh, OpenFlags)>)> {
        self.create(dir, name, NewNode::Reg, mode, cx).map(|e| (e, None))
    }
    /// `create` that also reports the parent's post-op attributes (see `PostAttrs`). Default: `create`, no attributes.
    fn create_x(&self, dir: Ino, name: &[u8], n: NewNode<'_>, mode: u32, cx: &Cx) -> R<(Entry, PostAttrs)> {
        self.create(dir, name, n, mode, cx).map(|e| (e, PostAttrs::NONE))
    }
    /// `create_open` with the parent's post-op attributes. Default: `create_open`, no attributes.
    fn create_open_x(&self, dir: Ino, name: &[u8], mode: u32, flags: u32, cx: &Cx) -> R<(Entry, Option<(Fh, OpenFlags)>, PostAttrs)> {
        self.create_open(dir, name, mode, flags, cx).map(|(e, h)| (e, h, PostAttrs::NONE))
    }
    /// `link` with the parent's post-op attributes (the source's are in the returned `Entry`). Default: `link`.
    fn link_x(&self, ino: Ino, dir: Ino, name: &[u8], cx: &Cx) -> R<(Entry, PostAttrs)> {
        self.link(ino, dir, name, cx).map(|e| (e, PostAttrs::NONE))
    }
    /// `unlink`/`rmdir` with the parent's (and a surviving victim's) post-op attributes. Default: `unlink`.
    fn unlink_x(&self, dir: Ino, name: &[u8], rmdir: bool, cx: &Cx) -> R<PostAttrs> {
        self.unlink(dir, name, rmdir, cx).map(|_| PostAttrs::NONE)
    }
    /// `rename` with both parents' post-op attributes. Default: `rename`.
    fn rename_x(&self, od: Ino, on: &[u8], nd: Ino, nn: &[u8], f: RenameFlags, cx: &Cx) -> R<PostAttrs> {
        self.rename(od, on, nd, nn, f, cx).map(|_| PostAttrs::NONE)
    }
    /// Server-side permission check (FUSE_ACCESS) for filesystems that do their own permission
    /// checking (`FsFeatures::NOPERM`): `mask` is `MAY_*` (R_OK|W_OK|X_OK bits). A filesystem without
    /// such a call answers `Ok(())`.
    fn remote_access(&self, _ino: Ino, _mask: u32, _cx: &Cx) -> R<()> { Ok(()) }
    /// May the caller cut or extend this file by its path? Asked for a filesystem that does its own permission checking, where nothing is
    /// opened for it. `Ok(())`: the change itself is refused if need be (FUSE without `default_permissions`, as on Linux).
    fn may_truncate(&self, _ino: Ino, _cx: &Cx) -> R<()> { Ok(()) }
    fn link(&self, ino: Ino, dir: Ino, name: &[u8], cx: &Cx) -> R<Entry>;
    fn unlink(&self, dir: Ino, name: &[u8], rmdir: bool, cx: &Cx) -> R<()>;
    fn rename(&self, od: Ino, on: &[u8], nd: Ino, nn: &[u8], f: RenameFlags, cx: &Cx) -> R<()>;
    /// Returns the value length; `out` receives the value.
    fn xattr_get(&self, _ino: Ino, _ns: XattrNs, _name: &[u8], _out: &mut Vec<u8>) -> R<usize> { Err(EOPNOTSUPP) }
    fn xattr_set(&self, _ino: Ino, _ns: XattrNs, _name: &[u8], _v: &[u8], _flags: u32) -> R<()> { Err(EOPNOTSUPP) }
    /// Appends NUL-terminated full names (`user.foo\0`).
    fn xattr_list(&self, _ino: Ino, _out: &mut Vec<u8>) -> R<()> { Ok(()) }
    fn xattr_remove(&self, _ino: Ino, _ns: XattrNs, _name: &[u8]) -> R<()> { Err(EOPNOTSUPP) }
    /// Set (`Some`) or remove an attribute, only while the inode is as in `seen` ([`SetAttr::same`]), else EAGAIN. A filesystem
    /// that keeps attributes compares in the hold that makes the change; here it is only just before.
    fn xattr_change(&self, ino: Ino, ns: XattrNs, name: &[u8], v: Option<&[u8]>, flags: u32, seen: &SetAttr) -> R<()> {
        if seen.mask & sa::IF_SAME != 0 {
            let a = self.getattr(ino)?;
            if !seen.same(a.uid, a.gid, a.mode) { return Err(EAGAIN); }
        }
        match v { Some(v) => self.xattr_set(ino, ns, name, v, flags), None => self.xattr_remove(ino, ns, name) }
    }
    /// Permission gate of a node whose `Attr::attributes` carries `ATTR_GATED` (never asked for others): `Ok` lets the walk
    /// search / follow / readlink it. Runs on dcache hits too, so a cached lookup cannot bypass it.
    fn gate(&self, _ino: Ino, _a: Access, _cx: &Cx) -> R<()> { Ok(()) }
    /// f2fs compact, xfs SGI_ACL_*: fs codec, generic cache.
    fn acl_codec(&self) -> AclCodec { AclCodec::LinuxXattr }
}

/// One request for a record lock, as the VFS's lock table sees it. For [`FileOps::set_lock`], which calls it with no spin lock held.
pub trait LocalLock {
    /// Does a lock of somebody else on this machine stand in the way? (For flock(2) the caller's old lock goes then, as on Linux.)
    fn busy(&mut self) -> R<bool>;
    /// Note the lock, or the unlock. True: somebody may get a lock now that he did not get before.
    fn set(&mut self) -> R<bool>;
}

pub trait FileOps {
    /// Are locks on files here (`flock`: those of flock(2), else those of fcntl(2)) also the server's? Then the VFS asks the four
    /// functions below; else its own table is all there is.
    fn server_locks(&self, _flock: bool) -> bool { false }
    /// Lock (`Some(exclusive)`) or unlock `[start, end)` of open file `fh`; an `end` of `u64::MAX` is the end of the file.
    /// Does not wait for other lock holders: false = somebody has it, here (`local.busy()`) or elsewhere.
    fn set_lock(&self, _ino: Ino, _fh: Fh, _start: u64, _end: u64, _want: Option<bool>, _local: &mut dyn LocalLock) -> R<bool> { Err(EOPNOTSUPP) }
    /// The lock of another machine that `set_lock` would meet: (start, end, exclusive).
    fn test_lock(&self, _ino: Ino, _fh: Fh, _start: u64, _end: u64, _exclusive: bool) -> R<Option<(u64, u64, bool)>> { Ok(None) }
    /// The VFS has dropped locks on `ino` (a close, the end of a process). Must not sleep.
    fn locks_dropped(&self, _ino: Ino) {}
    /// A stacking fs: the real file a mapping of (`ino`, open handle `fh`) must map. `shared`: a MAP_SHARED of a
    /// writable descriptor. Ok(None): map this fs's own inode (every non-stacking fs, or a read-only/private map
    /// the layer cannot redirect). Err(ENODEV): a shared writable map that cannot be redirected.
    fn map_target(&self, _ino: Ino, _fh: Fh, _shared: bool) -> R<Option<crate::stack::RealTarget>> { Ok(None) }
    fn open(&self, _ino: Ino, _flags: u32, _cx: &Cx) -> R<(Fh, OpenFlags)> { Ok(Default::default()) }
    /// `open` that also checks the inode generation the generic layer resolved (`Some`): ESTALE when the inode
    /// number now names another file (freed and reused between the lookup and the open). `None`: unknown, no check.
    /// Default: ignore the generation.
    fn open_gen(&self, ino: Ino, flags: u32, _gen: Option<u32>, cx: &Cx) -> R<(Fh, OpenFlags)> { self.open(ino, flags, cx) }
    /// Test hook: called by fscore after the lookup and permission check of an open, before anything else touches the inode.
    fn open_window(&self) {}
    /// Open of directory `ino` that needs neither the caller's credentials nor a handle (no gate): `Some` skips building the `Cx`.
    /// `None`: take the regular `open`.
    fn open_dir_fast(&self, _ino: Ino) -> Option<(Fh, OpenFlags)> { None }
    /// Numbers that change whenever anything changes that an answer of `dir_lasting` or `open_dir_known` rests on: the caller and its
    /// rights, the objects behind the names, the attributes set here. `None`: nothing is opened from memory.
    fn dir_key(&self) -> Option<(u64, u64)> { None }
    /// May the walk to directory or regular file `ino` be left out while `dir_key` stays as it is? Yes when everybody may search every directory above
    /// it, with no gate there, and everybody may read `ino` or its gate alone decides.
    fn dir_lasting(&self, _ino: Ino) -> bool { false }
    /// Open of directory `ino`, for which `dir_lasting` said yes at the `dir_key` whose first number is `k`; its gate is asked each time.
    /// `None`: not known to be current any more. (A file goes through `open`, which makes the handle and tests the same: ESTALE then.)
    fn open_dir_known(&self, _ino: Ino, _k: u64, _flags: u32, _cx: &Cx) -> Option<R<()>> { None }
    /// The same for another inode: an open that looks at nothing of the caller. `gen` as in `open_gen`.
    fn open_plain(&self, _ino: Ino, _flags: u32, _gen: u32) -> Option<R<(Fh, OpenFlags)>> { None }
    /// close(2) of a descriptor (Linux `->flush`): write back and report the error to the closer.
    /// Dirty pages stay dirty when it fails. Default: nothing to flush.
    fn flush(&self, _ino: Ino, _fh: Fh) -> R<()> { Ok(()) }
    fn release(&self, _ino: Ino, _fh: Fh) {}
    /// A stacked file system: the open file of the layer below behind `fh`, as (caller id, descriptor) of the VFS. A program run
    /// through the stack is that file too.
    fn backing_fd(&self, _fh: Fh) -> Option<(u32, usize)> { None }
    fn fsync(&self, ino: Ino, fh: Fh, datasync: bool) -> R<()>;
    /// REMOTE file systems: where a new open file of `ino` starts to look for write-back errors, and the one recorded since
    /// `since`, once (`ErrSeq::sample` / `check`). For a file system whose server may give several open files one handle, so
    /// that `fsync` cannot tell them apart: its `fsync` then keeps quiet about them, and whoever calls it asks here afterwards.
    /// Defaults: `fsync` reports them all.
    fn late_sample(&self, _ino: Ino) -> u32 { 0 }
    fn late_error(&self, _ino: Ino, _since: &mut u32) -> R<()> { Ok(()) }
    fn fallocate(&self, _ino: Ino, _mode: u32, _off: u64, _len: u64) -> R<()> { Err(EOPNOTSUPP) }
    /// Filesystem-private ioctls only.
    fn ioctl(&self, _ino: Ino, _fh: Fh, _cmd: u32, _arg: &mut IoctlArg) -> R<i64> { Err(ENOTTY) }
    fn poll(&self, _ino: Ino, _fh: Fh, ev: u32) -> R<u32> { Ok(ev & (POLLIN | POLLOUT)) }
    /// Edge counter of the readiness `poll` reports (remote filesystems bump it on a poll notification). Default 0.
    fn poll_seq(&self) -> u64 { 0 }
    /// `copy_file_range(2)` between two open files of this filesystem (FUSE_COPY_FILE_RANGE): bytes copied. EOPNOTSUPP: the
    /// caller falls back to its read/write loop.
    fn copy_file_range(&self, _s: Ino, _sfh: Fh, _so: u64, _d: Ino, _dfh: Fh, _doff: u64, _len: u64, _cx: &Cx) -> R<u64> { Err(EOPNOTSUPP) }
    /// A file whose readiness changes (sysfs attribute): `poll` with `(events, wake index, change seq)`, the events and the seq of
    /// one moment. The kernel parks pollers on a key built from the index and the filesystem wakes it on every change. None
    /// (default): always ready, never woken.
    fn poll_edge(&self, _ino: Ino, _fh: Fh, _ev: u32) -> Option<(u32, u32, u64)> { None }
    /// NO_CACHE / DIRECT_IO / proc.
    fn read_direct(&self, _ino: Ino, _fh: Fh, _off: u64, _dst: &mut [u8]) -> R<usize> { Err(EOPNOTSUPP) }
    /// Read through an open handle with the caller's credentials (remote filesystems). Default: `read_user`.
    fn read_file(&self, ino: Ino, _fh: Fh, off: u64, dst: *mut u8, len: usize, _cx: &Cx) -> R<usize> { self.read_user(ino, off, dst, len) }
    /// [`read_file`](Fs::read_file) of an open file with O_DIRECT. Default: the same. A filesystem with a page cache of its own
    /// (FUSE) reads past it, after the dirty pages of the file are written.
    fn read_file_odirect(&self, ino: Ino, fh: Fh, off: u64, dst: *mut u8, len: usize, cx: &Cx) -> R<usize> { self.read_file(ino, fh, off, dst, len, cx) }
    /// A page fault of a mapping reading through a held handle: like `read_file`, but a DIRECT_IO file (FUSE_DIRECT_IO_ALLOW_MMAP)
    /// must leave the bytes in the page cache, which is all a shared mapping maps.
    fn read_fault(&self, ino: Ino, fh: Fh, off: u64, dst: *mut u8, len: usize, cx: &Cx) -> R<usize> { self.read_file(ino, fh, off, dst, len, cx) }
    /// msync(MS_ASYNC): start write-back of the dirty mapped pages of `ino`. Reports no error and consumes no handle's
    /// writeback-error sample (the error stays for a later fsync / MS_SYNC / close). Default: nothing to start.
    fn flush_pages(&self, _ino: Ino) {}
    /// A DIRECT_IO file is about to be mapped: its cached pages go (dirty ones are written first), so that the
    /// mapping's faults read what the file holds now.
    fn map_direct(&self, _ino: Ino) {}
    /// Write through an open handle (`src` is kernel or user memory). Only with `trait_mutations`.
    fn write_file(&self, _ino: Ino, _fh: Fh, _off: u64, _src: *const u8, _len: usize, _cx: &Cx) -> R<usize> { Err(EROFS) }
    /// [`write_file`](Fs::write_file) of an open file with O_DIRECT. Default: the same. FUSE writes past its page cache and drops what it held.
    fn write_file_odirect(&self, ino: Ino, fh: Fh, off: u64, src: *const u8, len: usize, cx: &Cx) -> R<usize> { self.write_file(ino, fh, off, src, len, cx) }
    /// `fallocate` through an open handle; default: `fallocate`.
    fn fallocate_fh(&self, ino: Ino, _fh: Fh, mode: u32, off: u64, len: u64, _cx: &Cx) -> R<()> { self.fallocate(ino, mode, off, len) }
    /// `O_APPEND` write: EOF is read and the data written as one step the filesystem serialises itself
    /// (never a spin lock across a remote call). Returns (bytes written, offset written at).
    /// Default `EOPNOTSUPP`: the generic layer then reads the size and calls `write_file`.
    fn write_append(&self, _ino: Ino, _fh: Fh, _src: *const u8, _len: usize, _cx: &Cx) -> R<(usize, u64)> { Err(EOPNOTSUPP) }
    /// `SEEK_DATA` (`whence` 3) / `SEEK_HOLE` (4) through an open handle, `size` = the file size.
    /// Default: the whole file is data (DATA = `off`, HOLE = `size`; `off >= size` = ENXIO).
    fn seek_data_hole(&self, _ino: Ino, _fh: Fh, off: u64, whence: u32, size: u64, _cx: &Cx) -> R<u64> {
        if off >= size { return Err(ENXIO); }
        Ok(if whence == 3 { off } else { size })
    }
    fn write_direct(&self, _ino: Ino, _fh: Fh, _off: u64, _src: &[u8]) -> R<usize> { Err(EOPNOTSUPP) }
    /// Cached read into user-or-kernel memory `dst` (TRANSITIONAL until the filemap lane owns the
    /// page cache: the filesystem fills `dst` itself through its own cache). Returns bytes read.
    fn read_user(&self, _ino: Ino, _off: u64, _dst: *mut u8, _len: usize) -> R<usize> { Err(EOPNOTSUPP) }
}

pub trait AddressSpaceOps {
    /// Miss readahead of plain reads uses the mmap-fault sizing (a miss starts a 16-page fill; a fill
    /// starting where the last ended doubles it) instead of Linux's request-sized `ra_window_read`.
    /// No fs sets it any more (f2fs dropped it: it over-read random 4 KiB reads 4x).
    fn ra_fault_sizing(&self) -> bool { false }
    /// No page of a file has anything to read: what is not in the page cache is zeros. A fill then asks for nothing.
    fn only_zeros(&self) -> bool { false }
    fn iomap_begin(&self, _ino: Ino, _off: u64, _len: u64, _op: IoOp) -> R<IoMap> { Err(EOPNOTSUPP) }
    fn iomap_end(&self, _ino: Ino, _off: u64, _len: u64, _done: u64, _op: IoOp) -> R<()> { Ok(()) }
    /// Default (in fscore, later lane): iomap + blkdev. Here: unsupported.
    fn read_pages(&self, _ino: Ino, _pgoff: u64, _bufs: &mut [&mut [u8; 4096]]) -> R<usize> { Err(EOPNOTSUPP) }
    /// Read `buf.len()` bytes at byte offset `off` (the page-cache fill of a miss: one contiguous run of
    /// whole pages starting at a page boundary). Returns the bytes that exist (short at end of file;
    /// the caller zero-fills the rest). Default: [`read_pages`](Self::read_pages) page by page; a
    /// filesystem that can read an extent run in one go overrides it.
    fn read_run(&self, ino: Ino, off: u64, buf: &mut [u8]) -> R<usize> {
        let mut done = 0usize;
        let mut pg = off / 4096;
        for chunk in buf.chunks_mut(4096) {
            let mut page = [0u8; 4096];
            let n = { let mut one: [&mut [u8; 4096]; 1] = [&mut page]; self.read_pages(ino, pg, &mut one)? };
            let n = n.min(chunk.len());
            chunk[..n].copy_from_slice(&page[..n]);
            done += n;
            if n < 4096 { break; }
            pg += 1;
        }
        Ok(done)
    }
    /// Space/quota reservation.
    fn write_begin(&self, _ino: Ino, _off: u64, _len: u64, _cx: &Cx) -> R<()> { Ok(()) }
    /// A `write_begin(off, reserved)` reservation was only used for `done` bytes (short write / failed mkwrite):
    /// give the rest back.
    fn write_end(&self, _ino: Ino, _off: u64, _reserved: u64, _done: u64) {}
    /// `WritePolicy::Through`.
    fn write_through(&self, _ino: Ino, _off: u64, _src: &[u8]) -> R<usize> { Err(EOPNOTSUPP) }
    /// The cached pages have the bytes of the last [`write_through`](Self::write_through) now. Until then a write-back of them would
    /// send what was there before.
    fn written_through(&self) {}
    /// `WritePolicy::Back`. May stop at the first page that fails: the caller then writes each page by itself.
    fn writepages(&self, _ino: Ino, _pages: &[DirtyPage]) -> R<()> { Err(EOPNOTSUPP) }
    /// Asked after a `writepages` of several pages failed: can it be for one of them, so that the others are worth a try of their own?
    /// No for a server that did not answer in time: each try would wait as long again.
    fn error_is_of_a_page(&self) -> bool { true }
    /// `writepages` for a caller that a fatal signal may end (fsync): a filesystem that can be busy for long before it gets to the
    /// pages asks `killed` meanwhile and answers EAGAIN, which leaves the pages dirty.
    fn writepages_killable(&self, ino: Ino, pages: &[DirtyPage], _killed: &dyn Fn() -> bool) -> R<()> { self.writepages(ino, pages) }
    fn invalidate(&self, _ino: Ino, _off: u64, _len: u64) {}
    /// The size of regular file `ino` now (not a cached copy that a truncate may have made stale). The page cache asks when
    /// its own size and a reader's disagree. No lock is held by the caller. None (the default): the filesystem cannot tell,
    /// the reader's size is taken.
    fn cur_size(&self, _ino: Ino) -> Option<R<u64>> { None }
    /// This filesystem wants [`page_mkwrite`](Self::page_mkwrite) before a clean page of a shared mapping becomes
    /// writable (default no: the page is dirtied at once, as before).
    fn wants_page_mkwrite(&self) -> bool { false }
    /// A store to clean page `pgoff` of a shared writable mapping of `ino`: allocate or reserve its blocks. May sleep and may
    /// fail; ENOSPC (any error) becomes SIGBUS. Called with no address-space lock and no spinlock held. May be called again for
    /// the same page (it was written back before the store came through) and for a page that stays clean: it must be repeatable.
    fn page_mkwrite(&self, _ino: Ino, _pgoff: u64, _cx: &Cx) -> R<()> { Ok(()) }
}

pub trait RemapOps {
    /// `f` is a [`RemapFlags`] value (CLONE|DEDUPE).
    fn remap_range(&self, s: Ino, so: u64, d: Ino, doff: u64, len: u64, f: RemapFlags) -> R<u64>;
    fn copy_range(&self, _s: Ino, _so: u64, _d: Ino, _doff: u64, _len: u64) -> R<u64> { Err(EOPNOTSUPP) }
    /// Would `remap_range` take this clone (alignment, sizes, overlap)? Asked before the call changes anything else of `_d`.
    fn remap_check(&self, _s: Ino, _so: u64, _d: Ino, _doff: u64, _len: u64) -> R<()> { Ok(()) }
}

pub trait QuotaOps {
    fn charge(&self, q: QIds, space: i64, inodes: i64, force: bool) -> R<()>;
    fn get(&self, t: QType, id: u32) -> R<DQuot>;
    fn set(&self, t: QType, id: u32, d: &DQuot) -> R<()>;
    fn sync(&self) -> R<()>;
}
