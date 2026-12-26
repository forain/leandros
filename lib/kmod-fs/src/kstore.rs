//! Module side of the kernel page cache: `ModKStore` is a `fscore::filemap::PageStore` over the
//! `KStoreOps` table `kapi_kstore_ops` hands out. A module (FUSE, overlay, f2fs) uses it exactly like
//! the in-kernel `fscore::kstore::KSTORE`.
use alloc::vec::Vec;
use fscore::filemap::{PageStore, Run, WbPage, WbScan};

use crate::abi::{KStoreOps, KWbPage};

#[derive(Clone, Copy)]
pub struct ModKStore { ops: &'static KStoreOps }

fn to_k(w: &WbPage) -> KWbPage { KWbPage { key: w.key, pgoff: w.pgoff, phys: w.phys, seq: w.seq as u32, mapped: w.mapped as u32 } }
fn from_k(k: &KWbPage) -> WbPage { WbPage { key: k.key, pgoff: k.pgoff, phys: k.phys, seq: k.seq as u16, mapped: k.mapped != 0 } }

impl ModKStore {
    pub const fn new(ops: &'static KStoreOps) -> Self { ModKStore { ops } }
    /// The kernel's table has `shrink_seq`, `set_size_if` and `note_grown_if`.
    fn has_shrink(&self) -> bool { self.ops.size as usize >= core::mem::offset_of!(KStoreOps, note_grown_if) + 8 }
    fn has_dirty_run(&self) -> bool { self.ops.size as usize >= core::mem::offset_of!(KStoreOps, dirty_run) + 8 }
    /// The kernel's table has `wb_epoch` and `take_dirty_from`.
    fn has_scan(&self) -> bool { self.ops.size as usize >= core::mem::offset_of!(KStoreOps, take_dirty_from) + 8 }
    /// The kernel's table has `copy_raw_nofault`.
    fn has_nofault(&self) -> bool { self.ops.size as usize >= core::mem::offset_of!(KStoreOps, copy_raw_nofault) + 8 }
    /// The file is mapped somewhere (true when the kernel cannot say).
    pub fn is_mapped(&self, key: u64) -> bool {
        (self.ops.size as usize) < core::mem::offset_of!(KStoreOps, users) + 8 || (self.ops.users)(key) != 0
    }
    /// The kernel's table (module side only: needs the `kapi_kstore_ops` symbol).
    /// The kernel has the calls below (`wt_update` .. `housekeep`).
    pub fn has_own_path(&self) -> bool { self.ops.size as usize >= core::mem::offset_of!(KStoreOps, housekeep) + 8 }
    /// Put a write that is being applied into the cached pages it overlaps; `copy(at, dst, n)` as `mm::pagecache::wt_update`.
    pub fn wt_update<F: FnMut(usize, *mut u8, usize)>(&self, key: u64, pos: u64, len: usize, mut copy: F) {
        extern "C" fn tramp<F: FnMut(usize, *mut u8, usize)>(ctx: usize, at: usize, dst: *mut u8, n: usize) {
            // SAFETY: `ctx` is the closure below, which outlives the call; the kernel calls it from one thread.
            unsafe { (*(ctx as *mut F))(at, dst, n) }
        }
        (self.ops.wt_update)(key, pos, len, tramp::<F>, &mut copy as *mut F as usize)
    }
    pub fn note_ctime(&self, key: u64) { (self.ops.note_ctime)(key) }
    pub fn atime_checked(&self, key: u64, now: u64) { (self.ops.atime_checked)(key, now) }
    pub fn atime_due(&self, key: u64, now: u64, period: u64) -> bool { (self.ops.atime_due)(key, now, period) != 0 }
    pub fn set_orphan(&self, key: u64) { (self.ops.set_orphan)(key) }
    pub fn is_orphan(&self, key: u64) -> bool { (self.ops.is_orphan)(key) != 0 }
    pub fn orphans(&self, lo: u64, hi: u64, out: &mut [u64]) -> usize { (self.ops.orphans)(lo, hi, out.as_mut_ptr(), out.len()) }
    pub fn frames_from(&self, key: u64, from: &mut u64, out: &mut [usize]) -> usize { (self.ops.frames_from)(key, from, out.as_mut_ptr(), out.len()) }
    pub fn buffer_account(&self, delta: isize) { (self.ops.buffer_account)(delta) }
    pub fn housekeep(&self) { (self.ops.housekeep)() }
    /// Drop the cached pages `first..=last` that nobody needs. How many stay; a kernel that cannot do it keeps them (1).
    pub fn drop_unused_range(&self, key: u64, first: u64, last: u64) -> usize {
        if (self.ops.size as usize) < core::mem::offset_of!(KStoreOps, drop_unused_range) + 8 { return 1; }
        (self.ops.drop_unused_range)(key, first, last)
    }
    pub fn from_kernel() -> Self { ModKStore { ops: unsafe { &*crate::abi::sys_fsk::kapi_kstore_ops() } } }
}

/// Let `f(buffer, entries)` fill kernel entries and convert them into `out`. No allocation that can fail the call: the
/// caller takes 0 for "nothing dirty". Fewer than asked is fine.
fn with_buf(out: &mut [WbPage], f: impl FnOnce(*mut KWbPage, usize) -> usize) -> usize {
    let mut small = [KWbPage::default(); 8];
    let mut heap: Vec<KWbPage> = Vec::new();
    let buf: &mut [KWbPage] = if out.len() > small.len() && heap.try_reserve_exact(out.len()).is_ok() {
        heap.resize(out.len(), KWbPage::default());
        &mut heap
    } else { let n = out.len().min(small.len()); &mut small[..n] };
    let n = f(buf.as_mut_ptr(), buf.len()).min(buf.len());
    for (o, k) in out.iter_mut().zip(&buf[..n]) { *o = from_k(k); }
    n
}

impl PageStore for ModKStore {
    fn read_cache_enabled(&self) -> bool { (self.ops.read_cache_enabled)() != 0 }
    fn file_size(&self, key: u64) -> Option<u64> {
        let mut o = 0u64;
        if (self.ops.file_size)(key, &mut o) != 0 { Some(o) } else { None }
    }
    fn set_size(&self, key: u64, size: u64) { (self.ops.set_size)(key, size) }
    fn pin_run(&self, key: u64, pg: u64, out: &mut [usize]) -> Run {
        match (self.ops.pin_run)(key, pg, out.as_mut_ptr(), out.len()) { n if n > 0 => Run::Hit(n as usize), 0 => Run::Miss, _ => Run::Busy }
    }
    fn unpin(&self, frames: &[usize]) { (self.ops.unpin)(frames.as_ptr(), frames.len()) }
    fn page_ptr(&self, phys: usize) -> *mut u8 { (self.ops.page_ptr)(phys) }
    fn ra_window(&self, key: u64, pg: u64, req: usize, max: usize) -> usize { (self.ops.ra_window)(key, pg, req, max) }
    fn ra_window_read(&self, key: u64, pg: u64, req: usize, max: usize) -> usize { (self.ops.ra_window_read)(key, pg, req, max) }
    fn make_room(&self, n: usize, over_cap_ok: bool) -> bool { (self.ops.make_room)(n, over_cap_ok as u32) != 0 }
    fn begin_fill(&self, key: u64, pg: u64, want: usize) -> Option<(u32, usize)> {
        let (mut t, mut n) = (0u32, 0usize);
        if (self.ops.begin_fill)(key, pg, want, &mut t, &mut n) != 0 { Some((t, n)) } else { None }
    }
    fn alloc_run(&self, n: usize) -> (usize, usize) {
        let mut base = 0usize;
        let got = (self.ops.alloc_run)(n, &mut base);
        if got == 0 { (0, 0) } else { (base, got) }
    }
    fn free_run(&self, base: usize, n: usize) { (self.ops.free_run)(base, n) }
    fn end_fill(&self, key: u64, token: u32, pg: u64, frames: &[usize], valid: usize) -> usize {
        (self.ops.end_fill)(key, token, pg, frames.as_ptr(), frames.len(), valid)
    }
    fn abort_fill(&self, key: u64, token: u32, pg: u64, n: usize) { (self.ops.abort_fill)(key, token, pg, n) }
    fn truncate(&self, key: u64, size: u64) { (self.ops.truncate)(key, size) }
    fn extend(&self, key: u64, from: u64, upto: u64) { (self.ops.extend)(key, from, upto) }
    fn note_size(&self, key: u64, size: u64) { (self.ops.note_size)(key, size) }
    fn shrink_seq(&self, key: u64) -> u32 { if self.has_shrink() { (self.ops.shrink_seq)(key) } else { 0 } }
    fn set_size_if(&self, key: u64, size: u64, seq: u32) -> bool {
        if !self.has_shrink() { self.set_size(key, size); return true; }
        (self.ops.set_size_if)(key, size, seq) != 0
    }
    fn note_grown_if(&self, key: u64, size: u64, seq: u32) -> bool {
        if self.has_shrink() { return (self.ops.note_grown_if)(key, size, seq) != 0; }
        if self.file_size(key).map_or(false, |s| s < size) { self.note_size(key, size); }
        true
    }
    fn update_cached(&self, key: u64, pos: u64, src: &[u8]) { (self.ops.update_cached)(key, pos, src.as_ptr(), src.len()) }
    fn dirty_filled(&self, key: u64, pg: u64, token: u32) -> Option<bool> {
        if self.has_dirty_run() { Some((self.ops.dirty_run)(key, pg, 1, token) == 1) } else { None }
    }
    fn dirty_run(&self, key: u64, pg: u64, n: usize, token: u32) -> usize {
        if self.has_dirty_run() { (self.ops.dirty_run)(key, pg, n, token) } else { 0 }
    }
    fn end_fill_dirty(&self, key: u64, token: u32, pg: u64, frames: &[usize], valid: usize) -> usize {
        if self.ops.size as usize >= core::mem::offset_of!(KStoreOps, end_fill_dirty) + 8 {
            return (self.ops.end_fill_dirty)(key, token, pg, frames.as_ptr(), frames.len(), valid);
        }
        self.end_fill(key, token, pg, frames, valid);
        self.dirty_run(key, pg, frames.len(), token)
    }
    fn mark_dirty(&self, key: u64, pg: u64, phys: usize) -> bool { (self.ops.mark_dirty)(key, pg, phys) != 0 }
    fn take_dirty(&self, lo: u64, hi: u64, mapped: bool, max: usize, out: &mut Vec<WbPage>) {
        let mut b = [WbPage::EMPTY; 8];
        let n = self.take_dirty_into(lo, hi, mapped, &mut b[..max.min(8)]);
        out.extend_from_slice(&b[..n]);
    }
    fn take_dirty_into(&self, lo: u64, hi: u64, mapped: bool, out: &mut [WbPage]) -> usize {
        with_buf(out, |b, n| (self.ops.take_dirty)(lo, hi, mapped as u32, n, b, n))
    }
    fn wb_epoch(&self) -> u64 { if self.has_scan() { (self.ops.wb_epoch)() } else { 0 } }
    fn take_dirty_from(&self, s: &WbScan, out: &mut [WbPage]) -> Option<usize> {
        if self.has_scan() {
            return Some(with_buf(out, |b, n| (self.ops.take_dirty_from)(s.key, s.pgoff, s.end, s.hi, s.mapped as u32, s.epoch, b, n)));
        }
        // An older kernel has no scan: the first dirty pages from this file on, without those outside the position.
        let n = self.take_dirty_into(s.key, s.hi, s.mapped, out);
        let mut kept = 0;
        for i in 0..n {
            let d = out[i];
            if d.key == s.key && (d.pgoff < s.pgoff || d.pgoff >= s.end) { self.writeback_done(&d, false); }
            else { out[kept] = d; kept += 1; }
        }
        // Nothing but pages outside it: there may be more behind them that this kernel cannot show us.
        if n > 0 && kept == 0 { None } else { Some(kept) }
    }
    fn still_dirty(&self, key: u64, pg: u64, phys: usize) -> bool { (self.ops.still_dirty)(key, pg, phys) != 0 }
    fn mkclean(&self, batch: &[WbPage]) {
        let mut v: Vec<KWbPage> = Vec::new();
        if v.try_reserve_exact(batch.len()).is_ok() {
            v.extend(batch.iter().map(to_k));
            return (self.ops.mkclean)(v.as_ptr(), v.len());
        }
        for c in batch.chunks(8) {
            let mut b = [KWbPage::default(); 8];
            for (d, w) in b.iter_mut().zip(c) { *d = to_k(w); }
            (self.ops.mkclean)(b.as_ptr(), c.len());
        }
    }
    fn writeback_done(&self, d: &WbPage, ok: bool) { let k = to_k(d); (self.ops.writeback_done)(&k, ok as u32) }
    fn dirty_pages(&self) -> usize { (self.ops.dirty_pages)() }
    fn dirty_in(&self, lo: u64, hi: u64) -> usize { (self.ops.dirty_in)(lo, hi) }
    fn invalidate_range(&self, key: u64, first: u64, last: u64) { (self.ops.invalidate_range)(key, first, last) }
    fn invalidate_clean_range(&self, key: u64, first: u64, last: u64) { (self.ops.invalidate_clean_range)(key, first, last) }
    fn dirty_limit(&self) -> usize { (self.ops.dirty_limit)() }
    fn drop_file(&self, key: u64) { (self.ops.drop_file)(key) }
    fn wait(&self) { (self.ops.wait)() }
    fn oom_stall(&self) -> bool { (self.ops.oom_stall)() != 0 }
    fn oom_hope(&self) -> usize {
        if self.ops.size as usize >= core::mem::offset_of!(KStoreOps, oom_hope) + 8 { (self.ops.oom_hope)() } else { 0 }
    }
    fn fatal(&self) -> bool { (self.ops.fatal)() != 0 }
    fn now_ns(&self) -> u64 { unsafe { kmod_abi::sys::kapi_monotonic_ns() }.max(1) }
    fn copy_to(&self, dst: *mut u8, src: *const u8, len: usize) -> usize { (self.ops.copy_raw)(dst, src, len) }
    fn copy_from(&self, dst: *mut u8, src: *const u8, len: usize) -> usize { (self.ops.copy_raw)(dst, src, len) }
    // An older kernel has no such copy: writes and reads go through a buffer then.
    fn write_pinned(&self) -> bool { self.has_nofault() }
    fn copy_from_nofault(&self, dst: *mut u8, src: *const u8, len: usize) -> usize {
        if self.has_nofault() { (self.ops.copy_raw_nofault)(dst, src, len) } else { self.copy_from(dst, src, len) }
    }
    fn copy_to_nofault(&self, dst: *mut u8, src: *const u8, len: usize) -> usize {
        if self.has_nofault() { (self.ops.copy_raw_nofault)(dst, src, len) } else { len }
    }
    fn flush(&self, ptr: *mut u8, len: usize) { (self.ops.flush)(ptr, len) }
    fn critical(&self, enter: bool) { (self.ops.critical)(enter as u32) }
}
