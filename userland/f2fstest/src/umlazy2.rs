//! `f2fstest umlazydl MNT` / `f2fstest umlazysync MNT` (lane umountlazy, review must-fixes):
//!  * umlazydl: a lazily detached f2fs volume with an mmap holder while a tmpfs mapping is munmapped (the unpin runs
//!    under MMAP_FILES: it used to reap the detach registry inline and deadlock on the same lock) and the f2fs
//!    mapping goes after it; the volume then tears down and the remount sees the data.
//!  * umlazysync: write a marker through an fd, detach, sync(2), print SYNCED and hold the fd (the host harness kills
//!    the VM and greps the image for the marker, then fsck's it).
use leandros_libc::*;
use leandros_libc::syscall::{nr, syscall0};
use crate::churn::{out, path, errno};

const PROT_RW: i32 = 3;
const MAP_SHARED: i32 = 1;
const MNT_DETACH: i32 = 2;
const EBUSY: u64 = 16;
const LEN: usize = 16 * 1024;

macro_rules! fail { ($n:expr, $($s:expr),*) => {{ out(b"FAIL "); out($n); out(b": "); $( out($s); )* out(b"\n"); return 1; }} }

unsafe fn find(mnt: &[u8], mp: &mut [u8; 64], dev: &mut [u8; 40]) -> bool {
    for (i, &ch) in mnt.iter().enumerate().take(60) { mp[i] = ch; }
    let mut dl = 0;
    let n = devinfo::mounts_count();
    for i in 0..n.max(0) as usize {
        if let Some(m) = devinfo::mounts_info(i) {
            if m.mountpoint() == mnt && m.fstype() == b"f2fs" {
                let d = m.device();
                if d.first() != Some(&b'/') { for &ch in b"/dev/" { dev[dl] = ch; dl += 1; } }
                for &ch in d { dev[dl] = ch; dl += 1; }
            }
        }
    }
    dl != 0
}

pub unsafe fn umlazydl(mnt: &[u8]) -> i32 {
    let (mut mp, mut dev) = ([0u8; 64], [0u8; 40]);
    if !find(mnt, &mut mp, &mut dev) { fail!(b"umlazydl", b"no f2fs mount at the given dir"); }
    chdir(b"/\0".as_ptr());
    let mut pb = [0u8; 256];
    let f = path(&mut pb, mnt, b"dl_data", None);
    let fd = open(f, O_CREAT | O_RDWR | O_TRUNC, 0o644);
    if fd < 0 { fail!(b"umlazydl", b"open"); }
    let buf = [0x5Au8; LEN];
    if write(fd, buf.as_ptr(), LEN) != LEN as isize { fail!(b"umlazydl", b"write"); }
    let m = mmap(core::ptr::null_mut(), LEN, PROT_RW, MAP_SHARED, fd, 0);
    if m.is_null() || m as isize == -1 { fail!(b"umlazydl", b"mmap"); }
    close(fd);
    core::ptr::write_volatile(m, 0xA7);
    if umount2(mp.as_ptr(), MNT_DETACH) != 0 { fail!(b"umlazydl", b"umount -l"); }
    // A tmpfs mapping munmapped while the detached f2fs entry is registered and busy.
    for round in 0..8 {
        let tp = b"/tmp/dl_tmpfs\0";
        let t = open(tp.as_ptr(), O_CREAT | O_RDWR | O_TRUNC, 0o644);
        if t < 0 { fail!(b"umlazydl", b"tmpfs open"); }
        if write(t, buf.as_ptr(), 4096) != 4096 { fail!(b"umlazydl", b"tmpfs write"); }
        let tm = mmap(core::ptr::null_mut(), 4096, PROT_RW, MAP_SHARED, t, 0);
        if tm.is_null() || tm as isize == -1 { fail!(b"umlazydl", b"tmpfs mmap"); }
        close(t);
        core::ptr::write_volatile(tm, round as u8);
        munmap(tm, 4096); // deadlocked here before the fix
        unlink(tp.as_ptr());
    }
    if mount(dev.as_ptr(), mp.as_ptr(), b"f2fs\0".as_ptr(), 0, core::ptr::null()) == 0 { fail!(b"umlazydl", b"device mounted twice while mapped"); }
    if errno() != EBUSY { fail!(b"umlazydl", b"second mount is not EBUSY"); }
    munmap(m, LEN);
    let mut ok = false;
    for _ in 0..200 {
        if mount(dev.as_ptr(), mp.as_ptr(), b"f2fs\0".as_ptr(), 0, core::ptr::null()) == 0 { ok = true; break; }
        usleep(50_000);
    }
    if !ok { fail!(b"umlazydl", b"remount after the last munmap"); }
    let fd = open(f, O_RDONLY, 0);
    if fd < 0 { fail!(b"umlazydl", b"reopen"); }
    let mut b = [0u8; 8];
    let r = read(fd, b.as_mut_ptr(), 8);
    close(fd);
    if r != 8 || b[0] != 0xA7 || b[1] != 0x5A { fail!(b"umlazydl", b"mapped store lost"); }
    unlink(f);
    out(b"PASS umlazydl\n");
    0
}

pub unsafe fn umlazysync(mnt: &[u8]) -> i32 {
    let (mut mp, mut dev) = ([0u8; 64], [0u8; 40]);
    if !find(mnt, &mut mp, &mut dev) { fail!(b"umlazysync", b"no f2fs mount at the given dir"); }
    chdir(b"/\0".as_ptr());
    let mut pb = [0u8; 256];
    let f = path(&mut pb, mnt, b"sy_data", None);
    let fd = open(f, O_CREAT | O_RDWR | O_TRUNC, 0o644);
    if fd < 0 { fail!(b"umlazysync", b"open"); }
    let mut buf = [0u8; 8192];
    let mark = b"LAZYSYNCMARKER-0123456789abcdef-";
    for i in 0..buf.len() { buf[i] = mark[i % mark.len()]; }
    if write(fd, buf.as_ptr(), buf.len()) != buf.len() as isize { fail!(b"umlazysync", b"write"); }
    if umount2(mp.as_ptr(), MNT_DETACH) != 0 { fail!(b"umlazysync", b"umount -l"); }
    syscall0(nr::SYNC);
    out(b"SYNCED\n");
    for _ in 0..600 { usleep(500_000); }
    close(fd);
    0
}
