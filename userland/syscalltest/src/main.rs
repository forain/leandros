//! syscalltest — splice(2)/tee(2)/vmsplice(2), rseq(2) and the pidfd family, with the results Linux gives. Like nettest
//! and udptest, the same program builds for a Linux host (`cargo run -p syscalltest` in `userland/`) and for LeandrOS
//! (static musl).
//!
//!   syscalltest [-d DIR]...   extra directories for the file-backed splice cases (default: /tmp, plus /root when root)
//!   syscalltest --sysret-edge       the x86_64 SYSRET edge cases alone (the other architectures: SKIP)
//!   syscalltest --user-return       the ret_* cases and rseq_fork_cpu alone, and ret_rt_wake (needs sched.rt=1)
//!   syscalltest --mlock             the mlock_* cases alone
//!   syscalltest --null-bench [iters] [rounds]   getppid() ns/call, median of the rounds
//!   syscalltest --pidfd-zombie-stat | --pidfd-zombie-contend | --pidfd-wake-loop <runs> [cpu-hogs]
//!   syscalltest --rseq-exec-check | --exec-count-check | --comm-check | --mlock-exec-check     (children of the cases, by exec)
//!
//! splice cases: splice_einval splice_espipe splice_file_pipe splice_pipe_file splice_offsets splice_nonblock
//! splice_block_wake splice_cat splice_pipe_pipe vmsplice splice_socket splice_socket_race.
//! rseq cases: rseq_register rseq_cpu_id rseq_abort_signal rseq_abort_preempt rseq_bad_sig rseq_inherit rseq_cs_flags
//! rseq_mm_cid rseq_fork_cpu. Work due at the return to user mode: ret_signal_kill ret_signal_tgkill ret_two_signals
//! ret_sigsuspend_mask. pidfd cases: pidfd_open_errors pidfd_poll_exit pidfd_wake_conmon pidfd_zombie_stat
//! pidfd_zombie_contend pidfd_epoll_et pidfd_waitid pidfd_send_signal pidfd_clone pidfd_getfd pidfd_proc_link
//! pidfd_namespace pidfd_getfd_inet; inet_fork_shared fstat_sock_epoll; vectored I/O (preadv2, preadv2_tty,
//! pwritev2_append, statx_matches_stat, iov_efault_*), bad user pointers (uaccess_*, kaddr_*), mlock_* and the VFS ABI cases.
//!
//! Output: "<name>: PASS|FAIL ...|SKIP ..." per case and a summary "syscalltest: N passed, M failed, K skipped".
//! Exit status = failures (capped at 100).

#[macro_use]
mod sys;
mod fsio;
mod mlock;
mod pidfd;
mod proc;
mod rseq;
mod splice;
mod uaccess;
mod userret;
mod vfsabi;

use sys::*;
use std::sync::atomic::Ordering::Relaxed;

/// A fatal signal used to show only as RC=139: name the case it hit in.
extern "C" fn on_fatal(sig: c_int, si: *mut libc::siginfo_t, _uc: *mut c_void) {
    unsafe {
        // forked children fault on purpose (uaccess cases): stay quiet there
        if libc::getpid() != MAIN_PID.load(Relaxed) { libc::signal(sig, libc::SIG_DFL); libc::raise(sig); return; }
        let mut b = [0 as libc::c_char; 200];
        let last = LAST_CASE.load(Relaxed);
        let last = if last.is_null() { c"(none)".as_ptr() } else { last.cast::<libc::c_char>().cast_const() };
        let l = libc::snprintf(b.as_mut_ptr(), b.len(), c"syscalltest: FATAL signal %d code %d addr %p pid %d tid %ld after case %s\n".as_ptr(),
            sig, (*si).si_code, (*si).si_addr(), libc::getpid(), libc::syscall(libc::SYS_gettid), last);
        if l > 0 { libc::write(1, b.as_ptr().cast(), l as usize); }
        libc::signal(sig, libc::SIG_DFL);
        libc::raise(sig);
    }
}

fn null_bench(args: &[String]) -> i32 {
    // --null-bench [iters] [rounds]: getppid() ns/call, median of the rounds.
    let cl = |s: &str| cs(s);
    let iters: i64 = if args.len() > 2 { (unsafe { libc::atol(cl(&args[2]).as_ptr()) }) as i64 } else { 200000 };
    let mut rounds = if args.len() > 3 { atoi(&args[3]) } else { 5 };
    if rounds > 15 { rounds = 15; }
    let rounds = rounds.max(1) as usize;
    let mut r = [0f64; 15];
    let mut a = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    let mut b = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    for k in 0..rounds {
        unsafe {
            libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut a);
            for _ in 0..iters { libc::syscall(libc::SYS_getppid); }
            libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut b);
        }
        r[k] = (((b.tv_sec - a.tv_sec) as f64) * 1e9 + (b.tv_nsec - a.tv_nsec) as f64) / iters as f64;
    }
    for i in 1..rounds { let mut j = i; while j > 0 && r[j - 1] > r[j] { r.swap(j, j - 1); j -= 1; } }
    say!("null-bench: getppid {:.0} ns/call (median of {}, min {:.0} max {:.0})\n", r[rounds / 2], rounds, r[0], r[rounds - 1]);
    0
}

fn finish() -> i32 {
    let (p, f, s) = totals();
    say!("syscalltest: {} passed, {} failed, {} skipped\n", p, f, s);
    if f > 100 { 100 } else { f }
}

fn main() {
    // std ignores SIGPIPE and takes SIGSEGV/SIGBUS for stack-overflow reports; the cases want the C defaults (a child
    // that faults on purpose is killed by the signal).
    unsafe {
        libc::signal(libc::SIGPIPE, libc::SIG_DFL);
        libc::signal(libc::SIGSEGV, libc::SIG_DFL);
        libc::signal(libc::SIGBUS, libc::SIG_DFL);
    }
    let args: Vec<String> = std::env::args_os().map(|a| a.to_string_lossy().into_owned()).collect();
    let a1 = args.get(1).map(|s| s.as_str());
    if a1 == Some("--null-bench") { std::process::exit(null_bench(&args)); }
    #[cfg(target_arch = "x86_64")]
    if a1 == Some("--sysret-edge") || a1 == Some("--sysret-edge-noncanon") {
        proc::sysret_edge();
        let (p, f, s) = totals();
        say!("syscalltest: {} passed, {} failed, {} skipped\n", p, f, s);
        std::process::exit(if f != 0 { 1 } else { 0 });
    }
    #[cfg(not(target_arch = "x86_64"))]
    if a1.is_some_and(|a| a.starts_with("--sysret-edge")) { say!("sysret_edge: SKIP (an x86_64 instruction)\n"); std::process::exit(0); }
    match a1 {
        Some("--rseq-exec-check") => std::process::exit(rseq::rseq_exec_check()),
        Some("--exec-count-check") => std::process::exit(fsio::exec_count_check()),
        Some("--user-return") => { userret::all(); userret::ret_rt_wake(); std::process::exit(finish()); }
        Some("--mlock") => { mlock::cases(); std::process::exit(finish()); }
        Some("--mlock-exec-check") => std::process::exit(mlock::exec_check()),
        Some("--comm-check") => std::process::exit(vfsabi::comm_check()),
        Some("--pidfd-zombie-stat") => { pidfd::pidfd_zombie_stat(); std::process::exit(if nfail() != 0 { 1 } else { 0 }); }
        Some("--pidfd-zombie-contend") => { pidfd::pidfd_zombie_contend(); std::process::exit(if nfail() != 0 { 1 } else { 0 }); }
        Some("--pidfd-wake-loop") => {
            // Flake hunter: --pidfd-wake-loop <runs> [cpu-hogs]
            let runs = if args.len() > 2 { atoi(&args[2]) } else { 10 };
            let mut hogs = if args.len() > 3 { atoi(&args[3]) } else { 0 };
            // Kill only our own hogs: kill(0, ...) would also hit the caller's shell, which shares our process group
            // (sh -c 'loop' exited 143).
            let mut hp = [0 as pid_t; 64];
            if hogs > 64 { hogs = 64; }
            for h in hp.iter_mut().take(hogs.max(0) as usize) {
                *h = fork();
                if *h == 0 { loop { unsafe { core::arch::asm!("", options(nomem, nostack)); } } }
            }
            for _ in 0..runs { pidfd::pidfd_wake_conmon(); }
            for &h in hp.iter().take(hogs.max(0) as usize) { if h > 0 { unsafe { libc::kill(h, libc::SIGKILL); } waitpid(h, None, 0); } }
            say!("pidfd-wake-loop: {} runs, {} failed\n", runs, nfail());
            std::process::exit(if nfail() > 100 { 100 } else { nfail() });
        }
        _ => {}
    }
    // getopt "d:"
    let mut dirs: Vec<String> = Vec::new();
    {
        let mut i = 1;
        while i < args.len() {
            let a = &args[i];
            if a == "--" { break; }
            if !a.starts_with('-') || a == "-" { break; }
            if a.starts_with("-d") {
                let v = if a.len() > 2 { a[2..].to_string() } else { i += 1; match args.get(i) { Some(v) => v.clone(), None => { eprintln!("usage: syscalltest [-d dir]..."); std::process::exit(2); } } };
                if dirs.len() < 8 { dirs.push(v); }
            } else { eprintln!("usage: syscalltest [-d dir]..."); std::process::exit(2); }
            i += 1;
        }
    }
    if dirs.is_empty() {
        dirs.push("/tmp".into());
        if geteuid() == 0 { dirs.push("/root".into()); }
    }
    unsafe { libc::signal(libc::SIGALRM, rseq::on_alrm as *const () as usize); }
    unsafe {
        let mut fa: libc::sigaction = zeroed();
        MAIN_PID.store(libc::getpid(), Relaxed);
        fa.sa_sigaction = on_fatal as *const () as usize; fa.sa_flags = libc::SA_SIGINFO | libc::SA_RESETHAND;
        for sig in [libc::SIGSEGV, libc::SIGBUS, libc::SIGILL, libc::SIGFPE] { libc::sigaction(sig, &fa, std::ptr::null_mut()); }
    }
    say!("syscalltest: uid {}, {} cpus\n", geteuid() as i32, ncpu());
    // argv[0] for the exec case: the path we were run by, or /proc/self/exe.
    let me: String = if args[0].contains('/') { args[0].clone() } else { "/proc/self/exe".into() };
    let me = me.as_str();
    let d0 = dirs[0].as_str();

    splice::splice_einval(d0);
    proc::restart_migrate();
    splice::splice_espipe(d0);
    for d in &dirs {
        let Some((fd, probe)) = make_file(d, "probe", 1) else { skip("splice_dir", d); continue; };
        close(fd); unlink(&probe);
        splice::splice_file_pipe(d, d);
        splice::splice_pipe_file(d, d);
        splice::splice_offsets(d, d);
        splice::splice_cat(d, d);
    }
    splice::splice_nonblock(d0);
    splice::splice_block_wake(d0);
    splice::splice_pipe_pipe();
    splice::vmsplice_case();
    vfsabi::faccessat_legacy_a3();
    splice::splice_socket();
    splice::splice_socket_race();

    rseq::rseq_register();
    rseq::rseq_cpu_id();
    rseq::rseq_abort_signal();
    rseq::rseq_abort_preempt();
    rseq::rseq_bad_sig();
    rseq::rseq_inherit(me);
    rseq::rseq_cs_flags();
    rseq::rseq_mm_cid();
    userret::all();

    pidfd::pidfd_open_errors();
    pidfd::pidfd_poll_exit();
    pidfd::pidfd_wake_conmon();
    pidfd::pidfd_zombie_stat();
    pidfd::pidfd_zombie_contend();
    pidfd::pidfd_epoll_et();
    pidfd::pidfd_waitid();
    pidfd::pidfd_send_signal_case();
    pidfd::pidfd_clone();
    pidfd::pidfd_getfd_case();
    pidfd::pidfd_proc_link();
    fsio::iov_fault();
    pidfd::pidfd_namespace();
    pidfd::pidfd_getfd_inet();
    pidfd::inet_fork_shared();
    pidfd::fstat_sock_epoll();

    for d in &dirs { fsio::readdir_unlink(d); }
    fsio::poll_redirected_stdin(d0);
    fsio::fchmodat_flags(d0);
    fsio::preadv2_cases(d0);
    fsio::pwritev2_append_cases(d0);
    fsio::statx_matches_stat(d0);
    fsio::exec_many_args(me);
    uaccess::uaccess_cases();
    mlock::cases();

    // VFS ABI
    vfsabi::stdio_close_ebadf();
    for d in &dirs { vfsabi::getdents_shared(d); }
    vfsabi::getdents_shared("/dev");
    vfsabi::nonblock_shared(d0);
    vfsabi::dev_input_dir();
    vfsabi::etc_on_root_fs();
    vfsabi::tmpfs_long_paths();
    vfsabi::comm_deep_path(me);
    vfsabi::pts_owner();
    vfsabi::pts_owner_user();
    vfsabi::run_tmpfs();
    vfsabi::mount_ro_flag();
    vfsabi::image_timestamps();
    vfsabi::proc_self_exe_access();
    proc::linux_compat_facts();
    proc::affinity_placement();
    uaccess::kaddr_efault();

    std::process::exit(finish());
}
