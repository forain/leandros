//! `/etc/fstab` lines and mount option lists as mount(8) and init read them: which words are mount(2) flags, which only
//! concern the program (noauto, nofail, user, x-...), and which are the file system's own.
//!
//! No allocation: every string has a fixed size and what does not fit is an error, never cut.
#![no_std]

/// mount(2) flags (`<sys/mount.h>`).
pub mod ms {
    pub const RDONLY: usize = 1;
    pub const NOSUID: usize = 2;
    pub const NODEV: usize = 4;
    pub const NOEXEC: usize = 8;
    pub const SYNCHRONOUS: usize = 16;
    pub const REMOUNT: usize = 32;
    pub const MANDLOCK: usize = 64;
    pub const DIRSYNC: usize = 128;
    pub const NOSYMFOLLOW: usize = 256;
    pub const NOATIME: usize = 1024;
    pub const NODIRATIME: usize = 2048;
    pub const BIND: usize = 4096;
    pub const MOVE: usize = 8192;
    pub const REC: usize = 16384;
    pub const SILENT: usize = 32768;
    pub const UNBINDABLE: usize = 1 << 17;
    pub const PRIVATE: usize = 1 << 18;
    pub const SLAVE: usize = 1 << 19;
    pub const SHARED: usize = 1 << 20;
    pub const RELATIME: usize = 1 << 21;
    pub const STRICTATIME: usize = 1 << 24;
    pub const LAZYTIME: usize = 1 << 25;
    /// Flags that mount(2) takes in a call of their own.
    pub const PROPAGATION: usize = UNBINDABLE | PRIVATE | SLAVE | SHARED;
    /// The flags that belong to one mount and not to the file system: what a bind mount can change.
    pub const PER_MOUNT: usize = RDONLY | NOSUID | NODEV | NOEXEC | NOATIME | NODIRATIME | RELATIME | STRICTATIME | NOSYMFOLLOW;
}

/// Words that only the mounting program looks at.
pub mod user {
    pub const NOAUTO: u32 = 1;
    pub const NOFAIL: u32 = 2;
    pub const NETDEV: u32 = 4;
    /// user, users, owner or group: an ordinary user may mount it.
    pub const USER: u32 = 8;
}

/// A string of at most `N - 1` bytes, always followed by a NUL.
#[derive(Clone, Copy)]
pub struct Str<const N: usize> { b: [u8; N], n: usize }

impl<const N: usize> Str<N> {
    pub const fn new() -> Self { Str { b: [0; N], n: 0 } }
    /// Append; false (and nothing changed) when it does not fit.
    #[must_use]
    pub fn push(&mut self, s: &[u8]) -> bool {
        if self.n + s.len() >= N { return false; }
        self.b[self.n..self.n + s.len()].copy_from_slice(s);
        self.n += s.len();
        self.b[self.n] = 0;
        true
    }
    /// Append `w` to a comma-separated list.
    #[must_use]
    pub fn push_word(&mut self, w: &[u8]) -> bool {
        if self.n + w.len() + 1 >= N { return false; }
        (self.n == 0 || self.push(b",")) && self.push(w)
    }
    pub fn bytes(&self) -> &[u8] { &self.b[..self.n] }
    pub fn as_str(&self) -> &str { core::str::from_utf8(self.bytes()).unwrap_or("") }
    pub fn is_empty(&self) -> bool { self.n == 0 }
    /// Pointer to the NUL-terminated text.
    pub fn as_ptr(&self) -> *const u8 { self.b.as_ptr() }
}
impl<const N: usize> Default for Str<N> { fn default() -> Self { Self::new() } }

/// Longest device, mount point and type.
pub type Name = Str<1024>;
/// Longest option list.
pub type Opts = Str<1024>;

/// One mount of `/etc/fstab`.
#[derive(Clone, Copy)]
pub struct Entry { pub device: Name, pub mountpoint: Name, pub fstype: Name, pub options: Opts }

/// What a line of `/etc/fstab` is.
pub enum Line {
    /// Empty, or a comment.
    Skip,
    /// Not usable: fewer than three fields, or a field that is too long.
    Bad(&'static str),
    Entry(Entry),
}

/// `\ooo` (three octal digits) as the byte it stands for: how fstab and /proc/mounts write a space, tab, newline or backslash.
pub fn unescape<const N: usize>(s: &[u8]) -> Option<Str<N>> {
    let mut o = Str::new();
    let mut i = 0;
    while i < s.len() {
        let oct = |k: usize| s.get(i + k).filter(|c| (b'0'..=b'7').contains(c)).map(|c| (c - b'0') as u32);
        let (c, l) = match (s[i], oct(1), oct(2), oct(3)) {
            (b'\\', Some(a), Some(b), Some(c)) if (1..256).contains(&(a * 64 + b * 8 + c)) => ((a * 64 + b * 8 + c) as u8, 4),
            (c, ..) => (c, 1),
        };
        if !o.push(&[c]) { return None; }
        i += l;
    }
    Some(o)
}

/// Read one line of `/etc/fstab`: `<device> <mount point> <type> [<options> [<dump> [<pass>]]]`.
pub fn parse_line(line: &str) -> Line {
    let line = line.trim();
    if line.is_empty() || line.starts_with('#') { return Line::Skip; }
    let mut f = line.split_ascii_whitespace();
    let (Some(d), Some(m), Some(t)) = (f.next(), f.next(), f.next()) else { return Line::Bad("fewer than three fields") };
    let o = f.next().unwrap_or("defaults");
    match (unescape(d.as_bytes()), unescape(m.as_bytes()), unescape(t.as_bytes()), unescape(o.as_bytes())) {
        (Some(device), Some(mut mountpoint), Some(fstype), Some(options)) => {
            while mountpoint.n > 1 && mountpoint.b[mountpoint.n - 1] == b'/' { mountpoint.n -= 1; mountpoint.b[mountpoint.n] = 0; }
            Line::Entry(Entry { device, mountpoint, fstype, options })
        }
        _ => Line::Bad("a field is too long"),
    }
}

impl Entry {
    /// Swap space, or an entry without a mount point: nothing for `mount -a`.
    pub fn is_ignored(&self) -> bool {
        matches!(self.fstype.bytes(), b"swap" | b"ignore") || matches!(self.mountpoint.bytes(), b"none" | b"swap")
    }
}

/// What `mount -a` and `init` go through, each with its line: the entries to mount and the bad lines, in the order of the
/// file. The order is the user's: a bind mount or an overlay needs what an earlier line mounts, whatever the depth of its own
/// mount point.
pub fn entries(text: &str) -> impl Iterator<Item = (&str, Line)> {
    text.lines().map(|l| (l, parse_line(l))).filter(|(_, e)| match e {
        Line::Skip => false,
        Line::Bad(_) => true,
        Line::Entry(e) => !e.is_ignored(),
    })
}

/// Is `name` in the list `pat` of `-t` (types) or `-O` (options)? `no` in front of the list turns the answer around
/// (`-t nonfs,tmpfs`: neither of the two).
pub fn type_matches(name: &[u8], pat: &[u8]) -> bool {
    let (want, list) = match pat.strip_prefix(b"no") { Some(l) => (false, l), None => (true, pat) };
    let hit = list.split(|&c| c == b',').any(|p| p == name || (!want && p.strip_prefix(b"no") == Some(name)));
    hit == want
}
/// `-O`: every word must be among the options; `noX` means that X must not be.
pub fn options_match(opts: &[u8], pat: &[u8]) -> bool {
    let has = |w: &[u8]| words(opts).any(|o| o == w);
    pat.split(|&c| c == b',').filter(|w| !w.is_empty()).all(|w| match w.strip_prefix(b"no") {
        Some(n) if !n.is_empty() => !has(n),
        _ => has(w),
    })
}

/// The words of an option list: split at commas outside double quotes, empty ones left out.
pub fn words(s: &[u8]) -> impl Iterator<Item = &[u8]> {
    let mut quoted = false;
    s.split(move |&c| { if c == b'"' { quoted = !quoted; } c == b',' && !quoted }).filter(|w| !w.is_empty())
}

/// Why an option list cannot be used.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum OptErr {
    /// The options for the file system are longer than a [`Opts`] holds.
    TooLong,
    /// `x-mount.mkdir=` with something else than an octal mode.
    BadMode,
}
impl OptErr {
    pub fn text(self) -> &'static str {
        match self {
            OptErr::TooLong => "the option list is too long",
            OptErr::BadMode => "bad mode in x-mount.mkdir=",
        }
    }
}

/// An option list taken apart.
#[derive(Clone, Copy, Default)]
pub struct Parsed {
    /// mount(2) flags without the propagation ones.
    pub flags: usize,
    /// shared/slave/private/unbindable, with `ms::REC` for the r... forms: one more mount(2) call each.
    pub propagation: usize,
    /// [`user`] bits.
    pub user: u32,
    /// `rw` was asked for by name: no second attempt read-only.
    pub rw: bool,
    /// `x-mount.mkdir[=mode]`: create the mount point.
    pub mkdir: Option<u32>,
    /// `loop`, `loop=`, `offset=` and `sizelimit=`: for the loop device that the mounting program sets up.
    pub loopdev: Opts,
    /// Everything else: the data string of mount(2).
    pub data: Opts,
}

/// `(word, flags to set, flags to clear)`.
const FLAGS: &[(&[u8], usize, usize)] = &[
    (b"ro", ms::RDONLY, 0), (b"rw", 0, ms::RDONLY),
    (b"suid", 0, ms::NOSUID), (b"nosuid", ms::NOSUID, 0),
    (b"dev", 0, ms::NODEV), (b"nodev", ms::NODEV, 0),
    (b"exec", 0, ms::NOEXEC), (b"noexec", ms::NOEXEC, 0),
    (b"sync", ms::SYNCHRONOUS, 0), (b"async", 0, ms::SYNCHRONOUS), (b"dirsync", ms::DIRSYNC, 0),
    (b"remount", ms::REMOUNT, 0), (b"bind", ms::BIND, 0), (b"rbind", ms::BIND | ms::REC, 0), (b"move", ms::MOVE, 0),
    (b"silent", ms::SILENT, 0), (b"loud", 0, ms::SILENT),
    (b"mand", ms::MANDLOCK, 0), (b"nomand", 0, ms::MANDLOCK),
    (b"atime", 0, ms::NOATIME), (b"noatime", ms::NOATIME, 0),
    (b"diratime", 0, ms::NODIRATIME), (b"nodiratime", ms::NODIRATIME, 0),
    (b"relatime", ms::RELATIME, 0), (b"norelatime", 0, ms::RELATIME),
    (b"strictatime", ms::STRICTATIME, 0), (b"nostrictatime", 0, ms::STRICTATIME),
    (b"lazytime", ms::LAZYTIME, 0), (b"nolazytime", 0, ms::LAZYTIME),
    (b"nosymfollow", ms::NOSYMFOLLOW, 0), (b"symfollow", 0, ms::NOSYMFOLLOW),
];
const PROPAGATION: &[(&[u8], usize)] = &[
    (b"shared", ms::SHARED), (b"slave", ms::SLAVE), (b"private", ms::PRIVATE), (b"unbindable", ms::UNBINDABLE),
    (b"rshared", ms::SHARED | ms::REC), (b"rslave", ms::SLAVE | ms::REC),
    (b"rprivate", ms::PRIVATE | ms::REC), (b"runbindable", ms::UNBINDABLE | ms::REC),
];

impl Parsed {
    /// Take in one more option list. Later words win over earlier ones, so lists are added in order: the present options
    /// of a remount or those of fstab first, the command line last.
    pub fn add(&mut self, list: &[u8]) -> Result<(), OptErr> {
        for w in words(list) { self.word(w)?; }
        Ok(())
    }

    fn word(&mut self, w: &[u8]) -> Result<(), OptErr> {
        if let Some(&(_, set, clear)) = FLAGS.iter().find(|f| f.0 == w) {
            self.flags = (self.flags & !clear) | set;
            if w == b"rw" { self.rw = true; }
            if w == b"ro" { self.rw = false; }
            return Ok(());
        }
        if let Some(&(_, f)) = PROPAGATION.iter().find(|p| p.0 == w) { self.propagation = f; return Ok(()); }
        let key = w.split(|&c| c == b'=').next().unwrap_or(w);
        match key {
            b"defaults" | b"auto" | b"fail" | b"comment" | b"uhelper" | b"helper" => { if key == b"auto" { self.user &= !user::NOAUTO; } }
            b"noauto" => self.user |= user::NOAUTO,
            b"nofail" => self.user |= user::NOFAIL,
            b"_netdev" => self.user |= user::NETDEV,
            // Whoever mounts it, the file system is not trusted; a later exec, dev or suid takes that back.
            b"user" | b"users" => { self.user |= user::USER; self.flags |= ms::NOSUID | ms::NODEV | ms::NOEXEC; }
            b"owner" | b"group" => { self.user |= user::USER; self.flags |= ms::NOSUID | ms::NODEV; }
            b"nouser" | b"nousers" | b"noowner" | b"nogroup" => self.user &= !user::USER,
            b"loop" | b"offset" | b"sizelimit" => if !self.loopdev.push_word(w) { return Err(OptErr::TooLong); },
            b"x-mount.mkdir" | b"X-mount.mkdir" => {
                let mode = w.get(key.len() + 1..).unwrap_or(b"");
                let mode = mode.strip_prefix(b"\"").and_then(|m| m.strip_suffix(b"\"")).unwrap_or(mode);
                self.mkdir = Some(if mode.is_empty() { 0o755 } else { octal(mode).ok_or(OptErr::BadMode)? });
            }
            _ if key.starts_with(b"x-") || key.starts_with(b"X-") => {}
            _ => if !self.data.push_word(w) { return Err(OptErr::TooLong); },
        }
        Ok(())
    }

    /// The option list for a helper (`/sbin/mount.<type> ... -o <list>`): ro or rw first, the other flags, then the
    /// file system's options. Words that concern only this program are left out, `_netdev` and the user ones are not.
    pub fn helper_options(&self) -> Option<Opts> {
        let mut o = Opts::new();
        let mut ok = o.push(if self.flags & ms::RDONLY != 0 { b"ro" } else { b"rw" });
        for &(w, set, _) in FLAGS {
            if set != 0 && set != ms::RDONLY && set & ms::REC == 0 && self.flags & set == set { ok &= o.push_word(w); }
        }
        if self.user & user::USER != 0 { ok &= o.push_word(b"user"); }
        if self.user & user::NETDEV != 0 { ok &= o.push_word(b"_netdev"); }
        if !self.data.is_empty() { ok &= o.push_word(self.data.bytes()); }
        ok.then_some(o)
    }
}

fn octal(s: &[u8]) -> Option<u32> {
    let mut v = 0u32;
    for &c in s { if !(b'0'..=b'7').contains(&c) { return None; } v = v * 8 + (c - b'0') as u32; if v > 0o7777 { return None; } }
    Some(v)
}
