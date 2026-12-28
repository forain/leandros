//! `oomtest limits`: the limits for the whole machine, `mm.shmmax_mb` and `net.maxmem_mb` (suite `memlimits` boots with both). Each one is
//! met with the right error, and what was taken can be taken again afterwards. The limit on shared memory also bounds the load tests for memfds
//! here, which hold for both places memfds can be made in (`memfd.memfs`).

use crate::memcg::udp_socket;
use crate::{errno, mmap, munmap, ftruncate, reap, signaled, write, _exit, close, fork};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

const MIB: usize = 1 << 20;

extern "C" { fn memfd_create(n: *const std::ffi::c_char, fl: u32) -> i32; }

/// Run `f` in a child; its wait status.
fn child(f: impl FnOnce() -> i32) -> i32 {
    let pid = unsafe { fork() };
    if pid == 0 { let r = f(); unsafe { _exit(r) } }
    reap(pid)
}
fn knob(name: &str) -> Result<usize, String> {
    std::fs::read_to_string("/proc/cmdline").unwrap_or_default().split_whitespace().rev()
        .find_map(|w| w.strip_prefix(name)?.strip_prefix('=')?.parse().ok()).filter(|&v| v != 0)
        .ok_or_else(|| format!("needs a boot with {name}=N"))
}
fn touch_shared(mib: usize) -> i32 {
    let p = unsafe { mmap(std::ptr::null_mut(), mib * MIB, 3, 0x21, -1, 0) };
    if p as isize == -1 { return 1; }
    for i in (0..mib * MIB).step_by(4096) { unsafe { p.add(i).write_volatile(1); } }
    0
}
/// MiB that a new memfd takes before a write fails, and the error.
fn fill_memfd(most: usize) -> (usize, i32) {
    let fd = unsafe { memfd_create(c"limits".as_ptr(), 0) };
    let buf = vec![3u8; MIB];
    let mut r = (0, 0);
    while r.0 < most {
        let n = unsafe { write(fd, buf.as_ptr().cast(), MIB) };
        if n < 0 { r.1 = errno(); break; }
        // A short write: the next one says why.
        if n as usize == MIB { r.0 += 1; }
    }
    unsafe { close(fd); }
    r
}

fn shared() -> Result<String, String> {
    let max = knob("mm.shmmax_mb")?;
    let st = child(|| touch_shared(2 * max));
    if signaled(st) != Some(7) { return Err(format!("{} MiB of shared memory under a limit of {max}: status {st:#x}, wanted SIGBUS", 2 * max)); }
    let st = child(|| touch_shared(max / 2));
    if st != 0 { return Err(format!("{} MiB after the first process ended: status {st:#x}", max / 2)); }
    let (got, e) = fill_memfd(2 * max);
    if e != 28 || got > max { return Err(format!("a memfd took {got} MiB of {max}, then errno {e}, wanted ENOSPC")); }
    let (again, e) = fill_memfd(max / 2);
    if e != 0 { return Err(format!("a new memfd took {again} MiB, then errno {e}")); }
    Ok(format!("SIGBUS and ENOSPC at {max} MiB, a memfd took {got}"))
}

fn sockmem() -> usize {
    std::fs::read_to_string("/proc/net/nic").unwrap_or_default().lines()
        .find_map(|l| l.strip_prefix("sockmem: bytes ")?.split_whitespace().next()?.parse().ok()).unwrap_or(usize::MAX)
}
fn sockets() -> Result<String, String> {
    let max = knob("net.maxmem_mb")? * MIB;
    let was = sockmem();
    if was > max / 2 { return Err(format!("{was} bytes of socket buffers before the test")); }
    let st = child(|| {
        for n in 0..900 {
            if udp_socket() >= 0 { continue; }
            if errno() != 12 { return 1; }
            let now = sockmem();
            println!("limit_socket_memory: socket {n} refused at {now} bytes of {max}");
            return if n < 16 { 2 } else if now > max || now < max / 2 { 3 } else { 0 };
        }
        4
    });
    if st != 0 { return Err(format!("status {st:#x} (1: refused, but not with ENOMEM, 2: after fewer than 16 sockets, 3: `sockmem` is not between half the limit and the limit, 4: never refused)")); }
    let st = child(|| if udp_socket() >= 0 { 0 } else { 1 });
    if st != 0 { return Err(format!("no socket after the first process ended: status {st:#x}")); }
    Ok(format!("ENOMEM at {} MiB", max / MIB))
}

/// Wait until `ok`, at most `secs`.
fn until(secs: u64, ok: impl Fn() -> bool) -> bool {
    let t = Instant::now();
    while !ok() {
        if t.elapsed() > Duration::from_secs(secs) { return false; }
        std::thread::sleep(Duration::from_millis(20));
    }
    true
}
/// The word at the start of page `p` of file `f`; no two pages of a test have the same.
fn mark(f: usize, p: usize) -> u64 { ((f as u64 + 1) << 32 | p as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15) }
/// A mapped memfd of `len` bytes with a mark in every page. The descriptor is closed: only the mapping holds the file.
fn marked_memfd(f: usize, len: usize) -> Option<*mut u8> {
    unsafe {
        let fd = memfd_create(c"load".as_ptr(), 0);
        if fd < 0 { return None; }
        let p = if ftruncate(fd, len as i64) == 0 { mmap(std::ptr::null_mut(), len, 3, 1, fd, 0) } else { usize::MAX as *mut u8 };
        close(fd);
        if p as isize == -1 { return None; }
        for i in 0..len / 4096 { p.add(i * 4096).cast::<u64>().write_volatile(mark(f, i)); }
        Some(p)
    }
}
fn marks_hold(f: usize, p: *mut u8, len: usize) -> bool {
    (0..len / 4096).all(|i| unsafe { p.add(i * 4096).cast::<u64>().read_volatile() } == mark(f, i))
}
/// Pages of memfds and shared memory, in KiB.
fn shmem_kib() -> i64 { crate::meminfo("Shmem:") }

/// Memfds take nearly all shared memory there may be. A file is read from the disk again and again meanwhile, and reclaim runs: every
/// read is right, and no page of a memfd is lost.
fn memfds_and_reads() -> Result<String, String> {
    const PATH: &str = "/root/oomlimits.bin";
    const FILE: usize = 16 * MIB;
    const EACH: usize = 4 * MIB;
    let max = knob("mm.shmmax_mb")? * MIB;
    let used = shmem_kib().max(0) as usize * 1024;
    let n = max.saturating_sub(used + 2 * MIB) / EACH;
    if n < 4 { return Err(format!("{} KiB of shared memory in use before the test", used / 1024)); }
    let data: Vec<u8> = (0..FILE / 8).flat_map(|i| mark(99, i).to_le_bytes()).collect();
    std::fs::write(PATH, &data).map_err(|e| format!("{PATH}: {e}"))?;
    let t = Instant::now();
    let st = child(|| {
        let mut maps = Vec::new();
        for f in 0..n { match marked_memfd(f, EACH) { Some(p) => maps.push(p), None => return 1 } }
        for _ in 0..4 {
            crate::drop_clean_cache();
            match std::fs::read(PATH) { Ok(d) if d == data => {} Ok(_) => return 2, Err(_) => return 3 }
        }
        if maps.iter().enumerate().all(|(f, &p)| marks_hold(f, p, EACH)) { 0 } else { 4 }
    });
    let took = t.elapsed();
    let _ = std::fs::remove_file(PATH);
    if st != 0 { return Err(format!("status {st:#x} (1: no memfd, 2: wrong data from the disk, 3: read error, 4: wrong data in a memfd; 0x7: SIGBUS, no page for a memfd)")); }
    Ok(format!("{n} memfds of {} MiB, 4 reads of {} MiB in {} ms", EACH / MIB, FILE / MIB, took.as_millis()))
}

/// The last unmap of a big closed memfd, while another thread faults in a memfd and in memory of its own, and another process does too.
fn unmap_and_fault() -> Result<String, String> {
    const ROUNDS: usize = 8;
    let big = knob("mm.shmmax_mb")? / 2 * MIB;
    const SMALL: usize = MIB;
    /// Map, write, check and unmap once; false: something was wrong.
    fn turn(f: usize) -> bool {
        let Some(p) = marked_memfd(f, SMALL) else { return false };
        let own = unsafe { mmap(std::ptr::null_mut(), SMALL, 3, 0x22, -1, 0) };
        if own as isize == -1 { return false; }
        for i in 0..SMALL / 4096 { unsafe { own.add(i * 4096).cast::<u64>().write_volatile(mark(f, i)); } }
        let ok = marks_hold(f, p, SMALL) && marks_hold(f, own, SMALL);
        unsafe { munmap(p, SMALL); munmap(own, SMALL); }
        ok
    }
    let before = shmem_kib();
    let st = child(|| {
        // The other process ends by itself: it must not outlive a failed test.
        let pid = unsafe { fork() };
        if pid == 0 { let ok = (0..200).all(|_| turn(1000)); unsafe { _exit(!ok as i32) } }
        static STOP: AtomicBool = AtomicBool::new(false);
        static TURNS: AtomicUsize = AtomicUsize::new(0);
        let t = std::thread::spawn(|| {
            while !STOP.load(Ordering::Relaxed) {
                if !turn(2000) { return false; }
                TURNS.fetch_add(1, Ordering::Relaxed);
            }
            true
        });
        let mut bad = 0;
        for r in 0..ROUNDS {
            let Some(p) = marked_memfd(r, big) else { bad = 1; break };
            if !marks_hold(r, p, big) { bad = 2; break; }
            // The thread is at work when the unmap comes, and gets on after it.
            let was = TURNS.load(Ordering::Relaxed);
            if !until(20, || t.is_finished() || TURNS.load(Ordering::Relaxed) > was) { bad = 3; break; }
            unsafe { munmap(p, big); }
            let was = TURNS.load(Ordering::Relaxed);
            if !until(20, || t.is_finished() || TURNS.load(Ordering::Relaxed) > was) { bad = 3; break; }
        }
        if bad == 3 { return bad; } // the thread may never end
        STOP.store(true, Ordering::Relaxed);
        if !t.join().unwrap_or(false) { bad = 4; }
        if reap(pid) != 0 && bad == 0 { bad = 5; }
        bad
    });
    if st != 0 { return Err(format!("status {st:#x} (1: no big memfd, 2: wrong data in it, 3: the thread stood still for 20 s, 4: the thread failed, 5: the other process failed)")); }
    if !until(10, || shmem_kib() <= before + 1024) { return Err(format!("{} KiB of shared memory before, {} after", before, shmem_kib())); }
    Ok(format!("{ROUNDS} times {} MiB", big / MIB))
}

/// Thousands of small memfds, made, written and closed: the memory is all there again.
fn many_small() -> Result<String, String> {
    const AT_ONCE: usize = 400;
    const EACH: usize = 32 << 10;
    const ROUNDS: usize = 20;
    // Far less than a page for each memfd, and room for what the rest of the system does.
    const SLACK: i64 = (AT_ONCE * ROUNDS / 4) as i64;
    let round = || child(|| {
        let buf = vec![5u8; EACH];
        let fds: Vec<i32> = (0..AT_ONCE).map(|_| unsafe { memfd_create(c"small".as_ptr(), 0) }).collect();
        if fds.iter().any(|&fd| fd < 0) { return 1; }
        if fds.iter().any(|&fd| unsafe { write(fd, buf.as_ptr(), EACH) } != EACH as isize) { return 2; }
        // Half are closed here, the others by the end of the process.
        for &fd in fds.iter().step_by(2) { unsafe { close(fd); } }
        0
    });
    // Tables that grow once and stay are not a loss.
    let st = round();
    if st != 0 { return Err(format!("first round: status {st:#x} (1: memfd_create, 2: write)")); }
    crate::drop_clean_cache();
    let (free, shmem) = (crate::kmem().free, shmem_kib());
    for r in 0..ROUNDS {
        let st = round();
        if st != 0 { return Err(format!("round {r}: status {st:#x} (1: memfd_create, 2: write)")); }
    }
    let back = until(15, || {
        crate::drop_clean_cache();
        let k = crate::kmem();
        k.ok && k.free >= free - SLACK && shmem_kib() <= shmem + 1024
    });
    let (now, sh) = (crate::kmem().free, shmem_kib());
    if !back { return Err(format!("{free} free pages before, {now} after {} memfds; shared memory {shmem} KiB, then {sh}", AT_ONCE * ROUNDS)); }
    Ok(format!("{} memfds, {free} free pages before, {now} after", AT_ONCE * ROUNDS))
}

pub fn run() -> u32 {
    let mut bad = 0;
    for (name, f) in [("limit_shared_memory", shared as fn() -> Result<String, String>), ("limit_socket_memory", sockets),
                      ("memfds_and_file_reads", memfds_and_reads), ("memfd_unmap_and_fault", unmap_and_fault), ("memfds_small_many", many_small)] {
        bad += match f() { Ok(m) => crate::pass(name, m), Err(e) => crate::fail(name, e) };
    }
    bad
}
