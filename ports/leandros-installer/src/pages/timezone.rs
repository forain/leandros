//! Time zone page: searchable zone list with live offsets and clocks, offline smart default.
use super::note;
use crate::Message;
use cosmic::iced::Length;
use cosmic::{Element, theme, widget};
use instsetup::{ZoneRow, suggested_zones, zone_index};

const ZONEINFO: &str = "/usr/share/zoneinfo";
const MAX_ROWS: usize = 100;

pub struct Row {
    pub zone: String,
    pub city: String,
    pub country: String,
    pub offset_min: i32,
    pub abbr: String,
    pub hhmm: String,
    blob: String,
}

impl Row {
    pub fn offset_text(&self) -> String {
        let (s, m) = (if self.offset_min < 0 { '-' } else { '+' }, self.offset_min.abs());
        format!("UTC{s}{:02}:{:02}", m / 60, m % 60)
    }
    pub fn title(&self) -> String {
        if self.country.is_empty() { self.city.clone() } else { format!("{} \u{2014} {}", self.city, self.country) }
    }
    pub fn subtitle(&self) -> String {
        let a = if self.abbr.is_empty() || self.abbr.starts_with(['+', '-']) { String::new() } else { format!(" \u{b7} {}", self.abbr) };
        format!("{} \u{b7} {}{}", self.zone, self.offset_text(), a)
    }
}

/// Lowercase and strip the common Latin accents so "cote d'ivoire" finds "C\u{f4}te d'Ivoire".
pub fn fold(s: &str) -> String {
    let mut o = String::new();
    for c in s.chars().flat_map(|c| c.to_lowercase()) {
        match c {
            '\u{e1}' | '\u{e0}' | '\u{e2}' | '\u{e4}' | '\u{e3}' | '\u{e5}' => o.push('a'),
            '\u{e9}' | '\u{e8}' | '\u{ea}' | '\u{eb}' => o.push('e'),
            '\u{ed}' | '\u{ec}' | '\u{ee}' | '\u{ef}' => o.push('i'),
            '\u{f3}' | '\u{f2}' | '\u{f4}' | '\u{f6}' | '\u{f5}' | '\u{f8}' => o.push('o'),
            '\u{fa}' | '\u{f9}' | '\u{fb}' | '\u{fc}' => o.push('u'),
            '\u{e7}' | '\u{10d}' => o.push('c'),
            '\u{f1}' => o.push('n'),
            '\u{df}' => o.push_str("ss"),
            '\u{fd}' | '\u{ff}' => o.push('y'),
            '\u{15b}' | '\u{161}' => o.push('s'),
            '\u{17e}' => o.push('z'),
            '\u{142}' => o.push('l'),
            c => o.push(c),
        }
    }
    o
}

/// `+5:30`, `UTC-3`, `gmt+01:00` -> minutes east of UTC. A sign is required.
pub fn offset_query(q: &str) -> Option<i32> {
    let q = q.trim().to_lowercase();
    let q = q.strip_prefix("utc").or_else(|| q.strip_prefix("gmt")).unwrap_or(&q).trim();
    let sign = match q.chars().next()? {
        '+' => 1,
        '-' | '\u{2212}' => -1,
        _ => return None,
    };
    let body = &q[q.chars().next()?.len_utf8()..];
    let (h, m) = match body.split_once(':') {
        Some((h, m)) => (h, m),
        None => (body, "0"),
    };
    let (h, m): (i32, i32) = (h.parse().ok()?, m.parse().ok()?);
    (h <= 14 && m < 60).then_some(sign * (h * 60 + m))
}

fn zone_info(zone: &str, ts: jiff::Timestamp) -> Option<(i32, String, String)> {
    let tz = jiff::tz::TimeZone::get(zone).ok()?;
    let info = tz.to_offset_info(ts);
    let off = info.offset().seconds() / 60;
    let abbr = info.abbreviation().to_string();
    let hhmm = ts.to_zoned(tz).strftime("%H:%M").to_string();
    Some((off, abbr, hhmm))
}

pub struct Tz {
    pub rows: Vec<Row>,
    index: Vec<ZoneRow>,
    pub query: String,
    pub selected: String,
    /// The user clicked a zone (the guess is not recomputed any more).
    pub picked: bool,
    pub suggested: Vec<String>,
    pub search_id: widget::Id,
}

impl Tz {
    pub fn load() -> Self {
        let rd = |n: &str| std::fs::read_to_string(format!("{ZONEINFO}/{n}")).unwrap_or_default();
        let index = zone_index(&rd("zone1970.tab"), &rd("iso3166.tab"));
        let mut t = Tz {
            rows: vec![],
            index,
            query: String::new(),
            selected: "UTC".into(),
            picked: false,
            suggested: vec![],
            search_id: widget::Id::unique(),
        };
        t.refresh(jiff::Timestamp::now());
        t
    }

    /// Recompute offsets and clocks (every minute and on load).
    pub fn refresh(&mut self, ts: jiff::Timestamp) {
        self.rows = self
            .index
            .iter()
            .filter_map(|z| {
                let (off, abbr, hhmm) = zone_info(&z.zone, ts)?;
                let country = z.country_names.first().cloned().unwrap_or_default();
                let mut r = Row { zone: z.zone.clone(), city: z.city(), country, offset_min: off, abbr, hhmm, blob: String::new() };
                r.blob = fold(&format!(
                    "{} {} {} {} {} {} {}",
                    r.city,
                    z.country_names.join(" "),
                    z.countries.join(" "),
                    z.zone,
                    z.zone.replace('_', " "),
                    r.abbr,
                    r.offset_text()
                ));
                Some(r)
            })
            .collect();
        self.rows.sort_by(|a, b| a.offset_min.cmp(&b.offset_min).then_with(|| a.city.cmp(&b.city)));
    }

    pub fn row(&self, zone: &str) -> Option<&Row> {
        self.rows.iter().find(|r| r.zone == zone)
    }

    pub fn search(&self, q: &str) -> Vec<&Row> {
        let f = fold(q.trim());
        if f.is_empty() {
            return self.rows.iter().collect();
        }
        let off = offset_query(q);
        self.rows.iter().filter(|r| r.blob.contains(&f) || off == Some(r.offset_min)).collect()
    }

    /// Offline smart default (design 1): existing install, live zone, keyboard country, else UTC.
    pub fn guess(&mut self, existing: Option<&str>, live: Option<String>, layout: &str) {
        let cc = layout.to_uppercase();
        let mut sug = suggested_zones(&self.index, &cc);
        // Zones whose first (most populous) country is this one come first: DE -> Berlin before Zurich.
        sug.sort_by_key(|z| z.countries.first().map(String::as_str) != Some(cc.as_str()));
        self.suggested = sug.iter().map(|z| z.zone.clone()).collect();
        if self.picked {
            return;
        }
        let ok = |z: &str| self.rows.iter().any(|r| r.zone == z);
        self.selected = existing
            .filter(|z| ok(z))
            .map(str::to_string)
            .or_else(|| live.filter(|z| ok(z)))
            .or_else(|| self.suggested.first().cloned())
            .unwrap_or_else(|| "UTC".into());
    }

    /// Suggested zones minus the current selection (it is already shown under "Selected").
    pub fn suggested_rest(&self) -> Vec<&str> {
        self.suggested.iter().map(String::as_str).filter(|z| *z != self.selected).collect()
    }

    pub fn pick(&mut self, zone: &str) {
        if self.selected != zone || !self.picked {
            self.selected = zone.to_string();
        }
        self.picked = true;
    }

    fn row_button<'a>(&'a self, r: &'a Row) -> Element<'a, Message> {
        let sel = r.zone == self.selected;
        let left = widget::Column::new().push(widget::text::body(r.title())).push(widget::text::caption(r.subtitle())).width(Length::Fill);
        let row = widget::Row::new().spacing(theme::spacing().space_s).align_y(cosmic::iced::Alignment::Center).push(left).push(widget::text::title4(r.hhmm.clone()));
        widget::button::custom(row)
            .class(if sel { theme::Button::Suggested } else { theme::Button::Standard })
            .width(Length::Fill)
            .on_press(Message::TzPick(r.zone.clone()))
            .into()
    }

    pub fn view<'a>(&'a self) -> Element<'a, Message> {
        let sp = theme::spacing();
        let mut col = widget::Column::new().spacing(sp.space_s);
        col = col
            .push(widget::text::title2("Where are you?"))
            .push(widget::text::body("Pick your time zone. The clock shows the local time there."))
            .push(
                widget::search_input("Search by city, country, abbreviation (CET) or offset (+5:30)", &self.query)
                    .id(self.search_id.clone())
                    .on_input(Message::TzSearch)
                    .on_clear(Message::TzSearch(String::new()))
                    .on_submit(|_| Message::Next),
            );
        if let Some(r) = self.row(&self.selected) {
            col = col.push(widget::text::caption("Selected"));
            col = col.push(self.row_button(r));
        } else {
            col = col.push(widget::text::body(format!("Selected: {} (UTC)", self.selected)));
        }
        let q = self.query.trim();
        let rest = self.suggested_rest();
        if q.is_empty() && !rest.is_empty() {
            col = col.push(widget::text::caption("Suggested for your keyboard"));
            for z in rest {
                if let Some(r) = self.row(z) {
                    col = col.push(self.row_button(r));
                }
            }
        }
        let all = self.search(q);
        col = col.push(widget::text::caption(if q.is_empty() { "All time zones".to_string() } else { format!("{} matches", all.len()) }));
        for r in all.iter().take(MAX_ROWS) {
            col = col.push(self.row_button(r));
        }
        if all.is_empty() {
            col = col.push(note("No time zone matches your search.", false));
        } else if all.len() > MAX_ROWS {
            col = col.push(widget::text::caption("Keep typing to narrow the list."));
        }
        col.into()
    }
}
