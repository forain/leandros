//! What a group kill may not leave behind (`pthreadtest killwait`, as root):
//!
//! * `killwait_nodes`: threads that sleep on a kernel wait queue and on a semaphore while their process exits. Their wait
//!   nodes are on their kernel stacks: freed with a node still linked, the next wake walks freed memory;
//! * `killwait_lock`: threads that take and let go of a counted lock while the killer looks at them: none may be reaped with
//!   the lock held. The kernel widens the window (`forkyield`), and the test needs a second CPU to hit it;
//! * `killwait_other_pid`: a process ends at once while an unrelated one, whose pid differs by a multiple of 4096, sits in a
//!   section that a kill waits for;
//! * `killwait_flock`, `killwait_setlkw`, `killwait_recv`: kill -9 of a process that waits for a file lock or for a message
//!   on a kernel port;
//! * `killwait_*_eintr`, `killwait_*_restart`: a handled signal in a wait for a file lock, without and with SA_RESTART.
//!
//! The first two read the counters `kill_*` of `/proc/leandros_asfree` (sched/src/killcheck.rs).

use super::*;
use core::ptr::{read_volatile, write_volatile};

#[cfg(target_arch = "x86_64")]
pub mod nr { pub const KILL: i64 = 62; pub const FLOCK: i64 = 73; pub const CLONE: i64 = 56; pub const EXIT_GROUP: i64 = 231; pub const FCNTL: i64 = 72; pub const GETPID: i64 = 39; pub const GETTID: i64 = 186; }
#[cfg(target_arch = "aarch64")]
pub mod nr { pub const KILL: i64 = 129; pub const FLOCK: i64 = 32; pub const CLONE: i64 = 220; pub const EXIT_GROUP: i64 = 94; pub const FCNTL: i64 = 25; pub const GETPID: i64 = 172; pub const GETTID: i64 = 178; }
const PORT_SEND: i64 = 511;
const PORT_RECV: i64 = 512;
const PORT_CREATE: i64 = 514;
const F_SETLKW: i64 = 7;
const LOCK_EX: i64 = 2;
const LOCK_UN: i64 = 8;

const KNOB: &[u8] = b"/proc/leandros_asfree\0";
const THREADS: usize = 24;
const ROUNDS: usize = 20;
static mut GO: u32 = 0;

/// Read all of `path`, giving each line to `f`; lines longer than the buffer are cut.
pub unsafe fn lines(path: &[u8], mut f: impl FnMut(&[u8])) -> bool {
    let fd = open(path.as_ptr(), 0);
    if fd < 0 { return false; }
    let (mut line, mut n) = ([0u8; 128], 0usize);
    let mut buf = [0u8; 4096];
    loop {
        let r = read(fd, buf.as_mut_ptr(), buf.len());
        if r <= 0 { break; }
        for &c in &buf[..r as usize] {
            if c == b'\n' { f(&line[..n]); n = 0; } else if n < line.len() { line[n] = c; n += 1; }
        }
    }
    close(fd);
    true
}

pub fn num(b: &[u8]) -> i64 {
    let neg = b.first() == Some(&b'-');
    let v = b.iter().skip(neg as usize).take_while(|c| c.is_ascii_digit()).fold(0i64, |v, c| v * 10 + (c - b'0') as i64);
    if neg { -v } else { v }
}

/// The number behind `key` in `path`, -1 without one.
pub unsafe fn counter(path: &[u8], key: &[u8]) -> i64 {
    let mut v = -1;
    lines(path, |l| if l.starts_with(key) && l.get(key.len()) == Some(&b' ') { v = num(&l[key.len() + 1..]) });
    v
}

/// Wait for `pid` at most `ms`: the time it took, or -1.
pub unsafe fn wait_ms(pid: i32, st: &mut i32, ms: i64) -> i64 {
    let mut t = 0;
    loop {
        if waitpid(pid, st, 1) == pid { return t; } // WNOHANG
        if t >= ms { return -1; }
        usleep(10_000);
        t += 10;
    }
}

/// `<verb> <pid> <arg>` to the knob file.
unsafe fn knob(verb: &[u8], pid: i64, arg: u32) -> bool {
    let mut b = [0u8; 48];
    let mut n = verb.len();
    b[..n].copy_from_slice(verb);
    for mut v in [pid as u32, arg] {
        b[n] = b' '; n += 1;
        let (mut d, mut k) = ([0u8; 10], 10);
        loop { k -= 1; d[k] = b'0' + (v % 10) as u8; v /= 10; if v == 0 { break; } }
        b[n..n + 10 - k].copy_from_slice(&d[k..]);
        n += 10 - k;
    }
    let fd = open(KNOB.as_ptr(), 1);
    if fd < 0 { return false; }
    let ok = write(fd, b.as_ptr(), n) == n as isize;
    close(fd);
    ok
}

extern "C" fn forker(_arg: *mut c_void) -> *mut c_void {
    unsafe {
        while read_volatile(core::ptr::addr_of!(GO)) == 0 { usleep(1_000); }
        // Not fork(): musl's holds its thread list lock over the call.
        if syscall(nr::CLONE, 17i64, 0i64, 0i64, 0i64, 0i64) == 0 { syscall(nr::EXIT_GROUP, 0i64); }
        loop { usleep(100_000); }
    }
}

/// A process whose threads are in fork, held there by `verb` for `ms`, exits after 100 ms.
unsafe fn exit_round(verb: &[u8], ms: u32) -> bool {
    let child = fork();
    if child == 0 {
        let mut t: pthread_t = core::ptr::null_mut();
        for _ in 0..THREADS {
            if pthread_create(&mut t, core::ptr::null(), forker, core::ptr::null_mut()) != 0 { exit(2); }
        }
        if !knob(verb, syscall(nr::GETPID), ms) { exit(3); }
        write_volatile(core::ptr::addr_of_mut!(GO), 1);
        usleep(100_000);
        syscall(nr::EXIT_GROUP, 0i64);
    }
    let mut st = -1;
    if wait_ms(child, &mut st, 10_000) < 0 {
        syscall(nr::KILL, child as i64, 9i64);
        waitpid(child, &mut st, 0);
        st = -1;
    }
    st == 0
}

unsafe fn test_nodes() -> bool {
    let (stale, waits) = (counter(KNOB, b"kill_stale_nodes"), counter(KNOB, b"kill_fork_waits"));
    let mut ok = stale >= 0 && exit_round(b"forkwait", 600);
    ok &= knob(b"killwake", 1, 0);
    let (stale, waits) = (counter(KNOB, b"kill_stale_nodes") - stale, counter(KNOB, b"kill_fork_waits") - waits);
    ll_print(b"killwait waits=", waits);
    ll_print(b"killwait stale_nodes=", stale);
    report(b"killwait_nodes\0", ok && waits >= 2 && stale == 0)
}

unsafe fn test_lock() -> bool {
    let (bad, waits) = (counter(KNOB, b"kill_pinned_reaped"), counter(KNOB, b"kill_fork_waits"));
    let mut ok = bad >= 0;
    for _ in 0..ROUNDS { ok &= exit_round(b"forkyield", 400); }
    let (bad, waits) = (counter(KNOB, b"kill_pinned_reaped") - bad, counter(KNOB, b"kill_fork_waits") - waits);
    ll_print(b"killwait yielders=", waits);
    ll_print(b"killwait reaped_with_lock=", bad);
    report(b"killwait_lock\0", ok && waits >= ROUNDS as i64 && bad == 0)
}

/// The kernel's lock counts used to be shared by pids that differ by a multiple of this.
const OLD_INDEX: i64 = 4096;
static mut TID: i64 = 0;

extern "C" fn sleeper(_arg: *mut c_void) -> *mut c_void {
    unsafe { write_volatile(core::ptr::addr_of_mut!(TID), syscall(nr::GETTID)); }
    loop { unsafe { usleep(100_000); } }
}

/// A process with a thread exits at once although another process, whose pid differs from the thread's by a multiple of
/// `OLD_INDEX`, sits in a section that a kill waits for.
unsafe fn test_other_pid() -> bool {
    let holder = fork();
    if holder == 0 {
        while !armed_hold() { usleep(5_000); }
        if syscall(nr::CLONE, 17i64, 0i64, 0i64, 0i64, 0i64) == 0 { syscall(nr::EXIT_GROUP, 0i64); }
        exit(0);
    }
    let (mut st, mut took, mut met) = (-1, -1, false);
    for _ in 0..3 * OLD_INDEX {
        let child = fork();
        if child == 0 {
            // Its thread gets the next pid.
            if (syscall(nr::GETPID) + 1 - holder as i64) % OLD_INDEX != 0 { syscall(nr::EXIT_GROUP, 1i64); }
            let mut t: pthread_t = core::ptr::null_mut();
            if pthread_create(&mut t, core::ptr::null(), sleeper, core::ptr::null_mut()) != 0 { exit(2); }
            while read_volatile(core::ptr::addr_of!(TID)) == 0 { usleep(1_000); }
            if (read_volatile(core::ptr::addr_of!(TID)) - holder as i64) % OLD_INDEX != 0 { syscall(nr::EXIT_GROUP, 1i64); }
            // The holder's fork begins its 2 s, then this process ends.
            if !knob(b"forksleep", holder as i64, 2_000) { exit(3); }
            usleep(200_000);
            syscall(nr::EXIT_GROUP, 0i64);
        }
        if child < 0 { break; }
        // Most end at once; the right one is timed from its own 200 ms.
        if waitpid(child, &mut st, 0) == child && st == 0 {
            met = true;
            took = counter(KNOB, b"kill_hold_left_ms");
            break;
        }
        if st != 1 << 8 { break; }
    }
    syscall(nr::KILL, holder as i64, 9i64);
    waitpid(holder, &mut st, 0);
    ll_print(b"killwait hold_left_ms=", took);
    report(b"killwait_other_pid\0", met && took >= 500)
}

/// Has `forksleep` been written for this process?
unsafe fn armed_hold() -> bool { counter(KNOB, b"kill_hold_for") == syscall(nr::GETPID) }

/// Wait for the whole file `fd`: flock, or fcntl(F_SETLKW) for `posix`. 0 or -1, as the call.
unsafe fn lock(fd: i32, posix: bool) -> i64 {
    if !posix { return syscall(nr::FLOCK, fd as i64, LOCK_EX); }
    let l: [i64; 4] = [1, 0, 0, 0]; // struct flock: F_WRLCK, SEEK_SET, start 0, length 0
    syscall(nr::FCNTL, fd as i64, F_SETLKW, l.as_ptr() as i64)
}

unsafe fn test_file_lock(posix: bool, name: &[u8]) -> bool {
    let path = b"/tmp/killwait.lock\0".as_ptr();
    let fd = open(path, 0o102, 0o600i32); // O_RDWR | O_CREAT
    if fd < 0 || lock(fd, posix) != 0 { return report(name, false); }
    let child = fork();
    if child == 0 {
        lock(open(path, 2), posix);
        exit(3);
    }
    usleep(300_000);
    let mut st = -1;
    let waited = waitpid(child, &mut st, 1) == 0; // still waiting for the lock
    syscall(nr::KILL, child as i64, 9i64);
    let t = wait_ms(child, &mut st, 3_000);
    if !posix { syscall(nr::FLOCK, fd as i64, LOCK_UN); }
    close(fd); // an unkillable waiter gets the lock now
    if t < 0 { waitpid(child, &mut st, 0); }
    ll_print(b"killwait lock_killed_after_ms=", t);
    report(name, waited && t >= 0 && st == 9)
}

/// musl's struct sigaction.
#[repr(C)]
struct SigAction { handler: extern "C" fn(i32), mask: [u64; 16], flags: i32, restorer: usize }
extern "C" { fn sigaction(sig: i32, new: *const SigAction, old: *mut SigAction) -> i32; }
const SIGUSR1: i32 = 10;
const SA_RESTART: i32 = 0x1000_0000;
static mut HANDLED: u32 = 0;
extern "C" fn on_usr1(_sig: i32) { unsafe { write_volatile(core::ptr::addr_of_mut!(HANDLED), 1); } }

/// A handled signal in a wait for a file lock: EINTR, or with SA_RESTART the wait goes on and gets the lock.
unsafe fn test_lock_signal(posix: bool, restart: bool, name: &[u8]) -> bool {
    let path = b"/tmp/killwait.lock\0".as_ptr();
    let fd = open(path, 0o102, 0o600i32); // O_RDWR | O_CREAT
    if fd < 0 || lock(fd, posix) != 0 { return report(name, false); }
    let child = fork();
    if child == 0 {
        let sa = SigAction { handler: on_usr1, mask: [0; 16], flags: if restart { SA_RESTART } else { 0 }, restorer: 0 };
        if sigaction(SIGUSR1, &sa, core::ptr::null_mut()) != 0 { exit(6); }
        let r = lock(open(path, 2), posix);
        if read_volatile(core::ptr::addr_of!(HANDLED)) == 0 { exit(7); }
        exit(if r == -4 { 4 } else if r == 0 { 5 } else { 8 }); // EINTR / got the lock / something else
    }
    usleep(300_000);
    let mut st = -1;
    syscall(nr::KILL, child as i64, SIGUSR1 as i64);
    let t = wait_ms(child, &mut st, if restart { 500 } else { 3_000 });
    if !posix { syscall(nr::FLOCK, fd as i64, LOCK_UN); }
    close(fd);
    if t < 0 { waitpid(child, &mut st, 0); }
    if st != (if restart { 5 } else { 4 }) << 8 { ll_print(b"killwait lock_signal_status=", st as i64); }
    // With SA_RESTART the child must still have waited half a second after the signal.
    report(name, (t < 0) == restart && st == (if restart { 5 } else { 4 }) << 8)
}

#[repr(C, align(16))]
struct Msg([u8; 1024]);

unsafe fn test_recv() -> bool {
    let mut p = [0i32; 2];
    if syscall(gk2nr::PIPE2, p.as_mut_ptr() as i64, 0i64) != 0 { return report(b"killwait_recv\0", false); }
    let child = fork();
    if child == 0 {
        let port = syscall(PORT_CREATE);
        write(p[1], &port as *const i64 as *const u8, 8);
        let mut m = Msg([0; 1024]);
        syscall(PORT_RECV, port, &mut m as *mut Msg as i64);
        exit(3);
    }
    let mut port = -1i64;
    let got = read(p[0], &mut port as *mut i64 as *mut u8, 8) == 8 && port > 0;
    close(p[0]); close(p[1]);
    usleep(300_000);
    let mut st = -1;
    let waited = waitpid(child, &mut st, 1) == 0;
    syscall(nr::KILL, child as i64, 9i64);
    let t = wait_ms(child, &mut st, 3_000);
    if t < 0 {
        // Unkillable: a message lets it out. The reply port (offset 8) is none.
        let mut m = Msg([0; 1024]);
        m.0[8..12].copy_from_slice(&u32::MAX.to_ne_bytes());
        syscall(PORT_SEND, port, &m as *const Msg as i64, 0i64);
        wait_ms(child, &mut st, 3_000);
    }
    ll_print(b"killwait recv_killed_after_ms=", t);
    report(b"killwait_recv\0", got && waited && t >= 0 && st == 9)
}

pub unsafe fn test_killwait() -> bool {
    let r = [test_nodes(), test_lock(), test_other_pid(), test_file_lock(false, b"killwait_flock\0"),
             test_file_lock(true, b"killwait_setlkw\0"),
             test_lock_signal(false, false, b"killwait_flock_eintr\0"), test_lock_signal(false, true, b"killwait_flock_restart\0"),
             test_lock_signal(true, false, b"killwait_setlkw_eintr\0"), test_lock_signal(true, true, b"killwait_setlkw_restart\0"),
             test_recv()];
    r.iter().all(|&x| x)
}
