//! `oomtest mntgrow user|ns|host|perm|mid|caches|race|names|f2fs` (lane mountgrow): the tables behind mounts and fanotify permission events grow while the kernel
//! refuses every heap block above 32 KiB (boot knob `kmem.failinj=1`, `size 32769`), as it does when memory is fragmented. A mount
//! then succeeds or is ENOMEM and leaves nothing behind; an umount always succeeds.
//!
//! * `user`: uid 1000, root only in its own user and mount namespace, mounts until it is refused
//! * `ns`:   a mount namespace: binds, a recursive bind, tmpfs, open_tree, a copy of the namespace; what was refused works with memory
//! * `host`: the initial namespace: tmpfs, devpts and self binds, and a namespace copied from it
//! * `perm`: 700 openers wait for the answer of a fanotify group; one whose event has no place is refused at once (EPERM, as on Linux)
//! * `mid`:  memory runs out in the middle of a namespace copy, a recursive bind and an open_tree, at every place one after the other
//! * `caches`: memory runs out at every block above one page that a new overlay and tmpfs mount takes, one after the other
//! * `race`: processes mount and unmount at once, some of them each other's mounts: no mount loses its place in the table to another one
//! * `names`: two processes mount on one name while two unmount it: every mount can be unmounted in the end
//! * `f2fs [MNT]`: the same as `caches` and the same race for the f2fs volume mounted at MNT (/home), which is mounted again afterwards

use std::ffi::{c_char, c_long, c_void, CString};
use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
use std::time::{Duration, Instant};

extern "C" {
    fn open(path: *const c_char, flags: i32, mode: u32) -> i32;
    fn read(fd: i32, buf: *mut u8, n: usize) -> isize;
    fn write(fd: i32, buf: *const u8, n: usize) -> isize;
    fn lseek(fd: i32, off: i64, wh: i32) -> i64;
    fn close(fd: i32) -> i32;
    fn pipe(p: *mut i32) -> i32;
    fn fork() -> i32;
    fn waitpid(pid: i32, st: *mut i32, opt: i32) -> i32;
    fn _exit(code: i32) -> !;
    fn mount(src: *const c_char, tgt: *const c_char, fs: *const c_char, flags: u64, data: *const c_void) -> i32;
    fn umount2(tgt: *const c_char, fl: i32) -> i32;
    fn unshare(flags: i32) -> i32;
    fn setgroups(n: usize, g: *const u32) -> i32;
    fn setgid(g: u32) -> i32;
    fn setuid(u: u32) -> i32;
    fn syscall(n: c_long, ...) -> c_long;
    fn fanotify_init(flags: u32, evflags: u32) -> i32;
    fn fanotify_mark(fd: i32, flags: u32, mask: u64, dirfd: i32, path: *const c_char) -> i32;
    fn __errno_location() -> *mut i32;
}
fn err() -> i32 { unsafe { *__errno_location() } }

const ENOMEM: i32 = 12;
const BIND: u64 = 4096;
const REC: u64 = 0x4000;
const PRIVATE: u64 = 1 << 18;
const NEWNS: i32 = 0x2_0000;
const NEWUSER: i32 = 0x1000_0000;
const DIR: &str = "/tmp/mntgrow";

/// `/proc/sys/vm/kfail`: refusals reach only the process that arms it.
#[derive(Clone, Copy)]
struct Knob(i32);
impl Knob {
    fn cmd(self, s: &str) { unsafe { lseek(self.0, 0, 0); write(self.0, s.as_ptr(), s.len()); } }
    fn arm(self) { self.cmd("size 32769\n") }
    fn off(self) { self.cmd("0\n") }
}

fn c(s: &str) -> CString { CString::new(s).unwrap() }
fn mnt(src: &CString, tgt: &CString, fs: &str, flags: u64) -> i32 {
    if unsafe { mount(src.as_ptr(), tgt.as_ptr(), c(fs).as_ptr(), flags, std::ptr::null()) } == 0 { 0 } else { err() }
}
/// Mounts below `DIR` (and its copy `DIR.r`).
fn listed() -> usize {
    std::fs::read_to_string("/proc/self/mountinfo").unwrap_or_default().lines().filter(|l| l.split(' ').nth(4).is_some_and(|m| m.starts_with(DIR))).count()
}

/// `f` for every item while large blocks are refused: 0, or ENOMEM without a trace, and then it works with memory. The refusals.
fn each(k: Knob, what: &str, n: usize, mut f: impl FnMut(usize) -> i32) -> Result<usize, String> {
    let (before, mut refused) = (listed(), 0);
    k.arm();
    for i in 0..n {
        let e = f(i);
        if e == 0 { continue; }
        k.off();
        if e != ENOMEM { return Err(format!("{what} {i}: errno {e}")); }
        refused += 1;
        let now = listed();
        if now != before + i { return Err(format!("{what} {i} was refused, but {now} mounts are listed, not {}", before + i)); }
        let e = f(i);
        if e != 0 { return Err(format!("{what} {i} with memory: errno {e}")); }
        k.arm();
    }
    k.off();
    let now = listed();
    if now != before + n { return Err(format!("{now} mounts after {n} times {what}, not {}", before + n)); }
    Ok(refused)
}

fn umounts(k: Knob, what: &str, t: &[CString]) -> Result<(), String> {
    let before = listed();
    k.arm();
    let bad = t.iter().position(|p| unsafe { umount2(p.as_ptr(), 0) } != 0).map(|i| (i, err()));
    k.off();
    if let Some((i, e)) = bad { return Err(format!("umount of {what} {i}: errno {e}")); }
    let now = listed();
    if now + t.len() != before { return Err(format!("{now} mounts after the umounts of {what}, not {}", before - t.len())); }
    Ok(())
}

/// `f` is done or refused with ENOMEM; true when it was refused. Then it must work with memory.
fn once(k: Knob, what: &str, mut f: impl FnMut() -> i32) -> Result<bool, String> {
    k.arm();
    let e = f();
    k.off();
    if e == 0 { return Ok(false); }
    if e != ENOMEM { return Err(format!("{what}: errno {e}")); }
    match f() { 0 => Ok(true), e => Err(format!("{what} with memory: errno {e}")) }
}
fn sys(r: i32) -> i32 { if r < 0 { err() } else { 0 } }

/// The knob is for root, so it is armed once, before the change of identity.
fn user(k: Knob, t: &[CString]) -> Result<String, String> {
    k.arm();
    unsafe {
        if setgroups(0, std::ptr::null()) != 0 || setgid(1000) != 0 || setuid(1000) != 0 { return Err(format!("setuid: errno {}", err())); }
    }
    let src = c(&format!("{DIR}/src"));
    if mnt(&src, &t[0], "", BIND) != 1 { return Err("uid 1000 may mount without a namespace of its own".into()); }
    if unsafe { unshare(NEWUSER | NEWNS) } != 0 { return Err(format!("unshare(NEWUSER|NEWNS) as uid 1000: errno {}", err())); }
    mnt(&c("none"), &c("/"), "", REC | PRIVATE);
    let mut said = Vec::new();
    for fs in ["", "tmpfs"] {
        let what = if fs.is_empty() { "bind" } else { fs };
        let (from, flags) = if fs.is_empty() { (&src, BIND) } else { (&c("none"), 0) };
        let mut made = 0;
        let e = loop {
            if made == t.len() { break 0; }
            let e = mnt(from, &t[made], fs, flags);
            if e != 0 { break e; }
            made += 1;
        };
        if e != 0 && e != ENOMEM || made < 100 { return Err(format!("{what} {made}: errno {e}")); }
        if listed() != made { return Err(format!("{} mounts are listed after {made} times {what}", listed())); }
        // A place that becomes free can be used again.
        if e != 0 && (unsafe { umount2(t[0].as_ptr(), 0) } != 0 || mnt(from, &t[0], fs, flags) != 0) { return Err(format!("{what} after an umount: errno {}", err())); }
        let rec = mnt(&c(DIR), &c("/tmp/mntgrow.r"), "", BIND | REC);
        if rec == 0 { unsafe { umount2(c"/tmp/mntgrow.r".as_ptr(), 2); } }
        let ns = sys(unsafe { unshare(NEWNS) });
        if ![0, ENOMEM].contains(&rec) || ![0, ENOMEM].contains(&ns) || listed() != made { return Err(format!("rbind: errno {rec}, copy: errno {ns}, {} mounts, not {made}", listed())); }
        if let Some(i) = t[..made].iter().position(|p| unsafe { umount2(p.as_ptr(), 0) } != 0) { return Err(format!("umount of {what} {i}: errno {}", err())); }
        if listed() != 0 { return Err(format!("{} times {what} are left", listed())); }
        said.push(format!("{made} times {what}, then errno {e}, rbind {rec}, copy {ns}"));
    }
    Ok(said.join("; "))
}

fn ns(k: Knob, t: &[CString]) -> Result<String, String> {
    let src = c(&format!("{DIR}/src"));
    if unsafe { unshare(NEWNS) } != 0 { return Err(format!("unshare(NEWNS): errno {}", err())); }
    mnt(&c("none"), &c("/"), "", REC | PRIVATE);
    let base = listed();
    let binds = each(k, "bind", 400, |i| mnt(&src, &t[i], "", BIND))?;
    // The recursive bind doubles the tree.
    let copy = c("/tmp/mntgrow.r");
    let rec = once(k, "rbind", || mnt(&c(DIR), &copy, "", BIND | REC))?;
    let n = std::fs::read_dir("/tmp/mntgrow.r").map(|d| d.count()).unwrap_or(0);
    if listed() < base + 800 || n == 0 { return Err(format!("the recursive bind has {} mounts", listed())); }
    if unsafe { umount2(copy.as_ptr(), 2) } != 0 { return Err(format!("umount of the rbind: errno {}", err())); }
    let tmpfs = each(k, "tmpfs", 300, |i| mnt(&c("none"), &t[400 + i], "tmpfs", 0))?;
    let tree = once(k, "open_tree", || {
        // open_tree(AT_FDCWD, DIR, OPEN_TREE_CLONE | AT_RECURSIVE)
        let fd = unsafe { syscall(428, -100i64, c(DIR).as_ptr(), 0x8001u64) } as i32;
        if fd < 0 { return err(); }
        unsafe { close(fd); }
        0
    })?;
    let before = listed();
    let ns = once(k, "unshare(NEWNS)", || sys(unsafe { unshare(NEWNS) }))?;
    if listed() != before { return Err(format!("the copy of the namespace has {} mounts, not {before}", listed())); }
    if let e @ 1.. = { k.arm(); let e = mnt(&c("none"), &c("/"), "", REC | PRIVATE); k.off(); e } { return Err(format!("propagation: errno {e}")); }
    umounts(k, "tmpfs", &t[400..700])?;
    umounts(k, "bind", &t[..400])?;
    if listed() != base { return Err(format!("{} mounts are left", listed() - base)); }
    Ok(format!("refused: {binds} of 400 binds, {tmpfs} of 300 tmpfs, rbind {rec}, open_tree {tree}, namespace copy {ns}"))
}

fn host(k: Knob, t: &[CString]) -> Result<String, String> {
    let r = (|| {
        let tmpfs = each(k, "tmpfs", 600, |i| mnt(&c("none"), &t[i], "tmpfs", if i % 2 == 0 { 8 } else { 0 }))?;
        let pts = each(k, "devpts", 540, |i| mnt(&c("none"), &t[600 + i], "devpts", 0))?;
        let own = each(k, "self bind", 1060, |i| mnt(&t[1140 + i], &t[1140 + i], "", BIND))?;
        let prop = once(k, "propagation", || mnt(&c("none"), &t[1140], "", PRIVATE))?;
        let pid = unsafe { fork() };
        if pid == 0 {
            let before = listed();
            let r = once(k, "unshare(NEWNS)", || sys(unsafe { unshare(NEWNS) }));
            let code = match r { Ok(_) if listed() == before => 0, Ok(_) => { println!("  the copy has {} mounts, not {before}", listed()); 2 } Err(e) => { println!("{e}"); 1 } };
            unsafe { _exit(code) }
        }
        let mut st = 0;
        unsafe { waitpid(pid, &mut st, 0); }
        if st != 0 { return Err(format!("namespace copy: status {st:#x}")); }
        umounts(k, "self bind", &t[1140..2200])?;
        umounts(k, "devpts", &t[600..1140])?;
        umounts(k, "tmpfs", &t[..600])?;
        Ok(format!("refused: {tmpfs} of 600 tmpfs, {pts} of 540 devpts, {own} of 1060 self binds, propagation {prop}"))
    })();
    if r.is_err() { for p in t { unsafe { umount2(p.as_ptr(), 2); } } }
    r
}

/// Superblocks alive in the kernel.
fn superblocks() -> usize {
    std::fs::read_to_string("/proc/mntselftest").unwrap_or_default().split_whitespace().find_map(|w| w.strip_prefix("sb_count=")?.parse().ok()).unwrap_or(0)
}

/// Six tmpfs whose mount points have names of 2600 bytes: blocks from 2200 bytes on are refused after the first `n`, for n = 0, 1, ...
/// until the call works. Each refusal leaves nothing behind.
fn mid(k: Knob) -> Result<String, String> {
    if unsafe { unshare(NEWNS) } != 0 { return Err(format!("unshare(NEWNS): errno {}", err())); }
    mnt(&c("none"), &c("/"), "", REC | PRIVATE);
    let (base, sbs) = (listed(), superblocks());
    let long: Vec<CString> = (0..6).map(|i| c(&format!("{DIR}/{i}{}", format!("/{}", "n".repeat(199)).repeat(13)))).collect();
    for p in &long {
        std::fs::create_dir_all(p.to_str().unwrap()).map_err(|e| format!("mkdir: {e}"))?;
        let e = mnt(&c("none"), p, "tmpfs", 0);
        if e != 0 { return Err(format!("tmpfs: errno {e}")); }
    }
    let copy = c("/tmp/mntgrow.r");
    let mut said = Vec::new();
    for what in ["namespace copy", "rbind", "open_tree"] {
        let (mounts, before) = (listed(), superblocks());
        let mut n = 0;
        loop {
            k.cmd(&format!("size 2200 {n}\n"));
            let e = match what {
                "rbind" => mnt(&c(DIR), &copy, "", BIND | REC),
                "open_tree" => { let fd = unsafe { syscall(428, -100i64, c(DIR).as_ptr(), 0x8001u64) } as i32; if fd < 0 { err() } else { unsafe { close(fd); } 0 } }
                _ => sys(unsafe { unshare(NEWNS) }),
            };
            k.off();
            if e == 0 { break; }
            if e != ENOMEM || n == 200 { return Err(format!("{what} with {n} blocks: errno {e}")); }
            if (listed(), superblocks()) != (mounts, before) { return Err(format!("{what} refused after {n} blocks leaves {} mounts, {} superblocks, not {mounts}, {before}", listed(), superblocks())); }
            n += 1;
        }
        if n < 6 { return Err(format!("{what} was refused at {n} places only")); }
        if what == "rbind" {
            if listed() != 2 * mounts - base + 1 { return Err(format!("{} mounts after the rbind of {mounts}", listed())); }
            if unsafe { umount2(copy.as_ptr(), 2) } != 0 { return Err(format!("umount of the rbind: errno {}", err())); }
        }
        said.push(format!("{what} {n}"));
    }
    for p in &long { if unsafe { umount2(p.as_ptr(), 0) } != 0 { return Err(format!("umount: errno {}", err())); } }
    if (listed(), superblocks()) != (base, sbs) { return Err(format!("{} mounts, {} superblocks are left, not {base}, {sbs}", listed(), superblocks())); }
    Ok(format!("refused at every place: {}", said.join(", ")))
}

/// A mount of its own kind for `what`: blocks from 6000 bytes on are refused after the first `n`, for n = 0, 1, ... until it works. Each
/// refusal is ENOMEM and leaves nothing behind. The caches of a mount are in blocks of one page: the host test `small_blocks` of
/// fscore refuses those one by one.
fn caches(k: Knob) -> Result<String, String> {
    let t = c(&format!("{DIR}/caches"));
    std::fs::create_dir_all(t.to_str().unwrap()).map_err(|e| e.to_string())?;
    let mut said = Vec::new();
    for w in [What::overlay(), What { src: c("none"), fs: c("tmpfs"), opt: c("") }] {
        said.push(refused_each(k, &w, &t, 1)?);
    }
    Ok(format!("refused at every place: {}", said.join(", ")))
}

/// Mount `w` at `t` with memory for no block of 6000 bytes or more, for one, for two ...: ENOMEM that leaves nothing behind, until
/// it is mounted; then it is unmounted. At least `least` places must have refused it.
fn refused_each(k: Knob, w: &What, t: &CString, least: usize) -> Result<String, String> {
    let what = w.fs.to_str().unwrap();
    let before = (listed(), superblocks());
    let mut n = 0;
    loop {
        k.cmd(&format!("size 6000 {n}\n"));
        let e = w.mount(t);
        k.off();
        if e == 0 { break; }
        if e != ENOMEM || n == 100 { return Err(format!("{what} with {n} blocks: errno {e}")); }
        let now = (listed(), superblocks());
        if now != before { return Err(format!("{what} refused after {n} blocks leaves (mounts, superblocks) {now:?}, not {before:?}")); }
        n += 1;
    }
    if unsafe { umount2(t.as_ptr(), 0) } != 0 { return Err(format!("umount of {what}: errno {}", err())); }
    if n < least { return Err(format!("{what} was refused at {n} places only")); }
    Ok(format!("{what} {n}"))
}

/// One process: mount, look for the mount in the kernel's table, unmount, again for 6 s. The rounds.
fn racer(i: usize) -> Result<usize, String> {
    let dir = format!("{DIR}/race{i}");
    let (t, mark, t0, mut n) = (c(&dir), format!("{dir}/mark"), Instant::now(), 0);
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let there = || std::fs::read_to_string("/proc/self/mountinfo").unwrap_or_default().lines().any(|l| l.split(' ').nth(4) == Some(&dir));
    while t0.elapsed() < Duration::from_secs(6) {
        let e = mnt(&c("none"), &t, "tmpfs", 0);
        if e != 0 { return Err(format!("round {n}: mount: errno {e}")); }
        std::fs::write(&mark, b"x").map_err(|e| format!("round {n}: write: {e}"))?;
        if !there() { return Err(format!("round {n}: the mount is not in the table")); }
        if unsafe { umount2(t.as_ptr(), 0) } != 0 { return Err(format!("round {n}: umount: errno {}", err())); }
        match std::fs::metadata(&mark) { Err(e) if e.raw_os_error() == Some(2) => {} r => return Err(format!("round {n}: the file after the umount: {:?}", r.map(|_| ()))) }
        n += 1;
    }
    if there() { return Err("the mount is still in the table".into()); }
    Ok(n)
}

/// What the racers mount beside each other: source, type and options.
struct What { src: CString, fs: CString, opt: CString }
impl What {
    /// Not a tmpfs: that one gets its name only when the call is nearly done.
    fn overlay() -> What {
        for d in ["src", "low"] { let _ = std::fs::create_dir_all(format!("{DIR}/{d}")); }
        What { src: c("overlay"), fs: c("overlay"), opt: c(&format!("lowerdir={DIR}/src:{DIR}/low")) }
    }
    fn mount(&self, t: &CString) -> i32 { sys(unsafe { mount(self.src.as_ptr(), t.as_ptr(), self.fs.as_ptr(), 0, self.opt.as_ptr() as *const c_void) }) }
}

/// For 6 s: 4 `racer`s, and for every name in `mounters` and `umounters` a process that only mounts there or only unmounts: a mount
/// may be gone before the call that made it returns. In the end nothing may be left.
fn race(w: &What, mounters: &[usize], umounters: &[usize]) -> Result<String, String> {
    let at = |i: usize| c(&format!("{DIR}/race{i}"));
    for i in 4..6 { let _ = std::fs::create_dir_all(format!("{DIR}/race{i}")); }
    let e = w.mount(&at(4));
    if e != 0 { return Err(format!("{}: errno {e}", w.fs.to_str().unwrap())); }
    let churn = |t: CString, on: bool| -> ! {
        let (t0, mut n, mut done) = (Instant::now(), 0, 0);
        while t0.elapsed() < Duration::from_secs(6) { n += 1; if (if on { w.mount(&t) } else { sys(unsafe { umount2(t.as_ptr(), 0) }) }) == 0 { done += 1; } }
        println!("  {} {done} of {n} times", if on { "mounted" } else { "unmounted" });
        unsafe { _exit(0) }
    };
    let k = 4 + mounters.len();
    let pids: Vec<i32> = (0..k + umounters.len()).map(|i| {
        let pid = unsafe { fork() };
        if pid == 0 && i >= k { churn(at(umounters[i - k]), false); }
        if pid == 0 && i >= 4 { churn(at(mounters[i - 4]), true); }
        if pid == 0 { let code = match racer(i) { Ok(n) => { println!("  {n} rounds"); 0 } Err(e) => { println!("  racer {i}: {e}"); 1 } }; unsafe { _exit(code) } }
        pid
    }).collect();
    let mut bad = 0;
    for p in pids { let mut st = 0; unsafe { waitpid(p, &mut st, 0); } if st != 0 { bad += 1; } }
    // What the mounters left, one over the other.
    for i in 4..6 { let t = at(i); while unsafe { umount2(t.as_ptr(), 0) } == 0 {} }
    if bad != 0 { return Err(format!("{bad} of 4 processes failed")); }
    if listed() != 0 { return Err(format!("{} mounts are left", listed())); }
    Ok(format!("4 processes beside {} that mount and unmount each other's", mounters.len() + umounters.len()))
}

/// The race with the volume at `at`: it is unmounted for the test, and mounted again with the options it had.
fn f2fs(k: Knob, at: &str) -> Result<String, String> {
    let line = || std::fs::read_to_string("/proc/self/mountinfo").unwrap_or_default().lines().find(|l| l.split(' ').nth(4) == Some(at) && l.contains(" - f2fs ")).map(str::to_string);
    let options = |l: &str| l.split(' ').nth(5).unwrap_or("").to_string();
    let first = line().ok_or(format!("no f2fs volume is mounted at {at}"))?;
    let (l0, had) = (first.as_str(), options(&first));
    let flags = had.split(',').map(|o| match o { "ro" => 1, "nosuid" => 2, "nodev" => 4, "noexec" => 8, "noatime" => 1 << 10, "nodiratime" => 1 << 11, "relatime" => 1 << 21, _ => 0 }).sum();
    let dev = l0.split(" - f2fs ").nth(1).and_then(|r| r.split(' ').next()).unwrap_or("");
    let (w, home) = (What { src: c(dev), fs: c("f2fs"), opt: c("") }, c(at));
    // What an earlier test left running there may take a moment to go.
    let t0 = Instant::now();
    while unsafe { umount2(home.as_ptr(), 0) } != 0 {
        if err() != 16 || t0.elapsed() > Duration::from_secs(20) { return Err(format!("umount {at}: errno {}", err())); }
        std::thread::sleep(Duration::from_millis(100));
    }
    // The caches of the volume are 7 such blocks, and its port is one.
    let r = refused_each(k, &w, &home, 8).and_then(|a| race(&w, &[4], &[4]).map(|b| format!("refused at every place: {a}; {b}")));
    let e = mnt(&w.src, &home, "f2fs", flags);
    if e != 0 { return Err(format!("mounting {dev} at {at} again: errno {e} (the race: {r:?})")); }
    let has = line().map(|l| options(&l)).unwrap_or_default();
    if has != had { return Err(format!("{at} was mounted {had}, now {has} ({r:?})")); }
    let f = format!("{at}/.mntgrow");
    if flags & 1 == 0 && (std::fs::write(&f, b"x").is_err() || std::fs::read(&f).ok().as_deref() != Some(b"x") || std::fs::remove_file(&f).is_err()) { return Err(format!("{at} does not work after the race ({r:?})")); }
    r
}

const OPENERS: usize = 700;

/// The openers: (refused before any answer, opened in the end). They wait for the group of the parent process.
fn openers(k: Knob, file: &CString, go: i32) -> Result<(usize, usize), String> {
    static READY: AtomicUsize = AtomicUsize::new(0);
    static GATE: std::sync::RwLock<()> = std::sync::RwLock::new(());
    static DONE: AtomicUsize = AtomicUsize::new(0);
    let gate = GATE.write().unwrap();
    let th: Vec<_> = (0..OPENERS).map(|_| {
        let f = file.clone();
        std::thread::Builder::new().stack_size(32 << 10).spawn(move || {
            READY.fetch_add(1, SeqCst);
            drop(GATE.read());
            let fd = unsafe { open(f.as_ptr(), 0, 0) };
            let e = if fd < 0 { err() } else { unsafe { close(fd); } 0 };
            DONE.fetch_add(1, SeqCst);
            e
        })
    }).collect();
    if th.iter().any(|t| t.is_err()) { unsafe { _exit(9) } }
    // A starting thread maps its signal stack, and std aborts when that is refused: arm only when all of them run.
    while READY.load(SeqCst) < OPENERS { std::thread::sleep(Duration::from_millis(5)); }
    k.arm();
    drop(gate);
    std::thread::sleep(Duration::from_secs(3));
    let early = DONE.load(SeqCst);
    k.off();
    unsafe { write(go, b"g".as_ptr(), 1); }
    let r: Vec<i32> = th.into_iter().map(|t| t.unwrap().join().unwrap_or(-1)).collect();
    let (ok, eperm) = (r.iter().filter(|&&e| e == 0).count(), r.iter().filter(|&&e| e == 1).count());
    if ok + eperm != OPENERS { return Err(format!("errno {:?}", r.iter().find(|&&e| e != 0 && e != 1))); }
    if eperm != early { return Err(format!("{early} opens ended before an answer, but {eperm} were refused")); }
    Ok((early, ok))
}

fn perm(k: Knob) -> Result<String, String> {
    let file = c(&format!("{DIR}/src/f"));
    std::fs::write(file.to_str().unwrap(), b"x").map_err(|e| e.to_string())?;
    let g = unsafe { fanotify_init(0x4 | 0x2, 0) }; // FAN_CLASS_CONTENT | FAN_NONBLOCK
    if g < 0 { return Err(format!("fanotify_init: errno {}", err())); }
    if unsafe { fanotify_mark(g, 1, 0x1_0000, -100, file.as_ptr()) } != 0 { return Err(format!("fanotify_mark: errno {}", err())); }
    let mut p = [0i32; 2];
    unsafe { pipe(p.as_mut_ptr()); }
    let pid = unsafe { fork() };
    if pid == 0 {
        unsafe { close(p[0]); }
        let code = match openers(k, &file, p[1]) { Ok((e, _)) => { println!("  {e} of {OPENERS} opens refused at once"); 0 } Err(e) => { println!("  openers: {e}"); 1 } };
        unsafe { _exit(code) }
    }
    unsafe { close(p[1]); read(p[0], [0u8; 1].as_mut_ptr(), 1); close(p[0]); }
    let (mut b, mut n, mut st, t0) = ([0u8; 24 * 32], 0, 0, Instant::now());
    loop {
        let r = unsafe { read(g, b.as_mut_ptr(), b.len()) };
        for e in b[..r.max(0) as usize].chunks(24) {
            let fd = i32::from_le_bytes(e[16..20].try_into().unwrap());
            let mut a = [0u8; 8];
            a[..4].copy_from_slice(&fd.to_le_bytes());
            a[4] = 1; // FAN_ALLOW
            unsafe { write(g, a.as_ptr(), 8); close(fd); }
            n += 1;
        }
        if r > 0 { continue; }
        if unsafe { waitpid(pid, &mut st, 1) } == pid { break; }
        if t0.elapsed() > Duration::from_secs(60) { return Err(format!("the openers still wait after {n} answers")); }
        std::thread::sleep(Duration::from_millis(10));
    }
    unsafe { close(g); }
    if st != 0 { return Err(format!("openers: status {st:#x} after {n} answers")); }
    Ok(format!("{n} events answered, {} opens refused", OPENERS - n))
}

pub fn run(what: &str) -> i32 {
    let kf = unsafe { open(c"/proc/sys/vm/kfail".as_ptr(), 2, 0) };
    if kf < 0 { println!("mntgrow: FAIL no /proc/sys/vm/kfail (boot with kmem.failinj=1)"); return 1; }
    let k = Knob(kf);
    let targets: Vec<CString> = (0..2200).map(|i| c(&format!("{DIR}/{i:04}"))).collect();
    let _ = std::fs::create_dir_all(format!("{DIR}/src"));
    let _ = std::fs::create_dir_all("/tmp/mntgrow.r");
    let need = match what { "user" | "ns" => 700, "host" => 2200, _ => 0 };
    for p in &targets[..need] { let _ = std::fs::create_dir(p.to_str().unwrap()); }
    let r = match what {
        // In a child: the identity and the namespaces go with it.
        "user" | "ns" | "mid" => {
            let pid = unsafe { fork() };
            if pid == 0 {
                let r = match what { "ns" => ns(k, &targets), "mid" => mid(k), _ => user(k, &targets[..700]) };
                let code = match r { Ok(m) => { println!("  {m}"); 0 } Err(m) => { println!("  {m}"); 1 } };
                unsafe { _exit(code) }
            }
            let mut st = 0;
            unsafe { waitpid(pid, &mut st, 0); }
            if st == 0 { Ok("mounts in a namespace".to_string()) } else { Err(format!("status {st:#x}")) }
        }
        "host" => host(k, &targets),
        "perm" => perm(k),
        "caches" => caches(k),
        "race" => race(&What::overlay(), &[4, 5], &[4, 5]),
        "names" => race(&What::overlay(), &[4, 4], &[4, 4]),
        "f2fs" => f2fs(k, &std::env::args().nth(3).unwrap_or("/home".into())),
        _ => Err("user, ns, host, perm, mid, caches, race, names or f2fs".into()),
    };
    k.off();
    let _ = std::fs::remove_dir_all(DIR);
    let _ = std::fs::remove_dir_all("/tmp/mntgrow.r");
    match r { Ok(m) => { println!("mntgrow {what}: PASS {m}"); 0 } Err(m) => { println!("mntgrow {what}: FAIL {m}"); 1 } }
}
