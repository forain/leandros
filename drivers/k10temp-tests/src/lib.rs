//! Host tests: `k10temp_hw.rs` included verbatim; expected values follow Linux `k10temp.c`.
#[path = "../../src/hwmon/k10temp_hw.rs"]
pub mod hw;

#[cfg(test)]
mod tests {
    use super::hw::*;

    #[test]
    fn family_model_7950x() {
        // Ryzen 9 7950X, CPUID.1:EAX = 0x00A60F12: family 19h, model 61h, stepping 2.
        assert_eq!(family_model(0x00A6_0F12), (0x19, 0x61));
        // Intel 8350U (family 6, model 8E): the extended model is folded in too.
        assert_eq!(family_model(0x000806EA), (0x6, 0x8e));
        // Zen 5 (1ah): 0x00B40F40 -> family 1a, model 44
        assert_eq!(family_model(0x00B4_0F40), (0x1a, 0x44));
    }

    #[test]
    fn tctl_plain_and_range_select() {
        // 40.000 C: raw (320 << 21)? 40000/125 = 320.
        assert_eq!(decode_tctl(320 << 21, 0), 40_000);
        // Range select set: -49 C. 90 C raw reading -> 41 C.
        assert_eq!(decode_tctl((720 << 21) | ZEN_RANGE_SEL, 0), 41_000);
        // TJ_SEL == 3 does the same; TJ_SEL == 1 or 2 does not.
        assert_eq!(decode_tctl((720 << 21) | (3 << 16), 0), 41_000);
        assert_eq!(decode_tctl((720 << 21) | (1 << 16), 0), 90_000);
        assert_eq!(decode_tctl((720 << 21) | (2 << 16), 0), 90_000);
    }

    #[test]
    fn tctl_offsets() {
        assert_eq!(tctl_offset_mc("AMD Ryzen 7 1800X Eight-Core Processor"), 20_000);
        assert_eq!(tctl_offset_mc("AMD Ryzen 5 1600X Six-Core Processor"), 20_000);
        assert_eq!(tctl_offset_mc("AMD Ryzen 7 2700X Eight-Core Processor"), 10_000);
        assert_eq!(tctl_offset_mc("AMD Ryzen Threadripper 1950X 16-Core Processor"), 27_000);
        assert_eq!(tctl_offset_mc("AMD Ryzen Threadripper 2990WX 32-Core Processor"), 27_000);
        // Zen 4: no offset, so no Tdie channel and Tctl == the reported value.
        assert_eq!(tctl_offset_mc("AMD Ryzen 9 7950X 16-Core Processor"), 0);
        assert_eq!(tctl_offset_mc(""), 0);
        // An offset part: Tctl 60 C, Tdie 40 C.
        assert_eq!(decode_tctl(480 << 21, 20_000), 40_000);
    }

    #[test]
    fn ccd_offsets_and_addresses() {
        assert_eq!(ccd_offset(0x19, 0x61), 0x308); // 7950X
        assert_eq!(ccd_offset(0x19, 0x60), 0x308);
        assert_eq!(ccd_offset(0x19, 0x7f), 0x308);
        assert_eq!(ccd_offset(0x19, 0x11), 0x308); // Genoa
        assert_eq!(ccd_offset(0x19, 0x21), 0x154); // Vermeer
        assert_eq!(ccd_offset(0x17, 0x71), 0x154);
        assert_eq!(ccd_addr(0x308, 0), 0x0005_9b08);
        assert_eq!(ccd_addr(0x308, 1), 0x0005_9b0c);
        assert_eq!(ccd_addr(0x154, 0), 0x0005_9954);
        assert_eq!(ccd_addr(0x154, 7), 0x0005_9970);
    }

    #[test]
    fn ccd_decode() {
        // Valid, 55 C: (55+49)*1000/125 = 832.
        assert_eq!(decode_ccd(ZEN_CCD_TEMP_VALID | 832), Some(55_000));
        // Valid bit clear: no reading, whatever the low bits say.
        assert_eq!(decode_ccd(832), None);
        assert_eq!(decode_ccd(0), None);
        // Valid, raw 0: -49 C, as Linux.
        assert_eq!(decode_ccd(ZEN_CCD_TEMP_VALID), Some(-49_000));
        // Bits above the mask are ignored.
        assert_eq!(decode_ccd(0xffff_f800 | ZEN_CCD_TEMP_VALID | 832), Some(55_000));
    }

    #[test]
    fn channels() {
        // 7950X: CCD0 and CCD1 valid -> temp1 Tctl, temp2 absent, temp3 Tccd1, temp4 Tccd2.
        assert_eq!(nchan(0b11), 4);
        assert_eq!(nchan(0b1), 3);
        assert_eq!(nchan(0), 1);
        assert_eq!(nchan(1 << 7), 10);
        assert_eq!(chan_ccd(CHAN_TCTL), None);
        assert_eq!(chan_ccd(1), None);
        assert_eq!(chan_ccd(2), Some(0));
        assert_eq!(chan_ccd(3), Some(1));
        assert_eq!(chan_ccd(9), Some(7));
        assert_eq!(chan_ccd(10), None);
    }
}
