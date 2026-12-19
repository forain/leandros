//! BCM2712 AVS temperature monitor as a thermal-core provider: zone `cpu-thermal` (Linux
//! `bcm2711_thermal`, DT `cpu-thermal`). The SAME source is built into the kernel (`CONFIG_BCM2711_THERMAL=y`,
//! reader = `rpi_misc::soc_millicelsius`, which keeps the firmware fallback) and into `modules/bcm2711-thermal`
//! (`=m`, reader = its own AVS mapping). The fan keeps following `rp1_fan`'s curve; the trips here are informational.
use crate::kenv::thermal as kt;
use core::sync::atomic::{AtomicI32, AtomicUsize, Ordering};
use kmod_abi::thermal::{pad, KTrip, KTzOps, TRIP_ACTIVE, TRIP_CRITICAL};

/// Active trips (the `rp1_hw::FAN_TRIPS_MC` curve) and the DT `cpu_crit` trip, millidegrees.
pub const TRIPS: [KTrip; 5] = [
    KTrip { kind: TRIP_CRITICAL, temp_mc: 110_000, hyst_mc: 0 },
    KTrip { kind: TRIP_ACTIVE, temp_mc: 75_000, hyst_mc: 5_000 },
    KTrip { kind: TRIP_ACTIVE, temp_mc: 67_500, hyst_mc: 5_000 },
    KTrip { kind: TRIP_ACTIVE, temp_mc: 60_000, hyst_mc: 5_000 },
    KTrip { kind: TRIP_ACTIVE, temp_mc: 50_000, hyst_mc: 5_000 },
];

/// Temperature source: millidegrees, or None while the monitor reads invalid.
pub type Reader = fn() -> Option<i32>;
static READER: AtomicUsize = AtomicUsize::new(0);
static ZONE: AtomicI32 = AtomicI32::new(-1);

extern "C" fn get_temp(_ctx: usize, out: *mut i32) -> i32 {
    let r = READER.load(Ordering::Acquire);
    if r == 0 || out.is_null() { return -19; }
    let f: Reader = unsafe { core::mem::transmute(r) };
    match f() {
        Some(t) => { unsafe { *out = t }; 0 }
        None => -11, // -EAGAIN: reading invalid
    }
}

extern "C" fn get_trips(_ctx: usize, out: *mut KTrip, cap: u32) -> i32 {
    let n = TRIPS.len().min(cap as usize);
    for (i, t) in TRIPS[..n].iter().enumerate() { unsafe { out.add(i).write(*t) }; }
    n as i32
}

/// Register the zone with `read` as the temperature source. Returns the zone id or -errno
/// (-19 while no thermal core is up; the temperature API and the fan are unaffected).
pub fn register(read: Reader) -> i32 {
    if ZONE.load(Ordering::Acquire) >= 0 { return -16; }
    READER.store(read as usize, Ordering::Release);
    let ops = KTzOps {
        size: core::mem::size_of::<KTzOps>() as u32,
        ctx: 0,
        type_name: pad("cpu-thermal"),
        flags: 0,
        poll_ms: 0,
        get_temp,
        get_trips,
    };
    let id = kt::zone_register(&ops);
    if id >= 0 { ZONE.store(id, Ordering::Release); } else { READER.store(0, Ordering::Release); }
    id
}

/// Withdraw the zone (module exit).
pub fn unregister() {
    let id = ZONE.swap(-1, Ordering::AcqRel);
    if id >= 0 { kt::zone_unregister(id as u32); }
    READER.store(0, Ordering::Release);
}
