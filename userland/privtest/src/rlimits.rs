//! Resource-limit cases (setrlimit(2)): each limit is set in its own forked
//! child, so nothing leaks into the other cases. Every expectation is Linux's.

use crate::sys::*;
use core::ffi::c_void;
use core::sync::atomic::{AtomicI32, Ordering};

pub unsafe fn fsize_on(tag: &str, path: *const u8) {
    let n1 = bf!(96, "rlimit_fsize_{}_write_to_limit_ok", tag);
    let n2 = bf!(96, "rlimit_fsize_{}_write_past_efbig", tag);
    let n3 = bf!(96, "rlimit_fsize_{}_pwrite_straddle_short", tag);
    let n4 = bf!(96, "rlimit_fsize_{}_ftruncate_past_efbig", tag);
    let n5 = bf!(96, "rlimit_fsize_{}_sigxfsz_kills", tag);
    let mut k = fork();
    if k == 0 {
        NPASS.store(0, Ordering::Relaxed); NFAIL.store(0, Ordering::Relaxed);
        signal(SIGXFSZ, SIG_IGN);
        let rl = Rlimit { cur: 4096, max: RLIM_INFINITY };
        let fd = open(path, O_CREAT | O_RDWR | O_TRUNC, 0o600u32);
        if fd < 0 || setrlimit(RLIMIT_FSIZE, &rl) != 0 {
            out!("{}: FAIL (setup {})\n", n1.s(), ename(errno()).s());
            _exit(1);
        }
        let buf = [b'a'; 4096];
        check(n1.s(), write(fd, buf.as_ptr() as *const c_void, 4096) == 4096, "write up to the limit was refused");
        set_errno(0);
        expect(n2.s(), write(fd, buf.as_ptr() as *const c_void, 1) as i64, EFBIG);
        check(n3.s(), pwrite(fd, buf.as_ptr() as *const c_void, 200, 4000) == 96, "write straddling the limit not cut at it");
        expect(n4.s(), ftruncate(fd, 8192) as i64, EFBIG);
        close(fd);
        unlink(path);
        _exit(nfail());
    }
    let mut st = wait_ms(k, 10000);
    add_fail(if st >= 0 && wifexited(st) { wexitstatus(st) } else { 1 });
    // SIGXFSZ's default action terminates the writer.
    k = fork();
    if k == 0 {
        let rl = Rlimit { cur: 1024, max: RLIM_INFINITY };
        let fd = open(path, O_CREAT | O_RDWR | O_TRUNC, 0o600u32);
        if fd < 0 { _exit(3); }
        unlink(path);
        setrlimit(RLIMIT_FSIZE, &rl);
        let buf = [0u8; 2048];
        write(fd, buf.as_ptr() as *const c_void, 1024);
        write(fd, buf.as_ptr() as *const c_void, 1);
        _exit(0);
    }
    st = wait_ms(k, 10000);
    check(n5.s(), killed_sig(st, SIGXFSZ), "writer past RLIMIT_FSIZE not killed by SIGXFSZ");
    unlink(path);
}

static XCPU_FD: AtomicI32 = AtomicI32::new(-1);
extern "C" fn xcpu_note(_s: i32) {
    unsafe { write(XCPU_FD.load(Ordering::Relaxed), b"x".as_ptr() as *const c_void, 1); }
}

pub unsafe fn rlimit_child_cases(_a: *mut c_void) {
    // RLIMIT_FSIZE on tmpfs (/tmp) and, when the cwd is writable, on its
    // filesystem (f2fs as /root on LeandrOS).
    let path = bf!(96, "/tmp/privtest.{}.fsize", getpid());
    fsize_on("tmp", path.p());
    let path = bf!(96, "privtest.{}.fsize", getpid());
    let probe = open(path.p(), O_CREAT | O_RDWR, 0o600u32);
    if probe >= 0 { close(probe); unlink(path.p()); fsize_on("cwd", path.p()); }
    else { skip("rlimit_fsize_cwd_*", "cwd not writable"); }

    // RLIMIT_NOFILE: the lowest free descriptor past the limit is EMFILE.
    let mut k = fork();
    if k == 0 {
        let rl = Rlimit { cur: 16, max: 16 };
        if setrlimit(RLIMIT_NOFILE, &rl) != 0 { _exit(2); }
        let (mut last, mut err) = (0, 0);
        for _ in 0..64 {
            let fd = open(b"/dev/null\0".as_ptr(), O_RDONLY);
            if fd < 0 { err = errno(); break; }
            last = fd;
        }
        let d = dup2(0, 20);
        let derr = errno();
        _exit(if err == EMFILE && last == 15 && d < 0 && derr == EBADF { 0 } else { 1 });
    }
    let mut st = wait_ms(k, 10000);
    check("rlimit_nofile_emfile", exited_ok(st), "open past RLIMIT_NOFILE not EMFILE");

    // RLIMIT_NPROC: a non-root fork past it is EAGAIN.
    if getuid() != 0 {
        k = fork();
        if k == 0 {
            let rl = Rlimit { cur: 1, max: 1 };
            if setrlimit(RLIMIT_NPROC, &rl) != 0 { _exit(2); }
            let c = fork();
            if c == 0 { _exit(0); }
            if c > 0 { waitpid(c, core::ptr::null_mut(), 0); _exit(1); }
            _exit(if errno() == EAGAIN { 0 } else { 1 });
        }
        st = wait_ms(k, 10000);
        check("rlimit_nproc_fork_eagain", exited_ok(st), "fork past RLIMIT_NPROC not EAGAIN");
    } else { skip("rlimit_nproc_fork_eagain", "root is exempt"); }

    // RLIMIT_AS: a mapping that would take the address space past it.
    k = fork();
    if k == 0 {
        let rl = Rlimit { cur: 256 << 20, max: RLIM_INFINITY };
        if setrlimit(RLIMIT_AS, &rl) != 0 { _exit(2); }
        let big = mmap(core::ptr::null_mut(), 512 << 20, PROT_NONE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
        let big_err = errno();
        let small = mmap(core::ptr::null_mut(), 1 << 20, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
        _exit(if big == MAP_FAILED && big_err == ENOMEM && small != MAP_FAILED { 0 } else { 1 });
    }
    st = wait_ms(k, 10000);
    check("rlimit_as_mmap_enomem", exited_ok(st), "mmap past RLIMIT_AS not ENOMEM");

    // RLIMIT_DATA: brk and private writable mappings count, read-only and
    // shared ones do not.
    k = fork();
    if k == 0 {
        let rl = Rlimit { cur: 64 << 20, max: RLIM_INFINITY };
        if setrlimit(RLIMIT_DATA, &rl) != 0 { _exit(2); }
        let cur = sc!(SYS_BRK, 0);
        let want = cur + (128 << 20);
        let got = sc!(SYS_BRK, want);
        let mut f = 0;
        if got == want { f |= 1; } // brk past the limit moved
        let pw = mmap(core::ptr::null_mut(), 128 << 20, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
        if pw != MAP_FAILED || errno() != ENOMEM { f |= 2; }
        let ro = mmap(core::ptr::null_mut(), 128 << 20, PROT_READ, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
        if ro == MAP_FAILED { f |= 4; }
        let sh = mmap(core::ptr::null_mut(), 128 << 20, PROT_READ | PROT_WRITE, MAP_SHARED | MAP_ANONYMOUS, -1, 0);
        if sh == MAP_FAILED { f |= 8; }
        let ok = sc!(SYS_BRK, cur + 4096);
        if ok != cur + 4096 { f |= 16; } // small growth is fine
        // Read-only private pages count from the moment they become writable; a small part of them is fine.
        if mprotect(ro, 128 << 20, PROT_READ | PROT_WRITE) == 0 || errno() != ENOMEM { f |= 32; }
        if mprotect(ro, 1 << 20, PROT_READ | PROT_WRITE) != 0 { f |= 64; }
        // A writable private mapping grows within the limit only.
        let small = mmap(core::ptr::null_mut(), 1 << 20, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
        if small == MAP_FAILED || sc!(SYS_MREMAP, small, 1 << 20, 128 << 20, 1) > 0 || sc!(SYS_MREMAP, small, 1 << 20, 2 << 20, 1) <= 0 { f |= 128; }
        _exit(f);
    }
    st = wait_ms(k, 10000);
    check("rlimit_data_brk_mmap", exited_ok(st), "RLIMIT_DATA not applied as on Linux (bits in exit code)");
    if st >= 0 && wifexited(st) && wexitstatus(st) != 0 { out!("   rlimit_data exit bits 0x{:x}\n", wexitstatus(st)); }

    // RLIMIT_STACK: an image exec'd under a 256 KiB limit overflows its
    // stack 1 MiB down (SIGSEGV); under 8 MiB it does not.
    let mut me = [0u8; 256];
    let sl = readlink(b"/proc/self/exe\0".as_ptr(), me.as_mut_ptr(), 255);
    if sl <= 0 { skip("rlimit_stack_*", "no /proc/self/exe"); }
    else {
        me[sl as usize] = 0;
        for big in 0..2 {
            k = fork();
            if k == 0 {
                let rl = Rlimit { cur: if big != 0 { 8 << 20 } else { 256 << 10 }, max: RLIM_INFINITY };
                if setrlimit(RLIMIT_STACK, &rl) != 0 { _exit(2); }
                let av = [me.as_ptr(), b"--stackprobe\0".as_ptr(), core::ptr::null()];
                execv(me.as_ptr(), av.as_ptr());
                _exit(3);
            }
            st = wait_ms(k, 20000);
            if big != 0 { check("rlimit_stack_8m_deep_ok", exited_ok(st), "1 MiB of stack failed under an 8 MiB limit"); }
            else { check("rlimit_stack_256k_segv", killed_sig(st, SIGSEGV), "1 MiB of stack under a 256 KiB limit did not SIGSEGV"); }
        }
    }

    // RLIMIT_CPU: SIGXCPU at the soft limit, SIGKILL at the hard one.
    k = fork();
    if k == 0 {
        let rl = Rlimit { cur: 1, max: 30 };
        if setrlimit(RLIMIT_CPU, &rl) != 0 { _exit(2); }
        loop { core::hint::black_box(0); }
    }
    st = wait_ms(k, 20000);
    check("rlimit_cpu_soft_sigxcpu", killed_sig(st, SIGXCPU), "no SIGXCPU at the soft CPU limit");
    let mut pfd = [0i32; 2];
    pipe(pfd.as_mut_ptr());
    k = fork();
    if k == 0 {
        close(pfd[0]);
        XCPU_FD.store(pfd[1], Ordering::Relaxed);
        let sa = Sigaction { handler: xcpu_note as extern "C" fn(i32) as usize, mask: [0; 16], flags: 0, restorer: 0 };
        sigaction(SIGXCPU, &sa, core::ptr::null_mut());
        let rl = Rlimit { cur: 1, max: 2 };
        if setrlimit(RLIMIT_CPU, &rl) != 0 { _exit(2); }
        loop { core::hint::black_box(0); }
    }
    close(pfd[1]);
    st = wait_ms(k, 20000);
    let mut xb = [0u8; 8];
    let mut nx = 0isize;
    fcntl(pfd[0], F_SETFL, O_NONBLOCK);
    loop {
        let rr = read(pfd[0], xb.as_mut_ptr() as *mut c_void, 8);
        if rr <= 0 { break; }
        nx += rr;
    }
    close(pfd[0]);
    check("rlimit_cpu_hard_sigkill", killed_sig(st, SIGKILL) && nx >= 1,
          "handled SIGXCPU not followed by SIGKILL at the hard limit");
}

/// --stackprobe: take 1 MiB of stack and touch it a page at a time, from the
/// top down (as a deep recursion would).
#[inline(never)]
pub unsafe fn stackprobe() -> i32 {
    let mut a = core::mem::MaybeUninit::<[u8; 1 << 20]>::uninit();
    let p = a.as_mut_ptr() as *mut u8;
    let mut i = (1usize << 20) - 4096;
    loop {
        core::ptr::write_volatile(p.add(i), 1);
        if i < 4096 { break; }
        i -= 4096;
    }
    core::ptr::read_volatile(p) as i32 - 1
}

/// Root: RLIMIT_FSIZE on the cwd's filesystem (f2fs /root on LeandrOS),
/// which the unprivileged run usually cannot write.
pub unsafe fn root_fsize_cwd(_a: *mut c_void) {
    let path = bf!(96, "privtest.{}.rootfsize", getpid());
    fsize_on("root_cwd", path.p());
}
