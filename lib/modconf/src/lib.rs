//! The configuration of modprobe(8), modprobe.d(5): parsing and lookup, as kmod does it.
#![cfg_attr(not(test), no_std)]

extern crate alloc;
use alloc::string::{String, ToString};
use alloc::vec::Vec;

/// Configuration directories, the first one that has a file name wins.
pub const DIRS: [&str; 5] = ["/etc/modprobe.d", "/run/modprobe.d", "/usr/local/lib/modprobe.d", "/usr/lib/modprobe.d", "/lib/modprobe.d"];

#[derive(Default, Debug)]
pub struct Conf {
    /// (pattern, module)
    pub aliases: Vec<(String, String)>,
    /// (module, options)
    pub options: Vec<(String, String)>,
    /// (module pattern, shell command)
    pub install: Vec<(String, String)>,
    pub remove: Vec<(String, String)>,
    pub blacklist: Vec<String>,
    /// (module, loaded before it, loaded after it)
    pub softdep: Vec<(String, Vec<String>, Vec<String>)>,
}

/// `-` and `_` are the same in module names and aliases, except inside `[...]` of a pattern.
pub fn norm(s: &str) -> String {
    let mut set = false;
    s.chars().map(|c| {
        match c { '[' => set = true, ']' => set = false, _ => {} }
        if c == '-' && !set { '_' } else { c }
    }).collect()
}

/// fnmatch(3) without flags: `*`, `?`, `[a-z]`, `[!a]`, `\x`.
pub fn glob(pat: &str, s: &str) -> bool {
    let (p, s) = (pat.as_bytes(), s.as_bytes());
    // Position after the last `*`, and the text position it is tried from next.
    let (mut i, mut k, mut star) = (0, 0, None);
    loop {
        if i < p.len() && p[i] == b'*' { i += 1; star = Some((i, k)); continue; }
        if k == s.len() { if i == p.len() { return true; } }
        else if i < p.len() {
            if let Some(n) = one(&p[i..], s[k]) { i += n; k += 1; continue; }
        }
        match star {
            Some((si, sk)) if sk < s.len() => { i = si; k = sk + 1; star = Some((si, sk + 1)); }
            _ => return false,
        }
    }
}

/// Length of the pattern element at the start of `p` when it matches `c`.
fn one(p: &[u8], c: u8) -> Option<usize> {
    match p[0] {
        b'?' => Some(1),
        b'\\' if p.len() > 1 => (p[1] == c).then_some(2),
        b'[' => {
            let neg = p.len() > 1 && (p[1] == b'!' || p[1] == b'^');
            let first = if neg { 2 } else { 1 };
            // `]` right at the start is a member; a `[` without its end is an ordinary character.
            let Some(end) = (first + 1..p.len()).find(|&j| p[j] == b']') else { return (c == b'[').then_some(1) };
            let (mut j, mut hit) = (first, false);
            while j < end {
                if j + 2 < end && p[j + 1] == b'-' { hit |= (p[j]..=p[j + 2]).contains(&c); j += 3; }
                else { hit |= p[j] == c; j += 1; }
            }
            (hit != neg).then_some(end + 1)
        }
        x => (x == c).then_some(1),
    }
}

/// The files to read, in kmod's order: sorted by name, of equal names only the one of the earliest directory. `found` lists
/// (index of the directory, file name).
pub fn order(mut found: Vec<(usize, String)>) -> Vec<(usize, String)> {
    found.retain(|(_, n)| n.ends_with(".conf") && !n.starts_with('.'));
    found.sort_by(|a, b| a.1.cmp(&b.1).then(a.0.cmp(&b.0)));
    found.dedup_by(|later, first| later.1 == first.1);
    found
}

impl Conf {
    /// Add the lines of one file; the numbers of the lines it does not understand are returned (kmod warns and goes on).
    pub fn parse(&mut self, text: &str) -> Vec<usize> {
        let mut bad = Vec::new();
        let mut lines = text.lines().enumerate();
        while let Some((no, l)) = lines.next() {
            let mut line = l.to_string();
            while line.ends_with('\\') {
                line.pop();
                match lines.next() { Some((_, m)) => line.push_str(m), None => break }
            }
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') { continue; }
            if !self.line(line) { bad.push(no + 1); }
        }
        bad
    }

    fn line(&mut self, line: &str) -> bool {
        let (cmd, rest) = word(line);
        let (name, arg) = word(rest);
        let two = !name.is_empty() && !arg.is_empty();
        match cmd {
            "alias" if two => self.aliases.push((norm(name), norm(word(arg).0))),
            "options" if two => self.options.push((norm(name), arg.to_string())),
            "install" if two => self.install.push((norm(name), arg.to_string())),
            "remove" if two => self.remove.push((norm(name), arg.to_string())),
            "blacklist" if !name.is_empty() => self.blacklist.push(norm(name)),
            "softdep" if two => {
                let (mut pre, mut post, mut to_post) = (Vec::new(), Vec::new(), None);
                for t in arg.split_ascii_whitespace() {
                    match (t, to_post) {
                        ("pre:", _) => to_post = Some(false),
                        ("post:", _) => to_post = Some(true),
                        (m, Some(false)) => pre.push(norm(m)),
                        (m, Some(true)) => post.push(norm(m)),
                        (_, None) => {} // words before the first `pre:` or `post:` name nothing
                    }
                }
                self.softdep.push((norm(name), pre, post));
            }
            _ => return false,
        }
        true
    }

    /// `modprobe.blacklist=a,b` of the kernel command line, and LeandrOS's own `modules.blacklist=`.
    pub fn cmdline(&mut self, text: &str) {
        for t in text.split_ascii_whitespace() {
            let Some(l) = t.strip_prefix("modprobe.blacklist=").or_else(|| t.strip_prefix("modules.blacklist=")) else { continue };
            self.blacklist.extend(l.split(',').filter(|n| !n.is_empty()).map(norm));
        }
    }

    /// Modules that the `alias` lines name for `name`, without duplicates.
    pub fn alias(&self, name: &str) -> Vec<String> {
        let n = norm(name);
        let mut v: Vec<String> = Vec::new();
        for (_, m) in self.aliases.iter().filter(|(p, _)| glob(p, &n)) { if !v.contains(m) { v.push(m.clone()); } }
        v
    }
    pub fn blacklisted(&self, module: &str) -> bool { self.blacklist.iter().any(|b| b == module) }
    /// All options of `module`, joined.
    pub fn options_of(&self, module: &str) -> String {
        self.options.iter().filter(|o| o.0 == module).map(|o| o.1.as_str()).collect::<Vec<_>>().join(" ")
    }
    pub fn install_of(&self, module: &str) -> Option<&str> { command(&self.install, module) }
    pub fn remove_of(&self, module: &str) -> Option<&str> { command(&self.remove, module) }
    /// (before, after) of the first `softdep` line for `module`.
    pub fn softdep_of(&self, module: &str) -> Option<(&[String], &[String])> {
        self.softdep.iter().find(|s| s.0 == module).map(|s| (&s.1[..], &s.2[..]))
    }
}

fn command<'a>(v: &'a [(String, String)], module: &str) -> Option<&'a str> {
    v.iter().find(|(p, _)| glob(p, module)).map(|(_, c)| c.as_str())
}

/// First word and the rest without the space between them.
fn word(s: &str) -> (&str, &str) {
    let s = s.trim_start();
    match s.find(|c: char| c.is_ascii_whitespace()) { Some(i) => (&s[..i], s[i..].trim()), None => (s, "") }
}

/// Does a `usb` line of modules.alias (vendor, product, class, subclass, protocol; hex or `*`) take this interface?
pub fn usb_match(line: &[String], dev: [Option<u32>; 2], intf: [u32; 3]) -> bool {
    line.len() >= 5 && line.iter().zip(dev.into_iter().chain(intf.map(Some)))
        .all(|(want, have)| want == "*" || have.is_some() && u32::from_str_radix(want, 16).ok() == have)
}

/// A `usb` line that takes everything (usbfs).
pub fn usb_any(line: &[String]) -> bool { line.iter().take(5).all(|f| f == "*") }

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn usb_lines_have_wildcards_in_every_field() {
        let l = |s: &str| s.split(' ').map(String::from).collect::<Vec<_>>();
        let m = |s: &str, i| usb_match(&l(s), [Some(0x46f4), Some(1)], i);
        assert!(m("* * * * *", [0xdc, 0, 0xff]) && m("* * * * *", [0, 0, 0]));
        assert!(m("* * 08 06 50", [8, 6, 0x50]) && !m("* * 08 06 50", [8, 6, 0x62]));
        assert!(m("* * 0e 02 *", [0xe, 2, 1]) && !m("* * 0e 02 *", [0xe, 1, 1]));
        assert!(m("* * e0 * *", [0xe0, 1, 1]) && !m("* * 00 00 *", [0xdc, 0, 0]));
        assert!(m("46f4 0001 * * *", [3, 1, 2]) && !m("46f4 0002 * * *", [3, 1, 2]) && !m("* * zz * *", [3, 1, 2]));
        assert!(!usb_match(&l("46f4 * * * *"), [None, None], [3, 1, 2]) && !m("* * *", [3, 1, 2]));
        assert!(usb_any(&l("* * * * *")) && !usb_any(&l("* * 03 * *")));
    }

    #[test]
    fn glob_matches_like_fnmatch() {
        for (p, s, ok) in [("a*c", "abbc", true), ("a*c", "abcd", false), ("*", "", true), ("a?c", "abc", true), ("a?c", "ac", false),
                           ("pci:v*d00001000*", "pci:v00001AF4d00001000sv", true), ("[a-c]x", "bx", true), ("[!a-c]x", "bx", false),
                           ("[]]x", "]x", true), ("a[b", "a[b", true), ("a\\*", "a*", true), ("a\\*", "ab", false), ("*a*b", "xaab", true),
                           ("", "", true), ("", "a", false), ("**b", "ab", true)] {
            assert_eq!(glob(p, s), ok, "{p} {s}");
        }
    }

    #[test]
    fn lines() {
        let mut c = Conf::default();
        let bad = c.parse("# comment\n\nalias net-pf-* my-mod\noptions my-mod a=1 \\\n b=2\noptions my_mod c=3\nblacklist bad-mod\n\
                           install x-y /bin/echo hi; true\nremove x* /bin/echo bye\nsoftdep m pre: a-1 b post: c\nfrob x\nalias only\n");
        assert_eq!(bad, [11, 12]);
        assert_eq!(c.alias("net-pf-10"), ["my_mod"]);
        assert!(c.alias("net").is_empty());
        assert_eq!(c.options_of("my_mod"), "a=1  b=2 c=3");
        assert!(c.blacklisted("bad_mod") && !c.blacklisted("my_mod"));
        assert_eq!(c.install_of("x_y"), Some("/bin/echo hi; true"));
        assert_eq!(c.install_of("x_z"), None);
        assert_eq!(c.remove_of("x_z"), Some("/bin/echo bye"));
        let (pre, post) = c.softdep_of("m").unwrap();
        assert_eq!((pre, post), (&["a_1".to_string(), "b".into()][..], &["c".to_string()][..]));
    }

    #[test]
    fn a_continued_last_line_and_the_command_line() {
        let mut c = Conf::default();
        assert!(c.parse("blacklist a\\").is_empty());
        c.cmdline("root=/dev/vda modprobe.blacklist=b-1,c modules.blacklist=d quiet");
        assert_eq!(c.blacklist, ["a", "b_1", "c", "d"]);
    }

    #[test]
    fn files_are_sorted_and_the_first_directory_wins() {
        let f = |i: usize, n: &str| (i, n.to_string());
        assert_eq!(order(alloc::vec![f(4, "b.conf"), f(4, "a.conf"), f(0, "b.conf"), f(0, "x.txt"), f(1, ".h.conf")]), [f(4, "a.conf"), f(0, "b.conf")]);
    }
}
