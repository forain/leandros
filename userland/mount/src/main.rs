//! mount(8): options, /etc/fstab, `mount -a`, `/sbin/mount.<type>` helpers and exit codes as in util-linux.
//!
//! The parsing is in `lib/mntopts` (host tests), the mount(2) calls in `leandros_libc::fstab`; init uses the same two.
#![no_std]
#![no_main]

extern crate leandros_libc;

use leandros_libc::fstab::{self, ms, user, Entry, Line, Name, Opts, Parsed};
use leandros_libc::loopdev;
use leandros_libc::{close, execve, fork, get_errno, geteuid, mkdir, open, wait4, write, STDERR_FILENO, STDOUT_FILENO};

/// Exit codes of mount(8).
mod ex {
    pub const OK: i32 = 0;
    pub const USAGE: i32 = 1;
    pub const SYSERR: i32 = 2;
    pub const FAIL: i32 = 32;
    pub const SOMEOK: i32 = 64;
}

const FSTAB: &[u8] = b"/etc/fstab\0";
const TEXT_MAX: usize = 65536;
static mut FSTAB_TEXT: [u8; TEXT_MAX] = [0; TEXT_MAX];
static mut MOUNTS_TEXT: [u8; TEXT_MAX * 2] = [0; TEXT_MAX * 2];

unsafe fn put(fd: i32, parts: &[&[u8]]) { for p in parts { if !p.is_empty() { write(fd, p.as_ptr(), p.len()); } } }
macro_rules! say { ($($p:expr),*) => { put(STDOUT_FILENO, &[$($p.as_ref()),*, b"\n"]) } }
macro_rules! warn { ($($p:expr),*) => { put(STDERR_FILENO, &[b"mount: ", $($p.as_ref()),*, b"\n"]) } }

unsafe fn cstr<'a>(p: *const u8) -> &'a [u8] {
    let mut n = 0;
    while *p.add(n) != 0 { n += 1; }
    core::slice::from_raw_parts(p, n)
}

fn errno_text(e: i32) -> &'static str {
    match e {
        1 => "permission denied",
        2 => "special device or file does not exist",
        6 | 19 => "unknown file system type, or no such device",
        12 => "out of memory",
        13 => "permission denied",
        16 => "already mounted or busy (a read-only remount: a file is open for writing)",
        20 => "mount point is not a directory",
        22 => "wrong file system type, bad option or bad superblock",
        30 => "cannot mount read-write: the device is write-protected",
        36 => "a name is too long",
        76 => "more than one disk matches",
        95 => "not supported (an f2fs image cannot be mounted from a file on f2fs, overlay or FUSE)",
        117 => "the file system is damaged",
        _ => "mount(2) failed",
    }
}

/// What the command line asks of every mount.
struct Conf<'a> {
    fake: bool,
    verbose: bool,
    sloppy: bool,
    nomtab: bool,
    /// -i: no /sbin/mount.<type>.
    internal: bool,
    /// The options given with -o, -r, -w ..., applied after those of fstab.
    opts: &'a Opts,
    envp: *const *const u8,
}

unsafe fn exists(p: *const u8) -> bool {
    const O_PATH: i32 = 0o10000000;
    let fd = open(p, O_PATH, 0);
    if fd >= 0 { close(fd); }
    fd >= 0
}

/// mkdir -p.
unsafe fn make_dirs(dir: &Name, mode: u32) {
    let mut p = Name::new();
    for c in dir.bytes().split(|&c| c == b'/').filter(|c| !c.is_empty()) {
        if !p.push(b"/") || !p.push(c) { return; }
        if !exists(p.as_ptr()) { mkdir(p.as_ptr(), mode as _); }
    }
}

/// The present mount at `dir`: the last line of /proc/self/mounts that names it.
unsafe fn mounted_at(dir: &[u8]) -> Option<Entry> {
    let text = fstab::read_text(b"/proc/self/mounts\0".as_ptr(), &mut *core::ptr::addr_of_mut!(MOUNTS_TEXT))?;
    let mut hit = None;
    for l in text.lines() {
        if let Line::Entry(e) = fstab::parse_line(l) { if e.mountpoint.bytes() == dir { hit = Some(e); } }
    }
    hit
}

/// The helper of `fstype`: `/sbin/mount.<type>`, or for `a.b` also `/sbin/mount.a`. The path, and whether the type was cut.
unsafe fn helper_for(fstype: &[u8]) -> Option<(Name, bool)> {
    if fstype.is_empty() || fstype.contains(&b'/') || matches!(fstype, b"none" | b"auto") { return None; }
    let short = fstype.iter().position(|&c| c == b'.').map(|i| &fstype[..i]);
    for (t, cut) in [(Some(fstype), false), (short, true)] {
        let Some(t) = t.filter(|t| !t.is_empty()) else { continue };
        for d in [&b"/sbin/mount."[..], b"/sbin/fs.d/mount.", b"/sbin/fs/mount."] {
            let mut p = Name::new();
            if p.push(d) && p.push(t) && exists(p.as_ptr()) { return Some((p, cut)); }
        }
    }
    None
}

/// Run `<helper> <spec> <dir> [-sfnv] [-o <options>] [-t <type>]`; its exit status is ours.
unsafe fn run_helper(path: &Name, spec: &Name, dir: &Name, ty: Option<&Name>, p: &Parsed, c: &Conf) -> i32 {
    let Some(o) = p.helper_options() else { warn!(dir.bytes(), ": the option list is too long"); return ex::USAGE };
    let mut argv = [core::ptr::null::<u8>(); 13];
    let mut n = 0;
    let mut add = |a: *const u8| { argv[n] = a; n += 1; };
    add(path.as_ptr());
    add(spec.as_ptr());
    add(dir.as_ptr());
    if c.sloppy { add(b"-s\0".as_ptr()); }
    if c.fake { add(b"-f\0".as_ptr()); }
    if c.nomtab { add(b"-n\0".as_ptr()); }
    if c.verbose { add(b"-v\0".as_ptr()); }
    add(b"-o\0".as_ptr());
    add(o.as_ptr());
    if let Some(t) = ty { add(b"-t\0".as_ptr()); add(t.as_ptr()); }
    let pid = fork();
    if pid < 0 { warn!(dir.bytes(), ": cannot start ", path.bytes()); return ex::SYSERR; }
    if pid == 0 {
        execve(path.as_ptr(), argv.as_ptr(), c.envp);
        warn!(dir.bytes(), ": cannot run ", path.bytes());
        leandros_libc::exit(ex::SYSERR);
    }
    let mut st = 0i32;
    loop {
        let r = wait4(pid, &mut st, 0, core::ptr::null_mut());
        if r == pid { break; }
        if r < 0 && get_errno() != 4 { return ex::SYSERR; } // not EINTR
    }
    if st & 0x7f == 0 { (st >> 8) & 0xff } else { ex::SYSERR }
}

/// Mount `spec` on `dir`: `base` are the options of fstab (or the present ones of a remount), then the command line's.
unsafe fn do_one(spec: &Name, dir: &Name, fstype: &Name, base: &[u8], c: &Conf) -> i32 {
    let mut p = Parsed::default();
    if let Err(e) = p.add(base).and_then(|_| p.add(c.opts.bytes())) { warn!(dir.bytes(), ": ", e.text(), "."); return ex::FAIL; }
    let plain = p.flags & (ms::BIND | ms::MOVE | ms::REMOUNT) == 0;

    if let Some(mode) = p.mkdir { if plain || p.flags & ms::BIND != 0 { make_dirs(dir, mode); } }
    // Before anything else, so that a missing directory is not taken for a missing device.
    if !exists(dir.as_ptr()) { warn!(dir.bytes(), ": mount point does not exist."); return ex::FAIL; }

    // nofail: a device that is not there is no failure (the mount point was looked at above). ENODEV is an unknown type,
    // but for /dev/root, which stands for a disk that is still to be found.
    let forgive = |p: &Parsed, spec: &Name, e: i32| p.user & user::NOFAIL != 0 && plain && (matches!(e, 2 | 6) || e == 19 && spec.bytes() == b"/dev/root");

    // `loop`: a loop device on the file is mounted instead. Kept open until the mount is done; it goes away with the last use.
    let (mut spec, mut _file) = (*spec, None);
    if plain && !c.fake {
        let asked_ro = p.flags & ms::RDONLY != 0;
        match loopdev::for_mount(spec.as_ptr(), &mut p) {
            Ok(None) => {}
            Ok(Some(a)) => {
                if !asked_ro && p.flags & ms::RDONLY != 0 { warn!(spec.bytes(), " can only be read, mounting read-only"); }
                spec = Name::new();
                let _ = spec.push(cstr(a.dev.as_ptr())); // (32 bytes)
                _file = Some(a);
            }
            Err(e) => {
                if forgive(&p, &spec, e) { return ex::OK; }
                let why = match e { 22 => "bad number in offset= or sizelimit=", 30 => "the file can only be read", 16 => "it has another loop device", _ => errno_text(e) };
                warn!(dir.bytes(), ": no loop device for ", spec.bytes(), ": ", why, ".");
                return ex::FAIL;
            }
        }
    }
    let spec = &spec;

    if !c.internal && p.flags & (ms::BIND | ms::MOVE) == 0 {
        if let Some((path, cut)) = helper_for(fstype.bytes()) {
            return run_helper(&path, spec, dir, if cut { Some(fstype) } else { None }, &p, c);
        }
    }
    if c.verbose { say!("mount: ", spec.bytes(), " on ", dir.bytes(), " type ", fstype.bytes(), "."); }
    if c.fake { return ex::OK; }
    let mut e = fstab::mount_steps(spec.as_ptr(), dir.as_ptr(), fstype.bytes(), &p);
    // A device or file system that can only be read answers EROFS (EACCES) to a read-write mount: say so and try again
    // read-only, unless `rw` was asked for by name. Never for a remount or a bind mount.
    if (e == 30 || e == 13) && plain && p.flags & ms::RDONLY == 0 && !p.rw {
        warn!(spec.bytes(), " is write-protected, mounting read-only");
        p.flags |= ms::RDONLY;
        e = fstab::mount_steps(spec.as_ptr(), dir.as_ptr(), fstype.bytes(), &p);
    }
    if e == 0 { return ex::OK; }
    if forgive(&p, spec, e) { return ex::OK; }
    if e == 1 && geteuid() != 0 { warn!(dir.bytes(), ": must be superuser to use mount."); return ex::USAGE; }
    warn!(dir.bytes(), ": ", errno_text(e), " (", spec.bytes(), ", type ", fstype.bytes(), ").");
    ex::FAIL
}

unsafe fn load_fstab(path: *const u8) -> Option<&'static str> {
    let t = fstab::read_text(path, &mut *core::ptr::addr_of_mut!(FSTAB_TEXT));
    if t.is_none() {
        let why: &str = match get_errno() { 27 => ": the file is too large", 22 => ": the file is not text", _ => ": cannot open or read it" };
        warn!(cstr(path), why);
    }
    t
}

/// `mount -a`: every entry of fstab, in the order of the file, that is not mounted yet and not `noauto`.
unsafe fn mount_all(path: *const u8, types: Option<&[u8]>, only: Option<&[u8]>, c: &Conf) -> i32 {
    let Some(text) = load_fstab(path) else { return ex::USAGE };
    let (mut ok, mut bad) = (0, 0);
    for (line, e) in fstab::entries(text) {
        let e = match e {
            Line::Skip => continue,
            // Reported and left out; the exit code is about the mounts.
            Line::Bad(why) => { warn!(cstr(path), ": ", why, " -- ignored: ", line); continue; }
            Line::Entry(e) => e,
        };
        if fstab::words(e.options.bytes()).fold(false, |no, w| match w { b"noauto" => true, b"auto" => false, _ => no }) { continue; }
        if types.map_or(false, |t| !fstab::type_matches(e.fstype.bytes(), t)) { continue; }
        if only.map_or(false, |o| !fstab::options_match(e.options.bytes(), o)) { continue; }
        // The root is always mounted already; its options take effect with `mount -o remount /`.
        if e.mountpoint.bytes() == b"/" || mounted_at(e.mountpoint.bytes()).is_some() {
            if c.verbose { say!(e.mountpoint.bytes(), " : already mounted"); }
            continue;
        }
        if do_one(&e.device, &e.mountpoint, &e.fstype, e.options.bytes(), c) == ex::OK { ok += 1; } else { bad += 1; }
    }
    if bad == 0 { ex::OK } else if ok == 0 { ex::FAIL } else { ex::SOMEOK }
}

/// `mount` with no arguments: the mounts as /proc/self/mountinfo shows them.
unsafe fn list(types: Option<&[u8]>) -> i32 {
    let Some(text) = fstab::read_text(b"/proc/self/mountinfo\0".as_ptr(), &mut *core::ptr::addr_of_mut!(MOUNTS_TEXT)) else {
        warn!("cannot read /proc/self/mountinfo");
        return ex::SYSERR;
    };
    for l in text.lines() {
        let Some((left, right)) = l.split_once(" - ") else { continue };
        let (mut f, mut g) = (left.split(' ').skip(4), right.split(' '));
        let (Some(mp), Some(opts), Some(ty), Some(dev)) = (f.next(), f.next(), g.next(), g.next()) else { continue };
        if types.map_or(false, |t| !fstab::type_matches(ty.as_bytes(), t)) { continue; }
        let (Some(mp), Some(dev)) = (fstab::unescape::<4096>(mp.as_bytes()), fstab::unescape::<4096>(dev.as_bytes())) else { continue };
        say!(dev.bytes(), " on ", mp.bytes(), " type ", ty, " (", opts, ")");
    }
    ex::OK
}

const USAGE: &str = "usage: mount [-t type]
       mount -a [-t types] [-O options] [-o options]
       mount [-firsvwn] [-t type] [-o options] <source> <directory>
       mount [-o options] <source>|<directory>          (the rest from /etc/fstab)
       mount -o remount[,options] <directory>
       mount --bind|--rbind|--move <directory> <directory>
       -i: do not run /sbin/mount.<type>   -T file: instead of /etc/fstab";

unsafe fn usage(what: &[&[u8]]) -> i32 {
    if !what.is_empty() { put(STDERR_FILENO, &[b"mount: "]); put(STDERR_FILENO, what); put(STDERR_FILENO, &[b"\n"]); }
    put(STDERR_FILENO, &[USAGE.as_bytes(), b"\n"]);
    ex::USAGE
}

/// A name of the command line. One that is too long is refused: cut off, it would name another file.
unsafe fn name(p: &[u8]) -> Option<Name> {
    let mut n = Name::new();
    if n.push(p) { Some(n) } else { warn!("name too long: ", p); None }
}

/// The directory as the mount table names it (no trailing slashes; relative names stay for the kernel to resolve).
fn trim(p: &[u8]) -> &[u8] {
    let mut p = p;
    while p.len() > 1 && p[p.len() - 1] == b'/' { p = &p[..p.len() - 1]; }
    p
}

#[no_mangle]
pub unsafe extern "C" fn main(argc: i32, argv: *const *const u8, envp: *const *const u8) -> i32 {
    let arg = |i: i32| -> Option<&'static [u8]> { if i < argc { Some(cstr(*argv.offset(i as isize))) } else { None } };
    let (mut all, mut fake, mut verbose, mut sloppy, mut nomtab, mut internal) = (false, false, false, false, false, false);
    let mut types: Option<&[u8]> = None;
    let mut only: Option<&[u8]> = None;
    let mut table: *const u8 = FSTAB.as_ptr();
    let mut opts = Opts::new();
    let mut pos: [&[u8]; 2] = [b""; 2];
    let mut npos = 0;
    let mut more = true; // until "--"
    let mut i = 1;
    while let Some(a) = arg(i) {
        i += 1;
        if !more || a.len() < 2 || a[0] != b'-' {
            if npos == 2 { return usage(&[b"too many arguments"]); }
            pos[npos] = a;
            npos += 1;
            continue;
        }
        // Options that stand for a word of -o.
        let word: &[u8] = match a {
            b"--" => { more = false; continue; }
            b"--bind" | b"-B" => b"bind",
            b"--rbind" | b"-R" => b"rbind",
            b"--move" | b"-M" => b"move",
            b"--read-only" => b"ro",
            b"--rw" | b"--read-write" => b"rw",
            b"--make-shared" => b"shared", b"--make-rshared" => b"rshared",
            b"--make-slave" => b"slave", b"--make-rslave" => b"rslave",
            b"--make-private" => b"private", b"--make-rprivate" => b"rprivate",
            b"--make-unbindable" => b"unbindable", b"--make-runbindable" => b"runbindable",
            _ => b"",
        };
        if !word.is_empty() { if !opts.push_word(word) { return usage(&[b"the option list is too long"]); } continue; }
        if a.starts_with(b"--") {
            // Long names with an argument take it as `--name=x` or as the next word.
            let (n, mut v) = match a.iter().position(|&c| c == b'=') { Some(k) => (&a[..k], Some(&a[k + 1..])), None => (a, None) };
            let takes = matches!(n, b"--types" | b"--options" | b"--test-opts" | b"--fstab");
            if takes && v.is_none() { v = arg(i); i += 1; }
            match (n, v) {
                (b"--types", Some(v)) => types = Some(v),
                (b"--options", Some(v)) => if !v.is_empty() && !opts.push_word(v) { return usage(&[b"the option list is too long"]); },
                (b"--test-opts", Some(v)) => only = Some(v),
                (b"--fstab", Some(v)) => table = v.as_ptr(), // the tail of an argument: NUL-terminated
                (b"--all", None) => all = true,
                (b"--fake", None) => fake = true,
                (b"--verbose", None) => verbose = true,
                (b"--no-mtab", None) => nomtab = true,
                (b"--internal-only", None) => internal = true,
                (b"--help", None) => { say!(USAGE); return ex::OK; }
                _ => return usage(&[b"unknown option or missing argument: ", a]),
            }
            continue;
        }
        // Short options, several in one word (`-fv`, `-oro`, `-ttmpfs`).
        let mut k = 1;
        while k < a.len() {
            let f = a[k];
            k += 1;
            if matches!(f, b't' | b'o' | b'O' | b'T') {
                let v = if k < a.len() { &a[k..] } else { let v = arg(i); i += 1; match v { Some(v) => v, None => return usage(&[b"missing argument of ", a]) } };
                match f {
                    b't' => types = Some(v),
                    b'O' => only = Some(v),
                    b'T' => table = v.as_ptr(),
                    _ => if !v.is_empty() && !opts.push_word(v) { return usage(&[b"the option list is too long"]); },
                }
                break;
            }
            let fits = match f {
                b'a' => { all = true; true }
                b'f' => { fake = true; true }
                b'v' => { verbose = true; true }
                b'n' => { nomtab = true; true }
                b's' => { sloppy = true; true }
                b'i' => { internal = true; true }
                b'r' => opts.push_word(b"ro"),
                b'w' => opts.push_word(b"rw"),
                b'B' => opts.push_word(b"bind"),
                b'R' => opts.push_word(b"rbind"),
                b'M' => opts.push_word(b"move"),
                b'h' => { say!(USAGE); return ex::OK; }
                _ => return usage(&[b"unknown option ", a]),
            };
            if !fits { return usage(&[b"the option list is too long"]); }
        }
    }
    let c = Conf { fake, verbose, sloppy, nomtab, internal, opts: &opts, envp };
    if all {
        if npos != 0 { return usage(&[b"-a takes no names"]); }
        return mount_all(table, types, only, &c);
    }
    let mut cmd = Parsed::default();
    if let Err(e) = cmd.add(opts.bytes()) { return usage(&[e.text().as_bytes()]); }
    match npos {
        0 if opts.is_empty() => return list(types),
        0 => return usage(&[]),
        _ => {}
    }
    let (Some(first), Some(second)) = (name(pos[0]), name(pos[1])) else { return ex::USAGE };
    let mut fstype = match name(types.unwrap_or(b"")) { Some(t) => t, None => return ex::USAGE };
    let or = |t: &mut Name, d: &[u8]| { if t.is_empty() { let _ = t.push(d); } };
    if npos == 2 {
        // f2fs is the file system of our own volumes; other types are named (or `auto`).
        or(&mut fstype, if cmd.flags & (ms::BIND | ms::MOVE) != 0 { b"none" } else { b"f2fs" });
        return do_one(&first, &second, &fstype, b"", &c);
    }
    // One name: --make-..., or an entry of fstab, or (remount) what is mounted there.
    let dir = trim(pos[0]);
    if cmd.propagation != 0 && cmd.flags == 0 && cmd.data.is_empty() {
        let e = fstab_propagation(&first, cmd.propagation);
        if e != 0 { warn!(dir, ": ", errno_text(e), "."); return ex::FAIL; }
        return ex::OK;
    }
    let mut hit = None;
    if let Some(text) = if exists(table) { load_fstab(table) } else { None } {
        for l in text.lines() {
            if let Line::Entry(e) = fstab::parse_line(l) {
                if hit.is_none() && !e.is_ignored() && (e.mountpoint.bytes() == dir || e.device.bytes() == pos[0]) { hit = Some(e); }
            }
        }
    }
    let remount = cmd.flags & ms::REMOUNT != 0;
    if hit.is_none() && remount { hit = mounted_at(dir); }
    match hit {
        Some(e) => {
            or(&mut fstype, e.fstype.bytes());
            do_one(&e.device, &e.mountpoint, &fstype, e.options.bytes(), &c)
        }
        // A relative name, or a place the mount table spells differently: the kernel knows it.
        None if remount => { or(&mut fstype, b"none"); do_one(&{ let mut n = Name::new(); let _ = n.push(b"none"); n }, &first, &fstype, b"", &c) }
        None => { warn!(pos[0], ": can't find in ", cstr(table), "."); ex::USAGE }
    }
}

unsafe fn fstab_propagation(dir: &Name, flags: usize) -> i32 {
    let r = leandros_libc::mount(b"none\0".as_ptr(), dir.as_ptr(), b"none\0".as_ptr(), flags, core::ptr::null());
    if r < 0 { get_errno() } else { 0 }
}
