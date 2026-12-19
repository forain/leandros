//! thermal_sim: a hardware-free thermal provider for tests (CONFIG_THERMAL_SIM, default n; lane thermcore).
//! One zone `thermal-sim` (critical 95 C, passive 80 C, 40 C plus a slow 2 C triangle wave so cache
//! effects are visible) and one hwmon chip `simtemp` (two channels `Sim A` / `Sim B`, with crit).
//! Everything a hardware provider does, through the same `KTzOps` / `KHwmonOps` tables.
use core::sync::atomic::{AtomicI32, Ordering};
use kmod_abi::thermal::*;

use crate::kenv;

static ZONE: AtomicI32 = AtomicI32::new(-1);
static CHIP: AtomicI32 = AtomicI32::new(-1);

const CRIT_MC: i32 = 95_000;
const PASSIVE_MC: i32 = 80_000;

/// 40 C + a triangle wave of amplitude 2 C and period 60 s, as a pure function of the clock (ms).
pub fn wave_mc(ms: u64) -> i32 {
    let p = (ms % 60_000) as i32; // 0..60000
    let tri = if p < 30_000 { p } else { 60_000 - p }; // 0..30000..0
    40_000 + tri / 15 // 0..2000
}

extern "C" fn get_temp(_ctx: usize, out: *mut i32) -> i32 {
    unsafe { out.write(wave_mc(kenv::sched::monotonic_ns() / 1_000_000)); }
    0
}

/// Critical trip of the zone: 95 C, or `thermal_sim.crit=<m degC>` (test knob: 0 / garbage must be ignored by the policy).
fn crit_mc() -> i32 {
    kenv::cmdline().split_ascii_whitespace().filter_map(|t| t.strip_prefix("thermal_sim.crit="))
        .last().and_then(|v| v.parse::<i32>().ok()).unwrap_or(CRIT_MC)
}

extern "C" fn get_trips(_ctx: usize, out: *mut KTrip, cap: u32) -> i32 {
    let t = [KTrip { kind: TRIP_CRITICAL, temp_mc: crit_mc(), hyst_mc: 0 }, KTrip { kind: TRIP_PASSIVE, temp_mc: PASSIVE_MC, hyst_mc: 2000 }];
    let n = t.len().min(cap as usize);
    for (i, x) in t.iter().take(n).enumerate() { unsafe { out.add(i).write(*x); } }
    n as i32
}

extern "C" fn hw_attrs(_ctx: usize, _chan: u32) -> u32 { HW_INPUT | HW_LABEL | HW_CRIT }

extern "C" fn hw_read(_ctx: usize, chan: u32, attr: u32, out: *mut i64) -> i32 {
    let v = match (chan, attr) {
        (0, HW_INPUT) => wave_mc(kenv::sched::monotonic_ns() / 1_000_000) as i64,
        (1, HW_INPUT) => 45_000,
        (_, HW_CRIT) => CRIT_MC as i64,
        _ => return -22,
    };
    unsafe { out.write(v); }
    0
}

extern "C" fn hw_label(_ctx: usize, chan: u32, buf: *mut u8, cap: usize) -> usize {
    let s: &[u8] = if chan == 0 { b"Sim A" } else { b"Sim B" };
    let n = s.len().min(cap);
    unsafe { core::ptr::copy_nonoverlapping(s.as_ptr(), buf, n); }
    n
}

/// Register the zone and the chip. 0, or -errno (-19 without a thermal core).
pub fn init() -> i32 {
    let z = kenv::thermal::zone_register(&KTzOps {
        size: core::mem::size_of::<KTzOps>() as u32, ctx: 0, type_name: pad("thermal-sim"), flags: 0, poll_ms: 0, get_temp, get_trips,
    });
    if z < 0 { return z; }
    let c = kenv::thermal::hwmon_register(&KHwmonOps {
        size: core::mem::size_of::<KHwmonOps>() as u32, ctx: 0, name: pad("simtemp"), parent: PARENT_VIRTUAL, parent_id: [0; 24],
        nchan: 2, attrs: hw_attrs, read: hw_read, label: hw_label,
    });
    if c < 0 { kenv::thermal::zone_unregister(z as u32); return c; }
    ZONE.store(z, Ordering::Release);
    CHIP.store(c, Ordering::Release);
    kenv::serial_raw("[thermal_sim] registered zone + hwmon simtemp\n");
    0
}

/// Unregister both (module `exit`).
pub fn exit() {
    let z = ZONE.swap(-1, Ordering::AcqRel);
    let c = CHIP.swap(-1, Ordering::AcqRel);
    if z >= 0 { kenv::thermal::zone_unregister(z as u32); }
    if c >= 0 { kenv::thermal::hwmon_unregister(c as u32); }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn wave() {
        assert_eq!(wave_mc(0), 40_000);
        assert_eq!(wave_mc(30_000), 42_000);
        assert_eq!(wave_mc(60_000), 40_000);
    }
}
