//! v3dbocnt: V3D BO exhaustion must report ENOMEM, never EINTR (Pi 5 cosmic-comp 4K spin).
//!
//!   1 MANY    create 8192 4 KiB BOs: the old 1024-live-BO cap must be gone
//!   2 EXHAUST create 1 GiB BOs until one fails: errno must be ENOMEM (EINTR would make libdrm retry forever)
//!   3 RECOVER close everything: a fresh BO can be created again
//!
//! Prints "<name>: PASS|FAIL|SKIP"; exit code = failures. SKIP without a v3d render node.
#![no_std]
#![no_main]
#![feature(c_variadic)]
#![allow(non_camel_case_types)]

#[path = "../../muslrt/rt.rs"]
mod rt;

use core::ffi::c_void;

type c_int = i32;
type c_uint = u32;
type c_ulong = u64;
type size_t = usize;

const O_RDWR: c_int = 0o2;
const IOCTL_V3D_CREATE_BO: c_ulong = 0xC0106442;
const IOCTL_GEM_CLOSE: c_ulong = 0x40086409;
const EINTR: i32 = 4;
const ENOMEM: i32 = 12;
const MANY: usize = 8192;
const MAX_BIG: usize = 8;

extern "C" {
    pub fn write(fd: c_int, buf: *const c_void, count: size_t) -> isize;
    pub fn open(path: *const u8, oflag: c_int, ...) -> c_int;
    pub fn exit(status: c_int) -> !;
    pub fn ioctl(fd: c_int, request: c_ulong, ...) -> c_int;
    pub fn __errno_location() -> *mut c_int;
}

#[repr(C)] #[derive(Default, Clone, Copy)] struct CreateBo { size: u32, flags: u32, handle: u32, offset: u32 }
#[repr(C)] #[derive(Default, Clone, Copy)] struct GemClose { handle: u32, pad: u32 }

unsafe fn errno() -> i32 { *__errno_location() }

/// Ok(handle) or Err(errno). A raw ioctl, so an EINTR is seen here rather than retried.
unsafe fn create(fd: c_int, size: u32) -> Result<u32, i32> {
    let mut c = CreateBo { size, ..Default::default() };
    if ioctl(fd, IOCTL_V3D_CREATE_BO, &mut c as *mut CreateBo) == 0 { Ok(c.handle) } else { Err(errno()) }
}
unsafe fn close_h(fd: c_int, h: u32) {
    let mut g = GemClose { handle: h, pad: 0 };
    ioctl(fd, IOCTL_GEM_CLOSE, &mut g as *mut GemClose);
}

fn say(s: &[u8]) { unsafe { write(1, s.as_ptr() as *const c_void, s.len()); } }
fn num(label: &[u8], v: u64) {
    say(label);
    let mut buf = [0u8; 21];
    let mut n = 0;
    let mut x = v;
    if x == 0 { buf[0] = b'0'; n = 1; }
    while x > 0 { buf[n] = b'0' + (x % 10) as u8; n += 1; x /= 10; }
    let mut out = [0u8; 22];
    for i in 0..n { out[i] = buf[n - 1 - i]; }
    out[n] = b'\n';
    say(&out[..n + 1]);
}
fn report(name: &[u8], ok: bool) -> bool {
    say(name);
    say(if ok { b": PASS\n" } else { b": FAIL\n" });
    ok
}

static mut HANDLES: [u32; MANY] = [0; MANY];

#[no_mangle]
pub unsafe extern "C" fn main(_argc: i32, _argv: *mut *mut u8, _envp: *mut *mut u8) -> i32 {
    let fd = open(b"/dev/dri/renderD128\0".as_ptr(), O_RDWR);
    if fd < 0 { say(b"V3DBOCNT (no renderD128): SKIP\n"); return 0; }
    // A node without CREATE_BO (virtio paths) answers the probe with an error other than success.
    let probe = match create(fd, 4096) { Ok(h) => h, Err(_) => { say(b"V3DBOCNT (no v3d CREATE_BO): SKIP\n"); return 0; } };
    close_h(fd, probe);
    let mut fails = 0;

    let mut made = 0usize;
    let mut many_err = 0;
    while made < MANY {
        match create(fd, 4096) {
            Ok(h) => { HANDLES[made] = h; made += 1; }
            Err(e) => { many_err = e; break; }
        }
    }
    num(b"  small BOs created=", made as u64);
    if many_err != 0 { num(b"  stopped with errno=", many_err as u64); }
    if !report(b"V3DBO_MANY", made == MANY) { fails += 1; }

    // Exhaustion: 1 GiB BOs cannot all fit (4 GiB GPU VA, finite RAM), so one must fail.
    let mut big = [0u32; MAX_BIG];
    let mut nbig = 0usize;
    let mut big_err = 0;
    while nbig < MAX_BIG {
        match create(fd, 1 << 30) {
            Ok(h) => { big[nbig] = h; nbig += 1; }
            Err(e) => { big_err = e; break; }
        }
    }
    num(b"  1 GiB BOs created=", nbig as u64);
    num(b"  exhaustion errno=", big_err as u64);
    if big_err == EINTR { say(b"  EINTR: libdrm would spin forever\n"); }
    if !report(b"V3DBO_ENOMEM", big_err == ENOMEM) { fails += 1; }

    for i in 0..nbig { close_h(fd, big[i]); }
    for i in 0..made { close_h(fd, HANDLES[i]); }
    let again = create(fd, 4096);
    if let Ok(h) = again { close_h(fd, h); }
    if !report(b"V3DBO_RECOVER", again.is_ok()) { fails += 1; }
    fails
}

#[panic_handler]
fn panic(_info: &core::panic::PanicInfo) -> ! {
    unsafe { exit(134); }
}
