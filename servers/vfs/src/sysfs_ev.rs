//! Change events from the device registries (block, input, DRM, V4L2, power/backlight/rtc/leds classes,
//! kernel modules) to the synthetic /sys mount (`servers/sysfs`, docs/design/fscore-synth.md).
//!
//! `emit` is lock-free and callable from any context (interrupts included): it ORs an area bit and bumps the
//! uevent sequence number. The sysfs server takes the bits with [`take`] in process context before every
//! request and invalidates what the registries own (provider-made children are forgotten, attribute versions
//! bumped so pollers see `POLLPRI|POLLERR`), so nothing walks the registries on a timer.
use core::sync::atomic::{AtomicU32, AtomicU64, Ordering};

pub const BLOCK: u32 = 1;
pub const INPUT: u32 = 1 << 1;
pub const DRM: u32 = 1 << 2;
pub const V4L: u32 = 1 << 3;
pub const CLASS: u32 = 1 << 4; // power_supply, backlight, rtc, leds, /sys/power
pub const CPU: u32 = 1 << 5;
pub const ACPI: u32 = 1 << 6;
pub const MODULE: u32 = 1 << 7;
pub const USB: u32 = 1 << 8; // /sys/bus/usb/devices
pub const THERMAL: u32 = 1 << 9; // class/thermal, class/hwmon, devices/virtual/{thermal,hwmon}
pub const POWERCAP: u32 = 1 << 10; // class/powercap
pub const F2FS: u32 = 1 << 11; // /sys/fs/f2fs (mount / unmount)
pub const ALL: u32 = 0xfff;

static DIRTY: AtomicU32 = AtomicU32::new(0);
static SEQ: AtomicU64 = AtomicU64::new(0);

/// A registry changed (device added/removed, status or attribute changed).
pub fn emit(areas: u32) {
    SEQ.fetch_add(1, Ordering::Relaxed);
    DIRTY.fetch_or(areas, Ordering::AcqRel);
}

/// The pending areas, cleared. A disk the block registry has not mirrored yet counts: whoever got its
/// uevent looks here first.
pub fn take() -> u32 {
    if crate::block::stale() { crate::block::settle(); }
    DIRTY.swap(0, Ordering::AcqRel)
}

/// `/sys/kernel/uevent_seqnum`.
pub fn seq() -> u64 { SEQ.load(Ordering::Relaxed) }
