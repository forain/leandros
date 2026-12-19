//! `f2fstest umountbusy MNT` (lane f2fsbusy): MNT is an f2fs mount point (not `/`). A plain umount with an open fd, a
//! live MAP_SHARED mapping or a cwd inside is EBUSY; once everything is closed it succeeds, and data stored through a
//! shared mapping (then munmap, close) is on disk after the remount.

use leandros_libc::*;
use crate::churn::{out, out_dec, path, errno};

const PROT_RW: i32 = 3;
const MAP_SHARED: i32 = 1;
const EBUSY: u64 = 16;
const LEN: usize = 64 * 1024;

fn pat(i: usize) -> u8 { (i as u8).wrapping_mul(7) ^ 0xA5 }

pub unsafe fn umountbusy(mnt: &[u8]) -> i32 {
    let mut mp = [0u8; 64];
    for (i, &c) in mnt.iter().enumerate().take(60) { mp[i] = c; }
    // Block device of the mount (re-mounted below).
    let mut dev = [0u8; 40];
    let mut dl = 0;
    let n = devinfo::mounts_count();
    for i in 0..n.max(0) as usize {
        if let Some(m) = devinfo::mounts_info(i) {
            if m.mountpoint() == mnt && m.fstype() == b"f2fs" {
                let d = m.device();
                if d.first() != Some(&b'/') { for &c in b"/dev/" { dev[dl] = c; dl += 1; } }
                for &c in d { dev[dl] = c; dl += 1; }
            }
        }
    }
    if dl == 0 { out(b"FAIL umountbusy: no f2fs mount at the given dir\n"); return 1; }
    chdir(b"/\0".as_ptr());

    let mut pb = [0u8; 256];
    let f = path(&mut pb, mnt, b"ub_data", None);
    let fd = open(f, O_CREAT | O_RDWR | O_TRUNC, 0o644);
    if fd < 0 { out(b"FAIL umountbusy open\n"); return 1; }
    let mut buf = [0u8; LEN];
    for i in 0..LEN { buf[i] = pat(i) ^ 0xFF; }
    if write(fd, buf.as_ptr(), LEN) != LEN as isize { out(b"FAIL umountbusy write\n"); return 1; }

    // 1. open fd.
    if umount2(mp.as_ptr(), 0) != -1 || errno() != EBUSY { out(b"FAIL umountbusy: open fd not EBUSY\n"); return 1; }
    // 2. live shared mapping (fd closed: the mapping alone holds the file).
    let m = mmap(core::ptr::null_mut(), LEN, PROT_RW, MAP_SHARED, fd, 0);
    if m.is_null() || m as isize == -1 { out(b"FAIL umountbusy mmap\n"); return 1; }
    close(fd);
    for i in 0..LEN { core::ptr::write_volatile(m.add(i), pat(i)); }
    if umount2(mp.as_ptr(), 0) != -1 || errno() != EBUSY { out(b"FAIL umountbusy: mapping not EBUSY\n"); return 1; }
    // Unmapped but still dirty (never msync'd): the umount must write it back.
    munmap(m, LEN);
    // 3. cwd inside.
    if chdir(mp.as_ptr()) != 0 { out(b"FAIL umountbusy chdir\n"); return 1; }
    if umount2(mp.as_ptr(), 0) != -1 || errno() != EBUSY { out(b"FAIL umountbusy: cwd not EBUSY\n"); return 1; }
    chdir(b"/\0".as_ptr());
    // 4. everything closed: umount succeeds, remount, read back.
    let r = umount2(mp.as_ptr(), 0);
    if r != 0 { out(b"FAIL umountbusy: clean umount errno="); out_dec(errno()); out(b" (another process holds the mount?)\n"); return 1; }
    if mount(dev.as_ptr(), mp.as_ptr(), b"f2fs\0".as_ptr(), 0, core::ptr::null()) != 0 {
        out(b"FAIL umountbusy remount errno="); out_dec(errno()); out(b"\n"); return 1;
    }
    let fd = open(f, O_RDWR, 0);
    if fd < 0 { out(b"FAIL umountbusy reopen\n"); return 1; }
    let mut back = [0u8; LEN];
    let got = read(fd, back.as_mut_ptr(), LEN);
    close(fd);
    if got != LEN as isize { out(b"FAIL umountbusy short read\n"); return 1; }
    for i in 0..LEN {
        if back[i] != pat(i) { out(b"FAIL umountbusy: mmap data lost at byte "); out_dec(i as u64); out(b"\n"); return 1; }
    }
    unlink(f);
    out(b"PASS umountbusy\n");
    0
}
