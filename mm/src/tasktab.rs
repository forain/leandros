//! The task-table window: per-slot kernel arrays that grow with the number of
//! task slots in use instead of being sized for the ceiling (lane tasktab).
//!
//! One 1 GiB sub-range of the KVA window, just below the kstack reserve, is
//! reserved (never handed out by `kva`). Every per-slot array owns a fixed
//! `STRIDE`-byte sub-range of it, indexed by `IDX`. [`TaskArray`] compiles an
//! index to `BASE + IDX*STRIDE + i*size_of::<T>()`: a constant base plus a
//! scaled index, the same code as a `static [T; N]`, with no extra load.
//!
//! Invariants:
//!
//! * T1 `CAP` is a multiple of `CHUNK` (a multiple of 64, so bitmap words
//!   align), only ever grows, and is published with `Release` after every
//!   registered array has its pages for `[0, CAP)` mapped and zeroed. Pages are
//!   never unmapped, so a published slot's address stays valid and fixed.
//! * T2 an array's empty value is all-zero bytes (fresh pages are zeroed).
//! * T3 `grow` runs in task context under `GROW`, never under RUN_QUEUE.
//!   non-present to present needs no TLB flush on either architecture.
//! * T4 the window's PML4 entry exists before the first user PML4 is copied:
//!   it lies inside the KVA window whose entry `kva::init` creates.
//! * T5 an index taken from a published slot (CURRENT_SLOT, `Task::slot`, a
//!   bitmap bit) is `< CAP`; indexing at or above `CAP` (but below the array
//!   bound `N`) faults, and the fault handler names the window.
//! * T6 a failed grow leaves `CAP` unchanged and returns every page it mapped.

extern crate alloc;
use alloc::vec::Vec;
use core::marker::PhantomData;
use core::ops::Index;
use core::sync::atomic::{AtomicUsize, Ordering::*};
use spin::Mutex;
use crate::kva::{KVA_BASE, KVA_SIZE, KSTACK_RESERVE};
use crate::paging::PageFlags;

const PAGE: usize = 4096;
/// Length of the reserved window.
pub const SIZE: usize = 1 << 30;
pub const BASE: usize = KVA_BASE + KVA_SIZE - KSTACK_RESERVE - SIZE;
/// VA given to each array (enough for 65536 slots of up to 512 B).
pub const STRIDE: usize = 32 << 20;
pub const NARR: usize = SIZE / STRIDE;
/// Hard ceiling in slots the VA stride supports.
pub const CAP_MAX: usize = 65536;
/// Slots mapped per grow step (a multiple of 64).
pub const CHUNK: usize = 512;
const _: () = assert!(CHUNK % 64 == 0 && CAP_MAX % CHUNK == 0);

/// The `IDX` of every array, in one place: two arrays with one index would share
/// their memory. A new array takes a name here, never a bare number; the
/// check below refuses a number that is used twice.
pub mod idx {
    macro_rules! indexes {
        ($($(#[$a:meta])* $name:ident = $n:expr),* $(,)?) => {
            $($(#[$a])* pub const $name: usize = $n;)*
            const ALL: &[usize] = &[$($n),*];
        };
    }
    indexes! {
        SCHED = 0,
        FSCTX = 1,
        SLOT_PPID = 2,
        RESTART_NR = 3,
        RESTART_A0 = 4,
        LAST_PULL = 5,
        /// Kept for the per-task cells of `sched::held`.
        HELD = 6,
        LINKS = 7,
    }
    const _: () = {
        let mut i = 0;
        while i < ALL.len() {
            assert!(ALL[i] < super::NARR, "tasktab: index beyond the window");
            let mut j = 0;
            while j < i { assert!(ALL[i] != ALL[j], "tasktab: two arrays with the same index"); j += 1; }
            i += 1;
        }
    };
}

static CAP: AtomicUsize = AtomicUsize::new(0);
static ELEM: [AtomicUsize; NARR] = [const { AtomicUsize::new(0) }; NARR];
static GROW: Mutex<()> = Mutex::new(());
static GROWS: AtomicUsize = AtomicUsize::new(0);
static GROW_FAILS: AtomicUsize = AtomicUsize::new(0);
/// Fault injection (cmdline `tasktab.failgrow=N`): the next N grow attempts
/// fail on their second page allocation, so the rollback has pages to undo.
pub static INJECT_FAIL: AtomicUsize = AtomicUsize::new(0);

/// A per-slot array living in the window. `IDX` picks the sub-range, `N` is
/// the bound an index must stay under (the old array length).
pub struct TaskArray<T, const IDX: usize, const N: usize>(PhantomData<T>);

// SAFETY: it only hands out `&T`; T must be Sync for that to be shared.
unsafe impl<T: Sync, const IDX: usize, const N: usize> Sync for TaskArray<T, IDX, N> {}

impl<T, const IDX: usize, const N: usize> TaskArray<T, IDX, N> {
    pub const fn new() -> Self { Self(PhantomData) }
    const CHECK: () = {
        assert!(IDX < NARR);
        assert!(N <= CAP_MAX);
        assert!(N * core::mem::size_of::<T>() <= STRIDE);
        assert!(core::mem::align_of::<T>() <= PAGE);
    };
    /// Record this array's element size so `grow` maps it. Call once from
    /// the owner's init, before [`init`].
    pub fn register(&self) {
        let () = Self::CHECK;
        let sz = core::mem::size_of::<T>();
        let old = ELEM[IDX].swap(sz, AcqRel);
        assert!(old == 0 || old == sz, "tasktab: array {} registered twice with different sizes", IDX);
    }
}

impl<T, const IDX: usize, const N: usize> Index<usize> for TaskArray<T, IDX, N> {
    type Output = T;
    #[inline(always)]
    fn index(&self, i: usize) -> &T {
        let () = Self::CHECK;
        if i >= N { index_oob(i, N); }
        // SAFETY: the window is reserved; the page behind slot `i` is mapped
        // when `i < CAP` (T1/T5). Bit-zero is a valid T (T2).
        unsafe { &*((BASE + IDX * STRIDE + i * core::mem::size_of::<T>()) as *const T) }
    }
}

#[cold]
#[inline(never)]
fn index_oob(i: usize, n: usize) -> ! { panic!("tasktab index {} out of bounds ({})", i, n) }

/// Slots currently mapped in every array.
#[inline]
pub fn cap() -> usize { CAP.load(Acquire) }
pub fn grows() -> usize { GROWS.load(Relaxed) }
pub fn grow_fails() -> usize { GROW_FAILS.load(Relaxed) }

#[inline]
pub fn in_window(va: usize) -> bool { va >= BASE && va < BASE + SIZE }

/// Map the first `CHUNK` slots of every registered array. Call once, after
/// `kva::init`, before the first task is created.
pub fn init() -> bool {
    let _g = GROW.lock();
    if CAP.load(Acquire) != 0 { return true; }
    map_range(0, CHUNK) && { CAP.store(CHUNK, Release); true }
}

/// Make sure `n` slots are mapped. False: out of memory or `n > CAP_MAX`.
/// Task context only; never call with RUN_QUEUE held.
pub fn ensure(n: usize) -> bool {
    if n <= CAP.load(Acquire) { return true; }
    if n > CAP_MAX { return false; }
    let _g = GROW.lock();
    loop {
        let cap = CAP.load(Acquire);
        if n <= cap { return true; }
        if cap == 0 { return false; } // before `init`: no array is registered, nothing would be mapped
        let new = cap + CHUNK;
        if !map_range(cap, new) { GROW_FAILS.fetch_add(1, Relaxed); return false; }
        // Pages are in the page tables: order the PTE stores before the
        // capacity a CPU on another core will trust (T1).
        #[cfg(target_arch = "aarch64")]
        unsafe { core::arch::asm!("dsb ishst", options(nostack)); }
        CAP.store(new, Release);
        GROWS.fetch_add(1, Relaxed);
    }
}

/// Map and zero the pages covering slots `[old, new)` of every array.
fn map_range(old: usize, new: usize) -> bool {
    let root = crate::paging::get_kernel_root();
    let flags = PageFlags::PRESENT | PageFlags::WRITABLE;
    let mut done: Vec<(usize, usize)> = Vec::new();
    let mut nalloc = 0usize;
    for a in 0..NARR {
        let sz = ELEM[a].load(Acquire);
        if sz == 0 { continue; }
        let first = (old * sz + PAGE - 1) / PAGE;
        let last = (new * sz + PAGE - 1) / PAGE;
        for pg in first..last {
            let va = BASE + a * STRIDE + pg * PAGE;
            nalloc += 1;
            let inject = old != 0 && nalloc == 2 && INJECT_FAIL.load(Relaxed) != 0
                && INJECT_FAIL.fetch_sub(1, Relaxed) != 0;
            let ok = match if inject { None } else { crate::buddy::alloc(0) } {
                Some(phys) => {
                    if done.try_reserve(1).is_err() { crate::buddy::free(phys, 0); false }
                    else if unsafe { crate::paging::map_page(root, va, phys, flags) } {
                        unsafe { (va as *mut u8).write_bytes(0, PAGE); }
                        done.push((va, phys));
                        true
                    } else { crate::buddy::free(phys, 0); false }
                }
                None => false,
            };
            if !ok {
                // Nothing was published, but another CPU can still hold a stale
                // TLB entry (a speculative walk, or a stray read through a
                // task-table pointer): the frames must not be reused until
                // every CPU has dropped the translation.
                for &(v, _) in &done {
                    unsafe { crate::paging::unmap_page(root, v); }
                    crate::paging::tlb_flush_local_page(v);
                }
                let mut t = crate::paging::tlb_shootdown_kernel_start();
                if crate::paging::flush_wait(&mut t) {
                    for &(_, p) in &done { crate::buddy::free(p, 0); }
                } else {
                    // A CPU missed the bounded wait: kva frees them once it has acknowledged.
                    crate::kva::park_frames(t, done.iter().map(|&(_, p)| (p, 0)).collect());
                }
                return false;
            }
        }
    }
    true
}
