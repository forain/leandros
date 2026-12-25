//! Linux-visible process facts (AT_HWCAP, uname, affinity, getsid on a zombie), affinity placement, restartable
//! syscalls across migration, and the x86_64 SYSRET edge cases.

use crate::sys::*;

/// L10.8: Linux-visible process facts: AT_HWCAP, uname release, the stored per-thread affinity mask (round trip + fork
/// inheritance), getsid on a zombie. Raw syscalls for affinity: the libc had no wrappers.
pub fn linux_compat_facts() {
    let hw = unsafe { libc::getauxval(libc::AT_HWCAP) };
    if hw == 0 { fail!("auxv_hwcap", "getauxval(AT_HWCAP)=0 errno={}\n", errno()); }
    else { say!("  AT_HWCAP={}\n", hx(hw as u64)); pass("auxv_hwcap"); }

    let mut u: libc::utsname = zeroed();
    if unsafe { libc::uname(&mut u) } != 0 { fail!("uname_release", "uname errno={}\n", errno()); }
    else {
        let rel = bstr(unsafe { std::slice::from_raw_parts(u.release.as_ptr().cast::<u8>(), u.release.len()) });
        if rel != "6.0.0-leandros" { fail!("uname_release", "release={}\n", rel); } else { pass("uname_release"); }
    }

    let (mut all, mut one, mut got) = (0u64, 1u64, 0u64);
    let getaff = |m: &mut u64| unsafe { libc::syscall(libc::SYS_sched_getaffinity, 0usize, 8usize, m as *mut u64) } as i64;
    let setaff = |pid: usize, m: &u64| unsafe { libc::syscall(libc::SYS_sched_setaffinity, pid, 8usize, m as *const u64) } as i64;
    let r = getaff(&mut all);
    if r <= 0 || all == 0 { fail!("affinity_roundtrip", "getaffinity r={} errno={}\n", r, errno()); return; }
    if setaff(0, &one) != 0 {
        fail!("affinity_roundtrip", "setaffinity errno={}\n", errno());
    } else if getaff(&mut got) <= 0 || got != 1 {
        fail!("affinity_roundtrip", "got={} want 1 (all={})\n", hx(got), hx(all));
    } else {
        pass("affinity_roundtrip");
        let c = fork();
        if c == 0 {
            let mut m = 0u64;
            exit_(if getaff(&mut m) > 0 && m == 1 { 0 } else { 1 });
        }
        let mut st = 0;
        if c < 0 || waitpid(c, Some(&mut st), 0) != c || !wifexited(st) || wexitstatus(st) != 0 { fail!("affinity_inherit", "child status={}\n", hx(st as u32 as u64)); }
        else { pass("affinity_inherit"); }
        let zero = 0u64;
        set_errno(0);
        if setaff(0, &zero) != -1 || errno() != libc::EINVAL { fail!("affinity_empty_einval", "errno={}\n", errno()); }
        else { pass("affinity_empty_einval"); }
        let _ = &mut one;
    }
    setaff(0, &all);

    let z = fork();
    if z == 0 { exit_(0); }
    if z < 0 { fail!("getsid_zombie", "fork errno={}\n", errno()); return; }
    let mut si: libc::siginfo_t = zeroed();
    // Raw waitid: the old libc wrapper did not honor WNOWAIT.
    let wr = unsafe { libc::syscall(libc::SYS_waitid, libc::P_PID as usize, z as usize, &mut si as *mut libc::siginfo_t, (libc::WEXITED | libc::WNOWAIT) as usize, 0usize) } as i64;
    if wr != 0 { say!("  waitid(WNOWAIT) r={} errno={}\n", wr, errno()); usleep(300000); }
    let (zs, me) = unsafe { (libc::getsid(z), libc::getsid(0)) };
    if zs != me { fail!("getsid_zombie", "getsid(zombie)={} errno={} want {}\n", zs, errno(), me); }
    else { pass("getsid_zombie"); }
    waitpid(z, None, 0);
}

/// L10.8 follow-up: placement honours sched_setaffinity. The scheduler must run a pinned task only on its CPUs: sample
/// getcpu() while busy.
fn sample_cpus(want: i32, n: i32, bad_cpu: &mut i32) -> i32 {
    let mut bad = 0;
    for _ in 0..n {
        let (mut cpu, mut node) = (99u32, 99u32);
        for k in 0..2000 { unsafe { std::ptr::read_volatile(&k); } }
        if unsafe { libc::syscall(libc::SYS_getcpu, &mut cpu as *mut u32, &mut node as *mut u32, 0usize) } != 0 { return -1; }
        if cpu as i32 != want || node != 0 { bad += 1; *bad_cpu = cpu as i32; }
    }
    bad
}

fn pin_self(cpu: u32) -> i32 {
    let m: u64 = 1u64 << cpu;
    unsafe { libc::syscall(libc::SYS_sched_setaffinity, 0usize, 8usize, &m as *const u64) as i32 }
}

pub fn affinity_placement() {
    let mut all = 0u64;
    if unsafe { libc::syscall(libc::SYS_sched_getaffinity, 0usize, 8usize, &mut all as *mut u64) } <= 0 || (all & 3) != 3 {
        say!("  affinity_placement: <2 CPUs, skipped\n");
        return;
    }
    let mut bc = -1;
    if pin_self(1) != 0 { fail!("affinity_pin_cpu1", "setaffinity errno={}\n", errno()); return; }
    let mut bad = sample_cpus(1, 1000, &mut bc);
    if bad != 0 { fail!("affinity_pin_cpu1", "{}/1000 samples off CPU 1 (last {})\n", bad, bc); } else { pass("affinity_pin_cpu1"); }
    if pin_self(0) != 0 { fail!("affinity_pin_cpu0", "setaffinity errno={}\n", errno()); return; }
    bad = sample_cpus(0, 1000, &mut bc);
    if bad != 0 { fail!("affinity_pin_cpu0", "{}/1000 samples off CPU 0 (last {})\n", bad, bc); } else { pass("affinity_pin_cpu0"); }
    unsafe { libc::syscall(libc::SYS_sched_setaffinity, 0usize, 8usize, &all as *const u64); }

    // A blocked child pinned by the parent must wake on its CPU.
    let (Some(pfd), Some(rfd)) = (pipe(), pipe()) else { fail!("affinity_pin_other", "pipe errno={}\n", errno()); return; };
    let c = fork();
    if c == 0 {
        let mut cb = -1;
        close(pfd[1]); close(rfd[0]);
        let mut b = [0u8; 1];
        if read_fd(pfd[0], &mut b) != 1 { exit_(2); }
        exit_(if sample_cpus(1, 1000, &mut cb) == 0 { 0 } else { 1 });
    }
    close(pfd[0]); close(rfd[1]);
    usleep(50000);
    let one: u64 = 2;
    let sr = unsafe { libc::syscall(libc::SYS_sched_setaffinity, c as usize, 8usize, &one as *const u64) } as i64;
    write_fd(pfd[1], b"x");
    let mut st = 0;
    if c < 0 || sr != 0 || waitpid(c, Some(&mut st), 0) != c || !wifexited(st) || wexitstatus(st) != 0 { fail!("affinity_pin_other", "set={} status={}\n", sr, hx(st as u32 as u64)); }
    else { pass("affinity_pin_other"); }
    close(pfd[1]); close(rfd[0]);
}

#[cfg(target_arch = "x86_64")]
extern "C" fn forge_rip_handler(_sig: c_int, _si: *mut libc::siginfo_t, uc: *mut c_void) {
    let uc = uc.cast::<libc::ucontext_t>();
    unsafe { (*uc).uc_mcontext.gregs[libc::REG_RIP as usize] = 0x800000000000; }
}

/// x86exit: the syscall exit takes sysretq only for a canonical user RIP. A SYSCALL whose next instruction lies on the
/// non-canonical side of the user address space leaves a non-canonical RCX; SYSRET to it would #GP in ring 0.
///   sysret_edge_canon   code ending at the last canonical byte (RIP after the syscall = 0x7fffffffffff): returns the
///                       right value
///   sysret_edge_noncanon  `syscall` as the last two canonical bytes (RIP after = 0x800000000000): the process dies by a
///                       signal, the kernel and its siblings keep running
///   gs_base_syscall     ARCH_SET_GS survives syscalls (exit path rewrites GS)
#[cfg(target_arch = "x86_64")]
pub fn sysret_edge() {
    let n = "sysret_edge";
    let top: usize = 0x00007ffffffff000;
    let m = unsafe { libc::mmap(top as *mut c_void, 4096, libc::PROT_READ | libc::PROT_WRITE, libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | libc::MAP_FIXED_NOREPLACE, -1, 0) };
    if m as usize != top {
        let e = errno();
        let last = std::fs::read_to_string("/proc/self/maps").ok().and_then(|t| t.lines().last().map(|l| l.chars().take(199).collect::<String>())).unwrap_or_default();
        skip(n, &format!("cannot map the last canonical user page ({}; top map: {})", strerror(e), last));
        return;
    }
    // mov eax, 110 (getppid); syscall; ret  — ret is the very last byte.
    const CANON: [u8; 8] = [0xb8, 0x6e, 0, 0, 0, 0x0f, 0x05, 0xc3];
    let code = (top + 4096 - CANON.len()) as *mut u8;
    unsafe { std::ptr::copy_nonoverlapping(CANON.as_ptr(), code, CANON.len()); }
    let nc = (top + 4096 - 2) as *mut u8;
    if unsafe { libc::mprotect(m, 4096, libc::PROT_READ | libc::PROT_EXEC) } != 0 { skip(n, "mprotect RX failed (W^X)"); unsafe { libc::munmap(m, 4096); } return; }
    let f: extern "C" fn() -> i64 = unsafe { std::mem::transmute(code) };
    let want = unsafe { libc::getppid() } as i64;
    let mut ok = true;
    for _ in 0..1000 { if f() != want { ok = false; break; } }
    if ok { pass("sysret_edge_canon"); } else { fail!("sysret_edge_canon", "ret != getppid()"); }

    // last two bytes: syscall; the next RIP (0x800000000000) is non-canonical
    if unsafe { libc::mprotect(m, 4096, libc::PROT_READ | libc::PROT_WRITE) } != 0 { skip("sysret_edge_noncanon", "mprotect RW failed"); unsafe { libc::munmap(m, 4096); } return; }
    unsafe { *nc = 0x0f; *nc.add(1) = 0x05; }
    if unsafe { libc::mprotect(m, 4096, libc::PROT_READ | libc::PROT_EXEC) } != 0 { skip("sysret_edge_noncanon", "mprotect RX failed"); unsafe { libc::munmap(m, 4096); } return; }
    let mut c = fork();
    if c == 0 {
        let mut r: i64 = 110;
        unsafe { core::arch::asm!("call {f}", f = in(reg) nc, inout("rax") r, clobber_abi("C")); }
        let _ = r;
        exit_(77); // must not come back
    }
    let mut st = 0;
    if c < 0 || waitpid(c, Some(&mut st), 0) != c { fail!("sysret_edge_noncanon", "fork/wait failed"); }
    else if wifsignaled(st) && wtermsig(st) == libc::SIGSEGV { pass("sysret_edge_noncanon"); }
    else { fail!("sysret_edge_noncanon", "child not killed by SIGSEGV (status 0x{:x})", st); }
    // sigreturn with a forged non-canonical RIP in the ucontext: SIGSEGV, never an iretq #GP in ring 0.
    c = fork();
    if c == 0 {
        let mut sa: libc::sigaction = zeroed();
        sa.sa_sigaction = forge_rip_handler as *const () as usize; sa.sa_flags = libc::SA_SIGINFO;
        unsafe { libc::sigaction(libc::SIGUSR1, &sa, std::ptr::null_mut()); libc::raise(libc::SIGUSR1); }
        exit_(77); // must not come back
    }
    st = 0;
    if c < 0 || waitpid(c, Some(&mut st), 0) != c { fail!("sigreturn_noncanon", "fork/wait failed"); }
    else if wifsignaled(st) && wtermsig(st) == libc::SIGSEGV { pass("sigreturn_noncanon"); }
    else { fail!("sigreturn_noncanon", "child not killed by SIGSEGV (status 0x{:x})", st); }
    // the parent is unharmed
    if unsafe { libc::getppid() } as i64 == want { pass("sysret_edge_after_kill"); } else { fail!("sysret_edge_after_kill", "getppid changed"); }
    unsafe { libc::munmap(m, 4096); }

    // GS base set by ARCH_SET_GS is intact after syscalls (sysret path).
    static mut GSBUF: [u64; 2] = [0x1122334455667788, 0];
    let gs = std::ptr::addr_of_mut!(GSBUF) as usize;
    if unsafe { libc::syscall(libc::SYS_arch_prctl, 0x1001usize /* ARCH_SET_GS */, gs) } != 0 {
        skip("gs_base_syscall", "ARCH_SET_GS unsupported");
        return;
    }
    let mut v: u64 = 0;
    ok = true;
    for _ in 0..1000 {
        unsafe { libc::syscall(libc::SYS_getppid); }
        unsafe { core::arch::asm!("mov {v}, qword ptr gs:[0]", v = out(reg) v, options(nostack, readonly, preserves_flags)); }
        if v != 0x1122334455667788 { ok = false; break; }
    }
    unsafe { libc::syscall(libc::SYS_arch_prctl, 0x1001usize, 0usize); }
    if ok { pass("gs_base_syscall"); } else { fail!("gs_base_syscall", "gs:0 = {}", hx(v)); }
}

/// F4 scwork: a signal interrupts a restartable read() (SA_RESTART handler), and the task is migrated between CPUs around
/// the interruption. The restart record must follow the task: the read restarts (no EINTR, no lost restart) and returns
/// the byte written afterwards.
extern "C" fn rm_handler(_sig: c_int) {}

pub fn restart_migrate() {
    let (Some(pfd), Some(rfd)) = (pipe(), pipe()) else { fail!("restart_migrate", "pipe: {}\n", errno()); return; };
    let ncpu = ncpu();
    let c = fork();
    if c == 0 {
        let mut sa: libc::sigaction = zeroed();
        sa.sa_sigaction = rm_handler as *const () as usize; sa.sa_flags = libc::SA_RESTART;
        unsafe { libc::sigaction(libc::SIGUSR1, &sa, std::ptr::null_mut()); }
        write_fd(rfd[1], &[1]);
        let mut b = [0u8; 1];
        let n = read_fd(pfd[0], &mut b);
        let rc = if n == 1 && b[0] == b'x' { 0 } else if n < 0 && errno() == libc::EINTR { 2 } else { 3 };
        exit_(rc);
    }
    let mut r = [0u8; 1];
    read_fd(rfd[0], &mut r);
    let mut i = 0;
    while i < 200 && c > 0 {
        let mut m: libc::cpu_set_t = zeroed();
        unsafe { libc::CPU_SET((i % (if ncpu > 0 { ncpu } else { 1 })) as usize, &mut m); }
        unsafe { libc::syscall(libc::SYS_sched_setaffinity, c as usize, std::mem::size_of::<libc::cpu_set_t>(), &m as *const libc::cpu_set_t); }
        unsafe { libc::kill(c, libc::SIGUSR1); }
        if i % 8 == 0 { usleep(200); }
        i += 1;
    }
    write_fd(pfd[1], b"x");
    let mut st = 0;
    if c < 0 || waitpid(c, Some(&mut st), 0) != c || !wifexited(st) || wexitstatus(st) != 0 { fail!("restart_migrate", "status={} (2 = spurious EINTR)\n", hx(st as u32 as u64)); }
    else { pass("restart_migrate"); }
    close(pfd[0]); close(pfd[1]); close(rfd[0]); close(rfd[1]);
}
