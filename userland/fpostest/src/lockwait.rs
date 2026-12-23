//! Waiting for a file lock: what a signal, the end of the process and a close of the descriptor do to the wait.
use super::*;
use std::sync::atomic::AtomicI32;
use std::time::{Duration, Instant};

#[repr(C)]
struct Flock { ty: i16, whence: i16, start: i64, len: i64, pid: i32 }
/// musl's.
#[repr(C)]
struct Sigaction { handler: usize, mask: [u64; 16], flags: i32, restorer: usize }
extern "C" {
    fn flock(fd: i32, op: i32) -> i32;
    fn sigaction(sig: i32, act: *const Sigaction, old: *mut Sigaction) -> i32;
    fn pthread_self() -> usize;
    fn pthread_kill(t: usize, sig: i32) -> i32;
}
const EINTR: i32 = 4;
const EBADF: i32 = 9;
const SIGUSR1: i32 = 10;
const SA_RESTART: i32 = 0x1000_0000;
/// fcntl's process locks, locks of an open file description, flock.
const KINDS: [&str; 3] = ["posix", "ofd", "flock"];

static SIGNALS: AtomicI32 = AtomicI32::new(0);
extern "C" fn on_usr1(_: i32) { SIGNALS.fetch_add(1, SeqCst); }

/// Take the write lock on the whole file: 0 or the errno.
fn lock(kind: &str, fd: i32, wait: bool) -> i32 {
    let l = Flock { ty: 1, whence: 0, start: 0, len: 0, pid: 0 };
    let r = unsafe {
        match kind {
            "posix" => fcntl(fd, if wait { 7 } else { 6 }, &l as *const Flock),
            "ofd" => fcntl(fd, if wait { 38 } else { 37 }, &l as *const Flock),
            _ => flock(fd, if wait { 2 } else { 2 | 4 }),
        }
    };
    if r == 0 { 0 } else { errno() }
}
/// Can another process lock the file now?
fn is_free(kind: &str, path: &str) -> bool {
    let p = unsafe { fork() };
    if p == 0 { let fd = opn(path, O_RDWR); unsafe { _exit(if lock(kind, fd, false) == 0 { 0 } else { 1 }) } }
    let mut st = -1;
    unsafe { waitpid(p, &mut st, 0) == p && st == 0 }
}
/// Another process that has the lock from `new` to `release`.
struct Holder { pid: i32, go: i32 }
impl Holder {
    fn new(kind: &str, path: &str) -> Holder {
        let (mut up, mut down) = ([0i32; 2], [0i32; 2]);
        unsafe { assert!(pipe(up.as_mut_ptr()) == 0 && pipe(down.as_mut_ptr()) == 0, "pipe: errno {}", errno()); }
        let pid = unsafe { fork() };
        let mut b = [0u8];
        if pid == 0 {
            unsafe {
                close(down[1]);
                let fd = opn(path, O_RDWR);
                b[0] = lock(kind, fd, false) as u8;
                write(up[1], b.as_ptr(), 1);
                read(down[0], b.as_mut_ptr(), 1); // until `release`, or the end of the test
                _exit(0);
            }
        }
        unsafe {
            assert!(read(up[0], b.as_mut_ptr(), 1) == 1 && b[0] == 0, "the holder has no {kind} lock: errno {}", b[0]);
            close(up[0]); close(up[1]); close(down[0]);
        }
        Holder { pid, go: down[1] }
    }
    fn release(self) { unsafe { close(self.go); let mut st = 0; waitpid(self.pid, &mut st, 0); } }
}
fn nap(ms: u64) { std::thread::sleep(Duration::from_millis(ms)); }

/// The descriptor is closed while a thread waits for the lock, and its number goes to another file. The wait goes on for the
/// old file. A process lock is not left behind (EBADF); the others belong to the description, which ends with the call.
fn closed(o: &mut Out, dir: &str, kind: &str) {
    let (a, b) = (format!("{dir}/lock-a"), format!("{dir}/lock-b"));
    let fd = opn(&a, O_RDWR | O_CREAT);
    let other = opn(&b, O_RDWR | O_CREAT);
    let h = Holder::new(kind, &a);
    let k = kind.to_string();
    let t = std::thread::spawn(move || lock(&k, fd, true));
    nap(200);
    let waited = !t.is_finished();
    unsafe { dup2(other, fd); }
    nap(50);
    h.release();
    let r = t.join().unwrap();
    let want = if kind == "posix" { EBADF } else { 0 };
    let (fa, fb) = (is_free(kind, &a), is_free(kind, &b));
    o.say(waited && r == want && fa && fb, &format!("{dir} lockclosed"), kind,
          format!("waited {waited}, errno {r} (expected {want}), old file free {fa}, new file free {fb}"));
    unsafe { close(fd); close(other); }
    let _ = std::fs::remove_file(&a);
    let _ = std::fs::remove_file(&b);
}

/// A signal ends the wait with EINTR; with SA_RESTART it goes on and gets the lock.
fn signalled(o: &mut Out, dir: &str, kind: &str, restart: bool) {
    let a = format!("{dir}/lock-a");
    let fd = opn(&a, O_RDWR | O_CREAT);
    let sa = Sigaction { handler: on_usr1 as *const () as usize, mask: [0; 16], flags: if restart { SA_RESTART } else { 0 }, restorer: 0 };
    unsafe { sigaction(SIGUSR1, &sa, std::ptr::null_mut()); }
    SIGNALS.store(0, SeqCst);
    let h = Holder::new(kind, &a);
    let k = kind.to_string();
    let (tx, rx) = std::sync::mpsc::channel();
    let t = std::thread::spawn(move || { tx.send(unsafe { pthread_self() }).unwrap(); let r = lock(&k, fd, true); (r, Instant::now()) });
    let id = rx.recv().unwrap();
    nap(200);
    let at = Instant::now();
    unsafe { pthread_kill(id, SIGUSR1); }
    nap(300);
    let early = t.is_finished();
    h.release();
    let (r, end) = t.join().unwrap();
    let want = if restart { 0 } else { EINTR };
    let (n, ms) = (SIGNALS.load(SeqCst), end.saturating_duration_since(at).as_millis());
    o.say(r == want && early != restart && n == 1, &format!("{dir} locksignal"), &format!("{kind}{}", if restart { " restart" } else { "" }),
          format!("errno {r} (expected {want}) after {ms} ms, handler ran {n} times"));
    unsafe { close(fd); }
    let _ = std::fs::remove_file(&a);
}

/// SIGKILL ends a process with threads, one of which waits for the lock.
fn killed(o: &mut Out, dir: &str, kind: &str) {
    let a = format!("{dir}/lock-a");
    unsafe { close(opn(&a, O_RDWR | O_CREAT)); }
    let h = Holder::new(kind, &a);
    let p = unsafe { fork() };
    if p == 0 {
        let fd = opn(&a, O_RDWR);
        let k = kind.to_string();
        let _t = std::thread::spawn(move || lock(&k, fd, true));
        loop { nap(1000); }
    }
    nap(300);
    let at = Instant::now();
    let mut st = 0;
    unsafe { kill(p, 9); waitpid(p, &mut st, 0); }
    let ms = at.elapsed().as_millis();
    h.release();
    let free = is_free(kind, &a);
    o.say(st & 0x7f == 9 && ms < 3000 && free, &format!("{dir} lockkilled"), kind, format!("ended after {ms} ms, status {st:#x}, file free {free}"));
    let _ = std::fs::remove_file(&a);
}

pub fn waits(o: &mut Out, dir: &str) {
    for k in KINDS {
        closed(o, dir, k);
        for restart in [false, true] { signalled(o, dir, k, restart); }
        killed(o, dir, k);
    }
}
