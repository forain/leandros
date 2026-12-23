//! v3dcputest: the V3D CPU-job types that a normal client rarely reaches (Pi 5, DRM_IOCTL_V3D_SUBMIT_CPU).
//!
//! Raw ioctls on /dev/dri/renderD128, no Vulkan. /bin/vkquery covers the timestamp jobs through v3dv; here:
//!   TIMESTAMP      query 0 gets a time, query 1 gets 0, both syncobjs become available
//!   PERF_COPY      availability word behind the counters, counters untouched (no perfmon exists)
//!   PERF_RESET     the syncobjs lose their fence
//!   INDIRECT_ZERO  a workgroup count of 0: nothing dispatched, no uniform written, out-sync signalled
//!   INDIRECT_REWRITE  the counts from the buffer reach the uniforms and the CSD configuration. No shader
//!                  runs: the embedded job has zero counts (nothing to do, always accepted) and a shader address in no
//!                  listed BO, so EINVAL can only come from counts that were rewritten. Skipped with --no-rewrite,
//!                  which is needed when the kernel was booted with v3d.csdcheck=0 (it would dispatch the job).
//!   REJECT         offsets outside a BO, a CSD without BOs, a wrong BO count: EINVAL
//!
//! Prints "V3DCPU_<name>: PASS|FAIL|SKIP"; exit code = failures.
#![no_std]
#![no_main]
#![feature(c_variadic)]
#![allow(non_camel_case_types)]

#[path = "../../muslrt/rt.rs"]
mod rt;

use core::ffi::c_void;

type c_int = i32;
type c_ulong = u64;

const IOCTL_V3D_CREATE_BO: c_ulong = 0xC010_6442;
const IOCTL_V3D_MMAP_BO: c_ulong = 0xC010_6443;
const IOCTL_V3D_GET_PARAM: c_ulong = 0xC010_6444;
const IOCTL_V3D_SUBMIT_CPU: c_ulong = 0x4018_644B;
const IOCTL_SYNCOBJ_CREATE: c_ulong = 0xC008_64BF;
const IOCTL_SYNCOBJ_WAIT: c_ulong = 0xC020_64C3;

const PARAM_SUPPORTS_CPU_QUEUE: u32 = 12;
const SUBMIT_EXTENSION: u32 = 2;
const EXT_MULTI_SYNC: u32 = 1;
const EXT_INDIRECT_CSD: u32 = 2;
const EXT_TIMESTAMP_QUERY: u32 = 3;
const EXT_RESET_PERFORMANCE_QUERY: u32 = 6;
const EXT_COPY_PERFORMANCE_QUERY: u32 = 7;
const QUEUE_CPU: u32 = 5;
const NO_REWRITE: u32 = u32::MAX;
const EINVAL: i32 = 22;
const ETIME: i32 = 62;
const BO_SIZE: usize = 4096;
const FILL: u32 = 0xA5A5_5A5A;

extern "C" {
    fn write(fd: c_int, buf: *const c_void, count: usize) -> isize;
    fn open(path: *const u8, oflag: c_int, ...) -> c_int;
    fn ioctl(fd: c_int, request: c_ulong, ...) -> c_int;
    fn mmap(addr: *mut c_void, len: usize, prot: c_int, flags: c_int, fd: c_int, offset: i64) -> *mut c_void;
    fn clock_gettime(clk_id: c_int, tp: *mut [i64; 2]) -> c_int;
    fn exit(status: c_int) -> !;
    fn __errno_location() -> *mut c_int;
}

#[repr(C)] #[derive(Default)] struct GetParam { param: u32, pad: u32, value: u64 }
#[repr(C)] #[derive(Default)] struct CreateBo { size: u32, flags: u32, handle: u32, offset: u32 }
#[repr(C)] #[derive(Default)] struct MmapBo { handle: u32, flags: u32, offset: u64 }
#[repr(C)] #[derive(Default)] struct SyncCreate { handle: u32, flags: u32 }
#[repr(C)] #[derive(Default)] struct SyncWait { handles: u64, timeout_ns: i64, count: u32, flags: u32, first: u32, pad: u32 }
#[repr(C)] #[derive(Default)] struct SubmitCpu { bo_handles: u64, bo_handle_count: u32, flags: u32, extensions: u64 }
#[repr(C)] #[derive(Default, Clone, Copy)] struct Ext { next: u64, id: u32, flags: u32 }
#[repr(C)] #[derive(Default, Clone, Copy)] struct Sem { handle: u32, flags: u32, point: u64, mbz: [u64; 2] }
#[repr(C)] #[derive(Default)]
struct MultiSync { base: Ext, in_syncs: u64, out_syncs: u64, in_count: u32, out_count: u32, wait_stage: u32, pad: u32 }
#[repr(C)] #[derive(Default, Clone, Copy)]
struct SubmitCsd {
    cfg: [u32; 7], coef: [u32; 4], pad0: u32, bo_handles: u64, bo_handle_count: u32, in_sync: u32,
    out_sync: u32, perfmon_id: u32, extensions: u64, flags: u32, pad1: u32,
}
#[repr(C)] #[derive(Default)]
struct IndirectCsd { base: Ext, submit: SubmitCsd, indirect: u32, offset: u32, wg_size: u32, wg_uniform_offsets: [u32; 3] }
#[repr(C)] #[derive(Default)]
struct TimestampQuery { base: Ext, offsets: u64, syncs: u64, count: u32, pad: u32 }
#[repr(C)] #[derive(Default)]
struct ResetPerf { base: Ext, syncs: u64, count: u32, nperfmons: u32, kperfmon_ids: u64 }
#[repr(C)] #[derive(Default)]
struct CopyPerf {
    base: Ext, do_64bit: u8, do_partial: u8, availability_bit: u8, pad: u8, offset: u32, stride: u32, nperfmons: u32,
    ncounters: u32, count: u32, syncs: u64, kperfmon_ids: u64,
}
const _: () = {
    use core::mem::size_of;
    assert!(size_of::<SubmitCpu>() == 24 && size_of::<MultiSync>() == 48 && size_of::<SubmitCsd>() == 88);
    assert!(size_of::<IndirectCsd>() == 128 && size_of::<TimestampQuery>() == 40);
    assert!(size_of::<ResetPerf>() == 40 && size_of::<CopyPerf>() == 56 && size_of::<Sem>() == 32);
};

struct Bo { handle: u32, map: *mut u8 }

unsafe fn say(s: &[u8]) { write(1, s.as_ptr() as *const c_void, s.len()); }
unsafe fn report(name: &[u8], ok: bool) -> i32 {
    say(b"V3DCPU_");
    say(name);
    say(if ok { b": PASS\n" } else { b": FAIL\n" });
    !ok as i32
}
/// 0 or -errno.
unsafe fn call<T>(fd: c_int, req: c_ulong, arg: *mut T) -> i32 { if ioctl(fd, req, arg) == 0 { 0 } else { -*__errno_location() } }

unsafe fn create_bo(fd: c_int) -> Option<Bo> {
    let mut c = CreateBo { size: BO_SIZE as u32, ..Default::default() };
    if call(fd, IOCTL_V3D_CREATE_BO, &mut c) != 0 { return None; }
    let mut m = MmapBo { handle: c.handle, ..Default::default() };
    if call(fd, IOCTL_V3D_MMAP_BO, &mut m) != 0 { return None; }
    let p = mmap(core::ptr::null_mut(), BO_SIZE, 3, 1, fd, m.offset as i64);
    if p as isize == -1 { return None; }
    Some(Bo { handle: c.handle, map: p as *mut u8 })
}
impl Bo {
    unsafe fn get(&self, i: usize) -> u32 { (self.map as *const u32).add(i).read_volatile() }
    unsafe fn put(&self, i: usize, v: u32) { (self.map as *mut u32).add(i).write_volatile(v) }
    unsafe fn fill(&self) { for i in 0..BO_SIZE / 4 { self.put(i, FILL); } }
}

unsafe fn syncobj(fd: c_int) -> u32 {
    let mut c = SyncCreate::default();
    if call(fd, IOCTL_SYNCOBJ_CREATE, &mut c) != 0 { 0 } else { c.handle }
}
/// Wait up to `ms` for the fence of `h`: 0, -ETIME, or -EINVAL when it has no fence.
unsafe fn wait(fd: c_int, h: u32, ms: i64) -> i32 {
    let mut ts = [0i64; 2];
    clock_gettime(1, &mut ts);
    let mut w = SyncWait { handles: &h as *const u32 as u64, count: 1, ..Default::default() };
    w.timeout_ns = ts[0] * 1_000_000_000 + ts[1] + ms * 1_000_000;
    call(fd, IOCTL_SYNCOBJ_WAIT, &mut w)
}
unsafe fn submit<T>(fd: c_int, bos: &[u32], ext: &T) -> i32 {
    let mut s = SubmitCpu {
        bo_handles: bos.as_ptr() as u64, bo_handle_count: bos.len() as u32, flags: SUBMIT_EXTENSION, extensions: ext as *const T as u64,
    };
    call(fd, IOCTL_V3D_SUBMIT_CPU, &mut s)
}

unsafe fn queries(fd: c_int, bo: &Bo) -> i32 {
    let mut fails = 0;
    let s = [syncobj(fd), syncobj(fd), syncobj(fd)];
    let syncs = s.as_ptr() as u64;

    bo.fill();
    let offsets = [16u32, 32];
    let mut t = TimestampQuery { offsets: offsets.as_ptr() as u64, syncs, count: 2, ..Default::default() };
    t.base.id = EXT_TIMESTAMP_QUERY;
    let r = submit(fd, &[bo.handle], &t);
    let q0 = bo.get(4) as u64 | (bo.get(5) as u64) << 32;
    let ok = r == 0 && q0 != 0 && q0 != (FILL as u64) << 32 | FILL as u64 && bo.get(8) == 0 && bo.get(9) == 0
        && bo.get(3) == FILL && bo.get(6) == FILL && wait(fd, s[0], 1000) == 0 && wait(fd, s[1], 1000) == 0;
    fails += report(b"TIMESTAMP", ok);

    // Queries 0 and 1 are available, query 2 (its syncobj never got a fence) is not.
    bo.fill();
    let id = 1u32;
    let ids = [&id as *const u32 as u64; 3];
    let mut c = CopyPerf {
        availability_bit: 1, offset: 8, stride: 32, nperfmons: 1, ncounters: 4, count: 3, syncs, kperfmon_ids: ids.as_ptr() as u64,
        ..Default::default()
    };
    c.base.id = EXT_COPY_PERFORMANCE_QUERY;
    let r = submit(fd, &[bo.handle], &c);
    let mut ok = r == 0;
    for q in 0..3 {
        let at = 2 + 8 * q;
        for k in 0..4 { ok &= bo.get(at + k) == FILL; }
        ok &= bo.get(at + 4) == (q < 2) as u32 && bo.get(at + 5) == FILL;
    }
    fails += report(b"PERF_COPY", ok);

    c.offset = BO_SIZE as u32 - 8;
    fails += report(b"PERF_COPY_REJECT", submit(fd, &[bo.handle], &c) == -EINVAL);

    let mut p = ResetPerf { syncs, count: 2, nperfmons: 1, kperfmon_ids: ids.as_ptr() as u64, ..Default::default() };
    p.base.id = EXT_RESET_PERFORMANCE_QUERY;
    let r = submit(fd, &[], &p);
    let gone = |e: i32| e == -EINVAL || e == -ETIME;
    fails += report(b"PERF_RESET", r == 0 && gone(wait(fd, s[0], 0)) && gone(wait(fd, s[1], 0)));
    fails
}

unsafe fn indirect(fd: c_int, counts: &Bo, uni: &Bo, rewrite: bool) -> i32 {
    let mut fails = 0;
    let listed = [uni.handle];
    let out = Sem { handle: syncobj(fd), ..Default::default() };
    let mut ms = MultiSync { out_syncs: &out as *const Sem as u64, out_count: 1, wait_stage: QUEUE_CPU, ..Default::default() };
    ms.base.id = EXT_MULTI_SYNC;
    let mut x = IndirectCsd { indirect: uni.handle, offset: 64, wg_size: 32, wg_uniform_offsets: [1, NO_REWRITE, 3], ..Default::default() };
    x.base.id = EXT_INDIRECT_CSD;
    x.base.next = &ms as *const MultiSync as u64;
    x.submit.bo_handles = listed.as_ptr() as u64;
    x.submit.bo_handle_count = 1;

    uni.fill();
    counts.fill();
    for (i, v) in [2u32, 0, 4].into_iter().enumerate() { counts.put(16 + i, v); }
    let r = submit(fd, &[counts.handle], &x);
    let ok = r == 0 && uni.get(1) == FILL && uni.get(3) == FILL && wait(fd, out.handle, 5000) == 0;
    fails += report(b"INDIRECT_ZERO", ok);

    // Refused before anything is dispatched.
    x.offset = BO_SIZE as u32 - 8;
    let mut ok = submit(fd, &[counts.handle], &x) == -EINVAL;
    x.offset = 64;
    ok &= submit(fd, &[counts.handle, uni.handle], &x) == -EINVAL;
    x.submit.bo_handle_count = 0;
    ok &= submit(fd, &[counts.handle], &x) == -EINVAL;
    x.submit.bo_handle_count = 1;
    counts.put(17, 3);
    x.wg_uniform_offsets = [1, BO_SIZE as u32 / 4, 3];
    ok &= submit(fd, &[counts.handle], &x) == -EINVAL && uni.get(1) == FILL;
    fails += report(b"INDIRECT_REJECT", ok);

    if !rewrite { say(b"V3DCPU_INDIRECT_REWRITE: SKIP\n"); return fails; }
    x.wg_uniform_offsets = [1, NO_REWRITE, 3];
    let r = submit(fd, &[counts.handle], &x);
    let ok = r == -EINVAL && uni.get(0) == FILL && uni.get(1) == 2 && uni.get(2) == FILL && uni.get(3) == 4;
    fails + report(b"INDIRECT_REWRITE", ok)
}

#[no_mangle]
pub unsafe extern "C" fn main(argc: i32, argv: *mut *mut u8, _envp: *mut *mut u8) -> i32 {
    let mut rewrite = true;
    for i in 1..argc.max(1) {
        let (a, want) = (*argv.add(i as usize) as *const u8, b"--no-rewrite\0");
        if (0..want.len()).all(|k| *a.add(k) == want[k]) { rewrite = false; }
    }
    let fd = open(b"/dev/dri/renderD128\0".as_ptr(), 2);
    let mut g = GetParam { param: PARAM_SUPPORTS_CPU_QUEUE, ..Default::default() };
    if fd < 0 || call(fd, IOCTL_V3D_GET_PARAM, &mut g) != 0 || g.value != 1 {
        say(b"V3DCPU (no V3D with a CPU queue): SKIP\n");
        return 0;
    }
    let (Some(a), Some(b)) = (create_bo(fd), create_bo(fd)) else { return report(b"SETUP", false) };
    let fails = queries(fd, &a) + indirect(fd, &a, &b, rewrite);
    say(if fails == 0 { b"v3dcputest: all passed\n" } else { b"v3dcputest: FAILED\n" });
    fails
}

#[panic_handler]
fn panic(_info: &core::panic::PanicInfo) -> ! {
    unsafe { exit(134); }
}
