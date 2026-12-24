//! i915test — the G3 i915 UAPI, end to end, the way Mesa iris drives it.
//!
//! Runs against whatever answers /dev/dri/renderD128 as `i915`: in QEMU that
//! is the fake device (`i915.fake=2`, a soft command streamer executes the
//! batches); on the laptop it is the real node (`i915.uapi=1`), where every
//! step up to the first EXECBUFFER2 must pass and execution is expected to
//! answer ENODEV until hardware submission is wired (the test says so).
//!
//! What is asserted (identity and data, not just "ioctl returned 0"):
//!   identity: VERSION name, sysfs vendor/device, GETPARAM chipset/EUs/
//!             softpin/timestamp, QUERY topology/engines/memory regions with
//!             the two-pass length protocol, hwconfig -> -ENODEV;
//!   memory:   GEM_CREATE(+EXT system region), MMAP_OFFSET + mmap, PWRITE
//!             visible through the mapping and PREAD seeing CPU writes;
//!             tiling/caching/madvise/set-domain round trips;
//!   contexts: VM_CREATE, CONTEXT_CREATE_EXT with SETPARAM VM + ENGINES,
//!             GETPARAM VM/GTT_SIZE/ENGINES, DESTROY + second DESTROY;
//!   execution: a softpinned batch at a 48-bit address storing into a BO at
//!             another 48-bit address (the CPU mapping must see the value:
//!             proves the VM binding), syncobj signal (fence array) + WAIT,
//!             timeline-fence extension + TIMELINE_WAIT, GEM_BUSY/WAIT, a
//!             faulting batch counted in GET_RESET_STATS, unpinned -> EINVAL;
//!   sharing:  PRIME export/import round trip.
//!
//! Prints "<name>: PASS/FAIL"; exit code = failures. `i915test -v` adds detail.

#![no_std]
#![no_main]
#![feature(c_variadic)]
#![allow(non_camel_case_types)]

#[path = "../../muslrt/rt.rs"]
mod rt;
#[path = "../../drmsmoke/src/vbltest.rs"]
mod vbltest;
#[allow(unused_imports)]
use rt::syscall;

use core::ffi::c_void;

type c_int = i32;
type c_ulong = u64;

const O_RDWR: c_int = 0o2;
const PROT_READ: c_int = 1;
const PROT_WRITE: c_int = 2;
const MAP_SHARED: c_int = 1;
const ENOENT: i32 = 2;
const EACCES: i32 = 13;
const EINVAL: i32 = 22;
const ENODEV: i32 = 19;

extern "C" {
    pub fn write(fd: c_int, buf: *const c_void, count: usize) -> isize;
    pub fn read(fd: c_int, buf: *mut c_void, count: usize) -> isize;
    pub fn open(path: *const u8, oflag: c_int, ...) -> c_int;
    pub fn close(fd: c_int) -> c_int;
    pub fn ioctl(fd: c_int, request: c_ulong, ...) -> c_int;
    pub fn mmap(addr: *mut c_void, len: usize, prot: c_int, flags: c_int, fd: c_int, offset: i64) -> *mut c_void;
    pub fn munmap(addr: *mut c_void, len: usize) -> c_int;
    pub fn __errno_location() -> *mut c_int;
    pub fn fork() -> c_int;
    pub fn pipe(fds: *mut c_int) -> c_int;
    pub fn kill(pid: c_int, sig: c_int) -> c_int;
    pub fn waitpid(pid: c_int, status: *mut c_int, options: c_int) -> c_int;
    pub fn _exit(code: c_int) -> !;
    pub fn setresuid(r: u32, e: u32, s: u32) -> c_int;
    pub fn ftruncate(fd: c_int, len: i64) -> c_int;
    pub fn socketpair(domain: c_int, ty: c_int, proto: c_int, sv: *mut c_int) -> c_int;
    pub fn sendmsg(fd: c_int, msg: *const MsgHdr, flags: c_int) -> isize;
    pub fn recvmsg(fd: c_int, msg: *mut MsgHdr, flags: c_int) -> isize;
    pub fn statvfs(path: *const u8, buf: *mut u64) -> c_int;
    pub fn fstat(fd: c_int, buf: *mut u64) -> c_int;
    pub fn poll(fds: *mut PollFd, nfds: u64, timeout: c_int) -> c_int;
}

#[repr(C)]
pub struct PollFd { fd: c_int, events: i16, revents: i16 }



// ── ioctl codes ──────────────────────────────────────────────────────────────

const DRM_IOCTL_VERSION: c_ulong = 0xC040_6400;
const DRM_IOCTL_GET_CAP: c_ulong = 0xC010_640C;
const DRM_IOCTL_MODE_ADDFB2: c_ulong = 0xC068_64B8;
const DRM_IOCTL_MODE_RMFB: c_ulong = 0xC004_64AF;
const DRM_IOCTL_GEM_CLOSE: c_ulong = 0x4008_6409;
const DRM_IOCTL_PRIME_HANDLE_TO_FD: c_ulong = 0xC00C_642D;
const DRM_IOCTL_PRIME_FD_TO_HANDLE: c_ulong = 0xC00C_642E;
const DRM_IOCTL_SYNCOBJ_CREATE: c_ulong = 0xC008_64BF;
const DRM_IOCTL_SYNCOBJ_DESTROY: c_ulong = 0xC008_64C0;
const DRM_IOCTL_SYNCOBJ_WAIT: c_ulong = 0xC020_64C3;
const DRM_IOCTL_SYNCOBJ_TIMELINE_WAIT: c_ulong = 0xC028_64CA;

const I915_GETPARAM: c_ulong = 0xC010_6446;
const I915_QUERY: c_ulong = 0xC010_6479;
const I915_GEM_CREATE: c_ulong = 0xC010_645B;
const I915_GEM_CREATE_EXT: c_ulong = 0xC018_647C;
const I915_GEM_MMAP_OFFSET: c_ulong = 0xC020_6464;
const I915_GEM_PWRITE: c_ulong = 0x4020_645D;
const I915_GEM_PREAD: c_ulong = 0x4020_645C;
const I915_GEM_SET_DOMAIN: c_ulong = 0x400C_645F;
const I915_GEM_SET_TILING: c_ulong = 0xC010_6461;
const I915_GEM_GET_TILING: c_ulong = 0xC010_6462;
const I915_GEM_GET_CACHING: c_ulong = 0xC008_6470;
const I915_GEM_MADVISE: c_ulong = 0xC00C_6466;
const I915_GEM_BUSY: c_ulong = 0xC008_6457;
const I915_GEM_WAIT: c_ulong = 0xC010_646C;
const I915_GEM_EXECBUFFER2_WR: c_ulong = 0xC040_6469;
const I915_GEM_CONTEXT_CREATE_EXT: c_ulong = 0xC010_646D;
const I915_GEM_CONTEXT_DESTROY: c_ulong = 0x4008_646E;
const I915_GEM_CONTEXT_GETPARAM: c_ulong = 0xC018_6474;
const I915_GEM_CONTEXT_SETPARAM: c_ulong = 0xC018_6475;
const I915_GEM_VM_CREATE: c_ulong = 0xC010_647A;
const I915_GEM_VM_DESTROY: c_ulong = 0x4010_647B;
const I915_REG_READ: c_ulong = 0xC010_6471;
const I915_GET_RESET_STATS: c_ulong = 0xC018_6472;
const I915_GEM_GET_APERTURE: c_ulong = 0x8010_6463;

// ── structures (i915_drm.h / drm.h) ──────────────────────────────────────────

#[repr(C)] #[derive(Default)]
struct DrmVersion { major: i32, minor: i32, patch: i32, _pad: i32, name_len: usize, name: u64, date_len: usize, date: u64, desc_len: usize, desc: u64 }
#[repr(C)] #[derive(Default)]
struct Getparam { param: i32, _pad: u32, value: u64 }
#[repr(C)] #[derive(Default)]
struct Query { num_items: u32, flags: u32, items: u64 }
#[repr(C)] #[derive(Default, Clone, Copy)]
struct QueryItem { id: u64, length: i32, flags: u32, data: u64 }
#[repr(C)] #[derive(Default)]
struct GemCreate { size: u64, handle: u32, _pad: u32 }
#[repr(C)] #[derive(Default)]
struct GetCap { capability: u64, value: u64 }
#[repr(C)] #[derive(Default)]
struct FbCmd2 { fb_id: u32, width: u32, height: u32, pixel_format: u32, flags: u32, handles: [u32; 4], pitches: [u32; 4],
    offsets: [u32; 4], _pad: u32, modifier: [u64; 4] }
#[repr(C)] #[derive(Default)]
struct GemCreateExt { size: u64, handle: u32, flags: u32, ext: u64 }
#[repr(C)] #[derive(Default)]
struct UserExt { next: u64, name: u32, flags: u32, rsvd: [u32; 4] }
#[repr(C)] #[derive(Default)]
struct ExtRegions { base: UserExt, pad: u32, num: u32, regions: u64 }
#[repr(C)] #[derive(Default)]
struct MmapOffset { handle: u32, _pad: u32, offset: u64, flags: u64, ext: u64 }

/// drm_i915_gem_mmap (legacy GEM_MMAP, lane i915ddb).
#[repr(C)] #[derive(Default)]
struct GemMmap { handle: u32, _pad: u32, offset: u64, size: u64, addr_ptr: u64, flags: u64 }
const I915_GEM_MMAP: c_ulong = 0xC028_645E;
#[repr(C)] #[derive(Default)]
struct Prw { handle: u32, _pad: u32, offset: u64, size: u64, data: u64 }
#[repr(C)] #[derive(Default)]
struct SetDomain { handle: u32, read: u32, write: u32 }
#[repr(C)] #[derive(Default)]
struct Tiling { handle: u32, mode: u32, stride: u32, swizzle: u32 }
#[repr(C)] #[derive(Default)]
struct HandleVal { handle: u32, val: u32 }
#[repr(C)] #[derive(Default)]
struct Madvise { handle: u32, madv: u32, retained: u32 }
#[repr(C)] #[derive(Default)]
struct GemWait { handle: u32, flags: u32, timeout: i64 }
#[repr(C)] #[derive(Default)]
struct Execbuf2 { buffers: u64, count: u32, start: u32, len: u32, dr1: u32, dr4: u32, ncliprects: u32, cliprects: u64, flags: u64, rsvd1: u64, rsvd2: u64 }
#[repr(C)] #[derive(Default, Clone, Copy)]
struct ExecObj { handle: u32, nreloc: u32, relocs: u64, align: u64, offset: u64, flags: u64, rsvd1: u64, rsvd2: u64 }
#[repr(C)] #[derive(Default, Clone, Copy)]
struct ExecFence { handle: u32, flags: u32 }
#[repr(C)] #[derive(Default)]
struct TimelineExt { base: UserExt, count: u64, handles: u64, values: u64 }
#[repr(C)] #[derive(Default)]
struct CtxCreateExt { id: u32, flags: u32, ext: u64 }
#[repr(C)] #[derive(Default, Clone, Copy)]
struct CtxParam { ctx: u32, size: u32, param: u64, value: u64 }
#[repr(C)] #[derive(Default)]
struct CtxSetparamExt { base: UserExt, p: CtxParam }
#[repr(C)] #[derive(Default)]
struct VmControl { ext: u64, flags: u32, id: u32 }
#[repr(C)] #[derive(Default)]
struct RegRead { offset: u64, val: u64 }
#[repr(C)] #[derive(Default)]
struct ResetStats { ctx: u32, flags: u32, resets: u32, active: u32, pending: u32, pad: u32 }
#[repr(C)] #[derive(Default)]
struct Aperture { size: u64, avail: u64 }
#[repr(C)] #[derive(Default)]
struct PrimeHandle { handle: u32, flags: u32, fd: i32 }
#[repr(C)] #[derive(Default)]
struct SyncobjCreate { handle: u32, flags: u32 }
#[repr(C)] #[derive(Default)]
struct SyncobjWait { handles: u64, timeout: i64, count: u32, flags: u32, first: u32, pad: u32 }
#[repr(C)] #[derive(Default)]
struct TimelineWait { handles: u64, points: u64, timeout: i64, count: u32, flags: u32, first: u32, pad: u32 }

// ── output ───────────────────────────────────────────────────────────────────

static mut VERBOSE: bool = false;
static mut FAILS: i32 = 0;

fn out(s: &[u8]) { unsafe { write(1, s.as_ptr() as *const c_void, s.len()); } }
fn out_num(v: u64, hex: bool) {
    let mut b = [0u8; 20];
    let mut i = b.len();
    let mut v = v;
    let base = if hex { 16 } else { 10 };
    if v == 0 { out(b"0"); return; }
    while v > 0 { i -= 1; b[i] = b"0123456789abcdef"[(v % base) as usize]; v /= base; }
    if hex { out(b"0x"); }
    out(&b[i..]);
}
fn note(what: &[u8], v: u64) {
    if unsafe { VERBOSE } { out(b"    "); out(what); out(b" = "); out_num(v, true); out(b"\n"); }
}
fn report(name: &[u8], ok: bool) {
    { // One write: a kernel console line must not splice into the verdict.
        let mut vline = [0u8; 160];
        let vn = name.len().min(140);
        vline[..vn].copy_from_slice(&name[..vn]);
        let vsuf: &[u8] = if ok { b": PASS\n" } else { b": FAIL\n" };
        vline[vn..vn + 7].copy_from_slice(vsuf);
        out(&vline[..vn + 7]); }
    if !ok { unsafe { FAILS += 1; } }
}
fn errno() -> i32 { unsafe { *__errno_location() } }

/// ioctl -> Ok or Err(errno).
fn io<T>(fd: c_int, req: c_ulong, arg: &mut T) -> Result<(), i32> {
    let r = unsafe { ioctl(fd, req, arg as *mut T) };
    if r == 0 { Ok(()) } else { Err(errno()) }
}

fn getparam(fd: c_int, p: i32) -> Option<i32> {
    let mut v: i32 = -1;
    let mut g = Getparam { param: p, _pad: 0, value: &mut v as *mut i32 as u64 };
    io(fd, I915_GETPARAM, &mut g).ok().map(|_| v)
}

/// Two-pass QUERY of one item: (length or -errno, data).
fn query(fd: c_int, id: u64, buf: &mut [u8]) -> i32 {
    let mut it = QueryItem { id, ..Default::default() };
    let mut q = Query { num_items: 1, flags: 0, items: &mut it as *mut QueryItem as u64 };
    if io(fd, I915_QUERY, &mut q).is_err() { return i32::MIN; }
    if it.length <= 0 || it.length as usize > buf.len() { return it.length; }
    it.data = buf.as_mut_ptr() as u64;
    if io(fd, I915_QUERY, &mut q).is_err() { return i32::MIN; }
    it.length
}

fn read_file(path: &[u8], buf: &mut [u8]) -> usize {
    let fd = unsafe { open(path.as_ptr(), 0) };
    if fd < 0 { return 0; }
    let n = unsafe { read(fd, buf.as_mut_ptr() as *mut c_void, buf.len()) };
    unsafe { close(fd); }
    if n < 0 { 0 } else { n as usize }
}

/// The `f` line of /proc/sysstat (GPU fence waits that found a fence
/// pending): [waits, spin_hits, spin_ns, sleep_ns, spin_max_ns, spin_us].
fn fence_stat() -> Option<[i64; 6]> {
    static mut BUF: [u8; 1 << 20] = [0; 1 << 20];
    let b = unsafe { &mut *core::ptr::addr_of_mut!(BUF) };
    let fd = unsafe { open(b"/proc/sysstat\0".as_ptr(), 0) };
    if fd < 0 { return None; }
    let mut n = 0usize;
    while n < b.len() {
        let r = unsafe { read(fd, b[n..].as_mut_ptr() as *mut c_void, b.len() - n) };
        if r <= 0 { break; }
        n += r as usize;
    }
    unsafe { close(fd); }
    let line = b[..n].split(|&c| c == b'\n').find(|l| l.starts_with(b"f "))?;
    let mut v = [0i64; 6];
    let mut it = line[2..].split(|&c| c == b' ');
    for x in v.iter_mut() {
        let w = it.next()?;
        let (neg, d) = if w.first() == Some(&b'-') { (true, &w[1..]) } else { (false, w) };
        let mut a = 0i64;
        for &c in d { if !c.is_ascii_digit() { return None; } a = a * 10 + (c - b'0') as i64; }
        *x = if neg { -a } else { a };
    }
    Some(v)
}

/// `name value` line of /proc/i915.
fn proc_i915(key: &[u8]) -> Option<u64> {
    let mut b = [0u8; 8192];
    let n = read_file(b"/proc/i915\0", &mut b);
    for line in b[..n].split(|&c| c == b'\n') {
        if line.len() > key.len() && line.starts_with(key) && line[key.len()] == b' ' {
            let mut v = 0u64;
            for &c in &line[key.len() + 1..] { if !c.is_ascii_digit() { break; } v = v * 10 + (c - b'0') as u64; }
            return Some(v);
        }
    }
    None
}

/// MMAP_OFFSET with `flags` (1 WC, 2 WB, 3 UC): the fake offset, 0 on error.
fn mmap_offset(fd: c_int, h: u32, flags: u64) -> u64 {
    let mut m = MmapOffset { handle: h, flags, ..Default::default() };
    if io(fd, I915_GEM_MMAP_OFFSET, &mut m).is_err() { 0 } else { m.offset }
}

fn gem_create(fd: c_int, size: u64) -> u32 {
    let mut c = GemCreate { size, ..Default::default() };
    if io(fd, I915_GEM_CREATE, &mut c).is_ok() { c.handle } else { 0 }
}

fn gem_close(fd: c_int, h: u32) -> Result<(), i32> {
    let mut c = HandleVal { handle: h, val: 0 };
    io(fd, DRM_IOCTL_GEM_CLOSE, &mut c)
}

fn map(fd: c_int, h: u32, size: usize) -> *mut u32 {
    let mut m = MmapOffset { handle: h, flags: 2 /* WB */, ..Default::default() };
    if io(fd, I915_GEM_MMAP_OFFSET, &mut m).is_err() { return core::ptr::null_mut(); }
    let p = unsafe { mmap(core::ptr::null_mut(), size, PROT_READ | PROT_WRITE, MAP_SHARED, fd, m.offset as i64) };
    if p as isize == -1 { core::ptr::null_mut() } else { p as *mut u32 }
}

fn syncobj(fd: c_int) -> u32 {
    let mut c = SyncobjCreate::default();
    if io(fd, DRM_IOCTL_SYNCOBJ_CREATE, &mut c).is_ok() { c.handle } else { 0 }
}

const PINNED: u64 = 1 << 4;
const B48: u64 = 1 << 3;
const WRITE: u64 = 1 << 2;
const EXEC_NO_RELOC: u64 = 1 << 11;
const EXEC_HANDLE_LUT: u64 = 1 << 12;
const EXEC_BATCH_FIRST: u64 = 1 << 18;
const EXEC_FENCE_ARRAY: u64 = 1 << 19;
const EXEC_USE_EXTENSIONS: u64 = 1 << 21;

/// Canonical form of a 48-bit GPU address.
fn canon(a: u64) -> u64 { (((a << 16) as i64) >> 16) as u64 }

fn sdi(b: &mut [u32], at: usize, va: u64, v: u32) -> usize {
    b[at] = (0x20 << 23) | 2;
    b[at + 1] = va as u32;
    b[at + 2] = (va >> 32) as u32;
    b[at + 3] = v;
    at + 4
}

// ── coherency (lane/gpucoh) ──────────────────────────────────────────────────
//
// What Mesa iris relies on, on an LLC part, with changing data so a stale
// line cannot pass by accident:
//   coh_cpu_gpu_cpu_{rcs,bcs}: the CPU writes a new pattern through a WB mmap
//     (and a fresh batch), the GPU copies it (MI_COPY_MEM_MEM) to another
//     object, the CPU reads the copy after GEM_WAIT: CPU->GPU and GPU->CPU,
//     every iteration, 64 cache lines spread over 64 KiB;
//   coh_cross_engine_implicit_sync: a bcs batch writes, an rcs batch queued
//     right behind it (no wait in between) must see the write;
//   coh_dmabuf_two_process: a forked producer (its own open and VM) writes a
//     PRIME-shared object on the GPU and returns at once; the consumer
//     copies it on the GPU without waiting: implicit sync across processes.
// Each test prints the iterations that saw stale data (expected 0).
// Not covered: the sampler/L3 path (textures) and render-target writes.

static mut COH_ONLY: bool = false;
const COH_ITERS: u32 = 200;
const SRC_VA: u64 = 0x0000_0001_0000_0000;
const DST_VA: u64 = 0x0000_0001_0010_0000;
const CB_VA: u64 = 0x0000_0001_0020_0000;
const SH_VA: u64 = 0x0000_0001_0030_0000;
const COH_SIZE: u64 = 64 << 10;

fn mix(i: u32, k: u32) -> u32 { (i.wrapping_mul(0x9E37_79B9) ^ k.wrapping_mul(0x85EB_CA6B)).rotate_left(k & 31) | 1 }

fn copy_mm(b: &mut [u32], at: usize, dst: u64, src: u64) -> usize {
    b[at] = (0x2E << 23) | 3; // MI_COPY_MEM_MEM, PPGTT
    b[at + 1] = dst as u32;
    b[at + 2] = (dst >> 32) as u32;
    b[at + 3] = src as u32;
    b[at + 4] = (src >> 32) as u32;
    at + 5
}

// ── relocations (lane i915reloc) ─────────────────────────────────────────────
//
// iHD on Gen9 submits with relocations (its softpin switch is only read by
// the APO path, Tiger Lake and later): unpinned objects the kernel places
// and reports back in exec_object.offset, and relocation entries it patches
// when their presumed_offset is stale.

#[repr(C)] #[derive(Default, Clone, Copy)]
struct Reloc { target: u32, delta: u32, offset: u64, presumed: u64, read: u32, write: u32 }

fn has(hay: &[u8], needle: &[u8]) -> bool { hay.windows(needle.len()).any(|w| w == needle) }

unsafe fn reloc_cases(fd: c_int) {
    let bh = gem_create(fd, 4096);
    let th = gem_create(fd, 4096);
    let bp = map(fd, bh, 4096);
    let tp = map(fd, th, 4096);
    if bp.is_null() || tp.is_null() { report(b"reloc_setup", false); return; }
    let b = core::slice::from_raw_parts_mut(bp, 1024);
    let addr = |b: &[u32]| b[1] as u64 | (b[2] as u64) << 32;

    // 1. Both objects unpinned; the batch's MI_STORE_DATA_IMM address
    //    (dwords 1-2, byte 4) is a relocation to target + 8. The target has
    //    no 48B flag, so it must land below 4 GiB.
    let i = sdi(b, 0, 0, 0x7E1_0C01);
    b[i] = 0x0A << 23;
    let mut rel = [Reloc { target: th, delta: 8, offset: 4, presumed: 0, read: 2, write: 2 }];
    let mut objs = [
        ExecObj { handle: bh, nreloc: 1, relocs: rel.as_mut_ptr() as u64, flags: B48, ..Default::default() },
        ExecObj { handle: th, flags: WRITE, ..Default::default() },
    ];
    let mut eb = Execbuf2 { buffers: objs.as_mut_ptr() as u64, count: 2, flags: EXEC_BATCH_FIRST | 1, ..Default::default() };
    let r = io(fd, I915_GEM_EXECBUFFER2_WR, &mut eb);
    if r == Err(ENODEV) { out(b"    relocations: hardware execution off here, skipped\n"); return; }
    let toff = objs[1].offset;
    let ok = r.is_ok() && wait_bo(fd, th);
    note(b"reloc target offset", toff);
    note(b"reloc batch offset", objs[0].offset);
    report(b"reloc_unpinned_placed_and_patched", ok && toff != 0 && toff + 4096 <= 1 << 32 && objs[0].offset != 0
           && rel[0].presumed == toff && addr(&b[..]) == toff + 8 && *tp.add(2) == 0x7E1_0C01);

    // 2. presumed_offset right: the entry is skipped (the batch keeps the
    //    address userspace wrote, +16 here, not the relocation's +8) - with
    //    and without I915_EXEC_NO_RELOC.
    for (k, flags) in [(0u32, 0u64), (1, EXEC_NO_RELOC)] {
        let i = sdi(b, 0, toff + 16 + 4 * k as u64, 0x7E1_0C02 + k);
        b[i] = 0x0A << 23;
        let mut eb = Execbuf2 { buffers: objs.as_mut_ptr() as u64, count: 2, flags: EXEC_BATCH_FIRST | 1 | flags, ..Default::default() };
        let ok = io(fd, I915_GEM_EXECBUFFER2_WR, &mut eb).is_ok() && wait_bo(fd, th);
        report(if k == 0 { &b"reloc_presumed_offset_skips"[..] } else { &b"reloc_no_reloc_flag_skips"[..] },
               ok && addr(&b[..]) == toff + 16 + 4 * k as u64 && *tp.add(4 + k as usize) == 0x7E1_0C02 + k && objs[1].offset == toff);
    }

    // 3. HANDLE_LUT (target = exec-list index 1) with a softpinned batch
    //    next to the unpinned target; presumed 0 is stale, so it is patched.
    let i = sdi(b, 0, 0, 0x7E1_0C04);
    b[i] = 0x0A << 23;
    core::ptr::write_volatile(&mut rel[0], Reloc { target: 1, delta: 24, offset: 4, presumed: 0, read: 2, write: 2 });
    objs[0].offset = canon(0x0000_7FFE_0000_0000);
    objs[0].flags = PINNED | B48;
    let mut eb = Execbuf2 { buffers: objs.as_mut_ptr() as u64, count: 2, flags: EXEC_BATCH_FIRST | EXEC_HANDLE_LUT | 1, ..Default::default() };
    let ok = io(fd, I915_GEM_EXECBUFFER2_WR, &mut eb).is_ok() && wait_bo(fd, th);
    report(b"reloc_handle_lut_mixed_pinned", ok && addr(&b[..]) == toff + 24 && *tp.add(6) == 0x7E1_0C04
           && objs[0].offset == canon(0x0000_7FFE_0000_0000) && objs[1].offset == toff);

    // 4. Bounds: a 64-bit write past the end, a target outside the list.
    core::ptr::write_volatile(&mut rel[0], Reloc { target: th, delta: 0, offset: 4092, presumed: 0, read: 2, write: 0 });
    let mut eb = Execbuf2 { buffers: objs.as_mut_ptr() as u64, count: 2, flags: EXEC_BATCH_FIRST | 1, ..Default::default() };
    let past = io(fd, I915_GEM_EXECBUFFER2_WR, &mut eb);
    let mut pb = [0u8; 8192];
    let n = read_file(b"/proc/i915\0", &mut pb);
    core::ptr::write_volatile(&mut rel[0], Reloc { target: 0xFFFF, delta: 0, offset: 4, presumed: 0, read: 2, write: 0 });
    let missing = io(fd, I915_GEM_EXECBUFFER2_WR, &mut eb);
    report(b"reloc_bounds_rejected", past == Err(EINVAL) && missing == Err(ENOENT));
    // The error ring names the failing ioctl and why, without uapi_log.
    report(b"proc_i915_error_ring_names_reloc", has(&pb[..n], b"EXECBUFFER2 -22") && has(&pb[..n], b"reloc: offset"));

    let _ = gem_close(fd, bh);
    let _ = gem_close(fd, th);
}

/// Submit `objs` (batch first) on the default context; `ring` 1 = rcs, 3 = bcs.
fn exec(fd: c_int, objs: &mut [ExecObj], ring: u64) -> bool {
    let mut eb = Execbuf2 { buffers: objs.as_mut_ptr() as u64, count: objs.len() as u32,
        flags: EXEC_NO_RELOC | EXEC_BATCH_FIRST | ring, ..Default::default() };
    io(fd, I915_GEM_EXECBUFFER2_WR, &mut eb).is_ok()
}

fn wait_bo(fd: c_int, h: u32) -> bool {
    let mut gw = GemWait { handle: h, flags: 0, timeout: 5_000_000_000 };
    io(fd, I915_GEM_WAIT, &mut gw).is_ok()
}

fn obj(h: u32, va: u64, write: bool) -> ExecObj {
    ExecObj { handle: h, offset: canon(va), flags: PINNED | B48 | if write { WRITE } else { 0 }, ..Default::default() }
}

/// Dword index of line `k` in iteration `i`: 64 lines 1 KiB apart, the dword
/// inside the line moving with `i`.
fn slot(i: u32, k: u32) -> usize { (k * 256 + (i * 5 + k) % 16) as usize }

unsafe fn coh_copy(fd: c_int, ring: u64, name: &[u8]) {
    let (sh, dh, bh) = (gem_create(fd, COH_SIZE), gem_create(fd, COH_SIZE), gem_create(fd, 8192));
    let (sp, dp, bp) = (map(fd, sh, COH_SIZE as usize), map(fd, dh, COH_SIZE as usize), map(fd, bh, 8192));
    if sh == 0 || dh == 0 || bh == 0 || sp.is_null() || dp.is_null() || bp.is_null() { report(name, false); return; }
    let (mut bad, mut errs) = (0u32, 0u32);
    for i in 0..COH_ITERS {
        for k in 0..64 { *sp.add(slot(i, k)) = mix(i, k); }
        let b = core::slice::from_raw_parts_mut(bp, 2048);
        let mut at = 0;
        for k in 0..64 {
            let off = slot(i, k) as u64 * 4;
            at = copy_mm(b, at, DST_VA + off, SRC_VA + off);
        }
        b[at] = 0x0A << 23;
        let mut objs = [obj(bh, CB_VA, false), obj(sh, SRC_VA, false), obj(dh, DST_VA, true)];
        if !exec(fd, &mut objs, ring) || !wait_bo(fd, dh) { errs += 1; continue; }
        let wrong = (0..64).filter(|&k| *dp.add(slot(i, k)) != mix(i, k)).count();
        if wrong != 0 {
            if bad < 3 { note(b"  iteration << 32 | stale lines", (i as u64) << 32 | wrong as u64); }
            bad += 1;
        }
    }
    note(b"  iterations with stale data", bad as u64);
    if errs != 0 { note(b"  exec/wait errors", errs as u64); }
    report(name, bad == 0 && errs == 0);
    munmap(sp as *mut c_void, COH_SIZE as usize);
    munmap(dp as *mut c_void, COH_SIZE as usize);
    munmap(bp as *mut c_void, 8192);
    let _ = (gem_close(fd, sh), gem_close(fd, dh), gem_close(fd, bh));
}

unsafe fn coh_cross_engine(fd: c_int) {
    let name = b"coh_cross_engine_implicit_sync";
    let (sh, dh, b1, b2) = (gem_create(fd, COH_SIZE), gem_create(fd, COH_SIZE), gem_create(fd, 8192), gem_create(fd, 8192));
    let (dp, p1, p2) = (map(fd, dh, COH_SIZE as usize), map(fd, b1, 8192), map(fd, b2, 8192));
    if sh == 0 || dh == 0 || b1 == 0 || b2 == 0 || dp.is_null() || p1.is_null() || p2.is_null() { report(name, false); return; }
    let (mut bad, mut errs) = (0u32, 0u32);
    for i in 0..COH_ITERS {
        let w = core::slice::from_raw_parts_mut(p1, 2048);
        let c = core::slice::from_raw_parts_mut(p2, 2048);
        let (mut a, mut z) = (0, 0);
        for r in 0..4 {
            for k in 0..16 {
                let off = slot(i, k) as u64 * 4;
                a = sdi(w, a, SRC_VA + off, if r == 3 { mix(i, k) } else { !0 });
            }
        }
        for k in 0..16 {
            let off = slot(i, k) as u64 * 4;
            z = copy_mm(c, z, DST_VA + off, SRC_VA + off);
        }
        w[a] = 0x0A << 23;
        c[z] = 0x0A << 23;
        let mut o1 = [obj(b1, CB_VA, false), obj(sh, SRC_VA, true)];
        let mut o2 = [obj(b2, CB_VA + 0x10000, false), obj(sh, SRC_VA, false), obj(dh, DST_VA, true)];
        // bcs writes, rcs reads right behind it: the kernel must order them.
        if !exec(fd, &mut o1, 3) || !exec(fd, &mut o2, 1) || !wait_bo(fd, dh) || !wait_bo(fd, sh) { errs += 1; continue; }
        if (0..16).any(|k| *dp.add(slot(i, k)) != mix(i, k)) { bad += 1; }
    }
    note(b"  iterations with stale data", bad as u64);
    if errs != 0 { note(b"  exec/wait errors", errs as u64); }
    report(name, bad == 0 && errs == 0);
    munmap(dp as *mut c_void, COH_SIZE as usize);
    munmap(p1 as *mut c_void, 8192);
    munmap(p2 as *mut c_void, 8192);
    let _ = (gem_close(fd, sh), gem_close(fd, dh), gem_close(fd, b1), gem_close(fd, b2));
}

unsafe fn coh_two_process(fd: c_int) {
    let name = b"coh_dmabuf_two_process";
    let (sh, dh, bh) = (gem_create(fd, COH_SIZE), gem_create(fd, COH_SIZE), gem_create(fd, 8192));
    let (dp, bp) = (map(fd, dh, COH_SIZE as usize), map(fd, bh, 8192));
    let mut ph = PrimeHandle { handle: sh, flags: 2 /* RDWR, inherited by the child */, fd: -1 };
    let mut c2p = [-1; 2];
    let mut p2c = [-1; 2];
    if sh == 0 || dh == 0 || bh == 0 || dp.is_null() || bp.is_null() || io(fd, DRM_IOCTL_PRIME_HANDLE_TO_FD, &mut ph).is_err()
        || pipe(c2p.as_mut_ptr()) != 0 || pipe(p2c.as_mut_ptr()) != 0 {
        report(name, false);
        return;
    }
    let pid = fork();
    if pid == 0 {
        // Producer: its own open (own VM), the object through PRIME.
        let cfd = open(b"/dev/dri/renderD128\0".as_ptr(), O_RDWR);
        let mut im = PrimeHandle { handle: 0, flags: 0, fd: ph.fd };
        if cfd < 0 || io(cfd, DRM_IOCTL_PRIME_FD_TO_HANDLE, &mut im).is_err() { _exit(2); }
        let cb = gem_create(cfd, 8192);
        let cp = map(cfd, cb, 8192);
        if cb == 0 || cp.is_null() { _exit(2); }
        let mut tok = [0u8; 4];
        for i in 0..COH_ITERS {
            let b = core::slice::from_raw_parts_mut(cp, 2048);
            let mut a = 0;
            // Several passes so the consumer's copy is queued while this runs.
            for r in 0..4 {
                for k in 0..16 { a = sdi(b, a, SH_VA + slot(i, k) as u64 * 4, if r == 3 { mix(i, k) } else { !0 }); }
            }
            b[a] = 0x0A << 23;
            let mut o = [obj(cb, CB_VA, false), obj(im.handle, SH_VA, true)];
            if !exec(cfd, &mut o, 1) { _exit(3); }
            if write(c2p[1], tok.as_ptr() as *const c_void, 4) != 4 { _exit(4); }
            if read(p2c[0], tok.as_mut_ptr() as *mut c_void, 4) != 4 { _exit(5); }
            // The batch buffer is rewritten next: our own request must be done.
            let _ = wait_bo(cfd, cb);
        }
        _exit(0);
    }
    let (mut bad, mut errs) = (0u32, 0u32);
    if pid > 0 {
        let mut tok = [0u8; 4];
        for i in 0..COH_ITERS {
            if read(c2p[0], tok.as_mut_ptr() as *mut c_void, 4) != 4 { errs += 1; break; }
            let b = core::slice::from_raw_parts_mut(bp, 2048);
            let mut z = 0;
            for k in 0..16 {
                let off = slot(i, k) as u64 * 4;
                z = copy_mm(b, z, DST_VA + off, SH_VA + off);
            }
            b[z] = 0x0A << 23;
            // No wait on the producer: the copy must still see its writes.
            let mut o = [obj(bh, CB_VA, false), obj(sh, SH_VA, false), obj(dh, DST_VA, true)];
            if !exec(fd, &mut o, 1) || !wait_bo(fd, dh) { errs += 1; }
            else if (0..16).any(|k| *dp.add(slot(i, k)) != mix(i, k)) { bad += 1; }
            if write(p2c[1], tok.as_ptr() as *const c_void, 4) != 4 { errs += 1; break; }
        }
        let mut st = 0;
        waitpid(pid, &mut st, 0);
        if st != 0 { note(b"  producer exit status", st as u64); errs += 1; }
    } else {
        errs += 1;
    }
    note(b"  iterations with stale data", bad as u64);
    if errs != 0 { note(b"  exec/wait/pipe errors", errs as u64); }
    report(name, pid > 0 && bad == 0 && errs == 0);
    for f in [c2p[0], c2p[1], p2c[0], p2c[1], ph.fd] { close(f); }
    munmap(dp as *mut c_void, COH_SIZE as usize);
    munmap(bp as *mut c_void, 8192);
    let _ = (gem_close(fd, sh), gem_close(fd, dh), gem_close(fd, bh));
}

unsafe fn coherency(fd: c_int) {
    out(b"--- i915test: coherency (CPU WB <-> GPU, cross-engine, cross-process) ---\n");
    coh_copy(fd, 1, b"coh_cpu_gpu_cpu_rcs");
    coh_copy(fd, 3, b"coh_cpu_gpu_cpu_bcs");
    coh_cross_engine(fd);
    coh_two_process(fd);
    ctx_engine_slots(fd);
    ctx_priority(fd);
}

/// CONTEXT_PARAM_PRIORITY: above 0 only with CAP_SYS_NICE, below for everybody.
unsafe fn ctx_priority(fd: c_int) {
    let set = |v: i64| {
        let mut p = CtxParam { ctx: 0, size: 0, param: 0x6, value: v as u64 };
        io(fd, I915_GEM_CONTEXT_SETPARAM, &mut p)
    };
    report(b"ctx_priority_raise_with_cap", set(100).is_ok() && set(0).is_ok());
    let pid = fork();
    if pid == 0 {
        let ok = setresuid(1000, 1000, 1000) == 0 && set(1) == Err(1) && set(-1).is_ok() && set(0).is_ok();
        _exit(if ok { 0 } else { 1 });
    }
    let mut st = -1;
    waitpid(pid, &mut st, 0);
    report(b"ctx_priority_raise_eperm", pid > 0 && st == 0);
}

/// One logical context per engine-map slot (lane/compfix). iris on gen9
/// creates ONE context with the engine map [rcs0, rcs0]: render batches on
/// slot 0, compute batches on slot 1, each relying on its own hardware state
/// (PIPELINE_SELECT, STATE_BASE_ADDRESS emitted once). Linux gives each slot
/// its own LRC image; sharing one made every render batch after the first
/// compute flush draw and blit nothing (boot 16, i915gltest comp-*). Here
/// slot 0 loads CS_GPR0 = A, slot 1 loads B, the default (map-less) context
/// loads C — all context-saved — then each stores its CS_GPR0: every one
/// must still see its own value.
unsafe fn ctx_engine_slots(fd: c_int) {
    let name = b"ctx_engine_slots_own_state";
    const GPR0: u32 = 0x2600; // RCS CS_GPR0 (low dword)
    let mut engines = [0u16; 8]; // u64 extensions, then (class, instance) x2: rcs0, rcs0
    let mut sp_eng = CtxSetparamExt { base: UserExt::default(),
        p: CtxParam { ctx: 0, size: 16, param: 0xa, value: engines.as_mut_ptr() as u64 } };
    let mut cc = CtxCreateExt { id: 0, flags: 1, ext: &mut sp_eng as *mut CtxSetparamExt as u64 };
    let (bh, dh) = (gem_create(fd, 8192), gem_create(fd, 4096));
    let (bp, dp) = (map(fd, bh, 8192), map(fd, dh, 4096));
    if io(fd, I915_GEM_CONTEXT_CREATE_EXT, &mut cc).is_err() || cc.id == 0 || bh == 0 || dh == 0 || bp.is_null() || dp.is_null() {
        report(name, false);
        return;
    }
    let ctx = cc.id;
    let b = core::slice::from_raw_parts_mut(bp, 2048);
    let lri = |b: &mut [u32], at: usize, v: u32| {
        b[at] = (0x22 << 23) | 1; b[at + 1] = GPR0; b[at + 2] = v; b[at + 3] = 0x0A << 23;
    };
    let srm = |b: &mut [u32], at: usize, va: u64| {
        b[at] = (0x24 << 23) | 2; b[at + 1] = GPR0; b[at + 2] = va as u32; b[at + 3] = (va >> 32) as u32; b[at + 4] = 0x0A << 23;
    };
    // Six batches 256 bytes apart in one object (batch_start_offset).
    lri(b, 0, 0xA0A0_0001);   // slot 0
    lri(b, 64, 0xB1B1_0002);  // slot 1
    lri(b, 128, 0xC0C0_0003); // default context, legacy rcs
    srm(b, 192, DST_VA);
    srm(b, 256, DST_VA + 4);
    srm(b, 320, DST_VA + 8);
    for i in 0..4 { *dp.add(i) = 0xDEAD_0000 | i as u32; }
    // (batch_start_offset, ring / map slot, context)
    let steps: [(u32, u64, u32); 6] = [(0, 0, ctx), (256, 1, ctx), (512, 1, 0), (768, 0, ctx), (1024, 1, ctx), (1280, 1, 0)];
    let mut errs = 0u32;
    for &(start, ring, c) in steps.iter() {
        let mut objs = [obj(bh, CB_VA, false), obj(dh, DST_VA, true)];
        let mut eb = Execbuf2 { buffers: objs.as_mut_ptr() as u64, count: 2, start,
            flags: EXEC_NO_RELOC | EXEC_BATCH_FIRST | ring, rsvd1: c as u64, ..Default::default() };
        if io(fd, I915_GEM_EXECBUFFER2_WR, &mut eb).is_err() { errs += 1; }
    }
    if !wait_bo(fd, dh) { errs += 1; }
    let got = [*dp, *dp.add(1), *dp.add(2)];
    note(b"  slot 0 CS_GPR0", got[0] as u64);
    note(b"  slot 1 CS_GPR0", got[1] as u64);
    note(b"  default context CS_GPR0", got[2] as u64);
    if errs != 0 { note(b"  exec/wait errors", errs as u64); }
    let ok = errs == 0 && got == [0xA0A0_0001, 0xB1B1_0002, 0xC0C0_0003];
    if !ok && got[0] == 0xB1B1_0002 {
        out(b"    slot 0 read slot 1's CS_GPR0: the engine-map slots share one context image\n");
    }
    report(name, ok);
    let mut cd = HandleVal { handle: ctx, val: 0 };
    let _ = io(fd, I915_GEM_CONTEXT_DESTROY, &mut cd);
    munmap(bp as *mut c_void, 8192);
    munmap(dp as *mut c_void, 4096);
    let _ = (gem_close(fd, bh), gem_close(fd, dh));
}

/// A new engine map gives a context new logical contexts, also while requests of
/// the old ones wait: the next request does not see their registers.
unsafe fn ctx_new_engine_map(fd: c_int) {
    const GPR0: u32 = 0x2600; // RCS CS_GPR0 (low dword)
    const OLD: u32 = 0xE0E0_0005;
    let mut engines = [0u16; 8]; // u64 extensions, then (class, instance) x2: rcs0, rcs0
    let mut cc = CtxCreateExt::default();
    let (bh, dh) = (gem_create(fd, 4096), gem_create(fd, 4096));
    let (bp, dp) = (map(fd, bh, 4096), map(fd, dh, 4096));
    if io(fd, I915_GEM_CONTEXT_CREATE_EXT, &mut cc).is_err() || bh == 0 || dh == 0 || bp.is_null() || dp.is_null() {
        report(b"ctx_new_engine_map", false);
        return;
    }
    let mut set = || {
        let mut p = CtxParam { ctx: cc.id, size: 16, param: 0xa, value: engines.as_mut_ptr() as u64 };
        io(fd, I915_GEM_CONTEXT_SETPARAM, &mut p).is_ok()
    };
    for (k, v) in [(0x22 << 23) | 1, GPR0, OLD, 0x0A << 23].into_iter().enumerate() { *bp.add(k) = v; }
    for (n, at) in [(0u64, 64usize), (1, 128)] {
        let va = DST_VA + n * 4;
        for (k, v) in [(0x24 << 23) | 2, GPR0, va as u32, (va >> 32) as u32, 0x0A << 23].into_iter().enumerate() { *bp.add(at + k) = v; }
    }
    *dp = 0;
    *dp.add(1) = OLD;
    let run = |start: u32| {
        let mut objs = [obj(bh, CB_VA, false), obj(dh, DST_VA, true)];
        let mut eb = Execbuf2 { buffers: objs.as_mut_ptr() as u64, count: 2, start,
            flags: EXEC_NO_RELOC | EXEC_BATCH_FIRST, rsvd1: cc.id as u64, ..Default::default() };
        io(fd, I915_GEM_EXECBUFFER2_WR, &mut eb).is_ok()
    };
    let mut ok = set();
    for _ in 0..200 { ok &= run(0); }
    ok &= run(256) && set() && run(512) && wait_bo(fd, dh);
    let (old, new) = (core::ptr::read_volatile(dp), core::ptr::read_volatile(dp.add(1)));
    note(b"  CS_GPR0 before the new map", old as u64);
    note(b"  CS_GPR0 after it", new as u64);
    report(b"ctx_new_engine_map", ok && old == OLD && new != OLD);
    let mut cd = HandleVal { handle: cc.id, val: 0 };
    let _ = io(fd, I915_GEM_CONTEXT_DESTROY, &mut cd);
    munmap(bp as *mut c_void, 4096);
    munmap(dp as *mut c_void, 4096);
    let _ = (gem_close(fd, bh), gem_close(fd, dh));
}

// ── wakebench (lane/gpuwake) ─────────────────────────────────────────────────
//
// `i915test wakebench [N]`: a forked waiter parks in TIMELINE_WAIT
// (WAIT_FOR_SUBMIT) on point k while the parent submits a batch signalling
// point k, N times, ~2 ms apart. Every submit therefore wakes a parked
// syncobj waiter (`syncobj_install`, and the fake engine's completion hint) —
// the wake pattern that was a system-wide herd before lane/gpuwake. Read
// /proc/wakestat and /proc/lockstat around it. Fails only if a wait fails.

/// One open file can have so much memory in contexts that ran something, then
/// ENOMEM. A destroyed context makes room, and other open files are not
/// affected. With several open files there are more such contexts than places in
/// the global GTT: each keeps its registers.
unsafe fn ctx_limit() {
    const ENOMEM: i32 = 12;
    const GPR0: u32 = 0x2600; // RCS CS_GPR0 (low dword)
    const STEP: usize = 8; // dwords from batch to batch
    const N: usize = 1100; // more than the 1024 places
    const FDS: usize = 4;
    // (open file, context)
    static mut IDS: [(usize, u32); N] = [(0, 0); N];
    let ids = &mut *core::ptr::addr_of_mut!(IDS);
    // drivers/src/i915/ctxslots.rs `total` and `per_open`, in contexts with a 16 KiB ring (144 KiB each).
    let most = (meminfo_kib(b"MemTotal:").min(2 << 20) / 8 / 3 / 144) as usize;
    let run = |fd: c_int, bh: u32, dh: u32, start: usize, ctx: u32| -> i32 {
        let mut o = [obj(bh, CB_VA, false), obj(dh, DST_VA, true)];
        let mut eb = Execbuf2 { buffers: o.as_mut_ptr() as u64, count: 2, start: start as u32 * 4,
            flags: EXEC_NO_RELOC | EXEC_BATCH_FIRST | 1, rsvd1: ctx as u64, ..Default::default() };
        io(fd, I915_GEM_EXECBUFFER2_WR, &mut eb).err().unwrap_or(0)
    };
    // Batch i loads CS_GPR0 with a value of its own, batch N + i stores it to dword i.
    let val = |i: usize| 0x5A00_0000 | i as u32;
    let bytes = 2 * N * STEP * 4;
    let objects = |fd: c_int| -> (u32, u32, *mut u32) {
        let (bh, dh) = (gem_create(fd, bytes as u64), gem_create(fd, N as u64 * 4));
        let (p, d) = (map(fd, bh, bytes), map(fd, dh, N * 4));
        if bh == 0 || dh == 0 || p.is_null() || d.is_null() { return (0, 0, core::ptr::null_mut()); }
        for i in 0..N {
            let (l, s, va) = (p.add(i * STEP), p.add((N + i) * STEP), DST_VA + i as u64 * 4);
            for (k, v) in [(0x22 << 23) | 1, GPR0, val(i), 0x0A << 23].into_iter().enumerate() { *l.add(k) = v; }
            for (k, v) in [(0x24 << 23) | 2, GPR0, va as u32, (va >> 32) as u32, 0x0A << 23].into_iter().enumerate() { *s.add(k) = v; }
            *d.add(i) = 0;
        }
        munmap(p as *mut c_void, bytes);
        (bh, dh, d)
    };
    let new = |fd: c_int| -> u32 {
        let mut cc = CtxCreateExt::default();
        if io(fd, I915_GEM_CONTEXT_CREATE_EXT, &mut cc).is_ok() { cc.id } else { 0 }
    };
    let mut fds = [-1; FDS];
    let mut objs = [(0u32, 0u32, core::ptr::null_mut::<u32>()); FDS];
    for f in 0..FDS {
        fds[f] = open(b"/dev/dri/renderD128\0".as_ptr(), O_RDWR);
        objs[f] = objects(fds[f]);
    }
    let setup = objs.iter().all(|o| o.0 != 0);
    report(b"ctx_limit_setup", setup);
    if !setup { for fd in fds { close(fd); } return; }
    let (mut ran, mut last) = (0, 0);
    for f in 0..FDS {
        let (from, mut e) = (ran, 0);
        while e == 0 && ran < N {
            let c = new(fds[f]);
            if c == 0 { e = -1; break; }
            e = run(fds[f], objs[f].0, objs[f].1, ran * STEP, c);
            if e == 0 { ids[ran] = (f, c); ran += 1; }
        }
        if f == 0 {
            last = ran.saturating_sub(1);
            note(b"contexts of one open file that ran", ran as u64);
            // MemTotal can differ a little from what the driver counts.
            report(b"ctx_limit_enomem", e == ENOMEM && ran.abs_diff(most) <= 1 + most / 50);
        }
        if f == 1 { report(b"ctx_limit_other_open_runs", ran > from); }
    }
    note(b"contexts of all open files that ran", ran as u64);
    if ran < N { out(b"    fewer contexts than places in the global GTT: this machine has too little memory to test eviction\n"); }
    let mut errs = 0u64;
    for i in 0..ran { let (f, c) = ids[i]; if run(fds[f], objs[f].0, objs[f].1, (N + i) * STEP, c) != 0 { errs += 1; } }
    for f in 0..FDS { if !wait_bo(fds[f], objs[f].1) { errs += 1; } }
    let kept = (0..ran).filter(|&i| core::ptr::read_volatile(objs[ids[i].0].2.add(i)) == val(i)).count();
    note(b"contexts that kept their registers", kept as u64);
    report(b"ctx_evicted_keep_state", ran > 0 && errs == 0 && kept == ran);
    let mut d = HandleVal { handle: ids[last].1, val: 0 };
    let gone = io(fds[0], I915_GEM_CONTEXT_DESTROY, &mut d).is_ok();
    // Hardware frees the memory when it sees that the last request is done.
    let mut e = ENOMEM;
    let c = new(fds[0]);
    for _ in 0..100 {
        e = run(fds[0], objs[0].0, objs[0].1, 0, c);
        if e != ENOMEM { break; }
        sleep_ms(10);
    }
    report(b"ctx_limit_destroy_makes_room", gone && e == 0);
    for f in 0..FDS { munmap(objs[f].2 as *mut c_void, N * 4); close(fds[f]); }
}

unsafe fn sleep_ms(ms: u64) {
    let ts = [0i64, (ms * 1_000_000) as i64];
    #[cfg(target_arch = "x86_64")]
    let nr = 35;
    #[cfg(target_arch = "aarch64")]
    let nr = 101;
    syscall(nr, ts.as_ptr(), core::ptr::null_mut::<i64>());
}

unsafe fn wakebench(fd: c_int, n: u32) {
    let bh = gem_create(fd, 4096);
    let bp = map(fd, bh, 4096);
    let tl = syncobj(fd);
    if bh == 0 || bp.is_null() || tl == 0 { report(b"wakebench_setup", false); return; }
    *bp = 0x0A << 23; // MI_BATCH_BUFFER_END
    let t0 = mono_ms();
    let child = fork();
    if child == 0 {
        for k in 1..=n as u64 {
            let mut hs = [tl];
            let mut pts = [k];
            let mut tw = TimelineWait { handles: hs.as_mut_ptr() as u64, points: pts.as_mut_ptr() as u64,
                timeout: i64::MAX, count: 1, flags: 1 | 2 /* WAIT_ALL | WAIT_FOR_SUBMIT */, ..Default::default() };
            if io(fd, DRM_IOCTL_SYNCOBJ_TIMELINE_WAIT, &mut tw).is_err() { _exit(2); }
        }
        _exit(0);
    }
    let mut errs = 0u32;
    for k in 1..=n as u64 {
        sleep_ms(2);
        let mut objs = [obj(bh, CB_VA, false)];
        let mut tf = [ExecFence { handle: tl, flags: 2 /* SIGNAL */ }];
        let mut pts = [k];
        let mut ext = TimelineExt { base: UserExt::default(), count: 1, handles: tf.as_mut_ptr() as u64, values: pts.as_mut_ptr() as u64 };
        let mut eb = Execbuf2 { buffers: objs.as_mut_ptr() as u64, count: 1, cliprects: &mut ext as *mut TimelineExt as u64,
            flags: EXEC_NO_RELOC | EXEC_BATCH_FIRST | EXEC_USE_EXTENSIONS | 1, ..Default::default() };
        if io(fd, I915_GEM_EXECBUFFER2_WR, &mut eb).is_err() { errs += 1; }
    }
    let mut st = 0;
    let ok = child > 0 && waitpid(child, &mut st, 0) == child && st == 0 && errs == 0;
    note(b"wakebench submits", n as u64);
    note(b"wakebench ms", mono_ms() - t0);
    if errs != 0 { note(b"  exec errors", errs as u64); }
    report(b"wakebench", ok);
    munmap(bp as *mut c_void, 4096);
    let mut dd = HandleVal { handle: tl, val: 0 };
    let _ = io(fd, DRM_IOCTL_SYNCOBJ_DESTROY, &mut dd);
    let _ = gem_close(fd, bh);
}

/// X-tiled (or, `ytile`, Y-tiled: `yt`/`ytb`) scanout: the same image in a linear and an X-tiled framebuffer is
/// flipped linear, tiled, linear; the kernel (`i915.kmscrc=1`) logs the pipe
/// CRC after each flip and the two linear CRCs must equal the tiled one.
unsafe fn kms_xtilescan(ext: bool, ytile: bool, ccs: bool) -> i32 {
    let ytile = ytile || ccs;
    let cfd = open(b"/dev/dri/card0\0".as_ptr(), O_RDWR);
    if cfd < 0 { return 1; }
    let mut dummy = 0u64;
    if io(cfd, DRM_IOCTL_SET_MASTER, &mut dummy).is_err() { out(b"    (card0 has another master: stop the compositor)\n"); return 1; }
    // ext: the external pipe B (CRTC 2, plane 32, already lit); 3840x2168 fbs, cropped to the mode.
    // Y tiles are 32 rows: the external fb is 2176 rows high for them.
    let (w, hgt, pitch) = if ext { (3840u32, if ytile { 2176u32 } else { 2168u32 }, 15360u32) } else { (2560u32, 1600u32, 10240u32) };
    // CCS: the aux plane follows the main surface (pitch: width / 8 bytes in whole 128 B tiles; rows: height / 16 in whole 32-row tiles).
    let aux_pitch = ((w / 8 + 127) & !127) as usize;
    let aux_size = aux_pitch * ((hgt as usize / 16 + 31) & !31);
    let main_size = pitch as usize * hgt as usize;
    let size = if ccs { main_size + aux_size } else { main_size };
    let pat = |x: u32, y: u32| -> u32 { (x & 255) << 16 | (y & 255) << 8 | ((x ^ y) & 255) };
    let mut ids = [0u32; 4];
    for k in 0..(if ccs { 4 } else { 3 }) {
        // k = 2: negative control, declared X-tiled but holding the linear layout (its CRC must differ).
        let tiled = k >= 1;
        // CCS: k = 3 is a correct Y layout with a mis-laid aux (garbage: "compressed" blocks), k = 2 the linear layout declared CCS.
        let lay_tiled = k == 1 || ccs && k == 3;
        let h = gem_create(cfd, size as u64);
        let p = map(cfd, h, size);
        report(if tiled { b"xtile_map_tiled" } else { b"xtile_map_linear" }, h != 0 && !p.is_null());
        if p.is_null() { return 1; }
        for y in 0..hgt {
            for x in 0..w {
                let idx = if lay_tiled && ytile {
                    // Y tile: 128 B x 32 rows; inside, 16-byte columns of 32 rows.
                    let bx = x * 4;
                    (((y / 32) * (pitch / 128) + bx / 128) * 4096 + ((bx % 128) / 16) * 512 + (y % 32) * 16 + bx % 16) as usize / 4
                } else if lay_tiled { (((y / 8) * (pitch / 512) + (x * 4) / 512) * 4096 + (y % 8) * 512 + (x * 4) % 512) as usize / 4 } else { (y * (pitch / 4) + x) as usize };
                core::ptr::write_volatile(p.add(idx), pat(x, y));
            }
        }
        if ccs {
            let aux = (p as *mut u8).add(main_size);
            for i in 0..aux_size { core::ptr::write_volatile(aux.add(i), if k == 3 { 0x55 } else { 0 }); }
        }
        let mut fc = FbCmd2 { width: w, height: hgt, pixel_format: 0x3432_5258, flags: 2, ..Default::default() };
        fc.handles[0] = h;
        fc.pitches[0] = pitch;
        if tiled { fc.modifier[0] = if ccs { 0x0100_0000_0000_0004 } else if ytile { 0x0100_0000_0000_0002 } else { 0x0100_0000_0000_0001 }; }
        if ccs && tiled { fc.modifier[1] = fc.modifier[0]; fc.handles[1] = h; fc.pitches[1] = aux_pitch as u32; fc.offsets[1] = main_size as u32; }
        let ok = io(cfd, DRM_IOCTL_MODE_ADDFB2, &mut fc).is_ok() && fc.fb_id != 0;
        report(if tiled { b"xtile_addfb_tiled" } else { b"xtile_addfb_linear" }, ok);
        if !ok { return 1; }
        ids[k] = fc.fb_id;
    }
    let mut fails = 0;
    if ext {
        // Light pipe B (CRTC 2, connector 0x101) in 3840x2160@30 (CEA 297 MHz), the external
        // monitor's mode on the laptop; the greeter's exit leaves the pipe dark.
        let mut mi = [0u8; 68];
        let put16 = |m: &mut [u8; 68], o: usize, v: u16| { m[o..o + 2].copy_from_slice(&v.to_le_bytes()); };
        mi[0..4].copy_from_slice(&297000u32.to_le_bytes());
        put16(&mut mi, 4, 3840); put16(&mut mi, 6, 4016); put16(&mut mi, 8, 4104); put16(&mut mi, 10, 4400);
        put16(&mut mi, 14, 2160); put16(&mut mi, 16, 2168); put16(&mut mi, 18, 2178); put16(&mut mi, 20, 2250);
        mi[24..28].copy_from_slice(&30u32.to_le_bytes());
        mi[32..32 + 8].copy_from_slice(b"3840x216");
        let mut pb = PropBlob { data: mi.as_ptr() as u64, length: 68, blob_id: 0 };
        if io(cfd, DRM_IOCTL_MODE_CREATEPROPBLOB, &mut pb).is_err() { out(b"    (no mode blob)\n"); return 1; }
        let light = [(70u32, 2u64)];
        let crtc = [(60u32, 1u64), (61u32, pb.blob_id as u64)];
        let st = plane_state(2, ids[0], 3840, 2160, -1);
        let r = atomic_objs(cfd, &[(0x101, &light), (2, &crtc), (32, &st[..10])], ATOMIC_ALLOW_MODESET | FLIP_EVENT, 0xB9);
        let okm = r.is_ok() && matches!(read_event(cfd, 3000), Some((2, 0xB9, _)));
        report(b"xtile_b_modeset", okm);
        if !okm { return 1; }
        sleep_ms(500);
    }
    for (i, &k) in (if ccs { &[0usize, 1, 0, 2, 0, 3, 0][..] } else { &[0usize, 1, 0, 2, 0][..] }).iter().enumerate() {
        let a = if ext {
            let st = plane_state(2, ids[k], 3840, 2160, -1);
            atomic_objs(cfd, &[(32, &st[..10])], FLIP_EVENT, 0xB0 + i as u64).is_ok()
        } else {
            let prim = [(P_FB_ID, ids[k] as u64), (P_CRTC_ID, 1)];
            atomic(cfd, PLANE_PRIMARY, &prim, FLIP_EVENT, 0xB0 + i as u64).is_ok()
        };
        let ev = read_event(cfd, 1000);
        let okf = a && matches!(ev, Some((2, _, _)));
        report(b"xtile_flip", okf);
        if !okf { fails += 1; }
        sleep_ms(400);
    }
    if !ext {
        // The cursor plane over a scanned-out X-tiled primary: image, then moves, each commit's event.
        let st = [(P_FB_ID, ids[1] as u64), (P_CRTC_ID, 1)];
        let t_ok = atomic(cfd, PLANE_PRIMARY, &st, FLIP_EVENT, 0xD0).is_ok() && matches!(read_event(cfd, 1000), Some((2, 0xD0, _)));
        let mut cd = CreateDumb { width: 64, height: 64, bpp: 32, ..Default::default() };
        let dumb = io(cfd, DRM_IOCTL_MODE_CREATE_DUMB, &mut cd).is_ok() && cd.handle != 0;
        let mut cf = FbCmd2 { width: 64, height: 64, pixel_format: 0x3432_5241, ..Default::default() };
        cf.handles[0] = cd.handle;
        cf.pitches[0] = cd.pitch;
        let cadded = dumb && io(cfd, DRM_IOCTL_MODE_ADDFB2, &mut cf).is_ok() && cf.fb_id != 0;
        let cur = [(P_CRTC_ID, 1u64), (P_FB_ID, cf.fb_id as u64), (P_CRTC_X, 100), (P_CRTC_Y, 100),
            (P_CRTC_W, 64), (P_CRTC_H, 64), (P_SRC_X, 0), (P_SRC_Y, 0), (P_SRC_W, 64 << 16), (P_SRC_H, 64 << 16)];
        let mut cok = t_ok && cadded && atomic(cfd, PLANE_CURSOR, &cur, FLIP_EVENT, 0xD1).is_ok() && matches!(read_event(cfd, 1000), Some((2, 0xD1, _)));
        for (i, x) in [300u64, 700, 1100].iter().enumerate() {
            cok = cok && atomic(cfd, PLANE_CURSOR, &[(P_CRTC_X, *x), (P_CRTC_Y, 100 + 200 * i as u64)], FLIP_EVENT, 0xD2 + i as u64).is_ok()
                && matches!(read_event(cfd, 1000), Some((2, u, _)) if u == 0xD2 + i as u64);
            sleep_ms(100);
        }
        report(b"xtile_cursor_moves_over_tiled_primary", cok);
        if !cok { fails += 1; }
    }
    fails
}

#[no_mangle]
pub unsafe extern "C" fn main(argc_c: i32, argv: *mut *mut u8, _envp: *mut *mut u8) -> i32 {
    let argc = argc_c as isize;
    let mut churn_only = 0u32;
    let mut wake_only = 0u32;
    let mut vblrate_only = 0u32;
    let mut infence_only = false;
    let mut holds_only = false;
    let mut hw = false;
    let mut xtile_only = false;
    let mut xtile_ext = false;
    let mut xtile_y = false;
    let mut xtile_ccs = false;
    for i in 1..argc.max(1) as usize {
        if argv.is_null() { break; }
        let a = *argv.add(i);
        if a.is_null() { continue; }
        // `i915test infence` (suite i915infence, i915.fake_exec_ms=300): NONBLOCK commits with a pending IN_FENCE_FD.
        if *a == b'i' && *a.add(1) == b'n' && *a.add(2) == b'f' { infence_only = true; }
        // `i915test holds` (suite i915infence): PREAD/PWRITE of a busy object while it is closed, or its caller stopped or killed.
        if *a == b'h' && *a.add(1) == b'o' && *a.add(2) == b'l' { holds_only = true; }
        // `i915test infence hw`: the real-hardware latency measurement (needs DRM master: stop the compositor).
        if *a == b'h' && *a.add(1) == b'w' { hw = true; }
        // `i915test xtilescan`: flip a linear, an X-tiled and a linear fb of one image (needs DRM master and i915.kmscrc=1).
        if *a == b'x' && *a.add(1) == b't' { xtile_only = true; }
        // `i915test xtb`: the same on the lit external pipe B (needs i915.kmscrc=1, DRM master).
        if *a == b'x' && *a.add(1) == b't' && *a.add(2) == b'b' { xtile_ext = true; }
        // `i915test yt` / `ytb`: the same with a Y-tiled (I915_FORMAT_MOD_Y_TILED) framebuffer.
        if *a == b'y' && *a.add(1) == b't' { xtile_only = true; xtile_y = true; }
        if *a == b'y' && *a.add(1) == b't' && *a.add(2) == b'b' { xtile_ext = true; }
        // `i915test ytc` / `ytcb`: Y_TILED_CCS (render decompression) with an all-zero ("uncompressed") aux surface.
        if *a == b'y' && *a.add(1) == b't' && *a.add(2) == b'c' { xtile_ccs = true; }
        if *a == b'y' && *a.add(1) == b't' && *a.add(2) == b'c' && *a.add(3) == b'b' { xtile_ext = true; }
        if *a == b'-' && *a.add(1) == b'v' { VERBOSE = true; }
        if *a == b'c' && *a.add(1) == b'o' && *a.add(2) == b'h' { COH_ONLY = true; }
        // `i915test churn [N]`: only the BO-lifetime churn, N iterations.
        if *a == b'c' && *a.add(1) == b'h' && *a.add(2) == b'u' { churn_only = CHURN_ITERS; }
        // `i915test wakebench [N]`: only the syncobj wake benchmark.
        if *a == b'w' && *a.add(1) == b'a' && *a.add(2) == b'k' { wake_only = 1000; }
        // `i915test vblrate [N]`: N chained relative-1 vblank events (default 600).
        if *a == b'v' && *a.add(1) == b'b' && *a.add(2) == b'l' { vblrate_only = 600; }
        if *a >= b'0' && *a <= b'9' {
            let mut n = 0u32;
            let mut p = a;
            while *p >= b'0' && *p <= b'9' { n = n.saturating_mul(10).saturating_add((*p - b'0') as u32); p = p.add(1); }
            if churn_only != 0 && n > 0 { churn_only = n; }
            if wake_only != 0 && n > 0 { wake_only = n; }
            if vblrate_only != 0 && n > 0 { vblrate_only = n; }
        }
    }
    out(b"--- i915test: G3 i915 UAPI ---\n");
    let fd = open(b"/dev/dri/renderD128\0".as_ptr(), O_RDWR);
    report(b"open_render_node", fd >= 0);
    if fd < 0 { return 1; }

    // ── identity ─────────────────────────────────────────────────────────────
    let mut name = [0u8; 32];
    let mut v = DrmVersion { name_len: name.len(), name: name.as_mut_ptr() as u64, ..Default::default() };
    let ok = io(fd, DRM_IOCTL_VERSION, &mut v).is_ok() && &name[..v.name_len.min(32)] == b"i915";
    report(b"version_name_i915", ok);
    if !ok { out(b"    (not an i915 node: boot with i915.fake=2 in QEMU, i915.uapi=1 on the laptop)\n"); return 1; }
    if xtile_only {
        let fl = kms_xtilescan(xtile_ext, xtile_y, xtile_ccs);
        close(fd);
        out(b"--- i915test xtilescan done, failures = ");
        out_num(fl as u64, false);
        out(b"\n");
        return fl;
    }
    if infence_only {
        INFENCE_HW = hw;
        let fl = kms_infence(fd);
        let fl = if INFENCE_HW { fl } else { kms_infence_b(fd) };
        close(fd);
        out(b"--- i915test infence done, failures = ");
        out_num(fl as u64, false);
        out(b" ---\n");
        return fl;
    }
    if holds_only {
        prw_holds(fd);
        close(fd);
        out(b"--- i915test holds done, failures = ");
        out_num(FAILS as u64, false);
        out(b" ---\n");
        return FAILS;
    }
    if vblrate_only != 0 {
        let fl = vbltest::rate(b"/dev/dri/card0\0", vblrate_only) as i32;
        close(fd);
        out(b"--- i915test vblrate done, failures = ");
        out_num(fl as u64, false);
        out(b" ---\n");
        return fl;
    }
    if wake_only != 0 {
        wakebench(fd, wake_only);
        close(fd);
        out(b"--- i915test wakebench done, failures = ");
        out_num(FAILS as u64, false);
        out(b" ---\n");
        return FAILS;
    }
    if churn_only != 0 {
        churn(fd, churn_only);
        close(fd);
        out(b"--- i915test churn done, failures = ");
        out_num(FAILS as u64, false);
        out(b" ---\n");
        return FAILS;
    }
    if COH_ONLY {
        // `i915test coh` (init runs it for i915.autotest=1): only the
        // coherency checks, nothing that hangs or resets an engine.
        coherency(fd);
        close(fd);
        out(b"--- i915test coh done, failures = ");
        out_num(FAILS as u64, false);
        out(b" ---\n");
        return FAILS;
    }
    let mut buf = [0u8; 64];
    let n = read_file(b"/sys/dev/char/226:128/device/vendor\0", &mut buf);
    report(b"sysfs_vendor_8086", n >= 6 && &buf[..6] == b"0x8086");
    let n = read_file(b"/sys/dev/char/226:128/device/device\0", &mut buf);
    let chip = getparam(fd, 4).unwrap_or(-1);
    let mut want = [0u8; 6];
    want[..2].copy_from_slice(b"0x");
    for i in 0..4 { want[2 + i] = b"0123456789abcdef"[((chip >> (12 - 4 * i)) & 0xF) as usize]; }
    report(b"sysfs_device_matches_chipset_id", n >= 6 && buf[..6] == want);
    note(b"CHIPSET_ID", chip as u64);
    report(b"getparam_chipset_id", chip > 0);
    let eus = getparam(fd, 34).unwrap_or(0);
    note(b"EU_TOTAL", eus as u64);
    report(b"getparam_eu_total", eus > 0);
    report(b"getparam_softpin_fence_array_batch_first",
           getparam(fd, 37) == Some(1) && getparam(fd, 49) == Some(1) && getparam(fd, 48) == Some(1));
    report(b"getparam_mmap_gtt_version_4", getparam(fd, 40) == Some(4));
    let ts_hz = getparam(fd, 51).unwrap_or(0);
    note(b"CS_TIMESTAMP_FREQUENCY", ts_hz as u64);
    report(b"getparam_cs_timestamp_frequency", ts_hz > 0);
    let mut gp = Getparam { param: 9999, _pad: 0, value: &mut 0i32 as *mut i32 as u64 };
    report(b"getparam_unknown_einval", io(fd, I915_GETPARAM, &mut gp) == Err(EINVAL));

    let mut qb = [0u8; 512];
    let l = query(fd, 1, &mut qb); // topology
    let slice_mask = qb[16] as u32; // data[] follows the 16-byte header
    report(b"query_topology", l > 0 && slice_mask & 1 == 1);
    let l = query(fd, 2, &mut qb); // engines
    let neng = u32::from_le_bytes([qb[0], qb[1], qb[2], qb[3]]);
    note(b"engines", neng as u64);
    report(b"query_engine_info_rcs_first", l == 16 + 56 * neng as i32 && neng >= 1 && qb[16] == 0 && qb[17] == 0);
    let l = query(fd, 4, &mut qb); // memory regions
    let total = u64::from_le_bytes(qb[24..32].try_into().unwrap());
    note(b"system memory", total);
    report(b"query_memory_regions_system", l > 0 && qb[0] == 1 && qb[16] == 0 && total > 0);
    report(b"query_hwconfig_enodev", query(fd, 5, &mut qb) == -ENODEV);
    let mut ap = Aperture::default();
    report(b"get_aperture", io(fd, I915_GEM_GET_APERTURE, &mut ap).is_ok() && ap.size > 0);

    // ── memory ───────────────────────────────────────────────────────────────
    let h = gem_create(fd, 5000);
    report(b"gem_create", h != 0);
    let mut regions = [0u32; 1]; // class 0 (system), instance 0
    let mut rx = ExtRegions { base: UserExt { name: 0, ..Default::default() }, num: 1, regions: regions.as_mut_ptr() as u64, ..Default::default() };
    let mut cx = GemCreateExt { size: 4096, ext: &mut rx as *mut ExtRegions as u64, ..Default::default() };
    let r = io(fd, I915_GEM_CREATE_EXT, &mut cx);
    report(b"gem_create_ext_system_region", r.is_ok() && cx.handle != 0 && cx.size == 4096);
    let p = map(fd, h, 8192);
    report(b"mmap_offset_wb", !p.is_null());
    if !p.is_null() {
        let mut data = [0u32; 4];
        data.copy_from_slice(&[0x11, 0x22, 0x33, 0x44]);
        let mut w = Prw { handle: h, offset: 4096, size: 16, data: data.as_mut_ptr() as u64, ..Default::default() };
        let pw = io(fd, I915_GEM_PWRITE, &mut w).is_ok();
        report(b"pwrite_visible_in_mapping", pw && *p.add(1024) == 0x11 && *p.add(1027) == 0x44 && *p == 0);
        *p.add(5) = 0xABCD;
        let mut back = [0u32; 1];
        let mut rd = Prw { handle: h, offset: 20, size: 4, data: back.as_mut_ptr() as u64, ..Default::default() };
        report(b"pread_sees_cpu_write", io(fd, I915_GEM_PREAD, &mut rd).is_ok() && back[0] == 0xABCD);
        let mut oob = Prw { handle: h, offset: 8190, size: 16, data: back.as_mut_ptr() as u64, ..Default::default() };
        report(b"pread_out_of_range_einval", io(fd, I915_GEM_PREAD, &mut oob) == Err(EINVAL));
    }
    let mut t = Tiling { handle: h, mode: 1, stride: 512, swizzle: 7 };
    let set = io(fd, I915_GEM_SET_TILING, &mut t).is_ok() && t.swizzle == 0;
    let mut gt = Tiling { handle: h, ..Default::default() };
    report(b"tiling_round_trip", set && io(fd, I915_GEM_GET_TILING, &mut gt).is_ok() && gt.mode == 1);
    let mut c = HandleVal { handle: h, val: 99 };
    report(b"get_caching_cached", io(fd, I915_GEM_GET_CACHING, &mut c).is_ok() && c.val == 1);
    let mut m = Madvise { handle: h, madv: 1, retained: 0 };
    report(b"madvise_retained", io(fd, I915_GEM_MADVISE, &mut m).is_ok() && m.retained == 1);
    let mut d = SetDomain { handle: h, read: 1, write: 1 };
    report(b"set_domain_cpu", io(fd, I915_GEM_SET_DOMAIN, &mut d).is_ok());
    // Handles are small and dense from 1 (iris sizes arrays by the largest).
    report(b"gem_handles_dense", h >= 1 && h < 16 && cx.handle == h + 1);

    // ── contexts and VMs ─────────────────────────────────────────────────────
    let mut vm = VmControl::default();
    let vm_ok = io(fd, I915_GEM_VM_CREATE, &mut vm).is_ok() && vm.id != 0;
    report(b"vm_create", vm_ok);
    // Engine map: rcs0, bcs0 (class/instance pairs after the u64 extensions).
    let mut engines = [0u16; 8];
    engines[4] = 0; engines[5] = 0; engines[6] = 1; engines[7] = 0;
    let mut sp_eng = CtxSetparamExt { base: UserExt::default(),
        p: CtxParam { ctx: 0, size: 16, param: 0xa, value: engines.as_mut_ptr() as u64 } };
    let mut sp_vm = CtxSetparamExt { base: UserExt { next: &mut sp_eng as *mut CtxSetparamExt as u64, ..Default::default() },
        p: CtxParam { ctx: 0, size: 0, param: 0x9, value: vm.id as u64 } };
    let mut cc = CtxCreateExt { id: 0, flags: 1, ext: &mut sp_vm as *mut CtxSetparamExt as u64 };
    let ctx_ok = io(fd, I915_GEM_CONTEXT_CREATE_EXT, &mut cc).is_ok() && cc.id != 0;
    report(b"context_create_ext_vm_engines", ctx_ok);
    let ctx = cc.id;
    let mut gp = CtxParam { ctx, param: 0x3, ..Default::default() };
    report(b"context_getparam_gtt_size_2_48", io(fd, I915_GEM_CONTEXT_GETPARAM, &mut gp).is_ok() && gp.value == 1 << 48);
    let mut e2 = [0u16; 8];
    let mut gp = CtxParam { ctx, param: 0xa, size: 16, value: e2.as_mut_ptr() as u64 };
    report(b"context_getparam_engines", io(fd, I915_GEM_CONTEXT_GETPARAM, &mut gp).is_ok() && gp.size == 16 && e2[6] == 1);
    let mut gp = CtxParam { ctx: 0, param: 0x9, ..Default::default() };
    report(b"context0_getparam_vm", io(fd, I915_GEM_CONTEXT_GETPARAM, &mut gp).is_ok() && gp.value != 0);

    // ── execution ────────────────────────────────────────────────────────────
    let batch_va: u64 = 0x0000_7FFF_0000_0000; // high, 48-bit
    let tgt_va: u64 = 0x0000_8000_0010_0000;   // bit 47 set: canonical form needed
    let bh = gem_create(fd, 4096);
    let th = gem_create(fd, 4096);
    let bp = map(fd, bh, 4096);
    let tp = map(fd, th, 4096);
    let so = syncobj(fd);
    report(b"exec_setup", bh != 0 && th != 0 && !bp.is_null() && !tp.is_null() && so != 0);
    let mut exec_ran = false;
    if !bp.is_null() && !tp.is_null() {
        let b = core::slice::from_raw_parts_mut(bp, 1024);
        let mut i = sdi(b, 0, tgt_va, 0xC0FF_EE01);
        i = sdi(b, i, tgt_va + 8, 0x5EED_0002);
        // PIPE_CONTROL write-immediate (qword) at +16.
        b[i..i + 6].copy_from_slice(&[0x7A00_0004, 1 << 14, (tgt_va + 16) as u32, (tgt_va >> 32) as u32, 0x1234_5678, 0x9ABC_DEF0]);
        i += 6;
        b[i] = 0x0A << 23; // MI_BATCH_BUFFER_END
        let mut objs = [
            ExecObj { handle: bh, offset: canon(batch_va), flags: PINNED | B48, ..Default::default() },
            ExecObj { handle: th, offset: canon(tgt_va), flags: PINNED | B48 | WRITE, ..Default::default() },
        ];
        let mut fences = [ExecFence { handle: so, flags: 2 /* SIGNAL */ }];
        let mut eb = Execbuf2 { buffers: objs.as_mut_ptr() as u64, count: 2, len: 0, ncliprects: 1,
            cliprects: fences.as_mut_ptr() as u64,
            flags: EXEC_NO_RELOC | EXEC_HANDLE_LUT | EXEC_BATCH_FIRST | EXEC_FENCE_ARRAY, rsvd1: ctx as u64, ..Default::default() };
        match io(fd, I915_GEM_EXECBUFFER2_WR, &mut eb) {
            Ok(()) => {
                exec_ran = true;
                report(b"execbuffer2_rcs_softpin_48bit", true);
            }
            Err(ENODEV) => {
                out(b"    EXECBUFFER2 -> ENODEV: hardware execution not wired on this node (expected with i915.uapi=1)\n");
                report(b"execbuffer2_enodev_on_hw", true);
            }
            Err(e) => { note(b"EXECBUFFER2 errno", e as u64); report(b"execbuffer2_rcs_softpin_48bit", false); }
        }
        if exec_ran {
            let mut hs = [so];
            let mut w = SyncobjWait { handles: hs.as_mut_ptr() as u64, timeout: i64::MAX, count: 1, ..Default::default() };
            report(b"syncobj_wait_out_fence", io(fd, DRM_IOCTL_SYNCOBJ_WAIT, &mut w).is_ok());
            let mut gw = GemWait { handle: th, flags: 0, timeout: 1_000_000_000 };
            let mut bz = HandleVal { handle: th, val: 99 };
            report(b"gem_wait_and_busy_idle", io(fd, I915_GEM_WAIT, &mut gw).is_ok()
                   && io(fd, I915_GEM_BUSY, &mut bz).is_ok() && bz.val == 0);
            // Fence-wait spin bound (lane rddsys): GEM_WAIT on a request that
            // is still pending spins at most `drm.fencespin` (default 20 us)
            // before it parks. Needs pending fences: on the fake device only
            // with `i915.fake_lat_us` (suite i915fence); otherwise every fence
            // is done at submit and nothing is measured.
            if let Some(a) = fence_stat() {
                let mut ok = true;
                for _ in 0..10 {
                    ok &= io(fd, I915_GEM_EXECBUFFER2_WR, &mut eb).is_ok();
                    let mut gw = GemWait { handle: th, flags: 0, timeout: 1_000_000_000 };
                    ok &= io(fd, I915_GEM_WAIT, &mut gw).is_ok();
                }
                match fence_stat() {
                    Some(b) if b[0] > a[0] => {
                        let (w, hits, spin, sleep) = (b[0] - a[0], b[1] - a[1], b[2] - a[2], b[3] - a[3]);
                        note(b"fence waits", w as u64); note(b"spin hits", hits as u64);
                        note(b"spin ns/wait", (spin / w) as u64); note(b"sleep ns/wait", (sleep / w) as u64);
                        note(b"spin budget us", b[5] as u64);
                        // 60 us: the 20 us default plus TCG slack; the old
                        // fixed 200 us spin (drm.fencespin=200) fails it.
                        report(b"fence_wait_spin_bounded", ok && b[5] >= 0 && spin / w <= 60_000);
                    }
                    Some(_) => out(b"    fence_wait_spin_bounded: no pending fence waited for (no i915.fake_lat_us), skipped\n"),
                    None => report(b"fence_wait_spin_bounded", false),
                }
            } else {
                report(b"sysstat_fence_line", false);
            }
            note(b"target[0]", *tp as u64);
            report(b"gpu_store_landed_in_bo", *tp == 0xC0FF_EE01 && *tp.add(2) == 0x5EED_0002);
            report(b"pipe_control_qword_write", *tp.add(4) == 0x1234_5678 && *tp.add(5) == 0x9ABC_DEF0);
            reloc_cases(fd);

            // Same objects on the blitter (engine map index 1) with a timeline
            // out-fence at point 7.
            let b = core::slice::from_raw_parts_mut(bp, 1024);
            let i = sdi(b, 0, tgt_va + 32, 0xB17_0003);
            b[i] = 0x0A << 23;
            let tl = syncobj(fd);
            let mut tf = [ExecFence { handle: tl, flags: 2 }];
            let mut pts = [7u64];
            let mut ext = TimelineExt { base: UserExt::default(), count: 1, handles: tf.as_mut_ptr() as u64, values: pts.as_mut_ptr() as u64 };
            let mut eb = Execbuf2 { buffers: objs.as_mut_ptr() as u64, count: 2, cliprects: &mut ext as *mut TimelineExt as u64,
                flags: EXEC_NO_RELOC | EXEC_BATCH_FIRST | EXEC_USE_EXTENSIONS | 1, rsvd1: ctx as u64, ..Default::default() };
            let ok = io(fd, I915_GEM_EXECBUFFER2_WR, &mut eb).is_ok();
            let mut hs = [tl];
            let mut tw = TimelineWait { handles: hs.as_mut_ptr() as u64, points: pts.as_mut_ptr() as u64, timeout: i64::MAX, count: 1, ..Default::default() };
            report(b"execbuffer2_bcs_timeline_fence", ok && io(fd, DRM_IOCTL_SYNCOBJ_TIMELINE_WAIT, &mut tw).is_ok()
                   && *tp.add(8) == 0xB17_0003);
            let mut dd = HandleVal { handle: tl, val: 0 };
            let _ = io(fd, DRM_IOCTL_SYNCOBJ_DESTROY, &mut dd);

            // vcs0, when exposed (HAS_BSD): iHD's legacy selector
            // EXEC_BSD | BSD_RING1 on the default context, then an engine map
            // [vcs0] (class VIDEO, instance 0).
            let has_bsd = getparam(fd, 10);
            note(b"HAS_BSD", has_bsd.unwrap_or(-1) as u64);
            if has_bsd == Some(1) {
                let b = core::slice::from_raw_parts_mut(bp, 1024);
                let i = sdi(b, 0, tgt_va + 40, 0xB5D_0004);
                b[i] = 0x0A << 23;
                let ok = exec(fd, &mut objs, 2 | 1 << 13) && wait_bo(fd, th);
                report(b"execbuffer2_vcs_legacy_bsd", ok && *tp.add(10) == 0xB5D_0004);
                let mut ve = [0u16; 6];
                ve[4] = 2;
                let mut sp = CtxSetparamExt { base: UserExt::default(),
                    p: CtxParam { ctx: 0, size: 12, param: 0xa, value: ve.as_mut_ptr() as u64 } };
                let mut vc = CtxCreateExt { id: 0, flags: 1, ext: &mut sp as *mut CtxSetparamExt as u64 };
                let made = io(fd, I915_GEM_CONTEXT_CREATE_EXT, &mut vc).is_ok() && vc.id != 0;
                let b = core::slice::from_raw_parts_mut(bp, 1024);
                let i = sdi(b, 0, tgt_va + 48, 0xB5D_0005);
                b[i] = 0x0A << 23;
                let mut eb = Execbuf2 { buffers: objs.as_mut_ptr() as u64, count: 2,
                    flags: EXEC_NO_RELOC | EXEC_BATCH_FIRST, rsvd1: vc.id as u64, ..Default::default() };
                let ok = made && io(fd, I915_GEM_EXECBUFFER2_WR, &mut eb).is_ok() && wait_bo(fd, th);
                report(b"execbuffer2_vcs_engine_map", ok && *tp.add(12) == 0xB5D_0005);
                if made { let mut d = HandleVal { handle: vc.id, val: 0 }; let _ = io(fd, I915_GEM_CONTEXT_DESTROY, &mut d); }
            }

            // A batch that jumps to itself forever: a real hang on hardware
            // (hangcheck resets the engine after i915.hang_ms) and a runaway on
            // the soft engine. Either way the context's GET_RESET_STATS counts
            // it. (A store to an unbound address is NOT a hang on gen9: the
            // write is dropped and the batch completes, as on Linux.)
            let b = core::slice::from_raw_parts_mut(bp, 1024);
            b[0] = (0x31 << 23) | (1 << 8) | 1; // MI_BATCH_BUFFER_START, PPGTT
            b[1] = batch_va as u32;
            b[2] = (batch_va >> 32) as u32;
            b[3] = 0x0A << 23;
            let mut eb = Execbuf2 { buffers: objs.as_mut_ptr() as u64, count: 2,
                flags: EXEC_NO_RELOC | EXEC_BATCH_FIRST, rsvd1: ctx as u64, ..Default::default() };
            let _ = io(fd, I915_GEM_EXECBUFFER2_WR, &mut eb);
            let mut gw = GemWait { handle: bh, flags: 0, timeout: 30_000_000_000 };
            let _ = io(fd, I915_GEM_WAIT, &mut gw);
            let mut rs = ResetStats { ctx, ..Default::default() };
            report(b"faulting_batch_in_reset_stats", io(fd, I915_GET_RESET_STATS, &mut rs).is_ok() && rs.active == 1);
            let mut rs0 = ResetStats { ctx: 0, ..Default::default() };
            report(b"default_context_innocent", io(fd, I915_GET_RESET_STATS, &mut rs0).is_ok() && rs0.active == 0);
        }
        // Validation (answered before execution on any node).
        let mut o1 = objs;
        o1[1].flags = B48; // not pinned: placed by the kernel (relocation mode) ...
        o1[1].align = 3 * 4096; // ... but a non-power-of-two alignment is EINVAL
        let mut eb = Execbuf2 { buffers: o1.as_mut_ptr() as u64, count: 2, flags: EXEC_NO_RELOC | EXEC_BATCH_FIRST,
            rsvd1: ctx as u64, ..Default::default() };
        report(b"execbuffer2_unpinned_bad_align_einval", io(fd, I915_GEM_EXECBUFFER2_WR, &mut eb) == Err(EINVAL));
        let mut o2 = objs;
        o2[1].offset = tgt_va; // non-canonical
        let mut eb = Execbuf2 { buffers: o2.as_mut_ptr() as u64, count: 2, flags: EXEC_NO_RELOC | EXEC_BATCH_FIRST,
            rsvd1: ctx as u64, ..Default::default() };
        report(b"execbuffer2_noncanonical_einval", io(fd, I915_GEM_EXECBUFFER2_WR, &mut eb) == Err(EINVAL));
        let mut eb = Execbuf2 { buffers: objs.as_mut_ptr() as u64, count: 2, flags: EXEC_NO_RELOC | EXEC_BATCH_FIRST,
            rsvd1: 4242, ..Default::default() };
        report(b"execbuffer2_unknown_context_enoent", io(fd, I915_GEM_EXECBUFFER2_WR, &mut eb) == Err(ENOENT));
    }
    let mut rr = RegRead { offset: 0x2358 | 1, val: 0 };
    let a = io(fd, I915_REG_READ, &mut rr).is_ok();
    let t0 = rr.val;
    let _ = io(fd, I915_REG_READ, &mut rr);
    note(b"RCS timestamp", rr.val);
    report(b"reg_read_timestamp", a && rr.val > 0 && rr.val >= t0);

    // ── KMS (G4a, only when the i915 KMS backend registered: i915.kms=1) ─────
    // ADDFB2 of an i915 object (LINEAR XR24, larger than any GOP mode the
    // laptop or QEMU boots with) binds it into the scanout GGTT window; an
    // X-tiled modifier is accepted at a 512-byte pitch (IN_FORMATS offers LINEAR and X_TILED); RMFB
    // unbinds and drops the framebuffer's reference. All on card0: the render
    // node refuses mode setting calls (EACCES), as on Linux.
    let mut cap = GetCap { capability: 0x10 /* ADDFB2_MODIFIERS */, value: 0 };
    if io(fd, DRM_IOCTL_GET_CAP, &mut cap).is_ok() && cap.value == 1 {
        let rfd = fd;
        let fd = open(b"/dev/dri/card0\0".as_ptr(), O_RDWR);
        report(b"kms_open_card0", fd >= 0);
        let (w, hgt, pitch) = (2560u32, 1600u32, 10240u32);
        let fbh = gem_create(fd, pitch as u64 * hgt as u64);
        let mut fc = FbCmd2 { width: w, height: hgt, pixel_format: 0x3432_5258, flags: 2, ..Default::default() };
        fc.handles[0] = fbh;
        fc.pitches[0] = pitch;
        let added = io(fd, DRM_IOCTL_MODE_ADDFB2, &mut fc).is_ok() && fc.fb_id != 0;
        report(b"kms_addfb2_linear", added);
        let mut fr = FbCmd2 { width: w, height: hgt, pixel_format: 0x3432_5258, flags: 2, ..Default::default() };
        fr.handles[0] = fbh;
        fr.pitches[0] = pitch;
        report(b"kms_addfb2_render_node_eacces", io(rfd, DRM_IOCTL_MODE_ADDFB2, &mut fr) == Err(EACCES));
        let mut ft = FbCmd2 { width: w, height: hgt, pixel_format: 0x3432_5258, flags: 2, ..Default::default() };
        ft.handles[0] = fbh;
        ft.pitches[0] = pitch;
        ft.modifier[0] = 0x0100_0000_0000_0001; // I915_FORMAT_MOD_X_TILED
        report(b"kms_addfb2_xtiled", io(fd, DRM_IOCTL_MODE_ADDFB2, &mut ft).is_ok() && ft.fb_id != 0);
        let mut tid = ft.fb_id;
        report(b"kms_rmfb_xtiled", tid != 0 && io(fd, DRM_IOCTL_MODE_RMFB, &mut tid).is_ok());
        ft.fb_id = 0;
        ft.pitches[0] = pitch + 64; // not a 512-byte multiple: refused for X-tiled
        report(b"kms_addfb2_xtiled_pitch_einval", io(fd, DRM_IOCTL_MODE_ADDFB2, &mut ft) == Err(EINVAL));
        // Y-tiled: accepted at a 128-byte multiple, refused otherwise (64 is a linear unit only).
        ft.modifier[0] = 0x0100_0000_0000_0002; // I915_FORMAT_MOD_Y_TILED
        ft.pitches[0] = pitch;
        report(b"kms_addfb2_ytiled", io(fd, DRM_IOCTL_MODE_ADDFB2, &mut ft).is_ok() && ft.fb_id != 0);
        let mut yid = ft.fb_id;
        report(b"kms_rmfb_ytiled", yid != 0 && io(fd, DRM_IOCTL_MODE_RMFB, &mut yid).is_ok());
        ft.fb_id = 0;
        ft.pitches[0] = pitch + 64;
        report(b"kms_addfb2_ytiled_pitch_einval", io(fd, DRM_IOCTL_MODE_ADDFB2, &mut ft) == Err(EINVAL));
        // Y_TILED_CCS: the aux plane (handle 1) after the main surface, at 128 B tile pitches. Both planes name the modifier.
        // Without i915.ccs=1 no plane offers it, and a framebuffer with it is refused.
        let mut cl = [0u8; 4096];
        let n = read_file(b"/proc/cmdline\0", &mut cl);
        let ccs_on = cl[..n].split(|b| b.is_ascii_whitespace()).any(|w| w == b"i915.ccs=1");
        let main_sz = pitch * ((hgt + 31) & !31);
        let aux_sz = 384u32 * ((hgt / 16 + 31) & !31);
        let fbc = gem_create(fd, (main_sz + aux_sz) as u64);
        let mut fcc = FbCmd2 { width: w, height: hgt, pixel_format: 0x3432_5258, flags: 2, ..Default::default() };
        fcc.handles[0] = fbc;
        fcc.pitches[0] = pitch;
        fcc.modifier[0] = 0x0100_0000_0000_0004; // I915_FORMAT_MOD_Y_TILED_CCS
        fcc.modifier[1] = fcc.modifier[0];
        fcc.handles[1] = fbc;
        fcc.pitches[1] = 384;
        fcc.offsets[1] = main_sz;
        if !ccs_on {
            report(b"kms_addfb2_ccs_not_offered_einval", io(fd, DRM_IOCTL_MODE_ADDFB2, &mut fcc) == Err(EINVAL));
        } else {
            report(b"kms_addfb2_ytiled_ccs", io(fd, DRM_IOCTL_MODE_ADDFB2, &mut fcc).is_ok() && fcc.fb_id != 0);
            let mut cid = fcc.fb_id;
            report(b"kms_rmfb_ytiled_ccs", cid != 0 && io(fd, DRM_IOCTL_MODE_RMFB, &mut cid).is_ok());
            fcc.fb_id = 0;
            fcc.modifier[1] = 0;
            report(b"kms_addfb2_ccs_aux_modifier_einval", io(fd, DRM_IOCTL_MODE_ADDFB2, &mut fcc) == Err(EINVAL));
            fcc.modifier[1] = fcc.modifier[0];
            fcc.pitches[1] = 128; // 2560 / 8 = 320 bytes do not fit
            report(b"kms_addfb2_ccs_aux_pitch_small_einval", io(fd, DRM_IOCTL_MODE_ADDFB2, &mut fcc) == Err(EINVAL));
            fcc.pitches[1] = 384;
            fcc.offsets[1] = main_sz - 4096; // overlaps the main surface
            report(b"kms_addfb2_ccs_aux_overlap_einval", io(fd, DRM_IOCTL_MODE_ADDFB2, &mut fcc) == Err(EINVAL));
            fcc.offsets[1] = main_sz + 64; // not 4 KiB aligned
            report(b"kms_addfb2_ccs_aux_unaligned_einval", io(fd, DRM_IOCTL_MODE_ADDFB2, &mut fcc) == Err(EINVAL));
            fcc.offsets[1] = main_sz;
            fcc.handles[1] = 0; // no aux plane
            fcc.pitches[1] = 0;
            report(b"kms_addfb2_ccs_no_aux_einval", io(fd, DRM_IOCTL_MODE_ADDFB2, &mut fcc) == Err(EINVAL));
        }
        let _ = gem_close(fd, fbc);
        let mut id = fc.fb_id;
        report(b"kms_rmfb", added && io(fd, DRM_IOCTL_MODE_RMFB, &mut id).is_ok());
        let _ = gem_close(fd, fbh);
        close(fd);
        kms_async();
        FAILS += vbltest::run(b"/dev/dri/card0\0") as i32;
    } else {
        out(b"    (no i915 KMS backend: boot with i915.kms=1 to test ADDFB2)\n");
    }

    // ── sharing ──────────────────────────────────────────────────────────────
    let mut ph = PrimeHandle { handle: th, flags: 0x80002 /* RDWR|CLOEXEC */, fd: -1 };
    let ex = io(fd, DRM_IOCTL_PRIME_HANDLE_TO_FD, &mut ph).is_ok() && ph.fd >= 0;
    let mut im = PrimeHandle { handle: 0, flags: 0, fd: ph.fd };
    report(b"prime_export_import_same_handle", ex && io(fd, DRM_IOCTL_PRIME_FD_TO_HANDLE, &mut im).is_ok() && im.handle == th);
    if ph.fd >= 0 { close(ph.fd); }

    scanout_mmap(fd);

    churn(fd, CHURN_ITERS);

    if exec_ran { coherency(fd); ctx_new_engine_map(fd); ctx_limit(); }

    // ── teardown ─────────────────────────────────────────────────────────────
    if !bp.is_null() { munmap(bp as *mut c_void, 4096); }
    if !tp.is_null() { munmap(tp as *mut c_void, 4096); }
    if !p.is_null() { munmap(p as *mut c_void, 8192); }
    let closes = gem_close(fd, bh).is_ok() && gem_close(fd, th).is_ok() && gem_close(fd, h).is_ok() && gem_close(fd, cx.handle).is_ok();
    let mut gone = MmapOffset { handle: h, flags: 2, ..Default::default() };
    report(b"gem_close_all", closes && io(fd, I915_GEM_MMAP_OFFSET, &mut gone) == Err(ENOENT));
    let mut cd = HandleVal { handle: ctx, val: 0 };
    let first = io(fd, I915_GEM_CONTEXT_DESTROY, &mut cd).is_ok();
    report(b"context_destroy_twice", first && io(fd, I915_GEM_CONTEXT_DESTROY, &mut cd) == Err(ENOENT));
    let mut vd = VmControl { id: vm.id, ..Default::default() };
    report(b"vm_destroy", io(fd, I915_GEM_VM_DESTROY, &mut vd).is_ok() && io(fd, I915_GEM_VM_DESTROY, &mut vd) == Err(ENOENT));
    close(fd);

    out(b"--- i915test done, failures = ");
    out_num(FAILS as u64, false);
    out(b" ---\n");
    FAILS
}

// ── scanout-style object: GEM mmap vs dma-buf mmap vs PREAD ─────────────────
//
// What iris does for a gbm_bo_create(LINEAR, SCANOUT|RENDERING) that the same
// process re-imports through eglCreateImage: GEM_CREATE_EXT {system region},
// SET_DOMAIN(CPU), PRIME export, FD_TO_HANDLE (same handle), then its CPU
// reads/writes go through MMAP_OFFSET(WB or WC) + mmap(drm fd, token) while a
// compositor-style client uses mmap(dma-buf fd). All views must alias the
// object's own pages, on the render node and on card0, at sizes whose buddy
// order exceeds the request.
fn fill(p: *mut u32, words: usize, v: u32) { for i in 0..words { unsafe { p.add(i).write_volatile(v ^ i as u32); } } }
fn check(p: *const u32, words: usize, v: u32) -> bool { (0..words).all(|i| unsafe { p.add(i).read_volatile() } == v ^ i as u32) }

/// Write what was stored through the cached view `p` back to memory. A write-combined view of the same pages sees the caches
/// on x86; on aarch64 it does not, and the two agree only after this.
unsafe fn write_back(p: *const u32, words: usize) {
    #[cfg(target_arch = "aarch64")]
    {
        let ctr: usize;
        core::arch::asm!("mrs {}, ctr_el0", out(reg) ctr);
        let (mut a, end) = (p as usize, p as usize + words * 4);
        while a < end { core::arch::asm!("dc civac, {}", in(reg) a); a += 4 << ((ctr >> 16) & 0xF); }
        core::arch::asm!("dsb sy");
    }
    #[cfg(not(target_arch = "aarch64"))]
    let _ = (p, words);
}

unsafe fn gem_view(fd: c_int, h: u32, size: usize, wc: bool) -> *mut u32 {
    let mut m = MmapOffset { handle: h, flags: if wc { 1 } else { 2 }, ..Default::default() };
    if io(fd, I915_GEM_MMAP_OFFSET, &mut m).is_err() { return core::ptr::null_mut(); }
    let p = mmap(core::ptr::null_mut(), size, PROT_READ | PROT_WRITE, MAP_SHARED, fd, m.offset as i64);
    if p as isize == -1 { core::ptr::null_mut() } else { p as *mut u32 }
}

unsafe fn scanout_views(rfd: c_int, cfd: c_int, size: u64, tag: u32) -> bool {
    let mut regions = [0u32; 1];
    let mut rx = ExtRegions { base: UserExt { name: 0, ..Default::default() }, num: 1, regions: regions.as_mut_ptr() as u64, ..Default::default() };
    let mut cx = GemCreateExt { size, ext: &mut rx as *mut ExtRegions as u64, ..Default::default() };
    if io(rfd, I915_GEM_CREATE_EXT, &mut cx).is_err() || cx.handle == 0 { note(b"  create_ext failed", size); return false; }
    let h = cx.handle;
    let len = cx.size as usize;
    let words = len / 4;
    let mut sd = SetDomain { handle: h, read: 1 /* CPU */, write: 0 };
    let _ = io(rfd, I915_GEM_SET_DOMAIN, &mut sd);
    let mut ph = PrimeHandle { handle: h, flags: 0x80002, fd: -1 };
    if io(rfd, DRM_IOCTL_PRIME_HANDLE_TO_FD, &mut ph).is_err() || ph.fd < 0 { note(b"  export failed", size); return false; }
    let mut im = PrimeHandle { handle: 0, flags: 0, fd: ph.fd };
    let same = io(rfd, DRM_IOCTL_PRIME_FD_TO_HANDLE, &mut im).is_ok() && im.handle == h;
    let mut ic = PrimeHandle { handle: 0, flags: 0, fd: ph.fd };
    let card_h = if cfd >= 0 && io(cfd, DRM_IOCTL_PRIME_FD_TO_HANDLE, &mut ic).is_ok() { ic.handle } else { 0 };
    let d = mmap(core::ptr::null_mut(), len, PROT_READ | PROT_WRITE, MAP_SHARED, ph.fd, 0);
    let d = if d as isize == -1 { core::ptr::null_mut() } else { d as *mut u32 };
    let wb = gem_view(rfd, h, len, false);
    let wc = gem_view(rfd, h, len, true);
    let cw = if card_h != 0 { gem_view(cfd, card_h, len, false) } else { core::ptr::null_mut() };
    let mut ok = same && !d.is_null() && !wb.is_null() && !wc.is_null() && (cfd < 0 || !cw.is_null());
    if !ok { note(b"  views missing for size", size); }
    let back = mmap(core::ptr::null_mut(), len, PROT_READ | PROT_WRITE, 0x22 /* PRIVATE|ANON */, -1, 0) as *mut u32;
    if back as isize == -1 { return false; }
    let pread = |v: u32| -> bool {
        let mut rd = Prw { handle: h, offset: 0, size: len as u64, data: back as u64, ..Default::default() };
        io(rfd, I915_GEM_PREAD, &mut rd).is_ok() && check(back, words, v)
    };
    if ok {
        // fresh object: zeros everywhere
        ok &= (0..words).all(|i| d.add(i).read_volatile() == 0 && wb.add(i).read_volatile() == 0);
        if !ok { note(b"  fresh not zero, size", size); }
        // GEM WB write -> dma-buf, WC, card, PREAD
        let v1 = 0x1122_0000 | tag;
        fill(wb, words, v1);
        write_back(wb, words);
        let a = check(d, words, v1) && check(wc, words, v1) && (cw.is_null() || check(cw, words, v1)) && pread(v1);
        if !a { note(b"  gem-wb write not seen, size", size); }
        // dma-buf write -> GEM WB/WC/card, PREAD
        let v2 = 0x4455_0000 | tag;
        fill(d, words, v2);
        write_back(d, words);
        let b = check(wb, words, v2) && check(wc, words, v2) && (cw.is_null() || check(cw, words, v2)) && pread(v2);
        if !b { note(b"  dma-buf write not seen, size", size); }
        // card-node GEM write -> render-node views
        let v3 = 0x7788_0000 | tag;
        let c = cw.is_null() || { fill(cw, words, v3); check(wb, words, v3) && check(d, words, v3) && pread(v3) };
        if !c { note(b"  card-node write not seen, size", size); }
        ok &= a && b && c;
    }
    for p in [d, wb, wc, cw] { if !p.is_null() { munmap(p as *mut c_void, len); } }
    munmap(back as *mut c_void, len);
    if card_h != 0 { let _ = gem_close(cfd, card_h); }
    close(ph.fd);
    let _ = gem_close(rfd, h);
    ok
}

unsafe fn scanout_mmap(fd: c_int) {
    let cfd = open(b"/dev/dri/card0\0".as_ptr(), O_RDWR);
    let mut ok = true;
    // 256x256 XRGB (exact order), +1 page and 1920x1080 XRGB (order > size).
    for (i, &sz) in [262_144u64, 266_240, 8_294_400].iter().enumerate() { ok &= scanout_views(fd, cfd, sz, i as u32); }
    report(b"scanout_gem_mmap_aliases_dmabuf", ok);
    // A token this device never handed out must fail, never map other memory.
    let p = mmap(core::ptr::null_mut(), 4096, PROT_READ, MAP_SHARED, fd, 0x7_0000_0000);
    report(b"mmap_unknown_token_fails", p as isize == -1);
    if p as isize != -1 { munmap(p, 4096); }
    if cfd >= 0 { close(cfd); }
}

// ── KMS: real-vblank flips + hardware cursor (lane kmscursor) ───────────────
//
// On card0 as DRM master: a nonblocking flip with an event is accepted and
// returns at once, a second one while it is pending is EBUSY (Linux), its
// event arrives (on the fake device: the 60 Hz software vblank), the cursor
// plane is exposed (64x64) and a cursor-only commit — image, then a move —
// completes its event; a blocking commit behind a pending one waits instead
// of failing. Skipped (not failed) when another open holds master (a
// greeter on the fake device) or the kernel has no cursor plane
// (`i915.hwcursor=0`, a pre-kmscursor kernel).

const DRM_IOCTL_SET_MASTER: c_ulong = 0x641E;
const DRM_IOCTL_DROP_MASTER: c_ulong = 0x641F;
const DRM_IOCTL_MODE_ATOMIC: c_ulong = 0xC038_64BC;
const DRM_IOCTL_MODE_GETPLANERESOURCES: c_ulong = 0xC010_64B5;
const DRM_IOCTL_MODE_CREATE_DUMB: c_ulong = 0xC020_64B2;
const DRM_IOCTL_MODE_DESTROY_DUMB: c_ulong = 0xC004_64B4;
const EBUSY: i32 = 16;
const ATOMIC_ASYNC: u32 = 0x2;
const P_IN_FENCE_FD: u32 = 53;
const DRM_IOCTL_SYNCOBJ_HANDLE_TO_FD: c_ulong = 0xC010_64C1;
const DRM_IOCTL_WAIT_VBLANK: c_ulong = 0xC018_643A;
const DRM_IOCTL_CRTC_GET_SEQUENCE: c_ulong = 0xC018_643B;
const DRM_IOCTL_MODE_PAGE_FLIP: c_ulong = 0xC018_64B0;
#[repr(C)] struct WaitVblank { typ: u32, seq: u32, tv_sec: i64, tv_usec: i64 }
#[repr(C)] struct CrtcSeq { crtc_id: u32, active: u32, sequence: u64, sequence_ns: i64 }
#[repr(C)] struct PageFlip { crtc_id: u32, fb_id: u32, flags: u32, reserved: u32, user_data: u64 }
#[repr(C)] struct SyncobjFd { handle: u32, flags: u32, fd: i32, pad: u32 }
const FLIP_EVENT: u32 = 0x1;
const ATOMIC_TEST_ONLY: u32 = 0x100;
const ATOMIC_NONBLOCK: u32 = 0x200;
const PLANE_PRIMARY: u32 = 30;
const PLANE_CURSOR: u32 = 31;
const P_CRTC_ID: u32 = 41;
const P_FB_ID: u32 = 42;
const P_SRC_X: u32 = 43;
const P_SRC_Y: u32 = 44;
const P_SRC_W: u32 = 45;
const P_SRC_H: u32 = 46;
const P_CRTC_X: u32 = 47;
const P_CRTC_Y: u32 = 48;
const P_CRTC_W: u32 = 49;
const P_CRTC_H: u32 = 50;

#[repr(C)] #[derive(Default)]
struct PlaneRes { ptr: u64, count: u32, _pad: u32 }
#[repr(C)] #[derive(Default)]
struct Atomic { flags: u32, count_objs: u32, objs: u64, counts: u64, props: u64, values: u64, reserved: u64, user_data: u64 }
#[repr(C)] #[derive(Default)]
struct CreateDumb { height: u32, width: u32, bpp: u32, flags: u32, handle: u32, pitch: u32, size: u64 }

/// One-plane atomic commit of (prop, value) pairs.
fn atomic(cfd: c_int, plane: u32, kv: &[(u32, u64)], flags: u32, user: u64) -> Result<(), i32> {
    let mut objs = [plane];
    let mut counts = [kv.len() as u32];
    let mut props = [0u32; 16];
    let mut vals = [0u64; 16];
    for (i, &(k, v)) in kv.iter().enumerate() { props[i] = k; vals[i] = v; }
    let mut a = Atomic { flags, count_objs: 1, objs: objs.as_mut_ptr() as u64, counts: counts.as_mut_ptr() as u64,
        props: props.as_mut_ptr() as u64, values: vals.as_mut_ptr() as u64, user_data: user, ..Default::default() };
    io(cfd, DRM_IOCTL_MODE_ATOMIC, &mut a)
}

/// `atomic` plus the CRTC's OUT_FENCE_PTR (property 63) storing into `out`.
fn atomic_out(cfd: c_int, plane: u32, kv: &[(u32, u64)], flags: u32, user: u64, out: &mut i32) -> Result<(), i32> {
    let mut objs = [plane, 1];
    let mut counts = [kv.len() as u32, 1];
    let mut props = [0u32; 17];
    let mut vals = [0u64; 17];
    for (i, &(k, v)) in kv.iter().enumerate() { props[i] = k; vals[i] = v; }
    props[kv.len()] = 63;
    vals[kv.len()] = out as *mut i32 as u64;
    let mut a = Atomic { flags, count_objs: 2, objs: objs.as_mut_ptr() as u64, counts: counts.as_mut_ptr() as u64,
        props: props.as_mut_ptr() as u64, values: vals.as_mut_ptr() as u64, user_data: user, ..Default::default() };
    io(cfd, DRM_IOCTL_MODE_ATOMIC, &mut a)
}

/// Wait up to `ms` for one DRM event: (type, user_data, sequence).
fn read_event(cfd: c_int, ms: i32) -> Option<(u32, u64, u32)> {
    let mut p = PollFd { fd: cfd, events: 1, revents: 0 };
    if unsafe { poll(&mut p, 1, ms) } <= 0 { return None; }
    let mut b = [0u8; 32];
    let n = unsafe { read(cfd, b.as_mut_ptr() as *mut c_void, 32) };
    if n != 32 { return None; }
    let t = u32::from_le_bytes([b[0], b[1], b[2], b[3]]);
    let u = u64::from_le_bytes([b[8], b[9], b[10], b[11], b[12], b[13], b[14], b[15]]);
    let seq = u32::from_le_bytes([b[24], b[25], b[26], b[27]]);
    Some((t, u, seq))
}

fn mono_ms() -> u64 {
    let mut ts = [0i64; 2];
    // clock_gettime(CLOCK_MONOTONIC)
    #[cfg(target_arch = "x86_64")]
    let nr = 228;
    #[cfg(target_arch = "aarch64")]
    let nr = 113;
    unsafe { syscall(nr, 1i64, ts.as_mut_ptr()); }
    ts[0] as u64 * 1000 + ts[1] as u64 / 1_000_000
}

/// A sync_file fd on a soft-engine request that stays pending for
/// `i915.fake_exec_ms` after submit (-1 on failure).
unsafe fn pending_fence_fd(fd: c_int) -> c_int { pending_fence_fd_sized(fd, 4096) }

/// As `pending_fence_fd`; on real hardware a batch of `size` bytes of MI_NOOP
/// keeps the command streamer busy for a measurable time.
unsafe fn pending_fence_fd_sized(fd: c_int, size: usize) -> c_int {
    let bh = gem_create(fd, size as u64);
    let bp = map(fd, bh, size);
    let so = syncobj(fd);
    if bh == 0 || bp.is_null() || so == 0 { return -1; }
    let b = core::slice::from_raw_parts_mut(bp, size / 4);
    for w in b.iter_mut() { *w = 0; } // MI_NOOP
    b[size / 4 - 1] = 0x0A << 23; // MI_BATCH_BUFFER_END
    let mut objs = [ExecObj { handle: bh, offset: canon(0x0000_7FFF_0000_0000), flags: PINNED | B48, ..Default::default() }];
    let mut fences = [ExecFence { handle: so, flags: 2 /* SIGNAL */ }];
    let mut eb = Execbuf2 { buffers: objs.as_mut_ptr() as u64, count: 1, len: 0, ncliprects: 1,
        cliprects: fences.as_mut_ptr() as u64,
        flags: EXEC_NO_RELOC | EXEC_BATCH_FIRST | EXEC_FENCE_ARRAY | 1, ..Default::default() };
    if io(fd, I915_GEM_EXECBUFFER2_WR, &mut eb).is_err() { return -1; }
    let mut hf = SyncobjFd { handle: so, flags: 1, fd: -1, pad: 0 };
    if io(fd, DRM_IOCTL_SYNCOBJ_HANDLE_TO_FD, &mut hf).is_err() { return -1; }
    hf.fd
}

fn fd_signalled(f: c_int) -> bool {
    let mut p = PollFd { fd: f, events: 1, revents: 0 };
    unsafe { poll(&mut p, 1, 0) > 0 }
}

/// IN_FENCE_FD on a NONBLOCK atomic commit (lane i915infence): returns at
/// once, the flip waits for the fence and its event follows, a second
/// NONBLOCK commit meanwhile is EBUSY, a blocking commit still waits, closing
/// the fence fd or removing the framebuffer does not wedge the CRTC.
static mut INFENCE_HW: bool = false;

fn mono_us() -> u64 {
    let mut ts = [0i64; 2];
    #[cfg(target_arch = "x86_64")]
    let nr = 228;
    #[cfg(target_arch = "aarch64")]
    let nr = 113;
    unsafe { syscall(nr, 1i64, ts.as_mut_ptr()); }
    ts[0] as u64 * 1_000_000 + ts[1] as u64 / 1000
}

/// Real hardware: a NONBLOCK commit with an in-fence on a long NOOP batch must
/// cost about the ioctl, not the fence time; the event follows the fence.
unsafe fn kms_infence_lat(rfd: c_int, cfd: c_int) -> i32 {
    let mut dummy = 0u64;
    report(b"infence_set_master", io(cfd, DRM_IOCTL_SET_MASTER, &mut dummy).is_ok());
    let (w, hgt, pitch) = (2560u32, 1600u32, 10240u32);
    let mut fbs = [0u32; 2];
    for f in fbs.iter_mut() {
        let h = gem_create(cfd, pitch as u64 * hgt as u64);
        let mut fc = FbCmd2 { width: w, height: hgt, pixel_format: 0x3432_5258, flags: 2, ..Default::default() };
        fc.handles[0] = h;
        fc.pitches[0] = pitch;
        if h != 0 && io(cfd, DRM_IOCTL_MODE_ADDFB2, &mut fc).is_ok() { *f = fc.fb_id; }
    }
    report(b"infence_hw_fbs", fbs[0] != 0 && fbs[1] != 0);
    let (mut worst, mut ok) = (0u64, 0u32);
    for i in 0..6usize {
        let size = if i < 3 { 32usize << 20 } else { 64 << 20 };
        let tg = mono_us();
        let sfd = pending_fence_fd_sized(rfd, size);
        let pending = sfd >= 0 && !fd_signalled(sfd);
        let t0 = mono_us();
        let kv = [(P_FB_ID, fbs[i & 1] as u64), (P_CRTC_ID, 1), (P_IN_FENCE_FD, sfd as u64)];
        let r = atomic(cfd, PLANE_PRIMARY, &kv, FLIP_EVENT | ATOMIC_NONBLOCK, 0x40 + i as u64);
        let t1 = mono_us();
        // The fence's own time: poll the sync_file.
        let mut p = PollFd { fd: sfd, events: 1, revents: 0 };
        let _ = poll(&mut p, 1, 5000);
        let tf = mono_us();
        let ev = read_event(cfd, 2000);
        let te = mono_us();
        out(b"    infence_lat: ");
        out_num(i as u64, false);
        out(b" pending="); out_num(pending as u64, false);
        out(b" commit_ioctl_us="); out_num(t1 - t0, false);
        out(b" fence_done_after_us="); out_num(tf - tg, false);
        out(b" event_after_commit_us="); out_num(te - t0, false);
        out(b"\n");
        if r.is_ok() && matches!(ev, Some((2, u, _)) if u == 0x40 + i as u64) { ok += 1; }
        if pending { worst = worst.max(t1 - t0); }
        if sfd >= 0 { close(sfd); }
    }
    report(b"infence_hw_commits_ok", ok == 6);
    report(b"infence_hw_ioctl_under_2ms", worst < 2000);
    note(b"worst nonblock commit ioctl us", worst);
    close(cfd);
    FAILS
}

const DRM_IOCTL_MODE_CREATEPROPBLOB: c_ulong = 0xC010_64BD;
const ATOMIC_ALLOW_MODESET: u32 = 0x400;
#[repr(C)] struct PropBlob { data: u64, length: u32, blob_id: u32 }

/// One atomic commit over several objects: (object id, [(prop, value)]).
fn atomic_objs(cfd: c_int, objs: &[(u32, &[(u32, u64)])], flags: u32, user: u64) -> Result<(), i32> {
    let mut ids = [0u32; 8];
    let mut counts = [0u32; 8];
    let mut props = [0u32; 64];
    let mut vals = [0u64; 64];
    let mut k = 0usize;
    for (i, (id, kv)) in objs.iter().enumerate() {
        ids[i] = *id;
        counts[i] = kv.len() as u32;
        for &(p, v) in kv.iter() { props[k] = p; vals[k] = v; k += 1; }
    }
    let mut a = Atomic { flags, count_objs: objs.len() as u32, objs: ids.as_mut_ptr() as u64, counts: counts.as_mut_ptr() as u64,
        props: props.as_mut_ptr() as u64, values: vals.as_mut_ptr() as u64, user_data: user, ..Default::default() };
    io(cfd, DRM_IOCTL_MODE_ATOMIC, &mut a)
}

/// A full-size primary-plane state: plane `plane` on CRTC `crtc` showing `fb` at `w` x `h`.
fn plane_state(crtc: u32, fb: u32, w: u32, h: u32, fence: i64) -> [(u32, u64); 11] {
    [(P_CRTC_ID, crtc as u64), (P_FB_ID, fb as u64), (P_SRC_X, 0), (P_SRC_Y, 0), (P_SRC_W, (w as u64) << 16),
     (P_SRC_H, (h as u64) << 16), (P_CRTC_X, 0), (P_CRTC_Y, 0), (P_CRTC_W, w as u64), (P_CRTC_H, h as u64),
     (P_IN_FENCE_FD, fence as u64)]
}

/// Pipe B (CRTC 2, plane 32, connector 0x101; needs `i915.extout=1 i915.pipeb_stub=3`): the
/// in-fence of a NONBLOCK commit is waited by the pipe's worker, also when the commit carries a
/// modeset, and a pending fence on B never delays pipe A.
unsafe fn kms_infence_b(rfd: c_int) -> i32 {
    const PROP_ACTIVE: u32 = 60;
    const PROP_MODE_ID: u32 = 61;
    const PROP_CONN_CRTC: u32 = 70;
    const PLANE_B: u32 = 32;
    const CRTC_B: u32 = 2;
    const CONN_B: u32 = 0x101;
    let cfd = open(b"/dev/dri/card0\0".as_ptr(), O_RDWR);
    if cfd < 0 { return FAILS; }
    let mut dummy = 0u64;
    if io(cfd, DRM_IOCTL_SET_MASTER, &mut dummy).is_err() { close(cfd); return FAILS; }
    // Mode 1280x720@60 (74.25 MHz) as drm_mode_modeinfo.
    let mut mi = [0u8; 68];
    let put16 = |m: &mut [u8; 68], o: usize, v: u16| { m[o..o + 2].copy_from_slice(&v.to_le_bytes()); };
    mi[0..4].copy_from_slice(&74250u32.to_le_bytes());
    put16(&mut mi, 4, 1280); put16(&mut mi, 6, 1390); put16(&mut mi, 8, 1430); put16(&mut mi, 10, 1650);
    put16(&mut mi, 14, 720); put16(&mut mi, 16, 725); put16(&mut mi, 18, 730); put16(&mut mi, 20, 750);
    mi[24..28].copy_from_slice(&60u32.to_le_bytes());
    let mut pb = PropBlob { data: mi.as_ptr() as u64, length: 68, blob_id: 0 };
    if io(cfd, DRM_IOCTL_MODE_CREATEPROPBLOB, &mut pb).is_err() {
        out(b"    (no pipe B on this configuration: infence_b skipped)\n");
        close(cfd);
        return FAILS;
    }
    let mkfb = |w: u32, h: u32| {
        let h_ = gem_create(cfd, w as u64 * 4 * h as u64);
        let mut fc = FbCmd2 { width: w, height: h, pixel_format: 0x3432_5258, flags: 2, ..Default::default() };
        fc.handles[0] = h_;
        fc.pitches[0] = w * 4;
        if h_ != 0 && io(cfd, DRM_IOCTL_MODE_ADDFB2, &mut fc).is_ok() { fc.fb_id } else { 0 }
    };
    let (b1, b2, a1) = (mkfb(1280, 720), mkfb(1280, 720), mkfb(2560, 1600));
    report(b"infence_b_fbs", b1 != 0 && b2 != 0 && a1 != 0);
    let light = [(PROP_CONN_CRTC, CRTC_B as u64)];
    let crtc = [(PROP_ACTIVE, 1u64), (PROP_MODE_ID, pb.blob_id as u64)];

    // 1. Light pipe B (blocking modeset, no fence).
    let st = plane_state(CRTC_B, b1, 1280, 720, -1);
    let r = atomic_objs(cfd, &[(CONN_B, &light), (CRTC_B, &crtc), (PLANE_B, &st[..10])], ATOMIC_ALLOW_MODESET | FLIP_EVENT, 0xB0);
    report(b"infence_b_modeset", r.is_ok() && matches!(read_event(cfd, 3000), Some((2, 0xB0, _))));

    // 2. NONBLOCK flip of B with a pending in-fence: returns at once, event after the fence.
    let sfd = pending_fence_fd(rfd);
    let st = plane_state(CRTC_B, b2, 1280, 720, sfd as i64);
    let t0 = mono_ms();
    let r = atomic_objs(cfd, &[(PLANE_B, &st[..])], FLIP_EVENT | ATOMIC_NONBLOCK, 0xB1);
    let t1 = mono_ms();
    report(b"infence_b_flip_returns_at_once", sfd >= 0 && r.is_ok() && t1 - t0 < 100);
    note(b"pipe B nonblock ioctl ms", t1 - t0);
    report(b"infence_b_no_event_before_fence", read_event(cfd, 30).is_none());

    // 3. Pipe A is not delayed by B's pending fence.
    let t2 = mono_ms();
    let ra = atomic(cfd, PLANE_PRIMARY, &[(P_FB_ID, a1 as u64), (P_CRTC_ID, 1)], FLIP_EVENT | ATOMIC_NONBLOCK, 0xA2);
    let ea = read_event(cfd, 1000);
    let t3 = mono_ms();
    report(b"infence_b_other_pipe_not_wedged", ra.is_ok() && matches!(ea, Some((2, 0xA2, _))) && t3 - t2 < 150);
    let ev = read_event(cfd, 3000);
    let t4 = mono_ms();
    report(b"infence_b_event_after_fence", matches!(ev, Some((2, 0xB1, _))) && t4 - t0 >= 200);
    note(b"pipe B flip event after ms", t4 - t0);
    if sfd >= 0 { close(sfd); }

    // 4. NONBLOCK commit that carries a modeset (ALLOW_MODESET) + in-fence: also returns at once.
    let sfd = pending_fence_fd(rfd);
    let st = plane_state(CRTC_B, b1, 1280, 720, sfd as i64);
    let t0 = mono_ms();
    let r = atomic_objs(cfd, &[(CONN_B, &light), (CRTC_B, &crtc), (PLANE_B, &st[..])],
        ATOMIC_ALLOW_MODESET | FLIP_EVENT | ATOMIC_NONBLOCK, 0xB2);
    let t1 = mono_ms();
    report(b"infence_b_modeset_returns_at_once", sfd >= 0 && r.is_ok() && t1 - t0 < 100);
    note(b"pipe B nonblock modeset ioctl ms", t1 - t0);
    report(b"infence_b_modeset_no_event_before_fence", read_event(cfd, 30).is_none());
    let ev = read_event(cfd, 3000);
    report(b"infence_b_modeset_event_after_fence", matches!(ev, Some((2, 0xB2, _))) && mono_ms() - t0 >= 200);
    if sfd >= 0 { close(sfd); }

    // 5. Same on pipe A: a NONBLOCK modeset commit with a pending in-fence.
    let sfd = pending_fence_fd(rfd);
    let sa = plane_state(1, a1, 2560, 1600, sfd as i64);
    let t0 = mono_ms();
    let r = atomic_objs(cfd, &[(PLANE_PRIMARY, &sa[..])], ATOMIC_ALLOW_MODESET | FLIP_EVENT | ATOMIC_NONBLOCK, 0xA3);
    let t1 = mono_ms();
    report(b"infence_a_modeset_flag_returns_at_once", sfd >= 0 && r.is_ok() && t1 - t0 < 100);
    let ev = read_event(cfd, 3000);
    report(b"infence_a_modeset_flag_event_after_fence", matches!(ev, Some((2, 0xA3, _))) && mono_ms() - t0 >= 200);
    if sfd >= 0 { close(sfd); }
    close(cfd);
    FAILS
}

unsafe fn kms_infence(rfd: c_int) -> i32 {
    let cfd = open(b"/dev/dri/card0\0".as_ptr(), O_RDWR);
    report(b"infence_open_card", cfd >= 0);
    if INFENCE_HW { return kms_infence_lat(rfd, cfd); }
    if cfd < 0 { return FAILS; }
    let mut dummy = 0u64;
    report(b"infence_set_master", io(cfd, DRM_IOCTL_SET_MASTER, &mut dummy).is_ok());
    let (w, hgt, pitch) = (2560u32, 1600u32, 10240u32);
    let mk = || {
        let h = gem_create(cfd, pitch as u64 * hgt as u64);
        let mut fc = FbCmd2 { width: w, height: hgt, pixel_format: 0x3432_5258, flags: 2, ..Default::default() };
        fc.handles[0] = h;
        fc.pitches[0] = pitch;
        if h != 0 && io(cfd, DRM_IOCTL_MODE_ADDFB2, &mut fc).is_ok() { fc.fb_id } else { 0 }
    };
    let (fb1, fb2) = (mk(), mk());
    report(b"infence_fbs", fb1 != 0 && fb2 != 0);
    let with = |fb: u32, fd: i64| [(P_FB_ID, fb as u64), (P_CRTC_ID, 1), (P_IN_FENCE_FD, fd as u64)];

    // 1. NONBLOCK + an unsignalled in-fence: returns at once, event after the fence.
    let sfd = pending_fence_fd(rfd);
    report(b"infence_fence_pending", sfd >= 0 && !fd_signalled(sfd));
    let t0 = mono_ms();
    let r = atomic(cfd, PLANE_PRIMARY, &with(fb1, sfd as i64), FLIP_EVENT | ATOMIC_NONBLOCK, 0x11);
    let t1 = mono_ms();
    report(b"infence_nonblock_returns_at_once", r.is_ok() && t1 - t0 < 100);
    note(b"nonblock ioctl ms", t1 - t0);
    report(b"infence_fence_still_pending", sfd >= 0 && !fd_signalled(sfd));
    report(b"infence_no_event_before_fence", read_event(cfd, 30).is_none());
    // 2. A second NONBLOCK commit while pending is EBUSY.
    let r2 = atomic(cfd, PLANE_PRIMARY, &with(fb2, -1), FLIP_EVENT | ATOMIC_NONBLOCK, 0x12);
    report(b"infence_second_nonblock_ebusy", r2 == Err(EBUSY));
    // 3. The event arrives after the fence signalled.
    let ev = read_event(cfd, 3000);
    let t2 = mono_ms();
    report(b"infence_event_after_fence", matches!(ev, Some((2, 0x11, _))) && t2 - t0 >= 200);
    note(b"flip event after ms", t2 - t0);
    if sfd >= 0 { close(sfd); }

    // 4. Closing the fence fd does not cancel the commit.
    let sfd = pending_fence_fd(rfd);
    let r = atomic(cfd, PLANE_PRIMARY, &with(fb2, sfd as i64), FLIP_EVENT | ATOMIC_NONBLOCK, 0x21);
    if sfd >= 0 { close(sfd); }
    report(b"infence_close_fd_commit_ok", r.is_ok());
    report(b"infence_close_fd_event_follows", matches!(read_event(cfd, 3000), Some((2, 0x21, _))));

    // 5. A blocking commit with a pending in-fence still works (waits for it).
    let sfd = pending_fence_fd(rfd);
    let t0 = mono_ms();
    let r = atomic(cfd, PLANE_PRIMARY, &with(fb1, sfd as i64), 0, 0);
    let t1 = mono_ms();
    report(b"infence_blocking_commit_waits", sfd >= 0 && r.is_ok() && t1 - t0 >= 200);
    note(b"blocking commit ms", t1 - t0);
    if sfd >= 0 { close(sfd); }
    let _ = read_event(cfd, 100);

    // 6. TEST_ONLY never waits for the fence.
    let sfd = pending_fence_fd(rfd);
    let t0 = mono_ms();
    let r = atomic(cfd, PLANE_PRIMARY, &with(fb2, sfd as i64), ATOMIC_TEST_ONLY, 0);
    report(b"infence_test_only_no_wait", r.is_ok() && mono_ms() - t0 < 100);
    if sfd >= 0 { close(sfd); }
    let _ = read_event(cfd, 600);

    // 7. RMFB of the framebuffer while its flip waits for the fence cancels
    //    the flip: the CRTC is free again at once.
    let sfd = pending_fence_fd(rfd);
    let r = atomic(cfd, PLANE_PRIMARY, &with(fb2, sfd as i64), FLIP_EVENT | ATOMIC_NONBLOCK, 0x31);
    let mut id = fb2;
    report(b"infence_rmfb_queued_ok", r.is_ok() && io(cfd, DRM_IOCTL_MODE_RMFB, &mut id).is_ok());
    let t0 = mono_ms();
    let r = atomic(cfd, PLANE_PRIMARY, &[(P_FB_ID, fb1 as u64), (P_CRTC_ID, 1)], FLIP_EVENT | ATOMIC_NONBLOCK, 0x32);
    report(b"infence_rmfb_cancels_pending", r.is_ok() && mono_ms() - t0 < 100);
    let mut got = false;
    for _ in 0..4 { if matches!(read_event(cfd, 1000), Some((2, 0x32, _))) { got = true; break; } }
    report(b"infence_after_rmfb_flip_completes", got);
    if sfd >= 0 { close(sfd); }

    // 8. OUT_FENCE_PTR chaining (lane outfence): commit A waits for a pending
    //    in-fence and carries an out fence; commit B names A's out fence as its
    //    IN_FENCE_FD. The out fence is PENDING until A's flip event, so B must
    //    wait for it (not flip early): B's ioctl takes about A's wait, A's event
    //    comes first, A's fence is ready by then.
    let fb3 = mk(); // fb2 was removed by step 7
    let sfd = pending_fence_fd(rfd);
    let mut ofd: i32 = -2;
    let t0 = mono_ms();
    let r = atomic_out(cfd, PLANE_PRIMARY, &with(fb1, sfd as i64), FLIP_EVENT | ATOMIC_NONBLOCK, 0x41, &mut ofd);
    report(b"infence_outfence_a", r.is_ok() && ofd >= 0 && !fd_signalled(ofd));
    let r = atomic(cfd, PLANE_PRIMARY, &with(fb3, ofd as i64), FLIP_EVENT, 0x42);
    let t1 = mono_ms();
    report(b"infence_outfence_chain_waits", r.is_ok() && t1 - t0 >= 150);
    out(b"chain: ms="); out_num(t1 - t0, false); out(b" errno="); out_num(r.err().unwrap_or(0) as u64, false); out(b"\n");
    let e1 = read_event(cfd, 2000);
    let a_ready = fd_signalled(ofd);
    let e2 = read_event(cfd, 2000);
    report(b"infence_outfence_a_event_first", matches!(e1, Some((2, 0x41, _))));
    report(b"infence_outfence_a_fence_ready", a_ready);
    report(b"infence_outfence_b_event_after", matches!(e2, Some((2, 0x42, _))));
    if sfd >= 0 { close(sfd); }
    if ofd >= 0 { close(ofd); }

    // 9. A queued flip dropped by RMFB signals its out fence at the drop (Linux
    //    signals it when the commit is torn down), while its in-fence is still pending.
    let fb4 = mk();
    let sfd = pending_fence_fd(rfd);
    let mut ofd: i32 = -2;
    let r = atomic_out(cfd, PLANE_PRIMARY, &with(fb4, sfd as i64), FLIP_EVENT | ATOMIC_NONBLOCK, 0x51, &mut ofd);
    report(b"infence_outfence_drop_queued", r.is_ok() && ofd >= 0 && !fd_signalled(ofd));
    let mut id = fb4;
    let _ = io(cfd, DRM_IOCTL_MODE_RMFB, &mut id);
    let mut p = PollFd { fd: ofd, events: 1, revents: 0 };
    let got = poll(&mut p, 1, 80) > 0;
    report(b"infence_outfence_signalled_at_drop", got && !fd_signalled(sfd));
    let _ = read_event(cfd, 1500);
    if sfd >= 0 { close(sfd); }
    if ofd >= 0 { close(ofd); }

    // 10. The open that queued a fenced flip closes with the flip still waiting
    //     for its in-fence (the fb belongs to another open, so it survives):
    //     Linux keeps the commit, so the out fence is NOT signalled at close
    //     but when the flip completes after the in-fence; no slot leaks.
    let _ = io(cfd, DRM_IOCTL_DROP_MASTER, &mut dummy);
    let cfd2 = open(b"/dev/dri/card0\0".as_ptr(), O_RDWR);
    report(b"infence_close_open2_master", cfd2 >= 0 && io(cfd2, DRM_IOCTL_SET_MASTER, &mut dummy).is_ok());
    if cfd2 >= 0 {
        let sfd = pending_fence_fd(rfd);
        let mut ofd: i32 = -2;
        let r = atomic_out(cfd2, PLANE_PRIMARY, &with(fb1, sfd as i64), FLIP_EVENT | ATOMIC_NONBLOCK, 0x61, &mut ofd);
        report(b"infence_close_commit_ok", r.is_ok() && ofd >= 0 && !fd_signalled(ofd));
        // The console hand-off at the scanout owner's close would drop the
        // flip (that is its own, tested, signal point): hand master and the
        // scanout claim to the surviving open first (DIRTYFB claims it).
        let _ = io(cfd2, DRM_IOCTL_DROP_MASTER, &mut dummy);
        let _ = io(cfd, DRM_IOCTL_SET_MASTER, &mut dummy);
        let mut dc = [0u64; 3];
        dc[0] = fb1 as u64;
        let rb = io(cfd, 0xC018_64B1, &mut dc);
        report(b"infence_close_other_claims", rb.is_ok());
        let _ = io(cfd, DRM_IOCTL_DROP_MASTER, &mut dummy);
        let sfd_at_close = fd_signalled(sfd);
        close(cfd2);
        let mut p = PollFd { fd: ofd, events: 1, revents: 0 };
        let early = poll(&mut p, 1, 60) > 0;
        // (Slow TCG: the in-fence may already be done; then the out fence may too.)
        report(b"infence_close_not_signalled_at_close", !early || sfd_at_close);
        let mut p = PollFd { fd: ofd, events: 1, revents: 0 };
        let late = poll(&mut p, 1, 3000) > 0;
        report(b"infence_close_signals_at_flip", late && fd_signalled(sfd));
        out(b"close: early="); out_num(early as u64, false); out(b" late="); out_num(late as u64, false);
        out(b" sfd="); out_num(fd_signalled(sfd) as u64, false); out(b" ofd="); out_num(ofd as u64, false); out(b"\n");
        if sfd >= 0 { close(sfd); }
        if ofd >= 0 { close(ofd); }
    }
    let _ = io(cfd, DRM_IOCTL_SET_MASTER, &mut dummy);
    let r = atomic(cfd, PLANE_PRIMARY, &with(fb1, -1), FLIP_EVENT | ATOMIC_NONBLOCK, 0x62);
    report(b"infence_close_no_slot_leak", r.is_ok() && matches!(read_event(cfd, 3000), Some((2, 0x62, _))));
    close(cfd);
    FAILS
}

unsafe fn kms_async() {
    let cfd = open(b"/dev/dri/card0\0".as_ptr(), O_RDWR);
    if cfd < 0 { return; }
    let mut planes = [0u32; 4];
    let mut pr = PlaneRes { ptr: planes.as_mut_ptr() as u64, count: 4, _pad: 0 };
    if io(cfd, DRM_IOCTL_MODE_GETPLANERESOURCES, &mut pr).is_err() || pr.count < 2 {
        out(b"    (no cursor plane on the i915 KMS backend: i915.hwcursor=0 or a pre-kmscursor kernel; async tests skipped)\n");
        close(cfd);
        return;
    }
    report(b"kms_cursor_plane_exposed", planes[0] == PLANE_PRIMARY && planes[1] == PLANE_CURSOR);
    let mut cap = GetCap { capability: 0x8 /* CURSOR_WIDTH */, value: 0 };
    report(b"kms_cap_cursor_size", io(cfd, DRM_IOCTL_GET_CAP, &mut cap).is_ok() && cap.value == 256);
    let mut dummy = 0u64;
    if io(cfd, DRM_IOCTL_SET_MASTER, &mut dummy).is_err() {
        out(b"    (card0 has another master, e.g. a greeter: async flip tests skipped)\n");
        close(cfd);
        return;
    }
    let (w, hgt, pitch) = (2560u32, 1600u32, 10240u32);
    let fbh = gem_create(cfd, pitch as u64 * hgt as u64);
    let mut fc = FbCmd2 { width: w, height: hgt, pixel_format: 0x3432_5258, flags: 2, ..Default::default() };
    fc.handles[0] = fbh;
    fc.pitches[0] = pitch;
    let added = fbh != 0 && io(cfd, DRM_IOCTL_MODE_ADDFB2, &mut fc).is_ok() && fc.fb_id != 0;
    let pfb = fc.fb_id as u64;
    let prim = [(P_FB_ID, pfb), (P_CRTC_ID, 1)];

    // Nonblocking flip + event; a second one while pending is EBUSY.
    let t0 = mono_ms();
    let a = added && atomic(cfd, PLANE_PRIMARY, &prim, FLIP_EVENT | ATOMIC_NONBLOCK, 0xA1).is_ok();
    let t1 = mono_ms();
    report(b"kms_nonblock_flip_returns_at_once", a && t1 - t0 < 10);
    let b = atomic(cfd, PLANE_PRIMARY, &prim, FLIP_EVENT | ATOMIC_NONBLOCK, 0xA2);
    report(b"kms_nonblock_while_pending_ebusy", a && b == Err(EBUSY));
    let ev = read_event(cfd, 1000);
    let t2 = mono_ms();
    report(b"kms_flip_event_at_vblank", matches!(ev, Some((2, 0xA1, _))));
    note(b"flip event after ms", t2 - t0);

    // Cursor: a TEST_ONLY probe, an image, then a move; each commit's event.
    let mut cd = CreateDumb { width: 64, height: 64, bpp: 32, ..Default::default() };
    let dumb = io(cfd, DRM_IOCTL_MODE_CREATE_DUMB, &mut cd).is_ok() && cd.handle != 0;
    let mut cf = FbCmd2 { width: 64, height: 64, pixel_format: 0x3432_5241, ..Default::default() };
    cf.handles[0] = cd.handle;
    cf.pitches[0] = cd.pitch;
    let cadded = dumb && io(cfd, DRM_IOCTL_MODE_ADDFB2, &mut cf).is_ok() && cf.fb_id != 0;
    let cur = |x: i64, y: i64| [(P_CRTC_ID, 1u64), (P_FB_ID, cf.fb_id as u64), (P_CRTC_X, x as u64), (P_CRTC_Y, y as u64),
        (P_CRTC_W, 64), (P_CRTC_H, 64), (P_SRC_X, 0), (P_SRC_Y, 0), (P_SRC_W, 64 << 16), (P_SRC_H, 64 << 16)];
    report(b"kms_cursor_test_only", cadded && atomic(cfd, PLANE_CURSOR, &cur(100, -10), ATOMIC_TEST_ONLY, 0).is_ok());
    let c1 = cadded && atomic(cfd, PLANE_CURSOR, &cur(100, -10), FLIP_EVENT | ATOMIC_NONBLOCK, 0xB1).is_ok();
    report(b"kms_cursor_image_event", c1 && matches!(read_event(cfd, 1000), Some((2, 0xB1, _))));
    let c2 = atomic(cfd, PLANE_CURSOR, &[(P_CRTC_X, 200)], FLIP_EVENT | ATOMIC_NONBLOCK, 0xB2).is_ok();
    report(b"kms_cursor_move_event", c2 && matches!(read_event(cfd, 1000), Some((2, 0xB2, _))));

    // A blocking commit behind a pending one waits for it.
    let p1 = atomic(cfd, PLANE_PRIMARY, &prim, FLIP_EVENT | ATOMIC_NONBLOCK, 0xC1).is_ok();
    let p2 = atomic(cfd, PLANE_CURSOR, &[(P_CRTC_X, 300)], FLIP_EVENT, 0xC2).is_ok();
    let e1 = read_event(cfd, 1000);
    let e2 = read_event(cfd, 1000);
    report(b"kms_blocking_commit_waits", p1 && p2 && matches!(e1, Some((2, 0xC1, _))) && matches!(e2, Some((2, 0xC2, _))));
    if let (Some((_, _, s1)), Some((_, _, s2))) = (e1, e2) { report(b"kms_event_sequence_advances", s2 > s1); }

    // lane i915feat: caps, real WAIT_VBLANK, async flips, IN_FENCE_FD, big cursors.
    let mut cap7 = GetCap { capability: 0x7, value: 0 };
    report(b"kms_cap_async_page_flip", io(cfd, DRM_IOCTL_GET_CAP, &mut cap7).is_ok() && cap7.value == 1);
    let mut cap8 = GetCap { capability: 0x8, value: 0 };
    report(b"kms_cap_cursor_256", io(cfd, DRM_IOCTL_GET_CAP, &mut cap8).is_ok() && cap8.value == 256);

    let vb = |typ: u32, seq: u32| -> Result<(u32, i64, i64), i32> {
        let mut v = WaitVblank { typ, seq, tv_sec: 0, tv_usec: 0 };
        io(cfd, DRM_IOCTL_WAIT_VBLANK, &mut v).map(|_| (v.seq, v.tv_sec, v.tv_usec))
    };
    let v0 = vb(1, 0);
    report(b"kms_wait_vblank_relative0_now", v0.is_ok());
    let s0 = v0.map_or(0, |v| v.0);
    let tw = mono_ms();
    let v1 = vb(1, 1);
    let v2 = vb(1, 1);
    let v3 = vb(1, 1);
    let tw = mono_ms() - tw;
    report(b"kms_wait_vblank_sequence_advances", matches!((v1, v2, v3), (Ok(a), Ok(b), Ok(c)) if a.0 > s0 && b.0 > a.0 && c.0 > b.0));
    // Three frames at 60 Hz take 33..50 ms; a stub that returns at once fails.
    report(b"kms_wait_vblank_takes_frames", v3.is_ok() && tw >= 25 && tw < 400);
    note(b"3 vblank waits ms", tw);
    report(b"kms_wait_vblank_timestamp", matches!(v3, Ok((_, sec, _)) if sec > 0));
    let t1 = mono_ms();
    let past = vb(0, s0);
    report(b"kms_wait_vblank_absolute_past_immediate", past.is_ok() && mono_ms() - t1 < 10);
    let fut = vb(0, s0.wrapping_add(8));
    report(b"kms_wait_vblank_absolute_future", matches!(fut, Ok(f) if f.0.wrapping_sub(s0.wrapping_add(8)) < 100));
    report(b"kms_wait_vblank_bad_crtc_einval", vb(0x2000_0001, 0) == Err(EINVAL));
    let mut gs = CrtcSeq { crtc_id: 1, active: 0, sequence: 0, sequence_ns: 0 };
    report(b"kms_crtc_get_sequence", io(cfd, DRM_IOCTL_CRTC_GET_SEQUENCE, &mut gs).is_ok() && gs.active == 1 && gs.sequence >= s0 as u64 && gs.sequence_ns > 0);

    // Async flip: accepted, completes its event, never with a modeset.
    let a1 = added && atomic(cfd, PLANE_PRIMARY, &prim, FLIP_EVENT | ATOMIC_NONBLOCK | ATOMIC_ASYNC, 0xD1).is_ok();
    report(b"kms_async_flip_accepted", a1);
    report(b"kms_async_flip_event", a1 && matches!(read_event(cfd, 1000), Some((2, 0xD1, _))));
    report(b"kms_async_flip_modeset_einval", atomic(cfd, PLANE_PRIMARY, &prim, ATOMIC_ASYNC | 0x400, 0) == Err(EINVAL));
    let l1 = added && io(cfd, DRM_IOCTL_MODE_PAGE_FLIP, &mut PageFlip { crtc_id: 1, fb_id: fc.fb_id, flags: 3, reserved: 0, user_data: 0xD2 }).is_ok();
    report(b"kms_legacy_async_flip", l1 && matches!(read_event(cfd, 1000), Some((2, 0xD2, _))));

    // IN_FENCE_FD: -1 is none, a signalled sync_file passes, junk is EINVAL.
    let mut sc = SyncobjCreate { handle: 0, flags: 1 };
    let sig = io(cfd, DRM_IOCTL_SYNCOBJ_CREATE, &mut sc).is_ok() && sc.handle != 0;
    let mut hf = SyncobjFd { handle: sc.handle, flags: 1, fd: -1, pad: 0 };
    let sfd = if sig && io(cfd, DRM_IOCTL_SYNCOBJ_HANDLE_TO_FD, &mut hf).is_ok() { hf.fd } else { -1 };
    report(b"kms_in_fence_fd_exported", sfd >= 0);
    let with = |fd: i64| [(P_FB_ID, pfb), (P_CRTC_ID, 1), (P_IN_FENCE_FD, fd as u64)];
    report(b"kms_in_fence_fd_minus1_ok", atomic(cfd, PLANE_PRIMARY, &with(-1), ATOMIC_TEST_ONLY, 0).is_ok());
    let f1 = atomic(cfd, PLANE_PRIMARY, &with(sfd as i64), FLIP_EVENT | ATOMIC_NONBLOCK, 0xE1);
    report(b"kms_in_fence_fd_signalled_flips", sfd >= 0 && f1.is_ok() && matches!(read_event(cfd, 1000), Some((2, 0xE1, _))));
    report(b"kms_in_fence_fd_junk_einval", atomic(cfd, PLANE_PRIMARY, &with(9999), 0, 0) == Err(EINVAL));
    if sfd >= 0 { close(sfd); }

    // Cursors beyond 64x64: 128 and 256 ARGB images, as Linux's skl+ cursor.
    for &csz in &[128u32, 256] {
        let mut d2 = CreateDumb { width: csz, height: csz, bpp: 32, ..Default::default() };
        let ok2 = io(cfd, DRM_IOCTL_MODE_CREATE_DUMB, &mut d2).is_ok() && d2.handle != 0;
        let mut f2 = FbCmd2 { width: csz, height: csz, pixel_format: 0x3432_5241, ..Default::default() };
        f2.handles[0] = d2.handle;
        f2.pitches[0] = d2.pitch;
        let add2 = ok2 && io(cfd, DRM_IOCTL_MODE_ADDFB2, &mut f2).is_ok() && f2.fb_id != 0;
        let sh = (csz as u64) << 16;
        let kv = [(P_CRTC_ID, 1u64), (P_FB_ID, f2.fb_id as u64), (P_CRTC_X, 40), (P_CRTC_Y, 40),
            (P_CRTC_W, csz as u64), (P_CRTC_H, csz as u64), (P_SRC_X, 0), (P_SRC_Y, 0), (P_SRC_W, sh), (P_SRC_H, sh)];
        let r = add2 && atomic(cfd, PLANE_CURSOR, &kv, FLIP_EVENT | ATOMIC_NONBLOCK, 0xF0 + (csz >> 7) as u64).is_ok();
        let name: &[u8] = if csz == 128 { b"kms_cursor_128_image" } else { b"kms_cursor_256_image" };
        report(name, r && matches!(read_event(cfd, 1000), Some((2, u, _)) if u == 0xF0 + (csz >> 7) as u64));
        if let Some(sz) = proc_i915(b"cursor_size") { report(if csz == 128 { b"kms_cursor_128_in_hw" } else { b"kms_cursor_256_in_hw" }, sz == csz as u64); }
        let _ = atomic(cfd, PLANE_CURSOR, &[(P_FB_ID, 0), (P_CRTC_ID, 0)], 0, 0);
        let mut id = f2.fb_id;
        if add2 { let _ = io(cfd, DRM_IOCTL_MODE_RMFB, &mut id); }
        let mut dh2 = d2.handle;
        if ok2 { let _ = io(cfd, DRM_IOCTL_MODE_DESTROY_DUMB, &mut dh2); }
    }

    // L8.9 (lane i915wc): a WC CPU mapping is honoured — a scanout object
    // written only through MMAP_OFFSET_WC flips without the clflush, while a
    // WB-mapped one (also mapped WC: mixed counts as WB) still flushes.
    let size = pitch as usize * hgt as usize;
    let wh = gem_create(cfd, size as u64);
    let woff = mmap_offset(cfd, wh, 1);
    let wp = if woff != 0 { mmap(core::ptr::null_mut(), size, PROT_READ | PROT_WRITE, MAP_SHARED, cfd, woff as i64) } else { -1isize as *mut c_void };
    let wmapped = wp as isize != -1;
    if wmapped {
        let q = wp as *mut u32;
        for i in (0..size / 4).step_by(1024) { core::ptr::write_volatile(q.add(i), 0x00FF_8000 | i as u32); }
    }
    let wc_again = mmap_offset(cfd, wh, 1);
    report(b"wc_mmap_offset_stable", wmapped && wc_again == woff);
    let mut wf = FbCmd2 { width: w, height: hgt, pixel_format: 0x3432_5258, flags: 2, ..Default::default() };
    wf.handles[0] = wh;
    wf.pitches[0] = pitch;
    let wadded = wmapped && io(cfd, DRM_IOCTL_MODE_ADDFB2, &mut wf).is_ok() && wf.fb_id != 0;
    let wprim = [(P_FB_ID, wf.fb_id as u64), (P_CRTC_ID, 1)];
    let flip = |pr: &[(u32, u64)], tag: u64| atomic(cfd, PLANE_PRIMARY, pr, FLIP_EVENT | ATOMIC_NONBLOCK, tag).is_ok()
        && matches!(read_event(cfd, 1000), Some((2, t, _)) if t == tag);
    let f0 = proc_i915(b"flips_clflushed");
    let wflips = wadded && flip(&wprim, 0xD1) && flip(&prim, 0xD2) && flip(&wprim, 0xD3);
    let f1 = proc_i915(b"flips_clflushed");
    // fbh (never CPU-mapped yet, flushed once at ADDFB2) flips in between.
    let fb_wb = mmap_offset(cfd, fbh, 2);
    let fb_wc = mmap_offset(cfd, fbh, 1);
    let bp = if fb_wb != 0 { mmap(core::ptr::null_mut(), size, PROT_READ | PROT_WRITE, MAP_SHARED, cfd, fb_wb as i64) } else { -1isize as *mut c_void };
    if bp as isize != -1 { core::ptr::write_volatile(bp as *mut u32, 0x1234_5678); }
    let g0 = proc_i915(b"flips_clflushed");
    let bflip = bp as isize != -1 && flip(&prim, 0xD4) && flip(&wprim, 0xD5) && flip(&prim, 0xD6);
    let g1 = proc_i915(b"flips_clflushed");
    match (f0, f1, g0, g1) {
        (Some(a), Some(b), Some(c), Some(d)) => {
            note(b"wc flips clflushed", b - a);
            note(b"wb flips clflushed", d - c);
            // none in the WC run; both fbh flips once fbh has a WB mapping.
            report(b"wc_mapped_scanout_flips_no_clflush", wflips && b - a == 0);
            report(b"wb_mapped_scanout_flips_clflush", bflip && d - c == 2);
        }
        _ => out(b"    (no flips_clflushed in /proc/i915: WC flip tests skipped)\n"),
    }
    report(b"wc_and_wb_offsets_differ", fb_wb != 0 && fb_wc != 0 && fb_wb != fb_wc);
    // Every mode's offset is an opaque drm_offset value (16 TiB window,
    // page-aligned), never the BO's physical base or base|mode tag.
    let fb_uc = mmap_offset(cfd, fbh, 3);
    let opaque = |o: u64| o >= 1u64 << 44 && o & 0xfff == 0;
    report(b"mmap_offsets_opaque_per_mode", opaque(fb_wb) && opaque(fb_wc) && opaque(fb_uc)
        && fb_uc != fb_wb && fb_uc != fb_wc);
    let wcn = proc_i915(b"mmap_wc").unwrap_or(0);
    report(b"proc_i915_counts_wc_mmaps", wcn >= 2);
    // Readback through the WC view of what was stored through it.
    report(b"wc_mapping_reads_back", wmapped && core::ptr::read_volatile((wp as *const u32).add(1024)) == 0x00FF_8000 | 1024);
    // L8.9 (lane i915ddb): whole-pipe DDB after the flips above — plane 1A
    // owns blocks 0..860 and the cursor the fixed 32 at the top of gen9's 892
    // (raw BUF_CFG: start | (end - 1) << 16).
    let (dp, dc) = (proc_i915(b"ddb_plane"), proc_i915(b"ddb_cursor"));
    note(b"ddb_plane", dp.unwrap_or(u64::MAX));
    note(b"ddb_cursor", dc.unwrap_or(u64::MAX));
    report(b"ddb_plane_whole_pipe_0_860", dp == Some(859 << 16));
    report(b"ddb_cursor_top_32_860_892", dc == Some(891 << 16 | 860));
    // Legacy GEM_MMAP + I915_MMAP_WC: a CPU address onto the object's pages
    // through the WC path (counted as a WC map), honouring `offset`; the
    // caller's struct comes back intact; unknown flags EINVAL; past the
    // object EINVAL; MMAP_OFFSET_FIXED is ENODEV on an integrated part.
    let wc0 = proc_i915(b"mmap_wc").unwrap_or(0);
    let mut gm = GemMmap { handle: wh, offset: 4096, size: 4096, flags: 1, ..Default::default() };
    let gm_ok = io(cfd, I915_GEM_MMAP, &mut gm).is_ok() && gm.addr_ptr != 0;
    report(b"gem_mmap_wc_returns_address", gm_ok);
    report(b"gem_mmap_struct_preserved", gm.handle == wh && gm.offset == 4096 && gm.size == 4096 && gm.flags == 1);
    report(b"gem_mmap_wc_counted_as_wc", proc_i915(b"mmap_wc").unwrap_or(0) == wc0 + 1);
    if gm_ok && wmapped {
        core::ptr::write_volatile(gm.addr_ptr as *mut u32, 0x5A5A_1234);
        report(b"gem_mmap_offset_aliases_page_1", core::ptr::read_volatile((wp as *const u32).add(1024)) == 0x5A5A_1234);
        munmap(gm.addr_ptr as *mut c_void, 4096);
    }
    let mut bad = GemMmap { handle: wh, size: 4096, flags: 2, ..Default::default() };
    report(b"gem_mmap_unknown_flag_einval", io(cfd, I915_GEM_MMAP, &mut bad) == Err(EINVAL));
    let mut past = GemMmap { handle: wh, offset: (size as u64 + 4095) & !4095, size: 4096, ..Default::default() };
    report(b"gem_mmap_past_object_einval", io(cfd, I915_GEM_MMAP, &mut past) == Err(EINVAL));
    let mut fx = MmapOffset { handle: wh, flags: 4, ..Default::default() };
    report(b"mmap_offset_fixed_enodev_on_integrated", io(cfd, I915_GEM_MMAP_OFFSET, &mut fx) == Err(ENODEV));
    let _ = atomic(cfd, PLANE_PRIMARY, &prim, 0, 0);
    if bp as isize != -1 { munmap(bp, size); }
    if wmapped { munmap(wp, size); }
    let mut id = wf.fb_id;
    if wadded { let _ = io(cfd, DRM_IOCTL_MODE_RMFB, &mut id); }
    let _ = gem_close(cfd, wh);

    let _ = atomic(cfd, PLANE_CURSOR, &[(P_FB_ID, 0), (P_CRTC_ID, 0)], 0, 0);
    let mut id = cf.fb_id;
    if cadded { let _ = io(cfd, DRM_IOCTL_MODE_RMFB, &mut id); }
    let mut dh = cd.handle;
    if dumb { let _ = io(cfd, DRM_IOCTL_MODE_DESTROY_DUMB, &mut dh); }
    let mut id = fc.fb_id;
    if added { let _ = io(cfd, DRM_IOCTL_MODE_RMFB, &mut id); }
    let _ = gem_close(cfd, fbh);
    let _ = io(cfd, DRM_IOCTL_DROP_MASTER, &mut dummy);
    close(cfd);
}

// ── BO lifetime churn (lane ffoom) ──────────────────────────────────────────
//
// What iris + a Wayland client + Firefox's dma-buf/shm paths do to the kernel
// for every frame, thousands of times: GEM_CREATE(_EXT), MMAP_OFFSET + mmap,
// a GPU write through a softpinned VA, PRIME export (sometimes twice: one
// dma-buf per object), mmap of the dma-buf, FD_TO_HANDLE on the exporter,
// the fd sent over a socket (SCM_RIGHTS) and imported on card0 by the
// "compositor", every close, a memfd shm segment alongside. Afterwards every
// resource must be back at its baseline: i915 objects/KiB/VA (private
// GETPARAMs), tmpfs pool slots (statvfs("/tmp").f_ffree) and free RAM.
// Then the pool must hold more dma-bufs + memfds than the old 512 slots.

const CHURN_ITERS: u32 = 2000;
const P_OBJS: i32 = 0x4C45_0001;
const P_KIB: i32 = 0x4C45_0002;
const P_ZOMBIES: i32 = 0x4C45_0003;
const P_VA_KIB: i32 = 0x4C45_0004;
const P_VMS: i32 = 0x4C45_0005;
const P_TMP_ORPHANS: i32 = 0x4C45_0006;
const P_OPENS: i32 = 0x4C45_0008;

/// Nameless tmpfs slots nothing refers to (a leak by definition). A close
/// in flight on another CPU can show one for microseconds: ask a few times.
fn tmp_orphans(fd: c_int) -> i64 {
    let mut v = gp(fd, P_TMP_ORPHANS);
    for _ in 0..20 {
        if v == 0 { break; }
        let ts = [0i64, 5_000_000];
        unsafe { syscall(SYS_NANOSLEEP, ts.as_ptr(), core::ptr::null_mut::<i64>()); }
        v = gp(fd, P_TMP_ORPHANS);
    }
    v
}

/// Global counters (tmpfs slots, MemFree) only mean something when nobody
/// else is using the device; a compositor churning its own buffers moves
/// them. This test's own opens: renderD128 and card0.
fn quiet(fd: c_int) -> bool { gp(fd, P_OPENS) <= 2 }

#[repr(C)]
pub struct MsgHdr { name: *mut c_void, namelen: u32, iov: *mut IoVec, iovlen: usize, control: *mut c_void, controllen: usize, flags: c_int }
#[repr(C)]
pub struct IoVec { base: *mut c_void, len: usize }

#[cfg(target_arch = "x86_64")]
const SYS_MEMFD_CREATE: i64 = 319;
#[cfg(target_arch = "aarch64")]
const SYS_MEMFD_CREATE: i64 = 279;
#[cfg(target_arch = "x86_64")]
const SYS_NANOSLEEP: i64 = 35;
#[cfg(target_arch = "aarch64")]
const SYS_NANOSLEEP: i64 = 101;

fn tmp_ffree() -> u64 {
    let mut b = [0u64; 16];
    if unsafe { statvfs(b"/tmp\0".as_ptr(), b.as_mut_ptr()) } != 0 { return 0; }
    b[6] // f_ffree
}

fn fd_ino(fd: c_int) -> u64 {
    let mut b = [0u64; 32];
    if unsafe { fstat(fd, b.as_mut_ptr()) } != 0 { return 0; }
    b[1] // st_ino
}

fn mem_free_kib() -> u64 { meminfo_kib(b"MemFree:") }

fn meminfo_kib(key: &[u8]) -> u64 {
    let mut buf = [0u8; 512];
    let n = read_file(b"/proc/meminfo\0", &mut buf);
    let t = &buf[..n];
    let Some(at) = t.windows(key.len()).position(|w| w == key) else { return 0 };
    let mut v = 0u64;
    for &c in &t[at + key.len()..] {
        if c == b' ' { continue; }
        if !c.is_ascii_digit() { break; }
        v = v * 10 + (c - b'0') as u64;
    }
    v
}

fn send_fd(sock: c_int, fd: c_int) -> bool {
    let mut byte = [0x55u8; 1];
    let mut iov = IoVec { base: byte.as_mut_ptr() as *mut c_void, len: 1 };
    let mut cbuf = [0u64; 3]; // cmsghdr (16) + one int, 8-aligned
    cbuf[0] = 20; // cmsg_len = CMSG_LEN(sizeof(int))
    cbuf[1] = 1 | 1 << 32; // SOL_SOCKET, SCM_RIGHTS
    cbuf[2] = fd as u32 as u64;
    let m = MsgHdr { name: core::ptr::null_mut(), namelen: 0, iov: &mut iov, iovlen: 1,
                     control: cbuf.as_mut_ptr() as *mut c_void, controllen: 24, flags: 0 };
    unsafe { sendmsg(sock, &m, 0) == 1 }
}

fn recv_fd(sock: c_int) -> c_int {
    let mut byte = [0u8; 1];
    let mut iov = IoVec { base: byte.as_mut_ptr() as *mut c_void, len: 1 };
    let mut cbuf = [0u64; 4];
    let mut m = MsgHdr { name: core::ptr::null_mut(), namelen: 0, iov: &mut iov, iovlen: 1,
                         control: cbuf.as_mut_ptr() as *mut c_void, controllen: 32, flags: 0 };
    let n = unsafe { recvmsg(sock, &mut m, 0x4000_0000 /* MSG_CMSG_CLOEXEC */) };
    if n != 1 || m.controllen < 20 || cbuf[1] != (1 | 1 << 32) { return -1; }
    cbuf[2] as u32 as i32
}

fn export(fd: c_int, h: u32) -> c_int {
    let mut ph = PrimeHandle { handle: h, flags: 0x80002 /* RDWR|CLOEXEC */, fd: -1 };
    if io(fd, DRM_IOCTL_PRIME_HANDLE_TO_FD, &mut ph).is_ok() { ph.fd } else { -1 }
}

fn import(fd: c_int, dfd: c_int) -> u32 {
    let mut im = PrimeHandle { handle: 0, flags: 0, fd: dfd };
    if io(fd, DRM_IOCTL_PRIME_FD_TO_HANDLE, &mut im).is_ok() { im.handle } else { 0 }
}

fn gp(fd: c_int, p: i32) -> i64 { getparam(fd, p).map_or(-1, |v| v as i64) }

struct Base { objs: i64, kib: i64, va: i64, vms: i64, ffree: u64, free_kib: u64 }

fn base(fd: c_int) -> Base {
    Base { objs: gp(fd, P_OBJS), kib: gp(fd, P_KIB), va: gp(fd, P_VA_KIB), vms: gp(fd, P_VMS),
           ffree: tmp_ffree(), free_kib: mem_free_kib() }
}

/// Zombies (closed objects whose last request has not retired) drain once the
/// soft/hard engine idles; give them a moment before comparing.
unsafe fn settle(fd: c_int) {
    for _ in 0..200 {
        let h = gem_create(fd, 4096); // GEM_CREATE reaps
        if h != 0 { let _ = gem_close(fd, h); }
        if gp(fd, P_ZOMBIES) <= 0 { return; }
        let ts = [0i64, 10_000_000];
        syscall(SYS_NANOSLEEP, ts.as_ptr(), core::ptr::null_mut::<i64>());
    }
}

const HOLD_SIZE: usize = 2 << 20;

/// PREAD or PWRITE of the whole object, asking again on EINTR as libdrm does. Counts the EINTRs.
unsafe fn prw_retry(fd: c_int, h: u32, write: bool, buf: *mut u32, eintr: &mut u32) -> Result<(), i32> {
    loop {
        let mut p = Prw { handle: h, offset: 0, size: HOLD_SIZE as u64, data: buf as u64, ..Default::default() };
        match io(fd, if write { I915_GEM_PWRITE } else { I915_GEM_PREAD }, &mut p) {
            Err(4) => *eintr += 1,
            r => return r,
        }
    }
}

/// PREAD and PWRITE of an object a request still uses (`i915.fake_exec_ms`)
/// keep it until they are done: it is closed, or the calling process is stopped
/// and continued, or killed, in the meantime. Every object is gone afterwards.
unsafe fn prw_holds(fd: c_int) {
    const WORDS: usize = HOLD_SIZE / 4;
    const SIGKILL: c_int = 9;
    const SIGCONT: c_int = 18;
    const SIGSTOP: c_int = 19;
    let bh = gem_create(fd, 4096);
    let bp = map(fd, bh, 4096);
    let buf = mmap(core::ptr::null_mut(), HOLD_SIZE, PROT_READ | PROT_WRITE, 0x22 /* PRIVATE|ANONYMOUS */, -1, 0) as *mut u32;
    if bh == 0 || bp.is_null() || buf as isize == -1 { report(b"holds_setup", false); return; }
    *bp = 0x0A << 23;
    settle(fd);
    let objs = gp(fd, P_OBJS);
    let names: [[&[u8]; 3]; 2] = [
        [b"pread_object_closed_meanwhile", b"pread_caller_stopped_and_continued", b"pread_caller_killed"],
        [b"pwrite_object_closed_meanwhile", b"pwrite_caller_stopped_and_continued", b"pwrite_caller_killed"],
    ];
    for write in [false, true] {
        for (case, name) in names[write as usize].iter().enumerate() {
            let tag = 0x5A00_0000 | (case as u32) << 8 | write as u32;
            let h = gem_create(fd, HOLD_SIZE as u64);
            let p = map(fd, h, HOLD_SIZE);
            if h == 0 || p.is_null() { report(name, false); continue; }
            fill(p, WORDS, tag);
            fill(buf, WORDS, if write { !tag } else { 0 });
            let mut o = [obj(bh, CB_VA, false), obj(h, SH_VA, true)];
            let mut ok = exec(fd, &mut o, 1);
            let t0 = mono_ms();
            let pid = fork();
            if pid == 0 {
                let mut eintr = 0;
                let r = prw_retry(fd, h, write, buf, &mut eintr);
                _exit(match r { Ok(()) if write || check(buf, WORDS, tag) => 0, Ok(()) => 1, Err(e) => e.clamp(2, 100) });
            }
            ok &= pid > 0;
            sleep_ms(60);
            let mut st = 0;
            if case == 0 { ok &= gem_close(fd, h).is_ok(); }
            if case == 1 {
                ok &= kill(pid, SIGSTOP) == 0 && waitpid(pid, &mut st, 2 /* WUNTRACED */) == pid && st == SIGSTOP << 8 | 0x7f;
                sleep_ms(20);
                ok &= kill(pid, SIGCONT) == 0;
            }
            if case == 2 { ok &= kill(pid, SIGKILL) == 0; }
            ok &= waitpid(pid, &mut st, 0) == pid;
            ok &= st == if case == 2 { SIGKILL } else { 0 };
            // Well under fake_exec_ms: a killed caller does not wait for the request.
            if case == 2 { note(b"  killed caller gone after ms", mono_ms() - t0); }
            if !ok { note(b"  wait status", st as u64); }
            if case != 0 { ok &= wait_bo(fd, h); }
            // The mapping still shows the object: the data written, or the old data.
            if case != 2 { ok &= check(p, WORDS, if write { !tag } else { tag }); }
            munmap(p as *mut c_void, HOLD_SIZE);
            if case != 0 { ok &= gem_close(fd, h).is_ok(); }
            ok &= wait_bo(fd, bh);
            settle(fd);
            let now = gp(fd, P_OBJS);
            if now != objs { note(b"  objects left over", (now - objs) as u64); ok = false; }
            report(name, ok);
        }
    }
    munmap(buf as *mut c_void, HOLD_SIZE);
    munmap(bp as *mut c_void, 4096);
    let _ = gem_close(fd, bh);
}

unsafe fn churn(fd: c_int, iters: u32) {
    if gp(fd, P_OBJS) < 0 {
        out(b"    (kernel without the i915 accounting GETPARAMs: churn skipped)\n");
        report(b"churn_accounting_params", false);
        return;
    }
    let cfd = open(b"/dev/dri/card0\0".as_ptr(), O_RDWR);
    let mut sv = [-1i32; 2];
    let sock_ok = socketpair(1 /* AF_UNIX */, 1 /* SOCK_STREAM */ | 0x8_0000, 0, sv.as_mut_ptr()) == 0;
    settle(fd);
    let b0 = base(fd);
    note(b"baseline objs", b0.objs as u64);
    note(b"baseline tmpfs ffree", b0.ffree);
    note(b"baseline MemFree KiB", b0.free_kib);
    // Sizes a browser/compositor churns: tiny, 64 KiB, 1 MiB + a page (not a
    // power of two), a 1080p NV12 frame, a 1080p XRGB frame.
    let sizes = [4096u64, 65536, (1 << 20) + 4096, 3_110_400, 8_294_400];
    let mut bad = [0u32; 10];
    const CREATE: usize = 0; const MAP: usize = 1; const EXPORT: usize = 2; const DMABUF: usize = 3; const IMPORT: usize = 4;
    const XFER: usize = 5; const DEDUP: usize = 6; const EXEC: usize = 7; const MEMFD: usize = 8; const CLOSE: usize = 9;
    let batch = gem_create(fd, 4096);
    let bp = map(fd, batch, 4096);
    let batch_va: u64 = 0x0000_7FFE_0000_0000;
    let mut max_objs = 0i64;
    let mut done = 0u32;
    for i in 0..iters {
        let size = sizes[(i as usize) % sizes.len()];
        let h = if i & 1 == 0 { gem_create(fd, size) } else {
            let mut regions = [0u32; 1];
            let mut rx = ExtRegions { base: UserExt { name: 0, ..Default::default() }, num: 1, regions: regions.as_mut_ptr() as u64, ..Default::default() };
            let mut cx = GemCreateExt { size, ext: &mut rx as *mut ExtRegions as u64, ..Default::default() };
            if io(fd, I915_GEM_CREATE_EXT, &mut cx).is_ok() { cx.handle } else { 0 }
        };
        if h == 0 { bad[CREATE] += 1; if bad[CREATE] > 8 { break; } continue; }
        let len = ((size + 4095) & !4095) as usize;
        let words = len / 4;
        let tag = 0xC4A0_0000 | i;
        let p = map(fd, h, len);
        if p.is_null() { bad[MAP] += 1; } else {
            p.write_volatile(tag);
            p.add(words - 1).write_volatile(!tag);
        }
        // Every 8th object: a GPU store into it through a softpinned VA
        // that moves each time (bound in the default VM, freed with the
        // object).
        if i % 8 == 0 && !bp.is_null() {
            let va = 0x0000_0001_0000_0000u64 + ((i as u64 / 8) % 4096) * 0x0100_0000;
            let b = core::slice::from_raw_parts_mut(bp, 1024);
            let at = sdi(b, 0, va + 4, tag ^ 0x5A5A);
            b[at] = 0x0A << 23;
            let mut objs = [obj(batch, batch_va, false), obj(h, va, true)];
            if !exec(fd, &mut objs, 1) || !wait_bo(fd, h) || p.is_null() || p.add(1).read_volatile() != tag ^ 0x5A5A {
                bad[EXEC] += 1;
            }
        }
        let dfd = export(fd, h);
        if dfd < 0 { bad[EXPORT] += 1; } else {
            if i % 4 == 0 {
                // A second export of a live object is the same dma-buf.
                let d2 = export(fd, h);
                if d2 < 0 || fd_ino(d2) == 0 || fd_ino(d2) != fd_ino(dfd) { bad[DEDUP] += 1; }
                if d2 >= 0 { close(d2); }
            }
            let d = mmap(core::ptr::null_mut(), len, PROT_READ | PROT_WRITE, MAP_SHARED, dfd, 0);
            if d as isize == -1 { bad[DMABUF] += 1; } else {
                let d = d as *mut u32;
                if !p.is_null() && (d.read_volatile() != tag || d.add(words - 1).read_volatile() != !tag) { bad[DMABUF] += 1; }
                munmap(d as *mut c_void, len);
            }
            if import(fd, dfd) != h { bad[IMPORT] += 1; }
            if sock_ok && cfd >= 0 {
                // The Wayland path: the client sends the dma-buf and closes
                // its copy; the compositor imports it on its own open.
                let sent = send_fd(sv[0], dfd);
                close(dfd);
                let rfd = if sent { recv_fd(sv[1]) } else { -1 };
                if rfd < 0 { bad[XFER] += 1; } else {
                    let ch = import(cfd, rfd);
                    if ch == 0 || gem_close(cfd, ch).is_err() { bad[XFER] += 1; }
                    close(rfd);
                }
            } else {
                close(dfd);
            }
        }
        // Firefox's IPC shared memory: memfd, size, map, close, use, unmap.
        let mfd = syscall(SYS_MEMFD_CREATE, b"ffshm\0".as_ptr(), 1u64 /* MFD_CLOEXEC */) as c_int;
        if mfd < 0 { bad[MEMFD] += 1; } else if ftruncate(mfd, 65536) != 0 { bad[MEMFD] += 1; close(mfd); } else {
            let m = mmap(core::ptr::null_mut(), 65536, PROT_READ | PROT_WRITE, MAP_SHARED, mfd, 0);
            close(mfd);
            if m as isize == -1 { bad[MEMFD] += 1; } else {
                (m as *mut u32).add(100).write_volatile(tag);
                if (m as *mut u32).add(100).read_volatile() != tag { bad[MEMFD] += 1; }
                munmap(m, 65536);
            }
        }
        let live = gp(fd, P_OBJS);
        if live > max_objs { max_objs = live; }
        if !p.is_null() { munmap(p as *mut c_void, len); }
        if gem_close(fd, h).is_err() { bad[CLOSE] += 1; }
        done += 1;
        if VERBOSE && i % 500 == 499 {
            out(b"    churn "); out_num(i as u64 + 1, false); out(b": objs "); out_num(gp(fd, P_OBJS) as u64, false);
            out(b" KiB "); out_num(gp(fd, P_KIB) as u64, false); out(b" tmpfs ffree "); out_num(tmp_ffree(), false);
            out(b" MemFree "); out_num(mem_free_kib(), false); out(b"\n");
        }
    }
    if !bp.is_null() { munmap(bp as *mut c_void, 4096); }
    let _ = gem_close(fd, batch);
    settle(fd);
    let b1 = base(fd);
    out(b"    churn: "); out_num(done as u64, false); out(b" iterations; objs "); out_num(b0.objs as u64, false);
    out(b" -> "); out_num(b1.objs as u64, false); out(b" (peak "); out_num(max_objs as u64, false);
    out(b"), KiB "); out_num(b0.kib as u64, false); out(b" -> "); out_num(b1.kib as u64, false);
    out(b", VA KiB "); out_num(b0.va as u64, false); out(b" -> "); out_num(b1.va as u64, false);
    out(b", tmpfs ffree "); out_num(b0.ffree, false); out(b" -> "); out_num(b1.ffree, false);
    out(b", MemFree KiB "); out_num(b0.free_kib, false); out(b" -> "); out_num(b1.free_kib, false); out(b"\n");
    if bad.iter().any(|&e| e != 0) {
        out(b"    churn errors create/map/export/dmabuf/import/xfer/dedup/exec/memfd/close:");
        for e in bad { out(b" "); out_num(e as u64, false); }
        out(b"\n");
    }
    report(b"churn_ops_all_succeed", done == iters && bad.iter().all(|&e| e == 0));
    report(b"churn_dmabuf_reexport_is_same_file", bad[DEDUP] == 0);
    report(b"churn_objects_back_to_baseline", b1.objs == b0.objs && b1.kib == b0.kib && max_objs <= b0.objs + 3);
    report(b"churn_va_and_vms_back_to_baseline", b1.va == b0.va && b1.vms == b0.vms);
    let orphans = tmp_orphans(fd);
    note(b"tmpfs orphans", orphans as u64);
    report(b"churn_tmpfs_no_orphaned_slots", orphans == 0);
    if quiet(fd) {
        report(b"churn_tmpfs_slots_back_to_baseline", b1.ffree == b0.ffree);
        // RAM: the churn allocated and freed GiBs; anything that sticks per
        // iteration shows up as MiBs here. 32 MiB of slack for kernel heap
        // and page-table growth that is not per-iteration.
        let drift = b0.free_kib.saturating_sub(b1.free_kib);
        report(b"churn_free_ram_back_to_baseline", b0.free_kib > 0 && drift < 32 << 10);
    } else {
        out(b"    (other clients on the device: global tmpfs/MemFree baselines not asserted; opens = ");
        out_num(gp(fd, P_OPENS) as u64, false);
        out(b")\n");
    }

    // ── capacity: more live dma-bufs + memfds than the old 512-slot pool ──
    pool_capacity(fd);
    if sv[0] >= 0 { close(sv[0]); close(sv[1]); }
    if cfd >= 0 { close(cfd); }
}

/// A child holds 400 memfds while this process holds 400 dma-bufs of 400
/// objects: 800 live tmpfs inodes plus whatever the system already has. The
/// old global pool (512) failed here with ENOSPC — what Firefox saw as
/// NS_ERROR_OUT_OF_MEMORY. Everything must come back afterwards.
unsafe fn pool_capacity(fd: c_int) {
    const N: usize = 400;
    let f0 = tmp_ffree();
    let mut go = [-1i32; 2];
    let mut ready = [-1i32; 2];
    if pipe(go.as_mut_ptr()) != 0 || pipe(ready.as_mut_ptr()) != 0 { report(b"tmpfs_pool_holds_800", false); return; }
    let child = fork();
    if child == 0 {
        let mut fds = [-1i32; N];
        for f in fds.iter_mut() { *f = syscall(SYS_MEMFD_CREATE, b"hold\0".as_ptr(), 1u64) as c_int; }
        let ok = [if fds.iter().all(|&f| f >= 0) { 1u8 } else { 0u8 }];
        write(ready[1], ok.as_ptr() as *const c_void, 1);
        let mut b = [0u8; 1];
        read(go[0], b.as_mut_ptr() as *mut c_void, 1);
        for f in fds { if f >= 0 { close(f); } }
        _exit(0);
    }
    let mut ok = [0u8; 1];
    let child_ok = child > 0 && read(ready[0], ok.as_mut_ptr() as *mut c_void, 1) == 1 && ok[0] == 1;
    let mut hs = [0u32; N];
    let mut ds = [-1i32; N];
    let mut exported = 0usize;
    for i in 0..N {
        hs[i] = gem_create(fd, 4096);
        if hs[i] == 0 { break; }
        ds[i] = export(fd, hs[i]);
        if ds[i] < 0 { break; }
        exported += 1;
    }
    let peak_used = f0.saturating_sub(tmp_ffree());
    out(b"    pool: child memfds "); out(if child_ok { b"400 ok" } else { b"FAILED" });
    out(b", dma-bufs exported "); out_num(exported as u64, false);
    out(b", tmpfs slots in use by this test "); out_num(peak_used, false); out(b"\n");
    for i in 0..N {
        if ds[i] >= 0 { close(ds[i]); }
        if hs[i] != 0 { let _ = gem_close(fd, hs[i]); }
    }
    let b = [1u8];
    write(go[1], b.as_ptr() as *const c_void, 1);
    if child > 0 { let mut st = 0; waitpid(child, &mut st, 0); }
    for f in [go[0], go[1], ready[0], ready[1]] { close(f); }
    report(b"tmpfs_pool_holds_800", child_ok && exported == N);
    report(b"tmpfs_pool_no_orphans_after_hold", tmp_orphans(fd) == 0);
    if quiet(fd) { report(b"tmpfs_pool_back_after_hold", tmp_ffree() == f0); }
}

#[panic_handler]
fn panic(_: &core::panic::PanicInfo) -> ! {
    out(b"i915test: PANIC\n");
    loop {}
}
