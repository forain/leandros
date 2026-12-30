//! kmod - Linux-compatible kernel module tools in one multi-call binary, the tool picked by argv[0]
//! (the image hardlinks the names to it), as kmod and busybox do.
//!
//! ```text
//! modprobe [-rnqvfibDRc] [-C CONF] [-a] NAME|ALIAS|PATH [params]   load (soft dependencies first) or remove (-r)
//! rmmod [-fwsv] NAME...                             delete_module (-w: retry while in use)
//! insmod PATH [params]                              finit_module of one file
//! lsmod                                             /proc/modules in the Linux lsmod layout
//! modinfo [-F FIELD] [-0] NAME|PATH...              header fields, aliases and soft dependencies
//! depmod [...]                                      accepted, does nothing (no modules.dep here)
//! kmod list | kmod TOOL ...                         kmod's own front end
//! ```
//!
//! Modules are `<name>.kmod` files in `/lib/modules/<kernel build-id>/` (else `/run/modules/<id>/`, the
//! initrd copy init stages). `-` and `_` in names are equal. An argument that is not a module name is
//! resolved through `modules.alias` as a Linux modalias (`pci:v...d...`, `usb:v...p...`, `of:N*T*C<compat>`,
//! `fs-<type>`, `char-major-<M>-<m>`). Soft dependencies come from `modules.softdep`. modprobe reads the
//! modprobe.d directories (`lib/modconf`): alias, options, install, remove, blacklist and softdep lines. Module parameters go to
//! the kernel with the module (`/sys/module/<name>/parameters`).
//! Exit status: 0 ok, 1 error, 2 usage.

#![no_std]
#![no_main]

extern crate alloc;
extern crate leandros_libc;

use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;
use leandros_libc::syscall::{nr, syscall1, syscall2, syscall3, syscall4};

#[cfg(target_arch = "x86_64")] const SYS_DELETE_MODULE: usize = 176;
#[cfg(target_arch = "x86_64")] const SYS_FINIT_MODULE: usize = 313;
#[cfg(target_arch = "aarch64")] const SYS_DELETE_MODULE: usize = 106;
#[cfg(target_arch = "aarch64")] const SYS_FINIT_MODULE: usize = 273;

const O_NONBLOCK: usize = 0o4000;
const O_TRUNC: usize = 0o1000;
const ENOENT: i32 = 2;
/// The module is in use (Linux EWOULDBLOCK).
const EAGAIN: i32 = 11;
const EEXIST: i32 = 17;
const AT_FDCWD: usize = -100isize as usize;

// ---- output and syscalls --------------------------------------------------------------------------------

fn put(fd: usize, s: &str) {
    let b = s.as_bytes();
    let mut off = 0;
    while off < b.len() {
        let r = unsafe { syscall3(nr::WRITE, fd, b[off..].as_ptr() as usize, b.len() - off) };
        if r <= 0 { break; }
        off += r as usize;
    }
}
fn out(s: &str) { put(1, s); }
fn err(s: &str) { put(2, s); }

fn cstr(s: &str) -> Vec<u8> { let mut v = s.as_bytes().to_vec(); v.push(0); v }

fn open_ro(path: &str) -> Result<usize, i32> {
    let p = cstr(path);
    let r = unsafe { syscall4(nr::OPENAT, AT_FDCWD, p.as_ptr() as usize, 0o2000000, 0) };
    if r < 0 { Err(-r as i32) } else { Ok(r as usize) }
}
fn close(fd: usize) { unsafe { syscall1(nr::CLOSE, fd); } }

fn read_file(path: &str, max: usize) -> Result<Vec<u8>, i32> {
    let fd = open_ro(path)?;
    let mut v: Vec<u8> = Vec::new();
    let mut buf = [0u8; 4096];
    while v.len() < max {
        let r = unsafe { syscall3(nr::READ, fd, buf.as_mut_ptr() as usize, buf.len()) };
        if r < 0 { close(fd); return Err(-r as i32); }
        if r == 0 { break; }
        v.extend_from_slice(&buf[..r as usize]);
    }
    close(fd);
    Ok(v)
}
fn read_text(path: &str) -> Option<String> {
    read_file(path, 4 << 20).ok().map(|b| String::from_utf8_lossy(&b).into_owned())
}

fn finit(path: &str, params: &str) -> Result<(), i32> {
    let p = cstr(params);
    let fd = open_ro(path)?;
    let r = unsafe { syscall3(SYS_FINIT_MODULE, fd, p.as_ptr() as usize, 0) };
    close(fd);
    if r < 0 { Err(-r as i32) } else { Ok(()) }
}
fn delete(name: &str, flags: usize) -> Result<(), i32> {
    let n = cstr(name);
    let r = unsafe { syscall2(SYS_DELETE_MODULE, n.as_ptr() as usize, flags) };
    if r < 0 { Err(-r as i32) } else { Ok(()) }
}
fn sleep_ms(ms: u32) { unsafe { leandros_libc::usleep(ms * 1000); } }

fn strerror(e: i32) -> &'static str {
    match e {
        1 => "Operation not permitted",
        2 => "No such file or directory",
        5 => "Input/output error",
        8 => "Exec format error",
        9 => "Bad file descriptor",
        11 => "Resource temporarily unavailable",
        12 => "Cannot allocate memory",
        13 => "Permission denied",
        14 => "Bad address",
        16 => "Device or resource busy",
        17 => "File exists",
        19 => "No such device",
        21 => "Is a directory",
        22 => "Invalid argument",
        35 => "Resource deadlock avoided",
        38 => "Function not implemented",
        _ => "Unknown error",
    }
}

// ---- module files, /proc/modules, aliases ---------------------------------------------------------------

/// `foo-bar.kmod`, `/x/foo-bar.kmod` or `foo-bar` -> `foo_bar`.
fn norm(s: &str) -> String {
    let base = s.rsplit('/').next().unwrap_or(s);
    let base = base.strip_suffix(".kmod").unwrap_or(base);
    base.replace('-', "_")
}

fn build_id() -> String {
    read_text("/proc/kmod_buildid").map(|s| s.trim().to_string()).unwrap_or_default()
}
fn moddirs() -> Vec<String> {
    let id = build_id();
    if id.is_empty() { return Vec::new(); }
    alloc::vec![format!("/lib/modules/{}", id), format!("/run/modules/{}", id)]
}
fn first_file(name: &str) -> Option<String> {
    for d in moddirs() {
        let p = format!("{}/{}", d, name);
        if let Ok(fd) = open_ro(&p) { close(fd); return Some(p); }
    }
    None
}
fn find_module(name: &str) -> Option<String> { first_file(&format!("{}.kmod", name)) }
fn dir_hint() -> String {
    let id = build_id();
    if id.is_empty() { "/lib/modules/<build-id> (/proc/kmod_buildid unreadable)".to_string() } else { format!("/lib/modules/{}", id) }
}

struct Loaded { name: String, size: u64, refs: String, deps: String, failed: bool }
fn loaded() -> Vec<Loaded> {
    let mut v = Vec::new();
    for l in read_text("/proc/modules").unwrap_or_default().lines() {
        let f: Vec<&str> = l.split_ascii_whitespace().collect();
        if f.len() < 3 { continue; }
        v.push(Loaded { name: f[0].to_string(), size: f[1].parse().unwrap_or(0), refs: f[2].to_string(),
                        deps: f.get(3).map(|s| s.to_string()).unwrap_or_else(|| "-".into()),
                        failed: f.get(4) == Some(&"Failed") });
    }
    v
}
/// The kernel lists `name`, also as a module whose start failed.
fn is_listed(name: &str) -> bool { loaded().iter().any(|m| m.name == name) }
fn is_loaded(name: &str) -> bool { loaded().iter().any(|m| m.name == name && !m.failed) }

fn read_in_dirs(file: &str) -> Option<String> {
    for d in moddirs() { if let Some(t) = read_text(&format!("{}/{}", d, file)) { return Some(t); } }
    None
}

/// One `modules.alias` line.
struct Alias { kind: String, f: Vec<String>, module: String }
fn aliases() -> Vec<Alias> {
    let mut v = Vec::new();
    for l in read_in_dirs("modules.alias").unwrap_or_default().lines() {
        let t: Vec<&str> = l.split_ascii_whitespace().collect();
        if t.len() < 3 { continue; }
        v.push(Alias { kind: t[0].to_string(), f: t[1..t.len() - 1].iter().map(|s| s.to_string()).collect(), module: norm(t[t.len() - 1]) });
    }
    v
}

/// Fixed-width hex fields of a modalias body: `keys` longest first; `*` or a missing key is unknown.
fn fields(body: &str, keys: &[(&str, usize)]) -> Vec<(String, Option<u32>)> {
    let b = body.as_bytes();
    let mut i = 0;
    let mut out_v: Vec<(String, Option<u32>)> = Vec::new();
    'o: while i < b.len() {
        if b[i] == b'*' { i += 1; continue; }
        for (k, w) in keys {
            if body[i..].starts_with(k) && body.len() >= i + k.len() + w {
                let h = &body[i + k.len()..i + k.len() + w];
                out_v.push((k.to_string(), u32::from_str_radix(h, 16).ok()));
                i += k.len() + w;
                continue 'o;
            }
        }
        i += 1;
    }
    out_v
}
fn field(fs: &[(String, Option<u32>)], k: &str) -> Option<u32> { fs.iter().find(|f| f.0 == k).and_then(|f| f.1) }
fn hexany(t: &str) -> Option<u32> { if t == "*" { None } else { u32::from_str_radix(t, 16).ok() } }
fn eq_any(want: Option<u32>, have: Option<u32>, mask: u32) -> bool {
    match (want, have) { (None, _) => true, (Some(w), Some(h)) => (w & mask) == (h & mask), (Some(_), None) => false }
}

/// Modules whose alias lines match a Linux modalias string, in file order, without duplicates.
fn resolve_alias(s: &str) -> Vec<String> {
    let mut hit: Vec<String> = Vec::new();
    let mut add = |m: &str| if !hit.iter().any(|h| h == m) { hit.push(m.to_string()); };
    let als = aliases();
    if let Some(b) = s.strip_prefix("pci:") {
        let f = fields(b, &[("sv", 8), ("sd", 8), ("bc", 2), ("sc", 2), ("v", 8), ("d", 8), ("i", 2)]);
        let (v, d) = (field(&f, "v"), field(&f, "d"));
        let cls = match (field(&f, "bc"), field(&f, "sc"), field(&f, "i")) { (Some(a), Some(b), Some(c)) => Some(a << 16 | b << 8 | c), _ => None };
        for a in als.iter().filter(|a| a.kind == "pci") {
            let (av, ad) = (a.f.first().map(|x| hexany(x)).unwrap_or(None), a.f.get(1).map(|x| hexany(x)).unwrap_or(None));
            let ok = if a.f.len() >= 4 {
                let (cl, m) = (hexany(&a.f[2]).unwrap_or(0), hexany(&a.f[3]).unwrap_or(0));
                eq_any(av, v, 0xffff) && eq_any(ad, d, 0xffff) && cls.map_or(false, |c| (c & m) == (cl & m))
            } else { v.is_some() && d.is_some() && eq_any(av, v, 0xffff) && eq_any(ad, d, 0xffff) };
            if ok { add(&a.module); }
        }
    } else if let Some(b) = s.strip_prefix("usb:") {
        let f = fields(b, &[("dsc", 2), ("isc", 2), ("dc", 2), ("dp", 2), ("ic", 2), ("ip", 2), ("in", 2), ("v", 4), ("p", 4), ("d", 4)]);
        let (v, p) = (field(&f, "v"), field(&f, "p"));
        let intf = match (field(&f, "ic"), field(&f, "isc"), field(&f, "ip")) { (Some(a), Some(b), Some(c)) => Some([a, b, c]), _ => None };
        if let Some(intf) = intf {
            // The line that takes anything (usbfs) comes last.
            for any in [false, true] {
                for a in als.iter().filter(|a| a.kind == "usb" && modconf::usb_any(&a.f) == any && modconf::usb_match(&a.f, [v, p], intf)) { add(&a.module); }
            }
        }
    } else if let Some(b) = s.strip_prefix("of:") {
        let compat = b.find('C').map(|i| &b[i + 1..]).unwrap_or(b);
        for a in als.iter().filter(|a| a.kind == "of" && a.f.first().map_or(false, |c| c == compat)) { add(&a.module); }
    } else if let Some(t) = s.strip_prefix("fs-") {
        for a in als.iter().filter(|a| a.kind == "fs" && a.f.first().map_or(false, |c| c == t)) { add(&a.module); }
    } else if let Some(r) = s.strip_prefix("char-major-") {
        let mut it = r.splitn(2, '-');
        let (ma, mi) = (it.next().unwrap_or(""), it.next().unwrap_or(""));
        for a in als.iter().filter(|a| a.kind == "char" && a.f.len() >= 2 && a.f[0] == ma && (mi == "*" || a.f[1] == mi)) { add(&a.module); }
    }
    hit
}

/// modalias strings for one alias line (modinfo).
fn modalias_of(a: &Alias) -> Option<String> {
    let h = |t: &str, w: usize| match hexany(t) { Some(v) => format!("{:0w$X}", v, w = w), None => "*".to_string() };
    match a.kind.as_str() {
        "pci" if a.f.len() >= 2 => {
            let cls = if a.f.len() >= 4 { match (hexany(&a.f[2]), hexany(&a.f[3])) {
                (Some(c), Some(m)) => format!("{}{}{}", if m >> 16 & 0xff == 0xff { format!("bc{:02X}", c >> 16 & 0xff) } else { "bc*".into() },
                    if m >> 8 & 0xff == 0xff { format!("sc{:02X}", c >> 8 & 0xff) } else { "sc*".into() },
                    if m & 0xff == 0xff { format!("i{:02X}", c & 0xff) } else { "i*".into() }),
                _ => "bc*sc*i*".into() } } else { "bc*sc*i*".into() };
            Some(format!("pci:v{}d{}sv*sd*{}", h(&a.f[0], 8), h(&a.f[1], 8), cls))
        }
        "usb" if a.f.len() >= 5 => Some(format!("usb:v{}p{}d*dc*dsc*dp*ic{}isc{}ip{}in*", h(&a.f[0], 4), h(&a.f[1], 4), h(&a.f[2], 2), h(&a.f[3], 2), h(&a.f[4], 2))),
        "of" if !a.f.is_empty() => Some(format!("of:N*T*C{}", a.f[0])),
        "fs" if !a.f.is_empty() => Some(format!("fs-{}", a.f[0])),
        "char" if a.f.len() >= 2 => Some(format!("char-major-{}-{}", a.f[0], a.f[1])),
        _ => None,
    }
}

fn softdeps(name: &str) -> Vec<String> {
    let mut v = Vec::new();
    for l in read_in_dirs("modules.softdep").unwrap_or_default().lines() {
        if let Some((n, rest)) = l.split_once(':') {
            if norm(n.trim()) == name { v.extend(rest.split_ascii_whitespace().map(norm)); }
        }
    }
    v
}

// ---- modprobe -------------------------------------------------------------------------------------------

/// Names of the files in directory `path` (none when it is missing).
fn list_dir(path: &str) -> Vec<String> {
    let mut v = Vec::new();
    let Ok(fd) = open_ro(path) else { return v };
    let mut b = [0u8; 4096];
    loop {
        let n = unsafe { leandros_libc::getdents64(fd as i32, b.as_mut_ptr(), b.len()) };
        if n <= 0 { break; }
        let mut o = 0usize;
        while o + 19 < n as usize {
            let len = u16::from_le_bytes([b[o + 16], b[o + 17]]) as usize;
            if len < 20 || o + len > n as usize { break; }
            let name = &b[o + 19..o + len];
            let name = &name[..name.iter().position(|&c| c == 0).unwrap_or(name.len())];
            v.push(String::from_utf8_lossy(name).into_owned());
            o += len;
        }
    }
    close(fd);
    v
}

/// The modprobe.d configuration: of `only` (`-C`, a file or a directory) or of the usual directories, plus the command line's
/// blacklist.
fn config(only: Option<&str>) -> modconf::Conf {
    let mut c = modconf::Conf::default();
    let dirs: Vec<&str> = match only { Some(p) => alloc::vec![p], None => modconf::DIRS.to_vec() };
    let mut found = Vec::new();
    for (i, d) in dirs.iter().enumerate() { found.extend(list_dir(d).into_iter().map(|n| (i, n))); }
    let mut files: Vec<String> = modconf::order(found).into_iter().map(|(i, n)| format!("{}/{}", dirs[i], n)).collect();
    // `-C FILE`: reading a directory as a file fails, so only a file gets here with text.
    if let (true, Some(p)) = (files.is_empty(), only) { files.push(p.to_string()); }
    for f in files {
        let Some(t) = read_text(&f) else { continue };
        for no in c.parse(&t) { err(&format!("modprobe: WARNING: {} line {}: ignoring bad line\n", f, no)); }
    }
    c.cmdline(&read_text("/proc/cmdline").unwrap_or_default());
    c
}

struct Opts {
    remove: bool, dry: bool, quiet: bool, verbose: bool, all: bool,
    /// -i: no install/remove commands for the named modules.
    ignore_cmds: bool,
    /// -b: the blacklist holds for module names too, not only for aliases.
    blacklist: bool,
    /// --first-time: fail when there is nothing to do.
    first_time: bool,
    /// -D: print what would be loaded, loaded or not.
    show_deps: bool,
    conf: modconf::Conf,
    env: *const *const u8,
}

impl Opts {
    /// Soft dependencies of `name`: (loaded before it, loaded after it). A modprobe.d line replaces the image's.
    fn softdeps(&self, name: &str) -> (Vec<String>, Vec<String>) {
        match self.conf.softdep_of(name) { Some((a, b)) => (a.to_vec(), b.to_vec()), None => (softdeps(name), Vec::new()) }
    }

    /// Run the `install` / `remove` command of a module through the shell. Err when it fails.
    fn command(&self, name: &str, what: &str, cmd: &str, args: &str) -> Result<(), i32> {
        let line = cmd.replace("$CMDLINE_OPTS", args);
        if self.verbose || self.dry { out(&format!("{} {}\n", what, line)); }
        if self.dry { return Ok(()); }
        let (sh, c, line, var) = (cstr("/bin/sh"), cstr("-c"), cstr(&line), cstr(&format!("MODPROBE_MODULE={}", name)));
        let argv = [sh.as_ptr(), c.as_ptr(), line.as_ptr(), core::ptr::null()];
        let mut env: Vec<*const u8> = Vec::new();
        unsafe {
            let mut p = self.env;
            while !p.is_null() && !(*p).is_null() { env.push(*p); p = p.add(1); }
        }
        env.push(var.as_ptr());
        env.push(core::ptr::null());
        let mut st = 0i32;
        unsafe {
            let pid = leandros_libc::fork();
            if pid == 0 {
                leandros_libc::execve(sh.as_ptr(), argv.as_ptr(), env.as_ptr());
                leandros_libc::exit(127);
            }
            if pid < 0 || leandros_libc::wait4(pid, &mut st, 0, core::ptr::null_mut()) != pid { return Err(5); }
        }
        if st == 0 { return Ok(()); }
        err(&format!("modprobe: ERROR: Error running {} command '{}' for module {}: retcode {}\n", what, cmd, name, st >> 8 & 0xff));
        Err(22)
    }
}

/// Load `name` (from `path`; empty = it only has an install command) after its soft dependencies. `args`: module parameters.
fn load_one(o: &Opts, name: &str, path: &str, args: &str, depth: usize, stack: &mut Vec<String>) -> Result<(), i32> {
    if stack.iter().any(|s| s == name) { return Ok(()); }
    let there = is_loaded(name);
    if there && depth == 0 && o.first_time {
        err(&format!("modprobe: ERROR: could not insert '{}': Module already in kernel\n", name));
        return Err(EEXIST);
    }
    let (pre, post) = if depth < 4 { o.softdeps(name) } else { (Vec::new(), Vec::new()) };
    stack.push(name.to_string());
    let dep = |list: &[String], stack: &mut Vec<String>| for d in list {
        if is_loaded(d) && !o.show_deps { continue; }
        match find_module(d) {
            Some(p) => { let _ = load_one(o, d, &p, "", depth + 1, stack); }
            None if o.conf.install_of(d).is_some() => { let _ = load_one(o, d, "", "", depth + 1, stack); }
            None => if o.verbose { err(&format!("modprobe: soft dependency {} of {} not found\n", d, name)); },
        }
    };
    dep(&pre, stack);
    let r = insert(o, name, path, args, depth, there);
    if r.is_ok() { dep(&post, stack); }
    stack.pop();
    r
}

fn insert(o: &Opts, name: &str, path: &str, args: &str, depth: usize, there: bool) -> Result<(), i32> {
    if there && !o.dry { return Ok(()); }
    if let Some(cmd) = o.conf.install_of(name).filter(|_| depth > 0 || !o.ignore_cmds) { return o.command(name, "install", cmd, args); }
    let opts = format!("{} {}", o.conf.options_of(name), args);
    let opts = opts.trim();
    if path.is_empty() { return Err(ENOENT); }
    if o.verbose || o.dry { out(&format!("insmod {}{}{}\n", path, if opts.is_empty() { "" } else { " " }, opts)); }
    if o.dry { return Ok(()); }
    match finit(path, opts) {
        Ok(()) => Ok(()),
        Err(EEXIST) if is_loaded(name) || !is_listed(name) => Ok(()),
        Err(e) => {
            if !o.quiet || e != ENOENT { err(&format!("modprobe: ERROR: could not insert '{}': {}\n", name, strerror(e))); }
            Err(e)
        }
    }
}

/// Remove `name`, then the soft dependencies nobody needs any more (those are left alone, silently, when they are in use).
fn remove_one(o: &Opts, name: &str, depth: usize) -> Result<(), i32> {
    if !o.dry && !is_listed(name) {
        if !o.first_time || depth > 0 { return Ok(()); }
        err(&format!("modprobe: FATAL: Module {} is not in kernel.\n", name));
        return Err(ENOENT);
    }
    if let Some(cmd) = o.conf.remove_of(name).filter(|_| depth > 0 || !o.ignore_cmds) { return o.command(name, "remove", cmd, ""); }
    let (pre, post) = if depth < 4 { o.softdeps(name) } else { (Vec::new(), Vec::new()) };
    remove_unused(o, &post, name, depth);
    if o.verbose || o.dry { out(&format!("rmmod {}\n", name)); }
    if !o.dry {
        if let Err(e) = delete(name, O_NONBLOCK) {
            if depth > 0 { return Err(e); }
            if e == EAGAIN { err(&format!("modprobe: FATAL: Module {} is in use.\n", name)); }
            else { err(&format!("modprobe: ERROR: could not remove '{}': {}\n", name, strerror(e))); }
            return Err(e);
        }
    }
    remove_unused(o, &pre, name, depth);
    Ok(())
}

/// Remove those of `deps` that no loaded module other than `gone` has as a soft dependency. `/proc/modules` counts registrations,
/// not users, so whether one is in use is for the kernel to say (EAGAIN).
fn remove_unused(o: &Opts, deps: &[String], gone: &str, depth: usize) {
    for d in deps {
        let mods = loaded();
        if !mods.iter().any(|m| m.name == *d) { continue; }
        if mods.iter().any(|m| m.name != gone && m.name != *d && { let (a, b) = o.softdeps(&m.name); a.contains(d) || b.contains(d) }) { continue; }
        let _ = remove_one(o, d, depth + 1);
    }
}

fn modprobe(args: &[String], env: *const *const u8) -> i32 {
    let mut o = Opts { remove: false, dry: false, quiet: false, verbose: false, all: false, ignore_cmds: false, blacklist: false,
                       first_time: false, show_deps: false, conf: modconf::Conf::default(), env };
    let (mut resolve, mut showconf) = (false, false);
    let mut only: Option<String> = None;
    let mut names: Vec<&str> = Vec::new();
    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_str();
        if a == "--" { names.extend(args[i + 1..].iter().map(|s| s.as_str())); break; }
        if let Some(l) = a.strip_prefix("--") {
            let (l, val) = match l.split_once('=') { Some((l, v)) => (l, Some(v.to_string())), None => (l, None) };
            match l {
                "remove" => o.remove = true,
                "dry-run" | "show" => o.dry = true,
                "quiet" => o.quiet = true,
                "verbose" => o.verbose = true,
                "all" => o.all = true,
                "ignore-install" | "ignore-remove" => o.ignore_cmds = true,
                "use-blacklist" => o.blacklist = true,
                "first-time" => o.first_time = true,
                "show-depends" => { o.dry = true; o.show_deps = true; }
                "resolve-alias" => resolve = true,
                "showconfig" => showconf = true,
                "force" | "syslog" | "dump-modversions" | "force-vermagic" | "force-modversion" => {}
                "config" | "dirname" | "set-version" | "moduledir" => {
                    let v = match val { Some(v) => Some(v), None => { i += 1; args.get(i).cloned() } };
                    if l == "config" { only = v; }
                }
                "version" => { out("kmod version 1 (LeandrOS)\n"); return 0; }
                "help" => { out(USAGE_PROBE); return 0; }
                _ => { err(&format!("modprobe: unrecognized option '{}'\n", a)); return 2; }
            }
        } else if a.len() > 1 && a.starts_with('-') && names.is_empty() {
            for (k, c) in a.char_indices().skip(1) {
                match c {
                    'r' => o.remove = true,
                    'n' => o.dry = true,
                    'q' => o.quiet = true,
                    'v' => o.verbose = true,
                    'a' => o.all = true,
                    'i' => o.ignore_cmds = true,
                    'b' => o.blacklist = true,
                    'D' => { o.dry = true; o.show_deps = true; }
                    'R' => resolve = true,
                    'c' => showconf = true,
                    'f' | 's' | 'l' => {}
                    // The value is the rest of the word or the next one.
                    'C' | 'd' | 'S' => {
                        let v = if k + 1 < a.len() { Some(a[k + 1..].to_string()) } else { i += 1; args.get(i).cloned() };
                        if c == 'C' { only = v; }
                        break;
                    }
                    'V' => { out("kmod version 1 (LeandrOS)\n"); return 0; }
                    'h' => { out(USAGE_PROBE); return 0; }
                    _ => { err(&format!("modprobe: invalid option -- '{}'\n", c)); return 2; }
                }
            }
        } else {
            names.push(a);
            if !o.all { names.extend(args[i + 1..].iter().map(|s| s.as_str())); break; }
        }
        i += 1;
    }
    o.conf = config(only.as_deref());
    if showconf { show_config(&o.conf); return 0; }
    if names.is_empty() { err(USAGE_PROBE); return 2; }
    let many = o.all || o.remove;
    let targets: Vec<&str> = if many { names.clone() } else { names[..1].to_vec() };
    let params = if many { String::new() } else { names[1..].iter().map(|a| quoted(a)).collect::<Vec<_>>().join(" ") };
    let mut rc = 0;
    for t in targets {
        // path
        if t.contains('/') {
            let n = norm(t);
            let r = if o.remove { remove_one(&o, &n, 0) } else { load_one(&o, &n, t, &params, 0, &mut Vec::new()) };
            if r.is_err() { rc = 1; }
            continue;
        }
        // kmod's order: alias lines of the configuration, module names, install/remove commands, the modules' own aliases.
        let n = norm(t);
        let mut mods = o.conf.alias(t);
        let mut by_alias = true;
        if mods.is_empty() {
            if find_module(&n).is_some() || (o.remove && is_listed(&n)) || o.conf.install_of(&n).is_some() || o.conf.remove_of(&n).is_some() {
                mods.push(n.clone());
                by_alias = false;
            } else { mods = resolve_alias(t); }
        }
        if mods.is_empty() {
            if !o.quiet { err(&format!("modprobe: FATAL: Module {} not found in directory {}\n", t, dir_hint())); }
            rc = 1;
            continue;
        }
        if resolve { for m in mods { out(&format!("{}\n", m)); } continue; }
        for m in mods {
            // A blacklisted module is not loaded through an alias (nor by its name with -b); that is no error.
            if !o.remove && (by_alias || o.blacklist) && o.conf.blacklisted(&m) {
                if o.verbose { err(&format!("modprobe: {} is blacklisted\n", m)); }
                continue;
            }
            let r = if o.remove { remove_one(&o, &m, 0) } else {
                match find_module(&m) {
                    Some(p) => load_one(&o, &m, &p, &params, 0, &mut Vec::new()),
                    None if o.conf.install_of(&m).is_some() && !o.ignore_cmds => load_one(&o, &m, "", &params, 0, &mut Vec::new()),
                    None => { if !o.quiet { err(&format!("modprobe: FATAL: Module {} not found in directory {}\n", m, dir_hint())); } Err(ENOENT) }
                }
            };
            if r.is_err() { rc = 1; }
        }
    }
    rc
}

/// `modprobe -c`: the configuration in effect, then the modules' own aliases.
fn show_config(c: &modconf::Conf) {
    for m in &c.blacklist { out(&format!("blacklist {}\n", m)); }
    for (m, x) in &c.install { out(&format!("install {} {}\n", m, x)); }
    for (m, x) in &c.remove { out(&format!("remove {} {}\n", m, x)); }
    for (p, m) in &c.aliases { out(&format!("alias {} {}\n", p, m)); }
    for (m, x) in &c.options { out(&format!("options {} {}\n", m, x)); }
    for (m, a, b) in &c.softdep {
        out(&format!("softdep {}{}{}\n", m, if a.is_empty() { String::new() } else { format!(" pre: {}", a.join(" ")) },
                     if b.is_empty() { String::new() } else { format!(" post: {}", b.join(" ")) }));
    }
    out("\n# End of configuration files. Dumping indexes now:\n\n");
    for a in aliases() { if let Some(s) = modalias_of(&a) { out(&format!("alias {} {}\n", s, a.module)); } }
}

const USAGE_PROBE: &str = "Usage:\n\tmodprobe [options] [-i] [-b] modulename [module parameters...]\n\tmodprobe [options] -a [-i] [-b] modulename [modulename...]\n\tmodprobe [options] -r [-i] modulename [modulename...]\nOptions: -r remove, -n/--dry-run, -D/--show-depends, -R/--resolve-alias, -c/--showconfig, -C FILE|DIR configuration,\n\t-i no install/remove commands, -b blacklist module names too, --first-time, -q quiet, -v verbose, -a all names, -f force (ignored)\n";

// ---- rmmod, insmod, lsmod, modinfo ----------------------------------------------------------------------

fn rmmod(args: &[String]) -> i32 {
    let (mut force, mut wait, mut verbose) = (false, false, false);
    let mut names: Vec<&str> = Vec::new();
    for a in args {
        match a.as_str() {
            "-f" | "--force" => force = true,
            "-w" | "--wait" => wait = true,
            "-v" | "--verbose" => verbose = true,
            "-s" | "--syslog" => {}
            "-V" | "--version" => { out("kmod version 1 (LeandrOS)\n"); return 0; }
            "-h" | "--help" => { out("Usage: rmmod [-f] [-w] [-s] [-v] modulename ...\n"); return 0; }
            s if s.starts_with('-') && s.len() > 1 => { err(&format!("rmmod: invalid option '{}'\n", s)); return 2; }
            s => names.push(s),
        }
    }
    if names.is_empty() { err("Usage: rmmod [-f] [-w] [-s] [-v] modulename ...\n"); return 2; }
    let mut rc = 0;
    for t in names {
        let n = norm(t);
        if verbose { out(&format!("rmmod {}\n", n)); }
        let flags = if wait { 0 } else { O_NONBLOCK } | if force { O_TRUNC } else { 0 };
        loop {
            match delete(&n, flags) {
                Ok(()) => break,
                Err(EAGAIN) if wait => sleep_ms(100),
                Err(e) => {
                    let m = match e {
                        ENOENT => format!("rmmod: ERROR: Module {} is not currently loaded\n", n),
                        EAGAIN => format!("rmmod: ERROR: Module {} is in use\n", n),
                        _ => format!("rmmod: ERROR: could not remove module {}: {}\n", n, strerror(e)),
                    };
                    err(&m);
                    rc = 1;
                    break;
                }
            }
        }
    }
    rc
}

/// An argument as one word of the parameter string: a value with white space goes in quotes, as Linux' modprobe does it.
fn quoted(arg: &str) -> String {
    match arg.split_once('=') {
        Some((k, v)) if v.contains(|c: char| c.is_ascii_whitespace()) && !v.contains('"') => format!("{}=\"{}\"", k, v),
        _ => arg.into(),
    }
}

fn insmod(args: &[String]) -> i32 {
    let mut path: Option<&str> = None;
    let mut params = String::new();
    for a in args {
        match a.as_str() {
            // what follows the file is for the module
            s if path.is_some() => { if !params.is_empty() { params.push(' '); } params.push_str(s); }
            "-h" | "--help" => { out("Usage: insmod filename [args]\n"); return 0; }
            "-V" | "--version" => { out("kmod version 1 (LeandrOS)\n"); return 0; }
            "-f" | "--force" | "-s" | "--syslog" | "-v" | "--verbose" => {}
            s => path = Some(s),
        }
    }
    let Some(p) = path else { err("Usage: insmod filename [args]\n"); return 2 };
    match finit(p, &params) {
        Ok(()) => 0,
        Err(e) => { err(&format!("insmod: ERROR: could not insert module {}: {}\n", p, strerror(e))); 1 }
    }
}

fn lsmod(_args: &[String]) -> i32 {
    out("Module                  Size  Used by\n");
    for m in loaded() {
        let deps = if m.deps == "-" || m.deps.is_empty() { String::new() } else { format!(" {}", m.deps.trim_end_matches(',')) };
        out(&format!("{:<19} {:>8}  {}{}\n", m.name, m.size, m.refs, deps));
    }
    0
}

/// The 128-byte module header: (name, abi, machine, build-id hex).
fn header(img: &[u8]) -> Option<(String, u32, u32, String)> {
    const MAGIC: [u8; 8] = [b'L', b'K', b'M', b'O', b'D', 0, 0, 1];
    let end = img.len().min(65536 + 128);
    let mut o = 0;
    while o + 128 <= end {
        if img[o..o + 8] == MAGIC {
            let h = &img[o..o + 128];
            let u = |a: usize| u32::from_le_bytes([h[a], h[a + 1], h[a + 2], h[a + 3]]);
            let nm = &h[96..128];
            let nl = nm.iter().position(|&b| b == 0).unwrap_or(32);
            let idlen = (u(44) as usize).min(20);
            let id: String = h[24..24 + idlen].iter().map(|b| format!("{:02x}", b)).collect();
            return Some((String::from_utf8_lossy(&nm[..nl]).into_owned(), u(8), u(16), id));
        }
        o += 16;
    }
    None
}

fn modinfo(args: &[String]) -> i32 {
    let mut field_sel: Option<&str> = None;
    let mut nul = false;
    let mut names: Vec<&str> = Vec::new();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-F" | "--field" => { i += 1; field_sel = args.get(i).map(|s| s.as_str()); }
            "-0" | "--null" => nul = true,
            "-k" | "--set-version" | "-b" | "--basedir" | "-C" | "--config" => i += 1,
            "-a" | "-d" | "-l" | "-p" | "-n" => {}
            "-V" | "--version" => { out("kmod version 1 (LeandrOS)\n"); return 0; }
            "-h" | "--help" => { out("Usage: modinfo [-F field] [-0] modulename|filename...\n"); return 0; }
            s if s.starts_with('-') && s.len() > 1 => { err(&format!("modinfo: invalid option '{}'\n", s)); return 2; }
            s => names.push(s),
        }
        i += 1;
    }
    if names.is_empty() { err("Usage: modinfo [-F field] [-0] modulename|filename...\n"); return 2; }
    let als = aliases();
    let mut rc = 0;
    for t in names {
        let n = norm(t);
        let path = if t.contains('/') { Some(t.to_string()) } else { find_module(&n) };
        let Some(path) = path else { err(&format!("modinfo: ERROR: Module {} not found.\n", t)); rc = 1; continue };
        let Ok(img) = read_file(&path, 16 << 20) else { err(&format!("modinfo: ERROR: could not open {}: {}\n", path, strerror(ENOENT))); rc = 1; continue };
        let Some((name, abi, mach, id)) = header(&img) else { err(&format!("modinfo: ERROR: could not get modinfo from '{}': Exec format error\n", t)); rc = 1; continue };
        let mut rows: Vec<(&str, String)> = alloc::vec![("filename", path.clone()), ("name", name.clone())];
        for a in als.iter().filter(|a| a.module == name) {
            if let Some(m) = modalias_of(a) { rows.push(("alias", m)); }
        }
        rows.push(("depends", String::new()));
        let sd = softdeps(&name);
        if !sd.is_empty() { rows.push(("softdep", format!("pre: {}", sd.join(" ")))); }
        rows.push(("abi", format!("{}", abi)));
        rows.push(("machine", format!("{}", mach)));
        rows.push(("buildid", id));
        for (k, v) in rows {
            if let Some(f) = field_sel {
                if f != k { continue; }
                out(&v);
                out(if nul { "\0" } else { "\n" });
            } else {
                let pad = if k.len() >= 15 { 1 } else { 16 - k.len() - 1 };
                out(&format!("{}:{}{}", k, " ".repeat(pad), v));
                out(if nul { "\0" } else { "\n" });
            }
        }
    }
    rc
}

// ---- dispatch -------------------------------------------------------------------------------------------

fn tool(name: &str, args: &[String], env: *const *const u8) -> Option<i32> {
    Some(match name {
        "modprobe" => modprobe(args, env),
        "rmmod" => rmmod(args),
        "insmod" => insmod(args),
        "lsmod" => lsmod(args),
        "modinfo" => modinfo(args),
        "depmod" => 0,
        _ => return None,
    })
}

unsafe fn cstr_at(p: *const u8) -> String {
    let mut n = 0;
    while *p.add(n) != 0 { n += 1; }
    String::from_utf8_lossy(core::slice::from_raw_parts(p, n)).into_owned()
}

#[no_mangle]
pub unsafe extern "C" fn main(argc: i32, argv: *const *const u8, envp: *const *const u8) -> i32 {
    let args: Vec<String> = (0..argc as isize).map(|i| cstr_at(*argv.offset(i))).collect();
    let base = args[0].rsplit('/').next().unwrap_or("").to_string();
    if let Some(rc) = tool(&base, &args[1..], envp) { return rc; }
    // `kmod TOOL ...`, `kmod list`
    match args.get(1).map(|s| s.as_str()) {
        Some("list") => lsmod(&[]),
        Some(t) => match tool(t, &args[2..], envp) {
            Some(rc) => rc,
            None => { err(&format!("kmod: unknown command '{}'\n", t)); 2 }
        },
        None => { err("Usage: kmod list | modprobe | rmmod | insmod | lsmod | modinfo | depmod ...\n"); 2 }
    }
}
