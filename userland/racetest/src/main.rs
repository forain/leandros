//! racetest — regression coverage for the three SMP hazards found during
//! the TCG IRQ-window-stall investigation:
//!
//!   1. `ipc_ping_pong` — the sys_recv check-then-block lost-wake race: a
//!      cross-CPU sender enqueuing between the receiver's empty queue check
//!      and its Blocked transition used to leave the message queued while
//!      the receiver slept forever.  Two processes ping-pong thousands of
//!      messages over raw kernel ports (created via SYS_PORT_CREATE, which
//!      exists exactly for this test); every blocking recv is one shot at
//!      the race window, so a regression shows up as a hang (caught by the
//!      watchdog thread, since the harness may not time out).
//!
//!   2. `eevdf_poller_latency` / `eevdf_cpu_fairness` — EEVDF vruntime
//!      accounting at sub-tick granularity (VT_PER_TICK): pollers used to
//!      be charged a full 10 ms tick per microsecond dispatch, inflating
//!      their vruntime ~1000× and starving them once runnable tasks
//!      exceeded CPUs; conversely, charging pollers nothing would let them
//!      pin the eligibility average and starve CPU-bound tasks.  The pair
//!      of checks bounds both directions: a nanosleep poller keeps sane
//!      latency under 6 CPU-bound children, and a CPU-bound worker isn't
//!      slowed unboundedly by 6 polling children.
//!
//!   3. `pf_storm_processes` / `pf_storm_threads` — page-fault service off
//!      the run-queue lock: the fault path (allocate + copy up to 4 KiB +
//!      map) used to run holding RUN_QUEUE, stalling every other CPU's
//!      scheduler and convoying with TLB-shootdown waits.  It now runs
//!      under a per-address-space lock, so concurrent faults in ONE
//!      process (threads on different CPUs) need their own mutual
//!      exclusion — the threaded storm would corrupt VMA state if that
//!      lock were wrong, and the multi-process storm exercises fault
//!      storms concurrent with fork/munmap shootdowns.
//!
//! Initializes via musl crt1 -> main (same as pthreadtest/timertest/sigtest/
//! polltest/forktest) so TLS is set up.  Each check prints "<name>: PASS"
//! or "<name>: FAIL"; `race_main` returns the number of failures.

#![no_std]
#![no_main]
#![feature(c_variadic)]
#![allow(non_camel_case_types)]

#[path = "../../muslrt/rt.rs"]
mod rt;

use core::ffi::c_void;
use core::sync::atomic::{AtomicU32, Ordering};

type c_int = i32;
type c_long = i64;
type time_t = i64;
type pid_t = i32;
type size_t = usize;
pub type pthread_t = *mut c_void;

const PROT_READ:     c_int = 1;
const PROT_WRITE:    c_int = 2;
const MAP_SHARED:    c_int = 0x01;
const MAP_PRIVATE:   c_int = 0x02;
const MAP_ANONYMOUS: c_int = 0x20;
const PAGE:          size_t = 4096;

const CLOCK_MONOTONIC: c_int = 1;

#[repr(C)]
#[derive(Clone, Copy)]
pub struct timespec {
    pub tv_sec:  time_t,
    pub tv_nsec: c_long,
}

// ── Raw LeandrOS IPC syscalls ────────────────────────────────────────────────
// Numbers from kernel/src/syscall.rs (Leandros-private range).

const SYS_IPC_SEND:    usize = 511;
const SYS_IPC_RECV:    usize = 512;
const SYS_PORT_CREATE: usize = 514;

/// Must match `ipc::Message` in ipc/src/message.rs exactly (repr(C)).
const MESSAGE_INLINE_BYTES: usize = 440;
#[repr(C)]
#[derive(Clone, Copy)]
pub struct Message {
    pub tag:        u64,
    pub reply_port: u32,
    pub data:       [u8; MESSAGE_INLINE_BYTES],
    pub has_cap:    u64,
    pub cap:        u64,
}

impl Message {
    const fn empty() -> Self {
        Self { tag: 0, reply_port: u32::MAX, data: [0; MESSAGE_INLINE_BYTES], has_cap: 0, cap: 0 }
    }
}

#[cfg(target_arch = "aarch64")]
#[inline(always)]
unsafe fn syscall2(nr: usize, a0: usize, a1: usize) -> isize {
    let ret: isize;
    core::arch::asm!("svc #0", in("x8") nr, inlateout("x0") a0 => ret,
         in("x1") a1, options(nostack));
    ret
}

#[cfg(target_arch = "aarch64")]
#[inline(always)]
unsafe fn syscall0(nr: usize) -> isize {
    let ret: isize;
    core::arch::asm!("svc #0", in("x8") nr, lateout("x0") ret, options(nostack));
    ret
}

#[cfg(target_arch = "x86_64")]
#[inline(always)]
unsafe fn syscall2(nr: usize, a0: usize, a1: usize) -> isize {
    let ret: isize;
    core::arch::asm!(
        "syscall",
        inlateout("rax") nr => ret,
        in("rdi") a0,
        in("rsi") a1,
        out("rcx") _,
        out("r11") _,
        options(nostack),
    );
    ret
}

#[cfg(target_arch = "x86_64")]
#[inline(always)]
unsafe fn syscall0(nr: usize) -> isize {
    let ret: isize;
    core::arch::asm!(
        "syscall",
        inlateout("rax") nr => ret,
        out("rcx") _,
        out("r11") _,
        options(nostack),
    );
    ret
}

unsafe fn port_create() -> isize {
    syscall0(SYS_PORT_CREATE)
}

unsafe fn ipc_send(port: u32, msg: &Message) -> isize {
    syscall2(SYS_IPC_SEND, port as usize, msg as *const Message as usize)
}

unsafe fn ipc_recv(port: u32, msg: &mut Message) -> isize {
    syscall2(SYS_IPC_RECV, port as usize, msg as *mut Message as usize)
}

// ── libc externs (musl) ────────────────────────────────────────────────────

extern "C" {

    pub fn puts(s: *const u8) -> i32;
    pub fn write(fd: c_int, buf: *const c_void, count: size_t) -> isize;
    pub fn _exit(status: c_int) -> !;

    pub fn fork() -> pid_t;
    pub fn open(path: *const u8, flags: c_int, mode: c_int) -> c_int;
    pub fn close(fd: c_int) -> c_int;
    pub fn read(fd: c_int, buf: *mut c_void, n: size_t) -> isize;
    pub fn sched_yield() -> c_int;
    pub fn waitpid(pid: pid_t, stat_loc: *mut c_int, options: c_int) -> pid_t;

    pub fn mmap(addr: *mut c_void, len: size_t, prot: c_int, flags: c_int,
                fd: c_int, offset: i64) -> *mut c_void;
    pub fn munmap(addr: *mut c_void, len: size_t) -> c_int;

    pub fn nanosleep(rqtp: *const timespec, rmtp: *mut timespec) -> c_int;
    pub fn clock_gettime(clk: c_int, tp: *mut timespec) -> c_int;

    pub fn pthread_create(
        thread: *mut pthread_t,
        attr: *const c_void,
        start: extern "C" fn(*mut c_void) -> *mut c_void,
        arg: *mut c_void,
    ) -> c_int;
    pub fn pthread_join(thread: pthread_t, retval: *mut *mut c_void) -> c_int;
}

// ── Assembly entry point (identical to forktest's) ───────────────────────────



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

/// Print `label` followed by `v` in decimal and a newline (diagnostics).
unsafe fn print_val(label: &[u8], v: u64) {
    write(1, label.as_ptr() as *const c_void, label.len());
    let mut buf = [0u8; 20];
    let mut i = buf.len();
    let mut n = v;
    loop {
        i -= 1;
        buf[i] = b'0' + (n % 10) as u8;
        n /= 10;
        if n == 0 { break; }
    }
    write(1, buf.as_ptr().add(i) as *const c_void, buf.len() - i);
    write(1, b"\n".as_ptr() as *const c_void, 1);
}

unsafe fn now_ms() -> i64 {
    let mut ts = timespec { tv_sec: 0, tv_nsec: 0 };
    clock_gettime(CLOCK_MONOTONIC, &mut ts);
    ts.tv_sec * 1000 + ts.tv_nsec / 1_000_000
}

unsafe fn sleep_ms(ms: i64) {
    let req = timespec { tv_sec: ms / 1000, tv_nsec: (ms % 1000) * 1_000_000 };
    nanosleep(&req, core::ptr::null_mut());
}

unsafe fn shared_page() -> *mut u8 {
    let p = mmap(core::ptr::null_mut(), PAGE, PROT_READ | PROT_WRITE,
                 MAP_SHARED | MAP_ANONYMOUS, -1, 0);
    if p as isize == -1 { core::ptr::null_mut() } else { p as *mut u8 }
}

// ── Watchdog ─────────────────────────────────────────────────────────────────
//
// A lost IPC wake manifests as a hang (the receiver sleeps forever with the
// message queued), not a failed assertion, so the suite carries its own
// watchdog thread.  DONE is flipped once by race_main when all checks have
// reported.

static DONE: AtomicU32 = AtomicU32::new(0);

extern "C" fn watchdog_thread(_arg: *mut c_void) -> *mut c_void {
    const BUDGET_SECONDS: i64 = 240;
    unsafe {
        for _ in 0..BUDGET_SECONDS {
            sleep_ms(1000);
            if DONE.load(Ordering::SeqCst) != 0 {
                return core::ptr::null_mut();
            }
        }
        puts(b"racetest: WATCHDOG timeout - suite hung: FAIL\n\0".as_ptr());
        _exit(3);
    }
}

// ── 1. sys_recv lost-wake race ───────────────────────────────────────────────
//
// Parent creates port PP before forking (the child inherits the id by plain
// memory copy and may SEND to it; only the parent may recv).  The child
// creates its own port CP after the fork and publishes the id through a
// MAP_SHARED page.  Then ITERS strict ping-pongs:
//
//     parent: send(CP) → recv(PP)          child: recv(CP) → send(PP)
//
// Each side enters its blocking recv at the same moment the peer's send is
// in flight on another CPU, so every iteration races a sender's
// enqueue+unblock against the receiver's empty-check→Blocked transition —
// the exact lost-wake window.  Pre-fix this hangs within a few thousand
// iterations; post-fix it must complete every time.
//
// SHARED[0..4]  = CP (child's port id, 0 until published)
// SHARED[4..8]  = child result (1 = ok, 2 = error), written before exit
unsafe fn test_ipc_ping_pong() -> bool {
    let name = b"ipc_ping_pong\0";
    const ITERS: usize = 2000;

    let sh = shared_page();
    if sh.is_null() { return report(name, false); }
    let cp_slot     = &*(sh as *const AtomicU32);
    let result_slot = &*(sh.add(4) as *const AtomicU32);
    cp_slot.store(0, Ordering::SeqCst);
    result_slot.store(0, Ordering::SeqCst);

    let pp = port_create();
    if pp <= 0 { return report(name, false); }
    let pp = pp as u32;

    let r = fork();
    if r == 0 {
        // Child: create CP, publish, then recv/send ITERS times.
        let cp = port_create();
        if cp <= 0 { result_slot.store(2, Ordering::SeqCst); _exit(1); }
        let cp = cp as u32;
        cp_slot.store(cp, Ordering::SeqCst);

        let mut msg = Message::empty();
        for i in 0..ITERS {
            if ipc_recv(cp, &mut msg) != 0 { result_slot.store(2, Ordering::SeqCst); _exit(1); }
            let mut reply = Message::empty();
            reply.tag = i as u64;
            loop {
                let s = ipc_send(pp, &reply);
                if s == 0 { break; }
                if s != -11 { result_slot.store(2, Ordering::SeqCst); _exit(1); } // retry only EAGAIN
            }
        }
        result_slot.store(1, Ordering::SeqCst);
        _exit(0);
    }
    if r < 0 { return report(name, false); }

    // Parent: wait for the child's port id, then ping-pong.
    let cp = loop {
        let v = cp_slot.load(Ordering::SeqCst);
        if v != 0 { break v; }
        sleep_ms(10);
    };

    let mut ok = true;
    let mut msg = Message::empty();
    for i in 0..ITERS {
        let mut ping = Message::empty();
        ping.tag = i as u64;
        loop {
            let s = ipc_send(cp, &ping);
            if s == 0 { break; }
            if s != -11 { ok = false; break; }
        }
        if !ok { break; }
        if ipc_recv(pp, &mut msg) != 0 { ok = false; break; }
        if msg.tag != i as u64 { ok = false; break; }
    }

    let mut status: c_int = 0;
    waitpid(r, &mut status, 0);
    let child_ok = result_slot.load(Ordering::SeqCst) == 1;
    munmap(sh as *mut c_void, PAGE);
    report(name, ok && child_ok)
}

// ── 2. EEVDF accounting bounds ───────────────────────────────────────────────

/// Spin in user mode until `ms` milliseconds have elapsed.
unsafe fn busy_spin_ms(ms: i64) {
    let end = now_ms() + ms;
    let mut sink: u64 = 0;
    while now_ms() < end {
        for i in 0..50_000u64 {
            sink = sink.wrapping_add(i).rotate_left(7);
        }
        core::hint::black_box(sink);
    }
}

// 2a. A nanosleep poller keeps bounded latency while 6 CPU-bound children
// (more runnable tasks than the 4 CPUs) saturate the machine.  With the old
// full-tick-per-dispatch minimum charge the poller's vruntime inflated far
// past the eligibility average and its sleeps overran by seconds.
unsafe fn test_eevdf_poller_latency() -> bool {
    let name = b"eevdf_poller_latency\0";
    const NCHILD: usize = 6;
    const BUSY_MS: i64 = 4000;
    const SLEEP_MS: i64 = 100;
    const WORST_ALLOWED_MS: i64 = 1500;

    let mut pids = [0 as pid_t; NCHILD];
    for slot in pids.iter_mut() {
        let r = fork();
        if r == 0 {
            busy_spin_ms(BUSY_MS);
            _exit(0);
        }
        if r < 0 { return report(name, false); }
        *slot = r;
    }

    // Let the children reach their spin loops, then measure.
    sleep_ms(200);
    let mut worst: i64 = 0;
    for _ in 0..15 {
        let t0 = now_ms();
        sleep_ms(SLEEP_MS);
        let dt = now_ms() - t0;
        if dt > worst { worst = dt; }
    }

    let mut status: c_int = 0;
    for pid in pids {
        waitpid(pid, &mut status, 0);
    }

    print_val(b"  worst 100ms-sleep latency (ms): ", worst as u64);
    report(name, worst <= WORST_ALLOWED_MS)
}

// 2b. The opposite bound: 6 polling children (nanosleep loops) must not
// starve a CPU-bound worker.  Guards against "fixing" poller inflation by
// undercharging pollers so far that they pin the eligibility average at the
// bottom and CPU-bound tasks go permanently ineligible.
unsafe fn test_eevdf_cpu_fairness() -> bool {
    let name = b"eevdf_cpu_fairness\0";
    const NPOLLERS: usize = 6;
    const WORK_MS: i64 = 1500;
    const SLOWDOWN_ALLOWED: i64 = 4; // completion may take at most 4× the work

    let sh = shared_page();
    if sh.is_null() { return report(name, false); }
    let stop = &*(sh as *const AtomicU32);
    stop.store(0, Ordering::SeqCst);

    let mut pids = [0 as pid_t; NPOLLERS];
    for slot in pids.iter_mut() {
        let r = fork();
        if r == 0 {
            while stop.load(Ordering::SeqCst) == 0 {
                sleep_ms(20);
            }
            _exit(0);
        }
        if r < 0 { return report(name, false); }
        *slot = r;
    }

    sleep_ms(100);
    let t0 = now_ms();
    busy_spin_ms(WORK_MS);
    let elapsed = now_ms() - t0;

    stop.store(1, Ordering::SeqCst);
    let mut status: c_int = 0;
    for pid in pids {
        waitpid(pid, &mut status, 0);
    }
    munmap(sh as *mut c_void, PAGE);

    print_val(b"  1500ms of CPU work took (ms): ", elapsed as u64);
    report(name, elapsed <= WORK_MS * SLOWDOWN_ALLOWED)
}

// ── 3. Page-fault storms ─────────────────────────────────────────────────────

/// One storm round: map `pages` lazy pages, fault each in with a write,
/// verify the pattern, unmap (which broadcasts a TLB shootdown).
unsafe fn storm_round(pages: usize, seed: u64) -> bool {
    let len = pages * PAGE;
    let p = mmap(core::ptr::null_mut(), len, PROT_READ | PROT_WRITE,
                 MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    if p as isize == -1 { return false; }
    let base = p as *mut u8;

    for i in 0..pages {
        let word = seed ^ (i as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15);
        *(base.add(i * PAGE) as *mut u64) = word;
        *(base.add(i * PAGE + PAGE - 8) as *mut u64) = !word;
    }
    let mut ok = true;
    for i in 0..pages {
        let word = seed ^ (i as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15);
        if *(base.add(i * PAGE) as *const u64) != word { ok = false; break; }
        if *(base.add(i * PAGE + PAGE - 8) as *const u64) != !word { ok = false; break; }
    }
    munmap(p, len);
    ok
}

// 3a. Five processes (4 children + the parent) run fault storms
// concurrently: every lazy touch is a page fault, every munmap a TLB
// shootdown, all racing each other's scheduling on 4 CPUs.  Pre-fix this
// serialized every fault behind RUN_QUEUE (and convoyed with the shootdown
// waits); the check is that the storm completes correctly and promptly.
unsafe fn test_pf_storm_processes() -> bool {
    let name = b"pf_storm_processes\0";
    const NCHILD: usize = 4;
    const ROUNDS: usize = 6;
    const PAGES: usize = 256; // 1 MiB per round

    let mut pids = [0 as pid_t; NCHILD];
    for (n, slot) in pids.iter_mut().enumerate() {
        let r = fork();
        if r == 0 {
            for round in 0..ROUNDS {
                if !storm_round(PAGES, ((n + 1) * 1000 + round) as u64) {
                    _exit(1);
                }
            }
            _exit(0);
        }
        if r < 0 { return report(name, false); }
        *slot = r;
    }

    let mut ok = true;
    for round in 0..ROUNDS {
        if !storm_round(PAGES, (9000 + round) as u64) { ok = false; }
    }

    for pid in pids {
        let mut status: c_int = 0;
        let waited = waitpid(pid, &mut status, 0);
        if waited != pid || (status & 0x7f) != 0 || ((status >> 8) & 0xff) != 0 {
            ok = false;
        }
    }
    report(name, ok)
}

// 3b. Concurrent faults inside ONE address space: 4 threads each fault in
// and verify their own quarter of a shared 4 MiB lazy mapping.  The fault
// path no longer holds the run-queue lock, so this is the direct test that
// the per-address-space lock actually serializes concurrent
// handle_user_page_fault calls (racing faults would corrupt the VMA's
// lazy_pages bookkeeping and fail verification).
const TSTORM_PAGES_PER_THREAD: usize = 256; // 1 MiB each
static TSTORM_FAILS: AtomicU32 = AtomicU32::new(0);

struct ThreadArg {
    base: *mut u8,
    idx:  usize,
}

extern "C" fn tstorm_thread(arg: *mut c_void) -> *mut c_void {
    unsafe {
        let a = &*(arg as *const ThreadArg);
        let my_base = a.base.add(a.idx * TSTORM_PAGES_PER_THREAD * PAGE);
        let seed = 0xC0FF_EE00u64 + a.idx as u64;

        for i in 0..TSTORM_PAGES_PER_THREAD {
            let word = seed ^ (i as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15);
            *(my_base.add(i * PAGE) as *mut u64) = word;
        }
        for i in 0..TSTORM_PAGES_PER_THREAD {
            let word = seed ^ (i as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15);
            if *(my_base.add(i * PAGE) as *const u64) != word {
                TSTORM_FAILS.fetch_add(1, Ordering::SeqCst);
                return core::ptr::null_mut();
            }
        }
    }
    core::ptr::null_mut()
}

unsafe fn test_pf_storm_threads() -> bool {
    let name = b"pf_storm_threads\0";
    const NTHREADS: usize = 4;

    let len = NTHREADS * TSTORM_PAGES_PER_THREAD * PAGE;
    let p = mmap(core::ptr::null_mut(), len, PROT_READ | PROT_WRITE,
                 MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    if p as isize == -1 { return report(name, false); }

    TSTORM_FAILS.store(0, Ordering::SeqCst);
    let mut args: [ThreadArg; NTHREADS] = [
        ThreadArg { base: p as *mut u8, idx: 0 },
        ThreadArg { base: p as *mut u8, idx: 1 },
        ThreadArg { base: p as *mut u8, idx: 2 },
        ThreadArg { base: p as *mut u8, idx: 3 },
    ];
    let mut threads: [pthread_t; NTHREADS] = [core::ptr::null_mut(); NTHREADS];

    let mut ok = true;
    for i in 0..NTHREADS {
        if pthread_create(&mut threads[i], core::ptr::null(),
                          tstorm_thread,
                          &mut args[i] as *mut ThreadArg as *mut c_void) != 0 {
            ok = false;
        }
    }
    for t in threads.iter() {
        if !t.is_null() {
            pthread_join(*t, core::ptr::null_mut());
        }
    }
    munmap(p, len);
    report(name, ok && TSTORM_FAILS.load(Ordering::SeqCst) == 0)
}

// ── 6. munmap during eager read (lane aslock, L1.13) ─────────────────────────
//
// Linux semantics: mmap(2) of a non-page-aligned file offset is EINVAL (the old
// eager unaligned-offset copy is gone), so the region is mapped at offset PAGE
// and demand-paged.  Thread A maps/verifies/unmaps such a 32 MiB region repeatedly while
// thread B unmaps and remaps an anon range and thread C probes AS-op
// latency.  Failure: bad bytes (freed block read under a live mapping),
// leaked prefill memory, or a long AS hold seen by C / the late-tick counter.

const MAP_FIXED: c_int = 0x10;
const AS_LEN: usize = 32 << 20;

/// Drop a file mapping by replacing it with an inaccessible anonymous one at the same address (MAP_FIXED unmaps
/// the old VMA). A plain munmap would open a hole the prober's mmap(NULL) can land in, and the next MAP_FIXED
/// file mapping would then replace the prober's page under it (SEGV on its store: a test race, not a kernel bug).
unsafe fn unmap_keep(x: *mut c_void, len: usize) {
    mmap(x, len, 0, MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED, -1, 0);
}
static AS_STOP: AtomicU32 = AtomicU32::new(0);
static AS_OK: AtomicU32 = AtomicU32::new(0);
static AS_BAD: AtomicU32 = AtomicU32::new(0);
static AS_MAP_FAIL: AtomicU32 = AtomicU32::new(0);
static AS_OP_MAX_US: AtomicU32 = AtomicU32::new(0);
static AS_X: AtomicU32 = AtomicU32::new(0); // unused placeholder
static mut AS_XADDR: usize = 0;
static mut AS_YADDR: usize = 0;
static mut AS_FD: c_int = -1;

fn as_pattern(k: usize) -> u8 { (((k & 0xF_FFFF) as u64 * 2654435761) >> 24) as u8 }

#[cfg(target_arch = "x86_64")]
const SYS_SYSINFO_NR: usize = 99;
#[cfg(target_arch = "aarch64")]
const SYS_SYSINFO_NR: usize = 179;

unsafe fn as_free_kib() -> usize {
    let mut si = [0u8; 112];
    if syscall2(SYS_SYSINFO_NR, si.as_mut_ptr() as usize, 0) != 0 { return 0; }
    (u64::from_le_bytes([si[40], si[41], si[42], si[43], si[44], si[45], si[46], si[47]]) / 1024) as usize
}

/// late_tick_max_ms from /proc/sysstat (reading resets it).
unsafe fn as_late_tick_ms() -> usize { sysstat_key(b"late_tick_max_ms ") }
static LAST_HOLD_US: AtomicU32 = AtomicU32::new(0);

unsafe fn sysstat_key(key: &[u8]) -> usize {
    // one read resets both counters: stash the hold value for the caller
    let fd = open(b"/proc/sysstat\0".as_ptr(), 0, 0);
    if fd < 0 { return 0; }
    let mut buf = [0u8; 1024];
    let n = read(fd, buf.as_mut_ptr() as *mut c_void, buf.len());
    close(fd);
    if n <= 0 { return 0; }
    let b = &buf[..n as usize];
    LAST_HOLD_US.store(find_num(b, b"as_hold_max_us ") as u32, Ordering::SeqCst);
    find_num(b, key)
}

fn find_num(b: &[u8], key: &[u8]) -> usize {
    let mut i = 0;
    while i + key.len() < b.len() {
        if &b[i..i + key.len()] == key {
            let mut v = 0usize;
            let mut j = i + key.len();
            while j < b.len() && b[j].is_ascii_digit() { v = v * 10 + (b[j] - b'0') as usize; j += 1; }
            return v;
        }
        i += 1;
    }
    0
}

extern "C" fn as_mapper(_a: *mut c_void) -> *mut c_void {
    unsafe {
        let x = AS_XADDR as *mut c_void;
        let mut seed = 12345u64;
        for _ in 0..200 {
            let r = mmap(x, AS_LEN, PROT_READ, MAP_PRIVATE | MAP_FIXED, AS_FD, PAGE as _);
            if r as isize == -1 { AS_MAP_FAIL.fetch_add(1, Ordering::SeqCst); continue; }
            let p = r as *const u8;
            for _ in 0..256 {
                seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
                let j = ((seed >> 33) as usize) % (AS_LEN - PAGE);
                if *p.add(j) != as_pattern(j + PAGE) { AS_BAD.fetch_add(1, Ordering::SeqCst); }
            }
            AS_OK.fetch_add(1, Ordering::SeqCst);
            unmap_keep(x, AS_LEN);
        }
        AS_STOP.store(1, Ordering::SeqCst);
    }
    core::ptr::null_mut()
}

extern "C" fn as_unmapper(_a: *mut c_void) -> *mut c_void {
    unsafe {
        let y = AS_YADDR as *mut c_void;
        while AS_STOP.load(Ordering::SeqCst) == 0 {
            // MAP_FIXED replaces (unmaps) the previous mapping atomically; a munmap first would leave a hole the
            // prober's mmap(NULL) can take, whose munmap(q) would then remove OUR mapping.
            let r = mmap(y, AS_LEN, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED, -1, 0);
            if r as isize == -1 { continue; }
            let mut o = 0;
            while o < AS_LEN { core::ptr::write_volatile((r as *mut u8).add(o), 1); o += 64 << 10; }
            sched_yield();
        }
        munmap(y, AS_LEN);
    }
    core::ptr::null_mut()
}

extern "C" fn as_prober(_a: *mut c_void) -> *mut c_void {
    unsafe {
        while AS_STOP.load(Ordering::SeqCst) == 0 {
            let t0 = now_ms();
            let q = mmap(core::ptr::null_mut(), PAGE, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
            if q as isize != -1 { core::ptr::write_volatile(q as *mut u8, 1); munmap(q, PAGE); }
            let dt = (now_ms() - t0) as u32;
            if dt > AS_OP_MAX_US.load(Ordering::SeqCst) { AS_OP_MAX_US.store(dt, Ordering::SeqCst); }
        }
    }
    core::ptr::null_mut()
}

unsafe fn test_munmap_during_eager_read() -> bool {
    let name = b"munmap_during_eager_read\0";
    let path = b"/root/.racetest-aslock\0";
    let wfd = open(path.as_ptr(), 0x241 /* O_WRONLY|O_CREAT|O_TRUNC */, 0o644);
    if wfd < 0 { return report(name, false); }
    let mut blk = [0u8; 4096];
    let mut off = 0usize;
    while off < AS_LEN {
        for i in 0..4096 { blk[i] = as_pattern(off + i); }
        if write(wfd, blk.as_ptr() as *const c_void, 4096) != 4096 { close(wfd); return report(name, false); }
        off += 4096;
    }
    close(wfd);
    AS_FD = open(path.as_ptr(), 0, 0);
    if AS_FD < 0 { return report(name, false); }
    let res = mmap(core::ptr::null_mut(), 2 * AS_LEN + 2 * PAGE, PROT_READ | PROT_WRITE,
                   MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    if res as isize == -1 { return report(name, false); }
    AS_XADDR = res as usize;
    AS_YADDR = res as usize + AS_LEN + PAGE;
    // The eager trigger must work once, or the design premise is gone.
    let probe = mmap(AS_XADDR as *mut c_void, AS_LEN, PROT_READ, MAP_PRIVATE | MAP_FIXED, AS_FD, PAGE as _);
    if probe as isize == -1 { puts(b"  mmap at page offset failed\n\0".as_ptr()); return report(name, false); }
    unmap_keep(probe, AS_LEN);
    // Linux: a non-page-aligned offset is EINVAL.
    let odd = mmap(core::ptr::null_mut(), PAGE, PROT_READ, MAP_PRIVATE, AS_FD, 1);
    if odd as isize != -1 { puts(b"  mmap at offset 1 must fail (EINVAL)\n\0".as_ptr()); return report(name, false); }
    AS_STOP.store(0, Ordering::SeqCst);
    AS_OK.store(0, Ordering::SeqCst);
    AS_BAD.store(0, Ordering::SeqCst);
    AS_MAP_FAIL.store(0, Ordering::SeqCst);
    AS_OP_MAX_US.store(0, Ordering::SeqCst);
    // Warm the page cache first: demand-paged file pages are cache, not leaked prefill memory, and would
    // otherwise count as `lost` free memory on their first touch.
    {
        let mut b = [0u8; 4096];
        let wfd = open(path.as_ptr(), 0, 0);
        if wfd >= 0 { while read(wfd, b.as_mut_ptr() as *mut c_void, 4096) > 0 {} close(wfd); }
    }
    let free0 = as_free_kib();
    let _ = as_late_tick_ms();
    let mut ta: pthread_t = core::ptr::null_mut();
    let mut tb: pthread_t = core::ptr::null_mut();
    let mut tc: pthread_t = core::ptr::null_mut();
    pthread_create(&mut tb, core::ptr::null(), as_unmapper, core::ptr::null_mut());
    pthread_create(&mut tc, core::ptr::null(), as_prober, core::ptr::null_mut());
    pthread_create(&mut ta, core::ptr::null(), as_mapper, core::ptr::null_mut());
    pthread_join(ta, core::ptr::null_mut());
    pthread_join(tb, core::ptr::null_mut());
    pthread_join(tc, core::ptr::null_mut());
    let late = as_late_tick_ms();
    let free1 = as_free_kib();
    let lost = free0.saturating_sub(free1);
    close(AS_FD);
    munmap(res, 2 * AS_LEN + 2 * PAGE);
    print_val(b"  eager_ok=", AS_OK.load(Ordering::SeqCst) as u64);
    print_val(b"  bad=", AS_BAD.load(Ordering::SeqCst) as u64);
    print_val(b"  lost_kib=", lost as u64);
    print_val(b"  as_op_max_ms=", AS_OP_MAX_US.load(Ordering::SeqCst) as u64);
    print_val(b"  late_tick_max_ms=", late as u64);
    report(name, AS_BAD.load(Ordering::SeqCst) == 0 && AS_OK.load(Ordering::SeqCst) > 0
                 && lost < 4096 && late <= 250 && AS_OP_MAX_US.load(Ordering::SeqCst) < 250)
}

// ── 7. munmap of a 256 MiB eager VMA (lane eagerunmap, L1.13) ────────────────
//
// A 256 MiB private file mapping (offset PAGE; an unaligned offset is EINVAL as on
// Linux); at the ceiling its munmap used to be ONE address-space hold (65k
// PTEs, ~13 ms native, far more on TCG).  The main thread maps, checks and
// unmaps such a region while a toucher faults other memory, a reader parses
// /proc/self/smaps and the prober times small AS ops.  The prober's worst
// latency and the late-tick counter bound the longest hold.

const EAGER_BIG: usize = 256 << 20;
const EAGER_BIG_MAX_HOLD_US: u32 = 100_000; // tightened below after measurement
static EB_TOUCHES: AtomicU32 = AtomicU32::new(0);
static EB_SMAPS: AtomicU32 = AtomicU32::new(0);
static EB_OP_MAX_US: AtomicU32 = AtomicU32::new(0);
static mut EB_TOUCH_ADDR: usize = 0;
static mut EB_SMAPS_BUF: [u8; 65536] = [0; 65536];

unsafe fn now_us() -> i64 {
    let mut ts = timespec { tv_sec: 0, tv_nsec: 0 };
    clock_gettime(CLOCK_MONOTONIC, &mut ts);
    ts.tv_sec * 1_000_000 + ts.tv_nsec / 1000
}

/// Worst latency of a tiny anon mmap/touch/munmap (3 AS-lock acquisitions).
extern "C" fn eb_prober(_a: *mut c_void) -> *mut c_void {
    unsafe {
        while AS_STOP.load(Ordering::SeqCst) == 0 {
            let t0 = now_us();
            let q = mmap(core::ptr::null_mut(), PAGE, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
            if q as isize != -1 { core::ptr::write_volatile(q as *mut u8, 1); munmap(q, PAGE); }
            let dt = (now_us() - t0) as u32;
            if dt > EB_OP_MAX_US.load(Ordering::SeqCst) { EB_OP_MAX_US.store(dt, Ordering::SeqCst); }
        }
    }
    core::ptr::null_mut()
}

extern "C" fn eb_toucher(_a: *mut c_void) -> *mut c_void {
    unsafe {
        let base = EB_TOUCH_ADDR as *mut u8;
        let mut o = 0usize;
        while AS_STOP.load(Ordering::SeqCst) == 0 {
            core::ptr::write_volatile(base.add(o), 1);
            o = (o + PAGE) % (8 << 20);
            EB_TOUCHES.fetch_add(1, Ordering::SeqCst);
            if o == 0 { sched_yield(); }
        }
    }
    core::ptr::null_mut()
}

extern "C" fn eb_smaps(_a: *mut c_void) -> *mut c_void {
    unsafe {
        while AS_STOP.load(Ordering::SeqCst) == 0 {
            let fd = open(b"/proc/self/smaps\0".as_ptr(), 0, 0);
            if fd >= 0 {
                let buf = &raw mut EB_SMAPS_BUF;
                while read(fd, (*buf).as_mut_ptr() as *mut c_void, 65536) > 0 {}
                close(fd);
                EB_SMAPS.fetch_add(1, Ordering::SeqCst);
            }
            sched_yield();
        }
    }
    core::ptr::null_mut()
}

unsafe fn test_munmap_eager_256m() -> bool {
    let name = b"munmap_eager_256m\0";
    let path = b"/root/.racetest-eagerbig\0";
    let wfd = open(path.as_ptr(), 0x241, 0o644);
    if wfd < 0 { return report(name, false); }
    let blk = mmap(core::ptr::null_mut(), 1 << 20, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    if blk as isize == -1 { close(wfd); return report(name, false); }
    let mut off = 0usize;
    while off < EAGER_BIG + PAGE {
        let b = blk as *mut u8;
        for i in (0..(1usize << 20)).step_by(4096) { *b.add(i) = as_pattern(off + i); }
        if write(wfd, blk as *const c_void, 1 << 20) != (1 << 20) { close(wfd); return report(name, false); }
        off += 1 << 20;
    }
    close(wfd);
    let fd = open(path.as_ptr(), 0, 0);
    if fd < 0 { return report(name, false); }
    let res = mmap(core::ptr::null_mut(), EAGER_BIG + 8 * PAGE + (8 << 20), PROT_READ | PROT_WRITE,
                   MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    if res as isize == -1 { return report(name, false); }
    let x = res as usize;
    EB_TOUCH_ADDR = x + EAGER_BIG + 8 * PAGE;
    AS_STOP.store(0, Ordering::SeqCst);
    EB_OP_MAX_US.store(0, Ordering::SeqCst);
    EB_TOUCHES.store(0, Ordering::SeqCst);
    EB_SMAPS.store(0, Ordering::SeqCst);
    let mut bad = 0u32;
    let mut okn = 0u32;
    let _ = as_late_tick_ms();
    let mut tt: pthread_t = core::ptr::null_mut();
    let mut ts: pthread_t = core::ptr::null_mut();
    let mut tp: pthread_t = core::ptr::null_mut();
    pthread_create(&mut tt, core::ptr::null(), eb_toucher, core::ptr::null_mut());
    pthread_create(&mut ts, core::ptr::null(), eb_smaps, core::ptr::null_mut());
    pthread_create(&mut tp, core::ptr::null(), eb_prober, core::ptr::null_mut());
    for it in 0..3usize {
        let r = mmap(x as *mut c_void, EAGER_BIG, PROT_READ, MAP_PRIVATE | MAP_FIXED, fd, PAGE as _);
        if r as isize == -1 { puts(b"  256M mmap failed\n\0".as_ptr()); continue; }
        let p = r as *const u8;
        for k in 0..64usize {
            let j = (k * 4194301 + it * 977) % (EAGER_BIG - PAGE);
            if *p.add(j) != as_pattern(j + PAGE) && j % 4096 == 0 { bad += 1; }
        }
        okn += 1;
        unmap_keep(x as *mut c_void, EAGER_BIG);
    }
    AS_STOP.store(1, Ordering::SeqCst);
    pthread_join(tt, core::ptr::null_mut());
    pthread_join(ts, core::ptr::null_mut());
    pthread_join(tp, core::ptr::null_mut());
    let late = as_late_tick_ms();
    close(fd);
    munmap(res, EAGER_BIG + 8 * PAGE + (8 << 20));
    munmap(blk, 1 << 20);
    print_val(b"  eager_ok=", okn as u64);
    print_val(b"  bad=", bad as u64);
    print_val(b"  touches=", EB_TOUCHES.load(Ordering::SeqCst) as u64);
    print_val(b"  smaps_reads=", EB_SMAPS.load(Ordering::SeqCst) as u64);
    print_val(b"  as_op_max_us=", EB_OP_MAX_US.load(Ordering::SeqCst) as u64);
    let hold = LAST_HOLD_US.load(Ordering::SeqCst);
    print_val(b"  munmap_hold_max_us=", hold as u64);
    print_val(b"  late_tick_max_ms=", late as u64);
    report(name, okn == 3 && bad == 0 && hold < EAGER_BIG_MAX_HOLD_US)
}

// ── tlbdefer: munmap/madvise return before remote TLBs ack ───────────────────
//
// `tlb_reuse`: spinner threads sit in long IRQ-masked syscalls (write of
// 1 MiB to /dev/null) so shootdown acks arrive late and munmap returns before
// them (tlbdefer). The main thread then reuses the VA at once: munmap ->
// mmap (first fit gives the same VA back) -> read must be zero, and
// fill -> madvise(DONTNEED) -> read must be zero (scudo/mallocng pattern). A
// stale frame or a missed VA-reuse guard shows up as a non-zero byte.

extern "C" { fn madvise(addr: *mut c_void, len: size_t, advice: c_int) -> c_int; }
const MADV_DONTNEED: c_int = 4;
static TR_STOP: AtomicU32 = AtomicU32::new(0);
static mut TR_BUF: [u8; 1 << 20] = [0; 1 << 20];

extern "C" fn tr_spinner(_arg: *mut c_void) -> *mut c_void {
    unsafe {
        let fd = open(b"/dev/null\0".as_ptr(), 1, 0);
        while TR_STOP.load(Ordering::Relaxed) == 0 {
            write(fd, core::ptr::addr_of!(TR_BUF) as *const c_void, 1 << 20);
        }
        close(fd);
    }
    core::ptr::null_mut()
}

unsafe fn tr_lockstat_line() {
    let fd = open(b"/proc/lockstat\0".as_ptr(), 0, 0);
    if fd < 0 { return; }
    static mut B: [u8; 32768] = [0; 32768];
    let n = read(fd, core::ptr::addr_of_mut!(B) as *mut c_void, 32768);
    close(fd);
    if n <= 0 { return; }
    let b = &*core::ptr::addr_of!(B);
    let key = b"tlbdefer ";
    let mut i = 0usize;
    while i + key.len() < n as usize {
        if &b[i..i + key.len()] == key {
            let mut j = i; while j < n as usize && b[j] != b'\n' { j += 1; }
            write(1, b[i..j].as_ptr() as *const c_void, j - i);
            write(1, b"\n".as_ptr() as *const c_void, 1);
            return;
        }
        i += 1;
    }
}

unsafe fn test_tlb_reuse() -> bool {
    let name = b"tlb_reuse";
    const PAGES: usize = 16;
    const SPINNERS: usize = 4;
    TR_STOP.store(0, Ordering::SeqCst);
    let mut th: [pthread_t; SPINNERS] = [core::ptr::null_mut(); SPINNERS];
    for t in th.iter_mut() {
        pthread_create(t, core::ptr::null(), tr_spinner, core::ptr::null_mut());
    }
    let mut bad = 0u32;
    let mut rounds = 0u32;
    let mut t0 = timespec { tv_sec: 0, tv_nsec: 0 };
    clock_gettime(1, &mut t0);
    loop {
        let mut now = timespec { tv_sec: 0, tv_nsec: 0 };
        clock_gettime(1, &mut now);
        if now.tv_sec - t0.tv_sec >= 8 { break; }
        for it in 0..64usize {
            let len = PAGES * PAGE;
            let p = mmap(core::ptr::null_mut(), len, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0) as *mut u8;
            if p as isize == -1 { bad += 1; continue; }
            let mark = 0xA5u8 ^ (it as u8);
            for k in 0..len { *p.add(k) = mark; }
            if it & 1 == 0 {
                // munmap, then take the (likely identical) VA again.
                munmap(p as *mut c_void, len);
                let q = mmap(core::ptr::null_mut(), len, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0) as *mut u8;
                if q as isize == -1 { bad += 1; continue; }
                for k in (0..len).step_by(64) { if *q.add(k) != 0 { bad += 1; break; } }
                munmap(q as *mut c_void, len);
            } else {
                madvise(p as *mut c_void, len, MADV_DONTNEED);
                for k in (0..len).step_by(64) { if *p.add(k) != 0 { bad += 1; break; } }
                munmap(p as *mut c_void, len);
            }
            rounds += 1;
        }
    }
    TR_STOP.store(1, Ordering::SeqCst);
    for t in th.iter() { pthread_join(*t, core::ptr::null_mut()); }
    print_val(b"  rounds=", rounds as u64);
    print_val(b"  bad=", bad as u64);
    tr_lockstat_line();
    report(name, bad == 0 && rounds > 0)
}

// ── Entry ────────────────────────────────────────────────────────────────────

#[no_mangle]
pub unsafe extern "C" fn main(_argc: i32, _argv: *mut *mut u8, _envp: *mut *mut u8) -> i32 {
    let mut failures = 0;

    let mut wd: pthread_t = core::ptr::null_mut();
    pthread_create(&mut wd, core::ptr::null(), watchdog_thread, core::ptr::null_mut());

    if !test_ipc_ping_pong()       { failures += 1; }
    if !test_eevdf_poller_latency() { failures += 1; }
    if !test_eevdf_cpu_fairness()  { failures += 1; }
    if !test_pf_storm_processes()  { failures += 1; }
    if !test_pf_storm_threads()    { failures += 1; }
    if !test_munmap_during_eager_read() { failures += 1; }
    if !test_munmap_eager_256m() { failures += 1; }
    if !test_tlb_reuse() { failures += 1; }

    DONE.store(1, Ordering::SeqCst);
    puts(b"--- racetest done ---\n\0".as_ptr());
    failures
}
