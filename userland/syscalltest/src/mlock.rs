//! mlock, mlock2, munlock, mlockall, munlockall, MAP_LOCKED, and what locked memory changes for other calls. The results are those
//! of Linux, where this runs too. Every case is a child that has given up CAP_IPC_LOCK and has a limit of its own.

use crate::sys::*;
use std::sync::atomic::Ordering::Relaxed;

const PG: usize = 4096;
const RW: c_int = libc::PROT_READ | libc::PROT_WRITE;
const ANON: c_int = libc::MAP_PRIVATE | libc::MAP_ANONYMOUS;
const ONFAULT: usize = 1;

fn sc(n: libc::c_long, a: &[usize]) -> isize {
    let g = |i: usize| a.get(i).copied().unwrap_or(0);
    let r = unsafe { libc::syscall(n, g(0), g(1), g(2), g(3), g(4), g(5)) } as isize;
    if r == -1 { -(errno() as isize) } else { r }
}
fn mlock(a: usize, l: usize) -> isize { sc(libc::SYS_mlock, &[a, l]) }
fn mlock2(a: usize, l: usize, f: usize) -> isize { sc(libc::SYS_mlock2, &[a, l, f]) }
fn munlock(a: usize, l: usize) -> isize { sc(libc::SYS_munlock, &[a, l]) }
fn mlockall(f: c_int) -> isize { sc(libc::SYS_mlockall, &[f as usize]) }
fn munlockall() -> isize { sc(libc::SYS_munlockall, &[]) }
fn madvise(a: usize, l: usize, f: usize) -> isize { sc(libc::SYS_madvise, &[a, l, f]) }
fn mmap(a: usize, l: usize, p: c_int, f: c_int, fd: c_int) -> isize { sc(libc::SYS_mmap, &[a, l, p as usize, f as usize, fd as isize as usize, 0]) }
fn munmap(a: usize, l: usize) { sc(libc::SYS_munmap, &[a, l]); }
fn e(v: c_int) -> isize { -(v as isize) }

/// `n` new pages with a page without access on both sides. With free space there the heap could put memory next to them,
/// and that joins them.
fn area(n: usize) -> usize {
    let r = mmap(0, (n + 2) * PG, libc::PROT_NONE, ANON, -1);
    if r < 0 { say!("  no memory for the test: {}\n", r); exit_(90); }
    let r = r as usize;
    if sc(libc::SYS_mprotect, &[r + PG, n * PG, RW as usize]) != 0 { exit_(91); }
    r + PG
}
fn poke(a: usize, v: u8) { unsafe { std::ptr::write_volatile(a as *mut u8, v) } }
fn peek(a: usize) -> u8 { unsafe { std::ptr::read_volatile(a as *const u8) } }

/// VmLck in KiB, read without memory from the heap (which may be locked itself).
pub fn vmlck() -> i64 {
    let mut b = [0u8; 8192];
    let fd = open("/proc/self/status", libc::O_RDONLY, 0);
    let mut n = 0;
    loop {
        let r = read_fd(fd, &mut b[n..]);
        if r <= 0 { break; }
        n += r as usize;
    }
    close(fd);
    let key = b"VmLck:";
    let Some(i) = b[..n].windows(key.len()).position(|w| w == key) else { return -1 };
    b[i + key.len()..n].iter().skip_while(|c| c.is_ascii_whitespace()).take_while(|c| c.is_ascii_digit()).fold(0, |a, c| a * 10 + (c - b'0') as i64)
}

/// Of the mappings in `[a, a + l)`: how many there are, and the sums of Rss, Locked and Anonymous in KiB.
#[derive(Debug, Default, PartialEq)]
struct Smaps { n: i64, rss: i64, locked: i64, anon: i64 }
fn smaps(a: usize, l: usize) -> Smaps {
    let text = std::fs::read_to_string("/proc/self/smaps").unwrap_or_default();
    let (mut s, mut inside) = (Smaps::default(), false);
    for line in text.lines() {
        let mut w = line.split_ascii_whitespace();
        let Some(first) = w.next() else { continue };
        if let Some(k) = first.strip_suffix(':') {
            let v = w.next().and_then(|v| v.parse::<i64>().ok()).unwrap_or(0);
            if inside { match k { "Rss" => s.rss += v, "Locked" => s.locked += v, "Anonymous" => s.anon += v, _ => {} } }
        } else if let Some((x, y)) = first.split_once('-') {
            let h = |v| usize::from_str_radix(v, 16).unwrap_or(0);
            inside = h(x) < a + l && h(y) > a;
            s.n += inside as i64;
        }
    }
    s
}

macro_rules! want {
    ($bad:ident, $what:expr, $got:expr, $want:expr) => {{
        let (got, want) = ($got, $want);
        if got != want { say!("  {}: {:?}, not {:?}\n", $what, got, want); $bad += 1; }
    }};
}

fn limit(bytes: usize) {
    let r = libc::rlimit { rlim_cur: bytes as _, rlim_max: bytes as _ };
    if unsafe { libc::setrlimit(libc::RLIMIT_MEMLOCK, &r) } != 0 { say!("  setrlimit: {}\n", strerror(errno())); exit_(92); }
}

fn case(name: &str, pages: usize, f: fn() -> c_int) {
    let st = in_child(|| {
        limit(pages * PG);
        // Root's capability would make every limit void.
        if geteuid() == 0 && sc(libc::SYS_setuid, &[65534]) != 0 { return 93; }
        f()
    }, 30_000);
    if exited_ok(st) { pass(name); } else { fail!(name, "status {:#x}", st); }
}

/// More than a test process has in all, and what a Linux host lets anyone lock.
const PLENTY: usize = 2048;

fn errors() -> c_int {
    let mut bad = 0;
    let a = area(2);
    want!(bad, "mlock without a limit to lock under", mlock(a, PG), e(libc::EPERM));
    want!(bad, "mlock of nothing", mlock(a, 0), e(libc::EPERM));
    want!(bad, "mlock2", mlock2(a, PG, ONFAULT), e(libc::EPERM));
    want!(bad, "mlock2 with an unknown flag", mlock2(a, PG, 2), e(libc::EINVAL));
    want!(bad, "mlockall", mlockall(libc::MCL_CURRENT), e(libc::EPERM));
    want!(bad, "mlockall, future", mlockall(libc::MCL_FUTURE), e(libc::EPERM));
    want!(bad, "mlockall(0)", mlockall(0), e(libc::EINVAL));
    want!(bad, "mlockall(8)", mlockall(8 | libc::MCL_CURRENT), e(libc::EINVAL));
    want!(bad, "mlockall(MCL_ONFAULT)", mlockall(libc::MCL_ONFAULT), e(libc::EINVAL));
    want!(bad, "MAP_LOCKED", mmap(0, PG, RW, ANON | libc::MAP_LOCKED, -1), e(libc::EPERM));
    want!(bad, "munlock", munlock(a, 2 * PG), 0);
    want!(bad, "munlockall", munlockall(), 0);
    want!(bad, "VmLck", vmlck(), 0);
    bad
}

/// With a limit of 8 pages.
fn limits() -> c_int {
    let mut bad = 0;
    let (a, b) = (area(8), area(9));
    want!(bad, "9 pages", mlock(b, 9 * PG), e(libc::ENOMEM));
    want!(bad, "VmLck after it", vmlck(), 0);
    want!(bad, "8 pages", mlock(a, 8 * PG), 0);
    want!(bad, "the same again", mlock(a, 8 * PG), 0);
    want!(bad, "part of them on fault", mlock2(a, 2 * PG, ONFAULT), 0);
    want!(bad, "VmLck", vmlck(), 32);
    want!(bad, "one more", mlock(b, PG), e(libc::ENOMEM));
    want!(bad, "one more on fault", mlock2(b, PG, ONFAULT), e(libc::ENOMEM));
    want!(bad, "MAP_LOCKED", mmap(0, PG, RW, ANON | libc::MAP_LOCKED, -1), e(libc::EAGAIN));
    want!(bad, "mremap to more", sc(libc::SYS_mremap, &[a + 2 * PG, 6 * PG, 7 * PG, 1]), e(libc::EAGAIN));
    want!(bad, "mlockall(MCL_CURRENT)", mlockall(libc::MCL_CURRENT), e(libc::ENOMEM));
    want!(bad, "munlock of 4", munlock(a, 4 * PG), 0);
    want!(bad, "4 others", mlock(b, 4 * PG), 0);
    want!(bad, "VmLck at the end", vmlck(), 32);
    munmap(a, 8 * PG);
    want!(bad, "VmLck after munmap", vmlck(), 16);
    bad
}

fn ranges() -> c_int {
    let mut bad = 0;
    let a = area(8);
    want!(bad, "one byte", mlock(a + 100, 1), 0);
    want!(bad, "VmLck of one byte", vmlck(), 4);
    want!(bad, "two bytes on two pages", mlock(a + 2 * PG - 1, 2), 0);
    want!(bad, "VmLck of the two", vmlck(), 12);
    want!(bad, "nothing", mlock(a + 5 * PG, 0), 0);
    want!(bad, "munlock of one byte", munlock(a + PG + 7, 1), 0);
    want!(bad, "VmLck after it", vmlck(), 8);
    want!(bad, "munlock, all", munlock(a, 8 * PG), 0);
    want!(bad, "munlock past the top", munlock(a, usize::MAX - 2 * PG), e(libc::EINVAL));
    want!(bad, "a length that rounds to nothing", mlock(a, usize::MAX), 0);
    // A hole: what is before it is locked, what is behind it is not.
    munmap(a + 2 * PG, PG);
    want!(bad, "a hole", mlock(a, 5 * PG), e(libc::ENOMEM));
    want!(bad, "VmLck before the hole", vmlck(), 8);
    want!(bad, "from the hole", mlock(a + 2 * PG, 2 * PG), e(libc::ENOMEM));
    want!(bad, "VmLck, from the hole", vmlck(), 8);
    want!(bad, "munlock with a hole", munlock(a, 5 * PG), e(libc::ENOMEM));
    want!(bad, "VmLck, munlock with a hole", vmlck(), 0);
    // No access: locked, but its pages can't be brought in.
    sc(libc::SYS_mprotect, &[a + 4 * PG, 2 * PG, 0]);
    want!(bad, "PROT_NONE", mlock(a + 4 * PG, 2 * PG), e(libc::ENOMEM));
    want!(bad, "VmLck of PROT_NONE", vmlck(), 8);
    want!(bad, "PROT_NONE on fault", mlock2(a + 4 * PG, 2 * PG, ONFAULT), 0);
    // Past the end of a file.
    let Some((fd, path)) = make_file("/tmp", "mlock", PG) else { return 94 };
    unlink(&path);
    let m = mmap(0, 2 * PG, libc::PROT_READ, libc::MAP_SHARED, fd);
    if m < 0 { return 95; }
    want!(bad, "a file", mlock(m as usize, PG), 0);
    want!(bad, "past its end", mlock(m as usize, 2 * PG), e(libc::ENOMEM));
    bad
}

fn split_merge() -> c_int {
    let mut bad = 0;
    let a = area(8);
    want!(bad, "before", smaps(a, 8 * PG), Smaps { n: 1, ..Default::default() });
    want!(bad, "the middle", mlock(a + 2 * PG, 4 * PG), 0);
    want!(bad, "in three", smaps(a, 8 * PG), Smaps { n: 3, rss: 16, locked: 16, anon: 16 });
    want!(bad, "the locked one", smaps(a + 2 * PG, 4 * PG), Smaps { n: 1, rss: 16, locked: 16, anon: 16 });
    want!(bad, "the inner two", munlock(a + 3 * PG, 2 * PG), 0);
    want!(bad, "in five", smaps(a, 8 * PG), Smaps { n: 5, rss: 16, locked: 8, anon: 16 });
    want!(bad, "VmLck", vmlck(), 8);
    want!(bad, "all of it", mlock(a, 8 * PG), 0);
    want!(bad, "joined, locked", smaps(a, 8 * PG), Smaps { n: 1, rss: 32, locked: 32, anon: 32 });
    munmap(a + 7 * PG, PG);
    want!(bad, "VmLck, cut", vmlck(), 28);
    want!(bad, "munlock", munlock(a, 7 * PG), 0);
    want!(bad, "joined, unlocked", smaps(a, 7 * PG), Smaps { n: 1, rss: 28, locked: 0, anon: 28 });
    want!(bad, "VmLck at the end", vmlck(), 0);
    bad
}

fn onfault() -> c_int {
    let mut bad = 0;
    let a = area(8);
    want!(bad, "mlock2", mlock2(a, 8 * PG, ONFAULT), 0);
    want!(bad, "VmLck", vmlck(), 32);
    want!(bad, "no pages", smaps(a, 8 * PG), Smaps { n: 1, ..Default::default() });
    poke(a + PG, 1);
    want!(bad, "one page", smaps(a, 8 * PG), Smaps { n: 1, rss: 4, locked: 4, anon: 4 });
    want!(bad, "mlock2 without the flag", mlock2(a, 4 * PG, 0), 0);
    want!(bad, "half of them", smaps(a, 8 * PG), Smaps { n: 2, rss: 16, locked: 16, anon: 16 });
    want!(bad, "mlock", mlock(a, 8 * PG), 0);
    want!(bad, "all of them", smaps(a, 8 * PG), Smaps { n: 1, rss: 32, locked: 32, anon: 32 });
    want!(bad, "the byte", peek(a + PG), 1);
    bad
}

fn map_locked() -> c_int {
    let mut bad = 0;
    let a = area(8);
    want!(bad, "mmap", mmap(a, 4 * PG, RW, ANON | libc::MAP_FIXED | libc::MAP_LOCKED, -1), a as isize);
    want!(bad, "its pages", smaps(a, 4 * PG), Smaps { n: 1, rss: 16, locked: 16, anon: 16 });
    want!(bad, "the others", smaps(a + 4 * PG, 4 * PG), Smaps { n: 1, ..Default::default() });
    want!(bad, "PROT_NONE", mmap(a + 6 * PG, PG, libc::PROT_NONE, ANON | libc::MAP_FIXED | libc::MAP_LOCKED, -1), (a + 6 * PG) as isize);
    want!(bad, "VmLck", vmlck(), 20);
    // A mapping put over a locked one is not locked.
    want!(bad, "mmap over it", mmap(a, 2 * PG, RW, ANON | libc::MAP_FIXED, -1), a as isize);
    want!(bad, "VmLck after it", vmlck(), 12);
    let Some((fd, path)) = make_file("/tmp", "mlock", 3 * PG) else { return 94 };
    unlink(&path);
    let m = mmap(0, 3 * PG, libc::PROT_READ, libc::MAP_SHARED | libc::MAP_LOCKED, fd);
    if m < 0 { return 95; }
    let s = smaps(m as usize, 3 * PG);
    want!(bad, "a file", (s.n, s.rss, vmlck()), (1, 12, 24));
    munmap(m as usize, 3 * PG);
    munmap(a, 8 * PG);
    want!(bad, "VmLck at the end", vmlck(), 0);
    bad
}

fn all_current() -> c_int {
    let mut bad = 0;
    let (a, none) = (area(4), area(1));
    sc(libc::SYS_mprotect, &[none, PG, 0]);
    want!(bad, "mlockall", mlockall(libc::MCL_CURRENT), 0);
    want!(bad, "a mapping never touched", smaps(a, 4 * PG), Smaps { n: 1, rss: 16, locked: 16, anon: 16 });
    let l = vmlck();
    // The program, its stack and the mappings above.
    if !(100..=PLENTY as i64 * 4).contains(&l) { say!("  VmLck: {}\n", l); bad += 1; }
    let b = area(4);
    want!(bad, "a later mapping", smaps(b, 4 * PG), Smaps { n: 1, ..Default::default() });
    want!(bad, "munlockall", munlockall(), 0);
    want!(bad, "VmLck at the end", vmlck(), 0);
    let c = area(4);
    want!(bad, "mlockall, on fault", mlockall(libc::MCL_CURRENT | libc::MCL_ONFAULT), 0);
    want!(bad, "a mapping on fault", smaps(c, 4 * PG), Smaps { n: 1, ..Default::default() });
    poke(c, 1);
    want!(bad, "touched", smaps(c, 4 * PG), Smaps { n: 1, rss: 4, locked: 4, anon: 4 });
    bad
}

fn all_future() -> c_int {
    let mut bad = 0;
    let old = area(4);
    want!(bad, "mlockall", mlockall(libc::MCL_FUTURE), 0);
    want!(bad, "VmLck, nothing new", vmlck(), 0);
    let new = |bad: &mut c_int, what: &str, rss: i64, locked: i64| {
        let m = mmap(0, 4 * PG, RW, libc::MAP_SHARED | libc::MAP_ANONYMOUS, -1);
        if m < 0 { say!("  {}: mmap {}\n", what, m); *bad += 1; return 0; }
        let s = smaps(m as usize, 4 * PG);
        if (s.rss, s.locked) != (rss, locked) { say!("  {}: {:?}, not rss {} locked {}\n", what, s, rss, locked); *bad += 1; }
        m as usize
    };
    let was = vmlck();
    let m = new(&mut bad, "a new mapping", 16, 16);
    munmap(m, 4 * PG);
    want!(bad, "the old mapping", smaps(old, 4 * PG), Smaps { n: 1, ..Default::default() });
    // The heap.
    let brk = |v: usize| sc(libc::SYS_brk, &[v]) as usize;
    let top = brk(0);
    let from = top.next_multiple_of(PG);
    want!(bad, "brk", brk(from + 4 * PG), from + 4 * PG);
    let s = smaps(from, 4 * PG);
    want!(bad, "the heap's new pages", (s.rss >= 16, s.locked >= 16), (true, true));
    want!(bad, "brk back", brk(top), top);
    // System V shared memory.
    let id = sc(libc::SYS_shmget, &[0, 4 * PG, 0o600]);
    if id >= 0 {
        let m = sc(libc::SYS_shmat, &[id as usize, 0, 0]);
        sc(libc::SYS_shmctl, &[id as usize, 0, 0]);
        if m < 0 { say!("  shmat: {}\n", m); bad += 1; } else {
            let s = smaps(m as usize, 4 * PG);
            want!(bad, "shmat", (s.rss, s.locked), (16, 16));
            sc(libc::SYS_shmdt, &[m as usize]);
        }
    }
    if vmlck() < was { say!("  VmLck went below {}\n", was); bad += 1; }
    // More than the limit.
    want!(bad, "a mapping over the limit", mmap(0, (PLENTY + 1) * PG, RW, ANON, -1), e(libc::EAGAIN));
    want!(bad, "brk over the limit", brk(top + (PLENTY + 1) * PG), top);
    want!(bad, "no access", mmap(0, PG, libc::PROT_NONE, ANON, -1) > 0, true);
    want!(bad, "mlockall, on fault", mlockall(libc::MCL_FUTURE | libc::MCL_ONFAULT), 0);
    let l = vmlck();
    let m = new(&mut bad, "a new mapping on fault", 0, 0);
    want!(bad, "VmLck on fault", vmlck() >= l + 16, true);
    poke(m, 1);
    want!(bad, "touched", smaps(m, 4 * PG).locked, 4);
    // Each call says anew what happens to later mappings.
    want!(bad, "mlockall, current", mlockall(libc::MCL_CURRENT), 0);
    let m = mmap(0, 4 * PG, RW, libc::MAP_SHARED | libc::MAP_ANONYMOUS, -1);
    want!(bad, "a mapping after it", m > 0 && smaps(m as usize, 4 * PG).rss == 0, true);
    want!(bad, "mlockall, both", mlockall(libc::MCL_CURRENT | libc::MCL_FUTURE), 0);
    want!(bad, "munlockall", munlockall(), 0);
    want!(bad, "VmLck at the end", vmlck(), 0);
    new(&mut bad, "a mapping after munlockall", 0, 0);
    bad
}

fn forked() -> c_int {
    let mut bad = 0;
    let a = area(4);
    want!(bad, "mlock", mlock(a, 4 * PG), 0);
    want!(bad, "mlockall", mlockall(libc::MCL_FUTURE), 0);
    let before = vmlck();
    poke(a, 7);
    let st = in_child(|| {
        let mut bad = 0;
        want!(bad, "VmLck in the child", vmlck(), 0);
        want!(bad, "the bytes in the child", peek(a), 7);
        let m = mmap(0, 4 * PG, RW, ANON, -1);
        want!(bad, "mmap in the child", m > 0, true);
        want!(bad, "VmLck of the child's mapping", vmlck(), 0);
        want!(bad, "mlock in the child", mlock(a, 4 * PG), 0);
        want!(bad, "VmLck of the child's own lock", vmlck(), 16);
        bad
    }, 10_000);
    want!(bad, "the child", exited_ok(st), true);
    want!(bad, "VmLck in the parent", vmlck(), before);
    bad
}

fn execed() -> c_int {
    if mlockall(libc::MCL_CURRENT | libc::MCL_FUTURE) != 0 || vmlck() <= 0 { say!("  mlockall: VmLck {}\n", vmlck()); return 1; }
    let argv = [c"syscalltest".as_ptr(), c"--mlock-exec-check".as_ptr(), std::ptr::null()];
    unsafe { libc::execv(c"/proc/self/exe".as_ptr(), argv.as_ptr()); }
    say!("  exec: {}\n", strerror(errno()));
    96
}

/// What `execed` becomes: nothing is locked, and nothing new will be.
pub fn exec_check() -> c_int {
    let mut bad = 0;
    want!(bad, "VmLck after exec", vmlck(), 0);
    let m = mmap(0, 4 * PG, RW, ANON, -1);
    want!(bad, "mmap after exec", m > 0, true);
    want!(bad, "VmLck of a mapping after exec", vmlck(), 0);
    bad
}

fn advice() -> c_int {
    const COLD: usize = 20;
    const PAGEOUT: usize = 21;
    const DONTNEED_LOCKED: usize = 24;
    const GUARD_INSTALL: usize = 102;
    let (free, dontneed) = (libc::MADV_FREE as usize, libc::MADV_DONTNEED as usize);
    let mut bad = 0;
    let a = area(4);
    for i in 0..4 { poke(a + i * PG, 5); }
    want!(bad, "mlock", mlock(a + 2 * PG, 2 * PG), 0);
    for (what, adv) in [("MADV_DONTNEED", dontneed), ("MADV_FREE", free), ("MADV_COLD", COLD), ("MADV_PAGEOUT", PAGEOUT)] {
        want!(bad, what, madvise(a + 2 * PG, PG, adv), e(libc::EINVAL));
        want!(bad, "the byte after it", peek(a + 2 * PG), 5);
    }
    // A kernel without guard pages says EINVAL as well.
    want!(bad, "MADV_GUARD_INSTALL", madvise(a + 2 * PG, PG, GUARD_INSTALL), e(libc::EINVAL));
    want!(bad, "MADV_DONTNEED up to the lock", madvise(a, 4 * PG, dontneed), e(libc::EINVAL));
    want!(bad, "the bytes", [0, 1, 2, 3].map(|i| peek(a + i * PG)), [0, 0, 5, 5]);
    want!(bad, "msync(MS_INVALIDATE)", sc(libc::SYS_msync, &[a + 2 * PG, PG, libc::MS_INVALIDATE as usize]), e(libc::EBUSY));
    want!(bad, "msync(MS_ASYNC)", sc(libc::SYS_msync, &[a + 2 * PG, PG, libc::MS_ASYNC as usize]), 0);
    want!(bad, "MADV_DONTNEED_LOCKED", madvise(a + 2 * PG, PG, DONTNEED_LOCKED), 0);
    want!(bad, "the bytes then", [2, 3].map(|i| peek(a + i * PG)), [0, 5]);
    want!(bad, "VmLck", vmlck(), 8);
    want!(bad, "locked on fault", mlock2(a + 2 * PG, 2 * PG, ONFAULT), 0);
    want!(bad, "MADV_DONTNEED on it", madvise(a + 3 * PG, PG, dontneed), e(libc::EINVAL));
    want!(bad, "munlock", munlock(a, 4 * PG), 0);
    want!(bad, "MADV_DONTNEED after munlock", madvise(a, 4 * PG, dontneed), 0);
    want!(bad, "the last byte", peek(a + 3 * PG), 0);
    bad
}

fn resized() -> c_int {
    let mut bad = 0;
    let a = area(4);
    let to = area(8);
    want!(bad, "mlock", mlock(a, 4 * PG), 0);
    poke(a, 9);
    // MREMAP_MAYMOVE | MREMAP_FIXED
    want!(bad, "mremap", sc(libc::SYS_mremap, &[a, 4 * PG, 8 * PG, 3, to]), to as isize);
    want!(bad, "larger and moved", smaps(to, 8 * PG), Smaps { n: 1, rss: 32, locked: 32, anon: 32 });
    want!(bad, "VmLck", vmlck(), 32);
    want!(bad, "the byte", peek(to), 9);
    want!(bad, "mremap to less", sc(libc::SYS_mremap, &[to, 8 * PG, 3 * PG, 0]), to as isize);
    want!(bad, "VmLck then", vmlck(), 12);
    // In place, into the space that was given back.
    want!(bad, "mremap in place", sc(libc::SYS_mremap, &[to, 3 * PG, 6 * PG, 0]), to as isize);
    want!(bad, "larger in place", smaps(to, 6 * PG), Smaps { n: 1, rss: 24, locked: 24, anon: 24 });
    bad
}

/// MREMAP_DONTUNMAP takes the lock along: the pages count once and what stays behind is not locked. With a limit of 4 pages, all of
/// which are in use.
fn dontunmap() -> c_int {
    // MREMAP_MAYMOVE | MREMAP_DONTUNMAP
    const FLAGS: usize = 1 | 4;
    let mut bad = 0;
    for (name, flags) in [("mlock", 0), ("mlock2 on fault", ONFAULT)] {
        let a = area(4);
        want!(bad, name, mlock2(a, 4 * PG, flags), 0);
        for i in 0..4 { poke(a + i * PG, 9); }
        let to = sc(libc::SYS_mremap, &[a, 4 * PG, 4 * PG, FLAGS]);
        if to <= 0 || to as usize == a { say!("  {}: mremap {}\n", name, to); return bad + 1; }
        let to = to as usize;
        want!(bad, "VmLck", vmlck(), 16);
        want!(bad, "the new place", smaps(to, 4 * PG), Smaps { n: 1, rss: 16, locked: 16, anon: 16 });
        want!(bad, "the old one", smaps(a, 4 * PG), Smaps { n: 1, ..Default::default() });
        want!(bad, "the bytes", [peek(to), peek(to + 3 * PG), peek(a), peek(a + 3 * PG)], [9, 9, 0, 0]);
        poke(a, 1);
        want!(bad, "the old one in use", smaps(a, 4 * PG).locked, 0);
        want!(bad, "MADV_DONTNEED on the old one", madvise(a, 4 * PG, libc::MADV_DONTNEED as usize), 0);
        want!(bad, "MADV_DONTNEED on the new one", madvise(to, 4 * PG, libc::MADV_DONTNEED as usize), e(libc::EINVAL));
        want!(bad, "one more page", mlock(a, PG), e(libc::ENOMEM));
        munmap(a, 4 * PG);
        want!(bad, "VmLck without the old one", vmlck(), 16);
        munmap(to, 4 * PG);
        want!(bad, "VmLck at the end", vmlck(), 0);
    }
    bad
}

/// Locked private pages of a file get their copies when they become writable, not at the first write: of a file on tmpfs, and of
/// one on disk (this program).
fn protect() -> c_int {
    let mut bad = 0;
    let Some((tmp, path)) = make_file("/tmp", "mlock", 4 * PG) else { return 94 };
    unlink(&path);
    for (name, fd) in [("tmpfs", tmp), ("disk", open("/proc/self/exe", libc::O_RDONLY, 0))] {
        let m = mmap(0, 4 * PG, libc::PROT_READ, libc::MAP_PRIVATE, fd);
        if m < 0 { say!("  {}: mmap {}\n", name, m); return 95; }
        let m = m as usize;
        want!(bad, name, mlock(m, 2 * PG), 0);
        want!(bad, name, sc(libc::SYS_mprotect, &[m, 4 * PG, RW as usize]), 0);
        want!(bad, name, smaps(m, 2 * PG).anon, 8);
        want!(bad, name, smaps(m + 2 * PG, 2 * PG).anon, 0);
        want!(bad, name, vmlck(), 8);
        munmap(m, 4 * PG);
    }
    bad
}

/// What cannot be mapped because of the limit (8 pages) takes nothing away.
fn fixed_refused() -> c_int {
    let mut bad = 0;
    let a = area(9);
    poke(a, 7);
    let fixed = ANON | libc::MAP_FIXED;
    want!(bad, "9 pages in their place", mmap(a, 9 * PG, RW, fixed | libc::MAP_LOCKED, -1), e(libc::EAGAIN));
    want!(bad, "what is there", peek(a), 7);
    want!(bad, "VmLck", vmlck(), 0);
    want!(bad, "8 pages in their place", mmap(a, 8 * PG, RW, fixed | libc::MAP_LOCKED, -1), a as isize);
    want!(bad, "what is there then", peek(a), 0);
    want!(bad, "VmLck then", vmlck(), 32);
    bad
}

#[inline(never)]
fn deep(n: usize, f: &mut dyn FnMut()) {
    let mut b = [0u8; 4096];
    poke(b.as_mut_ptr() as usize, n as u8);
    if n == 0 { f() } else { deep(n - 1, f) }
    std::hint::black_box(&b);
}

/// The used part of a stack counts, however large it is.
fn stack_used() -> c_int {
    let mut bad = 0;
    want!(bad, "mlockall", mlockall(libc::MCL_CURRENT), 0);
    let before = vmlck();
    let mut after = 0;
    munlockall();
    deep(200, &mut || {
        want!(bad, "mlockall, deep in the stack", mlockall(libc::MCL_CURRENT), 0);
        after = vmlck();
    });
    // The first 132 KiB counted before.
    if after < before + 600 { say!("  VmLck: {}, before 800 KiB of stack {}\n", after, before); bad += 1; }
    bad
}

/// Where the stack is mapped.
fn stack_place() -> Option<(usize, usize)> {
    let maps = std::fs::read_to_string("/proc/self/maps").unwrap_or_default();
    let mut ends = maps.lines().find(|l| l.ends_with("[stack]"))?.split(['-', ' ']).map(|h| usize::from_str_radix(h, 16).ok());
    Some((ends.next()??, ends.next()??))
}

/// The locked stack moved and made smaller: the limit is for the pages that are left, not for those it had. As `stack_replaced`
/// this needs a libc whose threads reserve little.
fn stack_shrunk() -> c_int {
    let Some((from, top)) = stack_place() else { return 94 };
    let to = area(4);
    let _ = std::thread::spawn(move || {
        let mut bad = 0;
        want!(bad, "mlockall", mlockall(libc::MCL_CURRENT), 0);
        // MREMAP_MAYMOVE | MREMAP_FIXED
        want!(bad, "mremap", sc(libc::SYS_mremap, &[from, top - from, 4 * PG, 3, to]), to as isize);
        let s = smaps(to, 4 * PG);
        want!(bad, "the pages that are left", (s.n, s.locked), (1, 16));
        exit_(bad)
    }).join();
    96
}

/// What is mapped in place of the stack counts in full, whichever of its pages are in use. Built with glibc this
/// fails on Linux: what malloc reserves for the thread is over the limit by itself.
fn stack_replaced() -> c_int {
    let Some((_, top)) = stack_place() else { return 94 };
    // The thread ends the process: its first thread has no stack to return to.
    let _ = std::thread::spawn(move || {
        let mut bad = 0;
        let put = |pages: usize| {
            let at = top - pages * PG;
            if mmap(at, pages * PG, RW, ANON | libc::MAP_FIXED, -1) != at as isize { exit_(95); }
            poke(at, 1);
            at
        };
        put(2 * PLENTY);
        want!(bad, "mlockall with more than the limit there", mlockall(libc::MCL_CURRENT), e(libc::ENOMEM));
        want!(bad, "VmLck after it", vmlck(), 0);
        munmap(top - 2 * PLENTY * PG, 2 * PLENTY * PG);
        let at = put(256);
        want!(bad, "mlockall", mlockall(libc::MCL_CURRENT), 0);
        let all = vmlck();
        want!(bad, "munlock", munlock(at, 256 * PG), 0);
        want!(bad, "what the mapping counted for", all - vmlck(), 1024);
        exit_(bad)
    }).join();
    96
}

/// Run `f(0)` to `f(n - 1)` at the same time, started together, and add up what they return.
fn together(n: usize, f: impl Fn(usize) -> c_int + Sync) -> c_int {
    let gate = std::sync::Barrier::new(n);
    std::thread::scope(|s| {
        let t: Vec<_> = (0..n).map(|i| { let (gate, f) = (&gate, &f); s.spawn(move || { gate.wait(); f(i) }) }).collect();
        t.into_iter().map(|t| t.join().unwrap_or(1)).sum()
    })
}

/// 1 and a message if more than `pages` are locked.
fn above(what: &str, pages: usize) -> c_int {
    let v = vmlck();
    if (0..=(pages * PG / 1024) as i64).contains(&v) { return 0; }
    say!("  {}: VmLck {}\n", what, v);
    1
}

/// Four threads let locked mappings grow at the same time, with a limit of 64 pages: only one can have 40.
fn race_mremap() -> c_int {
    const MAYMOVE: usize = 1;
    together(4, |_| {
        let mut a = area(1);
        if mlock(a, PG) != 0 { return 1; }
        for _ in 0..300 {
            let r = sc(libc::SYS_mremap, &[a, PG, 40 * PG, MAYMOVE]);
            if above("mremap", 64) != 0 { return 1; }
            if r == e(libc::EAGAIN) { continue; }
            if r < 0 { say!("  mremap: {}\n", r); return 1; }
            a = r as usize;
            if sc(libc::SYS_mremap, &[a, 40 * PG, PG, 0]) != a as isize { say!("  mremap to less\n"); return 1; }
        }
        0
    })
}

/// A growing break under mlockall(MCL_FUTURE) against mlock in another thread, 40 pages each with a limit of 64.
fn race_brk() -> c_int {
    let a = area(40);
    let ready = std::sync::Barrier::new(2);
    together(2, |i| {
        // Both threads have their stacks by now.
        if i == 0 && mlockall(libc::MCL_FUTURE) != 0 { return 1; }
        ready.wait();
        let old = sc(libc::SYS_brk, &[0]);
        for _ in 0..500 {
            if i == 0 {
                let r = sc(libc::SYS_brk, &[old as usize + 40 * PG]);
                if above("brk", 64) != 0 { return 1; }
                if r != old && r != old + (40 * PG) as isize { say!("  brk: {:#x}, from {:#x}\n", r, old); return 1; }
                sc(libc::SYS_brk, &[old as usize]);
            } else {
                let r = mlock(a, 40 * PG);
                if above("mlock", 64) != 0 { return 1; }
                if r != 0 && r != e(libc::ENOMEM) { say!("  mlock: {}\n", r); return 1; }
                munlock(a, 40 * PG);
            }
        }
        0
    })
}

/// How long a race goes on for what it has to see. A host that stops one of the CPUs lets the other thread use up its rounds alone.
const RACE_AT_MOST: std::time::Duration = std::time::Duration::from_secs(20);

/// New mappings of 40 pages that are locked at once, made by `map`, against mlock of 40 others, with a limit of 64. 500 rounds each,
/// and more until both got through.
fn race_new(what: &str, future: bool, map: impl Fn() -> isize + Sync, unmap: impl Fn(usize) + Sync) -> c_int {
    let a = area(40);
    let ready = std::sync::Barrier::new(2);
    let (made, held) = (std::sync::atomic::AtomicUsize::new(0), std::sync::atomic::AtomicUsize::new(0));
    let bad = together(2, |i| {
        // Both threads have their stacks by now.
        if i == 0 && future && mlockall(libc::MCL_FUTURE) != 0 { return 1; }
        ready.wait();
        let (t, mut round) = (std::time::Instant::now(), 0);
        while round < 500 || (made.load(Relaxed) == 0 || held.load(Relaxed) == 0) && t.elapsed() < RACE_AT_MOST {
            round += 1;
            if i == 0 {
                let r = map();
                if above(what, 64) != 0 { return 1; }
                if r == e(libc::EAGAIN) { continue; }
                if r < 0 { say!("  {}: {}\n", what, r); return 1; }
                made.fetch_add(1, Relaxed);
                unmap(r as usize);
            } else {
                let r = mlock(a, 40 * PG);
                if above("mlock", 64) != 0 { return 1; }
                if r == e(libc::ENOMEM) { continue; }
                if r != 0 { say!("  mlock: {}\n", r); return 1; }
                held.fetch_add(1, Relaxed);
                munlock(a, 40 * PG);
            }
        }
        0
    });
    if made.load(Relaxed) == 0 || held.load(Relaxed) == 0 { say!("  {} {}, mlock {}: one never got through\n", what, made.load(Relaxed), held.load(Relaxed)); return bad + 1; }
    bad
}

fn race_mmap() -> c_int {
    race_new("mmap", false, || mmap(0, 40 * PG, RW, ANON | libc::MAP_LOCKED, -1), |m| { munmap(m, 40 * PG); })
}

fn race_shmat() -> c_int {
    let id = sc(libc::SYS_shmget, &[0, 40 * PG, 0o600]);
    if id < 0 { say!("  shmget: {}\n", id); return 1; }
    let bad = race_new("shmat", true, || sc(libc::SYS_shmat, &[id as usize, 0, 0]), |m| { sc(libc::SYS_shmdt, &[m]); });
    sc(libc::SYS_shmctl, &[id as usize, libc::IPC_RMID as usize, 0]);
    bad
}

/// MADV_DONTNEED over many pages against mlock of the last ones: what is written after mlock has returned stays there until
/// munlock, also when the lock came while the call was at work on the pages before them.
fn race_madvise() -> c_int {
    const FRONT: usize = 8 * 1024;
    const LAST: usize = 16;
    let a = area(FRONT + LAST);
    let last = a + FRONT * PG;
    let done = std::sync::atomic::AtomicBool::new(false);
    let refused = std::sync::atomic::AtomicUsize::new(0);
    let bad = together(2, |i| {
        let mut bad = 0;
        if i == 0 {
            let (t, mut round) = (std::time::Instant::now(), 0);
            while round < 60 || refused.load(Relaxed) == 0 && t.elapsed() < RACE_AT_MOST {
                round += 1;
                for p in 0..FRONT { poke(a + p * PG, 1); }
                let r = madvise(a, (FRONT + LAST) * PG, libc::MADV_DONTNEED as usize);
                if r == e(libc::EINVAL) { refused.fetch_add(1, Relaxed); } else if r != 0 { say!("  madvise: {}\n", r); bad += 1; }
                // Before the lock or without one, the front went.
                if peek(a) != 0 || peek(last - PG) != 0 { say!("  madvise left pages before the lock\n"); bad += 1; }
                if bad != 0 { break; }
            }
            done.store(true, Relaxed);
            return bad;
        }
        let mut round = 0usize;
        while !done.load(Relaxed) && bad == 0 {
            round += 1;
            let v = (round % 250) as u8 + 1;
            if mlock(last, LAST * PG) != 0 { say!("  mlock\n"); return 1; }
            for p in 0..LAST { poke(last + p * PG, v); }
            // Long enough for a madvise that has begun to come this far; every look is a check.
            let t = std::time::Instant::now();
            while t.elapsed().as_micros() < 200 + (round % 7) as u128 * 300 {
                if (0..LAST).any(|p| peek(last + p * PG) != v) { say!("  round {}: locked pages were dropped\n", round); bad += 1; break; }
            }
            munlock(last, LAST * PG);
        }
        bad
    });
    if refused.load(Relaxed) == 0 { say!("  madvise never met the lock\n"); return bad + 1; }
    bad
}

/// Two threads lock 1500 mappings of one page each, with a limit of 2000 pages. On Linux one of them succeeds. Here both may fail,
/// each with a part locked.
fn race_many() -> c_int {
    const N: usize = 1500;
    let a = area(2 * N);
    for i in (0..2 * N).step_by(2) {
        if sc(libc::SYS_mprotect, &[a + i * PG, PG, libc::PROT_READ as usize]) != 0 { return 95; }
    }
    for _ in 0..20 {
        let won = std::sync::atomic::AtomicUsize::new(0);
        let bad = together(2, |i| {
            let r = mlock(a + i * N * PG, N * PG);
            if r == 0 { won.fetch_add(1, Relaxed); }
            else if r != e(libc::ENOMEM) { say!("  mlock: {}\n", r); return 1; }
            above("mlock", 2000)
        });
        if bad != 0 { return bad; }
        let won = won.load(Relaxed);
        if won > 1 { say!("  both locked {} pages\n", N); return 1; }
        if won == 1 && vmlck() < (N * PG / 1024) as i64 { say!("  VmLck {} with {} pages locked\n", vmlck(), N); return 1; }
        if munlock(a, 2 * N * PG) != 0 || vmlck() != 0 { say!("  VmLck after munlock: {}\n", vmlck()); return 1; }
    }
    0
}

pub fn cases() {
    case("mlock_errors", 0, errors);
    case("mlock_limit", 8, limits);
    case("mlock_ranges", 64, ranges);
    case("mlock_split_merge", 64, split_merge);
    case("mlock_onfault", 64, onfault);
    case("mlock_map_locked", 64, map_locked);
    case("mlock_all_current", PLENTY, all_current);
    case("mlock_all_future", PLENTY, all_future);
    case("mlock_fork", PLENTY, forked);
    case("mlock_exec", PLENTY, execed);
    case("mlock_madvise", 64, advice);
    case("mlock_mremap", 64, resized);
    case("mlock_mremap_dontunmap", 4, dontunmap);
    case("mlock_mprotect", 64, protect);
    case("mlock_fixed_refused", 8, fixed_refused);
    case("mlock_stack_used", PLENTY, stack_used);
    case("mlock_stack_replaced", PLENTY, stack_replaced);
    case("mlock_stack_shrunk", PLENTY, stack_shrunk);
    case("mlock_race_mremap", 64, race_mremap);
    case("mlock_race_brk", 64, race_brk);
    case("mlock_race_mmap", 64, race_mmap);
    case("mlock_race_shmat", 64, race_shmat);
    case("mlock_race_madvise", 64, race_madvise);
    case("mlock_race_many", 2000, race_many);
}
