//! usbfstest: drives /dev/bus/usb/BBB/DDD the way libusb does (usbfs ioctls, URBs, poll + reap).
//!   usbfstest storage <node> <pattern>   BOT INQUIRY + READ(10) through URBs and sync BULK, discard, claim errors
//!   usbfstest kbd <node>                 interrupt IN URB completes on a key press (host sends it)
//!   usbfstest unplug <node>              pending interrupt URB, POLLHUP/ENODEV after device_del, reap after disconnect
//!   usbfstest hold <node>                claim, leave an interrupt IN URB pending, sleep (rmmod EBUSY / idle CPU / unload after close)
//!   usbfstest altset <node>              alternate settings that give one endpoint other packet sizes and types
//!   usbfstest reset <node> [<pattern>]   USBDEVFS_RESET: claim, node and device number stay, transfers work after it, a pending URB ends
//!   usbfstest list                       print every node with vid:pid
//!
//! Output lines (PASS/FAIL <case>, *_READY, *_DONE fails=N) and exit codes are what
//! .claude/skills/run-leandros/usbfstest.py parses.

#![no_std]
#![no_main]
#![feature(c_variadic)]
#![allow(non_camel_case_types, dead_code, static_mut_refs)]

#[path = "../../muslrt/rt.rs"]
mod rt;

use core::ffi::c_void;
use core::fmt::{self, Write};
use core::mem::size_of;
use core::ptr::{addr_of_mut, null_mut};

type c_int = i32;

extern "C" {
    fn open(path: *const u8, flags: c_int, ...) -> c_int;
    fn close(fd: c_int) -> c_int;
    fn read(fd: c_int, buf: *mut c_void, n: usize) -> isize;
    fn write(fd: c_int, buf: *const u8, n: usize) -> isize;
    fn ioctl(fd: c_int, req: usize, ...) -> c_int;
    fn poll(fds: *mut PollFd, n: u64, ms: c_int) -> c_int;
    fn access(path: *const u8, mode: c_int) -> c_int;
    fn usleep(us: u32) -> c_int;
    fn sleep(s: u32) -> u32;
    fn _exit(status: c_int) -> !;
    fn fork() -> c_int;
    fn kill(pid: c_int, sig: c_int) -> c_int;
    fn waitpid(pid: c_int, st: *mut c_int, opts: c_int) -> c_int;
    fn malloc(n: usize) -> *mut c_void;
    fn free(p: *mut c_void);
    fn __errno_location() -> *mut c_int;
}

#[panic_handler]
fn panic(_i: &core::panic::PanicInfo) -> ! {
    unsafe { _exit(134) }
}

const O_RDWR: c_int = 2;
const F_OK: c_int = 0;
const WNOHANG: c_int = 1;
const POLLOUT: i16 = 4;
const POLLERR: i16 = 8;
const POLLHUP: i16 = 16;
const ENOENT: i32 = 2;
const ENOMEM: i32 = 12;
const EBUSY: i32 = 16;
const ENODEV: i32 = 19;
const EINVAL: i32 = 22;
const EPIPE: i32 = 32;
const ENODATA: i32 = 61;
const ETIMEDOUT: i32 = 110;

#[repr(C)]
struct PollFd {
    fd: c_int,
    events: i16,
    revents: i16,
}

// ---- usbfs uapi (LP64: identical on x86_64 and aarch64) ----------------------------------------
#[repr(C)]
struct Ctrl {
    rt: u8,
    rq: u8,
    v: u16,
    i: u16,
    l: u16,
    timeout: u32,
    data: *mut c_void,
}
#[repr(C)]
struct Bulk {
    ep: u32,
    len: u32,
    timeout: u32,
    data: *mut c_void,
}
#[repr(C)]
#[derive(Clone, Copy)]
struct Urb {
    type_: u8,
    endpoint: u8,
    status: c_int,
    flags: u32,
    buffer: *mut c_void,
    buffer_length: c_int,
    actual_length: c_int,
    start_frame: c_int,
    number_of_packets: c_int,
    error_count: c_int,
    signr: u32,
    usercontext: *mut c_void,
}
#[repr(C)]
struct SetIf {
    iface: u32,
    alt: u32,
}
#[repr(C)]
struct ConnInfo {
    devnum: u32,
    slow: u8,
}

const _: () = assert!(size_of::<Ctrl>() == 24);
const _: () = assert!(size_of::<Bulk>() == 24);
const _: () = assert!(size_of::<Urb>() == 56);
const _: () = assert!(size_of::<SetIf>() == 8);
const _: () = assert!(size_of::<ConnInfo>() == 8);
const _: () = assert!(size_of::<PollFd>() == 8);

const IOC_NONE: usize = 0;
const IOC_WRITE: usize = 1;
const IOC_READ: usize = 2;
const fn ioc(dir: usize, nr: usize, size: usize) -> usize {
    (dir << 30) | (size << 16) | ((b'U' as usize) << 8) | nr
}
// Directions are the C test's (_IOR for the SUBMITURB-style calls the kernel decodes by number).
const U_CONTROL: usize = ioc(IOC_READ | IOC_WRITE, 0, size_of::<Ctrl>());
const U_BULK: usize = ioc(IOC_READ | IOC_WRITE, 2, size_of::<Bulk>());
const U_SETINTERFACE: usize = ioc(IOC_READ, 4, size_of::<SetIf>());
const U_SUBMITURB: usize = ioc(IOC_READ, 10, size_of::<Urb>());
const U_DISCARDURB: usize = ioc(IOC_NONE, 11, 0);
const U_REAPURBNDELAY: usize = ioc(IOC_WRITE, 13, size_of::<*mut c_void>());
const U_CLAIM: usize = ioc(IOC_READ, 15, size_of::<u32>());
const U_RELEASE: usize = ioc(IOC_READ, 16, size_of::<u32>());
const U_CONNECTINFO: usize = ioc(IOC_WRITE, 17, size_of::<ConnInfo>());
const U_RESET: usize = ioc(IOC_NONE, 20, 0);
const U_CLEAR_HALT: usize = ioc(IOC_READ, 21, size_of::<u32>());
const U_CAPS: usize = ioc(IOC_READ, 26, size_of::<u32>());
const U_GETSPEED: usize = ioc(IOC_NONE, 31, 0);
const U_GETDRIVER: usize = ioc(IOC_WRITE, 8, 260);

// byte-exact numbers (x86_64 and aarch64 share the generic _IOC layout)
const _: () = assert!(U_CONTROL == 0xC018_5500);
const _: () = assert!(U_BULK == 0xC018_5502);
const _: () = assert!(U_SETINTERFACE == 0x8008_5504);
const _: () = assert!(U_SUBMITURB == 0x8038_550A);
const _: () = assert!(U_DISCARDURB == 0x550B);
const _: () = assert!(U_REAPURBNDELAY == 0x4008_550D);
const _: () = assert!(U_CLAIM == 0x8004_550F);
const _: () = assert!(U_RELEASE == 0x8004_5510);
const _: () = assert!(U_CONNECTINFO == 0x4008_5511);
const _: () = assert!(U_RESET == 0x5514);
const _: () = assert!(U_CLEAR_HALT == 0x8004_5515);
const _: () = assert!(U_CAPS == 0x8004_551A);
const _: () = assert!(U_GETSPEED == 0x551F);
const _: () = assert!(U_GETDRIVER == 0x4104_5508);

// ---- output ------------------------------------------------------------------------------------
struct Buf {
    b: [u8; 768],
    n: usize,
}
impl Write for Buf {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        for &c in s.as_bytes() {
            if self.n < self.b.len() - 1 {
                self.b[self.n] = c;
                self.n += 1;
            }
        }
        Ok(())
    }
}
fn emit(prefix: &str, args: fmt::Arguments) {
    let mut w = Buf { b: [0; 768], n: 0 };
    let _ = w.write_str(prefix);
    let _ = w.write_fmt(args);
    w.b[w.n] = b'\n';
    unsafe { write(1, w.b.as_ptr(), w.n + 1) };
}
macro_rules! say { ($($a:tt)*) => { emit("", format_args!($($a)*)) }; }

static mut FAILS: i32 = 0;
fn report(ok: bool, args: fmt::Arguments) {
    if ok {
        emit("PASS ", args);
    } else {
        emit("FAIL ", args);
        unsafe { FAILS += 1 };
    }
}
// The condition is evaluated before the message arguments (like the C CHECK macro).
macro_rules! check { ($c:expr, $($a:tt)*) => {{ let ok = $c; report(ok, format_args!($($a)*)); }}; }

/// C `%.Ns`: at most `n` bytes, stopping at NUL.
struct Prec<'a>(&'a [u8], usize);
impl fmt::Display for Prec<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for &c in self.0.iter().take(self.1) {
            if c == 0 {
                break;
            }
            f.write_char(if (0x20..0x7f).contains(&c) { c as char } else { '?' })?;
        }
        Ok(())
    }
}

fn errno() -> i32 {
    unsafe { *__errno_location() }
}
fn set_errno(v: i32) {
    unsafe { *__errno_location() = v }
}
fn ptr_of<T>(r: &mut T) -> *mut c_void {
    r as *mut T as *mut c_void
}

struct Dev {
    fd: c_int,
    desc: [u8; 1024],
    n: i32,
    vid: u16,
    pid: u16,
}

fn opendev(path: *const u8, plen: &str) -> Option<Dev> {
    let mut d = Dev { fd: -1, desc: [0; 1024], n: 0, vid: 0, pid: 0 };
    d.fd = unsafe { open(path, O_RDWR) };
    if d.fd < 0 {
        say!("FAIL open {} errno={}", plen, errno());
        return None;
    }
    d.n = unsafe { read(d.fd, d.desc.as_mut_ptr() as *mut c_void, d.desc.len()) } as i32;
    if d.n < 18 {
        say!("FAIL read descriptors n={}", d.n);
        return None;
    }
    d.vid = d.desc[8] as u16 | (d.desc[9] as u16) << 8;
    d.pid = d.desc[10] as u16 | (d.desc[11] as u16) << 8;
    Some(d)
}

fn cstr<'a>(p: *const u8) -> &'a str {
    unsafe {
        let mut n = 0;
        while *p.add(n) != 0 {
            n += 1;
        }
        core::str::from_utf8(core::slice::from_raw_parts(p, n)).unwrap_or("?")
    }
}
fn cbytes<'a>(p: *const u8) -> &'a [u8] {
    unsafe {
        let mut n = 0;
        while *p.add(n) != 0 {
            n += 1;
        }
        core::slice::from_raw_parts(p, n)
    }
}

// first interface of the given class (0 = any); fills the endpoints found
#[derive(Clone, Copy, Default)]
struct Ifc {
    num: i32,
    cls: i32,
    sub: i32,
    proto: i32,
    ep_in: i32,
    ep_out: i32,
    ep_intr_in: i32,
}
fn find_if(d: &Dev, cls: i32, o: &mut Ifc) -> i32 {
    let mut i = 18usize;
    let mut cur = false;
    *o = Ifc { ep_in: -1, ep_out: -1, ep_intr_in: -1, ..Default::default() };
    while i + 2 <= d.n as usize {
        let l = d.desc[i] as usize;
        if l < 2 {
            break;
        }
        if d.desc[i + 1] == 4 {
            if cur {
                break;
            }
            if cls == 0 || d.desc[i + 5] as i32 == cls {
                cur = true;
                o.num = d.desc[i + 2] as i32;
                o.cls = d.desc[i + 5] as i32;
                o.sub = d.desc[i + 6] as i32;
                o.proto = d.desc[i + 7] as i32;
            }
        } else if d.desc[i + 1] == 5 && cur {
            let a = d.desc[i + 2] as i32;
            let t = d.desc[i + 3] & 3;
            if t == 2 {
                if a & 0x80 != 0 {
                    o.ep_in = a;
                } else {
                    o.ep_out = a;
                }
            }
            if t == 3 && a & 0x80 != 0 {
                o.ep_intr_in = a;
            }
        }
        i += l;
    }
    if cur {
        0
    } else {
        -1
    }
}

unsafe fn submit(fd: c_int, u: *mut Urb, ty: u8, ep: i32, buf: *mut u8, len: i32) -> c_int {
    *u = Urb {
        type_: ty,
        endpoint: ep as u8,
        status: 0,
        flags: 0,
        buffer: buf as *mut c_void,
        buffer_length: len,
        actual_length: 0,
        start_frame: 0,
        number_of_packets: 0,
        error_count: 0,
        signr: 0,
        usercontext: u as *mut c_void,
    };
    ioctl(fd, U_SUBMITURB, u)
}
// wait for POLLOUT then reap; returns the reaped urb or NULL
unsafe fn reap(fd: c_int, ms: c_int) -> *mut Urb {
    let mut p = PollFd { fd, events: POLLOUT, revents: 0 };
    let r = poll(&mut p, 1, ms);
    if r <= 0 || p.revents & POLLOUT == 0 {
        return null_mut();
    }
    let mut got: *mut c_void = null_mut();
    if ioctl(fd, U_REAPURBNDELAY, &mut got as *mut *mut c_void) < 0 {
        return null_mut();
    }
    got as *mut Urb
}

unsafe fn bot(fd: c_int, f: &Ifc, cdb: &[u8], data: *mut u8, dl: i32, inn: bool, st: &mut u8) -> i32 {
    let mut cbw = [0u8; 31];
    cbw[..8].copy_from_slice(&[b'U', b'S', b'B', b'C', 1, 0, 0, 0]);
    cbw[8..12].copy_from_slice(&dl.to_ne_bytes());
    cbw[12] = if inn { 0x80 } else { 0 };
    cbw[14] = cdb.len() as u8;
    cbw[15..15 + cdb.len()].copy_from_slice(cdb);
    let mut u1: Urb = core::mem::zeroed();
    let mut u2: Urb = core::mem::zeroed();
    let mut u3: Urb = core::mem::zeroed();
    let mut csw = [0u8; 13];
    if submit(fd, &mut u1, 3, f.ep_out, cbw.as_mut_ptr(), 31) < 0 {
        return -1;
    }
    let mut r = reap(fd, 5000);
    if r != &mut u1 as *mut Urb || (*r).status != 0 || (*r).actual_length != 31 {
        return -2;
    }
    if dl != 0 {
        if submit(fd, &mut u2, 3, if inn { f.ep_in } else { f.ep_out }, data, dl) < 0 {
            return -3;
        }
        r = reap(fd, 5000);
        if r != &mut u2 as *mut Urb || (*r).status != 0 {
            return -4;
        }
    }
    if submit(fd, &mut u3, 3, f.ep_in, csw.as_mut_ptr(), 13) < 0 {
        return -5;
    }
    r = reap(fd, 5000);
    if r != &mut u3 as *mut Urb || (*r).status != 0 || (*r).actual_length != 13 {
        return -6;
    }
    if &csw[..4] != b"USBS" {
        return -7;
    }
    *st = csw[12];
    0
}

fn starts_with_pat(sec: &[u8], pat: &[u8]) -> bool {
    // strncmp(sec, pat, strlen(pat)) == 0 on a 512-byte sector
    sec.len() >= pat.len() && &sec[..pat.len()] == pat
}

static mut BIG: [[u8; 1024]; 32] = [[0; 1024]; 32];
static mut REF: [u8; 32 * 1024] = [0; 32 * 1024];
static mut US: [Urb; 33] = unsafe { core::mem::zeroed() };
static mut UM: [Urb; 20] = unsafe { core::mem::zeroed() };
static mut HREP: [u8; 8] = [0; 8];
static mut HURB: Urb = unsafe { core::mem::zeroed() };

unsafe fn t_storage(path: *const u8, pat: *const u8) -> i32 {
    let patb = cbytes(pat);
    let Some(d) = opendev(path, cstr(path)) else { return 1 };
    let fd = d.fd;
    let mut f = Ifc::default();
    let rc0 = find_if(&d, 8, &mut f);
    check!(rc0 == 0 && f.ep_in > 0 && f.ep_out > 0, "descriptors: mass storage iface {} bulk in {:02x} out {:02x} (vid:pid {:04x}:{:04x})", f.num, f.ep_in, f.ep_out, d.vid, d.pid);
    let mut caps: u32 = 0;
    let r = ioctl(fd, U_CAPS, &mut caps as *mut u32);
    check!(r == 0 && (caps & 0x08) != 0 && (caps & 0x05) == 0, "GET_CAPABILITIES {:#x} (no ZERO_PACKET / BULK_CONTINUATION)", caps);
    let mut ci = ConnInfo { devnum: 0, slow: 0 };
    let r = ioctl(fd, U_CONNECTINFO, &mut ci as *mut ConnInfo);
    check!(r == 0 && ci.devnum != 0, "CONNECTINFO devnum {}", ci.devnum);
    check!(ioctl(fd, U_GETSPEED) > 0, "GET_SPEED");
    let mut drv = [0u8; 260];
    set_errno(0);
    let r = ioctl(fd, U_GETDRIVER, drv.as_mut_ptr());
    check!(r < 0 && errno() == ENODATA, "GETDRIVER -> ENODATA");
    // endpoint of an interface that is not claimed yet
    let mut b0 = Bulk { ep: f.ep_in as u32, len: 8, timeout: 100, data: drv.as_mut_ptr() as *mut c_void };
    set_errno(0);
    let r = ioctl(fd, U_BULK, &mut b0 as *mut Bulk);
    check!(r < 0 && errno() == EINVAL, "BULK before CLAIM -> EINVAL (errno {})", errno());
    let mut ifn = f.num as u32;
    check!(ioctl(fd, U_CLAIM, &mut ifn as *mut u32) == 0, "CLAIMINTERFACE");
    let fd2 = open(path, O_RDWR);
    set_errno(0);
    let mut ifn2 = f.num as u32;
    let r = if fd2 >= 0 { ioctl(fd2, U_CLAIM, &mut ifn2 as *mut u32) } else { 0 };
    check!(fd2 >= 0 && r < 0 && errno() == EBUSY, "second open cannot claim (EBUSY)");
    if fd2 >= 0 {
        close(fd2);
    }
    // sync control: GET_DESCRIPTOR(device)
    let mut dd = [0u8; 18];
    let mut c = Ctrl { rt: 0x80, rq: 6, v: 0x0100, i: 0, l: 18, timeout: 1000, data: dd.as_mut_ptr() as *mut c_void };
    let r = ioctl(fd, U_CONTROL, &mut c as *mut Ctrl);
    check!(r == 18 && dd[8..12] == d.desc[8..12], "CONTROL GET_DESCRIPTOR device matches read()");
    // control URB: GET_MAX_LUN (class, interface): data 1 byte, or STALL if the device has no LUNs
    let mut cu: [u8; 9] = [0xA1, 0xFE, 0, 0, f.num as u8, 0, 1, 0, 0xEE];
    let mut uc: Urb = core::mem::zeroed();
    check!(submit(fd, &mut uc, 2, 0, cu.as_mut_ptr(), 9) == 0, "SUBMITURB control");
    let r = reap(fd, 5000);
    let (rs, ra) = if r.is_null() { (99, -1) } else { ((*r).status, (*r).actual_length) };
    check!(r == &mut uc as *mut Urb && (rs == 0 || rs == -32), "control URB completes (status {} actual {})", rs, ra);
    // BOT through URBs: INQUIRY
    let inq: [u8; 6] = [0x12, 0, 0, 0, 36, 0];
    let mut idata = [0u8; 36];
    let mut st: u8 = 9;
    let mut rc = bot(fd, &f, &inq, idata.as_mut_ptr(), 36, true, &mut st);
    check!(rc == 0 && st == 0 && &idata[8..12] == b"QEMU", "BOT INQUIRY via bulk URBs rc={} st={} vendor '{}'", rc, st, Prec(&idata[8..], 8));
    // READ(10) lba 0 x1 through URBs
    let rd: [u8; 10] = [0x28, 0, 0, 0, 0, 0, 0, 0, 1, 0];
    let mut sec = [0u8; 512];
    rc = bot(fd, &f, &rd, sec.as_mut_ptr(), 512, true, &mut st);
    if rc == 0 && st == 1 {
        rc = bot(fd, &f, &rd, sec.as_mut_ptr(), 512, true, &mut st); // first command after power-on: unit attention
    }
    check!(rc == 0 && st == 0 && starts_with_pat(&sec, patb), "READ(10) lba0 via URBs matches pattern rc={} st={} '{}'", rc, st, Prec(&sec, 16));
    // the same read through synchronous BULK ioctls
    let mut cbw = [0u8; 31];
    cbw[..25].copy_from_slice(&[b'U', b'S', b'B', b'C', 2, 0, 0, 0, 0, 2, 0, 0, 0x80, 0, 10, 0x28, 0, 0, 0, 0, 0, 0, 0, 1, 0]);
    let mut csw = [0u8; 13];
    let mut b1 = Bulk { ep: f.ep_out as u32, len: 31, timeout: 2000, data: cbw.as_mut_ptr() as *mut c_void };
    let n1 = ioctl(fd, U_BULK, &mut b1 as *mut Bulk);
    sec = [0u8; 512];
    let mut b2 = Bulk { ep: f.ep_in as u32, len: 512, timeout: 2000, data: sec.as_mut_ptr() as *mut c_void };
    let n2 = ioctl(fd, U_BULK, &mut b2 as *mut Bulk);
    let mut b3 = Bulk { ep: f.ep_in as u32, len: 13, timeout: 2000, data: csw.as_mut_ptr() as *mut c_void };
    let n3 = ioctl(fd, U_BULK, &mut b3 as *mut Bulk);
    check!(n1 == 31 && n2 == 512 && n3 == 13 && starts_with_pat(&sec, patb) && csw[12] == 0, "sync BULK ioctls read the same sector ({} {} {})", n1, n2, n3);
    // a sync BULK IN with no command pending: the device answers STALL (QEMU) or the call times out
    let mut b4 = Bulk { ep: f.ep_in as u32, len: 64, timeout: 200, data: sec.as_mut_ptr() as *mut c_void };
    set_errno(0);
    let r = ioctl(fd, U_BULK, &mut b4 as *mut Bulk);
    check!(r < 0 && (errno() == ETIMEDOUT || errno() == EPIPE), "BULK IN with no command -> ETIMEDOUT or EPIPE (errno {})", errno());
    let mut ep = f.ep_in as u32;
    check!(ioctl(fd, U_CLEAR_HALT, &mut ep as *mut u32) == 0, "CLEAR_HALT");
    rc = bot(fd, &f, &inq, idata.as_mut_ptr(), 36, true, &mut st);
    check!(rc == 0 && st == 0, "endpoint usable after the error (rc={})", rc);
    // per-endpoint ordering: READ(10) of 64 sectors; 32 queued 1 KiB IN URBs and then the CSW complete in submission order
    {
        const N: usize = 32;
        let mut cs = [0u8; 13];
        let mut cs2 = [0u8; 13];
        let mut cbwq = [0u8; 31];
        cbwq[..25].copy_from_slice(&[b'U', b'S', b'B', b'C', 7, 0, 0, 0, 0, 0x80, 0, 0, 0x80, 0, 10, 0x28, 0, 0, 0, 0, 0, 0, 0, 64, 0]);
        let mut bo = Bulk { ep: f.ep_out as u32, len: 31, timeout: 2000, data: cbwq.as_mut_ptr() as *mut c_void };
        let mut okq = ioctl(fd, U_BULK, &mut bo as *mut Bulk) == 31;
        let us = addr_of_mut!(US) as *mut Urb;
        let big = addr_of_mut!(BIG) as *mut [u8; 1024];
        let mut k = 0;
        while okq && k < N {
            okq = submit(fd, us.add(k), 3, f.ep_in, (*big.add(k)).as_mut_ptr(), 1024) == 0;
            k += 1;
        }
        okq = okq && submit(fd, us.add(N), 3, f.ep_in, cs.as_mut_ptr(), 13) == 0;
        let mut inorder = okq;
        let mut got = 0;
        let mut k = 0;
        while okq && k <= N {
            let q = reap(fd, 8000);
            got += 1;
            let want = if k < N { 1024 } else { 13 };
            if q != us.add(k) || (*q).status != 0 || (*q).actual_length != want {
                inorder = false;
                let (qs, ql) = if q.is_null() { (99, -1) } else { ((*q).status, (*q).actual_length) };
                say!("# order: reap {} got {:p} status {} len {}", k, q, qs, ql);
                break;
            }
            k += 1;
        }
        check!(okq && inorder && got == N + 1 && &cs[..4] == b"USBS", "32 queued bulk IN URBs + CSW complete in submission order");
        cbwq[4] = 8;
        let mut bo2 = Bulk { ep: f.ep_out as u32, len: 31, timeout: 2000, data: cbwq.as_mut_ptr() as *mut c_void };
        let rf = addr_of_mut!(REF) as *mut u8;
        let mut bi2 = Bulk { ep: f.ep_in as u32, len: (N * 1024) as u32, timeout: 4000, data: rf as *mut c_void };
        let mut bc2 = Bulk { ep: f.ep_in as u32, len: 13, timeout: 2000, data: cs2.as_mut_ptr() as *mut c_void };
        let m1 = ioctl(fd, U_BULK, &mut bo2 as *mut Bulk);
        let m2 = ioctl(fd, U_BULK, &mut bi2 as *mut Bulk);
        let m3 = ioctl(fd, U_BULK, &mut bc2 as *mut Bulk);
        let mut same = m2 == (N * 1024) as i32;
        let mut k = 0;
        while same && k < N {
            same = core::slice::from_raw_parts((*big.add(k)).as_ptr(), 1024) == core::slice::from_raw_parts(rf.add(k * 1024), 1024);
            k += 1;
        }
        check!(m1 == 31 && m3 == 13 && same, "ordered URB data equals one sync 32 KiB read ({} {} {})", m1, m2, m3);
    }
    // memory cap: 1 MiB URBs queued behind an idle endpoint stop with ENOMEM before 16 MiB
    {
        const M: usize = 20;
        let um = addr_of_mut!(UM) as *mut Urb;
        let mb = malloc(1 << 20) as *mut u8;
        let mut sub = 0usize;
        let mut nomem = false;
        for k in 0..M {
            set_errno(0);
            if submit(fd, um.add(k), 3, f.ep_in, mb, 1 << 20) == 0 {
                sub += 1;
            } else {
                nomem = errno() == ENOMEM;
                break;
            }
        }
        let e = errno();
        check!(nomem && sub >= 8 && sub <= 16, "16 MiB per-description URB memory cap: {} URBs accepted, then ENOMEM (errno {})", sub, e);
        for k in 0..sub {
            ioctl(fd, U_DISCARDURB, um.add(k));
        }
        let mut back = 0;
        while back < sub && !reap(fd, 5000).is_null() {
            back += 1;
        }
        check!(back == sub, "all {} queued URBs come back after DISCARDURB ({})", sub, back);
        free(mb as *mut c_void);
        let mut ep = f.ep_in as u32;
        check!(ioctl(fd, U_CLEAR_HALT, &mut ep as *mut u32) == 0, "CLEAR_HALT after the cap test");
        let rc2 = bot(fd, &f, &inq, idata.as_mut_ptr(), 36, true, &mut st);
        check!(rc2 == 0 && st == 0, "endpoint usable after the cap test (rc={})", rc2);
    }
    check!(ioctl(fd, U_RELEASE, &mut ifn as *mut u32) == 0, "RELEASEINTERFACE");
    say!("STORAGE_DONE fails={}", FAILS);
    (FAILS != 0) as i32
}

/// A SIGKILL ends a process that waits without a timeout in BULK on an endpoint which has nothing to say: in the
/// transfer itself, or (`behind`) for the endpoint that a pending URB of its own holds. The endpoint works afterwards.
unsafe fn killed_in_bulk(path: *const u8, behind: bool) {
    let what = if behind { "for the endpoint of a pending URB" } else { "in the transfer" };
    let pid = fork();
    if pid == 0 {
        let Some(d) = opendev(path, cstr(path)) else { _exit(1) };
        let mut f = Ifc::default();
        let rc = find_if(&d, 3, &mut f);
        let mut ifn = f.num as u32;
        if rc != 0 || ioctl(d.fd, U_CLAIM, &mut ifn as *mut u32) != 0 { _exit(1) }
        let rep = addr_of_mut!(HREP) as *mut u8;
        let u = addr_of_mut!(HURB);
        drain(d.fd, &f, u, rep);
        if behind && submit(d.fd, u, 1, f.ep_intr_in, rep, 8) != 0 { _exit(1) }
        let mut b = [0u8; 8];
        let r = sync_bulk(d.fd, f.ep_intr_in, &mut b, 0);
        say!("BULK without a timeout came back: {}", r);
        _exit(2);
    }
    usleep(2_500_000); // drain takes 0.4 s, and more if keys were pressed
    let mut st = 0;
    let there = waitpid(pid, &mut st, WNOHANG) == 0;
    kill(pid, 9);
    let mut ms = 0;
    let gone = loop {
        if waitpid(pid, &mut st, WNOHANG) == pid { break true; }
        if ms >= 10_000 { break false; }
        usleep(20_000);
        ms += 20;
    };
    check!(there && gone && st & 0x7f == 9, "SIGKILL ends a BULK that waits {} (waiting {}, gone {} after {} ms, status {:x})", what, there, gone, ms, st);
    if !gone { return; }
    let Some(d) = opendev(path, cstr(path)) else { return };
    let mut f = Ifc::default();
    find_if(&d, 3, &mut f);
    let mut ifn = f.num as u32;
    let c = ioctl(d.fd, U_CLAIM, &mut ifn as *mut u32);
    let mut b = [0u8; 8];
    let r = sync_bulk(d.fd, f.ep_intr_in, &mut b, 200);
    check!(c == 0 && r == -ETIMEDOUT, "the endpoint is free and idle after that (claim {}, BULK {})", c, r);
    close(d.fd);
}

unsafe fn t_kbd(path: *const u8) -> i32 {
    killed_in_bulk(path, false);
    killed_in_bulk(path, true);
    let Some(d) = opendev(path, cstr(path)) else { return 1 };
    let mut f = Ifc::default();
    let rc = find_if(&d, 3, &mut f);
    check!(rc == 0 && f.ep_intr_in > 0, "descriptors: HID iface {} interrupt IN {:02x}", f.num, f.ep_intr_in);
    let mut ifn = f.num as u32;
    check!(ioctl(d.fd, U_CLAIM, &mut ifn as *mut u32) == 0, "CLAIMINTERFACE");
    let mut rep = [0u8; 8];
    let mut u: Urb = core::mem::zeroed();
    let mut ud: Urb = core::mem::zeroed();
    // DISCARDURB: no key is down, so the interrupt IN URB stays pending; discard reaps it with -ENOENT
    check!(submit(d.fd, &mut ud, 1, f.ep_intr_in, rep.as_mut_ptr(), 8) == 0, "SUBMITURB pending interrupt IN");
    usleep(300000);
    let mut pp = PollFd { fd: d.fd, events: POLLOUT, revents: 0 };
    check!(poll(&mut pp, 1, 0) == 0, "no completion while pending");
    check!(ioctl(d.fd, U_DISCARDURB, &mut ud as *mut Urb) == 0, "DISCARDURB");
    let rd = reap(d.fd, 3000);
    let rs = if rd.is_null() { 99 } else { (*rd).status };
    check!(rd == &mut ud as *mut Urb && rs == -ENOENT, "discarded URB reaps with -ENOENT (status {})", rs);
    check!(submit(d.fd, &mut u, 1, f.ep_intr_in, rep.as_mut_ptr(), 8) == 0, "SUBMITURB interrupt IN");
    say!("KBD_READY");
    let r = reap(d.fd, 30000);
    check!(r == &mut u as *mut Urb && (*r).status == 0 && (*r).actual_length == 8 && (rep[2] != 0 || rep[0] != 0), "interrupt URB completed by the key press: {:02x} {:02x} {:02x} {:02x}", rep[0], rep[1], rep[2], rep[3]);
    say!("KBD_DONE fails={}", FAILS);
    (FAILS != 0) as i32
}

// drain a report an earlier key press left queued in the device, then leave one URB pending
unsafe fn drain(fd: c_int, f: &Ifc, u: *mut Urb, rep: *mut u8) {
    for _ in 0..8 {
        if submit(fd, u, 1, f.ep_intr_in, rep, 8) != 0 {
            break;
        }
        if !reap(fd, 400).is_null() {
            continue;
        }
        ioctl(fd, U_DISCARDURB, u);
        reap(fd, 2000);
        break;
    }
}

unsafe fn t_unplug(path: *const u8) -> i32 {
    let Some(d) = opendev(path, cstr(path)) else { return 1 };
    let mut f = Ifc::default();
    let rc = find_if(&d, 3, &mut f);
    check!(rc == 0 && f.ep_intr_in > 0, "descriptors");
    let mut ifn = f.num as u32;
    check!(ioctl(d.fd, U_CLAIM, &mut ifn as *mut u32) == 0, "CLAIMINTERFACE");
    let mut rep = [0u8; 8];
    let mut u: Urb = core::mem::zeroed();
    drain(d.fd, &f, &mut u, rep.as_mut_ptr());
    check!(submit(d.fd, &mut u, 1, f.ep_intr_in, rep.as_mut_ptr(), 8) == 0, "SUBMITURB interrupt IN");
    say!("UNPLUG_READY");
    // the pending URB fails first (POLLOUT, its device is already off the port), the node reports HUP once the hot-plug scan ran
    let mut p = PollFd { fd: d.fd, events: POLLOUT, revents: 0 };
    let mut r = 0;
    for _ in 0..400 {
        p.revents = 0;
        r = poll(&mut p, 1, 100);
        if r == 1 && p.revents & POLLHUP != 0 {
            break;
        }
        usleep(100000);
    }
    check!(r == 1 && (p.revents & (POLLHUP | POLLERR)) == (POLLHUP | POLLERR), "POLLHUP|POLLERR after unplug (revents {:#x})", p.revents);
    set_errno(0);
    let r = ioctl(d.fd, U_GETSPEED);
    check!(r < 0 && errno() == ENODEV, "ioctl after unplug -> ENODEV (errno {})", errno());
    let g = reap(d.fd, 3000);
    check!(g == &mut u as *mut Urb && u.status == -ENODEV, "pending URB reaped after disconnect with -ENODEV (status {})", if g.is_null() { 99 } else { u.status });
    close(d.fd);
    say!("UNPLUG_DONE fails={}", FAILS);
    (FAILS != 0) as i32
}

unsafe fn t_hold(path: *const u8) -> i32 {
    let Some(d) = opendev(path, cstr(path)) else { return 1 };
    let mut f = Ifc::default();
    let rc = find_if(&d, 3, &mut f);
    check!(rc == 0 && f.ep_intr_in > 0, "descriptors");
    let mut ifn = f.num as u32;
    check!(ioctl(d.fd, U_CLAIM, &mut ifn as *mut u32) == 0, "CLAIMINTERFACE");
    let rep = addr_of_mut!(HREP) as *mut u8;
    let u = addr_of_mut!(HURB);
    drain(d.fd, &f, u, rep);
    check!(submit(d.fd, u, 1, f.ep_intr_in, rep, 8) == 0, "SUBMITURB pending interrupt IN");
    say!("HOLD_READY");
    sleep(600);
    0
}

/// Sector 0 through URBs; the first commands after a reset may end with a unit attention.
unsafe fn read_sector0(fd: c_int, f: &Ifc, pat: &[u8]) -> bool {
    let rd: [u8; 10] = [0x28, 0, 0, 0, 0, 0, 0, 0, 1, 0];
    for _ in 0..3 {
        let mut sec = [0u8; 512];
        let mut st = 9u8;
        if bot(fd, f, &rd, sec.as_mut_ptr(), 512, true, &mut st) != 0 { return false; }
        if st == 0 { return starts_with_pat(&sec, pat); }
    }
    false
}

/// An interrupt IN URB stays pending on the idle device, and a discard ends it: the endpoint works.
unsafe fn intr_pends(fd: c_int, f: &Ifc) -> bool {
    let mut rep = [0u8; 8];
    let mut u: Urb = core::mem::zeroed();
    drain(fd, f, &mut u, rep.as_mut_ptr());
    if submit(fd, &mut u, 1, f.ep_intr_in, rep.as_mut_ptr(), 8) != 0 { return false; }
    let early = !reap(fd, 300).is_null();
    ioctl(fd, U_DISCARDURB, &mut u as *mut Urb);
    let r = if early { null_mut() } else { reap(fd, 3000) };
    r == &mut u as *mut Urb && u.status == -ENOENT
}

/// `pat`: the node is a disk that starts with it. Otherwise it is an idle HID device.
unsafe fn t_reset(path: *const u8, pat: Option<&[u8]>) -> i32 {
    let Some(d) = opendev(path, cstr(path)) else { return 1 };
    let fd = d.fd;
    let mut f = Ifc::default();
    let rc = find_if(&d, if pat.is_some() { 8 } else { 3 }, &mut f);
    check!(rc == 0 && (f.ep_intr_in > 0 || f.ep_in > 0 && f.ep_out > 0), "descriptors: interface {}", f.num);
    let mut before = ConnInfo { devnum: 0, slow: 0 };
    check!(ioctl(fd, U_CONNECTINFO, &mut before as *mut ConnInfo) == 0, "CONNECTINFO devnum {}", before.devnum);
    let speed = ioctl(fd, U_GETSPEED);
    check!(ioctl(fd, U_RESET) == 0, "RESET without a claim (errno {})", errno());
    let mut ifn = f.num as u32;
    check!(ioctl(fd, U_CLAIM, &mut ifn as *mut u32) == 0, "CLAIMINTERFACE");
    let works = || match pat { Some(p) => read_sector0(fd, &f, p), None => intr_pends(fd, &f) };
    check!(works(), "transfers work after the first reset");

    let mut rep = [0u8; 8];
    let mut u: Urb = core::mem::zeroed();
    if pat.is_none() {
        check!(submit(fd, &mut u, 1, f.ep_intr_in, rep.as_mut_ptr(), 8) == 0, "SUBMITURB pending interrupt IN");
        usleep(200000);
    }
    set_errno(0);
    let r = ioctl(fd, U_RESET);
    check!(r == 0, "RESET with a claim (errno {})", errno());
    if pat.is_none() {
        let r = reap(fd, 3000);
        check!(r == &mut u as *mut Urb && u.status == -ENOENT, "the reset ends the pending URB with -ENOENT (status {})", if r.is_null() { 99 } else { u.status });
    }
    let mut dd = [0u8; 18];
    let mut c = Ctrl { rt: 0x80, rq: 6, v: 0x0100, i: 0, l: 18, timeout: 1000, data: dd.as_mut_ptr() as *mut c_void };
    let r = ioctl(fd, U_CONTROL, &mut c as *mut Ctrl);
    check!(r == 18 && dd[..] == d.desc[..18], "the device sends the same device descriptor ({})", r);
    let mut cv = [0u8; 1];
    let mut c = Ctrl { rt: 0x80, rq: 8, v: 0, i: 0, l: 1, timeout: 1000, data: cv.as_mut_ptr() as *mut c_void };
    let r = ioctl(fd, U_CONTROL, &mut c as *mut Ctrl);
    check!(r == 1 && cv[0] != 0 && cv[0] == d.desc[18 + 5], "it is configured ({})", cv[0]);
    let fd2 = open(path, O_RDWR);
    set_errno(0);
    let r = ioctl(fd2, U_CLAIM, &mut ifn as *mut u32);
    check!(fd2 >= 0 && r < 0 && errno() == EBUSY, "the interface is still claimed: EBUSY for another open (errno {})", errno());
    close(fd2);
    check!(works(), "transfers work after the reset, without a new claim");

    // Two at once: one waits for the other.
    let pid = fork();
    if pid == 0 {
        let fd = open(path, O_RDWR);
        let bad = (0..3).filter(|_| ioctl(fd, U_RESET) != 0).count();
        _exit(if fd < 0 { 9 } else { bad as c_int });
    }
    let bad = (0..3).filter(|_| ioctl(fd, U_RESET) != 0).count();
    let mut st: c_int = -1;
    waitpid(pid, &mut st, 0);
    check!(pid > 0 && bad == 0 && st == 0, "resets from two processes at once ({} failed here, status {:#x} there)", bad, st);
    check!(works(), "transfers work after them");

    // Longer than some rounds of the hot-plug scan: it must not take the resets for an unplug.
    sleep(4);
    let mut p = PollFd { fd, events: POLLOUT, revents: 0 };
    poll(&mut p, 1, 0);
    check!(p.revents & (POLLHUP | POLLERR) == 0, "the device did not leave (revents {:#x})", p.revents);
    let mut after = ConnInfo { devnum: 0, slow: 0 };
    let r = ioctl(fd, U_CONNECTINFO, &mut after as *mut ConnInfo);
    check!(r == 0 && after.devnum == before.devnum && ioctl(fd, U_GETSPEED) == speed, "device number and speed stay ({} -> {})", before.devnum, after.devnum);
    if let Some(n) = opendev(path, cstr(path)) {
        check!(n.n == d.n && n.desc[..] == d.desc[..], "the node is there and gives the same descriptors");
        close(n.fd);
    } else { check!(false, "the node is gone"); }
    check!(works(), "transfers still work");
    close(fd);
    say!("RESET_DONE fails={}", FAILS);
    (FAILS != 0) as i32
}

// ---- alternate settings (device: .claude/skills/run-leandros/usbaltdev.py) ----------------------------------------
const ESHUTDOWN: i32 = 108;
const EIO: i32 = 5;
const ALT_IN: i32 = 0x81;
const ALT_OUT: i32 = 0x02;

/// Byte `i` of packet `seq` of setting `alt`, as usbaltdev.py `packet` makes it.
fn alt_byte(alt: u8, mps: usize, seq: u32, i: usize) -> u8 {
    match i {
        0..=3 => seq.to_le_bytes()[i],
        4 => alt,
        5 => mps as u8,
        _ => (seq as usize * 7 + i) as u8,
    }
}

/// What a read of `want` bytes from setting `alt` brought, `r` bytes in `b`: packets of `mps` bytes from number `first` on.
struct Came<'a> { r: i32, want: usize, b: &'a [u8], alt: u8, mps: usize, first: u32 }
impl Came<'_> {
    /// The first wrong byte: its place, and what should be there.
    fn wrong(&self) -> Option<(usize, u8)> {
        let n = (self.r.max(0) as usize).min(self.b.len());
        (0..n).map(|k| (k, alt_byte(self.alt, self.mps, self.first + (k / self.mps) as u32, k % self.mps))).find(|&(k, x)| self.b[k] != x)
    }
    fn ok(&self) -> bool { self.r == self.want as i32 && self.wrong().is_none() }
}
impl fmt::Display for Came<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} of {} bytes", self.r, self.want)?;
        let Some((k, x)) = self.wrong() else { return Ok(()) };
        write!(f, ", byte {} is {:02x}, not {:02x}; its packet:", k, self.b[k], x)?;
        let at = k / self.mps * self.mps;
        for c in self.b[at..].iter().take(self.mps.min(16)) { write!(f, " {:02x}", c)?; }
        Ok(())
    }
}

/// Synchronous BULK: the byte count or -errno.
unsafe fn sync_bulk(fd: c_int, ep: i32, b: &mut [u8], ms: u32) -> i32 {
    let mut x = Bulk { ep: ep as u32, len: b.len() as u32, timeout: ms, data: b.as_mut_ptr() as *mut c_void };
    let r = ioctl(fd, U_BULK, &mut x as *mut Bulk);
    if r < 0 { -errno() } else { r }
}

unsafe fn set_alt(fd: c_int, alt: u32) -> i32 {
    let mut s = SetIf { iface: 0, alt };
    if ioctl(fd, U_SETINTERFACE, &mut s as *mut SetIf) < 0 { -errno() } else { 0 }
}

/// What the device says: (setting, refused requests, packets lost, bytes received).
unsafe fn alt_state(fd: c_int) -> Option<(u8, u8, u16, u32)> {
    let mut b = [0u8; 8];
    let mut c = Ctrl { rt: 0xC0, rq: 1, v: 0, i: 0, l: 8, timeout: 2000, data: b.as_mut_ptr() as *mut c_void };
    if ioctl(fd, U_CONTROL, &mut c as *mut Ctrl) != 8 { return None; }
    Some((b[0], b[1], u16::from_le_bytes([b[2], b[3]]), u32::from_le_bytes([b[4], b[5], b[6], b[7]])))
}

/// Endpoint 81 has another packet size or type in every setting. A transfer that goes by the wrong one loses packets.
unsafe fn t_altset(path: *const u8) -> i32 {
    let Some(d) = opendev(path, cstr(path)) else { return 1 };
    let fd = d.fd;
    let mut buf = [0u8; 256];
    let mut ifn = 0u32;
    set_errno(0);
    check!(set_alt(fd, 1) == -EINVAL, "SETINTERFACE without a claim -> EINVAL (errno {})", errno());
    check!(ioctl(fd, U_CLAIM, &mut ifn as *mut u32) == 0, "CLAIMINTERFACE");
    let r = sync_bulk(fd, ALT_IN, &mut buf[..128], 5000);
    let c = Came { r, want: 128, b: &buf, alt: 0, mps: 64, first: 0 };
    check!(c.ok(), "setting 0: two packets of 64 bytes ({})", c);

    let r = set_alt(fd, 1);
    check!(r == 0, "SETINTERFACE 1 ({})", r);
    let r = sync_bulk(fd, ALT_IN, &mut buf[..64], 5000);
    let c = Came { r, want: 64, b: &buf, alt: 1, mps: 16, first: 0 };
    check!(c.ok(), "setting 1: four packets of 16 bytes on the same endpoint ({})", c);
    let r = sync_bulk(fd, ALT_OUT, &mut buf[..40], 5000);
    check!(r == 40, "setting 1: bulk OUT ({})", r);
    let s = alt_state(fd);
    check!(s == Some((1, 0, 0, 40)), "the device agrees: setting 1, nothing lost, 40 bytes received ({:?})", s);

    check!(set_alt(fd, 9) == -EINVAL, "a setting that does not exist -> EINVAL");
    let r = set_alt(fd, 3);
    check!(r == -EIO, "a setting the device refuses -> EIO ({})", r);
    let r = sync_bulk(fd, ALT_IN, &mut buf[..64], 5000);
    let c = Came { r, want: 64, b: &buf, alt: 1, mps: 16, first: 4 };
    check!(c.ok(), "after the refusal setting 1 goes on where it was ({})", c);

    set_errno(0);
    let r = ioctl(fd, U_RESET);
    check!(r == 0, "RESET in setting 1 (errno {})", errno());
    let s = alt_state(fd);
    check!(matches!(s, Some((1, 1, _, 40))), "the device is in setting 1 again ({:?})", s);
    let r = sync_bulk(fd, ALT_IN, &mut buf[..128], 5000);
    let c = Came { r, want: 128, b: &buf, alt: 1, mps: 16, first: 0 };
    check!(c.ok(), "after the reset setting 1 starts afresh ({})", c);

    // Nothing more comes in setting 1: this one waits until the setting changes. Requests on endpoint 0 run beside it.
    let mut u: Urb = core::mem::zeroed();
    let mut c: [Urb; 8] = core::mem::zeroed();
    let mut cb = [[0u8; 16]; 8];
    check!(submit(fd, &mut u, 3, ALT_IN, buf.as_mut_ptr(), 64) == 0, "SUBMITURB that finds no data");
    let mut sent = 0;
    for (u, b) in c.iter_mut().zip(cb.iter_mut()) {
        b[..8].copy_from_slice(&[0xC0, 1, 0, 0, 0, 0, 8, 0]);
        if submit(fd, u, 2, 0, b.as_mut_ptr(), 16) == 0 { sent += 1; }
    }
    let r = set_alt(fd, 2);
    check!(r == 0 && sent == 8, "SETINTERFACE 2 with transfers under way ({}, {} control URBs)", r, sent);
    let mut back = 0;
    while back < 9 && !reap(fd, 5000).is_null() { back += 1; }
    check!(back == 9 && u.status == -ESHUTDOWN, "the waiting URB ends with -ESHUTDOWN (status {}, {} of 9 back)", u.status, back);
    let good = c.iter().zip(cb.iter()).filter(|(u, b)| u.status == 0 && u.actual_length == 8 && matches!(b[8], 1 | 2)).count();
    check!(good == 8, "control URBs beside the change are right ({} of 8)", good);

    let r = sync_bulk(fd, ALT_IN, &mut buf[..64], 5000);
    let c = Came { r, want: 64, b: &buf, alt: 2, mps: 32, first: 0 };
    check!(c.ok(), "setting 2: the endpoint is an interrupt endpoint with 32 bytes ({})", c);
    let r = sync_bulk(fd, ALT_OUT, &mut buf[..8], 1000);
    check!(r == -EINVAL, "setting 2 has no bulk OUT -> EINVAL ({})", r);

    // The next owner starts with setting 0, after a release and after a close.
    check!(ioctl(fd, U_RELEASE, &mut ifn as *mut u32) == 0, "RELEASEINTERFACE");
    let s = alt_state(fd);
    check!(matches!(s, Some((0, 1, 0, 40))), "the release selects setting 0 ({:?})", s);
    check!(ioctl(fd, U_CLAIM, &mut ifn as *mut u32) == 0 && set_alt(fd, 1) == 0, "claimed again, setting 1");
    close(fd);
    let Some(d) = opendev(path, cstr(path)) else { return 1 };
    let s = alt_state(d.fd);
    check!(matches!(s, Some((0, 1, 0, 40))), "the close selects setting 0 ({:?})", s);
    check!(ioctl(d.fd, U_CLAIM, &mut ifn as *mut u32) == 0, "CLAIMINTERFACE after the close");
    let r = sync_bulk(d.fd, ALT_IN, &mut buf[..128], 5000);
    let c = Came { r, want: 128, b: &buf, alt: 0, mps: 64, first: 0 };
    check!(c.ok(), "setting 0 again: packets of 64 bytes ({})", c);
    close(d.fd);
    say!("ALTSET_DONE fails={}", FAILS);
    (FAILS != 0) as i32
}

unsafe fn t_list() -> i32 {
    let mut p = [0u8; 64];
    for b in 1..10 {
        for a in 1..128 {
            let mut w = Buf { b: [0; 768], n: 0 };
            let _ = write!(w, "/dev/bus/usb/{:03}/{:03}", b, a);
            p[..w.n].copy_from_slice(&w.b[..w.n]);
            p[w.n] = 0;
            if access(p.as_ptr(), F_OK) != 0 {
                continue;
            }
            if let Some(d) = opendev(p.as_ptr(), core::str::from_utf8_unchecked(&p[..w.n])) {
                say!("NODE {} {:04x}:{:04x}", core::str::from_utf8_unchecked(&p[..w.n]), d.vid, d.pid);
                close(d.fd);
            }
        }
    }
    0
}

#[no_mangle]
pub unsafe extern "C" fn main(argc: i32, argv: *mut *mut u8, _envp: *mut *mut u8) -> i32 {
    let arg = |i: usize| -> *const u8 { *argv.add(i) };
    let is = |i: usize, s: &[u8]| -> bool { cbytes(arg(i)) == s };
    if argc >= 2 && is(1, b"list") {
        return t_list();
    }
    if argc >= 4 && is(1, b"storage") {
        return t_storage(arg(2), arg(3));
    }
    if argc >= 3 && is(1, b"kbd") {
        return t_kbd(arg(2));
    }
    if argc >= 3 && is(1, b"reset") {
        return t_reset(arg(2), if argc >= 4 { Some(cbytes(arg(3))) } else { None });
    }
    if argc >= 3 && is(1, b"hold") {
        return t_hold(arg(2));
    }
    if argc >= 3 && is(1, b"altset") {
        return t_altset(arg(2));
    }
    if argc >= 3 && is(1, b"unplug") {
        return t_unplug(arg(2));
    }
    let m = b"usage: usbfstest list | storage <node> <pattern> | kbd <node> | unplug <node> | altset <node> | reset <node> [<pattern>]\n";
    write(2, m.as_ptr(), m.len());
    2
}
