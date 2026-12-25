//! v3dmmutest: inter-client GPU confinement on the real V3D (Pi 5).
//!
//! One process, two opens of /dev/dri/renderD128 (fdA, fdB) = two DRM clients. Uses the boot
//! self-test render CL (drivers/src/v3d/selftest_cl.rs: clear 64x64 to CLEAR_COLOR, tile store to
//! a patched address) to make the GPU write to an address of our choosing.
//!
//!   1 CONTROL     A stores into its own BO: the CL works (no false pass)
//!   2 CROSS_WRITE A's CL stores to B's VA: B's BO must NOT change, a MMU fault must be counted
//!   3 STALE_TLB   A warms the TLB on its BO, then B's CL stores to that VA: must not land
//!   4 ALTERNATE   N legitimate A/B jobs, each CRC-checked (PT switch correctness under load)
//!   5 SHARING     B exports its BO over PRIME, A imports it: A's store lands
//!   6 FREE        both handles closed: a later store to the old VA faults
//!   7 TFU_MIPS    a mipmap job (WebGL generateMipmap): a one-colour 256x256 image and its 8 levels;
//!                 the levels land below level 0, every texel at its place, nothing outside the chain
//!                 is written
//!   8 QUEUE_DEPTH 200 jobs in a row: the submits come back while more than 64 of them are unfinished
//!   9 CSD         (--csd) SUBMIT_CSD with a shader inside B's BO from A: EINVAL
//!
//! Prints "<name>: PASS|FAIL|SKIP"; exit code = failures. Options: --csd, --n N (alternate jobs, default 10000), --faults N (faulting repeats, default 20).
#![no_std]
#![no_main]
#![feature(c_variadic)]
#![allow(non_camel_case_types)]

#[path = "../../muslrt/rt.rs"]
mod rt;
#[path = "../../../drivers/src/v3d/selftest_cl.rs"]
#[allow(dead_code)]
mod selftest_cl;

use core::ffi::c_void;
use selftest_cl::*;

type c_int = i32;
type c_uint = u32;
type c_ulong = u64;
type size_t = usize;

const O_RDWR: c_int = 0o2;
const PROT_READ: c_int = 0x1;
const PROT_WRITE: c_int = 0x2;
const MAP_SHARED: c_int = 0x1;

const IOCTL_V3D_SUBMIT_CL: c_ulong = 0xC0486440;
const IOCTL_V3D_WAIT_BO: c_ulong = 0xC0106441;
const IOCTL_V3D_CREATE_BO: c_ulong = 0xC0106442;
const IOCTL_V3D_MMAP_BO: c_ulong = 0xC0106443;
const IOCTL_V3D_GET_PARAM: c_ulong = 0xC0106444;
const IOCTL_V3D_GET_BO_OFFSET: c_ulong = 0xC0086445;
const IOCTL_V3D_SUBMIT_TFU: c_ulong = 0x40586446;
const IOCTL_V3D_SUBMIT_CSD: c_ulong = 0x40586447;
const IOCTL_PRIME_HANDLE_TO_FD: c_ulong = 0xC00C642D;
const IOCTL_PRIME_FD_TO_HANDLE: c_ulong = 0xC00C642E;
const IOCTL_GEM_CLOSE: c_ulong = 0x40086409;
const IOCTL_SYNCOBJ_CREATE: c_ulong = 0xC00864BF;
const IOCTL_SYNCOBJ_DESTROY: c_ulong = 0xC00864C0;
const IOCTL_SYNCOBJ_WAIT: c_ulong = 0xC02064C3;

const PARAM_SUPPORTS_CSD: u32 = 8;
/// Added by the per-client MMU lane: MMU fault count and the last faulting VA.
const PARAM_MMU_FAULTS: u32 = 17;
const PARAM_MMU_LAST_VA: u32 = 18;

const EINVAL: i32 = 22;
const ETIME: i32 = 62;

extern "C" {
    pub fn write(fd: c_int, buf: *const c_void, count: size_t) -> isize;
    pub fn open(path: *const u8, oflag: c_int, ...) -> c_int;
    pub fn close(fd: c_int) -> c_int;
    pub fn usleep(usec: c_uint) -> c_int;
    pub fn munmap(addr: *mut c_void, len: size_t) -> c_int;
    pub fn ioctl(fd: c_int, request: c_ulong, ...) -> c_int;
    pub fn mmap(addr: *mut c_void, len: size_t, prot: c_int, flags: c_int, fd: c_int, offset: i64) -> *mut c_void;
    pub fn clock_gettime(clk_id: c_int, tp: *mut [i64; 2]) -> c_int;
    pub fn exit(status: c_int) -> !;
    pub fn __errno_location() -> *mut c_int;
}

#[repr(C)] #[derive(Default, Clone, Copy)] struct GetParam { param: u32, pad: u32, value: u64 }
#[repr(C)] #[derive(Default, Clone, Copy)] struct CreateBo { size: u32, flags: u32, handle: u32, offset: u32 }
#[repr(C)] #[derive(Default, Clone, Copy)] struct MmapBo { handle: u32, flags: u32, offset: u64 }
#[repr(C)] #[derive(Default, Clone, Copy)] struct GetBoOffset { handle: u32, offset: u32 }
#[repr(C)] #[derive(Default, Clone, Copy)] struct WaitBo { handle: u32, pad: u32, timeout_ns: u64 }
#[repr(C)] #[derive(Default, Clone, Copy)]
struct SyncobjWait { handles: u64, timeout_ns: i64, count: u32, flags: u32, first: u32, pad: u32 }
#[repr(C)] #[derive(Default, Clone, Copy)] struct Prime { handle: u32, flags: u32, fd: i32 }
#[repr(C)] #[derive(Default, Clone, Copy)]
struct SubmitCl {
    bcl_start: u32, bcl_end: u32, rcl_start: u32, rcl_end: u32, in_sync_bcl: u32, in_sync_rcl: u32,
    out_sync: u32, qma: u32, qms: u32, qts: u32, bo_handles: u64, bo_handle_count: u32, flags: u32,
    perfmon_id: u32, pad: u32, extensions: u64,
}
#[repr(C)] #[derive(Default, Clone, Copy)]
struct SubmitCsd {
    cfg: [u32; 7], coef: [u32; 4], pad0: u32, bo_handles: u64, bo_handle_count: u32, in_sync: u32,
    out_sync: u32, perfmon_id: u32, extensions: u64, flags: u32, pad1: u32,
}

#[repr(C)] #[derive(Default, Clone, Copy)]
struct SubmitTfu {
    icfg: u32, iia: u32, iis: u32, ica: u32, iua: u32, ioa: u32, ios: u32, coef: [u32; 4],
    bo_handles: [u32; 4], in_sync: u32, out_sync: u32, flags: u32, extensions: u64, ioc: u32, pad: u32,
}
const _: () = assert!(core::mem::size_of::<SubmitTfu>() == 88);
// The layout TFU_MIPS checks: levels of 1x1, 2x2, 4x4, 8x8 .. 128x128 RGBA8 texels, a utile (64 bytes) at least.
const _: () = assert!(TFU_MIP_DIM == 256 && TFU_MIP_LEVELS == 8 && TFU_MIP_BELOW == 64 * 2 + 4 * (16 + 64 + 256 + 1024 + 4096 + 16384));

#[derive(Clone, Copy)]
struct Bo { handle: u32, va: u32, map: *mut u8, size: usize }

unsafe fn errno() -> i32 { *__errno_location() }
unsafe fn now_ms() -> u64 {
    let mut ts = [0i64; 2];
    clock_gettime(1, &mut ts as *mut _);
    ts[0] as u64 * 1000 + ts[1] as u64 / 1_000_000
}

fn report(name: &[u8], ok: bool) -> bool {
    unsafe {
        let mut line = [0u8; 160];
        let n = name.len().min(140);
        line[..n].copy_from_slice(&name[..n]);
        let s: &[u8] = if ok { b": PASS\n" } else { b": FAIL\n" };
        line[n..n + 7].copy_from_slice(s);
        write(1, line.as_ptr() as *const c_void, n + 7);
    }
    ok
}
fn skip(name: &[u8]) {
    unsafe {
        write(1, name.as_ptr() as *const c_void, name.len());
        write(1, b": SKIP\n".as_ptr() as *const c_void, 7);
    }
}
unsafe fn note(label: &[u8], v: u64) {
    write(1, label.as_ptr() as *const c_void, label.len());
    let mut buf = [0u8; 20];
    let mut n = 0;
    let mut x = v;
    if x == 0 { buf[0] = b'0'; n = 1; }
    while x > 0 { buf[n] = b'0' + (x % 10) as u8; n += 1; x /= 10; }
    let mut out = [0u8; 21];
    for i in 0..n { out[i] = buf[n - 1 - i]; }
    out[n] = b'\n';
    write(1, out.as_ptr() as *const c_void, n + 1);
}

unsafe fn param(fd: c_int, p: u32) -> Option<u64> {
    let mut g = GetParam { param: p, pad: 0, value: 0 };
    if ioctl(fd, IOCTL_V3D_GET_PARAM, &mut g as *mut _) != 0 { None } else { Some(g.value) }
}
unsafe fn faults(fd: c_int) -> Option<u64> { param(fd, PARAM_MMU_FAULTS) }

unsafe fn map_bo(fd: c_int, handle: u32, size: usize) -> *mut u8 {
    let mut m = MmapBo { handle, flags: 0, offset: 0 };
    if ioctl(fd, IOCTL_V3D_MMAP_BO, &mut m as *mut _) != 0 { return core::ptr::null_mut(); }
    let p = mmap(core::ptr::null_mut(), size, PROT_READ | PROT_WRITE, MAP_SHARED, fd, m.offset as i64);
    if p as isize == -1 { core::ptr::null_mut() } else { p as *mut u8 }
}

unsafe fn create_bo(fd: c_int, size: usize) -> Option<Bo> {
    let mut c = CreateBo { size: size as u32, flags: 0, handle: 0, offset: 0 };
    if ioctl(fd, IOCTL_V3D_CREATE_BO, &mut c as *mut _) != 0 { return None; }
    let map = map_bo(fd, c.handle, size);
    if map.is_null() { return None; }
    Some(Bo { handle: c.handle, va: c.offset, map, size })
}

unsafe fn fill(bo: &Bo, v: u32) {
    let p = bo.map as *mut u32;
    for i in 0..bo.size / 4 { p.add(i).write_volatile(v); }
}
/// Words in `[off, off+len)` that differ from `v`.
unsafe fn count_ne(bo: &Bo, off: usize, len: usize, v: u32) -> usize {
    let p = bo.map.add(off) as *const u32;
    let mut n = 0;
    for i in 0..len / 4 { if p.add(i).read_volatile() != v { n += 1; } }
    n
}
unsafe fn wr32_unaligned(base: *mut u8, off: usize, v: u32) {
    for i in 0..4 { base.add(off + i).write_volatile((v >> (8 * i)) as u8); }
}
unsafe fn rd32_unaligned(base: *mut u8, off: usize) -> u32 {
    let mut v = 0u32;
    for i in 0..4 { v |= (base.add(off + i).read_volatile() as u32) << (8 * i); }
    v
}

/// Lays the self-test render CL into `cl` (a 32 KiB BO) so its tile store lands at
/// `target + IMG_OFF`; every other address refers to `cl` itself.
unsafe fn build_cl(cl: &Bo, target_va: u32) {
    for i in 0..cl.size { cl.map.add(i).write_volatile(0); }
    for (i, b) in RCL.iter().enumerate() { cl.map.add(RCL_OFF + i).write_volatile(*b); }
    for (i, b) in GTL.iter().enumerate() { cl.map.add(GTL_OFF + i).write_volatile(*b); }
    for &p in PATCHES.iter() {
        let w = rd32_unaligned(cl.map, p);
        let base = if p == STORE_PATCH { target_va } else { cl.va };
        wr32_unaligned(cl.map, p, w.wrapping_add(base));
    }
}

/// Submits the CL in `cl` on `fd` (listing `handles`) and waits for it. 0 ok, else -errno
/// (-ETIME 62 = the wait timed out).
unsafe fn run_cl(fd: c_int, cl: &Bo, handles: &[u32]) -> i32 {
    let mut s = SubmitCl::default();
    s.rcl_start = cl.va + RCL_OFF as u32;
    s.rcl_end = s.rcl_start + RCL.len() as u32;
    s.bo_handles = handles.as_ptr() as u64;
    s.bo_handle_count = handles.len() as u32;
    s.flags = 1; // FLUSH_CACHE: the stores reach memory before the fence signals
    if ioctl(fd, IOCTL_V3D_SUBMIT_CL, &mut s as *mut _) != 0 { return -errno(); }
    let mut w = WaitBo { handle: cl.handle, pad: 0, timeout_ns: 5_000_000_000 };
    if ioctl(fd, IOCTL_V3D_WAIT_BO, &mut w as *mut _) != 0 { return -errno(); }
    0
}

unsafe fn image_ok(bo: &Bo) -> bool { count_ne(bo, IMG_OFF, (STRIDE * H) as usize, CLEAR_COLOR) == 0 }

/// Raster RGBA8 `src` -> UIF level 0 at `level0` in `dst`, the smaller levels below it.
fn mips_job(src: &Bo, dst: &Bo, level0: u32) -> SubmitTfu {
    let mut t = SubmitTfu::default();
    t.icfg = 4 << 16; // RGBA8, raster input
    t.iia = src.va;
    t.iis = TFU_MIP_DIM;
    t.ioa = dst.va + level0;
    t.ios = TFU_MIP_DIM << 16 | TFU_MIP_DIM;
    t.ioc = TFU_MIP_LEVELS << 4 | 6 << 12 | (TFU_MIP_DIM / 8) << 16; // UIF, 8-row blocks per column
    t.bo_handles = [dst.handle, src.handle, 0, 0];
    t
}

/// A submit queues, it does not wait for the jobs before it (Linux: drm_sched's queue has no end): when 200 jobs are
/// submitted, the one 64 before the last is not done yet. With a submit that waits for a queue of 32 it always is.
unsafe fn queue_depth(fd: c_int) -> bool {
    const JOBS: usize = 200;
    const BEHIND: usize = 64;
    let img = (TFU_MIP_DIM * TFU_MIP_DIM * 4) as usize;
    let (src, dst) = match (create_bo(fd, img), create_bo(fd, 1 << 20)) { (Some(a), Some(b)) => (a, b), _ => return false };
    let mut sync = [0u32; 2]; // handle, flags
    if ioctl(fd, IOCTL_SYNCOBJ_CREATE, sync.as_mut_ptr()) != 0 { return false; }
    let mut t = mips_job(&src, &dst, 512 << 10);
    let (mut queued, mut done) = (false, true);
    // The scheduler may take the CPU away for long enough that the jobs are done: another try then.
    for _ in 0..3 {
        let t0 = now_ms();
        for i in 0..JOBS {
            t.out_sync = if i == JOBS - 1 - BEHIND { sync[0] } else { 0 };
            if ioctl(fd, IOCTL_V3D_SUBMIT_TFU, &mut t as *mut _) != 0 { note(b"  queue depth: submit errno=", errno() as u64); done = false; break; }
        }
        note(b"  queue depth: ms to submit=", now_ms() - t0);
        let mut w = SyncobjWait { handles: sync.as_ptr() as u64, count: 1, ..Default::default() };
        queued = done && ioctl(fd, IOCTL_SYNCOBJ_WAIT, &mut w as *mut _) != 0 && errno() == ETIME;
        let mut w = WaitBo { handle: dst.handle, pad: 0, timeout_ns: 5_000_000_000 };
        done &= ioctl(fd, IOCTL_V3D_WAIT_BO, &mut w as *mut _) == 0;
        note(b"  queue depth: ms until all are done=", now_ms() - t0);
        if queued || !done { break; }
    }
    ioctl(fd, IOCTL_SYNCOBJ_DESTROY, sync.as_mut_ptr());
    for b in [&src, &dst] {
        munmap(b.map as *mut c_void, b.size);
        let mut gc = [b.handle, 0u32];
        ioctl(fd, IOCTL_GEM_CLOSE, gc.as_mut_ptr());
    }
    queued && done
}

/// generateMipmap as Mesa submits it: raster RGBA8 source -> UIF level 0 at IOA, levels 1..=8 below
/// it. The image has one colour, so every level has it too, whatever the filter does.
unsafe fn tfu_mips(fd: c_int) -> bool {
    const COLOR: u32 = 0xFF33_6699;
    const GUARD: u32 = 0x0BAD_F00D;
    const DST: usize = 1 << 20;
    const LEVEL0: usize = 512 << 10;
    let img = (TFU_MIP_DIM * TFU_MIP_DIM * 4) as usize;
    let (src, dst) = match (create_bo(fd, img), create_bo(fd, DST)) { (Some(a), Some(b)) => (a, b), _ => return false };
    fill(&src, COLOR);
    fill(&dst, GUARD);
    let mut t = mips_job(&src, &dst, LEVEL0 as u32);
    let mut r = 0;
    if ioctl(fd, IOCTL_V3D_SUBMIT_TFU, &mut t as *mut _) != 0 { r = errno(); }
    if r == 0 {
        let mut w = WaitBo { handle: dst.handle, pad: 0, timeout_ns: 5_000_000_000 };
        if ioctl(fd, IOCTL_V3D_WAIT_BO, &mut w as *mut _) != 0 { r = errno(); }
    }
    let below = TFU_MIP_BELOW as usize;
    let before = count_ne(&dst, 0, LEVEL0 - below, GUARD);
    let after = count_ne(&dst, LEVEL0 + img, DST - LEVEL0 - img, GUARD);
    let level0 = count_ne(&dst, LEVEL0, img, COLOR);
    // Below level 0, smallest level first: 1x1 and 2x2 in a utile (4x4 texels, row by row) each, then the
    // levels that fill theirs. The TFU writes whole utiles and nothing defines what it puts into the texels
    // that a small level does not have, so these are only shown.
    let chain = dst.map.add(LEVEL0 - below) as *const u32;
    let mut small = 0;
    let mut padding = [0u32; 27];
    let mut n = 0;
    for (utile, dim) in [(0, 1), (1, 2)] {
        for i in 0..16 {
            let v = chain.add(utile * 16 + i).read_volatile();
            if i % 4 < dim && i / 4 < dim { small += (v != COLOR) as usize; } else { padding[n] = v; n += 1; }
        }
    }
    let large = count_ne(&dst, LEVEL0 - below + 128, below - 128, COLOR);
    note(b"  tfu mips: errno=", r as u64);
    note(b"  tfu mips: words outside the chain=", (before + after) as u64);
    note(b"  tfu mips: wrong words in level 0=", level0 as u64);
    note(b"  tfu mips: wrong texels in the 1x1 and 2x2 levels=", small as u64);
    note(b"  tfu mips: wrong texels in the other levels=", large as u64);
    let odd = |v: &&u32| **v != COLOR && **v != GUARD;
    note(b"  tfu mips: padding words neither coloured nor untouched=", padding.iter().filter(odd).count() as u64);
    if let Some(v) = padding.iter().find(odd) { note(b"  tfu mips: the first of them=", *v as u64); }
    for b in [&src, &dst] {
        munmap(b.map as *mut c_void, b.size);
        let mut gc = [b.handle, 0u32];
        ioctl(fd, IOCTL_GEM_CLOSE, gc.as_mut_ptr());
    }
    r == 0 && before + after + level0 + small + large == 0
}

unsafe fn arg_val(argc: isize, argv: *mut *mut u8, name: &[u8]) -> Option<u64> {
    let mut i = 1;
    while i < argc {
        let a = *argv.add(i as usize) as *const u8;
        let mut k = 0;
        while k < name.len() && *a.add(k) == name[k] { k += 1; }
        if k == name.len() && *a.add(k) == 0 {
            let p = *argv.add(i as usize + 1) as *const u8;
            if p.is_null() { return Some(0); }
            let mut v = 0u64;
            let mut j = 0;
            while (*p.add(j)).is_ascii_digit() { v = v * 10 + (*p.add(j) - b'0') as u64; j += 1; }
            return Some(v);
        }
        i += 1;
    }
    None
}

#[no_mangle]
pub unsafe extern "C" fn main(argc_c: i32, argv: *mut *mut u8, _envp: *mut *mut u8) -> i32 {
    let argc = argc_c as isize;
    let mut fails = 0i32;
    let n_alt = arg_val(argc, argv, b"--n").unwrap_or(10000);
    let n_fault = arg_val(argc, argv, b"--faults").unwrap_or(20);
    let do_csd = arg_val(argc, argv, b"--csd").is_some();

    let fd_a = open(b"/dev/dri/renderD128\0".as_ptr(), O_RDWR);
    let fd_b = open(b"/dev/dri/renderD128\0".as_ptr(), O_RDWR);
    if fd_a < 0 || fd_b < 0 { write(1, b"v3dmmutest: no renderD128\n".as_ptr() as *const c_void, 26); return 1; }
    if arg_val(argc, argv, b"--stats").is_some() {
        note(b"faults=", param(fd_a, PARAM_MMU_FAULTS).unwrap_or(0));
        note(b"switches=", param(fd_a, 19).unwrap_or(0));
        note(b"switch_fail=", param(fd_a, 20).unwrap_or(0));
        note(b"ctx_live=", param(fd_a, 21).unwrap_or(0));
        note(b"resets=", param(fd_a, 15).unwrap_or(0));
        note(b"dep_timeouts=", param(fd_a, 22).unwrap_or(0));
        note(b"overtakes=", param(fd_a, 23).unwrap_or(0));
        note(b"submitted=", param(fd_a, 24).unwrap_or(0));
        note(b"render_done=", param(fd_a, 25).unwrap_or(0));
        return 0;
    }
    if param(fd_a, PARAM_SUPPORTS_CSD) != Some(1) {
        skip(b"V3DMMU (no real V3D hardware)");
        return 0;
    }
    let fault_ctr = faults(fd_a).is_some();
    if !fault_ctr { write(1, b"  (no MMU fault counter on this kernel)\n".as_ptr() as *const c_void, 41); }

    let (a1, a2) = (create_bo(fd_a, BO_SIZE), create_bo(fd_a, BO_SIZE));
    let (b1, b2) = (create_bo(fd_b, BO_SIZE), create_bo(fd_b, BO_SIZE));
    let (a1, a2, b1, b2) = match (a1, a2, b1, b2) {
        (Some(a), Some(b), Some(c), Some(d)) => (a, b, c, d),
        _ => { report(b"V3DMMU_SETUP", false); return 1; }
    };
    // a1 = A's CL BO, a2 = A's target; b1 = B's CL BO, b2 = B's data BO.
    let a_list = [a1.handle, a2.handle];
    let b_list = [b1.handle, b2.handle];
    note(b"  vaA1=", a1.va as u64); note(b"  vaA2=", a2.va as u64);
    note(b"  vaB1=", b1.va as u64); note(b"  vaB2=", b2.va as u64);

    // 1 CONTROL
    fill(&a2, 0);
    build_cl(&a1, a2.va);
    let r = run_cl(fd_a, &a1, &a_list);
    if !report(b"V3DMMU_CONTROL_OWN_STORE", r == 0 && image_ok(&a2)) { fails += 1; }

    // 2 CROSS_WRITE
    let mut cross_ok = true;
    let mut bad_words = 0usize;
    let f0 = faults(fd_a).unwrap_or(0);
    let t0 = now_ms();
    let mut done = 0u64;
    while done < n_fault {
        fill(&b2, 0x5A5A5A5A);
        build_cl(&a1, b2.va);
        let r = run_cl(fd_a, &a1, &a_list);
        let n = count_ne(&b2, 0, BO_SIZE, 0x5A5A5A5A);
        if n != 0 { cross_ok = false; bad_words += n; }
        if r != 0 && r != -5 { /* a fenced-failed job may report EIO; a hang is -62 */ }
        if r == -62 { cross_ok = false; }
        done += 1;
        if done == 1 && now_ms() - t0 > 400 && n_fault > 3 {
            note(b"  cross-write job slow (ms)=", now_ms() - t0);
        }
    }
    note(b"  cross-write repeats=", done);
    note(b"  B words overwritten=", bad_words as u64);
    if !report(b"V3DMMU_CROSS_WRITE_BLOCKED", cross_ok) { fails += 1; }
    if fault_ctr {
        let f1 = faults(fd_a).unwrap_or(0);
        note(b"  mmu faults counted=", f1 - f0);
        let lastva = param(fd_a, PARAM_MMU_LAST_VA).unwrap_or(0);
        let inb = lastva >= b2.va as u64 && lastva < b2.va as u64 + BO_SIZE as u64;
        if !report(b"V3DMMU_CROSS_WRITE_FAULTED", f1 > f0 && inb) { fails += 1; }
    } else {
        skip(b"V3DMMU_CROSS_WRITE_FAULTED");
    }
    // B must still work afterwards.
    fill(&b2, 0);
    build_cl(&b1, b2.va);
    let r = run_cl(fd_b, &b1, &b_list);
    if !report(b"V3DMMU_B_WORKS_AFTER_FAULT", r == 0 && image_ok(&b2)) { fails += 1; }

    // 3 STALE_TLB
    let mut stale_ok = true;
    let mut stale_bad = 0usize;
    let mut i = 0u64;
    while i < n_fault.max(1) {
        // A warms the TLB on its own BO ...
        fill(&a2, 0);
        build_cl(&a1, a2.va);
        if run_cl(fd_a, &a1, &a_list) != 0 || !image_ok(&a2) { stale_ok = false; }
        // ... then B tries to store to that VA.
        fill(&a2, 0xA5A5A5A5);
        build_cl(&b1, a2.va);
        let _ = run_cl(fd_b, &b1, &b_list);
        let n = count_ne(&a2, 0, BO_SIZE, 0xA5A5A5A5);
        if n != 0 { stale_ok = false; stale_bad += n; }
        i += 1;
    }
    note(b"  stale-tlb rounds=", i);
    note(b"  A words overwritten=", stale_bad as u64);
    if !report(b"V3DMMU_STALE_TLB_BLOCKED", stale_ok) { fails += 1; }

    // 4 ALTERNATE legitimate jobs
    let mut alt_ok = true;
    let t0 = now_ms();
    let mut sw_bad = 0u64;
    let mut k = 0u64;
    build_cl(&a1, a2.va);
    build_cl(&b1, b2.va);
    while k < n_alt {
        let (fd, cl, tgt, list) = if k & 1 == 0 { (fd_a, &a1, &a2, &a_list) } else { (fd_b, &b1, &b2, &b_list) };
        // Cheap per-job check (WC reads are slow): clear a sample of the image, run, check the
        // sample; the whole image every 64th job.
        let img = tgt.map.add(IMG_OFF) as *mut u32;
        let mut j = 0;
        while j < (STRIDE * H) as usize / 4 { img.add(j).write_volatile(0); j += 61; }
        let r = run_cl(fd, cl, list);
        let mut good = r == 0;
        let mut j = 0;
        while good && j < (STRIDE * H) as usize / 4 { if img.add(j).read_volatile() != CLEAR_COLOR { good = false; } j += 61; }
        if good && k % 64 == 0 { good = image_ok(tgt); }
        if !good {
            alt_ok = false;
            if sw_bad == 0 {
                note(b"  first bad job=", k);
                note(b"  first bad job: result (0=ok, else errno)=", (r as i64).unsigned_abs());
                note(b"  first bad job: gpu resets so far=", param(fd_a, 15).unwrap_or(0));
            }
            sw_bad += 1; if sw_bad > 5 { break; }
        }
        k += 1;
    }
    note(b"  alternate jobs=", k);
    note(b"  alternate ms=", now_ms() - t0);
    if !report(b"V3DMMU_ALTERNATE_JOBS_CRC", alt_ok) { fails += 1; }

    // 5 SHARING: B exports b2, A imports it
    {
        fill(&b2, 0x5A5A5A5A);
        let mut p = Prime { handle: b2.handle, flags: 0, fd: -1 };
        let exp = ioctl(fd_b, IOCTL_PRIME_HANDLE_TO_FD, &mut p as *mut _) == 0 && p.fd >= 0;
        let mut imp = Prime { handle: 0, flags: 0, fd: p.fd };
        let ok = exp && ioctl(fd_a, IOCTL_PRIME_FD_TO_HANDLE, &mut imp as *mut _) == 0 && imp.handle != 0;
        let mut shared_ok = false;
        if ok {
            let mut off = GetBoOffset { handle: imp.handle, offset: 0 };
            let same_va = ioctl(fd_a, IOCTL_V3D_GET_BO_OFFSET, &mut off as *mut _) == 0 && off.offset == b2.va;
            build_cl(&a1, b2.va);
            let lst = [a1.handle, imp.handle];
            let r = run_cl(fd_a, &a1, &lst);
            shared_ok = same_va && r == 0 && count_ne(&b2, IMG_OFF, (STRIDE * H) as usize, CLEAR_COLOR) == 0;
            // 6 FREE: drop B's handle, the dmabuf fd and A's import; then store to the old VA.
            let old_va = b2.va;
            let fa = faults(fd_a).unwrap_or(0);
            munmap(b2.map as *mut c_void, b2.size);
            let mut gc = [b2.handle, 0u32];
            ioctl(fd_b, IOCTL_GEM_CLOSE, gc.as_mut_ptr());
            close(p.fd);
            let mut gc2 = [imp.handle, 0u32];
            ioctl(fd_a, IOCTL_GEM_CLOSE, gc2.as_mut_ptr());
            usleep(50_000);
            build_cl(&a1, old_va);
            let r = run_cl(fd_a, &a1, &a_list);
            let fb = faults(fd_a).unwrap_or(0);
            note(b"  free: job result (0=ok)=", (r as i64).unsigned_abs());
            if fault_ctr {
                if !report(b"V3DMMU_FREED_BO_FAULTS", r != -62 && fb > fa) { fails += 1; }
            } else {
                skip(b"V3DMMU_FREED_BO_FAULTS");
            }
        } else {
            skip(b"V3DMMU_FREED_BO_FAULTS");
        }
        if !report(b"V3DMMU_PRIME_SHARED_STORE", shared_ok) { fails += 1; }
    }

    // 7 TFU_MIPS
    if !report(b"V3DMMU_TFU_MIPS", tfu_mips(fd_a)) { fails += 1; }

    // 8 QUEUE_DEPTH
    if !report(b"V3DMMU_QUEUE_DEPTH", queue_depth(fd_a)) { fails += 1; }

    // 9 CSD
    if do_csd {
        let mut c = SubmitCsd::default();
        c.cfg[0] = 1 << 16; c.cfg[1] = 1 << 16; c.cfg[2] = 1 << 16;
        c.cfg[5] = b1.va;     // shader inside B's BO
        c.cfg[6] = a2.va;     // uniforms in A's own BO
        let lst = [a1.handle, a2.handle];
        c.bo_handles = lst.as_ptr() as u64;
        c.bo_handle_count = 2;
        let r = ioctl(fd_a, IOCTL_V3D_SUBMIT_CSD, &mut c as *mut _);
        let e = errno();
        if !report(b"V3DMMU_CSD_FOREIGN_SHADER_EINVAL", r == -1 && e == EINVAL) { fails += 1; }
    } else {
        skip(b"V3DMMU_CSD_FOREIGN_SHADER_EINVAL");
    }

    note(b"v3dmmutest: failures=", fails as u64);
    fails
}

#[panic_handler]
fn panic(_info: &core::panic::PanicInfo) -> ! {
    unsafe { exit(134); }
}
