//! Intel PCH thermal sensor (Sunrise Point-LP 8086:9d31 and relatives): register layout and decode.
//! Pure functions, no I/O (host-tested in drivers/pch-thermal-tests). Linux reference:
//! drivers/thermal/intel/intel_pch_thermal.c. All temperatures are millidegrees Celsius.

/// Register offsets in BAR0 (WPT/SKL layout).
pub const TEMP: usize = 0x00; // u16, bits 8:0 = TSR
pub const TSC: usize = 0x04; // u8, bit 0 CPDE (catastrophic power-down enable)
pub const TSEL: usize = 0x08; // u8, bit 0 ETS (enable), bit 7 PLDB (policy lock down)
pub const CTT: usize = 0x10; // u16, catastrophic trip, bits 8:0
pub const PHL: usize = 0x60; // u16, PCH-hot level, bits 8:0
pub const PHLC: usize = 0x62; // u8, bit 0 enable

pub const TSEL_ETS: u8 = 1;
pub const TSEL_PLDB: u8 = 0x80;
pub const TSC_CPDE: u8 = 1;
pub const PHLC_EN: u8 = 1;
pub const TEMP_MASK: u16 = 0x1ff;

/// Linux `intel_pch_thermal` board table: PCI device id -> zone type name. Vendor is 8086.
pub const DEVICES: [(u16, &str); 9] = [
    (0x9ca4, "pch_wildcat_point"),
    (0x9d31, "pch_skylake"),
    (0xa131, "pch_skylake"),
    (0x9df9, "pch_cannonlake"),
    (0xa379, "pch_cannonlake"),
    (0x02f9, "pch_cometlake"),
    (0x06f9, "pch_cometlake"),
    (0xa1b1, "pch_lewisburg"),
    (0x8d24, "pch_wellsburg"),
];

pub fn zone_name(device: u16) -> Option<&'static str> {
    DEVICES.iter().find(|d| d.0 == device).map(|d| d.1)
}

/// `m°C = (raw & 0x1ff) * 500 - 50000` (half-degree steps, offset -50 C).
pub fn decode(raw: u16) -> i32 { (raw & TEMP_MASK) as i32 * 500 - 50_000 }

/// False for a read that cannot be a temperature: all-ones (master abort, device in D3 or gone) or TSR saturated.
pub fn valid_raw(raw: u16) -> bool { raw != 0xffff && raw & TEMP_MASK != TEMP_MASK }

/// Outcome of the BIOS-state check at init (Linux `pch_wpt_init`).
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub enum Enable {
    /// ETS already set by the BIOS: use as is.
    Already,
    /// ETS clear and the policy lock is off: write `TSEL | ETS`.
    Write(u8),
    /// ETS clear and PLDB set: the sensor cannot be enabled (-ENODEV).
    Locked,
}

pub fn enable_plan(tsel: u8) -> Enable {
    if tsel & TSEL_ETS != 0 { Enable::Already }
    else if tsel & TSEL_PLDB != 0 { Enable::Locked }
    else { Enable::Write(tsel | TSEL_ETS) }
}

/// Trip list as (kind, temp_mc): critical = CTT when nonzero, hot = PHL when PHLC enables it.
/// Trips outside 0 < T <= 150 C are dropped (firmware garbage must not create a shutdown trip).
pub fn trips(ctt: u16, phl: u16, phlc: u8) -> [Option<(u8, i32)>; 2] {
    let ok = |t: i32| t > 0 && t <= 150_000;
    let mut o = [None, None];
    if ctt & TEMP_MASK != 0 { let t = decode(ctt); if ok(t) { o[0] = Some((0u8, t)); } }
    if phlc & PHLC_EN != 0 { let t = decode(phl); if ok(t) { o[1] = Some((1u8, t)); } }
    o
}
