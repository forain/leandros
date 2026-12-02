//! Keyboard page: pick a layout (applied live), choose a variant, test typing.
use super::note;
use crate::Message;
use crate::setup;
use cosmic::iced::Length;
use cosmic::{Element, theme, widget};
use instsetup::{Keymap, XkbCatalog, parse_evdev_lst};

/// Layouts shown when the search is empty.
pub const COMMON: [&str; 12] = ["us", "gb", "de", "fr", "es", "it", "pt", "br", "ru", "pl", "nl", "se"];
const EVDEV_LST: &str = "/usr/share/X11/xkb/rules/evdev.lst";
/// Used only when the image carries no evdev.lst (development hosts).
const FALLBACK_LST: &str = "! layout\n  us              English (US)\n  gb              English (UK)\n  de              German\n  fr              French\n  es              Spanish\n  it              Italian\n  pt              Portuguese\n  br              Portuguese (Brazil)\n  ru              Russian\n  pl              Polish\n  nl              Dutch\n  se              Swedish\n\n! variant\n  nodeadkeys      de: German (no dead keys)\n  dvorak          us: English (Dvorak)\n  intl            us: English (US, intl., with dead keys)\n  mac             us: English (Macintosh)\n  azerty          fr: French (AZERTY)\n  oss             fr: French (alt.)\n";

pub struct Keyboard {
    pub cat: XkbCatalog,
    pub query: String,
    pub sel: Keymap,
    pub test: String,
    /// The user picked a layout on this page (else `sel` is the detected live layout).
    pub touched: bool,
    pub variant_codes: Vec<String>,
    pub variant_labels: Vec<String>,
    pub search_id: widget::Id,
    pub test_id: widget::Id,
}

fn fold(s: &str) -> String {
    s.to_lowercase()
}

impl Keyboard {
    pub fn load() -> Self {
        let mut cat = std::fs::read_to_string(EVDEV_LST).map(|t| parse_evdev_lst(&t)).unwrap_or_default();
        if cat.layouts.is_empty() {
            cat = parse_evdev_lst(FALLBACK_LST);
        }
        let mut sel = setup::detect_keymap();
        if !cat.contains(&sel) {
            sel = if cat.layout(&sel.layout).is_some() { Keymap { layout: sel.layout, variant: String::new() } } else { Keymap { layout: "us".into(), variant: String::new() } };
        }
        let mut k = Keyboard {
            cat,
            query: String::new(),
            sel,
            test: String::new(),
            touched: false,
            variant_codes: vec![],
            variant_labels: vec![],
            search_id: widget::Id::unique(),
            test_id: widget::Id::unique(),
        };
        k.refresh_variants();
        k
    }

    pub fn refresh_variants(&mut self) {
        self.variant_codes = vec![String::new()];
        self.variant_labels = vec!["Default".into()];
        let ldesc = self.cat.layout(&self.sel.layout).map(|l| l.description.clone()).unwrap_or_default();
        for v in self.cat.variants_of(&self.sel.layout) {
            self.variant_codes.push(v.code.clone());
            let d = v.description.strip_prefix(&ldesc).map(|r| r.trim().trim_start_matches('(').trim_end_matches(')').to_string());
            self.variant_labels.push(match d {
                Some(d) if !d.is_empty() => d,
                _ => v.description.clone(),
            });
        }
    }

    /// Layout codes matching the search (code, layout description, variant descriptions), or the common set.
    pub fn matches(&self) -> Vec<String> {
        let q = fold(self.query.trim());
        if q.is_empty() {
            return COMMON.iter().filter(|c| self.cat.layout(c).is_some()).map(|c| c.to_string()).collect();
        }
        let mut v: Vec<String> = self
            .cat
            .layouts
            .iter()
            .filter(|l| {
                fold(&l.code).contains(&q)
                    || fold(&l.description).contains(&q)
                    || self.cat.variants_of(&l.code).any(|x| fold(&x.description).contains(&q) || fold(&x.code).contains(&q))
            })
            .map(|l| l.code.clone())
            .collect();
        // Exact code or description-prefix first.
        v.sort_by_key(|c| {
            let d = self.cat.layout(c).map(|l| fold(&l.description)).unwrap_or_default();
            if *c == q { 0 } else if d.starts_with(&q) { 1 } else { 2 }
        });
        v.truncate(60);
        v
    }

    pub fn pick(&mut self, code: &str) {
        if self.cat.layout(code).is_none() {
            return;
        }
        self.sel = Keymap { layout: code.into(), variant: String::new() };
        self.touched = true;
        self.refresh_variants();
        self.apply();
    }

    pub fn pick_variant(&mut self, i: usize) {
        if let Some(c) = self.variant_codes.get(i) {
            self.sel.variant = c.clone();
            self.touched = true;
            self.apply();
        }
    }

    fn apply(&self) {
        if let Err(e) = setup::apply_live_keymap(&self.sel) {
            crate::log(&format!("keyboard apply failed: {e}"));
        } else {
            crate::log(&format!("keyboard {}", self.sel.spec()));
        }
    }

    pub fn describe(&self) -> String {
        self.cat.describe(&self.sel)
    }

    pub fn console_line(&self) -> String {
        match self.sel.console() {
            Some(c) => format!("Text console: {c}"),
            None => "Text console: US (no console map for this layout)".into(),
        }
    }

    pub fn view<'a>(&'a self) -> Element<'a, Message> {
        let sp = theme::spacing();
        let mut col = widget::Column::new().spacing(sp.space_s);
        col = col
            .push(widget::text::title1("Welcome to LeandrOS"))
            .push(widget::text::body("Choose your keyboard layout first, so that you can type your password and name correctly. It applies immediately."));
        // The current choice: variant, test field, console map.
        let sel_idx = self.variant_codes.iter().position(|c| *c == self.sel.variant).unwrap_or(0);
        let mut card = widget::Column::new().spacing(sp.space_xs).padding(sp.space_s);
        card = card.push(widget::text::title3(self.describe()));
        if self.variant_labels.len() > 1 {
            card = card.push(
                widget::Row::new()
                    .spacing(sp.space_s)
                    .align_y(cosmic::iced::Alignment::Center)
                    .push(widget::text::body("Variant"))
                    .push(widget::dropdown(&self.variant_labels[..], Some(sel_idx), Message::KbVariant)),
            );
        }
        card = card
            .push(
                widget::text_input("Type here to test your keyboard", &self.test)
                    .id(self.test_id.clone())
                    .on_input(Message::KbTest)
                    .on_submit(|_| Message::Next),
            )
            .push(widget::text::caption(self.console_line()));
        col = col.push(widget::container(card).class(theme::Container::Card).width(Length::Fill));
        col = col.push(
            widget::search_input("Search layouts (name, country, variant)", &self.query)
                .id(self.search_id.clone())
                .on_input(Message::KbSearch)
                .on_submit(|_| Message::Next)
                .on_clear(Message::KbSearch(String::new())),
        );
        let m = self.matches();
        for code in &m {
            let d = self.cat.layout(code).map(|l| l.description.clone()).unwrap_or_default();
            let sel = *code == self.sel.layout;
            let row = widget::Row::new()
                .spacing(sp.space_s)
                .push(widget::text::body(d).width(Length::Fill))
                .push(widget::text::caption(code.clone()));
            col = col.push(
                widget::button::custom(row)
                    .class(if sel { theme::Button::Suggested } else { theme::Button::Standard })
                    .width(Length::Fill)
                    .on_press(Message::KbPick(code.clone())),
            );
        }
        if m.is_empty() {
            col = col.push(note("No layout matches your search.", false));
        } else if self.query.trim().is_empty() {
            col = col.push(widget::text::caption("Common layouts. Search to find others."));
        }
        col.into()
    }
}
