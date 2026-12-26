//! Shrinker registry (lane colddrop): one place where `drop_caches` and a shortage of memory reach every
//! reclaimable cache, in a fixed top-down order: dentry/inode (0), page cache (1), fs metadata (2), block layer (3).
use core::sync::atomic::{AtomicU64, AtomicUsize, Ordering::Relaxed};
use spin::Mutex;

pub const DROP_PAGECACHE: u32 = 1;
pub const DROP_SLAB: u32 = 2;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Reason { DropCaches, Pressure }

pub struct ShrinkCtl { pub level: u32, pub want: usize, pub reason: Reason }

#[derive(Default, Clone, Copy)]
pub struct ShrinkStat { pub freed_pages: usize, pub objs: usize, pub kept: usize }

pub trait Shrinker: Sync {
    fn name(&self) -> &'static str;
    fn levels(&self) -> u32;
    fn order(&self) -> u8;
    /// Reclaimable pages now (proportional scan under pressure).
    fn count(&self) -> usize;
    /// Normal (sleepable) context; must not drop dirty or pinned objects.
    fn scan(&self, c: &ShrinkCtl) -> ShrinkStat;
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub struct ShrinkId(usize);

struct Slot {
    id: usize,
    s: &'static dyn Shrinker,
    calls: u64, objs: u64, freed: u64, kept: u64, last_level: u32, last_ns: u64,
}

const MAXS: usize = 12;
static REG: Mutex<[Option<Slot>; MAXS]> = Mutex::new([const { None }; MAXS]);
static NEXT_ID: AtomicUsize = AtomicUsize::new(1);
static DROP_PAGECACHE_N: AtomicU64 = AtomicU64::new(0);
static DROP_SLAB_N: AtomicU64 = AtomicU64::new(0);
static PRESSURE_N: AtomicU64 = AtomicU64::new(0);
/// `mm.kshrink=1`: the shrinkers run when memory stays short, too (off by default).
pub static PRESSURE_ON: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);

/// None when the table is full: `s` is not called then.
#[must_use]
pub fn register(s: &'static dyn Shrinker) -> Option<ShrinkId> {
    let mut g = REG.lock();
    let e = g.iter_mut().find(|e| e.is_none())?;
    let id = NEXT_ID.fetch_add(1, Relaxed);
    *e = Some(Slot { id, s, calls: 0, objs: 0, freed: 0, kept: 0, last_level: 0, last_ns: 0 });
    Some(ShrinkId(id))
}
/// Register `s`, which stays for good, unless `done` says that it is. When the table is full the next call tries again.
pub fn register_once(done: &core::sync::atomic::AtomicBool, s: &'static dyn Shrinker) {
    if !done.swap(true, Relaxed) && register(s).is_none() { done.store(false, Relaxed); }
}

pub fn unregister(id: ShrinkId) { for e in REG.lock().iter_mut() { if e.as_ref().map_or(false, |x| x.id == id.0) { *e = None; } } }

/// Run every shrinker serving a bit of `level`, in `order()`. Totals are returned.
pub fn shrink_all(level: u32, reason: Reason, want: usize) -> ShrinkStat {
    if reason == Reason::DropCaches {
        if level & DROP_PAGECACHE != 0 { DROP_PAGECACHE_N.fetch_add(1, Relaxed); }
        if level & DROP_SLAB != 0 { DROP_SLAB_N.fetch_add(1, Relaxed); }
    } else { PRESSURE_N.fetch_add(1, Relaxed); }
    let mut list: [Option<(usize, &'static dyn Shrinker)>; MAXS] = [None; MAXS];
    let mut n = 0;
    for x in REG.lock().iter().flatten() { list[n] = Some((x.id, x.s)); n += 1; }
    // Fixed top-down order (insertion sort by order(), stable).
    for i in 1..n { let mut j = i; while j > 0 && list[j - 1].unwrap().1.order() > list[j].unwrap().1.order() { list.swap(j - 1, j); j -= 1; } }
    let mut tot = ShrinkStat::default();
    for (id, s) in list.iter().flatten().copied() {
        let lv = level & s.levels();
        if lv == 0 { continue; }
        let t0 = crate::paging::tlbstat::now_ns();
        let st = s.scan(&ShrinkCtl { level: lv, want, reason });
        let dt = crate::paging::tlbstat::now_ns().wrapping_sub(t0);
        tot.freed_pages += st.freed_pages; tot.objs += st.objs; tot.kept += st.kept;
        if let Some(x) = REG.lock().iter_mut().flatten().find(|x| x.id == id) {
            x.calls += 1; x.objs += st.objs as u64; x.freed += st.freed_pages as u64; x.kept += st.kept as u64;
            x.last_level = lv; x.last_ns = dt;
        }
    }
    tot
}

pub fn drop_pagecache_count() -> u64 { DROP_PAGECACHE_N.load(Relaxed) }
pub fn drop_slab_count() -> u64 { DROP_SLAB_N.load(Relaxed) }

/// `/proc/leandros_shrink`: a header with the drop counters and the runs because memory was short, then one line per shrinker
/// `name order calls objs freed_pages kept last_level last_ns`.
pub fn render(out: &mut dyn core::fmt::Write) {
    let _ = writeln!(out, "drop_pagecache {} drop_slab {} pressure {}", drop_pagecache_count(), drop_slab_count(), PRESSURE_N.load(Relaxed));
    for x in REG.lock().iter().flatten() {
        let _ = writeln!(out, "{} {} {} {} {} {} {} {}", x.s.name(), x.s.order(), x.calls, x.objs, x.freed, x.kept, x.last_level, x.last_ns);
    }
}

struct PageCacheShrinker;
impl Shrinker for PageCacheShrinker {
    fn name(&self) -> &'static str { "pagecache" }
    fn levels(&self) -> u32 { DROP_PAGECACHE }
    fn order(&self) -> u8 { 1 }
    fn count(&self) -> usize { crate::pagecache::cached_pages() }
    fn scan(&self, c: &ShrinkCtl) -> ShrinkStat {
        let before = crate::pagecache::cached_pages();
        let n = crate::pagecache::reclaim_pages(c.want.min(usize::MAX / 4));
        let after = crate::pagecache::cached_pages();
        ShrinkStat { freed_pages: n, objs: n, kept: after.min(before) }
    }
}
static PAGECACHE_SHRINKER: PageCacheShrinker = PageCacheShrinker;
static PC_INIT: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);
/// Register the built-in page-cache shrinker (idempotent).
pub fn init() { register_once(&PC_INIT, &PAGECACHE_SHRINKER); }
