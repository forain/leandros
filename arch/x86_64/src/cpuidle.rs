//! CPU idle states: HLT (default), POLL and MWAIT C-states (Kaby Lake / Skylake table).
//!
//! The scheduler's idle branch calls [`arch_cpu_idle`] with IRQs **masked**
//! after a failed pick. Three entry kinds:
//!
//!   * `hlt`   `sti; hlt; cli`: the historic path and the DEFAULT.
//!   * `poll`  `sti`, spin with `pause` until a resched is pending or the next
//!             timer event is due, `cli`.
//!   * `mwait` `monitor(IDLE_LINE[cpu])`, re-check need-resched, `mwait` with
//!             hint in EAX and ECX=1 (an interrupt breaks the wait even with
//!             IF=0), then `sti; nop; cli` to deliver whatever woke us.
//!
//! Lost-wakeup rules (design lapsmbus-pmc.md L6.4): IF stays 0 from the pick
//! to the MWAIT, ECX[0]=1, the pending flag is re-read after MONITOR, the
//! waker stores the monitored line AFTER `PREEMPT_NEEDED` and still always
//! sends the resched IPI, and the packed per-CPU flag array is never the
//! monitored address (a private cache line per CPU is).
//!
//! MWAIT is only used on bare metal Intel with the CPUID.5 interrupt-break
//! extension; a guest (hypervisor bit) refuses it and stays on HLT. States
//! deeper than C1E additionally need ARAT (the LAPIC timer keeps running) and
//! an invariant TSC, else the table is capped at C1E. The park loops
//! (`power.rs`, `smp.rs`, `s3.rs`, `kexec/exec_x86_64.rs`) must stay
//! `cli; hlt`: never MWAIT where memory may be overwritten by a new kernel.
//!
//! Knobs (kernel command line): `idle=hlt|mwait|poll` (`halt`/`nomwait` =
//! hlt), `cpuidle.off=1`, `cpuidle.max=N|NAME`, `intel_idle.max_cstate=N`,
//! `idle.max_latency_us=N`, `cpuidle.force=1` (TEST ONLY, honoured only in a
//! hypervisor guest: skips the vendor/model gates so QEMU can exercise the
//! MONITOR/MWAIT path; deep states stay off), `cpuidle.governor=teo|ladder` (default ladder:
//! the next timer event alone decides; `teo` also learns from wake-ups that
//! come before it, see `teo.rs`). `/proc/cpuidle` shows the states, the
//! per-CPU usage/time and, on the listed models, how long the whole package
//! was in each package C-state.

use core::fmt::Write;
use core::sync::atomic::{fence, AtomicBool, AtomicU32, AtomicU64, AtomicU8, Ordering};

use super::cpus::{self, MAX_CPUS};
use super::teo::{Limits, Teo};
use super::timer;

#[derive(Clone, Copy)]
struct State {
    name: &'static str,
    hint: u8,
    exit_us: u32,
    target_us: u32,
    /// Timer-stop class: needs ARAT and an invariant TSC.
    deep: bool,
}

/// Linux `skl_cstates`; index = sysfs state number (0 = POLL, 1 = C1 ...).
const TABLE: [State; 8] = [
    State { name: "C1",  hint: 0x00, exit_us: 2,   target_us: 2,    deep: false },
    State { name: "C1E", hint: 0x01, exit_us: 10,  target_us: 20,   deep: false },
    State { name: "C3",  hint: 0x10, exit_us: 70,  target_us: 100,  deep: true },
    State { name: "C6",  hint: 0x20, exit_us: 85,  target_us: 200,  deep: true },
    State { name: "C7s", hint: 0x33, exit_us: 124, target_us: 800,  deep: true },
    State { name: "C8",  hint: 0x40, exit_us: 200, target_us: 800,  deep: true },
    State { name: "C9",  hint: 0x50, exit_us: 480, target_us: 5000, deep: true },
    State { name: "C10", hint: 0x60, exit_us: 890, target_us: 5000, deep: true },
];
/// Number of stat slots: POLL + the table.
const NS: usize = TABLE.len() + 1;

/// The table as the governor wants it, index = state number (0 = POLL).
const LIMITS: [Limits; NS] = {
    let mut l = [Limits { target_ns: 0, exit_ns: 0 }; NS];
    let mut i = 1;
    while i < NS {
        l[i] = Limits { target_ns: TABLE[i - 1].target_us as u64 * 1000, exit_ns: TABLE[i - 1].exit_us as u64 * 1000 };
        i += 1;
    }
    l
};
/// Governor state of one CPU: touched only by that CPU, in `arch_cpu_idle` with IRQs masked.
#[repr(align(64))]
struct TeoCell(core::cell::UnsafeCell<Teo<NS>>);
unsafe impl Sync for TeoCell {}
static TEO: [TeoCell; MAX_CPUS] = [const { TeoCell(core::cell::UnsafeCell::new(Teo::new())) }; MAX_CPUS];

const MODE_HLT: u8 = 0;
const MODE_MWAIT: u8 = 1;
const MODE_POLL: u8 = 2;

/// Active entry kind; read on every idle entry.
static MODE: AtomicU8 = AtomicU8::new(MODE_HLT);
/// Bit i (1..=8) set: table state i-1 usable (passed gates and CPUID.5).
static USABLE: AtomicU32 = AtomicU32::new(0);
/// Deepest state index allowed by the knobs (1 = C1).
static MAX_IDX: AtomicU32 = AtomicU32::new(NS as u32 - 1);
/// Runtime `disable` mask (bit = state index), reserved for the sysfs writer.
static DISABLED: AtomicU32 = AtomicU32::new(0);
static MAX_LAT_US: AtomicU32 = AtomicU32::new(u32::MAX);
/// Nonzero once the MWAIT line exists, so `arch_cpuidle_kick` stays a load.
static KICK: AtomicBool = AtomicBool::new(false);
static GOV_TEO: AtomicBool = AtomicBool::new(false);
static FORCE: AtomicBool = AtomicBool::new(false);

/// `cpuidle.force=1`: see the module docs.
pub fn set_force(on: bool) { FORCE.store(on, Ordering::Relaxed); }

struct Knobs {
    idle: Option<&'static str>,
    off: bool,
    max: Option<&'static str>,
    intel_max: Option<u64>,
    lat: Option<u64>,
    gov: Option<&'static str>,
}
static mut KNOBS: Knobs = Knobs { idle: None, off: false, max: None, intel_max: None, lat: None, gov: None };

/// Command-line knobs, from the kernel before `arch_x86_64::init`.
pub fn configure(idle: Option<&'static str>, off: Option<&'static str>, max: Option<&'static str>,
                 intel_max: Option<u64>, lat: Option<u64>, gov: Option<&'static str>) {
    unsafe {
        KNOBS = Knobs { idle, off: matches!(off, Some(v) if v != "0"), max, intel_max, lat, gov };
    }
}

/// One monitored cache line per CPU, written by `arch_cpuidle_kick`.
#[repr(C, align(64))]
struct Line64(AtomicU64, [u8; 56]);
static IDLE_LINE: [Line64; MAX_CPUS] = [const { Line64(AtomicU64::new(0), [0; 56]) }; MAX_CPUS];

#[repr(align(64))]
struct CpuStat {
    usage: [AtomicU64; NS],
    tsc: [AtomicU64; NS],
}
static STAT: [CpuStat; MAX_CPUS] = [const { CpuStat {
    usage: [const { AtomicU64::new(0) }; NS],
    tsc: [const { AtomicU64::new(0) }; NS],
} }; MAX_CPUS];

#[inline(always)]
fn rdtsc() -> u64 { unsafe { core::arch::x86_64::_rdtsc() } }

fn tsc_to_ns(t: u64) -> u64 {
    let khz = timer::tsc_khz().max(1) as u128;
    ((t as u128 * 1_000_000) / khz) as u64
}

fn parse_state_idx(s: &str) -> Option<u32> {
    if let Ok(n) = s.parse::<u32>() { return Some(n); }
    if s == "C1-hlt" || s == "hlt" { return Some(0); }
    if s.eq_ignore_ascii_case("poll") { return Some(0); }
    for (i, t) in TABLE.iter().enumerate() {
        if s.eq_ignore_ascii_case(t.name) { return Some(i as u32 + 1); }
    }
    None
}

fn gov_name() -> &'static str { if GOV_TEO.load(Ordering::Relaxed) { "teo" } else { "ladder" } }

/// Package C-state residency counters of the models in the table: they count
/// at the TSC rate while every core and the package are in that state.
const PKG_CST: [(&str, u32); 7] = [("pc2", 0x60D), ("pc3", 0x3F8), ("pc6", 0x3F9), ("pc7", 0x3FA), ("pc8", 0x630), ("pc9", 0x631), ("pc10", 0x632)];

/// Bare-metal Intel in a model the table was made for.
fn known_model() -> Result<(), &'static str> {
    use core::arch::x86_64::__cpuid;
    let (v, l1) = (__cpuid(0), __cpuid(1));
    if !(v.ebx == 0x756e_6547 && v.edx == 0x4965_6e69 && v.ecx == 0x6c65_746e) { return Err("not Intel, no model table"); }
    let fam = (l1.eax >> 8) & 0xF;
    let model = ((l1.eax >> 4) & 0xF) | (((l1.eax >> 16) & 0xF) << 4);
    if fam != 6 || !matches!(model, 0x4E | 0x5E | 0x8E | 0x9E) { return Err("model not in the C-state table"); }
    Ok(())
}

/// Decide the mode and the usable table on the BSP (after the timer init).
pub fn init() {
    let k = unsafe { &*core::ptr::addr_of!(KNOBS) };
    if let Some(l) = k.lat { MAX_LAT_US.store(l.min(u32::MAX as u64) as u32, Ordering::Relaxed); }
    if let Some(g) = k.gov {
        match g { "ladder" => {}, "teo" => GOV_TEO.store(true, Ordering::Relaxed), _ => {} }
    }
    let mut max = NS as u32 - 1;
    if let Some(m) = k.max {
        match parse_state_idx(m) { Some(n) => max = max.min(n), None => cpus::log("[cpuidle] cpuidle.max: unknown state, ignored\n") }
    }
    if let Some(n) = k.intel_max { max = max.min(n.min(NS as u64) as u32); }
    MAX_IDX.store(max, Ordering::Relaxed);

    let want = match k.idle {
        Some("mwait") => MODE_MWAIT,
        Some("poll") => MODE_POLL,
        _ => MODE_HLT,
    };
    let mut mode = if k.off || max == 0 { MODE_HLT } else { want };
    let mut note = "";
    if mode == MODE_MWAIT {
        match probe_mwait() {
            Ok(()) => {}
            Err(why) => { mode = MODE_HLT; note = why; }
        }
    }
    MODE.store(mode, Ordering::Release);
    if mode == MODE_MWAIT { KICK.store(true, Ordering::Release); }

    let mut b = LineBuf { buf: [0; 256], n: 0 };
    let _ = write!(b, "[cpuidle] mode={} gov={}", match mode { MODE_MWAIT => "mwait", MODE_POLL => "poll", _ => "hlt" },
        gov_name());
    if !note.is_empty() { let _ = write!(b, " ({})", note); }
    if mode == MODE_MWAIT {
        let u = USABLE.load(Ordering::Relaxed);
        let _ = write!(b, " states:");
        for i in 0..TABLE.len() { if u & (1 << (i + 1)) != 0 && (i as u32 + 1) <= max { let _ = write!(b, " {}", TABLE[i].name); } }
        log_msrs(&mut b);
    }
    let _ = b.write_str("\n");
    if let Ok(s) = core::str::from_utf8(&b.buf[..b.n]) { cpus::log(s); }
}

/// Gates and CPUID.5 validation for MWAIT; fills `USABLE`.
fn probe_mwait() -> Result<(), &'static str> {
    use core::arch::x86_64::__cpuid;
    let guest = super::apic::under_hypervisor();
    let force = guest && FORCE.load(Ordering::Relaxed);
    if guest && !force { return Err("refused: hypervisor guest, staying on hlt"); }
    let v = __cpuid(0);
    let l1 = __cpuid(1);
    if l1.ecx & (1 << 3) == 0 { return Err("no MONITOR/MWAIT"); }
    if !force { known_model()?; }
    if v.eax < 5 { return Err("no CPUID.5"); }
    let l5 = __cpuid(5);
    if l5.ecx & 3 != 3 { return Err("CPUID.5 lacks interrupt-break extension"); }
    if (l5.ebx & 0xFFFF) > 64 { return Err("monitor line larger than 64 bytes"); }
    let deep_ok = !force && v.eax >= 6 && __cpuid(6).eax & (1 << 2) != 0 && timer::tsc_invariant();
    let mut u = 0u32;
    for (i, s) in TABLE.iter().enumerate() {
        let sub = (s.hint >> 4) as u32;
        let n = (l5.edx >> ((sub + 1) * 4)) & 0xF;
        if ((s.hint & 0xF) as u32) >= n { continue; }
        if s.deep && !deep_ok { continue; }
        u |= 1 << (i + 1);
    }
    if u & 2 == 0 { return Err("C1 not enumerated"); }
    USABLE.store(u, Ordering::Release);
    Ok(())
}

fn log_msrs(b: &mut LineBuf) {
    if let Some(v) = super::cpufreq::rdmsr_safe(0xE2) { let _ = write!(b, " pkg_cst_cfg={:#x}", v); }
    if let Some(v) = super::cpufreq::rdmsr_safe(0x1FC) { let _ = write!(b, " power_ctl={:#x}", v); }
}

struct LineBuf { buf: [u8; 256], n: usize }
impl Write for LineBuf {
    fn write_str(&mut self, s: &str) -> core::fmt::Result {
        let k = s.len().min(self.buf.len() - self.n);
        self.buf[self.n..self.n + k].copy_from_slice(&s.as_bytes()[..k]);
        self.n += k;
        Ok(())
    }
}

/// Waker side: touch the idle CPU's monitored line (after `PREEMPT_NEEDED`,
/// before the IPI, which is still always sent).
#[no_mangle]
pub extern "C" fn arch_cpuidle_kick(cpu: usize) {
    if KICK.load(Ordering::Relaxed) && cpu < MAX_CPUS {
        IDLE_LINE[cpu].0.fetch_add(1, Ordering::Release);
    }
}

/// Ladder governor: deepest enabled state whose target residency fits in the
/// time to the next timer event and whose exit latency fits the limit.
fn select(cpu: usize, sleep_ns: u64) -> usize {
    let lat = MAX_LAT_US.load(Ordering::Relaxed);
    if lat == 0 { return 0; }
    let usable = USABLE.load(Ordering::Relaxed) & !DISABLED.load(Ordering::Relaxed);
    let max = MAX_IDX.load(Ordering::Relaxed) as usize;
    if lat < 2 { return 0; } // C1 exits in ~2 us: below that only POLL fits
    if GOV_TEO.load(Ordering::Relaxed) {
        // SAFETY: this CPU's own cell, IRQs masked, no other reference alive.
        let t = unsafe { &mut *TEO[cpu].0.get() };
        let allowed = usable & (u32::MAX >> (31 - max.min(NS - 1)));
        return t.select(&LIMITS, allowed | 2, lat as u64 * 1000, sleep_ns);
    }
    let mut pick = 1; // C1 is always usable (checked in probe)
    for i in 1..NS.min(max + 1) {
        if usable & (1 << i) == 0 { continue; }
        let s = &TABLE[i - 1];
        if s.exit_us > lat { break; }
        if (s.target_us as u64) * 1000 <= sleep_ns { pick = i; }
    }
    pick
}

/// Enter idle on `cpu`. IRQs are masked on entry and on exit.
#[no_mangle]
pub unsafe extern "C" fn arch_cpu_idle(cpu: usize) {
    let c = cpu.min(MAX_CPUS - 1);
    let t0 = rdtsc();
    let idx;
    // End of the sleep itself; the handler of the IRQ that ended it is not idle time.
    let mut woke = 0u64;
    match MODE.load(Ordering::Relaxed) {
        MODE_MWAIT => {
            let sleep_ns = match timer::next_event_tsc() {
                Some(e) => tsc_to_ns(e.saturating_sub(t0)),
                None => 10_000_000,
            };
            idx = select(c, sleep_ns);
            if idx == 0 {
                poll(cpu, t0);
            } else {
                let hint = TABLE[idx - 1].hint as u32;
                let line = &IDLE_LINE[c] as *const Line64 as usize;
                core::arch::asm!("monitor", in("rax") line, in("ecx") 0u32, in("edx") 0u32, options(nostack, preserves_flags));
                // Re-check after MONITOR is armed: a kick between the pick
                // and here either set the flag (seen now) or writes the line
                // (wakes the MWAIT); the IPI breaks it too (IF=0, ECX[0]=1).
                fence(Ordering::SeqCst);
                if !sched::preempt_pending(cpu) {
                    core::arch::asm!("mwait", in("eax") hint, in("ecx") 1u32, options(nostack, preserves_flags));
                }
                woke = rdtsc();
                core::arch::asm!("sti; nop; cli", options(nomem, nostack));
                if GOV_TEO.load(Ordering::Relaxed) {
                    (*TEO[c].0.get()).reflect(&LIMITS, idx, tsc_to_ns(woke.wrapping_sub(t0)));
                }
            }
        }
        MODE_POLL => { idx = 0; poll(cpu, t0); }
        _ => {
            idx = 1;
            core::arch::asm!("sti; hlt; cli");
        }
    }
    let dt = if woke != 0 { woke } else { rdtsc() }.wrapping_sub(t0);
    let s = &STAT[c];
    // Per-CPU, only this CPU writes: plain load+store, no `lock xadd`.
    s.usage[idx].store(s.usage[idx].load(Ordering::Relaxed) + 1, Ordering::Relaxed);
    s.tsc[idx].store(s.tsc[idx].load(Ordering::Relaxed).wrapping_add(dt), Ordering::Relaxed);
}

unsafe fn poll(cpu: usize, t0: u64) {
    let end = timer::next_event_tsc().unwrap_or(t0.wrapping_add(timer::tsc_khz() * 10));
    // An IRQ's preempt_check() consumes PREEMPT_NEEDED while we still poll, so
    // leave on any IRQ taken here (like HLT returning), not only on the flag.
    let irq0 = sched::irqctx::irq_count(cpu);
    core::arch::asm!("sti", options(nomem, nostack));
    while !sched::preempt_pending(cpu) && sched::irqctx::irq_count(cpu) == irq0 && rdtsc() < end { core::arch::asm!("pause", options(nomem, nostack)); }
    core::arch::asm!("cli", options(nomem, nostack));
}

/// `/proc/cpuidle` for the VFS server.
#[no_mangle]
pub extern "C" fn arch_cpuidle_report(buf: *mut u8, cap: usize) -> usize {
    if buf.is_null() || cap == 0 { return 0; }
    let out = unsafe { core::slice::from_raw_parts_mut(buf, cap) };
    let mut w = SliceW { b: out, n: 0 };
    let mode = MODE.load(Ordering::Relaxed);
    let _ = write!(w, "driver: {}\ngovernor: {}\nmax_latency_us: {}\nmax_state: {}\n",
        match mode { MODE_MWAIT => "intel_idle", MODE_POLL => "poll", _ => "halt" }, gov_name(),
        MAX_LAT_US.load(Ordering::Relaxed), MAX_IDX.load(Ordering::Relaxed));
    let _ = write!(w, "states:\n  0 POLL\n");
    if mode == MODE_MWAIT {
        let u = USABLE.load(Ordering::Relaxed);
        for i in 1..NS {
            if u & (1 << i) != 0 { let s = &TABLE[i - 1]; let _ = write!(w, "  {} {} hint={:#x} exit_us={} target_us={}\n", i, s.name, s.hint, s.exit_us, s.target_us); }
        }
    } else {
        let _ = write!(w, "  1 C1-hlt hint=- exit_us=1 target_us=1\n");
    }
    if !super::apic::under_hypervisor() && known_model().is_ok() {
        let _ = write!(w, "package tsc_us={}", tsc_to_ns(rdtsc()) / 1000);
        for (name, msr) in PKG_CST {
            if let Some(v) = super::cpufreq::rdmsr_safe(msr) { let _ = write!(w, " {}_us={}", name, tsc_to_ns(v) / 1000); }
        }
        let _ = w.write_str("\n");
    }
    let _ = write!(w, "cpu state usage time_us\n");
    for c in 0..sched::active_cpu_count().min(MAX_CPUS) {
        for i in 0..NS {
            let n = STAT[c].usage[i].load(Ordering::Relaxed);
            if n == 0 { continue; }
            let _ = write!(w, "{} {} {} {}\n", c, i, n, tsc_to_ns(STAT[c].tsc[i].load(Ordering::Relaxed)) / 1000);
        }
    }
    w.n
}

struct SliceW<'a> { b: &'a mut [u8], n: usize }
impl Write for SliceW<'_> {
    fn write_str(&mut self, s: &str) -> core::fmt::Result {
        let k = s.len().min(self.b.len() - self.n);
        self.b[self.n..self.n + k].copy_from_slice(&s.as_bytes()[..k]);
        self.n += k;
        Ok(())
    }
}
