//! `f2fstest ogen DIR` — open must not return a different file whose inode number reused the looked-up one
//! (lane f2fsogen).
//!
//! fscore resolves the name and checks the permission, then f2fs opens by inode number. With
//! `f2fs.opendelay_us=N` on the kernel command line the open parks N us in between. Meanwhile this test
//! unlinks the file, checkpoints (sync) and creates files until one takes the freed inode number, as a
//! private 0600 file. The unprivileged opener must not get that file: ESTALE retried into ENOENT (or the
//! original data) is right, the secret is a leak. Without the knob the test prints SKIP.
//! Prints `ogen: PASS`, `ogen: SKIP ...` or `ogen: FAIL <what>`.

use leandros_libc::*;
use leandros_libc::syscall::{nr, syscall0, syscall4};
use crate::churn::{errno, out, out_dec, path};

#[cfg(target_arch = "aarch64")]
const SYNC: usize = 81;
#[cfg(target_arch = "x86_64")]
const SYNC: usize = 162;

unsafe fn fail(what: &[u8]) -> i32 {
    out(b"ogen: FAIL "); out(what); out(b" errno="); out_dec(errno()); out(b"\n");
    1
}

/// The delay (us) on the command line, 0 if absent.
unsafe fn knob() -> u64 {
    let fd = open(b"/proc/cmdline\0".as_ptr(), 0, 0);
    if fd < 0 { return 0; }
    let mut b = [0u8; 4096];
    let n = read(fd, b.as_mut_ptr(), b.len());
    close(fd);
    if n <= 0 { return 0; }
    let b = &b[..n as usize];
    let key = b"f2fs.opendelay_us=";
    let Some(p) = b.windows(key.len()).position(|w| w == key) else { return 0 };
    b[p + key.len()..].iter().take_while(|c| c.is_ascii_digit()).fold(0u64, |a, &c| a * 10 + (c - b'0') as u64)
}

unsafe fn ino_of(p: *const u8) -> u64 {
    let mut st = [0u8; 256];
    if syscall4(nr::NEWFSTATAT, (-100isize) as usize, p as usize, st.as_mut_ptr() as usize, 0) != 0 { return 0; }
    u64::from_le_bytes([st[8], st[9], st[10], st[11], st[12], st[13], st[14], st[15]])
}

unsafe fn mkfile(p: *const u8, mode: u32, data: &[u8]) -> bool {
    let fd = open(p, 0o1101, 0o600); // O_WRONLY|O_CREAT|O_TRUNC
    if fd < 0 { return false; }
    fchmod(fd, mode);
    let ok = write(fd, data.as_ptr(), data.len()) == data.len() as isize;
    close(fd);
    ok
}

pub unsafe fn ogen(dir: &[u8]) -> i32 {
    let us = knob();
    if us == 0 { out(b"ogen: SKIP (needs f2fs.opendelay_us=N on the kernel command line)\n"); return 0; }
    let (mut pd, mut pv, mut pf) = ([0u8; 256], [0u8; 256], [0u8; 256]);
    let d = path(&mut pd, dir, b"ogen", None);
    mkdir(d, 0o755);
    chmod_dir(d);
    let mut sub = [0u8; 200]; let mut k = 0;
    for &c in dir.iter().chain(b"/ogen".iter()) { sub[k] = c; k += 1; }
    let sub = &sub[..k];
    let v = path(&mut pv, sub, b"v", None);
    unlink(v);
    if !mkfile(v, 0o644, b"PUBLIC-DATA\n") { return fail(b"create v"); }
    sync_();
    let target = ino_of(v);
    if target == 0 { return fail(b"stat v"); }

    let pid = fork();
    if pid < 0 { return fail(b"fork"); }
    if pid == 0 {
        if setuid(1001) != 0 { exit(10); }
        let fd = open(v, 0, 0);
        if fd < 0 { let e = errno(); exit(if e == 2 || e == 116 { 0 } else { 11 }); }
        let mut b = [0u8; 16];
        let n = read(fd, b.as_mut_ptr(), b.len());
        exit(if n >= 6 && &b[..6] == b"PUBLIC" { 0 } else if n >= 6 && &b[..6] == b"SECRET" { 2 } else { 12 });
    }
    usleep((us / 5).min(500_000) as u32);
    unlink(v);
    sync_();
    // Create private files until one takes the freed inode number.
    let mut got = false;
    let mut made = 0u64;
    while made < 400 && !got {
        let f = path(&mut pf, sub, b"x", Some(made));
        if !mkfile(f, 0o600, b"SECRET-DATA\n") { return fail(b"create x"); }
        if ino_of(f) == target { got = true; }
        made += 1;
        if !got && made % 8 == 0 { sync_(); }
    }
    let mut st = 0i32;
    wait4(pid, &mut st, 0, core::ptr::null_mut());
    let code = (st >> 8) & 0xff;
    for i in 0..made { unlink(path(&mut pf, sub, b"x", Some(i))); }
    rmdir(d);
    if !got { out(b"ogen: FAIL inode number never reused (test inconclusive)\n"); return 1; }
    match code {
        0 => { out(b"ogen: PASS\n"); 0 }
        2 => { out(b"ogen: FAIL opener of the unlinked file got the reused inode's data (SECRET)\n"); 1 }
        c => { out(b"ogen: FAIL opener exit "); out_dec(c as u64); out(b"\n"); 1 }
    }
}

unsafe fn chmod_dir(d: *const u8) { syscall4(nr::FCHMODAT, (-100isize) as usize, d as usize, 0o755, 0); }
unsafe fn sync_() { syscall0(SYNC); }
