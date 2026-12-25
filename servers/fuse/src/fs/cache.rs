//! FUSE data path on `fscore::filemap`: page-cache reads (readahead), write-through or writeback-cache
//! writes, open-flag policy (KEEP_CACHE / DIRECT_IO), AUTO_INVAL_DATA, notify STORE / RETRIEVE /
//! INVAL_INODE ranges, O_APPEND serialisation, SEEK_DATA / SEEK_HOLE.
//!
//! Hostile-server rules: cache keys exist only for node ids below 2^40 (`fast::key_of`), a read never
//! hands out bytes past the size the attributes name, STORE fills whole pages only (a partial page
//! only patches an already cached one).
//!
//! Written pages wait for the daemon without a limit, as on Linux; an error answer or the end of the connection fails them.
//! Only who needs the result waits: fsync, close, umount. Everybody else (the flusher, sync(2), msync MS_ASYNC, a
//! throttled writer, the handle of an unmapped file) sends the WRITE with a copy of the pages and goes on; [`Late`] tracks it until
//! the answer. The process that waits can be killed: its WRITE stays in `Late`, its handle in `closing`.
use super::*;
use alloc::collections::BTreeSet;
use core::sync::atomic::{AtomicBool, AtomicUsize};
use spin::Once;
use fscore::filemap::{self, Fm, Mappings, PageStore, Run, PG};
use crate::kenv::{self, KSTORE};
use crate::proto::{F_AUTO_INVAL_DATA, F_WRITEBACK_CACHE, LSEEK, SETATTR_MTIME_CTIME};

pub(super) const WRITE_CACHE: u32 = 1; // FUSE_WRITE_CACHE in write_flags
/// Writeback WRITEs at work before those who do not wait send no more (Linux: `max_background`), counted as full batches
/// of pages: scattered pages make more requests, not more data.
const MAX_BACKGROUND: usize = 12;
const STORE_MAX_PAGES: u64 = 256;

pub struct Local { pub size: u64, pub mtime_ns: i64 }

/// A writeback WRITE without its answer: bytes `off..end` of `ino`, through handle `fh`. Another WRITE or READ of the range
/// waits for it. (A READ only for write-back: a write(2) puts its bytes into the pages that are being read.)
pub struct Late { ino: u64, fh: u64, off: u64, end: u64, kind: LateKind,
                  /// Of two for the same bytes the smaller one is first.
                  turn: u64 }
#[derive(Clone, Copy, PartialEq)]
enum LateKind {
    Back,
    /// Of a write(2) without writeback cache, which may be gone already. No flush waits for it: fsync and close would not end while
    /// others go on writing, nor a sync after the daemon has stopped to answer.
    Through,
    /// No WRITE at all, see [`FuseFs::no_writes`].
    Stop,
}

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
    pub no_lseek: AtomicBool,
    /// By request id, or that of a [`Claim`]. Taken before `CONNS`, after `st`.
    late: Mutex<BTreeMap<u64, Late>>,
    claims: AtomicU64,
    nlate: AtomicUsize,
    /// Closed handles that written pages still need ([`FuseFs::close_later`]).
    closing: Mutex<Vec<(Ino, Fh)>>,
}
impl Pc {
    pub fn new() -> Pc {
        Pc { maps: Mappings::new(), sb: Once::new(), keys: Mutex::new(BTreeSet::new()),
             local: Mutex::new(BTreeMap::new()), seen: Mutex::new(BTreeMap::new()), selfw: Mutex::new(BTreeSet::new()),
             busy: Mutex::new(BTreeSet::new()), no_lseek: AtomicBool::new(false),
             late: Mutex::new(BTreeMap::new()), claims: AtomicU64::new(0), nlate: AtomicUsize::new(0), closing: Mutex::new(Vec::new()) }
    }
}

/// `AddressSpaceOps` of one connection for the duration of a cached call: fills READ through `fh`.
/// `wait`: `writepages` returns with the daemon's answer, else when the WRITEs are sent.
pub struct FuseAs<'a> { pub fs: &'a FuseFs, pub fh: Fh, pub cr: Cr, pub wait: bool, gave_up: AtomicBool,
                        /// From the WRITEs of a write(2) until the cached pages have its bytes.
                        through: Mutex<Option<(Claim<'a>, kenv::MustFinish)>> }

impl AddressSpaceOps for FuseAs<'_> {
    fn read_run(&self, ino: Ino, off: u64, buf: &mut [u8]) -> R<usize> {
        let mut done = 0usize;
        while done < buf.len() {
            let n = (buf.len() - done).min(self.fs.max_io());
            let r = match self.fs.rd(ino, self.fh, off + done as u64, n, &self.cr, true) { Ok(r) => r, Err(e) => return if done > 0 { Ok(done) } else { Err(e) } };
            buf[done..done + r.len()].copy_from_slice(&r);
            done += r.len();
            if r.len() < n { break; }
        }
        Ok(done)
    }
    fn write_through(&self, ino: Ino, off: u64, src: &[u8]) -> R<usize> {
        let stay = kenv::MustFinish::new();
        let c = self.fs.queue(ino, off, off.saturating_add(src.len() as u64), (self.fh, self.cr), LateKind::Through, true)?;
        let turn = c.turn;
        *self.through.lock() = Some((c, stay));
        let mut done = 0usize;
        while done < src.len() {
            let n = (src.len() - done).min(self.fs.max_io());
            let w = match self.fs.wr_claimed(ino, self.fh, off + done as u64, &src[done..done + n], &self.cr, turn) {
                Ok(w) => w,
                Err(e) => { if done > 0 { break; } self.written_through(); return Err(e); }
            };
            done += w;
            if w < n { break; }
        }
        Ok(done)
    }
    fn written_through(&self) { let c = self.through.lock().take(); drop(c); }
    fn writepages(&self, ino: Ino, pages: &[DirtyPage]) -> R<()> {
        // EAGAIN: the pages stay dirty and are tried again later.
        if self.gave_up.load(Relaxed) { return Err(EAGAIN); }
        if !self.wait && pages.iter().any(|p| self.fs.late_busy(ino, p.pgoff * PG as u64, (p.pgoff + 1) * PG as u64)) { return Err(EAGAIN); }
        let most = (self.fs.max_io() / PG).max(1);
        let mut i = 0usize;
        while i < pages.len() {
            let mut j = i + 1;
            while j < pages.len() && j - i < most && pages[j].pgoff == pages[j - 1].pgoff + 1 { j += 1; }
            let t = kenv::monotonic_ns();
            let (n, done) = match self.fs.wr_cached(ino, &pages[i..j], self.wait) {
                // Waited in vain for the WRITE before it: not once more for every page.
                Err(EAGAIN) if self.wait && kenv::in_exit().is_some() && self.fs.tr.exit_waited(t) => { self.gave_up.store(true, Relaxed); return Err(EAGAIN); }
                r => r?,
            };
            i += n;
            if !done && self.wait {
                self.gave_up.store(true, Relaxed);
                if i < pages.len() { return Err(EAGAIN); }
            }
        }
        Ok(())
    }
    fn invalidate(&self, _ino: Ino, _off: u64, _len: u64) {}
    fn cur_size(&self, ino: Ino) -> Option<R<u64>> { Some(self.fs.cur_size(ino)) }
}

/// The body of a WRITE before its data.
fn write_in(fh: Fh, off: u64, len: usize, flags: u32) -> [u8; 40] {
    let mut b = [0u8; 40];
    p64(&mut b, 0, fh.0); p64(&mut b, 8, off); p32(&mut b, 16, len as u32); p32(&mut b, 20, flags);
    b
}

/// Ids in `late` that are no request.
const CLAIM: u64 = 1 << 63;
/// See [`FuseFs::claim`]. `fh`: the handle to write through, which is not released before the claim is gone.
pub struct Claim<'a> { fs: &'a FuseFs, id: u64, turn: u64, fh: Fh, cr: Cr }
const NO_HANDLE: (Fh, Cr) = (Fh(0), Cr { uid: 0, gid: 0, pid: 0 });
impl Drop for Claim<'_> {
    fn drop(&mut self) {
        self.fs.late_take(self.id);
        if !self.fs.pc.closing.lock().is_empty() { self.fs.finish_closing(); }
    }
}

/// Held while a write that may extend one inode, or a truncate of it, is in flight, also across the daemon's answers. A kill
/// of the group waits for it: a holder reaped in place would keep the inode closed for ever.
pub(super) struct AppendGate<'a> { fs: &'a FuseFs, ino: u64, _stay: kenv::MustFinish }
impl Drop for AppendGate<'_> { fn drop(&mut self) { self.fs.pc.busy.lock().remove(&self.ino); kenv::wake_poll(); } }

/// A read, write or notification still running at the unmount can cache pages after `pc_shutdown`; each holds the
/// file system, so what they left goes with the last of them.
#[cfg(feature = "kernel")]
impl Drop for FuseFs { fn drop(&mut self) { self.pc_shutdown(); } }

/// What a writeback error is for fsync: "again" and "interrupted" are the kernel's own words here.
fn wb_errno(e: i32) -> Errno { match eno(e) { Errno(4) | EAGAIN => EIO, e => e } }

impl FuseFs {
    /// Nobody else writes the bytes `off..end` of `ino` while the claim lives, and no READ of them begins.
    fn claim(&self, ino: Ino, off: u64, end: u64, wait: bool) -> R<Claim<'_>> {
        loop {
            // (`do_release` looks for the handle in `late` while it holds `st`)
            let c = self.queue(ino, off, end, self.writer_of(ino).ok_or(EIO)?, LateKind::Back, wait).map_err(|_| EAGAIN)?;
            // Released before the claim was there: another handle.
            if self.hd_of(ino, c.fh).is_some() { return Ok(c); }
        }
    }
    /// Take a place in `late` and wait for those that touch the same bytes and were there before. Who comes later waits for this one, so
    /// that others who write all the time hold up nobody for ever. EAGAIN: not `wait`, and it is not free. EINTR: the caller is ending.
    fn queue(&self, ino: Ino, off: u64, end: u64, (fh, cr): (Fh, Cr), kind: LateKind, wait: bool) -> R<Claim<'_>> {
        let before = |x: &Late, turn: u64| x.ino == ino.0 && x.off < end && off < x.end && x.turn < turn;
        let c = {
            let mut l = self.pc.late.lock();
            let turn = self.pc.claims.fetch_add(1, Relaxed);
            if !wait && l.values().any(|x| before(x, turn)) { return Err(EAGAIN); }
            l.insert(CLAIM | turn, Late { ino: ino.0, fh: fh.0, off, end, kind, turn });
            self.pc.nlate.store(l.len(), Relaxed);
            Claim { fs: self, id: CLAIM | turn, turn, fh, cr }
        };
        if wait { self.late_wait_for(|x| before(x, c.turn), &self.ending())?; }
        Ok(c)
    }
    /// Until the end of this no WRITE of `ino` begins, and none is on its way when this returns: a truncate of the daemon's file
    /// has no page written after it that it cut off. The caller has the gate; it must not wait for a write-back meanwhile.
    pub(super) fn no_writes(&self, ino: Ino) -> R<Claim<'_>> { self.queue(ino, 0, u64::MAX, NO_HANDLE, LateKind::Stop, true) }
    /// Wait for the WRITEs of `off..end` that are on their way, those of killed writers too: what follows must come after them.
    pub(super) fn after_writes(&self, ino: Ino, off: u64, end: u64) -> R<()> {
        if !self.late_any(|x| x.ino == ino.0) { return Ok(()); }
        let _stay = kenv::MustFinish::new();
        self.queue(ino, off, end, NO_HANDLE, LateKind::Stop, true).map(drop)
    }
    /// One WRITE of a write(2) whose bytes are claimed. If the caller ends before the answer, `late` keeps it until then.
    fn wr_claimed(&self, ino: Ino, fh: Fh, off: u64, data: &[u8], cr: &Cr, turn: u64) -> R<usize> {
        let how = Wait::default();
        // (the node may be forgotten already, the handle holds it)
        let pin = self.pin(ino.0).ok();
        let u = crate::message(WRITE, ino.0, cr, &[&write_in(fh, off, data.len(), 0), data]).and_then(|m| self.tr.push(m, [pin.as_ref().map_or(0, |p| p.id), 0], &how)).map_err(eno)?;
        {
            // Before the wait: `late_done` hears of this request only when its caller has left it there.
            let mut l = self.pc.late.lock();
            l.insert(u, Late { ino: ino.0, fh: fh.0, off, end: off + data.len() as u64, kind: LateKind::Through, turn });
            self.pc.nlate.store(l.len(), Relaxed);
        }
        let r = self.tr.wait(u, &how);
        if matches!(&r, Err(f) if f.left) { core::mem::forget(pin); } else { self.late_take(u); }
        let r = r.map_err(|f| eno(f.err))?;
        if r.len() < 8 || u32_at(&r, 0) as usize > data.len() { return Err(EIO); }
        Ok(u32_at(&r, 0) as usize)
    }
    /// One writeback WRITE of the first of `pages`, which are adjacent: how many of them are dealt with, and whether the daemon has
    /// written them. False: the WRITE is on its way, `late_done` gets the answer (`wait`: the caller is ending). EAGAIN: not sent.
    ///
    /// The pages were dirty when the caller took them. Since then somebody else may have written them, and newer data after
    /// that, so they are looked at again and copied only when no other WRITE of these bytes can go out before this one.
    fn wr_cached(&self, ino: Ino, pages: &[DirtyPage], wait: bool) -> R<(usize, bool)> {
        // `late` would keep the entry of a thread that was reaped here, and every later WRITE of these bytes waits for it.
        let _stay = kenv::MustFinish::new();
        let (first, pg) = (pages[0].pgoff, PG as u64);
        let off = first * pg;
        let claim = self.claim(ino, off, off + (pages.len() * PG) as u64, wait)?;
        let key = self.pc_sb().and_then(|sb| fscore::fast::key_of(sb, ino.0)).ok_or(EIO)?;
        let size = KSTORE.file_size(key).unwrap_or(0);
        let live = |p: &DirtyPage| if KSTORE.still_dirty(key, p.pgoff, KSTORE.phys_of(p.frame_va)) { size.saturating_sub(p.pgoff * pg).min(pg) as usize } else { 0 };
        let gone = pages.iter().take_while(|p| live(p) == 0).count();
        if gone != 0 { return Ok((gone, true)); }
        // SAFETY: `frame_va` is a page frame that `filemap::writeback` has pinned.
        let bytes = |p: &DirtyPage, n: usize| unsafe { core::slice::from_raw_parts(p.frame_va as *const u8, n) };
        let mut data: Vec<u8> = Vec::new();
        let mut n = 0;
        while n < pages.len() {
            let len = live(&pages[n]);
            if len == 0 || data.try_reserve(PG).is_err() { break; }
            data.extend_from_slice(bytes(&pages[n], len));
            n += 1;
            if len < PG { break; }
        }
        let later = |e: Errno| if e == Errno(12) { EAGAIN } else { e };
        let build = |data: &[u8]| {
            crate::message(WRITE, ino.0, &claim.cr, &[&write_in(claim.fh, off, data.len(), WRITE_CACHE), data]).map_err(eno)
        };
        // No memory for all of it: one page, if need be from its frame.
        let (msg, len) = match if n == 0 { Err(Errno(12)) } else { build(&data) } {
            Ok(m) => (m, data.len()),
            Err(Errno(12)) => { let len = live(&pages[0]); if len == 0 { return Ok((1, true)); } n = 1; (build(bytes(&pages[0], len)).map_err(later)?, len) }
            Err(e) => return Err(e),
        };
        drop(data);
        let how = Wait { nosig: wait, nowait: !wait, ..Wait::default() };
        // (the node may be forgotten already, the handle holds it)
        let pin = self.pin(ino.0).ok();
        let u = {
            // Entered before the answer can come: `late_done` waits for this lock.
            let mut l = self.pc.late.lock();
            let u = self.tr.push(msg, [pin.as_ref().map_or(0, |p| p.id), 0], &how).map_err(|e| later(wb_errno(e)))?;
            l.insert(u, Late { ino: ino.0, fh: claim.fh.0, off, end: off + len as u64, kind: LateKind::Back, turn: claim.turn });
            u
        };
        drop(claim);
        if !wait { core::mem::forget(pin); return Ok((n, false)); }
        let r = self.tr.wait(u, &how);
        if matches!(&r, Err(f) if f.left) { core::mem::forget(pin); return Ok((n, false)); }
        self.late_take(u);
        match r {
            Ok(r) if r.len() >= 8 && u32_at(&r, 0) as usize == len => Ok((n, true)),
            Ok(_) => Err(EIO),
            // Taken back before the daemon read it. (An answer -4 is an error: the caller is not ending then.)
            Err(f) if f.err == -4 && kenv::fatal() => Err(EAGAIN),
            Err(f) => Err(wb_errno(f.err)),
        }
    }
    fn late_take(&self, unique: u64) -> Option<Late> {
        let mut l = self.pc.late.lock();
        let r = l.remove(&unique);
        self.pc.nlate.store(l.len(), Relaxed);
        r
    }
    /// The answer of a request nobody waits for: a failed WRITE is an error for fsync and close.
    pub(super) fn late_done(&self, unique: u64, res: Result<u32, i32>) {
        let Some(l) = self.late_take(unique) else { return };
        if l.kind == LateKind::Through {
            // The cache never had these bytes.
            if let Some(key) = self.pc_sb().and_then(|sb| fscore::fast::key_of(sb, l.ino)) {
                KSTORE.invalidate_clean_range(key, l.off / PG as u64, l.end / PG as u64);
            }
            return;
        }
        let e = match res {
            Ok(n) if n as u64 == l.end - l.off => return,
            Ok(_) => EIO,
            Err(e) => wb_errno(e),
        };
        self.pc.maps.get(Ino(l.ino)).err.set(e);
        self.pc.maps.sb.set(e);
    }
    fn late_any(&self, f: impl Fn(&Late) -> bool) -> bool { self.pc.nlate.load(Relaxed) != 0 && self.pc.late.lock().values().any(f) }
    fn late_busy(&self, ino: Ino, off: u64, end: u64) -> bool { self.late_any(|x| x.kind != LateKind::Stop && x.ino == ino.0 && x.off < end && off < x.end) }
    /// Is a write-back of `ino` without its answer?
    fn back_busy(&self, ino: Ino) -> bool { self.late_any(|x| x.kind == LateKind::Back && x.ino == ino.0) }
    /// Wait until no write-back touches `off..end`; EINTR when `stop` says so.
    pub(super) fn late_wait(&self, ino: Ino, off: u64, end: u64, stop: &dyn Fn() -> bool) -> R<()> {
        self.late_wait_for(|x| x.kind == LateKind::Back && x.ino == ino.0 && x.off < end && off < x.end, stop)
    }
    /// The end of a wait for written pages: the process is ending. Inside `exit()` with `sched.killunwind=1` there is time for the
    /// answers, as in `wait_g`: the FLUSH that follows must not overtake them.
    fn ending(&self) -> impl Fn() -> bool + '_ {
        let start = kenv::monotonic_ns();
        move || kenv::fatal() && (kenv::in_exit().is_none() || self.tr.exit_waited(start))
    }
    fn late_wait_for(&self, busy: impl Fn(&Late) -> bool, stop: &dyn Fn() -> bool) -> R<()> {
        while self.late_any(&busy) {
            if stop() { return Err(Errno(4)); }
            kenv::poll_prepare_until(kenv::monotonic_ns() + 2_000_000);
            kenv::poll_commit();
        }
        Ok(())
    }
    /// Do written pages still need the handle `fh` of `ino`? Its own WRITEs do, and dirty pages when it is the last writable one.
    fn handle_needed(&self, ino: Ino, fh: Fh) -> bool {
        if self.tr.dead() { return false; }
        if self.late_through(ino, fh) { return true; }
        let Some(key) = self.pc_sb().and_then(|sb| fscore::fast::key_of(sb, ino.0)) else { return false };
        if KSTORE.dirty_in(key, key) == 0 { return false; }
        let writers: usize = self.st.lock().handles.range((ino.0, 0)..=(ino.0, u64::MAX)).map(|(_, v)| v.iter().filter(|h| h.wr && !h.dir).count()).sum();
        writers <= 1 + self.pc.closing.lock().iter().filter(|c| c.0 == ino && c.1 != fh).count()
    }
    /// Is a WRITE through `fh` on its way or about to be?
    pub(super) fn late_through(&self, ino: Ino, fh: Fh) -> bool { self.late_any(|x| x.kind != LateKind::Stop && x.ino == ino.0 && x.fh == fh.0) }
    /// [`release_now`](Self::release_now) found one: the handle goes when it is answered.
    pub(super) fn close_after(&self, ino: Ino, fh: Fh) {
        self.pc.closing.lock().push((ino, fh));
        self.finish_closing();
    }
    pub(super) fn is_closing(&self, ino: Ino) -> bool { self.pc.closing.lock().iter().any(|c| c.0 == ino) }
    /// Keep the closed handle `fh` for the pages that need it: [`finish_closing`](Self::finish_closing) closes it. False: none do.
    pub(super) fn close_later(&self, ino: Ino, fh: Fh) -> bool {
        if !self.handle_needed(ino, fh) { return false; }
        self.pc.closing.lock().push((ino, fh));
        // The last answer may have come before the push.
        self.finish_closing();
        true
    }
    /// Close the handles in `closing` that no page needs any more. Never waits (it also runs in the daemon's own write).
    pub(super) fn finish_closing(&self) {
        let _stay = kenv::MustFinish::new();
        loop {
            let c = self.pc.closing.lock().clone();
            let Some(&(ino, fh)) = c.iter().find(|c| !self.handle_needed(c.0, c.1)) else { return };
            {
                let mut g = self.pc.closing.lock();
                let Some(i) = g.iter().position(|c| *c == (ino, fh)) else { continue };
                g.swap_remove(i);
            }
            if !self.tr.dead() { self.push_times(ino, false); }
            self.release_now(ino, fh);
        }
    }
    /// The daemon has every page of `ino`: tell it the kernel's mtime/ctime and drop the overlay.
    fn push_times(&self, ino: Ino, wait: bool) {
        let _stay = kenv::MustFinish::new();
        let Some(key) = self.pc_sb().and_then(|sb| fscore::fast::key_of(sb, ino.0)) else { return };
        if KSTORE.dirty_in(key, key) != 0 || self.back_busy(ino) { return; }
        let Some(l) = self.pc.local.lock().remove(&ino.0) else { return };
        if let Some((_, cr)) = self.writer_of(ino) {
            let mut b = [0u8; 88];
            p32(&mut b, 0, SETATTR_MTIME_CTIME);
            let (s, n) = (l.mtime_ns.div_euclid(1_000_000_000) as u64, l.mtime_ns.rem_euclid(1_000_000_000) as u32);
            p64(&mut b, 40, s); p32(&mut b, 60, n); p64(&mut b, 48, s); p32(&mut b, 64, n);
            // As a last close: it reaches the daemon also when the caller is being killed.
            if wait { let _ = self.request(SETATTR, ino.0, None, &cr, &[&b], &Wait { keep: true, ..Wait::default() }); }
            else { let _ = self.send(SETATTR, ino.0, &cr, &[&b]); }
        }
        self.sv.drop_inode(ino.0);
    }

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
        self.with_fm_w(ino, fh, cr, policy, true, f)
    }
    fn with_fm_w<T>(&self, ino: Ino, fh: Fh, cr: Cr, policy: WritePolicy, wait: bool, f: impl FnOnce(&Fm, u64) -> T) -> Option<T> {
        let sb = self.pc_sb()?;
        let key = fscore::fast::key_of(sb, ino.0)?;
        let aops = FuseAs { fs: self, fh, cr, wait, gave_up: AtomicBool::new(false), through: Mutex::new(None) };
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
    pub(super) fn flush_inode(&self, ino: Ino, fh: Option<Fh>) -> R<()> { self.flush_inode_all(ino, fh, true).0 }
    /// [`flush_inode`](Self::flush_inode) before a request that must come after the pages: EINTR when the caller is ending
    /// and the daemon does not have them all. Pages that were deferred are tried until it has them: written later they would
    /// overtake the request, and bring back what a truncate cut off.
    pub(super) fn flush_first(&self, ino: Ino) -> R<()> { self.flush_first_ex(ino, false) }
    /// `kill` as in [`flush_inode_ex`](Self::flush_inode_ex).
    fn flush_first_ex(&self, ino: Ino, kill: bool) -> R<()> {
        while !self.flush_inode_ex(ino, None, true, kill).1 {
            if kenv::fatal() { return Err(Errno(4)); }
            kenv::store().wait();
        }
        Ok(())
    }
    /// [`flush_inode`](Self::flush_inode), and whether the daemon has every page that was dirty at the call (false: the caller
    /// is ending). Pages a writer dirtied since do not count. Not `wait`: send what there is room for; true: nothing is
    /// left, no answer either.
    pub(super) fn flush_inode_all(&self, ino: Ino, fh: Option<Fh>, wait: bool) -> (R<()>, bool) { self.flush_inode_ex(ino, fh, wait, false) }
    /// `kill`: the end of the process also ends it between two requests, not only when an answer stays away.
    fn flush_inode_ex(&self, ino: Ino, fh: Option<Fh>, wait: bool, kill: bool) -> (R<()>, bool) {
        let Some(key) = self.pc_sb().and_then(|sb| fscore::fast::key_of(sb, ino.0)) else { return (Ok(()), true) };
        let mut all = true;
        let overlay = self.pc.local.lock().contains_key(&ino.0);
        let idle = KSTORE.dirty_in(key, key) == 0 && !overlay && !self.back_busy(ino);
        if !wait {
            if idle { return (Ok(()), true); }
            let sent = if self.pc.nlate.load(Relaxed) == 0 { 0 } else { self.pc.late.lock().values().filter(|x| x.kind == LateKind::Back).count() };
            let room = MAX_BACKGROUND.saturating_sub(sent) * filemap::WB_BATCH;
            if room != 0 {
                self.with_fm_w(ino, Fh(0), Cr { uid: 0, gid: 0, pid: 0 }, WritePolicy::Back, false, |fm, k| { filemap::writeback_pass(fm, k, k, room, true); });
            }
            let done = KSTORE.dirty_in(key, key) == 0 && !self.back_busy(ino);
            if done { self.push_times(ino, false); }
            return (Ok(()), done);
        }
        // A failed write-back (an earlier msync(MS_ASYNC) or flusher round) leaves clean pages and a recorded error:
        // the handle still has to see it, so an idle inode only skips the write-back.
        if !idle { self.with_fm(ino, Fh(0), Cr { uid: 0, gid: 0, pid: 0 }, WritePolicy::Back, |fm, k| { let p = filemap::writeback_all_pass(fm, k, k, kill, true); all = p.deferred == 0 && !p.killed; });
            // Those that others sent, before the errors are looked at.
            if self.late_wait_for(|x| x.kind == LateKind::Back && x.ino == ino.0, &self.ending()).is_err() { all = false; }
        }
        let mut res = Ok(());
        if let Some(fh) = fh {
            if let Some(m) = self.pc.maps.peek(ino) {
                let mut s = self.st.lock();
                if let Some(h) = s.handles.get_mut(&(ino.0, fh.0)).and_then(|v| v.first_mut()) { res = m.err.check(&mut h.since); }
            }
        }
        self.push_times(ino, true);
        self.finish_closing();
        (res, all)
    }
    /// [`flush_inode`](Self::flush_inode) for fsync: pages that could not be written after a few rounds are EIO, never Ok. False: a
    /// write has failed since the handle last looked; the caller's `late_error` tells which open file hears of it.
    pub(super) fn fsync_pages(&self, ino: Ino, fh: Fh) -> R<bool> {
        let (r, all) = self.flush_inode_all(ino, Some(fh), true);
        if all { Ok(r.is_ok()) } else { Err(EIO) }
    }
    /// Every file ([`SuperOps::sync_fs`]). `kill`: EINTR as soon as the process is ending, however well the daemon answers:
    /// others wait for the end of a sync(2). Not at the unmount: what is not written then is lost.
    pub(super) fn flush_all(&self, wait: bool, kill: bool) -> R<()> {
        let keys: Vec<u64> = self.pc.keys.lock().iter().copied().collect();
        let mut since = self.pc.maps.sb.sample();
        let mut left = false;
        for k in keys {
            let ino = Ino(k & filemap::INO_MASK);
            if kill && kenv::fatal() { return Err(Errno(4)); }
            // An umount drops what is still dirty after this.
            if wait { self.flush_first_ex(ino, kill)?; } else { left |= !self.flush_inode_all(ino, None, false).1; }
        }
        self.finish_closing();
        if wait { return self.pc.maps.sb.check(&mut since); }
        if left || !self.pc.closing.lock().is_empty() { Err(EAGAIN) } else { Ok(()) }
    }
    /// drop_caches: start to write everything back, then drop the clean pages: what a writer dirtied meanwhile stays, also in a
    /// file that was opened just now. A file that is open (or mapped: a mapping holds a handle) also keeps its size and
    /// its error sequence.
    pub(super) fn pc_drop_caches(&self) {
        if !self.tr.dead() { let _ = self.flush_all(false, false); }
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
        // Nor may the cached attributes: a reader that settles the cache's size after the truncate reads them (`cur_size`).
        self.sv.drop_inode(ino.0);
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
        let size = match self.cur_size(ino) {
            Ok(s) => s,
            // A signal that a page fault cannot return for: ask again without telling the daemon of it.
            Err(Errno(4)) if fault && !kenv::fatal() => match self.getattr_quiet(ino) { Ok(a) => a.size, Err(e) => return Some(Err(e)) },
            Err(e) => return Some(Err(e)),
        };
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
            // The mount's share of dirty pages: send this file's, then the others', and wait for room.
            let max = filemap::remote_dirty_max(kenv::store());
            let n = (len / PG + 2).min(max / 2);
            let range = self.with_fm(ino, fh, Self::cr(cx), policy, |fm, _| fm.key_range()).flatten();
            let over = || range.map_or(false, |(lo, hi)| KSTORE.dirty_in(lo, hi) + n > max);
            while over() && !self.tr.dead() {
                if kenv::fatal() { return Some(Err(Errno(4))); }
                let _ = self.flush_inode_all(ino, None, false);
                if over() { let _ = self.flush_all(false, false); }
                if over() { kenv::store().wait(); }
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
            // The cache's size followed in `filemap::write`, which also knows whether a truncate came between.
            self.pc.selfw.lock().insert(ino.0);
        }
        Some(Ok(n as usize))
    }

    pub(super) fn gate(&self, ino: Ino) -> R<AppendGate<'_>> {
        let mut stay = Some(kenv::MustFinish::new());
        loop {
            if self.pc.busy.lock().insert(ino.0) { return Ok(AppendGate { fs: self, ino: ino.0, _stay: stay.take().unwrap() }); }
            if self.tr.dead() { return Err(ENOTCONN); }
            if kenv::fatal() { return Err(Errno(4)); }
            kenv::poll_prepare_until(kenv::monotonic_ns() + 1_000_000);
            if !self.pc.busy.lock().contains(&ino.0) { kenv::poll_cancel(); continue; }
            kenv::poll_commit();
        }
    }
    /// `O_APPEND`: EOF is read and the data written under a per-inode gate (a sleeping gate, never a
    /// spin lock across a daemon call), so two appenders can never take the same offset.
    pub(super) fn append(&self, ino: Ino, fh: Fh, src: *const u8, len: usize, cx: &Cx) -> R<(usize, u64)> {
        self.known(ino)?;
        let _g = self.gate(ino)?;
        let local = self.pc.local.lock().get(&ino.0).map(|l| l.size);
        let size = match local { Some(s) => s, None => self.getattr_ttl(ino)?.0.size };
        let n = self.write_at(ino, fh, size, src, len, cx, size, false)?;
        Ok((n, size))
    }

    /// FUSE_LSEEK for SEEK_DATA / SEEK_HOLE; a daemon without it gets the generic answer.
    pub(super) fn lseek_dh(&self, ino: Ino, fh: Fh, off: u64, whence: u32, size: u64, cx: &Cx) -> R<u64> {
        self.known(ino)?;
        if off >= size { return Err(ENXIO); }
        if !self.pc.no_lseek.load(Relaxed) {
            self.flush_first(ino)?;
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
                KSTORE.critical(true); // readers wait for the page: a kill must not take this thread before it is there
                if let Some((token, n)) = KSTORE.begin_fill(key, pg, 1) {
                    let (base, got) = KSTORE.alloc_run(1);
                    if got == 0 { KSTORE.abort_fill(key, token, pg, n); KSTORE.critical(false); break; }
                    let o = (pg * PG as u64 - off) as usize;
                    // SAFETY: `base` is a frame we own until `end_fill` publishes it.
                    unsafe { core::ptr::copy_nonoverlapping(data.as_ptr().add(o), KSTORE.page_ptr(base), PG); }
                    KSTORE.flush(KSTORE.page_ptr(base), PG);
                    KSTORE.end_fill(key, token, pg, &[base], PG);
                    if n > 1 { KSTORE.abort_fill(key, token, pg + 1, n - 1); }
                }
                KSTORE.critical(false);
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
