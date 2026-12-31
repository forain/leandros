//! AMD FCH hardware watchdog (the Linux `drivers/watchdog/sp5100_tco.c` block,
//! `efch_mmio` layout of Zen parts), pure register logic. Every access goes
//! through the [`Pm8`] / [`Wdt32`] traits so host tests can replay the exact
//! Linux sequence against a mock register file.
//!
//! Sequence (Linux `sp5100_tco_setupdevice_mmio` + `sp5100_tco_timer_init`):
//!   1. PM block (ACPI MMIO 0xFED80300, byte registers): read DECODEEN (0x00);
//!      if WDT_TMREN (bit 7) is clear set it; read back, clear = failure.
//!      The bit is dual purpose: it enables decoding of the WDT window AND
//!      starts the timer operation.
//!   2. Watchdog window = 0xFEB00000; the alternate window 0xFED80B00 is used
//!      only when ISACONTROL (0x04) bit 1 (MMIOEN) is set.
//!   3. DECODEEN3 (0x03): `(v & !GENMASK(3,2)) | GENMASK(1,0)`: clear the
//!      watchdog-disable bits, 1 s resolution.
//!   4. WDT_CONTROL (+0): DISABLED (bit 3) = no hardware; FIRED (bit 1) =
//!      the previous reset was this watchdog; set ACTION_RESET (bit 2);
//!      WDT_COUNT (+4) = timeout; clear START_STOP (bit 0) (stopped).
//!   Start = START_STOP, then a distinct write adding TRIGGER (bit 7).
//!   Ping = TRIGGER. Stop = clear START_STOP.

pub const PCI_VENDOR_AMD: u16 = 0x1022;
pub const PCI_VENDOR_HYGON: u16 = 0x1d94;
/// PCI_DEVICE_ID_AMD_KERNCZ_SMBUS (FCH SMBus, 00:14.0).
pub const PCI_DEVICE_KERNCZ_SMBUS: u16 = 0x790b;
pub const AMD_ZEN_SMBUS_PCI_REV: u8 = 0x51;

pub const SP5100_WDT_MEM_MAP_SIZE: usize = 0x08;
pub const WDT_CONTROL: usize = 0x00;
pub const WDT_COUNT: usize = 0x04;
pub const WDT_START_STOP: u32 = 1 << 0;
pub const WDT_FIRED: u32 = 1 << 1;
pub const WDT_ACTION_RESET: u32 = 1 << 2;
pub const WDT_DISABLED: u32 = 1 << 3;
pub const WDT_TRIGGER: u32 = 1 << 7;

pub const EFCH_PM_DECODEEN: usize = 0x00;
pub const EFCH_PM_DECODEEN_WDT_TMREN: u8 = 1 << 7;
pub const EFCH_PM_DECODEEN3: usize = 0x03;
pub const EFCH_PM_DECODEEN_SECOND_RES: u8 = 0x03;
pub const EFCH_PM_WATCHDOG_DISABLE: u8 = 0x0c;
pub const EFCH_PM_ISACONTROL: usize = 0x04;
pub const EFCH_PM_ISACONTROL_MMIOEN: u8 = 1 << 1;
pub const EFCH_PM_WDT_ADDR: u64 = 0xfeb0_0000;
pub const EFCH_PM_ACPI_MMIO_ADDR: u64 = 0xfed8_0000;
pub const EFCH_PM_ACPI_MMIO_PM_ADDR: u64 = EFCH_PM_ACPI_MMIO_ADDR + 0x300;
pub const EFCH_PM_ACPI_MMIO_PM_SIZE: usize = 8;
pub const EFCH_PM_ACPI_MMIO_WDT_ADDR: u64 = EFCH_PM_ACPI_MMIO_ADDR + 0xb00;

/// Linux defaults: heartbeat 60 s, min 1, max 0xffff.
pub const DEFAULT_TIMEOUT_S: u32 = 60;
pub const MIN_TIMEOUT_S: u32 = 1;
pub const MAX_TIMEOUT_S: u32 = 0xffff;
/// Shortest timeout the command line can ask for. The hardware takes 1 s, but after a panic the timer must outlast the
/// report and the log flush to a slow stick, or the reset cuts off the only record of the failure.
pub const MIN_KNOB_TIMEOUT_S: u32 = 10;

/// Byte registers of the PM block at [`EFCH_PM_ACPI_MMIO_PM_ADDR`].
pub trait Pm8 {
    fn r8(&mut self, idx: usize) -> u8;
    fn w8(&mut self, idx: usize, v: u8);
}
/// 32-bit registers of the watchdog window.
pub trait Wdt32 {
    fn r(&mut self, off: usize) -> u32;
    fn w(&mut self, off: usize, v: u32);
}

#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub enum Err {
    /// WDT_TMREN did not stick (Linux "Failed to enable the timer").
    EnableFailed,
    /// WDT_CONTROL.DISABLED (Linux "Watchdog hardware is disabled").
    HwDisabled,
}

/// Linux `tco_reg_layout()`: is this PCI function the EFCH-MMIO watchdog?
pub fn is_efch_mmio(vendor: u16, device: u16, revision: u8) -> bool {
    (vendor == PCI_VENDOR_AMD || vendor == PCI_VENDOR_HYGON)
        && device == PCI_DEVICE_KERNCZ_SMBUS
        && revision >= AMD_ZEN_SMBUS_PCI_REV
}

fn pm_update(pm: &mut impl Pm8, idx: usize, reset: u8, set: u8) {
    let v = pm.r8(idx);
    pm.w8(idx, (v & reset) | set);
}

/// Step 1 and 2: enable decoding; returns (main window, alternate window or 0).
pub fn pm_prepare(pm: &mut impl Pm8) -> Result<(u64, u64), Err> {
    if pm.r8(EFCH_PM_DECODEEN) & EFCH_PM_DECODEEN_WDT_TMREN == 0 {
        pm_update(pm, EFCH_PM_DECODEEN, 0xff, EFCH_PM_DECODEEN_WDT_TMREN);
    }
    if pm.r8(EFCH_PM_DECODEEN) & EFCH_PM_DECODEEN_WDT_TMREN == 0 {
        return Err(Err::EnableFailed);
    }
    let alt = if pm.r8(EFCH_PM_ISACONTROL) & EFCH_PM_ISACONTROL_MMIOEN != 0 { EFCH_PM_ACPI_MMIO_WDT_ADDR } else { 0 };
    Ok((EFCH_PM_WDT_ADDR, alt))
}

/// Step 3 (`tco_timer_enable_mmio`).
pub fn timer_enable(pm: &mut impl Pm8) {
    pm_update(pm, EFCH_PM_DECODEEN3, !EFCH_PM_WATCHDOG_DISABLE, EFCH_PM_DECODEEN_SECOND_RES);
}

pub fn clamp_timeout(t: u32) -> u32 { t.clamp(MIN_TIMEOUT_S, MAX_TIMEOUT_S) }

pub fn set_timeout(w: &mut impl Wdt32, t: u32) { w.w(WDT_COUNT, t); }
pub fn time_left(w: &mut impl Wdt32) -> u32 { w.r(WDT_COUNT) }

pub fn stop(w: &mut impl Wdt32) {
    let v = w.r(WDT_CONTROL);
    w.w(WDT_CONTROL, v & !WDT_START_STOP);
}
pub fn start(w: &mut impl Wdt32) {
    let mut v = w.r(WDT_CONTROL);
    v |= WDT_START_STOP;
    w.w(WDT_CONTROL, v);
    // This must be a distinct write (Linux).
    v |= WDT_TRIGGER;
    w.w(WDT_CONTROL, v);
}
pub fn ping(w: &mut impl Wdt32) {
    let v = w.r(WDT_CONTROL);
    w.w(WDT_CONTROL, v | WDT_TRIGGER);
}

/// Step 4 (`sp5100_tco_timer_init`): Ok(true) when the last reset was this
/// watchdog (WDIOF_CARDRESET). Leaves the timer stopped.
pub fn timer_init(w: &mut impl Wdt32, timeout: u32) -> Result<bool, Err> {
    let mut v = w.r(WDT_CONTROL);
    if v & WDT_DISABLED != 0 { return Err(Err::HwDisabled); }
    let fired = v & WDT_FIRED != 0;
    v |= WDT_ACTION_RESET;
    w.w(WDT_CONTROL, v);
    set_timeout(w, timeout);
    stop(w);
    Ok(fired)
}

/// Steps 3 and 4 in Linux order, then start. Ok(fired) as [`timer_init`].
pub fn arm(pm: &mut impl Pm8, w: &mut impl Wdt32, timeout: u32) -> Result<bool, Err> {
    timer_enable(pm);
    let fired = timer_init(w, timeout)?;
    start(w);
    Ok(fired)
}

/// Start the timer again after a sleep that lost the register state (S3): the whole of steps 1 to 4.
pub fn rearm(pm: &mut impl Pm8, w: &mut impl Wdt32, timeout: u32) -> Result<(), Err> {
    pm_prepare(pm)?;
    arm(pm, w, timeout).map(|_| ())
}

// ── Policy ───────────────────────────────────────────────────────────────

/// Boot knobs. `timeout_s` 0 = off.
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub struct Config {
    pub timeout_s: u32,
    /// `trial.deadline=<min>`; 0 = not a deadline trial.
    pub trial_deadline_min: u32,
}

fn opt<'a>(cmdline: &'a str, key: &str) -> Option<&'a str> {
    cmdline.split_ascii_whitespace().find_map(|t| t.strip_prefix(key)?.strip_prefix('='))
}

/// `wdt.fch=<secs>` (0 = off, else clamped to [`MIN_KNOB_TIMEOUT_S`] ..= [`MAX_TIMEOUT_S`]) and
/// `trial.deadline=<min>`. Without `wdt.fch` the watchdog is on, at the Linux
/// heartbeat, only for a deadline trial; a plain boot leaves it alone.
pub fn parse(cmdline: &str) -> Config {
    let trial = opt(cmdline, "trial.deadline").and_then(|v| v.parse::<u32>().ok()).unwrap_or(0);
    let timeout_s = match opt(cmdline, "wdt.fch").and_then(|v| v.parse::<u32>().ok()) {
        Some(0) => 0,
        Some(n) => clamp_timeout(n).max(MIN_KNOB_TIMEOUT_S),
        None if trial > 0 => DEFAULT_TIMEOUT_S,
        None => 0,
    };
    Config { timeout_s, trial_deadline_min: trial }
}

/// May the feeder ping now? No once the kernel panicked, or an unconfirmed
/// trial is past its deadline (a commit's `hold_until_ns` lease defers it).
pub fn may_feed(panicked: bool, trial_min: u32, confirmed: bool, now_ns: u64, hold_until_ns: u64) -> bool {
    if panicked { return false; }
    if trial_min == 0 || confirmed { return true; }
    let deadline_ns = trial_min as u64 * 60 * 1_000_000_000;
    !(now_ns >= deadline_ns && now_ns >= hold_until_ns)
}
