//! File locks: who owns them, what a signal does to a wait, and a close of the descriptor in another thread. Also the calls
//! that only ask something about a descriptor while it is closed.
use super::*;

extern "C" {
    fn flock(fd: i32, op: i32) -> i32;
    fn fgetxattr(fd: i32, name: *const std::ffi::c_char, v: *mut u8, n: usize) -> isize;
    fn flistxattr(fd: i32, v: *mut u8, n: usize) -> isize;
    fn fsetxattr(fd: i32, name: *const std::ffi::c_char, v: *const u8, n: usize, flags: i32) -> i32;
    fn sigaction(sig: i32, new: *const SigAct, old: *mut SigAct) -> i32;
}
/// musl's layout, the same on both architectures.
#[repr(C)]
struct SigAct { handler: extern "C" fn(i32), mask: [u64; 16], flags: i32, restorer: usize }
extern "C" fn on_sig(_: i32) {}

/// `struct flock` of the 64-bit architectures.
#[repr(C)]
struct Flk { ty: i16, whence: i16, start: i64, len: i64, pid: i32 }
const F_WRLCK: i16 = 1;
const F_UNLCK: i16 = 2;
const EAGAIN: i32 = 11;

/// Lock (`wait`: until it is free) or unlock the whole file: `flock`, `posix` (F_SETLK) or `ofd` (F_OFD_SETLK). 0 or -errno.
fn lk(fd: i32, how: &str, on: bool, wait: bool) -> i32 {
    let r = unsafe {
        if how == "flock" { flock(fd, if !on { 8 } else if wait { 2 } else { 2 | 4 }) }
        else {
            let l = Flk { ty: if on { F_WRLCK } else { F_UNLCK }, whence: 0, start: 0, len: 0, pid: 0 };
            fcntl(fd, if how == "ofd" { 37 } else { 6 } + wait as i32, &l as *const Flk)
        }
    };
    if r < 0 { -errno() } else { 0 }
}
/// Is there a `how` lock on the file that another open of it meets? `probe` is that open.
fn locked(probe: i32, how: &str) -> bool {
    let how = if how == "posix" { "ofd" } else { how }; // meets this process's own ones too
    let r = lk(probe, how, true, false);
    if r == 0 { lk(probe, how, false, false); }
    r == -EAGAIN
}
/// `f` in a child: its result, 0..255.
fn child(f: impl FnOnce() -> i32) -> i32 {
    let p = unsafe { fork() };
    if p == 0 { unsafe { alarm(60); _exit(f()) } }
    let mut st = 0;
    unsafe { waitpid(p, &mut st, 0); }
    if st & 0x7f == 0 { st >> 8 & 0xff } else { 1000 + st }
}

/// Whose a lock is: flock and OFD locks belong to the open file description, POSIX locks to the process.
pub fn owner(o: &mut Out, dir: &str) {
    let p = format!("{dir}/fpos-lock");
    let (a, b) = (opn(&p, O_RDWR | O_CREAT), opn(&p, O_RDWR));
    let mut say = |ok: bool, m: &str| o.say(ok, &format!("{dir} lockowner"), "", m.to_string());
    for how in ["flock", "ofd"] {
        say(lk(a, how, true, false) == 0 && lk(b, how, true, false) == -EAGAIN, &format!("{how}: two opens in one process conflict"));
        say(lk(unsafe { dup(a) }, how, true, false) == 0, &format!("{how}: a dup has the same lock"));
        say(child(|| -lk(a, how, true, false)) == 0 && locked(b, how), &format!("{how}: a child shares it, and its exit does not release it"));
        say(child(|| -lk(a, how, false, false)) == 0 && !locked(b, how), &format!("{how}: a child releases it with the descriptor it inherited"));
        // `flock 9` in a shell script: a child takes the lock for the descriptor of its parent
        say(child(|| -lk(a, how, true, false)) == 0 && locked(b, how), &format!("{how}: a lock a child took stays after its exit"));
        lk(a, how, false, false);
        let c = opn(&p, O_RDWR);
        let d = unsafe { dup(c) };
        lk(c, how, true, false);
        unsafe { close(c); }
        let kept = locked(b, how);
        unsafe { close(d); }
        say(kept && !locked(b, how), &format!("{how}: released by the last close, not the first"));
    }
    say(lk(a, "flock", true, false) == 0 && lk(b, "ofd", true, false) == 0 && child(|| -lk(a, "posix", true, false)) == EAGAIN, "flock and fcntl locks do not see each other");
    lk(a, "flock", false, false);
    lk(b, "ofd", false, false);
    unsafe { close(a); close(b); }
    let _ = std::fs::remove_file(&p);
}

/// A signal with a handler ends the wait for a lock, and a kill does.
pub fn signal(o: &mut Out, dir: &str) {
    let p = format!("{dir}/fpos-lock");
    let a = opn(&p, O_RDWR | O_CREAT);
    for how in ["flock", "ofd", "posix"] {
        // the holder is this process, the waiter a child with an open of its own
        lk(a, how, true, false);
        let t = std::time::Instant::now();
        let r = child(|| {
            let sa = SigAct { handler: on_sig, mask: [0; 16], flags: 0, restorer: 0 };
            unsafe { sigaction(14, &sa, std::ptr::null_mut()); alarm(1); }
            -lk(opn(&p, O_RDWR), how, true, true)
        });
        o.say(r == 4 && t.elapsed().as_secs() < 20, &format!("{dir} locksignal {how}"), "", format!("errno {r} after {} ms", t.elapsed().as_millis()));
        let kid = unsafe { fork() };
        if kid == 0 {
            let f = opn(&p, O_RDWR);
            std::thread::spawn(|| loop { std::thread::sleep(std::time::Duration::from_secs(1)); });
            lk(f, how, true, true);
            unsafe { _exit(1) }
        }
        std::thread::sleep(std::time::Duration::from_millis(200));
        let t = std::time::Instant::now();
        let mut st = 0;
        unsafe { kill(kid, 9); waitpid(kid, &mut st, 0); }
        o.say(st == 9 && t.elapsed().as_millis() < 5000, &format!("{dir} locksignal {how}"), "", format!("SIGKILL: status {st:#x} after {} ms", t.elapsed().as_millis()));
        lk(a, how, false, false);
        o.say(!locked(a, how), &format!("{dir} locksignal {how}"), "", "nothing left of the killed one".into());
    }
    unsafe { close(a); }
    let _ = std::fs::remove_file(&p);
}

/// A thread waits for a lock, another one closes the descriptor and opens a second file with its number. Then the lock gets
/// free. Neither file is locked afterwards; the POSIX call says EBADF, the others, whose lock went with the file, succeed.
pub fn close_wait(o: &mut Out, dir: &str) {
    let (pa, pb) = (format!("{dir}/fpos-a"), format!("{dir}/fpos-b"));
    let (ka, kb, hold) = (opn(&pa, O_RDWR | O_CREAT), opn(&pb, O_RDWR | O_CREAT), opn(&pa, O_RDWR));
    for how in ["flock", "ofd", "posix"] {
        let by = if how == "posix" { "ofd" } else { how };
        let (mut early, mut wrong, mut old, mut new) = (0, 0, 0, 0);
        const N: u64 = 30;
        for _ in 0..N {
            lk(hold, by, true, false);
            let fd = opn(&pa, O_RDWR);
            let (t, ret) = (Turn::new(), AtomicU64::new(0));
            std::thread::scope(|s| {
                s.spawn(|| t.serve(1, || ret.store(lk(fd, how, true, true) as i64 as u64, SeqCst)));
                t.start(1);
                for _ in 0..200 { if t.asleep() { break; } std::thread::sleep(std::time::Duration::from_millis(1)); }
                std::thread::sleep(std::time::Duration::from_millis(5));
                if !t.running(1) { early += 1; }
                unsafe { close(fd); }
                let f = opn(&pb, O_RDWR);
                lk(hold, by, false, false);
                t.wait(1);
                if ret.load(SeqCst) as i64 != if how == "posix" { -9 } else { 0 } { wrong += 1; }
                if locked(ka, how) { old += 1; lk(f, how, false, false); }
                if locked(kb, how) { new += 1; }
                unsafe { close(f); }
            });
        }
        o.say(early + wrong + old + new == 0, &format!("{dir} lockwait {how}"), "",
              format!("{N} rounds: {early} did not wait, {wrong} wrong results, {old} locks left on the old file, {new} on the new one"));
    }
    unsafe { close(ka); close(kb); close(hold); }
    let _ = (std::fs::remove_file(&pa), std::fs::remove_file(&pb));
}

/// The close falls anywhere into a call that locks without waiting, or into one that only asks. After it nothing is locked,
/// and no answer is about the file that was opened later.
pub fn close_race(o: &mut Out, dir: &str, what: &str) {
    const N: u64 = 15_000;
    let (pa, pb) = (format!("{dir}/fpos-a"), format!("{dir}/fpos-b"));
    let (ka, kb) = (opn(&pa, O_RDWR | O_CREAT | O_TRUNC), opn(&pb, O_RDWR | O_CREAT | O_TRUNC));
    write_all(kb, b"new");
    let name = CString::new("user.fpos").unwrap();
    let ask = matches!(what, "fstat" | "fgetxattr" | "flistxattr");
    if ask && what != "fstat" && unsafe { fsetxattr(kb, name.as_ptr(), b"x".as_ptr(), 1, 0) } < 0 {
        println!("{dir} lockrace {what}: INFO not here, errno {}", errno());
        return;
    }
    // Of a call that asks: 1 = it is about the second file.
    let call = |fd: i32| -> i32 {
        let mut b = [0u8; 256];
        match what {
            "fstat" => {
                let f = std::mem::ManuallyDrop::new(unsafe { <std::fs::File as std::os::fd::FromRawFd>::from_raw_fd(fd) });
                f.metadata().map_or(-9, |m| (m.len() == 3) as i32)
            }
            "fgetxattr" => (unsafe { fgetxattr(fd, name.as_ptr(), b.as_mut_ptr(), 1) } > 0) as i32,
            "flistxattr" => (unsafe { flistxattr(fd, b.as_mut_ptr(), 256) } > 0) as i32,
            _ => lk(fd, what, true, false),
        }
    };
    let ns = dup::cost(|| { call(ka); 0 }) + 1500;
    if !ask { lk(ka, what, false, false); }
    let (t, fdn, ret) = (Turn::new(), AtomicU32::new(0), AtomicU64::new(0));
    let (mut hit, mut new, mut old) = (0, 0, 0);
    std::thread::scope(|s| {
        s.spawn(|| t.serve(N, || ret.store(call(fdn.load(SeqCst) as i32) as i64 as u64, SeqCst)));
        for i in 1..=N {
            let fd = opn(&pa, O_RDWR);
            fdn.store(fd as u32, SeqCst);
            t.go.store(i, SeqCst);
            dup::spin(ns * (i * 37 % 64) / 64);
            let running = t.running(i);
            unsafe { close(fd); }
            let plug = opn("/dev/null", O_RDWR); // has the number: the call is never right to work on the second file
            let f = opn(&pb, O_RDWR);
            while t.running(i) { std::hint::spin_loop(); }
            if running && t.inside.load(SeqCst) == i { hit += 1; }
            if ask { if ret.load(SeqCst) == 1 { new += 1; } }
            else {
                // The number is /dev/null's now, so nobody but this process can take the lock away.
                if locked(ka, what) { old += 1; lk(ka, what, false, false); }
                if locked(kb, what) { new += 1; lk(kb, what, false, false); }
            }
            unsafe { close(f); close(plug); }
        }
    });
    let mut bad = vec![(new, if ask { "answered for the new file" } else { "locked the new file" })];
    if !ask { bad.push((old, "left a lock on the old file")); }
    close_say(o, format!("{dir} lockrace {what}"), N as usize, hit, &bad);
    unsafe { close(ka); close(kb); }
    let _ = (std::fs::remove_file(&pa), std::fs::remove_file(&pb));
}
