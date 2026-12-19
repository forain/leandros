//! coretemp register decode (Intel DTS), pure functions with host tests.
//! Linux `drivers/hwmon/coretemp.c`, `drivers/thermal/intel/intel_tcc.c`.

pub const MSR_THERM_STATUS: u32 = 0x19C;
pub const MSR_TEMPERATURE_TARGET: u32 = 0x1A2;
pub const MSR_PKG_THERM_STATUS: u32 = 0x1B1;

/// TjMax assumed when MSR 0x1A2 is unreadable or reports 0 (Linux coretemp default).
pub const DEFAULT_TJMAX_C: u32 = 100;

/// `IA32_TEMPERATURE_TARGET`: TjMax in degrees C (bits 23:16), 100 when 0.
pub fn tjmax_c(target: u64) -> u32 {
    let t = ((target >> 16) & 0xff) as u32;
    if t == 0 { DEFAULT_TJMAX_C } else { t }
}

/// `tempN_max` in mC: `(TjMax - bits 15:8) * 1000` (Linux `get_ttarget`).
pub fn ttarget_mc(target: u64, tjmax_c: u32) -> i32 {
    let off = ((target >> 8) & 0xff) as u32;
    (tjmax_c.saturating_sub(off) as i32) * 1000
}

/// Temperature in mC from a therm-status MSR; `None` when the reading-valid bit (31) is clear.
pub fn temp_mc(status: u64, tjmax_c: u32) -> Option<i32> {
    if status & (1 << 31) == 0 { return None; }
    let dr = ((status >> 16) & 0x7f) as i32;
    Some((tjmax_c as i32 - dr) * 1000)
}

/// Critical-temperature log bit (5): `tempN_crit_alarm`.
pub fn crit_alarm(status: u64) -> bool { status & (1 << 5) != 0 }

/// Core id of an APIC id: shift out the SMT level (CPUID.0BH subleaf 0 EAX[4:0]).
pub fn core_of(apic_id: u32, smt_shift: u32) -> u32 { apic_id >> smt_shift.min(31) }

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tjmax_decode() {
        assert_eq!(tjmax_c(0x0064_0000), 100);
        assert_eq!(tjmax_c(0), 100);
        assert_eq!(tjmax_c(0x0069_0000), 105);
        assert_eq!(ttarget_mc(0x0064_0000, 100), 100_000);
        assert_eq!(ttarget_mc(0x0064_0a00, 100), 90_000);
        assert_eq!(ttarget_mc(0x0064_ff00, 100), 0);
    }

    #[test]
    fn status_decode() {
        assert_eq!(temp_mc(0x8838_0000, 100), Some(44_000));
        assert_eq!(temp_mc(0x0038_0000, 100), None);
        assert_eq!(temp_mc(0x8000_0000, 100), Some(100_000));
        assert!(!crit_alarm(0x8838_0000));
        assert!(crit_alarm(0x8838_0020));
    }

    #[test]
    fn core_numbering() {
        // Kaby Lake-R 8350U: APIC ids 0..7, SMT shift 1 -> cores 0..3.
        assert_eq!((0..8).map(|a| core_of(a, 1)).collect::<alloc_free::V>().0, [0, 0, 1, 1, 2, 2, 3, 3]);
        assert_eq!(core_of(5, 0), 5);
    }

    mod alloc_free {
        pub struct V(pub [u32; 8]);
        impl core::iter::FromIterator<u32> for V {
            fn from_iter<I: IntoIterator<Item = u32>>(it: I) -> V {
                let mut v = [0; 8];
                for (i, x) in it.into_iter().enumerate() { v[i] = x; }
                V(v)
            }
        }
    }
}
