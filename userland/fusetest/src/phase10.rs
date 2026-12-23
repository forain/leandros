//! Phase 10: a loop device on a file of a FUSE mount whose daemon stops answering GETATTR. A call that needs the size of
//! the file waits, but nobody else does: the device still answers, the waiting call can be killed, and afterwards
//! nothing keeps the mount busy.
use super::*;
use super::phase8::wait_ms;

const M10: &[u8] = b"/tmp/fusemnt10\0";
const SET_FD: usize = 0x4C00;
const CLR_FD: usize = 0x4C01;
const SET_CAPACITY: usize = 0x4C07;
const GET_FREE: usize = 0x4C82;
const SIZE: u64 = 65536;

/// The file "img" (node 2) of 64 KiB of 'F'. While `*hang` is 1, a GETATTR of it gets no answer.
unsafe fn daemon10(fd: i32, hang: *const u8) -> ! {
    static mut REQ: [u8; 70000] = [0; 70000];
    static mut OUT: [u8; 70000] = [0; 70000];
    let at = |b: &mut [u8], n: u64| {
        p64(b, 0, n); p64(b, 8, if n == 2 { SIZE } else { 0 });
        p32(b, 60, if n == 1 { 0o040755 } else { 0o100644 }); p32(b, 64, 1); p32(b, 80, 4096);
    };
    loop {
        let n = read(fd, (&raw mut REQ).cast::<u8>(), 70000);
        if n < 40 { exit(0); }
        let rq = &REQ[..n as usize];
        let (op, uniq, node) = (u32at(rq, 4), u64at(rq, 8), u64at(rq, 16));
        let out = &mut *(&raw mut OUT);
        for x in out[..256].iter_mut() { *x = 0; }
        let (mut err, mut blen) = (0i32, 0usize);
        match op {
            26 => { p32(&mut out[16..], 0, 7); p32(&mut out[16..], 4, 31); p32(&mut out[16..], 8, 65536); p32(&mut out[16..], 20, 65536); blen = 64; }
            2 | 36 | 42 => continue,
            1 => if node == 1 && &rq[40..] == b"img\0" { p64(&mut out[16..], 0, 2); p64(&mut out[16..], 16, 1000); at(&mut out[56..], 2); blen = 128; } else { err = -2; },
            3 if node == 2 && core::ptr::read_volatile(hang) == 1 => continue,
            3 => { at(&mut out[32..], node); blen = 104; } // attributes that are never cached
            14 => { p64(&mut out[16..], 0, 1); p32(&mut out[16..], 8, 1); blen = 16; } // FOPEN_DIRECT_IO
            27 => { p64(&mut out[16..], 0, 1); blen = 16; }
            15 => {
                let (off, sz) = (u64at(rq, 48), u32at(rq, 56) as u64);
                blen = SIZE.saturating_sub(off).min(sz).min(65536) as usize;
                for x in out[16..16 + blen].iter_mut() { *x = b'F'; }
            }
            17 => { p32(&mut out[16..], 40, 4096); p32(&mut out[16..], 44, 255); blen = 80; }
            28 | 25 | 18 | 29 | 38 => {}
            _ => err = -38,
        }
        p32(out, 0, (16 + blen) as u32); p32(out, 4, err as u32); p64(out, 8, uniq);
        write(fd, out.as_ptr(), 16 + blen);
    }
}

unsafe fn child(f: impl FnOnce() -> i32) -> i32 { let p = fork(); if p == 0 { exit(f()); } p }

/// The next free loop device, open.
unsafe fn loop_open() -> i32 {
    let c = open(b"/dev/loop-control\0".as_ptr(), O_RDWR, 0);
    let n = ioctl(c, GET_FREE, 0);
    close(c);
    if n < 0 || n > 99 { return -1; }
    let mut p = *b"/dev/loop\0\0\0";
    let i = if n > 9 { p[9] = b'0' + (n / 10) as u8; 10 } else { 9 };
    p[i] = b'0' + (n % 10) as u8;
    open(p.as_ptr(), O_RDWR, 0)
}

pub unsafe fn phase10() {
    mkdir(M10.as_ptr(), 0o755);
    let hang = mmap(core::ptr::null_mut(), 4096, 3, 0x21, -1, 0); // shared, anonymous
    let dev = open(b"/dev/fuse\0".as_ptr(), O_RDWR, 0);
    let dp = fork();
    if dp == 0 { daemon10(dev, hang); }
    let mut opts = *b"fd=000,rootmode=40000,user_id=0,group_id=0,allow_other\0";
    opts[3] = b'0' + (dev / 100 % 10) as u8; opts[4] = b'0' + (dev / 10 % 10) as u8; opts[5] = b'0' + (dev % 10) as u8;
    let m = mount(b"loop10\0".as_ptr(), M10.as_ptr(), b"fuse.loop10\0".as_ptr(), 0, opts.as_ptr());
    close(dev);
    let f = open(b"/tmp/fusemnt10/img\0".as_ptr(), O_RDWR, 0);
    let l = loop_open();
    let bound = ioctl(l, SET_FD, f as usize);
    let l2 = loop_open();
    if m != 0 || f < 0 || l < 0 || l2 < 0 || bound != 0 { say(b"  setup errno="); num(get_errno() as i64); say(b"\n"); }

    core::ptr::write_volatile(hang, 1);
    let sizer = child(|| if ioctl(l, SET_CAPACITY, 0) == 0 { 0 } else { 1 });
    let binder = child(|| if ioctl(l2, SET_FD, f as usize) == 0 { 0 } else { 1 });
    let waits = wait_ms(sizer, 300) == -1 && wait_ms(binder, 1) == -1;
    let reader = child(|| { let mut b = [0u8; 512]; if read(l, b.as_mut_ptr(), 512) == 512 && b[0] == b'F' && b[511] == b'F' { 0 } else { 1 } });
    let answers = wait_ms(reader, 3000);
    syscall2(SYS_KILL, sizer as usize, 9);
    syscall2(SYS_KILL, binder as usize, 9);
    let died = wait_ms(sizer, 3000) != -1 && wait_ms(binder, 3000) != -1;
    core::ptr::write_volatile(hang, 0);
    say(b"  size calls wait="); num(waits as i64); say(b" read meanwhile="); num(answers as i64);
    say(b" killed="); num(died as i64); say(b"\n");
    verdict(b"loop_hung_getattr", bound == 0 && waits && answers == 0 && died);
    if answers == -1 { syscall2(SYS_KILL, reader as usize, 9); }

    let c = ioctl(l, CLR_FD, 0);
    close(l); close(l2); close(f);
    let u = umount2(M10.as_ptr(), 0);
    if u != 0 { say(b"  umount errno="); num(get_errno() as i64); say(b"\n"); }
    verdict(b"loop_killed_bind_leaves_no_reference", c == 0 && u == 0);
    kill_child(dp);
    if u != 0 { umount2(M10.as_ptr(), 2); }
    munmap(hang, 4096);
}
