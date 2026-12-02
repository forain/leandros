/// One keyboard layout, `layout[:variant]` (xkb names; variant may be empty).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Keymap {
    pub layout: String,
    pub variant: String,
}

impl Keymap {
    /// Parse `de` or `de:nodeadkeys`. Layout `[a-z0-9_]{1,16}`-ish
    /// (`[a-z][a-z0-9_]*`), variant `[A-Za-z0-9_-]{1,32}` after exactly one `:`.
    /// Syntax only; use `XkbCatalog::contains` to check it exists.
    pub fn parse(s: &str) -> Result<Keymap, String> {
        let (l, v) = match s.split_once(':') {
            Some((l, v)) => (l, v),
            None => (s, ""),
        };
        if l.is_empty() || l.len() > 16 || !l.as_bytes()[0].is_ascii_lowercase()
            || !l.bytes().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'_')
        {
            return Err(format!("invalid keyboard layout {l:?}"));
        }
        if s.contains(':') && v.is_empty() {
            return Err("empty keyboard variant after ':'".into());
        }
        if v.len() > 32 || !v.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_' || c == b'-') {
            return Err(format!("invalid keyboard variant {v:?}"));
        }
        Ok(Keymap { layout: l.into(), variant: v.into() })
    }

    /// Back to `layout` or `layout:variant`.
    pub fn spec(&self) -> String {
        if self.variant.is_empty() { self.layout.clone() } else { format!("{}:{}", self.layout, self.variant) }
    }

    /// Console keymap (`console_keymap`) for this layout.
    pub fn console(&self) -> Option<&'static str> {
        console_keymap(&self.layout, &self.variant)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LayoutInfo {
    pub code: String,
    pub description: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VariantInfo {
    pub code: String,
    pub layout: String,
    /// Text after `layout: `, e.g. `German (no dead keys)`.
    pub description: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct XkbCatalog {
    pub layouts: Vec<LayoutInfo>,
    pub variants: Vec<VariantInfo>,
}

impl XkbCatalog {
    pub fn layout(&self, code: &str) -> Option<&LayoutInfo> {
        self.layouts.iter().find(|l| l.code == code)
    }
    pub fn variants_of<'a>(&'a self, layout: &'a str) -> impl Iterator<Item = &'a VariantInfo> {
        self.variants.iter().filter(move |v| v.layout == layout)
    }
    /// Layout exists and the variant is empty or listed for it.
    pub fn contains(&self, k: &Keymap) -> bool {
        self.layout(&k.layout).is_some()
            && (k.variant.is_empty() || self.variants_of(&k.layout).any(|v| v.code == k.variant))
    }
    /// Human name: `German` or `German (no dead keys)`; falls back to the spec.
    pub fn describe(&self, k: &Keymap) -> String {
        if !k.variant.is_empty() {
            if let Some(v) = self.variants_of(&k.layout).find(|v| v.code == k.variant) {
                return v.description.clone();
            }
        }
        self.layout(&k.layout).map(|l| l.description.clone()).unwrap_or_else(|| k.spec())
    }
}

/// Parse the `! layout` and `! variant` sections of `xkb/rules/evdev.lst`.
/// Other sections are ignored; malformed lines are skipped.
pub fn parse_evdev_lst(text: &str) -> XkbCatalog {
    let mut cat = XkbCatalog::default();
    let mut section = "";
    for line in text.lines() {
        if let Some(s) = line.strip_prefix("! ") {
            section = s.trim();
            continue;
        }
        let t = line.trim();
        if t.is_empty() {
            continue;
        }
        let Some((code, rest)) = t.split_once(char::is_whitespace) else { continue };
        let rest = rest.trim();
        match section {
            "layout" => cat.layouts.push(LayoutInfo { code: code.into(), description: rest.into() }),
            "variant" => {
                if let Some((layout, desc)) = rest.split_once(": ") {
                    cat.variants.push(VariantInfo {
                        code: code.into(),
                        layout: layout.trim().into(),
                        description: desc.trim().into(),
                    });
                }
            }
            _ => {}
        }
    }
    cat
}

/// (layout, variant, console keymap in `/usr/share/bkeymaps`), after systemd's
/// kbd-model-map. Unlisted layout+variant pairs have no console map (`None`):
/// guessing the base layout for an unknown variant would type wrong characters.
const CONSOLE_MAP: &[(&str, &str, &str)] = &[
    ("us", "", "us"),
    ("us", "intl", "us-acentos"),
    ("us", "altgr-intl", "us-acentos"),
    ("us", "dvorak", "dvorak"),
    ("us", "colemak", "colemak"),
    ("gb", "", "uk"),
    ("de", "", "de-latin1"),
    ("de", "nodeadkeys", "de-latin1-nodeadkeys"),
    ("fr", "", "fr"),
    ("fr", "latin9", "fr-latin9"),
    ("es", "", "es"),
    ("it", "", "it"),
    ("pt", "", "pt-latin1"),
    ("br", "", "br-abnt2"),
    ("be", "", "be-latin1"),
    ("nl", "", "nl"),
    ("ch", "", "sg"),
    ("ch", "fr", "fr_CH"),
    ("at", "", "de-latin1"),
    ("se", "", "sv-latin1"),
    ("no", "", "no-latin1"),
    ("dk", "", "dk-latin1"),
    ("fi", "", "fi"),
    ("is", "", "is-latin1"),
    ("ie", "", "ie"),
    ("pl", "", "pl2"),
    ("cz", "", "cz-lat2"),
    ("sk", "", "sk-qwerty"),
    ("hu", "", "hu"),
    ("ro", "", "ro"),
    ("bg", "", "bg_bds-utf8"),
    ("gr", "", "gr"),
    ("ru", "", "ru"),
    ("ua", "", "ua"),
    ("tr", "", "trq"),
    ("il", "", "il"),
    ("jp", "", "jp106"),
    ("latam", "", "la-latin1"),
    ("ca", "fr", "cf"),
];

/// Console keymap name for an xkb layout/variant, if there is one.
pub fn console_keymap(layout: &str, variant: &str) -> Option<&'static str> {
    CONSOLE_MAP.iter().find(|(l, v, _)| *l == layout && *v == variant).map(|(_, _, c)| *c)
}

/// Full cosmic-comp `XkbConfig` RON (rules `evdev`, model `pc104`, repeat
/// 600 ms / 25 Hz as cosmic's defaults, no options).
pub fn xkb_config_ron(k: &Keymap) -> String {
    format!(
        "(\n    rules: \"evdev\",\n    model: \"pc104\",\n    layout: \"{}\",\n    variant: \"{}\",\n    options: None,\n    repeat_delay: 600,\n    repeat_rate: 25,\n)",
        k.layout, k.variant
    )
}

/// `/etc/X11/xorg.conf.d/00-keyboard.conf` as localed writes it (trailing
/// newline; `XkbVariant` omitted when empty).
pub fn x11_keyboard_conf(k: &Keymap) -> String {
    let mut s = String::from(
        "# Written by the LeandrOS installer.\nSection \"InputClass\"\n        Identifier \"system-keyboard\"\n        MatchIsKeyboard \"on\"\n",
    );
    s.push_str(&format!("        Option \"XkbLayout\" \"{}\"\n", k.layout));
    s.push_str("        Option \"XkbModel\" \"pc104\"\n");
    if !k.variant.is_empty() {
        s.push_str(&format!("        Option \"XkbVariant\" \"{}\"\n", k.variant));
    }
    s.push_str("EndSection\n");
    s
}

/// Autologin session command; matches the `Exec=` line of
/// ports/greetd/data/cosmic.desktop (and greetdlogin's FALLBACK_CMD).
pub const AUTOLOGIN_COMMAND: &str = "/bin/sh /bin/start-cosmic-leandros";

/// Return `conf` with its `[initial_session]` section replaced (or added at the
/// end) so `user` is logged in automatically with `AUTOLOGIN_COMMAND`. Other
/// sections and comments are untouched; idempotent. `user` must already be a
/// validated username.
pub fn greetd_autologin(conf: &str, user: &str) -> String {
    let mut out = String::new();
    let mut skipping = false;
    for line in conf.split_inclusive('\n') {
        let t = line.trim();
        if t.starts_with('[') && t.ends_with(']') {
            skipping = t == "[initial_session]";
        }
        if !skipping {
            out.push_str(line);
        }
    }
    out.truncate(out.trim_end_matches('\n').len());
    out.push('\n');
    out.push_str(&format!("\n[initial_session]\ncommand = \"{AUTOLOGIN_COMMAND}\"\nuser = \"{user}\"\n"));
    out
}
