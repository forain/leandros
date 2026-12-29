//! Kernel stores into memory the caller may only read, F_SEAL_WRITE against writable mappings, and a pipe() that cannot
//! hand over its numbers. None of it depends on a directory.
use super::*;
use std::ffi::CString;

extern "C" {
    fn memfd_create(name: *const std::ffi::c_char, fl: u32) -> i32;
    fn waitid(ty: i32, id: u32, info: *mut u8, fl: i32) -> i32;
    fn socketpair(d: i32, ty: i32, p: i32, sv: *mut i32) -> i32;
    fn getpid() -> i32;
    fn mprotect(addr: *mut u8, len: usize, prot: i32) -> i32;
    fn fsync(fd: i32) -> i32;
    fn ftruncate(fd: i32, len: i64) -> i32;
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
pub const ADD_SEALS: i32 = 1033;
const GET_SEALS: i32 = 1034;
pub const WRITE: i32 = 8;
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
    no_access(o, path);
    unsafe { for x in [sealed, plain, ro, f, fro] { close(x); } }
    let _ = std::fs::remove_file(path);
}

/// A call that reads memory without any access, with the page there and data in it.
fn no_access(o: &mut Out, path: &str) {
    #[cfg(target_arch = "x86_64")]
    const SYS_UTIMENSAT: i64 = 280;
    #[cfg(target_arch = "aarch64")]
    const SYS_UTIMENSAT: i64 = 88;
    let c = CString::new(path).unwrap();
    let p = map(-1, RW, PRIVATE | 0x20).unwrap();
    let set = || err(unsafe { syscall(SYS_UTIMENSAT, -100i64, c.as_ptr(), p, 0i64) }); // utimensat() of musl looks at the times itself
    unsafe { p.write_bytes(0, 2 * PG); }
    let before = set();
    assert!(unsafe { mprotect(p, 2 * PG, 0) } == 0, "mprotect: errno {}", errno());
    let none = set();
    assert!(unsafe { mprotect(p, 2 * PG, R) } == 0, "mprotect: errno {}", errno());
    let after = set();
    unsafe { munmap(p, 2 * PG); }
    o.say((before, none, after) == (0, EFAULT, 0), "kstore utimensat from PROT_NONE", "single", format!("errno {none}, readable: {before} and {after}"));
}

pub const PARENT_SETTID: usize = 0x0010_0000;
pub const CHILD_SETTID: usize = 0x0100_0000;
const CHILD_CLEARTID: usize = 0x0020_0000;

/// clone() of a child that ends at once: with a copy of the memory, or (`vm`) in the caller's own, as a thread is; the
/// caller sleeps until it ended then. The child uses no stack. Its pid, or -errno.
pub unsafe fn clone_exit(vm: bool, fl: usize, ptid: usize, ctid: usize) -> isize {
    let fl = fl | 17 | if vm { 0x4100 } else { 0 };
    let r: isize;
    #[cfg(target_arch = "x86_64")]
    std::arch::asm!("syscall", "test rax, rax", "jnz 2f", "mov eax, 60", "xor edi, edi", "syscall", "2:",
        inlateout("rax") nr::CLONE as isize => r, inlateout("rdi") fl => _, in("rsi") 0usize, in("rdx") ptid, in("r10") ctid, in("r8") 0usize,
        lateout("rcx") _, lateout("r11") _);
    #[cfg(target_arch = "aarch64")]
    std::arch::asm!("svc 0", "cbnz x0, 2f", "mov x8, #93", "svc 0", "2:",
        inlateout("x8") nr::CLONE as usize => _, inlateout("x0") fl => r, in("x1") 0usize, in("x2") ptid, in("x3") 0usize, in("x4") ctid);
    r
}
fn reap(c: isize) -> Result<(), String> {
    if c <= 0 { return Err(format!("clone: errno {}", -c)); }
    let mut st = -1;
    let r = unsafe { waitpid(c as i32, &mut st, 0) };
    if r as isize == c && st == 0 { Ok(()) } else { Err(format!("waitpid {r}, status {st:#x}")) }
}

/// The words that clone() stores the child's number into, and the one that the end of the child sets to 0. Linux says
/// nothing if it cannot store: the child is made all the same.
pub fn tid_words(o: &mut Out, dir: &str) {
    let path = format!("{dir}/fpos-tid");
    let f = opn(&path, O_RDWR | O_CREAT | O_TRUNC);
    let init = vec![0xEEu8; 2 * PG];
    write_all(f, &init);
    let fro = opn(&path, O_RDONLY);
    let file = || { let mut b = vec![0u8; 2 * PG]; assert!(unsafe { pread(f, b.as_mut_ptr(), 2 * PG, 0) } == 2 * PG as isize, "pread: errno {}", errno()); b };
    let word = |p: *const u8| unsafe { (p as *const u32).read_volatile() };
    for vm in [false, true] {
        let how = if vm { "own memory" } else { "copy" };
        for (what, fd, fl) in [("file mapped to read", f, SHARED), ("read-only file", fro, SHARED), ("read-only file, private", fro, PRIVATE)] {
            for touched in [true, false] {
                let p = map(fd, R, fl).unwrap();
                if touched { unsafe { p.read_volatile(); p.add(PG).read_volatile(); } }
                let mut bad = Vec::new();
                for (w, bits) in [("ptid", PARENT_SETTID), ("ctid", CHILD_SETTID), ("ctid, cleared", CHILD_CLEARTID), ("all", PARENT_SETTID | CHILD_SETTID | CHILD_CLEARTID)] {
                    if let Err(e) = reap(unsafe { clone_exit(vm, bits, p as usize + 8, p as usize + PG + 8) }) { bad.push(format!("{w}: {e}")); }
                    if unsafe { std::slice::from_raw_parts(p, 2 * PG) } != &init[..] { bad.push(format!("{w}: MEMORY CHANGED")); }
                    if file() != init { bad.push(format!("{w}: FILE CHANGED")); assert!(unsafe { pwrite(f, init.as_ptr(), 2 * PG, 0) } == 2 * PG as isize); }
                }
                unsafe { munmap(p, 2 * PG); }
                o.say(bad.is_empty(), &format!("tidwords {what}{}", if touched { "" } else { ", untouched" }), how, if bad.is_empty() { "file as it was".into() } else { bad.join("; ") });
            }
        }
        // the last two bytes of the memory that may be written, and what lies behind it
        for behind in ["nothing", "read-only file", "PROT_NONE"] {
            let p = map(-1, RW, PRIVATE | 0x20).unwrap();
            unsafe {
                p.write_bytes(0xEE, 2 * PG);
                let q = p.add(PG);
                match behind {
                    "nothing" => { munmap(q, PG); }
                    "PROT_NONE" => assert!(mprotect(q, PG, 0) == 0, "mprotect: errno {}", errno()),
                    _ => assert!(mmap(q, PG, R, SHARED | 0x10, fro, 0) == q, "mmap: errno {}", errno()),
                }
                let at = p as usize + PG - 2;
                let mut bad = Vec::new();
                for (w, bits) in [("ptid", PARENT_SETTID), ("ctid", CHILD_SETTID), ("ctid, cleared", CHILD_CLEARTID)] {
                    if let Err(e) = reap(clone_exit(vm, bits, at, at)) { bad.push(format!("{w}: {e}")); }
                    if std::slice::from_raw_parts(p, PG) != &init[..PG] { bad.push(format!("{w}: half of it stored")); p.write_bytes(0xEE, PG); }
                    if file() != init { bad.push(format!("{w}: FILE CHANGED")); assert!(pwrite(f, init.as_ptr(), 2 * PG, 0) == 2 * PG as isize); }
                }
                munmap(p, 2 * PG);
                o.say(bad.is_empty(), &format!("tidwords across the end, then {behind}"), how, if bad.is_empty() { "nothing stored".into() } else { bad.join("; ") });
            }
        }
        // memory that may be written gets the number (and the 0, if the memory is shared with the child)
        for what in ["anonymous", "file", "file, untouched", "file, written back"] {
            let p = if what == "anonymous" { map(-1, RW, PRIVATE | 0x20) } else { map(f, RW, SHARED) }.unwrap();
            let mut bad = Vec::new();
            for clear in [false, true] {
                let (a, b) = unsafe { (p.add(16), p.add(PG + 16)) };
                if what != "file, untouched" { unsafe { (b as *mut u32).write_volatile(7); } }
                if what == "file, written back" { assert!(unsafe { fsync(f) } == 0, "fsync: errno {}", errno()); }
                let c = unsafe { clone_exit(vm, PARENT_SETTID | if clear { CHILD_CLEARTID } else { CHILD_SETTID }, a as usize, b as usize) };
                if let Err(e) = reap(c) { bad.push(e); }
                if word(a) != c as u32 { bad.push(format!("ptid {} for child {c}", word(a))); }
                let want = if clear { 0 } else { c as u32 };
                if vm && word(b) != want { bad.push(format!("ctid {} and not {want}", word(b))); }
            }
            unsafe { munmap(p, 2 * PG); }
            assert!(unsafe { pwrite(f, init.as_ptr(), 2 * PG, 0) } == 2 * PG as isize);
            o.say(bad.is_empty(), &format!("tidwords writable, {what}"), how, if bad.is_empty() { "stored".into() } else { bad.join("; ") });
        }
        // both words in one page: a child with a copy takes its own for its word, and the caller is then the last owner of a page
        // that is still read-only
        {
            let p = map(-1, RW, PRIVATE | 0x20).unwrap();
            let mut bad = Vec::new();
            for _ in 0..3 {
                unsafe { p.write_volatile(1); }
                let c = unsafe { clone_exit(vm, PARENT_SETTID | CHILD_SETTID, p as usize + 64, p as usize + 128) };
                if let Err(e) = reap(c) { bad.push(e); }
                if word(unsafe { p.add(64) }) != c as u32 { bad.push(format!("ptid {} for child {c}", word(unsafe { p.add(64) }))); }
            }
            unsafe { munmap(p, 2 * PG); }
            o.say(bad.is_empty(), "tidwords both in one page", how, if bad.is_empty() { "stored".into() } else { bad.join("; ") });
        }
        // a page behind the end of the file takes no number; the other word gets its own all the same
        assert!(unsafe { ftruncate(f, PG as i64) } == 0, "ftruncate: errno {}", errno());
        for (what, first) in [("parent's", true), ("child's", false)] {
            let p = map(f, RW, SHARED).unwrap();
            let (good, gone) = unsafe { (p.add(16), p.add(PG + 16)) };
            let (a, b) = if first { (gone, good) } else { (good, gone) };
            let c = unsafe { clone_exit(vm, PARENT_SETTID | CHILD_SETTID, a as usize, b as usize) };
            let r = reap(c);
            o.say(r.is_ok() && word(good) == c as u32, &format!("tidwords {what} word behind the end of the file"), how, format!("child {c}, the other word {}{}", word(good), r.err().map_or(String::new(), |e| format!(", {e}"))));
            unsafe { munmap(p, 2 * PG); }
        }
        assert!(unsafe { pwrite(f, init.as_ptr(), 2 * PG, 0) } == 2 * PG as isize);
    }
    // a child with a copy looks at the words itself: its number is there before it runs, and the parent's word only if the memory is shared
    for (what, fd, fl) in [("anonymous", -1, PRIVATE | 0x20), ("anonymous, shared", -1, SHARED | 0x20), ("file, shared", f, SHARED), ("file, private", fro, PRIVATE)] {
        for touched in [true, false] {
            for (w, bits) in [("set", CHILD_SETTID), ("set and cleared", CHILD_SETTID | CHILD_CLEARTID), ("no ctid", 0)] {
                let p = map(fd, RW, fl).unwrap();
                let (a, b) = unsafe { (p.add(16) as *mut u32, p.add(PG + 16) as *mut u32) };
                let old = if fd < 0 { 0 } else { 0xEEEE_EEEE };
                if touched { unsafe { a.write_volatile(old); b.write_volatile(old); } }
                let fl_ = (PARENT_SETTID | bits | 17) as i64;
                let (rd, shared) = (|p: *mut u32| unsafe { p.read_volatile() }, fl & SHARED != 0);
                // no memory is shared by the two, so the child may go on in this function
                #[cfg(target_arch = "x86_64")]
                let c = unsafe { syscall(nr::CLONE, fl_, 0usize, a, b, 0usize) };
                #[cfg(target_arch = "aarch64")]
                let c = unsafe { syscall(nr::CLONE, fl_, 0usize, a, 0usize, b) };
                if c == 0 {
                    let me = unsafe { syscall(SYS_GETTID) } as u32;
                    let bad = (rd(b) != if bits == 0 { old } else { me }) as i32 | ((rd(a) != if shared { me } else { old }) as i32) << 1;
                    unsafe { _exit(bad); }
                }
                let mut st = -1;
                let r = if c > 0 { unsafe { waitpid(c as i32, &mut st, 0) } } else { -1 };
                // the child was the only one with its memory, so nothing is cleared at its end
                let want = if shared && bits != 0 { c as u32 } else { old };
                let ok = r as i64 == c as i64 && st == 0 && rd(a) == c as u32 && rd(b) == want;
                o.say(ok, &format!("tidwords child's own words, {what}{}, {w}", if touched { "" } else { ", untouched" }), "copy",
                      format!("child {c}, status {st:#x} (0x100: its ctid is wrong, 0x200: its ptid), afterwards ptid {} ctid {:#x}, right is {want:#x}", rd(a), rd(b)));
                unsafe { munmap(p, 2 * PG); }
                assert!(unsafe { pwrite(f, init.as_ptr(), 2 * PG, 0) } == 2 * PG as isize);
            }
        }
    }
    unsafe { close(f); close(fro); }
    let _ = std::fs::remove_file(&path);
}

/// The page with the words changes under clone(): taken away, a file that may only be read, writable again. The file must
/// stay as it is, and so must the page behind, which is new each time and may get the frame of the one that went.
pub fn tid_race(o: &mut Out, dir: &str) {
    let path = format!("{dir}/fpos-tidrace");
    let f = opn(&path, O_RDWR | O_CREAT | O_TRUNC);
    let init = vec![0xEEu8; PG];
    write_all(f, &init);
    let fro = opn(&path, O_RDONLY);
    for vm in [false, true] {
        let p = map(-1, RW, PRIVATE | 0x20).unwrap() as usize; // the words are in the first page
        let (stop, turns, other) = (AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0));
        let (mut n, mut e) = (0, None);
        std::thread::scope(|s| {
            s.spawn(|| while stop.load(SeqCst) == 0 {
                let p = p as *mut u8;
                unsafe {
                    munmap(p, PG);
                    // a new page, which may get the frame of the words
                    let q = p.add(PG);
                    assert!(mmap(q, PG, RW, PRIVATE | 0x20 | 0x10, -1, 0) == q, "mmap: errno {}", errno());
                    q.write_bytes(0xA5, PG);
                    if turns.load(SeqCst) % 2 == 0 { assert!(mmap(p, PG, R, SHARED | 0x10, fro, 0) == p, "mmap: errno {}", errno()); p.read_volatile(); }
                    for _ in 0..200 { std::hint::spin_loop(); }
                    if std::slice::from_raw_parts(q, PG).iter().any(|&b| b != 0xA5) { other.fetch_add(1, SeqCst); }
                    assert!(mmap(p, PG, RW, PRIVATE | 0x20 | 0x10, -1, 0) == p, "mmap: errno {}", errno());
                    p.write_volatile(1);
                }
                turns.fetch_add(1, SeqCst);
            });
            for i in Rounds::new(if vm { 3000 } else { 1000 }) {
                n = i;
                if let Err(x) = reap(unsafe { clone_exit(vm, PARENT_SETTID | CHILD_SETTID | CHILD_CLEARTID, p + 64, p + 128) }) { e = Some(x); break; }
            }
            stop.store(1, SeqCst);
        });
        let mut b = vec![0u8; PG];
        assert!(unsafe { pread(f, b.as_mut_ptr(), PG, 0) } == PG as isize);
        let (t, x) = (turns.load(SeqCst), other.load(SeqCst));
        o.say(b == init && x == 0 && e.is_none(), "tidwords page changes meanwhile", if vm { "own memory" } else { "copy" },
              format!("{n} children, {t} changes: file {}, {x} other pages changed{}", if b == init { "as it was" } else { "CHANGED" }, e.map_or(String::new(), |e| format!(", {e}"))));
        assert!(unsafe { pwrite(f, init.as_ptr(), PG, 0) } == PG as isize);
        unsafe { munmap(p as *mut u8, 2 * PG); }
    }
    unsafe { close(f); close(fro); }
    let _ = std::fs::remove_file(&path);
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
    for forks in [false, true] { super::repeated(o, |o| seal_race(o, forks)); }
    seal_vfork(o);
}

/// One thread seals while another maps, stores and unmaps (`forks`: hands its mapping to a child and unmaps). From the
/// moment the seal is there the file never changes.
fn seal_race(o: &mut Out, forks: bool) {
    let n: u64 = if forks { 300 } else { 5000 };
    let (t, fdn) = (Turn::new(), AtomicU32::new(0));
    let (mut hit, mut changed, mut late) = (0, 0, 0);
    let (stored, made) = (AtomicU64::new(0), AtomicU32::new(0));
    let mut rnd = Rounds::new(n);
    std::thread::scope(|s| {
        s.spawn(|| t.serve(n, || {
            let fd = fdn.load(SeqCst) as i32;
            let mut i = 0u64;
            loop {
                match map(fd, RW, SHARED) {
                    Err(e) => { assert!(e == EPERM, "mmap: errno {e}"); break; }
                    Ok(p) => unsafe {
                        i += 1;
                        made.store(1, SeqCst);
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
        for i in &mut rnd {
            let fd = memfd(&vec![0u8; 2 * PG]);
            fdn.store(fd as u32, SeqCst);
            made.store(0, SeqCst);
            t.start(i);
            // Every second seal comes after the first mapping, however slow the machine is; the others at any time.
            while i % 2 == 0 && made.load(SeqCst) == 0 { std::hint::spin_loop(); }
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
        t.finish();
    });
    let n = rnd.i;
    let few = hit * 3 < n;
    o.judge(few, changed == 0 && late == 0, if forks { "sealwrite against fork" } else { "sealwrite against mmap" }, "threads",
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
    let mut rnd = Rounds::new(N);
    std::thread::scope(|s| {
        s.spawn(|| while stop.load(SeqCst) == 0 {
            if unsafe { pipe(ro as *mut i32) } != -1 || errno() != EFAULT { odd.fetch_add(1, SeqCst); }
            calls.fetch_add(1, SeqCst);
        });
        while calls.load(SeqCst) == 0 { std::hint::spin_loop(); }
        for i in &mut rnd {
            if unsafe { fcntl(num, 1, 0) } != -1 { seen += 1; } else { assert!(errno() == EBADF, "F_GETFD: errno {}", errno()); }
            if unsafe { dup2(file, num) } != num { assert!(errno() == EBUSY, "dup2: errno {}", errno()); busy += 1; continue; }
            dup::spin(i % 8 * 100);
            if unsafe { fcntl(num, 1, 0) } == -1 { lost += 1; } else { unsafe { close(num); } }
        }
        stop.store(1, SeqCst);
    });
    let c = calls.load(SeqCst);
    o.say(seen == 0 && lost == 0 && odd.load(SeqCst) == 0 && c > rnd.i / 100, "pipefault", "threads",
          format!("{} rounds, {c} failing calls, {} without EFAULT, {busy} times the number was reserved: {seen} times an end was seen, {lost} descriptors of another thread closed", rnd.i, odd.load(SeqCst)));
    unsafe { munmap(ro as *mut u8, PG); close(file); }
}

/// pipe() with its two numbers on two pages, one of which may not be written: EFAULT, no number is taken, and if it is the
/// first page nothing is stored in the second.
pub fn pipe_two_pages(o: &mut Out) {
    let free = || { let f = unsafe { dup(1) }; assert!(f >= 0, "dup: errno {}", errno()); unsafe { close(f); } f };
    for (first, what) in [(true, "first page read-only"), (false, "second page read-only")] {
        let m = map(-1, RW, PRIVATE | 0x20).unwrap();
        let mut bad = Vec::new();
        for at in [PG - 4, PG - 2] {
            unsafe { mprotect(m, 2 * PG, RW); m.write_bytes(0x5a, 2 * PG); mprotect(if first { m } else { m.add(PG) }, PG, R); }
            let before = free();
            let r = unsafe { pipe(m.add(at) as *mut i32) };
            if r != -1 || errno() != EFAULT { bad.push(format!("at {at}: result {r}, errno {}", errno())); }
            if free() != before { bad.push(format!("at {at}: a number stays taken")); }
            if first && unsafe { std::slice::from_raw_parts(m.add(PG), 8) } != [0x5a; 8] { bad.push(format!("at {at}: stored in the second page")); }
        }
        unsafe { munmap(m, 2 * PG); }
        o.say(bad.is_empty(), &format!("pipefault {what}"), "single", if bad.is_empty() { "EFAULT, nothing left over".into() } else { bad.join("; ") });
    }
}

/// A socket is put on the number that a pipe() of another thread is about to take: no copy of the socket is left over. Nobody
/// closes a number while the two calls are under way.
pub fn pipe_sock(o: &mut Out) {
    const N: u64 = 20_000;
    let mut sv = [0i32; 2];
    assert!(unsafe { socketpair(1, 1, 0, sv.as_mut_ptr()) } == 0, "socketpair: errno {}", errno());
    let num = unsafe { dup(sv[0]) };
    unsafe { close(num); }
    let (t, ends) = (Turn::new(), AtomicU64::new(0));
    let (mut busy, mut on, mut odd) = (0, 0, 0);
    let mut rnd = Rounds::new(N);
    std::thread::scope(|s| {
        s.spawn(|| t.serve(N, || {
            let mut p = [-1i32; 2];
            unsafe { pipe(p.as_mut_ptr()); }
            ends.store((p[0] as u32 as u64) << 32 | p[1] as u32 as u64, SeqCst);
        }));
        for i in &mut rnd {
            t.start(i);
            dup::spin(i % 64 * 40);
            if unsafe { dup2(sv[0], num) } == num { on += 1; } else if errno() == EBUSY { busy += 1; } else { odd += 1; }
            t.wait(i);
            let e = ends.load(SeqCst);
            unsafe { close((e >> 32) as i32); close(e as i32); close(num); }
        }
        t.finish();
    });
    let mut bad = Vec::new();
    if odd != 0 { bad.push(format!("{odd} dup2 failed otherwise")); }
    if unsafe { dup2(sv[0], num) } != num { bad.push(format!("dup2 on the free number: errno {}", errno())); } else { unsafe { close(num); } }
    let mut b = [0u8];
    let n = unsafe { close(sv[0]); fcntl(sv[1], 4, 0o4000); read(sv[1], b.as_mut_ptr(), 1) };
    if n != 0 { bad.push(format!("every copy of the socket is closed, but its peer reads {n}, errno {}", errno())); }
    unsafe { close(sv[1]); }
    o.say(bad.is_empty() && on > 0, "pipefault socket", "threads", format!("{} pipes, {on} times dup2 took the number, {busy} times it was reserved: {}", rnd.i, if bad.is_empty() { "nothing left over".into() } else { bad.join("; ") }));
}

/// A thread is killed in pipe() by another one's exec: no number stays reserved in the new program ([`no_number_busy`]).
pub fn pipe_exec(o: &mut Out) {
    let me = CString::new(std::env::current_exe().unwrap().to_str().unwrap()).unwrap();
    let arg = c"-8";
    let av = [me.as_ptr(), arg.as_ptr(), std::ptr::null()];
    extern "C" { fn execv(p: *const std::ffi::c_char, av: *const *const std::ffi::c_char) -> i32; }
    let (mut rnd, mut busy, mut odd) = (Rounds::new(150), 0, 0);
    for i in &mut rnd {
        let c = unsafe { fork() };
        assert!(c >= 0, "fork: errno {}", errno());
        if c == 0 {
            let started = std::sync::Arc::new(AtomicU32::new(0));
            for _ in 0..3 {
                let started = started.clone();
                std::thread::spawn(move || loop {
                    let mut p = [0i32; 2];
                    unsafe { if pipe(p.as_mut_ptr()) == 0 { close(p[0]); close(p[1]); } }
                    started.fetch_add(1, SeqCst);
                });
            }
            while started.load(SeqCst) < 30 { std::hint::spin_loop(); }
            dup::spin(i % 50 * 100);
            unsafe { execv(me.as_ptr(), av.as_ptr()); _exit(99); }
        }
        let mut st = 0;
        assert!(unsafe { waitpid(c, &mut st, 0) } == c, "waitpid: errno {}", errno());
        match st { 0 => {} 0x800 => busy += 1, _ => odd += 1 }
    }
    o.say(busy == 0 && odd == 0, "pipefault exec", "procs", format!("{} execs: {busy} with a number that stays reserved, {odd} ended otherwise", rnd.i));
}
/// `fpostest -8`: exit status 8 if a number is reserved though this program has one thread.
pub fn no_number_busy() -> i32 {
    let fd = memfd(b"x");
    for n in (0..64).filter(|n| *n != fd) { if unsafe { dup2(fd, n) } != n && errno() == EBUSY { return 8; } }
    0
}

/// F_SEAL_WRITE while the parent of a clone(CLONE_VFORK) child waits for it: that fork is no reason to refuse, neither
/// during the wait nor after the waiting thread was killed.
pub fn seal_vfork(o: &mut Out) {
    extern "C" { fn usleep(us: u32) -> i32; }
    let vfork_child = |sh: &Shared| unsafe {
        let c = syscall(nr::CLONE, 0x4000i64 | 17, 0usize, 0usize, 0usize, 0usize) as i32;
        if c == 0 { sh.ctl(0).store(getpid() as _, SeqCst); usleep(3_000_000); _exit(0); }
        c
    };
    let back = AtomicU32::new(0); // clone() has returned
    let try_seal = |what: &str, o: &mut Out, sleeper: i32| {
        let fd = memfd(b"x");
        // Only a file that has been mapped is looked for in the processes.
        let m = unsafe { mmap(std::ptr::null_mut(), PG, RW, SHARED, fd, 0) };
        assert!(m as isize != -1, "mmap: errno {}", errno());
        unsafe { (m as *mut u8).write_volatile(1); munmap(m, PG); }
        let t = std::time::Instant::now();
        let e = if unsafe { fcntl(fd, ADD_SEALS, WRITE) } == 0 { 0 } else { errno() };
        let asleep = unsafe { kill(sleeper, 0) } == 0;
        let early = back.load(SeqCst) != 0;
        o.say(e == 0 && asleep && !early, &format!("sealwrite {what}"), "procs", format!("errno {e} after {} us{}{}", t.elapsed().as_micros(), if asleep { "" } else { " (THE CHILD IS GONE)" }, if early { " (clone() did not wait)" } else { "" }));
        unsafe { close(fd); }
    };
    let sh = Shared::new(1);
    std::thread::scope(|s| {
        let t = s.spawn(|| { let c = vfork_child(&sh); back.store(1, SeqCst); assert!(c > 0, "clone: errno {}", errno()); c });
        while sh.ctl(0).load(SeqCst) == 0 { std::thread::yield_now(); }
        let c = sh.ctl(0).load(SeqCst) as i32;
        try_seal("while a vfork child sleeps", o, c);
        unsafe { kill(c, 9); }
        let c = t.join().unwrap();
        unsafe { waitpid(c, std::ptr::null_mut(), 0); }
    });
    sh.ctl(0).store(0, SeqCst);
    back.store(0, SeqCst);
    let p = unsafe { fork() };
    assert!(p >= 0, "fork: errno {}", errno());
    if p == 0 {
        std::thread::scope(|s| {
            s.spawn(|| vfork_child(&sh));
            while sh.ctl(0).load(SeqCst) == 0 { std::thread::yield_now(); }
            std::thread::sleep(std::time::Duration::from_millis(20)); // the parent waits by now
            unsafe { _exit(0); } // exit_group
        });
    }
    assert!(unsafe { waitpid(p, std::ptr::null_mut(), 0) } == p, "waitpid: errno {}", errno());
    let c = sh.ctl(0).load(SeqCst) as i32;
    try_seal("after the parent of a vfork child was killed", o, c);
    unsafe { kill(c, 9); }
}

/// A read with O_DIRECT into a shared mapping of a memfd is under way while the mapping goes and the file is sealed: from
/// then on the file stays as it is.
pub fn seal_dio(o: &mut Out, dir: &str) {
    const LEN: usize = 1 << 20;
    // No device writes into the mapping when the file read is in memory. (On LeandrOS a read of a tmpfs file, with O_DIRECT
    // or not, can also hang for good when its buffer goes at that moment: a bug of its own, which this case is not for.)
    let mut st = [0u64; 32];
    extern "C" { fn statfs(p: *const std::ffi::c_char, b: *mut u64) -> i32; }
    let dc = CString::new(dir).unwrap();
    if unsafe { statfs(dc.as_ptr(), st.as_mut_ptr()) } == 0 && st[0] == 0x0102_1994 { println!("{dir} sealdio threads: not looked at, a tmpfs has no device"); return; }
    let p = format!("{dir}/fpos-a");
    let w = opn(&p, O_RDWR | O_CREAT | O_TRUNC);
    write_all(w, &(0..LEN).map(|i| (i / 512 % 255) as u8 + 1).collect::<Vec<u8>>());
    unsafe { fsync(w); close(w); }
    let direct = if cfg!(target_arch = "aarch64") { 0o200000 } else { 0o40000 };
    let c = CString::new(p.as_str()).unwrap();
    let fd = unsafe { open(c.as_ptr(), O_RDONLY | direct, 0) };
    let name = format!("{dir} sealdio");
    if fd < 0 { println!("{name} threads: not looked at, no O_DIRECT here (errno {})", errno()); let _ = std::fs::remove_file(&p); return; }
    let rounds = 200u64;
    let (t, at) = (Turn::new(), AtomicU64::new(0));
    let (mut whole, mut under, mut changed, mut never, mut aim) = (0u64, 0, 0, 0, 0u64);
    let mut rnd = Rounds::new(rounds);
    std::thread::scope(|s| {
        s.spawn(|| t.serve(rounds, || { let m = at.load(SeqCst) as *mut u8; let n = unsafe { pread(fd, m, LEN, 0) }; at.store(n as u64, SeqCst); }));
        for i in &mut rnd {
            let f = memfd(&vec![0u8; LEN]);
            let m = unsafe { mmap(std::ptr::null_mut(), LEN, RW, SHARED, f, 0) };
            assert!(m as isize != -1, "mmap: errno {}", errno());
            for i in (0..LEN).step_by(PG) { unsafe { m.add(i).write_volatile(0); } }
            at.store(m as u64, SeqCst);
            let t0 = std::time::Instant::now();
            t.start(i);
            if i <= 3 { t.wait(i); aim = t0.elapsed().as_nanos() as u64; } else { dup::spin(aim * (i % 20) / 20); }
            // The mapping goes, but nothing else may get the address: the read may still store to it.
            assert!(unsafe { mmap(m, LEN, 0, PRIVATE | 0x20 | 0x10, -1, 0) } == m, "mmap: errno {}", errno());
            if t.running(i) { under += 1; }
            let t0 = std::time::Instant::now();
            loop {
                if unsafe { fcntl(f, ADD_SEALS, WRITE) } == 0 { break; }
                assert!(errno() == EBUSY, "F_ADD_SEALS: errno {}", errno());
                if t0.elapsed().as_secs() >= 5 { never += 1; break; }
            }
            let look = || { let mut b = vec![0u8; LEN]; assert!(unsafe { pread(f, b.as_mut_ptr(), LEN, 0) } == LEN as isize); b };
            let a = look();
            t.wait(i);
            if look() != a { changed += 1; }
            unsafe { munmap(m, LEN); }
            if at.load(SeqCst) == LEN as u64 { whole += 1; }
            unsafe { close(f); }
        }
        t.finish();
    });
    unsafe { close(fd); }
    let _ = std::fs::remove_file(&p);
    o.say(changed == 0 && never == 0 && under > 0, &name, "threads", format!("{} reads, {under} under way when the mapping went, {whole} whole: {changed} files changed after the seal, {never} could not be sealed", rnd.i));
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
