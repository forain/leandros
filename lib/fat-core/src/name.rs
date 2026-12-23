//! Names: code page 437 for 8.3 names, UTF-16 helpers, simple case folding.
use alloc::string::String;

/// Code page 437, 0x80..=0xFF.
static CP437_HI: [char; 128] = [
    'Ç', 'ü', 'é', 'â', 'ä', 'à', 'å', 'ç', 'ê', 'ë', 'è', 'ï', 'î', 'ì', 'Ä', 'Å',
    'É', 'æ', 'Æ', 'ô', 'ö', 'ò', 'û', 'ù', 'ÿ', 'Ö', 'Ü', '¢', '£', '¥', '₧', 'ƒ',
    'á', 'í', 'ó', 'ú', 'ñ', 'Ñ', 'ª', 'º', '¿', '⌐', '¬', '½', '¼', '¡', '«', '»',
    '░', '▒', '▓', '│', '┤', '╡', '╢', '╖', '╕', '╣', '║', '╗', '╝', '╜', '╛', '┐',
    '└', '┴', '┬', '├', '─', '┼', '╞', '╟', '╚', '╔', '╩', '╦', '╠', '═', '╬', '╧',
    '╨', '╤', '╥', '╙', '╘', '╒', '╓', '╫', '╪', '┘', '┌', '█', '▄', '▌', '▐', '▀',
    'α', 'ß', 'Γ', 'π', 'Σ', 'σ', 'µ', 'τ', 'Φ', 'Θ', 'Ω', 'δ', '∞', 'φ', 'ε', '∩',
    '≡', '±', '≥', '≤', '⌠', '⌡', '÷', '≈', '°', '∙', '·', '√', 'ⁿ', '²', '■', '\u{a0}',
];

/// One 8.3 byte to a UTF-16 unit (all of cp437 is in the BMP).
pub fn cp437_to_utf16(b: u8) -> u16 {
    if b < 0x80 {
        b as u16
    } else {
        CP437_HI.get((b - 0x80) as usize).map(|c| *c as u32 as u16).unwrap_or(0xfffd)
    }
}

/// The code page 437 byte of a UTF-16 unit, if it has one.
pub fn utf16_to_cp437(c: u16) -> Option<u8> {
    if c < 0x80 {
        return Some(c as u8);
    }
    CP437_HI.iter().position(|h| *h as u32 == c as u32).map(|i| i as u8 + 0x80)
}

/// UTF-16 to UTF-8, an unpaired surrogate becoming U+FFFD.
pub fn utf16_lossy(u: &[u16]) -> String {
    char::decode_utf16(u.iter().copied()).map(|r| r.unwrap_or('\u{fffd}')).collect()
}

/// True when every surrogate is part of a valid pair.
pub fn utf16_well_formed(u: &[u16]) -> bool {
    char::decode_utf16(u.iter().copied()).all(|r| r.is_ok())
}

pub fn str_to_utf16(s: &str) -> alloc::vec::Vec<u16> {
    s.encode_utf16().collect()
}

/// Simple one-to-one upper-casing of a BMP unit (the built-in table: used by FAT lookup and as the exFAT fallback).
pub fn fold(c: u16) -> u16 {
    if c < 0x80 {
        return if (b'a' as u16..=b'z' as u16).contains(&c) { c - 32 } else { c };
    }
    let ch = match char::from_u32(c as u32) {
        Some(ch) => ch,
        None => return c,
    };
    let mut up = ch.to_uppercase();
    match (up.next(), up.next()) {
        (Some(u), None) if (u as u32) <= 0xffff => u as u32 as u16,
        _ => c,
    }
}

/// Case-insensitive equality under `fold`.
pub fn names_equal_fold(a: &[u16], b: &[u16]) -> bool {
    a.len() == b.len() && a.iter().zip(b.iter()).all(|(x, y)| x == y || fold(*x) == fold(*y))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn cp437() {
        assert_eq!(cp437_to_utf16(b'A'), 0x41);
        assert_eq!(cp437_to_utf16(0x80), 0xc7);
        assert_eq!(cp437_to_utf16(0xe1), 0xdf);
        assert_eq!(cp437_to_utf16(0xff), 0xa0);
    }
    #[test]
    fn folding() {
        assert!(names_equal_fold(&str_to_utf16("héllo"), &str_to_utf16("HÉLLO")));
        assert!(!names_equal_fold(&str_to_utf16("a"), &str_to_utf16("ab")));
        assert_eq!(fold(0xd800), 0xd800);
    }
}
