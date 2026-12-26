//! lockdep-lite (irqsys lane I2, design §5): lock-order and IRQ-safety
//! checker. The logic is `lockdep-core` (host-tested); this file is the
//! kernel glue: the knob, the hooks, context queries, logging, `/proc/lockdep`.
//!
//! * `lockdep=0` (default): nothing is installed. The spin hook is one
//!   relaxed load (unset), every other hook site is one relaxed load of
//!   [`MODE`] (`on()`).
//! * `lockdep=1`: log each finding once, with the lock class and the two code
//!   sites. `lockdep=strict`: panic at the first finding.
//!
//! Lock class = the key given at the acquire (`spin::held::LockKey`: a static that
//! all locks of one kind share, e.g. the rings of all pipes), or else the lock word's address (a static, or one
//! heap object) with the first acquire's `file:line` as its name. Two locks of one key held together are a finding,
//! unless the second acquire is marked (`LD_NESTED`) and says which one comes first. Give a key to every kind that
//! has more than a few locks: `/proc/lockdep` names the sites that made most classes. Hooked: every vendored
//! `spin::Mutex` (`held::set_lockdep_hook`), `RawSpinLock`/`KSpinLock`,
//! `cpuq` RQ locks, `FB_IN_WRITE`, `irq_save`/`irq_restore` pairs, the
//! `QUIESCE_TGID` slot (checked, not held), `irq_window`/`irq_halt_until`,
//! IRQ entry/exit, syscall exit. Not hooked yet: `spin::RwLock` and the
//! per-module `spin` copies (they need the I1a `kapi_irqoff_lock_*` ABI; so no key or site
//! in a module that can be unloaded gets into the tables),
//! `TrackedMutex` (sleeping; `might_sleep` covers it), NMI/#MC entry (the
//! flag and `call_once` check exist: `nmi_enter`/`nmi_exit`).

use core::fmt::Write;
use core::panic::Location;
use core::sync::atomic::{AtomicBool, AtomicU32, Ordering::Relaxed};
use lockdep_core::{Core, Ctx, Lock, Out, Report, HANDROLLED, IRQSAFE, KEYED, PLAIN, SLEEPSLOT};
use spin::held::LockKey;

use crate::MAX_CPUS;

static CORE: Core = Core::new();
/// 0 off, 1 log, 2 strict.
static MODE: AtomicU32 = AtomicU32::new(0);
static NMI: [AtomicBool; MAX_CPUS] = [const { AtomicBool::new(false) }; MAX_CPUS];
/// Re-entrancy guard (a report or panic path may take hooked locks).
/// Set while a deliberate self-test violation runs (marks its log lines).
static SELFTEST: AtomicBool = AtomicBool::new(false);
static BUSY: [AtomicBool; MAX_CPUS] = [const { AtomicBool::new(false) }; MAX_CPUS];

extern "C" {
    fn arch_irqs_enabled() -> bool;
}

/// Checker active (`lockdep=1|strict`)?
#[inline(always)]
pub fn on() -> bool { MODE.load(Relaxed) != 0 }

#[inline(always)]
fn cpu() -> usize { (unsafe { crate::cpu_id() }).min(MAX_CPUS - 1) }

#[inline]
fn ctx(c: usize) -> Ctx {
    Ctx { in_irq: crate::irqctx::in_irq(), irq_on: unsafe { arch_irqs_enabled() }, in_nmi: NMI[c].load(Relaxed) }
}

#[inline]
fn site(loc: Option<&'static Location<'static>>) -> usize { loc.map_or(0, |l| l as *const _ as usize) }

/// Run `f` unless this CPU is already inside the checker.
#[inline]
fn guarded(f: impl FnOnce(usize, &mut Out)) {
    let c = cpu();
    if BUSY[c].swap(true, Relaxed) { return; }
    let mut o = Out::new();
    f(c, &mut o);
    BUSY[c].store(false, Relaxed);
    if o.n != 0 { report(&o); }
}

/// Apply `lockdep=<0|1|strict>` from the kernel command line and install the
/// spin hook. Call once, early (after `spinheld::init`).
pub fn init(cmd: &str) {
    for t in cmd.split_ascii_whitespace() {
        match t {
            "lockdep=1" | "lockdep=on" | "lockdep=log" => MODE.store(1, Relaxed),
            "lockdep=strict" | "lockdep=2" => MODE.store(2, Relaxed),
            "lockdep=0" | "lockdep=off" => MODE.store(0, Relaxed),
            _ => {}
        }
    }
    if on() {
        spin::held::set_lockdep_hook(spin_hook);
        crate::irqctx::raw_log(if MODE.load(Relaxed) == 2 { "[LOCKDEP] on (strict)\n" } else { "[LOCKDEP] on (log)\n" });
    }
}

/// Current mode: 0 off, 1 log, 2 strict.
pub fn mode() -> u32 { MODE.load(Relaxed) }

/// Switch the mode at run time (ktest).
pub fn set_mode(m: u32) {
    MODE.store(m, Relaxed);
    if m != 0 { spin::held::set_lockdep_hook(spin_hook); }
}

fn spin_hook(ev: u8, addr: usize, key: Option<&'static LockKey>, loc: Option<&'static Location<'static>>) {
    if !on() { return; }
    let l = Lock { nested: ev == spin::held::LD_NESTED, ..lock(addr, key) };
    match ev {
        spin::held::LD_ENTER | spin::held::LD_NESTED => acquire(l, PLAIN, loc, true),
        spin::held::LD_TRY => acquire(l, PLAIN, loc, false),
        _ => release(addr),
    }
}

#[inline]
fn lock(addr: usize, key: Option<&'static LockKey>) -> Lock { Lock { addr, key: key.map_or(0, |k| k as *const _ as usize), nested: false, rank: 0 } }

#[inline]
fn acquire(l: Lock, kind: u32, loc: Option<&'static Location<'static>>, blocking: bool) {
    let s = site(loc);
    guarded(|c, o| CORE.acquire(c, l, kind, s, ctx(c), blocking, o));
}

/// Release of the lock at `addr`, with a key or without.
#[inline]
pub fn release(addr: usize) {
    let c = cpu();
    if BUSY[c].swap(true, Relaxed) { return; }
    CORE.release(c, addr);
    BUSY[c].store(false, Relaxed);
}

/// IRQ-safe lock (`RawSpinLock`/`KSpinLock`): taken after `irq_save`.
#[inline]
#[track_caller]
pub fn acquire_irqsafe(addr: usize, blocking: bool) { acquire(Lock::at(addr), IRQSAFE, Some(Location::caller()), blocking) }

/// [`acquire_irqsafe`] of one of many locks of a kind.
#[inline]
#[track_caller]
pub fn acquire_irqsafe_keyed(addr: usize, key: &'static LockKey, blocking: bool) { acquire(lock(addr, Some(key)), IRQSAFE, Some(Location::caller()), blocking) }

/// A hand-rolled lock (cpuq RQ, `FB_IN_WRITE`).
#[inline]
#[track_caller]
pub fn acquire_handrolled(addr: usize, blocking: bool) { acquire(Lock::at(addr), HANDROLLED, Some(Location::caller()), blocking) }

/// A sleep-style ownership slot (`QUIESCE_TGID`, AS `busy`): checked at
/// acquire (never in IRQ; the caller must hold nothing) but not kept on the
/// held stack, since its owner migrates between CPUs. `must_hold_nothing`
/// asserts the caller's `held == 0` / `depth == 0` precondition.
#[track_caller]
pub fn slot_acquire(key: usize, must_hold_nothing: bool) {
    let s = Location::caller() as *const _ as usize;
    guarded(|c, o| {
        if must_hold_nothing { CORE.assert_clear(c, key, SLEEPSLOT, s, o); }
        CORE.acquire(c, Lock::at(key), SLEEPSLOT, s, ctx(c), true, o);
        CORE.release(c, key);
    });
}

/// `irq_save` returned `flags`. Not counted inside the checker, like the restore that belongs to it.
#[inline]
pub fn note_save(flags: usize, loc: &'static Location<'static>) {
    let c = cpu();
    if BUSY[c].load(Relaxed) { return; }
    CORE.irq_save(c, flags, loc as *const _ as usize);
}

/// About to `irq_restore(flags)`.
#[inline]
pub fn note_restore(flags: usize, loc: &'static Location<'static>) {
    let s = loc as *const _ as usize;
    guarded(|c, o| CORE.irq_restore(c, flags, s, o));
}

/// An IRQ window opens (`irq_window`, `irq_halt_until`, an IRQ-open spin).
#[inline]
#[track_caller]
pub fn window() {
    if !on() { return; }
    let s = Location::caller() as *const _ as usize;
    guarded(|c, o| CORE.window(c, s, o));
}

/// Hard-IRQ entry (after `irqctx::irq_enter`'s count). An interrupt that hits this CPU inside the
/// checker is not followed at all: `guarded` leaves out its exit, so its entry must not count
/// either. (It did: after `IRQ_NEST_MAX` such interrupts every lock the interrupted code held was
/// printed as held at irq-exit, and a save counted there was a finding at the next syscall exit.)
#[inline]
pub fn irq_enter() {
    if !on() { return; }
    let c = cpu();
    if !BUSY[c].load(Relaxed) { CORE.irq_enter(c); }
}

/// Hard-IRQ exit (before `irqctx::irq_exit`'s count).
#[inline]
pub fn irq_exit() {
    if !on() { return; }
    let s = 1usize; // "IRQ exit"; the class's own site is in the report
    guarded(|c, o| { dump_held(c, "irq-exit", CORE.irq_mark_depth(c)); CORE.irq_exit(c, s, o) });
}

/// Syscall exit: nothing held and no `irq_save` pending. (The IF-vs-frame
/// compare of rule 4 is meaningful only once syscalls run with IRQs on, I1b.)
#[inline]
pub fn syscall_exit() {
    if !on() { return; }
    guarded(|c, o| { dump_held(c, "syscall-exit", 0); CORE.check_exit(c, 2, true, true, o) });
}

/// Print the CPU's held-lock stack (class + first-acquire site) when it
/// holds more than `from` entries, ahead of the leak report it explains.
fn dump_held(c: usize, what: &str, from: usize) {
    let mut i = from;
    if CORE.held_at(c, i).is_none() { return; }
    let _ = write!(Raw, "[LOCKDEP] held at {} on cpu {}:\n", what, c);
    while let Some((k, kind, site)) = CORE.held_at(c, i) {
        let _ = write!(Raw, "[LOCKDEP]   #{} class ", i);
        fmt_class(&mut Raw, k, kind);
        let _ = Raw.write_str(" acquired at ");
        fmt_site(&mut Raw, site);
        let _ = Raw.write_str("\n");
        i += 1;
    }
}

/// An interrupt that arrives while this CPU is inside the checker, with an `irq_save` pair in its
/// handler, leaves nothing counted (ktest). The caller has IRQs masked.
pub fn selftest_irq_inside() -> bool {
    let c = cpu();
    let before = CORE.pending(c);
    BUSY[c].store(true, Relaxed);
    irq_enter();
    note_save(0, Location::caller());
    note_restore(0, Location::caller());
    irq_exit();
    BUSY[c].store(false, Relaxed);
    CORE.pending(c) == before
}

pub fn nmi_enter() { NMI[cpu()].store(true, Relaxed); }
pub fn nmi_exit() { NMI[cpu()].store(false, Relaxed); }

/// `Once::call_once` in IRQ/NMI context is a finding.
#[track_caller]
pub fn call_once(key: usize) {
    if !on() { return; }
    let s = Location::caller() as *const _ as usize;
    guarded(|c, o| CORE.call_once(key, s, ctx(c), o));
}

// ── reporting ───────────────────────────────────────────────────────────────

struct Raw;
impl Write for Raw {
    fn write_str(&mut self, s: &str) -> core::fmt::Result { crate::irqctx::raw_log(s); Ok(()) }
}

fn fmt_site(w: &mut impl Write, s: usize) {
    match s {
        0 => { let _ = w.write_str("-"); }
        1 => { let _ = w.write_str("irq-exit"); }
        2 => { let _ = w.write_str("syscall-exit"); }
        _ => {
            let l = unsafe { &*(s as *const Location<'static>) };
            let f = l.file();
            let f = f.rsplit_once("/src/").map_or(f, |(_, t)| t);
            let _ = write!(w, "{}:{}", f, l.line());
        }
    }
}

/// The name of a class with a key, the address of any other; and its kind.
fn fmt_class(w: &mut impl Write, key: usize, kind: u32) {
    let _ = if kind & KEYED != 0 {
        // SAFETY: with KEYED the key came from a `&'static LockKey`, in the kernel's own image (see `LockKey`).
        write!(w, "\"{}\"", unsafe { &*(key as *const LockKey) }.0)
    } else {
        write!(w, "{:#x}", key)
    };
    let _ = write!(w, " ({})", lockdep_core::kind_text(kind));
}

fn fmt_report(w: &mut impl Write, r: &Report) {
    let tag = if SELFTEST.load(Relaxed) { "[LOCKDEP-SELFTEST]" } else { "[LOCKDEP]" };
    let _ = write!(w, "{} {}: ", tag, lockdep_core::rule_text(r.rule));
    if r.key != 0 {
        let _ = w.write_str("class ");
        fmt_class(w, r.key, r.kind);
        let _ = w.write_str(" ");
    }
    let _ = w.write_str("at ");
    fmt_site(w, r.site_a);
    if r.site_b != 0 {
        let _ = w.write_str(" vs ");
        fmt_site(w, r.site_b);
    }
    let _ = w.write_str("\n");
}

/// Fills a slice with the return addresses of its caller's stack and says how many: the architecture's walk (`set_backtrace`).
static BACKTRACE: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);
pub fn set_backtrace(f: fn(&mut [u64]) -> usize) { BACKTRACE.store(f as usize, Relaxed); }

/// Who took the lock: the site alone may be in a function that everything calls. Raw addresses, for addr2line.
fn print_callers() {
    let f = BACKTRACE.load(Relaxed);
    if f == 0 { return; }
    // SAFETY: only `set_backtrace` stores here.
    let f: fn(&mut [u64]) -> usize = unsafe { core::mem::transmute(f) };
    let mut bt = [0u64; 24];
    let n = f(&mut bt).min(bt.len());
    // The spaces keep the line from being taken for a finding of its own (runtests.py).
    let _ = Raw.write_str("[LOCKDEP]   bt:");
    for a in &bt[..n] { let _ = write!(Raw, " {:016x}", a); }
    let _ = Raw.write_str("\n");
}

fn report(o: &Out) {
    for r in &o.r[..o.n] { fmt_report(&mut Raw, r); }
    if !SELFTEST.load(Relaxed) { print_callers(); }
    if MODE.load(Relaxed) == 2 && !SELFTEST.load(Relaxed) { panic!("[LOCKDEP] strict: finding above"); }
}

// ── /proc/lockdep ───────────────────────────────────────────────────────────

/// Render `/proc/lockdep`: summary, reports, classes with IRQ-usage flags,
/// order edges.
pub fn render(s: &mut impl core::fmt::Write) {
    let _ = writeln!(s, "lockdep {} classes {} edges {} overflow {} edge_full {} stack_overflow {} nonnested {} reports {} evicted {} suppressed {}",
        match MODE.load(Relaxed) { 0 => "off", 1 => "log", _ => "strict" },
        CORE.nclasses(), CORE.nedges(), CORE.overflow(), CORE.edge_full(), CORE.stack_overflow(), CORE.nonnested(), CORE.nreports(), CORE.evicted(), CORE.suppressed());
    let mut i = 0;
    while let Some(r) = CORE.report_at(i) { fmt_report(s, &r); i += 1; }
    let _ = writeln!(s, "# classes: addr kind flags(I=blocking-in-irq t=try-only-in-irq O=held-irq-on W=across-window) site");
    for i in 0..lockdep_core::NCLASS {
        if let Some((k, kind, f, site)) = CORE.class_at(i) {
            if f == 0 && kind == PLAIN { continue; } // quiet plain classes: not interesting
            fmt_class(s, k, kind);
            let _ = write!(s, " {}{}{} ",
                if f & 8 != 0 { 'I' } else if f & 1 != 0 { 't' } else { '-' }, if f & 2 != 0 { 'O' } else { '-' }, if f & 4 != 0 { 'W' } else { '-' });
            fmt_site(s, site);
            let _ = s.write_str("\n");
        }
    }
    // Which acquire sites made the classes: a table that fills up is nearly always a few places that lock objects which come and go.
    let mut by_site: alloc::vec::Vec<(usize, u32)> = alloc::vec::Vec::new();
    for i in 0..lockdep_core::NCLASS {
        if let Some((_, _, _, site)) = CORE.class_at(i) {
            match by_site.binary_search_by_key(&site, |e| e.0) {
                Ok(j) => by_site[j].1 += 1,
                // Without memory the list is shorter: reading the report must not stop the kernel.
                Err(j) => if by_site.try_reserve(1).is_ok() { by_site.insert(j, (site, 1)) },
            }
        }
    }
    by_site.sort_unstable_by(|a, b| b.1.cmp(&a.1));
    let _ = writeln!(s, "# sites: classes by first acquire site, the 12 most");
    for (site, n) in by_site.iter().take(12) {
        let _ = write!(s, "site {} ", n);
        fmt_site(s, *site);
        let _ = s.write_str("\n");
    }
    let _ = writeln!(s, "# edges (IRQ-class order): from -> to");
    for i in 0..lockdep_core::NEDGE {
        if let Some([a, b]) = CORE.edge_at(i) {
            fmt_class(s, a.0, a.1);
            let _ = s.write_str(" -> ");
            fmt_class(s, b.0, b.1);
            let _ = s.write_str("\n");
        }
    }
}

/// Findings recorded so far (all rules).
pub fn nreports() -> u32 { CORE.nreports() }

/// Mark deliberate-violation log lines (`[LOCKDEP-SELFTEST]`, never panics).
pub fn selftest_mark(on: bool) { SELFTEST.store(on, Relaxed); }

// ── self-test (ktest, only runs with the knob on) ──────────────────────────

/// One seeded violation per rule against private test classes, each of which
/// must be reported, plus the correct variants, which must stay silent.
/// Returns `(checks, failures)`. Uses a private `Core` so the real tables
/// stay clean; the report/strict path is not exercised.
pub fn selftest() -> (u32, u32) {
    use lockdep_core::*;
    let core = alloc::boxed::Box::<Core>::new_uninit();
    // All-zero is the valid initial state of every field.
    let core: alloc::boxed::Box<Core> = unsafe {
        let mut b = core;
        core::ptr::write_bytes(b.as_mut_ptr(), 0, 1);
        b.assume_init()
    };
    let (mut n, mut bad) = (0u32, 0u32);
    let mut chk = |ok: bool| { n += 1; if !ok { bad += 1; } };
    let task_on = Ctx { in_irq: false, irq_on: true, in_nmi: false };
    let task_off = Ctx { in_irq: false, irq_on: false, in_nmi: false };
    let irq = Ctx { in_irq: true, irq_on: false, in_nmi: false };
    let nmi = Ctx { in_irq: false, irq_on: false, in_nmi: true };
    let acq = |k: usize, kind: u32, ctx: Ctx, b: bool| { let mut o = Out::new(); core.acquire(0, Lock::at(k), kind, 0x10, ctx, b, &mut o); o };
    // R1: plain lock taken from an IRQ handler.
    chk(acq(0x1000, PLAIN, irq, true).has(R_IRQ_TAKES_PLAIN));
    chk(acq(0x1100, IRQSAFE, irq, true).n == 0);
    // R2: taken in IRQ and held with IRQs on (both orders).
    let _ = acq(0x2000, PLAIN, irq, true); core.release(0, 0x2000);
    chk(acq(0x2000, PLAIN, task_on, true).has(R_IRQ_ON_VS_IN_IRQ));
    core.release(0, 0x2000);
    chk(acq(0x2100, IRQSAFE, task_off, true).n == 0);
    // R3: IRQ-taken lock held across a window.
    let _ = acq(0x3000, IRQSAFE, irq, true); core.release(0, 0x3000);
    let _ = acq(0x3000, IRQSAFE, task_off, true);
    let mut o = Out::new(); core.window(0, 0x20, &mut o); chk(o.has(R_ACROSS_WINDOW));
    core.release(0, 0x3000);
    // R4: leak at IRQ exit.
    core.irq_enter(0);
    let _ = acq(0x4000, IRQSAFE, irq, true);
    let mut o = Out::new(); core.irq_exit(0, 1, &mut o); chk(o.has(R_LEAK));
    // R6: ABBA between handler and task.
    let _ = acq(0x6000, IRQSAFE, irq, true); let _ = acq(0x6100, IRQSAFE, irq, true);
    core.release(0, 0x6100); core.release(0, 0x6000);
    let _ = acq(0x6100, IRQSAFE, task_off, true);
    chk(acq(0x6000, IRQSAFE, task_off, true).has(R_ORDER));
    core.release(0, 0x6000); core.release(0, 0x6100);
    // R6 with a kind: the two orders come from different locks of it, without interrupts. R9: two of a kind, without and with the mark.
    let of = |addr: usize, nested: bool| { let mut o = Out::new(); core.acquire(1, Lock { addr, key: 0x9000, nested, rank: 0 }, PLAIN, 0x20, task_off, true, &mut o); o };
    let other = || { let mut o = Out::new(); core.acquire(1, Lock::at(0x9100), PLAIN, 0x21, task_off, true, &mut o); o };
    let _ = of(0x9200, false); chk(other().n == 0);
    core.release(1, 0x9100); core.release(1, 0x9200);
    let _ = other(); chk(of(0x9300, false).has(R_ORDER));
    core.release(1, 0x9100);
    chk(of(0x9400, true).n == 0);
    chk(of(0x9500, false).has(R_SAME_KEY));
    // R7: blocking lock in NMI.
    chk(acq(0x7000, PLAIN, nmi, true).has(R_NMI));
    // R8: non-nested irq_restore.
    core.irq_save(0, 0x202, 1); core.irq_save(0, 0x002, 2);
    let mut o = Out::new(); core.irq_restore(0, 0x202, 3, &mut o); chk(o.has(R_NONNESTED));
    (n, bad)
}
