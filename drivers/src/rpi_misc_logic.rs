//! Pure (hardware-free) half of the Raspberry Pi 5 SoC housekeeping drivers in
//! `rpi_misc.rs`: the iproc-rng200 hardware RNG, the BCM2712 PM watchdog and
//! reset/halt sequences, the AVS temperature conversion, the firmware property
//! tags for the RTC / temperature / ARM clock, and the cpufreq governor.
//! No MMIO and no `alloc` here: the host tests (drivers/rpi-misc-tests)
//! include this file verbatim and drive it against mocks.

// ── Register access seam ─────────────────────────────────────────────────────

/// 32-bit register window (one device block). Offsets are bytes.
pub trait Regs32 {
    fn r(&mut self, off: usize) -> u32;
    fn w(&mut self, off: usize, v: u32);
}

// ── iproc-rng200 (`brcm,bcm2711-rng200`, Linux drivers/char/hw_random/iproc-rng200.c) ──

pub mod rng200 {
    use super::Regs32;

    pub const CTRL: usize = 0x00;
    pub const SOFT_RESET: usize = 0x04;
    pub const RBG_SOFT_RESET: usize = 0x08;
    pub const INT_STATUS: usize = 0x18;
    pub const FIFO_DATA: usize = 0x20;
    pub const FIFO_COUNT: usize = 0x24;

    pub const CTRL_RBGEN_MASK: u32 = 0x1FFF;
    pub const CTRL_RBGEN_ENABLE: u32 = 0x1;
    pub const INT_MASTER_FAIL_LOCKUP: u32 = 0x8000_0000;
    pub const INT_NIST_FAIL: u32 = 0x20;
    pub const FIFO_COUNT_MASK: u32 = 0xFF;

    pub fn enable_set(r: &mut dyn Regs32, on: bool) {
        let mut v = r.r(CTRL) & !CTRL_RBGEN_MASK;
        if on { v |= CTRL_RBGEN_ENABLE; }
        r.w(CTRL, v);
    }

    /// `iproc_rng200_restart`: disable, clear the lockup, pulse both soft
    /// resets, re-enable.
    pub fn restart(r: &mut dyn Regs32) {
        enable_set(r, false);
        let s = r.r(INT_STATUS);
        r.w(INT_STATUS, s | INT_MASTER_FAIL_LOCKUP);
        for off in [SOFT_RESET, RBG_SOFT_RESET] {
            let v = r.r(off);
            r.w(off, v | 1);
            r.w(off, v & !1);
        }
        enable_set(r, true);
    }

    /// True when the generator reports a fatal condition and needs `restart`.
    pub fn failed(r: &mut dyn Regs32) -> bool {
        r.r(INT_STATUS) & (INT_MASTER_FAIL_LOCKUP | INT_NIST_FAIL) != 0
    }

    /// Words currently waiting in the output FIFO.
    pub fn fifo_count(r: &mut dyn Regs32) -> u32 { r.r(FIFO_COUNT) & FIFO_COUNT_MASK }

    /// Fill a prefix of `out` from the FIFO without waiting. Returns the number
    /// of bytes written (whole or partial words; 0 = FIFO empty or the
    /// generator failed, in which case it is restarted for next time).
    pub fn read(r: &mut dyn Regs32, out: &mut [u8]) -> usize {
        if failed(r) {
            restart(r);
            return 0;
        }
        let mut done = 0;
        while done < out.len() {
            if fifo_count(r) == 0 { break; }
            let w = r.r(FIFO_DATA).to_le_bytes();
            let n = (out.len() - done).min(4);
            out[done..done + n].copy_from_slice(&w[..n]);
            done += n;
        }
        done
    }
}

// ── BCM2712 PM block (`brcm,bcm2712-pm`, Linux bcm2835_wdt.c) ────────────────

pub mod pm {
    use super::Regs32;

    pub const RSTC: usize = 0x1c;
    pub const RSTS: usize = 0x20;
    pub const WDOG: usize = 0x24;

    pub const PASSWORD: u32 = 0x5a00_0000;
    pub const WDOG_TIME_SET: u32 = 0x000f_ffff;
    pub const RSTC_WRCFG_CLR: u32 = 0xffff_ffcf;
    pub const RSTC_WRCFG_FULL_RESET: u32 = 0x0000_0020;
    pub const RSTC_RESET: u32 = 0x0000_0102;
    /// Boot partition 63: the firmware's "halt, wait for the power button".
    pub const RSTS_RASPBERRYPI_HALT: u32 = 0x555;
    /// The watchdog counts 1/65536 s ticks; 20 bits ⇒ just under 16 s.
    pub const MAX_SECS: u32 = WDOG_TIME_SET >> 16;

    pub fn secs_to_ticks(secs: u32) -> u32 { (secs.min(MAX_SECS).max(1) << 16) & WDOG_TIME_SET }

    /// Arm (or re-arm = kick) the watchdog to fire a full reset in `ticks`.
    pub fn arm(r: &mut dyn Regs32, ticks: u32) {
        r.w(WDOG, PASSWORD | (ticks & WDOG_TIME_SET));
        let c = r.r(RSTC);
        r.w(RSTC, PASSWORD | (c & RSTC_WRCFG_CLR) | RSTC_WRCFG_FULL_RESET);
    }

    pub fn disarm(r: &mut dyn Regs32) { r.w(RSTC, PASSWORD | RSTC_RESET); }

    pub fn is_running(r: &mut dyn Regs32) -> bool { r.r(RSTC) & RSTC_WRCFG_FULL_RESET != 0 }

    /// `__bcm2835_restart`: full reset ~150 µs from now.
    pub fn restart(r: &mut dyn Regs32) { arm(r, 10); }

    /// The boot-partition field of PM_RSTS: partition bits 0..5 live in RSTS
    /// bits 0, 2, 4, 6, 8, 10 (`__bcm2835_restart`, raspberrypi/linux
    /// drivers/watchdog/bcm2835_wdt.c). 0 = the firmware's default partition.
    pub const RSTS_PARTITION_CLR: u32 = 0xffff_faaa;

    pub fn partition_bits(p: u8) -> u32 {
        (0..6).fold(0u32, |a, i| a | (((p as u32) >> i) & 1) << (2 * i))
    }

    pub fn partition_of(rsts: u32) -> u8 {
        (0..6).fold(0u8, |a, i| a | ((((rsts >> (2 * i)) & 1) as u8) << i))
    }

    /// Reset-reason flags in PM_RSTS (bcm2835 PM_RSTS_HAD*): (power-on, watchdog,
    /// software). Bits 0x400/0x100/0x40 (software/watchdog "hard") share their
    /// position with partition bits 5/4/3, so a non-zero partition makes the
    /// watchdog/software flags only indicative; power-on (0x1000) is unambiguous.
    pub fn reset_flags(rsts: u32) -> (bool, bool, bool) {
        (rsts & 0x1000 != 0, rsts & (0x40 | 0x20 | 0x10) != 0, rsts & (0x400 | 0x200 | 0x100) != 0)
    }

    /// Request boot partition `p` for the next reset (read-modify-write, all
    /// other RSTS bits kept, as Linux does).
    pub fn set_partition(r: &mut dyn Regs32, p: u8) {
        let v = r.r(RSTS) & RSTS_PARTITION_CLR & 0x00ff_ffff;
        r.w(RSTS, PASSWORD | v | partition_bits(p));
    }

    /// `bcm2835_power_off`: boot partition 63 (firmware halt) then reset.
    pub fn power_off(r: &mut dyn Regs32) {
        let v = r.r(RSTS);
        r.w(RSTS, PASSWORD | v | RSTS_RASPBERRYPI_HALT);
        restart(r);
    }
}

// ── AVS temperature monitor (`brcm,bcm2711-thermal`) ─────────────────────────

pub mod avs {
    /// `AVS_RO_TEMP_STATUS` inside the avs-monitor syscon.
    pub const TEMP_STATUS: usize = 0x200;
    pub const VALID_MASK: u32 = (1 << 16) | (1 << 10);
    pub const DATA_MASK: u32 = 0x3ff;
    /// The D0 dts `cpu-thermal` coefficients: <0xfffffdda 0x6ddd0>.
    pub const SLOPE: i32 = -550;
    pub const OFFSET: i32 = 450_000;

    /// Raw status word → millidegrees Celsius (None: not valid yet).
    pub fn millicelsius(raw: u32) -> Option<i32> {
        if raw & VALID_MASK == 0 { return None; }
        Some(SLOPE * (raw & DATA_MASK) as i32 + OFFSET)
    }
}

// ── Firmware property tags ───────────────────────────────────────────────────

pub mod fw {
    pub const GET_CLOCK_RATE: u32 = 0x0003_0002;
    pub const GET_MAX_CLOCK_RATE: u32 = 0x0003_0004;
    pub const GET_MIN_CLOCK_RATE: u32 = 0x0003_0007;
    pub const SET_CLOCK_RATE: u32 = 0x0003_8002;
    pub const GET_THROTTLED: u32 = 0x0003_0046;
    /// The rate the firmware measures, not the one asked for.
    pub const GET_CLOCK_MEASURED: u32 = 0x0003_0047;
    pub const GET_TEMPERATURE: u32 = 0x0003_0006;
    pub const GET_RTC_REG: u32 = 0x0003_0087;
    pub const SET_RTC_REG: u32 = 0x0003_8087;

    pub const CLK_ARM: u32 = 3;
    pub const CLK_V3D: u32 = 5;
    pub const RTC_TIME: u32 = 0;

    pub const RESP_OK: u32 = 0x8000_0000;
    /// Value words reserved per tag (requests and replies here need ≤ 3).
    pub const VAL_WORDS: usize = 3;
    pub const MSG_WORDS: usize = 5 + VAL_WORDS + 1;

    /// One-tag property message: size, request code, tag, value buffer size,
    /// request/response code, `VAL_WORDS` value words, end tag.
    pub fn build(tag: u32, vals: &[u32], msg: &mut [u32; MSG_WORDS]) {
        *msg = [0; MSG_WORDS];
        msg[0] = (MSG_WORDS * 4) as u32;
        msg[2] = tag;
        msg[3] = (VAL_WORDS * 4) as u32;
        let n = vals.len().min(VAL_WORDS);
        msg[5..5 + n].copy_from_slice(&vals[..n]);
    }

    /// The tag's value words from a reply, if the firmware handled the tag.
    pub fn parse(reply: &[u32]) -> Option<[u32; VAL_WORDS]> {
        if reply.len() < 5 + VAL_WORDS || reply[1] != RESP_OK || reply[4] & RESP_OK == 0 {
            return None;
        }
        let mut out = [0u32; VAL_WORDS];
        out.copy_from_slice(&reply[5..5 + VAL_WORDS]);
        Some(out)
    }

    /// 2020-01-01T00:00:00Z. A firmware RTC below this was never set.
    pub const RTC_SANE_MIN: u32 = 1_577_836_800;
    pub fn rtc_plausible(secs: u32) -> bool { secs >= RTC_SANE_MIN }
}

// ── Undervoltage / throttling monitor (firmware GET_THROTTLED) ───────────────

/// Pure state machine behind the `[power]` log lines and `/proc/thermal`'s
/// `power:` line. Firmware tag 0x00030046 (Linux raspberrypi-hwmon): bits 0..3
/// are the live state (under-voltage, ARM frequency capped, throttled, soft
/// temperature limit), bits 16..19 the same conditions "has occurred" (sticky
/// since the firmware booted). The request carries one 32-bit value that Linux
/// uses as a mask of sticky bits to clear; we send 0 and never clear.
pub mod uvolt {
    use super::Buf;

    pub const GET_THROTTLED: u32 = 0x0003_0046;
    /// Request value words: 0 = clear no sticky bits.
    pub const REQUEST: [u32; 1] = [0];

    pub const UNDER_NOW: u32 = 1 << 0;
    pub const FREQ_CAP_NOW: u32 = 1 << 1;
    pub const THROTTLED_NOW: u32 = 1 << 2;
    pub const SOFT_TEMP_NOW: u32 = 1 << 3;
    pub const LIVE_MASK: u32 = 0xf;
    pub const STICKY_SHIFT: u32 = 16;
    pub const UNDER_OCCURRED: u32 = UNDER_NOW << STICKY_SHIFT;

    /// Poll period in milliseconds.
    pub const POLL_MS: u64 = 2_000;
    /// Consecutive mailbox failures before the monitor switches itself off.
    pub const MAX_FAILS: u32 = 3;
    /// Minimum spacing of log lines.
    pub const LOG_MIN_NS: u64 = 10_000_000_000;

    pub fn live(v: u32) -> u32 { v & LIVE_MASK }
    pub fn sticky(v: u32) -> u32 { (v >> STICKY_SHIFT) & LIVE_MASK }
    pub fn undervolt_now(v: u32) -> bool { v & UNDER_NOW != 0 }
    pub fn undervolt_occurred(v: u32) -> bool { v & UNDER_OCCURRED != 0 }
    pub fn freq_capped(v: u32) -> bool { v & FREQ_CAP_NOW != 0 }
    pub fn throttled(v: u32) -> bool { v & THROTTLED_NOW != 0 }
    pub fn soft_temp(v: u32) -> bool { v & SOFT_TEMP_NOW != 0 }

    /// `power.uvolt=off` (or `0`).
    pub fn knob_off(v: Option<&str>) -> bool { matches!(v, Some("off") | Some("0")) }

    #[derive(Clone, Copy, PartialEq, Eq, Debug)]
    pub enum Msg { BootOk, BootOccurred, Under, Normal, Changed, Disabled }

    pub fn render(m: Msg, v: u32, b: &mut Buf) {
        match m {
            Msg::BootOk => { b.s("[power] voltage ok"); }
            Msg::BootOccurred => { b.s("[power] voltage normal, undervoltage occurred since firmware boot"); }
            Msg::Under => { b.s("[power] undervoltage detected"); }
            Msg::Normal => { b.s("[power] voltage normal"); }
            Msg::Changed => { b.s("[power] throttle state changed"); }
            Msg::Disabled => { b.s("[power] undervoltage monitor disabled: firmware mailbox failed"); return; }
        }
        b.s(" (throttled=").x(v as u64).s(")");
    }

    pub struct Monitor {
        disabled: bool,
        fails: u32,
        last: Option<u32>,
        logged_live: Option<u32>,
        last_log_ns: Option<u64>,
        events: u32,
        last_event_ns: Option<u64>,
    }

    impl Monitor {
        pub const fn new(off: bool) -> Self {
            Monitor { disabled: off, fails: 0, last: None, logged_live: None, last_log_ns: None, events: 0, last_event_ns: None }
        }
        pub fn disabled(&self) -> bool { self.disabled }
        pub fn events(&self) -> u32 { self.events }
        pub fn last_event_ns(&self) -> Option<u64> { self.last_event_ns }
        pub fn live(&self) -> Option<u32> { self.last.map(live) }
        pub fn sticky(&self) -> Option<u32> { self.last.map(sticky) }

        /// Feed one poll result (`None` = mailbox failure). Returns a line to log.
        pub fn feed(&mut self, r: Option<u32>, now_ns: u64) -> Option<(Msg, u32)> {
            if self.disabled { return None; }
            let Some(v) = r else {
                self.fails += 1;
                if self.fails >= MAX_FAILS {
                    self.disabled = true;
                    return Some((Msg::Disabled, 0));
                }
                return None;
            };
            self.fails = 0;
            let prev = self.last;
            self.last = Some(v);
            // Event: live under-voltage rising edge, or the sticky bit newly
            // set with no live edge (a dip between two polls). A sticky bit
            // already set at the first read predates this monitor: not counted.
            let rose = undervolt_now(v) && !prev.map_or(false, undervolt_now);
            let dipped = prev.map_or(false, |p| !undervolt_occurred(p)) && undervolt_occurred(v);
            if rose || dipped {
                self.events += 1;
                self.last_event_ns = Some(now_ns);
            }
            let lv = live(v);
            if self.logged_live == Some(lv) { return None; }
            if let Some(t) = self.last_log_ns {
                if now_ns.saturating_sub(t) < LOG_MIN_NS { return None; }
            }
            let first = self.logged_live.is_none();
            let was_under = self.logged_live.map_or(false, |l| l & UNDER_NOW != 0);
            self.logged_live = Some(lv);
            self.last_log_ns = Some(now_ns);
            let m = if lv & UNDER_NOW != 0 && !was_under { Msg::Under }
                else if first { if undervolt_occurred(v) { Msg::BootOccurred } else { Msg::BootOk } }
                else if was_under && lv & UNDER_NOW == 0 { Msg::Normal }
                else { Msg::Changed };
            Some((m, v))
        }

        /// `power:` line for `/proc/thermal`.
        pub fn report(&self, b: &mut Buf) {
            let Some(v) = self.last else {
                b.s(if self.disabled { "power: disabled\n" } else { "power: no data\n" });
                return;
            };
            b.s("power: throttled=").x(v as u64).s(" live=").x(live(v) as u64)
                .s(" sticky=").x(sticky(v) as u64)
                .s(" undervolt_events=").u(self.events as u64);
            if let Some(t) = self.last_event_ns { b.s(" last_event_s=").u(t / 1_000_000_000); }
            if self.disabled { b.s(" (monitor stopped)"); }
            b.s("\n");
        }
    }
}

// ── cpufreq governor (ondemand-style, two-level) ─────────────────────────────

/// Decides the ARM clock from periodic load samples. A sample is "busy" when
/// any CPU had runnable work besides the governor itself. Like ondemand:
/// jump straight to `max` on load, step down to `min` only after the whole
/// window has stayed mostly idle.
pub struct Governor {
    pub min_hz: u32,
    pub max_hz: u32,
    pub cur_hz: u32,
    /// Busy flags of the last `WINDOW` samples, newest in bit 0.
    hist: u32,
}

impl Governor {
    pub const WINDOW: u32 = 10;
    /// Step down when at most this many of the last `WINDOW` samples were busy.
    pub const DOWN_BUSY_MAX: u32 = 1;

    pub fn new(min_hz: u32, max_hz: u32, cur_hz: u32) -> Self {
        Governor { min_hz, max_hz: max_hz.max(min_hz), cur_hz, hist: 0 }
    }

    /// Feed one sample; returns the new target if the clock should change.
    pub fn sample(&mut self, busy: bool) -> Option<u32> {
        self.hist = ((self.hist << 1) | busy as u32) & ((1 << Self::WINDOW) - 1);
        let target = if busy {
            self.max_hz
        } else if self.hist.count_ones() <= Self::DOWN_BUSY_MAX {
            self.min_hz
        } else {
            self.cur_hz
        };
        if target != self.cur_hz && self.min_hz != 0 {
            self.cur_hz = target;
            Some(target)
        } else {
            None
        }
    }
}

/// `nr_running` includes the sampling thread itself on its own CPU.
pub fn busy_from_nr_running(nr: u32) -> bool { nr > 1 }

// ── Small formatting helper (no alloc) ───────────────────────────────────────

pub struct Buf<'a> { pub b: &'a mut [u8], pub n: usize }

impl<'a> Buf<'a> {
    pub fn new(b: &'a mut [u8]) -> Self { Buf { b, n: 0 } }
    pub fn s(&mut self, s: &str) -> &mut Self {
        for &c in s.as_bytes() { if self.n < self.b.len() { self.b[self.n] = c; self.n += 1; } }
        self
    }
    pub fn u(&mut self, mut v: u64) -> &mut Self {
        let mut t = [0u8; 20];
        let mut i = 0;
        loop { t[i] = b'0' + (v % 10) as u8; i += 1; v /= 10; if v == 0 { break; } }
        while i > 0 { i -= 1; let c = t[i]; if self.n < self.b.len() { self.b[self.n] = c; self.n += 1; } }
        self
    }
    pub fn i(&mut self, v: i64) -> &mut Self {
        if v < 0 { self.s("-"); }
        self.u(v.unsigned_abs())
    }
    /// "0x" + lowercase hex, no leading zeros.
    pub fn x(&mut self, v: u64) -> &mut Self {
        self.s("0x");
        let mut started = false;
        for k in (0..16).rev() {
            let d = ((v >> (k * 4)) & 0xf) as u8;
            if d == 0 && !started && k != 0 { continue; }
            started = true;
            let c = if d < 10 { b'0' + d } else { b'a' + d - 10 };
            if self.n < self.b.len() { self.b[self.n] = c; self.n += 1; }
        }
        self
    }
    /// Millidegrees as "52.3".
    pub fn mc(&mut self, m: i32) -> &mut Self {
        if m < 0 { self.s("-"); }
        let a = m.unsigned_abs();
        self.u((a / 1000) as u64).s(".").u(((a % 1000) / 100) as u64)
    }
}

// ── Wedge-recovery watchdog policy (lane piwdt) ──────────────────────────────

/// When to stop feeding the PM watchdog, and the serial "reset now" sequence.
/// The Pi 5 sits on a USB-C port that cannot be power-switched, so a wedged
/// kernel must take the board down itself; the firmware then boots the
/// card's kernel.img again.
pub mod wdt {
    /// Hardware timeout re-armed on every feed (the PM WDOG maximum).
    pub const HW_SECS: u32 = 15;
    /// A CPU without a timer tick this long stops the feeding; the hardware
    /// fires `HW_SECS` later, so the board resets ~60 s into the stall.
    pub const STUCK_SECS: u32 = 45;
    /// Serial sequence: this many Ctrl-] (0x1d) in a row ...
    pub const MAGIC_BYTE: u8 = 0x1d;
    pub const MAGIC_COUNT: u32 = 5;
    /// ... within this window; also the BREAK -> 'b' window.
    pub const MAGIC_WINDOW_MS: u64 = 2000;

    /// What the feeder knows about a CPU.
    #[derive(Clone, Copy)]
    pub struct Cpu {
        pub cpu: usize,
        /// Seconds since it last took a timer tick.
        pub tick_age: u32,
        /// It is in the idle loop, or in an interrupt it took there.
        pub idle: bool,
        /// Seconds for which it took no interrupt at all although the watchdog kicked it.
        pub irq_age: u32,
    }

    /// The feed decision. `cpus` yields every online CPU other than the
    /// feeder. Returns the CPU stuck for the longest time of `stuck_secs` or
    /// more (feeding must stop), or None (feed). A busy CPU must take its
    /// timer ticks. The timer of an idle one may legitimately sleep, but it
    /// must answer the watchdog's kicks: if it does not, it hangs with
    /// interrupts masked, in an interrupt handler or in the idle loop.
    pub fn stuck_cpu(cpus: impl Iterator<Item = Cpu>, stuck_secs: u32) -> Option<(usize, u32)> {
        let mut worst: Option<(usize, u32)> = None;
        for Cpu { cpu, tick_age, idle, irq_age } in cpus {
            let age = if idle { irq_age } else { tick_age };
            if age < stuck_secs { continue; }
            if worst.map_or(true, |(_, a)| age > a) { worst = Some((cpu, age)); }
        }
        worst
    }

    /// Why the tick hook stopped feeding the hardware watchdog.
    #[derive(Clone, Copy, PartialEq, Eq, Debug)]
    pub enum Stop {
        /// A CPU took no timer tick for `STUCK_SECS`.
        Cpu(usize, u32),
        /// Userspace opened /dev/watchdog and missed its timeout.
        User,
        /// An unconfirmed trial boot ran past its backstop.
        Trial,
    }

    /// The whole feed decision: feed unless a CPU is stuck, userspace owns
    /// the watchdog and let it expire, or a trial boot was never confirmed.
    pub fn stop_reason(stuck: Option<(usize, u32)>, user_ok: bool, trial_ok: bool) -> Option<Stop> {
        if let Some((c, s)) = stuck { return Some(Stop::Cpu(c, s)); }
        if !user_ok { return Some(Stop::User); }
        if !trial_ok { return Some(Stop::Trial); }
        None
    }

    /// Serial magic matcher: `MAGIC_COUNT` consecutive Ctrl-] within
    /// `MAGIC_WINDOW_MS`, or a BREAK followed by 'b' within the window.
    /// Pure state machine; the caller supplies a monotonic millisecond clock.
    #[derive(Clone, Copy, Default)]
    pub struct Magic { count: u32, first_ms: u64, brk_ms: Option<u64> }

    impl Magic {
        pub const fn new() -> Self { Magic { count: 0, first_ms: 0, brk_ms: None } }
        /// One received byte (`brk`: the PL011 flagged it as a BREAK).
        /// True = reset now.
        pub fn feed(&mut self, b: u8, brk: bool, now_ms: u64) -> bool {
            if brk { self.brk_ms = Some(now_ms); self.count = 0; return false; }
            if let Some(t) = self.brk_ms.take() {
                if b == b'b' && now_ms.wrapping_sub(t) <= MAGIC_WINDOW_MS { return true; }
            }
            if b != MAGIC_BYTE { self.count = 0; return false; }
            if self.count == 0 || now_ms.wrapping_sub(self.first_ms) > MAGIC_WINDOW_MS {
                self.count = 0;
                self.first_ms = now_ms;
            }
            self.count += 1;
            if self.count >= MAGIC_COUNT { self.count = 0; return true; }
            false
        }
    }

    /// True if the DTB carries a BCM2835-style PM / watchdog node.
    pub fn dtb_has_pm(dtb: &[u8]) -> bool {
        let has = |pat: &[u8]| dtb.windows(pat.len()).any(|w| w == pat);
        has(b"brcm,bcm2712-pm\0") || has(b"brcm,bcm2835-pm\0") || has(b"brcm,bcm2835-pm-wdt\0")
    }

    /// Do PM_RSTC / PM_RSTS / PM_WDOG read like a live BCM2835-style PM block?
    /// Used when the DTB has no PM node (the FDT a kexec builds is a minimal
    /// `linux,dummy-virt` tree) but the SoC id says BCM2712. The password
    /// byte reads back as 0 and PM_WDOG holds only its 20-bit counter, so a
    /// floating / absent / error bus (all-ones, or junk in the high bits) fails.
    pub fn pm_regs_plausible(rstc: u32, rsts: u32, wdog: u32) -> bool {
        let hi = 0xff00_0000;
        rstc & hi == 0 && rsts & hi == 0 && wdog & !super::pm::WDOG_TIME_SET == 0
    }
}

// ── What the firmware says about this boot (`/chosen/bootloader`) ────────────
pub mod fwboot {
    /// 32-bit properties the bootloader adds to the DTB; `None` = not there.
    #[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
    pub struct Boot {
        /// The partition it booted from, after autoboot.txt.
        pub partition: Option<u32>,
        /// PM_RSTS as it found the register, before any kernel changed it.
        pub pm_rsts: Option<u32>,
        /// 1 = the one-shot tryboot flag was set.
        pub tryboot: Option<u32>,
    }

    /// `None`: no such node. The FDT made for a kexec has none, so a hit always
    /// is about a start through the firmware.
    pub fn parse(dtb: &[u8]) -> Option<Boot> {
        let be = |o: usize| Some(u32::from_be_bytes(dtb.get(o..o.checked_add(4)?)?.try_into().ok()?));
        let name = |o: usize| { let s = dtb.get(o..)?; Some(&s[..s.iter().position(|&c| c == 0)?]) };
        if be(0)? != 0xd00d_feed { return None; }
        let (mut o, strs) = (be(8)? as usize, be(12)? as usize);
        // Root = depth 1. `chosen`, `hit`: inside /chosen, directly in its bootloader node.
        let (mut depth, mut chosen, mut hit) = (0u32, false, false);
        let mut b = Boot::default();
        loop {
            let tok = be(o)?;
            o += 4;
            match tok {
                // The properties of a node come before its child nodes.
                1 if hit => return Some(b),
                1 => {
                    let n = name(o)?;
                    o = (o + n.len() + 1 + 3) & !3;
                    depth += 1;
                    if depth == 2 { chosen = n == b"chosen"; }
                    hit = depth == 3 && chosen && n == b"bootloader";
                }
                2 => {
                    if hit { return Some(b); }
                    depth = depth.checked_sub(1)?;
                }
                3 => {
                    let (len, noff) = (be(o)? as usize, be(o + 4)? as usize);
                    if hit && len == 4 {
                        let v = be(o + 8);
                        match name(strs.checked_add(noff)?)? {
                            b"partition" => b.partition = v,
                            b"pm_rsts" => b.pm_rsts = v,
                            b"tryboot" => b.tryboot = v,
                            _ => {}
                        }
                    }
                    o = (o + 8).checked_add(len)?.checked_add(3)? & !3;
                }
                4 => {}
                _ => return None,
            }
        }
    }
}

// ── reboot(RESTART2, arg) on the Pi: "[N] [tryboot]" ─────────────────────────
pub mod restart2 {
    /// Parse the RESTART2 argument the way raspberrypi/linux does: a leading
    /// decimal number is the one-shot boot partition (`bcm2835_restart` /
    /// `psci_sys_reset`: `sscanf("%lu")`, values >= 63 ignored, 0 = firmware
    /// default), the `tryboot` token sets the firmware's one-shot tryboot flag
    /// (`rpi_firmware_notify_reboot`). LeandrOS's tryboot.txt lives on MBR
    /// partition 1, so a tryboot without an explicit partition ("tryboot",
    /// "0 tryboot") targets partition 1: on a dual-boot card whose
    /// autoboot.txt defaults to another partition the trial still boots
    /// LeandrOS, and on a single-boot card p1 is the default anyway.
    /// Returns (partition, tryboot).
    pub fn parse(arg: &str) -> (u8, bool) {
        let t = arg.trim_start();
        let digits = t.bytes().take_while(|b| b.is_ascii_digit()).count();
        let mut part = 0u8;
        if digits > 0 {
            if let Ok(v) = t[..digits].parse::<u64>() {
                if v < 63 { part = v as u8; }
            }
        }
        let tryboot = arg.split_ascii_whitespace().any(|w| w == "tryboot");
        if tryboot && part == 0 { part = 1; }
        (part, tryboot)
    }
}

// ── SD card MBR: which 0x83 partition is the F2FS root ───────────────────────
pub mod sdmbr {
    pub const F2FS_MAGIC: u32 = 0xF2F5_2010;
    /// Byte offset of the first F2FS superblock inside the partition.
    pub const F2FS_SB_OFFSET: u64 = 1024;

    /// Start LBA (512-byte sectors) of the F2FS root among the MBR's type
    /// 0x83 partitions: the first whose superblock magic (read through
    /// `magic_at(lba)`) is F2FS. A dual-boot card also carries an ext4 0x83
    /// partition (Raspberry Pi OS root, p4), so the type alone is not enough.
    /// No 0x83 with the magic (another OS's card, unreadable, unformatted):
    /// `None`, so the caller never treats a foreign ext4 as ours. `None` as
    /// well without a 55AA signature or any 0x83 entry.
    pub fn pick_f2fs(mbr: &[u8], mut magic_at: impl FnMut(u64) -> Option<u32>) -> Option<u64> {
        if mbr.len() < 512 || mbr[510] != 0x55 || mbr[511] != 0xAA { return None; }
        for i in 0..4usize {
            let e = &mbr[446 + i * 16..446 + i * 16 + 16];
            if e[4] != 0x83 { continue; }
            let lba = u32::from_le_bytes([e[8], e[9], e[10], e[11]]) as u64;
            if lba == 0 || lba % 8 != 0 { continue; } // 4 KiB blocks: the offset must be block aligned
            if magic_at(lba) == Some(F2FS_MAGIC) { return Some(lba); }
        }
        None
    }

    /// Superblock volume label: UTF-16LE at byte 124 of the superblock.
    pub const SB_LABEL_OFFSET: usize = 124;

    /// An ASCII copy of the superblock label (non-ASCII units become '?').
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub struct Label { pub b: [u8; 64], pub n: usize }
    impl Label {
        pub fn as_str(&self) -> &str { core::str::from_utf8(&self.b[..self.n]).unwrap_or("") }
    }

    /// The label of the superblock slice `sb` (the 1024.. bytes of the partition).
    pub fn sb_label(sb: &[u8]) -> Label {
        let mut l = Label { b: [0; 64], n: 0 };
        for i in 0..64usize {
            let at = SB_LABEL_OFFSET + 2 * i;
            if at + 2 > sb.len() { break; }
            let u = u16::from_le_bytes([sb[at], sb[at + 1]]);
            if u == 0 { break; }
            l.b[l.n] = if u < 128 && u >= 0x20 { u as u8 } else { b'?' };
            l.n += 1;
        }
        l
    }

    /// One tri-state probe of a candidate partition's superblock.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum Probe {
        /// The read failed (not "no": the caller retries and then falls back).
        Err,
        NotF2fs,
        F2fs { labelled: bool },
    }

    /// Classify a superblock slice that was read successfully.
    pub fn probe_sb(sb: &[u8]) -> Probe {
        if sb.len() < 4 || u32::from_le_bytes([sb[0], sb[1], sb[2], sb[3]]) != F2FS_MAGIC { return Probe::NotF2fs; }
        Probe::F2fs { labelled: sb_label(sb).as_str() == super::sdgrant::LEANDROS_LABEL }
    }

    /// MBR disk signature (bytes 440..444), Linux's PARTUUID prefix.
    pub fn disk_id(mbr: &[u8]) -> u32 {
        if mbr.len() < 444 { return 0; }
        u32::from_le_bytes([mbr[440], mbr[441], mbr[442], mbr[443]])
    }

    /// The picked root partition.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub struct Pick { pub lba: u64, pub pno: u8, pub labelled: bool }

    /// Pick the F2FS root among the MBR's block-aligned 0x83 partitions,
    /// preferring one labelled `leandros-root` over the first F2FS. `Err(())`
    /// when any probe read failed (never "not found" on a transient error).
    pub fn pick_root(mbr: &[u8], mut probe_at: impl FnMut(u64) -> Probe) -> Result<Option<Pick>, ()> {
        if mbr.len() < 512 || mbr[510] != 0x55 || mbr[511] != 0xAA { return Ok(None); }
        let mut best: Option<Pick> = None;
        for i in 0..4usize {
            let e = &mbr[446 + i * 16..446 + i * 16 + 16];
            if e[4] != 0x83 { continue; }
            let lba = u32::from_le_bytes([e[8], e[9], e[10], e[11]]) as u64;
            if lba == 0 || lba % 8 != 0 { continue; }
            match probe_at(lba) {
                Probe::Err => return Err(()),
                Probe::NotF2fs => {}
                Probe::F2fs { labelled } => {
                    if best.map_or(true, |b| labelled && !b.labelled) {
                        best = Some(Pick { lba, pno: (i + 1) as u8, labelled });
                    }
                }
            }
        }
        Ok(best)
    }

    /// Whether the sector window `[first, end)` is free: a valid MBR and no
    /// partition entry (any type) overlapping it.
    pub fn window_free(mbr: &[u8], first: u64, end: u64) -> bool {
        if mbr.len() < 512 || mbr[510] != 0x55 || mbr[511] != 0xAA { return false; }
        for i in 0..4usize {
            let e = &mbr[446 + i * 16..446 + i * 16 + 16];
            let ty = e[4];
            let lba = u32::from_le_bytes([e[8], e[9], e[10], e[11]]) as u64;
            let n = u32::from_le_bytes([e[12], e[13], e[14], e[15]]) as u64;
            if ty == 0 && lba == 0 && n == 0 { continue; }
            if lba < end && first < lba.saturating_add(n.max(1)) { return false; }
        }
        true
    }

    /// The bytes of the card the mounted root F2FS owns: raw writes that
    /// overlap them are EBUSY on every SD node (whole card, partitions).
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub struct RootGuard {
        /// Start of the root partition, absolute 512-byte sector.
        pub start_lba: u64,
        /// Protected length in bytes from `start_lba`.
        pub bytes: u64,
        /// True when `bytes` is the superblock size (block_count <<
        /// log_blocksize); false when it is the MBR entry length (or, with a
        /// zero entry length, "rest of the card": `u64::MAX / 2`).
        pub from_sb: bool,
    }

    impl RootGuard {
        /// Absolute sector just past the protected bytes.
        pub fn end_lba(&self) -> u64 { self.start_lba.saturating_add(self.bytes.div_ceil(512)) }
        /// Whether a write of `len` bytes at absolute card byte `at` overlaps.
        pub fn overlaps(&self, at: u64, len: u64) -> bool {
            let s = self.start_lba * 512;
            len > 0 && at < s.saturating_add(self.bytes) && s < at.saturating_add(len)
        }
    }

    /// How far from the start of the root partition a discard may go: the file system's size, only when it was read from the superblock and is
    /// not more than the partition has. 0: nowhere.
    pub fn discard_bytes(mbr: &[u8], g: &RootGuard) -> u64 {
        if g.from_sb && g.bytes <= entry_bytes(mbr, g.start_lba) { g.bytes } else { 0 }
    }

    /// Size of the root device: its partition, as on Linux; without a length in the table the file system's, if its superblock told it. 0: unknown.
    pub fn root_bytes(mbr: &[u8], g: &RootGuard) -> u64 {
        match entry_bytes(mbr, g.start_lba) { 0 if g.from_sb => g.bytes, n => n }
    }

    /// Bytes of the Linux partition that starts at `start`, from its MBR entry (0: not told).
    fn entry_bytes(mbr: &[u8], start: u64) -> u64 {
        (0..4usize).map(|i| &mbr[446 + i * 16..462 + i * 16])
            .find(|e| e[4] == 0x83 && u32::from_le_bytes([e[8], e[9], e[10], e[11]]) as u64 == start)
            .map_or(0, |e| u32::from_le_bytes([e[12], e[13], e[14], e[15]]) as u64 * 512)
    }

    /// F2FS size in bytes from a superblock slice (the 1024..1024+x bytes of
    /// the partition): `None` without the magic or with a bogus block size.
    pub fn f2fs_bytes(sb: &[u8]) -> Option<u64> {
        if sb.len() < 44 || u32::from_le_bytes(sb[0..4].try_into().ok()?) != F2FS_MAGIC { return None; }
        let log_bs = u32::from_le_bytes(sb[16..20].try_into().ok()?);
        let blocks = u64::from_le_bytes(sb[36..44].try_into().ok()?);
        if (9..=16).contains(&log_bs) { Some(blocks << log_bs) } else { None }
    }

    /// Root partition and its guard extent. `read_blk(abs_blk, buf)` reads
    /// the 4096-byte block `abs_blk` of the WHOLE card (absolute: block 0 is
    /// the MBR); it must never be a reader that already adds the root
    /// partition offset (the 2026-11-20 bug: the superblock was looked up at
    /// twice the partition offset, the size stayed unknown and the guard
    /// covered everything from p2 to the end of the card).
    pub fn root_guard(mbr: &[u8], read_blk: impl FnMut(u64, &mut [u8; 4096]) -> bool) -> Option<RootGuard> {
        root_guard_t(mbr, read_blk).ok().flatten().map(|(g, _)| g)
    }

    /// `root_guard` with the picked partition and a tri-state result: `Err`
    /// when a candidate's superblock could not be read.
    pub fn root_guard_t(mbr: &[u8], mut read_blk: impl FnMut(u64, &mut [u8; 4096]) -> bool) -> Result<Option<(RootGuard, Pick)>, ()> {
        let mut buf = [0u8; 4096];
        let sb_at = |lba: u64| (lba * 512 + F2FS_SB_OFFSET) / 4096;
        let sb_off = |lba: u64| ((lba * 512 + F2FS_SB_OFFSET) % 4096) as usize;
        let pick = pick_root(mbr, |lba| {
            let o = sb_off(lba);
            if o + 4 > 4096 || !read_blk(sb_at(lba), &mut buf) { return Probe::Err; }
            probe_sb(&buf[o..])
        })?;
        let Some(pick) = pick else { return Ok(None) };
        let start = pick.lba;
        let o = sb_off(start);
        let fs = if o + 44 <= 4096 && read_blk(sb_at(start), &mut buf) { f2fs_bytes(&buf[o..]) } else { None };
        if let Some(bytes) = fs {
            return Ok(Some((RootGuard { start_lba: start, bytes, from_sb: true }, pick)));
        }
        // Unknown size: the partition's MBR entry, else the rest of the card.
        let len = entry_bytes(mbr, start);
        Ok(Some((RootGuard { start_lba: start, bytes: if len == 0 { u64::MAX / 2 } else { len }, from_sb: false }, pick)))
    }

    /// The volume label of the `/home` of an installed system.
    pub const HOME_LABEL: &str = "leandros-home";

    /// The home partition next to the root partition `root` on a card of `card_blocks` 4 KiB blocks: `(first, length)` in such
    /// blocks. It gets a device that can be written, so there is none unless everything fits: exactly one partition of type 0x83 with
    /// an f2fs volume labelled `leandros-home` that is no larger than the partition; aligned, within the card, and not over any
    /// other entry of the table. A failed read is None as well. `read_blk` reads a block of the whole card.
    pub fn home_part(mbr: &[u8], root: &Pick, card_blocks: u64, mut read_blk: impl FnMut(u64, &mut [u8; 4096]) -> bool) -> Option<(u64, u64)> {
        if mbr.len() < 512 || mbr[510] != 0x55 || mbr[511] != 0xAA { return None; }
        let entry = |i: usize| {
            let e = &mbr[446 + i * 16..462 + i * 16];
            (e[4], u32::from_le_bytes([e[8], e[9], e[10], e[11]]) as u64, u32::from_le_bytes([e[12], e[13], e[14], e[15]]) as u64)
        };
        let mut buf = [0u8; 4096];
        let mut found = None;
        for i in 0..4usize {
            let (ty, lba, len) = entry(i);
            if ty != 0x83 || i + 1 == root.pno as usize || lba == 0 || lba % 8 != 0 || len < 8 { continue; }
            if !read_blk(lba / 8, &mut buf) { return None; }
            let sb = &buf[F2FS_SB_OFFSET as usize..];
            let Some(bytes) = f2fs_bytes(sb) else { continue };
            if sb_label(sb).as_str() != HOME_LABEL { continue; }
            let alone = (0..4usize).filter(|&k| k != i).map(entry)
                .all(|(t, l, n)| t == 0 && l == 0 && n == 0 || l >= lba + len || l + n.max(1) <= lba);
            if found.is_some() || !alone || bytes > len / 8 * 4096 || lba / 8 + len / 8 > card_blocks { return None; }
            found = Some((lba / 8, len / 8));
        }
        found
    }
}

// ── SD write grant: LeandrOS writes only a card that is its own ──────────────
pub mod sdgrant {
    use super::Regs32;

    pub const R_OK: u8 = 0;
    pub const R_NO_F2FS: u8 = 1;
    pub const R_RW_OFF: u8 = 2;
    pub const R_OTHER_ROOT: u8 = 3;
    pub const R_NO_LABEL: u8 = 4;
    pub const R_BAD_CMDLINE: u8 = 5;
    pub const R_READ_ERROR: u8 = 6;
    pub const R_CARD_CHANGED: u8 = 7;

    /// The F2FS volume label LeandrOS's installer and image builders write.
    pub const LEANDROS_LABEL: &str = "leandros-root";
    /// Kernel command line capacity (boot::COMMAND_LINE_SIZE) minus the NUL:
    /// a line this long was cut.
    pub const CMDLINE_TRUNCATED_AT: usize = 2047;

    pub fn reason_str(r: u8) -> &'static str {
        match r {
            R_OK => "ok",
            R_NO_F2FS => "no-f2fs-magic",
            R_RW_OFF => "sdhci.rw=0",
            R_OTHER_ROOT => "root=-names-another-device",
            R_NO_LABEL => "label-is-not-leandros-root",
            R_BAD_CMDLINE => "cmdline-unreadable-or-without-root",
            R_READ_ERROR => "read-error",
            R_CARD_CHANGED => "card-removed-or-inserted",
            _ => "unknown",
        }
    }

    /// What the grant decision knows about the picked partition.
    #[derive(Clone, Copy, Debug)]
    pub struct Ctx<'a> {
        /// The F2FS magic was read (tri-state read, through the final offset).
        pub found: bool,
        /// The superblock volume label of the picked partition.
        pub label: &'a str,
        /// MBR disk signature (bytes 440..444, little endian).
        pub disk_id: u32,
        /// MBR partition number (1-4) of the picked partition; 0 = none (whole device).
        pub pno: u8,
        pub rw: bool,
        /// `None`: the command line was never delivered / unreadable.
        pub cmdline: Option<&'a str>,
        /// A real board (rpi5): its firmware always passes root=, so a line
        /// without one is not evidence the card is ours.
        pub require_root: bool,
    }

    /// Printable ASCII (and blanks), short of the truncation point.
    pub fn cmdline_valid(c: &str) -> bool {
        c.len() < CMDLINE_TRUNCATED_AT && c.bytes().all(|b| (0x20..0x7f).contains(&b) || b == b'\t' || b == b'\n')
    }

    fn hex(s: &str) -> Option<u32> {
        if s.is_empty() || s.len() > 8 || !s.bytes().all(|b| b.is_ascii_hexdigit()) { return None; }
        u32::from_str_radix(s, 16).ok()
    }

    /// `PARTUUID=` in Linux's MBR form `<disk id %08x>-<partition %02x>`.
    pub fn partuuid_matches(v: &str, disk_id: u32, pno: u8) -> bool {
        if pno == 0 { return false; }
        let Some((a, b)) = v.split_once('-') else { return false };
        a.len() == 8 && b.len() <= 2 && hex(a) == Some(disk_id) && hex(b) == Some(pno as u32)
    }

    /// Whether the kernel `root=` value (`/dev/vdb`, `/dev/mmcblk0pN` with N
    /// the picked partition, `LABEL=<this partition's label>`,
    /// `PARTUUID=<disk id>-<N>`) names this card. Another label / partition
    /// number / device: no.
    pub fn root_names_this_card(root: &str, c: &Ctx) -> bool {
        if let Some(l) = root.strip_prefix("LABEL=") { return !c.label.is_empty() && l == c.label; }
        if let Some(p) = root.strip_prefix("PARTUUID=") { return partuuid_matches(p, c.disk_id, c.pno); }
        if root == "/dev/vdb" { return true; }
        match root.strip_prefix("/dev/mmcblk0p") {
            Some(n) => n.len() <= 3 && !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit())
                && c.pno != 0 && n.parse::<u32>().ok() == Some(c.pno as u32),
            None => false,
        }
    }

    /// The write-grant decision, evaluated once at the end of SD init:
    /// `(granted, reason)`. Grant iff the F2FS magic was found AND `rw` AND a
    /// readable command line AND the volume label is `leandros-root` (or
    /// `sdhci.trust=<PARTUUID of the picked partition>`) AND (no `root=` on a
    /// board that need not have one | it names this card).
    pub fn evaluate(c: &Ctx) -> (bool, u8) {
        if !c.found { return (false, R_NO_F2FS); }
        if !c.rw { return (false, R_RW_OFF); }
        let cl = match c.cmdline {
            Some(s) if cmdline_valid(s) => s,
            // QEMU raspi4b boots with no command line at all; a real board never does.
            None if !c.require_root => "",
            _ => return (false, R_BAD_CMDLINE),
        };
        let trusted = cl.split_ascii_whitespace().filter_map(|t| t.strip_prefix("sdhci.trust=")).last()
            .map_or(false, |v| c.disk_id != 0 && partuuid_matches(v, c.disk_id, c.pno));
        if !trusted && c.label != LEANDROS_LABEL { return (false, R_NO_LABEL); }
        let root = cl.split_ascii_whitespace().filter_map(|t| t.strip_prefix("root=")).last();
        match root {
            Some(r) if r.is_empty() || !root_names_this_card(r, c) => (false, R_OTHER_ROOT),
            Some(_) => (true, R_OK),
            None if c.require_root => (false, R_BAD_CMDLINE),
            None => (true, R_OK),
        }
    }

    /// May root open a locked card for writing (states as in the driver: 2 = locked)? Never with `sdhci.rw=0`, never one that could not
    /// be read, and never after a change: the card in the slot is then not the one that was looked at.
    pub fn unlock_allowed(state: u8, reason: u8, rw: bool, changed: bool) -> bool {
        state == 2 && rw && !changed && !matches!(reason, R_RW_OFF | R_READ_ERROR | R_CARD_CHANGED)
    }

    /// Revoke the grant? Only on a CHANGE of the card-detect bit from the value
    /// recorded at grant time, or a latched insertion/removal interrupt: a
    /// stable 0 (unreliable pin) never revokes.
    pub fn card_revoked(at_grant: bool, now: bool, irq_latched: bool) -> bool { irq_latched || now != at_grant }

    /// Policy for the SD host's two gio_aon pins when the `sdhci` MODULE asks the kernel to change one
    /// (`kapi_pi5_pins` SD_*_SET). The built-in driver, on a card it has not (yet) granted, already does exactly:
    /// power cycle (SD_PWR_ON low, I/O 3.3 V, SD_PWR_ON high) and, only after ACMD41 (card powered), I/O 1.8 V.
    /// So every set the built-in performs is allowed; the one thing it never does, and the module must not, is
    /// select 1.8 V I/O on an unpowered card. `io_1v8`: the I/O select line (else SD_PWR_ON).
    pub fn pin_set_allowed(io_1v8: bool, on: bool, power_on: bool) -> bool {
        !(io_1v8 && on && !power_on)
    }

    /// Commands that change card contents or state: CMD24/25 (write), 27 (CSD
    /// program), 28/29 (write protect), 32/33/38 (erase), 42 (lock/unlock),
    /// 56 (general command, write direction), and ACMD23 (pre-erase count).
    /// Used for the issued-writes counter only; the gate is `locked_allows`.
    pub fn is_write_cmd(index: u8, app: bool) -> bool {
        if app { index == 23 } else { matches!(index, 24 | 25 | 27 | 28 | 29 | 32 | 33 | 38 | 42 | 56) }
    }

    /// The only commands a LOCKED card ever sees: identification, bus setup,
    /// status, reads, tuning and CMD55 (CMD 0,2,3,6,7,8,9,11,12,13,16,17,18,19,55;
    /// ACMD 6,13,41,51). Everything else is denied whatever `app` says.
    pub fn locked_allows(index: u8, app: bool) -> bool {
        if app { matches!(index, 6 | 13 | 41 | 51) }
        else { matches!(index, 0 | 2 | 3 | 6 | 7 | 8 | 9 | 11 | 12 | 13 | 16 | 17 | 18 | 19 | 55) }
    }

    /// May this command go out? A granted card: all. Locked: the allowlist.
    pub fn allows(granted: bool, index: u8, app: bool) -> bool { granted || locked_allows(index, app) }

    /// Whether a CMD55 response (R1) means the next command is an ACMD: the
    /// card did not flag ILLEGAL_COMMAND (bit 22).
    pub fn app_cmd_accepted(r1: u32) -> bool { r1 & (1 << 22) == 0 }

    /// SDHCI Argument 1 / Command register offsets (the 16-bit Command
    /// register is written through its 32-bit-aligned window in the mock).
    pub const REG_ARGUMENT1: usize = 0x08;
    pub const REG_COMMAND: usize = 0x0E;
    /// Transfer Mode (16 bits), its Auto CMD12 / Auto CMD23 bits, and "Data Present" of the Command register.
    pub const REG_TRANSFER_MODE: usize = 0x0C;
    pub const TM_AUTO: u32 = 1 << 2 | 1 << 3;
    pub const DATA_PRESENT: u16 = 1 << 5;

    /// The command-issue step of the driver in seam form: refuse (no register
    /// access at all) or program Argument 1 then the Command register.
    ///
    /// Transfer Mode keeps its value between commands. A command without data must not go out with the Auto CMD bits of the
    /// last transfer: the controller would send CMD23 first, which a card outside `tran` refuses, and then not send the
    /// command itself (the CMD12 that ends a broken write, the CMD13 of a flush). Linux clears them too (`sdhci_set_transfer_mode`).
    pub fn issue(regs: &mut impl Regs32, granted: bool, index: u8, app: bool, arg: u32, word: u16) -> bool {
        if !allows(granted, index, app) { return false; }
        if word & DATA_PRESENT == 0 {
            let mode = regs.r(REG_TRANSFER_MODE) & 0xFFFF;
            if mode & TM_AUTO != 0 { regs.w(REG_TRANSFER_MODE, mode & !TM_AUTO); }
        }
        regs.w(REG_ARGUMENT1, arg);
        regs.w(REG_COMMAND, word as u32);
        true
    }
}

/// Discard on an SD card (CMD32 first sector, CMD33 last sector, CMD38): what the card announces, and how long it may take.
/// Reference: SD Physical Layer 4.10.2 (SD Status), 4.14 (erase timeout), and Linux's drivers/mmc/core/sd.c.
pub mod sderase {
    /// Largest range of one command, in sectors (1 MiB): the controller is held until the card is done with it. A slow card gets less
    /// ([`Erase::max_sectors`]).
    pub const MAX_SECTORS: u32 = 2048;
    /// Longest wait for one command. Others give up on the controller after 20 s (`sched::iolock`): well below that.
    pub const LIMIT_MS: u32 = 10_000;
    /// R1 bits that say an erase was refused or not done as asked (Linux `mmc_do_erase`).
    pub const R1_ERRORS: u32 = 0xFDF9_2000;

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub struct Erase {
        /// Argument of CMD38: 1 = DISCARD (the card has it), 0 = ERASE.
        pub arg: u32,
        /// Allocation unit in sectors; 0: not told.
        au: u32,
        /// Milliseconds per allocation unit, and once per command; 0: not told.
        per_au_ms: u32,
        offset_ms: u32,
    }

    const AU_KIB: [u32; 16] = [0, 16, 32, 64, 128, 256, 512, 1024, 2048, 4096, 8192, 12288, 16384, 24576, 32768, 65536];

    /// From the CSD (`csd`: the four response words of CMD9, that is CSD[127:8]) and the SD Status (ACMD13, in the order of the wire). `None`:
    /// no discard. Only cards with CSD version 2 (SDHC, SDXC): they are addressed by sector and erase single sectors.
    pub fn parse(csd: &[u32; 4], ssr: &[u8; 64]) -> Option<Erase> {
        if csd[3] >> 22 & 3 != 1 { return None; }
        let classes = csd[2] >> 12 & 0xFFF; // CCC = CSD[95:84]
        if classes & 1 << 5 == 0 { return None; }
        // An answer of zeros or ones is no status at all: bits 511:510 are the bus width, 0 or 2, and 509:0 are never all the same.
        if ssr.iter().all(|&b| b == ssr[0]) { return None; }
        let au = AU_KIB[(ssr[10] >> 4) as usize] * 2;
        let size = u16::from_be_bytes([ssr[11], ssr[12]]) as u32;
        let timeout = (ssr[13] >> 2) as u32;
        let told = au != 0 && size != 0 && timeout != 0;
        let e = Erase {
            arg: (ssr[24] >> 1 & 1) as u32, // DISCARD_SUPPORT, bit 313
            au,
            per_au_ms: if told { (timeout * 1000).div_ceil(size) } else { 0 },
            offset_ms: if told { (ssr[13] & 3) as u32 * 1000 } else { 0 },
        };
        if e.max_sectors() == 0 { None } else { Some(e) }
    }

    /// Cards that say they have DISCARD and do not do it right: all SD cards of SanDisk (Linux drivers/mmc/core/quirks.h,
    /// `MMC_QUIRK_BROKEN_SD_DISCARD`: manufacturer 3, OEM id "SD"). `cid`: the 128-bit register, manufacturer in the top byte.
    pub fn discard_broken(cid: u128) -> bool { cid >> 104 == 0x03_5344 }

    impl Erase {
        /// The same card with ERASE instead of DISCARD, as Linux does it for [`discard_broken`]. None: it is too slow for that.
        pub fn without_discard(self) -> Option<Erase> {
            let e = Erase { arg: 0, ..self };
            if e.max_sectors() == 0 { None } else { Some(e) }
        }

        /// Sectors one command may name, wherever they are: the card must be done with them within [`LIMIT_MS`]. 0: it is too slow for any.
        pub fn max_sectors(&self) -> u32 {
            let mut n = MAX_SECTORS;
            // From the last sector of a unit on, a range touches the most units.
            while n >= 8 {
                if self.busy_ms(self.unit() - 1, n) <= LIMIT_MS { return n; }
                n /= 2;
            }
            0
        }

        /// How long the card may be busy with `n` sectors from `at`. Never less than a second, for up to `max_sectors` never more than
        /// [`LIMIT_MS`].
        pub fn timeout_ms(&self, at: u64, n: u32) -> u32 { self.busy_ms(at, n).clamp(1000, LIMIT_MS) }

        /// Sectors per allocation unit; the smallest there is (16 KiB) when the card does not tell.
        fn unit(&self) -> u64 { if self.au == 0 { 32 } else { self.au as u64 } }

        fn busy_ms(&self, at: u64, n: u32) -> u32 {
            if self.arg == 1 { return 1000; }
            let au = self.unit();
            let units = ((at + n.max(1) as u64 - 1) / au - at / au + 1) as u32;
            let per = if self.per_au_ms == 0 { 250 } else { self.per_au_ms };
            units.saturating_mul(per).saturating_add(self.offset_ms)
        }
    }
}

/// `sdhci.verify`: how two reads of the same sectors differ, and which one counts.
pub mod sdverify {
    /// Sectors that differ: the first, the last, how many, and by how many sectors the data is shifted (`got[i] == want[i + shift]` for all).
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub struct Diff { pub first: usize, pub last: usize, pub n: usize, pub shift: Option<isize> }

    /// None: the same. Both are whole sectors and equally long.
    pub fn diff(want: &[u8], got: &[u8]) -> Option<Diff> {
        let total = want.len().min(got.len()) / 512;
        let w = |i: usize| &want[i * 512..(i + 1) * 512];
        let g = |i: usize| &got[i * 512..(i + 1) * 512];
        let bad = || (0..total).filter(|&i| w(i) != g(i));
        let (first, last, n) = (bad().next()?, bad().last()?, bad().count());
        let shift = (0..total).filter(|&j| w(j) == g(first)).map(|j| j as isize - first as isize)
            .find(|&d| bad().all(|i| i.checked_add_signed(d).is_some_and(|j| j < total && w(j) == g(i))));
        Some(Diff { first, last, n, shift })
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum Verdict { FirstWrong, SecondWrong, Unclear }

    /// Two passes differ; which one does the third agree with?
    pub fn verdict(first_is_third: bool, second_is_third: bool) -> Verdict {
        match (first_is_third, second_is_third) {
            (false, true) => Verdict::FirstWrong,
            (true, false) => Verdict::SecondWrong,
            _ => Verdict::Unclear,
        }
    }

    /// Test aid: what the first wrong read on a Pi 5 looked like. The 8 sectors from `at` hold what belongs 4 sectors further on.
    pub fn shift_as_seen(b: &mut [u8], at: usize) {
        if b.len() >= (at + 12) * 512 { b.copy_within((at + 4) * 512..(at + 12) * 512, at * 512); }
    }
}

/// The end of an ADMA2 request.
pub mod sdadma {
    /// Error Interrupt Status bit 9: ADMA Error.
    pub const EI_ADMA: u16 = 1 << 9;

    /// Did a request that reported Transfer Complete and no error really end well?
    /// `err`: Error Interrupt Status, which is cleared before each command, so its ADMA bit belongs to this request.
    /// `adma`: the ADMA Error Status register. It explains an ADMA error interrupt and means little without one: it is not among
    /// the registers that a CMD or DAT reset is documented to clear, so after one ADMA error it can stay set while transfers work.
    /// `left` is its value after the last abort; only what is new in it counts.
    pub fn completed(err: u16, adma: u8, left: u8) -> bool {
        err & EI_ADMA == 0 && adma & 0b111 & !left == 0
    }
}

/// Waits of requests without DMA, and of the tuning.
pub mod sdpio {
    /// How long the buffer must have been ready before its status bit counts as lost.
    pub const LOST_NS: u64 = 10_000;

    /// The buffer level (Present State) next to the status bit that announces it. The bit comes first in all but broken cases, so
    /// the level counts only after `LOST_NS`: a bit that is merely late would else be taken for the one of the next block.
    pub struct Ready { since: Option<u64> }
    impl Ready {
        pub const fn new() -> Self { Ready { since: None } }
        /// One look with the status bit not set. True: the buffer has been ready for so long that the bit will not come.
        pub fn lost(&mut self, level: bool, now: impl FnOnce() -> u64) -> bool {
            if !level { self.since = None; return false; }
            let now = now();
            match self.since {
                None => { self.since = Some(now); false }
                Some(t) => now.saturating_sub(t) >= LOST_NS,
            }
        }
    }

    /// Longest wait for one tuning block (Linux: 50 ms).
    pub const TUNE_TRY_NS: u64 = 50_000_000;
    pub const TUNE_TRIES: u32 = 40;
    /// Tries without any answer, not even an error, after which a tuning is given up.
    pub const TUNE_SILENT: u32 = 2;

    /// The tries of one tuning. It runs with the controller held, so a card that stopped answering must not be asked 40 times.
    pub struct TuneTries { left: u32, silent: u32 }
    impl TuneTries {
        pub const fn new() -> Self { TuneTries { left: TUNE_TRIES, silent: 0 } }
        /// A try is over and the controller wants more. May there be another one?
        pub fn again(&mut self, answered: bool) -> bool {
            self.left -= 1;
            if !answered { self.silent += 1; }
            self.left != 0 && self.silent < TUNE_SILENT
        }
    }
}

/// Whether multi-block requests tell the card their length first (CMD23) or are open-ended and stopped by a CMD12. Decided once per probe.
pub mod sdcmd23 {
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    #[repr(u8)]
    pub enum Mode {
        /// Not asked for (`sdhci.cmd23=0`, or the board's default), or no card was probed.
        Off = 0,
        On = 1,
        /// The card says that it has no CMD23.
        NoCard = 2,
        /// The card register that tells (SCR) could not be read.
        ScrError = 3,
        /// The card says that it has CMD23, but is known to hang with it.
        Quirk = 4,
        /// The controller is older than version 3.00: no Auto CMD23.
        Host = 5,
    }

    impl Mode {
        pub fn from_u8(v: u8) -> Mode {
            match v { 1 => Mode::On, 2 => Mode::NoCard, 3 => Mode::ScrError, 4 => Mode::Quirk, 5 => Mode::Host, _ => Mode::Off }
        }
        /// As in `/proc/leandros_sd`.
        pub fn name(self) -> &'static str {
            match self {
                Mode::Off => "off", Mode::On => "on", Mode::NoCard => "no-card", Mode::ScrError => "scr-error",
                Mode::Quirk => "quirk", Mode::Host => "host",
            }
        }
    }

    pub const SCR_TRIES: usize = 3;

    /// Cards that hang with CMD23 (Linux drivers/mmc/core/quirks.h, `MMC_QUIRK_BLK_NO_CMD23` for SD): manufacturer, OEM id if it
    /// matters, product name.
    const QUIRKS: [(u8, Option<u16>, &[u8; 5]); 2] = [(0x09, None, b"AF SD"), (0x27, Some(0x5048), b"APUSD")];

    /// `cid`: the 128-bit register, manufacturer in the top byte.
    pub fn has_quirk(cid: u128) -> bool {
        let b = cid.to_be_bytes();
        QUIRKS.iter().any(|(man, oem, name)| b[0] == *man && oem.map_or(true, |o| b[1..3] == o.to_be_bytes()) && b[3..8] == name[..])
    }

    /// CMD23 support according to the SCR (in the order of the wire). The bit counts from version 3.00 of the SD specification on, as in Linux.
    /// None: this is no SCR (unknown structure, or nothing but zeros).
    pub fn scr_has_cmd23(scr: &[u8; 8]) -> Option<bool> {
        if scr[0] >> 4 != 0 || scr.iter().all(|&b| b == 0) { return None; }
        let v3 = scr[0] & 0xF == 2 && scr[2] & 0x80 != 0;
        Some(v3 && scr[3] & 2 != 0)
    }

    /// `host_version`: the Host Controller Version register. `read_scr` asks the card; it is called up to `SCR_TRIES` times.
    pub fn choose(asked: bool, host_version: u16, cid: u128, mut read_scr: impl FnMut() -> Option<[u8; 8]>) -> Mode {
        if !asked { return Mode::Off; }
        if host_version & 0xFF < 2 { return Mode::Host; }
        if has_quirk(cid) { return Mode::Quirk; }
        for _ in 0..SCR_TRIES {
            if let Some(has) = read_scr().and_then(|s| scr_has_cmd23(&s)) { return if has { Mode::On } else { Mode::NoCard }; }
        }
        Mode::ScrError
    }
}

/// Lock policy of the SD host controller mutex (`sdhci::HOST`), pure so the
/// host tests can pin it.
pub mod sdhost {
    #[derive(Clone, Copy, PartialEq, Eq, Debug)]
    pub enum LockMode {
        /// Take the lock only if it is free right now; never wait (panic / kexec
        /// flush, IRQ context).
        Try,
        /// Sleeping FIFO wait where the caller may sleep, a 20 s bounded spin where
        /// it may not (pid 0, spinlock held), then fail with EIO.
        Bounded,
    }

    /// `panic_path`: the panic handler's write (the holder may be a dead CPU).
    /// Orderly kexec / reboot / poweroff flushes pass `false`: they must wait.
    pub fn lock_mode(panic_path: bool, in_irq: bool) -> LockMode {
        if panic_path || in_irq { LockMode::Try } else { LockMode::Bounded }
    }
}

#[cfg(test)]
mod tests {
    extern crate alloc; // this file is also compiled alone, with std
    use alloc::vec::Vec;
    #[test]
    fn card_detect_revokes_only_on_change() {
        use sdgrant::card_revoked;
        assert!(!card_revoked(false, false, false)); // stable 0: no revoke
        assert!(!card_revoked(true, true, false));
        assert!(card_revoked(true, false, false));   // 1 -> 0
        assert!(card_revoked(false, false, true));   // latched IRQ
    }

    #[test]
    fn trust_rejected_for_zero_disk_id() {
        use sdgrant::*;
        let c = |disk_id| Ctx { found: true, label: "custom", disk_id, pno: 2, rw: true,
            cmdline: Some("root=/dev/mmcblk0p2 sdhci.trust=00000000-02"), require_root: true };
        assert_eq!(evaluate(&c(0)), (false, R_NO_LABEL));
        let ok = Ctx { cmdline: Some("root=/dev/mmcblk0p2 sdhci.trust=1234abcd-02"), ..c(0x1234abcd) };
        assert_eq!(evaluate(&ok), (true, R_OK));
    }

    use super::*;

    struct Fake { rsts: u32, writes: u32 }
    impl Regs32 for Fake {
        fn r(&mut self, off: usize) -> u32 { assert_eq!(off, pm::RSTS); self.rsts }
        fn w(&mut self, off: usize, v: u32) { assert_eq!(off, pm::RSTS); self.writes += 1; self.rsts = v & 0x00ff_ffff; assert_eq!(v & 0xff00_0000, pm::PASSWORD); }
    }

    #[test]
    fn partition_bits_match_linux() {
        assert_eq!(pm::partition_bits(0), 0);
        assert_eq!(pm::partition_bits(1), 0x001);
        assert_eq!(pm::partition_bits(2), 0x004);
        assert_eq!(pm::partition_bits(3), 0x005);
        assert_eq!(pm::partition_bits(63), pm::RSTS_RASPBERRYPI_HALT);
        for p in 0..64u8 { assert_eq!(pm::partition_of(pm::partition_bits(p)), p); }
    }

    #[test]
    fn set_partition_keeps_other_bits() {
        let mut f = Fake { rsts: 0x1a0a | 0x555, writes: 0 };
        pm::set_partition(&mut f, 3);
        assert_eq!(f.rsts, 0x1a0a | 0x005);
        pm::set_partition(&mut f, 0);
        assert_eq!(f.rsts, 0x1a0a);
        assert_eq!(f.writes, 2);
    }

    /// The steps `fdt` makes a flattened tree of.
    enum N<'a> { Open(&'a str), Prop(&'a str, &'a [u8]), Close }
    fn fdt(steps: &[N]) -> Vec<u8> {
        let (mut st, mut names) = (Vec::new(), Vec::new());
        let w = |v: &mut Vec<u8>, x: u32| v.extend(x.to_be_bytes());
        for n in steps {
            match n {
                N::Open(n) => { w(&mut st, 1); st.extend(n.as_bytes()); st.push(0); }
                N::Prop(n, d) => {
                    w(&mut st, 3); w(&mut st, d.len() as u32); w(&mut st, names.len() as u32);
                    names.extend(n.as_bytes()); names.push(0);
                    st.extend(*d);
                }
                N::Close => w(&mut st, 2),
            }
            while st.len() % 4 != 0 { st.push(0); }
        }
        w(&mut st, 9);
        let mut t = Vec::new();
        for x in [0xd00d_feed, 40 + st.len() as u32 + names.len() as u32, 40, 40 + st.len() as u32, 0, 17, 16, 0, names.len() as u32, st.len() as u32] { w(&mut t, x); }
        t.extend(st); t.extend(names);
        t
    }

    #[test]
    fn firmware_boot_facts() {
        use N::*;
        let (one, three, rsts) = ([0, 0, 0, 1], [0, 0, 0, 3], [0, 0, 0x10, 0x01]);
        // The same names elsewhere in the tree do not count.
        let t = fdt(&[Open(""), Prop("partition", &three), Open("bootloader"), Prop("tryboot", &one), Close,
            Open("chosen"), Prop("bootargs", b"x tryboot\0"), Prop("tryboot", &one),
            Open("bootloader"), Prop("boot-mode", &one), Prop("partition", &three), Prop("pm_rsts", &rsts), Prop("tryboot", &[0; 4]),
            Open("deeper"), Prop("partition", &one), Close, Close, Close, Close]);
        let b = fwboot::Boot { partition: Some(3), pm_rsts: Some(0x1001), tryboot: Some(0) };
        assert_eq!(fwboot::parse(&t), Some(b));
        // Without the node (kexec), with a property missing or of a wrong size.
        assert_eq!(fwboot::parse(&fdt(&[Open(""), Open("chosen"), Prop("tryboot", &one), Close, Close])), None);
        let t2 = fdt(&[Open(""), Open("chosen"), Open("bootloader"), Prop("tryboot", &one), Prop("partition", &[1]), Close, Close, Close]);
        assert_eq!(fwboot::parse(&t2), Some(fwboot::Boot { tryboot: Some(1), ..Default::default() }));
        // Cut short anywhere: no panic.
        for n in 0..t.len() { let _ = fwboot::parse(&t[..n]); }
        assert_eq!(fwboot::parse(&[]), None);
    }

    #[test]
    fn restart2_args() {
        assert_eq!(restart2::parse(""), (0, false));
        assert_eq!(restart2::parse("3"), (3, false));
        assert_eq!(restart2::parse("1"), (1, false));
        assert_eq!(restart2::parse("tryboot"), (1, true));
        assert_eq!(restart2::parse("0 tryboot"), (1, true));
        assert_eq!(restart2::parse("3 tryboot"), (3, true));
        assert_eq!(restart2::parse("63"), (0, false));
        assert_eq!(restart2::parse("99 tryboot"), (1, true));
        assert_eq!(restart2::parse("  2  "), (2, false));
        assert_eq!(restart2::parse("recovery"), (0, false));
        assert_eq!(restart2::parse("0 trybootx"), (0, false));
    }

    fn mbr(entries: &[(u8, u32)]) -> [u8; 512] {
        let mut m = [0u8; 512];
        for (i, &(ty, lba)) in entries.iter().enumerate() {
            let e = &mut m[446 + i * 16..446 + i * 16 + 16];
            e[4] = ty;
            e[8..12].copy_from_slice(&lba.to_le_bytes());
        }
        m[510] = 0x55; m[511] = 0xAA;
        m
    }

    #[test]
    fn f2fs_root_on_dual_boot_card() {
        // p1 FAT32 LeandrOS boot, p2 F2FS root, p3 FAT32 RPi OS boot, p4 ext4.
        let m = mbr(&[(0x0c, 8192), (0x83, 1_056_768), (0x0c, 40_000_000), (0x83, 41_000_000)]);
        let magic = |lba| if lba == 1_056_768 { Some(sdmbr::F2FS_MAGIC) } else { Some(0xEF53) };
        assert_eq!(sdmbr::pick_f2fs(&m, magic), Some(1_056_768));
        // ext4 ahead of the F2FS partition in the table: still the F2FS one.
        let m = mbr(&[(0x0c, 8192), (0x83, 41_000_000), (0x0c, 40_000_000), (0x83, 1_056_768)]);
        assert_eq!(sdmbr::pick_f2fs(&m, magic), Some(1_056_768));
        // Magic unreadable / foreign ext4 only (another OS card): no root, never the first 0x83.
        let m = mbr(&[(0x0c, 8192), (0x83, 1_056_768)]);
        assert_eq!(sdmbr::pick_f2fs(&m, |_| None), None);
        // No signature / no Linux partition.
        let mut bad = m; bad[511] = 0;
        assert_eq!(sdmbr::pick_f2fs(&bad, |_| None), None);
        assert_eq!(sdmbr::pick_f2fs(&mbr(&[(0x0c, 8192)]), |_| None), None);
    }

    /// The real Pi card after the dual-boot repartition (2026-11-20): p2 is
    /// exactly the F2FS (936960 x 4 KiB), p3 FAT32 at 8503296, p4 after it.
    fn real_card() -> ([u8; 512], impl FnMut(u64, &mut [u8; 4096]) -> bool) {
        let mut m = [0u8; 512];
        for (i, &(ty, lba, n)) in [(0x0bu8, 2048u32, 1_000_000u32), (0x83, 1_003_520, 7_495_680),
                                     (0x0c, 8_503_296, 1_048_576), (0x83, 9_551_872, 240_447_488)].iter().enumerate() {
            let e = &mut m[446 + i * 16..462 + i * 16];
            e[4] = ty; e[8..12].copy_from_slice(&lba.to_le_bytes()); e[12..16].copy_from_slice(&n.to_le_bytes());
        }
        m[510] = 0x55; m[511] = 0xAA;
        let mut sb = [0u8; 4096];
        sb[1024..1028].copy_from_slice(&sdmbr::F2FS_MAGIC.to_le_bytes());
        sb[1024 + 16..1024 + 20].copy_from_slice(&12u32.to_le_bytes());
        sb[1024 + 36..1024 + 44].copy_from_slice(&936_960u64.to_le_bytes());
        let p4 = { let mut b = [0u8; 4096]; b[1024 + 0x38..1024 + 0x3a].copy_from_slice(&0xEF53u16.to_le_bytes()); b };
        let mbr4k = { let mut b = [0u8; 4096]; b[..512].copy_from_slice(&m); b };
        (m, move |blk: u64, buf: &mut [u8; 4096]| {
            *buf = match blk { 0 => mbr4k, 125_440 => sb, 1_193_984 => p4, _ => [0u8; 4096] };
            true
        })
    }

    #[test]
    fn root_guard_real_card_extent() {
        let (m, rd) = real_card();
        let g = sdmbr::root_guard(&m, rd).unwrap();
        assert_eq!(g, sdmbr::RootGuard { start_lba: 1_003_520, bytes: 3_837_788_160, from_sb: true });
        assert_eq!(g.end_lba(), 8_499_200);
        // The writes that failed on the Pi with EBUSY must pass the guard:
        // p3 / p4 via their nodes (partition start + offset), and the whole
        // card at `bs=4M seek=1038`.
        assert!(!g.overlaps(8_503_296 * 512, 4 << 20));
        assert!(!g.overlaps(9_551_872 * 512, 4 << 20));
        assert!(!g.overlaps(1038 * (4 << 20), 4 << 20));
        assert!(!g.overlaps(8_499_200 * 512, 4096)); // first byte past the fs
        // sdraw's earlier safe test write (fs end + 64 MiB).
        assert!(!g.overlaps(4_418_699_264, 1 << 20));
        // Anything touching the fs stays refused.
        assert!(g.overlaps(8_499_200 * 512 - 1, 4096));
        assert!(g.overlaps(1_003_520 * 512, 1));
        assert!(g.overlaps(0, u64::MAX / 4));
        assert!(!g.overlaps(1_003_520 * 512 - 4096, 4096)); // p1 end / gap
    }

    #[test]
    fn a_command_without_data_goes_out_without_auto_cmd() {
        extern crate std;
        use std::vec::Vec;
        use sdgrant::*;
        /// Transfer Mode, with the Command register in the upper half of a 32-bit read, and the order of the writes.
        struct Host { tm: u32, log: Vec<(usize, u32)> }
        impl Regs32 for Host {
            fn r(&mut self, off: usize) -> u32 { assert_eq!(off, REG_TRANSFER_MODE); self.tm | 0x193A << 16 }
            fn w(&mut self, off: usize, v: u32) { if off == REG_TRANSFER_MODE { self.tm = v; } self.log.push((off, v)); }
        }
        // After a multi-block write (DMA, block count, multi, and one of the auto bits): CMD12 and CMD13.
        for auto in [1 << 2, 1 << 3] {
            for (index, word) in [(12u8, 0x0CDB_u16), (13, 0x0D1A)] {
                let mut h = Host { tm: 0x23 | auto, log: Vec::new() };
                assert!(issue(&mut h, true, index, false, 7, word));
                assert_eq!(h.log, [(REG_TRANSFER_MODE, 0x23), (REG_ARGUMENT1, 7), (REG_COMMAND, word as u32)]);
            }
        }
        // Data commands and tuning keep what the driver has set; without the bits nothing is written.
        for (index, tm, word) in [(18u8, 0x3B, 0x123A_u16), (25, 0x27, 0x193A), (19, 0x10, 0x133A), (13, 0x33, 0x0D1A)] {
            let mut h = Host { tm, log: Vec::new() };
            assert!(issue(&mut h, true, index, false, 7, word));
            assert_eq!((h.tm, h.log.len()), (tm, 2));
        }
    }

    fn cid(man: u8, oem: u16, name: &[u8; 5]) -> u128 {
        let mut b = [0x5Au8; 16];
        b[0] = man;
        b[1..3].copy_from_slice(&oem.to_be_bytes());
        b[3..8].copy_from_slice(name);
        u128::from_be_bytes(b)
    }

    #[test]
    fn a_lost_ready_bit_is_seen_by_the_level() {
        use sdpio::{Ready, LOST_NS};
        let mut r = Ready::new();
        // Not ready for long: a slow card, nothing is lost.
        for t in 0..100 { assert!(!r.lost(false, || t * LOST_NS)); }
        // Just ready: the bit may still come.
        assert!(!r.lost(true, || 1_000_000));
        assert!(!r.lost(true, || 1_000_000 + LOST_NS - 1));
        assert!(r.lost(true, || 1_000_000 + LOST_NS));
        // The time counts from the last change.
        let mut r = Ready::new();
        assert!(!r.lost(true, || 0) && !r.lost(false, || LOST_NS) && !r.lost(true, || 5 * LOST_NS) && r.lost(true, || 6 * LOST_NS));
    }

    #[test]
    fn a_silent_card_ends_the_tuning() {
        use sdpio::{TuneTries, TUNE_SILENT, TUNE_TRIES};
        let tries = |answers: fn(u32) -> bool| { let (mut t, mut n) = (TuneTries::new(), 0); loop { n += 1; if !t.again(answers(n)) { return n; } } };
        assert_eq!(tries(|_| true), TUNE_TRIES);
        assert_eq!(tries(|_| false), TUNE_SILENT);
        // One lost answer is no reason to stop.
        assert_eq!(tries(|n| n != 3), TUNE_TRIES);
    }

    #[test]
    fn an_old_adma_error_does_not_fail_later_requests() {
        use sdadma::{completed, EI_ADMA};
        /// A controller whose ADMA Error Status outlives the CMD/DAT reset, as `REG_ADMA_ERROR` may; `keeps`: it does.
        struct Host { adma: u8, err: u16, keeps: bool }
        impl Host {
            fn request(&mut self, table_error: u8) { self.err = 0; if table_error != 0 { self.err = EI_ADMA; self.adma = table_error; } }
            fn abort(&mut self) -> u8 { self.err = 0; if !self.keeps { self.adma = 0; } self.adma }
        }
        for keeps in [true, false] {
            // Length mismatch in ST_STOP, and with the state that QEMU gives; an invalid descriptor.
            for code in [0b100, 0b111, 0b001] {
                let mut h = Host { adma: 0, err: 0, keeps };
                h.request(0);
                assert!(completed(h.err, h.adma, 0));
                h.request(code);
                assert!(!completed(h.err, h.adma, 0));
                let left = h.abort();
                for _ in 0..5 { h.request(0); assert!(completed(h.err, h.adma, left), "keeps={keeps} code={code:#b}"); }
                // The same error again is still seen.
                h.request(code);
                assert!(!completed(h.err, h.adma, left));
            }
        }
        // The register alone, without the interrupt: counts when it is new. A part of the old value is not new.
        assert!(!completed(0, 0b100, 0) && !completed(0, 0b101, 0b100) && completed(0, 0b011, 0b111));
        // Other bits are reserved; other errors are for the wait to judge.
        assert!(completed(0, 0xF8, 0) && completed(1 << 4, 0, 0));
    }

    #[test]
    fn cmd23_quirk_cards_are_those_of_linux() {
        use sdcmd23::has_quirk;
        assert!(has_quirk(cid(0x09, 0x4150, b"AF SD")) && has_quirk(cid(0x09, 0, b"AF SD")));
        assert!(has_quirk(cid(0x27, 0x5048, b"APUSD")));
        assert!(!has_quirk(cid(0x27, 0x5049, b"APUSD")), "another OEM");
        assert!(!has_quirk(cid(0x03, 0x5344, b"SR128")) && !has_quirk(cid(0x03, 0x5344, b"AF SD")));
        assert!(!has_quirk(cid(0x09, 0x5048, b"APUSD")) && !has_quirk(cid(0x27, 0x5048, b"SD32G")) && !has_quirk(0));
    }

    #[test]
    fn cmd23_support_from_the_scr() {
        use sdcmd23::scr_has_cmd23;
        assert_eq!(scr_has_cmd23(&[0x02, 0x45, 0x80, 0x03, 0, 0, 0, 0]), Some(true));
        assert_eq!(scr_has_cmd23(&[0x02, 0x45, 0x80, 0x02, 0, 0, 0, 0]), Some(true));
        // CMD20 alone; no command at all; the bit in a card older than 3.00.
        for s in [[0x02, 0x45, 0x80, 0x01, 0, 0, 0, 0], [0x02, 0x35, 0x80, 0, 0, 0, 0, 0], [0x02, 0x35, 0, 0x02, 0, 0, 0, 0], [0x01, 0x25, 0x80, 0x02, 0, 0, 0, 0]] {
            assert_eq!(scr_has_cmd23(&s), Some(false), "{s:x?}");
        }
        assert_eq!((scr_has_cmd23(&[0; 8]), scr_has_cmd23(&[0xFF; 8])), (None, None));
    }

    #[test]
    fn cmd23_mode_and_its_reasons() {
        use sdcmd23::*;
        const HAS: [u8; 8] = [0x02, 0x45, 0x80, 0x03, 0, 0, 0, 0];
        const HAS_NOT: [u8; 8] = [0x02, 0x45, 0x80, 0x01, 0, 0, 0, 0];
        let good = cid(0x03, 0x5344, b"SR128");
        // The answers of the card in turn; how often it was asked.
        let run = |asked, host, cid, answers: &[Option<[u8; 8]>]| {
            let mut n = 0;
            let m = choose(asked, host, cid, || { n += 1; answers.get(n - 1).copied().flatten() });
            (m, n)
        };
        assert_eq!(run(true, 0x1002, good, &[Some(HAS)]), (Mode::On, 1));
        assert_eq!(run(true, 0x0003, good, &[Some(HAS_NOT)]), (Mode::NoCard, 1));
        assert_eq!(run(true, 2, good, &[None, Some([0xFF; 8]), Some(HAS)]), (Mode::On, 3));
        assert_eq!(run(true, 2, good, &[None, None, None, Some(HAS)]), (Mode::ScrError, 3));
        // The card is not asked when the answer does not matter.
        assert_eq!(run(false, 2, good, &[Some(HAS)]), (Mode::Off, 0));
        assert_eq!(run(true, 0x9901, good, &[Some(HAS)]), (Mode::Host, 0));
        assert_eq!(run(true, 2, cid(0x27, 0x5048, b"APUSD"), &[Some(HAS)]), (Mode::Quirk, 0));
        let names = [(Mode::Off, "off"), (Mode::On, "on"), (Mode::NoCard, "no-card"), (Mode::ScrError, "scr-error"), (Mode::Quirk, "quirk"), (Mode::Host, "host")];
        for (m, name) in names { assert_eq!((Mode::from_u8(m as u8), m.name()), (m, name)); }
        assert_eq!(Mode::from_u8(77), Mode::Off);
    }

    #[test]
    fn a_shifted_read_is_found_and_described() {
        use sdverify::*;
        extern crate alloc; // this file is also compiled alone, with std
        use alloc::vec::Vec;
        let good: Vec<u8> = (0..64 * 512u32).map(|k| (k / 512 * 37 + k % 251) as u8).collect();
        assert_eq!(diff(&good, &good), None);
        let mut b = good.clone();
        shift_as_seen(&mut b, 20);
        assert_eq!(diff(&good, &b), Some(Diff { first: 20, last: 27, n: 8, shift: Some(4) }));
        // One wrong byte is no shift; two places with different distances neither.
        let mut c = good.clone(); c[5 * 512 + 3] ^= 1;
        assert_eq!(diff(&good, &c), Some(Diff { first: 5, last: 5, n: 1, shift: None }));
        b.copy_within(50 * 512..51 * 512, 40 * 512);
        assert_eq!(diff(&good, &b), Some(Diff { first: 20, last: 40, n: 9, shift: None }));
        // Backwards, and equal sectors that offer a wrong distance first.
        let mut z = good.clone(); z.copy_within(30 * 512..31 * 512, 0);
        let mut d = z.clone(); d.copy_within(30 * 512..32 * 512, 33 * 512);
        assert_eq!(diff(&z, &d).unwrap().shift, Some(-3));
        assert_eq!((verdict(false, true), verdict(true, false), verdict(false, false)), (Verdict::FirstWrong, Verdict::SecondWrong, Verdict::Unclear));
    }

    #[test]
    fn discard_only_inside_a_file_system_of_known_size() {
        let (m, rd) = real_card();
        let g = sdmbr::root_guard(&m, rd).unwrap();
        assert_eq!(sdmbr::discard_bytes(&m, &g), g.bytes);
        // The partition's size or the rest of the card is a guess.
        for bytes in [g.bytes, u64::MAX / 2] { assert_eq!(sdmbr::discard_bytes(&m, &sdmbr::RootGuard { bytes, from_sb: false, ..g }), 0); }
        // A superblock that says more than the partition has.
        assert_eq!(sdmbr::discard_bytes(&m, &sdmbr::RootGuard { bytes: 7_495_680 * 512 + 4096, ..g }), 0);
        let mut z = m; z[446 + 16 + 12..446 + 16 + 16].fill(0);
        assert_eq!(sdmbr::discard_bytes(&z, &g), 0);
        // The size of the device is the partition's, whatever the file system says; the file system's only without a length.
        assert_eq!(sdmbr::root_bytes(&m, &g), 7_495_680 * 512);
        assert_eq!(sdmbr::root_bytes(&m, &sdmbr::RootGuard { bytes: u64::MAX / 2, from_sb: false, ..g }), 7_495_680 * 512);
        assert_eq!(sdmbr::root_bytes(&z, &g), g.bytes);
        assert_eq!(sdmbr::root_bytes(&z, &sdmbr::RootGuard { bytes: u64::MAX / 2, from_sb: false, ..g }), 0);
    }

    #[test]
    fn root_guard_never_unbounded_with_an_mbr_size() {
        // The 2026-11-20 bug: the superblock read through a reader that
        // already adds the partition offset (block 2 x 125440) finds no
        // magic. The guard must then fall back to p2's MBR length, not
        // "everything from p2 to the end of the card".
        // (A card with no readable magic is no longer a root at all: pick_f2fs
        // returns None. The fallback is for a magic whose size fields are bogus.)
        let (m, _) = real_card();
        let bogus_sb = |b: u64, buf: &mut [u8; 4096]| {
            *buf = [0u8; 4096];
            if b == 125_440 { buf[1024..1028].copy_from_slice(&sdmbr::F2FS_MAGIC.to_le_bytes()); }
            true
        };
        let g = sdmbr::root_guard(&m, bogus_sb).unwrap();
        assert_eq!(g, sdmbr::RootGuard { start_lba: 1_003_520, bytes: 7_495_680 * 512, from_sb: false });
        assert!(!g.overlaps(8_503_296 * 512, 4 << 20));
        // The old premise: the reader that adds the partition offset finds no magic.
        let (m2, mut rd) = real_card();
        assert_eq!(sdmbr::root_guard(&m2, |b, buf| rd(if b == 0 { 0 } else { b + 125_440 }, buf)), None);
        // Zero-length MBR entry and a bogus superblock: rest of the card.
        let mut z = m; z[446 + 16 + 12..446 + 16 + 16].fill(0);
        let g = sdmbr::root_guard(&z, bogus_sb).unwrap();
        assert_eq!((g.start_lba, g.bytes, g.from_sb), (1_003_520, u64::MAX / 2, false));
    }

    #[test]
    fn sd_pin_policy_matches_builtin() {
        use sdgrant::pin_set_allowed as ok;
        // Built-in power cycle: power off, I/O 3.3 V, power on: all allowed whatever the state.
        assert!(ok(false, false, true) && ok(true, false, true) && ok(true, false, false) && ok(false, true, false));
        // UHS switch on a powered card is allowed; on an unpowered card it never is.
        assert!(ok(true, true, true));
        assert!(!ok(true, true, false));
    }
}
