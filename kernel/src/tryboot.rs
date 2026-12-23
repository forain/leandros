//! Pi 5 tryboot deadline. Booted with `leandros.tryboot=1` (the firmware read
//! `tryboot.txt`, whose `cmdline_try.txt` carries the token), a kthread reboots
//! plainly after `tryboot.deadline=<seconds>` (default 900) unless the trial is
//! confirmed with `reboot(LEANDROS_REBOOT_CMD_TRYBOOT_CONFIRM)` (`reboot
//! tryboot-commit`). A plain reboot consumes no tryboot flag, so the firmware
//! then reads `config.txt` and boots the good slot. A kexec'd kernel never arms
//! from the inherited marker (it is not a firmware trial), but an explicit
//! `tryboot.arm=<secs>` arms it (lane piwdt): the deadline then resets the machine
//! (the firmware boots the card's kernel.img), so pi-remote can kexec suspect
//! kernels safely (`remote.py pi-deploy --safe`). Only the tokens are checked;
//! the command line is never printed.
//!
//! Backstop (lane piwdt): the deadline is a kthread, which a starved scheduler
//! never runs. `sched::tryboot_state::BACKSTOP_S` = deadline + 60 s makes the
//! Pi 5 PM-watchdog tick hook stop feeding for an unconfirmed trial, so the
//! hardware resets it anyway.

use core::sync::atomic::{AtomicBool, Ordering};
use crate::{boot_cmdline, serial_print_str};

const S: u64 = 1_000_000_000;
const DEFAULT_DEADLINE_S: u64 = 900;

use sched::tryboot_state::{ACTIVE, CONFIRMED, DEADLINE_S, HOLDS, HOLD_UNTIL};
/// A tryboot reset was armed (RESTART2 "tryboot"); do not clear the flag.
static ARMED: AtomicBool = AtomicBool::new(false);
const HOLD_LEASE_S: u64 = 300;

pub fn note_armed() { ARMED.store(true, Ordering::Release); }

/// Called by every plain restart and by kexec: in a trial boot, clear the one-shot flag.
pub fn before_plain_reset() {
    if ACTIVE.load(Ordering::Acquire) && !ARMED.load(Ordering::Acquire) {
        crate::power::clear_reboot_flag();
    }
}

/// A commit is writing the boot FAT: the deadline waits (up to the lease).
pub fn hold(on: bool) {
    if on { HOLDS.fetch_add(1, Ordering::Relaxed); }
    HOLD_UNTIL.store(if on { sched::monotonic_ns() + HOLD_LEASE_S * S } else { 0 }, Ordering::Release);
    serial_print_str(if on { "[tryboot] hold: commit in progress\n" } else { "[tryboot] hold released\n" });
}

/// Cancel the deadline for this boot.
pub fn confirm() {
    if !CONFIRMED.swap(true, Ordering::AcqRel) {
        serial_print_str("[tryboot] confirmed: deadline disarmed\n");
    }
}

fn knob(name: &str) -> Option<u64> {
    boot_cmdline()
        .and_then(|c| c.split_ascii_whitespace().find_map(|t| t.strip_prefix(name)))
        .and_then(|v| v.parse::<u64>().ok())
        .filter(|&v| v > 0)
}

/// `tryboot.arm=` wins over `tryboot.deadline=`, then the default.
fn deadline_secs() -> u64 {
    knob("tryboot.arm=").or_else(|| knob("tryboot.deadline=")).unwrap_or(DEFAULT_DEADLINE_S)
}

fn watch() -> ! {
    let secs = DEADLINE_S.load(Ordering::Acquire);
    loop {
        if CONFIRMED.load(Ordering::Acquire) {
            loop { sched::kthread::sleep_ns(3600 * S); }
        }
        let now = sched::monotonic_ns();
        if now >= secs * S && now >= HOLD_UNTIL.load(Ordering::Acquire) {
            serial_print_str("[tryboot] deadline expired without confirm: plain reboot to the good slot\n");
            crate::power::restart_now(); // clears the flag first (before_plain_reset)
        }
        sched::kthread::sleep_ns(S);
    }
}

pub fn init() {
    let on = boot_cmdline().map_or(false, |c| c.split_ascii_whitespace().any(|t| t == "leandros.tryboot=1"));
    let explicit = knob("tryboot.arm=").is_some();
    if !on && !explicit { return; }
    // A kexec'd kernel inherits the running kernel's args, trial marker
    // included, but no firmware tryboot flag is pending for it: arming from
    // the marker would reset into the good slot (a different OS on a dual-boot
    // card) at the deadline. Only an explicit `tryboot.arm=` arms it.
    let kexec = boot::kexec_prevlog().is_some();
    if kexec && !explicit {
        serial_print_str("[tryboot] ignoring inherited trial marker (kexec boot)\n");
        return;
    }
    let secs = deadline_secs();
    DEADLINE_S.store(secs, Ordering::Release);
    sched::tryboot_state::BACKSTOP_S.store(secs + sched::tryboot_state::BACKSTOP_GRACE_S, Ordering::Release);
    ACTIVE.store(true, Ordering::Release);
    #[cfg(all(target_arch = "aarch64", feature = "rpi5"))]
    if !kexec { drivers::rpi_misc::set_trial_boot(true); }
    serial_print_str(if kexec { "[tryboot] kexec trial (tryboot.arm): deadline armed\n" } else { "[tryboot] trial boot: deadline armed\n" });
    if sched::spawn(watch, 0).map(|p| sched::set_comm(p, b"tryboot")).is_none() {
        serial_print_str("[tryboot] could not start the deadline task\n");
    }
}
