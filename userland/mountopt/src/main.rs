//! mountopt -- the options of `mount` and `mount -a`, and the flags that end up in /proc/self/mountinfo and in force.
//!
//! Works in directories of its own below /tmp with a table of its own (`mount -T`); /etc/fstab is not touched. /home is
//! mounted a second time, holds a program for a moment and is noexec for a moment; /proc gets flags for a moment. Needs root. Prints `<case>: PASS|FAIL|SKIP`; exit status 0 = nothing failed.
use std::ffi::CString;
use std::fs;
use std::os::raw::{c_char, c_int, c_uint, c_ulong, c_void};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::process::{exit, Command};

extern "C" {
    fn mount(src: *const c_char, dst: *const c_char, ty: *const c_char, flags: c_ulong, data: *const c_void) -> c_int;
    fn umount2(dst: *const c_char, flags: c_int) -> c_int;
    fn mknod(p: *const c_char, mode: c_uint, dev: u64) -> c_int;
    fn geteuid() -> c_uint;
    fn fork() -> c_int;
    fn unshare(flags: c_int) -> c_int;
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
    fn ptsname_r(fd: c_int, buf: *mut c_char, len: usize) -> c_int;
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

/// `remount,bind,ro` at the mount point of a file system: that mount is read-only, a bind mount of it is not.
fn own_ro(t: &mut T) {
    let (a, b, l, u, w) = (d("a"), d("b"), d("l"), d("u"), d("w"));
    let r = mnt(&["-t", "overlay", "-o", &format!("lowerdir={l},upperdir={u},workdir={w}"), "overlay", &a]);
    if r.0 != 0 { println!("mo_own_ro: SKIP ({})", r.1.trim()); return; }
    let r = mnt(&["-o", "bind", &a, &b]);
    let _ = fs::write(format!("{a}/x"), "x");
    let q = remount_bind(&a, 1);
    t.check("mo_own_ro_shown", r.0 == 0 && q == 0 && has(&a, &["ro"], &["rw"]) && has(&b, &["rw"], &["ro"]), (info(&a), info(&b)));
    let e = |p: String| fs::write(p, "y").err().map(errno_of);
    let r = (e(format!("{a}/x")), e(format!("{a}/new")), fs::remove_file(format!("{a}/x")).err().map(errno_of));
    t.check("mo_own_ro_enforced", r == (Some(30), Some(30), Some(30)), r);
    t.check("mo_own_ro_reads", fs::read(format!("{a}/x")).is_ok_and(|x| x == b"x"), "read through the read-only mount");
    t.check("mo_own_ro_bind_writes", e(format!("{b}/x")).is_none(), e(format!("{b}/x")));
    t.check("mo_own_ro_undone", remount_bind(&a, 0) == 0 && has(&a, &["rw"], &["ro"]) && e(format!("{a}/x")).is_none(), info(&a));
    um(&b);
    um(&a);
}

/// nosymfollow: a link on the mount is ELOOP where it would be followed; its text can be read.
fn nosymfollow(t: &mut T) {
    let (a, l, u, w) = (d("a"), d("l"), d("u"), d("w"));
    for kind in ["tmpfs", "overlay"] {
        let r = if kind == "tmpfs" { mnt(&["-t", "tmpfs", "none", &a]) } else { mnt(&["-t", "overlay", "-o", &format!("lowerdir={l},upperdir={u},workdir={w}"), "overlay", &a]) };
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
        t.check(&format!("mo_nosymfollow_{kind}_others"), r == (true, true, None), r);
        t.check(&format!("mo_nosymfollow_{kind}_undone"), remount_bind(&a, 0) == 0 && at("ld/f").is_none(), at("ld/f"));
        um(&a);
        let _ = fs::remove_dir_all(&u).and_then(|_| fs::create_dir(&u));
    }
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
    0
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
            let r = fs::OpenOptions::new().read(true).write(true).custom_flags(0o400).open(me(&s)).err().map(errno_of);
            t.check("mo_proc_fd_tty", r.is_none(), r);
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
    t.check("mo_proc_restored", has("/proc", &[], &["nodev"]) || before.contains("nodev"), (before, info("/proc")));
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
    // The same file by both mounts of the volume: noexec is only on this one.
    let (ph, pa) = ("/home/.mountopt-prog", format!("{a}/.mountopt-prog"));
    if put_prog(ph) == 0 {
        t.check("mo_f2fs_second_mmap", map_in(&pa) == 1, map_in(&pa));
        if !has("/home", &["noexec"], &[]) {
            t.check("mo_f2fs_first_free", map_in(ph) == 0 && run(ph) == 42, (map_in(ph), run(ph)));
            // And the other way round.
            um(&a);
            let r = (mnt(&["-t", "f2fs", &dev, &a]).0, unsafe { mount(cs("none").as_ptr(), cs("/home").as_ptr(), cs("none").as_ptr(), MS_REMOUNT_BIND | 8, std::ptr::null()) });
            t.check("mo_f2fs_first_noexec", r == (0, 0) && map_in(ph) == 1 && run(ph) == -13, (r, map_in(ph), run(ph)));
            t.check("mo_f2fs_second_free", map_in(&pa) == 0 && run(&pa) == 42, (map_in(&pa), run(&pa)));
            let r = unsafe { mount(cs("none").as_ptr(), cs("/home").as_ptr(), cs("none").as_ptr(), MS_REMOUNT_BIND, std::ptr::null()) };
            t.check("mo_f2fs_home_restored", r == 0 && !has("/home", &["noexec"], &[]), info("/home"));
        }
    } else { println!("mo_f2fs_second_mmap: SKIP (/home is not writable)"); }
    let _ = fs::remove_file(ph);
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
    let args: Vec<String> = std::env::args().collect();
    if args.len() == 4 && args[1] == "child-ns" { exit(child_ns(&args[2], &args[3])); }
    if unsafe { geteuid() } != 0 { println!("mountopt: SKIP (not root)"); return; }
    um_all();
    let _ = fs::remove_dir_all(BASE);
    for n in ["a", "b", "c", "l", "u", "w", "m"] { fs::create_dir_all(d(n)).unwrap(); }
    let mut t = T { fails: 0 };
    options(&mut t);
    binds(&mut t);
    nested(&mut t);
    own_ro(&mut t);
    nosymfollow(&mut t);
    nosymfollow_second(&mut t);
    noatime_per_mount(&mut t);
    noexec_per_mount(&mut t);
    proc_dirs(&mut t);
    proc_flags(&mut t);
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
