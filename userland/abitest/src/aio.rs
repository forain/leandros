//! `abitest aio` — Linux AIO, on a kernel booted with `aio=1`. Without the option the calls are ENOSYS (`off`).

use super::{check, fork, printf, sc, waitpid, _exit, nr, EBADF, EFAULT, EINVAL, EOPNOTSUPP};
use crate::rt::raw_syscall;

extern "C" {
    fn pthread_create(t: *mut usize, attr: *const u8, f: extern "C" fn(*mut u8) -> *mut u8, arg: *mut u8) -> i32;
    fn pthread_join(t: usize, ret: *mut *mut u8) -> i32;
    fn signal(sig: i32, f: usize) -> usize;
    fn alarm(s: u32) -> u32;
    fn usleep(us: u32) -> i32;
}

#[cfg(target_arch = "x86_64")]
pub mod n {
    pub const SETUP: i64 = 206; pub const DESTROY: i64 = 207; pub const GETEVENTS: i64 = 208;
    pub const SUBMIT: i64 = 209; pub const CANCEL: i64 = 210; pub const PGETEVENTS: i64 = 333;
    pub const EVENTFD2: i64 = 290; pub const MUNMAP: i64 = 11;
}
#[cfg(target_arch = "aarch64")]
pub mod n {
    pub const SETUP: i64 = 0; pub const DESTROY: i64 = 1; pub const GETEVENTS: i64 = 4;
    pub const SUBMIT: i64 = 2; pub const CANCEL: i64 = 3; pub const PGETEVENTS: i64 = 292;
    pub const EVENTFD2: i64 = 19; pub const MUNMAP: i64 = 215;
}

const EINTR: i64 = -4;
const EAGAIN: i64 = -11;
const ENOSYS: i64 = -38;
const AT_FDCWD: i64 = -100;
const PREAD: u16 = 0;
const PWRITE: u16 = 1;
const FSYNC: u16 = 2;
const POLL: u16 = 5;
const PREADV: u16 = 7;
const PWRITEV: u16 = 8;

#[repr(C)]
#[derive(Clone, Copy)]
struct Iocb { data: u64, key: u32, rw: i32, code: u16, prio: i16, fd: u32, buf: u64, len: u64, off: i64, res2: u64, flags: u32, resfd: u32 }
#[repr(C)]
#[derive(Clone, Copy)]
struct Event { data: u64, obj: u64, res: i64, res2: i64 }
const NONE: Event = Event { data: 0, obj: 0, res: 0, res2: 0 };

fn cb(code: u16, fd: i64, buf: *const u8, len: usize, off: i64, data: u64) -> Iocb {
    Iocb { data, key: 77, rw: 0, code, prio: 0, fd: fd as u32, buf: buf as u64, len: len as u64, off, res2: 0, flags: 0, resfd: 0 }
}
unsafe fn sc6(n: i64, a: [i64; 6]) -> i64 { raw_syscall(n, a) }
unsafe fn setup(nr: i64) -> (i64, u64) { let mut c = 0u64; let r = sc(n::SETUP, nr, &mut c as *mut u64 as i64, 0, 0, 0); (r, c) }
unsafe fn submit(ctx: u64, c: &mut Iocb) -> i64 { let l = [c as *mut Iocb]; sc(n::SUBMIT, ctx as i64, 1, l.as_ptr() as i64, 0, 0) }
unsafe fn events(ctx: u64, min: i64, ev: &mut [Event], ms: i64) -> i64 {
    let t = [ms / 1000, ms % 1000 * 1_000_000];
    sc(n::GETEVENTS, ctx as i64, min, ev.len() as i64, ev.as_mut_ptr() as i64, if ms < 0 { 0 } else { t.as_ptr() as i64 })
}
/// Submit one operation and take its result.
unsafe fn one(ctx: u64, mut c: Iocb) -> i64 {
    let r = submit(ctx, &mut c);
    if r != 1 { return r - 1000; }
    let mut e = [NONE];
    if events(ctx, 1, &mut e, 1000) != 1 || e[0].data != c.data || e[0].obj != &c as *const Iocb as u64 { return -2000; }
    e[0].res
}
/// The number in /proc/sys/fs/aio-nr; -2 without the option.
unsafe fn in_use() -> i64 {
    let fd = sc(nr::OPENAT, AT_FDCWD, b"/proc/sys/fs/aio-nr\0".as_ptr() as i64, 0, 0, 0);
    if fd < 0 { return fd; }
    let mut b = [0u8; 24];
    let k = sc(nr::READ, fd, b.as_mut_ptr() as i64, 24, 0, 0);
    sc(nr::CLOSE, fd, 0, 0, 0, 0);
    b[..k.max(0) as usize].iter().take_while(|c| c.is_ascii_digit()).fold(0, |a, c| a * 10 + (c - b'0') as i64)
}
/// The threads of this process, from /proc/self/status.
pub unsafe fn threads() -> i64 {
    let fd = sc(nr::OPENAT, AT_FDCWD, b"/proc/self/status\0".as_ptr() as i64, 0, 0, 0);
    if fd < 0 { return fd; }
    let mut b = [0u8; 4096];
    let k = sc(nr::READ, fd, b.as_mut_ptr() as i64, 4096, 0, 0).max(0) as usize;
    sc(nr::CLOSE, fd, 0, 0, 0, 0);
    let Some(i) = b[..k].windows(8).position(|w| w == b"Threads:") else { return -1 };
    b[i + 8..k].iter().skip_while(|c| !c.is_ascii_digit()).take_while(|c| c.is_ascii_digit()).fold(0, |a, c| a * 10 + (c - b'0') as i64)
}
/// [`in_use`] once it is `want`, or after 2 s: an address space may go a little later than its last process is waited for.
unsafe fn settled(want: i64) -> i64 {
    for _ in 0..200 { if in_use() == want { break; } usleep(10_000); }
    in_use()
}
/// `abitest aionr`: what the program after an execve sees.
pub unsafe fn count() -> i32 { usleep(200_000); in_use().clamp(0, 255) as i32 }

pub unsafe fn off() {
    if in_use() >= 0 { return; }
    check(b"io_setup without aio=1\0", setup(8).0, ENOSYS);
    check(b"io_submit without aio=1\0", sc(n::SUBMIT, 0, 0, 0, 0, 0), ENOSYS);
}

extern "C" fn waiter(p: *mut u8) -> *mut u8 { unsafe { let mut e = [NONE]; events(p as u64, 1, &mut e, 10_000) as *mut u8 } }
extern "C" fn on_alarm(_: i32) {}

/// Reads and writes with O_DIRECT are done by threads of the process, several at once.
unsafe fn direct(ctx: u64) {
    #[cfg(target_arch = "x86_64")]
    const O_DIRECT: i64 = 0o40000;
    #[cfg(target_arch = "aarch64")]
    const O_DIRECT: i64 = 0o200000;
    let path = b"/root/abitest-aio\0";
    let fd = sc(nr::OPENAT, AT_FDCWD, path.as_ptr() as i64, 0o1102 | O_DIRECT, 0o600, 0);
    check(b"O_DIRECT: open\0", (fd >= 0) as i64, 1);
    if fd < 0 { return; }
    let m = sc6(nr::MMAP, [0, 6 * 4096, 3, 0x22, -1, 0]) as *mut u8;
    for i in 0..3 * 4096 { m.add(i).write_volatile((i / 4096) as u8 + 1); }
    let mut c = [0, 1, 2].map(|i| cb(PWRITE, fd, m.add(i * 4096), 4096, i as i64 * 4096, i as u64));
    let mut e = [NONE; 4];
    let mut all = |c: &mut [Iocb; 3]| {
        let l = [&mut c[0] as *mut Iocb, &mut c[1], &mut c[2]];
        let r = sc(n::SUBMIT, ctx as i64, 3, l.as_ptr() as i64, 0, 0);
        if r != 3 { return r; }
        let mut got = 0;
        while got < 3 { let r = events(ctx, 1, &mut e, 10_000); if r <= 0 { break; } for x in &e[..r as usize] { if x.res == 4096 { got += 1; } else { return x.res; } } }
        got
    };
    check(b"O_DIRECT: three writes\0", all(&mut c), 3);
    check(b"O_DIRECT: threads of the process do them\0", (threads() > 1) as i64, 1);
    for (i, c) in c.iter_mut().enumerate() { *c = cb(PREAD, fd, m.add((3 + i) * 4096), 4096, i as i64 * 4096, i as u64); }
    check(b"O_DIRECT: three reads\0", all(&mut c), 3);
    check(b"O_DIRECT: the bytes\0", (0..3 * 4096).all(|i| m.add(3 * 4096 + i).read_volatile() == (i / 4096) as u8 + 1) as i64, 1);
    // Closed at once after the call: the operation has a file of its own.
    submit(ctx, &mut c[0]);
    sc(nr::CLOSE, fd, 0, 0, 0, 0);
    let r = events(ctx, 1, &mut e, 10_000);
    check(b"O_DIRECT: close after the call\0", if r == 1 { e[0].res } else { r }, 4096);
    sc(n::MUNMAP, m as i64, 6 * 4096, 0, 0, 0);
    sc(nr::UNLINKAT, AT_FDCWD, path.as_ptr() as i64, 0, 0, 0);
}

/// Writes that io_submit has taken are done also if the process ends, is killed, or has another program, at once after it.
unsafe fn owed(name: &[u8], leave: unsafe fn()) {
    #[cfg(target_arch = "x86_64")]
    const O_DIRECT: i64 = 0o40000;
    #[cfg(target_arch = "aarch64")]
    const O_DIRECT: i64 = 0o200000;
    const N: usize = 32;
    const LEN: usize = 128 << 10;
    let path = b"/root/abitest-aio2\0";
    let fd = sc(nr::OPENAT, AT_FDCWD, path.as_ptr() as i64, 0o1102 | O_DIRECT, 0o600, 0);
    let m = sc6(nr::MMAP, [0, LEN as i64, 3, 0x22, -1, 0]) as *mut u8;
    core::ptr::write_bytes(m, 0x5a, LEN);
    let p = fork();
    if p == 0 {
        let (_, ctx) = setup(N as i64);
        let mut c: [Iocb; N] = core::array::from_fn(|i| cb(PWRITE, fd, m, LEN, (i * LEN) as i64, i as u64));
        let mut l = [core::ptr::null_mut::<Iocb>(); N];
        for (l, c) in l.iter_mut().zip(&mut c) { *l = c; }
        if sc(n::SUBMIT, ctx as i64, N as i64, l.as_ptr() as i64, 0, 0) != N as i64 { sc(nr::EXIT, 255, 0, 0, 0, 0); }
        leave();
        sc(nr::EXIT, 255, 0, 0, 0, 0);
    }
    let mut st = 0;
    waitpid(p, &mut st, 0);
    let mut good = 0;
    if st & 0x7f == 9 || st & 0x7f == 0 && st >> 8 != 255 {
        for i in 0..N {
            core::ptr::write_bytes(m, 0, LEN);
            let r = one_read(fd, m, LEN, (i * LEN) as i64);
            if r == LEN as i64 && (0..LEN).all(|k| m.add(k).read_volatile() == 0x5a) { good += 1; }
        }
    }
    check(name, good, N as i64);
    sc(nr::CLOSE, fd, 0, 0, 0, 0);
    sc(n::MUNMAP, m as i64, LEN as i64, 0, 0, 0);
    sc(nr::UNLINKAT, AT_FDCWD, path.as_ptr() as i64, 0, 0, 0);
}
unsafe fn one_read(fd: i64, b: *mut u8, len: usize, off: i64) -> i64 {
    #[cfg(target_arch = "x86_64")]
    const PREAD64: i64 = 17;
    #[cfg(target_arch = "aarch64")]
    const PREAD64: i64 = 67;
    sc(PREAD64, fd, b as i64, len as i64, off, 0)
}

pub unsafe fn on() {
    let before = in_use();
    if before < 0 { check(b"aio: the kernel was booted with aio=1\0", before, 0); return; }
    let (r, ctx) = setup(4);
    check(b"io_setup\0", r, 0);
    if r != 0 { return; }
    check(b"aio-nr counts at least 32\0", in_use() - before, 32);
    let mut c = ctx;
    check(b"io_setup, id not 0\0", sc(n::SETUP, 4, &mut c as *mut u64 as i64, 0, 0, 0), EINVAL);
    check(b"io_setup of 0\0", setup(0).0, EINVAL);
    check(b"io_setup, bad address\0", sc(n::SETUP, 4, 8, 0, 0, 0), EFAULT);
    check(b"io_setup over the limit\0", setup(1 << 20).0, EAGAIN);
    // As QEMU reads it.
    let ring = ctx as *const u32;
    check(b"ring: magic\0", ring.add(4).read_volatile() as i64, 0xa10a10a1);
    check(b"ring: header length\0", ring.add(7).read_volatile() as i64, 32);
    let slots = ring.add(1).read_volatile() as i64;

    let path = b"/tmp/abitest-aio\0";
    let fd = sc(nr::OPENAT, AT_FDCWD, path.as_ptr() as i64, 0o1102, 0o600, 0);
    check(b"open a file\0", (fd >= 0) as i64, 1);
    let ro = sc(nr::OPENAT, AT_FDCWD, path.as_ptr() as i64, 0, 0, 0);
    let mut b = [0u8; 16];
    let bp = core::ptr::addr_of_mut!(b) as *mut u8; // the kernel writes there
    check(b"PWRITE\0", one(ctx, cb(PWRITE, fd, b"0123456789".as_ptr(), 10, 0, 1)), 10);
    check(b"PREAD\0", one(ctx, cb(PREAD, fd, bp, 4, 3, 2)), 4);
    check(b"PREAD: the bytes\0", (&b[..4] == b"3456") as i64, 1);
    check(b"PREAD at the end\0", one(ctx, cb(PREAD, fd, bp, 4, 10, 3)), 0);
    let v = [[b"ab".as_ptr() as u64, 2], [b"cde".as_ptr() as u64, 3]];
    check(b"PWRITEV\0", one(ctx, cb(PWRITEV, fd, v.as_ptr() as *const u8, 2, 10, 4)), 5);
    let v = [[bp as u64, 3], [bp.add(8) as u64, 2]];
    check(b"PREADV\0", one(ctx, cb(PREADV, fd, v.as_ptr() as *const u8, 2, 10, 5)), 5);
    check(b"PREADV: the bytes\0", (&b[..3] == b"abc" && &b[8..10] == b"de") as i64, 1);
    check(b"FSYNC\0", one(ctx, cb(FSYNC, fd, core::ptr::null(), 0, 0, 6)), 0);
    check(b"PREAD to a bad address\0", one(ctx, cb(PREAD, fd, 8 as *const u8, 4, 0, 7)), EFAULT);

    let sub = |mut c: Iocb| submit(ctx, &mut c);
    check(b"submit: closed fd\0", sub(cb(PREAD, 999, bp, 4, 0, 0)), EBADF);
    check(b"submit: write to a read-only fd\0", sub(cb(PWRITE, ro, bp, 4, 0, 0)), EBADF);
    check(b"submit: negative offset\0", sub(cb(PREAD, fd, bp, 4, -1, 0)), EINVAL);
    check(b"submit: POLL\0", sub(cb(POLL, fd, core::ptr::null(), 0, 0, 0)), EINVAL);
    check(b"submit: FSYNC with a length\0", sub(cb(FSYNC, fd, core::ptr::null(), 1, 0, 0)), EINVAL);
    let mut c = cb(PREAD, fd, bp, 4, 0, 0); c.res2 = 1;
    check(b"submit: reserved field\0", sub(c), EINVAL);
    let mut c = cb(PREAD, fd, bp, 4, 0, 0); c.rw = 1 << 30;
    check(b"submit: unknown RWF flag\0", sub(c), EOPNOTSUPP);
    let mut c = cb(PREAD, fd, bp, 4, 0, 0); c.flags = 1; c.resfd = fd as u32;
    check(b"submit: RESFD that is no eventfd\0", sub(c), EINVAL);
    check(b"submit: number negative\0", sc(n::SUBMIT, ctx as i64, -1, 0, 0, 0), EINVAL);
    check(b"submit: list at a bad address\0", sc(n::SUBMIT, ctx as i64, 1, 8, 0, 0), EFAULT);
    check(b"submit: no such context\0", sc(n::SUBMIT, 4096, 0, 0, 0, 0), EINVAL);
    let mut good = cb(PREAD, fd, bp, 1, 0, 8);
    let mut bad = cb(PREAD, 999, bp, 1, 0, 9);
    let l = [&mut good as *mut Iocb, &mut bad];
    check(b"submit: stops at the bad one\0", sc(n::SUBMIT, ctx as i64, 2, l.as_ptr() as i64, 0, 0), 1);
    check(b"submit: aio_key is set\0", good.key as i64, 0);
    let mut e = [NONE; 4];
    check(b"cancel: nothing runs\0", sc(n::CANCEL, ctx as i64, l[0] as i64, e.as_mut_ptr() as i64, 0, 0), EINVAL);
    check(b"getevents: what there is\0", events(ctx, 0, &mut e, 0), 1);

    direct(ctx);

    let efd = sc(n::EVENTFD2, 0, 0o4000, 0, 0, 0);
    let mut c = cb(PREAD, fd, bp, 1, 0, 10); c.flags = 1; c.resfd = efd as u32;
    check(b"RESFD: operation\0", one(ctx, c), 1);
    let mut count = 0u64;
    sc(nr::READ, efd, &mut count as *mut u64 as i64, 8, 0, 0);
    check(b"RESFD: eventfd\0", count as i64, 1);

    // The ring takes slots - 1 events.
    let mut c = cb(PREAD, fd, bp, 1, 0, 11);
    let mut k = 0;
    while k < slots && submit(ctx, &mut c) == 1 { k += 1; }
    check(b"full ring: events\0", k, slots - 1);
    check(b"full ring: EAGAIN\0", submit(ctx, &mut c), EAGAIN);
    let mut left = k;
    while left > 0 { let r = events(ctx, 1, &mut e, 0); if r <= 0 { break; } left -= r; }
    check(b"full ring: all events come out\0", left, 0);

    check(b"getevents: min over nr\0", events(ctx, 5, &mut e, 0), EINVAL);
    check(b"getevents: timeout\0", events(ctx, 1, &mut e, 30), 0);
    check(b"getevents: bad timeout\0", sc(n::GETEVENTS, ctx as i64, 1, 1, e.as_mut_ptr() as i64, 8), EFAULT);
    signal(14, on_alarm as extern "C" fn(i32) as usize);
    alarm(1);
    check(b"getevents: signal\0", events(ctx, 1, &mut e, 10_000), EINTR);
    // The same signal blocked for the wait: the timeout ends it.
    let (mask, t) = (1u64 << 13, [1i64, 500_000_000]);
    let sig = [&mask as *const u64 as u64, 8];
    alarm(1);
    let r = raw_syscall(n::PGETEVENTS, [ctx as i64, 1, 1, e.as_mut_ptr() as i64, t.as_ptr() as i64, sig.as_ptr() as i64]);
    check(b"pgetevents: signal blocked\0", r, 0);
    let sig = [&mask as *const u64 as u64, 4];
    let r = raw_syscall(n::PGETEVENTS, [ctx as i64, 0, 1, e.as_mut_ptr() as i64, t.as_ptr() as i64, sig.as_ptr() as i64]);
    check(b"pgetevents: size of the mask\0", r, EINVAL);

    // A fork child has no context; what a process leaves behind at exit and at execve is given back.
    let used = in_use();
    let p = fork();
    if p == 0 { _exit((sc(n::SUBMIT, ctx as i64, 0, 0, 0, 0) == EINVAL && setup(8).0 == 0 && in_use() == used + 32) as i32); }
    let mut st = 0;
    waitpid(p, &mut st, 0);
    check(b"fork child: no context, makes its own\0", (st >> 8) as i64, 1);
    check(b"exit gives the events back\0", settled(used), used);
    let p = fork();
    if p == 0 {
        setup(8);
        let a = [b"abitest\0".as_ptr(), b"aionr\0".as_ptr(), core::ptr::null()];
        let env = [core::ptr::null::<u8>()];
        sc(nr::EXECVE, b"/bin/abitest\0".as_ptr() as i64, a.as_ptr() as i64, env.as_ptr() as i64, 0, 0);
        _exit(254);
    }
    waitpid(p, &mut st, 0);
    check(b"execve gives the events back\0", (st >> 8) as i64, used);

    let (mut t, mut ret) = (0usize, core::ptr::null_mut());
    if pthread_create(&mut t, core::ptr::null(), waiter, ctx as *mut u8) == 0 {
        usleep(200_000);
        check(b"io_destroy\0", sc(n::DESTROY, ctx as i64, 0, 0, 0, 0), 0);
        pthread_join(t, &mut ret);
        check(b"io_destroy ends a wait\0", ret as i64, EINVAL);
    }
    check(b"io_destroy again\0", sc(n::DESTROY, ctx as i64, 0, 0, 0, 0), EINVAL);
    settled(before);
    check(b"io_destroy gives the events back\0", in_use(), before);

    // The ring is the program's memory: whatever is in it, only its own events suffer. (Linux finds the
    // context by the ring's first word, so it can't find this one, nor destroy it, before the end of the process.)
    let (_, ctx) = setup(4);
    let ring = ctx as *mut u32;
    for w in 0..8 { ring.add(w).write_volatile(u32::MAX); }
    let r = submit(ctx, &mut c);
    check(b"spoilt ring: submit answers\0", (r == 1 || r == EAGAIN || r == EINVAL) as i64, 1);
    let r = events(ctx, 0, &mut e, 0);
    check(b"spoilt ring: getevents answers\0", (r == EINVAL || (0..=4).contains(&r)) as i64, 1);
    sc(n::MUNMAP, ctx as i64, 4096, 0, 0, 0);
    check(b"unmapped ring: submit\0", submit(ctx, &mut c), EINVAL);
    check(b"unmapped ring: getevents\0", events(ctx, 0, &mut e, 0), EINVAL);
    check(b"unmapped ring: io_destroy\0", sc(n::DESTROY, ctx as i64, 0, 0, 0, 0), 0);
    check(b"nothing is left\0", in_use(), before);

    // Something else where the ring was: a file, for which no call may wait with the ring held, and which io_destroy leaves.
    let (_, ctx) = setup(4);
    let m = sc6(nr::MMAP, [ctx as i64, 4096, 3, 0x12, fd, 0]); // MAP_PRIVATE | MAP_FIXED
    check(b"file over the ring\0", m, ctx as i64);
    check(b"file over the ring: submit\0", submit(ctx, &mut c), EINVAL);
    check(b"file over the ring: getevents\0", events(ctx, 0, &mut e, 0), EINVAL);
    check(b"file over the ring: io_destroy\0", sc(n::DESTROY, ctx as i64, 0, 0, 0, 0), 0);
    check(b"file over the ring: still mapped\0", sc(nr::WRITE, efd, ctx as i64, 8, 0, 0), 8);
    sc(n::MUNMAP, ctx as i64, 4096, 0, 0, 0);
    // An array of events in pages that are not there yet.
    let (_, ctx) = setup(4);
    let far = sc6(nr::MMAP, [0, 8192, 3, 0x22, -1, 0]);
    for _ in 0..2 { submit(ctx, &mut c); }
    check(b"getevents to absent pages\0", sc(n::GETEVENTS, ctx as i64, 2, 2, far + 4096 - 32, 0), 2);
    check(b"getevents to absent pages: the last\0", *((far + 4096) as *const u64) as i64, 11);
    submit(ctx, &mut c);
    check(b"getevents to a bad address\0", sc(n::GETEVENTS, ctx as i64, 1, 1, 8, 0), EFAULT);
    check(b"getevents to a bad address: event stays\0", events(ctx, 1, &mut e, 0), 1);
    sc(n::DESTROY, ctx as i64, 0, 0, 0, 0);
    sc(n::MUNMAP, far, 8192, 0, 0, 0);
    check(b"nothing is left at the end\0", in_use(), before);
    for f in [fd, ro, efd] { sc(nr::CLOSE, f, 0, 0, 0, 0); }
    sc(nr::UNLINKAT, AT_FDCWD, path.as_ptr() as i64, 0, 0, 0);
    owed(b"O_DIRECT writes, then exit_group: all are done\0", || { sc(nr::EXIT, 0, 0, 0, 0, 0); });
    owed(b"O_DIRECT writes, then SIGKILL: all are done\0", || {
        #[cfg(target_arch = "x86_64")]
        const GETPID_KILL: (i64, i64) = (39, 62);
        #[cfg(target_arch = "aarch64")]
        const GETPID_KILL: (i64, i64) = (172, 129);
        sc(GETPID_KILL.1, sc(GETPID_KILL.0, 0, 0, 0, 0, 0), 9, 0, 0, 0);
    });
    owed(b"O_DIRECT writes, then execve: all are done\0", || {
        let a = [b"abitest\0".as_ptr(), b"aionr\0".as_ptr(), core::ptr::null()];
        let env = [core::ptr::null::<u8>()];
        sc(nr::EXECVE, b"/bin/abitest\0".as_ptr() as i64, a.as_ptr() as i64, env.as_ptr() as i64, 0, 0);
    });
    printf(b"abitest aio: done\n\0".as_ptr());
}
