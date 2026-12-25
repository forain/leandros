//! splice(2)/tee(2)/vmsplice(2) cases.

use crate::sys::*;
use libc::{EAGAIN, EBADF, EINVAL, ESPIPE};

fn rd_u64s(b: &[u8; 16]) -> [u64; 2] {
    [u64::from_ne_bytes(b[..8].try_into().unwrap()), u64::from_ne_bytes(b[8..].try_into().unwrap())]
}

pub fn splice_einval(dir: &str) {
    let n = "splice_einval";
    let a = make_file(dir, "ea", 10);
    let b = make_file(dir, "eb", 0);
    let mut pp = [-1; 2];
    'out: {
        let (Some((af, _)), Some((bf, _))) = (&a, &b) else { fail!(n, "setup: {}", strerror(errno())); break 'out; };
        let (af, bf) = (*af, *bf);
        if pipe_raw(&mut pp) < 0 { fail!(n, "setup: {}", strerror(errno())); break 'out; }
        let np = std::ptr::null_mut();
        set_errno(0);
        let r = sys_splice(af, np, bf, np, 10, 0);
        if !(r < 0 && errno() == EINVAL) { fail!(n, "file->file r={} errno={} (want EINVAL)", r, strerror(errno())); break 'out; }
        let r = sys_splice(af, np, pp[0], np, 10, 0); // read end used as output
        if !(r < 0 && errno() == EBADF) { fail!(n, "file->pipe read end r={} errno={} (want EBADF)", r, strerror(errno())); break 'out; }
        let r = sys_splice(pp[1], np, bf, np, 10, 0); // write end used as input
        if !(r < 0 && errno() == EBADF) { fail!(n, "pipe write end->file r={} errno={} (want EBADF)", r, strerror(errno())); break 'out; }
        let r = sys_splice(af, np, pp[1], np, 0, 0);
        if r != 0 { fail!(n, "len 0 r={} errno={} (want 0)", r, strerror(errno())); break 'out; }
        // The flags are 32 bits wide: what a caller leaves in the upper half of the register does not count.
        let r = unsafe { libc::syscall(libc::SYS_splice, af, np, pp[1], np, 0usize, 1u64 << 32) };
        if r != 0 { fail!(n, "upper half of flags r={} errno={} (want 0)", r, strerror(errno())); break 'out; }
        pass(n);
    }
    if pp[0] >= 0 { close(pp[0]); close(pp[1]); }
    if let Some((f, p)) = a { close(f); unlink(&p); }
    if let Some((f, p)) = b { close(f); unlink(&p); }
}

pub fn splice_espipe(dir: &str) {
    let n = "splice_espipe";
    let a = make_file(dir, "sp", 100);
    let pp = pipe();
    let (Some((a, p1)), Some(pp)) = (a.clone(), pp) else {
        fail!(n, "setup: {}", strerror(errno()));
        if let Some((a, p1)) = a { close(a); unlink(&p1); }
        return;
    };
    let mut off: i64 = 0;
    let np = std::ptr::null_mut();
    set_errno(0);
    let r = sys_splice(a, np, pp[1], &mut off, 10, 0);
    let mut e1 = errno();
    if write_fd(pp[1], b"x") != 1 { e1 = -1; }
    set_errno(0);
    let r2 = sys_splice(pp[0], &mut off, a, np, 1, 0);
    if r < 0 && e1 == ESPIPE && r2 < 0 && errno() == ESPIPE { pass(n); }
    else { fail!(n, "r={}/{} r2={}/{} (want ESPIPE both)", r, strerror(e1), r2, strerror(errno())); }
    close(pp[0]); close(pp[1]); close(a); unlink(&p1);
}

pub fn splice_file_pipe(dir: &str, tag: &str) {
    let n = format!("splice_file_pipe[{tag}]");
    let sz = 200 * 1024usize;
    let a = make_file(dir, "fp", sz);
    let pp = pipe();
    let (Some((a, p1)), Some(pp)) = (a.clone(), pp) else {
        fail!(&n, "setup: {}", strerror(errno()));
        if let Some((a, p1)) = a { close(a); unlink(&p1); }
        return;
    };
    let np = std::ptr::null_mut();
    alarm(20);
    let r = sys_splice(a, np, pp[1], np, 1 << 20, 0);
    alarm(0);
    'out: {
        if r <= 0 || r as usize >= sz { fail!(&n, "r={} errno={} (want a short count)", r, strerror(errno())); break 'out; }
        let pos = unsafe { libc::lseek(a, 0, libc::SEEK_CUR) };
        if pos as i64 != r as i64 { fail!(&n, "file position {} after moving {}", pos as i64, r); break 'out; }
        let r = r as usize;
        let mut got = vec![0u8; r];
        let mut want = vec![0u8; r];
        let mut have = 0;
        while have < r {
            let k = read_fd(pp[0], &mut got[have..r]);
            if k <= 0 { break; }
            have += k as usize;
        }
        pattern(&mut want, 0);
        if have == r && got == want { say!("{}: moved {} of {}\n", n, r, sz); pass(&n); }
        else { fail!(&n, "pipe held {} bytes, content {}", have, if got[..have] != want[..have] { "differs" } else { "matches" }); }
    }
    close(pp[0]); close(pp[1]); close(a); unlink(&p1);
}

pub fn splice_pipe_file(dir: &str, tag: &str) {
    let n = format!("splice_pipe_file[{tag}]");
    let a = make_file(dir, "pf", 0);
    let pp = pipe();
    let (Some((a, p1)), Some(pp)) = (a.clone(), pp) else {
        fail!(&n, "setup: {}", strerror(errno()));
        if let Some((a, p1)) = a { close(a); unlink(&p1); }
        return;
    };
    let mut b = [0u8; 5000];
    let mut c = [0u8; 5000];
    pattern(&mut b, 7);
    let np = std::ptr::null_mut();
    'out: {
        if write_fd(pp[1], &b) != b.len() as isize { fail!(&n, "write: {}", strerror(errno())); break 'out; }
        let r = sys_splice(pp[0], np, a, np, 1 << 20, 0);
        if r != b.len() as isize { fail!(&n, "r={} errno={} (want {})", r, strerror(errno()), b.len()); break 'out; }
        if unsafe { libc::lseek(a, 0, libc::SEEK_CUR) } as i64 != r as i64 { fail!(&n, "file position not advanced"); break 'out; }
        if unsafe { libc::pread(a, c.as_mut_ptr().cast(), c.len(), 0) } != c.len() as isize || b != c { fail!(&n, "file content differs"); break 'out; }
        if poll1(pp[0], libc::POLLIN, 0).0 != 0 { fail!(&n, "pipe still readable after the splice"); break 'out; }
        pass(&n);
    }
    close(pp[0]); close(pp[1]); close(a); unlink(&p1);
}

pub fn splice_offsets(dir: &str, tag: &str) {
    let n = format!("splice_offsets[{tag}]");
    let a = make_file(dir, "oi", 8000);
    let b = make_file(dir, "oo", 0);
    let mut pp = [-1; 2];
    'out: {
        let (Some((af, _)), Some((bf, _))) = (&a, &b) else { fail!(&n, "setup: {}", strerror(errno())); break 'out; };
        let (af, bf) = (*af, *bf);
        if pipe_raw(&mut pp) < 0 { fail!(&n, "setup: {}", strerror(errno())); break 'out; }
        let np = std::ptr::null_mut();
        let pos = |fd| unsafe { libc::lseek(fd, 0, libc::SEEK_CUR) } as i64;
        let mut oin: i64 = 1000;
        let r = sys_splice(af, &mut oin, pp[1], np, 3000, 0);
        if r != 3000 || oin != 4000 || pos(af) != 0 {
            fail!(&n, "in: r={} off={} pos={} (want 3000, 4000, 0)", r, oin, pos(af));
            break 'out;
        }
        let mut oout: i64 = 500;
        let r = sys_splice(pp[0], np, bf, &mut oout, 3000, 0);
        if r != 3000 || oout != 3500 || pos(bf) != 0 {
            fail!(&n, "out: r={} off={} pos={} (want 3000, 3500, 0)", r, oout, pos(bf));
            break 'out;
        }
        let mut got = [0u8; 3000];
        let mut want = [0u8; 3000];
        pattern(&mut want, 1000);
        if unsafe { libc::pread(bf, got.as_mut_ptr().cast(), got.len(), 500) } != 3000 || got != want {
            fail!(&n, "content at offset 500 differs");
            break 'out;
        }
        pass(&n);
    }
    if pp[0] >= 0 { close(pp[0]); close(pp[1]); }
    if let Some((f, p)) = a { close(f); unlink(&p); }
    if let Some((f, p)) = b { close(f); unlink(&p); }
}

pub fn splice_nonblock(dir: &str) {
    let n = "splice_nonblock";
    let a = make_file(dir, "nb", 300000);
    let pp = pipe();
    let qq = pipe();
    let (Some((a, p1)), Some(mut pp), Some(qq)) = (a.clone(), pp, qq) else {
        fail!(n, "setup: {}", strerror(errno()));
        if let Some((a, p1)) = a { close(a); unlink(&p1); }
        return;
    };
    let np = std::ptr::null_mut();
    'out: {
        set_errno(0);
        let r = sys_splice(pp[0], np, a, np, 100, SPLICE_F_NONBLOCK);
        if !(r < 0 && errno() == EAGAIN) { fail!(n, "empty pipe r={} errno={} (want EAGAIN)", r, strerror(errno())); break 'out; }
        // Fill qq completely, then a nonblocking splice into it must not block.
        let t0 = now_ms();
        let mut total: isize = 0;
        let mut r = 0;
        for _ in 0..64 {
            r = sys_splice(a, np, qq[1], np, 1 << 20, SPLICE_F_NONBLOCK);
            if r < 0 { break; }
            total += r;
        }
        if !(r < 0 && errno() == EAGAIN) || total <= 0 || now_ms() - t0 > 5000 {
            fail!(n, "full pipe r={} errno={} after {} bytes (want EAGAIN)", r, strerror(errno()), total);
            break 'out;
        }
        close(pp[1]); pp[1] = -1;
        let r = sys_splice(pp[0], np, a, np, 100, 0);
        if r != 0 { fail!(n, "closed empty pipe r={} errno={} (want 0)", r, strerror(errno())); break 'out; }
        say!("{}: pipe filled with {} bytes before EAGAIN\n", n, total);
        pass(n);
    }
    close(pp[0]); if pp[1] >= 0 { close(pp[1]); } close(qq[0]); close(qq[1]); close(a); unlink(&p1);
}

pub fn splice_block_wake(dir: &str) {
    let n = "splice_block_wake";
    let a = make_file(dir, "bw", 0);
    let pp = pipe();
    let (Some((a, p1)), Some(pp)) = (a.clone(), pp) else {
        fail!(n, "setup: {}", strerror(errno()));
        if let Some((a, p1)) = a { close(a); unlink(&p1); }
        return;
    };
    let c = fork();
    if c == 0 { usleep(300 * 1000); if write_fd(pp[1], b"hello") != 5 { exit_(1); } exit_(0); }
    let t0 = now_ms();
    alarm(20);
    let r = sys_splice(pp[0], std::ptr::null_mut(), a, std::ptr::null_mut(), 4096, 0);
    alarm(0);
    let dt = now_ms() - t0;
    waitpid(c, None, 0);
    let mut b = [0u8; 8];
    if r == 5 && dt >= 200 && unsafe { libc::pread(a, b.as_mut_ptr().cast(), 5, 0) } == 5 && &b[..5] == b"hello" {
        say!("{}: woke after {} ms\n", n, dt);
        pass(n);
    } else { fail!(n, "r={} errno={} after {} ms", r, strerror(errno()), dt); }
    close(pp[0]); close(pp[1]); close(a); unlink(&p1);
}

/// uutils cat: splice(file -> broker, 128 KiB) then drain the broker into the output with splice until the count is
/// moved; the output is a pipe drained by another process.
pub fn splice_cat(dir: &str, tag: &str) {
    let n = format!("splice_cat[{tag}]");
    let sz = 300 * 1024usize;
    let a = make_file(dir, "cat", sz);
    let (broker, out_, res) = (pipe(), pipe(), pipe());
    let (Some((a, p1)), Some(broker), Some(out_), Some(res)) = (a.clone(), broker, out_, res) else {
        fail!(&n, "setup: {}", strerror(errno()));
        if let Some((a, p1)) = a { close(a); unlink(&p1); }
        return;
    };
    let c = fork();
    if c == 0 {
        close(out_[1]); close(broker[0]); close(broker[1]);
        let mut b = [0u8; 4096];
        let (mut pos, mut bad) = (0usize, 0u64);
        loop {
            let k = read_fd(out_[0], &mut b);
            if k <= 0 { break; }
            let k = k as usize;
            let mut w = [0u8; 4096];
            pattern(&mut w[..k], pos);
            if w[..k] != b[..k] { bad += 1; }
            pos += k;
        }
        let mut msg = [0u8; 16];
        msg[..8].copy_from_slice(&(pos as u64).to_ne_bytes());
        msg[8..].copy_from_slice(&bad.to_ne_bytes());
        if write_fd(res[1], &msg) != 16 { exit_(1); }
        exit_(0);
    }
    close(out_[0]); close(res[1]);
    alarm(30);
    let np = std::ptr::null_mut();
    let mut total: isize = 0;
    let mut ok = true;
    let mut r;
    loop {
        r = sys_splice(a, np, broker[1], np, 128 * 1024, 0);
        if r <= 0 { break; }
        let mut left = r;
        while left > 0 {
            let s = sys_splice(broker[0], np, out_[1], np, left as usize, 0);
            if s <= 0 { ok = false; break; }
            left -= s;
        }
        if !ok { break; }
        total += r;
    }
    alarm(0);
    close(out_[1]);
    let mut mb = [0u8; 16];
    let mut msg = [0u64, 1];
    if read_fd(res[0], &mut mb) == 16 { msg = rd_u64s(&mb); } else { msg[1] = 99; }
    waitpid(c, None, 0);
    if ok && r == 0 && total as usize == sz && msg[0] == sz as u64 && msg[1] == 0 { pass(&n); }
    else { fail!(&n, "moved {} (last r={} errno={}), reader got {} bytes, {} bad chunks", total, r, strerror(errno()), msg[0], msg[1]); }
    close(broker[0]); close(broker[1]); close(res[0]); close(a); unlink(&p1);
}

pub fn splice_pipe_pipe() {
    let n = "splice_pipe_pipe";
    let (Some(pp), Some(qq), Some(tt)) = (pipe(), pipe(), pipe()) else { fail!(n, "pipe: {}", strerror(errno())); return; };
    if write_fd(pp[1], b"abcdefgh") != 8 { fail!(n, "write"); return; }
    let np = std::ptr::null_mut();
    let t = unsafe { libc::syscall(libc::SYS_tee, pp[0], tt[1], 100usize, 0u32) } as isize;
    let r = sys_splice(pp[0], np, qq[1], np, 5, 0);
    let (mut b, mut c, mut d) = ([0u8; 16], [0u8; 16], [0u8; 16]);
    let k1 = read_fd(qq[0], &mut b);
    let k2 = read_fd(pp[0], &mut c);
    let k3 = read_fd(tt[0], &mut d);
    set_errno(0);
    let slf = sys_splice(pp[0], np, pp[1], np, 5, 0);
    let eself = errno();
    if t == 8 && r == 5 && k1 == 5 && &b[..5] == b"abcde" && k2 == 3 && &c[..3] == b"fgh"
        && k3 == 8 && &d[..8] == b"abcdefgh" && slf < 0 && eself == EINVAL { pass(n); }
    else { fail!(n, "tee={} splice={} reads {}/{}/{} self={}({})", t, r, k1, k2, k3, slf, strerror(eself)); }
    close(pp[0]); close(pp[1]); close(qq[0]); close(qq[1]); close(tt[0]); close(tt[1]);
}

pub fn vmsplice_case() {
    let n = "vmsplice";
    let Some(pp) = pipe() else { fail!(n, "pipe"); return; };
    let mut a = *b"vm";
    let mut b = *b"splice";
    let iv = [libc::iovec { iov_base: a.as_mut_ptr().cast(), iov_len: 2 }, libc::iovec { iov_base: b.as_mut_ptr().cast(), iov_len: 6 }];
    let w = unsafe { libc::syscall(libc::SYS_vmsplice, pp[1], iv.as_ptr(), 2usize, 0u32) } as isize;
    let mut o1 = [0u8; 4];
    let mut o2 = [0u8; 8];
    let ov = [libc::iovec { iov_base: o1.as_mut_ptr().cast(), iov_len: 3 }, libc::iovec { iov_base: o2.as_mut_ptr().cast(), iov_len: 5 }];
    let r = unsafe { libc::syscall(libc::SYS_vmsplice, pp[0], ov.as_ptr(), 2usize, 0u32) } as isize;
    set_errno(0);
    let e = unsafe { libc::syscall(libc::SYS_vmsplice, pp[0], ov.as_ptr(), 2usize, SPLICE_F_NONBLOCK) } as isize;
    if w == 8 && r == 8 && &o1[..3] == b"vms" && &o2[..5] == b"plice" && e < 0 && errno() == EAGAIN { pass(n); }
    else {
        fail!(n, "w={} r={} o={}{} e={}({})", w, r, String::from_utf8_lossy(&o1[..3]), String::from_utf8_lossy(&o2[..5]), e, strerror(errno()));
    }
    close(pp[0]); close(pp[1]);
}

/// splice between a pipe and a socket end, both directions.
pub fn splice_socket() {
    let n = "splice_socket";
    let (Some(sv), Some(pp)) = (socketpair(libc::SOCK_STREAM), pipe()) else { fail!(n, "setup: {}", strerror(errno())); return; };
    let np = std::ptr::null_mut();
    let mut buf = [0u8; 16];
    let w = write_fd(sv[1], b"hello");
    let a = sys_splice(sv[0], np, pp[1], np, 5, 0); // socket -> pipe
    let b = sys_splice(pp[0], np, sv[0], np, 5, 0); // pipe -> socket
    let r = read_fd(sv[1], &mut buf);
    if w == 5 && a == 5 && b == 5 && r == 5 && &buf[..5] == b"hello" { pass(n); }
    else { fail!(n, "write={} sock->pipe={} pipe->sock={} read={} ({})", w, a, b, r, strerror(errno())); }
    close(sv[0]); close(sv[1]); close(pp[0]); close(pp[1]);
}

/// splice_socket_race: a socket -> pipe splice blocks in the socket read while another thread nearly fills the same
/// pipe; then 4096 bytes arrive. Every one of them must end up in the pipe or still be in the socket: the splice used to
/// size its read from the space it saw before blocking, find 100 bytes left after the read, and drop the rest (a socket
/// cannot be rewound).
struct Ssr { inp: c_int, out: c_int, len: usize, r: std::sync::atomic::AtomicIsize, done: std::sync::atomic::AtomicBool }

pub fn splice_socket_race() {
    use std::sync::atomic::Ordering::SeqCst;
    use std::sync::atomic::{AtomicBool, AtomicIsize};
    use std::sync::Arc;
    let n = "splice_socket_race";
    let (Some(sv), Some(pp)) = (socketpair(libc::SOCK_STREAM), pipe()) else { fail!(n, "setup: {}", strerror(errno())); return; };
    let mut cap: i64 = 16384;
    let c = unsafe { libc::fcntl(pp[1], libc::F_GETPIPE_SZ) };
    if c > 0 { cap = c as i64; }
    let mk = |inp, out, len| Arc::new(Ssr { inp, out, len, r: AtomicIsize::new(0), done: AtomicBool::new(false) });
    let sp = mk(sv[0], pp[1], 16384);
    let wr = mk(-1, pp[1], (cap - 100) as usize);
    alarm(30);
    let s2 = sp.clone();
    let ta = std::thread::spawn(move || {
        let r = sys_splice(s2.inp, std::ptr::null_mut(), s2.out, std::ptr::null_mut(), s2.len, 0);
        s2.r.store(r, SeqCst);
        s2.done.store(true, SeqCst);
    });
    usleep(200 * 1000); // the splice is parked in the socket read
    let w2 = wr.clone();
    let tb = std::thread::spawn(move || {
        let b = vec![b'B'; w2.len];
        let mut off = 0;
        while off < w2.len {
            let w = write_fd(w2.out, &b[off..]);
            if w <= 0 { break; }
            off += w as usize;
        }
        w2.r.store(off as isize, SeqCst);
        w2.done.store(true, SeqCst);
    });
    usleep(200 * 1000); // the writer took what the pipe let it
    let sbuf = [b'S'; 4096];
    let sw = write_fd(sv[1], &sbuf);
    // Let the splice finish before draining anything: a drain would free the room the racing writer took and hide the
    // loss. With its space reserved the splice needs no reader to complete.
    for _ in 0..100 { if sp.done.load(SeqCst) { break; } usleep(20 * 1000); }
    unsafe { libc::fcntl(pp[0], libc::F_SETFL, libc::fcntl(pp[0], libc::F_GETFL) | libc::O_NONBLOCK); }
    let (mut got_s, mut got_b, mut other) = (0usize, 0usize, 0usize);
    let mut rb = [0u8; 4096];
    loop {
        let r = read_fd(pp[0], &mut rb);
        if r > 0 {
            for &x in &rb[..r as usize] { if x == b'S' { got_s += 1; } else if x == b'B' { got_b += 1; } else { other += 1; } }
            continue;
        }
        if sp.done.load(SeqCst) && wr.done.load(SeqCst) { break; }
        poll1(pp[0], libc::POLLIN, 50);
    }
    let _ = ta.join();
    let _ = tb.join();
    // Whatever the splice left in the socket was not lost.
    unsafe { libc::fcntl(sv[0], libc::F_SETFL, libc::fcntl(sv[0], libc::F_GETFL) | libc::O_NONBLOCK); }
    let mut left = 0usize;
    loop { let r = read_fd(sv[0], &mut rb); if r <= 0 { break; } left += r as usize; }
    alarm(0);
    let (spr, wrr) = (sp.r.load(SeqCst), wr.r.load(SeqCst));
    if sw == 4096 && got_s + left == 4096 && spr == got_s as isize && got_b == wrr as usize && wrr == wr.len as isize && other == 0 { pass(n); }
    else { fail!(n, "sent {}: splice={}, in pipe S={} B={} (wrote {}) other={}, left in socket {}", sw, spr, got_s, got_b, wrr, other, left); }
    close(sv[0]); close(sv[1]); close(pp[0]); close(pp[1]);
}
