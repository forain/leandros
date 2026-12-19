//! Pure text helpers of the thermal core (host-testable).

/// Parse an unsigned decimal.
pub fn parse_u32(s: &str) -> Option<u32> { if s.is_empty() || !s.bytes().all(|c| c.is_ascii_digit()) { None } else { s.parse().ok() } }

/// Parse a signed decimal (the `emul_temp` write).
pub fn parse_i32(s: &str) -> Option<i32> { s.trim().parse().ok() }

/// `temp3_crit_alarm` -> (channel 2, "crit_alarm"); channel numbers are 1-based in sysfs.
pub fn parse_temp_attr(name: &str) -> Option<(u32, &str)> {
    let rest = name.strip_prefix("temp")?;
    let (n, suffix) = rest.split_once('_')?;
    let n = parse_u32(n)?;
    if n == 0 { return None; }
    Some((n - 1, suffix))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn attrs() {
        assert_eq!(parse_temp_attr("temp1_input"), Some((0, "input")));
        assert_eq!(parse_temp_attr("temp12_crit_alarm"), Some((11, "crit_alarm")));
        assert_eq!(parse_temp_attr("temp0_input"), None);
        assert_eq!(parse_temp_attr("name"), None);
        assert_eq!(parse_i32("-5\n"), Some(-5));
        assert_eq!(parse_u32("x"), None);
    }
}
