//! [`KStore`]: the filemap's [`PageStore`] over the kernel page cache (`mm::pagecache`).
use alloc::vec::Vec;
use core::sync::atomic::Ordering;
use mm::pagecache as pc;

use crate::filemap::{PageStore, Run, WbPage, PG};

pub struct KStore;
pub static KSTORE: KStore = KStore;

fn to_wb(d: &pc::DirtyPage) -> WbPage { WbPage { key: d.key, pgoff: d.pgoff, phys: d.phys, seq: d.seq, mapped: d.mapped } }
fn from_wb(d: &WbPage) -> pc::DirtyPage { pc::DirtyPage { key: d.key, pgoff: d.pgoff, phys: d.phys, seq: d.seq, mapped: d.mapped } }

impl PageStore for KStore {
    fn read_cache_enabled(&self) -> bool { pc::read_cache_enabled() }
    fn file_size(&self, key: u64) -> Option<u64> { pc::file_size(key) }
    fn set_size(&self, key: u64, size: u64) { pc::set_size(key, size) }
    fn pin_run(&self, key: u64, pg: u64, out: &mut [usize]) -> Run {
        match pc::pin_run(key, pg, out) { pc::Run::Hit(n) => Run::Hit(n), pc::Run::Miss => Run::Miss, pc::Run::Busy => Run::Busy }
    }
    fn unpin(&self, frames: &[usize]) { pc::unpin(frames) }
    fn read_copy(&self, key: u64, pos: u64, out: &mut [u8]) -> Option<usize> { Some(pc::read_copy(key, pos, out)) }
    fn page_ptr(&self, phys: usize) -> *mut u8 { mm::phys_to_virt(phys) as *mut u8 }
    fn ra_window(&self, key: u64, pg: u64, req: usize, max: usize) -> usize { pc::ra_window(key, pg, req, max) }
    fn ra_window_read(&self, key: u64, pg: u64, req: usize, max: usize) -> usize { pc::ra_window_read(key, pg, req, max) }
    fn make_room(&self, n: usize, over_cap_ok: bool) -> bool { pc::make_room(n, over_cap_ok) }
    fn begin_fill(&self, key: u64, pg: u64, want: usize) -> Option<(u32, usize)> { pc::begin_fill(key, pg, want) }
    fn alloc_run(&self, n: usize) -> (usize, usize) {
        let mut order = 0usize;
        while (1usize << order) < n { order += 1; }
        loop {
            let got = if order == 0 { mm::buddy::alloc(0) } else { mm::buddy::try_alloc(order) };
            if let Some(base) = got {
                let pages = n.min(1usize << order);
                for i in pages..(1usize << order) { mm::buddy::free(base + i * PG, 0); }
                return (base, pages);
            }
            if order == 0 { return (0, 0); }
            order -= 1;
        }
    }
    fn free_run(&self, base: usize, n: usize) { for i in 0..n { mm::buddy::free(base + i * PG, 0); } }
    fn end_fill(&self, key: u64, token: u32, pg: u64, frames: &[usize], valid: usize) -> usize {
        pc::end_fill(key, token, pg, frames, valid)
    }
    fn abort_fill(&self, key: u64, token: u32, pg: u64, n: usize) { pc::abort_fill(key, token, pg, n) }
    fn truncate(&self, key: u64, size: u64) { pc::truncate(key, size) }
    fn extend(&self, key: u64, from: u64, upto: u64) { pc::extend(key, from, upto) }
    fn note_size(&self, key: u64, size: u64) { pc::note_size(key, size) }
    fn update_cached(&self, key: u64, pos: u64, src: &[u8]) {
        let mut pins: Vec<pc::Pinned> = Vec::new();
        pc::wt_pin(key, pos, src.len(), &mut pins);
        for p in &pins {
            let pstart = p.pgoff * PG as u64;
            let lo = pos.max(pstart);
            let hi = (pos + src.len() as u64).min(pstart + PG as u64);
            if hi <= lo { continue; }
            // SAFETY: the frame is pinned; the range lies inside it.
            unsafe {
                core::ptr::copy_nonoverlapping(src.as_ptr().add((lo - pos) as usize),
                    (mm::phys_to_virt(p.phys) + (lo - pstart) as usize) as *mut u8, (hi - lo) as usize);
            }
        }
        pc::wt_done(pos, src.len(), &pins);
    }
    fn mark_dirty(&self, key: u64, pg: u64, phys: usize) -> bool { pc::mark_dirty(key, pg, phys) }
    fn write_copy(&self, key: u64, pg: u64, poff: usize, src: &[u8]) -> Option<bool> { Some(pc::write_copy(key, pg, poff, src)) }
    fn dirty_at(&self, key: u64, pg: u64) -> Option<bool> { Some(pc::dirty_at(key, pg)) }
    fn take_dirty(&self, lo: u64, hi: u64, mapped: bool, max: usize, out: &mut Vec<WbPage>) {
        let mut v: Vec<pc::DirtyPage> = Vec::new();
        pc::take_dirty(lo, hi, mapped, max, &mut v);
        out.extend(v.iter().map(to_wb));
    }
    fn still_dirty(&self, key: u64, pg: u64, phys: usize) -> bool { pc::still_dirty(key, pg, phys) }
    fn mkclean(&self, batch: &[WbPage]) {
        let mut pgs: Vec<u64> = Vec::new();
        let mut i = 0usize;
        while i < batch.len() {
            let key = batch[i].key;
            pgs.clear();
            while i < batch.len() && batch[i].key == key {
                if batch[i].mapped { pgs.push(batch[i].pgoff); }
                i += 1;
            }
            if pgs.is_empty() { continue; }
            pgs.sort_unstable();
            let n = sched::wrprotect_cache_all(key, &pgs);
            pc::MKCLEAN_PTES.fetch_add(n, Ordering::Relaxed);
        }
    }
    fn writeback_done(&self, d: &WbPage, ok: bool) { pc::writeback_done(&from_wb(d), ok) }
    fn dirty_pages(&self) -> usize { pc::dirty_pages() }
    fn dirty_in(&self, lo: u64, hi: u64) -> usize { pc::dirty_in(lo, hi) }
    fn invalidate_range(&self, key: u64, first: u64, last: u64) { pc::invalidate_range(key, first, last); unmap_range(key, first, last); }
    fn invalidate_clean_range(&self, key: u64, first: u64, last: u64) { pc::invalidate_clean_range(key, first, last); unmap_range(key, first, last); }
    fn dirty_limit(&self) -> usize { (pc::cap_pages() / 4).max(64) }
    fn drop_file(&self, key: u64) { pc::drop_file(key) }
    fn wait(&self) {
        if sched::irqctx::can_sleep() && sched::current_pid() != 0 { sched::kthread::msleep(1); }
        else { let t = sched::monotonic_ns() + 50_000; while sched::monotonic_ns() < t { core::hint::spin_loop(); } }
    }
    fn copy_to(&self, dst: *mut u8, src: *const u8, len: usize) -> usize {
        // SAFETY: the caller's pointers; `copy_raw` survives a faulting user side.
        unsafe { sched::uaccess::copy_raw(dst, src, len) }
    }
    fn copy_from(&self, dst: *mut u8, src: *const u8, len: usize) -> usize {
        unsafe { sched::uaccess::copy_raw(dst, src, len) }
    }
    fn flush(&self, ptr: *mut u8, len: usize) { pc::clean_dcache(ptr as usize, len) }
    fn critical(&self, enter: bool) {
        if enter { sched::ksync::must_finish_begin() } else { sched::ksync::must_finish_end() }
    }
}

/// Pages `first..=last` of a mapped file were invalidated: no mapping keeps the detached frame (it refaults).
fn unmap_range(key: u64, first: u64, last: u64) {
    if pc::users(key) == 0 || !sched::irqctx::can_sleep() { return; }
    let (from, to) = (first.saturating_mul(PG as u64), last.saturating_add(1).saturating_mul(PG as u64));
    sched::zap_cached_key_all(key, from, to);
}

/// Bytes a cache miss reads into the scratch buffer per round of [`copy_src`].
const CSRC_MISS: usize = 256 * 1024;

/// Stream up to `len` bytes of regular file `file_id` of the mount on `port`, from `pos`, to `sink` straight out of the
/// pinned page-cache frames (no bounce copy): `copy_file_range(2)`'s source half. `sink(ptr, n)` consumes the bytes
/// at `ptr` (kernel memory, valid only during the call) and returns how many it took (`< n`: stop) or a negative errno.
/// Pages missing from the cache are read through the filesystem's own `pread` into a scratch buffer (which also fills
/// the cache). Returns the bytes handed to the sink, or the first error when nothing was; short at end of file.
/// `None`: this mount has no such path (not a local f2fs/tmpfs/xfs `Serve`, no cache, O_DIRECT is the caller's check):
/// the caller copies through `pread`.
pub fn copy_src(port: u32, file_id: u64, pos: u64, len: u64, pid: u32,
                sink: &mut dyn FnMut(*const u8, usize) -> isize) -> Option<isize> {
    let sv = crate::serve::get(port)?;
    if !matches!(sv.info.name, "f2fs" | "tmpfs" | "xfs") || sv.info.features.has(crate::FsFeatures::REMOTE) { return None; }
    let (ino, dir) = sv.file(file_id)?;
    if dir || !pc::read_cache_enabled() { return None; }
    let key = crate::fast::key_of_port(port, ino)?;
    let st = &KSTORE;
    let mut end = pos.checked_add(len)?;
    let mut cur = pos;
    let mut total: isize = 0;
    let mut err: isize = 0;
    let mut frames = [0usize; 16];
    let mut scratch: Vec<u8> = Vec::new();
    let mut retries = 0u32;
    'outer: while cur < end {
        if let Some(sz) = pc::file_size(key) { end = end.min(sz); if cur >= end { break; } }
        let pg = cur / PG as u64;
        match st.pin_run(key, pg, &mut frames) {
            Run::Hit(n) => {
                retries = 0;
                // Physically adjacent pages go to the sink as one segment.
                let mut seg: (*const u8, usize) = (core::ptr::null(), 0);
                let mut stop = false;
                for (i, &phys) in frames[..n].iter().enumerate() {
                    let pstart = (pg + i as u64) * PG as u64;
                    if pstart >= end { break; }
                    let (lo, hi) = (cur.max(pstart), end.min(pstart + PG as u64));
                    // SAFETY: the frame is pinned; the range lies inside it.
                    let p = unsafe { st.page_ptr(phys).add((lo - pstart) as usize) } as *const u8;
                    let l = (hi - lo) as usize;
                    if seg.1 != 0 && unsafe { seg.0.add(seg.1) } == p { seg.1 += l; } else {
                        if seg.1 != 0 {
                            let w = sink(seg.0, seg.1);
                            if w < 0 { err = w; stop = true; break; }
                            total += w; cur += w as u64;
                            if (w as usize) < seg.1 { stop = true; break; }
                        }
                        seg = (p, l);
                    }
                }
                if !stop && seg.1 != 0 {
                    let w = sink(seg.0, seg.1);
                    if w < 0 { err = w; stop = true; } else {
                        total += w; cur += w as u64;
                        if (w as usize) < seg.1 { stop = true; }
                    }
                }
                st.unpin(&frames[..n]);
                if stop { break 'outer; }
            }
            Run::Busy => st.wait(),
            Run::Miss => {
                if scratch.is_empty() {
                    if scratch.try_reserve_exact(CSRC_MISS).is_err() { return if total > 0 { Some(total) } else { None }; }
                    scratch.resize(CSRC_MISS, 0);
                }
                let n = ((end - cur) as usize).min(CSRC_MISS);
                let Some(r) = crate::fast::pread(port, file_id, scratch.as_mut_ptr(), n, cur, pid) else { return if total > 0 { Some(total) } else { None } };
                if r < 0 { err = r; break; }
                if r == 0 {
                    // Nothing came back: end of file, or a fill racing us; give up after a few rounds.
                    retries += 1;
                    if retries > 4 { break; }
                    continue;
                }
                retries = 0;
                let w = sink(scratch.as_ptr(), r as usize);
                if w < 0 { err = w; break; }
                total += w; cur += w as u64;
                if (w as usize) < r as usize { break; }
            }
        }
    }
    Some(if total == 0 && err != 0 { err } else { total })
}
