//! x86-64 APIC timer — 100 Hz periodic timer for the scheduler.
//!
//! The legacy 8254 PIT (ports 0x40-0x43) is disabled on UEFI systems.
//! We use the Local APIC timer instead.
//!
//! Calibration uses PIT channel 2 as a ~10 ms reference:
//!   1. Program PIT ch2 for a one-shot 10 ms countdown.
//!   2. Start APIC timer counting down from 0xFFFF_FFFF (divide-by-16).
//!   3. Wait for PIT ch2 to finish (poll bit 5 of port 0x61).
//!   4. Measure APIC ticks elapsed → derive ticks-per-100Hz-interrupt,
//!      and TSC cycles elapsed → the TSC frequency.
//!
//! The PIT is only touched during this brief calibration; after init it
//! is never programmed again and all timer IRQs come from the APIC.
//!
//! The TSC frequency is what every kernel clock derives from (`monotonic_ns`,
//! and through it `arch_monotonic_ns` / `drivers::snd::monotonic_us`), so it is
//! resolved with some care — see `resolve_tsc_khz`: a frequency the CPU or the
//! hypervisor states through CPUID is preferred, the PIT window is the
//! measurement that confirms it or stands in for it, and the result is printed
//! once at boot as `[TSC] … MHz`.
//!
//! Ref: Intel SDM Vol 3A §10.5 (APIC Timer), Vol 2A CPUID leaves 15H/16H;
//! OSDev wiki "APIC timer"

use core::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use super::apic;

const TICK_HZ: u32 = 100;

/// Global tick counter incremented on every timer interrupt.
static TICK_COUNT: AtomicU64 = AtomicU64::new(0);

/// APIC-timer initial count for one 100 Hz interrupt, measured once by the
/// BSP's PIT calibration.  APs program their local timers directly from this
/// value (`init_local_timer`) — the PIT is a single shared device and must
/// not be re-touched concurrently, and all LAPIC timers in one package run
/// off the same clock anyway.
static TICKS_PER_IRQ: AtomicU32 = AtomicU32::new(0);

/// TSC cycles in one 10 ms tick — `TSC_KHZ × 10`. See `monotonic_ns`.
static TSC_PER_TICK:  AtomicU64 = AtomicU64::new(0);
/// The resolved TSC frequency in kHz (0 until `init`). See `resolve_tsc_khz`.
static TSC_KHZ: AtomicU64 = AtomicU64::new(0);
/// The per-CPU TSCs are not known to share one timeline (no invariant TSC and no
/// pvclock alignment): `monotonic_ns` then never returns less than a value any
/// CPU has already returned (`MONO_LAST`), as Linux does for an unstable clock.
static MONO_CLAMP: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(true);
static MONO_LAST: AtomicU64 = AtomicU64::new(0);
/// The same for the bare count (`clock_count`).
static COUNT_LAST: AtomicU64 = AtomicU64::new(0);
/// Where `TSC_KHZ` came from (a `TscSource` discriminant), for `/proc/cpuinfo`
/// readers and the boot line.
static TSC_SOURCE: AtomicU32 = AtomicU32::new(0);
/// TSC at `init` on the BSP: the origin of the tick grid, which has the rate of
/// the TSC. 0 until the BSP timer has started. The clocks have their own
/// (`sched::clock::CLOCK`).
static EPOCH_TSC: AtomicU64 = AtomicU64::new(0);
/// The grid point (TSC value `EPOCH_TSC + TICK_COUNT × TSC_PER_TICK`) of the
/// most recent tick the BSP has accounted. See `on_tick`.
static GRID_TSC: AtomicU64 = AtomicU64::new(0);
/// Ticks the BSP accounted without an interrupt of their own (diagnostic).
static CATCH_UP_TICKS: AtomicU64 = AtomicU64::new(0);
/// Diagnostics for `/proc/stat` `timerstat`: every cpu0 timer interrupt, the
/// pure-deadline ones that returned before the tick work, and UART RX drains.
static CPU0_TIMER_IRQS: AtomicU64 = AtomicU64::new(0);
static CPU0_DEADLINE_EARLY: AtomicU64 = AtomicU64::new(0);
static UART_DRAINS: AtomicU64 = AtomicU64::new(0);

/// `[ticks, timer irqs, deadline-only irqs that returned early, uart drains,
/// uart rx bytes]`.
#[no_mangle]
pub extern "C" fn arch_timer_stats(out: *mut u64) {
    unsafe {
        out.add(0).write(TICK_COUNT.load(Ordering::Relaxed));
        out.add(1).write(CPU0_TIMER_IRQS.load(Ordering::Relaxed));
        out.add(2).write(CPU0_DEADLINE_EARLY.load(Ordering::Relaxed));
        out.add(3).write(UART_DRAINS.load(Ordering::Relaxed));
        out.add(4).write(evdev_server::SERIAL_RX_BYTES.load(Ordering::Relaxed));
    }
}

#[inline]
fn rdtsc() -> u64 {
    unsafe { core::arch::x86_64::_rdtsc() }
}

/// Monotonic nanoseconds since the BSP timer started, read from the TSC.
///
/// A 100 Hz tick counter alone answers `clock_gettime` in 10 ms steps, which is
/// not merely coarse — it is wrong in a way userspace acts on. Mesa's venus ring
/// throttles the "wake the idle renderer" notification to one per 1 ms, and
/// decides using this clock; with a 10 ms clock two submissions up to 10 ms
/// apart read the *same* timestamp, the second notification is suppressed, and
/// virglrenderer's ring thread — which re-idles after 1 ms and only ever waits
/// on an explicit notify — sleeps forever. That is the whole `vktest`-under-TCG
/// hang.
///
/// The scale is the TSC frequency `init` resolved (`resolve_tsc_khz`: CPUID
/// when the CPU or hypervisor states it, else the PIT window that already
/// calibrates the APIC timer), so it is stated or measured, never assumed: a
/// real host TSC (~2–5 GHz) and TCG's virtual one both come out right with no
/// per-accelerator special case. The clock is the counter against that scale —
/// not the tick count with a clamped fraction, which inherited every lost tick
/// (see `on_tick`). Falls back to the tick count until `init` has run.
pub fn monotonic_ns() -> u64 {
    // Without lfence: the TSC may be read some instructions late, past the check
    // that the rate did not change meanwhile. That is an error only at a change,
    // of those few nanoseconds times the difference of the rates (0.05 % for a
    // daemon, 25 % at most); the fence would cost every call. CLOCKCOST
    // (ktest=hrtimer) shows both: the raw clock has the fence.
    let Some(v) = sched::clock::CLOCK.now(rdtsc) else {
        return TICK_COUNT.load(Ordering::Relaxed).wrapping_mul(10_000_000);
    };
    if MONO_CLAMP.load(Ordering::Relaxed) { v.max(MONO_LAST.fetch_max(v, Ordering::AcqRel)) } else { v }
}

/// The plain clock (and the bare count) of this CPU without its last `margin` TSC cycles is past every value the clamped one has returned. With
/// `margin` = how far apart the TSCs may be, that holds for all CPUs, and the clamp can go without time stepping back.
pub fn raw_passed_clamp(margin: u64) -> bool {
    let Some((e, m, s)) = clock_params() else { return false };
    let now = rdtsc();
    let d = now.wrapping_sub(e) as i64; // negative: a TSC that was set back behind the epoch
    d > margin as i64 && sched::clock::to_ns(d as u64 - margin, m, s) > MONO_LAST.load(Ordering::Acquire)
        && now.saturating_sub(margin) > COUNT_LAST.load(Ordering::Acquire)
}

/// The TSCs of all running CPUs share one timeline: architecturally invariant
/// (synchronised at start-up by `smp.rs`) or aligned through the KVM pvclock
/// (`pvclock.rs`). Anything else gets the global last-value clamp in
/// `monotonic_ns` and no user-mode TSC reads.
pub fn tsc_coherent() -> bool {
    super::pvclock::aligned() || (tsc_invariant() && !super::pvclock::active())
}

/// Re-derive the clamp after the CPUs came up (or a CPU failed to align, or `pvclock::watch` changed its mind).
pub fn update_coherence() {
    // `MONO_LAST` stood still while there was no clamp: a new one starts at this CPU's time, not at the end of the last one.
    if !tsc_coherent() && !MONO_CLAMP.load(Ordering::Acquire) {
        MONO_LAST.fetch_max(monotonic_ns(), Ordering::AcqRel);
        COUNT_LAST.fetch_max(rdtsc(), Ordering::AcqRel);
    }
    MONO_CLAMP.store(!tsc_coherent(), Ordering::Release);
}

/// The TSC, not read before the instructions ahead of it are done, and not
/// behind another CPU's.
pub fn clock_count() -> u64 {
    unsafe { core::arch::x86_64::_mm_lfence(); }
    let c = rdtsc();
    if MONO_CLAMP.load(Ordering::Relaxed) { c.max(COUNT_LAST.fetch_max(c, Ordering::AcqRel)) } else { c }
}

/// `(epoch TSC, mult, shift)` of the monotonic clock, or `None` before `init`.
pub fn clock_params() -> Option<(u64, u64, u32)> { sched::clock::CLOCK.params().map(|p| (p.epoch, p.mult, p.shift)) }

/// The TSC is architecturally invariant (CPUID.80000007H:EDX[8]).
pub fn tsc_invariant() -> bool {
    core::arch::x86_64::__cpuid(0x8000_0000).eax >= 0x8000_0007
        && core::arch::x86_64::__cpuid(0x8000_0007).edx & (1 << 8) != 0
}

/// TSC of this CPU's next timer event: the earlier of the next global-grid
/// tick and the armed one-shot deadline. Call with IRQs masked (idle path).
/// `None` before the grid exists.
pub fn next_event_tsc() -> Option<u64> {
    let per = TSC_PER_TICK.load(Ordering::Relaxed);
    let grid = GRID_TSC.load(Ordering::Relaxed);
    if per == 0 || grid == 0 { return None; }
    let now = rdtsc();
    let tick = if now <= grid { grid } else { grid.wrapping_add(((now - grid) / per + 1) * per) };
    let cpu = unsafe { super::smp::arch_cpu_id() }.min(TIMER_MAX_CPUS - 1);
    let os = ONESHOT_TSC[cpu].load(Ordering::Relaxed);
    Some(tick.min(os))
}

/// Ticks the BSP has had to account without their own interrupt (diagnostic).
pub fn catch_up_ticks() -> u64 {
    CATCH_UP_TICKS.load(Ordering::Relaxed)
}

/// Resolution of `monotonic_ns` in nanoseconds: the period of the TSC the
/// sub-tick fraction is interpolated from, floored at 1 ns. Falls back to a
/// whole tick if the PIT window never established the scale, so the answer is
/// never better than what the clock can actually deliver.
pub fn resolution_ns() -> u64 {
    let per = TSC_PER_TICK.load(Ordering::Relaxed);
    if per == 0 { return 10_000_000; }
    (10_000_000u64 / per).max(1)
}

/// Return the number of scheduler ticks since boot.
#[inline]
pub fn ticks() -> u64 {
    TICK_COUNT.load(Ordering::Relaxed)
}

/// The TSC frequency `init` resolved, in kHz; 0 before `init`.
pub fn tsc_khz() -> u64 {
    TSC_KHZ.load(Ordering::Relaxed)
}

/// TSC cycles per 10 ms scheduler tick; 0 before `init`. The unit anything
/// that wants to wait "a few milliseconds" against a raw `rdtsc` should use.
pub fn tsc_per_tick() -> u64 {
    TSC_PER_TICK.load(Ordering::Relaxed)
}

/// Where the TSC frequency came from.
#[derive(Clone, Copy, PartialEq, Eq)]
#[repr(u32)]
pub enum TscSource {
    /// `init` has not run.
    None = 0,
    /// Hypervisor timing leaf CPUID.4000_0010H (VMware convention; QEMU/KVM
    /// exposes it with `vmware-cpuid-freq` when the TSC is stable and known).
    HvLeaf = 1,
    /// CPUID.15H with the core crystal frequency enumerated: exact.
    Crystal = 2,
    /// CPUID.15H ratio × CPUID.16H nominal frequency, with the implied crystal
    /// snapped to the standard part it must be (Linux does the same in
    /// `native_calibrate_tsc`, less the snap).
    Nominal = 3,
    /// Measured against the PIT (min of three 10 ms windows).
    Pit = 4,
    /// KVM paravirtual clock (pvclock): the hypervisor's TSC-to-nanosecond
    /// scale. What a Nitro instance has when no leaf states the frequency and
    /// there is no PIT to measure against.
    KvmClock = 5,
}

/// Where the TSC frequency came from.
pub fn tsc_source() -> TscSource {
    match TSC_SOURCE.load(Ordering::Relaxed) {
        1 => TscSource::HvLeaf,
        2 => TscSource::Crystal,
        3 => TscSource::Nominal,
        4 => TscSource::Pit,
        5 => TscSource::KvmClock,
        _ => TscSource::None,
    }
}

impl TscSource {
    pub fn name(self) -> &'static str {
        match self {
            TscSource::None => "unresolved",
            TscSource::HvLeaf => "cpuid 0x40000010",
            TscSource::Crystal => "cpuid 0x15",
            TscSource::Nominal => "cpuid 0x15+0x16",
            TscSource::Pit => "pit",
            TscSource::KvmClock => "kvmclock",
        }
    }
}

/// TSC frequency stated by CPUID, if any: the hypervisor's timing leaf first
/// (it describes the virtual TSC the guest actually sees), then Intel's leaf
/// 15H (exact when the crystal is enumerated), then 15H's ratio against the
/// nominal frequency of 16H. Returns `None` on CPUs and hypervisors that state
/// nothing (QEMU TCG, `-cpu` models below level 0x15, pre-Skylake parts).
fn tsc_khz_from_cpuid() -> Option<(u64, TscSource)> {
    tsc_khz_from_leaves().or_else(|| unsafe { tsc_khz_from_kvmclock() })
}

/// MSR_KVM_SYSTEM_TIME_NEW (KVM_FEATURE_CLOCKSOURCE2).
const MSR_KVM_SYSTEM_TIME_NEW: u32 = 0x4b56_4d01;

/// The TSC frequency from the KVM pvclock scale (`tsc_to_system_mul`,
/// `tsc_shift`), the way Linux's `kvm_get_tsc_khz` does: ns = ((tsc << shift)
/// * mul) >> 32, so kHz = 10^6 * 2^32 / (mul * 2^shift). Registers a scratch
/// page, reads the scale the host filled in, and unregisters it. `None` on a
/// non-KVM hypervisor, without CLOCKSOURCE2, or if the host never fills the page.
unsafe fn tsc_khz_from_kvmclock() -> Option<(u64, TscSource)> {
    use core::arch::x86_64::__cpuid;
    if __cpuid(1).ecx & (1 << 31) == 0 { return None; }
    let hv = __cpuid(0x4000_0000);
    if hv.ebx != 0x4b4d_564b || hv.ecx != 0x564b_4d56 || hv.edx != 0x4d {
        return None; // "KVMKVMKVM"
    }
    if hv.eax < 0x4000_0001 || __cpuid(0x4000_0001).eax & (1 << 3) == 0 { return None; }
    let phys = mm::buddy::alloc(0)?;
    let page = mm::phys_to_virt(phys) as *mut u8;
    core::ptr::write_bytes(page, 0, 4096);
    apic::wrmsr(MSR_KVM_SYSTEM_TIME_NEW, phys as u64 | 1);
    // struct pvclock_vcpu_time_info: version u32, pad u32, tsc_timestamp u64,
    // system_time u64, tsc_to_system_mul u32, tsc_shift i8, flags u8.
    let mut out = None;
    for _ in 0..1_000_000 {
        let v0 = core::ptr::read_volatile(page as *const u32);
        if v0 & 1 != 0 { core::hint::spin_loop(); continue; }
        let mul = core::ptr::read_volatile(page.add(24) as *const u32) as u128;
        let shift = core::ptr::read_volatile(page.add(28) as *const i8) as i32;
        let v1 = core::ptr::read_volatile(page as *const u32);
        if v0 != v1 || v0 == 0 || mul == 0 || !(-32..=32).contains(&shift) {
            core::hint::spin_loop();
            continue;
        }
        let khz = (1_000_000u128 << (32 - shift)) / mul;
        if khz != 0 && khz < u64::MAX as u128 { out = Some((khz as u64, TscSource::KvmClock)); }
        break;
    }
    apic::wrmsr(MSR_KVM_SYSTEM_TIME_NEW, 0);
    mm::buddy::free(phys, 0);
    out
}

fn tsc_khz_from_leaves() -> Option<(u64, TscSource)> {
    use core::arch::x86_64::{__cpuid, __cpuid_count};
    {
        if __cpuid(1).ecx & (1 << 31) != 0 {
            let hv = __cpuid(0x4000_0000);
            if hv.eax >= 0x4000_0010 {
                let t = __cpuid(0x4000_0010);
                if t.eax != 0 { return Some((t.eax as u64, TscSource::HvLeaf)); }
            }
        }
        let max = __cpuid(0).eax;
        if max < 0x15 { return None; }
        let l = __cpuid_count(0x15, 0);
        let (den, num, crystal_hz) = (l.eax as u64, l.ebx as u64, l.ecx as u64);
        if den == 0 || num == 0 { return None; }
        if crystal_hz != 0 {
            return Some((crystal_hz * num / den / 1000, TscSource::Crystal));
        }
        if max < 0x16 { return None; }
        let base_mhz = __cpuid_count(0x16, 0).eax as u64;
        if base_mhz == 0 { return None; }
        // 16H's nominal frequency is the TSC frequency rounded to a MHz. The
        // crystal it implies is one of the standard parts; snapping to it
        // recovers the exact value (a 1.9 GHz nominal Kaby Lake is really
        // 24 MHz × 79 = 1896 MHz, and 16H says 1900).
        let implied_khz = base_mhz * 1000 * den / num;
        let mut khz = base_mhz * 1000;
        for &c in &[19_200u64, 24_000, 25_000, 38_400] {
            if implied_khz.abs_diff(c) * 100 < c {
                khz = c * num / den;
                break;
            }
        }
        Some((khz, TscSource::Nominal))
    }
}

// ── PIT channel 2 calibration helpers ────────────────────────────────────────
//
// PIT input clock: 1_193_182 Hz
// Divisor for 10 ms: 1_193_182 / 100 = 11_932

const PIT_CMD:      u16 = 0x43; // Mode/command register
const PIT_CH2:      u16 = 0x42; // Channel 2 data port
const KBD_PORT:     u16 = 0x61; // PC/AT keyboard controller miscellaneous
const PIT_DIV_10MS: u16 = 11_932;

#[cfg(target_arch = "x86_64")]
unsafe fn outb(port: u16, val: u8) {
    core::arch::asm!(
        "out dx, al",
        in("dx") port, in("al") val,
        options(nomem, nostack)
    );
}

#[cfg(target_arch = "x86_64")]
unsafe fn inb(port: u16) -> u8 {
    let v: u8;
    core::arch::asm!(
        "in al, dx",
        out("al") v, in("dx") port,
        options(nomem, nostack)
    );
    v
}

/// One PIT channel 2 window: the APIC timer ticks (divide-by-16) and the TSC
/// cycles that elapsed during a ~10 ms PIT countdown. `None` if the PIT never
/// signalled — no 8254 on this board, or its gate is not ours to open — after
/// a bounded wait, so a missing PIT costs a moment of boot, not the boot.
unsafe fn pit_window_10ms() -> Option<(u32, u64)> {
    // ── Enable PIT channel 2 gate via keyboard controller port 0x61 ──────────
    // Bits [1:0] control the gate and speaker:
    //   bit 0 = gate for PIT ch2  (1 = enable)
    //   bit 1 = speaker output    (0 = muted)
    let kbd = inb(KBD_PORT);
    outb(KBD_PORT, (kbd & 0xFC) | 0x01);

    // ── Program PIT ch2: one-shot (mode 0), binary, load-then-count ──────────
    // Command byte: CH=10, ACCESS=11 (lo/hi), MODE=000 (one-shot), BCD=0
    outb(PIT_CMD, 0xB0);
    outb(PIT_CH2, (PIT_DIV_10MS & 0xFF) as u8);
    outb(PIT_CH2, (PIT_DIV_10MS >> 8)   as u8);

    // ── Start APIC timer (masked, one-shot, divide by 16) ────────────────────
    apic::write(apic::LAPIC_TIMER_DIV,  0x3);          // divide by 16
    apic::write(apic::LAPIC_LVT_TIMER,  (1 << 16) | 0xFF); // masked, vec=0xFF
    apic::write(apic::LAPIC_TIMER_INIT, 0xFFFF_FFFF);

    // Mode 0 drives OUT low after the load. If OUT already reads high (floating
    // bus 0xFF, or a stub 0x61 with no 8254 behind it: QEMU pit=off, Nitro),
    // there is no PIT and an instant "done" would be a ~0 cycle window.
    if inb(KBD_PORT) & (1 << 5) != 0 {
        apic::write(apic::LAPIC_LVT_TIMER, (1 << 16) | 0xFF);
        return None;
    }

    let start = apic::read(apic::LAPIC_TIMER_CURR);
    // The PIT window is exactly one 100 Hz tick, so the TSC delta across it is
    // TSC-cycles-per-tick — the scale `monotonic_ns` needs, measured on the same
    // reference the APIC timer is calibrated against.
    let tsc_start = rdtsc();

    // ── Wait for PIT ch2 output (bit 5 of port 0x61 goes high when done) ─────
    // Bounded: 2^32 cycles is ~1 s at 4 GHz, ~4 s on a 1 GHz virtual TSC —
    // either way two orders of magnitude past the window.
    let mut done = false;
    loop {
        if inb(KBD_PORT) & (1 << 5) != 0 { done = true; break; }
        if rdtsc().wrapping_sub(tsc_start) > (1u64 << 32) { break; }
    }

    let end = apic::read(apic::LAPIC_TIMER_CURR);
    let tsc_elapsed = rdtsc().wrapping_sub(tsc_start);

    // Mask the APIC timer again; we are not yet in periodic mode.
    apic::write(apic::LAPIC_LVT_TIMER, (1 << 16) | 0xFF);

    // A real 10 ms window is at least 10^5 TSC cycles (a >10 MHz counter).
    if !done || tsc_elapsed < 100_000 { return None; }
    // The counter counts *down*; elapsed = start - end.
    Some((start.wrapping_sub(end), tsc_elapsed))
}

/// Calibrate against the PIT: the APIC timer ticks and TSC cycles in one
/// 10 ms window. Three windows are taken and the shortest kept: a window can
/// only ever read long (the host deschedules the vCPU, an SMI, a slow port
/// exit on the poll that would have seen the flag), never short, so the
/// minimum is the truest and a single preempted window cannot skew the clock
/// by whatever the host stole. Both figures come from the same window so the
/// APIC/TSC ratio stays consistent. `None` if the PIT is not there.
unsafe fn calibrate_pit() -> Option<(u32, u64)> {
    let mut best: Option<(u32, u64)> = None;
    for _ in 0..3 {
        let w = pit_window_10ms()?;
        best = match best {
            Some(b) if b.1 <= w.1 => Some(b),
            _ => Some(w),
        };
    }
    best
}

/// APIC timer ticks (divide-by-16) in 10 ms of TSC time, `khz` being the TSC
/// frequency. Shortest of three windows, as `calibrate_pit`. `None` if the
/// counter did not move.
unsafe fn calibrate_apic_tsc(khz: u64) -> Option<u32> {
    let span = khz * 10; // TSC cycles in 10 ms
    let mut best: Option<u32> = None;
    for _ in 0..3 {
        apic::write(apic::LAPIC_TIMER_DIV, 0x3);
        apic::write(apic::LAPIC_LVT_TIMER, (1 << 16) | 0xFF);
        apic::write(apic::LAPIC_TIMER_INIT, 0xFFFF_FFFF);
        let start = apic::read(apic::LAPIC_TIMER_CURR);
        let t0 = rdtsc();
        while rdtsc().wrapping_sub(t0) < span { core::hint::spin_loop(); }
        let end = apic::read(apic::LAPIC_TIMER_CURR);
        apic::write(apic::LAPIC_LVT_TIMER, (1 << 16) | 0xFF);
        let d = start.wrapping_sub(end);
        if d == 0 { return None; }
        best = Some(best.map_or(d, |b| b.min(d)));
    }
    best
}

/// Decide the TSC frequency from what CPUID states and what the PIT measured.
///
/// A stated frequency wins when it exists and the measurement agrees with it
/// to 5 %: the hypervisor leaf describes the very TSC the guest sees, and
/// leaf 15H is the hardware's own ratio to a crystal, both exact where a
/// 10 ms window is good to ~0.05 %. When they disagree by more than that the
/// measurement wins — a hypervisor that scales the TSC but forwards the host's
/// CPUID would state a frequency the counter does not run at, and the PIT is
/// the one comparing the counter against real time. Without a PIT the stated
/// value stands alone; without either, the last resort is 1 GHz, which is what
/// TCG's virtual TSC runs at on the hosts this kernel is developed on.
fn resolve_tsc_khz(stated: Option<(u64, TscSource)>, measured_khz: Option<u64>) -> (u64, TscSource) {
    match (stated, measured_khz) {
        (Some((s, src)), Some(m)) if s.abs_diff(m) * 20 < s => (s, src),
        (_, Some(m)) => (m, TscSource::Pit),
        (Some((s, src)), None) => (s, src),
        (None, None) => (1_000_000, TscSource::None),
    }
}

/// `[TSC] 1896.000 MHz (cpuid 0x15+0x16); pit measured 1895.912 MHz` — once,
/// so a reader of any later `*_us` diagnostic can trust its unit.
fn log_tsc(khz: u64, src: TscSource, stated: Option<(u64, TscSource)>, measured_khz: Option<u64>) {
    // The line is assembled first, then sent twice: to the UART as before, and to the klog ring
    // (klog_write_only: ring only), so `dmesg` over ssh shows which calibration path was taken.
    struct Buf { b: [u8; 160], n: usize }
    impl Buf {
        fn s(&mut self, m: &str) { for &c in m.as_bytes() { if self.n < self.b.len() { self.b[self.n] = c; self.n += 1; } } }
        fn dec(&mut self, mut v: u64) {
            let mut t = [0u8; 20]; let mut n = 0;
            loop { t[n] = b'0' + (v % 10) as u8; n += 1; v /= 10; if v == 0 { break; } }
            while n > 0 { n -= 1; if self.n < self.b.len() { self.b[self.n] = t[n]; self.n += 1; } }
        }
        fn mhz(&mut self, khz: u64) {
            self.dec(khz / 1000); self.s(".");
            let f = khz % 1000; if f < 100 { self.s("0"); } if f < 10 { self.s("0"); } self.dec(f); self.s(" MHz");
        }
    }
    extern "C" { fn klog_write_only(s: *const u8, len: usize); }
    let mut w = Buf { b: [0; 160], n: 0 };
    w.s("[TSC] "); w.mhz(khz); w.s(" ("); w.s(src.name()); w.s(")");
    if let Some((v, ssrc)) = stated {
        if ssrc != src { w.s("; "); w.s(ssrc.name()); w.s(" states "); w.mhz(v); }
    }
    match measured_khz {
        Some(m) => { if src != TscSource::Pit { w.s("; pit measured "); w.mhz(m); } }
        None => w.s("; no pit"),
    }
    w.s("\n");
    for &c in &w.b[..w.n] { unsafe { super::putc(c) } }
    unsafe { klog_write_only(w.b.as_ptr(), w.n) };
}

// ── Public API ────────────────────────────────────────────────────────────────

/// Initialise the APIC timer at `TICK_HZ` (100 Hz) using PIT ch2 calibration.
///
/// # Safety
/// `apic::init()` must have been called first (LAPIC must be enabled).
pub unsafe fn init() {
    let pit = calibrate_pit();
    let stated = tsc_khz_from_cpuid();
    let measured_khz = pit.map(|(_, tsc)| tsc / 10);
    let (khz, src) = resolve_tsc_khz(stated, measured_khz);
    TSC_KHZ.store(khz, Ordering::Release);
    TSC_PER_TICK.store(khz * 10, Ordering::Release);
    TSC_SOURCE.store(src as u32, Ordering::Release);
    log_tsc(khz, src, stated, measured_khz);
    if super::pvclock::bsp_init() {
        crate::cpus::log("[TSCSYNC] KVM pvclock stable: it is the cross-CPU TSC reference\n");
    }
    update_coherence();

    // APIC ticks in the PIT window; without a PIT, or if the APIC counter did
    // not decrease (hardware oddity), assume ~1 GHz bus / 16 = 62.5 MHz APIC,
    // 10 ms = 625_000 ticks.
    let ticks_10ms = match pit {
        Some((apic, _)) if apic != 0 => apic,
        // No PIT (Nitro): measure the APIC timer against the TSC, whose
        // frequency a leaf or kvmclock stated.
        _ if src != TscSource::None => calibrate_apic_tsc(khz).unwrap_or(625_000),
        _ => 625_000,
    };

    // Ticks per interrupt at TICK_HZ:
    //   100 Hz → 10 ms per tick → initial count = ticks_10ms
    //   50 Hz  → 20 ms per tick → initial count = ticks_10ms * 2
    // For TICK_HZ = 100, the 10 ms measurement is exactly one tick.
    let ticks_per_irq = ticks_10ms.saturating_mul(100 / TICK_HZ)
        .max(1000); // guard: never below 1000 (avoids infinite-IRQ storm)

    TICKS_PER_IRQ.store(ticks_per_irq, Ordering::Release);

    // Programme APIC timer: vector 32, periodic mode, divide-by-16.
    // LVT_TIMER bits: [18:17]=00 (one-shot) / 01 (periodic) / 10 (TSC-deadline)
    //                 [16]=0 (not masked)
    //                 [7:0]=vector
    let now = rdtsc();
    sched::clock::CLOCK.start(now, khz * 1000);
    EPOCH_TSC.store(now, Ordering::Release);
    GRID_TSC.store(now, Ordering::Relaxed);
    let dl = TSCDL_ALLOWED.load(Ordering::Relaxed)
        && apic::under_hypervisor()
        && core::arch::x86_64::__cpuid(1).ecx & (1 << 24) != 0
        && src != TscSource::None;
    TSCDL.store(dl, Ordering::Release);
    if dl {
        klog_line("[TIMER] TSC-deadline mode (hypervisor guest)\n");
        tscdl_start();
        return;
    }
    apic::write(apic::LAPIC_TIMER_DIV,  0x3);                // divide by 16
    apic::write(apic::LAPIC_LVT_TIMER,  (1 << 17) | 32);    // periodic, vec 32
    apic::write(apic::LAPIC_TIMER_INIT, ticks_per_irq);
}

/// `timer.tscdeadline=0` turns the TSC-deadline timer off. Before [`init`].
pub fn set_tscdeadline_allowed(on: bool) { TSCDL_ALLOWED.store(on, Ordering::Relaxed); }
static TSCDL_ALLOWED: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(true);
/// The local timers run in TSC-deadline mode: chosen by the BSP in [`init`]
/// for hypervisor guests (no countdown register reads, one MSR write per irq).
static TSCDL: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);
/// Per CPU: the TSC value last written to IA32_TSC_DEADLINE (what fires next).
static TSCDL_TARGET: [AtomicU64; sched::MAX_CPUS] = [const { AtomicU64::new(u64::MAX) }; sched::MAX_CPUS];
const MSR_TSC_DEADLINE: u32 = 0x6E0;

fn klog_line(m: &str) {
    extern "C" { fn klog_write_only(s: *const u8, len: usize); }
    unsafe { klog_write_only(m.as_ptr(), m.len()); }
}

#[inline]
fn tscdl() -> bool { TSCDL.load(Ordering::Relaxed) }

/// Arm IA32_TSC_DEADLINE for the absolute TSC value `t` (IRQs masked by the caller).
#[inline]
unsafe fn tscdl_arm(t: u64) {
    let cpu = super::smp::arch_cpu_id().min(sched::MAX_CPUS - 1);
    TSCDL_TARGET[cpu].store(t, Ordering::Relaxed);
    // Linux weak_wrmsr_fence(): the deadline write is not ordered after the
    // LVT write or earlier stores without it.
    core::arch::asm!("mfence", options(nostack));
    apic::wrmsr(MSR_TSC_DEADLINE, t.max(1));
}

/// Switch this CPU's LVT timer to TSC-deadline and arm the first tick.
unsafe fn tscdl_start() {
    apic::write(apic::LAPIC_LVT_TIMER, (2 << 17) | 32);
    tscdl_arm(rdtsc().wrapping_add(TSC_PER_TICK.load(Ordering::Relaxed)));
}

/// Programme this CPU's Local APIC timer using the BSP's calibration.
///
/// Called from `smp::sched_ap_entry` on each AP so secondary CPUs receive
/// their own 100 Hz preemption ticks.  No PIT access, no re-calibration.
///
/// # Safety
/// `apic::init()` must have run on this CPU, and the BSP must have completed
/// `timer::init()` (so `TICKS_PER_IRQ` is populated).
pub unsafe fn init_local_timer() {
    let ticks_per_irq = TICKS_PER_IRQ.load(Ordering::Acquire)
        .max(1000); // fallback guard if calibration never ran

    if tscdl() { tscdl_start(); return; }
    apic::write(apic::LAPIC_TIMER_DIV,  0x3);                // divide by 16
    apic::write(apic::LAPIC_LVT_TIMER,  (1 << 17) | 32);    // periodic, vec 32
    apic::write(apic::LAPIC_TIMER_INIT, ticks_per_irq);
}

/// S3 resume: the TSC restarted. Re-seed the epochs so CLOCK_MONOTONIC continues
/// from `mono_ns` and CLOCK_MONOTONIC_RAW from `raw_ns`, and shift every stored
/// raw TSC value by the same delta. Call before the local timer is re-armed.
/// Returns the delta (wrapping).
pub unsafe fn pm_rebase(mono_ns: u64, raw_ns: u64) -> u64 {
    let per = TSC_PER_TICK.load(Ordering::Relaxed);
    let now = rdtsc();
    sched::clock::CLOCK.rebase(now, mono_ns, raw_ns);
    let new_epoch = now.wrapping_sub(((raw_ns as u128) * per as u128 / 10_000_000u128) as u64);
    let old = EPOCH_TSC.swap(new_epoch, Ordering::SeqCst);
    MONO_LAST.store(mono_ns, Ordering::SeqCst);
    COUNT_LAST.store(now, Ordering::SeqCst);
    let delta = new_epoch.wrapping_sub(old);
    GRID_TSC.store(GRID_TSC.load(Ordering::Relaxed).wrapping_add(delta), Ordering::SeqCst);
    for i in 0..TIMER_MAX_CPUS {
        let o = ONESHOT_TSC[i].load(Ordering::Relaxed);
        if o != u64::MAX { ONESHOT_TSC[i].store(o.wrapping_add(delta), Ordering::Relaxed); }
        LAST_IRQ_TSC[i].store(LAST_IRQ_TSC[i].load(Ordering::Relaxed).wrapping_add(delta), Ordering::Relaxed);
        LAST_TICK_TSC[i].store(LAST_TICK_TSC[i].load(Ordering::Relaxed).wrapping_add(delta), Ordering::Relaxed);
        LAPIC_STATE[i].store(ST_PERIODIC, Ordering::Relaxed);
    }
    delta
}

const TIMER_MAX_CPUS: usize = sched::MAX_CPUS;

/// Per CPU: the earliest pending one-shot deadline (TSC units) armed by
/// `arm_deadline`, `u64::MAX` = none. Only this CPU touches its slot, with
/// IRQs masked.
static ONESHOT_TSC: [AtomicU64; TIMER_MAX_CPUS] =
    [const { AtomicU64::new(u64::MAX) }; TIMER_MAX_CPUS];
/// Per CPU: what the LAPIC countdown is currently programmed for.
/// `ST_PERIODIC` = the plain 100 Hz periodic mode; `ST_DEADLINE` = a ONE-SHOT
/// countdown to a pending deadline; `ST_REALIGN` = a one-shot countdown to the
/// next tick after a deadline interrupt, whose handler restores periodic mode.
///
/// The short countdowns must be one-shot, never a shortened *period*: QEMU's
/// `apic_timer` re-arms a periodic timer from its previous expiry, so a
/// microsecond-scale period that has fallen behind makes the main loop run
/// the timer callback forever under the BQL — every vCPU and every device
/// stops (seen on x86_64/TCG: guest wedged right after the login prompt).
/// `check_alive` restores periodic mode if a one-shot interrupt is ever lost.
static LAPIC_STATE: [AtomicU32; TIMER_MAX_CPUS] =
    [const { AtomicU32::new(ST_PERIODIC) }; TIMER_MAX_CPUS];
const ST_PERIODIC: u32 = 0;
const ST_DEADLINE: u32 = 1;
const ST_REALIGN: u32 = 2;
/// Per CPU: TSC at its most recent timer interrupt of any kind (`check_alive`).
static LAST_IRQ_TSC: [AtomicU64; TIMER_MAX_CPUS] =
    [const { AtomicU64::new(0) }; TIMER_MAX_CPUS];

const LVT_ONESHOT: u32 = 32;               // one-shot, vector 32
const LVT_PERIODIC: u32 = (1 << 17) | 32;  // periodic, vector 32

/// Program a one-shot countdown of `count` (IRQs masked by the caller).
unsafe fn program_oneshot(count: u32) {
    if tscdl() {
        let per = TSC_PER_TICK.load(Ordering::Relaxed).max(1);
        let tpi = (TICKS_PER_IRQ.load(Ordering::Relaxed) as u128).max(1);
        tscdl_arm(rdtsc().wrapping_add(((count as u128) * per as u128 / tpi) as u64));
        return;
    }
    apic::write(apic::LAPIC_LVT_TIMER, LVT_ONESHOT);
    apic::write(apic::LAPIC_TIMER_INIT, count.max(1));
}

/// Back to the plain 100 Hz periodic tick (IRQs masked by the caller).
///
/// ORDER MATTERS: load the full initial count while still in one-shot mode,
/// THEN flip the mode bit. The other order leaves the timer periodic with the
/// tiny leftover one-shot count for one MMIO gap, and QEMU's main loop can
/// take the BQL in that gap and spin re-arming a ~30 ns period forever (the
/// same wedge the one-shot mode exists to avoid). Flipping the mode does not
/// restart the countdown, so the tick phase is unchanged.
///
/// A third write reloads the count AFTER the flip. If the vCPU stalls (host
/// steal) for >= one tick between the first write and the flip, the one-shot
/// has already expired and its interrupt is pending; the flip does not restart
/// the countdown (KVM keeps the expired timer), the pending interrupt finds
/// ST_PERIODIC and programs nothing, and this CPU's tick is dead for good. The
/// SDM says a write to the initial count restarts the countdown in whichever
/// mode is current, so the final write makes the periodic timer live whatever
/// happened in between.
unsafe fn program_periodic() {
    if tscdl() {
        tscdl_arm(rdtsc().wrapping_add(TSC_PER_TICK.load(Ordering::Relaxed)));
        return;
    }
    let cnt = TICKS_PER_IRQ.load(Ordering::Relaxed).max(1000);
    apic::write(apic::LAPIC_TIMER_INIT, cnt);
    // Test knob (`timer.dead_delay=<cpu>`): stall once inside the window.
    let c = super::smp::arch_cpu_id();
    let mut stalled = false;
    if DBG_DELAY_CPU.load(Ordering::Relaxed) == c as i32
        && DBG_DELAY_CPU.compare_exchange(c as i32, -1, Ordering::Relaxed, Ordering::Relaxed).is_ok()
    {
        let per = TSC_PER_TICK.load(Ordering::Relaxed);
        let t0 = rdtsc();
        DBG_STALLS.fetch_add(1, Ordering::Relaxed);
        stalled = true;
        while rdtsc().wrapping_sub(t0) < per + per / 2 {} // 15 ms
    }
    apic::write(apic::LAPIC_LVT_TIMER, LVT_PERIODIC);
    if stalled && apic::read(apic::LAPIC_TIMER_CURR) == 0 {
        DBG_KILLED.fetch_add(1, Ordering::Relaxed);
    }
    if DBG_FIXMASK.load(Ordering::Relaxed) & 1 != 0 {
        apic::write(apic::LAPIC_TIMER_INIT, cnt);
    }
}

/// `timer.dead_delay=<cpu>` (debug, off = -1): stall 15 ms once between the
/// two writes of `program_periodic` on that CPU, reproducing the dead tick.
static DBG_DELAY_CPU: core::sync::atomic::AtomicI32 = core::sync::atomic::AtomicI32::new(-1);
/// `timer.fixmask=<m>` (debug, default 7): bit0 = fix 1, reload count after the
/// mode flip; bit1 = fix 2, `check_alive` recovers a dead periodic tick;
/// bit2 = fix 3, a stale one-shot deadline is ignored (`arm_deadline`,
/// `check_alive`).
static DBG_FIXMASK: AtomicU32 = AtomicU32::new(7);
/// Per CPU: timer interrupts taken.
static LOCAL_TICKS: [AtomicU64; TIMER_MAX_CPUS] = [const { AtomicU64::new(0) }; TIMER_MAX_CPUS];
/// check_alive recoveries by the LAPIC state they found (periodic, deadline, realign).
static REC_BY_STATE: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];
/// Times the `timer.dead_delay` stall actually ran (the test requires exactly 1).
static DBG_STALLS: AtomicU64 = AtomicU64::new(0);
/// Stalls after which the countdown read 0 at the LVT flip (the one-shot had expired: tick dead
/// unless fix 1 reloads it).
static DBG_KILLED: AtomicU64 = AtomicU64::new(0);
/// Stale one-shot deadlines ignored (fix 3).
static STALE_IGNORED: AtomicU64 = AtomicU64::new(0);

#[no_mangle]
pub extern "C" fn arch_timer_debug(delay_cpu: i32, fixmask: u32) {
    DBG_DELAY_CPU.store(delay_cpu, Ordering::Relaxed);
    DBG_FIXMASK.store(fixmask, Ordering::Relaxed);
}

/// Re-arm the `timer.dead_delay` stall on `cpu` (written via `/proc/leandros_timer`, root only).
#[no_mangle]
pub extern "C" fn arch_timer_rearm_stall(cpu: i32) {
    DBG_DELAY_CPU.store(cpu, Ordering::Relaxed);
}

/// `out[0]` = dead ticks recovered by `check_alive` (all states), `out[1]` = `dead_delay` stalls consumed,
/// `out[2..5]` = recoveries by state, `out[5]` stale ignored, `out[6]` = stalls that killed the tick,
/// `out[7..7+n]` = per-CPU timer interrupts.
#[no_mangle]
pub extern "C" fn arch_timer_cpu_stats(out: *mut u64, n: usize) {
    unsafe {
        out.write((0..3).map(|i| REC_BY_STATE[i].load(Ordering::Relaxed)).sum());
        out.add(1).write(DBG_STALLS.load(Ordering::Relaxed));
        for i in 0..3 { out.add(2 + i).write(REC_BY_STATE[i].load(Ordering::Relaxed)); }
        out.add(5).write(STALE_IGNORED.load(Ordering::Relaxed));
        out.add(6).write(DBG_KILLED.load(Ordering::Relaxed));
        for i in 0..n.min(TIMER_MAX_CPUS) { out.add(7 + i).write(LOCAL_TICKS[i].load(Ordering::Relaxed)); }
    }
}

/// Per AP: TSC at its most recent tick (APs keep no global time; this only
/// decides whether an interrupt was a tick or a pure deadline interrupt).
static LAST_TICK_TSC: [AtomicU64; TIMER_MAX_CPUS] =
    [const { AtomicU64::new(0) }; TIMER_MAX_CPUS];

/// Absolute `monotonic_ns()` instant → TSC value at the rate of now, rounded up.
fn ns_to_tsc(ns: u64) -> u64 { sched::clock::CLOCK.count_at(ns).unwrap_or(u64::MAX / 2) }

/// TSC cycles from now until `target` → LAPIC initial count (divide-by-16
/// units), biased 1/256 late so the APIC and TSC calibrations disagreeing by
/// a hair cannot make the interrupt land before the instant it is for (an
/// early one is harmless — the handler re-arms — but costs an interrupt).
fn tsc_delta_to_count(delta: u64) -> u32 {
    let per = TSC_PER_TICK.load(Ordering::Relaxed).max(1);
    let tpi = TICKS_PER_IRQ.load(Ordering::Relaxed) as u128;
    let c = (delta as u128) * tpi / per as u128;
    (c + c / 256 + 1).min(u32::MAX as u128) as u32
}

/// Arm this CPU's one-shot timer for the absolute `monotonic_ns()` instant
/// `deadline_ns` when it is sooner than what is armed already (see
/// `sched::register_poll_deadline`). Safe from task or IRQ context.
pub fn arm_deadline(deadline_ns: u64) {
    if TSC_PER_TICK.load(Ordering::Relaxed) == 0 || TICKS_PER_IRQ.load(Ordering::Relaxed) == 0 {
        return;
    }
    let flags = crate::arch_interrupt_save();
    let cpu = unsafe { super::smp::arch_cpu_id() }.min(TIMER_MAX_CPUS - 1);
    let t = ns_to_tsc(deadline_ns);
    let mut os = ONESHOT_TSC[cpu].load(Ordering::Relaxed);
    // A deadline more than 4 ticks in the past will never fire (lost
    // interrupt): it must not shadow new, later deadlines.
    if DBG_FIXMASK.load(Ordering::Relaxed) & 4 != 0 && os != u64::MAX && rdtsc().wrapping_sub(os) < u64::MAX / 2
        && rdtsc().wrapping_sub(os) > 4 * TSC_PER_TICK.load(Ordering::Relaxed) {
        os = u64::MAX;
        STALE_IGNORED.fetch_add(1, Ordering::Relaxed);
    }
    if t < os {
        ONESHOT_TSC[cpu].store(t, Ordering::Relaxed);
        if tscdl() {
            // Only ever pull the programmed deadline earlier: the pending one
            // may be the next tick, which must not slip.
            if t < TSCDL_TARGET[cpu].load(Ordering::Relaxed) {
                unsafe { tscdl_arm(t); }
                LAPIC_STATE[cpu].store(ST_DEADLINE, Ordering::Relaxed);
            }
            crate::arch_interrupt_restore(flags);
            return;
        }
        let want = tsc_delta_to_count(t.saturating_sub(rdtsc()));
        // CURR reads 0 when a one-shot already expired with its interrupt
        // still pending (IRQs are masked here): that handler will see the new
        // ONESHOT_TSC and program it, so leave the hardware alone.
        let cur = unsafe { apic::read(apic::LAPIC_TIMER_CURR) };
        if want < cur {
            unsafe { program_oneshot(want); }
            LAPIC_STATE[cpu].store(ST_DEADLINE, Ordering::Relaxed);
        }
    }
    crate::arch_interrupt_restore(flags);
}

/// Service a due one-shot deadline and reprogram the countdown for whichever
/// comes first, the deadline or the next tick at `next_tick` (TSC). Returns the
/// LAPIC state the interrupt was taken in.
fn deadline_irq(cpu: usize, next_tick: u64) -> u32 {
    let st = LAPIC_STATE[cpu].load(Ordering::Relaxed);
    let now = rdtsc();
    LOCAL_TICKS[cpu].fetch_add(1, Ordering::Relaxed);
    LAST_IRQ_TSC[cpu].store(now, Ordering::Relaxed);
    let os = ONESHOT_TSC[cpu].load(Ordering::Relaxed);
    if os != u64::MAX && now >= os {
        ONESHOT_TSC[cpu].store(u64::MAX, Ordering::Relaxed);
        let next = sched::timer_deadline_irq();
        if next != u64::MAX {
            ONESHOT_TSC[cpu].store(ns_to_tsc(next), Ordering::Relaxed);
        }
    }
    let os = ONESHOT_TSC[cpu].load(Ordering::Relaxed);
    let now = rdtsc();
    if tscdl() {
        // Always a one-shot: the earlier of the pending deadline and the next
        // tick on the grid. ST_DEADLINE = this one may not be a tick.
        unsafe {
            if os < next_tick {
                tscdl_arm(os.max(now));
                LAPIC_STATE[cpu].store(ST_DEADLINE, Ordering::Relaxed);
            } else {
                tscdl_arm(next_tick.max(now));
                LAPIC_STATE[cpu].store(ST_PERIODIC, Ordering::Relaxed);
            }
        }
        return st;
    }
    unsafe {
        if os < next_tick {
            program_oneshot(tsc_delta_to_count(os.saturating_sub(now)));
            LAPIC_STATE[cpu].store(ST_DEADLINE, Ordering::Relaxed);
        } else if st == ST_DEADLINE {
            program_oneshot(tsc_delta_to_count(next_tick.saturating_sub(now)));
            LAPIC_STATE[cpu].store(ST_REALIGN, Ordering::Relaxed);
        } else if st == ST_REALIGN {
            program_periodic();
            LAPIC_STATE[cpu].store(ST_PERIODIC, Ordering::Relaxed);
        }
    }
    st
}

/// Self-check for a dead local timer: a lost one-shot interrupt, or a periodic
/// tick killed by the `program_periodic` mode-flip race (see there). If this
/// CPU has taken no timer interrupt for 4 ticks, restore periodic mode (a
/// still-future one-shot deadline is kept for the next tick to program). Called by the
/// scheduler wherever it opens an IRQ window. Returns true when it re-armed.
pub fn check_alive() -> bool {
    let per = TSC_PER_TICK.load(Ordering::Relaxed);
    if per == 0 { return false; }
    let cpu = unsafe { super::smp::arch_cpu_id() }.min(TIMER_MAX_CPUS - 1);
    let last = LAST_IRQ_TSC[cpu].load(Ordering::Relaxed);
    // Fast path (one rdtsc, no cli): a live CPU ticked within 4 periods.
    if last == 0 || rdtsc().wrapping_sub(last) <= 4 * per { return false; }
    let st = LAPIC_STATE[cpu].load(Ordering::Relaxed);
    // A periodic timer cannot go quiet by itself, except through the
    // program_periodic race (see there). `timer.fixmask` bit1 clear (debug
    // knob, only settable on the command line) restores the old exemption.
    // TSC-deadline mode has no periodic hardware: every tick is a one-shot
    // that a lost write or interrupt can kill, so ST_PERIODIC is checked too.
    if st == ST_PERIODIC && !tscdl() && DBG_FIXMASK.load(Ordering::Relaxed) & 2 == 0 { return false; }
    let flags = crate::arch_interrupt_save();
    // Re-check with IRQs off: the tick may have landed meanwhile.
    let last = LAST_IRQ_TSC[cpu].load(Ordering::Relaxed);
    let mut rearmed = false;
    if rdtsc().wrapping_sub(last) > 4 * per {
        // No logging here: this runs from IRQ-window and idle paths that may
        // hold or interrupt the console. The count is in /proc/leandros_timer.
        REC_BY_STATE[(st as usize).min(2)].fetch_add(1, Ordering::Relaxed);
        let os = ONESHOT_TSC[cpu].load(Ordering::Relaxed);
        if DBG_FIXMASK.load(Ordering::Relaxed) & 4 != 0 && os != u64::MAX
            && os.wrapping_sub(rdtsc()) >= u64::MAX / 2 { // already past: stale
            ONESHOT_TSC[cpu].store(u64::MAX, Ordering::Relaxed);
            STALE_IGNORED.fetch_add(1, Ordering::Relaxed);
        }
        unsafe { program_periodic(); }
        LAPIC_STATE[cpu].store(ST_PERIODIC, Ordering::Relaxed);
        LAST_IRQ_TSC[cpu].store(rdtsc(), Ordering::Relaxed);
        rearmed = true;
    }
    crate::arch_interrupt_restore(flags);
    rearmed
}

/// Called from the timer IRQ handler (vector 32) on every APIC timer tick.
///
/// Every CPU ticks its own LAPIC timer; global timekeeping and UART polling
/// are BSP-only so wall-clock ticks don't advance N× faster with N CPUs and
/// the single serial FIFO has a single consumer.
///
/// The LAPIC timer is periodic on an exact grid, but an interrupt is not a
/// tick of time: when the BSP takes one late by more than a period (QEMU TCG
/// delivers the expiry from its main loop and skips an expiry it is already
/// past; a long IRQ-masked section merges two into one pending bit), the
/// missed periods used to vanish from `TICK_COUNT` — measured as the guest
/// clock running 1–36 % slow on x86_64/TCG, worse under load. So the tick
/// count is anchored to a TSC grid instead: each interrupt accounts however
/// many whole `TSC_PER_TICK` periods have elapsed since the last accounted
/// grid point (normally one; zero on an early or spurious one), and the
/// scheduler is told the number so `sched::ticks()` keeps time.
#[inline]
pub fn on_tick() {
    let cpu = unsafe { super::smp::arch_cpu_id() };
    let c = cpu.min(TIMER_MAX_CPUS - 1);
    let mut elapsed = 1u64;
    let per = TSC_PER_TICK.load(Ordering::Relaxed);
    if cpu == 0 {
        CPU0_TIMER_IRQS.fetch_add(1, Ordering::Relaxed);
        let grid = GRID_TSC.load(Ordering::Relaxed);
        if per != 0 && grid != 0 {
            elapsed = rdtsc().wrapping_sub(grid) / per;
            GRID_TSC.store(grid.wrapping_add(elapsed.wrapping_mul(per)), Ordering::Relaxed);
            if elapsed > 1 { CATCH_UP_TICKS.fetch_add(elapsed - 1, Ordering::Relaxed); }
        }
        if per != 0 {
            let next_tick = GRID_TSC.load(Ordering::Relaxed).wrapping_add(per);
            let st = deadline_irq(c, next_tick);
            // A pure deadline interrupt (no grid point passed) is not a tick.
            if st == ST_DEADLINE && elapsed == 0 {
                CPU0_DEADLINE_EARLY.fetch_add(1, Ordering::Relaxed);
                return;
            }
        }
        let t0 = TICK_COUNT.fetch_add(elapsed, Ordering::Relaxed);
        if (t0 + elapsed) / 100 != t0 / 100 { super::pvclock::watch(TSC_KHZ.load(Ordering::Relaxed)); }

        // Poll VirtIO input devices (keyboard + tablet). The primary x86_64
        // console keyboard still comes from the UART drain below; this drains
        // the virtio-tablet's absolute-pointer events into evdev event1.
        drivers::virtio_keyboard::poll_events();
        // USB HID keyboards/mice: harvest the reports the xHCI queued since
        // the last tick (try_lock only; see drivers::usb_hid).
        drivers::usb_hid::poll();

        // Poll UART for keyboard input and push to evdev.
        // NOTE: This consumes bytes that would otherwise go to fd 0 (stdin).
        // Flow-controlled (evdev_server::serial_rx_drain): bytes the console
        // cannot take yet wait in its backlog or in the UART, never dropped.
        // Polled, so a throttled return needs nothing more here.
        UART_DRAINS.fetch_add(1, Ordering::Relaxed);
        let _ = evdev_server::serial_rx_drain(&mut || unsafe { super::serial_read_byte() });

        // One poll wake for everything this tick drained — virtio input above
        // and the UART bytes just now. Must come after BOTH, which is why it is
        // here and not at the end of `poll_events`. No-op unless the burst mode
        // is compiled in (see `evdev_server::WAKE_MODE`).
        evdev_server::flush_pending_wake();
    } else if per != 0 {
        let now = rdtsc();
        let last = LAST_TICK_TSC[c].load(Ordering::Relaxed);
        let is_tick = LAPIC_STATE[c].load(Ordering::Relaxed) != ST_DEADLINE
            || last == 0 || now.wrapping_sub(last) >= per;
        if is_tick { LAST_TICK_TSC[c].store(now, Ordering::Relaxed); }
        let base = if is_tick { now } else { last };
        deadline_irq(c, base.wrapping_add(per));
        if !is_tick { return; }
    }

    super::cpufreq::tick(c);
    sched::timer_tick_irq(elapsed);
}
