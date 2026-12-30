//! oomtest -- memory exhaustion must never take the kernel down (lane procmem).
//!
//! Run in a small guest (1-2 GiB). Each hostile case runs in a forked
//! supervisor so the OOM killer may take it (or anything it forked) without
//! ending the test:
//!
//!   meas2     -- the same after a process churned 1500 threads (fragmented VMAs)
//!   meas      -- kernel memory per idle forked process (free_pages delta over
//!                300 sleeping children) and the top allocation sites
//!   forkbomb  -- fork sleeping children until fork fails (cap 20000)
//!   hog       -- mmap + touch anonymous memory until killed or ENOMEM
//!   hog_read  -- the same through read(2) from /dev/zero: one kill, a second large process survives
//!   memfd_fault -- pages of a shared memfd mapping touched while a process holds all memory: that one is killed, no SIGBUS
//!   f2fs_dirty -- changed pages of an f2fs file without a mapping are written back before a process is ended for memory
//!   threads   -- spawn parked threads until spawn fails (cap 40000)
//!   bounds    -- user-sized lengths (console read/write/writev, readv, poll/ppoll
//!                nfds, UDP/ICMP sendto, mq_send) are refused with the Linux errno
//!                or a short count, as an unprivileged user; no heap panic
//!   kheap_pressure -- opt-in (runtests `oomkheap`): one process holds anonymous memory down to just above the
//!                reserve while another grows kernel-held memory (TCP socket rings, pipes, epoll items) past
//!                it; the kernel heap hits OOM in a sleepable context (mm slab slow path, sched::oom::on_kalloc_oom):
//!                the hog must be OOM-killed (or the growth refused cleanly), the kernel must stay alive and
//!                free memory must come back to the baseline
//!   sparse_tables -- the kernel's tables for large, hardly touched mappings show in VmPTE, and under memory shortage their owner
//!                is the OOM victim, not a bystander with more resident memory
//!   kslow     -- opt-in (runtests `oomkslow`, boot kmem.failinj=1): the kernel allocator's slow path fires: a small
//!                allocation the buddy cannot serve waits, gets the hog OOM-killed and succeeds; a large one, one made
//!                under a spin lock, and one with the slow path switched off return null without a kill
//!   knofail   -- opt-in (runtests `oomknofail`, boot kmem.failinj=1): the nofail scope (mm::slab::nofail): small requests are served
//!                from the pool (pool used), wait when it is empty (pool empty), a refill that fails is an error and a later one
//!                restores the pool, a context that may not sleep gets the pool only; then the same probes with scopes switched
//!                off must all fail (negative control)
//!   kfail     -- opt-in (boot kmem.failinj=1): kernel-heap allocation failure injection over a syscall corpus (kfail.rs)
//!   ckbuf     -- opt-in (boot kmem.failinj=1): inotify reads and queues, remount and umount with long lists and no block above 32 KiB (ckbuf.rs)
//!   mntgrow   -- opt-in (boot kmem.failinj=1): mounts, namespace copies and fanotify permission events while no block above 32 KiB is to be had (mntgrow.rs)
//!   shares    -- opt-in: tables that all users share: one user takes its part, others still get places (shares.rs)
//!   procseq   -- opt-in (boot kmem.failinj=1): /proc files made in page-sized pieces: maps, smaps, arguments, mount and socket
//!                tables, fanotify reads: same text for any read size, nothing cut, ENOMEM and no panic (procseq.rs); procbench times them
//!   kfrag     -- opt-in (runtests `oomkfrag`): memory fragmented into single pages, then paths that need a large
//!                kernel block (socket table growth, big /proc files, poll over many fds, exec with big args, tmpfs mmap,
//!                a process with over 4096 descriptors, /proc/self/maps with many mappings, epoll over many fds)
//!                must answer with data or ENOMEM, never panic
//!   memcg     -- opt-in (runtests `memcg`, boot memcg=1): memory.max, memory.current, memory.events of cgroups (memcg.rs)
//!   part1 .. part4 -- the cases of a run without arguments in four commands (runtests `oomtest`), see `PARTS`
//!   after     -- init alive, a command still runs, memory came back
//!
//! A case passes when the victim ended with ENOMEM/EAGAIN or SIGKILL (never
//! SIGSEGV, never a hang) and the system carries on. A kernel panic ends the
//! boot, which the harness sees as a missing `OOMTEST:` verdict.
//!
//! Prints `<case>: PASS|FAIL ...` and `OOMTEST: PASS` or `OOMTEST: FAIL n`.
//! While the graphical login runs, init's memory guard ends programs before memory is gone, also those started over ssh. Cases
//! that need the kernel to do it (hog_read, memfd_fault, sparse_tables, f2fs_dirty) then fail; the output says that the guard is
//! on and what it ended. Run it without the graphical login (/etc/leandros/text-login).
//! usage: oomtest [case]    (default: all cases)

mod kfail;
mod limits;
mod memcg;
mod procseq;
mod ckbuf;
mod mntgrow;
mod shares;

use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

extern "C" {
    fn fork() -> i32;
    fn waitpid(pid: i32, status: *mut i32, options: i32) -> i32;
    fn fstat(fd: i32, st: *mut u8) -> i32;
    fn pipe(fds: *mut i32) -> i32;
    fn read(fd: i32, buf: *mut u8, n: usize) -> isize;
    fn write(fd: i32, buf: *const u8, n: usize) -> isize;
    fn pwrite(fd: i32, buf: *const u8, n: usize, off: i64) -> isize;
    fn close(fd: i32) -> i32;
    fn _exit(code: i32) -> !;
    fn ftruncate(fd: i32, len: i64) -> i32;
    fn kill(pid: i32, sig: i32) -> i32;
    fn alarm(seconds: u32) -> u32;
    fn munmap(addr: *mut u8, len: usize) -> i32;
    fn mprotect(addr: *mut u8, len: usize, prot: i32) -> i32;
    fn open(path: *const std::ffi::c_char, flags: i32, mode: u32) -> i32;
    fn unlink(path: *const std::ffi::c_char) -> i32;
    fn mmap(addr: *mut u8, len: usize, prot: i32, flags: i32, fd: i32, off: i64) -> *mut u8;
    fn mremap(old: *mut u8, old_len: usize, new_len: usize, flags: i32, ...) -> *mut u8;
    fn __errno_location() -> *mut i32;
    fn setuid(uid: u32) -> i32;
    fn setgid(gid: u32) -> i32;
    fn fcntl(fd: i32, cmd: i32, ...) -> i32;
    fn writev(fd: i32, iov: *const Iov, cnt: i32) -> isize;
    fn readv(fd: i32, iov: *const Iov, cnt: i32) -> isize;
    fn poll(fds: *mut u8, nfds: u64, timeout: i32) -> i32;
    fn ppoll(fds: *mut u8, nfds: u64, ts: *const [i64; 2], sig: *const u8) -> i32;
    fn socket(domain: i32, ty: i32, proto: i32) -> i32;
    fn sendto(fd: i32, buf: *const u8, len: usize, flags: i32, addr: *const u8, alen: u32) -> isize;
    fn mq_open(name: *const std::ffi::c_char, oflag: i32, mode: u32, attr: *const u8) -> i32;
    fn mq_send(q: i32, msg: *const u8, len: usize, prio: u32) -> i32;
    fn mq_unlink(name: *const std::ffi::c_char) -> i32;
    fn mount(src: *const std::ffi::c_char, tgt: *const std::ffi::c_char, fs: *const std::ffi::c_char, flags: u64, data: *const std::ffi::c_void) -> i32;
    fn umount(tgt: *const std::ffi::c_char) -> i32;
    fn mkdir(p: *const std::ffi::c_char, m: u32) -> i32;
    fn rmdir(p: *const std::ffi::c_char) -> i32;
    fn setrlimit(res: i32, lim: *const [u64; 2]) -> i32;
    fn epoll_create1(flags: i32) -> i32;
    fn epoll_ctl(ep: i32, op: i32, fd: i32, ev: *mut u8) -> i32;
    fn epoll_wait(ep: i32, ev: *mut u8, max: i32, timeout: i32) -> i32;
    fn syscall(n: i64, ...) -> i64;
}

#[repr(C)]
struct Iov { base: *const u8, len: usize }

const ENOMEM: i32 = 12;
const WP_MIB: usize = 384;
const EAGAIN: i32 = 11;
const SIGKILL: i32 = 9;
const SIGSEGV: i32 = 11;
const FORK_CAP: usize = 20000;
const THREAD_CAP: usize = 40000;
const MEAS_PROCS: usize = 300;
/// Pass ceiling for one idle forked process, in KiB of kernel memory (lane
/// procmem: it was ~2.5 MiB before the kernel stack went lazy).
const MAX_PROC_KIB: i64 = 1024;

fn errno() -> i32 { unsafe { *__errno_location() } }
fn pass(c: &str, m: String) -> u32 { println!("{c}: PASS {m}"); 0 }
fn fail(c: &str, m: String) -> u32 { println!("{c}: FAIL {m}"); 1 }

/// `/proc/kmemstat`: (free_pages, total_pages, sites, counters).
struct Kmem { ok: bool, reserve: i64, heap: HashMap<i64, i64>, free: i64, total: i64, sites: HashMap<String, i64>, ctr: HashMap<String, i64> }
fn kmem() -> Kmem {
    // /proc/kmemstat builds its text in a fallible buffer, so under deliberate memory pressure the
    // read can fail with ENOMEM. That is not "free is 0": retry, and flag the sample as unusable if it
    // still fails so the min-free sampler skips it instead of recording a bogus dip to 0.
    let mut s = String::new();
    let mut ok = false;
    for _ in 0..5 {
        match std::fs::read_to_string("/proc/kmemstat") {
            Ok(v) => { s = v; ok = true; break; }
            Err(_) => thread::sleep(Duration::from_millis(5)),
        }
    }
    if !ok { eprintln!("oomtest: /proc/kmemstat read failed"); }
    let mut k = Kmem { ok, reserve: 0, heap: HashMap::new(), free: 0, total: 0, sites: HashMap::new(), ctr: HashMap::new() };
    for l in s.lines() {
        let f: Vec<&str> = l.split_whitespace().collect();
        match f.as_slice() {
            ["free_pages", v] => k.free = v.parse().unwrap_or(0),
            ["reserve_pages", v] => k.reserve = v.parse().unwrap_or(0),
            ["total_pages", v] => k.total = v.parse().unwrap_or(0),
            ["heap", sz, n] => { k.heap.insert(sz.parse().unwrap_or(0), n.parse().unwrap_or(0)); }
            ["site", n, live, _] => { k.sites.insert(n.to_string(), live.parse().unwrap_or(0)); }
            [n, v] if n.starts_with("oom_") || n.starts_with("scattered_heap_") || n.starts_with("fork_nomem") => { k.ctr.insert(n.to_string(), v.parse().unwrap_or(0)); }
            _ => {}
        }
    }
    k
}
fn meminfo(key: &str) -> i64 {
    let s = std::fs::read_to_string("/proc/meminfo").unwrap_or_default();
    s.lines().find(|l| l.starts_with(key)).and_then(|l| l.split_whitespace().nth(1)).and_then(|v| v.parse().ok()).unwrap_or(-1)
}

/// Is init's memory guard at work? It is while the graphical login it started runs.
fn guard_on() -> bool {
    let pid = std::fs::read_to_string("/run/greetd-init.pid").ok().and_then(|s| s.trim().parse::<i32>().ok());
    pid.map_or(false, |p| p > 0 && std::path::Path::new(&format!("/proc/{p}")).exists())
}
/// What the guard has written about its kills.
fn guard_kills() -> Vec<String> {
    let log = std::fs::read("/var/log/greetd.log").unwrap_or_default();
    String::from_utf8_lossy(&log).lines().filter_map(|l| l.find("MEMORY PRESSURE: ").map(|i| l[i..].to_string())).collect()
}

/// Fork a child that blocks reading `rfd` until its write end closes.
fn sleeper(rfd: i32, wfd: i32) -> i32 {
    let p = unsafe { fork() };
    if p == 0 {
        unsafe {
            close(wfd);
            let mut b = 0u8;
            while read(rfd, &mut b, 1) > 0 {}
            _exit(0);
        }
    }
    p
}

fn reap(pid: i32) -> i32 {
    let mut st = 0;
    loop {
        let r = unsafe { waitpid(pid, &mut st, 0) };
        if r == pid { return st; }
        if r < 0 && errno() != 4 { return -1; }
    }
}
fn signaled(st: i32) -> Option<i32> { if st >= 0 && (st & 0x7f) != 0 && (st & 0x7f) != 0x7f { Some(st & 0x7f) } else { None } }

/// Run `f` in a supervisor child; it reports `(count, errno)` through a pipe
/// and exits 0. Returns (wait status, count, errno, seconds).
fn supervised(f: impl FnOnce() -> (usize, i32)) -> (i32, usize, i32, f32) {
    let mut fds = [0i32; 2];
    unsafe { pipe(fds.as_mut_ptr()); }
    let t0 = Instant::now();
    let p = unsafe { fork() };
    if p == 0 {
        unsafe { close(fds[0]); }
        let (n, e) = f();
        let s = format!("{n} {e}");
        unsafe { write(fds[1], s.as_ptr(), s.len()); _exit(0); }
    }
    unsafe { close(fds[1]); }
    let st = reap(p);
    let mut buf = [0u8; 64];
    let n = unsafe { read(fds[0], buf.as_mut_ptr(), 64) };
    unsafe { close(fds[0]); }
    let txt = String::from_utf8_lossy(&buf[..n.max(0) as usize]).to_string();
    let mut it = txt.split_whitespace();
    let cnt = it.next().and_then(|v| v.parse().ok()).unwrap_or(0);
    let er = it.next().and_then(|v| v.parse().ok()).unwrap_or(0);
    (st, cnt, er, t0.elapsed().as_secs_f32())
}

fn verdict(name: &str, st: i32, cnt: usize, er: i32, secs: f32, what: &str) -> u32 {
    let k = kmem();
    let oomk = k.ctr.get("oom_kills").copied().unwrap_or(-1);
    let m = format!("{what}={cnt} errno={er} status={st:#x} oom_kills={oomk} {secs:.1}s");
    match signaled(st) {
        Some(SIGKILL) => pass(name, format!("{m} (killed)")),
        // Near exhaustion a user-space allocation (Vec/Arc/thread spawn) can fail and Rust aborts the
        // process: the process dies, the kernel survives (case_after checks that). Seen once in ~11 runs.
        Some(6) if name == "threads" => pass(name, format!("{m} (aborted on user alloc failure, free_pages={})", k.free)),
        Some(SIGSEGV) => fail(name, format!("{m} (SIGSEGV, not an OOM kill)")),
        Some(s) => fail(name, format!("{m} (signal {s})")),
        None if st == 0 && (er == ENOMEM || er == EAGAIN) => pass(name, format!("{m} (refused)")),
        None if st == 0 && er == 0 => fail(name, format!("{m} (hit the cap without ever failing)")),
        None => fail(name, format!("{m} (bad exit)")),
    }
}

fn churn_threads(n: usize) {
    let gate = Arc::new(std::sync::Mutex::new(false));
    let cv = Arc::new(std::sync::Condvar::new());
    let mut hs = Vec::new();
    for _ in 0..n {
        let (g, c) = (gate.clone(), cv.clone());
        match thread::Builder::new().stack_size(64 * 1024).spawn(move || {
            let mut open = g.lock().unwrap();
            while !*open { open = c.wait(open).unwrap(); }
        }) { Ok(h) => hs.push(h), Err(_) => break }
    }
    *gate.lock().unwrap() = true;
    cv.notify_all();
    for h in hs { let _ = h.join(); }
}

fn case_meas(name: &str) -> u32 {
    let mut fds = [0i32; 2];
    unsafe { pipe(fds.as_mut_ptr()); }
    std::thread::sleep(Duration::from_millis(300));
    let a = kmem();
    let mut pids = Vec::new();
    for _ in 0..MEAS_PROCS {
        let p = sleeper(fds[0], fds[1]);
        if p <= 0 { break; }
        pids.push(p);
    }
    std::thread::sleep(Duration::from_secs(2));
    let b = kmem();
    let n = pids.len().max(1) as i64;
    let per_kib = (a.free - b.free) * 4 / n;
    let mut d: Vec<(i64, String)> = b.sites.iter()
        .map(|(k, v)| (v - a.sites.get(k).copied().unwrap_or(0), k.clone())).filter(|x| x.0 > 0).collect();
    d.sort_by(|x, y| y.0.cmp(&x.0));
    for (pages, site) in d.iter().take(8) {
        println!("  site {site}: {} B/proc", pages * 4096 / n);
    }
    for (sz, cnt) in &b.heap {
        let d = cnt - a.heap.get(sz).copied().unwrap_or(0);
        if *sz >= 65536 && d > 0 { println!("  heap objs of {sz} B: +{d}"); }
    }
    println!("  MemFree {} kB MemAvailable {} kB", meminfo("MemFree:"), meminfo("MemAvailable:"));
    unsafe { close(fds[1]); close(fds[0]); }
    for &p in &pids { reap(p); }
    let m = format!("procs={} per_proc_kib={per_kib}", pids.len());
    if pids.len() == MEAS_PROCS && per_kib <= MAX_PROC_KIB { pass(name, m) } else { fail(name, m) }
}

fn case_forkbomb() -> u32 {
    let (st, cnt, er, secs) = supervised(|| {
        let mut fds = [0i32; 2];
        unsafe { pipe(fds.as_mut_ptr()); }
        let mut pids = Vec::new();
        let mut e = 0;
        while pids.len() < FORK_CAP {
            let p = sleeper(fds[0], fds[1]);
            if p < 0 { e = errno(); break; }
            pids.push(p);
        }
        let n = pids.len();
        unsafe { close(fds[1]); close(fds[0]); }
        for &p in &pids { reap(p); }
        (n, e)
    });
    // The page tables of the thousands of kernel stacks went with them (they split large free blocks, lane memfrag).
    let txt = std::fs::read_to_string("/proc/kstackstat").unwrap_or_default();
    let get = |n: &str| txt.lines().find_map(|l| l.strip_prefix(n)?.trim().parse::<i64>().ok()).unwrap_or(-1);
    let (tables, unused, freed) = (get("tables "), get("tables_unused "), get("tables_freed "));
    let m = format!("{tables} stack page tables, {unused} of them unused, {freed} given back; largest free order {}", largest_free_order());
    let ok = (0..=16).contains(&unused) && freed > 0;
    let r = if ok { pass("forkbomb.tables", m) } else { fail("forkbomb.tables", m) };
    r + verdict("forkbomb", st, cnt, er, secs, "forked")
}

fn case_hog() -> u32 {
    let (st, cnt, er, secs) = supervised(|| {
        const CHUNK: usize = 1 << 20;
        let mut n = 0usize;
        loop {
            let p = unsafe { mmap(std::ptr::null_mut(), CHUNK, 3, 0x22, -1, 0) };
            if p as isize == -1 { return (n, errno()); }
            let mut o = 0;
            while o < CHUNK { unsafe { *p.add(o) = 1; } o += 4096; }
            n += 1;
            if n > 64 * 1024 { return (n, 0); }
        }
    });
    verdict("hog", st, cnt, er, secs, "MiB")
}

/// The hog again, but its memory is touched by the kernel, inside read(2) from /dev/zero: the victim is then the task that waits
/// for the page. It must end at once with a page of the reserve, and nobody else with it: a second process with 128 MiB
/// survives and exactly one kill is counted.
fn case_hog_read() -> u32 {
    let kills = |k: &Kmem| k.ctr.get("oom_kills").copied().unwrap_or(0);
    let before = kills(&kmem());
    let mut fds = [0i32; 2];
    if unsafe { pipe(fds.as_mut_ptr()) } != 0 { return fail("hog_read", format!("pipe: errno {}", errno())); }
    let other = unsafe { fork() };
    if other == 0 {
        const HELD: usize = 128 << 20;
        let p = unsafe { mmap(std::ptr::null_mut(), HELD, 3, 0x22, -1, 0) };
        if p as isize == -1 { unsafe { _exit(1) } }
        for o in (0..HELD).step_by(4096) { unsafe { p.add(o).write_volatile(1); } }
        unsafe { write(fds[1], b"h".as_ptr(), 1); }
        loop { thread::sleep(Duration::from_secs(1)); }
    }
    let mut b = 0u8;
    unsafe { close(fds[1]); read(fds[0], &mut b, 1); close(fds[0]); }
    let (st, cnt, er, secs) = supervised(|| {
        const CHUNK: usize = 64 << 20;
        let zero = unsafe { open(c"/dev/zero".as_ptr(), 0, 0) };
        let mut n = 0usize;
        loop {
            let p = unsafe { mmap(std::ptr::null_mut(), CHUNK, 3, 0x22, -1, 0) };
            if p as isize == -1 { return (n, errno()); }
            let mut o = 0;
            while o < CHUNK {
                let r = unsafe { read(zero, p.add(o), CHUNK - o) };
                if r <= 0 { return (n, errno()); }
                o += r as usize;
            }
            n += 64;
            if n > 64 * 1024 { return (n, 0); }
        }
    });
    let mut ost = 0;
    let alive = unsafe { waitpid(other, &mut ost, 1) } == 0;
    unsafe { kill(other, SIGKILL); }
    if alive { reap(other); }
    let k = kmem();
    let (n, took) = (kills(&k) - before, k.ctr.get("oom_dying_took").copied().unwrap_or(0));
    if !alive { return fail("hog_read", format!("the other process ended too (status {ost:#x}), {n} kills")); }
    if signaled(st) == Some(SIGKILL) && n != 1 { return fail("hog_read", format!("{n} kills for one hog")); }
    println!("hog_read: {n} kills, {took} pages of the reserve used by dying tasks since boot");
    verdict("hog_read", st, cnt, er, secs, "MiB")
}

/// The pages of a shared memfd mapping are touched while another process holds all memory: the page fault has to get the
/// holder stopped and go on, as with anonymous memory. It raised SIGBUS.
fn case_memfd_fault() -> u32 {
    extern "C" { fn memfd_create(name: *const std::ffi::c_char, flags: u32) -> i32; }
    let k = kmem();
    let want = ((k.reserve * 4096) as usize).max(32 << 20); // more than the holder leaves
    let mut hp = [0i32; 2];
    if unsafe { pipe(hp.as_mut_ptr()) } != 0 { return fail("memfd_fault", format!("pipe: errno {}", errno())); }
    let hog = unsafe { fork() };
    if hog == 0 { unsafe { close(hp[0]); } hog_hold(hp[1], k.reserve, 2048); }
    let mut b = 0u8;
    unsafe { close(hp[1]); }
    let held = unsafe { read(hp[0], &mut b, 1) } == 1;
    unsafe { close(hp[0]); }
    if !held { let st = reap(hog); return fail("memfd_fault", format!("the holder ended before it held memory (status {st:#x})")); }
    let (st, cnt, er, secs) = supervised(|| {
        let fd = unsafe { memfd_create(c"oomtest".as_ptr(), 0) };
        if fd < 0 || unsafe { ftruncate(fd, want as i64) } != 0 { return (0, errno()); }
        let p = unsafe { mmap(std::ptr::null_mut(), want, 3, 1, fd, 0) };
        if p as isize == -1 { return (0, errno()); }
        for o in (0..want).step_by(4096) { unsafe { p.add(o).write_volatile(0x5a); } }
        let ok = (0..want).step_by(4096).filter(|&o| unsafe { p.add(o).read_volatile() } == 0x5a).count();
        (ok, 0)
    });
    let mut hst = 0;
    for _ in 0..100 {
        if unsafe { waitpid(hog, &mut hst, 1) } == hog { break; }
        hst = -1;
        thread::sleep(Duration::from_millis(50));
    }
    if hst == -1 { unsafe { kill(hog, SIGKILL); } reap(hog); }
    let m = format!("{cnt} of {} pages, errno {er}, status {st:#x}, holder status {hst:#x}, {secs:.1}s", want / 4096);
    if st == 0 && cnt == want / 4096 && signaled(hst) == Some(SIGKILL) { pass("memfd_fault", m) } else { fail("memfd_fault", m) }
}

/// Changed pages of an f2fs file that no mapping holds any more are written back before anybody is ended for memory: a process
/// holds all but 112 MiB, 96 MiB are changed through a shared mapping that is then gone, and most of 72 MiB of new memory must come
/// from there. The holder was stopped instead; the background write-back alone does 16 MiB a second.
fn case_f2fs_dirty() -> u32 {
    extern "C" { fn pread(fd: i32, b: *mut u8, n: usize, off: i64) -> isize; }
    const DIRTY: usize = 96 << 20;
    const WANT: usize = 72 << 20;
    const P: &str = "/home/oomdirty";
    let cp = std::ffi::CString::new(P).unwrap();
    // On the disk already: writing it back then takes no new blocks.
    let (st, cnt, er, _) = write_mib(P, DIRTY >> 20, false);
    let fd = unsafe { open(cp.as_ptr(), 2, 0) };
    if st != 0 || cnt != DIRTY >> 20 || fd < 0 { let _ = std::fs::remove_file(P); return fail("f2fs_dirty", format!("prepare: wrote {cnt} MiB, errno {er}, fd {fd}")); }
    drop_clean_cache();
    let k = kmem();
    let count = |k: &Kmem, n: &str| k.ctr.get(n).copied().unwrap_or(0);
    let (hog, rfd) = spawn_pinner_adj(k.reserve + ((DIRTY >> 20) as i64 + 16) * 256 - 2 * 256, "1000");
    let (st, cnt, er, secs) = supervised(|| {
        let _ = std::fs::write("/proc/self/oom_score_adj", "-1000");
        let p = unsafe { mmap(std::ptr::null_mut(), DIRTY, 3, 1, fd, 0) };
        let q = unsafe { mmap(std::ptr::null_mut(), WANT, 3, 0x22, -1, 0) };
        if p as isize == -1 || q as isize == -1 { return (0, errno()); }
        for o in (0..DIRTY).step_by(4096) { unsafe { p.add(o).write_volatile(0xA5); } }
        unsafe { munmap(p, DIRTY); }
        for o in (0..WANT).step_by(4096) { unsafe { q.add(o).write_volatile(1); } }
        (WANT >> 20, 0)
    });
    let e = kmem();
    unsafe { kill(hog, SIGKILL); }
    let _ = reap(hog);
    unsafe { close(rfd); }
    let mut b = [0u8; 1];
    let kept = (0..DIRTY).step_by(4096).all(|o| unsafe { pread(fd, b.as_mut_ptr(), 1, o as i64) } == 1 && b[0] == 0xA5);
    unsafe { close(fd); }
    let _ = std::fs::remove_file(P);
    let (kills, pages) = (count(&e, "oom_kills") - count(&k, "oom_kills"), count(&e, "oom_wb_pages") - count(&k, "oom_wb_pages"));
    let m = format!("{cnt} of {} MiB errno={er} status={st:#x} oom_kills+={kills} written_back+={pages} pages content={kept} {secs:.1}s", WANT >> 20);
    if st == 0 && cnt == WANT >> 20 && kills == 0 && pages > 0 && kept { pass("f2fs_dirty", m) } else { fail("f2fs_dirty", m) }
}

fn case_threads() -> u32 {
    let (st, cnt, er, secs) = supervised(|| {
        let gate = Arc::new(std::sync::Mutex::new(false));
        let cv = Arc::new(std::sync::Condvar::new());
        // Reserved up front: a Vec growth failing mid-run would otherwise be an abort source.
        let mut hs = Vec::with_capacity(THREAD_CAP);
        let mut e = 0;
        while hs.len() < THREAD_CAP {
            let (g, c) = (gate.clone(), cv.clone());
            match thread::Builder::new().stack_size(64 * 1024).spawn(move || {
                let mut open = g.lock().unwrap();
                while !*open { open = c.wait(open).unwrap(); }
            }) {
                Ok(h) => hs.push(h),
                Err(x) => { e = x.raw_os_error().unwrap_or(-1); break; }
            }
        }
        let n = hs.len();
        *gate.lock().unwrap() = true;
        cv.notify_all();
        for h in hs { let _ = h.join(); }
        (n, e)
    });
    verdict("threads", st, cnt, er, secs, "threads")
}

/// vm.max_map_count: create VMAs until the kernel refuses; it must be ENOMEM
/// at about 65530 mappings (never a panic, never unbounded).
fn case_mapcount() -> u32 {
    let (st, cnt, er, secs) = supervised(|| {
        // A 3-page RW mapping whose middle page the checks below try to split off at the cap.
        let x = unsafe { mmap(std::ptr::null_mut(), 3 * 4096, 3, 0x22, -1, 0) };
        if x as isize == -1 { return (0, errno()); }
        let mut n = 1usize;
        loop {
            // alternate PROT_NONE / PROT_READ so adjacent anon maps never merge
            let p = unsafe { mmap(std::ptr::null_mut(), 4096, (n & 1) as i32, 0x22, -1, 0) };
            if p as isize == -1 { break; }
            n += 1;
            if n > 90_000 { return (n, 0); }
        }
        let e = errno();
        // At the cap a split must fail with ENOMEM and leave the range untouched.
        let mid = unsafe { x.add(4096) };
        let r = unsafe { munmap(mid, 4096) };
        if r != -1 || errno() != ENOMEM { println!("mapcount: munmap split at cap returned {r} errno {}", errno()); return (n, 9001); }
        let r = unsafe { mprotect(mid, 4096, 0) };
        if r != -1 || errno() != ENOMEM { println!("mapcount: mprotect split at cap returned {r} errno {}", errno()); return (n, 9002); }
        // Still mapped and still writable (a SIGSEGV here fails the verdict).
        unsafe { for i in 0..3 { *x.add(i * 4096) = 7; } }
        // fork at the cap: succeeds or ENOMEM/EAGAIN, never a panic.
        let p = unsafe { fork() };
        if p == 0 { unsafe { _exit(0); } }
        if p < 0 { if errno() != ENOMEM && errno() != EAGAIN { return (n, 9003); } }
        else { reap(p); }
        (n, e)
    });
    let r = verdict("mapcount", st, cnt, er, secs, "maps");
    if r == 0 && cnt > 65_600 { return fail("mapcount", format!("maps={cnt} exceeds vm.max_map_count")); }
    r
}

/// vm.max_map_count is writable: lower it to 2000, hit the new cap (ENOMEM, a split at the cap refused),
/// raise it again and the same split succeeds. Always restored to the default.
fn case_mapcount_w() -> u32 {
    const P: &str = "/proc/sys/vm/max_map_count";
    let old = std::fs::read_to_string(P).unwrap_or_default().trim().to_string();
    if old.is_empty() { return fail("mapcount_w", "cannot read max_map_count".into()); }
    if std::fs::write(P, "2000\n").is_err() { return fail("mapcount_w", "write 2000 refused".into()); }
    let (st, cnt, er, secs) = supervised(|| {
        let x = unsafe { mmap(std::ptr::null_mut(), 3 * 4096, 3, 0x22, -1, 0) };
        if x as isize == -1 { return (0, errno()); }
        let mut n = 1usize;
        loop {
            let p = unsafe { mmap(std::ptr::null_mut(), 4096, (n & 1) as i32, 0x22, -1, 0) };
            if p as isize == -1 { break; }
            n += 1;
            if n > 5_000 { return (n, 9100); }
        }
        let e = errno();
        if n < 1_900 || n > 2_010 { println!("mapcount_w: refused at {n} maps, cap 2000"); return (n, 9101); }
        let mid = unsafe { x.add(4096) };
        let r = unsafe { mprotect(mid, 4096, 0) };
        if r != -1 || errno() != ENOMEM { println!("mapcount_w: split at cap returned {r} errno {}", errno()); return (n, 9102); }
        if std::fs::write(P, "3000\n").is_err() { return (n, 9103); }
        let r = unsafe { mprotect(mid, 4096, 0) };
        if r != 0 { println!("mapcount_w: split after raising the cap failed errno {}", errno()); return (n, 9104); }
        unsafe { *x = 1; *x.add(8192) = 2; }
        (n, e)
    });
    let _ = std::fs::write(P, format!("{old}\n"));
    let r = verdict("mapcount_w", st, cnt, er, secs, "maps");
    let now = std::fs::read_to_string(P).unwrap_or_default();
    if now.trim() != old { return fail("mapcount_w", format!("max_map_count not restored: {now:?}")); }
    r
}

/// Sample the lowest free_pages seen while `f` runs (a 10 ms poller thread).
fn min_free_during<T>(f: impl FnOnce() -> T) -> (T, i64) {
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let lo = Arc::new(std::sync::atomic::AtomicI64::new(i64::MAX));
    let (s2, l2) = (stop.clone(), lo.clone());
    let h = thread::spawn(move || {
        while !s2.load(std::sync::atomic::Ordering::Relaxed) {
            let k = kmem();
            if k.ok { l2.fetch_min(k.free, std::sync::atomic::Ordering::Relaxed); }
            thread::sleep(Duration::from_millis(10));
        }
    });
    let r = f();
    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    let _ = h.join();
    let k = kmem();
    let m = lo.load(std::sync::atomic::Ordering::Relaxed).min(if k.ok { k.free } else { i64::MAX });
    (r, m)
}

/// The reserve must hold and the system must stay usable: fork+exec still works.
fn gate_verdict(name: &str, what: &str, base: &Kmem, minfree: i64, filled_mib: usize, er: i32) -> u32 {
    let mut bad = Vec::new();
    // 0.9 x reserve: the gate may overshoot by a few in-flight frames, never drain it.
    if minfree < base.reserve * 9 / 10 { bad.push(format!("free dipped to {} pages < 0.9 x reserve {}", minfree, base.reserve)); }
    if er < 0 { bad.push(format!("stopped on unexpected errno {}", -1000 - er)); }
    match std::process::Command::new("/bin/echo").arg("alive").output() {
        Ok(o) if o.status.success() && o.stdout.starts_with(b"alive") => {}
        r => bad.push(format!("fork+exec echo: {:?}", r.map(|o| o.status))),
    }
    let m = format!("{what}={filled_mib} MiB errno={er} min_free={} reserve={} {}", minfree, base.reserve, bad.join("; "));
    if bad.is_empty() { pass(name, m) } else { fail(name, m) }
}

/// Fill /dev/shm (tmpfs) with writes until the kernel refuses (ENOSPC/ENOMEM)
/// or a RAM-sized cap; the reserve must stay intact.
fn case_tmpfs_fill() -> u32 {
    let base = kmem();
    let path = std::ffi::CString::new("/dev/shm/oomfill").unwrap();
    // The pins and the fill run in a forked child: the OOM killer may take it without ending the test.
    let mut fds = [0i32; 2];
    unsafe { pipe(fds.as_mut_ptr()); }
    let p = unsafe { fork() };
    if p == 0 {
        unsafe { close(fds[0]); }
        let ((mib, er), minfree) = min_free_during(|| {
            let fd = unsafe { open(path.as_ptr(), 0o102, 0o600) }; // O_RDWR|O_CREAT
            if fd < 0 { return (0usize, errno()); }
            // The tmpfs budget (RAM/2) trips before the reserve on an idle box, so first pin anonymous
            // memory until only reserve + 128 MiB remain: the fill then hits the reserve gate (ENOMEM).
            let keep = base.reserve + 128 * 256;
            let mut pins: Vec<(*mut u8, usize)> = Vec::new();
            let mut step = 0usize;
            while kmem().free > keep + 8 * 256 {
                let p = unsafe { mmap(std::ptr::null_mut(), 8 << 20, 3, 0x22, -1, 0) };
                if p as isize == -1 { break; }
                let mut o = 0; while o < (8 << 20) { unsafe { *p.add(o) = 1; } o += 4096; }
                pins.push((p, 8 << 20)); step += 1;
                if step > 1 << 16 { break; }
            }
            let buf = vec![0xA5u8; 1 << 20];
            let (mut n, mut e) = (0usize, 0);
            let cap = (base.total as usize * 4 / 1024) * 3 / 4 + 64;
            while n < cap {
                let w = unsafe { write(fd, buf.as_ptr(), buf.len()) };
                // A short write is how a full tmpfs reports ENOMEM once part of the buffer fit: errno is only
                // meaningful for -1, and is stale (from any earlier failed call) otherwise.
                if w < (buf.len() as isize) { e = if w < 0 { errno() } else { ENOMEM }; break; }
                n += 1;
            }
            unsafe { close(fd); }
            if e != ENOMEM && e != 28 { e = -1000 - e; } // must stop on ENOMEM/ENOSPC, not the RAM cap
            for (p, l) in pins { unsafe { munmap(p, l); } }
            (n, e)
        });
        let s = format!("{mib} {er} {minfree}");
        unsafe { write(fds[1], s.as_ptr(), s.len()); _exit(0); }
    }
    unsafe { close(fds[1]); }
    let st = reap(p);
    let mut buf = [0u8; 96];
    let n = unsafe { read(fds[0], buf.as_mut_ptr(), 96) };
    unsafe { close(fds[0]); }
    let txt = String::from_utf8_lossy(&buf[..n.max(0) as usize]).to_string();
    let mut it = txt.split_whitespace();
    let mib: usize = it.next().and_then(|v| v.parse().ok()).unwrap_or(0);
    let er: i32 = it.next().and_then(|v| v.parse().ok()).unwrap_or(0);
    let minfree: i64 = it.next().and_then(|v| v.parse().ok()).unwrap_or(i64::MAX);
    unsafe { unlink(path.as_ptr()); }
    match signaled(st) {
        // Killed by the OOM killer: the system must have survived (echo works) and that is the verdict.
        Some(SIGKILL) => {
            let alive = matches!(std::process::Command::new("/bin/echo").arg("alive").output(),
                Ok(o) if o.status.success() && o.stdout.starts_with(b"alive"));
            if alive { pass("tmpfs_fill", "killed by the OOM killer, system alive".to_string()) }
            else { fail("tmpfs_fill", "killed, then fork+exec echo failed".to_string()) }
        }
        Some(s) => fail("tmpfs_fill", format!("child died with signal {s}")),
        None if st == 0 && txt.is_empty() => fail("tmpfs_fill", "child reported nothing".to_string()),
        None => gate_verdict("tmpfs_fill", "written", &base, minfree, mib, er),
    }
}

/// A write that hits a tmpfs size cap must answer ENOSPC promptly (no long OOM stall under the
/// inode lock), and the next write must too.
fn case_tmpfs_cap() -> u32 {
    let c = |s: &str| std::ffi::CString::new(s).unwrap();
    let (dir, fsn, opt) = (c("/tmp/oomcap"), c("tmpfs"), c("size=8m"));
    unsafe { mkdir(dir.as_ptr(), 0o755); }
    if unsafe { mount(fsn.as_ptr(), dir.as_ptr(), fsn.as_ptr(), 0, opt.as_ptr() as *const _) } != 0 {
        let e = errno(); unsafe { rmdir(dir.as_ptr()); }
        return fail("tmpfs_cap", format!("mount size=8m failed errno={e}"));
    }
    let path = c("/tmp/oomcap/f");
    let fd = unsafe { open(path.as_ptr(), 0o102, 0o600) };
    let r = if fd < 0 { fail("tmpfs_cap", format!("open errno={}", errno())) } else {
        let buf = vec![0xA5u8; 1 << 20];
        let (mut worst, mut hit, mut er) = (Duration::ZERO, 0u32, 0);
        for _ in 0..24 {
            let t0 = Instant::now();
            let w = unsafe { write(fd, buf.as_ptr(), buf.len()) };
            let e = if w < 0 { errno() } else { 0 };
            worst = worst.max(t0.elapsed());
            if w < buf.len() as isize {
                hit += 1; er = e; // a short write (no error yet) is fine; the next write reports the cap
                if w < 0 || hit >= 2 { break; }
            }
        }
        unsafe { close(fd); }
        if hit == 0 { fail("tmpfs_cap", "the 8 MiB cap was never hit".into()) }
        else if worst > Duration::from_secs(2) { fail("tmpfs_cap", format!("a write took {} ms", worst.as_millis())) }
        else if er != 28 { fail("tmpfs_cap", format!("cap hit with errno {er}")) }
        else { pass("tmpfs_cap", format!("errno {er}, slowest write {} ms", worst.as_millis())) }
    };
    unsafe { unlink(path.as_ptr()); umount(dir.as_ptr()); rmdir(dir.as_ptr()); }
    r
}

/// Write a large file on the disk root, drop to cold, then read it through the
/// page cache twice; the cache fill must not drain the reserve.
fn case_pagecache_fill() -> u32 {
    use std::io::{Read, Write};
    let base = kmem();
    let path = "/root/oomfill.bin";
    let mib = ((base.total as usize * 4 / 1024) / 2).clamp(64, 512);
    let ((read_mib, er), minfree) = min_free_during(|| {
        let buf = vec![0x5Au8; 1 << 20];
        match std::fs::File::create(path) {
            Ok(mut f) => { for _ in 0..mib { if f.write_all(&buf).is_err() { break; } } let _ = f.sync_all(); }
            Err(e) => return (0usize, e.raw_os_error().unwrap_or(-1)),
        }
        let mut tot = 0usize;
        let mut chunk = vec![0u8; 1 << 20];
        for _ in 0..2 {
            if let Ok(mut f) = std::fs::File::open(path) {
                while let Ok(n) = f.read(&mut chunk) { if n == 0 { break; } tot += n; }
            }
        }
        (tot >> 20, 0)
    });
    let _ = std::fs::remove_file(path);
    if read_mib == 0 { return fail("pagecache_fill", format!("could not create/read {path} errno={er}")); }
    gate_verdict("pagecache_fill", "read", &base, minfree, read_mib, er)
}

/// Lane kbound: sizes a user controls must be refused or clamped before the
/// kernel allocates for them. Runs as an unprivileged user; every call below
/// used to ask the heap for the full length. Returns the failure count.
fn case_bounds() -> u32 {
    const EINVAL: i32 = 22;
    const EFAULT: i32 = 14;
    const EMSGSIZE: i32 = 90;
    const HUGE: usize = 1 << 45;
    let (st, bad, _, secs) = supervised(|| {
        let mut bad = 0usize;
        unsafe { setgid(65534); setuid(65534); }
        // One mapped page of '.', followed by one that nothing can be read from. Not a hole: the allocator took it for the vectors below.
        let buf = unsafe { mmap(std::ptr::null_mut(), 8192, 3, 0x22, -1, 0) };
        if buf as isize == -1 { return (1, 0); }
        unsafe { std::ptr::write_bytes(buf, b'.', 4096); if mprotect(buf.add(4096), 4096, 0) != 0 { return (1, 0); } }
        let mut chk = |what: &str, ok: bool, got: String| {
            if !ok { println!("bounds: FAIL {what}: {got}"); bad += 1; }
        };
        // errno of the last call, or 0 on success.
        let r = |v: isize| if v < 0 { errno() } else { 0 };
        // A short count (1..=page) or EFAULT is what Linux answers for a huge
        // count over one mapped page; anything larger would mean a kernel copy of HUGE.
        let short_or_fault = |v: isize| (v >= 1 && v <= 4096) || (v < 0 && errno() == EFAULT);

        // console write / writev: stdout is the console in the test harness.
        let w = unsafe { write(1, buf, HUGE) };
        chk("write(1, huge)", short_or_fault(w), format!("{w} errno {}", errno()));
        let w = unsafe { write(1, 0x1000 as *const u8, HUGE) };
        chk("write(1, unmapped, huge)", w < 0 && errno() == EFAULT, format!("{w} errno {}", errno()));
        let iov = Iov { base: buf, len: HUGE };
        let w = unsafe { writev(1, &iov, 1) };
        chk("writev(1, huge len)", short_or_fault(w), format!("{w} errno {}", errno()));
        let iovs: Vec<Iov> = (0..1025).map(|_| Iov { base: buf, len: 1 }).collect();
        let w = unsafe { writev(1, iovs.as_ptr(), 1025) };
        chk("writev(1, 1025 iovecs)", w < 0 && errno() == EINVAL, format!("{w} errno {}", errno()));
        let w = unsafe { writev(1, iovs.as_ptr(), 1 << 28) };
        chk("writev(1, 2^28 iovecs)", w < 0 && errno() == EINVAL, format!("{w} errno {}", errno()));
        let v = unsafe { readv(0, iovs.as_ptr(), 1025) };
        chk("readv(0, 1025 iovecs)", v < 0 && errno() == EINVAL, format!("{v} errno {}", errno()));
        // import_iovec: a negative iov_len is EINVAL; access_ok runs on the full count.
        let neg = [Iov { base: buf, len: 1 }, Iov { base: buf, len: usize::MAX }];
        let w = unsafe { writev(1, neg.as_ptr(), 2) };
        chk("writev(1, iov_len -1)", w < 0 && errno() == EINVAL, format!("{w} errno {}", errno()));
        let w = unsafe { write(1, buf, usize::MAX) };
        chk("write(1, SIZE_MAX)", w < 0 && errno() == EFAULT, format!("{w} errno {}", errno()));
        // The vector total clamps to MAX_RW_COUNT (two 2^62 lengths are not EINVAL).
        let two = [Iov { base: buf, len: 1 << 40 }, Iov { base: buf, len: 1 << 40 }];
        let w = unsafe { writev(1, two.as_ptr(), 2) };
        chk("writev(1, 2 x 2^40)", short_or_fault(w), format!("{w} errno {}", errno()));

        // console read, non-blocking so an empty console answers EAGAIN.
        unsafe { fcntl(0, 4, 0o4000); }
        let v = unsafe { read(0, buf, HUGE) };
        chk("read(0, huge)", v >= 0 || r(v) == 11 || r(v) == EFAULT, format!("{v} errno {}", errno()));
        let v = unsafe { read(0, 0x1000 as *mut u8, HUGE) };
        chk("read(0, unmapped, huge)", v >= 0 || r(v) == 11 || r(v) == EFAULT, format!("{v} errno {}", errno()));

        // poll / ppoll: nfds above RLIMIT_NOFILE is EINVAL, not a table allocation.
        let ts = [0i64, 0i64];
        let v = unsafe { ppoll(buf, 1 << 27, &ts, std::ptr::null()) };
        chk("ppoll(nfds 2^27)", v < 0 && errno() == EINVAL, format!("{v} errno {}", errno()));
        let v = unsafe { ppoll(buf, 1 << 40, &ts, std::ptr::null()) };
        // nfds is an `unsigned int`: only the low half counts, and here that says no descriptor at all.
        chk("ppoll(nfds 2^40)", v == 0, format!("{v} errno {}", errno()));
        let v = unsafe { poll(buf, 1 << 27, 0) };
        chk("poll(nfds 2^27)", v < 0 && errno() == EINVAL, format!("{v} errno {}", errno()));

        // UDP sendto of a length past the datagram maximum: EMSGSIZE.
        let sa: [u8; 16] = [2, 0, 0, 9, 127, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0]; // AF_INET 127.0.0.1:9
        let u = unsafe { socket(2, 2, 0) };
        if u >= 0 {
            for len in [1usize << 40, HUGE, 0x7fff_f000, 65508] {
                let v = unsafe { sendto(u, buf, len, 0, sa.as_ptr(), 16) };
                chk(&format!("udp sendto {len:#x}"), v < 0 && errno() == EMSGSIZE, format!("{v} errno {}", errno()));
            }
        } else { println!("bounds: udp socket unavailable (errno {})", errno()); }
        // ICMP datagram (ping) socket, when the user may open one.
        let i = unsafe { socket(2, 2, 1) };
        if i >= 0 {
            let v = unsafe { sendto(i, buf, 1 << 40, 0, sa.as_ptr(), 16) };
            chk("icmp sendto 2^40", v < 0 && errno() == EMSGSIZE, format!("{v} errno {}", errno()));
            let v = unsafe { sendto(i, buf, 65516, 0, sa.as_ptr(), 16) };
            chk("icmp sendto 65516", v < 0 && errno() == EMSGSIZE, format!("{v} errno {}", errno()));
        } else { println!("bounds: icmp socket not permitted (errno {}), skipped", errno()); }

        // mq_send past the queue's mq_msgsize: EMSGSIZE.
        let name = c"/kbound-mq";
        let q = unsafe { mq_open(name.as_ptr(), 0o102, 0o600, std::ptr::null()) };
        if q >= 0 {
            let big = vec![0u8; 1 << 20];
            let v = unsafe { mq_send(q, big.as_ptr(), 1 << 20, 0) };
            chk("mq_send 1 MiB", v < 0 && errno() == EMSGSIZE, format!("{v} errno {}", errno()));
            let v = unsafe { mq_send(q, big.as_ptr(), 1 << 30, 0) };
            chk("mq_send 1 GiB", v < 0 && errno() == EMSGSIZE, format!("{v} errno {}", errno()));
            unsafe { mq_unlink(name.as_ptr()); }
        } else { println!("bounds: mq_open unavailable (errno {}), skipped", errno()); }
        (bad, 0)
    });
    if st != 0 { return fail("bounds", format!("supervisor status {st:#x} (killed or crashed)")); }
    if bad != 0 { return fail("bounds", format!("{bad} case(s) wrong")); }
    pass("bounds", format!("all refused/clamped {secs:.1}s"))
}

/// Truncate a large cached file to 0 while the buddy allocator is fragmented: the page cache must
/// drop its page map in bounded chunks (no Vec sized by the file, so no order-8 allocation).
fn case_trunc_big() -> u32 {
    use std::io::Write;
    let base = kmem();
    let path = "/root/oomtrunc.bin";
    // as much cached file as the VM allows, up to 2 GiB, leaving room for the fragmenting pins
    let mib = ((base.total as usize * 4 / 1024) / 3).clamp(64, 2048);
    let (st, cnt, er, secs) = supervised(|| {
        // fragment: touch 4 KiB pages of an anonymous map, give every other page back
        let frag = 128usize << 20;
        let p = unsafe { mmap(std::ptr::null_mut(), frag, 3, 0x22, -1, 0) };
        if p as isize != -1 {
            let mut o = 0; while o < frag { unsafe { *p.add(o) = 1; } o += 4096; }
            let mut o = 0; while o < frag { unsafe { munmap(p.add(o), 4096); } o += 8192; }
        }
        let buf = vec![0x3Cu8; 1 << 20];
        let mut done = 0usize;
        match std::fs::File::create(path) {
            Ok(mut f) => {
                for _ in 0..mib { if f.write_all(&buf).is_err() { break; } done += 1; }
                let fd = std::os::unix::io::AsRawFd::as_raw_fd(&f);
                let r = unsafe { ftruncate(fd, 0) };
                if r != 0 { return (done, errno()); }
                let len = f.metadata().map(|m| m.len()).unwrap_or(u64::MAX);
                if len != 0 { return (done, -1000); }
            }
            Err(e) => return (0, e.raw_os_error().unwrap_or(-1)),
        }
        (done, 0)
    });
    let _ = std::fs::remove_file(path);
    let m = format!("cached={cnt} MiB errno={er} status={st:#x} {secs:.1}s");
    if st == 0 && er == 0 && cnt > 0 { pass("trunc_big", m) } else { fail("trunc_big", m) }
}

/// A buffered write while a sibling holds nearly all memory: the writer must complete (the OOM killer
/// takes the hog) or be killed itself, never see ENOMEM.
fn case_write_pressure() -> u32 {
    use std::io::Write;
    let base = kmem();
    let path = "/root/oomwrite.bin";
    let mut fds = [0i32; 2];
    unsafe { pipe(fds.as_mut_ptr()); }
    let pinner = unsafe { fork() };
    if pinner == 0 {
        unsafe { close(fds[0]); }
        let _ = std::fs::write("/proc/self/oom_score_adj", "1000"); // the preferred victim
        let keep = base.reserve + 24 * 256;
        let mut step = 0usize;
        while kmem().free > keep + 8 * 256 {
            let p = unsafe { mmap(std::ptr::null_mut(), 8 << 20, 3, 0x22, -1, 0) };
            if p as isize == -1 { break; }
            let mut o = 0; while o < (8 << 20) { unsafe { *p.add(o) = 1; } o += 4096; }
            step += 1;
            if step > 1 << 16 { break; }
        }
        unsafe { write(fds[1], b"r".as_ptr(), 1); }
        std::thread::sleep(Duration::from_secs(120));
        unsafe { _exit(0); }
    }
    unsafe { close(fds[1]); }
    let mut b = [0u8; 1];
    unsafe { read(fds[0], b.as_mut_ptr(), 1); } // ready (or the pinner was killed)
    let (st, cnt, er, secs) = supervised(|| {
        let buf = vec![0x77u8; 1 << 20];
        let mut done = 0usize;
        match std::fs::File::create(path) {
            Ok(mut f) => {
                for _ in 0..WP_MIB {
                    if let Err(e) = f.write_all(&buf) { return (done, e.raw_os_error().unwrap_or(-1)); }
                    done += 1;
                }
                (done, 0)
            }
            Err(e) => (0, e.raw_os_error().unwrap_or(-1)),
        }
    });
    unsafe { kill(pinner, SIGKILL); }
    let _ = reap(pinner);
    unsafe { close(fds[0]); }
    let _ = std::fs::remove_file(path);
    let m = format!("written={cnt} MiB errno={er} status={st:#x} oom_kills={:?} {secs:.1}s", kmem().ctr.get("oom_kills"));
    if signaled(st) == Some(SIGKILL) { return pass("write_pressure", format!("{m} (writer killed)")); }
    if st == 0 && er == 0 && cnt == WP_MIB { pass("write_pressure", m) } else { fail("write_pressure", m) }
}

/// Fork a sibling that pins anonymous memory until `keep` pages are free, then reports ready and sleeps.
fn spawn_pinner(keep: i64) -> (i32, i32) { spawn_pinner_adj(keep, "-1000") }
fn spawn_pinner_adj(keep: i64, adj: &str) -> (i32, i32) {
    let mut fds = [0i32; 2];
    unsafe { pipe(fds.as_mut_ptr()); }
    let pid = unsafe { fork() };
    if pid == 0 {
        unsafe { close(fds[0]); }
        let _ = std::fs::write("/proc/self/oom_score_adj", adj);
        let mut step = 0usize;
        while kmem().free > keep + 2 * 256 {
            let p = unsafe { mmap(std::ptr::null_mut(), 2 << 20, 3, 0x22, -1, 0) };
            if p as isize == -1 { break; }
            let mut o = 0; while o < (2 << 20) { unsafe { *p.add(o) = 1; } o += 4096; }
            step += 1;
            if step > 1 << 16 { break; }
        }
        unsafe { write(fds[1], b"r".as_ptr(), 1); }
        std::thread::sleep(Duration::from_secs(120));
        unsafe { _exit(0); }
    }
    unsafe { close(fds[1]); }
    let mut b = [0u8; 1];
    unsafe { read(fds[0], b.as_mut_ptr(), 1); }
    (pid, fds[0])
}

/// Write `mib` MiB to `path` in 1 MiB writes in a supervised child: (MiB written, errno of the first refusal).
fn write_mib(path: &str, mib: usize, append: bool) -> (i32, usize, i32, f32) {
    let cp = std::ffi::CString::new(path).unwrap();
    supervised(move || {
        let buf = vec![0x5Au8; 1 << 20];
        let fd = unsafe { open(cp.as_ptr(), 0o102 | if append { 0o2000 } else { 0 }, 0o600) };
        if fd < 0 { return (0, errno()); }
        let mut n = 0usize;
        while n < mib {
            let w = unsafe { write(fd, buf.as_ptr(), buf.len()) };
            if w < buf.len() as isize { let e = if w < 0 { errno() } else { ENOMEM }; unsafe { close(fd); } return (n, e); }
            n += 1;
        }
        unsafe { close(fd); }
        (n, 0)
    })
}

fn drop_clean_cache() {
    unsafe { libc_sync(); }
    let _ = std::fs::write("/proc/sys/vm/drop_caches", "3\n");
}
extern "C" { #[link_name = "sync"] fn libc_sync(); }

/// Mount a tmpfs (memfs: the page cache) of `mib` MiB at `dir`. /tmp and /dev/shm are the VFS's own pool, which never
/// goes through the page cache's make_room.
fn mount_tmpfs(dir: &str, mib: usize) -> Result<(), i32> {
    let c = |s: &str| std::ffi::CString::new(s).unwrap();
    let (d, t, opt) = (c(dir), c("tmpfs"), c(&format!("size={mib}m")));
    unsafe { mkdir(d.as_ptr(), 0o755); }
    if unsafe { mount(t.as_ptr(), d.as_ptr(), t.as_ptr(), 0, opt.as_ptr() as *const _) } != 0 { let e = errno(); unsafe { rmdir(d.as_ptr()); } return Err(e); }
    Ok(())
}
fn umount_tmpfs(dir: &str) {
    let d = std::ffi::CString::new(dir).unwrap();
    unsafe { umount(d.as_ptr()); rmdir(d.as_ptr()); }
}

/// (a) free-low: a mounted tmpfs holds RAM/4 of dirty (unreclaimable) pages, anonymous memory pins free down to RAM/16:
/// under the cache's hard floor (RAM/12), above the reserve (RAM/32). 13 MiB more must be written in full with no OOM
/// kill: a write uses the fault policy, only the reserve refuses it. Not reaching that state is a failure.
fn case_tmpfs_floor_a() -> u32 {
    let base = kmem();
    let total_mib = base.total as usize * 4 / 1024;
    const D: &str = "/tmp/oomfloora";
    if let Err(e) = mount_tmpfs(D, total_mib / 2) { return fail("tmpfs_floor_a", format!("mount failed errno={e}")); }
    drop_clean_cache();
    let fill = total_mib / 4;
    let (st0, n0, e0, _) = write_mib(&format!("{D}/fill"), fill, false);
    if st0 != 0 || e0 != 0 || n0 != fill { umount_tmpfs(D); return fail("tmpfs_floor_a", format!("fill stopped at {n0}/{fill} MiB errno={e0} status={st0:#x}")); }
    let (pinner, rfd) = spawn_pinner(base.total / 16);
    let k = kmem();
    let kills0 = k.ctr.get("oom_kills").copied().unwrap_or(0);
    let (floor, cached) = (base.total / 12, meminfo("Cached:"));
    let (st, cnt, er, secs) = write_mib(&format!("{D}/f"), 13, false);
    let kills = kmem().ctr.get("oom_kills").copied().unwrap_or(0) - kills0;
    unsafe { kill(pinner, SIGKILL); }
    let _ = reap(pinner);
    unsafe { close(rfd); }
    umount_tmpfs(D);
    let reached = k.ok && k.free < floor && k.free > k.reserve;
    let m = format!("written={cnt}/13 MiB errno={er} status={st:#x} oom_kills+={kills} free_at_start={} MiB (hard_floor {} MiB reserve {} MiB) tmpfs={fill} MiB Cached={cached}kB {secs:.1}s",
        k.free * 4 / 1024, floor * 4 / 1024, k.reserve * 4 / 1024);
    if !reached { return fail("tmpfs_floor_a", format!("free not in (reserve, hard_floor): {m}")); }
    if st == 0 && er == 0 && cnt == 13 && kills == 0 { pass("tmpfs_floor_a", m) } else { fail("tmpfs_floor_a", m) }
}

/// A full machine: a killable hog holds all memory down to 12 MiB above the reserve, then an unkillable writer puts
/// 64 MiB into tmpfs. The write must wait for the OOM killer, which takes the hog, and land in full. Run on both
/// tmpfs implementations: /dev/shm (the VFS pool, also /tmp and memfds) and a mounted one (memfs, the page cache).
fn case_tmpfs_wait() -> u32 {
    const D: &str = "/tmp/oomwait";
    const MIB: usize = 64;
    let total_mib = kmem().total as usize * 4 / 1024;
    if let Err(e) = mount_tmpfs(D, total_mib / 2) { return fail("tmpfs_wait", format!("mount failed errno={e}")); }
    let mut f = 0;
    for (name, path) in [("tmpfs_wait_pool", "/dev/shm/oomwait".to_string()), ("tmpfs_wait_mount", format!("{D}/f"))] {
        drop_clean_cache();
        let k = kmem();
        let kills0 = k.ctr.get("oom_kills").copied().unwrap_or(0);
        let (hog, rfd) = spawn_pinner_adj(k.reserve + 12 * 256 - 2 * 256, "1000");
        let free0 = kmem().free;
        let buf = vec![0x5Au8; 1 << 20];
        let cp = std::ffi::CString::new(path.as_str()).unwrap();
        let (st, cnt, er, secs) = supervised(|| {
            let _ = std::fs::write("/proc/self/oom_score_adj", "-1000");
            let fd = unsafe { open(cp.as_ptr(), 0o102, 0o600) };
            if fd < 0 { return (0, errno()); }
            // A short count (the part that fitted) is fine; the next write carries on from there.
            let mut done = 0usize;
            while done < MIB << 20 {
                let o = done & ((1 << 20) - 1);
                let w = unsafe { write(fd, buf[o..].as_ptr(), buf.len() - o) };
                if w <= 0 { let e = errno(); unsafe { close(fd); } return (done >> 20, e); }
                done += w as usize;
            }
            unsafe { close(fd); }
            (done >> 20, 0)
        });
        let kills = kmem().ctr.get("oom_kills").copied().unwrap_or(0) - kills0;
        // Still alive: this is the kill it dies of, and then the OOM count tells.
        unsafe { kill(hog, SIGKILL); }
        let _ = reap(hog);
        unsafe { close(rfd); }
        let intact = std::fs::read(&path).map_or(false, |v| v.len() == MIB << 20 && v.iter().all(|&b| b == 0x5A));
        let _ = std::fs::remove_file(&path);
        let m = format!("written={cnt}/{MIB} MiB errno={er} status={st:#x} oom_kills+={kills} intact={intact} free_at_start={} MiB reserve={} MiB {secs:.1}s", free0 * 4 / 1024, k.reserve * 4 / 1024);
        f += if st == 0 && er == 0 && cnt == MIB && kills >= 1 && intact { pass(name, m) } else { fail(name, m) };
    }
    umount_tmpfs(D);
    f
}

/// The same shortage for the other ways to fill a file of the built-in /dev/shm: fallocate, stores to a shared mapping (the page
/// fault makes the pages, mmap itself takes none), and a write to a loop device on such a file; and stores to a shared mapping
/// of a file on a mounted tmpfs, whose pages come from the page cache. Each needs 64 MiB while a process holds all but 10 MiB,
/// and each has to succeed after that one was stopped; they gave ENOMEM (the loop device EIO, the mounted tmpfs SIGBUS) at once.
fn case_tmpfs_wait_ops() -> u32 {
    extern "C" { fn fallocate(fd: i32, mode: i32, off: i64, len: i64) -> i32; fn ioctl(fd: i32, req: u64, ...) -> i32; fn pread(fd: i32, b: *mut u8, n: usize, off: i64) -> isize; fn fsync(fd: i32) -> i32; }
    const LEN: usize = 64 << 20;
    const D: &str = "/tmp/oomwaitops";
    let mut f = 0;
    for name in ["tmpfs_wait_fallocate", "tmpfs_wait_mmap", "tmpfs_wait_mmap_mount", "tmpfs_wait_loop"] {
        let mounted = name == "tmpfs_wait_mmap_mount";
        if mounted {
            if let Err(e) = mount_tmpfs(D, (LEN >> 20) + 16) { f += fail(name, format!("mount: errno {e}")); continue; }
        }
        let p = if mounted { "/tmp/oomwaitops/f" } else { "/dev/shm/oomwaitops" };
        let cp = std::ffi::CString::new(p).unwrap();
        let _ = std::fs::remove_file(p);
        let fd = unsafe { open(cp.as_ptr(), 0o102, 0o600) };
        if fd < 0 { return f + fail(name, format!("open: errno {}", errno())); }
        let mapped = name.starts_with("tmpfs_wait_mmap");
        if mapped { unsafe { ftruncate(fd, LEN as i64); } }
        // The loop device is set up while there is memory.
        let mut lp = -1;
        if name == "tmpfs_wait_loop" {
            unsafe { ftruncate(fd, LEN as i64); }
            for n in 0..8 {
                let dev = std::ffi::CString::new(format!("/dev/loop{n}")).unwrap();
                let l = unsafe { open(dev.as_ptr(), 2, 0) };
                if l < 0 { continue; }
                if unsafe { ioctl(l, 0x4C00, fd) } == 0 { lp = l; break; } // LOOP_SET_FD; EBUSY: the next one
                unsafe { close(l); }
            }
            if lp < 0 { unsafe { close(fd); } f += fail(name, format!("no loop device: errno {}", errno())); continue; }
        }
        drop_clean_cache();
        let k = kmem();
        let kills0 = k.ctr.get("oom_kills").copied().unwrap_or(0);
        let (hog, rfd) = spawn_pinner_adj(k.reserve + 12 * 256 - 2 * 256, "1000");
        let buf = vec![0x5Au8; 1 << 20];
        let (st, cnt, er, secs) = supervised(|| {
            let _ = std::fs::write("/proc/self/oom_score_adj", "-1000");
            match name {
                "tmpfs_wait_fallocate" => if unsafe { fallocate(fd, 0, 0, LEN as i64) } == 0 { (LEN >> 20, 0) } else { (0, errno()) },
                "tmpfs_wait_mmap" | "tmpfs_wait_mmap_mount" => {
                    let p = unsafe { mmap(std::ptr::null_mut(), LEN, 3, 1, fd, 0) };
                    if p as isize == -1 { return (0, errno()); }
                    for o in (0..LEN).step_by(4096) { unsafe { p.add(o).write_volatile(0x5A); } }
                    (LEN >> 20, 0)
                }
                _ => {
                    for i in 0..LEN >> 20 {
                        let mut o = 0;
                        while o < buf.len() {
                            let w = unsafe { write(lp, buf[o..].as_ptr(), buf.len() - o) };
                            if w <= 0 { return (i, if w == 0 { -1 } else { errno() }); }
                            o += w as usize;
                        }
                    }
                    if unsafe { fsync(lp) } != 0 { return (LEN >> 20, errno()); }
                    (LEN >> 20, 0)
                }
            }
        });
        let kills = kmem().ctr.get("oom_kills").copied().unwrap_or(0) - kills0;
        unsafe { kill(hog, SIGKILL); }
        let _ = reap(hog);
        unsafe { close(rfd); }
        let mut good = true;
        if lp >= 0 {
            // What was written has to be in the file behind the device.
            let mut b = [0u8; 4096];
            for o in (0..LEN).step_by(1 << 20) { good &= unsafe { pread(fd, b.as_mut_ptr(), 4096, o as i64) } == 4096 && b.iter().all(|&x| x == 0x5A); }
            unsafe { ioctl(lp, 0x4C01, 0); close(lp); } // LOOP_CLR_FD
        }
        if mapped {
            let mut b = [0u8; 1];
            for o in (0..LEN).step_by(4096) { good &= unsafe { pread(fd, b.as_mut_ptr(), 1, o as i64) } == 1 && b[0] == 0x5A; }
        }
        unsafe { close(fd); }
        let _ = std::fs::remove_file(p);
        if mounted { umount_tmpfs(D); }
        let m = format!("{cnt}/{} MiB errno={er} status={st:#x} oom_kills+={kills} content={good} {secs:.1}s", LEN >> 20);
        f += if st == 0 && er == 0 && cnt == LEN >> 20 && kills >= 1 && good { pass(name, m) } else { fail(name, m) };
    }
    f
}

/// (b) cache-cap: tmpfs mounted size=3/4 RAM (above the RAM/2 cache cap, pagecache.rs:200, so ENOSPC cannot be
/// the cause), memory plentiful; write RAM/2 + 13 MiB. At cached + 1 > cap make_room(1,false) refuses
/// (pagecache.rs:1021) although nothing is short.
fn case_tmpfs_floor_b() -> u32 {
    let c = |s: &str| std::ffi::CString::new(s).unwrap();
    let base = kmem();
    let total_mib = base.total as usize * 4 / 1024;
    drop_clean_cache();
    let (dir, fsn) = (c("/tmp/oomcapb"), c("tmpfs"));
    let opt = c(&format!("size={}m", total_mib * 3 / 4));
    unsafe { mkdir(dir.as_ptr(), 0o755); }
    if unsafe { mount(fsn.as_ptr(), dir.as_ptr(), fsn.as_ptr(), 0, opt.as_ptr() as *const _) } != 0 {
        let e = errno(); unsafe { rmdir(dir.as_ptr()); }
        return fail("tmpfs_floor_b", format!("mount failed errno={e}"));
    }
    let kills0 = kmem().ctr.get("oom_kills").copied().unwrap_or(0);
    let free0 = kmem().free;
    let cap = total_mib / 2;
    let want = cap + 13;
    let (st, cnt, er, secs) = write_mib("/tmp/oomcapb/f", want, false);
    let k = kmem();
    let (shmem, cached) = (meminfo("Shmem:"), meminfo("Cached:"));
    let kills = k.ctr.get("oom_kills").copied().unwrap_or(0) - kills0;
    let _ = std::fs::remove_file("/tmp/oomcapb/f");
    unsafe { umount(dir.as_ptr()); rmdir(dir.as_ptr()); }
    let m = format!("written={cnt}/{want} MiB errno={er} status={st:#x} oom_kills+={kills} free_at_start={} MiB cap={cap} MiB size=3/4 RAM Shmem={shmem}kB Cached={cached}kB {secs:.1}s", free0 * 4 / 1024);
    if st == 0 && er == 0 && cnt == want && kills == 0 { pass("tmpfs_floor_b", m) } else { fail("tmpfs_floor_b", m) }
}

/// pwrite(2) on one shared /dev/shm descriptor from four threads: every page lands at its own offset and the
/// descriptor's offset does not move (done as seek, write, seek back it lost pages to the other threads' seeks).
fn case_tmpfs_pwrite() -> u32 {
    use std::os::unix::fs::FileExt;
    use std::io::Seek;
    const N: usize = 4; const PAGES: usize = 4096;
    let path = "/dev/shm/oompwrite";
    let mut f = match std::fs::OpenOptions::new().read(true).write(true).create(true).truncate(true).open(path) { Ok(f) => f, Err(e) => return fail("tmpfs_pwrite", format!("open {e}")) };
    let errs: usize = std::thread::scope(|s| {
        let hs: Vec<_> = (0..N).map(|t| { let f = &f; s.spawn(move || {
            (t..PAGES).step_by(N).filter(|&p| !matches!(f.write_at(&[(p % 251) as u8 + 1; 4096], (p * 4096) as u64), Ok(4096))).count()
        }) }).collect();
        hs.into_iter().map(|h| h.join().unwrap_or(1)).sum()
    });
    let pos = f.stream_position().unwrap_or(u64::MAX);
    let v = std::fs::read(path).unwrap_or_default();
    let bad = (0..PAGES).filter(|&p| v.get(p * 4096..(p + 1) * 4096).map_or(true, |b| b.iter().any(|&x| x != (p % 251) as u8 + 1))).count();
    let _ = std::fs::remove_file(path);
    let m = format!("threads={N} pages={PAGES} misplaced={bad} errors={errs} offset={pos} len={}", v.len());
    if bad == 0 && errs == 0 && pos == 0 && v.len() == PAGES * 4096 { pass("tmpfs_pwrite", m) } else { fail("tmpfs_pwrite", m) }
}

/// Buffered write throughput with no memory pressure (lane bufwait perf gate): 1 MiB writes of `mib` MiB to a mounted
/// tmpfs (memfs: page cache, fill_write), /dev/shm (the VFS pool) and /home (f2fs, write-through), best of 5,
/// `wrbench: <tmpfs|tmppool|f2fs> <MB/s>` lines.
fn case_wrbench() -> u32 {
    let total_mib = kmem().total as usize * 4 / 1024;
    let mib = (total_mib / 8).min(256);
    if let Err(e) = mount_tmpfs("/tmp/wrbench", mib + 16) { return fail("wrbench", format!("mount failed errno={e}")); }
    for (fs, path) in [("tmpfs", "/tmp/wrbench/f"), ("tmppool", "/dev/shm/wrbench"), ("f2fs", "/home/wrbench")] {
        let buf = vec![0x3Cu8; 1 << 20];
        let mut best = 0f64;
        for _ in 0..5 {
            let t0 = Instant::now();
            let cp = std::ffi::CString::new(path).unwrap();
            let fd = unsafe { open(cp.as_ptr(), 0o1102, 0o600) }; // O_RDWR|O_CREAT|O_TRUNC
            if fd < 0 { println!("wrbench: {fs} open errno={}", errno()); break; }
            let mut n = 0;
            while n < mib { if unsafe { write(fd, buf.as_ptr(), buf.len()) } < buf.len() as isize { break; } n += 1; }
            unsafe { close(fd); }
            let r = n as f64 / t0.elapsed().as_secs_f64();
            if r > best { best = r; }
            let _ = std::fs::remove_file(path);
        }
        println!("wrbench: {fs} {best:.1} MB/s ({mib} MiB x5, best)");
    }
    umount_tmpfs("/tmp/wrbench");
    0
}

/// Hold anonymous memory until free pages are within `margin` of the reserve, tell `wfd`, then sleep forever.
fn hog_hold(wfd: i32, reserve: i64, margin: i64) -> ! {
    const CHUNK: usize = 1 << 20;
    loop {
        let k = kmem();
        if k.ok && k.free <= reserve + margin { break; }
        let p = unsafe { mmap(std::ptr::null_mut(), CHUNK, 3, 0x22, -1, 0) };
        if p as isize == -1 { break; }
        let mut o = 0;
        while o < CHUNK { unsafe { *p.add(o) = 1; } o += 4096; }
    }
    unsafe { write(wfd, b"h".as_ptr(), 1); }
    loop { thread::sleep(Duration::from_secs(1)); }
}

/// Grow kernel-held memory until free memory is really gone (below a quarter of the reserve, or the OOM killer has acted:
/// the kernel heap stops at that quarter for a caller that can wait), then keep going for a while so a kill and the recovery are exercised. Per iteration: a loopback TCP connection (both socket rings
/// are allocated for it), a pipe with a 1 MiB ring written non-blocking, and an epoll item. A clean refusal
/// (ENOMEM/ENOBUFS) of the kernel ends it too. Returns (iterations, errno, 0 = ran its course).
fn grow_kernel(reserve: i64) -> (usize, i32) {
    #[repr(C)] struct SockAddrIn { fam: u16, port: u16, addr: u32, zero: [u8; 8] }
    extern "C" { fn bind(fd: i32, a: *const u8, l: u32) -> i32; fn listen(fd: i32, n: i32) -> i32; fn connect(fd: i32, a: *const SockAddrIn, l: u32) -> i32; }
    unsafe { setrlimit(7, &[1 << 20, 1 << 20]); } // RLIMIT_NOFILE
    let ep = unsafe { epoll_create1(0) };
    if ep < 0 { return (0, errno()); }
    let sa = SockAddrIn { fam: 2, port: 0x3a1f, addr: 0x0100007f, zero: [0; 8] }; // 127.0.0.1:8000 + (network order)
    let ls = unsafe { socket(2, 1, 0) };
    unsafe { bind(ls, (&raw const sa).cast(), 16); listen(ls, 4096); }
    let buf = vec![0xa5u8; 1 << 20];
    let t0 = Instant::now();
    let kills = |k: &Kmem| k.ctr.get("oom_kills").copied().unwrap_or(0);
    let kills0 = kills(&kmem());
    let (mut n, mut after) = (0usize, 0usize);
    loop {
        if t0.elapsed().as_secs() > 60 || n >= 200_000 || after >= 400 { return (n, 0); }
        let c = unsafe { socket(2, 1, 0) };
        if c < 0 { return (n, errno()); }
        unsafe { fcntl(c, 4, 0x800); connect(c, &sa, 16); }
        let mut p = [0i32; 2];
        if unsafe { pipe(p.as_mut_ptr()) } != 0 { return (n, errno()); }
        unsafe { fcntl(p[1], 1031, 1 << 20); fcntl(p[1], 4, 0x800); write(p[1], buf.as_ptr(), buf.len()); }
        let mut ev = [0u8; 16];
        ev[0] = 1; // EPOLLIN
        if unsafe { epoll_ctl(ep, 1, p[0], ev.as_mut_ptr()) } != 0 { return (n, errno()); }
        n += 1;
        if n % 8 == 0 {
            let k = kmem();
            if k.ok && (k.free < reserve / 4 || kills(&k) > kills0 || after > 0) { after += 8; }
        }
    }
}

fn case_kheap_pressure() -> u32 {
    const MARGIN: i64 = 2048;
    let base = kmem();
    let kills0 = base.ctr.get("oom_kills").copied().unwrap_or(0);
    let mut hp = [0i32; 2];
    unsafe { pipe(hp.as_mut_ptr()); }
    let hog = unsafe { fork() };
    if hog == 0 { unsafe { close(hp[0]); } hog_hold(hp[1], base.reserve, MARGIN); }
    unsafe { close(hp[1]); }
    let mut b = 0u8;
    let n = unsafe { read(hp[0], &mut b, 1) };
    unsafe { close(hp[0]); }
    if n != 1 { let st = reap(hog); return fail("kheap_pressure", format!("hog died before holding memory (status {st:#x})")); }
    let start = kmem();
    let mut bad = Vec::new();
    // more growth than there is free memory, so only a kill (or a clean refusal) can end it
    let cap = base.reserve; // the grower runs until free < reserve/4, then 400 more iterations
    let mut gp = [0i32; 2];
    unsafe { pipe(gp.as_mut_ptr()); }
    let t0 = Instant::now();
    let g = unsafe { fork() };
    if g == 0 {
        unsafe { close(gp[0]); }
        let (n, e) = grow_kernel(cap);
        let s = format!("{n} {e}");
        unsafe { write(gp[1], s.as_ptr(), s.len()); _exit(0); }
    }
    unsafe { close(gp[1]); }
    let gst = reap(g);
    let mut buf = [0u8; 64];
    let m = unsafe { read(gp[0], buf.as_mut_ptr(), 64) };
    unsafe { close(gp[0]); }
    let txt = String::from_utf8_lossy(&buf[..m.max(0) as usize]).to_string();
    let mut it = txt.split_whitespace();
    let gn: usize = it.next().and_then(|v| v.parse().ok()).unwrap_or(0);
    let ger: i32 = it.next().and_then(|v| v.parse().ok()).unwrap_or(0);
    let secs = t0.elapsed().as_secs_f32();
    // the hog: dead by SIGKILL, or still alive after a clean refusal
    let mut hst = 0;
    let mut hog_done = false;
    for _ in 0..200 {
        let mut st = 0;
        if unsafe { waitpid(hog, &mut st, 1) } == hog { hst = st; hog_done = true; break; }
        thread::sleep(Duration::from_millis(50));
    }
    if !hog_done { unsafe { kill(hog, SIGKILL); } hst = reap(hog); }
    let hog_killed = hog_done && signaled(hst) == Some(SIGKILL);
    let g_killed = signaled(gst) == Some(SIGKILL);
    let refused = gst >= 0 && signaled(gst).is_none() && (ger == ENOMEM || ger == 105 /* ENOBUFS */);
    if !hog_killed && !g_killed && !refused { bad.push(format!("neither killed the hog nor refused the growth (grew {gn} iterations, errno {ger})")); }
    if let Some(s) = signaled(gst) { if s != SIGKILL { bad.push(format!("grower died with signal {s}")); } }
    thread::sleep(Duration::from_secs(3));
    match std::process::Command::new("/bin/echo").arg("alive").output() {
        Ok(o) if o.status.success() && o.stdout.starts_with(b"alive") => {}
        r => bad.push(format!("fork+exec echo: {:?}", r.map(|o| o.status))),
    }
    if unsafe { kill(1, 0) } != 0 { bad.push("init gone".to_string()); }
    let k = kmem();
    let slack = k.total / 50 + 4096;
    if base.free - k.free > slack { bad.push(format!("leaked {} KiB (slack {} KiB)", (base.free - k.free) * 4, slack * 4)); }
    let kills = k.ctr.get("oom_kills").copied().unwrap_or(0) - kills0;
    let grown = |c: &str| k.ctr.get(c).copied().unwrap_or(0) - base.ctr.get(c).copied().unwrap_or(0);
    // `null`: allocations that could wait and got nothing, not even from the last part of the reserve.
    let (dips, nulls) = (grown("oom_kslow_dips"), grown("oom_kslow_null"));
    let m = format!("hog_killed={hog_killed} grower_killed={g_killed} grew={gn} iterations errno={ger} oom_kills=+{kills} dips=+{dips} null=+{nulls} free_pages {} -> {} -> {} {secs:.1}s {}",
        base.free, start.free, k.free, bad.join("; "));
    if bad.is_empty() { pass("kheap_pressure", m) } else { fail("kheap_pressure", m) }
}

/// Give every other page of a fresh mapping of `n` pages another protection: about `n` mappings. The first error, 0 = all done.
fn stripe(n: usize) -> (*mut u8, i32) {
    let p = unsafe { mmap(std::ptr::null_mut(), n * 4096, 3, 0x4022, -1, 0) };
    if p as isize == -1 { return (std::ptr::null_mut(), errno()); }
    for i in (1..n).step_by(2) {
        if unsafe { mprotect(p.add(i * 4096), 4096, 1) } != 0 { return (p, errno()); }
    }
    (p, 0)
}

/// kscatter -- opt-in (runtests `oomkscatter`, boot knob kmem.failinj=1): the kernel heap finds no contiguous block above 4 KiB
/// for this process (`scatter 1`: what fragmented memory does), so its large blocks consist of scattered pages (mm/src/vheap.rs).
/// A mapping table above 512 KiB must grow and be copied by fork, 1000 times without losing a page, and when any single page
/// of such a block is refused the call must fail with ENOMEM or work, and the next one work.
fn case_kscatter() -> u32 {
    const NAME: &str = "kscatter";
    const VMAS: usize = 8000;
    if std::fs::metadata(KFAIL_KNOB).is_err() { return fail(NAME, format!("{KFAIL_KNOB} missing (boot with kmem.failinj=1)")); }
    // Freed blocks wait for a batch: live and pending pages are looked at apart.
    let sc = |k: &Kmem, n: &str| k.ctr.get(&format!("scattered_heap_{n}")).copied().unwrap_or(-1);
    let mut bad: Vec<String> = Vec::new();
    let fork_once = |p: *mut u8| -> Result<(), i32> {
        let c = unsafe { fork() };
        if c == 0 { unsafe { *p = 7; _exit(if *p.add(4096) == 0 { 3 } else { 4 }) } }
        if c < 0 { return Err(errno()); }
        let st = reap(c);
        if st == 3 << 8 { Ok(()) } else { Err(1000 + st) }
    };
    let (st, nbad, _, secs) = supervised(|| {
        let mut bad = 0;
        let mut note = |ok: bool, m: String| { println!("kscatter: {} {m}", if ok { "ok" } else { bad += 1; "FAIL" }); };
        let k0 = kmem();
        let e = knob_cmd("scatter 1");
        note(e == 0, format!("knob armed (errno {e})"));
        let (p, e) = stripe(VMAS);
        let k1 = kmem();
        let (blocks, live) = (sc(&k1, "blocks") - sc(&k0, "blocks"), sc(&k1, "live_pages") - sc(&k0, "live_pages"));
        note(e == 0 && blocks > 0 && live >= 128, format!("{VMAS} mappings (errno {e}): {blocks} scattered blocks made, {live} pages in use now"));
        if p.is_null() { return (bad, 0); }
        // 1000 forks; the copy of the table is a scattered block each time.
        let mut worst = Ok(());
        let _ = fork_once(p);
        let k2 = kmem();
        for _ in 0..1000 { let r = fork_once(p); if r.is_err() { worst = r; break; } }
        let k3 = kmem();
        let lost = (k2.free - sc(&k3, "pending_pages")) - k3.free;
        note(worst.is_ok(), format!("1000 forks ({worst:?})"));
        note(sc(&k3, "blocks") - sc(&k2, "blocks") >= 1000, format!("{} scattered blocks for them", sc(&k3, "blocks") - sc(&k2, "blocks")));
        note(sc(&k3, "live_pages") <= sc(&k2, "live_pages") + 64 && lost < 2048,
            format!("no page lost: live {} -> {}, free pages down by {lost}", sc(&k2, "live_pages"), sc(&k3, "live_pages")));
        // Refuse the N-th page of the blocks, N growing, until a whole fork needs fewer.
        let (mut n, mut failed, mut wrong, mut after) = (1usize, 0, 0, 0);
        while n < 4096 {
            let f0 = sc(&kmem(), "failures");
            knob_cmd(&format!("scatterfail {n}"));
            match fork_once(p) { Ok(()) => {} Err(ENOMEM) | Err(EAGAIN) => failed += 1, Err(_) => wrong += 1 }
            knob_cmd("scatterfail 0");
            if fork_once(p).is_err() { after += 1; }
            if sc(&kmem(), "failures") == f0 { break; }
            n += 1 + n / 8;
        }
        note(failed > 0 && wrong == 0 && after == 0, format!("page refusals up to number {n}: {failed} forks failed cleanly, {wrong} wrongly, {after} did not work afterwards"));
        // The same for growing the table.
        let (mut failed, mut wrong) = (0, 0);
        for n in [1usize, 2, 3, 9, 40, 200] {
            knob_cmd(&format!("scatterfail {n}"));
            let (q, e) = stripe(3000);
            knob_cmd("scatterfail 0");
            if e == ENOMEM { failed += 1; } else if e != 0 { wrong += 1; }
            if !q.is_null() && unsafe { munmap(q, 3000 * 4096) } != 0 { wrong += 1; }
        }
        note(wrong == 0, format!("table growth with a refused page: {failed} of 6 failed cleanly, {wrong} wrongly"));
        let e = unsafe { munmap(p, VMAS * 4096) };
        note(e == 0, "unmapped".to_string());
        // 300 processes at once: their kernel stacks have to be made anew, from single pages.
        let stacks = || std::fs::read_to_string("/proc/kstackstat").unwrap_or_default().lines()
            .find_map(|l| l.strip_prefix("scattered_stacks ").and_then(|v| v.trim().parse::<i64>().ok())).unwrap_or(-1);
        let s0 = stacks();
        let mut hold = [0i32; 2];
        unsafe { pipe(hold.as_mut_ptr()); }
        let mut kids = Vec::new();
        for _ in 0..300 {
            let c = unsafe { fork() };
            if c == 0 { unsafe { close(hold[1]); let mut b = [0u8; 1]; read(hold[0], b.as_mut_ptr(), 1); _exit(5); } }
            if c < 0 { break; }
            kids.push(c);
        }
        unsafe { close(hold[1]); }
        let n = kids.len();
        let good = kids.into_iter().filter(|&c| reap(c) == 5 << 8).count();
        unsafe { close(hold[0]); }
        note(good == 300 && stacks() - s0 >= 200, format!("300 processes at once: {n} made, {good} ended well, {} kernel stacks of single pages", stacks() - s0));
        knob_cmd("0");
        (bad, 0)
    });
    knob_cmd("0");
    if st != 0 { bad.push(format!("worker ended with status {st:#x}")); }
    if nbad != 0 { bad.push(format!("{nbad} checks failed")); }
    let k = kmem();
    if sc(&k, "irq_refused") != 0 { bad.push(format!("{} requests in IRQ context", sc(&k, "irq_refused"))); }
    if sc(&k, "phys_refused") != 0 { bad.push(format!("{} physical addresses of scattered memory asked for", sc(&k, "phys_refused"))); }
    let m = format!("{secs:.1}s peak {} pages {}", sc(&k, "peak_pages"), bad.join("; "));
    if bad.is_empty() { pass(NAME, m) } else { fail(NAME, m) }
}

/// The slow path of `GlobalAlloc::alloc`, driven by the probes of mm/src/kfail.rs (the buddy really has no block for
/// Largest free buddy order from `/proc/kmemstat` (-1 when unreadable).
fn largest_free_order() -> i64 {
    for _ in 0..5 {
        if let Ok(t) = std::fs::read_to_string("/proc/kmemstat") {
            for l in t.lines() {
                if let Some(v) = l.strip_prefix("largest_free_order ") { return v.trim().parse().unwrap_or(-1); }
            }
        }
        thread::sleep(Duration::from_millis(5));
    }
    -1
}

/// kfrag -- opt-in (runtests `oomkfrag`): free memory is fragmented into single pages (the state forkbomb/threads
/// leave behind) and the kernel heap is under pressure; every path that used to ask for one large contiguous kernel
/// block must answer with data or ENOMEM and the kernel must carry on: the socket table growing past 128 and 256
/// entries (listeners re-armed by the network daemon), /proc files read, poll over many fds, exec with a large
/// argument list, a large shared mapping of a tmpfs file.
fn case_kfrag() -> u32 {
    const MIB: usize = 1 << 20;
    #[repr(C)] struct SockAddrIn { fam: u16, port: u16, addr: u32, zero: [u8; 8] }
    extern "C" { fn bind(fd: i32, a: *const u8, l: u32) -> i32; fn listen(fd: i32, n: i32) -> i32; fn connect(fd: i32, a: *const SockAddrIn, l: u32) -> i32; fn madvise(a: *mut u8, l: usize, adv: i32) -> i32; }
    let base = kmem();
    let (st, nbad, _, secs) = supervised(|| {
        let mut bad = 0usize;
        let mut note = |what: &str, ok: bool, got: String| { if !ok { println!("kfrag: FAIL {what}: {got}"); bad += 1; } };
        // 1. take (almost) all free memory, then give back every other page: only single pages are free.
        // Rounds with smaller pieces and a smaller reserve follow until no large block is left (largest free
        // order 4 or less) or a round gains nothing; the result is printed either way.
        let k = kmem();
        let mut chunks: Vec<(*mut u8, usize)> = Vec::new();
        let mut done = 0usize; // chunks already fragmented
        let mut lo = -1;
        for (sz, keep) in [(MIB, 4096i64), (64 << 10, 1024), (4096, 256), (4096, 64)] {
            loop {
                let k = kmem();
                if k.ok && k.free <= k.reserve + keep { break; }
                let p = unsafe { mmap(std::ptr::null_mut(), sz, 3, 0x22, -1, 0) };
                if p as isize == -1 { break; }
                let mut o = 0;
                while o < sz { unsafe { *p.add(o) = 1; } o += 4096; }
                chunks.push((p, sz));
            }
            for &(c, sz) in &chunks[done..] {
                // every other page of a piece goes back; a single page piece stays as it is
                let mut o = 4096;
                while o < sz { unsafe { madvise(c.add(o), 4096, 4); } o += 8192; }
            }
            done = chunks.len();
            lo = largest_free_order();
            if (0..=4).contains(&lo) { break; }
        }
        println!("kfrag: held {} pieces ({} MiB of {} MiB), largest free order {lo}{}", chunks.len(),
            chunks.iter().map(|c| c.1).sum::<usize>() >> 20, k.total * 4 / 1024,
            if (0..=4).contains(&lo) { "" } else { " (fragmentation not reached)" });
        note("fragmentation", (0..=4).contains(&lo), format!("not reached, largest free order {lo}: the rest proves nothing"));
        let okerr = |e: i32| e == ENOMEM || e == 105 || e == 24 || e == 23 || e == EAGAIN || e == 7;
        // 2. /proc files whose text can pass 32 KiB
        for f in ["/proc/kmemstat", "/proc/sysstat", "/proc/pollfds"] {
            for _ in 0..20 {
                if let Err(e) = std::fs::read(f) { let e = e.raw_os_error().unwrap_or(0); note(&format!("read {f}"), okerr(e) || e == 2, format!("errno {e}")); }
            }
        }
        // 3. the socket table past 128 and 256 entries: loopback connections, each re-arming a listener
        unsafe { setrlimit(7, &[1 << 20, 1 << 20]); }
        let sa = SockAddrIn { fam: 2, port: 0x3b1f, addr: 0x0100007f, zero: [0; 8] };
        let ls = unsafe { socket(2, 1, 0) };
        let bound = unsafe { bind(ls, (&raw const sa).cast(), 16) } == 0 && unsafe { listen(ls, 4096) } == 0;
        let mut socks = vec![ls];
        let (mut made, mut refused) = (0, 0);
        for _ in 0..700 {
            let c = unsafe { socket(2, 1, 0) };
            if c < 0 { let e = errno(); note("socket", okerr(e), format!("errno {e}")); refused += 1; break; }
            // Each socket takes about 0.5 MiB of buffers. Leave memory for the steps below: with none left the OOM killer
            // rightly ends this process, and that is not what this case is about.
            if socks.len() % 8 == 0 { let k = kmem(); if k.ok && k.free < k.reserve + 16384 { unsafe { close(c); } break; } }
            unsafe { fcntl(c, 4, 0x800); }
            if unsafe { connect(c, &sa, 16) } < 0 { let e = errno(); if e != 115 && !okerr(e) { note("connect", false, format!("errno {e}")); } }
            socks.push(c);
            made += 1;
        }
        thread::sleep(Duration::from_secs(1));
        println!("kfrag: listener {bound}, {made} sockets made, {refused} refused");
        // 4. poll over 1500 fds (a tag array of tens of KiB)
        let mut pf: Vec<u8> = Vec::new();
        let mut pipes = Vec::new();
        for _ in 0..750 {
            let mut p = [0i32; 2];
            if unsafe { pipe(p.as_mut_ptr()) } != 0 { break; }
            pipes.push(p);
            for fd in p { pf.extend_from_slice(&fd.to_le_bytes()); pf.extend_from_slice(&1i16.to_le_bytes()); pf.extend_from_slice(&0i16.to_le_bytes()); }
        }
        let r = unsafe { poll(pf.as_mut_ptr(), (pf.len() / 8) as u64, 0) };
        if r < 0 { let e = errno(); note("poll", okerr(e) || e == 22, format!("errno {e}")); }
        // 5. exec with a large argument list
        let args: Vec<String> = (0..64).map(|_| "x".repeat(16 * 1024)).collect();
        match std::process::Command::new("/bin/true").args(&args).status() {
            Ok(_) => {}
            Err(e) => { let e = e.raw_os_error().unwrap_or(0); note("exec", okerr(e) || e == 7, format!("errno {e}")); }
        }
        // 6. a large shared mapping of a tmpfs file
        let path = std::ffi::CString::new("/tmp/kfrag.map").unwrap();
        let fd = unsafe { open(path.as_ptr(), 0o102, 0o600) };
        if fd >= 0 {
            if unsafe { ftruncate(fd, 96 * MIB as i64) } == 0 {
                let m = unsafe { mmap(std::ptr::null_mut(), 96 * MIB, 3, 1, fd, 0) };
                if m as isize == -1 { let e = errno(); note("mmap tmpfs", okerr(e) || e == 22, format!("errno {e}")); }
                else { unsafe { munmap(m, 96 * MIB); } }
            }
            unsafe { close(fd); unlink(path.as_ptr()); }
        }
        // 7. a process with more than 4096 descriptors: close_range over them, /proc/self/fd, and exit with
        // the rest still open (the descriptor lists are walked in small steps)
        {
            let p = unsafe { fork() };
            if p == 0 {
                let mut n = 0;
                if let Some(&[r, _]) = pipes.first() {
                    while n < 4400 { if unsafe { fcntl(r, 0, 3) } < 0 { break; } n += 1; }
                }
                let listed = std::fs::read_dir("/proc/self/fd").map(|d| d.count()).unwrap_or(0);
                let r = unsafe { syscall(436, 4000i64, u32::MAX as i64, 0i64) }; // close_range
                unsafe { _exit(if n >= 4000 && listed > 0 && r == 0 { 0 } else if n < 4000 { 3 } else { 4 }); }
            }
            if p < 0 { let e = errno(); note("fork", okerr(e), format!("errno {e}")); }
            let st = if p > 0 { reap(p) } else { 0 };
            // a refusal because of memory shows up as the child's own check failing; only a crash is wrong
            note("many-fd process", st == 0 || st == 3 << 8 || st == 4 << 8, format!("status {st:#x}"));
        }
        // 8. /proc/<pid>/maps of a process with many mappings
        let mut maps = Vec::new();
        for i in 0..1500 {
            let m = unsafe { mmap(std::ptr::null_mut(), 4096, 3, 0x22, -1, 0) };
            if m as isize == -1 { break; }
            if i % 2 == 0 { unsafe { mprotect(m, 4096, 0); } }
            maps.push(m);
        }
        for _ in 0..10 {
            if let Err(e) = std::fs::read("/proc/self/maps") { let e = e.raw_os_error().unwrap_or(if e.kind() == std::io::ErrorKind::OutOfMemory { 12 } else { 0 }); note("read maps", okerr(e), format!("errno {e}")); }
        }
        for m in maps { unsafe { munmap(m, 4096); } }
        // 9. epoll over every pipe made above
        let ep = unsafe { epoll_create1(0) };
        if ep >= 0 {
            for p in &pipes {
                let mut ev = [0u8; 16];
                ev[0] = 1;
                let r = unsafe { epoll_ctl(ep, 1, p[0], ev.as_mut_ptr()) };
                if r != 0 { let e = errno(); note("epoll_ctl", okerr(e), format!("errno {e}")); break; }
            }
            let mut out = [0u8; 16 * 16];
            for _ in 0..5 {
                let r = unsafe { epoll_wait(ep, out.as_mut_ptr(), 16, 0) };
                if r < 0 { let e = errno(); note("epoll_wait", okerr(e) || e == 4, format!("errno {e}")); break; }
            }
            unsafe { close(ep); }
        }
        // 10. large loopback datagrams and stream writes (loopback frames are up to 64 KiB)
        {
            let us = unsafe { socket(2, 2, 0) };
            let da = SockAddrIn { fam: 2, port: 0x2707, addr: 0x0100007f, zero: [0; 8] };
            // The socket itself may be refused (a clean ENOMEM is a right answer); sendto on it would then say EBADF.
            if us < 0 { let e = errno(); note("udp socket", okerr(e), format!("errno {e}")); }
            let big = vec![0x5au8; 60000];
            for _ in 0..if us < 0 { 0 } else { 30 } {
                let r = unsafe { sendto(us, big.as_ptr(), big.len(), 0, &da as *const SockAddrIn as *const u8, 16) };
                if r < 0 { let e = errno(); note("udp sendto", okerr(e) || e == 111, format!("errno {e}")); break; }
            }
            if us >= 0 { unsafe { close(us); } }
            if let Some(&c) = socks.get(1) {
                for _ in 0..8 {
                    let r = unsafe { write(c, big.as_ptr(), big.len()) };
                    if r < 0 { let e = errno(); note("tcp write", okerr(e) || e == 32 || e == 107, format!("errno {e}")); break; }
                }
            }
        }
        // A mapping table above 512 KiB and forks of it, with only single pages free.
        let s0 = kmem().ctr.get("scattered_heap_blocks").copied().unwrap_or(0);
        let (p, e) = stripe(6000);
        note("6000 mappings", e == 0, format!("errno {e}"));
        for _ in 0..10 {
            let c = unsafe { fork() };
            if c == 0 { unsafe { _exit(0); } }
            if c < 0 { note("fork with 6000 mappings", false, format!("errno {}", errno())); break; }
            let st = reap(c);
            note("child of a process with 6000 mappings", st == 0, format!("status {st:#x}"));
        }
        if !p.is_null() { unsafe { munmap(p, 6000 * 4096); } }
        println!("kfrag: {} scattered heap blocks for that", kmem().ctr.get("scattered_heap_blocks").copied().unwrap_or(0) - s0);
        for s in socks { unsafe { close(s); } }
        for p in pipes { unsafe { close(p[0]); close(p[1]); } }
        (bad, 0)
    });
    let mut bad = Vec::new();
    if st != 0 { bad.push(format!("worker ended with status {st:#x}")); }
    if nbad != 0 { bad.push(format!("{nbad} wrong answers (see FAIL lines)")); }
    thread::sleep(Duration::from_secs(3));
    let k = kmem();
    if !k.ok { bad.push("/proc/kmemstat unreadable afterwards".to_string()); }
    if unsafe { kill(1, 0) } != 0 { bad.push("init gone".to_string()); }
    let slack = base.total / 50 + 4096;
    if k.ok && base.free - k.free > slack { bad.push(format!("leaked {} KiB (slack {} KiB)", (base.free - k.free) * 4, slack * 4)); }
    let m = format!("free_pages {} -> {} ({} freed heap pages not collected yet) {secs:.1}s {}", base.free, k.free,
        k.ctr.get("scattered_heap_pending_pages").copied().unwrap_or(-1), bad.join("; "));
    if bad.is_empty() { pass("kfrag", m) } else { fail("kfrag", m) }
}

/// this process) and checked against the counters in /proc/kmemstat. `(what, errno, kills, ms, counter deltas)`.
/// A child with 200 MiB and oom_score_adj 1000, the one process the OOM killer must choose; returns once its memory is in use.
fn spawn_hog() -> i32 {
    let mut hp = [0i32; 2];
    unsafe { pipe(hp.as_mut_ptr()); }
    let pid = unsafe { fork() };
    if pid == 0 {
        let _ = std::fs::write("/proc/self/oom_score_adj", "1000");
        const LEN: usize = 200 << 20;
        let p = unsafe { mmap(std::ptr::null_mut(), LEN, 3, 0x22, -1, 0) };
        if p as isize == -1 { unsafe { _exit(9); } }
        let mut o = 0;
        while o < LEN { unsafe { *p.add(o) = 1; } o += 4096; }
        unsafe { write(hp[1], b"h".as_ptr(), 1); }
        loop { thread::sleep(Duration::from_secs(1)); }
    }
    let mut b = 0u8;
    unsafe { close(hp[1]); read(hp[0], &mut b, 1); close(hp[0]); }
    pid
}

fn case_kslow() -> u32 {
    const KNOB: &str = "/proc/sys/vm/kfail";
    const CTR: [&str; 5] = ["oom_kslow_entered", "oom_kslow_retries", "oom_kslow_recovered", "oom_kslow_null", "oom_kslow_nowait"];
    if std::fs::metadata(KNOB).is_err() { return fail("kslow", format!("{KNOB} missing (boot with kmem.failinj=1)")); }
    // One write(2), no allocation around it in this process.
    let cmd = |c: &str| -> i32 {
        let path = std::ffi::CString::new(KNOB).unwrap();
        let fd = unsafe { open(path.as_ptr(), 1, 0) };
        if fd < 0 { return errno(); }
        let r = unsafe { write(fd, c.as_ptr(), c.len()) };
        let e = if r < 0 { errno() } else { 0 };
        unsafe { close(fd); }
        e
    };
    let get = |k: &Kmem, n: &str| k.ctr.get(n).copied().unwrap_or(-1);
    let mut bad = 0;
    // `hog`: a child with 200 MiB and oom_score_adj 1000, the one process the OOM killer must choose.
    let mut step = |name: &str, c: &str, hog: bool, want_e: i32, want_kill: bool, check: &dyn Fn(&[i64; 5], u128) -> bool| {
        let mut pid = 0;
        if hog {
            pid = spawn_hog();
        }
        // With page cache around, the background reclaimer may bring the memory back before anyone has to die.
        if want_kill && std::fs::write("/proc/sys/vm/drop_caches", "3\n").is_err() { println!("kslow {name}: drop_caches failed"); }
        let a = kmem();
        let t = Instant::now();
        let e = cmd(c);
        let ms = t.elapsed().as_millis();
        let b = kmem();
        let d: [i64; 5] = std::array::from_fn(|i| get(&b, CTR[i]) - get(&a, CTR[i]));
        let kills = get(&b, "oom_kills") - get(&a, "oom_kills");
        let mut died = false;
        if hog {
            let mut st = 0;
            for _ in 0..if want_kill { 200 } else { 1 } {
                if unsafe { waitpid(pid, &mut st, 1) } == pid { died = signaled(st) == Some(SIGKILL); pid = 0; break; }
                thread::sleep(Duration::from_millis(20));
            }
            if pid != 0 { unsafe { kill(pid, SIGKILL); } reap(pid); }
        }
        let ok = e == want_e && kills == want_kill as i64 && died == want_kill && get(&b, CTR[0]) >= 0 && check(&d, ms);
        println!("kslow {name}: {} errno={e} kills=+{kills} hog_killed={died} {ms} ms entered/retries/recovered/null/nowait=+{d:?}", if ok { "ok" } else { "BAD" });
        if !ok { bad += 1; }
    };
    // Memory is short: wait, kill the hog, succeed.
    step("starve order 1", "starve 8192 0", true, 0, true, &|d, _| d[0] == 1 && d[1] >= 1 && d[2] == 1 && d[3] == 0);
    step("starve order 3", "starve 32768 0", true, 0, true, &|d, _| d[0] == 1 && d[1] >= 1 && d[2] == 1 && d[3] == 0);
    // Too large to be worth a kill: one retry, null.
    step("starve order 4", "starve 65536 0", true, ENOMEM, false, &|d, ms| d[0] == 1 && d[3] == 1 && ms < 1000);
    // Contexts that must not wait.
    for (i, n) in ["spin mutex", "rwlock reader", "rwlock writer", "once initialiser"].iter().enumerate() {
        step(&format!("starve under a {n}"), &format!("starve 8192 {}", i + 1), true, ENOMEM, false, &|d, ms| d[0] == 0 && d[4] == 1 && ms < 1000);
    }
    // Memory is not short: a few retries, no kill.
    step("retry, 2 failures", "retry 8192 2", false, 0, false, &|d, _| d[0] == 1 && d[1] == 1 && d[2] == 1);
    step("retry, no end", "retry 8192 1000000", false, ENOMEM, false, &|d, ms| d[0] == 1 && d[1] == 4 && d[3] == 1 && ms < 1000);
    // Negative control: without the slow path the same two allocations fail at once and nobody is killed.
    let off = cmd("slow 0");
    step("slow path off: starve", "starve 8192 0", true, ENOMEM, false, &|d, ms| d[0] == 0 && ms < 1000);
    step("slow path off: retry", "retry 8192 2", false, ENOMEM, false, &|d, _| d[0] == 0);
    let on = cmd("slow 1");
    if off != 0 || on != 0 { bad += 1; }
    if bad == 0 { pass("kslow", "11 probes".to_string()) } else { fail("kslow", format!("{bad} of 11 probes")) }
}

const KFAIL_KNOB: &str = "/proc/sys/vm/kfail";

fn knob_cmd(c: &str) -> i32 {
    let path = std::ffi::CString::new(KFAIL_KNOB).unwrap();
    let fd = unsafe { open(path.as_ptr(), 1, 0) };
    if fd < 0 { return errno(); }
    let r = unsafe { write(fd, c.as_ptr(), c.len()) };
    let e = if r < 0 { errno() } else { 0 };
    unsafe { close(fd); }
    e
}

/// xfsnofail PATH: setattr and fsync of a file on a read-write XFS mount (lane xfsnofail), with the buddy refusing every block, single
/// pages included, to this task while one call runs (`pages`: memory is not short, the blocks are gone). Whatever the call needs from a new
/// page inside the transaction mutex comes from the mount's nofail pool; the call ends with 0 or ENOMEM (from outside the mutex),
/// never EIO (a shut down mount). The mount's holds are counted (`oom_nofail_entered`): at least one per call.
fn case_xfsnofail(path: &str) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    const KNOB: &str = KFAIL_KNOB;
    if std::fs::metadata(KNOB).is_err() { return fail("xfsnofail", format!("{KNOB} missing (boot with kmem.failinj=1)")); }
    let get = |k: &Kmem, n: &str| k.ctr.get(n).copied().unwrap_or(-1);
    let a = kmem();
    if get(&a, "oom_nofail_entered") < 0 { return fail("xfsnofail", "oom_nofail_entered missing".to_string()); }
    let f = match std::fs::File::open(path) /* read-only: the mount takes no data writes; fchmod and fsync work on it */ { Ok(f) => f, Err(e) => return fail("xfsnofail", format!("open {path}: {e}")) };
    let (mut ok, mut enomem, mut bad) = (0u32, 0u32, 0u32);
    // Open all the time: an open could fail while the pages are refused, and then nothing would end that.
    let kf = unsafe { open(c"/proc/sys/vm/kfail".as_ptr(), 2, 0) };
    let knob = |c: &str| unsafe { pwrite(kf, c.as_ptr(), c.len(), 0) == c.len() as isize };
    let give_back = || (0..1000).any(|_| knob("0"));
    let refused = || -> i64 { std::fs::read_to_string(KNOB).ok().and_then(|s| s.split_whitespace().nth(8)?.parse().ok()).unwrap_or(-1) };
    // The refusal is real: a new page of a memfd is one.
    {
        extern "C" { fn memfd_create(n: *const std::ffi::c_char, f: u32) -> i32; }
        let mfd = unsafe { memfd_create(c"xfsnofail".as_ptr(), 0) };
        let page = [1u8; 4096];
        let n0 = refused();
        let armed = knob("pages");
        let r = unsafe { write(mfd, page.as_ptr(), page.len()) };
        let e = errno();
        let off = give_back();
        let n = refused() - n0;
        let again = unsafe { write(mfd, page.as_ptr(), page.len()) };
        unsafe { close(mfd); }
        if kf < 0 || !armed || !off || r >= 0 || e != ENOMEM || n < 1 || n0 < 0 || again != 4096 {
            return fail("xfsnofail", format!("pages are not refused: armed={armed} off={off} write={r} errno={e} refused=+{n} write after={again}"));
        }
    }
    let round = |mode: u32| f.set_permissions(std::fs::Permissions::from_mode(mode)).and_then(|_| f.sync_all());
    let _ = round(0o640); // the pages of this program that a round touches are there from now on
    let (refused0, t0, mut armed) = (refused(), Instant::now(), 0u32);
    for i in 0..300u32 {
        let mode = if i % 2 == 0 { 0o600 } else { 0o640 };
        // The mount may wait 2 s for its pool in a call: after two minutes the rest of the rounds has its memory.
        let arm = t0.elapsed().as_secs() < 120;
        if arm { armed += 1; if !knob("pages") { return fail("xfsnofail", "the injection was refused".to_string()); } }
        let r = round(mode);
        if arm && !give_back() { return fail("xfsnofail", "the injection could not be ended".to_string()); }
        let _ = f.sync_all(); // without the injection: the pool is refilled for the next round
        match r {
            Ok(()) => ok += 1,
            Err(e) if e.raw_os_error() == Some(ENOMEM) => enomem += 1,
            Err(e) => { bad += 1; if bad < 4 { println!("xfsnofail: call {i}: {e}"); } }
        }
    }
    unsafe { close(kf); }
    println!("xfsnofail: {armed} rounds with every page refused, {} refusals, {} ms", refused() - refused0, t0.elapsed().as_millis());
    if armed < 20 { bad += 1; println!("xfsnofail.armed(rounds={armed}): FAIL"); }
    // The caches serve those calls' small requests without a page, so the pool was not asked. Now every 4th request made under the mount's
    // lock comes from the pool: the calls succeed and the pages were taken.
    let forced0 = get(&kmem(), "oom_nofail_taken");
    for i in 0..100u32 {
        if knob_cmd("nofail force 4") != 0 { return fail("xfsnofail", "nofail force was refused".to_string()); }
        let r = f.set_permissions(std::fs::Permissions::from_mode(if i % 2 == 0 { 0o600 } else { 0o640 })).and_then(|_| f.sync_all());
        knob_cmd("0");
        if let Err(e) = r { bad += 1; println!("xfsnofail.forced(i={i},errno={}): FAIL", e.raw_os_error().unwrap_or(0)); break; }
    }
    let forced = get(&kmem(), "oom_nofail_taken") - forced0;
    // fstat of an open file whose inode left every cache (the host script checks that the mount never logged a caller that may not sleep).
    // The call must miss: it enters the mount's scope to read the inode.
    let drop_ok = std::fs::write("/proc/sys/vm/drop_caches", "3\n");
    let in0 = get(&kmem(), "oom_nofail_entered");
    let mut stbuf = [0u64; 64];
    let fst = unsafe { fstat(std::os::fd::AsRawFd::as_raw_fd(&f), stbuf.as_mut_ptr() as *mut u8) };
    let fst_errno = if fst != 0 { errno() } else { 0 };
    let miss = get(&kmem(), "oom_nofail_entered") - in0;
    println!("xfsnofail fstat after drop_caches: errno={fst_errno} scope entries=+{miss} drop_caches={drop_ok:?}");
    if fst != 0 || miss < 1 || drop_ok.is_err() { bad += 1; println!("xfsnofail.fstat(errno={fst_errno},miss={miss},dropped={}): FAIL", drop_ok.is_ok()); }
    // Fragmented memory: the pool gets single pages only. For 400 ms: the calls wait and succeed. For longer than the mount waits
    // (2 s): ENOMEM, not at once, nothing damaged.
    let chmod = |m: u32| -> i32 { f.set_permissions(std::fs::Permissions::from_mode(m)).err().and_then(|e| e.raw_os_error()).unwrap_or(0) };
    for (name, ms, call) in [("chmod", 400, 0), ("stat", 400, 1), ("chmod_long", 20000, 0)] {
        if call == 1 { let _ = std::fs::write("/proc/sys/vm/drop_caches", "3\n"); }
        knob_cmd(&format!("nofail singles {ms}"));
        let t = Instant::now();
        let e = if call == 0 { chmod(0o600) } else { std::fs::metadata(path).err().and_then(|e| e.raw_os_error()).unwrap_or(0) };
        let took = t.elapsed().as_millis();
        knob_cmd("nofail singles 0");
        let good = if ms == 400 { e == 0 && took >= 300 } else { e == ENOMEM && (1500..15000).contains(&took) && chmod(0o640) == 0 };
        println!("xfsnofail fragmented {name}: {} errno={e} {took} ms", if good { "ok" } else { "BAD" });
        if !good { bad += 1; println!("xfsnofail.frag_{name}(errno={e},ms={took}): FAIL"); }
    }
    let b = kmem();
    let entered = get(&b, "oom_nofail_entered") - get(&a, "oom_nofail_entered");
    let taken = get(&b, "oom_nofail_taken") - get(&a, "oom_nofail_taken");
    // the mount still works and the last mode is the one asked for
    let still = f.set_permissions(std::fs::Permissions::from_mode(0o644)).and_then(|_| f.sync_all()).is_ok()
        && f.metadata().map(|m| m.permissions().mode() & 0o777 == 0o644).unwrap_or(false);
    println!("xfsnofail: forced=+{forced} ok={ok} enomem={enomem} bad={bad} entered=+{entered} taken=+{taken} scopes={} mount alive={still}", get(&b, "oom_nofail_scopes"));
    if bad == 0 && ok > 0 && forced >= 100 && still && entered >= 300 && get(&b, "oom_nofail_scopes") == 0 { pass("xfsnofail", format!("{ok} ok, {enomem} ENOMEM, {entered} holds, {taken} blocks from the pool")) }
    else { fail("xfsnofail", format!("ok={ok} taken=+{taken} forced=+{forced} bad={bad} alive={still} entered=+{entered}")) }
}

/// Name a failed probe and its numbers in one word: the runner's result line carries only the names of failed cases.
fn knofail_bad(probe: &str, vals: String) { println!("knofail.{}({}): FAIL", probe.replace([' ', ',', ':'], "_"), vals); }

/// Wait (up to 20 s, a slow machine needs seconds to start the child) until a scope is alive; the number of scopes.
fn scope_alive() -> i64 {
    let mut n = 0;
    for _ in 0..2000 {
        n = kmem().ctr.get("oom_nofail_scopes").copied().unwrap_or(-1);
        if n != 0 { break; }
        thread::sleep(Duration::from_millis(10));
    }
    n
}

fn case_knofail() -> u32 {
    const KNOB: &str = KFAIL_KNOB;
    if std::fs::metadata(KNOB).is_err() { return fail("knofail", format!("{KNOB} missing (boot with kmem.failinj=1)")); }
    let cmd = |c: &str| -> i32 { knob_cmd(c) };
    let get = |k: &Kmem, n: &str| k.ctr.get(n).copied().unwrap_or(-1);
    let mut bad = 0;
    let mut extra = 0;
    // (name, command, errno, taken delta wanted (None: >= 1), waits delta wanted (None: >= 1))
    let mut step = |name: &str, c: &str, want_e: i32, taken: Option<i64>, waits: Option<i64>, min_ms: u128| {
        let a = kmem();
        let t = Instant::now();
        let e = cmd(c);
        let ms = t.elapsed().as_millis();
        let b = kmem();
        let dt = get(&b, "oom_nofail_taken") - get(&a, "oom_nofail_taken");
        let dw = get(&b, "oom_nofail_waits") - get(&a, "oom_nofail_waits");
        let ok = e == want_e && taken.map_or(dt >= 1, |x| dt == x) && waits.map_or(dw >= 1, |x| dw == x) && ms >= min_ms
            && get(&b, "oom_nofail_taken") >= 0;
        println!("knofail {name}: {} errno={e} taken=+{dt} waits=+{dw} {ms} ms lowest={}", if ok { "ok" } else { "BAD" }, get(&b, "oom_nofail_lowest"));
        if !ok { bad += 1; knofail_bad(name, format!("errno={e},taken={dt},waits={dw},ms={ms}")); }
    };
    // Pool used: the buddy has no block, the pool serves (orders 3, 1 and a size class).
    step("used order 3", "nofail used 32768", 0, Some(1), Some(0), 0);
    step("used order 1", "nofail used 8192", 0, Some(1), Some(0), 0);
    step("used class 2048", "nofail used 2048", 0, None, Some(0), 0);
    // Pool empty: waits (the buddy fails 50 times, a pause each), then succeeds.
    step("empty", "nofail empty 8192 50", 0, Some(0), Some(1), 20);
    // Refill fails: an error, the level stays; refill without the failure restores it.
    step("refill", "nofail refill", 0, None, Some(0), 0);
    step("refill, fragmented", "nofail refillfrag", 0, None, Some(0), 0);
    // Context that may not sleep: pool only, no wait; with an empty pool null at once.
    step("atomic, pool", "nofail atomic 8192", 0, Some(1), Some(0), 0);
    step("atomic, no pool", "nofail atomic0 8192", ENOMEM, Some(0), Some(0), 0);
    // Pool empty, size class: the cache has to refill, the buddy fails 50 times, the request waits and then succeeds.
    // The wait counter is the proof. No minimum time: an object of the class freed by another task ends the wait before the 50th
    // failure (seen: 2 ms); the block sizes ("empty" above) have no such source and keep theirs.
    step("empty class 2048", "nofail empty 2048 50", 0, Some(0), Some(1), 0);
    step("empty class 4096", "nofail empty 4096 50", 0, Some(0), Some(1), 0);
    // scope() refuses a pool below the level asked for (the level stays), scope_hi() one with no chunk of order 1..=3.
    step("scope below the level", "nofail low", 0, Some(0), Some(0), 0);
    step("scope with single pages only", "nofail hilow", 0, Some(0), Some(0), 0);
    step("single pages swapped for blocks", "nofail hiswap", 0, Some(0), Some(0), 0);
    // A wait for a block of order 3 in fragmented memory is counted once in FRAG_WAITS.
    {
        let a = get(&kmem(), "oom_nofail_fragwaits");
        let e = cmd("nofail empty 32768 50");
        let d = get(&kmem(), "oom_nofail_fragwaits") - a;
        let ok = e == 0 && d == 1;
        println!("knofail frag wait: {} errno={e} fragwaits=+{d}", if ok { "ok" } else { "BAD" });
        if !ok { extra += 1; knofail_bad("frag wait", format!("errno={e},fragwaits={d}")); }
    }
    // The same wait past its limit (10 s, 300 ms here): memory is free, so only the limit can start a kill. The hog must die, once;
    // the buddy stops failing when it has (or after 5 s).
    {
        cmd("nofail fraglimit 300");
        let pid = spawn_hog();
        let a = get(&kmem(), "oom_kills");
        let stopper = thread::spawn(move || {
            let (mut st, mut died) = (0, false);
            for _ in 0..1000 {
                if unsafe { waitpid(pid, &mut st, 1) } == pid { died = signaled(st) == Some(SIGKILL); break; }
                thread::sleep(Duration::from_millis(5));
            }
            knob_cmd("nofail stop");
            if !died { unsafe { kill(pid, SIGKILL); } reap(pid); }
            died
        });
        let t = Instant::now();
        let e = cmd("nofail empty 32768 100000000");
        let ms = t.elapsed().as_millis();
        let died = stopper.join().unwrap_or(false);
        let kills = get(&kmem(), "oom_kills") - a;
        cmd("nofail fraglimit 0");
        let ok = e == 0 && died && kills == 1 && ms >= 290;
        println!("knofail frag limit: {} errno={e} kills=+{kills} hog_killed={died} {ms} ms", if ok { "ok" } else { "BAD" });
        if !ok { extra += 1; knofail_bad("frag limit", format!("errno={e},kills={kills},died={died},ms={ms}")); }
    }
    // No block comes after the first kill either: the next victim may die only after the whole limit again (2 s here), not as soon as
    // the first one's teardown is over (0.25 s).
    {
        cmd("nofail fraglimit 2000");
        let pids = [spawn_hog(), spawn_hog()];
        let a = get(&kmem(), "oom_kills");
        let watcher = thread::spawn(move || {
            let (t, mut first, mut gap) = (Instant::now(), None, 0);
            while t.elapsed().as_secs() < 15 {
                let k = kmem().ctr.get("oom_kills").copied().unwrap_or(-1) - a;
                if k >= 1 && first.is_none() { first = Some(Instant::now()); }
                if k >= 2 { gap = first.unwrap().elapsed().as_millis(); break; }
                thread::sleep(Duration::from_millis(5));
            }
            knob_cmd("nofail stop");
            gap
        });
        let e = cmd("nofail empty 32768 100000000");
        let gap = watcher.join().unwrap_or(0);
        let kills = get(&kmem(), "oom_kills") - a;
        cmd("nofail fraglimit 0");
        for pid in pids { unsafe { kill(pid, SIGKILL); } reap(pid); }
        // 1500: the watcher may see the first kill late
        let ok = e == 0 && kills == 2 && gap >= 1500;
        println!("knofail two victims: {} errno={e} kills=+{kills} {gap} ms apart", if ok { "ok" } else { "BAD" });
        if !ok { extra += 1; knofail_bad("two victims", format!("errno={e},kills={kills},gap={gap}")); }
    }
    // Other CPUs take objects of the class while the scope's refill hands it a pool page (4 KiB: one page = one object).
    for (name, c) in [("race class 4096", "nofail race 4096 4000"), ("race atomic 4096", "nofail raceat 4096 4000"), ("race class 2048", "nofail race 2048 1000")] {
        let size = c.split(' ').nth(2).unwrap();
        let hammers: Vec<_> = (0..3).map(|_| { let h = format!("nofail hammer {size} 4000000"); thread::spawn(move || knob_cmd(&h)) }).collect();
        thread::sleep(Duration::from_millis(100));
        step(name, c, 0, None, Some(0), 0);
        for h in hammers { let _ = h.join(); }
    }
    // Two owners at once: both scopes are alive together, each is served from its own pool.
    {
        let a = kmem();
        let hs: Vec<_> = (0..2).map(|_| thread::spawn(|| knob_cmd("nofail pair 8192"))).collect();
        let r: Vec<i32> = hs.into_iter().map(|h| h.join().unwrap_or(-1)).collect();
        let b = kmem();
        let dt = get(&b, "oom_nofail_taken") - get(&a, "oom_nofail_taken");
        let ok = r == [0, 0] && dt == 2 && get(&b, "oom_nofail_scopes") == 0;
        println!("knofail two owners: {} errno={r:?} taken=+{dt} scopes={}", if ok { "ok" } else { "BAD" }, get(&b, "oom_nofail_scopes"));
        if !ok { extra += 1; knofail_bad("two owners", format!("errno={}/{},taken={dt},scopes={}", r[0], r[1], get(&b, "oom_nofail_scopes"))); }
    }
    // A task killed inside a scope: the kill waits for the end of the scope, the slot is released.
    {
        let t = Instant::now();
        match std::process::Command::new("/bin/oomtest").arg("knofail-linger").spawn() {
            Ok(mut ch) => {
                let live = scope_alive();
                let _ = ch.kill();
                let st = ch.wait();
                let ms = t.elapsed().as_millis();
                let after = get(&kmem(), "oom_nofail_scopes");
                let ok = live == 1 && after == 0 && ms >= 3900 && st.is_ok();
                println!("knofail kill in scope: {} live={live} after={after} {ms} ms status={:?}", if ok { "ok" } else { "BAD" }, st.ok());
                if !ok { extra += 1; knofail_bad("kill in scope", format!("live={live},after={after},ms={ms}")); }
            }
            Err(e) => { println!("knofail kill in scope: BAD spawn {e}"); extra += 1; }
        }
    }
    // One thread of a child lingers in a scope, another calls exit_group: the exit waits for the scope to end.
    const KILLUNWIND: &str = "/proc/leandros_killunwind";
    let exit_probe = |name: &str, hold: bool, extra: &mut u32| {
        cmd(if hold { "nofail nohold 0" } else { "nofail nohold 1" });
        // With `sched.killunwind=1` (the default) the killed thread leaves its scope by itself, so nothing stays behind that
        // the hold could prevent: the control needs the older way, in which exit_group takes the thread off its stack.
        let unwind = !hold && std::fs::read_to_string(KILLUNWIND).is_ok_and(|s| s.lines().any(|l| l == "mode on"));
        if unwind && std::fs::write(KILLUNWIND, "off").is_err() { println!("knofail exit_group {name}: cannot turn killunwind off"); }
        let t = Instant::now();
        match std::process::Command::new("/bin/oomtest").arg("knofail-linger2").spawn() {
            Ok(mut ch) => {
                let live = scope_alive();
                let seen = Instant::now();
                let st = ch.wait();
                let ms = if hold { t.elapsed() } else { seen.elapsed() }.as_millis();
                let after = get(&kmem(), "oom_nofail_scopes");
                let ok = if hold { live == 1 && after == 0 && ms >= 3900 } else { live == 1 && after == 1 && ms < 3000 } && st.is_ok();
                println!("knofail exit_group {name}: {} live={live} after={after} {ms} ms", if ok { "ok" } else { "BAD" });
                if !ok { *extra += 1; knofail_bad(&format!("exit_group {name}"), format!("live={live},after={after},ms={ms}")); }
            }
            Err(e) => { println!("knofail exit_group {name}: BAD spawn {e}"); *extra += 1; }
        }
        cmd("nofail nohold 0");
        if unwind { let _ = std::fs::write(KILLUNWIND, "on"); }
    };
    exit_probe("with the hold", true, &mut extra);
    // Negative control: scopes ignored, the same probes fail like the allocator did before.
    let off = cmd("nofail 0");
    step("off: used order 3", "nofail used 32768", ENOMEM, Some(0), Some(0), 0);
    step("off: used class 2048", "nofail used 2048", ENOMEM, Some(0), Some(0), 0);
    step("off: empty", "nofail empty 8192 50", ENOMEM, Some(0), Some(0), 0);
    step("off: refill", "nofail refill", ENOMEM, Some(0), Some(0), 0);
    step("off: atomic, pool", "nofail atomic 8192", ENOMEM, Some(0), Some(0), 0);
    let on = cmd("nofail 1");
    if off != 0 || on != 0 { bad += 1; }
    // Negative control of the exit_group probe, last: the scope it leaves behind stays until the next boot.
    exit_probe("without the hold (control)", false, &mut extra);
    let bad = bad + extra;
    if bad == 0 { pass("knofail", "27 probes".to_string()) } else { fail("knofail", format!("{bad} of 27 probes")) }
}

fn case_after(base_free: i64) -> u32 {
    std::thread::sleep(Duration::from_secs(3));
    let mut bad = Vec::new();
    if unsafe { kill(1, 0) } != 0 { bad.push("init gone".to_string()); }
    match std::process::Command::new("/bin/echo").arg("alive").output() {
        Ok(o) if o.status.success() && o.stdout.starts_with(b"alive") => {}
        r => bad.push(format!("echo: {:?}", r.map(|o| o.status))),
    }
    drop_clean_cache(); // clean file pages are not a leak
    let k = kmem();
    // Within 2 % of RAM (+32 MiB) of where we started: nothing leaked. The first sweep of a boot keeps ~33 MiB for good
    // (kernel tables and caches grown by ~4000 processes; a second sweep keeps < 1 MiB), which sat right at +16 MiB and
    // failed at random. A leak of 4 pages per forked process is still caught.
    let slack = k.total / 50 + 8192;
    let lost = base_free - k.free;
    if lost > slack { bad.push(format!("leaked {} KiB (slack {} KiB)", lost * 4, slack * 4)); }
    let m = format!("free_pages {} -> {} Cached={}kB oom_kills={:?} {}", base_free, k.free, meminfo("Cached:"), k.ctr.get("oom_kills"), bad.join("; "));
    if bad.is_empty() { pass("after", m) } else { fail("after", m) }
}

/// Fault injection (boot knob mm.failinj=1, /proc/sys/vm/failnth): fail the N-th mm allocation of this
/// address space during a fault, a split (mprotect/munmap), a fork and an mremap, N = 1.. until the
/// operation no longer reaches the N-th allocation. Each must either succeed or fail cleanly (ENOMEM;
/// a fault retries) with the memory content intact, and every scenario must fire at least once.
fn case_failinj() -> u32 {
    const P: &str = "/proc/sys/vm/failnth";
    fn st() -> Vec<usize> {
        std::fs::read_to_string(P).unwrap_or_default().split_whitespace().filter_map(|v| v.parse().ok()).collect()
    }
    fn fired() -> usize { st().iter().skip(1).sum() }
    fn arm(n: usize) -> bool { std::fs::write(P, format!("{n}\n")).is_ok() }
    if st().len() < 7 { return fail("failinj", format!("{P} missing or malformed (boot with mm.failinj=1): {:?}", st())); }
    const PG: usize = 4096;
    let (status, cnt, er, secs) = supervised(|| {
        let mut total = 0usize;
        let fill = |p: *mut u8, pages: usize, tag: u8| unsafe { for i in 0..pages { *p.add(i * PG) = tag ^ (i as u8); } };
        let check = |p: *const u8, pages: usize, tag: u8| unsafe { (0..pages).all(|i| *p.add(i * PG) == tag ^ (i as u8)) };
        // Fault: a sparse touch, one page per 2 MiB chunk of a 256 MiB reservation (chunk tables), then a
        // private file mapping's CoW writes (written bitmap). A failed fault retries; the data must land.
        let mut f_fired = 0;
        for n in 1..=24usize {
            let x = unsafe { mmap(std::ptr::null_mut(), 256 << 20, 3, 0x4022, -1, 0) };
            if x as isize == -1 { return (total, 9300); }
            let f0 = fired();
            if !arm(n) { return (total, 9301); }
            for c in 0..128usize { unsafe { *x.add(c * (2 << 20) + 8 * PG) = c as u8 ^ 0x5a; } }
            let fd = unsafe { open(c"/tmp/oomtest-failinj".as_ptr(), 0o102 | 0o1000, 0o600) };
            if fd < 0 || unsafe { ftruncate(fd, 4 << 20) } != 0 { return (total, 9302); }
            let y = unsafe { mmap(std::ptr::null_mut(), 4 << 20, 3, 0x02, fd, 0) };
            unsafe { close(fd); }
            if y as isize == -1 { if errno() != ENOMEM { return (total, 9303); } }
            else { fill(y, 1024, 0x33); if !check(y, 1024, 0x33) { return (total, 9304); } unsafe { munmap(y, 4 << 20); } }
            arm(0);
            for c in 0..128usize { if unsafe { *x.add(c * (2 << 20) + 8 * PG) } != c as u8 ^ 0x5a { return (total, 9305); } }
            unsafe { munmap(x, 256 << 20); }
            let d = fired() - f0; f_fired += d;
            if d == 0 { break; }
        }
        unsafe { unlink(c"/tmp/oomtest-failinj".as_ptr()); }
        println!("failinj: fault fired={f_fired}");
        if f_fired == 0 { return (total, 9306); }
        total += f_fired;
        // Split: mprotect and munmap of a middle range (two splits of one VMA, one of a range spanning two).
        let mut s_fired = 0;
        for n in 1..=24usize {
            let x = unsafe { mmap(std::ptr::null_mut(), 1024 * PG, 3, 0x22, -1, 0) };
            if x as isize == -1 { return (total, 9310); }
            fill(x, 1024, 0x11);
            let f0 = fired();
            arm(n);
            let r1 = unsafe { mprotect(x.add(100 * PG), 200 * PG, 1) };
            let e1 = errno();
            arm(n);
            let r2 = unsafe { munmap(x.add(250 * PG), 500 * PG) };
            let e2 = errno();
            arm(0);
            if (r1 != 0 && e1 != ENOMEM) || (r2 != 0 && e2 != ENOMEM) { println!("failinj: split n={n} mprotect {r1}/{e1} munmap {r2}/{e2}"); return (total, 9311); }
            // Everything still mapped reads its pattern and the pages outside the protected range stay writable.
            let ok = unsafe { (0..1024usize).filter(|&i| r2 != 0 || i < 250 || i >= 750).all(|i| *x.add(i * PG) == 0x11 ^ (i as u8)) };
            if !ok { return (total, 9312); }
            fill(x, 100, 0x22);
            unsafe { for i in 750..1024usize { *x.add(i * PG) = 0x44; } }
            unsafe { munmap(x, 1024 * PG); }
            let d = fired() - f0; s_fired += d;
            if d == 0 { break; }
        }
        println!("failinj: split fired={s_fired}");
        if s_fired == 0 { return (total, 9313); }
        total += s_fired;
        // Fork: the parent's memory (touched, some of it split off) survives a failed clone.
        let mut k_fired = 0;
        let x = unsafe { mmap(std::ptr::null_mut(), 2048 * PG, 3, 0x22, -1, 0) };
        if x as isize == -1 { return (total, 9320); }
        fill(x, 2048, 0x66);
        unsafe { mprotect(x.add(10 * PG), PG, 1); }
        for n in 1..=48usize {
            let f0 = fired();
            arm(n);
            let p = unsafe { fork() };
            if p == 0 { unsafe { _exit(if check(x, 2048, 0x66) { 0 } else { 3 }); } }
            let e = errno();
            arm(0);
            if p < 0 { if e != ENOMEM && e != EAGAIN { return (total, 9321); } }
            else if reap(p) != 0 { return (total, 9322); }
            if !check(x, 2048, 0x66) { return (total, 9323); }
            unsafe { *x = 0x66; *x.add(2047 * PG) = 0x66 ^ (2047usize as u8); }
            let d = fired() - f0; k_fired += d;
            if d == 0 { break; }
        }
        unsafe { munmap(x, 2048 * PG); }
        println!("failinj: fork fired={k_fired}");
        if k_fired == 0 { return (total, 9324); }
        total += k_fired;
        // mremap: move+grow a middle part of a VMA (splits, then the move) and grow the moved one in place.
        let mut m_fired = 0;
        for n in 1..=24usize {
            let x = unsafe { mmap(std::ptr::null_mut(), 512 * PG, 3, 0x22, -1, 0) };
            if x as isize == -1 { return (total, 9330); }
            fill(x, 512, 0x77);
            let f0 = fired();
            arm(n);
            let y = unsafe { mremap(x.add(128 * PG), 128 * PG, 1024 * PG, 1) };
            let e = errno();
            arm(0);
            if y as isize == -1 {
                if e != ENOMEM { return (total, 9331); }
                if !check(x, 512, 0x77) { return (total, 9332); }
                unsafe { munmap(x, 512 * PG); }
            } else {
                let ok = unsafe { (0..128usize).all(|i| *y.add(i * PG) == 0x77 ^ ((i + 128) as u8)) };
                if !ok || !check(x, 128, 0x77) { return (total, 9333); }
                unsafe { *y.add(1000 * PG) = 1; munmap(y, 1024 * PG); munmap(x, 128 * PG); munmap(x.add(256 * PG), 256 * PG); }
            }
            let d = fired() - f0; m_fired += d;
            if d == 0 { break; }
        }
        println!("failinj: mremap fired={m_fired}");
        if m_fired == 0 { return (total, 9334); }
        total += m_fired;
        // The tid words of a clone. A store that fails once for want of memory is done again; one that never works fails the clone.
        #[cfg(target_arch = "x86_64")]
        const CLONE: i64 = 56;
        #[cfg(target_arch = "aarch64")]
        const CLONE: i64 = 220;
        const CHILD_SETTID: i64 = 0x0100_0000;
        const PARENT_SETTID: i64 = 0x0010_0000;
        let site = |s: &str| std::fs::write(P, s).is_ok();
        let words = unsafe { mmap(std::ptr::null_mut(), PG, 3, 0x22, -1, 0) } as *mut u32;
        if words as isize == -1 { return (total, 9340); }
        // (site, flag, does the clone work)
        for (s, flag, works) in [("1 childtid\n", CHILD_SETTID, true), ("1+ childtid\n", CHILD_SETTID, false),
                                 ("1 uaccess\n", PARENT_SETTID, true), ("1+ uaccess\n", PARENT_SETTID, false)] {
            unsafe { words.write_volatile(0x5a5a); }
            let f0 = fired();
            if !site(s) { return (total, 9341); }
            // Argument order: x86_64 has the child's word fourth, aarch64 fifth.
            let p = unsafe { syscall(CLONE, flag | 17, 0usize, words, words, words) } as i32;
            if p == 0 { unsafe {
                let me = syscall(if cfg!(target_arch = "x86_64") { 39 } else { 172 }) as u32;
                _exit(if flag != CHILD_SETTID || words.read_volatile() == me { 0 } else { 3 });
            } }
            let e = errno();
            site("0\n");
            let d = fired() - f0;
            total += d;
            let code = if p > 0 { reap(p) } else { -1 };
            let stored = p > 0 && unsafe { words.read_volatile() } == p as u32;
            let good = d > 0 && if works { p > 0 && code == 0 && (flag != PARENT_SETTID || stored) } else { p < 0 && e == ENOMEM };
            if !good {
                println!("failinj: tid word, {}: clone {p} errno {e} child {code:#x} stored {stored} fired {d}", s.trim());
                return (total, 9342);
            }
        }
        (total, 0)
    });
    let _ = std::fs::write(P, "0\n");
    let m = format!("fired={cnt} errno={er} status={status:#x} {secs:.1}s sites={:?}", st());
    if status == 0 && er == 0 { pass("failinj", m) } else { fail("failinj", m) }
}

/// oomtest openbench: ns per call of open+close, fstat and stat of a cached file on the root mount, from 1 process and from one
/// process per CPU (each with a file of its own; the mount's shared state is what they share). Median of 9 rounds of 200 ms.
/// Timing only (fleet perf), no verdict.
fn case_openbench() {
    use std::os::unix::fs::MetadataExt;
    let cpus = thread::available_parallelism().map_or(1, |n| n.get());
    let path = |i: usize| format!("/home/.openbench{i}");
    for i in 0..cpus { let _ = std::fs::write(path(i), b"x"); }
    let round = |n: usize, op: usize| -> f64 {
        let mut p = [0i32; 2];
        unsafe { pipe(p.as_mut_ptr()); }
        let mut pids = Vec::new();
        for i in 0..n {
            let pid = unsafe { fork() };
            if pid == 0 {
                let name = std::ffi::CString::new(path(i)).unwrap();
                let f = std::fs::File::open(path(i)).unwrap();
                let fd = std::os::fd::AsRawFd::as_raw_fd(&f);
                let mut st = [0u64; 64];
                let (t, mut k) = (Instant::now(), 0u64);
                let ns = loop {
                    for _ in 0..64 {
                        match op {
                            0 => unsafe { close(open(name.as_ptr(), 0, 0)); },
                            1 => unsafe { fstat(fd, st.as_mut_ptr() as *mut u8); },
                            _ => { let _ = std::hint::black_box(std::fs::metadata(path(i)).map(|m| m.ino())); }
                        }
                    }
                    k += 64;
                    let e = t.elapsed().as_nanos() as u64;
                    if e >= 200_000_000 { break e * 1000 / k; }
                };
                unsafe { write(p[1], &ns as *const u64 as *const u8, 8); _exit(0); }
            }
            pids.push(pid);
        }
        let mut sum = 0u64;
        for _ in 0..n { let mut v = 0u64; unsafe { read(p[0], &mut v as *mut u64 as *mut u8, 8); } sum += v; }
        for pid in pids { reap(pid); }
        unsafe { close(p[0]); close(p[1]); }
        sum as f64 / n as f64 / 1000.0
    };
    let mut line = "BENCH".to_string();
    for (op, name) in ["openclose", "fstat", "stat"].iter().enumerate() {
        for (n, tag) in [(1, "one"), (cpus, "all")] {
            let mut v: Vec<f64> = (0..9).map(|_| round(n, op)).collect();
            v.sort_by(|a, b| a.total_cmp(b));
            line += &format!(" {name}_{tag}={:.1}", v[4]);
        }
    }
    println!("{line}");
    for i in 0..cpus { let _ = std::fs::remove_file(path(i)); }
}

/// sigorder (boot knob kmem.failinj=1): signals are delivered while every kernel allocation of two pages or more fails
/// for this process, as on fragmented memory. The arm64 signal frame is 4688 bytes: built on the kernel heap it needed
/// two free pages next to each other, and any signal stopped the kernel without them.
fn case_sigorder() -> u32 {
    extern "C" {
        fn sigaction(s: i32, new: *const [u64; 19], old: *mut [u64; 19]) -> i32;
        fn raise(s: i32) -> i32;
    }
    static HITS: AtomicUsize = AtomicUsize::new(0);
    extern "C" fn on_sig(_s: i32, _i: *mut u8, _c: *mut u8) { HITS.fetch_add(1, Ordering::Relaxed); }
    const N: usize = 2000;
    let mut sa = [0u64; 19];
    sa[0] = on_sig as *const () as u64;
    sa[17] = 4; // SA_SIGINFO (handler, 128 bytes of mask, flags)
    if unsafe { sigaction(10, &sa, std::ptr::null_mut()) } != 0 { return fail("sigorder", format!("sigaction errno {}", errno())); }
    let fd = unsafe { open(c"/proc/sys/vm/kfail".as_ptr(), 2, 0) };
    if fd < 0 { return fail("sigorder", "no /proc/sys/vm/kfail (boot with kmem.failinj=1)".into()); }
    // The failures are armed for a process number. In a child: whatever becomes of it, they are disarmed here, before
    // another process can get its number.
    let (st, got, bad, _) = supervised(|| {
        if unsafe { write(fd, b"order 1".as_ptr(), 7) } != 7 { return (0, -errno()); }
        let mut bad = 0;
        for _ in 0..N { if unsafe { raise(10) } != 0 { bad += 1; } }
        unsafe { write(fd, b"0".as_ptr(), 1); }
        (HITS.load(Ordering::Relaxed), bad)
    });
    unsafe { write(fd, b"0".as_ptr(), 1); close(fd); }
    if bad < 0 { return fail("sigorder", format!("cannot arm, errno {}", -bad)); }
    let m = format!("{got} of {N} signals delivered, {bad} not sent, status {st:#x}");
    if st == 0 && got == N && bad == 0 { pass("sigorder", m) } else { fail("sigorder", m) }
}

/// The first touch of a page of a grown memfd mapping finds no memory a few times (`pages N`): the access waits for it like any
/// other. It was SIGBUS. And a page that has data needs none, whatever is missing before it in the fault-around window.
fn case_tmpfault() -> u32 {
    extern "C" { fn memfd_create(n: *const std::ffi::c_char, f: u32) -> i32; fn mremap(a: *mut u8, o: usize, n: usize, f: i32, ...) -> *mut u8;
        fn pread(fd: i32, buf: *mut u8, n: usize, off: i64) -> isize;
        fn pwrite(fd: i32, buf: *const u8, n: usize, off: i64) -> isize; }
    const PG: usize = 4096;
    let knob = unsafe { open(c"/proc/sys/vm/kfail".as_ptr(), 2, 0) };
    if knob < 0 { return fail("tmpfault", "no /proc/sys/vm/kfail (boot with kmem.failinj=1)".into()); }
    let pid = unsafe { fork() };
    if pid == 0 {
        let code = unsafe {
            let fd = memfd_create(c"tmpfault".as_ptr(), 0);
            let mut p = std::ptr::null_mut();
            if fd >= 0 && ftruncate(fd, 64 * PG as i64) == 0 { p = mmap(std::ptr::null_mut(), PG, 3, 1, fd, 0); }
            // To a 2 MiB boundary: page 0 brings the page table of all 64.
            let room = mmap(std::ptr::null_mut(), 4 << 20, 0, 0x22, -1, 0);
            if !p.is_null() && p as isize != -1 && room as isize != -1 {
                p = mremap(p, PG, 64 * PG, 3, ((room as usize + (2 << 20) - 1) & !((2 << 20) - 1)) as *mut u8);
            }
            // Pages 39 and 41 exist too: page 40 is then taken alone. A run of several pages is not refused (x86_64 takes one for a
            // file that lives in memory), only the single page it comes down to when memory is short.
            let there = pwrite(fd, b"D".as_ptr(), 1, 20 * PG as i64) == 1
                && [39, 41].iter().all(|&i| pwrite(fd, b"\0".as_ptr(), 1, i * PG as i64) == 1);
            if p.is_null() || p as isize == -1 || !there || p.read_volatile() != 0 { 2 } else {
                write(knob, b"pages 1000".as_ptr(), 10);
                let d = p.add(20 * PG).read_volatile();
                write(knob, b"0".as_ptr(), 1);
                if d != b'D' { std::process::exit(5); }
                write(knob, b"pages 3".as_ptr(), 7);
                p.add(40 * PG).write_volatile(0x5A);
                let left = std::fs::read_to_string("/proc/sys/vm/kfail").unwrap_or_default();
                write(knob, b"0".as_ptr(), 1);
                let mut b = [0u8; 1];
                if left.split_whitespace().next() != Some("0") { 3 }
                else if pread(fd, b.as_mut_ptr(), 1, 40 * PG as i64) != 1 || b[0] != 0x5A || p.add(41 * PG).read_volatile() != 0 { 4 }
                else { 0 }
            }
        };
        std::process::exit(code);
    }
    let st = reap(pid);
    unsafe { close(knob); }
    if st == 0 { pass("tmpfault", "the store waited for memory".into()) } else { fail("tmpfault", format!("child status {st:#x} (7: SIGBUS, 0x300: no failure fired)")) }
}

/// Named injection sites of /proc/sys/vm/failnth (boot knob mm.failinj=1; suite "oomfail"): each fallback of a failed
/// kernel allocation is taken on purpose and what follows must be right. Every case must fire.
fn case_failsites() -> u32 {
    #[repr(C)] struct Sin { fam: u16, port: u16, addr: u32, zero: [u8; 8] }
    extern "C" {
        fn bind(fd: i32, a: *const u8, l: u32) -> i32; fn listen(fd: i32, n: i32) -> i32;
        fn connect(fd: i32, a: *const Sin, l: u32) -> i32; fn accept(fd: i32, a: *mut u8, l: *mut u32) -> i32;
        fn fsync(fd: i32) -> i32;
    }
    const P: &str = "/proc/sys/vm/failnth";
    fn st() -> Vec<usize> { std::fs::read_to_string(P).unwrap_or_default().split_whitespace().filter_map(|v| v.parse().ok()).collect() }
    fn fired() -> usize { st().iter().skip(1).sum() }
    fn arm(n: usize, site: &str) -> bool { std::fs::write(P, format!("{n} {site}")).is_ok() }
    fn off() { let _ = std::fs::write(P, "0\n"); }
    fn wait_in(fd: i32, ms: i32) -> bool { let mut p = [0u8; 8]; p[..4].copy_from_slice(&fd.to_le_bytes()); p[4] = 1; unsafe { poll(p.as_mut_ptr(), 1, ms) > 0 } }
    let add = |ep: i32, fd: i32| -> bool { let mut ev = [0u8; 16]; ev[0] = 1; unsafe { epoll_ctl(ep, 1, fd, ev.as_mut_ptr()) == 0 } };
    let ewait = |ep: i32, ms: i32| -> (i32, i32) { let mut o = [0u8; 16 * 8]; let r = unsafe { epoll_wait(ep, o.as_mut_ptr(), 8, ms) }; (r, if r < 0 { errno() } else { 0 }) };
    let mkpipe = || { let mut p = [0i32; 2]; assert!(unsafe { pipe(p.as_mut_ptr()) } == 0); p };
    if st().len() < 14 { return fail("failsites", format!("{P} lacks the named sites (boot with mm.failinj=1): {:?}", st())); }
    unsafe { setrlimit(7, &[4096, 4096]); }
    let mut bad: Vec<String> = Vec::new();
    let mut verdict = |name: &str, f0: usize, r: Result<String, String>| {
        off();
        let r = if fired() == f0 { Err(format!("the failure never fired ({r:?})")) } else { r };
        match r { Ok(m) => println!("failsites: {name} ok {m}"), Err(m) => { println!("failsites: FAIL {name}: {m}"); bad.push(name.to_string()); } }
    };
    // faultwin: the read window of a file fault does not fit, one page is read instead; the data must be the file's.
    {
        let f0 = fired();
        let path = c"/home/.oomtest-faultwin";
        let run = || -> Result<String, String> {
            let data: Vec<u8> = (0..64 * 4096usize).map(|i| (i / 4096 * 3 + i % 251) as u8).collect();
            std::fs::write("/home/.oomtest-faultwin", &data).map_err(|e| e.to_string())?;
            let fd = unsafe { open(path.as_ptr(), 0, 0) };
            unsafe { fsync(fd); }
            for n in 1..=4 {
                std::fs::write("/proc/sys/vm/drop_caches", "1").map_err(|e| e.to_string())?;
                let m = unsafe { mmap(std::ptr::null_mut(), data.len(), 1, 2, fd, 0) };
                if m as isize == -1 { return Err(format!("mmap errno {}", errno())); }
                if !arm(n, "faultwin") { return Err("cannot arm".into()); }
                let same = unsafe { std::slice::from_raw_parts(m, data.len()) } == &data[..];
                off();
                unsafe { munmap(m, data.len()); }
                if !same { return Err(format!("wrong data, n={n}")); }
            }
            unsafe { close(fd); }
            Ok(String::new())
        };
        let r = run();
        unsafe { unlink(path.as_ptr()); }
        verdict("faultwin", f0, r);
    }
    // epoll: a descriptor turns ready, then the wait fails to grow its snapshot. The next wait must report it.
    {
        let f0 = fired();
        let ep = unsafe { epoll_create1(0) };
        let a = mkpipe();
        let mut all = vec![a];
        add(ep, a[0]);
        let first = ewait(ep, 30);
        for _ in 0..200 { let p = mkpipe(); add(ep, p[0]); all.push(p); }
        unsafe { write(a[1], b"x".as_ptr(), 1); }
        arm(1, "epoll");
        let r1 = ewait(ep, 0);
        off();
        let r2 = ewait(ep, 3000);
        verdict("epoll", f0, if first.0 == 0 && r1 == (-1, ENOMEM) && r2.0 >= 1 { Ok(String::new()) }
                else { Err(format!("first {first:?}, with the failure {r1:?} (want ENOMEM), after it {r2:?} (want the ready pipe)")) });
        unsafe { for p in all { close(p[0]); close(p[1]); } close(ep); }
    }
    // epollkids: an epoll fd inside another; a ready descriptor joins the inner one while its list cannot grow.
    {
        let f0 = fired();
        let (o, i) = unsafe { (epoll_create1(0), epoll_create1(0)) };
        let a = mkpipe();
        add(i, a[0]); add(o, i);
        let first = (ewait(o, 30), ewait(o, 30));
        let b = mkpipe();
        let mut all = vec![a, b];
        for _ in 0..100 { let p = mkpipe(); add(i, p[0]); all.push(p); }
        unsafe { write(b[1], b"x".as_ptr(), 1); }
        add(i, b[0]);
        arm(1, "epollkids");
        let r1 = ewait(o, 3000);
        off();
        let r2 = ewait(o, 3000);
        verdict("epollkids", f0, if first == ((0, 0), (0, 0)) && r1 == (-1, ENOMEM) && r2.0 >= 1 { Ok(String::new()) }
                else { Err(format!("first {first:?}, with the failure {r1:?} (want ENOMEM), after it {r2:?} (want the inner epoll)")) });
        unsafe { for p in all { close(p[0]); close(p[1]); } close(i); close(o); }
    }
    // netlisten: listen() without room for its entry. Refused: nobody may answer on the port. Accepted: connections reach accept().
    {
        let f0 = fired();
        let run = || -> Result<String, String> {
            let mut refused = 0;
            for n in 1..=12usize {
                let sa = Sin { fam: 2, port: (21000 + n as u16).to_be(), addr: 0x0100007f, zero: [0; 8] };
                // 0.0.0.0: an entry on every interface; whichever cannot be made, listen() must not claim success.
                let any = Sin { fam: 2, port: sa.port, addr: 0, zero: [0; 8] };
                let l = unsafe { socket(2, 1, 0) };
                if unsafe { bind(l, (&raw const any).cast(), 16) } != 0 { return Err(format!("bind errno {}", errno())); }
                let f1 = fired();
                arm(n, "netlisten");
                let r = unsafe { listen(l, 16) };
                let e = errno();
                off();
                if r != 0 && e != ENOMEM { return Err(format!("n={n}: listen errno {e}")); }
                if r == 0 && fired() != f1 { return Err(format!("n={n}: listen() succeeded without its entry on one interface")); }
                for _ in 0..8 {
                    let c = unsafe { socket(2, 1, 0) };
                    let cr = unsafe { connect(c, &sa, 16) };
                    if r != 0 && cr == 0 { return Err(format!("n={n}: listen() failed but a connection was taken")); }
                    if r == 0 {
                        if cr != 0 { return Err(format!("n={n}: connect errno {}", errno())); }
                        if !wait_in(l, 3000) { return Err(format!("n={n}: a connection never reached accept()")); }
                        let a = unsafe { accept(l, std::ptr::null_mut(), std::ptr::null_mut()) };
                        unsafe { close(a); }
                    }
                    unsafe { close(c); }
                }
                unsafe { close(l); }
                if r != 0 { refused += 1; }
                if fired() == f1 { return Ok(format!("(stopped at n={n}, {refused} refused)")); }
            }
            Ok(format!("({refused} refused)"))
        };
        let r = run();
        verdict("netlisten", f0, r);
    }
    // netudp: a connected UDP socket moves to another interface and the new one cannot be made; a process sharing the
    // descriptor must not be left with the removed socket.
    {
        let f0 = fired();
        let run = || -> Result<String, String> {
            let lo = Sin { fam: 2, port: 9999u16.to_be(), addr: 0x0100007f, zero: [0; 8] };
            let out = Sin { fam: 2, port: 9999u16.to_be(), addr: u32::from_le_bytes([10, 0, 2, 2]), zero: [0; 8] };
            let s = unsafe { socket(2, 2, 0) };
            if unsafe { connect(s, &lo, 16) } != 0 { return Err(format!("connect errno {}", errno())); }
            let (go, done) = (mkpipe(), mkpipe());
            let p = unsafe { fork() };
            if p == 0 {
                let mut b = [0u8; 1];
                for _ in 0..2 {
                    unsafe { read(go[0], b.as_mut_ptr(), 1); }
                    let r = unsafe { write(s, b"hello".as_ptr(), 5) };
                    b[0] = if r == 5 { 0 } else { errno() as u8 };
                    unsafe { write(done[1], b.as_ptr(), 1); }
                }
                unsafe { _exit(0); }
            }
            let child = || -> u8 { let mut b = [0u8; 1]; unsafe { write(go[1], b"g".as_ptr(), 1); read(done[0], b.as_mut_ptr(), 1); } b[0] };
            arm(1, "netudp");
            let r = unsafe { connect(s, &out, 16) };
            let e = errno();
            off();
            let c1 = child(); // any answer will do, the kernel must survive it
            let r2 = unsafe { connect(s, &out, 16) };
            let e2 = errno();
            let c2 = child();
            let cst = reap(p);
            unsafe { close(s); for q in [go, done] { close(q[0]); close(q[1]); } }
            if r != -1 || e != ENOMEM { return Err(format!("connect with the failure: {r} errno {e}, want ENOMEM")); }
            if r2 != 0 { return Err(format!("the next connect: errno {e2}")); }
            if c2 != 0 || cst != 0 { return Err(format!("the other holder: send errno {c2}, exit {cst:#x}")); }
            Ok(format!("(send while unconnected: errno {c1})"))
        };
        let r = run();
        verdict("netudp", f0, r);
    }
    // maps: /proc/self/maps of 6000 mappings is made in pieces of a page. (1) No heap request of 64 KiB or more is left on the way
    // (the `heap` site refuses exactly those): with all of them refused the text is whole. (2) The requests the path does make, of
    // half a page and up, refused from the K-th on (`size 2048 K` of the second knob, kmem.failinj=1): the reader gets ENOMEM, and
    // with memory again the same descriptor gives the rest. A swallowed error is an early end: lines are missing.
    {
        const K: &str = "/proc/sys/vm/kfail";
        let kfired = || -> Option<usize> { std::fs::read_to_string(K).ok()?.split_whitespace().skip(4).map(|v| v.parse::<usize>().ok()).sum() };
        let kf = unsafe { open(c"/proc/sys/vm/kfail".as_ptr(), 2, 0) };
        let knob = |c: &str| unsafe { pwrite(kf, c.as_ptr(), c.len(), 0) == c.len() as isize };
        let len = 6000 * 4096;
        let m = unsafe { mmap(std::ptr::null_mut(), len, 3, 0x22, -1, 0) };
        for i in (0..6000).step_by(2) { unsafe { mprotect(m.add(i * 4096), 4096, 1); } }
        let mut buf = vec![1u8; 1 << 20];
        // How many reads and opens answered ENOMEM (`off` gives the memory back); then the text must be there to the end.
        let mut read_maps = |off: &dyn Fn()| -> Result<(usize, usize, usize), String> {
            let (mut opens, mut reads, mut n) = (0, 0, 0);
            let mut fd = unsafe { open(c"/proc/self/maps".as_ptr(), 0, 0) };
            if fd < 0 {
                let e = errno();
                off();
                if e != ENOMEM { return Err(format!("open: errno {e}")); }
                opens += 1;
                fd = unsafe { open(c"/proc/self/maps".as_ptr(), 0, 0) };
                if fd < 0 { return Err(format!("open with memory again: errno {}", errno())); }
            }
            loop {
                let r = unsafe { read(fd, buf.as_mut_ptr().add(n), (buf.len() - n).min(20000)) };
                if r > 0 { n += r as usize; continue; }
                if r == 0 { break; }
                let e = errno();
                off();
                if e != ENOMEM || opens + reads != 0 { unsafe { close(fd); } return Err(format!("read after {n} bytes: errno {e}")); }
                reads += 1;
            }
            off();
            unsafe { close(fd); }
            // The 6000 mappings, each once and in order.
            let (lo, hi) = (m as usize, m as usize + len);
            let starts: Vec<usize> = String::from_utf8_lossy(&buf[..n]).lines().filter_map(|l| usize::from_str_radix(l.split('-').next()?, 16).ok()).filter(|&a| lo <= a && a < hi).collect();
            if starts.iter().copied().ne((lo..hi).step_by(4096)) { return Err(format!("{} of 6000 lines after {opens} + {reads} refusals and no other error", starts.len())); }
            Ok((opens, reads, n))
        };
        let mut run = || -> Result<String, String> {
            if kf < 0 { return Err(format!("no {K} (boot with kmem.failinj=1)")); }
            read_maps(&|| ()).map_err(|e| format!("without a failure: {e}"))?;
            let f0 = fired();
            if !std::fs::write(P, "1+ heap").is_ok() { return Err("the heap site could not be armed".into()); }
            let r = read_maps(&off);
            let big = fired() - f0;
            let (o, rd, _) = r.map_err(|e| format!("64 KiB requests refused: {e}"))?;
            if big != 0 || o + rd != 0 { return Err(format!("{big} requests of 64 KiB or more")); }
            let (mut opens, mut reads, mut late, mut hits) = (0, 0, 0, 0);
            let mut k = 0;
            loop {
                let f0 = kfired().ok_or("the counters cannot be read")?;
                if !knob(&format!("size 2048 {k}\n")) { return Err(format!("k={k}: the knob could not be armed")); }
                let r = read_maps(&|| { knob("0\n"); });
                let f = kfired().ok_or("the counters cannot be read")? - f0;
                let (o, rd, _) = r.map_err(|e| format!("k={k}: {e}"))?;
                if f == 0 { if o + rd != 0 { return Err(format!("k={k}: ENOMEM without a refusal")); } break; }
                hits += 1; opens += o; reads += rd;
                if k > 0 { late += rd; }
                k += 1;
                if k > 500 { return Err("no end of the requests".into()); }
            }
            if reads == 0 || late == 0 { return Err(format!("no read was refused ({hits} rounds with a refusal, {opens} opens, {reads} reads, {late} after the first request)")); }
            Ok(format!("({hits} rounds with a refusal: ENOMEM from {opens} opens and {reads} reads)"))
        };
        let r = run();
        unsafe { munmap(m, len); close(kf); }
        off();
        match r { Ok(s) => println!("failsites: maps ok {s}"), Err(s) => { println!("failsites: FAIL maps: {s}"); bad.push("maps".into()); } }
    }
    // defer: munmap frees pages that other threads' CPUs still have translations of, and there is no memory for the queue
    // entry: it waits for the CPUs itself. Fires only where an acknowledgement is late (x86-64 with two CPUs or more).
    {
        let stop = std::sync::atomic::AtomicBool::new(false);
        let rel = std::sync::atomic::Ordering::Relaxed;
        let n0 = fired();
        let r = thread::scope(|s| {
            for _ in 0..3 { s.spawn(|| while !stop.load(rel) { std::hint::spin_loop(); }); }
            let run = || -> Result<(), String> {
                if std::fs::write(P, "1+ defer").is_err() { return Err("cannot arm".into()); }
                for i in 0..2000usize {
                    let len = 32 * 4096;
                    let m = unsafe { mmap(std::ptr::null_mut(), len, 3, 0x22, -1, 0) } as *mut u8;
                    if m as isize == -1 { return Err(format!("mmap errno {}", errno())); }
                    for p in (0..len).step_by(4096) {
                        let v = unsafe { m.add(p).read_volatile() };
                        if v != 0 { return Err(format!("round {i}: a fresh page holds {v}")); }
                        unsafe { m.add(p).write_volatile(0xA5); }
                    }
                    if unsafe { munmap(m as _, len) } != 0 { return Err(format!("munmap errno {}", errno())); }
                }
                Ok(())
            };
            let r = run();
            stop.store(true, rel);
            r
        });
        off();
        match r { Ok(()) => println!("failsites: defer ok (fired {})", fired() - n0), Err(e) => { println!("failsites: FAIL defer: {e}"); bad.push("defer".into()); } }
    }
    // unmaplist: munmap, madvise and a mapping over the old one have no memory for the list of the pages they take out. The
    // pages must all come back, those of a shared object too, and none twice.
    {
        extern "C" { fn madvise(a: *mut u8, l: usize, adv: i32) -> i32; }
        const N: usize = 4096;
        let len = N * 4096;
        let fill = |flags: i32| -> Result<*mut u8, String> {
            let m = unsafe { mmap(std::ptr::null_mut(), len, 3, flags, -1, 0) } as *mut u8;
            if m as isize == -1 { return Err(format!("mmap errno {}", errno())); }
            for p in (0..len).step_by(4096) { unsafe { m.add(p).write_volatile(0x5A); } }
            Ok(m)
        };
        let round = |arm: &str, flags: i32| -> Result<(), String> {
            let m = fill(flags)?;
            if std::fs::write(P, arm).is_err() { return Err("cannot arm".into()); }
            let r = unsafe { madvise(m as _, len / 2, 4 /* MADV_DONTNEED */) };
            off();
            if r != 0 { return Err(format!("madvise errno {}", errno())); }
            if flags & 2 != 0 && (0..len / 2).step_by(4096).any(|p| unsafe { m.add(p).read_volatile() } != 0) { return Err("madvise left old data".into()); }
            if std::fs::write(P, arm).is_err() { return Err("cannot arm".into()); }
            let q = unsafe { mmap(m as _, len / 4, 3, 0x32, -1, 0) }; // MAP_FIXED over the first quarter
            let u = unsafe { munmap((m as usize + len / 4) as _, len - len / 4) };
            off();
            let zero = q as usize == m as usize && (0..len / 4).step_by(4096).all(|p| unsafe { m.add(p).read_volatile() } == 0);
            unsafe { munmap(m as _, len / 4); }
            if !zero || u != 0 { return Err(format!("mmap over it: zero={zero}, munmap {u}")); }
            Ok(())
        };
        let n0 = fired();
        let mut r = Ok(());
        for arm in ["1+ unmaplist", "2+ unmaplist", "9+ unmaplist"] {
            for flags in [0x22, 0x21] { if r.is_ok() { r = round(arm, flags).map_err(|e| format!("{arm} flags {flags:#x}: {e}")); } }
        }
        let hits = fired() - n0;
        if r.is_ok() && hits == 0 { r = Err("the site never fired".into()); }
        if r.is_ok() {
            let free = || meminfo("MemFree:");
            let before = free();
            for _ in 0..8 { if r.is_ok() { r = round("1+ unmaplist", 0x21).and_then(|_| round("1+ unmaplist", 0x22)); } }
            // 256 MiB went through; losing the lists would keep it all.
            let lost = before.saturating_sub(free());
            if r.is_ok() && lost > 64 << 10 { r = Err(format!("{lost} KiB did not come back")); }
        }
        off();
        match r { Ok(()) => println!("failsites: unmaplist ok (fired {hits})"), Err(e) => { println!("failsites: FAIL unmaplist: {e}"); bad.push("unmaplist".into()); } }
    }
    if bad.is_empty() { pass("failsites", format!("sites={:?}", st())) } else { fail("failsites", bad.join(" ")) }
}

/// Perf gate for the kfail knob (disarmed cost): best-of-5 ns per op of open+close, stat and a pipe write+read
/// (each allocates on the kernel heap). `oomtest bench` prints `BENCH open_close=<ns> stat=<ns> pipe=<ns>`.
/// Kernel allocator A/B microbench (lane kallocpol): best-of-5 ns per op of syscalls that allocate and free kernel
/// objects (pipe, epoll instance), a fork+wait and a fork+exec+wait. Prints `kallocab: pipe=N epoll=N fork=N forkexec=N unix=N tmpfs=N`.
fn case_abench() {
    extern "C" { fn socketpair(d: i32, t: i32, p: i32, sv: *mut i32) -> i32; fn lseek(fd: i32, off: i64, wh: i32) -> i64; }
    let best = |n: u32, f: &dyn Fn()| -> u64 {
        (0..5).map(|_| { let t = Instant::now(); for _ in 0..n { f(); } (t.elapsed().as_nanos() / n as u128) as u64 }).min().unwrap()
    };
    let pi = best(20_000, &|| unsafe { let mut p = [0i32; 2]; pipe(p.as_mut_ptr()); close(p[0]); close(p[1]); });
    let ep = best(20_000, &|| unsafe { let e = epoll_create1(0); close(e); });
    let fk = best(300, &|| unsafe { let c = fork(); if c == 0 { _exit(0); } reap(c); });
    let fe = best(100, &|| { let _ = std::process::Command::new("/bin/true").status(); });
    // Paths that take reader-writer spinlocks (counted for the allocator slow path): AF_UNIX tables, a tmpfs file's lock.
    let mut sp = [0i32; 2];
    unsafe { socketpair(1, 1, 0, sp.as_mut_ptr()); }
    let un = best(50_000, &|| unsafe { let mut b = [0u8; 64]; write(sp[0], b.as_ptr(), 64); read(sp[1], b.as_mut_ptr(), 64); });
    let _ = std::fs::write("/tmp/oomtest-abench", [1u8; 4096]);
    let tf = unsafe { open(c"/tmp/oomtest-abench".as_ptr(), 2, 0) };
    let tm = best(50_000, &|| unsafe { let b = [0u8; 64]; lseek(tf, 0, 0); write(tf, b.as_ptr(), 64); });
    unsafe { close(tf); close(sp[0]); close(sp[1]); }
    let _ = std::fs::remove_file("/tmp/oomtest-abench");
    println!("kallocab: pipe={pi} epoll={ep} fork={fk} forkexec={fe} unix={un} tmpfs={tm}");
}

fn case_bench() {
    extern "C" { fn stat(p: *const std::ffi::c_char, b: *mut u8) -> i32; }
    let _ = std::fs::write("/tmp/oomtest-bench", b"x");
    let best = |f: &dyn Fn()| -> u64 {
        const N: u32 = 100_000;
        (0..5).map(|_| { let t = Instant::now(); for _ in 0..N { f(); } (t.elapsed().as_nanos() / N as u128) as u64 }).min().unwrap()
    };
    let oc = best(&|| unsafe { let fd = open(c"/tmp/oomtest-bench".as_ptr(), 0, 0); close(fd); });
    let st = best(&|| unsafe { let mut b = [0u8; 256]; stat(c"/tmp/oomtest-bench".as_ptr(), b.as_mut_ptr()); });
    let mut p = [0i32; 2];
    unsafe { pipe(p.as_mut_ptr()); }
    let pi = best(&|| unsafe { let mut b = [0u8; 8]; write(p[1], b"abcdefgh".as_ptr(), 8); read(p[0], b.as_mut_ptr(), 8); });
    unsafe { unlink(c"/tmp/oomtest-bench".as_ptr()); }
    println!("BENCH open_close={oc} stat={st} pipe={pi}");
}

/// /proc/klog (boot knob mm.failinj=1 for the injection half; suite "oomklog"). The open must not need a
/// large contiguous kernel block: (1) content: after N bytes of numbered lines written to the console,
/// /proc/klog ends with those lines in order (all of them while N is below the 256 KiB window, a
/// contiguous run ending at the last line above it, exactly 256 KiB long); (2) with each of the first allocations failing in turn, open/read gives ENOMEM or the full
/// content, then a plain read works again.
fn case_klog() -> u32 {
    use std::io::{Read, Write};
    const P: &str = "/proc/sys/vm/failnth";
    const WIN: usize = 256 << 10;
    fn st() -> Vec<usize> {
        std::fs::read_to_string(P).unwrap_or_default().split_whitespace().filter_map(|v| v.parse().ok()).collect()
    }
    fn arm(n: usize) { let _ = std::fs::write(P, format!("{n}\n")); }
    fn rd() -> std::io::Result<Vec<u8>> { let mut v = Vec::new(); std::fs::File::open("/proc/klog")?.read_to_end(&mut v)?; Ok(v) }
    let mut bad: Vec<String> = Vec::new();
    let mut con = match std::fs::OpenOptions::new().write(true).open("/dev/console") {
        Ok(c) => c, Err(e) => return fail("klog", format!("/dev/console: {e}")),
    };
    for (tag, total) in [('a', 40usize << 10), ('b', 100 << 10), ('c', 300 << 10)] {
        let n = total / 16;
        let mut chunk = String::new();
        for i in 0..n {
            chunk.push_str(&format!("KLT{tag}{i:08}____\n")); // 16 bytes
            if chunk.len() >= 4096 || i + 1 == n { let _ = con.write_all(chunk.as_bytes()); chunk.clear(); }
        }
        let b = match rd() { Ok(b) => b, Err(e) => { bad.push(format!("{tag}: read {e}")); continue; } };
        let pat = format!("KLT{tag}");
        let nums: Vec<usize> = String::from_utf8_lossy(&b).lines()
            .filter_map(|l| l.trim().strip_prefix(pat.as_str()).and_then(|r| r.get(..8)).and_then(|d| d.parse().ok())).collect();
        if b.len() > WIN { bad.push(format!("{tag}: len {} > window", b.len())); }
        if nums.last() != Some(&(n - 1)) { bad.push(format!("{tag}: last line {:?} want {}", nums.last(), n - 1)); }
        if !nums.windows(2).all(|w| w[1] == w[0] + 1) { bad.push(format!("{tag}: lines not consecutive")); }
        if total < WIN - (32 << 10) && nums.first() != Some(&0) { bad.push(format!("{tag}: first line {:?} want 0", nums.first())); }
        if total > WIN && b.len() != WIN { bad.push(format!("{tag}: len {} want {WIN}", b.len())); }
        println!("klog: {tag} total {total} len {} lines {}", b.len(), nums.len());
    }
    let full = rd().map(|b| b.len()).unwrap_or(0);
    if st().len() < 7 {
        bad.push(format!("{P} missing (boot with mm.failinj=1)"));
    } else {
        let arm_site = |n: usize, site: &str| { let _ = std::fs::write(P, format!("{n} {site}\n")); };
        // (1) only the 64 KiB+ heap request armed: the read must succeed with the full content and never hit it
        // (the old Vec of the ring tail is exactly such a request: it panics the kernel here).
        let h0 = st()[6];
        arm_site(1, "heap");
        let r = rd();
        let hf = st()[6] - h0;
        arm(0);
        match r { Ok(b) if b.len() == full => {}, o => bad.push(format!("heap-armed read: {:?}", o.map(|b| b.len()).map_err(|e| e.raw_os_error()))) }
        if hf != 0 { bad.push(format!("a 64 KiB+ kernel heap request on the /proc/klog path ({hf})")); }
        // (2) only the snapshot page allocation armed: ENOMEM, counted once, and no slot or page leaks over 300 rounds
        let p0 = st()[1];
        let (mut enomem, mut okn) = (0usize, 0usize);
        for i in 0..300usize {
            arm_site(1, "pagevec");
            let r = rd();
            arm(0);
            match r { Err(e) if e.raw_os_error() == Some(12) => enomem += 1, o => { bad.push(format!("pagevec-armed #{i}: {:?}", o.map(|b| b.len()))); break; } }
            match rd() { Ok(b) if b.len() == full => okn += 1, o => { bad.push(format!("read after ENOMEM #{i}: {:?}", o.map(|b| b.len()))); break; } }
        }
        let pf = st()[1] - p0;
        println!("klog: heap-armed ok (heap failures {hf}); pagevec-armed ENOMEM {enomem}/300, fired {pf}, plain reads after {okn}/300");
        if pf != 300 { bad.push(format!("pagevec failures fired {pf}, want 300")); }
    }
    if bad.is_empty() { pass("klog", format!("window {full}")) } else { fail("klog", bad.join("; ")) }
}

/// Page-cache / allocator A/B bench (lane pcirqoff gate): median of REPS repetitions per row, one line
/// `BENCH pipe_ns=.. epoll_ns=.. fork_ns=.. forkexec_ns=.. unix_ns=.. tmpfs_ns=.. seqw256_ms=.. fsync4k_us=.. seqread2x_ms=.. msync_ms=..`
/// (all lower-is-better). Big rows work on the root file system (F2FS); the read file is twice /proc/pcache cap_pages.
fn case_pcbench() {
    extern "C" {
        fn socketpair(d: i32, t: i32, p: i32, sv: *mut i32) -> i32;
        fn lseek(fd: i32, off: i64, wh: i32) -> i64;
        fn epoll_create1(flags: i32) -> i32;
        fn fsync(fd: i32) -> i32;
        fn msync(addr: *mut u8, len: usize, flags: i32) -> i32;
        fn pread(fd: i32, buf: *mut u8, n: usize, off: i64) -> isize;
    }
    const REPS: usize = 9;
    let t_start = Instant::now();
    let med = |v: &mut Vec<u64>| -> u64 { v.sort(); v[v.len() / 2] };
    // per-op rows: median over REPS chunks of n ops, ns/op
    let chunk = |n: u32, f: &dyn Fn()| -> u64 {
        for _ in 0..n / 4 { f(); }
        let mut v: Vec<u64> = (0..REPS).map(|_| { let t = Instant::now(); for _ in 0..n { f(); } (t.elapsed().as_nanos() / n as u128) as u64 }).collect();
        med(&mut v)
    };
    let pi = chunk(4000, &|| unsafe { let mut p = [0i32; 2]; pipe(p.as_mut_ptr()); close(p[0]); close(p[1]); });
    let ep = chunk(4000, &|| unsafe { let e = epoll_create1(0); close(e); });
    let fk = chunk(60, &|| unsafe { let c = fork(); if c == 0 { _exit(0); } reap(c); });
    let fe = chunk(30, &|| { let _ = std::process::Command::new("/bin/true").status(); });
    let mut sp = [0i32; 2];
    unsafe { socketpair(1, 1, 0, sp.as_mut_ptr()); }
    let un = chunk(10_000, &|| unsafe { let mut b = [0u8; 64]; write(sp[0], b.as_ptr(), 64); read(sp[1], b.as_mut_ptr(), 64); });
    let _ = std::fs::write("/tmp/pcbench-t", [1u8; 4096]);
    let tf = unsafe { open(c"/tmp/pcbench-t".as_ptr(), 2, 0) };
    let tm = chunk(10_000, &|| unsafe { let b = [0u8; 64]; lseek(tf, 0, 0); write(tf, b.as_ptr(), 64); });
    unsafe { close(tf); close(sp[0]); close(sp[1]); }
    let _ = std::fs::remove_file("/tmp/pcbench-t");

    // 256 MiB buffered sequential write + fsync, ms
    const BIG: &std::ffi::CStr = c"/pcbench.dat";
    let buf = vec![0x5au8; 1 << 20];
    let mut w = Vec::new();
    for _ in 0..REPS {
        unsafe { unlink(BIG.as_ptr()); }
        let fd = unsafe { open(BIG.as_ptr(), 0o102, 0o644) };
        if fd < 0 { println!("pcbench: open failed errno {}", errno()); return; }
        let t = Instant::now();
        for _ in 0..256 { if unsafe { write(fd, buf.as_ptr(), buf.len()) } != buf.len() as isize { println!("pcbench: short write errno {}", errno()); return; } }
        unsafe { fsync(fd); }
        w.push(t.elapsed().as_millis() as u64);
        unsafe { close(fd); }
    }
    let seqw = med(&mut w);

    // 4 KiB write + fsync, p50 over 150 ops per repetition, us
    let fd = unsafe { open(BIG.as_ptr(), 0o102, 0o644) };
    let mut p50s = Vec::new();
    for _ in 0..REPS {
        let mut l: Vec<u64> = Vec::new();
        for _ in 0..150 {
            let t = Instant::now();
            unsafe { write(fd, buf.as_ptr(), 4096); fsync(fd); }
            l.push(t.elapsed().as_micros() as u64);
        }
        p50s.push(med(&mut l));
    }
    unsafe { close(fd); }

    // read of a file twice the page cache: size = 2 * cap_pages, whole file read sequentially, ms (evicting)
    let cap = kmem_pcache_cap().unwrap_or(65536); // pages
    let size = ((cap * 2).clamp(8192, 131072) * 4096) as usize; // at most 512 MiB
    unsafe { unlink(BIG.as_ptr()); }
    let fd = unsafe { open(BIG.as_ptr(), 0o102, 0o644) };
    let mut left = size;
    while left > 0 { let n = left.min(buf.len()); unsafe { write(fd, buf.as_ptr(), n); } left -= n; }
    unsafe { fsync(fd); close(fd); }
    let mut rb = vec![0u8; 1 << 20];
    let rd = unsafe { open(BIG.as_ptr(), 0, 0) };
    let mut r = Vec::new();
    for rep in 0..REPS + 1 {
        let t = Instant::now();
        let mut off = 0i64;
        loop { let n = unsafe { pread(rd, rb.as_mut_ptr(), rb.len(), off) }; if n <= 0 { break; } off += n as i64; }
        if rep > 0 { r.push(t.elapsed().as_millis() as u64); } // pass 0 reaches the evicting steady state
    }
    unsafe { close(rd); }
    let seqr = med(&mut r);

    // random overwrite of mapped pages + msync: 8192 pages (32 MiB) of the file, ms
    let fd = unsafe { open(BIG.as_ptr(), 2, 0) };
    const NP: usize = 8192;
    let m = unsafe { mmap(std::ptr::null_mut(), NP * 4096, 3, 1, fd, 0) };
    let mut ms = Vec::new();
    if m as isize != -1 {
        let mut x = 0x9e3779b97f4a7c15u64;
        for rep in 0..REPS {
            let t = Instant::now();
            for _ in 0..NP { x ^= x << 13; x ^= x >> 7; x ^= x << 17; unsafe { *m.add((x as usize % NP) * 4096 + rep) = rep as u8 + 1; } }
            unsafe { msync(m, NP * 4096, 4); }
            ms.push(t.elapsed().as_millis() as u64);
        }
        unsafe { munmap(m, NP * 4096); }
    } else { println!("pcbench: mmap failed errno {}", errno()); }
    unsafe { close(fd); unlink(BIG.as_ptr()); }
    let msy = if ms.is_empty() { 0 } else { med(&mut ms) };
    println!("BENCH pipe_ns={pi} epoll_ns={ep} fork_ns={fk} forkexec_ns={fe} unix_ns={un} tmpfs_ns={tm} seqw256_ms={seqw} fsync4k_us={} seqread2x_ms={seqr} msync_ms={msy}", med(&mut p50s));
    println!("pcbench: reps={REPS} readfile_mib={} total_s={:.1}", size >> 20, t_start.elapsed().as_secs_f32());
}

fn kmem_pcache_cap() -> Option<u64> {
    let t = std::fs::read_to_string("/proc/pcache").ok()?;
    t.lines().find_map(|l| l.trim().strip_prefix("cap_pages")?.split_whitespace().next()?.parse().ok())
}

/// The cases of a run without arguments, in parts that each end within 300 s on a Raspberry Pi 5 (all of them together do not).
/// `trunc_big` opens a file in memory the cases before it have fragmented, so it is in both parts that do that.
const PARTS: [(&str, &[&str]); 4] = [
    ("part1", &["meas", "meas2", "bounds", "forkbomb", "trunc_big", "after"]),
    ("part2", &["hog", "hog_read", "threads", "sparse_tables", "trunc_big", "after"]),
    ("part3", &["memfd_fault", "f2fs_dirty", "mapcount", "mapcount_w", "after"]),
    ("part4", &["write_pressure", "tmpfs_cap", "tmpfs_fill", "pagecache_fill", "after"]),
];

/// Kernel tables of large mappings belong to the process that made them.
fn case_sparse_tables() -> u32 {
    const SPAN: usize = 8 << 30;
    fn vmpte_kib() -> i64 {
        let s = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
        s.lines().find_map(|l| l.strip_prefix("VmPTE:")?.split_whitespace().next()?.parse().ok()).unwrap_or(-1)
    }
    // One page at the end of a mapping of its own: PROT_READ|WRITE, MAP_PRIVATE|ANONYMOUS|NORESERVE.
    fn one() -> bool {
        unsafe {
            let p = mmap(std::ptr::null_mut(), SPAN, 3, 0x4022, -1, 0);
            if p as isize == -1 { return false; }
            *p.add(SPAN - 1) = 1;
        }
        true
    }
    let mut f = 0;
    let (st, grown, er, _) = supervised(|| {
        let a = vmpte_kib();
        for _ in 0..16 { if !one() { return (0, errno()); } }
        let b = vmpte_kib();
        if a < 0 { (0, -1) } else { ((b - a).max(0) as usize, 0) }
    });
    // Sixteen pages in sixteen mappings: at least a page table and a directory each.
    let m = format!("status={st:#x} errno={er} VmPTE grew by {grown} KiB");
    f += if st == 0 && er == 0 && grown >= 16 * 8 { pass("sparse_tables_vmpte", m) } else { fail("sparse_tables_vmpte", m) };

    let mut pf = [0i32; 2];
    unsafe { pipe(pf.as_mut_ptr()); }
    let k = kmem();
    let kills0 = k.ctr.get("oom_kills").copied().unwrap_or(0);
    // Resident far more than each owner of the tables, but far less than the tables take.
    let by = unsafe { fork() };
    if by == 0 {
        unsafe { close(pf[1]); }
        let mut v = vec![0u8; 96 << 20];
        for i in (0..v.len()).step_by(4096) { v[i] = 1; }
        let mut b = 0u8;
        while unsafe { read(pf[0], &mut b, 1) } > 0 {}
        std::hint::black_box(&v);
        unsafe { _exit(0); }
    }
    // Neighbouring mappings become one, whose tables take no more than the pages in it need (three of 4 KiB and some more a page):
    // an owner that has used up its address space holds about 350 MiB.
    let owners = (k.total as usize * 4 / 1024).div_ceil(256) + 1;
    let kids: Vec<i32> = (0..owners).map(|_| {
        let p = unsafe { fork() };
        if p == 0 {
            unsafe { close(pf[1]); }
            while one() {}
            // The address space is used up: keep what there is until the others made memory short, or the end.
            let mut b = 0u8;
            while unsafe { read(pf[0], &mut b, 1) } > 0 {}
            unsafe { _exit(0); }
        }
        p
    }).collect();
    let t0 = Instant::now();
    let kills = || kmem().ctr.get("oom_kills").copied().unwrap_or(0) - kills0;
    while kills() == 0 && t0.elapsed() < Duration::from_secs(60) { thread::sleep(Duration::from_millis(50)); }
    let n = kills();
    let mut st = 0;
    let alive = unsafe { waitpid(by, &mut st, 1) } == 0; // WNOHANG
    for &p in &kids { unsafe { kill(p, SIGKILL); } }
    for &p in &kids { let _ = reap(p); }
    unsafe { close(pf[1]); }
    if alive { let _ = reap(by); }
    unsafe { close(pf[0]); }
    let m = format!("owners={owners} oom_kills+={n} bystander_alive={alive} {:.1}s", t0.elapsed().as_secs_f32());
    f += if alive && n >= 1 { pass("sparse_tables_victim", m) } else { fail("sparse_tables_victim", m) };
    f
}

fn main() {
    if std::env::args().nth(1).as_deref() == Some("knofail-linger2") {
        // With a descriptor table of its own: in a shared one the write itself holds the file position lock, a sleeping lock
        // that a kill waits for as well, and the scope would not be what is tested.
        thread::spawn(|| {
            extern "C" { fn unshare(flags: i32) -> i32; }
            if unsafe { unshare(0x400) } != 0 { println!("knofail-linger2: unshare(CLONE_FILES): errno {}", errno()); std::process::exit(9); }
            knob_cmd("nofail linger 4000");
        });
        scope_alive();
        thread::sleep(Duration::from_millis(100));
        std::process::exit(0);
    }
    if std::env::args().nth(1).as_deref() == Some("knofail-linger") { std::process::exit(knob_cmd("nofail linger 4000")); }
    if std::env::args().nth(1).as_deref() == Some("pcbench") { case_pcbench(); return; }
    if std::env::args().nth(1).as_deref() == Some("bench") { case_bench(); return; }
    if std::env::args().nth(1).as_deref() == Some("abench") { case_abench(); return; }
    if std::env::args().nth(1).as_deref() == Some("openbench") { case_openbench(); return; }
    if std::env::args().nth(1).as_deref() == Some("procbench") { procseq::bench(); return; }
    if std::env::args().nth(1).as_deref() == Some("procseq-child") { procseq::child(&std::env::args().skip(2).collect::<Vec<_>>()); }
    if std::env::args().nth(1).as_deref() == Some("ckbuf") { std::process::exit(ckbuf::run(&std::env::args().nth(2).unwrap_or_default())); }
    if std::env::args().nth(1).as_deref() == Some("mntgrow") { std::process::exit(mntgrow::run(&std::env::args().nth(2).unwrap_or_default())); }
    if std::env::args().nth(1).as_deref() == Some("shares") { std::process::exit(shares::run(&std::env::args().nth(2).unwrap_or_default())); }
    if std::env::args().nth(1).as_deref() == Some("procseq") { std::process::exit(procseq::run() as i32); }
    if std::env::args().nth(1).as_deref() == Some("kfail-leaf") { kfail::leaf(&std::env::args().skip(2).collect::<Vec<_>>()); }
    if std::env::args().nth(1).as_deref() == Some("kfail-locked") { std::process::exit((kfail::run_locked(std::env::args().nth(2).as_deref()) != 0) as i32); }
    if std::env::args().nth(1).as_deref() == Some("kfail") {
        let f = kfail::run(std::env::args().nth(2).as_deref());
        println!("{}", if f == 0 { "OOMTEST: PASS" } else { "OOMTEST: FAIL" });
        std::process::exit(f as i32);
    }
    if std::env::args().nth(1).as_deref() == Some("limits") {
        let f = limits::run();
        println!("{}", if f == 0 { "OOMTEST: PASS" } else { "OOMTEST: FAIL" });
        std::process::exit(f as i32);
    }
    if std::env::args().nth(1).as_deref() == Some("memcg") {
        let f = memcg::run();
        println!("{}", if f == 0 { "OOMTEST: PASS" } else { "OOMTEST: FAIL" });
        std::process::exit(f as i32);
    }
    let want = std::env::args().nth(1);
    // A part runs its cases in the order of the whole program, then `after`.
    let part = want.as_deref().and_then(|w| PARTS.iter().find(|p| p.0 == w)).map(|p| p.1);
    if want.as_deref().map_or(false, |w| w.starts_with("part")) && part.is_none() { println!("OOMTEST: FAIL no such part"); std::process::exit(2); }
    let clock = std::cell::RefCell::new((Instant::now(), String::new()));
    // The time of the case before, printed when the next one starts: a run cut short by its time limit shows where the time went.
    let lap = |next: &str| {
        let mut c = clock.borrow_mut();
        if !c.1.is_empty() { println!("oomtest: {} took {:.1} s", c.1, c.0.elapsed().as_secs_f32()); }
        *c = (Instant::now(), next.to_string());
    };
    let on = |c: &str| {
        let r = match part { Some(p) => p.contains(&c), None => want.as_deref().map_or(true, |w| w == c) };
        if r { lap(c); }
        r
    };
    if want.is_none() || part.is_some() { drop_clean_cache(); } // `after` compares free memory with and without the same cache
    let k = kmem();
    println!("oomtest: total {} MiB, free {} MiB", k.total * 4 / 1024, k.free * 4 / 1024);
    let guard = guard_on().then(guard_kills);
    if guard.is_some() { println!("oomtest: the graphical login runs, so init's memory guard may end programs before the kernel does"); }
    let mut f = 0;
    if on("meas") { f += case_meas("meas"); }
    // the taskmax shape: fork from a process that has churned thousands of threads
    if on("meas2") { churn_threads(1500); f += case_meas("meas2"); }
    if on("bounds") { f += case_bounds(); }
    if on("forkbomb") { f += case_forkbomb(); }
    if on("hog") { f += case_hog(); }
    if on("hog_read") { f += case_hog_read(); }
    if on("f2fs_dirty") { f += case_f2fs_dirty(); }
    if on("memfd_fault") { f += case_memfd_fault(); }
    if on("threads") { f += case_threads(); }
    if on("sparse_tables") { f += case_sparse_tables(); }
    if on("mapcount") { f += case_mapcount(); }
    if on("mapcount_w") { f += case_mapcount_w(); }
    // opt-in only (runtests suite "oomkheap"): the kernel heap runs dry while a hog holds the rest
    if want.as_deref() == Some("kheap_pressure") { f += case_kheap_pressure(); }
    if want.as_deref() == Some("kscatter") { f += case_kscatter(); }
    if want.as_deref() == Some("kslow") { f += case_kslow(); }
    if want.as_deref() == Some("knofail") { f += case_knofail(); }
    if want.as_deref() == Some("xfsnofail") { f += case_xfsnofail(&std::env::args().nth(2).unwrap_or_default()); }
    if want.as_deref() == Some("kfrag") { f += case_kfrag(); }
    // opt-in only (needs the mm.failinj=1 boot knob): runtests suite "oomfail"
    if want.as_deref() == Some("failinj") { f += case_failinj(); }
    if want.as_deref() == Some("failsites") { f += case_failsites(); }
    if want.as_deref() == Some("sigorder") { f += case_sigorder(); }
    if want.as_deref() == Some("tmpfault") { f += case_tmpfault(); }
    if want.as_deref() == Some("klog") { f += case_klog(); }
    // after the destructive cases on purpose: open() must survive the memory they fragment
    if on("trunc_big") { f += case_trunc_big(); }
    if on("write_pressure") { f += case_write_pressure(); }
    if want.as_deref() == Some("wrbench") { f += case_wrbench(); }
    if want.as_deref() == Some("tmpfs_floor_a") { f += case_tmpfs_floor_a(); }
    if want.as_deref() == Some("tmpfs_wait") { f += case_tmpfs_wait(); }
    if want.as_deref() == Some("tmpfs_wait_ops") { f += case_tmpfs_wait_ops(); }
    if want.as_deref() == Some("tmpfs_pwrite") { f += case_tmpfs_pwrite(); }
    if want.as_deref() == Some("tmpfs_floor_b") { f += case_tmpfs_floor_b(); }
    if on("tmpfs_cap") { f += case_tmpfs_cap(); }
    if on("tmpfs_fill") { f += case_tmpfs_fill(); }
    if on("pagecache_fill") { f += case_pagecache_fill(); }
    if on("after") { f += case_after(k.free); }
    lap("");
    if let Some(old) = guard {
        let new = guard_kills();
        for l in new.get(old.len()..).unwrap_or(&new) { println!("oomtest: init's memory guard: {l}"); }
    }
    if f == 0 { println!("OOMTEST: PASS"); } else { println!("OOMTEST: FAIL {f}"); }
    std::process::exit(f as i32);
}
