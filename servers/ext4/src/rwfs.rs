//! `ExtRw`: an ext4 volume mounted read-write (kernel build only, `ext4.rw=1`; docs/servers/filesystems.md). The file system itself, journal
//! included, is `ext4_core::rw::RwFs`; this file gives it the block device, the locks and the `fscore` traits, in the way of `servers/fat`.
//! The mount's policy is `Back`: a write gets its blocks at once, marked as unwritten, and leaves the data in the page cache; `writepages`
//! brings it to the device and then turns the blocks into data. The flusher commits the journal every few seconds.
//!
//! LOCKS, in this order:
//!   `io` (one of 64 by inode number): writers and truncate of a file. Held while user memory is copied.
//!   `wb`: whoever writes file data to its blocks, or gives blocks back: `writepages`, truncate, unlink, the last close of an
//!         unlinked file. So nobody's data goes to a block that has another owner by then. It owns the bounce buffer.
//!   `tx`: the `RwFs`. No user memory and no call back into the page cache's fill or write-back under it.
//! `writepages` never takes `io` (the rule of `balance_dirty`). Readers take `tx` only to find the blocks; they read without a
//! lock and look again when blocks changed hands meanwhile (`gen`).
//!
//! An inode that is open has a user in `RwFs`. After the last close it keeps one as long as a mapping or dirty pages need it
//! (`St::held`, looked at by every flusher period), because its size in memory is ahead of the disk until then.
use alloc::collections::BTreeSet;
use alloc::sync::{Arc, Weak};
use alloc::vec::Vec;
use core::any::Any;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use ext4_core::fs::ROOT_INO;
use ext4_core::inode::{Inode, Time};
use ext4_core::rw::{acl_from_posix, New, RwFs, Seg, Set};
use ext4_core::{xattr as xa, BlockDev, BlockDevMut, Error};
use fscore::serve::Serve;
use fscore::{
    sa, Attr, Cx, DirSink, DirtyPage, Entry, Errno, Fh, FsContext, FsFeatures, FsInfo, Gen, Ino, NewNode, OpenFlags, RenameFlags, SetAttr, StatFs,
    WritePolicy, XattrNs, EAGAIN, EINVAL, EIO, ENODATA, ENOENT, ENOMEM, ENXIO, EOPNOTSUPP, EROFS, ESTALE, R, S_IFBLK, S_IFCHR, S_IFDIR, S_IFIFO,
    S_IFLNK, S_IFREG, S_IFSOCK, TTL_FOREVER,
};

use crate::blk::{Blk, BlkRef};
use crate::fsimpl::{attr_of, dir_kind, errno, list_xattrs, stored, MAGIC};
use crate::kenv;
use crate::opts::Opts;

/// Pages per batch of the page cache's write-back (`filemap::WB_BATCH`), as bytes: one request to the device.
const BOUNCE: usize = 64 * 4096;
const IO_LOCKS: usize = 64;
const CAP_SYS_RESOURCE: u64 = 1 << 24;

/// The device of the writer: cached reads, writes as the owner of the fence.
struct RwDevIn {
    blk: Arc<Blk>,
    owner: kenv::FenceOwner,
}
impl Drop for RwDevIn {
    fn drop(&mut self) {
        kenv::fence_release(&self.owner);
    }
}
#[derive(Clone)]
struct RwDev(Arc<RwDevIn>);
impl BlockDev for RwDev {
    fn len_bytes(&self) -> u64 {
        BlkRef(self.0.blk.clone()).len_bytes()
    }
    fn read_at(&self, off: u64, buf: &mut [u8]) -> ext4_core::Result<()> {
        BlkRef(self.0.blk.clone()).read_at(off, buf)
    }
}
impl BlockDevMut for RwDev {
    fn write_at(&self, off: u64, buf: &[u8]) -> ext4_core::Result<()> {
        self.0.blk.write(off, buf, &self.0.owner)
    }
    fn flush(&self) -> ext4_core::Result<()> {
        self.0.blk.flush()
    }
}

struct St {
    fs: RwFs<RwDev>,
    /// Closed inodes that keep their user for a mapping or for dirty pages.
    held: BTreeSet<u32>,
}

pub(crate) struct ExtRw {
    o: Opts,
    bs: u32,
    max_file: u64,
    ns_times: bool,
    ss: usize,
    dev: RwDev,
    io: [kenv::KMutex<()>; IO_LOCKS],
    wb: kenv::KMutex<Vec<u8>>,
    /// `None` after the unmount.
    tx: kenv::KMutex<Option<St>>,
    pool: kenv::NoPool,
    /// `RwFs::free_gen` after the last hold of `tx`.
    gen: AtomicU64,
    /// Writing has stopped (logged).
    dead: AtomicBool,
    serve: spin::Once<Weak<Serve>>,
}

/// The reserve for allocations under `tx`: 16 blocks of 32 KiB; a hold starts with half of it, a quarter in larger chunks.
const POOL_BLOCKS: usize = 16;
const HOLD_MIN_PAGES: usize = POOL_BLOCKS * 8 / 2;
const HOLD_MIN_HI: usize = POOL_BLOCKS * 8 / 4;
const ENTER_WAIT_NS: u64 = 2_000_000_000;
const ENTER_PAUSE_MAX_MS: u64 = 64;

/// For the paths that report about data already accepted: a volume that stopped writing is an I/O error there.
fn wb_errno(e: Error) -> Errno {
    match errno(&e) {
        x if x == EROFS || x == ENOENT || x == ESTALE => EIO,
        x => x,
    }
}
fn num(ino: Ino) -> R<u32> {
    u32::try_from(ino.0).map_err(|_| ESTALE)
}
fn time(ns: i64) -> Time {
    Time { sec: ns.div_euclid(1_000_000_000), nsec: ns.rem_euclid(1_000_000_000) as u32 }
}

/// Mount block device `dev` read-write. The file system owns the device's write fence (up before the volume is read, down when it
/// is dropped or refused). Err as `get_tree`, and EROFS when the device or this kind of volume cannot be written.
pub fn get_tree_rw(dev: usize, ctx: &FsContext) -> R<Arc<dyn fscore::Fs>> {
    let o = Opts::parse(&ctx.params)?;
    let (ss, bytes) = kenv::blk_geometry(dev).ok_or(ENXIO)?;
    // without a look at the log nothing may be written
    if o.noload || !kenv::blk_writable(dev) {
        return Err(EROFS);
    }
    let pool = kenv::nopool_new(POOL_BLOCKS).ok_or(ENOMEM)?;
    let mut bounce: Vec<u8> = Vec::new();
    bounce.try_reserve_exact(BOUNCE).map_err(|_| ENOMEM)?;
    bounce.resize(BOUNCE, 0);
    let blk = Arc::new(Blk::new(dev, ss, bytes, crate::CACHE_BYTES)?);
    let rd = RwDev(Arc::new(RwDevIn { blk, owner: kenv::fence_owned(dev) }));
    let refused = |e: Error| {
        kenv::log(&alloc::format!("[EXT4] ext4 read-write mount refused: {}\n", e));
        match e {
            Error::Io => EIO,
            Error::NoMem => ENOMEM,
            Error::Unsupported(_) => EROFS,
            Error::Corrupt(_) | Error::BadCrc(_) | Error::Stale => crate::EUCLEAN,
            _ => EINVAL,
        }
    };
    let fs = RwFs::open(rd.clone(), time(kenv::now_ns())).map_err(refused)?;
    let sb = &fs.fs().sb;
    if (sb.block_size() as u32) < ss {
        return Err(refused(Error::Unsupported("blocks smaller than the device's sectors")));
    }
    let (bs, max_file, ns_times) = (sb.block_size() as u32, (u32::MAX as u64) << sb.block_bits, sb.inode_size > 128);
    kenv::log(&alloc::format!("[EXT4] ext4 mounted READ-WRITE (ext4.rw=1), {} blocks of {} bytes, owned write fence up, {} transactions of the log replayed\n", sb.blocks_count, bs, fs.recovered()));
    Ok(Arc::new(ExtRw {
        o,
        bs,
        max_file,
        ns_times,
        ss: ss as usize,
        dev: rd,
        io: core::array::from_fn(|_| kenv::KMutex::new(())),
        wb: kenv::KMutex::new(bounce),
        tx: kenv::KMutex::new(Some(St { fs, held: BTreeSet::new() })),
        pool,
        gen: AtomicU64::new(0),
        dead: AtomicBool::new(false),
        serve: spin::Once::new(),
    }))
}

/// EAGAIN when owner, group or mode are not what the caller's rights were checked with (`IF_SAME`). In the hold that makes the change.
fn as_seen(st: &St, ino: u32, seen: &SetAttr) -> ext4_core::Result<()> {
    if seen.mask & sa::IF_SAME != 0 {
        let now = attr_of(st.fs.fs(), &st.fs.stat(ino)?);
        if !seen.same(now.uid, now.gid, now.mode) { return Err(Error::Again); }
    }
    Ok(())
}

impl ExtRw {
    /// Run `f` with `tx` held, small allocations covered by the pool. `strict`: ENOMEM when the pool cannot be filled, before anything
    /// changed; the paths that make memory clean run with what it holds. (The same protocol as `xfs-server`'s `Rw::locked`.)
    fn locked<T>(&self, strict: bool, f: impl FnOnce(&mut Option<St>) -> T) -> R<T> {
        if kenv::in_noscope() || !kenv::can_noscope() {
            let mut g = self.tx.lock();
            return Ok(f(&mut g));
        }
        let (mut waited, mut pause) = (0u64, 1u64);
        loop {
            let refilled = kenv::nopool_refill(&self.pool);
            let mut g = self.tx.lock();
            let (min, hi) = if strict { (HOLD_MIN_PAGES, HOLD_MIN_HI) } else { (0, 0) };
            if let Some(sc) = kenv::noscope(&self.pool, min, hi) {
                let r = f(&mut g);
                drop(sc);
                return Ok(r);
            }
            drop(g);
            if !refilled || waited >= ENTER_WAIT_NS {
                return Err(ENOMEM);
            }
            waited += kenv::nopool_coalesce(&self.pool, pause);
            pause = (pause * 2).min(ENTER_PAUSE_MAX_MS);
        }
    }

    /// Run `f` on the volume. Inodes it freed leave the generic caches before anyone else sees the volume.
    fn with<T>(&self, strict: bool, f: impl FnOnce(&mut St) -> ext4_core::Result<T>) -> R<ext4_core::Result<T>> {
        self.locked(strict, |g| {
            let st = g.as_mut().ok_or(EIO)?;
            st.fs.set_caller(time(kenv::now_ns()), true);
            let r = f(st);
            self.after(st);
            Ok(r)
        })?
    }
    fn run<T>(&self, f: impl FnOnce(&mut St) -> ext4_core::Result<T>) -> R<T> {
        self.with(true, f)?.map_err(|e| errno(&e))
    }
    /// `run` for a caller who may have no right to the last blocks of the volume.
    fn run_as<T>(&self, cx: &Cx, f: impl FnOnce(&mut St) -> ext4_core::Result<T>) -> R<T> {
        self.run(|st| {
            st.fs.set_caller(time(kenv::now_ns()), cx.fsuid == 0 || cx.caps & CAP_SYS_RESOURCE != 0);
            f(st)
        })
    }

    fn after(&self, st: &mut St) {
        self.gen.store(st.fs.free_gen(), Ordering::Release);
        if st.fs.is_dead() && !self.dead.swap(true, Ordering::AcqRel) {
            kenv::log("[EXT4] a write failed or the volume is damaged: it takes no more changes, run e2fsck before the next use\n");
        }
        for i in st.fs.take_gone() {
            if let Some(k) = self.key(i) {
                kenv::drop_file(k);
            }
            if let Some(sv) = self.serve() {
                sv.drop_inode(i as u64);
            }
        }
    }

    fn serve(&self) -> Option<Arc<Serve>> {
        self.serve.get()?.upgrade()
    }
    fn key(&self, ino: u32) -> Option<u64> {
        fscore::fast::key_of(fscore::SbId(self.serve()?.sb_id()?), ino as u64)
    }
    fn io_lock(&self, ino: u32) -> &kenv::KMutex<()> {
        &self.io[ino as usize % IO_LOCKS]
    }

    fn entry(&self, st: &St, ino: u32) -> ext4_core::Result<Entry> {
        let attr = attr_of(st.fs.fs(), &st.fs.stat(ino)?);
        Ok(Entry { ino: Ino(ino as u64), gen: Gen(attr.gen), attr, entry_ttl_ns: TTL_FOREVER, attr_ttl_ns: TTL_FOREVER })
    }
    fn stat(&self, ino: u32) -> R<Attr> {
        self.run(|st| Ok(attr_of(st.fs.fs(), &st.fs.stat(ino)?)))
    }
    /// The value of an attribute, None when it has none.
    fn value(st: &St, ip: &Inode, index: u8, name: &[u8]) -> ext4_core::Result<Option<Vec<u8>>> {
        let fs = st.fs.fs();
        if fs.no_xattrs(ip) {
            return Ok(None);
        }
        match fs.xattrs(ip)?.iter().find(|x| x.index == index && x.name == name) {
            Some(x) => fs.xattr_value(ip, x).map(Some),
            None => Ok(None),
        }
    }

    /// Give up the users of closed inodes that neither a mapping nor dirty pages need any more. Caller holds `wb`.
    fn reap(&self, st: &mut St, only: Option<u32>) {
        let mut from = 0;
        while let Some(ino) = st.held.range(from..).next().copied() {
            from = ino + 1;
            let stay = only.is_some_and(|o| o != ino)
                || self.key(ino).is_some_and(|k| kenv::is_mapped(k) || (!st.fs.is_unlinked(ino).unwrap_or(false) && kenv::dirty_pages(k) != 0));
            if !stay {
                st.held.remove(&ino);
                // what fails here stays on the orphan list for the next mount
                let _ = st.fs.put_user(ino);
            }
        }
    }

    fn write(&self, ino: u32, at: Option<u64>, src: *const u8, len: usize, cx: &Cx) -> R<(usize, u64)> {
        let sv = self.serve().ok_or(EIO)?;
        let _io = self.io_lock(ino).lock();
        // `io` keeps the size as it is
        let old = self.run(|st| st.fs.size(ino))?;
        let pos = at.unwrap_or(old);
        if len == 0 {
            return Ok((0, pos));
        }
        let n = {
            // behind the end, the rest of the last block is zeroed on the device
            let _wb = (pos > old).then(|| self.wb.lock());
            self.run_as(cx, |st| st.fs.begin_write(ino, pos, len as u64))? as usize
        };
        if n == 0 {
            return Ok((0, pos));
        }
        let w = sv.write_cached(ino as u64, cx, old, pos, src, n);
        // blocks of a part that did not land stay unwritten; they read as zeros or lie behind the end
        self.with(false, |st| st.fs.end_write(ino, (w > 0).then(|| pos + w as u64)))?.map_err(|e| errno(&e))?;
        if w < 0 { Err(Errno(-w as i32)) } else { Ok((w as usize, pos)) }
    }

    fn resize(&self, ino: u32, size: u64) -> R<()> {
        let sv = self.serve().ok_or(EIO)?;
        let _io = self.io_lock(ino).lock();
        let _wb = self.wb.lock();
        let (old, r) = self.run(|st| {
            let old = st.fs.size(ino)?;
            let r = st.fs.truncate(ino, size);
            // the size can have changed although freeing the blocks failed
            Ok((old, r.map(|_| size).or_else(|e| if st.fs.size(ino)? == size && old != size { Ok(size) } else { Err(e) })))
        })?;
        r.map_err(|e| errno(&e))?;
        sv.resize_cached(ino as u64, old, size);
        Ok(())
    }

    /// Commit the changes of the whole volume.
    fn sync(&self, wait: bool) -> R<()> {
        {
            let _wb = self.wb.lock();
            self.with(false, |st| {
                self.reap(st, None);
                Ok(())
            })?
            .map_err(wb_errno)?;
        }
        let was_dead = self.dead.load(Ordering::Acquire);
        match self.with(false, |st| if !wait && st.fs.pending() == 0 { Ok(()) } else { st.fs.commit() })? {
            // the flusher reports the failure once
            Err(Error::ReadOnly) if !wait && was_dead => Ok(()),
            r => r.map_err(wb_errno),
        }
    }

    /// Copy the pages `run` (adjacent) into the bounce buffer and write them.
    fn write_run(&self, ino: u32, run: &[DirtyPage], bounce: &mut [u8]) -> R<()> {
        let Some(first) = run.first() else { return Ok(()) };
        let off = first.pgoff * 4096;
        let mut len = 0usize;
        for p in run {
            let n = (p.len as usize).min(4096);
            let d = bounce.get_mut(len..len + 4096).ok_or(EIO)?;
            // SAFETY: the page cache keeps the frame pinned and mapped for the call; it is a whole page.
            let s = unsafe { core::slice::from_raw_parts(p.frame_va as *const u8, n) };
            d.get_mut(..n).ok_or(EIO)?.copy_from_slice(s);
            d.get_mut(n..).ok_or(EIO)?.fill(0);
            len += n;
        }
        let full = len.next_multiple_of(self.ss);
        let mut done = 0usize;
        while done < full {
            let mut seg = [Seg::default(); 16];
            let r = self.with(false, |st| {
                if st.fs.size(ino).is_err() && st.fs.is_unlinked(ino)? {
                    return Ok(None); // the file is gone, its pages too
                }
                let (at, left) = (off + done as u64, (full - done) as u64);
                let n = st.fs.map(ino, at, left, true, &mut seg)?;
                if n > 0 || at >= st.fs.size(ino)? {
                    return Ok(Some(n));
                }
                // a hole that a mapping wrote to
                st.fs.fill(ino, at, off + len as u64)?;
                st.fs.map(ino, at, left, true, &mut seg).map(Some)
            })?;
            let n = match r.map_err(wb_errno)? {
                None => return Ok(()),
                // the page of a write under way, whose end the file does not have yet
                Some(0) => return Err(EAGAIN),
                Some(n) => n,
            };
            for s in seg.iter().take(n) {
                let l = (s.len as usize).min(full - done);
                self.dev.write_at(s.dev.ok_or(EIO)?, bounce.get(done..done + l).ok_or(EIO)?).map_err(|_| EIO)?;
                done += l;
            }
        }
        self.with(false, |st| st.fs.wrote(ino, off, off + len as u64))?.map_err(wb_errno)
    }

    /// End of the mount.
    fn end(&self) {
        let _wb = self.wb.lock();
        let r = self.locked(false, |g| {
            let mut st = g.take()?;
            st.fs.set_caller(time(kenv::now_ns()), true);
            let r = st.fs.close();
            // A closed writer takes no more changes either; that is only worth the message in `after` when something failed.
            if r.is_ok() { self.dead.store(true, Ordering::Release); }
            self.after(&mut st);
            Some(r)
        });
        match r {
            Ok(Some(Ok(()))) => kenv::log("[EXT4] read-write mount ended, log empty, volume clean\n"),
            Ok(Some(Err(e))) => kenv::log(&alloc::format!("[EXT4] read-write mount ended, the log stays for the next mount: {}\n", e)),
            _ => {}
        }
        kenv::fence_release(&self.dev.0.owner);
    }
}

impl Drop for ExtRw {
    fn drop(&mut self) {
        self.end();
    }
}

impl fscore::SuperOps for ExtRw {
    fn info(&self) -> FsInfo {
        let acl = if self.o.acl { FsFeatures::ACL } else { 0 };
        FsInfo {
            magic: MAGIC,
            name: "ext4",
            features: FsFeatures(FsFeatures::XATTR | FsFeatures::EXPORT | FsFeatures::PCREAD | acl),
            wpolicy: WritePolicy::Back,
            blksize: self.bs,
            max_file: self.max_file,
            time_gran_ns: if self.ns_times { 1 } else { 1_000_000_000 },
            name_max: 255,
        }
    }
    fn root(&self) -> Ino {
        Ino(ROOT_INO as u64)
    }
    fn statfs(&self) -> R<StatFs> {
        let c = self.run(|st| st.fs.fs().counts(self.o.minixdf))?;
        let bs = self.bs;
        Ok(StatFs { magic: MAGIC, bsize: bs, blocks: c.blocks, bfree: c.free, bavail: c.avail, files: c.inodes, ffree: c.free_inodes, namelen: 255, frsize: bs, flags: 0 })
    }
    fn sync_fs(&self, wait: bool) -> R<()> {
        self.sync(wait)
    }
    fn finish(&self) -> R<()> {
        self.sync(true)?;
        self.with(false, |st| st.fs.rest())?.map_err(wb_errno)
    }
    fn shutdown(&self) {
        self.end();
    }
    fn iget(&self, ino: Ino, gen: Gen) -> R<Attr> {
        let a = self.stat(num(ino)?)?;
        if a.gen == gen.0 { Ok(a) } else { Err(ESTALE) }
    }
    fn bind_serve(&self, serve: Weak<dyn Any + Send + Sync>) {
        if let Some(sv) = serve.upgrade().and_then(|a| a.downcast::<Serve>().ok()) {
            self.serve.call_once(|| Arc::downgrade(&sv));
        }
    }
    fn trait_mutations(&self) -> bool {
        true
    }
    fn drop_block_caches(&self) {
        self.drop_block_caches_counted();
    }
    fn drop_block_caches_counted(&self) -> (usize, usize) {
        (self.dev.0.blk.drop_caches(), 0)
    }
}

impl fscore::InodeOps for ExtRw {
    fn lookup(&self, dir: Ino, name: &[u8], _cx: &Cx) -> R<Entry> {
        let dir = num(dir)?;
        self.run(|st| {
            let n = st.fs.fs().lookup(&st.fs.stat(dir)?, name)?;
            if name != b"." && name != b".." && (n == dir || n == ROOT_INO) {
                return Err(Error::Corrupt("a directory entry names its own directory or the root"));
            }
            match self.entry(st, n) {
                // the name exists and its inode does not: damage, not a missing file
                Err(Error::Stale) => Err(Error::Corrupt("a directory entry names a free inode")),
                r => r,
            }
        })
    }
    fn getattr(&self, ino: Ino) -> R<Attr> {
        self.stat(num(ino)?)
    }
    /// A pin is an open without a handle: the inode keeps a user.
    fn pin_inode(&self, ino: Ino, gen: Gen) -> R<bool> {
        let ino = num(ino)?;
        self.run(|st| st.fs.get_same(ino, gen.0)).map(|_| true)
    }
    fn unpin_inode(&self, ino: Ino) {
        fscore::FileOps::release(self, ino, Fh::default());
    }
    fn setattr(&self, ino: Ino, checked: &SetAttr, cx: &Cx) -> R<Attr> {
        let ino = num(ino)?;
        let a = SetAttr { mask: checked.mask & !sa::IF_SAME, ..*checked };
        if a.mask & sa::SIZE != 0 {
            self.resize(ino, a.size)?;
        }
        let set = |set: u32, is_now: u32, v: i64| (a.mask & (set | is_now) != 0).then(|| time(if a.mask & is_now != 0 { kenv::now_ns() } else { v }));
        // A change of owner, and a write (`CX_KILLPRIV`), drop set-id bits. The mode that comes with them was read before this call, and
        // a chmod may have come in between: it is not used, the bits are taken from the file as it is when the change is made.
        let mode = a.mode as u16 & 0o7777;
        let chown = a.mask & (sa::UID | sa::GID) != 0;
        let wrote = cx._rsvd & fscore::types::CX_KILLPRIV != 0 && a.mask & !sa::IF_SAME == sa::MODE;
        let s = Set {
            mode: (a.mask & sa::MODE != 0 && !chown && !wrote).then_some(mode),
            uid: (a.mask & sa::UID != 0).then_some(a.uid),
            gid: (a.mask & sa::GID != 0).then_some(a.gid),
            atime: set(sa::ATIME, sa::ATIME_NOW, a.atime_ns),
            mtime: set(sa::MTIME, sa::MTIME_NOW, a.mtime_ns),
            acl: None,
            kill: if chown { 0o6000 } else if wrote { 0o6000 & !mode } else { 0 },
            kill_caps: chown,
        };
        self.run(|st| {
            // Never together with a size: `resize` above did nothing then.
            as_seen(st, ino, checked)?;
            if a.mask & !sa::SIZE != 0 {
                let mut acl = None;
                if let Some(m) = s.mode {
                    // the access ACL follows the mode
                    if let Some(v) = Self::value(st, &st.fs.stat(ino)?, xa::ACL_ACCESS, b"")? {
                        let mut p = xa::acl_to_posix(&v)?;
                        xattr::acl_chmod_rewrite(&mut p, m);
                        acl = Some(acl_from_posix(&p)?);
                    }
                }
                st.fs.set_attr(ino, &Set { acl: acl.as_deref(), ..s })?;
            }
            Ok(attr_of(st.fs.fs(), &st.fs.stat(ino)?))
        })
    }
    fn readdir(&self, dir: Ino, cookie: u64, _plus: bool, sink: &mut dyn DirSink) -> R<()> {
        // the sink may write to user memory: collect under the lock, hand over without it
        const BATCH: usize = 128;
        let dir = num(dir)?;
        let mut from = cookie;
        loop {
            let mut v: Vec<(Vec<u8>, u32, u8, u64)> = Vec::new();
            v.try_reserve_exact(BATCH).map_err(|_| ENOMEM)?;
            self.run(|st| {
                let mut full = false;
                st.fs.fs().readdir(&st.fs.stat(dir)?, from, &mut |n, i, t, next| {
                    let mut name = Vec::new();
                    full = name.try_reserve_exact(n.len()).is_err();
                    if full || v.len() == BATCH {
                        return false;
                    }
                    name.extend_from_slice(n);
                    v.push((name, i, t, next));
                    true
                })?;
                if full { Err(Error::NoMem) } else { Ok(()) }
            })?;
            for (n, i, t, next) in &v {
                if !sink.push(n, Ino(*i as u64), dir_kind(*t), *next, None) {
                    return Ok(());
                }
                from = *next;
            }
            if v.len() < BATCH {
                return Ok(());
            }
        }
    }
    fn readlink(&self, ino: Ino, out: &mut Vec<u8>) -> R<()> {
        let ino = num(ino)?;
        *out = self.run(|st| st.fs.fs().readlink(&st.fs.stat(ino)?))?;
        Ok(())
    }
    fn readlink_gen(&self, ino: Ino, gen: u32, out: &mut Vec<u8>) -> R<()> {
        let ino = num(ino)?;
        *out = self.run(|st| {
            let ip = st.fs.stat(ino)?;
            if ip.generation != gen { return Err(Error::Stale); }
            st.fs.fs().readlink(&ip)
        })?;
        Ok(())
    }
    fn create(&self, dir: Ino, name: &[u8], n: NewNode<'_>, mode: u32, cx: &Cx) -> R<Entry> {
        let dir = num(dir)?;
        let (fmt, dev) = match &n {
            NewNode::Reg => (S_IFREG, 0),
            NewNode::Dir => (S_IFDIR, 0),
            NewNode::Symlink(_) => (S_IFLNK, 0),
            NewNode::Chr(d) => (S_IFCHR, *d),
            NewNode::Blk(d) => (S_IFBLK, *d),
            NewNode::Whiteout => (S_IFCHR, 0),
            NewNode::Fifo => (S_IFIFO, 0),
            NewNode::Sock => (S_IFSOCK, 0),
            NewNode::Tmpfile => return Err(EOPNOTSUPP),
        };
        // the target may be user memory: not touched under the lock
        let mut target: Vec<u8> = Vec::new();
        if let NewNode::Symlink(t) = &n {
            target.try_reserve_exact(t.len()).map_err(|_| ENOMEM)?;
            target.extend_from_slice(t);
        }
        let is_dir = fmt == S_IFDIR;
        let (rm, um) = xattr::unpack_create_mode(mode as u64);
        self.run_as(cx, |st| {
            let dp = st.fs.stat(dir)?;
            let dacl = if self.o.acl && fmt != S_IFLNK { Self::value(st, &dp, xa::ACL_DEFAULT, b"")? } else { None };
            let posix = match &dacl { Some(v) => Some(xa::acl_to_posix(v)?), None => None };
            let c = xattr::acl_create(posix.as_deref(), rm, um, is_dir);
            let mut perm = if fmt == S_IFLNK { 0o777 } else { c.mode as u32 };
            let mut gid = cx.fsgid;
            if dp.mode & 0o2000 != 0 {
                gid = dp.gid;
                if is_dir {
                    perm |= 0o2000;
                }
            }
            let perm = cx.strip_sgid(fmt | perm, dp.mode as u32, dp.gid) & 0o7777;
            let access = if c.access_len > 0 { Some(acl_from_posix(c.access.get(..c.access_len).ok_or(Error::Invalid)?)?) } else { None };
            let mut x: [(u8, &[u8], &[u8]); 2] = [(0, b"", b""); 2];
            let mut k = 0;
            for (i, v) in [(xa::ACL_ACCESS, access.as_deref()), (xa::ACL_DEFAULT, dacl.as_deref().filter(|_| c.inherit_default))] {
                if let Some(v) = v {
                    x[k] = (i, b"", v);
                    k += 1;
                }
            }
            // `dev_t` in the Linux encoding (`fsimpl::makedev`)
            let rdev = ((dev >> 8) as u32 & 0xfff, (dev as u32 & 0xff) | (dev >> 12) as u32 & 0xf_ff00);
            let ino = st.fs.create(dir, name, &New { mode: (fmt | perm) as u16, uid: cx.fsuid, gid, rdev, target: &target, xattrs: &x[..k] })?;
            self.entry(st, ino)
        })
    }
    fn link(&self, ino: Ino, dir: Ino, name: &[u8], cx: &Cx) -> R<Entry> {
        let (ino, dir) = (num(ino)?, num(dir)?);
        self.run_as(cx, |st| {
            st.fs.link(ino, dir, name)?;
            self.entry(st, ino)
        })
    }
    fn unlink(&self, dir: Ino, name: &[u8], rmdir: bool, _: &Cx) -> R<()> {
        let dir = num(dir)?;
        let _wb = self.wb.lock();
        self.run(|st| {
            let i = st.fs.unlink(dir, name, rmdir)?;
            self.reap(st, Some(i));
            Ok(())
        })
    }
    fn rename(&self, od: Ino, on: &[u8], nd: Ino, nn: &[u8], f: RenameFlags, cx: &Cx) -> R<()> {
        if f.has(RenameFlags::WHITEOUT) {
            return Err(EINVAL);
        }
        let (od, nd) = (num(od)?, num(nd)?);
        let _wb = self.wb.lock();
        self.run_as(cx, |st| {
            if let Some(i) = st.fs.rename(od, on, nd, nn, f.has(RenameFlags::NOREPLACE), f.has(RenameFlags::EXCHANGE))? {
                self.reap(st, Some(i));
            }
            Ok(())
        })
    }
    fn xattr_get(&self, ino: Ino, space: XattrNs, name: &[u8], out: &mut Vec<u8>) -> R<usize> {
        let ino = num(ino)?;
        let (index, name) = stored(&self.o, space, name).ok_or(EOPNOTSUPP)?;
        let v = self.run(|st| Self::value(st, &st.fs.stat(ino)?, index, name))?.ok_or(ENODATA)?;
        *out = if matches!(space, XattrNs::System) { xa::acl_to_posix(&v).map_err(|e| errno(&e))? } else { v };
        Ok(out.len())
    }
    fn xattr_list(&self, ino: Ino, out: &mut Vec<u8>) -> R<()> {
        let ino = num(ino)?;
        list_xattrs(&self.o, &self.run(|st| st.fs.fs().xattrs(&st.fs.stat(ino)?))?, out)
    }
    fn xattr_set(&self, ino: Ino, space: XattrNs, name: &[u8], v: &[u8], flags: u32) -> R<()> {
        self.xattr_change(ino, space, name, Some(v), flags, &SetAttr::default())
    }
    fn xattr_change(&self, ino: Ino, space: XattrNs, name: &[u8], v: Option<&[u8]>, flags: u32, seen: &SetAttr) -> R<()> {
        let ino = num(ino)?;
        let (index, name) = stored(&self.o, space, name).ok_or(EOPNOTSUPP)?;
        let Some(v) = v else {
            return self.run(|st| {
                as_seen(st, ino, seen)?;
                st.fs.set_xattr(ino, index, name, None, false, false)
            });
        };
        if index == xa::ACL_ACCESS {
            // the permission bits follow the ACL, and one that says no more than they do is not stored
            let s = xattr::acl_validate(v).map_err(|_| EINVAL)?;
            let acl = if xattr::acl_is_trivial(&s) { Vec::new() } else { acl_from_posix(v).map_err(|e| errno(&e))? };
            let keep = 0o7000 & !(seen.acl_drops() as u16);
            return self.run(|st| {
                as_seen(st, ino, seen)?;
                let mode = st.fs.stat(ino)?.mode & keep | xattr::acl_mode_bits(&s) & 0o777;
                st.fs.set_attr(ino, &Set { mode: Some(mode), acl: Some(&acl), ..Set::default() })
            });
        }
        let acl;
        let v = if index == xa::ACL_DEFAULT {
            if !self.run(|st| st.fs.stat(ino))?.is_dir() {
                return Err(fscore::EACCES);
            }
            acl = acl_from_posix(v).map_err(|e| errno(&e))?;
            &acl
        } else {
            v
        };
        self.run(|st| {
            as_seen(st, ino, seen)?;
            st.fs.set_xattr(ino, index, name, Some(v), flags & 1 != 0, flags & 2 != 0)
        })
    }
    fn xattr_remove(&self, ino: Ino, space: XattrNs, name: &[u8]) -> R<()> {
        self.xattr_change(ino, space, name, None, 0, &SetAttr::default())
    }
}

impl fscore::FileOps for ExtRw {
    fn open(&self, ino: Ino, flags: u32, cx: &Cx) -> R<(Fh, OpenFlags)> {
        self.open_gen(ino, flags, None, cx)
    }
    fn open_gen(&self, ino: Ino, _flags: u32, gen: Option<u32>, _cx: &Cx) -> R<(Fh, OpenFlags)> {
        let ino = num(ino)?;
        self.run(|st| match gen {
            Some(g) => st.fs.get_same(ino, g),
            None => st.fs.get(ino),
        })?;
        Ok(Default::default())
    }
    fn release(&self, ino: Ino, _fh: Fh) {
        let Ok(ino) = num(ino) else { return };
        let dead = self.with(false, |st| {
            let dead = st.fs.is_unlinked(ino).unwrap_or(false);
            let needed = self.key(ino).is_some_and(|k| kenv::is_mapped(k) || kenv::dirty_pages(k) != 0);
            // one user is kept for all
            if !(dead || needed) || !st.held.insert(ino) {
                st.fs.put_user(ino)?;
            }
            Ok(dead)
        });
        if matches!(dead, Ok(Ok(true))) {
            // its blocks are free now, unless it is mapped
            let _wb = self.wb.lock();
            let _ = self.with(false, |st| {
                self.reap(st, Some(ino));
                Ok(())
            });
        }
    }
    fn fsync(&self, _: Ino, _: Fh, _: bool) -> R<()> {
        self.with(false, |st| st.fs.commit())?.map_err(wb_errno)
    }
    fn fallocate(&self, ino: Ino, mode: u32, off: u64, len: u64) -> R<()> {
        const KEEP_SIZE: u32 = 1;
        if mode & !KEEP_SIZE != 0 {
            return Err(EOPNOTSUPP);
        }
        let ino = num(ino)?;
        let sv = self.serve().ok_or(EIO)?;
        let _io = self.io_lock(ino).lock();
        let _wb = self.wb.lock();
        let (old, r, new) = self.run(|st| {
            let old = st.fs.size(ino)?;
            let r = st.fs.fallocate(ino, off, len, mode & KEEP_SIZE != 0);
            Ok((old, r, st.fs.size(ino)?))
        })?;
        if new != old {
            sv.resize_cached(ino as u64, old, new);
        }
        r.map_err(|e| errno(&e))
    }
    fn write_file(&self, ino: Ino, _fh: Fh, off: u64, src: *const u8, len: usize, cx: &Cx) -> R<usize> {
        self.write(num(ino)?, Some(off), src, len, cx).map(|r| r.0)
    }
    fn write_append(&self, ino: Ino, _fh: Fh, src: *const u8, len: usize, cx: &Cx) -> R<(usize, u64)> {
        self.write(num(ino)?, None, src, len, cx)
    }
}

impl fscore::AddressSpaceOps for ExtRw {
    fn read_run(&self, ino: Ino, off: u64, buf: &mut [u8]) -> R<usize> {
        let ino = num(ino)?;
        for round in 0..4 {
            // blocks keep changing hands: hold them still (none is given back without `wb`, so `moved` stays false)
            let _wb = (round == 3).then(|| self.wb.lock());
            let (mut done, mut gen, mut moved) = (0usize, None, false);
            while done < buf.len() {
                let mut seg = [Seg::default(); 16];
                let (n, g) = self.with(false, |st| Ok((st.fs.map(ino, off + done as u64, (buf.len() - done) as u64, false, &mut seg)?, st.fs.free_gen())))?
                    .map_err(|e| errno(&e))?;
                if gen.replace(g).is_some_and(|old| old != g) {
                    moved = true;
                    break;
                }
                for s in seg.iter().take(n) {
                    let d = buf.get_mut(done..done + s.len as usize).ok_or(EIO)?;
                    match s.dev {
                        Some(at) => self.dev.read_at(at, d).map_err(|e| errno(&e))?,
                        None => d.fill(0),
                    }
                    done += s.len as usize;
                }
                if n == 0 {
                    break;
                }
            }
            if !moved && gen.map_or(true, |g| g == self.gen.load(Ordering::Acquire)) || round == 3 {
                return Ok(done);
            }
        }
        Err(EIO)
    }
    fn writepages(&self, ino: Ino, pages: &[DirtyPage]) -> R<()> {
        let ino = num(ino)?;
        let Some(key) = self.key(ino) else { return Err(EIO) };
        let mut b = self.wb.lock();
        let max = b.len() / 4096;
        let mut i = 0;
        while i < pages.len() {
            // Pages that left the cache while this call waited belong to a file that was removed or cut.
            let live = |p: &DirtyPage| kenv::still_dirty(key, p.pgoff, p.frame_va);
            if !pages.get(i).is_some_and(live) {
                i += 1;
                continue;
            }
            let mut j = i + 1;
            while j < pages.len() && j - i < max && pages[j].pgoff == pages[j - 1].pgoff + 1 && pages[j - 1].len == 4096 && live(&pages[j]) {
                j += 1;
            }
            self.write_run(ino, &pages[i..j], &mut b)?;
            i = j;
        }
        Ok(())
    }
}
