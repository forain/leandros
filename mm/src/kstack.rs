//! Guarded kernel stacks (lane stackguard).
//!
//! Task and AP kernel stacks used to be buddy blocks reached through the HHDM:
//! the frames under a stack belong to other allocations, so a stack that
//! outgrew itself overwrote them without faulting (TODO item 15; the boot
//! CPU's 64 KiB `EARLY_STACK` did the same into `BOOT_CMDLINE`, 2026-12-08).
//! Now every such stack lives in its own slot of a dedicated virtual region
//! (the top 16 GiB of the KVA window, 4 KiB PTEs over the same buddy block),
//! with nothing mapped below it:
//!
//! ```text
//!  slot (512 KiB, 512 KiB-aligned)
//!  +------------------------------+------------------------------------+
//!  | 256 KiB never mapped (guard) | stack: Task 128 KiB | (128 KiB gap)  |
//!  |                              |        Cpu  256 KiB                  |
//!  +------------------------------+------------------------------------+
//! ```
//!
//! * a task stack is `[slot + 256K, slot + 384K)`, a CPU (boot/AP) stack
//!   `[slot + 256K, slot + 512K)`: both keep the natural alignment of their
//!   size (`sched::check_kernel_stack` masks `sp`), and an overflow of either
//!   leaves bit 18 of `sp` clear -- which is all the aarch64 vector stubs test
//!   before they push a frame (see `exception_asm.s`);
//! * x86_64: the overflow `#PF` cannot push its frame, so it escalates to
//!   `#DF` on its IST stack, whose report calls [`classify`].
//!
//! Mapping cost is paid at allocation only: freed stacks go to a small cache
//! of still-mapped slots (LIFO, 64 entries); when it fills, half of it is
//! unmapped with ONE TLB broadcast. A slot whose flush was not acknowledged
//! by every CPU is never reused (same rule as `kva`).
//!
//! One leaf page table serves the four slots of 2 MiB (a GROUP). When a batch
//! leaves a group without a mapped slot, its table goes too, with the same
//! flush: thousands of tasks used to leave one table page per group behind,
//! spread over all of RAM, each splitting a large free block. New slots are
//! the lowest free ones (bitmap) and the batch takes the highest cached ones,
//! so live stacks stay together in few groups.
//!
//! A stack is one buddy block. When memory has no free block of that size it is
//! made of single pages, linked through their first word while nobody maps
//! them; the mapping, the guard and everything above work the same.
//!
//! The stack is zeroed at allocation, so the lowest non-zero word of a dead
//! stack is its high-water mark: [`free`] probes it (512 B steps) and keeps
//! the maximum per kind for `/proc/kstackstat`.

use core::sync::atomic::{AtomicUsize, Ordering::*};
extern crate alloc;
use alloc::vec::Vec;
use spin::Mutex;
use crate::paging::PageFlags;
use crate::kva::{KVA_BASE, KVA_SIZE, KSTACK_RESERVE};

const PAGE: usize = 4096;
pub const BASE: usize = KVA_BASE + KVA_SIZE - KSTACK_RESERVE;
pub const REGION: usize = KSTACK_RESERVE;
pub const SLOT: usize = 512 << 10;
pub const SLOT_HALF: usize = SLOT / 2;
pub const MAX_SLOTS: usize = REGION / SLOT;
pub const TASK_SIZE: usize = 128 << 10;
pub const CPU_SIZE: usize = 256 << 10;
const CACHE_CAP: usize = 64;
const EVICT: usize = CACHE_CAP / 2;
const PROBE_STEP_WORDS: usize = 64; // 512 B
/// Same value `sched` has always stamped at the lowest word of a task stack.
pub const CANARY: u64 = 0x5354_4143_4B5F_4F4B; // "STACK_OK"

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(u8)]
pub enum Kind { Task = 0, Cpu = 1 }

impl Kind {
    pub const fn size(self) -> usize { match self { Kind::Task => TASK_SIZE, Kind::Cpu => CPU_SIZE } }
    const fn order(self) -> usize { match self { Kind::Task => 5, Kind::Cpu => 6 } }
    pub const fn name(self) -> &'static str { match self { Kind::Task => "task", Kind::Cpu => "cpu" } }
}

/// Slots below one leaf page table.
const GROUP: usize = (2 << 20) / SLOT;

struct State {
    ready: bool,
    /// Every slot from here on was never used.
    next: usize,
    ncache: usize,
    /// One bit per slot, set: in use (mapped, or its flush is outstanding). No free slot lies below word `low`.
    used: [u64; MAX_SLOTS / 64],
    low: usize,
    cache: [u16; CACHE_CAP],
    phys: [usize; MAX_SLOTS],
    kind: [u8; MAX_SLOTS],
}

static STATE: Mutex<State> = Mutex::new(State {
    ready: false, next: 0, ncache: 0,
    used: [0; MAX_SLOTS / 64], low: 0, cache: [0; CACHE_CAP], phys: [0; MAX_SLOTS], kind: [0; MAX_SLOTS],
});

impl State {
    fn is_free(&self, i: usize) -> bool { self.used[i / 64] & (1 << (i % 64)) == 0 }
    fn take(&mut self, i: usize) { self.used[i / 64] |= 1 << (i % 64); }
    /// Take the lowest free slot. `low` only passes over full words, so the search costs one step per word that filled up since.
    fn take_lowest(&mut self) -> Option<usize> {
        while self.low < self.used.len() {
            let w = self.used[self.low];
            if w != u64::MAX {
                let i = self.low * 64 + w.trailing_ones() as usize;
                self.take(i);
                self.next = self.next.max(i + 1);
                return Some(i);
            }
            self.low += 1;
        }
        None
    }
    fn give_back(&mut self, i: usize) {
        self.used[i / 64] &= !(1 << (i % 64));
        self.low = self.low.min(i / 64);
    }
}

/// Deepest use seen on a freed stack, per kind (bytes).
static MAX_DEPTH: [AtomicUsize; 2] = [AtomicUsize::new(0), AtomicUsize::new(0)];
static ALLOCS: [AtomicUsize; 2] = [AtomicUsize::new(0), AtomicUsize::new(0)];
static FREES: [AtomicUsize; 2] = [AtomicUsize::new(0), AtomicUsize::new(0)];
static EVICTIONS: AtomicUsize = AtomicUsize::new(0);
/// Test hook: as if the page allocator had no block for a stack.
static NO_BLOCKS: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);
pub fn set_no_blocks(on: bool) { NO_BLOCKS.store(on, Relaxed); }
static SCATTERED_STACKS: AtomicUsize = AtomicUsize::new(0);
static TABLES_FREED: AtomicUsize = AtomicUsize::new(0);
static LEAKED_SLOTS: AtomicUsize = AtomicUsize::new(0); // never incremented any more: unacked batches are parked
static FALLBACKS: AtomicUsize = AtomicUsize::new(0);
/// Freed task stacks by depth, 4 KiB buckets (bucket 32 = the whole 128 KiB).
static HIST: [AtomicUsize; 33] = [const { AtomicUsize::new(0) }; 33];

// ---- `kstack.trace=1`: deepest kernel stack per call site (syscall number) ----
static TRACE: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);
/// Per-slot high-water mark already recorded, in 512 B units (the stack is never
/// re-zeroed while live, so the mark only grows; reset at allocation).
static MARK: [core::sync::atomic::AtomicU16; MAX_SLOTS] = [const { core::sync::atomic::AtomicU16::new(0) }; MAX_SLOTS];
pub const TOP_N: usize = 32;
#[derive(Clone, Copy)]
struct TopEnt { depth: usize, nr: usize, pid: u32, comm: [u8; 15] }
static TOP: Mutex<[TopEnt; TOP_N]> = Mutex::new([TopEnt { depth: 0, nr: 0, pid: 0, comm: [0; 15] }; TOP_N]);

/// Switch the trace on (boot cmdline `kstack.trace=1`).
pub fn set_trace(on: bool) { TRACE.store(on, Relaxed); }
/// One relaxed load: the whole cost of the knob when it is off.
#[inline(always)]
pub fn trace_on() -> bool { TRACE.load(Relaxed) }

/// Trace hook for a syscall exit on stack pointer `sp`: `Some(depth)` when the
/// running task's stack grew past its recorded mark since the last call (the
/// common case is one probe word, O(1)), else `None`.
pub fn trace_grew(sp: usize) -> Option<usize> {
    if !in_region(sp) { return None; }
    let off = (sp - BASE) % SLOT;
    if off < SLOT_HALF { return None; }
    let idx = (sp - BASE) / SLOT;
    let base = stack_base(idx);
    let mark = MARK[idx].load(Relaxed) as usize * 512;
    if mark + 512 >= TASK_SIZE - 8 { return None; }
    if unsafe { core::ptr::read_volatile((base + TASK_SIZE - mark - 512) as *const u64) } == 0 { return None; }
    let d = depth_of(base, TASK_SIZE);
    MARK[idx].store((d / 512) as u16, Relaxed);
    Some(d)
}

/// Record a growth reported by [`trace_grew`] into the top table (one entry per
/// syscall number and comm, deepest first).
pub fn trace_record(depth: usize, nr: usize, pid: u32, comm: [u8; 15]) {
    let mut t = TOP.lock();
    let mut slot = 0;
    for i in 0..TOP_N {
        if t[i].depth != 0 && t[i].nr == nr && t[i].comm == comm { slot = i; break; }
        if t[i].depth < t[slot].depth { slot = i; }
    }
    if depth > t[slot].depth || (t[slot].nr == nr && t[slot].comm == comm && depth > t[slot].depth) {
        t[slot] = TopEnt { depth, nr, pid, comm };
    }
}

/// Lowest address of the stack in slot `idx`.
#[inline]
fn stack_base(idx: usize) -> usize { BASE + idx * SLOT + SLOT_HALF }

/// Enable the allocator. Needs `kva::init` done (the window's top-level
/// table entry exists in the kernel root, so every address space shares it).
pub fn init() {
    if STATE.lock().ready { return; }
    // Make sure the region's top-level table entry exists in the kernel root
    // (x86_64 copies the kernel half into every new user PML4; the same slot
    // as the KVA window, `kva::init` does the same probe).
    let root = crate::paging::get_kernel_root();
    let probe = match crate::buddy::alloc(0) { Some(p) => p, None => return };
    let ok = unsafe { crate::paging::map_page(root, BASE, probe, PageFlags::PRESENT | PageFlags::WRITABLE) };
    if ok {
        unsafe { crate::paging::unmap_page(root, BASE); }
        crate::paging::tlb_flush_local_page(BASE);
    }
    crate::buddy::free(probe, 0);
    if ok { STATE.lock().ready = true; }
}

pub fn ready() -> bool { STATE.lock().ready }

/// True if `va` is inside the stack region.
#[inline]
pub fn in_region(va: usize) -> bool { va >= BASE && va < BASE + REGION }

/// `phys` of a stack made of single pages: this bit, and as the address the first page of a list ([`free_mem`]), or 0 while mapped.
const SCATTERED: usize = 1;

/// Single pages for one stack, linked through their first word. `None`: not enough memory.
fn alloc_scattered(kind: Kind) -> Option<usize> {
    let mut head = 0usize;
    for _ in 0..kind.size() / PAGE {
        let Some(p) = crate::buddy::alloc(0) else { free_mem(head | SCATTERED, kind); return None };
        unsafe { (crate::phys_to_virt(p) as *mut usize).write(head); }
        head = p;
    }
    SCATTERED_STACKS.fetch_add(1, Relaxed);
    Some(head | SCATTERED)
}

/// Free the memory of a stack that is not mapped: a block, or a list of single pages.
fn free_mem(phys: usize, kind: Kind) {
    if phys & SCATTERED == 0 { crate::buddy::free(phys, kind.order()); return; }
    let mut p = phys & !SCATTERED;
    while p != 0 {
        let next = unsafe { (crate::phys_to_virt(p) as *const usize).read() };
        crate::buddy::free(p, 0);
        p = next;
    }
}

/// Map `phys` into the slot. A failure leaves nothing mapped and never was visible: all entries of a slot lie in one page
/// table, so only the first can fail, for want of that table.
fn map_slot(idx: usize, phys: usize, kind: Kind) -> bool {
    let root = crate::paging::get_kernel_root();
    let va = stack_base(idx);
    let mut p = phys & !SCATTERED;
    for i in 0..kind.size() / PAGE {
        let next = if phys & SCATTERED == 0 { p + PAGE } else { unsafe { (crate::phys_to_virt(p) as *const usize).read() } };
        if !unsafe { crate::paging::map_page(root, va + i * PAGE, p, PageFlags::PRESENT | PageFlags::WRITABLE) } {
            assert!(i == 0, "kstack: slot {} maps only in part", idx);
            return false;
        }
        p = next;
    }
    true
}

/// Unmap the slot. Returns its memory for [`free_mem`], after the flush.
fn unmap_slot(idx: usize, phys: usize, kind: Kind) -> usize {
    let root = crate::paging::get_kernel_root();
    let va = stack_base(idx);
    let mut mem = phys;
    if phys & SCATTERED != 0 {
        // Link the pages again: nobody uses the stack any more.
        let mut head = 0usize;
        for i in 0..kind.size() / PAGE {
            let p = (crate::paging::leaf_pte(root, va + i * PAGE) & 0x0000_FFFF_FFFF_F000) as usize;
            assert!(p != 0, "kstack: page {} of slot {} is not mapped", i, idx);
            unsafe { (crate::phys_to_virt(p) as *mut usize).write(head); }
            head = p;
        }
        mem = head | SCATTERED;
    }
    for i in 0..kind.size() / PAGE { unsafe { crate::paging::unmap_page(root, va + i * PAGE); } }
    mem
}

/// Bytes of a (zeroed-at-allocation) stack that were ever written, from the
/// top: the lowest non-zero word found probing every 512 B above the canary.
fn depth_of(base: usize, size: usize) -> usize {
    let p = base as *const u64;
    let words = size / 8;
    let mut i = PROBE_STEP_WORDS;
    while i < words {
        if unsafe { core::ptr::read_volatile(p.add(i)) } != 0 { return size - i * 8; }
        i += PROBE_STEP_WORDS;
    }
    0
}

/// Allocate a guarded, zeroed stack of `kind` with the canary armed. Returns
/// the lowest address (the top is `+ kind.size()`), or `None` when the region
/// is not up yet, out of slots, or out of memory (callers then fall back to a
/// plain buddy stack).
pub fn alloc(kind: Kind) -> Option<usize> {
    drain(false);
    let mut mapped = None;
    let idx;
    {
        let mut st = STATE.lock();
        if !st.ready { return None; }
        let mut hit = None;
        for i in (0..st.ncache).rev() {
            if st.kind[st.cache[i] as usize] == kind as u8 { hit = Some(i); break; }
        }
        if let Some(i) = hit {
            idx = st.cache[i] as usize;
            let last = st.ncache - 1;
            st.cache[i] = st.cache[last];
            st.ncache = last;
            mapped = Some(());
        } else {
            idx = st.take_lowest()?;
        }
    }
    if mapped.is_none() {
        let refused = NO_BLOCKS.load(Relaxed) || crate::kfail::fail_order(kind.order());
        let block = if refused { None } else { crate::buddy::try_alloc(kind.order()) };
        let phys = match block.or_else(|| alloc_scattered(kind)) {
            Some(p) => p,
            None => { give_back_idx(idx); return None; }
        };
        if !map_slot(idx, phys, kind) {
            free_mem(phys, kind);
            give_back_idx(idx);
            return None;
        }
        // Fresh buddy block: zero it once. Freed stacks are re-zeroed by
        // `free` (only the part that was used), so cached ones are clean.
        unsafe { (stack_base(idx) as *mut u8).write_bytes(0, kind.size()); }
        let mut st = STATE.lock();
        st.phys[idx] = if phys & SCATTERED != 0 { SCATTERED } else { phys };
        st.kind[idx] = kind as u8;
    }
    let base = stack_base(idx);
    unsafe { (base as *mut u64).write(CANARY); }
    ALLOCS[kind as usize].fetch_add(1, Relaxed);
    MARK[idx].store(0, Relaxed);
    Some(base)
}

fn give_back_idx(idx: usize) {
    STATE.lock().give_back(idx);
}

/// Release the stack that [`alloc`] returned `base` for. Never unmaps on the
/// fast path: the slot goes to the cache of mapped stacks.
pub fn free(base: usize) -> bool {
    if !in_region(base) || (base - BASE) % SLOT != SLOT_HALF { return false; }
    let idx = (base - BASE) / SLOT;
    let kind;
    {
        let st = STATE.lock();
        if st.phys[idx] == 0 { return true; } // double free: ignore (never a buddy address)
        kind = if st.kind[idx] == Kind::Cpu as u8 { Kind::Cpu } else { Kind::Task };
    }
    let d = depth_of(base, kind.size());
    MAX_DEPTH[kind as usize].fetch_max(d, Relaxed);
    if kind == Kind::Task { HIST[(d >> 12).min(32)].fetch_add(1, Relaxed); }
    // Keep the zeroed-stack invariant by clearing only what was used (the
    // depth probe has a 512 B stride, so add margin); the canary word at the
    // base stays.
    {
        let sz = kind.size();
        let n = (d + 1024).min(sz - 8);
        unsafe { ((base + sz - n) as *mut u8).write_bytes(0, n); }
    }
    FREES[kind as usize].fetch_add(1, Relaxed);

    let mut evict = [0u16; EVICT];
    let mut n_ev = 0usize;
    {
        let mut st = STATE.lock();
        let c = st.ncache;
        st.cache[c] = idx as u16;
        st.ncache = c + 1;
        if st.ncache >= CACHE_CAP {
            // Evict the half with the highest slots: the mapped ones gather in the low groups.
            st.cache.sort_unstable();
            evict.copy_from_slice(&st.cache[CACHE_CAP - EVICT..]);
            st.ncache = CACHE_CAP - EVICT;
            n_ev = EVICT;
        }
    }
    if n_ev != 0 { evict_batch(&evict[..n_ev]); }
    true
}

/// What a batch gives back after its flush: a slot (`usize::MAX`: none) and memory (`phys` 0: none; `None`: one page).
type Part = (usize, usize, Option<Kind>); // (idx, phys, kind of stack)
fn release(&(idx, phys, kind): &Part) {
    match kind { Some(k) => free_mem(phys, k), None if phys != 0 => crate::buddy::free(phys, 0), None => {} }
    if idx != usize::MAX { give_back_idx(idx); }
}

/// Slots unmapped by a flush that not every CPU acknowledged in time: neither the frames nor the VA
/// slots are reused until THIS flush's ticket completes (acks latch, so a later poll succeeds).
struct Parked { t: crate::paging::FlushTicket, slots: Vec<Part> }
static PARKED: Mutex<Vec<Parked>> = Mutex::new(Vec::new());
static PARKED_LEN: AtomicUsize = AtomicUsize::new(0);
static PARKED_SLOTS: AtomicUsize = AtomicUsize::new(0);

/// Stack slots currently parked behind an unacked shootdown.
pub fn parked() -> usize { PARKED_SLOTS.load(Relaxed) }

/// Release parked batches whose flush completed. `wait`: bounded wait for the others (call with no
/// lock held; used before OOM). Cheap when nothing is parked.
pub fn drain(wait: bool) {
    if PARKED_LEN.load(Relaxed) == 0 { return; }
    let list = core::mem::take(&mut *PARKED.lock());
    PARKED_LEN.fetch_sub(list.len(), Relaxed);
    let mut keep = Vec::new();
    let mut timed_out = false;
    for mut p in list {
        let done = if wait && !timed_out { crate::paging::flush_wait(&mut p.t) } else { crate::paging::flush_poll(&mut p.t) };
        if done {
            p.slots.iter().for_each(release);
            PARKED_SLOTS.fetch_sub(p.slots.len(), Relaxed);
        } else { timed_out = true; keep.push(p); }
    }
    if !keep.is_empty() {
        PARKED_LEN.fetch_add(keep.len(), Relaxed);
        let mut g = PARKED.lock();
        keep.append(&mut g);
        *g = keep;
    }
}

fn evict_batch(idxs: &[u16]) {
    let mut phys = [(0usize, 0usize); EVICT];
    {
        let mut st = STATE.lock();
        for (k, &i) in idxs.iter().enumerate() {
            let i = i as usize;
            phys[k] = (st.phys[i], st.kind[i] as usize);
            st.phys[i] = 0;
        }
    }
    let kind_of = |k: usize| if k == Kind::Cpu as usize { Kind::Cpu } else { Kind::Task };
    for (k, &i) in idxs.iter().enumerate() {
        phys[k].0 = unmap_slot(i as usize, phys[k].0, kind_of(phys[k].1));
    }
    // Groups with no mapped slot left. Their free slots are taken until the flush is confirmed, so nobody maps there meanwhile.
    let mut taken = [0u16; EVICT * (GROUP - 1)];
    let mut n_taken = 0;
    let mut groups = [0u16; EVICT];
    let mut n_groups = 0;
    {
        let mut st = STATE.lock();
        for &i in idxs {
            let g = i as usize / GROUP;
            if groups[..n_groups].contains(&(g as u16)) { continue; }
            let slots = g * GROUP..(g + 1) * GROUP;
            if !slots.clone().all(|s| st.is_free(s) || idxs.contains(&(s as u16))) { continue; }
            for s in slots {
                if st.is_free(s) { st.take(s); taken[n_taken] = s as u16; n_taken += 1; }
            }
            groups[n_groups] = g as u16;
            n_groups += 1;
        }
    }
    let mut tables = [0usize; EVICT];
    let root = crate::paging::get_kernel_root();
    for k in 0..n_groups {
        tables[k] = crate::paging::unlink_leaf_table(root, BASE + groups[k] as usize * GROUP * SLOT).unwrap_or(0);
    }
    TABLES_FREED.fetch_add(tables.iter().filter(|&&t| t != 0).count(), Relaxed);
    // One flush for the whole batch, reaching EVERY online CPU (a CPU idling
    // or reaping on the kernel CR3 may have probed these stacks). Acked is decided from THIS flush's
    // own ticket, never from a global counter.
    let mut t = crate::paging::tlb_shootdown_kernel_start();
    let acked = crate::paging::flush_wait(&mut t);
    EVICTIONS.fetch_add(idxs.len(), Relaxed);
    // Tables first: a slot that is free again may get a new one at once.
    let parts = || tables[..n_groups].iter().map(|&t| (usize::MAX, t, None))
        .chain(idxs.iter().enumerate().map(|(k, &i)| (i as usize, phys[k].0, Some(kind_of(phys[k].1)))))
        .chain(taken[..n_taken].iter().map(|&s| (s as usize, 0, None)));
    if acked {
        parts().for_each(|p| release(&p));
        drain(false);
    } else {
        // A remote TLB may still hold the stacks: park them until this ticket completes.
        let slots: Vec<Part> = parts().collect();
        PARKED_SLOTS.fetch_add(slots.len(), Relaxed);
        PARKED_LEN.fetch_add(1, Relaxed);
        PARKED.lock().push(Parked { t, slots });
    }
}

/// A boot/AP CPU stack of [`CPU_SIZE`]: guarded if the region is up, else a
/// plain buddy block (zeroed, canary armed). Returns the lowest address.
pub fn alloc_cpu() -> Option<usize> {
    if let Some(b) = alloc(Kind::Cpu) { return Some(b); }
    let phys = crate::buddy::alloc(Kind::Cpu.order())?;
    let va = crate::phys_to_virt(phys);
    unsafe { (va as *mut u8).write_bytes(0, CPU_SIZE); (va as *mut u64).write(CANARY); }
    note_fallback();
    Some(va)
}

/// Release a stack from [`alloc_cpu`].
pub fn free_cpu(base: usize) {
    if free(base) { return; }
    crate::buddy::free(crate::virt_to_phys(base), Kind::Cpu.order());
}

static EARLY_GUARD_LO: AtomicUsize = AtomicUsize::new(0);
static EARLY_GUARD_LEN: AtomicUsize = AtomicUsize::new(0);

/// Register the unmapped guard page below the boot CPU's static stack, so
/// [`describe`] can name it.
pub fn set_early_guard(lo: usize, len: usize) {
    EARLY_GUARD_LEN.store(len, Relaxed);
    EARLY_GUARD_LO.store(lo, Relaxed);
}

/// Name the guard `sp` ran into, for the overflow report: `"task"`/`"cpu"`
/// (a slot of the stack region) or `"boot"` (the boot CPU's static stack).
/// The check is deliberately generous (a whole slot's lower half, or 64 KiB
/// around the boot guard), `sp` is already known to be wrong.
pub fn describe(sp: usize) -> Option<&'static str> {
    if let Some(i) = classify(sp) {
        // try_lock: this runs from a fatal handler that may have interrupted a holder.
        return Some(match STATE.try_lock() {
            Some(st) if st.kind[i] == Kind::Cpu as u8 => "cpu",
            _ => "task",
        });
    }
    let lo = EARLY_GUARD_LO.load(Relaxed);
    if lo != 0 && sp + 0x10000 >= lo && sp < lo + EARLY_GUARD_LEN.load(Relaxed) { return Some("boot"); }
    None
}

static EXTRA: AtomicUsize = AtomicUsize::new(0);

/// The kernel registers a renderer for the stacks that live outside this
/// module (boot CPU stack, x86 IST stacks); [`render`] appends its text.
pub fn set_extra_render(f: fn(&mut alloc::string::String)) { EXTRA.store(f as usize, Relaxed); }

pub fn note_fallback() { FALLBACKS.fetch_add(1, Relaxed); }

/// `sp` in the never-mapped lower half of a slot?  Returns the slot index.
pub fn classify(sp: usize) -> Option<usize> {
    if !in_region(sp) { return None; }
    let off = (sp - BASE) % SLOT;
    if off < SLOT_HALF { Some((sp - BASE) / SLOT) } else { None }
}

/// Deepest stack use seen so far per kind: freed stacks plus a scan of every
/// mapped slot (live and cached). `(task, cpu)` in bytes.
pub fn max_depths() -> (usize, usize) {
    let mut m = [MAX_DEPTH[0].load(Relaxed), MAX_DEPTH[1].load(Relaxed)];
    let st = STATE.lock();
    for i in 0..st.next {
        if st.phys[i] == 0 { continue; }
        let k = st.kind[i] as usize;
        let kind = if k == 1 { Kind::Cpu } else { Kind::Task };
        m[k] = m[k].max(depth_of(stack_base(i), kind.size()));
    }
    (m[0], m[1])
}

/// `(leaf page tables, those without a mapped slot)`. Two batches that empty a group at the same moment leave its table until
/// the group is used and emptied again, so the second number is small, not always 0.
pub fn tables() -> (usize, usize) {
    let root = crate::paging::get_kernel_root();
    let st = STATE.lock(); // a batch takes its slots out of the bitmap, under this lock, before it unlinks a table
    let (mut n, mut unused) = (0, 0);
    for g in 0..st.next.div_ceil(GROUP) {
        if !crate::paging::has_leaf_table(root, BASE + g * GROUP * SLOT) { continue; }
        n += 1;
        if (g * GROUP..(g + 1) * GROUP).all(|s| st.is_free(s)) { unused += 1; }
    }
    (n, unused)
}

/// Stacks made of single pages so far.
pub fn scattered() -> usize { SCATTERED_STACKS.load(Relaxed) }

/// Leaf page tables given back so far.
pub fn tables_freed() -> usize { TABLES_FREED.load(Relaxed) }

/// `(live_task, live_cpu, cached, slots_used)`.
pub fn counts() -> (usize, usize, usize, usize) {
    let st = STATE.lock();
    let mut c = [0usize; 2];
    for i in 0..st.next { if st.phys[i] != 0 { c[st.kind[i] as usize] += 1; } }
    let cached = st.ncache;
    (c[0].saturating_sub(st.cache[..cached].iter().filter(|&&i| st.kind[i as usize] == 0).count()),
     c[1].saturating_sub(st.cache[..cached].iter().filter(|&&i| st.kind[i as usize] == 1).count()),
     cached, st.next)
}

/// Text for `/proc/kstackstat`.
pub fn render(out: &mut alloc::string::String) {
    use core::fmt::Write;
    let (td, cd) = max_depths();
    let (lt, lc, cached, used) = counts();
    let _ = writeln!(out, "task_stack_size {}", TASK_SIZE);
    let _ = writeln!(out, "task_stack_max_depth {}", td);
    let _ = writeln!(out, "cpu_stack_size {}", CPU_SIZE);
    let _ = writeln!(out, "cpu_stack_max_depth {}", cd);
    let _ = writeln!(out, "guarded_live_task {}", lt);
    let _ = writeln!(out, "guarded_live_cpu {}", lc);
    let _ = writeln!(out, "cached {}", cached);
    let _ = writeln!(out, "slots_used {}", used);
    let _ = writeln!(out, "allocs_task {}", ALLOCS[0].load(Relaxed));
    let _ = writeln!(out, "allocs_cpu {}", ALLOCS[1].load(Relaxed));
    let _ = writeln!(out, "frees_task {}", FREES[0].load(Relaxed));
    let _ = writeln!(out, "evictions {}", EVICTIONS.load(Relaxed));
    let (tables, unused) = tables();
    let _ = writeln!(out, "tables {}", tables);
    let _ = writeln!(out, "tables_unused {}", unused);
    let _ = writeln!(out, "tables_freed {}", TABLES_FREED.load(Relaxed));
    let _ = writeln!(out, "scattered_stacks {}", SCATTERED_STACKS.load(Relaxed));
    let _ = writeln!(out, "leaked_slots {}", LEAKED_SLOTS.load(Relaxed));
    let _ = writeln!(out, "parked_slots {}", PARKED_SLOTS.load(Relaxed));
    let _ = writeln!(out, "unguarded_fallbacks {}", FALLBACKS.load(Relaxed));
    let _ = writeln!(out, "trace {}", TRACE.load(Relaxed) as u8);
    let _ = write!(out, "depth_hist_4k");
    for b in HIST.iter() { let _ = write!(out, " {}", b.load(Relaxed)); }
    let _ = writeln!(out);
    if TRACE.load(Relaxed) {
        let mut v = *TOP.lock();
        v.sort_unstable_by(|a, b| b.depth.cmp(&a.depth));
        for e in v.iter().filter(|e| e.depth != 0) {
            let n = e.comm.iter().position(|&c| c == 0).unwrap_or(15);
            let _ = writeln!(out, "top depth={} syscall={} pid={} comm={}", e.depth, e.nr, e.pid,
                core::str::from_utf8(&e.comm[..n]).unwrap_or("?"));
        }
    }
    let f = EXTRA.load(Relaxed);
    if f != 0 { let f: fn(&mut alloc::string::String) = unsafe { core::mem::transmute(f) }; f(out); }
}
