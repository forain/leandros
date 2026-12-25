//! Test-only fault injection for the kernel heap (`GlobalAlloc::alloc`) and the kernel-class buddy allocator.
//!
//! Off unless the kernel boots with `kmem.failinj=1`, which makes `/proc/sys/vm/kfail` appear. It generalizes
//! `failinj.rs` (mm-internal sites, filtered by address space): servers run in the calling task's context, so
//! this one filters by the writer's **tgid**. Commands written to the file:
//!
//! * `0` disarm;  `nth N` (or a bare `N`): the N-th following heap allocation of the writer's tgid fails, once
//!   (with `kalloc.kill=1` one made under a lock is listed in the kernel log and served, see [`set_locked_hook`])
//! * `size S [K]`: every heap allocation of at least S bytes from that tgid fails (simulated fragmentation), after the first K of
//!   them (memory that runs out in the middle of a call)
//! * `locked 1`: every heap allocation of that tgid at a place where the heap may not wait (under a spin lock) fails. A caller there
//!   has to have its memory already or to cope
//! * `order K`: every kernel-class buddy allocation of order >= K from that tgid fails
//! * `pages`: every such allocation fails, single pages (user memory too) included (`order 0` disarms, like `0`).
//!   A heap request of up to 32 KiB outside a nofail scope still gets its block when the caches have none: most such callers
//!   cannot take a null, and without the injection they wait for memory. `nth` and `size` fail those
//! * `scatter K`: heap requests above 4 KiB of order >= K from that tgid find no contiguous block, as on fragmented memory, and get
//!   scattered pages (mm::vheap); other buddy allocations of order >= K fail
//! * `scatterfail N`: the N-th page from now on that a heap block of scattered pages asks for is refused, once (any task; 0: off)
//! * `pages N`: the next N such allocations fail, memory is not short; reading shows how many are left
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
//! Probes of the nofail scope (lane nofailmm, mm::slab::nofail). The probe makes its own pool (blocks of 32 KiB), enters a
//! scope, makes the buddy answer "no block" to the writer for the order of SIZE (`retry`-style), and allocates SIZE:
//!
//! * `nofail used SIZE`: pool of 2 blocks; the allocation is served from it (a class size is looped until the pool gives a page)
//! * `nofail empty SIZE N`: pool of 0 blocks, the buddy fails N times; the allocation waits and then succeeds
//! * `nofail refill`: the pool is drained by one block, a refill with the buddy failing (every order) must give an error and leave the
//!   level, a refill without the injection must restore it; `nofail refillfrag`: with no block of order 3 the refill uses single pages
//! * `nofail atomic SIZE` / `nofail atomic0 SIZE`: the same under a spin lock (may not sleep), pool of 2 blocks / of 0: served from the pool, no wait / null
//! * `nofail race SIZE N` / `nofail raceat SIZE N`: N rounds of `used` (class size) while other tasks run `nofail hammer SIZE` on the same
//!   class on other CPUs; every round must take exactly one page from the pool, with no wait (`raceat`: under a spin lock, no null)
//! * `nofail pair SIZE`: two tasks call it at once; both are in a scope at the same time and each is served from its own pool
//! * `nofail linger MS`: a scope held for MS milliseconds (the test kills the task meanwhile)
//! * `nofail hiswap`: a pool of single pages gets blocks of order 3 back at the next refill (a quarter of it in chunks of 8 KiB or more)
//! * `nofail low` / `nofail hilow`: `scope` / `scope_hi` refuse a pool below the level asked for (total / pages in chunks of order 1..=3), level unchanged
//! * `nofail nohold 0|1`: scopes do not hold back a kill of their task group (the negative control of the exit_group probe)
//! * `nofail fraglimit MS`: how long a scope waits for a block of order 1..=3 in fragmented memory before it kills (0: the built-in value)
//! * `nofail stop`: the buddy stops failing for a probe that runs in another thread
//! * `nofail singles MS`: for MS milliseconds every pool refill gives single pages only and breaks up larger chunks (0: off)
//! * `nofail force N`: every Nth small request the calling process makes inside a scope comes from the pool (until the next command)
//! * `nofail 0|1`: scopes ignored / honoured (the negative control)
//!
//! Errors: -12 the allocation gave null, -5 a counter or the pool level is not as it must be, -22 malformed.
//! Inside a scope `nth` and `size` injections skip the heap requests the scope covers (<= 32 KiB, task may sleep).
//!
//! Reading prints `left size order lastleft fired_le64 fired_le512 fired_le4096 fired_big fired_order`. Disarmed, the cost
//! is one relaxed load of `ARMED` in `GlobalAlloc::alloc` and in `buddy::alloc`.

extern crate alloc;
use core::sync::atomic::{AtomicBool, AtomicUsize, AtomicU32, Ordering::Relaxed};

/// `kmem.failinj=1` at boot: the control file exists.
pub static ENABLED: AtomicBool = AtomicBool::new(false);
pub static ARMED: AtomicBool = AtomicBool::new(false);
static MODE: AtomicU32 = AtomicU32::new(0); // 0 nth, 1 size, 2 order, 3 retry probe, 4 starve probe, 5 nofail force, 6 scatter, 7 locked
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

/// The answer an injection gives to this heap allocation of `size` bytes: null (it fails) or a block from the pool of the task's nofail
/// scope; `None`: allocate as usual. Call right before allocating.
#[inline(always)]
pub fn injected(size: usize) -> Option<*mut u8> { if ARMED.load(Relaxed) { injected_slow(size) } else { None } }
#[cold]
#[inline(never)]
fn injected_slow(size: usize) -> Option<*mut u8> {
    if MODE.load(Relaxed) == 5 {
        if tgid() != TGID.load(Relaxed) || !crate::slab::nofail::covers_heap(size) { return None; }
        if LEFT.fetch_add(1, Relaxed) % ORDER.load(Relaxed).max(1) != 0 { return None; }
        return crate::slab::nofail::serve_forced(size);
    }
    if hit(size, usize::MAX) { Some(core::ptr::null_mut()) } else { None }
}

/// How the heap serves a request above its size classes.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Large { Usual, Contiguous, Scattered }

/// `Usual` unless an injection or a probe is armed for this task.
#[inline(always)]
pub fn large(order: usize) -> Large { if ARMED.load(Relaxed) { large_slow(order) } else { Large::Usual } }
#[cold]
#[inline(never)]
fn large_slow(order: usize) -> Large {
    if tgid() != TGID.load(Relaxed) || crate::atomic_pool::in_irq_context() { return Large::Usual; }
    match MODE.load(Relaxed) {
        6 if order >= ORDER.load(Relaxed) => Large::Scattered,
        6 => Large::Usual,
        _ => Large::Contiguous,
    }
}

static SCATTER_LEFT: AtomicUsize = AtomicUsize::new(0);
/// Must this page for a block of scattered pages be refused?
pub fn fail_scatter() -> bool {
    SCATTER_LEFT.load(Relaxed) != 0 && SCATTER_LEFT.fetch_update(Relaxed, Relaxed, |l| l.checked_sub(1)) == Ok(1)
}

static LOCKED_HOOK: AtomicUsize = AtomicUsize::new(0);
static LOCKED: AtomicUsize = AtomicUsize::new(0);
/// With `kalloc.kill=1`: the kernel registers a function that says whether the running task is at a place where it could not be
/// ended, and then logs the call path (must not allocate, block or take the console's lock). The allocation that `nth` picked
/// there is served, so one boot lists all such places instead of stopping at the first.
pub fn set_locked_hook(f: fn(usize) -> bool) { LOCKED_HOOK.store(f as usize, core::sync::atomic::Ordering::Release); }
/// Allocations picked by `nth` that were listed and served (since boot).
pub fn locked() -> usize { LOCKED.load(Relaxed) }
#[cold]
fn spared(size: usize) -> bool {
    let p = LOCKED_HOOK.load(core::sync::atomic::Ordering::Acquire);
    if p == 0 { return false; }
    // SAFETY: only `set_locked_hook` stores here.
    let f: fn(usize) -> bool = unsafe { core::mem::transmute(p) };
    let r = f(size);
    if r { LOCKED.fetch_add(1, Relaxed); }
    r
}

/// Should this kernel-class buddy allocation of `order` fail now?
#[inline(always)]
pub fn fail_order(order: usize) -> bool { ARMED.load(Relaxed) && hit(0, order) }

/// Is a kernel-class buddy allocation of `order` by this task being failed on purpose (`order K` mode)?
/// Read-only (counts nothing, consumes nothing): the allocator slow path uses it to skip reclaim and the
/// OOM killer for an injected failure, as Linux's failslab does.
#[cold]
pub fn order_injected(order: usize) -> bool {
    ARMED.load(Relaxed) && matches!(MODE.load(Relaxed), 2 | 6) && order >= ORDER.load(Relaxed)
        && (ATOMIC.load(Relaxed) || !crate::atomic_pool::in_irq_context()) && tgid() == TGID.load(Relaxed)
}

/// Tasks inside [`let_through`].
static THROUGH: AtomicUsize = AtomicUsize::new(0);
/// `pages` mode: run the heap allocation `f` without the refusal. Another task of the same process may slip through meanwhile.
/// None: not in that mode.
#[cold]
pub fn let_through(f: impl FnOnce() -> Option<*mut u8>) -> Option<*mut u8> {
    if MODE.load(Relaxed) != 2 || ORDER.load(Relaxed) != 0 { return None; }
    THROUGH.fetch_add(1, Relaxed);
    let p = f();
    THROUGH.fetch_sub(1, Relaxed);
    p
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
    // A request a nofail scope serves cannot fail: injecting there tests something that does not exist.
    if m <= 2 && order == usize::MAX && crate::slab::nofail::covers_heap(size) { return false; }
    let go = match m {
        0 => order == usize::MAX && matches!(LEFT.fetch_update(Relaxed, Relaxed, |l| l.checked_sub(1)), Ok(1)),
        1 => order == usize::MAX && size >= SIZE.load(Relaxed) && LEFT.fetch_update(Relaxed, Relaxed, |l| l.checked_sub(1)).is_err(),
        // Exactly the probe's order (>= 1), so a slab refill made by the OOM killer on the way is served.
        3 => return order != usize::MAX && (order == ORDER.load(Relaxed) || ORDER.load(Relaxed) == usize::MAX) && LEFT.fetch_update(Relaxed, Relaxed, |l| l.checked_sub(1)).is_ok(),
        4 => return order == ORDER.load(Relaxed) && crate::buddy::below_reserve(64),
        7 => order == usize::MAX && !crate::slab::nofail::can_scope(), // where no scope serves it either
        5 => return false, // `nofail force`: see `injected_slow`
        _ => order != usize::MAX && order >= ORDER.load(Relaxed) && THROUGH.load(Relaxed) == 0,
    };
    if go {
        if m == 0 { ARMED.store(false, Relaxed); }
        note(size, order);
        if m == 0 && spared(size) { return false; }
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
    let v = [it.next(), it.next(), it.next(), it.next()];
    let n = |i: usize| v[i].and_then(parse_num).ok_or(-22);
    match v[0] {
        Some(b"slow") => { crate::slab::SLOW_OFF.store(n(1)? == 0, Relaxed); Ok(()) }
        Some(b"retry") => probe(tg, n(1)?, 3, n(2)?),
        Some(b"starve") => probe(tg, n(1)?, 4, n(2)?),
        Some(b"nofail") => nofail_probe(tg, v[1], v[2].and_then(parse_num), v[3].and_then(parse_num)),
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
    let get = || core::hint::black_box(unsafe { alloc::alloc::alloc(layout) }) as usize;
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

static RACE_GEN: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);

/// Make the buddy answer "no block" for `order` to task group `tg`, `left` times.
#[cold]
#[inline(never)]
fn arm_retry(tg: u32, order: usize, left: usize) {
    ARMED.store(false, Relaxed);
    MODE.store(3, Relaxed); TGID.store(tg, Relaxed); ORDER.store(order, Relaxed); LEFT.store(left, Relaxed);
    ARMED.store(true, Relaxed);
}

#[cold]
#[inline(never)]
fn nofail_probe(tg: u32, what: Option<&[u8]>, size: Option<usize>, n: Option<usize>) -> Result<(), i32> {
    use crate::buddy::PAGE_SIZE;
    use crate::slab::nofail::{self, Pool};
    let what = what.ok_or(-22)?;
    if what == b"0" || what == b"1" { nofail::OFF.store(what == b"0", Relaxed); return Ok(()); }
    let huge = usize::MAX / 2;
    let bad = |c: bool| if c { Err(-5) } else { Ok(()) };
    let stats = || (nofail::TAKEN.load(Relaxed), nofail::WAITS.load(Relaxed));
    if what == b"nohold" { nofail::NOHOLD.store(size.ok_or(-22)? != 0, Relaxed); return Ok(()); }
    if what == b"fraglimit" { nofail::FRAG_LIMIT_MS.store(size.ok_or(-22)?, Relaxed); return Ok(()); }
    if what == b"singles" { nofail::set_singles_ms(size.ok_or(-22)? as u64); return Ok(()); }
    if what == b"force" {
        let every = size.ok_or(-22)?.max(1);
        ARMED.store(false, Relaxed);
        MODE.store(5, Relaxed); TGID.store(tg, Relaxed); ORDER.store(every, Relaxed); LEFT.store(0, Relaxed);
        ARMED.store(true, Relaxed);
        return Ok(());
    }
    if what == b"stop" { LEFT.store(0, Relaxed); return Ok(()); }
    if what == b"low" {
        // scope() refuses a pool below the level asked for and leaves the level as it was; at the level it enters.
        let pool = Pool::new(2).ok_or(-12)?;
        let l0 = pool.level();
        let refused = matches!(nofail::scope(&pool, l0 + 1), Err(ref e) if e.level == l0 && e.need == l0 + 1);
        let entered = nofail::scope(&pool, l0).is_ok();
        return bad(!refused || !entered || pool.level() != l0);
    }
    if what == b"hilow" {
        // A pool made of single pages (no block of order 1..=3 when it was filled) is refused by scope_hi; a pool of blocks is not.
        let pool = { arm_retry(tg, 3, huge); let p = Pool::new(2); ARMED.store(false, Relaxed); p.ok_or(-12)? };
        let (l0, h0) = (pool.level(), pool.level_hi());
        let refused = matches!(nofail::scope_hi(&pool, l0, 1), Err(ref e) if e.hi == 0 && e.need_hi == 1);
        let entered = nofail::scope_hi(&pool, l0, 0).is_ok();
        let pool2 = Pool::new(2).ok_or(-12)?;
        let blocks = nofail::scope_hi(&pool2, 16, 8).is_ok() && pool2.level_hi() == 16;
        return bad(l0 != 16 || h0 != 0 || !refused || !entered || !blocks);
    }
    if what == b"hiswap" {
        // A pool made of single pages: the next refill, with blocks back in the buddy, swaps single pages for blocks of order 3.
        let pool = { arm_retry(tg, 3, huge); let p = Pool::new(2); ARMED.store(false, Relaxed); p.ok_or(-12)? };
        let (l0, h0) = (pool.level(), pool.level_hi());
        let r = pool.refill();
        let swapped = nofail::scope_hi(&pool, 16, 4).is_ok();
        return bad(l0 != 16 || h0 != 0 || r.is_err() || pool.level() != 16 || pool.level_hi() < 4 || !swapped);
    }
    if what == b"refill" || what == b"refillfrag" {
        let pool = Pool::new(2).ok_or(-12)?;
        let layout = core::alloc::Layout::from_size_align(8 * PAGE_SIZE, 8).map_err(|_| -22)?;
        let p = {
            let _s = nofail::scope(&pool, 0).map_err(|_| -11)?;
            arm_retry(tg, 3, huge);
            let p = core::hint::black_box(unsafe { alloc::alloc::alloc(layout) });
            ARMED.store(false, Relaxed);
            p
        };
        if p.is_null() { return Err(-12); }
        unsafe { alloc::alloc::dealloc(p, layout); }
        let drained = pool.level() == 8;
        if what == b"refillfrag" {
            // No block of order 3 in the buddy: the refill makes the pool up from single pages.
            arm_retry(tg, 3, huge);
            let r = pool.refill();
            ARMED.store(false, Relaxed);
            return bad(!drained || r.is_err() || pool.level() != 16);
        }
        // Not a page of any order: an error and the level stays; without the injection the refill restores it.
        arm_retry(tg, usize::MAX, huge);
        let r1 = pool.refill();
        ARMED.store(false, Relaxed);
        let still = pool.level() == 8;
        let r2 = pool.refill();
        return bad(!drained || r1.is_ok() || !still || r2.is_err() || pool.level() != 16);
    }
    if what == b"linger" {
        let pool = Pool::new(1).ok_or(-12)?;
        let _s = nofail::scope(&pool, 0).map_err(|_| -11)?;
        nofail::pause_ms(size.ok_or(-22)? as u64);
        return Ok(());
    }
    let size = size.ok_or(-22)?;
    if size < 16 || size > 8 * PAGE_SIZE { return Err(-22); }
    let layout = core::alloc::Layout::from_size_align(size, 8).map_err(|_| -22)?;
    if what == b"hammer" {
        // Plain allocations of the class (no scope): they compete for the objects a refill of the cache makes.
        let gen = RACE_GEN.load(Relaxed);
        let mut i = 0usize;
        while RACE_GEN.load(Relaxed) == gen && i < n.unwrap_or(1 << 22) {
            let mut held = [core::ptr::null_mut::<u8>(); 8];
            for h in held.iter_mut() { *h = core::hint::black_box(unsafe { alloc::alloc::alloc(layout) }); }
            for h in held { if !h.is_null() { unsafe { alloc::alloc::dealloc(h, layout); } } }
            i += 1;
        }
        return Ok(());
    }
    if what == b"pair" {
        static ARR: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);
        static DONE: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);
        let order = size.div_ceil(PAGE_SIZE).next_power_of_two().trailing_zeros() as usize;
        let pool = Pool::new(1).ok_or(-12)?;
        let l0 = pool.level();
        let rendezvous = |c: &core::sync::atomic::AtomicUsize| -> bool {
            let target = (c.fetch_add(1, Relaxed) / 2 + 1) * 2;
            let mut spins = 0u64;
            while c.load(Relaxed) < target { core::hint::spin_loop(); spins += 1; if spins > 4_000_000_000 { return false; } }
            true
        };
        let res;
        let mut ok;
        {
            let _s = nofail::scope(&pool, 0).map_err(|_| -11)?;
            arm_retry(tg, order, huge);
            ok = rendezvous(&ARR); // both scopes are alive from here
            res = core::hint::black_box(unsafe { alloc::alloc::alloc(layout) });
            ok &= rendezvous(&DONE);
            ARMED.store(false, Relaxed);
        }
        if !res.is_null() { unsafe { alloc::alloc::dealloc(res, layout); } }
        if res.is_null() { return Err(-12); }
        return bad(!ok || l0 - pool.level() != 1 << order);
    }
    if what == b"race" || what == b"raceat" {
        static M2: spin::Mutex<()> = spin::Mutex::new(());
        if size > PAGE_SIZE { return Err(-22); }
        let atomic = what == b"raceat";
        let mut bad_rounds = 0usize;
        for _ in 0..n.ok_or(-22)? {
            let pool = Pool::new(1).ok_or(-12)?;
            let (t0, w0) = stats();
            let l0 = pool.level();
            let mut chain = 0usize;
            let mut null_seen = false;
            {
                let _s = nofail::scope(&pool, 0).map_err(|_| -11)?;
                arm_retry(tg, 0, huge);
                let _g = if atomic { Some(M2.lock()) } else { None };
                for _ in 0..(1usize << 16) {
                    let p = core::hint::black_box(unsafe { alloc::alloc::alloc(layout) });
                    if p.is_null() { null_seen = true; break; }
                    unsafe { *(p as *mut usize) = chain; }
                    chain = p as usize;
                    if nofail::TAKEN.load(Relaxed) > t0 { break; }
                }
                ARMED.store(false, Relaxed);
            }
            let (_, w1) = stats();
            let used = l0 - pool.level();
            while chain != 0 {
                let next = unsafe { *(chain as *const usize) };
                unsafe { alloc::alloc::dealloc(chain as *mut u8, layout); }
                chain = next;
            }
            if null_seen || used != 1 || (!atomic && w1 != w0) { bad_rounds += 1; }
        }
        RACE_GEN.fetch_add(1, Relaxed);
        if bad_rounds != 0 {
            use crate::buddy::{dbg_str, dbg_hex};
            dbg_str(b"[nofail] race: rounds gone wrong "); dbg_hex(bad_rounds); dbg_str(b"\n");
        }
        return bad(bad_rounds != 0);
    }
    let class = size <= PAGE_SIZE;
    let order = if class { 0 } else { size.div_ceil(PAGE_SIZE).next_power_of_two().trailing_zeros() as usize };
    let (blocks, left) = match what {
        b"used" | b"atomic" => (2, huge),
        b"atomic0" => (0, huge),
        b"empty" => (0, n.ok_or(-22)?),
        _ => return Err(-22),
    };
    static M: spin::Mutex<()> = spin::Mutex::new(());
    let pool = Pool::new(blocks).ok_or(-12)?;
    let (t0, w0) = stats();
    let l0 = pool.level();
    let mut chain = 0usize;
    let mut res: *mut u8 = core::ptr::null_mut();
    {
        let _s = nofail::scope(&pool, 0).map_err(|_| -11)?;
        arm_retry(tg, order, left);
        match what {
            b"used" if class => {
                // Objects of the class until a cache has to ask for a page.
                for _ in 0..(1usize << 20) {
                    let p = core::hint::black_box(unsafe { alloc::alloc::alloc(layout) });
                    if p.is_null() { break; }
                    unsafe { *(p as *mut usize) = chain; }
                    chain = p as usize;
                    if nofail::TAKEN.load(Relaxed) > t0 { break; }
                }
            }
            b"empty" if class => {
                // Objects of the class until the cache is empty and its refill (the buddy fails n times) has to wait.
                for _ in 0..(1usize << 16) {
                    let p = core::hint::black_box(unsafe { alloc::alloc::alloc(layout) });
                    if p.is_null() { break; }
                    unsafe { *(p as *mut usize) = chain; }
                    chain = p as usize;
                    if nofail::WAITS.load(Relaxed) > w0 { break; }
                }
            }
            b"atomic" | b"atomic0" => { let _g = M.lock(); res = core::hint::black_box(unsafe { alloc::alloc::alloc(layout) }); }
            _ => res = core::hint::black_box(unsafe { alloc::alloc::alloc(layout) }),
        }
        ARMED.store(false, Relaxed);
    }
    let (t1, w1) = stats();
    let l1 = pool.level();
    while chain != 0 {
        let next = unsafe { *(chain as *const usize) };
        unsafe { alloc::alloc::dealloc(chain as *mut u8, layout); }
        chain = next;
    }
    if !res.is_null() { unsafe { alloc::alloc::dealloc(res, layout); } }
    let used = l0 - l1; // pages the pool gave away
    match what {
        b"used" if class => { if t1 == t0 { return Err(-12); } bad(used != 1) }
        b"used" => { if res.is_null() { return Err(-12); } bad(t1 != t0 + 1 || used != 1 << order || w1 != w0) }
        b"empty" if class => { if chain == 0 && w1 == w0 { return Err(-12); } bad(t1 != t0 || w1 != w0 + 1 || used != 0) }
        b"empty" => { if res.is_null() { return Err(-12); } bad(t1 != t0 || w1 != w0 + 1 || used != 0) }
        b"atomic" => { if res.is_null() { return Err(-12); } bad(t1 != t0 + 1 || used != 1 << order || w1 != w0) }
        _ => if res.is_null() && w1 == w0 { Err(-12) } else { Err(-5) }, // atomic0: null, at once, is the answer
    }
}

fn inject(tg: u32, cmd: &[u8]) -> Result<(), ()> {
    let mut it = cmd.split(|b| b.is_ascii_whitespace()).filter(|s| !s.is_empty());
    let a = it.next().ok_or(())?;
    let arg = it.next();
    let skip = match it.next() { Some(v) if a == b"size" => parse_num(v).ok_or(())?, Some(_) => return Err(()), None => 0 };
    let (mode, n) = match (a, arg) {
        (b"atomic", Some(v)) => { ATOMIC.store(parse_num(v).ok_or(())? != 0, Relaxed); return Ok(()); }
        (b"nth", Some(v)) => (0, parse_num(v).ok_or(())?),
        (b"size", Some(v)) => (1, parse_num(v).ok_or(())?),
        (b"scatterfail", Some(v)) => { SCATTER_LEFT.store(parse_num(v).ok_or(())?, Relaxed); return Ok(()); }
        (b"scatter", Some(v)) => (6, parse_num(v).ok_or(())?),
        (b"locked", Some(v)) => (7, parse_num(v).ok_or(())?),
        (b"order", Some(v)) => (2, parse_num(v).ok_or(())?),
        (b"pages", Some(v)) => { arm_retry(tg, usize::MAX, parse_num(v).ok_or(())?); return Ok(()); }
        (b"pages", None) => {
            ARMED.store(false, Relaxed);
            MODE.store(2, Relaxed); TGID.store(tg, Relaxed); SHOWN.store(0, Relaxed); ORDER.store(0, Relaxed);
            ARMED.store(true, Relaxed);
            return Ok(());
        }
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
    match mode { 0 => LEFT.store(n, Relaxed), 1 => { SIZE.store(n, Relaxed); LEFT.store(skip, Relaxed); } _ => ORDER.store(n, Relaxed) }
    ARMED.store(true, Relaxed);
    Ok(())
}

/// `left size order lastleft fired_le64 fired_le512 fired_le4096 fired_big fired_order`.
pub fn status() -> [usize; 4 + NF] {
    let mut s = [0usize; 4 + NF];
    let on = ARMED.load(Relaxed);
    let m = MODE.load(Relaxed);
    s[0] = if on && (m == 0 || m == 3) { LEFT.load(Relaxed) } else { 0 };
    s[1] = if on && m == 1 { SIZE.load(Relaxed) } else { 0 };
    s[2] = if on && m == 2 { ORDER.load(Relaxed) } else { 0 };
    s[3] = LASTLEFT.load(Relaxed);
    for i in 0..NF { s[4 + i] = FIRED[i].load(Relaxed); }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The kernel's console, which a failed allocation is written to.
    #[unsafe(no_mangle)]
    extern "C" fn serial_write_byte_direct(_b: u8) {}

    /// `nth` fails the allocation it picked, and with a hook that says "under a lock" lists it once and serves it.
    #[test]
    fn a_place_under_a_lock_is_listed_and_served() {
        set_tgid_hook(|| 7);
        let try3 = || { inject(7, b"nth 2").unwrap(); [hit(12, usize::MAX), hit(12, usize::MAX), hit(12, usize::MAX)] };
        let fired = || FIRED.iter().map(|f| f.load(Relaxed)).sum::<usize>();
        assert_eq!((try3(), fired(), locked()), ([false, true, false], 1, 0));
        set_locked_hook(|size| size == 12);
        assert_eq!((try3(), fired(), locked()), ([false; 3], 2, 1));
        set_locked_hook(|_| false);
        assert_eq!((try3(), fired(), locked()), ([false, true, false], 3, 1));
        inject(7, b"0").unwrap();
        assert_eq!(status()[3], 0); // it was reached
        // `locked`: every request at a place that may not wait, and none elsewhere.
        inject(7, b"locked 1").unwrap();
        let may = &crate::slab::nofail::MAY_WAIT;
        let before = may.swap(true, Relaxed);
        assert_eq!([hit(12, usize::MAX), hit(5000, usize::MAX), hit(4096, 0)], [false; 3]);
        may.store(false, Relaxed);
        assert_eq!([hit(12, usize::MAX), hit(5000, usize::MAX), hit(4096, 0)], [true, true, false]);
        may.store(before, Relaxed);
        inject(7, b"0").unwrap();
    }
}
