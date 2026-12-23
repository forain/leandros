//! `f2fstest romap MNT` (card remount-ro-writable-mapping-busy): MNT is an f2fs mount point that nobody else maps files of.
//! Remounting it read-only is EBUSY while a process has one of its files mapped shared and writable (or may make it so),
//! also when only a forked child still does. `f2fs_ro=force` switches anyway: then a store through the mapping is a SIGBUS, and
//! what was stored before is in the file. Processes killed while they fork do not keep the mount read-write. The mount is
//! read-write again at the end.

use leandros_libc::*;
use crate::churn::{out, out_dec, path, errno};

const PROT_R: i32 = 1;
const PROT_RW: i32 = 3;
const MAP_SHARED: i32 = 1;
const EBUSY: u64 = 16;
const SIGKILL: usize = 9;
const SIGBUS: i32 = 7;
const PG: usize = 4096;
const LEN: usize = 8 * PG;
const MS_RDONLY: usize = 1;
const MS_REMOUNT: usize = 32;

#[cfg(target_arch = "aarch64")] mod nr { pub const MPROTECT: usize = 226; pub const KILL: usize = 129; pub const PREAD: usize = 67; }
#[cfg(target_arch = "x86_64")] mod nr { pub const MPROTECT: usize = 10; pub const KILL: usize = 62; pub const PREAD: usize = 17; }

unsafe fn remnt(mp: &[u8], fl: usize, data: &[u8]) -> u64 {
    let d = if data.is_empty() { core::ptr::null() } else { data.as_ptr() };
    if mount(b"none\0".as_ptr(), mp.as_ptr(), b"f2fs\0".as_ptr(), (MS_REMOUNT | fl) as _, d as _) == 0 { 0 } else { errno() }
}

/// Exit status of a child that stores into page `pg` of `m` (raw wait status).
unsafe fn store_in_child(m: *mut u8, pg: usize) -> i32 {
    let kid = fork();
    if kid == 0 { core::ptr::write_volatile(m.add(pg * PG + 5), 0x77); exit(0); }
    let mut st = -1i32;
    wait4(kid, &mut st, 0, core::ptr::null_mut());
    st
}

pub unsafe fn romap(mnt: &[u8]) -> i32 {
    let mut mp = [0u8; 64];
    for (i, &c) in mnt.iter().enumerate().take(60) { mp[i] = c; }
    let mut bad = 0;
    let mut chk = |what: &[u8], got: u64, want: u64| {
        if got == want { return; }
        out(b"FAIL romap "); out(what); out(b": got "); out_dec(got); out(b" want "); out_dec(want); out(b"\n");
        bad += 1;
    };
    let mut pb = [0u8; 256];
    let f = path(&mut pb, mnt, b"romap_data", None);
    let fd = open(f, O_CREAT | O_RDWR | O_TRUNC, 0o644);
    if fd < 0 { out(b"FAIL romap open\n"); return 1; }
    let page = [0x11u8; PG];
    for _ in 0..LEN / PG { if write(fd, page.as_ptr(), PG) != PG as isize { out(b"FAIL romap write\n"); return 1; } }
    let m = mmap(core::ptr::null_mut(), LEN, PROT_RW, MAP_SHARED, fd, 0);
    let ro_fd = open(f, O_RDONLY, 0);
    let r = mmap(core::ptr::null_mut(), LEN, PROT_R, MAP_SHARED, ro_fd, 0);
    if m.is_null() || m as isize == -1 || r.is_null() || r as isize == -1 { out(b"FAIL romap mmap\n"); return 1; }
    close(fd); close(ro_fd);
    core::ptr::write_volatile(m, 0x22);

    chk(b"writable mapping", remnt(&mp, MS_RDONLY, b""), EBUSY);
    // Still read-write: a refused remount changes nothing, and the mapping goes on working.
    let g = path(&mut pb, mnt, b"romap_new", None);
    let nfd = open(g, O_CREAT | O_RDWR, 0o644);
    chk(b"create after the refusal", (nfd < 0) as u64, 0);
    if nfd >= 0 { close(nfd); unlink(g); }
    core::ptr::write_volatile(m.add(PG), 0x23);
    chk(b"mprotect", syscall::syscall3(nr::MPROTECT, m as usize, LEN, PROT_R as usize) as u64, 0);
    chk(b"mapping that mprotect can make writable", remnt(&mp, MS_RDONLY, b""), EBUSY);
    syscall::syscall3(nr::MPROTECT, m as usize, LEN, PROT_RW as usize);

    // Only a child has it.
    let kid = fork();
    if kid == 0 { loop { usleep(1_000_000); } }
    munmap(m, LEN);
    chk(b"mapping of a child", remnt(&mp, MS_RDONLY, b""), EBUSY);
    syscall::syscall2(nr::KILL, kid as usize, SIGKILL);
    let mut st = 0i32;
    wait4(kid, &mut st, 0, core::ptr::null_mut());
    // The read-only mapping of a read-only descriptor does not count.
    chk(b"no writable mapping left", remnt(&mp, MS_RDONLY, b""), 0);
    chk(b"read-write again", remnt(&mp, 0, b""), 0);
    chk(b"data of the read-only mapping", core::ptr::read_volatile(r) as u64, 0x22);

    // Processes killed in the middle of a fork do not count as forks under way for ever.
    for i in 0..200u32 {
        let kid = fork();
        if kid == 0 {
            loop {
                let k = fork();
                if k == 0 { exit(0); }
                if k > 0 { wait4(k, core::ptr::null_mut(), 0, core::ptr::null_mut()); }
            }
        }
        if kid < 0 { chk(b"fork", errno(), 0); break; }
        usleep(300 + i * 137 % 3000);
        syscall::syscall2(nr::KILL, kid as usize, SIGKILL);
        wait4(kid, core::ptr::null_mut(), 0, core::ptr::null_mut());
    }
    chk(b"after kills during fork", remnt(&mp, MS_RDONLY, b""), 0);
    chk(b"read-write after the kills", remnt(&mp, 0, b""), 0);

    // f2fs_ro=force.
    let f = path(&mut pb, mnt, b"romap_data", None);
    let fd = open(f, O_RDWR, 0);
    let m = mmap(core::ptr::null_mut(), LEN, PROT_RW, MAP_SHARED, fd, 0);
    if fd < 0 || m.is_null() || m as isize == -1 { out(b"FAIL romap second mmap\n"); return 1; }
    core::ptr::write_volatile(m.add(2 * PG), 0x44);
    let forced = remnt(&mp, MS_RDONLY, b"f2fs_ro=force\0");
    chk(b"f2fs_ro=force", forced, 0);
    if forced == 0 {
        chk(b"store into the page dirty before", (store_in_child(m, 2) & 0x7f) as u64, SIGBUS as u64);
        chk(b"store into a clean page", (store_in_child(m, 3) & 0x7f) as u64, SIGBUS as u64);
        let mut b = [0u8; 8];
        syscall::syscall4(nr::PREAD, fd as usize, b.as_mut_ptr() as usize, 8, 2 * PG);
        chk(b"stored before the switch", b[0] as u64, 0x44);
        chk(b"refused store", b[5] as u64, 0x11);
        chk(b"read-write after f2fs_ro=force", remnt(&mp, 0, b""), 0);
        chk(b"store after read-write", store_in_child(m, 3) as u64, 0);
        syscall::syscall4(nr::PREAD, fd as usize, b.as_mut_ptr() as usize, 8, 3 * PG);
        chk(b"its data", b[5] as u64, 0x77);
    }
    munmap(m, LEN); munmap(r, LEN);
    close(fd);
    unlink(f);
    if bad == 0 { out(b"PASS romap\n"); 0 } else { 1 }
}
