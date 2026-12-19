//! Host tests for the PCH thermal register decode, included verbatim from the kernel source.
#[path = "../../src/thermal/pch_hw.rs"]
pub mod pch_hw;

#[cfg(test)]
mod tests {
    use super::pch_hw::*;

    #[test]
    fn decode_known_values() {
        assert_eq!(decode(0), -50_000);
        assert_eq!(decode(100), 0);
        assert_eq!(decode(170), 35_000);
        assert_eq!(decode(0x1ff), 205_500);
        // bits above 8:0 are ignored
        assert_eq!(decode(0xfe00 | 170), 35_000);
    }

    #[test]
    fn enable_plan_cases() {
        assert_eq!(enable_plan(TSEL_ETS), Enable::Already);
        assert_eq!(enable_plan(TSEL_ETS | TSEL_PLDB), Enable::Already);
        assert_eq!(enable_plan(TSEL_PLDB), Enable::Locked);
        assert_eq!(enable_plan(0), Enable::Write(TSEL_ETS));
        assert_eq!(enable_plan(0x2), Enable::Write(0x3));
    }

    #[test]
    fn trips_critical_and_hot() {
        // CTT 0x1a0 = 416 -> 158 C: out of range, dropped
        assert_eq!(trips(0x1a0, 0, 0), [None, None]);
        // CTT 350 -> 125 C; PHL 300 -> 100 C, enabled
        assert_eq!(trips(350, 300, 1), [Some((0, 125_000)), Some((1, 100_000))]);
        // PHL ignored when disabled; CTT zero means no critical trip
        assert_eq!(trips(0, 300, 0), [None, None]);
        assert_eq!(trips(350, 300, 0), [Some((0, 125_000)), None]);
    }

    #[test]
    fn id_table() {
        assert_eq!(zone_name(0x9d31), Some("pch_skylake"));
        assert_eq!(zone_name(0xa131), Some("pch_skylake"));
        assert_eq!(zone_name(0x9ca4), Some("pch_wildcat_point"));
        assert_eq!(zone_name(0x1234), None);
        assert_eq!(DEVICES.len(), 9);
    }

    #[test]
    fn all_ones_and_saturated_reads_are_invalid() {
        assert!(!valid_raw(0xffff));
        assert!(!valid_raw(0x01ff));
        assert!(valid_raw(0x00c8) && valid_raw(0));
    }
}
