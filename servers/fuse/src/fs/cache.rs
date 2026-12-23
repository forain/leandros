//! FUSE data path on `fscore::filemap`: page-cache reads (readahead), write-through or writeback-cache
//! writes, open-flag policy (KEEP_CACHE / DIRECT_IO), AUTO_INVAL_DATA, notify STORE / RETRIEVE /
//! INVAL_INODE ranges, O_APPEND serialisation, SEEK_DATA / SEEK_HOLE.
//!
//! Hostile-server rules: cache keys exist only for node ids below 2^40 (`fast::key_of`), a read never
//! hands out bytes past the size the attributes name, STORE fills whole pages only (a partial page
//! only patches an already cached one), a writeback WRITE has a deadline and a dead connection fails
//! it, so the flush of one inode can never wedge for good.
use super::*;
use alloc::collections::BTreeSet;
use core::sync::atomic::AtomicU64;
use spin::Once;
use fscore::filemap::{self, Fm, Mappings, PageStore, Run, PG};
use crate::kenv::{self, KSTORE};
use crate::proto::{F_AUTO_INVAL_DATA, F_WRITEBACK_CACHE, LSEEK, SETATTR_MTIME_CTIME};

pub(super) const WRITE_CACHE: u32 = 1; // FUSE_WRITE_CACHE in write_flags
/// A writeback WRITE the daemon does not answer within this long fails (EIO) and the page is dropped.
const WB_DEADLINE_NS: u64 = 30_000_000_000;
const STORE_MAX_PAGES: u64 = 256;

pub struct Local { pub size: u64, pub mtime_ns: i64 }

pub struct Pc {
    pub maps: Mappings,
    pub sb: Once<SbId>,
    pub keys: Mutex<BTreeSet<u64>>,
    /// Inodes with writeback-cache state the daemon has not seen: the kernel's size and mtime/ctime.
    pub local: Mutex<BTreeMap<u64, Local>>,
    /// (size, mtime) of the last attributes seen, for AUTO_INVAL_DATA.
    pub seen: Mutex<BTreeMap<u64, (u64, i64)>>,
    /// Our own write-through changed the daemon's mtime: the next attribute refresh is not foreign.
    pub selfw: Mutex<BTreeSet<u64>>,
    /// O_APPEND gate (inodes with an append in flight).
    pub busy: Mutex<BTreeSet<u64>>,
    pub no_lseek: core::sync::atomic::AtomicBool,
    /// A writeback WRITE timed out when the connection had taken this many replies (`u64::MAX` = no stall):
    /// later writeback fails at once until the daemon answers something.
    pub wb_stall: AtomicU64,
}
impl Pc {
    pub fn new() -> Pc {
        Pc { maps: Mappings::new(), sb: Once::new(), keys: Mutex::new(BTreeSet::new()),
             local: Mutex::new(BTreeMap::new()), seen: Mutex::new(BTreeMap::new()), selfw: Mutex::new(BTreeSet::new()),
             busy: Mutex::new(BTreeSet::new()), no_lseek: core::sync::atomic::AtomicBool::new(false), wb_stall: AtomicU64::new(u64::MAX) }
    }
}

/// `AddressSpaceOps` of one connection for the duration of a cached call: fills READ through `fh`.
pub struct FuseAs<'a> { pub fs: &'a FuseFs, pub fh: Fh, pub cr: Cr }

impl AddressSpaceOps for FuseAs<'_> {
    fn read_run(&self, ino: Ino, off: u64, buf: &mut [u8]) -> R<usize> {
        let mut done = 0usize;
        while done < buf.len() {
            let n = (buf.len() - done).min(self.fs.max_io());
            let r = match self.fs.rd(ino, self.fh, off + done as u64, n, &self.cr) { Ok(r) => r, Err(e) => return if done > 0 { Ok(done) } else { Err(e) } };
            buf[done..done + r.len()].copy_from_slice(&r);
            done += r.len();
            if r.len() < n { break; }
        }
        Ok(done)
    }
    fn write_through(&self, ino: Ino, off: u64, src: &[u8]) -> R<usize> {
        let mut done = 0usize;
        while done < src.len() {
            let n = (src.len() - done).min(self.fs.max_io());
            let w = match self.fs.wr(ino, self.fh, off + done as u64, &src[done..done + n], 0, &self.cr, 0) { Ok(w) => w, Err(e) => return if done > 0 { Ok(done) } else { Err(e) } };
            done += w;
            if w < n { break; }
        }
        Ok(done)
    }
    fn writepages(&self, ino: Ino, pages: &[DirtyPage]) -> R<()> {
        let (fh, cr) = self.fs.writer_of(ino).ok_or(EIO)?;
        let rn = self.fs.tr.replies();
        let stall = self.fs.pc.wb_stall.load(Relaxed);
        if stall != u64::MAX {
            if stall == rn { return Err(EIO); }
            self.fs.pc.wb_stall.store(u64::MAX, Relaxed);
        }
        let mut i = 0usize;
        while i < pages.len() {
            let mut data: Vec<u8> = Vec::new();
            let start = pages[i].pgoff;
            let mut j = i;
            while j < pages.len() && pages[j].pgoff == start + (j - i) as u64 && data.len() + PG <= self.fs.max_io() {
                // SAFETY: `frame_va` is a pinned page frame of `len` valid bytes (filemap::writeback).
                if data.try_reserve(PG).is_err() { break; }
                data.extend_from_slice(unsafe { core::slice::from_raw_parts(pages[j].frame_va as *const u8, (pages[j].len as usize).min(PG)) });
                j += 1;
                if (pages[j - 1].len as usize) < PG { break; }
            }
            // No memory for even one page: send that page from its (pinned) frame.
            let data: &[u8] = if j > i { &data } else {
                j = i + 1;
                // SAFETY: as above.
                unsafe { core::slice::from_raw_parts(pages[i].frame_va as *const u8, (pages[i].len as usize).min(PG)) }
            };
            let w = match self.fs.wr(ino, fh, start * PG as u64, data, WRITE_CACHE, &cr, kenv::monotonic_ns() + WB_DEADLINE_NS) {
                Ok(w) => w,
                // A signal never loses data: the pages stay dirty and the flush is retried.
                Err(e) if e == Errno(4) => return Err(EAGAIN),
                Err(e) => { if e == Errno(110) { self.fs.pc.wb_stall.store(rn, Relaxed); } return Err(e); }
            };
            if w != data.len() { return Err(EIO); }
            i = j;
        }
        Ok(())
    }
    fn invalidate(&self, _ino: Ino, _off: u64, _len: u64) {}
}

/// Held while an `O_APPEND` write of one inode is in flight.
pub(super) struct AppendGate<'a> { fs: &'a FuseFs, ino: u64 }
impl Drop for AppendGate<'_> { fn drop(&mut self) { self.fs.pc.busy.lock().remove(&self.ino); kenv::wake_poll(); } }

/// A read, write or notification still running at the unmount can cache pages after `pc_shutdown`; each holds the
/// file system, so what they left goes with the last of them.
#[cfg(feature = "kernel")]
impl Drop for FuseFs { fn drop(&mut self) { self.pc_shutdown(); } }

impl FuseFs {
    #[cfg(feature = "kernel")]
    pub fn set_port(&self, p: u32) { self.sv.set_port(p); }
    pub(super) fn pc_sb(&self) -> Option<SbId> {
        if let Some(s) = self.pc.sb.get() { return Some(*s); }
        let s = self.sv.sb_id()?;
        self.pc.sb.call_once(|| s);
        Some(s)
    }
    pub(super) fn hd_of(&self, ino: Ino, fh: Fh) -> Option<Hd> { self.st.lock().handles.get(&(ino.0, fh.0)).and_then(|v| v.first().copied()) }
    /// A writable open handle of `ino` and the credentials it was opened with (WRITE of dirty pages).
    pub(super) fn writer_of(&self, ino: Ino) -> Option<(Fh, Cr)> {
        let s = self.st.lock();
        for (k, v) in s.handles.range((ino.0, 0)..=(ino.0, u64::MAX)) {
            if let Some(h) = v.iter().find(|h| h.wr && !h.dir) { return Some((Fh(k.1), Cr { uid: h.uid, gid: h.gid, pid: h.pid })); }
        }
        None
    }
    pub(super) fn wb_on(&self) -> bool { self.init().flags & F_WRITEBACK_CACHE != 0 }

    fn with_fm<T>(&self, ino: Ino, fh: Fh, cr: Cr, policy: WritePolicy, f: impl FnOnce(&Fm, u64) -> T) -> Option<T> {
        let sb = self.pc_sb()?;
        let key = fscore::fast::key_of(sb, ino.0)?;
        let aops = FuseAs { fs: self, fh, cr };
        let fm = Fm { store: kenv::store(), aops: &aops, maps: &self.pc.maps, sb, policy };
        Some(f(&fm, key))
    }

    /// File size as the kernel knows it: the writeback-cache overlay, else the (TTL cached) attributes.
    pub(super) fn cur_size(&self, ino: Ino) -> R<u64> {
        let local = self.pc.local.lock().get(&ino.0).map(|l| l.size);
        if let Some(s) = local { return Ok(s); }
        self.sv.attr(ino.0).map(|a| a.size)
    }
    /// The size without asking the daemon (a notify runs inside the daemon's own write(): a GETATTR
    /// would wait for the very thread that is writing): overlay, page cache, then cached attributes.
    fn peek_size(&self, ino: Ino, key: u64) -> Option<u64> {
        let local = self.pc.local.lock().get(&ino.0).map(|l| l.size);
        if local.is_some() { return local; }
        if let Some(s) = KSTORE.file_size(key) { return Some(s); }
        self.sv.peek_attr(ino.0).map(|a| a.size)
    }
    /// Apply the writeback-cache overlay to attributes read from the daemon.
    pub(super) fn overlay(&self, ino: u64, a: &mut Attr) {
        if let Some(l) = self.pc.local.lock().get(&ino) { a.size = l.size; a.mtime_ns = l.mtime_ns; a.ctime_ns = l.mtime_ns; }
    }
    /// AUTO_INVAL_DATA: attributes whose size or mtime changed behind our back drop the cached pages.
    pub(super) fn note_attr(&self, ino: Ino, a: &Attr) {
        if self.init().flags & F_AUTO_INVAL_DATA == 0 || self.pc.local.lock().contains_key(&ino.0) { return; }
        let new = (a.size, a.mtime_ns);
        let old = self.pc.seen.lock().insert(ino.0, new);
        if matches!(old, Some(o) if o != new) {
            if self.pc.selfw.lock().remove(&ino.0) { return; }
            self.drop_clean_pages(ino);
        }
    }
    /// Drop the clean cached pages of `ino` (dirty ones stay) (a notify must never wait on the daemon).
    pub(super) fn drop_clean_pages(&self, ino: Ino) {
        let Some(sb) = self.pc_sb() else { return };
        let Some(key) = fscore::fast::key_of(sb, ino.0) else { return };
        KSTORE.invalidate_clean_range(key, 0, u64::MAX / PG as u64);
    }
    pub(super) fn pc_invalidate(&self, ino: Ino, off: u64, len: u64) {
        if off >= 1 << 62 { self.pc.seen.lock().remove(&ino.0); return; } // attributes only
        let Some(sb) = self.pc_sb() else { return };
        let Some(key) = fscore::fast::key_of(sb, ino.0) else { return };
        self.pc.seen.lock().remove(&ino.0);
        let last = if len == 0 { u64::MAX / PG as u64 } else { off.saturating_add(len - 1) / PG as u64 };
        KSTORE.invalidate_clean_range(key, off / PG as u64, last);
    }

    /// Write the dirty pages of `ino` back (WRITE with FUSE_WRITE_CACHE), report the errors recorded
    /// since handle `fh` last looked, then tell the daemon the kernel's mtime/ctime.
    pub(super) fn flush_inode(&self, ino: Ino, fh: Option<Fh>) -> R<()> { self.flush_inode_all(ino, fh).0 }
    /// [`flush_inode`](Self::flush_inode), and whether every page that was dirty at the call was dealt with (false:
    /// the daemon's connection deferred some). Pages a writer dirtied since do not count.
    fn flush_inode_all(&self, ino: Ino, fh: Option<Fh>) -> (R<()>, bool) {
        let Some(key) = self.pc_sb().and_then(|sb| fscore::fast::key_of(sb, ino.0)) else { return (Ok(()), true) };
        let mut all = true;
        let overlay = self.pc.local.lock().contains_key(&ino.0);
        let idle = KSTORE.dirty_in(key, key) == 0 && !overlay;
        // A failed write-back (an earlier msync(MS_ASYNC) or flusher round) leaves clean pages and a recorded error:
        // the handle still has to see it, so an idle inode only skips the write-back.
        if !idle { self.with_fm(ino, Fh(0), Cr { uid: 0, gid: 0, pid: 0 }, WritePolicy::Back, |fm, k| { all = filemap::writeback_all(fm, k, k); }); }
        let mut res = Ok(());
        if let Some(fh) = fh {
            if let Some(m) = self.pc.maps.peek(ino) {
                let mut s = self.st.lock();
                if let Some(h) = s.handles.get_mut(&(ino.0, fh.0)).and_then(|v| v.first_mut()) { res = m.err.check(&mut h.since); }
            }
        }
        if KSTORE.dirty_in(key, key) == 0 {
            let l = self.pc.local.lock().remove(&ino.0);
            if let Some(l) = l {
                if let Some((_, cr)) = self.writer_of(ino) {
                    let mut b = [0u8; 88];
                    p32(&mut b, 0, SETATTR_MTIME_CTIME);
                    let (s, n) = (l.mtime_ns.div_euclid(1_000_000_000) as u64, l.mtime_ns.rem_euclid(1_000_000_000) as u32);
                    p64(&mut b, 40, s); p32(&mut b, 60, n); p64(&mut b, 48, s); p32(&mut b, 64, n);
                    // As a last close: it reaches the daemon also when the caller is being killed.
                    let _ = self.request(SETATTR, ino.0, None, &cr, &[&b], &Wait { keep: true, ..Wait::default() });
                }
                self.sv.drop_inode(ino.0);
            }
        }
        (res, all)
    }
    /// [`flush_inode`](Self::flush_inode) for fsync: pages that could not be written after a few rounds are EIO, never Ok.
    pub(super) fn fsync_pages(&self, ino: Ino, fh: Fh) -> R<()> {
        let (r, all) = self.flush_inode_all(ino, Some(fh));
        r?;
        if all { Ok(()) } else { Err(EIO) }
    }
    pub(super) fn flush_all(&self) {
        let keys: Vec<u64> = self.pc.keys.lock().iter().copied().collect();
        for k in keys {
            // Deferred pages (EAGAIN) stay dirty: again, a bounded number of times, before the caller drops them.
            for _ in 0..4 { if self.flush_inode_all(Ino(k & filemap::INO_MASK), None).1 { break; } }
        }
    }
    /// drop_caches: write everything back, then drop the clean pages: what a writer dirtied meanwhile stays, also in a
    /// file that was opened just now. A file that is open (or mapped: a mapping holds a handle) also keeps its size and
    /// its error sequence.
    pub(super) fn pc_drop_caches(&self) {
        if !self.tr.dead() { self.flush_all(); }
        let keys: Vec<u64> = self.pc.keys.lock().iter().copied().collect();
        for k in keys {
            let ino = Ino(k & filemap::INO_MASK);
            self.drop_clean_pages(ino);
            self.pc_forget_idle(ino, k);
        }
    }
    /// Forget what is kept about a file that is not open and has no dirty page. An open adds its handle under the
    /// lock held here, and only a handle can write or map: no store can come between the checks and the drop.
    pub(super) fn pc_forget_idle(&self, ino: Ino, key: u64) {
        let s = self.st.lock();
        if s.handles.range((ino.0, 0)..=(ino.0, u64::MAX)).next().is_some() || KSTORE.dirty_in(key, key) != 0 { return; }
        if self.pc.keys.lock().remove(&key) { KSTORE.drop_file(key); }
        self.pc.maps.forget(ino);
        self.pc.local.lock().remove(&ino.0);
        self.pc.seen.lock().remove(&ino.0);
        self.pc.selfw.lock().remove(&ino.0);
    }
    /// The mount is gone (its files are closed, what could be written back is): forget every cached page, also those of
    /// files that were open at a forced unmount or whose daemon died. A module's mount: the kernel drops the key range.
    #[cfg(feature = "kernel")]
    pub(crate) fn pc_shutdown(&self) {
        let keys: Vec<u64> = core::mem::take(&mut *self.pc.keys.lock()).into_iter().collect();
        for k in keys { KSTORE.drop_file(k); self.pc.maps.forget(Ino(k & filemap::INO_MASK)); }
        self.pc.local.lock().clear();
        self.pc.seen.lock().clear();
        self.pc.selfw.lock().clear();
    }
    pub(super) fn pc_forget(&self, ino: Ino) {
        let _ = self.flush_inode(ino, None);
        if let Some(key) = self.pc_sb().and_then(|sb| fscore::fast::key_of(sb, ino.0)) {
            if self.pc.keys.lock().remove(&key) { KSTORE.drop_file(key); }
        }
        self.pc.maps.forget(ino);
        self.pc.local.lock().remove(&ino.0);
        self.pc.seen.lock().remove(&ino.0);
        self.pc.selfw.lock().remove(&ino.0);
    }
    /// The file's data may have changed under the cache (an open without KEEP_CACHE): flush, then drop it all.
    pub(super) fn pc_drop_all(&self, ino: Ino) {
        self.pc.seen.lock().remove(&ino.0);
        let cached = self.pc_sb().and_then(|sb| fscore::fast::key_of(sb, ino.0)).map_or(false, |k| self.pc.keys.lock().contains(&k));
        if !cached { return; }
        let _ = self.flush_inode(ino, None);
        // Back, also without FUSE_WRITEBACK_CACHE: a page that a racing store through a mapping dirtied meanwhile is
        // written, not dropped.
        self.with_fm(ino, Fh(0), Cr { uid: 0, gid: 0, pid: 0 }, WritePolicy::Back, |fm, _| filemap::invalidate_range(fm, ino, 0, u64::MAX));
    }
    /// The daemon made a hole in `[off, off + len)` (Linux `truncate_pagecache_range`). The pages wholly inside go, the
    /// dirty ones too: a store through a mapping dirtied them during the call, and writing such a page back whole would
    /// put the old bytes around the store into the hole. A page that is only partly inside keeps its other bytes (and
    /// its dirty state), the part in the hole becomes zero.
    pub(super) fn pc_hole(&self, ino: Ino, off: u64, len: u64) {
        static ZERO: [u8; PG] = [0; PG];
        self.pc.seen.lock().remove(&ino.0);
        let Some(key) = self.pc_sb().and_then(|sb| fscore::fast::key_of(sb, ino.0)) else { return };
        let pg = PG as u64;
        let end = off.saturating_add(len);
        let (first, stop) = (off.div_ceil(pg), end / pg); // the whole pages
        if first < stop { KSTORE.invalidate_range(key, first, stop - 1); }
        let head = end.min(first * pg);
        if off < head { KSTORE.update_cached(key, off, &ZERO[..(head - off) as usize]); }
        let tail = off.max(stop * pg);
        // (a hole inside one page is all head)
        if tail >= head && tail < end { KSTORE.update_cached(key, tail, &ZERO[..(end - tail) as usize]); }
    }
    pub(super) fn pc_truncated(&self, ino: Ino, size: u64) {
        // The overlay must not keep a size the truncate just made stale.
        if let Some(l) = self.pc.local.lock().get_mut(&ino.0) { l.size = size; }
        self.with_fm(ino, Fh(0), Cr { uid: 0, gid: 0, pid: 0 }, WritePolicy::Through, |fm, _| filemap::truncate(fm, ino, size));
    }

    /// Cached read of an open regular file; `None` = not cacheable here (DIRECT_IO, no key, ...).
    pub(super) fn cached_read(&self, ino: Ino, fh: Fh, off: u64, dst: *mut u8, len: usize, cx: &Cx) -> Option<R<usize>> {
        self.cached_read_x(ino, fh, off, dst, len, cx, false)
    }
    /// `fault`: the read is a mapping's page fault, which fills the page cache even for a DIRECT_IO file.
    pub(super) fn cached_read_x(&self, ino: Ino, fh: Fh, off: u64, dst: *mut u8, len: usize, cx: &Cx, fault: bool) -> Option<R<usize>> {
        let hd = self.hd_of(ino, fh)?;
        if hd.dir || (hd.oflags & 1 != 0 && !fault) { return None; }
        if self.st.lock().nodes.get(&ino.0).map(|n| n.kind) != Some(S_IFREG) { return None; }
        let size = match self.cur_size(ino) { Ok(s) => s, Err(e) => return Some(Err(e)) };
        let r = self.with_fm(ino, fh, Self::cr(cx), WritePolicy::Through, |fm, key| {
            if KSTORE.file_size(key).is_none() { self.pc.keys.lock().insert(key); }
            filemap::read(fm, ino, size, off, dst, len)
        })?;
        Some(if r < 0 { Err(Errno((-r) as i32)) } else { Ok(r as usize) })
    }

    /// Write through the page cache (Back with WRITEBACK_CACHE, else Through); `None` = not cacheable.
    pub(super) fn cached_write(&self, ino: Ino, fh: Fh, off: u64, src: *const u8, len: usize, cx: &Cx, size: u64) -> Option<R<usize>> {
        let hd = self.hd_of(ino, fh)?;
        if hd.dir || hd.oflags & 1 != 0 { return None; }
        if self.st.lock().nodes.get(&ino.0).map(|n| n.kind) != Some(S_IFREG) { return None; }
        let back = self.wb_on();
        let policy = if back { WritePolicy::Back } else { WritePolicy::Through };
        if back {
            // balance_dirty never writes back the inode being written (the flusher does only every 5 s),
            // so a single big file would fill the cache with dirty pages: throttle it here.
            if let Some(key) = self.pc_sb().and_then(|sb| fscore::fast::key_of(sb, ino.0)) {
                if KSTORE.dirty_in(key, key) + len / PG + 2 > KSTORE.dirty_limit() { let _ = self.flush_inode(ino, None); }
            }
        }
        let r = self.with_fm(ino, fh, Self::cr(cx), policy, |fm, key| {
            if KSTORE.file_size(key).is_none() { self.pc.keys.lock().insert(key); KSTORE.set_size(key, size); }
            filemap::write(fm, ino, cx, size, off, src, len)
        })?;
        if r < 0 { return Some(Err(Errno((-r) as i32))); }
        let n = r as u64;
        let end = size.max(off + n);
        if back {
            let ks = self.pc_sb().and_then(|sb| fscore::fast::key_of(sb, ino.0)).and_then(|k| KSTORE.file_size(k)).unwrap_or(0);
            let mut l = self.pc.local.lock();
            let e = l.entry(ino.0).or_insert(Local { size: 0, mtime_ns: 0 });
            e.size = e.size.max(ks).max(end);
            e.mtime_ns = kenv::realtime_ns() as i64;
        } else {
            self.pc.selfw.lock().insert(ino.0);
            if let Some(key) = self.pc_sb().and_then(|sb| fscore::fast::key_of(sb, ino.0)) { KSTORE.note_size(key, end); }
        }
        Some(Ok(n as usize))
    }

    pub(super) fn gate(&self, ino: Ino) -> R<AppendGate<'_>> {
        loop {
            if self.pc.busy.lock().insert(ino.0) { return Ok(AppendGate { fs: self, ino: ino.0 }); }
            if self.tr.dead() { return Err(ENOTCONN); }
            if kenv::has_signal() { return Err(Errno(4)); }
            kenv::poll_prepare_until(kenv::monotonic_ns() + 1_000_000);
            if !self.pc.busy.lock().contains(&ino.0) { kenv::poll_cancel(); continue; }
            kenv::poll_commit();
        }
    }
    /// `O_APPEND`: EOF is read and the data written under a per-inode gate (a sleeping gate, never a
    /// spin lock across a daemon call), so two appenders can never take the same offset.
    pub(super) fn append(&self, ino: Ino, fh: Fh, src: *const u8, len: usize, cx: &Cx) -> R<(usize, u64)> {
        self.known(ino)?;
        if self.cfg.rdonly { return Err(EROFS); }
        let _g = self.gate(ino)?;
        let local = self.pc.local.lock().get(&ino.0).map(|l| l.size);
        let size = match local { Some(s) => s, None => self.getattr_ttl(ino)?.0.size };
        let n = self.write_at(ino, fh, size, src, len, cx, size)?;
        Ok((n, size))
    }

    /// FUSE_LSEEK for SEEK_DATA / SEEK_HOLE; a daemon without it gets the generic answer.
    pub(super) fn lseek_dh(&self, ino: Ino, fh: Fh, off: u64, whence: u32, size: u64, cx: &Cx) -> R<u64> {
        self.known(ino)?;
        if off >= size { return Err(ENXIO); }
        if !self.pc.no_lseek.load(Relaxed) {
            let _ = self.flush_inode(ino, None);
            let mut b = [0u8; 24];
            p64(&mut b, 0, fh.0); p64(&mut b, 8, off); p32(&mut b, 16, whence);
            match self.call(LSEEK, ino.0, &Self::cr(cx), &[&b]) {
                Ok(r) => {
                    if r.len() < 8 { return Err(EIO); }
                    let o = u64_at(&r, 0);
                    // A hole may start at EOF, data never; nothing may lie before the start offset.
                    if o < off || o > size || (whence == 3 && o >= size) { return Err(EIO); }
                    return Ok(o);
                }
                Err(e) if e == ENOSYS => { self.pc.no_lseek.store(true, Relaxed); }
                Err(e) => return Err(e),
            }
        }
        Ok(if whence == 3 { off } else { size })
    }

    // ── notify STORE / RETRIEVE ──────────────────────────────────────────────────────────────
    /// `fuse_notify_store_out` + data: put the bytes into the page cache (whole pages are created, a
    /// partial page only patches an already cached one). Never reads from or waits for the daemon.
    pub(super) fn notify_store(&self, p: &[u8]) {
        if p.len() < 24 { return; }
        let (id, off, sz) = (u64_at(p, 0), u64_at(p, 8), u32_at(p, 16) as usize);
        let data = &p[24..];
        let sz = sz.min(data.len());
        if sz == 0 || off.checked_add(sz as u64).map_or(true, |e| e > i64::MAX as u64) || !self.st.lock().nodes.contains_key(&id) { return; }
        let ino = Ino(id);
        let Some(key) = self.pc_sb().and_then(|sb| fscore::fast::key_of(sb, id)) else { return };
        if self.st.lock().nodes.get(&id).map(|n| n.kind) != Some(S_IFREG) { return; }
        let Some(size) = self.peek_size(ino, key) else { return };
        if KSTORE.file_size(key).is_none() { self.pc.keys.lock().insert(key); KSTORE.set_size(key, size); }
        let end = off + sz as u64;
        // Linux fuse_notify_store: data past the end of the file extends i_size (until the next attribute refresh).
        if end > size {
            self.pc.local.lock().insert(id, Local { size: end, mtime_ns: kenv::realtime_ns() as i64 });
            KSTORE.note_size(key, end);
            self.sv.drop_inode(id);
        }
        KSTORE.update_cached(key, off, &data[..(end - off) as usize]);
        let first = off.div_ceil(PG as u64);
        let last = end / PG as u64;
        let mut pg = first;
        while pg < last && pg - first < STORE_MAX_PAGES {
            if KSTORE.make_room(1, false) {
                if let Some((token, n)) = KSTORE.begin_fill(key, pg, 1) {
                    let (base, got) = KSTORE.alloc_run(1);
                    if got == 0 { KSTORE.abort_fill(key, token, pg, n); break; }
                    let o = (pg * PG as u64 - off) as usize;
                    // SAFETY: `base` is a frame we own until `end_fill` publishes it.
                    unsafe { core::ptr::copy_nonoverlapping(data.as_ptr().add(o), KSTORE.page_ptr(base), PG); }
                    KSTORE.flush(KSTORE.page_ptr(base), PG);
                    KSTORE.end_fill(key, token, pg, &[base], PG);
                    if n > 1 { KSTORE.abort_fill(key, token, pg + 1, n - 1); }
                }
            }
            pg += 1;
        }
    }
    /// `fuse_notify_retrieve_out`: answer with the cached bytes (up to the first uncached page).
    pub(super) fn notify_retrieve(&self, p: &[u8]) {
        if p.len() < 32 { return; }
        let (nu, id, off, sz) = (u64_at(p, 0), u64_at(p, 8), u64_at(p, 16), u32_at(p, 24) as u64);
        if !self.st.lock().nodes.contains_key(&id) { return; }
        let mut out: Vec<u8> = Vec::new();
        let key = self.pc_sb().and_then(|sb| fscore::fast::key_of(sb, id));
        if let (Some(key), Some(size)) = (key, key.and_then(|k| self.peek_size(Ino(id), k))) {
            let end = off.saturating_add(sz.min(self.max_io() as u64)).min(size);
            let mut pos = off;
            while pos < end {
                let mut fr = [0usize; 1];
                match KSTORE.pin_run(key, pos / PG as u64, &mut fr) {
                    Run::Hit(n) if n >= 1 => {
                        let po = (pos % PG as u64) as usize;
                        let take = ((PG - po) as u64).min(end - pos) as usize;
                        // SAFETY: the frame is pinned.
                        out.extend_from_slice(unsafe { core::slice::from_raw_parts(KSTORE.page_ptr(fr[0]).add(po), take) });
                        KSTORE.unpin(&fr);
                        pos += take as u64;
                    }
                    _ => break,
                }
            }
        }
        let mut h = [0u8; 40];
        p64(&mut h, 8, off); p32(&mut h, 16, out.len() as u32);
        self.tr.reply_notify(nu, id, &[&h, &out]);
    }
}
