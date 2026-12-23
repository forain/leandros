//! `f2fstest rerr{fill,ops,data,recs,mount,check} DIR ...`: what f2fs does when a block cannot be read. The failures come
//! from /proc/sys/vm/failnth (boot with mm.failinj=1), the volume must be mounted below /mnt/, and the last one mounted.
//!
//! `rerrfill DIR`: the files the next two work on (the host makes them with Linux on a volume with inode checksums).
//! `rerrops DIR DEV f2fsicsum|f2fsmeta`: every change of a file or a name, with nothing cached and all reads of that kind
//!   failing from the N-th on, for N = 1, 2, ... until the change gets through. Until then it must say EIO and leave the
//!   file as it was. After a wrong inode checksum the volume goes on; after a failed read it writes nothing until it is
//!   unmounted and mounted again, and then it must work.
//! `rerrdata DIR`: a file with an unreadable data block: EIO for that read and that write, the volume stays writable.
//! `rerrrecs DIR`: files in a checkpoint, then files that only an fsync made durable. The host kills the machine.
//! `rerrmount DIR DEV f2fsmeta|f2fshome all|home|count|linux`: mount(2) with exactly the N-th read (or write of the journal replay)
//!   failing. It must succeed, read-write or, when it lost a block it needs, read-only; then a change is EROFS and so is
//!   `remount,rw`. The volume keeps everything: `all` (first with `-o ro`, which may write nothing, then read-write from the last
//!   read to the first) and `home` find every file of `rerrrecs` at the end, `count` (a volume Linux made, or one without the mark
//!   in its checkpoint: the mount counts reservations in all its nodes) those of `rerrops`. `linux`: the volume Linux left after a
//!   crash. Read-only mounts show the files of its last checkpoint and cannot be remounted read-write; the first writable mount
//!   has the fsynced files as well.
//! `rerrcheck DIR`: the files of `rerrrecs` are there.

use leandros_libc::*;
use leandros_libc::syscall::{syscall2, syscall4, syscall5};
use crate::churn::{out, out_dec};

#[cfg(target_arch = "aarch64")]
mod nr {
    pub const PREAD: usize = 67; pub const PWRITE: usize = 68; pub const FTRUNCATE: usize = 46; pub const FALLOCATE: usize = 47;
    pub const FSETXATTR: usize = 7; pub const LINKAT: usize = 37; pub const SYNCFS: usize = 267; pub const FSYNC: usize = 82;
}
#[cfg(target_arch = "x86_64")]
mod nr {
    pub const PREAD: usize = 17; pub const PWRITE: usize = 18; pub const FTRUNCATE: usize = 77; pub const FALLOCATE: usize = 285;
    pub const FSETXATTR: usize = 190; pub const LINKAT: usize = 265; pub const SYNCFS: usize = 306; pub const FSYNC: usize = 74;
}

const EIO: isize = -5;
const AT_FDCWD: usize = -100isize as usize;
/// Three blocks and a part.
const LEN: usize = 3 * 4096 + 2000;
const OPS: usize = 14;
const NAMES: [&[u8]; OPS] = [b"write", b"partwrite", b"append", b"shrink", b"grow", b"fallocate", b"punch", b"chmod", b"setxattr",
                             b"unlink", b"unlinkopen", b"renameover", b"link", b"create"];
/// Reads one change may need at most (a cold path, node and table blocks).
const MAX_N: usize = 60;
const RECS: usize = 12;

struct P([u8; 256]);
impl P {
    /// `DIR/<c><ii>` as a C string.
    fn new(dir: &[u8], c: u8, i: usize) -> P {
        let mut b = [0u8; 256];
        let n = dir.len();
        b[..n].copy_from_slice(dir);
        b[n] = b'/'; b[n + 1] = c; b[n + 2] = b'0' + (i / 10) as u8; b[n + 3] = b'0' + (i % 10) as u8;
        P(b)
    }
    /// `DIR/<c><ii>/new`.
    fn under(dir: &[u8], c: u8, i: usize) -> P {
        let mut p = P::new(dir, c, i);
        p.0[dir.len() + 4..dir.len() + 8].copy_from_slice(b"/new");
        p
    }
    fn c(&self) -> *const u8 { self.0.as_ptr() }
}

fn byte(i: usize) -> u8 { (i * 7 + 1) as u8 }

unsafe fn say(b: &[&[u8]]) { for s in b { out(s); } }

unsafe fn put(file: &[u8], s: &[u8]) -> bool {
    let fd = open(file.as_ptr(), O_WRONLY, 0);
    if fd < 0 { return false; }
    let r = write(fd, s.as_ptr(), s.len());
    close(fd);
    r == s.len() as _
}

/// Arm "every `site` failure from the N-th on" (`n` 0: disarm).
unsafe fn arm(n: usize, site: &[u8]) -> bool { arm_how(n, site, true) }
/// The same, or only the N-th.
unsafe fn arm_how(n: usize, site: &[u8], on: bool) -> bool {
    let mut b = [0u8; 48];
    let mut l = 0;
    if n >= 100 { b[l] = b'0' + (n / 100) as u8; l += 1; }
    if n >= 10 { b[l] = b'0' + (n / 10 % 10) as u8; l += 1; }
    b[l] = b'0' + (n % 10) as u8; l += 1;
    if n != 0 {
        if on { b[l] = b'+'; l += 1; }
        b[l] = b' '; l += 1;
        b[l..l + site.len()].copy_from_slice(site);
        l += site.len();
    }
    put(b"/proc/sys/vm/failnth\0", &b[..l])
}

/// The failures fired so far, all sites (every number of failnth but the first).
unsafe fn fired() -> u64 {
    let fd = open(b"/proc/sys/vm/failnth\0".as_ptr(), O_RDONLY, 0);
    if fd < 0 { return 0; }
    let mut b = [0u8; 512];
    let n = read(fd, b.as_mut_ptr(), b.len()).max(0) as usize;
    close(fd);
    b[..n].split(|c| !c.is_ascii_digit()).filter(|t| !t.is_empty()).skip(1)
        .map(|t| t.iter().fold(0u64, |v, c| v * 10 + (c - b'0') as u64)).sum()
}

unsafe fn syncfs(dir: &[u8]) -> isize {
    let mut p = [0u8; 256];
    p[..dir.len()].copy_from_slice(dir);
    let fd = open(p.as_ptr(), O_RDONLY, 0);
    if fd < 0 { return -9; }
    let r = syscall2(nr::SYNCFS, fd as usize, 0);
    close(fd);
    r
}

/// Nothing of the volume cached: file pages now, f2fs's clean blocks at its next request.
unsafe fn cold() -> bool {
    let ok = put(b"/proc/sys/vm/drop_caches\0", b"1");
    let fd = open(b"/proc/f2fsdropcache\0".as_ptr(), O_RDONLY, 0);
    if fd < 0 { return false; }
    close(fd);
    ok
}

unsafe fn make(p: &P, i: usize) -> bool {
    let fd = open(p.c(), O_CREAT | O_RDWR | O_TRUNC, 0o644);
    if fd < 0 { return false; }
    let d = [byte(i); LEN];
    let ok = write(fd, d.as_ptr(), LEN) == LEN as _;
    close(fd);
    ok
}

/// Has the file exactly the bytes `make` gave it?
unsafe fn same(p: &P, i: usize) -> bool {
    let fd = open(p.c(), O_RDONLY, 0);
    if fd < 0 { return false; }
    let mut d = [0u8; LEN + 1];
    let mut n = 0;
    loop {
        let r = read(fd, d.as_mut_ptr().add(n), d.len() - n);
        if r <= 0 || n + r as usize == d.len() { n += r.max(0) as usize; break; }
        n += r as usize;
    }
    close(fd);
    n == LEN && d[..LEN].iter().all(|&b| b == byte(i))
}

pub unsafe fn fill(dir: &[u8]) -> i32 {
    if dir.len() > 200 { return 2; }
    for i in 0..OPS {
        if !make(&P::new(dir, b'c', i), i) || mkdir(P::new(dir, b'd', i).c(), 0o755) != 0 { say(&[b"RERR fill FAIL\n"]); return 1; }
    }
    if !make(&P::new(dir, b'o', 0), 50) { say(&[b"RERR fill FAIL\n"]); return 1; }
    say(&[if syncfs(dir) == 0 { b"RERR fill PASS\n" } else { b"RERR fill FAIL\n" }]);
    0
}

/// Change `op` on its own file (`fd`: open on it, or -1). 0 or a negative errno.
unsafe fn change(dir: &[u8], op: usize, fd: i32) -> isize {
    let f = P::new(dir, b'c', op);
    let new = P::new(dir, b'n', op);
    let d = [0x5au8; 4096];
    let e = |r: i32| if r == 0 { 0 } else { -(get_errno() as isize) };
    let w = |r: isize, n: isize| if r == n { 0 } else if r < 0 { r } else { -1000 };
    let fdu = fd as usize;
    match op {
        0 => w(syscall4(nr::PWRITE, fdu, d.as_ptr() as usize, 4096, 4096), 4096),
        1 => w(syscall4(nr::PWRITE, fdu, d.as_ptr() as usize, 100, 5000), 100),
        2 => w(syscall4(nr::PWRITE, fdu, d.as_ptr() as usize, 4096, LEN), 4096),
        3 => syscall2(nr::FTRUNCATE, fdu, 5000),
        4 => syscall2(nr::FTRUNCATE, fdu, 50_000),
        5 => syscall4(nr::FALLOCATE, fdu, 0, 0, 100_000),
        6 => syscall4(nr::FALLOCATE, fdu, 3, 4096, 4096),
        7 => e(fchmod(fd, 0o600)),
        8 => syscall5(nr::FSETXATTR, fdu, b"user.rerr\0".as_ptr() as usize, b"v".as_ptr() as usize, 1, 0),
        9 | 10 => e(unlink(f.c())),
        11 => e(rename(P::new(dir, b'o', 0).c(), f.c())),
        12 => syscall5(nr::LINKAT, AT_FDCWD, f.c() as usize, AT_FDCWD, new.c() as usize, 0),
        _ => {
            let n = open(P::under(dir, b'd', op).c(), O_CREAT | O_WRONLY, 0o644);
            if n < 0 { return -(get_errno() as isize); }
            close(n);
            0
        }
    }
}

unsafe fn remount(dir: &[u8], dev: &[u8]) -> bool {
    let (mut d, mut v) = ([0u8; 256], [0u8; 64]);
    d[..dir.len()].copy_from_slice(dir);
    v[..dev.len()].copy_from_slice(dev);
    umount2(d.as_ptr(), 0) == 0 && mount(v.as_ptr(), d.as_ptr(), b"f2fs\0".as_ptr(), 0, core::ptr::null()) == 0
}

pub unsafe fn ops(dir: &[u8], dev: &[u8], site: &[u8]) -> i32 {
    if dir.len() > 200 || dev.len() > 60 || site.len() > 30 { return 2; }
    let stops = site == b"f2fsmeta";
    let mut fails = 0;
    for op in 0..OPS {
        let f = P::new(dir, b'c', op);
        let old = P::new(dir, b'o', 0);
        let mut why: &[u8] = b"";
        let mut refused = 0u64;
        for n in 1..=MAX_N {
            if syncfs(dir) != 0 { why = b"syncfs before the change"; break; }
            let fd = if matches!(op, 9 | 11..) { -1 } else { open(f.c(), O_RDWR, 0) };
            if fd < 0 && !matches!(op, 9 | 11..) { why = b"open"; break; }
            if !cold() || !arm(n, site) { why = b"cannot arm"; break; }
            let before = fired();
            let r = change(dir, op, fd);
            let hit = fired() - before;
            arm(0, site);
            if r != 0 {
                if r != EIO { why = b"not EIO"; out(b"  errno "); out_dec(-r as u64); out(b"\n"); }
                else if hit == 0 { why = b"EIO without a failure"; }
                refused += 1;
                if stops && why.is_empty() {
                    // The volume writes nothing any more, but it still reads.
                    let x = P::new(dir, b'x', op);
                    let nfd = open(x.c(), O_CREAT | O_WRONLY, 0o644);
                    if nfd >= 0 { close(nfd); why = b"a file was created after the failed read"; }
                }
            }
            if fd >= 0 { close(fd); }
            if stops && hit != 0 && !remount(dir, dev) { why = b"umount and mount after the failure"; }
            if r == 0 { break; }
            if why.is_empty() && !same(&f, op) { why = b"the file changed although the change failed"; }
            if why.is_empty() && op == 11 && !same(&old, 50) { why = b"the other file changed although the rename failed"; }
            if !why.is_empty() { break; }
            if n == MAX_N { why = b"never got through"; }
        }
        arm(0, site);
        if why.is_empty() && refused == 0 { why = b"no failure hit it"; }
        // The volume must take changes now, and commit them.
        if why.is_empty() && (!make(&P::new(dir, b'k', op), 20 + op) || syncfs(dir) != 0 || !same(&P::new(dir, b'k', op), 20 + op)) {
            why = b"the volume does not work afterwards";
        }
        fails += !why.is_empty() as i32;
        say(&[b"RERR ", site, b" ", NAMES[op], if why.is_empty() { b" PASS" } else { b" FAIL " }, why, b" (refused "]);
        out_dec(refused); out(b")\n");
    }
    say(&[b"RERR ops ", if fails == 0 { b"PASS\n" } else { b"FAIL\n" }]);
    fails
}

pub unsafe fn data(dir: &[u8]) -> i32 {
    if dir.len() > 200 { return 2; }
    let (f, g) = (P::new(dir, b'z', 0), P::new(dir, b'z', 1));
    let mut why: &[u8] = b"";
    let site: &[u8] = b"f2fsdata";
    if !make(&f, 3) || syncfs(dir) != 0 { say(&[b"RERR data FAIL setup\n"]); return 1; }
    let fd = open(f.c(), O_RDWR, 0);
    let mut b = [0u8; 4096];
    let before = fired();
    if fd < 0 || !cold() || !arm(1, site) { why = b"cannot arm"; }
    if why.is_empty() {
        if syscall4(nr::PREAD, fd as usize, b.as_mut_ptr() as usize, 4096, 0) != EIO { why = b"the read is not EIO"; }
        else if syscall4(nr::PWRITE, fd as usize, b.as_ptr() as usize, 100, 5000) != EIO { why = b"the partial write is not EIO"; }
        else if syscall2(nr::FTRUNCATE, fd as usize, 5000) != EIO { why = b"the truncate into the block is not EIO"; }
        else if !make(&g, 4) || syncfs(dir) != 0 { why = b"the volume does not take another file"; }
    }
    let hit = fired() - before;
    arm(0, site);
    if fd >= 0 { close(fd); }
    if why.is_empty() && hit == 0 { why = b"no failure hit it"; }
    if why.is_empty() && !(cold() && same(&f, 3) && same(&g, 4)) { why = b"wrong content afterwards"; }
    if why.is_empty() && (!make(&f, 5) || syncfs(dir) != 0 || !same(&f, 5)) { why = b"the file cannot be written afterwards"; }
    say(&[b"RERR data ", if why.is_empty() { b"PASS" } else { b"FAIL " }, why, b"\n"]);
    !why.is_empty() as i32
}

pub unsafe fn recs(dir: &[u8]) -> i32 {
    if dir.len() > 200 { return 2; }
    let mut ok = true;
    for i in 0..RECS { ok &= make(&P::new(dir, b'g', i), i); }
    ok &= syncfs(dir) == 0;
    // A second checkpoint: the other pack holds a different state then.
    for i in 0..RECS { ok &= make(&P::new(dir, b'g', i), i + 1); }
    ok &= syncfs(dir) == 0;
    for i in 0..RECS {
        ok &= make(&P::new(dir, b'h', i), i + 2);
        let fd = open(P::new(dir, b'h', i).c(), O_RDWR, 0);
        ok &= fd >= 0 && syscall2(nr::FSYNC, fd as usize, 0) == 0;
        close(fd);
    }
    say(&[b"RERR recs ", if ok { b"PASS\n" } else { b"FAIL\n" }]);
    !ok as i32
}

pub unsafe fn check(dir: &[u8]) -> i32 {
    let mut bad = 0;
    for i in 0..RECS {
        bad += !same(&P::new(dir, b'g', i), i + 1) as u64 + !same(&P::new(dir, b'h', i), i + 2) as u64;
    }
    say(&[b"RERR check ", if bad == 0 { b"PASS" } else { b"FAIL" }, b" wrong files "]);
    out_dec(bad); out(b"\n");
    (bad != 0) as i32
}

/// What can be read of the file is its own: a file may be gone, short or unreadable, never have other bytes.
unsafe fn not_wrong(p: &P, i: usize) -> bool {
    let fd = open(p.c(), O_RDONLY, 0);
    if fd < 0 { return true; }
    let mut d = [0u8; 512];
    let mut ok = true;
    loop {
        let r = read(fd, d.as_mut_ptr(), d.len());
        if r <= 0 { break; }
        ok &= d[..r as usize].iter().all(|&b| b == byte(i));
    }
    close(fd);
    ok
}

/// One mount with the `n`-th `site` failing. Some((a failure hit it, it is writable)); it is unmounted again.
unsafe fn round(dir: &[u8], dev: &[u8], site: &[u8], n: usize, ro: bool, linux: bool, content: unsafe fn(&[u8], bool) -> bool) -> Option<(bool, bool)> {
    let (mut d, mut v) = ([0u8; 256], [0u8; 64]);
    d[..dir.len()].copy_from_slice(dir);
    v[..dev.len()].copy_from_slice(dev);
    let mnt = |flags: usize| if mount(v.as_ptr(), d.as_ptr(), b"f2fs\0".as_ptr(), flags as _, core::ptr::null()) == 0 { 0 } else { get_errno() };
    let mut why: &[u8] = b"";
    if !arm_how(n, site, false) { why = b"cannot arm"; }
    let before = fired();
    let e = mnt(ro as usize);
    let hit = fired() != before;
    arm(0, site);
    if e != 0 { why = b"not mounted"; }
    let mut rw = false;
    if why.is_empty() {
        let w = P::new(dir, b'w', 0);
        let fd = open(w.c(), O_CREAT | O_WRONLY, 0o644);
        rw = fd >= 0;
        if rw {
            close(fd);
            if unlink(w.c()) != 0 { why = b"unlink"; }
            if ro { why = b"a read-only mount takes a file"; }
        } else if get_errno() != 30 { why = b"create is not EROFS"; }
        else if !ro && !hit { why = b"read-only without a failure"; }
        else if (!ro || linux) && mnt(32) != 30 { why = b"remount,rw is not EROFS"; } // MS_REMOUNT
        // The failure was a single one: the mount that shows what is left finds everything.
        if why.is_empty() && !ro && !content(dir, rw) { why = b"wrong files"; }
        if why.is_empty() && ro && !(0..RECS).all(|i| not_wrong(&P::new(dir, b'g', i), i + 1) && not_wrong(&P::new(dir, b'h', i), i + 2)) { why = b"other data in a file"; }
        if umount2(d.as_ptr(), 0) != 0 { why = b"umount"; }
    }
    if why.is_empty() { return Some((hit, rw)); }
    say(&[b"RERR mount FAIL ", site, if ro { b" -o ro: " } else { b": " }, why, b" at failure "]);
    out_dec(n as u64); out(b" errno "); out_dec(e as u64); out(b"\n");
    None
}

unsafe fn recs_there(dir: &[u8], _rw: bool) -> bool { (0..RECS).all(|i| same(&P::new(dir, b'g', i), i + 1) && same(&P::new(dir, b'h', i), i + 2)) }
unsafe fn linux_there(dir: &[u8], rw: bool) -> bool { (0..RECS).all(|i| same(&P::new(dir, b'g', i), i + 1) && (!rw || same(&P::new(dir, b'h', i), i + 2))) }
unsafe fn ops_there(dir: &[u8], _rw: bool) -> bool { (0..OPS).all(|i| same(&P::new(dir, b'k', i), 20 + i)) }

pub unsafe fn mounts(dir: &[u8], dev: &[u8], site: &[u8], how: &[u8]) -> i32 {
    if dir.len() > 200 || dev.len() > 60 || site.len() > 30 { return 2; }
    let linux = how == b"linux";
    let content: unsafe fn(&[u8], bool) -> bool = match how { b"count" => ops_there, b"linux" => linux_there, _ => recs_there };
    let (mut hits, mut still, mut top) = (0u64, 0u64, 0usize); // mounts with a failure, those of them that were writable
    if how == b"all" || linux {
        for n in 1..=999 {
            let Some((hit, _)) = round(dir, dev, site, n, true, linux, content) else { return 1 };
            if !hit { break; }
            top = n;
        }
    }
    if how == b"all" {
        // The late reads first: a mount that is writable uses up what there is to recover.
        for n in (1..=top).rev() {
            let Some((hit, rw)) = round(dir, dev, site, n, false, linux, content) else { return 1 };
            hits += hit as u64; still += (hit && rw) as u64;
        }
    } else {
        // The first read is the superblock, which has a second copy: that mount is writable, and its checkpoint takes Linux's place.
        for n in (if linux { 2 } else { 1 })..=999 {
            let Some((hit, rw)) = round(dir, dev, site, n, false, linux, content) else { return 1 };
            if !hit { break; }
            hits += 1; still += rw as u64;
        }
        if linux {
            let Some((hit, rw)) = round(dir, dev, site, 1, false, linux, content) else { return 1 };
            hits += hit as u64; still += (hit && rw) as u64;
        }
    }
    // A failed write of the replay is never writable; a failed read of a node that is only counted always is.
    let ok = hits != 0 && match how { b"home" => still == 0, b"count" => still != 0 && still != hits, _ => still != hits };
    say(&[b"RERR mount ", if ok { b"PASS " } else { b"FAIL not the failures expected " }, site, b" (mounts with a failure "]);
    out_dec(hits); out(b", writable "); out_dec(still); out(b", -o ro "); out_dec(top as u64); out(b")\n");
    let Some((_, rw)) = round(dir, dev, site, 0, false, linux, content) else { return 1 };
    say(&[b"RERR check ", if ok && rw { b"PASS\n" } else { b"FAIL\n" }]);
    !(ok && rw) as i32
}
