//! taskmaxtest -- the kernel limits sized for a 32-core farm host (lane taskmax).
//!
//! Each case goes well past the old desktop-sized limit and cleans up after
//! itself:
//!
//!   limits   -- threads-max 32768, pid_max 4194304, fs/mount-max as the mount code has it
//!   threads  -- 5000 parked threads at once (old MAX_TASKS: 4096)
//!   procs    -- 3000 sleeping processes at once (old MAX_PROCESSES: 2048)
//!   loops    -- 32 loop devices bound at once through loop-control
//!               GET_FREE (old: 8 fixed nodes), then LOOP_CTL_REMOVE
//!   mounts   -- 64 tmpfs mounts at once (old filesystem mount table: 8)
//!   ptys     -- 64 pty pairs open at once, data crosses each
//!   devpts   -- 40 devpts instances (old MAX_INST: 16)
//!   tasktab  -- the growing task-table window: 1500 parked threads cross grow
//!               boundaries (/proc/lockstat `tasktab cap N grows G`), then a
//!               4-thread fork storm recycles the same slots (cap must not grow)
//!   forkscale -- by name only: fork, exit and wait with 1000, 4000 and as many
//!               as possible (~16000) other processes sleeping. The median of
//!               each step at the largest count may be at most 1.5x the one at 1000.
//!
//! Prints `<case>: PASS|FAIL ...` and `TASKMAXTEST: PASS` or `TASKMAXTEST: FAIL n`;
//! the exit status is the failure count. Needs root and ~16 GiB of guest RAM (a forked process costs ~2.5 MiB).
//!
//! usage: taskmaxtest [case]    (default: all cases)

use std::sync::Arc;
use std::thread;
use std::time::Instant;

extern "C" {
    fn fork() -> i32;
    fn kill(pid: i32, sig: i32) -> i32;
    fn waitpid(pid: i32, status: *mut i32, options: i32) -> i32;
    fn pipe(fds: *mut i32) -> i32;
    fn read(fd: i32, buf: *mut u8, n: usize) -> isize;
    fn write(fd: i32, buf: *const u8, n: usize) -> isize;
    fn close(fd: i32) -> i32;
    fn _exit(code: i32) -> !;
    fn open(path: *const u8, flags: i32, mode: u32) -> i32;
    fn ioctl(fd: i32, req: u64, arg: u64) -> i32;
    fn ftruncate(fd: i32, len: i64) -> i32;
    fn unlink(path: *const u8) -> i32;
    fn mkdir(path: *const u8, mode: u32) -> i32;
    fn rmdir(path: *const u8) -> i32;
    fn mount(src: *const u8, target: *const u8, fstype: *const u8, flags: u64, data: *const u8) -> i32;
    fn umount2(target: *const u8, flags: i32) -> i32;
    fn posix_openpt(flags: i32) -> i32;
    fn grantpt(fd: i32) -> i32;
    fn unlockpt(fd: i32) -> i32;
    fn ptsname_r(fd: i32, buf: *mut u8, len: usize) -> i32;
    fn __errno_location() -> *mut i32;
}

const O_RDWR: i32 = 2;
const O_NOCTTY: i32 = 0o400;
const LOOP_SET_FD: u64 = 0x4C00;
const LOOP_CLR_FD: u64 = 0x4C01;
const LOOP_CTL_ADD: u64 = 0x4C80;
const LOOP_CTL_REMOVE: u64 = 0x4C81;
const LOOP_CTL_GET_FREE: u64 = 0x4C82;

const THREADS: usize = 5000;
const PROCS: usize = 3000;
const LOOPS: usize = 32;
const MOUNTS: usize = 64;
const PTYS: usize = 64;
const DEVPTS: usize = 40;

fn errno() -> i32 { unsafe { *__errno_location() } }
fn pass(c: &str, m: String) -> u32 { println!("{c}: PASS {m}"); 0 }
fn fail(c: &str, m: String) -> u32 { println!("{c}: FAIL {m}"); 1 }
fn cs(s: &str) -> Vec<u8> { let mut v = s.as_bytes().to_vec(); v.push(0); v }
fn rd(p: &str) -> Option<u64> { std::fs::read_to_string(p).ok()?.trim().parse().ok() }

fn case_limits() -> u32 {
    let (t, p, m) = (rd("/proc/sys/kernel/threads-max"), rd("/proc/sys/kernel/pid_max"), rd("/proc/sys/fs/mount-max"));
    match (t, p, m) {
        (Some(t), Some(p), Some(m)) if t >= 32768 && p >= 4194304 && [1024, 4096, 100000].contains(&m) =>
            pass("limits", format!("threads-max={t} pid_max={p} mount-max={m}")),
        _ => fail("limits", format!("threads-max={t:?} pid_max={p:?} mount-max={m:?}")),
    }
}

fn case_threads() -> u32 {
    let t0 = Instant::now();
    let gate = Arc::new(std::sync::Mutex::new(false));
    let cv = Arc::new(std::sync::Condvar::new());
    let mut hs = Vec::with_capacity(THREADS);
    let mut err = 0;
    while hs.len() < THREADS {
        let (g, c) = (gate.clone(), cv.clone());
        match thread::Builder::new().stack_size(64 * 1024).spawn(move || {
            let mut open = g.lock().unwrap();
            while !*open { open = c.wait(open).unwrap(); }
        }) {
            Ok(h) => hs.push(h),
            Err(e) => { err = e.raw_os_error().unwrap_or(-1); break; }
        }
    }
    let n = hs.len();
    *gate.lock().unwrap() = true;
    cv.notify_all();
    let joined = hs.into_iter().filter_map(|h| h.join().ok()).count();
    let m = format!("threads={n} errno={err} joined={joined} total={:.1}s", t0.elapsed().as_secs_f32());
    if n == THREADS && joined == n { pass("threads", m) } else { fail("threads", m) }
}

fn case_procs() -> u32 {
    let mut fds = [0i32; 2];
    if unsafe { pipe(fds.as_mut_ptr()) } != 0 { return fail("procs", format!("pipe errno {}", errno())); }
    let t0 = Instant::now();
    let mut pids = Vec::with_capacity(PROCS);
    let mut err = 0;
    while pids.len() < PROCS {
        let p = unsafe { fork() };
        if p == 0 {
            unsafe {
                close(fds[1]);
                let mut b = 0u8;
                while read(fds[0], &mut b, 1) > 0 {}
                _exit(0);
            }
        }
        if p < 0 { err = errno(); break; }
        pids.push(p);
    }
    unsafe { close(fds[1]); close(fds[0]); }
    let (mut ok, mut bad) = (0, 0);
    for &p in &pids {
        let mut st = 0;
        if unsafe { waitpid(p, &mut st, 0) } == p && st == 0 { ok += 1 } else { bad += 1 }
    }
    let m = format!("forked={} errno={err} reaped={ok} bad={bad} total={:.1}s", pids.len(), t0.elapsed().as_secs_f32());
    if pids.len() == PROCS && bad == 0 { pass("procs", m) } else { fail("procs", m) }
}

fn case_loops() -> u32 {
    let img = "/root/taskmaxtest-loop.img";
    let ip = cs(img);
    let bf = unsafe { open(ip.as_ptr(), O_RDWR | 0o100, 0o600) };
    if bf < 0 { return fail("loops", format!("backing file errno {}", errno())); }
    unsafe { ftruncate(bf, 1 << 20); }
    let ctl = unsafe { open(b"/dev/loop-control\0".as_ptr(), O_RDWR, 0) };
    if ctl < 0 { unsafe { close(bf); unlink(ip.as_ptr()); } return fail("loops", format!("loop-control errno {}", errno())); }
    let mut bound: Vec<(i32, i32)> = Vec::new(); // (index, fd)
    let mut why = String::new();
    for _ in 0..LOOPS {
        let n = unsafe { ioctl(ctl, LOOP_CTL_GET_FREE, 0) };
        if n < 0 { why = format!("GET_FREE errno {}", errno()); break; }
        let path = cs(&format!("/dev/loop{n}"));
        let fd = unsafe { open(path.as_ptr(), O_RDWR, 0) };
        if fd < 0 { why = format!("open /dev/loop{n} errno {}", errno()); break; }
        if unsafe { ioctl(fd, LOOP_SET_FD, bf as u64) } != 0 {
            why = format!("LOOP_SET_FD loop{n} errno {}", errno());
            unsafe { close(fd); }
            break;
        }
        bound.push((n, fd));
    }
    let distinct = { let mut v: Vec<i32> = bound.iter().map(|b| b.0).collect(); v.sort(); v.dedup(); v.len() };
    let mut clr_bad = 0;
    for &(_, fd) in &bound {
        if unsafe { ioctl(fd, LOOP_CLR_FD, 0) } != 0 { clr_bad += 1; }
        unsafe { close(fd); }
    }
    // LOOP_CTL_REMOVE: EBUSY while the device is open (bound or not), and it still works; gone after the close, then ENODEV.
    let mut busy = String::new();
    if let Some(&(n, _)) = bound.iter().find(|b| b.0 >= 8) {
        let path = cs(&format!("/dev/loop{n}"));
        let rm = || if unsafe { ioctl(ctl, LOOP_CTL_REMOVE, n as u64) } < 0 { errno() } else { 0 };
        let fd = unsafe { open(path.as_ptr(), O_RDWR, 0) };
        let mut got = vec![rm()];
        got.push(if unsafe { ioctl(fd, LOOP_SET_FD, bf as u64) } != 0 { errno() } else { 0 });
        got.push(rm());
        got.push(if unsafe { ioctl(fd, LOOP_CLR_FD, 0) } != 0 { errno() } else { 0 });
        unsafe { close(fd); }
        got.extend([rm(), rm()]);
        if got != [16, 0, 16, 0, 0, 19] { busy = format!(" remove_open={got:?}"); }
        // Back again for the loop below.
        if unsafe { ioctl(ctl, LOOP_CTL_ADD, n as u64) } != n { busy += " add"; }
    } else { busy = " no loop device above 7".into(); }
    let mut rm_bad = 0;
    for &(n, _) in &bound {
        if n >= 8 && unsafe { ioctl(ctl, LOOP_CTL_REMOVE, n as u64) } < 0 { rm_bad += 1; }
    }
    unsafe { close(ctl); close(bf); unlink(ip.as_ptr()); }
    let m = format!("bound={} distinct={distinct} clr_bad={clr_bad} rm_bad={rm_bad}{busy} {why}", bound.len());
    if bound.len() == LOOPS && distinct == LOOPS && clr_bad == 0 && rm_bad == 0 && busy.is_empty() { pass("loops", m) } else { fail("loops", m) }
}

fn case_mounts() -> u32 {
    let mut mounted: Vec<Vec<u8>> = Vec::new();
    let mut why = String::new();
    unsafe { mkdir(b"/tmp/tmx\0".as_ptr(), 0o755); }
    for i in 0..MOUNTS {
        let d = cs(&format!("/tmp/tmx/m{i}"));
        unsafe { mkdir(d.as_ptr(), 0o755); }
        if unsafe { mount(b"tmpfs\0".as_ptr(), d.as_ptr(), b"tmpfs\0".as_ptr(), 0, b"size=1m\0".as_ptr()) } != 0 {
            why = format!("mount #{i} errno {}", errno());
            unsafe { rmdir(d.as_ptr()); }
            break;
        }
        mounted.push(d);
    }
    // each mount is its own filesystem: a file written in one is absent in the next
    let mut wr_bad = 0;
    for (i, d) in mounted.iter().enumerate() {
        let p = format!("{}/f", String::from_utf8_lossy(&d[..d.len() - 1]));
        if std::fs::write(&p, format!("m{i}")).is_err() { wr_bad += 1; }
    }
    let mut cross = 0;
    for (i, d) in mounted.iter().enumerate() {
        let p = format!("{}/f", String::from_utf8_lossy(&d[..d.len() - 1]));
        if std::fs::read_to_string(&p).ok().as_deref() != Some(&format!("m{i}")) { cross += 1; }
    }
    let mut um_bad = 0;
    for d in mounted.iter().rev() {
        if unsafe { umount2(d.as_ptr(), 0) } != 0 { um_bad += 1; } else { unsafe { rmdir(d.as_ptr()); } }
    }
    unsafe { rmdir(b"/tmp/tmx\0".as_ptr()); }
    let m = format!("mounted={} wr_bad={wr_bad} cross={cross} umount_bad={um_bad} {why}", mounted.len());
    if mounted.len() == MOUNTS && wr_bad == 0 && cross == 0 && um_bad == 0 { pass("mounts", m) } else { fail("mounts", m) }
}

fn case_ptys() -> u32 {
    let mut pairs: Vec<(i32, i32)> = Vec::new();
    let mut why = String::new();
    for i in 0..PTYS {
        let m = unsafe { posix_openpt(O_RDWR | O_NOCTTY) };
        if m < 0 { why = format!("posix_openpt #{i} errno {}", errno()); break; }
        unsafe { grantpt(m); unlockpt(m); }
        let mut name = [0u8; 64];
        if unsafe { ptsname_r(m, name.as_mut_ptr(), 64) } != 0 { why = format!("ptsname #{i}"); unsafe { close(m); } break; }
        let s = unsafe { open(name.as_ptr(), O_RDWR | O_NOCTTY, 0) };
        if s < 0 { why = format!("open slave #{i} errno {}", errno()); unsafe { close(m); } break; }
        pairs.push((m, s));
    }
    let mut data_bad = 0;
    for &(m, s) in &pairs {
        let msg = b"x";
        let mut b = [0u8; 4];
        // raw mode is not set up: the slave's input is line-buffered, so push through the master with a newline
        unsafe { write(m, b"x\n".as_ptr(), 2); }
        let n = unsafe { read(s, b.as_mut_ptr(), 4) };
        if n < 1 || b[0] != msg[0] { data_bad += 1; }
    }
    for &(m, s) in &pairs { unsafe { close(s); close(m); } }
    let mm = format!("pairs={} data_bad={data_bad} {why}", pairs.len());
    if pairs.len() == PTYS && data_bad == 0 { pass("ptys", mm) } else { fail("ptys", mm) }
}

fn case_devpts() -> u32 {
    let mut mounted: Vec<Vec<u8>> = Vec::new();
    let mut why = String::new();
    unsafe { mkdir(b"/tmp/dpx\0".as_ptr(), 0o755); }
    for i in 0..DEVPTS {
        let d = cs(&format!("/tmp/dpx/p{i}"));
        unsafe { mkdir(d.as_ptr(), 0o755); }
        if unsafe { mount(b"devpts\0".as_ptr(), d.as_ptr(), b"devpts\0".as_ptr(), 0, b"newinstance,ptmxmode=0666\0".as_ptr()) } != 0 {
            why = format!("mount #{i} errno {}", errno());
            unsafe { rmdir(d.as_ptr()); }
            break;
        }
        mounted.push(d);
    }
    // each instance has its own ptmx
    let mut ptmx_bad = 0;
    for d in &mounted {
        let p = cs(&format!("{}/ptmx", String::from_utf8_lossy(&d[..d.len() - 1])));
        let fd = unsafe { open(p.as_ptr(), O_RDWR | O_NOCTTY, 0) };
        if fd < 0 { ptmx_bad += 1; } else { unsafe { close(fd); } }
    }
    let mut um_bad = 0;
    for d in mounted.iter().rev() {
        if unsafe { umount2(d.as_ptr(), 0) } != 0 { um_bad += 1; } else { unsafe { rmdir(d.as_ptr()); } }
    }
    unsafe { rmdir(b"/tmp/dpx\0".as_ptr()); }
    let m = format!("instances={} ptmx_bad={ptmx_bad} umount_bad={um_bad} {why}", mounted.len());
    if mounted.len() == DEVPTS && ptmx_bad == 0 && um_bad == 0 { pass("devpts", m) } else { fail("devpts", m) }
}

/// `/proc/lockstat` line `tasktab cap N grows G grow_fails F`.
fn tasktab_stat() -> Option<(u64, u64, u64)> {
    let s = std::fs::read_to_string("/proc/lockstat").ok()?;
    let l = s.lines().find(|l| l.starts_with("tasktab "))?;
    let v: Vec<&str> = l.split_whitespace().collect();
    Some((v.get(2)?.parse().ok()?, v.get(4)?.parse().ok()?, v.get(6)?.parse().ok()?))
}

fn fork_storm(threads: usize, iters: usize) -> usize {
    let hs: Vec<_> = (0..threads).map(|_| thread::Builder::new().stack_size(64 * 1024).spawn(move || {
        let mut bad = 0usize;
        for _ in 0..iters {
            let p = unsafe { fork() };
            if p == 0 { unsafe { _exit(0) } }
            let mut st = 0;
            if p < 0 || unsafe { waitpid(p, &mut st, 0) } != p || st != 0 { bad += 1; }
        }
        bad
    }).unwrap()).collect();
    hs.into_iter().map(|h| h.join().unwrap_or(1)).sum()
}

fn inject_on() -> bool {
    std::fs::read_to_string("/proc/cmdline").map_or(false, |c| c.contains("tasktab.failgrow="))
}

/// Fault injection (cmdline `tasktab.failgrow=N`): grows fail mid-way, the
/// rollback runs, fork/clone return EAGAIN, and the table grows again.
fn case_tasktab_inject() -> u32 {
    if !inject_on() {
        // Asked for by name (suite tasktabinj) it must really run; in the full list it is not applicable.
        if std::env::args().nth(1).is_some() { return fail("tasktabinj", "no tasktab.failgrow= on the kernel command line".into()); }
        println!("tasktabinj: SKIP (suite tasktabinj boots with tasktab.failgrow)");
        return 0;
    }
    const N: usize = 1500;
    let gate = Arc::new(std::sync::Mutex::new(false));
    let cv = Arc::new(std::sync::Condvar::new());
    let mut hs = Vec::with_capacity(N);
    let mut eagain = 0usize;
    let mut other = 0usize;
    let mut tries = 0usize;
    while hs.len() < N && tries < 4000 {
        tries += 1;
        let (g, c) = (gate.clone(), cv.clone());
        match thread::Builder::new().stack_size(64 * 1024).spawn(move || {
            let mut open = g.lock().unwrap();
            while !*open { open = c.wait(open).unwrap(); }
        }) {
            Ok(h) => hs.push(h),
            Err(e) => { if e.raw_os_error() == Some(11) { eagain += 1; } else { other += 1; break; } }
        }
    }
    let n = hs.len();
    let (cap1, g1, f1) = tasktab_stat().unwrap_or((0, 0, 0));
    *gate.lock().unwrap() = true;
    cv.notify_all();
    let joined = hs.into_iter().filter_map(|h| h.join().ok()).count();
    let bad = fork_storm(4, 200);
    let m = format!("threads={n} eagain={eagain} other={other} cap={cap1} grows={g1} fails={f1} joined={joined} storm_bad={bad}");
    if n == N && joined == n && eagain >= 1 && other == 0 && f1 >= 1 && g1 >= 1 && bad == 0 { pass("tasktabinj", m) } else { fail("tasktabinj", m) }
}

fn case_tasktab() -> u32 {
    if inject_on() { return fail("tasktab", "fault injection is on (run case tasktabinj)".into()); }
    let Some((cap0, g0, f0)) = tasktab_stat() else { return fail("tasktab", "no tasktab line in /proc/lockstat".into()) };
    // Always more threads than slots mapped now, so the table must grow whatever ran before in this boot.
    let n_want = (cap0 as usize + 600).max(1500);
    let gate = Arc::new(std::sync::Mutex::new(false));
    let cv = Arc::new(std::sync::Condvar::new());
    let mut hs = Vec::with_capacity(n_want);
    let mut err = 0;
    while hs.len() < n_want {
        let (g, c) = (gate.clone(), cv.clone());
        match thread::Builder::new().stack_size(64 * 1024).spawn(move || {
            let mut open = g.lock().unwrap();
            while !*open { open = c.wait(open).unwrap(); }
        }) {
            Ok(h) => hs.push(h),
            Err(e) => { err = e.raw_os_error().unwrap_or(-1); break; }
        }
    }
    let n = hs.len();
    let (cap1, g1, f1) = tasktab_stat().unwrap_or((0, 0, 0));
    // A storm while the table is at its peak, across any remaining grow boundary.
    let bad_hot = fork_storm(4, 300);
    *gate.lock().unwrap() = true;
    cv.notify_all();
    let joined = hs.into_iter().filter_map(|h| h.join().ok()).count();
    let (cap2, g2, _) = tasktab_stat().unwrap_or((0, 0, 0));
    // Everything reaped: the slots are recycled, so more forks must not grow it.
    let bad_cold = fork_storm(4, 1500);
    let (cap3, g3, f3) = tasktab_stat().unwrap_or((0, 0, 0));
    let m = format!("threads={n} errno={err} joined={joined} cap {cap0}->{cap1}->{cap2}->{cap3} grows {g0}->{g1}->{g2}->{g3} fails {f1}/{f3} storm_bad={bad_hot}+{bad_cold}");
    let grew_ok = cap1 > cap0 && cap1 >= n as u64 && g1 > g0;
    if n == n_want && joined == n && grew_ok && bad_hot == 0 && bad_cold == 0 && cap3 == cap2 && g3 == g2 && f3 == f0 {
        pass("tasktab", m)
    } else { fail("tasktab", m) }
}

/// `/proc/lockstat` stamp rows summed over the CPUs, `from>to` -> (count,
/// cycles), and the pages shared by forks. Empty without `sched.prof=1`.
fn forkscale_stamps() -> (std::collections::BTreeMap<String, (u64, u64)>, u64) {
    let (mut m, mut shared) = (std::collections::BTreeMap::new(), 0);
    for l in std::fs::read_to_string("/proc/lockstat").unwrap_or_default().lines() {
        let v: Vec<&str> = l.split_whitespace().collect();
        match v[..] {
            ["prof_stamp", _, from, to, n, c] => {
                let e: &mut (u64, u64) = m.entry(format!("{from}>{to}")).or_default();
                e.0 += n.parse().unwrap_or(0);
                e.1 += c.parse().unwrap_or(0);
            }
            ["RUN_QUEUE", _, contended, us] => {
                m.insert("RUN_QUEUE waits, us".into(), (contended.parse().unwrap_or(0), us.parse().unwrap_or(0)));
            }
            ["prof_ctr", "13", n] => shared = n.parse().unwrap_or(0),
            _ => {}
        }
    }
    (m, shared)
}

/// Where the time of `rounds` samples went: the steps most rounds took, in
/// cycles (x86_64) or timer ticks (aarch64) each. Information, not a verdict.
fn forkscale_phases(sleepers: usize, rounds: usize, before: (std::collections::BTreeMap<String, (u64, u64)>, u64)) {
    let now = forkscale_stamps();
    if !now.0.keys().any(|k| k.contains('>')) { return; }
    println!("forkscale: {sleepers} phase pages shared per fork {}", (now.1 - before.1) / rounds as u64);
    for (k, (n, c)) in &now.0 {
        let (n0, c0) = before.0.get(k).copied().unwrap_or_default();
        let (n, c) = (n - n0, c - c0);
        if k.starts_with("RUN_QUEUE") { println!("forkscale: {sleepers} phase {k}: n={n} total={c}"); }
        else if n as usize >= rounds / 2 { println!("forkscale: {sleepers} phase {k} n={n} each={}", c / n); }
    }
}

/// Medians (ns) of `rounds` times fork(), and of the wait for a child that
/// exits at once: `(fork, wait)`.
fn forkscale_sample(rounds: usize) -> Result<(u64, u64), String> {
    let (mut f, mut w) = (Vec::with_capacity(rounds), Vec::with_capacity(rounds));
    for _ in 0..rounds {
        let t0 = Instant::now();
        let p = unsafe { fork() };
        if p == 0 { unsafe { _exit(0) } }
        if p < 0 { return Err(format!("fork errno {}", errno())); }
        let t1 = Instant::now();
        let mut st = 0;
        if unsafe { waitpid(p, &mut st, 0) } != p || st != 0 { return Err(format!("wait of {p}: status {st:#x} errno {}", errno())); }
        f.push((t1 - t0).as_nanos() as u64);
        w.push(t1.elapsed().as_nanos() as u64);
    }
    f.sort_unstable();
    w.sort_unstable();
    Ok((f[rounds / 2], w[rounds / 2]))
}

fn case_forkscale() -> u32 {
    if std::env::args().nth(1).as_deref() != Some("forkscale") {
        println!("forkscale: SKIP (runs by name: suite forkscale)");
        return 0;
    }
    const LEVELS: [usize; 3] = [1000, 4000, 16000];
    let mut fds = [0i32; 2];
    if unsafe { pipe(fds.as_mut_ptr()) } != 0 { return fail("forkscale", format!("pipe errno {}", errno())); }
    let mut pids: Vec<i32> = Vec::with_capacity(LEVELS[2]);
    let mut rows: Vec<(usize, u64, u64)> = vec![];
    let mut err = String::new();
    for want in LEVELS {
        while pids.len() < want {
            let p = unsafe { fork() };
            if p == 0 {
                unsafe {
                    close(fds[1]);
                    let mut b = 0u8;
                    while read(fds[0], &mut b, 1) > 0 {}
                    _exit(0);
                }
            }
            if p < 0 { break; }
            pids.push(p);
        }
        // The table is full at the last level: leave room for the samples.
        if pids.len() < want {
            for _ in 0..8 {
                if let Some(p) = pids.pop() { unsafe { kill(p, 9); waitpid(p, core::ptr::null_mut(), 0); } }
            }
        }
        let before = forkscale_stamps();
        let sample = forkscale_sample(500);
        forkscale_phases(pids.len(), 500, before);
        match sample {
            Ok((f, w)) => { println!("forkscale: {} sleepers: fork {f} ns, exit+wait {w} ns (medians)", pids.len()); rows.push((pids.len(), f, w)); }
            Err(e) => { err = e; break; }
        }
    }
    // Everything exits at once: the time per process, collected with wait(-1).
    let t0 = Instant::now();
    unsafe { close(fds[1]); close(fds[0]); }
    let mut reaped = 0usize;
    while unsafe { waitpid(-1, core::ptr::null_mut(), 0) } > 0 { reaped += 1; }
    let end = t0.elapsed();
    println!("forkscale: teardown {reaped} in {:.2} s, {} ns each", end.as_secs_f32(), end.as_nanos() as u64 / reaped.max(1) as u64);
    if !err.is_empty() { return fail("forkscale", err); }
    let (a, b) = (rows[0], rows[rows.len() - 1]);
    let m = format!("{} -> {} sleepers: fork {} -> {} ns, exit+wait {} -> {} ns, reaped {reaped}/{}", a.0, b.0, a.1, b.1, a.2, b.2, pids.len());
    if b.0 >= 10000 && reaped == pids.len() && b.1 * 2 <= a.1 * 3 && b.2 * 2 <= a.2 * 3 { pass("forkscale", m) } else { fail("forkscale", m) }
}

fn main() {
    let want = std::env::args().nth(1);
    let cases: [(&str, fn() -> u32); 10] = [
        ("limits", case_limits), ("loops", case_loops), ("mounts", case_mounts), ("ptys", case_ptys),
        ("devpts", case_devpts), ("threads", case_threads), ("procs", case_procs),
        ("tasktab", case_tasktab), ("tasktabinj", case_tasktab_inject),
        ("forkscale", case_forkscale),
    ];
    let mut fails = 0;
    let mut ran = 0;
    for (n, f) in cases {
        if want.as_deref().map_or(true, |w| w == n) { fails += f(); ran += 1; }
    }
    if ran == 0 { fails += fail("args", "no such case".into()); }
    if fails == 0 { println!("TASKMAXTEST: PASS"); } else { println!("TASKMAXTEST: FAIL {fails}"); }
    std::process::exit(fails as i32);
}
