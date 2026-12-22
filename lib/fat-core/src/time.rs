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
}
