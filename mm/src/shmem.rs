//! Shared anonymous memory objects — the kernel's stand-in for the Linux
//! shmem file behind `mmap(MAP_SHARED | MAP_ANONYMOUS)` and `MAP_SHARED` of
//! `/dev/zero`.
//!
//! A shared anonymous mapping must stay ONE memory across `fork()`: a page
//! either side touches for the first time *after* the fork has to be the page
//! the other side sees. Per-VMA demand paging cannot give that — each address
//! space would fault its own zero page — so every such VMA names a [`ShmObj`]
//! (an `Arc`, cloned by fork and by VMA splits) and resolves absent pages
//! through it: the object allocates a page's frame once, and every mapping of
//! that page, in every process, maps the same frame.
//!
//! Ownership is plain `pageref` counting. The object holds one reference per
//! frame it has allocated; each VMA that maps the frame holds one more (taken
//! by [`ShmObj::get_or_alloc`], released by munmap / exit / MADV_DONTNEED
//! exactly like any other lazy page). A frame is freed when the last of those
//! goes: the object's own references go when the last VMA naming the object
//! drops its `Arc` (munmap of the last mapping, exit or execve of the last
//! process). Until then the object keeps every page it ever allocated, even
//! ones no VMA maps any more — Linux's shmem does the same, which is what
//! makes `MADV_DONTNEED` on shared anonymous memory a zap-and-refault that
//! returns the same data rather than zeros.
//!
//! A System V shared memory segment is such an object too, with a fixed size and
//! a [`Sysv`] record: every VMA holds a [`ShmMap`], whose clones and drops are
//! the attaches and detaches the segment counts (Linux `shm_open`/`shm_close`,
//! one per VMA, so a split counts as well).
//!
//! Lock order: address-space `busy` → object lock → `pageref` table.

extern crate alloc;
use alloc::sync::Arc;
use core::sync::atomic::{AtomicBool, AtomicI32, AtomicI64, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use spin::Mutex;

use crate::buddy::PAGE_SIZE;
use crate::pagevec::PageVec;

/// Live objects, and frames they hold (`Shmem:` in `/proc/meminfo`).
static LIVE_OBJS: AtomicUsize = AtomicUsize::new(0);
static LIVE_PAGES: AtomicUsize = AtomicUsize::new(0);

/// `mm.shmmax_mb=`: the most shared memory (these objects and [`OTHER`]) there may be, in pages. 0: no limit of its own.
static LIMIT: AtomicUsize = AtomicUsize::new(0);
/// Pages of memfds and of the built-in tmpfs (the VFS pool and the memfs instances that replace it), counted here by their owner. Mounted tmpfs has a limit of its own (`size=`).
pub static OTHER: AtomicUsize = AtomicUsize::new(0);
pub fn set_limit(pages: usize) { LIMIT.store(pages, Ordering::Relaxed); }
/// Would `n` more pages of shared memory pass the limit? Several CPUs may pass it by a page each.
#[inline]
pub fn over_limit(n: usize) -> bool {
    n > room()
}
/// Pages of shared memory that may still be added before the limit (`usize::MAX`: no limit).
#[inline]
pub fn room() -> usize {
    match LIMIT.load(Ordering::Relaxed) {
        0 => usize::MAX,
        max => max.saturating_sub(LIVE_PAGES.load(Ordering::Relaxed)).saturating_sub(OTHER.load(Ordering::Relaxed)),
    }
}

/// Live shared anonymous objects.
pub fn objects() -> usize { LIVE_OBJS.load(Ordering::Relaxed) }
/// Frames held by live shared anonymous objects.
pub fn pages() -> usize { LIVE_PAGES.load(Ordering::Relaxed) }

/// What a System V segment records about its mappings.
pub struct Sysv {
    pub key: i32,
    /// The segment's identifier (`shmid`), set once before anybody can attach it.
    pub id: AtomicI32,
    nattch: AtomicU32,
    /// Process of the last attach or detach, and the seconds since the epoch of each (0: never).
    lpid: AtomicU32,
    atime: AtomicI64,
    dtime: AtomicI64,
}

impl Sysv {
    pub fn nattch(&self) -> u32 { self.nattch.load(Ordering::Acquire) }
    pub fn lpid(&self) -> u32 { self.lpid.load(Ordering::Relaxed) }
    pub fn atime(&self) -> i64 { self.atime.load(Ordering::Relaxed) }
    pub fn dtime(&self) -> i64 { self.dtime.load(Ordering::Relaxed) }
}

/// `fn() -> (seconds since the epoch, thread group id of the caller or 0)`, from the kernel: takes no lock.
static STAMP_HOOK: AtomicUsize = AtomicUsize::new(0);
pub fn set_stamp_hook(f: fn() -> (i64, u32)) { STAMP_HOOK.store(f as usize, Ordering::Release); }
fn stamp(s: &Sysv, when: &AtomicI64) {
    let f = STAMP_HOOK.load(Ordering::Acquire);
    if f == 0 { return; }
    // SAFETY: only `set_stamp_hook` stores here, always a `fn() -> (i64, u32)`.
    let f: fn() -> (i64, u32) = unsafe { core::mem::transmute(f) };
    let (now, tgid) = f();
    when.store(now, Ordering::Relaxed);
    if tgid != 0 { s.lpid.store(tgid, Ordering::Relaxed); }
}

/// Set when a System V segment's memory has gone: its table entry, if there still is one, can be removed.
static SYSV_GONE: AtomicBool = AtomicBool::new(false);
pub fn take_sysv_gone() -> bool { SYSV_GONE.load(Ordering::Relaxed) && SYSV_GONE.swap(false, Ordering::AcqRel) }

/// One shared anonymous memory object: page offset → frame. Sparse, so a
/// large reservation that is mostly untouched costs nothing.
pub struct ShmObj {
    /// Never used again for another object, unlike the address of this one.
    pub id: u64,
    pages: Mutex<PageVec>,
    /// Frames in `pages`.
    held: AtomicUsize,
    /// Size in pages; an access behind it is SIGBUS. `usize::MAX`: as large as its mappings.
    limit: usize,
    sysv: Option<Sysv>,
}

fn next_id() -> u64 {
    static NEXT_ID: AtomicU64 = AtomicU64::new(1);
    NEXT_ID.fetch_add(1, Ordering::Relaxed)
}

impl ShmObj {
    pub fn new() -> Arc<ShmObj> {
        LIVE_OBJS.fetch_add(1, Ordering::Relaxed);
        Arc::new(ShmObj { id: next_id(), pages: Mutex::new(PageVec::new()), held: AtomicUsize::new(0), limit: usize::MAX, sysv: None })
    }

    /// The memory of a System V segment of `pages` pages; nothing is allocated for them yet. None: no memory for the object.
    pub fn try_new_sysv(key: i32, pages: usize) -> Option<Arc<ShmObj>> {
        let sysv = Sysv { key, id: AtomicI32::new(-1), nattch: AtomicU32::new(0), lpid: AtomicU32::new(0),
                          atime: AtomicI64::new(0), dtime: AtomicI64::new(0) };
        // Counted first: `try_new` drops the object when there is no memory for it.
        LIVE_OBJS.fetch_add(1, Ordering::Relaxed);
        Arc::try_new(ShmObj { id: next_id(), pages: Mutex::new(PageVec::new()), held: AtomicUsize::new(0), limit: pages, sysv: Some(sysv) }).ok()
    }

    pub fn sysv(&self) -> Option<&Sysv> { self.sysv.as_ref() }

    /// Is page `pgoff` inside the object?
    pub fn covers(&self, pgoff: usize) -> bool { pgoff < self.limit }

    /// The frame of page `pgoff`, allocated (zeroed) on first use, with one
    /// new reference taken for the caller's mapping. None on out-of-memory.
    pub fn get_or_alloc(&self, pgoff: usize) -> Option<usize> {
        let mut pages = self.pages.lock();
        let phys = match pages.get(pgoff).copied().unwrap_or(0) {
            0 => {
                if !pages.try_prepare(pgoff, pgoff + 1) { return None; }
                if over_limit(1) { return None; }
                let f = crate::memcg::alloc_kind(crate::memcg::SHMEM, 0, || crate::buddy::alloc_user(0))?;
                unsafe { (crate::phys_to_virt(f) as *mut u8).write_bytes(0, PAGE_SIZE); }
                pages[pgoff] = f;
                self.held.fetch_add(1, Ordering::Relaxed);
                LIVE_PAGES.fetch_add(1, Ordering::Relaxed);
                f
            }
            f => f,
        };
        // Under the object lock, so the reference is in place before any
        // other mapper can observe the frame.
        crate::pageref::inc(phys);
        Some(phys)
    }

    /// Give back the object's pages `[from, to)`, a bounded part in each call: `Some(page)`, go on there. A mapping keeps the
    /// frame it has until the caller takes it away (`AddressSpace::zap_shm`, after the last call here), a later touch gets a new one.
    pub fn punch(&self, from: usize, to: usize) -> Option<usize> {
        let mut n = 0;
        let next = self.pages.lock().take_range(from, to, crate::vmm::WALK_BUDGET, |_, phys| { crate::pageref::unref_or_free(phys, 0); n += 1; });
        self.held.fetch_sub(n, Ordering::Relaxed);
        LIVE_PAGES.fetch_sub(n, Ordering::Relaxed);
        next
    }

    /// Frames the object holds.
    pub fn resident(&self) -> usize { self.held.load(Ordering::Relaxed) }
}

impl Drop for ShmObj {
    fn drop(&mut self) {
        let pages = core::mem::take(self.pages.get_mut());
        LIVE_PAGES.fetch_sub(*self.held.get_mut(), Ordering::Relaxed);
        for (_, phys) in pages.present() { crate::pageref::unref_or_free(phys, 0); }
        LIVE_OBJS.fetch_sub(1, Ordering::Relaxed);
        if self.sysv.is_some() { SYSV_GONE.store(true, Ordering::Release); }
    }
}

/// A mapping's hold on its object. For a System V segment it is one attach.
pub struct ShmMap(Arc<ShmObj>);

impl ShmMap {
    pub fn new(obj: Arc<ShmObj>) -> ShmMap {
        if let Some(s) = obj.sysv.as_ref() {
            s.nattch.fetch_add(1, Ordering::AcqRel);
            stamp(s, &s.atime);
        }
        ShmMap(obj)
    }
}

impl core::ops::Deref for ShmMap {
    type Target = Arc<ShmObj>;
    fn deref(&self) -> &Arc<ShmObj> { &self.0 }
}

impl Clone for ShmMap {
    fn clone(&self) -> ShmMap { ShmMap::new(self.0.clone()) }
}

impl Drop for ShmMap {
    fn drop(&mut self) {
        if let Some(s) = self.0.sysv.as_ref() {
            stamp(s, &s.dtime);
            s.nattch.fetch_sub(1, Ordering::AcqRel);
        }
    }
}
