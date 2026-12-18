//! Phase 7: lane fusefifo. A FUSE FIFO is a kernel-local pipe: FUSE_MKNOD with S_IFIFO creates the inode,
//! every open of it is served by the VFS (the daemon sees no OPEN/READ/WRITE for it). One FIFO has a small
//! node id, one a node id above 2^32 (a daemon may hand out any 64-bit id).
use super::*;

#[cfg(target_arch = "x86_64")] const SYS_MKNODAT7: usize = 259;
#[cfg(target_arch = "aarch64")] const SYS_MKNODAT7: usize = 33;
const M7: &[u8] = b"/tmp/fusemnt7";
const N_PF: u64 = 3;
const N_PBIG: u64 = (1 << 32) | 5;
const N_CTL7: u64 = 2;
static mut MADE: [bool; 2] = [false; 2];
/// Requests that reached the daemon for a FIFO node: OPEN, READ, WRITE.
static mut FIFO_IO: u64 = 0;
static mut MKNODS: u64 = 0;

fn node7(name: &[u8]) -> u64 {
    unsafe {
        match name {
            b"ctl" => N_CTL7,
            b"pf" if MADE[0] => N_PF,
            b"pbig" if MADE[1] => N_PBIG,
            _ => 0,
        }
    }
}
unsafe fn attr7(b: &mut [u8], n: u64) {
    p64(b, 0, n & 0xffff_ffff); p64(b, 8, if n == N_CTL7 { 16 } else { 0 });
    let (mode, nl) = if n == 1 { (0o040755, 2) } else if n == N_CTL7 { (0o100666, 1) } else { (0o010666, 1) };
    p32(b, 60, mode); p32(b, 64, nl); p32(b, 80, 4096);
}

unsafe fn daemon7(fd: i32) -> ! {
    static mut REQ: [u8; 70000] = [0; 70000];
    static mut OUT: [u8; 70000] = [0; 70000];
    loop {
        let n = read(fd, REQ.as_mut_ptr(), REQ.len());
        if n < 40 { exit(0); }
        let rq = &REQ[..n as usize];
        let op = u32at(rq, 4); let uniq = u64at(rq, 8); let node = u64at(rq, 16);
        let body = &rq[40..];
        let out = &mut OUT;
        let mut err: i32 = 0; let mut blen = 0usize;
        match op {
            26 => { p32(&mut out[16..], 0, 7); p32(&mut out[16..], 4, 40); p32(&mut out[16..], 8, 65536); p32(&mut out[16..], 12, 0); p32(&mut out[16..], 20, 65536); blen = 64; }
            2 | 36 | 42 => continue,
            1 => {
                let t = node7(&body[..body.len() - 1]);
                if node != 1 || t == 0 { err = -2; } else {
                    for x in out[16..16 + 128].iter_mut() { *x = 0; }
                    p64(&mut out[16..], 0, t); p64(&mut out[16..], 16, 1000); p64(&mut out[16..], 24, 1000);
                    attr7(&mut out[16 + 40..], t); blen = 128;
                }
            }
            8 => { // MKNOD: mode, rdev, umask, pad, name
                let (mode, name) = (u32at(body, 0), &body[16..body.len() - 1]);
                MKNODS += 1;
                if node != 1 || mode & 0o170000 != 0o010000 { err = -22; } else {
                    let t = match name { b"pf" => { MADE[0] = true; N_PF } b"pbig" => { MADE[1] = true; N_PBIG } _ => 0 };
                    if t == 0 { err = -22; } else {
                        for x in out[16..16 + 128].iter_mut() { *x = 0; }
                        p64(&mut out[16..], 0, t); p64(&mut out[16..], 16, 1000); p64(&mut out[16..], 24, 1000);
                        attr7(&mut out[16 + 40..], t); blen = 128;
                    }
                }
            }
            3 => { p64(&mut out[16..], 0, 1000); attr7(&mut out[32..], node); blen = 16 + 88; }
            14 | 27 => {
                if node == N_PF || node == N_PBIG { FIFO_IO += 1; }
                p64(&mut out[16..], 0, 100 + node); blen = 16;
            }
            15 => {
                if node == N_PF || node == N_PBIG { FIFO_IO += 1; }
                if node == N_CTL7 && u64at(body, 8) == 0 { p64(&mut out[16..], 0, FIFO_IO); p64(&mut out[16..], 8, MKNODS); blen = 16; }
            }
            16 => { if node == N_PF || node == N_PBIG { FIFO_IO += 1; } err = -22; }
            17 => { p64(&mut out[16..], 0, 100); p64(&mut out[16..], 8, 50); p64(&mut out[16..], 16, 50); p32(&mut out[16..], 40, 4096); p32(&mut out[16..], 44, 255); blen = 80; }
            28 | 25 | 18 | 29 | 38 => {}
            _ => err = -38,
        }
        p32(out, 0, (16 + blen) as u32); p32(out, 4, err as u32); p64(out, 8, uniq);
        write(fd, out.as_ptr(), 16 + blen);
    }
}

unsafe fn path7(buf: &mut [u8; 80], name: &[u8]) -> *const u8 {
    buf[..M7.len()].copy_from_slice(M7); buf[M7.len()] = b'/';
    buf[M7.len() + 1..M7.len() + 1 + name.len()].copy_from_slice(name); buf[M7.len() + 1 + name.len()] = 0;
    buf.as_ptr()
}
#[cfg(target_arch = "x86_64")] const SYS_OPENAT7: usize = 257;
#[cfg(target_arch = "aarch64")] const SYS_OPENAT7: usize = 56;
/// Raw openat: a negative errno on failure (the libc wrapper folds it to -1).
unsafe fn open7(name: &[u8], fl: i32) -> i32 { let mut p = [0u8; 80]; syscall4(SYS_OPENAT7, AT_FDCWD as usize, path7(&mut p, name) as usize, fl as usize, 0) as i32 }
unsafe fn mkfifo7(name: &[u8]) -> isize { let mut p = [0u8; 80]; syscall4(SYS_MKNODAT7, AT_FDCWD as usize, path7(&mut p, name) as usize, 0o010644, 0) }
/// (FIFO-node requests, MKNODs seen) from the daemon.
unsafe fn ctl7() -> (u64, u64) {
    let mut b = [0u8; 16];
    let f = open7(b"ctl", O_RDONLY);
    if f >= 0 { read(f, b.as_mut_ptr(), 16); close(f); }
    (u64at(&b, 0), u64at(&b, 8))
}

unsafe fn one_fifo(name: &[u8], tag: [&[u8]; 6]) {
    let mut p = [0u8; 80];
    let r = mkfifo7(name);
    verdict(tag[0], r == 0);
    path7(&mut p, name);
    let st = stat_mode_size(&p[..M7.len() + 2 + name.len()]);
    verdict(tag[1], st.map_or(false, |s| s.0 & 0o170000 == 0o010000));
    // A write-only non-blocking open with no reader: ENXIO (never reaches the daemon).
    let w = open7(name, O_WRONLY | 0o4000);
    if w != -6 { say(b"  wronly nb open="); num(w as i64); say(b"\n"); }
    verdict(tag[2], w == -6);
    if w >= 0 { close(w); }
    // Writer and reader processes exchange data.
    let cp = fork();
    if cp == 0 {
        let w = open7(name, O_WRONLY);
        if w < 0 { exit(2); }
        let m = b"fifo through fuse";
        let n = write(w, m.as_ptr(), m.len());
        close(w);
        exit(if n == m.len() as isize { 0 } else { 3 });
    }
    let r = open7(name, O_RDONLY);
    if r < 0 { say(b"  rd open="); num(r as i64); say(b"\n"); }
    let mut buf = [0u8; 64];
    let n = if r >= 0 { read(r, buf.as_mut_ptr(), 64) } else { -1 };
    if r >= 0 { close(r); }
    let mut ws = 0i32; wait4(cp, &mut ws, 0, core::ptr::null_mut());
    verdict(tag[3], n == 17 && &buf[..17] == b"fifo through fuse" && ws == 0);
    // With a reader holding the FIFO open, a non-blocking write-only open succeeds.
    let r2 = open7(name, O_RDONLY | 0o4000);
    let w2 = open7(name, O_WRONLY | 0o4000);
    let m = b"nb";
    let n2 = if w2 >= 0 { write(w2, m.as_ptr(), 2) } else { -1 };
    let mut b2 = [0u8; 8];
    let n3 = if r2 >= 0 { read(r2, b2.as_mut_ptr(), 8) } else { -1 };
    verdict(tag[4], r2 >= 0 && w2 >= 0 && n2 == 2 && n3 == 2 && &b2[..2] == b"nb");
    if r2 >= 0 { close(r2); }
    if w2 >= 0 { close(w2); }
    verdict(tag[5], ctl7().0 == 0);
}

pub unsafe fn phase7() {
    let fd = open(b"/dev/fuse\0".as_ptr(), O_RDWR, 0);
    if fd < 0 { verdict(b"fuse7_open_dev", false); return; }
    let mut mp = [0u8; 80]; mp[..M7.len()].copy_from_slice(M7);
    mkdir(mp.as_ptr(), 0o755);
    let dpid = fork();
    if dpid == 0 { daemon7(fd); }
    let mut opts = *b"fd=000,rootmode=40000,user_id=0,group_id=0,allow_other\0";
    opts[3] = b'0' + (fd / 100 % 10) as u8; opts[4] = b'0' + (fd / 10 % 10) as u8; opts[5] = b'0' + (fd % 10) as u8;
    let r = mount(b"fuse7fs\0".as_ptr(), mp.as_ptr(), b"fuse.fuse7fs\0".as_ptr(), 2, opts.as_ptr());
    close(fd);
    verdict(b"fuse7_mount", r == 0);
    if r != 0 { kill_child(dpid); return; }

    one_fifo(b"pf", [b"fuse7_mkfifo", b"fuse7_stat_is_fifo", b"fuse7_wronly_nonblock_enxio", b"fuse7_writer_reader_exchange", b"fuse7_nonblock_with_reader", b"fuse7_daemon_sees_no_fifo_io"]);
    one_fifo(b"pbig", [b"fuse7_big_mkfifo", b"fuse7_big_stat_is_fifo", b"fuse7_big_wronly_nonblock_enxio", b"fuse7_big_writer_reader_exchange", b"fuse7_big_nonblock_with_reader", b"fuse7_big_daemon_sees_no_fifo_io"]);
    verdict(b"fuse7_both_mknods_reached_daemon", ctl7().1 == 2);

    let mut um = -1;
    for _ in 0..40 { um = umount2(mp.as_ptr(), 0); if um == 0 { break; } usleep(100_000); }
    verdict(b"fuse7_umount", um == 0);
    kill_child(dpid);
}
