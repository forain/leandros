//! `f2fstest lxbench DIR ROUND DISK [prep MIB | read]`: the same work on two volumes, to compare the two forms of the checkpoint
//! (`f2fslxmeasure.py`). `DISK` is the name in /proc/diskstats. The work depends only on ROUND.
//!
//! One line per phase: `LXB <phase> ops=<n> us=<t> writes=<requests> blocks=<4 KiB written> flushes=<n>`, at the end `LXB done`.
//!
//! small     new files of 4 KiB, each with fsync
//! replace   write a new file, fsync, rename over the old one, fsync of the directory
//! db        like sqlite with a rollback journal: journal, fsync, 3 pages of a 32 MiB file in place, fsync, journal deleted
//! seq       one file of 128 MiB, then fsync
//! untar     60 directories with 50 files of 1 to 16 KiB, then syncfs
//! checkout  every third file of the tree replaced by rename, every tenth deleted, then syncfs
//! cp1       one file made, then syncfs: the smallest checkpoint
//! cp200     4 KiB appended to 200 files, then syncfs
//! stall     the same 10 times in a child, while this process changes the mode of one file again and again: `us` is the longest it waited
//! rmtree    the tree of the round before the last one deleted, then syncfs
//! prep      files of 100 KiB up to MIB: the volume is not empty
//! read      (after a new mount) the large file, then every file of the newest tree
use leandros_libc::syscall::{syscall1, syscall2};
use leandros_libc::*;
use crate::churn::{out, out_dec, Rng};

#[cfg(target_arch = "aarch64")]
const NR: (usize, usize, usize) = (82, 267, 113);
#[cfg(target_arch = "x86_64")]
const NR: (usize, usize, usize) = (74, 306, 228);

const MB: usize = 1 << 20;
const DIRS: u64 = 60;
const FILES: u64 = 50;
static mut BUF: [u8; MB] = [0x5A; MB];

struct Bench<'a> { dir: &'a [u8], disk: &'a [u8], p: [u8; 256], q: [u8; 256], t0: u64, s0: [u64; 3] }

unsafe fn now_us() -> u64 {
    let mut ts = [0i64; 2];
    syscall2(NR.2, 1, ts.as_mut_ptr() as usize);
    ts[0] as u64 * 1_000_000 + ts[1] as u64 / 1000
}

/// DIR followed by `parts`, a number after each name.
fn name<'p>(p: &'p mut [u8; 256], dir: &[u8], parts: &[(&[u8], u64)]) -> *const u8 {
    let mut k = 0;
    let mut put = |c: u8| { if k < 255 { p[k] = c; k += 1; } };
    for &c in dir { put(c); }
    for &(s, mut v) in parts {
        put(b'/');
        for &c in s { put(c); }
        let mut d = [0u8; 20];
        let mut i = d.len();
        loop { i -= 1; d[i] = b'0' + (v % 10) as u8; v /= 10; if v == 0 { break; } }
        for &c in &d[i..] { put(c); }
    }
    p[k] = 0;
    p.as_ptr()
}

impl Bench<'_> {
    /// Requests, 512-byte sectors and flushes written so far.
    unsafe fn stat(&self) -> [u64; 3] {
        static mut S: [u8; 8192] = [0; 8192];
        let fd = open(b"/proc/diskstats\0".as_ptr(), O_RDONLY, 0);
        if fd < 0 { return [0; 3]; }
        let mut n = 0;
        loop {
            let r = read(fd, (&raw mut S).cast::<u8>().add(n), 8192 - n);
            if r <= 0 { break; }
            n += r as usize;
        }
        close(fd);
        let s = core::slice::from_raw_parts((&raw const S).cast::<u8>(), n);
        for l in s.split(|&c| c == b'\n') {
            let mut f = l.split(|&c| c == b' ').filter(|w| !w.is_empty());
            if f.nth(2) != Some(self.disk) { continue; }
            let mut v = [0u64; 20];
            for (k, w) in f.take(20).enumerate() { v[k] = w.iter().filter(|c| c.is_ascii_digit()).fold(0, |a, &c| a * 10 + (c - b'0') as u64); }
            return [v[4], v[6], v[15]];
        }
        [0; 3]
    }
    unsafe fn start(&mut self) { self.s0 = self.stat(); self.t0 = now_us(); }
    unsafe fn done(&self, phase: &[u8], ops: u64) {
        let (t, s) = (now_us() - self.t0, self.stat());
        out(b"LXB "); out(phase);
        for (n, v) in [(&b" ops="[..], ops), (b" us=", t), (b" writes=", s[0] - self.s0[0]), (b" blocks=", (s[1] - self.s0[1]) / 8), (b" flushes=", s[2] - self.s0[2])] { out(n); out_dec(v); }
        out(b"\n");
    }
    unsafe fn put(&mut self, parts: &[(&[u8], u64)], flags: i32, len: usize, sync: bool) -> bool {
        let fd = open(name(&mut self.p, self.dir, parts), O_CREAT | O_WRONLY | flags, 0o644);
        if fd < 0 { return false; }
        let mut left = len;
        while left > 0 {
            let n = left.min(MB);
            if write(fd, (&raw const BUF).cast::<u8>(), n) != n as isize { close(fd); return false; }
            left -= n;
        }
        let ok = !sync || syscall1(NR.0, fd as usize) == 0;
        close(fd);
        ok
    }
    unsafe fn on_dir(&mut self, nr: usize) -> bool {
        let fd = open(name(&mut self.p, self.dir, &[]), O_RDONLY, 0);
        let ok = fd >= 0 && syscall1(nr, fd as usize) == 0;
        close(fd);
        ok
    }
    unsafe fn mv(&mut self, a: &[(&[u8], u64)], b: &[(&[u8], u64)]) -> bool {
        rename(name(&mut self.p, self.dir, a), name(&mut self.q, self.dir, b)) == 0
    }
    unsafe fn rm(&mut self, a: &[(&[u8], u64)]) -> bool { unlink(name(&mut self.p, self.dir, a)) == 0 }

    unsafe fn work(&mut self, r: u64) -> Result<(), &'static [u8]> {
        macro_rules! t { ($e:expr, $w:expr) => { if !$e { return Err($w); } } }
        let mut rng = Rng(r.wrapping_mul(0x9E37_79B9).wrapping_add(7));
        let sync = NR.1;

        self.start();
        for i in 0..300 { t!(self.put(&[(b"s", i)], O_TRUNC, 4096, true), b"small"); }
        self.done(b"small", 300);

        self.start();
        for i in 0..100 {
            t!(self.put(&[(b"tmp", 0)], O_TRUNC, 4096, true), b"replace: write");
            t!(self.mv(&[(b"tmp", 0)], &[(b"r", i % 5)]) && self.on_dir(NR.0), b"replace: rename");
        }
        self.done(b"replace", 100);

        if r == 0 { t!(self.put(&[(b"db", 0)], O_TRUNC, 32 * MB, true), b"db: make"); }
        let fd = open(name(&mut self.p, self.dir, &[(b"db", 0)]), O_RDWR, 0);
        t!(fd >= 0, b"db: open");
        self.start();
        for _ in 0..200 {
            t!(self.put(&[(b"journal", 0)], O_TRUNC, 3 * 4096 + 512, true), b"db: journal");
            for _ in 0..3 {
                t!(lseek(fd, (rng.below(8192) * 4096) as i64, SEEK_SET) >= 0 && write(fd, (&raw const BUF).cast::<u8>(), 4096) == 4096, b"db: page");
            }
            t!(syscall1(NR.0, fd as usize) == 0 && self.rm(&[(b"journal", 0)]), b"db: commit");
        }
        self.done(b"db", 200);
        close(fd);

        self.start();
        t!(self.put(&[(b"seq", 0)], O_TRUNC, 128 * MB, true), b"seq");
        self.done(b"seq", 128);

        self.start();
        t!(mkdir(name(&mut self.p, self.dir, &[(b"t", r)]), 0o755) == 0, b"untar: mkdir");
        for d in 0..DIRS {
            t!(mkdir(name(&mut self.p, self.dir, &[(b"t", r), (b"d", d)]), 0o755) == 0, b"untar: mkdir");
            for f in 0..FILES { t!(self.put(&[(b"t", r), (b"d", d), (b"f", f)], 0, 1024 * (1 + rng.below(16) as usize), false), b"untar"); }
        }
        t!(self.on_dir(sync), b"untar: syncfs");
        self.done(b"untar", DIRS * FILES);

        self.start();
        for k in 0..DIRS * FILES {
            let (d, f) = (k / FILES, k % FILES);
            if k % 10 == 9 { t!(self.rm(&[(b"t", r), (b"d", d), (b"f", f)]), b"checkout: delete"); }
            else if k % 3 == 0 {
                t!(self.put(&[(b"t", r), (b"new", 0)], 0, 1024 * (1 + rng.below(16) as usize), false), b"checkout: write");
                t!(self.mv(&[(b"t", r), (b"new", 0)], &[(b"t", r), (b"d", d), (b"f", f)]), b"checkout: rename");
            }
        }
        t!(self.on_dir(sync), b"checkout: syncfs");
        self.done(b"checkout", DIRS * FILES);

        self.start();
        for i in 0..40 { t!(self.put(&[(b"c", i)], O_TRUNC, 0, false) && self.on_dir(sync), b"cp1"); }
        self.done(b"cp1", 40);

        self.start();
        for _ in 0..5 {
            for i in 0..200 { t!(self.put(&[(b"s", i)], O_APPEND, 4096, false), b"cp200"); }
            t!(self.on_dir(sync), b"cp200: syncfs");
        }
        self.done(b"cp200", 5);

        self.start();
        let child = fork();
        t!(child >= 0, b"stall: fork");
        if child == 0 {
            for _ in 0..10 {
                for i in 0..200 { if !self.put(&[(b"s", i)], O_APPEND, 4096, false) { exit(1); } }
                if !self.on_dir(sync) { exit(1); }
            }
            exit(0);
        }
        let (mut n, mut worst, mut st) = (0u64, 0u64, 0i32);
        loop {
            let t = now_us();
            let ok = chmod(name(&mut self.p, self.dir, &[(b"r", 0)]), 0o600 + (n % 2) as u32 * 0o44) == 0;
            worst = worst.max(now_us() - t);
            n += 1;
            let e = wait4(child, &mut st, 1 /* WNOHANG */, core::ptr::null_mut());
            t!(ok && (e == 0 || e == child && st == 0), b"stall");
            if e == child { break; }
        }
        self.t0 = now_us() - worst;
        self.done(b"stall", n);

        if r >= 2 {
            self.start();
            for k in (0..DIRS * FILES).filter(|k| k % 10 != 9) { t!(self.rm(&[(b"t", r - 2), (b"d", k / FILES), (b"f", k % FILES)]), b"rmtree"); }
            for d in 0..DIRS { t!(rmdir(name(&mut self.p, self.dir, &[(b"t", r - 2), (b"d", d)])) == 0, b"rmtree: rmdir"); }
            t!(rmdir(name(&mut self.p, self.dir, &[(b"t", r - 2)])) == 0 && self.on_dir(sync), b"rmtree: end");
            self.done(b"rmtree", DIRS * FILES);
        }
        Ok(())
    }

    unsafe fn prep(&mut self, mib: u64) -> Result<(), &'static [u8]> {
        self.start();
        let n = mib * 1024 / 100;
        for i in 0..n {
            if i % 1000 == 0 && mkdir(name(&mut self.p, self.dir, &[(b"p", i / 1000)]), 0o755) != 0 { return Err(b"prep: mkdir"); }
            if !self.put(&[(b"p", i / 1000), (b"f", i)], 0, 100 * 1024, false) { return Err(b"prep"); }
        }
        // Holes of 100 KiB all over it.
        for i in (0..n).filter(|i| i % 8 == 3) { if !self.rm(&[(b"p", i / 1000), (b"f", i)]) { return Err(b"prep: delete"); } }
        if !self.on_dir(NR.1) { return Err(b"prep: syncfs"); }
        self.done(b"prep", n);
        Ok(())
    }

    unsafe fn get(&mut self, parts: &[(&[u8], u64)]) -> bool {
        let fd = open(name(&mut self.p, self.dir, parts), O_RDONLY, 0);
        if fd < 0 { return false; }
        let ok = loop { let n = read(fd, (&raw mut BUF).cast::<u8>(), MB); if n <= 0 { break n == 0; } };
        close(fd);
        ok
    }
    unsafe fn reads(&mut self, r: u64) -> Result<(), &'static [u8]> {
        self.start();
        if !self.get(&[(b"seq", 0)]) { return Err(b"read: seq"); }
        self.done(b"readseq", 128);
        self.start();
        for k in (0..DIRS * FILES).filter(|k| k % 10 != 9) { if !self.get(&[(b"t", r), (b"d", k / FILES), (b"f", k % FILES)]) { return Err(b"read: tree"); } }
        self.done(b"readtree", DIRS * FILES);
        Ok(())
    }
}

pub unsafe fn lxbench(dir: &[u8], round: u64, disk: &[u8], mode: &[u8], mib: u64) -> i32 {
    let mut b = Bench { dir, disk, p: [0; 256], q: [0; 256], t0: 0, s0: [0; 3] };
    match match mode { b"prep" => b.prep(mib), b"read" => b.reads(round), _ => b.work(round) } {
        Ok(()) => { out(b"LXB done\n"); 0 }
        Err(e) => { out(b"LXB failed: "); out(e); out(b" errno="); out_dec(crate::churn::errno()); out(b"\n"); 1 }
    }
}
