//! Parameters given to a module at load (`init_module(2)`, `finit_module(2)`): `name=value name2="a=b" flag`.
//! Modules read their settings as `<module>.<name>=<value>` words of the kernel command line, so the parameters of one load
//! become such words of the command line that this module sees.
extern crate alloc;
use alloc::string::String;
use alloc::vec::Vec;

/// The longest parameter string taken, without the NUL.
pub const MAX: usize = 4095;

/// The parameters of `args` as (name, value); a name alone is `1`, as a Linux bool. None: an open quote, a name that is none, or
/// a value that is not one word of a command line (white space, control or non-ASCII characters).
pub fn parse(args: &str) -> Option<Vec<(String, String)>> {
    let mut out: Vec<(String, String)> = Vec::new();
    let mut words: Vec<String> = Vec::new();
    let (mut w, mut quoted, mut any) = (String::new(), false, false);
    for c in args.chars() {
        match c {
            '"' => { quoted = !quoted; any = true; }
            c if c.is_ascii_whitespace() && !quoted => { if any { words.push(core::mem::take(&mut w)); any = false; } }
            c => { w.push(c); any = true; }
        }
    }
    if quoted { return None; }
    if any { words.push(w); }
    for w in words {
        if w == "--" { break; }
        let (k, v) = w.split_once('=').unwrap_or((&w, "1"));
        if k.is_empty() || !k.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-') { return None; }
        if !v.bytes().all(|b| b.is_ascii_graphic()) { return None; }
        // the last one counts
        out.retain(|(n, _)| !same(n, k));
        out.push((k.into(), v.into()));
    }
    Some(out)
}

/// `-` and `_` are the same in names.
pub fn same(a: &str, b: &str) -> bool {
    let n = |c: u8| if c == b'-' { b'_' } else { c };
    a.len() == b.len() && a.bytes().zip(b.bytes()).all(|(x, y)| n(x) == n(y))
}

/// The command line that `module` sees: `boot` without the words its parameters replace (some drivers take the first word of a
/// name, others the last), then the parameters. A module whose name has a `_` may look for either spelling and gets both.
pub fn command_line(module: &str, boot: &str, params: &[(String, String)]) -> String {
    let mut s = String::new();
    let mut add = |p: &[&str]| { if !s.is_empty() { s.push(' '); } for x in p { s.push_str(x); } };
    for t in boot.split_ascii_whitespace() {
        let k = t.split_once('=').map_or(t, |x| x.0);
        let replaced = k.split_once('.').map_or(false, |(m, p)| same(m, module) && params.iter().any(|(n, _)| same(n, p)));
        if !replaced { add(&[t]); }
    }
    let dashed: String = module.replace('_', "-");
    for (n, v) in params {
        add(&[module, ".", n, "=", v]);
        if dashed != module { add(&[&dashed, ".", n, "=", v]); }
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(s: &str) -> Vec<(String, String)> { parse(s).unwrap() }

    #[test]
    fn words_quotes_and_flags() {
        let want: Vec<(String, String)> = [("a", "1"), ("b-c", "x=y,z"), ("flag", "1"), ("e", "")].iter().map(|x| (x.0.into(), x.1.into())).collect();
        assert_eq!(p("  a=1 \"b-c=x=y,z\"\tflag e=\n"), want);
        assert!(p("").is_empty() && p("  ").is_empty());
        assert_eq!(p("a=1 -- b=2").len(), 1);
    }

    #[test]
    fn the_last_value_counts() {
        assert_eq!(p("a_b=1 c=3 a-b=2"), [("c".into(), "3".into()), ("a-b".into(), "2".into())]);
    }

    #[test]
    fn what_a_command_line_cannot_hold_is_refused() {
        for s in ["a=\"x y\"", "a=\"b", "=1", "a.b=1", "a=\u{1}", "a=\u{e9}", "a/b=1", "\"\""] { assert!(parse(s).is_none(), "{s:?}"); }
    }

    #[test]
    fn parameters_replace_the_words_of_the_boot() {
        let boot = "root=/dev/vda nvme.rw=0 usb-storage.discard=0 usb_storage.x=1 quiet";
        assert_eq!(command_line("nvme", boot, &p("rw=1 off")), "root=/dev/vda usb-storage.discard=0 usb_storage.x=1 quiet nvme.rw=1 nvme.off=1");
        assert_eq!(command_line("usb_storage", boot, &p("discard=1")),
                   "root=/dev/vda nvme.rw=0 usb_storage.x=1 quiet usb_storage.discard=1 usb-storage.discard=1");
        assert_eq!(command_line("nvme", "", &p("a=2")), "nvme.a=2");
    }
}
