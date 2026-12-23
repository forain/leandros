//! Phase 13: opening the device nodes and FIFOs of a FUSE mount. Without `default_permissions` Linux checks nothing on open
//! and asks the daemon nothing (FUSE_ACCESS is for access(2) and chdir), so a node of mode 0 opens; what protects a system
//! from the nodes a daemon makes up is MS_NODEV, which fusermount sets on every user's mount.
//! The daemon shows `null` (a character device 1:3), `fifo` and `ctl`, all with mode 0 but the last.
use super::*;

const M13: &[u8] = b"/tmp/fusemnt13";
const N_CTL: u64 = 2;
const N_NULL: u64 = 3;
const N_FIFO: u64 = 4;
/// OPEN and ACCESS requests for `null` and `fifo`.
static mut ASKED: u64 = 0;
#[cfg(target_arch = "x86_64")] const SYS_OPENAT13: usize = 257;
#[cfg(target_arch = "aarch64")] const SYS_OPENAT13: usize = 56;
const O_PATH13: i32 = 0o10000000;
const RDONLY_NONBLOCK: i32 = 0o4000;
const EACCES13: i32 = -13;
const MS_NODEV: usize = 4;
const MS_NOSUID: usize = 2;
const MS_REMOUNT: usize = 32;

unsafe fn attr10(b: &mut [u8], n: u64) {
    p64(b, 0, n); p64(b, 8, if n == N_CTL { 8 } else { 0 });
    p32(b, 60, match n { 1 => 0o040755, N_NULL => 0o020000, N_FIFO => 0o010000, _ => 0o100644 });
    p32(b, 64, 1); p32(b, 76, if n == N_NULL { 0x103 } else { 0 }); p32(b, 80, 4096);
}

unsafe fn daemon10(fd: i32) -> ! {
    static mut REQ: [u8; 70000] = [0; 70000];
    static mut OUT: [u8; 1024] = [0; 1024];
    loop {
        let n = read(fd, (&raw mut REQ).cast::<u8>(), 70000);
        if n < 40 { exit(0); }
        let rq = &REQ[..n as usize];
        let op = u32at(rq, 4); let uniq = u64at(rq, 8); let node = u64at(rq, 16);
        let body = &rq[40..];
        let out = &mut *(&raw mut OUT);
        for x in out.iter_mut() { *x = 0; }
        let mut err: i32 = 0; let mut blen = 0usize;
        match op {
            26 => { p32(&mut out[16..], 0, 7); p32(&mut out[16..], 4, 31); p32(&mut out[16..], 8, 65536); p32(&mut out[16..], 20, 65536); blen = 64; }
            2 | 36 | 42 => continue,
            1 => {
                let t = match &body[..body.len() - 1] { b"ctl" => N_CTL, b"null" => N_NULL, b"fifo" => N_FIFO, _ => 0 };
                if node != 1 || t == 0 { err = -2; } else {
                    p64(&mut out[16..], 0, t); p64(&mut out[16..], 16, 1000); p64(&mut out[16..], 24, 1000);
                    attr10(&mut out[16 + 40..], t); blen = 128;
                }
            }
            3 => { p64(&mut out[16..], 0, 1000); attr10(&mut out[32..], node); blen = 16 + 88; }
            14 | 27 => { if node >= N_NULL { ASKED += 1; } p64(&mut out[16..], 0, node); blen = 16; }
            34 => { if node >= N_NULL { ASKED += 1; } }
            15 => if node == N_CTL && u64at(body, 8) == 0 { p64(&mut out[16..], 0, ASKED); blen = 8; },
            17 => { p64(&mut out[16..], 0, 100); p32(&mut out[16..], 40, 4096); p32(&mut out[16..], 44, 255); blen = 80; }
            28 | 25 | 18 | 29 | 38 => {}
            _ => err = -38,
        }
        p32(out, 0, (16 + blen) as u32); p32(out, 4, err as u32); p64(out, 8, uniq);
        write(fd, out.as_ptr(), 16 + blen);
    }
}

/// Open `name` on the mount as user and group `id`, in a child: 0, or a negative errno.
unsafe fn open_as(id: u32, name: &[u8], fl: i32) -> i32 {
    let mut p = [0u8; 80];
    p[..M13.len()].copy_from_slice(M13); p[M13.len()] = b'/';
    p[M13.len() + 1..M13.len() + 1 + name.len()].copy_from_slice(name);
    let c = fork();
    if c == 0 {
        if id != 0 && (setgroups(0, core::ptr::null()) != 0 || setresgid(id, id, id) != 0 || setresuid(id, id, id) != 0) { exit(200); }
        let r = syscall4(SYS_OPENAT13, AT_FDCWD as usize, p.as_ptr() as usize, fl as usize, 0) as i32;
        exit(if r < 0 { -r } else { 0 });
    }
    let mut st = 0i32;
    wait4(c, &mut st, 0, core::ptr::null_mut());
    if st & 0x7f != 0 { -1000 } else { -((st >> 8) & 0xff) }
}

fn expect(name: &[u8], got: i32, want: i32) {
    if got != want { say(b"  got "); num(got as i64); say(b", want "); num(want as i64); say(b"\n"); }
    verdict(name, got == want);
}

/// Start a daemon and mount it; its pid, or 0.
unsafe fn start(flags: usize, allow_other: bool) -> i32 {
    let fd = open(b"/dev/fuse\0".as_ptr(), O_RDWR, 0);
    if fd < 0 { return 0; }
    let mut mp = [0u8; 80]; mp[..M13.len()].copy_from_slice(M13);
    mkdir(mp.as_ptr(), 0o755);
    let pid = fork();
    if pid == 0 { daemon10(fd); }
    let mut opts = *b"fd=000,rootmode=40000,user_id=0,group_id=0,allow_other\0";
    opts[3] = b'0' + (fd / 100 % 10) as u8; opts[4] = b'0' + (fd / 10 % 10) as u8; opts[5] = b'0' + (fd % 10) as u8;
    if !allow_other { opts[42] = 0; }
    let r = mount(b"fuse10\0".as_ptr(), mp.as_ptr(), b"fuse.fuse10\0".as_ptr(), flags, opts.as_ptr());
    close(fd);
    if r != 0 { kill_child(pid); return 0; }
    pid
}
unsafe fn stop(pid: i32) {
    let mut mp = [0u8; 80]; mp[..M13.len()].copy_from_slice(M13);
    umount2(mp.as_ptr(), 0);
    kill_child(pid);
}
unsafe fn remount(flags: usize) -> i32 {
    let mut mp = [0u8; 80]; mp[..M13.len()].copy_from_slice(M13);
    mount(b"none\0".as_ptr(), mp.as_ptr(), b"none\0".as_ptr(), MS_REMOUNT | flags, core::ptr::null())
}

pub unsafe fn phase13() {
    let pid = start(MS_NOSUID, true);
    verdict(b"fuse13_mount", pid != 0);
    if pid == 0 { return; }
    // No default_permissions: mode 0 stops nobody.
    expect(b"fuse13_device_opens", open_as(1000, b"null", O_RDONLY), 0);
    expect(b"fuse13_fifo_opens", open_as(1000, b"fifo", RDONLY_NONBLOCK), 0);
    let mut b = [0u8; 16];
    let n = slurp(b"/tmp/fusemnt13/ctl\0", &mut b);
    verdict(b"fuse13_daemon_not_asked", n == 8 && u64at(&b, 0) == 0);
    // nodev, set and lifted by a remount: only the device, for root too, and not for an O_PATH handle.
    verdict(b"fuse13_remount_nodev", remount(MS_NOSUID | MS_NODEV) == 0);
    expect(b"fuse13_nodev_device_eacces", open_as(1000, b"null", O_RDONLY), EACCES13);
    expect(b"fuse13_nodev_device_root_eacces", open_as(0, b"null", O_RDONLY), EACCES13);
    expect(b"fuse13_nodev_o_path", open_as(1000, b"null", O_PATH13), 0);
    expect(b"fuse13_nodev_fifo_opens", open_as(1000, b"fifo", RDONLY_NONBLOCK), 0);
    verdict(b"fuse13_remount_dev", remount(MS_NOSUID) == 0);
    expect(b"fuse13_device_opens_again", open_as(1000, b"null", O_RDONLY), 0);
    stop(pid);
    // As fusermount mounts for a user; without allow_other nobody but the mounter gets in.
    let pid = start(MS_NOSUID | MS_NODEV, false);
    verdict(b"fuse13_mount_nodev", pid != 0);
    if pid == 0 { return; }
    expect(b"fuse13_mounted_nodev_eacces", open_as(0, b"null", O_RDONLY), EACCES13);
    expect(b"fuse13_mounted_nodev_fifo", open_as(0, b"fifo", RDONLY_NONBLOCK), 0);
    expect(b"fuse13_other_user_eacces", open_as(1000, b"fifo", RDONLY_NONBLOCK), EACCES13);
    stop(pid);
}
