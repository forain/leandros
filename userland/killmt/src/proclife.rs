//! Process-lifetime modes (lane proclife, 2026-10-19).
//!
//!   exit_settle — a multithreaded child (128 MiB touched, the only holder of
//!                 a pipe's write end) dies — SIGKILL landing on a parked
//!                 worker, a worker's exit_group(42) while the leader spins,
//!                 or SIGKILL on a parked leader — while its other threads
//!                 run on other CPUs. The parent spins on waitpid(WNOHANG)
//!                 and, the instant it returns, checks that the child is
//!                 really gone: the pipe reads EOF (its fd table was torn
//!                 down) and free memory is back within 64 MiB of the
//!                 pre-fork reading (its address space was dropped).
//!   exec_kill   — a non-leader thread execve()s while the leader and two
//!                 siblings run, and SIGKILL (kill() or tgkill() at the
//!                 leader) lands at a jittered point around the exec. The
//!                 parent must see exactly one death, by SIGKILL, under the
//!                 child's pid; no image may survive (the report pipe reaches
//!                 EOF) or run under another pid, and no second record may
//!                 appear.
//!   own_table   — a thread with a descriptor table of its own
//!                 (unshare(CLONE_FILES)) spins in user mode when its process
//!                 is killed, exits or execs, or execs itself, or is the
//!                 leader and ends before the others: the files that only
//!                 this table had are closed, or kept for its new image.
//!   exec_kidwait — a child forked by a thread that another thread's execve
//!                 ends is still a child of the process: the new image waits
//!                 for it and gets its exit status, not ECHILD, and after it
//!                 has no child left.
//!   exec_state  — a non-leader execve: the new image must find the process
//!                 pid and tgid, the cwd, umask, ignored signal, reset
//!                 handler and pending alarm set before the threads were
//!                 spawned, the inherited fds through /proc/self/fd and
//!                 /proc/<pid>/fd, and working fds of its own from a new
//!                 thread.
//!   exit_kill   — SIGKILL while a non-leader thread is inside exit(): held
//!                 there (`exithold` of /proc/leandros_asfree) with kill() or
//!                 tgkill() at it, or racing its raw SYS_exit; then many
//!                 rounds of a sibling's tgkill() at the thread while it runs
//!                 into SYS_exit, so that some find it in the kernel but not
//!                 marked as exiting yet (it must pass the signal on); then
//!                 a tgkill() at a held thread that is gone before the sender
//!                 wakes the others (`killgone` of /proc/leandros_asfree). The
//!                 thread exiting must not swallow the signal: the process
//!                 must die by SIGKILL. Stricter than Linux on purpose, which
//!                 lets a tgkill() at an exiting thread go with 0
//!                 (docs/kernel/signals.md).
use super::*;

extern "C" {
    fn umask(m: u32) -> u32;
    fn alarm(s: u32) -> u32;
    fn signal(sig: i32, h: usize) -> usize;
    fn getppid() -> i32;
    fn mount(src: *const u8, dir: *const u8, ty: *const u8, flags: u64, data: *const u8) -> i32;
    fn umount2(dir: *const u8, flags: i32) -> i32;
    fn pthread_exit(v: *mut u8) -> !;
    fn readlink(p: *const u8, b: *mut u8, n: usize) -> isize;
    fn poll(fds: *mut PollFd, n: u64, timeout: i32) -> i32;
}

#[repr(C)]
struct PollFd { fd: i32, events: i16, revents: i16 }

const SIGUSR1: i32 = 10;
const SIGUSR2: i32 = 12;
const F_SETFL: i32 = 4;
const O_NONBLOCK: i32 = 0o4000;

#[cfg(target_arch = "aarch64")]
mod pnr { pub const TGKILL: u64 = 131; pub const RT_SIGACTION: u64 = 134; }
#[cfg(target_arch = "x86_64")]
mod pnr { pub const TGKILL: u64 = 234; pub const RT_SIGACTION: u64 = 13; }

#[cfg(target_arch = "aarch64")]
unsafe fn syscall4(n: u64, a: u64, b: u64, c: u64, d: u64) -> i64 {
    let r: i64;
    core::arch::asm!("svc 0", in("x8") n, inlateout("x0") a as i64 => r,
                     in("x1") b, in("x2") c, in("x3") d);
    r
}
#[cfg(target_arch = "x86_64")]
unsafe fn syscall4(n: u64, a: u64, b: u64, c: u64, d: u64) -> i64 {
    let r: i64;
    core::arch::asm!("syscall", inlateout("rax") n as i64 => r, in("rdi") a, in("rsi") b,
                     in("rdx") c, in("r10") d, lateout("rcx") _, lateout("r11") _);
    r
}

/// The current handler of `sig` (0 = SIG_DFL, 1 = SIG_IGN), via the raw
/// syscall so libc's own bookkeeping cannot answer instead of the kernel.
fn disposition(sig: i32) -> u64 {
    let mut old = [0u64; 4];
    unsafe { syscall4(pnr::RT_SIGACTION, sig as u64, 0, old.as_mut_ptr() as u64, 8); }
    old[0]
}

extern "C" fn usr2_handler(_: i32) {}

pub const NAMES: [&str; 18] = ["own_table", "exit_settle", "exec_kill", "exec_clone", "exec_sibfault", "exec_sibkill", "exec_sibterm", "exec_tidkill", "exec_tidterm", "exec_exit", "exec_umount", "exec_state", "leaderless_exit", "exec_leaderless", "exec_kidwait", "exit_kill", "self_kill", "self_kill_sh"];

/// Run proclife mode `name` for `iters` iterations; prints PASS/FAIL.
pub fn run(name: &str, iters: usize) -> bool {
    let r = match name {
        "exit_settle" => exit_settle(iters.min(60)),
        "exec_kill" => exec_kill(iters),
        "exec_sibkill" => exec_sibkill(iters, false),
        "exec_sibterm" => exec_sibkill(iters, true),
        "exec_tidkill" => exec_tidkill(iters.max(300), false),
        "exec_tidterm" => exec_tidkill(iters.max(300), true),
        "exec_sibfault" => exec_sibfault(iters.max(300)),
        "exec_exit" => exec_exit(iters),
        "exec_umount" => exec_umount(iters.clamp(60, 200)),
        "exec_clone" => exec_clone(iters.max(300)),
        "exec_state" => exec_state(iters.min(20)),
        "leaderless_exit" => leaderless_exit(iters.min(20)),
        "own_table" => own_table(iters.max(100)),
        "exec_leaderless" => exec_leaderless(iters.min(20)),
        "exec_kidwait" => exec_kidwait(iters.min(20)),
        "exit_kill" => exit_kill(iters.clamp(8, 40)),
        "self_kill" => selfkill::self_kill(iters.max(300)),
        "self_kill_sh" => selfkill::self_kill_sh(iters),
        _ => Err(format!("unknown mode {}", name)),
    };
    match r {
        Ok(s) => { println!("{}: PASS ({})", name, s); true }
        Err(e) => { println!("{}: FAIL {}", name, e); false }
    }
}

const SETTLE_BYTES: usize = 128 << 20;
const SETTLE_SLACK: u64 = 64 << 20;

fn exit_settle_child(variant: usize, ready: i32) -> ! {
    // The footprint the parent must see returned by the time wait returns.
    let mut v: Vec<u8> = Vec::with_capacity(SETTLE_BYTES);
    unsafe { v.set_len(SETTLE_BYTES); }
    let p = v.as_mut_ptr();
    let mut off = 0;
    while off < SETTLE_BYTES { unsafe { core::ptr::write_volatile(p.add(off), 1); } off += 4096; }
    std::mem::forget(v);
    let started = Arc::new(AtomicUsize::new(0));
    let go = Arc::new(AtomicBool::new(false));
    for i in 0..2 {
        let (started, go) = (started.clone(), go.clone());
        thread::spawn(move || {
            started.fetch_add(1, Ordering::SeqCst);
            match (variant, i) {
                (0, 0) => park_forever(),           // the SIGKILL target: a non-leader owner
                (1, 0) => {
                    while !go.load(Ordering::SeqCst) { std::hint::spin_loop(); }
                    spin_for(Duration::from_millis(1));
                    unsafe { syscall1(nr::EXIT_GROUP, 42); }
                    spin_forever()
                }
                _ => spin_forever(),
            }
        });
    }
    while started.load(Ordering::SeqCst) < 2 { thread::yield_now(); }
    if variant == 0 { spin_for(Duration::from_millis(5)); } // let worker 0 park
    unsafe { write(ready, b"R".as_ptr(), 1); close(ready); }
    go.store(true, Ordering::SeqCst);
    if variant == 2 { park_forever(); }
    spin_forever()
}

fn exit_settle(iters: usize) -> Result<String, String> {
    let mut worst_short: i64 = i64::MIN;
    for it in 0..iters {
        let variant = it % 3;
        let base = settled_free_ram();
        let (mut rp, mut hp) = ([0i32; 2], [0i32; 2]);
        unsafe { pipe(rp.as_mut_ptr()); pipe(hp.as_mut_ptr()); }
        let pid = unsafe { fork() };
        if pid < 0 { return Err(format!("fork failed at {}", it)); }
        if pid == 0 {
            unsafe { close(rp[0]); close(hp[0]); }
            exit_settle_child(variant, rp[1]);
        }
        unsafe { close(rp[1]); close(hp[1]); fcntl(hp[0], F_SETFL, O_NONBLOCK); }
        let mut b = 0u8;
        let n = unsafe { read(rp[0], &mut b, 1) };
        unsafe { close(rp[0]); }
        if n != 1 { unsafe { kill(pid, SIGKILL); close(hp[0]); } return Err(format!("it {}: child never ready", it)); }
        spin_for(Duration::from_micros(((it / 3) % 7) as u64 * 300));
        if variant != 1 { unsafe { kill(pid, SIGKILL); } }
        // Spin, no sleep: catch the earliest moment the child is waitable.
        let t0 = Instant::now();
        let mut st = 0i32;
        loop {
            let r = unsafe { waitpid(pid, &mut st, WNOHANG) };
            if r == pid { break; }
            if r < 0 || t0.elapsed() > Duration::from_secs(5) {
                unsafe { kill(pid, SIGKILL); close(hp[0]); }
                return Err(format!("it {} v{}: child {} not reaped (r={})", it, variant, pid, r));
            }
        }
        let freed = free_ram();
        let eof = unsafe { read(hp[0], &mut b, 1) };
        unsafe { close(hp[0]); }
        let ok_status = if variant == 1 { wifexited(st) && wexitstatus(st) == 42 }
                        else { wifsignaled(st) && wtermsig(st) == SIGKILL };
        if !ok_status { return Err(format!("it {} v{}: status 0x{:x}", it, variant, st)); }
        if eof != 0 {
            return Err(format!("it {} v{}: waitable while its fd table was still open (read={})", it, variant, eof));
        }
        let short = base as i64 - freed as i64;
        if short > worst_short { worst_short = short; }
        if short > SETTLE_SLACK as i64 {
            return Err(format!("it {} v{}: waitable with {} MiB of its memory still allocated",
                               it, variant, short >> 20));
        }
    }
    Ok(format!("{}/{}, worst {:+} MiB at wait", iters, iters, -(worst_short >> 20)))
}

/// `--exec-spin <fd>`: the image exec_kill's thread execs. Reports its pid
/// and spins until killed.
pub fn exec_spin_main(args: &[String]) -> ! {
    let fd: i32 = args.get(2).and_then(|s| s.parse().ok()).unwrap_or(-1);
    let me = unsafe { getpid() };
    // A mark that needs no inherited fd: an image whose fds were torn down
    // under it (or that runs under a foreign pid) still leaves this.
    let _ = std::fs::write(format!("{}/img-{}", MARK_DIR, me), b"");
    let line = format!("P{}\n", me);
    unsafe { write(fd, line.as_ptr(), line.len()); }
    spin_forever()
}

const MARK_DIR: &str = "/tmp/killmt-exec";

/// The pids of exec'd images that left a mark (and removes the marks).
fn take_marks() -> Vec<i32> {
    let mut v = Vec::new();
    if let Ok(rd) = std::fs::read_dir(MARK_DIR) {
        for e in rd.flatten() {
            if let Some(p) = e.file_name().to_string_lossy().strip_prefix("img-").and_then(|p| p.parse().ok()) {
                v.push(p);
            }
            let _ = std::fs::remove_file(e.path());
        }
    }
    v
}

/// exec_clone's child: the leader keeps creating threads (each spins) while
/// worker 0 execve()s `delay_us` after the leader started. A clone still in
/// flight when the exec de-threads must fail, never add a thread the
/// de-thread has already looked past.
fn exec_clone_child(res: i32, delay_us: u64) -> ! {
    let go = Arc::new(AtomicBool::new(false));
    {
        let go = go.clone();
        thread::spawn(move || {
            while !go.load(Ordering::SeqCst) { std::hint::spin_loop(); }
            spin_for(Duration::from_micros(delay_us));
            let path = cstr("/bin/killmt");
            let args = [cstr("killmt"), cstr("--exec-spin"), cstr(&res.to_string())];
            let argv: [*const u8; 4] = [args[0].as_ptr(), args[1].as_ptr(), args[2].as_ptr(), core::ptr::null()];
            let envp: [*const u8; 1] = [core::ptr::null()];
            unsafe { execve(path.as_ptr(), argv.as_ptr(), envp.as_ptr()); _exit(99); }
        });
    }
    go.store(true, Ordering::SeqCst);
    for _ in 0..48 {
        if thread::Builder::new().stack_size(64 << 10).spawn(|| spin_forever()).is_err() { break; }
    }
    spin_forever()
}

/// Lane exitexec (L5.5) guard: the exec must win (nothing else ends the
/// process), and the image must be the process's only thread. A thread that
/// a racing clone slipped past the de-thread ran on in the old image, and
/// the process could no longer be reaped after the parent's SIGKILL.
fn exec_clone(iters: usize) -> Result<String, String> {
    let _ = std::fs::create_dir_all(MARK_DIR);
    take_marks();
    for it in 0..iters {
        let mut rp = [0i32; 2];
        unsafe { pipe(rp.as_mut_ptr()); }
        let delay = (it % 64) as u64 * 40;
        let pid = unsafe { fork() };
        if pid < 0 { return Err(format!("fork failed at {}", it)); }
        if pid == 0 { unsafe { close(rp[0]); } exec_clone_child(rp[1], delay); }
        unsafe { close(rp[1]); }
        let t0 = Instant::now();
        let mark = format!("{}/img-{}", MARK_DIR, pid);
        while !std::path::Path::new(&mark).exists() {
            let mut s0 = 0i32;
            if unsafe { waitpid(pid, &mut s0, WNOHANG) } == pid {
                unsafe { close(rp[0]); }
                return Err(format!("it {}: child {} ended (status 0x{:x}) before its image ran", it, pid, s0));
            }
            if t0.elapsed() > Duration::from_secs(20) {
                let d = proc_diag(pid);
                unsafe { kill(pid, SIGKILL); }
                return Err(format!("it {}: child {} never exec'd in 20 s ({})", it, pid, d));
            }
            thread::sleep(Duration::from_millis(1));
        }
        thread::sleep(Duration::from_millis(5));
        let status = std::fs::read_to_string(format!("/proc/{}/status", pid)).unwrap_or_default();
        let threads: i32 = status.lines().find_map(|l| l.strip_prefix("Threads:")).and_then(|v| v.trim().parse().ok()).unwrap_or(-1);
        let diag = if threads != 1 { proc_diag(pid) } else { String::new() };
        unsafe { kill(pid, SIGKILL); }
        let st = wait_bounded(pid, 0, Duration::from_secs(20));
        let _ = drain(rp[0], Duration::from_secs(10));
        unsafe { close(rp[0]); }
        take_marks();
        if threads != 1 {
            return Err(format!("it {}: image runs with {} threads ({}); reaped {:?}", it, threads, diag, st));
        }
        match st {
            Some(s) if wifsignaled(s) && wtermsig(s) == SIGKILL => {}
            Some(s) => return Err(format!("it {}: status 0x{:x}", it, s)),
            None => return Err(format!("it {}: child {} not reaped ({})", it, pid, proc_diag(pid))),
        }
    }
    Ok(format!("{}/{}", iters, iters))
}

/// exec_exit's child: worker 0 execve()s while the leader calls
/// exit_group(42) `delay_us` after the worker announced the exec.
fn exec_exit_child(res: i32, delay_us: u64, image: &'static str) -> ! {
    let go = Arc::new(AtomicBool::new(false));
    for i in 0..2 {
        let go = go.clone();
        thread::spawn(move || {
            if i == 1 { spin_forever(); }
            spin_for(Duration::from_millis(1));
            go.store(true, Ordering::SeqCst);
            let path = cstr(image);
            let args = [cstr("killmt"), cstr("--exec-spin"), cstr(&res.to_string())];
            let argv: [*const u8; 4] = [args[0].as_ptr(), args[1].as_ptr(), args[2].as_ptr(), core::ptr::null()];
            let envp: [*const u8; 1] = [core::ptr::null()];
            unsafe { execve(path.as_ptr(), argv.as_ptr(), envp.as_ptr()); _exit(99); }
        });
    }
    while !go.load(Ordering::SeqCst) { std::hint::spin_loop(); }
    spin_for(Duration::from_micros(delay_us));
    unsafe { syscall1(nr::EXIT_GROUP, 42); }
    spin_forever()
}

/// exec_exit: the leader's exit_group races a non-leader execve. Either the
/// exit wins (status exit 42, no image ever runs) or the exec does (the image
/// runs under the process pid; killed, status SIGKILL). What must never
/// happen: the parent told "exit 42" while an image runs on — orphaned under
/// the exec'ing thread's own pid, with the fd table closed under it.
fn exec_exit(iters: usize) -> Result<String, String> {
    let _ = std::fs::create_dir_all(MARK_DIR);
    take_marks();
    let (mut exited, mut execd) = (0usize, 0usize);
    for it in 0..iters {
        let mut rp = [0i32; 2];
        unsafe { pipe(rp.as_mut_ptr()); }
        let delay = (it % 25) as u64 * 150;
        let pid = unsafe { fork() };
        if pid < 0 { return Err(format!("fork failed at {}", it)); }
        if pid == 0 { unsafe { close(rp[0]); } exec_exit_child(rp[1], delay, "/bin/killmt"); }
        unsafe { close(rp[1]); }
        // Wait for an outcome, not for a fixed time: the process is reaped
        // (exit won) or the image announced itself (exec won). Under host
        // load an exec can take longer than any fixed probe, and killing it
        // before its mark is a false "status SIGKILL, no image".
        let t0 = Instant::now();
        let mark = format!("{}/img-{}", MARK_DIR, pid);
        let mut st = None;
        loop {
            let mut s0 = 0i32;
            if unsafe { waitpid(pid, &mut s0, WNOHANG) } == pid { st = Some(s0); break; }
            if std::path::Path::new(&mark).exists() { break; }
            if t0.elapsed() > Duration::from_secs(20) {
                let stat = std::fs::read_to_string(format!("/proc/{}/stat", pid)).unwrap_or_default();
                unsafe { kill(pid, SIGKILL); }
                return Err(format!("it {}: child {} neither exited nor exec'd in 20 s (stat {:?})", it, pid, stat.trim()));
            }
            thread::sleep(Duration::from_millis(1));
        }
        // Give a stray image time to leave its mark.
        thread::sleep(Duration::from_millis(30));
        let marks = take_marks();
        for &m in &marks { if m != pid { unsafe { kill(m, SIGKILL); } } }
        if st.is_none() {
            unsafe { kill(pid, SIGKILL); }
            st = wait_bounded(pid, 0, Duration::from_secs(20));
        }
        let (text, eof) = drain(rp[0], Duration::from_secs(10));
        unsafe { close(rp[0]); }
        let st = match st { Some(s) => s, None => return Err(format!("it {}: child {} not reaped ({})", it, pid, proc_diag(pid))) };
        if let Some(&m) = marks.iter().find(|&&m| m != pid) {
            return Err(format!("it {}: the exec'd image ran as pid {} (process {}, status 0x{:x})", it, m, pid, st));
        }
        if !eof { return Err(format!("it {}: pipe never closed ({:?})", it, text)); }
        if wifexited(st) && wexitstatus(st) == 42 {
            if !marks.is_empty() { return Err(format!("it {}: exit 42 reported but the image ran", it)); }
            exited += 1;
        } else if wifsignaled(st) && wtermsig(st) == SIGKILL && marks.contains(&pid) {
            execd += 1;
        } else {
            return Err(format!("it {}: status 0x{:x}, image marks {:?}", it, st, marks));
        }
        let mut st2 = 0i32;
        let r2 = unsafe { waitpid(-1, &mut st2, WNOHANG) };
        if r2 != -1 { return Err(format!("it {}: a second wait returned {} status 0x{:x}", it, r2, st2)); }
    }
    Ok(format!("{}/{}, exit won {} / exec won {}", iters, iters, exited, execd))
}

const UMOUNT_DIR: &str = "/tmp/killmt-exec-mnt";
const UMOUNT_IMAGE: &str = "/tmp/killmt-exec-mnt/killmt";

/// exec_umount: a process ends at any point of an exec of a file on its own tmpfs. What the exec had open must go with it:
/// the file system can be unmounted afterwards.
fn exec_umount(iters: usize) -> Result<String, String> {
    let _ = std::fs::create_dir_all(MARK_DIR);
    let _ = std::fs::create_dir_all(UMOUNT_DIR);
    let (dir, ty) = (cstr(UMOUNT_DIR), cstr("tmpfs"));
    if unsafe { mount(ty.as_ptr(), dir.as_ptr(), ty.as_ptr(), 0, core::ptr::null()) } != 0 {
        return Err(format!("mount: {}", std::io::Error::last_os_error()));
    }
    let r = exec_umount_rounds(iters);
    let t0 = Instant::now();
    let left = loop {
        if unsafe { umount2(dir.as_ptr(), 0) } == 0 { break None; }
        let e = std::io::Error::last_os_error();
        if t0.elapsed() > Duration::from_secs(5) { unsafe { umount2(dir.as_ptr(), 2 /* MNT_DETACH */); } break Some(e); }
        thread::sleep(Duration::from_millis(50));
    };
    let _ = std::fs::remove_dir(UMOUNT_DIR);
    take_marks();
    let n = r?;
    match left {
        None => Ok(format!("{} rounds, exit won {}", iters, n)),
        Some(e) => Err(format!("umount after {} rounds: {}", iters, e)),
    }
}
fn exec_umount_rounds(iters: usize) -> Result<usize, String> {
    std::fs::copy("/bin/killmt", UMOUNT_IMAGE).map_err(|e| format!("copy: {}", e))?;
    let mut exited = 0;
    for it in 0..iters {
        let mut rp = [0i32; 2];
        if unsafe { pipe(rp.as_mut_ptr()) } != 0 { return Err(format!("pipe failed at {}", it)); }
        // The exec starts 1 ms after the threads: from its first step to its last one.
        let delay = (it % 60) as u64 * 25;
        let pid = unsafe { fork() };
        if pid < 0 { return Err(format!("fork failed at {}", it)); }
        if pid == 0 { unsafe { close(rp[0]); } exec_exit_child(rp[1], delay, UMOUNT_IMAGE); }
        unsafe { close(rp[1]); close(rp[0]); }
        let mark = format!("{}/img-{}", MARK_DIR, pid);
        let t0 = Instant::now();
        let mut st = None;
        while st.is_none() && !std::path::Path::new(&mark).exists() && t0.elapsed() < Duration::from_secs(20) {
            st = wait_bounded(pid, 0, Duration::from_millis(2));
        }
        if st.is_none() {
            unsafe { kill(pid, SIGKILL); }
            st = wait_bounded(pid, 0, Duration::from_secs(20));
        }
        match st {
            Some(s) if wifexited(s) && wexitstatus(s) == 42 => exited += 1,
            Some(s) if wifsignaled(s) => {}
            s => return Err(format!("it {}: child {} status {:x?}", it, pid, s)),
        }
    }
    Ok(exited)
}

/// `parked`: sibling 2 parks on a futex instead of spinning — the thread a
/// process-directed SIGKILL prefers, and one the takeover reaps before the
/// leader.
fn exec_kill_child(res: i32, parked: bool) -> ! {
    let started = Arc::new(AtomicUsize::new(0));
    for i in 0..3 {
        let started = started.clone();
        thread::spawn(move || {
            started.fetch_add(1, Ordering::SeqCst);
            match i {
                0 => {
                    spin_for(Duration::from_millis(1));
                    unsafe { write(res, b"X".as_ptr(), 1); }
                    let path = cstr("/bin/killmt");
                    let args = [cstr("killmt"), cstr("--exec-spin"), cstr(&res.to_string())];
                    let argv: [*const u8; 4] = [args[0].as_ptr(), args[1].as_ptr(), args[2].as_ptr(), core::ptr::null()];
                    let envp: [*const u8; 1] = [core::ptr::null()];
                    unsafe { execve(path.as_ptr(), argv.as_ptr(), envp.as_ptr()); _exit(99); }
                }
                1 => syscall_forever(),
                _ if parked => park_forever(),
                _ => spin_forever(),
            }
        });
    }
    while started.load(Ordering::SeqCst) < 3 { thread::yield_now(); }
    spin_forever()
}

/// One-line state of `pid` for a failure message: status fields and tasks.
fn proc_diag(pid: i32) -> String {
    let st = std::fs::read_to_string(format!("/proc/{}/status", pid)).unwrap_or_default();
    let keep: Vec<&str> = st.lines().filter(|l| ["Name", "State", "Threads", "SigPnd", "ShdPnd", "SigBlk", "SigCgt"]
        .iter().any(|k| l.starts_with(k))).collect();
    let tasks: Vec<String> = std::fs::read_dir(format!("/proc/{}/task", pid)).map(|d| d.filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().to_string()).collect()).unwrap_or_default();
    let stat = std::fs::read_to_string(format!("/proc/{}/stat", pid)).unwrap_or_default();
    format!("{} tasks={:?} stat={}", keep.join(" "), tasks, stat.trim())
}

/// Read `fd` until EOF or `bound`; returns (text, reached_eof).
fn drain(fd: i32, bound: Duration) -> (String, bool) {
    let t0 = Instant::now();
    let mut out = Vec::new();
    loop {
        let left = bound.saturating_sub(t0.elapsed());
        if left.is_zero() { return (String::from_utf8_lossy(&out).to_string(), false); }
        let mut pf = PollFd { fd, events: 1, revents: 0 };
        if unsafe { poll(&mut pf, 1, left.as_millis().max(1) as i32) } <= 0 { continue; }
        let mut buf = [0u8; 64];
        let n = unsafe { read(fd, buf.as_mut_ptr(), buf.len()) };
        if n <= 0 { return (String::from_utf8_lossy(&out).to_string(), n == 0); }
        out.extend_from_slice(&buf[..n as usize]);
    }
}

fn exec_kill(iters: usize) -> Result<String, String> {
    let (mut before, mut after) = (0usize, 0usize);
    for it in 0..iters {
        let mut rp = [0i32; 2];
        unsafe { pipe(rp.as_mut_ptr()); }
        let pid = unsafe { fork() };
        if pid < 0 { return Err(format!("fork failed at {}", it)); }
        if pid == 0 { unsafe { close(rp[0]); } exec_kill_child(rp[1], it % 4 >= 2); }
        unsafe { close(rp[1]); }
        let mut b = 0u8;
        if unsafe { read(rp[0], &mut b, 1) } != 1 || b != b'X' {
            unsafe { kill(pid, SIGKILL); close(rp[0]); }
            return Err(format!("it {}: no exec marker", it));
        }
        // Land the kill before, inside and after the takeover.
        spin_for(Duration::from_micros((it % 25) as u64 * 200));
        if it % 2 == 0 { unsafe { kill(pid, SIGKILL); } }
        else { unsafe { syscall4(pnr::TGKILL, pid as u64, pid as u64, SIGKILL as u64, 0); } }
        let st = match wait_bounded(pid, 0, Duration::from_secs(5)) {
            Some(st) => st,
            None => {
                let diag = proc_diag(pid);
                unsafe { kill(pid, SIGKILL); close(rp[0]); }
                let late = wait_bounded(pid, 0, Duration::from_secs(10)).is_some();
                return Err(format!("it {}: child {} not reaped (a second SIGKILL reaped it: {}) [{}]", it, pid, late, diag));
            }
        };
        let (text, eof) = drain(rp[0], Duration::from_secs(3));
        unsafe { close(rp[0]); }
        let mut seen_image = false;
        for l in text.lines() {
            if let Some(p) = l.strip_prefix('P') {
                let p: i32 = p.trim().parse().unwrap_or(-1);
                if p != pid {
                    unsafe { if p > 0 { kill(p, SIGKILL); } }
                    return Err(format!("it {}: the new image ran as pid {} (process {})", it, p, pid));
                }
                seen_image = true;
            }
        }
        if !eof {
            return Err(format!("it {}: child {} reported dead (0x{:x}) but its pipe never closed: something survived ({:?})",
                               it, pid, st, text));
        }
        if !(wifsignaled(st) && wtermsig(st) == SIGKILL) {
            return Err(format!("it {}: status 0x{:x}, expected SIGKILL (image ran: {})", it, st, seen_image));
        }
        let mut st2 = 0i32;
        let r2 = unsafe { waitpid(-1, &mut st2, WNOHANG) };
        if r2 != -1 {
            return Err(format!("it {}: a second wait returned {} status 0x{:x} after {} died", it, r2, st2, pid));
        }
        if seen_image { after += 1; } else { before += 1; }
    }
    Ok(format!("{}/{}, killed before image {} / after {}", iters, iters, before, after))
}

/// exec_sibkill's child: `spinners` threads keep every CPU busy, one thread
/// parks on a futex, and the exec'ing thread sends the process a SIGKILL
/// immediately before its execve. A process-directed SIGKILL prefers a
/// Blocked thread, so it lands on the parked one, which is made Ready but
/// waits for a CPU while the exec runs; the de-thread then reaps it.
fn exec_sibkill_child(res: i32, spinners: usize, term: bool) -> ! {
    let started = Arc::new(AtomicUsize::new(0));
    for _ in 0..spinners {
        let started = started.clone();
        thread::spawn(move || { started.fetch_add(1, Ordering::SeqCst); spin_forever() });
    }
    {
        let started = started.clone();
        thread::spawn(move || {
            SIB_TID.store(unsafe { syscall(SYS_GETTID) } as usize, Ordering::SeqCst);
            started.fetch_add(1, Ordering::SeqCst);
            park_forever()
        });
    }
    while started.load(Ordering::SeqCst) < spinners + 1 { thread::yield_now(); }
    spin_for(Duration::from_millis(2)); // let the parker reach its futex wait
    let path = cstr("/bin/killmt");
    let args = [cstr("killmt"), cstr("--exec-spin"), cstr(&res.to_string())];
    let argv: [*const u8; 4] = [args[0].as_ptr(), args[1].as_ptr(), args[2].as_ptr(), core::ptr::null()];
    let envp: [*const u8; 1] = [core::ptr::null()];
    unsafe {
        write(res, b"X".as_ptr(), 1);
        if term {
            // Thread-directed fatal signal (SIG_DFL terminate) at the parked sibling.
            syscall(SYS_TGKILL, getpid() as usize, SIB_TID.load(Ordering::SeqCst), SIGTERM as usize);
        } else {
            kill(getpid(), SIGKILL);
        }
        execve(path.as_ptr(), argv.as_ptr(), envp.as_ptr());
        _exit(99);
    }
}

/// exec_tidkill / exec_tidterm (lane killexec2): the child runs 6 spinners
/// and 2 futex-parked threads, reports their tids, and a ninth thread
/// execve()s. Right after the exec marker the parent, after a jitter that
/// sweeps the takeover, tgkill()s every sibling with SIGKILL (tidterm:
/// SIGTERM, SIG_DFL). Once any tgkill has succeeded the process must die by
/// that signal (the exec'ing thread delays its execve by a per-iteration
/// jitter after the marker): a sibling dequeuing it while the de-thread reaps it used to
/// lose it between the dequeue and its group-exit claim, and a SIGTERM aimed
/// at a sibling already marked dead by the de-thread was dropped. Iterations
/// are at least 300: the window is microseconds wide.
fn exec_tidkill(iters: usize, term: bool) -> Result<String, String> {
    let want = if term { SIGTERM } else { SIGKILL };
    let (mut hit, mut survived) = (0usize, 0usize);
    for it in 0..iters {
        let mut rp = [0i32; 2];
        unsafe { pipe(rp.as_mut_ptr()); }
        let pid = unsafe { fork() };
        if pid < 0 { return Err(format!("fork failed at {}", it)); }
        if pid == 0 {
            unsafe { close(rp[0]); }
            let res = rp[1];
            let started = Arc::new(AtomicUsize::new(0));
            for i in 0..8 {
                let started = started.clone();
                thread::spawn(move || {
                    let line = format!("T{}\n", unsafe { syscall(SYS_GETTID) });
                    unsafe { write(res, line.as_ptr(), line.len()); }
                    started.fetch_add(1, Ordering::SeqCst);
                    if i < 2 { park_forever() } else { spin_forever() }
                });
            }
            while started.load(Ordering::SeqCst) < 8 { thread::yield_now(); }
            let h = thread::spawn(move || {
                spin_for(Duration::from_millis(1));
                let path = cstr("/bin/killmt");
                let args = [cstr("killmt"), cstr("--exec-spin"), cstr(&res.to_string())];
                let argv: [*const u8; 4] = [args[0].as_ptr(), args[1].as_ptr(), args[2].as_ptr(), core::ptr::null()];
                let envp: [*const u8; 1] = [core::ptr::null()];
                // Sweep the takeover across the parent's tgkill burst.
                unsafe { write(res, b"X".as_ptr(), 1); }
                spin_for(Duration::from_micros((it % 64) as u64 * 16));
                unsafe { execve(path.as_ptr(), argv.as_ptr(), envp.as_ptr()); _exit(99); }
            });
            let _ = h.join();
            spin_forever()
        }
        unsafe { close(rp[1]); }
        let mut text = String::new();
        let t0 = Instant::now();
        while !text.contains('X') {
            let mut b = [0u8; 64];
            let n = unsafe { read(rp[0], b.as_mut_ptr(), b.len()) };
            if n <= 0 || t0.elapsed() > Duration::from_secs(10) {
                unsafe { kill(pid, SIGKILL); close(rp[0]); }
                let _ = wait_bounded(pid, 0, Duration::from_secs(10));
                return Err(format!("it {}: no exec marker", it));
            }
            text.push_str(&String::from_utf8_lossy(&b[..n as usize]));
        }
        let tids: Vec<usize> = text.lines().filter_map(|l| l.strip_prefix('T')).filter_map(|t| t.trim().parse().ok()).collect();
        let mut ok = 0usize;
        for &t in &tids {
            if unsafe { syscall(SYS_TGKILL, pid as usize, t, want as usize) } == 0 { ok += 1; }
        }
        if ok == 0 {
            // Exec won: every sibling was already gone. Nothing was sent.
            unsafe { kill(pid, SIGKILL); }
            let _ = wait_bounded(pid, 0, Duration::from_secs(10));
            unsafe { close(rp[0]); }
            survived += 1;
            continue;
        }
        let st = wait_bounded(pid, 0, Duration::from_secs(5));
        let st = match st {
            Some(s) => s,
            None => {
                let diag = proc_diag(pid);
                unsafe { kill(pid, SIGKILL); }
                let _ = wait_bounded(pid, 0, Duration::from_secs(10));
                unsafe { close(rp[0]); }
                return Err(format!("it {}: child {} survived {} of {} tgkill({}) [{}]", it, pid, ok, tids.len(), want, diag));
            }
        };
        unsafe { close(rp[0]); }
        hit += 1;
        if !(wifsignaled(st) && wtermsig(st) == want) {
            return Err(format!("it {}: status 0x{:x}, expected signal {} ({} tgkills landed)", it, st, want, ok));
        }
    }
    Ok(format!("{}/{}, killed {} / exec won {}", iters, iters, hit, survived))
}

/// exec_sibfault (lane faultclaim): a sibling thread's NULL store (default
/// SIGSEGV) races an execve — by the leader on even iterations, by a third
/// thread on odd ones — with the two delays swept against each other. The
/// outcome must be one or the other, never both: either the fault ends the
/// group (WTERMSIG == SIGSEGV, the new image never ran: no `P` line, no
/// marker file), or the exec won (the image ran, and dies only by the
/// parent's SIGKILL). The fault path used to decide on the kill in one
/// RUN_QUEUE hold and claim the group exit in a later one.
fn exec_sibfault(iters: usize) -> Result<String, String> {
    let _ = std::fs::create_dir_all(MARK_DIR);
    let (mut faulted, mut exec_won) = (0usize, 0usize);
    for it in 0..iters {
        let mut rp = [0i32; 2];
        unsafe { pipe(rp.as_mut_ptr()); }
        let pid = unsafe { fork() };
        if pid < 0 { return Err(format!("fork failed at {}", it)); }
        if pid == 0 {
            unsafe { close(rp[0]); }
            let res = rp[1];
            let go = Arc::new(AtomicBool::new(false));
            for _ in 0..4 { thread::spawn(|| spin_forever()); }
            let fault_us = (it % 64) as u64 * 8;
            let exec_us = ((it * 37) % 64) as u64 * 8;
            {
                let go = go.clone();
                thread::spawn(move || {
                    while !go.load(Ordering::SeqCst) { core::hint::spin_loop(); }
                    spin_for(Duration::from_micros(fault_us));
                    unsafe { core::ptr::write_volatile(core::ptr::null_mut::<u32>(), 1); }
                    spin_forever()
                });
            }
            let do_exec = move || {
                let path = cstr("/bin/killmt");
                let args = [cstr("killmt"), cstr("--exec-spin"), cstr(&res.to_string())];
                let argv: [*const u8; 4] = [args[0].as_ptr(), args[1].as_ptr(), args[2].as_ptr(), core::ptr::null()];
                let envp: [*const u8; 1] = [core::ptr::null()];
                spin_for(Duration::from_micros(exec_us));
                unsafe { execve(path.as_ptr(), argv.as_ptr(), envp.as_ptr()); _exit(99); }
            };
            spin_for(Duration::from_millis(1));
            go.store(true, Ordering::SeqCst);
            if it % 2 == 0 { do_exec(); }
            let h = thread::spawn(do_exec);
            let _ = h.join();
            spin_forever()
        }
        unsafe { close(rp[1]); }
        let mut text = String::new();
        let t0 = Instant::now();
        loop {
            let mut b = [0u8; 64];
            let n = unsafe { read(rp[0], b.as_mut_ptr(), b.len()) };
            if n <= 0 { break; }
            text.push_str(&String::from_utf8_lossy(&b[..n as usize]));
            if text.contains('P') || t0.elapsed() > Duration::from_secs(10) { break; }
        }
        unsafe { close(rp[0]); }
        let ran = text.contains('P');
        if ran { unsafe { kill(pid, SIGKILL); } }
        let st = match wait_bounded(pid, 0, Duration::from_secs(10)) {
            Some(s) => s,
            None => {
                let diag = proc_diag(pid);
                unsafe { kill(pid, SIGKILL); }
                let _ = wait_bounded(pid, 0, Duration::from_secs(10));
                return Err(format!("it {}: child {} neither died nor exec'd [{}]", it, pid, diag));
            }
        };
        let mark = format!("{}/img-{}", MARK_DIR, pid);
        let marked = std::fs::metadata(&mark).is_ok();
        let _ = std::fs::remove_file(&mark);
        if ran || marked {
            if !(wifsignaled(st) && wtermsig(st) == SIGKILL) {
                return Err(format!("it {}: new image ran (P {}, mark {}) but status 0x{:x}, expected the parent's SIGKILL", it, ran, marked, st));
            }
            exec_won += 1;
        } else {
            if !(wifsignaled(st) && wtermsig(st) == SIGSEGV) {
                return Err(format!("it {}: status 0x{:x}, expected SIGSEGV (no image ran)", it, st));
            }
            faulted += 1;
        }
    }
    Ok(format!("{}/{}, fault won {} / exec won {}", iters, iters, faulted, exec_won))
}

static SIB_TID: AtomicUsize = AtomicUsize::new(0);
const SIGTERM: i32 = 15;
extern "C" { fn syscall(nr: usize, ...) -> isize; }
#[cfg(target_arch = "aarch64")]
const SYS_GETTID: usize = 178;
#[cfg(target_arch = "aarch64")]
const SYS_TGKILL: usize = 131;
#[cfg(target_arch = "x86_64")]
const SYS_GETTID: usize = 186;
#[cfg(target_arch = "x86_64")]
const SYS_TGKILL: usize = 234;

/// exec_sibterm (exec_sibkill with `term`): same, but a thread-directed
/// SIGTERM (SIG_DFL = terminate) at the parked sibling; wait must report
/// WTERMSIG == SIGTERM (lane fatalsig).
/// exec_sibkill: a SIGKILL sent to the process just before a leader execve
/// (it lands on a parked sibling the de-thread reaps) must still kill the
/// process: the parent reaps it, by SIGKILL, promptly. Before lane killexec
/// the kill died with the sibling and the new image spun on unkilled.
fn exec_sibkill(iters: usize, term: bool) -> Result<String, String> {
    let want = if term { SIGTERM } else { SIGKILL };
    let mut image = 0usize;
    for it in 0..iters {
        let mut rp = [0i32; 2];
        unsafe { pipe(rp.as_mut_ptr()); }
        let pid = unsafe { fork() };
        if pid < 0 { return Err(format!("fork failed at {}", it)); }
        if pid == 0 { unsafe { close(rp[0]); } exec_sibkill_child(rp[1], 8, term); }
        unsafe { close(rp[1]); }
        let st = wait_bounded(pid, 0, Duration::from_secs(5));
        let (text, _) = drain(rp[0], Duration::from_millis(200));
        unsafe { close(rp[0]); }
        if text.contains('P') { image += 1; }
        let st = match st {
            Some(s) => s,
            None => {
                unsafe { kill(pid, SIGKILL); }
                let _ = wait_bounded(pid, 0, Duration::from_secs(10));
                return Err(format!("it {}: child {} survived its signal {} (image ran: {})", it, pid, want, text.contains('P')));
            }
        };
        if !(wifsignaled(st) && wtermsig(st) == want) {
            return Err(format!("it {}: status 0x{:x}, expected signal {}", it, st, want));
        }
    }
    Ok(format!("{}/{}, image started {}", iters, iters, image))
}

fn exec_state_child(res: i32) -> ! {
    let _ = std::env::set_current_dir("/tmp");
    unsafe {
        umask(0o027);
        signal(SIGUSR1, 1);
        signal(SIGUSR2, usr2_handler as extern "C" fn(i32) as usize);
        alarm(100);
    }
    let mut lp = [0i32; 2];
    unsafe { pipe(lp.as_mut_ptr()); write(lp[1], b"L".as_ptr(), 1); }
    let mut cx = [0i32; 2];
    unsafe { pipe(cx.as_mut_ptr()); fcntl(cx[0], F_SETFD, FD_CLOEXEC); }
    let me = unsafe { getpid() };
    let parent = unsafe { getppid() };
    for i in 0..2 {
        thread::spawn(move || {
            if i == 1 { spin_forever(); }
            spin_for(Duration::from_millis(2));
            let mut wp = [0i32; 2];
            unsafe { pipe(wp.as_mut_ptr()); write(wp[1], b"W".as_ptr(), 1); }
            let path = cstr("/bin/killmt");
            let args: Vec<Vec<u8>> = vec![
                cstr("killmt"), cstr("--exec-state"), cstr(&me.to_string()), cstr(&parent.to_string()),
                cstr(&lp[0].to_string()), cstr(&wp[0].to_string()), cstr(&cx[0].to_string()),
                cstr(&res.to_string()),
            ];
            let mut argv: Vec<*const u8> = args.iter().map(|a| a.as_ptr()).collect();
            argv.push(core::ptr::null());
            let envp: [*const u8; 1] = [core::ptr::null()];
            unsafe { execve(path.as_ptr(), argv.as_ptr(), envp.as_ptr()); write(res, b"S0 execve failed\n".as_ptr(), 17); _exit(99); }
        });
    }
    spin_forever()
}

fn fd_list(dir: &str) -> Result<Vec<i32>, String> {
    let rd = std::fs::read_dir(dir).map_err(|e| format!("{}: {}", dir, e))?;
    Ok(rd.flatten().filter_map(|e| e.file_name().to_string_lossy().parse().ok()).collect())
}

/// `--exec-state pid ppid lfd wfd cxfd res`: the image exec_state's thread execs.
pub fn exec_state_main(args: &[String]) -> ! {
    let n = |i: usize| -> i32 { args.get(i).and_then(|s| s.parse().ok()).unwrap_or(-1) };
    let (pid, ppid, lfd, wfd, cxfd, res) = (n(2), n(3), n(4), n(5), n(6), n(7));
    let mut rep = String::new();
    let me = unsafe { getpid() };
    if me != pid { rep.push_str(&format!("S1 pid {} != {} ", me, pid)); }
    if unsafe { getppid() } != ppid { rep.push_str(&format!("S1 ppid {} != {} ", unsafe { getppid() }, ppid)); }
    match std::fs::read_to_string("/proc/self/status") {
        Ok(s) => {
            let field = |k: &str| s.lines().find_map(|l| l.strip_prefix(k)).map(|v| v.trim().to_string());
            let want = pid.to_string();
            if field("Tgid:").as_deref() != Some(&want) || field("Pid:").as_deref() != Some(&want) {
                rep.push_str(&format!("S2 status Tgid={:?} Pid={:?} ", field("Tgid:"), field("Pid:")));
            }
        }
        Err(e) => rep.push_str(&format!("S2 status {} ", e)),
    }
    match std::env::current_dir() {
        Ok(d) if d.to_string_lossy() == "/tmp" => {}
        d => rep.push_str(&format!("S3 cwd {:?} ", d)),
    }
    let um = unsafe { umask(0o022) };
    if um != 0o027 { rep.push_str(&format!("S4 umask {:o} ", um)); }
    let d1 = disposition(SIGUSR1);
    if d1 != 1 { rep.push_str(&format!("S5 SIGUSR1 disposition {} (want SIG_IGN) ", d1)); }
    let d2 = disposition(SIGUSR2);
    if d2 != 0 { rep.push_str(&format!("S6 SIGUSR2 disposition {:#x} (want SIG_DFL) ", d2)); }
    let left = unsafe { alarm(0) };
    if left == 0 || left > 100 { rep.push_str(&format!("S7 alarm left {} ", left)); }
    // The listing's
    // own directory fd may take the number the close-on-exec fd had, so that
    // one is checked with fcntl.
    if unsafe { fcntl(cxfd, F_GETFD) } != -1 { rep.push_str(&format!("S8 cloexec fd {} survived ", cxfd)); }
    for dir in ["/proc/self/fd".to_string()] {
        match fd_list(&dir) {
            Ok(v) => {
                if !v.contains(&lfd) || !v.contains(&wfd) { rep.push_str(&format!("S8 {} lacks {}/{}: {:?} ", dir, lfd, wfd, v)); }
            }
            Err(e) => rep.push_str(&format!("S8 {} ", e)),
        }
        match std::fs::read_link(format!("{}/{}", dir, lfd)) {
            Ok(p) if p.to_string_lossy().starts_with("pipe:") => {}
            p => rep.push_str(&format!("S9 {}/{} -> {:?} ", dir, lfd, p)),
        }
    }
    let mut b = 0u8;
    if unsafe { read(lfd, &mut b, 1) } != 1 || b != b'L' { rep.push_str("S10 leader fd ") }
    if unsafe { read(wfd, &mut b, 1) } != 1 || b != b'W' { rep.push_str("S10 worker fd ") }
    // Fresh fds of the new image, shared with a thread it spawns.
    let mut np = [0i32; 2];
    if unsafe { pipe(np.as_mut_ptr()) } != 0 { rep.push_str("S11 pipe ") } else {
        let w = np[1];
        let h = thread::spawn(move || unsafe { write(w, b"T".as_ptr(), 1) });
        let _ = h.join();
        if unsafe { read(np[0], &mut b, 1) } != 1 || b != b'T' { rep.push_str("S11 thread fd ") }
        match fd_list("/proc/self/fd") {
            Ok(v) if v.contains(&np[0]) && v.contains(&np[1]) => {}
            v => rep.push_str(&format!("S11 /proc/self/fd {:?} lacks {:?} ", v, np)),
        }
    }
    let line = if rep.is_empty() { "OK\n".to_string() } else { format!("{}\n", rep) };
    unsafe { write(res, line.as_ptr(), line.len()); close(res); _exit(42); }
}

fn exec_state(iters: usize) -> Result<String, String> {
    for it in 0..iters {
        let mut rp = [0i32; 2];
        unsafe { pipe(rp.as_mut_ptr()); }
        let pid = unsafe { fork() };
        if pid < 0 { return Err(format!("fork failed at {}", it)); }
        if pid == 0 { unsafe { close(rp[0]); } exec_state_child(rp[1]); }
        unsafe { close(rp[1]); }
        let (text, _) = drain(rp[0], Duration::from_secs(10));
        unsafe { close(rp[0]); }
        let st = match wait_bounded(pid, 0, Duration::from_secs(5)) {
            Some(st) => st,
            None => { unsafe { kill(pid, SIGKILL); } return Err(format!("it {}: child {} not reaped ({:?})", it, pid, text)); }
        };
        if text.trim() != "OK" || !wifexited(st) || wexitstatus(st) != 42 {
            return Err(format!("it {}: report {:?} status 0x{:x}", it, text.trim(), st));
        }
    }
    Ok(format!("{}/{}", iters, iters))
}

#[cfg(target_arch = "x86_64")]  const SYS_UNSHARE: u64 = 272;
#[cfg(target_arch = "aarch64")] const SYS_UNSHARE: u64 = 97;
const CLONE_FILES: u64 = 0x400;
#[cfg(target_arch = "x86_64")]  const SYS_CLONE: u64 = 56;
#[cfg(target_arch = "aarch64")] const SYS_CLONE: u64 = 220;
const OWN_TABLE: [&str; 9] = ["SIGKILL", "exit_group by the leader", "execve by the leader",
                              "execve by the thread with its own table", "execve while the leader has its own table",
                              "execve by such a thread while a CLONE_FILES child has the other table",
                              "execve by such a thread while a CLONE_FILES child that shares its table ends",
                              "execve by the leader while a CLONE_FILES child ends",
                              "pthread_exit of the leader with its own table"];

/// A CLONE_FILES child that ends some time in the next 3 ms, so around the execve of its parent.
fn short_sharer(res: i32) {
    let c = unsafe { syscall4(SYS_CLONE, CLONE_FILES | 17 /* SIGCHLD */, 0, 0, 0) };
    if c == 0 { unsafe { spin_for(Duration::from_micros(getpid() as u64 * 37 % 3000)); _exit(0) } }
    if c < 0 { say(res, "clone failed "); }
}

/// `--own-table keep gone res`: the image own_table's child execs. It writes to `keep`, which its table must have, checks
/// that the number `gone` names nothing, and lives until it is killed.
pub fn own_table_main(args: &[String]) -> ! {
    let n = |i: usize| -> i32 { args.get(i).and_then(|s| s.parse().ok()).unwrap_or(-1) };
    let (keep, gone, res) = (n(2), n(3), n(4));
    if unsafe { write(keep, b"K".as_ptr(), 1) } != 1 { say(res, "the new image lost a file "); }
    if unsafe { fcntl(gone, F_GETFD) } != -1 { say(res, "the new image has a file of another thread's table "); }
    say(res, "up");
    unsafe { close(res); }
    park_forever()
}

fn say(fd: i32, s: &str) { unsafe { write(fd, s.as_ptr(), s.len()); } }

fn own_table_exec(keep: i32, gone: i32, res: i32) -> ! {
    let path = cstr("/bin/killmt");
    let args = [cstr("killmt"), cstr("--own-table"), cstr(&keep.to_string()), cstr(&gone.to_string()), cstr(&res.to_string())];
    let argv: [*const u8; 6] = [args[0].as_ptr(), args[1].as_ptr(), args[2].as_ptr(), args[3].as_ptr(), args[4].as_ptr(), core::ptr::null()];
    let envp: [*const u8; 1] = [core::ptr::null()];
    unsafe { execve(path.as_ptr(), argv.as_ptr(), envp.as_ptr()); }
    say(res, "execve failed ");
    unsafe { _exit(99) }
}

/// Pipe write ends: only the thread with its own table keeps `own`, only the table of the others keeps `rest`. `go`: the
/// parent's word to the CLONE_FILES child.
fn own_table_child(variant: usize, own: i32, rest: i32, res: i32, go: i32) -> ! {
    let leader_has = variant == 4 || variant == 8;
    let step = Arc::new(AtomicUsize::new(0));
    let split = move || {
        if unsafe { syscall1(SYS_UNSHARE, CLONE_FILES) } != 0 { say(res, "unshare failed "); unsafe { _exit(98) } }
        unsafe { close(rest); }
    };
    let st = step.clone();
    thread::spawn(move || {
        if !leader_has { split(); } else { while st.load(Ordering::SeqCst) < 1 { std::hint::spin_loop(); } unsafe { close(own); } }
        st.fetch_add(1, Ordering::SeqCst);
        while st.load(Ordering::SeqCst) < 2 { std::hint::spin_loop(); }
        spin_for(Duration::from_millis(1));
        match variant { 3 | 5 => own_table_exec(own, rest, res), 4 => own_table_exec(rest, own, res),
            6 => { short_sharer(res); own_table_exec(own, rest, res) }
            // The process goes on without its leader and has its files.
            8 => { if unsafe { write(rest, b"K".as_ptr(), 1) } != 1 { say(res, "the process lost a file "); } say(res, "up"); spin_forever() }
            _ => spin_forever() }
    });
    if leader_has {
        split();
        step.fetch_add(1, Ordering::SeqCst);
        if variant == 8 { unsafe { syscall1(SYS_EXIT_THREAD, 0); } }
        spin_forever();
    }
    while step.load(Ordering::SeqCst) < 1 { std::hint::spin_loop(); }
    unsafe { close(own); }
    if variant == 5 {
        let c = unsafe { syscall4(SYS_CLONE, CLONE_FILES | 17 /* SIGCHLD */, 0, 0, 0) };
        if c == 0 {
            // A process of its own on the table of the leader: that table must outlive the execve.
            let mut b = 0u8;
            unsafe { if read(go, &mut b, 1) == 1 { write(rest, b"C".as_ptr(), 1); } _exit(0) }
        }
        if c < 0 { say(res, "clone failed "); }
    }
    step.fetch_add(1, Ordering::SeqCst);
    spin_for(Duration::from_millis(2));
    match variant {
        0 => { say(res, "up"); unsafe { close(res); } spin_forever() }
        1 => { unsafe { syscall1(nr::EXIT_GROUP, 0); } }
        2 => own_table_exec(rest, own, res),
        7 => { short_sharer(res); own_table_exec(rest, own, res) }
        _ => {}
    }
    spin_forever()
}

/// Every end of a process with such a thread. The table must go also when its thread was running on a CPU at that moment:
/// the peer of a file that only it had must see the end while the parent, and in the exec cases the new image, live on. With
/// more rounds than there can be such tables (64), a table that stays also makes unshare fail.
fn own_table(iters: usize) -> Result<String, String> {
    for it in 0..iters {
        let variant = it % OWN_TABLE.len();
        let fail = |what: String| Err(format!("it {}, {}: {}", it, OWN_TABLE[variant], what));
        let (mut own, mut rest, mut rp, mut go) = ([0i32; 2], [0i32; 2], [0i32; 2], [0i32; 2]);
        unsafe { pipe(own.as_mut_ptr()); pipe(rest.as_mut_ptr()); pipe(rp.as_mut_ptr()); pipe(go.as_mut_ptr()); }
        let pid = unsafe { fork() };
        if pid < 0 { return fail("fork failed".to_string()); }
        if pid == 0 { unsafe { close(own[0]); close(rest[0]); close(rp[0]); close(go[1]); } own_table_child(variant, own[1], rest[1], rp[1], go[0]); }
        unsafe { close(own[1]); close(rest[1]); close(rp[1]); close(go[0]); }
        // Up to the end of `res`: another table's copy of it goes with that table.
        let mut rep = String::new();
        if variant != 1 {
            let t0 = Instant::now();
            while !rep.ends_with("up") && t0.elapsed() < Duration::from_secs(20) {
                let mut b = 0u8;
                if unsafe { read(rp[0], &mut b, 1) } != 1 { break; }
                rep.push(b as char);
            }
        }
        if variant == 0 { unsafe { kill(pid, SIGKILL); } }
        if variant == 5 { unsafe { write(go[1], b"g".as_ptr(), 1); } }
        // The new image holds one of the two, and has written to it.
        let (held, closed) = match variant { 3 | 5 | 6 => (Some(own[0]), rest[0]), 2 | 4 | 7 | 8 => (Some(rest[0]), own[0]), _ => (None, own[0]) };
        let (text, eof) = drain(closed, Duration::from_secs(10));
        let kept = held.map_or(true, |fd| { let mut b = 0u8; unsafe { read(fd, &mut b, 1) == 1 && b == b'K' } });
        if variant >= 2 { unsafe { kill(pid, SIGKILL); } }
        let st = wait_bounded(pid, 0, Duration::from_secs(20));
        let (_, end) = drain(rp[0], Duration::from_secs(10));
        for fd in [own[0], rest[0], rp[0], go[1]] { unsafe { close(fd); } }
        if st.is_none() { return fail(format!("not reaped ({})", proc_diag(pid))); }
        if variant != 1 && rep != "up" { return fail(format!("{:?}", rep)); }
        if variant == 5 && text != "C" { return fail("the CLONE_FILES child lost its files".to_string()); }
        if !eof { return fail("a file that only the ended thread's table had is still open".to_string()); }
        if !kept { return fail("the new image does not have the file of its thread".to_string()); }
        if !end { return fail("a pipe that the whole process had is still open after its end".to_string()); }
    }
    Ok(format!("{}/{}", iters, iters))
}

#[cfg(target_arch = "x86_64")]  const SYS_EXIT_THREAD: u64 = 60;
#[cfg(target_arch = "aarch64")] const SYS_EXIT_THREAD: u64 = 93;

/// L5.12: the leader pthread_exits; a worker carries on and checks that the
/// process (its pid, sigactions, children, exe) still exists, then ends the
/// process with exit_group (variant 0, status 7) or with a plain thread exit
/// as the last thread (variant 1, status 0 = the leader's, as on Linux).
fn leaderless_exit_child(res: i32, go: i32, variant: usize) -> ! {
    unsafe { signal(SIGUSR1, 1); }                       // SIG_IGN, set on the leader
    let gc = unsafe { fork() };
    if gc == 0 { spin_for(Duration::from_millis(30)); unsafe { _exit(5); } }
    thread::spawn(move || {
        spin_for(Duration::from_millis(20));            // the leader is a Zombie by now
        await_go(go);
        let mut rep = String::new();
        let me = unsafe { getpid() };
        if unsafe { kill(me, 0) } != 0 { rep.push_str("X1 kill(pid,0) "); }
        unsafe { kill(me, SIGUSR1); }                   // must stay ignored
        spin_for(Duration::from_millis(2));
        let mut st = 0i32;
        let w = unsafe { waitpid(gc, &mut st, 0) };
        if w != gc || !wifexited(st) || wexitstatus(st) != 5 { rep.push_str(&format!("X3 grandchild wait {} 0x{:x} ", w, st)); }
        let mut b = [0u8; 64];
        // Linux: the leaderless group has no exe (ENOENT) and its leader's fd
        // directory exists but lists nothing; the worker's own view works.
        let n = unsafe { readlink(b"/proc/self/exe\0".as_ptr(), b.as_mut_ptr(), b.len()) };
        if n >= 0 { rep.push_str("X4 exe resolves ") }
        let n = unsafe { readlink(format!("/proc/{}/exe\0", me).as_ptr(), b.as_mut_ptr(), b.len()) };
        if n >= 0 { rep.push_str("X4 /proc/pid/exe resolves ") }
        match fd_list(&format!("/proc/{}/fd", me)) {
            Ok(v) if v.is_empty() => {}
            v => rep.push_str(&format!("X5 /proc/pid/fd {:?} (want empty) ", v)),
        }
        match fd_list("/proc/self/fd") {
            Ok(v) if v.is_empty() => {}
            v => rep.push_str(&format!("X5 /proc/self/fd {:?} (want empty) ", v)),
        }
        let link = format!("/proc/{}/fd/{}\0", me, res);
        if unsafe { readlink(link.as_ptr(), b.as_mut_ptr(), b.len()) } >= 0 { rep.push_str("X5 fd link resolves ") }
        match fd_list("/proc/thread-self/fd") {
            Ok(v) if v.contains(&res) => {}
            v => rep.push_str(&format!("X6 thread-self/fd {:?} lacks {} ", v, res)),
        }
        let line = if rep.is_empty() { "OK\n".to_string() } else { format!("{}\n", rep) };
        unsafe { write(res, line.as_ptr(), line.len()); close(res); }
        if variant == 0 { unsafe { _exit(7) } }
        unsafe { syscall1(SYS_EXIT_THREAD, 0); }
        loop {}
    });
    unsafe { pthread_exit(core::ptr::null_mut()) }
}

/// The X0 checks ask "is the process still unreported while a worker lives
/// on?". The worker must not finish the process before the parent looked, or
/// a parent descheduled for a few ms under load sees the (correct) final
/// status: the worker blocks on this pipe until `release`.
/// The pipe is created before fork; the read end is close-on-exec.
fn go_pipe() -> [i32; 2] {
    let mut p = [0i32; 2];
    unsafe { pipe(p.as_mut_ptr()); fcntl(p[0], F_SETFD, FD_CLOEXEC); fcntl(p[1], F_SETFD, FD_CLOEXEC); }
    p
}

fn await_go(fd: i32) {
    let mut b = 0u8;
    unsafe { read(fd, &mut b, 1); close(fd); }
}

fn release(fd: i32) {
    unsafe { write(fd, b"g".as_ptr(), 1); close(fd); }
}

fn leaderless_exit(iters: usize) -> Result<String, String> {
    for it in 0..iters {
        let variant = it % 2;
        let mut rp = [0i32; 2];
        unsafe { pipe(rp.as_mut_ptr()); }
        let go = go_pipe();
        let pid = unsafe { fork() };
        if pid < 0 { return Err(format!("fork failed at {}", it)); }
        if pid == 0 { unsafe { close(rp[0]); close(go[1]); } leaderless_exit_child(rp[1], go[0], variant); }
        unsafe { close(rp[1]); close(go[0]); }
        // X0: the leader's pthread_exit must not be reported as the process exit.
        spin_for(Duration::from_millis(10));
        // The directory stays while a thread lives (Linux: true), for another process too.
        if !std::fs::metadata(format!("/proc/{}/fd", pid)).map_or(false, |m| m.is_dir()) {
            return Err(format!("it {}: X0 /proc/{}/fd is not a directory", it, pid));
        }
        if let Err(e) = fd_list(&format!("/proc/{}/fd", pid)) { return Err(format!("it {}: X0 {}", it, e)); }
        let me = unsafe { getpid() };
        match fd_list(&format!("/proc/{}/fd", me)) {
            Ok(v) if v.contains(&rp[0]) => {}
            v => return Err(format!("it {}: own /proc/{}/fd {:?} lacks {}", it, me, v, rp[0])),
        }
        match std::fs::read_link(format!("/proc/{}/fd/{}", me, rp[0])) {
            Ok(p) if p.to_string_lossy().starts_with("pipe:") => {}
            p => return Err(format!("it {}: own fd link {:?}", it, p)),
        }
        let mut st = 0i32;
        if unsafe { waitpid(pid, &mut st, 1 /* WNOHANG */) } != 0 {
            return Err(format!("it {}: X0 process reported after leader pthread_exit (0x{:x})", it, st));
        }
        release(go[1]);
        let (text, _) = drain(rp[0], Duration::from_secs(10));
        unsafe { close(rp[0]); }
        let st = match wait_bounded(pid, 0, Duration::from_secs(5)) {
            Some(st) => st,
            None => { unsafe { kill(pid, SIGKILL); } return Err(format!("it {}: {} not reaped ({:?})", it, pid, text)); }
        };
        let want = if variant == 0 { 7 } else { 0 };
        if text.trim() != "OK" || !wifexited(st) || wexitstatus(st) != want {
            return Err(format!("it {} v{}: report {:?} status 0x{:x}", it, variant, text.trim(), st));
        }
    }
    Ok(format!("{}/{}", iters, iters))
}

/// L5.12: like exec_state_child, but the leader pthread_exits first and a
/// worker execs 20 ms later: the new image must run under the leader's pid
/// with the leader's sigactions, and the parent must see one exit (42).
fn exec_leaderless_child(res: i32, go: i32) -> ! {
    let _ = std::env::set_current_dir("/tmp");
    unsafe {
        umask(0o027);
        signal(SIGUSR1, 1);
        signal(SIGUSR2, usr2_handler as extern "C" fn(i32) as usize);
        alarm(100);
    }
    let mut lp = [0i32; 2];
    unsafe { pipe(lp.as_mut_ptr()); write(lp[1], b"L".as_ptr(), 1); }
    let mut cx = [0i32; 2];
    unsafe { pipe(cx.as_mut_ptr()); fcntl(cx[0], F_SETFD, FD_CLOEXEC); }
    let me = unsafe { getpid() };
    let parent = unsafe { getppid() };
    thread::spawn(move || {
        spin_for(Duration::from_millis(20));
        await_go(go);
        let mut wp = [0i32; 2];
        unsafe { pipe(wp.as_mut_ptr()); write(wp[1], b"W".as_ptr(), 1); }
        let path = cstr("/bin/killmt");
        let args: Vec<Vec<u8>> = vec![
            cstr("killmt"), cstr("--exec-state"), cstr(&me.to_string()), cstr(&parent.to_string()),
            cstr(&lp[0].to_string()), cstr(&wp[0].to_string()), cstr(&cx[0].to_string()),
            cstr(&res.to_string()),
        ];
        let mut argv: Vec<*const u8> = args.iter().map(|a| a.as_ptr()).collect();
        argv.push(core::ptr::null());
        let envp: [*const u8; 1] = [core::ptr::null()];
        unsafe { execve(path.as_ptr(), argv.as_ptr(), envp.as_ptr()); write(res, b"S0 execve failed\n".as_ptr(), 17); _exit(99); }
    });
    unsafe { pthread_exit(core::ptr::null_mut()) }
}

fn exec_leaderless(iters: usize) -> Result<String, String> {
    for it in 0..iters {
        let mut rp = [0i32; 2];
        unsafe { pipe(rp.as_mut_ptr()); }
        let go = go_pipe();
        let pid = unsafe { fork() };
        if pid < 0 { return Err(format!("fork failed at {}", it)); }
        if pid == 0 { unsafe { close(rp[0]); close(go[1]); } exec_leaderless_child(rp[1], go[0]); }
        unsafe { close(rp[1]); close(go[0]); }
        // X0: the leader's pthread_exit must not be reported as the process exit.
        spin_for(Duration::from_millis(10));
        let mut st0 = 0i32;
        if unsafe { waitpid(pid, &mut st0, 1 /* WNOHANG */) } != 0 {
            return Err(format!("it {}: X0 process reported after leader pthread_exit (0x{:x})", it, st0));
        }
        release(go[1]);
        let (text, _) = drain(rp[0], Duration::from_secs(10));
        unsafe { close(rp[0]); }
        let st = match wait_bounded(pid, 0, Duration::from_secs(5)) {
            Some(st) => st,
            None => { unsafe { kill(pid, SIGKILL); } return Err(format!("it {}: child {} not reaped ({:?})", it, pid, text)); }
        };
        if text.trim() != "OK" || !wifexited(st) || wexitstatus(st) != 42 {
            return Err(format!("it {}: report {:?} status 0x{:x}", it, text.trim(), st));
        }
    }
    Ok(format!("{}/{}", iters, iters))
}

/// The image `exec_kidwait` runs: wait for the child the old image's thread
/// forked (`--exec-kidwait <pid> <gate>`): release it, then expect its status 7.
pub fn exec_kidwait_main(args: &[String]) -> ! {
    let num = |i: usize| args.get(i).and_then(|s| s.parse::<i32>().ok()).unwrap_or(-1);
    let (kid, gate) = (num(2), num(3));
    unsafe { close(gate); }
    let mut st = 0i32;
    let r = unsafe { waitpid(kid, &mut st, 0) };
    let ok = r == kid && wifexited(st) && wexitstatus(st) == 7;
    if !ok { unsafe { _exit(43) } }
    // ECHILD now. A process that has become its own child would wait for ever, so
    // ask with WNOHANG: 0 = there is still one.
    let left = unsafe { waitpid(-1, &mut st, 1) };
    unsafe { _exit(if left == -1 { 42 } else { 45 }) }
}

/// exec_kidwait: a worker forks a child that waits at a gate, and parks; the
/// leader, another worker, or a worker whose leader has already exited (by turns)
/// execve()s, which ends the forking thread while its child runs. In every second
/// round the child has already ended by then.
fn exec_kidwait(iters: usize) -> Result<String, String> {
    for it in 0..iters {
        let ended = it % 2 == 1;
        let pid = unsafe { fork() };
        if pid < 0 { return Err(format!("fork failed at {}", it)); }
        if pid == 0 {
            let mut gate = [0i32; 2];
            unsafe { pipe(gate.as_mut_ptr()); }
            let kid = Arc::new(AtomicUsize::new(0));
            let k = kid.clone();
            thread::spawn(move || {
                let p = unsafe { fork() };
                if p == 0 {
                    let mut b = 0u8;
                    if !ended { unsafe { close(gate[1]); read(gate[0], &mut b, 1); } }
                    unsafe { _exit(7); }
                }
                k.store(if p > 0 { p as usize } else { usize::MAX }, Ordering::SeqCst);
                park_forever()
            });
            while kid.load(Ordering::SeqCst) == 0 { thread::yield_now(); }
            let k = kid.load(Ordering::SeqCst);
            if k == usize::MAX { unsafe { _exit(44); } }
            let zombie = || std::fs::read_to_string(format!("/proc/{}/stat", k)).map_or(false, |s| s.contains(") Z "));
            while ended && !zombie() { thread::yield_now(); }
            let exec = move || {
                let path = cstr("/bin/killmt");
                let args = [cstr("killmt"), cstr("--exec-kidwait"), cstr(&k.to_string()), cstr(&gate[1].to_string())];
                let argv: [*const u8; 5] = [args[0].as_ptr(), args[1].as_ptr(), args[2].as_ptr(), args[3].as_ptr(), core::ptr::null()];
                let envp: [*const u8; 1] = [core::ptr::null()];
                unsafe { execve(path.as_ptr(), argv.as_ptr(), envp.as_ptr()); _exit(99); }
            };
            match it % 3 {
                0 => exec(),
                1 => { thread::spawn(exec); }
                _ => {
                    thread::spawn(move || { thread::sleep(Duration::from_millis(20)); exec() });
                    unsafe { pthread_exit(core::ptr::null_mut()) }
                }
            }
            park_forever()
        }
        match wait_bounded(pid, 0, Duration::from_secs(10)) {
            Some(st) if wifexited(st) && wexitstatus(st) == 42 => {}
            Some(st) => return Err(format!("it {}: status 0x{:x} (exit 43: the new image could not wait for the child, 45: it still has one after that)", it, st)),
            None => { unsafe { kill(pid, SIGKILL); } return Err(format!("it {}: {} hangs", it, pid)); }
        }
    }
    Ok(format!("{}/{}", iters, iters))
}

/// Time the exiting thread is held inside the kernel's exit().
const EXIT_HOLD_US: u64 = 300_000;

fn exit_kill_child(res: i32, go: i32, variant: usize, delay: u64) -> ! {
    // The siblings spin when the exiting thread is held, so that it is the
    // only sleeper (the kernel prefers those); in the race they sleep, so that
    // nobody but the thread the signal goes to can notice it.
    let spin = variant < 2;
    thread::spawn(move || if spin { spin_forever() } else { sleep_forever() });
    thread::spawn(move || {
        let line = format!("{}\n", unsafe { syscall1(SYS_GETTID as u64, 0) });
        unsafe { write(res, line.as_ptr(), line.len()); close(res); }
        await_go(go);
        spin_for(Duration::from_micros(delay));
        unsafe { syscall1(SYS_EXIT_THREAD, 0); }
        loop {}
    });
    if spin { spin_forever() } else { sleep_forever() }
}

/// Rounds of the tgkill race, with the kill sent a little later each time.
const TGKILL_ROUNDS: usize = 400;
const TOO_LATE: i32 = 42;

/// One thread runs into SYS_exit while another sends it SIGKILL; the leader
/// sleeps. Exits with `TOO_LATE` if the thread had gone before the kill.
fn exit_tgkill_child(round: usize) -> ! {
    let tid = Arc::new(AtomicUsize::new(0));
    let go = Arc::new(AtomicBool::new(false));
    let (t, g) = (tid.clone(), go.clone());
    thread::spawn(move || {
        t.store(unsafe { syscall1(SYS_GETTID as u64, 0) } as usize, Ordering::SeqCst);
        while !g.load(Ordering::SeqCst) { std::hint::spin_loop(); }
        // A short lead for the killer: its system call takes a while too.
        for _ in 0..50 { std::hint::spin_loop(); }
        unsafe { syscall1(SYS_EXIT_THREAD, 0); }
        loop {}
    });
    thread::spawn(move || {
        while tid.load(Ordering::SeqCst) == 0 { std::hint::spin_loop(); }
        let (pid, tid) = (unsafe { getpid() } as u64, tid.load(Ordering::SeqCst) as u64);
        spin_for(Duration::from_micros(200));           // the thread spins on `go` by now
        go.store(true, Ordering::SeqCst);
        for _ in 0..round % 100 { std::hint::spin_loop(); }
        if unsafe { syscall4(pnr::TGKILL, pid, tid, SIGKILL as u64, 0) } != 0 { unsafe { _exit(TOO_LATE) } }
        sleep_forever()
    });
    sleep_forever()
}

/// Linux fails this one: the same rounds there left the process alive in 285 of 300, tgkill() having returned 0.
/// Returns how many rounds came too late.
fn exit_tgkill_race() -> Result<usize, String> {
    let mut late = 0;
    for round in 0..TGKILL_ROUNDS {
        let pid = unsafe { fork() };
        if pid < 0 { return Err(format!("tgkill race: fork failed at {}", round)); }
        if pid == 0 { exit_tgkill_child(round); }
        match wait_bounded(pid, 0, Duration::from_secs(5)) {
            Some(st) if wifsignaled(st) && wtermsig(st) == SIGKILL => {}
            Some(st) if wifexited(st) && wexitstatus(st) == TOO_LATE => late += 1,
            Some(st) => return Err(format!("tgkill race {}: status 0x{:x}, want SIGKILL", round, st)),
            None => {
                unsafe { kill(pid, SIGKILL); }
                let gone = wait_bounded(pid, 0, Duration::from_secs(5)).is_some();
                return Err(format!("tgkill race {}: alive after 5 s, the exiting thread swallowed the SIGKILL (a second one ended it: {})", round, gone));
            }
        }
    }
    if late == TGKILL_ROUNDS { return Err("tgkill race: every kill came too late".to_string()); }
    Ok(late)
}

/// The leader and a thread sleep. A second thread runs into SYS_exit when `go` closes; with `inside` a third one then
/// sends it SIGKILL.
fn exit_gone_child(res: i32, go: i32, inside: bool) -> ! {
    let tid = Arc::new(AtomicUsize::new(0));
    let t = tid.clone();
    thread::spawn(|| sleep_forever());
    thread::spawn(move || {
        let me = unsafe { syscall1(SYS_GETTID as u64, 0) };
        let line = format!("{}\n", me);
        let mut b = 0u8;
        unsafe {
            write(res, line.as_ptr(), line.len());
            close(res);
            read(go, &mut b, 1);
        }
        t.store(me as usize, Ordering::SeqCst);
        unsafe { syscall1(SYS_EXIT_THREAD, 0); }
        loop {}
    });
    if inside {
        thread::spawn(move || {
            while tid.load(Ordering::SeqCst) == 0 { thread::sleep(Duration::from_millis(1)); }
            spin_for(Duration::from_millis(50));        // the thread is held now
            unsafe { syscall4(pnr::TGKILL, getpid() as u64, tid.load(Ordering::SeqCst) as u64, SIGKILL as u64, 0); }
            sleep_forever()
        });
    }
    sleep_forever()
}

/// How often a sender found its target gone between the mark and the wake.
fn gone_hits() -> Option<u64> {
    std::fs::read_to_string("/proc/leandros_asfree").ok()?
        .lines().find_map(|l| l.strip_prefix("kill_gone_hits "))?.trim().parse().ok()
}

const GONE_ROUNDS: usize = 6;

/// tgkill() from a sibling and from outside at a thread held in exit(). The sender goes on only when the thread has left the
/// run queue; the others must be woken all the same.
fn exit_gone_race() -> Result<(), String> {
    // With `sched.killunwind=0` nobody is marked at send time and there is no such window.
    let window = std::fs::read_to_string("/proc/leandros_killunwind").map_or(false, |t| t.starts_with("mode on"));
    for round in 0..GONE_ROUNDS {
        let inside = round % 2 == 0;
        let mut rp = [0i32; 2];
        unsafe { pipe(rp.as_mut_ptr()); }
        let go = go_pipe();
        let pid = unsafe { fork() };
        if pid < 0 { return Err(format!("gone {}: fork failed", round)); }
        if pid == 0 {
            unsafe { close(rp[0]); close(go[1]); }
            exit_gone_child(rp[1], go[0], inside);
        }
        unsafe { close(rp[1]); close(go[0]); }
        let (text, _) = drain(rp[0], Duration::from_secs(10));
        unsafe { close(rp[0]); }
        let give_up = |why: String| {
            unsafe { kill(pid, SIGKILL); }
            let gone = wait_bounded(pid, 0, Duration::from_secs(5)).is_some();
            Err(format!("gone {} ({}): {} (a second SIGKILL ended it: {})", round, if inside { "sibling" } else { "outside" }, why, gone))
        };
        let Ok(tid) = text.trim().parse::<u64>() else { return give_up(format!("no thread id ({:?})", text)) };
        let before = gone_hits();
        for cmd in [format!("exithold {} {}", pid, EXIT_HOLD_US), format!("killgone {} 2000", pid)] {
            if let Err(e) = std::fs::write("/proc/leandros_asfree", &cmd) { return give_up(format!("cannot arm {}: {}", cmd, e)); }
        }
        release(go[1]);
        if !inside {
            spin_for(Duration::from_millis(50));        // the thread is held now
            let r = unsafe { syscall4(pnr::TGKILL, pid as u64, tid, SIGKILL as u64, 0) };
            if r != 0 { return give_up(format!("the kill failed ({})", r)); }
        }
        match wait_bounded(pid, 0, Duration::from_secs(5)) {
            Some(st) if wifsignaled(st) && wtermsig(st) == SIGKILL => {}
            Some(st) => return Err(format!("gone {}: status 0x{:x}, want SIGKILL", round, st)),
            None => return give_up("alive 5 s after SIGKILL, its threads were not woken".to_string()),
        }
        if window && gone_hits() == before { return Err(format!("gone {}: the window was not hit ({:?})", round, before)); }
    }
    Ok(())
}

fn exit_kill(iters: usize) -> Result<String, String> {
    for it in 0..iters {
        // Every fourth round each: kill() and tgkill() at a held thread. The
        // other half races.
        let variant = (it % 4).min(2);
        let mut rp = [0i32; 2];
        unsafe { pipe(rp.as_mut_ptr()); }
        let go = go_pipe();
        let pid = unsafe { fork() };
        if pid < 0 { return Err(format!("fork failed at {}", it)); }
        if pid == 0 {
            unsafe { close(rp[0]); close(go[1]); }
            exit_kill_child(rp[1], go[0], variant, (it as u64 * 7) % 60);
        }
        unsafe { close(rp[1]); close(go[0]); }
        // The write end closes with the report, so this ends at once.
        let (text, _) = drain(rp[0], Duration::from_secs(10));
        unsafe { close(rp[0]); }
        let give_up = |why: String| {
            unsafe { kill(pid, SIGKILL); }
            let gone = wait_bounded(pid, 0, Duration::from_secs(5)).is_some();
            Err(format!("it {} v{}: {}{}", it, variant, why, if gone { "" } else { "; and a second SIGKILL did not end it" }))
        };
        let Ok(tid) = text.trim().parse::<u64>() else {
            return give_up(format!("no thread id ({:?})", text));
        };
        if variant < 2 {
            let cmd = format!("exithold {} {}", pid, EXIT_HOLD_US);
            if let Err(e) = std::fs::write("/proc/leandros_asfree", cmd) {
                return give_up(format!("cannot arm exithold: {}", e));
            }
        }
        release(go[1]);
        if variant < 2 {
            spin_for(Duration::from_millis(50));        // the thread is held now
        } else {
            spin_for(Duration::from_micros((it as u64 * 13) % 90));
        }
        let r = if variant == 1 {
            unsafe { syscall4(pnr::TGKILL, pid as u64, tid, SIGKILL as u64, 0) }
        } else {
            unsafe { kill(pid, SIGKILL) as i64 }
        };
        // In the held rounds the thread still exists, so tgkill finds it.
        if r != 0 { return give_up(format!("the kill failed ({})", r)); }
        match wait_bounded(pid, 0, Duration::from_secs(5)) {
            Some(st) if wifsignaled(st) && wtermsig(st) == SIGKILL => {}
            Some(st) => return Err(format!("it {} v{}: status 0x{:x}, want SIGKILL", it, variant, st)),
            None => return give_up("alive 5 s after SIGKILL: the exiting thread swallowed it".to_string()),
        }
    }
    let late = exit_tgkill_race()?;
    exit_gone_race()?;
    Ok(format!("{}/{}, tgkill race {} rounds, {} too late, target gone {}/{}", iters, iters, TGKILL_ROUNDS, late, GONE_ROUNDS, GONE_ROUNDS))
}
