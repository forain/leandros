//! File locks: who owns them, what a signal does to a wait, and a close of the descriptor in another thread. Also the calls
//! that only ask something about a descriptor while it is closed.
use super::*;

extern "C" {
    fn flock(fd: i32, op: i32) -> i32;
    fn truncate(path: *const std::ffi::c_char, len: i64) -> i32;
    fn execve(path: *const std::ffi::c_char, argv: *const *const std::ffi::c_char, envp: *const *const std::ffi::c_char) -> i32;
    fn fgetxattr(fd: i32, name: *const std::ffi::c_char, v: *mut u8, n: usize) -> isize;
    fn flistxattr(fd: i32, v: *mut u8, n: usize) -> isize;
    fn fsetxattr(fd: i32, name: *const std::ffi::c_char, v: *const u8, n: usize, flags: i32) -> i32;
    pub(super) fn sigaction(sig: i32, new: *const SigAct, old: *mut SigAct) -> i32;
}
/// musl's layout, the same on both architectures.
#[repr(C)]
pub(super) struct SigAct { pub handler: extern "C" fn(i32), pub mask: [u64; 16], pub flags: i32, pub restorer: usize }
extern "C" fn on_sig(_: i32) {}

/// `struct flock` of the 64-bit architectures.
#[repr(C)]
struct Flk { ty: i16, whence: i16, start: i64, len: i64, pid: i32 }
const SYS_CLONE: i64 = if cfg!(target_arch = "x86_64") { 56 } else { 220 };
const CLONE_FILES: usize = 0x400;
const SIGCHLD: usize = 17;
const F_RDLCK: i16 = 0;
const F_WRLCK: i16 = 1;
const F_UNLCK: i16 = 2;
const EAGAIN: i32 = 11;
const EBADF: i32 = 9;
const EINVAL: i32 = 22;
const EDEADLK: i32 = 35;
const EOVERFLOW: i32 = 75;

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

/// F_SETLK of a range. 0 or -errno.
fn set(fd: i32, ty: i16, whence: i16, start: i64, len: i64) -> i32 {
    let l = Flk { ty, whence, start, len, pid: 0 };
    if unsafe { fcntl(fd, 6, &l as *const Flk) } < 0 { -errno() } else { 0 }
}
/// The locks of this process on the file as another one meets them with F_GETLK: `w0-10 r10-20 w60-` and so on.
fn seen(p: &str) -> String {
    let mut fds = [0i32; 2];
    assert_eq!(unsafe { pipe(fds.as_mut_ptr()) }, 0);
    let kid = unsafe { fork() };
    if kid == 0 {
        let (fd, mut at, mut s) = (opn(p, O_RDWR), 0, String::new());
        for _ in 0..50 {
            let mut l = Flk { ty: F_WRLCK, whence: 0, start: at, len: 0, pid: 0 };
            if unsafe { fcntl(fd, 5, &mut l as *mut Flk) } < 0 { s.push_str("error"); break; }
            if l.ty == F_UNLCK { break; }
            if !s.is_empty() { s.push(' '); }
            s.push_str(&format!("{}{}-", if l.ty == F_RDLCK { 'r' } else { 'w' }, l.start));
            if l.len == 0 { break; }
            at = l.start + l.len;
            s.push_str(&at.to_string());
        }
        unsafe { write(fds[1], s.as_ptr(), s.len()); _exit(0) }
    }
    let mut b = [0u8; 1024];
    let mut st = 0;
    unsafe { close(fds[1]); waitpid(kid, &mut st, 0); }
    let n = unsafe { read(fds[0], b.as_mut_ptr(), b.len()) }.max(0) as usize;
    unsafe { close(fds[0]); }
    String::from_utf8_lossy(&b[..n]).into_owned()
}

/// The ranges of POSIX locks: split, joined, counted from the position or the end of the file, and what is refused.
pub fn ranges(o: &mut Out, dir: &str) {
    let p = format!("{dir}/fpos-lock");
    let f = opn(&p, O_RDWR | O_CREAT | O_TRUNC);
    write_all(f, &[b'x'; 1000]);
    unsafe { lseek(f, 100, 0); }
    const MAX: i64 = i64::MAX;
    let mut step = |r: i32, want: &str, m: &str| {
        let s = seen(&p);
        o.say(r == 0 && s == want, &format!("{dir} lockrange"), "", format!("{m}: {r}, {s:?}"));
    };
    set(f, F_WRLCK, 0, 0, 100);
    step(set(f, F_WRLCK, 0, 100, 50), "w0-150", "neighbours become one");
    step(set(f, F_UNLCK, 0, 40, 20), "w0-40 w60-150", "unlock in the middle");
    step(set(f, F_RDLCK, 0, 10, 10), "w0-10 r10-20 w20-40 w60-150", "shared in the middle of an exclusive one");
    step(set(f, F_UNLCK, 0, 45, 10), "w0-10 r10-20 w20-40 w60-150", "unlock where nothing is locked");
    step(set(f, F_WRLCK, 2, -10, 0), "w0-10 r10-20 w20-40 w60-150 w990-", "from ten bytes before the end");
    step(set(f, F_UNLCK, 1, 5, 5), "w0-10 r10-20 w20-40 w60-105 w110-150 w990-", "unlock from the position");
    step(set(f, F_UNLCK, 0, 40, -20), "w0-10 r10-20 w60-105 w110-150 w990-", "a negative length");
    step(set(f, F_WRLCK, 0, 1, MAX), "w0-", "all of it, up to the largest offset");
    step(set(f, F_UNLCK, 0, 0, 0), "", "unlock all");
    step(set(f, F_WRLCK, 2, 0, 1), "w1000-1001", "one byte behind the end");
    set(f, F_UNLCK, 0, 0, 0);
    let (rd, wr) = (opn(&p, O_RDONLY), opn(&p, 1));
    let getlk = |ty: i16| {
        let mut l = Flk { ty, whence: 0, start: 3, len: 4, pid: 5 };
        if unsafe { fcntl(f, 5, &mut l as *mut Flk) } < 0 { return -errno(); }
        ((l.ty, l.start, l.len, l.pid) == (F_UNLCK, 3, 4, 5)) as i32
    };
    for (r, want, m) in [
        (set(f, F_WRLCK, 0, -1, 0), -EINVAL, "start before 0"), (set(f, F_WRLCK, 1, -101, 0), -EINVAL, "before 0 from the position"),
        (set(f, F_WRLCK, 0, 10, -11), -EINVAL, "length to before 0"), (set(f, F_WRLCK, 0, MAX, 2), -EOVERFLOW, "past the largest offset"),
        (set(f, F_WRLCK, 2, MAX, 0), -EOVERFLOW, "the same from the end"), (set(f, F_UNLCK, 0, MAX, 2), -EOVERFLOW, "unlock past it"),
        (set(f, 7, 0, 0, 0), -EINVAL, "no such type"), (set(f, F_WRLCK, 3, 0, 0), -EINVAL, "no such whence"),
        (set(rd, F_WRLCK, 0, 0, 0), -EBADF, "exclusive, open for reading"), (set(wr, F_RDLCK, 0, 0, 0), -EBADF, "shared, open for writing"),
        (getlk(F_UNLCK), -EINVAL, "F_GETLK for F_UNLCK"), (getlk(F_WRLCK), 1, "F_GETLK of a free range changes only the type"),
    ] { o.say(r == want, &format!("{dir} lockrange"), "", format!("{m}: {r}")); }
    unsafe { close(rd); close(wr); close(f); }
    let _ = std::fs::remove_file(&p);
}

/// The first close of any descriptor of a file takes the process's POSIX locks on it, and only its own, on this file.
pub fn posix_close(o: &mut Out, dir: &str) {
    let (p, q, h) = (format!("{dir}/fpos-lock"), format!("{dir}/fpos-b"), format!("{dir}/fpos-hard"));
    let _ = std::fs::remove_file(&h);
    let (f, g) = (opn(&p, O_RDWR | O_CREAT), opn(&q, O_RDWR | O_CREAT));
    let linked = std::fs::hard_link(&p, &h).is_ok();
    let null = opn("/dev/null", O_RDWR);
    let mut ways: Vec<(&str, Box<dyn Fn()>)> = vec![
        ("a second open", Box::new(|| unsafe { close(opn(&p, O_RDONLY)); })),
        ("a dup", Box::new(|| unsafe { close(dup(f)); })),
        ("dup2 over a second open", Box::new(|| unsafe { let n = opn(&p, O_RDONLY); dup2(null, n); close(n); })),
    ];
    if linked { ways.push(("a hard link", Box::new(|| unsafe { close(opn(&h, O_RDONLY)); }))); }
    for (m, act) in &ways {
        set(f, F_WRLCK, 0, 0, 10);
        set(f, F_RDLCK, 0, 20, 10);
        set(g, F_WRLCK, 0, 0, 10);
        let before = seen(&p);
        act();
        let (a, b) = (seen(&p), seen(&q));
        o.say(before == "w0-10 r20-30" && a.is_empty() && b == "w0-10", &format!("{dir} lockclose"), "", format!("{m}: {before:?}, then {a:?}, other file {b:?}"));
        set(g, F_UNLCK, 0, 0, 0);
    }
    // a child has none of them, and closing its copies changes nothing for the parent
    set(f, F_WRLCK, 0, 0, 10);
    child(|| { unsafe { close(f); close(opn(&p, O_RDONLY)); } 0 });
    o.say(seen(&p) == "w0-10", &format!("{dir} lockclose"), "", "a child's close leaves the parent's lock".into());
    // a call that opens the file only for itself closes nothing of the process: its lock stays
    let _ = std::fs::set_permissions(&p, std::os::unix::fs::PermissionsExt::from_mode(0o755));
    let (c, was) = (std::ffi::CString::new(p.as_str()).unwrap(), std::env::current_dir().unwrap());
    let ways: [(&str, &dyn Fn() -> bool); 4] = [
        ("truncate(path)", &|| unsafe { truncate(c.as_ptr(), 100) == 0 }),
        ("stat", &|| std::fs::metadata(&p).is_ok()),
        // refused: the file is open for writing, or it is no program
        ("a refused execve", &|| unsafe { let a = [c.as_ptr(), std::ptr::null()]; execve(c.as_ptr(), a.as_ptr(), a[1..].as_ptr()) == -1 }),
        ("a child's truncate(path)", &|| child(|| unsafe { truncate(c.as_ptr(), 50) }) == 0),
    ];
    for (m, act) in ways {
        let (done, s) = (act(), seen(&p));
        o.say(done && s == "w0-10", &format!("{dir} lockclose"), "", format!("after {m} ({done}) the lock is {s:?}"));
        set(f, F_WRLCK, 0, 0, 10);
    }
    let d = opn(dir, O_RDONLY);
    let r = set(d, F_RDLCK, 0, 0, 10);
    let done = std::env::set_current_dir(dir).is_ok();
    // The other process asks through a descriptor for reading: F_GETLK for a write lock needs no more.
    let held = child(|| { let l = Flk { ty: F_WRLCK, whence: 0, start: 0, len: 0, pid: 0 }; unsafe { fcntl(opn(dir, O_RDONLY), 5, &l as *const Flk); } (unsafe { std::ptr::read_volatile(&l.ty) } == F_RDLCK) as i32 });
    let _ = std::env::set_current_dir(&was);
    unsafe { close(d); }
    o.say(r == 0 && done && held == 1, &format!("{dir} lockclose"), "", format!("chdir to a locked directory: lock {r}, chdir {done}, still locked {held}"));
    // two processes with one descriptor table (CLONE_FILES) share the locks: they go with any close in it, not with an exit
    let shared = |act: &dyn Fn()| unsafe {
        let k = syscall(SYS_CLONE, CLONE_FILES | SIGCHLD, 0usize, 0usize, 0usize, 0usize) as i32;
        if k == 0 { alarm(60); act(); _exit(0); }
        let mut st = 0;
        waitpid(k, &mut st, 0);
    };
    shared(&|| { set(f, F_WRLCK, 0, 20, 10); });
    let a = seen(&p);
    shared(&|| { set(f, F_UNLCK, 0, 0, 10); });
    let b = seen(&p);
    shared(&|| unsafe { close(opn(&p, O_RDONLY)); });
    let c2 = seen(&p);
    o.say(a == "w0-10 w20-30" && b == "w20-30" && c2.is_empty(), &format!("{dir} lockclose"), "", format!("a table of two processes: a lock of the other one {a:?}, its unlock {b:?}, its close {c2:?}"));
    unsafe { close(f); }
    // two processes that wait for each other: the second one hears EDEADLK, and the first one gets its lock after that
    let f = opn(&p, O_RDWR);
    let mut go = [0i32; 2];
    unsafe { pipe(go.as_mut_ptr()); }
    set(f, F_WRLCK, 0, 0, 10);
    let setlkw = |start: i64| { let l = Flk { ty: F_WRLCK, whence: 0, start, len: 10, pid: 0 }; if unsafe { fcntl(f, 7, &l as *const Flk) } < 0 { errno() } else { 0 } };
    let k = unsafe { fork() };
    if k == 0 {
        unsafe { alarm(60); }
        set(f, F_WRLCK, 0, 20, 10);
        unsafe { write(go[1], b"x".as_ptr(), 1); }
        let r = setlkw(0); // until the parent unlocks
        unsafe { _exit(r); }
    }
    let mut x = [0u8; 1];
    unsafe { read(go[0], x.as_mut_ptr(), 1); }
    std::thread::sleep(std::time::Duration::from_millis(300)); // the child waits by now
    let r = setlkw(20);
    set(f, F_UNLCK, 0, 0, 10);
    let mut st = 0;
    unsafe { waitpid(k, &mut st, 0); }
    o.say(r == EDEADLK && st == 0, &format!("{dir} lockclose"), "", format!("a wait for each other: errno {r} (EDEADLK is {EDEADLK}), the other one ended with {st:#x}"));
    // a process with this descriptor table is killed while it waits for a lock of the child: then nobody here waits for that
    let k = unsafe { fork() };
    if k == 0 {
        unsafe { alarm(60); }
        set(f, F_WRLCK, 0, 20, 10);
        unsafe { write(go[1], b"x".as_ptr(), 1); }
        std::thread::sleep(std::time::Duration::from_millis(900));
        let r = setlkw(0); // until the parent unlocks
        unsafe { _exit(r); }
    }
    set(f, F_WRLCK, 0, 0, 10);
    unsafe {
        read(go[0], x.as_mut_ptr(), 1);
        let s = syscall(SYS_CLONE, CLONE_FILES | SIGCHLD, 0usize, 0usize, 0usize, 0usize) as i32;
        if s == 0 { alarm(60); setlkw(20); _exit(0); }
        std::thread::sleep(std::time::Duration::from_millis(300));
        kill(s, 9);
        waitpid(s, &mut st, 0);
    }
    let killed = st;
    std::thread::sleep(std::time::Duration::from_millis(1200));
    set(f, F_UNLCK, 0, 0, 10);
    unsafe { waitpid(k, &mut st, 0); }
    o.say(killed == 9 && st == 0, &format!("{dir} lockclose"), "", format!("a waiter that was killed ({killed:#x}) is no reason for EDEADLK: {st:#x}"));
    // F_OFD_GETLK for F_UNLCK tells the description's own locks (Linux 6.6; EINVAL before)
    let ofd = |cmd: i32, ty: i16, start: i64, len: i64| { let mut l = Flk { ty, whence: 0, start, len, pid: 0 }; let r = unsafe { fcntl(f, cmd, &mut l as *mut Flk) }; if r < 0 { (-errno(), 0, 0, 0) } else { (l.ty as i32, l.start, l.len, l.pid) } };
    ofd(37, F_WRLCK, 5, 10);
    let (a, b) = (ofd(36, F_UNLCK, 0, 0), ofd(36, F_UNLCK, 15, 0));
    o.say(a == (1, 5, 10, -1) && b.0 == F_UNLCK as i32 || a.0 == -EINVAL && b.0 == -EINVAL, &format!("{dir} lockclose"), "", format!("F_OFD_GETLK for F_UNLCK: {a:?}, behind the lock {b:?}"));
    unsafe { close(f); close(go[0]); close(go[1]); }
    // an flock lock stays when another open of the file is closed
    let f = opn(&p, O_RDWR);
    lk(f, "flock", true, false);
    unsafe { close(opn(&p, O_RDONLY)); }
    let x = opn(if linked { &h } else { &p }, O_RDWR);
    o.say(locked(x, "flock"), &format!("{dir} lockclose"), "", "flock: a close of another open leaves it, a hard link meets it".into());
    unsafe { close(x); close(f); close(g); close(null); }
    for x in [&p, &q, &h] { let _ = std::fs::remove_file(x); }
}

/// Several writers and a reader with the lock protocol of SQLite's rollback journal: PENDING, RESERVED and SHARED ranges at
/// 1 GiB, shared -> reserved -> pending -> exclusive, never waiting in the kernel. The file holds a counter twice, with a
/// pause between the two stores.
pub fn database(o: &mut Out, dir: &str) {
    const PENDING: i64 = 0x4000_0000;
    const RESERVED: i64 = PENDING + 1;
    const SHARED: i64 = PENDING + 2;
    const SIZE: i64 = 510;
    const WRITERS: u64 = 4;
    const EACH: u64 = 100;
    let p = format!("{dir}/fpos-db");
    std::fs::write(&p, [0u8; 16]).unwrap();
    // 0 or an errno that is no conflict; `busy`: another one has it.
    fn lock(fd: i32, ty: i16, at: i64, len: i64) -> Result<bool, i32> {
        match -set(fd, ty, 0, at, len) { 0 => Ok(true), EAGAIN | 13 => Ok(false), e => Err(e) }
    }
    fn shared(fd: i32) -> Result<bool, i32> {
        if !lock(fd, F_RDLCK, PENDING, 1)? { return Ok(false); }
        let r = lock(fd, F_RDLCK, SHARED, SIZE);
        lock(fd, F_UNLCK, PENDING, 1)?;
        r
    }
    let pause = || std::thread::sleep(std::time::Duration::from_micros(200));
    let both = |fd: i32| -> Option<u64> {
        let mut b = [[0u8; 8]; 2];
        for (i, b) in b.iter_mut().enumerate() { if unsafe { pread(fd, b.as_mut_ptr(), 8, i as i64 * 8) } != 8 { return None; } pause(); }
        (b[0] == b[1]).then_some(u64::from_le_bytes(b[0]))
    };
    // One transaction. Ok(false): busy, all locks are given back.
    let change = |fd: i32| -> Result<bool, i32> {
        if !shared(fd)? { return Ok(false); }
        if !lock(fd, F_WRLCK, RESERVED, 1)? { lock(fd, F_UNLCK, 0, 0)?; return Ok(false); }
        let Some(v) = both(fd) else { return Err(200) };
        while !lock(fd, F_WRLCK, PENDING, 1)? { pause(); }
        while !lock(fd, F_WRLCK, SHARED, SIZE)? { pause(); }
        for i in 0..2 { if unsafe { pwrite(fd, (v + 1).to_le_bytes().as_ptr(), 8, i * 8) } != 8 { return Err(201); } pause(); }
        lock(fd, F_UNLCK, 0, 0)
    };
    let kids: Vec<i32> = (0..WRITERS + 1).map(|w| {
        let k = unsafe { fork() };
        if k != 0 { return k; }
        unsafe { alarm(120); }
        let fd = opn(&p, O_RDWR);
        let mut done = 0;
        let r = loop {
            if done == EACH { break 0; }
            let r = if w < WRITERS { change(fd) } else {
                shared(fd).and_then(|got| {
                    if got && both(fd).is_none() { return Err(202); }
                    lock(fd, F_UNLCK, 0, 0).map(|_| got)
                })
            };
            match r { Ok(true) => done += 1, Ok(false) => pause(), Err(e) => break e }
        };
        unsafe { _exit(r) }
    }).collect();
    let mut ends = Vec::new();
    for k in kids { let mut st = 0; unsafe { waitpid(k, &mut st, 0); } ends.push(if st & 0x7f == 0 { st >> 8 } else { 1000 + st }); }
    let b = slurp(&p);
    let v = u64::from_le_bytes(b[..8].try_into().unwrap());
    o.say(ends.iter().all(|&e| e == 0) && v == WRITERS * EACH, &format!("{dir} lockdb"), "procs",
          format!("counter {v} of {}, results {ends:?} (0 right, 200 and 202: a half change was seen, 201: write failed, else errno or signal)", WRITERS * EACH));
    let _ = std::fs::remove_file(&p);
}

/// flock on what is no regular file: a directory, pipes, sockets, devices, terminals.
pub fn any(o: &mut Out, dir: &str) {
    extern "C" { fn eventfd(v: u32, flags: i32) -> i32; fn epoll_create1(flags: i32) -> i32; }
    let mut say = |r: i32, want: i32, m: &str| o.say(r == want, "flockany", "", format!("{m}: {r}"));
    let ex = |fd: i32| lk(fd, "flock", true, false);
    let pair = || { let mut f = [0i32; 2]; unsafe { pipe(f.as_mut_ptr()); } f };
    let two = |a: i32, b: i32| { let r = (ex(a), ex(b)); lk(a, "flock", false, false); (r.0 == 0 && r.1 == -EAGAIN && ex(b) == 0) as i32 };
    let (d, e) = (opn(dir, O_RDONLY), opn(dir, O_RDONLY));
    say(two(d, e), 1, "a directory opened twice conflicts, until it is free");
    let ([r, w], [r2, w2]) = (pair(), pair());
    say(two(r, w), 1, "both ends of a pipe conflict");
    say(ex(r2), 0, "another pipe");
    let mut s = [0i32; 2];
    unsafe { socketpair(1, 1, 0, s.as_mut_ptr()); }
    let copy = unsafe { dup(s[0]) };
    say(ex(s[0]), 0, "a socket");
    say(ex(s[1]), 0, "its peer");
    say(ex(copy), 0, "a dup of it");
    let (n, z) = (opn("/dev/null", O_RDONLY), opn("/dev/null", O_RDWR));
    say(two(n, z), 1, "/dev/null opened twice conflicts");
    let zero = opn("/dev/zero", O_RDONLY);
    say(ex(zero), 0, "/dev/zero is another file");
    let (a, b) = unsafe { (eventfd(0, 0), eventfd(0, 0)) };
    say(two(a, b), 1, "two eventfds conflict, as on Linux");
    unsafe { flock(a, 8); flock(b, 8); }
    let (p, q) = unsafe { (epoll_create1(0), epoll_create1(0)) };
    say(two(p, q), 1, "two epoll descriptors conflict, as on Linux");
    say(ex(a), -EAGAIN, "and with an eventfd, which has the same inode");
    let c = unsafe { dup(q) };
    say(ex(c), 0, "a dup of an epoll descriptor has the same lock");
    unsafe { close(q); }
    say(ex(p), -EAGAIN, "which stays after the first close");
    unsafe { close(c); }
    say(ex(p), 0, "and goes with the last");
    say(child(|| -lk(p, "flock", false, false)), 0, "a child can release it");
    say(ex(a), 0, "then it is free");
    unsafe { close(p); }
    let path = opn(dir, 0o10000000);
    say(ex(path), -EBADF, "O_PATH");
    say(if unsafe { flock(d, 3) } < 0 { -errno() } else { 0 }, -EINVAL, "LOCK_SH | LOCK_EX");
    say(if unsafe { flock(-1, 0) } < 0 { -errno() } else { 0 }, -EINVAL, "no operation, no descriptor");
    say(set(r, F_WRLCK, 0, 0, 0), -EBADF, "exclusive fcntl lock on the read end of a pipe");
    say(set(w, F_WRLCK, 0, 0, 0), 0, "and on the write end");
    // two holders of a shared lock both want an exclusive one: the shared lock goes before the wait, and when it is refused
    let up = std::time::Instant::now();
    let kid = unsafe { fork() };
    let f = opn(dir, O_RDONLY);
    unsafe { flock(d, 8); flock(e, 8); flock(f, 1); }
    std::thread::sleep(std::time::Duration::from_millis(300)); // both have the shared one
    if kid == 0 { unsafe { alarm(20); let r = lk(f, "flock", true, true); std::thread::sleep(std::time::Duration::from_millis(100)); _exit(-r) } }
    let r = lk(f, "flock", true, true);
    std::thread::sleep(std::time::Duration::from_millis(100));
    unsafe { flock(f, 8); }
    let mut st = 0;
    unsafe { waitpid(kid, &mut st, 0); }
    say((r != 0 || st != 0 || up.elapsed().as_secs() > 10) as i32, 0, "two shared locks that become exclusive ones");
    unsafe { flock(f, 1); flock(d, 1); }
    let r = ex(f);
    unsafe { flock(d, 8); }
    say((r == -EAGAIN && ex(d) == 0) as i32, 1, "a refused exclusive lock takes the shared one with it");
    unsafe { flock(d, 8); close(f); }
    ex(e);
    // a wait ends when the last descriptor of the holder goes
    let kid = unsafe { fork() };
    if kid == 0 {
        for x in [d, e] { unsafe { close(x); } } // its copies would keep the lock
        let f = opn(dir, O_RDONLY);
        unsafe { alarm(20); _exit(-lk(f, "flock", true, true)) }
    }
    std::thread::sleep(std::time::Duration::from_millis(200));
    let mut st = 0;
    unsafe { close(e); waitpid(kid, &mut st, 0); }
    say(st, 0, "a wait for a directory");
    for x in [d, r, w, r2, w2, s[0], s[1], copy, n, z, zero, a, b, path] { unsafe { close(x); } }
}
