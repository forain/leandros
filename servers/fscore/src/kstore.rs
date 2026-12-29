//! [`KStore`]: the filemap's [`PageStore`] over the kernel page cache (`mm::pagecache`).
use alloc::vec::Vec;
use core::sync::atomic::Ordering;
use mm::pagecache as pc;

use crate::filemap::{OomClock, PageStore, Run, WbPage, WbScan, PG};

/// `mem`: the store of files whose only place is the page cache.
pub struct KStore { mem: bool }
pub static KSTORE: KStore = KStore { mem: false };
/// [`KSTORE`] for memfs: its pages count neither toward the cap of the page cache nor as waiting for write-back.
pub static MEMSTORE: KStore = KStore { mem: true };

fn to_wb(d: &pc::DirtyPage) -> WbPage { WbPage { key: d.key, pgoff: d.pgoff, phys: d.phys, seq: d.seq, mapped: d.mapped } }
fn from_wb(d: &WbPage) -> pc::DirtyPage { pc::DirtyPage { key: d.key, pgoff: d.pgoff, phys: d.phys, seq: d.seq, mapped: d.mapped } }

impl PageStore for KStore {
    fn read_cache_enabled(&self) -> bool { pc::read_cache_enabled() }
    fn file_size(&self, key: u64) -> Option<u64> { pc::file_size(key) }
    fn set_size(&self, key: u64, size: u64) { if self.mem { pc::set_size_mem(key, size) } else { pc::set_size(key, size) } }
    fn pin_run(&self, key: u64, pg: u64, out: &mut [usize]) -> Run {
        if mm::failinj::fail(mm::failinj::PGBUSY) { return Run::Busy; }
        match pc::pin_run(key, pg, out) { pc::Run::Hit(n) => Run::Hit(n), pc::Run::Miss => Run::Miss, pc::Run::Busy => Run::Busy }
    }
    fn pins_cheap(&self) -> bool { mm::pageref::array_on() }
    fn unpin(&self, frames: &[usize]) { pc::unpin(frames) }
    fn read_copy(&self, key: u64, pos: u64, out: &mut [u8]) -> Option<usize> { Some(pc::read_copy(key, pos, out)) }
    fn page_ptr(&self, phys: usize) -> *mut u8 { mm::phys_to_virt(phys) as *mut u8 }
    fn ra_window(&self, key: u64, pg: u64, req: usize, max: usize) -> usize { pc::ra_window(key, pg, req, max) }
    fn ra_window_read(&self, key: u64, pg: u64, req: usize, max: usize) -> usize { pc::ra_window_read(key, pg, req, max) }
    fn make_room(&self, n: usize, over_cap_ok: bool) -> bool { pc::make_room(n, over_cap_ok) }
    fn begin_fill(&self, key: u64, pg: u64, want: usize) -> Option<(u32, usize)> { pc::begin_fill(key, pg, want) }
    fn alloc_run(&self, n: usize) -> (usize, usize) {
        // User-class gate: a read/fault/write fill never drains the reserve (refused -> uncached / NoRoom).
        let n = mm::buddy::user_budget(n);
        if n == 0 { return (0, 0); }
        // The pages are charged to the caller's cgroup, which may have room for fewer (`memcg=1`).
        mm::memcg::alloc_run(if self.mem { mm::memcg::SHMEM } else { mm::memcg::FILE }, n, |n| {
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
        })
    }
    fn zero_singly(&self) -> bool { cfg!(target_arch = "aarch64") }
    fn alloc_zeroed(&self, out: &mut [usize]) -> usize {
        // As `alloc_run`; only the first page is worth taking pages from the cache for, the others are read ahead.
        let n = mm::buddy::user_budget(out.len());
        let mut first = true;
        mm::memcg::alloc_pages(if self.mem { mm::memcg::SHMEM } else { mm::memcg::FILE }, &mut out[..n], || {
            let p = if core::mem::take(&mut first) { mm::buddy::alloc(0) } else { mm::buddy::try_alloc(0) }?;
            // SAFETY: the frame was just taken, nobody else has it.
            unsafe { core::ptr::write_bytes(self.page_ptr(p), 0, PG); }
            Some(p)
        })
    }
    fn free_run(&self, base: usize, n: usize) { for i in 0..n { mm::buddy::free(base + i * PG, 0); } }
    fn end_fill(&self, key: u64, token: u32, pg: u64, frames: &[usize], valid: usize) -> usize {
        pc::end_fill(key, token, pg, frames, valid)
    }
    fn abort_fill(&self, key: u64, token: u32, pg: u64, n: usize) { pc::abort_fill(key, token, pg, n) }
    fn truncate(&self, key: u64, size: u64) { pc::truncate(key, size) }
    fn extend(&self, key: u64, from: u64, upto: u64) { pc::extend(key, from, upto) }
    fn note_size(&self, key: u64, size: u64) { pc::note_size(key, size) }
    fn shrink_seq(&self, key: u64) -> u32 { pc::shrink_seq(key) }
    fn set_size_if(&self, key: u64, size: u64, seq: u32) -> bool {
        if self.mem { pc::set_size_if_mem(key, size, seq) } else { pc::set_size_if(key, size, seq) }
    }
    fn note_grown_if(&self, key: u64, size: u64, seq: u32) -> bool { pc::note_grown_if(key, size, seq) }
    fn update_cached(&self, key: u64, pos: u64, src: &[u8]) {
        // SAFETY: the source lies inside `src`, the frame is pinned.
        pc::wt_update(key, pos, src.len(), |at, dst, n| unsafe { core::ptr::copy_nonoverlapping(src.as_ptr().add(at), dst, n) });
    }
    fn mark_dirty(&self, key: u64, pg: u64, phys: usize) -> bool { pc::mark_dirty(key, pg, phys) }
    fn write_copy(&self, key: u64, pg: u64, poff: usize, src: &[u8]) -> Option<bool> { Some(pc::write_copy(key, pg, poff, src)) }
    fn write_pinned(&self) -> bool { crate::filemap::onecopy() == 1 }
    fn write_from(&self, key: u64, pg: u64, poff: usize, src: *const u8, len: usize) -> Option<Option<usize>> {
        if crate::filemap::onecopy() != 2 { return None; }
        // No fault is resolved in this copy, so nothing sleeps or comes back to the page cache under its lock.
        Some(pc::write_with(key, pg, poff, len, |dst| len - self.copy_from_nofault(dst, src, len).min(len)))
    }
    fn dirty_filled(&self, key: u64, pg: u64, token: u32) -> Option<bool> { Some(pc::dirty_run(key, pg, 1, token) == 1) }
    fn dirty_run(&self, key: u64, pg: u64, n: usize, token: u32) -> usize { pc::dirty_run(key, pg, n, token) }
    fn end_fill_dirty(&self, key: u64, token: u32, pg: u64, frames: &[usize], valid: usize) -> usize {
        pc::end_fill_dirty(key, token, pg, frames, valid)
    }
    fn take_dirty(&self, lo: u64, hi: u64, mapped: bool, max: usize, out: &mut Vec<WbPage>) {
        let mut b = [WbPage::EMPTY; 8];
        let n = self.take_dirty_into(lo, hi, mapped, &mut b[..max.min(8)]);
        out.extend_from_slice(&b[..n]);
    }
    fn take_dirty_into(&self, lo: u64, hi: u64, mapped: bool, out: &mut [WbPage]) -> usize {
        let mut n = 0usize;
        pc::take_dirty_with(lo, hi, mapped, out.len(), &mut |d| { out[n] = to_wb(&d); n += 1; })
    }
    fn mapped_writable(&self, lo: u64, hi: u64) -> bool { sched::shared_writable_in(lo, hi) }
    // A fault asks and dirties in one hold of its address space, so a visit to each is enough (no mapping has this file).
    fn settle_faults(&self) { sched::shared_may_write_all(&[usize::MAX]); }
    fn wb_epoch(&self) -> u64 { pc::wb_epoch_next() }
    fn take_dirty_from(&self, s: &WbScan, out: &mut [WbPage]) -> Option<usize> {
        let mut n = 0usize;
        let s = pc::DirtyScan { key: s.key, pgoff: s.pgoff, end: s.end, hi: s.hi, mapped: s.mapped, epoch: s.epoch };
        Some(pc::take_dirty_from(&s, out.len(), &mut |d| { out[n] = to_wb(&d); n += 1; }))
    }
    fn still_dirty(&self, key: u64, pg: u64, phys: usize) -> bool { pc::still_dirty(key, pg, phys) }
    fn mkclean(&self, batch: &[WbPage]) {
        // Fixed list, no allocation: a page whose mappings are not write-protected here could lose a store.
        let mut pgs = [0u64; crate::filemap::WB_BATCH];
        let mut i = 0usize;
        while i < batch.len() {
            let key = batch[i].key;
            let mut np = 0usize;
            while i < batch.len() && batch[i].key == key && np < pgs.len() {
                if batch[i].mapped { pgs[np] = batch[i].pgoff; np += 1; }
                i += 1;
            }
            if np == 0 { continue; }
            pgs[..np].sort_unstable();
            let n = sched::wrprotect_cache_all(key, &pgs[..np]);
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
    fn breathe(&self) { sched::kthread::cond_resched(); }
    fn now_ns(&self) -> u64 { sched::monotonic_ns().max(1) }
    fn fatal(&self) -> bool { sched::signal::ending_signal_pending() }
    fn oom_stall(&self) -> bool {
        // The OOM policy switches tasks: never under a spin lock or with interrupts off.
        if !sched::irqctx::can_sleep() || sched::signal::fatal_signal_pending() { return false; }
        // The limit of the caller's cgroup first: the machine may have plenty.
        sched::oom::refused_by_limit().unwrap_or_else(sched::oom::on_fault_oom)
    }
    fn oom_hope(&self) -> usize { sched::oom::hope() }
    fn copy_to(&self, dst: *mut u8, src: *const u8, len: usize) -> usize {
        // SAFETY: the caller's pointers; `copy_raw` survives a faulting user side.
        unsafe { sched::uaccess::copy_raw(dst, src, len) }
    }
    fn copy_from(&self, dst: *mut u8, src: *const u8, len: usize) -> usize {
        unsafe { sched::uaccess::copy_raw(dst, src, len) }
    }
    fn copy_from_nofault(&self, dst: *mut u8, src: *const u8, len: usize) -> usize {
        unsafe { sched::uaccess::copy_raw_nofault(dst, src, len) }
    }
    fn copy_to_nofault(&self, dst: *mut u8, src: *const u8, len: usize) -> usize {
        unsafe { sched::uaccess::copy_raw_nofault(dst, src, len) }
    }
    fn flush(&self, ptr: *mut u8, len: usize) { pc::clean_dcache(ptr as usize, len) }
    fn critical(&self, enter: bool) {
        if enter { sched::ksync::must_finish_begin() } else { sched::ksync::must_finish_end() }
    }
}

/// The wait of a tmpfs write that found no memory (memfs and the VFS pool behind /tmp, /dev/shm and memfds). Call
/// [`again`](OomWait::again) with NO lock held after each ENOMEM: true = the OOM policy acted or memory is back, retry.
/// False: ~5 s are over since the start, the last progress of the write-back or the last kill ([`sched::oom::hope`]), or
/// [`OomClock::MOST_NS`] in all; this task is being killed, nothing can be killed, or the failure is not a shortage of frames
/// (memory is free and the write still fails: a page index the heap cannot hold).
pub struct OomWait { clock: OomClock, unshort: u32 }
const _: () = assert!(OomClock::MOST_NS == sched::oom::wb::MOST_NS + 2 * OomClock::EACH_NS);
impl OomWait {
    pub const fn new() -> Self { OomWait { clock: OomClock::new(), unshort: 0 } }
    /// Self test (kernel tests): the names of the wrong cases.
    pub fn failures() -> alloc::vec::Vec<&'static str> {
        let (e, m) = (OomClock::EACH_NS, OomClock::MOST_NS);
        let (mut idle, mut slow, mut last) = (OomClock::new(), OomClock::new(), OomClock::new());
        [
            ("without progress", !idle.over(1, 7) && !idle.over(1 + e, 7) && idle.over(2 + e, 7)),
            ("progress before the end", !slow.over(1, 7) && !slow.over(e, 8) && !slow.over(2 * e, 8) && slow.over(2 * e + 1, 8)),
            ("progress for ever", (0..=m / e).all(|i| !last.over(1 + i * e, i as usize)) && last.over(2 + m, usize::MAX)),
        ].iter().filter(|c| !c.1).map(|c| c.0).collect()
    }
    pub fn again(&mut self) -> bool {
        let now = KSTORE.now_ns();
        let over = self.clock.over(now, KSTORE.oom_hope());
        // The limit of the caller's cgroup, not the machine's memory: that cgroup has to make room.
        if let Some(more) = sched::oom::refused_by_limit() {
            if !more || over { return false; }
            KSTORE.wait();
            return true;
        }
        // Memory may come back between the refusal and this test, so a few such rounds are retried.
        if mm::buddy::below_reserve(64) { self.unshort = 0; } else { self.unshort += 1; }
        if self.unshort > 16 || over || !KSTORE.oom_stall() { return false; }
        KSTORE.wait();
        true
    }
}

/// Pages `first..=last` of a mapped file were invalidated: no mapping keeps the detached frame (it refaults).
fn unmap_range(key: u64, first: u64, last: u64) {
    if pc::users(key) == 0 || !sched::irqctx::can_sleep() { return; }
    let (from, to) = (first.saturating_mul(PG as u64), last.saturating_add(1).saturating_mul(PG as u64));
    sched::zap_cached_key_all(key, from, to);
}

/// Is the mount at `port`, whose server is a process, at its share of dirty pages? (Under the address-space lock: no sleep.)
pub fn remote_store_waits(port: u32) -> bool {
    let max = crate::filemap::remote_dirty_max(&KSTORE);
    KSTORE.dirty_pages() >= max && crate::fast::key_range_of_port(port).map_or(false, |(lo, hi)| KSTORE.dirty_in(lo, hi) >= max)
}
/// Has a store to a clean page of a shared mapping of a file on that mount to ask [`remote_store`] first? Also when the mount is
/// read-only by now (the mapping is older than the remount) or gone: nobody would write the page. (As above: no sleep.)
pub fn remote_store_asks(port: u32) -> bool {
    remote_store_waits(port) || crate::serve::get(port).map_or(true, |s| s.is_ro())
}
/// May the store go on? 0, or -EROFS or -EIO, the store's SIGBUS. Sleeps as `remote_store_wait` does.
pub fn remote_store(port: u32) -> isize {
    let ro = || match crate::serve::get(port) { Some(s) if s.is_ro() => -30, Some(_) => 0, None => -5 };
    match ro() { 0 => {} e => return e }
    remote_store_wait(port);
    ro()
}
/// The first store to a clean page of a shared mapping sends pages and waits until there is room, the mount is gone or the
/// process ends. Always 0: the store may go on.
pub fn remote_store_wait(port: u32) -> isize {
    while remote_store_waits(port) && !sched::signal::ending_signal_pending() {
        let Some(sv) = crate::serve::get(port) else { break };
        let _ = sv.fs.sync_fs(false);
        KSTORE.wait();
    }
    0
}
