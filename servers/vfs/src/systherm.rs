//! Hook table for the thermal / hwmon registry (lane thermcore). The kernel registers it once (backed by
//! `drivers::thermal_shim`); `servers/sysfs/src/thermal.rs` renders `class/thermal`, `class/hwmon` and
//! `devices/virtual/{thermal,hwmon}` from it. Every fn must be callable with no VFS lock held and must
//! not re-enter the VFS. Kinds: 0 = thermal zone, 1 = hwmon chip.
use core::sync::atomic::{AtomicUsize, Ordering};

pub const ZONE: u32 = 0;
pub const HWMON: u32 = 1;
pub const NAME_LEN: usize = 40;

pub struct Ops {
    /// Ids of `kind`, ascending; returns the count written.
    pub list: fn(kind: u32, out: &mut [u32]) -> usize,
    /// The `idx`-th attribute file name of an object.
    pub attr_name: fn(kind: u32, id: u32, idx: u32, out: &mut [u8; NAME_LEN]) -> Option<usize>,
    /// Permission bits of an attribute (0 = none).
    pub attr_mode: fn(kind: u32, id: u32, name: &str) -> u32,
    /// Attribute text, or a negative errno.
    pub show: fn(kind: u32, id: u32, name: &str, out: &mut [u8]) -> Result<usize, i32>,
    /// Write an attribute: 0 or a negative errno.
    pub store: fn(kind: u32, id: u32, name: &str, data: &[u8]) -> i32,
    /// Registration generation of an object (unique per registration, 0 = gone).
    pub gen: fn(kind: u32, id: u32) -> u64,
}

static OPS: AtomicUsize = AtomicUsize::new(0);

/// Register the table (last registration wins).
pub fn set_ops(ops: &'static Ops) {
    OPS.store(ops as *const Ops as usize, Ordering::Release);
    crate::sysfs_ev::emit(crate::sysfs_ev::THERMAL);
}

pub fn ops() -> Option<&'static Ops> {
    let p = OPS.load(Ordering::Acquire);
    if p == 0 { None } else { Some(unsafe { &*(p as *const Ops) }) }
}
