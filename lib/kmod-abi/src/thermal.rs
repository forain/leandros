//! Thermal / hwmon provider ABI (lane thermcore, orch/designs/lapthermal.md section 1.1).
//!
//! Providers (coretemp, intel_pch_thermal, acpi_thermal, k10temp, bcm2711_thermal, thermal_sim) hand the
//! kernel `repr(C)` tables through `kapi_thermal_zone_register` / `kapi_hwmon_register`. The kernel forwards
//! them to the thermal core (built in or the `thermal` module), which owns numbering, caching, the
//! thermal_hwmon bridge and every sysfs attribute. Providers never talk to sysfs and never hold a lock
//! across a call back into the core. All temperatures are millidegrees Celsius.
//! The tables are frozen: only append fields after `size`-checked ones, never reorder.

/// Trip kinds (`KTrip::kind`), in Linux sysfs order.
pub const TRIP_CRITICAL: u8 = 0;
pub const TRIP_HOT: u8 = 1;
pub const TRIP_PASSIVE: u8 = 2;
pub const TRIP_ACTIVE: u8 = 3;

/// `KTzOps::flags`.
pub const TZ_NO_HWMON: u32 = 1; // no thermal_hwmon bridge channel (x86_pkg_temp, B0D4)
pub const TZ_SLOW: u32 = 2; // each read is expensive: cache for 1 s instead of 250 ms
pub const TZ_NOTIFY: u32 = 4; // the provider calls `kapi_thermal_update` when the temperature changes

/// hwmon channel attribute bits (`KHwmonOps::attrs` result, `read` attr argument).
pub const HW_INPUT: u32 = 1; // tempK_input
pub const HW_LABEL: u32 = 2; // tempK_label (via `label`)
pub const HW_CRIT: u32 = 4; // tempK_crit
pub const HW_MAX: u32 = 8; // tempK_max
pub const HW_CRIT_ALARM: u32 = 16; // tempK_crit_alarm (0 or 1)

/// `KHwmonOps::parent`.
pub const PARENT_VIRTUAL: u8 = 0;
pub const PARENT_PLATFORM: u8 = 1; // parent_id e.g. "coretemp.0"
pub const PARENT_PCI: u8 = 2; // parent_id e.g. "0000:00:18.3"

/// Registry kinds in `KThermalClassOps` calls.
pub const KIND_ZONE: u32 = 0;
pub const KIND_HWMON: u32 = 1;

/// Zone / chip id limits (ida numbering below these).
pub const MAX_ZONES: usize = 64;
pub const MAX_CHIPS: usize = 64;
pub const MAX_TRIPS: usize = 12;

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct KTrip { pub kind: u8, pub temp_mc: i32, pub hyst_mc: i32 }

#[repr(C)]
#[derive(Clone, Copy)]
pub struct KTzOps {
    pub size: u32,
    pub ctx: usize,
    /// "acpitz", "pch_skylake", "x86_pkg_temp", "B0D4", "cpu-thermal" (NUL padded).
    pub type_name: [u8; 20],
    pub flags: u32,
    /// Polling period for trips, ms; 0 = core default.
    pub poll_ms: u32,
    /// 0, -EAGAIN (reading invalid) or -errno. May sleep for up to 50 ms.
    pub get_temp: extern "C" fn(ctx: usize, out_mc: *mut i32) -> i32,
    /// Number of trips written (at most `cap`); re-read after `kapi_thermal_trips_changed`.
    pub get_trips: extern "C" fn(ctx: usize, out: *mut KTrip, cap: u32) -> i32,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct KHwmonOps {
    pub size: u32,
    pub ctx: usize,
    /// "coretemp", "k10temp" (no '-' allowed, as in Linux hwmon).
    pub name: [u8; 20],
    pub parent: u8,
    pub parent_id: [u8; 24],
    /// Number of temperature channels; channel `c` is sysfs `temp{c+1}_*`.
    pub nchan: u32,
    /// Bitmask of `HW_*` attributes channel `chan` has.
    pub attrs: extern "C" fn(ctx: usize, chan: u32) -> u32,
    /// Value of attribute `attr` (one `HW_*` bit, not LABEL) of `chan`; 0, -EAGAIN or -errno.
    pub read: extern "C" fn(ctx: usize, chan: u32, attr: u32, out: *mut i64) -> i32,
    /// Label text into `buf` (at most `cap`); returns the length.
    pub label: extern "C" fn(ctx: usize, chan: u32, buf: *mut u8, cap: usize) -> usize,
}

/// What the thermal core hands the kernel shim (`kapi_thermal_class_register`, once, permanent).
/// Registration calls come from providers (via kapi), the rest from the sysfs server and /proc.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct KThermalClassOps {
    pub size: u32,
    pub ctx: usize,
    pub zone_register: extern "C" fn(ctx: usize, owner: u32, ops: *const KTzOps) -> i32,
    pub zone_unregister: extern "C" fn(ctx: usize, owner: u32, id: u32) -> i32,
    pub hwmon_register: extern "C" fn(ctx: usize, owner: u32, ops: *const KHwmonOps) -> i32,
    pub hwmon_unregister: extern "C" fn(ctx: usize, owner: u32, id: u32) -> i32,
    pub update: extern "C" fn(ctx: usize, id: u32),
    pub trips_changed: extern "C" fn(ctx: usize, id: u32),
    /// Ids of `kind` in ascending order; returns the count (at most `cap` written).
    pub list: extern "C" fn(ctx: usize, kind: u32, out: *mut u32, cap: u32) -> u32,
    /// The `idx`-th attribute file name of an object; returns its length or -ENOENT past the end / unknown id.
    pub attr_name: extern "C" fn(ctx: usize, kind: u32, id: u32, idx: u32, buf: *mut u8, cap: usize) -> i32,
    /// Permission bits of attribute `name` (0 = does not exist).
    pub attr_mode: extern "C" fn(ctx: usize, kind: u32, id: u32, name: *const u8, len: usize) -> u32,
    /// Attribute text (with trailing newline); returns length or -errno (-EAGAIN: sensor reading invalid).
    pub show: extern "C" fn(ctx: usize, kind: u32, id: u32, name: *const u8, len: usize, buf: *mut u8, cap: usize) -> isize,
    /// Write an attribute; returns 0 or -errno.
    pub store: extern "C" fn(ctx: usize, kind: u32, id: u32, name: *const u8, len: usize, data: *const u8, dlen: usize) -> i32,
    /// Extra `/proc/thermal` lines (one `zone<N> <type>: <mC>` per zone); returns the length.
    pub proc_report: extern "C" fn(ctx: usize, buf: *mut u8, cap: usize) -> usize,
    /// Registration generation of a zone / chip (never 0, unique per registration; 0 = unknown id): the sysfs identity token.
    pub gen: extern "C" fn(ctx: usize, kind: u32, id: u32) -> u64,
}

/// Fixed-size NUL padded name to `&str` (up to the first NUL).
pub fn cstr(b: &[u8]) -> &str {
    let n = b.iter().position(|&c| c == 0).unwrap_or(b.len());
    core::str::from_utf8(&b[..n]).unwrap_or("")
}

/// `&str` to a NUL padded fixed array (truncated).
pub fn pad<const N: usize>(s: &str) -> [u8; N] {
    let mut o = [0u8; N];
    let n = s.len().min(N - 1);
    o[..n].copy_from_slice(&s.as_bytes()[..n]);
    o
}
