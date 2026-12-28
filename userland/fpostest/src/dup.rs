//! A descriptor is copied (dup, dup2, fork, SCM_RIGHTS) or its file changed while another thread closes it and opens
//! something else, which may get the same number and the same places in the kernel's tables.
use super::*;

extern "C" {
    fn sendmsg(fd: i32, m: *const MsgHdr, flags: i32) -> isize;
    fn recvmsg(fd: i32, m: *mut MsgHdr, flags: i32) -> isize;
    fn socket(domain: i32, ty: i32, proto: i32) -> i32;
    fn bind(fd: i32, a: *const u8, n: u32) -> i32;
    fn listen(fd: i32, n: i32) -> i32;
    fn connect(fd: i32, a: *const u8, n: u32) -> i32;
    fn ftruncate(fd: i32, len: i64) -> i32;
    fn posix_fallocate(fd: i32, off: i64, len: i64) -> i32;
    fn fchmod(fd: i32, mode: u32) -> i32;
    fn fchown(fd: i32, uid: u32, gid: u32) -> i32;
    fn futimens(fd: i32, t: *const [i64; 4]) -> i32;
    fn fsetxattr(fd: i32, name: *const std::ffi::c_char, v: *const u8, n: usize, flags: i32) -> i32;
    fn fgetxattr(fd: i32, name: *const std::ffi::c_char, v: *mut u8, n: usize) -> isize;
    fn fremovexattr(fd: i32, name: *const std::ffi::c_char) -> i32;
}
#[repr(C)]
struct MsgHdr { name: *mut u8, namelen: u32, iov: *mut Iov, iovlen: usize, control: *mut u8, controllen: usize, flags: i32 }

const O_NONBLOCK: i32 = 0o4000;
const F_SETFL: i32 = 4;

/// Send descriptor `fd` over the socket `s`, or (None) receive one: its number, or -errno.
fn pass(s: i32, fd: Option<i32>) -> i32 {
    let mut byte = 0u8;
    let mut iov = Iov { base: &mut byte, len: 1 };
    let mut c = [0u64; 3]; // cmsghdr { len, level, type } and one int
    if let Some(f) = fd { c = [20, 1 | 1 << 32, f as u32 as u64]; }
    let mut m = MsgHdr { name: std::ptr::null_mut(), namelen: 0, iov: &mut iov, iovlen: 1, control: c.as_mut_ptr() as *mut u8, controllen: 24, flags: 0 };
    let r = unsafe { if fd.is_some() { sendmsg(s, &m, 0) } else { recvmsg(s, &mut m, 0) } };
    if r != 1 { return -errno().max(1); }
    if fd.is_some() { 0 } else if m.controllen >= 20 { c[2] as i32 } else { -1 }
}

/// Spin for a part of `ns` that goes round with `i`: over the rounds the close falls everywhere into the call.
fn stagger(i: u64, ns: u64) { spin(ns * (i * 37 % 64) / 64); }
pub fn spin(d: u64) {
    let t = std::time::Instant::now();
    while (t.elapsed().as_nanos() as u64) < d { std::hint::spin_loop(); }
}
/// The cost of one `f` in ns, the median of 21; what `f` returns is waited for outside of it.
pub fn cost(mut f: impl FnMut() -> i32) -> u64 {
    let mut v: Vec<u64> = (0..21).map(|_| {
        let t = std::time::Instant::now();
        let p = f();
        let ns = t.elapsed().as_nanos() as u64;
        let mut st = 0;
        if p > 0 { unsafe { waitpid(p, &mut st, 0); } }
        ns
    }).collect();
    v.sort_unstable();
    v[10]
}

/// One thread copies a descriptor with `how` (`std`, `procfd`: an open of /dev/stdin, /proc/self/fd/N), another closes the original at the same time and opens a new object.
/// A copy that was made names the old object: a file with a position of its own, or a pipe with what was written to it.
pub fn dup_race(o: &mut Out, dir: &str, how: &str, pipes: bool) {
    let n: u64 = if how == "fork" { 1500 } else { 20_000 };
    // dup2 goes over an open file: closing that one takes a while, longest on a mounted file system.
    let pc = if std::fs::write("/home/fpos-over", b"C").is_ok() { "/home/fpos-over".to_string() } else { format!("{dir}/fpos-c") };
    let (pa, pb) = (format!("{dir}/fpos-a"), format!("{dir}/fpos-b"));
    std::fs::write(&pa, vec![b'A'; 4096]).unwrap();
    std::fs::write(&pb, vec![b'B'; 4096]).unwrap();
    std::fs::write(&pc, vec![b'C'; 4096]).unwrap();
    // More descriptors for fork to copy, all below the one that is closed.
    let mut fill = Vec::new();
    if how == "fork" { let mut p = [0i32; 2]; unsafe { pipe(p.as_mut_ptr()); } fill.extend(p); while fill.len() < 200 { fill.push(unsafe { dup(p[0]) }); } }
    let make = |old: bool| -> i32 {
        if !pipes { return opn(if old { &pa } else { &pb }, O_RDWR); }
        let mut p = [0i32; 2];
        assert!(unsafe { pipe(p.as_mut_ptr()) } == 0, "pipe: errno {}", errno());
        unsafe { fcntl(p[0], F_SETFL, O_NONBLOCK); }
        assert!(unsafe { write(p[1], if old { b"OLD" } else { b"NEW" }.as_ptr(), 3) } == 3);
        unsafe { close(p[1]); }
        p[0]
    };
    // What `c` names: 1 the old object, 0 something else that rightly had the number by then, 2 nothing sound.
    // The copy of a file goes to position 5.
    let judge = |c: i32| -> u64 {
        let mut b = [0u8; 8];
        if !pipes {
            if unsafe { pread(c, b.as_mut_ptr(), 1, 0) } != 1 || b[0] != b'A' { return 0; }
            return if unsafe { lseek(c, 5, 0) == 5 && lseek(c, 0, 1) == 5 } { 1 } else { 2 };
        }
        let r = unsafe { read(c, b.as_mut_ptr(), 8) };
        // Linux opens a pipe that lost its last descriptor meanwhile as an empty one
        if r == 1 && b[0] == b'P' || r == 0 && matches!(how, "std" | "procfd") || r < 0 && errno() == 9 { 0 } else if r == 3 && &b[..3] == b"OLD" { 1 } else { 2 }
    };
    let plugf = format!("{dir}/fpos-p"); // takes the number, so that a copy of the new object is never right
    std::fs::write(&plugf, b"P").unwrap();
    let sh = Shared::new(1);
    let (t, fdn, res) = (Turn::new(), AtomicU32::new(0), AtomicU64::new(0));
    let why = AtomicU32::new(0); // errno of the last copy that failed
    let (opened, looked) = (sh.ctl(5), sh.ctl(6)); // for the child of fork
    let (mut hit, mut unsound, mut shared, mut fail) = (0, 0, 0, 0);
    let copy = |fd: i32, over: i32| -> i32 {
        match how { "dup" => unsafe { dup(fd) }, "std" => unsafe { open(c"/dev/stdin".as_ptr(), O_RDONLY, 0) },
            "procfd" => unsafe { open(CString::new(format!("/proc/self/fd/{fd}")).unwrap().as_ptr(), O_RDONLY, 0) }, "dup2" => unsafe { dup2(fd, over) }, _ => unreachable!() }
    };
    let ns = match how {
        "dup2" => { let f = opn(&pa, O_RDWR); let v = cost(|| { let c = opn(&pc, O_RDWR); copy(f, c); unsafe { close(c); } 0 }); unsafe { close(f); } v }
        "fork" => cost(|| unsafe { let p = fork(); if p == 0 { _exit(0); } p }),
        "dup" => 1500,
        _ => { let f = make(true); if how == "std" { unsafe { dup2(f, 0); } } let v = cost(|| { unsafe { close(copy(f, 0)); } 0 }); unsafe { close(f); } v }
    };
    // The close is aimed at the moment of the copy: later after a round in which it was too early, sooner after one with a copy.
    let mut aim = ns / 2;
    let mut rnd = Rounds::new(n);
    std::thread::scope(|s| {
        s.spawn(|| {
            let mut cur = 0u64;
            while cur < n {
                cur += 1;
                let over = if how == "dup2" { opn(&pc, O_RDWR) } else { -1 };
                t.inside.store(cur, SeqCst);
                while t.go.load(SeqCst) < cur { std::hint::spin_loop(); }
                if t.go.load(SeqCst) == u64::MAX { if how == "dup2" { unsafe { close(over); } } return; }
                let fd = fdn.load(SeqCst) as i32;
                if how == "fork" {
                    let p = unsafe { fork() };
                    if p == 0 {
                        while opened.load(SeqCst) < cur { std::thread::yield_now(); }
                        let r = judge(fd);
                        looked.store(cur, SeqCst);
                        unsafe { _exit(r as i32); }
                    }
                    t.done.store(cur, SeqCst);
                    let mut st = 0;
                    if p < 0 || unsafe { waitpid(p, &mut st, 0) } != p || st & 0x7f != 0 { res.store(3, SeqCst); } else { res.store((st >> 8) as u64, SeqCst); }
                } else {
                    let c = copy(fd, over);
                    t.done.store(cur, SeqCst);
                    while opened.load(SeqCst) < cur { std::hint::spin_loop(); }
                    res.store(if c < 0 { let e = errno(); if matches!(e, 9 | 2) { 0 } else { why.store(e as u32, SeqCst); 3 } } else { judge(c) }, SeqCst);
                    // the main thread looks at the new object while the copy is still open
                    looked.store(cur, SeqCst);
                    while t.tid.load(SeqCst) < cur { std::hint::spin_loop(); }
                    unsafe { if c >= 0 { close(c); } if over >= 0 && c != over { close(over); } }
                }
                sh.ctl(7).store(cur, SeqCst);
            }
        });
        for i in &mut rnd {
            while t.inside.load(SeqCst) < i { std::hint::spin_loop(); }
            let mut fd = make(true);
            if how == "std" && fd != 0 { unsafe { dup2(fd, 0); close(fd); } fd = 0; }
            fdn.store(fd as u32, SeqCst);
            t.go.store(i, SeqCst);
            spin(aim);
            // Not back when the close began, and yet a copy of the old object: the two overlapped.
            let running = t.running(i);
            unsafe { close(fd); }
            let plug = opn(&plugf, O_RDONLY);
            let new = make(false);
            opened.store(i, SeqCst);
            if how == "fork" { while sh.ctl(7).load(SeqCst) < i { std::thread::yield_now(); } } else { while looked.load(SeqCst) < i { std::hint::spin_loop(); } }
            let r = res.load(SeqCst);
            if running && (r == 1 || r == 2) { hit += 1; }
            aim = if r == 0 { aim + ns / 50 + 1 } else { aim.saturating_sub(ns / 50 + 1) };
            if r == 2 { unsound += 1; }
            if r == 3 { fail += 1; }
            let mut b = [0u8; 8];
            let sound = unsafe { if pipes { read(new, b.as_mut_ptr(), 8) == 3 && &b[..3] == b"NEW" } else { lseek(new, 0, 1) == 0 && lseek(plug, 0, 1) == 0 } };
            if !sound { shared += 1; }
            t.tid.store(i, SeqCst);
            while sh.ctl(7).load(SeqCst) < i { std::hint::spin_loop(); }
            unsafe { close(new); close(plug); }
        }
        t.finish();
    });
    let bad: [(usize, &str); 3] = if pipes { [(unsound, "copies of the pipe without its bytes"), (shared, "new pipes that lost theirs"), (fail, "failed")] }
        else { [(unsound, "copies without a position"), (shared, "new files that share the copy's position"), (fail, "failed")] };
    if fail != 0 { println!("    dupclose {how}: errno {} of the last copy that failed", why.load(SeqCst)); }
    close_say(o, format!("{dir} dupclose {how} {}", if pipes { "pipe" } else { "file" }), rnd.i as usize, hit, &bad);
    for f in fill { unsafe { close(f); } }
    if how == "std" { let f = opn("/dev/null", O_RDONLY); if f != 0 { unsafe { dup2(f, 0); close(f); } } }
    for p in [&pa, &pb, &pc, &plugf] { let _ = std::fs::remove_file(p); }
}

/// Free inodes of the file system of `dir` (0: it does not say).
fn free_inodes(dir: &str) -> u64 {
    extern "C" { fn statvfs(p: *const std::ffi::c_char, b: *mut u64) -> i32; }
    let (c, mut b) = (CString::new(dir).unwrap(), [0u64; 32]);
    assert!(unsafe { statvfs(c.as_ptr(), b.as_mut_ptr()) } == 0, "statvfs {dir}: errno {}", errno());
    b[6]
}

/// A descriptor of an unlinked file arrives over a socket while another thread closes the number it gets: the file goes
/// away with it. Counted by the free inodes.
pub fn recv_race(o: &mut Out, dir: &str) {
    const N: u64 = 20_000;
    let what = format!("{dir} dupclose recvmsg");
    let p = format!("{dir}/fpos-gone");
    let mut sk = [0i32; 2];
    assert!(unsafe { socketpair(1, 1, 0, sk.as_mut_ptr()) } == 0, "socketpair: errno {}", errno());
    let t = Turn::new();
    let got = AtomicU64::new(0);
    let mut hit = 0;
    let before = free_inodes(dir);
    let mut rnd = Rounds::new(N);
    std::thread::scope(|s| {
        s.spawn(|| t.serve(N, || got.store(pass(sk[1], None) as i64 as u64, SeqCst)));
        for i in &mut rnd {
            let fd = opn(&p, O_RDWR | O_CREAT | O_TRUNC);
            let _ = std::fs::remove_file(&p);
            assert!(pass(sk[0], Some(fd)) == 0, "sendmsg: errno {}", errno());
            unsafe { close(fd); }
            // `fd` is the lowest free number: the one the descriptor will get
            t.go.store(i, SeqCst);
            let mut early = false;
            loop {
                let over = !t.running(i);
                if unsafe { close(fd) } == 0 { early = !over; break; }
                if over { let g = got.load(SeqCst) as i64 as i32; if g >= 0 { unsafe { close(g); } } break; }
            }
            if early { hit += 1; }
            t.wait(i);
        }
        t.finish();
    });
    unsafe { close(sk[0]); close(sk[1]); }
    let mut left = 0;
    for _ in 0..30 {
        left = before.saturating_sub(free_inodes(dir));
        if left == 0 { break; }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    if before == 0 { println!("{what}: INFO no inode count here"); return; }
    close_say(o, what, rnd.i as usize, hit, &[(left as usize, "files never freed")]);
}

/// A socket is copied while another thread closes it: a connected one by sending it over a third, a listening one by dup.
/// The copy still is that socket.
pub fn sock_race(o: &mut Out, listening: bool) {
    const N: u64 = 20_000;
    let mut sk = [0i32; 2];
    assert!(unsafe { socketpair(1, 1, 0, sk.as_mut_ptr()) } == 0, "socketpair: errno {}", errno());
    let mut addr = vec![1u8, 0, 0]; // AF_UNIX, an abstract name
    addr.extend(format!("fpos-{}", std::process::id()).bytes());
    let to = |fd: i32, f: unsafe extern "C" fn(i32, *const u8, u32) -> i32| unsafe { f(fd, addr.as_ptr(), addr.len() as u32) };
    let (t, fdn, ret) = (Turn::new(), AtomicU32::new(0), AtomicU64::new(0));
    let (mut hit, mut dead) = (0, 0);
    // The close falls into the call however slow the machine is. (For a socket that is sent: into its sending and arriving.)
    let ns = cost(|| {
        if listening { unsafe { close(dup(sk[0])); } }
        else { assert!(pass(sk[0], Some(sk[1])) == 0, "sendmsg: errno {}", errno()); unsafe { close(pass(sk[1], None)); } }
        0
    }).max(1500) + 1500;
    let mut rnd = Rounds::new(N);
    std::thread::scope(|s| {
        s.spawn(|| t.serve(N, || {
            let fd = fdn.load(SeqCst) as i32;
            ret.store(if listening { unsafe { dup(fd) } } else { pass(sk[0], Some(fd)) } as i64 as u64, SeqCst);
        }));
        for i in &mut rnd {
            let mut p = [-1i32; 2];
            if listening {
                p[0] = unsafe { socket(1, 1, 0) };
                assert!(to(p[0], bind) == 0 && unsafe { listen(p[0], 4) } == 0, "bind or listen: errno {}", errno());
            } else { assert!(unsafe { socketpair(1, 1, 0, p.as_mut_ptr()) } == 0, "socketpair: errno {}", errno()); }
            fdn.store(p[0] as u32, SeqCst);
            t.go.store(i, SeqCst);
            stagger(i, ns);
            let running = t.running(i);
            unsafe { close(p[0]); }
            t.wait(i);
            let r = ret.load(SeqCst) as i64 as i32;
            if r >= 0 {
                if running { hit += 1; }
                let c = if listening { r } else { pass(sk[1], None) };
                let sound = if listening {
                    let n = unsafe { socket(1, 1, 0) };
                    let ok = to(n, connect) == 0;
                    unsafe { close(n); }
                    ok
                } else {
                    let mut b = [0u8; 2];
                    unsafe { fcntl(p[1], F_SETFL, O_NONBLOCK); }
                    c >= 0 && unsafe { sendmsg_byte(c) == 1 && read(p[1], b.as_mut_ptr(), 2) == 1 }
                };
                if !sound { dead += 1; }
                if c >= 0 { unsafe { close(c); } }
            }
            if p[1] >= 0 { unsafe { close(p[1]); } }
        }
        t.finish();
    });
    unsafe { close(sk[0]); close(sk[1]); }
    close_say(o, format!("dupclose {}", if listening { "dup listener" } else { "sendmsg socket" }), rnd.i as usize, hit, &[(dead, "copies of a socket that was gone")]);
}
/// Write one byte without a signal when nobody is there.
unsafe fn sendmsg_byte(fd: i32) -> isize {
    let mut byte = b's';
    let mut iov = Iov { base: &mut byte, len: 1 };
    let m = MsgHdr { name: std::ptr::null_mut(), namelen: 0, iov: &mut iov, iovlen: 1, control: std::ptr::null_mut(), controllen: 0, flags: 0 };
    unsafe { sendmsg(fd, &m, 0x4000) }
}

/// One thread changes a file by descriptor with `what`, another closes the descriptor and opens a second file.
pub fn change_race(o: &mut Out, dir: &str, what: &str) {
    const N: u64 = 40_000;
    use std::os::unix::fs::MetadataExt;
    let (pa, pb) = (format!("{dir}/fpos-a"), format!("{dir}/fpos-b"));
    let name = CString::new("user.fpos").unwrap();
    let (ka, kb) = (opn(&pa, O_RDWR | O_CREAT | O_TRUNC), opn(&pb, O_RDWR | O_CREAT | O_TRUNC));
    let reset = |fd: i32| unsafe {
        ftruncate(fd, 100);
        fchmod(fd, 0o600);
        fchown(fd, 0, 0);
        futimens(fd, &[1000, 0, 1000, 0]);
        if what == "fsetxattr" { fremovexattr(fd, name.as_ptr()); }
        if what == "fremovexattr" { fsetxattr(fd, name.as_ptr(), b"x".as_ptr(), 1, 0); }
    };
    let changed = |fd: i32, p: &str| -> bool {
        let mut b = [0u8; 4];
        match what {
            "fsetxattr" => return unsafe { fgetxattr(fd, name.as_ptr(), b.as_mut_ptr(), 4) } > 0,
            "fremovexattr" => return unsafe { fgetxattr(fd, name.as_ptr(), b.as_mut_ptr(), 4) } < 0,
            _ => {}
        }
        let m = std::fs::metadata(p).unwrap();
        match what { "ftruncate" | "fallocate" => m.len() != 100, "fchmod" => m.mode() & 0o777 != 0o600, "fchown" => m.uid() != 0, _ => m.mtime() == 2000 }
    };
    let call = |fd: i32| -> i32 {
        let r = unsafe {
            match what {
                "ftruncate" => ftruncate(fd, 50),
                "fallocate" => return -posix_fallocate(fd, 0, 200),
                "fchmod" => fchmod(fd, 0o640),
                "fchown" => fchown(fd, 7, 7),
                "futimens" => futimens(fd, &[2000, 0, 2000, 0]),
                "fsetxattr" => fsetxattr(fd, name.as_ptr(), b"y".as_ptr(), 1, 0),
                _ => fremovexattr(fd, name.as_ptr()),
            }
        };
        if r < 0 { -errno() } else { r }
    };
    reset(ka);
    reset(kb);
    let r = call(ka);
    if r < 0 { println!("{dir} closechange {what}: INFO not here, errno {}", -r); }
    else {
        reset(ka);
        let ns = cost(|| { call(ka); 0 }) + 1500;
        reset(ka);
        let (t, fdn, ret) = (Turn::new(), AtomicU32::new(0), AtomicU64::new(0));
        let (mut hit, mut wrong, mut lost) = (0, 0, 0);
        let mut rnd = Rounds::new(N);
        std::thread::scope(|s| {
            s.spawn(|| t.serve(N, || ret.store(call(fdn.load(SeqCst) as i32) as i64 as u64, SeqCst)));
            for i in &mut rnd {
                let fd = opn(&pa, O_RDWR);
                fdn.store(fd as u32, SeqCst);
                t.go.store(i, SeqCst);
                stagger(i, ns);
                let running = t.running(i);
                unsafe { close(fd); }
                let plug = opn("/dev/null", O_RDWR); // has the number: the call is never right to work on the second file
                let new = opn(&pb, O_RDWR);
                while t.running(i) { std::hint::spin_loop(); }
                let (a, b) = (changed(ka, &pa), changed(kb, &pb));
                if running && (a || b) { hit += 1; }
                if b { wrong += 1; }
                if ret.load(SeqCst) == 0 && !a && !b { lost += 1; }
                if a { reset(ka); }
                if b { reset(kb); }
                unsafe { close(new); close(plug); }
            }
            t.finish();
        });
        close_say(o, format!("{dir} closechange {what}"), rnd.i as usize, hit, &[(wrong, "changed the new file"), (lost, "succeeded without a change")]);
    }
    unsafe { close(ka); close(kb); }
    let _ = (std::fs::remove_file(&pa), std::fs::remove_file(&pb));
}

/// Cost of the calls that make, copy and drop descriptors, in ns (`bench`).
pub fn bench(p: &str, name: &str, line: &mut String) {
    const N: usize = 256;
    let fd = opn(p, O_RDWR);
    let spare = unsafe { dup(fd) };
    let mut fds = [0i32; N];
    let mut best = [f64::MAX; 5];
    let per = |t: std::time::Instant, n: usize| t.elapsed().as_nanos() as f64 / n as f64;
    for _ in 0..200 {
        let t = std::time::Instant::now();
        for f in fds.iter_mut() { *f = unsafe { dup(fd) }; }
        best[0] = best[0].min(per(t, N));
        assert!(fds.iter().all(|&f| f >= 0), "dup: errno {}", errno());
        let t = std::time::Instant::now();
        for &f in fds.iter() { unsafe { close(f); } }
        best[1] = best[1].min(per(t, N));
        let t = std::time::Instant::now();
        for _ in 0..N { unsafe { dup2(fd, spare); } }
        best[2] = best[2].min(per(t, N));
        let c = CString::new(p).unwrap();
        let t = std::time::Instant::now();
        for _ in 0..N { unsafe { close(open(c.as_ptr(), O_RDWR, 0)); } }
        best[3] = best[3].min(per(t, N));
    }
    // fork alone, not the child's end
    for _ in 0..300 {
        let t = std::time::Instant::now();
        let c = unsafe { fork() };
        if c == 0 { unsafe { _exit(0); } }
        best[4] = best[4].min(per(t, 1));
        let mut st = 0;
        assert!(c > 0 && unsafe { waitpid(c, &mut st, 0) } == c, "fork: errno {}", errno());
    }
    unsafe { close(fd); close(spare); }
    for (w, b) in ["dup", "close", "dup2", "openclose", "fork"].iter().zip(best) { *line += &format!(" {name}_{w}={b:.1}"); }
}

/// splice and tee wait on a pipe (`what`: it is empty, or full) while another thread closes both its ends and makes a
/// new pipe, which may get the place the old one had. The call ends, and nothing is taken from or put into the new pipe.
pub fn splice_wait(o: &mut Out, dir: &str, what: &str) {
    const N: u64 = 200;
    extern "C" { fn tee(fd_in: i32, fd_out: i32, len: usize, flags: u32) -> isize; }
    let pa = format!("{dir}/fpos-a");
    std::fs::write(&pa, vec![b'a'; 4096]).unwrap();
    let file = opn(&pa, O_RDWR);
    let mut side = [0i32; 2]; // the other pipe of `pipe to pipe` and `tee`
    assert!(unsafe { pipe(side.as_mut_ptr()) } == 0, "pipe: errno {}", errno());
    unsafe { fcntl(side[0], F_SETFL, O_NONBLOCK); }
    let (t, r, w, ret) = (Turn::new(), AtomicU32::new(0), AtomicU32::new(0), AtomicU64::new(0));
    let (mut hit, mut took, mut gave, mut odd) = (0, 0, 0, 0);
    let mut rnd = Rounds::new(N);
    std::thread::scope(|s| {
        s.spawn(|| t.serve(N, || {
            let (pr, pw) = (r.load(SeqCst) as i32, w.load(SeqCst) as i32);
            let none = std::ptr::null_mut();
            let n = unsafe {
                match what {
                    "out of" => splice(pr, none, file, none, 4096, 0),
                    "into" => { lseek(file, 0, 0); splice(file, none, pw, none, 4096, 0) }
                    "pipe to pipe" => splice(pr, none, side[1], none, 4096, 0),
                    _ => tee(pr, side[1], 4096, 0),
                }
            };
            ret.store(if n < 0 { -errno() as i64 } else { n as i64 } as u64, SeqCst);
        }));
        while t.tid.load(SeqCst) == 0 { std::thread::yield_now(); }
        for i in &mut rnd {
            let (mut old, mut new) = ([0i32; 2], [0i32; 2]);
            assert!(unsafe { pipe(old.as_mut_ptr()) } == 0, "pipe: errno {}", errno());
            if what == "into" {
                unsafe { fcntl(old[1], F_SETFL, O_NONBLOCK); while write(old[1], [b'o'; 4096].as_ptr(), 4096) > 0 {} fcntl(old[1], F_SETFL, 0); }
            }
            r.store(old[0] as u32, SeqCst);
            w.store(old[1] as u32, SeqCst);
            unsafe { lseek(file, 0, 0); }
            t.start(i);
            let mut slept = false;
            while !slept && t.running(i) { slept = t.asleep(); }
            let e = i as usize % 2; // each end is the last one in turn
            let made = unsafe { close(old[e]); close(old[1 - e]); let m = pipe(new.as_mut_ptr()); write(new[1], b"new!".as_ptr(), 4); m };
            assert!(made == 0, "pipe: errno {}", errno());
            t.wait(i);
            let mut b = [0u8; 4097];
            unsafe { fcntl(new[0], F_SETFL, O_NONBLOCK); }
            let n = unsafe { read(new[0], b.as_mut_ptr(), b.len()) };
            if slept { hit += 1; }
            if n < 4 || &b[..4] != b"new!" { took += 1; } else if n > 4 { gave += 1; }
            if unsafe { read(side[0], b.as_mut_ptr(), b.len()) } > 0 { took += 1; }
            // 0: the old pipe is at its end; EPIPE, EBADF: it is gone.
            if !matches!(ret.load(SeqCst) as i64, 0 | -32 | -9) { odd += 1; }
            unsafe { close(new[0]); close(new[1]); }
        }
        t.finish();
    });
    let same = slurp(&pa).iter().all(|&c| c == b'a');
    o.judge(hit == 0, took == 0 && gave == 0 && odd == 0 && same, &format!("{dir} splicewait {what}"), "threads",
          format!("{} rounds, {hit} waited: {took} took bytes of the new pipe, {gave} put some in, {odd} ended with another result{}", rnd.i, if same { "" } else { "; the file changed" }));
    unsafe { close(file); close(side[0]); close(side[1]); }
    let _ = std::fs::remove_file(&pa);
}
