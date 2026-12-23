//! `f2fstest damage MNT`: MNT is a volume that f2fsdamagetest.py made and changed. `bad` and `far` have a wrong address in their
//! second block, `comp` is marked as compressed, `tail` and `inl` have 1000 bytes of inline data, `good` is an ordinary file. The files are
//! full of their first letter. The requests that meet damage fail, and the volume goes on.

use leandros_libc::*;
use leandros_libc::syscall::{syscall1, syscall2, syscall4};
use crate::churn::{out, out_dec, errno, path};

#[cfg(target_arch = "aarch64")] const NR_TRUNCATE: usize = 45;
#[cfg(not(target_arch = "aarch64"))] const NR_TRUNCATE: usize = 76;
#[cfg(target_arch = "aarch64")] const NR_PREAD: usize = 67;
#[cfg(not(target_arch = "aarch64"))] const NR_PREAD: usize = 17;
#[cfg(target_arch = "aarch64")] const NR_PWRITE: usize = 68;
#[cfg(not(target_arch = "aarch64"))] const NR_PWRITE: usize = 18;
#[cfg(target_arch = "aarch64")] const NR_FSYNC: usize = 82;
#[cfg(not(target_arch = "aarch64"))] const NR_FSYNC: usize = 74;
#[cfg(target_arch = "aarch64")] const NR_FALLOCATE: usize = 47;
#[cfg(not(target_arch = "aarch64"))] const NR_FALLOCATE: usize = 285;
const EIO: i64 = 5;
const EUCLEAN: i64 = 117;
const EOPNOTSUPP: i64 = 95;
const LEN: usize = 3 * 4096;

static mut BUF: [u8; 16384] = [0; 16384];

/// The raw system calls: -errno for an error.
unsafe fn fsync(fd: i32) -> i64 { syscall1(NR_FSYNC, fd as usize) as i64 }
unsafe fn trunc(p: *const u8, len: usize) -> i64 { syscall2(NR_TRUNCATE, p as usize, len) as i64 }
unsafe fn io(nr: usize, fd: i32, n: usize, at: usize) -> i64 { syscall4(nr, fd as usize, core::ptr::addr_of_mut!(BUF) as usize, n, at) as i64 }
fn damaged(r: i64) -> bool { r == -EIO || r == -EUCLEAN }

pub unsafe fn damage(dir: &[u8]) -> i32 {
    let mut fails = 0u64;
    let mut check = |name: &[u8], ok: bool, got: i64| {
        out(if ok { b"DAMAGE PASS " } else { b"DAMAGE FAIL " });
        out(name);
        if !ok { fails += 1; out(b" got "); if got < 0 { out(b"-"); } out_dec(got.unsigned_abs()); }
        out(b"\n");
    };
    let file = |name: &[u8]| { let mut p = [0u8; 256]; path(&mut p, dir, name, None); p };
    let buf = core::ptr::addr_of_mut!(BUF) as *mut u8;
    let all = |from: usize, to: usize, c: u8| (from..to).all(|i| *buf.add(i) == c);

    for name in [&b"bad"[..], b"far"] {
        let p = file(name);
        let fd = open(p.as_ptr(), O_RDWR, 0);
        check(b"a file with a wrong address opens", fd >= 0, -(errno() as i64));
        if fd < 0 { continue; }
        let r = io(NR_PREAD, fd, 4096, 4096);
        check(b"its block cannot be read", r == -EUCLEAN, r);
        core::ptr::write_bytes(buf, b'w', 100);
        let r = io(NR_PWRITE, fd, 100, 4096 + 50);
        let r = if r < 0 { r } else { let s = fsync(fd); if s < 0 { s } else { r } };
        check(b"nor written", damaged(r), r);
        close(fd);
    }

    let p = file(b"comp");
    for (how, name) in [(O_RDONLY, &b"a compressed file is not opened to read"[..]), (O_RDWR, b"nor to write")] {
        let fd = open(p.as_ptr(), how, 0);
        let e = if fd >= 0 { close(fd); 0 } else { -(errno() as i64) };
        check(name, e == -EOPNOTSUPP, e);
    }
    let r = trunc(p.as_ptr(), 0);
    check(b"nor cut", r == -EOPNOTSUPP, r);
    let r = unlink(p.as_ptr()) as i64;
    check(b"but removed", r == 0, r);

    let p = file(b"tail");
    let (a, b) = (trunc(p.as_ptr(), 100), trunc(p.as_ptr(), 1000));
    check(b"inline data is cut and grows", a == 0 && b == 0, a.min(b));
    let fd = open(p.as_ptr(), O_RDONLY, 0);
    let r = io(NR_PREAD, fd, 2000, 0);
    check(b"with zeros behind the cut", r == 1000 && all(0, 100, b't') && all(100, 1000, 0), r);
    let g = trunc(p.as_ptr(), 9000);
    let r = io(NR_PREAD, fd, 16384, 0);
    check(b"and out of the inode", g == 0 && r == 9000 && all(0, 100, b't') && all(100, 9000, 0), r);
    close(fd);

    // Ranges of a file whose data is in its inode: the data moves out of it first.
    let p = file(b"inl");
    let fd = open(p.as_ptr(), O_RDWR, 0);
    let range = |mode: usize, at: usize, n: usize| syscall4(NR_FALLOCATE, fd as usize, mode, at, n) as i64;
    let r = range(0x02 | 0x01, 100, 200);
    let g = io(NR_PREAD, fd, 2000, 0);
    check(b"a hole in inline data", r == 0 && g == 1000 && all(0, 100, b'i') && all(100, 300, 0) && all(300, 1000, b'i'), r.min(g));
    let r = range(0x10, 900, 700);
    let g = io(NR_PREAD, fd, 2000, 0);
    check(b"zeros over its end", r == 0 && g == 1600 && all(300, 900, b'i') && all(900, 1600, 0), r.min(g));
    let r = range(0, 1000, 11000);
    let s = fsync(fd);
    let g = io(NR_PREAD, fd, 16384, 0);
    check(b"space behind it", r == 0 && s == 0 && g == 12000 && all(0, 100, b'i') && all(300, 900, b'i') && all(900, 12000, 0), r.min(s).min(g));
    let r = range(0x02 | 0x01, 0, 12000);
    let g = io(NR_PREAD, fd, 16384, 0);
    check(b"and all of it a hole", r == 0 && g == 12000 && all(0, 12000, 0), r.min(g));
    close(fd);

    let p = file(b"good");
    let fd = open(p.as_ptr(), O_RDONLY, 0);
    let r = io(NR_PREAD, fd, 16384, 0);
    check(b"another file is whole", r == LEN as i64 && all(0, LEN, b'g'), r);
    close(fd);
    let p = file(b"new");
    let fd = open(p.as_ptr(), O_RDWR | O_CREAT, 0o644);
    core::ptr::write_bytes(buf, b'n', 5000);
    let r = io(NR_PWRITE, fd, 5000, 0);
    let s = if fd >= 0 { fsync(fd) } else { -1 };
    check(b"the volume can still be written", r == 5000 && s == 0, r.min(s));
    close(fd);
    out(if fails == 0 { b"DAMAGE all PASS\n" } else { b"DAMAGE all FAIL\n" });
    (fails != 0) as i32
}
