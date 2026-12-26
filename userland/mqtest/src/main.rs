//! mqtest -- POSIX message queues (lane posixmq): mq_open/mq_unlink/
//! mq_timedsend/mq_timedreceive/mq_notify/mq_getsetattr on raw syscalls,
//! priorities, O_NONBLOCK, timeouts, poll readiness, IPC-namespace isolation
//! and the mqueue filesystem (mount, readdir, QSIZE read, unlink).
//! Exits with the number of failed checks.

#![feature(c_variadic)]
#![no_std]
#![no_main]

#[path = "../../muslrt/rt.rs"]
mod rt;

extern "C" {
    pub fn fork() -> i32;
    pub fn waitpid(pid: i32, stat: *mut i32, options: i32) -> i32;
    pub fn _exit(status: i32) -> !;
    pub fn exit(status: i32) -> !;
    pub fn pthread_create(t: *mut usize, attr: *const u8, f: extern "C" fn(*mut u8) -> *mut u8, arg: *mut u8) -> i32;
    pub fn pthread_join(t: usize, ret: *mut *mut u8) -> i32;
    pub fn kill(pid: i32, sig: i32) -> i32;
}

#[cfg(target_arch = "x86_64")]
mod nr {
    pub const READ: i64 = 0; pub const WRITE: i64 = 1; pub const CLOSE: i64 = 3;
    pub const PPOLL: i64 = 271; pub const OPENAT: i64 = 257; pub const GETDENTS64: i64 = 217;
    pub const MKDIRAT: i64 = 258; pub const UNLINKAT: i64 = 263; pub const MOUNT: i64 = 165; pub const UMOUNT2: i64 = 166;
    pub const UNSHARE: i64 = 272; pub const CLOCK_GETTIME: i64 = 228;
    pub const SIGPROCMASK: i64 = 14; pub const SIGTIMEDWAIT: i64 = 128;
    pub const MQ_OPEN: i64 = 240; pub const MQ_UNLINK: i64 = 241; pub const MQ_TIMEDSEND: i64 = 242;
    pub const MQ_TIMEDRECEIVE: i64 = 243; pub const MQ_NOTIFY: i64 = 244; pub const MQ_GETSETATTR: i64 = 245;
    pub const SETGROUPS: i64 = 116; pub const SETRESUID: i64 = 117; pub const SETRESGID: i64 = 119; pub const UMASK: i64 = 95;
    pub const FCHOWNAT: i64 = 260; pub const FCHMODAT: i64 = 268; pub const FACCESSAT: i64 = 269; pub const FCHMOD: i64 = 91; pub const PRLIMIT64: i64 = 302;
    pub const FCNTL: i64 = 72; pub const EXECVE: i64 = 59; pub const SOCKETPAIR: i64 = 53; pub const SENDMSG: i64 = 46; pub const RECVMSG: i64 = 47; pub const FCHOWN: i64 = 93;
}
#[cfg(target_arch = "aarch64")]
mod nr {
    pub const READ: i64 = 63; pub const WRITE: i64 = 64; pub const CLOSE: i64 = 57;
    pub const PPOLL: i64 = 73; pub const OPENAT: i64 = 56; pub const GETDENTS64: i64 = 61;
    pub const MKDIRAT: i64 = 34; pub const UNLINKAT: i64 = 35; pub const MOUNT: i64 = 40; pub const UMOUNT2: i64 = 39;
    pub const UNSHARE: i64 = 97; pub const CLOCK_GETTIME: i64 = 113;
    pub const SIGPROCMASK: i64 = 135; pub const SIGTIMEDWAIT: i64 = 137;
    pub const MQ_OPEN: i64 = 180; pub const MQ_UNLINK: i64 = 181; pub const MQ_TIMEDSEND: i64 = 182;
    pub const MQ_TIMEDRECEIVE: i64 = 183; pub const MQ_NOTIFY: i64 = 184; pub const MQ_GETSETATTR: i64 = 185;
    pub const SETGROUPS: i64 = 159; pub const SETRESUID: i64 = 147; pub const SETRESGID: i64 = 149; pub const UMASK: i64 = 166;
    pub const FCHOWNAT: i64 = 54; pub const FCHMODAT: i64 = 53; pub const FACCESSAT: i64 = 48; pub const FCHMOD: i64 = 52; pub const PRLIMIT64: i64 = 261;
    pub const FCNTL: i64 = 25; pub const EXECVE: i64 = 221; pub const SOCKETPAIR: i64 = 199; pub const SENDMSG: i64 = 211; pub const RECVMSG: i64 = 212; pub const FCHOWN: i64 = 55;
}

const O_RDONLY: i64 = 0; const O_RDWR: i64 = 2; const O_CREAT: i64 = 0o100; const O_EXCL: i64 = 0o200;
const O_NONBLOCK: i64 = 0o4000; const O_DIRECTORY: i64 = 0o200000;
const AT_FDCWD: i64 = -100;
const EAGAIN: i64 = -11; const ENOENT: i64 = -2; const ETIMEDOUT: i64 = -110;
const EMSGSIZE: i64 = -90; const EEXIST: i64 = -17; const EBUSY: i64 = -16;

static mut FAILS: i32 = 0;

unsafe fn sc(n: i64, a: [i64; 6]) -> i64 { rt::raw_syscall(n, a) }
unsafe fn puts(s: &[u8]) { sc(nr::WRITE, [1, s.as_ptr() as i64, s.len() as i64, 0, 0, 0]); }
unsafe fn putn(mut v: i64) {
    if v < 0 { puts(b"-"); v = -v; }
    let mut b = [0u8; 20]; let mut i = 20;
    if v == 0 { puts(b"0"); return; }
    while v > 0 { i -= 1; b[i] = b'0' + (v % 10) as u8; v /= 10; }
    puts(&b[i..]);
}
unsafe fn check(what: &[u8], got: i64, want: i64) -> bool {
    let ok = got == want;
    puts(if ok { b"[PASS] " } else { b"[FAIL] " });
    puts(what);
    if !ok { puts(b" got="); putn(got); puts(b" want="); putn(want); FAILS += 1; }
    puts(b"\n");
    ok
}
unsafe fn truth(what: &[u8], cond: bool) { check(what, cond as i64, 1); }

fn cs(s: &[u8], buf: &mut [u8; 96]) -> i64 { buf[..s.len()].copy_from_slice(s); buf[s.len()] = 0; buf.as_ptr() as i64 }

unsafe fn mq_open(name: &[u8], oflag: i64, attr: Option<(i64, i64)>) -> i64 {
    let mut nb = [0u8; 96];
    let p = cs(name, &mut nb);
    let a = [0i64, attr.map_or(0, |a| a.0), attr.map_or(0, |a| a.1), 0, 0, 0, 0, 0];
    sc(nr::MQ_OPEN, [p, oflag, 0o644, if attr.is_some() { a.as_ptr() as i64 } else { 0 }, 0, 0])
}
unsafe fn mq_unlink(name: &[u8]) -> i64 { let mut nb = [0u8; 96]; let p = cs(name, &mut nb); sc(nr::MQ_UNLINK, [p, 0, 0, 0, 0, 0]) }
unsafe fn send(fd: i64, m: &[u8], prio: i64, ts: i64) -> i64 { sc(nr::MQ_TIMEDSEND, [fd, m.as_ptr() as i64, m.len() as i64, prio, ts, 0]) }
unsafe fn recv(fd: i64, buf: &mut [u8], prio: &mut u32, ts: i64) -> i64 {
    sc(nr::MQ_TIMEDRECEIVE, [fd, buf.as_mut_ptr() as i64, buf.len() as i64, prio as *mut u32 as i64, ts, 0])
}
unsafe fn now_ns() -> i64 { let mut t = [0i64; 2]; sc(nr::CLOCK_GETTIME, [0, t.as_mut_ptr() as i64, 0, 0, 0, 0]); t[0] * 1_000_000_000 + t[1] }
unsafe fn close(fd: i64) { sc(nr::CLOSE, [fd, 0, 0, 0, 0, 0]); }

unsafe fn t_priority_order() {
    mq_unlink(b"/mqt_prio");
    let fd = mq_open(b"/mqt_prio", O_CREAT | O_RDWR, Some((4, 64)));
    truth(b"mq_open O_CREAT returns an mqd", fd >= 0);
    check(b"O_EXCL on existing queue is EEXIST", mq_open(b"/mqt_prio", O_CREAT | O_EXCL | O_RDWR, None), EEXIST);
    check(b"send prio 1", send(fd, b"low", 1, 0), 0);
    check(b"send prio 5", send(fd, b"high", 5, 0), 0);
    check(b"send prio 3", send(fd, b"mid", 3, 0), 0);
    check(b"send prio 5 again (FIFO within prio)", send(fd, b"high2", 5, 0), 0);
    let mut attr = [0i64; 8];
    check(b"mq_getattr", sc(nr::MQ_GETSETATTR, [fd, 0, attr.as_mut_ptr() as i64, 0, 0, 0]), 0);
    check(b"attr maxmsg", attr[1], 4); check(b"attr msgsize", attr[2], 64); check(b"attr curmsgs", attr[3], 4);
    let mut buf = [0u8; 64]; let mut pr = 99u32;
    check(b"recv #1 len", recv(fd, &mut buf, &mut pr, 0), 4);
    check(b"recv #1 prio", pr as i64, 5); truth(b"recv #1 is 'high'", &buf[..4] == b"high");
    check(b"recv #2 len", recv(fd, &mut buf, &mut pr, 0), 5);
    check(b"recv #2 prio", pr as i64, 5); truth(b"recv #2 is 'high2'", &buf[..5] == b"high2");
    check(b"recv #3 prio-3", recv(fd, &mut buf, &mut pr, 0), 3); check(b"prio 3", pr as i64, 3);
    check(b"recv #4 prio-1", recv(fd, &mut buf, &mut pr, 0), 3); check(b"prio 1", pr as i64, 1);
    check(b"send 65 bytes into msgsize 64 is EMSGSIZE", send(fd, &[0u8; 65], 0, 0), EMSGSIZE);
    let mut small = [0u8; 8];
    check(b"recv into too-small buffer is EMSGSIZE", recv(fd, &mut small, &mut pr, 0), EMSGSIZE);
    close(fd);
    check(b"mq_unlink", mq_unlink(b"/mqt_prio"), 0);
    check(b"mq_unlink again is ENOENT", mq_unlink(b"/mqt_prio"), ENOENT);
    check(b"open after unlink is ENOENT", mq_open(b"/mqt_prio", O_RDWR, None), ENOENT);
}

/// A receive that gives up `wait` ns from now: its result and how long it took.
#[inline(never)]
unsafe fn timed_recv(fd: i64, wait: i64) -> (i64, i64) {
    let mut buf = [0u8; 16]; let mut pr = 0u32;
    let t0 = now_ns();
    let ts = [(t0 + wait) / 1_000_000_000, (t0 + wait) % 1_000_000_000];
    let r = recv(fd, &mut buf, &mut pr, ts.as_ptr() as i64);
    (r, now_ns() - t0)
}

unsafe fn t_nonblock_and_timeout() {
    mq_unlink(b"/mqt_nb");
    let fd = mq_open(b"/mqt_nb", O_CREAT | O_RDWR | O_NONBLOCK, Some((2, 16)));
    let mut buf = [0u8; 16]; let mut pr = 0u32;
    check(b"O_NONBLOCK receive on empty is EAGAIN", recv(fd, &mut buf, &mut pr, 0), EAGAIN);
    check(b"send 1", send(fd, b"a", 0, 0), 0); check(b"send 2", send(fd, b"b", 0, 0), 0);
    check(b"O_NONBLOCK send on full is EAGAIN", send(fd, b"c", 0, 0), EAGAIN);
    // mq_setattr clears O_NONBLOCK; a timed receive then blocks until the timeout.
    let a = [0i64; 8];
    sc(nr::MQ_GETSETATTR, [fd, a.as_ptr() as i64, 0, 0, 0, 0]);
    check(b"drain 1", recv(fd, &mut buf, &mut pr, 0), 1); check(b"drain 2", recv(fd, &mut buf, &mut pr, 0), 1);
    // The first call brings the code into memory, so that the second one measures the wait and not a read of this program.
    check(b"timed receive with its time over is ETIMEDOUT", timed_recv(fd, -1_000_000).0, ETIMEDOUT);
    let (r, dt) = timed_recv(fd, 150_000_000);
    check(b"timed receive on empty is ETIMEDOUT", r, ETIMEDOUT);
    truth(b"timed receive waited ~150ms", dt >= 140_000_000 && dt < 2_000_000_000);
    send(fd, b"a", 0, 0); send(fd, b"b", 0, 0);
    let t1 = now_ns();
    let ts2 = [(t1 + 120_000_000) / 1_000_000_000, (t1 + 120_000_000) % 1_000_000_000];
    check(b"timed send on full is ETIMEDOUT", send(fd, b"c", 0, ts2.as_ptr() as i64), ETIMEDOUT);
    close(fd); mq_unlink(b"/mqt_nb");
}

unsafe fn t_blocking_wakeup() {
    mq_unlink(b"/mqt_blk");
    let fd = mq_open(b"/mqt_blk", O_CREAT | O_RDWR, Some((2, 16)));
    let pid = fork();
    if pid == 0 {
        // child: sleep a little (timed receive on a private empty queue), then send
        let q = mq_open(b"/mqt_blk", O_RDWR, None);
        let mut buf = [0u8; 4]; let mut pr = 0u32;
        let t0 = now_ns();
        let ts = [(t0 + 60_000_000) / 1_000_000_000, (t0 + 60_000_000) % 1_000_000_000];
        let nobody = mq_open(b"/mqt_blk_empty", O_CREAT | O_RDWR, Some((1, 4)));
        recv(nobody, &mut buf, &mut pr, ts.as_ptr() as i64);
        send(q, b"wake", 7, 0);
        _exit(0);
    }
    let mut buf = [0u8; 16]; let mut pr = 0u32;
    let t0 = now_ns();
    let ts = [(t0 + 5_000_000_000) / 1_000_000_000, (t0 + 5_000_000_000) % 1_000_000_000];
    check(b"blocking receive is woken by a sender", recv(fd, &mut buf, &mut pr, ts.as_ptr() as i64), 4);
    check(b"woken message priority", pr as i64, 7);
    truth(b"woken well before the 5s timeout", now_ns() - t0 < 3_000_000_000);
    let mut st = 0; waitpid(pid, &mut st, 0);
    mq_unlink(b"/mqt_blk_empty");
    close(fd); mq_unlink(b"/mqt_blk");
}

#[repr(C)] struct PollFd { fd: i32, events: i16, revents: i16 }

unsafe fn t_poll() {
    mq_unlink(b"/mqt_poll");
    let fd = mq_open(b"/mqt_poll", O_CREAT | O_RDWR | O_NONBLOCK, Some((1, 8)));
    let mut p = PollFd { fd: fd as i32, events: 1 | 4, revents: 0 };
    let ts = [0i64; 2];
    sc(nr::PPOLL, [&mut p as *mut PollFd as i64, 1, ts.as_ptr() as i64, 0, 0, 0]);
    check(b"empty queue polls POLLOUT only", p.revents as i64, 4);
    send(fd, b"x", 0, 0);
    p.revents = 0;
    sc(nr::PPOLL, [&mut p as *mut PollFd as i64, 1, ts.as_ptr() as i64, 0, 0, 0]);
    check(b"full non-empty queue polls POLLIN only", p.revents as i64, 1);
    close(fd); mq_unlink(b"/mqt_poll");
}

unsafe fn t_notify() {
    mq_unlink(b"/mqt_nf");
    let fd = mq_open(b"/mqt_nf", O_CREAT | O_RDWR | O_NONBLOCK, Some((4, 16)));
    let usr1 = 10i64;
    let mask: u64 = 1 << (usr1 - 1);
    sc(nr::SIGPROCMASK, [0, &mask as *const u64 as i64, 0, 8, 0, 0]); // SIG_BLOCK
    let sev: [i64; 8] = [0x1234, usr1 | (0i64 << 32), 0, 0, 0, 0, 0, 0]; // SIGEV_SIGNAL
    check(b"mq_notify register", sc(nr::MQ_NOTIFY, [fd, sev.as_ptr() as i64, 0, 0, 0, 0]), 0);
    check(b"second mq_notify is EBUSY", sc(nr::MQ_NOTIFY, [fd, sev.as_ptr() as i64, 0, 0, 0, 0]), EBUSY);
    let ts = [0i64; 2]; let mut info = [0u8; 128];
    check(b"no signal before a message", sc(nr::SIGTIMEDWAIT, [&mask as *const u64 as i64, info.as_mut_ptr() as i64, ts.as_ptr() as i64, 8, 0, 0]), -11);
    send(fd, b"n", 0, 0);
    check(b"SIGEV_SIGNAL delivered on first message", sc(nr::SIGTIMEDWAIT, [&mask as *const u64 as i64, info.as_mut_ptr() as i64, ts.as_ptr() as i64, 8, 0, 0]), usr1);
    check(b"siginfo si_code is SI_MESGQ", i32::from_ne_bytes([info[8], info[9], info[10], info[11]]) as i64, -3);
    check(b"siginfo si_value carries sigev_value", i64::from_ne_bytes([info[24], info[25], info[26], info[27], info[28], info[29], info[30], info[31]]), 0x1234);
    send(fd, b"m", 0, 0);
    check(b"notification is one-shot", sc(nr::SIGTIMEDWAIT, [&mask as *const u64 as i64, info.as_mut_ptr() as i64, ts.as_ptr() as i64, 8, 0, 0]), -11);
    close(fd); mq_unlink(b"/mqt_nf");
}

unsafe fn t_ipcns() {
    mq_unlink(b"/mqt_ns");
    let fd = mq_open(b"/mqt_ns", O_CREAT | O_RDWR, Some((2, 8)));
    let pid = fork();
    if pid == 0 {
        let seen_before = mq_open(b"/mqt_ns", O_RDWR, None) >= 0;
        if !seen_before { _exit(10); }
        if sc(nr::UNSHARE, [0x0800_0000, 0, 0, 0, 0, 0]) != 0 { _exit(11); }
        if mq_open(b"/mqt_ns", O_RDWR, None) != ENOENT { _exit(12); } // must not see the parent's queue
        let own = mq_open(b"/mqt_ns", O_CREAT | O_EXCL | O_RDWR, Some((1, 4)));
        if own < 0 { _exit(13); }
        _exit(0);
    }
    let mut st = 0; waitpid(pid, &mut st, 0);
    check(b"child: same ns sees queue, new ipc ns does not", ((st >> 8) & 0xff) as i64, 0);
    let mut attr = [0i64; 8];
    sc(nr::MQ_GETSETATTR, [fd, 0, attr.as_mut_ptr() as i64, 0, 0, 0]);
    check(b"parent queue untouched by the child's namesake", attr[1], 2);
    close(fd); mq_unlink(b"/mqt_ns");
}

unsafe fn list_dir(path: &[u8], want: &[u8]) -> bool {
    let mut nb = [0u8; 96]; let p = cs(path, &mut nb);
    let d = sc(nr::OPENAT, [AT_FDCWD, p, O_RDONLY | O_DIRECTORY, 0, 0, 0]);
    if d < 0 { return false; }
    let mut buf = [0u8; 1024]; let mut found = false;
    loop {
        let n = sc(nr::GETDENTS64, [d, buf.as_mut_ptr() as i64, 1024, 0, 0, 0]);
        if n <= 0 { break; }
        let mut off = 0usize;
        while off < n as usize {
            let reclen = u16::from_le_bytes([buf[off + 16], buf[off + 17]]) as usize;
            let nm = &buf[off + 19..off + reclen];
            let l = nm.iter().position(|&c| c == 0).unwrap_or(nm.len());
            if &nm[..l] == want { found = true; }
            off += reclen;
        }
    }
    close(d);
    found
}

unsafe fn t_fs() {
    mq_unlink(b"/mqt_fs");
    let fd = mq_open(b"/mqt_fs", O_CREAT | O_RDWR, Some((4, 16)));
    send(fd, b"hello", 0, 0); send(fd, b"abc", 0, 0);
    truth(b"readdir /dev/mqueue lists the queue", list_dir(b"/dev/mqueue", b"mqt_fs"));
    let mut a = [0u8; 96]; let mut b = [0u8; 96]; let mut c = [0u8; 96];
    sc(nr::MKDIRAT, [AT_FDCWD, cs(b"/tmp/mqmnt", &mut a), 0o755, 0, 0, 0]);
    let r = sc(nr::MOUNT, [cs(b"mqueue", &mut b), cs(b"/tmp/mqmnt", &mut a), cs(b"mqueue", &mut c), 0, 0, 0]);
    check(b"mount -t mqueue mqueue /tmp/mqmnt", r, 0);
    truth(b"readdir of the mount lists the queue", list_dir(b"/tmp/mqmnt", b"mqt_fs"));
    let mut p = [0u8; 96];
    let f = sc(nr::OPENAT, [AT_FDCWD, cs(b"/tmp/mqmnt/mqt_fs", &mut p), O_RDONLY, 0, 0, 0]);
    truth(b"open queue file through the mount", f >= 0);
    let mut txt = [0u8; 96];
    let n = sc(nr::READ, [f, txt.as_mut_ptr() as i64, 96, 0, 0, 0]);
    truth(b"QSIZE file read has text", n > 20);
    truth(b"QSIZE counts 8 queued bytes", n > 8 && &txt[..6] == b"QSIZE:" && txt[6] == b'8' && txt[7] == b' ');
    close(f);
    check(b"unlink through the mount (rm)", sc(nr::UNLINKAT, [AT_FDCWD, cs(b"/tmp/mqmnt/mqt_fs", &mut p), 0, 0, 0, 0]), 0);
    check(b"queue is gone after rm", mq_open(b"/mqt_fs", O_RDWR, None), ENOENT);
    truth(b"readdir no longer lists it", !list_dir(b"/dev/mqueue", b"mqt_fs"));
    close(fd);
}

unsafe fn t_proc() {
    let mut p = [0u8; 96]; let mut buf = [0u8; 2048];
    let f = sc(nr::OPENAT, [AT_FDCWD, cs(b"/proc/sys/fs/mqueue/msg_max", &mut p), O_RDONLY, 0, 0, 0]);
    truth(b"/proc/sys/fs/mqueue/msg_max opens", f >= 0);
    let n = sc(nr::READ, [f, buf.as_mut_ptr() as i64, 64, 0, 0, 0]);
    truth(b"msg_max reads 10", n >= 2 && &buf[..2] == b"10");
    close(f);
    for nm in [&b"/proc/sys/fs/mqueue/msgsize_max"[..], b"/proc/sys/fs/mqueue/queues_max", b"/proc/sys/fs/mqueue/msg_default", b"/proc/sys/fs/mqueue/msgsize_default"] {
        let f = sc(nr::OPENAT, [AT_FDCWD, cs(nm, &mut p), O_RDONLY, 0, 0, 0]);
        truth(b"mqueue sysctl file opens", f >= 0);
        close(f);
    }
    let f = sc(nr::OPENAT, [AT_FDCWD, cs(b"/proc/mounts", &mut p), O_RDONLY, 0, 0, 0]);
    let n = sc(nr::READ, [f, buf.as_mut_ptr() as i64, 2048, 0, 0, 0]);
    let needle = b"mqueue /dev/mqueue mqueue";
    let mut found = false;
    if n > 0 { let n = n as usize; let mut i = 0; while i + needle.len() <= n { if &buf[i..i + needle.len()] == needle { found = true; break; } i += 1; } }
    truth(b"/proc/mounts lists /dev/mqueue", found);
    close(f);
}

unsafe fn in_ms(ms: i64) -> [i64; 2] { let t = now_ns() + ms * 1_000_000; [t / 1_000_000_000, t % 1_000_000_000] }

const EACCES: i64 = -13; const EPERM: i64 = -1; const EINVAL: i64 = -22; const EBADF: i64 = -9; const O_WRONLY: i64 = 1; const O_PATH: i64 = 0x20_0000;

/// mq_open with a mode.
unsafe fn mq_mode(name: &[u8], oflag: i64, mode: i64) -> i64 {
    let mut nb = [0u8; 96];
    sc(nr::MQ_OPEN, [cs(name, &mut nb), oflag, mode, 0, 0, 0])
}
/// Open, and close again: 0 or the error.
unsafe fn may(name: &[u8], oflag: i64) -> i64 { let q = mq_mode(name, oflag, 0o666); if q >= 0 { close(q); 0 } else { q } }
unsafe fn at(n: i64, path: &[u8], a: i64, b: i64) -> i64 { let mut pb = [0u8; 96]; sc(n, [AT_FDCWD, cs(path, &mut pb), a, b, 0, 0]) }

/// Run `f` as a user (gid the same, no other groups); its failed checks are added.
unsafe fn as_user(id: i64, f: unsafe fn()) {
    let k = fork();
    if k == 0 {
        FAILS = 0;
        if sc(nr::SETGROUPS, [0; 6]) != 0 || sc(nr::SETRESGID, [id, id, id, 0, 0, 0]) != 0 || sc(nr::SETRESUID, [id, id, id, 0, 0, 0]) != 0 { _exit(99); }
        f();
        _exit(FAILS);
    }
    let mut st = 0;
    waitpid(k, &mut st, 0);
    check(b"checks as another user", st as i64, 0);
}

unsafe fn owner_1000() {
    sc(nr::UMASK, [0o022, 0, 0, 0, 0, 0]);
    let q = mq_mode(b"/mqt_p_user", O_CREAT | O_EXCL | O_RDWR, 0o666);
    truth(b"a user makes a queue", q >= 0);
    close(q);
    check(b"queue 0600 of root: read", may(b"/mqt_p_600", O_RDONLY), EACCES);
    check(b"queue 0600 of root: write", may(b"/mqt_p_600", O_WRONLY), EACCES);
    check(b"queue 0600 of root: open or create", may(b"/mqt_p_600", O_CREAT | O_RDWR), EACCES);
    check(b"queue 0600 of root: EEXIST comes first", may(b"/mqt_p_600", O_CREAT | O_EXCL | O_RDWR), EEXIST);
    check(b"queue 0644 of root: read", may(b"/mqt_p_644", O_RDONLY), 0);
    check(b"queue 0644 of root: read and write", may(b"/mqt_p_644", O_RDWR), EACCES);
    check(b"queue 0644 of root: by its path", at(nr::OPENAT, b"/dev/mqueue/mqt_p_644", O_RDWR, 0), EACCES);
    check(b"unlink a queue of root", mq_unlink(b"/mqt_p_644"), EPERM);
    check(b"unlink a queue of root by its path", at(nr::UNLINKAT, b"/dev/mqueue/mqt_p_644", 0, 0), EPERM);
    check(b"chmod a queue of root", at(nr::FCHMODAT, b"/dev/mqueue/mqt_p_644", 0o666, 0), EPERM);
    check(b"access a queue of root", at(nr::FACCESSAT, b"/dev/mqueue/mqt_p_644", 2, 0), EACCES);
    let q = at(nr::OPENAT, b"/dev/mqueue/mqt_p_600", O_PATH, 0);
    let (mut buf, mut pr) = ([0u8; 8192], 0u32);
    truth(b"a queue opens with O_PATH without permission", q >= 0);
    check(b"O_PATH descriptor: receive", recv(q, &mut buf, &mut pr, 0), EBADF);
    check(b"O_PATH descriptor: read", sc(nr::READ, [q, buf.as_mut_ptr() as i64, 80, 0, 0, 0]), EBADF);
    check(b"O_PATH descriptor: F_GETFL shows no access mode", sc(nr::FCNTL, [q, 3, 0, 0, 0, 0]) & 3, 0);
    check(b"O_PATH descriptor: fchown", sc(nr::FCHOWN, [q, 1000, -1, 0, 0, 0]), EBADF);
    check(b"O_PATH descriptor: fchownat of a queue of root", chown_at(q, 1000), EPERM);
    close(q);
    let q = at(nr::OPENAT, b"/dev/mqueue/mqt_p_user", O_PATH, 0);
    check(b"O_PATH descriptor: fchownat of the own queue", chown_at(q, 1000), 0);
    close(q);
    check(b"chown a queue of root", at(nr::FCHOWNAT, b"/dev/mqueue/mqt_p_644", 1000, -1), EPERM);
    check(b"give the own queue away", at(nr::FCHOWNAT, b"/dev/mqueue/mqt_p_user", 1001, -1), EPERM);
    check(b"group permission: read", may(b"/mqt_p_grp", O_RDONLY), 0);
    check(b"group permission: write", may(b"/mqt_p_grp", O_WRONLY), EACCES);
    check(b"open with access mode 3 needs both", at(nr::OPENAT, b"/dev/mqueue/mqt_p_grp", 3, 0), EACCES);
    check(b"mq_open with access mode 3", may(b"/mqt_p_grp", 3), EINVAL);
}
unsafe fn chown_at(fd: i64, uid: i64) -> i64 { let e = [0u8; 1]; sc(nr::FCHOWNAT, [fd, e.as_ptr() as i64, uid, -1, 0x1000, 0]) }

/// A user namespace without a map: its root is nobody over the queues of the initial IPC namespace.
unsafe fn userns_1003() {
    if sc(nr::UNSHARE, [0x1000_0000, 0, 0, 0, 0, 0]) != 0 { check(b"unshare a user namespace", -1, 0); return; }
    check(b"make a queue without an id map", may(b"/mqt_p_uns", O_CREAT | O_EXCL | O_RDWR), 0);
    check(b"open the own queue", may(b"/mqt_p_uns", O_RDWR), 0);
    check(b"namespace root and a queue of root: open", may(b"/mqt_p_600", O_RDONLY), EACCES);
    check(b"namespace root and a queue of root: unlink", mq_unlink(b"/mqt_p_600"), EPERM);
    check(b"remove the own queue", mq_unlink(b"/mqt_p_uns"), 0);
}

/// A descriptor that was handed over works with the access it was opened for.
static mut SOCK: [i32; 2] = [-1; 2];
unsafe fn handed_1004() {
    let (mut byte, mut ctl) = ([0u8; 1], [0u64; 3]);
    let iov = [byte.as_mut_ptr() as u64, 1];
    let mut mh = [0u64, 0, iov.as_ptr() as u64, 1, ctl.as_mut_ptr() as u64, 24, 0];
    check(b"receive a descriptor", sc(nr::RECVMSG, [SOCK[1] as i64, mh.as_mut_ptr() as i64, 0, 0, 0, 0]), 1);
    let q = ctl[2] as u32 as i64;
    check(b"the queue cannot be opened", may(b"/mqt_p_600", O_RDWR), EACCES);
    check(b"send on the descriptor", send(q, b"hand", 0, 0), 0);
    let (mut buf, mut pr) = ([0u8; 8192], 0u32);
    check(b"receive on the descriptor", recv(q, &mut buf, &mut pr, 0), 4);
}

/// mq_open sets close-on-exec, an open of the path only on request. `mqtest fds A B` looks at them after an exec.
unsafe fn t_exec() {
    let a = mq_mode(b"/mqt_p_644", O_RDWR | O_NONBLOCK, 0);
    let b = at(nr::OPENAT, b"/dev/mqueue/mqt_p_644", O_RDWR | O_NONBLOCK, 0);
    truth(b"open for the exec check", a >= 0 && b >= 0 && a < 100 && b < 100);
    check(b"mq_open: FD_CLOEXEC", sc(nr::FCNTL, [a, 1, 0, 0, 0, 0]), 1);
    check(b"open: no FD_CLOEXEC", sc(nr::FCNTL, [b, 1, 0, 0, 0, 0]), 0);
    let k = fork();
    if k == 0 {
        let n = |v: i64| [b'0' + (v / 10) as u8, b'0' + (v % 10) as u8, 0];
        let (na, nb) = (n(a), n(b));
        let path = b"/bin/mqtest\0";
        let argv = [path.as_ptr(), b"fds\0".as_ptr(), na.as_ptr(), nb.as_ptr(), core::ptr::null()];
        let env = [core::ptr::null::<u8>()];
        sc(nr::EXECVE, [path.as_ptr() as i64, argv.as_ptr() as i64, env.as_ptr() as i64, 0, 0, 0]);
        _exit(98);
    }
    let mut st = 0;
    waitpid(k, &mut st, 0);
    check(b"descriptors after an exec", st as i64, 0);
    close(a); close(b);
}
unsafe fn after_exec(argv: *const *const u8) -> ! {
    let n = |i: usize| { let p = *argv.add(i); (*p - b'0') as i64 * 10 + (*p.add(1) - b'0') as i64 };
    let mut a = [0i64; 8];
    let mut attr = |fd| sc(nr::MQ_GETSETATTR, [fd, 0, a.as_mut_ptr() as i64, 0, 0, 0]);
    _exit((attr(n(2)) != EBADF) as i32 + 2 * (attr(n(3)) != 0) as i32);
}

unsafe fn other_1001() {
    check(b"umask of the maker: no write for others", may(b"/mqt_p_user", O_RDWR), EACCES);
    check(b"umask of the maker: read for others", may(b"/mqt_p_user", O_RDONLY), 0);
    check(b"unlink a queue of another user", mq_unlink(b"/mqt_p_user"), EPERM);
}

/// After root gave it the queue.
unsafe fn owner_1001() {
    check(b"new owner opens it", may(b"/mqt_p_600", O_RDWR), 0);
    check(b"new owner sets the mode", at(nr::FCHMODAT, b"/dev/mqueue/mqt_p_600", 0o400, 0), 0);
    check(b"new owner without write permission", may(b"/mqt_p_600", O_RDWR), EACCES);
    check(b"new owner removes it", mq_unlink(b"/mqt_p_600"), 0);
}

unsafe fn t_permissions() {
    for n in [&b"/mqt_p_600"[..], b"/mqt_p_644", b"/mqt_p_user", b"/mqt_p_grp", b"/mqt_p_uns"] { mq_unlink(n); }
    let old = sc(nr::UMASK, [0; 6]);
    let a = mq_mode(b"/mqt_p_600", O_CREAT | O_EXCL | O_RDWR | O_NONBLOCK, 0o600);
    let b = mq_mode(b"/mqt_p_644", O_CREAT | O_EXCL | O_RDWR | O_NONBLOCK, 0o644);
    let g = mq_mode(b"/mqt_p_grp", O_CREAT | O_EXCL | O_RDWR, 0o640);
    check(b"chown the group of a queue", at(nr::FCHOWNAT, b"/dev/mqueue/mqt_p_grp", -1, 1000), 0);
    close(g);
    sc(nr::UMASK, [old, 0, 0, 0, 0, 0]);
    truth(b"queues for the permission checks", a >= 0 && b >= 0);
    let r = mq_mode(b"/mqt_p_644", O_RDONLY | O_NONBLOCK, 0);
    check(b"send on a read-only descriptor", send(r, b"x", 0, 0), EBADF);
    let w = mq_mode(b"/mqt_p_644", O_WRONLY | O_NONBLOCK, 0);
    let (mut buf, mut pr) = ([0u8; 8192], 0u32);
    check(b"receive on a write-only descriptor", recv(w, &mut buf, &mut pr, 0), EBADF);
    check(b"read on a write-only descriptor", sc(nr::READ, [w, buf.as_mut_ptr() as i64, 80, 0, 0, 0]), EBADF);
    as_user(1000, owner_1000);
    as_user(1003, userns_1003);
    check(b"socketpair", sc(nr::SOCKETPAIR, [1, 1, 0, core::ptr::addr_of_mut!(SOCK) as i64, 0, 0]), 0);
    let ctl = [20u64, 1 | 1 << 32, a as u64]; // cmsg_len, SOL_SOCKET + SCM_RIGHTS, the descriptor
    let byte = [1u8];
    let iov = [byte.as_ptr() as u64, 1];
    let mh = [0u64, 0, iov.as_ptr() as u64, 1, ctl.as_ptr() as u64, 24, 0];
    check(b"hand a descriptor over", sc(nr::SENDMSG, [SOCK[0] as i64, mh.as_ptr() as i64, 0, 0, 0, 0]), 1);
    as_user(1004, handed_1004);
    close(SOCK[0] as i64); close(SOCK[1] as i64);
    t_exec();
    check(b"root removes the queue of the group", mq_unlink(b"/mqt_p_grp"), 0);
    as_user(1001, other_1001);
    check(b"root opens the queue of a user", may(b"/mqt_p_user", O_RDWR), 0);
    check(b"chown a queue", at(nr::FCHOWNAT, b"/dev/mqueue/mqt_p_600", 1001, 1001), 0);
    as_user(1001, owner_1001);
    check(b"fchmod a queue", sc(nr::FCHMOD, [b, 0o666, 0, 0, 0, 0]), 0);
    for q in [a, b, r, w] { close(q); }
    check(b"root removes the queue of a user", mq_unlink(b"/mqt_p_user"), 0);
    check(b"root removes its queue", mq_unlink(b"/mqt_p_644"), 0);
}

/// RLIMIT_MSGQUEUE: a queue of 4 messages of 16 bytes counts 4 * (16 + 96).
unsafe fn limit_1002() {
    let lim = [1024u64, 1024];
    check(b"prlimit RLIMIT_MSGQUEUE", sc(nr::PRLIMIT64, [0, 12, lim.as_ptr() as i64, 0, 0, 0]), 0);
    let make = |n: &[u8]| mq_open(n, O_CREAT | O_EXCL | O_RDWR, Some((4, 16)));
    let (a, b) = (make(b"/mqt_l_a"), make(b"/mqt_l_b"));
    truth(b"two queues within the limit", a >= 0 && b >= 0);
    check(b"the third is over it", make(b"/mqt_l_c"), -24);
    mq_unlink(b"/mqt_l_a");
    check(b"a removed queue counts while it is open", make(b"/mqt_l_c"), -24);
    close(a);
    let c = make(b"/mqt_l_c");
    truth(b"room again after its last close", c >= 0);
    for q in [b, c] { close(q); }
    mq_unlink(b"/mqt_l_b"); mq_unlink(b"/mqt_l_c");
}

/// No free descriptor: EMFILE, and no queue is left behind.
unsafe fn no_descriptor_1005() {
    let lim = [16u64, 16];
    check(b"prlimit RLIMIT_NOFILE", sc(nr::PRLIMIT64, [0, 7, lim.as_ptr() as i64, 0, 0, 0]), 0);
    let mut last = 0;
    while { let q = at(nr::OPENAT, b"/dev/null", O_RDONLY, 0); if q >= 0 { last = q; } q >= 0 } {}
    check(b"mq_open without a free descriptor", may(b"/mqt_nofd", O_CREAT | O_EXCL | O_RDWR), -24);
    close(last);
    check(b"it made no queue", may(b"/mqt_nofd", O_RDWR), ENOENT);
}

/// A mount shows the queues of the namespace it was made in, to everybody, and is empty once that is gone.
unsafe fn t_mount_ns() {
    let (mut a, mut b, mut p) = ([0u8; 96], [0u8; 96], [0u8; 96]);
    let dir = cs(b"/tmp/mqmnt_ns", &mut a);
    let mq = cs(b"mqueue", &mut b);
    let inner = cs(b"/tmp/mqmnt_ns/mqt_inner", &mut p);
    sc(nr::MKDIRAT, [AT_FDCWD, dir, 0o755, 0, 0, 0]);
    mq_unlink(b"/mqt_outer");
    let outer = mq_open(b"/mqt_outer", O_CREAT | O_RDWR, Some((2, 8)));
    let k = fork();
    if k == 0 {
        if sc(nr::UNSHARE, [0x0800_0000, 0, 0, 0, 0, 0]) != 0 { _exit(1); }
        if mq_open(b"/mqt_inner", O_CREAT | O_EXCL | O_RDWR, Some((1, 4))) < 0 { _exit(2); }
        if sc(nr::MOUNT, [mq, dir, mq, 0, 0, 0]) != 0 { _exit(3); }
        if !list_dir(b"/tmp/mqmnt_ns", b"mqt_inner") || list_dir(b"/tmp/mqmnt_ns", b"mqt_outer") { _exit(4); }
        if !list_dir(b"/dev/mqueue", b"mqt_outer") || list_dir(b"/dev/mqueue", b"mqt_inner") { _exit(5); }
        // The parent removes the queue by its path.
        let end = now_ns() + 5_000_000_000;
        loop {
            let q = mq_open(b"/mqt_inner", O_RDONLY, None);
            if q == ENOENT { break; }
            if q >= 0 { close(q); }
            if now_ns() > end { _exit(6); }
        }
        _exit(0);
    }
    let end = now_ns() + 5_000_000_000;
    let mut seen = false;
    while !seen && now_ns() < end { seen = list_dir(b"/tmp/mqmnt_ns", b"mqt_inner"); }
    truth(b"a mount shows its own namespace to others", seen && !list_dir(b"/tmp/mqmnt_ns", b"mqt_outer"));
    check(b"unlink there through the mount", sc(nr::UNLINKAT, [AT_FDCWD, inner, 0, 0, 0, 0]), 0);
    let mut st = 0; waitpid(k, &mut st, 0);
    check(b"child: its mount and /dev/mqueue", ((st >> 8) & 0xff) as i64, 0);
    // The last namespace goes a moment after its last process.
    let end = now_ns() + 3_000_000_000;
    let mut r;
    loop {
        r = sc(nr::OPENAT, [AT_FDCWD, inner, O_CREAT | O_RDWR, 0o600, 0, 0]);
        if r >= 0 { close(r); sc(nr::UNLINKAT, [AT_FDCWD, inner, 0, 0, 0, 0]); }
        if r < 0 || now_ns() > end { break; }
    }
    check(b"no new queue once the namespace is gone", r, EACCES);
    check(b"umount it", sc(nr::UMOUNT2, [dir, 0, 0, 0, 0, 0]), 0);
    close(outer); mq_unlink(b"/mqt_outer");
    // Many namespaces, one after the other: each mount has the queues of its own only.
    let k = fork();
    if k == 0 {
        for i in 0..200 {
            if sc(nr::UNSHARE, [0x0800_0000, 0, 0, 0, 0, 0]) != 0 { _exit(1); }
            let made = i % 2 == 0;
            if made { let q = mq_open(b"/mqt_inner", O_CREAT | O_EXCL | O_RDWR, Some((1, 4))); if q < 0 { _exit(2); } close(q); }
            if sc(nr::MOUNT, [mq, dir, mq, 0, 0, 0]) != 0 { _exit(3); }
            if list_dir(b"/tmp/mqmnt_ns", b"mqt_inner") != made { _exit(4); }
            if sc(nr::UMOUNT2, [dir, 0, 0, 0, 0, 0]) != 0 { _exit(5); }
        }
        _exit(0);
    }
    let mut st = 0; waitpid(k, &mut st, 0);
    check(b"200 namespaces in a row", ((st >> 8) & 0xff) as i64, 0);
}

/// The queues of an IPC namespace go with it: neither a limit nor a later namespace sees them.
unsafe fn t_dead_namespaces() {
    let mut bad = 0;
    for _ in 0..100 {
        let k = fork();
        if k == 0 {
            if sc(nr::UNSHARE, [0x0800_0000, 0, 0, 0, 0, 0]) != 0 { _exit(1); }
            // The last namespace goes a moment after its last process.
            let end = now_ns() + 3_000_000_000;
            loop {
                let q = mq_mode(b"/mqt_left", O_CREAT | O_EXCL | O_RDWR, 0o600);
                if q >= 0 { _exit(0); }
                if q != -24 || now_ns() > end { _exit(2); }
            }
        }
        let mut st = 0;
        waitpid(k, &mut st, 0);
        bad += (st != 0) as i64;
    }
    check(b"a queue in each of 100 namespaces, one after the other", bad, 0);
}

/// Another process that makes one queue after the other, all with names of its own, and must get back what it sent.
unsafe fn own_queues() -> ! {
    loop {
        let q = mq_open(b"/mqt_own", O_CREAT | O_EXCL | O_RDWR, Some((4, 16)));
        if q < 0 { _exit(21); }
        let (mut buf, mut pr) = ([0u8; 16], 0u32);
        for m in [&b"one"[..], b"two", b"six"] { if send(q, m, 0, in_ms(2000).as_ptr() as i64) != 0 { _exit(22); } }
        for m in [&b"one"[..], b"two", b"six"] {
            if recv(q, &mut buf, &mut pr, in_ms(2000).as_ptr() as i64) != 3 || &buf[..3] != m { _exit(23); }
        }
        if mq_unlink(b"/mqt_own") != 0 { _exit(24); }
        close(q);
    }
}

extern "C" fn one_recv(fd: *mut u8) -> *mut u8 {
    let (mut buf, mut pr) = ([0u8; 16], 0u32);
    unsafe { recv(fd as i64, &mut buf, &mut pr, in_ms(100).as_ptr() as i64) as *mut u8 }
}

/// Receives that wait on queues which go away, beside the queues of another process.
unsafe fn t_two_processes() {
    let other = fork();
    if other == 0 { own_queues(); }
    let mut ok = true;
    for _ in 0..200 {
        mq_unlink(b"/mqt_wait");
        let q = mq_open(b"/mqt_wait", O_CREAT | O_RDWR, Some((4, 16)));
        let (mut t, mut r) = ([0usize; 4], core::ptr::null_mut());
        for x in t.iter_mut() { ok &= pthread_create(x, core::ptr::null(), one_recv, q as *mut u8) == 0; }
        let (mut buf, mut pr) = ([0u8; 16], 0u32);
        recv(q, &mut buf, &mut pr, in_ms(5).as_ptr() as i64);
        mq_unlink(b"/mqt_wait");
        close(q);
        // Nothing was sent: a time-out, or the queue was closed.
        for x in t { pthread_join(x, &mut r); ok &= r as i64 == ETIMEDOUT || r as i64 == -9; }
    }
    truth(b"receive on a queue that is closed: time-out or EBADF", ok);
    let mut st = 0;
    check(b"the other process still works on its own queues", waitpid(other, &mut st, 1) as i64, 0);
    kill(other, 9);
    waitpid(other, &mut st, 0);
    mq_unlink(b"/mqt_own");
}

/// A receiver that waits has the queue until it returns; one that was killed does not count as waiting.
unsafe fn t_waiting_receiver() {
    let q = mq_open(b"/mqt_rest", O_CREAT | O_RDWR, Some((4, 16)));
    let (mut t, mut r) = (0usize, core::ptr::null_mut());
    check(b"a thread that receives", pthread_create(&mut t, core::ptr::null(), one_recv_long, q as *mut u8) as i64, 0);
    sleep_ms(100);
    mq_unlink(b"/mqt_rest");
    check(b"send to the removed queue", send(q, b"last", 0, 0), 0);
    close(q);
    pthread_join(t, &mut r);
    check(b"the waiting receiver gets it", r as i64, 4);

    let q = mq_open(b"/mqt_kill", O_CREAT | O_RDWR | O_NONBLOCK, Some((4, 16)));
    let k = fork();
    if k == 0 {
        one_recv_long(mq_open(b"/mqt_kill", O_RDWR, None) as *mut u8);
        _exit(1);
    }
    sleep_ms(100);
    kill(k, 9);
    let mut st = 0;
    waitpid(k, &mut st, 0);
    let set: u64 = 1 << (34 - 1);
    sc(nr::SIGPROCMASK, [0, &set as *const u64 as i64, 0, 8, 0, 0]);
    let sev: [u64; 8] = [7, 34, 0, 0, 0, 0, 0, 0]; // SIGEV_SIGNAL, signal 34
    // The slot of a killed thread is freed a moment after the wait.
    let mut got = 0;
    for _ in 0..20 {
        let (mut buf, mut pr) = ([0u8; 16], 0u32);
        sc(nr::MQ_NOTIFY, [q, sev.as_ptr() as i64, 0, 0, 0, 0]);
        send(q, b"n", 0, 0);
        let ts = [0i64, 100_000_000];
        got = sc(nr::SIGTIMEDWAIT, [&set as *const u64 as i64, 0, ts.as_ptr() as i64, 8, 0, 0]);
        recv(q, &mut buf, &mut pr, 0);
        if got == 34 { break; }
    }
    check(b"notification after a receiver was killed", got, 34);
    close(q);
    mq_unlink(b"/mqt_kill");
}
unsafe fn sleep_ms(ms: i64) { let t = [ms / 1000, ms % 1000 * 1_000_000]; sc(nr::PPOLL, [0, 0, t.as_ptr() as i64, 0, 0, 0]); }
extern "C" fn one_recv_long(fd: *mut u8) -> *mut u8 {
    let (mut buf, mut pr) = ([0u8; 16], 0u32);
    unsafe { recv(fd as i64, &mut buf, &mut pr, in_ms(5000).as_ptr() as i64) as *mut u8 }
}

/// Open against unlink of the same name.
unsafe fn t_open_unlink() {
    let mut kids = [0i32; 3];
    let end = now_ns() + 2_000_000_000;
    for (k, x) in kids.iter_mut().enumerate() {
        *x = fork();
        if *x != 0 { continue; }
        while now_ns() < end {
            let q = match k {
                0 => { let r = mq_unlink(b"/mqt_race"); if r != 0 && r != ENOENT { _exit(31); } continue; }
                1 => mq_open(b"/mqt_race", O_CREAT | O_RDWR | O_NONBLOCK, Some((2, 16))),
                _ => mq_open(b"/mqt_race", O_RDWR | O_NONBLOCK, None),
            };
            if q == ENOENT && k == 2 { continue; }
            if q < 0 { _exit(32); }
            let mut attr = [0i64; 8];
            if sc(nr::MQ_GETSETATTR, [q, 0, attr.as_mut_ptr() as i64, 0, 0, 0]) != 0 || attr[1] != 2 || attr[2] != 16 { _exit(33); }
            close(q);
        }
        _exit(0);
    }
    for x in kids { let mut st = 0; waitpid(x, &mut st, 0); check(b"open against unlink", st as i64, 0); }
    mq_unlink(b"/mqt_race");
}

#[no_mangle]
pub unsafe extern "C" fn main(argc: i32, argv: *mut *mut u8, _envp: *mut *mut u8) -> i32 {
    if argc == 4 { after_exec(argv as *const *const u8); }
    t_priority_order();
    t_nonblock_and_timeout();
    t_blocking_wakeup();
    t_poll();
    t_notify();
    t_ipcns();
    t_mount_ns();
    t_fs();
    t_proc();
    t_permissions();
    as_user(1002, limit_1002);
    as_user(1005, no_descriptor_1005);
    t_dead_namespaces();
    t_two_processes();
    t_open_unlink();
    t_waiting_receiver();
    puts(b"--- mqtest done: "); putn(FAILS as i64); puts(b" failed ---\n");
    FAILS
}

#[panic_handler]
fn panic(_info: &core::panic::PanicInfo) -> ! { unsafe { exit(134); } }
