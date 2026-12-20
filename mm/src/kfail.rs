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
//! Reading prints `left size order lastleft fired_le64 fired_le512 fired_le4096 fired_big fired_order`. Disarmed, the cost
//! is one relaxed load of `ARMED` in `GlobalAlloc::alloc` and in `buddy::alloc`.

use core::sync::atomic::{AtomicBool, AtomicUsize, AtomicU32, Ordering::Relaxed};

/// `kmem.failinj=1` at boot: the control file exists.
pub static ENABLED: AtomicBool = AtomicBool::new(false);
pub static ARMED: AtomicBool = AtomicBool::new(false);
static MODE: AtomicU32 = AtomicU32::new(0); // 0 nth, 1 size, 2 order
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

/// Apply a command written by task group `tgid`. `Err` = malformed (EINVAL).
pub fn command(tg: u32, cmd: &[u8]) -> Result<(), ()> {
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
