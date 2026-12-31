//! sockrace: a socket that one thread closes while another thread is inside a call on it.
//!
//! On Linux the call keeps the socket (`fdget`) to its end: it neither reaches the socket that gets the descriptor number
//! next nor one of another process, a blocked call stays blocked on the old socket and is woken by that one's events, and
//! the socket goes away when the call returns, or with the thread (a signal, exit, exec).
//!
//! `foreign`: threads of one process call with a buffer whose pages have to be faulted in while a sibling closes both
//! ends; other processes keep making connections and look for bytes they never sent, or miss some of theirs.
//! `fresh`: a new socket begins with the default options, however many were made before it. It says so when no new socket had
//! the inode number of a closed one: then the run shows little.
//! The other cases need no luck: the call is blocked when the descriptor is closed.
//!
//!   sockrace                all cases
//!   sockrace -c CASE [SECS] one case (`foreign` for SECS per call kind, default 4; `fresh` for at least 15)
//!   sockrace -c nomem [off] sockets closed while the kernel heap gives the process nothing of 1 KiB or more (boot with
//!                           kmem.failinj=1; `off`: without that, on any system)
//!   sockrace -b             speed: ns per send+recv
//!   sockrace -b close       speed: ns per close of a socket, with few and with many others open, and per socket at the end of a process
//!   sockrace -b lo          speed: 1, 4 and 8 connections over 127.0.0.1 at a time, to compare net.loshard=0 with other values

use std::sync::atomic::{AtomicI32, AtomicI64, AtomicU32, AtomicU64, Ordering::SeqCst};
use std::sync::Arc;
use std::time::{Duration, Instant};

#[repr(C)] struct Iov { base: *mut u8, len: usize }
#[repr(C)] struct Msg { name: *mut u8, namelen: u32, iov: *mut Iov, iovlen: usize, ctl: *mut u8, ctllen: usize, flags: i32 }
#[repr(C)] struct SigAct { f: usize, mask: [u64; 16], flags: i32, rest: usize }

extern "C" {
    fn socket(d: i32, t: i32, p: i32) -> i32;
    fn socketpair(d: i32, t: i32, p: i32, sv: *mut i32) -> i32;
    fn bind(fd: i32, a: *const u8, l: u32) -> i32;
    fn listen(fd: i32, n: i32) -> i32;
    fn connect(fd: i32, a: *const u8, l: u32) -> i32;
    fn accept(fd: i32, a: *mut u8, l: *mut u32) -> i32;
    fn getsockname(fd: i32, a: *mut u8, l: *mut u32) -> i32;
    fn shutdown(fd: i32, how: i32) -> i32;
    fn setsockopt(fd: i32, l: i32, o: i32, v: *const u8, n: u32) -> i32;
    fn getsockopt(fd: i32, l: i32, o: i32, v: *mut u8, n: *mut u32) -> i32;
    fn sched_setaffinity(p: i32, n: usize, m: *const u64) -> i32;
    fn sched_getaffinity(p: i32, n: usize, m: *mut u64) -> i32;
    fn send(fd: i32, b: *const u8, n: usize, f: i32) -> isize;
    fn recv(fd: i32, b: *mut u8, n: usize, f: i32) -> isize;
    fn sendto(fd: i32, b: *const u8, n: usize, f: i32, a: *const u8, l: u32) -> isize;
    fn sendmsg(fd: i32, m: *const Msg, f: i32) -> isize;
    fn recvmsg(fd: i32, m: *mut Msg, f: i32) -> isize;
    fn write(fd: i32, b: *const u8, n: usize) -> isize;
    fn read(fd: i32, b: *mut u8, n: usize) -> isize;
    fn close(fd: i32) -> i32;
    fn fstat(fd: i32, st: *mut u64) -> i32;
    fn unshare(f: i32) -> i32;
    fn dup(fd: i32) -> i32;
    fn dup2(fd: i32, to: i32) -> i32;
    fn fcntl(fd: i32, c: i32, ...) -> i32;
    fn fork() -> i32;
    fn waitpid(p: i32, st: *mut i32, o: i32) -> i32;
    fn _exit(c: i32) -> !;
    fn kill(p: i32, s: i32) -> i32;
    fn alarm(s: u32) -> u32;
    fn getrlimit(w: i32, l: *mut [u64; 2]) -> i32;
    fn setrlimit(w: i32, l: *const [u64; 2]) -> i32;
    fn sigaction(s: i32, a: *const SigAct, o: *mut SigAct) -> i32;
    fn syscall(n: i64, ...) -> i64;
    fn memfd_create(n: *const u8, f: u32) -> i32;
    fn ftruncate(fd: i32, n: i64) -> i32;
    fn mmap(a: *mut u8, n: usize, p: i32, f: i32, fd: i32, o: i64) -> *mut u8;
    fn epoll_create1(f: i32) -> i32;
    fn execv(p: *const u8, a: *const *const u8) -> i32;
    fn madvise(a: *mut u8, n: usize, w: i32) -> i32;
}

const UNIX: i32 = 1;
const INET: i32 = 2;
const STREAM: i32 = 1;
const DGRAM: i32 = 2;
const SEQ: i32 = 5;
const DONTWAIT: i32 = 0x40;
const NOSIG: i32 = 0x4000;
const EAGAIN: i32 = 11;
/// Level SOL_SOCKET and the types SCM_RIGHTS and SCM_CREDENTIALS, as they lie in a control message.
const RIGHTS: u64 = 1 | 1 << 32;
const CREDS: u64 = 1 | 2 << 32;
const PASSCRED: i32 = 16;
const EINTR: i32 = 4;
const EBADF: i32 = 9;
#[cfg(target_arch = "x86_64")] const SYS_TKILL: i64 = 200;
#[cfg(target_arch = "x86_64")] const SYS_CLONE: i64 = 56;
#[cfg(target_arch = "aarch64")] const SYS_CLONE: i64 = 220;
const SYS_CLOSE_RANGE: i64 = 436;
#[cfg(target_arch = "x86_64")] const SYS_DUP3: i64 = 292;
#[cfg(target_arch = "aarch64")] const SYS_DUP3: i64 = 24;
#[cfg(target_arch = "aarch64")] const SYS_TKILL: i64 = 130;
#[cfg(target_arch = "x86_64")] const SYS_GETTID: i64 = 186;
#[cfg(target_arch = "aarch64")] const SYS_GETTID: i64 = 178;

fn errno() -> i32 { std::io::Error::last_os_error().raw_os_error().unwrap_or(0) }
fn ms(n: u64) { std::thread::sleep(Duration::from_millis(n)); }
fn pair(ty: i32) -> [i32; 2] {
    let mut s = [0; 2];
    assert!(unsafe { socketpair(UNIX, ty, 0, s.as_mut_ptr()) } == 0, "socketpair: errno {}", errno());
    s
}
fn shut(fd: i32) { assert!(unsafe { close(fd) } == 0, "close({fd}): errno {}", errno()); }
/// `Err(errno)` or what the call returned.
fn res(n: isize) -> Result<usize, i32> { if n < 0 { Err(errno()) } else { Ok(n as usize) } }

struct Out { bad: u32 }
impl Out {
    fn say(&mut self, ok: bool, what: &str, how: &str) {
        println!("sockrace: {} {what}{}{how}", if ok { "PASS" } else { "FAIL" }, if how.is_empty() { "" } else { ": " });
        if !ok { self.bad += 1; }
    }
}

/// Memory shared by forked processes.
fn shared<T>() -> &'static T {
    let p = unsafe { mmap(std::ptr::null_mut(), 4096, 3, 0x21, -1, 0) };
    assert!(p as isize != -1, "mmap: errno {}", errno());
    unsafe { &*(p as *const T) }
}

fn unmap<T>(p: &'static T) {
    extern "C" { fn munmap(a: *mut u8, n: usize) -> i32; }
    unsafe { munmap(p as *const T as *mut u8, 4096); }
}

// ── bytes in another process ────────────────────────────────────────────────

const BIG: usize = 212992;
#[derive(Default)]
struct Count {
    stop: AtomicU32, pairs: AtomicU64, foreign: AtomicU64, lost: AtomicU64,
    /// Control messages nobody sent: descriptors, credentials, others; and the first of them that is no descriptor
    /// (level and type, length, then pid, uid and gid of credentials).
    fds: AtomicU64, creds: AtomicU64, other: AtomicU64, first: [AtomicU64; 4],
}

impl Count {
    /// The control messages in `ctl`, of which recvmsg says that `len` bytes are filled.
    fn control(&self, ctl: &[u64; 8], len: usize) {
        let mut at = 0;
        while at + 16 <= len.min(64) {
            let (n, what) = (ctl[at / 8] as usize, ctl[at / 8 + 1]);
            let body = |i: usize| ctl.get(at / 8 + 2 + i).copied().unwrap_or(0);
            match what {
                RIGHTS => {
                    for i in 0..n.saturating_sub(16).min(48 - at.min(48)) / 4 { unsafe { close((body(i / 2) >> (i % 2 * 32)) as i32); } }
                    self.fds.fetch_add(1, SeqCst);
                }
                _ => {
                    if what == CREDS { &self.creds } else { &self.other }.fetch_add(1, SeqCst);
                    if self.first[1].compare_exchange(0, n.max(1) as u64, SeqCst, SeqCst).is_ok() {
                        for (to, v) in [(0, what), (2, body(0)), (3, body(1))] { self.first[to].store(v, SeqCst); }
                    }
                }
            }
            if n < 16 { break; }
            at += (n + 7) & !7;
        }
    }

    fn said(&self) -> String {
        let f = |i: usize| self.first[i].load(SeqCst);
        if f(1) == 0 { return String::new(); }
        let mut s = format!(", the first: level {} type {} length {}", f(0) as u32, f(0) >> 32, f(1));
        if f(0) == CREDS { s += &format!(" (SCM_CREDENTIALS: pid {} uid {} gid {})", f(2) as u32, f(2) >> 32, f(3) as u32); }
        s
    }
}


/// A buffer full of 'X' whose pages are present in the file but not in the address space after `cold`.
struct Cold(*mut u8);
unsafe impl Send for Cold {}
impl Cold {
    fn new() -> Cold {
        let fd = unsafe { memfd_create(c"sockrace".as_ptr() as *const u8, 0) };
        assert!(fd >= 0 && unsafe { ftruncate(fd, BIG as i64) } == 0, "memfd: errno {}", errno());
        let p = unsafe { mmap(std::ptr::null_mut(), BIG, 3, 1, fd, 0) };
        assert!(p as isize != -1, "mmap: errno {}", errno());
        unsafe { std::ptr::write_bytes(p, b'X', BIG); close(fd); }
        Cold(p)
    }
    fn cold(&self) { assert!(unsafe { madvise(self.0, BIG, 4) } == 0, "madvise: errno {}", errno()); }
}

fn call(op: &str, fd: i32, b: &Cold, extra: i32) -> Result<usize, i32> {
    let mut iov = Iov { base: b.0, len: if op == "sendmsg seqpacket" { BIG / 2 } else { BIG } };
    let mut c = [20u64, 1 | 1 << 32, extra as u64]; // SOL_SOCKET, SCM_RIGHTS
    let mut m = Msg { name: std::ptr::null_mut(), namelen: 0, iov: &mut iov, iovlen: 1, ctl: std::ptr::null_mut(), ctllen: 0, flags: 0 };
    res(unsafe {
        match op {
            "send" => send(fd, b.0, BIG, NOSIG | DONTWAIT),
            "send seqpacket" => send(fd, b.0, BIG / 2, NOSIG | DONTWAIT),
            "sendmsg" | "sendmsg seqpacket" => {
                m.ctl = c.as_mut_ptr() as *mut u8;
                m.ctllen = 20;
                sendmsg(fd, &m, NOSIG | DONTWAIT)
            }
            "recv" => recv(fd, b.0, BIG, DONTWAIT),
            "recv seqpacket" => recv(fd, b.0, BIG, DONTWAIT),
            _ => recvmsg(fd, &mut m, DONTWAIT),
        }
    })
}

/// The process that must not notice anything: makes connections, looks for foreign bytes in them, and for its own.
fn victim(ty: i32, c: &Count) -> ! {
    let mut b = vec![0u8; BIG];
    while c.stop.load(SeqCst) == 0 {
        let s = pair(ty);
        let mine = [b'v'; 64];
        for fd in s { unsafe { send(fd, mine.as_ptr(), 64, NOSIG | DONTWAIT); } }
        let t = Instant::now();
        while t.elapsed() < Duration::from_micros(150) { std::hint::spin_loop(); }
        for fd in s {
            let (mut own, mut foreign) = (0, 0);
            loop {
                let mut ctl = [0u64; 8];
                let mut iov = Iov { base: b.as_mut_ptr(), len: b.len() };
                let mut m = Msg { name: std::ptr::null_mut(), namelen: 0, iov: &mut iov, iovlen: 1, ctl: ctl.as_mut_ptr() as *mut u8, ctllen: 64, flags: 0 };
                let n = unsafe { recvmsg(fd, &mut m, DONTWAIT) };
                if n <= 0 { break; }
                c.control(&ctl, m.ctllen);
                own += b[..n as usize].iter().filter(|&&x| x == b'v').count();
                foreign += b[..n as usize].iter().filter(|&&x| x != b'v').count();
            }
            if foreign > 0 { c.foreign.fetch_add(1, SeqCst); }
            if own != 64 { c.lost.fetch_add(1, SeqCst); }
        }
        shut(s[0]);
        shut(s[1]);
        c.pairs.fetch_add(1, SeqCst);
    }
    unsafe { _exit(0) }
}

fn foreign(o: &mut Out, op: &'static str, secs: u64) {
    let ty = if op.ends_with("seqpacket") { SEQ } else { STREAM };
    let c: &'static Count = shared();
    let kids: Vec<i32> = (0..2).map(|_| { let p = unsafe { fork() }; if p == 0 { victim(ty, c) } p }).collect();
    // The caller and the closer take turns: `turn` is the round both are in, `ends` its two descriptors.
    let turn = Arc::new(AtomicU64::new(0));
    let done = Arc::new(AtomicU64::new(0));
    let ends = Arc::new([AtomicI32::new(0), AtomicI32::new(0)]);
    let took = Arc::new(AtomicU64::new(50_000));
    let got = Arc::new(AtomicU64::new(0));
    let (t2, d2, e2, k2, g2) = (turn.clone(), done.clone(), ends.clone(), took.clone(), got.clone());
    let caller = std::thread::spawn(move || {
        let b = Cold::new();
        let extra = unsafe { dup(1) };
        for r in 1u64.. {
            b.cold();
            d2.store(r, SeqCst);
            loop {
                let t = t2.load(SeqCst);
                if t == u64::MAX { return; }
                if t == r { break; }
                std::hint::spin_loop();
            }
            let t = Instant::now();
            let n = call(op, e2[0].load(SeqCst), &b, extra);
            if op.starts_with("recv") && matches!(n, Ok(n) if n > 0) { g2.fetch_add(1, SeqCst); }
            // A running average of how long the call takes: the closer aims into it.
            k2.store((k2.load(SeqCst) * 7 + t.elapsed().as_nanos().min(1_000_000) as u64) / 8, SeqCst);
        }
    });
    let t = Instant::now();
    let mut rounds = 0u64;
    let mut x = 12345u64;
    while t.elapsed() < Duration::from_secs(secs) {
        rounds += 1;
        while done.load(SeqCst) != rounds { std::hint::spin_loop(); }
        let s = pair(ty);
        for i in 0..2 { ends[i].store(s[i], SeqCst); }
        x = x.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        let wait = Duration::from_nanos((x >> 33) % (took.load(SeqCst) + 2000));
        turn.store(rounds, SeqCst);
        let w = Instant::now();
        while w.elapsed() < wait { std::hint::spin_loop(); }
        shut(s[0]);
        shut(s[1]);
    }
    while done.load(SeqCst) != rounds + 1 { std::hint::spin_loop(); }
    turn.store(u64::MAX, SeqCst);
    caller.join().unwrap();
    c.stop.store(1, SeqCst);
    let mut dead = 0;
    for k in kids { let mut st = 0; unsafe { waitpid(k, &mut st, 0); } if st != 0 { dead += 1; } }
    let (f, l, d, g) = (c.foreign.load(SeqCst), c.lost.load(SeqCst), c.fds.load(SeqCst), got.load(SeqCst));
    let (cr, ot) = (c.creds.load(SeqCst), c.other.load(SeqCst));
    o.say(cr + ot == 0, &format!("foreign {op}, control messages"), &format!("{cr} of credentials (SCM_CREDENTIALS), {ot} of another type{}", c.said()));
    o.say(f + l + d + g + dead == 0, &format!("foreign {op}"), &format!(
        "{rounds} rounds, {} connections of others: {f} got foreign bytes, {d} a foreign descriptor (SCM_RIGHTS), {l} lost bytes; {g} stolen reads, {dead} dead",
        c.pairs.load(SeqCst)));
}

/// Sockets that changed their options are closed; all that are made afterwards must have the default ones.
fn fresh(o: &mut Out, secs: u64) {
    let get = |fd: i32, opt: i32, v: &mut [u64; 2]| {
        let mut l = 16u32;
        *v = [0; 2];
        assert!(unsafe { getsockopt(fd, 1, opt, v.as_mut_ptr() as *mut u8, &mut l) } == 0, "getsockopt {opt}: errno {}", errno());
        *v != [0; 2]
    };
    let (mut all, one) = ([0u64; 16], [1u64]);
    let pinned = unsafe { sched_getaffinity(0, 128, all.as_mut_ptr()) >= 0 && sched_setaffinity(0, 8, one.as_ptr()) == 0 };
    // `st_ino`, the second field on both processors: in LeandrOS the number that the state of a socket is kept by.
    let ino = |fd: i32| { let mut st = [0u64; 32]; assert!(unsafe { fstat(fd, st.as_mut_ptr()) } == 0, "fstat: errno {}", errno()); st[1] };
    let (mut used, mut again) = (Vec::new(), 0);
    for i in 0..40 {
        let fd = unsafe { socket(UNIX, STREAM, 0) };
        used.push(ino(fd));
        let (on, wait) = (1i32, [1u64, 0]);
        assert!(fd >= 0 && unsafe { setsockopt(fd, 1, PASSCRED, &on as *const i32 as *const u8, 4) } == 0, "SO_PASSCRED {i}: errno {}", errno());
        assert!(unsafe { setsockopt(fd, 1, 20, wait.as_ptr() as *const u8, 16) } == 0, "SO_RCVTIMEO {i}: errno {}", errno());
        shut(fd);
    }
    let (t, mut n, mut old) = (Instant::now(), 0u64, None);
    let mut v = [0u64; 2];
    while old.is_none() && t.elapsed() < Duration::from_secs(secs) {
        for _ in 0..1000 {
            let fd = unsafe { socket(UNIX, STREAM, 0) };
            assert!(fd >= 0, "socket: errno {}", errno());
            n += 1;
            again += used.contains(&ino(fd)) as u32;
            let (cred, wait) = (get(fd, PASSCRED, &mut v), get(fd, 20, &mut v));
            shut(fd);
            if cred || wait { old = Some((n, cred, wait)); break; }
        }
    }
    if pinned { unsafe { sched_setaffinity(0, 128, all.as_ptr()); } }
    o.say(old.is_none(), "fresh", &match old {
        None => format!("{n} new sockets{} had the default options, {}", if pinned { " on one processor" } else { "" },
                        if again == 0 { "but none had the number of a closed one: NOT REACHED, more seconds may do (-c fresh SECS)".to_string() }
                        else { format!("{again} of them with the number of a closed one") }),
        Some((n, c, w)) => format!("new socket number {n} had the options of a closed one (SO_PASSCRED {c}, SO_RCVTIMEO {w})"),
    });
}

// ── a blocked call ──────────────────────────────────────────────────────────

/// What the blocked thread waits in.
#[derive(Clone, Copy, PartialEq)]
enum Do { Recv, Read, RecvMsg, Send, Accept }

struct Blocked { h: std::thread::JoinHandle<()>, tid: Arc<AtomicI64>, r: Arc<std::sync::Mutex<Option<(Result<usize, i32>, Vec<u8>)>>> }

/// A thread that is blocked in `what` on `fd` when this returns.
fn block(fd: i32, what: Do) -> Blocked {
    let tid = Arc::new(AtomicI64::new(0));
    let r = Arc::new(std::sync::Mutex::new(None));
    let (t2, r2) = (tid.clone(), r.clone());
    let h = std::thread::spawn(move || {
        let mut b = vec![b'X'; if what == Do::Send { 100 } else { 256 }];
        t2.store(unsafe { syscall(SYS_GETTID) }, SeqCst);
        let mut iov = Iov { base: b.as_mut_ptr(), len: b.len() };
        let mut m = Msg { name: std::ptr::null_mut(), namelen: 0, iov: &mut iov, iovlen: 1, ctl: std::ptr::null_mut(), ctllen: 0, flags: 0 };
        let n = res(unsafe {
            match what {
                Do::Recv => recv(fd, b.as_mut_ptr(), b.len(), 0),
                Do::Read => read(fd, b.as_mut_ptr(), b.len()),
                Do::RecvMsg => recvmsg(fd, &mut m, 0),
                Do::Send => send(fd, b.as_ptr(), b.len(), NOSIG),
                Do::Accept => accept(fd, std::ptr::null_mut(), std::ptr::null_mut()) as isize,
            }
        });
        b.truncate(match (what, n) { (Do::Send | Do::Accept, _) | (_, Err(_)) => 0, (_, Ok(n)) => n });
        *r2.lock().unwrap() = Some((n, b));
    });
    while tid.load(SeqCst) == 0 { ms(1); }
    ms(100);
    Blocked { h, tid, r }
}

impl Blocked {
    fn blocked(&self) -> bool { self.r.lock().unwrap().is_none() }
    /// Its result, if it returns within 5 s.
    fn wait(self) -> Option<(Result<usize, i32>, Vec<u8>)> {
        let t = Instant::now();
        while self.blocked() { if t.elapsed() > Duration::from_secs(5) { return None; } ms(2); }
        let _ = self.h.join();
        let r = self.r.lock().unwrap().take();
        r
    }
}

/// Everything `fd` has to read right now, and whether the end of file (or a reset) follows, waiting up to `max` for it.
fn drain(fd: i32, max: u64) -> (Vec<u8>, bool) {
    let mut v = Vec::new();
    let mut b = [0u8; 4096];
    let t = Instant::now();
    loop {
        match res(unsafe { recv(fd, b.as_mut_ptr(), b.len(), DONTWAIT) }) {
            Ok(0) => return (v, true),
            Ok(n) => v.extend_from_slice(&b[..n]),
            Err(EAGAIN) => { if t.elapsed() >= Duration::from_millis(max) { return (v, false); } ms(2); }
            Err(_) => return (v, true),
        }
    }
}

fn lo(port: u16) -> [u8; 16] {
    let mut a = [0u8; 16];
    a[0] = INET as u8;
    a[2..4].copy_from_slice(&port.to_be_bytes());
    a[4..8].copy_from_slice(&[127, 0, 0, 1]);
    a
}
fn port_of(fd: i32) -> u16 {
    let (mut a, mut l) = ([0u8; 28], 28u32);
    assert!(unsafe { getsockname(fd, a.as_mut_ptr(), &mut l) } == 0, "getsockname: errno {}", errno());
    u16::from_be_bytes([a[2], a[3]])
}

/// The address of a socket made by `sock`.
#[derive(Clone)]
struct Addr(Vec<u8>);
static NAMES: AtomicU32 = AtomicU32::new(0);

/// A bound socket (listening, if a stream) and its address.
fn sock(dom: i32, ty: i32) -> (i32, Addr) {
    let fd = unsafe { socket(dom, ty, 0) };
    assert!(fd >= 0, "socket: errno {}", errno());
    let mut a = lo(0).to_vec();
    if dom == UNIX {
        a = vec![UNIX as u8, 0, 0];
        a.extend_from_slice(format!("sockrace-{}-{}", std::process::id(), NAMES.fetch_add(1, SeqCst)).as_bytes());
    }
    assert!(unsafe { bind(fd, a.as_ptr(), a.len() as u32) } == 0, "bind: errno {}", errno());
    if ty != DGRAM { assert!(unsafe { listen(fd, 5) } == 0, "listen: errno {}", errno()); }
    if dom == INET { a = lo(port_of(fd)).to_vec(); }
    (fd, Addr(a))
}
fn conn(dom: i32, ty: i32, a: &Addr) -> Result<i32, i32> {
    let fd = unsafe { socket(dom, ty, 0) };
    assert!(fd >= 0, "socket: errno {}", errno());
    if unsafe { connect(fd, a.0.as_ptr(), a.0.len() as u32) } != 0 { let e = errno(); shut(fd); return Err(e); }
    Ok(fd)
}
/// A connected pair of `dom`.
fn link(dom: i32, ty: i32) -> [i32; 2] {
    if dom == UNIX { return pair(ty); }
    if ty == DGRAM {
        // Two UDP sockets connected to each other.
        let ((a, aa), (b, ba)) = (sock(dom, ty), sock(dom, ty));
        for (f, x) in [(a, &ba), (b, &aa)] { assert!(unsafe { connect(f, x.0.as_ptr(), x.0.len() as u32) } == 0, "connect: errno {}", errno()); }
        return [a, b];
    }
    let (l, a) = sock(dom, ty);
    let c = conn(dom, ty, &a).unwrap_or_else(|e| panic!("connect: errno {e}"));
    let s = unsafe { accept(l, std::ptr::null_mut(), std::ptr::null_mut()) };
    assert!(s >= 0, "accept: errno {}", errno());
    shut(l);
    [c, s]
}
fn put(fd: i32, b: &[u8]) { assert!(unsafe { send(fd, b.as_ptr(), b.len(), NOSIG) } == b.len() as isize, "send: errno {}", errno()); }

const KINDS: [(&str, i32, i32); 5] = [("unix stream", UNIX, STREAM), ("unix seqpacket", UNIX, SEQ), ("unix datagram", UNIX, DGRAM), ("tcp", INET, STREAM), ("udp", INET, DGRAM)];

/// recv blocked on a socket whose descriptor is closed and becomes another socket that has data.
fn redirect(o: &mut Out) {
    for (name, dom, ty) in KINDS {
        for (what, call) in [(Do::Recv, "recv"), (Do::Read, "read"), (Do::RecvMsg, "recvmsg")] {
            let old = link(dom, ty);
            let new = link(dom, ty);
            let t = block(old[0], what);
            shut(old[0]);
            let same = unsafe { fcntl(new[0], 0, old[0]) }; // F_DUPFD: the lowest free number from the closed one on
            put(new[1], b"new");
            ms(100);
            let held = t.blocked();
            if held { put(old[1], b"old"); }
            let r = t.wait();
            let kept = drain(new[0], 1000).0;
            let gone = ty == DGRAM && dom == INET || drain(old[1], 2000).1 || ty == DGRAM;
            let ok = same == old[0] && held && gone && matches!(&r, Some((Ok(3), b)) if b == b"old") && kept == b"new";
            o.say(ok, &format!("closed under a blocked {call}, {name}"), &format!(
                "stayed blocked {held}, got {:?}, the socket now at the number has {:?}, peer sees the end {gone}{}",
                r.map(|(n, b)| (n, String::from_utf8_lossy(&b).into_owned())), String::from_utf8_lossy(&kept), if same == old[0] { "" } else { " (number not reused)" }));
            for fd in [same, new[0], new[1], old[1]] { shut(fd); }
        }
    }
    // A bound datagram socket that is not connected.
    for (name, dom) in [("unix", UNIX), ("udp", INET)] {
        let (fd, a) = sock(dom, DGRAM);
        let t = block(fd, Do::Recv);
        shut(fd);
        let (new, na) = sock(dom, DGRAM);
        let s = unsafe { socket(dom, DGRAM, 0) };
        let to = |a: &Addr, b: &[u8]| res(unsafe { sendto(s, b.as_ptr(), b.len(), 0, a.0.as_ptr(), a.0.len() as u32) });
        let _ = to(&na, b"new");
        ms(100);
        let held = t.blocked();
        let sent = to(&a, b"old");
        let r = t.wait();
        let kept = drain(new, 1000).0;
        // The address is free once the call is over.
        ms(20);
        let again = unsafe { socket(dom, DGRAM, 0) };
        let free = unsafe { bind(again, a.0.as_ptr(), a.0.len() as u32) } == 0;
        o.say(new == fd && held && free && sent == Ok(3) && matches!(&r, Some((Ok(3), b)) if b == b"old") && kept == b"new",
              &format!("closed under a blocked recv, bound {name} datagram"),
              &format!("stayed blocked {held}, send to it {sent:?}, got {r:?}, new one has {kept:?}, address free after {free}"));
        for fd in [new, s, again] { shut(fd); }
    }
}

fn redirect_accept(o: &mut Out) {
    for (name, dom, ty) in KINDS {
        if ty == DGRAM { continue; }
        let (l, a) = sock(dom, ty);
        let t = block(l, Do::Accept);
        shut(l);
        let (new, na) = sock(dom, ty);
        let c1 = conn(dom, ty, &na);
        ms(100);
        let held = t.blocked();
        let c2 = conn(dom, ty, &a);
        let r = t.wait();
        // Which of the two connections did it take?
        let mut right = false;
        if let (Some((Ok(s), _)), Ok(c)) = (&r, c2) { put(c, b"old"); right = drain(*s as i32, 300).0 == b"old"; shut(*s as i32); }
        ms(20);
        let after = conn(dom, ty, &a);
        o.say(new == l && held && right && c1.is_ok() && after.is_err(), &format!("closed under a blocked accept, {name}"),
              &format!("closed {l}, the new one is {new}, connect to that {c1:?}, stayed blocked {held}, accept {:?}, right connection {right}, connect afterwards {after:?}", r.map(|x| x.0)));
        for fd in [Ok(new), c1, c2, after].into_iter().flatten() { shut(fd); }
    }
}

/// Where the threads of this process and of its children wait: name and state, the system call with its arguments, wchan.
fn waits() {
    let me = std::process::id();
    let text = |p: String| std::fs::read_to_string(p).unwrap_or_else(|e| format!("({e})")).trim().to_string();
    for p in std::fs::read_dir("/proc").into_iter().flatten().flatten().filter_map(|e| e.file_name().to_str()?.parse::<u32>().ok()) {
        let stat = text(format!("/proc/{p}/stat"));
        let parent = stat.rsplit(") ").next().and_then(|r| r.split(' ').nth(1)?.parse::<u32>().ok());
        if p != me && parent != Some(me) { continue; }
        for t in std::fs::read_dir(format!("/proc/{p}/task")).into_iter().flatten().flatten() {
            let d = format!("/proc/{p}/task/{}", t.file_name().to_string_lossy());
            let stat = text(format!("{d}/stat"));
            println!("sockrace:   {} {}, syscall {}, wchan {}", if p == me { "self" } else { "child" },
                     stat.split(' ').take(4).collect::<Vec<_>>().join(" "), text(format!("{d}/syscall")), text(format!("{d}/wchan")));
        }
    }
}

/// Says that a case begins; if it is not over (dropped) after 20 s, that is a failure and the end of the program.
///
/// The cases fork children that start threads. std holds a lock while a thread starts and while it ends (its list of stack guards),
/// and a child made in that moment has it taken for ever: its first new thread never runs, on Linux too. So the thread of a `Limit`
/// has started when `new` returns, takes no lock while the case runs, and is gone after the drop.
struct Limit { over: Arc<AtomicU32>, h: Option<std::thread::JoinHandle<()>> }
impl Limit {
    fn new(what: String) -> Self {
        println!("sockrace: start {what}");
        let (over, runs) = (Arc::new(AtomicU32::new(0)), Arc::new(AtomicU32::new(0)));
        let (o, r) = (over.clone(), runs.clone());
        let h = std::thread::spawn(move || {
            r.store(1, SeqCst);
            let t = Instant::now();
            while o.load(SeqCst) == 0 {
                if t.elapsed() > Duration::from_secs(20) { println!("sockrace: FAIL {what}: not over after 20 s"); waits(); std::process::exit(1); }
                ms(20);
            }
        });
        while runs.load(SeqCst) == 0 { ms(1); }
        Self { over, h: Some(h) }
    }
}
impl Drop for Limit {
    fn drop(&mut self) {
        self.over.store(1, SeqCst);
        if let Some(h) = self.h.take() { let _ = h.join(); }
    }
}

/// A blocked accept has the number of its descriptor from the start and keeps it: no other call gets it or can use it, and it is
/// free again however the accept ends.
fn accept_number(o: &mut Out) {
    let free = |fd: i32| { let d = unsafe { dup(fd) }; if d >= 0 { shut(d); } d };
    let status = |kid: i32| { let mut st = 0; unsafe { waitpid(kid, &mut st, 0); } if st & 0x7f == 0 { st >> 8 & 0xff } else { -(st & 0x7f) } };
    let act = SigAct { f: nothing as *const () as usize, mask: [0; 16], flags: 0, rest: 0 };
    unsafe { sigaction(10, &act, std::ptr::null_mut()); }
    for (name, dom, ty) in KINDS {
        if ty == DGRAM { continue; }
        let (l, a) = sock(dom, ty);
        let n = free(l);

        let limit = Limit::new(format!("the number of a blocked accept, {name}"));
        let t = block(l, Do::Accept);
        let next = free(l);
        // Not dup2(): that of musl tries again for as long as the kernel answers EBUSY, on Linux too.
        let onto = res(unsafe { syscall(SYS_DUP3, l as i64, n as i64, 0i64) } as isize);
        let shut_it = res(unsafe { close(n) } as isize);
        let range = res(unsafe { syscall(SYS_CLOSE_RANGE, n as i64, n as i64, 0i64) } as isize);
        let still = free(l);
        // A child has no such call: the number is free there.
        let kid = unsafe { fork() };
        if kid == 0 { unsafe { _exit(dup(l)) } }
        let child = status(kid);
        let c = conn(dom, ty, &a);
        let r = t.wait().map(|x| x.0);
        o.say(next == n + 1 && onto == Err(16) && shut_it == Err(EBADF) && range == Ok(0) && still == n + 1 && child == n && r == Some(Ok(n as usize)),
              &format!("the number of a blocked accept, {name}"),
              &format!("free before {n}, meanwhile {next}, dup3 to it {onto:?}, close {shut_it:?}, close_range {range:?}, free after them {still}, in a child {child}, accept {r:?}"));
        if let Some(Ok(s)) = r { shut(s as i32); }
        if let Ok(c) = c { shut(c); }

        // A signal ends the call.
        drop(limit);
        let limit = Limit::new(format!("the number after a signal, {name}"));
        let t = block(l, Do::Accept);
        unsafe { syscall(SYS_TKILL, t.tid.load(SeqCst), 10i64); }
        let r = t.wait().map(|x| x.0);
        let after = free(l);
        o.say(r == Some(Err(EINTR)) && after == n, &format!("the number after a signal, {name}"), &format!("free before {n}, accept {r:?}, free after {after}"));

        // Without a free number the call doesn't wait.
        drop(limit);
        let limit = Limit::new(format!("accept at the descriptor limit, {name}"));
        let mut lim = [0u64; 2];
        unsafe { getrlimit(7, &mut lim); setrlimit(7, &[n as u64, lim[1]]); }
        let t = block(l, Do::Accept);
        let r = t.wait().map(|x| x.0);
        unsafe { setrlimit(7, &lim); }
        let after = free(l);
        o.say(r == Some(Err(24)) && after == n, &format!("accept at the descriptor limit, {name}"), &format!("{r:?}, free after {after}, before {n}"));
        if r.is_none() { return; } // it still waits

        // An execve ends the call.
        drop(limit);
        let limit = Limit::new(format!("the number after an execve, {name}"));
        let kid = unsafe { fork() };
        if kid == 0 {
            let _t = block(l, Do::Accept);
            let a = [b"/proc/self/exe\0".as_ptr(), b"-free\0".as_ptr(), std::ptr::null()];
            unsafe { execv(a[0], a.as_ptr()); _exit(255) }
        }
        let after = status(kid);
        o.say(after == n, &format!("the number after an execve, {name}"), &format!("free before {n}, in the new program {after}"));

        // Another process with the same table is killed in the call.
        drop(limit);
        let limit = Limit::new(format!("the number after a kill of a process that shares the table, {name}"));
        let kid = unsafe { syscall(SYS_CLONE, 0x400i64 | 17, 0i64, 0i64, 0i64, 0i64) } as i32; // CLONE_FILES | SIGCHLD
        if kid == 0 { unsafe { accept(l, std::ptr::null_mut(), std::ptr::null_mut()); _exit(0) } }
        ms(100);
        let next = free(l);
        unsafe { kill(kid, 9); }
        let st = status(kid);
        let after = free(l);
        o.say(next == n + 1 && st == -9 && after == n, &format!("the number after a kill of a process that shares the table, {name}"),
              &format!("free before {n}, meanwhile {next}, afterwards {after}"));

        // The first thread waits in a table that it shares with another process, and a thread with another table calls execve.
        drop(limit);
        let limit = Limit::new(format!("the number after an execve by a thread with another table, {name}"));
        let sh = shared::<[AtomicI32; 3]>();
        let kid = unsafe { fork() };
        if kid == 0 {
            std::thread::spawn(move || {
                until(5000, || sh[0].load(SeqCst) != 0);
                let a = [b"/proc/self/exe\0".as_ptr(), b"-free\0".as_ptr(), std::ptr::null()];
                unsafe { execv(a[0], a.as_ptr()); _exit(255) }
            });
            if unsafe { unshare(0x400) } != 0 { unsafe { _exit(254) } }
            watcher(l, n, sh);
            unsafe { accept(l, std::ptr::null_mut(), std::ptr::null_mut()); _exit(253) }
        }
        let st = status(kid);
        sh[1].store(1, SeqCst);
        until(8000, || sh[2].load(SeqCst) != 0);
        let (took, after) = (sh[0].load(SeqCst) - 1, sh[2].load(SeqCst) - 1);
        o.say(st >= 0 && st < 253 && (took == n || took == n + 1) && after == took, &format!("the number after an execve by a thread with another table, {name}"),
              &format!("free before {n}, the accept took {took}, afterwards {after}, status {st}"));
        drop(limit);
        shut(l);
    }

    // The process that made the table ends while one that waits in it dies; a third one goes on with the table.
    let (l, _a) = sock(UNIX, STREAM);
    let n = free(l);
    let (mut runs, mut kept, mut odd, mut how) = (0, 0, 0, String::new());
    let start = Instant::now();
    while runs < 400 && kept + odd < 5 && start.elapsed() < Duration::from_secs(10) {
        let sh = shared::<[AtomicI32; 3]>();
        let kid = unsafe { fork() };
        if kid == 0 {
            let w = unsafe { syscall(SYS_CLONE, 0x400i64 | 17, 0i64, 0i64, 0i64, 0i64) } as i32;
            if w == 0 { unsafe { accept(l, std::ptr::null_mut(), std::ptr::null_mut()); _exit(0) } }
            watcher(l, n, sh);
            until(5000, || sh[0].load(SeqCst) != 0);
            unsafe { kill(w, 9); }
            let t = Instant::now();
            while t.elapsed() < Duration::from_micros(runs % 100) { std::hint::spin_loop(); }
            unsafe { _exit(0) }
        }
        status(kid);
        sh[1].store(1, SeqCst);
        until(8000, || sh[2].load(SeqCst) != 0);
        let (took, after) = (sh[0].load(SeqCst) - 1, sh[2].load(SeqCst) - 1);
        if (took != n && took != n + 1) || after == -1 {
            odd += 1;
            how = format!(", the last: free before {n}, the accept took {took}, afterwards {after}");
        } else if after != took { kept += 1; }
        unmap(sh);
        runs += 1;
    }
    o.say(kept + odd == 0, "the number after a kill while the owner of the table ends",
          &format!("{runs} rounds, {kept} times it stayed taken, {odd} times something else went wrong{how}"));
    shut(l);
}

/// Wait for `f`, at most `max` ms. No allocation: also for a child made by the bare clone.
fn until(max: u32, mut f: impl FnMut() -> bool) -> bool {
    for _ in 0..max * 5 { if f() { return true; } std::thread::sleep(Duration::from_micros(200)); }
    f()
}

/// A process that shares the caller's descriptor table, in which an accept is about to take a number: `n`, or `n` + 1 if this
/// process has `n` for a moment, to see whether it is free, just then (on Linux too). The number that it took, plus 1, goes to
/// `sh[0]`, or -1 if it took none in 4 s; when `sh[1]` is set, the lowest free number from that one on, plus 1, goes to `sh[2]`
/// once the taken one is free again, or after 2 s.
fn watcher(l: i32, n: i32, sh: &'static [AtomicI32; 3]) {
    if unsafe { syscall(SYS_CLONE, 0x400i64 | 17, 0i64, 0i64, 0i64, 0i64) } != 0 { return; }
    let free = |from: i32| { let d = unsafe { fcntl(l, 0, from) }; if d >= 0 { unsafe { close(d); } } d }; // F_DUPFD
    let mut taken = -2;
    until(4000, || { taken = if free(n) != n { n } else if free(n + 1) != n + 1 { n + 1 } else { -2 }; taken != -2 });
    sh[0].store(taken + 1, SeqCst);
    until(6000, || sh[1].load(SeqCst) != 0);
    until(2000, || free(taken) == taken);
    sh[2].store(free(taken) + 1, SeqCst);
    unsafe { _exit(0) }
}

fn redirect_send(o: &mut Out) {
    for (name, dom, ty) in KINDS {
        if ty == DGRAM { continue; }
        let old = link(dom, ty);
        let new = link(dom, ty);
        let b = vec![b'o'; 1000];
        // Full, and still full after the TCP window has settled.
        for _ in 0..3 { while unsafe { send(old[0], b.as_ptr(), 1000, NOSIG | DONTWAIT) } > 0 {} ms(50); }
        let t = block(old[0], Do::Send);
        shut(old[0]);
        let same = unsafe { fcntl(new[0], 0, old[0]) }; // F_DUPFD: the lowest free number from the closed one on
        ms(100);
        let held = t.blocked();
        let (all, end) = drain(old[1], 3000);
        let r = t.wait();
        let x = all.iter().filter(|&&c| c == b'X').count();
        let stray = drain(new[1], 100).0.len();
        o.say(same == old[0] && held && end && x == 100 && stray == 0 && matches!(r, Some((Ok(100), _))), &format!("closed under a blocked send, {name}"),
              &format!("stayed blocked {held}, returned {:?}, {x} bytes to its peer, {stray} to the socket now at the number, peer sees the end {end}", r.map(|x| x.0)));
        for fd in [same, new[0], new[1], old[1]] { shut(fd); }
    }
}

extern "C" fn nothing(_: i32) {}

/// shutdown() is how a thread stops another one that is blocked: it wakes the call also when close() follows.
fn stop(o: &mut Out) {
    for (name, dom, ty) in KINDS {
        for (what, call) in [(Do::Recv, "recv"), (Do::RecvMsg, "recvmsg")] {
            for how in [0, 2] {
                let s = link(dom, ty);
                let t = block(s[0], what);
                let rc = unsafe { shutdown(s[0], how) };
                shut(s[0]);
                let r = t.wait().map(|x| x.0);
                o.say(rc == 0 && r == Some(Ok(0)), &format!("shutdown({how}) and close stop a {call}, {name}"), &format!("shutdown {rc}, returned {r:?}"));
                shut(s[1]);
            }
        }
        if ty == DGRAM { continue; }
        for how in [0, 2] {
            let (l, a) = sock(dom, ty);
            let t = block(l, Do::Accept);
            let d = unsafe { dup(l) };
            let rc = unsafe { shutdown(l, how) };
            shut(l);
            let r = t.wait().map(|x| x.0);
            let c = conn(dom, ty, &a);
            let again = res(unsafe { accept(d, std::ptr::null_mut(), std::ptr::null_mut()) } as isize);
            o.say(rc == 0 && r == Some(Err(22)) && c == Err(111) && again == Err(22), &format!("shutdown({how}) and close stop an accept, {name}"),
                  &format!("shutdown {rc}, returned {r:?}, connect afterwards {c:?}, accept afterwards {again:?}"));
            shut(d);
        }
    }
    // What was queued, and what still arrives, can be read after shutdown(SHUT_RD) of a TCP socket.
    let s = link(INET, STREAM);
    put(s[1], b"abc");
    ms(50);
    let mut b = [0u8; 8];
    let mut get = || { let n = res(unsafe { recv(s[0], b.as_mut_ptr(), 8, 0) }); (n, b[..n.unwrap_or(0)].to_vec()) };
    unsafe { shutdown(s[0], 0); }
    let (x, y) = (get(), get());
    put(s[1], b"de");
    ms(50);
    let z = get();
    o.say(x.1 == b"abc" && y.0 == Ok(0) && z.1 == b"de", "recv after shutdown(SHUT_RD), tcp", &format!("queued {x:?}, then {y:?}, after another send {z:?}"));
    shut(s[0]);
    shut(s[1]);
}

/// Each way a call can end after its descriptor went: the socket goes with it.
fn ends(o: &mut Out) {
    let a = SigAct { f: nothing as *const () as usize, mask: [0; 16], flags: 0, rest: 0 };
    assert!(unsafe { sigaction(10, &a, std::ptr::null_mut()) } == 0, "sigaction: errno {}", errno());
    for (name, dom, ty) in KINDS {
        if ty == DGRAM { continue; }
        let s = link(dom, ty);
        let t = block(s[0], Do::Recv);
        shut(s[0]);
        let early = drain(s[1], 100).1;
        unsafe { syscall(SYS_TKILL, t.tid.load(SeqCst), 10i64); }
        let r = t.wait().map(|x| x.0);
        let end = drain(s[1], 3000).1;
        o.say(!early && r == Some(Err(EINTR)) && end, &format!("signal during a call on a closed descriptor, {name}"),
              &format!("peer saw the end before {early}, returned {r:?}, peer sees the end {end}"));
        shut(s[1]);

        let s = link(dom, ty);
        let d = unsafe { dup(s[0]) };
        let t = block(s[0], Do::Recv);
        shut(s[0]);
        unsafe { shutdown(d, 2); }
        let r = t.wait().map(|x| x.0);
        o.say(r == Some(Ok(0)), &format!("shutdown wakes a call on a closed descriptor, {name}"), &format!("returned {r:?}"));
        shut(d);
        shut(s[1]);

        // dup and close while the call waits, and a child made meanwhile that lives longer than the call.
        let s = link(dom, ty);
        let t = block(s[0], Do::Recv);
        let mut fail = 0;
        for _ in 0..3000 { let d = unsafe { dup(s[0]) }; if d < 0 || unsafe { close(d) } != 0 { fail += 1; } }
        shut(s[0]);
        let kid = unsafe { fork() };
        if kid == 0 { unsafe { close(s[1]); } ms(20_000); unsafe { _exit(0) } }
        put(s[1], b"old");
        let r = t.wait().map(|x| x.0);
        let end = drain(s[1], 3000).1;
        o.say(fail == 0 && r == Some(Ok(3)) && end, &format!("dup, close and fork during a call, {name}"),
              &format!("{fail} dups failed, returned {r:?}, peer sees the end {end}"));
        unsafe { kill(kid, 9); waitpid(kid, std::ptr::null_mut(), 0); }
        shut(s[1]);

        for how in ["exit", "exec", "exec by a thread", "kill"] {
            let s = link(dom, ty);
            let kid = unsafe { fork() };
            if kid == 0 {
                unsafe { close(s[1]); }
                let _t = block(s[0], Do::Recv);
                unsafe { close(s[0]); }
                ms(200);
                let exec = || { use std::os::unix::process::CommandExt; let _ = std::process::Command::new("/proc/self/exe").arg("-sleep").exec(); unsafe { _exit(3) } };
                match how {
                    "exit" => unsafe { _exit(0) },
                    "exec" => exec(),
                    "kill" => { ms(20_000); unsafe { _exit(0) } }
                    _ => { let _ = std::thread::spawn(exec).join(); }
                }
                unsafe { _exit(4) }
            }
            shut(s[0]);
            let early = drain(s[1], 150).1;
            if how == "kill" { ms(300); unsafe { kill(kid, 9); } }
            let end = drain(s[1], 5000).1;
            o.say(!early && end, &format!("{how} with a thread in a call on a closed descriptor, {name}"), &format!("peer saw the end before {early}, sees it now {end}"));
            unsafe { kill(kid, 9); waitpid(kid, std::ptr::null_mut(), 0); }
            shut(s[1]);
        }
    }
}

/// Two threads close one descriptor at once: one of them does, the other gets EBADF, and nothing else is closed.
fn twice(o: &mut Out) {
    for (name, dom, ty) in KINDS {
        let n = if dom == INET { 300 } else { 4000 };
        let s = link(dom, ty);
        let go = Arc::new([AtomicI32::new(-1), AtomicI32::new(0), AtomicI32::new(0)]);
        let (mut both, mut none, mut other, mut dead) = (0, 0, 0, 0);
        let g = go.clone();
        let h = std::thread::spawn(move || loop {
            let fd = g[0].load(SeqCst);
            if fd == -2 { return; }
            if fd < 0 { std::hint::spin_loop(); continue; }
            g[0].store(-1, SeqCst);
            let r = res(unsafe { close(fd) } as isize);
            g[1].store(match r { Ok(_) => 1, Err(EBADF) => 2, _ => 3 }, SeqCst);
        });
        for _ in 0..n {
            let d = unsafe { dup(s[0]) };
            assert!(d >= 0, "dup: errno {}", errno());
            go[1].store(0, SeqCst);
            go[0].store(d, SeqCst);
            while go[0].load(SeqCst) == d { std::hint::spin_loop(); }
            let me = res(unsafe { close(d) } as isize);
            let him = loop { let v = go[1].load(SeqCst); if v != 0 { break v; } std::hint::spin_loop(); };
            match (me, him) { (Ok(_), 1) => both += 1, (Ok(_), 2) | (Err(EBADF), 1) => {} (Err(EBADF), 2) => none += 1, _ => other += 1 }
        }
        go[0].store(-2, SeqCst);
        let _ = h.join();
        let mut b = [0u8; 8];
        if res(unsafe { send(s[0], b"x".as_ptr(), 1, NOSIG) }) != Ok(1) || res(unsafe { recv(s[1], b.as_mut_ptr(), 8, 0) }) != Ok(1) { dead = 1; }
        o.say(both + none + other + dead == 0, &format!("two threads close one descriptor, {name}"),
              &format!("{n} rounds: {both} times both closed it, {none} times neither, {other} other errors, the socket itself {}", if dead == 0 { "lives" } else { "is gone" }));
        shut(s[0]);
        shut(s[1]);
    }
}

/// Two threads change one descriptor number at once with dup2, dup and close. Whichever comes last has the number; what
/// it replaced is closed, so with every descriptor closed again both peers see the end. close() of a number that names
/// something all the time never says EBADF, nor does a dup2 from it.
fn number(o: &mut Out) {
    #[derive(Clone, Copy)]
    enum Act { Dup2(i32, i32), Dup(i32), DupFd(i32), Close(i32) }
    fn act(a: Act) -> Result<usize, i32> {
        res(unsafe { match a { Act::Dup2(x, y) => dup2(x, y), Act::Dup(x) => dup(x), Act::DupFd(x) => fcntl(x, 0, 0), Act::Close(x) => close(x) } } as isize)
    }
    let file = unsafe { memfd_create(c"sockrace".as_ptr() as *const u8, 0) };
    assert!(file >= 0, "memfd: errno {}", errno());
    for (name, dom, ty) in [("unix stream", UNIX, STREAM), ("tcp", INET, STREAM)] {
        for what in ["dup2 and dup2 onto a free number", "dup2 and dup2 onto a file", "dup2 and dup2 onto a socket", "dup2 onto a free number and dup",
                     "dup2 of a socket onto a file and close", "dup2 of a file onto a socket and close", "dup2 of a socket onto a file and dup2 of that",
                     "dup2 of a file onto a socket and dup of that", "dup2 of a file onto a socket and F_DUPFD of that", "dup2 of a socket onto a file and F_DUPFD of that"] {
            // The second thread: 0 wait, 1 do `job`, 2 done, 3 end.
            let step = Arc::new(AtomicU32::new(0));
            let job = Arc::new(std::sync::Mutex::new((Act::Dup(-1), Ok(0))));
            let (st, jb) = (step.clone(), job.clone());
            let h = std::thread::spawn(move || loop {
                match st.load(SeqCst) {
                    1 => { let a = jb.lock().unwrap().0; st.store(4, SeqCst); let r = act(a); jb.lock().unwrap().1 = r; st.store(2, SeqCst); }
                    3 => return,
                    _ => std::hint::spin_loop(),
                }
            });
            let (mut n, mut lost, mut bad, mut first) = (0u32, 0, 0, None);
            let start = Instant::now();
            while start.elapsed() < Duration::from_millis(1500) && lost + bad < 5 && (dom != INET || n < 300) {
                let (s, t) = (link(dom, ty), link(dom, ty));
                // `num`: the lowest free number, or one that names something.
                let num = unsafe { dup(match what { x if x.contains("onto a file") => file, _ => t[0] }) };
                assert!(num >= 0, "dup: errno {}", errno());
                if what.contains("free") { shut(num); }
                let (mine, his) = match what {
                    "dup2 onto a free number and dup" => (Act::Dup2(s[0], num), Act::Dup(t[0])),
                    "dup2 of a socket onto a file and close" => (Act::Dup2(s[0], num), Act::Close(num)),
                    "dup2 of a file onto a socket and close" => (Act::Dup2(file, num), Act::Close(num)),
                    "dup2 of a socket onto a file and dup2 of that" => (Act::Dup2(s[0], num), Act::Dup2(num, t[0])),
                    "dup2 of a file onto a socket and dup of that" => (Act::Dup2(file, num), Act::Dup(num)),
                    "dup2 of a file onto a socket and F_DUPFD of that" => (Act::Dup2(file, num), Act::DupFd(num)),
                    "dup2 of a socket onto a file and F_DUPFD of that" => (Act::Dup2(s[0], num), Act::DupFd(num)),
                    _ => (Act::Dup2(s[0], num), Act::Dup2(t[0], num)),
                };
                job.lock().unwrap().0 = his;
                step.store(1, SeqCst);
                while step.load(SeqCst) == 1 { std::hint::spin_loop(); }
                let w = Instant::now();
                while w.elapsed() < Duration::from_nanos(n as u64 % 64 * 50) { std::hint::spin_loop(); }
                let a = act(mine);
                while step.load(SeqCst) != 2 { std::hint::spin_loop(); }
                let b = job.lock().unwrap().1;
                // Linux: EBUSY while a dup has the number and not yet the file.
                if a != Ok(num as usize) && a != Err(16) || b.is_err() { bad += 1; first.get_or_insert((a, b)); }
                unsafe { close(num); }
                if let (Act::Dup(_) | Act::DupFd(_), Ok(d)) = (his, b) { if d as i32 != num { shut(d as i32); } }
                shut(s[0]);
                shut(t[0]);
                for fd in [s[1], t[1]] { if !drain(fd, 1000).1 { lost += 1; } shut(fd); }
                n += 1;
            }
            step.store(3, SeqCst);
            let _ = h.join();
            o.say(lost + bad == 0 && n > 0, &format!("{what} by two threads, {name}"),
                  &format!("{n} rounds, {lost} sockets never closed, {bad} calls failed, the first (one, other) {first:?}"));
        }
    }
    shut(file);
}

/// Two threads bind one socket to two paths at once: one of them does, and the other leaves no file behind.
fn twonames(o: &mut Out) {
    let n = 2000;
    let path = |i: usize| format!("/tmp/sockrace-{}-{i}", std::process::id());
    let at = move |fd: i32, i: usize| {
        let mut a = vec![1u8, 0];
        a.extend(path(i).bytes());
        a.push(0);
        res(unsafe { bind(fd, a.as_ptr(), a.len() as u32) } as isize)
    };
    // The socket and the round, for the second thread; its answer.
    let go = Arc::new([AtomicI32::new(-1), AtomicI32::new(0)]);
    let g = go.clone();
    let h = std::thread::spawn(move || loop {
        let fd = g[0].load(SeqCst);
        if fd == -2 { return; }
        if fd < 0 { std::hint::spin_loop(); continue; }
        g[0].store(-1, SeqCst);
        let r = at(fd, 1);
        g[1].store(match r { Ok(_) => 1, Err(22) => 2, _ => 3 }, SeqCst);
    });
    let (mut wins, mut left, mut other) = ([0, 0], 0, 0);
    for _ in 0..n {
        let s = unsafe { socket(1, 1, 0) };
        go[1].store(0, SeqCst);
        go[0].store(s, SeqCst);
        while go[0].load(SeqCst) == s { std::hint::spin_loop(); }
        let me = at(s, 0);
        let him = loop { let v = go[1].load(SeqCst); if v != 0 { break v; } std::hint::spin_loop(); };
        let won = match (me, him) { (Ok(_), 2) => 0, (Err(22), 1) => 1, _ => { other += 1; 2 } };
        if won < 2 { wins[won] += 1; }
        for i in 0..2 { if std::fs::remove_file(path(i)).is_ok() != (i == won) { left += 1; } }
        shut(s);
    }
    go[0].store(-2, SeqCst);
    let _ = h.join();
    o.say(left + other == 0, "two threads bind one socket to two paths",
          &format!("{n} rounds: won {} and {}, {left} files wrong, {other} other answers", wins[0], wins[1]));
}

// ── no memory ───────────────────────────────────────────────────────────────

const KNOB: &str = "/proc/sys/vm/kfail";

/// Queue copies of `fds` on socket `to`.
fn pass(to: i32, fds: &[i32]) {
    let mut c = vec![0u64; 2 + fds.len().div_ceil(2)];
    c[0] = 16 + 4 * fds.len() as u64;
    c[1] = 1 | 1 << 32; // SOL_SOCKET, SCM_RIGHTS
    unsafe { std::ptr::copy_nonoverlapping(fds.as_ptr() as *const u8, (c.as_mut_ptr() as *mut u8).add(16), 4 * fds.len()); }
    let mut b = *b"x";
    let mut iov = Iov { base: b.as_mut_ptr(), len: 1 };
    let m = Msg { name: std::ptr::null_mut(), namelen: 0, iov: &mut iov, iovlen: 1, ctl: c.as_mut_ptr() as *mut u8, ctllen: c[0] as usize, flags: 0 };
    let r = unsafe { sendmsg(to, &m, NOSIG | DONTWAIT) };
    assert!(r == 1, "sendmsg with {} descriptors: errno {}", fds.len(), errno());
}

/// Sockets a process has open when it closes them or ends: every one that can hold a descriptor holds `w`. Returns them.
fn build(shape: &str, w: i32) -> Vec<i32> {
    let mut v = Vec::new();
    match shape {
        "600 tcp sockets" => for _ in 0..600 { v.push(unsafe { socket(INET, STREAM, 0) }); },
        "300 connected tcp sockets" => for _ in 0..150 { v.extend(link(INET, STREAM)); },
        "300 epoll descriptors" => for _ in 0..300 { v.push(unsafe { epoll_create1(0) }); },
        "600 socket pairs" => for _ in 0..600 { v.extend(pair(STREAM)); },
        "3000 queued descriptors" => for _ in 0..3 { // LeandrOS queues at most 1024 on a socket
            let s = pair(STREAM);
            for _ in 0..4 { pass(s[0], &[w; 250]); }
            v.extend(s);
        },
        "sockets queued on themselves" => for _ in 0..100 { let s = pair(STREAM); pass(s[0], &[s[1], w]); v.extend(s); },
        "a ring of sockets" => {
            let s: Vec<_> = (0..100).map(|_| pair(STREAM)).collect();
            for i in 0..100 { pass(s[i][0], &[s[(i + 1) % 100][1], w]); }
            v.extend(s.iter().flatten());
        }
        "listeners queued on their backlog" => for _ in 0..40 {
            let (l, a) = sock(UNIX, STREAM);
            let c = conn(UNIX, STREAM, &a).unwrap_or_else(|e| panic!("connect: errno {e}"));
            pass(c, &[l, w]);
            v.extend([l, c]);
        },
        _ => for _ in 0..40 {
            let (d, a) = sock(UNIX, DGRAM);
            let c = conn(UNIX, DGRAM, &a).unwrap_or_else(|e| panic!("connect: errno {e}"));
            pass(c, &[d, w]);
            v.extend([d, c]);
        },
    }
    assert!(v.iter().all(|&f| f >= 0), "socket: errno {}", errno());
    v
}

fn nomem(o: &mut Out, inject: bool) {
    extern "C" { fn pipe(p: *mut i32) -> i32; }
    if inject && std::fs::metadata(KNOB).is_err() { return o.say(false, "nomem", &format!("{KNOB} missing (boot with kmem.failinj=1)")); }
    let mut lim = [4096u64, 4096];
    unsafe { if setrlimit(7, &lim) != 0 { lim[0] = 2048; setrlimit(7, &lim); } }
    for shape in ["600 tcp sockets", "600 socket pairs", "3000 queued descriptors", "sockets queued on themselves",
                  "a ring of sockets", "listeners queued on their backlog", "datagram sockets queued on themselves",
                  "300 connected tcp sockets", "300 epoll descriptors"] {
        for how in ["close", "exit"] {
            println!("sockrace: next {shape}, {how}"); // a panic names its case
            let mut p = [0i32; 2];
            assert!(unsafe { pipe(p.as_mut_ptr()) } == 0, "pipe: errno {}", errno());
            let kid = unsafe { fork() };
            if kid == 0 {
                let v = build(shape, p[1]);
                if inject && std::fs::write(KNOB, "size 1024\n").is_err() { unsafe { _exit(5) } }
                if how == "close" {
                    for f in &v { unsafe { close(*f); } } // v stays: a free() may munmap, which is not the subject here
                    unsafe { write(p[1], b"c".as_ptr(), 1); close(p[1]); }
                    ms(30_000);
                }
                unsafe { _exit(0) }
            }
            shut(p[1]);
            // The end of the pipe: no copy of its other end is left, open or queued.
            let r = std::sync::Arc::new(AtomicI32::new(-1));
            let (r2, fd) = (r.clone(), p[0]);
            let h = std::thread::spawn(move || { let mut b = [0u8; 8]; let mut got = 0; loop { let n = unsafe { read(fd, b.as_mut_ptr(), 8) }; if n <= 0 { break; } got += n as i32; } r2.store(got, SeqCst); });
            let t = Instant::now();
            while r.load(SeqCst) < 0 && t.elapsed() < Duration::from_secs(20) { ms(5); }
            let got = r.load(SeqCst);
            let mut st = 0;
            unsafe { if how == "close" { kill(kid, 9); } waitpid(kid, &mut st, 0); }
            if inject { let _ = std::fs::write(KNOB, "0\n"); }
            let want = if how == "close" { (1, 9) } else { (0, 0) };
            o.say((got, st) == want, &format!("no memory, {shape}, {how}"), &format!("{}, child status {st:#x}", if got < 0 { "a descriptor queued in them is still there after 20 s" } else { "all released" }));
            if got >= 0 { let _ = h.join(); shut(p[0]); }
        }
    }
}

// ── threads that never come back ────────────────────────────────────────────

/// execve while other threads run in and out of recv: they go in the middle of the call, some while they are on a CPU. The
/// new image closes the descriptor, and then the peer must see the end.
fn exec(o: &mut Out) {
    extern "C" { fn pipe(p: *mut i32) -> i32; }
    let me = std::ffi::CString::new(std::env::current_exe().unwrap().into_os_string().into_encoded_bytes()).unwrap();
    for (name, dom, ty) in [("unix stream", UNIX, STREAM), ("unix seqpacket", UNIX, SEQ), ("tcp", INET, STREAM)] {
        // A round has to end a thread on its way to sleep: without the group-settled hook one in 100 to 400 got stuck.
        const N: u32 = 1500;
        let (mut runs, mut stuck, mut odd) = (0, 0, 0);
        let start = Instant::now();
        while runs < N && stuck + odd < 5 && start.elapsed() < Duration::from_secs(25) {
            let s = link(dom, ty);
            let mut p = [0i32; 2];
            assert!(unsafe { pipe(p.as_mut_ptr()) } == 0, "pipe: errno {}", errno());
            let kid = unsafe { fork() };
            if kid == 0 {
                shut(s[1]);
                let fd = s[0];
                let n = Arc::new(AtomicU32::new(0));
                for _ in 0..3 {
                    let n = n.clone();
                    std::thread::spawn(move || { let mut b = [0u8; 8]; loop { unsafe { recv(fd, b.as_mut_ptr(), 1, 0) }; n.fetch_add(1, SeqCst); } });
                }
                while n.load(SeqCst) < 30 { std::hint::spin_loop(); }
                let t = Instant::now();
                while t.elapsed() < Duration::from_micros(runs as u64 % 50) { std::hint::spin_loop(); }
                let a = [me.to_bytes_with_nul(), b"-closed\0", format!("{fd}\0").as_bytes(), format!("{}\0", p[1]).as_bytes()].map(|x| x.to_vec());
                let v = [a[0].as_ptr(), a[1].as_ptr(), a[2].as_ptr(), a[3].as_ptr(), std::ptr::null()];
                unsafe { execv(v[0], v.as_ptr()); _exit(6) }
            }
            shut(s[0]);
            shut(p[1]);
            // One byte at a time, so that the threads keep going to sleep and waking up.
            unsafe { fcntl(p[0], 4, 0o4000); } // F_SETFL, O_NONBLOCK
            let (t, mut c, mut up) = (Instant::now(), 0u8, false);
            while !up && t.elapsed() < Duration::from_secs(20) {
                unsafe { send(s[1], b"x".as_ptr(), 1, NOSIG | DONTWAIT); }
                let w = Instant::now();
                while w.elapsed() < Duration::from_micros(4) { std::hint::spin_loop(); }
                up = unsafe { read(p[0], &mut c, 1) } == 1;
            }
            if !up { odd += 1; } else if !drain(s[1], 3000).1 { stuck += 1; }
            let mut st = 0;
            unsafe { kill(kid, 9); waitpid(kid, &mut st, 0); }
            shut(s[1]);
            shut(p[0]);
            runs += 1;
        }
        o.say(stuck + odd == 0, &format!("closed after an execve that ended threads in recv, {name}"),
              &format!("{runs} rounds, {stuck} times the peer never saw the end, {odd} times the new image did not come up"));
    }
}

// ── speed ───────────────────────────────────────────────────────────────────

/// ns per send and recv of 64 bytes, best of 15 rounds: `alone` in a process with one thread, `thr` with a second one that
/// sleeps, `pong` a 1-byte round trip between two threads that block in recv.
fn bench() {
    let mut line = String::from("BENCH");
    let mut round = |name: &str| for (what, dom, ty) in [("stream", UNIX, STREAM), ("seq", UNIX, SEQ), ("tcp", INET, STREAM), ("udp", INET, DGRAM)] {
        let s = link(dom, ty);
        let mut b = [7u8; 64];
        let mut best = f64::MAX;
        for _ in 0..15 {
            let t = Instant::now();
            for _ in 0..4000 {
                assert!(unsafe { send(s[0], b.as_ptr(), 64, 0) } == 64, "send: errno {}", errno());
                assert!(unsafe { recv(s[1], b.as_mut_ptr(), 64, 0) } == 64, "recv: errno {}", errno());
            }
            best = best.min(t.elapsed().as_nanos() as f64 / 4000.0);
        }
        line += &format!(" {name}_{what}={best:.1}");
        for fd in s { shut(fd); }
    };
    round("alone");
    let stop = Arc::new(std::sync::Barrier::new(2));
    let s2 = stop.clone();
    let t = std::thread::spawn(move || { s2.wait(); });
    round("thr");
    let s = pair(STREAM);
    let h = std::thread::spawn(move || { let mut b = [0u8; 1]; while unsafe { recv(s[1], b.as_mut_ptr(), 1, 0) } == 1 { unsafe { write(s[1], b.as_ptr(), 1); } } });
    let mut best = f64::MAX;
    for _ in 0..15 {
        let mut b = [0u8; 1];
        let t = Instant::now();
        for _ in 0..2000 { unsafe { write(s[0], b.as_ptr(), 1); recv(s[0], b.as_mut_ptr(), 1, 0); } }
        best = best.min(t.elapsed().as_nanos() as f64 / 2000.0);
    }
    line += &format!(" pong_stream={best:.1}");
    unsafe { shutdown(s[0], 2); }
    let _ = h.join();
    stop.wait();
    let _ = t.join();
    println!("{line}");
}

/// ns per close of a socket: best and middle of 15 rounds of 200 connected sockets, with `idle` other ones open; `exit`: those 200
/// by the end of a process, less that of one without them.
fn bench_close() {
    extern "C" { fn pipe(p: *mut i32) -> i32; }
    const N: usize = 100;
    let mut lim = [0u64; 2];
    unsafe { getrlimit(7, &mut lim); assert!(lim[1] >= 2500 && setrlimit(7, &[2500, lim[1]]) == 0, "needs 2500 descriptors, limit {lim:?}"); }
    let mut held = Vec::new();
    for idle in [0usize, 2000] {
        while held.len() < idle { held.extend(pair(STREAM)); }
        let mut line = format!("BENCH close idle={idle}");
        for (what, dom, ty) in [("stream", UNIX, STREAM), ("dgram", UNIX, DGRAM), ("tcp", INET, STREAM), ("udp", INET, DGRAM)] {
            let mut t: Vec<f64> = (0..15).map(|_| {
                let v: Vec<[i32; 2]> = (0..N).map(|_| link(dom, ty)).collect();
                let t = Instant::now();
                for s in &v { unsafe { close(s[0]); close(s[1]); } }
                t.elapsed().as_nanos() as f64 / (2 * N) as f64
            }).collect();
            t.sort_by(f64::total_cmp);
            line += &format!(" {what}={:.1}/{:.1}", t[0], t[7]);
        }
        let ends = |n: usize| {
            let mut t: Vec<f64> = (0..15).map(|_| {
                let (mut p, mut b) = ([0i32; 2], [0u8; 1]);
                assert!(unsafe { pipe(p.as_mut_ptr()) } == 0);
                let c = unsafe { fork() };
                if c == 0 {
                    for _ in 0..n { pair(STREAM); }
                    unsafe { write(p[1], b.as_ptr(), 1); _exit(0); }
                }
                unsafe { read(p[0], b.as_mut_ptr(), 1); }
                let t = Instant::now();
                unsafe { waitpid(c, std::ptr::null_mut(), 0); close(p[0]); close(p[1]); }
                t.elapsed().as_nanos() as f64
            }).collect();
            t.sort_by(f64::total_cmp);
            t[7]
        };
        line += &format!(" exit={:.1}", (ends(N) - ends(0)) / (2 * N) as f64);
        println!("{line}");
    }
    for fd in held { shut(fd); }
}

/// Connections over 127.0.0.1 that work at the same time, both ends of each in a process of its own: with one stack for all of
/// them they share its lock, with `net.loshard=K` TCP connections do not. All figures are time per work done by all
/// connections together, best of 8 windows of 150 ms: `tcp_pN` and `udp_pN` ns per KiB received (writes of 64 KiB, datagrams of
/// 1 KiB, of which lost ones do not count), `tcprr_pN` and `udprr_pN` ns per round trip of 64 bytes. `conn`: ns per
/// connect, accept and close of both ends, one after the other.
fn bench_lo() {
    #[repr(align(64))] struct Count(AtomicU64);
    const MAX: usize = 8;
    let done: &'static [Count; MAX] = shared();
    let sharded = || std::fs::read_to_string("/proc/net/loshard").map_or(0, |t| {
        t.lines().filter_map(|l| l.split(" tcp ").nth(1)?.split(' ').next()?.parse::<usize>().ok()).sum::<usize>()
    });
    let mut line = String::from("BENCH");
    let mut placed = Vec::new();
    for (name, ty, size, rr) in [("tcp", STREAM, 65536usize, false), ("udp", DGRAM, 1024, false), ("tcprr", STREAM, 64, true), ("udprr", DGRAM, 64, true)] {
        for n in [1usize, 4, MAX] {
            for c in done { c.0.store(0, SeqCst); }
            let before = sharded();
            let links: Vec<[i32; 2]> = (0..n).map(|_| link(INET, ty)).collect();
            if ty == STREAM { placed.push(format!("{name}_p{n} {} of {}", sharded().saturating_sub(before), 2 * n)); }
            let mut kids = Vec::new();
            for (i, l) in links.iter().enumerate() {
                for end in 0..2 {
                    let c = unsafe { fork() };
                    assert!(c >= 0, "fork: errno {}", errno());
                    if c > 0 { kids.push(c); continue; }
                    // Until the parent kills it; the alarm is for a parent that died.
                    unsafe { alarm(60); }
                    for (j, o) in links.iter().enumerate() { for e in 0..2 { if (j, e) != (i, end) { shut(o[e]); } } }
                    let (fd, mut b) = (l[end], vec![7u8; size]);
                    // All of a message; a stream may give it in parts.
                    let get = |b: &mut [u8]| { let mut at = 0; while at < size {
                        let k = unsafe { recv(fd, b[at..].as_mut_ptr(), size - at, 0) };
                        if k <= 0 { unsafe { _exit(1); } }
                        at += k as usize;
                        if !rr { break; }
                    } at };
                    loop {
                        if end == 0 {
                            if unsafe { send(fd, b.as_ptr(), size, NOSIG) } <= 0 { unsafe { _exit(1); } }
                            if rr { get(&mut b); done[i].0.fetch_add(1, SeqCst); }
                        } else {
                            let k = get(&mut b);
                            if rr { if unsafe { send(fd, b.as_ptr(), size, NOSIG) } != size as isize { unsafe { _exit(1); } } }
                            else { done[i].0.fetch_add(k as u64, SeqCst); }
                        }
                    }
                }
            }
            for l in links { for fd in l { shut(fd); } }
            let all = || done.iter().map(|c| c.0.load(SeqCst)).sum::<u64>();
            let (mut best, t0) = (f64::MAX, Instant::now());
            while done[..n].iter().any(|c| c.0.load(SeqCst) == 0) {
                assert!(t0.elapsed() < Duration::from_secs(20), "{name}: a connection of {n} moves nothing");
                ms(1);
            }
            for _ in 0..8 {
                let (t, a) = (Instant::now(), all());
                ms(150);
                let (d, ns) = (all() - a, t.elapsed().as_nanos() as f64);
                if d > 0 { best = best.min(ns / if rr { d as f64 } else { d as f64 / 1024.0 }); }
            }
            // All of them are looked at first: one that is killed ends its peer.
            let early = kids.iter().filter(|&&c| unsafe { waitpid(c, std::ptr::null_mut(), 1) } != 0).count();
            if early == 0 { for &c in &kids { unsafe { kill(c, 9); } } for &c in &kids { unsafe { waitpid(c, std::ptr::null_mut(), 0); } } }
            assert!(early == 0, "{name}: {early} of {} processes ended by themselves", kids.len());
            line += &format!(" {name}_p{n}={best:.1}");
        }
    }
    let (l, a) = sock(INET, STREAM);
    let mut best = f64::MAX;
    for _ in 0..10 {
        let t = Instant::now();
        for _ in 0..200 {
            let c = conn(INET, STREAM, &a).unwrap_or_else(|e| panic!("connect: errno {e}"));
            let s = unsafe { accept(l, std::ptr::null_mut(), std::ptr::null_mut()) };
            assert!(s >= 0, "accept: errno {}", errno());
            shut(c);
            shut(s);
        }
        best = best.min(t.elapsed().as_nanos() as f64 / 200.0);
    }
    // Not timed: where those connections go.
    let mut on = 0;
    for _ in 0..200 {
        let before = sharded();
        let c = conn(INET, STREAM, &a).unwrap_or_else(|e| panic!("connect: errno {e}"));
        let s = unsafe { accept(l, std::ptr::null_mut(), std::ptr::null_mut()) };
        assert!(s >= 0, "accept: errno {}", errno());
        on += sharded().saturating_sub(before).min(2);
        shut(c);
        shut(s);
    }
    placed.push(format!("conn {on} of 400"));
    shut(l);
    println!("lo: loshard {}, TCP ends on a shard: {}", std::fs::read_to_string("/proc/sys/net/core/loshard").unwrap_or("-".into()).trim(), placed.join(", "));
    println!("{line} conn={best:.1}");
}

fn main() {
    let a: Vec<String> = std::env::args().skip(1).collect();
    unsafe { alarm(300); }
    let only = match a.first().map(|s| s.as_str()) {
        Some("-b") if a.get(1).is_some_and(|s| s == "close") => return bench_close(),
        Some("-b") if a.get(1).is_some_and(|s| s == "lo") => return bench_lo(),
        Some("-b") => return bench(),
        // The new image of `exec`.
        Some("-closed") if a.len() == 3 => { let f = |i: usize| a[i].parse().unwrap(); shut(f(1)); unsafe { write(f(2), b"c".as_ptr(), 1); } ms(60_000); return; }
        // The new image of `accept_number`: the lowest free number.
        Some("-free") => std::process::exit(unsafe { dup(0) }),
        Some("-sleep") => { ms(20_000); return; }
        Some("-c") if a.len() >= 2 => a[1].as_str(),
        None => "",
        _ => { eprintln!("usage: sockrace [-c foreign|fresh|redirect|accept|send|stop|exec|ends|twice|number|names|nomem [secs] | -b [close|lo]]"); std::process::exit(2); }
    };
    let secs = a.get(2).and_then(|s| s.parse().ok()).unwrap_or(4);
    let mut o = Out { bad: 0 };
    let on = |c: &str| only.is_empty() || only == c;
    if on("foreign") { for op in ["send", "send seqpacket", "sendmsg", "sendmsg seqpacket", "recv", "recv seqpacket", "recvmsg"] { foreign(&mut o, op, secs); } }
    if on("fresh") { fresh(&mut o, if only.is_empty() { 15 } else { secs.max(15) }); }
    if on("redirect") { redirect(&mut o); }
    if on("accept") { redirect_accept(&mut o); accept_number(&mut o); }
    if on("send") { redirect_send(&mut o); }
    if on("stop") { stop(&mut o); }
    if on("exec") { exec(&mut o); }
    if on("ends") { ends(&mut o); }
    if on("twice") { twice(&mut o); }
    if on("number") { number(&mut o); }
    if on("names") { twonames(&mut o); }
    if only == "nomem" { nomem(&mut o, a.get(2).map_or(true, |s| s != "off")); }
    println!("sockrace: {}", if o.bad == 0 { "all PASS".to_string() } else { format!("{} FAILED", o.bad) });
    std::process::exit((o.bad != 0) as i32);
}
