//! rseq(2): registration rules, cpu_id, abort on a signal and on preemption, bad signature, flags, mm_cid, lifetime.

use crate::sys::*;
use libc::{EBUSY, EINVAL, EPERM};
use std::ptr::{addr_of_mut, read_volatile};
use std::sync::atomic::{AtomicI32, Ordering::SeqCst};

#[repr(C, align(32))]
pub struct RseqArea { cpu_id_start: u32, cpu_id: u32, rseq_cs: u64, flags: u32, node_id: u32, mm_cid: u32, pad: u32 }
const ZERO_AREA: RseqArea = RseqArea { cpu_id_start: 0, cpu_id: 0, rseq_cs: 0, flags: 0, node_id: 0, mm_cid: 0, pad: 0 };

#[cfg(target_arch = "x86_64")]
const RSEQ_SIG: u32 = 0x53053053;
#[cfg(not(target_arch = "x86_64"))]
const RSEQ_SIG: u32 = 0xd428bc00;
#[cfg(target_arch = "x86_64")]
const SYS_RSEQ: libc::c_long = 334;
#[cfg(not(target_arch = "x86_64"))]
const SYS_RSEQ: libc::c_long = 293;

// rseq_spin(area, count): store the critical-section descriptor in area->rseq_cs, then count `count` down to 0 inside
// the section. Returns 0 if the loop finished, 1 if the kernel resumed it at abort_ip. The abort handler is preceded
// by RSEQ_SIG, as the ABI requires.
#[cfg(target_arch = "x86_64")]
core::arch::global_asm!(
    ".text",
    ".globl rseq_spin",
    ".type rseq_spin, @function",
    "rseq_spin:",
    "    leaq rseq_spin_cs(%rip), %rax",
    "    movq %rax, 8(%rdi)",
    "rseq_spin_start:",
    "    subq $1, %rsi",
    "    jnz rseq_spin_start",
    "rseq_spin_end:",
    "    movq $0, 8(%rdi)",
    "    xorl %eax, %eax",
    "    ret",
    "    .byte 0x0f, 0xb9, 0x3d",
    "    .long 0x53053053",
    "rseq_spin_abort:",
    "    movl $1, %eax",
    "    ret",
    ".size rseq_spin, .-rseq_spin",
    ".data",
    ".balign 32",
    ".globl rseq_spin_cs",
    "rseq_spin_cs:",
    "    .long 0, 0",
    "    .quad rseq_spin_start, rseq_spin_end - rseq_spin_start, rseq_spin_abort",
    ".text",
    options(att_syntax)
);
#[cfg(target_arch = "aarch64")]
core::arch::global_asm!(
    ".text",
    ".globl rseq_spin",
    ".type rseq_spin, %function",
    "rseq_spin:",
    "    adrp x2, rseq_spin_cs",
    "    add x2, x2, :lo12:rseq_spin_cs",
    "    str x2, [x0, #8]",
    "rseq_spin_start:",
    "    subs x1, x1, #1",
    "    b.ne rseq_spin_start",
    "rseq_spin_end:",
    "    str xzr, [x0, #8]",
    "    mov w0, #0",
    "    ret",
    "    .inst 0xd428bc00",
    "rseq_spin_abort:",
    "    mov w0, #1",
    "    ret",
    ".size rseq_spin, .-rseq_spin",
    ".data",
    ".balign 32",
    ".globl rseq_spin_cs",
    "rseq_spin_cs:",
    "    .long 0, 0",
    "    .quad rseq_spin_start, rseq_spin_end - rseq_spin_start, rseq_spin_abort",
    ".text",
);
extern "C" {
    fn rseq_spin(a: *mut RseqArea, count: u64) -> c_int;
    /// struct rseq_cs of rseq_spin: { u32 version; u32 flags; ... }.
    static mut rseq_spin_cs: [u32; 8];
}

fn rseq_call(a: *mut RseqArea, len: u32, flags: c_int, sig: u32) -> isize {
    unsafe { libc::syscall(SYS_RSEQ, a, len, flags, sig) as isize }
}

static mut AREA_MAIN: RseqArea = ZERO_AREA;
static mut AREA_ALT: RseqArea = ZERO_AREA;
static mut AREA_THREAD: RseqArea = ZERO_AREA;
#[repr(C, align(32))]
struct Buf96([u8; 96]);
static mut MISALIGNED_BUF: Buf96 = Buf96([0; 96]);
const SZ: u32 = std::mem::size_of::<RseqArea>() as u32;

fn main_area() -> *mut RseqArea { addr_of_mut!(AREA_MAIN) }
fn cpu_id_of(a: *mut RseqArea) -> (u32, u32) { unsafe { (read_volatile(addr_of_mut!((*a).cpu_id)), read_volatile(addr_of_mut!((*a).cpu_id_start))) } }

pub fn rseq_register() {
    let n = "rseq_register";
    let a = main_area();
    unsafe { *a = ZERO_AREA; (*a).cpu_id = 0xfffffffe; }
    let mut r = rseq_call(a, SZ, 0, RSEQ_SIG);
    if r != 0 {
        if errno() == EBUSY { skip(n, "(libc already registered an rseq area)"); return; }
        fail!(n, "register: {}", strerror(errno())); return;
    }
    let (cpu, start) = cpu_id_of(a);
    if cpu == 0xfffffffe || cpu != start { fail!(n, "cpu_id {} / start {} not published", cpu, start); return; }
    macro_rules! want_err { ($call:expr, $e:expr, $($m:tt)*) => {{
        set_errno(0); r = $call;
        if !(r < 0 && errno() == $e) { fail!(n, $($m)*, r, strerror(errno())); return; }
    }} }
    want_err!(rseq_call(a, SZ, 0, RSEQ_SIG), EBUSY, "second register r={} errno={} (want EBUSY)");
    want_err!(rseq_call(addr_of_mut!(AREA_ALT), SZ, 0, RSEQ_SIG), EINVAL, "other area r={} errno={} (want EINVAL)");
    want_err!(rseq_call(a, SZ, 0, RSEQ_SIG + 1), EPERM, "other sig r={} errno={} (want EPERM)");
    want_err!(rseq_call(a, SZ, 1, RSEQ_SIG + 1), EPERM, "unregister bad sig r={} errno={} (want EPERM)");
    want_err!(rseq_call(a, 16, 1, RSEQ_SIG), EINVAL, "unregister bad len r={} errno={} (want EINVAL)");
    r = rseq_call(a, SZ, 1, RSEQ_SIG);
    if r != 0 { fail!(n, "unregister: {}", strerror(errno())); return; }
    let cpu = cpu_id_of(a).0;
    if cpu != 0xffffffff { fail!(n, "cpu_id {} after unregister (want -1)", cpu); return; }
    want_err!(rseq_call(a, SZ, 1, RSEQ_SIG), EINVAL, "unregister twice r={} errno={} (want EINVAL)");
    let mis = unsafe { addr_of_mut!(MISALIGNED_BUF).cast::<u8>().add(16) }.cast::<RseqArea>();
    want_err!(rseq_call(mis, 32, 0, RSEQ_SIG), EINVAL, "misaligned r={} errno={} (want EINVAL)");
    want_err!(rseq_call(a, 16, 0, RSEQ_SIG), EINVAL, "len 16 r={} errno={} (want EINVAL)");
    want_err!(rseq_call(a, SZ, 2, RSEQ_SIG), EINVAL, "bad flags r={} errno={} (want EINVAL)");
    pass(n);
}

fn rseq_cpu_id_child() -> c_int {
    let a = main_area();
    if rseq_call(a, SZ, 0, RSEQ_SIG) != 0 { return 10; }
    let ncpu = ncpu().max(1);
    for i in 0..200 {
        unsafe { libc::sched_yield(); }
        let (c, start) = cpu_id_of(a);
        if c != start || c as i64 >= ncpu { return 11; }
        if i % 20 == 0 { usleep(1000); }
    }
    0
}

pub fn rseq_cpu_id() {
    let st = in_child(rseq_cpu_id_child, 20000);
    if exited_ok(st) { pass("rseq_cpu_id"); } else { fail!("rseq_cpu_id", "child status {}", hx(st as u32 as u64)); }
}

pub extern "C" fn on_alrm(_s: c_int) {}

/// SIGALRM handler without SA_RESTART, then a one-shot timer of 100 ms.
fn arm_alarm() {
    unsafe {
        let mut sa: libc::sigaction = zeroed();
        sa.sa_sigaction = on_alrm as *const () as usize;
        libc::sigaction(libc::SIGALRM, &sa, std::ptr::null_mut());
        let it = libc::itimerval { it_interval: libc::timeval { tv_sec: 0, tv_usec: 0 }, it_value: libc::timeval { tv_sec: 0, tv_usec: 100 * 1000 } };
        libc::setitimer(libc::ITIMER_REAL, &it, std::ptr::null_mut());
    }
}

fn rseq_abort_signal_child() -> c_int {
    let a = main_area();
    if rseq_call(a, SZ, 0, RSEQ_SIG) != 0 { return 10; }
    arm_alarm();
    // Never finishes on its own (2^62 iterations): only the abort ends it.
    let r = unsafe { rseq_spin(a, 1u64 << 62) };
    if r != 1 { return 11; }
    if unsafe { read_volatile(addr_of_mut!((*a).rseq_cs)) } != 0 { return 12; } // the kernel clears rseq_cs on abort
    0
}

pub fn rseq_abort_signal() {
    let st = in_child(rseq_abort_signal_child, 20000);
    if exited_ok(st) { pass("rseq_abort_signal"); }
    else { fail!("rseq_abort_signal", "child status {}{}", hx(st as u32 as u64), if st == -1 { " (timeout: no abort)" } else { "" }); }
}

fn rseq_abort_preempt_child() -> c_int {
    let a = main_area();
    if rseq_call(a, SZ, 0, RSEQ_SIG) != 0 { return 10; }
    // Short sections, many tries: with every CPU oversubscribed by the hogs the parent started, some section is preempted.
    for _ in 0..4000 {
        if unsafe { rseq_spin(a, 1u64 << 20) } == 1 { return 0; }
    }
    11
}

pub fn rseq_abort_preempt() {
    let ncpu = ncpu().max(1);
    let mut hogs = [0 as pid_t; 64];
    let nh = (ncpu * 2).min(64) as usize;
    for h in hogs.iter_mut().take(nh) {
        *h = fork();
        if *h == 0 { let mut x = 0u64; loop { unsafe { std::ptr::write_volatile(&mut x, x.wrapping_add(1)); } } }
    }
    let st = in_child(rseq_abort_preempt_child, 60000);
    for &h in hogs.iter().take(nh) { if h > 0 { unsafe { libc::kill(h, libc::SIGKILL); } waitpid(h, None, 0); } }
    if exited_ok(st) { pass("rseq_abort_preempt"); } else { fail!("rseq_abort_preempt", "child status {}", hx(st as u32 as u64)); }
}

fn rseq_bad_sig_child() -> c_int {
    let a = main_area();
    if rseq_call(a, SZ, 0, 0x12345678) != 0 { return 10; }
    arm_alarm();
    unsafe { rseq_spin(a, 1u64 << 62); }
    11
}

pub fn rseq_bad_sig() {
    let st = in_child(rseq_bad_sig_child, 20000);
    if st >= 0 && wifsignaled(st) && wtermsig(st) == libc::SIGSEGV { pass("rseq_bad_sig"); }
    else { fail!("rseq_bad_sig", "child status {} (want SIGSEGV)", hx(st as u32 as u64)); }
}

fn rseq_flags_child(mode: usize) -> c_int {
    // 0: cs deprecated, 1: cs unknown, 2: area unknown
    let a = main_area();
    if rseq_call(a, SZ, 0, RSEQ_SIG) != 0 { return 10; }
    unsafe {
        let cs = addr_of_mut!(rseq_spin_cs).cast::<u32>();
        if mode == 0 { cs.add(1).write_volatile(1 | 2 | 4); } // NO_RESTART_ON_PREEMPT|SIGNAL|MIGRATE
        if mode == 1 { cs.add(1).write_volatile(1u32 << 3); }
        if mode == 2 { (*a).flags = 1u32 << 4; }
    }
    arm_alarm();
    let r = unsafe { rseq_spin(a, 1u64 << 62) };
    if r == 1 { 0 } else { 11 }
}

pub fn rseq_cs_flags() {
    let n = "rseq_cs_flags";
    let what = ["deprecated rseq_cs flags", "unknown rseq_cs flag", "unknown rseq flag"];
    for mode in 0..3usize {
        let st = in_child(move || rseq_flags_child(mode), 20000);
        if !exited_ok(st) {
            fail!(n, "{}: child status {} (want the section aborted, exit 0)", what[mode], hx(st as u32 as u64));
            return;
        }
    }
    pass(n);
}

const CID_THREADS: usize = 3;
static mut CID_AREA: [RseqArea; CID_THREADS] = [ZERO_AREA, ZERO_AREA, ZERO_AREA];
static PARENT_CPU: AtomicI32 = AtomicI32::new(0);
static CID_GO: AtomicI32 = AtomicI32::new(0);
static CID_BAD: AtomicI32 = AtomicI32::new(0);
static CID_READY: AtomicI32 = AtomicI32::new(0);

fn cid_thread(a: usize) {
    let a = a as *mut RseqArea;
    if rseq_call(a, SZ, 0, RSEQ_SIG) != 0 { CID_BAD.store(1000, SeqCst); return; }
    CID_READY.fetch_add(1, SeqCst);
    while CID_GO.load(SeqCst) == 0 {}
    let end = now_ms() + 300;
    while now_ms() < end {
        let c = unsafe { read_volatile(addr_of_mut!((*a).mm_cid)) };
        if c > CID_THREADS as u32 { CID_BAD.store(c as i32 + 1, SeqCst); }
        unsafe { libc::sched_yield(); }
    }
    rseq_call(a, SZ, 1, RSEQ_SIG);
}

fn rseq_mm_cid_child() -> c_int {
    let a = main_area();
    if rseq_call(a, SZ, 0, RSEQ_SIG) != 0 { return 10; }
    for i in 0..200 {
        unsafe { libc::sched_yield(); }
        if i % 20 == 0 { usleep(1000); }
        if unsafe { read_volatile(addr_of_mut!((*a).mm_cid)) } != 0 { return 11; }
    }
    rseq_call(a, SZ, 1, RSEQ_SIG);
    let mut th = Vec::new();
    for i in 0..CID_THREADS {
        let p = unsafe { addr_of_mut!(CID_AREA).cast::<RseqArea>().add(i) } as usize;
        th.push(std::thread::spawn(move || cid_thread(p)));
    }
    while CID_READY.load(SeqCst) < CID_THREADS as i32 && CID_BAD.load(SeqCst) == 0 { usleep(1000); }
    CID_GO.store(1, SeqCst);
    for t in th { let _ = t.join(); }
    if CID_BAD.load(SeqCst) != 0 { 12 } else { 0 }
}

pub fn rseq_mm_cid() {
    let st = in_child(rseq_mm_cid_child, 20000);
    if exited_ok(st) { pass("rseq_mm_cid"); }
    else { fail!("rseq_mm_cid", "child status {} (11: single thread's mm_cid not 0, 12: a cid above {})", hx(st as u32 as u64), CID_THREADS); }
}

fn rseq_thread_fn() -> usize {
    let a = addr_of_mut!(AREA_THREAD);
    let r = rseq_call(a, SZ, 0, RSEQ_SIG);
    if r == 0 { rseq_call(a, SZ, 1, RSEQ_SIG); }
    if r == 0 { 0 } else { errno() as usize }
}

fn rseq_inherit_child(me: &str) -> c_int {
    let a = main_area();
    if rseq_call(a, SZ, 0, RSEQ_SIG) != 0 { return 10; }
    let Ok(th) = std::thread::Builder::new().spawn(rseq_thread_fn) else { return 11; };
    let res = th.join().unwrap_or(1);
    if res != 0 { return 12; } // a thread starts unregistered
    let c = fork();
    if c == 0 {
        set_errno(0);
        let r = rseq_call(a, SZ, 0, RSEQ_SIG);
        exit_(if r < 0 && errno() == EBUSY { 0 } else { 1 }); // fork inherits
    }
    let mut st = 0;
    waitpid(c, Some(&mut st), 0);
    if !wifexited(st) || wexitstatus(st) != 0 { return 13; }
    let me = cs(me);
    let flag = cs("--rseq-exec-check");
    let argv = [me.as_ptr(), flag.as_ptr(), std::ptr::null()];
    unsafe { libc::execv(me.as_ptr(), argv.as_ptr()); }
    14
}

pub fn rseq_inherit(me: &str) {
    let st = in_child(|| rseq_inherit_child(me), 20000);
    if exited_ok(st) { pass("rseq_inherit"); } else { fail!("rseq_inherit", "child status {}", hx(st as u32 as u64)); }
}

// u64 clone_look(area): clone(SIGCHLD), and cpu_id as the first instruction after it reads it, in the upper half.
#[cfg(target_arch = "x86_64")]
std::arch::global_asm!(
    ".globl clone_look, clone_look_end",
    "clone_look:",
    "    mov r9, rdi",
    "    mov eax, 56",
    "    mov edi, 17",
    "    xor esi, esi",
    "    xor edx, edx",
    "    xor r10d, r10d",
    "    xor r8d, r8d",
    "    syscall",
    "    mov ecx, [r9 + 4]",
    "    shl rcx, 32",
    "    mov eax, eax",
    "    or rax, rcx",
    "    ret",
    "clone_look_end:",
);
#[cfg(target_arch = "aarch64")]
std::arch::global_asm!(
    ".globl clone_look, clone_look_end",
    "clone_look:",
    "    mov x9, x0",
    "    mov x8, #220",
    "    mov x0, #17",
    "    mov x1, xzr",
    "    mov x2, xzr",
    "    mov x3, xzr",
    "    mov x4, xzr",
    "    svc #0",
    "    ldr w10, [x9, #4]",
    "    mov w0, w0",
    "    orr x0, x0, x10, lsl #32",
    "    ret",
    "clone_look_end:",
);
extern "C" { fn clone_look(); fn clone_look_end(); }

/// clone_look in anonymous memory. A page of the program file may be missing in a new child: the fault for its first
/// instruction would be a return to user mode of its own, and so would a write to the stack, as fork() of the library does.
fn clone_look_copy() -> Option<extern "C" fn(*mut RseqArea) -> u64> {
    unsafe {
        let p = libc::mmap(std::ptr::null_mut(), 4096, libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_PRIVATE | libc::MAP_ANONYMOUS, -1, 0);
        if p == libc::MAP_FAILED { return None; }
        let from = clone_look as *const () as usize;
        std::ptr::copy_nonoverlapping(from as *const u8, p as *mut u8, clone_look_end as *const () as usize - from);
        #[cfg(target_arch = "aarch64")]
        {
            for a in (p as usize..p as usize + 64).step_by(4) { std::arch::asm!("dc cvau, {}", in(reg) a); }
            std::arch::asm!("dsb ish");
            for a in (p as usize..p as usize + 64).step_by(4) { std::arch::asm!("ic ivau, {}", in(reg) a); }
            std::arch::asm!("dsb ish", "isb");
        }
        if libc::mprotect(p, 4096, libc::PROT_READ | libc::PROT_EXEC) != 0 { return None; }
        Some(std::mem::transmute::<*mut c_void, extern "C" fn(*mut RseqArea) -> u64>(p))
    }
}

/// Children that start on another CPU than their parent: how many, and how many of them found another CPU's number in
/// the inherited area before their first system call.
fn rseq_fork_cpu_child() -> c_int {
    let a = main_area();
    if rseq_call(a, SZ, 0, RSEQ_SIG) != 0 { return 10; }
    let Some(look) = clone_look_copy() else { return 15 };
    let (mut moved, mut wrong) = (0, 0);
    for _ in 0..60 {
        PARENT_CPU.store(cpu_id_of(a).0 as i32, SeqCst);
        let r = look(a);
        let (p, seen) = (r as u32 as pid_t, (r >> 32) as u32);
        if p == 0 {
            let (mut cpu, null) = (0u32, std::ptr::null_mut::<c_void>());
            unsafe {
                libc::syscall(libc::SYS_getcpu, &mut cpu as *mut u32, null, null);
                libc::syscall(libc::SYS_exit_group, if seen == cpu { 0 } else { 1 } | if cpu == PARENT_CPU.load(SeqCst) as u32 { 0 } else { 2 });
            }
        }
        if p < 0 { return 11; }
        // Stay on this CPU, so that another one takes the child.
        let end = now_ms() + 3;
        while now_ms() < end { std::hint::spin_loop(); }
        let mut st = 0;
        if waitpid(p, Some(&mut st), 0) != p || !wifexited(st) { return 12; }
        if wexitstatus(st) & 2 != 0 { moved += 1; wrong += wexitstatus(st) & 1; }
    }
    say!("  rseq_fork_cpu: {} of 60 children on another CPU, {} with a wrong cpu_id\n", moved, wrong);
    // One may move between the look and the call.
    if moved < 5 { 13 } else if wrong * 5 > moved { 14 } else { 0 }
}

pub fn rseq_fork_cpu() {
    let n = "rseq_fork_cpu";
    if ncpu() < 2 { skip(n, "(one CPU)"); return; }
    let st = in_child(rseq_fork_cpu_child, 20000);
    if exited_ok(st) { pass(n); }
    else if wifexited(st) && wexitstatus(st) == 13 { skip(n, "(the children stayed on the CPU of the parent)"); }
    else { fail!(n, "child status {}", hx(st as u32 as u64)); }
}

/// After execve: the registration is gone, so registering succeeds.
pub fn rseq_exec_check() -> c_int {
    let r = rseq_call(main_area(), SZ, 0, RSEQ_SIG);
    if r == 0 { 0 } else { 20 }
}
