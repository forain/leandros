//! Kernel hardening (LeandrOS only): PAN/SMAP and PXN/SMEP.
//! SYS_SECPROBE (591, root only) makes the kernel do what it must never do on
//! its own: load from a user page outside sched::uaccess (PAN must trap it),
//! and branch to user code (PXN must refuse the fetch).

use crate::sys::*;
use core::ffi::c_void;

unsafe fn pan_probe_child(page: *mut i64) -> ! {
    let r = sc!(LOS_SECPROBE, 1, page);
    out!("   secprobe raw load returned {}\n", r);
    _exit(if r == 1 { 0 } else { 1 }) // 1: PAN trapped it (audit); 0: unhindered
}

#[cfg(target_arch = "aarch64")]
mod epoll {
    use super::*;
    use core::sync::atomic::{AtomicI32, Ordering};

    // Lane piepollnull (Pi 5 wedge, a9a61b2b): a multi-threaded /bin/sh took an
    // EL1 fault inside epoll_pwait with EPOLL held; the fault-kill path re-took
    // EPOLL on exit and all four CPUs spun on it. Both cases run with a second
    // thread parked in epoll_pwait, as the shell had.
    #[repr(C)]
    pub struct EpollEvent { pub events: u32, pub data: u64 }
    extern "C" {
        fn epoll_create1(flags: i32) -> i32;
        fn epoll_ctl(ep: i32, op: i32, fd: i32, ev: *mut EpollEvent) -> i32;
        fn epoll_wait(ep: i32, ev: *mut EpollEvent, max: i32, timeout: i32) -> i32;
        fn pthread_create(t: *mut usize, attr: *const c_void, f: extern "C" fn(*mut c_void) -> *mut c_void, arg: *mut c_void) -> i32;
    }
    const EPOLLIN: u32 = 1;
    const EPOLL_CTL_ADD: i32 = 1;
    static EP_PARKED_FD: AtomicI32 = AtomicI32::new(-1);
    extern "C" fn ep_parker(_a: *mut c_void) -> *mut c_void {
        let mut ev = EpollEvent { events: 0, data: 0 };
        loop { unsafe { epoll_wait(EP_PARKED_FD.load(Ordering::Relaxed), &mut ev, 1, -1); } }
    }
    unsafe fn ep_start_parker() -> i32 {
        let mut t = 0usize;
        let fd = epoll_create1(0);
        EP_PARKED_FD.store(fd, Ordering::Relaxed);
        if fd < 0 || pthread_create(&mut t, core::ptr::null(), ep_parker, core::ptr::null_mut()) != 0 { return -1; }
        let ts = Timespec { sec: 0, nsec: 20 * 1000 * 1000 };
        nanosleep(&ts, core::ptr::null_mut());
        0
    }
    pub unsafe fn epoll_fault_cases() {
        // 1: an unwritable events buffer on a ready instance is EFAULT, never a
        // kernel fault and never "1 event" with nothing written.
        let mut k = fork();
        if k == 0 {
            if ep_start_parker() != 0 { _exit(3); }
            let mut p = [0i32; 2];
            let ep = epoll_create1(0);
            if ep < 0 || pipe(p.as_mut_ptr()) != 0 || write(p[1], b"x".as_ptr() as *const c_void, 1) != 1 { _exit(3); }
            let mut ev = EpollEvent { events: EPOLLIN, data: 7 };
            if epoll_ctl(ep, EPOLL_CTL_ADD, p[0], &mut ev) != 0 { _exit(3); }
            let hole = mmap(core::ptr::null_mut(), 4096, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
            munmap(hole, 4096);
            let mut bad = false;
            for _ in 0..4 {
                set_errno(0);
                let r = sc!(SYS_EPOLL_PWAIT, ep, hole, 4, 0, 0, 8);
                if !(r == -1 && errno() == EFAULT) {
                    out!("   epoll_pwait(unmapped events) = {} errno {}\n", r, errno());
                    bad = true;
                }
            }
            let mut got = EpollEvent { events: 0, data: 0 };
            let r = epoll_wait(ep, &mut got, 1, 0);
            _exit(if bad { 1 } else if r == 1 && got.data == 7 { 0 } else { 2 });
        }
        let mut st = wait_ms(k, 10000);
        check("epoll_pwait_unwritable_events_efault", exited_ok(st),
              "epoll_pwait into an unmapped events buffer did not answer EFAULT (or lost the event)");
        // 2: a kernel fault on a user address while EPOLL is held kills only
        // the caller; EPOLL must be free afterwards.
        k = fork();
        if k == 0 {
            if ep_start_parker() != 0 { _exit(3); }
            let r = sc!(LOS_SECPROBE, 4, 0);
            out!("   secprobe store under EPOLL returned {}\n", r);
            _exit(1);
        }
        st = wait_ms(k, 10000);
        let killed = killed_sig(st, SIGSEGV);
        let ep = epoll_create1(0);
        let mut ev = EpollEvent { events: 0, data: 0 };
        let free_after = ep >= 0 && epoll_wait(ep, &mut ev, 1, 0) == 0;
        if ep >= 0 { close(ep); }
        check("kernel_fault_under_epoll_lock_releases_it", killed && free_after,
              "fault-kill under EPOLL did not SIGSEGV the caller or left EPOLL held");
    }
}

unsafe fn uaccess_pipe_ok(page: *mut i64) -> bool {
    let mut up = [0i32; 2];
    let mut back = 0i64;
    let ts = Timespec { sec: 0, nsec: 1000 };
    let ok = pipe(up.as_mut_ptr()) == 0
        && write(up[1], page as *const c_void, 8) == 8
        && read(up[0], &mut back as *mut i64 as *mut c_void, 8) == 8
        && back == 0x1234
        && nanosleep(&ts, core::ptr::null_mut()) == 0;
    close(up[0]); close(up[1]);
    ok
}

pub unsafe fn root_hardening_cases() {
    if !on_leandros() { skip("kernel_pan_*", "not LeandrOS"); return; }
    let mode = sc!(LOS_SECPROBE, 0, 0);
    if mode < 0 { check("kernel_secprobe", false, "SYS_SECPROBE failed"); return; }
    let page = mmap(core::ptr::null_mut(), 4096, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0) as *mut i64;
    *page = 0x1234;
    let strict = if mode & 2 != 0 { "strict" } else { "audit" };

    #[cfg(target_arch = "aarch64")]
    {
        if mode & 1 == 0 { skip("kernel_pan_traps_raw_access", "no FEAT_PAN on this CPU (or pan=off)"); }
        else {
            let k = fork();
            if k == 0 { pan_probe_child(page); }
            let st = wait_ms(k, 10000);
            // strict: the kernel kills the task; audit: the trap is counted and
            // the access let through. Either proves PAN fired.
            let ok = st >= 0 && (killed_sig(st, SIGSEGV) || (wifexited(st) && wexitstatus(st) == 0));
            check("kernel_pan_traps_raw_access", ok, "kernel read user memory with PAN not trapping it");
            out!("   PAN traps since boot: {} (mode {})\n", sc!(LOS_SECPROBE, 3, 0), strict);
        }
        // uaccess still works with PAN on: data through a pipe both ways.
        check("kernel_uaccess_under_pan_ok", uaccess_pipe_ok(page), "copy to/from user broke");
        // PXN: the kernel must not execute a user code page.
        let code = mmap(core::ptr::null_mut(), 4096, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0) as *mut u32;
        *code = 0xd280bd80; // mov x0, #0x5ec
        *code.add(1) = 0xd65f03c0; // ret
        core::arch::asm!("dc cvau, {0}", "dsb ish", "ic ivau, {0}", "dsb ish", "isb", in(reg) code, options(nostack));
        mprotect(code as *mut c_void, 4096, PROT_READ | PROT_EXEC);
        let f: extern "C" fn() -> i64 = core::mem::transmute(code);
        check("user_code_page_runs_at_el0", f() == 0x5ec, "EL0 could not run its own code page");
        // EL0 cache maintenance, as a JIT does it (SCTLR_EL1.UCT/UCI): read
        // CTR_EL0, clean+invalidate a data line, invalidate an icache line.
        // Without the enables each traps to EL1 and the child dies (SIGILL).
        let cm = fork();
        if cm == 0 {
            let ctr: u64;
            core::arch::asm!("mrs {0}, ctr_el0", out(reg) ctr, options(nostack, nomem));
            core::arch::asm!("dc civac, {0}", "dc cvau, {0}", "dsb ish", "ic ivau, {1}", "dsb ish", "isb",
                             in(reg) page, in(reg) code, options(nostack));
            _exit(if ctr != 0 { 0 } else { 1 });
        }
        let cst = wait_ms(cm, 10000);
        check("el0_cache_maintenance_ok", exited_ok(cst), "EL0 CTR_EL0/DC/IC trapped");
        let k = fork();
        if k == 0 {
            let r = sc!(LOS_SECPROBE, 2, code);
            out!("   secprobe kernel call of user code returned {:#x}\n", r);
            _exit(1);
        }
        let st = wait_ms(k, 10000);
        check("kernel_pxn_refuses_user_code", killed_sig(st, SIGSEGV), "kernel executed a user code page (PXN clear)");
        munmap(code as *mut c_void, 4096); munmap(page as *mut c_void, 4096);
        epoll::epoll_fault_cases();
    }
    #[cfg(target_arch = "x86_64")]
    {
        // x86_64: SMAP is the PAN counterpart, SMEP the PXN one.
        if mode & 1 == 0 { skip("kernel_smap_traps_raw_access", "no SMAP on this CPU (or pan=off)"); }
        else {
            let k = fork();
            if k == 0 { pan_probe_child(page); }
            let st = wait_ms(k, 10000);
            let ok = st >= 0 && (killed_sig(st, SIGSEGV) || (wifexited(st) && wexitstatus(st) == 0));
            check("kernel_smap_traps_raw_access", ok, "kernel read user memory with SMAP not trapping it");
            out!("   SMAP traps since boot: {} (mode {})\n", sc!(LOS_SECPROBE, 3, 0), strict);
        }
        check("kernel_uaccess_under_smap_ok", uaccess_pipe_ok(page), "copy to/from user broke");
        // SMEP: the kernel must not execute a user code page.
        let code = mmap(core::ptr::null_mut(), 4096, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0) as *mut u8;
        let mov_ret = [0xb8u8, 0xec, 0x05, 0x00, 0x00, 0xc3]; // mov eax, 0x5ec; ret
        core::ptr::copy_nonoverlapping(mov_ret.as_ptr(), code, mov_ret.len());
        mprotect(code as *mut c_void, 4096, PROT_READ | PROT_EXEC);
        let f: extern "C" fn() -> i64 = core::mem::transmute(code);
        check("user_code_page_runs_at_ring3", f() & 0xffff_ffff == 0x5ec, "ring 3 could not run its own code page");
        let k = fork();
        if k == 0 {
            let r = sc!(LOS_SECPROBE, 2, code);
            out!("   secprobe kernel call of user code returned {:#x}\n", r);
            _exit(1);
        }
        let st = wait_ms(k, 10000);
        check("kernel_smep_refuses_user_code", killed_sig(st, SIGSEGV), "kernel executed a user code page (SMEP off)");
        munmap(code as *mut c_void, 4096); munmap(page as *mut c_void, 4096);
    }
}
