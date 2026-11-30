//! venustest — M1 smoke test for the Venus (virtio-gpu 3D) transport.
//!
//! Proves the *transport*, not Vulkan: that the guest driver and the host's
//! virglrenderer agree on the virtio-gpu wire protocol well enough to create a
//! Venus context and read back host-populated capability data.
//!
//! The load-bearing assertion is `get_caps`: a NON-EMPTY, host-populated capset
//! blob for capset id 4 (Venus). "The ioctl returned 0" proves nothing here —
//! the entire risk in this milestone is a wire protocol that is silently wrong
//! while every call reports success — so the capset check counts non-zero bytes
//! and fails on an all-zero buffer even when the ioctl succeeded.
//!
//! Steps: open card0; GETPARAM probes; CONTEXT_INIT(capset=Venus);
//! GET_CAPS + non-zero assertion; RESOURCE_CREATE_BLOB + MAP + mmap
//! write/readback; RESOURCE_INFO (fields checked against what was requested,
//! plus a never-allocated handle that must be refused); EXECBUFFER + WAIT.
//!
//! Phase 2 is the regression for per-open-file 3D contexts, and it asserts on
//! context IDENTITY, not on liveness. That distinction is the whole point:
//! `ioctl(...) == 0` cannot see this bug. With one process-global context slot,
//! fd B's CONTEXT_INIT leaves a *live, valid* context in the global, so a
//! submission on fd A still returns 0 — while executing in fd B's context. So
//! phase 2 reads the context id bound to each open back out of the kernel
//! (`VIRTGPU_PARAM_LEANDROS_CTX_ID`, a LeandrOS-private GETPARAM that answers
//! for the CALLING open) and asserts that two opens get different ids and that
//! one open's id is unperturbed by anything the other open does — a second
//! independent open, a same-fd re-init, a close of the *other* fd, a dup(), and
//! a fork(). The liveness EXECBUFFER checks are kept alongside; they are cheap,
//! but they are not what catches the regression.
//!
//! Phase 3 exhausts the per-open context table (MAX_GPU_CTXS = 16 slots): 16
//! opens must get 16 distinct contexts, the 17th must be refused cleanly rather
//! than panic or alias, and closing them all must return the slots.
//!
//! Phase 4 covers BO handles: that a submission's `bo_handles` are resolved
//! (a handle naming nothing fails the whole EXECBUFFER) and fenced, that
//! VIRTGPU_WAIT answers about the BO its handle names rather than about some
//! global, that a BO belonging to one open is unreachable from another through
//! all four handle-consuming ioctls, and that the "most recent submission"
//! fence is per-open. As in phase 2, identity is what is asserted: submission
//! is synchronous, so every WAIT succeeds either way and only the REFUSALS and
//! the cross-open comparisons can distinguish a correct kernel from the
//! process-global one that preceded it.
//!
//! Prints "<name>: PASS"/"<name>: FAIL"; exit code is the failure count.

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

const PROT_READ: c_int = 0x1;
const PROT_WRITE: c_int = 0x2;
const MAP_SHARED: c_int = 0x1;
const MAP_ANONYMOUS: c_int = 0x20;

// ── virtgpu_drm.h ioctl codes ────────────────────────────────────────────────
// DRM_IOWR(DRM_COMMAND_BASE + nr, struct):
//   (3 << 30) | (size << 16) | ('d' << 8) | (0x40 + nr)
const DRM_IOCTL_VIRTGPU_MAP: c_ulong = 0xC0106441;
const DRM_IOCTL_VIRTGPU_EXECBUFFER: c_ulong = 0xC0406442;
const DRM_IOCTL_VIRTGPU_GETPARAM: c_ulong = 0xC0106443;
const DRM_IOCTL_VIRTGPU_RESOURCE_INFO: c_ulong = 0xC0106445;
const DRM_IOCTL_VIRTGPU_WAIT: c_ulong = 0xC0086448;
const DRM_IOCTL_VIRTGPU_GET_CAPS: c_ulong = 0xC0186449;
const DRM_IOCTL_VIRTGPU_RESOURCE_CREATE_BLOB: c_ulong = 0xC030644A;
const DRM_IOCTL_VIRTGPU_CONTEXT_INIT: c_ulong = 0xC010644B;

const VIRTGPU_PARAM_3D_FEATURES: u64 = 1;
const VIRTGPU_PARAM_CAPSET_QUERY_FIX: u64 = 2;
const VIRTGPU_PARAM_RESOURCE_BLOB: u64 = 3;
const VIRTGPU_PARAM_HOST_VISIBLE: u64 = 4;
const VIRTGPU_PARAM_CONTEXT_INIT: u64 = 6;
const VIRTGPU_PARAM_SUPPORTED_CAPSET_IDs: u64 = 7;
/// LeandrOS-private (NOT upstream): the 3D context id bound to the calling
/// open, 0 if that open has none. See drivers/src/drm_device_interface.rs.
const VIRTGPU_PARAM_LEANDROS_CTX_ID: u64 = 0x1000_0001;
/// LeandrOS-private: live host-visible window reservations. The only way to see
/// whether the kernel gives back the shared-memory window space a HOST3D blob
/// took — see section 4c.
const VIRTGPU_PARAM_LEANDROS_HOSTVIS_SPANS: u64 = 0x1000_0002;
/// LeandrOS-private: host-visible window length in MiB (0 = no window).
const VIRTGPU_PARAM_LEANDROS_HOSTVIS_MIB: u64 = 0x1000_0003;
/// Free per-open 3D context slots (MAX_GPU_CTXS minus the bound ones).
const VIRTGPU_PARAM_LEANDROS_FREE_CTXS: u64 = 0x1000_000C;
/// Window offset (pages) of the last host-visible MAP; see the driver.
const VIRTGPU_PARAM_LEANDROS_HOSTVIS_LAST_OFF: u64 = 0x1000_000D;
/// Low 32 bits of the fence id of the most recent EXECBUFFER *on this open*.
/// Exists so the de-globalization of that fence is assertable — see phase 3.
const VIRTGPU_PARAM_LEANDROS_LAST_FENCE: u64 = 0x1000_0004;

/// A BO handle no allocator here ever hands out: blob handles start at 0x4000
/// and dumb handles far below that. Every "must be refused" assertion uses this
/// one value so they are all testing the same premise.
const NO_SUCH_HANDLE: u32 = 0x7FFF_FFFF;

const VIRTGPU_DRM_CAPSET_VENUS: u32 = 4;

const VIRTGPU_CONTEXT_PARAM_CAPSET_ID: u64 = 0x0001;
const VIRTGPU_CONTEXT_PARAM_NUM_RINGS: u64 = 0x0002;

const VIRTGPU_BLOB_MEM_GUEST: u32 = 0x0001;
/// Host-side blob memory. The storage lives in the host, not in guest RAM; the
/// guest reaches it only through RESOURCE_MAP_BLOB into the virtio-gpu
/// shared-memory BAR window. This is what Mesa's Venus ICD allocates its command
/// ring as, so this is the allocation whose map gates `vkCreateInstance`.
const VIRTGPU_BLOB_MEM_HOST3D: u32 = 0x0002;
const VIRTGPU_BLOB_FLAG_USE_MAPPABLE: u32 = 0x0001;

// ── virtgpu_drm.h structs (fixed width; identical on x86_64 and aarch64) ─────
#[repr(C)]
#[derive(Default, Clone, Copy)]
struct DrmVirtgpuGetparam {
    param: u64,
    value: u64,
}

#[repr(C)]
#[derive(Default, Clone, Copy)]
struct DrmVirtgpuGetCaps {
    cap_set_id: u32,
    cap_set_ver: u32,
    addr: u64,
    size: u32,
    pad: u32,
}

#[repr(C)]
#[derive(Default, Clone, Copy)]
struct DrmVirtgpuContextSetParam {
    param: u64,
    value: u64,
}

#[repr(C)]
#[derive(Default, Clone, Copy)]
struct DrmVirtgpuContextInit {
    num_params: u32,
    pad: u32,
    ctx_set_params: u64,
}

#[repr(C)]
#[derive(Default, Clone, Copy)]
struct DrmVirtgpuResourceCreateBlob {
    blob_mem: u32,
    blob_flags: u32,
    bo_handle: u32,
    res_handle: u32,
    size: u64,
    pad: u32,
    cmd_size: u32,
    cmd: u64,
    blob_id: u64,
}

/// `struct drm_virtgpu_resource_info` — bo_handle in, the other three out.
#[repr(C)]
#[derive(Default, Clone, Copy)]
struct DrmVirtgpuResourceInfo {
    bo_handle: u32,
    res_handle: u32,
    size: u32,
    blob_mem: u32,
}

#[repr(C)]
#[derive(Default, Clone, Copy)]
struct DrmVirtgpuMap {
    offset: u64,
    handle: u32,
    pad: u32,
}

#[repr(C)]
#[derive(Default, Clone, Copy)]
struct DrmVirtgpuExecbuffer {
    flags: u32,
    size: u32,
    command: u64,
    bo_handles: u64,
    num_bo_handles: u32,
    fence_fd: i32,
    ring_idx: u32,
    syncobj_stride: u32,
    num_in_syncobjs: u32,
    num_out_syncobjs: u32,
    in_syncobjs: u64,
    out_syncobjs: u64,
}

#[repr(C)]
#[derive(Default, Clone, Copy)]
struct DrmVirtgpu3dWait {
    handle: u32,
    flags: u32,
}

type pid_t = i32;

/// `struct pollfd`.
#[repr(C)]
pub struct PollFd {
    fd: c_int,
    events: i16,
    revents: i16,
}

const POLLIN: i16 = 0x0001;
const F_DUPFD_CLOEXEC: c_int = 1030;

extern "C" {

    pub fn puts(s: *const u8) -> i32;
    pub fn write(fd: c_int, buf: *const c_void, count: size_t) -> isize;
    pub fn open(path: *const u8, oflag: c_int, ...) -> c_int;
    pub fn close(fd: c_int) -> c_int;
    pub fn lseek(fd: c_int, offset: i64, whence: c_int) -> i64;
    pub fn read(fd: c_int, buf: *mut c_void, count: size_t) -> isize;
    pub fn ftruncate(fd: c_int, length: i64) -> c_int;
    pub fn ioctl(fd: c_int, request: c_ulong, ...) -> c_int;
    pub fn __errno_location() -> *mut c_int;
    pub fn mmap(addr: *mut c_void, len: size_t, prot: c_int, flags: c_int,
                fd: c_int, offset: i64) -> *mut c_void;
    /// Phase 6 needs this: it closes the exported fd and then asserts the
    /// buffer was released, so it must not still hold a MAP_SHARED view of the
    /// frames when they go back to the allocator.
    pub fn munmap(addr: *mut c_void, len: size_t) -> c_int;

    // Phase 7 (SIMULATE_SYNCOBJ) only. `poll` and `fcntl(F_DUPFD_CLOEXEC)` are
    // there because they are *exactly* what Mesa does with an out-fence fd
    // (`sim_syncobj_poll`, `os_dupfd_cloexec`) — the subtests assert the fd is
    // usable the way its only consumer uses it, not merely that it is a number.
    pub fn poll(fds: *mut PollFd, nfds: u64, timeout: c_int) -> c_int;
    pub fn clock_gettime(clk: c_int, ts: *mut [i64; 2]) -> c_int;
    pub fn fcntl(fd: c_int, cmd: c_int, ...) -> c_int;

    // Used only by phase 2 (multi-fd context isolation); same relibc-linked
    // idiom as forktest/polltest (fork/waitpid, dup) rather than raw syscalls.
    pub fn dup(fildes: c_int) -> c_int;
    pub fn fork() -> pid_t;
    pub fn waitpid(pid: pid_t, stat_loc: *mut c_int, options: c_int) -> pid_t;
    pub fn _exit(status: c_int) -> !;
}

// WEXITSTATUS / WIFEXITED on the musl/Linux wait-status encoding (same as
// forktest): a normal exit is `(code & 0xff) << 8`, low 7 bits = signal.
fn wifexited(status: c_int) -> bool { (status & 0x7f) == 0 }
fn wexitstatus(status: c_int) -> c_int { (status >> 8) & 0xff }



fn out(s: &[u8]) {
    unsafe { write(1, s.as_ptr() as *const c_void, s.len()) };
}

fn out_u64(mut v: u64) {
    let mut buf = [0u8; 20];
    let mut i = buf.len();
    if v == 0 {
        out(b"0");
        return;
    }
    while v > 0 {
        i -= 1;
        buf[i] = b'0' + (v % 10) as u8;
        v /= 10;
    }
    out(&buf[i..]);
}

fn out_hex(v: u64) {
    let digits = b"0123456789abcdef";
    let mut buf = [0u8; 16];
    for i in 0..16 {
        buf[15 - i] = digits[((v >> (i * 4)) & 0xF) as usize];
    }
    out(b"0x");
    out(&buf);
}

fn report(name: &[u8], ok: bool) -> bool {
    { // One write: a kernel console line must not splice into the verdict.
        let mut vline = [0u8; 160];
        let vn = name.len().min(140);
        vline[..vn].copy_from_slice(&name[..vn]);
        let vsuf: &[u8] = if ok { b": PASS\n" } else { b": FAIL\n" };
        vline[vn..vn + 7].copy_from_slice(vsuf);
        out(&vline[..vn + 7]); }
    ok
}

/// fork() while `map` (a live *device* mapping of `len` bytes, obtained by
/// mmap()ing a VIRTGPU_MAP token) is in the address space, and check both
/// things fork owes such a mapping. Returns the number of FAILs.
///
/// WHY THIS EXISTS. A device VMA is the one mapping class whose pages the
/// kernel does not own: `map_device` records the physical range with the
/// `file_cap == usize::MAX` sentinel, and both teardown paths deliberately drop
/// the PTEs without freeing the frames. fork used to duplicate such a VMA by
/// *copying* it into a fresh buddy allocation, which is wrong twice over:
///
///   1. It cannot work at all when the range is not RAM. For a host-visible
///      (HOST3D) blob the physical base is a PCI BAR address inside the
///      virtio-gpu shared-memory window; the kernel's phys→virt of it lands
///      outside the HHDM, and the copy took the whole machine down in memcpy
///      (`Vector=0x0E RIP=memcpy+0xe CR2=<HHDM base + window offset>`).
///   2. Even where the copy succeeded — a dumb buffer, a guest-backed blob —
///      it silently disconnected the child from the device, handing it a
///      private snapshot of the pixels/ring instead of the thing itself.
///
/// So the two assertions are "the child survived and can read it" and "it is
/// the same memory on both sides". Note only the *second* would have caught the
/// bug on a machine whose device mappings are all RAM-backed; the first needs a
/// range outside RAM, i.e. a host that offers 3D.
unsafe fn check_fork_with_device_mapping(
    map: *mut u8,
    len: usize,
    n_survive: &[u8],
    n_shared: &[u8],
) -> i32 {
    let mut failures = 0i32;
    // The child's only way to report back. Ordinary MAP_SHARED anonymous
    // memory, deliberately: it is also the fork path COSMIC depends on, so it
    // doubles as a check that this change did not disturb it.
    let sh = mmap(
        core::ptr::null_mut(),
        4096,
        PROT_READ | PROT_WRITE,
        MAP_SHARED | MAP_ANONYMOUS,
        -1,
        0,
    );
    if sh as isize == -1 || sh.is_null() {
        if !report(n_survive, false) { failures += 1; }
        if !report(n_shared, false) { failures += 1; }
        return failures;
    }
    let verdict = sh as *mut u8;
    *verdict = 0;

    // Stamp both ends of the range before forking, so the child's read covers
    // the first and last page rather than one lucky page.
    const PARENT_HEAD: u8 = 0xA7;
    const PARENT_TAIL: u8 = 0x5C;
    const CHILD_MARK: u8 = 0x3E;
    let tail = len - 1;
    *map.add(0) = PARENT_HEAD;
    *map.add(tail) = PARENT_TAIL;

    let r = fork();
    if r == 0 {
        // Child. Every load and store below is through a mapping that only
        // exists because fork built it.
        let seen = *map.add(0) == PARENT_HEAD && *map.add(tail) == PARENT_TAIL;
        *verdict = if seen { 1 } else { 2 };
        *map.add(0) = CHILD_MARK;
        _exit(0);
    }
    if r < 0 {
        if !report(n_survive, false) { failures += 1; }
        if !report(n_shared, false) { failures += 1; }
        return failures;
    }

    let mut status: c_int = 0;
    waitpid(r, &mut status, 0);
    // A child that faulted on the mapping does not exit 0 — and a kernel that
    // faulted *building* it never gets here at all.
    let reaped = wifexited(status) && wexitstatus(status) == 0;
    if !reaped || *verdict != 1 {
        out(b"  child exit ok = ");
        out_u64(reaped as u64);
        out(b", child read verdict = ");
        out_u64(*verdict as u64);
        out(b" (1 = saw the parent's stamps)\n");
    }
    if !report(n_survive, reaped && *verdict == 1) { failures += 1; }

    // The child is gone: its address space was torn down, which for a device
    // VMA must drop PTEs and free nothing. The parent's mapping therefore has
    // to be both intact and carrying the child's store.
    let head_now = *map.add(0);
    let tail_now = *map.add(tail);
    let shared = reaped && head_now == CHILD_MARK && tail_now == PARENT_TAIL;
    if !shared {
        out(b"  after child exit head = ");
        out_hex(head_now as u64);
        out(b" (want ");
        out_hex(CHILD_MARK as u64);
        out(b"), tail = ");
        out_hex(tail_now as u64);
        out(b" (want ");
        out_hex(PARENT_TAIL as u64);
        out(b")\n");
    }
    if !report(n_shared, shared) { failures += 1; }
    failures
}

/// A GETPARAM probe: prints the value and returns it (u64::MAX on ioctl error).
unsafe fn getparam(fd: c_int, param: u64, name: &[u8]) -> u64 {
    let mut val: u64 = 0;
    let mut gp = DrmVirtgpuGetparam { param, value: &mut val as *mut u64 as u64 };
    let rc = ioctl(fd, DRM_IOCTL_VIRTGPU_GETPARAM, &mut gp as *mut _);
    gp.value = val;
    out(b"  param ");
    out(name);
    out(b" = ");
    if rc != 0 {
        out(b"<ioctl failed>\n");
        return u64::MAX;
    }
    out_u64(gp.value);
    out(b" (");
    out_hex(gp.value);
    out(b")\n");
    gp.value
}

/// True when no other process holds a GPU context (the probe fd holds none,
/// and the caller's own context, if any, accounts for at most one slot of 256).
unsafe fn sole_gpu_client() -> bool {
    let probe = open(b"/dev/dri/card0\0".as_ptr(), O_RDWR);
    let free = if probe >= 0 { getparam_quiet(probe, VIRTGPU_PARAM_LEANDROS_FREE_CTXS) } else { u64::MAX };
    if probe >= 0 { close(probe); }
    free == u64::MAX || free >= 255
}

/// A GETPARAM probe that prints nothing. Same contract as `getparam`:
/// `u64::MAX` means the ioctl itself failed.
unsafe fn getparam_quiet(fd: c_int, param: u64) -> u64 {
    let mut val: u64 = 0;
    let mut gp = DrmVirtgpuGetparam { param, value: &mut val as *mut u64 as u64 };
    if ioctl(fd, DRM_IOCTL_VIRTGPU_GETPARAM, &mut gp as *mut _) != 0 {
        return u64::MAX;
    }
    val
}

/// `struct drm_gem_close { u32 handle; u32 pad; }` — DRM_IOW('d', 0x09, …).
#[repr(C)]
#[derive(Default, Clone, Copy)]
struct DrmGemClose {
    handle: u32,
    pad: u32,
}
const DRM_IOCTL_GEM_CLOSE: c_ulong = 0x40086409;

unsafe fn gem_close(fd: c_int, handle: u32) -> c_int {
    let mut gc = DrmGemClose { handle, pad: 0 };
    ioctl(fd, DRM_IOCTL_GEM_CLOSE, &mut gc as *mut _)
}

/// `struct drm_prime_handle { __u32 handle; __u32 flags; __s32 fd; }`.
#[repr(C)]
#[derive(Default, Clone, Copy)]
struct DrmPrimeHandle {
    handle: u32,
    flags: u32,
    fd: i32,
}
const DRM_IOCTL_PRIME_HANDLE_TO_FD: c_ulong = 0xC00C642D;
const DRM_IOCTL_PRIME_FD_TO_HANDLE: c_ulong = 0xC00C642E;

/// `struct drm_mode_fb_cmd2`, for building a framebuffer over a blob BO.
#[repr(C)]
#[derive(Default)]
struct DrmModeFbCmd2 {
    fb_id: u32,
    width: u32,
    height: u32,
    pixel_format: u32,
    flags: u32,
    handles: [u32; 4],
    pitches: [u32; 4],
    offsets: [u32; 4],
    modifier: [u64; 4],
}
const DRM_IOCTL_MODE_ADDFB2: c_ulong = 0xC06864B8;
const DRM_IOCTL_MODE_RMFB: c_ulong = 0xC00464AF;
const DRM_FORMAT_XRGB8888: u32 = 0x34325258;

/// ADDFB2 of a 32x32 XRGB8888 single-plane framebuffer over `handle`; the
/// fb_id on success, 0 on refusal. Removed again by the caller.
unsafe fn addfb2_32x32(fd: c_int, handle: u32) -> u32 {
    let mut fb = DrmModeFbCmd2 {
        width: 32,
        height: 32,
        pixel_format: DRM_FORMAT_XRGB8888,
        ..Default::default()
    };
    fb.handles[0] = handle;
    fb.pitches[0] = 32 * 4;
    if ioctl(fd, DRM_IOCTL_MODE_ADDFB2, &mut fb as *mut _) == 0 { fb.fb_id } else { 0 }
}
const SEEK_END: c_int = 2;
const SEEK_SET: c_int = 0;

// ── Dumb buffers, for the phase-6 dumb half ──────────────────────────────────
/// `struct drm_mode_create_dumb { u32 height, width, bpp, flags; u32 handle;
///                                u32 pitch; u64 size; }`
#[repr(C)]
#[derive(Default, Clone, Copy)]
struct DrmModeCreateDumb {
    height: u32,
    width: u32,
    bpp: u32,
    flags: u32,
    handle: u32,
    pitch: u32,
    size: u64,
}
/// `struct drm_mode_map_dumb { u32 handle; u32 pad; u64 offset; }`
#[repr(C)]
#[derive(Default, Clone, Copy)]
struct DrmModeMapDumb {
    handle: u32,
    pad: u32,
    offset: u64,
}
const DRM_IOCTL_MODE_CREATE_DUMB: c_ulong = 0xC02064B2;
const DRM_IOCTL_MODE_MAP_DUMB: c_ulong = 0xC01064B3;
const DRM_IOCTL_MODE_DESTROY_DUMB: c_ulong = 0xC00464B4;

/// LeandrOS-private GETPARAM: live blob **objects** (not handles, not fds).
/// See the note on `VIRTGPU_PARAM_LEANDROS_BLOB_OBJS` in the driver.
const VIRTGPU_PARAM_LEANDROS_BLOB_OBJS: u64 = 0x1000_0005;

/// The byte a dmabuf export of `size` bytes should hold at offset `i`.
///
/// Position-dependent on purpose. A constant fill would be satisfied by any
/// buffer that happened to hold that constant — including, on a freshly zeroed
/// recycled block, by a fill of zero if the constant were zero. The stride also
/// catches a buffer that is the right memory but at the wrong offset, which is
/// what a partially-recycled or re-split buddy block would look like.
fn pat_byte(i: usize) -> u8 {
    ((i.wrapping_mul(7) ^ 0x5A) & 0xFF) as u8
}

/// Print a GETPARAM readback, distinguishing "the ioctl failed" from a value.
fn out_param(v: u64) {
    if v == u64::MAX {
        out(b"<readback ioctl failed>");
    } else {
        out_u64(v);
    }
}

/// Returned by `ctx_id` when the readback ioctl itself failed. Distinct from a
/// legitimate 0 ("this open has no context"), and never equal to a real id.
const CTX_UNKNOWN: u64 = u64::MAX;

/// The 3D context id the kernel has bound to *this fd's open*. This is the one
/// observation that distinguishes per-open contexts from a global one: on a
/// kernel with a single global slot every fd reports the same (most recently
/// created) id, no matter which fd asks.
unsafe fn ctx_id(fd: c_int) -> u64 {
    let mut val: u64 = 0;
    let mut gp = DrmVirtgpuGetparam {
        param: VIRTGPU_PARAM_LEANDROS_CTX_ID,
        value: &mut val as *mut u64 as u64,
    };
    if ioctl(fd, DRM_IOCTL_VIRTGPU_GETPARAM, &mut gp as *mut _) != 0 {
        return CTX_UNKNOWN;
    }
    val
}

fn out_ctx(v: u64) {
    out_param(v);
}

/// Identity assertion: the context id `actual` must be exactly `expected`.
///
/// An `expected` of 0 or CTX_UNKNOWN can never satisfy this — otherwise a
/// kernel that failed every readback would "match" itself and PASS. Both values
/// are printed on failure so a FAIL says which id was seen instead.
fn report_ctx_eq(name: &[u8], expected: u64, actual: u64) -> bool {
    let ok = expected != 0 && expected != CTX_UNKNOWN && actual == expected;
    if !ok {
        out(b"  expected ctx_id = ");
        out_ctx(expected);
        out(b", actual ctx_id = ");
        out_ctx(actual);
        out(b"\n");
    }
    report(name, ok)
}

/// The open must own a real context: a readback of 0 (none) or a failed
/// readback is a failure.
fn report_ctx_real(name: &[u8], actual: u64) -> bool {
    let ok = actual != 0 && actual != CTX_UNKNOWN;
    if !ok {
        out(b"  expected a non-zero ctx_id, got ");
        out_ctx(actual);
        out(b"\n");
    }
    report(name, ok)
}

/// Two opens must not share a context: `actual` must be a real id AND differ
/// from `other`.
fn report_ctx_ne(name: &[u8], other: u64, actual: u64) -> bool {
    let ok = actual != 0 && actual != CTX_UNKNOWN && actual != other;
    if !ok {
        out(b"  ctx_id must differ from ");
        out_ctx(other);
        out(b", got ");
        out_ctx(actual);
        out(b"\n");
    }
    report(name, ok)
}

/// Same CONTEXT_INIT(capset=Venus) call as the single-fd phase, factored out
/// so phase 2 can issue it against several fds.
unsafe fn ctx_init_venus(fd: c_int) -> bool { ctx_init_venus_rings(fd, 1) }

unsafe fn ctx_init_venus_rings(fd: c_int, rings: u64) -> bool {
    let params = [
        DrmVirtgpuContextSetParam {
            param: VIRTGPU_CONTEXT_PARAM_CAPSET_ID,
            value: VIRTGPU_DRM_CAPSET_VENUS as u64,
        },
        DrmVirtgpuContextSetParam {
            param: VIRTGPU_CONTEXT_PARAM_NUM_RINGS,
            value: rings,
        },
    ];
    let mut init = DrmVirtgpuContextInit {
        num_params: 2,
        pad: 0,
        ctx_set_params: params.as_ptr() as u64,
    };
    ioctl(fd, DRM_IOCTL_VIRTGPU_CONTEXT_INIT, &mut init as *mut _) == 0
}

/// Same not-a-real-Venus-stream EXECBUFFER payload as the single-fd phase.
/// The only assertion is "the guest-side ioctl returned 0" — the host may
/// reject the stream content, that risk belongs to M2, not here.
unsafe fn exec_noop(fd: c_int) -> bool {
    let cmd_stream: [u32; 8] = [0, 0, 0, 0, 0, 0, 0, 0];
    let mut exec = DrmVirtgpuExecbuffer {
        flags: 0,
        size: (cmd_stream.len() * 4) as u32,
        command: cmd_stream.as_ptr() as u64,
        bo_handles: 0,
        num_bo_handles: 0,
        fence_fd: -1,
        ring_idx: 0,
        syncobj_stride: 0,
        num_in_syncobjs: 0,
        num_out_syncobjs: 0,
        in_syncobjs: 0,
        out_syncobjs: 0,
    };
    ioctl(fd, DRM_IOCTL_VIRTGPU_EXECBUFFER, &mut exec as *mut _) == 0
}

/// EXECBUFFER naming `handles` in `bo_handles`. Returns the raw ioctl result so
/// callers can assert on refusal as well as on success.
///
/// Upstream resolves the whole array to GEM objects before submitting and fails
/// the ioctl with -ENOENT if any handle names nothing, so both outcomes are part
/// of the contract and both are tested below.
unsafe fn exec_with_bos(fd: c_int, handles: &[u32]) -> c_int {
    let cmd_stream: [u32; 8] = [0, 0, 0, 0, 0, 0, 0, 0];
    let mut exec = DrmVirtgpuExecbuffer {
        flags: 0,
        size: (cmd_stream.len() * 4) as u32,
        command: cmd_stream.as_ptr() as u64,
        bo_handles: if handles.is_empty() { 0 } else { handles.as_ptr() as u64 },
        num_bo_handles: handles.len() as u32,
        fence_fd: -1,
        ring_idx: 0,
        syncobj_stride: 0,
        num_in_syncobjs: 0,
        num_out_syncobjs: 0,
        in_syncobjs: 0,
        out_syncobjs: 0,
    };
    ioctl(fd, DRM_IOCTL_VIRTGPU_EXECBUFFER, &mut exec as *mut _)
}

// ── Phase 7 helpers: SIMULATE_SYNCOBJ / out-fence fd ─────────────────────────

const EXECBUF_FENCE_FD_OUT: u32 = 0x02;
const EXECBUF_RING_IDX: u32 = 0x04;

/// A sentinel no kernel can legitimately write into `fence_fd`, used to prove
/// "the kernel touched this field" as distinct from "the field happened to hold
/// an acceptable value".
const FENCE_FD_SENTINEL: i32 = -424_242;

/// An execbuffer request with everything at Mesa's designated-initialiser zero
/// except what the caller names. `fence_fd` starts at `fence_fd_seed` — the whole
/// point of several subtests is what that field holds on the way back out.
unsafe fn exec_req(
    flags: u32,
    cmd: &[u32],
    bos: &[u32],
    fence_fd_seed: i32,
) -> DrmVirtgpuExecbuffer {
    DrmVirtgpuExecbuffer {
        flags,
        size: (cmd.len() * 4) as u32,
        command: if cmd.is_empty() { 0 } else { cmd.as_ptr() as u64 },
        bo_handles: if bos.is_empty() { 0 } else { bos.as_ptr() as u64 },
        num_bo_handles: bos.len() as u32,
        fence_fd: fence_fd_seed,
        ring_idx: 0,
        syncobj_stride: 0,
        num_in_syncobjs: 0,
        num_out_syncobjs: 0,
        in_syncobjs: 0,
        out_syncobjs: 0,
    }
}

/// Is `fd` readable right now, without blocking? This is *precisely*
/// `sim_syncobj_poll` (vn_renderer_virtgpu.c:218): `poll(POLLIN)`, nothing else.
/// Mesa never `read`s a fence fd, so "signalled" means exactly this.
unsafe fn poll_in_ready(fd: c_int) -> bool {
    let mut p = PollFd { fd, events: POLLIN, revents: 0 };
    poll(&mut p as *mut PollFd, 1, 0) == 1 && (p.revents & POLLIN) != 0
}

/// Fence-hold test knob (`/proc/drm/fence_hold`, root only): while on, the
/// kernel parks the host's fence retirements, so an out-fence or a NOWAIT wait
/// on a just-kicked submission is deterministically pending whatever the
/// emulator's speed (aarch64 TCG retires a trivial Venus stream before the
/// ioctl chain returns). The kernel releases it itself after 2 s, so a crashed
/// test cannot wedge the desktop. False if the knob cannot be written.
unsafe fn fence_hold(on: bool) -> bool {
    let f = open(b"/proc/drm/fence_hold\0".as_ptr(), 1 /* O_WRONLY */);
    if f < 0 { return false; }
    let v: &[u8] = if on { b"1\n" } else { b"0\n" };
    let ok = write(f, v.as_ptr() as *const c_void, v.len()) == v.len() as isize;
    close(f);
    ok
}

/// Fence-hold knob modes: 4 park the first per-context-timeline (ringed) fence, 1 park all, 2 release newest only, 3 park only the
/// first, 0 release everything.
unsafe fn fence_hold_mode(m: u8) -> bool {
    let f = open(b"/proc/drm/fence_hold\0".as_ptr(), 1 /* O_WRONLY */);
    if f < 0 { return false; }
    let v = [b'0' + m, b'\n'];
    let ok = write(f, v.as_ptr() as *const c_void, 2) == 2;
    close(f);
    ok
}

/// LeandrOS control-queue census (`VIRTGPU_PARAM_LEANDROS_CTRLQ_STAT`): 0 parked
/// chains (+ orphans), 1 reclaimed, 2 abandoned fences, 3 in flight, 7 orphans
/// now, 8 fences written off, 9 contexts lost. u64::MAX if unavailable.
unsafe fn ctrlq_stat(fd: c_int, sel: u32) -> u64 {
    let mut v: u32 = sel;
    let mut gp = DrmVirtgpuGetparam { param: 0x1000_000A, value: &mut v as *mut u32 as u64 };
    if ioctl(fd, DRM_IOCTL_VIRTGPU_GETPARAM, &mut gp as *mut _) != 0 { return u64::MAX; }
    v as u64
}

/// Root ioctl 0x100A: replace the context-close drain limit (us); u64::MAX =
/// default, 0 = no drain. Returns the previous value (u64::MAX if it fails).
unsafe fn ctx_drain_override(fd: c_int, us: u64) -> u64 {
    let mut v = us;
    if ioctl(fd, 0x100A as c_ulong, &mut v as *mut u64) != 0 { return u64::MAX - 1; }
    v
}

/// Import a sync_file into a fresh syncobj of `fd`; the handle, 0 on failure.
unsafe fn syncobj_from_sync_file(fd: c_int, sync_fd: c_int) -> u32 {
    let mut c = [0u32; 2];
    if ioctl(fd, 0xC008_64BF as c_ulong, c.as_mut_ptr()) != 0 {
        out(b"  syncobj create failed errno="); out_u64(*__errno_location() as u64); out(b"\n");
        return 0;
    }
    let mut h = [c[0], 1u32 /* IMPORT_SYNC_FILE */, sync_fd as u32, 0u32];
    if ioctl(fd, 0xC010_64C2 as c_ulong, h.as_mut_ptr()) != 0 {
        out(b"  syncobj import failed errno="); out_u64(*__errno_location() as u64); out(b"\n");
        return 0;
    }
    c[0]
}

/// Non-blocking syncobj wait: 0 signalled, else the errno (62 = ETIME).
unsafe fn syncobj_wait_now(fd: c_int, handle: u32) -> c_int {
    let hs = [handle];
    // struct drm_syncobj_wait { handles, timeout_nsec, count_handles:u32, flags:u32, first_signaled:u32, pad:u32 }
    let mut raw = [0u8; 32];
    raw[0..8].copy_from_slice(&(hs.as_ptr() as u64).to_ne_bytes());
    raw[16..20].copy_from_slice(&1u32.to_ne_bytes());
    if ioctl(fd, 0xC020_64C3 as c_ulong, raw.as_mut_ptr()) == 0 { 0 } else { *__errno_location() }
}

/// Timed syncobj wait (DRM timeouts are absolute CLOCK_MONOTONIC ns): 0 signalled, else the errno (62 = ETIME).
unsafe fn syncobj_wait_ms(fd: c_int, handle: u32, ms: u64) -> c_int {
    let hs = [handle];
    let mut ts = [0i64; 2];
    clock_gettime(1, &mut ts as *mut _);
    let abs = (ts[0] as u64) * 1_000_000_000 + ts[1] as u64 + ms * 1_000_000;
    let mut raw = [0u8; 32];
    raw[0..8].copy_from_slice(&(hs.as_ptr() as u64).to_ne_bytes());
    raw[8..16].copy_from_slice(&abs.to_ne_bytes());
    raw[16..20].copy_from_slice(&1u32.to_ne_bytes());
    if ioctl(fd, 0xC020_64C3 as c_ulong, raw.as_mut_ptr()) == 0 { 0 } else { *__errno_location() }
}

/// SYNC_IOC_FILE_INFO status of a sync file fd (0 active, 1 signalled,
/// negative errno = the fence errored); i32::MIN if the ioctl fails.
unsafe fn sync_file_status(fd: c_int) -> i32 {
    let mut info = [0u8; 56];
    if ioctl(fd, 0xC038_3E04 as c_ulong, info.as_mut_ptr()) != 0 { return i32::MIN; }
    i32::from_ne_bytes([info[32], info[33], info[34], info[35]])
}

/// A pending, error-free fence: SYNC_IOC_FILE_INFO says 0 (active), or the
/// fd is an eventfd-backed out-fence on which the ioctl does not exist
/// (i32::MIN). Signalled (1) or an errno (negative) is a failure.
fn status_pending_ok(st: i32) -> bool { st == 0 || st == i32::MIN }

/// One `key=value` counter of `/proc/drm/fence_stats` (u64::MAX if absent).
unsafe fn fence_stat(key: &[u8]) -> u64 {
    let f = open(b"/proc/drm/fence_stats\0".as_ptr(), 0);
    if f < 0 { return u64::MAX; }
    let mut buf = [0u8; 4096];
    let n = read(f, buf.as_mut_ptr() as *mut c_void, buf.len());
    close(f);
    if n <= 0 { return u64::MAX; }
    let b = &buf[..n as usize];
    let mut i = 0;
    while i + key.len() + 1 < b.len() {
        if &b[i..i + key.len()] == key && b[i + key.len()] == b'='
            && (i == 0 || b[i - 1] == b' ' || b[i - 1] == b'\n')
        {
            let mut j = i + key.len() + 1;
            let mut v = 0u64;
            while j < b.len() && b[j].is_ascii_digit() { v = v * 10 + (b[j] - b'0') as u64; j += 1; }
            return v;
        }
        i += 1;
    }
    u64::MAX
}

/// Print `/proc/drm/fence_stats` (completion-path counters) to the console.
unsafe fn dump_fence_stats(tag: &[u8]) {
    let f = open(b"/proc/drm/fence_stats\0".as_ptr(), 0);
    if f < 0 { out(b"  fence_stats: unavailable\n"); return; }
    let mut buf = [0u8; 1024];
    let n = read(f, buf.as_mut_ptr() as *mut c_void, buf.len());
    close(f);
    if n <= 0 { return; }
    out(b"  [fence_stats "); out(tag); out(b"]\n");
    for line in buf[..n as usize].split(|&c| c == b'\n') {
        if line.is_empty() { continue; }
        out(b"    "); out(line); out(b"\n");
    }
}

/// `poll_in_ready` with a deadline: does `fd` become readable within
/// `timeout_ms`? This is `sim_syncobj_wait`'s shape — the same `poll(POLLIN)`,
/// given time — and the honest question for a fence that is only signalled
/// when the host retires the work.
unsafe fn poll_in_within(fd: c_int, timeout_ms: c_int) -> bool {
    let mut p = PollFd { fd, events: POLLIN, revents: 0 };
    poll(&mut p as *mut PollFd, 1, timeout_ms) == 1 && (p.revents & POLLIN) != 0
}

/// SIMULATE_SYNCOBJ: the out-fence fd Mesa's venus backend demands.
///
/// WHY THIS PHASE EXISTS, AND WHAT EACH SUBTEST WOULD CATCH.
///
/// Mesa 25.3.6 compiles SIMULATE_SYNCOBJ/SIMULATE_SUBMIT unconditionally. Two
/// code paths matter and they are coupled:
///
///   * `sim_syncobj_create` (:145) probes once per process with a zero-size,
///     zero-command execbuffer carrying FENCE_FD_OUT, and requires `ret == 0 &&
///     fence_fd >= 0`. A kernel that refuses it disables every
///     `vn_renderer_sync`, which is how `vn_ring_destroy`'s ring-teardown
///     submit gets skipped — a host-side ring leaked per Venus instance.
///   * `sim_submit` (:517) sets FENCE_FD_OUT whenever `batch->sync_count != 0`
///     and then unconditionally `close(args.fence_fd)`. `args` is a designated
///     initialiser, so an unwritten `fence_fd` is **0**: `close(0)` — the
///     process's stdin. That path is reachable only once the probe succeeds, so
///     the two halves must be right together or not at all.
///
/// EVERY SUBTEST BELOW IS ONE OF TWO KINDS, AND THEY ARE LABELLED:
///
///   [GUARD]      fails against a kernel without this fix. The hazard window is
///                open on such a kernel — it refuses the probe outright and
///                never writes `fence_fd` on any path — so these cannot pass
///                vacuously.
///   [NON-REGR]   passes on both. Present to pin behaviour the fix must NOT
///                change (no fd when none was asked for; malformed requests
///                still refused). Not a guard, and not counted as one.
///
/// WHY THE REAL-SUBMIT SUBTESTS BELOW DO NOT SET `VIRTGPU_EXECBUF_RING_IDX`.
///
/// `sim_submit` sets it on every batch, so copying Mesa's flag word verbatim is
/// the obvious thing to do. It hangs, and the reason is about the STREAM, not
/// the flag. This file's command stream is 32 zero bytes — not a dispatchable
/// Venus stream; the host says so out loud (`vkr: submit_cmd:
/// vn_dispatch_command failed` / `failed to dispatch context op 5`). With
/// RING_IDX the guest sets `VIRTIO_GPU_FLAG_INFO_RING_IDX`, which makes the host
/// retire the completion fence through the *renderer context*
/// (`virgl_renderer_context_create_fence`) instead of the global timeline
/// (`virgl_renderer_create_fence`). A context whose dispatch just failed never
/// retires it, the SUBMIT_3D descriptor is never returned, and
/// `VirtioGpu::submit` spins out to `[GPU] control-queue TIMEOUT, cmd=0x207`.
/// Unringed, the fence lands on the global timeline and retires whatever the
/// host made of the bytes — which is why every other synthetic submission in
/// this file (phases 3 and 5) is unringed too.
///
/// Ring 0 is NOT the variable, and this is not a hole in the coverage of Mesa's
/// real flag word: `vn_renderer_submit_simple_sync` (vn_renderer_util.c:24)
/// submits with `ring_idx = 0 /* CPU ring */` AND `sync_count = 1` — i.e.
/// literally `RING_IDX | FENCE_FD_OUT` over a real stream — on every
/// `vkDestroyInstance`, and that submission completes with no timeout. `vktest`,
/// `vkrender` and `vkswap` in the same suite are the coverage for the ringed
/// variant. What is asserted below is the *fd contract*, which `sys_ioctl`
/// decides from FENCE_FD_OUT alone; it never reads `ring_idx`, so dropping the
/// flag removes nothing from the must-fail-unpatched argument (the unpatched
/// kernel writes offset 28 on no path at all, ringed or not).
///
/// Submissions that are REFUSED BEFORE REACHING THE HOST keep the flag, because
/// there it is free and pins that the refusal is flag-independent: the probe
/// (answered by the fence-only early return and never submitted), the
/// bad-BO-handle submissions (refused at `bo_handles` validation) and the
/// half-zero shapes.
///
/// Deliberately NOT tested: the literal `close(args.fence_fd)` consequence, by
/// closing fd 0 and probing it. `sys_fcntl` answers F_GETFD for fd <= 2 from a
/// constant without consulting the fd table (kernel/src/syscall.rs), so that
/// probe would report "stdin fine" either way — a guard that cannot fail. The
/// property is asserted directly instead: `fence_fd >= 3` on success and `== -1`
/// on failure means `close(fence_fd)` can never name a stdio descriptor.
unsafe fn phase7_simulate_syncobj(fd: c_int) -> i32 {
    let mut failures = 0i32;
    out(b"-- phase 7: SIMULATE_SYNCOBJ out-fence fd --\n");

    // Not a valid Venus stream; as everywhere else in this file, the assertion
    // is about the guest-side ioctl contract, not about host execution.
    let stream: [u32; 8] = [0; 8];

    // ── 1. The probe, byte-for-byte as sim_syncobj_create issues it ──────────
    // [GUARD] An unpatched kernel returns EINVAL from
    // `exec.command == 0 || exec.size == 0` and leaves fence_fd at the seed.
    let mut probe = exec_req(EXECBUF_RING_IDX | EXECBUF_FENCE_FD_OUT, &[], &[], 0);
    let rc = ioctl(fd, DRM_IOCTL_VIRTGPU_EXECBUFFER, &mut probe as *mut _);
    if !report(b"phase7_syncobj_probe_accepted", rc == 0) { failures += 1; }

    // [GUARD] The seed is 0 — Mesa's own initial value — so this fails on an
    // unpatched kernel *and* states the safety property: never a stdio fd.
    let probe_fd = probe.fence_fd;
    if !report(b"phase7_syncobj_probe_fence_fd_written", probe_fd >= 3) { failures += 1; }

    // [GUARD] Guarded on `probe_fd >= 3` so an unpatched kernel fails here
    // without this test ever polling fd 0. The probe's fence is "everything
    // submitted so far on this open"; with asynchronous submission that may
    // still be in flight, so give it the time a real waiter would.
    let signalled = probe_fd >= 3 && poll_in_within(probe_fd, 2000);
    if !report(b"phase7_syncobj_probe_fd_signalled", signalled) { failures += 1; }

    // [GUARD] `sim_syncobj_submit`/`sim_syncobj_export` reach the fd only
    // through `os_dupfd_cloexec`, and the dup must alias the same signalled
    // object — otherwise every wait on a simulated syncobj would hang.
    let mut dup_ok = false;
    if probe_fd >= 3 {
        let d = fcntl(probe_fd, F_DUPFD_CLOEXEC, 3 as c_int);
        dup_ok = d >= 3 && d != probe_fd && poll_in_ready(d);
        if d >= 3 { close(d); }
    }
    if !report(b"phase7_syncobj_probe_fd_dupable", dup_ok) { failures += 1; }
    if probe_fd >= 3 { close(probe_fd); }

    // ── 2. The sim_submit shape: a REAL stream plus FENCE_FD_OUT ─────────────
    // [GUARD] This is the subtest that denies `close(0)`. An unpatched kernel
    // ACCEPTS this ioctl (the stream is non-empty, so nothing refuses it) and
    // still leaves fence_fd at the 0 it came in with — which is exactly the
    // value Mesa then passes to close(). rc == 0 with fence_fd >= 3 is the only
    // combination under which `sim_submit` is safe.
    //
    // Unringed on purpose: this submission has to reach the host and complete,
    // and our stream is not dispatchable. See the RING_IDX paragraph above.
    let mut sub = exec_req(EXECBUF_FENCE_FD_OUT, &stream, &[], 0);
    let rc = ioctl(fd, DRM_IOCTL_VIRTGPU_EXECBUFFER, &mut sub as *mut _);
    let sub_ok = rc == 0 && sub.fence_fd >= 3;
    if !report(b"phase7_submit_fence_fd_out_written", sub_ok) { failures += 1; }
    let first_fd = sub.fence_fd;
    if first_fd >= 3 {
        if !report(b"phase7_submit_fence_fd_signalled", poll_in_within(first_fd, 2000)) {
            failures += 1;
        }
        close(first_fd);
    } else if !report(b"phase7_submit_fence_fd_signalled", false) {
        failures += 1;
    }

    // ── 2b. The fence is a FENCE: unsignalled until the host retires it ─────
    // Submission is asynchronous (the ioctl returns at the ring kick), so an
    // out-fence minted pre-signalled would tell `vkWaitForFences` the work is
    // done while the GPU still runs it. Four fenced submissions back to back:
    // QEMU retires a fence from its 10 ms fence poll at the earliest, the
    // ioctls return in microseconds, so the fds must NOT be readable on return
    // — asserted as "at least one of the four", which is the strongest claim
    // that survives a host answering faster than the ioctl chain — and every
    // one must become readable once the host has answered.
    // The fence-hold knob makes "pending at return" deterministic on every
    // arch/accelerator: retirements are parked until released.
    let held = fence_hold(true);
    let mut fds = [-1i32; 4];
    let mut pending_at_return = 0;
    let mut minted = 0;
    for slot in fds.iter_mut() {
        let mut e = exec_req(EXECBUF_FENCE_FD_OUT, &stream, &[], 0);
        if ioctl(fd, DRM_IOCTL_VIRTGPU_EXECBUFFER, &mut e as *mut _) == 0 && e.fence_fd >= 3 {
            *slot = e.fence_fd;
            minted += 1;
            if !poll_in_ready(e.fence_fd) { pending_at_return += 1; }
        }
    }
    if !report(b"phase7_fence_fd_minted_x4", minted == 4) { failures += 1; }
    // Held: all four must be pending, and stay so for 50 ms (nothing may
    // signal an out-fence the host has not retired).
    let still_pending = held && fds.iter().all(|&f| f >= 3 && !poll_in_within(f, 50));
    let hold_released = fence_hold(false);
    if !report(b"phase7_fence_fd_unsignalled_at_return",
               held && hold_released && pending_at_return == 4 && still_pending) {
        failures += 1;
    }
    let mut all_signalled = minted == 4;
    for &f in fds.iter() {
        if f >= 3 {
            if !poll_in_within(f, 2000) { all_signalled = false; }
            close(f);
        }
    }
    if !report(b"phase7_fence_fd_signals_within_2s", all_signalled) { failures += 1; }

    let mut ud_start = u64::MAX;
    // ── 2b. Out-of-order retirement: the newer fence signals while the older is held ──
    // Park two fences, release only the NEWER one: its out-fence must signal at
    // once while the older stays pending (the lock-free retired-ahead path),
    // then the older signals when released. Counters must show the ahead
    // retirement and the unlock drains.
    {
        let ra0 = fence_stat(b"retired_ahead");
        let ud0 = fence_stat(b"unlock_drains");
        let held2 = fence_hold_mode(1);
        let mut ea = exec_req(EXECBUF_FENCE_FD_OUT, &stream, &[], 0);
        let mut eb = exec_req(EXECBUF_FENCE_FD_OUT, &stream, &[], 0);
        let oka = ioctl(fd, DRM_IOCTL_VIRTGPU_EXECBUFFER, &mut ea as *mut _) == 0 && ea.fence_fd >= 3;
        let okb = ioctl(fd, DRM_IOCTL_VIRTGPU_EXECBUFFER, &mut eb as *mut _) == 0 && eb.fence_fd >= 3;
        let mut both_pending = false;
        let mut newer_signals = false;
        let mut older_held = false;
        let mut older_signals = false;
        if held2 && oka && okb {
            both_pending = !poll_in_within(ea.fence_fd, 50) && !poll_in_within(eb.fence_fd, 50);
            let rel = fence_hold_mode(2);
            newer_signals = rel && poll_in_within(eb.fence_fd, 1000);
            older_held = !poll_in_within(ea.fence_fd, 100);
        }
        let rel_all = fence_hold_mode(0);
        if oka { older_signals = poll_in_within(ea.fence_fd, 2000); }
        if oka { close(ea.fence_fd); }
        if okb { close(eb.fence_fd); }
        let ra1 = fence_stat(b"retired_ahead");
        let ud1 = fence_stat(b"unlock_drains");
        out(b"  7b: held="); out_u64(held2 as u64); out(b" oka="); out_u64(oka as u64); out(b" okb="); out_u64(okb as u64);
        out(b" both_pending="); out_u64(both_pending as u64); out(b" newer="); out_u64(newer_signals as u64);
        out(b" older_held="); out_u64(older_held as u64); out(b" ra "); out_u64(ra0); out(b"->"); out_u64(ra1);
        out(b" ud "); out_u64(ud0); out(b"->"); out_u64(ud1); out(b"\n");
        if !report(b"phase7b_reverse_release_newer_signals_first",
                   held2 && oka && okb && both_pending && newer_signals && older_held) {
            failures += 1;
        }
        if !report(b"phase7b_reverse_release_older_signals_on_release", rel_all && older_signals) {
            failures += 1;
        }
        if !report(b"phase7b_retired_ahead_counted", ra0 != u64::MAX && ra1 > ra0) {
            failures += 1;
        }
        ud_start = ud0;
    }

    // ── 2c. Deep retired-ahead: a stalled fence never refuses work ───────────
    // Hold ONE fence and retire well over the old table limit (768 = 3 x queue)
    // of fenced submissions behind it. Every submit must SUCCEED (the table
    // grows; nothing is refused with EIO), the held fence must stay unsignalled
    // throughout, then signal on release. Counters: peak depth and growth count.
    {
        let cap0 = fence_stat(b"ahead_cap");
        let growths0 = fence_stat(b"ahead_growths");
        let refused0 = fence_stat(b"submit_refused");
        let dropped0 = fence_stat(b"ahead_dropped");
        let target: u64 = if cap0 != u64::MAX && cap0 + 512 > 2000 { cap0 + 512 } else { 2000 };
        let held3 = fence_hold_mode(3);
        let mut eh = exec_req(EXECBUF_FENCE_FD_OUT, &stream, &[], 0);
        let okh = ioctl(fd, DRM_IOCTL_VIRTGPU_EXECBUFFER, &mut eh as *mut _) == 0 && eh.fence_fd >= 3;
        // Syncobj path: the stalled fence imported into a syncobj must read ETIME the whole time.
        let sh7c = if okh { syncobj_from_sync_file(fd, eh.fence_fd) } else { 0 };
        let mut ok_n = 0u64;
        let mut fails = 0u64;
        let mut early = false;
        if held3 && okh {
            while ok_n + fails < target && fails < 16 {
                let mut e = exec_req(EXECBUF_FENCE_FD_OUT, &stream, &[], 0);
                if ioctl(fd, DRM_IOCTL_VIRTGPU_EXECBUFFER, &mut e as *mut _) == 0 && e.fence_fd >= 3 {
                    close(e.fence_fd);
                    ok_n += 1;
                } else {
                    fails += 1;
                }
                if ok_n % 256 == 0 && poll_in_ready(eh.fence_fd) { early = true; break; }
            }
        }
        let peak = fence_stat(b"ahead_peak");
        let growths1 = fence_stat(b"ahead_growths");
        let still_held = okh && !early && !poll_in_within(eh.fence_fd, 100);
        let dropped1 = fence_stat(b"ahead_dropped");
        let refused1 = fence_stat(b"submit_refused");
        let sh_still = sh7c != 0 && syncobj_wait_ms(fd, sh7c, 100) == 62;
        let rel = fence_hold_mode(0);
        let signals = okh && poll_in_within(eh.fence_fd, 2000);
        let sh_signals = sh7c != 0 && syncobj_wait_ms(fd, sh7c, 2000) == 0;
        if okh { close(eh.fence_fd); }
        // Healthy again once the floor caught up.
        let mut ea = exec_req(EXECBUF_FENCE_FD_OUT, &stream, &[], 0);
        let again = ioctl(fd, DRM_IOCTL_VIRTGPU_EXECBUFFER, &mut ea as *mut _) == 0 && ea.fence_fd >= 3
            && poll_in_within(ea.fence_fd, 2000);
        if ea.fence_fd >= 3 { close(ea.fence_fd); }
        out(b"  7c: held3="); out_u64(held3 as u64); out(b" okh="); out_u64(okh as u64); out(b" ok_n="); out_u64(ok_n);
        out(b" fails="); out_u64(fails); out(b" target="); out_u64(target); out(b" still_held="); out_u64(still_held as u64);
        out(b" peak="); out_u64(peak); out(b" growths "); out_u64(growths0); out(b"->"); out_u64(growths1);
        out(b" cap0="); out_u64(cap0); out(b" refused "); out_u64(refused0); out(b"->"); out_u64(refused1);
        out(b" dropped "); out_u64(dropped0); out(b"->"); out_u64(dropped1); out(b"\n");
        if !report(b"phase7c_deep_retired_ahead_all_submits_succeed",
                   held3 && okh && ok_n == target && fails == 0 && refused1 == refused0 && dropped1 == dropped0) {
            failures += 1;
        }
        if !report(b"phase7c_deep_stalled_fence_stays_pending", still_held && peak != u64::MAX && peak >= target - 64) {
            failures += 1;
        }
        if !report(b"phase7c_deep_table_grew", growths0 != u64::MAX && growths1 > growths0) {
            failures += 1;
        }
        if !report(b"phase7c_deep_stalled_fence_signals_on_release", rel && signals && again) {
            failures += 1;
        }
        if !report(b"phase7c_syncobj_stalled_fence_etime_while_stalled", still_held && sh_still) {
            failures += 1;
        }
        if !report(b"phase7c_syncobj_signals_on_release", rel && sh_signals) {
            failures += 1;
        }
    }

    // ── 2d. Per-context fence timelines: a stalled context holds back only itself ──
    // Two opens (two contexts), each submitting a real, dispatchable Venus
    // command (vkEnumerateInstanceVersion, no reply) on ring 0, which is what
    // puts a fence on the context's own timeline (host retires it via the
    // renderer context; a non-dispatchable stream would never retire). Hold the FIRST context's fence (knob mode 4: park only the
    // first per-context-timeline fence); the OTHER context's fences, submitted
    // afterwards, must signal promptly while the stalled one stays pending,
    // and the stalled one signals on release.
    {
        let tl0 = fence_stat(b"tl_fences");
        let fa = open(b"/dev/dri/card0\0".as_ptr(), O_RDWR);
        let fb = open(b"/dev/dri/card0\0".as_ptr(), O_RDWR);
        let inited = fa >= 0 && fb >= 0 && ctx_init_venus(fa) && ctx_init_venus(fb);
        let distinct = inited && ctx_id(fa) != ctx_id(fb);
        let mut held4 = false;
        let mut oka = false;
        let mut okb = 0u32;
        let mut b_signalled = 0u32;
        let mut a_pending_after = false;
        let mut a_signals = false;
        // vkEnumerateInstanceVersion, 16 bytes: cmd_type, cmd_flags, then the
        // out pApiVersion as a simple-pointer marker (u64 1). The output value
        // itself is not sent (Mesa's vn_encode_vkEnumerateInstanceVersion).
        let vstream: [u32; 4] = [188, 0, 1, 0];
        let mut ea = exec_req(EXECBUF_FENCE_FD_OUT | EXECBUF_RING_IDX, &vstream, &[], 0);
        if distinct {
            held4 = fence_hold_mode(4);
            oka = ioctl(fa, DRM_IOCTL_VIRTGPU_EXECBUFFER, &mut ea as *mut _) == 0 && ea.fence_fd >= 3;
            // A fresh context per submission. With the correct 16-byte stream
            // (checked against Mesa's vn_encode_vkEnumerateInstanceVersion) the
            // host still retires only the FIRST ringed fence of a bare Venus
            // context (no VkInstance/ring/queue timeline): the 2nd and later,
            // on any ring, never answer. Host behaviour, unrelated to the
            // guest timelines (the guest sends distinct ids per timeline).
            // fb itself submits once as well.
            for k in 0..4 {
                let fx = if k == 0 { fb } else { open(b"/dev/dri/card0\0".as_ptr(), O_RDWR) };
                if fx < 0 || (k != 0 && !ctx_init_venus(fx)) { if k != 0 && fx >= 0 { close(fx); } continue; }
                let mut eb = exec_req(EXECBUF_FENCE_FD_OUT | EXECBUF_RING_IDX, &vstream, &[], 0);
                if ioctl(fx, DRM_IOCTL_VIRTGPU_EXECBUFFER, &mut eb as *mut _) == 0 && eb.fence_fd >= 3 {
                    okb += 1;
                    if poll_in_within(eb.fence_fd, 1000) { b_signalled += 1; }
                    close(eb.fence_fd);
                }
                if k != 0 { close(fx); }
            }
            a_pending_after = oka && !poll_in_within(ea.fence_fd, 100);
        }
        let rel = fence_hold_mode(0);
        if oka { a_signals = poll_in_within(ea.fence_fd, 8000); close(ea.fence_fd); }
        if fa >= 0 { close(fa); }
        if fb >= 0 { close(fb); }
        let tl1 = fence_stat(b"tl_fences");
        out(b"  7d: distinct="); out_u64(distinct as u64); out(b" held4="); out_u64(held4 as u64);
        out(b" oka="); out_u64(oka as u64); out(b" okb="); out_u64(okb as u64);
        out(b" b_signalled="); out_u64(b_signalled as u64); out(b" a_pending="); out_u64(a_pending_after as u64);
        out(b" tl_fences "); out_u64(tl0); out(b"->"); out_u64(tl1); out(b"\n");
        if !report(b"phase7d_timelines_two_contexts_stalled_one_other_signals",
                   distinct && held4 && oka && okb == 4 && b_signalled == 4 && a_pending_after) {
            failures += 1;
        }
        if !report(b"phase7d_timelines_stalled_context_signals_on_release", rel && a_signals) {
            failures += 1;
        }
        if !report(b"phase7d_timelines_per_context_ids_used", tl0 != u64::MAX && tl1 >= tl0 + 5) {
            failures += 1;
        }
    }

    // ── 2e. Rings of ONE context are separate timelines ────────────────────
    // A context with two rings: the first ringed fence (ring 0) is held, a
    // ring-1 fence of the same context must still signal, and ring 0 signals
    // on release (Linux keys fence contexts per (context, ring)).
    {
        let vstream: [u32; 4] = [188, 0, 1, 0];
        let mut inited = false;
        let mut held = false;
        let mut ok0 = false;
        let mut ok1 = false;
        let mut r1_signals = false;
        let mut r0_pending = false;
        let mut r0_signals = false;
        let mut rel = false;
        // The host retires only the FIRST fence of a bare Venus context (see 7d):
        // ring 1's fence retires only if it reaches the host before ring 0's has
        // been answered, a race the slower TCG guest loses about half the time.
        // So the pair is retried on a fresh context (up to 6 attempts); the
        // guest-side assertion (ring 1 signals while ring 0 is held) must hold
        // in at least one attempt.
        for _attempt in 0..6 {
            let fa = open(b"/dev/dri/card0\0".as_ptr(), O_RDWR);
            inited = fa >= 0 && ctx_init_venus_rings(fa, 2);
            held = false; ok0 = false; ok1 = false; r1_signals = false; r0_pending = false; r0_signals = false;
            let mut e0 = exec_req(EXECBUF_FENCE_FD_OUT | EXECBUF_RING_IDX, &vstream, &[], 0);
            let mut e1 = exec_req(EXECBUF_FENCE_FD_OUT | EXECBUF_RING_IDX, &vstream, &[], 0);
            e1.ring_idx = 1;
            if inited {
                held = fence_hold_mode(4);
                ok0 = ioctl(fa, DRM_IOCTL_VIRTGPU_EXECBUFFER, &mut e0 as *mut _) == 0 && e0.fence_fd >= 3;
                ok1 = ioctl(fa, DRM_IOCTL_VIRTGPU_EXECBUFFER, &mut e1 as *mut _) == 0 && e1.fence_fd >= 3;
                r1_signals = ok1 && poll_in_within(e1.fence_fd, 1500);
                r0_pending = ok0 && !poll_in_within(e0.fence_fd, 100);
            }
            rel = fence_hold_mode(0);
            if ok0 { r0_signals = poll_in_within(e0.fence_fd, 2000); close(e0.fence_fd); }
            if ok1 { close(e1.fence_fd); }
            if fa >= 0 { close(fa); }
            if inited && held && ok0 && ok1 && r1_signals && r0_pending && rel && r0_signals { break; }
        }
        out(b"  7e: inited="); out_u64(inited as u64); out(b" held="); out_u64(held as u64);
        out(b" ok0="); out_u64(ok0 as u64); out(b" ok1="); out_u64(ok1 as u64);
        out(b" r1_signals="); out_u64(r1_signals as u64); out(b" r0_pending="); out_u64(r0_pending as u64); out(b"\n");
        if !report(b"phase7e_rings_of_one_context_independent",
                   inited && held && ok0 && ok1 && r1_signals && r0_pending) {
            failures += 1;
        }
        if !report(b"phase7e_held_ring_signals_on_release", rel && r0_signals) { failures += 1; }
    }

    // ── 2f. Per-timeline watchdog: one stuck context is written off alone ───
    // Context A's first ringed fence is held past the watchdog's 10 s limit
    // (hold mode 4 parks it up to 20 s) while context B keeps submitting and
    // being answered. A's fence must be written off by the watchdog (its fd
    // signals while the hold is still on) without the host being declared
    // hung, and B must be unaffected throughout (no EAGAIN, every fence signals).
    {
        let vstream: [u32; 4] = [188, 0, 1, 0];
        let wo0 = fence_stat(b"ctx_lost");
        let hung0 = fence_stat(b"hangs");
        let fa = open(b"/dev/dri/card0\0".as_ptr(), O_RDWR);
        let inited = fa >= 0 && ctx_init_venus(fa);
        let mut held = false;
        let mut oka = false;
        let mut b_ok = 0u32;
        let mut b_sig = 0u32;
        let mut b_ok2 = 0u32;
        let mut b_sig2 = 0u32;
        let mut a_early = false;
        let mut ea = exec_req(EXECBUF_FENCE_FD_OUT | EXECBUF_RING_IDX, &vstream, &[], 0);
        let fb1 = |ok: &mut u32, sig: &mut u32| {
            // Fresh context per fence (see 7d: one fence per bare context).
            let fx = open(b"/dev/dri/card0\0".as_ptr(), O_RDWR);
            if fx >= 0 && ctx_init_venus(fx) {
                let mut eb = exec_req(EXECBUF_FENCE_FD_OUT | EXECBUF_RING_IDX, &vstream, &[], 0);
                if ioctl(fx, DRM_IOCTL_VIRTGPU_EXECBUFFER, &mut eb as *mut _) == 0 && eb.fence_fd >= 3 {
                    *ok += 1;
                    if poll_in_within(eb.fence_fd, 4000) { *sig += 1; }
                    close(eb.fence_fd);
                }
            }
            if fx >= 0 { close(fx); }
        };
        if inited {
            held = fence_hold_mode(4);
            oka = ioctl(fa, DRM_IOCTL_VIRTGPU_EXECBUFFER, &mut ea as *mut _) == 0 && ea.fence_fd >= 3;
            // B traffic every 1.8 s while A ages (the host is never silent), then
            // wait for the watchdog to write A off (10 s after it was parked),
            // then one more B fence with the hold still on.
            for _ in 0..5 {
                fb1(&mut b_ok, &mut b_sig);
                poll(core::ptr::null_mut(), 0, 1800);
            }
            // The host is alive, so A's context is LOST but A's fence must NOT
            // signal early (Linux: a fence signals only when the host answers).
            a_early = oka && !poll_in_within(ea.fence_fd, 8000);
            fb1(&mut b_ok2, &mut b_sig2);
        }
        let wo1 = fence_stat(b"ctx_lost");
        let hung1 = fence_stat(b"hangs");
        let hung_now = fence_stat(b"hung_now");
        // Guilty-context semantics: A's fence reports an error, A's context is
        // LOST (ringed submit -> ECANCELED), other contexts keep working, and a
        // context created after A is gone (its id recycled) is not LOST.
        let a_status = if oka { sync_file_status(ea.fence_fd) } else { 0 };
        let mut lost_ret = 0;
        let mut lost_errno = 0;
        if inited {
            let mut e2 = exec_req(EXECBUF_FENCE_FD_OUT | EXECBUF_RING_IDX, &vstream, &[], 0);
            lost_ret = ioctl(fa, DRM_IOCTL_VIRTGPU_EXECBUFFER, &mut e2 as *mut _);
            lost_errno = *__errno_location();
            if lost_ret == 0 && e2.fence_fd >= 3 { close(e2.fence_fd); }
        }
        let a_still_pending = oka && !poll_in_ready(ea.fence_fd);
        // Linux: a syncobj wait on the stuck (written-off context's) fence stays ETIME, NOWAIT and timed.
        let a_sh = if oka { syncobj_from_sync_file(fa, ea.fence_fd) } else { 0 };
        let a_wait_now = if a_sh != 0 { syncobj_wait_now(fa, a_sh) } else { -1 };
        let a_wait_50ms = if a_sh != 0 { syncobj_wait_ms(fa, a_sh, 50) } else { -1 };
        let a_ctx = if inited { ctx_id(fa) } else { 0 };
        let rel = fence_hold_mode(0);
        // Releasing the hold lets the host answer: the fence signals normally.
        let a_signals_on_release = oka && poll_in_within(ea.fence_fd, 4000);
        // Positive control: the same syncobj reports 0 once the fence signalled.
        let a_wait_ctl = if a_sh != 0 { syncobj_wait_ms(fa, a_sh, 1000) } else { -1 };
        if fa >= 0 { close(fa); }
        // The app is gone and its context id is free: recycle it (the next
        // contexts reuse the lowest free ids) while A's out-fence fd is still
        // held by "another process". The error is per fence, so it survives.
        let mut c_ok = 0u32;
        let mut c_sig = 0u32;
        let fc = open(b"/dev/dri/card0\0".as_ptr(), O_RDWR);
        let mut c_reused = false;
        if fc >= 0 && ctx_init_venus(fc) {
            c_reused = a_ctx != 0 && ctx_id(fc) == a_ctx;
            let mut eb = exec_req(EXECBUF_FENCE_FD_OUT | EXECBUF_RING_IDX, &vstream, &[], 0);
            if ioctl(fc, DRM_IOCTL_VIRTGPU_EXECBUFFER, &mut eb as *mut _) == 0 && eb.fence_fd >= 3 {
                c_ok += 1;
                if poll_in_within(eb.fence_fd, 4000) { c_sig += 1; }
                close(eb.fence_fd);
            }
        }
        if fc >= 0 { close(fc); }
        if oka { close(ea.fence_fd); }
        out(b"  7f: a_status="); out_u64((a_status as i64 + 1_000_000) as u64);
        out(b" lost_ret="); out_u64(lost_ret as i64 as u64); out(b" errno="); out_u64(lost_errno as u64);
        out(b" recycled_ok="); out_u64(c_ok as u64); out(b" sig="); out_u64(c_sig as u64); out(b"\n");
        if !report(b"phase7f_stuck_fence_stays_pending_no_error", oka && a_still_pending && status_pending_ok(a_status)) {
            failures += 1;
        }
        if !report(b"phase7f_stuck_fence_signals_on_release", a_signals_on_release) { failures += 1; }
        out(b"  7f: syncobj="); out_u64(a_sh as u64); out(b" now="); out_u64(a_wait_now as i64 as u64);
        out(b" t50="); out_u64(a_wait_50ms as i64 as u64); out(b" ctl="); out_u64(a_wait_ctl as i64 as u64); out(b"\n");
        if !report(b"phase7f_syncobj_wait_stuck_fence_nowait_etime", a_sh != 0 && a_wait_now == 62) { failures += 1; }
        if !report(b"phase7f_syncobj_wait_stuck_fence_timed_etime", a_sh != 0 && a_wait_50ms == 62) { failures += 1; }
        if !report(b"phase7f_syncobj_wait_signalled_fence_ok", a_sh != 0 && a_wait_ctl == 0) { failures += 1; }
        if !report(b"phase7f_lost_context_submit_is_ecanceled", inited && lost_ret != 0 && lost_errno == 125) {
            failures += 1;
        }
        if !report(b"phase7f_recycled_context_not_lost", c_reused && c_ok == 1 && c_sig == 1) {
            failures += 1;
        }
        out(b"  7f: held="); out_u64(held as u64); out(b" oka="); out_u64(oka as u64);
        out(b" b_ok="); out_u64(b_ok as u64); out(b" b_sig="); out_u64(b_sig as u64);
        out(b" after_ok="); out_u64(b_ok2 as u64); out(b" after_sig="); out_u64(b_sig2 as u64);
        out(b" a_written_off="); out_u64(a_early as u64);
        out(b" written_off "); out_u64(wo0); out(b"->"); out_u64(wo1);
        out(b" hangs "); out_u64(hung0); out(b"->"); out_u64(hung1); out(b" hung_now="); out_u64(hung_now); out(b"\n");
        if !report(b"phase7f_watchdog_stuck_context_written_off_during_hold",
                   inited && held && oka && a_early && wo0 != u64::MAX && wo1 >= wo0 + 1) {
            failures += 1;
        }
        if !report(b"phase7f_watchdog_other_context_unaffected",
                   b_ok == 5 && b_sig == 5 && b_ok2 == 1 && b_sig2 == 1 && hung_now == 0 && rel) {
            failures += 1;
        }
    }

    // ── 2f2. Host never answers the in-flight fence (production path) ──────
    // Same as 2f, but knob mode 5 swallows the host's reply to A's fence, so
    // the chain is really still in flight (not parked by the kernel). A's
    // context must go LOST (ringed submit ECANCELED), its fence must stay
    // pending (no early signal), and other contexts must be unaffected.
    {
        let vstream: [u32; 4] = [188, 0, 1, 0];
        let lost0 = fence_stat(b"ctx_lost");
        let fa = open(b"/dev/dri/card0\0".as_ptr(), O_RDWR);
        let inited = fa >= 0 && ctx_init_venus(fa);
        let mut held = false;
        let mut oka = false;
        let mut b_ok = 0u32;
        let mut b_sig = 0u32;
        let mut a_early = true;
        let mut ea = exec_req(EXECBUF_FENCE_FD_OUT | EXECBUF_RING_IDX, &vstream, &[], 0);
        if inited {
            held = fence_hold_mode(5);
            oka = ioctl(fa, DRM_IOCTL_VIRTGPU_EXECBUFFER, &mut ea as *mut _) == 0 && ea.fence_fd >= 3;
            for _ in 0..5 {
                let fx = open(b"/dev/dri/card0\0".as_ptr(), O_RDWR);
                if fx >= 0 && ctx_init_venus(fx) {
                    let mut eb = exec_req(EXECBUF_FENCE_FD_OUT | EXECBUF_RING_IDX, &vstream, &[], 0);
                    if ioctl(fx, DRM_IOCTL_VIRTGPU_EXECBUFFER, &mut eb as *mut _) == 0 && eb.fence_fd >= 3 {
                        b_ok += 1;
                        if poll_in_within(eb.fence_fd, 4000) { b_sig += 1; }
                        close(eb.fence_fd);
                    }
                }
                if fx >= 0 { close(fx); }
                poll(core::ptr::null_mut(), 0, 1800);
            }
            a_early = oka && poll_in_within(ea.fence_fd, 8000);
        }
        let lost1 = fence_stat(b"ctx_lost");
        let mut lost_ret = 0;
        let mut lost_errno = 0;
        if inited {
            let mut e2 = exec_req(EXECBUF_FENCE_FD_OUT | EXECBUF_RING_IDX, &vstream, &[], 0);
            lost_ret = ioctl(fa, DRM_IOCTL_VIRTGPU_EXECBUFFER, &mut e2 as *mut _);
            lost_errno = *__errno_location();
            if lost_ret == 0 && e2.fence_fd >= 3 { close(e2.fence_fd); }
        }
        let a_pending = oka && !poll_in_ready(ea.fence_fd);
        let a_status = if oka { sync_file_status(ea.fence_fd) } else { 0 };
        let rel = fence_hold_mode(0);
        if oka { close(ea.fence_fd); }
        if fa >= 0 { close(fa); }
        out(b"  7f2: held="); out_u64(held as u64); out(b" oka="); out_u64(oka as u64);
        out(b" b="); out_u64(b_ok as u64); out(b"/"); out_u64(b_sig as u64);
        out(b" early="); out_u64(a_early as u64); out(b" status="); out_u64((a_status as i64 + 1_000_000) as u64);
        out(b" lost "); out_u64(lost0); out(b"->"); out_u64(lost1);
        out(b" ret="); out_u64(lost_ret as i64 as u64); out(b" errno="); out_u64(lost_errno as u64); out(b"\n");
        if !report(b"phase7f2_unanswered_fence_stays_pending",
                   inited && held && oka && !a_early && a_pending && status_pending_ok(a_status)) {
            failures += 1;
        }
        if !report(b"phase7f2_unanswered_context_lost_submit_ecanceled",
                   lost0 != u64::MAX && lost1 >= lost0 + 1 && lost_ret != 0 && lost_errno == 125) {
            failures += 1;
        }
        if !report(b"phase7f2_other_context_unaffected", b_ok == 5 && b_sig == 5 && rel) { failures += 1; }
    }

    // ── 2g. Whole-host-silent write-off does NOT mark the context lost ──────
    // One fence held past the 10 s limit while NOTHING else is answered: the
    // host looks silent (a host-wide stall that recovers), so the write-off
    // must not turn into a guilty-context verdict: no error status, no
    // ECANCELED on the next ringed submit.
    {
        let vstream: [u32; 4] = [188, 0, 1, 0];
        // Let the previous phase's last host answers (its hold release replays them) land
        // before the fence is submitted: the whole-host-silent verdict counts from the last
        // answer, and an answer racing the 10 s alive limit made this phase judge it guilty.
        poll(core::ptr::null_mut(), 0, 2000);
        let fa = open(b"/dev/dri/card0\0".as_ptr(), O_RDWR);
        let inited = fa >= 0 && ctx_init_venus(fa);
        let mut ea = exec_req(EXECBUF_FENCE_FD_OUT | EXECBUF_RING_IDX, &vstream, &[], 0);
        let mut oka = false;
        let mut a_wo = false;
        if inited {
            fence_hold_mode(4);
            oka = ioctl(fa, DRM_IOCTL_VIRTGPU_EXECBUFFER, &mut ea as *mut _) == 0 && ea.fence_fd >= 3;
            a_wo = oka && poll_in_within(ea.fence_fd, 18000);
        }
        let st = if oka { sync_file_status(ea.fence_fd) } else { -1 };
        let mut sub_errno = 0;
        if inited {
            let mut e2 = exec_req(EXECBUF_FENCE_FD_OUT | EXECBUF_RING_IDX, &vstream, &[], 0);
            let r = ioctl(fa, DRM_IOCTL_VIRTGPU_EXECBUFFER, &mut e2 as *mut _);
            sub_errno = if r == 0 { 0 } else { *__errno_location() };
            if r == 0 && e2.fence_fd >= 3 { close(e2.fence_fd); }
        }
        fence_hold_mode(0);
        if oka { close(ea.fence_fd); }
        if fa >= 0 { close(fa); }
        out(b"  7g: a_written_off="); out_u64(a_wo as u64); out(b" status="); out_u64((st as i64 + 1_000_000) as u64);
        out(b" submit_errno="); out_u64(sub_errno as u64); out(b"\n");
        if !report(b"phase7g_whole_host_silent_writeoff_not_guilty",
                   inited && oka && a_wo && sub_errno != 125) {
            failures += 1;
        }
        // Let the host answer again so later phases start from a healthy state.
        let mut c_ok = 0u32;
        let mut c_sig = 0u32;
        let fx = open(b"/dev/dri/card0\0".as_ptr(), O_RDWR);
        if fx >= 0 && ctx_init_venus(fx) {
            let mut eb = exec_req(EXECBUF_FENCE_FD_OUT | EXECBUF_RING_IDX, &vstream, &[], 0);
            if ioctl(fx, DRM_IOCTL_VIRTGPU_EXECBUFFER, &mut eb as *mut _) == 0 && eb.fence_fd >= 3 {
                c_ok += 1;
                if poll_in_within(eb.fence_fd, 4000) { c_sig += 1; }
                close(eb.fence_fd);
            }
        }
        if fx >= 0 { close(fx); }
        if !report(b"phase7g_host_recovers_after_silent_writeoff", c_ok == 1 && c_sig == 1) { failures += 1; }
    }

    // ── 7h. A destroyed context's fences stay pending until the host answers ─
    // Linux: a virtio_gpu_fence outlives its context; only the host's answer
    // (or a device reset) signals it. Knob mode 6 swallows the host's reply to
    // A's ringed fence and stashes it; mode 0 replays it.
    //   a) no close drain; A submits, its out-fence is exported to B's syncobj,
    //      A closes (context destroyed with the fence unanswered).
    //   b) 300 ms later the fence is still pending everywhere, one orphan, and
    //      nothing was abandoned or written off.
    //   c) C reuses the context id; its fences signal, A's stays pending, and
    //      past the alive limit C is not LOST.
    //   d) the stashed reply is replayed: A's fence signals, the orphan is
    //      reclaimed and the census returns to baseline.
    {
        let vstream: [u32; 4] = [188, 0, 1, 0];
        let ctl = open(b"/dev/dri/card0\0".as_ptr(), O_RDWR);
        let old_drain = if ctl >= 0 { ctx_drain_override(ctl, 0) } else { u64::MAX - 1 };
        let knob = old_drain != u64::MAX - 1;
        let base_inflight = ctrlq_stat(ctl, 3);
        let orph0 = ctrlq_stat(ctl, 7);
        let aband0 = ctrlq_stat(ctl, 2);
        let wo0 = ctrlq_stat(ctl, 8);
        let lost0 = ctrlq_stat(ctl, 9);
        let recl0 = ctrlq_stat(ctl, 1);
        let fa = open(b"/dev/dri/card0\0".as_ptr(), O_RDWR);
        let fb = open(b"/dev/dri/card0\0".as_ptr(), O_RDWR);
        let inited = fa >= 0 && ctx_init_venus(fa);
        let ida = if inited { ctx_id(fa) } else { 0 };
        let held = knob && fence_hold_mode(6);
        let mut ea = exec_req(EXECBUF_FENCE_FD_OUT | EXECBUF_RING_IDX, &vstream, &[], 0);
        let oka = inited && held
            && ioctl(fa, DRM_IOCTL_VIRTGPU_EXECBUFFER, &mut ea as *mut _) == 0 && ea.fence_fd >= 3;
        let sh = if oka && fb >= 0 { syncobj_from_sync_file(fb, ea.fence_fd) } else { 0 };
        if fa >= 0 { close(fa); }
        poll(core::ptr::null_mut(), 0, 300);
        // b)
        let b_poll = oka && !poll_in_ready(ea.fence_fd);
        // The out-fence eventfd is a sync file: it must import into a syncobj (sh != 0), no skip.
        let b_wait = sh != 0 && syncobj_wait_now(fb, sh) == 62;
        let orph1 = ctrlq_stat(ctl, 7);
        let b_cnt = orph1 == orph0.wrapping_add(1);
        let b_unch = ctrlq_stat(ctl, 2) == aband0 && ctrlq_stat(ctl, 8) == wo0;
        // c)
        let mut idc = 0u64;
        let mut c_ok = 0u32;
        let mut c_sig = 0u32;
        let mut c_ecanceled = false;
        let mut x_ok = 0u32;
        let mut c1_sig = false;
        let mut c3_sig = false;
        let mut x_sig = 0u32;
        let mut a_pending_c = oka;
        let fc = open(b"/dev/dri/card0\0".as_ptr(), O_RDWR);
        if oka && fc >= 0 && ctx_init_venus(fc) {
            idc = ctx_id(fc);
            // C: the first fence of the reused id's timeline signals while A's stays pending.
            let mut ec = exec_req(EXECBUF_FENCE_FD_OUT | EXECBUF_RING_IDX, &vstream, &[], 0);
            if ioctl(fc, DRM_IOCTL_VIRTGPU_EXECBUFFER, &mut ec as *mut _) == 0 && ec.fence_fd >= 3 {
                c_ok += 1;
                if poll_in_within(ec.fence_fd, 4000) { c_sig += 1; c1_sig = true; }
                close(ec.fence_fd);
            }
            // 15 rounds (>= 13.5 s of sleep alone) since C's first fence signalled,
            // past mode 6's 10 s alive limit even after C's answer refreshed the
            // timeline: other fresh contexts keep the host answering (never
            // "silent"), the orphan outlives the limit.
            for _ in 0..15 {
                let fx = open(b"/dev/dri/card0\0".as_ptr(), O_RDWR);
                if fx >= 0 && ctx_init_venus(fx) {
                    let mut ex = exec_req(EXECBUF_FENCE_FD_OUT | EXECBUF_RING_IDX, &vstream, &[], 0);
                    if ioctl(fx, DRM_IOCTL_VIRTGPU_EXECBUFFER, &mut ex as *mut _) == 0 && ex.fence_fd >= 3 {
                        x_ok += 1;
                        if poll_in_within(ex.fence_fd, 4000) { x_sig += 1; }
                        close(ex.fence_fd);
                    }
                }
                if fx >= 0 { close(fx); }
                if poll_in_ready(ea.fence_fd) { a_pending_c = false; }
                poll(core::ptr::null_mut(), 0, 900);
            }
            // C was never blamed for the orphan: a ringed submit is not ECANCELED. (No
            // out-fence: the host answers only the first fence of a fresh context's
            // ring, so a second one would stay in flight and skew the census.)
            let mut e3 = exec_req(EXECBUF_RING_IDX, &vstream, &[], 0);
            let r3 = ioctl(fc, DRM_IOCTL_VIRTGPU_EXECBUFFER, &mut e3 as *mut _);
            if r3 == 0 { c_ok += 1; c_sig += 1; c3_sig = true; }
            else if *__errno_location() == 125 { c_ecanceled = true; }
        }
        let c_lost_same = ctrlq_stat(ctl, 9) == lost0;
        let c_orph = ctrlq_stat(ctl, 7) == orph0.wrapping_add(1);
        // d)
        let infl_pre = ctrlq_stat(ctl, 3);
        let rel = fence_hold_mode(0);
        let d_poll = oka && poll_in_within(ea.fence_fd, 1000);
        let d_wait = sh != 0 && syncobj_wait_now(fb, sh) == 0;
        poll(core::ptr::null_mut(), 0, 100);
        let d_orph = ctrlq_stat(ctl, 7) == orph0;
        let d_recl = ctrlq_stat(ctl, 1) == recl0.wrapping_add(1);
        let recl_now = ctrlq_stat(ctl, 1);
        let infl_now = ctrlq_stat(ctl, 3);
        // A's chain (and only it) is freed by the replay; C's last submit stays in flight (the host answers one fence per fresh ring).
        let d_census = infl_now.wrapping_add(1) == infl_pre;
        if oka { close(ea.fence_fd); }
        // Restore the drain before C closes: its unfenced e3 is never answered and
        // must not leave an orphan behind for later phases.
        if knob { ctx_drain_override(ctl, old_drain); }
        if fc >= 0 { close(fc); }
        if fb >= 0 { close(fb); }
        poll(core::ptr::null_mut(), 0, 600);
        let f_orph = ctrlq_stat(ctl, 7) == orph0;
        let hung_h0 = fence_stat(b"hangs");
        // e) an orphan alone on an idle host (no answers for > 10 s) is no host hang.
        let mut e_ok = false;
        let mut e_hung = false;
        let mut e_rel = false;
        let mut e_orph_back = false;
        if knob {
            let old2 = ctx_drain_override(ctl, 0);
            let fe = open(b"/dev/dri/card0\0".as_ptr(), O_RDWR);
            let held2 = fe >= 0 && ctx_init_venus(fe) && fence_hold_mode(6);
            let mut ee = exec_req(EXECBUF_FENCE_FD_OUT | EXECBUF_RING_IDX, &vstream, &[], 0);
            e_ok = held2 && ioctl(fe, DRM_IOCTL_VIRTGPU_EXECBUFFER, &mut ee as *mut _) == 0 && ee.fence_fd >= 3;
            if fe >= 0 { close(fe); }
            poll(core::ptr::null_mut(), 0, 11500);
            e_hung = fence_stat(b"hangs") != hung_h0 || fence_stat(b"hung_now") != 0;
            e_rel = fence_hold_mode(0);
            if e_ok {
                poll_in_within(ee.fence_fd, 2000);
                close(ee.fence_fd);
            }
            poll(core::ptr::null_mut(), 0, 300);
            ctx_drain_override(ctl, old2);
            e_orph_back = ctrlq_stat(ctl, 7) == orph0;
        }
        if ctl >= 0 { close(ctl); }
        out(b"  7h: knob="); out_u64(knob as u64); out(b" oka="); out_u64(oka as u64);
        out(b" b="); out_u64(b_poll as u64); out_u64(b_wait as u64); out_u64(b_cnt as u64); out_u64(b_unch as u64);
        out(b" ids="); out_u64(ida); out(b"/"); out_u64(idc);
        out(b" c="); out_u64(c_ok as u64); out(b"/"); out_u64(c_sig as u64);
        out(b" c1="); out_u64(c1_sig as u64); out(b" c3="); out_u64(c3_sig as u64); out(b" x="); out_u64(x_ok as u64); out(b"/"); out_u64(x_sig as u64); out(b" sh="); out_u64(sh as u64);
        out(b" a_pend="); out_u64(a_pending_c as u64); out(b" lost_same="); out_u64(c_lost_same as u64);
        out(b" d="); out_u64(d_poll as u64); out_u64(d_wait as u64); out_u64(d_orph as u64);
        out_u64(d_recl as u64); out_u64(d_census as u64);
        out(b" recl="); out_u64(recl0); out(b"->"); out_u64(recl_now);
        out(b" inflight="); out_u64(infl_pre); out(b"->"); out_u64(infl_now); out(b"\n");
        if !report(b"phase7h_a_orphaned_fence_setup", knob && inited && held && oka) { failures += 1; }
        if !report(b"phase7h_b_destroyed_ctx_fence_stays_pending",
                   b_poll && b_wait && b_cnt && b_unch) { failures += 1; }
        if !report(b"phase7h_c_reused_id_tenant_unaffected",
                   idc != 0 && idc == ida && c_ok == 2 && c_sig == 2 && c3_sig && x_ok == 15 && x_sig == 15 && a_pending_c && !c_ecanceled
                   && c_lost_same && c_orph) { failures += 1; }
        if !report(b"phase7h_d_host_answer_signals_orphan",
                   rel && d_poll && d_wait && d_orph && d_recl && d_census) { failures += 1; }
        // C's unfenced e3 is never answered, so its orphan (f_orph=0 right after close)
        // heals only when the reused id's timeline is answered again: 7h-e's fence does that.
        out(b"  7h: f_orph="); out_u64(f_orph as u64); out(b" e="); out_u64(e_ok as u64);
        out_u64(!e_hung as u64); out_u64(e_rel as u64); out_u64(e_orph_back as u64); out(b"\n");
        if !report(b"phase7h_e_orphan_on_idle_host_is_no_hang", e_ok && !e_hung && e_rel) { failures += 1; }
        if !report(b"phase7h_f_orphan_heals_by_next_create_on_id", e_orph_back) { failures += 1; }
    }

    // -- 7i. A destroyed context's late fence is delivered by the host ----------
    // No hold knob: submit one ringed out-fence per fresh Venus context and close the
    // context straight away, so the fence retires after its context was destroyed.
    // The host's render-server proxy must still answer it (not drop it with the
    // context): every out-fence signals through poll and through a syncobj wait.
    {
        let vstream: [u32; 4] = [188, 0, 1, 0];
        let mut made = 0u32;
        let mut sig_poll = 0u32;
        let mut sig_sync = 0u32;
        let fb = open(b"/dev/dri/card0\0".as_ptr(), O_RDWR);
        for _ in 0..8 {
            let fx = open(b"/dev/dri/card0\0".as_ptr(), O_RDWR);
            if fx < 0 || !ctx_init_venus(fx) { if fx >= 0 { close(fx); } continue; }
            let mut ex = exec_req(EXECBUF_FENCE_FD_OUT | EXECBUF_RING_IDX, &vstream, &[], 0);
            if ioctl(fx, DRM_IOCTL_VIRTGPU_EXECBUFFER, &mut ex as *mut _) == 0 && ex.fence_fd >= 3 {
                made += 1;
                let sh = if fb >= 0 { syncobj_from_sync_file(fb, ex.fence_fd) } else { 0 };
                close(fx);
                if poll_in_within(ex.fence_fd, 5000) { sig_poll += 1; }
                if sh != 0 && syncobj_wait_ms(fb, sh, 5000) == 0 { sig_sync += 1; }
                close(ex.fence_fd);
            } else {
                close(fx);
            }
        }
        if fb >= 0 { close(fb); }
        out(b"  7i: made="); out_u64(made as u64); out(b" poll="); out_u64(sig_poll as u64);
        out(b" sync="); out_u64(sig_sync as u64); out(b"\n");
        if !report(b"phase7i_destroyed_ctx_late_fence_signals_poll", made == 8 && sig_poll == made) { failures += 1; }
        if !report(b"phase7i_destroyed_ctx_late_fence_signals_syncobj", made == 8 && sig_sync == made) { failures += 1; }
    }

    // Unlock drains only happen when an interrupt loses the device lock, which a
    // 2-submit window need not see; across 7b and the 2000-submit 7c it must.
    {
        let ud1 = fence_stat(b"unlock_drains");
        if !report(b"phase7_unlock_drains_counted", ud_start != u64::MAX && ud1 != u64::MAX && ud1 > ud_start) {
            failures += 1;
        }
    }

    // ── 3. Lifetime: 64 submits must consume no fds on net ───────────────────
    // [GUARD] Fails on an unpatched kernel because `first_fd` is 0, not >= 3.
    // Fails on a LEAKING fix because lowest-free-fd allocation (`alloc_fd`,
    // servers/vfs) hands back the same number every iteration only if each
    // close really released it; a fix that leaked would make the numbers climb
    // and would exhaust the 256-entry eventfd pool within a few frames of real
    // compositing. Nothing else in this loop opens an fd, so `last == first` is
    // the exact expectation, not an approximation.
    let mut loop_ok = first_fd >= 3;
    let mut last_fd = first_fd;
    if loop_ok {
        for _ in 0..64 {
            let mut e = exec_req(EXECBUF_FENCE_FD_OUT, &stream, &[], 0);
            if ioctl(fd, DRM_IOCTL_VIRTGPU_EXECBUFFER, &mut e as *mut _) != 0 || e.fence_fd < 3 {
                loop_ok = false;
                break;
            }
            last_fd = e.fence_fd;
            close(e.fence_fd);
        }
    }
    if !report(b"phase7_fence_fd_recycled_over_64_submits", loop_ok && last_fd == first_fd) {
        failures += 1;
    }

    // ── 4. The failure path must release the reservation and write -1 ────────
    // [GUARD] A submission naming a handle that was never allocated is refused
    // (phase 5 already pins that). An unpatched kernel refuses it too — but
    // leaves fence_fd at 0, so a caller that ignores the return code (or any
    // future one that does not) still closes stdin. -1 is the only value that
    // makes `close(fence_fd)` harmless on a failed submission.
    let mut bad = exec_req(
        EXECBUF_RING_IDX | EXECBUF_FENCE_FD_OUT,
        &stream,
        &[NO_SUCH_HANDLE],
        0,
    );
    let rc = ioctl(fd, DRM_IOCTL_VIRTGPU_EXECBUFFER, &mut bad as *mut _);
    if !report(b"phase7_failed_submit_writes_minus_one", rc != 0 && bad.fence_fd == -1) {
        failures += 1;
    }

    // [GUARD] …and the fd reserved for that failed submission must have been
    // released, not leaked: the next successful submit gets the same lowest-free
    // number the first one did. Guarded on `first_fd >= 3`, so an unpatched
    // kernel fails rather than comparing 0 against 0.
    let mut reclaim_ok = false;
    if first_fd >= 3 {
        for _ in 0..8 {
            let mut e = exec_req(
                EXECBUF_RING_IDX | EXECBUF_FENCE_FD_OUT,
                &stream,
                &[NO_SUCH_HANDLE],
                0,
            );
            let _ = ioctl(fd, DRM_IOCTL_VIRTGPU_EXECBUFFER, &mut e as *mut _);
        }
        // The eight above are refused at `bo_handles` validation and never reach
        // the host, so they keep RING_IDX. This one must complete, so it does
        // not — same reason as subtest 2.
        let mut e = exec_req(EXECBUF_FENCE_FD_OUT, &stream, &[], 0);
        if ioctl(fd, DRM_IOCTL_VIRTGPU_EXECBUFFER, &mut e as *mut _) == 0 {
            reclaim_ok = e.fence_fd == first_fd;
            if e.fence_fd >= 3 { close(e.fence_fd); }
        }
    }
    if !report(b"phase7_failed_submit_releases_fence_fd", reclaim_ok) { failures += 1; }

    // ── 5. What must NOT change ──────────────────────────────────────────────
    // [NON-REGR] No FENCE_FD_OUT, no fd. Handing one out unasked would leak an
    // eventfd per submission for every existing caller, none of which close it.
    // This passes on an unpatched kernel by construction — it guards the fix
    // against over-allocating, not the kernel against the old bug.
    let mut plain = exec_req(0, &stream, &[], FENCE_FD_SENTINEL);
    let rc = ioctl(fd, DRM_IOCTL_VIRTGPU_EXECBUFFER, &mut plain as *mut _);
    if !report(b"phase7_no_fence_fd_when_not_requested",
               rc == 0 && plain.fence_fd == FENCE_FD_SENTINEL) {
        failures += 1;
    }

    // [NON-REGR] Only BOTH-zero is a fence-only request. A size with no command,
    // or a command with no size, stays malformed and stays refused — the accept
    // must not have widened into "any zero field is fine".
    let mut half_a = exec_req(EXECBUF_RING_IDX | EXECBUF_FENCE_FD_OUT, &[], &[], 0);
    half_a.size = 32; // command still 0
    let rc_a = ioctl(fd, DRM_IOCTL_VIRTGPU_EXECBUFFER, &mut half_a as *mut _);
    let mut half_b = exec_req(EXECBUF_RING_IDX | EXECBUF_FENCE_FD_OUT, &stream, &[], 0);
    half_b.size = 0; // command still non-NULL
    let rc_b = ioctl(fd, DRM_IOCTL_VIRTGPU_EXECBUFFER, &mut half_b as *mut _);
    if !report(b"phase7_half_zero_execbuffer_still_refused", rc_a != 0 && rc_b != 0) {
        failures += 1;
    }
    // Both were refused, so both must carry -1 rather than the incoming 0.
    if half_a.fence_fd >= 3 { close(half_a.fence_fd); }
    if half_b.fence_fd >= 3 { close(half_b.fence_fd); }

    failures
}

/// VIRTGPU_WAIT on one BO handle, raw result.
unsafe fn wait_bo(fd: c_int, handle: u32) -> c_int {
    let mut w = DrmVirtgpu3dWait { handle, flags: 0 };
    ioctl(fd, DRM_IOCTL_VIRTGPU_WAIT, &mut w as *mut _)
}

/// RESOURCE_INFO on one BO handle, raw result.
unsafe fn resource_info_rc(fd: c_int, handle: u32) -> c_int {
    let mut info = DrmVirtgpuResourceInfo {
        bo_handle: handle,
        res_handle: 0,
        size: 0,
        blob_mem: 0,
    };
    ioctl(fd, DRM_IOCTL_VIRTGPU_RESOURCE_INFO, &mut info as *mut _)
}

/// VIRTGPU_MAP on one BO handle, raw result.
unsafe fn map_bo_rc(fd: c_int, handle: u32) -> c_int {
    let mut m = DrmVirtgpuMap { offset: 0, handle, pad: 0 };
    ioctl(fd, DRM_IOCTL_VIRTGPU_MAP, &mut m as *mut _)
}

#[no_mangle]
pub unsafe extern "C" fn main(_argc: i32, _argv: *mut *mut u8, _envp: *mut *mut u8) -> i32 {
    let mut failures = 0i32;

    out(b"--- venustest: virtio-gpu Venus transport (M1) ---\n");

    let fd = open(b"/dev/dri/card0\0".as_ptr(), O_RDWR);
    if fd < 0 {
        report(b"open_card0", false);
        return 1;
    }
    report(b"open_card0", true);

    // ── 1. GETPARAM probes ───────────────────────────────────────────────────
    // Mesa's venus backend refuses to proceed unless these read back correctly,
    // so print every one rather than only asserting.
    let p_3d = getparam(fd, VIRTGPU_PARAM_3D_FEATURES, b"3D_FEATURES");
    let p_fix = getparam(fd, VIRTGPU_PARAM_CAPSET_QUERY_FIX, b"CAPSET_QUERY_FIX");
    let p_blob = getparam(fd, VIRTGPU_PARAM_RESOURCE_BLOB, b"RESOURCE_BLOB");
    let p_hv = getparam(fd, VIRTGPU_PARAM_HOST_VISIBLE, b"HOST_VISIBLE");
    let p_ctx = getparam(fd, VIRTGPU_PARAM_CONTEXT_INIT, b"CONTEXT_INIT");
    let p_caps = getparam(fd, VIRTGPU_PARAM_SUPPORTED_CAPSET_IDs, b"SUPPORTED_CAPSET_IDs");
    // p_hv is asserted in section 4c, against the window geometry it claims.

    if !report(b"getparam_3d_features", p_3d == 1) { failures += 1; }
    if !report(b"getparam_capset_query_fix", p_fix == 1) { failures += 1; }
    if !report(b"getparam_resource_blob", p_blob == 1) { failures += 1; }
    if !report(b"getparam_context_init", p_ctx == 1) { failures += 1; }

    // Bit 4 of the mask = capset id 4 = Venus. This bit is set only if the
    // kernel's GET_CAPSET_INFO walk found Venus in the *host's* capset table,
    // so it is already host-derived evidence.
    let venus_advertised = p_caps != u64::MAX && (p_caps & (1u64 << VIRTGPU_DRM_CAPSET_VENUS)) != 0;
    if !report(b"host_advertises_venus_capset", venus_advertised) { failures += 1; }

    // ── 2. CONTEXT_INIT with the Venus capset ────────────────────────────────
    let params = [
        DrmVirtgpuContextSetParam {
            param: VIRTGPU_CONTEXT_PARAM_CAPSET_ID,
            value: VIRTGPU_DRM_CAPSET_VENUS as u64,
        },
        DrmVirtgpuContextSetParam {
            param: VIRTGPU_CONTEXT_PARAM_NUM_RINGS,
            value: 1,
        },
    ];
    let mut init = DrmVirtgpuContextInit {
        num_params: 2,
        pad: 0,
        ctx_set_params: params.as_ptr() as u64,
    };
    let rc = ioctl(fd, DRM_IOCTL_VIRTGPU_CONTEXT_INIT, &mut init as *mut _);
    let ctx_ok = rc == 0;
    if !report(b"context_init_venus", ctx_ok) { failures += 1; }

    // ── 3. GET_CAPS — THE load-bearing check ─────────────────────────────────
    // Ask for the Venus capset and require actual non-zero content. A zeroed
    // buffer with rc == 0 is a FAILURE, not a pass: it is exactly what a
    // silently-wrong wire protocol produces.
    const CAPS_BUF: usize = 4096;
    static mut CAPS: [u8; CAPS_BUF] = [0u8; CAPS_BUF];
    let caps_ptr = &raw mut CAPS as *mut u8;
    // Poison first, so we can also tell how much the kernel wrote.
    for i in 0..CAPS_BUF {
        *caps_ptr.add(i) = 0xA5;
    }
    let mut gc = DrmVirtgpuGetCaps {
        cap_set_id: VIRTGPU_DRM_CAPSET_VENUS,
        cap_set_ver: 0,
        addr: caps_ptr as u64,
        size: CAPS_BUF as u32,
        pad: 0,
    };
    let rc = ioctl(fd, DRM_IOCTL_VIRTGPU_GET_CAPS, &mut gc as *mut _);
    if rc != 0 {
        out(b"  GET_CAPS ioctl failed\n");
        if !report(b"get_caps_venus", false) { failures += 1; }
    } else {
        // Bytes the kernel actually overwrote (poison replaced).
        let mut written = 0usize;
        let mut nonzero = 0usize;
        let mut last_nonzero = 0usize;
        for i in 0..CAPS_BUF {
            let b = *caps_ptr.add(i);
            if b != 0xA5 {
                written = i + 1;
            }
            if b != 0 && b != 0xA5 {
                nonzero += 1;
                last_nonzero = i + 1;
            }
        }
        out(b"  capset bytes written by kernel = ");
        out_u64(written as u64);
        out(b"\n  capset non-zero bytes = ");
        out_u64(nonzero as u64);
        out(b"\n  capset last non-zero offset = ");
        out_u64(last_nonzero as u64);
        out(b"\n  capset first 32 bytes: ");
        for i in 0..32 {
            let b = *caps_ptr.add(i);
            let d = b"0123456789abcdef";
            let pair = [d[(b >> 4) as usize], d[(b & 0xF) as usize], b' '];
            out(&pair);
        }
        out(b"\n");
        // PASS requires host-populated content, not merely a successful ioctl.
        if !report(b"get_caps_venus_nonempty", written > 0 && nonzero > 0) {
            failures += 1;
        }
    }

    // ── 4. RESOURCE_CREATE_BLOB + MAP + mmap write/readback ──────────────────
    const BLOB_SIZE: usize = 64 * 1024;
    let mut blob = DrmVirtgpuResourceCreateBlob {
        blob_mem: VIRTGPU_BLOB_MEM_GUEST,
        blob_flags: VIRTGPU_BLOB_FLAG_USE_MAPPABLE,
        bo_handle: 0,
        res_handle: 0,
        size: BLOB_SIZE as u64,
        pad: 0,
        cmd_size: 0,
        cmd: 0,
        blob_id: 0,
    };
    let rc = ioctl(fd, DRM_IOCTL_VIRTGPU_RESOURCE_CREATE_BLOB, &mut blob as *mut _);
    let blob_ok = rc == 0 && blob.bo_handle != 0;
    if blob_ok {
        out(b"  blob bo_handle = ");
        out_u64(blob.bo_handle as u64);
        out(b" res_handle = ");
        out_u64(blob.res_handle as u64);
        out(b"\n");
    }
    if !report(b"resource_create_blob", blob_ok) { failures += 1; }

    let mut mapped_ok = false;
    if blob_ok {
        let mut m = DrmVirtgpuMap {
            offset: 0,
            handle: blob.bo_handle,
            pad: 0,
        };
        let rc = ioctl(fd, DRM_IOCTL_VIRTGPU_MAP, &mut m as *mut _);
        let map_ok = rc == 0 && m.offset != 0;
        if map_ok {
            out(b"  blob mmap offset = ");
            out_hex(m.offset);
            out(b"\n");
        }
        if !report(b"virtgpu_map", map_ok) { failures += 1; }

        if map_ok {
            let p = mmap(
                core::ptr::null_mut(),
                BLOB_SIZE,
                PROT_READ | PROT_WRITE,
                MAP_SHARED,
                fd,
                m.offset as i64,
            );
            if p as isize <= 0 {
                if !report(b"blob_mmap", false) { failures += 1; }
            } else {
                report(b"blob_mmap", true);
                // Write a pattern and read it back through the same mapping.
                let b = p as *mut u8;
                for i in 0..BLOB_SIZE {
                    *b.add(i) = (i as u8) ^ 0x5A;
                }
                let mut good = true;
                for i in 0..BLOB_SIZE {
                    if *b.add(i) != (i as u8) ^ 0x5A {
                        good = false;
                        break;
                    }
                }
                mapped_ok = good;
                if !report(b"blob_write_readback", good) { failures += 1; }
            }
        }
    }
    let _ = mapped_ok;

    // ── 4b. RESOURCE_INFO ────────────────────────────────────────────────────
    // The last virtgpu ioctl Mesa's Venus ICD needs. Its two callers in
    // vn_renderer_virtgpu.c reject an import whose blob_mem is not the type they
    // allocate with, and take `size` as the mmap size for the blob — so as with
    // get_caps, "the ioctl returned 0" proves nothing and the values are checked
    // against what RESOURCE_CREATE_BLOB was actually asked for.
    if blob_ok {
        let mut info = DrmVirtgpuResourceInfo {
            bo_handle: blob.bo_handle,
            ..Default::default()
        };
        let rc = ioctl(fd, DRM_IOCTL_VIRTGPU_RESOURCE_INFO, &mut info as *mut _);
        if !report(b"resource_info", rc == 0) { failures += 1; }
        if rc == 0 {
            out(b"  info res_handle = ");
            out_u64(info.res_handle as u64);
            out(b" size = ");
            out_u64(info.size as u64);
            out(b" blob_mem = ");
            out_u64(info.blob_mem as u64);
            out(b"\n");
            // bo_handle is an input: the kernel must leave it alone.
            // size is the page-aligned allocation, so >= what we asked for.
            let fields_ok = info.bo_handle == blob.bo_handle
                && info.res_handle == blob.res_handle
                && info.size as usize >= BLOB_SIZE
                && info.blob_mem == VIRTGPU_BLOB_MEM_GUEST;
            if !fields_ok {
                out(b"  expected res_handle = ");
                out_u64(blob.res_handle as u64);
                out(b", size >= ");
                out_u64(BLOB_SIZE as u64);
                out(b", blob_mem = ");
                out_u64(VIRTGPU_BLOB_MEM_GUEST as u64);
                out(b", bo_handle = ");
                out_u64(blob.bo_handle as u64);
                out(b"\n");
            }
            if !report(b"resource_info_fields_match", fields_ok) { failures += 1; }
        }
    }

    // A handle that was never allocated must be refused outright. This runs
    // unconditionally — including on a host with no 3D support, where blob
    // creation above was refused and nothing else in this section executes — so
    // that the "resource does not exist" path is always covered and is seen to
    // return an error rather than hang or fault.
    //
    // CAVEAT: this check alone cannot prove the ioctl is IMPLEMENTED. The DRM
    // server collapses every DriverError to a single -1, so "refused: no such
    // handle" and "refused: unknown ioctl" are indistinguishable from userspace;
    // a kernel missing the dispatch arm entirely would also PASS here. What
    // separates them is the kernel's serial line
    // `[DRM] RESOURCE_INFO: unknown bo_handle=…`, and `resource_info_fields_match`
    // above — which only runs where a blob can actually be created.
    {
        let mut info = DrmVirtgpuResourceInfo {
            bo_handle: NO_SUCH_HANDLE,
            ..Default::default()
        };
        let rc = ioctl(fd, DRM_IOCTL_VIRTGPU_RESOURCE_INFO, &mut info as *mut _);
        // Refused AND nothing written back: a kernel that "failed" but still
        // filled the struct would feed Mesa a bogus resource id.
        let refused = rc != 0 && info.res_handle == 0 && info.size == 0 && info.blob_mem == 0;
        if !refused {
            out(b"  expected refusal for bo_handle ");
            out_u64(NO_SUCH_HANDLE as u64);
            out(b", got rc = ");
            out_hex(rc as u32 as u64);
            out(b"\n");
        }
        if !report(b"resource_info_bad_handle_refused", refused) { failures += 1; }
    }

    // ── 4c. Host-side (HOST3D) blob: RESOURCE_MAP_BLOB into the shmem window ─
    //
    // WHAT THIS COVERS. A VIRTIO_GPU_BLOB_MEM_HOST3D blob has no guest pages at
    // all; the guest reaches it by asking the host (RESOURCE_MAP_BLOB) to place
    // the resource at a guest-chosen offset inside the virtio-gpu shared-memory
    // BAR window, then mmap()ing the guest-physical range that offset resolves
    // to. Mesa's Venus ICD allocates its command ring exactly this way — 132 KiB,
    // HOST3D, USE_MAPPABLE — and every vkCreateInstance returns
    // VK_ERROR_OUT_OF_HOST_MEMORY if the map is refused. That refusal is what
    // this section exists to keep from coming back.
    //
    // WHAT IT DELIBERATELY DOES NOT CLAIM. venustest cannot manufacture a
    // *valid* HOST3D blob: the `blob_id` naming host storage is minted by the
    // host renderer in response to Venus protocol traffic, which encoding is
    // Mesa's job, not this test's. So on a real 3D host the create below may
    // legitimately be refused for an unknown blob_id, and on a host with no 3D
    // at all it is refused at the feature gate. Neither outcome is a failure.
    // What IS asserted, on every host:
    //   * every outcome is an explicit, self-consistent rc — a refusal never
    //     leaves a handle or an offset written back, and a success never yields
    //     an unusable token (this is what turns a hang or a silent zero into a
    //     FAIL);
    //   * the shared-memory window space is fully returned across a burst of
    //     create/map/close cycles, which is otherwise invisible from userspace
    //     and is the one thing a ~20-blob Vulkan app would expose;
    //   * with no window advertised, nothing is ever reported as mapped.
    // Where a host DOES accept the blob, the mmap + write/readback and the
    // offset-reuse check below become real coverage of the whole path.
    out(b"--- 4c: host-visible (HOST3D) blob map path ---\n");
    {
        /// The size Mesa's Venus ring asks for.
        const RING_SIZE: usize = 132 * 1024;
        /// Enough create/destroy cycles that a per-blob window leak shows up as
        /// a rising span count, and the same order of magnitude a real Vulkan
        /// app does.
        const CYCLES: usize = 20;

        let win_mib_raw = getparam_quiet(fd, VIRTGPU_PARAM_LEANDROS_HOSTVIS_MIB);
        let win_mib = if win_mib_raw == u64::MAX { 0 } else { win_mib_raw };
        // The span count and LAST_OFF are device-global. Another GPU client
        // (a COSMIC session started by greetd; runtests passes nvrm.desktop=0
        // for exactly this reason) allocates and frees host-visible spans
        // while this runs, so the two window checks below would race with it
        // and fail "intermittently" for reasons that are not a kernel bug.
        // Say so as ONE explicit failing verdict instead of two baffling leak
        // reports. The probe fd holds no context; this fd holds one, so >= 255
        // free slots means nobody else is on the device.
        let probe = open(b"/dev/dri/card0\0".as_ptr(), O_RDWR);
        let free_ctx = if probe >= 0 { getparam_quiet(probe, VIRTGPU_PARAM_LEANDROS_FREE_CTXS) } else { u64::MAX };
        if probe >= 0 { close(probe); }
        let sole_client = free_ctx == u64::MAX || free_ctx >= 255;
        if !sole_client {
            out(b"  another process holds a GPU context (free slots = ");
            out_u64(free_ctx);
            out(b"): window span counts are device-global; boot with nvrm.desktop=0\n");
        }
        if !report(b"host3d_sole_gpu_client", sole_client) { failures += 1; }
        let spans_before = getparam_quiet(fd, VIRTGPU_PARAM_LEANDROS_HOSTVIS_SPANS);
        out(b"  host-visible window = ");
        out_u64(win_mib);
        out(b" MiB, live window spans before = ");
        out_param(spans_before);
        out(b"\n");

        // VIRTGPU_PARAM_HOST_VISIBLE is upstream's "host-visible blob memory
        // works here" claim, and Mesa refuses the device outright without it
        // (`one of required kernel params (4 or 9) is missing`). It is only
        // honest if a window really is advertised, so the two must agree.
        let hv_agrees = (p_hv == 1) == (win_mib > 0);
        if !hv_agrees {
            out(b"  HOST_VISIBLE param = ");
            out_param(p_hv);
            out(b" but window = ");
            out_u64(win_mib);
            out(b" MiB\n");
        }
        if !report(b"host_visible_param_matches_window", hv_agrees) { failures += 1; }

        // Every outcome was definite and self-consistent (see the list above).
        let mut explicit = true;
        let mut created = 0usize;
        let mut mapped = 0usize;
        let mut readback_ok = 0usize;
        // First-fit means a released window slot is handed straight back out, so
        // every cycle of an otherwise idle system must land on the same WINDOW
        // offset. (The mmap token itself is a DRM fake offset, handed out
        // next-fit on purpose, so it differs per cycle; compare the window.)
        let mut first_offset = u64::MAX;
        let mut offsets_reused = true;

        for _ in 0..CYCLES {
            let mut hb = DrmVirtgpuResourceCreateBlob {
                blob_mem: VIRTGPU_BLOB_MEM_HOST3D,
                blob_flags: VIRTGPU_BLOB_FLAG_USE_MAPPABLE,
                bo_handle: 0,
                res_handle: 0,
                size: RING_SIZE as u64,
                pad: 0,
                cmd_size: 0,
                cmd: 0,
                blob_id: 0,
            };
            let crc = ioctl(fd, DRM_IOCTL_VIRTGPU_RESOURCE_CREATE_BLOB, &mut hb as *mut _);
            if crc != 0 {
                // A refusal must be clean: no handle written back, nothing to
                // close, nothing reserved.
                if hb.bo_handle != 0 { explicit = false; }
                continue;
            }
            created += 1;

            let mut m = DrmVirtgpuMap { offset: 0, handle: hb.bo_handle, pad: 0 };
            let mrc = ioctl(fd, DRM_IOCTL_VIRTGPU_MAP, &mut m as *mut _);
            if mrc != 0 {
                // Refused (e.g. no window): the offset field must be untouched,
                // otherwise a caller would mmap() a token nobody vouches for.
                if m.offset != 0 { explicit = false; }
            } else if m.offset == 0 || (m.offset & 0xFFF) != 0 {
                // "Succeeded" with an unusable token is the failure mode this
                // whole section is watching for.
                explicit = false;
            } else {
                mapped += 1;
                let win = getparam_quiet(fd, VIRTGPU_PARAM_LEANDROS_HOSTVIS_LAST_OFF);
                if win == u64::MAX { offsets_reused = false; }
                if first_offset == u64::MAX {
                    first_offset = win;
                    out(b"  first host-visible mmap token = ");
                    out_hex(m.offset);
                    out(b", window page = ");
                    out_param(win);
                    out(b"\n");
                } else if win != first_offset {
                    offsets_reused = false;
                }
                let p = mmap(
                    core::ptr::null_mut(),
                    RING_SIZE,
                    PROT_READ | PROT_WRITE,
                    MAP_SHARED,
                    fd,
                    m.offset as i64,
                );
                if p as isize <= 0 {
                    explicit = false;
                } else {
                    // Touch the first and last 64 bytes only. This is host memory
                    // reached across a PCI BAR; a full 132 KiB byte loop buys
                    // nothing over covering both ends of the range and is
                    // painfully slow under TCG.
                    let b = p as *mut u8;
                    let mut good = true;
                    for k in 0..2usize {
                        let base = if k == 0 { 0 } else { RING_SIZE - 64 };
                        for j in 0..64usize {
                            *b.add(base + j) = ((j as u8) ^ 0xC3).wrapping_add(k as u8);
                        }
                    }
                    for k in 0..2usize {
                        let base = if k == 0 { 0 } else { RING_SIZE - 64 };
                        for j in 0..64usize {
                            if *b.add(base + j) != ((j as u8) ^ 0xC3).wrapping_add(k as u8) {
                                good = false;
                            }
                        }
                    }
                    if good { readback_ok += 1; } else { explicit = false; }
                    // Since bf54cc95 a mapped span outlives GEM_CLOSE until
                    // its last user mapping goes (that case is 4c2): unmap
                    // first, or the span is legitimately still held.
                    munmap(p, RING_SIZE);
                }
            }

            // Closing must release the host resource, the window reservation and
            // the handle — that is what `spans_after` below measures.
            if gem_close(fd, hb.bo_handle) != 0 { explicit = false; }
        }

        let spans_after = getparam_quiet(fd, VIRTGPU_PARAM_LEANDROS_HOSTVIS_SPANS);
        out(b"  cycles = ");
        out_u64(CYCLES as u64);
        out(b", created = ");
        out_u64(created as u64);
        out(b", mapped = ");
        out_u64(mapped as u64);
        out(b", readback ok = ");
        out_u64(readback_ok as u64);
        out(b"\n  live window spans after = ");
        out_param(spans_after);
        out(b"\n");

        if !report(b"host3d_blob_outcomes_explicit", explicit) { failures += 1; }

        // THE leak assertion. Also asserts the readback param exists at all: a
        // failed readback is u64::MAX on both sides and must not "match".
        let released = spans_before != u64::MAX && spans_after == spans_before;
        if !released {
            out(b"  window spans must return to ");
            out_param(spans_before);
            out(b", got ");
            out_param(spans_after);
            out(b"\n");
        }
        if sole_client && !report(b"host3d_window_spans_released", released) { failures += 1; }

        if win_mib == 0 {
            // No window advertised (this Mac's plain virtio-gpu-pci, or any host
            // without blob support): nothing may be reported as mapped, and the
            // refusal must have been explicit — which `explicit` already covers.
            if !report(b"host3d_map_refused_without_window", mapped == 0) { failures += 1; }
        } else {
            out(b"  host-visible window present; map path exercised for real\n");
            if mapped >= 2 {
                // Only meaningful once two cycles have actually mapped: with the
                // window otherwise idle, first-fit must hand the same offset back
                // every time. A bump allocator passes every other check here and
                // fails this one.
                if sole_client && !report(b"host3d_window_offset_reused", offsets_reused) { failures += 1; }
            }
        }
    }

    // ── 4c2. A mapped host-visible blob keeps its window span (L1.14) ───────
    //
    // Map blob A, write a pattern, GEM_CLOSE A while still mapped, then create
    // and MAP blob B. The old kernel freed A's window offset at once, so B was
    // placed at A's token and A's stale mapping read/wrote B's memory. Now A's
    // span (and host resource) lives until the munmap: B must get another
    // token, A's mapping still reads A's pattern, a fresh mmap of A's token is
    // refused, and after the munmap the span count comes back down.
    out(b"--- 4c2: closed-but-mapped host-visible blob keeps its window span ---\n");
    {
        const SZ: usize = 64 * 1024;
        let win_mib = getparam_quiet(fd, VIRTGPU_PARAM_LEANDROS_HOSTVIS_MIB);
        let mk = |fd: c_int| -> (u32, u64) {
            let mut hb = DrmVirtgpuResourceCreateBlob {
                blob_mem: VIRTGPU_BLOB_MEM_HOST3D, blob_flags: VIRTGPU_BLOB_FLAG_USE_MAPPABLE,
                bo_handle: 0, res_handle: 0, size: SZ as u64, pad: 0, cmd_size: 0, cmd: 0, blob_id: 0,
            };
            if ioctl(fd, DRM_IOCTL_VIRTGPU_RESOURCE_CREATE_BLOB, &mut hb as *mut _) != 0 { return (0, 0); }
            let mut m = DrmVirtgpuMap { offset: 0, handle: hb.bo_handle, pad: 0 };
            if ioctl(fd, DRM_IOCTL_VIRTGPU_MAP, &mut m as *mut _) != 0 { return (hb.bo_handle, 0); }
            (hb.bo_handle, m.offset)
        };
        let (ha, ta) = if win_mib == 0 || win_mib == u64::MAX { (0, 0) } else { mk(fd) };
        let pa = if ta != 0 {
            mmap(core::ptr::null_mut(), SZ, PROT_READ | PROT_WRITE, MAP_SHARED, fd, ta as i64)
        } else { core::ptr::null_mut() };
        if ta == 0 || pa as isize <= 0 {
            out(b"  SKIP blobwin: no host-visible window / HOST3D blob map on this host (needs --venus with hostmem=)\n");
            if ha != 0 { gem_close(fd, ha); }
        } else {
            let spans0 = getparam_quiet(fd, VIRTGPU_PARAM_LEANDROS_HOSTVIS_SPANS);
            let a = pa as *mut u8;
            for j in 0..SZ { *a.add(j) = (j as u8) ^ 0x5A; }
            gem_close(fd, ha);
            let (hb, tb) = mk(fd);
            let pb = if tb != 0 {
                mmap(core::ptr::null_mut(), SZ, PROT_READ | PROT_WRITE, MAP_SHARED, fd, tb as i64)
            } else { core::ptr::null_mut() };
            if pb as isize > 0 {
                let b = pb as *mut u8;
                for j in 0..SZ { *b.add(j) = 0xEE; }
                munmap(pb, SZ);
            }
            let mut bad = 0usize;
            for j in 0..SZ { if *a.add(j) != (j as u8) ^ 0x5A { bad += 1; } }
            out(b"  token A="); out_hex(ta); out(b" token B="); out_hex(tb);
            out(b" mismatched bytes in A="); out_u64(bad as u64); out(b"\n");
            if !report(b"BLOBWIN_NEW_BLOB_GETS_OTHER_OFFSET", tb != 0 && tb != ta) { failures += 1; }
            if !report(b"BLOBWIN_OLD_MAPPING_KEEPS_ITS_MEMORY", bad == 0) { failures += 1; }
            let again = mmap(core::ptr::null_mut(), SZ, PROT_READ, MAP_SHARED, fd, ta as i64);
            let refused = again as isize <= 0 || (again as isize) < 0;
            if !refused { munmap(again, SZ); }
            if !report(b"BLOBWIN_CLOSED_TOKEN_REFUSES_MMAP", refused) { failures += 1; }
            if hb != 0 { gem_close(fd, hb); }
            munmap(pa, SZ);
            let spans1 = getparam_quiet(fd, VIRTGPU_PARAM_LEANDROS_HOSTVIS_SPANS);
            out(b"  window spans with A mapped = "); out_param(spans0);
            out(b", after both gone = "); out_param(spans1); out(b"\n");
            // The span count is device-global: another GPU client (a COSMIC
            // session) moves it. One explicit verdict instead of a racy check.
            let sole_4c2 = sole_gpu_client();
            if !sole_4c2 {
                out(b"  another process holds a GPU context: span count is device-global; boot with nvrm.desktop=0\n");
                if !report(b"blobwin_sole_gpu_client", false) { failures += 1; }
            } else if !report(b"BLOBWIN_SPAN_RETURNED_AFTER_MUNMAP", spans1.wrapping_add(1) == spans0) { failures += 1; }
        }
    }

    // ── 4d. fork() with a device mapping live ────────────────────────────────
    //
    // Two halves, and they run on different machines ON PURPOSE:
    //
    //   * GUEST-BACKED half — runs everywhere, including a plain virtio-gpu-pci
    //     host with no 3D at all. The mapping is a device VMA whose physical
    //     range happens to be guest RAM, so the child inherits it and the
    //     SHARED assertion is what carries the weight: a fork that copies the
    //     VMA passes "child survived" and fails "same memory".
    //   * HOST-VISIBLE half — needs a host that grants RESOURCE_MAP_BLOB, so it
    //     is skipped (loudly) on any host without a shared-memory window. There
    //     the physical range is a PCI BAR, outside RAM entirely, and it is the
    //     SURVIVED assertion that carries the weight: the old copying fork
    //     never returned from this at all, it panicked the kernel in memcpy.
    //
    // A skip prints a line rather than a PASS. Nothing here is asserted to have
    // been exercised that was not.
    out(b"--- 4d: fork() with a device mapping live ---\n");
    {
        // Guest-backed: its own blob, closed at the end, so this section does
        // not depend on what section 4 left behind.
        const FORK_BLOB_SIZE: usize = 64 * 1024;
        let mut fb = DrmVirtgpuResourceCreateBlob {
            blob_mem: VIRTGPU_BLOB_MEM_GUEST,
            blob_flags: VIRTGPU_BLOB_FLAG_USE_MAPPABLE,
            bo_handle: 0,
            res_handle: 0,
            size: FORK_BLOB_SIZE as u64,
            pad: 0,
            cmd_size: 0,
            cmd: 0,
            blob_id: 0,
        };
        let crc = ioctl(fd, DRM_IOCTL_VIRTGPU_RESOURCE_CREATE_BLOB, &mut fb as *mut _);
        let mut mapped: *mut u8 = core::ptr::null_mut();
        if crc == 0 && fb.bo_handle != 0 {
            let mut m = DrmVirtgpuMap { offset: 0, handle: fb.bo_handle, pad: 0 };
            if ioctl(fd, DRM_IOCTL_VIRTGPU_MAP, &mut m as *mut _) == 0 && m.offset != 0 {
                let p = mmap(
                    core::ptr::null_mut(),
                    FORK_BLOB_SIZE,
                    PROT_READ | PROT_WRITE,
                    MAP_SHARED,
                    fd,
                    m.offset as i64,
                );
                if p as isize > 0 { mapped = p as *mut u8; }
            }
        }
        if mapped.is_null() {
            // A guest-BACKED blob still needs the host to offer
            // VIRTIO_GPU_F_RESOURCE_BLOB — the guest supplying the pages does not
            // make the command work on a host that does not implement it. On a
            // plain virtio-gpu-pci host every blob path is refused, so this is a
            // skip, not a failure. The device-VMA fork path is covered there by
            // drmsmoke's FORK_DEVMAP_* version of this same test, which needs no
            // 3D and no blob support at all.
            out(b"  SKIPPED guest half: host refuses RESOURCE_CREATE_BLOB (no blob support)\n");
            out(b"  (drmsmoke's FORK_DEVMAP_* covers the device-VMA fork path here)\n");
        } else {
            failures += check_fork_with_device_mapping(
                mapped,
                FORK_BLOB_SIZE,
                b"fork_with_device_map_guest_survives",
                b"fork_with_device_map_guest_shared",
            );
        }
        if fb.bo_handle != 0 { gem_close(fd, fb.bo_handle); }

        // Host-visible: only where the device advertises a window.
        let win_mib_raw = getparam_quiet(fd, VIRTGPU_PARAM_LEANDROS_HOSTVIS_MIB);
        let win_mib = if win_mib_raw == u64::MAX { 0 } else { win_mib_raw };
        let mut hv_mapped: *mut u8 = core::ptr::null_mut();
        let mut hv_handle: u32 = 0;
        if win_mib > 0 {
            const RING_SIZE: usize = 132 * 1024;
            let mut hb = DrmVirtgpuResourceCreateBlob {
                blob_mem: VIRTGPU_BLOB_MEM_HOST3D,
                blob_flags: VIRTGPU_BLOB_FLAG_USE_MAPPABLE,
                bo_handle: 0,
                res_handle: 0,
                size: RING_SIZE as u64,
                pad: 0,
                cmd_size: 0,
                cmd: 0,
                blob_id: 0,
            };
            if ioctl(fd, DRM_IOCTL_VIRTGPU_RESOURCE_CREATE_BLOB, &mut hb as *mut _) == 0
                && hb.bo_handle != 0
            {
                hv_handle = hb.bo_handle;
                let mut m = DrmVirtgpuMap { offset: 0, handle: hb.bo_handle, pad: 0 };
                if ioctl(fd, DRM_IOCTL_VIRTGPU_MAP, &mut m as *mut _) == 0 && m.offset != 0 {
                    let p = mmap(
                        core::ptr::null_mut(),
                        RING_SIZE,
                        PROT_READ | PROT_WRITE,
                        MAP_SHARED,
                        fd,
                        m.offset as i64,
                    );
                    if p as isize > 0 { hv_mapped = p as *mut u8; }
                }
            }
            if !hv_mapped.is_null() {
                failures += check_fork_with_device_mapping(
                    hv_mapped,
                    RING_SIZE,
                    b"fork_with_device_map_hostvis_survives",
                    b"fork_with_device_map_hostvis_shared",
                );
            } else {
                // A window exists but this host would not give us a mappable
                // HOST3D blob (see 4c: only Mesa can mint a valid blob_id).
                // Still not a failure — but say so, so the skip is never read
                // as coverage.
                out(b"  SKIPPED hostvis half: window present but no mappable HOST3D blob\n");
            }
            if hv_handle != 0 { gem_close(fd, hv_handle); }
        } else {
            out(b"  SKIPPED hostvis half: no host-visible window on this host\n");
            out(b"  (the outside-RAM device VMA that panicked the kernel needs a 3D host)\n");
        }
    }

    // ── 5. EXECBUFFER + WAIT ─────────────────────────────────────────────────
    // The payload is NOT a valid Venus command stream (encoding those is M2's
    // job) — this only proves the bytes reach the host and a fence retires.
    // The host may well reject the stream; that is reported, not hidden.
    if ctx_ok {
        let cmd_stream: [u32; 8] = [0, 0, 0, 0, 0, 0, 0, 0];
        let mut exec = DrmVirtgpuExecbuffer {
            flags: 0,
            size: (cmd_stream.len() * 4) as u32,
            command: cmd_stream.as_ptr() as u64,
            bo_handles: 0,
            num_bo_handles: 0,
            fence_fd: -1,
            ring_idx: 0,
            syncobj_stride: 0,
            num_in_syncobjs: 0,
            num_out_syncobjs: 0,
            in_syncobjs: 0,
            out_syncobjs: 0,
        };
        let rc = ioctl(fd, DRM_IOCTL_VIRTGPU_EXECBUFFER, &mut exec as *mut _);
        if !report(b"execbuffer_submit", rc == 0) { failures += 1; }

        let mut w = DrmVirtgpu3dWait {
            handle: if blob.bo_handle != 0 { blob.bo_handle } else { 1 },
            flags: 0,
        };
        let rc = ioctl(fd, DRM_IOCTL_VIRTGPU_WAIT, &mut w as *mut _);
        if !report(b"virtgpu_wait_fence", rc == 0) { failures += 1; }

        // ── bo_handles + per-BO fences ───────────────────────────────────────
        // WAIT takes a BO handle, and until the per-BO fence landed it threw
        // that handle away and answered from one process-global fence. These
        // assert the upstream contract that replaced it. Note what they can and
        // cannot prove: with the host answering at once, every fence is
        // already retired and every *successful* wait would also have succeeded
        // under the old code. The refusals are the load-bearing half — they are
        // only possible once handles are resolved rather than ignored.
        if blob.bo_handle != 0 {
            // A submission that names a real BO is accepted, and the BO can
            // then be waited on. WAIT without NOWAIT blocks until the fence
            // retires (upstream: up to 15 s, -EBUSY after), so a 0 here means
            // the host really answered.
            let rc = exec_with_bos(fd, &[blob.bo_handle]);
            if !report(b"execbuffer_with_bo_handles", rc == 0) { failures += 1; }
            if !report(b"virtgpu_wait_after_bo_exec", wait_bo(fd, blob.bo_handle) == 0) {
                failures += 1;
            }
            // NOWAIT is the probe: asked right after the kick it must say
            // "busy" (submission is asynchronous and QEMU retires fences from
            // a 10 ms poll), and a blocking WAIT afterwards must still answer 0.
            // "At least once in three" is the hedge against a host that
            // answers faster than the ioctl chain.
            const VIRTGPU_WAIT_NOWAIT: u32 = 1;
            // With retirement held, NOWAIT right after the kick must say busy
            // every time (deterministic, also on aarch64 TCG where the host
            // otherwise retires the fence before the ioctl chain returns); a
            // blocking WAIT after the release must still answer 0.
            let mut busy_seen = 0;
            let mut settled = true;
            let mut held_ok = true;
            for _ in 0..3 {
                if !fence_hold(true) { held_ok = false; }
                if exec_with_bos(fd, &[blob.bo_handle]) != 0 { settled = false; fence_hold(false); break; }
                let mut w = DrmVirtgpu3dWait { handle: blob.bo_handle, flags: VIRTGPU_WAIT_NOWAIT };
                if ioctl(fd, DRM_IOCTL_VIRTGPU_WAIT, &mut w as *mut _) != 0 { busy_seen += 1; }
                if !fence_hold(false) { held_ok = false; }
                if wait_bo(fd, blob.bo_handle) != 0 { settled = false; }
            }
            if !report(b"virtgpu_wait_nowait_busy_after_kick", held_ok && busy_seen == 3) { failures += 1; }
            if !report(b"virtgpu_wait_blocks_until_retired", settled) { failures += 1; }
        }

        // A submission naming a handle that was never allocated must be refused
        // outright (upstream -ENOENT from virtio_gpu_array_from_handles), not
        // executed with the bad handle quietly skipped. NO_SUCH_HANDLE is the
        // same never-allocated value the RESOURCE_INFO refusal test uses.
        let rc = exec_with_bos(fd, &[NO_SUCH_HANDLE]);
        if !report(b"execbuffer_bad_bo_handle_refused", rc != 0) { failures += 1; }

        // …and a real handle alongside a bad one fails the whole submission,
        // rather than partially honouring it.
        if blob.bo_handle != 0 {
            let rc = exec_with_bos(fd, &[blob.bo_handle, NO_SUCH_HANDLE]);
            if !report(b"execbuffer_mixed_bo_handles_refused", rc != 0) { failures += 1; }
        }

        // WAIT on a handle that names nothing is likewise refused. This is the
        // single clearest signal that the handle is being looked up at all: the
        // old code returned 0 here, because it never consulted the handle.
        if !report(b"virtgpu_wait_bad_handle_refused", wait_bo(fd, NO_SUCH_HANDLE) != 0) {
            failures += 1;
        }

        // SIMULATE_SYNCOBJ's out-fence fd. Same `ctx_ok` gate as the rest of
        // phase 5: EXECBUFFER is refused before CONTEXT_INIT, so without a
        // context none of this is reachable.
        failures += phase7_simulate_syncobj(fd);
    }

    // ── 6. Release the blob ──────────────────────────────────────────────────
    // Exercised deliberately: repeated runs per boot are the project's way of
    // catching leaks, and a blob BO holds both a buddy allocation and a host
    // resource id until it is closed.
    if blob.bo_handle != 0 {
        let rc = gem_close(fd, blob.bo_handle);
        if !report(b"gem_close_blob", rc == 0) { failures += 1; }
    }

    close(fd);

    // ── Phase 2: per-open-file context isolation ─────────────────────────────
    // Each open file description must own its own 3D context. This regressed
    // when VIRTGPU_CTX_ID was a single process-global slot: a second
    // CONTEXT_INIT (on a second fd) tore down the first client's context and
    // installed its own, so fdA's submissions silently began executing in
    // fdB's context.
    //
    // Note what that means for the assertions below: with the global slot the
    // ioctls all keep returning 0 — fdB's context is live and valid, it just
    // isn't fdA's — so a liveness check proves nothing. Every check that can
    // actually catch the regression compares the *id* the kernel reports for a
    // given open against the id that open was given at CONTEXT_INIT time.
    out(b"--- phase 2: per-open-file context isolation ---\n");

    let fd_a = open(b"/dev/dri/card0\0".as_ptr(), O_RDWR);
    if fd_a < 0 {
        report(b"phase2_open_fdA", false);
        out(b"--- venustest done, failures = ");
        out_u64((failures + 1) as u64);
        out(b" ---\n");
        return failures + 1;
    }

    // 1. CONTEXT_INIT(capset=Venus) on fdA, and remember the id it was given.
    // Everything after this is measured against `ctx_a`.
    if !report(b"phase2_context_init_fdA", ctx_init_venus(fd_a)) { failures += 1; }
    let ctx_a = ctx_id(fd_a);
    out(b"  fdA ctx_id = ");
    out_ctx(ctx_a);
    out(b"\n");
    if !report_ctx_real(b"phase2_ctxid_fdA_nonzero", ctx_a) { failures += 1; }

    let fd_b = open(b"/dev/dri/card0\0".as_ptr(), O_RDWR);
    if fd_b < 0 {
        report(b"phase2_open_fdB", false);
        close(fd_a);
        out(b"--- venustest done, failures = ");
        out_u64((failures + 1) as u64);
        out(b" ---\n");
        return failures + 1;
    }

    // 2. CONTEXT_INIT(capset=Venus) on fdB — a second, independent open file.
    if !report(b"phase2_context_init_fdB", ctx_init_venus(fd_b)) { failures += 1; }
    let ctx_b = ctx_id(fd_b);
    out(b"  fdB ctx_id = ");
    out_ctx(ctx_b);
    out(b"\n");
    if !report_ctx_real(b"phase2_ctxid_fdB_nonzero", ctx_b) { failures += 1; }

    // 3. Two independent opens must not share a context. With one global slot
    // there is only one id in existence, so fdB reports what fdA reports.
    if !report_ctx_ne(b"phase2_ctxid_fdB_differs_from_fdA", ctx_a, ctx_b) { failures += 1; }

    // 4. ★ THE regression check. fdA's context id must be untouched by fdB's
    // CONTEXT_INIT. A global slot now holds fdB's id, so asking fdA reports
    // fdB's context — which is exactly the defect, and exactly what an
    // "ioctl returned 0" check cannot see, because fdB's context is live.
    if !report_ctx_eq(b"phase2_ctxid_fdA_survives_fdB_init", ctx_a, ctx_id(fd_a)) {
        failures += 1;
    }

    // 5. Liveness alongside identity: submitting on fdA must still work.
    if !report(b"phase2_execbuffer_fdA_after_fdB_init", exec_noop(fd_a)) { failures += 1; }

    // 6. fdB's own context must independently still work too.
    if !report(b"phase2_execbuffer_fdB", exec_noop(fd_b)) { failures += 1; }

    // 7. Re-running CONTEXT_INIT on fdA with the same capset must be
    // idempotent (re-init of one's own context, not an error).
    if !report(b"phase2_context_init_fdA_idempotent", ctx_init_venus(fd_a)) { failures += 1; }

    // 8. ★ And idempotent means the SAME context, not a fresh one. The global
    // implementation tore down whatever context was current and created a new
    // one on every CONTEXT_INIT, so fdA's id changes here.
    if !report_ctx_eq(b"phase2_ctxid_fdA_unchanged_by_reinit", ctx_a, ctx_id(fd_a)) {
        failures += 1;
    }

    // 9. Closing fdB must destroy only fdB's context — fdA keeps its own id…
    close(fd_b);
    if !report_ctx_eq(b"phase2_ctxid_fdA_after_close_fdB", ctx_a, ctx_id(fd_a)) {
        failures += 1;
    }

    // 10. …and keeps working.
    if !report(b"phase2_execbuffer_fdA_after_close_fdB", exec_noop(fd_a)) { failures += 1; }

    // 11. A dup() shares the open file description, and therefore the context:
    // fdC must report fdA's id, not a new one.
    let fd_c = dup(fd_a);
    let dup_ok = fd_c >= 0;
    let ctx_c = if dup_ok { ctx_id(fd_c) } else { CTX_UNKNOWN };
    if !report_ctx_eq(b"phase2_ctxid_fdC_dup_shares_fdA", ctx_a, ctx_c) { failures += 1; }

    // 12. Closing the original fd number must not tear down the context the
    // dup still refers to — the open outlives the fd.
    close(fd_a);
    let ctx_c_after = if dup_ok { ctx_id(fd_c) } else { CTX_UNKNOWN };
    if !report_ctx_eq(b"phase2_ctxid_fdC_after_close_fdA", ctx_a, ctx_c_after) {
        failures += 1;
    }

    // 13. Liveness on the surviving dup.
    let exec_c_ok = dup_ok && exec_noop(fd_c);
    if !report(b"phase2_execbuffer_fdC_dup_after_close_fdA", exec_c_ok) {
        failures += 1;
    }

    // 14-16. fork() shares the open file description across processes too: the
    // child must see the SAME context on the inherited fd, and the child's exit
    // must not retire the context the parent still uses on that very fd.
    {
        let n_ctx_child = b"phase2_ctxid_fork_child_inherits";
        let n_ctx_after = b"phase2_ctxid_fdC_survives_child_exit";
        let n_exec = b"phase2_execbuffer_fork_child_and_parent";
        // A shared page is the only channel: the child reads the id in its own
        // address space, and the parent must see the value, not a COW copy.
        let sh = if dup_ok {
            mmap(
                core::ptr::null_mut(),
                4096,
                PROT_READ | PROT_WRITE,
                MAP_SHARED | MAP_ANONYMOUS,
                -1,
                0,
            )
        } else {
            -1isize as *mut c_void
        };
        if !dup_ok || sh as isize == -1 {
            if !report(n_ctx_child, false) { failures += 1; }
            if !report(n_ctx_after, false) { failures += 1; }
            if !report(n_exec, false) { failures += 1; }
        } else {
            let ctx_slot = sh as *mut u64;
            let flag = (sh as *mut u8).add(8);
            *ctx_slot = 0;
            *flag = 0;

            let r = fork();
            if r == 0 {
                *ctx_slot = ctx_id(fd_c);
                *flag = if exec_noop(fd_c) { 1 } else { 0 };
                _exit(0);
            }
            if r < 0 {
                if !report(n_ctx_child, false) { failures += 1; }
                if !report(n_ctx_after, false) { failures += 1; }
                if !report(n_exec, false) { failures += 1; }
            } else {
                let mut status: c_int = 0;
                waitpid(r, &mut status, 0);
                let reaped = wifexited(status) && wexitstatus(status) == 0;

                // The inherited fd is the same open, so the same context id.
                if !report_ctx_eq(n_ctx_child, ctx_a, if reaped { *ctx_slot } else { CTX_UNKNOWN }) {
                    failures += 1;
                }
                // The child exiting closed its copy of the fd; the parent's
                // open must be untouched by that.
                if !report_ctx_eq(n_ctx_after, ctx_a, ctx_id(fd_c)) { failures += 1; }

                let child_ok = reaped && *flag == 1;
                let parent_exec_ok = exec_noop(fd_c);
                if !report(n_exec, child_ok && parent_exec_ok) { failures += 1; }
            }
        }
    }

    close(fd_c);

    // ── Phase 3: per-open context slot exhaustion ────────────────────────────
    // MAX_GPU_CTXS in drivers/src/drm_device_interface.rs is 16, and running
    // out of slots is new, otherwise-untested code. Requirements: 16 opens get
    // 16 DISTINCT contexts (not one aliased one), the 17th is refused cleanly
    // rather than panicking or silently handing back somebody else's context,
    // and closing them all returns the slots.
    //
    // Assumes venustest is the only client holding 3D contexts, which is true
    // when it is run from the shell; a live compositor would hold one and shift
    // the boundary by one.
    out(b"--- phase 3: per-open context slot exhaustion ---\n");
    {
        // The cap is MAX_GPU_CTXS (256 since lane procpool); the kernel
        // reports how many slots are free right now, so the boundary is exact
        // whatever else holds a context. Older kernels: the historical 16.
        const N_MAX: usize = 256;
        // (The main fd is closed by now: ask through a probe open, which
        // holds no context of its own.)
        let probe = open(b"/dev/dri/card0\0".as_ptr(), O_RDWR);
        let free = if probe >= 0 { getparam_quiet(probe, VIRTGPU_PARAM_LEANDROS_FREE_CTXS) } else { u64::MAX };
        if probe >= 0 { close(probe); }
        let n_ctx: usize = if free == u64::MAX || free == 0 { 16 } else { (free as usize).min(N_MAX) };
        let n_try: usize = n_ctx + 1;
        out(b"  free context slots = "); out_u64(n_ctx as u64); out(b"\n");
        let mut fds = [-1i32; N_MAX + 1];
        let mut ids = [0u64; N_MAX + 1];
        let mut init_ok = [false; N_MAX + 1];

        let mut opened = 0usize;
        for i in 0..n_try {
            fds[i] = open(b"/dev/dri/card0\0".as_ptr(), O_RDWR);
            if fds[i] < 0 { break; }
            opened += 1;
        }
        if !report(b"phase3_open_17_fds", opened == n_try) { failures += 1; }

        for i in 0..opened {
            init_ok[i] = ctx_init_venus(fds[i]);
        }
        // Read the ids only once EVERY init has run, never right after each
        // one. Read eagerly, each fd would report the context that had just
        // been created — which a single global slot also satisfies. Read at the
        // end, 16 distinct ids can only come from 16 separate bindings.
        for i in 0..opened {
            ids[i] = ctx_id(fds[i]);
        }

        // The first 16 must each have succeeded with a real, unique id.
        let mut distinct_ok = opened >= n_ctx;
        for i in 0..n_ctx.min(opened) {
            if !init_ok[i] || ids[i] == 0 || ids[i] == CTX_UNKNOWN {
                distinct_ok = false;
            }
            for j in 0..i {
                if ids[j] == ids[i] { distinct_ok = false; }
            }
        }
        out(b"  ctx ids:");
        for i in 0..opened {
            out(b" ");
            out_ctx(ids[i]);
            if !init_ok[i] { out(b"(init-failed)"); }
        }
        out(b"\n");
        // Other contexts opening/closing while the slots are probed make the
        // count (and so this check) racy: say so once instead.
        if free != u64::MAX && free < 255 {
            out(b"  another process holds a GPU context (free slots = "); out_u64(free);
            out(b"): boot with nvrm.desktop=0\n");
            if !report(b"phase3_sole_gpu_client", false) { failures += 1; }
        } else if !report(b"phase3_16_contexts_distinct", distinct_ok) { failures += 1; }

        // The 17th must fail the ioctl outright…
        let refused = opened == n_try && !init_ok[n_ctx];
        if !report(b"phase3_17th_context_init_refused", refused) { failures += 1; }

        // …and must not have been left holding anyone's context.
        let orphan_ok = opened == n_try && ids[n_ctx] == 0;
        if !orphan_ok && opened == n_try {
            out(b"  17th open ctx_id = ");
            out_ctx(ids[n_ctx]);
            out(b" (expected 0)\n");
        }
        if !report(b"phase3_17th_has_no_context", orphan_ok) { failures += 1; }

        for i in 0..opened {
            close(fds[i]);
        }

        // Slots must have come back: a fresh open still gets a context. (If the
        // kernel leaked them, this fails while everything above still passes.)
        let fd_fresh = open(b"/dev/dri/card0\0".as_ptr(), O_RDWR);
        let mut reclaimed = false;
        if fd_fresh >= 0 {
            if ctx_init_venus(fd_fresh) {
                let id = ctx_id(fd_fresh);
                reclaimed = id != 0 && id != CTX_UNKNOWN;
                if !reclaimed {
                    out(b"  fresh open ctx_id = ");
                    out_ctx(id);
                    out(b"\n");
                }
            }
            close(fd_fresh);
        }
        if !report(b"phase3_slots_reclaimed_after_close", reclaimed) { failures += 1; }
    }

    // ── Phase 4: per-open BO ownership, and the per-open fence ───────────────
    // The BO handle space is process-global here (upstream gives each drm_file
    // its own handle table), so isolation is enforced by an owner tag instead:
    // a handle belonging to another open must read as a handle that does not
    // exist. Four ioctls consume a handle and all four must agree — MAP,
    // RESOURCE_INFO, WAIT and GEM_CLOSE — because scoping only some of them
    // would leave a BO that one open can close but not describe.
    //
    // GEM_CLOSE is the one that matters most and is the hardest to observe: it
    // reports success either way (a handle you do not own names nothing, and
    // closing a nonexistent handle has always been success). It is tested
    // indirectly — fdB closes fdA's handle, then fdA must still be able to use
    // it, which is only true if fdB's close was correctly a no-op.
    out(b"--- phase 4: per-open BO ownership + per-open fence ---\n");
    {
        let fd_a = open(b"/dev/dri/card0\0".as_ptr(), O_RDWR);
        let fd_b = open(b"/dev/dri/card0\0".as_ptr(), O_RDWR);
        if fd_a < 0 || fd_b < 0 {
            if !report(b"phase4_open_two_fds", false) { failures += 1; }
        } else {
            report(b"phase4_open_two_fds", true);
            let a_ctx = ctx_init_venus(fd_a);
            let b_ctx = ctx_init_venus(fd_b);
            if !report(b"phase4_context_init_both", a_ctx && b_ctx) { failures += 1; }

            // fdA creates a blob. fdB never learns the handle through any legal
            // channel — the test hands it over precisely to prove the kernel
            // refuses it anyway.
            const P4_BLOB_SIZE: u64 = 64 * 1024;
            let mut blob = DrmVirtgpuResourceCreateBlob {
                blob_mem: VIRTGPU_BLOB_MEM_GUEST,
                blob_flags: VIRTGPU_BLOB_FLAG_USE_MAPPABLE,
                size: P4_BLOB_SIZE,
                ..Default::default()
            };
            let rc = ioctl(fd_a, DRM_IOCTL_VIRTGPU_RESOURCE_CREATE_BLOB, &mut blob as *mut _);
            let have = rc == 0 && blob.bo_handle != 0;
            if !report(b"phase4_blob_created_on_fdA", have) { failures += 1; }

            if have {
                let h = blob.bo_handle;

                // The owner can reach its own BO through every one of them.
                let own_ok = map_bo_rc(fd_a, h) == 0
                    && resource_info_rc(fd_a, h) == 0
                    && wait_bo(fd_a, h) == 0
                    && exec_with_bos(fd_a, &[h]) == 0;
                if !report(b"phase4_owner_can_use_own_bo", own_ok) { failures += 1; }

                // …and the other open cannot reach it through any of them.
                if !report(b"phase4_other_open_map_refused", map_bo_rc(fd_b, h) != 0) {
                    failures += 1;
                }
                if !report(b"phase4_other_open_info_refused", resource_info_rc(fd_b, h) != 0) {
                    failures += 1;
                }
                if !report(b"phase4_other_open_wait_refused", wait_bo(fd_b, h) != 0) {
                    failures += 1;
                }
                if !report(b"phase4_other_open_exec_refused", exec_with_bos(fd_b, &[h]) != 0) {
                    failures += 1;
                }

                // fdB closing fdA's handle must be a no-op, not a teardown of
                // fdA's resource. Reported success either way, so the proof is
                // that fdA still works afterwards.
                let _ = gem_close(fd_b, h);
                let survived = resource_info_rc(fd_a, h) == 0 && wait_bo(fd_a, h) == 0;
                if !report(b"phase4_bo_survives_close_by_other_open", survived) {
                    failures += 1;
                }

                // MODE_DESTROY_DUMB retires handles through the same path as
                // GEM_CLOSE (upstream's drm_gem_handle_delete is literally
                // shared between the two ioctls), so it inherits the per-open
                // ownership test commit 49399f9 landed. fdB destroying fdA's
                // handle must therefore be the same no-op the GEM_CLOSE above
                // is, and the proof is again that fdA still works afterwards.
                // Mesa reaches this: its kms-dri winsys releases every handle
                // it owns with DESTROY_DUMB and never with GEM_CLOSE
                // (kms_dri_sw_winsys.c:295, return value discarded).
                let mut dd_b = h;
                ioctl(fd_b, DRM_IOCTL_MODE_DESTROY_DUMB, &mut dd_b as *mut _);
                let survived_dd = resource_info_rc(fd_a, h) == 0 && wait_bo(fd_a, h) == 0;
                if !report(b"phase4_other_open_destroy_dumb_refused", survived_dd) {
                    failures += 1;
                }

                // ── The per-open fence ───────────────────────────────────────
                // While the submitting fence was one process-global atomic, an
                // open that had never submitted still reported whichever open
                // submitted last. fdB has submitted nothing that succeeded, so
                // its fence must be 0 while fdA's is not.
                let fence_a = getparam_quiet(fd_a, VIRTGPU_PARAM_LEANDROS_LAST_FENCE);
                let fence_b = getparam_quiet(fd_b, VIRTGPU_PARAM_LEANDROS_LAST_FENCE);
                out(b"  fdA last_fence = ");
                out_u64(fence_a);
                out(b", fdB last_fence = ");
                out_u64(fence_b);
                out(b"\n");
                if !report(b"phase4_fence_fdA_nonzero", fence_a != 0 && fence_a != u64::MAX) {
                    failures += 1;
                }
                if !report(b"phase4_fence_fdB_zero_until_it_submits", fence_b == 0) {
                    failures += 1;
                }

                // Once fdB does submit, its fence advances and — the actual
                // regression check — fdA's does NOT move with it.
                let submitted = exec_with_bos(fd_b, &[]) == 0;
                let fence_b2 = getparam_quiet(fd_b, VIRTGPU_PARAM_LEANDROS_LAST_FENCE);
                let fence_a2 = getparam_quiet(fd_a, VIRTGPU_PARAM_LEANDROS_LAST_FENCE);
                if !report(b"phase4_fence_fdB_advances_on_submit", submitted && fence_b2 != 0) {
                    failures += 1;
                }
                if !report(b"phase4_fence_fdA_unmoved_by_fdB_submit", fence_a2 == fence_a) {
                    failures += 1;
                }

                if !report(b"phase4_owner_gem_close", gem_close(fd_a, h) == 0) { failures += 1; }
            }
        }
        if fd_a >= 0 { close(fd_a); }
        if fd_b >= 0 { close(fd_b); }
    }

    // ── phase 5: PRIME/dmabuf export of blob BOs ─────────────────────────────
    //
    // WHY THIS EXISTS. `PRIME_HANDLE_TO_FD` used to resolve handles only through
    // the dumb-buffer registry, so it answered EINVAL for every blob. That is
    // the single gate on `vkGetMemoryFdKHR`, which Mesa's WSI calls for every
    // swapchain image on every DRM-image path — headless, display and Wayland
    // dmabuf alike — which is exactly why offscreen rendering worked while no
    // WSI surface could be created at all.
    //
    // The two shapes are asserted separately because they are backed
    // differently and only one of them is mappable:
    //   * a GUEST blob owns contiguous guest pages, so its exported fd must
    //     alias them, coherently, the way a dumb buffer's does;
    //   * a HOST3D blob owns NO guest pages. Its export must still SUCCEED —
    //     Mesa exports device-local memory during
    //     `wsi_drm_check_dma_buf_sync_file_import_export` — but mmap of that fd
    //     must FAIL. Handing out zeroed anonymous frames instead would be a
    //     silent coherence bug presenting as a Vulkan bug, and that is what a
    //     growable page list would have produced.
    //
    // The size assertion uses a deliberately NON-power-of-two blob: the buddy
    // allocation rounds 0x3000 up to 0x4000, so an fd reporting 0x4000 would
    // prove the export is describing the allocator rather than the resource.
    // Mesa's kms_swrast PRIME importer takes `lseek(fd, 0, SEEK_END)` verbatim
    // as the buffer size.
    out(b"--- phase 5: PRIME export of blob BOs ---\n");
    {
        let fd_a = open(b"/dev/dri/card0\0".as_ptr(), O_RDWR);
        let fd_b = open(b"/dev/dri/card0\0".as_ptr(), O_RDWR);
        if fd_a < 0 || fd_b < 0 {
            if !report(b"phase5_open_two_fds", false) { failures += 1; }
        } else {
            let a_ctx = ctx_init_venus(fd_a);
            let b_ctx = ctx_init_venus(fd_b);
            if !report(b"phase5_context_init_both", a_ctx && b_ctx) { failures += 1; }

            const P5_BLOB_SIZE: u64 = 0x3000;
            let mut blob = DrmVirtgpuResourceCreateBlob {
                blob_mem: VIRTGPU_BLOB_MEM_GUEST,
                blob_flags: VIRTGPU_BLOB_FLAG_USE_MAPPABLE,
                size: P5_BLOB_SIZE,
                ..Default::default()
            };
            let rc = ioctl(fd_a, DRM_IOCTL_VIRTGPU_RESOURCE_CREATE_BLOB, &mut blob as *mut _);
            let have = rc == 0 && blob.bo_handle != 0;
            if !report(b"phase5_guest_blob_created", have) { failures += 1; }

            if have {
                let h = blob.bo_handle;

                let mut ph = DrmPrimeHandle { handle: h, flags: 0, fd: -1 };
                let exported =
                    ioctl(fd_a, DRM_IOCTL_PRIME_HANDLE_TO_FD, &mut ph as *mut _) == 0
                        && ph.fd >= 0;
                if !report(b"phase5_prime_export_guest_blob", exported) { failures += 1; }

                if exported {
                    let sz = lseek(ph.fd, 0, SEEK_END);
                    if sz != P5_BLOB_SIZE as i64 {
                        out(b"  expected size ");
                        out_u64(P5_BLOB_SIZE);
                        out(b", got ");
                        out_u64(sz as u64);
                        out(b"\n");
                    }
                    if !report(b"phase5_prime_export_reports_resource_size",
                               sz == P5_BLOB_SIZE as i64) { failures += 1; }

                    let mut ph2 = DrmPrimeHandle { handle: 0, flags: 0, fd: ph.fd };
                    let rt = ioctl(fd_a, DRM_IOCTL_PRIME_FD_TO_HANDLE, &mut ph2 as *mut _) == 0
                        && ph2.handle == h;
                    if !report(b"phase5_prime_roundtrip_guest_blob", rt) { failures += 1; }

                    // The exported fd aliases the very pages VIRTGPU_MAP hands
                    // out — the same coherence drmsmoke asserts for a dumb
                    // buffer, and the only assertion here that can tell a real
                    // export from an fd over unrelated memory.
                    let mut map = DrmVirtgpuMap { offset: 0, handle: h, pad: 0 };
                    let mut alias_ok = false;
                    if ioctl(fd_a, DRM_IOCTL_VIRTGPU_MAP, &mut map as *mut _) == 0 {
                        let dp = mmap(core::ptr::null_mut(), P5_BLOB_SIZE as size_t,
                                      PROT_READ | PROT_WRITE, MAP_SHARED, ph.fd, 0);
                        let cp = mmap(core::ptr::null_mut(), P5_BLOB_SIZE as size_t,
                                      PROT_READ | PROT_WRITE, MAP_SHARED,
                                      fd_a, map.offset as i64);
                        if dp as isize > 0 && cp as isize > 0 {
                            *(dp as *mut u32) = 0x5EED_1234;
                            alias_ok = *(cp as *const u32) == 0x5EED_1234;
                        }
                    }
                    if !report(b"phase5_prime_mmap_alias_guest_blob", alias_ok) { failures += 1; }

                    // A borrowed dmabuf export is not resizable, and SHRINK is
                    // the dangerous direction: the frame list is the DRM
                    // layer's order-N buddy block, so dropping entries off the
                    // end calls unref_or_free(frame, 0) on the tail of it —
                    // order-0 frees out of an order-2 allocation, which is
                    // allocator corruption rather than a leak. This blob is
                    // 0x3000 backed by 4 frames, so truncating to 0x1000 would
                    // free 3 of them individually. Must be refused outright.
                    let shrink_refused = ftruncate(ph.fd, 0x1000) != 0;
                    if !report(b"phase5_dmabuf_export_not_truncatable", shrink_refused) {
                        failures += 1;
                    }

                    close(ph.fd);
                }

                // Scoping survives the new resolver: an open that cannot MAP,
                // describe or wait on a BO must not be able to export it either.
                let mut phb = DrmPrimeHandle { handle: h, flags: 0, fd: -1 };
                let refused =
                    ioctl(fd_b, DRM_IOCTL_PRIME_HANDLE_TO_FD, &mut phb as *mut _) != 0;
                if !report(b"phase5_other_open_export_refused", refused) { failures += 1; }

                let _ = gem_close(fd_a, h);
            }

            // Host-side blob: export must succeed, mmap must not.
            let mut hblob = DrmVirtgpuResourceCreateBlob {
                blob_mem: VIRTGPU_BLOB_MEM_HOST3D,
                blob_flags: VIRTGPU_BLOB_FLAG_USE_MAPPABLE,
                size: 0x1000,
                ..Default::default()
            };
            let hrc = ioctl(fd_a, DRM_IOCTL_VIRTGPU_RESOURCE_CREATE_BLOB,
                            &mut hblob as *mut _);
            if hrc == 0 && hblob.bo_handle != 0 {
                let hh = hblob.bo_handle;
                let mut ph = DrmPrimeHandle { handle: hh, flags: 0, fd: -1 };
                let ok = ioctl(fd_a, DRM_IOCTL_PRIME_HANDLE_TO_FD, &mut ph as *mut _) == 0
                    && ph.fd >= 0;
                if !report(b"phase5_prime_export_host3d_blob", ok) { failures += 1; }
                if ok {
                    let p = mmap(core::ptr::null_mut(), 0x1000, PROT_READ | PROT_WRITE,
                                 MAP_SHARED, ph.fd, 0);
                    if !report(b"phase5_host3d_export_is_not_mappable", p as isize <= 0) {
                        failures += 1;
                    }

                    // mmap is not the only way into the frame list. A token fd
                    // reports len = the resource size but owns NO frames, so
                    // read() and write() must both stop at the frames that
                    // actually exist rather than at EOF.
                    //
                    // READ: the clamp this asserts is not politeness. Without
                    // it, `n` is bounded only by `len`, and vmo_copy_out
                    // indexes pages[0] of an EMPTY Vec — an out-of-bounds panic
                    // in kernel context. So the failing form of this assertion
                    // is a KERNEL PANIC, not a wrong return value; see the
                    // report. A short read of 0 is the correct answer: there
                    // are no bytes here, only a handle.
                    let mut rbuf = [0u8; 8];
                    let nread = read(ph.fd, rbuf.as_mut_ptr() as *mut c_void, 8);
                    if !report(b"phase5_host3d_export_reads_short", nread == 0) {
                        failures += 1;
                    }

                    // WRITE: growing here would append a zeroed anonymous frame
                    // that vmo_free_slot never frees (it returns early for a
                    // borrowed VMO), so the write would both leak and pretend
                    // to have stored bytes into a host resource it never
                    // touched. ENOSPC is the honest answer.
                    let wbuf = [0xA5u8; 8];
                    let nwrote = write(ph.fd, wbuf.as_ptr() as *const c_void, 8);
                    if !report(b"phase5_host3d_export_refuses_write", nwrote < 0) {
                        failures += 1;
                    }

                    close(ph.fd);
                }
                let _ = gem_close(fd_a, hh);
            } else {
                out(b"  (no host3d blob on this host - skipping host-side export checks)\n");
            }
        }
        if fd_a >= 0 { close(fd_a); }
        if fd_b >= 0 { close(fd_b); }
    }

    // ── phase 5b: PRIME import of a blob into ANOTHER open ───────────────────
    //
    // WHY THIS EXISTS. `PRIME_FD_TO_HANDLE` used to echo the EXPORTER's gem
    // handle across the fd. Blob handles are scoped to the open that created
    // them, so the very next ioctl the importer issued on that handle —
    // RESOURCE_INFO, which Mesa's Venus backend runs in
    // `virtgpu_bo_create_from_dma_buf` — was refused as an unknown handle.
    // Under Zink that is cosmic-comp importing a client's `zwp_linux_dmabuf`
    // buffer: the import failed, the compositor answered `create_immed` with a
    // protocol error, and cosmic-panel died on every start. Upstream's
    // `drm_gem_prime_fd_to_handle` gives each drm_file its own handle on the
    // shared object; this asserts that shape, both directions of isolation,
    // the dedup of a repeat import, and that the importer's handle alone keeps
    // the object alive once the exporter has let go.
    //
    // The HOST3D half is the Zink scanout shape exactly: a buffer rendered on
    // the render node, exported, imported on card0 by `zink_bo_get_kms_handle`,
    // and handed to ADDFB2 — which must accept the importer's handle, and must
    // refuse a handle the open cannot reach rather than build a framebuffer
    // over guest address 0.
    out(b"--- phase 5b: PRIME import of a blob into another open ---\n");
    {
        let fd_a = open(b"/dev/dri/card0\0".as_ptr(), O_RDWR);
        let fd_b = open(b"/dev/dri/card0\0".as_ptr(), O_RDWR);
        if fd_a < 0 || fd_b < 0 {
            if !report(b"phase5b_open_two_fds", false) { failures += 1; }
        } else {
            let _ = ctx_init_venus(fd_a);
            let _ = ctx_init_venus(fd_b);

            const P5B_SIZE: u64 = 0x3000;
            let mut blob = DrmVirtgpuResourceCreateBlob {
                blob_mem: VIRTGPU_BLOB_MEM_GUEST,
                blob_flags: VIRTGPU_BLOB_FLAG_USE_MAPPABLE,
                size: P5B_SIZE,
                ..Default::default()
            };
            let rc = ioctl(fd_a, DRM_IOCTL_VIRTGPU_RESOURCE_CREATE_BLOB, &mut blob as *mut _);
            let have = rc == 0 && blob.bo_handle != 0;
            if !report(b"phase5b_guest_blob_created", have) { failures += 1; }
            if have {
                let h = blob.bo_handle;
                let mut ph = DrmPrimeHandle { handle: h, flags: 0, fd: -1 };
                let exported =
                    ioctl(fd_a, DRM_IOCTL_PRIME_HANDLE_TO_FD, &mut ph as *mut _) == 0 && ph.fd >= 0;
                if !report(b"phase5b_export", exported) { failures += 1; }
                if exported {
                    let mut pb = DrmPrimeHandle { handle: 0, flags: 0, fd: ph.fd };
                    let imported =
                        ioctl(fd_b, DRM_IOCTL_PRIME_FD_TO_HANDLE, &mut pb as *mut _) == 0
                            && pb.handle != 0;
                    if !report(b"phase5b_import_into_other_open", imported) { failures += 1; }
                    if imported {
                        let hb = pb.handle;
                        if !report(b"phase5b_importer_gets_own_handle", hb != h) { failures += 1; }

                        let mut ia = DrmVirtgpuResourceInfo { bo_handle: h, res_handle: 0, size: 0, blob_mem: 0 };
                        let mut ib = DrmVirtgpuResourceInfo { bo_handle: hb, res_handle: 0, size: 0, blob_mem: 0 };
                        let ra = ioctl(fd_a, DRM_IOCTL_VIRTGPU_RESOURCE_INFO, &mut ia as *mut _) == 0;
                        let rb = ioctl(fd_b, DRM_IOCTL_VIRTGPU_RESOURCE_INFO, &mut ib as *mut _) == 0;
                        if !report(b"phase5b_importer_resource_info", rb) { failures += 1; }
                        let same = ra && rb && ia.res_handle != 0 && ia.res_handle == ib.res_handle
                            && ib.size as u64 == P5B_SIZE && ib.blob_mem == VIRTGPU_BLOB_MEM_GUEST;
                        if !report(b"phase5b_import_names_same_resource", same) { failures += 1; }

                        // The importer maps the very pages the exporter maps.
                        let mut alias_ok = false;
                        let mut ma = DrmVirtgpuMap { offset: 0, handle: h, pad: 0 };
                        let mut mb = DrmVirtgpuMap { offset: 0, handle: hb, pad: 0 };
                        let map_ok = ioctl(fd_b, DRM_IOCTL_VIRTGPU_MAP, &mut mb as *mut _) == 0;
                        if !report(b"phase5b_importer_can_map", map_ok) { failures += 1; }
                        if map_ok && ioctl(fd_a, DRM_IOCTL_VIRTGPU_MAP, &mut ma as *mut _) == 0 {
                            let pa = mmap(core::ptr::null_mut(), P5B_SIZE as size_t,
                                          PROT_READ | PROT_WRITE, MAP_SHARED, fd_a, ma.offset as i64);
                            let pbm = mmap(core::ptr::null_mut(), P5B_SIZE as size_t,
                                           PROT_READ | PROT_WRITE, MAP_SHARED, fd_b, mb.offset as i64);
                            if pa as isize > 0 && pbm as isize > 0 {
                                *(pa as *mut u32) = 0x1A5B_C0DE;
                                alias_ok = *(pbm as *const u32) == 0x1A5B_C0DE;
                            }
                        }
                        if !report(b"phase5b_import_aliases_exporter_pages", alias_ok) { failures += 1; }

                        // Isolation runs both ways: the exporter cannot use the
                        // importer's handle any more than the reverse.
                        if !report(b"phase5b_exporter_cannot_reach_importer_handle",
                                   resource_info_rc(fd_a, hb) != 0) { failures += 1; }

                        // A repeat import answers with the handle already held,
                        // and a self-import with the original.
                        let mut pb2 = DrmPrimeHandle { handle: 0, flags: 0, fd: ph.fd };
                        let dedup = ioctl(fd_b, DRM_IOCTL_PRIME_FD_TO_HANDLE, &mut pb2 as *mut _) == 0
                            && pb2.handle == hb;
                        if !report(b"phase5b_repeat_import_dedups", dedup) { failures += 1; }
                        let mut pa2 = DrmPrimeHandle { handle: 0, flags: 0, fd: ph.fd };
                        let selfi = ioctl(fd_a, DRM_IOCTL_PRIME_FD_TO_HANDLE, &mut pa2 as *mut _) == 0
                            && pa2.handle == h;
                        if !report(b"phase5b_self_import_returns_original", selfi) { failures += 1; }

                        // Lifetime: the exporter drops its handle AND its fd; the
                        // importer's handle is a reference of its own.
                        let _ = gem_close(fd_a, h);
                        close(ph.fd);
                        if !report(b"phase5b_importer_handle_keeps_object_alive",
                                   resource_info_rc(fd_b, hb) == 0) { failures += 1; }
                        if !report(b"phase5b_importer_gem_close", gem_close(fd_b, hb) == 0) { failures += 1; }
                        if !report(b"phase5b_importer_handle_gone_after_close",
                                   resource_info_rc(fd_b, hb) != 0) { failures += 1; }
                    } else {
                        close(ph.fd);
                        let _ = gem_close(fd_a, h);
                    }
                } else {
                    let _ = gem_close(fd_a, h);
                }
            }

            // HOST3D: the Zink scanout shape.
            let mut hblob = DrmVirtgpuResourceCreateBlob {
                blob_mem: VIRTGPU_BLOB_MEM_HOST3D,
                blob_flags: VIRTGPU_BLOB_FLAG_USE_MAPPABLE,
                size: 32 * 32 * 4,
                ..Default::default()
            };
            let hrc = ioctl(fd_a, DRM_IOCTL_VIRTGPU_RESOURCE_CREATE_BLOB, &mut hblob as *mut _);
            if hrc == 0 && hblob.bo_handle != 0 {
                let hh = hblob.bo_handle;
                let mut ph = DrmPrimeHandle { handle: hh, flags: 0, fd: -1 };
                let exported =
                    ioctl(fd_a, DRM_IOCTL_PRIME_HANDLE_TO_FD, &mut ph as *mut _) == 0 && ph.fd >= 0;
                let mut pb = DrmPrimeHandle { handle: 0, flags: 0, fd: ph.fd };
                let imported = exported
                    && ioctl(fd_b, DRM_IOCTL_PRIME_FD_TO_HANDLE, &mut pb as *mut _) == 0
                    && pb.handle != 0 && pb.handle != hh;
                if !report(b"phase5b_host3d_import_into_other_open", imported) { failures += 1; }
                if imported {
                    let hb = pb.handle;
                    let mut ib = DrmVirtgpuResourceInfo { bo_handle: hb, res_handle: 0, size: 0, blob_mem: 0 };
                    let rb = ioctl(fd_b, DRM_IOCTL_VIRTGPU_RESOURCE_INFO, &mut ib as *mut _) == 0
                        && ib.blob_mem == VIRTGPU_BLOB_MEM_HOST3D && ib.res_handle != 0;
                    if !report(b"phase5b_host3d_import_resource_info", rb) { failures += 1; }

                    // The importer builds a framebuffer over its handle: no 2D
                    // resource, no backing to attach, just the blob's own host
                    // resource recorded for SET_SCANOUT_BLOB.
                    let fb_b = addfb2_32x32(fd_b, hb);
                    if !report(b"phase5b_addfb2_on_imported_host3d_blob", fb_b != 0) { failures += 1; }
                    if fb_b != 0 {
                        let mut id = fb_b;
                        let _ = ioctl(fd_b, DRM_IOCTL_MODE_RMFB, &mut id as *mut _);
                    }
                    // The exporter's own handle is just as good a framebuffer.
                    let fb_a = addfb2_32x32(fd_a, hh);
                    if !report(b"phase5b_addfb2_on_exporter_host3d_blob", fb_a != 0) { failures += 1; }
                    if fb_a != 0 {
                        let mut id = fb_a;
                        let _ = ioctl(fd_a, DRM_IOCTL_MODE_RMFB, &mut id as *mut _);
                    }
                    // A handle this open cannot reach is refused, not wrapped in
                    // a framebuffer over guest address 0.
                    if !report(b"phase5b_addfb2_unreachable_handle_refused",
                               addfb2_32x32(fd_a, hb) == 0) { failures += 1; }
                    let _ = gem_close(fd_b, hb);
                }
                if exported { close(ph.fd); }
                let _ = gem_close(fd_a, hh);
            } else {
                out(b"  (no host3d blob on this host - skipping host3d import checks)\n");
            }
        }
        if fd_a >= 0 { close(fd_a); }
        if fd_b >= 0 { close(fd_b); }
    }

    // ── phase 6: an exported dmabuf fd keeps its buffer alive ────────────────
    //
    // WHY THIS EXISTS. `release_blob` / `free_dumb` used to call
    // `mm::buddy::free(phys, order)` the instant the gem handle went away, and
    // `vmo_free_slot` returns early for a borrowed VMO without freeing on the
    // stated grounds that the DRM layer frees the block exactly once. Nothing
    // made the DRM object outlive the exported fd, so this sequence —
    //
    //     h  = RESOURCE_CREATE_BLOB(GUEST, N)
    //     fd = PRIME_HANDLE_TO_FD(h)
    //     GEM_CLOSE(h)
    //     read(fd, buf, N)
    //
    // — read out of frames the buddy allocator had already handed to someone
    // else, and `mmap(fd, MAP_SHARED)` WROTE to them. One unprivileged process,
    // no cross-open work at all. Pre-existing on the dumb path; widened to
    // blobs by the PRIME export.
    //
    // WHY THE CHURN LOOP IS NOT PADDING. `mm::buddy::free` does not scrub, so a
    // `read()` straight after GEM_CLOSE would very often return the pattern
    // anyway and this test would pass against the very bug it exists to catch —
    // exactly the "failed for the wrong reason" trap. The churn allocates
    // same-order blobs, and `virtgpu_handle_resource_create_blob` ZEROES the
    // whole buddy block it is handed, so the moment the freed block comes back
    // round the pattern is destroyed. The allocator's own free-list links are a
    // second, independent destroyer: `push_front` writes next/prev into the
    // first 16 bytes of the block it pushes.
    //
    // WHAT FAILURE LOOKS LIKE, so a red line can be triaged:
    //   * `..._objs_survive_close` FAILs as a WRONG VALUE (0 where 1 was
    //     expected). No error, no crash — the object is simply gone.
    //   * `..._payload_survives_close` FAILs as a WRONG VALUE: `read()` returns
    //     the full count and the bytes are wrong (zeros, or free-list
    //     pointers). It cannot fail as an error code, and it must not panic:
    //     the frames are still mapped in the HHDM, they merely belong to
    //     someone else now.
    //   * `..._objs_zero_after_fd_close` FAILing means the OPPOSITE bug — the
    //     reference is never dropped and every export leaks a buffer.
    //   * `..._alloc_after_release` FAILing means a DOUBLE free reached the
    //     buddy allocator, which is corruption rather than a leak; the next
    //     allocation is the cheapest detector we have. Check the serial log for
    //     `[DRM] bo refcount underflow` at the same time.
    out(b"--- phase 6: exported dmabuf keeps the buffer alive ---\n");
    {
        let fd = open(b"/dev/dri/card0\0".as_ptr(), O_RDWR);
        if fd < 0 {
            if !report(b"phase6_open_card0", false) { failures += 1; }
        } else {
            const P6_SIZE: usize = 0x3000; // deliberately not a power of two
            // The counter is a LeandrOS-private param. A kernel that does not
            // have it is exactly the kernel this test is a regression for, so
            // its absence must NOT skip the payload assertions — those are the
            // ones that read the recycled memory, and they are what makes this
            // fail on an unfixed kernel by construction rather than by
            // agreement. Only the counter assertions are gated.
            let objs0 = getparam_quiet(fd, VIRTGPU_PARAM_LEANDROS_BLOB_OBJS);
            let have_objs = objs0 != u64::MAX;
            if !have_objs {
                out(b"  (no BLOB_OBJS getparam - counter assertions skipped,\n");
                out(b"   payload assertions still run and are the real gate)\n");
            }
            {
                let mut blob = DrmVirtgpuResourceCreateBlob {
                    blob_mem: VIRTGPU_BLOB_MEM_GUEST,
                    blob_flags: VIRTGPU_BLOB_FLAG_USE_MAPPABLE,
                    size: P6_SIZE as u64,
                    ..Default::default()
                };
                let made = ioctl(fd, DRM_IOCTL_VIRTGPU_RESOURCE_CREATE_BLOB,
                                 &mut blob as *mut _) == 0
                    && blob.bo_handle != 0;
                if !report(b"phase6_guest_blob_created", made) { failures += 1; }

                if made {
                    let h = blob.bo_handle;
                    let objs1 = getparam_quiet(fd, VIRTGPU_PARAM_LEANDROS_BLOB_OBJS);
                    if have_objs
                        && !report(b"phase6_create_adds_one_object", objs1 == objs0 + 1)
                    {
                        failures += 1;
                    }

                    // Stamp the pattern through the device mapping — the same
                    // memory the export will alias.
                    let mut m = DrmVirtgpuMap { offset: 0, handle: h, pad: 0 };
                    let mut stamped = false;
                    if ioctl(fd, DRM_IOCTL_VIRTGPU_MAP, &mut m as *mut _) == 0 {
                        let p = mmap(core::ptr::null_mut(), P6_SIZE,
                                     PROT_READ | PROT_WRITE, MAP_SHARED, fd,
                                     m.offset as i64);
                        if p as isize > 0 {
                            let b = p as *mut u8;
                            for i in 0..P6_SIZE { *b.add(i) = pat_byte(i); }
                            stamped = true;
                        }
                    }
                    if !report(b"phase6_pattern_stamped", stamped) { failures += 1; }

                    let mut ph = DrmPrimeHandle { handle: h, flags: 0, fd: -1 };
                    let exported =
                        ioctl(fd, DRM_IOCTL_PRIME_HANDLE_TO_FD, &mut ph as *mut _) == 0
                            && ph.fd >= 0;
                    if !report(b"phase6_exported", exported) { failures += 1; }

                    // Exporting must not mint a second OBJECT. It takes a
                    // reference on the one that exists; a fresh object here
                    // would mean the fd aliases memory nothing else knows about.
                    let objs2 = getparam_quiet(fd, VIRTGPU_PARAM_LEANDROS_BLOB_OBJS);
                    if have_objs && !report(b"phase6_export_adds_no_object", objs2 == objs1) {
                        failures += 1;
                    }

                    // MODE_DESTROY_DUMB must release a BLOB handle, not only a
                    // dumb one. Mesa's kms-dri winsys frees every handle it
                    // owns — the ones it minted with CREATE_DUMB and the ones
                    // it minted with drmPrimeFDToHandle alike — through
                    // DESTROY_DUMB, and GEM_CLOSE appears nowhere in that file
                    // (kms_dri_sw_winsys.c:295, return value discarded). A
                    // DESTROY_DUMB that consults only the dumb registry
                    // therefore leaks one object per import, once imports mint
                    // handles at all. Uses a blob of its own so the export
                    // sequence under test above is left untouched. Gated on the
                    // object counter like the other counter assertions, and
                    // BLOB_BUFFERS entries only exist on a host with blob
                    // support, so this is unrunnable rather than green on a
                    // host that refuses blob=on.
                    if have_objs {
                        let base = getparam_quiet(fd, VIRTGPU_PARAM_LEANDROS_BLOB_OBJS);
                        let mut g = DrmVirtgpuResourceCreateBlob {
                            blob_mem: VIRTGPU_BLOB_MEM_GUEST,
                            blob_flags: VIRTGPU_BLOB_FLAG_USE_MAPPABLE,
                            size: P6_SIZE as u64,
                            ..Default::default()
                        };
                        let g_made =
                            ioctl(fd, DRM_IOCTL_VIRTGPU_RESOURCE_CREATE_BLOB,
                                  &mut g as *mut _) == 0
                                && g.bo_handle != 0;
                        let after_create =
                            getparam_quiet(fd, VIRTGPU_PARAM_LEANDROS_BLOB_OBJS);
                        if g_made {
                            let mut dd = g.bo_handle;
                            ioctl(fd, DRM_IOCTL_MODE_DESTROY_DUMB, &mut dd as *mut _);
                        }
                        let after_destroy =
                            getparam_quiet(fd, VIRTGPU_PARAM_LEANDROS_BLOB_OBJS);

                        let created_one = g_made && after_create == base + 1;
                        let released = created_one && after_destroy == base;
                        if !released {
                            out(b"  DESTROY_DUMB on a blob handle: live objects ");
                            out_u64(base);
                            out(b" -> ");
                            out_param(after_create);
                            out(b" -> ");
                            out_param(after_destroy);
                            out(b" (want back to ");
                            out_u64(base);
                            out(b")\n");
                        }
                        if !report(b"phase6_destroy_dumb_releases_blob_handle", released) {
                            failures += 1;
                        }
                    }

                    if exported && stamped {
                        // ── the sequence ────────────────────────────────────
                        let _ = gem_close(fd, h);

                        let objs3 = getparam_quiet(fd, VIRTGPU_PARAM_LEANDROS_BLOB_OBJS);
                        if have_objs && objs3 != objs1 {
                            out(b"  after GEM_CLOSE: expected ");
                            out_u64(objs1);
                            out(b" live objects, got ");
                            out_param(objs3);
                            out(b"\n");
                        }
                        if have_objs && !report(b"phase6_objs_survive_close", objs3 == objs1) {
                            failures += 1;
                        }

                        // Force the freed frames back into circulation. Each
                        // create zeroes its whole buddy block, so if GEM_CLOSE
                        // really returned ours, this destroys the pattern.
                        const CHURN: usize = 8;
                        let mut churn = [0u32; CHURN];
                        for slot in churn.iter_mut() {
                            let mut z = DrmVirtgpuResourceCreateBlob {
                                blob_mem: VIRTGPU_BLOB_MEM_GUEST,
                                blob_flags: VIRTGPU_BLOB_FLAG_USE_MAPPABLE,
                                size: P6_SIZE as u64,
                                ..Default::default()
                            };
                            if ioctl(fd, DRM_IOCTL_VIRTGPU_RESOURCE_CREATE_BLOB,
                                     &mut z as *mut _) == 0
                            {
                                *slot = z.bo_handle;
                            }
                        }

                        // THE HAZARD ASSERTION. Read the exported fd and
                        // require every byte of the pattern back.
                        let mut intact = lseek(ph.fd, 0, SEEK_SET) == 0;
                        let mut rbuf = [0u8; 256];
                        let mut off = 0usize;
                        let mut bad_at = usize::MAX;
                        while intact && off < P6_SIZE {
                            let want = rbuf.len().min(P6_SIZE - off);
                            let got = read(ph.fd, rbuf.as_mut_ptr() as *mut c_void, want);
                            if got <= 0 { intact = false; break; }
                            for (i, &b) in rbuf.iter().take(got as usize).enumerate() {
                                if b != pat_byte(off + i) {
                                    bad_at = off + i;
                                    intact = false;
                                    break;
                                }
                            }
                            off += got as usize;
                        }
                        if !intact {
                            out(b"  payload lost at offset ");
                            if bad_at == usize::MAX {
                                out(b"<short read at ");
                                out_u64(off as u64);
                                out(b">");
                            } else {
                                out_u64(bad_at as u64);
                            }
                            out(b" - the fd read RECYCLED memory\n");
                        }
                        if !report(b"phase6_payload_survives_close", intact) {
                            failures += 1;
                        }

                        // The same memory through a MAP_SHARED mapping of the
                        // fd, which is the write-capable half of the hazard.
                        let mp = mmap(core::ptr::null_mut(), P6_SIZE,
                                      PROT_READ | PROT_WRITE, MAP_SHARED, ph.fd, 0);
                        let mut mapped_ok = mp as isize > 0;
                        if mapped_ok {
                            let b = mp as *const u8;
                            for i in 0..P6_SIZE {
                                if *b.add(i) != pat_byte(i) { mapped_ok = false; break; }
                            }
                        }
                        if !report(b"phase6_mmap_of_fd_still_coherent", mapped_ok) {
                            failures += 1;
                        }
                        // Drop the view BEFORE the fd, so nothing in this
                        // process still points at frames the next assertion
                        // requires to be back in the allocator. (`buddy::free`
                        // does not consult `mm::pageref` — a recorded, separate
                        // hazard — so a surviving mapping would be exactly the
                        // dangling one this whole change exists to prevent.)
                        if mp as isize > 0 { munmap(mp, P6_SIZE); }

                        for &z in churn.iter() {
                            if z != 0 { let _ = gem_close(fd, z); }
                        }

                        // Closing the fd is what finally releases it. If this
                        // FAILs the fix leaks instead of corrupting, which is
                        // the opposite error and is just as much a bug.
                        close(ph.fd);
                        let objs4 = getparam_quiet(fd, VIRTGPU_PARAM_LEANDROS_BLOB_OBJS);
                        if have_objs
                            && !report(b"phase6_objs_zero_after_fd_close", objs4 == objs0)
                        {
                            failures += 1;
                        }

                        // A double `mm::buddy::free` of an order-N block is
                        // allocator corruption, not a leak, and the next
                        // allocation is the cheapest detector available.
                        let mut after = DrmVirtgpuResourceCreateBlob {
                            blob_mem: VIRTGPU_BLOB_MEM_GUEST,
                            blob_flags: VIRTGPU_BLOB_FLAG_USE_MAPPABLE,
                            size: P6_SIZE as u64,
                            ..Default::default()
                        };
                        let ok_after = ioctl(fd, DRM_IOCTL_VIRTGPU_RESOURCE_CREATE_BLOB,
                                             &mut after as *mut _) == 0
                            && after.bo_handle != 0;
                        if !report(b"phase6_alloc_after_release", ok_after) { failures += 1; }
                        if ok_after { let _ = gem_close(fd, after.bo_handle); }
                    } else if exported {
                        close(ph.fd);
                        let _ = gem_close(fd, h);
                    } else {
                        let _ = gem_close(fd, h);
                    }
                }
            }

            // ── the dumb half, which is the PRE-EXISTING one ────────────────
            // Same sequence with CREATE_DUMB / DESTROY_DUMB. There is no object
            // counter for dumb buffers, so this asserts on the payload only —
            // which is the assertion that matters anyway, since it is the one
            // that reads the recycled memory.
            {
                let mut cd = DrmModeCreateDumb {
                    width: 64, height: 16, bpp: 32, ..Default::default()
                };
                let made = ioctl(fd, DRM_IOCTL_MODE_CREATE_DUMB, &mut cd as *mut _) == 0
                    && cd.handle != 0
                    && cd.size >= 4096;
                if !report(b"phase6_dumb_created", made) { failures += 1; }
                if made {
                    let dsize = cd.size as usize;
                    let mut md = DrmModeMapDumb { handle: cd.handle, pad: 0, offset: 0 };
                    let mut stamped = false;
                    if ioctl(fd, DRM_IOCTL_MODE_MAP_DUMB, &mut md as *mut _) == 0 {
                        let p = mmap(core::ptr::null_mut(), dsize,
                                     PROT_READ | PROT_WRITE, MAP_SHARED, fd,
                                     md.offset as i64);
                        if p as isize > 0 {
                            let b = p as *mut u8;
                            for i in 0..dsize { *b.add(i) = pat_byte(i); }
                            stamped = true;
                        }
                    }
                    if !report(b"phase6_dumb_pattern_stamped", stamped) { failures += 1; }

                    let mut ph = DrmPrimeHandle { handle: cd.handle, flags: 0, fd: -1 };
                    let exported =
                        ioctl(fd, DRM_IOCTL_PRIME_HANDLE_TO_FD, &mut ph as *mut _) == 0
                            && ph.fd >= 0;
                    if !report(b"phase6_dumb_exported", exported) { failures += 1; }

                    if exported && stamped {
                        let mut dd = cd.handle;
                        ioctl(fd, DRM_IOCTL_MODE_DESTROY_DUMB, &mut dd as *mut _);

                        // Churn, same reasoning as the blob half: a dumb create
                        // zeroes its whole allocation (`DrmDumbBuffer::create`).
                        let mut churn = [0u32; 8];
                        for slot in churn.iter_mut() {
                            let mut z = DrmModeCreateDumb {
                                width: 64, height: 16, bpp: 32, ..Default::default()
                            };
                            if ioctl(fd, DRM_IOCTL_MODE_CREATE_DUMB, &mut z as *mut _) == 0 {
                                *slot = z.handle;
                            }
                        }

                        let mut intact = lseek(ph.fd, 0, SEEK_SET) == 0;
                        let mut rbuf = [0u8; 256];
                        let mut off = 0usize;
                        let mut bad_at = usize::MAX;
                        while intact && off < dsize {
                            let want = rbuf.len().min(dsize - off);
                            let got = read(ph.fd, rbuf.as_mut_ptr() as *mut c_void, want);
                            if got <= 0 { intact = false; break; }
                            for (i, &b) in rbuf.iter().take(got as usize).enumerate() {
                                if b != pat_byte(off + i) {
                                    bad_at = off + i;
                                    intact = false;
                                    break;
                                }
                            }
                            off += got as usize;
                        }
                        if !intact {
                            out(b"  dumb payload lost at offset ");
                            if bad_at == usize::MAX { out(b"<short read>"); }
                            else { out_u64(bad_at as u64); }
                            out(b"\n");
                        }
                        if !report(b"phase6_dumb_payload_survives_destroy", intact) {
                            failures += 1;
                        }

                        for &z in churn.iter() {
                            if z != 0 {
                                let mut zz = z;
                                ioctl(fd, DRM_IOCTL_MODE_DESTROY_DUMB, &mut zz as *mut _);
                            }
                        }
                        close(ph.fd);

                        let mut cd2 = DrmModeCreateDumb {
                            width: 64, height: 16, bpp: 32, ..Default::default()
                        };
                        let ok_after =
                            ioctl(fd, DRM_IOCTL_MODE_CREATE_DUMB, &mut cd2 as *mut _) == 0
                                && cd2.handle != 0;
                        if !report(b"phase6_dumb_alloc_after_release", ok_after) {
                            failures += 1;
                        }
                        if ok_after {
                            let mut h2 = cd2.handle;
                            ioctl(fd, DRM_IOCTL_MODE_DESTROY_DUMB, &mut h2 as *mut _);
                        }
                    } else {
                        if exported { close(ph.fd); }
                        let mut dd = cd.handle;
                        ioctl(fd, DRM_IOCTL_MODE_DESTROY_DUMB, &mut dd as *mut _);
                    }
                }
            }
            close(fd);
        }
    }

    dump_fence_stats(b"end");
    out(b"--- venustest done, failures = ");
    out_u64(failures as u64);
    out(b" ---\n");
    failures
}

#[panic_handler]
fn panic(_: &core::panic::PanicInfo) -> ! {
    unsafe {
        puts(b"venustest: PANIC\n\0".as_ptr());
        loop {}
    }
}
