use std::io::Read;
use std::path::Path;

/// Accept a zone name like `Europe/Berlin`, `UTC`, `Etc/GMT+5` only if it is a
/// TZif file inside `zoneinfo`. Refuses empty/absolute names, `..`, dot
/// components, the `posix/` and `right/` trees, and any odd characters.
pub fn validate_timezone(zoneinfo: &Path, z: &str) -> Result<(), String> {
    if z.is_empty() {
        return Err("time zone is empty".into());
    }
    if z.len() > 64 {
        return Err("time zone name is too long".into());
    }
    if z.starts_with('/') || z.ends_with('/') {
        return Err("time zone must be a relative name like Europe/Berlin".into());
    }
    if !z.bytes().all(|c| c.is_ascii_alphanumeric() || matches!(c, b'/' | b'_' | b'-' | b'+')) {
        return Err("time zone contains invalid characters".into());
    }
    let mut comps = z.split('/');
    if comps.clone().any(|c| c.is_empty() || c.starts_with('.')) {
        return Err("time zone contains an invalid path component".into());
    }
    if matches!(comps.next(), Some("posix") | Some("right")) {
        return Err("posix/ and right/ zone names are not allowed".into());
    }
    let p = zoneinfo.join(z);
    let md = std::fs::metadata(&p).map_err(|_| format!("unknown time zone {z}"))?;
    if !md.is_file() {
        return Err(format!("{z} is not a time zone"));
    }
    let mut magic = [0u8; 4];
    std::fs::File::open(&p)
        .and_then(|mut f| f.read_exact(&mut magic))
        .map_err(|_| format!("cannot read time zone {z}"))?;
    if &magic != b"TZif" {
        return Err(format!("{z} is not a TZif time zone file"));
    }
    Ok(())
}

/// One `zone1970.tab` line joined with `iso3166.tab` names. The `UTC` row has
/// no countries.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ZoneRow {
    /// ISO 3166 codes, in file order (first = most populous per zone1970.tab).
    pub countries: Vec<String>,
    /// Country names, same order as `countries` (code itself if unknown).
    pub country_names: Vec<String>,
    /// e.g. `Europe/Berlin`.
    pub zone: String,
    /// ISO 6709 coordinates as in the file, e.g. `+5230+01322`.
    pub coordinates: String,
    /// Free text, may be empty.
    pub comment: String,
}

impl ZoneRow {
    /// `America/Argentina/Buenos_Aires` -> `Buenos Aires`.
    pub fn city(&self) -> String {
        self.zone.rsplit('/').next().unwrap_or(&self.zone).replace('_', " ")
    }
}

/// Parse zone1970.tab + iso3166.tab (comment lines `#` skipped). Order is the
/// file order, with the `UTC` row appended last. Malformed lines are skipped.
pub fn zone_index(zone1970: &str, iso3166: &str) -> Vec<ZoneRow> {
    let names: Vec<(&str, &str)> = iso3166
        .lines()
        .filter(|l| !l.starts_with('#') && !l.trim().is_empty())
        .filter_map(|l| l.split_once('\t'))
        .collect();
    let mut out = Vec::new();
    for l in zone1970.lines() {
        if l.starts_with('#') || l.trim().is_empty() {
            continue;
        }
        let f: Vec<&str> = l.split('\t').collect();
        if f.len() < 3 || f[0].is_empty() || f[2].is_empty() {
            continue;
        }
        let countries: Vec<String> = f[0].split(',').map(|s| s.to_string()).collect();
        let country_names = countries
            .iter()
            .map(|c| names.iter().find(|(k, _)| k == c).map(|(_, v)| v.to_string()).unwrap_or_else(|| c.clone()))
            .collect();
        out.push(ZoneRow {
            countries,
            country_names,
            zone: f[2].to_string(),
            coordinates: f[1].to_string(),
            comment: f.get(3).unwrap_or(&"").to_string(),
        });
    }
    if !out.iter().any(|r| r.zone == "UTC") {
        out.push(ZoneRow {
            countries: vec![],
            country_names: vec![],
            zone: "UTC".into(),
            coordinates: String::new(),
            comment: "Coordinated Universal Time".into(),
        });
    }
    out
}

/// Zones of an ISO 3166 country (case-insensitive code), in index order.
pub fn suggested_zones<'a>(index: &'a [ZoneRow], country: &str) -> Vec<&'a ZoneRow> {
    index.iter().filter(|r| r.countries.iter().any(|c| c.eq_ignore_ascii_case(country))).collect()
}
