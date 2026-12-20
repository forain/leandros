//! `f2fstest umlazy MNT` (lane umountlazy): MNT is an f2fs mount point (not `/`). Lazy umount (MNT_DETACH) of a mount
//! with an open fd or a shared mapping keeps the volume alive and fully usable until the last holder lets go:
//!  * the path is free at once (open of MNT/file fails; a tmpfs can be mounted on MNT meanwhile),
//!  * reads and writes through the fd / the mapping keep working,
//!  * the device stays fenced: a second mount of it is EBUSY,
//!  * after the last close / munmap the volume is torn down by the reaper (poll the remount), and everything written
//!    through the holder is on disk (read back after the remount; the host harness then runs fsck.f2fs).
//! An idle mount is torn down at once (the remount works immediately). A cwd-only holder is lane 4: reported, not
//! asserted.

use leandros_libc::*;
use crate::churn::{out, out_dec, path, errno};

const PROT_RW: i32 = 3;
const MAP_SHARED: i32 = 1;
const MNT_DETACH: i32 = 2;
const EBUSY: u64 = 16;
const LEN: usize = 64 * 1024;

fn pat(i: usize, salt: u8) -> u8 { (i as u8).wrapping_mul(13) ^ salt }

macro_rules! fail { ($($s:expr),*) => {{ out(b"FAIL umlazy: "); $( out($s); )* out(b"\n"); return 1; }} }

struct Ctx { mp: [u8; 64], dev: [u8; 40] }

unsafe fn mnt_dev(c: &Ctx) -> i32 { mount(c.dev.as_ptr(), c.mp.as_ptr(), b"f2fs\0".as_ptr(), 0, core::ptr::null()) }

/// Remount the device, polling while the reaper finishes the teardown (EBUSY). 0 on success.
unsafe fn remount_poll(c: &Ctx) -> bool {
    for _ in 0..200 {
        if mnt_dev(c) == 0 { return true; }
        if errno() != EBUSY { return false; }
        usleep(50_000);
    }
    false
}

unsafe fn check_file(f: *const u8, salt: u8, len: usize, what: &[u8]) -> bool {
    let fd = open(f, O_RDONLY, 0);
    if fd < 0 { out(b"FAIL umlazy: "); out(what); out(b": reopen failed\n"); return false; }
    let mut back = [0u8; LEN];
    let got = read(fd, back.as_mut_ptr(), LEN);
    close(fd);
    if got != len as isize { out(b"FAIL umlazy: "); out(what); out(b": short read\n"); return false; }
    for i in 0..len {
        if back[i] != pat(i, salt) { out(b"FAIL umlazy: "); out(what); out(b": data lost at byte "); out_dec(i as u64); out(b"\n"); return false; }
    }
    true
}

pub unsafe fn umlazy(mnt: &[u8]) -> i32 {
    let mut c = Ctx { mp: [0u8; 64], dev: [0u8; 40] };
    for (i, &ch) in mnt.iter().enumerate().take(60) { c.mp[i] = ch; }
    let mut dl = 0;
    let n = devinfo::mounts_count();
    for i in 0..n.max(0) as usize {
        if let Some(m) = devinfo::mounts_info(i) {
            if m.mountpoint() == mnt && m.fstype() == b"f2fs" {
                let d = m.device();
                if d.first() != Some(&b'/') { for &ch in b"/dev/" { c.dev[dl] = ch; dl += 1; } }
                for &ch in d { c.dev[dl] = ch; dl += 1; }
            }
        }
    }
    if dl == 0 { fail!(b"no f2fs mount at the given dir"); }
    chdir(b"/\0".as_ptr());
    let mut pb = [0u8; 256];
    let f = path(&mut pb, mnt, b"ul_data", None);
    let mut buf = [0u8; LEN];

    // 1. Open-fd holder: detach, keep using the fd, remount is EBUSY, tmpfs on the freed path, close, remount, data.
    let fd = open(f, O_CREAT | O_RDWR | O_TRUNC, 0o644);
    if fd < 0 { fail!(b"open"); }
    for i in 0..LEN / 2 { buf[i] = pat(i, 0x11); }
    if write(fd, buf.as_ptr(), LEN / 2) != (LEN / 2) as isize { fail!(b"write 1"); }
    if umount2(c.mp.as_ptr(), MNT_DETACH) != 0 { fail!(b"umount -l with an open fd failed"); }
    let g = open(f, O_RDONLY, 0);
    if g >= 0 { close(g); fail!(b"path still reachable after umount -l"); }
    if mnt_dev(&c) == 0 { fail!(b"device mounted twice while detached"); }
    if errno() != EBUSY { fail!(b"second mount of a detached device is not EBUSY"); }
    for i in LEN / 2..LEN { buf[i] = pat(i, 0x11); }
    if write(fd, buf.as_ptr().add(LEN / 2), LEN / 2) != (LEN / 2) as isize { fail!(b"write through the detached fd"); }
    let mut rb = [0u8; 4096];
    if lseek(fd, 100, 0) != 100 || read(fd, rb.as_mut_ptr(), 4096) != 4096 || rb[0] != pat(100, 0x11) { fail!(b"read through the detached fd"); }
    // The path is free: another filesystem can be mounted on it while the old one lives on.
    if mount(b"tmpfs\0".as_ptr(), c.mp.as_ptr(), b"tmpfs\0".as_ptr(), 0, core::ptr::null()) != 0 { fail!(b"tmpfs on the freed path"); }
    let mut pb2 = [0u8; 256];
    let tf = path(&mut pb2, mnt, b"ul_tmp", None);
    let t = open(tf, O_CREAT | O_RDWR, 0o644);
    if t < 0 { fail!(b"file on the tmpfs"); }
    close(t);
    if umount2(c.mp.as_ptr(), 0) != 0 { fail!(b"umount of the tmpfs on the freed path"); }
    close(fd);
    if !remount_poll(&c) { fail!(b"remount after the last close"); }
    if !check_file(f, 0x11, LEN, b"fd holder") { return 1; }

    // 2. Mapping holder (fd closed: the mapping alone keeps the file).
    let fd = open(f, O_RDWR | O_TRUNC, 0);
    if fd < 0 { fail!(b"open 2"); }
    for i in 0..LEN { buf[i] = 0; }
    if write(fd, buf.as_ptr(), LEN) != LEN as isize { fail!(b"presize"); }
    let m = mmap(core::ptr::null_mut(), LEN, PROT_RW, MAP_SHARED, fd, 0);
    if m.is_null() || m as isize == -1 { fail!(b"mmap"); }
    close(fd);
    for i in 0..LEN / 2 { core::ptr::write_volatile(m.add(i), pat(i, 0x22)); }
    if umount2(c.mp.as_ptr(), MNT_DETACH) != 0 { fail!(b"umount -l with a mapping failed"); }
    if mnt_dev(&c) == 0 { fail!(b"device mounted twice while a mapping holds it"); }
    if errno() != EBUSY { fail!(b"mapping: second mount is not EBUSY"); }
    for i in LEN / 2..LEN { core::ptr::write_volatile(m.add(i), pat(i, 0x22)); } // stores after the detach
    usleep(300_000);
    if mnt_dev(&c) == 0 { fail!(b"mapping holder did not keep the mount alive"); }
    munmap(m, LEN); // dirty, never msync'd: the teardown writes it back
    if !remount_poll(&c) { fail!(b"remount after munmap"); }
    if !check_file(f, 0x22, LEN, b"mmap holder") { return 1; }

    // 3. No holder: torn down at once, the remount works immediately.
    if umount2(c.mp.as_ptr(), MNT_DETACH) != 0 { fail!(b"idle umount -l"); }
    if mnt_dev(&c) != 0 { fail!(b"idle: immediate remount failed"); }

    // 4. cwd-only holder (lane 4): report only.
    chdir(c.mp.as_ptr());
    if umount2(c.mp.as_ptr(), MNT_DETACH) != 0 { fail!(b"umount -l with a cwd holder"); }
    chdir(b"/\0".as_ptr());
    if !remount_poll(&c) { fail!(b"remount after the cwd holder left"); }
    out(b"INFO umlazy: cwd-only holder does not keep the mount alive (lane pathhold)\n");
    unlink(f);
    out(b"PASS umlazy\n");
    0
}
