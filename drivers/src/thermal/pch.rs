//! `intel_pch_thermal`: PCH thermal sensor as a thermal zone (Linux `pch_skylake` etc.).
//! One source for the built-in (`CONFIG_INTEL_PCH_THERMAL=y`, `kenv` = kernel crates) and the loadable module
//! (modules/intel-pch-thermal, `kenv` over kmod-kapi). The only register write is `TSEL |= ETS` when the BIOS
//! left the sensor disabled and unlocked. Design: orch/designs/lapthermal.md section 3.2.
use alloc::string::String;
use core::fmt::Write;
use kmod_abi::thermal::{pad, KTrip, KTzOps, TRIP_CRITICAL, TRIP_HOT};
use spin::Mutex;

use super::pch_hw as hw;
use crate::kenv::{self, mm, pci, thermal as kth};

struct State { mmio: usize, zone: i32 }
static STATE: Mutex<Option<State>> = Mutex::new(None);

fn rd8(base: usize, off: usize) -> u8 { unsafe { core::ptr::read_volatile((base + off) as *const u8) } }
fn rd16(base: usize, off: usize) -> u16 { unsafe { core::ptr::read_volatile((base + off) as *const u16) } }
fn wr8(base: usize, off: usize, v: u8) { unsafe { core::ptr::write_volatile((base + off) as *mut u8, v) } }

fn log(s: &str) { let mut l = String::from("intel_pch_thermal: "); l.push_str(s); l.push('\n'); kenv::serial_raw(&l); }

extern "C" fn get_temp(ctx: usize, out: *mut i32) -> i32 {
    let raw = rd16(ctx, hw::TEMP);
    if !hw::valid_raw(raw) { return -11; } // EAGAIN: never feed an all-ones read to the critical-trip policy
    unsafe { *out = hw::decode(raw); }
    0
}

extern "C" fn get_trips(ctx: usize, out: *mut KTrip, cap: u32) -> i32 {
    let t = hw::trips(rd16(ctx, hw::CTT), rd16(ctx, hw::PHL), rd8(ctx, hw::PHLC));
    let mut n = 0u32;
    for (kind, mc) in t.iter().flatten() {
        if n >= cap { break; }
        let k = if *kind == 0 { TRIP_CRITICAL } else { TRIP_HOT };
        unsafe { *out.add(n as usize) = KTrip { kind: k, temp_mc: *mc, hyst_mc: 0 }; }
        n += 1;
    }
    n as i32
}

/// Probe and register. 0 on success or -errno (-19: no supported device, as in QEMU).
pub fn init() -> i32 {
    let mut st = STATE.lock();
    if st.is_some() { return -16; }
    let Some((dev, name)) = hw::DEVICES.iter().find_map(|d| pci::find_device(0x8086, d.0).map(|p| (p, d.1))) else { return -19 };
    let f = dev.function();
    // Memory decoding must be on before the BAR is touched.
    let cmd = f.read16(0x04);
    if cmd & 0x2 == 0 { f.write16(0x04, cmd | 0x2); }
    let Some((va, _size)) = f.map_bar(0, mm::kva::CacheMode::Uncached) else { log("BAR0 not mappable"); return -19 };
    let tsel = rd8(va, hw::TSEL);
    match hw::enable_plan(tsel) {
        hw::Enable::Already => {}
        hw::Enable::Locked => { log("sensor disabled and locked by the BIOS"); return -19; }
        hw::Enable::Write(v) => { wr8(va, hw::TSEL, v); log("sensor enabled by the driver"); }
    }
    let ops = KTzOps {
        size: core::mem::size_of::<KTzOps>() as u32, ctx: va, type_name: pad(name), flags: 0, poll_ms: 0,
        get_temp, get_trips,
    };
    let id = kth::zone_register(&ops);
    if id < 0 { log("no thermal core (zone_register failed)"); return id; }
    let ctt = rd16(va, hw::CTT);
    let cpde = rd8(va, hw::TSC) & hw::TSC_CPDE != 0;
    let mut l = String::new();
    let _ = write!(l, "{} zone {}: {} mC, crit {} mC (power-down {}), hot {}", name, id, hw::decode(rd16(va, hw::TEMP)),
        if ctt & hw::TEMP_MASK != 0 { hw::decode(ctt) } else { 0 }, if cpde { "armed" } else { "off" },
        if rd8(va, hw::PHLC) & hw::PHLC_EN != 0 { hw::decode(rd16(va, hw::PHL)) } else { 0 });
    log(&l);
    *st = Some(State { mmio: va, zone: id });
    0
}

/// Unregister the zone (module unload).
pub fn exit() {
    if let Some(s) = STATE.lock().take() { let _ = kth::zone_unregister(s.zone as u32); }
}

/// S3 may clear ETS: re-enable it on resume (phase PCI/late) and let the core re-read the trips.
pub fn resume() {
    let st = STATE.lock();
    let Some(s) = st.as_ref() else { return };
    if let hw::Enable::Write(v) = hw::enable_plan(rd8(s.mmio, hw::TSEL)) { wr8(s.mmio, hw::TSEL, v); }
    kth::trips_changed(s.zone as u32);
}
