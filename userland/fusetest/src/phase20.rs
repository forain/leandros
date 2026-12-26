//! Phase 20: a FUSE mount made with the mount API takes the open file that FSCONFIG_SET_FD was given, whatever the number means
//! later. (`fusemodtest.py` runs this with FUSE as a module, where the module asks the kernel for it.)
use super::*;
use leandros_libc::syscall::{syscall3, syscall5};

const M20: &[u8] = b"/tmp/fusemnt20\0";
// The same on both architectures.
const MOVE_MOUNT: usize = 429;
const FSOPEN: usize = 430;
const FSCONFIG: usize = 431;
const FSMOUNT: usize = 432;
#[cfg(target_arch = "aarch64")] const DUP3: usize = 24;
#[cfg(target_arch = "x86_64")]  const DUP3: usize = 292;

/// Mount with the open file `fd`; after it was given, its number stands for `then`. 0 or the errno, of the step in the hundreds.
unsafe fn mount20(fd: i32, then: i32) -> i64 {
    let c = syscall2(FSOPEN, b"fuse\0".as_ptr() as usize, 1);
    if c < 0 { return 100 - c as i64; }
    let set = |k: &[u8], v: &[u8]| syscall5(FSCONFIG, c as usize, 1, k.as_ptr() as usize, v.as_ptr() as usize, 0);
    let mut r = 0i64;
    for (k, v) in [(&b"source\0"[..], &b"taken20\0"[..]), (b"rootmode\0", b"40000\0"), (b"user_id\0", b"0\0"), (b"group_id\0", b"0\0")] {
        let e = set(k, v);
        if e < 0 && r == 0 { r = 200 - e as i64; }
    }
    let e = syscall5(FSCONFIG, c as usize, 5, b"fd\0".as_ptr() as usize, 0, fd as usize); // FSCONFIG_SET_FD
    if e < 0 && r == 0 { r = 300 - e as i64; }
    // The number is another file now.
    if syscall3(DUP3, then as usize, fd as usize, 0) != fd as isize && r == 0 { r = 400; }
    if r == 0 {
        let e = syscall5(FSCONFIG, c as usize, 6, 0, 0, 0); // FSCONFIG_CMD_CREATE
        if e < 0 { r = 500 - e as i64; }
    }
    if r == 0 {
        let m = syscall3(FSMOUNT, c as usize, 1, 0);
        if m < 0 { r = 600 - m as i64; } else {
            let e = syscall5(MOVE_MOUNT, m as usize, b"\0".as_ptr() as usize, AT_FDCWD as usize, M20.as_ptr() as usize, 4); // MOVE_MOUNT_F_EMPTY_PATH
            if e < 0 { r = 700 - e as i64; }
            close(m as i32);
        }
    }
    close(c as i32);
    r
}

pub unsafe fn phase20() {
    mkdir(M20.as_ptr(), 0o755);
    // The daemon's file was given; the number is /dev/null when the mount is made.
    let dev = open(b"/dev/fuse\0".as_ptr(), O_RDWR, 0);
    let null = open(b"/dev/null\0".as_ptr(), O_RDWR, 0);
    let dp = fork();
    if dp == 0 { phase19::daemon19(dev); }
    let r = mount20(dev, null);
    let f = open(b"/tmp/fusemnt20/src\0".as_ptr(), O_RDONLY, 0);
    if r != 0 || f < 0 { say(b"  step and errno="); num(r); say(b" open="); num(f as i64); say(b"\n"); }
    verdict(b"fsconfig_fd_taken", r == 0 && f >= 0);
    if f >= 0 { close(f); }
    kill_child(dp);
    if r == 0 { for _ in 0..40 { if umount2(M20.as_ptr(), 0) == 0 { break; } usleep(100_000); } }
    // The other way round: /dev/null was given, so /dev/fuse under its number does not count. (Linux refuses at CMD_CREATE, here
    // the file system is made when it is attached.)
    let fuse = open(b"/dev/fuse\0".as_ptr(), O_RDWR, 0);
    let r = mount20(null, fuse);
    if r % 100 == 0 { umount2(M20.as_ptr(), 2); }
    if r != 509 && r != 709 && r != 522 && r != 722 { say(b"  step and errno="); num(r); say(b"\n"); }
    verdict(b"fsconfig_fd_not_the_later_one", matches!(r, 509 | 709 | 522 | 722));
    for x in [dev, null, fuse] { close(x); }
}
