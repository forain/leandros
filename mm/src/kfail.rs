//! Test-only fault injection for the kernel heap (`GlobalAlloc::alloc`) and the kernel-class buddy allocator.
//!
//! Off unless the kernel boots with `kmem.failinj=1`, which makes `/proc/sys/vm/kfail` appear. It generalizes
//! `failinj.rs` (mm-internal sites, filtered by address space): servers run in the calling task's context, so
//! this one filters by the writer's **tgid**. Commands written to the file:
//!
//! * `0` disarm;  `nth N` (or a bare `N`): the N-th following heap allocation of the writer's tgid fails, once
//! * `size S`: every heap allocation of at least S bytes from that tgid fails (simulated fragmentation)
//! * `order K`: every kernel-class buddy allocation of order >= K from that tgid fails
//! * `atomic 1|0`: also fail allocations made in interrupt context while the interrupted task is that tgid
//!
//! Probes of the allocator slow path (lane kallocpol). Unlike the modes above, which are injections the slow path
//! skips, here the buddy allocator really answers "no block" to the writer's tgid and everything after that is live.
//! The write makes one heap allocation itself and returns ENOMEM if that gave null:
//!
//! * `retry SIZE N`: the next N buddy attempts of SIZE's order fail; memory is not short (the fragmentation case)
//! * `starve SIZE CTX`: free memory is really taken down to half the reserve, and buddy attempts of SIZE's order fail
//!   for as long as it stays below the reserve (the OOM case). CTX: 0 plain, 1 under a `spin::Mutex`, 2 under an
//!   `RwLock` reader, 3 under its writer, 4 inside a `Once` initialiser
//! * `slow 0|1`: switch the slow path off (the behaviour before it existed) and on
//!
//! Reading prints `left size order lastleft fired_le64 fired_le512 fired_le4096 fired_big fired_order`. Disarmed, the cost
//! is one relaxed load of `ARMED` in `GlobalAlloc::alloc` and in `buddy::alloc`.

extern crate alloc;
use core::sync::atomic::{AtomicBool, AtomicUsize, AtomicU32, Ordering::Relaxed};

/// `kmem.failinj=1` at boot: the control file exists.
pub static ENABLED: AtomicBool = AtomicBool::new(false);
pub static ARMED: AtomicBool = AtomicBool::new(false);
static MODE: AtomicU32 = AtomicU32::new(0); // 0 nth, 1 size, 2 order, 3 retry probe, 4 starve probe
static TGID: AtomicU32 = AtomicU32::new(0);
static LEFT: AtomicUsize = AtomicUsize::new(0);
static SIZE: AtomicUsize = AtomicUsize::new(usize::MAX);
static ORDER: AtomicUsize = AtomicUsize::new(usize::MAX);
static ATOMIC: AtomicBool = AtomicBool::new(false);
static LASTLEFT: AtomicUsize = AtomicUsize::new(0);
static SHOWN: AtomicUsize = AtomicUsize::new(0);
static TGID_HOOK: AtomicUsize = AtomicUsize::new(0);
const NF: usize = 5;
static FIRED: [AtomicUsize; NF] = [const { AtomicUsize::new(0) }; NF];

/// The kernel registers "tgid of the task running on this CPU" (must not allocate or block).
pub fn set_tgid_hook(f: fn() -> u32) { TGID_HOOK.store(f as usize, core::sync::atomic::Ordering::Release); }

fn tgid() -> u32 {
    let p = TGID_HOOK.load(core::sync::atomic::Ordering::Acquire);
    if p == 0 { return 0; }
    let f: fn() -> u32 = unsafe { core::mem::transmute(p) };
    f()
}

/// Should this heap allocation of `size` bytes fail now? Call right before allocating.
#[inline(always)]
pub fn fail_heap(size: usize) -> bool { ARMED.load(Relaxed) && hit(size, usize::MAX) }

/// Should this kernel-class buddy allocation of `order` fail now?
#[inline(always)]
pub fn fail_order(order: usize) -> bool { ARMED.load(Relaxed) && hit(0, order) }

/// Is a kernel-class buddy allocation of `order` by this task being failed on purpose (`order K` mode)?
/// Read-only (counts nothing, consumes nothing): the allocator slow path uses it to skip reclaim and the
/// OOM killer for an injected failure, as Linux's failslab does.
#[cold]
pub fn order_injected(order: usize) -> bool {
    ARMED.load(Relaxed) && MODE.load(Relaxed) == 2 && order >= ORDER.load(Relaxed)
        && (ATOMIC.load(Relaxed) || !crate::atomic_pool::in_irq_context()) && tgid() == TGID.load(Relaxed)
}

fn note(size: usize, order: usize) {
    let c = if order != usize::MAX { 4 } else if size <= 64 { 0 } else if size <= 512 { 1 } else if size <= 4096 { 2 } else { 3 };
    FIRED[c].fetch_add(1, Relaxed);
    if SHOWN.fetch_add(1, Relaxed) < 24 {
        use crate::buddy::{dbg_str, dbg_hex};
        dbg_str(b"[kfail] failing "); 
        if order != usize::MAX { dbg_str(b"buddy order "); dbg_hex(order); } else { dbg_str(b"heap size "); dbg_hex(size); }
        dbg_str(b" tgid "); dbg_hex(tgid() as usize); dbg_str(b"\n");
    }
}

#[cold]
#[inline(never)]
fn hit(size: usize, order: usize) -> bool {
    if !ATOMIC.load(Relaxed) && crate::atomic_pool::in_irq_context() { return false; }
    if tgid() != TGID.load(Relaxed) { return false; }
    let m = MODE.load(Relaxed);
    let go = match m {
        0 => order == usize::MAX && matches!(LEFT.fetch_update(Relaxed, Relaxed, |l| l.checked_sub(1)), Ok(1)),
        1 => order == usize::MAX && size >= SIZE.load(Relaxed),
        // Exactly the probe's order (>= 1), so a slab refill made by the OOM killer on the way is served.
        3 => return order == ORDER.load(Relaxed) && LEFT.fetch_update(Relaxed, Relaxed, |l| l.checked_sub(1)).is_ok(),
        4 => return order == ORDER.load(Relaxed) && crate::buddy::below_reserve(64),
        _ => order != usize::MAX && order >= ORDER.load(Relaxed),
    };
    if go {
        if m == 0 { ARMED.store(false, Relaxed); }
        note(size, order);
    }
    go
}

fn parse_num(v: &[u8]) -> Option<usize> {
    if v.is_empty() { return None; }
    core::str::from_utf8(v).ok()?.parse().ok()
}

/// Apply a command written by task group `tgid`. `Err`: -22 malformed, -12 a probe's allocation gave null.
pub fn command(tg: u32, cmd: &[u8]) -> Result<(), i32> {
    let mut it = cmd.split(|b| b.is_ascii_whitespace()).filter(|s| !s.is_empty());
    let v = [it.next(), it.next(), it.next()];
    let n = |i: usize| v[i].and_then(parse_num).ok_or(-22);
    match v[0] {
        Some(b"slow") => { crate::slab::SLOW_OFF.store(n(1)? == 0, Relaxed); Ok(()) }
        Some(b"retry") => probe(tg, n(1)?, 3, n(2)?),
        Some(b"starve") => probe(tg, n(1)?, 4, n(2)?),
        _ => inject(tg, cmd).map_err(|_| -22),
    }
}

/// One kernel heap allocation of `size` bytes with the buddy failing as `mode` says (see the module comment).
fn probe(tg: u32, size: usize, mode: u32, arg: usize) -> Result<(), i32> {
    use crate::buddy::PAGE_SIZE;
    // Above the largest size class, so that every attempt asks the buddy; order 1..=5.
    if size <= PAGE_SIZE || size > 32 * PAGE_SIZE { return Err(-22); }
    let layout = core::alloc::Layout::from_size_align(size, 8).map_err(|_| -22)?;
    let order = size.div_ceil(PAGE_SIZE).next_power_of_two().trailing_zeros() as usize;
    // Pages taken away, chained through their first word.
    let mut held = 0usize;
    if mode == 4 {
        while crate::buddy::free_pages() > crate::buddy::reserve_pages() / 2 {
            let Some(p) = crate::buddy::try_alloc(0) else { break };
            unsafe { *(crate::phys_to_virt(p) as *mut usize) = held; }
            held = p;
        }
    }
    ARMED.store(false, Relaxed);
    MODE.store(mode, Relaxed); TGID.store(tg, Relaxed); ORDER.store(order, Relaxed); LEFT.store(arg, Relaxed);
    ARMED.store(true, Relaxed);
    let get = || unsafe { alloc::alloc::alloc(layout) } as usize;
    static M: spin::Mutex<()> = spin::Mutex::new(());
    static RW: spin::RwLock<()> = spin::RwLock::new(());
    let p = match if mode == 4 { arg } else { 0 } {
        1 => { let _g = M.lock(); get() }
        2 => { let _g = RW.read(); get() }
        3 => { let _g = RW.write(); get() }
        4 => { let o: spin::Once<usize> = spin::Once::new(); *o.call_once(get) }
        _ => get(),
    };
    ARMED.store(false, Relaxed);
    while held != 0 {
        let next = unsafe { *(crate::phys_to_virt(held) as *const usize) };
        crate::buddy::free(held, 0);
        held = next;
    }
    if p == 0 { return Err(-12); }
    unsafe { alloc::alloc::dealloc(p as *mut u8, layout); }
    Ok(())
}

fn inject(tg: u32, cmd: &[u8]) -> Result<(), ()> {
    let mut it = cmd.split(|b| b.is_ascii_whitespace()).filter(|s| !s.is_empty());
    let a = it.next().ok_or(())?;
    let arg = it.next();
    let (mode, n) = match (a, arg) {
        (b"atomic", Some(v)) => { ATOMIC.store(parse_num(v).ok_or(())? != 0, Relaxed); return Ok(()); }
        (b"nth", Some(v)) => (0, parse_num(v).ok_or(())?),
        (b"size", Some(v)) => (1, parse_num(v).ok_or(())?),
        (b"order", Some(v)) => (2, parse_num(v).ok_or(())?),
        (v, None) => (0, parse_num(v).ok_or(())?),
        _ => return Err(()),
    };
    // `0` records how many allocations of an armed `nth` were still to come (0 = it fired): the harness's "reached" test.
    if n == 0 { LASTLEFT.store(if ARMED.load(Relaxed) && MODE.load(Relaxed) == 0 { LEFT.load(Relaxed) } else { 0 }, Relaxed); }
    ARMED.store(false, Relaxed);
    if n == 0 { return Ok(()); }
    MODE.store(mode, Relaxed);
    TGID.store(tg, Relaxed);
    SHOWN.store(0, Relaxed);
    match mode { 0 => LEFT.store(n, Relaxed), 1 => SIZE.store(n, Relaxed), _ => ORDER.store(n, Relaxed) }
    ARMED.store(true, Relaxed);
    Ok(())
}

/// `left size order lastleft fired_le64 fired_le512 fired_le4096 fired_big fired_order`.
pub fn status() -> [usize; 4 + NF] {
    let mut s = [0usize; 4 + NF];
    let on = ARMED.load(Relaxed);
    let m = MODE.load(Relaxed);
    s[0] = if on && m == 0 { LEFT.load(Relaxed) } else { 0 };
    s[1] = if on && m == 1 { SIZE.load(Relaxed) } else { 0 };
    s[2] = if on && m == 2 { ORDER.load(Relaxed) } else { 0 };
    s[3] = LASTLEFT.load(Relaxed);
    for i in 0..NF { s[4 + i] = FIRED[i].load(Relaxed); }
    s
}
