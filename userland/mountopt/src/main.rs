//! mountopt -- the options of `mount` and `mount -a`, and the flags that end up in /proc/self/mountinfo and in force.
//!
//! Works in directories of its own below /tmp with a table of its own (`mount -T`); /etc/fstab is not touched. /home is
//! mounted a second time and never changed. Needs root. Prints `<case>: PASS|FAIL|SKIP`; exit status 0 = nothing failed.
use std::ffi::CString;
use std::fs;
use std::os::raw::{c_char, c_int, c_uint, c_ulong, c_void};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::process::{exit, Command};

extern "C" {
    fn mount(src: *const c_char, dst: *const c_char, ty: *const c_char, flags: c_ulong, data: *const c_void) -> c_int;
    fn umount2(dst: *const c_char, flags: c_int) -> c_int;
    fn mknod(p: *const c_char, mode: c_uint, dev: u64) -> c_int;
    fn geteuid() -> c_uint;
}
const BASE: &str = "/tmp/mountopt";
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
/// Everything mounted below the work directory, deepest first.
fn um_all() {
    for _ in 0..4 {
        let t = fs::read_to_string("/proc/self/mountinfo").unwrap_or_default();
        let mut v: Vec<String> = t.lines().filter_map(|l| l.split(' ').nth(4)).filter(|m| m.starts_with(BASE)).map(String::from).collect();
        if v.is_empty() { return; }
        v.sort_by_key(|m| std::cmp::Reverse(m.len()));
        for m in v { unsafe { umount2(cs(&m).as_ptr(), 2); } }
    }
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

/// The home volume a second time: a further mount of a mounted f2fs volume has flags of its own.
fn f2fs_again(t: &mut T) {
    let dev = fs::read_to_string("/proc/self/mountinfo").unwrap_or_default().lines()
        .find(|l| l.split(' ').nth(4) == Some("/home") && l.contains(" - f2fs ")).and_then(|l| l.split(" - f2fs ").nth(1)).and_then(|r| r.split(' ').next()).map(String::from);
    let Some(dev) = dev else { println!("mo_f2fs: SKIP (/home is not an f2fs volume)"); return };
    let (a, home) = (d("a"), info("/home"));
    let r = mnt(&["-t", "f2fs", "-o", "nodev,noexec,nosuid", &dev, &a]);
    t.check("mo_f2fs_second_flags", r.0 == 0 && has(&a, &["nosuid", "nodev", "noexec"], &[]) && info("/home") == home, (&r, info(&a), info("/home")));
    t.check("mo_f2fs_second_noexec", run_in(&a) == -13, run_in(&a));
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
}

fn codes(t: &mut T) {
    let (a, b) = (d("a"), d("b"));
    let none = "/dev/mountopt-none";
    let mut code = |name: &str, tab: String, want: i32| { table(&tab); let r = mnt(&["-a", "-T", TABLE]); t.check(name, r.0 == want, &r); um_all(); };
    code("mo_code_all_failed", format!("{none} {a} f2fs defaults\n"), 32);
    code("mo_code_some_ok", format!("{none} {a} f2fs defaults\nnone {b} tmpfs defaults\n"), 64);
    code("mo_code_nofail", format!("{none} {a} f2fs nofail\n"), 0);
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

fn main() {
    if std::env::args().nth(1).as_deref() == Some("child") { exit(42); }
    if unsafe { geteuid() } != 0 { println!("mountopt: SKIP (not root)"); return; }
    um_all();
    let _ = fs::remove_dir_all(BASE);
    for n in ["a", "b", "c", "l", "u", "w", "m"] { fs::create_dir_all(d(n)).unwrap(); }
    let mut t = T { fails: 0 };
    options(&mut t);
    binds(&mut t);
    overlay(&mut t);
    f2fs_again(&mut t);
    all(&mut t);
    codes(&mut t);
    helper(&mut t);
    um_all();
    let _ = fs::remove_dir_all(BASE);
    println!("mountopt: {} ({} failures)", if t.fails == 0 { "PASS" } else { "FAIL" }, t.fails);
    exit((t.fails != 0) as i32);
}
