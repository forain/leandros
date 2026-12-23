//! `FatRw`: a FAT12/16/32 or exFAT volume mounted read-write (`fat.rw=1`, built in or as the module; design
//! orch/designs/fat-exfat-write.md). The file system itself, its order of writes included, is `fat_core::rw::RwFs`; this file
//! gives it the block device, the locks and the `fscore` traits. The mount's policy is `Back`: a write allocates its clusters
//! at once and leaves the data in the page cache, `writepages` brings it to the device.
//!
//! LOCKS, in this order:
//!   `io` (one of 64 by inode number): writers and truncate of a file. Held while user memory is copied.
//!   `wb`: whoever writes file data to its clusters, or gives clusters back: `writepages`, truncate, unlink, the last close of an
//!         unlinked file. So nobody's data goes to a cluster that has another owner by then. It owns the bounce buffer.
//!   `tx`: the `RwFs`. No user memory and no call back into the page cache's fill or write-back under it.
//! `writepages` never takes `io` (the rule of `balance_dirty`). Readers take `tx` only to find the clusters; they read without a
//! lock and look again when clusters changed hands meanwhile (`gen`).
//!
//! An inode that is open has a user in `RwFs`. After the last close it keeps one as long as a mapping or dirty pages need it
//! (`St::held`, looked at by every flusher period), because an inode without users can be forgotten.
use alloc::collections::BTreeSet;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use fat_core::entry::ATTR_RO;
use fat_core::rw::{Config, Event, RwFs, Seg, Show, Stat, ROOT};
use fat_core::{BlockDev, BlockDevMut, Error};
use fscore::{
    sa, Attr, Cx, DirKind, DirSink, DirtyPage, Entry, Errno, Fh, FsContext, FsFeatures, FsInfo, Gen, Ino, Lookup, NewNode, OpenFlags, RenameFlags,
    SetAttr, StatFs, WritePolicy, EEXIST, EFBIG, EINVAL, EIO, EISDIR, ELOOP, ENAMETOOLONG, ENOENT, ENOMEM, ENOSPC, ENOTDIR, ENOTEMPTY, ENXIO,
    EAGAIN, EOPNOTSUPP, EPERM, EROFS, ESTALE, R, TTL_FOREVER,
};

use crate::blk::{Blk, BlkRef};
use crate::fsimpl::{is_exe, mode_of, EXFAT_MAGIC, VFAT_MAGIC};
use crate::kenv;
use crate::opts::{Opts, Short};

/// Pages per batch of the page cache's write-back (`filemap::WB_BATCH`), as bytes: one request to the device.
const BOUNCE: usize = 64 * 4096;
/// Zeros written per hold of the locks.
const GAP_STEP: u64 = 1 << 20;
const IO_LOCKS: usize = 64;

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
    fn read_at(&self, off: u64, buf: &mut [u8]) -> fat_core::Result<()> {
        BlkRef(self.0.blk.clone()).read_at(off, buf)
    }
}
impl BlockDevMut for RwDev {
    fn write_at(&self, off: u64, buf: &[u8]) -> fat_core::Result<()> {
        self.0.blk.write(off, buf, &self.0.owner)
    }
    fn flush(&self) -> fat_core::Result<()> {
        self.0.blk.flush()
    }
}

struct St {
    fs: RwFs<RwDev>,
    /// Closed inodes that keep their user for a mapping or for dirty pages.
    held: BTreeSet<u64>,
}

pub(crate) struct FatRw {
    o: Opts,
    exfat: bool,
    cs: u64,
    ncl: u64,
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
    serve: spin::Once<kenv::ServeLink>,
}

/// The reserve for allocations under `tx`: 16 blocks of 32 KiB; a hold starts with half of it, a quarter in larger chunks.
const POOL_BLOCKS: usize = 16;
const HOLD_MIN_PAGES: usize = POOL_BLOCKS * 8 / 2;
const HOLD_MIN_HI: usize = POOL_BLOCKS * 8 / 4;
const ENTER_WAIT_NS: u64 = 2_000_000_000;
const ENTER_PAUSE_MAX_MS: u64 = 64;

fn errno(e: Error) -> Errno {
    match e {
        Error::NoMem => ENOMEM,
        Error::NotFound => ENOENT,
        Error::NoSpace => ENOSPC,
        Error::Exists => EEXIST,
        Error::NotEmpty => ENOTEMPTY,
        Error::IsDir => EISDIR,
        Error::NotDir => ENOTDIR,
        Error::BadName | Error::OutOfRange => EINVAL,
        Error::NameTooLong => ENAMETOOLONG,
        Error::FileTooBig => EFBIG,
        Error::ReadOnly => EROFS,
        _ => EIO,
    }
}
/// For the paths that report about data already accepted: a volume that stopped writing is an I/O error there.
fn wb_errno(e: Error) -> Errno {
    match errno(e) {
        x if x == EROFS || x == ENOENT => EIO,
        x => x,
    }
}

/// Mount block device `dev` read-write. The file system owns the device's write fence (up before the volume is read, down when it
/// is dropped or refused). Err as `get_tree`, and EROFS when the device or this kind of volume cannot be written.
pub fn get_tree_rw(dev: usize, ctx: &FsContext, exfat: bool) -> Result<Arc<dyn fscore::Fs>, Errno> {
    let o = Opts::parse(&ctx.params, exfat)?;
    let (ss, bytes) = kenv::blk_geometry(dev).ok_or(ENXIO)?;
    if !kenv::blk_writable(dev) {
        return Err(EROFS);
    }
    let pool = kenv::nopool_new(POOL_BLOCKS).ok_or(ENOMEM)?;
    let mut bounce: Vec<u8> = Vec::new();
    bounce.try_reserve_exact(BOUNCE).map_err(|_| ENOMEM)?;
    bounce.resize(BOUNCE, 0);
    let blk = Arc::new(Blk::new(dev, ss, bytes, crate::CACHE_BYTES)?);
    let rd = RwDev(Arc::new(RwDevIn { blk, owner: kenv::fence_owned(dev)? }));
    let cfg = Config {
        time_offset: o.time_offset,
        show: match o.shortname {
            Short::Lower => Show::Lower,
            Short::Win95 => Show::Upper,
            _ => Show::Bits,
        },
        case_bits: o.shortname == Short::Winnt,
    };
    let name = if exfat { "exfat" } else { "vfat" };
    let fs = RwFs::open(rd.clone(), ss, exfat, cfg).map_err(|e| {
        kenv::log(&alloc::format!("[FAT] {} read-write mount refused: {}\n", name, e));
        match e {
            Error::Io => EIO,
            Error::NoMem => ENOMEM,
            Error::Unsupported(_) => EROFS,
            _ => EINVAL,
        }
    })?;
    kenv::log(&alloc::format!("[FAT] {} mounted READ-WRITE (fat.rw=1), {} clusters of {} bytes, owned write fence up\n", name, fs.cluster_count(), fs.cluster_size()));
    if fs.was_dirty() {
        kenv::log("[FAT] the volume was not unmounted properly: some data may be damaged, please run fsck\n");
    }
    Ok(Arc::new(FatRw {
        o,
        exfat,
        cs: fs.cluster_size(),
        ncl: fs.cluster_count() as u64,
        ss: ss as usize,
        dev: rd,
        io: core::array::from_fn(|_| kenv::kmutex(())),
        wb: kenv::kmutex(bounce),
        tx: kenv::kmutex(Some(St { fs, held: BTreeSet::new() })),
        pool,
        gen: AtomicU64::new(0),
        dead: AtomicBool::new(false),
        serve: spin::Once::new(),
    }))
}

impl FatRw {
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

    /// Run `f` on the volume. What it did to names and inode numbers reaches the generic caches before anyone else sees the volume.
    fn with<T>(&self, strict: bool, f: impl FnOnce(&mut St) -> fat_core::Result<T>) -> R<fat_core::Result<T>> {
        self.locked(strict, |g| {
            let st = g.as_mut().ok_or(EIO)?;
            let r = f(st);
            self.after(st);
            Ok(r)
        })?
    }
    fn run<T>(&self, f: impl FnOnce(&mut St) -> fat_core::Result<T>) -> R<T> {
        self.with(true, f)?.map_err(errno)
    }

    fn after(&self, st: &mut St) {
        self.gen.store(st.fs.free_gen(), Ordering::Release);
        if st.fs.is_dead() && !self.dead.swap(true, Ordering::AcqRel) {
            kenv::log("[FAT] a write failed or the volume is damaged: it takes no more changes, run fsck before the next use\n");
        }
        let ev = st.fs.take_events();
        if ev.is_empty() {
            return;
        }
        let sv = self.serve();
        for e in ev {
            match e {
                Event::Name(dir, n) => {
                    if let Some(sv) = &sv {
                        sv.inval_entry(dir, fat_core::name::utf16_lossy(&n).as_bytes());
                    }
                }
                Event::Gone(i) => {
                    if let Some(k) = self.key(i) {
                        kenv::drop_file(k);
                    }
                    if let Some(sv) = &sv {
                        sv.drop_inode(i);
                    }
                }
                Event::Forget => {
                    if let Some(sv) = &sv {
                        sv.bump_ns_gen();
                    }
                }
            }
        }
    }

    fn serve(&self) -> Option<kenv::ServeRef> {
        kenv::serve_up(self.serve.get()?)
    }
    fn key(&self, ino: u64) -> Option<u64> {
        fscore::fast::key_of(fscore::SbId(self.serve()?.sb_id()?), ino)
    }
    fn io_lock(&self, ino: u64) -> &kenv::KMutex<()> {
        &self.io[(ino % IO_LOCKS as u64) as usize]
    }

    fn attr(&self, s: &Stat) -> Attr {
        Attr {
            mode: mode_of(&self.o, self.exfat, s.attr, s.is_dir, is_exe(&s.short)),
            nlink: s.nlink,
            uid: self.o.uid,
            gid: self.o.gid,
            rdev: 0,
            size: s.size,
            blocks: s.alloc / 512,
            blksize: self.cs.min(u32::MAX as u64) as u32,
            gen: 0,
            atime_ns: s.at,
            mtime_ns: s.mt,
            ctime_ns: s.mt,
            btime_ns: s.ct,
            attributes: 0,
        }
    }
    fn stat(&self, ino: u64) -> R<Attr> {
        let s = self.with(true, |st| st.fs.stat(ino))?.map_err(|e| if e == Error::NotFound { ESTALE } else { errno(e) })?;
        Ok(self.attr(&s))
    }

    /// The name to look for or to store: UTF-16, trailing dots removed as Linux does. The flag: nothing was removed.
    fn name(&self, n: &[u8]) -> R<(Vec<u16>, bool)> {
        let s = core::str::from_utf8(n).map_err(|_| EINVAL)?;
        let mut v: Vec<u16> = Vec::new();
        v.try_reserve_exact(s.len()).map_err(|_| ENOMEM)?;
        v.extend(s.encode_utf16());
        let len = v.len();
        while !(self.exfat && self.o.keep_last_dots) && v.last() == Some(&(b'.' as u16)) {
            v.pop();
        }
        if v.is_empty() {
            return Err(ENOENT);
        }
        let same = v.len() == len;
        Ok((v, same))
    }
    fn entry(&self, ino: u64, s: &Stat, exact: bool) -> Entry {
        // any other spelling than the one on the device is not remembered by the dcache
        Entry { ino: Ino(ino), gen: Gen(0), attr: self.attr(s), entry_ttl_ns: if exact { TTL_FOREVER } else { 0 }, attr_ttl_ns: TTL_FOREVER }
    }
    fn look(&self, dir: u64, name: &[u8]) -> R<Entry> {
        let up = match name {
            b"." => Some(dir),
            b".." => Some(self.run(|st| st.fs.stat(dir))?.parent),
            _ => None,
        };
        if let Some(i) = up {
            let s = self.run(|st| st.fs.stat(i))?;
            return Ok(self.entry(i, &s, true));
        }
        let (n, same) = self.name(name).map_err(|e| if e == EINVAL { ENOENT } else { e })?;
        let r = self.with(true, |st| {
            let (i, exact) = st.fs.lookup(dir, &n)?;
            Ok((i, st.fs.stat(i)?, exact))
        })?;
        let (i, s, exact) = r.map_err(|e| if e == Error::ChainLoop { ELOOP } else { errno(e) })?;
        Ok(self.entry(i, &s, exact && same))
    }

    /// Give up the users of closed inodes that neither a mapping nor dirty pages need any more. Caller holds `wb`.
    fn reap(&self, st: &mut St, only: Option<u64>) {
        let mut from = 0;
        while let Some(ino) = st.held.range(from..).next().copied() {
            from = ino + 1;
            let stay = only.is_some_and(|o| o != ino)
                || self.key(ino).is_some_and(|k| kenv::is_mapped(k) || (!st.fs.is_unlinked(ino) && kenv::dirty_pages(k) != 0));
            if !stay {
                st.held.remove(&ino);
                st.fs.put(ino);
            }
        }
    }

    /// One step of filling the part of a file that reads as zeros but is not on the device yet, up to `upto` or the file's size.
    /// True: there is more to do. Caller holds `wb`, and lets go of it before the next step: a gap can be gigabytes long.
    fn fill_step(&self, ino: u64, upto: Option<u64>) -> R<bool> {
        let more = self.with(false, |st| {
            let to = match upto {
                Some(u) => u,
                None => st.fs.size(ino)?,
            };
            st.fs.fill_gap(ino, to, GAP_STEP)
        })?;
        match more {
            Err(Error::NotFound) => Ok(false),
            r => r.map_err(wb_errno),
        }
    }
    /// Fill the whole gap, so that the file's size can be stored. EINTR as soon as `killed` says so.
    fn settle(&self, ino: u64, killed: &dyn Fn() -> bool) -> R<()> {
        loop {
            {
                let _wb = self.wb.lock();
                if !self.fill_step(ino, None)? {
                    return Ok(());
                }
            }
            if killed() {
                return Err(Errno(4)); // EINTR
            }
        }
    }

    fn write(&self, ino: u64, at: Option<u64>, src: *const u8, len: usize, cx: &Cx) -> R<(usize, u64)> {
        let sv = self.serve().ok_or(EIO)?;
        let _io = self.io_lock(ino).lock();
        let (pos, old, n) = self.run(|st| {
            let pos = match at {
                Some(p) => p,
                None => st.fs.size(ino)?,
            };
            if len == 0 {
                return Ok((pos, 0, 0));
            }
            let (old, n) = st.fs.begin_write(ino, pos, len as u64)?;
            Ok((pos, old, n as usize))
        })?;
        if n == 0 {
            return Ok((0, pos));
        }
        let w = sv.write_cached(ino, cx, old, pos, src, n);
        let end = (w > 0).then(|| pos + w as u64);
        // clusters of a part that did not land are given back
        let _wb = (w < n as isize).then(|| self.wb.lock());
        self.with(false, |st| {
            st.fs.end_write(ino, end, kenv::now_ns());
            Ok(())
        })?
        .map_err(errno)?;
        if w < 0 { Err(Errno(-w as i32)) } else { Ok((w as usize, pos)) }
    }

    fn resize(&self, ino: u64, size: u64, only_grow: bool) -> R<()> {
        let sv = self.serve().ok_or(EIO)?;
        let _io = self.io_lock(ino).lock();
        let _wb = self.wb.lock();
        let old = self.run(|st| {
            let old = st.fs.size(ino)?;
            if !only_grow || size > old {
                st.fs.truncate(ino, size, kenv::now_ns())?;
            }
            Ok(old)
        })?;
        if !only_grow || size > old {
            sv.resize_cached(ino, old, size);
        }
        Ok(())
    }

    /// Linux `fat_sanitize_mode`: only a change of all write bits at once means something. `None`: ignore the request.
    fn read_only_of(&self, s: &Stat, mode: u32) -> Option<bool> {
        let mask = if s.is_dir { self.o.dmask } else { self.o.fmask };
        let cur = mode_of(&self.o, self.exfat, s.attr, s.is_dir, is_exe(&s.short));
        let perm = mode & 0o777 & !mask;
        if perm & 0o555 != cur & 0o555 {
            return None;
        }
        let w = 0o222 & !mask;
        let can_hold = w != 0 && (self.exfat || !s.is_dir || self.o.rodir);
        match perm & 0o222 {
            p if p == w => Some(false),
            0 if can_hold => Some(true),
            _ => None,
        }
    }

    /// The changes of the whole volume. Ended by `killed` while a gap is filled, it has committed nothing: the volume on the device
    /// is as the last commit left it, and the gap goes on being filled by the flusher or the next sync.
    fn sync(&self, wait: bool, killed: &dyn Fn() -> bool) -> R<()> {
        {
            let _wb = self.wb.lock();
            self.with(false, |st| {
                self.reap(st, None);
                Ok(())
            })?
            .map_err(errno)?;
        }
        if !self.exfat {
            let mut at = 0;
            while let Some(i) = self.with(false, |st| Ok(st.fs.next_gap(at, wait)))?.map_err(errno)? {
                self.settle(i, killed)?;
                at = i;
            }
        }
        let was_dead = self.dead.load(Ordering::Acquire);
        let r = self.with(false, |st| {
            st.fs.commit(wait)?;
            if !wait { st.fs.mark_clean(true) } else { Ok(()) }
        })?;
        match r {
            // the flusher reports the failure once
            Err(Error::ReadOnly) if !wait && was_dead => Ok(()),
            r => r.map_err(wb_errno),
        }
    }

    /// Copy the pages `run` (adjacent) into the bounce buffer and write them. There is no gap below them (`fill_step`).
    fn write_run(&self, ino: u64, run: &[DirtyPage], bounce: &mut [u8]) -> R<()> {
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
                if st.fs.is_unlinked(ino) && st.fs.size(ino).is_err() {
                    return Ok(None); // the file is gone, its pages too
                }
                st.fs.map(ino, off + done as u64, (full - done) as u64, true, &mut seg).map(Some)
            })?;
            let n = match r.map_err(wb_errno)? {
                None => return Ok(()),
                // the page of a write under way that lost its room again
                Some(0) => return Err(EAGAIN),
                Some(n) => n,
            };
            for s in seg.iter().take(n) {
                let l = s.len as usize;
                self.dev.write_at(s.dev.ok_or(EIO)?, bounce.get(done..done + l).ok_or(EIO)?).map_err(|_| EIO)?;
                done += l;
            }
        }
        self.with(false, |st| {
            st.fs.wrote(ino, off + len as u64);
            Ok(())
        })?
        .map_err(wb_errno)
    }

    /// End of the mount.
    fn end(&self) {
        let _wb = self.wb.lock();
        let r = self.locked(false, |g| {
            let mut st = g.take()?;
            st.fs.drop_orphans();
            let r = st.fs.commit(true).and_then(|_| st.fs.mark_clean(false));
            self.after(&mut st);
            Some(r.is_ok() && !st.fs.was_dirty())
        });
        match r {
            Ok(Some(true)) => kenv::log("[FAT] read-write mount ended, volume clean\n"),
            Ok(Some(false)) => kenv::log("[FAT] read-write mount ended, the volume stays marked DIRTY: run fsck\n"),
            _ => {}
        }
        kenv::fence_release(&self.dev.0.owner);
    }
}

impl Drop for FatRw {
    fn drop(&mut self) {
        self.end();
    }
}

impl fscore::SuperOps for FatRw {
    fn info(&self) -> FsInfo {
        FsInfo {
            magic: if self.exfat { EXFAT_MAGIC } else { VFAT_MAGIC },
            name: if self.exfat { "exfat" } else { "vfat" },
            features: FsFeatures(FsFeatures::BIGINO | FsFeatures::PCREAD | FsFeatures::CASEFOLD),
            wpolicy: WritePolicy::Back,
            blksize: self.cs.min(u32::MAX as u64) as u32,
            max_file: if self.exfat { i64::MAX as u64 } else { 0xffff_ffff },
            time_gran_ns: if self.exfat { 10_000_000 } else { 2_000_000_000 },
            name_max: 255,
        }
    }
    fn root(&self) -> Ino {
        Ino(ROOT)
    }
    fn statfs(&self) -> R<StatFs> {
        let free = self.run(|st| st.fs.free_clusters())?.min(self.ncl);
        let bs = self.cs.min(u32::MAX as u64) as u32;
        let magic = if self.exfat { EXFAT_MAGIC } else { VFAT_MAGIC };
        Ok(StatFs { magic, bsize: bs, blocks: self.ncl, bfree: free, bavail: free, files: 0, ffree: 0, namelen: 1530, frsize: bs, flags: 0 })
    }
    fn sync_fs(&self, wait: bool) -> R<()> {
        // not for a kill to end: the mount's last sync may run in a process that is being killed
        self.sync(wait, &|| false)
    }
    fn sync_fs_killable(&self, killed: &dyn Fn() -> bool) -> R<()> {
        self.sync(true, killed)
    }
    fn finish(&self) -> R<()> {
        self.sync(true, &|| false)?;
        self.with(false, |st| st.fs.mark_clean(false))?.map_err(wb_errno)
    }
    fn shutdown(&self) {
        self.end();
    }
    fn iget(&self, ino: Ino, gen: Gen) -> R<Attr> {
        if gen.0 != 0 {
            return Err(ESTALE);
        }
        self.stat(ino.0)
    }
    #[cfg(not(feature = "kernel"))]
    fn bind_kernel_serve(&self, sb: usize) {
        self.serve.call_once(|| sb);
    }
    #[cfg(feature = "kernel")]
    fn bind_serve(&self, serve: alloc::sync::Weak<dyn core::any::Any + Send + Sync>) {
        if let Some(sv) = serve.upgrade().and_then(|a| a.downcast::<fscore::serve::Serve>().ok()) {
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
        let n = self.with(false, |st| Ok(st.fs.drop_dirs()));
        (self.dev.0.blk.drop_caches() + n.ok().and_then(|r| r.ok()).unwrap_or(0), 0)
    }
}

impl fscore::InodeOps for FatRw {
    fn lookup(&self, dir: Ino, name: &[u8], _cx: &Cx) -> R<Entry> {
        self.look(dir.0, name)
    }
    fn lookup2(&self, dir: Ino, name: &[u8], _cx: &Cx) -> R<Lookup> {
        match self.look(dir.0, name) {
            Ok(e) => Ok(Lookup::Pos(e)),
            // not remembered: a create under another spelling would not remove this miss
            Err(e) if e == ENOENT => Ok(Lookup::Neg(Some(0))),
            Err(e) => Err(e),
        }
    }
    fn getattr(&self, ino: Ino) -> R<Attr> {
        self.stat(ino.0)
    }
    fn setattr(&self, ino: Ino, a: &SetAttr, _cx: &Cx) -> R<Attr> {
        let s = self.run(|st| st.fs.stat(ino.0))?;
        // the volume has one owner and no more mode bits than read-only
        let other = a.mask & sa::UID != 0 && a.uid != self.o.uid || a.mask & sa::GID != 0 && a.gid != self.o.gid || a.mask & sa::MODE != 0 && a.mode & 0o7000 != 0;
        if other {
            return if self.o.quiet { Ok(self.attr(&s)) } else { Err(EPERM) };
        }
        if a.mask & sa::SIZE != 0 {
            self.resize(ino.0, a.size, false)?;
        }
        let ro = if a.mask & sa::MODE != 0 { self.read_only_of(&s, a.mode) } else { None }.filter(|ro| *ro != (s.attr & ATTR_RO != 0));
        let now = kenv::now_ns();
        let time = |set: u32, is_now: u32, v: i64| (a.mask & (set | is_now) != 0).then(|| if a.mask & is_now != 0 { now } else { v });
        let (at, mt) = (time(sa::ATIME, sa::ATIME_NOW, a.atime_ns), time(sa::MTIME, sa::MTIME_NOW, a.mtime_ns));
        if ro.is_some() || at.is_some() || mt.is_some() {
            self.run(|st| st.fs.set_attr(ino.0, ro, at, mt))?;
        }
        self.stat(ino.0)
    }
    fn readdir(&self, dir: Ino, cookie: u64, _plus: bool, sink: &mut dyn DirSink) -> R<()> {
        // the sink may write to user memory: collect under the lock, hand over without it
        const BATCH: usize = 128;
        let parent = self.run(|st| {
            let s = st.fs.stat(dir.0)?;
            if s.is_dir { Ok(s.parent) } else { Err(Error::NotDir) }
        })?;
        if cookie == 0 && !sink.push(b".", dir, DirKind::Dir, 1, None) {
            return Ok(());
        }
        if cookie <= 1 && !sink.push(b"..", Ino(parent), DirKind::Dir, 2, None) {
            return Ok(());
        }
        let mut from = u32::try_from(cookie.saturating_sub(2)).unwrap_or(u32::MAX);
        loop {
            let mut v = Vec::new();
            v.try_reserve_exact(BATCH).map_err(|_| ENOMEM)?;
            self.run(|st| {
                st.fs.readdir(dir.0, from, &mut |n, i, is_dir, next| {
                    v.push((fat_core::name::utf16_lossy(n), i, is_dir, next));
                    v.len() < BATCH
                })
            })?;
            for (n, i, is_dir, next) in &v {
                if !sink.push(n.as_bytes(), Ino(*i), if *is_dir { DirKind::Dir } else { DirKind::Reg }, *next as u64 + 2, None) {
                    return Ok(());
                }
                from = *next;
            }
            if v.len() < BATCH {
                return Ok(());
            }
        }
    }
    fn readlink(&self, _: Ino, _: &mut Vec<u8>) -> R<()> {
        Err(EINVAL)
    }
    fn create(&self, dir: Ino, name: &[u8], n: NewNode<'_>, _mode: u32, _cx: &Cx) -> R<Entry> {
        let is_dir = match n {
            NewNode::Reg => false,
            NewNode::Dir => true,
            NewNode::Tmpfile => return Err(EOPNOTSUPP),
            _ => return Err(EPERM), // no links, no special files
        };
        let (n16, same) = self.name(name)?;
        let (i, s, exact) = self.run(|st| {
            let i = st.fs.create(dir.0, &n16, is_dir, kenv::now_ns())?;
            let exact = st.fs.lookup(dir.0, &n16)?.1;
            Ok((i, st.fs.stat(i)?, exact))
        })?;
        Ok(self.entry(i, &s, exact && same))
    }
    fn link(&self, _: Ino, _: Ino, _: &[u8], _: &Cx) -> R<Entry> {
        Err(EPERM)
    }
    fn unlink(&self, dir: Ino, name: &[u8], rmdir: bool, _: &Cx) -> R<()> {
        let (n, _) = self.name(name)?;
        let _wb = self.wb.lock();
        self.run(|st| {
            let (i, _) = st.fs.lookup(dir.0, &n)?;
            st.fs.unlink(dir.0, &n, rmdir, kenv::now_ns())?;
            self.reap(st, Some(i));
            Ok(())
        })
    }
    fn rename(&self, od: Ino, on: &[u8], nd: Ino, nn: &[u8], f: RenameFlags, _: &Cx) -> R<()> {
        if f.has(RenameFlags::EXCHANGE) || f.has(RenameFlags::WHITEOUT) {
            return Err(EINVAL);
        }
        let ((on, _), (nn, _)) = (self.name(on)?, self.name(nn)?);
        let _wb = self.wb.lock();
        self.run(|st| {
            let old = st.fs.lookup(nd.0, &nn).ok().map(|x| x.0);
            st.fs.rename(od.0, &on, nd.0, &nn, f.has(RenameFlags::NOREPLACE), kenv::now_ns())?;
            if let Some(i) = old {
                self.reap(st, Some(i));
            }
            Ok(())
        })
    }
}

impl fscore::FileOps for FatRw {
    fn open(&self, ino: Ino, _flags: u32, _cx: &Cx) -> R<(Fh, OpenFlags)> {
        self.with(true, |st| st.fs.get(ino.0))?.map_err(|_| ESTALE)?;
        Ok(Default::default())
    }
    fn release(&self, ino: Ino, _fh: Fh) {
        let dead = self.with(false, |st| {
            let dead = st.fs.is_unlinked(ino.0);
            let needed = self.key(ino.0).is_some_and(|k| kenv::is_mapped(k) || kenv::dirty_pages(k) != 0);
            // one user is kept for all
            if !(dead || needed) || !st.held.insert(ino.0) {
                st.fs.put(ino.0);
            }
            Ok(dead)
        });
        if matches!(dead, Ok(Ok(true))) {
            // its clusters are free now, unless it is mapped
            let _wb = self.wb.lock();
            let _ = self.with(false, |st| {
                self.reap(st, Some(ino.0));
                Ok(())
            });
        }
    }
    fn fsync(&self, ino: Ino, _: Fh, _: bool) -> R<()> {
        if !self.exfat {
            self.settle(ino.0, &kenv::killed)?;
        }
        self.with(false, |st| st.fs.commit(true))?.map_err(wb_errno)
    }
    fn fallocate(&self, ino: Ino, mode: u32, off: u64, len: u64) -> R<()> {
        if mode != 0 {
            return Err(EOPNOTSUPP);
        }
        let end = off.checked_add(len).ok_or(EFBIG)?;
        self.resize(ino.0, end, true)
    }
    fn write_file(&self, ino: Ino, _fh: Fh, off: u64, src: *const u8, len: usize, cx: &Cx) -> R<usize> {
        self.write(ino.0, Some(off), src, len, cx).map(|r| r.0)
    }
    fn write_append(&self, ino: Ino, _fh: Fh, src: *const u8, len: usize, cx: &Cx) -> R<(usize, u64)> {
        self.write(ino.0, None, src, len, cx)
    }
}

impl fscore::AddressSpaceOps for FatRw {
    fn read_run(&self, ino: Ino, off: u64, buf: &mut [u8]) -> R<usize> {
        for round in 0..4 {
            // Clusters keep changing hands: hold those of this file still. They are given back under `wb` only, so what `map` says stays
            // true; `free_gen` still moves, with commits and with other files, and says nothing here.
            let _wb = (round == 3).then(|| self.wb.lock());
            let (mut done, mut gen, mut moved) = (0usize, None, false);
            while done < buf.len() {
                let mut seg = [Seg::default(); 16];
                let (n, g) = self.with(false, |st| Ok((st.fs.map(ino.0, off + done as u64, (buf.len() - done) as u64, false, &mut seg)?, st.fs.free_gen())))?
                    .map_err(|e| if e == Error::NotFound { ESTALE } else { errno(e) })?;
                if gen.replace(g).is_some_and(|old| old != g) && round < 3 {
                    moved = true;
                    break;
                }
                for s in seg.iter().take(n) {
                    let d = buf.get_mut(done..done + s.len as usize).ok_or(EIO)?;
                    match s.dev {
                        Some(at) => self.dev.read_at(at, d).map_err(errno)?,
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
        self.writepages_killable(ino, pages, &|| false)
    }
    fn writepages_killable(&self, ino: Ino, pages: &[DirtyPage], killed: &dyn Fn() -> bool) -> R<()> {
        let Some(key) = self.key(ino.0) else { return Err(EIO) };
        let mut b = self.wb.lock();
        let max = b.len() / 4096;
        let mut i = 0;
        while i < pages.len() {
            // Pages that left the cache while this call waited belong to a file that was removed or cut.
            let live = |p: &DirtyPage| kenv::still_dirty(key, p.pgoff, p.frame_va);
            let Some(first) = pages.get(i).filter(|p| live(p)) else {
                i += 1;
                continue;
            };
            if self.fill_step(ino.0, Some(first.pgoff * 4096))? {
                // others get their turn between two steps; the pages are looked at again then
                drop(b);
                if killed() {
                    return Err(EAGAIN);
                }
                b = self.wb.lock();
                continue;
            }
            let mut j = i + 1;
            while j < pages.len() && j - i < max && pages[j].pgoff == pages[j - 1].pgoff + 1 && pages[j - 1].len == 4096 && live(&pages[j]) {
                j += 1;
            }
            self.write_run(ino.0, &pages[i..j], &mut b)?;
            i = j;
        }
        Ok(())
    }
}
