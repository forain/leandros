//! ACPI thermal zone decode (Linux `drivers/acpi/thermal.c`, lane acpitz, orch/designs/lapthermal.md 3.3).
//! Pure functions, no kernel dependency: the `acpi_thermal` module (`modules/acpi-thermal`) `#[path]`-includes this
//! file, and `cargo test -p drivers --lib thermal` covers it on the host. ACPI reports tenths of Kelvin.

/// Trip kinds, the `KTrip::kind` values (critical, hot, passive, active).
pub const T_CRIT: u8 = 0;
pub const T_HOT: u8 = 1;
pub const T_PSV: u8 = 2;
pub const T_ACT: u8 = 3;
pub const MAX_TRIPS: usize = 12;
/// Trip methods in Linux sysfs order: `_CRT`, `_HOT`, `_PSV`, `_AC0`..`_AC8`.
pub const TRIP_METHODS: [([u8; 4], u8); MAX_TRIPS] = [
    (*b"_CRT", T_CRIT), (*b"_HOT", T_HOT), (*b"_PSV", T_PSV),
    (*b"_AC0", T_ACT), (*b"_AC1", T_ACT), (*b"_AC2", T_ACT), (*b"_AC3", T_ACT), (*b"_AC4", T_ACT),
    (*b"_AC5", T_ACT), (*b"_AC6", T_ACT), (*b"_AC7", T_ACT), (*b"_AC8", T_ACT),
];

/// Upper bound for a believable trip point (firmware garbage must not create a shutdown trip).
pub const TRIP_MAX_MC: i32 = 150_000;

/// `m°C = (dK - 2732) * 100` (Linux `deci_kelvin_to_millicelsius_with_offset`, offset 2732).
pub fn dk_to_mc(dk: u64) -> i32 { ((dk as i64 - 2732) * 100).clamp(i32::MIN as i64, i32::MAX as i64) as i32 }

/// `_TMP` value to m°C: 0, all-ones and anything above 0xffff dK (65 000 °C) are "no reading".
pub fn temp_from_dk(dk: u64) -> Option<i32> {
    if dk == 0 || dk > 0xffff { return None; }
    Some(dk_to_mc(dk))
}

/// A trip value to m°C: valid only for 0 < T <= 150 °C.
pub fn trip_from_dk(dk: u64) -> Option<i32> {
    if dk == 0 || dk > 0xffff { return None; }
    let mc = dk_to_mc(dk);
    if mc > 0 && mc <= TRIP_MAX_MC { Some(mc) } else { None }
}

/// `_TZP` (tenths of seconds) to a polling period in ms; 0 = the core default (notifications drive the zone).
pub fn poll_ms_from_tzp(tzp: u64) -> u32 { (tzp.min(36000) * 100) as u32 }

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Trip { pub kind: u8, pub temp_mc: i32 }

/// Result of one trip scan: the trips in Linux order and the bitmask (bit i = `TRIP_METHODS[i]`) of methods that
/// returned a value that was rejected (so the caller can log it once).
pub struct Scan { pub trips: [Trip; MAX_TRIPS], pub n: usize, pub ignored: u16 }

/// Evaluate every trip method through `eval` (`None` = the method does not exist or failed).
pub fn scan_trips(mut eval: impl FnMut(&[u8; 4]) -> Option<u64>) -> Scan {
    let mut s = Scan { trips: [Trip::default(); MAX_TRIPS], n: 0, ignored: 0 };
    for (i, (name, kind)) in TRIP_METHODS.iter().enumerate() {
        let Some(dk) = eval(name) else { continue };
        match trip_from_dk(dk) {
            Some(mc) => { s.trips[s.n] = Trip { kind: *kind, temp_mc: mc }; s.n += 1; }
            None => s.ignored |= 1 << i,
        }
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decode() {
        assert_eq!(dk_to_mc(3010), 27_800);
        assert_eq!(temp_from_dk(3182), Some(45_000));
        assert_eq!(temp_from_dk(0), None);
        assert_eq!(temp_from_dk(0xffff_ffff), None);
        assert_eq!(temp_from_dk(2732), Some(0));
        assert_eq!(trip_from_dk(3732), Some(100_000));
        assert_eq!(trip_from_dk(4232), Some(150_000));
        assert_eq!(trip_from_dk(4233), None);
        assert_eq!(trip_from_dk(2732), None); // 0 C is not a trip
        assert_eq!(trip_from_dk(0), None);
        assert_eq!(trip_from_dk(100), None); // below absolute zero offset
    }

    #[test]
    fn trips_in_linux_order() {
        let s = scan_trips(|n| match n { b"_PSV" => Some(3632), b"_CRT" => Some(3732), b"_AC1" => Some(3532), b"_AC0" => Some(0), b"_HOT" => Some(0xffff_ffff), _ => None });
        assert_eq!(s.n, 3);
        assert_eq!(s.trips[0], Trip { kind: T_CRIT, temp_mc: 100_000 });
        assert_eq!(s.trips[1], Trip { kind: T_PSV, temp_mc: 90_000 });
        assert_eq!(s.trips[2], Trip { kind: T_ACT, temp_mc: 80_000 });
        assert_eq!(s.ignored, (1 << 1) | (1 << 3)); // _HOT and _AC0 rejected
    }

    #[test]
    fn poll() {
        assert_eq!(poll_ms_from_tzp(0), 0);
        assert_eq!(poll_ms_from_tzp(50), 5000);
    }
}
