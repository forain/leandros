//! Kernel services for file-system modules beyond the type/superblock tables (lane fusekapi): the page
//! cache (`kapi_kstore_ops`), user copies, poll wait/wake, credentials, the `Serve` callbacks, and
//! character devices (`kapi_chrdev_*`, `kapi_fd_chrdev`). Generic: any module (FUSE, overlay, f2fs) uses them.
//!
//! Gate rule as for `fs.rs`: only `open` of a chrdev runs under the Upper gate of the module generation;
//! every other call is made for an open file description that is counted in the device's open list, and
//! the device is busy (rmmod EBUSY, `RegKind::CHRDEV`) while that list is non-empty.
use super::*;
use alloc::vec::Vec;
use core::sync::atomic::AtomicBool;
use fscore::filemap::{PageStore, Run, WbPage};
use fscore::kstore::KSTORE;
use kmod_fs::abi::*;

// ── page cache table ─────────────────────────────────────────────────────────────────────────

fn from_k(k: &KWbPage) -> WbPage { WbPage { key: k.key, pgoff: k.pgoff, phys: k.phys, seq: k.seq as u16, mapped: k.mapped != 0 } }

extern "C" fn ks_read_cache_enabled() -> u32 { KSTORE.read_cache_enabled() as u32 }
extern "C" fn ks_file_size(key: u64, out: *mut u64) -> u32 { match KSTORE.file_size(key) { Some(s) => { unsafe { *out = s; } 1 } None => 0 } }
extern "C" fn ks_set_size(key: u64, size: u64) { KSTORE.set_size(key, size) }
extern "C" fn ks_pin_run(key: u64, pg: u64, out: *mut usize, cap: usize) -> i64 {
    if cap == 0 { return 0; }
    match KSTORE.pin_run(key, pg, unsafe { core::slice::from_raw_parts_mut(out, cap) }) { Run::Hit(n) => n as i64, Run::Miss => 0, Run::Busy => -1 }
}
extern "C" fn ks_unpin(f: *const usize, n: usize) { if n != 0 { KSTORE.unpin(unsafe { core::slice::from_raw_parts(f, n) }) } }
extern "C" fn ks_page_ptr(phys: usize) -> *mut u8 { KSTORE.page_ptr(phys) }
extern "C" fn ks_ra_window(key: u64, pg: u64, req: usize, max: usize) -> usize { KSTORE.ra_window(key, pg, req, max) }
extern "C" fn ks_ra_window_read(key: u64, pg: u64, req: usize, max: usize) -> usize { KSTORE.ra_window_read(key, pg, req, max) }
extern "C" fn ks_make_room(n: usize, over: u32) -> u32 { KSTORE.make_room(n, over != 0) as u32 }
extern "C" fn ks_begin_fill(key: u64, pg: u64, want: usize, t: *mut u32, n: *mut usize) -> u32 {
    match KSTORE.begin_fill(key, pg, want) { Some((tok, k)) => { unsafe { *t = tok; *n = k; } 1 } None => 0 }
}
extern "C" fn ks_alloc_run(n: usize, base: *mut usize) -> usize { let (b, k) = KSTORE.alloc_run(n); unsafe { *base = b; } k }
extern "C" fn ks_free_run(base: usize, n: usize) { KSTORE.free_run(base, n) }
extern "C" fn ks_end_fill(key: u64, tok: u32, pg: u64, f: *const usize, nf: usize, valid: usize) -> usize {
    let fr: &[usize] = if nf == 0 { &[] } else { unsafe { core::slice::from_raw_parts(f, nf) } };
    KSTORE.end_fill(key, tok, pg, fr, valid)
}
extern "C" fn ks_end_fill_dirty(key: u64, tok: u32, pg: u64, f: *const usize, nf: usize, valid: usize) -> usize {
    let fr: &[usize] = if nf == 0 { &[] } else { unsafe { core::slice::from_raw_parts(f, nf) } };
    KSTORE.end_fill_dirty(key, tok, pg, fr, valid)
}
extern "C" fn ks_abort_fill(key: u64, tok: u32, pg: u64, n: usize) { KSTORE.abort_fill(key, tok, pg, n) }
extern "C" fn ks_truncate(key: u64, size: u64) { KSTORE.truncate(key, size) }
extern "C" fn ks_extend(key: u64, from: u64, upto: u64) { KSTORE.extend(key, from, upto) }
extern "C" fn ks_note_size(key: u64, size: u64) { KSTORE.note_size(key, size) }
extern "C" fn ks_shrink_seq(key: u64) -> u32 { KSTORE.shrink_seq(key) }
extern "C" fn ks_set_size_if(key: u64, size: u64, seq: u32) -> u32 { KSTORE.set_size_if(key, size, seq) as u32 }
extern "C" fn ks_note_grown_if(key: u64, size: u64, seq: u32) -> u32 { KSTORE.note_grown_if(key, size, seq) as u32 }
extern "C" fn ks_update_cached(key: u64, pos: u64, src: *const u8, len: usize) {
    if len != 0 { KSTORE.update_cached(key, pos, unsafe { core::slice::from_raw_parts(src, len) }) }
}
extern "C" fn ks_mark_dirty(key: u64, pg: u64, phys: usize) -> u32 { KSTORE.mark_dirty(key, pg, phys) as u32 }
extern "C" fn ks_dirty_run(key: u64, pg: u64, n: usize, token: u32) -> usize { KSTORE.dirty_run(key, pg, n, token) }
extern "C" fn ks_take_dirty(lo: u64, hi: u64, mapped: u32, max: usize, out: *mut KWbPage, cap: usize) -> usize {
    let mut n = 0usize;
    // SAFETY: `out` has room for `cap` entries and at most `cap` pages are handed over.
    mm::pagecache::take_dirty_with(lo, hi, mapped != 0, max.min(cap), &mut |d| {
        unsafe { *out.add(n) = KWbPage { key: d.key, pgoff: d.pgoff, phys: d.phys, seq: d.seq as u32, mapped: d.mapped as u32 }; }
        n += 1;
    })
}
extern "C" fn ks_users(key: u64) -> u32 { mm::pagecache::users(key) }
extern "C" fn ks_wb_epoch() -> u64 { KSTORE.wb_epoch() }
extern "C" fn ks_take_dirty_from(key: u64, pgoff: u64, end: u64, hi: u64, mapped: u32, epoch: u64, out: *mut KWbPage, cap: usize) -> usize {
    let mut n = 0usize;
    let s = mm::pagecache::DirtyScan { key, pgoff, end, hi, mapped: mapped != 0, epoch };
    // SAFETY: `out` has room for `cap` entries and at most `cap` pages are handed over.
    mm::pagecache::take_dirty_from(&s, cap, &mut |d| {
        unsafe { *out.add(n) = KWbPage { key: d.key, pgoff: d.pgoff, phys: d.phys, seq: d.seq as u32, mapped: d.mapped as u32 }; }
        n += 1;
    })
}
extern "C" fn ks_still_dirty(key: u64, pg: u64, phys: usize) -> u32 { KSTORE.still_dirty(key, pg, phys) as u32 }
extern "C" fn ks_mkclean(p: *const KWbPage, n: usize) {
    if n == 0 { return; }
    let s = unsafe { core::slice::from_raw_parts(p, n) };
    let mut v: Vec<WbPage> = Vec::new();
    if v.try_reserve_exact(n).is_ok() { v.extend(s.iter().map(from_k)); return KSTORE.mkclean(&v); }
    for c in s.chunks(8) {
        let mut b = [WbPage::EMPTY; 8];
        for (d, k) in b.iter_mut().zip(c) { *d = from_k(k); }
        KSTORE.mkclean(&b[..c.len()]);
    }
}
extern "C" fn ks_writeback_done(p: *const KWbPage, ok: u32) { KSTORE.writeback_done(&from_k(unsafe { &*p }), ok != 0) }
extern "C" fn ks_dirty_pages() -> usize { KSTORE.dirty_pages() }
extern "C" fn ks_dirty_in(lo: u64, hi: u64) -> usize { KSTORE.dirty_in(lo, hi) }
extern "C" fn ks_invalidate_range(key: u64, a: u64, b: u64) { KSTORE.invalidate_range(key, a, b) }
extern "C" fn ks_invalidate_clean_range(key: u64, a: u64, b: u64) { KSTORE.invalidate_clean_range(key, a, b) }
extern "C" fn ks_dirty_limit() -> usize { KSTORE.dirty_limit() }
extern "C" fn ks_drop_file(key: u64) { KSTORE.drop_file(key) }
extern "C" fn ks_wait() { KSTORE.wait() }
extern "C" fn ks_copy_raw(dst: *mut u8, src: *const u8, len: usize) -> usize { unsafe { sched::uaccess::copy_raw(dst, src, len) } }
extern "C" fn ks_copy_raw_nofault(dst: *mut u8, src: *const u8, len: usize) -> usize { unsafe { sched::uaccess::copy_raw_nofault(dst, src, len) } }
extern "C" fn ks_flush(p: *mut u8, len: usize) { KSTORE.flush(p, len) }
extern "C" fn ks_critical(enter: u32) { KSTORE.critical(enter != 0) }
extern "C" fn ks_oom_stall() -> u32 { KSTORE.oom_stall() as u32 }
extern "C" fn ks_oom_hope() -> usize { KSTORE.oom_hope() }
extern "C" fn ks_fatal() -> u32 { KSTORE.fatal() as u32 }

extern "C" fn ks_wt_update(key: u64, pos: u64, len: usize, copy: KWtCopy, ctx: usize) {
    mm::pagecache::wt_update(key, pos, len, |at, d, n| copy(ctx, at, d, n))
}
extern "C" fn ks_note_ctime(key: u64) { mm::pagecache::note_ctime(key) }
extern "C" fn ks_atime_checked(key: u64, now: u64) { mm::pagecache::atime_checked(key, now) }
extern "C" fn ks_atime_due(key: u64, now: u64, period: u64) -> u32 { mm::pagecache::atime_due(key, now, period) as u32 }
extern "C" fn ks_set_orphan(key: u64) { mm::pagecache::set_orphan(key) }
extern "C" fn ks_is_orphan(key: u64) -> u32 { mm::pagecache::is_orphan(key) as u32 }
extern "C" fn ks_orphans(lo: u64, hi: u64, out: *mut u64, cap: usize) -> usize {
    let mut v: Vec<u64> = Vec::new();
    mm::pagecache::orphans(&mut v);
    let mut n = 0;
    for k in v.iter().filter(|k| (lo..=hi).contains(*k)).take(cap) { unsafe { *out.add(n) = *k; } n += 1; }
    n
}
extern "C" fn ks_frames_from(key: u64, from: *mut u64, out: *mut usize, cap: usize) -> usize {
    if cap == 0 { return 0; }
    mm::pagecache::frames_from(key, unsafe { &mut *from }, unsafe { core::slice::from_raw_parts_mut(out, cap) })
}
extern "C" fn ks_buffer_account(delta: isize) { mm::pagecache::buffer_account(delta) }
extern "C" fn ks_housekeep() { mm::pagecache::maybe_reclaim(); mm::pagecache::purge(); }
extern "C" fn ks_drop_unused_range(key: u64, first: u64, last: u64) -> usize { mm::pagecache::drop_unused_range(key, first, last) }

static KSTORE_OPS: KStoreOps = KStoreOps {
    size: core::mem::size_of::<KStoreOps>() as u32, _pad: 0,
    read_cache_enabled: ks_read_cache_enabled, file_size: ks_file_size, set_size: ks_set_size, pin_run: ks_pin_run, unpin: ks_unpin,
    page_ptr: ks_page_ptr, ra_window: ks_ra_window, ra_window_read: ks_ra_window_read, make_room: ks_make_room,
    begin_fill: ks_begin_fill, alloc_run: ks_alloc_run, free_run: ks_free_run, end_fill: ks_end_fill, abort_fill: ks_abort_fill,
    truncate: ks_truncate, extend: ks_extend, note_size: ks_note_size, update_cached: ks_update_cached, mark_dirty: ks_mark_dirty,
    take_dirty: ks_take_dirty, still_dirty: ks_still_dirty, mkclean: ks_mkclean, writeback_done: ks_writeback_done,
    dirty_pages: ks_dirty_pages, dirty_in: ks_dirty_in, invalidate_range: ks_invalidate_range,
    invalidate_clean_range: ks_invalidate_clean_range, dirty_limit: ks_dirty_limit, drop_file: ks_drop_file, wait: ks_wait,
    copy_raw: ks_copy_raw, flush: ks_flush, critical: ks_critical, oom_stall: ks_oom_stall, fatal: ks_fatal,
    wb_epoch: ks_wb_epoch, take_dirty_from: ks_take_dirty_from,
    shrink_seq: ks_shrink_seq, set_size_if: ks_set_size_if, note_grown_if: ks_note_grown_if,
    users: ks_users, copy_raw_nofault: ks_copy_raw_nofault, dirty_run: ks_dirty_run, oom_hope: ks_oom_hope,
    end_fill_dirty: ks_end_fill_dirty,
    wt_update: ks_wt_update, note_ctime: ks_note_ctime, atime_checked: ks_atime_checked, atime_due: ks_atime_due,
    set_orphan: ks_set_orphan, is_orphan: ks_is_orphan, orphans: ks_orphans, frames_from: ks_frames_from,
    buffer_account: ks_buffer_account, housekeep: ks_housekeep, drop_unused_range: ks_drop_unused_range,
};

#[no_mangle]
pub extern "C" fn kapi_kstore_ops() -> *const KStoreOps { &KSTORE_OPS }

// ── user pages, shrinkers, the I/O lock ──────────────────────────────────────────────────────

#[no_mangle]
pub extern "C" fn kapi_user_pages_pin(ptr: usize, write: u32, out: *mut u64, n: usize) -> i32 {
    if out.is_null() || n == 0 { return -22; }
    // SAFETY: the module has room for `n` addresses at `out`.
    if sched::pin_user_pages(ptr, write != 0, unsafe { core::slice::from_raw_parts_mut(out, n) }) { 0 } else { -14 }
}
#[no_mangle]
pub extern "C" fn kapi_user_pages_unpin(pages: *const u64, n: usize) {
    if n != 0 && !pages.is_null() { sched::unpin_user_pages(unsafe { core::slice::from_raw_parts(pages, n) }) }
}

/// A module's shrinker. Never freed: `shrink_all` runs over a copy of the list; the gate refuses the calls after the unload.
struct ModShrinker { name: &'static str, ops: crate::kmod::gate::ModFn<KShrinkOps>, levels: u32, order: u8, ctx: usize }
static SHRINKERS: spin::Mutex<Vec<(i64, KmodId, mm::shrink::ShrinkId)>> = spin::Mutex::new(Vec::new());
static SHRINKER_IDS: core::sync::atomic::AtomicI64 = core::sync::atomic::AtomicI64::new(1);

impl mm::shrink::Shrinker for ModShrinker {
    fn name(&self) -> &'static str { self.name }
    fn levels(&self) -> u32 { self.levels }
    fn order(&self) -> u8 { self.order }
    fn count(&self) -> usize { self.ops.with(|o| o.count.map_or(0, |f| f(self.ctx))).unwrap_or(0) }
    fn scan(&self, c: &mm::shrink::ShrinkCtl) -> mm::shrink::ShrinkStat {
        let k = KShrinkCtl { level: c.level, pressure: (c.reason == mm::shrink::Reason::Pressure) as u32, want: c.want };
        let mut s = KShrinkStat::default();
        self.ops.with(|o| if let Some(f) = o.scan { f(self.ctx, &k, &mut s) });
        mm::shrink::ShrinkStat { freed_pages: s.freed_pages, objs: s.objs, kept: s.kept }
    }
}

#[no_mangle]
pub extern "C" fn kapi_shrinker_register(owner: KmodId, name: *const u8, nlen: usize, ops: *const KShrinkOps, ctx: usize) -> i64 {
    if ops.is_null() || name.is_null() || nlen == 0 || nlen > 31 { return -22; }
    let o = unsafe { *ops };
    if (o.size as usize) < core::mem::size_of::<KShrinkOps>() || o.count.is_none() || o.scan.is_none() { return -22; }
    if o.levels == 0 || o.levels & !(KSHRINK_PAGECACHE | KSHRINK_SLAB) != 0 || o.order > 3 { return -22; }
    let Ok(nm) = core::str::from_utf8(unsafe { core::slice::from_raw_parts(name, nlen) }) else { return -22 };
    let owner = crate::kmod::gate::owner(owner);
    let Some(gate) = crate::kmod::gate::get(owner) else { return -19 };
    let s: &'static ModShrinker = Box::leak(Box::new(ModShrinker {
        name: Box::leak(Box::<str>::from(nm)), ops: crate::kmod::gate::ModFn::new(gate, crate::kmod::gate::Class::Lower, o),
        levels: o.levels, order: o.order as u8, ctx,
    }));
    let Some(sid) = mm::shrink::register(s) else {
        // SAFETY: made above, and nobody else has seen it.
        unsafe { drop(Box::from_raw(s.name as *const str as *mut str)); drop(Box::from_raw(s as *const ModShrinker as *mut ModShrinker)); }
        return -28;
    };
    let id = SHRINKER_IDS.fetch_add(1, Ordering::Relaxed);
    SHRINKERS.lock().push((id, owner, sid));
    crate::kmod::registry::note_registration(owner, RegKind::SHRINKER, id as u64);
    id
}
#[no_mangle]
pub extern "C" fn kapi_shrinker_unregister(handle: i64) -> i32 {
    let Some(owner) = shrinker_drop(handle) else { return -2 };
    crate::kmod::registry::drop_registration(owner, RegKind::SHRINKER, handle as u64);
    0
}
fn shrinker_drop(handle: i64) -> Option<KmodId> {
    let (_, owner, sid) = { let mut g = SHRINKERS.lock(); let i = g.iter().position(|x| x.0 == handle)?; g.remove(i) };
    mm::shrink::unregister(sid);
    Some(owner)
}
pub fn shrinker_release(handle: u64) { shrinker_drop(handle as i64); }

/// `name` is what the lock's reports print; it goes with the lock.
struct IoLock { m: sched::iolock::IoMutex<()>, name: *mut str }
fn iolock<'a>(h: usize) -> &'a sched::iolock::IoMutex<()> { unsafe { &(*(h as *const IoLock)).m } }

#[no_mangle]
pub extern "C" fn kapi_iolock_new(name: *const u8, nlen: usize, spin: u32) -> usize {
    if name.is_null() || nlen > 31 { return 0; }
    let nm = core::str::from_utf8(unsafe { core::slice::from_raw_parts(name, nlen) }).unwrap_or("module lock");
    let p = Box::into_raw(Box::<str>::from(nm));
    let s: &'static str = unsafe { &*p };
    let m = if spin != 0 { sched::iolock::IoMutex::new_spinning(0, s, ()) } else { sched::iolock::IoMutex::new(0, s, ()) };
    Box::into_raw(Box::new(IoLock { m, name: p })) as usize
}
#[no_mangle]
pub extern "C" fn kapi_iolock_free(h: usize) {
    if h == 0 { return; }
    let l = unsafe { Box::from_raw(h as *mut IoLock) };
    let name = l.name;
    drop(l);
    drop(unsafe { Box::from_raw(name) });
}
#[no_mangle]
pub extern "C" fn kapi_iolock_lock(h: usize, how: u32) -> i64 {
    if h == 0 { return -22; }
    let l = iolock(h);
    let g = match how { 0 => Some(l.lock()), KIOL_NOWAIT => l.try_lock(), KIOL_BOUNDED => l.lock_bounded(), _ => return -22 };
    g.map_or(-11, |g| sched::iolock::IoMutex::into_raw(g).min(i64::MAX as u64) as i64)
}
#[no_mangle]
pub extern "C" fn kapi_iolock_unlock(h: usize, token: i64) { if h != 0 && token >= 0 { unsafe { iolock(h).unlock_raw(token as u64) } } }
#[no_mangle]
pub extern "C" fn kapi_iolock_stat(h: usize, window: u32, out: *mut KIoLockStat) {
    if h == 0 || out.is_null() { return; }
    let l = iolock(h);
    let (_, held_ns) = l.holder();
    let (n, oldest, oldest_ns) = l.waiters();
    let (waits, wait_ns, wait_max_ns, hold_max_ns) = l.stats();
    let w = if window != 0 { l.take_window() } else { Default::default() };
    unsafe { *out = KIoLockStat {
        owner: l.owner_pid(), waiters: n as u32, oldest, _pad: 0, held_ns, oldest_ns, waits, wait_ns, wait_max_ns, hold_max_ns,
        win_acquires: w.acquires, win_waits: w.waits, win_wait_ns: w.wait_ns, win_wait_max_ns: w.wait_max_ns,
        win_hold_ns: w.hold_ns, win_hold_max_ns: w.hold_max_ns,
    } }
}

// ── copy, poll wait/wake, credentials ────────────────────────────────────────────────────────

#[no_mangle]
pub extern "C" fn kapi_copy_raw(dst: *mut u8, src: *const u8, len: usize) -> usize { unsafe { sched::uaccess::copy_raw(dst, src, len) } }
#[no_mangle]
pub extern "C" fn kapi_poll_wake_class(class: u32, index: u32) { sched::wake_poll_tagged(sched::poll_tag(class, index)) }
#[no_mangle]
pub extern "C" fn kapi_poll_wake() { sched::wake_poll() }
#[no_mangle]
pub extern "C" fn kapi_poll_prepare_until(deadline_ns: u64) { sched::block_on_poll_prepare_until(deadline_ns) }
#[no_mangle]
pub extern "C" fn kapi_poll_commit() { sched::block_on_poll_commit() }
#[no_mangle]
pub extern "C" fn kapi_poll_cancel() { sched::block_on_poll_cancel() }
#[no_mangle]
pub extern "C" fn kapi_has_signal() -> u32 {
    if sched::signal::ending_signal_pending() { match sched::killunwind::in_exit() { Some(true) => 15, Some(false) => 7, None => 3 } } else { sched::has_deliverable_signal() as u32 }
}

/// Where the sleeping locks of the module file systems wait. One queue for all: a wake makes each waiter look at its own flag.
static FS_WAITQ: sched::ksync::KWaitQueue = sched::ksync::KWaitQueue::new();
#[no_mangle]
pub extern "C" fn kapi_fs_wait_killable(cond: Option<extern "C" fn(usize) -> u32>, ctx: usize) -> u32 {
    let Some(cond) = cond else { return 0 };
    crate::syscall::ovl_wait(&FS_WAITQ, || cond(ctx) != 0) as u32
}
#[no_mangle]
pub extern "C" fn kapi_fs_wait_wake() { FS_WAITQ.wake_all(); }
#[no_mangle]
pub extern "C" fn kapi_fs_dying() -> u32 { sched::signal::ending_signal_pending() as u32 }

#[no_mangle]
pub extern "C" fn kapi_cred_of(pid: u32, out: *mut xattr::Cred, size: usize) -> i32 {
    if out.is_null() || size != core::mem::size_of::<xattr::Cred>() { return -22; }
    unsafe { core::ptr::write(out, vfs_server::cred_of(pid)); }
    0
}

// ── Serve callbacks ──────────────────────────────────────────────────────────────────────────

/// A mount's `Serve` held for one module-initiated callback. The task is marked "in a module callback" while it lives, so when
/// this turns out to be the last reference (the mount went away meanwhile) `ModFs::drop` defers the module's `kill_sb` out of
/// the module's own call stack (U7); the kernel reaps it promptly.
struct ServeRef(Option<Arc<fscore::serve::Serve>>, #[allow(dead_code)] kmod_fs::adapter::CallbackGuard); // held for its drop
impl core::ops::Deref for ServeRef {
    type Target = fscore::serve::Serve;
    fn deref(&self) -> &fscore::serve::Serve { self.0.as_deref().unwrap() }
}
impl Drop for ServeRef {
    // The guard field outlives this body: the Arc is released while the task is still marked.
    fn drop(&mut self) { drop(self.0.take()); }
}
fn serve_of(sb: usize) -> Option<ServeRef> {
    let g = kmod_fs::adapter::enter_callback();
    kmod_fs::adapter::bound_serve(sb).and_then(|a| a.downcast::<fscore::serve::Serve>().ok()).map(|a| ServeRef(Some(a), g))
}
fn eno(e: fscore::Errno) -> i32 { -e.0 }

#[no_mangle]
pub extern "C" fn kapi_serve_bump_ns_gen(sb: usize) -> i32 { match serve_of(sb) { Some(s) => { s.bump_ns_gen(); 0 } None => -19 } }
#[no_mangle]
pub extern "C" fn kapi_serve_inval_entry(sb: usize, parent: u64, name: *const u8, nlen: usize) -> i32 {
    let n: &[u8] = if nlen == 0 { &[] } else { unsafe { core::slice::from_raw_parts(name, nlen) } };
    match serve_of(sb) { Some(s) => { s.inval_entry(parent, n); 0 } None => -19 }
}
#[no_mangle]
pub extern "C" fn kapi_serve_inval_inode(sb: usize, ino: u64, off: u64, len: u64) -> i32 {
    match serve_of(sb) { Some(s) => { s.inval_inode(ino, off, len); 0 } None => -19 }
}
/// `kapi_serve_inval_inode` with flags; `KINV_NOCB` skips the module's own `invalidate` slot (U3: the caller already dropped its cache).
#[no_mangle]
pub extern "C" fn kapi_serve_inval_inode2(sb: usize, ino: u64, off: u64, len: u64, flags: u32) -> i32 {
    if flags & !kmod_fs::abi::KINV_NOCB != 0 { return -22; }
    match serve_of(sb) {
        Some(s) => { if flags & kmod_fs::abi::KINV_NOCB != 0 { s.inval_inode_nocb(ino, off, len) } else { s.inval_inode(ino, off, len) } 0 }
        None => -19,
    }
}
/// Fill token: (mount generation, `fill_seq`, namespace epoch), read before the request. The module never sees the arithmetic.
#[no_mangle]
pub extern "C" fn kapi_serve_fill_begin(sb: usize, tok: *mut kmod_fs::abi::KFillTok) -> i32 {
    if tok.is_null() || unsafe { (*tok).size } as usize != core::mem::size_of::<kmod_fs::abi::KFillTok>() { return -22; }
    let Some(s) = serve_of(sb) else { return -19 };
    let Some(id) = s.sb_id() else { return -19 };
    // Counters first, then nothing else can make them older than the request that follows.
    let (seq, ep) = (s.fill_seq(), s.fill_epoch());
    unsafe { *tok = kmod_fs::abi::KFillTok { size: core::mem::size_of::<kmod_fs::abi::KFillTok>() as u32, _pad: 0, sbid: id as u64, seq, ep, _rsvd: [0; 2] }; }
    0
}
fn fill_tok_ok(s: &fscore::serve::Serve, tok: *const kmod_fs::abi::KFillTok) -> Result<(u64, u64), i32> {
    if tok.is_null() { return Err(-22); }
    let t = unsafe { *tok };
    if t.size as usize != core::mem::size_of::<kmod_fs::abi::KFillTok>() { return Err(-22); }
    // A token of another mount generation (the module reused `sb` after umount + mount, or the request straddled a remount).
    if s.sb_id().map(|i| i as u64) != Some(t.sbid) { return Err(1); }
    Ok((t.seq, t.ep))
}
#[no_mangle]
pub extern "C" fn kapi_serve_seed_fill(sb: usize, dir: u64, name: *const u8, nlen: usize, ent: *const fscore::Entry, tok: *const kmod_fs::abi::KFillTok) -> i32 {
    if ent.is_null() || (name.is_null() && nlen != 0) { return -22; }
    let n: &[u8] = if nlen == 0 { &[] } else { unsafe { core::slice::from_raw_parts(name, nlen) } };
    let mut e = unsafe { *ent };
    kmod_fs::adapter::scrub_entry(sb, &mut e);
    let Some(s) = serve_of(sb) else { return -19 };
    match fill_tok_ok(&s, tok) {
        Ok((seq, ep)) => { s.seed_fill_ep(&vfs_server::FSCORE_HOST, dir, n, &e, seq, ep); 0 }
        Err(r) => r,
    }
}
#[no_mangle]
pub extern "C" fn kapi_serve_seed_fill_v(sb: usize, dir: u64, ents: *const kmod_fs::abi::KSeedEnt, n: usize, tok: *const kmod_fs::abi::KFillTok) -> i32 {
    if n != 0 && ents.is_null() { return -22; }
    let Some(s) = serve_of(sb) else { return -19 };
    let (seq, ep) = match fill_tok_ok(&s, tok) { Ok(v) => v, Err(r) => return r };
    let list = if n == 0 { &[][..] } else { unsafe { core::slice::from_raw_parts(ents, n) } };
    // Validate every entry (size word, null pointers) before seeding any: a bad entry mid-batch seeds nothing.
    if !kmod_fs::adapter::seed_batch_valid(list) { return -22; }
    let gate = kmod_fs::adapter::gate_declared(sb);
    for k in list {
        let nm: &[u8] = if k.nlen == 0 { &[] } else { unsafe { core::slice::from_raw_parts(k.name, k.nlen) } };
        let mut e = unsafe { *k.ent };
        kmod_fs::adapter::scrub_entry_with(gate, &mut e);
        s.seed_fill_ep(&vfs_server::FSCORE_HOST, dir, nm, &e, seq, ep);
    }
    0
}
#[no_mangle]
pub extern "C" fn kapi_serve_drop_inode(sb: usize, ino: u64) -> i32 { match serve_of(sb) { Some(s) => { s.drop_inode(ino); 0 } None => -19 } }
/// An entry without the token that says when the filesystem was asked: a change since then could not be told from one before, so it is
/// checked and not kept. `kapi_serve_seed_fill` keeps one.
#[no_mangle]
pub extern "C" fn kapi_serve_seed(sb: usize, dir: u64, name: *const u8, nlen: usize, ent: *const fscore::Entry) -> i32 {
    if ent.is_null() { return -22; }
    let _ = (dir, name, nlen);
    if serve_of(sb).is_some() { 0 } else { -19 }
}
/// With `seed` the answer is the seed's (nothing is asked and nothing kept, see `kapi_serve_seed`).
#[no_mangle]
pub extern "C" fn kapi_serve_iview(sb: usize, ino: u64, seed: *const fscore::Entry, attr: *mut fscore::Attr, gen: *mut u32) -> i32 {
    let Some(s) = serve_of(sb) else { return -19 };
    if !seed.is_null() {
        let mut e = unsafe { *seed };
        kmod_fs::adapter::scrub_entry(sb, &mut e);
        unsafe { *attr = e.attr; *gen = e.attr.gen; }
        return 0;
    }
    match s.iview(&vfs_server::FSCORE_HOST, ino) {
        Ok(v) => { unsafe { *attr = v.attr; *gen = v.gen; } 0 }
        Err(e) => eno(e),
    }
}
/// Cached attributes of `ino` that are still valid, without asking the filesystem (a notify must not wait on its daemon).
/// 0 and `*attr` filled, or -61 (ENODATA) when nothing valid is cached.
#[no_mangle]
pub extern "C" fn kapi_serve_iview_peek(sb: usize, ino: u64, attr: *mut fscore::Attr) -> i32 {
    let Some(s) = serve_of(sb) else { return -19 };
    match s.iview_peek(&vfs_server::FSCORE_HOST, ino) { Some(a) => { unsafe { *attr = a; } 0 } None => -61 }
}
/// The superblock id (page cache key space, `fscore::fast::key_of`) of the live mount `sb`: >= 0, or -19.
#[no_mangle]
pub extern "C" fn kapi_serve_sbid(sb: usize) -> i64 {
    match serve_of(sb).and_then(|s| s.sb_id()) { Some(i) => i as i64, None => -19 }
}
/// The first directory from number `from` on that a layer of a stacking mount (overlay) on the mount `sb` is rooted at
/// (`Serve::layer_root`), 0: none.
#[no_mangle]
pub extern "C" fn kapi_serve_layer_root(sb: usize, from: u64) -> u64 { serve_of(sb).and_then(|s| s.layer_root(from)).unwrap_or(0) }
/// Only callers with exactly these effective ids reach the mount (FUSE without allow_other).
#[no_mangle]
pub extern "C" fn kapi_serve_set_owner(sb: usize, uid: u32, gid: u32) -> i32 {
    match serve_of(sb) { Some(s) => { s.set_owner_only(uid, gid); 0 } None => -19 }
}
/// Drop the page-cache pages `[off, off+len)` of `ino` of the mount `sb` (the overlay module's own cache).
#[no_mangle]
pub extern "C" fn kapi_serve_pc_inval(sb: usize, ino: u64, off: u64, len: u64) -> i32 {
    let Some(s) = serve_of(sb) else { return -19 };
    let Some(sbid) = s.sb_id() else { return -19 };
    if let Some(key) = fscore::fast::key_of(fscore::SbId(sbid), ino) {
        mm::pagecache::invalidate_range(key, off / 4096, off.saturating_add(len).saturating_sub(1) / 4096);
    }
    0
}
/// Staged overlay mount (`mount -t overlay` with CONFIG_OVERLAY_FS=m): see `syscall::ovl_stage_*`.
#[no_mangle]
pub extern "C" fn kapi_ovl_stage_info(token: u64, out: *mut KOvlStage) -> i32 {
    #[cfg(feature = "mod-overlay-fs")]
    { if out.is_null() { return -22; } return crate::syscall::ovl_stage_info(token, unsafe { &mut *out }); }
    #[cfg(not(feature = "mod-overlay-fs"))]
    { let _ = (token, out); -38 }
}
#[no_mangle]
pub extern "C" fn kapi_ovl_stage_layer(token: u64, idx: u32, out: *mut KLayer) -> i32 {
    #[cfg(feature = "mod-overlay-fs")]
    { if out.is_null() { return -22; } return crate::syscall::ovl_stage_layer(token, idx, unsafe { &mut *out }); }
    #[cfg(not(feature = "mod-overlay-fs"))]
    { let _ = (token, idx, out); -38 }
}
#[no_mangle]
pub extern "C" fn kapi_serve_append_write(sb: usize, ino: u64, fh: u64, src: *const u8, len: usize, cx: *const fscore::Cx, n: *mut usize, off: *mut u64) -> i32 {
    let Some(s) = serve_of(sb) else { return -19 };
    match s.append_write(ino, fscore::Fh(fh), src, len, unsafe { &*cx }) {
        Ok((w, o)) => { unsafe { *n = w; *off = o; } 0 }
        Err(e) => eno(e),
    }
}
/// `Serve::write_cached` of the mount: `src` may be user memory, no module lock but the writer's own is held.
#[no_mangle]
pub extern "C" fn kapi_serve_write_cached(sb: usize, ino: u64, cx: *const fscore::Cx, old: u64, pos: u64, src: *const u8, len: usize) -> i64 {
    if cx.is_null() { return -22; }
    match serve_of(sb) { Some(s) => s.write_cached(ino, unsafe { &*cx }, old, pos, src, len) as i64, None => -19 }
}
#[no_mangle]
pub extern "C" fn kapi_serve_resize_cached(sb: usize, ino: u64, old: u64, new: u64) -> i32 {
    match serve_of(sb) { Some(s) => { s.resize_cached(ino, old, new); 0 } None => -19 }
}
/// A write's set-id kill plus the chattr gate: `append` = the write lands at EOF (O_APPEND description).
#[no_mangle]
pub extern "C" fn kapi_serve_kill_priv_at_w(sb: usize, ino: u64, cred: *const xattr::Cred, cx: *const fscore::Cx, now_ns: u64, append: u32, pos: u64) -> i32 {
    let Some(s) = serve_of(sb) else { return -19 };
    match s.kill_priv_at_w(ino, unsafe { &*cred }, unsafe { &*cx }, now_ns, append != 0, pos) { Ok(()) => 0, Err(e) => eno(e) }
}
#[no_mangle]
pub extern "C" fn kapi_serve_kill_priv_at(sb: usize, ino: u64, cred: *const xattr::Cred, cx: *const fscore::Cx, now_ns: u64) -> i32 {
    let Some(s) = serve_of(sb) else { return -19 };
    match s.kill_priv_at(ino, unsafe { &*cred }, unsafe { &*cx }, now_ns) { Ok(()) => 0, Err(e) => eno(e) }
}

// ── character devices ────────────────────────────────────────────────────────────────────────

struct Chr {
    handle: i64,
    owner: KmodId,
    port: u32,
    path: &'static str,
    ops: KChrOps,
    ctx: usize,
    /// None = built into the kernel (CONFIG_x=y): called directly.
    gate: Option<Arc<crate::kmod::gate::Gate>>,
    /// Hidden from /dev (device unplugged) but kept until its open descriptions close.
    hidden: AtomicBool,
    /// Open file descriptions (kernel `open_id`s) whose module state is live; the module cannot unload while non-empty.
    open: spin::Mutex<Vec<u32>>,
}
unsafe impl Send for Chr {}
unsafe impl Sync for Chr {}

static CHRS: spin::Mutex<Vec<Arc<Chr>>> = spin::Mutex::new(Vec::new());
static CHR_NEXT: AtomicU64 = AtomicU64::new(1);

fn arg(m: &ipc::Message, n: usize) -> u64 { u64::from_le_bytes(m.data[n * 8..n * 8 + 8].try_into().unwrap()) }
fn reply(v: i64) -> ipc::Message { let mut m = ipc::Message::empty(); m.data[0..8].copy_from_slice(&(v as u64).to_le_bytes()); m }

fn chr_handle(msg: &ipc::Message, _caller: u32, port: u32) -> ipc::Message {
    let Some(c) = CHRS.lock().iter().find(|c| c.port == port).cloned() else { return reply(-19) };
    let open_id = arg(msg, 4) as u32;
    let pid = arg(msg, 3) as u32;
    let is_open = |c: &Chr| c.open.lock().contains(&open_id);
    match msg.tag {
        vfs_server::VFS_OPEN => {
            if is_open(&c) { return reply(0); }
            let run = |f: &dyn Fn() -> i32| -> Option<i32> { match &c.gate { Some(g) => g.call(crate::kmod::gate::Class::Upper, f), None => Some(f()) } };
            let r = run(&|| {
                // The id is listed before the module sees it: the busy check cannot miss an open in flight.
                c.open.lock().push(open_id);
                let r = match c.ops.open { Some(f) => f(c.ctx, open_id, pid), None => 0 };
                if r != 0 { c.open.lock().retain(|x| *x != open_id); }
                r
            });
            reply(r.map_or(-19, |r| r as i64))
        }
        vfs_server::VFS_READ => {
            if !is_open(&c) { return reply(-19); }
            match c.ops.read { Some(f) => reply(f(c.ctx, open_id, arg(msg, 1) as usize as *mut u8, arg(msg, 2) as usize)), None => reply(-22) }
        }
        vfs_server::VFS_WRITE => {
            if !is_open(&c) { return reply(-19); }
            match c.ops.write { Some(f) => reply(f(c.ctx, open_id, arg(msg, 1) as usize as *const u8, arg(msg, 2) as usize, pid)), None => reply(-22) }
        }
        vfs_server::VFS_IOCTL => {
            if !is_open(&c) { return reply(-19); }
            match c.ops.ioctl { Some(f) => reply(f(c.ctx, open_id, arg(msg, 1) as u32, arg(msg, 2) as usize, pid)), None => reply(-25) }
        }
        vfs_server::VFS_POLL => {
            let mut m = ipc::Message::empty();
            let (mut ev, mut seq) = (8u64, 0u64);
            if is_open(&c) {
                ev = 5; // POLLIN | POLLOUT for a device that does not say
                if let Some(f) = c.ops.poll { let mut s = 0u64; ev = f(c.ctx, open_id, &mut s) as u64; seq = s; }
            }
            m.data[0..8].copy_from_slice(&ev.to_le_bytes());
            m.data[8..16].copy_from_slice(&seq.to_le_bytes());
            if c.ops.flags & CHR_KEYED_POLL != 0 && open_id != 0 {
                // A keyed answer: the parked poller is woken by `kapi_chrdev_wake(open_id)`, not by every wake.
                let key = sched::poll_key(sched::poll_class::CHRDEV, open_id);
                m.data[24..32].copy_from_slice(&sched::poll_key_bit(key).to_le_bytes());
                m.data[32] = 1;
                sched::poll_reply_put_keys(&mut m.data, &[key]);
            }
            m
        }
        vfs_server::VFS_CLOSE => {
            let oid = arg(msg, 1) as u32;
            if c.open.lock().contains(&oid) {
                // close first, unlist after: the module stays pinned until its own close returned
                if let Some(f) = c.ops.close { f(c.ctx, oid); }
                c.open.lock().retain(|x| *x != oid);
            }
            reply(0)
        }
        _ => reply(-25),
    }
}

fn chr_busy(c: &Chr) -> bool { !c.open.lock().is_empty() }

/// Serve `/dev/<name>` as character device `major:minor`. Returns a handle (> 0) or -errno.
#[no_mangle]
pub extern "C" fn kapi_chrdev_register(owner: KmodId, major: u32, minor: u32, name: *const u8, nlen: usize, ops: *const KChrOps, ctx: usize) -> i64 {
    if ops.is_null() || name.is_null() || nlen == 0 || nlen > 31 || (unsafe { (*ops).size } as usize) < core::mem::size_of::<KChrOps>() { return -22; }
    let nm = unsafe { core::slice::from_raw_parts(name, nlen) };
    if !nm.iter().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == b'_' || *c == b'-' || *c == b'/') { return -22; }
    // "a/b/c" nests under /dev; no empty component, so no leading, trailing or doubled '/'.
    if nm.split(|c| *c == b'/').any(|p| p.is_empty()) { return -22; }
    let owner = crate::kmod::gate::owner(owner);
    // Owner 0 = code built into the kernel (CONFIG_x=y): no gate, called directly.
    let gate = if owner.0 == 0 { None } else { match crate::kmod::gate::get(owner) { Some(g) => Some(g), None => return -19 } };
    let path: &'static str = Box::leak(alloc::format!("/dev/{}", core::str::from_utf8(nm).unwrap()).into_boxed_str());
    if CHRS.lock().iter().any(|c| c.path == path) { return -17; }
    let Some(port) = ipc::port::create(0) else { return -12 };
    let handle = CHR_NEXT.fetch_add(1, Ordering::Relaxed) as i64;
    let c = Arc::new(Chr { handle, owner, port, path, ops: unsafe { *ops }, ctx, gate, hidden: AtomicBool::new(false), open: spin::Mutex::new(Vec::new()) });
    CHRS.lock().push(c);
    ipc::port::register_kernel_handler(port, chr_handle);
    vfs_server::register_device_notify_open(path, port, 0, major, minor);
    if owner.0 != 0 { crate::kmod::registry::note_registration(owner, RegKind::CHRDEV, handle as u64); }
    crate::kmod::log(&alloc::format!("[kmod] chrdev {} {}:{} registered (handle {}) owner {}\n", path, major, minor, handle, owner.0));
    handle
}

/// -16 (EBUSY) while an open file description of the device is live, -2 unknown handle.
#[no_mangle]
pub extern "C" fn kapi_chrdev_unregister(handle: i64) -> i32 {
    let c = {
        let g = CHRS.lock();
        let Some(c) = g.iter().find(|c| c.handle == handle).cloned() else { return -2 };
        if chr_busy(&c) { return -16; }
        c
    };
    chrdev_take(&c);
    if c.owner.0 != 0 { crate::kmod::registry::drop_registration(c.owner, RegKind::CHRDEV, handle as u64); }
    0
}

/// Take the node out of /dev while its open descriptions live on (a hot-unplugged device): later opens fail
/// with ENOENT; the module unregisters at the last close. 0, -2 unknown handle.
#[no_mangle]
pub extern "C" fn kapi_chrdev_hide(handle: i64) -> i32 {
    let Some(c) = CHRS.lock().iter().find(|c| c.handle == handle).cloned() else { return -2 };
    if !c.hidden.swap(true, Ordering::AcqRel) { vfs_server::unregister_device(c.port, 0); }
    0
}

/// Wake the pollers of open `open_id` of a keyed-poll device.
#[no_mangle]
pub extern "C" fn kapi_chrdev_wake(open_id: u32) {
    sched::wake_poll_key(sched::poll_key(sched::poll_class::CHRDEV, open_id));
}

fn chrdev_take(c: &Chr) {
    CHRS.lock().retain(|x| x.handle != c.handle);
    if !c.hidden.load(Ordering::Acquire) { vfs_server::unregister_device(c.port, 0); }
    ipc::port::close(c.port);
}

pub fn chrdev_busy(handle: u64) -> bool { CHRS.lock().iter().find(|c| c.handle == handle as i64).map_or(false, |c| chr_busy(c)) }

/// Failed init / forced release: take the device back (open files are gone with the module's refusal to unload).
pub fn chrdev_release(handle: u64) -> bool {
    let c = CHRS.lock().iter().find(|c| c.handle == handle as i64).cloned();
    match c { Some(c) => { if chr_busy(&c) { return false; } chrdev_take(&c); true } None => true }
}

/// Descriptors that a mount through the mount API has taken (FSCONFIG_SET_FD): the thread that mounts, the number, the open file.
static MOUNT_FDS: spin::Mutex<Vec<(u32, i32, vfs_server::VnodeKind)>> = spin::Mutex::new(Vec::new());

/// While this lives, [`kapi_fd_chrdev`] in this thread finds the open file that the mount has taken for its `fd` option, whatever the
/// number means in the table of descriptors by now. The caller of the mount holds a reference on the file.
pub struct MountFd(u32);
impl MountFd {
    pub fn new(fd: i32, k: vfs_server::VnodeKind) -> MountFd {
        let me = sched::current_pid();
        MOUNT_FDS.lock().push((me, fd, k));
        MountFd(me)
    }
}
impl Drop for MountFd {
    fn drop(&mut self) {
        let mut g = MOUNT_FDS.lock();
        if let Some(i) = g.iter().rposition(|e| e.0 == self.0) { g.remove(i); }
    }
}

/// Descriptor `fd` of the calling task (or of the mount it makes, [`MountFd`]) as an open file description of device `handle`.
#[no_mangle]
pub extern "C" fn kapi_fd_chrdev(fd: i32, handle: i64, out: *mut KChrFd) -> i32 {
    if out.is_null() { return -22; }
    if fd < 0 { return -9; }
    let Some(c) = CHRS.lock().iter().find(|c| c.handle == handle).cloned() else { return -19 };
    let me = sched::current_pid();
    let taken = MOUNT_FDS.lock().iter().rev().find(|e| e.0 == me && e.1 == fd).map(|e| e.2);
    match taken.or_else(|| vfs_server::vfs_get_node_kind(me, fd as usize)) {
        Some(vfs_server::VnodeKind::DynamicDevice { port, dev_id, open_id }) if port == c.port && dev_id == 0 && c.open.lock().contains(&open_id) => {
            unsafe { *out = KChrFd { open_id, _pad: 0, ctx: c.ctx }; }
            0
        }
        Some(vfs_server::VnodeKind::DynamicDevice { .. }) => -22,
        _ => -9,
    }
}
