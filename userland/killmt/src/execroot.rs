//! `killmt N exec_root`: between giving up its old address space and loading the new page tables an execve can last long, and
//! whoever else shares the old space can end meanwhile and free it. The CPU must not have the old tables loaded then.
//!
//! Each round forks a process that starts a peer with CLONE_VM, asks the kernel to stretch that window of its next execve
//! (`exechold` of /proc/leandros_asfree: first on the CPU, then switched out and in) and execs. The peer exits inside the
//! window, unless the kernel says that it is still on the old tables: then it keeps them allocated until the window is over,
//! and the round is only counted. x86_64 must have left them each time, and aarch64 with a64.zeroroot=1 or a64.asid=1. Without
//! them aarch64 is known to stay on the old tables (its kernel does not run from the user root); there the test checks that
//! the stay is noticed, which shows that the count works.
//!
//! What to expect goes by the mode the kernel is in (`user_root`), which must be the one the command line asks for. Only a
//! CPU that cannot do a64.asid=1 may refuse it: the zero root is checked all the same, and the result says SKIP.

use crate::{_exit, close, execve, fork, nanosleep, pipe, read, wait_bounded, Timespec};
use std::sync::atomic::{AtomicU64, Ordering::SeqCst};
use std::time::Duration;

extern "C" {
    fn open(path: *const u8, flags: i32, ...) -> i32;
    fn clone(f: extern "C" fn(*mut u8) -> i32, stack: *mut u8, flags: i32, arg: *mut u8, ...) -> i32;
}

const CTL: &str = "/proc/leandros_asfree";
const CLONE_VM: i32 = 0x100;
const SIGCHLD: i32 = 17;
const WINDOW_US: u64 = 60_000;

/// `exec_windows` and `exec_old_live` before the round.
static WINDOWS: AtomicU64 = AtomicU64::new(0);
static OLD_LIVE: AtomicU64 = AtomicU64::new(0);

#[repr(C, align(16))]
struct Stack([u8; 65536]);
static mut STACK: Stack = Stack([0; 65536]);
static mut BUF: [u8; 16384] = [0; 16384];

/// The number after `key` at the start of a line. No allocation: the peer shares the heap of a process that is in execve.
fn field(text: &[u8], key: &[u8]) -> Option<u64> {
    let line = text.split(|b| *b == b'\n').find(|l| l.len() > key.len() && l.starts_with(key) && l[key.len()] == b' ')?;
    line[key.len() + 1..].iter().try_fold(0u64, |n, b| b.is_ascii_digit().then(|| n * 10 + (b - b'0') as u64))
}

extern "C" fn peer(_: *mut u8) -> i32 {
    let nap = Timespec { tv_sec: 0, tv_nsec: 200_000 };
    // Bounded, so that nothing stays behind when the exec never gets there.
    for _ in 0..50_000 {
        unsafe {
            let buf = core::ptr::addr_of_mut!(BUF) as *mut u8;
            let fd = open(b"/proc/leandros_asfree\0".as_ptr(), 0);
            let mut n = 0usize;
            while fd >= 0 && n < 16384 {
                let r = read(fd, buf.add(n), 16384 - n);
                if r <= 0 { break; }
                n += r as usize;
            }
            if fd >= 0 { close(fd); }
            let text = core::slice::from_raw_parts(buf, n);
            // Also when the window was over before this looked.
            if field(text, b"exec_windows") > Some(WINDOWS.load(SeqCst)) { break; }
            if field(text, b"exec_open") == Some(1) && field(text, b"exec_old_live") == Some(OLD_LIVE.load(SeqCst)) { break; }
            nanosleep(&nap, core::ptr::null_mut());
        }
    }
    unsafe { _exit(0) }
}

fn counters() -> Result<[u64; 3], String> {
    let s = std::fs::read(CTL).map_err(|e| format!("{}: {}", CTL, e))?;
    let get = |k: &str| field(&s, k.as_bytes()).ok_or(format!("{} has no {}", CTL, k));
    Ok([get("exec_windows")?, get("exec_old_live")?, get("exec_freed")?])
}

/// The forked child: never returns.
fn child(out: i32) -> ! {
    unsafe {
        let top = (core::ptr::addr_of_mut!(STACK) as *mut u8).add(65536);
        if clone(peer, top, CLONE_VM | SIGCHLD, core::ptr::null_mut()) < 0 { _exit(3); }
        if std::fs::write(CTL, format!("exechold {} {}", std::process::id(), WINDOW_US)).is_err() { _exit(4); }
        let fd = format!("{}\0", out);
        let argv = [b"killmt\0".as_ptr(), b"--exec-plain\0".as_ptr(), fd.as_ptr(), core::ptr::null()];
        let envp = [core::ptr::null()];
        execve(b"/bin/killmt\0".as_ptr(), argv.as_ptr(), envp.as_ptr());
        _exit(5)
    }
}

/// The mode the aarch64 kernel is in (`user_root`), which must be the one its command line asks for.
fn user_root() -> Result<u64, String> {
    let cmdline = std::fs::read_to_string("/proc/cmdline").map_err(|e| format!("/proc/cmdline: {}", e))?;
    let has = |o: &str| cmdline.split_ascii_whitespace().any(|t| t == o);
    let mode = field(&std::fs::read(CTL).map_err(|e| format!("{}: {}", CTL, e))?, b"user_root").ok_or(format!("{} has no user_root", CTL))?;
    let good = if has("a64.asid=1") { mode == 2 || mode == 3 } else { mode == has("a64.zeroroot=1") as u64 };
    if good { Ok(mode) } else { Err(format!("the kernel is in user_root mode {}, not in the one its command line asks for", mode)) }
}

/// The verdict: `PASS (what)`, or `SKIP (why; what)` if the ASID part could not run.
pub fn run(rounds: usize) -> Result<String, String> {
    let mode = if cfg!(target_arch = "x86_64") { None } else { Some(user_root()?) };
    let (leaves, refused) = (mode != Some(0), mode == Some(3));
    let first = counters()?;
    for round in 0..rounds {
        let before = counters()?;
        WINDOWS.store(before[0], SeqCst);
        OLD_LIVE.store(before[1], SeqCst);
        let mut p = [0i32; 2];
        if unsafe { pipe(p.as_mut_ptr()) } != 0 { return Err("pipe".into()); }
        let pid = unsafe { fork() };
        if pid < 0 { return Err("fork".into()); }
        if pid == 0 { unsafe { close(p[0]); } child(p[1]); }
        unsafe { close(p[1]); }
        let st = wait_bounded(pid, 0, Duration::from_secs(30));
        let mut said = [0u8; 3];
        let n = if st.is_some() { unsafe { read(p[0], said.as_mut_ptr(), 3) } } else { -1 };
        unsafe { close(p[0]); }
        if st != Some(42 << 8) || n != 3 || &said != b"OK\n" { return Err(format!("round {}: status {:x?}, {} bytes from the new image", round, st, n)); }
        let after = counters()?;
        if after[0] != before[0] + 1 { return Err(format!("round {}: {} windows", round, after[0] - before[0])); }
    }
    let now = counters()?;
    let (live, freed) = (now[1] - first[1], now[2] - first[2]);
    let how = match mode { None => "", Some(0) => ", root kept", Some(2) => ", zero root and flush by ASID", Some(_) => ", zero root" };
    let what = format!("{} windows, {} on the old tables, old space freed in {}{}", rounds, live, freed, how);
    let good = if leaves { live == 0 && freed > 0 } else { live > 0 };
    if !good { return Err(what); }
    Ok(if refused { format!("SKIP (a CPU here refuses a64.asid=1, see [MMU] in the boot log; checked without it: {})", what) } else { format!("PASS ({})", what) })
}
