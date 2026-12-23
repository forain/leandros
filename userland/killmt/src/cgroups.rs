//! cgroup modes: who owns the limits, and processes that make children while their cgroup is changed.
//!
//!   cg_owner -- a directory given to a user: the user makes cgroups in it and moves its processes, the limits stay as they are
//!   cg_move  -- a process that forks and starts threads all the time is moved between two cgroups N times: afterwards nothing
//!               is left behind in either, the counts agree with cgroup.procs, and both can be removed
//!   cg_kill  -- N/40 times: a process that forks all the time, one write to cgroup.kill, and the cgroup is empty within 2 s
use super::*;
use std::ffi::CString;

extern "C" {
    fn setuid(u: u32) -> i32;
    fn setgid(g: u32) -> i32;
    fn chown(p: *const std::ffi::c_char, u: u32, g: u32) -> i32;
}

const ROOT: &str = "/sys/fs/cgroup";

/// `None` when `name` is no mode of this file; else the number of failures.
pub fn run(name: &str, iters: usize) -> Option<i32> {
    let all: [(&str, fn(usize) -> Result<String, String>); 3] = [("cg_owner", cg_owner), ("cg_move", cg_move), ("cg_kill", cg_kill)];
    let mut found = None;
    for (n, f) in all {
        if name != n && name != "cgroup" { continue; }
        let r = f(iters);
        match &r { Ok(s) => println!("{}: PASS ({})", n, s), Err(e) => println!("{}: FAIL {}", n, e) }
        *found.get_or_insert(0) += r.is_err() as i32;
    }
    found
}

fn put(p: &str, v: &str) -> Result<(), String> { std::fs::write(p, v).map_err(|e| format!("write {p}: {e}")) }
fn num(p: &str) -> i64 { std::fs::read_to_string(p).ok().and_then(|s| s.trim().parse().ok()).unwrap_or(-1) }
fn procs(d: &str) -> usize { std::fs::read_to_string(format!("{d}/cgroup.procs")).map_or(usize::MAX, |s| s.lines().count()) }

fn make(name: &str) -> Result<String, String> {
    let d = format!("{ROOT}/{name}");
    let _ = std::fs::remove_dir(&d);
    std::fs::create_dir(&d).map_err(|e| format!("mkdir {d}: {e}"))?;
    Ok(d)
}

/// rmdir; members that are being reaped get a moment.
fn drop_cg(d: &str) -> Result<(), String> {
    let t0 = Instant::now();
    loop {
        match std::fs::remove_dir(d) {
            Ok(()) => return Ok(()),
            Err(e) if t0.elapsed() > Duration::from_secs(3) =>
                return Err(format!("rmdir {d}: {e}, pids.current {}, procs {}", num(&format!("{d}/pids.current")), procs(d))),
            Err(_) => thread::sleep(Duration::from_millis(20)),
        }
    }
}

fn cg_owner(_: usize) -> Result<String, String> {
    let d = make("kmt_owner")?;
    put(&format!("{d}/pids.max"), "5")?;
    let c = CString::new(d.as_str()).unwrap();
    if unsafe { chown(c.as_ptr(), 1000, 1000) } != 0 { return Err("chown".into()); }
    let p = unsafe { fork() };
    if p == 0 {
        let denied = |f: &str, v: &str| matches!(std::fs::write(format!("{d}/{f}"), v), Err(e) if e.raw_os_error() == Some(13));
        let code = unsafe {
            if setgid(1000) != 0 || setuid(1000) != 0 { 1 }
            else if !denied("pids.max", "max") { 2 }
            else if !denied("cgroup.max.depth", "max") { 3 }
            else if !denied("cgroup.max.descendants", "max") { 4 }
            else if !denied("memory.max", "max") { 5 }
            else if std::fs::create_dir(format!("{d}/own")).is_err() { 6 }
            // its own cgroup, its own limits
            else if std::fs::write(format!("{d}/own/cgroup.max.depth"), "3").is_err() { 7 }
            else if std::fs::remove_dir(format!("{d}/own")).is_err() { 8 }
            else { 0 }
        };
        unsafe { _exit(code); }
    }
    let st = wait_bounded(p, 0, Duration::from_secs(10));
    let max = num(&format!("{d}/pids.max"));
    // A limit handed over by itself is the new owner's.
    let f = CString::new(format!("{d}/pids.max")).unwrap();
    let given = unsafe { chown(f.as_ptr(), 1000, 1000) } == 0
        && std::os::unix::fs::MetadataExt::uid(&std::fs::metadata(format!("{d}/pids.max")).map_err(|e| e.to_string())?) == 1000;
    drop_cg(&d)?;
    if st != Some(0) || max != 5 || !given { return Err(format!("status {st:?} (step << 8), pids.max {max}, single file chowned {given}")); }
    Ok("limits stay".into())
}

/// Fork children that end at once, from the main thread, while a second thread starts threads.
fn breeder() -> ! {
    thread::spawn(|| loop { if let Ok(h) = thread::Builder::new().stack_size(64 << 10).spawn(|| {}) { let _ = h.join(); } });
    loop {
        let p = unsafe { fork() };
        if p == 0 { unsafe { _exit(0); } }
        if p > 0 { let mut st = 0; unsafe { waitpid(p, &mut st, 0); } }
    }
}

fn cg_move(iters: usize) -> Result<String, String> {
    let (a, b) = (make("kmt_a")?, make("kmt_b")?);
    let p = unsafe { fork() };
    if p == 0 { breeder(); }
    let mut bad = None;
    for i in 0..iters {
        let d = if i % 2 == 0 { &a } else { &b };
        if let Err(e) = put(&format!("{d}/cgroup.procs"), &p.to_string()) { bad = Some(e); break; }
    }
    unsafe { kill(p, 9); }
    let st = wait_bounded(p, 0, Duration::from_secs(10));
    if let Some(e) = bad { return Err(e); }
    if st.is_none() { return Err("not reaped".into()); }
    // The last child, orphaned, may take a moment.
    let t0 = Instant::now();
    let left = || (num(&format!("{a}/pids.current")), num(&format!("{b}/pids.current")), procs(&a), procs(&b));
    while left() != (0, 0, 0, 0) && t0.elapsed() < Duration::from_secs(3) { thread::sleep(Duration::from_millis(20)); }
    let l = left();
    if l != (0, 0, 0, 0) { return Err(format!("left behind (pids.current a b, procs a b): {l:?}")); }
    drop_cg(&a)?;
    drop_cg(&b)?;
    Ok(format!("{iters} moves"))
}

fn cg_kill(iters: usize) -> Result<String, String> {
    let n = (iters / 40).max(5);
    for i in 0..n {
        let d = make("kmt_kill")?;
        // The limit is for a kernel that fails this test.
        put(&format!("{d}/pids.max"), "200")?;
        let p = unsafe { fork() };
        if p == 0 {
            if std::fs::write(format!("{d}/cgroup.procs"), "0").is_err() { unsafe { _exit(3); } }
            // Every process goes on forking.
            loop { unsafe { if fork() < 0 { let mut st = 0; waitpid(-1, &mut st, WNOHANG); } } }
        }
        let t0 = Instant::now();
        while num(&format!("{d}/pids.current")) < 20 && t0.elapsed() < Duration::from_secs(5) { thread::sleep(Duration::from_millis(1)); }
        let had = num(&format!("{d}/pids.current"));
        put(&format!("{d}/cgroup.kill"), "1")?;
        let t0 = Instant::now();
        let st = wait_bounded(p, 0, Duration::from_secs(5));
        while num(&format!("{d}/pids.current")) != 0 && t0.elapsed() < Duration::from_secs(2) { thread::sleep(Duration::from_millis(5)); }
        let left = num(&format!("{d}/pids.current"));
        if had < 20 || left != 0 || st != Some(9) {
            for _ in 0..50 { let _ = put(&format!("{d}/cgroup.kill"), "1"); thread::sleep(Duration::from_millis(10)); }
            return Err(format!("round {i}: {had} before, {left} left after one kill, first status {st:?}"));
        }
        drop_cg(&d)?;
    }
    Ok(format!("{n} kills"))
}
