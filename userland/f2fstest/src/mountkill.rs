//! `f2fstest mountkill MNT`: MNT is an f2fs mount point (not `/`) nobody uses. A process with two threads is ended while one of
//! them mounts the volume, at 60 different moments: by SIGKILL from outside, and by exit_group of the other thread. After each,
//! the volume can be mounted again at once, or the mount was made; nothing of a half-made one stays.

use leandros_libc::*;
use leandros_libc::syscall::{nr, syscall1, syscall2};
use crate::churn::{out, out_dec, errno};

#[cfg(target_arch = "aarch64")] const NR_KILL: usize = 129;
#[cfg(not(target_arch = "aarch64"))] const NR_KILL: usize = 62;
#[cfg(target_arch = "aarch64")] const NR_EXIT_GROUP: usize = 94;
#[cfg(not(target_arch = "aarch64"))] const NR_EXIT_GROUP: usize = 231;
const CLONE_THREAD: usize = 0x100 | 0x200 | 0x400 | 0x800 | 0x10000 | 0x40000; // VM, FS, FILES, SIGHAND, THREAD, SYSVSEM
const EBUSY: u64 = 16;
const ROUNDS: u32 = 60;

static mut STACK: [u8; 65536] = [0; 65536];
static mut DELAY_US: u32 = 0;
static mut BY_THREAD: bool = false;

extern "C" fn ender(_: usize) -> ! {
    unsafe {
        if BY_THREAD { usleep(DELAY_US); syscall1(NR_EXIT_GROUP, 7); }
        loop { usleep(1_000_000); }
    }
}

#[cfg(not(target_arch = "aarch64"))]
unsafe fn second_thread() -> isize {
    let top = (core::ptr::addr_of_mut!(STACK) as usize) + 65536;
    let sp = top - 16;
    *(sp as *mut usize) = ender as *const () as usize;
    *((sp + 8) as *mut usize) = 0;
    let ret: isize;
    core::arch::asm!(
        "syscall",
        "test rax, rax",
        "jnz 2f",
        "pop rax",
        "pop rdi",
        "call rax",
        "ud2",
        "2:",
        inlateout("rax") nr::CLONE as isize => ret,
        in("rdi") CLONE_THREAD, in("rsi") sp, in("rdx") 0usize, in("r10") 0usize, in("r8") 0usize,
        lateout("rcx") _, lateout("r11") _,
        options(nostack)
    );
    ret
}

#[cfg(target_arch = "aarch64")]
unsafe fn second_thread() -> isize {
    let top = (core::ptr::addr_of_mut!(STACK) as usize) + 65536;
    let sp = top - 16;
    *(sp as *mut usize) = ender as *const () as usize;
    *((sp + 8) as *mut usize) = 0;
    let ret: isize;
    core::arch::asm!(
        "svc #0",
        "cbnz x0, 2f",
        "ldp x9, x0, [sp], #16",
        "blr x9",
        "brk #0",
        "2:",
        inlateout("x0") CLONE_THREAD as isize => ret,
        in("x1") sp, in("x2") 0usize, in("x3") 0usize, in("x4") 0usize, in("x8") nr::CLONE,
        out("x9") _,
        options(nostack)
    );
    ret
}

unsafe fn do_mount(dev: &[u8], mp: &[u8]) -> i32 { mount(dev.as_ptr(), mp.as_ptr(), b"f2fs\0".as_ptr(), 0, core::ptr::null()) }

/// Mount in a child, so that a mount that never returns is a failure of the test and not a hang.
unsafe fn mount_soon(dev: &[u8], mp: &[u8]) -> bool {
    let kid = fork();
    if kid == 0 { exit(if do_mount(dev, mp) == 0 { 0 } else { (errno() as i32).clamp(1, 255) }); }
    if kid < 0 { return false; }
    let mut st = 0i32;
    for _ in 0..3000 {
        if wait4(kid, &mut st, 1, core::ptr::null_mut()) == kid {
            if st != 0 { out(b"# mount: status "); out_dec(st as u64); out(b"\n"); }
            return st == 0;
        }
        usleep(10_000);
    }
    out(b"# mount: no answer for 30 s\n");
    syscall2(NR_KILL, kid as usize, 9);
    false
}

unsafe fn is_mounted(mnt: &[u8]) -> bool {
    (0..devinfo::mounts_count().max(0) as usize).filter_map(|i| devinfo::mounts_info(i)).any(|m| m.mountpoint() == mnt && m.fstype() == b"f2fs")
}

/// The mount may be held for a moment by a process that ends.
unsafe fn umount_soon(mp: &[u8]) -> bool {
    for _ in 0..200 {
        if umount2(mp.as_ptr(), 0) == 0 { return true; }
        if errno() != EBUSY { break; }
        usleep(10_000);
    }
    out(b"# umount errno="); out_dec(errno()); out(b"\n");
    false
}

pub unsafe fn mountkill(mnt: &[u8]) -> i32 {
    let mut mp = [0u8; 64];
    for (i, &c) in mnt.iter().enumerate().take(60) { mp[i] = c; }
    let mut dev = [0u8; 40];
    let mut dl = 0;
    for m in (0..devinfo::mounts_count().max(0) as usize).filter_map(|i| devinfo::mounts_info(i)) {
        if m.mountpoint() == mnt && m.fstype() == b"f2fs" {
            let d = m.device();
            dl = 0;
            if d.first() != Some(&b'/') { for &c in b"/dev/" { dev[dl] = c; dl += 1; } }
            for &c in d { if dl < 39 { dev[dl] = c; dl += 1; } }
            for c in &mut dev[dl..] { *c = 0; }
        }
    }
    if dl == 0 { out(b"FAIL mountkill: no f2fs mount at the given dir\n"); return 1; }
    chdir(b"/\0".as_ptr());
    if !umount_soon(&mp) { out(b"FAIL mountkill: first umount\n"); return 1; }
    // How long a mount takes: the moments are spread over it.
    let now = || { let mut t: timespec = core::mem::zeroed(); clock_gettime(1, &mut t); t.tv_sec as u64 * 1_000_000 + t.tv_nsec as u64 / 1000 };
    let t0 = now();
    if !mount_soon(&dev, &mp) { out(b"FAIL mountkill: plain mount\n"); return 1; }
    let took = (now() - t0).clamp(1000, 2_000_000);
    if !umount_soon(&mp) { out(b"FAIL mountkill: second umount\n"); return 1; }
    let mut made = 0;
    for r in 0..ROUNDS {
        DELAY_US = (took * (r as u64 / 2 + 1) / (ROUNDS as u64 / 2)) as u32;
        BY_THREAD = r % 2 == 1;
        let kid = fork();
        if kid == 0 {
            if second_thread() < 0 { exit(3); }
            do_mount(&dev, &mp);
            loop { usleep(1_000_000); }
        }
        if kid < 0 { out(b"FAIL mountkill: fork\n"); mount_soon(&dev, &mp); return 1; }
        if !BY_THREAD { usleep(DELAY_US); syscall2(NR_KILL, kid as usize, 9); }
        let mut st = 0i32;
        wait4(kid, &mut st, 0, core::ptr::null_mut());
        if st == 3 << 8 { out(b"FAIL mountkill: clone\n"); mount_soon(&dev, &mp); return 1; }
        if is_mounted(mnt) { made += 1; if !umount_soon(&mp) { out(b"FAIL mountkill: umount after round "); out_dec(r as u64); out(b"\n"); return 1; } }
        if !mount_soon(&dev, &mp) { out(b"FAIL mountkill: mount after round "); out_dec(r as u64); out(b"\n"); return 1; }
        if !umount_soon(&mp) { out(b"FAIL mountkill: umount after round "); out_dec(r as u64); out(b"\n"); return 1; }
    }
    if !mount_soon(&dev, &mp) { out(b"FAIL mountkill: last mount\n"); return 1; }
    out(b"PASS mountkill: "); out_dec(ROUNDS as u64); out(b" rounds, "); out_dec(made); out(b" with the mount made, one takes us ");
    out_dec(took); out(b"\n");
    0
}
