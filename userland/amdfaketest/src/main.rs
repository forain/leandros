//! amdfaketest — the amdgpu UAPI fake backend (`amdgpu.fake=1`), end to end, the way
//! libdrm_amdgpu 2.4.134 / Mesa radeonsi drive it (this program is static and links no library, so the
//! ioctl sequence of `amdgpu_device_initialize`, `amdgpu_query_gpu_info`, `amdgpu_bo_alloc`,
//! `amdgpu_bo_cpu_map`, `amdgpu_bo_va_op`, `amdgpu_cs_ctx_create`, `amdgpu_cs_submit_raw2` and
//! `amdgpu_cs_query_fence_status` is replayed raw).
//!
//! Asserted: identity (VERSION amdgpu 3.x, sysfs 1002:164e), the INFO queries against the table
//! committed in drivers/src/amdgpu/table.rs, GEM create/mmap with CPU read-back, GEM_VA argument
//! checks, contexts, BO lists, an empty IB submitted with a syncobj output, WAIT_CS /
//! WAIT_FENCES / SYNCOBJ_WAIT on it, and the error answers for bad submissions. The soft CP
//! (drivers/src/amdgpu/softcp.rs) is checked by what it leaves in memory: a PM4 IB with
//! WRITE_DATA / COPY_DATA / WAIT_REG_MEM / RELEASE_MEM and a chained IB, an SDMA copy, fill and
//! fence, a hung wait that fails its fence, and FENCE_TO_HANDLE. A buffer is shared between two opens
//! with PRIME, and a VCN decode has its buffers checked.
//!
//! Prints "<name>: PASS/FAIL"; exit code = failures. `amdfaketest -v` adds detail.

#![no_std]
#![no_main]
#![feature(c_variadic)]
#![allow(non_camel_case_types, dead_code)]

#[path = "../../muslrt/rt.rs"]
mod rt;
#[allow(unused_imports)]
use rt::syscall;

// The same files the kernel runs (and the host tests check against amdgpu_drm.h).
#[path = "../../../drivers/src/amdgpu/abi.rs"]
mod abi;
#[path = "../../../drivers/src/amdgpu/table.rs"]
mod table;
#[path = "../../../drivers/src/amdgpu/softcp.rs"]
mod softcp;

use abi::*;
use core::ffi::c_void;

type c_int = i32;
type c_ulong = u64;

const O_RDWR: c_int = 0o2;
const PROT_READ: c_int = 1;
const PROT_WRITE: c_int = 2;
const MAP_SHARED: c_int = 1;
const ENOENT: i32 = 2;
const EINVAL: i32 = 22;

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
    pub fn kill(pid: c_int, sig: c_int) -> c_int;
    pub fn waitpid(pid: c_int, status: *mut c_int, options: c_int) -> c_int;
    pub fn usleep(us: u32) -> c_int;
    pub fn clock_gettime(clk: c_int, ts: *mut i64) -> c_int;
    pub fn _exit(code: c_int) -> !;
}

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
    let mut line = [0u8; 160];
    let n = name.len().min(140);
    line[..n].copy_from_slice(&name[..n]);
    let suf: &[u8] = if ok { b": PASS\n" } else { b": FAIL\n" };
    line[n..n + 7].copy_from_slice(suf);
    out(&line[..n + 7]);
    if !ok { unsafe { FAILS += 1; } }
}
fn errno() -> i32 { unsafe { *__errno_location() } }

fn io<T>(fd: c_int, req: u32, arg: &mut T) -> Result<(), i32> {
    let r = unsafe { ioctl(fd, req as c_ulong, arg as *mut T) };
    if r == 0 { Ok(()) } else { Err(errno()) }
}
/// Expect the ioctl to fail with exactly `want`.
fn fails_with<T>(fd: c_int, req: u32, arg: &mut T, want: i32) -> bool { io(fd, req, arg) == Err(want) }

const DRM_IOCTL_VERSION: u32 = 0xC040_6400;
const DRM_IOCTL_GEM_CLOSE: u32 = 0x4008_6409;
const DRM_IOCTL_PRIME_HANDLE_TO_FD: u32 = 0xC00C_642D;
const DRM_IOCTL_PRIME_FD_TO_HANDLE: u32 = 0xC00C_642E;
const DRM_IOCTL_SYNCOBJ_CREATE: u32 = 0xC008_64BF;
const DRM_IOCTL_SYNCOBJ_DESTROY: u32 = 0xC008_64C0;
const DRM_IOCTL_SYNCOBJ_WAIT: u32 = 0xC020_64C3;

const fn amd(dir: u32, nr: u32, size: usize) -> u32 { drm_ioc(dir, DRM_COMMAND_BASE + nr, size as u32) }
const RW: u32 = IOC_READ | IOC_WRITE;
const IOCTL_GEM_CREATE: u32 = amd(RW, NR_GEM_CREATE, GEM_CREATE_UNION_SIZE);
const IOCTL_GEM_MMAP: u32 = amd(RW, NR_GEM_MMAP, GEM_MMAP_UNION_SIZE);
const IOCTL_CTX: u32 = amd(RW, NR_CTX, CTX_UNION_SIZE);
const IOCTL_BO_LIST: u32 = amd(RW, NR_BO_LIST, BO_LIST_UNION_SIZE);
const IOCTL_CS: u32 = amd(RW, NR_CS, CS_UNION_SIZE);
const IOCTL_INFO: u32 = amd(IOC_WRITE, NR_INFO, core::mem::size_of::<Info>());
const IOCTL_GEM_WAIT_IDLE: u32 = amd(RW, NR_GEM_WAIT_IDLE, GEM_WAIT_IDLE_UNION_SIZE);
const IOCTL_GEM_VA: u32 = amd(IOC_WRITE, NR_GEM_VA, core::mem::size_of::<GemVa>());
const IOCTL_WAIT_CS: u32 = amd(RW, NR_WAIT_CS, WAIT_CS_UNION_SIZE);
const IOCTL_GEM_OP: u32 = amd(RW, NR_GEM_OP, core::mem::size_of::<GemOp>());
const IOCTL_GEM_METADATA: u32 = amd(RW, NR_GEM_METADATA, core::mem::size_of::<GemMetadata>());
const IOCTL_WAIT_FENCES: u32 = amd(RW, NR_WAIT_FENCES, WAIT_FENCES_UNION_SIZE);
const IOCTL_FENCE_TO_HANDLE: u32 = amd(RW, NR_FENCE_TO_HANDLE, FENCE_TO_HANDLE_UNION_SIZE);

/// `drmCommandWrite(DRM_AMDGPU_INFO)` with `query` and the 16 union bytes `u`.
fn info(fd: c_int, query: u32, u: [u32; 4], buf: *mut u8, len: usize) -> Result<(), i32> {
    let mut r = Info { return_pointer: buf as u64, return_size: len as u32, query, u };
    io(fd, IOCTL_INFO, &mut r)
}
fn info_t<T: Copy + Default>(fd: c_int, query: u32, u: [u32; 4]) -> Result<T, i32> {
    let mut v = T::default();
    info(fd, query, u, &mut v as *mut T as *mut u8, core::mem::size_of::<T>())?;
    Ok(v)
}

fn gem_create(fd: c_int, size: u64, domains: u64, flags: u64) -> Result<u32, i32> {
    let mut a = [size, 4096, domains, flags];
    io(fd, IOCTL_GEM_CREATE, &mut a)?;
    Ok(a[0] as u32)
}
fn va_op(fd: c_int, handle: u32, op: u32, va: u64, off: u64, size: u64, flags: u32) -> Result<(), i32> {
    let mut v = GemVa { handle, operation: op, flags, va_address: va, offset_in_bo: off, map_size: size, ..Default::default() };
    io(fd, IOCTL_GEM_VA, &mut v)
}

const RW_FLAGS: u32 = AMDGPU_VM_PAGE_READABLE | AMDGPU_VM_PAGE_WRITEABLE | AMDGPU_VM_PAGE_EXECUTABLE;

/// One CS with an IB (+ optional syncobj-out chunk). Returns the sequence number.
fn submit(fd: c_int, ctx: u32, list: u32, ib_va: u64, ib_bytes: u32, ip: u32, ring: u32, syncobj_out: u32) -> Result<u64, i32> {
    let ib = CsChunkIb { pad: 0, flags: 0, va_start: ib_va, ib_bytes, ip_type: ip, ip_instance: 0, ring };
    let sem = CsChunkSem { handle: syncobj_out };
    let mut chunks = [
        CsChunk { chunk_id: AMDGPU_CHUNK_ID_IB, length_dw: (core::mem::size_of::<CsChunkIb>() / 4) as u32, chunk_data: &ib as *const _ as u64 },
        CsChunk { chunk_id: AMDGPU_CHUNK_ID_SYNCOBJ_OUT, length_dw: 1, chunk_data: &sem as *const _ as u64 },
    ];
    let ptrs = [&mut chunks[0] as *mut CsChunk as u64, &mut chunks[1] as *mut CsChunk as u64];
    let n = if syncobj_out != 0 { 2 } else { 1 };
    let mut c = [0u64; 3];
    // struct drm_amdgpu_cs_in: ctx_id, bo_list_handle, num_chunks, flags, chunks
    c[0] = ctx as u64 | (list as u64) << 32;
    c[1] = n as u64;
    c[2] = ptrs.as_ptr() as u64;
    io(fd, IOCTL_CS, &mut c)?;
    Ok(c[0])
}

fn bytes_eq<T>(a: &T, b: &T) -> bool {
    let n = core::mem::size_of::<T>();
    unsafe { core::slice::from_raw_parts(a as *const T as *const u8, n) == core::slice::from_raw_parts(b as *const T as *const u8, n) }
}

fn read_file(path: &[u8], buf: &mut [u8]) -> usize {
    unsafe {
        let fd = open(path.as_ptr(), 0);
        if fd < 0 { return 0; }
        let n = read(fd, buf.as_mut_ptr() as *mut c_void, buf.len());
        close(fd);
        if n < 0 { 0 } else { n as usize }
    }
}

/// CLOCK_MONOTONIC in ms.
fn now_ms() -> u64 { let mut t = [0i64; 2]; unsafe { clock_gettime(1, t.as_mut_ptr()) }; t[0] as u64 * 1000 + t[1] as u64 / 1_000_000 }

/// `MemFree` of /proc/meminfo in KiB.
fn mem_free_kb() -> u64 {
    let mut b = [0u8; 4096];
    let n = read_file(b"/proc/meminfo\0", &mut b);
    let key = b"MemFree:";
    let Some(at) = b[..n].windows(key.len()).position(|w| w == key) else { return 0 };
    b[at + key.len()..n].iter().skip_while(|c| **c == b' ').take_while(|c| c.is_ascii_digit()).fold(0, |v, c| v * 10 + (c - b'0') as u64)
}

/// A signal during GEM_CREATE: the memory and the accounting are the same afterwards.
unsafe fn killed_in_gem_create(fd: c_int) {
    // As large as this machine can give in one piece.
    let mut size = 1u64 << 30;
    while size >= 64 << 20 {
        if let Ok(h) = gem_create(fd, size, AMDGPU_GEM_DOMAIN_GTT, 0) {
            let mut bc = [h, 0u32];
            let _ = io(fd, DRM_IOCTL_GEM_CLOSE, &mut bc);
            break;
        }
        size >>= 1;
    }
    report(b"gem_create_large", size >= 64 << 20);
    if size < 64 << 20 { return; }
    note(b"large bo MiB", size >> 20);
    let gtt = || info_t::<u64>(fd, AMDGPU_INFO_GTT_USAGE, [0; 4]).unwrap_or(0);
    let (free0, gtt0) = (mem_free_kb(), gtt());
    let mut ok = true;
    for ms in [0u32, 1, 2, 4, 8, 16, 32, 64] {
        let pid = fork();
        if pid == 0 {
            let f = open(b"/dev/dri/renderD128\0".as_ptr(), O_RDWR);
            loop {
                let Ok(h) = gem_create(f, size, AMDGPU_GEM_DOMAIN_GTT, 0) else { _exit(1) };
                let mut bc = [h, 0u32];
                let _ = io(f, DRM_IOCTL_GEM_CLOSE, &mut bc);
            }
        }
        if pid < 0 { ok = false; break; }
        usleep(5000 + ms * 1000);
        kill(pid, 9);
        let mut st = 0;
        ok &= waitpid(pid, &mut st, 0) == pid && st & 0x7f == 9;
    }
    report(b"gem_create_killed_by_signal", ok);
    // The last close may run a moment after the exit.
    let mut lost = 0;
    for _ in 0..50 {
        lost = free0.saturating_sub(mem_free_kb());
        if lost < size >> 11 && gtt() == gtt0 { break; }
        usleep(20_000);
    }
    note(b"KiB of difference after 8 rounds", lost);
    report(b"gem_create_killed_leaks_nothing", free0 != 0 && lost < size >> 11 && gtt() == gtt0);
}

unsafe fn gem_close(fd: c_int, h: u32) { let mut c = [h, 0u32]; let _ = io(fd, DRM_IOCTL_GEM_CLOSE, &mut c); }
/// The dma-buf of `handle` (O_RDWR | O_CLOEXEC), -1 on failure.
unsafe fn prime_export(fd: c_int, handle: u32) -> c_int { let mut p = [handle, 0x8_0002, u32::MAX]; if io(fd, DRM_IOCTL_PRIME_HANDLE_TO_FD, &mut p).is_ok() { p[2] as c_int } else { -1 } }
/// The handle `fd` gets for dma-buf `dfd`, 0 on failure.
unsafe fn prime_import(fd: c_int, dfd: c_int) -> u32 { let mut p = [0u32, 0, dfd as u32]; if io(fd, DRM_IOCTL_PRIME_FD_TO_HANDLE, &mut p).is_ok() { p[0] } else { 0 } }
/// CPU mapping of a GEM object through its render node; null on failure.
unsafe fn cpu_map(fd: c_int, handle: u32, len: usize) -> *mut u32 {
    let mut m = [handle as u64, 0u64];
    if io(fd, IOCTL_GEM_MMAP, &mut m).is_err() { return core::ptr::null_mut(); }
    let p = mmap(core::ptr::null_mut(), len, PROT_READ | PROT_WRITE, MAP_SHARED, fd, m[0] as i64) as *mut u32;
    if p as usize == usize::MAX { core::ptr::null_mut() } else { p }
}

/// One buffer in two opens of the render node, by dma-buf; and a VCN decode in the second one.
unsafe fn shared_buffer(a: c_int) {
    use softcp::*;
    const LEN: usize = 64 << 10;
    const VS: u64 = 0x4000_0000;
    const VI: u64 = 0x5000_0000;
    const VR: u64 = 0x6000_0000;
    let gtt = |fd: c_int| info_t::<u64>(fd, AMDGPU_INFO_GTT_USAGE, [0; 4]).unwrap_or(u64::MAX);
    let used = gtt(a);
    let b = open(b"/dev/dri/renderD128\0".as_ptr(), O_RDWR);
    let ha = gem_create(a, LEN as u64, AMDGPU_GEM_DOMAIN_GTT, 0).unwrap_or(0);
    let mut md: GemMetadata = core::mem::zeroed();
    md.handle = ha;
    md.op = AMDGPU_GEM_METADATA_OP_SET_METADATA;
    md.data.tiling_info = 0x1234_5678_9ABC;
    md.data.data_size_bytes = 8;
    md.data.data[0] = 0x77;
    md.data.data[1] = 0x88;
    let set = io(a, IOCTL_GEM_METADATA, &mut md).is_ok();
    let dfd = prime_export(a, ha);
    report(b"prime_export", b >= 0 && ha != 0 && dfd >= 0);
    if b < 0 || dfd < 0 { return; }
    report(b"prime_import_own_returns_same_handle", prime_import(a, dfd) == ha);
    let own = gem_create(b, LEN as u64, AMDGPU_GEM_DOMAIN_GTT, 0).unwrap_or(0); // the numbers of two opens are independent
    let hb = prime_import(b, dfd);
    report(b"prime_import_other_open", hb != 0 && hb != own && prime_import(b, dfd) == hb);
    let mut mg: GemMetadata = core::mem::zeroed();
    mg.handle = hb;
    mg.op = AMDGPU_GEM_METADATA_OP_GET_METADATA;
    report(b"prime_metadata_is_shared", set && io(b, IOCTL_GEM_METADATA, &mut mg).is_ok() && mg.data.tiling_info == 0x1234_5678_9ABC && mg.data.data_size_bytes == 8 && mg.data.data[1] == 0x88);
    // The second open writes with its GPU, the first one and the dma-buf see it.
    let mut cx = [AMDGPU_CTX_OP_ALLOC_CTX, 0, 0, 0];
    let ctx = if io(b, IOCTL_CTX, &mut cx).is_ok() { cx[0] } else { 0 };
    let ib = cpu_map(b, own, LEN);
    let pa = cpu_map(a, ha, LEN);
    let pd = mmap(core::ptr::null_mut(), LEN, PROT_READ | PROT_WRITE, MAP_SHARED, dfd, 0) as *mut u32;
    let ok = ctx != 0 && !ib.is_null() && !pa.is_null() && pd as usize != usize::MAX
        && va_op(b, own, AMDGPU_VA_OP_MAP, VI, 0, LEN as u64, RW_FLAGS).is_ok() && va_op(b, hb, AMDGPU_VA_OP_MAP, VS, 0, LEN as u64, RW_FLAGS).is_ok();
    report(b"prime_map_everywhere", ok);
    if !ok { return; }
    // Fill the first page of the shared buffer; the fence's error, 0 = done.
    let fill = |v: u32| -> i32 {
        for (i, x) in [sdma_hdr(SDMA_OP_CONST_FILL, 0, 0), VS as u32, 0, v, 4095].iter().enumerate() { ib.add(i).write_volatile(*x); }
        let Ok(s) = submit(b, ctx, 0, VI, 20, AMDGPU_HW_IP_DMA, 0, 0) else { return -1 };
        let mut w = WaitCsIn { handle: s, timeout: 1_000_000_000, ip_type: AMDGPU_HW_IP_DMA, ip_instance: 0, ring: 0, ctx_id: ctx };
        io(b, IOCTL_WAIT_CS, &mut w).err().unwrap_or(0)
    };
    report(b"prime_gpu_write_is_seen", fill(0xC0FF_EE01) == 0 && pa.add(1023).read_volatile() == 0xC0FF_EE01 && pd.read_volatile() == 0xC0FF_EE01 && pd.add(1024).read_volatile() == 0);
    // The exporter lets go: the buffer lives on for the importer.
    munmap(pa as *mut c_void, LEN);
    gem_close(a, ha);
    report(b"prime_survives_exporter_close", fill(0xC0FF_EE02) == 0 && pd.read_volatile() == 0xC0FF_EE02);
    // Without the importer's handle its GPU mapping is gone, the dma-buf still holds the object.
    gem_close(b, hb);
    report(b"prime_close_ends_the_gpu_mapping", fill(0xC0FF_EE03) == 14 && pd.read_volatile() == 0xC0FF_EE02 && gtt(a) == used + 2 * LEN as u64);
    let hc = prime_import(b, dfd);
    report(b"prime_import_again", hc != 0);
    gem_close(b, hc);
    munmap(pd as *mut c_void, LEN);
    close(dfd);
    report(b"prime_last_reference_frees", gtt(a) == used + LEN as u64);
    // An object that is always valid in one VM is not shared.
    let hv = gem_create(a, 4096, AMDGPU_GEM_DOMAIN_GTT, AMDGPU_GEM_CREATE_VM_ALWAYS_VALID).unwrap_or(0);
    let vfd = prime_export(a, hv);
    report(b"prime_export_vm_local_refused", hv != 0 && vfd < 0);
    if vfd >= 0 { close(vfd); }
    gem_close(a, hv);

    // A VCN decode: message at 0x1000, the other buffers behind it; the target is writable, read-only or missing.
    let ro = va_op(b, own, AMDGPU_VA_OP_MAP, VR, 0, 4096, AMDGPU_VM_PAGE_READABLE).is_ok();
    for (i, x) in [40u32, 40, 1, VCN_MSG_DECODE].iter().enumerate() { ib.add(0x400 + i).write_volatile(*x); }
    let decode = |target: u64| -> i32 {
        let mut n = 0;
        let mut put = |r: u32, v: u32| { ib.add(n).write_volatile(r); ib.add(n + 1).write_volatile(v); n += 2; };
        for (c, at) in [(VCN_CMD_MSG, VI + 0x1000), (VCN_CMD_BITSTREAM, VI + 0x2000), (VCN_CMD_TARGET, target), (VCN_CMD_FEEDBACK, VI + 0x3000)] {
            if at == 0 { continue; }
            put(VCN_REG_DATA0, at as u32);
            put(VCN_REG_DATA1, (at >> 32) as u32);
            put(VCN_REG_CMD, c << 1);
        }
        put(VCN_REG_ENGINE_CNTL, 1);
        while n % 16 != 0 { ib.add(n).write_volatile(VCN_NOP); n += 1; }
        let Ok(s) = submit(b, ctx, 0, VI, n as u32 * 4, AMDGPU_HW_IP_VCN_DEC, 0, 0) else { return -1 };
        let mut w = WaitCsIn { handle: s, timeout: 1_000_000_000, ip_type: AMDGPU_HW_IP_VCN_DEC, ip_instance: 0, ring: 0, ctx_id: ctx };
        io(b, IOCTL_WAIT_CS, &mut w).err().unwrap_or(0)
    };
    report(b"vcn_decode_done", decode(VI + 0x4000) == 0);
    report(b"vcn_decode_target_read_only_efault", ro && decode(VR) == 14);
    report(b"vcn_decode_target_unmapped_efault", decode(0x7000_0000) == 14);
    report(b"vcn_decode_without_target_einval", decode(0) == EINVAL);
    munmap(ib as *mut c_void, LEN);
    close(b);
    report(b"prime_close_open_frees", gtt(a) == used);
}

#[no_mangle]
pub unsafe extern "C" fn main(argc: i32, argv: *mut *mut u8, _envp: *mut *mut u8) -> i32 {
    for i in 1..argc.max(1) as usize {
        let a = *argv.add(i);
        if !a.is_null() && *a == b'-' && *a.add(1) == b'v' { VERBOSE = true; }
    }
    out(b"--- amdfaketest: amdgpu fake UAPI ---\n");
    let fd = open(b"/dev/dri/renderD128\0".as_ptr(), O_RDWR);
    report(b"open_render_node", fd >= 0);
    if fd < 0 { return 1; }

    // ── identity (amdgpu_device_initialize: drmGetVersion, drmGetDevice2) ────
    let mut name = [0u8; 32];
    let mut v = [0u64; 5];
    // struct drm_version: major, minor, patch (i32 x3), pad, name_len, name, date_len, date, desc_len, desc
    #[repr(C)] #[derive(Default)]
    struct DrmVersion { major: i32, minor: i32, patch: i32, _pad: i32, name_len: usize, name: u64, date_len: usize, date: u64, desc_len: usize, desc: u64 }
    let _ = &mut v;
    let mut ver = DrmVersion { name_len: name.len(), name: name.as_mut_ptr() as u64, ..Default::default() };
    let ok = io(fd, DRM_IOCTL_VERSION, &mut ver).is_ok() && &name[..ver.name_len.min(32)] == b"amdgpu";
    report(b"version_name_amdgpu", ok);
    if !ok { out(b"    (not an amdgpu node: boot with amdgpu.fake=1)\n"); return 1; }
    note(b"version", (ver.major as u64) << 16 | (ver.minor as u64) << 8 | ver.patch as u64);
    report(b"version_3_x", ver.major == 3 && ver.minor >= 49);
    let mut b = [0u8; 16];
    let n = read_file(b"/sys/class/drm/renderD128/device/vendor\0", &mut b);
    let mut c = [0u8; 16];
    let m = read_file(b"/sys/class/drm/renderD128/device/device\0", &mut c);
    report(b"sysfs_pci_id_1002_164e", &b[..n] == b"0x1002\n" && &c[..m] == b"0x164e\n");

    // ── AMDGPU_INFO (amdgpu_query_gpu_info_init and what Mesa ac_query_gpu_info asks) ─
    report(b"info_accel_working", info_t::<u32>(fd, AMDGPU_INFO_ACCEL_WORKING, [0; 4]) == Ok(1));
    let di = info_t::<DevInfo>(fd, AMDGPU_INFO_DEV_INFO, [0; 4]);
    report(b"info_dev_info_matches_table", di.as_ref().map_or(false, |d| bytes_eq(d, &table::DEV_INFO)));
    // A smaller buffer is truncated, not refused (libdrm 2.4.x asks with its own sizeof).
    let mut small = [0u8; 40];
    report(b"info_dev_info_truncates", info(fd, AMDGPU_INFO_DEV_INFO, [0; 4], small.as_mut_ptr(), 40).is_ok() && small[..4] == 0x164eu32.to_ne_bytes());
    report(b"info_vram_gtt", info_t::<VramGtt>(fd, AMDGPU_INFO_VRAM_GTT, [0; 4]).map_or(false, |v| v.vram_size == table::VRAM_GTT.vram_size && v.gtt_size == table::VRAM_GTT.gtt_size));
    let mem = info_t::<MemoryInfo>(fd, AMDGPU_INFO_MEMORY, [0; 4]);
    report(b"info_memory", mem.map_or(false, |m| m.vram.total_heap_size == table::MEM_VRAM_TOTAL && m.gtt.usable_heap_size == table::MEM_GTT_USABLE));
    let mut allok = true;
    for t in 0..AMDGPU_HW_IP_NUM {
        let cnt = info_t::<u32>(fd, AMDGPU_INFO_HW_IP_COUNT, [t, 0, 0, 0]);
        let hw = info_t::<HwIp>(fd, AMDGPU_INFO_HW_IP_INFO, [t, 0, 0, 0]);
        let want = table::HW_IP_COUNT[t as usize];
        allok &= if want < 0 { cnt == Err(EINVAL) } else { cnt == Ok(want as u32) };
        allok &= hw.map_or(false, |h| h.available_rings == table::HW_IP_INFO[t as usize].available_rings);
    }
    report(b"info_hw_ip_count_info", allok);
    let fw = |t: u32| info_t::<Firmware>(fd, AMDGPU_INFO_FW_VERSION, [t, 0, 0, 0]);
    report(b"info_fw_version", fw(4).map_or(false, |f| f.ver == 0xe && f.feature == 38) && fw(10).map_or(false, |f| f.ver == 0x544fdd) && fw(0x77).is_err());
    let mmr = |off: u32| info_t::<u32>(fd, AMDGPU_INFO_READ_MMR_REG, [off, 1, 0xffff_ffff, 0]);
    report(b"info_read_mmr_gb_addr_config", mmr(0x263e) == Ok(0x42) && mmr(0x1234) == Err(EINVAL));
    let vc = info_t::<VideoCaps>(fd, AMDGPU_INFO_VIDEO_CAPS, [0, 0, 0, 0]);
    report(b"info_video_caps_decode", vc.map_or(false, |c| c.codec_info[3].valid == 1 && c.codec_info[4].valid == 1));
    let t0 = info_t::<u64>(fd, AMDGPU_INFO_TIMESTAMP, [0; 4]).unwrap_or(0);
    let t1 = info_t::<u64>(fd, AMDGPU_INFO_TIMESTAMP, [0; 4]).unwrap_or(0);
    report(b"info_timestamp_monotonic", t0 != 0 && t1 >= t0);
    report(b"info_unknown_query_einval", info_t::<u32>(fd, 0x7f, [0; 4]) == Err(EINVAL));

    killed_in_gem_create(fd);

    // ── contexts ─────────────────────────────────────────────────────────────
    let mut cx = [0u32; 4]; // drm_amdgpu_ctx_in: op, flags, ctx_id, priority
    cx[0] = AMDGPU_CTX_OP_ALLOC_CTX;
    let ctx_ok = io(fd, IOCTL_CTX, &mut cx).is_ok();
    let ctx = cx[0];
    report(b"ctx_alloc", ctx_ok && ctx != 0);
    let mut q = [AMDGPU_CTX_OP_QUERY_STATE2, 0, ctx, 0];
    report(b"ctx_query_state2_no_reset", io(fd, IOCTL_CTX, &mut q).is_ok() && q[0] == 0 && q[1] == 0);
    let mut badc = [AMDGPU_CTX_OP_QUERY_STATE2, 0, 999, 0];
    report(b"ctx_query_unknown_einval", fails_with(fd, IOCTL_CTX, &mut badc, EINVAL));

    // ── memory: GEM_CREATE (VRAM + GTT), GEM_MMAP, CPU access, GEM_VA ─────────
    let flags = AMDGPU_GEM_CREATE_CPU_ACCESS_REQUIRED;
    let vram = gem_create(fd, 1 << 20, AMDGPU_GEM_DOMAIN_VRAM, flags);
    let gtt = gem_create(fd, 64 << 10, AMDGPU_GEM_DOMAIN_GTT, 0);
    report(b"gem_create_vram_gtt", vram.is_ok() && gtt.is_ok());
    let (vram, gtt) = (vram.unwrap_or(0), gtt.unwrap_or(0));
    report(b"gem_create_bad_domain_einval", gem_create(fd, 4096, 0x80, 0) == Err(EINVAL) && gem_create(fd, 4096, AMDGPU_GEM_DOMAIN_GDS, 0) == Err(EINVAL));
    report(b"gem_create_zero_einval", gem_create(fd, 0, AMDGPU_GEM_DOMAIN_GTT, 0) == Err(EINVAL));
    let mem2 = info_t::<MemoryInfo>(fd, AMDGPU_INFO_MEMORY, [0; 4]).unwrap_or_default();
    report(b"memory_usage_accounts_vram_gtt", mem2.vram.heap_usage == 1 << 20 && mem2.gtt.heap_usage == 64 << 10);
    let mut mm = [vram as u64, 0u64];
    let mmok = io(fd, IOCTL_GEM_MMAP, &mut mm).is_ok();
    let p = if mmok { mmap(core::ptr::null_mut(), 1 << 20, PROT_READ | PROT_WRITE, MAP_SHARED, fd, mm[0] as i64) } else { core::ptr::null_mut() };
    let mapped = !p.is_null() && p as usize != usize::MAX;
    report(b"gem_mmap_cpu_map", mapped);
    if mapped {
        let w = p as *mut u32;
        let zero = w.read_volatile() == 0;
        for i in 0..1024 { w.add(i * 256).write_volatile(0xA5A5_0000 ^ i as u32); }
        let ok = zero && (0..1024).all(|i| w.add(i * 256).read_volatile() == 0xA5A5_0000 ^ i as u32);
        report(b"gem_cpu_write_readback", ok);
        munmap(p, 1 << 20);
    }
    let mut wi = [vram as u64, 0u64];
    report(b"gem_wait_idle", io(fd, IOCTL_GEM_WAIT_IDLE, &mut wi).is_ok() && wi[0] == 0);
    let mut cinfo = [0u64; 4];
    let mut gop = GemOp { handle: vram, op: AMDGPU_GEM_OP_GET_GEM_CREATE_INFO, value: cinfo.as_mut_ptr() as u64 };
    report(b"gem_op_get_create_info", io(fd, IOCTL_GEM_OP, &mut gop).is_ok() && cinfo[0] == 1 << 20 && cinfo[2] == AMDGPU_GEM_DOMAIN_VRAM);

    // GEM_VA (amdgpu_bo_va_op): map the VRAM BO at 1 GiB and the GTT BO at 2 GiB.
    const VA0: u64 = 0x4000_0000;
    const VA1: u64 = 0x8000_0000;
    report(b"gem_va_map", va_op(fd, vram, AMDGPU_VA_OP_MAP, VA0, 0, 1 << 20, RW_FLAGS).is_ok() && va_op(fd, gtt, AMDGPU_VA_OP_MAP, VA1, 0, 64 << 10, RW_FLAGS).is_ok());
    report(b"gem_va_overlap_einval", va_op(fd, gtt, AMDGPU_VA_OP_MAP, VA0 + 0x1000, 0, 4096, RW_FLAGS) == Err(EINVAL));
    report(b"gem_va_misaligned_einval", va_op(fd, gtt, AMDGPU_VA_OP_MAP, VA1 + 0x100000 + 1, 0, 4096, RW_FLAGS) == Err(EINVAL));
    report(b"gem_va_below_window_einval", va_op(fd, gtt, AMDGPU_VA_OP_MAP, 0x1000, 0, 4096, RW_FLAGS) == Err(EINVAL));
    report(b"gem_va_past_bo_einval", va_op(fd, gtt, AMDGPU_VA_OP_MAP, VA1 + 0x200000, 0, 128 << 10, RW_FLAGS) == Err(EINVAL));
    report(b"gem_va_bad_flags_einval", va_op(fd, gtt, AMDGPU_VA_OP_MAP, VA1 + 0x200000, 0, 4096, 1 << 20) == Err(EINVAL));
    report(b"gem_va_high_half_map", va_op(fd, gtt, AMDGPU_VA_OP_MAP, table::DEV_INFO.high_va_offset + 0x10000, 0, 4096, RW_FLAGS).is_ok());
    report(b"gem_va_unmap_unmap", va_op(fd, gtt, AMDGPU_VA_OP_UNMAP, table::DEV_INFO.high_va_offset + 0x10000, 0, 4096, 0).is_ok()
        && va_op(fd, gtt, AMDGPU_VA_OP_UNMAP, table::DEV_INFO.high_va_offset + 0x10000, 0, 4096, 0) == Err(ENOENT));

    // ── BO list (amdgpu_bo_list_create_raw) ──────────────────────────────────
    let entries = [BoListEntry { bo_handle: vram, bo_priority: 0 }, BoListEntry { bo_handle: gtt, bo_priority: 0 }];
    let mut bl = BoListIn { operation: AMDGPU_BO_LIST_OP_CREATE, list_handle: 0, bo_number: 2, bo_info_size: 8, bo_info_ptr: entries.as_ptr() as u64 };
    let blok = io(fd, IOCTL_BO_LIST, &mut bl).is_ok();
    // out.list_handle overwrites the first u32 of the in struct (the operation field).
    let list = bl.operation;
    report(b"bo_list_create", blok && list != 0);
    let bad = [BoListEntry { bo_handle: 777, bo_priority: 0 }];
    let mut bl2 = BoListIn { operation: AMDGPU_BO_LIST_OP_CREATE, list_handle: 0, bo_number: 1, bo_info_size: 8, bo_info_ptr: bad.as_ptr() as u64 };
    report(b"bo_list_bad_handle_enoent", fails_with(fd, IOCTL_BO_LIST, &mut bl2, ENOENT));

    // ── command submission: an empty IB, a syncobj output, the fence waits ────
    let ib = gtt; // the IB lives in the GTT BO mapped at VA1: map it CPU-side and keep it for the soft CP checks
    let mut ibmm = [ib as u64, 0u64];
    let ibp = if io(fd, IOCTL_GEM_MMAP, &mut ibmm).is_ok() { mmap(core::ptr::null_mut(), 64 << 10, PROT_READ | PROT_WRITE, MAP_SHARED, fd, ibmm[0] as i64) as *mut u32 } else { core::ptr::null_mut() };
    let ibok = !ibp.is_null() && ibp as usize != usize::MAX;
    // dword index of byte offset `o` in the BO
    let at = |o: usize| unsafe { ibp.add(o / 4) };
    if ibok {
        for i in 0..8 { unsafe { at(0).add(i).write_volatile(0xffff_1000) }; } // PACKET3 NOPs (header-only pad)
        // 0x1000: an SDMA IB of eight NOP dwords (zeros) for the DMA ring
    }
    let mut so = [0u32; 2];
    report(b"syncobj_create", io(fd, DRM_IOCTL_SYNCOBJ_CREATE, &mut so).is_ok() && so[0] != 0);
    let sync = so[0];
    let s1 = submit(fd, ctx, list, VA1, 32, AMDGPU_HW_IP_GFX, 0, sync);
    report(b"cs_gfx_empty_ib_seq1", s1 == Ok(1));
    let s2 = submit(fd, ctx, list, VA1, 32, AMDGPU_HW_IP_GFX, 0, 0);
    report(b"cs_gfx_second_seq2", s2 == Ok(2));
    report(b"cs_compute_and_dma", submit(fd, ctx, 0, VA1, 32, AMDGPU_HW_IP_COMPUTE, 0, 0) == Ok(1) && submit(fd, ctx, 0, VA1 + 0x1000, 32, AMDGPU_HW_IP_DMA, 0, 0) == Ok(1));
    // amdgpu_cs_query_fence_status -> DRM_AMDGPU_WAIT_CS
    let mut wc = WaitCsIn { handle: 2, timeout: 1_000_000_000, ip_type: AMDGPU_HW_IP_GFX, ip_instance: 0, ring: 0, ctx_id: ctx };
    report(b"wait_cs_signalled", io(fd, IOCTL_WAIT_CS, &mut wc).is_ok() && wc.handle == 0);
    let mut wc2 = WaitCsIn { handle: 99, timeout: 0, ip_type: AMDGPU_HW_IP_GFX, ip_instance: 0, ring: 0, ctx_id: ctx };
    report(b"wait_cs_future_seq_einval", fails_with(fd, IOCTL_WAIT_CS, &mut wc2, EINVAL));
    let fences = [Fence { ctx_id: ctx, ip_type: AMDGPU_HW_IP_GFX, ip_instance: 0, ring: 0, seq_no: 1 }, Fence { ctx_id: ctx, ip_type: AMDGPU_HW_IP_GFX, ip_instance: 0, ring: 0, seq_no: 2 }];
    let mut wf = [fences.as_ptr() as u64, 2u64 | 1u64 << 32, 1_000_000_000u64];
    report(b"wait_fences_all_signalled", io(fd, IOCTL_WAIT_FENCES, &mut wf).is_ok() && wf[0] as u32 == 1);
    // The syncobj output carries the (signalled) fence: SYNCOBJ_WAIT returns at once.
    let h = [sync];
    let mut sw = [h.as_ptr() as u64, 0, 0, 0u64]; // handles, timeout_nsec, count|flags<<32, first_signaled|pad<<32
    sw[2] = 1;
    report(b"syncobj_out_signalled", io(fd, DRM_IOCTL_SYNCOBJ_WAIT, &mut sw).is_ok());

    // ── the soft CP: what a PM4 / SDMA IB leaves in memory ───────────────────
    if ibok {
        use softcp::{pkt3, sdma_hdr};
        let put = |o: usize, d: &[u32]| for (i, x) in d.iter().enumerate() { unsafe { at(o).add(i).write_volatile(*x) }; };
        // A PM4 IB padded with NOPs to the GFX ib_size_alignment (32 bytes); returns its byte size.
        let put_pm4 = |o: usize, d: &[u32]| -> u32 {
            put(o, d);
            let n = (d.len() + 7) & !7;
            for i in d.len()..n { unsafe { at(o).add(i).write_volatile(0xffff_1000) }; }
            (n * 4) as u32
        };
        let get = |o: usize| unsafe { at(o).read_volatile() };
        const DATA: usize = 0x2000; // result area, VA1 + DATA
        let da = |o: usize| (VA1 + (DATA + o) as u64) as u32; // low dword of a data address (VA1 < 4 GiB * 2: hi = 0)
        let (ib2, ib3) = (0x3800usize, 0x3C00usize);
        // PM4 IB 3 (the chain target): WRITE_DATA 0x33 -> DATA+8
        put(ib3, &[pkt3(0x37, 3), 5 << 8, da(8), 0, 0x33]);
        // PM4 IB 2: WRITE_DATA 0x22 -> DATA+4, CHAIN -> IB 3 (the write after it must never run)
        put(ib2, &[pkt3(0x37, 3), 5 << 8, da(4), 0, 0x22,
                   pkt3(0x3F, 2), (VA1 + ib3 as u64) as u32, 0, 5 | 1 << 20,
                   pkt3(0x37, 3), 5 << 8, da(12), 0, 0xBAD]);
        // PM4 IB 1: NOP pad, WRITE_DATA 0x11 -> DATA, COPY_DATA imm -> DATA+16, WAIT_REG_MEM (==0x11), call IB 2, RELEASE_MEM fence 0x1234 -> DATA+32
        let ib1 = [pkt3(0x10, 0x3FFF),
                   pkt3(0x37, 3), 5 << 8 | 1 << 20, da(0), 0, 0x11,
                   pkt3(0x40, 4), 5 | 5 << 8 | 1 << 20, 0xC0DE_0001, 0, da(16), 0,
                   pkt3(0x3C, 5), 3 | 1 << 4, da(0), 0, 0x11, !0, 4,
                   pkt3(0x3F, 2), (VA1 + ib2 as u64) as u32, 0, 9,
                   pkt3(0x49, 6), 0x14 | 5 << 8, 2 << 29, da(32), 0, 0x1234, 0xABCD, 0];
        let ib1_bytes = put_pm4(0x3000, &ib1);
        let sync2 = { let mut x = [0u32; 2]; if io(fd, DRM_IOCTL_SYNCOBJ_CREATE, &mut x).is_ok() { x[0] } else { 0 } };
        let s = submit(fd, ctx, list, VA1 + 0x3000, ib1_bytes, AMDGPU_HW_IP_GFX, 0, sync2);
        let mut w = WaitCsIn { handle: s.unwrap_or(0), timeout: 1_000_000_000, ip_type: AMDGPU_HW_IP_GFX, ip_instance: 0, ring: 0, ctx_id: ctx };
        report(b"softcp_pm4_cs_wait", s == Ok(3) && io(fd, IOCTL_WAIT_CS, &mut w).is_ok() && w.handle == 0);
        report(b"softcp_pm4_write_data_copy_data", get(DATA) == 0x11 && get(DATA + 16) == 0xC0DE_0001);
        report(b"softcp_pm4_chained_ib", get(DATA + 4) == 0x22 && get(DATA + 8) == 0x33 && get(DATA + 12) == 0);
        report(b"softcp_pm4_release_mem_fence64", get(DATA + 32) == 0x1234 && get(DATA + 36) == 0xABCD);
        let hs = [sync2];
        let mut sw2 = [hs.as_ptr() as u64, 0, 1u64, 0u64];
        report(b"softcp_syncobj_out_signalled", sync2 != 0 && io(fd, DRM_IOCTL_SYNCOBJ_WAIT, &mut sw2).is_ok());

        // SDMA: copy 61 bytes (odd size and destination), fill dwords, fence.
        for i in 0..16 { unsafe { (at(DATA + 0x100) as *mut u8).add(i).write_volatile(i as u8 ^ 0x5A) }; }
        let (src, dst, fl, fe) = (VA1 + (DATA + 0x100) as u64, VA1 + (DATA + 0x201) as u64, VA1 + (DATA + 0x300) as u64, VA1 + (DATA + 0x3F0) as u64);
        let sd = [sdma_hdr(1, 0, 0), 15, 0, src as u32, 0, dst as u32, 0,
                  sdma_hdr(11, 0, 0), fl as u32, 0, 0xA1B2_C3D4, 63,
                  sdma_hdr(0, 0, 1), 0,
                  5 | 3 << 16, fe as u32, 0, 0x5D3A,
                  6, 0];
        put(0x4000, &sd);
        let s = submit(fd, ctx, 0, VA1 + 0x4000, (sd.len() * 4) as u32, AMDGPU_HW_IP_DMA, 0, 0);
        let mut w = WaitCsIn { handle: s.unwrap_or(0), timeout: 1_000_000_000, ip_type: AMDGPU_HW_IP_DMA, ip_instance: 0, ring: 0, ctx_id: ctx };
        report(b"softcp_sdma_cs_wait", s == Ok(2) && io(fd, IOCTL_WAIT_CS, &mut w).is_ok());
        let copied = (0..16).all(|i| unsafe { (ibp as *const u8).add(DATA + 0x201 + i).read_volatile() } == i as u8 ^ 0x5A)
            && unsafe { (ibp as *const u8).add(DATA + 0x200).read_volatile() } == 0;
        report(b"softcp_sdma_copy_bytes", copied);
        report(b"softcp_sdma_fill_dwords", (0..16).all(|i| get(DATA + 0x300 + i * 4) == 0xA1B2_C3D4) && get(DATA + 0x340) == 0);
        report(b"softcp_sdma_fence", get(DATA + 0x3F0) == 0x5D3A);

        // A WAIT_REG_MEM that can never be satisfied hangs the submission: the fence carries -ETIME.
        let hang = [pkt3(0x3C, 5), 3 | 1 << 4, da(0x40), 0, 0x7777, !0, 4];
        let hang_bytes = put_pm4(0x5000, &hang);
        let s = submit(fd, ctx, 0, VA1 + 0x5000, hang_bytes, AMDGPU_HW_IP_GFX, 0, 0);
        let mut w = WaitCsIn { handle: s.unwrap_or(0), timeout: 1_000_000_000, ip_type: AMDGPU_HW_IP_GFX, ip_instance: 0, ring: 0, ctx_id: ctx };
        report(b"softcp_hung_wait_fence_etime", s == Ok(4) && fails_with(fd, IOCTL_WAIT_CS, &mut w, 62));
        // ... and a write through an unmapped address is a VM fault: -EFAULT.
        let flt = [pkt3(0x37, 3), 5 << 8, 0x1000_0000, 0, 1];
        let flt_bytes = put_pm4(0x5100, &flt);
        let s = submit(fd, ctx, 0, VA1 + 0x5100, flt_bytes, AMDGPU_HW_IP_GFX, 0, 0);
        let mut w = WaitCsIn { handle: s.unwrap_or(0), timeout: 1_000_000_000, ip_type: AMDGPU_HW_IP_GFX, ip_instance: 0, ring: 0, ctx_id: ctx };
        report(b"softcp_vm_fault_fence_efault", s == Ok(5) && fails_with(fd, IOCTL_WAIT_CS, &mut w, 14));
        // An SDMA job longer than the time limit ends after 10 s with -ETIME.
        const VA2: u64 = 0xC000_0000;
        let big = gem_create(fd, 8 << 20, AMDGPU_GEM_DOMAIN_GTT, 0).unwrap_or(0);
        let mut bm = [big as u64, 0u64];
        let bp = if big != 0 && va_op(fd, big, AMDGPU_VA_OP_MAP, VA2, 0, 8 << 20, RW_FLAGS).is_ok() && io(fd, IOCTL_GEM_MMAP, &mut bm).is_ok() {
            mmap(core::ptr::null_mut(), 8 << 20, PROT_READ | PROT_WRITE, MAP_SHARED, fd, bm[0] as i64) as *mut u32
        } else { core::ptr::null_mut() };
        let bok = !bp.is_null() && bp as usize != usize::MAX;
        report(b"softcp_big_bo", bok);
        if bok {
            const FILLS: usize = 200_000; // of 4 MiB each, 5 dwords per packet: less than 4 MiB of IB
            for i in 0..FILLS {
                for (k, v) in [11u32, (VA2 + (4 << 20)) as u32, 0, i as u32, 0x3F_FFFF].iter().enumerate() { bp.add(i * 5 + k).write_volatile(*v); }
            }
            let s = submit(fd, ctx, 0, VA2, (FILLS * 20) as u32, AMDGPU_HW_IP_DMA, 0, 0);
            let mut w = WaitCsIn { handle: s.unwrap_or(0), timeout: 1_000_000_000, ip_type: AMDGPU_HW_IP_DMA, ip_instance: 0, ring: 0, ctx_id: ctx };
            report(b"softcp_endless_fill_fence_etime", s == Ok(3) && fails_with(fd, IOCTL_WAIT_CS, &mut w, 62));
            // The same job from another process, a second one waiting behind it: a kill ends both at once.
            let (mut pids, mut stt) = ([0; 2], 0);
            let t0 = now_ms();
            for (i, p) in pids.iter_mut().enumerate() {
                *p = fork();
                // The children share the open file, and with it the context and the mapping.
                if *p == 0 { let _ = submit(fd, ctx, 0, VA2, (FILLS * 20) as u32, AMDGPU_HW_IP_DMA, 0, 0); _exit(0); }
                usleep(300_000 * (2 - i as u32));
            }
            let mut killed = pids[0] > 0 && pids[1] > 0;
            for &p in &[pids[1], pids[0]] {
                if p > 0 { kill(p, 9); killed &= waitpid(p, &mut stt, 0) == p && stt & 0x7f == 9; }
            }
            let ms = now_ms() - t0;
            note(b"kill of a running and a waiting submission, ms", ms);
            report(b"cs_running_and_waiting_die_on_kill", killed && ms < 6000);
            munmap(bp as *mut c_void, 8 << 20);
        }
        let mut bc = [big, 0u32];
        let _ = io(fd, DRM_IOCTL_GEM_CLOSE, &mut bc);
        // The earlier fences are unaffected.
        let mut w = WaitCsIn { handle: 3, timeout: 0, ip_type: AMDGPU_HW_IP_GFX, ip_instance: 0, ring: 0, ctx_id: ctx };
        report(b"softcp_earlier_fence_still_ok", io(fd, IOCTL_WAIT_CS, &mut w).is_ok());

        // FENCE_TO_HANDLE (amdgpu_cs_fence_to_handle): a syncobj for seq 3 of the GFX ring.
        let mk = |seq: u64, what: u32| FenceToHandleIn { fence: Fence { ctx_id: ctx, ip_type: AMDGPU_HW_IP_GFX, ip_instance: 0, ring: 0, seq_no: seq }, what, pad: 0 };
        let mut f2h = mk(3, AMDGPU_FENCE_TO_HANDLE_GET_SYNCOBJ);
        let r = io(fd, IOCTL_FENCE_TO_HANDLE, &mut f2h);
        let nh = unsafe { *(&f2h as *const FenceToHandleIn as *const u32) };
        let hs = [nh];
        let mut sw3 = [hs.as_ptr() as u64, 0, 1u64, 0u64];
        report(b"fence_to_handle_syncobj_waitable", r.is_ok() && nh != 0 && io(fd, DRM_IOCTL_SYNCOBJ_WAIT, &mut sw3).is_ok());
        let mut fut = mk(99, AMDGPU_FENCE_TO_HANDLE_GET_SYNCOBJ);
        report(b"fence_to_handle_future_einval", fails_with(fd, IOCTL_FENCE_TO_HANDLE, &mut fut, EINVAL));
        let mut badk = mk(3, 7);
        report(b"fence_to_handle_bad_kind_einval", fails_with(fd, IOCTL_FENCE_TO_HANDLE, &mut badk, EINVAL));
        let mut fdk = mk(3, AMDGPU_FENCE_TO_HANDLE_GET_SYNC_FILE_FD);
        report(b"fence_to_handle_fd_kinds_enosys", fails_with(fd, IOCTL_FENCE_TO_HANDLE, &mut fdk, 38));
        let mut hd = [nh, 0u32];
        let _ = io(fd, DRM_IOCTL_SYNCOBJ_DESTROY, &mut hd);
        let mut hd2 = [sync2, 0u32];
        let _ = io(fd, DRM_IOCTL_SYNCOBJ_DESTROY, &mut hd2);
        munmap(ibp as *mut c_void, 64 << 10);
    }

    // ── submission errors (amdgpu_cs_ioctl / amdgpu_cs_pass1) ────────────────
    report(b"cs_ib_outside_mapping_einval", submit(fd, ctx, 0, 0x1_0000_0000, 32, AMDGPU_HW_IP_GFX, 0, 0) == Err(EINVAL));
    report(b"cs_ib_past_mapping_einval", submit(fd, ctx, 0, VA1 + (64 << 10) - 32, 64, AMDGPU_HW_IP_GFX, 0, 0) == Err(EINVAL));
    report(b"cs_unknown_ctx_einval", submit(fd, 4242, 0, VA1, 32, AMDGPU_HW_IP_GFX, 0, 0) == Err(EINVAL));
    report(b"cs_absent_ip_einval", submit(fd, ctx, 0, VA1, 32, AMDGPU_HW_IP_UVD, 0, 0) == Err(EINVAL));
    report(b"cs_bad_ring_einval", submit(fd, ctx, 0, VA1, 32, AMDGPU_HW_IP_GFX, 5, 0) == Err(EINVAL));
    report(b"cs_unknown_bo_list_enoent", submit(fd, ctx, 31337, VA1, 32, AMDGPU_HW_IP_GFX, 0, 0) == Err(ENOENT));
    report(b"cs_unaligned_ib_einval", submit(fd, ctx, 0, VA1 + 4, 32, AMDGPU_HW_IP_GFX, 0, 0) == Err(EINVAL));

    shared_buffer(fd);

    // ── teardown ─────────────────────────────────────────────────────────────
    let mut hs = [sync, 0u32];
    let _ = io(fd, DRM_IOCTL_SYNCOBJ_DESTROY, &mut hs);
    let mut fr = [ctx, 0, 0, 0];
    fr[0] = AMDGPU_CTX_OP_FREE_CTX; fr[2] = ctx;
    report(b"ctx_free_then_unknown", io(fd, IOCTL_CTX, &mut fr).is_ok() && { let mut f2 = [AMDGPU_CTX_OP_FREE_CTX, 0, ctx, 0]; fails_with(fd, IOCTL_CTX, &mut f2, EINVAL) });
    let mut cl = [vram, 0u32];
    let mut cl2 = [vram, 0u32];
    let _ = &mut cl2;
    report(b"gem_close_vram", io(fd, DRM_IOCTL_GEM_CLOSE, &mut cl).is_ok());
    let mem3 = info_t::<MemoryInfo>(fd, AMDGPU_INFO_MEMORY, [0; 4]).unwrap_or_default();
    report(b"memory_usage_released", mem3.vram.heap_usage == 0);
    close(fd);
    // Reopen: a fresh VM has none of the old mappings and a fresh context counter.
    let fd2 = open(b"/dev/dri/renderD128\0".as_ptr(), O_RDWR);
    let mut cx2 = [AMDGPU_CTX_OP_ALLOC_CTX, 0, 0, 0];
    report(b"reopen_fresh_ctx_ids", fd2 >= 0 && io(fd2, IOCTL_CTX, &mut cx2).is_ok() && cx2[0] == 1);
    if fd2 >= 0 { close(fd2); }
    out(b"--- amdfaketest done, failures = ");
    out_num(FAILS as u64, false);
    out(b"\n");
    FAILS
}

#[panic_handler]
fn panic(_: &core::panic::PanicInfo) -> ! {
    out(b"amdfaketest: PANIC\n");
    loop {}
}
