//! AArch64 generic timer — EL1 virtual timer (CNTV), 100 Hz.
//!
//! The IRQ (PPI #27) is routed through the GIC by `gic::init()` before this
//! module is initialised.
//!
//! ## Timekeeping model
//!
//! Every CPU's tick is programmed as an ABSOLUTE compare value on a fixed grid:
//! deadline `k` is `EPOCH + k × interval` in CNTVCT_EL0 units, and `on_tick`
//! arms the next grid point strictly after "now". The interrupt latency of a
//! tick therefore never leaks into the period. It used to: the handler
//! reloaded `CNTV_TVAL_EL0` (a countdown from *now*), so a tick taken 4 ms late
//! — the cost of a `wfi` wake through Hypervisor.framework — scheduled the next
//! one 14 ms after the previous, and the "100 Hz" tick ran at 71 Hz idle and
//! 85 Hz under load. Every second of guest time was 1.2–1.4 host seconds.
//!
//! When the handler finds that more than one grid point has passed (a long
//! IRQ-masked section, a stalled vCPU, a lost timer edge later repaired by
//! `check_alive`), it does NOT fire the missed ticks back to back: it skips to
//! the next future grid point and hands the scheduler the number of grid points
//! that elapsed, so `sched::ticks()` stays a faithful 10 ms count of real time
//! and every tick-based deadline (nanosleep, poll, futex, timerfd) expires when
//! it should — without an interrupt storm.
//!
//! CLOCK_MONOTONIC (`monotonic_ns`) is read straight from CNTVCT_EL0 against
//! the same epoch, not from the tick count, so it is exact and continuous;
//! `sched::ticks() × 10 ms` trails it by at most one interval plus the latency
//! of the tick in flight, which is the direction deadlines need (never early).
//!
//! Ref: ARM Architecture Reference Manual §D11 (Generic Timer)

use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

/// Target interrupt rate.
const TICK_HZ: u64 = 100;

/// CNTVCT_EL0 at `init` on the BSP — the origin of both the tick grid and
/// CLOCK_MONOTONIC. 0 until the BSP timer has started.
static EPOCH: AtomicU64 = AtomicU64::new(0);

/// Total grid points the BSP's handler found already elapsed beyond the one it
/// was servicing (each is a tick accounted without its own interrupt).
static CATCH_UP_TICKS: AtomicU64 = AtomicU64::new(0);
/// Diagnostics for `/proc/stat` `timerstat` (same layout as x86_64): cpu0 timer
/// interrupts, pure-deadline ones that returned early, UART RX drains (the
/// tick fallback plus the RX interrupt).
static CPU0_TIMER_IRQS: AtomicU64 = AtomicU64::new(0);
static CPU0_DEADLINE_EARLY: AtomicU64 = AtomicU64::new(0);
static TICK_DRAINS: AtomicU64 = AtomicU64::new(0);

/// `[ticks, timer irqs, deadline-only irqs that returned early, uart drains]`.
#[no_mangle]
pub extern "C" fn arch_timer_stats(out: *mut u64) {
    unsafe {
        out.add(0).write(ticks());
        out.add(1).write(CPU0_TIMER_IRQS.load(Ordering::Relaxed));
        out.add(2).write(CPU0_DEADLINE_EARLY.load(Ordering::Relaxed));
        out.add(3).write(TICK_DRAINS.load(Ordering::Relaxed)
            + super::uart::UART_RX_IRQS.load(Ordering::Relaxed));
        out.add(4).write(evdev_server::SERIAL_RX_BYTES.load(Ordering::Relaxed));
    }
}

const TIMER_MAX_CPUS: usize = sched::MAX_CPUS;

/// Per CPU: the grid point (counter value) of the most recent tick this CPU
/// has accounted for. The programmed compare value is always `GRID + interval`.
/// 0 = timer not started on that CPU.
static GRID_CPU: [AtomicU64; TIMER_MAX_CPUS] =
    [const { AtomicU64::new(0) }; TIMER_MAX_CPUS];

/// CNTVCT_EL0 at each CPU's most recent tick INTERRUPT (0 = timer not started
/// yet). `check_alive` compares it against the counter to catch a virtual
/// timer that stopped delivering: a lost interrupt would silence that CPU's
/// tick forever — and on the BSP that freezes `sched::ticks()`, every
/// `nanosleep`, every poll deadline and the audio pump at once, with no panic
/// and no output.
static LAST_TICK_CNT_CPU: [AtomicU64; TIMER_MAX_CPUS] =
    [const { AtomicU64::new(0) }; TIMER_MAX_CPUS];
/// Times `check_alive` had to re-arm this CPU's timer (for the watchdog line).
static REARMS: [core::sync::atomic::AtomicU32; TIMER_MAX_CPUS] =
    [const { core::sync::atomic::AtomicU32::new(0) }; TIMER_MAX_CPUS];

/// Read the always-on virtual counter.
#[inline]
fn cntvct() -> u64 {
    let c: u64;
    // ISB first: CNTVCT_EL0 reads may be speculated past earlier instructions;
    // for a clock that has to agree with the tick grid that is not acceptable.
    unsafe { core::arch::asm!("isb", "mrs {}, cntvct_el0", out(reg) c, options(nomem, nostack)); }
    c
}

/// Host tick timer selection. Without the `kvm` feature the host always uses
/// the EL1 virtual timer (CNTV). At EL2 under VHE (kvm builds only) it uses
/// `cntp_*_el0`, which E2H redirects to the EL2 physical timer CNTHP (INTID 26);
/// the EL1 virtual timer then belongs to guests.
#[cfg(feature = "kvm")]
#[inline]
fn hyp_timer() -> bool { super::hyp::at_el2() }

#[inline]
fn write_cval(v: u64) {
    unsafe {
        #[cfg(feature = "kvm")]
        if hyp_timer() {
            core::arch::asm!("msr cntp_cval_el0, {}", in(reg) v, options(nomem, nostack));
            return;
        }
        core::arch::asm!("msr cntv_cval_el0, {}", in(reg) v, options(nomem, nostack));
    }
}

#[inline]
fn read_cval() -> u64 {
    let v: u64;
    unsafe {
        #[cfg(feature = "kvm")]
        if hyp_timer() {
            core::arch::asm!("mrs {}, cntp_cval_el0", out(reg) v, options(nomem, nostack));
            return v;
        }
        core::arch::asm!("mrs {}, cntv_cval_el0", out(reg) v, options(nomem, nostack));
    }
    v
}

#[inline]
fn read_ctl() -> u64 {
    let v: u64;
    unsafe {
        #[cfg(feature = "kvm")]
        if hyp_timer() {
            core::arch::asm!("mrs {}, cntp_ctl_el0", out(reg) v, options(nomem, nostack));
            return v;
        }
        core::arch::asm!("mrs {}, cntv_ctl_el0", out(reg) v, options(nomem, nostack));
    }
    v
}

#[inline]
fn write_ctl(v: u64) {
    unsafe {
        #[cfg(feature = "kvm")]
        if hyp_timer() {
            core::arch::asm!("msr cntp_ctl_el0, {}", in(reg) v, options(nomem, nostack));
            return;
        }
        core::arch::asm!("msr cntv_ctl_el0, {}", in(reg) v, options(nomem, nostack));
    }
}

/// Monotonic nanoseconds since the BSP timer started.
///
/// Read directly from the free-running counter (CNTFRQ_EL0 is exact for the
/// architecture, and CNTVCT_EL0 is the same clock on every PE). It is not
/// interpolated from the tick count any more — that made the clock inherit
/// every period error of the tick, and clamped it inside a 10 ms window so a
/// 14 ms tick period read as 10 ms of elapsed time: the guest clock ran 15–30 %
/// slow under HVF. Zero before `init` (nothing consults the clock that early
/// except the boot log, and a zero there is honest).
///
/// Sub-tick resolution is load-bearing for userspace, not cosmetic: Mesa's
/// venus ring throttles renderer wake-ups to one per 1 ms using this clock and
/// hangs when two submissions read the same timestamp.
pub fn monotonic_ns() -> u64 {
    sched::clock::CLOCK.now(cntvct).unwrap_or(0)
}

/// [`monotonic_ns`] for the start of a system call, without the ISB of `cntvct`.
///
/// The ISB keeps the counter read from being done before earlier instructions.
/// Here the exception entry does that for everything before the call: it is a
/// context synchronization event like the ISB (Arm ARM; with FEAT_ExS only
/// while SCTLR_EL1.EIS is 1, which `mmu::enable_identity` sets). So the value is
/// never from before the call; it can only be from before some instructions of
/// the entry path, which belong to the call. The clock's numbers may then be
/// read after the counter: when the rate changes just then, the result is off
/// by the change over those few instructions.
/// For accounting only: two of these are not ordered with each other.
#[inline]
pub fn syscall_entry_ns() -> u64 {
    fn count() -> u64 {
        let c: u64;
        unsafe { core::arch::asm!("mrs {}, cntvct_el0", out(reg) c, options(nomem, nostack)); }
        c
    }
    sched::clock::CLOCK.now(count).unwrap_or(0)
}

/// The counter behind the clocks, read in program order.
pub fn clock_count() -> u64 { cntvct() }

/// `(epoch count, mult, shift)` of the monotonic clock, or `None` before `init`.
pub fn clock_params() -> Option<(u64, u64, u32)> { sched::clock::CLOCK.params().map(|p| (p.epoch, p.mult, p.shift)) }

/// Whole 10 ms ticks of real time since the BSP timer started, from the
/// counter (what `sched::ticks()` converges to after each BSP tick).
#[inline]
pub fn ticks() -> u64 {
    let e = EPOCH.load(Ordering::Relaxed);
    if e == 0 { return 0; }
    cntvct().wrapping_sub(e) / interval()
}

/// Ticks the BSP has had to account without their own interrupt (diagnostic).
pub fn catch_up_ticks() -> u64 {
    CATCH_UP_TICKS.load(Ordering::Relaxed)
}

/// Read the hardware timer frequency (CNTFRQ_EL0).
pub fn freq() -> u64 {
    let f: u64;
    unsafe {
        core::arch::asm!("mrs {}, cntfrq_el0", out(reg) f, options(nomem, nostack));
    }
    f
}

/// Resolution of `monotonic_ns` in nanoseconds: the period of the generic
/// timer, floored at 1 ns. Falls back to a whole tick if CNTFRQ_EL0 reads zero,
/// so the answer is never better than what the clock can actually deliver.
pub fn resolution_ns() -> u64 {
    let f = freq();
    if f == 0 { return 10_000_000; }
    (1_000_000_000u64 / f).max(1)
}

/// Counter units in one tick interval.
#[inline]
fn interval() -> u64 {
    let f = freq();
    if f == 0 { 1_000_000 } else { f / TICK_HZ } // guard against uninitialised freq
}

/// Per CPU: the earliest pending one-shot deadline (CNTVCT units) armed by
/// `arm_deadline`, `u64::MAX` = none. The compare value is always
/// `min(next grid point, ONESHOT_CPU)`, so a timed wait is serviced within
/// interrupt latency of its deadline instead of at the next 10 ms grid point.
/// Only this CPU touches its slot, with IRQs masked.
static ONESHOT_CPU: [AtomicU64; TIMER_MAX_CPUS] =
    [const { AtomicU64::new(u64::MAX) }; TIMER_MAX_CPUS];

/// Absolute `monotonic_ns()` instant → counter value at the rate of now, rounded
/// UP (so the compare never fires before the deadline on the clock that judges
/// it).
fn ns_to_cnt(ns: u64) -> u64 { sched::clock::CLOCK.count_at(ns).unwrap_or(u64::MAX / 2) }

/// Arm this CPU's one-shot timer for the absolute `monotonic_ns()` instant
/// `deadline_ns` when it is sooner than what is armed already (see
/// `sched::register_poll_deadline`). Safe from task or IRQ context.
pub fn arm_deadline(deadline_ns: u64) {
    let cpu = unsafe { super::smp::arch_cpu_id() }.min(TIMER_MAX_CPUS - 1);
    let daif: u64;
    unsafe {
        core::arch::asm!("mrs {}, daif", "msr daifset, #2", out(reg) daif, options(nomem, nostack));
    }
    let grid = GRID_CPU[cpu].load(Ordering::Relaxed);
    if grid != 0 && EPOCH.load(Ordering::Relaxed) != 0 {
        let c = ns_to_cnt(deadline_ns);
        if c < ONESHOT_CPU[cpu].load(Ordering::Relaxed) {
            ONESHOT_CPU[cpu].store(c, Ordering::Relaxed);
            if c < grid.wrapping_add(interval()) {
                write_cval(c);
                unsafe { core::arch::asm!("isb", options(nomem, nostack)); }
            }
        }
    }
    unsafe { core::arch::asm!("msr daif, {}", in(reg) daif, options(nomem, nostack)); }
}

/// Advance this CPU's grid past `now` and program the compare value for the
/// first grid point strictly after it. Returns how many grid points were at or
/// before `now` — the ticks of real time this CPU has to account for (1 on a
/// tick that arrived on time, 0 on a spurious interrupt, N after a stall).
fn advance_grid(cpu: usize, now: u64) -> u64 {
    let iv = interval();
    let grid = GRID_CPU[cpu].load(Ordering::Relaxed);
    let due = grid.wrapping_add(iv);
    let passed = if now.wrapping_sub(due) < (1u64 << 63) {
        // due <= now: the point we were armed for has passed, plus however
        // many whole intervals after it.
        now.wrapping_sub(due) / iv + 1
    } else {
        0
    };
    let new_grid = grid.wrapping_add(passed.wrapping_mul(iv));
    GRID_CPU[cpu].store(new_grid, Ordering::Relaxed);
    write_cval(new_grid.wrapping_add(iv));
    passed
}

/// Initialise this CPU's virtual timer and unmask IRQs at EL1.
///
/// Must be called after `gic::init()` / `gic::init_cpu_interface()` so the IRQ
/// reaches the CPU. The BSP defines the epoch; APs join the same grid so all
/// CPUs tick at (nominally) the same instants and `monotonic_ns` has one
/// origin.
pub fn init() {
    let cpu = unsafe { super::smp::arch_cpu_id() }.min(TIMER_MAX_CPUS - 1);
    let now = cntvct();
    let iv = interval();
    let epoch = if cpu == 0 {
        sched::clock::CLOCK.start(now, freq());
        EPOCH.store(now, Ordering::Release);
        now
    } else {
        let e = EPOCH.load(Ordering::Acquire);
        if e == 0 { now } else { e }
    };
    // The grid point at or before now, on the BSP's grid.
    let grid = epoch.wrapping_add((now.wrapping_sub(epoch) / iv).wrapping_mul(iv));
    GRID_CPU[cpu].store(grid, Ordering::Relaxed);
    LAST_TICK_CNT_CPU[cpu].store(now, Ordering::Relaxed);
    unsafe {
        // EL0 may read the virtual counter (CNTVCT_EL0, and with it
        // CNTFRQ_EL0), nothing else: exactly Linux's
        // arch_counter_set_user_access. Userspace reads it directly (Highway's
        // timer in libhwy, loaded by libjxl <- libavcodec; any vDSO-style
        // clock); left at its reset value, CNTKCTL_EL1 traps the read (EC
        // 0x18) and the process dies with SIGILL. The physical counter and
        // both timers' registers stay EL1-only. Per CPU: the register is
        // banked per PE, and every CPU runs this.
        let mut kctl: u64;
        core::arch::asm!("mrs {}, cntkctl_el1", out(reg) kctl, options(nomem, nostack));
        // EL0PCTEN EL0VCTEN EL0VTEN EL0PTEN plus a guest's event-stream bits (EVNTEN/DIR/I 0..9 incl., EVNTIS 17)
        kctl &= !(0x3ff | (1 << 17));
        kctl |= 1 << 1; // EL0VCTEN
        core::arch::asm!("msr cntkctl_el1, {}", in(reg) kctl, options(nomem, nostack));

        write_cval(grid.wrapping_add(iv));
        // Enable the timer: ENABLE=1, IMASK=0.
        write_ctl(1);
        core::arch::asm!("isb", options(nomem, nostack));

        // Unmask IRQ exceptions at EL1 (clear DAIF.I, bit 7).
        core::arch::asm!("msr daifclr, #2", options(nomem, nostack));
    }
}

/// Self-check for a silently dead local timer; re-arms it if so.
///
/// Called by the scheduler wherever it opens an IRQ window. If this CPU has
/// had interrupts enabled and still not ticked for `2 s` of counter time, the
/// virtual timer is not going to fire on its own (the hypervisor lost the
/// edge; the compare value sits in the past with nothing re-asserting it), so
/// program a FUTURE compare value — the next grid point after now — and say so
/// on the raw UART. The grid itself is left where it was: the tick that then
/// fires finds every missed grid point and accounts them all at once, so the
/// clock does not lose the silent stretch. Cost on the normal path: one counter
/// read and a compare. Returns true when a re-arm was needed.
pub fn check_alive() -> bool {
    let cpu = unsafe { super::smp::arch_cpu_id() }.min(TIMER_MAX_CPUS - 1);
    let last = LAST_TICK_CNT_CPU[cpu].load(Ordering::Relaxed);
    if last == 0 { return false; }
    let now = cntvct();
    let f = freq();
    if f == 0 || now.wrapping_sub(last) < 2 * f { return false; }
    // Claim the report so a spinning caller prints once per episode.
    if LAST_TICK_CNT_CPU[cpu].compare_exchange(last, now, Ordering::Relaxed, Ordering::Relaxed).is_err() {
        return false;
    }
    let n = REARMS[cpu].fetch_add(1, Ordering::Relaxed) + 1;
    let ctl: u64;
    let cval: u64;
    ctl = read_ctl();
    cval = read_cval();
    let iv = interval();
    let grid = GRID_CPU[cpu].load(Ordering::Relaxed);
    // First grid point strictly after now (≤ one interval away).
    let next = grid.wrapping_add((now.wrapping_sub(grid) / iv + 1).wrapping_mul(iv));
    unsafe {
        write_cval(next);
        write_ctl(1);
        core::arch::asm!("isb", options(nomem, nostack));
    }
    extern "C" { fn arch_serial_putc(c: u8); fn print_number(n: u32); fn print_hex(n: usize); }
    fn s(m: &str) { for &b in m.as_bytes() { unsafe { arch_serial_putc(b) } } }
    s("\n[TIMER] cpu"); unsafe { print_number(cpu as u32) };
    s(" virtual timer silent for "); unsafe { print_number((now.wrapping_sub(last) / (f / 1000).max(1)) as u32) };
    s(" ms with IRQ windows open: cntv_ctl="); unsafe { print_hex(ctl as usize) };
    s(" cval-now="); unsafe { print_hex(cval.wrapping_sub(now) as usize) };
    s(" re-armed (#"); unsafe { print_number(n) }; s(")\n");
    true
}

/// Called from the IRQ handler when PPI #27 fires (Virtual Timer).
///
// ── how long a due tick waited on a CPU that would have taken it (`sched.tickcyc=1`) ──
//
// In user code and in the idle loop's halt interrupts are open. When the timer's interrupt has been due there for long, nothing
// in this kernel held it back: whatever could (interrupts masked, a loop, a timer armed late, its interrupt disabled or not
// completed) ends in kernel code on this CPU, and the CPU has executed none since it entered that stretch. So the machine did not
// run the CPU, or did not deliver the interrupt.

// Each in a section of its own, like `smp::KEY_TO_INDEX`: merged with other statics they change how untouched code addresses those.
#[link_section = ".bss.open_on"]
static OPEN_ON: AtomicBool = AtomicBool::new(false);
/// Counter value when the CPU last left the kernel or an interrupt (`ret_to_user`), and when it last halted. 0 = not yet.
#[link_section = ".bss.ret_at"]
static RET_AT: [AtomicU64; TIMER_MAX_CPUS] = [const { AtomicU64::new(0) }; TIMER_MAX_CPUS];
#[link_section = ".bss.halt_at"]
static HALT_AT: [AtomicU64; TIMER_MAX_CPUS] = [const { AtomicU64::new(0) }; TIMER_MAX_CPUS];
/// The sum of such waits since the CPU's last tick, in counter ticks. Only the CPU itself uses its own.
#[link_section = ".bss.open"]
static OPEN: [AtomicU64; TIMER_MAX_CPUS] = [const { AtomicU64::new(0) }; TIMER_MAX_CPUS];

pub fn open_enable() {
    OPEN_ON.store(true, Ordering::Release);
    super::exception::ret_opt(super::exception::RET_NOTE);
}

/// From `ret_to_user`, right before the return, IRQs masked.
#[no_mangle]
extern "C" fn a64_note_return() {
    let cpu = unsafe { super::smp::arch_cpu_id() }.min(TIMER_MAX_CPUS - 1);
    RET_AT[cpu].store(cntvct(), Ordering::Relaxed);
}

/// The idle loop is about to halt `cpu`, IRQs masked.
#[inline]
pub fn note_halt(cpu: usize) {
    if OPEN_ON.load(Ordering::Relaxed) { HALT_AT[cpu.min(TIMER_MAX_CPUS - 1)].store(cntvct(), Ordering::Relaxed); }
}

// The idle loop's halt, with IRQs open only for the `wfi`: an interrupt taken there returns to `a64_halt_wfi` or right after it.
core::arch::global_asm!(
    ".section .text.a64_halt, \"ax\"", ".balign 16",
    ".globl a64_halt", "a64_halt:", "msr daifclr, #2",
    ".globl a64_halt_wfi", "a64_halt_wfi:", "wfi", "msr daifset, #2", "ret",
    ".previous",
);
extern "C" {
    pub fn a64_halt();
    fn a64_halt_wfi();
}

/// At the entry of interrupt `irq`, acknowledged and not handled yet, on `cpu` with IRQs masked.
#[inline]
pub fn irq_open(cpu: usize, irq: u32, now: u64, elr: u64, spsr: u64) {
    if OPEN_ON.load(Ordering::Relaxed) { note_open(cpu.min(TIMER_MAX_CPUS - 1), irq, now, elr, spsr); }
}

#[cold]
fn note_open(cpu: usize, irq: u32, now: u64, elr: u64, spsr: u64) {
    let ret = RET_AT[cpu].load(Ordering::Relaxed);
    let since = if spsr & 0xf == 0 { ret } else {
        let halt = a64_halt_wfi as *const () as u64;
        if elr != halt && elr != halt + 4 { return; }
        ret.max(HALT_AT[cpu].load(Ordering::Relaxed))
    };
    let due = now.saturating_sub(read_cval());
    if since == 0 || due < freq() / 1000 { return; }
    // Another interrupt may be taken first after a pause. The timer's counts then only if this CPU would take it next.
    let timer = |id| id == super::gic::ppi_virt_timer() || id == super::gic::ppi_phys_timer();
    if !timer(irq) && !timer(super::gic::next_pending()) { return; }
    OPEN[cpu].fetch_add(due.min(now.saturating_sub(since)), Ordering::Relaxed);
}

/// At a tick of `cpu`, on it: the sum since its tick before; None = not measured.
fn take_open_ms(cpu: usize) -> Option<u64> {
    OPEN_ON.load(Ordering::Acquire).then(|| OPEN[cpu].swap(0, Ordering::Relaxed) / (freq() / 1000).max(1))
}

/// Arms the next grid point on this CPU's (banked) timer and accounts the
/// elapsed ticks. Global timekeeping and device polling are BSP-only so
/// wall-clock ticks don't advance N× faster with N CPUs and the single
/// UART/virtio queues have a single consumer.
pub fn on_tick() {
    let cpu = unsafe { super::smp::arch_cpu_id() }.min(TIMER_MAX_CPUS - 1);
    let now = cntvct();
    let cval = read_cval();
    let due = GRID_CPU[cpu].load(Ordering::Relaxed).wrapping_add(interval());
    let passed = advance_grid(cpu, now);
    if cpu == 0 && passed != 0 && GRID_CPU[0].load(Ordering::Relaxed) != 0 {
        // How long this tick waited behind masked IRQs (#101 diagnostics).
        super::uart::IRQ_LATE_MAX_TICKS.fetch_max(now.wrapping_sub(due), Ordering::Relaxed);
    }
    LAST_TICK_CNT_CPU[cpu].store(now, Ordering::Relaxed);
    if cpu == 0 { CPU0_TIMER_IRQS.fetch_add(1, Ordering::Relaxed); }

    // One-shot deadline: service it if due (any CPU), then fold the next
    // pending deadline back into the compare value (advance_grid just set it
    // to the next grid point).
    let os = ONESHOT_CPU[cpu].load(Ordering::Relaxed);
    if os != u64::MAX && now >= os {
        ONESHOT_CPU[cpu].store(u64::MAX, Ordering::Relaxed);
        let next = sched::timer_deadline_irq();
        if next != u64::MAX {
            ONESHOT_CPU[cpu].store(ns_to_cnt(next), Ordering::Relaxed);
        }
    }
    let os = ONESHOT_CPU[cpu].load(Ordering::Relaxed);
    let next_grid = GRID_CPU[cpu].load(Ordering::Relaxed).wrapping_add(interval());
    if os < next_grid {
        write_cval(os);
    }
    // A pure deadline interrupt (no grid point passed) is not a tick: no
    // device polling, no tick hooks, no timeslice accounting.
    if passed == 0 {
        if cpu == 0 { CPU0_DEADLINE_EARLY.fetch_add(1, Ordering::Relaxed); }
        return;
    }

    if cpu == 0 {
        if passed > 1 {
            CATCH_UP_TICKS.fetch_add(passed - 1, Ordering::Relaxed);
        }

        // Poll VirtIO Keyboard
        drivers::virtio_keyboard::poll_events();
        // USB HID keyboards/mice: harvest the reports the xHCI queued since
        // the last tick (try_lock only; see drivers::usb_hid).
        drivers::usb_hid::poll();

        // Poll UART for keyboard input and push to evdev (fallback drain;
        // the primary aarch64 path is the UART IRQ in exception.rs).
        // Flow-controlled (evdev_server::serial_rx_drain). The RX interrupt
        // is masked while the backlog is full; once a drain gets through
        // without throttling, unmask it again.
        super::gic::uart_irq_diag_tick();
        TICK_DRAINS.fetch_add(1, Ordering::Relaxed);
        let throttled = evdev_server::serial_rx_drain(&mut || {
            let b = unsafe { super::uart::getc() };
            if b.is_some() {
                super::uart::UART_RX_TICK_BYTES.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
            }
            b
        });
        unsafe { super::uart::set_rx_irq(!throttled); }
        // Serial reset sequence (lane piwdt): with a reader that stopped
        // draining (a wedged shell), the backlog stays full and the RX bytes
        // would sit in the FIFO forever, so the reset sequence is never seen.
        // After 1 s of continuous throttling, read the FIFO anyway (the bytes
        // pass the reset matcher in `rx_hw_byte`) and drop them: a full FIFO
        // would overrun and lose them regardless. Only when a matcher is set.
        {
            use core::sync::atomic::{AtomicU32, Ordering::Relaxed};
            static THROTTLED_TICKS: AtomicU32 = AtomicU32::new(0);
            if !throttled { THROTTLED_TICKS.store(0, Relaxed); }
            else if THROTTLED_TICKS.fetch_add(1, Relaxed) >= 100
                && super::uart::RX_BYTE_HOOK.load(Relaxed) != 0
            {
                let mut n = 0;
                while n < 64 && unsafe { super::uart::getc() }.is_some() { n += 1; }
                super::uart::UART_RX_DISCARDED.fetch_add(n, Relaxed);
            }
        }

        // One poll wake for everything this tick drained — virtio input above
        // and the UART bytes just now. Must come after BOTH, which is why it is
        // here and not at the end of `poll_events`. No-op unless the burst mode
        // is compiled in (see `evdev_server::WAKE_MODE`).
        evdev_server::flush_pending_wake();
    }

    // For a late tick: was the timer armed all the while, and did this CPU execute meanwhile (`LateTick`)?
    sched::wedge::tick_timer(cpu, now.saturating_sub(cval) / (freq() / 1000).max(1), super::uart::tick_cycles_ms(cpu), take_open_ms(cpu));
    sched::timer_tick_irq(passed);
}
