//! `f2fstest fsx DIR [OPS [SEED]]` (lane f2fs2): a file-system exerciser in the spirit of fsx. Random
//! write / read / truncate / mmap-read / mmap-write(+msync) / fsync / close-reopen operations on one
//! file, every read and every mapping compared with a shadow buffer. 10 000 operations by default.

use leandros_libc::*;
use crate::churn::{out, out_dec, path};

#[cfg(target_arch = "aarch64")]
const SYS_MSYNC: usize = 227;
#[cfg(target_arch = "x86_64")]
const SYS_MSYNC: usize = 26;
#[cfg(target_arch = "aarch64")]
const SYS_FSYNC: usize = 82;
#[cfg(target_arch = "x86_64")]
const SYS_FSYNC: usize = 74;

const MAXLEN: usize = 256 * 1024;
const PROT_RW: i32 = 3;
const MAP_SHARED: i32 = 1;

static mut SHADOW: [u8; MAXLEN] = [0; MAXLEN];
static mut BUF: [u8; 32768] = [0; 32768];

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 { let mut x = self.0; x ^= x << 13; x ^= x >> 7; x ^= x << 17; self.0 = x; x }
    fn below(&mut self, n: u64) -> u64 { if n == 0 { 0 } else { self.next() % n } }
}

unsafe fn fail(op: u64, what: &[u8], a: u64, b: u64) -> i32 {
    out(b"fsx: FAIL op "); out_dec(op); out(b" "); out(what); out(b" a="); out_dec(a); out(b" b="); out_dec(b); out(b"\n");
    1
}

pub unsafe fn fsx(dir: &[u8], ops: u64, seed: u64) -> i32 {
    let mut p = [0u8; 256];
    let name = path(&mut p, dir, b"fsx.dat", None);
    unlink(name);
    let mut fd = open(name, O_RDWR | O_CREAT | O_TRUNC, 0o644);
    if fd < 0 { out(b"fsx: open failed\n"); return 1; }
    let mut rng = Rng(seed | 1);
    let mut size: usize = 0;
    let shadow = core::ptr::addr_of_mut!(SHADOW) as *mut u8;
    let buf = core::ptr::addr_of_mut!(BUF) as *mut u8;
    for op in 0..ops {
        match rng.below(100) {
            0..=29 => { // write
                let len = 1 + rng.below(16384) as usize;
                let off = rng.below((MAXLEN - len) as u64) as usize;
                for i in 0..len { *buf.add(i) = (rng.next() >> 8) as u8; }
                if lseek(fd, off as i64, 0) != off as i64 { return fail(op, b"lseek", off as u64, 0); }
                let n = write(fd, buf, len);
                if n != len as isize { return fail(op, b"short write", n as u64, len as u64); }
                if off > size { core::ptr::write_bytes(shadow.add(size), 0, off - size); }
                core::ptr::copy_nonoverlapping(buf, shadow.add(off), len);
                if off + len > size { size = off + len; }
            }
            30..=54 => { // read + compare
                if size == 0 { continue; }
                let len = 1 + rng.below(16384.min(size as u64)) as usize;
                let off = rng.below((size - len + 1) as u64) as usize;
                if lseek(fd, off as i64, 0) != off as i64 { return fail(op, b"lseek", off as u64, 0); }
                let n = read(fd, buf, len);
                if n != len as isize { return fail(op, b"short read", n as u64, len as u64); }
                for i in 0..len { if *buf.add(i) != *shadow.add(off + i) { return fail(op, b"read mismatch at", (off + i) as u64, off as u64); } }
            }
            55..=64 => { // truncate (shrink or grow)
                let ns = rng.below(MAXLEN as u64) as usize;
                if leandros_libc::syscall::syscall2(crate::SYS_FTRUNCATE, fd as usize, ns) != 0 { return fail(op, b"ftruncate", ns as u64, 0); }
                if ns > size { core::ptr::write_bytes(shadow.add(size), 0, ns - size); }
                size = ns;
            }
            65..=79 => { // mmap read of the whole file
                if size == 0 { continue; }
                let m = mmap(core::ptr::null_mut(), size, 1, MAP_SHARED, fd, 0);
                if m as isize == -1 { return fail(op, b"mmap", size as u64, 0); }
                for i in 0..size { if *m.add(i) != *shadow.add(i) { munmap(m, size); return fail(op, b"mmap read mismatch at", i as u64, size as u64); } }
                munmap(m, size);
            }
            80..=91 => { // mmap write + msync
                if size == 0 { continue; }
                let m = mmap(core::ptr::null_mut(), size, PROT_RW, MAP_SHARED, fd, 0);
                if m as isize == -1 { return fail(op, b"mmap rw", size as u64, 0); }
                let len = 1 + rng.below(8192.min(size as u64)) as usize;
                let off = rng.below((size - len + 1) as u64) as usize;
                for i in 0..len { let v = (rng.next() >> 16) as u8; *m.add(off + i) = v; *shadow.add(off + i) = v; }
                let r = leandros_libc::syscall::syscall3(SYS_MSYNC, m as usize, size, 4);
                munmap(m, size);
                if r != 0 { return fail(op, b"msync", (-r) as u64, 0); }
            }
            92..=95 => { // fsync
                let r = leandros_libc::syscall::syscall1(SYS_FSYNC, fd as usize);
                if r != 0 { return fail(op, b"fsync", (-r) as u64, 0); }
            }
            _ => { // close + reopen
                close(fd);
                fd = open(name, O_RDWR, 0);
                if fd < 0 { return fail(op, b"reopen", 0, 0); }
            }
        }
        // The size is always what the shadow says.
        let end = lseek(fd, 0, 2);
        if end != size as i64 { return fail(op, b"size", end as u64, size as u64); }
    }
    // Final: whole-file compare after a reopen.
    close(fd);
    fd = open(name, O_RDONLY, 0);
    if fd < 0 { return fail(ops, b"final open", 0, 0); }
    let mut off = 0usize;
    while off < size {
        let n = read(fd, buf, 32768.min(size - off));
        if n <= 0 { return fail(ops, b"final read", n as u64, off as u64); }
        for i in 0..n as usize { if *buf.add(i) != *shadow.add(off + i) { return fail(ops, b"final mismatch at", (off + i) as u64, 0); } }
        off += n as usize;
    }
    close(fd);
    unlink(name);
    out(b"fsx: PASS ops="); out_dec(ops); out(b" size="); out_dec(size as u64); out(b"\n");
    0
}
