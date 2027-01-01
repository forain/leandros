//! forktest — regression coverage for the libc-level fork+wait contract on
//! top of the kernel's clone/wait path.
//!
//! The raw kernel clone/fork path (return 0 to the child, inherit the
//! parent's TLS base) is already exercised by memtest. What this suite adds
//! is the contract userspace actually depends on, and which the kernel `wait4`
//! path used to get wrong:
//!
//!   1. `fork()` returns the child pid to the parent and 0 to the child, the
//!      parent can `waitpid()` the child, and the wait status decodes
//!      correctly through `WIFEXITED`/`WEXITSTATUS` — the kernel must return
//!      the reaped pid and encode the status as `(code & 0xff) << 8`, not the
//!      raw exit code;
//!   2. the child's heap allocator is usable after fork (the atfork lock
//!      handoff must not leave it wedged);
//!   3. `pthread_atfork()` prepare/parent/child handlers fire in the right
//!      process at the right time;
//!   4. status flags (O_NONBLOCK) belong to the open file: `statusflags.rs`.
//!
//! Parent/child communication uses a `MAP_SHARED` page rather than a pipe: it
//! needs no blocking I/O (the child writes, exits, and the parent reads only
//! after `waitpid` has reaped it — the exit is the synchronisation point), and
//! MAP_SHARED-across-fork is itself proven by memtest. The child is identified
//! by `fork() == 0`, exactly as every POSIX program does (and as memtest
//! does); the child records what it observed in shared memory and the parent
//! verifies it after reaping, so a regression is a failed assertion, never a
//! hang.
//!
//! Initializes via musl crt1 -> main (same as pthreadtest/timertest/sigtest/
//! polltest) so TLS is set up — errno, the allocator, and atfork all need it.
//!
//! Each check prints "<name>: PASS" or "<name>: FAIL" to the serial console;
//! `fork_main` returns the number of failures as the exit code.
//!
//! Status: green on aarch64. On x86_64 it currently FAILS, but not because of
//! anything tested here — it reproduces a pre-existing bug where the old libc's
//! `fork()` wrapper returns a corrupted (nonzero) value to the child. The
//! kernel clone path is correct on x86_64 (memtest and a raw `clone(SIGCHLD)`
//! syscall both give the child 0, and the kernel writes rax=0 into the child's
//! frame); the corruption is in the old libc's userspace fork() tail and is
//! timing-sensitive. This suite gives that hazard a deterministic repro on
//! x86_64 while locking in correct behaviour on aarch64.

#![no_std]
#![no_main]
#![feature(c_variadic)]
#![allow(non_camel_case_types)]

#[path = "../../muslrt/rt.rs"]
mod rt;
mod statusflags;

use core::ffi::c_void;
use core::sync::atomic::{AtomicU32, Ordering};

type c_int = i32;
type pid_t = i32;
type size_t = usize;

const PROT_READ:     c_int = 1;
const PROT_WRITE:    c_int = 2;
const MAP_SHARED:    c_int = 0x01;
const MAP_ANONYMOUS: c_int = 0x20;
const PAGE:          size_t = 4096;

// WEXITSTATUS / WIFEXITED on the musl/Linux wait-status encoding: a normal
// exit is `(code & 0xff) << 8`, and the low 7 bits are a terminating signal
// (0 ⇒ exited normally).
fn wifexited(status: c_int) -> bool { (status & 0x7f) == 0 }
fn wexitstatus(status: c_int) -> c_int { (status >> 8) & 0xff }

extern "C" {

    pub fn puts(s: *const u8) -> i32;
    pub fn write(fd: c_int, buf: *const c_void, count: size_t) -> isize;
    pub fn _exit(status: c_int) -> !;

    pub fn fork() -> pid_t;
    pub fn waitpid(pid: pid_t, stat_loc: *mut c_int, options: c_int) -> pid_t;

    pub fn mmap(addr: *mut c_void, len: size_t, prot: c_int, flags: c_int,
                fd: c_int, offset: i64) -> *mut c_void;
    pub fn munmap(addr: *mut c_void, len: size_t) -> c_int;
    pub fn madvise(addr: *mut c_void, len: size_t, advice: c_int) -> c_int;

    pub fn malloc(size: size_t) -> *mut c_void;
    pub fn free(ptr: *mut c_void);

    pub fn read(fd: c_int, buf: *mut c_void, count: size_t) -> isize;
    pub fn pipe(fds: *mut c_int) -> c_int;
    pub fn open(path: *const u8, flags: c_int, ...) -> c_int;
    pub fn fcntl(fd: c_int, cmd: c_int, ...) -> c_int;
    pub fn execve(path: *const u8, argv: *const *const u8, envp: *const *const u8) -> c_int;
    pub fn close(fd: c_int) -> c_int;
    pub fn mprotect(addr: *mut c_void, len: size_t, prot: c_int) -> c_int;
    pub fn ftruncate(fd: c_int, len: i64) -> c_int;
    pub fn pwrite(fd: c_int, buf: *const c_void, n: size_t, off: i64) -> isize;
    pub fn unlink(path: *const u8) -> c_int;
    pub fn usleep(usec: u32) -> c_int;
    pub fn clock_gettime(clk: c_int, tp: *mut timespec) -> c_int;
    pub fn pthread_create(
        thread: *mut *mut c_void,
        attr: *const c_void,
        start_routine: extern "C" fn(*mut c_void) -> *mut c_void,
        arg: *mut c_void,
    ) -> c_int;
    pub fn pthread_join(thread: *mut c_void, retval: *mut *mut c_void) -> c_int;
    pub fn socketpair(domain: c_int, ty: c_int, proto: c_int, sv: *mut c_int) -> c_int;

    pub fn pthread_atfork(
        prepare: Option<extern "C" fn()>,
        parent: Option<extern "C" fn()>,
        child: Option<extern "C" fn()>,
    ) -> c_int;
}

// ── Assembly entry point (identical to polltest's) ───────────────────────────



#[no_mangle]
pub unsafe extern "C" fn main(_argc: i32, _argv: *mut *mut u8, _envp: *mut *mut u8) -> i32 {
    let mut failures = 0;

    // Re-exec target of clone_files_exec_unshares.
    if _argc > 1 { return match *(*_argv.add(1)).add(2) {
        b's' => exec_share_image(),
        // `thread_exec_own_table`: the descriptor of the thread's table, and not the one of the process's.
        b'o' => if fcntl(OWN_FD, F_GETFD) < 0 { 1 } else if fcntl(OWN_FD + 1, F_GETFD) >= 0 { 2 } else { 0 },
        b'k' => { let r = exec_kept_image(*_argv.add(2)); if r != 0 { r } else { exec_share_image() } }
        _ => 0,
    }; }

    if !test_fork_return_and_waitpid() { failures += 1; }
    if !test_child_malloc_after_fork() { failures += 1; }
    if !test_pthread_atfork_hooks_run() { failures += 1; }
    if !test_cow_isolation() { failures += 1; }
    if !test_cow_kernel_write() { failures += 1; }
    if !test_cow_runs() { failures += 1; }
    if !test_madv_dontfork() { failures += 1; }
    if !test_madv_wipeonfork() { failures += 1; }
    if !test_cow_threads_fork() { failures += 1; }
    if !test_cow_socket_fork() { failures += 1; }
    if !test_cow_fork_cost() { failures += 1; }
    if !test_cow_leak() { failures += 1; }
    if !test_forkskip_cases() { failures += 1; }

    failures += statusflags::run();
    if !test_clone_files_shared() { failures += 1; }
    if !test_clone_files_vfork_setns() { failures += 1; }
    if !test_clone_files_exec_unshares() { failures += 1; }
    if !test_clone_files_separate() { failures += 1; }
    if !test_clone_files_exec_share() { failures += 1; }
    if !test_clone_files_exec_io() { failures += 1; }
    if !test_clone_files_record_locks() { failures += 1; }
    if !test_thread_exec_own_table() { failures += 1; }
    if !test_scm_inflight_sibling_kill() { failures += 1; }
    if !test_failing_syscall_odd_args() { failures += 1; }
    if !test_clone_files_socket_shared() { failures += 1; }
    if !test_clone_files_close_visible() { failures += 1; }
    if !test_clone_files_epoll_shared() { failures += 1; }
    if !test_clone_files_netlink_netns() { failures += 1; }
    if !test_sigwait_kill() { failures += 1; }
    if !test_tcp_info() { failures += 1; }
    if !test_sigwait_kill_pidns() { failures += 1; }
    if !test_clone_parent() { failures += 1; }
    if !test_clone_parent_init() { failures += 1; }

    puts(b"--- forktest done ---\n\0".as_ptr());
    failures
}

#[panic_handler]
fn panic(_info: &core::panic::PanicInfo) -> ! {
    unsafe { _exit(134); }
}

// ── Helpers ──────────────────────────────────────────────────────────────────

unsafe fn report(name: &[u8], passed: bool) -> bool {
    // One write(): a kernel console line must not splice into the verdict.
    let mut vline = [0u8; 160];
    let vn = (name.len() - 1).min(140);
    vline[..vn].copy_from_slice(&name[..vn]);
    let vsuf: &[u8] = if passed { b": PASS\n" } else { b": FAIL\n" };
    vline[vn..vn + 7].copy_from_slice(vsuf);
    write(1, vline.as_ptr() as *const c_void, vn + 7);
    passed
}

/// A one-page MAP_SHARED scratch area both fork halves can see. Returns null
/// on failure.
unsafe fn shared_page() -> *mut u8 {
    let p = mmap(core::ptr::null_mut(), PAGE, PROT_READ | PROT_WRITE,
                 MAP_SHARED | MAP_ANONYMOUS, -1, 0);
    if p as isize == -1 { core::ptr::null_mut() } else { p as *mut u8 }
}

// ── 1. fork() return value + waitpid + exit-status encoding ──────────────────
//
// The historical bug was in the kernel's wait path, not fork: `wait4`
// returned 0 instead of the child pid and wrote the raw exit code instead of
// the encoded wait status, so `WIFEXITED`/`WEXITSTATUS` misread every result.
// The child (fork() == 0) records that it ran via shared memory and exits 42;
// the parent then checks the pid it got, the reaped pid, and the decoded
// status.
//
// SHARED[0] = 1 once the child has run
unsafe fn test_fork_return_and_waitpid() -> bool {
    let name = b"fork_return_and_waitpid\0";
    let sh = shared_page();
    if sh.is_null() { return report(name, false); }
    *sh.add(0) = 0;

    let r = fork();
    if r == 0 {
        *sh.add(0) = 1;
        _exit(42);
    }
    if r < 0 { munmap(sh as *mut c_void, PAGE); return report(name, false); }

    let mut status: c_int = 0;
    let waited = waitpid(r, &mut status, 0);

    let child_ran = *sh.add(0) == 1;
    munmap(sh as *mut c_void, PAGE);

    let ok = child_ran                       // child actually executed
        && waited == r                       // waitpid returned the child pid
        && wifexited(status)                 // status decodes as a normal exit
        && wexitstatus(status) == 42;        // exit code propagated intact
    report(name, ok)
}

// ── 2. child heap allocator is usable after fork ─────────────────────────────
//
// fork() runs the allocator's atfork handlers around the raw clone so the
// global malloc lock is released in both processes. If that handoff is wrong
// the child's first malloc() can deadlock or corrupt; here the child performs
// a real allocation and records success in shared memory.
unsafe fn test_child_malloc_after_fork() -> bool {
    let name = b"child_malloc_after_fork\0";
    let sh = shared_page();
    if sh.is_null() { return report(name, false); }
    *sh.add(0) = 0;

    let r = fork();
    if r == 0 {
        let p = malloc(256);
        let ok = if p.is_null() {
            0u8
        } else {
            // Touch every byte so a bogus pointer faults here, not silently.
            core::ptr::write_bytes(p as *mut u8, 0xAB, 256);
            let last = *(p as *const u8).add(255);
            free(p);
            if last == 0xAB { 1u8 } else { 0u8 }
        };
        *sh.add(0) = ok;
        _exit(0);
    }
    if r < 0 { munmap(sh as *mut c_void, PAGE); return report(name, false); }
    let mut status: c_int = 0;
    waitpid(r, &mut status, 0);
    let ok = *sh.add(0) == 1;
    munmap(sh as *mut c_void, PAGE);
    report(name, ok)
}

// ── 3. pthread_atfork prepare/parent/child handlers ──────────────────────────
//
// prepare handlers run in the forking process before the fork (so both the
// parent and, via copy-on-write, the child observe PREPARE==1); the parent
// handler runs only in the parent, the child handler only in the child. The
// child records its own counters in shared memory.
//
// SHARED[0..4] child's PREPARE, [4..8] child's PARENT, [8..12] child's CHILD
static PREPARE: AtomicU32 = AtomicU32::new(0);
static PARENT: AtomicU32 = AtomicU32::new(0);
static CHILD: AtomicU32 = AtomicU32::new(0);

extern "C" fn on_prepare() { PREPARE.fetch_add(1, Ordering::SeqCst); }
extern "C" fn on_parent() { PARENT.fetch_add(1, Ordering::SeqCst); }
extern "C" fn on_child() { CHILD.fetch_add(1, Ordering::SeqCst); }

unsafe fn test_pthread_atfork_hooks_run() -> bool {
    let name = b"pthread_atfork_hooks_run\0";

    if pthread_atfork(Some(on_prepare), Some(on_parent), Some(on_child)) != 0 {
        return report(name, false);
    }

    let sh = shared_page();
    if sh.is_null() { return report(name, false); }
    for i in 0..12 { *sh.add(i) = 0; }

    let r = fork();
    if r == 0 {
        let v = [
            PREPARE.load(Ordering::SeqCst) as i32,
            PARENT.load(Ordering::SeqCst) as i32,
            CHILD.load(Ordering::SeqCst) as i32,
        ];
        for (i, x) in v.iter().enumerate() {
            core::ptr::copy_nonoverlapping(x.to_le_bytes().as_ptr(), sh.add(i * 4), 4);
        }
        _exit(0);
    }
    if r < 0 { munmap(sh as *mut c_void, PAGE); return report(name, false); }
    let mut status: c_int = 0;
    waitpid(r, &mut status, 0);

    let rd = |off: usize| -> i32 {
        let mut b = [0u8; 4];
        core::ptr::copy_nonoverlapping(sh.add(off), b.as_mut_ptr(), 4);
        i32::from_le_bytes(b)
    };
    let (child_prepare, child_parent, child_child) = (rd(0), rd(4), rd(8));

    let parent_prepare = PREPARE.load(Ordering::SeqCst) as i32;
    let parent_parent = PARENT.load(Ordering::SeqCst) as i32;
    let parent_child = CHILD.load(Ordering::SeqCst) as i32;
    munmap(sh as *mut c_void, PAGE);

    let ok =
        // child inherited the prepare that ran in the parent, ran its own
        // child handler, and never ran the parent handler.
        child_prepare == 1 && child_child == 1 && child_parent == 0
        // parent ran prepare and its parent handler, never the child handler.
        && parent_prepare == 1 && parent_parent == 1 && parent_child == 0;
    report(name, ok)
}

// ── 4. Copy-on-write of writable private memory ─────────────────────────────
//
// fork() shares writable private pages copy-on-write instead of copying them
// up front. These cases pin the semantics that must survive that: each side
// sees its own writes and never the other's (both directions), a kernel store
// into a still-shared page (read(2) into a heap buffer, the wait status) lands
// only in the caller's copy, and sibling threads writing through fork do not
// lose stores. The last case prints the fork cost for a large resident heap.

#[repr(C)]
pub struct timespec { pub tv_sec: i64, pub tv_nsec: i64 }
const MAP_PRIVATE: c_int = 0x02;
const CLOCK_MONOTONIC: c_int = 1;

unsafe fn now_us() -> u64 {
    let mut ts = timespec { tv_sec: 0, tv_nsec: 0 };
    clock_gettime(CLOCK_MONOTONIC, &mut ts);
    ts.tv_sec as u64 * 1_000_000 + ts.tv_nsec as u64 / 1000
}

unsafe fn private_region(len: size_t) -> *mut u8 {
    let p = mmap(core::ptr::null_mut(), len, PROT_READ | PROT_WRITE,
                 MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    if p as isize == -1 { core::ptr::null_mut() } else { p as *mut u8 }
}

unsafe fn fill(p: *mut u8, len: size_t, seed: u32) {
    let w = p as *mut u32;
    for i in 0..len / 4 { w.add(i).write_volatile(seed ^ (i as u32).wrapping_mul(2654435761)); }
}

unsafe fn check(p: *const u8, len: size_t, seed: u32) -> bool {
    let w = p as *const u32;
    for i in 0..len / 4 {
        if w.add(i).read_volatile() != seed ^ (i as u32).wrapping_mul(2654435761) { return false; }
    }
    true
}

unsafe fn wait_exit_code(pid: pid_t) -> c_int {
    let mut st: c_int = -1;
    if waitpid(pid, &mut st, 0) != pid || !wifexited(st) { return -1; }
    wexitstatus(st)
}

// SHARED[0]: parent → child "parent has finished writing"
unsafe fn test_cow_isolation() -> bool {
    let name = b"cow_isolation\0";
    const LEN: size_t = 16 << 20;
    let sh = shared_page();
    let p = private_region(LEN);
    if sh.is_null() || p.is_null() { return report(name, false); }
    fill(p, LEN, 0x1111_1111);
    let flag = sh as *mut u32;
    flag.write_volatile(0);
    let pid = fork();
    if pid == 0 {
        // Wait for the parent's post-fork writes, then the original must
        // still be what this child sees; then write our own and re-check.
        let mut spins = 0;
        while flag.read_volatile() == 0 && spins < 5000 { usleep(1000); spins += 1; }
        let mut code = 0;
        if !check(p, LEN, 0x1111_1111) { code |= 1; }
        fill(p, LEN, 0x2222_2222);
        if !check(p, LEN, 0x2222_2222) { code |= 2; }
        _exit(code);
    }
    if pid < 0 { return report(name, false); }
    // Parent writes half the pages while the child still shares them.
    fill(p, LEN / 2, 0x3333_3333);
    flag.write_volatile(1);
    let code = wait_exit_code(pid);
    let ok = code == 0
        && check(p, LEN / 2, 0x3333_3333)
        // the untouched half must be the original, not the child's 0x2222
        && { let q = p.add(LEN / 2) as *const u32;
             let mut good = true;
             for i in 0..(LEN / 2) / 4 {
                 let j = i + (LEN / 2) / 4;
                 if q.add(i).read_volatile() != 0x1111_1111 ^ (j as u32).wrapping_mul(2654435761) { good = false; break; }
             }
             good };
    munmap(p as *mut c_void, LEN);
    munmap(sh as *mut c_void, PAGE);
    report(name, ok)
}

// Free buddy pages from /proc/kmemstat ("free_pages N" line), or -1.
unsafe fn free_pages() -> i64 {
    let fd = open(b"/proc/kmemstat\0".as_ptr(), 0);
    if fd < 0 { return -1; }
    let mut buf = [0u8; 4096];
    let n = read(fd, buf.as_mut_ptr() as *mut c_void, buf.len());
    close(fd);
    if n <= 0 { return -1; }
    let b = &buf[..n as usize];
    let key = b"free_pages ";
    let mut i = 0;
    while i + key.len() < b.len() {
        if &b[i..i + key.len()] == key && (i == 0 || b[i - 1] == b'\n') {
            let mut v: i64 = 0;
            let mut j = i + key.len();
            while j < b.len() && b[j].is_ascii_digit() { v = v * 10 + (b[j] - b'0') as i64; j += 1; }
            return v;
        }
        i += 1;
    }
    -1
}

// CoW fault leak: when both owners write the same shared page at the same
// time, the faulting side's reference drop raced the other owner's
// `unref_or_free`; `pageref::dec` then left the last owner's frame unreferenced
// and never freed. Fork and write every page from BOTH sides, in a loop; the
// free page count must come back to the baseline.
unsafe fn test_cow_leak() -> bool {
    let name = b"cow_leak\0";
    const LEN: size_t = 1 << 20; // 256 pages per iteration
    const ITERS: usize = 200;
    let sh = shared_page();
    if sh.is_null() { return report(name, false); }
    let flag = sh as *mut u32;
    // Warm up (heap, page tables) so the baseline excludes one-time growth.
    usleep(100_000);
    let base = free_pages();
    if base < 0 { puts(b"cow_leak: no /proc/kmemstat free_pages\n\0".as_ptr()); return report(name, false); }
    let mut ok = true;
    for it in 0..ITERS {
        let p = private_region(LEN);
        if p.is_null() { ok = false; break; }
        fill(p, LEN, 0x5555_5555);
        flag.write_volatile(0);
        let pid = fork();
        if pid == 0 {
            while flag.read_volatile() == 0 { }
            // Odd iterations: exit at once, so the child drops its references while the
            // parent is mid-sweep and the parent's CoW copy finds the frame already
            // released by the other owner (the `dec` leak); even: copy the pages too.
            if it & 1 == 1 { _exit(0); }
            fill(p, LEN, 0x6666_6666);
            _exit(if check(p, LEN, 0x6666_6666) { 0 } else { 1 });
        }
        if pid < 0 { ok = false; break; }
        flag.write_volatile(1);
        fill(p, LEN, 0x7777_7777);
        if !check(p, LEN, 0x7777_7777) || wait_exit_code(pid) != 0 { ok = false; break; }
        munmap(p as *mut c_void, LEN);
    }
    munmap(sh as *mut c_void, PAGE);
    usleep(200_000); // deferred TLB-flush frees land
    let after = free_pages();
    {
        let mut buf = [0u8; 40];
        let pre = b"cow_leak: lost pages ";
        buf[..pre.len()].copy_from_slice(pre);
        let mut n = pre.len();
        let mut v = (base - after).max(0) as u64;
        let mut d = [0u8; 20]; let mut k = 0;
        if v == 0 { d[0] = b'0'; k = 1; }
        while v > 0 { d[k] = b'0' + (v % 10) as u8; v /= 10; k += 1; }
        while k > 0 { k -= 1; buf[n] = d[k]; n += 1; }
        buf[n] = b'\n'; n += 1;
        write(1, buf.as_ptr() as *const c_void, n);
    }
    // A leak is ~128+ pages per iteration; allow slack for unrelated kernel growth.
    let lost = base - after;
    if lost > 512 {
        puts(b"cow_leak: free page count did not return to baseline\n\0".as_ptr());
        ok = false;
    }
    report(name, ok)
}

// MADV_DONTFORK / MADV_DOFORK (Linux): a DONTFORK range is absent in the child
// (a kernel read of it faults with EFAULT, via write(2) to a pipe), DOFORK
// restores inheritance, the rest of the region stays copy-on-write private,
// and the parent keeps every page. A DONTFORK range is not a MAP_SHARED one.
unsafe fn test_madv_dontfork() -> bool {
    let name = b"madv_dontfork\0";
    const MADV_DONTFORK: c_int = 10;
    const MADV_DOFORK: c_int = 11;
    const LEN: size_t = 4 * PAGE;
    let p = private_region(LEN);
    if p.is_null() { return report(name, false); }
    fill(p, LEN, 0x5151_5151);
    let mut ok = madvise(p.add(PAGE) as *mut c_void, 2 * PAGE, MADV_DONTFORK) == 0
        && madvise(p.add(2 * PAGE) as *mut c_void, PAGE, MADV_DOFORK) == 0
        // unaligned address: EINVAL
        && madvise(p.add(1) as *mut c_void, PAGE, MADV_DONTFORK) == -1;
    let mut fds = [0 as c_int; 2];
    if pipe(fds.as_mut_ptr()) != 0 { return report(name, false); }
    let pid = fork();
    if pid == 0 {
        let probe = |off: usize| -> isize { write(fds[1], p.add(off) as *const c_void, 1) };
        let mut code = 0;
        if probe(0) != 1 { code |= 1; }
        if probe(PAGE) != -1 { code |= 2; }       // DONTFORK page: not inherited
        if probe(2 * PAGE) != 1 { code |= 4; }    // DOFORK restored it
        if probe(3 * PAGE) != 1 { code |= 8; }
        // CoW on an inherited page stays private to the child.
        p.write_volatile(0x77);
        _exit(code);
    }
    if pid < 0 { return report(name, false); }
    let code = wait_exit_code(pid);
    close(fds[0]); close(fds[1]);
    ok = ok && code == 0
        && check(p, LEN, 0x5151_5151);
    munmap(p as *mut c_void, LEN);
    report(name, ok)
}

// Fork maps consecutive shared pages in runs. Runs of every length around the run size, cut by pages nobody touched, by a
// page without access rights in between and by the end of a page table (2 MiB): the child finds every page in its place, a
// hole reads as zeros, and what one side writes afterwards the other does not see. A shared mapping next to it stays shared.
unsafe fn test_cow_runs() -> bool {
    let name = b"cow_runs\0";
    const N: usize = 1100; // over two ends of a page table
    let p = private_region(N * PAGE);
    let s = mmap(core::ptr::null_mut(), N * PAGE, 3, 0x21, -1, 0) as *mut u8; // MAP_SHARED | MAP_ANONYMOUS
    if p.is_null() || s as isize == -1 { return report(name, false); }
    // Runs of 1, 2, .. 45 touched pages with one untouched page after each.
    let mut there = [false; N];
    let (mut i, mut len) = (0usize, 1usize);
    while i < N {
        for k in i..(i + len).min(N) { there[k] = true; }
        i += len + 1;
        len += 1;
    }
    let word = |b: *mut u8, i: usize| b.add(i * PAGE + (i % 500) * 8) as *mut u64;
    for i in 0..N { if there[i] {
        word(p, i).write_volatile(0xC0_0000 + i as u64);
        word(s, i).write_volatile(0x5A_0000 + i as u64);
    } }
    const SHUT: usize = 1000; // inside a run
    let mut ok = there[SHUT - 1] && there[SHUT] && there[SHUT + 1] && mprotect(p.add(SHUT * PAGE) as *mut c_void, PAGE, 0) == 0;
    let want = |i: usize, base: u64| if there[i] { base + i as u64 } else { 0 };
    // Twice: the first fork converts the mapping, the second finds it shared page by page already.
    for round in 0..2u64 {
        let pid = fork();
        if pid == 0 {
            if mprotect(p.add(SHUT * PAGE) as *mut c_void, PAGE, 3) != 0 { _exit(1); }
            for i in 0..N { if word(p, i).read_volatile() != want(i, 0xC0_0000) { _exit(2); } }
            for i in 0..N { if there[i] && word(s, i).read_volatile() != 0x5A_0000 + i as u64 + round { _exit(3); } }
            for i in 0..N { word(p, i).write_volatile(7); if there[i] { word(s, i).write_volatile(0x5A_0000 + i as u64 + round + 1); } }
            _exit(0);
        }
        ok = pid > 0 && wait_exit_code(pid) == 0 && ok;
        for i in 0..N { if there[i] {
            if i != SHUT && word(p, i).read_volatile() != want(i, 0xC0_0000) { ok = false; }
            if word(s, i).read_volatile() != 0x5A_0000 + i as u64 + round + 1 { ok = false; }
        } }
    }
    // The parent's side: its writes after a fork do not reach a child that has not looked yet.
    let mut fds = [0 as c_int; 2];
    if pipe(fds.as_mut_ptr()) != 0 { return report(name, false); }
    let pid = fork();
    if pid == 0 {
        let mut b = 0u8;
        if read(fds[0], &mut b as *mut u8 as *mut c_void, 1) != 1 { _exit(1); }
        for i in 0..N { if i != SHUT && word(p, i).read_volatile() != want(i, 0xC0_0000) { _exit(2); } }
        _exit(0);
    }
    for i in 0..N { if i != SHUT { word(p, i).write_volatile(8); } }
    ok = write(fds[1], b"x".as_ptr() as *const c_void, 1) == 1 && ok;
    ok = pid > 0 && wait_exit_code(pid) == 0 && ok;
    close(fds[0]);
    close(fds[1]);
    munmap(p as *mut c_void, N * PAGE);
    munmap(s as *mut c_void, N * PAGE);
    report(name, ok)
}

// MADV_WIPEONFORK / MADV_KEEPONFORK (Linux): the child reads zeros there and can write; the parent keeps every byte. The mark
// goes on to a grandchild. Shared memory is refused.
unsafe fn test_madv_wipeonfork() -> bool {
    let name = b"madv_wipeonfork\0";
    const LEN: size_t = 4 * PAGE;
    let p = private_region(LEN);
    if p.is_null() { return report(name, false); }
    fill(p, LEN, 0x5151_5151);
    let s = mmap(core::ptr::null_mut(), PAGE, 3, 0x21, -1, 0); // MAP_SHARED | MAP_ANONYMOUS
    let mut ok = madvise(p.add(PAGE) as *mut c_void, 2 * PAGE, 18) == 0
        && madvise(p.add(2 * PAGE) as *mut c_void, PAGE, 19) == 0
        && madvise(s, PAGE, 18) == -1;
    let byte = |pg: usize| p.add(pg * PAGE).read_volatile();
    let pid = fork();
    if pid == 0 {
        if byte(0) != 0x51 || byte(1) != 0 || byte(2) != 0x51 || byte(3) != 0x51 { _exit(1); }
        p.add(PAGE).write_volatile(9);
        let again = fork();
        if again == 0 { _exit((byte(1) != 0) as c_int); }
        _exit(if again > 0 && wait_exit_code(again) == 0 && byte(1) == 9 { 0 } else { 2 });
    }
    ok = pid > 0 && wait_exit_code(pid) == 0 && ok && check(p, LEN, 0x5151_5151);
    munmap(p as *mut c_void, LEN);
    munmap(s, PAGE);
    report(name, ok)
}

// The kernel writes into user memory through the page tables (read(2), wait
// status, signal frames). Into a page still shared copy-on-write, that store
// must break the sharing first, exactly as a user store would.
unsafe fn test_cow_kernel_write() -> bool {
    let name = b"cow_kernel_write\0";
    const LEN: size_t = 64 * 1024;
    let p = private_region(LEN);
    let buf = malloc(LEN) as *mut u8;
    if p.is_null() || buf.is_null() { return report(name, false); }
    fill(p, LEN, 0x4444_4444);
    fill(buf, LEN, 0x5555_5555);
    let mut fds = [0 as c_int; 2];
    if pipe(fds.as_mut_ptr()) != 0 { return report(name, false); }
    let pid = fork();
    if pid == 0 {
        // Child: read the pipe straight into the shared pages.
        close(fds[1]);
        let mut got = 0usize;
        while got < 8192 {
            let n = read(fds[0], p.add(got) as *mut c_void, 8192 - got);
            if n <= 0 { break; }
            got += n as usize;
        }
        let mut got2 = 0usize;
        while got2 < 4096 {
            let n = read(fds[0], buf.add(got2) as *mut c_void, 4096 - got2);
            if n <= 0 { break; }
            got2 += n as usize;
        }
        let ok = got == 8192 && got2 == 4096 && *p == 0xEE && *p.add(8191) == 0xEE && *buf == 0xEE;
        _exit(if ok { 0 } else { 1 });
    }
    if pid < 0 { return report(name, false); }
    close(fds[0]);
    let junk = [0xEEu8; 4096];
    for _ in 0..3 { write(fds[1], junk.as_ptr() as *const c_void, 4096); }
    close(fds[1]);
    let code = wait_exit_code(pid);
    let ok = code == 0 && check(p, LEN, 0x4444_4444) && check(buf, LEN, 0x5555_5555);
    munmap(p as *mut c_void, LEN);
    free(buf as *mut c_void);
    report(name, ok)
}

// Sibling threads keep storing into private memory while another thread
// forks over and over (the brush/tokio shape). A lost or misdirected store
// shows up as a mismatch between a thread's register-held counter and its
// memory copy.
#[repr(C)]
struct Hammer { stop: AtomicU32, bad: AtomicU32, slots: [u64; 4 * 512] }

extern "C" fn hammer(arg: *mut c_void) -> *mut c_void {
    unsafe {
        let (h, idx) = *(arg as *const (*mut Hammer, usize));
        // each thread owns a distinct page-sized stride inside `slots`
        let slot = (*h).slots.as_mut_ptr().add(idx * 512);
        let mut n: u64 = 0;
        while (*h).stop.load(Ordering::Relaxed) == 0 {
            n += 1;
            slot.write_volatile(n);
            if slot.read_volatile() != n { (*h).bad.fetch_add(1, Ordering::Relaxed); }
            // stack writes too
            let mut local = [0u64; 64];
            for (i, v) in local.iter_mut().enumerate() { core::ptr::write_volatile(v, n + i as u64); }
            for (i, v) in local.iter().enumerate() {
                if core::ptr::read_volatile(v) != n + i as u64 { (*h).bad.fetch_add(1, Ordering::Relaxed); }
            }
        }
    }
    core::ptr::null_mut()
}

unsafe fn test_cow_threads_fork() -> bool {
    let name = b"cow_threads_fork\0";
    let h = private_region(core::mem::size_of::<Hammer>() + PAGE) as *mut Hammer;
    if h.is_null() { return report(name, false); }
    (*h).stop.store(0, Ordering::Relaxed);
    (*h).bad.store(0, Ordering::Relaxed);
    let mut args = [(h, 0usize), (h, 1), (h, 2)];
    let mut th = [core::ptr::null_mut::<c_void>(); 3];
    for i in 0..3 {
        if pthread_create(&mut th[i], core::ptr::null(), hammer, &mut args[i] as *mut _ as *mut c_void) != 0 {
            return report(name, false);
        }
    }
    let mut child_fail = 0;
    for _ in 0..40 {
        let pid = fork();
        if pid == 0 {
            // Child scribbles over every slot; the parent must never see it.
            let s = (*h).slots.as_mut_ptr();
            for i in 0..4 * 512 { s.add(i).write_volatile(0xDEAD_BEEF); }
            _exit(0);
        }
        if pid < 0 || wait_exit_code(pid) != 0 { child_fail += 1; }
    }
    (*h).stop.store(1, Ordering::Relaxed);
    for i in 0..3 { pthread_join(th[i], core::ptr::null_mut()); }
    let s = (*h).slots.as_ptr();
    let mut scribbled = false;
    for i in 0..3 { if s.add(i * 512).read_volatile() == 0xDEAD_BEEF { scribbled = true; } }
    let ok = child_fail == 0 && (*h).bad.load(Ordering::Relaxed) == 0 && !scribbled;
    report(name, ok)
}

// Fork cost with 128 MiB of resident private memory. Not a pass/fail
// threshold — the line is the measurement (plus the kernel's [FORK] line).
unsafe fn test_cow_fork_cost() -> bool {
    let name = b"cow_fork_cost\0";
    const LEN: size_t = 128 << 20;
    let p = private_region(LEN);
    if p.is_null() { return report(name, false); }
    for i in (0..LEN).step_by(PAGE) { p.add(i).write_volatile(i as u8 | 1); }
    let mut total = 0u64;
    let mut worst = 0u64;
    let mut ok = true;
    for _ in 0..5 {
        let t0 = now_us();
        let pid = fork();
        if pid == 0 { _exit(0); }
        let dt = now_us() - t0;
        if pid < 0 || wait_exit_code(pid) != 0 { ok = false; }
        total += dt;
        if dt > worst { worst = dt; }
    }
    let mut line = [0u8; 96];
    let mut n = 0;
    for &b in b"cow_fork_cost: 128MiB resident, fork avg_us=" { line[n] = b; n += 1; }
    n += fmt_u64(&mut line[n..], total / 5);
    for &b in b" worst_us=" { line[n] = b; n += 1; }
    n += fmt_u64(&mut line[n..], worst);
    line[n] = b'\n'; n += 1;
    write(1, line.as_ptr() as *const c_void, n);
    munmap(p as *mut c_void, LEN);
    report(name, ok)
}

fn fmt_u64(out: &mut [u8], mut v: u64) -> usize {
    let mut tmp = [0u8; 20];
    let mut n = 0;
    loop { tmp[n] = b'0' + (v % 10) as u8; n += 1; v /= 10; if v == 0 { break; } }
    for i in 0..n { out[i] = tmp[n - 1 - i]; }
    n
}

// A writer thread streams counters through a unix socketpair (and a pipe)
// into a reader thread's heap buffer while the main thread forks over and
// over — the compositor shape: kernel stores into a recv buffer that fork
// keeps making copy-on-write again. Any lost or misdirected kernel store
// shows up as a gap in the counter sequence.
#[repr(C)]
struct Stream { fd_w: c_int, fd_r: c_int, n: u32, bad: AtomicU32, done: AtomicU32, buf: *mut u32, wbuf: *mut u32 }

extern "C" fn stream_writer(arg: *mut c_void) -> *mut c_void {
    unsafe {
        let st = arg as *mut Stream;
        let w = (*st).wbuf;
        let mut next = 0u32;
        while next < (*st).n {
            for i in 0..16 { w.add(i).write_volatile(next + i as u32); }
            let mut off = 0usize;
            while off < 64 {
                let r = write((*st).fd_w, (w as *const u8).add(off) as *const c_void, 64 - off);
                if r <= 0 { (*st).bad.fetch_add(1000, Ordering::Relaxed); return core::ptr::null_mut(); }
                off += r as usize;
            }
            next += 16;
        }
    }
    core::ptr::null_mut()
}

extern "C" fn stream_reader(arg: *mut c_void) -> *mut c_void {
    unsafe {
        let st = arg as *mut Stream;
        let b = (*st).buf;
        let mut expect = 0u32;
        let mut have = 0usize; // bytes buffered in b
        while expect < (*st).n {
            let r = read((*st).fd_r, (b as *mut u8).add(have) as *mut c_void, 4096 - have);
            if r <= 0 { (*st).bad.fetch_add(1000, Ordering::Relaxed); break; }
            have += r as usize;
            let words = have / 4;
            for i in 0..words {
                let got = b.add(i).read_volatile();
                if got != expect {
                    if (*st).bad.fetch_add(1, Ordering::Relaxed) < 3 {
                        let mut line = [0u8; 128];
                        let mut n = 0;
                        for &c in b"  stream mismatch: word=" { line[n] = c; n += 1; }
                        n += fmt_u64(&mut line[n..], i as u64);
                        for &c in b" expect=" { line[n] = c; n += 1; }
                        n += fmt_u64(&mut line[n..], expect as u64);
                        for &c in b" got=" { line[n] = c; n += 1; }
                        n += fmt_u64(&mut line[n..], got as u64);
                        line[n] = b'\n'; n += 1;
                        write(1, line.as_ptr() as *const c_void, n);
                    }
                }
                expect = expect.wrapping_add(1);
            }
            let rem = have % 4;
            if rem != 0 { core::ptr::copy((b as *const u8).add(words * 4), b as *mut u8, rem); }
            have = rem;
        }
        (*st).done.store(1, Ordering::Relaxed);
    }
    core::ptr::null_mut()
}

unsafe fn run_stream(fd_w: c_int, fd_r: c_int, mode: u32) -> (u32, u32) {
    let st = private_region(PAGE * 4) as *mut Stream;
    let bufs = private_region(PAGE * 4) as *mut u32;
    if st.is_null() || bufs.is_null() { return (1, 0); }
    (*st).fd_w = fd_w; (*st).fd_r = fd_r; (*st).n = 16 * 20000;
    (*st).bad.store(0, Ordering::Relaxed); (*st).done.store(0, Ordering::Relaxed);
    (*st).buf = bufs; (*st).wbuf = bufs.add(2048);
    if mode & 1 != 0 { (*st).wbuf = shared_page() as *mut u32; }
    if mode & 2 != 0 { (*st).buf = mmap(core::ptr::null_mut(), PAGE * 2, PROT_READ | PROT_WRITE,
                                         MAP_SHARED | MAP_ANONYMOUS, -1, 0) as *mut u32; }
    let mut tw = core::ptr::null_mut::<c_void>();
    let mut tr = core::ptr::null_mut::<c_void>();
    pthread_create(&mut tr, core::ptr::null(), stream_reader, st as *mut c_void);
    pthread_create(&mut tw, core::ptr::null(), stream_writer, st as *mut c_void);
    let mut forks = 0u32;
    while (*st).done.load(Ordering::Relaxed) == 0 && forks < 200 {
        let pid = fork();
        if pid == 0 {
            // touch the shared pages from the child side too
            let b = bufs as *mut u8;
            for i in (0..PAGE * 4).step_by(PAGE) { b.add(i).write_volatile(0x5A); }
            _exit(0);
        }
        if pid > 0 { wait_exit_code(pid); forks += 1; }
    }
    pthread_join(tw, core::ptr::null_mut());
    pthread_join(tr, core::ptr::null_mut());
    ((*st).bad.load(Ordering::Relaxed), forks)
}

unsafe fn test_cow_socket_fork() -> bool {
    let name = b"cow_socket_fork\0";
    let mut sv = [0 as c_int; 2];
    if socketpair(1 /* AF_UNIX */, 1 /* SOCK_STREAM */, 0, sv.as_mut_ptr()) != 0 { return report(name, false); }
    let (bad_s, forks_s) = run_stream(sv[0], sv[1], 0);
    for mode in 1..4u32 {
        let mut sv2 = [0 as c_int; 2];
        socketpair(1, 1, 0, sv2.as_mut_ptr());
        let (b, f) = run_stream(sv2[0], sv2[1], mode);
        let mut line = [0u8; 96];
        let mut n = 0;
        for &c in b"cow_socket_fork: mode=" { line[n] = c; n += 1; }
        n += fmt_u64(&mut line[n..], mode as u64);
        for &c in b" bad=" { line[n] = c; n += 1; }
        n += fmt_u64(&mut line[n..], b as u64);
        for &c in b" forks=" { line[n] = c; n += 1; }
        n += fmt_u64(&mut line[n..], f as u64);
        line[n] = b'\n'; n += 1;
        write(1, line.as_ptr() as *const c_void, n);
    }
    let mut pf = [0 as c_int; 2];
    if pipe(pf.as_mut_ptr()) != 0 { return report(name, false); }
    let (bad_p, forks_p) = run_stream(pf[1], pf[0], 0);
    let mut line = [0u8; 96];
    let mut n = 0;
    for &b in b"cow_socket_fork: sock_bad=" { line[n] = b; n += 1; }
    n += fmt_u64(&mut line[n..], bad_s as u64);
    for &b in b" pipe_bad=" { line[n] = b; n += 1; }
    n += fmt_u64(&mut line[n..], bad_p as u64);
    for &b in b" forks=" { line[n] = b; n += 1; }
    n += fmt_u64(&mut line[n..], (forks_s + forks_p) as u64);
    line[n] = b'\n'; n += 1;
    write(1, line.as_ptr() as *const c_void, n);
    report(name, bad_s == 0 && bad_p == 0)
}


// ── CLONE_FILES: parent and child share ONE fd table ─────────────────────────

#[cfg(target_arch = "aarch64")]
const NR_CLONE: i64 = 220;
#[cfg(target_arch = "x86_64")]
const NR_CLONE: i64 = 56;
#[cfg(target_arch = "aarch64")]
const NR_SETNS: i64 = 268;
#[cfg(target_arch = "x86_64")]
const NR_SETNS: i64 = 308;

#[cfg(target_arch = "aarch64")]
const NR_DUP3: i64 = 24;
#[cfg(target_arch = "x86_64")]
const NR_DUP3: i64 = 292;

const CLONE_FILES_FLAG: i64 = 0x400;
const SIGCHLD_N: i64 = 17;
const F_DUPFD: c_int = 0;
const F_GETFD: c_int = 1;
const CLONE_NEWNET_N: i64 = 0x4000_0000;
const NS_NET: &[u8] = b"/proc/self/ns/net\0";

/// clone(`flags`) with no new stack and no CLONE_VM: a fork-like child that
/// returns 0 into the caller's own code.
unsafe fn clone_plain(flags: i64) -> pid_t {
    rt::raw_syscall(NR_CLONE, [flags | SIGCHLD_N, 0, 0, 0, 0, 0]) as pid_t
}

/// clone(CLONE_VM|CLONE_VFORK|SIGCHLD|`flags`): the child shares the stack, so
/// it touches no memory — it opens `path` read-only and exits with the fd.
#[cfg(target_arch = "aarch64")]
unsafe fn vfork_open_child(path: *const u8, flags: i64) -> i64 {
    let r: i64;
    core::arch::asm!(
        "mov x9, x0",
        "mov x0, x1",
        "mov x1, #0", "mov x2, #0", "mov x3, #0", "mov x4, #0",
        "mov x8, #220",
        "svc #0",
        "cbnz x0, 2f",
        "mov x0, #-100", "mov x1, x9", "mov x2, #0", "mov x8, #56", "svc #0",
        "mov x8, #93", "svc #0",
        "2:",
        inout("x0") path as i64 => r,
        inout("x1") flags => _,
        out("x2") _, out("x3") _, out("x4") _, out("x8") _, out("x9") _,
        options(nostack),
    );
    r
}
#[cfg(target_arch = "x86_64")]
unsafe fn vfork_open_child(path: *const u8, flags: i64) -> i64 {
    let r: i64;
    core::arch::asm!(
        "mov r9, rdi",
        "mov rdi, rsi",
        "xor esi, esi", "xor edx, edx", "xor r10d, r10d", "xor r8d, r8d",
        "mov eax, 56",
        "syscall",
        "test rax, rax",
        "jnz 2f",
        "mov rdi, -100", "mov rsi, r9", "xor edx, edx", "mov eax, 257", "syscall",
        "mov rdi, rax", "mov eax, 60", "syscall",
        "2:",
        inout("rdi") path as i64 => _,
        inout("rsi") flags => _,
        out("rax") r,
        out("rdx") _, out("r10") _, out("r8") _, out("r9") _, out("rcx") _, out("r11") _,
        options(nostack),
    );
    r
}

unsafe fn reap_code(pid: pid_t) -> c_int {
    let mut st: c_int = 0;
    if waitpid(pid, &mut st, 0) != pid || !wifexited(st) { return -1; }
    wexitstatus(st)
}

/// Child opens a file, parent sees the fd after wait; parent closes an fd
/// the child then sees gone.
unsafe fn test_clone_files_shared() -> bool {
    let name = b"clone_files_shared\0";
    let pg = shared_page() as *mut AtomicU32;
    if pg.is_null() { return report(name, false); }
    (*pg).store(0, Ordering::SeqCst);
    let gone = pg.add(1);
    (*gone).store(0, Ordering::SeqCst);
    let q = open(b"/dev/null\0".as_ptr(), 0);       // closed by the parent
    let p = open(b"/dev/null\0".as_ptr(), 0);       // closed by the child
    if q < 0 || p < 0 { return report(name, false); }
    let pid = clone_plain(CLONE_FILES_FLAG);
    if pid < 0 { return report(name, false); }
    if pid == 0 {
        let n = open(b"/dev/null\0".as_ptr(), 0);
        (*pg).store(n as u32, Ordering::SeqCst);
        close(p);
        // Wait for the parent to close q, then it must be gone for us too.
        let mut spins = 0;
        while (*pg.add(2)).load(Ordering::SeqCst) == 0 && spins < 2000 { usleep(1000); spins += 1; }
        (*gone).store(if fcntl(q, F_GETFD) < 0 { 1 } else { 2 }, Ordering::SeqCst);
        _exit(0);
    }
    (*pg.add(2)).store(0, Ordering::SeqCst);
    // let the child open/close first
    let mut spins = 0;
    while (*pg).load(Ordering::SeqCst) == 0 && spins < 2000 { usleep(1000); spins += 1; }
    close(q);
    (*pg.add(2)).store(1, Ordering::SeqCst);
    let rc = reap_code(pid);
    let n = (*pg).load(Ordering::SeqCst) as c_int;
    let ok = rc == 0 && n > 0
        && fcntl(n, F_GETFD) >= 0          // child's open is visible
        && fcntl(p, F_GETFD) < 0           // child's close is visible
        && (*gone).load(Ordering::SeqCst) == 1; // parent's close is visible
    if !ok {
        let mut line = [0u8; 96];
        let mut k = 0;
        for &c in b"clone_files_shared: rc=" { line[k] = c; k += 1; }
        k += fmt_u64(&mut line[k..], rc as u64);
        for &c in b" n=" { line[k] = c; k += 1; }
        k += fmt_u64(&mut line[k..], n as u64);
        for &c in b" gone=" { line[k] = c; k += 1; }
        k += fmt_u64(&mut line[k..], (*gone).load(Ordering::SeqCst) as u64);
        line[k] = b'\n'; k += 1;
        write(1, line.as_ptr() as *const c_void, k);
    }
    report(name, ok)
}

/// The pasta pattern: a CLONE_VM|CLONE_VFORK|CLONE_FILES child opens the netns
/// fd, exits, and the parent setns()es through it.
unsafe fn test_clone_files_vfork_setns() -> bool {
    let name = b"clone_files_vfork_setns\0";
    let pid = vfork_open_child(NS_NET.as_ptr(), CLONE_FILES_FLAG | 0x100 | 0x4000 | SIGCHLD_N);
    if pid <= 0 { return report(name, false); }
    let fd = reap_code(pid as pid_t);
    let alive = fd > 0 && fcntl(fd, F_GETFD) >= 0;
    let r = if alive { rt::raw_syscall(NR_SETNS, [fd as i64, CLONE_NEWNET_N, 0, 0, 0, 0]) } else { -9 };
    report(name, alive && r == 0)
}

/// A shared-table child that execs gets a private copy: the close-on-exec
/// sweep must not close the parent's close-on-exec descriptors.
unsafe fn test_clone_files_exec_unshares() -> bool {
    let name = b"clone_files_exec_unshares\0";
    let a = open(b"/dev/null\0".as_ptr(), 0o2000000 /* O_CLOEXEC */);
    if a < 0 { return report(name, false); }
    let pid = clone_plain(CLONE_FILES_FLAG);
    if pid < 0 { return report(name, false); }
    if pid == 0 {
        let argv: [*const u8; 3] = [b"forktest\0".as_ptr(), b"--noop\0".as_ptr(), core::ptr::null()];
        let envp: [*const u8; 1] = [core::ptr::null()];
        execve(b"/bin/forktest\0".as_ptr(), argv.as_ptr(), envp.as_ptr());
        _exit(99);
    }
    let rc = reap_code(pid);
    let still = fcntl(a, F_GETFD) >= 0;
    close(a);
    report(name, rc == 0 && still)
}

const OWN_FD: c_int = 57;

extern "C" fn own_table_exec(_: *mut c_void) -> *mut c_void {
    unsafe {
        if sys(nr::UNSHARE, [CLONE_FILES_FLAG, 0, 0, 0, 0, 0]) != 0 { _exit(11); }
        // The table of the process has one of these, and the thread's the other.
        if close(OWN_FD + 1) != 0 { _exit(12); }
        let n = open(b"/dev/null\0".as_ptr(), 0);
        if n < 0 || sys(NR_DUP3, [n as i64, OWN_FD as i64, 0, 0, 0, 0]) != OWN_FD as i64 { _exit(13); }
        let argv: [*const u8; 3] = [b"forktest\0".as_ptr(), b"--own\0".as_ptr(), core::ptr::null()];
        let envp: [*const u8; 1] = [core::ptr::null()];
        execve(b"/bin/forktest\0".as_ptr(), argv.as_ptr(), envp.as_ptr());
        _exit(14)
    }
}

/// execve by a thread that isn't the leader and has a descriptor table of its own: the new image has that table.
unsafe fn test_thread_exec_own_table() -> bool {
    let name = b"thread_exec_own_table\0";
    let mut bad = 0;
    for _ in 0..10 {
        let c = fork();
        if c < 0 { return report(name, false); }
        if c == 0 {
            let n = open(b"/dev/null\0".as_ptr(), 0);
            if n < 0 || sys(NR_DUP3, [n as i64, OWN_FD as i64 + 1, 0, 0, 0, 0]) != OWN_FD as i64 + 1 { _exit(10); }
            let mut th = core::ptr::null_mut();
            if pthread_create(&mut th, core::ptr::null(), own_table_exec, core::ptr::null_mut()) != 0 { _exit(15); }
            loop { usleep(1000); }
        }
        if reap_code(c) != 0 { bad += 1; }
    }
    report(name, bad == 0)
}

#[repr(C)]
struct Flock { ty: i16, whence: i16, start: i64, len: i64, pid: i32 }

/// Take an exclusive record lock on the whole file: 0, or -1.
unsafe fn lock_whole(fd: c_int) -> c_int {
    const F_SETLK: c_int = 6;
    let l = Flock { ty: 1 /* F_WRLCK */, whence: 0, start: 0, len: 0, pid: 0 };
    fcntl(fd, F_SETLK, &l as *const Flock)
}

/// 1: another process can take the lock on `path`; 0: it can't.
unsafe fn other_can_lock(path: &[u8]) -> c_int {
    let c = fork();
    if c == 0 {
        let fd = open(path.as_ptr(), 2);
        _exit(if fd < 0 { 9 } else if lock_whole(fd) == 0 { 1 } else { 0 });
    }
    reap_code(c) as c_int
}

/// The end of a descriptor table that a process has left to others doesn't release what the process has locked since.
unsafe fn test_clone_files_record_locks() -> bool {
    let name = b"clone_files_record_locks\0";
    let path = b"/tmp/forktest.locks\0";
    let pg = shared_page() as *mut AtomicU32;
    let fd = open(path.as_ptr(), 0o102 /* O_RDWR | O_CREAT */, 0o600);
    if pg.is_null() || fd < 0 { return report(name, false); }
    // This process leaves the table and takes a lock through its copy; then the table ends with the sharer.
    let c = clone_plain(CLONE_FILES_FLAG);
    if c == 0 {
        while (*pg).load(Ordering::SeqCst) == 0 { usleep(200); }
        _exit(0);
    }
    let u = sys(nr::UNSHARE, [CLONE_FILES_FLAG as i64, 0, 0, 0, 0, 0]) == 0 && lock_whole(fd) == 0;
    (*pg).store(1, Ordering::SeqCst);
    let b = reap_code(c) == 0 && other_can_lock(path) == 0;
    close(fd);
    unlink(path.as_ptr());
    report(name, u && b)
}

#[cfg(target_arch = "aarch64")]
mod scm { pub const SENDMSG: i64 = 211; pub const SETRESUID: i64 = 147; pub const PRLIMIT64: i64 = 261; }
#[cfg(target_arch = "x86_64")]
mod scm { pub const SENDMSG: i64 = 46; pub const SETRESUID: i64 = 117; pub const PRLIMIT64: i64 = 302; }

const SCM_BUF: usize = 60_000;
const SCM_USER: i64 = 54341;

/// Send `len` bytes at `buf` with 20 copies of `fd`. What sendmsg returns.
unsafe fn send_20(s: c_int, fd: c_int, buf: *const u8, len: usize) -> i64 {
    // cmsghdr: length, SOL_SOCKET, SCM_RIGHTS.
    let mut c = [0u64; 12];
    c[0] = 16 + 80;
    c[1] = 1 | 1 << 32;
    for w in c[2..].iter_mut() { *w = fd as u64 | (fd as u64) << 32; }
    let iov = [buf as u64, len as u64];
    let m = [0u64, 0, iov.as_ptr() as u64, 1, c.as_ptr() as u64, 96, 0];
    sys(scm::SENDMSG, [s as i64, m.as_ptr() as i64, 0, 0, 0, 0])
}

unsafe fn scm_limited() -> bool {
    let lim = [64u64; 2];
    sys(scm::PRLIMIT64, [0, 7 /* RLIMIT_NOFILE */, lim.as_ptr() as i64, 0, 0, 0]) == 0
        && sys(scm::SETRESUID, [SCM_USER, SCM_USER, SCM_USER, 0, 0, 0]) == 0
}

#[repr(C)]
struct ScmPair { s: [c_int; 2], fill: c_int }

/// Sends from pages that are new each time, so the copy faults.
extern "C" fn scm_sender(a: *mut c_void) -> *mut c_void {
    unsafe {
        let p = &*(a as *const ScmPair);
        loop {
            let b = mmap(core::ptr::null_mut(), SCM_BUF, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
            if b as isize == -1 { _exit(3); }
            send_20(p.s[0], p.fill, b as *const u8, SCM_BUF);
            munmap(b, SCM_BUF);
        }
    }
}

extern "C" fn scm_receiver(a: *mut c_void) -> *mut c_void {
    unsafe {
        let p = &*(a as *const ScmPair);
        let mut b = [0u8; 4096];
        loop { if read(p.s[1], b.as_mut_ptr() as *mut c_void, b.len()) <= 0 { _exit(4); } }
    }
}

/// A thread is killed by its group's end somewhere in a send or a receive of descriptors: the user's account of descriptors in
/// flight is empty afterwards (four messages of 20 pass a limit of 64, the fifth doesn't).
unsafe fn test_scm_inflight_sibling_kill() -> bool {
    let name = b"scm_inflight_sibling_kill\0";
    let fill = open(b"/dev/null\0".as_ptr(), 0);
    let mut bad = 0;
    for round in 0..80u32 {
        let c = fork();
        if c < 0 { return report(name, false); }
        if c == 0 {
            let mut p = ScmPair { s: [0; 2], fill };
            let mut th = [core::ptr::null_mut(); 2];
            if !scm_limited() || socketpair(1, 1, 0, p.s.as_mut_ptr()) != 0 { _exit(1); }
            let a = &mut p as *mut ScmPair as *mut c_void;
            if pthread_create(&mut th[0], core::ptr::null(), scm_sender, a) != 0
                || pthread_create(&mut th[1], core::ptr::null(), scm_receiver, a) != 0 { _exit(2); }
            usleep(2000 + round * 53);
            _exit(0);
        }
        if reap_code(c) != 0 { bad += 1; }
    }
    let c = fork();
    if c == 0 {
        let mut s = [0 as c_int; 2];
        if !scm_limited() || socketpair(1, 1, 0, s.as_mut_ptr()) != 0 { _exit(1); }
        for _ in 0..4 { if send_20(s[0], fill, b"x".as_ptr(), 1) != 1 { _exit(2); } }
        _exit(if send_20(s[0], fill, b"x".as_ptr(), 1) == -109 { 0 } else { 3 });
    }
    let left = reap_code(c);
    close(fill);
    report(name, bad == 0 && left == 0)
}

/// The new image of `clone_files_exec_io`: the file, the socket and the epoll handle it was started with work. 0, or what doesn't.
unsafe fn exec_kept_image(nums: *const u8) -> i32 {
    let fd = |i: usize| (*nums.add(i) - b'0') as c_int;
    let (file, sock, ep) = (fd(0), fd(1), fd(2));
    let mut b = [0u8; 1];
    if read(file, b.as_mut_ptr() as *mut _, 1) != 0 { return 31; }
    let (mut ty, mut len) = (0i32, 4u32);
    if sys(nr::GETSOCKOPT, [sock as i64, 1, 3 /* SO_TYPE */, &mut ty as *mut i32 as i64, &mut len as *mut u32 as i64, 0]) != 0 || ty != 1 {
        return 32;
    }
    let mut ev = [1u64, 0];
    if sys(nr::EPOLL_CTL, [ep as i64, 1, sock as i64, ev.as_mut_ptr() as i64, 0, 0]) != 0 { return 33; }
    0
}

/// The owner of a shared table execs while the other process uses descriptors of every kind: no call fails, and what it opens
/// meanwhile stays open.
unsafe fn test_clone_files_exec_io() -> bool {
    let name = b"clone_files_exec_io\0";
    let mut bad = 0;
    for round in 0..40u32 {
        let owner = fork();
        if owner < 0 { return report(name, false); }
        if owner == 0 {
            let pg = shared_page() as *mut AtomicU32;
            if pg.is_null() { _exit(96); }
            let file = open(b"/dev/null\0".as_ptr(), 0);
            let sock = sys(nr::SOCKET, [1, 1, 0, 0, 0, 0]) as c_int;
            let ep = sys(nr::EPOLL_CREATE1, [0; 6]) as c_int;
            if file < 0 || sock < 0 || ep < 0 || file.max(sock).max(ep) > 60 { _exit(94); }
            let sharer = clone_plain(CLONE_FILES_FLAG);
            if sharer < 0 { _exit(95); }
            if sharer == 0 {
                for i in 0..3000u32 {
                    (*pg).store(i + 1, Ordering::SeqCst);
                    for (k, &fd) in [file, sock, ep].iter().enumerate() {
                        let d = fcntl(fd, F_DUPFD, 0);
                        if d < 0 { _exit(1 + k as c_int); }
                        if close(d) != 0 { _exit(11 + k as c_int); }
                    }
                    let n = open(b"/dev/null\0".as_ptr(), 0);
                    if n < 0 { _exit(21); }
                    if close(n) != 0 { _exit(22); }
                }
                _exit(0);
            }
            while (*pg).load(Ordering::SeqCst) == 0 { usleep(50); }
            usleep(round * 37);
            let nums = [b'0' + file as u8, b'0' + sock as u8, b'0' + ep as u8, 0];
            let argv: [*const u8; 4] = [b"forktest\0".as_ptr(), b"--kept\0".as_ptr(), nums.as_ptr(), core::ptr::null()];
            let envp: [*const u8; 1] = [core::ptr::null()];
            execve(b"/bin/forktest\0".as_ptr(), argv.as_ptr(), envp.as_ptr());
            _exit(99);
        }
        if reap_code(owner) != 0 { bad += 1; }
    }
    report(name, bad == 0)
}

/// `forktest --share`: the image that a table's owner became. It opens a file of its own under a known number; the other
/// process, its child, reports through its exit code.
unsafe fn exec_share_image() -> i32 {
    let n = open(b"/dev/null\0".as_ptr(), 0);
    if n < 0 || rt::raw_syscall(NR_DUP3, [n as i64, OWN_FD as i64, 0, 0, 0, 0]) != OWN_FD as i64 { return 98; }
    let mut st: c_int = 0;
    if waitpid(-1, &mut st, 0) <= 0 || st & 0x7f != 0 { return 97; }
    (st >> 8) & 0xff
}

/// The owner of a shared table execs while the other process makes more CLONE_FILES children: each keeps its own table.
unsafe fn test_clone_files_exec_share() -> bool {
    let name = b"clone_files_exec_share\0";
    let mut bad = 0;
    for round in 0..40u32 {
        let owner = fork();
        if owner < 0 { return report(name, false); }
        if owner == 0 {
            let pg = shared_page() as *mut AtomicU32;
            if pg.is_null() { _exit(96); }
            let mark = open(b"/dev/null\0".as_ptr(), 0);
            let sharer = clone_plain(CLONE_FILES_FLAG);
            if mark < 0 || sharer < 0 { _exit(95); }
            if sharer == 0 {
                for i in 0..60u32 {
                    let c = clone_plain(CLONE_FILES_FLAG);
                    if c == 0 {
                        for _ in 0..4 {
                            if fcntl(OWN_FD, F_GETFD) >= 0 { _exit(1); }
                            if fcntl(mark, F_GETFD) < 0 { _exit(2); }
                            usleep(200);
                        }
                        _exit(0);
                    }
                    if c < 0 { _exit(3); }
                    (*pg).store(i + 1, Ordering::SeqCst);
                    let rc = reap_code(c);
                    if rc != 0 { _exit(rc as c_int); }
                }
                _exit(0);
            }
            while (*pg).load(Ordering::SeqCst) == 0 { usleep(50); }
            usleep(round * 37);
            let argv: [*const u8; 3] = [b"forktest\0".as_ptr(), b"--share\0".as_ptr(), core::ptr::null()];
            let envp: [*const u8; 1] = [core::ptr::null()];
            execve(b"/bin/forktest\0".as_ptr(), argv.as_ptr(), envp.as_ptr());
            _exit(99);
        }
        let rc = reap_code(owner);
        if rc != 0 {
            bad += 1;
            // Which check it was: the exit codes above, 255 for an end without one.
            let mut l = *b"  round 00: code 000\n";
            let (r, c) = (round as u8, rc as u8);
            (l[8], l[9]) = (b'0' + r / 10, b'0' + r % 10);
            (l[17], l[18], l[19]) = (b'0' + c / 100, b'0' + c / 10 % 10, b'0' + c % 10);
            write(1, l.as_ptr() as *const c_void, l.len());
        }
    }
    report(name, bad == 0)
}

/// Without CLONE_FILES the tables stay separate.
unsafe fn test_clone_files_separate() -> bool {
    let name = b"clone_files_separate\0";
    let pid = vfork_open_child(NS_NET.as_ptr(), 0x100 | 0x4000 | SIGCHLD_N);
    if pid <= 0 { return report(name, false); }
    let fd = reap_code(pid as pid_t);
    let seen = fd > 0 && fcntl(fd, F_GETFD) >= 0;
    report(name, fd > 0 && !seen)
}

/// Regression for the pasta kernel-mode SEGV: a failing syscall whose argument
/// words are not pointers (setns' nstype 0x40000000 is CLONE_NEWNET) must just
/// fail, in the parent and in a child -- whatever kernel diagnostics look at
/// the arguments (`sched.errtrace=forktest` makes this case exercise them).
unsafe fn test_failing_syscall_odd_args() -> bool {
    let name = b"failing_syscall_odd_args\0";
    let r = rt::raw_syscall(NR_SETNS, [9999, CLONE_NEWNET_N, 0x4000_0000, 0, 0, 0]);
    let pid = clone_plain(CLONE_FILES_FLAG);
    if pid < 0 { return report(name, false); }
    if pid == 0 {
        let r2 = rt::raw_syscall(NR_SETNS, [9998, CLONE_NEWNET_N, 0x4000_0000, 0, 0, 0]);
        _exit(if r2 == -9 { 0 } else { 1 });
    }
    report(name, r == -9 && reap_code(pid) == 0)
}

// ── CLONE_FILES: the net server's sockets and epoll fds follow the fd table ──

#[cfg(target_arch = "aarch64")]
mod nr { pub const SOCKET: i64 = 198; pub const BIND: i64 = 200; pub const SENDTO: i64 = 206;
         pub const RECVFROM: i64 = 207; pub const EPOLL_CREATE1: i64 = 20; pub const EPOLL_CTL: i64 = 21;
         pub const UNSHARE: i64 = 97; pub const KILL: i64 = 129; pub const SIGPROCMASK: i64 = 135;
         pub const SIGTIMEDWAIT: i64 = 137; pub const GETPPID: i64 = 173; pub const GETSOCKOPT: i64 = 209; }
#[cfg(target_arch = "x86_64")]
mod nr { pub const SOCKET: i64 = 41; pub const BIND: i64 = 49; pub const SENDTO: i64 = 44;
         pub const RECVFROM: i64 = 45; pub const EPOLL_CREATE1: i64 = 291; pub const EPOLL_CTL: i64 = 233;
         pub const UNSHARE: i64 = 272; pub const KILL: i64 = 62; pub const SIGPROCMASK: i64 = 14;
         pub const SIGTIMEDWAIT: i64 = 128; pub const GETPPID: i64 = 110; pub const GETSOCKOPT: i64 = 55; }

unsafe fn sys(n: i64, a: [i64; 6]) -> i64 { rt::raw_syscall(n, a) }

// ── fork skips clean pages of read-only private file mappings (mm.forkskip) ─
// Cases run on an f2fs file under /root (tmpfs copies eagerly). Same
// expectations with mm.forkskip=0 (boot knob), where fork copies every page.

const FS_PATH: &[u8] = b"/root/forkskip.tmp\0";
const FS_ORIG: u8 = 0xA5;

/// Create the file with 2 pages of FS_ORIG and map it MAP_PRIVATE with `prot`.
unsafe fn fs_setup(prot: c_int) -> Option<(c_int, *mut u8)> {
    let fd = open(FS_PATH.as_ptr(), 2 | 0x40 | 0x200, 0o644 as c_int);
    if fd < 0 { return None; }
    let buf = [FS_ORIG; PAGE * 2];
    if pwrite(fd, buf.as_ptr() as *const c_void, PAGE * 2, 0) != (PAGE * 2) as isize { close(fd); return None; }
    let m = mmap(core::ptr::null_mut(), PAGE * 2, prot, 0x02, fd, 0);
    if m as isize == -1 { close(fd); return None; }
    Some((fd, m as *mut u8))
}

unsafe fn fs_cleanup(fd: c_int, m: *mut u8) {
    munmap(m as *mut c_void, PAGE * 2); close(fd); unlink(FS_PATH.as_ptr());
}

/// Fork; the child waits for a byte on a pipe, then runs `child(m)` whose
/// return value is its exit code. `act` runs in the parent before the byte is
/// sent. Returns the raw wait status.
unsafe fn fs_fork(m: *mut u8, act: unsafe fn(c_int, *mut u8), fd: c_int,
                  child: unsafe fn(*mut u8) -> c_int) -> c_int {
    let mut p = [0 as c_int; 2];
    if pipe(p.as_mut_ptr()) != 0 { return -1; }
    let pid = fork();
    if pid < 0 { return -1; }
    if pid == 0 {
        let mut b = 0u8;
        read(p[0], &mut b as *mut u8 as *mut c_void, 1);
        _exit(child(m));
    }
    act(fd, m);
    write(p[1], b"x".as_ptr() as *const c_void, 1);
    let mut st: c_int = -1;
    waitpid(pid, &mut st, 0);
    close(p[0]); close(p[1]);
    st
}

unsafe fn fs_noact(_fd: c_int, _m: *mut u8) {}
unsafe fn fs_child_orig(m: *mut u8) -> c_int {
    for i in 0..2 { if core::ptr::read_volatile(m.add(i * PAGE + 17)) != FS_ORIG { return 1; } }
    0
}
unsafe fn fs_child_pattern(m: *mut u8) -> c_int {
    for i in 0..2 { if core::ptr::read_volatile(m.add(i * PAGE + 17)) != 0x3C { return 1; } }
    0
}
unsafe fn fs_child_read0(m: *mut u8) -> c_int {
    core::ptr::read_volatile(m) as c_int & 0 // SIGBUS expected
}
unsafe fn fs_child_new(m: *mut u8) -> c_int {
    for i in 0..2 { if core::ptr::read_volatile(m.add(i * PAGE + 17)) != 0x5A { return 1; } }
    0
}
unsafe fn fs_child_partial(m: *mut u8) -> c_int {
    for i in 0..PAGE * 2 {
        let want = if i < PAGE + 100 { FS_ORIG } else { 0 };
        if core::ptr::read_volatile(m.add(i)) != want { return 1; }
    }
    0
}
unsafe fn fs_act_write(_fd: c_int, m: *mut u8) {
    // parent: RO -> RW, write own data
    if mprotect(m as *mut c_void, PAGE * 2, PROT_READ | PROT_WRITE) != 0 { return; }
    for i in 0..2 { core::ptr::write_volatile(m.add(i * PAGE + 17), 0x77); }
}
unsafe fn fs_act_trunc(fd: c_int, _m: *mut u8) { ftruncate(fd, 0); }
unsafe fn fs_act_pwrite(fd: c_int, _m: *mut u8) {
    let buf = [0x5Au8; PAGE * 2];
    pwrite(fd, buf.as_ptr() as *const c_void, PAGE * 2, 0);
}

unsafe fn test_forkskip_cases() -> bool {
    let mut ok = true;
    // a. private RW, write a pattern, mprotect RO, fork: child sees the written data.
    {
        let name = b"forkskip_written_ro\0";
        let r = match fs_setup(PROT_READ | PROT_WRITE) {
            None => false,
            Some((fd, m)) => {
                for i in 0..2 { core::ptr::write_volatile(m.add(i * PAGE + 17), 0x3C); }
                mprotect(m as *mut c_void, PAGE * 2, PROT_READ);
                let st = fs_fork(m, fs_noact, fd, fs_child_pattern);
                fs_cleanup(fd, m);
                wifexited(st) && wexitstatus(st) == 0
            }
        };
        ok &= report(name, r);
    }
    // b. RO, fork, parent mprotect RW + write: child still sees file data; parent its own.
    {
        let name = b"forkskip_parent_cow\0";
        let r = match fs_setup(PROT_READ) {
            None => false,
            Some((fd, m)) => {
                let st = fs_fork(m, fs_act_write, fd, fs_child_orig);
                let parent_ok = core::ptr::read_volatile(m.add(17)) == 0x77
                    && core::ptr::read_volatile(m.add(PAGE + 17)) == 0x77;
                fs_cleanup(fd, m);
                parent_ok && wifexited(st) && wexitstatus(st) == 0
            }
        };
        ok &= report(name, r);
    }
    // c. RO, fork, ftruncate(0): child read dies with SIGBUS.
    {
        let name = b"forkskip_truncate_sigbus\0";
        let r = match fs_setup(PROT_READ) {
            None => false,
            Some((fd, m)) => {
                let st = fs_fork(m, fs_act_trunc, fd, fs_child_read0);
                fs_cleanup(fd, m);
                !wifexited(st) && (st & 0x7f) == 7
            }
        };
        ok &= report(name, r);
    }
    // d. RO, fork, pwrite new data: child (never COWed the page) sees the new data.
    {
        let name = b"forkskip_pwrite_visible\0";
        let r = match fs_setup(PROT_READ) {
            None => false,
            Some((fd, m)) => {
                let st = fs_fork(m, fs_act_pwrite, fd, fs_child_new);
                fs_cleanup(fd, m);
                wifexited(st) && wexitstatus(st) == 0
            }
        };
        ok &= report(name, r);
    }
    // e. RO, the file ends inside the second page: child sees the data, then zeros.
    {
        let name = b"forkskip_partial_last\0";
        let r = match fs_setup(PROT_READ) {
            None => false,
            Some((fd, m)) => {
                let cut = ftruncate(fd, (PAGE + 100) as _) == 0;
                core::ptr::read_volatile(m.add(PAGE)); // resident in the parent
                let st = fs_fork(m, fs_noact, fd, fs_child_partial);
                fs_cleanup(fd, m);
                cut && wifexited(st) && wexitstatus(st) == 0
            }
        };
        ok &= report(name, r);
    }
    ok
}

/// sockaddr_in 127.0.0.1:`port` (network order port).
fn sin_loopback(port_be: u16) -> [u8; 16] {
    let mut a = [0u8; 16];
    a[0] = 2; // AF_INET
    a[2] = (port_be & 0xff) as u8; a[3] = (port_be >> 8) as u8;
    a[4] = 127; a[7] = 1;
    a
}

/// Run `child` in a CLONE_FILES child that stores its result in shared word 0
/// and exits; returns that word, or -1000 when the child failed to run.
unsafe fn files_child(pg: *mut AtomicU32, child: unsafe fn() -> i64) -> i64 {
    (*pg).store(0, Ordering::SeqCst);
    let pid = clone_plain(CLONE_FILES_FLAG);
    if pid < 0 { return -1000; }
    if pid == 0 {
        let v = child();
        (*pg).store(v as u32, Ordering::SeqCst);
        _exit(0);
    }
    if reap_code(pid) != 0 { return -1000; }
    (*pg).load(Ordering::SeqCst) as i32 as i64
}

unsafe fn child_udp_socket() -> i64 { sys(nr::SOCKET, [2, 2, 0, 0, 0, 0]) }

/// A socket the child created is the parent's too: bind and send on it.
unsafe fn test_clone_files_socket_shared() -> bool {
    let name = b"clone_files_socket_shared\0";
    let pg = shared_page() as *mut AtomicU32;
    if pg.is_null() { return report(name, false); }
    // The process has a socket table already, and the child's socket belongs in there.
    let own = sys(nr::SOCKET, [2, 2, 0, 0, 0, 0]);
    let fd = files_child(pg, child_udp_socket);
    close(own as c_int);
    if own < 0 || fd < 0 { return report(name, false); }
    let sa = sin_loopback(0);
    let b = sys(nr::BIND, [fd, sa.as_ptr() as i64, 16, 0, 0, 0]);
    let dst = sin_loopback(9u16.to_be());
    let msg = b"hi";
    let s = sys(nr::SENDTO, [fd, msg.as_ptr() as i64, 2, 0, dst.as_ptr() as i64, 16]);
    close(fd as c_int);
    report(name, b == 0 && s == 2)
}

/// The parent's socket, closed by a CLONE_FILES child, is gone for the parent.
unsafe fn test_clone_files_close_visible() -> bool {
    let name = b"clone_files_close_visible\0";
    let pg = shared_page() as *mut AtomicU32;
    if pg.is_null() { return report(name, false); }
    let s = sys(nr::SOCKET, [2, 2, 0, 0, 0, 0]);
    if s < 0 { return report(name, false); }
    let pid = clone_plain(CLONE_FILES_FLAG);
    if pid < 0 { return report(name, false); }
    if pid == 0 { close(s as c_int); _exit(0); }
    let rc = reap_code(pid);
    let sa = sin_loopback(0);
    let b = sys(nr::BIND, [s, sa.as_ptr() as i64, 16, 0, 0, 0]);
    report(name, rc == 0 && b == -9 && fcntl(s as c_int, F_GETFD) < 0)
}

unsafe fn child_epoll_create() -> i64 { sys(nr::EPOLL_CREATE1, [0; 6]) }

/// An epoll fd a CLONE_FILES child created is usable by the parent.
unsafe fn test_clone_files_epoll_shared() -> bool {
    let name = b"clone_files_epoll_shared\0";
    let pg = shared_page() as *mut AtomicU32;
    if pg.is_null() { return report(name, false); }
    let s = sys(nr::SOCKET, [2, 2, 0, 0, 0, 0]);
    let ep = files_child(pg, child_epoll_create);
    if s < 0 || ep < 0 { return report(name, false); }
    let mut ev = [0u64; 2];
    ev[0] = 1; // EPOLLIN
    let r = sys(nr::EPOLL_CTL, [ep, 1, s, ev.as_mut_ptr() as i64, 0, 0]);
    close(ep as c_int); close(s as c_int);
    report(name, r == 0)
}

/// A child in its own netns opens AF_NETLINK; the parent (same fd, shared
/// table) brings lo up in THAT netns through it.
unsafe fn child_netns_netlink() -> i64 {
    if sys(nr::UNSHARE, [CLONE_NEWNET_N, 0, 0, 0, 0, 0]) != 0 { return -77; }
    sys(nr::SOCKET, [16, 3, 0, 0, 0, 0]) // AF_NETLINK, SOCK_RAW, NETLINK_ROUTE
}

unsafe fn test_clone_files_netlink_netns() -> bool {
    let name = b"clone_files_netlink_netns\0";
    let pg = shared_page() as *mut AtomicU32;
    if pg.is_null() { return report(name, false); }
    let fd = files_child(pg, child_netns_netlink);
    if fd < 0 { return report(name, false); }
    // RTM_NEWLINK (16), REQUEST|ACK, ifindex 1 (lo), IFF_UP.
    let mut m = [0u8; 32];
    m[0..4].copy_from_slice(&32u32.to_ne_bytes());
    m[4..6].copy_from_slice(&16u16.to_ne_bytes());
    m[6..8].copy_from_slice(&5u16.to_ne_bytes());
    m[8..12].copy_from_slice(&1u32.to_ne_bytes());
    m[20..24].copy_from_slice(&1i32.to_ne_bytes());
    m[24..28].copy_from_slice(&1u32.to_ne_bytes());
    m[28..32].copy_from_slice(&1u32.to_ne_bytes());
    let mut kernel = [0u8; 12]; kernel[0] = 16; // sockaddr_nl, pid 0 groups 0
    let s = sys(nr::SENDTO, [fd, m.as_ptr() as i64, 32, 0, kernel.as_ptr() as i64, 12]);
    let mut r = [0u8; 128];
    let n = sys(nr::RECVFROM, [fd, r.as_mut_ptr() as i64, 128, 0, 0, 0]);
    let ty = if n >= 20 { u16::from_ne_bytes([r[4], r[5]]) } else { 0 };
    let err = if n >= 20 { i32::from_ne_bytes([r[16], r[17], r[18], r[19]]) } else { -1 };
    close(fd as c_int);
    report(name, s == 32 && ty == 2 && err == 0)
}

const SIGUSR1_BIT: u64 = 1 << 9;

/// pasta's startup handshake: SIGUSR1 blocked before clone, the child parks in
/// sigwaitinfo(SIGUSR1) and the parent kill()s it once set up. `flags` are
/// extra clone flags (CLONE_NEWUSER|CLONE_NEWPID for pasta's ns child).
unsafe fn sigwait_kill_case(name: &[u8], flags: i64) -> bool {
    let set = SIGUSR1_BIT;
    if sys(nr::SIGPROCMASK, [0, &set as *const u64 as i64, 0, 8, 0, 0]) != 0 { return report(name, false); }
    let pid = clone_plain(flags);
    if pid < 0 { return report(name, false); }
    if pid == 0 {
        // 3 s timeout: EAGAIN (-11) means the signal never arrived.
        let ts: [i64; 2] = [3, 0];
        let r = sys(nr::SIGTIMEDWAIT, [&set as *const u64 as i64, 0, ts.as_ptr() as i64, 8, 0, 0]);
        _exit(if r == 10 { 0 } else { 1 });
    }
    usleep(200_000);
    let k = sys(nr::KILL, [pid as i64, 10, 0, 0, 0, 0]);
    let rc = reap_code(pid);
    report(name, k == 0 && rc == 0)
}

unsafe fn test_sigwait_kill() -> bool { sigwait_kill_case(b"sigwait_kill\0", 0) }
unsafe fn test_sigwait_kill_pidns() -> bool {
    sigwait_kill_case(b"sigwait_kill_pidns\0", 0x1000_0000 | 0x2000_0000)
}

/// pasta reads SOL_TCP/TCP_INFO (11) on every connection: it must succeed with
/// a tcp_info prefix (>= 104 bytes) whose first byte is the TCP state
/// (TCP_CLOSE = 7 for a fresh socket). Was ENOPROTOOPT.
unsafe fn test_tcp_info() -> bool {
    let name = b"tcp_info_prefix\0";
    let s = sys(nr::SOCKET, [2, 1, 0, 0, 0, 0]);
    if s < 0 { return report(name, false); }
    let mut buf = [0u8; 256];
    let mut len: u32 = 256;
    let r = sys(nr::GETSOCKOPT, [s, 6, 11, buf.as_mut_ptr() as i64, &mut len as *mut u32 as i64, 0]);
    close(s as c_int);
    report(name, r == 0 && len >= 104 && buf[0] == 7)
}

const CLONE_PARENT_N: i64 = 0x8000;
const WALL: c_int = 0x4000_0000;

/// A thread of the middle process: a sibling made by a thread has the process's parent, not the thread's maker.
extern "C" fn sibling_from_thread(pg: *mut c_void) -> *mut c_void {
    unsafe {
        let pg = pg as *mut AtomicU32;
        let c = clone_plain(CLONE_PARENT_N);
        if c == 0 { (*pg.add(5)).store(sys(nr::GETPPID, [0; 6]) as u32, Ordering::SeqCst); _exit(7); }
        (*pg.add(4)).store(c as u32, Ordering::SeqCst);
    }
    core::ptr::null_mut()
}

/// CLONE_PARENT: what the middle process makes (fork, vfork and from a thread) is a child of this one. Only this one can wait
/// for it, and it ends with the middle process's exit signal (SIGUSR1 here, so a wait without __WALL does not see it).
unsafe fn test_clone_parent() -> bool {
    let name = b"clone_parent\0";
    let pg = shared_page() as *mut AtomicU32;
    if pg.is_null() { return report(name, false); }
    let (set, mut old) = (SIGUSR1_BIT, 0u64);
    if sys(nr::SIGPROCMASK, [0, &set as *const u64 as i64, &mut old as *mut u64 as i64, 8, 0, 0]) != 0 { return report(name, false); }
    let mid = rt::raw_syscall(NR_CLONE, [10, 0, 0, 0, 0, 0]) as pid_t;
    if mid == 0 {
        (*pg).store(sys(nr::GETPPID, [0; 6]) as u32, Ordering::SeqCst);
        let c = clone_plain(CLONE_PARENT_N);
        if c == 0 { (*pg.add(2)).store(sys(nr::GETPPID, [0; 6]) as u32, Ordering::SeqCst); _exit(5); }
        (*pg.add(1)).store(c as u32, Ordering::SeqCst);
        let mut st = 0;
        if c < 0 || waitpid(c, &mut st, WALL) != -1 { _exit(1); } // ECHILD: not ours
        let v = vfork_open_child(b"/dev/null\0".as_ptr(), 0x100 | 0x4000 | SIGCHLD_N | CLONE_PARENT_N);
        (*pg.add(3)).store(v as u32, Ordering::SeqCst);
        if v < 0 || waitpid(v as pid_t, &mut st, WALL) != -1 { _exit(2); }
        let mut t = core::ptr::null_mut();
        if pthread_create(&mut t, core::ptr::null(), sibling_from_thread, pg as *mut c_void) != 0 { _exit(3); }
        pthread_join(t, core::ptr::null_mut());
        _exit(0);
    }
    let mut st = -1;
    let mut ok = mid > 0 && waitpid(mid, &mut st, WALL) == mid && st == 0;
    let get = |i: usize| (*pg.add(i)).load(Ordering::SeqCst) as pid_t;
    for (i, code) in [(1, Some(5)), (3, None), (4, Some(7))] {
        let c = get(i);
        if c <= 0 { ok = false; continue; }
        ok &= waitpid(c, &mut st, 0) == -1; // its signal is not SIGCHLD
        ok &= waitpid(c, &mut st, WALL) == c && wifexited(st) && code.is_none_or(|w| wexitstatus(st) == w);
    }
    let parent = get(0);
    ok &= parent > 0 && get(2) == parent && get(5) == parent;
    // Take the signals before the mask goes back: they would end this process.
    let ts = [0i64; 2];
    while sys(nr::SIGTIMEDWAIT, [&set as *const u64 as i64, 0, ts.as_ptr() as i64, 8, 0, 0]) == 10 {}
    sys(nr::SIGPROCMASK, [2, &old as *const u64 as i64, 0, 8, 0, 0]);
    report(name, ok)
}

/// The init of a PID namespace gets EINVAL for CLONE_PARENT, and may still fork.
unsafe fn test_clone_parent_init() -> bool {
    let name = b"clone_parent_init\0";
    let pid = clone_plain(0x1000_0000 | 0x2000_0000);
    if pid == 0 {
        let c = clone_plain(CLONE_PARENT_N);
        if c == 0 { _exit(0); }
        if c != -22 { _exit(1); }
        let c = clone_plain(0);
        if c == 0 { _exit(6); }
        _exit(if reap_code(c) == 6 { 0 } else { 2 });
    }
    report(name, pid > 0 && reap_code(pid) == 0)
}
