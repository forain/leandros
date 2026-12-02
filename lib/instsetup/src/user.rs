use std::fmt;

/// Names that may never be chosen (system accounts and groups).
pub const RESERVED_NAMES: &[&str] = &[
    "root", "bin", "daemon", "adm", "lp", "sync", "shutdown", "halt", "mail", "news", "uucp",
    "operator", "man", "postmaster", "cron", "ftp", "at", "games", "guest", "nobody", "nogroup",
    "sshd", "cosmic-greeter", "wheel", "audio", "video", "input", "netdev", "bluetooth", "tty",
    "users", "kvm", "disk",
];

/// Why a username was refused. `message()` is the text the GUI shows live.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UserErr {
    Empty,
    /// First character is not a lowercase ASCII letter or `_`.
    BadStart,
    /// A later character is not `a-z 0-9 - _`.
    BadChar,
    /// More than 32 bytes.
    TooLong,
    /// In `RESERVED_NAMES`.
    Reserved,
    /// Already present in the target's passwd/group (`taken`).
    Taken,
}

impl UserErr {
    pub fn message(&self) -> &'static str {
        match self {
            UserErr::Empty => "Required",
            UserErr::BadStart => "Start with a lowercase letter or _",
            UserErr::BadChar => "Use only a\u{2013}z, 0\u{2013}9, - and _",
            UserErr::TooLong => "At most 32 characters",
            UserErr::Reserved => "This is a system account name",
            UserErr::Taken => "This name is already in use",
        }
    }
}

impl fmt::Display for UserErr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.message())
    }
}
impl std::error::Error for UserErr {}

/// `[a-z_][a-z0-9_-]{0,31}`, not reserved, not in `taken`.
/// Check order: Empty, BadStart, TooLong, BadChar, Reserved, Taken.
/// (Length before charset so a long all-valid name reports TooLong; a long name
/// with a bad char reports TooLong too, which is the first thing to fix.)
pub fn validate_username(name: &str, taken: &[&str]) -> Result<(), UserErr> {
    let b = name.as_bytes();
    let Some(&first) = b.first() else { return Err(UserErr::Empty) };
    if !(first.is_ascii_lowercase() || first == b'_') {
        return Err(UserErr::BadStart);
    }
    if b.len() > 32 {
        return Err(UserErr::TooLong);
    }
    if !b.iter().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == b'_' || *c == b'-') {
        return Err(UserErr::BadChar);
    }
    if RESERVED_NAMES.contains(&name) {
        return Err(UserErr::Reserved);
    }
    if taken.contains(&name) {
        return Err(UserErr::Taken);
    }
    Ok(())
}

/// GECOS-safe: no `:` `,` newline/CR/NUL (or other control chars), at most 128 bytes.
/// Empty is allowed (GECOS then defaults to the username).
pub fn validate_full_name(s: &str) -> Result<(), String> {
    if s.len() > 128 {
        return Err("Full name is longer than 128 bytes".into());
    }
    if let Some(c) = s.chars().find(|c| matches!(c, ':' | ',') || c.is_control()) {
        return Err(format!("Full name must not contain {:?}", c));
    }
    Ok(())
}

fn transliterate(c: char, out: &mut String) {
    match c {
        'a'..='z' | '0'..='9' | '_' | '-' => out.push(c),
        'A'..='Z' => out.push(c.to_ascii_lowercase()),
        '\u{e0}'..='\u{e5}' | '\u{100}'..='\u{105}' | '\u{1ce}' | '\u{1cd}' => out.push('a'),
        '\u{c0}'..='\u{c5}' => out.push('a'),
        '\u{e6}' | '\u{c6}' => out.push_str("ae"),
        '\u{e7}' | '\u{c7}' | '\u{106}'..='\u{10d}' => out.push('c'),
        '\u{10e}'..='\u{111}' | '\u{f0}' | '\u{d0}' => out.push('d'),
        '\u{e8}'..='\u{eb}' | '\u{c8}'..='\u{cb}' | '\u{112}'..='\u{11b}' => out.push('e'),
        '\u{11c}'..='\u{123}' => out.push('g'),
        '\u{124}'..='\u{127}' => out.push('h'),
        '\u{ec}'..='\u{ef}' | '\u{cc}'..='\u{cf}' | '\u{128}'..='\u{131}' => out.push('i'),
        '\u{134}' | '\u{135}' => out.push('j'),
        '\u{136}' | '\u{137}' => out.push('k'),
        '\u{139}'..='\u{142}' => out.push('l'),
        '\u{f1}' | '\u{d1}' | '\u{143}'..='\u{14b}' => out.push('n'),
        '\u{f2}'..='\u{f6}' | '\u{d2}'..='\u{d6}' | '\u{f8}' | '\u{d8}' | '\u{14c}'..='\u{151}' => {
            out.push('o')
        }
        '\u{153}' | '\u{152}' => out.push_str("oe"),
        '\u{154}'..='\u{159}' => out.push('r'),
        '\u{15a}'..='\u{161}' => out.push('s'),
        '\u{df}' | '\u{1e9e}' => out.push_str("ss"),
        '\u{162}'..='\u{167}' => out.push('t'),
        '\u{f9}'..='\u{fc}' | '\u{d9}'..='\u{dc}' | '\u{168}'..='\u{173}' => out.push('u'),
        '\u{174}' | '\u{175}' => out.push('w'),
        '\u{fd}' | '\u{ff}' | '\u{dd}' | '\u{176}'..='\u{178}' => out.push('y'),
        '\u{179}'..='\u{17e}' => out.push('z'),
        '\u{fe}' | '\u{de}' => out.push_str("th"),
        _ => {}
    }
}

/// Full name -> suggested username: first whitespace-separated word,
/// transliterated, lowercased, invalid characters dropped, cut to 32.
/// A result that is empty or does not start with `[a-z_]` after cleaning
/// (e.g. only digits, CJK) falls back to `"leandro"`. Leading digits and `-`
/// are stripped first ("2pac" -> "pac").
pub fn derive_username(full_name: &str) -> String {
    let word = full_name.split_whitespace().next().unwrap_or("");
    let mut s = String::new();
    for c in word.chars() {
        transliterate(c, &mut s);
    }
    let s = s.trim_start_matches(|c: char| !(c.is_ascii_lowercase() || c == '_'));
    let mut s: String = s.chars().take(32).collect();
    while s.ends_with('-') {
        s.pop();
    }
    if s.is_empty() || validate_username(&s, &[]).is_err() {
        // Reserved result ("Root Smith") also falls back.
        return "leandro".into();
    }
    s
}

/// Accept only `$6$[rounds=N$]salt$hash`: SHA-512 crypt, salt 1..=16 and hash 86
/// chars of `[./0-9A-Za-z]`. Nothing else may reach /etc/shadow.
pub fn validate_crypt_hash(h: &str) -> Result<(), String> {
    let rest = h.strip_prefix("$6$").ok_or("password hash must be SHA-512 crypt ($6$...)")?;
    let mut parts = rest.split('$');
    let mut salt = parts.next().unwrap_or("");
    let mut next = parts.next();
    if let Some(r) = salt.strip_prefix("rounds=") {
        match r.parse::<u32>() {
            Ok(n) if (1000..=999_999_999).contains(&n) && !r.starts_with('0') => {}
            _ => return Err("password hash has an invalid rounds value".into()),
        }
        salt = next.ok_or("password hash is truncated")?;
        next = parts.next();
    }
    let hash = next.ok_or("password hash is truncated")?;
    if parts.next().is_some() {
        return Err("password hash has too many fields".into());
    }
    let ok = |s: &str| s.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'.' || c == b'/');
    if salt.is_empty() || salt.len() > 16 || !ok(salt) {
        return Err("password hash has an invalid salt".into());
    }
    if hash.len() != 86 || !ok(hash) {
        return Err("password hash has an invalid digest".into());
    }
    Ok(())
}
