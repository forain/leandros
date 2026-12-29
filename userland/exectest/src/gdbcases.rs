//! gdbcases — the part of ptrace(2) that a debugger needs: breakpoints, single steps, registers and memory written, calls into
//! the program, thread events, and what a tracer may not write. Part of `exectest ptrace <0|1>`; `exectest ptrace gdb` runs
//! these alone. They need no root and hold on Linux too, except where `ours` is asked. Reference: Linux `kernel/ptrace.c`,
//! `arch/x86/kernel/{ptrace,step}.c`, `arch/arm64/kernel/{ptrace,debug-monitors}.c`.

use super::tracecases::*;
use super::*;
use core::ptr::{addr_of, null, null_mut, read_volatile, write_volatile};

extern "C" {
    fn signal(sig: c_int, handler: usize) -> usize;
    fn pthread_join(t: usize, ret: *mut *mut c_void) -> c_int;
}

const SIGCHLD: c_int = 17;
const TRAP_TRACE: i32 = 2;

/// Places in the general register set, the breakpoint instruction and its length, the system call instruction and its length.
#[cfg(target_arch = "x86_64")]
mod a {
    pub const N: usize = 27;
    pub const PC: usize = 16;
    pub const SP: usize = 19;
    pub const ARG: usize = 14;
    pub const RET: usize = 10;
    pub const NR: usize = 10;
    pub const BRK: (u64, u64) = (0xcc, 0xff);
    /// The program counter is behind an `int3`.
    pub const BRK_LEN: u64 = 1;
    pub const BRK_CODE: i32 = 0x80;
    pub const CALL: (u64, u64, u64) = (0x050f, 0xffff, 2);
}
#[cfg(target_arch = "aarch64")]
mod a {
    pub const N: usize = 34;
    pub const PC: usize = 32;
    pub const SP: usize = 31;
    pub const ARG: usize = 0;
    pub const RET: usize = 0;
    pub const NR: usize = 8;
    pub const BRK: (u64, u64) = (0xd420_0000, 0xffff_ffff);
    pub const BRK_LEN: u64 = 0;
    pub const BRK_CODE: i32 = 1;
    pub const CALL: (u64, u64, u64) = (0xd400_0001, 0xffff_ffff, 4);
}
#[cfg(target_arch = "x86_64")]
mod n { pub const GETPID: i64 = 39; pub const WAIT4: i64 = 61; }
#[cfg(target_arch = "aarch64")]
mod n { pub const GETPID: i64 = 172; pub const WAIT4: i64 = 260; }

type Regs = [u64; a::N];

unsafe fn regs(pid: pid_t) -> Regs {
    let mut r = [0u64; a::N];
    let mut iov = [r.as_mut_ptr() as i64, (a::N * 8) as i64];
    if pt(GETREGSET, pid, 1, iov.as_mut_ptr() as i64) != 0 { return [0; a::N]; }
    r
}
unsafe fn set_regs(pid: pid_t, r: &Regs) -> i64 {
    let mut iov = [r.as_ptr() as i64, (a::N * 8) as i64];
    pt(SETREGSET, pid, 1, iov.as_mut_ptr() as i64)
}
/// One register alone.
unsafe fn set_reg(pid: pid_t, i: usize, v: u64) -> i64 {
    let mut r = regs(pid);
    r[i] = v;
    set_regs(pid, &r)
}
/// The number of the system call a stop is in, -1 for none.
unsafe fn set_nr(pid: pid_t, nr: i32) -> i64 {
    #[cfg(target_arch = "x86_64")]
    { set_reg(pid, 15, nr as i64 as u64) }
    #[cfg(target_arch = "aarch64")]
    {
        let mut iov = [&nr as *const i32 as i64, 4];
        pt(SETREGSET, pid, 0x404, iov.as_mut_ptr() as i64)
    }
}
unsafe fn peek(pid: pid_t, at: u64) -> u64 {
    let mut w = 0u64;
    if pt(PEEKDATA, pid, at as i64, &mut w as *mut u64 as i64) == 0 { w } else { 0 }
}
unsafe fn poke(pid: pid_t, at: u64, w: u64) -> i64 { pt(POKEDATA, pid, at as i64, w as i64) }
/// Put a breakpoint at `at`. Returns the word that was there.
unsafe fn plant(pid: pid_t, at: u64) -> Option<u64> {
    let was = peek(pid, at);
    (poke(pid, at, was & !a::BRK.1 | a::BRK.0) == 0 && peek(pid, at) != was).then_some(was)
}
/// `si_code` of the signal `pid` stopped with.
unsafe fn si_code(pid: pid_t) -> i32 {
    let mut b = [0i32; 32];
    if pt(GETSIGINFO, pid, 0, b.as_mut_ptr() as i64) == 0 && b[0] == SIGTRAP { b[2] } else { -1000 }
}
unsafe fn go(req: i64, pid: pid_t) -> Option<c_int> { if pt(req, pid, 0, 0) == 0 { status_of(pid) } else { None } }

#[inline(never)]
#[no_mangle]
extern "C" fn gdb_probe(n: u64) -> u64 {
    // The compiler must neither fold the call nor make a second copy of the function.
    let n = unsafe { read_volatile(&n) };
    n * 3 + 1
}
#[inline(never)]
#[no_mangle]
extern "C" fn gdb_landing(n: u64) -> u64 { unsafe { read_volatile(&n) ^ 0x55 } }
fn probe_at() -> u64 { gdb_probe as extern "C" fn(u64) -> u64 as usize as u64 }
fn landing_at() -> u64 { gdb_landing as extern "C" fn(u64) -> u64 as usize as u64 }

unsafe fn call_probe() -> ! {
    let f: extern "C" fn(u64) -> u64 = read_volatile(&(gdb_probe as extern "C" fn(u64) -> u64));
    _exit(f(5) as c_int)
}

/// A breakpoint: hit, read and write registers there, take it out, step over the instruction, go on.
unsafe fn breakpoint() -> c_int {
    let at = probe_at();
    let own = read_volatile(at as *const u32);
    let c = traced_child(as_is, call_probe);
    step!(1, c > 0);
    let Some(was) = plant(c, at) else { return 2 };
    step!(3, was as u32 == own && read_volatile(at as *const u32) == own);
    step!(4, go(CONT, c) == stopped(SIGTRAP) && si_code(c) == a::BRK_CODE);
    let mut r = regs(c);
    step!(5, r[a::PC] == at + a::BRK_LEN && r[a::ARG] == 5);
    r[a::ARG] = 7;
    r[a::PC] = at;
    step!(6, set_regs(c, &r) == 0 && regs(c) == r);
    step!(7, poke(c, at, was) == 0 && peek(c, at) == was);
    step!(8, go(SINGLESTEP, c) == stopped(SIGTRAP) && si_code(c) == TRAP_TRACE);
    let pc = regs(c)[a::PC];
    step!(9, pc > at && pc < at + 16);
    step!(10, go(CONT, c) == exited(22));
    0
}

static RO: [u64; 512] = [7; 512];

/// A process of its own answers with what is in memory now.
unsafe fn fork_reads() -> ! {
    let c = fork();
    if c == 0 { _exit(read_volatile(addr_of!(RO[300])) as c_int); }
    let mut st = 0;
    if waitpid(c, &mut st, 0) != c { _exit(1); }
    _exit(wexitstatus(st))
}

/// Memory: a read-only private page is changed for the tracee (and its children) alone, never in the file; a shared one only
/// where the program may write.
unsafe fn memory() -> c_int {
    let c = traced_child(as_is, fork_reads);
    step!(1, c > 0 && poke(c, addr_of!(RO[300]) as u64, 9) == 0);
    step!(2, read_volatile(addr_of!(RO[300])) == 7);
    step!(3, pt(CONT, c, 0, 0) == 0);
    let mut st = status_of(c);
    // The SIGCHLD.
    if st == stopped(SIGCHLD) { st = go(CONT, c); }
    step!(4, st == exited(9));

    let fd = open(b"/proc/self/exe\0".as_ptr(), O_RDONLY);
    let file = mmap(null_mut(), 8192, 1, 2, fd, 0) as u64;
    let shared_file = mmap(null_mut(), 8192, 1, 1, fd, 0) as u64;
    let shared = mmap(null_mut(), 8192, 3, 0x21, -1, 0) as u64;
    let shared_ro = mmap(null_mut(), 8192, 1, 0x21, -1, 0) as u64;
    let none = mmap(null_mut(), 8192, 0, 0x22, -1, 0) as u64;
    let gone = mmap(null_mut(), 8192, 0, 0x22, -1, 0) as u64;
    munmap(gone as *mut c_void, 8192);
    let first = u64::from_le_bytes(*b"\x7fELF\x02\x01\x01\0");
    let c = traced_child(as_is, fork_reads);
    step!(5, c > 0 && fd >= 0 && peek(c, file) == first);
    // Across the border of two pages, neither of which is there yet.
    step!(6, poke(c, file, 1) == 0 && poke(c, file + 4092, 0x1122_3344_5566_7788) == 0);
    step!(7, peek(c, file) == 1 && peek(c, file + 4092) == 0x1122_3344_5566_7788);
    let mut w = 0u64;
    step!(8, read_volatile(file as *const u64) == first && read(fd, &mut w as *mut u64 as *mut u8, 8) == 8 && w == first);
    step!(9, poke(c, shared, 5) == 0 && read_volatile(shared as *const u64) == 5);
    step!(10, poke(c, shared_file, 5) == EIO && poke(c, shared_ro, 5) == EIO && poke(c, gone, 5) == EIO);
    step!(11, poke(c, 8, 5) == EIO && poke(c, u64::MAX - 4095, 5) == EIO && poke(c, 1 << 63, 5) == EIO);
    // Without any access right, but private: the tracee gets a page of its own.
    step!(12, poke(c, none, 5) == 0 && peek(c, none) == 5);
    step!(13, peek(c, shared_file) == first && peek(c, shared_ro) == 0);
    0
}

/// Two getppid(), then a child, which nobody steps.
unsafe fn steps_target() -> ! {
    for _ in 0..2 { syscall(nr::GETPPID); }
    let c = syscall(nr::CLONE, SIGCHLD as i64, 0i64, 0i64, 0i64, 0i64);
    if c == 0 { _exit(3); }
    let mut st = 0i32;
    let r = syscall(n::WAIT4, c, &mut st as *mut i32 as i64, 0i64, 0i64);
    _exit(if r == c && st == 3 << 8 { 5 } else { 6 })
}

/// From a stop to the end of the program in single steps. A system call is one of them.
unsafe fn steps() -> c_int {
    let me = getpid();
    let c = traced_child(as_is, steps_target);
    step!(1, c > 0);
    let mut seen = 0;
    for _ in 0..50_000 {
        let r = regs(c);
        let call = peek(c, r[a::PC]) & a::CALL.1 == a::CALL.0;
        match go(SINGLESTEP, c) {
            st if st == exited(5) => return if seen == 2 { 0 } else { 2 },
            st if st == stopped(SIGCHLD) => continue,
            st => step!(3, st == stopped(SIGTRAP)),
        }
        let s = regs(c);
        if call {
            step!(4, s[a::PC] == r[a::PC] + a::CALL.2);
            if r[a::NR] == nr::GETPPID as u64 { step!(5, s[a::RET] == me as u64); seen += 1; }
        } else { step!(6, si_code(c) == TRAP_TRACE); }
        // The step itself is not to be seen.
        #[cfg(target_arch = "x86_64")]
        step!(7, s[18] & 0x100 == 0);
        #[cfg(target_arch = "aarch64")]
        step!(7, s[33] & 1 << 21 == 0);
    }
    8
}

static mut HANDLED: c_int = 0;
extern "C" fn on_usr1(_: c_int) { unsafe { write_volatile(core::ptr::addr_of_mut!(HANDLED), 4); } }
unsafe fn raise_usr1() -> ! {
    signal(SIGUSR1, on_usr1 as extern "C" fn(c_int) as usize);
    kill(getpid(), SIGUSR1);
    _exit(read_volatile(addr_of!(HANDLED)))
}

/// A step with a signal ends at the first instruction of its handler, and the handler's return goes on without steps.
unsafe fn step_handler() -> c_int {
    let c = traced_child(as_is, raise_usr1);
    step!(1, c > 0 && go(CONT, c) == stopped(SIGUSR1));
    step!(2, pt(SINGLESTEP, c, 0, SIGUSR1 as i64) == 0 && status_of(c) == stopped(SIGTRAP));
    step!(3, regs(c)[a::PC] == on_usr1 as extern "C" fn(c_int) as usize as u64);
    step!(4, go(SINGLESTEP, c) == stopped(SIGTRAP));
    step!(5, go(CONT, c) == exited(4));
    0
}

static mut FDS: [c_int; 2] = [0; 2];
unsafe fn read_one() -> ! {
    let mut b = 0u8;
    let r = read(read_volatile(addr_of!(FDS[0])), &mut b, 1);
    _exit(if r == 1 { b as c_int } else { 100 })
}

/// As gdb's `call`: in a program that waits in read(2), run a function, put everything back; the program still waits.
unsafe fn inferior_call() -> c_int {
    let mut fds = [0; 2];
    step!(1, pipe(fds.as_mut_ptr()) == 0);
    write_volatile(core::ptr::addr_of_mut!(FDS), fds);
    let c = traced_child(as_is, read_one);
    step!(2, c > 0 && pt(CONT, c, 0, 0) == 0);
    for _ in 0..10 { nap(); }
    step!(3, kill(c, SIGUSR1) == 0 && status_of(c) == stopped(SIGUSR1));
    let old = regs(c);
    let mut r = old;
    step!(4, plant(c, landing_at()).is_some());
    r[a::PC] = probe_at();
    r[a::ARG] = 11;
    r[a::SP] = (old[a::SP] - 1024) & !15;
    #[cfg(target_arch = "x86_64")]
    {
        r[a::SP] -= 8;
        r[15] = u64::MAX;
        step!(5, poke(c, r[a::SP], landing_at()) == 0);
    }
    #[cfg(target_arch = "aarch64")]
    { r[30] = landing_at(); }
    step!(6, set_regs(c, &r) == 0 && go(CONT, c) == stopped(SIGTRAP));
    let s = regs(c);
    step!(7, s[a::PC] == landing_at() + a::BRK_LEN && s[a::RET] == 34);
    step!(8, set_regs(c, &old) == 0 && pt(CONT, c, 0, 0) == 0);
    for _ in 0..10 { nap(); }
    let mut st = 0;
    step!(9, waitpid(c, &mut st, WNOHANG) == 0);
    step!(10, write(fds[1], b"*".as_ptr(), 1) == 1 && status_of(c) == exited(b'*' as c_int));
    0
}

unsafe fn three_calls() -> ! {
    let me = syscall(n::GETPID);
    let r = [syscall(nr::GETPPID), syscall(nr::GETPPID), syscall(nr::GETPPID)];
    _exit((r[0] == me) as c_int | ((r[1] == 77) as c_int) << 1 | ((r[2] == 78) as c_int) << 2)
}

/// The tracer makes another call of it, cancels it, changes the result.
unsafe fn change_calls() -> c_int {
    let c = traced_child(as_is, three_calls);
    step!(1, c > 0 && pt(SETOPTIONS, c, 0, O_SYSGOOD) == 0);
    let mut calls = 0;
    for _ in 0..200 {
        let st = go(SYSCALL, c);
        if st == exited(7) { return if calls == 3 { 0 } else { 2 }; }
        step!(3, st == stopped(SIGTRAP | 0x80));
        let mut b = [0u64; 11];
        pt(GET_SYSCALL_INFO, c, 88, b.as_mut_ptr() as i64);
        if b[0] as u32 != 1 || b[3] != nr::GETPPID as u64 { continue; }
        calls += 1;
        match calls {
            1 => step!(4, set_nr(c, n::GETPID as i32) == 0),
            2 => step!(5, set_nr(c, -1) == 0 && set_reg(c, a::RET, 77) == 0),
            _ => {}
        }
        step!(6, go(SYSCALL, c) == stopped(SIGTRAP | 0x80));
        if calls == 3 { step!(7, set_reg(c, a::RET, 78) == 0); }
    }
    8
}

/// What would reach beyond the program is refused or left out, and nothing else changes with it.
unsafe fn refuse_regs() -> c_int {
    let own = ours();
    let c = traced_child(as_is, call_probe);
    step!(1, c > 0);
    let old = regs(c);
    let mut fp = [0u8; 528];
    let mut iov = [fp.as_mut_ptr() as i64, 528];
    step!(2, pt(GETREGSET, c, 2, iov.as_mut_ptr() as i64) == 0 && iov[1] == if cfg!(target_arch = "x86_64") { 512 } else { 528 });
    let len = iov[1];
    #[cfg(target_arch = "x86_64")]
    {
        // cs, ss: kernel segments. fs_base, gs_base, rip: not a user address.
        for (i, v) in [(17, 0x08), (17, 0x10), (20, 0x10), (21, 1 << 63), (22, 0xffff_8000_0000_0000), (21, 1 << 47)] {
            step!(3, set_reg(c, i, v) == EIO && regs(c) == old);
        }
        if own {
            step!(4, set_reg(c, a::PC, 1 << 63) == EIO && set_reg(c, a::PC, 1 << 47) == EIO && regs(c) == old);
            // Not even a part of it.
            let mut r = old;
            (r[0], r[17]) = (1, 0x10);
            step!(5, set_regs(c, &r) == EIO && regs(c) == old);
        }
        // Interrupts off, I/O privilege 3, virtual 8086 mode, nested task: the program's flags alone are taken.
        step!(6, set_reg(c, 18, (old[18] & !0x200 | 0x3000 | 0x2_0000) ^ 1) == 0 && regs(c)[18] == old[18] ^ 1);
        step!(7, set_regs(c, &old) == 0);
        // The debug registers: a debugger clears them in any case.
        step!(8, pt(6, c, 848 + 56, 0) == 0 && pt(6, c, 848 + 32, 0) == EIO && pt(6, c, 4, 0) == EIO && pt(6, c, 912, 0) == EIO);
        if own { step!(9, pt(6, c, 848, 4096) == -28); }
        // MXCSR with bits the CPU does not have.
        let good = fp;
        fp[24..28].copy_from_slice(&[0xff; 4]);
        step!(10, pt(SETREGSET, c, 2, iov.as_mut_ptr() as i64) == EINVAL && pt(15, c, 0, fp.as_ptr() as i64) == EINVAL);
        fp = good;
    }
    #[cfg(target_arch = "aarch64")]
    {
        // Kernel levels, 32-bit state, interrupts off.
        for v in [4, 5, 9, 0x10, 0x80, 0x3c0] { step!(3, set_reg(c, 33, old[33] | v) == EINVAL && regs(c) == old); }
        // PAN and the step bit are not the tracer's.
        step!(4, set_reg(c, 33, old[33] ^ 1 << 31 ^ 1 << 22 ^ 1 << 21) == 0);
        if own { step!(5, regs(c)[33] == old[33] ^ 1 << 31); }
        step!(6, set_regs(c, &old) == 0 && !own || regs(c) == old);
    }
    // A vector register goes in and comes back, the rest of the program's state with it.
    let v = if cfg!(target_arch = "x86_64") { 160 } else { 0 };
    fp[v] ^= 0xff;
    iov = [fp.as_mut_ptr() as i64, len];
    step!(11, pt(SETREGSET, c, 2, iov.as_mut_ptr() as i64) == 0);
    let mut back = [0u8; 528];
    iov = [back.as_mut_ptr() as i64, len];
    step!(12, pt(GETREGSET, c, 2, iov.as_mut_ptr() as i64) == 0 && back[v] == fp[v]);
    iov[1] = 7;
    step!(13, pt(SETREGSET, c, 1, iov.as_mut_ptr() as i64) == EINVAL && pt(SETREGSET, c, 0x7777, iov.as_mut_ptr() as i64) == EINVAL);
    step!(14, go(CONT, c) == exited(16));
    0
}

/// The signal of a stop and the mask can be changed, but never so that SIGKILL or SIGSTOP is blocked.
unsafe fn signal_state() -> c_int {
    let c = traced_child(as_is, term_self);
    step!(1, c > 0 && go(CONT, c) == stopped(SIGTERM));
    let (mut m, mut was) = ([u64::MAX, 0], 1u64);
    let p = m.as_mut_ptr() as i64;
    let none = p + 8;
    step!(2, pt(GETSIGMASK, c, 8, &mut was as *mut u64 as i64) == 0 && was == 0 && pt(GETSIGMASK, c, 4, p) == EINVAL);
    step!(3, pt(SETSIGMASK, c, 8, p) == 0 && pt(GETSIGMASK, c, 8, p) == 0 && read_volatile(m.as_ptr()) == !(1 << 8 | 1 << 18));
    step!(4, pt(SETSIGMASK, c, 8, none) == 0);
    let mut info = [0i32; 32];
    let q = info.as_mut_ptr() as i64;
    step!(5, pt(GETSIGINFO, c, 0, q) == 0 && info[4] == c);
    write_volatile(&mut info[4], 4321);
    step!(6, pt(SETSIGINFO, c, 0, q) == 0);
    let mut back = [0i32; 32];
    step!(7, pt(GETSIGINFO, c, 0, back.as_mut_ptr() as i64) == 0 && back[0] == SIGTERM && back[4] == 4321);
    step!(8, go(CONT, c) == exited(7));
    0
}

extern "C" fn thread_main(_: *mut c_void) -> *mut c_void { null_mut() }
unsafe fn threads_target() -> ! {
    let mut t = 0usize;
    if pthread_create(&mut t, null(), thread_main, null_mut()) != 0 { _exit(1); }
    pthread_join(t, null_mut());
    // Not before the end of the thread was seen: wait then says the process's status for it.
    kill(getpid(), SIGTERM);
    _exit(6)
}

/// A thread is reported when it starts, can be stepped by itself, and is reported when it ends; so is the process, whatever ends it.
unsafe fn threads() -> c_int {
    let c = traced_child(as_is, threads_target);
    step!(1, c > 0 && pt(SETOPTIONS, c, 0, O_CLONE | O_EXIT) == 0 && go(CONT, c) == event(3));
    let t = message(c);
    step!(2, t > 0 && t != c && status_of(t) == stopped(SIGSTOP));
    for _ in 0..5 { step!(3, go(SINGLESTEP, t) == stopped(SIGTRAP)); }
    // The end of the thread waits for a lock that its maker holds around the clone.
    step!(4, pt(CONT, c, 0, 0) == 0);
    step!(5, go(CONT, t) == event(6) && message(t) == 0 && go(CONT, t) == exited(0));
    step!(6, status_of(c) == stopped(SIGTERM) && go(CONT, c) == event(6) && message(c) == 6 << 8 && go(CONT, c) == exited(6));
    let c = traced_child(as_is, term_self);
    step!(7, c > 0 && pt(SETOPTIONS, c, 0, O_EXIT) == 0 && go(CONT, c) == stopped(SIGTERM));
    step!(8, pt(CONT, c, 0, SIGTERM as i64) == 0 && status_of(c) == event(6) && message(c) == SIGTERM);
    step!(9, go(CONT, c) == Some(SIGTERM));
    0
}

/// Scope 1 lets a sibling attach to this one.
unsafe fn anyone() -> bool { prctl(PR_SET_PTRACER, -1i64, 0i64, 0i64, 0i64); true }

/// The tracer dies while its tracee steps, and lets one go that it stepped: both live on.
unsafe fn step_and_leave() -> c_int {
    for round in 0..20 {
        let c = target(anyone);
        step!(1, c > 0);
        let t = fork();
        if t == 0 {
            if pt(SEIZE, c, 0, 0) != 0 || pt(INTERRUPT, c, 0, 0) != 0 || status_of(c) != event(128) { _exit(1); }
            if pt(SINGLESTEP, c, 0, 0) != 0 { _exit(2); }
            if round % 2 == 0 { _exit(0); }
            _exit(if status_of(c) == stopped(SIGTRAP) && pt(DETACH, c, 0, 0) == 0 { 0 } else { 3 });
        }
        step!(2, status_of(t) == exited(0));
        // Linux leaves the trap flag to a tracee whose tracer died.
        if round % 2 == 1 || ours() {
            for _ in 0..3 { nap(); }
            let mut st = 0;
            step!(3, waitpid(c, &mut st, WNOHANG) == 0);
        }
        kill(c, SIGKILL);
        status_of(c);
    }
    0
}

pub unsafe fn run_all() -> c_int {
    let mut f = 0;
    f += case(b"ptrace_breakpoint\0", || unsafe { breakpoint() });
    f += case(b"ptrace_poke\0", || unsafe { memory() });
    f += case(b"ptrace_steps\0", || unsafe { steps() });
    f += case(b"ptrace_step_handler\0", || unsafe { step_handler() });
    f += case(b"ptrace_inferior_call\0", || unsafe { inferior_call() });
    f += case(b"ptrace_change_calls\0", || unsafe { change_calls() });
    f += case(b"ptrace_refuse_regs\0", || unsafe { refuse_regs() });
    f += case(b"ptrace_signal_state\0", || unsafe { signal_state() });
    f += case(b"ptrace_threads\0", || unsafe { threads() });
    f += case(b"ptrace_step_and_leave\0", || unsafe { step_and_leave() });
    f
}
