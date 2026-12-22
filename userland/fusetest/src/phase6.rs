//! Phase 6: lane fusegaps. One daemon records what reached it: ftruncate/fstat carry the open handle
//! (FATTR_FH / GETATTR_FH), poll is forwarded and blocks until FUSE_NOTIFY_POLL, a restricted ioctl round
//! trips (ENOSYS -> ENOTTY, remembered), copy_file_range goes to the daemon (ENOSYS -> read/write loop,
//! remembered) and FUSE_NOTIFY_STORE past the end of a file extends the size. The `ctl` file reads back the
//! daemon's counters and takes commands by write: R = ready + NOTIFY_POLL, S = NOTIFY_STORE, N = no copy.
use super::*;
use leandros_libc::syscall::syscall3;

#[cfg(target_arch = "x86_64")] mod nr6 { pub const PREAD64: usize = 17; pub const FTRUNCATE: usize = 77; pub const FSTAT: usize = 5; pub const IOCTL: usize = 16; pub const PPOLL: usize = 271; pub const CFR: usize = 326; pub const UTIMENSAT: usize = 280; }
#[cfg(target_arch = "aarch64")] mod nr6 { pub const PREAD64: usize = 67; pub const FTRUNCATE: usize = 46; pub const FSTAT: usize = 80; pub const IOCTL: usize = 29; pub const PPOLL: usize = 73; pub const CFR: usize = 285; pub const UTIMENSAT: usize = 88; }

const M6: &[u8] = b"/tmp/fusemnt6";
const N6: usize = 10;
const N_F: u64 = 2; const N_S: u64 = 3; const N_P: u64 = 4; const N_I: u64 = 5; const N_N: u64 = 6; const N_C1: u64 = 7; const N_C2: u64 = 8; const N_CTL: u64 = 9;
static mut BUF6: [[u8; 256]; N6] = [[0; 256]; N6];
static mut SZ6: [usize; N6] = [0; N6];
// 0 GA_FH, 1 SA_FH, 2 POLL_FLAGS, 3 IOCTL_N, 4 IOCTL_ENOSYS, 5 COPY_N, 6 COPY_ENOSYS, 7 POLL_N,
// 8 SA_FH of a mode change, 9 of a uid/gid change, 10 of a time change (0xdeadbeef: SETATTR without FATTR_FH)
static mut ST6: [u64; 11] = [0; 11];
static mut READY6: bool = false;
static mut NOCOPY6: bool = false;

fn node6(name: &[u8]) -> u64 {
    match name { b"f" => N_F, b"s" => N_S, b"p" => N_P, b"i" => N_I, b"n" => N_N, b"c1" => N_C1, b"c2" => N_C2, b"ctl" => N_CTL, _ => 0 }
}
fn avalid6(n: u64) -> u64 { if n == N_S { 1000 } else { 0 } }
unsafe fn attr6(b: &mut [u8], n: u64) {
    let sz = if n == 1 { 4096 } else { SZ6[n as usize] as u64 };
    p64(b, 0, n); p64(b, 8, sz); p64(b, 16, (sz + 511) / 512);
    p32(b, 60, if n == 1 { 0o040755 } else { 0o100666 }); p32(b, 64, if n == 1 { 2 } else { 1 }); p32(b, 80, 4096);
}
unsafe fn notify6(fd: i32, code: i32, payload: &[u8]) {
    let mut m = [0u8; 96];
    let n = 16 + payload.len();
    p32(&mut m, 0, n as u32); p32(&mut m, 4, code as u32); p64(&mut m, 8, 0);
    m[16..n].copy_from_slice(payload);
    write(fd, m.as_ptr(), n);
}

unsafe fn daemon6(fd: i32) -> ! {
    static mut REQ: [u8; 70000] = [0; 70000];
    static mut OUT: [u8; 70000] = [0; 70000];
    let m = b"hello copy range"; BUF6[N_C1 as usize][..m.len()].copy_from_slice(m); SZ6[N_C1 as usize] = m.len();
    loop {
        let n = read(fd, (&raw mut REQ).cast::<u8>(), 70000);
        if n < 40 { exit(0); }
        let rq = &REQ[..n as usize];
        let op = u32at(rq, 4); let uniq = u64at(rq, 8); let node = u64at(rq, 16);
        let body = &rq[40..];
        let out = &mut *(&raw mut OUT);
        let mut err: i32 = 0; let mut blen = 0usize;
        match op {
            26 => { p32(&mut out[16..], 0, 7); p32(&mut out[16..], 4, 40); p32(&mut out[16..], 8, 65536); p32(&mut out[16..], 12, 0); p32(&mut out[16..], 20, 65536); blen = 64; }
            2 | 36 | 42 => continue,
            1 => {
                let t = node6(&body[..body.len() - 1]);
                if node != 1 || t == 0 { err = -2; } else {
                    for x in out[16..16 + 128].iter_mut() { *x = 0; }
                    p64(&mut out[16..], 0, t); p64(&mut out[16..], 16, 1000); p64(&mut out[16..], 24, avalid6(t));
                    attr6(&mut out[16 + 40..], t); blen = 128;
                }
            }
            3 => {
                if node == N_F { ST6[0] = if u32at(body, 0) & 1 != 0 { u64at(body, 8) } else { 0xdead_beef }; }
                p64(&mut out[16..], 0, avalid6(node)); attr6(&mut out[32..], node); blen = 16 + 88;
            }
            4 => {
                let valid = u32at(body, 0);
                if node == N_F {
                    let fh = if valid & 64 != 0 { u64at(body, 8) } else { 0xdead_beef };
                    ST6[1] = fh;
                    if valid & 1 != 0 { ST6[8] = fh; }
                    if valid & 6 != 0 { ST6[9] = fh; }
                    if valid & 48 != 0 { ST6[10] = fh; }
                }
                if valid & 8 != 0 && node >= 2 {
                    let s = (u64at(body, 16) as usize).min(256);
                    let w = node as usize;
                    if s > SZ6[w] { for i in SZ6[w]..s { BUF6[w][i] = 0; } }
                    SZ6[w] = s;
                }
                p64(&mut out[16..], 0, avalid6(node)); attr6(&mut out[32..], node); blen = 16 + 88;
            }
            14 => { p64(&mut out[16..], 0, 100 + node); p32(&mut out[16..], 8, if node == N_CTL || node == N_P { 1 } else { 0 }); blen = 16; }
            27 => { p64(&mut out[16..], 0, 1); blen = 16; }
            15 => {
                let (off, sz) = (u64at(body, 8) as usize, u32at(body, 16) as usize);
                if node == N_CTL {
                    if off == 0 { for i in 0..11 { p64(&mut out[16..], i * 8, ST6[i]); } blen = 88.min(sz); }
                } else if node >= 2 && (node as usize) < N6 {
                    let e = SZ6[node as usize].min(off + sz);
                    if off < e { out[16..16 + e - off].copy_from_slice(&BUF6[node as usize][off..e]); blen = e - off; }
                }
            }
            16 => {
                let (off, sz) = (u64at(body, 8) as usize, u32at(body, 16) as usize);
                let data = &body[40..40 + sz];
                if node == N_CTL {
                    match data.first() {
                        Some(b'R') => { READY6 = true; let mut h = [0u8; 8]; p64(&mut h, 0, 100 + N_P); notify6(fd, 1, &h); }
                        Some(b'N') => { NOCOPY6 = true; }
                        Some(b'U') => { READY6 = false; }
                        Some(b'S') => {
                            let mut h = [0u8; 44]; p64(&mut h, 0, N_S); p64(&mut h, 8, 100); p32(&mut h, 16, 20);
                            for i in 0..20 { h[24 + i] = b'a' + i as u8; }
                            notify6(fd, 4, &h);
                        }
                        _ => {}
                    }
                } else if node >= 2 && (node as usize) < N6 {
                    let w = node as usize;
                    if off + sz > 256 { err = -27; } else {
                        BUF6[w][off..off + sz].copy_from_slice(data);
                        if off + sz > SZ6[w] { SZ6[w] = off + sz; }
                    }
                }
                if err == 0 { p32(&mut out[16..], 0, sz as u32); blen = 8; }
            }
            40 => { // POLL
                ST6[7] += 1; ST6[2] = u32at(body, 16) as u64;
                p32(&mut out[16..], 0, if READY6 { 1 } else { 0 }); blen = 8;
            }
            39 => { // IOCTL
                if node == N_N { ST6[4] += 1; err = -38; } else {
                    ST6[3] += 1;
                    let (cmd, insz, outsz) = (u32at(body, 12), u32at(body, 24) as usize, u32at(body, 28) as usize);
                    let _ = cmd;
                    p32(&mut out[16..], 0, 42);
                    for k in 0..outsz { out[32 + k] = if k < insz { body[32 + k].wrapping_add(1) } else { 0 }; }
                    blen = 16 + outsz;
                }
            }
            47 => { // COPY_FILE_RANGE
                if NOCOPY6 { ST6[6] += 1; err = -38; } else {
                    let (offi, dst, offo, len) = (u64at(body, 8) as usize, u64at(body, 16) as usize, u64at(body, 32) as usize, u64at(body, 40) as usize);
                    let s = node as usize;
                    let k = len.min(SZ6[s].saturating_sub(offi)).min(256usize.saturating_sub(offo));
                    for i in 0..k { BUF6[dst][offo + i] = BUF6[s][offi + i]; }
                    if offo + k > SZ6[dst] { SZ6[dst] = offo + k; }
                    ST6[5] += 1;
                    p32(&mut out[16..], 0, k as u32); blen = 8;
                }
            }
            17 => { p64(&mut out[16..], 0, 100); p64(&mut out[16..], 8, 50); p64(&mut out[16..], 16, 50); p32(&mut out[16..], 40, 4096); p32(&mut out[16..], 44, 255); blen = 80; }
            28 | 25 | 18 | 20 | 29 | 30 => {}
            _ => err = -38,
        }
        p32(out, 0, (16 + blen) as u32); p32(out, 4, err as u32); p64(out, 8, uniq);
        write(fd, out.as_ptr(), 16 + blen);
    }
}

unsafe fn path6(buf: &mut [u8; 80], name: &[u8]) -> *const u8 {
    buf[..M6.len()].copy_from_slice(M6); buf[M6.len()] = b'/';
    buf[M6.len() + 1..M6.len() + 1 + name.len()].copy_from_slice(name); buf[M6.len() + 1 + name.len()] = 0;
    buf.as_ptr()
}
unsafe fn open6(name: &[u8], fl: i32) -> i32 { let mut p = [0u8; 80]; open(path6(&mut p, name), fl, 0) }
unsafe fn ctl6(c: u8) { let f = open6(b"ctl", O_WRONLY); if f >= 0 { write(f, &c as *const u8, 1); close(f); } }
/// The daemon's counters (see `ST6`).
unsafe fn stats6() -> [u64; 11] {
    let mut b = [0u8; 88];
    let f = open6(b"ctl", O_RDONLY);
    if f >= 0 { syscall4(nr6::PREAD64, f as usize, b.as_mut_ptr() as usize, 88, 0); close(f); }
    let mut s = [0u64; 11];
    for i in 0..11 { s[i] = u64at(&b, i * 8); }
    s
}
unsafe fn fstat_size(fd: i32) -> i64 {
    let mut st = [0u8; 256];
    if syscall2(nr6::FSTAT, fd as usize, st.as_mut_ptr() as usize) < 0 { return -1; }
    u64at(&st, 48) as i64
}
unsafe fn now_ms() -> i64 { let mut ts = leandros_libc::timespec { tv_sec: 0, tv_nsec: 0 }; clock_gettime(1, &mut ts); ts.tv_sec * 1000 + ts.tv_nsec / 1_000_000 }
/// ppoll one descriptor for POLLIN: (return, revents).
unsafe fn poll_in(fd: i32, ms: i64) -> (isize, u16) {
    let mut pf = [0u8; 8];
    pf[0..4].copy_from_slice(&fd.to_le_bytes()); pf[4..6].copy_from_slice(&1u16.to_le_bytes());
    let ts = leandros_libc::timespec { tv_sec: ms / 1000, tv_nsec: (ms % 1000) * 1_000_000 };
    let r = syscall4(nr6::PPOLL, pf.as_mut_ptr() as usize, 1, &ts as *const _ as usize, 0);
    (r, u16::from_le_bytes([pf[6], pf[7]]))
}
unsafe fn cfr(fi: i32, fo: i32, len: usize) -> isize {
    leandros_libc::syscall::syscall6(nr6::CFR, fi as usize, 0, fo as usize, 0, len, 0)
}

pub unsafe fn phase6() {
    let fd = open(b"/dev/fuse\0".as_ptr(), O_RDWR, 0);
    if fd < 0 { verdict(b"fuse6_open_dev", false); return; }
    let mut mp = [0u8; 80]; mp[..M6.len()].copy_from_slice(M6);
    mkdir(mp.as_ptr(), 0o755);
    let dpid = fork();
    if dpid == 0 { daemon6(fd); }
    let mut opts = *b"fd=000,rootmode=40000,user_id=0,group_id=0,allow_other\0";
    opts[3] = b'0' + (fd / 100 % 10) as u8; opts[4] = b'0' + (fd / 10 % 10) as u8; opts[5] = b'0' + (fd % 10) as u8;
    let r = mount(b"fuse6fs\0".as_ptr(), mp.as_ptr(), b"fuse.fuse6fs\0".as_ptr(), 2, opts.as_ptr());
    close(fd);
    verdict(b"fuse6_mount", r == 0);
    if r != 0 { kill_child(dpid); return; }

    // fstat and ftruncate through an open file carry its handle (fh = 100 + node).
    {
        let f = open6(b"f", O_RDWR);
        let sz = fstat_size(f);
        let s = stats6();
        verdict(b"fuse6_fstat_passes_fh", f >= 0 && sz == 0 && s[0] == 100 + N_F);
        let t = syscall2(nr6::FTRUNCATE, f as usize, 100);
        let s = stats6();
        verdict(b"fuse6_ftruncate_passes_fh", t == 0 && s[1] == 100 + N_F && fstat_size(f) == 100);
        // fchmod, fchown and futimens carry it too.
        let m = fchmod(f, 0o600);
        verdict(b"fuse6_fchmod_passes_fh", m == 0 && stats6()[8] == 100 + N_F);
        let o = fchown(f, 0, 0);
        verdict(b"fuse6_fchown_passes_fh", o == 0 && stats6()[9] == 100 + N_F);
        let ts: [i64; 4] = [1_000_000, 0, 2_000_000, 0];
        let u = syscall4(nr6::UTIMENSAT, f as usize, 0, ts.as_ptr() as usize, 0);
        verdict(b"fuse6_futimens_passes_fh", u == 0 && stats6()[10] == 100 + N_F);
        close(f);
    }

    // poll is the daemon's: not ready, then blocked until the daemon's NOTIFY_POLL.
    {
        let p = open6(b"p", O_RDONLY);
        let (r0, _) = poll_in(p, 0);
        verdict(b"fuse6_poll_not_ready", p >= 0 && r0 == 0);
        let cp = fork();
        if cp == 0 { usleep(400_000); ctl6(b'R'); exit(0); }
        let t0 = now_ms();
        let (r1, ev) = poll_in(p, 5000);
        let dt = now_ms() - t0;
        if !(r1 == 1 && ev & 1 != 0 && dt >= 250 && dt < 3000) { say(b"  poll r="); num(r1 as i64); say(b" dt="); num(dt); say(b"\n"); }
        verdict(b"fuse6_poll_blocks_until_notify", r1 == 1 && ev & 1 != 0 && dt >= 250 && dt < 3000);
        let mut st = 0i32; wait4(cp, &mut st, 0, core::ptr::null_mut());
        let s = stats6();
        
        verdict(b"fuse6_poll_asks_for_notify", s[2] & 1 == 1 && s[7] >= 2 && s[7] <= 4); // few POLL requests over the block: no self-wake spin
        let (r2, _) = poll_in(p, 0);
        verdict(b"fuse6_poll_ready_after", r2 == 1);
        close(p);
    }

    // restricted ioctl: _IOWR('F', 1, [u8; 8]); a daemon without IOCTL gives ENOTTY, asked once.
    {
        let cmd: usize = 0xC008_4601;
        let i = open6(b"i", O_RDWR);
        let mut buf = [1u8, 2, 3, 4, 5, 6, 7, 8];
        let r = syscall3(nr6::IOCTL, i as usize, cmd, buf.as_mut_ptr() as usize);
        verdict(b"fuse6_ioctl_roundtrip", r == 42 && buf == [2, 3, 4, 5, 6, 7, 8, 9] && stats6()[3] == 1);
        // A kernel address as the argument buffer: EFAULT before the daemon is asked, and the kernel is still here.
        let rk = syscall3(nr6::IOCTL, i as usize, cmd, 0xffff_8000_0000_0000usize);
        let rk2 = syscall3(nr6::IOCTL, i as usize, cmd, 0xffff_ffff_8000_0000usize);
        verdict(b"fuse6_ioctl_kernel_addr_efault", rk == -14 && rk2 == -14 && stats6()[3] == 1);
        close(i);
        let n = open6(b"n", O_RDWR);
        let r1 = syscall3(nr6::IOCTL, n as usize, cmd, buf.as_mut_ptr() as usize);
        let r2 = syscall3(nr6::IOCTL, n as usize, cmd, buf.as_mut_ptr() as usize);
        verdict(b"fuse6_ioctl_enosys_enotty_once", r1 == -25 && r2 == -25 && stats6()[4] == 1);
        close(n);
    }

    // copy_file_range: the daemon copies; after its ENOSYS the read/write loop does, and the daemon is not asked again.
    {
        let a = open6(b"c1", O_RDONLY);
        let b = open6(b"c2", O_RDWR);
        let r = cfr(a, b, 16);
        let mut rb = [0u8; 32];
        let n = syscall4(nr6::PREAD64, b as usize, rb.as_mut_ptr() as usize, 32, 0);
        verdict(b"fuse6_copy_file_range_uses_daemon", r == 16 && n == 16 && &rb[..16] == b"hello copy range" && stats6()[5] == 1);
        ctl6(b'N');
        let a2 = open6(b"c1", O_RDONLY);
        let b2 = open6(b"c2", O_RDWR);
        syscall2(nr6::FTRUNCATE, b2 as usize, 0);
        let r1 = cfr(a2, b2, 16);
        let (a3, b3) = (open6(b"c1", O_RDONLY), open6(b"c2", O_RDWR));
        let r2 = cfr(a3, b3, 16);
        close(a3); close(b3);
        let mut rb2 = [0u8; 32];
        let n2 = syscall4(nr6::PREAD64, b2 as usize, rb2.as_mut_ptr() as usize, 32, 0);
        let s = stats6();
        verdict(b"fuse6_copy_enosys_falls_back_once", r1 == 16 && r2 == 16 && n2 == 16 && &rb2[..16] == b"hello copy range" && s[6] == 1 && s[5] == 1);
        close(a); close(b); close(a2); close(b2);
    }

    // NOTIFY_STORE past the end of the file extends its size (attributes stay cached).
    {
        let before = stat_mode_size(b"/tmp/fusemnt6/s\0").map(|x| x.1);
        ctl6(b'S');
        let after = stat_mode_size(b"/tmp/fusemnt6/s\0").map(|x| x.1);
        verdict(b"fuse6_notify_store_extends_size", before == Some(0) && after == Some(120));
    }

    // poll(fd, 0) of a file that answered not-ready asks the daemon again; a daemon that dies under a parked ppoll gives POLLERR.
    {
        ctl6(b'U');
        let p = open6(b"p", O_RDONLY);
        let n0 = stats6()[7];
        let (r0, _) = poll_in(p, 0);
        let (r1, _) = poll_in(p, 0);
        let n1 = stats6()[7];
        verdict(b"fuse6_poll_zero_reasks_daemon", r0 == 0 && r1 == 0 && n1 >= n0 + 2);
        let cp = fork();
        if cp == 0 { usleep(300_000); syscall2(SYS_KILL, dpid as usize, 9); exit(0); }
        let t0 = now_ms();
        let (r2, ev) = poll_in(p, 5000);
        let dt = now_ms() - t0;
        if !(dt < 1500) { say(b"  deathpoll r="); num(r2 as i64); say(b" dt="); num(dt); say(b"\n"); }
        verdict(b"fuse6_daemon_death_wakes_poller", dt < 1500 && (r2 < 0 || (r2 == 1 && ev & 8 != 0)));
        let mut st = 0i32; wait4(cp, &mut st, 0, core::ptr::null_mut());
        close(p);
    }

    let mut um = -1;
    for _ in 0..40 { um = umount2(mp.as_ptr(), 0); if um == 0 { break; } usleep(100_000); }
    verdict(b"fuse6_umount", um == 0);
    kill_child(dpid);
}
