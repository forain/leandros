//! `oomtest procseq` (lane procbuf): /proc files whose text grows with the system are made in page-sized pieces.
//!
//! Checked: small, large and positioned reads give the same text; a map list with thousands of entries is complete and in order,
//! also while mappings come and go; long argument lists, environments and mount tables are not cut; a fanotify reader with a
//! huge or a small buffer gets every event; and, with the boot knob `kmem.failinj=1`, no file needs more than two pages in a row
//! (`size 8193`), and a refused allocation is ENOMEM or a shorter read, never a kernel panic (`size 4096`, `nth N`).
//! `oomtest procbench` times the reads.

use std::ffi::{c_char, CString};
use std::io::{BufRead, BufReader, Write};
use std::time::Instant;

extern "C" {
    fn open(path: *const c_char, flags: i32, mode: u32) -> i32;
    fn read(fd: i32, buf: *mut u8, n: usize) -> isize;
    fn pread(fd: i32, buf: *mut u8, n: usize, off: i64) -> isize;
    fn lseek(fd: i32, off: i64, wh: i32) -> i64;
    fn write(fd: i32, buf: *const u8, n: usize) -> isize;
    fn close(fd: i32) -> i32;
    fn mmap(addr: *mut u8, len: usize, prot: i32, flags: i32, fd: i32, off: i64) -> *mut u8;
    fn munmap(addr: *mut u8, len: usize) -> i32;
    fn mprotect(addr: *mut u8, len: usize, prot: i32) -> i32;
    fn socket(d: i32, t: i32, p: i32) -> i32;
    fn bind(fd: i32, a: *const u8, l: u32) -> i32;
    fn setrlimit(res: i32, lim: *const [u64; 2]) -> i32;
    fn mount(src: *const c_char, tgt: *const c_char, fs: *const c_char, flags: u64, data: *const std::ffi::c_void) -> i32;
    fn umount2(tgt: *const c_char, fl: i32) -> i32;
    fn fanotify_init(flags: u32, evflags: u32) -> i32;
    fn fanotify_mark(fd: i32, flags: u32, mask: u64, dirfd: i32, path: *const c_char) -> i32;
    fn pause() -> i32;
    fn fork() -> i32;
    fn _exit(code: i32) -> !;
    fn waitpid(pid: i32, st: *mut i32, opt: i32) -> i32;
    fn mremap(addr: *mut u8, old: usize, new: usize, flags: i32, ...) -> *mut u8;
    fn syscall(nr: i64, ...) -> i64;
    fn __errno_location() -> *mut i32;
}

const ENOMEM: i32 = 12;
const KNOB: &str = "/proc/sys/vm/kfail";
const PG: usize = 4096;

fn err() -> i32 { unsafe { *__errno_location() } }
fn fd_of(path: &str) -> Result<i32, i32> {
    let c = CString::new(path).unwrap();
    let fd = unsafe { open(c.as_ptr(), 0o2000000, 0) };
    if fd < 0 { Err(err()) } else { Ok(fd) }
}
/// The rest of `fd` with reads of `size` bytes into memory the caller already has (no allocation in here).
fn drain_into(fd: i32, size: usize, out: &mut [u8]) -> Result<usize, i32> {
    let mut n = 0;
    loop {
        let k = size.min(out.len() - n);
        let r = unsafe { read(fd, out.as_mut_ptr().add(n), k) };
        if r < 0 { return Err(err()); }
        if r == 0 { return Ok(n); }
        n += r as usize;
    }
}
fn whole(path: &str, size: usize) -> Result<Vec<u8>, i32> {
    let fd = fd_of(path)?;
    let mut b = vec![0u8; 16 << 20];
    let r = drain_into(fd, size, &mut b);
    unsafe { close(fd); }
    r.map(|n| { b.truncate(n); b })
}

/// A process with a known, unchanging map: `n` one-page mappings with alternating protection, side by side.
struct Mapped { child: std::process::Child, base: usize }
fn mapped_child(n: usize) -> Option<Mapped> { spawn_child(&n.to_string()) }
fn spawn_child(what: &str) -> Option<Mapped> {
    let mut child = std::process::Command::new("/proc/self/exe").args(["procseq-child", what])
        .stdin(std::process::Stdio::piped()).stdout(std::process::Stdio::piped()).spawn().ok()?;
    let mut l = String::new();
    BufReader::new(child.stdout.as_mut()?).read_line(&mut l).ok()?;
    Some(Mapped { child, base: usize::from_str_radix(l.trim(), 16).ok()? })
}
impl Drop for Mapped { fn drop(&mut self) { let _ = self.child.kill(); let _ = self.child.wait(); } }

/// `oomtest procseq-child <n>`: make the mappings, print where, wait to be killed.
pub fn child(args: &[String]) -> ! {
    if args.first().is_some_and(|a| a == "churn") { churn(); }
    if args.first().is_some_and(|a| a == "deep") { deep(); }
    if args.first().is_some_and(|a| a == "steps") { steps(); }
    let n: usize = args.first().and_then(|a| a.parse().ok()).unwrap_or(0);
    let p = unsafe { mmap(std::ptr::null_mut(), (n + 2) * PG, 0, 0x22, -1, 0) };
    for i in 0..n {
        let a = unsafe { p.add((i + 1) * PG) };
        if unsafe { mprotect(a, PG, if i % 2 == 0 { 1 } else { 3 }) } != 0 { println!("mprotect: errno {}", err()); std::process::exit(1); }
        if i % 2 == 1 { unsafe { a.write(1); } }
    }
    println!("{:x}", p as usize + PG);
    loop { unsafe { pause(); } }
}

fn ranges(t: &[u8]) -> Result<Vec<(usize, usize)>, String> {
    let s = std::str::from_utf8(t).map_err(|_| "not text".to_string())?;
    if !s.is_empty() && !s.ends_with('\n') { return Err("the last line is cut".into()); }
    s.lines().map(|l| {
        let (r, rest) = l.split_once(' ').ok_or(format!("bad line {l:?}"))?;
        let (a, b) = r.split_once('-').ok_or(format!("bad range {l:?}"))?;
        if rest.len() < 20 { return Err(format!("short line {l:?}")); }
        Ok((usize::from_str_radix(a, 16).map_err(|_| l.to_string())?, usize::from_str_radix(b, 16).map_err(|_| l.to_string())?))
    }).collect()
}

/// Failures, printed at once: a kernel panic later in the test must not hide them.
struct Bad(u32);
impl Bad { fn push(&mut self, m: String) { println!("procseq: FAIL {m}"); self.0 += 1; } }

pub fn run() -> u32 {
    let mut bad = Bad(0);
    unsafe { setrlimit(7, &[4096, 4096]); }
    const N: usize = 4000;
    let Some(m) = mapped_child(N) else { println!("procseq: FAIL no child"); return 1 };
    let dir = format!("/proc/{}", m.child.id());

    // 1. the same text whatever the read size, and at any position
    for (f, small) in [("maps", 1usize), ("smaps", 100), ("smaps_rollup", 1), ("cmdline", 1), ("environ", 1), ("mountinfo", 1), ("mounts", 1), ("cgroup", 1)] {
        let p = format!("{dir}/{f}");
        let all = match whole(&p, 4 << 20) { Ok(a) => a, Err(e) => { bad.push(format!("{f}: errno {e}")); continue; } };
        if all.is_empty() { bad.push(format!("{f}: empty")); continue; }
        for size in [small, 100, 4095, 4096, 65536] {
            match whole(&p, size) { Ok(b) if b == all => {} Ok(b) => bad.push(format!("{f}: {} bytes with reads of {size}, {} at once", b.len(), all.len())), Err(e) => bad.push(format!("{f}: reads of {size}: errno {e}")) }
        }
        let Ok(fd) = fd_of(&p) else { continue };
        let mut b = [0u8; 333];
        for k in 0..60usize {
            let off = (k * 7919 * 131) % (all.len() + 40);
            let want = &all[off.min(all.len())..(off + 333).min(all.len())];
            let r = unsafe { if k % 2 == 0 { pread(fd, b.as_mut_ptr(), 333, off as i64) } else { lseek(fd, off as i64, 0); read(fd, b.as_mut_ptr(), 333) } };
            if r < 0 || &b[..r as usize] != want { bad.push(format!("{f}: read at {off} gave {r}, want {}", want.len())); break; }
        }
        unsafe { close(fd); }
        println!("procseq: {f} {} bytes", all.len());
    }

    // 2. thousands of mappings: every line is there, once, exactly as before
    match whole(&format!("{dir}/maps"), 8192) {
        Ok(t) => {
            let want: String = (0..N).map(|i| { let a = m.base + i * PG; format!("{:08x}-{:08x} r{}-p 00000000 00:00 0\n", a, a + PG, if i % 2 == 0 { '-' } else { 'w' }) }).collect();
            let s = String::from_utf8_lossy(&t);
            if s.matches(want.as_str()).count() != 1 { bad.push(format!("maps: the {N} mappings are not listed once and in order ({} lines)", s.lines().count())); }
            match ranges(&t) { Ok(v) => if !v.windows(2).all(|w| w[0].1 <= w[1].0) { bad.push("maps: not in address order".into()) }, Err(e) => bad.push(format!("maps: {e}")) }
            let exe = std::fs::read_link("/proc/self/exe").map(|p| p.display().to_string()).unwrap_or_default();
            if !s.lines().any(|l| l.len() > 73 && l[73..] == exe && &l[72..73] == " ") { bad.push(format!("maps: no line names {exe} in column 74")); }
            if !s.lines().any(|l| l.ends_with(" [stack]")) { bad.push("maps: no [stack]".into()); }
        }
        Err(e) => bad.push(format!("maps: errno {e}")),
    }
    match whole(&format!("{dir}/smaps"), 1 << 20) {
        Ok(t) => {
            let s = String::from_utf8_lossy(&t);
            let heads = s.lines().filter(|l| l.contains(" 00:00 0")).count();
            let size = s.lines().filter(|l| l.starts_with("Size:")).count();
            let one = format!("{:08x}-{:08x} rw-p 00000000 00:00 0\nSize:                  4 kB\nKernelPageSize:        4 kB\nMMUPageSize:           4 kB\nRss:                   4 kB\nPss:                   4 kB\n", m.base + PG, m.base + 2 * PG);
            if heads != size || heads < N || !s.contains(&one) { bad.push(format!("smaps: {heads} mappings, {size} Size lines, exact block {}", s.contains(&one))); }
        }
        Err(e) => bad.push(format!("smaps: errno {e}")),
    }

    // 3. the list changes during the read
    if let Err(e) = changing() { bad.push(e); }
    if let Err(e) = stepped() { bad.push(e); }

    // 4. nothing is cut: 200 KiB of arguments and environment, a long mount table
    {
        let big = "a".repeat(100_000);
        let c = std::process::Command::new("/proc/self/exe").args(["procseq-child", "1", &big, &big]).stdout(std::process::Stdio::null()).env("BIGA", &big).env("BIGB", &big).spawn();
        match c {
            Ok(mut c) => {
                std::thread::sleep(std::time::Duration::from_millis(300));
                if c.try_wait().ok().flatten().is_none() {
                    for f in ["cmdline", "environ"] {
                        match whole(&format!("/proc/{}/{f}", c.id()), 65536) { Ok(t) if t.iter().filter(|&&b| b == b'a').count() >= 200_000 && t.last() == Some(&0) => {} Ok(t) => bad.push(format!("{f}: only {} bytes of 200 KiB", t.len())), Err(e) => bad.push(format!("{f}: errno {e}")) }
                    }
                } else { bad.push("the long command line did not stay up".into()); }
                let _ = c.kill(); let _ = c.wait();
            }
            Err(e) => bad.push(format!("long command line: {e}")),
        }
    }
    let mounts: Vec<CString> = (0..200).map(|i| CString::new(format!("/tmp/procseq.mnt/a_directory_with_a_long_name_{i:04}")).unwrap()).collect();
    let mut made = 0;
    for c in &mounts {
        let _ = std::fs::create_dir_all(c.to_str().unwrap());
        if unsafe { mount(c"none".as_ptr(), c.as_ptr(), c"tmpfs".as_ptr(), 0, std::ptr::null()) } != 0 { bad.push(format!("mount {made}: errno {}", err())); break; }
        made += 1;
    }
    for f in ["/proc/self/mountinfo", "/proc/self/mounts", "/proc/mounts", "/etc/mtab"] {
        match whole(f, 1000) { Ok(t) => { let k = String::from_utf8_lossy(&t).matches("a_directory_with_a_long_name_").count(); if k != made { bad.push(format!("{f}: {k} of {made} mounts")); } } Err(e) => bad.push(format!("{f}: errno {e}")) }
    }

    // 5. a fanotify reader with any buffer size
    if let Err(e) = fanotify() { bad.push(e); }

    // 6. no two pages in a row, then no page at all
    if std::fs::write(KNOB, "0\n").is_err() { bad.push(format!("{KNOB} is missing (boot with kmem.failinj=1)")); } else { inject(&dir, &mut bad); }

    for c in &mounts[..made] { unsafe { umount2(c.as_ptr(), 2); } }
    let _ = std::fs::remove_dir_all("/tmp/procseq.mnt");
    if bad.0 == 0 { println!("procseq: PASS"); 0 } else { println!("procseq: {} checks failed", bad.0); 1 }
}

const MARKS: usize = 600;
/// `oomtest procseq-child churn`: fixed one-page markers, and the holes between them filled and emptied for ever, which splits and
/// merges neighbours. A process of its own that allocates nothing here: a hole must not become part of anybody's heap.
fn churn() -> ! {
    let base = unsafe { mmap(std::ptr::null_mut(), 2 * MARKS * PG, 0, 0x22, -1, 0) } as usize;
    println!("{base:x}");
    for i in 0..MARKS { unsafe { munmap((base + (2 * i + 1) * PG) as *mut u8, PG); mprotect((base + 2 * i * PG) as *mut u8, PG, 1); } }
    let mut k = 0usize;
    loop {
        let a = (base + (2 * (k * 7 % MARKS) + 1) * PG) as *mut u8;
        unsafe {
            if k / MARKS % 2 == 0 { mmap(a, PG, if k % 3 == 0 { 1 } else { 3 }, 0x32, -1, 0); } else { munmap(a, PG); }
        }
        k += 1;
    }
}

/// `oomtest procseq-child deep`: 600 one-page mappings, and in their middle a file whose path, seen from outside its chroot, is
/// longer than PATH_MAX.
fn deep() -> ! {
    let chain = |root: &str, n: usize| (0..n).fold(root.to_string(), |p, i| format!("{p}/{}{i:02}", "d".repeat(198)));
    let run = || -> std::io::Result<usize> {
        let outer = chain("/root/procseq.deep", 11);
        std::fs::create_dir_all(&outer)?;
        std::os::unix::fs::chroot(&outer)?;
        std::env::set_current_dir("/")?;
        let inner = chain("", 11);
        std::fs::create_dir_all(&inner)?;
        std::fs::write(format!("{inner}/file"), [7u8; PG])?;
        let f = std::fs::File::open(format!("{inner}/file"))?;
        let p = unsafe { mmap(std::ptr::null_mut(), 601 * PG, 0, 0x22, -1, 0) } as usize;
        for i in 0..601 { if i != 300 { unsafe { mprotect((p + i * PG) as *mut u8, PG, if i % 2 == 0 { 1 } else { 3 }); } } }
        let m = unsafe { mmap((p + 300 * PG) as *mut u8, PG, 1, 0x12, std::os::fd::AsRawFd::as_raw_fd(&f), 0) };
        if m as isize == -1 { return Err(std::io::Error::last_os_error()); }
        Ok(p)
    };
    match run() { Ok(p) => println!("{p:x}"), Err(e) => { println!("deep: {e}"); std::process::exit(1); } }
    loop { unsafe { pause(); } }
}

const LOW: usize = 400;
const STEPS: usize = 500;
/// `oomtest procseq-child steps`: 400 one-page mappings side by side below the program, so that the heap is not in the first pieces
/// of the text, and 500 with holes between them far above it; then one change of the address space per byte on standard input, answered with `+` or `-`. No allocation in the loop.
fn steps() -> ! {
    // MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED_NOREPLACE
    let p = unsafe { mmap(0x2_0000 as *mut u8, LOW * PG, 1, 0x10_0022, -1, 0) } as usize;
    if p != 0x2_0000 { println!("steps: no room below the program: {p:x}, errno {}", err()); std::process::exit(1); }
    for i in (1..LOW).step_by(2) { unsafe { mprotect((p + i * PG) as *mut u8, PG, 3); } }
    let base = unsafe { mmap(std::ptr::null_mut(), 2 * STEPS * PG, 1, 0x22, -1, 0) } as usize;
    if base as isize == -1 { println!("steps: mmap: errno {}", err()); std::process::exit(1); }
    for i in 0..STEPS { unsafe { munmap((base + (2 * i + 1) * PG) as *mut u8, PG); } }
    println!("{base:x}");
    let (mut low, mut high) = (0, STEPS);
    loop {
        let mut c = 0u8;
        if unsafe { read(0, &mut c, 1) } != 1 { unsafe { _exit(0) } }
        let ok = match c {
            // Free slots at the front of the kernel's table: a fork closes them, so the others move.
            b'h' => { low += 10; (low - 10..low).all(|i| unsafe { munmap((base + 2 * i * PG) as *mut u8, PG) } == 0) }
            b'f' => unsafe { let p = fork(); if p == 0 { _exit(0) } p > 0 && waitpid(p, std::ptr::null_mut(), 0) == p },
            // Grow into the hole behind it: stays where it is. / Longer than the hole: MREMAP_MAYMOVE has to move it, as the next
            // mapping is in the way (one is left out: behind a mapping that moved away there is room).
            b'g' | b'm' => {
                high -= if c == b'g' { 1 } else { 2 };
                let a = base + 2 * high * PG;
                let q = unsafe { mremap(a as *mut u8, PG, if c == b'g' { 2 } else { 3 } * PG, (c == b'm') as i32) } as usize;
                q as isize != -1 && (q == a) == (c == b'g')
            }
            b'b' => unsafe {
                let nr = if cfg!(target_arch = "x86_64") { 12 } else { 214 };
                let old = syscall(nr, 0usize);
                old > (p + LOW * PG) as i64 && syscall(nr, old as usize + 5 * PG) == old + 5 * PG as i64
            },
            _ => false,
        };
        unsafe { write(1, if ok { b"+" } else { b"-" }.as_ptr(), 1); }
    }
}

/// A process that forks, moves or grows a mapping, or grows its heap between two reads of one open maps file: what the file
/// says after that is what a new reader sees, from the first line that was not made yet.
fn stepped() -> Result<(), String> {
    let mut m = spawn_child("steps").ok_or("no child for single steps")?;
    let path = format!("/proc/{}/maps", m.child.id());
    let mut step = |c: u8| -> Result<(), String> {
        let mut r = [0u8];
        m.child.stdin.as_mut().unwrap().write_all(&[c]).map_err(|e| e.to_string())?;
        std::io::Read::read_exact(m.child.stdout.as_mut().unwrap(), &mut r).map_err(|e| e.to_string())?;
        if r[0] == b'+' { Ok(()) } else { Err(format!("step {}: the child could not do it", c as char)) }
    };
    let get = |p: &str| whole(p, 65536).map_err(|e| format!("maps between steps: errno {e}"));
    step(b'b')?; // the heap exists from here on: later steps grow it
    let mut b = vec![0u8; 1 << 20];
    let mut stale = Vec::new();
    for c in *b"fgmbfgmb" {
        // The first read makes one, two or three pieces of at most a page: the lines behind them must be of the present.
        for (first, made) in [(100usize, 1usize), (5000, 2), (10000, 3)] {
            let what = format!("step {} after {first} bytes", c as char);
            step(b'h')?;
            let before = get(&path)?;
            let fd = fd_of(&path).map_err(|e| format!("open: errno {e}"))?;
            let r = unsafe { read(fd, b.as_mut_ptr(), first) };
            if r != first as isize { return Err(format!("{what}: first read {r}, errno {}", err())); }
            step(c)?;
            let n = drain_into(fd, 4096, &mut b[first..]).map_err(|e| format!("{what}: errno {e}"))?;
            unsafe { close(fd); }
            let now = get(&path)?;
            let got = &b[..first + n];
            let old = made * 4096;
            let from = old + got.get(old..).and_then(|t| t.iter().position(|&x| x == b'\n')).ok_or(format!("{what}: only {} bytes", got.len()))? + 1;
            let tail = &got[from..];
            if ranges(got)?.windows(2).any(|w| w[0].1 > w[1].0) { return Err(format!("{what}: out of order")); }
            let start = &tail[..tail.iter().position(|&x| x == b'-').ok_or(format!("{what}: no lines left"))? + 1];
            let cut = |t: &[u8]| t.split_inclusive(|&x| x == b'\n').skip_while(|l| !l.starts_with(start)).collect::<Vec<_>>().concat();
            if tail != cut(&now) { stale.push(what); continue; }
            if (c == b'f') != (cut(&before) == cut(&now)) { return Err(format!("{what}: the change is not where the test needs it")); }
        }
    }
    if !stale.is_empty() { return Err(format!("the rest of an open maps file is not what a new reader sees: {}", stale.join(", "))); }
    println!("procseq: fork, mremap and brk between two reads");
    Ok(())
}

/// The list of a process that maps and unmaps all the time, read in pieces of several sizes.
fn changing() -> Result<(), String> {
    let m = spawn_child("churn").ok_or("no churning child")?;
    let path = format!("/proc/{}/maps", m.child.id());
    let (mut passes, mut sizes) = (0, std::collections::BTreeSet::new());
    let t0 = Instant::now();
    while t0.elapsed().as_secs() < 5 {
        let b = whole(&path, [57, 1000, 4096, 65536][passes % 4]).map_err(|e| format!("maps while it changes: errno {e}"))?;
        passes += 1;
        sizes.insert(b.len());
        let v = ranges(&b)?;
        if let Some(w) = v.windows(2).find(|w| w[0].1 > w[1].0) { return Err(format!("maps while it changes: {:x} after {:x}-{:x}", w[1].0, w[0].0, w[0].1)); }
        for i in 0..MARKS {
            let a = m.base + 2 * i * PG;
            if !v.iter().any(|r| r.0 <= a && a < r.1) { return Err(format!("maps while it changes: marker {i} is missing")); }
        }
    }
    println!("procseq: {passes} passes, {} different lengths while mappings changed", sizes.len());
    if sizes.len() < 2 { return Err("the map list did not change during the test".into()); }
    Ok(())
}

fn fanotify() -> Result<(), String> {
    const EVENTS: usize = 300;
    let dir = "/tmp/procseq.fan";
    let _ = std::fs::create_dir_all(dir);
    for i in 0..EVENTS { std::fs::write(format!("{dir}/f{i}"), b"x").map_err(|e| e.to_string())?; }
    let c = CString::new(dir).unwrap();
    let fan = unsafe { fanotify_init(2, 0) }; // FAN_NONBLOCK
    if fan < 0 { return Err(format!("fanotify_init: errno {}", err())); }
    // FAN_MARK_ADD; FAN_OPEN | FAN_EVENT_ON_CHILD
    if unsafe { fanotify_mark(fan, 1, 0x20 | 0x0800_0000, -100, c.as_ptr()) } != 0 { return Err(format!("fanotify_mark: errno {}", err())); }
    let fire = || for i in 0..EVENTS { let _ = std::fs::File::open(format!("{dir}/f{i}")); };
    let mut big = vec![0u8; 8 << 20];
    let mut take = |len: usize| -> Result<(usize, isize), String> {
        let (mut n, mut last) = (0, 0);
        loop {
            let r = unsafe { read(fan, big.as_mut_ptr(), len) };
            if r <= 0 { return if r < 0 && err() == 11 { Ok((n, last)) } else { Err(format!("fanotify read of {len}: {r}, errno {}", err())) }; }
            if r as usize > len || r % 24 != 0 { return Err(format!("fanotify read of {len} gave {r}")); }
            for e in big[..r as usize].chunks(24) {
                let fd = i32::from_le_bytes(e[16..20].try_into().unwrap());
                if e[4] != 3 || fd < 0 { return Err(format!("fanotify event {e:?}")); }
                unsafe { close(fd); }
                n += 1;
            }
            last = r;
        }
    };
    let mut out = Ok(());
    for len in [8 << 20, 24, 47, 1000] {
        fire();
        match take(len) { Ok((EVENTS, _)) => {} Ok((n, _)) => { out = Err(format!("fanotify reads of {len}: {n} of {EVENTS} events")); break; } Err(e) => { out = Err(e); break; } }
    }
    unsafe { close(fan); }
    // events with file handles: one that does not fit is EINVAL and stays in the queue
    let fan = unsafe { fanotify_init(2 | 0x200, 0) }; // FAN_REPORT_FID
    if out.is_ok() && fan >= 0 && unsafe { fanotify_mark(fan, 1, 0x20 | 0x0800_0000, -100, c.as_ptr()) } == 0 {
        let _ = std::fs::File::open(format!("{dir}/f1"));
        let a = unsafe { read(fan, big.as_mut_ptr(), 24) };
        let e = err();
        let b = unsafe { read(fan, big.as_mut_ptr(), 4096) };
        if a != -1 || e != 22 || b <= 24 { out = Err(format!("fanotify handle event: small read {a} errno {e}, then {b}")); }
    }
    if fan >= 0 { unsafe { close(fan); } }
    let _ = std::fs::remove_dir_all(dir);
    out
}

fn knob(fd: i32, cmd: &str) { unsafe { lseek(fd, 0, 0); write(fd, cmd.as_ptr(), cmd.len()); } }

/// Read `p` to its end with `cmd` armed; after the first ENOMEM there is memory again. The text must be `all`.
fn resumed(p: &str, all: &[u8], kf: i32, cmd: &str, b: &mut [u8], short: &mut u32, late: &mut u32) -> Result<(), String> {
    let fd = fd_of(p).map_err(|e| format!("{p}: errno {e}"))?;
    let mut n = 0;
    let mut other = [0u8; 4096];
    let mut armed = true;
    knob(kf, cmd);
    let end = loop {
        let want = 20000.min(b.len() - n);
        let r = unsafe { read(fd, b.as_mut_ptr().add(n), want) };
        if r < 0 {
            let e = err();
            if !armed || e != ENOMEM { break Err(format!("{p} ({}): errno {e} after {n} bytes", cmd.trim())); }
            if n > 0 { *late += 1; }
            knob(kf, "0\n");
            armed = false;
            continue;
        }
        if r == 0 { break Ok(()); }
        if armed && (r as usize) < want && n + (r as usize) < all.len() { *short += 1; }
        n += r as usize;
    };
    // An `nth` that did not fire is used up here, not by the write that disarms it.
    if armed && cmd.starts_with("nth") { for _ in 0..60 { unsafe { lseek(fd, 0, 0); read(fd, other.as_mut_ptr(), other.len()); } } }
    knob(kf, "0\n");
    unsafe { close(fd); }
    end?;
    if b[..n] == *all { return Ok(()); }
    let at = b[..n].iter().zip(all).position(|(x, y)| x != y).unwrap_or(n.min(all.len()));
    Err(format!("{p} ({}): {n} bytes of {}, different from byte {at} on", cmd.trim(), all.len()))
}

fn inject(dir: &str, bad: &mut Bad) {
    let kf = { let c = CString::new(KNOB).unwrap(); unsafe { open(c.as_ptr(), 2 | 0o2000000, 0) } };
    if kf < 0 { bad.push(format!("{KNOB}: errno {}", err())); return; }
    let mut socks = Vec::new();
    for i in 0..600u16 {
        let fd = unsafe { socket(2, 2, 0) };
        if fd < 0 { break; }
        let mut a = [0u8; 16]; a[0] = 2; a[2..4].copy_from_slice(&(30000 + i).to_be_bytes()); a[4] = 127; a[7] = 1;
        unsafe { bind(fd, a.as_ptr(), 16); }
        socks.push(fd);
    }
    let mut b = vec![0u8; 16 << 20];
    b.fill(1); // present before anything is refused
    let seq = ["maps", "smaps", "smaps_rollup", "environ", "mountinfo"].map(|f| format!("{dir}/{f}"));
    // Requests above 32 KiB are the ones the kernel heap really refuses when memory is fragmented (up to there it waits and kills).
    // Then nothing above two pages, then not even a page. Snapshot files: whole or ENOMEM; the list of sockets is one block.
    for cmd in ["size 32769\n", "size 8193\n", "size 4096\n"] {
        let page = cmd == "size 4096\n";
        for p in &seq {
            let Ok(all) = whole(p, 1 << 20) else { continue };
            let Ok(fd) = fd_of(p) else { continue };
            knob(kf, cmd);
            let r = drain_into(fd, 1 << 20, &mut b);
            knob(kf, "0\n");
            // environ is short: it may fit the kept buffer of a closed handle, and then it needs no page. Its text must be right.
            let fits = p.ends_with("/environ") && r == Ok(all.len()) && b[..all.len()] == all[..];
            if page && r != Err(ENOMEM) && !fits { bad.push(format!("{p}: without a page: {r:?}, want ENOMEM")); }
            if !page && (r != Ok(all.len()) || b[..all.len()] != all[..]) { bad.push(format!("{p} ({}): {r:?}, want {} bytes", cmd.trim(), all.len())); }
            // and it works again on the same descriptor
            unsafe { lseek(fd, 0, 0); }
            if drain_into(fd, 65536, &mut b) != Ok(all.len()) { bad.push(format!("{p}: the read after an ENOMEM is not whole")); }
            unsafe { close(fd); }
        }
        for (f, must) in [("/proc/kmemstat", true), ("/proc/pcsample", true), ("/proc/mounts", true), ("/proc/lockstat", true), ("/proc/lockdep", true),
                          ("/proc/klog", true), ("/sys/fs/cgroup/cgroup.procs", true), ("/proc/kmod_initrd", true), ("/proc/rqhold", false),
                          ("/proc/sysstat", false), ("/proc/pollfds", false), ("/proc/net/udp", false), ("/proc/net/tcp", false), ("/proc/net/unix", false)] {
            let plain = whole(f, 1 << 20).map(|t| t.len());
            if plain == Err(2) { continue; } // not on this machine
            knob(kf, cmd);
            let r = fd_of(f).and_then(|fd| { let r = drain_into(fd, 1 << 20, &mut b); unsafe { close(fd); } r });
            knob(kf, "0\n");
            let refused_ok = page || !must;
            let ok = match r { Ok(n) => n > 0 || plain == Ok(0), Err(e) => e == ENOMEM && refused_ok };
            if !ok { bad.push(format!("{f} ({}): {r:?}, plain read {plain:?}", cmd.trim())); }
        }
    }
    if let Ok(t) = whole("/proc/net/udp", 4096) {
        let k = String::from_utf8_lossy(&t).lines().filter(|l| l.contains(": 0100007F:7")).count();
        if k < socks.len() { bad.push(format!("/proc/net/udp: {k} of {} sockets", socks.len())); }
    }
    for fd in socks { unsafe { close(fd); } }
    // The N-th allocation of a read, one after the other. Harsher than the real allocator, which waits for small requests. A read
    // that needs fewer than N leaves the injection armed: more reads of maps use it up, so that it never hits the write that
    // disarms the knob (the sysctl code takes small blocks it cannot be refused).
    let Ok(spare) = fd_of(&seq[0]) else { bad.push("maps: no descriptor for the sweep".into()); return };
    let Ok(first) = whole(&seq[0], 1 << 20) else { bad.push("maps: no text for the sweep".into()); return };
    let mut refused = 0;
    for p in &seq {
        if !(p.ends_with("/maps") || p.ends_with("/smaps") || p.ends_with("/environ")) { continue; }
        let Ok(all) = whole(p, 1 << 20) else { continue };
        let Ok(fd) = fd_of(p) else { continue };
        for n in 1..60 {
            unsafe { lseek(fd, 0, 0); }
            knob(kf, &format!("nth {n}\n"));
            for (k, (fd, all)) in std::iter::once((fd, &all)).chain(std::iter::repeat_n((spare, &first), 60)).enumerate() {
                if k > 0 { unsafe { lseek(fd, 0, 0); } }
                let r = unsafe { read(fd, b.as_mut_ptr(), 20000) };
                let e = err();
                if r < 0 && e == ENOMEM { refused += 1; continue; }
                if r < 0 { bad.push(format!("{p}: allocation {n} refused: errno {e}")); break; }
                if r == 0 || b[..r as usize] != all[..r as usize] { bad.push(format!("{p}: allocation {n} refused: wrong text")); break; }
            }
            knob(kf, "0\n");
        }
        unsafe { close(fd); }
    }
    // Memory that runs out in the middle of a read, at every point: what was delivered stays, the reads after it (with memory
    // again) go on at the next line, and the whole text is the same.
    let (mut short, mut late) = (0, 0);
    for p in &seq {
        let Ok(all) = whole(p, 1 << 20) else { continue };
        for k in 0..40 {
            if let Err(e) = resumed(p, &all, kf, &format!("size 2048 {k}\n"), &mut b, &mut short, &mut late) { bad.push(e); break; }
        }
    }
    // A mapped file with a name of more than a page (its path goes through a chroot). If only the buffer for such names is refused,
    // the piece fails behind lines that are already made: they must not be lost.
    const DEEP: &str = "/root/procseq.deep";
    let _ = std::fs::remove_dir_all(DEEP);
    match spawn_child("deep") {
        Some(m) => {
            let p = format!("/proc/{}/maps", m.child.id());
            match whole(&p, 1 << 20) {
                Ok(all) if all.split(|&c| c == b'\n').any(|l| l.len() > 4200) => for n in 1..60 {
                    let r = resumed(&p, &all, kf, &format!("nth {n}\n"), &mut b, &mut short, &mut late);
                    if let Err(e) = r { bad.push(e); break; }
                },
                r => bad.push(format!("{p}: no line with a long name, {:?}", r.map(|t| t.len()))),
            }
        }
        None => bad.push("no child with a long file name".into()),
    }
    let _ = std::fs::remove_dir_all(DEEP);
    println!("procseq: {refused} reads got ENOMEM in the sweep; memory gone in the middle: {short} short reads, {late} ENOMEM after text");
    if short == 0 || late == 0 { bad.push("no read was stopped in the middle".into()); }
    if refused == 0 { bad.push("the sweep refused nothing".into()); }
    unsafe { close(spare); }
    unsafe { close(kf); }
}
/// ns per whole read: this process' maps, the maps of a process with 4000 mappings, smaps, and /proc/self/stat.
pub fn bench() {
    let Some(m) = mapped_child(4000) else { return };
    let big = format!("/proc/{}", m.child.id());
    let mut b = vec![0u8; 8 << 20];
    b.fill(1);
    let mut line = "BENCH".to_string();
    for (name, path, size) in [("stat_ns", "/proc/self/stat".to_string(), 4096usize), ("cmdline_ns", "/proc/self/cmdline".into(), 4096), ("maps_ns", "/proc/self/maps".into(), 4096), ("maps64k_ns", "/proc/self/maps".into(), 65536),
                               ("bigmaps4k_ns", format!("{big}/maps"), 4096), ("bigmaps64k_ns", format!("{big}/maps"), 65536), ("bigsmaps64k_ns", format!("{big}/smaps"), 65536), ("mountinfo_ns", "/proc/self/mountinfo".into(), 4096)] {
        let mut v: Vec<u64> = (0..9).map(|_| {
            let (t, mut k) = (Instant::now(), 0u64);
            loop {
                let Ok(fd) = fd_of(&path) else { return 0 };
                let _ = drain_into(fd, size, &mut b);
                unsafe { close(fd); }
                k += 1;
                let e = t.elapsed().as_nanos() as u64;
                if e > 100_000_000 { return e / k; }
            }
        }).collect();
        v.sort_unstable();
        line += &format!(" {name}={}", v[4]);
    }
    // open and close alone: a file of the caller, one of another process, its directory, and a process that is not there.
    let none = (2..=4_194_304).rev().find(|n| !std::path::Path::new(&format!("/proc/{n}")).exists()).unwrap_or(0);
    for (name, path) in [("openself_ns", "/proc/self/stat".to_string()), ("openpid_ns", format!("{big}/stat")), ("opendir_ns", big.clone()), ("opennone_ns", format!("/proc/{none}/stat"))] {
        let path = CString::new(path).unwrap();
        let mut v: Vec<u64> = (0..9).map(|_| {
            let (t, mut k) = (Instant::now(), 0u64);
            loop {
                for _ in 0..64 {
                    let fd = unsafe { open(path.as_ptr(), 0, 0) };
                    // Not what is meant to be timed: 0 says so.
                    if (fd < 0) != (name == "opennone_ns") { return 0; }
                    if fd >= 0 { unsafe { close(fd); } }
                }
                k += 64;
                let e = t.elapsed().as_nanos() as u64;
                if e > 100_000_000 { return e / k; }
            }
        }).collect();
        v.sort_unstable();
        line += &format!(" {name}={}", v[4]);
    }
    println!("{line}");
    let _ = std::io::stdout().flush();
}
