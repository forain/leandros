//! Random writes to two files that share blocks (XFS with xfs.rw_reflink=1).
//!
//! `f2fstest cowrand DIR SRC DST OPS SEED [new]`: SRC and DST share blocks (`new`: they are made here, DST as a clone of SRC).
//! Writes of any length and place, some through a mapping, go to both; what either file has is compared with a model of it.
//! `f2fstest cowtail DIR SRC DST`: until it is killed, whole blocks go to the second half of DST, all words of block `b` with
//! `TAIL | b`, while SRC is cloned to more files. It prints `cowtail: runs` when some
//! of all that is on the disk.
//! `f2fstest cowtime DIR`: random 4 KiB writes to a file that was never cloned, to a source and to its clone.

use leandros_libc::*;
use leandros_libc::syscall::{syscall3, syscall4};
use crate::churn::{out, out_dec, path, Rng};
use crate::clone::{ficlone, fsync, nr, size};

#[cfg(target_arch = "aarch64")]
const SYS_MSYNC: usize = 227;
#[cfg(target_arch = "x86_64")]
const SYS_MSYNC: usize = 26;
const PROT_RW: i32 = 3;
const MAP_SHARED: i32 = 1;
const MAP_PRIVATE_ANON: i32 = 0x22;
const N: usize = 4096;
const PIECE: usize = 65536;
const NEW_LEN: usize = 8 << 20;
const TAIL: u64 = 0xC0DE << 48;

static mut BUF: [u8; PIECE] = [0; PIECE];

unsafe fn fail(what: &[u8], file: usize, at: u64, r: isize) -> i32 {
    out(b"FAIL cow "); out(what); out(if file == 0 { b" (source) at " } else { b" (clone) at " }); out_dec(at); out(b": ");
    if r < 0 { out(b"-"); }
    out_dec(r.unsigned_abs() as u64); out(b"\n");
    1
}
unsafe fn open_in(dir: &[u8], name: &[u8], flags: i32) -> i32 { let mut p = [0u8; 256]; open(path(&mut p, dir, name, None), flags, 0o644) }
unsafe fn pwrite(fd: i32, p: *const u8, n: usize, at: usize) -> isize { syscall4(nr::PWRITE, fd as usize, p as usize, n, at) }
unsafe fn pread(fd: i32, p: *mut u8, n: usize, at: usize) -> isize { syscall4(nr::PREAD, fd as usize, p as usize, n, at) }

/// Does the file have the bytes of its model? The first other byte.
unsafe fn other(fd: i32, model: *const u8, from: usize, to: usize) -> Option<(usize, isize)> {
    let b = (&raw mut BUF).cast::<u8>();
    let mut at = from;
    while at < to {
        let n = (to - at).min(PIECE);
        let r = pread(fd, b, n, at);
        if r != n as isize { return Some((at, r)); }
        if let Some(i) = (0..n).find(|&i| *b.add(i) != *model.add(at + i)) { return Some((at + i, 0)); }
        at += n;
    }
    None
}
/// `len` random bytes to `p`.
unsafe fn random(p: *mut u8, len: usize, r: &mut Rng) {
    let mut v = 0;
    for i in 0..len { if i % 8 == 0 { v = r.next(); } *p.add(i) = (v >> (i % 8 * 8)) as u8; }
}

pub unsafe fn cowrand(dir: &[u8], src: &[u8], dst: &[u8], ops: u64, seed: u64, new: bool) -> i32 {
    let flags = O_RDWR | if new { O_CREAT | O_TRUNC } else { 0 };
    let fd = [open_in(dir, src, flags), open_in(dir, dst, flags)];
    if fd[0] < 0 || fd[1] < 0 { return fail(b"open", (fd[0] >= 0) as usize, 0, -1); }
    let mut r = Rng(seed);
    let b = (&raw mut BUF).cast::<u8>();
    if new {
        for at in (0..NEW_LEN).step_by(PIECE) {
            random(b, PIECE, &mut r);
            let w = pwrite(fd[0], b, PIECE, at);
            if w != PIECE as isize { return fail(b"first write", 0, at as u64, w); }
        }
        let c = ficlone(fd[1], fd[0]);
        if c != 0 { return fail(b"FICLONE", 1, 0, c); }
    }
    let len = [size(fd[0]) as usize, size(fd[1]) as usize];
    let mut model = [core::ptr::null_mut::<u8>(); 2];
    for k in 0..2 {
        if len[k] < N { return fail(b"size", k, len[k] as u64, 0); }
        model[k] = mmap(core::ptr::null_mut(), len[k], PROT_RW, MAP_PRIVATE_ANON, -1, 0);
        if model[k] as isize == -1 { return fail(b"memory", k, len[k] as u64, 0); }
        let mut at = 0;
        while at < len[k] {
            let n = (len[k] - at).min(PIECE);
            let got = pread(fd[k], model[k].add(at), n, at);
            if got != n as isize { return fail(b"first read", k, at as u64, got); }
            at += n;
        }
    }
    if new {
        if let Some((at, e)) = other(fd[1], model[0], 0, len[0]) { return fail(b"not what was cloned", 1, at as u64, e); }
    }
    for op in 0..ops {
        let k = r.below(2) as usize;
        // whole blocks, a few bytes, and what crosses blocks
        let (at, n) = match r.below(4) {
            0 => (r.below((len[k] / N) as u64) as usize * N, N),
            1 => (r.below(len[k] as u64) as usize, 1 + r.below(600) as usize),
            2 => (r.below((len[k] / N) as u64) as usize * N, (1 + r.below(16) as usize) * N),
            _ => (r.below(len[k] as u64) as usize, 1 + r.below(PIECE as u64 - 1) as usize),
        };
        let n = n.min(len[k] - at);
        match r.below(16) {
            0 => {
                let e = fsync(fd[k]);
                if e != 0 { return fail(b"fsync", k, op, e); }
            }
            1 => if let Some((at, e)) = other(fd[k], model[k], at, at + n) { return fail(b"read", k, at as u64, e); },
            2 | 3 => {
                let (from, to) = (at / N * N, at + n);
                let p = mmap(core::ptr::null_mut(), to - from, PROT_RW, MAP_SHARED, fd[k], from as i64);
                if p as isize == -1 { return fail(b"mmap", k, at as u64, 0); }
                random(model[k].add(at), n, &mut r);
                core::ptr::copy_nonoverlapping(model[k].add(at), p.add(at - from), n);
                let e = if r.below(4) == 0 { syscall3(SYS_MSYNC, p as usize, to - from, 4) } else { 0 };
                munmap(p, to - from);
                if e != 0 { return fail(b"msync", k, at as u64, e); }
            }
            _ => {
                random(model[k].add(at), n, &mut r);
                let w = pwrite(fd[k], model[k].add(at), n, at);
                if w != n as isize { return fail(b"write", k, at as u64, w); }
            }
        }
    }
    for turn in 0..2 {
        for k in 0..2 {
            if let Some((at, e)) = other(fd[k], model[k], 0, len[k]) { return fail(if turn == 0 { b"after the writes" } else { b"after fsync" }, k, at as u64, e); }
            if size(fd[k]) as usize != len[k] { return fail(b"size after the writes", k, size(fd[k]), 0); }
            let e = fsync(fd[k]);
            if e != 0 { return fail(b"last fsync", k, 0, e); }
        }
    }
    for k in 0..2 { munmap(model[k], len[k]); close(fd[k]); }
    out(b"cowrand: "); out_dec(ops); out(b" steps agree with the models\n");
    0
}

pub unsafe fn cowtail(dir: &[u8], src: &[u8], dst: &[u8]) -> i32 {
    let (s, d) = (open_in(dir, src, O_RDWR), open_in(dir, dst, O_RDWR));
    if s < 0 || d < 0 { return fail(b"open", (s >= 0) as usize, 0, -1); }
    let half = size(d) / N as u64 / 2;
    let b = (&raw mut BUF).cast::<u64>();
    let mut r = Rng(0x7a11);
    let mut op = 0u64;
    loop {
        let blk = half + r.below(half);
        for i in 0..N / 8 { *b.add(i) = TAIL | blk; }
        let w = pwrite(d, b.cast(), N, blk as usize * N);
        if w != N as isize { return fail(b"write", 1, blk, w); }
        if op % 8 == 0 {
            // a clone of all of it, to a new file or over an older clone
            let mut p = [0u8; 256];
            let t = open(path(&mut p, dir, b"tail", Some(op / 8 % 4)), O_RDWR | O_CREAT, 0o644);
            let e = if t < 0 { -1 } else { ficlone(t, s) };
            if e != 0 { return fail(b"FICLONE", 0, op, e); }
            // forces the log, with the changes so far in it
            let e = fsync(t);
            if e != 0 { return fail(b"fsync", 0, op, e); }
            close(t);
        }
        if op % 32 == 31 {
            let e = fsync(d);
            if e != 0 { return fail(b"fsync", 1, op, e); }
        }
        op += 1;
        if op == 100 { out(b"cowtail: runs\n"); }
    }
}

unsafe fn micros() -> u64 { let mut t = timespec { tv_sec: 0, tv_nsec: 0 }; clock_gettime(CLOCK_MONOTONIC, &mut t); t.tv_sec as u64 * 1_000_000 + t.tv_nsec as u64 / 1000 }

pub unsafe fn cowtime(dir: &[u8]) -> i32 {
    let names: [&[u8]; 3] = [b"time_plain", b"time_src", b"time_dst"];
    let mut fd = [0; 3];
    let mut r = Rng(3);
    let b = (&raw mut BUF).cast::<u8>();
    random(b, PIECE, &mut r);
    for k in 0..3 {
        fd[k] = open_in(dir, names[k], O_RDWR | O_CREAT | O_TRUNC);
        if fd[k] < 0 { return fail(b"open", k, 0, -1); }
        if k == 2 { break; }
        for at in (0..NEW_LEN).step_by(PIECE) { let w = pwrite(fd[k], b, PIECE, at); if w != PIECE as isize { return fail(b"write", k, at as u64, w); } }
        fsync(fd[k]);
    }
    let e = ficlone(fd[2], fd[1]);
    if e != 0 { return fail(b"FICLONE", 1, 0, e); }
    fsync(fd[2]);
    const WRITES: u64 = 4096;
    for round in 0..2u64 {
        out(b"COWTIME round "); out_dec(round); out(b", us for each random 4 KiB write, with one fsync at the end:");
        for k in 0..3 {
            let mut r = Rng(11 + round);
            let t = micros();
            for _ in 0..WRITES {
                let w = pwrite(fd[k], b, N, r.below((NEW_LEN / N) as u64) as usize * N);
                if w != N as isize { return fail(b"write", k, 0, w); }
            }
            let e = fsync(fd[k]);
            if e != 0 { return fail(b"fsync", k, 0, e); }
            out([&b" not cloned "[..], b", source ", b", clone "][k]);
            out_dec((micros() - t) / WRITES);
        }
        out(b"\n");
    }
    for k in 0..3 { close(fd[k]); let mut p = [0u8; 256]; unlink(path(&mut p, dir, names[k], None)); }
    0
}
