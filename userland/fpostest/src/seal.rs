//! Kernel stores into memory the caller may only read, F_SEAL_WRITE against writable mappings, and a pipe() that cannot
//! hand over its numbers. None of it depends on a directory.
use super::*;
use std::ffi::CString;

extern "C" {
    fn memfd_create(name: *const std::ffi::c_char, fl: u32) -> i32;
    fn waitid(ty: i32, id: u32, info: *mut u8, fl: i32) -> i32;
    fn socketpair(d: i32, ty: i32, p: i32, sv: *mut i32) -> i32;
    fn mremap(old: *mut u8, len: usize, new: usize, fl: i32, ...) -> *mut u8;
}
#[cfg(target_arch = "x86_64")]
mod nr { pub const WAIT4: i64 = 61; pub const TIMER_CREATE: i64 = 222; pub const TIMER_GETTIME: i64 = 224; pub const GETITIMER: i64 = 36; pub const CLOCK_GETTIME: i64 = 228; pub const MINCORE: i64 = 27; pub const CLONE: i64 = 56; pub const SET_TID_ADDRESS: i64 = 218; pub const GETRANDOM: i64 = 318; }
#[cfg(target_arch = "aarch64")]
mod nr { pub const WAIT4: i64 = 260; pub const TIMER_CREATE: i64 = 107; pub const TIMER_GETTIME: i64 = 108; pub const GETITIMER: i64 = 102; pub const CLOCK_GETTIME: i64 = 113; pub const MINCORE: i64 = 232; pub const CLONE: i64 = 220; pub const SET_TID_ADDRESS: i64 = 96; pub const GETRANDOM: i64 = 278; }

const R: i32 = 1;
const RW: i32 = 3;
const SHARED: i32 = 1;
const PRIVATE: i32 = 2;
const PG: usize = 4096;
const EPERM: i32 = 1;
const EBADF: i32 = 9;
const EFAULT: i32 = 14;
const EBUSY: i32 = 16;
const ADD_SEALS: i32 = 1033;
const GET_SEALS: i32 = 1034;
const WRITE: i32 = 8;
const FUTURE: i32 = 16;

pub fn memfd(fill: &[u8]) -> i32 {
    let fd = unsafe { memfd_create(c"fpos-seal".as_ptr(), 2) };
    assert!(fd >= 0, "memfd_create: errno {}", errno());
    write_all(fd, fill);
    fd
}
/// The same memfd by a new open.
pub fn reopen(fd: i32, fl: i32) -> i32 {
    let p = CString::new(format!("/proc/self/fd/{fd}")).unwrap();
    let r = unsafe { open(p.as_ptr(), fl, 0) };
    assert!(r >= 0, "open {p:?}: errno {}", errno());
    r
}
fn map(fd: i32, prot: i32, fl: i32) -> Result<*mut u8, i32> {
    let p = unsafe { mmap(std::ptr::null_mut(), 2 * PG, prot, fl, fd, 0) };
    if p as isize == -1 { Err(errno()) } else { Ok(p) }
}
fn child(code: i32) -> i32 {
    let c = unsafe { fork() };
    assert!(c >= 0, "fork: errno {}", errno());
    if c == 0 { unsafe { _exit(code) } }
    c
}
fn err(r: i64) -> i32 { if r < 0 { errno() } else { 0 } }

/// System calls that store into memory of the caller. The first page is zeros (so that it is a valid flock), the second 0xFF.
pub fn stores(o: &mut Out) {
    let mut init = vec![0u8; 2 * PG];
    init[PG..].fill(0xFF);
    let (sealed, plain) = (memfd(&init), memfd(&init));
    assert!(unsafe { fcntl(sealed, ADD_SEALS, FUTURE) } == 0, "F_ADD_SEALS: errno {}", errno());
    let ro = reopen(plain, O_RDONLY);
    let path = "/tmp/fpos-kstore";
    let f = opn(path, O_RDWR | O_CREAT | O_TRUNC);
    write_all(f, &init);
    let fro = opn(path, O_RDONLY);
    let mut timer = 0i32;
    assert!(unsafe { syscall(nr::TIMER_CREATE, 1i64, 0usize, &mut timer as *mut i32) } == 0, "timer_create: errno {}", errno());
    for (name, fd, prot, fl) in [("sealed memfd", sealed, R, SHARED), ("memfd reopened read-only", ro, R, SHARED), ("memfd, mapped to read", plain, R, SHARED),
                                 ("read-only file", fro, R, SHARED), ("read-only file, private", fro, R, PRIVATE), ("anonymous, read-only", -1, R, PRIVATE | 0x20),
                                 ("writable memfd", plain, RW, SHARED), ("writable private", fro, RW, PRIVATE)] {
        let p = map(fd, prot, fl).unwrap_or_else(|e| panic!("{name}: mmap errno {e}"));
        let base: Vec<u8> = unsafe { std::slice::from_raw_parts(p, 2 * PG) }.to_vec(); // every page is there
        let last = unsafe { p.add(PG) };
        let mut pi = [0i32; 2];
        assert!(unsafe { pipe(pi.as_mut_ptr()) } == 0, "pipe: errno {}", errno());
        write_all(pi[1], &[7u8; 64]);
        let mut bad = Vec::new();
        for what in ["wait4", "waitid", "timer_create", "timer_gettime", "F_GETLK", "getitimer", "read", "clock_gettime", "mincore", "getrandom", "socketpair",
                     "parent_settid", "child_settid", "clear_child_tid"] {
            let e = unsafe { match what {
                "wait4" => { let c = child(3); err(syscall(nr::WAIT4, c as i64, p, 0i64, 0usize)) }
                "waitid" => { let c = child(3); err(waitid(1, c as u32, p, 4) as i64) }
                "timer_create" => err(syscall(nr::TIMER_CREATE, 1i64, 0usize, p)),
                "timer_gettime" => err(syscall(nr::TIMER_GETTIME, timer as i64, last)),
                "F_GETLK" => err(fcntl(f, 5, p) as i64),
                "getitimer" => err(syscall(nr::GETITIMER, 1i64, last)),
                "read" => err(read(pi[0], p, 1) as i64),
                "clock_gettime" => err(syscall(nr::CLOCK_GETTIME, 1i64, p)),
                "mincore" => err(syscall(nr::MINCORE, p, PG, last)),
                "getrandom" => err(syscall(nr::GETRANDOM, p, 32usize, 0i64)),
                "socketpair" => err(socketpair(1, 1, 0, p as *mut i32) as i64),
                // these say nothing: Linux ignores the error
                "parent_settid" | "child_settid" => {
                    let (fl, a, b) = if what == "parent_settid" { (0x0010_0000i64, p as usize, 0) } else { (0x0100_0000i64, 0, p as usize) };
                    #[cfg(target_arch = "x86_64")]
                    let c = syscall(nr::CLONE, fl | 17, 0usize, a, b, 0usize);
                    #[cfg(target_arch = "aarch64")]
                    let c = syscall(nr::CLONE, fl | 17, 0usize, a, 0usize, b);
                    if c == 0 { _exit(0); }
                    assert!(c > 0, "clone: errno {}", errno());
                    waitpid(c as i32, std::ptr::null_mut(), 0);
                    EFAULT
                }
                _ => {
                    let c = fork();
                    if c == 0 { syscall(nr::SET_TID_ADDRESS, last); _exit(0); }
                    waitpid(c, std::ptr::null_mut(), 0);
                    EFAULT
                }
            } };
            let now = unsafe { std::slice::from_raw_parts(p, 2 * PG) };
            let changed = now != &base[..];
            if prot == R {
                if e != EFAULT || changed { bad.push(format!("{what}: errno {e}{}", if changed { ", MEMORY CHANGED" } else { "" })); }
                if changed { // undo it, so that the next one is judged by itself
                    let w = if fd == sealed || fd < 0 { None } else { Some(if fd == fro { f } else { plain }) };
                    if let Some(w) = w { assert!(unsafe { pwrite(w, base.as_ptr(), 2 * PG, 0) } == 2 * PG as isize); }
                    if unsafe { std::slice::from_raw_parts(p, 2 * PG) } != &base[..] { bad.push("(the rest not looked at)".into()); break; }
                }
            } else {
                if e != 0 && e != EFAULT || (e == EFAULT && !what.ends_with("tid")) { bad.push(format!("{what}: errno {e}")); }
                unsafe { std::ptr::copy_nonoverlapping(base.as_ptr(), p, 2 * PG); }
            }
        }
        unsafe { munmap(p, 2 * PG); close(pi[0]); close(pi[1]); }
        o.say(bad.is_empty(), &format!("kstore {name}"), "single", if bad.is_empty() { if prot == R { "EFAULT each time, memory as it was".into() } else { "all store".into() } } else { bad.join("; ") });
    }
    own_store(o, fro);
    unsafe { for x in [sealed, plain, ro, f, fro] { close(x); } }
    let _ = std::fs::remove_file(path);
}

/// The program's own store into memory it may only read is a SIGSEGV, also when a fork shares the page.
fn own_store(o: &mut Out, fro: i32) {
    extern "C" { fn mprotect(p: *mut u8, len: usize, prot: i32) -> i32; }
    for (name, fd) in [("anonymous", -1), ("private file", fro)] {
        let p = if fd < 0 { map(-1, RW, PRIVATE | 0x20) } else { map(fd, R, PRIVATE) }.unwrap();
        if fd < 0 { unsafe { p.write_bytes(5, 2 * PG); assert!(mprotect(p, 2 * PG, R) == 0, "mprotect: errno {}", errno()); } }
        let _ = unsafe { p.read_volatile() };
        let c = unsafe { fork() };
        if c == 0 { unsafe { p.write_volatile(9); _exit(0); } }
        let (t, mut st, mut hung) = (std::time::Instant::now(), 0, false);
        while unsafe { waitpid(c, &mut st, 1) } == 0 {
            if t.elapsed().as_secs() >= 10 { hung = true; unsafe { kill(c, 9); waitpid(c, &mut st, 0); } break; }
            std::thread::yield_now();
        }
        unsafe { munmap(p, 2 * PG); }
        o.say(!hung && st & 0x7f == 11, &format!("kstore own store, {name}, after a fork"), "procs", if hung { "neither done nor killed after 10 s".into() } else { format!("wait status {st:#x}") });
    }
}

/// F_SEAL_WRITE with mappings around.
pub fn seals(o: &mut Out) {
    let fill = vec![b'A'; 2 * PG];
    let add = |fd: i32, s: i32| err(unsafe { fcntl(fd, ADD_SEALS, s) } as i64);
    let get = |fd: i32| unsafe { fcntl(fd, GET_SEALS, 0) };
    let mut one = |what: &str, bad: Vec<String>| o.say(bad.is_empty(), &format!("sealwrite {what}"), "single", if bad.is_empty() { "right".into() } else { bad.join("; ") });
    // what is mapped, and what F_SEAL_WRITE says to it
    for (what, open, prot, fl, want) in [("writable", O_RDWR, RW, SHARED, EBUSY), ("to read, by a writable descriptor", O_RDWR, R, SHARED, EBUSY),
                                         ("by a read-only descriptor", O_RDONLY, R, SHARED, 0), ("private", O_RDWR, RW, PRIVATE, 0)] {
        for how in ["", ", untouched", ", in another process", ", a part of it", ", moved"] {
            let fd = memfd(&fill);
            let m = reopen(fd, open);
            let mut bad = Vec::new();
            let mut p = map(m, prot, fl).unwrap();
            if how != ", untouched" { unsafe { p.read_volatile(); } }
            unsafe { close(m); }
            let mut kid = 0;
            let mut len = 2 * PG;
            match how {
                ", in another process" => {
                    let mut pi = [0i32; 2];
                    unsafe { pipe(pi.as_mut_ptr()); }
                    kid = unsafe { fork() };
                    if kid == 0 { unsafe { close(pi[1]); let mut b = [0u8]; read(pi[0], b.as_mut_ptr(), 1); _exit(0); } }
                    unsafe { close(pi[0]); munmap(p, len); }
                    len = pi[1] as usize; // closed below: the child ends
                }
                ", a part of it" => { unsafe { munmap(p, PG); } p = unsafe { p.add(PG) }; len = PG; }
                ", moved" => { let q = unsafe { mmap(std::ptr::null_mut(), 2 * PG, 0, PRIVATE | 0x20, -1, 0) }; p = unsafe { mremap(p, 2 * PG, 2 * PG, 3, q) }; assert!(p == q, "mremap: errno {}", errno()); }
                _ => {}
            }
            let e = add(fd, WRITE);
            if e != want { bad.push(format!("errno {e} instead of {want}")); }
            if want != 0 && e == want {
                if get(fd) != 0 { bad.push(format!("refused, but the seals are {:#x}", get(fd))); }
                if unsafe { pwrite(fd, b"B".as_ptr(), 1, 1) } != 1 { bad.push(format!("refused, but a write fails, errno {}", errno())); }
            }
            unsafe { if kid > 0 { close(len as i32); waitpid(kid, std::ptr::null_mut(), 0); } else { munmap(p, len); } }
            let e = add(fd, WRITE);
            if e != 0 { bad.push(format!("errno {e} after the mapping went")); }
            if unsafe { pwrite(fd, b"C".as_ptr(), 1, 1) } != -1 || errno() != EPERM { bad.push("a write after the seal".into()); }
            if map(fd, RW, SHARED) != Err(EPERM) { bad.push("a writable mapping after the seal".into()); }
            one(&format!("{what}{how}"), bad);
            unsafe { close(fd); }
        }
    }
    // F_SEAL_FUTURE_WRITE leaves the mappings there are
    let fd = memfd(&fill);
    let p = map(fd, RW, SHARED).unwrap();
    let mut bad = Vec::new();
    if add(fd, FUTURE) != 0 { bad.push(format!("F_SEAL_FUTURE_WRITE: errno {}", errno())); }
    unsafe { p.write_volatile(b'M'); }
    let mut b = [0u8];
    if unsafe { pread(fd, b.as_mut_ptr(), 1, 0) } != 1 || b[0] != b'M' { bad.push("the old mapping's store is not in the file".into()); }
    if map(fd, RW, SHARED) != Err(EPERM) { bad.push("a new writable mapping".into()); }
    let e = add(fd, WRITE);
    if e != EBUSY { bad.push(format!("F_SEAL_WRITE with the old mapping: errno {e}")); }
    unsafe { munmap(p, 2 * PG); }
    let e = add(fd, WRITE);
    if e != 0 { bad.push(format!("F_SEAL_WRITE after it: errno {e}")); }
    one("future write", bad);
    unsafe { close(fd); }
    // what a pool of a Wayland client does: map, then seal the size
    let fd = memfd(&fill);
    let p = map(fd, RW, SHARED).unwrap();
    let mut bad = Vec::new();
    if add(fd, 2 | 4 | 1) != 0 { bad.push(format!("shrink, grow and seal: errno {}", errno())); }
    unsafe { p.write_volatile(b'M'); munmap(p, 2 * PG); }
    if map(fd, RW, SHARED).is_err() { bad.push("no writable mapping after sealing the size".into()); }
    if add(fd, WRITE) != EPERM { bad.push(format!("F_SEAL_WRITE after F_SEAL_SEAL: errno {}", errno())); }
    one("size sealed after mapping", bad);
    let ro = reopen(fd, O_RDONLY);
    unsafe { close(fd); }
    let fd = memfd(&fill);
    let ro2 = reopen(fd, O_RDONLY);
    one("read-only descriptor", if add(ro2, 2) == EPERM && get(fd) == 0 { vec![] } else { vec![format!("the seals are {:#x}", get(fd))] });
    unsafe { close(ro); close(ro2); close(fd); }
    seal_race(o, false);
    seal_race(o, true);
}

/// One thread seals while another maps, stores and unmaps (`forks`: hands its mapping to a child and unmaps). From the
/// moment the seal is there the file never changes.
fn seal_race(o: &mut Out, forks: bool) {
    let n: u64 = if forks { 300 } else { 5000 };
    let (t, fdn) = (Turn::new(), AtomicU32::new(0));
    let (mut hit, mut changed, mut late) = (0, 0, 0);
    let stored = AtomicU64::new(0);
    std::thread::scope(|s| {
        s.spawn(|| t.serve(n, || {
            let fd = fdn.load(SeqCst) as i32;
            let mut i = 0u64;
            loop {
                match map(fd, RW, SHARED) {
                    Err(e) => { assert!(e == EPERM, "mmap: errno {e}"); break; }
                    Ok(p) => unsafe {
                        i += 1;
                        if forks {
                            let c = fork();
                            if c == 0 { for k in 0..200u64 { (p as *mut u64).write_volatile(i << 32 | k); } _exit(0); }
                            munmap(p, 2 * PG);
                            assert!(waitpid(c, std::ptr::null_mut(), 0) == c, "waitpid: errno {}", errno());
                        } else { (p as *mut u64).write_volatile(i); munmap(p, 2 * PG); }
                    }
                }
            }
            stored.store(i, SeqCst);
        }));
        for i in 1..=n {
            let fd = memfd(&vec![0u8; 2 * PG]);
            fdn.store(fd as u32, SeqCst);
            t.start(i);
            dup::spin(i % 97 * 200);
            while unsafe { fcntl(fd, ADD_SEALS, WRITE) } != 0 { assert!(errno() == EBUSY, "F_ADD_SEALS: errno {}", errno()); }
            let word = || { let mut b = [0u8; 8]; assert!(unsafe { pread(fd, b.as_mut_ptr(), 8, 0) } == 8); u64::from_ne_bytes(b) };
            let a = word();
            t.wait(i);
            if word() != a { changed += 1; }
            if stored.load(SeqCst) > 0 { hit += 1; }
            if map(fd, RW, SHARED) != Err(EPERM) { late += 1; }
            unsafe { close(fd); }
        }
    });
    let few = hit * 10 < n;
    o.say(!few && changed == 0 && late == 0, if forks { "sealwrite against fork" } else { "sealwrite against mmap" }, "threads",
          format!("{n} files, {hit} with mappings before the seal{}: {changed} changed after it, {late} mapped writable after it", if few { " (TOO FEW)" } else { "" }));
}

/// pipe() with an address it cannot store to: at no time does a number name one of its ends, and it closes nobody's descriptor.
pub fn pipe_fault(o: &mut Out) {
    const N: u64 = 100_000;
    let ro = unsafe { mmap(std::ptr::null_mut(), PG, R, PRIVATE | 0x20, -1, 0) };
    assert!(ro as isize != -1, "mmap: errno {}", errno());
    unsafe { ro.read_volatile(); }
    let ro = ro as usize;
    let (stop, calls, odd) = (AtomicU32::new(0), AtomicU64::new(0), AtomicU32::new(0));
    let file = memfd(b"F");
    let num = unsafe { dup(file) };
    unsafe { close(num); } // the number pipe() will take
    let (mut seen, mut lost, mut busy) = (0, 0, 0);
    std::thread::scope(|s| {
        s.spawn(|| while stop.load(SeqCst) == 0 {
            if unsafe { pipe(ro as *mut i32) } != -1 || errno() != EFAULT { odd.fetch_add(1, SeqCst); }
            calls.fetch_add(1, SeqCst);
        });
        while calls.load(SeqCst) == 0 { std::hint::spin_loop(); }
        for i in 0..N {
            if unsafe { fcntl(num, 1, 0) } != -1 { seen += 1; } else { assert!(errno() == EBADF, "F_GETFD: errno {}", errno()); }
            if unsafe { dup2(file, num) } != num { assert!(errno() == EBUSY, "dup2: errno {}", errno()); busy += 1; continue; }
            dup::spin(i % 8 * 100);
            if unsafe { fcntl(num, 1, 0) } == -1 { lost += 1; } else { unsafe { close(num); } }
        }
        stop.store(1, SeqCst);
    });
    let c = calls.load(SeqCst);
    o.say(seen == 0 && lost == 0 && odd.load(SeqCst) == 0 && c > N / 100, "pipefault", "threads",
          format!("{c} failing calls, {} without EFAULT, {busy} times the number was reserved: {seen} times an end was seen, {lost} descriptors of another thread closed", odd.load(SeqCst)));
    unsafe { munmap(ro as *mut u8, PG); close(file); }
}

extern "C" fn nothing(_: i32) {}

/// ns of calls the kernel answers with a store into memory that may be written: a signal taken by a handler, timer_gettime,
/// F_GETLK, mincore and a wait4 that finds a child (with its fork).
pub fn bench(p: &str, name: &str, line: &mut String) {
    extern "C" { fn signal(sig: i32, h: extern "C" fn(i32)) -> usize; fn raise(sig: i32) -> i32; }
    let fd = opn(p, O_RDWR);
    let mut timer = 0i32;
    assert!(unsafe { syscall(nr::TIMER_CREATE, 1i64, 0usize, &mut timer as *mut i32) } == 0, "timer_create: errno {}", errno());
    unsafe { signal(10, nothing); }
    let m = map(-1, RW, PRIVATE | 0x20).unwrap();
    for (what, calls, rounds) in [("sig", 256, 100), ("timerget", 256, 100), ("getlk", 256, 100), ("mincore", 256, 100), ("forkwait", 4, 60)] {
        let mut best = f64::MAX;
        for _ in 0..rounds {
            unsafe { m.write_bytes(0, 64); }
            let t = std::time::Instant::now();
            for _ in 0..calls {
                let r = unsafe { match what {
                    "sig" => raise(10) as i64,
                    "timerget" => syscall(nr::TIMER_GETTIME, timer as i64, m),
                    "getlk" => fcntl(fd, 5, m) as i64,
                    "mincore" => syscall(nr::MINCORE, m, PG, m),
                    _ => { let c = child(0); (waitpid(c, m as *mut i32, 0) != c) as i64 }
                } };
                assert!(r == 0, "{what}: errno {}", errno());
                if what == "getlk" { unsafe { m.write_bytes(0, 64); } }
            }
            best = best.min(t.elapsed().as_nanos() as f64 / calls as f64);
        }
        *line += &format!(" {name}_{what}={best:.1}");
    }
    unsafe { munmap(m, 2 * PG); close(fd); }
}
