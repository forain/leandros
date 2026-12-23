//! pidwraptest -- kernel.pid_max is a writable sysctl and pids wrap at it (lane pidwrap).
//!
//!   sysctl   -- /proc/sys/kernel/pid_max reads, writes and rejects out-of-range values (EINVAL)
//!   wrap     -- 3000 fork+reap cycles at pid_max=400: every pid is < pid_max, >= 300 once wrapped,
//!               at least 3 wraps happen, and no pid, pgid or sid that is still live (including
//!               a dead group leader whose member survives, a dead session leader whose member
//!               survives, and an unreaped zombie) is ever handed out
//!   full     -- with every pid in use fork fails with EAGAIN, and works again after the children are reaped
//!   pidfd    -- a pidfd names its process only: ESRCH and POLLHUP after the reap, also when the number is in use again
//!   settid   -- clone3 set_tid: claims a free pid, EEXIST for a live one, EINVAL at/after pid_max
//!
//! Prints `<case>: PASS|FAIL ...` and `PIDWRAPTEST: PASS` or `PIDWRAPTEST: FAIL n`; the exit status is the
//! failure count. Needs root. Restores pid_max when done.
//!
//! usage: pidwraptest [case]    (default: all cases)

use std::collections::BTreeSet;

extern "C" {
    fn fork() -> i32;
    fn waitpid(pid: i32, status: *mut i32, options: i32) -> i32;
    fn getpid() -> i32;
    fn setsid() -> i32;
    fn setpgid(pid: i32, pgid: i32) -> i32;
    fn kill(pid: i32, sig: i32) -> i32;
    fn pause() -> i32;
    fn _exit(code: i32) -> !;
    fn syscall(n: i64, ...) -> i64;
    fn prctl(option: i32, ...) -> i32;
    fn __errno_location() -> *mut i32;
}

const EAGAIN: i32 = 11;
const SYS_CLONE3: i64 = 435;
const LO: i32 = 400;

fn pass(c: &str, m: String) -> u32 { println!("{c}: PASS {m}"); 0 }
fn fail(c: &str, m: String) -> u32 { println!("{c}: FAIL {m}"); 1 }
fn errno() -> i32 { unsafe { *__errno_location() } }
fn rd_max() -> Option<u64> { std::fs::read_to_string("/proc/sys/kernel/pid_max").ok()?.trim().parse().ok() }
fn wr_max(v: &str) -> std::io::Result<()> { std::fs::write("/proc/sys/kernel/pid_max", v) }

/// Every pid, pgid and sid in /proc.
fn live_ids() -> BTreeSet<i32> {
    let mut s = BTreeSet::new();
    if let Ok(d) = std::fs::read_dir("/proc") {
        for e in d.flatten() {
            let Some(pid) = e.file_name().to_str().and_then(|n| n.parse::<i32>().ok()) else { continue };
            s.insert(pid);
            if let Ok(st) = std::fs::read_to_string(format!("/proc/{pid}/stat")) {
                if let Some(rest) = st.rsplit_once(") ").map(|x| x.1) {
                    let f: Vec<&str> = rest.split(' ').collect();
                    for i in [2usize, 3] { if let Some(v) = f.get(i).and_then(|x| x.parse::<i32>().ok()) { s.insert(v); } }
                }
            }
        }
    }
    s
}

/// Child that runs `f` then sleeps until killed.
fn spawn_sleeper(f: impl FnOnce()) -> i32 {
    let p = unsafe { fork() };
    if p == 0 { f(); loop { unsafe { pause(); } } }
    p
}

fn reap(pid: i32) { let mut st = 0; unsafe { waitpid(pid, &mut st, 0); } }
fn killreap(pid: i32) { unsafe { kill(pid, 9); } reap(pid); }

fn case_sysctl() -> u32 {
    let Some(orig) = rd_max() else { return fail("sysctl", "cannot read pid_max".into()) };
    let ok = wr_max("1000\n").is_ok() && rd_max() == Some(1000);
    let bad_lo = wr_max("10").is_err();
    let bad_hi = wr_max("4194305").is_err();
    let bad_txt = wr_max("abc").is_err();
    let _ = wr_max(&orig.to_string());
    if ok && bad_lo && bad_hi && bad_txt && rd_max() == Some(orig) {
        pass("sysctl", format!("write/read ok, out-of-range rejected, restored {orig}"))
    } else {
        fail("sysctl", format!("ok={ok} bad_lo={bad_lo} bad_hi={bad_hi} bad_txt={bad_txt}"))
    }
}

fn case_wrap() -> u32 {
    let orig = rd_max().unwrap_or(4194304);
    if wr_max(&LO.to_string()).is_err() { return fail("wrap", "cannot set pid_max".into()); }
    // Dead group leader whose member survives.
    let (mut pipe_l, mut pipe_s) = ([0i32; 2], [0i32; 2]);
    extern "C" { fn pipe(f: *mut i32) -> i32; fn read(fd: i32, b: *mut u8, n: usize) -> isize; fn write(fd: i32, b: *const u8, n: usize) -> isize; }
    unsafe { pipe(pipe_l.as_mut_ptr()); pipe(pipe_s.as_mut_ptr()); }
    let leader = unsafe { fork() };
    if leader == 0 {
        unsafe { setpgid(0, 0); }
        let m = spawn_sleeper(|| {});
        let b = m.to_ne_bytes();
        unsafe { write(pipe_l[1], b.as_ptr(), 4); _exit(0); }
    }
    reap(leader);
    let mut b = [0u8; 4];
    unsafe { read(pipe_l[0], b.as_mut_ptr(), 4); }
    let member = i32::from_ne_bytes(b);
    // Dead session leader whose member survives.
    let sl = unsafe { fork() };
    if sl == 0 {
        unsafe { setsid(); }
        let n = spawn_sleeper(|| {});
        let b = n.to_ne_bytes();
        unsafe { write(pipe_s[1], b.as_ptr(), 4); _exit(0); }
    }
    reap(sl);
    unsafe { read(pipe_s[0], b.as_mut_ptr(), 4); }
    let smember = i32::from_ne_bytes(b);
    // Unreaped zombie.
    let zombie = unsafe { fork() };
    if zombie == 0 { unsafe { _exit(0); } }
    // Long-lived session leader and plain sleeper.
    let sess = spawn_sleeper(|| unsafe { setsid(); });
    std::thread::sleep(std::time::Duration::from_millis(200));

    let mut protected = live_ids();
    for p in [leader, sl, member, smember, zombie, sess] { protected.insert(p); }
    let (mut prev, mut wraps, mut bad_hi, mut bad_lo, mut reused, mut errs) = (0i32, 0u32, 0u32, 0u32, 0u32, 0u32);
    let mut seen_wrapped = false;
    let mut last_bad = String::new();
    for _ in 0..3000 {
        let p = unsafe { fork() };
        if p == 0 { unsafe { _exit(0); } }
        if p < 0 { errs += 1; last_bad = format!("fork errno {}", errno()); continue; }
        if p >= LO { bad_hi += 1; last_bad = format!("pid {p} >= pid_max"); }
        if prev != 0 && p < prev { wraps += 1; seen_wrapped = true; }
        if seen_wrapped && p < 300 { bad_lo += 1; last_bad = format!("pid {p} < 300 after wrap"); }
        if protected.contains(&p) { reused += 1; last_bad = format!("live id {p} reused"); }
        prev = p;
        reap(p);
    }
    for p in [member, smember, sess] { killreap(p); }
    reap(zombie);
    let _ = wr_max(&orig.to_string());
    if bad_hi == 0 && bad_lo == 0 && reused == 0 && errs == 0 && wraps >= 3 && [leader, sl, member, smember, zombie, sess].iter().all(|&p| p > 0) {
        pass("wrap", format!("3000 forks, {wraps} wraps, {} protected ids never reused", protected.len()))
    } else {
        fail("wrap", format!("wraps={wraps} pid>=max={bad_hi} pid<300={bad_lo} reused={reused} errs={errs} last={last_bad}"))
    }
}

fn case_full() -> u32 {
    let orig = rd_max().unwrap_or(4194304);
    if wr_max(&LO.to_string()).is_err() { return fail("full", "cannot set pid_max".into()); }
    let mut kids = Vec::new();
    let mut e = 0;
    for _ in 0..1000 {
        let p = spawn_sleeper(|| {});
        if p < 0 { e = errno(); break; }
        kids.push(p);
    }
    let distinct: BTreeSet<i32> = kids.iter().copied().collect();
    let in_range = kids.iter().all(|&p| p < LO);
    for &p in &kids { unsafe { kill(p, 9); } }
    // Zombies keep their pids until reaped: still full.
    let still = unsafe { fork() };
    let still_e = errno();
    if still == 0 { unsafe { _exit(0); } }
    if still > 0 { reap(still); }
    for &p in &kids { reap(p); }
    let again = unsafe { fork() };
    if again == 0 { unsafe { _exit(0); } }
    if again > 0 { reap(again); }
    let _ = wr_max(&orig.to_string());
    if e == EAGAIN && in_range && distinct.len() == kids.len() && kids.len() >= 80 && still < 0 && still_e == EAGAIN && again > 0 {
        pass("full", format!("{} children, then EAGAIN; recovered after reap", kids.len()))
    } else {
        fail("full", format!("errno={e} kids={} distinct={} in_range={in_range} still={still}/{still_e} again={again}", kids.len(), distinct.len()))
    }
}

#[repr(C)]
#[derive(Default)]
struct CloneArgs { flags: u64, pidfd: u64, child_tid: u64, parent_tid: u64, exit_signal: u64, stack: u64, stack_size: u64, tls: u64, set_tid: u64, set_tid_size: u64, cgroup: u64 }

/// clone3 with set_tid = want: the child's pid, or -errno. The child exits with 0 when getpid()==want.
fn clone3_settid(want: i32) -> i64 {
    let tids = [want];
    let a = CloneArgs { exit_signal: 17, set_tid: tids.as_ptr() as u64, set_tid_size: 1, ..Default::default() };
    let r = unsafe { syscall(SYS_CLONE3, &a as *const CloneArgs, std::mem::size_of::<CloneArgs>()) };
    if r == 0 { unsafe { _exit(if getpid() == want { 0 } else { 1 }) } }
    if r < 0 { -(errno() as i64) } else { r }
}

fn case_settid() -> u32 {
    let orig = rd_max().unwrap_or(4194304);
    if wr_max(&LO.to_string()).is_err() { return fail("settid", "cannot set pid_max".into()); }
    let live = live_ids();
    let want = (350..LO - 1).find(|p| !live.contains(p)).unwrap_or(0);
    let mut f = 0;
    let mut note = String::new();
    // A parked claim of a live pid: spawn a sleeper with set_tid and try it again.
    let tids = [want];
    let a = CloneArgs { exit_signal: 17, set_tid: tids.as_ptr() as u64, set_tid_size: 1, ..Default::default() };
    let r = unsafe { syscall(SYS_CLONE3, &a as *const CloneArgs, std::mem::size_of::<CloneArgs>()) };
    if r == 0 { loop { unsafe { pause(); } } }
    if r != want as i64 { f += 1; note += &format!(" first={r}"); }
    let dup = clone3_settid(want);
    if dup != -17 { f += 1; note += &format!(" dup={dup}"); }
    let hi = clone3_settid(LO);
    if hi != -22 { f += 1; note += &format!(" at_max={hi}"); }
    if r > 0 { killreap(r as i32); }
    let again = clone3_settid(want);
    if again != want as i64 { f += 1; note += &format!(" reuse={again}"); } else { reap(again as i32); }
    let _ = wr_max(&orig.to_string());
    if f == 0 { pass("settid", format!("claimed {want}, EEXIST live, EINVAL at pid_max, reusable after reap")) }
    else { fail("settid", format!("want={want}{note}")) }
}

fn case_pidfd() -> u32 {
    const PIDFD_OPEN: i64 = 434;
    const PIDFD_SEND_SIGNAL: i64 = 424;
    const PIDFD_GETFD: i64 = 438;
    let mut f = 0;
    let mut note = String::new();
    let mut check = |ok: bool, what: String| if !ok { f += 1; note += " "; note += &what; };
    let spawn = |tids: Option<[i32; 1]>| -> i64 {
        let mut a = CloneArgs { exit_signal: 17, ..Default::default() };
        if let Some(t) = &tids { a.set_tid = t.as_ptr() as u64; a.set_tid_size = 1; }
        let r = unsafe { syscall(SYS_CLONE3, &a as *const CloneArgs, std::mem::size_of::<CloneArgs>()) };
        if r == 0 { loop { unsafe { pause(); } } }
        r
    };
    let neg = |r: i64| if r < 0 { -(errno() as i64) } else { r };
    let hup = |fd: i64| -> i16 {
        #[repr(C)]
        struct P { fd: i32, events: i16, revents: i16 }
        extern "C" { fn poll(p: *mut P, n: u64, ms: i32) -> i32; }
        let mut p = P { fd: fd as i32, events: 1, revents: 0 };
        unsafe { poll(&mut p, 1, 0); }
        p.revents
    };
    let first = spawn(None);
    if first <= 0 { return fail("pidfd", format!("clone3 {}", neg(first))); }
    let fd = unsafe { syscall(PIDFD_OPEN, first, 0u64) };
    check(fd >= 0, format!("open={}", neg(fd)));
    check(hup(fd) == 0, "live process reads as gone".into());
    check(unsafe { syscall(PIDFD_SEND_SIGNAL, fd, 0u64, 0u64, 0u64) } == 0, "live signal 0".into());
    killreap(first as i32);
    let second = spawn(Some([first as i32]));
    check(second == first, format!("second={}", neg(second)));
    if second == first {
        let sig = neg(unsafe { syscall(PIDFD_SEND_SIGNAL, fd, 9u64, 0u64, 0u64) });
        check(sig == -3, format!("signal={sig}"));
        let get = neg(unsafe { syscall(PIDFD_GETFD, fd, 0u64, 0u64) });
        check(get == -3, format!("getfd={get}"));
        let ev = hup(fd);
        check(ev & 0x11 == 0x11, format!("poll={ev:#x}"));
        // The process of that number is untouched, and a pidfd of its own works.
        let own = unsafe { syscall(PIDFD_OPEN, second, 0u64) };
        check(own >= 0 && hup(own) == 0, "own pidfd".into());
        check(unsafe { syscall(PIDFD_SEND_SIGNAL, own, 0u64, 0u64, 0u64) } == 0, "own signal 0".into());
        killreap(second as i32);
    }
    if f == 0 { pass("pidfd", "names one process".into()) } else { fail("pidfd", note) }
}

fn main() {
    // Orphaned grandchildren (case wrap) must reparent to us, not init, so killreap() collects them and no pid,
    // pgid or sid stays held until init's 250 ms poll reaps them (case full).
    let sub = unsafe { prctl(36 /* PR_SET_CHILD_SUBREAPER */, 1u64, 0u64, 0u64, 0u64) };
    let which = std::env::args().nth(1);
    let cases: [(&str, fn() -> u32); 5] = [("sysctl", case_sysctl), ("wrap", case_wrap), ("full", case_full), ("settid", case_settid), ("pidfd", case_pidfd)];
    let mut failures = if sub == 0 { 0 } else { fail("subreaper", format!("prctl errno {}", errno())) };
    let mut ran = 0;
    for (n, f) in cases {
        if which.as_deref().map_or(true, |w| w == n) { failures += f(); ran += 1; }
    }
    if ran == 0 { failures += fail("args", "no such case".into()); }
    if failures == 0 { println!("PIDWRAPTEST: PASS"); } else { println!("PIDWRAPTEST: FAIL {failures}"); }
    std::process::exit(failures as i32);
}
