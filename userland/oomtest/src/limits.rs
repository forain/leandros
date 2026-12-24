//! `oomtest limits`: the limits for the whole machine, `mm.shmmax_mb` and `net.maxmem_mb` (suite `memlimits` boots with both). Each one is
//! met with the right error, and what was taken can be taken again afterwards.

use crate::memcg::udp_socket;
use crate::{errno, mmap, reap, signaled, write, _exit, close, fork};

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

pub fn run() -> u32 {
    let mut bad = 0;
    for (name, f) in [("limit_shared_memory", shared as fn() -> Result<String, String>), ("limit_socket_memory", sockets)] {
        bad += match f() { Ok(m) => crate::pass(name, m), Err(e) => crate::fail(name, e) };
    }
    bad
}
