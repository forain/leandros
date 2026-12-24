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
//!   timertid -- a timer that signals a thread stays silent once the thread is gone, also when the number is in use again
//!   ttygroup -- a terminal signals its foreground group only, not a group of another session that got the number later
//!   timerexec -- execve ends the timers of timer_create(2) and keeps those of setitimer(2)
//!   mqexec   -- a registration of mq_notify(3) is for the program that made it
//!   exitexec -- a child's exit signal is for the program that made it, a later one gets SIGCHLD
//!   pdeath   -- PR_SET_PDEATHSIG is cleared by a change of the user, and sent by who may send it
//!   nskill   -- a process of a pid namespace reaches nobody outside it, and the namespace ends with its init
//!   vtsession -- a virtual terminal is nobody's once its session leader ended
//!   kvmexec  -- a virtual machine doesn't work in the next program (needs /dev/kvm; run by suite kvm)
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

#[repr(C)]
struct SigEvent { value: u64, signo: i32, notify: i32, tid: i32, pad: [i32; 11] }
#[repr(C)]
struct ITimer { interval: [i64; 2], value: [i64; 2] }

#[cfg(target_arch = "x86_64")]
mod nr { pub const TIMER_CREATE: i64 = 222; pub const TIMER_SETTIME: i64 = 223; pub const GETTID: i64 = 186; pub const CLONE: i64 = 56; pub const TIMER_DELETE: i64 = 226; }
#[cfg(target_arch = "aarch64")]
mod nr { pub const TIMER_CREATE: i64 = 107; pub const TIMER_SETTIME: i64 = 110; pub const GETTID: i64 = 178; pub const CLONE: i64 = 220; pub const TIMER_DELETE: i64 = 111; }

extern "C" {
    fn setuid(u: u32) -> i32;
    fn setitimer(which: i32, new: *const [i64; 4], old: *mut [i64; 4]) -> i32;
    fn mq_open(name: *const u8, flags: i32, ...) -> i32;
    fn mq_unlink(name: *const u8) -> i32;
    fn mq_send(q: i32, b: *const u8, n: usize, prio: u32) -> i32;
    fn mq_notify(q: i32, ev: *const SigEvent) -> i32;
    fn fcntl(fd: i32, cmd: i32, ...) -> i32;
    fn signal(sig: i32, h: usize) -> usize;
    fn posix_openpt(flags: i32) -> i32;
    fn grantpt(fd: i32) -> i32;
    fn unlockpt(fd: i32) -> i32;
    fn ptsname(fd: i32) -> *const u8;
    fn open(p: *const u8, flags: i32, ...) -> i32;
    fn ioctl(fd: i32, req: u64, ...) -> i32;
    fn pipe(f: *mut i32) -> i32;
    fn read(fd: i32, b: *mut u8, n: usize) -> isize;
    fn write(fd: i32, b: *const u8, n: usize) -> isize;
}

fn ms(n: u64) { std::thread::sleep(std::time::Duration::from_millis(n)); }

/// A one-shot timer that sends `signo` in `ms` to thread `tid`, or to the process (0). The timer's id.
fn timer_in(ms: i64, signo: i32, tid: i32) -> Option<i64> {
    let ev = SigEvent { value: 0, signo, notify: if tid == 0 { 0 } else { 4 }, tid, pad: [0; 11] };
    let mut id = 0i64;
    if unsafe { syscall(nr::TIMER_CREATE, 1i64, &ev as *const SigEvent, &mut id as *mut i64) } != 0 { return None; }
    let v = ITimer { interval: [0, 0], value: [ms / 1000, ms % 1000 * 1_000_000] };
    (unsafe { syscall(nr::TIMER_SETTIME, id, 0i64, &v as *const ITimer, 0i64) } == 0).then_some(id)
}

/// A child with pid `want` that runs `f`; its pid, or -errno.
fn child_as(want: i32, f: impl FnOnce()) -> i64 {
    let tids = [want];
    let a = CloneArgs { exit_signal: 17, set_tid: tids.as_ptr() as u64, set_tid_size: 1, ..Default::default() };
    for _ in 0..50 {
        let r = unsafe { syscall(SYS_CLONE3, &a as *const CloneArgs, std::mem::size_of::<CloneArgs>()) };
        if r == 0 { f(); unsafe { _exit(0) } }
        if r > 0 { return r; }
        if errno() != 17 { return -(errno() as i64); }
        ms(20); // the number is not free yet
    }
    -17
}

/// The exit code of child `p`, or 1000 + the signal that ended it.
fn result(p: i32) -> i32 {
    let mut st = 0;
    if unsafe { waitpid(p, &mut st, 0) } != p { return -1; }
    if st & 0x7f != 0 { 1000 + (st & 0x7f) } else { st >> 8 & 0xff }
}

/// Runs this program again, as `what` with descriptor `fd`.
fn exec_self(what: &str, fd: i32) -> ! {
    use std::os::unix::process::CommandExt;
    let _ = std::process::Command::new("/proc/self/exe").arg(format!("@{what}")).arg(fd.to_string()).exec();
    unsafe { _exit(99) }
}

/// What the program run by `exec_self` does; its exit code.
fn second(what: &str, fd: i32) -> i32 {
    match what {
        // Whatever the first program left behind had time to arrive.
        "sleep" => { ms(700); 0 }
        "mq" => {
            let b = [1u8];
            if unsafe { write(fd, b.as_ptr(), 1) } != 1 { return 1; }
            ms(700);
            0
        }
        "reap" => {
            let mut st = 0;
            let p = unsafe { waitpid(-1, &mut st, 0x4000_0000 /* __WALL */) };
            if p > 0 && st == 0 { 0 } else { 2 }
        }
        "kvm" => unsafe {
            // KVM_CREATE_VCPU and KVM_CHECK_EXTENSION of a machine the program before made: EIO.
            let a = (ioctl(fd, 0xAE41, 0usize), errno());
            let b = (ioctl(fd, 0xAE03, 0usize), errno());
            if a == (-1, 5) && b == (-1, 5) { 0 } else { 3 }
        },
        _ => 98,
    }
}

fn case_timertid() -> u32 {
    let (tx, rx) = std::sync::mpsc::channel();
    let t = std::thread::spawn(move || {
        let tid = unsafe { syscall(nr::GETTID) } as i32;
        let _ = tx.send((tid, timer_in(500, 10, tid)));
    });
    let Ok((tid, Some(id))) = rx.recv() else { return fail("timertid", format!("timer_create errno {}", errno())) };
    let _ = t.join();
    let p = child_as(tid, || ms(1200));
    if p != tid as i64 { return fail("timertid", format!("no process with number {tid}: {p}")); }
    let r = result(tid);
    let del = unsafe { syscall(nr::TIMER_DELETE, id) };
    if r == 0 && del == 0 { pass("timertid", format!("{tid} was left alone")) } else { fail("timertid", format!("process {tid} ended with {r}, timer_delete {del}")) }
}

fn case_ttygroup() -> u32 {
    let m = unsafe { posix_openpt(0o2) };
    if m < 0 || unsafe { grantpt(m) != 0 || unlockpt(m) != 0 } { return fail("ttygroup", format!("openpt errno {}", errno())); }
    let (mut up, mut dn) = ([0i32; 2], [0i32; 2]);
    unsafe { pipe(up.as_mut_ptr()); pipe(dn.as_mut_ptr()); }
    let mut b = [0u8; 4];
    // The session: its foreground group is one process, which ends.
    let s = unsafe { fork() };
    if s == 0 {
        unsafe {
            setsid();
            let t = open(ptsname(m), 0o2);
            if t < 0 || ioctl(t, 0x540E, 0i32) != 0 { _exit(1); }
            signal(22, 1); // SIGTTOU: ignored
            let g = fork();
            if g == 0 { setpgid(0, 0); pause(); _exit(0); }
            setpgid(g, g);
            if ioctl(t, 0x5410, &g as *const i32) != 0 { _exit(2); }
            killreap(g);
            write(up[1], g.to_ne_bytes().as_ptr(), 4);
            let mut z = [0u8; 1];
            read(dn[0], z.as_mut_ptr(), 1);
            _exit(0);
        }
    }
    unsafe { libc_close(up[1]); }
    if unsafe { read(up[0], b.as_mut_ptr(), 4) } != 4 { return fail("ttygroup", format!("session ended with {}", result(s))); }
    let g = i32::from_ne_bytes(b);
    // A session elsewhere gets the number; then the terminal has ^C and a new size.
    let p = child_as(g, || unsafe { signal(28, 0); setsid(); ms(900); });
    ms(300);
    let sz = [40u16, 100, 0, 0];
    let ok = unsafe { write(m, [3u8].as_ptr(), 1) == 1 && ioctl(m, 0x5414, &sz as *const [u16; 4]) == 0 };
    let r = if p == g as i64 { result(g) } else { -2 };
    unsafe { write(dn[1], [1u8].as_ptr(), 1); libc_close(m); }
    let sr = result(s);
    if p != g as i64 { return fail("ttygroup", format!("no process with number {g}: {p}")); }
    if ok && r == 0 && sr == 0 { pass("ttygroup", format!("group {g} of another session was left alone")) }
    else { fail("ttygroup", format!("process {g} ended with {r}, session with {sr}, write={ok}")) }
}
extern "C" { #[link_name = "close"] fn libc_close(fd: i32) -> i32; }

fn case_timerexec() -> u32 {
    let a = unsafe { fork() };
    if a == 0 { if timer_in(300, 10, 0).is_none() { unsafe { _exit(97) } } exec_self("sleep", 0); }
    let ra = result(a);
    // Of a thread, with a real-time signal.
    let b = unsafe { fork() };
    if b == 0 {
        let me = unsafe { syscall(nr::GETTID) } as i32;
        if timer_in(300, 40, me).is_none() { unsafe { _exit(97) } }
        exec_self("sleep", 0);
    }
    let rb = result(b);
    let c = unsafe { fork() };
    if c == 0 {
        let v = [0i64, 0, 0, 300_000];
        if unsafe { setitimer(0, &v, std::ptr::null_mut()) } != 0 { unsafe { _exit(97) } }
        exec_self("sleep", 0);
    }
    let rc = result(c);
    if (ra, rb, rc) == (0, 0, 1014) { pass("timerexec", "timer_create ends, setitimer goes on".into()) }
    else { fail("timerexec", format!("process timer {ra}, thread timer {rb}, setitimer {rc} (0, 0, 1014 expected)")) }
}

fn case_mqexec() -> u32 {
    let name = b"/pidwraptest\0";
    unsafe { mq_unlink(name.as_ptr()); }
    let q = unsafe { mq_open(name.as_ptr(), 0o2 | 0o100 | 0o4000, 0o600u32, 0usize) };
    if q < 0 { return fail("mqexec", format!("mq_open errno {}", errno())); }
    let mut up = [0i32; 2];
    unsafe { pipe(up.as_mut_ptr()); }
    let reg = |sig: i32| SigEvent { value: 0, signo: sig, notify: 0, tid: 0, pad: [0; 11] };
    // Without an execve the signal comes.
    let a = unsafe { fork() };
    if a == 0 { unsafe { let ev = reg(10); if mq_notify(q, &ev) != 0 { _exit(97); } write(up[1], [1u8].as_ptr(), 1); ms(900); _exit(0); } }
    let mut b = [0u8; 8192];
    let go = || unsafe { let mut z = [0u8; 1]; read(up[0], z.as_mut_ptr(), 1) == 1 && mq_send(q, [1u8].as_ptr(), 1, 0) == 0 };
    let sa = go();
    let ra = result(a);
    extern "C" { fn mq_receive(q: i32, b: *mut u8, n: usize, prio: *mut u32) -> isize; }
    unsafe { mq_receive(q, b.as_mut_ptr(), b.len(), std::ptr::null_mut()); }
    let c = unsafe { fork() };
    if c == 0 {
        unsafe {
            let ev = reg(10);
            fcntl(q, 2, 0i32); // F_SETFD: stays open, and with it the registration
            fcntl(up[1], 2, 0i32);
            if mq_notify(q, &ev) != 0 { _exit(97); }
        }
        exec_self("mq", up[1]);
    }
    let sc = go();
    let rc = result(c);
    unsafe { libc_close(q); mq_unlink(name.as_ptr()); }
    if sa && sc && (ra, rc) == (1010, 0) { pass("mqexec", "the next program is not signalled".into()) }
    else { fail("mqexec", format!("sent={sa}/{sc}, same program {ra}, next program {rc} (1010, 0 expected)")) }
}

fn case_exitexec() -> u32 {
    let run = |again: bool| {
        let p = unsafe { fork() };
        if p == 0 {
            // A child whose exit signal is SIGUSR1, which ends a process that doesn't expect it.
            let k = unsafe { syscall(nr::CLONE, 10u64, 0u64, 0u64, 0u64, 0u64) };
            if k == 0 { unsafe { ms(500); _exit(0) } }
            if k < 0 { unsafe { _exit(97) } }
            if again { exec_self("reap", 0); }
            unsafe { _exit(second("reap", 0)) }
        }
        result(p)
    };
    let (same, next) = (run(false), run(true));
    if (same, next) == (1010, 0) { pass("exitexec", "SIGCHLD after execve".into()) }
    else { fail("exitexec", format!("same program {same}, next program {next} (1010, 0 expected)")) }
}

fn case_pdeath() -> u32 {
    let p = unsafe { fork() };
    if p == 0 {
        let mut v = 0i32;
        unsafe {
            if prctl(1, 10u64) != 0 || prctl(2, &mut v as *mut i32) != 0 || v != 10 { _exit(1); }
            if setuid(1000) != 0 || prctl(2, &mut v as *mut i32) != 0 || v != 0 { _exit(2); }
            _exit(0);
        }
    }
    let cleared = result(p);
    // `drop`: the parent gives up root before it ends, its child does not.
    let orphan = |drop: bool| -> i32 {
        let (mut up, mut z) = ([0i32; 2], [0u8; 1]);
        unsafe { pipe(up.as_mut_ptr()); }
        let mid = unsafe { fork() };
        if mid == 0 {
            let mut rdy = [0i32; 2];
            unsafe { pipe(rdy.as_mut_ptr()); }
            let k = unsafe { fork() };
            if k == 0 {
                unsafe { prctl(1, 10u64); write(rdy[1], z.as_ptr(), 1); }
                ms(700);
                unsafe { write(up[1], z.as_ptr(), 1); _exit(0) }
            }
            unsafe { read(rdy[0], z.as_mut_ptr(), 1); if drop { setuid(1000); } _exit(0) }
        }
        unsafe { libc_close(up[1]); }
        reap(mid);
        // One byte from a child that lived on, the end of the pipe from one that didn't.
        let n = unsafe { read(up[0], z.as_mut_ptr(), 1) } as i32;
        unsafe { libc_close(up[0]); let mut st = 0; waitpid(-1, &mut st, 0); }
        n
    };
    let (may, may_not) = (orphan(false), orphan(true));
    if (cleared, may, may_not) == (0, 0, 1) { pass("pdeath", "cleared with the user, and only from who may send it".into()) }
    else { fail("pdeath", format!("cleared={cleared} from root={may} from another user={may_not} (0, 0, 1 expected)")) }
}

fn case_nskill() -> u32 {
    let outside = unsafe { fork() };
    if outside == 0 { ms(1500); unsafe { _exit(0) } }
    let mut p = [0i32; 2];
    unsafe { pipe(p.as_mut_ptr()); }
    const CLONE_NEWPID: u64 = 0x2000_0000;
    let init = unsafe { syscall(nr::CLONE, CLONE_NEWPID | 17, 0u64, 0u64, 0u64, 0u64) };
    if init < 0 { let e = errno(); killreap(outside); return fail("nskill", format!("clone errno {e}")); }
    if init == 0 {
        unsafe {
            if kill(outside, 0) != -1 || errno() != 3 { _exit(1); }
            if kill(outside, 9) != -1 || errno() != 3 { _exit(2); }
            // Everybody here: one process, not the init itself.
            let k = fork();
            if k == 0 { pause(); _exit(0); }
            if kill(-1, 9) != 0 || result(k) != 1009 { _exit(3); }
            // These end with the namespace; each holds the pipe.
            for _ in 0..40 { if fork() == 0 { libc_close(p[0]); pause(); _exit(0); } }
            _exit(0);
        }
    }
    let r = result(init as i32);
    unsafe { libc_close(p[1]); }
    let mut z = [0u8; 1];
    let eof = unsafe { read(p[0], z.as_mut_ptr(), 1) } == 0;
    unsafe { libc_close(p[0]); }
    let o = result(outside);
    if r == 0 && eof && o == 0 { pass("nskill", "only processes of the namespace are reached".into()) }
    else { fail("nskill", format!("init ended with {r}, all gone={eof}, process outside with {o}")) }
}

/// State, session and controlling terminal of process `pid`, of /proc/<pid>/stat.
fn stat_of(pid: i32) -> Option<(char, i32, i32)> {
    let t = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let mut f = t.rsplit_once(')')?.1.split_whitespace();
    Some((f.next()?.chars().next()?, f.nth(2)?.parse().ok()?, f.next()?.parse().ok()?))
}

fn case_vtsession() -> u32 {
    // The last one there is. init keeps a login on it, which would take the terminal back as soon as it is hung up:
    // it is stopped meanwhile.
    const VT: &[u8] = b"/dev/tty6\0";
    const VT_DEV: i32 = 4 << 8 | 6;
    const O_NOCTTY: i32 = 0o400;
    let login = std::fs::read_dir("/proc").into_iter().flatten().flatten()
        .filter_map(|e| e.file_name().to_str()?.parse::<i32>().ok())
        .find(|&p| matches!(stat_of(p), Some((_, sid, tty)) if sid == p && tty == VT_DEV));
    if let Some(l) = login {
        unsafe { kill(l, 19); }
        let mut n = 0;
        while stat_of(l).map(|s| s.0) != Some('T') {
            n += 1;
            if n > 100 { unsafe { kill(l, 18); } return fail("vtsession", format!("login {l} does not stop: {:?}", stat_of(l))); }
            ms(20);
        }
    }
    // A session that takes the terminal and ends: its number and what it ended with. `force`: also from another session.
    let take = |force: i32| {
        let c = unsafe { fork() };
        if c == 0 {
            unsafe {
                setsid();
                let t = open(VT.as_ptr(), 0o2 | O_NOCTTY);
                if t < 0 { _exit(100 + errno()); }
                if ioctl(t, 0x540E, force) != 0 { _exit(errno()); }
                let mut s = 0i32;
                if ioctl(t, 0x5429, &mut s as *mut i32) != 0 || s != getpid() { _exit(99); }
                _exit(0);
            }
        }
        (c, result(c))
    };
    // The login's, if there is one: with force. The second one without: the terminal has to be nobody's.
    let (sid, a) = take(login.is_some() as i32);
    // TIOCGSID: no session, or at least not the one that ended.
    let t = unsafe { open(VT.as_ptr(), 0o2 | O_NOCTTY) };
    let mut s = 0i32;
    let asked = unsafe { ioctl(t, 0x5429, &mut s as *mut i32) } == 0;
    unsafe { libc_close(t); }
    let (_, b) = take(0);
    // It finds its terminal hung up and ends; init starts the next one.
    if let Some(l) = login { unsafe { kill(l, 18); } }
    if (a, b, asked, s == sid) == (0, 0, true, false) { pass("vtsession", "the next session gets the terminal".into()) }
    else { fail("vtsession", format!("first session {a}, second {b} (0, 0 expected; an errno of TIOCSCTTY, 100 + that of open, 99: \
                                      not its terminal), TIOCGSID worked: {asked}, session {s} after {sid}, login {login:?}")) }
}

fn case_kvmexec() -> u32 {
    let c = unsafe { fork() };
    if c == 0 {
        unsafe {
            let k = open(b"/dev/kvm\0".as_ptr(), 0o2);
            if k < 0 { _exit(50); }
            let vm = ioctl(k, 0xAE01, 0usize);
            if vm < 0 || ioctl(vm, 0xAE03, 0usize) < 0 { _exit(51); }
            fcntl(vm, 2, 0i32);
            exec_self("kvm", vm);
        }
    }
    match result(c) {
        0 => pass("kvmexec", "the machine stays with its program".into()),
        50 => fail("kvmexec", "no /dev/kvm".into()),
        r => fail("kvmexec", format!("ended with {r}")),
    }
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if let Some(w) = args.get(1).and_then(|a| a.strip_prefix('@')) {
        std::process::exit(second(w, args.get(2).and_then(|f| f.parse().ok()).unwrap_or(-1)));
    }
    // Orphaned grandchildren (case wrap) must reparent to us, not init, so killreap() collects them and no pid,
    // pgid or sid stays held until init's 250 ms poll reaps them (case full).
    let sub = unsafe { prctl(36 /* PR_SET_CHILD_SUBREAPER */, 1u64, 0u64, 0u64, 0u64) };
    let which = std::env::args().nth(1);
    let cases: [(&str, fn() -> u32); 14] = [("sysctl", case_sysctl), ("wrap", case_wrap), ("full", case_full), ("settid", case_settid), ("pidfd", case_pidfd),
        ("timertid", case_timertid), ("ttygroup", case_ttygroup), ("timerexec", case_timerexec), ("mqexec", case_mqexec),
        ("exitexec", case_exitexec), ("pdeath", case_pdeath), ("nskill", case_nskill), ("vtsession", case_vtsession), ("kvmexec", case_kvmexec)];
    let mut failures = if sub == 0 { 0 } else { fail("subreaper", format!("prctl errno {}", errno())) };
    let mut ran = 0;
    for (n, f) in cases {
        // Its suite has the device.
        if which.as_deref().map_or(n != "kvmexec", |w| w == n) { failures += f(); ran += 1; }
    }
    if ran == 0 { failures += fail("args", "no such case".into()); }
    if failures == 0 { println!("PIDWRAPTEST: PASS"); } else { println!("PIDWRAPTEST: FAIL {failures}"); }
    std::process::exit(failures as i32);
}
