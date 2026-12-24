//! sendfile(2) to a descriptor that takes only so much at a time: a terminal, a pipe, a stream socket. Without O_NONBLOCK the
//! call waits, with it the answer is a short count, or EAGAIN when nothing was moved; a signal or the end of the process
//! ends the wait; and the position of the source always says how much went.
use super::*;
use super::lock::{sigaction, SigAct};
use std::sync::atomic::AtomicI32;
use std::time::{Duration, Instant};

#[allow(clashing_extern_declarations)] // seal.rs has a `signal` for functions only; here SIG_DFL and SIG_IGN too
extern "C" {
    fn tcgetattr(fd: i32, t: *mut Termios) -> i32;
    fn tcsetattr(fd: i32, how: i32, t: *const Termios) -> i32;
    fn cfmakeraw(t: *mut Termios);
    fn signal(sig: i32, handler: usize) -> usize;
    fn mkfifo(path: *const std::ffi::c_char, mode: u32) -> i32;
}
/// Larger than any libc's.
#[repr(C, align(8))]
struct Termios([u8; 128]);
const O_WRONLY: i32 = 1;
const O_NOCTTY: i32 = 0o400;
const O_NONBLOCK: i32 = 0o4000;
const F_SETFL: i32 = 4;
const EINTR: isize = -4;
const EBADF: isize = -9;
const EAGAIN: isize = -11;
const EINVAL: isize = -22;
const EPIPE: isize = -32;
const SIGPIPE: i32 = 13;
const SIGALRM: i32 = 14;
const LEN: usize = 1_000_000;

static SIGNALS: AtomicI32 = AtomicI32::new(0);
extern "C" fn count(_: i32) { SIGNALS.fetch_add(1, SeqCst); }
/// `sig` is counted, and does not restart calls.
fn catch(sig: i32) {
    let sa = SigAct { handler: count, mask: [0; 16], flags: 0, restorer: 0 };
    assert!(unsafe { sigaction(sig, &sa, std::ptr::null_mut()) } == 0, "sigaction: errno {}", errno());
    SIGNALS.store(0, SeqCst);
}
fn nap(ms: u64) { std::thread::sleep(Duration::from_millis(ms)); }
fn send(out: i32, src: i32, n: usize) -> isize {
    let r = unsafe { sendfile(out, src, std::ptr::null_mut(), n) };
    if r < 0 { -errno() as isize } else { r }
}
fn at(fd: i32) -> i64 { unsafe { lseek(fd, 0, 1) } }

/// Two connected ends: what is written to the first can be read from the second.
fn ends(kind: &str) -> (i32, i32) {
    let mut p = [0i32; 2];
    unsafe {
        match kind {
            "pipe" => { assert!(pipe(p.as_mut_ptr()) == 0, "pipe: errno {}", errno()); (p[1], p[0]) }
            "socket" => { assert!(socketpair(1, 1, 0, p.as_mut_ptr()) == 0, "socketpair: errno {}", errno()); (p[0], p[1]) }
            _ => {
                let m = opn("/dev/ptmx", O_RDWR | O_NOCTTY);
                let (mut n, unlock) = (0i32, 0i32);
                assert!(ioctl(m, 0x4004_5431, &unlock as *const i32) == 0 && ioctl(m, 0x8004_5430, &mut n as *mut i32) == 0, "pty: errno {}", errno());
                let s = opn(&format!("/dev/pts/{n}"), O_RDWR | O_NOCTTY);
                let mut t = Termios([0; 128]);
                assert!(tcgetattr(s, &mut t) == 0, "tcgetattr: errno {}", errno());
                cfmakeraw(&mut t);
                assert!(tcsetattr(s, 0, &t) == 0, "tcsetattr: errno {}", errno());
                (s, m)
            }
        }
    }
}
/// Read `n` bytes, or up to the end.
fn take(fd: i32, n: usize) -> Vec<u8> {
    let (mut v, mut b) = (Vec::new(), vec![0u8; 65536]);
    while v.len() < n {
        let r = unsafe { read(fd, b.as_mut_ptr(), b.len().min(n - v.len())) };
        if r <= 0 { break; }
        v.extend_from_slice(&b[..r as usize]);
    }
    v
}
/// Send until nothing more fits; how much went, and what the last call said. The descriptor is O_NONBLOCK afterwards.
fn fill(out: i32, src: i32) -> (i64, isize) {
    unsafe { fcntl(out, F_SETFL, O_NONBLOCK); }
    let from = at(src);
    loop {
        let r = send(out, src, LEN);
        if r <= 0 { return (at(src) - from, r); }
    }
}

pub fn run(o: &mut Out, dir: &str) {
    let p = format!("{dir}/fpos-send");
    let data: Vec<u8> = (0..LEN as u64 / 8 + 1).flat_map(|i| (i * 0x9E37_79B9).to_le_bytes()).take(LEN).collect();
    std::fs::write(&p, &data).unwrap();
    for kind in ["tty", "pipe", "socket"] {
        let what = format!("{dir} sendwait {kind}");
        let src = opn(&p, O_RDONLY);
        // Nobody reads: short counts, then EAGAIN, and the position is right behind what went.
        let (w, r) = ends(kind);
        let (n, last) = fill(w, src);
        let got = take(r, n as usize);
        o.say(last == EAGAIN && n > 0 && (n as usize) < LEN && got[..] == data[..n as usize], &what, "nonblock",
              format!("{n} bytes went, then {last}"));
        // Waits for a slow reader. A pipe gets one fill for each call, the others all of it.
        unsafe { fcntl(w, F_SETFL, 0); lseek(src, 0, 0); }
        let t = std::thread::spawn(move || { nap(200); take(r, LEN) });
        let (mut sum, mut calls, mut bad) = (0, 0, 0);
        while sum < LEN {
            let n = send(w, src, LEN - sum);
            calls += 1;
            if n <= 0 { bad = n; break; }
            sum += n as usize;
        }
        let whole = sum == LEN && at(src) == LEN as i64 && (kind == "pipe" || calls == 1);
        if sum < LEN { unsafe { close(w); } } // ends the reader
        let same = t.join().unwrap() == data;
        o.say(whole && same, &what, "block", format!("{sum} bytes in {calls} calls, last error {bad}, data right: {same}"));
        // Full: a signal ends the wait, and nothing moved.
        if sum == LEN {
            unsafe { lseek(src, 0, 0); }
            fill(w, src);
            unsafe { fcntl(w, F_SETFL, 0); lseek(src, 100, 0); }
            catch(SIGALRM);
            unsafe { alarm(1); }
            let t = Instant::now();
            let n = send(w, src, 1000);
            let ms = t.elapsed().as_millis();
            unsafe { signal(SIGALRM, 0); alarm(600); } // the watchdog again
            o.say(n == EINTR && at(src) == 100 && ms >= 500, &what, "signal", format!("{n} after {ms} ms, position {}", at(src)));
        }
        unsafe { close(w); close(r); close(src); }
        for how in ["kill", "exit"] { ended(o, &what, kind, &p, how); }
        stopped(o, &what, kind, &p, &data);
    }
    pipes(o, dir, &p, &data);
    refused(o, dir, &p);
    let _ = std::fs::remove_file(&p);
}

/// A process of several threads ends while one of them waits in sendfile.
fn ended(o: &mut Out, what: &str, kind: &str, p: &str, how: &str) {
    let pid = unsafe { fork() };
    if pid == 0 {
        let (w, _r) = ends(kind);
        let src = opn(p, O_RDONLY);
        fill(w, src);
        unsafe { fcntl(w, F_SETFL, 0); lseek(src, 0, 0); }
        std::thread::spawn(move || { send(w, src, 100_000); unsafe { _exit(3); } });
        nap(300);
        if how == "exit" { unsafe { _exit(7); } }
        loop { nap(1000); }
    }
    nap(600);
    if how == "kill" { unsafe { kill(pid, 9); } }
    let (t, mut st, mut gone) = (Instant::now(), 0, false);
    while !gone && t.elapsed().as_millis() < 5000 { gone = unsafe { waitpid(pid, &mut st, 1) } == pid; nap(5); }
    let want = if how == "kill" { 9 } else { 7 << 8 };
    o.say(gone && st == want, what, how, format!("ended: {gone}, status {st:#x}, {} ms", t.elapsed().as_millis()));
    if !gone { unsafe { kill(pid, 9); waitpid(pid, &mut st, 0); } }
}

/// A process of two threads is stopped while one of them waits in sendfile: it stops, sends nothing while somebody reads, and
/// goes on where it was.
fn stopped(o: &mut Out, what: &str, kind: &str, p: &str, data: &[u8]) {
    let (w, r) = ends(kind);
    let pid = unsafe { fork() };
    if pid == 0 {
        unsafe { close(r); }
        let src = opn(p, O_RDONLY);
        std::thread::spawn(move || {
            let mut sum = 0;
            while sum < LEN {
                let n = send(w, src, LEN - sum);
                if n <= 0 && n != EINTR { unsafe { _exit(3); } }
                sum += n.max(0) as usize;
            }
            unsafe { _exit(if at(src) == LEN as i64 { 0 } else { 4 }); }
        });
        loop { nap(1000); }
    }
    unsafe { if kind != "tty" { close(w); } } // the master end reads EIO while nobody has the other one
    nap(300);
    unsafe { kill(pid, 19); }
    let state = |flags: i32| {
        let (t, mut st) = (Instant::now(), 0);
        while t.elapsed().as_millis() < 5000 { if unsafe { waitpid(pid, &mut st, flags | 1) } == pid { return st; } nap(5); }
        -1
    };
    let st = state(2); // WUNTRACED
    // What was sent before can be read, and then nothing comes.
    unsafe { fcntl(r, F_SETFL, O_NONBLOCK); }
    // (The reader does not sleep: a sender that only looks for the stop when it finds no room would never look.)
    let (mut got, mut quiet) = (Vec::new(), Instant::now());
    while quiet.elapsed().as_millis() < 300 && got.len() < LEN {
        let v = take(r, LEN - got.len());
        if v.is_empty() { std::thread::yield_now(); } else { quiet = Instant::now(); }
        got.extend(v);
    }
    let before = got.len();
    unsafe { kill(pid, 18); fcntl(r, F_SETFL, 0); alarm(20); }
    got.extend(take(r, LEN - before));
    unsafe { alarm(600); }
    let end = state(0);
    o.say(st == 0x137f && before > 0 && before < LEN && got == data && end == 0, what, "stop",
          format!("status {st:#x}, {before} bytes came while stopped, {} in all, data right: {}, then status {end:#x}", got.len(), got == data));
    unsafe {
        if end == -1 { kill(pid, 9); waitpid(pid, std::ptr::null_mut(), 0); }
        close(r);
        if kind == "tty" { close(w); }
    }
}

/// What only a pipe has: one fill for each call, offsets, O_APPEND, no reader.
fn pipes(o: &mut Out, dir: &str, p: &str, data: &[u8]) {
    let what = format!("{dir} sendpipe");
    let src = opn(p, O_RDONLY);
    let (w, r) = ends("pipe");
    let n = send(w, src, 10);
    o.say(n == 10 && take(r, 10) == data[..10] && at(src) == 10, &what, "small", format!("{n}"));
    let mut off = 1000i64;
    let n = unsafe { sendfile(w, src, &mut off, 5000) };
    o.say(n == 5000 && off == 6000 && at(src) == 10 && take(r, 5000) == data[1000..6000], &what, "offset", format!("{n}, offset {off}, position {}", at(src)));
    let mut off = LEN as i64;
    let n = unsafe { sendfile(w, src, &mut off, 5000) };
    o.say(n == 0 && off == LEN as i64, &what, "end of file", format!("{n}"));
    // An empty pipe with nobody at it: the call does not wait for a reader to make more room.
    let n = send(w, src, LEN - 10);
    o.say(n > 0 && n < LEN as isize - 10 && take(r, n as usize) == data[10..10 + n as usize], &what, "one fill", format!("{n}"));
    catch(SIGPIPE);
    let from = at(src);
    unsafe { close(r); }
    let n = send(w, src, 10);
    o.say(n == EPIPE && SIGNALS.load(SeqCst) == 1 && at(src) == from, &what, "no reader", format!("{n}, {} signals", SIGNALS.load(SeqCst)));
    unsafe { close(w); }
    let f = format!("{dir}/fpos-fifo");
    let _ = std::fs::remove_file(&f);
    let c = CString::new(f.as_str()).unwrap();
    if unsafe { mkfifo(c.as_ptr(), 0o600) } != 0 { o.say(true, &what, "O_APPEND", format!("no FIFO here: errno {}", errno())); }
    else {
        let r = opn(&f, O_RDONLY | O_NONBLOCK);
        let w = opn(&f, O_WRONLY | O_APPEND);
        unsafe { lseek(src, 0, 0); }
        let n = send(w, src, 10);
        o.say(n == 10 && take(r, 10) == data[..10], &what, "O_APPEND", format!("{n}"));
        unsafe { close(r); close(w); }
        let _ = std::fs::remove_file(&f);
    }
    // The other end of a socket is gone.
    let (w, r) = ends("socket");
    unsafe { close(r); }
    SIGNALS.store(0, SeqCst);
    let n = send(w, src, 10);
    o.say(n == EPIPE && SIGNALS.load(SeqCst) == 1, &format!("{dir} sendsock"), "no reader", format!("{n}, {} signals", SIGNALS.load(SeqCst)));
    unsafe { signal(SIGPIPE, 1); close(w); close(src); } // ignored, as Rust programs begin
}

/// Refused at once, and nothing moves.
fn refused(o: &mut Out, dir: &str, p: &str) {
    let src = opn(p, O_RDWR);
    let (w, r) = ends("pipe");
    let (s, m) = ends("tty");
    write_all(w, b"in the pipe");
    unsafe { alarm(20); }
    for (how, out, inp, want) in [("from a pipe", src, r, EINVAL), ("from a terminal", src, s, EINVAL), ("to the read end", r, src, EBADF),
        ("from the write end", src, w, EBADF), ("to nothing", 9999, src, EBADF), ("from nothing", w, 9999, EBADF)] {
        let n = send(out, inp, 5);
        o.say(n == want && at(src) == 0, &format!("{dir} sendrefused"), how, format!("{n} (expected {want})"));
    }
    unsafe { alarm(600); }
    o.say(take(r, 11) == b"in the pipe", &format!("{dir} sendrefused"), "pipe", "keeps what it had".into());
    for fd in [src, w, r, s, m] { unsafe { close(fd); } }
}
