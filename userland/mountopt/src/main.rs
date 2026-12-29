//! mountopt -- the options of `mount` and `mount -a`, and the flags that end up in /proc/self/mountinfo and in force.
//!
//! Works in directories of its own below /tmp with a table of its own (`mount -T`); /etc/fstab is not touched. /home is
//! mounted a second time, holds a program for a moment and is noexec for a moment; /proc gets flags for a moment. Needs root. Prints `<case>: PASS|FAIL|SKIP`; exit status 0 = nothing failed.
use std::ffi::CString;
use std::fs;
use std::os::raw::{c_char, c_int, c_long, c_uint, c_ulong, c_void};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::process::{exit, Command};
use std::sync::atomic::{AtomicI32, Ordering::SeqCst};

extern "C" {
    fn mount(src: *const c_char, dst: *const c_char, ty: *const c_char, flags: c_ulong, data: *const c_void) -> c_int;
    fn umount2(dst: *const c_char, flags: c_int) -> c_int;
    fn mknod(p: *const c_char, mode: c_uint, dev: u64) -> c_int;
    fn geteuid() -> c_uint;
    fn setgroups(n: usize, list: *const c_uint) -> c_int;
    fn setgid(id: c_uint) -> c_int;
    fn setuid(id: c_uint) -> c_int;
    fn fork() -> c_int;
    fn unshare(flags: c_int) -> c_int;
    fn setns(fd: c_int, ty: c_int) -> c_int;
    fn chroot(p: *const c_char) -> c_int;
    fn pause() -> c_int;
    fn kill(pid: c_int, sig: c_int) -> c_int;
    fn waitpid(pid: c_int, st: *mut c_int, flags: c_int) -> c_int;
    fn mmap(a: *mut c_void, len: usize, prot: c_int, flags: c_int, fd: c_int, off: i64) -> *mut c_void;
    fn munmap(a: *mut c_void, len: usize) -> c_int;
    fn openat(dir: c_int, p: *const c_char, flags: c_int, mode: c_uint) -> c_int;
    fn posix_openpt(flags: c_int) -> c_int;
    fn grantpt(fd: c_int) -> c_int;
    fn unlockpt(fd: c_int) -> c_int;
    fn syscall(n: c_long, ...) -> c_long;
    fn dup2(old: c_int, new: c_int) -> c_int;
    fn close(fd: c_int) -> c_int;
    fn access(p: *const c_char, mode: c_int) -> c_int;
    fn chmod(p: *const c_char, mode: c_uint) -> c_int;
    fn truncate(p: *const c_char, len: i64) -> c_int;
    fn utimensat(dir: c_int, p: *const c_char, ts: *const i64, flags: c_int) -> c_int;
    fn linkat(od: c_int, op: *const c_char, nd: c_int, np: *const c_char, flags: c_int) -> c_int;
    fn execve(p: *const c_char, argv: *const *const c_char, envp: *const *const c_char) -> c_int;
    fn _exit(code: c_int) -> !;
    fn setxattr(p: *const c_char, name: *const c_char, v: *const c_void, len: usize, flags: c_int) -> c_int;
    fn removexattr(p: *const c_char, name: *const c_char) -> c_int;
    fn fsetxattr(fd: c_int, name: *const c_char, v: *const c_void, len: usize, flags: c_int) -> c_int;
    fn fremovexattr(fd: c_int, name: *const c_char) -> c_int;
    fn name_to_handle_at(dir: c_int, p: *const c_char, h: *mut u32, mnt: *mut c_int, flags: c_int) -> c_int;
    fn open_by_handle_at(mnt: c_int, h: *mut u32, flags: c_int) -> c_int;
    fn ptsname_r(fd: c_int, buf: *mut c_char, len: usize) -> c_int;
}
const BASE: &str = "/tmp/mountopt";
/// O_NOFOLLOW
const NOFOLLOW: c_int = if cfg!(target_arch = "aarch64") { 0o100000 } else { 0o400000 };
const TABLE: &str = "/tmp/mountopt/fstab";
const HELPER: &str = "/sbin/mount.mopttest";
const MS_REMOUNT_BIND: c_ulong = 32 | 4096;

fn cs(s: &str) -> CString { CString::new(s).unwrap() }
fn d(n: &str) -> String { format!("{BASE}/{n}") }

struct T { fails: u32 }
impl T {
    fn check(&mut self, name: &str, ok: bool, more: impl std::fmt::Debug) {
        if ok { println!("{name}: PASS"); } else { self.fails += 1; println!("{name}: FAIL {more:?}"); }
    }
}

/// Run /bin/mount: exit code and what it printed.
fn mnt(args: &[&str]) -> (i32, String) {
    match Command::new("/bin/mount").args(args).output() {
        Ok(o) => (o.status.code().unwrap_or(-1), format!("{}{}", String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr))),
        Err(e) => (-1, e.to_string()),
    }
}
/// The per-mount options (field 6) of the mount at `dir`.
fn info(dir: &str) -> Option<String> {
    fs::read_to_string("/proc/self/mountinfo").ok()?.lines().rev()
        .find(|l| l.split(' ').nth(4) == Some(dir)).and_then(|l| l.split(' ').nth(5)).map(String::from)
}
fn has(dir: &str, words: &[&str], not: &[&str]) -> bool {
    info(dir).is_some_and(|o| { let o: Vec<&str> = o.split(',').collect(); words.iter().all(|w| o.contains(w)) && !not.iter().any(|w| o.contains(w)) })
}
fn um(dir: &str) -> bool { unsafe { umount2(cs(dir).as_ptr(), 0) == 0 } }
/// A path as mountinfo has it, with its octal escapes (space, tab, newline, backslash) undone.
fn unescape(s: &str) -> String {
    let (b, mut out, mut i) = (s.as_bytes(), Vec::new(), 0);
    while i < b.len() {
        let code = if b[i] == b'\\' { s.get(i + 1..i + 4).and_then(|o| u8::from_str_radix(o, 8).ok()) } else { None };
        out.push(code.unwrap_or(b[i]));
        i += if code.is_some() { 4 } else { 1 };
    }
    String::from_utf8_lossy(&out).into_owned()
}
/// Unmount everything below the work directory, deepest first. What is still mounted then.
fn um_all() -> Vec<String> {
    for _ in 0..4 {
        let t = fs::read_to_string("/proc/self/mountinfo").unwrap_or_default();
        let mut v: Vec<String> = t.lines().filter_map(|l| l.split(' ').nth(4)).map(unescape).filter(|m| m == BASE || m.starts_with(&format!("{BASE}/"))).collect();
        if v.is_empty() { break; }
        v.sort_by_key(|m| std::cmp::Reverse(m.len()));
        for m in v { unsafe { umount2(cs(&m).as_ptr(), 2); } }
    }
    let t = fs::read_to_string("/proc/self/mountinfo").unwrap_or_default();
    t.lines().filter_map(|l| l.split(' ').nth(4)).filter(|m| m.starts_with(BASE)).map(String::from).collect()
}
fn table(s: &str) { fs::write(TABLE, s).unwrap(); }
fn errno_of(e: std::io::Error) -> i32 { e.raw_os_error().unwrap_or(-1) }
/// Copy a program into `dir` and run it: the exit code, or minus the errno of the execve.
fn run_in(dir: &str) -> i32 {
    let p = format!("{dir}/prog");
    if let Err(e) = fs::copy("/proc/self/exe", &p) { return -errno_of(e); }
    let _ = fs::set_permissions(&p, fs::Permissions::from_mode(0o755));
    let r = match Command::new(&p).arg("child").status() { Ok(s) => s.code().unwrap_or(-1000), Err(e) => -errno_of(e) };
    let _ = fs::remove_file(&p);
    r
}
/// Open a device node (/dev/null's numbers) made in `dir`: 0 or the errno.
fn dev_in(dir: &str) -> i32 {
    let p = format!("{dir}/null");
    if unsafe { mknod(cs(&p).as_ptr(), 0o020666, 0x103) } != 0 { return errno_of(std::io::Error::last_os_error()); }
    let r = fs::File::open(&p).err().map_or(0, errno_of);
    let _ = fs::remove_file(&p);
    r
}

/// Map an open file executable: 0 or the errno.
fn map_exec(f: &fs::File) -> i32 {
    let p = unsafe { mmap(std::ptr::null_mut(), 4096, 1 | 4, 2, f.as_raw_fd(), 0) };
    if p as isize == -1 { return errno_of(std::io::Error::last_os_error()); }
    unsafe { munmap(p, 4096) };
    0
}
/// Copy a program to `file`: 0 or the errno.
fn put_prog(file: &str) -> i32 {
    let r = fs::copy("/proc/self/exe", file).err().map_or(0, errno_of);
    let _ = fs::set_permissions(file, fs::Permissions::from_mode(0o755));
    r
}
/// Open `file` and map it executable: 0 or minus the errno of the open, or the errno of the mmap.
fn map_in(file: &str) -> i32 { match fs::File::open(file) { Ok(f) => map_exec(&f), Err(e) => -errno_of(e) } }
/// Run `file`: its exit code, or minus the errno of the execve.
fn run(file: &str) -> i32 {
    match Command::new(file).arg("child").status() { Ok(s) => s.code().unwrap_or(-1000), Err(e) => -errno_of(e) }
}
fn ofile(dir: &fs::File, name: &str, flags: c_int) -> Result<fs::File, i32> {
    let fd = unsafe { openat(dir.as_raw_fd(), cs(name).as_ptr(), flags | 0o2000000, 0o644) };
    if fd < 0 { Err(errno_of(std::io::Error::last_os_error())) } else { Ok(unsafe { fs::File::from_raw_fd(fd) }) }
}

fn options(t: &mut T) {
    let a = d("a");
    let r = mnt(&["-t", "tmpfs", "-o", "nosuid,nodev,noexec,noatime,size=64m", "none", &a]);
    t.check("mo_flags_shown", r.0 == 0 && has(&a, &["rw", "nosuid", "nodev", "noexec", "noatime"], &["relatime"]), (&r, info(&a)));
    t.check("mo_noexec_enforced", run_in(&a) == -13, run_in(&a));
    t.check("mo_nodev_enforced", dev_in(&a) == 13, dev_in(&a));
    // The new flags replace the old ones, but for an atime mode nobody named.
    let r = unsafe { mount(cs("none").as_ptr(), cs(&a).as_ptr(), cs("none").as_ptr(), 32 | 2, std::ptr::null()) };
    t.check("mo_remount_replaces", r == 0 && has(&a, &["rw", "nosuid", "noatime"], &["nodev", "noexec"]), info(&a));
    t.check("mo_remount_lifts_noexec", run_in(&a) == 42, run_in(&a));
    t.check("mo_remount_lifts_nodev", dev_in(&a) == 0, dev_in(&a));
    // mount(8) adds the present options itself.
    let r = mnt(&["-o", "remount,ro", &a]);
    t.check("mo_remount_keeps_present", r.0 == 0 && has(&a, &["ro", "nosuid", "noatime"], &[]), (&r, info(&a)));
    t.check("mo_ro_enforced", fs::write(format!("{a}/x"), "x").err().map(errno_of) == Some(30), "write on ro");
    let r = mnt(&["-o", "remount,rw,relatime,atime", &a]);
    t.check("mo_remount_rw", r.0 == 0 && fs::write(format!("{a}/x"), "x").is_ok() && has(&a, &["rw", "relatime"], &["noatime"]), (&r, info(&a)));
    um(&a);
}

fn binds(t: &mut T) {
    let (a, b) = (d("a"), d("b"));
    mnt(&["-t", "tmpfs", "none", &a]);
    // The bind of a whole mount: read-only is the bind's, its source stays writable.
    let r = mnt(&["-o", "bind,ro,nodev,noexec", &a, &b]);
    t.check("mo_bind_ro_shown", r.0 == 0 && has(&b, &["ro", "nodev", "noexec"], &[]) && has(&a, &["rw"], &["ro", "noexec"]), (&r, info(&a), info(&b)));
    t.check("mo_bind_ro_enforced", fs::write(format!("{b}/x"), "x").err().map(errno_of) == Some(30), "write through the bind");
    t.check("mo_bind_source_rw", fs::write(format!("{a}/x"), "x").is_ok(), "write to the source");
    let r = unsafe { mount(std::ptr::null(), cs(&b).as_ptr(), std::ptr::null(), MS_REMOUNT_BIND | 1024, std::ptr::null()) };
    t.check("mo_bind_noatime_shown", r == 0 && has(&b, &["rw", "noatime"], &["ro", "relatime"]) && has(&a, &["relatime"], &["noatime"]), (info(&a), info(&b)));
    um(&b);
    um(&a);
}

/// A file system mounted on a directory of a mount with flags has only its own flags, by path and below a descriptor.
fn nested(t: &mut T) {
    let (a, b, l, u, w) = (d("a"), d("b"), d("l"), d("u"), d("w"));
    let over = |dir: &str| mnt(&["-t", "overlay", "-o", &format!("lowerdir={l},upperdir={u},workdir={w}"), "overlay", dir]);
    // The outer mount: a tmpfs, then a bind mount. Both kinds of inner mount: with an entry of its own in the kernel's mount
    // table (overlay, as a disk), and a tmpfs, which is shown by another path.
    for outer in ["tmpfs", "bind"] {
        let r = if outer == "tmpfs" { mnt(&["-t", "tmpfs", "none", &a]) } else { mnt(&["-o", "bind", &b, &a]) };
        let (disk, tmp) = (format!("{a}/disk"), format!("{a}/tmp"));
        for x in [&disk, &tmp] { let _ = fs::create_dir_all(x); }
        let r = (r, unsafe { mount(cs("none").as_ptr(), cs(&a).as_ptr(), cs("none").as_ptr(), MS_REMOUNT_BIND | 1 | 4 | 8, std::ptr::null()) });
        t.check(&format!("mo_nested_{outer}_outer"), r.0 .0 == 0 && r.1 == 0 && has(&a, &["ro", "nodev", "noexec"], &[]), (&r, info(&a)));
        let (r1, r2) = (over(&disk), mnt(&["-t", "tmpfs", "none", &tmp]));
        if r1.0 != 0 { println!("mo_nested_{outer}_disk: SKIP ({})", r1.1.trim()); }
        t.check(&format!("mo_nested_{outer}_mount"), r2.0 == 0, &r2);
        for (kind, dir) in [("disk", &disk), ("tmpfs", &tmp)].into_iter().skip((r1.0 != 0) as usize) {
            let n = format!("mo_nested_{outer}_{kind}");
            let p = format!("{dir}/p");
            let r = put_prog(&p);
            t.check(&format!("{n}_write"), r == 0, r);
            t.check(&format!("{n}_exec"), run(&p) == 42, run(&p));
            t.check(&format!("{n}_mmap"), map_in(&p) == 0, map_in(&p));
            t.check(&format!("{n}_dev"), dev_in(dir) == 0, dev_in(dir));
            // From a descriptor of the outer mount, into the inner one.
            let rel = &dir[a.len() + 1..];
            let r = fs::File::open(&a).map_err(errno_of).and_then(|f| ofile(&f, &format!("{rel}/new"), 2 | 0o100)).err();
            t.check(&format!("{n}_openat"), r.is_none() && fs::metadata(format!("{dir}/new")).is_ok(), r);
            let _ = fs::remove_file(format!("{dir}/new"));
            let _ = fs::remove_file(&p);
        }
        // The outer mount itself keeps its flags, below a descriptor too.
        let r = fs::File::open(&a).map_err(errno_of).and_then(|f| ofile(&f, "x", 2 | 0o100)).err();
        t.check(&format!("mo_nested_{outer}_outer_ro"), r == Some(30) && fs::write(format!("{a}/x"), "x").err().map(errno_of) == Some(30), r);
        for x in [&disk, &tmp, &a] { um(x); }
    }
}

fn remount_bind(dir: &str, flags: c_ulong) -> i32 {
    unsafe { mount(std::ptr::null(), cs(dir).as_ptr(), std::ptr::null(), MS_REMOUNT_BIND | flags, std::ptr::null()) }
}

/// `remount,bind,ro` of `a` with a writer on it, then with one on `b`, the same directory by way of another mount (it has a file `x`).
/// 0, or the number of the step that failed.
fn ro_with_writer(a: &str, b: &str) -> i32 {
    let open = |p: &str, w: bool| fs::OpenOptions::new().read(true).write(w).open(format!("{p}/x"));
    let busy = || remount_bind(a, 1) != 0 && std::io::Error::last_os_error().raw_os_error() == Some(16) && has(a, &["rw"], &["ro"]);
    let Ok(f) = open(a, true) else { return 1 };
    if !busy() { return 2; }
    // A shared mapping that can write holds the mount like the file it was made from.
    let m = unsafe { mmap(std::ptr::null_mut(), 4096, 1, 1, f.as_raw_fd(), 0) };
    drop(f);
    if m as isize == -1 { return 3; }
    let held = busy();
    unsafe { munmap(m, 4096) };
    if !held { return 4; }
    let (Ok(_r), Ok(_w)) = (open(a, false), open(b, true)) else { return 5 };
    if remount_bind(a, 1) != 0 || !has(a, &["ro"], &["rw"]) || open(b, true).is_err() { return 6; }
    if open(a, true).err().map(errno_of) != Some(30) { return 7; }
    if remount_bind(a, 0) != 0 || open(a, true).is_err() { return 8; }
    0
}

/// `remount,bind,ro` at the mount point of a file system: that mount is read-only, a bind mount of it is not.
/// With the layers on a disk, and in the kernel's own /tmp.
fn own_ro(t: &mut T) {
    own_ro_on(t, "/home/mo-own-ro", "mo_own_ro");
    let base = d("own-ro");
    own_ro_on(t, &base, "mo_own_ro_tmp");
}

fn own_ro_on(t: &mut T, base: &str, name: &str) {
    let (a, b) = (d("a"), d("b"));
    let n = |x: &str| format!("{name}_{x}");
    for x in ["l", "u", "w"] { let _ = fs::create_dir_all(format!("{base}/{x}")); }
    let r = mnt(&["-t", "overlay", "-o", &format!("lowerdir={base}/l,upperdir={base}/u,workdir={base}/w"), "overlay", &a]);
    if r.0 != 0 { println!("{name}: SKIP ({})", r.1.trim()); let _ = fs::remove_dir_all(base); return; }
    let r = mnt(&["-o", "bind", &a, &b]);
    let _ = fs::write(format!("{a}/x"), "x");
    let q = remount_bind(&a, 1);
    t.check(&n("shown"), r.0 == 0 && q == 0 && has(&a, &["ro"], &["rw"]) && has(&b, &["rw"], &["ro"]), (info(&a), info(&b)));
    let e = |p: String| fs::write(p, "y").err().map(errno_of);
    let r = (e(format!("{a}/x")), e(format!("{a}/new")), fs::remove_file(format!("{a}/x")).err().map(errno_of));
    t.check(&n("enforced"), r == (Some(30), Some(30), Some(30)), r);
    let r = std::os::unix::net::UnixListener::bind(format!("{a}/sock")).err().map(errno_of);
    t.check(&n("bind_socket"), r == Some(30), r);
    t.check(&n("reads"), fs::read(format!("{a}/x")).is_ok_and(|x| x == b"x"), "read through the read-only mount");
    // Opened again by its descriptor, a file is still on that mount.
    let r = fs::File::open(format!("{a}/x")).map(|f| {
        let p = format!("/proc/self/fd/{}", f.as_raw_fd());
        let again = |w: bool| fs::OpenOptions::new().read(true).write(w).open(&p).err().map(errno_of);
        (again(true), again(false))
    }).map_err(errno_of);
    t.check(&n("reopened"), r == Ok((Some(30), None)), r);
    t.check(&n("bind_writes"), e(format!("{b}/x")).is_none(), e(format!("{b}/x")));
    t.check(&n("undone"), remount_bind(&a, 0) == 0 && has(&a, &["rw"], &["ro"]) && e(format!("{a}/x")).is_none(), info(&a));
    // EBUSY while a file is open for writing on that mount, and nothing changes; a writer on the other mount does not matter.
    let r = (ro_with_writer(&a, &b), ro_with_writer(&b, &a));
    t.check(&if name == "mo_own_ro" { "mo_bind_ro_writer_ebusy".to_string() } else { n("writer_ebusy") }, r == (0, 0), r);
    um(&b);
    um(&a);
    let _ = fs::remove_dir_all(base);
}

/// The flags that count for a file are those of the mount it is on, also when a relative link leads out of a bind mount into the
/// file system that the bind mount is made of.
fn left_mount(t: &mut T) {
    let (l, u, w) = (d("l"), d("u"), d("w"));
    for kind in ["tmpfs", "overlay", "disk"] {
        let a = if kind == "disk" { "/home/mo-left".to_string() } else { d("a") };
        let n = |x: &str| format!("mo_left_{kind}_{x}");
        let r = match kind {
            "tmpfs" => mnt(&["-t", "tmpfs", "none", &a]),
            "overlay" => mnt(&["-t", "overlay", "-o", &format!("lowerdir={l},upperdir={u},workdir={w}"), "overlay", &a]),
            _ => { let _ = fs::create_dir_all(&a); mnt(&["-o", "bind", &a, &a]) }
        };
        if r.0 != 0 { println!("mo_left_{kind}: SKIP ({})", r.1.trim()); continue; }
        let (s, m) = (format!("{a}/s"), format!("{a}/m"));
        for x in [&s, &m, &format!("{a}/free")] { let _ = fs::create_dir(x); }
        for (to, at) in [("../free", format!("{s}/out")), ("../near", format!("{s}/far")), ("free", format!("{a}/near"))] { let _ = std::os::unix::fs::symlink(to, at); }
        let r = mnt(&["-o", "bind", &s, &m]);
        t.check(&n("mount"), r.0 == 0, r);
        let put = |f: &str| { let p = format!("{m}/{f}"); let e = fs::write(&p, "x").err().map_or(0, errno_of); let _ = fs::remove_file(&p); e };
        let see = || [put("x"), put("out/x"), put("far/x")];
        let r = (remount_bind(&a, 1), see(), remount_bind(&a, 0));
        t.check(&n("outer_ro"), r == (0, [0, 30, 30], 0), r);
        let r = (remount_bind(&m, 1), see(), remount_bind(&m, 0));
        t.check(&n("inner_ro"), r == (0, [30, 0, 0], 0), r);
        let r = (remount_bind(&a, 256), see(), remount_bind(&a, 0));
        t.check(&n("outer_nosymfollow"), r == (0, [0, 0, 40], 0), r);
        let r = see();
        t.check(&n("free"), r == [0; 3], r);
        um(&m);
        for x in ["s", "m", "free"] { let _ = fs::remove_dir_all(format!("{a}/{x}")); }
        let _ = fs::remove_file(format!("{a}/near"));
        um(&a);
        if kind == "disk" { let _ = fs::remove_dir(&a); }
    }
}

/// `mountopt fresh SOURCE DIR TYPE LINK`: a read-only mount made with noatime and nosymfollow shows both, and following LINK on it
/// is ELOOP. For volumes that another program made (suite xfsrwmnt).
fn fresh(src: &str, dir: &str, ty: &str, link: &str) -> i32 {
    let r = unsafe { mount(cs(src).as_ptr(), cs(dir).as_ptr(), cs(ty).as_ptr(), 1 | 1024 | 256, std::ptr::null()) };
    if r != 0 { println!("fresh: FAIL (mount: {})", std::io::Error::last_os_error()); return 1; }
    let p = format!("{dir}/{link}");
    let (shown, text, q) = (info(dir), fs::read_link(&p).is_ok(), fs::read(&p).err().map(errno_of));
    let ok = has(dir, &["ro", "noatime", "nosymfollow"], &[]) && text && q == Some(40);
    println!("fresh: {} ({shown:?} {text} {q:?})", if ok { "PASS" } else { "FAIL" });
    if !um(dir) || !ok { 1 } else { 0 }
}

fn mnt2(src: &str, dir: &str, ty: &str, flags: c_ulong) -> i32 {
    en(unsafe { mount(cs(src).as_ptr(), cs(dir).as_ptr(), cs(ty).as_ptr(), flags, std::ptr::null()) })
}

/// Every flag of a read-only mount of the volume `src`, shown and in force, given at the mount and by a later change of it.
/// The volume has `f1` (a file), `sl` (a link to it), `x` (mode 0755, not a program) and `null` (a node with /dev/null's numbers).
fn volume_flags(t: &mut T, src: &str, dir: &str, ty: &str) {
    const RO: c_ulong = 1;
    let p = |n: &str| format!("{dir}/{n}");
    // (what running x, opening null and reading sl answer: a file that is no program is ENOEXEC where running is allowed)
    let look = || (run(&p("x")), fs::File::open(p("null")).err().map_or(0, errno_of), fs::read(p("sl")).err().map_or(0, errno_of));
    const FREE: (i32, i32, i32) = (-8, 0, 0);
    let all = ["nosuid", "nodev", "noexec", "noatime", "nodiratime", "nosymfollow", "relatime"];
    let cases: [(&str, c_ulong, &[&str], (i32, i32, i32)); 9] = [
        ("none", 0, &["relatime"], FREE),
        ("nosuid", 2, &["nosuid", "relatime"], FREE),
        ("nodev", 4, &["nodev", "relatime"], (-8, 13, 0)),
        ("noexec", 8, &["noexec", "relatime"], (-13, 0, 0)),
        ("noatime", 1024, &["noatime"], FREE),
        ("nodiratime", 2048, &["nodiratime", "relatime"], FREE),
        ("strictatime", 1 << 24, &[], FREE),
        ("nosymfollow", 256, &["nosymfollow", "relatime"], (-8, 0, 40)),
        ("several", 2 | 4 | 8 | 1024 | 256, &["nosuid", "nodev", "noexec", "noatime", "nosymfollow"], (-13, 13, 40)),
    ];
    for (name, flags, words, want) in cases {
        let not: Vec<&str> = all.into_iter().filter(|w| !words.contains(w)).collect();
        let good = |dir: &str| has(dir, words, &not) && has(dir, &["ro"], &["rw"]);
        let r = mnt2(src, dir, ty, RO | flags);
        t.check(&format!("vf_{name}_at_the_mount"), r == 0 && good(dir) && look() == want, (r, info(dir), look()));
        // ro is not taken away by a flag beside it
        let w = (fs::OpenOptions::new().write(true).open(p("f1")).err().map(errno_of), fs::create_dir(p("no")).err().map(errno_of));
        t.check(&format!("vf_{name}_read_only"), w == (Some(30), Some(30)), w);
        t.check(&format!("vf_{name}_umount"), um(dir), info(dir));
        // the same by a change of a mount without flags, and back
        let r = (mnt2(src, dir, ty, RO), en(remount_raw(dir, RO | flags)));
        t.check(&format!("vf_{name}_by_a_change"), r == (0, 0) && good(dir) && look() == want, (r, info(dir), look()));
        let r = en(remount_raw(dir, RO | 1 << 21));
        t.check(&format!("vf_{name}_taken_back"), r == 0 && has(dir, &["ro", "relatime"], &all[..6]) && look() == FREE, (r, info(dir), look()));
        um(dir);
    }
    volume_below(t, src, dir, ty);
    volume_private(t, src, dir, ty);
}
/// A mount namespace starts with what is mounted, also below other mounts: the same file systems, but mounts of its own. The same for
/// the copy of a copy.
fn copied_with_below(t: &mut T) {
    let (a, b, m) = (d("a"), d("b"), d("m"));
    let sub = format!("{m}/sub");
    let own = || unsafe { unshare(0x20000) == 0 && mount(std::ptr::null(), cs("/").as_ptr(), std::ptr::null(), 0x44000, std::ptr::null()) == 0 };
    for kind in ["overlay", "tmpfs"] { for on in ["overlay", "tmpfs", "bind"] {
        let r = [&a, &b].map(|x| mnt2("none", x, "tmpfs", 0));
        for x in [&a, &b] { for n in ["l", "u", "w"] { let _ = fs::create_dir(format!("{x}/{n}")); } }
        let put = |ty: &str, at: &str, dir: &str| match ty {
            "overlay" => mnt(&["-t", "overlay", "-o", &format!("lowerdir={at}/l,upperdir={at}/u,workdir={at}/w"), "overlay", dir]).0,
            "bind" => mnt(&["--bind", &format!("{at}/l"), dir]).0,
            _ => mnt2("none", dir, "tmpfs", 0),
        };
        let made = (r, put(kind, &a, &m), fs::create_dir(&sub).is_ok(), put(on, &b, &sub));
        let name = format!("mo_copied_{kind}_{on}");
        if made != ([0; 2], 0, true, 0) { println!("{name}: SKIP ({made:?})"); um_all(); continue; }
        let (top, low) = (format!("{m}/top"), format!("{sub}/low"));
        let ok = fs::write(&top, "T").is_ok() && fs::write(&low, "L").is_ok();
        let same = |x: &str, y: &str| fs::read(&top).ok().as_deref() == Some(x.as_bytes()) && fs::read(&low).ok().as_deref() == Some(y.as_bytes());
        let r = in_child(|| {
            if !own() { return 1; }
            if !same("T", "L") || info(&sub).is_none() { return 2; }
            if um_err(&m) != 16 { return 3; }
            if fs::write(&low, "L2").is_err() || fs::write(&top, "T2").is_err() { return 4; }
            let r = in_child(|| {
                if !own() { return 1; }
                if !same("T2", "L2") { return 2; }
                let e = um_err(&sub);
                if e != 0 { println!("{name}: umount of the copy: {e}"); return 3; }
                if !fs::metadata(&top).is_ok() { return 5; }
                if fs::metadata(&low).is_ok() {
                    // Known deviation (card ns0-covered-mounts): an overlay on another mount is served at its own path, which the walk
                    // still finds below the parent. Only this step is let through, and only for a mount that is off the list. With
                    // vfs.mnttree=1 it is a failure.
                    let listed = info(&sub).is_some();
                    let known = on == "overlay" && !listed && !tree_on();
                    println!("{name}: still seen after umount, in mountinfo: {listed}{}", if known { " (known: ns0-covered-mounts)" } else { "" });
                    if !known { return 6; }
                }
                if um_err(&m) != 0 || fs::metadata(&top).is_ok() { return 4; }
                0
            });
            if r != 0 { return 10 + r; }
            // The copy's umounts were its own.
            if !same("T2", "L2") { return 5; }
            if en(unsafe { umount2(cs(&m).as_ptr(), 2) }) != 0 || info(&sub).is_some() || info(&m).is_some() { return 6; }
            0
        });
        let after = same("T2", "L2");
        let e = (um_err(&m), um_err(&sub), um_err(&m), um_err(&b), um_err(&a));
        t.check(&name, ok && r == 0 && after && e == (16, 0, 0, 0, 0), (ok, r, after, e));
        um_all();
    } }
    let r = in_child(|| if own() { twice(&m) } else { 100 });
    t.check("mo_ns_twice", r == 0, r);
    // The number is the one that counts, up to the few mounts that no list shows.
    let r = in_child(|| {
        if !own() || mnt2("t", &m, "tmpfs", 0) != 0 { return 100; }
        let had = fs::read_to_string("/proc/self/mountinfo").map_or(0, |s| s.lines().count());
        let Some(max) = fs::read_to_string("/proc/sys/fs/mount-max").ok().and_then(|s| s.trim().parse::<usize>().ok()) else { return 101 };
        for n in had..=max {
            let at = format!("{m}/{n}");
            if fs::create_dir(&at).is_err() { return 102; }
            match mnt2("t", &at, "tmpfs", 0) { 0 => {} 28 if n + 16 > max => return 0, e => { println!("mount {n} of {max}: {e}"); return 103; } }
        }
        104
    });
    t.check("mo_ns_mount_max", r == 0, r);
    // devtmpfs is the same one everywhere; a user namespace may not mount it, nor a disk.
    let r = in_child(|| {
        if !own() { return 100; }
        let r = mnt2("dev", &m, "devtmpfs", 0);
        if r != 0 { return r; }
        if fs::metadata(format!("{m}/null")).is_err() || info(&m).is_none() { return 101; }
        um_err(&m)
    });
    t.check("mo_ns_devtmpfs", r == 0 && info(&m).is_none(), r);
    let r = in_child(|| {
        if unsafe { unshare(0x10020000) } != 0 { return 100; }
        let e = ["devtmpfs", "f2fs", "xfs", "vfat", "ext4"].map(|ty| mnt2("/dev/none", &m, ty, 1));
        if e.iter().all(|&e| e == 1 || e == 19) && e[0] == 1 { 0 } else { println!("{e:?}"); 101 }
    });
    if r == 100 { println!("mo_ns_user_refused: SKIP"); } else { t.check("mo_ns_user_refused", r == 0, r); }
}
/// mount(2) of a file system on the place that shows it already: EBUSY when every mount shows the same one, and a further mount when each
/// is a new one. move_mount(2) does not ask.
fn twice(m: &str) -> i32 {
    for (n, ty) in ["sysfs", "devtmpfs", "mqueue", "cgroup2"].iter().enumerate() {
        let e = (mnt2("x", m, ty, 0), mnt2("x", m, ty, 0), mnt2("x", m, ty, 8), um_err(m));
        // With another file system on it the place is free for it again.
        let f = (mnt2("x", m, ty, 0), mnt2("x", m, "tmpfs", 0), mnt2("x", m, ty, 0));
        while um_err(m) == 0 {}
        if e != (0, 16, 16, 0) || f != (0, 0, 0) { println!("{ty}: {e:?} {f:?}"); return 1 + n as i32; }
    }
    for (n, ty) in ["proc", "devpts", "tmpfs"].iter().enumerate() {
        let e = (mnt2("x", m, ty, 0), mnt2("x", m, ty, 0));
        while um_err(m) == 0 {}
        if e != (0, 0) { println!("{ty}: {e:?}"); return 11 + n as i32; }
    }
    if mnt2("x", m, "sysfs", 0) != 0 { return 21; }
    let r = unsafe {
        let c = syscall(430, c"sysfs".as_ptr(), 0 as c_long); // fsopen
        let made = syscall(431, c, 6 as c_long, 0 as c_long, 0 as c_long, 0 as c_long); // fsconfig FSCONFIG_CMD_CREATE
        let f = syscall(432, c, 0 as c_long, 0 as c_long); // fsmount
        let at = cs(m);
        let r = syscall(429, f, c"".as_ptr(), -100 as c_long, at.as_ptr(), 4 as c_long); // move_mount MOVE_MOUNT_F_EMPTY_PATH
        close(f as c_int);
        close(c as c_int);
        (made, r)
    };
    while um_err(m) == 0 {}
    if r == (0, 0) { 0 } else { println!("move_mount: {r:?}"); 22 }
}
/// The volume in a mount namespace of its own: seen there only, and free again when the namespace ends.
fn volume_private(t: &mut T, src: &str, dir: &str, ty: &str) {
    let own = || unsafe { unshare(0x20000) == 0 && mount(std::ptr::null(), cs("/").as_ptr(), std::ptr::null(), 0x44000, std::ptr::null()) == 0 };
    let f1 = format!("{dir}/f1");
    let r = in_child(|| {
        if !own() { return 1; }
        if mnt2(src, dir, ty, 1 | 8) != 0 { return 2; }
        if !has(dir, &["ro", "noexec"], &["nosuid"]) || run(&format!("{dir}/x")) != -13 { return 3; }
        let Ok(f) = fs::File::open(&f1) else { return 4 };
        if um_err(dir) != 16 { return 5; }
        drop(f);
        if um_err(dir) != 0 || fs::metadata(&f1).is_ok() { return 6; }
        if mnt2(src, dir, ty, 1) != 0 || fs::metadata(&f1).is_err() { return 7; }
        0
    });
    let outside = fs::metadata(&f1).is_ok();
    // The namespace may end a moment after its last task.
    let mut e = 16;
    for _ in 0..200 { e = mnt2(src, dir, ty, 1); if e != 16 { break; } std::thread::sleep(std::time::Duration::from_millis(20)); }
    let read = fs::metadata(&f1).is_ok();
    let u = um_err(dir);
    t.check("vf_private", r == 0 && !outside && (e, read, u) == (0, true, 0), (r, outside, e, read, u));
}
/// The volume with a mount in it, and the volume mounted in a bind mount: the outer mount is busy, MNT_DETACH takes both.
fn volume_below(t: &mut T, src: &str, dir: &str, ty: &str) {
    let lazy = |p: &str| en(unsafe { umount2(cs(p).as_ptr(), 2) });
    let (file, at) = (format!("{dir}.below"), format!("{dir}/f1"));
    let (from, to, sub) = (format!("{dir}.from"), format!("{dir}.to"), format!("{dir}.to/sub"));
    let made = fs::write(&file, "B").and_then(|_| fs::create_dir_all(format!("{from}/sub"))).and_then(|_| fs::create_dir_all(&to));
    if made.is_err() { println!("vf_below: SKIP ({made:?})"); return; }
    let inner = || (mnt2(src, dir, ty, 1), mnt(&["--bind", &file, &at]).0);
    let r = (inner(), um_err(dir), fs::read(&at).ok());
    t.check("vf_below_busy", r == ((0, 0), 16, Some(b"B".to_vec())), &r);
    let r = (um_err(&at), um_err(dir));
    t.check("vf_below_in_order", r == (0, 0), r);
    let r = (inner(), lazy(dir), info(&at), info(dir));
    t.check("vf_below_lazy", r == ((0, 0), 0, None, None), &r);
    let outer = || (mnt(&["--bind", &from, &to]).0, mnt2(src, &sub, ty, 1));
    let r = (outer(), um_err(&to), fs::metadata(format!("{sub}/f1")).is_ok());
    t.check("vf_in_bind_busy", r == ((0, 0), 16, true), r);
    let r = (um_err(&sub), um_err(&to));
    t.check("vf_in_bind_in_order", r == (0, 0), r);
    let r = (outer(), lazy(&to), info(&sub), info(&to), info(&format!("{from}/sub")));
    t.check("vf_in_bind_lazy", r == ((0, 0), 0, None, None, None), &r);
    // The volume is free again. One that is mounted by the name of the source does not count.
    let r = (mnt(&["--bind", &from, &to]).0, mnt2(src, &format!("{from}/sub"), ty, 1), um_err(&to), um_err(&format!("{from}/sub")));
    t.check("vf_by_the_source", r == (0, 0, 0, 0), r);
    for p in [&at, dir, &sub, &to, &format!("{from}/sub")] { if info(p).is_some() { lazy(p); } }
    let _ = (fs::remove_file(&file), fs::remove_dir_all(&from), fs::remove_dir(&to));
}
fn remount_raw(dir: &str, flags: c_ulong) -> c_int {
    unsafe { mount(std::ptr::null(), cs(dir).as_ptr(), std::ptr::null(), MS_REMOUNT_BIND | flags, std::ptr::null()) }
}

/// The volume `src` cannot be written. The new mount calls refuse a read-write mount of it as mount(2) does, and mount it read-only.
fn protected_volume(t: &mut T, src: &str, dir: &str, ty: &str) {
    const FSCONFIG_SET_FLAG: c_long = 0;
    const FSCONFIG_SET_STRING: c_long = 1;
    const FSCONFIG_CMD_CREATE: c_long = 6;
    const FSCONFIG_CMD_RECONFIGURE: c_long = 7;
    let sys = |r: c_long| if r < 0 { -errno_of(std::io::Error::last_os_error()) } else { r as i32 };
    let null = std::ptr::null::<c_char>();
    let config = |fd: i32, cmd: c_long, key: Option<&str>, val: Option<&str>| {
        let (k, v) = (key.map(cs), val.map(cs));
        sys(unsafe { syscall(431, fd as c_long, cmd, k.as_ref().map_or(null, |s| s.as_ptr()), v.as_ref().map_or(null, |s| s.as_ptr()), 0 as c_long) })
    };
    let open = |ro: bool| {
        let fd = sys(unsafe { syscall(430, cs(ty).as_ptr(), 1 as c_long) });
        let a = config(fd, FSCONFIG_SET_STRING, Some("source"), Some(src));
        let b = if ro { config(fd, FSCONFIG_SET_FLAG, Some("ro"), None) } else { 0 };
        (fd, if a != 0 { a } else { b })
    };
    let no = |e: i32| e == -30 || e == -13; // EROFS; Linux: EACCES from some versions on
    let r = -mnt2(src, dir, ty, 0);
    t.check("vp_mount_rw_refused", no(r) && info(dir).is_none(), (r, info(dir)));
    let (fd, r) = open(false);
    t.check("vp_context", fd >= 0 && r == 0, (fd, r));
    let c = config(fd, FSCONFIG_CMD_CREATE, None, None);
    let m = sys(unsafe { syscall(432, fd as c_long, 1 as c_long, 0 as c_long) });
    t.check("vp_create_rw_refused", no(c) && m == -22, (c, m));
    // read-only asked for the mount alone comes too late
    unsafe { close(fd) };
    let (fd, _) = open(false);
    let c = config(fd, FSCONFIG_CMD_CREATE, None, None);
    let m = sys(unsafe { syscall(432, fd as c_long, 1 as c_long, 1 as c_long) });
    t.check("vp_ro_of_the_mount_alone_refused", no(c) && m == -22, (c, m));
    unsafe { close(fd) };
    let (fd, r) = open(true);
    let c = config(fd, FSCONFIG_CMD_CREATE, None, None);
    let m = sys(unsafe { syscall(432, fd as c_long, 1 as c_long, (8 | 0x10) as c_long) });
    t.check("vp_ro_created", r == 0 && c == 0 && m >= 0, (r, c, m));
    let v = sys(unsafe { syscall(429, m as c_long, cs("").as_ptr(), -100 as c_long, cs(dir).as_ptr(), 4 as c_long) });
    unsafe { close(m); close(fd) };
    t.check("vp_ro_shown", v == 0 && has(dir, &["ro", "noexec", "noatime"], &["rw"]), (v, info(dir)));
    let p = |n: &str| format!("{dir}/{n}");
    let w = (fs::read(p("f1")).map_err(errno_of), fs::OpenOptions::new().write(true).open(p("f1")).err().map(errno_of), fs::create_dir(p("no")).err().map(errno_of));
    t.check("vp_ro_reads_and_is_not_written", w == (Ok(b"one\n".to_vec()), Some(30), Some(30)), &w);
    let fd = sys(unsafe { syscall(433, -100 as c_long, cs(dir).as_ptr(), 1 as c_long) });
    let r = (config(fd, FSCONFIG_SET_FLAG, Some("rw"), None), config(fd, FSCONFIG_CMD_RECONFIGURE, None, None));
    unsafe { close(fd) };
    let w = fs::create_dir(p("no")).err().map(errno_of);
    t.check("vp_no_change_to_rw", fd >= 0 && r.0 == 0 && r.1 < 0 && has(dir, &["ro"], &["rw"]) && w == Some(30), (fd, r, info(dir), w));
    t.check("vp_umount", um(dir) && info(dir).is_none(), info(dir));
}

/// nosymfollow: a link on the mount is ELOOP where it would be followed; its text can be read.
fn nosymfollow(t: &mut T) {
    let (a, l, u, work) = (d("a"), d("l"), d("u"), d("w"));
    for kind in ["tmpfs", "overlay"] {
        let r = if kind == "tmpfs" { mnt(&["-t", "tmpfs", "none", &a]) } else { mnt(&["-t", "overlay", "-o", &format!("lowerdir={l},upperdir={u},workdir={work}"), "overlay", &a]) };
        if r.0 != 0 { println!("mo_nosymfollow_{kind}: SKIP ({})", r.1.trim()); continue; }
        let p = |n: &str| format!("{a}/{n}");
        let _ = fs::create_dir(p("dir"));
        let _ = fs::write(p("dir/f"), "x");
        let _ = std::os::unix::fs::symlink("dir/f", p("lf"));
        let _ = std::os::unix::fs::symlink("dir", p("ld"));
        let at = |n: &str| fs::read(p(n)).err().map(errno_of);
        t.check(&format!("mo_nosymfollow_{kind}_before"), at("lf").is_none() && at("ld/f").is_none(), (at("lf"), at("ld/f")));
        let r = remount_bind(&a, 256);
        t.check(&format!("mo_nosymfollow_{kind}_shown"), r == 0 && has(&a, &["nosymfollow"], &[]), info(&a));
        let st = fs::metadata(p("lf")).err().map(errno_of);
        t.check(&format!("mo_nosymfollow_{kind}_eloop"), at("lf") == Some(40) && at("ld/f") == Some(40) && st == Some(40), (at("lf"), at("ld/f"), st));
        // A trailing slash, or `..` behind the link, goes through another walk of the kernel.
        let w = ["ld/", "ld/.", "ld/../dir/f", "ld/../dir"].map(|n| fs::metadata(p(n)).err().map(errno_of));
        t.check(&format!("mo_nosymfollow_{kind}_eloop_walk"), w == [Some(40); 4] && fs::metadata(p("dir/../dir/")).is_ok(), w);
        let r = (fs::read_link(p("lf")).is_ok(), fs::symlink_metadata(p("lf")).is_ok(), at("dir/f"));
        let s = |n: &str| std::os::unix::net::UnixListener::bind(p(n)).err().map(errno_of);
        let q = (s("ld/sock"), s("dir/sock"), std::os::unix::net::UnixStream::connect(p("ld/sock")).err().map(errno_of));
        t.check(&format!("mo_nosymfollow_{kind}_socket"), q == (Some(40), None, Some(40)), q);
        t.check(&format!("mo_nosymfollow_{kind}_others"), r == (true, true, None), r);
        t.check(&format!("mo_nosymfollow_{kind}_undone"), remount_bind(&a, 0) == 0 && at("ld/f").is_none(), at("ld/f"));
        um(&a);
        // Asked for by the mount itself, not by a later remount.
        let o = cs(&if kind == "tmpfs" { String::new() } else { format!("lowerdir={l},upperdir={u},workdir={work}") });
        let r = unsafe { mount(cs(kind).as_ptr(), cs(&a).as_ptr(), cs(kind).as_ptr(), 1024 | 256, o.as_ptr().cast()) };
        let _ = std::os::unix::fs::symlink("dir", p("ln"));
        let q = fs::read_dir(p("ln")).err().map(errno_of);
        t.check(&format!("mo_nosymfollow_{kind}_from_the_start"), r == 0 && has(&a, &["noatime", "nosymfollow"], &[]) && q == Some(40), (r, info(&a), q));
        um(&a);
        let _ = fs::remove_dir_all(&u).and_then(|_| fs::create_dir(&u));
    }
}

/// MOUNT_ATTR_NOSYMFOLLOW of fsmount, and of mount_setattr on the new mount and by its path, set and taken away. An attribute that
/// does not exist is EINVAL.
fn nosymfollow_attr(t: &mut T) {
    const NOSYM: u64 = 0x200000;
    let a = d("a");
    let in_ns = |f: &dyn Fn() -> i32| in_child(|| if en(unsafe { unshare(0x20000) }) != 0 || en(unsafe { mount(std::ptr::null(), cs("/").as_ptr(), std::ptr::null(), 0x44000, std::ptr::null()) }) != 0 { 100 } else { f() });
    let new = |attr: u64| unsafe {
        let fs = syscall(430, cs("tmpfs").as_ptr(), 0u64);
        if fs < 0 || syscall(431, fs, 6u64, 0u64, 0u64, 0u64) != 0 { return -1000; }
        let m = syscall(432, fs, 0u64, attr);
        if m < 0 { -(errno_of(std::io::Error::last_os_error()) as i64) } else { m as i64 }
    };
    let set = |fd: i64, path: &str, flags: u64, on: u64, off: u64| unsafe {
        let v = [on, off, 0u64, 0];
        if syscall(442, fd, cs(path).as_ptr(), flags, v.as_ptr(), 32u64) == 0 { 0 } else { errno_of(std::io::Error::last_os_error()) }
    };
    let at = |m: i64| unsafe { syscall(429, m, cs("").as_ptr(), -100i64, cs(&a).as_ptr(), 4u64) == 0 };
    // 0: links are followed; 40: ELOOP.
    let link = || { let l = format!("{a}/l"); let _ = std::os::unix::fs::symlink("f", &l); let _ = fs::write(format!("{a}/f"), "x"); fs::read(&l).err().map_or(0, errno_of) };
    let r = in_ns(&|| { let m = new(NOSYM); if m < 0 { return (-m) as i32; } if !at(m) { return 101; } if link() == 40 && has(&a, &["nosymfollow"], &[]) { 0 } else { 102 } });
    t.check("mo_attr_fsmount", r == 0, r);
    let r = in_ns(&|| {
        let m = new(0);
        if m < 0 { return (-m) as i32; }
        let q = set(m, "", 0x1000, NOSYM, 0);
        if q != 0 { return q; }
        if !at(m) { return 101; }
        if link() != 40 { return 102; }
        if set(-100, &a, 0, 0, NOSYM) != 0 || link() != 0 { return 103; }
        if set(-100, &a, 0, NOSYM, 0) != 0 || link() != 40 { return 104; }
        0
    });
    t.check("mo_attr_setattr", r == 0, r);
    let r = in_ns(&|| if new(0x400000) == -22 && set(-100, "/", 0, 0x400000, 0) == 22 { 0 } else { 1 });
    t.check("mo_attr_unknown", r == 0, r);
}

/// The longest paths, names of one letter: no link and no ELOOP on a nosymfollow mount, nor behind a link that leads there.
fn nosymfollow_deep(t: &mut T) {
    let (a, b, c) = (d("a"), d("b"), d("c"));
    let r = (mnt(&["-t", "tmpfs", "none", &a]).0, mnt(&["-t", "tmpfs", "none", &c]).0, mnt(&["-o", "bind", &a, &b]).0);
    let way = "/d".repeat(1900);
    let made = fs::create_dir_all(format!("{a}{way}")).and_then(|_| fs::write(format!("{a}{way}/f"), "x"));
    let q = (remount_bind(&a, 256), remount_bind(&b, 256));
    t.check("mo_nosymfollow_deep_mounts", r == (0, 0, 0) && q == (0, 0) && made.is_ok(), (r, q, made));
    for (kind, at) in [("own", &a), ("bind", &b)] {
        let from = format!("{c}/{kind}");
        let ok = std::os::unix::fs::symlink(at, &from).is_ok();
        let r = [at, &from].map(|p| (fs::read(format!("{p}{way}/f")).err().map(errno_of), fs::rename(format!("{p}{way}/f"), format!("{p}{way}/g")).and_then(|_| fs::rename(format!("{p}{way}/g"), format!("{p}{way}/f"))).err().map(errno_of)));
        t.check(&format!("mo_nosymfollow_deep_{kind}"), ok && r == [(None, None); 2], r);
    }
    um(&b);
    um(&a);
    um(&c);
}

/// A link outside leads onto a nosymfollow bind mount and to a second link there: that one is ELOOP, a file there is not. Once for
/// a link on another mounted file system and once for one in /tmp itself; the source's own links are free.
fn nosymfollow_second(t: &mut T) {
    let (a, b, c) = (d("a"), d("b"), d("c"));
    let r = (mnt(&["-t", "tmpfs", "none", &a]).0, mnt(&["-t", "tmpfs", "none", &c]).0);
    let link = |to: &str, at: String| { let _ = fs::remove_file(&at); std::os::unix::fs::symlink(to, at) };
    let made = fs::create_dir(format!("{a}/dir")).and_then(|_| fs::write(format!("{a}/dir/f"), "x"))
        .and_then(|_| link("dir", format!("{a}/ld"))).and_then(|_| link("dir/f", format!("{a}/lf")));
    let q = (mnt(&["-o", "bind", &a, &b]).0, remount_bind(&b, 256));
    t.check("mo_nosymfollow_second_mounts", r == (0, 0) && q == (0, 0) && made.is_ok() && has(&b, &["nosymfollow"], &[]), (r, q, info(&b)));
    for (name, from) in [("mount", format!("{c}/out")), ("tmp", d("out"))] {
        let _ = link(&b, from.clone());
        let at = |n: &str| fs::read(format!("{from}/{n}")).err().map(errno_of);
        let r = (at("lf"), at("ld/f"), at("dir/f"), fs::read_link(format!("{from}/lf")).is_ok());
        t.check(&format!("mo_nosymfollow_second_{name}"), r == (Some(40), Some(40), None, true), r);
        // The last link is the outer one, its target the inner one.
        let _ = link(&format!("{b}/lf"), format!("{from}2"));
        let r = fs::read(format!("{from}2")).err().map(errno_of);
        t.check(&format!("mo_nosymfollow_second_{name}_last"), r == Some(40), r);
        let _ = (link(&a, from.clone()), link(&format!("{a}/lf"), format!("{from}2")));
        let r = (at("lf"), at("ld/f"), fs::read(format!("{from}2")).err().map(errno_of));
        t.check(&format!("mo_nosymfollow_second_{name}_source"), r == (None, None, None), r);
        let _ = (fs::remove_file(&from), fs::remove_file(format!("{from}2")));
    }
    um(&b);
    um(&c);
    um(&a);
}

/// Does reading `file` move its access time, which is set to long before the last change first?
fn read_moves_atime(file: &str) -> Option<bool> {
    let old = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000);
    fs::OpenOptions::new().write(true).open(file).ok()?.set_times(fs::FileTimes::new().set_accessed(old)).ok()?;
    fs::read(file).ok()?;
    Some(fs::metadata(file).ok()?.accessed().ok()? != old)
}

/// noatime of one bind mount of a volume that keeps access times, here and in another mount namespace.
fn noatime_per_mount(t: &mut T) {
    let (dir, a) = ("/home/.mountopt-dir", d("a"));
    if fs::create_dir_all(dir).is_err() || fs::write(format!("{dir}/f"), "x").is_err() { println!("mo_noatime: SKIP (/home is not writable)"); return; }
    let (direct, bound) = (format!("{dir}/f"), format!("{a}/f"));
    if read_moves_atime(&direct) != Some(true) { println!("mo_noatime: SKIP (/home keeps no access times)"); }
    else {
        let r = (mnt(&["-o", "bind", dir, &a]).0, remount_bind(&a, 1024));
        t.check("mo_noatime_bind", r == (0, 0) && read_moves_atime(&bound) == Some(false), (r, info(&a)));
        t.check("mo_noatime_source", read_moves_atime(&direct) == Some(true), "the source keeps its access times");
        um(&a);
        let r = Command::new("/proc/self/exe").arg("child-ns").arg(dir).arg(&a).status().ok().and_then(|s| s.code());
        t.check("mo_flags_other_ns", r == Some(0), r);
    }
    let _ = fs::remove_dir_all(dir);
}

/// In a mount namespace of its own, the cwd in what the mount on `b` hides, or (`inside`) in the mount: 0, or the number of the step
/// that failed.
fn child_copied(b: &str, inside: bool) -> i32 {
    if inside && std::env::set_current_dir(b).is_err() { return 5; }
    if unsafe { unshare(0x20000) } != 0 { return 1; }
    if unsafe { mount(cs("none").as_ptr(), cs("/").as_ptr(), std::ptr::null(), 0x4000 | (1 << 18), std::ptr::null()) } != 0 { return 2; }
    if inside && (um_err(b) != 16 || std::env::set_current_dir("/").is_err()) { return 3; }
    if um_err(b) != 0 { return 4; }
    0
}

/// In a mount namespace of its own: 0, or the number of the step that failed.
fn child_ns(dir: &str, a: &str) -> i32 {
    if unsafe { unshare(0x20000) } != 0 { return 1; }
    if unsafe { mount(cs("none").as_ptr(), cs("/").as_ptr(), std::ptr::null(), 0x4000 | (1 << 18), std::ptr::null()) } != 0 { return 2; }
    if mnt(&["-o", "bind", dir, a]).0 != 0 { return 3; }
    if remount_bind(a, 1024 | 256) != 0 || !has(a, &["noatime", "nosymfollow"], &["relatime"]) { return 4; }
    if read_moves_atime(&format!("{a}/f")) != Some(false) { return 5; }
    if read_moves_atime(&format!("{dir}/f")) != Some(true) { return 6; }
    if std::os::unix::fs::symlink("f", format!("{dir}/l")).is_err() || fs::read(format!("{dir}/l")).is_err() { return 7; }
    if fs::read(format!("{a}/l")).err().map(errno_of) != Some(40) || fs::read_link(format!("{a}/l")).is_err() { return 8; }
    if fs::create_dir(format!("{dir}/sd")).is_err() || std::os::unix::fs::symlink("sd", format!("{dir}/dl")).is_err() { return 10; }
    for n in ["dl/", "dl/../f"] {
        if fs::metadata(format!("{dir}/{n}")).is_err() { return 11; }
        if fs::metadata(format!("{a}/{n}")).err().map(errno_of) != Some(40) { return 12; }
    }
    if remount_bind(a, 0) != 0 || !has(a, &["noatime"], &["nosymfollow"]) || fs::read(format!("{a}/l")).is_err() { return 9; }
    if fs::write(format!("{dir}/x"), "x").is_err() { return 13; }
    match ro_with_writer(a, dir) { 0 => 0, n => 20 + n }
}

/// noexec belongs to the mount a file is reached through, not to its file system.
fn noexec_per_mount(t: &mut T) {
    let (a, b) = (d("a"), d("b"));
    mnt(&["-t", "tmpfs", "none", &a]);
    let (pa, pb) = (format!("{a}/p"), format!("{b}/p"));
    put_prog(&pa);
    let r = mnt(&["-o", "bind,noexec", &a, &b]);
    t.check("mo_noexec_bind_mmap", r.0 == 0 && map_in(&pb) == 1, (&r, map_in(&pb)));
    t.check("mo_noexec_bind_exec", run(&pb) == -13, run(&pb));
    t.check("mo_noexec_source_free", map_in(&pa) == 0 && run(&pa) == 42, (map_in(&pa), run(&pa)));
    // Below a descriptor of the bind mount, and through a link that leads out of it.
    let r = fs::File::open(&b).map_err(errno_of).and_then(|f| ofile(&f, "p", 0)).map(|f| map_exec(&f));
    t.check("mo_noexec_bind_openat", r == Ok(1), r);
    let _ = std::os::unix::fs::symlink(std::env::current_exe().unwrap_or_default(), format!("{a}/out"));
    t.check("mo_noexec_link_out", map_in(&format!("{b}/out")) == 0, map_in(&format!("{b}/out")));
    um(&b);
    // The other way round: the source is noexec, the bind mount is told not to be.
    unsafe { mount(cs("none").as_ptr(), cs(&a).as_ptr(), cs("none").as_ptr(), MS_REMOUNT_BIND | 8, std::ptr::null()) };
    let r = mnt(&["-o", "bind", &a, &b]);
    t.check("mo_noexec_bind_copies", r.0 == 0 && has(&b, &["noexec"], &[]) && map_in(&pb) == 1, (&r, info(&b)));
    let r = unsafe { mount(cs("none").as_ptr(), cs(&b).as_ptr(), cs("none").as_ptr(), MS_REMOUNT_BIND, std::ptr::null()) };
    t.check("mo_noexec_bind_lifted", r == 0 && map_in(&pb) == 0 && run(&pb) == 42, (r, map_in(&pb), run(&pb)));
    t.check("mo_noexec_source_keeps", map_in(&pa) == 1 && run(&pa) == -13, (map_in(&pa), run(&pa)));
    um(&b);
    um(&a);
}

/// nodev belongs to the mount too; and noexec is found by a link from elsewhere, and on a file that was open before.
fn per_mount_more(t: &mut T) {
    let (a, b, l, u, w) = (d("a"), d("b"), d("l"), d("u"), d("w"));
    for kind in ["tmpfs", "overlay"] {
        let r = if kind == "tmpfs" { mnt(&["-t", "tmpfs", "-o", "nodev", "none", &a]) }
                else { mnt(&["-t", "overlay", "-o", &format!("nodev,lowerdir={l},upperdir={u},workdir={w}"), "overlay", &a]) };
        if r.0 != 0 { println!("mo_more_{kind}: SKIP ({})", r.1.trim()); continue; }
        let n = |s: &str| format!("mo_more_{kind}_{s}");
        let r = mnt(&["-o", "bind", &a, &b]);
        t.check(&n("nodev_copied"), r.0 == 0 && dev_in(&b) == 13, (&r, dev_in(&b)));
        let set = |dir: &str, fl: c_ulong| unsafe { mount(cs("none").as_ptr(), cs(dir).as_ptr(), cs("none").as_ptr(), MS_REMOUNT_BIND | fl, std::ptr::null()) };
        let r = set(&b, 0);
        t.check(&n("nodev_lifted"), r == 0 && dev_in(&b) == 0, (r, dev_in(&b)));
        t.check(&n("nodev_source_keeps"), dev_in(&a) == 13, dev_in(&a));
        um(&b);
        // A file that was open when its mount became noexec; then a link to it from a mount without flags.
        let p = format!("{a}/p");
        put_prog(&p);
        let f = fs::File::open(&p).unwrap();
        t.check(&n("exec_before"), map_exec(&f) == 0, map_exec(&f));
        let r = set(&a, 8);
        t.check(&n("exec_after"), r == 0 && map_exec(&f) == 1, (r, map_exec(&f)));
        drop(f);
        mnt(&["-t", "tmpfs", "none", &b]);
        let link = format!("{b}/link");
        let _ = std::os::unix::fs::symlink(&p, &link);
        t.check(&n("link_in"), map_in(&link) == 1 && run(&link) == -13, (map_in(&link), run(&link)));
        um(&b);
        set(&a, 0);
        let _ = fs::remove_file(&p);
        um(&a);
    }
}

/// Exchange two names: 0 or the errno.
fn exchange(a: &str, b: &str) -> i32 {
    let nr: c_long = if cfg!(target_arch = "aarch64") { 276 } else { 316 };
    if unsafe { syscall(nr, -100 as c_long, cs(a).as_ptr(), -100 as c_long, cs(b).as_ptr(), 2 as c_long) } == 0 { 0 } else { errno_of(std::io::Error::last_os_error()) }
}

/// Which mount's nodev counts for a device: that of the mount it is reached on, for the file that is really opened.
fn nodev_of_which(t: &mut T) {
    use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
    let (a, l, u, w) = (d("a"), d("l"), d("u"), d("w"));
    // `s` is bound to `m` beside it, so `..` leads to the same directory from both.
    let (s, m, out) = (format!("{a}/s"), format!("{a}/m"), format!("{a}/out"));
    let open = |p: &str| fs::File::open(p).err().map_or(0, errno_of);
    for kind in ["tmpfs", "overlay"] {
        let n = |x: &str| format!("mo_which_{kind}_{x}");
        let r = if kind == "tmpfs" { mnt(&["-t", "tmpfs", "none", &a]) }
                else { mnt(&["-t", "overlay", "-o", &format!("lowerdir={l},upperdir={u},workdir={w}"), "overlay", &a]) };
        if r.0 != 0 { println!("mo_which_{kind}: SKIP ({})", r.1.trim()); continue; }
        for x in [&s, &m] { let _ = fs::create_dir(x); }
        let made = [&out, &format!("{s}/in")].iter().all(|p| unsafe { mknod(cs(p).as_ptr(), 0o020666, 0x103) } == 0);
        for (to, name) in [("../out", "up"), ("in", "stay")] { let _ = std::os::unix::fs::symlink(to, format!("{s}/{name}")); }
        let r = mnt(&["-o", "bind", &s, &m]);
        t.check(&n("made"), made && r.0 == 0, (made, r));
        let set = |dir: &str, fl: c_ulong| unsafe { mount(cs("none").as_ptr(), cs(dir).as_ptr(), cs("none").as_ptr(), MS_REMOUNT_BIND | fl, std::ptr::null()) };
        let see = || ["in", "stay", "up"].map(|f| open(&format!("{m}/{f}")));
        let r = (set(&a, 0), set(&m, 4), see());
        t.check(&n("bind_nodev"), r == (0, 0, [13, 13, 0]), r);
        // By a descriptor that only names the node, and by its handle: the mount of the descriptor counts.
        // (Not by `custom_flags`, which leaves O_PATH out on some C libraries.)
        let by = |dir: &str| fs::File::open(dir).ok().and_then(|at| ofile(&at, "in", 0o10000000).ok()).map_or(-1, |f| open(&format!("/proc/self/fd/{}", f.as_raw_fd())));
        let r = (by(&m), by(&s));
        t.check(&n("path_fd"), r == (13, 0), r);
        let (mut h, mut id) = ([0u32; 34], 0);
        h[0] = 128;
        if unsafe { name_to_handle_at(-100, cs(&format!("{s}/in")).as_ptr(), h.as_mut_ptr(), &mut id, 0) } == 0 {
            let mut by = |dir: &str| {
                let at = fs::File::open(dir).unwrap();
                let fd = unsafe { open_by_handle_at(at.as_raw_fd(), h.as_mut_ptr(), 0o2000000) };
                if fd < 0 { errno_of(std::io::Error::last_os_error()) } else { drop(unsafe { fs::File::from_raw_fd(fd) }); 0 }
            };
            let r = (by(&m), by(&s));
            t.check(&n("handle"), r == (13, 0), r);
        } else { println!("{}: SKIP (no handles)", n("handle")); }
        // The name goes back and forth between a file and a device: an open gets the file or EACCES.
        let (x, y, stop) = (format!("{s}/x"), format!("{s}/y"), AtomicBool::new(false));
        fs::write(&x, "x").unwrap();
        unsafe { mknod(cs(&y).as_ptr(), 0o020666, 0x103) };
        let e = exchange(&x, &y);
        if e == 0 {
            let (mut files, mut refused, mut other) = (0u32, 0u32, Vec::new());
            std::thread::scope(|sc| {
                sc.spawn(|| while !stop.load(SeqCst) { exchange(&x, &y); });
                let from = std::time::Instant::now();
                while from.elapsed().as_millis() < 1500 {
                    match fs::File::open(format!("{m}/x")) {
                        Ok(f) if f.metadata().is_ok_and(|m| m.is_file()) => files += 1,
                        Ok(_) => { other.push(0); break; }
                        Err(e) => { let e = errno_of(e); if e == 13 { refused += 1 } else { other.push(e); break; } }
                    }
                }
                stop.store(true, SeqCst);
            });
            t.check(&n("name_changes"), other.is_empty() && files + refused > 0, (files, refused, &other));
        } else { println!("{}: SKIP (exchange: errno {e})", n("name_changes")); }
        // The other way round: devices on the bind mount alone.
        let r = (set(&a, 4), set(&m, 0), see());
        t.check(&n("volume_nodev"), r == (0, 0, [0, 0, 13]), r);
        um(&m);
        set(&a, 0);
        let _ = (fs::remove_dir_all(&s), fs::remove_file(&out), fs::remove_dir(&m));
        um(&a);
    }
}

/// A device node of an overlay that was mounted in a user namespace opens for nobody (Linux SB_I_NODEV), by no name and after no
/// remount, although the overlay has no nodev.
fn userns_overlay(t: &mut T) {
    let (a, b, c, l, u, w) = (d("a"), d("b"), d("c"), d("l"), d("u"), d("w"));
    let bind = |from: &str, to: &str| if unsafe { mount(cs(from).as_ptr(), cs(to).as_ptr(), cs("none").as_ptr(), 4096, std::ptr::null()) } == 0 { 0 } else { errno_of(std::io::Error::last_os_error()) };
    let lift = |dir: &str| if unsafe { mount(cs("none").as_ptr(), cs(dir).as_ptr(), cs("none").as_ptr(), MS_REMOUNT_BIND, std::ptr::null()) } == 0 { 0 } else { errno_of(std::io::Error::last_os_error()) };
    let open = |dir: &str| fs::File::open(format!("{dir}/dev")).err().map_or(0, errno_of);
    let made = unsafe { mknod(cs(&format!("{l}/dev")).as_ptr(), 0o020666, 0x103) };
    let (opts, said) = (format!("lowerdir={l},upperdir={u},workdir={w}"), format!("{u}/said"));
    // The same overlay of the host's root.
    let r = (made, mnt(&["-t", "overlay", "-o", &opts, "overlay", &a]).0, open(&a));
    t.check("mo_userns_overlay_control", r == (0, 0, 0), r);
    um(&a);
    let mut pid = unsafe { fork() };
    if pid == 0 {
        if unsafe { unshare(0x10020000) } != 0 { unsafe { _exit(1) } }
        for _ in 0..500 { if unsafe { geteuid() } == 0 { break; } std::thread::sleep(std::time::Duration::from_millis(10)); }
        let none = cs("none");
        let opts = cs(&format!("{opts},userxattr"));
        let ok = unsafe { mount(none.as_ptr(), cs("/").as_ptr(), std::ptr::null(), 0x4000 | (1 << 18), std::ptr::null()) == 0
            && mount(cs("overlay").as_ptr(), cs(&a).as_ptr(), cs("overlay").as_ptr(), 0, opts.as_ptr().cast()) == 0 };
        if !ok { unsafe { _exit(2) } }
        let first = open(&a);
        let r = [first, bind(&a, &b), open(&b), lift(&a), open(&a), lift(&b), open(&b)];
        let _ = fs::write(format!("{a}/said"), format!("{r:?}\n"));
        loop { unsafe { pause(); } }
    }
    // The id maps, once the child has its namespace.
    let (mut mapped, mut answer) = (false, String::new());
    for _ in 0..500 {
        if !mapped {
            let own = |p: &str| fs::read_link(format!("/proc/{p}/ns/user")).ok();
            let there = own(&pid.to_string());
            mapped = there.is_some() && there != own("self")
                && ["gid_map", "uid_map"].iter().all(|m| fs::write(format!("/proc/{pid}/{m}"), "0 0 1\n").is_ok());
        }
        answer = fs::read_to_string(&said).unwrap_or_default();
        if answer.ends_with('\n') { break; }
        if unsafe { waitpid(pid, std::ptr::null_mut(), 1) } == pid { pid = -1; break; }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    if !answer.ends_with('\n') { println!("mo_userns_overlay: SKIP (no overlay in a user namespace, mapped {mapped})"); }
    else {
        t.check("mo_userns_overlay_inside", answer.trim() == "[13, 0, 13, 0, 13, 0, 13]", answer.trim());
        // From here, by the way through /proc; a bind of it is refused, or opens the device no more than the rest.
        let there = format!("/proc/{pid}/root{a}");
        let r = (open(&there), bind(&there, &c));
        let e = if r.1 == 0 { (lift(&c), open(&c)) } else { (0, 13) };
        t.check("mo_userns_overlay_outside", r.0 == 13 && (r.1 == 0 || r.1 == 22) && e == (0, 13), (r, e));
        if r.1 == 0 { um(&c); }
    }
    if pid > 0 { unsafe { kill(pid, 9); waitpid(pid, std::ptr::null_mut(), 0); } }
    let _ = (fs::remove_file(format!("{l}/dev")), fs::remove_file(&said));
}

/// Set-ID bits count by the mount the program is on, whatever name leads there.
fn set_id(t: &mut T) {
    let (a, b, c) = (d("a"), d("b"), d("c"));
    let r = [&a, &c].map(|x| mnt(&["-t", "tmpfs", "none", x]).0);
    let s = format!("{a}/s");
    put_prog(&s);
    let _ = fs::set_permissions(&s, fs::Permissions::from_mode(0o4755));
    // As another user: does the program run with user id 0?
    let root = |p: &str| -> Option<bool> {
        let pid = unsafe { fork() };
        if pid == 0 {
            if unsafe { setgroups(0, std::ptr::null()) != 0 || setgid(1000) != 0 || setuid(1000) != 0 } { exit(9); }
            use std::os::unix::process::CommandExt;
            let _ = Command::new(p).arg("euid").exec();
            exit(8);
        }
        let mut st = -1;
        if pid < 0 || unsafe { waitpid(pid, &mut st, 0) } != pid { return None; }
        match st >> 8 { 0 => Some(true), 1 => Some(false), _ => None }
    };
    for (to, name) in [(format!("{b}/s"), "file"), (b.clone(), "dir")] { let _ = std::os::unix::fs::symlink(to, format!("{c}/{name}")); }
    let by = [format!("{b}/s"), format!("{c}/file"), format!("{c}/dir/s"), format!("/proc/self/root{c}/dir/s")];
    let plain = root(&s);
    if plain.is_none() { println!("mo_setid: SKIP (no other user)"); um(&c); um(&a); return; }
    let m = mnt(&["-o", "bind,nosuid", &a, &b]);
    let e = by.each_ref().map(|p| root(p));
    t.check("mo_setid_nosuid", r == [0, 0] && m.0 == 0 && e == [Some(false); 4], (r, &m, e));
    // By descriptor: the mount it was opened on counts.
    let e = [&s, &by[0]].map(|p| fs::File::open(p).ok().and_then(|f| {
        let st = in_child(|| {
            if unsafe { setgroups(0, std::ptr::null()) != 0 || setgid(1000) != 0 || setuid(1000) != 0 } { return 9; }
            exec_fd(&f, &["prog", "euid"]);
            8
        });
        match st { 0 => Some(true), 1 => Some(false), _ => None }
    }));
    t.check("mo_setid_descriptor", e == [plain, Some(false)], (plain, e));
    um(&b);
    // LeandrOS has every bind mount without them; Linux only one with nosuid. By every name the same.
    let m = mnt(&["-o", "bind", &a, &b]);
    let e = by.each_ref().map(|p| root(p));
    t.check("mo_setid_bind", m.0 == 0 && e[0].is_some() && e.iter().all(|x| *x == e[0]), (&m, e));
    t.check("mo_setid_source", root(&s) == plain, (plain, root(&s)));
    um(&b);
    um(&c);
    um(&a);
}

/// The flags of a bind mount are in force whatever name leads to it, also /proc/<pid>/cwd and root.
fn proc_dirs(t: &mut T) {
    let (a, b) = (d("a"), d("b"));
    mnt(&["-t", "tmpfs", "none", &a]);
    put_prog(&format!("{a}/p"));
    let node = unsafe { mknod(cs(&format!("{a}/null")).as_ptr(), 0o020666, 0x103) } == 0;
    let r = mnt(&["-o", "bind,ro,nodev,noexec", &a, &b]);
    t.check("mo_procdir_mount", r.0 == 0 && has(&b, &["ro", "nodev", "noexec"], &[]), (&r, info(&b)));
    let strict = |t: &mut T, name: &str, dir: &str| {
        let e = |r: std::io::Result<fs::File>| r.err().map_or(0, errno_of);
        let w = e(fs::File::create(format!("{dir}/x")));
        t.check(&format!("{name}_create"), w == 30, w);
        let w = e(fs::OpenOptions::new().write(true).open(format!("{dir}/p")));
        t.check(&format!("{name}_write"), w == 30, w);
        let w = fs::remove_file(format!("{dir}/p")).err().map_or(0, errno_of);
        t.check(&format!("{name}_unlink"), w == 30, w);
        let w = fs::set_permissions(format!("{dir}/p"), fs::Permissions::from_mode(0o755)).err().map_or(0, errno_of);
        t.check(&format!("{name}_chmod"), w == 30, w);
        let p = format!("{dir}/p");
        t.check(&format!("{name}_exec"), run(&p) == -13, run(&p));
        t.check(&format!("{name}_mmap"), map_in(&p) == 1, map_in(&p));
        if node { let w = e(fs::File::open(format!("{dir}/null"))); t.check(&format!("{name}_dev"), w == 13, w); }
    };
    let old = std::env::current_dir();
    let _ = std::env::set_current_dir(&b);
    strict(t, "mo_procdir_self_cwd", "/proc/self/cwd");
    strict(t, "mo_procdir_twice", &format!("/proc/self/root{b}"));
    // Many roots one after the other, up to the 40 links a path may have, and a descriptor behind one.
    let me = std::process::id();
    for n in [3, 5, 39] { strict(t, &format!("mo_procdir_roots_{n}"), &format!("{}{b}", format!("/proc/{me}/root").repeat(n))); }
    for (name, root, n) in [("pid", format!("/proc/{me}/root"), 41), ("self", "/proc/self/root".into(), 21)] {
        let r = fs::File::open(format!("{}{b}/p", root.repeat(n))).err().map_or(0, errno_of);
        t.check(&format!("mo_procdir_too_many_{name}"), r == 40, r);
    }
    let (dir, top) = (fs::File::open(&b).unwrap(), fs::File::open("/").unwrap());
    strict(t, "mo_procdir_root_fd", &format!("/proc/self/root/proc/self/fd/{}", dir.as_raw_fd()));
    strict(t, "mo_procdir_fd_root", &format!("/proc/self/fd/{}/proc/self/root{b}", top.as_raw_fd()));
    let free = fs::File::open(&a).unwrap();
    let r = fs::File::create(format!("/proc/self/root/proc/self/fd/{}/y", free.as_raw_fd())).err().map(errno_of);
    t.check("mo_procdir_root_fd_free", r.is_none(), r);
    drop((dir, top, free));
    // Symbolic links that lead there: from another file system, from the one that is covered, from inside the mount, and
    // for a process with another root. What the mount covers is not seen by any of them.
    let (c, top) = (d("c"), format!("{a}/top"));
    let m = format!("{a}/m");
    for x in [&top, &m] { let _ = fs::create_dir(x); }
    let _ = (fs::copy(format!("{a}/p"), format!("{top}/p")), fs::write(format!("{top}/who"), "mount"), fs::write(format!("{m}/who"), "covered"));
    let _ = (std::os::unix::fs::symlink("../m", format!("{top}/back")), std::os::unix::fs::symlink("m", format!("{a}/rel")), std::os::unix::fs::symlink("/m", format!("{a}/jail")));
    if node { unsafe { mknod(cs(&format!("{top}/null")).as_ptr(), 0o020666, 0x103); } }
    let r = (mnt(&["-t", "tmpfs", "none", &c]), mnt(&["-o", "bind,ro,nodev,noexec", &top, &m]));
    let _ = std::os::unix::fs::symlink(&m, format!("{c}/abs"));
    let _ = std::os::unix::fs::symlink(format!("/proc/self/root{m}"), format!("{c}/proc"));
    t.check("mo_link_mount", r.0 .0 == 0 && r.1 .0 == 0, r);
    for (name, dir) in [("abs", format!("{c}/abs")), ("proc", format!("{c}/proc")), ("rel", format!("{a}/rel")), ("up", format!("{m}/back")), ("up_twice", format!("{m}/back/back"))] {
        let who = fs::read_to_string(format!("{dir}/who")).unwrap_or_default();
        t.check(&format!("mo_link_{name}_file"), who == "mount", who);
        strict(t, &format!("mo_link_{name}"), &dir);
    }
    let pid = unsafe { fork() };
    if pid == 0 {
        let mut t = T { fails: 0 };
        unsafe { chroot(cs(&a).as_ptr()); }
        let _ = std::env::set_current_dir("/");
        for l in ["/jail", "/rel"] {
            let who = fs::read_to_string(format!("{l}/who")).unwrap_or_default();
            t.check(&format!("mo_link_chroot{}_file", l.replace('/', "_")), who == "mount", who);
            let e = fs::write(format!("{l}/x"), "x").err().map(errno_of);
            t.check(&format!("mo_link_chroot{}_write", l.replace('/', "_")), e == Some(30), e);
        }
        exit((t.fails != 0) as i32);
    }
    let mut st = -1;
    if pid > 0 { unsafe { waitpid(pid, &mut st, 0); } }
    t.check("mo_link_chroot", st == 0, (pid, st));
    um(&m);
    // A directory bound onto itself.
    let r = mnt(&["-o", "bind,ro", &top, &top]);
    let _ = std::os::unix::fs::symlink(&top, format!("{c}/itself"));
    let e = [format!("{c}/itself/x"), format!("{top}/x")].map(|p| fs::write(p, "x").err().map(errno_of));
    t.check("mo_link_self_bind", r.0 == 0 && e == [Some(30); 2], (&r, e));
    um(&top);
    um(&c);
    // Another process, which has it as its working directory and as its root.
    let pid = unsafe { fork() };
    if pid == 0 { unsafe { chroot(cs(&b).as_ptr()); loop { pause(); } } }
    if pid > 0 {
        for _ in 0..500 {
            if fs::metadata(format!("/proc/{pid}/root/p")).is_ok() { break; }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        strict(t, "mo_procdir_pid_cwd", &format!("/proc/{pid}/cwd"));
        strict(t, "mo_procdir_pid_root", &format!("/proc/{pid}/root"));
        unsafe { kill(pid, 9); waitpid(pid, std::ptr::null_mut(), 0); }
    } else { t.check("mo_procdir_fork", false, pid); }
    // In a mount namespace of its own.
    let pid = unsafe { fork() };
    if pid == 0 {
        if unsafe { unshare(0x20000) } != 0 { println!("mo_procdir_ns: SKIP ({})", std::io::Error::last_os_error()); exit(0); }
        let mut t = T { fails: 0 };
        let me = std::process::id();
        let dir = fs::File::open(&b).unwrap();
        strict(&mut t, "mo_procdir_ns_cwd", "/proc/self/cwd");
        strict(&mut t, "mo_procdir_ns_root", &format!("/proc/self/root{b}"));
        strict(&mut t, "mo_procdir_ns_roots_39", &format!("{}{b}", format!("/proc/{me}/root").repeat(39)));
        strict(&mut t, "mo_procdir_ns_root_fd", &format!("/proc/self/root/proc/self/fd/{}", dir.as_raw_fd()));
        // A process with a namespace of its own, whose mount nobody else has.
        let c = d("c");
        let other = unsafe { fork() };
        if other == 0 {
            if unsafe { unshare(0x20000) } == 0 {
                unsafe { mount(cs("none").as_ptr(), cs("/").as_ptr(), cs("none").as_ptr(), 0x4000 | 0x40000, std::ptr::null()); }
                mnt(&["-o", "bind,ro,nodev,noexec", &a, &c]);
            }
            loop { unsafe { pause(); } }
        }
        let there = || fs::read_to_string(format!("/proc/{other}/mountinfo")).is_ok_and(|s| s.lines().any(|l| l.contains(&format!(" {c} ro,"))));
        for _ in 0..500 { if there() { break; } std::thread::sleep(std::time::Duration::from_millis(10)); }
        t.check("mo_procdir_ns_third_mount", there() && info(&c).is_none(), info(&c));
        strict(&mut t, "mo_procdir_ns_third", &format!("/proc/{other}/root{c}"));
        let r = fs::File::create(format!("/proc/{other}/root{a}/z")).err().map(errno_of);
        t.check("mo_procdir_ns_third_free", r.is_none(), r);
        unsafe { kill(other, 9); waitpid(other, std::ptr::null_mut(), 0); }
        let r = fs::File::open(format!("{}{b}/p", format!("/proc/{me}/root").repeat(41))).err().map_or(0, errno_of);
        t.check("mo_procdir_ns_too_many", r == 40, r);
        exit((t.fails != 0) as i32);
    }
    let mut st = -1;
    if pid > 0 { unsafe { waitpid(pid, &mut st, 0); } }
    t.check("mo_procdir_ns", st == 0, (pid, st));
    // The source has none of the flags, by such a name either.
    let _ = std::env::set_current_dir(&a);
    let r = (fs::write("/proc/self/cwd/x", "x").err().map(errno_of), run("/proc/self/cwd/p"), map_in("/proc/self/cwd/p"));
    t.check("mo_procdir_source_free", r == (None, 42, 0), r);
    let _ = std::env::set_current_dir(old.unwrap_or_else(|_| "/".into()));
    um(&b);
    um(&a);
}

/// Socket files: bind makes one, so a read-only mount refuses it, and connect finds the one on the mount.
fn sockets(t: &mut T) {
    use std::os::unix::net::{UnixListener, UnixStream};
    let (a, c) = (d("a"), d("c"));
    let r = [&a, &c].map(|x| mnt(&["-t", "tmpfs", "none", x]).0);
    let (top, m, free) = (format!("{a}/top"), format!("{a}/m"), format!("{a}/free"));
    for x in [&top, &m, &free] { let _ = fs::create_dir(x); }
    let live = UnixListener::bind(format!("{top}/live"));
    let outside = UnixListener::bind(format!("{free}/live"));
    let e = |r: std::io::Result<UnixListener>| r.err().map_or(0, errno_of);
    for (to, l) in [(m.clone(), format!("{c}/abs")), ("m".into(), format!("{a}/rel")), ("../free".into(), format!("{top}/out")), (a.clone(), format!("{c}/up"))] {
        let _ = std::os::unix::fs::symlink(to, l);
    }
    let b = mnt(&["-o", "bind,ro", &top, &m]);
    t.check("mo_sock_mount", r == [0, 0] && b.0 == 0 && live.is_ok(), (r, &b));
    let names = [("path", m.clone()), ("proc", format!("/proc/self/root{m}")), ("abs", format!("{c}/abs")), ("rel", format!("{a}/rel")), ("up", format!("{c}/up/m"))];
    let all = |t: &mut T, pre: &str| for (name, dir) in &names {
        let r = (e(UnixListener::bind(format!("{dir}/new"))), e(UnixListener::bind(format!("{dir}/live"))), e(UnixListener::bind(format!("{dir}/no/new"))));
        t.check(&format!("{pre}_{name}_bind"), r == (30, 98, 2), r);
        let r = UnixStream::connect(format!("{dir}/live")).err().map(errno_of);
        t.check(&format!("{pre}_{name}_connect"), r.is_none(), r);
        // A link that leaves the mount.
        let r = e(UnixListener::bind(format!("{dir}/out/{name}")));
        t.check(&format!("{pre}_{name}_out"), r == 0 && fs::remove_file(format!("{free}/{name}")).is_ok(), r);
        let r = UnixStream::connect(format!("{dir}/out/live")).err().map(errno_of);
        t.check(&format!("{pre}_{name}_out_connect"), r.is_none(), r);
    };
    all(t, "mo_sock");
    let pid = unsafe { fork() };
    if pid == 0 {
        if unsafe { unshare(0x20000) } != 0 { println!("mo_sock_ns: SKIP ({})", std::io::Error::last_os_error()); exit(0); }
        let mut t = T { fails: 0 };
        all(&mut t, "mo_sock_ns");
        exit((t.fails != 0) as i32);
    }
    let mut st = -1;
    if pid > 0 { unsafe { waitpid(pid, &mut st, 0); } }
    t.check("mo_sock_ns", st == 0, (pid, st));
    let r = unsafe { mount(cs("none").as_ptr(), cs(&m).as_ptr(), cs("none").as_ptr(), MS_REMOUNT_BIND, std::ptr::null()) };
    let w = e(UnixListener::bind(format!("{c}/abs/new")));
    t.check("mo_sock_writable", r == 0 && w == 0 && fs::metadata(format!("{top}/new")).is_ok(), (r, w));
    um(&m);
    let left = fs::read_dir(&m).map_or(99, |d| d.count());
    t.check("mo_sock_covered_empty", left == 0, left);
    drop((live, outside)); // they keep the mount busy
    um(&c);
    um(&a);
}

/// `run` over and over for two seconds, while another thread does `other` over and over.
fn beside(other: impl Fn() + Sync, mut run: impl FnMut()) {
    use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
    let stop = AtomicBool::new(false);
    std::thread::scope(|s| {
        s.spawn(|| while !stop.load(Relaxed) { other(); });
        let t0 = std::time::Instant::now();
        while t0.elapsed().as_secs() < 2 { for _ in 0..64 { run(); } }
        stop.store(true, Relaxed);
    });
}

/// A file is opened over and over by its path while a tmpfs comes and goes there: each open gives a file that can be read, of the
/// tmpfs or of the folder below, or ENOENT while the tmpfs has no such file yet. Never a file of a file system that is gone.
fn opened_at_the_end(t: &mut T) {
    use std::sync::{atomic::{AtomicU32, Ordering::Relaxed}, Mutex};
    let a = d("a");
    let f = format!("{a}/race");
    for (name, flags) in [("mo_open_while_unmounted", 0), ("mo_open_while_unmounted_lazy", 2)] {
        let _ = fs::write(&f, "base");
        let (opens, inside, bad) = (AtomicU32::new(0), AtomicU32::new(0), Mutex::new(Vec::new()));
        let mut ends = [0u32; 3]; // done, busy, other
        let (mut longest, mut why) = (0, 0); // ms that one file kept a mount busy; the last other errno
        beside(|| {
            let say = |s: String| { let mut b = bad.lock().unwrap(); if b.len() < 4 { b.push(s); } };
            match fs::File::open(&f) {
                Ok(mut o) => {
                    let mut s = String::new();
                    opens.fetch_add(1, Relaxed);
                    match std::io::Read::read_to_string(&mut o, &mut s) {
                        Ok(_) if s == "tmpfs" => { inside.fetch_add(1, Relaxed); }
                        Ok(_) if s == "base" || s.is_empty() => {}
                        r => say(format!("read {r:?} {s:?}")),
                    }
                }
                Err(e) if e.raw_os_error() == Some(2) => {}
                Err(e) => say(format!("open {e}")),
            }
        }, || {
            if mnt2("none", &a, "tmpfs", 0) != 0 { why = errno_of(std::io::Error::last_os_error()); ends[2] += 1; return; }
            let _ = fs::write(&f, "tmpfs");
            // By the clock: the other thread may hold its file while the host runs something else.
            let t0 = std::time::Instant::now();
            while t0.elapsed().as_secs() < 5 {
                if unsafe { umount2(cs(&a).as_ptr(), flags) } == 0 { ends[0] += 1; longest = longest.max(t0.elapsed().as_millis()); return; }
                why = errno_of(std::io::Error::last_os_error());
                if why != 16 || flags != 0 { break; }
                ends[1] += 1;
            }
            ends[2] += 1;
            unsafe { umount2(cs(&a).as_ptr(), 2); }
        });
        let bad = bad.into_inner().unwrap();
        println!("{name}: {} opens, {} in the tmpfs, {ends:?} umounts done/busy/failed, longest {longest} ms, last errno {why}", opens.load(Relaxed), inside.load(Relaxed));
        t.check(name, bad.is_empty() && ends[0] > 0 && ends[2] == 0 && opens.load(Relaxed) > 0, &bad);
        um_all();
    }
    let _ = fs::remove_file(&f);
}

/// The number of a descriptor goes to another file while /proc/self/fd/N of it is opened: the file that is opened, the mount
/// whose flags count and the kind of file are those of one moment.
fn switched(t: &mut T) {
    let (a, b) = (d("a"), d("b"));
    let r = mnt(&["-t", "tmpfs", "none", &a]).0;
    let _ = fs::write(format!("{a}/f"), "x");
    let q = (unsafe { mknod(cs(&format!("{a}/fifo")).as_ptr(), 0o010644, 0) }, mnt(&["-o", "bind,ro", &a, &b]).0);
    // (O_PATH; the standard library drops it with musl.)
    let path = |p: String| match unsafe { openat(-100, cs(&p).as_ptr(), 0o12000000, 0) } { -1 => Err(errno_of(std::io::Error::last_os_error())), n => Ok(unsafe { fs::File::from_raw_fd(n) }) };
    let (f, p) = (path(format!("{b}/f")), path(format!("{b}/fifo")));
    let (Ok(f), Ok(p)) = (f, p) else { return t.check("mo_switch_mount", false, (r, q)) };
    t.check("mo_switch_mount", r == 0 && q == (0, 0), (r, q));
    let Ok(n) = f.try_clone() else { return t.check("mo_switch_clone", false, ()) };
    let num = n.as_raw_fd();
    let name = format!("/proc/self/fd/{num}");
    let turn = |x: &fs::File, y: &fs::File| for z in [x, y] { unsafe { dup2(z.as_raw_fd(), num); } };
    // A FIFO may be opened for writing on a read-only mount, a file not.
    let (mut bad, mut ro, mut other) = (0u64, 0u64, 0u64);
    beside(|| turn(&f, &p), || match fs::OpenOptions::new().read(true).write(true).custom_flags(0o4000).open(&name) {
        Ok(x) => if x.metadata().map_or(true, |m| m.is_file()) { bad += 1; } else { other += 1; },
        Err(e) => if errno_of(e) == 30 { ro += 1; } else { other += 1; },
    });
    t.check("mo_switch_read_only", bad == 0 && ro > 0, (bad, ro, other));
    // A descriptor that was opened just now, by whoever guesses its number.
    let id = f.metadata().map(|m| m.ino()).unwrap_or(0);
    let hits = std::sync::atomic::AtomicU64::new(0);
    let next = fs::File::open(format!("{b}/f")).map_or(0, |x| x.as_raw_fd());
    beside(|| for k in next..next + 3 {
        if let Ok(x) = fs::OpenOptions::new().write(true).open(format!("/proc/self/fd/{k}")) {
            if x.metadata().map_or(false, |m| m.ino() == id) { hits.fetch_add(1, std::sync::atomic::Ordering::Relaxed); }
        }
    }, || { let _ = fs::File::open(format!("{b}/f")); });
    let bad = hits.into_inner();
    t.check("mo_switch_new", bad == 0, bad);
    drop((f, p));
    // (The number still has one of the files, which keeps the mount busy.)
    let free = || if let Ok(z) = fs::File::open("/dev/null") { unsafe { dup2(z.as_raw_fd(), num); } };
    free();
    um(&b);
    // Two devices, one on a nodev mount.
    let dev = |n: &str, minor: u64| unsafe { mknod(cs(&format!("{a}/{n}")).as_ptr(), 0o020666, 1 << 8 | minor) };
    if (dev("null", 3), dev("zero", 5)) != (0, 0) { println!("mo_switch_nodev: SKIP ({})", std::io::Error::last_os_error()); }
    else {
        let q = mnt(&["-o", "bind,nodev", &a, &b]).0;
        if let (Ok(no), Ok(yes)) = (path(format!("{b}/null")), path(format!("{a}/zero"))) {
            let (mut bad, mut refused, mut other) = (0u64, 0u64, 0u64);
            // (Until now the number has /dev/null.)
            turn(&no, &yes);
            beside(|| turn(&no, &yes), || match fs::File::open(&name) {
                Ok(x) => if x.metadata().map_or(true, |m| m.rdev() == 1 << 8 | 3) { bad += 1; } else { other += 1; },
                Err(e) => if errno_of(e) == 13 { refused += 1; } else { other += 1; },
            });
            t.check("mo_switch_nodev", q == 0 && bad == 0 && refused > 0, (q, bad, refused, other));
        } else { t.check("mo_switch_nodev", false, q); }
        free();
        um(&b);
    }
    drop(n);
    um(&a);
}

/// A descriptor keeps the flags of its mount when that is unmounted lazily.
fn detached(t: &mut T) {
    let (a, b) = (d("a"), d("b"));
    let r = mnt(&["-t", "tmpfs", "none", &a]).0;
    let _ = fs::create_dir(format!("{a}/dir"));
    let _ = fs::write(format!("{a}/dir/f"), "x");
    for (to, l) in [("dir", "ld"), ("dir/f", "lf")] { let _ = std::os::unix::fs::symlink(to, format!("{a}/{l}")); }
    t.check("mo_detached_mount", r == 0 && fs::read(format!("{a}/ld/f")).is_ok(), r);
    let all = |t: &mut T, pre: &str| for (name, src) in [("bind", &a), ("self", &b)] {
        if name == "self" { let _ = fs::create_dir(format!("{b}/dir")); let _ = fs::write(format!("{b}/dir/f"), "x");
            for (to, l) in [("dir", "ld"), ("dir/f", "lf")] { let _ = std::os::unix::fs::symlink(to, format!("{b}/{l}")); } }
        let q = (mnt(&["-o", "bind", src, &b]).0, remount_bind(&b, 256));
        let Ok(dir) = fs::File::open(&b) else { return t.check(&format!("{pre}_{name}"), false, q) };
        let at = || ["lf", "ld/f", "dir/f"].map(|n| ofile(&dir, n, 0).err());
        let before = at();
        let u = unsafe { umount2(cs(&b).as_ptr(), 2) };
        let after = at();
        t.check(&format!("{pre}_{name}"), q == (0, 0) && u == 0 && before == [Some(40), Some(40), None] && after == before, (q, u, before, after));
        drop(dir);
        if name == "self" { let _ = fs::remove_dir_all(&b).and_then(|_| fs::create_dir(&b)); }
    };
    all(t, "mo_detached");
    let pid = unsafe { fork() };
    if pid == 0 {
        if unsafe { unshare(0x20000) } != 0 { println!("mo_detached_ns: SKIP ({})", std::io::Error::last_os_error()); exit(0); }
        let mut t = T { fails: 0 };
        all(&mut t, "mo_detached_ns");
        exit((t.fails != 0) as i32);
    }
    let mut st = -1;
    if pid > 0 { unsafe { waitpid(pid, &mut st, 0); } }
    t.check("mo_detached_ns", st == 0, (pid, st));
    um(&a);
}

/// Names below an open directory of a file system that nothing shows any more (MNT_DETACH of its only mount), and its device number,
/// which the next mount does not get meanwhile.
fn detached_whole(t: &mut T) {
    use std::os::unix::fs::MetadataExt;
    let a = d("a");
    let s = format!("{a}/s");
    let make = |x: &str| mnt(&["-t", "tmpfs", "none", &a]).0 == 0 && fs::create_dir(&s).is_ok() && fs::write(format!("{s}/f"), x).is_ok();
    let ready = make("old");
    let Ok(dir) = fs::File::open(&s) else { return t.check("mo_detached_whole", false, ready) };
    let read = |n: &str| ofile(&dir, n, 0).ok().and_then(|f| std::io::read_to_string(f).ok()).unwrap_or_default();
    let dev = || dir.metadata().map_or(0, |m| m.dev());
    let before = (read("f"), dev());
    let u = unsafe { umount2(cs(&a).as_ptr(), 2) };
    let after = (read("f"), dev());
    let new = make("new");
    let other = fs::metadata(&s).map_or(0, |m| m.dev());
    let last = (read("f"), dev());
    let free = um(&a);
    t.check("mo_detached_whole", ready && u == 0 && new && free && before.0 == "old" && after == before && last == before && other != before.1, (u, new, free, before, after, last, other));
}

/// Nothing is left of mounts that were unmounted lazily or went with their namespace, in use or not: neither a device number nor
/// (LeandrOS only) a way into them.
fn detached_ends(t: &mut T) {
    use std::collections::BTreeSet;
    const N: usize = 100;
    let (a, l, u, w) = (d("a"), d("dl"), d("du"), d("dw"));
    for x in [&l, &u, &w] { let _ = fs::create_dir_all(x); }
    let _ = fs::write(format!("{l}/f"), "x");
    let opts = cs(&format!("lowerdir={l},upperdir={u},workdir={w}"));
    let on = |kind: &str| unsafe { mount(cs("none").as_ptr(), cs(&a).as_ptr(), cs(kind).as_ptr(), 0, if kind == "tmpfs" { std::ptr::null() } else { opts.as_ptr().cast() }) } == 0;
    let off = || unsafe { umount2(cs(&a).as_ptr(), 2) } == 0;
    let doors = || fs::read_to_string("/proc/mntselftest").ok().and_then(|s| s.lines().find_map(|l| l.strip_prefix("doors=")?.parse::<usize>().ok()));
    let home = fs::File::open("/proc/self/ns/mnt");
    for kind in ["overlay", "tmpfs"] {
        if !on(kind) { println!("mo_ends_{kind}: SKIP ({})", std::io::Error::last_os_error()); continue; }
        off();
        for way in ["idle", "used", "ns"] {
            let before = doors();
            let (mut devs, mut bad) = (BTreeSet::new(), 0);
            for _ in 0..N {
                if way == "ns" {
                    // The directory stays open while its namespace ends: the child goes back to this one.
                    let Ok(home) = &home else { bad += 1; continue };
                    let r = in_child(|| {
                        if unsafe { unshare(0x20000) } != 0 || unsafe { mount(std::ptr::null(), c"/".as_ptr(), std::ptr::null(), 0x44000, std::ptr::null()) } != 0 || !on(kind) { return 1; }
                        let Ok(f) = fs::File::open(&a) else { return 2 };
                        if unsafe { setns(home.as_raw_fd(), 0x20000) } != 0 { return 3; }
                        // (A namespace that ended is cleared away by the next call that looks at mounts.)
                        let same = unsafe { umount2(c"/nowhere".as_ptr(), 0) } != 0 && f.metadata().is_ok();
                        if same { 0 } else { 4 }
                    });
                    bad += (r != 0) as i32;
                }
                if !on(kind) { bad += 1; continue; }
                devs.insert(fs::metadata(&a).map_or(0, |m| m.dev()));
                let f = (way == "used").then(|| fs::File::open(&a));
                bad += (!off() || f.as_ref().is_some_and(|f| f.is_err())) as i32;
            }
            // The end of a mount in use may be another thread's.
            let mut after = doors();
            for _ in 0..40 { if after <= before { break; } std::thread::sleep(std::time::Duration::from_millis(50)); after = doors(); }
            t.check(&format!("mo_ends_{kind}_{way}"), bad == 0 && devs.len() < N / 4 && after <= before, (bad, devs.len(), before, after));
        }
    }
    for x in [&l, &u, &w] { let _ = fs::remove_dir_all(x); }
}

/// The flags a mount had last count for its open files once it is gone, not those at the open; also while the last
/// descriptor on it is closed.
fn detached_flags(t: &mut T) {
    let (a, b) = (d("a"), d("b"));
    let r = mnt(&["-t", "tmpfs", "none", &a]).0;
    let _ = fs::write(format!("{a}/f"), "x");
    let all = |t: &mut T, pre: &str| {
        let q = mnt(&["-o", "bind", &a, &b]).0;
        let Ok(f) = fs::File::open(format!("{b}/f")) else { return t.check(&format!("{pre}_last"), false, q) };
        let p = format!("/proc/self/fd/{}", f.as_raw_fd());
        let wr = |p: &str| fs::OpenOptions::new().write(true).open(p).err().map(errno_of);
        let before = wr(&p);
        let u = (remount_bind(&b, 1), unsafe { umount2(cs(&b).as_ptr(), 2) });
        let after = (wr(&p), f.set_permissions(fs::Permissions::from_mode(0o600)).err().map(errno_of));
        t.check(&format!("{pre}_last"), q == 0 && u == (0, 0) && before.is_none() && after == (Some(30), Some(30)), (q, u, before, after));
        drop(f);
        let mut bad = 0;
        for _ in 0..100 {
            if mnt(&["-o", "bind", &a, &b]).0 != 0 { bad += 1; break; }
            let Ok(f) = fs::File::open(format!("{b}/f")) else { bad += 1; break };
            let p = format!("/proc/self/fd/{}", f.as_raw_fd());
            if (remount_bind(&b, 1), unsafe { umount2(cs(&b).as_ptr(), 2) }) != (0, 0) { bad += 1; }
            std::thread::scope(|s| {
                let h = s.spawn(|| (0..50).filter(|_| !matches!(wr(&p), Some(30 | 2))).count());
                drop(f);
                bad += h.join().unwrap_or(1);
            });
        }
        t.check(&format!("{pre}_last_close"), bad == 0, bad);
    };
    all(t, "mo_detached");
    let pid = unsafe { fork() };
    if pid == 0 {
        if unsafe { unshare(0x20000) } != 0 { println!("mo_detached_ns_flags: SKIP ({})", std::io::Error::last_os_error()); exit(0); }
        let mut t = T { fails: 0 };
        all(&mut t, "mo_detached_ns");
        exit((t.fails != 0) as i32);
    }
    let mut st = -1;
    if pid > 0 { unsafe { waitpid(pid, &mut st, 0); } }
    t.check("mo_detached_ns_flags", r == 0 && st == 0, (r, pid, st));
    um(&a);
}

/// Run `f` in a child: its exit code.
fn in_child(f: impl FnOnce() -> i32) -> i32 {
    let pid = unsafe { fork() };
    if pid == 0 { let c = f(); unsafe { _exit(c) } }
    let mut st = -1;
    if pid > 0 { unsafe { waitpid(pid, &mut st, 0); } }
    st >> 8
}
/// execveat of the file of `f`; the errno when it fails.
fn exec_fd(f: &fs::File, args: &[&str]) -> i32 {
    let a: Vec<CString> = args.iter().map(|s| cs(s)).collect();
    let mut argv: Vec<*const c_char> = a.iter().map(|s| s.as_ptr()).collect();
    argv.push(std::ptr::null());
    let envp = [std::ptr::null::<c_char>()];
    unsafe { syscall(SYS_EXECVEAT, f.as_raw_fd() as c_long, c"".as_ptr(), argv.as_ptr(), envp.as_ptr(), 0x1000 as c_long); }
    errno_of(std::io::Error::last_os_error())
}
/// 0, or the errno of the call that just returned `r`.
fn en(r: c_int) -> i32 { if r >= 0 { 0 } else { errno_of(std::io::Error::last_os_error()) } }

/// What a descriptor's mount and its opener allow counts for the calls by descriptor.
fn by_link_rights(t: &mut T) {
    let (a, b) = (d("a"), d("b"));
    let r = mnt(&["-t", "tmpfs", "none", &a]).0;
    let _ = fs::set_permissions(&a, fs::Permissions::from_mode(0o1777));
    let (f, own) = (format!("{a}/f"), format!("{a}/own"));
    let ok = fs::write(&f, "text").is_ok() && fs::set_permissions(&f, fs::Permissions::from_mode(0o666)).is_ok() && fs::create_dir(format!("{a}/dir")).is_ok();
    let bare = |fd: c_int, to: &str| en(unsafe { linkat(fd, c"".as_ptr(), -100, cs(&format!("{a}/{to}")).as_ptr(), 0x1000) });
    // linkat with AT_EMPTY_PATH: for the opener, or with a capability in the opener's user namespace.
    if let Ok(h) = fs::File::open(&f) {
        let e = bare(h.as_raw_fd(), "l1");
        t.check("mo_link_empty_own", r == 0 && ok && e == 0, (r, ok, e));
        let user = || unsafe { setgroups(0, std::ptr::null()) == 0 && setgid(1000) == 0 && setuid(1000) == 0 };
        let e = in_child(|| if user() { bare(h.as_raw_fd(), "l2") } else { 200 });
        let o = in_child(|| if user() { fs::File::create(&own).map_or(201, |o| bare(o.as_raw_fd(), "l3")) } else { 200 });
        if e == 200 { println!("mo_link_empty_other: SKIP (no other user)"); } else { t.check("mo_link_empty_other", (e, o) == (2, 0), (e, o)); }
        let e = in_child(|| if unsafe { unshare(0x10000000) } == 0 { bare(h.as_raw_fd(), "l4") } else { 200 });
        if e == 200 { println!("mo_link_empty_userns: SKIP (no user namespace)"); } else { t.check("mo_link_empty_userns", e == 2, e); }
    } else { t.check("mo_link_empty_own", false, ()); }
    // Through O_PATH the link leads to the file as well.
    let p = unsafe { openat(-100, cs(&f).as_ptr(), 0o10000000, 0) };
    let l = cs(&format!("/proc/self/fd/{p}"));
    let w = [en(unsafe { chmod(l.as_ptr(), 0o604) }), en(unsafe { truncate(l.as_ptr(), 2) }), en(unsafe { utimensat(-100, l.as_ptr(), [1i64, 0, 1, 0].as_ptr(), 0) })];
    let m = fs::metadata(&f).map(|m| (m.mode() & 0o7777, m.len(), m.mtime())).ok();
    t.check("mo_link_o_path", p >= 0 && w == [0; 3] && m == Some((0o604, 2, 1)), (p, w, m));
    // The calls that work on an open file do not take it. (Without the C library, which goes on by the link.)
    // fchmod, fchown, utimensat, fsetxattr, fgetxattr, flistxattr, fremovexattr, fsync, flock; fchownat with AT_EMPTY_PATH does.
    let nr: [c_long; 10] = if cfg!(target_arch = "x86_64") { [91, 93, 280, 190, 193, 196, 199, 74, 73, 260] } else { [52, 55, 88, 7, 10, 13, 16, 82, 32, 54] };
    let (x, none, id) = (cs("user.mo"), std::ptr::null::<c_char>(), -1 as c_long);
    let r = unsafe { [
        syscall(nr[0], p, 0o600 as c_long), syscall(nr[1], p, id, id), syscall(nr[2], p, none, none, 0 as c_long), syscall(nr[3], p, x.as_ptr(), x.as_ptr(), 1 as c_long, 0 as c_long),
        syscall(nr[4], p, x.as_ptr(), none, 0 as c_long), syscall(nr[5], p, none, 0 as c_long), syscall(nr[6], p, x.as_ptr()), syscall(nr[7], p), syscall(nr[8], p, 1 as c_long),
    ] };
    let last = errno_of(std::io::Error::last_os_error());
    let by = en(unsafe { syscall(nr[9], p, c"".as_ptr(), id, id, 0x1000 as c_long) } as c_int);
    let kept = fs::metadata(&f).map(|m| m.mode() & 0o7777).ok();
    t.check("mo_o_path_refused", r == [-1; 9] && last == 9 && by == 0 && kept == Some(0o604), (r, last, by, kept));
    unsafe { close(p); }
    // A read-only mount refuses, whatever the file system allows.
    let (n, v) = (cs("user.mo"), b"1");
    let plain = en(unsafe { setxattr(cs(&f).as_ptr(), n.as_ptr(), v.as_ptr().cast(), 1, 0) });
    let q = mnt(&["-o", "bind,ro", &a, &b]).0;
    if let (Ok(h), Ok(dir)) = (fs::File::open(format!("{b}/f")), fs::File::open(format!("{b}/dir"))) {
        let fd = h.as_raw_fd();
        let l = cs(&format!("/proc/self/fd/{fd}"));
        let dl = cs(&format!("/proc/self/fd/{}", dir.as_raw_fd()));
        let w = unsafe { [en(chmod(l.as_ptr(), 0o600)), en(truncate(l.as_ptr(), 1)), en(utimensat(-100, l.as_ptr(), std::ptr::null(), 0)), en(openat(-100, dl.as_ptr(), 0o20000000 | fs_o_directory() | 2, 0o600))] };
        t.check("mo_link_ro", q == 0 && w == [30; 4], (q, w));
        let w = unsafe { [en(setxattr(l.as_ptr(), n.as_ptr(), v.as_ptr().cast(), 1, 0)), en(removexattr(l.as_ptr(), n.as_ptr())), en(fsetxattr(fd, n.as_ptr(), v.as_ptr().cast(), 1, 0)), en(fremovexattr(fd, n.as_ptr()))] };
        t.check("mo_link_ro_xattr", w == [30; 4], (plain, w));
    } else { t.check("mo_link_ro", false, q); }
    um(&b);
    // Programs of a mount without them.
    let prog = format!("{a}/prog");
    put_prog(&prog);
    let q = mnt(&["-o", "bind,noexec", &a, &b]).0;
    if let (Ok(x), Ok(y)) = (fs::File::open(&prog), fs::File::open(format!("{b}/prog"))) {
        let by_name = |f: &fs::File| in_child(|| {
            let (l, arg) = (cs(&format!("/proc/self/fd/{}", f.as_raw_fd())), cs("child"));
            let (argv, envp) = ([l.as_ptr(), arg.as_ptr(), std::ptr::null()], [std::ptr::null()]);
            unsafe { execve(l.as_ptr(), argv.as_ptr(), envp.as_ptr()); }
            errno_of(std::io::Error::last_os_error())
        });
        let good = run(&prog);
        let w = [by_name(&x), in_child(|| exec_fd(&x, &["prog", "child"])), by_name(&y), in_child(|| exec_fd(&y, &["prog", "child"]))];
        t.check("mo_link_noexec", q == 0 && w == [good, good, 13, 13], (q, good, w));
    } else { t.check("mo_link_noexec", false, q); }
    um(&b);
    um(&a);
}

/// Links of /tmp itself, which is no instance of its own like a mounted tmpfs, while there is a bind mount.
fn links_in_tmp(t: &mut T) {
    let (a, b, c) = (d("a"), d("b"), d("c"));
    let q = mnt(&["-o", "bind", &a, &b]).0;
    let ln = |to: &str, name: &str| std::os::unix::fs::symlink(to, format!("{a}/{name}")).is_ok();
    let ok = q == 0 && fs::write(format!("{c}/file"), "old").is_ok() && ln(&format!("{c}/file"), "mine") && ln(&format!("{c}/file"), "theirs")
        && fs::set_permissions(&a, fs::Permissions::from_mode(0o1777)).is_ok();
    let no = |r: std::io::Result<()>| r.err().map(errno_of);
    let put = |dir: &str, name: &str, s: &str| no(fs::write(format!("{dir}/{name}"), s));
    let w = [put(&a, "mine", "1"), put(&b, "mine", "2")];
    t.check("mo_tmp_link_own", ok && w == [None, None] && fs::read_to_string(format!("{c}/file")).is_ok_and(|s| s == "2"), (ok, w));
    if std::os::unix::fs::lchown(format!("{a}/theirs"), Some(1000), Some(1000)).is_err() { println!("mo_tmp_link_sticky: SKIP (no other user)"); }
    else {
        let w = [put(&a, "theirs", "3"), put(&b, "theirs", "4"), no(fs::read(format!("{a}/theirs")).map(|_| ())), no(fs::read(format!("{b}/theirs")).map(|_| ()))];
        let kept = fs::read_to_string(format!("{c}/file")).is_ok_and(|s| s == "2");
        t.check("mo_tmp_link_sticky", w == [Some(13); 4] && kept, (w, kept));
    }
    um(&b);
    for p in [format!("{a}/mine"), format!("{a}/theirs"), format!("{c}/file")] { let _ = fs::remove_file(p); }
    let _ = fs::set_permissions(&a, fs::Permissions::from_mode(0o755));
}

/// Links in a tmpfs that is bound elsewhere: `..` at the root of the bind mount is the directory it is mounted in, and a link can
/// lead onto another mount in the same tmpfs.
fn links_in_tmpfs(t: &mut T) {
    let (a, b) = (d("a"), d("b"));
    let r = mnt(&["-t", "tmpfs", "none", &a]).0;
    let up = std::path::Path::new(&b).with_file_name("mo-up");
    let ln = |to: &str, name: &str| std::os::unix::fs::symlink(to, format!("{a}/{name}")).is_ok();
    let ok = r == 0 && ["src", "src/in", "n", "m"].iter().all(|p| fs::create_dir(format!("{a}/{p}")).is_ok()) && fs::write(format!("{a}/mo-up"), "source").is_ok()
        && fs::write(&up, "here").is_ok() && fs::write(format!("{a}/src/f"), "in").is_ok() && fs::write(format!("{a}/n/f"), "over").is_ok()
        && ln("../mo-up", "src/up") && ln("in/../../mo-up", "src/far") && ln("in/../f", "src/near") && ln("m", "over") && ln("src/../m/f", "file") && ln("../mo-none", "src/none");
    let read = |p: String| fs::read_to_string(p).unwrap_or_else(|e| format!("{:?}", e.raw_os_error()));
    for (opt, name) in [("bind", "mo_tmpfs_link_up"), ("bind,noexec", "mo_tmpfs_link_up_flags"), ("bind,ro", "mo_tmpfs_link_up_ro")] {
        let q = mnt(&["-o", opt, &format!("{a}/src"), &b]).0;
        let got = [read(format!("{b}/up")), read(format!("{b}/far")), read(format!("{b}/near")), read(format!("{a}/src/up"))];
        let new = fs::write(format!("{b}/none"), "1").is_ok() && fs::remove_file(up.with_file_name("mo-none")).is_ok() && fs::metadata(format!("{a}/mo-none")).is_err();
        t.check(name, ok && q == 0 && got == ["here", "here", "in", "source"] && new, (ok, q, got, new));
        um(&b);
    }
    let q = mnt(&["-o", "bind", &format!("{a}/n"), &format!("{a}/m")]).0;
    let got = [read(format!("{a}/over/f")), read(format!("{a}/file"))];
    t.check("mo_tmpfs_link_over", q == 0 && got == ["over", "over"], (q, got));
    um(&format!("{a}/m"));
    let _ = fs::remove_file(&up);
    um(&a);
}

/// Links in a mount namespace of its own: those in /dev and in a mount below it lead somewhere, and a link is followed only by who may
/// search the directory it is in.
fn links_in_ns(t: &mut T) {
    let c = d("c");
    let (link, dir) = ("/dev/mo-link", "/dev/mo-dir");
    let to = format!("{c}/to");
    let shut = d("shut");
    let ok = fs::create_dir_all(&to).is_ok() && fs::write(format!("{to}/f"), "to").is_ok() && fs::create_dir(&shut).is_ok()
        && std::os::unix::fs::symlink(&to, format!("{shut}/l")).is_ok() && fs::set_permissions(&shut, fs::Permissions::from_mode(0o700)).is_ok()
        && std::os::unix::fs::symlink(&to, link).is_ok() && fs::create_dir(dir).is_ok();
    let is_to = |p: String| fs::read_to_string(p).is_ok_and(|s| s == "to");
    let in_ns = |f: &dyn Fn() -> i32| in_child(|| if en(unsafe { unshare(0x20000) }) != 0 { 100 } else { f() });
    let r = in_ns(&|| !is_to(format!("{link}/f")) as i32);
    t.check("mo_ns_dev_link", ok && r == 0, (ok, r));
    let r = in_ns(&|| {
        let Ok(f) = fs::File::open(format!("{to}/f")) else { return 2 };
        !is_to(format!("/dev/fd/{}", f.as_raw_fd())) as i32
    });
    t.check("mo_ns_dev_fd", ok && r == 0, r);
    let r = in_ns(&|| {
        if en(unsafe { mount(cs("none").as_ptr(), cs(dir).as_ptr(), cs("tmpfs").as_ptr(), 0, std::ptr::null()) }) != 0 { return 2; }
        if std::os::unix::fs::symlink(&to, format!("{dir}/l")).is_err() { return 3; }
        let r = !is_to(format!("{dir}/l/f")) as i32;
        um(dir);
        r
    });
    t.check("mo_ns_dev_mount_link", ok && r == 0, r);
    let r = in_ns(&|| {
        if !is_to(format!("{shut}/l/f")) { return 2; }
        let gone = unsafe { setgroups(0, std::ptr::null()) == 0 && setgid(1000) == 0 && setuid(1000) == 0 };
        if !gone { return 3; }
        fs::read(format!("{shut}/l/f")).err().map_or(0, errno_of)
    });
    t.check("mo_ns_link_dir_rights", ok && r == 13, r);
    // `.` and `..` are looked for in a directory like every other name: in a path, in a link, from the working directory and from a
    // descriptor, as the last name and with O_PATH.
    let ok = fs::create_dir(format!("{shut}/in")).is_ok() && std::os::unix::fs::symlink(format!("{shut}/../c/to/f"), format!("{c}/up")).is_ok()
        && std::os::unix::fs::symlink(format!("{to}/../to/f"), format!("{c}/fine")).is_ok();
    let dots = || {
        let Ok(dir) = fs::File::open(&shut) else { return 2 };
        if std::env::set_current_dir(&shut).is_err() { return 3; }
        let gone = unsafe { setgroups(0, std::ptr::null()) == 0 && setgid(1000) == 0 && setuid(1000) == 0 };
        if !gone { return 4; }
        let shut_now = [format!("{shut}/../c/to/f"), format!("{c}/up"), format!("{shut}/.."), format!("{shut}/."), "../c/to/f".into(), "..".into(), ".".into()];
        for (i, p) in shut_now.iter().enumerate() {
            for (j, flags) in [0, 0o10000000, 0o10000000 | NOFOLLOW].into_iter().enumerate() {
                if j == 2 && i == 1 { continue; } // the link itself
                let fd = unsafe { openat(-100, cs(p).as_ptr(), flags, 0) };
                if fd >= 0 || errno_of(std::io::Error::last_os_error()) != 13 { return 10 + (i * 3 + j) as i32; }
            }
        }
        for (i, p) in ["..", "../c/to/f"].iter().enumerate() { if ofile(&dir, p, 0).err() != Some(13) { return 40 + i as i32; } }
        // Where the caller may search it is as before.
        if !is_to(format!("{c}/fine")) || !is_to(format!("{c}/to/../to/f")) { return 50; }
        if std::env::set_current_dir(&to).is_err() || !is_to("../to/f".into()) || !is_to("./f".into()) { return 51; }
        0
    };
    let r = in_ns(&dots);
    t.check("mo_ns_dots_rights", ok && r == 0, r);
    let r = in_child(dots);
    t.check("mo_dots_rights", ok && r == 0, r);
    for f in ["up", "fine"] { let _ = fs::remove_file(format!("{c}/{f}")); }
    let _ = fs::remove_file(link);
    let _ = fs::remove_dir(dir);
    let _ = fs::remove_dir_all(&to);
    let _ = fs::remove_dir_all(&shut);
}

/// What `f` answers in a mount namespace of its own, a copy of this one; None: there is none.
fn copied_ns(f: impl FnOnce() -> bool) -> Option<bool> {
    // (Private: `/` is shared, and a mount made in the copy would stay in the namespace it was made from.)
    let own = || unsafe { unshare(0x20000) == 0 && mount(cs("none").as_ptr(), cs("/").as_ptr(), cs("none").as_ptr(), 0x4000 | 0x40000, std::ptr::null()) == 0 };
    match in_child(|| if !own() { 2 } else { !f() as i32 }) { 0 => Some(true), 1 => Some(false), _ => None }
}

/// What `f` answers in a mount namespace whose root is an empty tmpfs: nothing that was open has a name there. Err: the step that failed.
fn nameless(f: impl FnOnce() -> bool) -> Result<bool, i32> {
    const PIVOT_ROOT: c_long = if cfg!(target_arch = "x86_64") { 155 } else { 41 };
    let c = d("c");
    let r = in_child(|| unsafe {
        if unshare(0x20000) != 0 { return 2; }
        if mount(cs("none").as_ptr(), cs("/").as_ptr(), cs("none").as_ptr(), 0x4000 | 0x40000, std::ptr::null()) != 0 { return 3; }
        if mount(cs("none").as_ptr(), cs(&c).as_ptr(), cs("tmpfs").as_ptr(), 0, std::ptr::null()) != 0 || fs::create_dir(format!("{c}/old")).is_err() { return 4; }
        if syscall(PIVOT_ROOT, cs(&c).as_ptr(), cs(&format!("{c}/old")).as_ptr()) != 0 { return 5; }
        if std::env::set_current_dir("/").is_err() || umount2(cs("/old").as_ptr(), 2) != 0 || fs::metadata(BASE).is_ok() { return 6; }
        !f() as i32
    });
    match r { 0 => Ok(true), 1 => Ok(false), e => Err(e) }
}

/// The flags of the mount on top count, those of the one below it do not: by name, by a descriptor, both again in a copy of the
/// mount namespace, and by a descriptor where the directory has no name. The same for a file system on a plain directory.
fn over_bind_flags(t: &mut T) {
    let (a, b, l, u, w) = (d("a"), d("b"), d("l"), d("u"), d("w"));
    const ALL: c_ulong = 1 | 4 | 256;
    for (what, below, above) in [("top", Some(0), ALL), ("covered", Some(ALL), 0), ("own_overlay", None, ALL), ("own_tmpfs", None, ALL)] {
        let n = |x: &str| format!("mo_over_flags_{what}{x}");
        let bind = below.map_or((0, 0), |fl| (mnt(&["-o", "bind", &a, &b]).0, remount_bind(&b, fl)));
        let top = if what == "own_tmpfs" { mnt(&["-t", "tmpfs", "none", &b]).0 } else {
            mnt(&["-t", "overlay", "-o", &format!("lowerdir={l},upperdir={u},workdir={w}"), "overlay", &b]).0
        };
        let r = (bind.0, bind.1, top);
        t.check(&n("_mount"), r == (0, 0, 0), r);
        let dev = unsafe { mknod(cs(&format!("{b}/mo-dev")).as_ptr(), 0o020666, 0x103) } == 0;
        let _ = (fs::write(format!("{b}/mo-file"), ""), std::os::unix::fs::symlink("mo-file", format!("{b}/mo-link")));
        if let Ok(dir) = fs::File::open(&b) {
            let q = remount_bind(&b, above);
            let e = |r: Result<fs::File, i32>| r.err().unwrap_or(0);
            // A file for writing, a link, a device.
            let see = |by_name: bool| [("mo-file", 1), ("mo-link", 0), ("mo-dev", 0)].map(|(f, fl)| if f == "mo-dev" && !dev { -1 } else {
                e(if by_name { ofile(&dir, &format!("{b}/{f}"), fl) } else { ofile(&dir, f, fl) })
            });
            let want = match (above != 0, dev) { (true, true) => [30, 40, 13], (true, false) => [30, 40, -1], (false, true) => [0; 3], (false, false) => [0, 0, -1] };
            let look = |by_name: bool, x: &str| { let r = see(by_name); if r != want { println!("{}: got {r:?}, not {want:?}", n(x)); } r == want };
            t.check(&n("_name"), q == 0 && look(true, "_name"), q);
            t.check(&n("_fd"), look(false, "_fd"), ());
            for (x, by_name) in [("_ns_name", true), ("_ns_fd", false)] {
                match copied_ns(|| look(by_name, x)) { None => println!("{}: SKIP (no mount namespace)", n(x)), r => t.check(&n(x), r == Some(true), r) }
            }
            let r = nameless(|| look(false, "_nameless"));
            if r == Err(2) { println!("{}: SKIP (no mount namespace)", n("_nameless")); } else { t.check(&n("_nameless"), r == Ok(true), r); }
            let _ = remount_bind(&b, 0);
        } else { t.check(&n("_open"), false, ()); }
        for f in ["mo-dev", "mo-file", "mo-link"] { let _ = fs::remove_file(format!("{b}/{f}")); }
        for _ in 0..1 + below.is_some() as u32 { um(&b); }
    }
}

/// A remount of a bind mount changes the flags of that one, not those of the file system's own mount.
fn bind_remounted(t: &mut T) {
    let (a, b, l, u, w) = (d("a"), d("b"), d("l"), d("u"), d("w"));
    // Does a set-user-ID program at `p` run as root for another user? (0 yes, 1 no)
    let suid = |p: &str| Command::new("/proc/self/exe").args(["as-user", p]).status().ok().and_then(|s| s.code());
    for kind in ["overlay", "tmpfs"] {
        let r = if kind == "tmpfs" { mnt(&["-t", "tmpfs", "none", &a]) }
                else { mnt(&["-t", "overlay", "-o", &format!("lowerdir={l},upperdir={u},workdir={w}"), "overlay", &a]) };
        if r.0 != 0 { println!("mo_bind_remounted_{kind}: SKIP ({})", r.1.trim()); continue; }
        let s = format!("{a}/s");
        put_prog(&s);
        let _ = fs::set_permissions(&s, fs::Permissions::from_mode(0o4755));
        let (flags, id) = (info(&a), suid(&s));
        for (how, fl) in [("bind", MS_REMOUNT_BIND), ("plain", 32)] {
            let m = mnt(&["-o", "bind", &a, &b]);
            // nosuid, nodev, noexec
            let r = unsafe { mount(cs("none").as_ptr(), cs(&b).as_ptr(), cs("none").as_ptr(), fl | 2 | 4 | 8, std::ptr::null()) };
            let n = |x: &str| format!("mo_bind_remounted_{kind}_{how}{x}");
            let e = (run_in(&b), dev_in(&b));
            t.check(&n(""), m.0 == 0 && r == 0 && e == (-13, 13) && has(&b, &["noexec", "nodev"], &[]), (&m, r, e, info(&b)));
            let e = (run_in(&a), dev_in(&a), suid(&s));
            t.check(&n("_source"), e == (42, 0, id) && info(&a) == flags, (e, id, info(&a), &flags));
            // A copy of the mounts asks the file system, too.
            match copied_ns(|| run_in(&a) == 42) { None => println!("{}: SKIP (no mount namespace)", n("_copied")), r => t.check(&n("_copied"), r == Some(true), r) }
            um(&b);
        }
        let _ = fs::remove_file(&s);
        um(&a);
    }
}

/// A file system mounted on a bind mount: a remount and an umount of the name mean the one on top.
fn over_bind(t: &mut T) {
    let (a, b, l, u, w) = (d("a"), d("b"), d("l"), d("u"), d("w"));
    if mnt(&["-o", "bind", &a, &b]).0 != 0 { t.check("mo_over_bind", false, "bind"); return; }
    let r = mnt(&["-t", "overlay", "-o", &format!("lowerdir={l},upperdir={u},workdir={w}"), "overlay", &b]);
    if r.0 != 0 { println!("mo_over_bind: SKIP ({})", r.1.trim()); um(&b); return; }
    let put = |dir: &str| fs::write(format!("{dir}/mo-over"), "").err().map_or(0, errno_of);
    let (dir, file) = (fs::File::open(&b).unwrap(), { let _ = put(&b); fs::File::open(format!("{b}/mo-over")).unwrap() });
    // The names below its descriptors: a new file, and one opened again for writing.
    let by = || (ofile(&dir, "mo-by", 0o101).err().unwrap_or(0), ofile(&dir, &format!("/proc/self/fd/{}", file.as_raw_fd()), 1).err().unwrap_or(0));
    let q = remount_bind(&b, 1);
    let r = by();
    t.check("mo_over_bind_remount_fd", q == 0 && r == (30, 30), (q, r));
    t.check("mo_over_bind_remount", q == 0 && put(&b) == 30, (q, put(&b)));
    let q = remount_bind(&b, 0);
    let r = by();
    t.check("mo_over_bind_remount_back_fd", r == (0, 0), r);
    drop((dir, file));
    let _ = fs::remove_file(format!("{b}/mo-by"));
    t.check("mo_over_bind_remount_back", q == 0 && put(&b) == 0, (q, put(&b)));
    // A file open for writing keeps it writable; the other flags count for what is on top too.
    let f = fs::File::create(format!("{b}/mo-over"));
    let r = (remount_bind(&b, 1), errno_of(std::io::Error::last_os_error()), put(&b));
    t.check("mo_over_bind_busy", f.is_ok() && r == (-1, 16, 0), r);
    drop(f);
    let _ = std::os::unix::fs::symlink("mo-over", format!("{b}/mo-link"));
    let made = unsafe { mknod(cs(&format!("{b}/mo-dev")).as_ptr(), 0o020666, 0x103) };
    let open = |n: &str| fs::File::open(format!("{b}/{n}")).err().map_or(0, errno_of);
    let r = (made, open("mo-link"), open("mo-dev"), remount_bind(&b, 256 | 4), open("mo-link"), open("mo-dev"), remount_bind(&b, 0), open("mo-link"), open("mo-dev"));
    t.check("mo_over_bind_flags", r == (0, 0, 0, 0, 40, 13, 0, 0, 0), r);
    for f in ["mo-link", "mo-dev"] { let _ = fs::remove_file(format!("{b}/{f}")); }
    let e = um_err(&b);
    let _ = fs::write(format!("{a}/mo-below"), "");
    t.check("mo_over_bind_umount", e == 0 && fs::metadata(format!("{b}/mo-below")).is_ok() && put(&b) == 0, (e, put(&b)));
    t.check("mo_over_bind_umount_both", um_err(&b) == 0 && fs::metadata(format!("{b}/mo-below")).is_err(), info(&b));
    for f in ["mo-over", "mo-below"] { let _ = fs::remove_file(format!("{a}/{f}")); }
    // And the flags of what is covered do not count.
    let r = (mnt(&["-o", "bind", &a, &b]).0, remount_bind(&b, 1), mnt(&["-t", "overlay", "-o", &format!("lowerdir={l},upperdir={u},workdir={w}"), "overlay", &b]).0, put(&b));
    um(&b);
    t.check("mo_over_bind_covered_ro", r == (0, 0, 0, 0) && put(&b) == 30, (r, put(&b)));
    um(&b);
    let _ = fs::remove_file(format!("{u}/mo-over"));
}

/// An overlay on a bind mount is busy while a file of it is mapped, one of the upper or the lower layer. A mapping of a file of the
/// bind mount is no use of the overlay.
fn over_bind_mapped(t: &mut T) {
    let (a, b, l, u, w) = (d("a"), d("b"), d("l"), d("u"), d("w"));
    for f in [format!("{a}/mo-bound"), format!("{l}/mo-lower"), format!("{u}/mo-upper")] { let _ = fs::write(f, [1u8; 4096]); }
    let map = |n: &str| fs::File::open(format!("{b}/{n}")).map_or(-1isize as *mut c_void, |f| unsafe { mmap(std::ptr::null_mut(), 4096, 1, 1, f.as_raw_fd(), 0) });
    let r = mnt(&["-o", "bind", &a, &b]).0;
    let bound = map("mo-bound");
    let o = || mnt(&["-t", "overlay", "-o", &format!("lowerdir={l},upperdir={u},workdir={w}"), "overlay", &b]);
    let q = o();
    if r != 0 || q.0 != 0 { println!("mo_over_bind_mapped: SKIP ({r} {})", q.1.trim()); um_all(); return; }
    let e = um_err(&b);
    t.check("mo_over_bind_mapped_below", bound as isize != -1 && e == 0, (bound, e));
    if e != 0 { um_all(); return; }
    for n in ["mo-lower", "mo-upper"] {
        let q = o().0;
        let p = map(n);
        let e = um_err(&b);
        if p as isize != -1 { unsafe { munmap(p, 4096) }; }
        let last = if e == 0 { 0 } else { um_err(&b) };
        t.check(&format!("mo_over_bind_mapped_{}", &n[3..]), q == 0 && p as isize != -1 && (e, last) == (16, 0), (q, p, e, last));
        if e != 16 || last != 0 { break; }
    }
    let e = um_err(&b);
    if bound as isize != -1 { unsafe { munmap(bound, 4096) }; }
    t.check("mo_over_bind_mapped_bound", e == 16 && um_err(&b) == 0, e);
    um_all();
    for f in [format!("{a}/mo-bound"), format!("{l}/mo-lower"), format!("{u}/mo-upper")] { let _ = fs::remove_file(f); }
}

/// A directory that was open before something was mounted over it, or over one above it: names below the descriptor are still
/// looked up in the directory itself, and the mount shows by its name, or by `..` from a directory below.
fn covered_dirs(t: &mut T) {
    use std::io::Read;
    let read = |f: &fs::File, n: &str| ofile(f, n, 0).map(|mut f| { let mut s = String::new(); let _ = f.read_to_string(&mut s); s }).unwrap_or_else(|e| format!("errno {e}"));
    for (base, what) in [(d("a"), "tmp"), ("/home/mo-covered".to_string(), "home")] {
        let (dir, sub) = (format!("{base}/cd"), format!("{base}/cd/sub"));
        let ok = fs::create_dir_all(&sub).is_ok() && fs::write(format!("{dir}/f"), "below").is_ok() && fs::write(format!("{sub}/g"), "sub").is_ok();
        let (Ok(fd), Ok(fs_)) = (fs::File::open(&dir), fs::File::open(&sub)) else { t.check(&format!("mo_covered_{what}"), false, "open"); continue };
        for kind in ["tmpfs", "overlay"] {
            let r = if kind == "tmpfs" { mnt(&["-t", "tmpfs", "none", &dir]) } else {
                mnt(&["-t", "overlay", "-o", &format!("lowerdir={},upperdir={},workdir={}", d("l"), d("u"), d("w")), "overlay", &dir])
            };
            if r.0 != 0 { println!("mo_covered_{what}_{kind}: SKIP ({})", r.1.trim()); continue; }
            let _ = fs::write(format!("{dir}/f"), "above");
            let got = (read(&fd, "f"), read(&fd, "sub/g"), read(&fs_, "g"), fs::read_to_string(format!("{dir}/f")).unwrap_or_default());
            let (name, right) = (format!("mo_covered_{what}_{kind}"), ok && got == ("below".into(), "sub".into(), "sub".into(), "above".into()));
            t.check(&name, right, &got);
            // Up into a directory with a mount on it is up into that mount, and further up out of it again.
            let up = (read(&fs_, "../f"), read(&fs_, "../../cd/f"));
            t.check(&format!("{name}_dotdot"), up == ("above".into(), "above".into()), &up);
            let _ = fs::remove_file(format!("{dir}/f"));
            um(&dir);
            t.check(&format!("mo_covered_{what}_{kind}_again"), read(&fd, "f") == "below", read(&fd, "f"));
            if kind == "tmpfs" {
                // The same with a descriptor and a mount of another mount namespace.
                let r = copied_ns(|| {
                    let Ok(f) = fs::File::open(&sub) else { return false };
                    let ok = mnt(&["-t", "tmpfs", "none", &dir]).0 == 0 && fs::write(format!("{dir}/f"), "above").is_ok();
                    let r = (read(&f, "g"), read(&f, "../f"));
                    if r.1 != "above" { println!("mo_covered_{what}_dotdot_ns: got {r:?}"); }
                    ok && r == ("sub".into(), "above".into())
                });
                match r { None => println!("mo_covered_{what}_dotdot_ns: SKIP (no mount namespace)"), r => t.check(&format!("mo_covered_{what}_dotdot_ns"), r == Some(true), r) }
            }
        }
        drop((fd, fs_));
        let _ = fs::remove_dir_all(&dir);
        if what == "home" { let _ = fs::remove_dir(&base); }
    }
}

/// The major:minor in mountinfo of the newest mount at `dir`, and what stat gives for it.
fn dev_of_mount(dir: &str) -> (Option<String>, String) {
    let shown = fs::read_to_string("/proc/self/mountinfo").unwrap_or_default().lines().rev()
        .find(|l| l.split(' ').nth(4) == Some(dir)).and_then(|l| l.split(' ').nth(2)).map(String::from);
    let dev = fs::metadata(dir).map_or(0, |m| m.dev());
    (shown, format!("{}:{}", (dev >> 8) & 0xfff, (dev & 0xff) | ((dev >> 12) & !0xff)))
}

/// mountinfo has the device number that stat gives for the files of a mount: for bind mounts too, and in every mount namespace.
fn device_numbers(t: &mut T) {
    let (home, b) = ("/home/mo-devnum", d("b"));
    let _ = fs::create_dir_all(home);
    let all = || {
        let mut bad = Vec::new();
        let mut look = |what: &str, dir: &str| { let (shown, real) = dev_of_mount(dir); if shown.as_deref() != Some(&real) { bad.push(format!("{what}: {shown:?}, stat {real}")); } };
        look("/", "/");
        look("/tmp", "/tmp");
        for src in [home, "/usr", &d("a"), "/proc", "/dev"] {
            let m = mnt2(src, &b, "", 4096);
            if m != 0 { println!("  bind of {src}: errno {m}"); }
            look(src, &b);
            unsafe { umount2(cs(&b).as_ptr(), 2); }
        }
        if !bad.is_empty() { println!("  {bad:?}"); }
        bad.len() as i32
    };
    let first = all();
    t.check("mo_mountinfo_device", first == 0, first);
    let ns = in_child(|| if unsafe { unshare(0x20000) } != 0 { 100 } else { all() });
    t.check("mo_mountinfo_device_ns", ns == 0, ns);
    let _ = fs::remove_dir(home);
}

/// A bind mount names the directory it was made of: what is mounted over its source later does not show in it.
fn bind_identity(t: &mut T) {
    if !fs::read_to_string("/proc/cmdline").unwrap_or_default().split_whitespace().any(|o| o == "vfs.bindid=1") { println!("mo_bindid: SKIP (vfs.bindid=1 is off)"); return; }
    let (src, b) = ("/home/mo-bindid", d("b"));
    let ok = fs::create_dir_all(src).is_ok() && fs::write(format!("{src}/f"), "below").is_ok() && mnt(&["-o", "bind", src, &b]).0 == 0;
    let r = mnt(&["-t", "overlay", "-o", &format!("lowerdir={},upperdir={},workdir={}", d("l"), d("u"), d("w")), "overlay", src]);
    if r.0 != 0 { println!("mo_bindid: SKIP ({})", r.1.trim()); } else {
        let _ = fs::write(format!("{src}/f"), "above");
        let got = [&format!("{b}/f"), &format!("{src}/f")].map(|p| fs::read_to_string(p).unwrap_or_default());
        t.check("mo_bindid", ok && got == ["below", "above"], got);
        let made = fs::write(format!("{b}/new"), "").is_ok() && fs::metadata(format!("{src}/new")).is_err();
        let _ = fs::remove_file(format!("{src}/f"));
        um(src);
        t.check("mo_bindid_same_dir", made && fs::metadata(format!("{src}/new")).is_ok(), made);
    }
    um(&b);
    let _ = fs::remove_dir_all(src);
}

/// A task stays in its working directory when something is mounted over it or its mount is unmounted lazily, and keeps the mount busy
/// until it leaves or ends (`vfs.cwdref=1`).
fn cwd_held(t: &mut T) {
    if !fs::read_to_string("/proc/cmdline").unwrap_or_default().split_whitespace().any(|o| o == "vfs.cwdref=1") { println!("mo_cwdref: SKIP (vfs.cwdref=1 is off)"); return; }
    let a = d("a");
    let s = format!("{a}/s");
    let go = |p: &str| std::env::set_current_dir(p).is_ok();
    let text = |p: &str| fs::read_to_string(p).unwrap_or_default();
    let ready = mnt(&["-t", "tmpfs", "none", &a]).0 == 0 && fs::create_dir(&s).is_ok() && fs::write(format!("{s}/f"), "below").is_ok() && fs::write(format!("{a}/up"), "up").is_ok();
    t.check("mo_cwdref_ready", ready, ready);
    let r = in_child(|| {
        if !go(&s) || mnt(&["-t", "tmpfs", "none", &s]).0 != 0 { return 1; }
        if text("f") != "below" || fs::metadata(format!("{s}/f")).is_ok() { return 2; }
        if fs::write("g", "x").is_err() || fs::metadata(format!("{s}/g")).is_ok() { return 3; }
        // A child is in the same directory, and `..` leads to the one above.
        if in_child(|| if text("f") == "below" && text("../up") == "up" { 0 } else { 1 }) != 0 { return 4; }
        // `.` is what is on top for umount.
        if !um(".") || text(&format!("{s}/g")) != "x" { return 5; }
        if !go("..") || text("up") != "up" { return 6; }
        0
    });
    t.check("mo_cwdref_covered", r == 0, r);
    let r = in_child(|| {
        if !go(&s) { return 1; }
        // Busy for its user.
        let e = unsafe { umount2(cs(&a).as_ptr(), 0) };
        if e == 0 || errno_of(std::io::Error::last_os_error()) != 16 { return 2; }
        if unsafe { umount2(cs(&a).as_ptr(), 2) } != 0 || fs::metadata(&s).is_ok() { return 3; }
        if text("f") != "below" { return 4; }
        if fs::write("h", "y").is_err() { return 7; }
        if text("h") != "y" { return 8; }
        if in_child(|| if text("h") == "y" { 0 } else { 1 }) != 0 { return 5; }
        // Another mount in its place, with the same names, is not where the task is.
        let new = mnt(&["-t", "tmpfs", "none", &a]).0 == 0 && fs::create_dir(&s).is_ok() && fs::write(format!("{s}/f"), "new").is_ok();
        let still = text("f") == "below" && text("h") == "y" && text(&format!("{s}/f")) == "new";
        if !um(&a) || !new { return 9; }
        if !still { return 10; }
        if !go("/") || fs::metadata("h").is_ok() { return 6; }
        0
    });
    t.check("mo_cwdref_detached", r == 0, r);
    // Nobody is left in it: neither a task that ended, nor one that went elsewhere.
    let ready = mnt(&["-t", "tmpfs", "none", &a]).0 == 0 && fs::create_dir(&s).is_ok();
    let r = in_child(|| if go(&s) && in_child(|| 0) == 0 && go("/") && go(&s) { 0 } else { 1 });
    let free = um(&a);
    t.check("mo_cwdref_free", ready && r == 0 && free, (ready, r, free));
    // The directory is renamed: names below it and the way up go with it.
    let ready = mnt(&["-t", "tmpfs", "none", &a]).0 == 0 && fs::create_dir(&s).is_ok() && fs::write(format!("{s}/f"), "below").is_ok();
    let r = in_child(|| {
        let n = format!("{a}/n");
        if !go(&s) || fs::rename(&s, &n).is_err() || text("f") != "below" { return 1; }
        if mnt(&["-t", "tmpfs", "none", &n]).0 != 0 || text("f") != "below" { return 2; }
        if um(&n) && text("f") == "below" { 0 } else { 3 }
    });
    let free = um(&a);
    t.check("mo_cwdref_renamed", ready && r == 0 && free, (ready, r, free));
}

/// A link counts for the mount where it leads.
fn links_lead(t: &mut T) {
    let (a, b, c) = (d("a"), d("b"), d("c"));
    let m = format!("{a}/m");
    let r = (mnt(&["-t", "tmpfs", "none", &a]).0, fs::create_dir(&m).is_ok() && fs::create_dir(format!("{a}/sub")).is_ok(), mnt(&["-t", "tmpfs", "none", &m]).0, mnt(&["-t", "tmpfs", "none", &c]).0);
    let ln = |to: &str, at: &str| std::os::unix::fs::symlink(to, format!("{a}/{at}")).is_ok();
    // Relative links over the mount point, plain, by a parent directory and by another link.
    let ok = ln("m", "l") && ln("../m", "sub/up") && ln("sub", "s2") && fs::write(format!("{m}/x"), "in").is_ok();
    t.check("mo_lead_mounts", r == (0, true, 0, 0) && ok, (r, ok));
    for (i, p) in ["l", "sub/up", "s2/up"].iter().enumerate() {
        let got = fs::read_to_string(format!("{a}/{p}/x")).unwrap_or_default();
        let made = fs::write(format!("{a}/{p}/n{i}"), "").is_ok() && fs::metadata(format!("{m}/n{i}")).is_ok();
        let dev = |p: &str| fs::metadata(p).map_or(0, |m| m.dev());
        t.check(&format!("mo_lead_over_{i}"), got == "in" && made && dev(&format!("{a}/{p}")) == dev(&m), (got, made));
    }
    // `..` behind a link is the parent of where the link leads, also on the other file system, and the directories before it count.
    let ok = fs::create_dir_all(format!("{c}/rel/5/x")).is_ok() && fs::create_dir(format!("{c}/shared")).is_ok() && fs::create_dir(format!("{c}/rel/shared")).is_ok()
        && ln(&format!("{c}/cur/../shared"), "data") && std::os::unix::fs::symlink("rel/5", format!("{c}/cur")).is_ok() && fs::write(format!("{c}/rel/shared/f"), "right").is_ok()
        && fs::write(format!("{c}/shared/f"), "wrong").is_ok() && ln("s2/../m/x", "round") && ln(&format!("{c}/none/../shared"), "none") && ln(&format!("{c}/shared/f/../f"), "nodir");
    let got = fs::read_to_string(format!("{a}/data/f")).unwrap_or_default();
    let w = [fs::write(format!("{a}/data/new"), "1").is_ok(), fs::metadata(format!("{c}/rel/shared/new")).is_ok(), fs::remove_file(format!("{a}/data/f")).is_ok(), fs::metadata(format!("{c}/shared/f")).is_ok()];
    // The name of an open file, and what is found by a directory descriptor.
    let dir = fs::File::open(format!("{a}/data"));
    let name = dir.as_ref().ok().and_then(|f| fs::read_link(format!("/proc/self/fd/{}", f.as_raw_fd())).ok());
    let below = dir.as_ref().map_or(-1, |f| ofile(f, "new", 0).err().unwrap_or(0));
    let e = [fs::metadata(format!("{a}/none/f")), fs::metadata(format!("{a}/nodir"))].map(|r| r.err().map(errno_of));
    t.check("mo_lead_dots", ok && got == "right" && w == [true; 4] && below == 0 && name == Some(format!("{c}/rel/shared").into()), (ok, got, w, below, name));
    t.check("mo_lead_dots_round", fs::read_to_string(format!("{a}/round")).is_ok_and(|s| s == "in") && e == [Some(2), Some(20)], e);
    // A link of /proc on the way: `..` is the parent of where it leads.
    let old = std::env::current_dir();
    let ok = ln("/proc/self/cwd/../shared/new", "cwd") && std::env::set_current_dir(format!("{c}/rel/5")).is_ok();
    let got = fs::read_to_string(format!("{a}/cwd"));
    let _ = std::env::set_current_dir(old.unwrap_or("/".into()));
    t.check("mo_lead_dots_proc", ok && got.as_ref().is_ok_and(|s| s == "1"), (ok, got));
    // Trees that are served without a file system of their own.
    let ok = ln("../../../proc/self", "p") && ln("../../../run", "r") && ln("../../../tmp/mountopt", "t") && fs::write("/run/mountopt-lead", "run").is_ok();
    let got = (fs::read_to_string(format!("{a}/r/mountopt-lead")).unwrap_or_default(), fs::metadata(format!("{a}/p/status")).is_ok(), fs::metadata(format!("{a}/t/a")).is_ok());
    let _ = fs::remove_file("/run/mountopt-lead");
    if fs::metadata("/run").map_or(0, |m| m.uid()) != unsafe { geteuid() } || !ok { println!("mo_lead_trees: SKIP (/run)"); } else { t.check("mo_lead_trees", got == ("run".into(), true, true), got); }
    let _ = (fs::remove_file(format!("{a}/data")), fs::remove_dir_all(format!("{c}/rel")), fs::remove_file(format!("{c}/cur")), fs::remove_dir_all(format!("{c}/shared")));
    // One path follows 40 links, however often it changes the mount, and links full of `..` end soon.
    let far = |i: usize| ln(&format!("{c}/../a/k{}", i - 1), &format!("k{i}"));
    let long = |i: usize| ln(&format!("{}{}", "sub/../".repeat(500), if i == 1 { "k0".into() } else { format!("w{}", i - 1) }), &format!("w{i}"));
    let ok = fs::write(format!("{a}/k0"), "end").is_ok() && (1..42).all(far) && (1..31).all(long);
    let t0 = std::time::Instant::now();
    let r = |p: &str| fs::read_to_string(format!("{a}/{p}")).map_err(errno_of);
    let w = (r("k40"), r("k41"), r("w30"));
    t.check("mo_lead_count", ok && w == (Ok("end".into()), Err(40), Ok("end".into())), (ok, w));
    // Two paths of one call count for themselves.
    let e = (fs::hard_link(format!("{a}/k30/../none"), format!("{a}/none")).err().map(errno_of), fs::rename(format!("{c}/../a/k0"), format!("{a}/k0")).err().map(errno_of));
    t.check("mo_lead_count_two", e == (Some(20), None), e);
    t.check("mo_lead_dots_time", t0.elapsed().as_secs() < 30, t0.elapsed());
    for i in 0..42 { let _ = (fs::remove_file(format!("{a}/k{i}")), fs::remove_file(format!("{a}/w{i}"))); }
    // (30 links that change the mount in one, 11 in the file system in the other.)
    let ok = ln("sub", "e0") && ln("sub", "f0") && (1..30).all(|i| ln(&format!("{c}/../a/e{}", i - 1), &format!("e{i}"))) && (1..11).all(|i| ln(&format!("f{}", i - 1), &format!("f{i}")))
        && fs::write(format!("{a}/sub/one"), "").is_ok();
    let e = (fs::hard_link(format!("{a}/e29/one"), format!("{a}/f10/two")).err().map(errno_of), fs::rename(format!("{a}/f10/two"), format!("{a}/e29/three")).err().map(errno_of));
    t.check("mo_lead_count_each", ok && e == (None, None) && fs::metadata(format!("{a}/sub/three")).is_ok(), (ok, e));
    for i in 0..30 { let _ = (fs::remove_file(format!("{a}/e{i}")), fs::remove_file(format!("{a}/f{i}"))); }
    let _ = (fs::remove_file(format!("{a}/sub/one")), fs::remove_file(format!("{a}/sub/three")));
    // Another process's directory behind a link.
    let pid = unsafe { fork() };
    if pid == 0 { let _ = std::env::set_current_dir(format!("{a}/sub")); loop { unsafe { pause(); } } }
    let here = || fs::read_link(format!("/proc/{pid}/cwd")).is_ok_and(|p| p.ends_with("a/sub"));
    for _ in 0..500 { if here() { break; } std::thread::sleep(std::time::Duration::from_millis(10)); }
    let ok = here() && ln(&format!("/proc/{pid}/cwd/../beside"), "cwdup") && fs::write(format!("{a}/beside"), "it").is_ok();
    t.check("mo_lead_dots_other_cwd", ok && r("cwdup") == Ok("it".into()), (ok, r("cwdup")));
    // Its descriptors are not for everybody: `..` is looked for in that directory too.
    let ok = ln(&format!("/proc/{pid}/fd/../status"), "fdup");
    let root = r("fdup").is_ok();
    t.check("mo_lead_dots_own_fd", ok && root, (ok, root));
    let e = in_child(|| {
        if unsafe { setgroups(0, std::ptr::null()) != 0 || setgid(1000) != 0 || setuid(1000) != 0 } { return 200; }
        r("fdup").map_or_else(|e| e, |_| 0)
    });
    if e == 200 { println!("mo_lead_dots_other_fd: SKIP (no other user)"); } else { t.check("mo_lead_dots_other_fd", e == 13, e); }
    unsafe { kill(pid, 9); waitpid(pid, std::ptr::null_mut(), 0); }
    // Out of a read-only bind mount.
    let ok = ln(&c, "out") && ln(&format!("{c}/file"), "file") && ln("sub/../../c/rel", "rel") && ln("sub", "stay") && fs::write(format!("{c}/old"), "1").is_ok();
    let q = mnt(&["-o", "bind,ro", &a, &b]).0;
    let no = |r: std::io::Result<()>| r.err().map(errno_of);
    let w = [no(fs::write(format!("{b}/file"), "1")), no(fs::write(format!("{b}/rel"), "1")), no(fs::write(format!("{b}/out/old"), "2")), no(fs::create_dir(format!("{b}/out/dir"))),
        no(fs::set_permissions(format!("{b}/file"), fs::Permissions::from_mode(0o600))), no(fs::rename(format!("{b}/out/old"), format!("{b}/out/new"))), no(fs::remove_file(format!("{b}/out/new")))];
    let there = ["file", "rel", "dir"].iter().all(|n| fs::metadata(format!("{c}/{n}")).is_ok());
    t.check("mo_lead_out_of_ro", ok && q == 0 && w == [None; 7] && there, (ok, q, w, there));
    let w = [no(fs::write(format!("{b}/stay/x"), "")), no(fs::create_dir(format!("{b}/stay/x"))), no(fs::write(format!("{b}/x"), "")), no(fs::remove_file(format!("{b}/file"))),
        no(fs::set_permissions(format!("{b}/stay"), fs::Permissions::from_mode(0o700)))];
    t.check("mo_lead_in_ro", w == [Some(30); 5], w);
    // A loop, a long target, and a directory that may not be searched.
    let long = format!("{}{c}/long", "/.".repeat(1500));
    let ok = fs::write(format!("{c}/old"), "1").is_ok() && ln("turn", "round1") && ln("round1", "turn") && ln(&format!("{b}/again"), "again") && ln(&long, "long") && fs::create_dir(format!("{a}/shut")).is_ok()
        && ln(&format!("{c}/old"), "shut/out") && fs::set_permissions(format!("{a}/shut"), fs::Permissions::from_mode(0o700)).is_ok() && fs::set_permissions(format!("{c}/old"), fs::Permissions::from_mode(0o666)).is_ok();
    let w = [no(fs::write(format!("{b}/turn"), "1")), no(fs::write(format!("{b}/again"), "1")), no(fs::write(format!("{b}/long"), "1"))];
    t.check("mo_lead_ro_loop", ok && w == [Some(40), Some(40), None] && fs::metadata(format!("{c}/long")).is_ok(), (ok, w));
    let own = fs::write(format!("{a}/own"), "").is_ok();
    let e = in_child(|| {
        if unsafe { setgroups(0, std::ptr::null()) != 0 || setgid(1000) != 0 || setuid(1000) != 0 } { return 200; }
        fs::OpenOptions::new().write(true).open(format!("{b}/shut/out")).err().map_or(0, errno_of)
    });
    if e == 200 { println!("mo_lead_ro_search: SKIP (no other user)"); } else { t.check("mo_lead_ro_search", e == 13, e); }
    // What is looked up before the mount is asked for write access.
    if tree_on() {
        let open = |p: &str, how: c_int| match unsafe { openat(-100, cs(&format!("{b}/{p}")).as_ptr(), how, 0o600) } { -1 => errno_of(std::io::Error::last_os_error()), h => { unsafe { close(h); } 0 } };
        let w = [open("absent", 1), open("absent/x", 0o101), open("absent", 0o101), open("own/x", 1), open("stay", 1), open("stay", 0o101),
            en(unsafe { chmod(cs(&format!("{b}/absent")).as_ptr(), 0o600) }), en(unsafe { linkat(-100, cs(&format!("{b}/absent")).as_ptr(), -100, cs(&format!("{b}/x")).as_ptr(), 0) })];
        let v = [no(fs::remove_file(format!("{b}/absent"))), no(fs::remove_file(format!("{b}/absent/x"))), no(fs::create_dir(format!("{b}/absent/x"))), no(fs::rename(format!("{b}/absent"), format!("{b}/x")))];
        t.check("mo_lead_ro_order", own && w == [2, 2, 30, 20, 21, 21, 2, 2] && v == [Some(30), Some(2), Some(2), Some(30)], (own, w, v));
    }
    // Another user's link in a sticky directory for everybody is not followed, on none of the mounts.
    let ok = ln(&format!("{c}/file"), "theirs") && fs::set_permissions(&a, fs::Permissions::from_mode(0o1777)).is_ok();
    if std::os::unix::fs::lchown(format!("{a}/theirs"), Some(1000), Some(1000)).is_err() { println!("mo_lead_sticky: SKIP (no other user)"); }
    else {
        let old = fs::read_to_string(format!("{c}/file")).unwrap_or_default();
        let w = [no(fs::write(format!("{a}/theirs"), "2")), no(fs::write(format!("{b}/theirs"), "2")), no(fs::read(format!("{a}/theirs")).map(|_| ())), no(fs::read(format!("{b}/theirs")).map(|_| ())),
            no(fs::set_permissions(format!("{b}/theirs"), fs::Permissions::from_mode(0o600)))];
        let kept = fs::read_to_string(format!("{c}/file")).is_ok_and(|s| s == old);
        let own = no(fs::write(format!("{b}/file"), "3"));
        t.check("mo_lead_sticky", ok && w == [Some(13); 5] && kept && own.is_none(), (ok, w, kept, own));
    }
    let _ = fs::set_permissions(&a, fs::Permissions::from_mode(0o755));
    let q = remount_bind(&b, 256 | 1);
    let w = [no(fs::write(format!("{b}/file"), "4")), no(fs::write(format!("{a}/file"), "4"))];
    t.check("mo_lead_ro_nosymfollow", q == 0 && w == [Some(40), None], (q, w));
    let _ = remount_bind(&b, 1);
    let e = fs::OpenOptions::new().write(true).create_new(true).open(format!("{b}/file")).err().map(errno_of);
    t.check("mo_lead_excl", e == Some(17), e);
    // A socket: connect follows the link, bind does not.
    use std::os::unix::net::{UnixListener, UnixStream};
    let l = UnixListener::bind(format!("{c}/sock"));
    let ok = std::os::unix::fs::symlink("sock", format!("{c}/near")).is_ok() && ln(&format!("{c}/sock"), "far");
    let w = [no(UnixStream::connect(format!("{c}/near")).map(|_| ())), no(UnixStream::connect(format!("{a}/far")).map(|_| ())), no(UnixStream::connect(format!("{b}/far")).map(|_| ())),
        no(UnixListener::bind(format!("{c}/near")).map(|_| ()))];
    t.check("mo_lead_socket", l.is_ok() && ok && w == [None, None, None, Some(98)], w);
    drop((l, dir));
    for p in [&b, &c, &m, &a] { um(p); }
}

/// The calls through /proc/self/fd/N act on the file of the descriptor while its name goes back and forth between two files.
fn by_link(t: &mut T) {
    let a = d("a");
    let r = mnt(&["-t", "tmpfs", "none", &a]).0;
    let (f, g, x) = (format!("{a}/f"), format!("{a}/g"), format!("{a}/x"));
    let put = |p: &str, s: &str, m: u32| fs::write(p, s).is_ok() && fs::set_permissions(p, fs::Permissions::from_mode(m)).is_ok();
    let ok = put(&f, "#!/bin/sh\nexit 7\n", 0o644) && put(&g, "#!/bin/sh\nexit 9\n", 0o755);
    let (Ok(h), Ok(o)) = (fs::File::open(&f), fs::File::open(&g)) else { return t.check("mo_link_files", false, r) };
    t.check("mo_link_files", r == 0 && ok, r);
    let ino = |f: &fs::File| f.metadata().map_or(0, |m| m.ino());
    // (A number that an exec keeps.)
    let num = h.as_raw_fd() + 40;
    unsafe { dup2(h.as_raw_fd(), num); }
    let link = format!("/proc/self/fd/{num}");
    let l = cs(&link);
    let new = cs(&format!("{a}/new"));
    let swap = || { let _ = fs::rename(&f, &x); let _ = fs::rename(&g, &f); let _ = fs::rename(&x, &g); };
    let len = o.metadata().map_or(0, |m| m.len());
    let mut bad = [0u32; 6];
    // The first bad link: what linkat said, the number of the new name and of the descriptor's file; and whether the round before left its name.
    let (mut first, mut left) = (None, None);
    beside(swap, || {
        bad[0] += (fs::metadata(&link).map_or(0, |m| m.ino()) != ino(&h)) as u32;
        bad[1] += (unsafe { access(l.as_ptr(), 1) } == 0) as u32;
        bad[2] += (unsafe { chmod(l.as_ptr(), 0o604) } != 0) as u32;
        bad[3] += (unsafe { truncate(l.as_ptr(), 5) } != 0) as u32;
        bad[4] += (unsafe { utimensat(-100, l.as_ptr(), [1i64, 0, 1, 0].as_ptr(), 0) } != 0) as u32;
        let r = unsafe { linkat(-100, l.as_ptr(), -100, new.as_ptr(), 0x400) };
        let e = if r == 0 { 0 } else { std::io::Error::last_os_error().raw_os_error().unwrap_or(-1) };
        let got = fs::metadata(format!("{a}/new")).map(|m| m.ino()).map_err(errno_of);
        if e != 0 || got != Ok(ino(&h)) { bad[5] += 1; first.get_or_insert((e, got, ino(&h), left)); }
        left = fs::remove_file(format!("{a}/new")).err().map(errno_of);
    });
    for (n, b) in ["stat", "access", "chmod", "truncate", "utimens", "link"].iter().zip(bad) { t.check(&format!("mo_link_{n}"), b == 0, (b, first.filter(|_| *n == "link"))); }
    let m = |f: &fs::File| f.metadata().map(|m| (m.mode() & 0o7777, m.len(), m.mtime())).unwrap_or((0, 0, 0));
    t.check("mo_link_own_file", m(&h) == (0o604, 5, 1), m(&h));
    t.check("mo_link_other_file", { let o = m(&o); o.0 == 0o755 && o.1 == len && o.2 != 1 }, m(&o));
    // Programs: the script of the descriptor, by either call.
    let ok = { use std::io::Write; fs::OpenOptions::new().write(true).open(&link).and_then(|mut w| w.write_all(b"#!/bin/sh\nexit 7\n")).is_ok() } && unsafe { chmod(l.as_ptr(), 0o755) } == 0;
    let run = |at: bool| {
        let pid = unsafe { fork() };
        if pid == 0 {
            let (argv, envp) = ([l.as_ptr(), std::ptr::null()], [std::ptr::null()]);
            unsafe { if at { syscall(SYS_EXECVEAT, num, l.as_ptr().add(link.len()), argv.as_ptr(), envp.as_ptr(), 0x1000); } else { execve(l.as_ptr(), argv.as_ptr(), envp.as_ptr()); } _exit(100) }
        }
        let mut st = -1;
        if pid > 0 { unsafe { waitpid(pid, &mut st, 0); } }
        st >> 8
    };
    let mut codes = [0u32; 3];
    // (Not `beside`: a fork from a program with threads, and fewer rounds.)
    let sw = unsafe { fork() };
    if sw == 0 { loop { swap(); } }
    for i in 0..100 { match run(i % 2 == 0) { 7 => codes[0] += 1, 9 => codes[1] += 1, _ => codes[2] += 1 } }
    if sw > 0 { unsafe { kill(sw, 9); waitpid(sw, std::ptr::null_mut(), 0); } }
    t.check("mo_link_exec", ok && codes == [100, 0, 0], (ok, codes));
    // Directories: another one has the old name.
    let (p, q) = (format!("{a}/p"), format!("{a}/q"));
    let _ = fs::create_dir(&p);
    if let Ok(dir) = fs::File::open(&p) {
        let ok = fs::rename(&p, &q).is_ok() && fs::create_dir(&p).is_ok() && fs::write(format!("{q}/in"), "x").is_ok();
        let link = format!("/proc/self/fd/{}", dir.as_raw_fd());
        let cwd = std::env::current_dir();
        let e = std::env::set_current_dir(&link).err().map(errno_of);
        let there = (fs::metadata(".").map_or(0, |m| m.ino()), fs::metadata("in").is_ok());
        if let Ok(c) = cwd { let _ = std::env::set_current_dir(c); }
        t.check("mo_link_chdir", ok && e.is_none() && there == (ino(&dir), true), (ok, e, there));
        // A file without a name takes the group of a set-group-ID directory.
        let own = std::os::unix::fs::chown(&q, None, Some(1)).and_then(|_| fs::set_permissions(&q, fs::Permissions::from_mode(0o2755)));
        let r = fs::OpenOptions::new().read(true).write(true).custom_flags(0o20000000 | fs_o_directory()).open(&link);
        let g = r.as_ref().ok().and_then(|f| f.metadata().ok()).map(|m| m.gid());
        t.check("mo_link_unnamed", g == Some(if own.is_ok() { 1 } else { 0 }), (g, r.err()));
    } else { t.check("mo_link_chdir", false, ()); }
    unsafe { close(num); }
    drop((h, o));
    um(&a);
}
#[cfg(target_arch = "aarch64")] const SYS_EXECVEAT: c_long = 281;
#[cfg(not(target_arch = "aarch64"))] const SYS_EXECVEAT: c_long = 322;
#[cfg(target_arch = "aarch64")] fn fs_o_directory() -> i32 { 0o40000 }
#[cfg(not(target_arch = "aarch64"))] fn fs_o_directory() -> i32 { 0o200000 }

/// Only mounts of the caller's own namespace can be bound or mounted on; a bind mount made through a descriptor has the flags of
/// the mount the descriptor is on.
fn bind_whose(t: &mut T) {
    let (a, b, c) = (d("a"), d("b"), d("c"));
    let r = mnt(&["-t", "tmpfs", "none", &a]).0;
    let _ = fs::create_dir(format!("{a}/dir"));
    let bind = |from: &str, to: &str| if unsafe { mount(cs(from).as_ptr(), cs(to).as_ptr(), cs("none").as_ptr(), 4096, std::ptr::null()) } == 0 { 0 } else { errno_of(std::io::Error::last_os_error()) };
    let pid = unsafe { fork() };
    if pid == 0 {
        let none = || cs("none");
        let ok = unsafe { unshare(0x20000) == 0 && mount(none().as_ptr(), cs("/").as_ptr(), std::ptr::null(), 0x4000 | (1 << 18), std::ptr::null()) == 0 }
            && mnt(&["-o", "bind,ro", &a, &b]).0 == 0;
        let _ = fs::write(format!("{a}/{}", if ok { "ready" } else { "no" }), "");
        loop { unsafe { pause(); } }
    }
    for _ in 0..500 {
        if ["ready", "no"].iter().any(|n| fs::metadata(format!("{a}/{n}")).is_ok()) { break; }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    if fs::metadata(format!("{a}/ready")).is_err() { println!("mo_whose_ns: SKIP (no mount namespace)"); }
    else {
        let there = format!("/proc/{pid}/root{b}");
        let dir = fs::File::open(&there);
        let fd = dir.as_ref().map_or(-1, |f| f.as_raw_fd());
        let r = [bind(&there, &c), bind(&format!("{there}/dir"), &c), bind(&format!("/proc/self/fd/{fd}"), &c), bind(&format!("/proc/self/fd/{fd}/dir"), &c)];
        t.check("mo_whose_ns_source", dir.is_ok() && r == [22; 4], r);
        let r = [bind(&a, &there), bind(&a, &format!("{there}/dir")), bind(&a, &format!("/proc/self/fd/{fd}"))];
        t.check("mo_whose_ns_target", r == [22; 3], r);
        for _ in 0..8 { um(&c); }
    }
    if pid > 0 { unsafe { kill(pid, 9); waitpid(pid, std::ptr::null_mut(), 0); } }
    // The own namespace, also by /proc.
    let q = (r, mnt(&["-o", "bind,ro,noexec", &a, &b]).0);
    for (name, from) in [("path", b.clone()), ("root", format!("/proc/self/root{b}"))] {
        let e = bind(&from, &c);
        t.check(&format!("mo_whose_{name}"), q == (0, 0) && e == 0 && has(&c, &["ro", "noexec"], &[]), (q, e, info(&c)));
        um(&c);
    }
    if let Ok(f) = fs::File::open(&b) {
        for (name, tail) in [("fd", ""), ("fd_below", "/dir")] {
            let e = bind(&format!("/proc/self/fd/{}{tail}", f.as_raw_fd()), &c);
            t.check(&format!("mo_whose_{name}"), e == 0 && has(&c, &["ro", "noexec"], &[]) && fs::write(format!("{c}/w"), "").err().map(errno_of) == Some(30), (e, info(&c)));
            um(&c);
        }
        // Not mounted any more.
        let u = unsafe { umount2(cs(&b).as_ptr(), 2) };
        let r = [bind(&format!("/proc/self/fd/{}", f.as_raw_fd()), &c), bind(&format!("/proc/self/fd/{}/dir", f.as_raw_fd()), &c)];
        t.check("mo_whose_detached", u == 0 && r == [22; 2], (u, r));
        for _ in 0..2 { um(&c); }
    } else { t.check("mo_whose_fd", false, ()); }
    um(&b);
    um(&a);
}

/// A name with a mount on it cannot be removed or renamed, whatever leads to its directory, and nothing happens to what is mounted.
fn busy_names(t: &mut T) {
    let (a, c) = (d("a"), d("c"));
    let r = [&a, &c].map(|x| mnt(&["-t", "tmpfs", "none", x]).0);
    for x in ["src", "bind", "self", "tmp", "other", "sub"] { let _ = fs::create_dir(format!("{a}/{x}")); }
    for x in ["fsrc", "fbind", "file"] { let _ = fs::write(format!("{a}/{x}"), "x"); }
    for (to, l) in [(a.clone(), format!("{c}/up")), ("..".into(), format!("{a}/sub/up"))] { let _ = std::os::unix::fs::symlink(to, l); }
    let r = (r, ["bind", "self", "fbind"].map(|x| mnt(&["-o", "bind", &format!("{a}/{}", match x { "bind" => "src", "self" => "self", _ => "fsrc" }), &format!("{a}/{x}")]).0),
        mnt(&["-t", "tmpfs", "none", &format!("{a}/tmp")]).0);
    t.check("mo_busy_mount", r == ([0; 2], [0; 3], 0), r);
    let e = |r: std::io::Result<()>| r.err().map_or(0, errno_of);
    let all = |t: &mut T, pre: &str| for (name, dir) in [("path", a.clone()), ("link", format!("{c}/up")), ("rel", format!("{a}/sub/up")), ("proc", format!("/proc/self/root{a}"))] {
        for x in ["bind", "self", "tmp"] {
            let p = format!("{dir}/{x}");
            let r = [e(fs::remove_dir(&p)), e(fs::remove_file(&p)), e(fs::rename(&p, format!("{dir}/new"))), e(fs::rename(format!("{dir}/other"), &p))];
            t.check(&format!("{pre}_{name}_{x}"), r == [16, 21, 16, 16], r);
        }
        let p = format!("{dir}/fbind");
        let r = [e(fs::remove_file(&p)), e(fs::remove_dir(&p)), e(fs::rename(&p, format!("{dir}/new"))), e(fs::rename(format!("{dir}/file"), &p))];
        t.check(&format!("{pre}_{name}_file"), r == [16, 20, 16, 16], r);
        let there = ["src", "bind", "self", "tmp", "other", "fsrc", "fbind", "file"].iter().filter(|x| fs::symlink_metadata(format!("{a}/{x}")).is_err()).count();
        t.check(&format!("{pre}_{name}_all_there"), there == 0, there);
    };
    all(t, "mo_busy");
    let pid = unsafe { fork() };
    if pid == 0 {
        if unsafe { unshare(0x20000) } != 0 { println!("mo_busy_ns: SKIP ({})", std::io::Error::last_os_error()); exit(0); }
        let mut t = T { fails: 0 };
        all(&mut t, "mo_busy_ns");
        exit((t.fails != 0) as i32);
    }
    let mut st = -1;
    if pid > 0 { unsafe { waitpid(pid, &mut st, 0); } }
    t.check("mo_busy_ns", st == 0, (pid, st));
    // What is bound elsewhere may go; and afterwards the names are free.
    for x in ["bind", "self", "fbind", "tmp"] { um(&format!("{a}/{x}")); }
    let r = [e(fs::remove_dir(format!("{c}/up/bind"))), e(fs::remove_dir(format!("{a}/self"))), e(fs::remove_file(format!("{a}/fbind"))), e(fs::rename(format!("{a}/tmp"), format!("{a}/new")))];
    t.check("mo_busy_after", r == [0; 4], r);
    um(&c);
    um(&a);
}

/// `proc /proc proc nosuid,nodev,noexec`, as every distribution has it: the files that /proc/self/fd/N and /proc/self/exe name
/// are not on it.
fn proc_flags(t: &mut T) {
    let before = info("/proc").unwrap_or_default();
    let had = fs::read_to_string("/proc/self/mountinfo").unwrap_or_default().matches(" /proc ").count();
    let r = mnt(&["-t", "proc", "-o", "nosuid,nodev,noexec", "proc", "/proc"]);
    t.check("mo_proc_mount", r.0 == 0 && has("/proc", &["nodev", "noexec"], &[]), (&r, info("/proc")));
    let mut name = [0 as c_char; 64];
    let pty = unsafe { posix_openpt(2 | 0o400) };
    let ok = pty >= 0 && unsafe { grantpt(pty) == 0 && unlockpt(pty) == 0 && ptsname_r(pty, name.as_mut_ptr(), 64) == 0 };
    let slave = unsafe { std::ffi::CStr::from_ptr(name.as_ptr()) }.to_string_lossy().into_owned();
    match fs::OpenOptions::new().read(true).write(true).custom_flags(0o400).open(&slave) {
        Ok(s) if ok => {
            let me = |f: &fs::File| format!("/proc/self/fd/{}", f.as_raw_fd());
            let again = |f: &fs::File| fs::OpenOptions::new().read(true).write(true).custom_flags(0o400).open(me(f));
            let r = again(&s);
            t.check("mo_proc_fd_tty", r.is_ok(), &r);
            // Opened like that it is still on the mount of the first one, not on /proc.
            if let Ok(f) = r { let r = again(&f); t.check("mo_proc_fd_tty_twice", r.is_ok(), &r); }
            // As a program's standard input, by both names.
            let r = Command::new("/bin/sh").args(["-c", ": < /proc/self/fd/0 && : < /dev/stdin"]).stdin(s).status();
            t.check("mo_proc_stdin_tty", r.as_ref().is_ok_and(|s| s.success()), r);
        }
        r => t.check("mo_proc_pty", false, (slave, r.err())),
    }
    let null = fs::File::open("/dev/null").unwrap();
    let r = fs::File::open(format!("/proc/self/fd/{}", null.as_raw_fd())).err().map(errno_of);
    t.check("mo_proc_fd_null", r.is_none(), r);
    t.check("mo_proc_exe", run("/proc/self/exe") == 42 && map_in("/proc/self/exe") == 0, (run("/proc/self/exe"), map_in("/proc/self/exe")));
    unsafe { if pty >= 0 { drop(fs::File::from_raw_fd(pty)); } }
    // Leave /proc as it was: take the new mount away, or the flags where there was only one place for them.
    if fs::read_to_string("/proc/self/mountinfo").unwrap_or_default().matches(" /proc ").count() > had { um("/proc"); }
    if has("/proc", &["nodev"], &[]) && !before.contains("nodev") {
        unsafe { mount(cs("none").as_ptr(), cs("/proc").as_ptr(), cs("none").as_ptr(), MS_REMOUNT_BIND, std::ptr::null()) };
    }
    let now = info("/proc").unwrap_or_default();
    t.check("mo_proc_restored", now == before || !now.is_empty() && !now.contains("nodev"), (before, now));
}

/// A file system with an entry of its own in the mount table (tmpfs instances are shown by another path).
fn overlay(t: &mut T) {
    let (l, u, w, m) = (d("l"), d("u"), d("w"), d("m"));
    let r = mnt(&["-t", "overlay", "-o", &format!("noexec,nodev,noatime,lowerdir={l},upperdir={u},workdir={w}"), "overlay", &m]);
    if r.0 != 0 { println!("mo_overlay: SKIP ({})", r.1.trim()); return; }
    t.check("mo_overlay_flags_shown", has(&m, &["rw", "nodev", "noexec", "noatime"], &["relatime", "nosuid"]), info(&m));
    t.check("mo_overlay_noexec", run_in(&m) == -13, run_in(&m));
    t.check("mo_overlay_nodev", dev_in(&m) == 13, dev_in(&m));
    // A mount below a noexec one is its own mount.
    let sub = format!("{m}/sub");
    let _ = fs::create_dir(&sub);
    let r = mnt(&["-t", "tmpfs", "none", &sub]);
    t.check("mo_below_noexec", r.0 == 0 && run_in(&sub) == 42, (&r, run_in(&sub)));
    um(&sub);
    um(&m);
    let r = mnt(&["-t", "overlay", "-o", &format!("lowerdir={l},upperdir={u},workdir={w}"), "overlay", &m]);
    t.check("mo_overlay_flags_gone", r.0 == 0 && has(&m, &["rw", "relatime"], &["nodev", "noexec", "noatime"]) && run_in(&m) == 42, (&r, info(&m)));
    um(&m);
}

/// A mount on a directory of an overlay or tmpfs keeps that one mounted. MNT_DETACH takes both, and releases what the lower one used.
fn umount_below(t: &mut T) {
    let (a, b, c, m) = (d("a"), d("b"), d("c"), d("m"));
    for kind in ["overlay", "tmpfs"] { for on in ["overlay", "tmpfs", "bind"] {
        let n = |x: &str| format!("mo_below_{kind}_{on}{x}");
        // The layers of the overlays are on file systems of their own, whose umount tells whether they are released.
        let r = [&b, &c].map(|x| mnt(&["-t", "tmpfs", "none", x]).0);
        for x in [&b, &c] { for n in ["l", "u", "w"] { let _ = fs::create_dir(format!("{x}/{n}")); } }
        let put = |ty: &str, at: &str, dir: &str| match ty {
            "overlay" => mnt(&["-t", "overlay", "-o", &format!("lowerdir={at}/l,upperdir={at}/u,workdir={at}/w"), "overlay", dir]),
            "bind" => mnt(&["--bind", &a, dir]),
            _ => mnt(&["-t", "tmpfs", "none", dir]),
        };
        let sub = format!("{m}/sub");
        let make = || { let x = put(kind, &b, &m); let _ = fs::create_dir(&sub); (x.0, put(on, &c, &sub)) };
        let q = make();
        if r != [0; 2] || q.0 != 0 || q.1.0 != 0 { println!("{}: SKIP ({r:?} {q:?})", n("")); um_all(); continue; }
        let file = format!("{sub}/f");
        let w = fs::write(&file, "x").is_ok();
        let e = um_err(&m);
        t.check(&n("_busy"), w && e == 16 && fs::read(&file).ok().as_deref() == Some(b"x") && info(&sub).is_some(), (w, e, info(&sub)));
        let e = (um_err(&sub), um_err(&m), um_err(&c), um_err(&b));
        t.check(&n("_in_order"), e == (0, 0, 0, 0), e);
        um_all();
        let r = [&b, &c].map(|x| mnt(&["-t", "tmpfs", "none", x]).0);
        for x in [&b, &c] { for n in ["l", "u", "w"] { let _ = fs::create_dir(format!("{x}/{n}")); } }
        let q = make();
        // A file that is open below goes on, and holds the file system it is on until it is closed.
        let w = fs::write(&file, "y").is_ok();
        let f = fs::File::open(&file);
        let e = if unsafe { umount2(cs(&m).as_ptr(), 2) } == 0 { 0 } else { errno_of(std::io::Error::last_os_error()) };
        let read = f.as_ref().ok().and_then(|mut f| { let mut s = String::new(); std::io::Read::read_to_string(&mut f, &mut s).ok().map(|_| s) });
        t.check(&n("_lazy"), r == [0; 2] && q.0 == 0 && q.1.0 == 0 && w && e == 0 && info(&m).is_none() && info(&sub).is_none() && read.as_deref() == Some("y"), (&q, w, e, info(&m), info(&sub), read));
        // (Linux lets the mount of a layer go at any time, here an overlay keeps it.)
        let held = um_err(&c);
        drop(f);
        let e = (if on == "overlay" && held == 16 { um_err(&c) } else { held }, um_err(&b));
        t.check(&n("_lazy_released"), e == (0, 0), (held, e));
        um_all();
        let _ = fs::remove_file(format!("{a}/f"));
    } }
    // The same with a bind mount below, also one of a directory on itself. (What is mounted by the source's name is not in a bind mount.)
    let _ = fs::create_dir_all(format!("{a}/sub"));
    for (kind, on) in [("bind", &m), ("itself", &a)] { for inner in ["tmpfs", "bind"] {
        let n = |x: &str| format!("mo_below_{kind}_{inner}_{x}");
        let sub = format!("{on}/sub");
        let make = || (mnt(&["--bind", &a, on]).0, if inner == "tmpfs" { mnt(&["-t", "tmpfs", "none", &sub]).0 } else { mnt(&["--bind", &b, &sub]).0 });
        let r = (make(), um_err(on), info(&sub).is_some());
        t.check(&n("busy"), r == ((0, 0), 16, true), r);
        let r = (um_err(&sub), um_err(on));
        t.check(&n("in_order"), r == (0, 0), r);
        let r = (make(), en(unsafe { umount2(cs(on).as_ptr(), 2) }), info(&sub), info(on));
        t.check(&n("lazy"), r == ((0, 0), 0, None, None), &r);
        um_all();
    } }
    let r = (mnt(&["--bind", &a, &m]).0, mnt(&["-t", "tmpfs", "none", &format!("{a}/sub")]).0, um_err(&m), um_err(&format!("{a}/sub")));
    t.check("mo_below_by_the_source", r == (0, 0, 0, 0), r);
    um_all();
    // One that was there before is covered, and does not count.
    let _ = fs::create_dir_all(format!("{a}/sub"));
    let r = (mnt(&["-t", "tmpfs", "none", &format!("{a}/sub")]).0, mnt(&["-t", "tmpfs", "none", &a]).0);
    let e = um_err(&a);
    t.check("mo_below_covered", r == (0, 0) && e == 0 && um(&format!("{a}/sub")), (r, e));
    um_all();
    let _ = fs::remove_dir(format!("{a}/sub"));
}

/// Has the first mount namespace a tree of mounts, like the others (`vfs.mnttree`)? What the kernel runs with, not what it was asked for.
fn tree_on() -> bool { fs::read_to_string("/proc/leandros_mnttree").is_ok_and(|s| s.starts_with("mode on\n")) }

/// A newer mount covers the older ones below it, and umount takes one copy of a mount that is there twice, or all of a shared one
/// (with a mount tree).
fn covered(t: &mut T) {
    if !tree_on() { println!("mo_cover: SKIP (init has no mount tree)"); return; }
    let (a, b, c) = (d("a"), d("b"), d("c"));
    let tmpfs = |at: &str| mnt(&["-t", "tmpfs", "none", at]).0 == 0;
    let bind = |from: &str, at: &str| mnt(&["--bind", from, at]).0 == 0;
    let is = |p: String, want: &str| fs::read_to_string(p).is_ok_and(|s| s == want);
    let put = |p: String, s: &str| fs::write(p, s).is_ok();
    let dir = |p: String| fs::create_dir_all(p).is_ok();
    let dev = |p: &str| fs::metadata(p).map_or(0, |m| m.dev());
    let home = "/home/.mountopt-cover";
    let own_disk = dir(home.into()) && put(format!("{home}/f"), "disk");

    // Each kind of mount at a/sub, then each kind over a.
    let (from, sub) = (format!("{c}/from"), format!("{a}/sub"));
    let ready = dir(from.clone()) && put(format!("{from}/f"), "bound") && dir(sub.clone());
    t.check("mo_cover_ready", ready, ready);
    let lower = |kind: usize| match kind { 0 => tmpfs(&sub) && put(format!("{sub}/f"), "tmpfs"), 1 => bind(&from, &sub), _ => bind(home, &sub) };
    let text = ["tmpfs", "bound", "disk"];
    for (k, name) in ["tmpfs", "bind", "disk"].iter().enumerate() {
        if k == 2 && !own_disk { println!("mo_cover_disk: SKIP (/home is not writable)"); continue; }
        let mut r = Vec::new();
        for over_bind in [false, true] {
            let below = lower(k) && is(format!("{sub}/f"), text[k]);
            let over = if over_bind { bind(&b, &a) } else { tmpfs(&a) };
            let hidden = fs::metadata(&sub).is_err();
            // The directory that covers it can have one of the same name, which is no mount point.
            let empty = dir(sub.clone()) && fs::metadata(format!("{sub}/f")).is_err() && dev(&sub) == dev(&a) && um_err(&sub) == 22;
            let _ = fs::remove_dir(&sub);
            let off = um_err(&a);
            r.push((below, over, hidden, empty, off, is(format!("{sub}/f"), text[k]), um_err(&sub)));
        }
        t.check(&format!("mo_cover_{name}"), r == [(true, true, true, true, 0, true, 0); 2], r);
        um_all();
    }
    // What is open below goes on, and does not keep the mount above busy.
    let ready = tmpfs(&sub) && put(format!("{sub}/f"), "open");
    let f = fs::File::open(format!("{sub}/f"));
    let r = (ready, tmpfs(&a), um_err(&a), um_err(&sub));
    t.check("mo_cover_open_below", f.is_ok() && r == (true, true, 0, 16), r);
    drop(f);
    um_all();
    let _ = fs::remove_dir_all(home);

    // x/m is there again as y/m.
    let (x, y) = (format!("{b}/x"), format!("{b}/y"));
    let (xm, ym) = (format!("{x}/m"), format!("{y}/m"));
    let _ = (dir(x.clone()), dir(y.clone()));
    let pair = |how: &str| tmpfs(&x) && mnt(&[how, &x]).0 == 0 && dir(xm.clone()) && tmpfs(&xm) && put(format!("{xm}/f"), "m") && mnt(&["--rbind", &x, &y]).0 == 0 && is(format!("{ym}/f"), "m");
    let r = (pair("--make-private"), um_err(&ym), is(format!("{xm}/f"), "m"), fs::metadata(format!("{ym}/f")).is_err(), um_err(&xm));
    t.check("mo_copy_private", r == (true, 0, true, true, 0), r);
    um_all();
    // Shared: both or none.
    let ready = pair("--make-shared");
    let f = fs::File::open(format!("{xm}/f"));
    let busy = (um_err(&ym), is(format!("{ym}/f"), "m"));
    drop(f);
    let r = (ready, busy, um_err(&ym), fs::metadata(format!("{xm}/f")).is_err(), um_err(&xm));
    t.check("mo_copy_shared", r == (true, (16, true), 0, true, 22), r);
    // A new mount appears on both, and on a slave; one on the slave only there.
    let slave = mnt(&["--make-slave", &y]).0 == 0;
    let r = (slave, tmpfs(&xm) && put(format!("{xm}/f"), "new"), is(format!("{ym}/f"), "new"), um_err(&ym), is(format!("{xm}/f"), "new"), um_err(&xm));
    t.check("mo_copy_slave", r == (true, true, true, 0, true, 0), r);
    // Also in another mount namespace.
    let pid = unsafe { fork() };
    let (up, go) = (format!("{BASE}/up"), format!("{BASE}/go"));
    let wait = |p: &str| (0..1000).any(|_| { let e = fs::metadata(p).is_ok(); if !e { std::thread::sleep(std::time::Duration::from_millis(10)); } e });
    if pid == 0 {
        let ok = unsafe { unshare(0x20000) } == 0 && put(up.clone(), "");
        let r = ok && wait(&go) && is(format!("{xm}/f"), "ns");
        unsafe { _exit(!r as c_int) }
    }
    let r = (wait(&up), tmpfs(&xm) && put(format!("{xm}/f"), "ns"));
    let _ = put(go.clone(), "");
    let mut st = -1;
    if pid > 0 { unsafe { waitpid(pid, &mut st, 0); } }
    t.check("mo_copy_other_ns", r == (true, true) && st == 0, (r, st));
    for p in [&up, &go] { let _ = fs::remove_file(p); }
    um_all();
    for p in [&x, &y, &from] { let _ = fs::remove_dir(p); }
    let _ = fs::remove_dir(&sub);
}

/// The home volume a second time: a further mount of a mounted f2fs volume has flags of its own.
fn f2fs_again(t: &mut T) {
    let dev = fs::read_to_string("/proc/self/mountinfo").unwrap_or_default().lines()
        .find(|l| l.split(' ').nth(4) == Some("/home") && l.contains(" - f2fs ")).and_then(|l| l.split(" - f2fs ").nth(1)).and_then(|r| r.split(' ').next()).map(String::from);
    let Some(dev) = dev else { println!("mo_f2fs: SKIP (/home is not an f2fs volume)"); return };
    let (a, home) = (d("a"), info("/home"));
    let r = mnt(&["-t", "f2fs", "-o", "nodev,noexec,nosuid", &dev, &a]);
    t.check("mo_f2fs_second_flags", r.0 == 0 && has(&a, &["nosuid", "nodev", "noexec"], &[]) && info("/home") == home, (&r, info(&a), info("/home")));
    t.check("mo_f2fs_second_noexec", run_in(&a) == -13, run_in(&a));
    // The same file by both mounts of the volume: noexec is only on this one.
    let (ph, pa) = ("/home/.mountopt-prog", format!("{a}/.mountopt-prog"));
    if put_prog(ph) == 0 {
        t.check("mo_f2fs_second_mmap", map_in(&pa) == 1, map_in(&pa));
        if !has("/home", &["noexec"], &[]) {
            t.check("mo_f2fs_first_free", map_in(ph) == 0 && run(ph) == 42, (map_in(ph), run(ph)));
            t.check("mo_f2fs_second_nodev", dev_in(&a) == 13 && dev_in("/home") == 0, (dev_in(&a), dev_in("/home")));
            // And the other way round.
            um(&a);
            let r = (mnt(&["-t", "f2fs", &dev, &a]).0, unsafe { mount(cs("none").as_ptr(), cs("/home").as_ptr(), cs("none").as_ptr(), MS_REMOUNT_BIND | 4 | 8, std::ptr::null()) });
            t.check("mo_f2fs_first_nodev", dev_in("/home") == 13 && dev_in(&a) == 0, (dev_in("/home"), dev_in(&a)));
            t.check("mo_f2fs_first_noexec", r == (0, 0) && map_in(ph) == 1 && run(ph) == -13, (r, map_in(ph), run(ph)));
            t.check("mo_f2fs_second_free", map_in(&pa) == 0 && run(&pa) == 42, (map_in(&pa), run(&pa)));
            let r = unsafe { mount(cs("none").as_ptr(), cs("/home").as_ptr(), cs("none").as_ptr(), MS_REMOUNT_BIND, std::ptr::null()) };
            t.check("mo_f2fs_home_restored", r == 0 && !has("/home", &["noexec"], &[]), info("/home"));
        }
    } else { println!("mo_f2fs_second_mmap: SKIP (/home is not writable)"); }
    let _ = fs::remove_file(ph);
    // Other file systems are mounted on a directory of the second mount.
    let (m, at) = ("/home/.mountopt-dir", format!("{a}/.mountopt-dir"));
    if info(&a).is_some() && fs::create_dir(m).is_ok() {
        let r = (mnt(&["-t", "tmpfs", "none", &at]), fs::write(format!("{at}/t"), "T").is_ok());
        let e = (um_err(&at), fs::metadata(format!("{at}/t")).is_ok(), um_err(&at));
        t.check("mo_f2fs_second_tmpfs_on", r.0 .0 == 0 && r.1 && e == (0, false, 22), (&r, e));
        let (l, u, w) = (d("l"), d("u"), d("w"));
        let _ = fs::write(format!("{l}/f"), "over");
        let r = mnt(&["-t", "overlay", "-o", &format!("lowerdir={l},upperdir={u},workdir={w}"), "overlay", &at]);
        let e = (fs::read_to_string(format!("{at}/f")).is_ok_and(|s| s == "over"), um_err(&at), fs::metadata(format!("{at}/f")).is_ok(), um_err(&at));
        t.check("mo_f2fs_second_overlay_on", r.0 == 0 && e == (true, 0, false, 22), (&r, e));
        let _ = fs::remove_file(format!("{l}/f"));
        let _ = fs::remove_dir(m);
    } else { println!("mo_f2fs_second_tmpfs_on: SKIP (no second mount, or /home is not writable)"); }
    um(&a);
}

fn all(t: &mut T) {
    let (a, b, c) = (d("a"), d("b"), d("c"));
    table(&format!("# a comment\n\nnone {a} tmpfs ro,nosuid,nodev,noexec,noatime 0 0\nnone {b} tmpfs noauto 0 0\nnone none swap sw 0 0\n\
                    {a} {c} none bind,ro 0 0\nnone {a}/not-there tmpfs x-mount.mkdir,noauto\n"));
    let r = mnt(&["-a", "-T", TABLE]);
    t.check("mo_all_flags", r.0 == 0 && has(&a, &["ro", "nosuid", "nodev", "noexec", "noatime"], &["relatime"]), (&r, info(&a)));
    t.check("mo_all_noauto", info(&b).is_none(), info(&b));
    t.check("mo_all_bind", has(&c, &["ro"], &[]), info(&c));
    let r = mnt(&["-a", "-T", TABLE]);
    t.check("mo_all_twice", r.0 == 0 && fs::read_to_string("/proc/self/mountinfo").unwrap_or_default().matches(&format!(" {a} ")).count() == 1, &r);
    // One name: the rest is in the table, noauto or not.
    let r = mnt(&["-T", TABLE, &b]);
    t.check("mo_one_name", r.0 == 0 && has(&b, &["rw"], &["ro"]), (&r, info(&b)));
    um_all();
    // A mount on a directory inside an earlier one; the names have a space.
    table(&format!("none {a} tmpfs defaults\nnone {a}/s\\040p tmpfs x-mount.mkdir=0700,nodev\n"));
    let r = mnt(&["-a", "-T", TABLE]);
    t.check("mo_all_dependent", r.0 == 0 && fs::metadata(format!("{a}/s p")).is_ok_and(|x| x.dev() != fs::metadata(&a).unwrap().dev())
        && has(&format!("{a}/s\\040p"), &["nodev"], &[]), (&r, info(&format!("{a}/s\\040p"))));
    um_all();
    table(&format!("none {a} tmpfs defaults\nnone {b} tmpfs user\nnone {c} tmpfs user,exec\n"));
    mnt(&["-a", "-T", TABLE]);
    t.check("mo_all_user", has(&b, &["nosuid", "nodev", "noexec"], &[]) && has(&c, &["nodev"], &["noexec"]), (info(&b), info(&c)));
    um_all();
    // The order of the lines, not the depth: the bind mount shows what the line before it mounted.
    let deep = format!("{b}/x/y");
    let _ = fs::create_dir_all(&deep);
    table(&format!("none {deep} tmpfs mode=0700\n{deep} {c} none bind\n"));
    let r = mnt(&["-a", "-T", TABLE]);
    let id = |p: &str| fs::metadata(p).map(|m| (m.dev(), m.ino())).ok();
    t.check("mo_all_file_order", r.0 == 0 && id(&c).is_some() && id(&c) == id(&deep), &r);
    um_all();
}

fn codes(t: &mut T) {
    let (a, b) = (d("a"), d("b"));
    let none = "/dev/mountopt-none";
    let mut code = |name: &str, tab: String, want: i32| { table(&tab); let r = mnt(&["-a", "-T", TABLE]); t.check(name, r.0 == want, &r); um_all(); };
    code("mo_code_all_failed", format!("{none} {a} f2fs defaults\n"), 32);
    code("mo_code_some_ok", format!("{none} {a} f2fs defaults\nnone {b} tmpfs defaults\n"), 64);
    code("mo_code_nofail", format!("{none} {a} f2fs nofail\n"), 0);
    code("mo_code_nofail_uuid", format!("UUID=00000000-1111-2222-3333-444444444444 {a} f2fs nofail\nLABEL=mountopt-none {b} f2fs nofail\n"), 0);
    code("mo_code_uuid", format!("UUID=00000000-1111-2222-3333-444444444444 {a} f2fs defaults\n"), 32);
    code("mo_code_nofail_bad_type", format!("none {a} ramfs-none nofail\n"), 32);
    code("mo_code_nofail_no_dir", format!("none {a}/missing tmpfs nofail\n"), 32);
    code("mo_code_bad_option", format!("none {a} tmpfs bogus=1\n"), 32);
    code("mo_code_bad_line", format!("none {a}\n"), 0); // reported and ignored
    let r = mnt(&["-t", "tmpfs", "-o", "bogus", "none", &a]);
    t.check("mo_unknown_option", r.0 == 32 && !r.1.is_empty() && info(&a).is_none(), &r);
    t.check("mo_usage", mnt(&["--no-such-option"]).0 == 1 && mnt(&["-T", TABLE, "/not/in/table"]).0 == 1, "exit code of a usage error");
    table(&format!("none {a} tmpfs _netdev\nnone {b} ramfs-none defaults\n"));
    let r = mnt(&["-a", "-T", TABLE, "-O", "_netdev"]);
    t.check("mo_filter_options", r.0 == 0 && info(&a).is_some(), &r);
    um_all();
    let r = mnt(&["-a", "-T", TABLE, "-t", "noramfs-none"]);
    t.check("mo_filter_types", r.0 == 0 && info(&a).is_some(), &r);
    um_all();
}

/// umount(2) with the errno.
fn um_err(dir: &str) -> i32 { if um(dir) { 0 } else { errno_of(std::io::Error::last_os_error()) } }

/// An umount takes away the mount that its name means, and that whole: by a name through /proc too, and not what another mount
/// only shows. Of several umounts at once each takes one mount or none.
fn umount_names(t: &mut T) {
    let (a, b, l, u, w) = (d("a"), d("b"), d("l"), d("u"), d("w"));
    let read = |p: &str, f: &str| fs::read_to_string(format!("{p}/{f}")).unwrap_or_else(|e| format!("error {}", errno_of(e)));
    let new = |ty: &str, p: &str, data: &str| { let (ty, data) = (cs(ty), cs(data)); unsafe { mount(ty.as_ptr(), cs(p).as_ptr(), ty.as_ptr(), 0, data.as_ptr() as _) == 0 } };
    let tmpfs = |p: &str| new("tmpfs", p, "") && fs::write(format!("{p}/t"), "T").is_ok();
    let over = |p: &str| new("overlay", p, &format!("lowerdir={l},upperdir={u},workdir={w}"));
    for (p, c) in [(&a, "below"), (&b, "bind"), (&l, "over")] { let _ = fs::write(format!("{p}/f"), c); }
    let _ = std::env::set_current_dir("/");
    for link in ["root", "cwd"] {
        let by = format!("/proc/self/{link}{a}");
        for kind in ["tmpfs", "bind"] {
            let on = |k: &str| if k == "tmpfs" { tmpfs(&a) } else { mnt(&["-o", "bind", &b, &a]).0 == 0 };
            let shown = |k: &str| if k == "tmpfs" { read(&a, "t") == "T" } else { read(&a, "f") == "bind" };
            let n = format!("mo_umount_by_{link}_{kind}");
            if !on(kind) { t.check(&n, false, "mount"); continue; }
            let r = (um_err(&by), info(&a), read(&a, "f"));
            t.check(&n, r.0 == 0 && r.1.is_none() && r.2 == "below", &r);
            let r = (um_err(&by), um_err(&a));
            t.check(&format!("{n}_again"), r == (22, 22), r);
            // What stands on it goes first, and it alone.
            if on(kind) && over(&a) {
                let r = (read(&a, "f"), um_err(&by), shown(kind), um_err(&by), info(&a), read(&a, "f"));
                t.check(&format!("{n}_over"), r.0 == "over" && r.1 == 0 && r.2 && r.3 == 0 && r.4.is_none() && r.5 == "below", &r);
            } else { println!("{n}_over: SKIP (no overlay)"); }
            for _ in 0..3 { if info(&a).is_some() { um(&a); } }
        }
    }
    // Mounted by that name.
    let by = format!("/proc/self/root{a}");
    if tmpfs(&by) {
        let r = (info(&a).is_some(), read(&a, "t"));
        t.check("mo_mount_by_root", r.0 && r.1 == "T", &r);
        if over(&by) {
            let r = (read(&a, "f"), um_err(&a), read(&a, "t"));
            t.check("mo_mount_by_root_over", r.0 == "over" && r.1 == 0 && r.2 == "T", &r);
        }
        let r = (um_err(&a), read(&a, "f"));
        t.check("mo_mount_by_root_gone", r.0 == 0 && r.1 == "below", &r);
    } else { t.check("mo_mount_by_root", false, "mount"); }
    // Busy by that name as by its own.
    if tmpfs(&a) {
        let by = format!("/proc/self/root{a}");
        let f = fs::File::open(format!("{a}/t"));
        let r = (um_err(&by), read(&a, "t"));
        drop(f);
        t.check("mo_umount_by_root_busy", r.0 == 16 && r.1 == "T", &r);
        let r = unsafe { mount(cs("none").as_ptr(), cs(&by).as_ptr(), cs("none").as_ptr(), MS_REMOUNT_BIND | 8, std::ptr::null()) };
        t.check("mo_remount_by_root", r == 0 && has(&a, &["noexec"], &[]), (r, info(&a)));
        um(&a);
    }
    // A bind mount without MS_REC shows what is mounted below its source here, but has no mount there.
    let (m, seen) = (format!("{b}/m"), format!("{a}/m"));
    let _ = fs::create_dir_all(&m);
    if tmpfs(&m) && mnt(&["-o", "bind", &b, &a]).0 == 0 {
        for (n, fl) in [("mo_umount_shown", 0), ("mo_umount_shown_lazy", 2)] {
            let r = if unsafe { umount2(cs(&seen).as_ptr(), fl) } == 0 { 0 } else { errno_of(std::io::Error::last_os_error()) };
            t.check(n, r == 22 && read(&m, "t") == "T" && info(&m).is_some(), (r, read(&m, "t"), info(&m)));
        }
        let r = unsafe { mount(cs("none").as_ptr(), cs(&seen).as_ptr(), cs("none").as_ptr(), 32 | 1, std::ptr::null()) };
        let e = if r == 0 { 0 } else { errno_of(std::io::Error::last_os_error()) };
        t.check("mo_remount_shown", e == 22 && fs::write(format!("{m}/t"), "T").is_ok(), (e, info(&m)));
        let fd = unsafe { syscall(SYS_FSPICK, -100 as c_long, cs(&seen).as_ptr(), 0 as c_long) };
        let e = if fd >= 0 { unsafe { close(fd as c_int) }; 0 } else { errno_of(std::io::Error::last_os_error()) };
        t.check("mo_fspick_shown", e == 22, e);
        // What is mounted by that name goes by it, and what it stands on stays.
        if over(&seen) {
            let r = unsafe { mount(cs("none").as_ptr(), cs(&seen).as_ptr(), cs("none").as_ptr(), MS_REMOUNT_BIND | 8, std::ptr::null()) };
            let r = (read(&seen, "f"), r, um_err(&seen), read(&m, "t"), info(&m).is_some());
            t.check("mo_umount_on_shown", r.0 == "over" && r.1 == 0 && r.2 == 0 && r.3 == "T" && r.4, &r);
            let e = um_err(&seen);
            t.check("mo_umount_on_shown_again", e == 22 && read(&m, "t") == "T", e);
        } else { println!("mo_umount_on_shown: SKIP (no overlay)"); }
        let r = (um_err(&a), um_err(&m), info(&m), read(&m, "t"));
        t.check("mo_umount_shown_after", r.0 == 0 && r.1 == 0 && r.2.is_none() && r.3 == "error 2", &r);
    } else { t.check("mo_umount_shown", false, "mount"); }
    um_all();
    // The same for a file system with a place of its own in the kernel's table.
    if mnt(&["-o", "bind", &b, &a]).0 == 0 && over(&m) {
        let lazy = |p: &str| if unsafe { umount2(cs(p).as_ptr(), 2) } == 0 { 0 } else { errno_of(std::io::Error::last_os_error()) };
        // (Linux shows it there only when it was mounted before the bind.)
        um(&a);
        let again = mnt(&["-o", "bind", &b, &a]).0;
        let r = (again, um_err(&seen), lazy(&seen), read(&m, "f"));
        t.check("mo_umount_shown_fs", r.0 == 0 && r.1 == 22 && r.2 == 22 && r.3 == "over", &r);
        let r = unsafe { mount(cs("none").as_ptr(), cs(&seen).as_ptr(), cs("none").as_ptr(), MS_REMOUNT_BIND | 1, std::ptr::null()) };
        t.check("mo_remount_shown_fs", r != 0 && has(&m, &["rw"], &["ro"]), (r, info(&m)));
        let r = (um_err(&m), read(&m, "f"), over(&seen), read(&seen, "f"), um_err(&seen), um_err(&seen), um_err(&a));
        t.check("mo_umount_own_name", (r.0, &r.1[..], r.2, &r.3[..], r.4, r.5, r.6) == (0, "error 2", true, "over", 0, 22, 0), &r);
    } else { println!("mo_umount_shown_fs: SKIP (no overlay)"); }
    um_all();
    // By the descriptor of its root.
    if tmpfs(&a) {
        // (Not by `custom_flags`, which leaves O_PATH out on some C libraries.)
        let f = match unsafe { openat(-100, cs(&a).as_ptr(), O_PATH | 0o2000000, 0) } { fd if fd >= 0 => Ok(unsafe { fs::File::from_raw_fd(fd) }), _ => Err(()) };
        let r = f.as_ref().map_or(-1, |f| if unsafe { umount2(cs(&format!("/proc/self/fd/{}", f.as_raw_fd())).as_ptr(), 2) } == 0 { 0 } else { errno_of(std::io::Error::last_os_error()) });
        t.check("mo_umount_by_fd", r == 0 && info(&a).is_none() && read(&a, "f") == "below", (r, info(&a), read(&a, "f")));
    }
    um_all();
    umount_other_ns(t, &a);

    // Two at once, of a file system on a tmpfs: whatever each of them gets, the tmpfs is there and works, or it is gone.
    let (mut bad, mut some, mut rounds) = (Vec::new(), 0, 0);
    for i in 0..300 {
        if !(tmpfs(&a) && over(&a)) { break; }
        rounds += 1;
        let start = std::sync::Barrier::new(2);
        let one = || { start.wait(); if i % 3 == 2 { if unsafe { umount2(cs(&a).as_ptr(), 2) } == 0 { 0 } else { errno_of(std::io::Error::last_os_error()) } } else { um_err(&a) } };
        let r = std::thread::scope(|s| { let x = s.spawn(one); let y = one(); (x.join().unwrap_or(-1), y) });
        let there = info(&a).is_some();
        let now = (read(&a, "t"), read(&a, "f"));
        // (Each may be what makes the mount busy for the other: then nothing has changed.)
        let good = if r == (16, 16) { there && now.1 == "over" } else if there { now.0 == "T" && now.1 == "error 2" } else { now.0 == "error 2" && now.1 == "below" };
        some += (r.0 == 0 || r.1 == 0) as i32;
        if !good || [r.0, r.1].iter().any(|e| ![0, 16, 22].contains(e)) { bad.push((i, r, there, now)); }
        for _ in 0..4 { if !um(&a) { break; } }
        if info(&a).is_some() { bad.push((i, r, true, (String::new(), String::new()))); break; }
    }
    // A file system is mounted on a tmpfs while that is unmounted: no mount is lost, and each can be unmounted.
    let (mut lost, mut done) = (Vec::new(), 0);
    for i in 0..if rounds == 0 { 0 } else { 300 } {
        if !tmpfs(&a) { break; }
        done += 1;
        let start = std::sync::Barrier::new(2);
        let r = std::thread::scope(|s| {
            let x = s.spawn(|| { start.wait(); over(&a) });
            start.wait();
            let y = um_err(&a);
            (x.join().unwrap_or(false), y)
        });
        let want = 1 + r.0 as i32 - (r.1 == 0) as i32;
        let mut got = 0;
        while got < 4 && um(&a) { got += 1; }
        let end = read(&a, "f");
        if got != want || end != "below" || ![0, 16, 22].contains(&r.1) { lost.push((i, r, want, got, end)); if lost.len() > 3 { break; } }
    }
    if rounds != 0 { t.check("mo_umount_while_mounting", done == 300 && lost.is_empty(), (done, &lost)); }
    if rounds == 0 { println!("mo_umount_two: SKIP (no overlay)"); } else {
        bad.truncate(4);
        t.check("mo_umount_two", bad.is_empty() && some > 0 && rounds == 300, (rounds, some, &bad));
    }
    um_all();
    for p in [&a, &b, &l] { let _ = fs::remove_file(format!("{p}/f")); }
}
/// The same number on every architecture.
const O_PATH: c_int = 0o10000000;
/// fspick(2), the same number on every architecture.
const SYS_FSPICK: c_long = 433;

/// What a task in another mount namespace has mounted is not mounted here, by whatever name it is reached.
fn umount_other_ns(t: &mut T, a: &str) {
    let (up, go) = (format!("{BASE}/up"), format!("{BASE}/go"));
    let wait = |p: &str| (0..1000).any(|_| { let e = fs::metadata(p).is_ok(); if !e { std::thread::sleep(std::time::Duration::from_millis(10)); } e });
    let file = format!("{a}/t");
    let pid = unsafe { fork() };
    if pid == 0 {
        let ok = unsafe { unshare(0x20000) } == 0 && mnt(&["--make-rprivate", "/"]).0 == 0
            && mnt(&["-t", "tmpfs", "none", a]).0 == 0 && fs::write(&file, "T").is_ok() && fs::write(&up, "").is_ok();
        if !ok { unsafe { _exit(9) } }
        let r = wait(&go) && fs::read_to_string(&file).is_ok_and(|s| s == "T") && info(a).is_some();
        unsafe { _exit(!r as c_int) }
    }
    let r = if wait(&up) { (um_err(&format!("/proc/{pid}/root{a}")), info(a)) } else { (-1, None) };
    let _ = fs::write(&go, "");
    let mut st = -1;
    if pid > 0 { unsafe { waitpid(pid, &mut st, 0); } }
    t.check("mo_umount_other_ns", r.0 == 22 && r.1.is_none() && st == 0, (r, st));
    for p in [&up, &go] { let _ = fs::remove_file(p); }
}

/// A directory somebody stands in is busy in the mount it is on, not in one that was made over it later. `args`: what to mount on `at`.
fn cwd_below(at: &str, args: &[&str]) -> [i32; 4] {
    let cd = |p: &str| std::env::set_current_dir(p).map_or_else(errno_of, |_| 0);
    let before = cd(at);
    let m = mnt(args).0;
    let below = um_err(at);
    let m2 = mnt(args).0;
    let inside = cd(at);
    let busy = um_err(at);
    cd("/");
    let last = um_err(at);
    [before + m + m2 + inside, below, busy, last]
}

/// What keeps a mount busy: a cwd in it and not one below it, a mapping of a file that was opened through it.
fn busy(t: &mut T) {
    let (a, b) = (d("a"), d("b"));
    let r = [cwd_below(&b, &["-t", "tmpfs", "none", &b]), cwd_below(&b, &["--bind", &a, &b])];
    t.check("mo_cwd_below_mount_not_busy", r == [[0, 0, 16, 0]; 2], r);
    um_all();
    let _ = fs::write(format!("{a}/map"), [1u8; 4096]);
    let mut got = Vec::new();
    // shared and writable, shared and read-only, private
    for (prot, flags) in [(3, 1), (1, 1), (1, 2)] {
        if mnt(&["--bind", &a, &b]).0 != 0 { break; }
        let f = fs::OpenOptions::new().read(true).write(prot == 3).open(format!("{b}/map"));
        let p = f.as_ref().map_or(-1isize as *mut c_void, |f| unsafe { mmap(std::ptr::null_mut(), 4096, prot, flags, f.as_raw_fd(), 0) });
        drop(f);
        let ro = if remount_bind(&b, 1) == 0 { 0 } else { errno_of(std::io::Error::last_os_error()) };
        let mapped = um_err(&b);
        if p as isize != -1 { unsafe { munmap(p, 4096) }; }
        got.push((p as isize != -1, ro, mapped, um_err(&b)));
        um_all();
    }
    t.check("mo_mapped_file_keeps_mount_busy", got == [(true, 16, 16, 0), (true, 0, 16, 0), (true, 0, 16, 0)], got);
    // A running program holds the mount it was started through.
    let copied = fs::copy("/proc/self/exe", format!("{a}/prog")).and_then(|_| fs::set_permissions(format!("{a}/prog"), fs::Permissions::from_mode(0o755)));
    let m = mnt(&["--bind", &a, &b]).0;
    let mut r = (copied.is_ok(), m, -1, false);
    if let Ok(mut c) = Command::new(format!("{b}/prog")).arg("child-wait").stdin(std::process::Stdio::piped()).stdout(std::process::Stdio::piped()).spawn() {
        // Its answer: the program runs.
        let mut b1 = [0u8; 1];
        r.3 = c.stdout.take().is_some_and(|mut o| std::io::Read::read_exact(&mut o, &mut b1).is_ok());
        r.2 = um_err(&b);
        drop(c.stdin.take());
        let _ = c.wait();
    }
    let last = um_err(&b);
    t.check("mo_program_keeps_mount_busy", r == (true, 0, 16, true) && last == 0, (r, last));
    um_all();
    // In the copy of the mounts that a new mount namespace gets it is the same as before: standing below, then inside.
    let _ = std::env::set_current_dir(&b);
    let m = mnt(&["--bind", &a, &b]).0;
    let r = ["below", "inside"].map(|w| Command::new("/proc/self/exe").args(["child-copied", &b, w]).status().ok().and_then(|s| s.code()));
    let _ = std::env::set_current_dir("/");
    t.check("mo_cwd_below_copied_mount", m == 0 && r == [Some(0); 2], (m, r));
    um_all();
    // The same file mapped from its own place does not hold the bind mount.
    let f = fs::File::open(format!("{a}/map"));
    let m = mnt(&["--bind", &a, &b]).0;
    let p = f.as_ref().map_or(-1isize as *mut c_void, |f| unsafe { mmap(std::ptr::null_mut(), 4096, 1, 1, f.as_raw_fd(), 0) });
    let r = um_err(&b);
    if p as isize != -1 { unsafe { munmap(p, 4096) }; }
    t.check("mo_mapped_elsewhere_not_busy", m == 0 && p as isize != -1 && r == 0, (m, r));
}

/// `/sbin/mount.<type>`: called with the documented arguments, its exit code is mount's, and -i leaves it alone.
fn helper(t: &mut T) {
    let (a, log) = (d("a"), d("log"));
    if fs::metadata(HELPER).is_ok() { println!("mo_helper: SKIP ({HELPER} exists)"); return; }
    if fs::write(HELPER, format!("#!/bin/sh\necho \"$@\" > {log}\nexit 7\n")).is_err() { println!("mo_helper: SKIP (/sbin is not writable)"); return; }
    let _ = fs::set_permissions(HELPER, fs::Permissions::from_mode(0o755));
    let args = || fs::read_to_string(&log).unwrap_or_default().trim().to_string();
    let r = mnt(&["-t", "mopttest", "-o", "vers=4,nosuid,noauto,ro", "srv:/x", &a]);
    t.check("mo_helper_args", args() == format!("srv:/x {a} -o ro,nosuid,vers=4"), args());
    t.check("mo_helper_code", r.0 == 7, &r);
    mnt(&["-v", "-t", "mopttest.sub", "srv:/x", &a]);
    t.check("mo_helper_subtype", args() == format!("srv:/x {a} -v -o rw -t mopttest.sub"), args());
    let _ = fs::remove_file(&log);
    let r = mnt(&["-i", "-t", "mopttest", "srv:/x", &a]);
    t.check("mo_helper_internal", r.0 == 32 && fs::metadata(&log).is_err(), &r);
    table(&format!("srv:/x {a} mopttest _netdev\n"));
    let r = mnt(&["-a", "-T", TABLE]);
    t.check("mo_helper_from_table", r.0 == 32 && args() == format!("srv:/x {a} -o rw,_netdev"), (&r, args()));
    let _ = fs::remove_file(HELPER);
}

/// O_CREAT | O_EXCL makes the name itself: a link that has it is EEXIST, wherever it leads, and nothing is made there. In a mount
/// namespace of its own, by a path, by a descriptor, and by a descriptor from the namespace before.
fn new_name_is_a_link(t: &mut T) {
    const EXCL: c_int = 0o1 | 0o100 | 0o200;
    for (n, dir) in [("tmp", d("excl")), ("home", "/home/mo-excl".to_string())] {
        let _ = fs::remove_dir_all(&dir);
        let ln = |to: &str, name: &str| std::os::unix::fs::symlink(to, format!("{dir}/{name}")).is_ok();
        let ok = fs::create_dir(&dir).is_ok() && fs::write(format!("{dir}/there"), "text").is_ok()
            && ln("missing", "nowhere") && ln("there", "to-file") && ln(&format!("{dir}/missing"), "nowhere-abs");
        let Ok(before) = fs::File::open(&dir) else { t.check(&format!("mo_excl_link_{n}"), false, "no directory"); continue };
        let r = in_child(|| {
            if en(unsafe { unshare(0x20000) }) != 0 { return 100; }
            let Ok(now) = fs::File::open(&dir) else { return 101 };
            for (i, l) in ["nowhere", "to-file", "nowhere-abs"].into_iter().enumerate() {
                for (j, (at, p)) in [(-100, format!("{dir}/{l}")), (now.as_raw_fd(), l.into()), (before.as_raw_fd(), l.into())].into_iter().enumerate() {
                    if en(unsafe { openat(at, cs(&p).as_ptr(), EXCL, 0o600) }) != 17 { return (1 + i * 3 + j) as i32; }
                    if fs::symlink_metadata(format!("{dir}/missing")).is_ok() { return (11 + i * 3 + j) as i32; }
                }
            }
            // Without O_EXCL the link is followed, and a name that is free is made.
            if en(unsafe { openat(-100, cs(&format!("{dir}/free")).as_ptr(), EXCL, 0o600) }) != 0 { return 21; }
            if en(unsafe { openat(-100, cs(&format!("{dir}/nowhere")).as_ptr(), 0o101, 0o600) }) != 0 { return 22; }
            fs::symlink_metadata(format!("{dir}/missing")).is_err() as i32 * 23
        });
        t.check(&format!("mo_excl_link_{n}"), ok && r == 0, (ok, r));
        let _ = fs::remove_dir_all(&dir);
    }
}

/// What the daemon of [`own_fuse`] and the test tell each other: LOOKUPs it got, a DESTROY it got, the first byte written to "w".
#[repr(C)]
struct Seen { lookups: AtomicI32, destroyed: AtomicI32, wrote: AtomicI32, said: [AtomicI32; 10] }

/// A FUSE daemon: its root (1) has the directory "d" (2) with the file "f" (3), which is this program, and the
/// file "w" (4) of 4096 bytes, which can be written and takes its time for it. `Mute`: closes and the end of the mount get no answer.
/// `Itself`: a LOOKUP of "end" in the root makes it unmount `m`, with the device open and nobody else to answer.
#[derive(Clone, Copy, PartialEq)]
enum Daemon { Mute, Itself, Good }
fn fuse_daemon(mut dev: fs::File, seen: &Seen, how: Daemon, m: &str) {
    use std::io::{Read, Write};
    let me = fs::read("/proc/self/exe").unwrap_or_default();
    let mut rq = vec![0u8; 70000];
    fn p32(b: &mut [u8], at: usize, v: u32) { b[at..at + 4].copy_from_slice(&v.to_le_bytes()); }
    fn p64(b: &mut [u8], at: usize, v: u64) { b[at..at + 8].copy_from_slice(&v.to_le_bytes()); }
    let attr = |b: &mut [u8], n: u64| {
        p64(b, 0, n);
        if n == 3 { p64(b, 8, me.len() as u64); p64(b, 16, me.len().div_ceil(512) as u64); }
        if n == 4 { p64(b, 8, 4096); p64(b, 16, 8); }
        p32(b, 60, match n { 3 => 0o100755, 4 => 0o100644, _ => 0o040755 });
        p32(b, 64, 1);
        p32(b, 80, 4096);
    };
    loop {
        let n = match dev.read(&mut rq) { Ok(n) if n >= 40 => n, Err(e) if e.raw_os_error() == Some(4) => continue, _ => return };
        let u32at = |at: usize| u32::from_le_bytes(rq[at..at + 4].try_into().unwrap());
        let u64at = |at: usize| u64::from_le_bytes(rq[at..at + 8].try_into().unwrap());
        let (op, node) = (u32at(4), u64at(16));
        let mut b = Vec::new();
        let mut err = 0i32;
        match op {
            2 | 36 | 42 => continue, // FORGET, INTERRUPT, BATCH_FORGET: no answer
            26 => { b.resize(64, 0); p32(&mut b, 0, 7); p32(&mut b, 4, 31); p32(&mut b, 8, 65536); p32(&mut b, 20, 65536); }
            1 => {
                seen.lookups.fetch_add(1, SeqCst);
                let to = match (node, &rq[40..n]) { (1, b"d\0") => 2, (2, b"f\0") => 3, (2, b"w\0") => 4, _ => 0 };
                if to == 0 { err = -2; } else { b.resize(128, 0); p64(&mut b, 0, to); attr(&mut b[40..], to); }
            }
            3 => { b.resize(104, 0); attr(&mut b[16..], node); }
            14 | 27 => { b.resize(16, 0); p64(&mut b, 0, 1); }
            15 => {
                let from = (u64at(48) as usize).min(me.len());
                b.extend_from_slice(&me[from..(from + u32at(56) as usize).min(me.len())]);
            }
            17 => { b.resize(80, 0); p32(&mut b, 40, 4096); p32(&mut b, 44, 255); }
            16 => {
                std::thread::sleep(std::time::Duration::from_millis(300));
                if n > 80 && u64at(48) == 0 { seen.wrote.store(rq[80] as i32, SeqCst); }
                b.resize(8, 0);
                p32(&mut b, 0, u32at(56));
            }
            38 => seen.destroyed.store(1, SeqCst),
            18 | 25 | 28 | 29 => {}
            _ => err = -38,
        }
        if how == Daemon::Mute && matches!(op, 18 | 38) { continue; }
        let mut out = vec![0u8; 16];
        p32(&mut out, 0, (16 + b.len()) as u32);
        p32(&mut out, 4, err as u32);
        out[8..16].copy_from_slice(&rq[8..16]);
        out.extend_from_slice(&b);
        let _ = dev.write(&out);
        if how == Daemon::Itself && op == 1 && node == 1 && &rq[40..n] == b"end\0" {
            // (EBUSY while the call that asked is on its way out.)
            let mut e = 16;
            for _ in 0..500 {
                e = en(unsafe { umount2(cs(m).as_ptr(), 0) });
                if e != 16 { break; }
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            seen.said[0].store(e, SeqCst);
        }
    }
}

/// The end of a plain `fuse` mount, in the initial mount namespace or (`own`) one of its own: as on Linux what was written is with the
/// daemon when umount returns, and nothing else is waited for. So neither a daemon that no longer answers holds it up, nor one that
/// has a single thread and unmounts itself.
fn fuse_ends(t: &mut T, own: bool) {
    let n = |s: &str| format!("mo_fuse_end_{}{s}", if own { "own_" } else { "" });
    let m = d("fuse3");
    let _ = fs::create_dir(&m);
    unsafe { mknod(c"/dev/fuse".as_ptr(), 0o020666, (10 << 8) | 229) };
    if fs::File::open("/dev/fuse").is_err() { println!("{}: SKIP (no FUSE)", n("mute")); return; }
    let p = unsafe { mmap(std::ptr::null_mut(), 4096, 3, 0x21, -1, 0) };
    if p as isize == -1 { t.check(&n("mute"), false, "mmap"); return; }
    let seen = unsafe { &*(p as *const Seen) };
    // Did the child end by itself in 20 s, and how?
    let ends = |pid: c_int| {
        let mut st = -1;
        for _ in 0..2000 {
            if unsafe { waitpid(pid, &mut st, 1) } == pid { return Some(st); }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        None
    };
    for how in [Daemon::Mute, Daemon::Itself] {
        for s in seen.said.iter().chain([&seen.wrote]) { s.store(-1, SeqCst); }
        seen.destroyed.store(0, SeqCst);
        let r = in_child(|| {
            let null = std::ptr::null;
            if own && (en(unsafe { unshare(0x20000) }) != 0 || en(unsafe { mount(null(), c"/".as_ptr(), null(), 0x44000, std::ptr::null()) }) != 0) { return 2; }
            let Ok(dev) = fs::OpenOptions::new().read(true).write(true).open("/dev/fuse") else { return 3 };
            let opts = cs(&format!("fd={},rootmode=40000,user_id=0,group_id=0", dev.as_raw_fd()));
            if en(unsafe { mount(c"motest".as_ptr(), cs(&m).as_ptr(), c"fuse.motest".as_ptr(), 0, opts.as_ptr().cast()) }) != 0 { return 4; }
            let pid = unsafe { fork() };
            if pid == 0 { fuse_daemon(dev, seen, how, &m); unsafe { _exit(0) } }
            drop(dev);
            let r = if how == Daemon::Mute { (|| {
                let Ok(f) = fs::OpenOptions::new().read(true).write(true).open(format!("{m}/d/w")) else { return 5 };
                let w = unsafe { mmap(std::ptr::null_mut(), 4096, 3, 1, f.as_raw_fd(), 0) }; // shared: written later
                if w as isize == -1 { return 6; }
                unsafe { (w as *mut u8).write_volatile(b'W'); munmap(w, 4096); }
                drop(f);
                let c = unsafe { fork() };
                if c == 0 {
                    let e = en(unsafe { umount2(cs(&m).as_ptr(), 0) });
                    seen.said[1].store(seen.wrote.load(SeqCst), SeqCst);
                    seen.said[0].store(e, SeqCst);
                    unsafe { _exit(0) }
                }
                if ends(c).is_some() { return 0; }
                unsafe { kill(pid, 9); kill(c, 9); }
                ends(c);
                7
            })() } else {
                let _ = fs::metadata(format!("{m}/end"));
                0
            };
            // The daemon reads ENODEV and ends.
            let left = ends(pid).is_none();
            if left { unsafe { kill(pid, 9); } ends(pid); }
            if left && r == 0 { 8 } else { r }
        });
        let (e, wrote, told) = (seen.said[0].load(SeqCst), seen.said[1].load(SeqCst), seen.destroyed.load(SeqCst));
        let mute = how == Daemon::Mute;
        t.check(&n(if mute { "mute" } else { "itself" }), r == 0 && e == 0 && told == 0 && (!mute || wrote == b'W' as i32), (r, e, told, wrote));
        if !own { unsafe { umount2(cs(&m).as_ptr(), 2); } }
    }
    unsafe { munmap(p, 4096) };
    let _ = fs::remove_dir(&m);
}

/// A FUSE file system that a mount namespace of its own mounts, with `user` also in a user namespace of its own: its server is asked
/// for each name once, a remount changes the file system and not the one mount, the server is told nothing of the umount (as on Linux: DESTROY is for `fuseblk`),
/// and the link to a running program is shut for somebody else.
fn own_fuse(t: &mut T, user: bool) {
    let n = |s: &str| format!("mo_fuse_{}{s}", if user { "user_" } else { "" });
    let (m, b) = (d("fuse"), d("fuse2"));
    let _ = (fs::create_dir(&m), fs::create_dir(&b));
    unsafe { mknod(c"/dev/fuse".as_ptr(), 0o020666, (10 << 8) | 229) };
    if fs::File::open("/dev/fuse").is_err() { println!("{}: SKIP (no FUSE)", n("mount")); return; }
    let p = unsafe { mmap(std::ptr::null_mut(), 4096, 3, 0x21, -1, 0) };
    if p as isize == -1 { t.check(&n("mount"), false, "mmap"); return; }
    let seen = unsafe { &*(p as *const Seen) };
    for s in &seen.said { s.store(-1, SeqCst); }
    let r = in_child(|| {
        if user {
            if en(unsafe { unshare(0x10000000) }) != 0 { return 100; }
            if fs::write("/proc/self/uid_map", "0 0 1").is_err() || fs::write("/proc/self/setgroups", "deny").is_err() || fs::write("/proc/self/gid_map", "0 0 1").is_err() { return 1; }
        }
        let null = std::ptr::null;
        if en(unsafe { unshare(0x20000) }) != 0 || en(unsafe { mount(null(), c"/".as_ptr(), null(), 0x44000, std::ptr::null()) }) != 0 { return 2; }
        let Ok(dev) = fs::OpenOptions::new().read(true).write(true).open("/dev/fuse") else { return 3 };
        let opts = cs(&format!("fd={},rootmode=40000,user_id=0,group_id=0", dev.as_raw_fd()));
        if en(unsafe { mount(c"motest".as_ptr(), cs(&m).as_ptr(), c"fuse.motest".as_ptr(), 0, opts.as_ptr().cast()) }) != 0 { return 4; }
        let pid = unsafe { fork() };
        if pid == 0 { fuse_daemon(dev, seen, Daemon::Good, &m); unsafe { _exit(0) } }
        drop(dev);
        let file = format!("{m}/d/f");
        let say = |i: usize, v: i32| seen.said[i].store(v, SeqCst);
        let r = (|| {
            if fs::metadata(&file).is_err() { return 5; }
            let had = seen.lookups.load(SeqCst);
            if fs::metadata(&file).is_err() { return 6; }
            say(0, seen.lookups.load(SeqCst) - had);
            if !user { say(1, Command::new(&file).arg("exe-other").status().map_or_else(|e| -errno_of(e), |s| s.code().unwrap_or(-1))); }
            // The second mount shows whether the file system is read-only.
            if en(unsafe { mount(cs(&m).as_ptr(), cs(&b).as_ptr(), null(), 4096, std::ptr::null()) }) != 0 { return 7; }
            let write = || fs::OpenOptions::new().write(true).open(format!("{b}/d/f")).err().map_or(0, errno_of);
            let remount = |fl: c_ulong| en(unsafe { mount(null(), cs(&m).as_ptr(), null(), 32 | fl, std::ptr::null()) });
            say(2, remount(1) * 1000 + write());
            say(3, remount(0) * 1000 + write());
            let pick = |how: &str| unsafe {
                let fd = syscall(433, -100 as c_long, cs(&m).as_ptr(), 0 as c_long) as c_int;
                if fd < 0 { return en(fd); }
                let mut r = en(syscall(431, fd as c_long, 0 as c_long, cs(how).as_ptr(), 0 as c_long, 0 as c_long) as c_int);
                if r == 0 { r = en(syscall(431, fd as c_long, 7 as c_long, 0 as c_long, 0 as c_long, 0 as c_long) as c_int); }
                close(fd);
                r
            };
            say(4, pick("ro") * 1000 + write());
            say(5, pick("rw") * 1000 + write());
            if !um(&b) { return 8; }
            // (Not the last one, that was the bind.)
            say(6, fs::metadata(&file).is_ok() as i32);
            if !um(&m) { return 9; }
            // Its device says ENODEV now, and it ends; what it was told before is counted then.
            for _ in 0..1000 {
                if unsafe { waitpid(pid, std::ptr::null_mut(), 1) } == pid { say(7, seen.destroyed.load(SeqCst)); return 0; }
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            10
        })();
        if r != 0 { unsafe { kill(pid, 9); waitpid(pid, std::ptr::null_mut(), 0); } }
        r
    });
    if user && r == 100 { println!("{}: SKIP (no user namespaces)", n("mount")); } else {
        let s = |i: usize| seen.said[i].load(SeqCst);
        t.check(&n("mount"), r == 0, r);
        t.check(&n("one_lookup"), s(0) == 2, s(0));
        if !user { t.check(&n("exe_link_other"), s(1) == 13, s(1)); }
        t.check(&n("remount"), s(2) == 30 && s(3) == 0, (s(2), s(3)));
        t.check(&n("reconfigure"), s(4) == 30 && s(5) == 0, (s(4), s(5)));
        t.check(&n("umount_ends"), s(6) == 1 && s(7) == 0, (s(6), s(7)));
    }
    unsafe { munmap(p, 4096) };
    let _ = (fs::remove_dir(&m), fs::remove_dir(&b));
}

fn main() {
    match std::env::args().nth(1).as_deref() {
        Some("child") => exit(42),
        // Somebody else at the link of this program, which is on a mount of root's: the errno.
        Some("exe-other") => {
            if unsafe { setgroups(0, std::ptr::null()) != 0 || setgid(1000) != 0 || setuid(1000) != 0 } { exit(100); }
            exit(fs::File::open("/proc/self/exe").err().map_or(0, errno_of));
        }
        Some("euid") => exit((unsafe { geteuid() } != 0) as i32),
        _ => {}
    }
    let args: Vec<String> = std::env::args().collect();
    if args.len() == 4 && args[1] == "child-copied" { exit(child_copied(&args[2], args[3] == "inside")); }
    if args.len() == 2 && args[1] == "child-wait" {
        println!("up");
        let _ = std::io::Read::read(&mut std::io::stdin(), &mut [0u8; 1]);
        exit(0);
    }
    if args.len() == 6 && args[1] == "fresh" { exit(fresh(&args[2], &args[3], &args[4], &args[5])); }
    // As user 1000 run a copy of this program: 0 when it has the user id 0 (set-user-ID root and honoured), else 1.
    if args.len() == 3 && args[1] == "as-user" {
        if unsafe { setgroups(0, std::ptr::null()) != 0 || setgid(1000) != 0 || setuid(1000) != 0 } { exit(3); }
        exit(Command::new(&args[2]).arg("euid").status().ok().and_then(|s| s.code()).unwrap_or(4));
    }
    if args.len() == 5 && (args[1] == "volume-flags" || args[1] == "protected") {
        let mut t = T { fails: 0 };
        let f = if args[1] == "protected" { protected_volume } else { volume_flags };
        f(&mut t, &args[2], &args[3], &args[4]);
        println!("{}: {} ({} failures)", args[1], if t.fails == 0 { "PASS" } else { "FAIL" }, t.fails);
        exit((t.fails != 0) as i32);
    }
    if args.len() == 4 && args[1] == "child-ns" { exit(child_ns(&args[2], &args[3])); }
    if unsafe { geteuid() } != 0 { println!("mountopt: SKIP (not root)"); return; }
    um_all();
    // A panic ends the program at once: its mounts must not stay for the programs after it.
    let me = std::process::id();
    let said = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |i| { said(i); if std::process::id() == me { um_all(); } }));
    let _ = fs::remove_dir_all(BASE);
    for n in ["a", "b", "c", "l", "u", "w", "m"] { fs::create_dir_all(d(n)).unwrap(); }
    let mut t = T { fails: 0 };
    options(&mut t);
    let r = twice(&d("m"));
    t.check("mo_twice", r == 0, r);
    binds(&mut t);
    nested(&mut t);
    own_ro(&mut t);
    left_mount(&mut t);
    busy(&mut t);
    nosymfollow(&mut t);
    nosymfollow_second(&mut t);
    nosymfollow_attr(&mut t);
    nosymfollow_deep(&mut t);
    noatime_per_mount(&mut t);
    noexec_per_mount(&mut t);
    per_mount_more(&mut t);
    set_id(&mut t);
    nodev_of_which(&mut t);
    userns_overlay(&mut t);
    proc_dirs(&mut t);
    sockets(&mut t);
    busy_names(&mut t);
    switched(&mut t);
    opened_at_the_end(&mut t);
    detached(&mut t);
    detached_flags(&mut t);
    bind_whose(&mut t);
    by_link(&mut t);
    by_link_rights(&mut t);
    links_lead(&mut t);
    links_in_tmp(&mut t);
    links_in_tmpfs(&mut t);
    links_in_ns(&mut t);
    new_name_is_a_link(&mut t);
    own_fuse(&mut t, false);
    own_fuse(&mut t, true);
    fuse_ends(&mut t, false);
    fuse_ends(&mut t, true);
    over_bind(&mut t);
    over_bind_mapped(&mut t);
    over_bind_flags(&mut t);
    bind_remounted(&mut t);
    covered_dirs(&mut t);
    bind_identity(&mut t);
    device_numbers(&mut t);
    detached_whole(&mut t);
    detached_ends(&mut t);
    cwd_held(&mut t);
    umount_names(&mut t);
    proc_flags(&mut t);
    overlay(&mut t);
    umount_below(&mut t);
    copied_with_below(&mut t);
    covered(&mut t);
    f2fs_again(&mut t);
    all(&mut t);
    codes(&mut t);
    helper(&mut t);
    let left = um_all();
    t.check("mo_nothing_left", left.is_empty(), &left);
    let _ = fs::remove_dir_all(BASE);
    println!("mountopt: {} ({} failures)", if t.fails == 0 { "PASS" } else { "FAIL" }, t.fails);
    exit((t.fails != 0) as i32);
}
