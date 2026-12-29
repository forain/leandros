//! Lock-free wedge diagnostics (lane piwedge, Raspberry Pi 5 bring-up).
//!
//! The tick watchdog (`watchdog_scan` in lib.rs) already notices a CPU that
//! stopped taking timer interrupts, but it prints through the console stage
//! (`arch_serial_putc` -> per-CPU stage -> `OUTBOX` spin lock -> framebuffer
//! mirror). When the stuck CPU holds any of those, or every CPU ends up
//! spinning behind it, the report itself wedges and the machine goes silent
//! with nothing on the UART. This module is the part that must not depend on
//! anything the stuck CPU could hold:
//!
//! * per-CPU IRQ trail (last INTID, IRQ count, interrupted PC) written by the
//!   arch IRQ entry with relaxed stores;
//! * a few subsystem stage markers (brcmf data path, SDIO host command, net
//!   glue) drivers update on every state change;
//! * an SPI storm detector (one INTID taken back to back without any other
//!   SPI in between, more than [`STORM_LIMIT`] times inside one second);
//! * a contended-spin probe for lock loops ([`Spin`]): a CPU spinning for
//!   more than 2 s prints itself, so even "every CPU is spinning" speaks;
//! * a printer that goes straight to the UART data register through
//!   `arch_wedge_putc` (bounded FIFO wait, no lock, no allocation).
//!
//! Everything is gated by [`enabled`] (one relaxed load). It is switched on by
//! default on the rpi5 build and with `wedge=1` on the command line elsewhere,
//! so x86_64/QEMU pay one predictable branch per IRQ and per marker.
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering::{Acquire, Relaxed, Release}};

use crate::MAX_CPUS;

static ON: AtomicBool = AtomicBool::new(false);

#[inline(always)]
pub fn enabled() -> bool { ON.load(Relaxed) }

pub fn set_enabled(on: bool) { ON.store(on, Relaxed); }

// ── raw printer ─────────────────────────────────────────────────────────────

extern "C" {
    /// One byte straight to the console UART: bounded FIFO wait, no lock, no
    /// klog, no framebuffer (kernel/src/main.rs).
    fn arch_wedge_putc(c: u8);
}

/// Serialises whole reports between CPUs, but never blocks for long: a
/// holder that is itself the wedged CPU must not silence the others.
static PRINTING: AtomicBool = AtomicBool::new(false);

struct Out { held: bool }

impl Out {
    fn begin() -> Out {
        for _ in 0..2_000_000u32 {
            if PRINTING.compare_exchange(false, true, Acquire, Relaxed).is_ok() { return Out { held: true }; }
            core::hint::spin_loop();
        }
        Out { held: false }
    }
    fn s(&self, m: &str) { for &b in m.as_bytes() { put(b) } }
    fn n(&self, v: u64) { fmt_dec(v, &mut |b| put(b)); }
    fn h(&self, v: u64) { fmt_hex(v, &mut |b| put(b)); }
}

impl Drop for Out {
    fn drop(&mut self) { if self.held { PRINTING.store(false, Release); } }
}

#[inline]
fn put(b: u8) {
    #[cfg(not(test))]
    unsafe { arch_wedge_putc(b) }
    #[cfg(test)]
    let _ = b;
}

pub fn fmt_dec(mut v: u64, f: &mut dyn FnMut(u8)) {
    let mut buf = [0u8; 20];
    let mut i = 0;
    loop {
        buf[i] = b'0' + (v % 10) as u8;
        v /= 10;
        i += 1;
        if v == 0 { break; }
    }
    while i > 0 { i -= 1; f(buf[i]); }
}

pub fn fmt_hex(v: u64, f: &mut dyn FnMut(u8)) {
    f(b'0'); f(b'x');
    let mut started = false;
    for k in (0..16).rev() {
        let d = ((v >> (k * 4)) & 0xf) as u8;
        if d != 0 || started || k == 0 {
            started = true;
            f(if d < 10 { b'0' + d } else { b'a' + d - 10 });
        }
    }
}

/// Raw text for callers that format their own line (lib.rs watchdog).
pub fn raw_str(m: &str) { for &b in m.as_bytes() { put(b) } }
pub fn raw_dec(v: u64) { fmt_dec(v, &mut |b| put(b)); }
pub fn raw_hex(v: u64) { fmt_hex(v, &mut |b| put(b)); }

fn now_ms() -> u64 {
    #[cfg(not(test))]
    { crate::monotonic_ns() / 1_000_000 }
    #[cfg(test)]
    { test_clock::NOW_MS.load(Relaxed) }
}

#[cfg(test)]
pub mod test_clock {
    pub static NOW_MS: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
}

fn me() -> usize {
    #[cfg(not(test))]
    { (unsafe { crate::cpu_id() }).min(MAX_CPUS - 1) }
    #[cfg(test)]
    { 0 }
}

// ── per-CPU IRQ trail + storm detector ──────────────────────────────────────

static LAST_IRQ: [AtomicU32; MAX_CPUS] = [const { AtomicU32::new(u32::MAX) }; MAX_CPUS];
static IRQ_N: [AtomicU64; MAX_CPUS] = [const { AtomicU64::new(0) }; MAX_CPUS];
static LAST_ELR: [AtomicU64; MAX_CPUS] = [const { AtomicU64::new(0) }; MAX_CPUS];
/// `monotonic_ns / 1e6` at the last IRQ taken on the CPU (0 = none yet).
static LAST_MS: [AtomicU64; MAX_CPUS] = [const { AtomicU64::new(0) }; MAX_CPUS];
/// Last SPI on this CPU, how many times in a row, and the counter value when
/// the run started.
static RUN_ID: [AtomicU32; MAX_CPUS] = [const { AtomicU32::new(u32::MAX) }; MAX_CPUS];
static RUN_N: [AtomicU32; MAX_CPUS] = [const { AtomicU32::new(0) }; MAX_CPUS];
static RUN_T0: [AtomicU64; MAX_CPUS] = [const { AtomicU64::new(0) }; MAX_CPUS];
/// Back-to-back takes of one SPI within one second that count as a storm.
/// A real level-triggered storm runs at hundreds of thousands per second;
/// the busiest legitimate Pi source (the SD card) stays far below this and is
/// interleaved with other SPIs anyway.
pub const STORM_LIMIT: u32 = 50_000;
pub static STORMS: AtomicU32 = AtomicU32::new(0);

/// IRQ entry (arch, any CPU, IRQs masked). `now`/`per_s` are the arch
/// counter and its frequency. Returns true when `id` (an SPI, >= 32) is
/// storming: the caller masks it, and this has printed the one line for it.
#[inline]
pub fn irq_note(cpu: usize, id: u32, elr: u64, now: u64, per_s: u64) -> bool {
    let c = cpu.min(MAX_CPUS - 1);
    irq_trail(c, id, elr);
    if !enabled() { return false; }
    // Timer PPIs and IPIs neither count nor break a run: the GIC keeps
    // delivering the (lower-numbered) timer in the middle of an SPI storm.
    if id < 32 || id >= 1020 { return false; }
    storm_step(c, id, now, per_s)
}

/// Always-on part of the IRQ trail (per-CPU words, plain load+store: only
/// the owning CPU writes): last INTID, count, interrupted PC, time. It is what
/// lets the tick watchdog say where a CPU was and when it last took any IRQ.
#[inline]
pub fn irq_trail(c: usize, id: u32, elr: u64) {
    LAST_IRQ[c].store(id, Relaxed);
    IRQ_N[c].store(IRQ_N[c].load(Relaxed).wrapping_add(1), Relaxed);
    LAST_ELR[c].store(elr, Relaxed);
    LAST_MS[c].store(now_ms().max(1), Relaxed);
}

// ── late timer ticks ────────────────────────────────────────────────────────

/// A tick this long after the one before it is kept (the period is 10 ms).
pub const LATE_TICK_MS: u64 = 50;
/// Late ticks kept for each CPU, so that a pause of a machine with many CPUs does not push out what came before.
const LATE_N: usize = 8;
const NO_STOLEN: u64 = u64::MAX;
/// When this CPU took its last tick (0 = none yet), and its stolen time then. Only the CPU itself writes them.
static TICK_NS: [AtomicU64; MAX_CPUS] = [const { AtomicU64::new(0) }; MAX_CPUS];
static TICK_STOLEN: [AtomicU64; MAX_CPUS] = [const { AtomicU64::new(NO_STOLEN) }; MAX_CPUS];
/// Its idle time then.
static TICK_IDLE: [AtomicU64; MAX_CPUS] = [const { AtomicU64::new(0) }; MAX_CPUS];
/// The newest late ticks of each CPU: number (0 while the rest is written), then the fields of `LateTick`. Only the CPU itself
/// writes its row, so an entry never has two writers.
static LATE: [[[AtomicU64; 11]; LATE_N]; MAX_CPUS] = [const { [const { [const { AtomicU64::new(0) }; 11] }; LATE_N] }; MAX_CPUS];
static LATE_COUNT: [AtomicU64; MAX_CPUS] = [const { AtomicU64::new(0) }; MAX_CPUS];
/// What the arch timer said of the tick it is about to report (`tick_timer`): `due_ms`, `ran_ms` and `open_ms` of `LateTick`.
static TICK_DUE: [AtomicU64; MAX_CPUS] = [const { AtomicU64::new(NO_STOLEN) }; MAX_CPUS];
static TICK_RAN: [AtomicU64; MAX_CPUS] = [const { AtomicU64::new(NO_STOLEN) }; MAX_CPUS];
// In a section of its own (`arch_aarch64::smp::KEY_TO_INDEX` says why).
#[cfg_attr(target_os = "none", link_section = ".data.tick_open")]
static TICK_OPEN: [AtomicU64; MAX_CPUS] = [const { AtomicU64::new(NO_STOLEN) }; MAX_CPUS];

/// A timer tick that came [`LATE_TICK_MS`] or more after the one before it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LateTick {
    /// Which one of this CPU, from 1.
    pub n: u64,
    pub gap_ms: u64,
    /// CLOCK_MONOTONIC when it came.
    pub at_ms: u64,
    /// The task that ran, or that had just stopped running; 0 on an idle CPU.
    pub pid: u32,
    pub idle: bool,
    /// Where the interrupt found the CPU (aarch64; 0 where nobody keeps it).
    pub pc: u64,
    /// How much of the gap the host reports as taken by others; None where it does not say.
    pub stolen_ms: Option<u64>,
    /// How long the timer's compare value had passed when the interrupt was taken (aarch64). About the gap: it was armed all the
    /// while and its interrupt waited. Near 0: it was armed late.
    pub due_ms: Option<u64>,
    /// How much of the gap the CPU executed instructions, by its cycle counter at its highest clock (aarch64, `sched.tickcyc=1`).
    /// About the gap: it ran with interrupts masked. Near 0: the host did not run it (or it slept). Some hypervisors (HVF) let the
    /// counter go on while the CPU is halted or not run: about the gap then says nothing.
    pub ran_ms: Option<u64>,
    /// How much of the gap the CPU was in its idle loop's halt.
    pub idle_ms: u64,
    /// How much of the gap the due timer interrupt waited while the CPU was in user code or in the idle loop's halt, with
    /// interrupts open and no kernel code executed meanwhile (aarch64, `sched.tickcyc=1`). About the gap: the machine did not run
    /// the CPU or did not deliver the interrupt. Near 0: nothing is known.
    pub open_ms: Option<u64>,
}

impl LateTick {
    /// Did the host keep the CPU from running for most (3/4) of the gap? None: no evidence either way. Every test that forgives a
    /// pause of the machine goes by this, so that a fault of the kernel (interrupts masked, a loop, a lost wakeup) is never one.
    ///
    /// Stolen time proves a pause; little of it proves nothing, as the host counts no time that it spends for the CPU itself (a page
    /// fault, an exit). The cycle counter tells both ways: this kernel halts a CPU only in the idle loop, so what is neither idle nor
    /// executed was not run. Where that counter goes on during a pause, `open_ms` proves one, so it goes first; it never speaks
    /// against one, as a pause may also hit the CPU inside the kernel. The cycle counter counts at the highest clock, so a CPU at a lower one seems to run less: hence 3/4.
    pub fn by_host(&self) -> Option<bool> {
        let most = |ms: u64| ms >= self.gap_ms - self.gap_ms / 4;
        if self.stolen_ms.is_some_and(most) || self.open_ms.is_some_and(most) { return Some(true); }
        self.ran_ms.map(|ran| most(self.gap_ms.saturating_sub(self.idle_ms).saturating_sub(ran)))
    }
}

/// The arch timer, right before it reports a tick of `cpu` (on that CPU, IRQs masked): see `LateTick::due_ms`, `ran_ms` and `open_ms`.
pub fn tick_timer(cpu: usize, due_ms: u64, ran_ms: Option<u64>, open_ms: Option<u64>) {
    let c = cpu.min(MAX_CPUS - 1);
    TICK_DUE[c].store(due_ms, Relaxed);
    TICK_RAN[c].store(ran_ms.unwrap_or(NO_STOLEN), Relaxed);
    TICK_OPEN[c].store(open_ms.unwrap_or(NO_STOLEN), Relaxed);
}

/// How long ago `cpu` took its last tick; 0 before the first one. From any CPU.
#[inline]
pub fn tick_age_ns(cpu: usize, now_ns: u64) -> u64 {
    let last = TICK_NS[cpu.min(MAX_CPUS - 1)].load(Relaxed);
    if last == 0 { 0 } else { now_ns.saturating_sub(last) }
}

fn said(v: u64) -> Option<u64> { (v != NO_STOLEN).then_some(v) }

/// At every timer tick, on the CPU itself with IRQs masked: the tick, if it is late. Tells a late wakeup apart afterwards: a CPU
/// that ticked in time was neither paused by the host nor running with interrupts masked, so the wakeup itself was late.
/// `stolen_ns`: the CPU's stolen time so far, None where the host does not say; `idle_ns`: its idle time so far.
pub fn tick_note(cpu: usize, now_ns: u64, pid: u32, idle: bool, stolen_ns: Option<u64>, idle_ns: u64) -> Option<LateTick> {
    let c = cpu.min(MAX_CPUS - 1);
    let last = TICK_NS[c].load(Relaxed);
    let stolen0 = TICK_STOLEN[c].load(Relaxed);
    let idle0 = TICK_IDLE[c].load(Relaxed);
    TICK_NS[c].store(now_ns, Relaxed);
    TICK_IDLE[c].store(idle_ns, Relaxed);
    TICK_STOLEN[c].store(stolen_ns.unwrap_or(NO_STOLEN), Relaxed);
    let gap_ms = now_ns.saturating_sub(last) / 1_000_000;
    if last == 0 || gap_ms < LATE_TICK_MS { return None; }
    let stolen_ms = stolen_ns.filter(|_| stolen0 != NO_STOLEN).map(|s| s.saturating_sub(stolen0) / 1_000_000);
    let idle_ms = idle_ns.saturating_sub(idle0) / 1_000_000;
    let n = LATE_COUNT[c].load(Relaxed) + 1;
    let t = LateTick { n, gap_ms, at_ms: now_ns / 1_000_000, pid, idle, pc: LAST_ELR[c].load(Relaxed), stolen_ms, due_ms: said(TICK_DUE[c].load(Relaxed)), ran_ms: said(TICK_RAN[c].load(Relaxed)), idle_ms, open_ms: said(TICK_OPEN[c].load(Relaxed)) };
    let e = &LATE[c][(n - 1) as usize % LATE_N];
    e[0].store(0, Release);
    for (to, v) in e[1..].iter().zip([gap_ms, t.at_ms, pid as u64, idle as u64, t.pc, stolen_ms.unwrap_or(NO_STOLEN), TICK_DUE[c].load(Relaxed), TICK_RAN[c].load(Relaxed), idle_ms, TICK_OPEN[c].load(Relaxed)]) { to.store(v, Release); }
    e[0].store(n, Release);
    LATE_COUNT[c].store(n, Release);
    Some(t)
}

/// The late ticks that are kept, CPU by CPU, oldest first.
pub fn for_each_late_tick(mut f: impl FnMut(usize, LateTick)) {
    for c in 0..MAX_CPUS {
        let last = LATE_COUNT[c].load(Acquire);
        for n in last.saturating_sub(LATE_N as u64) + 1..=last {
            let e = &LATE[c][(n - 1) as usize % LATE_N];
            let v: [u64; 11] = core::array::from_fn(|i| e[i].load(Acquire));
            // Written anew meanwhile: the CPU has a newer one there.
            if v[0] != n || e[0].load(Acquire) != n { continue; }
            f(c, LateTick { n, gap_ms: v[1], at_ms: v[2], pid: v[3] as u32, idle: v[4] != 0, pc: v[5], stolen_ms: said(v[6]), due_ms: said(v[7]), ran_ms: said(v[8]), idle_ms: v[9], open_ms: said(v[10]) });
        }
    }
}

fn storm_step(c: usize, id: u32, now: u64, per_s: u64) -> bool {
    if RUN_ID[c].load(Relaxed) != id {
        RUN_ID[c].store(id, Relaxed);
        RUN_N[c].store(1, Relaxed);
        RUN_T0[c].store(now, Relaxed);
        return false;
    }
    let n = RUN_N[c].load(Relaxed) + 1;
    if n < STORM_LIMIT { RUN_N[c].store(n, Relaxed); return false; }
    let dt = now.wrapping_sub(RUN_T0[c].load(Relaxed));
    RUN_N[c].store(0, Relaxed);
    RUN_T0[c].store(now, Relaxed);
    if dt > per_s.max(1) { return false; }
    STORMS.fetch_add(1, Relaxed);
    let o = Out::begin();
    o.s("\n[WEDGE] irq storm: intid "); o.n(id as u64);
    o.s(" taken "); o.n(STORM_LIMIT as u64); o.s("x back to back in ");
    o.n(dt.saturating_mul(1000) / per_s.max(1)); o.s(" ms on cpu"); o.n(c as u64);
    o.s(", masked at the GIC; elr="); o.h(LAST_ELR[c].load(Relaxed));
    marks_into(&o);
    o.s("\n");
    true
}

// ── subsystem stage markers ─────────────────────────────────────────────────

pub const SLOT_BRCMF: usize = 0;
pub const SLOT_SDIO: usize = 1;
pub const SLOT_NET: usize = 2;
pub const SLOT_WM: usize = 3;
/// The net daemon: 1 = in a run of passes without parking (arg unused).
/// Cleared at every park, so "stuck" means it has not parked for STUCK_MS.
pub const SLOT_NETD: usize = 4;
/// Pi 5 pcie2/RP1 bring-up stage (`drivers::brcmstb_pcie`).
pub const SLOT_PCIE: usize = 5;
pub const N_SLOTS: usize = 6;
const SLOT_NAMES: [&str; N_SLOTS] = ["brcmf", "sdio", "net", "wm", "netd", "pcie"];

/// Code 0 = idle. The rest is the driver's own stage numbering, decoded at
/// print time by the namer it registered (or printed in hex).
static SLOT_CODE: [AtomicU32; N_SLOTS] = [const { AtomicU32::new(0) }; N_SLOTS];
static SLOT_CPU: [AtomicU32; N_SLOTS] = [const { AtomicU32::new(0) }; N_SLOTS];
static SLOT_MS: [AtomicU64; N_SLOTS] = [const { AtomicU64::new(0) }; N_SLOTS];
static SLOT_ARG: [AtomicU64; N_SLOTS] = [const { AtomicU64::new(0) }; N_SLOTS];
static SLOT_NAMER: [AtomicUsize; N_SLOTS] = [const { AtomicUsize::new(0) }; N_SLOTS];
/// SLOT_MS value of the episode already reported as stuck (one line each).
static SLOT_TOLD: [AtomicU64; N_SLOTS] = [const { AtomicU64::new(u64::MAX) }; N_SLOTS];

/// A slot not idle for this long is reported by the watchdog scan.
pub const STUCK_MS: u64 = 3_000;

pub fn set_namer(slot: usize, f: fn(u32) -> &'static str) {
    if slot < N_SLOTS { SLOT_NAMER[slot].store(f as usize, Relaxed); }
}

/// Record that `slot` entered stage `code` (0 = idle) with an argument
/// (command, length, ...). Relaxed stores; a no-op when disabled.
#[inline]
pub fn mark(slot: usize, code: u32, arg: u64) {
    if !enabled() || slot >= N_SLOTS { return; }
    SLOT_ARG[slot].store(arg, Relaxed);
    SLOT_CPU[slot].store(me() as u32, Relaxed);
    SLOT_MS[slot].store(now_ms(), Relaxed);
    SLOT_CODE[slot].store(code, Release);
}

fn slot_name(slot: usize, code: u32) -> Option<&'static str> {
    let f = SLOT_NAMER[slot].load(Relaxed);
    if f == 0 { return None; }
    let f: fn(u32) -> &'static str = unsafe { core::mem::transmute::<usize, fn(u32) -> &'static str>(f) };
    Some(f(code))
}

fn marks_into(o: &Out) {
    let now = now_ms();
    o.s(" |");
    for k in 0..N_SLOTS {
        let code = SLOT_CODE[k].load(Acquire);
        let t = SLOT_MS[k].load(Relaxed);
        if code == 0 && t == 0 { continue; }
        o.s(" "); o.s(SLOT_NAMES[k]); o.s("=");
        match slot_name(k, code) { Some(n) => o.s(n), None => o.h(code as u64) }
        o.s("/"); o.h(SLOT_ARG[k].load(Relaxed));
        o.s("@cpu"); o.n(SLOT_CPU[k].load(Relaxed) as u64);
        o.s(" "); o.n(now.saturating_sub(t)); o.s("ms");
    }
}

/// Watchdog scan (any live CPU, every 0.5 s): a non-idle slot older than
/// [`STUCK_MS`] is reported once per episode.
pub fn scan_slots() {
    if !enabled() { return; }
    let now = now_ms();
    for k in 0..N_SLOTS {
        if SLOT_CODE[k].load(Acquire) == 0 { continue; }
        let t = SLOT_MS[k].load(Relaxed);
        if now.saturating_sub(t) < STUCK_MS || SLOT_TOLD[k].swap(t, Relaxed) == t { continue; }
        let cpu = SLOT_CPU[k].load(Relaxed) as usize;
        let o = Out::begin();
        o.s("\n[WEDGE] "); o.s(SLOT_NAMES[k]); o.s(" stage stuck "); o.n(now.saturating_sub(t)); o.s(" ms on cpu"); o.n(cpu as u64);
        cpu_into(&o, cpu);
        marks_into(&o);
        o.s("\n");
    }
}

fn cpu_into(o: &Out, cpu: usize) {
    let c = cpu.min(MAX_CPUS - 1);
    o.s(" [cpu"); o.n(c as u64); o.s(" irq#");
    let id = LAST_IRQ[c].load(Relaxed);
    if id == u32::MAX { o.s("-"); } else { o.n(id as u64); }
    o.s(" n="); o.n(IRQ_N[c].load(Relaxed));
    o.s(" elr="); o.h(LAST_ELR[c].load(Relaxed)); o.s("]");
}

/// (last INTID, IRQ count, interrupted ELR) of `cpu`; INTID `u32::MAX` = none
/// (also when the wedge probes are off).
pub fn trail(cpu: usize) -> (u32, u64, u64) {
    let c = cpu.min(MAX_CPUS - 1);
    (LAST_IRQ[c].load(Relaxed), IRQ_N[c].load(Relaxed), LAST_ELR[c].load(Relaxed))
}

/// Extra fields for the watchdog's `[WDOG] cpuN took no timer tick` line.
pub fn wdog_extra(cpu: usize) {
    let o = Out { held: false };
    cpu_into(&o, cpu);
    // How long ago this CPU last took ANY interrupt (timer, IPI, device): old
    // = masked or not scheduled by the host; recent = IRQs open, timer dead.
    let t = LAST_MS[cpu.min(MAX_CPUS - 1)].load(Relaxed);
    o.s(" last_irq_ago_ms=");
    if t == 0 { o.s("never"); } else { o.n(now_ms().saturating_sub(t)); }
    if !enabled() { return; }
    marks_into(&o);
}

/// Full state of every online CPU plus the markers, one line each.
pub fn dump_all(ncpu: usize, why: &str) {
    let o = Out::begin();
    o.s("\n[WEDGE] "); o.s(why); o.s(" (seen from cpu"); o.n(me() as u64); o.s(")");
    for c in 0..ncpu.min(MAX_CPUS) { cpu_into(&o, c); }
    marks_into(&o);
    o.s("\n");
}

pub fn armed_banner(ncpu: usize) {
    if !enabled() { return; }
    let o = Out::begin();
    o.s("[WEDGE] armed: raw-UART stall/storm reports, cpus="); o.n(ncpu as u64);
    o.s(" storm>="); o.n(STORM_LIMIT as u64); o.s("/s stuck>="); o.n(STUCK_MS); o.s("ms\n");
}

// ── contended-spin probe ────────────────────────────────────────────────────

/// Put one in a lock's spin loop: `let mut sp = Spin::new(); loop { ...; sp.tick("RUN_QUEUE"); }`.
/// Costs a counter increment per iteration and a clock read every 64 Ki.
pub struct Spin { n: u32, t0: u64, told: bool }

/// Set by kexec's stop-and-jump: a `fn()` every contended spin calls now and
/// then, so a CPU spinning with IRQs masked still reaches the park page.
/// 0 = none. It may never return.
pub static PARK_HOOK: AtomicUsize = AtomicUsize::new(0);

/// Call `PARK_HOOK` if set (kexec stop-and-jump). Cheap: one atomic load.
#[inline]
pub fn park_check() {
    let h = PARK_HOOK.load(Relaxed);
    if h != 0 {
        // SAFETY: only ever set from a `fn()`.
        let f: fn() = unsafe { core::mem::transmute::<usize, fn()>(h) };
        f();
    }
}

/// Spinning this long on one lock is reported (once per wait).
pub const SPIN_REPORT_MS: u64 = 2_000;

impl Spin {
    pub const fn new() -> Spin { Spin { n: 0, t0: 0, told: false } }
    #[inline]
    pub fn tick(&mut self, what: &str) {
        self.n = self.n.wrapping_add(1);
        if self.n & 0xFF == 0 {
            let h = PARK_HOOK.load(Relaxed);
            if h != 0 {
                // SAFETY: only ever set from a `fn()`.
                let f: fn() = unsafe { core::mem::transmute::<usize, fn()>(h) };
                f();
            }
        }
        if self.n & 0xFFFF != 0 || !enabled() || self.told { return; }
        let now = now_ms();
        if self.t0 == 0 { self.t0 = now.max(1); return; }
        if now.saturating_sub(self.t0) < SPIN_REPORT_MS { return; }
        self.told = true;
        SPIN_REPORTS.fetch_add(1, Relaxed);
        #[cfg(not(test))]
        let n = crate::active_cpu_count();
        #[cfg(test)]
        let n = 1;
        let mut msg = [0u8; 96];
        let mut l = 0;
        for &b in b"cpu spinning >2 s for ".iter().chain(what.as_bytes()) {
            if l < msg.len() { msg[l] = b; l += 1; }
        }
        dump_all(n, core::str::from_utf8(&msg[..l]).unwrap_or("spin"));
    }
    pub fn reported(&self) -> bool { self.told }
}

pub static SPIN_REPORTS: AtomicU32 = AtomicU32::new(0);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_late_tick_is_kept_with_what_the_cpu_did() {
        const MS: u64 = 1_000_000;
        let kept = |cpu| { let mut v = std::vec::Vec::new(); for_each_late_tick(|c, t| if c == cpu { v.push(t) }); v };
        assert_eq!(tick_note(5, 1000 * MS, 7, false, Some(0), 0), None, "the first tick has none before it");
        assert_eq!(tick_note(5, 1010 * MS, 7, false, Some(0), 0), None);
        assert_eq!(tick_note(5, 1059 * MS, 7, false, Some(0), 0), None);
        assert!(kept(5).is_empty());
        irq_trail(5, 27, 0xabc);
        let late = LateTick { n: 1, gap_ms: 397, at_ms: 1456, pid: 9, idle: true, pc: 0xabc, stolen_ms: Some(300), due_ms: Some(387), ran_ms: Some(2), idle_ms: 380, open_ms: Some(386) };
        tick_timer(5, 387, Some(2), Some(386));
        assert_eq!(tick_note(5, 1456 * MS, 9, true, Some(300 * MS), 380 * MS), Some(late));
        assert_eq!(tick_note(5, 1466 * MS, 9, true, Some(300 * MS), 389 * MS), None, "the gap counts from the late tick on");
        // Another CPU has its own last tick and its own entries, of which the oldest make room.
        for i in 0..11 { tick_note(6, (100 + i * 100) * MS, 1, false, None, 0); }
        let v = kept(6);
        assert_eq!((v.len(), v[0].n, v[7].n, v[7].at_ms), (8, 3, 10, 1100));
        assert_eq!(kept(5), [late], "the late ticks of one CPU push out none of another");
        // Not 0: the host says nothing, or began to only after the tick before.
        assert_eq!((v[7].stolen_ms, v[7].due_ms, v[7].ran_ms, v[7].open_ms), (None, None, None, None));
        assert_eq!(tick_note(6, 2000 * MS, 1, false, Some(5000 * MS), 0).unwrap().stolen_ms, None);
        assert_eq!(tick_note(6, 2100 * MS, 1, false, Some(5000 * MS), 0).unwrap().stolen_ms, Some(0));
    }

    #[test]
    fn a_pause_by_the_host_is_told_from_a_fault_of_the_kernel() {
        let t = |gap_ms, stolen_ms, ran_ms, idle_ms| LateTick { n: 1, gap_ms, at_ms: 5000, pid: 9, idle: false, pc: 0, stolen_ms, due_ms: Some(gap_ms - 10), ran_ms, idle_ms, open_ms: Some(0) };
        assert_eq!(t(817, None, Some(1), 0).by_host(), Some(true), "neither idle nor executed");
        assert_eq!(t(400, Some(390), None, 0).by_host(), Some(true));
        // Interrupts masked in a loop, at the highest clock and at 3/5 of it.
        assert_eq!(t(817, None, Some(815), 0).by_host(), Some(false));
        assert_eq!(t(817, None, Some(490), 0).by_host(), Some(false));
        // Halted with a timer that never fired: the kernel's fault, however little it executed.
        assert_eq!(t(817, None, Some(1), 810).by_host(), Some(false));
        assert_eq!(t(817, Some(0), Some(1), 810).by_host(), Some(false));
        // Half of it: the rest is the kernel's.
        assert_eq!(t(800, None, Some(400), 0).by_host(), Some(false));
        // Nothing known, or little steal without cycles: not forgiven.
        assert_eq!(t(817, None, None, 0).by_host(), None);
        assert_eq!(t(3592, Some(746), None, 0).by_host(), None);
        // The due interrupt waited with interrupts open, on a machine whose cycle counter goes on during a pause; busy, then idle.
        let open = |open_ms, idle_ms| LateTick { open_ms: Some(open_ms), ..t(190, None, Some(189), idle_ms) }.by_host();
        assert_eq!((open(180, 0), open(180, 188)), (Some(true), Some(true)));
        // Most of the wait was in the kernel: not forgiven.
        assert_eq!((open(100, 0), open(0, 0)), (Some(false), Some(false)));
    }

    #[test]
    fn storm_needs_back_to_back_within_a_second() {
        set_enabled(true);
        let per_s = 1_000_000u64;
        // A storm: LIMIT takes of SPI 140 in 0.1 s, timer PPIs interleaved.
        let mut hit = false;
        for i in 0..STORM_LIMIT as u64 {
            if i % 1000 == 0 { assert!(!irq_note(1, 27, 0, i * 2, per_s)); }
            hit |= irq_note(1, 140, 0x1234, i * 2, per_s);
        }
        assert!(hit, "SPI storm with interleaved timer ticks not detected");
        // Busy but interleaved with another SPI: never a storm.
        for i in 0..(3 * STORM_LIMIT as u64) {
            let id = if i % 2 == 0 { 150 } else { 151 };
            assert!(!irq_note(2, id, 0, i, per_s));
        }
        // Back to back but spread over more than a second: not a storm.
        for i in 0..(2 * STORM_LIMIT as u64) {
            assert!(!irq_note(3, 160, 0, i * 100, per_s));
        }
    }

    #[test]
    fn spin_and_stuck_slot_report_once() {
        set_enabled(true);
        test_clock::NOW_MS.store(1000, Relaxed);
        let mut sp = Spin::new();
        for _ in 0..0x30000 { sp.tick("X"); }
        assert!(!sp.reported());
        test_clock::NOW_MS.store(3500, Relaxed);
        for _ in 0..0x30000 { sp.tick("X"); }
        assert!(sp.reported());
        // Same test (one shared fake clock): a stuck slot is told once.
        test_clock::NOW_MS.store(10_000, Relaxed);
        mark(SLOT_WM, 7, 0);
        test_clock::NOW_MS.store(14_000, Relaxed);
        SLOT_TOLD[SLOT_WM].store(u64::MAX, Relaxed);
        scan_slots();
        assert_eq!(SLOT_TOLD[SLOT_WM].load(Relaxed), 10_000);
        mark(SLOT_WM, 0, 0);
    }

    #[test]
    fn number_formatting() {
        let mut v = [0u8; 24];
        let mut l = 0;
        fmt_hex(0xffff_0000_8001_2340, &mut |b| { v[l] = b; l += 1; });
        assert_eq!(&v[..l], b"0xffff000080012340");
        l = 0;
        fmt_dec(0, &mut |b| { v[l] = b; l += 1; });
        assert_eq!(&v[..l], b"0");
    }
}
