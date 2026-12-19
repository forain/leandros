//! k10temp register decode (AMD Zen/Zen 2/3/4/5 Tctl and CCD temperatures), pure functions only.
//! Mirrors Linux `drivers/hwmon/k10temp.c`; host-tested in `drivers/k10temp-tests`.
//! All temperatures are millidegrees Celsius.

/// SMN address of the reported temperature control register (`ZEN_REPORTED_TEMP_CTRL_BASE`).
pub const ZEN_REPORTED_TEMP_CTRL_BASE: u32 = 0x0005_9800;
/// Range select (bit 19): the reading is 49 C above the true Tctl scale.
pub const ZEN_RANGE_SEL: u32 = 1 << 19;
/// TJ_SEL, bits 17:16; 0b11 is the same -49 C window as `ZEN_RANGE_SEL`.
pub const ZEN_TJ_SEL_MASK: u32 = 0x3 << 16;
pub const ZEN_TEMP_OFFSET_MC: i32 = 49_000;
/// CCD temperature registers: bit 11 valid, bits 10:0 the reading.
pub const ZEN_CCD_TEMP_VALID: u32 = 1 << 11;
pub const ZEN_CCD_TEMP_MASK: u32 = 0x7ff;
/// Highest CCD index probed (Linux probes 0..8).
pub const MAX_CCD: usize = 8;
/// `temp1_max` of Tctl, as Linux reports it.
pub const TCTL_MAX_MC: i64 = 70_000;
/// hwmon channel numbering as Linux: temp1 Tctl, temp2 Tdie (absent on Zen 4), temp3.. Tccd1..
pub const CHAN_TCTL: u32 = 0;
pub const CHAN_CCD0: u32 = 2;

/// CPUID.1:EAX to (family, model) with the extended fields folded in.
pub fn family_model(eax: u32) -> (u32, u32) {
    let base = (eax >> 8) & 0xf;
    let fam = if base == 0xf { base + ((eax >> 20) & 0xff) } else { base };
    let mut model = (eax >> 4) & 0xf;
    if base == 0xf || base == 0x6 { model |= ((eax >> 16) & 0xf) << 4; }
    (fam, model)
}

/// Tctl offset of the first Zen parts whose Tctl runs above the die temperature (Linux `k10temp_zen_ids`
/// style table, keyed on the CPUID brand string). Zen 4 (7950X) has none.
pub fn tctl_offset_mc(brand: &str) -> i32 {
    const T: &[(&str, i32)] = &[
        ("AMD Ryzen 5 1600X", 20_000),
        ("AMD Ryzen 7 1700X", 20_000),
        ("AMD Ryzen 7 1800X", 20_000),
        ("AMD Ryzen 7 2700X", 10_000),
        ("AMD Ryzen Threadripper 19", 27_000),
        ("AMD Ryzen Threadripper 29", 27_000),
    ];
    for (p, off) in T { if brand.starts_with(p) { return *off; } }
    0
}

/// Offset of the first CCD temperature register from `ZEN_REPORTED_TEMP_CTRL_BASE` for this part.
pub fn ccd_offset(family: u32, model: u32) -> u32 {
    match family {
        0x19 => match model {
            0x10..=0x1f | 0x40..=0x4f | 0x60..=0x7f | 0xa0..=0xaf => 0x308,
            _ => 0x154,
        },
        0x1a => 0x308,
        _ => 0x154,
    }
}

/// SMN address of CCD `x`'s temperature register.
pub fn ccd_addr(ccd_offset: u32, x: usize) -> u32 { ZEN_REPORTED_TEMP_CTRL_BASE + ccd_offset + 4 * x as u32 }

/// Tctl from the reported-temperature register; `offset_mc` is `tctl_offset_mc` of the part.
pub fn decode_tctl(v: u32, offset_mc: i32) -> i32 {
    let mut t = (v >> 21) as i32 * 125;
    if v & ZEN_RANGE_SEL != 0 || v & ZEN_TJ_SEL_MASK == ZEN_TJ_SEL_MASK { t -= ZEN_TEMP_OFFSET_MC; }
    t - offset_mc
}

/// A CCD register: `None` when the valid bit is clear.
pub fn decode_ccd(v: u32) -> Option<i32> {
    if v & ZEN_CCD_TEMP_VALID == 0 { return None; }
    Some((v & ZEN_CCD_TEMP_MASK) as i32 * 125 - ZEN_TEMP_OFFSET_MC)
}

/// Channel count needed to cover the valid CCDs in `valid_mask` (bit x = CCD x).
pub fn nchan(valid_mask: u32) -> u32 {
    if valid_mask == 0 { 1 } else { CHAN_CCD0 + 32 - valid_mask.leading_zeros() }
}

/// CCD index of channel `chan`, or `None` for Tctl / Tdie / out of range.
pub fn chan_ccd(chan: u32) -> Option<usize> {
    if chan >= CHAN_CCD0 && ((chan - CHAN_CCD0) as usize) < MAX_CCD { Some((chan - CHAN_CCD0) as usize) } else { None }
}

/// PCI ids this driver binds (vendor, device): Raphael DF function 3. 17h/19h ids are added as tested.
pub const DEVICES: &[(u16, u16)] = &[(0x1022, 0x14e3)];
