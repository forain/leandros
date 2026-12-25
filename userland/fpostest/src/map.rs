//! mmap by a descriptor whose number goes to another file meanwhile, the access checks of mmap, and what a pipe() that
//! fails leaves behind.
use super::dup::cost;
use super::*;

extern "C" {
    fn ftruncate(fd: i32, len: i64) -> i32;
    fn mprotect(addr: *mut u8, len: usize, prot: i32) -> i32;
    fn mount(src: *const std::ffi::c_char, dir: *const std::ffi::c_char, fs: *const std::ffi::c_char, fl: u64, data: *const u8) -> i32;
    fn umount2(dir: *const std::ffi::c_char, fl: i32) -> i32;
    fn unshare(flags: i32) -> i32;
    fn getrlimit(what: i32, r: *mut [u64; 2]) -> i32;
    fn setrlimit(what: i32, r: *const [u64; 2]) -> i32;
}
const O_WRONLY: i32 = 1;
const O_PATH: i32 = 0o10000000;
const R: i32 = 1;
const W: i32 = 2;
const X: i32 = 4;
const SHARED: i32 = 1;
const PRIVATE: i32 = 2;
const EPERM: i32 = 1;
const ENOENT: i32 = 2;
const EBADF: i32 = 9;
const EACCES: i32 = 13;
const EFAULT: i32 = 14;
const ENFILE: i32 = 23;
const EMFILE: i32 = 24;
const LEN: usize = 8192;

/// What one mmap of a round did: the errno, or the file it mapped (by its first byte) and the errno of the mprotect after it.
#[derive(PartialEq, Clone, Copy, Debug)]
enum Got { Err(i32), Map(u8, i32), /** a store that is not in the file mapped */ Lost }

/// Map `fd` like `prot` and `fl`. `then`: an mprotect to that follows. A writable shared mapping gets a mark, which must be
/// in the file it shows: `keep` are descriptors of the two files.
fn once(fd: i32, prot: i32, fl: i32, then: i32, keep: &[i32; 2], mark: u8) -> Got {
    let p = unsafe { mmap(std::ptr::null_mut(), LEN, prot, fl, fd, 0) };
    if p as isize == -1 { return Got::Err(errno()); }
    let who = unsafe { p.read_volatile() };
    let e = if then != 0 && unsafe { mprotect(p, LEN, then) } < 0 { errno() } else { 0 };
    let mut r = Got::Map(who, e);
    if fl == SHARED && (prot | then) & W != 0 && e == 0 {
        unsafe { p.add(1).write_volatile(mark); }
        let mut b = [0u8];
        let k = keep[(who == b'B') as usize];
        if unsafe { pread(k, b.as_mut_ptr(), 1, 1) } != 1 || b[0] != mark { r = Got::Lost; }
    }
    unsafe { munmap(p, LEN); }
    r
}

/// A number names file A and goes to file B (dup2) while another thread maps it. The mapping is all A's, with A's checks,
/// or all B's. `a`, `b`: descriptors of the two; `want`: what comes out for each with nobody else at it.
fn swap(o: &mut Out, what: String, a: i32, b: i32, keep: [i32; 2], prot: i32, fl: i32, then: i32, want: [Got; 2]) {
    super::repeated(o, |o| swap_series(o, what.clone(), a, b, keep, prot, fl, then, want));
}
fn swap_series(o: &mut Out, what: String, a: i32, b: i32, keep: [i32; 2], prot: i32, fl: i32, then: i32, want: [Got; 2]) {
    const N: u64 = 20_000;
    for (fd, w, name) in [(a, want[0], "first"), (b, want[1], "second")] {
        let g = once(fd, prot, fl, then, &keep, b'm');
        if g != w { o.say(false, &what, "threads", format!("the {name} file alone: {g:?} instead of {w:?}")); return; }
    }
    let num = unsafe { dup(a) };
    let ns = cost(|| { once(num, prot, fl, then, &keep, b'm'); 0 });
    let t = Turn::new();
    let (res, odd) = (AtomicU64::new(0), std::sync::Mutex::new(Vec::<(Got, usize)>::new()));
    let (mut hit, mut mixed, mut aim) = (0, 0, ns / 2);
    let mut rnd = Rounds::new(N);
    std::thread::scope(|s| {
        s.spawn(|| {
            let mut i = 0u8;
            t.serve(N, || {
                i = i.wrapping_add(1);
                let g = once(num, prot, fl, then, &keep, i);
                res.store(if g == want[0] { 1 } else if g == want[1] { 0 } else {
                    let mut v = odd.lock().unwrap();
                    match v.iter_mut().find(|x| x.0 == g) { Some(x) => x.1 += 1, None => v.push((g, 1)) }
                    2
                }, SeqCst);
            });
        });
        for i in &mut rnd {
            unsafe { dup2(a, num); }
            t.go.store(i, SeqCst);
            dup::spin(aim);
            let running = t.running(i);
            unsafe { dup2(b, num); }
            while t.running(i) { std::hint::spin_loop(); }
            // Not back at the dup2, and yet not simply the second file: the two overlapped.
            let r = res.load(SeqCst);
            if running && r != 0 { hit += 1; }
            if r == 2 { mixed += 1; }
            aim = if r == 0 { aim + ns / 50 + 1 } else { aim.saturating_sub(ns / 50 + 1) };
        }
        t.finish();
    });
    unsafe { close(num); }
    let v = odd.into_inner().unwrap();
    close_say(o, what, rnd.i as usize, hit, &[(mixed, &format!("neither file's result {v:?}"))]);
}

fn file(p: &str, c: u8) -> i32 {
    let fd = opn(p, O_RDWR | O_CREAT | O_TRUNC);
    write_all(fd, &vec![c; LEN]);
    fd
}
/// A memfd full of `c`; with `seal` nobody may map it writable any more (F_SEAL_FUTURE_WRITE).
fn memfd(c: u8, seal: bool) -> i32 {
    extern "C" { fn memfd_create(name: *const std::ffi::c_char, fl: u32) -> i32; }
    let fd = unsafe { memfd_create(c"fpos".as_ptr(), 2) };
    assert!(fd >= 0, "memfd_create: errno {}", errno());
    write_all(fd, &vec![c; LEN]);
    if seal { assert!(unsafe { fcntl(fd, 1033, 0x10) } == 0, "F_ADD_SEALS: errno {}", errno()); }
    fd
}

/// One thread maps `fd` readable, another asks for `then` on the same address all the time: always `EACCES`, from the
/// first moment the mapping is there.
fn bar(o: &mut Out, what: String, fd: i32, fl: i32, then: i32) {
    const N: u64 = 20_000;
    let map = |hint: *mut u8| unsafe { mmap(hint, LEN, R, fl, fd, 0) };
    let (addr, end, given, seen) = (AtomicU64::new(1), AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0));
    let mut moved = 0;
    let mut rnd = Rounds::new(N);
    std::thread::scope(|s| {
        s.spawn(|| {
            addr.store(0, SeqCst);
            while addr.load(SeqCst) == 0 { std::hint::spin_loop(); }
            let at = addr.load(SeqCst) as *mut u8;
            while end.load(SeqCst) == 0 {
                if unsafe { mprotect(at, LEN, then) } == 0 { given.fetch_add(1, SeqCst); } else if errno() == EACCES { seen.fetch_add(1, SeqCst); }
            }
        });
        // Every mapping asks for this address: the stack of an earlier thread can go late and leave a hole that the kernel would prefer.
        while addr.load(SeqCst) == 1 { std::hint::spin_loop(); }
        let at = map(std::ptr::null_mut());
        assert!(at as isize != -1, "mmap: errno {}", errno());
        unsafe { munmap(at, LEN); }
        addr.store(at as u64, SeqCst);
        for i in &mut rnd {
            let p = map(at);
            if p != at { moved += 1; }
            dup::spin(i % 64 * 20);
            unsafe { munmap(p, LEN); }
        }
        end.store(1, SeqCst);
    });
    let (given, seen, n) = (given.into_inner(), seen.into_inner(), rnd.i);
    o.say(given == 0 && moved < n / 2 && seen > n / 100, &what, "threads", format!("{n} mappings, mprotect refused {seen} times, granted {given} times, {moved} at another address"));
}

/// A file on a noexec mount cannot be mapped executable, however long its path is, without a name, and in a mount namespace.
fn noexec(o: &mut Out, dir: &str) {
    let refused = |nx: &str| -> Result<String, i32> {
        let c = CString::new(nx).unwrap();
        std::fs::create_dir_all(nx).map_err(|e| e.raw_os_error().unwrap_or(-1))?;
        if unsafe { mount(c"none".as_ptr(), c.as_ptr(), c"tmpfs".as_ptr(), 8, std::ptr::null()) } != 0 { return Err(errno()); }
        let p = format!("{nx}/a");
        let f = file(&p, b'A');
        let ex = || {
            let m = unsafe { mmap(std::ptr::null_mut(), LEN, R | X, PRIVATE, f, 0) };
            if m as isize == -1 { errno() } else { unsafe { munmap(m, LEN); } 0 }
        };
        let named = ex();
        let _ = std::fs::remove_file(&p);
        let s = format!("{named} {}", ex());
        unsafe { close(f); umount2(c.as_ptr(), 0); }
        Ok(s)
    };
    let top = format!("{dir}/fpos-nx");
    let long = format!("{top}/{}/{}", "a".repeat(120), "b".repeat(120));
    let want = format!("{EPERM} {EPERM}");
    for (name, ns) in [("a short mount point", false), ("a long mount point", false), ("a short one in a mount namespace", true), ("a long one in a mount namespace", true)] {
        let at = if name.contains("long") { &long } else { &top };
        let mut fds = [0i32; 2];
        unsafe { pipe(fds.as_mut_ptr()); }
        // In a child: it leaves its mount namespace.
        let k = unsafe { fork() };
        if k == 0 {
            const CLONE_NEWNS: i32 = 0x20000;
            let s = if ns && (unsafe { unshare(CLONE_NEWNS) } != 0 || unsafe { mount(c"none".as_ptr(), c"/".as_ptr(), std::ptr::null(), 0x4_4000, std::ptr::null()) } != 0) { format!("no {}", errno()) }
                    else { match refused(at) { Ok(s) => s, Err(e) => format!("no {e}") } };
            unsafe { write(fds[1], s.as_ptr(), s.len()); _exit(0); }
        }
        let mut b = [0u8; 64];
        let n = unsafe { close(fds[1]); let n = read(fds[0], b.as_mut_ptr(), 64); close(fds[0]); waitpid(k, std::ptr::null_mut(), 0); n.max(0) as usize };
        let s = String::from_utf8_lossy(&b[..n]).into_owned();
        if s == format!("no {EPERM}") { println!("{dir} mapswap noexec, {name}: INFO not root, not run"); continue; }
        o.say(s == want, &format!("{dir} mapswap noexec, {name}"), "threads", format!("mmap with PROT_EXEC, and without a name: {s:?}, expected {want:?}"));
    }
    let _ = std::fs::remove_dir_all(&top);
}

pub fn swaps(o: &mut Out, dir: &str) {
    let (pa, pb) = (format!("{dir}/fpos-a"), format!("{dir}/fpos-b"));
    let (a, b) = (file(&pa, b'A'), file(&pb, b'B'));
    let (ro_a, ro_b) = (opn(&pa, O_RDONLY), opn(&pb, O_RDONLY));
    let (ok_a, ok_b, no) = (Got::Map(b'A', 0), Got::Map(b'B', 0), Got::Err(EACCES));
    let w = |t: &str| format!("{dir} mapswap {t}");
    swap(o, w("two files"), a, b, [a, b], R | W, SHARED, 0, [ok_a, ok_b]);
    swap(o, w("read-only, then writable"), ro_a, b, [a, b], R | W, SHARED, 0, [no, ok_b]);
    swap(o, w("writable, then read-only"), a, ro_b, [a, b], R | W, SHARED, 0, [ok_a, no]);
    swap(o, w("mprotect, read-only, then writable"), ro_a, b, [a, b], R, SHARED, R | W, [Got::Map(b'A', EACCES), ok_b]);
    swap(o, w("mprotect, writable, then read-only"), a, ro_b, [a, b], R, SHARED, R | W, [ok_a, Got::Map(b'B', EACCES)]);
    bar(o, w("mprotect at once, read-only"), ro_a, SHARED, R | W);
    // the other file is of another kind: a memfd is a tmpfs file
    let (ma, mb) = (memfd(b'A', false), memfd(b'B', false));
    swap(o, w("memfd, then file"), ma, b, [ma, b], R | W, SHARED, 0, [ok_a, ok_b]);
    swap(o, w("file, then memfd"), a, mb, [a, mb], R | W, SHARED, 0, [ok_a, ok_b]);
    let (sa, sb) = (memfd(b'A', true), memfd(b'B', true));
    swap(o, w("memfd, then sealed"), ma, sb, [ma, sb], R | W, SHARED, 0, [ok_a, Got::Err(EPERM)]);
    swap(o, w("sealed, then memfd"), sa, mb, [sa, mb], R | W, SHARED, 0, [Got::Err(EPERM), ok_b]);
    swap(o, w("mprotect, sealed, then memfd"), sa, mb, [sa, mb], R, SHARED, R | W, [Got::Map(b'A', EACCES), ok_b]);
    bar(o, w("mprotect at once, sealed"), sa, SHARED, R | W);
    // a file system mounted noexec
    let nx = format!("{dir}/fpos-nx");
    let _ = std::fs::create_dir(&nx);
    let c = CString::new(nx.as_str()).unwrap();
    if unsafe { mount(c"none".as_ptr(), c.as_ptr(), c"tmpfs".as_ptr(), 8, std::ptr::null()) } == 0 {
        let (na, nb) = (file(&format!("{nx}/a"), b'A'), file(&format!("{nx}/b"), b'B'));
        swap(o, w("exec, then noexec"), ma, nb, [ma, nb], R | X, PRIVATE, 0, [ok_a, Got::Err(EPERM)]);
        swap(o, w("mprotect, noexec, then exec"), na, mb, [na, mb], R, PRIVATE, R | X, [Got::Map(b'A', EACCES), ok_b]);
        for fl in [SHARED, PRIVATE] { bar(o, w(&format!("mprotect at once, noexec, flags {fl}")), na, fl, R | X); }
        unsafe { close(na); close(nb); umount2(c.as_ptr(), 0); }
    } else {
        let e = errno();
        if e == EPERM { println!("{dir} mapswap noexec: INFO not root, not run"); } else { o.say(false, &w("noexec"), "threads", format!("mount: errno {e}")); }
    }
    let _ = std::fs::remove_dir(&nx);
    noexec(o, dir);
    for f in [a, b, ro_a, ro_b, ma, mb, sa, sb] { unsafe { close(f); } }
    let _ = (std::fs::remove_file(&pa), std::fs::remove_file(&pb));
}

/// What mmap says to a descriptor that was not opened for what the mapping would do.
pub fn access(o: &mut Out, dir: &str) {
    let p = format!("{dir}/fpos-a");
    let k = file(&p, b'A');
    let (m, m2) = (memfd(b'A', true), memfd(b'A', false));
    let (ok, no, late) = (Got::Map(b'A', 0), Got::Err(EACCES), Got::Map(b'A', EACCES));
    let bad_fd = Got::Err(EBADF);
    for (fl, name) in [(O_RDONLY, "rdonly"), (O_WRONLY, "wronly"), (O_RDWR, "rdwr"), (O_PATH, "path"), (-1, "sealed memfd"),
                       (-2, "memfd reopened rdonly"), (-3, "memfd reopened wronly"), (-4, "memfd reopened rdwr")] {
        let again = match fl { -2 => O_RDONLY, -3 => O_WRONLY, -4 => O_RDWR, _ => -1 };
        let fd = if again >= 0 { super::seal::reopen(m2, again) } else if fl < 0 { m } else { opn(&p, fl) };
        let col = match fl { O_RDONLY | -2 => 0, O_WRONLY | -3 => 1, O_RDWR | -4 => 2, O_PATH => 3, _ => 4 };
        let mut bad = Vec::new();
        for (prot, map, then, want) in [
            (R, SHARED, 0, [ok, no, ok, bad_fd, ok]),
            (R, PRIVATE, 0, [ok, no, ok, bad_fd, ok]),
            (R | W, PRIVATE, 0, [ok, no, ok, bad_fd, ok]),
            (R | W, SHARED, 0, [no, no, ok, bad_fd, Got::Err(EPERM)]),
            (W, SHARED, 0, [no, no, ok, bad_fd, Got::Err(EPERM)]),
            (R, SHARED, R | W, [late, no, ok, bad_fd, late]),
            (R, PRIVATE, R | W, [ok, no, ok, bad_fd, ok]),
        ] {
            let g = once(fd, prot, map, then, &[if again >= 0 { m2 } else if fl < 0 { m } else { k }, k], b'm');
            if g != want[col] { bad.push(format!("prot {prot} flags {map} then {then}: {g:?} instead of {:?}", want[col])); }
        }
        if fd != m { unsafe { close(fd); } }
        o.say(bad.is_empty(), &format!("{dir} mapaccess {name}"), "threads", bad.join(", "));
    }
    unsafe { close(k); close(m); close(m2); }
    let _ = std::fs::remove_file(&p);
    path_handles(o, dir);
}

/// A descriptor opened with O_PATH only names its file: mmap says EBADF whatever the file is, and before it looks at the
/// length. Devices that are not there are passed over; /dev/zero always is.
fn path_handles(o: &mut Out, dir: &str) {
    let zero = opn("/dev/zero", O_RDWR);
    let again = format!("/proc/self/fd/{zero}");
    let mut bad = Vec::new();
    for p in ["/dev/zero", &again, "/dev/null", "/dev/fb0", "/dev/dri/card0", "/dev/dri/renderD128", "/dev/video0", "/dev/snd/controlC0", dir] {
        let c = std::ffi::CString::new(p).unwrap();
        let fd = unsafe { open(c.as_ptr(), O_PATH, 0) };
        if fd < 0 {
            if errno() != ENOENT || p == "/dev/zero" || p == again { bad.push(format!("open {p}: errno {}", errno())); }
            continue;
        }
        for (len, prot, fl) in [(LEN, R, SHARED), (LEN, R, PRIVATE), (LEN, R | W, SHARED), (LEN, R | W, PRIVATE), (0, R, SHARED)] {
            let a = unsafe { mmap(std::ptr::null_mut(), len, prot, fl, fd, 0) };
            let e = if a as isize == -1 { errno() } else { unsafe { munmap(a, len); } 0 };
            if e != EBADF { bad.push(format!("{p} len {len} prot {prot} flags {fl}: errno {e} instead of {EBADF}")); }
        }
        unsafe { close(fd); }
    }
    unsafe { close(zero); }
    o.say(bad.is_empty(), &format!("{dir} mapaccess path handles"), "threads", bad.join(", "));
}

/// pipe() fails more often than there are pipes in the system, then one more must work.
pub fn pipe_fail(o: &mut Out) {
    const N: usize = 140_000;
    const NOFILE: i32 = 7;
    let mut old = [0u64; 2];
    assert!(unsafe { getrlimit(NOFILE, &mut old) } == 0, "getrlimit: errno {}", errno());
    let ro = unsafe { mmap(std::ptr::null_mut(), 4096, R, PRIVATE | 0x20, -1, 0) };
    assert!(ro as isize != -1, "mmap: errno {}", errno());
    for (what, spare, to, want) in [("no number free", 0, 0usize, EMFILE), ("one number free", 1, 0, EMFILE), ("bad address", 9, 8, EFAULT), ("read-only address", 9, ro as usize, EFAULT)] {
        let lim = [256, old[1]];
        assert!(unsafe { setrlimit(NOFILE, &lim) } == 0, "setrlimit: errno {}", errno());
        let mut fill = Vec::new();
        loop { let f = unsafe { dup(1) }; if f < 0 { break; } fill.push(f); }
        for _ in 0..spare { unsafe { close(fill.pop().unwrap()); } }
        let (mut other, mut at) = (0, 0);
        for i in 0..N {
            let mut p = [-1i32; 2];
            let r = unsafe { pipe(if to == 0 { p.as_mut_ptr() } else { to as *mut i32 }) };
            let e = if r == 0 { 0 } else { errno() };
            if e != want { other = e.max(1); at = i; if r == 0 && to == 0 { unsafe { close(p[0]); close(p[1]); } } break; }
        }
        // every number that was free still is
        let mut got = Vec::new();
        loop { let f = unsafe { dup(1) }; if f < 0 { break; } got.push(f); }
        let free = got.len();
        for f in got.into_iter().chain(fill) { unsafe { close(f); } }
        assert!(unsafe { setrlimit(NOFILE, &old) } == 0, "setrlimit: errno {}", errno());
        let (mut p, mut b) = ([-1i32; 2], [0u8; 4]);
        let works = unsafe { pipe(p.as_mut_ptr()) == 0 && write(p[1], b"PIPE".as_ptr(), 4) == 4 && read(p[0], b.as_mut_ptr(), 4) == 4 } && &b == b"PIPE";
        let e = if works { 0 } else { errno() };
        unsafe { if p[0] >= 0 { close(p[0]); close(p[1]); } }
        let mut m = format!("{free} of {spare} numbers free after the failing calls, then a pipe {}", if works { "works".into() } else { format!("fails, errno {e}") });
        if other != 0 { m += &format!("; call {at} of {N} gave errno {other}{} instead of {want}", if other == ENFILE { " (no pipe left)" } else { "" }); }
        o.say(works && other == 0 && free == spare, &format!("pipefail {what}"), "threads", m);
    }
    unsafe { munmap(ro, 4096); }
}

extern "C" { fn fallocate(fd: i32, mode: i32, off: i64, len: i64) -> i32; fn kill(pid: i32, sig: i32) -> i32; }
const PG: usize = 4096;

/// Pages of the mapping `p` that differ from the file, and how many of the file's are zero.
fn differ(fd: i32, p: *const u8, pages: usize) -> (usize, usize) {
    let (mut stale, mut zero, mut b) = (0, 0, vec![0u8; PG]);
    for i in 0..pages {
        assert!(unsafe { pread(fd, b.as_mut_ptr(), PG, (i * PG) as i64) } == PG as isize, "pread: errno {}", errno());
        if b != unsafe { std::slice::from_raw_parts(p.add(i * PG), PG) } { stale += 1; }
        if b.iter().all(|&c| c == 0) { zero += 1; }
    }
    (stale, zero)
}
fn map_all(fd: i32, pages: usize, fl: i32) -> *mut u8 {
    let p = unsafe { mmap(std::ptr::null_mut(), pages * PG, R | W, fl, fd, 0) };
    assert!(p as isize != -1, "mmap: errno {}", errno());
    p
}

/// Punch pages 1.5 to 6 out of 8 (or zero them, or cut the file at 1.5 and make it long again) under a shared and a
/// private mapping.
pub fn punch(o: &mut Out, dir: &str) {
    let p = format!("{dir}/fpos-a");
    for (mode, name) in [(3, "punch"), (0x11, "zero"), (-1, "truncate")] {
        let what = format!("{dir} punchmap {name}");
        let fd = opn(&p, O_RDWR | O_CREAT | O_TRUNC);
        write_all(fd, &vec![b'A'; 8 * PG]);
        let (s, c) = (map_all(fd, 8, SHARED), map_all(fd, 8, PRIVATE));
        for i in 0..8 { unsafe { s.add(i * PG).write_volatile(b'S'); c.add(i * PG + 9).read_volatile(); } }
        // A small private mapping of a tmpfs file may be a copy made at mmap (POSIX leaves it open): then it stays as it was.
        let follows = unsafe { c.add(4 * PG).read_volatile() == b'S' };
        unsafe { c.add(3 * PG).write_volatile(b'P'); c.add(7 * PG).write_volatile(b'P'); }
        let cut = mode < 0;
        let r = unsafe { if cut { ftruncate(fd, PG as i64 * 3 / 2) | ftruncate(fd, 8 * PG as i64) } else { fallocate(fd, mode, PG as i64 * 3 / 2, PG as i64 * 9 / 2) } };
        if r != 0 {
            println!("{what}: INFO not here, errno {}", errno());
        } else {
            let (stale, zero) = differ(fd, s, 8);
            let want = if cut { 6 } else { 4 };
            // truncating also takes the private pages behind the end, written or not
            let own = unsafe { if cut && follows { c.add(3 * PG).read_volatile() == 0 && c.add(7 * PG).read_volatile() == 0 } else { c.add(3 * PG).read_volatile() == b'P' && c.add(3 * PG + 1).read_volatile() == b'A' && c.add(7 * PG).read_volatile() == b'P' } };
            let clean = unsafe { c.add(4 * PG).read_volatile() == if follows { 0 } else { b'A' } };
            o.say(stale == 0 && zero == want && own && clean, &what, "threads", format!("{stale} stale pages in the shared mapping, {zero} of {want} pages zero, written private pages {}, an unwritten one ({}) {}", if own { "right" } else { "WRONG" }, if follows { "of the file" } else { "a copy" }, if clean { "right" } else { "STALE" }));
        }
        unsafe { munmap(s, 8 * PG); munmap(c, 8 * PG); close(fd); }
    }
    let _ = std::fs::remove_file(&p);
}

/// A process is killed while it punches out a big file that another one has mapped. Linux does not look for the signal
/// there, so how often the punch ends half way is only told.
pub fn punch_kill(o: &mut Out, dir: &str) {
    const PAGES: usize = 48 << 8; // 48 MiB
    let p = format!("{dir}/fpos-a");
    let (mut part, mut stale, mut lost, mut aim) = (0, 0, 0, 0u64);
    let rounds = 24;
    for i in 0..rounds {
        let fd = opn(&p, O_RDWR | O_CREAT | O_TRUNC);
        for _ in 0..48 { write_all(fd, &vec![b'A'; 1 << 20]); }
        let m = map_all(fd, PAGES, SHARED);
        for i in 0..PAGES { unsafe { m.add(i * PG).write_volatile(b'S'); } }
        let sh = Shared::new(1);
        let t = std::time::Instant::now();
        let c = unsafe { fork() };
        assert!(c >= 0, "fork: errno {}", errno());
        if c == 0 { sh.ctl(0).store(1, SeqCst); let r = unsafe { fallocate(fd, 3, 0, (PAGES * PG) as i64) }; unsafe { _exit((r != 0) as i32); } }
        while sh.ctl(0).load(SeqCst) == 0 { std::hint::spin_loop(); }
        let t0 = t.elapsed().as_nanos() as u64;
        if i > 0 { dup::spin(aim); unsafe { kill(c, 9); } }
        let mut st = 0;
        assert!(unsafe { waitpid(c, &mut st, 0) } == c, "waitpid: errno {}", errno());
        if i == 0 { aim = (t.elapsed().as_nanos() as u64 - t0) / 2; }
        let (s, zero) = differ(fd, m, PAGES);
        stale += s;
        // what was not punched is still there, with the bytes the mapping wrote
        lost += (0..PAGES).filter(|i| { let b = unsafe { m.add(i * PG).read_volatile() }; b != b'S' && b != 0 }).count();
        if zero != 0 && zero != PAGES { part += 1; }
        if i > 0 { aim = if zero == PAGES { aim * 4 / 5 } else if zero == 0 { aim * 5 / 4 + 1000 } else { aim }; }
        unsafe { munmap(m, PAGES * PG); close(fd); }
    }
    let _ = std::fs::remove_file(&p);
    o.say(stale == 0 && lost == 0, &format!("{dir} punchmap killed"), "procs", format!("{rounds} rounds, {part} ended half way: {stale} stale pages, {lost} lost stores"));
}

/// ns to map and unmap two pages of a file shared and writable, untouched and touched once, and for pipe with both closes.
pub fn bench(p: &str, name: &str, line: &mut String) {
    let fd = opn(p, O_RDWR);
    let m = memfd(1, false);
    let mut best = [f64::MAX; 5];
    for _ in 0..200 {
        for (i, (f, touch)) in [(fd, false), (fd, true), (m, false), (m, true)].into_iter().enumerate() {
            let t = std::time::Instant::now();
            for _ in 0..256 {
                let p = unsafe { mmap(std::ptr::null_mut(), LEN, R | W, SHARED, f, 0) };
                assert!(p as isize != -1, "mmap: errno {}", errno());
                unsafe { if touch { p.write_volatile(1); } munmap(p, LEN); }
            }
            best[i] = best[i].min(t.elapsed().as_nanos() as f64 / 256.0);
        }
        let t = std::time::Instant::now();
        for _ in 0..256 { let mut p = [0i32; 2]; unsafe { pipe(p.as_mut_ptr()); close(p[0]); close(p[1]); } }
        best[4] = best[4].min(t.elapsed().as_nanos() as f64 / 256.0);
    }
    unsafe { close(fd); close(m); }
    for (w, b) in ["mapfile", "mapfiletouch", "mapmemfd", "mapmemfdtouch", "newpipe"].iter().zip(best) { *line += &format!(" {name}_{w}={b:.1}"); }
}

/// One thread reads a file into (or writes it from) a shared mapping of a memfd while another takes the mapping away. The
/// call ends with what it moved or EFAULT, and the file can be used on.
pub fn buffer_goes(o: &mut Out, dir: &str, wr: bool) {
    const SIZE: usize = 1 << 20;
    const N: u64 = 400;
    let p = format!("{dir}/fpos-a");
    let fd = opn(&p, O_RDWR | O_CREAT | O_TRUNC);
    write_all(fd, &vec![b'A'; SIZE]);
    let (t, at, ret) = (Turn::new(), AtomicU64::new(0), AtomicU64::new(0));
    let (mut n, mut part, mut odd, mut aim) = (0u64, 0, 0, 0u64);
    std::thread::scope(|s| {
        s.spawn(|| t.serve(N, || {
            let m = at.load(SeqCst) as *mut u8;
            let r = unsafe { if wr { pwrite(fd, m, SIZE, 0) } else { pread(fd, m, SIZE, 0) } };
            ret.store(if r < 0 { -(errno() as i64) } else { r as i64 } as u64, SeqCst);
        }));
        let since = std::time::Instant::now();
        for i in 1..=N {
            if since.elapsed().as_secs() < 4 {
                let f = memfd(b'A', false);
                assert!(unsafe { ftruncate(f, SIZE as i64) } == 0, "ftruncate: errno {}", errno());
                let m = unsafe { mmap(std::ptr::null_mut(), SIZE, R | W, SHARED, f, 0) };
                assert!(m as isize != -1, "mmap: errno {}", errno());
                unsafe { m.write_bytes(b'A', SIZE); }
                at.store(m as u64, SeqCst);
                let t0 = std::time::Instant::now();
                t.start(i);
                if i <= 3 { t.wait(i); aim = t0.elapsed().as_nanos() as u64; } else { dup::spin(aim * (i % 20) / 20); }
                // Nothing else may get the address while the call still uses it.
                assert!(unsafe { mmap(m, SIZE, 0, PRIVATE | 0x20 | 0x10, -1, 0) } == m, "mmap: errno {}", errno());
                t.wait(i);
                let r = ret.load(SeqCst) as i64;
                if r != SIZE as i64 { part += 1; if r != -(EFAULT as i64) && !(0..SIZE as i64).contains(&r) { odd += 1; } }
                unsafe { munmap(m, SIZE); close(f); }
                n = i;
            } else { at.store(0, SeqCst); t.start(i); t.wait(i); } // too slow: the remaining calls fail at once
        }
    });
    let whole = slurp(&p) == vec![b'A'; SIZE];
    unsafe { close(fd); }
    let _ = std::fs::remove_file(&p);
    o.say(odd == 0 && whole && part > 0, &format!("{dir} bufgone {}", if wr { "write" } else { "read" }), "threads",
          format!("{n} calls, {part} ended early, {odd} with an odd result, the file is {}", if whole { "right" } else { "WRONG" }));
}
