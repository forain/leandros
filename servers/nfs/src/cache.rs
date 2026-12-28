//! File data on `fscore::filemap`: cached reads, write-back, and the write-back's requests.
//!
//! Dirty pages reach the server at close, fsync, msync, sync and every few seconds. `writepages` returns only when the server has them
//! on stable storage, so there is no third state between dirty and clean.
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, Ordering::Relaxed};
use fscore::filemap::{self, Fm, PG};
use fscore::*;
use nfs4::{Error, Open};

use crate::fs::{Local, NfsFs};
use crate::kenv;

/// Held while the size of one file must not change under a writer (extending writes, truncate, O_APPEND). It sleeps, so a request may
/// run under it. No task holds two. The lock gate is another kind: it orders what is done with the record locks of a file, and while it
/// is held no task takes the first kind.
pub(crate) struct Gate<'a> { fs: &'a NfsFs, key: u64 }
impl Drop for Gate<'_> {
    fn drop(&mut self) { self.fs.gates.lock().remove(&self.key); nfs4::env::signal(&*self.fs.env, &self.fs.gate_ev); }
}

/// The page cache's way to the server for one call; reads go through `open`.
struct NfsAs<'a> { fs: &'a NfsFs, open: Option<Arc<Open>>, late: AtomicBool }

impl AddressSpaceOps for NfsAs<'_> {
    fn read_run(&self, ino: Ino, off: u64, buf: &mut [u8]) -> R<usize> {
        let o = self.open.as_ref().ok_or(EBADF)?;
        let mut done = 0;
        let mut max = buf.len();
        while done < buf.len() {
            let end = buf.len().min(done.saturating_add(max));
            match self.fs.c.read(o, off + done as u64, &mut buf[done..end]) {
                Ok((n, eof)) => { done += n; if eof || n == 0 { break; } }
                Err(Error::NOMEM) if max > PG => max = (max / 2).max(PG),
                Err(e) => return if done > 0 { Ok(done) } else { Err(self.fs.failed(ino, e)) },
            }
        }
        Ok(done)
    }
    fn error_is_of_a_page(&self) -> bool { !self.late.load(Relaxed) }
    fn writepages(&self, ino: Ino, pages: &[DirtyPage]) -> R<()> {
        // Another machine may have the lock by now that these were written under.
        if self.fs.locks_lost(ino) { return Err(EIO); }
        let o = self.fs.writer_of(ino).ok_or(EIO)?;
        let (key, st) = (self.fs.key(ino.0).ok_or(EIO)?, kenv::store());
        for part in pages.chunks(filemap::WB_BATCH) {
            // One WRITE of the file at a time. The pages were dirty when the caller took them; since then somebody else may have
            // written them, and newer data after that, so they are looked at again when no other WRITE can overtake this one.
            let _g = self.fs.gate_at(ino.0 | WRITE_GATE).map_err(|e| if e == Errno(4) { EAGAIN } else { e })?;
            let size = st.file_size(key).unwrap_or(0);
            let mut v: [(u64, &[u8]); filemap::WB_BATCH] = [(0, &[]); filemap::WB_BATCH];
            let mut n = 0;
            for p in part {
                let off = p.pgoff * PG as u64;
                if off >= size || !st.still_dirty(key, p.pgoff, st.phys_of(p.frame_va)) { continue; }
                // SAFETY: `frame_va` is a page frame the write-back holds pinned during this call.
                v[n] = (off, unsafe { core::slice::from_raw_parts(p.frame_va as *const u8, (size - off).min(PG as u64) as usize) });
                n += 1;
            }
            if n == 0 { continue; }
            let t = self.fs.env.now_ns();
            match self.fs.c.write_stable(&o, &v[..n]) {
                Ok(Some(a)) => { let _ = self.fs.refresh(ino.0, &a, t, true); }
                Ok(None) => self.fs.expire(ino, true),
                // A signal or a shortage never loses data: the pages stay dirty and are written later.
                Err(Error::Os(4 | 12)) => return Err(EAGAIN),
                Err(e) => { self.late.store(e == Error::Os(110), Relaxed); self.fs.expire(ino, true); return Err(self.fs.failed(ino, e)); }
            }
        }
        Ok(())
    }
}

/// The gate of the WRITEs of a file's pages.
const WRITE_GATE: u64 = 1 << 62;

impl NfsFs {
    fn key(&self, ino: u64) -> Option<u64> { fast::key_of(self.sv.sb_id()?, ino) }

    fn with_fm<T>(&self, ino: Ino, open: Option<Arc<Open>>, policy: WritePolicy, f: impl FnOnce(&Fm, u64) -> T) -> Option<T> {
        let sb = self.sv.sb_id()?;
        let key = fast::key_of(sb, ino.0)?;
        let aops = NfsAs { fs: self, open, late: AtomicBool::new(false) };
        Some(f(&Fm { store: kenv::store(), aops: &aops, maps: &self.maps, sb, policy }, key))
    }

    /// An open that may write `ino`: of a current writer, or the one kept for the rest.
    fn writer_of(&self, ino: Ino) -> Option<Arc<Open>> {
        self.node(ino.0, |n| n.handles.values().find(|h| h.wr).and_then(|h| h.open.clone()).or_else(|| n.keep.clone())).ok().flatten()
    }
    pub(crate) fn open_of(&self, ino: Ino, fh: Fh, wr: bool) -> R<Arc<Open>> {
        self.node(ino.0, |n| n.handles.get(&fh.0).filter(|h| h.wr || !wr).and_then(|h| h.open.clone()))?.ok_or(EBADF)
    }

    pub(crate) fn gate_of(&self, ino: Ino) -> R<Gate<'_>> { self.gate_at(ino.0) }
    /// Inode numbers have 40 bits (`fs::PRIV_BASE`).
    /// (and [`WRITE_GATE`])
    pub(crate) fn lock_gate_of(&self, ino: Ino) -> R<Gate<'_>> { self.gate_at(ino.0 | 1 << 63) }
    fn gate_at(&self, key: u64) -> R<Gate<'_>> {
        let start = self.env.now_ns();
        loop {
            let seen = self.gate_ev.seq();
            if self.gates.lock().insert(key) { return Ok(Gate { fs: self, key }); }
            // The end of the mount itself writes the last pages, while the flush thread may be at the same file: what waits for a WRITE
            // goes on waiting, as long as a request may take by then. An error here would give the pages up.
            if self.is_down() && (key & WRITE_GATE == 0 || self.c.is_over()) { return Err(EIO); }
            if self.env.killed() || self.c.must_leave(start, true) { return Err(Errno(4)); }
            self.env.wait(&self.gate_ev, seen, self.env.now_ns() + 1_000_000_000);
        }
    }

    /// The server lacks something about `ino`.
    pub(crate) fn dirty(&self, ino: Ino) -> bool {
        self.key(ino.0).is_some_and(|k| kenv::store().dirty_in(k, k) != 0) || self.node(ino.0, |n| n.local.is_some()) == Ok(true)
    }

    /// Write the dirty pages of `ino` back. With `fh`, also report the errors of earlier write-back that this handle has not seen.
    pub(crate) fn flush_inode(&self, ino: Ino, fh: Option<Fh>) -> R<()> { self.write_out(ino, fh).0 }
    /// [`NfsFs::flush_inode`], and the error of pages that could not be written: they are gone, and only this and the handles
    /// that ask later know of it.
    fn write_out(&self, ino: Ino, fh: Option<Fh>) -> (R<()>, Option<Errno>) {
        let mut p = filemap::Pass::default();
        let dirty = self.dirty(ino);
        if dirty { self.with_fm(ino, None, WritePolicy::Back, |fm, k| p = filemap::writeback_all_pass(fm, k, k, false, true)); }
        let mut res = Ok(());
        if let (Some(fh), Some(m)) = (fh, self.maps.peek(ino)) {
            let _ = self.node(ino.0, |n| if let Some(h) = n.handles.get_mut(&fh.0) { res = m.err.check(&mut h.since); });
        }
        if self.key(ino.0).map_or(true, |k| kenv::store().dirty_in(k, k) == 0) {
            let keep = self.node(ino.0, |n| { n.local = None; n.keep.take().map(|o| { let locks = n.locks.as_ref().is_some_and(|l| l.carries(&o)); (o, locks) }) }).ok().flatten();
            // (One that carries locks is closed after the last of them.)
            if let Some((o, locks)) = keep { if !locks { self.c.close_soon(&o); } self.reap(ino); }
        }
        if dirty { self.sv.drop_inode(ino.0); }
        (res.and(if p.deferred == 0 { Ok(()) } else { Err(EIO) }), p.err)
    }
    fn inos(&self, f: impl Fn(&crate::fs::Node) -> bool) -> Vec<u64> { self.st.lock().nodes.iter().filter(|(_, n)| f(n)).map(|(i, _)| *i).collect() }
    /// Everything, also after an error; the first one is the answer.
    pub(crate) fn flush_all(&self) -> R<()> {
        let mut res = Ok(());
        for i in self.inos(|n| n.cached || n.local.is_some()) {
            // Deferred pages again, a bounded number of times.
            let (mut r, mut lost) = (Ok(()), None);
            for _ in 0..4 {
                if self.env.killed() { return Err(Errno(4)); }
                if !self.dirty(Ino(i)) { r = Ok(()); break; }
                let (now, e) = self.write_out(Ino(i), None);
                (r, lost) = (now, lost.or(e));
                if r.is_ok() { break; }
            }
            res = res.and(lost.map_or(r, Err));
        }
        res
    }
    /// What files closed by their last writer still have to write.
    pub(crate) fn flush_kept(&self) { for i in self.inos(|n| n.keep.is_some()) { let _ = self.flush_inode(Ino(i), None); } }

    pub(crate) fn drop_clean_pages(&self, ino: Ino) { if let Some(k) = self.key(ino.0) { kenv::store().invalidate_clean_range(k, 0, u64::MAX / PG as u64); } }
    pub(crate) fn forget_pages(&self, ino: u64) {
        if let Some(k) = self.key(ino) { kenv::store().drop_file(k); }
        self.maps.forget(Ino(ino));
        let _ = self.node(ino, |n| { n.cached = false; n.local = None; });
    }
    pub(crate) fn drop_all_pages(&self) {
        let _ = self.flush_all();
        for i in self.inos(|n| n.cached) {
            let used = self.node(i, |n| !n.handles.is_empty()).unwrap_or(false);
            if used || self.dirty(Ino(i)) { self.drop_clean_pages(Ino(i)); } else { self.forget_pages(i); }
        }
    }
    pub(crate) fn truncated(&self, ino: Ino, size: u64) {
        let _ = self.node(ino.0, |n| if let Some(l) = &mut n.local { l.size = size; });
        self.with_fm(ino, None, WritePolicy::Through, |fm, _| filemap::truncate(fm, ino, size));
    }

    pub(crate) fn read_at(&self, ino: Ino, fh: Fh, off: u64, dst: *mut u8, len: usize) -> R<usize> {
        if self.locks_lost(ino) { return Err(EIO); }
        let o = self.open_of(ino, fh, false)?;
        let len = len.min(1 << 20);
        let size = self.attr(ino)?.0.size;
        if off >= size || len == 0 { return Ok(0); }
        let r = self.with_fm(ino, Some(o.clone()), WritePolicy::Through, |fm, _| {
            let _ = self.node(ino.0, |n| n.cached = true);
            filemap::read(fm, ino, size, off, dst, len)
        });
        match r {
            Some(r) if r < 0 => Err(Errno(-r as i32)),
            Some(r) => Ok(r as usize),
            None => self.read_plain(ino, &o, off, dst, len),
        }
    }
    /// Without the page cache (no key for the file).
    fn read_plain(&self, ino: Ino, o: &Open, off: u64, dst: *mut u8, len: usize) -> R<usize> {
        let mut b = buffer(len.min(self.c.limits().rsize as usize))?;
        let mut done = 0;
        while done < len {
            let n = b.len().min(len - done);
            let (n, eof) = match self.c.read(o, off + done as u64, &mut b[..n]) { Ok(x) => x, Err(e) => return if done > 0 { Ok(done) } else { Err(self.failed(ino, e)) } };
            // SAFETY: `dst` is the caller's buffer of `len` bytes, user or kernel memory; `copy_raw` handles faults.
            if n > 0 && unsafe { kenv::copy_raw(dst.add(done), b.as_ptr(), n) } != 0 { return if done > 0 { Ok(done) } else { Err(EFAULT) }; }
            done += n;
            if eof || n == 0 { break; }
        }
        Ok(done)
    }

    /// Write at `off`; the caller holds the gate.
    pub(crate) fn write_at(&self, ino: Ino, fh: Fh, off: u64, src: *const u8, len: usize, cx: &Cx) -> R<usize> {
        let (o, direct) = self.node(ino.0, |n| n.handles.get(&fh.0).filter(|h| h.wr).and_then(|h| h.open.clone().map(|o| (o, h.direct))))?.ok_or(EBADF)?;
        if len == 0 { return Ok(0); }
        if self.locks_lost(ino) { return Err(EIO); }
        if off.checked_add(len as u64).map_or(true, |e| e > i64::MAX as u64) { return Err(EFBIG); }
        if direct { return self.write_plain(ino, &o, off, src, len); }
        let size = self.attr(ino)?.0.size;
        // Nobody else writes this file back while it is being written: a single big one would fill the cache with dirty pages.
        let st = kenv::store();
        if self.key(ino.0).is_some_and(|k| st.dirty_in(k, k) + len / PG + 2 > st.dirty_limit()) { let _ = self.flush_inode(ino, None); }
        let r = self.with_fm(ino, Some(o.clone()), WritePolicy::Back, |fm, key| {
            let _ = self.node(ino.0, |n| n.cached = true);
            // The write-back cuts pages at the size the store knows, so that has to follow the server's.
            if st.file_size(key) != Some(size) && st.dirty_in(key, key) == 0 { st.set_size(key, size); }
            filemap::write(fm, ino, cx, size, off, src, len)
        });
        let n = match r { None => return self.write_plain(ino, &o, off, src, len), Some(r) if r < 0 => return Err(Errno(-r as i32)), Some(r) => r as u64 };
        if n > 0 {
            let l = Local { size: size.max(off + n), mtime_ns: kenv::realtime_ns() as i64 };
            self.node(ino.0, |x| x.local = Some(Local { size: l.size.max(x.local.map_or(0, |o| o.size)), ..l }))?;
        }
        if self.o.sync { self.flush_inode(ino, Some(fh))?; }
        Ok(n as usize)
    }
    /// Straight to the server.
    fn write_plain(&self, ino: Ino, o: &Open, off: u64, src: *const u8, len: usize) -> R<usize> {
        self.flush_inode(ino, None)?;
        let mut b = buffer(len.min(self.c.limits().wsize as usize))?;
        let (mut done, mut res) = (0, Ok(()));
        while done < len {
            let n = b.len().min(len - done);
            // SAFETY: `src` is the caller's buffer of `len` bytes, user or kernel memory; `copy_raw` handles faults.
            if unsafe { kenv::copy_raw(b.as_mut_ptr(), src.add(done), n) } != 0 { res = Err(EFAULT); break; }
            let t = self.env.now_ns();
            match self.c.write_stable(o, &[(off + done as u64, &b[..n])]) {
                Ok(Some(a)) => { let _ = self.refresh(ino.0, &a, t, true); }
                Ok(None) => self.expire(ino, true),
                Err(e) => { self.expire(ino, true); res = Err(self.failed(ino, e)); break; }
            }
            done += n;
        }
        if done > 0 { self.drop_clean_pages(ino); return Ok(done); }
        res.map(|()| 0)
    }
}

/// A zeroed buffer of `n` bytes, or less if memory is short.
fn buffer(mut n: usize) -> R<Vec<u8>> {
    let mut v = Vec::new();
    n = n.max(1);
    while v.try_reserve_exact(n).is_err() { if n <= PG { return Err(ENOMEM); } n = (n / 2).max(PG); }
    v.resize(n, 0);
    Ok(v)
}
