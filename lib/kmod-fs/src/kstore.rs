//! Module side of the kernel page cache: `ModKStore` is a `fscore::filemap::PageStore` over the
//! `KStoreOps` table `kapi_kstore_ops` hands out. A module (FUSE, overlay, f2fs) uses it exactly like
//! the in-kernel `fscore::kstore::KSTORE`.
use alloc::vec::Vec;
use fscore::filemap::{PageStore, Run, WbPage};

use crate::abi::{KStoreOps, KWbPage};

#[derive(Clone, Copy)]
pub struct ModKStore { ops: &'static KStoreOps }

fn to_k(w: &WbPage) -> KWbPage { KWbPage { key: w.key, pgoff: w.pgoff, phys: w.phys, seq: w.seq as u32, mapped: w.mapped as u32 } }
fn from_k(k: &KWbPage) -> WbPage { WbPage { key: k.key, pgoff: k.pgoff, phys: k.phys, seq: k.seq as u16, mapped: k.mapped != 0 } }

impl ModKStore {
    pub const fn new(ops: &'static KStoreOps) -> Self { ModKStore { ops } }
    /// The kernel's table (module side only: needs the `kapi_kstore_ops` symbol).
    pub fn from_kernel() -> Self { ModKStore { ops: unsafe { &*crate::abi::sys_fsk::kapi_kstore_ops() } } }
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
    fn update_cached(&self, key: u64, pos: u64, src: &[u8]) { (self.ops.update_cached)(key, pos, src.as_ptr(), src.len()) }
    fn mark_dirty(&self, key: u64, pg: u64, phys: usize) -> bool { (self.ops.mark_dirty)(key, pg, phys) != 0 }
    fn take_dirty(&self, lo: u64, hi: u64, mapped: bool, max: usize, out: &mut Vec<WbPage>) {
        let cap = max.min(256);
        let mut buf = alloc::vec![KWbPage::default(); cap];
        let n = (self.ops.take_dirty)(lo, hi, mapped as u32, cap, buf.as_mut_ptr(), cap).min(cap);
        out.extend(buf[..n].iter().map(from_k));
    }
    fn still_dirty(&self, key: u64, pg: u64, phys: usize) -> bool { (self.ops.still_dirty)(key, pg, phys) != 0 }
    fn mkclean(&self, batch: &[WbPage]) {
        let v: Vec<KWbPage> = batch.iter().map(to_k).collect();
        (self.ops.mkclean)(v.as_ptr(), v.len())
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
    fn fatal(&self) -> bool { (self.ops.fatal)() != 0 }
    fn now_ns(&self) -> u64 { unsafe { kmod_abi::sys::kapi_monotonic_ns() }.max(1) }
    fn copy_to(&self, dst: *mut u8, src: *const u8, len: usize) -> usize { (self.ops.copy_raw)(dst, src, len) }
    fn copy_from(&self, dst: *mut u8, src: *const u8, len: usize) -> usize { (self.ops.copy_raw)(dst, src, len) }
    fn flush(&self, ptr: *mut u8, len: usize) { (self.ops.flush)(ptr, len) }
    fn critical(&self, enter: bool) { (self.ops.critical)(enter as u32) }
}
