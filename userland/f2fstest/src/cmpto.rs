//! `f2fstest cmpto A B LEN`: do the first LEN bytes of two files agree? With plain reads only, so that no pipe, no copy and no other
//! program stands between the files and the answer. One word on the output:
//!   same                                    they agree (exit 0)
//!   at=O:a=X:b=Y:pages=N:zero=Z:last=L      the first other byte is at O, X in A and Y in B (decimal); N pages of 4096 bytes differ,
//!                                           in Z of them every other byte is 0 in A; the last other byte is at L (exit 1)
//!   short=O:a=N:b=M                         a file ends inside LEN: at O the reads gave N and M bytes (exit 1)
//!   error=E                                 a file cannot be opened or read, errno E (exit 2)
//! `f2fstest cmpto /nowhere/x /nowhere/x 1` answers error=2: the control for a file that is not there.

use leandros_libc::*;
use crate::churn::{errno, out, out_dec};

const N: usize = 32768;
static mut A: [u8; N] = [0; N];
static mut B: [u8; N] = [0; N];

unsafe fn word(name: &[u8], v: u64) { out(name); out_dec(v); }

/// Up to `n` bytes, fewer only at the end of the file. None: an error.
unsafe fn full(fd: i32, b: *mut u8, n: usize) -> Option<usize> {
    let mut k = 0;
    while k < n {
        let r = read(fd, b.add(k), n - k);
        if r < 0 { return None; }
        if r == 0 { break; }
        k += r as usize;
    }
    Some(k)
}

pub unsafe fn cmpto(a: *const u8, b: *const u8, len: u64) -> i32 {
    let (fa, fb) = (open(a, O_RDONLY, 0), open(b, O_RDONLY, 0));
    if fa < 0 || fb < 0 { word(b"error=", errno()); out(b"\n"); return 2; }
    let (ba, bb) = (&raw mut A as *mut u8, &raw mut B as *mut u8);
    // (offset, byte of A, byte of B) of the first difference, and the last one's offset
    let mut first: Option<(u64, u8, u8)> = None;
    let (mut last, mut pages, mut zero) = (0u64, 0u64, 0u64);
    let mut at = 0u64;
    while at < len {
        let n = (len - at).min(N as u64) as usize;
        let (Some(x), Some(y)) = (full(fa, ba, n), full(fb, bb, n)) else { word(b"error=", errno()); out(b"\n"); return 2; };
        if x != n || y != n { word(b"short=", at); word(b":a=", x as u64); word(b":b=", y as u64); out(b"\n"); return 1; }
        let mut p = 0;
        while p < n {
            let e = (p + 4096).min(n);
            let (mut other, mut zeros) = (false, true);
            for i in p..e {
                let (u, v) = (*ba.add(i), *bb.add(i));
                if u == v { continue; }
                if first.is_none() { first = Some((at + i as u64, u, v)); }
                other = true;
                zeros &= u == 0;
                last = at + i as u64;
            }
            if other { pages += 1; zero += zeros as u64; }
            p = e;
        }
        at += n as u64;
    }
    close(fa);
    close(fb);
    let Some((o, u, v)) = first else { out(b"same\n"); return 0 };
    word(b"at=", o); word(b":a=", u as u64); word(b":b=", v as u64);
    word(b":pages=", pages); word(b":zero=", zero); word(b":last=", last);
    out(b"\n");
    1
}
