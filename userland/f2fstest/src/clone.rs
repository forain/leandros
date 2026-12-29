//! `f2fstest clone DIR`: FICLONE, FICLONERANGE FIDEDUPERANGE and copy_file_range on a volume whose files can share blocks (XFS with
//! xfs.rw_reflink=1). Fails where they are EOPNOTSUPP. It leaves `clone_src`, `clone_dst`, `clone_part` and `clone_same` in DIR; what it prints of
//! the free space tells a clone from a copy. Run as root: the last part gives that up.

use leandros_libc::*;
use leandros_libc::syscall::{syscall3, syscall4, syscall6};
use crate::churn::{out, out_dec, path};

#[cfg(target_arch = "aarch64")]
pub(crate) mod nr { pub const PREAD: usize = 67; pub const PWRITE: usize = 68; pub const FSYNC: usize = 82; pub const FCHMOD: usize = 52; pub const FSTAT: usize = 80; pub const FSTATFS: usize = 44; pub const IOCTL: usize = 29; pub const CFR: usize = 285; pub const SETRESUID: usize = 147; pub const MODE_AT: usize = 16; }
#[cfg(target_arch = "x86_64")]
pub(crate) mod nr { pub const PREAD: usize = 17; pub const PWRITE: usize = 18; pub const FSYNC: usize = 74; pub const FCHMOD: usize = 91; pub const FSTAT: usize = 5; pub const FSTATFS: usize = 138; pub const IOCTL: usize = 16; pub const CFR: usize = 326; pub const SETRESUID: usize = 117; pub const MODE_AT: usize = 24; }
const FICLONE: usize = 0x4004_9409;
const FICLONERANGE: usize = 0x4020_940d;
const FIDEDUPERANGE: usize = 0xc018_9436;
const N: usize = 4096;
const BLOCKS: usize = 2048;
const LEN: u64 = (N * BLOCKS) as u64;

static mut BUF: [u8; N] = [0; N];

unsafe fn step(what: &[u8], got: isize, want: isize) -> bool {
    if got == want { return true; }
    out(b"FAIL clone "); out(what); out(b": ");
    if got < 0 { out(b"-"); }
    out_dec(got.unsigned_abs() as u64); out(b"\n");
    false
}
pub(crate) unsafe fn ficlone(d: i32, s: i32) -> isize { syscall3(nr::IOCTL, d as usize, FICLONE, s as usize) }
unsafe fn range(d: i32, s: i32, so: u64, len: u64, doff: u64) -> isize {
    let r = [s as i64 as u64, so, len, doff];
    syscall3(nr::IOCTL, d as usize, FICLONERANGE, r.as_ptr() as usize)
}
pub(crate) unsafe fn fsync(fd: i32) -> isize { syscall3(nr::FSYNC, fd as usize, 0, 0) }
unsafe fn free(fd: i32) -> u64 {
    let mut b = [0u64; 32];
    if syscall3(nr::FSTATFS, fd as usize, b.as_mut_ptr() as usize, 0) != 0 { return 0; }
    b[3]
}
unsafe fn stat_word(fd: i32, at: usize) -> u64 {
    let mut b = [0u64; 32];
    if syscall3(nr::FSTAT, fd as usize, b.as_mut_ptr() as usize, 0) != 0 { return u64::MAX; }
    b[at / 8] >> (at % 8 * 8)
}
unsafe fn mode(fd: i32) -> u32 { stat_word(fd, nr::MODE_AT) as u32 & 0o7777 }
pub(crate) unsafe fn size(fd: i32) -> u64 { stat_word(fd, 48) }
/// FIDEDUPERANGE of `len` bytes to one destination: what the ioctl says, and the status and the bytes of that destination.
unsafe fn dedupe(s: i32, so: u64, len: u64, d: i32, doff: u64) -> (isize, isize, u64) {
    // src_offset, src_length, dest_count and reserved; dest_fd, dest_offset, bytes_deduped, status and reserved
    let mut a = [so, len, 1, d as i64 as u64, doff, 0, 0];
    let r = syscall3(nr::IOCTL, s as usize, FIDEDUPERANGE, a.as_mut_ptr() as usize);
    (r, a[6] as u32 as i32 as isize, a[5])
}
/// Block `b` of the source: its number and `v` in every word.
unsafe fn put(fd: i32, b: usize, v: u32) -> isize {
    let p = (&raw mut BUF).cast::<u32>();
    for i in 0..N / 4 { *p.add(i) = v ^ b as u32; }
    syscall4(nr::PWRITE, fd as usize, p as usize, N, b * N)
}
unsafe fn has(fd: i32, at: usize, b: usize, v: u32) -> bool {
    let p = (&raw mut BUF).cast::<u32>();
    if syscall4(nr::PREAD, fd as usize, p as usize, N, at * N) != N as isize { return false; }
    (0..N / 4).all(|i| *p.add(i) == v ^ b as u32)
}
/// copy_file_range as programs call it: until it says 0. The bytes copied, or the error.
unsafe fn copy(s: i32, d: i32, so: u64, doff: u64, len: usize) -> isize {
    let (mut oi, mut oo, mut done) = (so as i64, doff as i64, 0usize);
    while done < len {
        let r = syscall6(nr::CFR, s as usize, &raw mut oi as usize, d as usize, &raw mut oo as usize, len - done, 0);
        if r < 0 { return r; }
        if r == 0 { break; }
        done += r as usize;
    }
    done as isize
}

pub unsafe fn clone(dir: &[u8]) -> i32 {
    let open_new = |name: &[u8]| { let mut p = [0u8; 256]; path(&mut p, dir, name, None); open(p.as_ptr(), O_RDWR | O_CREAT | O_TRUNC, 0o644) };
    let (s, d, e) = (open_new(b"clone_src"), open_new(b"clone_dst"), open_new(b"clone_part"));
    if s < 0 || d < 0 || e < 0 { out(b"FAIL clone: open\n"); return 1; }
    const V: u32 = 0x5a00_0000;
    let mut ok = true;
    for b in 0..BLOCKS { ok = ok && step(b"write", put(s, b, V), N as isize); }
    ok = ok && step(b"fsync", fsync(s), 0);
    let f0 = free(s);
    ok = ok && step(b"FICLONE", ficlone(d, s), 0) && step(b"fsync", fsync(d), 0);
    let took = f0.saturating_sub(free(s));
    ok = ok && step(b"size of the clone", size(d) as isize, LEN as isize) && step(b"blocks the clone took", (took > 64) as isize, 0);
    for b in 0..BLOCKS { ok = ok && step(b"block of the clone", has(d, b, b, V) as isize, 1); }
    // a write to one is not in the other
    ok = ok && step(b"write to the clone", put(d, 7, 1), N as isize) && step(b"write to the source", put(s, 9, 2), N as isize);
    ok = ok && step(b"fsync", fsync(d), 0) && step(b"fsync", fsync(s), 0);
    ok = ok && step(b"source after a write to the clone", has(s, 7, 7, V) as isize, 1) && step(b"clone after a write to the source", has(d, 9, 9, V) as isize, 1);
    // a part, to another place
    ok = ok && step(b"FICLONERANGE", range(e, s, 16 * N as u64, 8 * N as u64, 4 * N as u64), 0) && step(b"its size", size(e) as isize, 12 * N as isize);
    ok = ok && step(b"its first block", has(e, 4, 16, V) as isize, 1) && step(b"its last block", has(e, 11, 23, V) as isize, 1);
    // what is refused
    let n = N as u64;
    ok = ok && step(b"offset inside a block", range(e, s, 1, n, 0), -22) && step(b"length inside a block", range(e, s, 0, 100, 0), -22);
    ok = ok && step(b"past the end of the source", range(e, s, LEN - n, 2 * n, 0), -22) && step(b"overlap", range(s, s, 0, 2 * n, n), -22);
    ok = ok && step(b"offset past i64", range(e, s, 0, n, 1 << 63), -22) && step(b"no such descriptor", ficlone(e, 999), -9);
    ok = ok && step(b"bad pointer", syscall3(nr::IOCTL, e as usize, FICLONERANGE, 8), -14);
    ok = ok && step(b"nothing at the end of the source", range(e, s, LEN, 0, 0), 0);
    // descriptors that do not fit
    let mut p = [0u8; 256];
    path(&mut p, dir, b"clone_part", None);
    let ro = open(p.as_ptr(), O_RDONLY, 0);
    let there = open(b"/tmp/f2fstest-clone\0".as_ptr(), O_RDWR | O_CREAT | O_TRUNC, 0o600);
    path(&mut p, dir, b"", None);
    let folder = open(p.as_ptr(), O_RDONLY, 0);
    ok = ok && step(b"open", (ro < 0 || there < 0 || folder < 0) as isize, 0) && step(b"read-only destination", ficlone(ro, s), -9);
    ok = ok && step(b"directory as the source", ficlone(e, folder), -21) && step(b"another file system", ficlone(there, s), -18);
    close(ro); close(there); close(folder);
    unlink(b"/tmp/f2fstest-clone\0".as_ptr());
    // lengths that are no whole blocks: all of the bytes, never an early 0
    ok = ok && step(b"copy of 100 bytes", copy(s, e, 0, 0, 100), 100) && step(b"copy of 4196 bytes", copy(s, e, 0, 0, 4196), 4196);
    ok = ok && step(b"copy from inside a block", copy(s, e, 10, 0, 5000), 5000);
    ok = ok && step(b"copy of 4196 bytes", copy(s, e, 0, 0, 4196), 4196) && step(b"its first block", has(e, 0, 0, V) as isize, 1);
    let f1 = free(s);
    ok = ok && step(b"copy_file_range of it all", copy(s, e, 0, 0, LEN as usize), LEN as isize) && step(b"fsync", fsync(e), 0);
    let took2 = f1.saturating_sub(free(s));
    ok = ok && step(b"blocks that copy took", (took2 > 64) as isize, 0) && step(b"its last block", has(e, BLOCKS - 1, BLOCKS - 1, V) as isize, 1);
    // FIDEDUPERANGE: equal bytes on blocks of their own come to be on the same ones, others stay as they are
    let g = open_new(b"clone_same");
    ok = ok && step(b"open", (g < 0) as isize, 0);
    for b in 0..BLOCKS { ok = ok && step(b"write", put(g, b, V), N as isize); }
    ok = ok && step(b"fsync", fsync(g), 0);
    let f2 = free(s);
    let half = LEN / 2;
    let r = dedupe(e, half, half, g, half);
    ok = ok && step(b"dedupe", r.0, 0) && step(b"its status", r.1, 0) && step(b"its bytes", r.2 as isize, half as isize) && step(b"fsync", fsync(g), 0);
    let back = free(s).saturating_sub(f2);
    ok = ok && step(b"the space came back", (back > BLOCKS as u64 / 2 - 64) as isize, 1);
    for b in 0..BLOCKS { ok = ok && step(b"block after the dedupe", has(g, b, b, V) as isize, 1); }
    ok = ok && step(b"write", put(g, 1, 3), N as isize);
    let r = dedupe(e, 0, 4 * n, g, 0);
    ok = ok && step(b"dedupe of other bytes", r.0, 0) && step(b"its status", r.1, 1) && step(b"block after it", has(g, 1, 1, 3) as isize, 1);
    let there = open(b"/tmp/f2fstest-clone\0".as_ptr(), O_RDWR | O_CREAT | O_TRUNC, 0o600);
    ok = ok && step(b"dedupe to no descriptor", dedupe(e, 0, n, 999, 0).1, -9) && step(b"dedupe to another file system", dedupe(e, 0, n, there, 0).1, -18);
    ok = ok && step(b"dedupe from inside a block", dedupe(e, 1, n, g, 0).1, -22) && step(b"dedupe past the end", dedupe(e, LEN, n, g, 0).0, -22);
    close(there);
    unlink(b"/tmp/f2fstest-clone\0".as_ptr());
    let mut many = [0u64; 512];
    (many[1], many[2]) = (n, 200);
    ok = ok && step(b"dedupe to 200 files", syscall3(nr::IOCTL, e as usize, FIDEDUPERANGE, many.as_mut_ptr() as usize), -12);
    (many[2], many[3], many[4]) = (1 | 1 << 32, g as u64, 0);
    ok = ok && step(b"dedupe with a reserved word", syscall3(nr::IOCTL, e as usize, FIDEDUPERANGE, many.as_mut_ptr() as usize), -22);
    path(&mut p, dir, b"clone_same", None);
    let gro = open(p.as_ptr(), O_RDONLY, 0);
    ok = ok && step(b"root dedupes to a read-only descriptor", dedupe(e, 8 * n, n, gro, 8 * n).1, 0);
    // the set-ID bit goes with a clone by somebody else, and stays when the clone is refused
    ok = ok && step(b"fchmod", syscall3(nr::FCHMOD, e as usize, 0o4755, 0), 0) && step(b"setresuid", syscall3(nr::SETRESUID, 1000, 1000, 1000), 0);
    ok = ok && step(b"refused clone", range(e, s, 1, n, 0), -22) && step(b"set-ID bit after it", mode(e) as isize, 0o4755);
    ok = ok && step(b"clone", range(e, s, 0, n, 0), 0) && step(b"set-ID bit after it", mode(e) as isize, 0o755);
    // (by now with another user ID)
    ok = ok && step(b"dedupe to a read-only descriptor of somebody else's file", dedupe(e, 10 * n, n, gro, 10 * n).1, -1);
    ok = ok && step(b"dedupe to a writable one", dedupe(e, 10 * n, n, g, 10 * n).1, 0);
    close(s); close(d); close(e); close(g); close(gro);
    if ok { out(b"clone: took "); out_dec(took); out(b" and "); out_dec(took2); out(b" blocks for 2048 each\nPASS clone\n"); }
    !ok as i32
}
