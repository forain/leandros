//! pidfd_open / waitid / pidfd_send_signal / CLONE_PIDFD / pidfd_getfd, and the inet-socket sharing cases that came
//! with them.

use crate::sys::*;
use libc::{EBADF, ECHILD, EAGAIN, EINVAL, ESRCH, FD_CLOEXEC, POLLIN};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicPtr, Ordering::SeqCst};
use std::sync::Mutex;

fn waitid(idtype: u32, id: c_int, si: &mut libc::siginfo_t, opts: c_int) -> c_int {
    unsafe { libc::waitid(idtype as libc::idtype_t, id as libc::id_t, si, opts) }
}
fn raw_waitid(idtype: u32, id: c_int, si: &mut libc::siginfo_t, opts: c_int) -> c_int {
    unsafe { libc::syscall(libc::SYS_waitid, idtype, id, si as *mut libc::siginfo_t, opts, 0usize) as c_int }
}

static IDLE_TID: AtomicI32 = AtomicI32::new(0);

pub fn pidfd_open_errors() {
    let n = "pidfd_open_errors";
    set_errno(0);
    let r1 = pidfd_open(getpid(), 1);
    let e1 = errno();
    set_errno(0);
    let r2 = pidfd_open(0, 0);
    let e2 = errno();
    set_errno(0);
    let r3 = pidfd_open(0x3ffffff0, 0);
    let e3 = errno();
    IDLE_TID.store(0, SeqCst);
    let _idle = std::thread::spawn(|| {
        IDLE_TID.store(gettid(), SeqCst);
        loop { unsafe { libc::pause(); } }
    });
    while IDLE_TID.load(SeqCst) == 0 { usleep(1000); }
    set_errno(0);
    let r4 = pidfd_open(IDLE_TID.load(SeqCst), 0);
    let e4 = errno();
    let me = pidfd_open(getpid(), 0);
    let fdfl = if me >= 0 { unsafe { libc::fcntl(me, libc::F_GETFD) } } else { -1 };
    if r1 < 0 && e1 == EINVAL && r2 < 0 && e2 == EINVAL && r3 < 0 && e3 == ESRCH && r4 < 0 && e4 == EINVAL
        && me >= 0 && (fdfl & FD_CLOEXEC) != 0 { pass(n); }
    else {
        fail!(n, "flags {}/{} pid0 {}/{} nopid {}/{} thread {}/{} self {} cloexec {}",
              r1, strerror(e1), r2, strerror(e2), r3, strerror(e3), r4, strerror(e4), me, fdfl);
    }
    if me >= 0 { close(me); }
}

pub fn pidfd_poll_exit() {
    let n = "pidfd_poll_exit";
    let c = spawn_sleeper(300, 5);
    let fd = pidfd_open(c, 0);
    if fd < 0 { fail!(n, "pidfd_open: {}", strerror(errno())); waitpid(c, None, 0); return; }
    let mut pf = libc::pollfd { fd, events: POLLIN, revents: 0 };
    let early = unsafe { libc::poll(&mut pf, 1, 0) };
    let w0 = waitpid(c, None, libc::WNOHANG);
    let t0 = now_ms();
    let r = unsafe { libc::poll(&mut pf, 1, 10000) };
    let dt = now_ms() - t0;
    let mut st = 0;
    let w = waitpid(c, Some(&mut st), libc::WNOHANG); // what tokio does on POLLIN
    let mut pf2 = libc::pollfd { fd, events: POLLIN, revents: 0 };
    let after = unsafe { libc::poll(&mut pf2, 1, 0) };
    if early == 0 && w0 == 0 && r == 1 && (pf.revents & POLLIN) != 0 && dt >= 150 && w == c
        && wifexited(st) && wexitstatus(st) == 5 && after == 1 && (pf2.revents & POLLIN) != 0 {
        say!("{}: readable after {} ms\n", n, dt);
        pass(n);
    } else {
        fail!(n, "early={} w0={} poll={} rev={} dt={} waitpid={} st={} after={}", early, w0, r, hx(pf.revents as u16 as u64), dt, w, hx(st as u32 as u64), after);
        if w != c { waitpid(c, None, 0); }
    }
    close(fd);
}

// pidfd_wake_conmon: podman's WaitForExit shape (c127). A "conmon" child lives 300 ms, forks a grandchild that lives
// 200 ms and waitpid(-1)s until ECHILD. Watchers ppoll(pidfd, 250 ms) in a loop under Go-style SIGURG preemption plus
// fork/exit and socket churn. A pidfd may become readable only once the process has exited: never while /proc/<pid>
// shows it alive, never while waitid(P_PIDFD, WNOHANG|WNOWAIT) says running, and not before the grandchild is gone;
// revents must be exactly POLLIN.
const PW_WATCHERS: usize = 4;
static PW_STOP: AtomicBool = AtomicBool::new(false);
static PW_TID_OK: [AtomicI32; PW_WATCHERS] = [AtomicI32::new(0), AtomicI32::new(0), AtomicI32::new(0), AtomicI32::new(0)];
static PW_KTID: [AtomicI32; PW_WATCHERS] = [AtomicI32::new(0), AtomicI32::new(0), AtomicI32::new(0), AtomicI32::new(0)];
static PW_BAD: AtomicBool = AtomicBool::new(false);
static PW_MSG: [Mutex<String>; PW_WATCHERS] = [Mutex::new(String::new()), Mutex::new(String::new()), Mutex::new(String::new()), Mutex::new(String::new())];
/// Per-watcher timeline written by the conmon child and grandchild into a MAP_SHARED page, so a failure shows who was
/// late: the sleeps, the grandchild fork, or the parent getting back from fork().
#[repr(C)]
#[derive(Clone, Copy)]
struct PwTl { c_start: i64, c_slept: i64, g_forked: i64, g_exit: i64, c_exit: i64, ns1: i32, ns1_errno: i32, gfork: i32, gfork_errno: i32, ns2: i32, ns2_errno: i32 }
static PW_TL: AtomicPtr<PwTl> = AtomicPtr::new(std::ptr::null_mut());
static PW_LATE_FORK: AtomicBool = AtomicBool::new(false);
static PW_ITERS: AtomicI32 = AtomicI32::new(10);

extern "C" fn pw_urg(_s: c_int) {}

fn pw_signaller() {
    while !PW_STOP.load(SeqCst) {
        // tgkill by kernel tid, not pthread_kill: a watcher may exit (and be joined, its pthread freed) between the
        // check and the kill, and pthread_kill on a freed pthread_t is a use-after-free. A stale tid is just ESRCH.
        for i in 0..PW_WATCHERS {
            let t = PW_KTID[i].load(SeqCst);
            if PW_TID_OK[i].load(SeqCst) != 0 && t > 0 { unsafe { libc::syscall(libc::SYS_tgkill, getpid(), t, libc::SIGURG); } }
        }
        nanosleep(5_000_000);
    }
}

fn pw_forkchurn() {
    while !PW_STOP.load(SeqCst) {
        let p = fork();
        if p == 0 { exit_(0); }
        if p > 0 { waitpid(p, None, 0); }
        nanosleep(2_000_000);
    }
}

fn pw_sockchurn() {
    while !PW_STOP.load(SeqCst) {
        if let Some(sv) = socketpair(libc::SOCK_SEQPACKET) { close(sv[0]); close(sv[1]); }
        let s = unsafe { libc::socket(libc::AF_INET, libc::SOCK_STREAM, 0) };
        if s >= 0 { close(s); }
        nanosleep(1_000_000);
    }
}

fn pw_conmon_child(tl: *mut PwTl) -> ! {
    use std::ptr::addr_of_mut as p;
    unsafe {
        p!((*tl).c_start).write_volatile(now_ms());
        let r = nanosleep(300_000_000);
        p!((*tl).ns1).write_volatile(r); p!((*tl).ns1_errno).write_volatile(if r != 0 { errno() } else { 0 });
        p!((*tl).c_slept).write_volatile(now_ms());
        let g = fork();
        if g == 0 {
            let r = nanosleep(200_000_000);
            p!((*tl).ns2).write_volatile(r); p!((*tl).ns2_errno).write_volatile(if r != 0 { errno() } else { 0 });
            p!((*tl).g_exit).write_volatile(now_ms());
            exit_(0);
        }
        p!((*tl).gfork).write_volatile(g); p!((*tl).gfork_errno).write_volatile(if g < 0 { errno() } else { 0 });
        p!((*tl).g_forked).write_volatile(now_ms());
        loop {
            let w = waitpid(-1, None, 0);
            if w < 0 && errno() == libc::EINTR { continue; }
            if w < 0 { break; }
        }
        p!((*tl).c_exit).write_volatile(now_ms());
    }
    exit_(0)
}

fn ms_of(clock: libc::clockid_t) -> i64 {
    let mut t = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    unsafe { libc::clock_gettime(clock, &mut t) };
    t.tv_sec as i64 * 1000 + t.tv_nsec as i64 / 1_000_000
}

fn pw_watcher(idx: usize) {
    PW_KTID[idx].store(gettid(), SeqCst);
    PW_TID_OK[idx].store(1, SeqCst);
    let iters = PW_ITERS.load(SeqCst);
    let mut it = 0;
    while it < iters && !PW_BAD.load(SeqCst) {
        let tlp = unsafe { PW_TL.load(SeqCst).add(idx) };
        unsafe { std::ptr::write_volatile(tlp, zeroed()); }
        let mut tpre = now_ms();
        // EAGAIN here is setup back-pressure, not a pidfd verdict: right after procmax (it runs just before this suite in
        // regress) exiting tasks can still hold process-table slots for a moment. Retry for up to 2 s and label a
        // persistent failure as setup, never as an early wake.
        let mut c: pid_t = -1;
        for _ in 0..200 {
            c = fork();
            if c >= 0 || errno() != EAGAIN { break; }
            nanosleep(10 * 1000 * 1000);
            tpre = now_ms();
        }
        if c == 0 { pw_conmon_child(tlp); }
        if c < 0 { *PW_MSG[idx].lock().unwrap() = format!("setup, not a wake verdict: fork: {}", strerror(errno())); PW_BAD.store(true, SeqCst); break; }
        let t0 = now_ms();
        let fd = pidfd_open(c, 0);
        if fd < 0 { *PW_MSG[idx].lock().unwrap() = format!("pidfd_open: {}", strerror(errno())); PW_BAD.store(true, SeqCst); waitpid(c, None, 0); break; }
        loop {
            let mut pf = libc::pollfd { fd, events: POLLIN, revents: 0 };
            let to = libc::timespec { tv_sec: 0, tv_nsec: 250_000_000 };
            let nn = unsafe { libc::ppoll(&mut pf, 1, &to, std::ptr::null()) };
            if nn < 0 && errno() == libc::EINTR { continue; }
            if nn == 0 { continue; }
            let tready = now_ms();
            let dt = tready - tpre;
            let tl = unsafe { std::ptr::read_volatile(tlp) };
            let (st, readable) = proc_state(c);
            let alive = readable && st != 'Z' && st != 'X';
            let mut si: libc::siginfo_t = zeroed();
            let wr = raw_waitid(P_PIDFD, fd, &mut si, libc::WEXITED | libc::WNOHANG | libc::WNOWAIT);
            let si_pid = unsafe { si.si_pid() };
            let running = wr == 0 && si_pid == 0;
            // The child cannot exit before tpre + 500 ms (it sleeps 300 ms, then waits for a 200 ms grandchild), and
            // readiness must not precede the exits the child and grandchild recorded. dt used to be taken after fork()
            // returned in the parent, so a parent resumed late (child-first scheduling under load) looked like an early
            // wake. Keep a note when that old measure would have fired, with the timeline, without failing.
            let early = dt < 495 || (tl.c_exit != 0 && tready < tl.c_exit) || (tl.g_exit != 0 && tready < tl.g_exit);
            if !early && tready - t0 < 480 && !PW_LATE_FORK.load(SeqCst) {
                PW_LATE_FORK.store(true, SeqCst);
                say!("pidfd_wake_conmon: note: parent resumed {} ms after fork (after-fork dt={}, from pre-fork {}); child start +{} slept +{} gforked +{} gexit +{} cexit +{}\n",
                     t0 - tpre, tready - t0, dt, tl.c_start - tpre, tl.c_slept - tpre, tl.g_forked - tpre, tl.g_exit - tpre, tl.c_exit - tpre);
            }
            if nn < 0 || pf.revents != POLLIN || alive || running || early {
                let mut m = format!("iter {} pid={} n={} errno={} revents={} dt={} (fork returned +{}) proc_state={} waitid={} si_pid={} | child start +{} slept +{} ns1={}/{} gfork={}/{} at +{} gexit +{} ns2={}/{} cexit +{}",
                    it, c, nn, errno(), hx(pf.revents as u16 as u64), dt, t0 - tpre, st, wr, si_pid,
                    tl.c_start - tpre, tl.c_slept - tpre, tl.ns1, tl.ns1_errno, tl.gfork, tl.gfork_errno, tl.g_forked - tpre, tl.g_exit - tpre, tl.ns2, tl.ns2_errno, tl.c_exit - tpre);
                // Failure-only DETAIL: is the early readiness transient?
                let mut p2 = libc::pollfd { fd, events: POLLIN, revents: 0 };
                let z = libc::timespec { tv_sec: 0, tv_nsec: 0 };
                let n2 = unsafe { libc::ppoll(&mut p2, 1, &z, std::ptr::null()) };
                let mut s2: libc::siginfo_t = zeroed();
                let w2 = raw_waitid(P_PIDFD, fd, &mut s2, libc::WEXITED | libc::WNOHANG | libc::WNOWAIT);
                m += &format!(" | recheck n={} revents={} waitid={} si_pid={}", n2, hx(p2.revents as u16 as u64), w2, unsafe { s2.si_pid() });
                // Which clause fired, and whether the clocks agree: an early wake with a sane timeline points at the
                // kernel's clock or pidfd state, a bad timeline at nanosleep/scheduling.
                m += &format!(" | why: n<0={} revents!=IN={} alive={} running={} early={}(dt<495={} c_exit>tready={} g_exit>tready={}) tready={} tpre={} mono={} boot={} real={} ms",
                    (nn < 0) as i32, (pf.revents != POLLIN) as i32, alive as i32, running as i32, early as i32, (dt < 495) as i32,
                    (tl.c_exit != 0 && tready < tl.c_exit) as i32, (tl.g_exit != 0 && tready < tl.g_exit) as i32,
                    tready, tpre, ms_of(libc::CLOCK_MONOTONIC), ms_of(libc::CLOCK_BOOTTIME), ms_of(libc::CLOCK_REALTIME));
                *PW_MSG[idx].lock().unwrap() = trunc(m, 960);
                PW_BAD.store(true, SeqCst);
            }
            break;
        }
        close(fd);
        waitpid(c, None, 0);
        it += 1;
    }
    PW_TID_OK[idx].store(0, SeqCst);
}

pub fn pidfd_wake_conmon() {
    let n = "pidfd_wake_conmon";
    if let Ok(e) = std::env::var("PIDFDWAKE_ITERS") { if atoi(&e) > 0 { PW_ITERS.store(atoi(&e), SeqCst); } }
    unsafe {
        let mut sa: libc::sigaction = zeroed();
        sa.sa_sigaction = pw_urg as *const () as usize; sa.sa_flags = libc::SA_RESTART;
        libc::sigaction(libc::SIGURG, &sa, std::ptr::null_mut());
    }
    PW_STOP.store(false, SeqCst); PW_BAD.store(false, SeqCst); PW_LATE_FORK.store(false, SeqCst);
    if PW_TL.load(SeqCst).is_null() {
        let m = unsafe { libc::mmap(std::ptr::null_mut(), 4096, libc::PROT_READ | libc::PROT_WRITE, libc::MAP_SHARED | libc::MAP_ANONYMOUS, -1, 0) };
        if m == libc::MAP_FAILED { fail!(n, "mmap shared timeline: {}", strerror(errno())); return; }
        PW_TL.store(m.cast(), SeqCst);
    }
    let fc = std::thread::spawn(pw_forkchurn);
    let sc = std::thread::spawn(pw_sockchurn);
    let mut w = Vec::new();
    for i in 0..PW_WATCHERS { PW_MSG[i].lock().unwrap().clear(); w.push(std::thread::spawn(move || pw_watcher(i))); }
    let sig = std::thread::spawn(pw_signaller);
    for t in w { let _ = t.join(); }
    PW_STOP.store(true, SeqCst);
    let _ = sig.join(); let _ = fc.join(); let _ = sc.join();
    let iters = PW_ITERS.load(SeqCst);
    if !PW_BAD.load(SeqCst) { say!("{}: {} x {} iterations clean\n", n, PW_WATCHERS, iters); pass(n); return; }
    for i in 0..PW_WATCHERS {
        let m = PW_MSG[i].lock().unwrap().clone();
        if !m.is_empty() { fail!(n, "early pidfd wake: {}", m); return; }
    }
    fail!(n, "unknown");
}

// pidfd_zombie_stat (lane exitorder): an exited, unwaited child is a zombie to every observer as soon as its pidfd
// reads ready. The kernel recycles a zombie's run-queue slot eagerly and keeps it only as an exit record; /proc used to
// answer "R (running)" for such a pid and kill(pid, 0) ESRCH.
static ZC_STOP: AtomicBool = AtomicBool::new(false);
fn zc_churn() {
    while !ZC_STOP.load(SeqCst) {
        let s = unsafe { libc::socket(libc::AF_UNIX, libc::SOCK_STREAM, 0) }; if s >= 0 { close(s); }
        if let Some(p) = pipe() { close(p[0]); close(p[1]); }
        let o = open("/dev/null", libc::O_RDONLY, 0); if o >= 0 { close(o); }
    }
}

pub fn pidfd_zombie_stat() { zombie_loop("pidfd_zombie_stat", false); }
/// pidfd_zombie_contend (lane zombblock): the same check while exiting children close fds/sockets against churning
/// threads, so exit()'s tail meets contended sleeping locks after the task is already a Zombie.
pub fn pidfd_zombie_contend() { zombie_loop("pidfd_zombie_contend", true); }

fn zombie_loop(n: &str, contend: bool) {
    let iters = match std::env::var("PIDFDZOMBIE_ITERS") { Ok(e) if atoi(&e) > 0 => atoi(&e), _ => 2000 };
    let (mut bad_state, mut bad_kill) = (0, 0);
    let mut first = String::new();
    let mut ch = Vec::new();
    if contend { ZC_STOP.store(false, SeqCst); for _ in 0..4 { ch.push(std::thread::spawn(zc_churn)); } }
    let mut it = 0;
    'out: while it < iters {
        let c = fork();
        if c < 0 {
            if errno() == EAGAIN { usleep(10000); continue; }
            fail!(n, "fork: {}", strerror(errno()));
            break 'out;
        }
        if c == 0 {
            unsafe { libc::setpgid(0, 0); }
            if contend { for _ in 0..6 { if pipe().is_none() { break; } unsafe { libc::socket(libc::AF_UNIX, libc::SOCK_STREAM, 0); } } }
            exit_(0);
        }
        let fd = pidfd_open(c, 0);
        if fd < 0 { fail!(n, "pidfd_open: {}", strerror(errno())); waitpid(c, None, 0); break 'out; }
        let mut pf = libc::pollfd { fd, events: POLLIN, revents: 0 };
        let mut r;
        loop {
            r = unsafe { libc::poll(&mut pf, 1, 5000) };
            if !(r < 0 && errno() == libc::EINTR) { break; }
        }
        if r != 1 { fail!(n, "iter {}: poll={} revents={}", it, r, hx(pf.revents as u16 as u64)); close(fd); waitpid(c, None, 0); break 'out; }
        let (st, readable) = proc_state(c);
        let rderr = errno();
        let kr = unsafe { libc::kill(c, 0) };
        let ke = if kr != 0 { errno() } else { 0 };
        if st != 'Z' {
            let was = bad_state; bad_state += 1;
            if was == 0 && first.is_empty() {
                first = trunc(format!("iter {} pid {}: stat state '{}' ({})", it, c, st, if readable { "read".to_string() } else { strerror(rderr) }), 160);
            }
        }
        if kr != 0 {
            let was = bad_kill; bad_kill += 1;
            if was == 0 && first.is_empty() { first = trunc(format!("iter {} pid {}: kill(pid,0)={}", it, c, strerror(ke)), 160); }
        }
        // The zombie is the only member of its group: a signal to the group succeeds too.
        for sig in [0, libc::SIGKILL] {
            if unsafe { libc::kill(-c, sig) } == 0 { continue; }
            let e = errno();
            bad_kill += 1;
            if first.is_empty() { first = trunc(format!("iter {} pid {}: kill(-pid,{})={}", it, c, sig, strerror(e)), 160); }
        }
        close(fd);
        if waitpid(c, None, 0) != c { fail!(n, "iter {}: waitpid: {}", it, strerror(errno())); break 'out; }
        it += 1;
    }
    // (a case that failed above reported already; this is the verdict of a loop that ran through)
    if it >= iters {
        if bad_state != 0 || bad_kill != 0 { fail!(n, "{}/{} not Z in /proc, {} kill ESRCH; first: {}", bad_state, iters, bad_kill, first); }
        else { pass(n); }
    }
    if contend { ZC_STOP.store(true, SeqCst); for t in ch { let _ = t.join(); } }
}

pub fn pidfd_epoll_et() {
    let n = "pidfd_epoll_et";
    let c = spawn_sleeper(200, 0);
    let fd = pidfd_open(c, 0);
    let ep = unsafe { libc::epoll_create1(libc::EPOLL_CLOEXEC) };
    let mut ev = libc::epoll_event { events: (libc::EPOLLIN | libc::EPOLLET | libc::EPOLLRDHUP) as u32, u64: 42 };
    if fd < 0 || ep < 0 || unsafe { libc::epoll_ctl(ep, libc::EPOLL_CTL_ADD, fd, &mut ev) } < 0 {
        fail!(n, "setup: {}", strerror(errno())); waitpid(c, None, 0); return;
    }
    let mut out_ = [libc::epoll_event { events: 0, u64: 0 }; 2];
    let r0 = unsafe { libc::epoll_wait(ep, out_.as_mut_ptr(), 2, 0) };
    let r1 = unsafe { libc::epoll_wait(ep, out_.as_mut_ptr(), 2, 10000) };
    let (evs, data) = if r1 == 1 { let e = out_[0]; (e.events, e.u64) } else { (0, 0) };
    let r2 = unsafe { libc::epoll_wait(ep, out_.as_mut_ptr(), 2, 100) };
    let w = waitpid(c, None, 0);
    if r0 == 0 && r1 == 1 && data == 42 && (evs & libc::EPOLLIN as u32) != 0 && r2 == 0 && w == c { pass(n); }
    else { fail!(n, "before={} exit={} data={} ev={} again={}", r0, r1, data, hx(evs as u64), r2); }
    close(ep); close(fd);
}

pub fn pidfd_waitid() {
    let n = "pidfd_waitid";
    let c = spawn_sleeper(200, 7);
    let fd = pidfd_open(c, 0);
    let nbfd = pidfd_open(c, libc::O_NONBLOCK as u32);
    let mut si: libc::siginfo_t = unsafe { let mut s = std::mem::MaybeUninit::<libc::siginfo_t>::uninit(); std::ptr::write_bytes(s.as_mut_ptr(), 0xff, 1); s.assume_init() };
    let rn = waitid(P_PIDFD, fd, &mut si, libc::WEXITED | libc::WNOHANG);
    let pid_nohang = unsafe { si.si_pid() };
    set_errno(0);
    let ra = waitid(P_PIDFD, nbfd, &mut si, libc::WEXITED);
    let ea = errno();
    si = zeroed();
    let r = waitid(P_PIDFD, fd, &mut si, libc::WEXITED);
    let ok = rn == 0 && pid_nohang == 0 && ra < 0 && ea == EAGAIN && r == 0 && unsafe { si.si_pid() } == c
        && si.si_code == libc::CLD_EXITED && unsafe { si.si_status() } == 7;
    set_errno(0);
    let rr = waitid(P_PIDFD, fd, &mut si, libc::WEXITED | libc::WNOHANG);
    let er = errno();
    set_errno(0);
    let rb = waitid(P_PIDFD, 0x1ff, &mut si, libc::WEXITED);
    let eb = errno();
    if ok && rr < 0 && er == ECHILD && rb < 0 && eb == EBADF { pass(n); }
    else {
        fail!(n, "nohang={}/{} nonblock={}/{} wait={} pid={} code={} status={} again={}/{} badfd={}/{}",
              rn, pid_nohang, ra, strerror(ea), r, unsafe { si.si_pid() }, si.si_code, unsafe { si.si_status() }, rr, strerror(er), rb, strerror(eb));
    }
    close(fd); close(nbfd);
}

pub fn pidfd_send_signal_case() {
    let n = "pidfd_send_signal";
    let c = spawn_sleeper(20000, 0);
    let fd = pidfd_open(c, 0);
    if fd < 0 { fail!(n, "pidfd_open: {}", strerror(errno())); unsafe { libc::kill(c, libc::SIGKILL); } waitpid(c, None, 0); return; }
    let np = std::ptr::null_mut();
    let r0 = pidfd_send_signal(fd, 0, np, 0);
    let r1 = pidfd_send_signal(fd, libc::SIGTERM, np, 0);
    let pr = poll1(fd, POLLIN, 10000).0;
    // A zombie still takes (and drops) a signal; a reaped process is ESRCH.
    let rz = pidfd_send_signal(fd, libc::SIGTERM, np, 0);
    let mut st = 0;
    waitpid(c, Some(&mut st), 0);
    set_errno(0);
    let r2 = pidfd_send_signal(fd, libc::SIGTERM, np, 0);
    let e2 = errno();
    let pp = pipe().unwrap_or([-1, -1]);
    set_errno(0);
    let r3 = pidfd_send_signal(pp[0], libc::SIGTERM, np, 0);
    let e3 = errno();
    set_errno(0);
    let r4 = pidfd_send_signal(0x1fe, libc::SIGTERM, np, 0);
    let e4 = errno();
    set_errno(0);
    let r5 = pidfd_send_signal(fd, libc::SIGTERM, np, 1);
    let e5 = errno();
    if r0 == 0 && r1 == 0 && pr == 1 && rz == 0 && r2 < 0 && e2 == ESRCH && wifsignaled(st) && wtermsig(st) == libc::SIGTERM
        && r3 < 0 && e3 == EINVAL && r4 < 0 && e4 == EBADF && r5 < 0 && e5 == EINVAL { pass(n); }
    else {
        fail!(n, "sig0={} term={} poll={} zombie={} reaped={}/{} status={} pipe={}/{} badfd={}/{} flags={}/{}",
              r0, r1, pr, rz, r2, strerror(e2), hx(st as u32 as u64), r3, strerror(e3), r4, strerror(e4), r5, strerror(e5));
    }
    close(fd); close(pp[0]); close(pp[1]);
}

const CLONE_PIDFD: usize = 0x1000;
const CLONE_PARENT_SETTID: usize = 0x100000;

pub fn pidfd_clone() {
    let n = "pidfd_clone";
    let mut pidfd: c_int = -1;
    let c = unsafe { libc::syscall(libc::SYS_clone, CLONE_PIDFD | libc::SIGCHLD as usize, 0usize, &mut pidfd as *mut c_int, 0usize, 0usize) } as isize;
    if c == 0 { unsafe { libc::syscall(libc::SYS_exit_group, 3); } }
    if c < 0 { fail!(n, "clone: {}", strerror(errno())); return; }
    let pr = if pidfd >= 0 { poll1(pidfd, POLLIN, 10000).0 } else { -1 };
    let mut si: libc::siginfo_t = zeroed();
    let wr = if pidfd >= 0 { waitid(P_PIDFD, pidfd, &mut si, libc::WEXITED) } else { -1 };
    if wr < 0 { waitpid(c as pid_t, None, 0); }
    let mut dummy: c_int = -1;
    set_errno(0);
    let bad = unsafe { libc::syscall(libc::SYS_clone, CLONE_PIDFD | CLONE_PARENT_SETTID | libc::SIGCHLD as usize, 0usize, &mut dummy as *mut c_int, 0usize, 0usize) } as isize;
    let eb = errno();
    if bad == 0 { unsafe { libc::syscall(libc::SYS_exit_group, 0); } }
    if bad > 0 { waitpid(bad as pid_t, None, 0); }
    let (spid, sstat) = unsafe { (si.si_pid(), si.si_status()) };
    if pidfd >= 0 && pr == 1 && wr == 0 && spid as isize == c && sstat == 3 && bad < 0 && eb == EINVAL { pass(n); }
    else { fail!(n, "pidfd={} poll={} waitid={} pid={}/{} status={} settid={}/{}", pidfd, pr, wr, spid, c, sstat, bad, strerror(eb)); }
    if pidfd >= 0 { close(pidfd); }
}

pub fn pidfd_getfd_case() {
    let n = "pidfd_getfd";
    let Some(pp) = pipe() else { fail!(n, "pipe"); return; };
    let me = pidfd_open(getpid(), 0);
    let dup = pidfd_getfd(me, pp[1]);
    let fl = if dup >= 0 { unsafe { libc::fcntl(dup, libc::F_GETFD) } } else { -1 };
    let w = if dup >= 0 { write_fd(dup, b"z") } else { -1 };
    let mut b = [0u8; 1];
    let r = read_fd(pp[0], &mut b);
    set_errno(0);
    let bad = pidfd_getfd(me, 0x1fd);
    let eb = errno();
    if dup >= 0 && dup != pp[1] && (fl & FD_CLOEXEC) != 0 && w == 1 && r == 1 && b[0] == b'z' && bad < 0 && eb == EBADF { pass(n); }
    else { fail!(n, "dup={} cloexec={} w={} r={} bad={}/{}", dup, fl, w, r, bad, strerror(eb)); }
    if dup >= 0 { close(dup); }
    close(me); close(pp[0]); close(pp[1]);
}

pub fn pidfd_proc_link() {
    let n = "pidfd_proc_link";
    let fd = pidfd_open(getpid(), 0);
    let path = format!("/proc/self/fd/{fd}");
    let (k, buf) = readlink(&path, 63);
    if k > 0 && buf == "anon_inode:[pidfd]" { pass(n); }
    else { fail!(n, "readlink {} -> {} '{}' ({})", path, k, buf, strerror(errno())); }
    close(fd);
}

// ── one descriptor namespace ─────────────────────────────────────────────────

fn send_fd(sock: c_int, fd: c_int) -> c_int {
    unsafe {
        let mut c = b'F';
        let mut iov = libc::iovec { iov_base: (&mut c as *mut u8).cast(), iov_len: 1 };
        let mut ctl = [0u64; 4]; // CMSG_SPACE(sizeof(int)) = 24
        let mut m: libc::msghdr = zeroed();
        m.msg_iov = &mut iov; m.msg_iovlen = 1;
        m.msg_control = ctl.as_mut_ptr().cast(); m.msg_controllen = libc::CMSG_SPACE(4) as _;
        let cm = libc::CMSG_FIRSTHDR(&m);
        (*cm).cmsg_level = libc::SOL_SOCKET;
        (*cm).cmsg_type = libc::SCM_RIGHTS;
        (*cm).cmsg_len = libc::CMSG_LEN(4) as _;
        std::ptr::copy_nonoverlapping((&fd as *const c_int).cast::<u8>(), libc::CMSG_DATA(cm), 4);
        if libc::sendmsg(sock, &m, 0) == 1 { 0 } else { -1 }
    }
}

fn recv_fd(sock: c_int) -> c_int {
    unsafe {
        let mut c = 0u8;
        let mut iov = libc::iovec { iov_base: (&mut c as *mut u8).cast(), iov_len: 1 };
        let mut ctl = [0u64; 4];
        let mut m: libc::msghdr = zeroed();
        m.msg_iov = &mut iov; m.msg_iovlen = 1;
        m.msg_control = ctl.as_mut_ptr().cast(); m.msg_controllen = libc::CMSG_SPACE(4) as _;
        if libc::recvmsg(sock, &mut m, 0) != 1 { return -1; }
        let cm = libc::CMSG_FIRSTHDR(&m);
        if cm.is_null() || (*cm).cmsg_type != libc::SCM_RIGHTS { return -1; }
        let mut fd: c_int = 0;
        std::ptr::copy_nonoverlapping(libc::CMSG_DATA(cm), (&mut fd as *mut c_int).cast::<u8>(), 4);
        fd
    }
}

/// A pidfd is an ordinary descriptor next to sockets and epoll fds: it takes the lowest free number, dup2 / close_range
/// / SCM_RIGHTS treat it like any fd, an epoll fd watches it, and pidfd_getfd fetches a socket and an epoll fd out of a
/// process's table.
pub fn pidfd_namespace() {
    let n = "pidfd_namespace";
    let ep = unsafe { libc::epoll_create1(libc::EPOLL_CLOEXEC) };
    let sv = if ep >= 0 { socketpair(libc::SOCK_STREAM) } else { None };
    let Some(sv) = sv else { fail!(n, "setup: {}", strerror(errno())); return; };
    // Free the number under one socket end; dup() reports the lowest free.
    let hole = sv[0];
    close(sv[0]);
    let expect = unsafe { libc::dup(sv[1]) };
    close(expect);
    let c = spawn_sleeper(300, 4);
    let pfd = pidfd_open(c, 0);
    let lowest = pfd >= 0 && pfd == expect && expect <= hole;
    // The next socket is numbered in the same space, past the pidfd.
    let s2 = unsafe { libc::socket(libc::AF_UNIX, libc::SOCK_DGRAM, 0) };
    let shared = s2 >= 0 && s2 != pfd && s2 < 0x10000;
    // dup2 to a high number names the same process; close_range drops it.
    let hi = unsafe { libc::dup2(pfd, 200) };
    let hi_ok = hi == 200 && pidfd_send_signal(200, 0, std::ptr::null_mut(), 0) == 0;
    let cr = unsafe { libc::syscall(libc::SYS_close_range, 200u32, 200u32, 0u32) };
    set_errno(0);
    let gone = pidfd_send_signal(200, 0, std::ptr::null_mut(), 0) < 0 && errno() == EBADF;
    // SCM_RIGHTS: the received descriptor is a pidfd for the same process.
    let mut tx = [-1, -1];
    let mut rxfd = -1;
    if let Some(t) = socketpair(libc::SOCK_STREAM) { tx = t; if send_fd(tx[0], pfd) == 0 { rxfd = recv_fd(tx[1]); } }
    let scm = rxfd >= 0 && rxfd != pfd && pidfd_send_signal(rxfd, 0, std::ptr::null_mut(), 0) == 0;
    // epoll on the pidfd, waited on through a pidfd_getfd copy of the epoll fd.
    let mut ev = libc::epoll_event { events: libc::EPOLLIN as u32, u64: 77 };
    let add = unsafe { libc::epoll_ctl(ep, libc::EPOLL_CTL_ADD, pfd, &mut ev) };
    let me = pidfd_open(getpid(), 0);
    let ep2 = pidfd_getfd(me, ep);
    let ep2fl = if ep2 >= 0 { unsafe { libc::fcntl(ep2, libc::F_GETFD) } } else { -1 };
    let mut out_ = [libc::epoll_event { events: 0, u64: 0 }; 2];
    let w0 = if ep2 >= 0 { unsafe { libc::epoll_wait(ep2, out_.as_mut_ptr(), 2, 0) } } else { -1 };
    let w1 = if ep2 >= 0 { unsafe { libc::epoll_wait(ep2, out_.as_mut_ptr(), 2, 10000) } } else { -1 };
    let (o_ev, o_data) = { let e = out_[0]; (e.events, e.u64) };
    let epok = add == 0 && ep2 >= 0 && ep2 != ep && (ep2fl & FD_CLOEXEC) != 0 && w0 == 0 && w1 == 1
        && o_data == 77 && (o_ev & libc::EPOLLIN as u32) != 0;
    let mut st = 0;
    let w = waitpid(c, Some(&mut st), 0);
    // pidfd_getfd of a socket: the copy talks to the same peer.
    let mut pr = [-1, -1];
    let mut sd = -1;
    let mut b = [0u8; 1];
    let mut sockok = false;
    if let Some(p) = socketpair(libc::SOCK_STREAM) {
        pr = p;
        sd = pidfd_getfd(me, pr[0]);
        sockok = sd >= 0 && sd != pr[0] && unsafe { libc::send(sd, b"k".as_ptr().cast(), 1, 0) } == 1
            && unsafe { libc::recv(pr[1], b.as_mut_ptr().cast(), 1, 0) } == 1 && b[0] == b'k';
    }
    if lowest && shared && hi_ok && cr == 0 && gone && scm && epok && w == c && wexitstatus(st) == 4 && sockok { pass(n); }
    else {
        fail!(n, "pidfd={} expect={} hole={} sock={} dup2={} close_range={} gone={} scm={} add={} ep2={} cloexec={} wait={}/{} getfd(sock)={} b={}",
              pfd, expect, hole, s2, hi, cr, gone as i32, scm as i32, add, ep2, ep2fl, w0, w1, sd, if b[0] != 0 { b[0] as char } else { '-' });
    }
    if w != c { waitpid(c, None, 0); }
    close(sd); close(pr[0]); close(pr[1]);
    close(me); close(ep2); close(rxfd); close(tx[0]); close(tx[1]);
    close(s2); close(pfd); close(sv[1]); close(ep);
}

// ── inet sockets shared across holders (lane fdgaps) ────────────────────────

fn loopback(port: u16) -> libc::sockaddr_in {
    let mut a: libc::sockaddr_in = zeroed();
    a.sin_family = libc::AF_INET as _;
    a.sin_port = port.to_be();
    a.sin_addr.s_addr = u32::to_be(0x7f000001);
    a
}
const SIN: libc::socklen_t = std::mem::size_of::<libc::sockaddr_in>() as libc::socklen_t;
fn sa(a: &libc::sockaddr_in) -> *const libc::sockaddr { (a as *const libc::sockaddr_in).cast() }

/// A TCP listener on 127.0.0.1 with a kernel-chosen port.
fn tcp_listener() -> Option<(c_int, u16)> {
    let l = unsafe { libc::socket(libc::AF_INET, libc::SOCK_STREAM, 0) };
    if l < 0 { return None; }
    let one: c_int = 1;
    unsafe { libc::setsockopt(l, libc::SOL_SOCKET, libc::SO_REUSEADDR, (&one as *const c_int).cast(), 4); }
    let mut a = loopback(0);
    let mut al = SIN;
    unsafe {
        if libc::bind(l, sa(&a), SIN) < 0 || libc::listen(l, 8) < 0
            || libc::getsockname(l, (&mut a as *mut libc::sockaddr_in).cast(), &mut al) < 0 { close(l); return None; }
    }
    Some((l, u16::from_be(a.sin_port)))
}

fn tcp_connect(port: u16) -> c_int {
    let c = unsafe { libc::socket(libc::AF_INET, libc::SOCK_STREAM, 0) };
    if c < 0 { return -1; }
    let a = loopback(port);
    if unsafe { libc::connect(c, sa(&a), SIN) } < 0 { close(c); return -1; }
    c
}

/// recv with a deadline, so a lost byte fails the case instead of hanging.
fn recv_wait(fd: c_int, b: &mut [u8], ms: c_int) -> isize {
    if poll1(fd, POLLIN, ms).0 != 1 { return -2; }
    unsafe { libc::recv(fd, b.as_mut_ptr().cast(), b.len(), 0) }
}
fn accept_wait(l: c_int, ms: c_int) -> c_int {
    if poll1(l, POLLIN, ms).0 != 1 { return -2; }
    unsafe { libc::accept(l, std::ptr::null_mut(), std::ptr::null_mut()) }
}
fn send1(fd: c_int, b: &[u8]) -> isize { unsafe { libc::send(fd, b.as_ptr().cast(), b.len(), 0) } }

/// pidfd_getfd on an inet socket duplicates it into the caller (it was EBADF): the copy shares the connection, the
/// original's close leaves the copy working, and the last close is what the peer sees as EOF. A listener fetched the
/// same way accepts. dup() of an inet socket works too (EINVAL).
pub fn pidfd_getfd_inet() {
    let n = "pidfd_getfd_inet";
    let (l, port) = tcp_listener().unwrap_or((-1, 0));
    let c = if l >= 0 { tcp_connect(port) } else { -1 };
    let s = if c >= 0 { accept_wait(l, 5000) } else { -1 };
    if s < 0 { fail!(n, "setup l={} c={} s={}: {}", l, c, s, strerror(errno())); close(l); close(c); return; }
    let me = pidfd_open(getpid(), 0);
    let cd = pidfd_getfd(me, c);
    let cl = if cd >= 0 { unsafe { libc::fcntl(cd, libc::F_GETFD) } } else { -1 };
    let (mut b, mut e) = ([0u8; 1], [0u8; 1]);
    let s1 = if cd >= 0 { send1(cd, b"g") } else { -1 };
    let r1 = recv_wait(s, &mut b, 5000);
    close(c); // the copy keeps the socket
    let s2 = if cd >= 0 { send1(cd, b"h") } else { -1 };
    let r2 = recv_wait(s, &mut e, 5000);
    let d = if cd >= 0 { unsafe { libc::dup(cd) } } else { -1 }; // dup of inet: no longer EINVAL
    let s3 = if d >= 0 { send1(d, b"i") } else { -1 };
    let mut f = [0u8; 1];
    let r3 = recv_wait(s, &mut f, 5000);
    close(cd); close(d); // last holder: the peer sees EOF
    let mut z = [0u8; 1];
    let eof = recv_wait(s, &mut z, 5000);
    // The listener, fetched by pidfd_getfd, accepts.
    let ld = pidfd_getfd(me, l);
    let c2 = tcp_connect(port);
    let s4 = if ld >= 0 && c2 >= 0 { accept_wait(ld, 5000) } else { -1 };
    if cd >= 0 && (cl & FD_CLOEXEC) != 0 && s1 == 1 && r1 == 1 && b[0] == b'g' && s2 == 1 && r2 == 1 && e[0] == b'h'
        && d >= 0 && s3 == 1 && r3 == 1 && f[0] == b'i' && eof == 0 && ld >= 0 && s4 >= 0 { pass(n); }
    else {
        fail!(n, "getfd={} cloexec={} send/recv {}/{} {}/{} dup={} {}/{} eof={} listener={} accept={} ({})",
              cd, cl, s1, r1, s2, r2, d, s3, r3, eof, ld, s4, strerror(errno()));
    }
    close(s4); close(c2); close(ld); close(s); close(l); close(me);
}

/// fork shares inet sockets with the child, refcounted: the child talks on the inherited connection and accepts on the
/// inherited listener; its exit closes nothing the parent still holds; the parent's listener still accepts after the
/// child re-armed it; and a bound UDP socket is shared too.
pub fn inet_fork_shared() {
    let n = "inet_fork_shared";
    let (l, port) = tcp_listener().unwrap_or((-1, 0));
    let c = if l >= 0 { tcp_connect(port) } else { -1 };
    let s = if c >= 0 { accept_wait(l, 5000) } else { -1 };
    let u = unsafe { libc::socket(libc::AF_INET, libc::SOCK_DGRAM, 0) };
    let mut ua = loopback(0);
    let mut ual = SIN;
    if s < 0 || u < 0 || unsafe { libc::bind(u, sa(&ua), SIN) } < 0
        || unsafe { libc::getsockname(u, (&mut ua as *mut libc::sockaddr_in).cast(), &mut ual) } < 0 {
        fail!(n, "setup l={} c={} s={} u={}: {}", l, c, s, u, strerror(errno()));
        close(l); close(c); close(s); close(u); return;
    }
    // A second client the child will accept on the inherited listener.
    let c2 = tcp_connect(port);
    let pid = fork();
    if pid == 0 {
        let mut code = 0;
        if send1(c, b"c") != 1 { code |= 1; }
        let a = accept_wait(l, 5000);
        if a < 0 || send1(a, b"a") != 1 { code |= 2; }
        if unsafe { libc::sendto(u, b"u".as_ptr().cast(), 1, 0, sa(&ua), SIN) } != 1 { code |= 4; }
        exit_(code);
    }
    let mut st = -1;
    waitpid(pid, Some(&mut st), 0);
    let (mut b1, mut b2, mut b3, mut b4) = ([0u8; 1], [0u8; 1], [0u8; 1], [0u8; 1]);
    let r1 = recv_wait(s, &mut b1, 5000); // the child's byte, on the shared conn
    let r2 = if c2 >= 0 { recv_wait(c2, &mut b2, 5000) } else { -1 }; // from the child's accept
    let r3 = recv_wait(u, &mut b3, 5000); // the child's datagram to the shared UDP socket
    // The child is gone; the parent's copies still work.
    let w4 = send1(c, b"p");
    let r4 = recv_wait(s, &mut b4, 5000);
    // The listener the child re-armed still accepts in the parent.
    let c3 = tcp_connect(port);
    let s3 = if c3 >= 0 { accept_wait(l, 5000) } else { -1 };
    close(c);
    let mut z = [0u8; 1];
    let eof = recv_wait(s, &mut z, 5000);
    if wifexited(st) && wexitstatus(st) == 0 && r1 == 1 && b1[0] == b'c' && r2 == 1 && b2[0] == b'a'
        && r3 == 1 && b3[0] == b'u' && w4 == 1 && r4 == 1 && b4[0] == b'p' && s3 >= 0 && eof == 0 { pass(n); }
    else {
        let ch = |b: u8| if b != 0 { b as char } else { '-' };
        fail!(n, "child={} conn={}/{} accept={}/{} udp={}/{} after={}/{}/{} relisten={} eof={}",
              hx(st as u32 as u64), r1, ch(b1[0]), r2, ch(b2[0]), r3, ch(b3[0]), w4, r4, ch(b4[0]), s3, eof);
    }
    close(s3); close(c3); close(c2); close(s); close(l); close(u);
}

/// fstat on sockets and epoll fds (it was EBADF), and /proc/self/fd names: a socket is S_IFSOCK with the inode readlink
/// shows as socket:[ino], shared by a dup; an epoll fd is an anonymous inode, mode 0600 with no type bits.
pub fn fstat_sock_epoll() {
    let n = "fstat_sock_epoll";
    let t = unsafe { libc::socket(libc::AF_INET, libc::SOCK_STREAM, 0) };
    let sv = socketpair(libc::SOCK_STREAM).unwrap_or([-1, -1]);
    let ep = unsafe { libc::epoll_create1(0) };
    let (mut a, mut b, mut c, mut d): (libc::stat, libc::stat, libc::stat, libc::stat) = (zeroed(), zeroed(), zeroed(), zeroed());
    let fa = unsafe { libc::fstat(t, &mut a) };
    let fb = unsafe { libc::fstat(sv[0], &mut b) };
    let fc = unsafe { libc::fstat(ep, &mut c) };
    let td = unsafe { libc::dup(t) };
    let fd = unsafe { libc::fstat(td, &mut d) };
    let (ka, la) = readlink(&format!("/proc/self/fd/{t}"), 63);
    let (ke, le) = readlink(&format!("/proc/self/fd/{ep}"), 63);
    let want = format!("socket:[{}]", a.st_ino as u64);
    let fmt = libc::S_IFMT as u32;
    if fa == 0 && (a.st_mode as u32 & fmt) == libc::S_IFSOCK as u32 && fb == 0 && (b.st_mode as u32 & fmt) == libc::S_IFSOCK as u32 && a.st_ino != b.st_ino
        && fc == 0 && (c.st_mode as u32 & fmt) == 0 && (c.st_mode as u32 & 0o777) == 0o600
        && fd == 0 && d.st_ino == a.st_ino && ka > 0 && la == want
        && ke > 0 && le == "anon_inode:[eventpoll]" { pass(n); }
    else {
        fail!(n, "inet={} mode={:o} ino={} unix={} mode={:o} ino={} epoll={} mode={:o} dup={} ino={} link='{}' epoll link='{}'",
              fa, a.st_mode as u32, a.st_ino as u64, fb, b.st_mode as u32, b.st_ino as u64,
              fc, c.st_mode as u32, fd, d.st_ino as u64, la, le);
    }
    close(td); close(t); close(sv[0]); close(sv[1]); close(ep);
}
