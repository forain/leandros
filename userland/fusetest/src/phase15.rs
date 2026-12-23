//! Phase 15: a daemon writes the file through the mount while it answers an open of it with O_TRUNC. The open must not make
//! that write wait: with FUSE_ATOMIC_O_TRUNC (the OPEN itself truncates) and without (a SETATTR follows).
use super::*;
use super::phase8::wait_ms;

const M13: &[u8] = b"/tmp/fusemnt13\0";
const FILE: &[u8] = b"/tmp/fusemnt13/f\0";

/// The root holds the empty file "f" (node 2). The first OPEN of it is answered by a child that has written the file before.
unsafe fn daemon15(fd: i32, init: u32) -> ! {
    static mut REQ: [u8; 70000] = [0; 70000];
    static mut OUT: [u8; 256] = [0; 256];
    let at = |b: &mut [u8], n: u64| { p64(b, 0, n); p32(b, 60, if n == 1 { 0o040755 } else { 0o100644 }); p32(b, 64, 1); p32(b, 80, 4096); };
    let mut opens = 0;
    loop {
        let n = read(fd, (&raw mut REQ).cast::<u8>(), 70000);
        if n < 40 { exit(0); }
        let rq = &REQ[..n as usize];
        let (op, uniq, node) = (u32at(rq, 4), u64at(rq, 8), u64at(rq, 16));
        let out = &mut *(&raw mut OUT);
        for x in out.iter_mut() { *x = 0; }
        let (mut err, mut blen) = (0i32, 0usize);
        let mut writer = false;
        match op {
            26 => { p32(&mut out[16..], 0, 7); p32(&mut out[16..], 4, 31); p32(&mut out[16..], 8, 65536); p32(&mut out[16..], 12, init); p32(&mut out[16..], 20, 65536); blen = 64; }
            2 | 36 | 42 => continue,
            1 => if node == 1 && &rq[40..] == b"f\0" { p64(&mut out[16..], 0, 2); p64(&mut out[16..], 16, 1000); p64(&mut out[16..], 24, 1000); at(&mut out[56..], 2); blen = 128; } else { err = -2; },
            3 | 4 => { p64(&mut out[16..], 0, 1000); at(&mut out[32..], node); blen = 104; }
            16 => { p32(&mut out[16..], 0, u32at(rq, 40 + 16)); blen = 8; }
            14 => { opens += 1; writer = opens == 1; p64(&mut out[16..], 0, opens); blen = 16; }
            27 => { p64(&mut out[16..], 0, 1); blen = 16; }
            17 => { p32(&mut out[16..], 40, 4096); p32(&mut out[16..], 44, 255); blen = 80; }
            28 | 25 | 18 | 29 | 38 => {}
            _ => err = -38,
        }
        p32(out, 0, (16 + blen) as u32); p32(out, 4, err as u32); p64(out, 8, uniq);
        if writer {
            if fork() != 0 { continue; }
            let w = open(FILE.as_ptr(), O_WRONLY, 0);
            let ok = w >= 0 && write(w, b"x".as_ptr(), 1) == 1;
            close(w);
            if !ok { p32(out, 0, 16); p32(out, 4, -5i32 as u32); blen = 0; }
            write(fd, out.as_ptr(), 16 + blen);
            exit(0);
        }
        write(fd, out.as_ptr(), 16 + blen);
    }
}

pub unsafe fn phase15() {
    mkdir(M13.as_ptr(), 0o755);
    for (name, init) in [(&b"open_trunc_daemon_writes"[..], 0), (b"open_atomic_trunc_daemon_writes", 1 << 3)] {
        let dev = open(b"/dev/fuse\0".as_ptr(), O_RDWR, 0);
        let dp = fork();
        if dp == 0 { daemon15(dev, init); }
        let mut opts = *b"fd=000,rootmode=40000,user_id=0,group_id=0,allow_other\0";
        opts[3] = b'0' + (dev / 100 % 10) as u8; opts[4] = b'0' + (dev / 10 % 10) as u8; opts[5] = b'0' + (dev % 10) as u8;
        let m = mount(b"self13\0".as_ptr(), M13.as_ptr(), b"fuse.self13\0".as_ptr(), 0, opts.as_ptr());
        close(dev);
        let p = fork();
        if p == 0 { let f = open(FILE.as_ptr(), O_WRONLY | O_TRUNC, 0); exit(if f >= 0 { 0 } else { get_errno() as i32 }); }
        let r = wait_ms(p, 10_000);
        say(b"  mount="); num(m as i64); say(b" open="); num(r as i64); say(b" (-1: still waiting)\n");
        if r == -1 { syscall2(SYS_KILL, p as usize, 9); wait_ms(p, 3000); }
        kill_child(dp);
        for _ in 0..40 { if umount2(M13.as_ptr(), 0) == 0 { break; } usleep(100_000); }
        verdict(name, m == 0 && r == 0);
    }
}
