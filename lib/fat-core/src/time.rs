//! FAT and exFAT timestamps. Values are local time as stored; invalid fields are clamped, never an error.

/// A decoded stamp. `local_secs` is the stored wall-clock time counted as if it were UTC (1980..2107).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct FatTime {
    pub local_secs: i64,
    pub nsec: u32,
    /// exFAT only: the stored UTC offset in minutes when its "valid" bit is set.
    pub offset_min: Option<i32>,
}

impl FatTime {
    /// Seconds since the Unix epoch in UTC, using the stored offset when there is one, else `default_offset_min`
    /// (minutes east of UTC).
    pub fn unix_utc(&self, default_offset_min: i32) -> i64 {
        let off = self.offset_min.unwrap_or(default_offset_min) as i64;
        self.local_secs - off * 60
    }
}

fn is_leap(y: i64) -> bool {
    (y % 4 == 0 && y % 100 != 0) || y % 400 == 0
}
fn month_len(y: i64, m: i64) -> i64 {
    match m {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        _ => {
            if is_leap(y) {
                29
            } else {
                28
            }
        }
    }
}
/// Days since 1970-01-01 of a civil date (proleptic Gregorian).
pub fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146097 + doe - 719468
}

fn compose(date: u16, time: u16) -> i64 {
    let year = 1980 + ((date >> 9) & 0x7f) as i64;
    let month = (((date >> 5) & 0xf) as i64).clamp(1, 12);
    let day = ((date & 0x1f) as i64).clamp(1, month_len(year, month));
    let hour = (((time >> 11) & 0x1f) as i64).min(23);
    let min = (((time >> 5) & 0x3f) as i64).min(59);
    let sec = (((time & 0x1f) as i64) * 2).min(58);
    days_from_civil(year, month, day) * 86400 + hour * 3600 + min * 60 + sec
}

fn add_cs(local: i64, cs: u8) -> (i64, u32) {
    let cs = cs.min(199) as i64;
    (local + cs / 100, ((cs % 100) as u32) * 10_000_000)
}

/// FAT directory entry stamp: `date`/`time` words, `cs` = 10 ms units (0..=199, creation time only).
pub fn fat_time(date: u16, time: u16, cs: u8) -> FatTime {
    let (local_secs, nsec) = add_cs(compose(date, time), cs);
    FatTime { local_secs, nsec, offset_min: None }
}

/// exFAT stamp: 32-bit value (time in the low half, date in the high half), 10 ms units, UTC offset byte
/// (bit 7 = valid, bits 0-6 = signed count of 15-minute steps).
pub fn exfat_time(ts: u32, cs: u8, tz: u8) -> FatTime {
    let (local_secs, nsec) = add_cs(compose((ts >> 16) as u16, ts as u16), cs);
    let offset_min = if tz & 0x80 != 0 {
        let v = (tz & 0x7f) as i32;
        let v = if v >= 64 { v - 128 } else { v };
        Some(v * 15)
    } else {
        None
    };
    FatTime { local_secs, nsec, offset_min }
}

/// Civil date (year, month, day) of a day count since 1970-01-01.
pub fn civil_from_days(z: i64) -> (i64, i64, i64) {
    let z = z + 719468;
    let era = z.div_euclid(146097);
    let doe = z.rem_euclid(146097);
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (yoe + era * 400 + if m <= 2 { 1 } else { 0 }, m, doy - (153 * mp + 2) / 5 + 1)
}

/// 1980-01-01 00:00:00 and 2107-12-31 23:59:58, the range the formats can store.
const MIN_SECS: i64 = 315_532_800;
const MAX_SECS: i64 = 4_354_819_198;

/// Local wall-clock time as (date word, time word, 10 ms units 0..=199); times outside 1980..2107 are clamped.
pub fn encode(local_secs: i64, nsec: u32) -> (u16, u16, u8) {
    let (t, nsec) = if local_secs < MIN_SECS {
        (MIN_SECS, 0)
    } else if local_secs > MAX_SECS + 1 {
        (MAX_SECS + 1, 990_000_000)
    } else {
        (local_secs, nsec.min(999_999_999))
    };
    let (y, m, d) = civil_from_days(t.div_euclid(86400));
    let s = t.rem_euclid(86400);
    let date = ((y - 1980) << 9 | m << 5 | d) as u16;
    let time = ((s / 3600) << 11 | (s / 60 % 60) << 5 | (s % 60) / 2) as u16;
    (date, time, ((s % 2) * 100) as u8 + (nsec / 10_000_000) as u8)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn epoch() {
        assert_eq!(days_from_civil(1970, 1, 1), 0);
        assert_eq!(days_from_civil(2000, 3, 1), 11017);
        // 1980-01-01 00:00:00
        assert_eq!(fat_time((0 << 9) | (1 << 5) | 1, 0, 0).local_secs, 315532800);
        // 2107-12-31 23:59:58
        let d = (127 << 9) | (12 << 5) | 31;
        let t = (23 << 11) | (59 << 5) | 29;
        assert_eq!(fat_time(d, t, 0).local_secs, 4354819198);
    }
    #[test]
    fn clamps() {
        // date 0 (month 0, day 0), hour 31, min 63, sec 31
        let t = fat_time(0, 0xffff, 255);
        assert!(t.local_secs > 0);
        assert_eq!(t.nsec, 990_000_000);
    }
    #[test]
    fn tz() {
        let t = exfat_time(((1 << 25) | (1 << 21) | (1 << 16)) as u32, 0, 0x80 | 4);
        assert_eq!(t.offset_min, Some(60));
        let t = exfat_time(0, 0, 0x80 | 0x7c);
        assert_eq!(t.offset_min, Some(-60));
        assert_eq!(exfat_time(0, 0, 0x04).offset_min, None);
    }
    #[test]
    fn encode_is_the_inverse() {
        for t in [MIN_SECS, 951_782_399, 951_782_400, 1_709_164_800, 1_766_500_001, 2_000_000_003, MAX_SECS, MAX_SECS + 1] {
            let (d, h, cs) = encode(t, 250_000_000);
            assert_eq!(fat_time(d, h, cs), FatTime { local_secs: t, nsec: 250_000_000, offset_min: None });
        }
        assert_eq!(encode(0, 5), encode(MIN_SECS, 0));
        assert_eq!(encode(i64::MAX, 0), encode(MAX_SECS + 1, 990_000_000));
    }
}
