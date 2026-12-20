//! `modules.alias` parsing (kernel side) and the OF string hash shared with the module macro.
//! Line forms (one per line, malformed lines skipped):
//! ```text
//! pci  <vid|*> <did|*> <name>
//! pci  <vid|*> <did|*> <class6> <mask6> <name>    class match, e.g. pci * * 010802 ffffff nvme
//! usb  <vid|*> <pid|*> <cc> <ss> <pp|*> <name>
//! of   <compatible> <name>                         exact string
//! sdio <vid> <did|*> <name>                        function-1 CIS manfid
//! fs   <type> <name>                               file-system type (mount/fsopen of an unregistered type)
//! char <major> <minor> <name>                      character device (decimal; open of an unclaimed node)
//! devnode <devname> <major> <minor> <mode> <name>  static char node /dev/<devname> made at boot (octal mode; Linux modules.devname)
//! ```
extern crate alloc;
use alloc::string::String;
use alloc::vec::Vec;
use crate::{KmodDevId, BUS_CHAR, BUS_DEVNODE, BUS_FS, BUS_OF, BUS_PCI, BUS_SDIO, BUS_USB};

/// FNV-1a 32-bit, used for the `class` field of OF rows (`.kmod.ofstr` strings).
pub const fn fnv1a32(s: &[u8]) -> u32 {
    let mut h: u32 = 0x811c_9dc5;
    let mut i = 0;
    while i < s.len() { h ^= s[i] as u32; h = h.wrapping_mul(0x0100_0193); i += 1; }
    h
}

/// One parsed alias line. `compat` is set for `of` rows only.
pub struct Alias { pub id: KmodDevId, pub name: String, pub compat: String }

fn hex16(t: &str) -> Option<u16> { u16::from_str_radix(t, 16).ok() }
fn hex32(t: &str) -> Option<u32> { u32::from_str_radix(t, 16).ok() }
fn any16(s: &str) -> Option<u16> { if s == "*" { Some(0xffff) } else { hex16(s) } }
fn any_vid(s: &str) -> Option<u16> { any16(s) }

pub fn valid_name(n: &str) -> bool {
    !n.is_empty() && n.len() <= 31 && n.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
}

/// A file-system type name an `fs` alias may carry: lowercase alphanumerics, `_` and `-`, at most 31 bytes.
/// This is the allow-list shape: only names that appear in `modules.alias` are ever loaded for.
pub fn valid_fstype(n: &str) -> bool {
    !n.is_empty() && n.len() <= 31 && n.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-')
}

fn valid_compat(c: &str) -> bool {
    !c.is_empty() && c.len() <= 128 && c.bytes().all(|b| b.is_ascii_graphic())
}

pub fn parse_aliases(text: &str) -> Vec<Alias> {
    let mut out = Vec::new();
    for line in text.lines() {
        let t: Vec<&str> = line.split_ascii_whitespace().collect();
        let mk = |id: KmodDevId, n: &str, compat: &str| Alias { id, name: String::from(n), compat: String::from(compat) };
        let a = match t.as_slice() {
            ["pci", v, d, n] => match (any_vid(v), any16(d)) {
                (Some(v), Some(d)) => Some(mk(KmodDevId { bus: BUS_PCI, a: v, b: d, c: 0, class: 0, class_mask: 0 }, n, "")),
                _ => None,
            },
            ["pci", v, d, cl, m, n] if cl.len() == 6 && m.len() == 6 => match (any_vid(v), any16(d), hex32(cl), hex32(m)) {
                (Some(v), Some(d), Some(cl), Some(m)) =>
                    Some(mk(KmodDevId { bus: BUS_PCI, a: v, b: d, c: 0, class: cl & m, class_mask: m }, n, "")),
                _ => None,
            },
            ["usb", v, p, cc, ss, pp, n] => {
                // Each of class, subclass, protocol is a hex byte or `*` (not compared).
                let byte = |s: &str, sh: u32| -> Option<(u32, u32)> {
                    if s == "*" { Some((0, 0)) } else { hex32(s).map(|x| (x << sh, 0xff << sh)) }
                };
                match (any_vid(v), any16(p), byte(cc, 16), byte(ss, 8), byte(pp, 0)) {
                    (Some(v), Some(p), Some(c), Some(s), Some(q)) =>
                        Some(mk(KmodDevId { bus: BUS_USB, a: v, b: p, c: 0,
                            class: c.0 | s.0 | q.0, class_mask: c.1 | s.1 | q.1 }, n, "")),
                    _ => None,
                }
            }
            ["of", c, n] if valid_compat(c) => Some(mk(KmodDevId { bus: BUS_OF, a: 0, b: 0, c: c.len() as u16,
                class: fnv1a32(c.as_bytes()), class_mask: 0 }, n, c)),
            ["sdio", v, d, n] => match (hex16(v), any16(d)) {
                (Some(v), Some(d)) => Some(mk(KmodDevId { bus: BUS_SDIO, a: v, b: d, c: 0, class: 0, class_mask: 0 }, n, "")),
                _ => None,
            },
            ["fs", t, n] if valid_fstype(t) => Some(mk(KmodDevId { bus: BUS_FS, a: 0, b: 0, c: t.len() as u16, class: 0, class_mask: 0 }, n, t)),
            ["char", ma, mi, n] => match (ma.parse::<u16>(), mi.parse::<u16>()) {
                (Ok(ma), Ok(mi)) => Some(mk(KmodDevId { bus: BUS_CHAR, a: ma, b: mi, c: 0, class: 0, class_mask: 0 }, n, "")),
                _ => None,
            },
            ["devnode", dn, ma, mi, mode, n] if valid_name(dn) => match (ma.parse::<u16>(), mi.parse::<u16>(), u16::from_str_radix(mode, 8)) {
                (Ok(ma), Ok(mi), Ok(m)) if m <= 0o7777 => Some(mk(KmodDevId { bus: BUS_DEVNODE, a: ma, b: mi, c: m, class: 0, class_mask: 0 }, n, dn)),
                _ => None,
            },
            _ => None,
        };
        if let Some(a) = a { if valid_name(&a.name) { out.push(a); } }
    }
    out
}

/// First module name matching a PCI function (vendor/device and/or class code `cc<<16|sc<<8|pi`).
pub fn match_pci<'a>(aliases: &'a [Alias], vendor: u16, device: u16, class: u32) -> Option<&'a str> {
    aliases.iter().find(|al| al.id.bus == BUS_PCI
        && (al.id.a == 0xffff || al.id.a == vendor) && (al.id.b == 0xffff || al.id.b == device)
        && (class & al.id.class_mask) == al.id.class).map(|al| al.name.as_str())
}

pub fn match_of<'a>(aliases: &'a [Alias], compat: &str) -> Option<&'a str> {
    aliases.iter().find(|al| al.id.bus == BUS_OF && al.compat == compat).map(|al| al.name.as_str())
}

pub fn match_sdio<'a>(aliases: &'a [Alias], vendor: u16, device: u16) -> Option<&'a str> {
    aliases.iter().find(|al| al.id.bus == BUS_SDIO && al.id.a == vendor && (al.id.b == 0xffff || al.id.b == device))
        .map(|al| al.name.as_str())
}

pub fn match_fs<'a>(aliases: &'a [Alias], fstype: &str) -> Option<&'a str> {
    aliases.iter().find(|al| al.id.bus == BUS_FS && al.compat == fstype).map(|al| al.name.as_str())
}

pub fn match_char<'a>(aliases: &'a [Alias], major: u16, minor: u16) -> Option<&'a str> {
    aliases.iter().find(|al| al.id.bus == BUS_CHAR && al.id.a == major && al.id.b == minor).map(|al| al.name.as_str())
}

/// Static device nodes the aliases declare: (devname, major, minor, mode).
pub fn devnodes(aliases: &[Alias]) -> Vec<(&str, u16, u16, u16)> {
    aliases.iter().filter(|al| al.id.bus == BUS_DEVNODE).map(|al| (al.compat.as_str(), al.id.a, al.id.b, al.id.c)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    const T: &str = "pci 1af4 1042 virtio_blk\npci * * 010802 ffffff nvme\npci 8086 * 040300 ffff00 hda\n\
usb * * 08 06 50 usb_storage\nof brcm,2712-v3d v3d\nof leandros,test hello\nsdio 02d0 a9bf brcmf\nsdio 02d0 * brcmx\n";
    #[test] fn parses_all_forms() {
        let a = parse_aliases(T);
        assert_eq!(a.len(), 8);
        assert_eq!(match_pci(&a, 0x1af4, 0x1042, 0), Some("virtio_blk"));
        assert_eq!(match_pci(&a, 0x1234, 0x5678, 0x010802), Some("nvme"));
        assert_eq!(match_pci(&a, 0x1234, 0x5678, 0x010601), None);
        assert_eq!(match_pci(&a, 0x8086, 0x1, 0x040300), Some("hda"));
        assert_eq!(match_pci(&a, 0x8086, 0x1, 0x040380), Some("hda"));
        assert_eq!(match_pci(&a, 0x10de, 0x1, 0x040300), None);
        assert_eq!(match_of(&a, "leandros,test"), Some("hello"));
        assert_eq!(match_of(&a, "leandros,tes"), None);
        assert_eq!(match_sdio(&a, 0x02d0, 0xa9bf), Some("brcmf"));
        assert_eq!(match_sdio(&a, 0x02d0, 0x1111), Some("brcmx"));
        assert_eq!(match_sdio(&a, 0x1, 0xa9bf), None);
        assert_eq!(a[4].id.class, fnv1a32(b"brcm,2712-v3d"));
        assert_eq!(a[4].id.c, 13);
    }
    #[test] fn fs_and_char_rows() {
        let a = parse_aliases("fs hellofs hellofs\nfs xfs xfs\nchar 10 229 fuse\nfs BAD x\nchar 10 x fuse\nchar 99999 1 f\nfs a\n");
        assert_eq!(a.len(), 3);
        assert_eq!(match_fs(&a, "hellofs"), Some("hellofs"));
        assert_eq!(match_fs(&a, "hello"), None);
        assert_eq!(match_fs(&a, "ext4"), None);
        assert_eq!(match_char(&a, 10, 229), Some("fuse"));
        assert_eq!(match_char(&a, 10, 230), None);
        assert_eq!(match_pci(&a, 10, 229, 0), None);
    }
    #[test] fn devnode_rows() {
        let a = parse_aliases("char 10 229 fuse\ndevnode fuse 10 229 0666 fuse\ndevnode bad/x 1 2 0600 m\ndevnode f 1 2 9 m\n");
        assert_eq!(a.len(), 2);
        assert_eq!(devnodes(&a), alloc::vec![("fuse", 10, 229, 0o666)]);
        assert_eq!(match_char(&a, 10, 229), Some("fuse"));
    }
    #[test] fn malformed_skipped() {
        let bad = "pci zz 1 x\npci 1 2\npci 1 2 0108 ff nvme\npci * * 01080 ffffff n\nof\nof a\nof a b c\n\
sdio 02d0\nsdio xx yy n\nusb 1 2 3\nfoo bar baz\npci 1 2 BAD-NAME\nof x UPPER\n\npci 1 2 ok_name\n";
        let a = parse_aliases(bad);
        assert_eq!(a.len(), 1);
        assert_eq!(a[0].name, "ok_name");
    }
}
