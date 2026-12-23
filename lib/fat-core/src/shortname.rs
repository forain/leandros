//! Name rules for new entries: what may be stored, and the 8.3 name (alias) a FAT entry gets.
use crate::error::{Error, Result};
use crate::fat::decode_short;
use crate::name::{fold, utf16_to_cp437};

/// Longest name in UTF-16 units, both formats.
pub const NAME_MAX: usize = 255;

/// May `name` be stored? Trailing dots were removed by the caller.
pub fn check(name: &[u16], exfat: bool) -> Result<()> {
    if name.is_empty() {
        return Err(Error::NotFound);
    }
    if name.len() > NAME_MAX {
        return Err(Error::NameTooLong);
    }
    let bad = |c: &u16| *c < 0x20 || (*c < 0x80 && b"\"*/:<>?\\|".contains(&(*c as u8)));
    if name.iter().any(bad) || !crate::name::utf16_well_formed(name) {
        return Err(Error::BadName);
    }
    if !exfat && name.last() == Some(&(b' ' as u16)) {
        return Err(Error::BadName);
    }
    Ok(())
}

/// One character as it is stored in an 8.3 name (upper case, code page 437), if it can be there.
fn short_char(c: u16) -> Option<u8> {
    let b = utf16_to_cp437(fold(c))?;
    match b {
        b'A'..=b'Z' | b'0'..=b'9' | 0x80..=0xff => Some(b),
        _ if b"$%'-_@~`!(){}^#&".contains(&b) => Some(b),
        _ => None,
    }
}

/// The 8.3 entry name of a new file.
pub struct Short {
    pub name: [u8; 11],
    /// The lower-case bits of entry byte 12.
    pub nt: u8,
    /// The 8.3 name alone does not say the whole name: long-name slots are needed.
    pub long: bool,
}

fn finish(mut n: [u8; 11]) -> [u8; 11] {
    // 0xE5 marks a deleted entry, 0x05 stands for it
    if n[0] == 0xe5 {
        n[0] = 0x05;
    }
    n
}

/// Find the 8.3 name of `name`. `used` tells whether the directory has an entry of that 8.3 name already. `case_bits`: a name
/// whose base or extension is all lower case may do without long-name slots (`shortname=winnt`).
pub fn make(name: &[u16], case_bits: bool, used: &mut dyn FnMut(&[u8; 11]) -> bool) -> Result<Short> {
    // The extension begins at the last dot that has something other than dots before it.
    let lead = name.iter().take_while(|c| **c == b'.' as u16).count();
    let dot = name.iter().rposition(|c| *c == b'.' as u16).filter(|d| *d >= lead && *d > 0);
    let (base, ext) = match dot {
        Some(d) => (name.get(..d).unwrap_or(&[]), name.get(d + 1..).unwrap_or(&[])),
        None => (name, &[][..]),
    };
    let mut out = [b' '; 11];
    let mut lossy = false;
    let mut fill = |src: &[u16], dst: &mut [u8]| -> usize {
        let mut n = 0;
        for &c in src {
            if c == b' ' as u16 || c == b'.' as u16 {
                lossy = true;
                continue;
            }
            let Some(d) = dst.get_mut(n) else {
                lossy = true;
                break;
            };
            *d = short_char(c).unwrap_or_else(|| {
                lossy = true;
                b'_'
            });
            n += 1;
        }
        n
    };
    let (b, e) = out.split_at_mut(8);
    let mut blen = fill(base, b);
    fill(ext, e);
    if blen == 0 {
        // only dots and spaces before the extension
        out[0] = b'_';
        blen = 1;
        lossy = true;
    }
    if !lossy {
        let short = finish(out);
        let mut nt = 0;
        if case_bits {
            let lower = |s: &[u16]| s.iter().any(|c| (b'a' as u16..=b'z' as u16).contains(c)) && !s.iter().any(|c| (b'A' as u16..=b'Z' as u16).contains(c));
            nt = if lower(base) { 0x08 } else { 0 } | if lower(ext) { 0x10 } else { 0 };
        }
        // the name as every reader shows it from the 8.3 entry alone
        let long = decode_short(&short, nt) != name;
        if !used(&short) {
            return Ok(Short { name: short, nt: if long { 0 } else { nt }, long });
        }
        if !long {
            return Err(Error::Exists);
        }
    }
    // Numeric tail: the first six characters and ~1 .. ~9, then two characters, four digits of a hash and ~1 .. ~9.
    let tail = |keep: usize, mid: Option<u16>, d: u8| -> [u8; 11] {
        let mut n = out;
        let mut i = keep.min(blen);
        let mut push = |c: u8| {
            if let Some(x) = n.get_mut(i).filter(|_| i < 8) {
                *x = c;
            }
            i += 1;
        };
        if let Some(h) = mid {
            for s in [12, 8, 4, 0] {
                push(b"0123456789ABCDEF"[(h >> s & 15) as usize]);
            }
        }
        push(b'~');
        push(b'0' + d);
        n[i.min(8)..8].fill(b' ');
        finish(n)
    };
    for d in 1..=9 {
        let n = tail(6, None, d);
        if !used(&n) {
            return Ok(Short { name: n, nt: 0, long: true });
        }
    }
    let mut h = 0u16;
    for c in name {
        h = h.rotate_left(5) ^ h >> 3 ^ *c;
    }
    for k in 0..=u16::MAX {
        for d in 1..=9 {
            let n = tail(2, Some(h.wrapping_add(k)), d);
            if !used(&n) {
                return Ok(Short { name: n, nt: 0, long: true });
            }
        }
    }
    Err(Error::NoSpace)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::name::str_to_utf16;
    use alloc::string::String;
    use alloc::vec::Vec;

    fn mk(n: &str, bits: bool, taken: &[&[u8; 11]]) -> (String, u8, bool) {
        let s = make(&str_to_utf16(n), bits, &mut |x| taken.contains(&x)).unwrap();
        (s.name.iter().map(|b| *b as char).collect(), s.nt, s.long)
    }
    #[test]
    fn names() {
        assert_eq!(mk("README.TXT", false, &[]), ("README  TXT".into(), 0, false));
        assert_eq!(mk("readme.txt", false, &[]), ("README  TXT".into(), 0, true));
        assert_eq!(mk("readme.txt", true, &[]), ("README  TXT".into(), 0x18, false));
        assert_eq!(mk("Readme.txt", true, &[]), ("README  TXT".into(), 0, true));
        assert_eq!(mk("readme.txt", false, &[b"README  TXT"]).0, "README~1TXT");
        // a name that is its own 8.3 name exists then
        assert_eq!(make(&str_to_utf16("readme.txt"), true, &mut |_| true).err(), Some(Error::Exists));
        assert_eq!(mk("long file name.text", false, &[]), ("LONGFI~1TEX".into(), 0, true));
        assert_eq!(mk("long file name.text", false, &[b"LONGFI~1TEX", b"LONGFI~2TEX"]).0, "LONGFI~3TEX");
        assert_eq!(mk("a.b.c", false, &[]).0, "AB~1    C  ");
        assert_eq!(mk(".profile", false, &[]).0, "PROFIL~1   ");
        assert_eq!(mk("a+b", false, &[]).0, "A_B~1      ");
        assert_eq!(mk("日本", false, &[]).0, "__~1       ");
        assert_eq!(mk("σ", false, &[]).2, true);
        let all: Vec<[u8; 11]> = (1..=9).map(|d| { let mut n = *b"LONGFI~1TEX"; n[7] = b'0' + d; n }).collect();
        let s = make(&str_to_utf16("long file name.text"), false, &mut |x| all.contains(x)).unwrap();
        assert!(s.name.starts_with(b"LO") && &s.name[6..] == b"~1TEX", "{:?}", s.name);
    }
    #[test]
    fn rules() {
        let c = |s: &str, x| check(&str_to_utf16(s), x);
        assert_eq!(c("a:b", true), Err(Error::BadName));
        assert_eq!(c("a\n", false), Err(Error::BadName));
        assert_eq!(c("a ", false), Err(Error::BadName));
        assert_eq!(c("a ", true), Ok(()));
        assert_eq!(c(&"x".repeat(255), false), Ok(()));
        assert_eq!(c(&"x".repeat(256), false), Err(Error::NameTooLong));
        assert_eq!(check(&[0xd800], true), Err(Error::BadName));
    }
}
