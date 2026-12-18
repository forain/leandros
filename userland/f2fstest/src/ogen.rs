//! `f2fstest ogen DIR` — open must not return a different file whose inode number reused the looked-up one
//! (lane f2fsogen).
//!
//! fscore resolves the name and checks the permission, then f2fs opens by inode number. With
//! `f2fs.opendelay_us=N` on the kernel command line the open parks N us in between. Meanwhile this test
//! unlinks the file, checkpoints (sync) and creates files until one takes the freed inode number, as a
//! private 0600 file. The unprivileged opener must not get that file: it must see ENOENT (the retry happened; ESTALE
//! escaping to the caller fails), the secret is a leak. Without the knob the test prints SKIP.
//! A third round opens with `O_CREAT` the same way: the retry must end in a newly created file named like the
//! old one, and the file that reused the number must keep its data.
//! A second round does the same with `O_WRONLY|O_TRUNC` on a setuid file: the opener's set-id strip and truncation
//! must never reach the file that reused the number (its mode and size must be untouched).
//! Prints `ogen: PASS`, `ogen: SKIP ...` or `ogen: FAIL <what>`.

use leandros_libc::*;
use leandros_libc::syscall::{nr, syscall0, syscall4, syscall5};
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
    let ok = write(fd, data.as_ptr(), data.len()) == data.len() as isize;
    fchmod(fd, mode);
    close(fd);
    ok
}

pub unsafe fn ogen(dir: &[u8]) -> i32 {
    let r = ogen_round(dir, false);
    if r != 0 { return r; }
    let r = ogen_round(dir, true);
    if r != 0 { return r; }
    let r = ogen_round_mode(dir, 2);
    if r == 0 { out(b"ogen: PASS\n"); }
    r
}

/// (mode, size) of `p`.
unsafe fn mode_size(p: *const u8) -> Option<(u32, u64)> {
    let mut st = [0u8; 256];
    if syscall4(nr::NEWFSTATAT, (-100isize) as usize, p as usize, st.as_mut_ptr() as usize, 0) != 0 { return None; }
    #[cfg(target_arch = "x86_64")] let mo = 24;
    #[cfg(target_arch = "aarch64")] let mo = 16;
    let m = u32::from_le_bytes([st[mo], st[mo + 1], st[mo + 2], st[mo + 3]]) & 0o7777;
    let z = u64::from_le_bytes([st[48], st[49], st[50], st[51], st[52], st[53], st[54], st[55]]);
    Some((m, z))
}

unsafe fn ogen_round(dir: &[u8], trunc: bool) -> i32 { ogen_round_mode(dir, trunc as u8) }

/// `mode`: 0 plain read open, 1 O_WRONLY|O_TRUNC on a setuid file, 2 O_CREAT|O_WRONLY.
unsafe fn ogen_round_mode(dir: &[u8], mode: u8) -> i32 {
    let trunc = mode == 1;
    let creat = mode == 2;
    let us = knob();
    if us == 0 { out(b"ogen: SKIP (needs f2fs.opendelay_us=N on the kernel command line)\n"); return 0; }
    let (mut pd, mut pv, mut pf) = ([0u8; 256], [0u8; 256], [0u8; 256]);
    let d = path(&mut pd, dir, b"ogen", None);
    mkdir(d, 0o755);
    chmod_dir(d);
    if creat { syscall4(nr::FCHMODAT, (-100isize) as usize, d as usize, 0o777, 0); }
    let mut sub = [0u8; 200]; let mut k = 0;
    for &c in dir.iter().chain(b"/ogen".iter()) { sub[k] = c; k += 1; }
    let sub = &sub[..k];
    let v = path(&mut pv, sub, b"v", None);
    unlink(v);
    if !mkfile(v, if trunc { 0o4755 } else if creat { 0o666 } else { 0o644 }, b"PUBLIC-DATA\n") { return fail(b"create v"); }
    if trunc { syscall5(nr::FCHOWNAT, (-100isize) as usize, v as usize, 1001, 1001, 0); syscall4(nr::FCHMODAT, (-100isize) as usize, v as usize, 0o4755, 0); }
    sync_();
    let target = ino_of(v);
    if target == 0 { return fail(b"stat v"); }

    let pid = fork();
    if pid < 0 { return fail(b"fork"); }
    if pid == 0 {
        if setuid(1001) != 0 { exit(10); }
        let fd = open(v, if trunc { 0o1 | 0o1000 } else if creat { 0o1 | 0o100 } else { 0 }, 0o644);
        if trunc && fd >= 0 { exit(3); }
        if creat {
            if fd < 0 { let e = errno(); exit(100 + (e as i32 & 0x7f)); }
            let ok = write(fd, b"NEWFILE\n".as_ptr(), 8) == 8;
            close(fd);
            exit(if ok { 0 } else { 13 });
        }
        // The retry must turn the stale open into ENOENT; ESTALE (116) reaching here is the bug.
        if fd < 0 { let e = errno(); exit(if e == 2 { 0 } else { 100 + (e as i32 & 0x7f) }); }
        if !trunc { close(fd); exit(14); }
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
    let mut victim = 0u64;
    while made < 400 && !got {
        let f = path(&mut pf, sub, b"x", Some(made));
        if !mkfile(f, if trunc { 0o4755 } else { 0o600 }, b"SECRET-DATA\n") { return fail(b"create x"); }
        if trunc { syscall5(nr::FCHOWNAT, (-100isize) as usize, f as usize, 1001, 1001, 0); syscall4(nr::FCHMODAT, (-100isize) as usize, f as usize, 0o4755, 0); }
        if ino_of(f) == target { got = true; victim = made; }
        made += 1;
        if !got && made % 8 == 0 { sync_(); }
    }
    let mut st = 0i32;
    wait4(pid, &mut st, 0, core::ptr::null_mut());
    let code = (st >> 8) & 0xff;
    let newv = if creat { mode_size(v) } else { None };
    let vic = if got && (trunc || creat) { mode_size(path(&mut pf, sub, b"x", Some(victim))) } else { None };
    for i in 0..made { unlink(path(&mut pf, sub, b"x", Some(i))); }
    if creat { unlink(v); }
    rmdir(d);
    if !got { out(b"ogen: FAIL inode number never reused (test inconclusive)\n"); return 1; }
    if creat {
        return match (code, newv, vic) {
            (0, Some((_, 8)), Some((0o600, 12))) => 0,
            (0, _, Some((0o600, 12))) => { out(b"ogen: FAIL O_CREAT retry did not leave the new file\n"); 1 }
            (0, _, _) => { out(b"ogen: FAIL O_CREAT open touched the reused inode\n"); 1 }
            (c, _, _) => { out(b"ogen: FAIL O_CREAT opener exit "); out_dec(c as u64); out(b"\n"); 1 }
        };
    }
    match code {
        0 | 3 if trunc => match vic {
            Some((0o4755, 12)) => 0,
            Some(_) => { out(b"ogen: FAIL O_TRUNC open modified the reused inode (mode or size changed)\n"); 1 }
            None => fail(b"stat victim"),
        },
        0 => 0,
        2 => { out(b"ogen: FAIL opener of the unlinked file got the reused inode's data (SECRET)\n"); 1 }
        c => { out(b"ogen: FAIL opener exit "); out_dec(c as u64); out(b"\n"); 1 }
    }
}

unsafe fn chmod_dir(d: *const u8) { syscall4(nr::FCHMODAT, (-100isize) as usize, d as usize, 0o755, 0); }
unsafe fn sync_() { syscall0(SYNC); }
