//! Overlay mount options (design-overlay.md sec. 3.1). Unknown key = EINVAL, as Linux.
use alloc::string::String;
use alloc::vec::Vec;
use fscore::*;

/// OVL_MAX_STACK.
pub const MAX_LAYERS: usize = 500;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct OvlOpts {
    /// Top first.
    pub lower: Vec<String>,
    pub upper: Option<String>,
    pub work: Option<String>,
    pub userxattr: bool,
    pub volatile_: bool,
    /// `redirect_dir=on`: a rename of a merged or lower directory is allowed and records `overlay.redirect`.
    pub redirect_on: bool,
    /// Follow `overlay.redirect` found on upper directories (everything but `off`/`nofollow`; Linux default without REDIRECT_DIR).
    pub redirect_follow: bool,
    /// `xino=on` was given (inode numbers already carry the layer index in the high bits when the layers are on different filesystems).
    pub xino_on: bool,
    /// `metacopy=on`: a metadata-only change copies the metadata up, the data stays in the lower layer.
    pub metacopy: bool,
}

/// Split at unescaped `sep`, keeping the backslash pairs (unescaped later).
fn split_esc(s: &str, sep: u8) -> Vec<&str> {
    let b = s.as_bytes();
    let (mut out, mut start, mut i) = (Vec::new(), 0, 0);
    while i < b.len() {
        if b[i] == b'\\' { i += 2; continue; }
        if b[i] == sep { out.push(&s[start..i]); start = i + 1; }
        i += 1;
    }
    out.push(&s[start..]);
    out
}

fn unescape(s: &str) -> String {
    let mut o = String::new();
    let mut it = s.chars();
    while let Some(c) = it.next() {
        if c == '\\' { if let Some(n) = it.next() { o.push(n); } } else { o.push(c); }
    }
    o
}

/// Parse the `data` string of mount(2) / the rendered fsconfig parameters.
pub fn parse(data: &str) -> R<OvlOpts> {
    let mut o = OvlOpts { redirect_follow: true, ..OvlOpts::default() };
    let mut have_lower = false;
    let mut redirect_given = false;
    for opt in split_esc(data, b',') {
        if opt.is_empty() { continue; }
        let (k, v) = match opt.split_once('=') { Some((k, v)) => (k, Some(v)), None => (opt, None) };
        let need = |v: Option<&str>| -> R<String> {
            match v { Some(x) if !x.is_empty() => Ok(unescape(x)), _ => Err(EINVAL) }
        };
        match k {
            "lowerdir" => {
                let v = v.ok_or(EINVAL)?;
                // lowerdir= replaces what lowerdir+= appended before it (Linux).
                o.lower.clear();
                for p in split_esc(v, b':') {
                    if p.is_empty() { return Err(EINVAL); } // data-only layers `::` need metacopy
                    o.lower.push(unescape(p));
                }
                have_lower = true;
            }
            "lowerdir+" => { o.lower.push(need(v)?); have_lower = true; }
            "datadir+" => return Err(EINVAL),
            "upperdir" => o.upper = Some(need(v)?),
            "workdir" => o.work = Some(need(v)?),
            "userxattr" => o.userxattr = true,
            "volatile" => o.volatile_ = true,
            "default_permissions" | "ro" | "rw" => {}
            "redirect_dir" => {
                match v {
                    Some("on") => { o.redirect_on = true; o.redirect_follow = true; }
                    Some("follow") => { o.redirect_on = false; o.redirect_follow = true; }
                    Some("off") | Some("nofollow") => { o.redirect_on = false; o.redirect_follow = false; }
                    _ => return Err(EINVAL),
                }
                redirect_given = true;
            }
            "metacopy" => o.metacopy = match v { Some("on") => true, Some("off") => false, _ => return Err(EINVAL) },
            "index" | "nfs_export" => match v { Some("off") => {} _ => return Err(EINVAL) },
            "xino" => match v { Some("off") | Some("auto") => {} Some("on") => o.xino_on = true, _ => return Err(EINVAL) },
            "uuid" => match v { Some("on") | Some("off") | Some("null") | Some("auto") => {} _ => return Err(EINVAL) },
            _ => return Err(EINVAL),
        }
    }
    if !have_lower || o.lower.is_empty() || o.lower.len() > MAX_LAYERS { return Err(EINVAL); }
    if o.upper.is_some() != o.work.is_some() { return Err(EINVAL); }
    // Linux: with `userxattr` no redirect is followed; asking for it is a mistake.
    if o.userxattr && redirect_given && o.redirect_follow { return Err(EINVAL); }
    if o.metacopy {
        // Linux: metacopy needs redirect_dir=on (implied, unless something else was asked for) and trusted.* xattrs.
        if o.userxattr || (redirect_given && !o.redirect_on) { return Err(EINVAL); }
        o.redirect_on = true;
        o.redirect_follow = true;
    }
    Ok(o)
}

/// `/proc/self/mountinfo` option text.
pub fn render(o: &OvlOpts) -> String {
    fn esc(s: &str) -> String { s.replace('\\', "\\\\").replace(',', "\\,").replace(':', "\\:") }
    let mut s = String::from("lowerdir=");
    for (i, l) in o.lower.iter().enumerate() { if i > 0 { s.push(':'); } s.push_str(&esc(l)); }
    if let Some(u) = &o.upper { s.push_str(",upperdir="); s.push_str(&esc(u)); }
    if let Some(w) = &o.work { s.push_str(",workdir="); s.push_str(&esc(w)); }
    if o.userxattr { s.push_str(",userxattr"); }
    if o.volatile_ { s.push_str(",volatile"); }
    if o.redirect_on { s.push_str(",redirect_dir=on"); } else if !o.redirect_follow { s.push_str(",redirect_dir=nofollow"); }
    if o.metacopy { s.push_str(",metacopy=on"); }
    if o.xino_on { s.push_str(",xino=on"); }
    s
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn basic() {
        let o = parse("lowerdir=/a:/b\\:c,upperdir=/u,workdir=/w,userxattr,xino=auto").unwrap();
        assert_eq!(o.lower, ["/a", "/b:c"]);
        assert_eq!(o.upper.as_deref(), Some("/u"));
        assert!(o.userxattr);
        assert_eq!(parse("lowerdir=/a").unwrap().upper, None);
        let d = parse("lowerdir=/a").unwrap();
        assert!(!d.redirect_on && d.redirect_follow);
        let r = parse("lowerdir=/a,redirect_dir=on").unwrap();
        assert!(r.redirect_on && r.redirect_follow && render(&r).contains("redirect_dir=on"));
        let m = parse("lowerdir=/a,metacopy=on").unwrap();
        assert!(m.metacopy && m.redirect_on && render(&m).contains("metacopy=on"));
        assert!(!d.metacopy && parse("lowerdir=/a,redirect_dir=on,metacopy=on").unwrap().metacopy);
        let n = parse("lowerdir=/a,redirect_dir=nofollow").unwrap();
        assert!(!n.redirect_on && !n.redirect_follow);
    }
    #[test]
    fn errors() {
        for bad in ["", "upperdir=/u,workdir=/w", "lowerdir=/a,upperdir=/u", "lowerdir=/a,metacopy=maybe", "lowerdir=/a,index=on",
                    "lowerdir=/a,metacopy=on,userxattr", "lowerdir=/a,userxattr,redirect_dir=on", "lowerdir=/a,redirect_dir=follow,userxattr", "lowerdir=/a,metacopy=on,redirect_dir=off", "lowerdir=/a,redirect_dir=follow,metacopy=on", "lowerdir=/a,nfs_export=on",
                    "lowerdir=/a,redirect_dir=maybe", "lowerdir=/a,xino=bogus", "lowerdir=/a,bogus", "lowerdir=/a::/b", "lowerdir=/a,context=x", "lowerdir=/a,datadir+=/b"] {
            assert_eq!(parse(bad), Err(EINVAL), "{bad}");
        }
        for ok in ["lowerdir=/a,volatile", "lowerdir=/a,userxattr,redirect_dir=off", "lowerdir=/a,userxattr,redirect_dir=nofollow", "lowerdir=/a,redirect_dir=off,index=off,xino=auto,metacopy=off,nfs_export=off", "lowerdir=/a,redirect_dir=on,xino=on"] {
            assert!(parse(ok).is_ok(), "{ok}");
        }
        let many: Vec<String> = (0..501).map(|i| alloc::format!("/l{i}")).collect();
        assert_eq!(parse(&alloc::format!("lowerdir={}", many.join(":"))), Err(EINVAL));
        let many: Vec<String> = (0..500).map(|i| alloc::format!("/l{i}")).collect();
        assert!(parse(&alloc::format!("lowerdir={}", many.join(":"))).is_ok());
    }
}
