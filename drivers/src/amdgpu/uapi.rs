//! The fake amdgpu UAPI backend (`amdgpu.fake=1`): the Linux amdgpu ioctls on card0/renderD128
//! through the `gpu_uapi` seam, answered from `table` (values read from the real GPU) with
//! GEM objects backed by contiguous system memory.
//!
//! References (Linux 6.12): `amdgpu_drv.c` (ioctl table, KMS_DRIVER_MAJOR/MINOR), `amdgpu_kms.c`
//! (`amdgpu_info_ioctl`), `amdgpu_gem.c` (`amdgpu_gem_create_ioctl`, `amdgpu_gem_mmap_ioctl`,
//! `amdgpu_gem_va_ioctl`, `amdgpu_gem_op_ioctl`, `amdgpu_gem_metadata_ioctl`), `amdgpu_ctx.c`
//! (`amdgpu_ctx_ioctl`), `amdgpu_bo_list.c`, `amdgpu_cs.c` (`amdgpu_cs_ioctl`, `amdgpu_cs_wait_ioctl`,
//! `amdgpu_cs_wait_fences_ioctl`), `amdgpu_vm.c` (`amdgpu_vm_bo_map`/`unmap` argument checks).
//!
//! Model:
//! * VRAM and GTT objects are both zeroed cached system memory (one buddy block each). A VRAM
//!   request is accounted against the 512 MiB carve-out and falls back to GTT when it is full
//!   and GTT is allowed (Linux evicts; this layer has no eviction).
//! * Each open has one GPU VM: a map of VA ranges to (object, offset, size, flags). The soft CP
//!   (`softcp.rs`) walks IBs through it.
//! * CS validates its chunks like Linux, checks every IB lies in a mapping, bumps the per
//!   (ctx, ip, ring) sequence number, then runs each IB on the soft CP (PM4 for GFX/compute,
//!   SDMA 5.2 for DMA; a VCN decode has its buffers checked but writes no picture; VCN encode and JPEG
//!   complete without effect) before it returns, so the fence is
//!   signalled when it exists: syncobj outputs are installed after the walk. A walk that faults,
//!   hangs or hits an unsizable packet leaves an errno on the fence that WAIT_CS/WAIT_FENCES
//!   return. FENCE_TO_HANDLE mints a signalled syncobj.

use alloc::collections::BTreeMap;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU32, AtomicU64, Ordering};

use crate::kenv::sched::ksync::KMutex;
use crate::kenv::uapi::{UapiBackend, UapiPrime};
use crate::DriverError;

use super::abi::*;
use super::softcp;
use super::table;
use super::{dump, log};

const EPERM: i32 = 1;
const ENOENT: i32 = 2;
const EINTR: i32 = 4;
const EBADF: i32 = 9;
const EFAULT: i32 = 14;
const EBUSY: i32 = 16;
const EINVAL: i32 = 22;
const ENOMEM: i32 = 12;
const ENODEV: i32 = 19;
const ENOSYS: i32 = 38;

/// What `DRM_IOCTL_VERSION` reports: the real node on Linux 7.3.6 says 3.64.0, date "0", desc "AMD GPU".
const VERSION: (i32, i32, i32) = (3, 64, 0);
/// The PCI function the fake pretends to be (sysfs identity; slot per `gpu_uapi::DRM_PCI_SLOT`).
const PCI_VENDOR: u16 = 0x1002;
const PCI_DEVICE: u16 = 0x164e;
const PCI_REVISION: u8 = 0xc1;
const PCI_CLASS: u32 = 0x030000;

/// Largest object: one buddy block of 2^18 pages (1 GiB).
const MAX_BO: u64 = 1 << 30;
/// First object number: disjoint from the DRM layer's dumb/blob keys (see i915 `OBJ_BASE`).
const OBJ_BASE: u32 = 0x4000_0000;

const MAX_CTX: usize = 4096;
const MAX_BO_LIST: u32 = 128 * 1024;
const MAX_CHUNKS: u32 = 64;
const MAX_IBS: u32 = table::MAX_IBS;

static LOG: AtomicU32 = AtomicU32::new(1);
static VRAM_USED: AtomicU64 = AtomicU64::new(0);
static GTT_USED: AtomicU64 = AtomicU64::new(0);
static MMAP_MISSES: AtomicU32 = AtomicU32::new(0);

macro_rules! ulog {
    ($lvl:expr, $($a:tt)*) => {
        if LOG.load(Ordering::Relaxed) >= $lvl {
            let s = alloc::format!($($a)*);
            if $lvl >= 2 && LOG.load(Ordering::Relaxed) < 3 { dump(&s) } else { log(&s) }
        }
    };
}

fn err(e: i32) -> DriverError { DriverError::Errno(e) }

// ── user memory ──────────────────────────────────────────────────────────────

#[path = "../uapi_window.rs"]
mod uwin;

fn read_user<T: Copy>(addr: u64) -> Result<T, i32> {
    let n = core::mem::size_of::<T>();
    let k = uwin::avail(crate::kenv::sched::current_pid, addr, n);
    if k < n {
        // Struct longer than the caller's: copy what it owns, zero the rest (drm_ioctl()).
        let mut v: T = unsafe { core::mem::zeroed() };
        if k != 0 && unsafe { crate::kenv::sched::uaccess::copy_from_user(&mut v as *mut T as *mut u8, addr as usize, k) } != 0 { return Err(EFAULT); }
        return Ok(v);
    }
    crate::kenv::sched::uaccess::read_user::<T>(addr as usize).ok_or(EFAULT)
}
fn write_user<T: Copy>(addr: u64, v: T) -> Result<(), i32> {
    let n = core::mem::size_of::<T>();
    let k = uwin::avail(crate::kenv::sched::current_pid, addr, n);
    if k < n {
        if k != 0 && unsafe { crate::kenv::sched::uaccess::copy_to_user(addr as usize, &v as *const T as *const u8, k) } != 0 { return Err(EFAULT); }
        return Ok(());
    }
    if crate::kenv::sched::uaccess::write_user(addr as usize, v) { Ok(()) } else { Err(EFAULT) }
}
/// Copy `bytes` to user memory, at most `max` of them (`copy_to_user(out, &x, min(size, return_size))`).
fn put_user(addr: u64, max: u32, bytes: &[u8]) -> Result<(), i32> {
    let n = bytes.len().min(max as usize);
    if n == 0 { return Ok(()); }
    let left = unsafe { crate::kenv::sched::uaccess::copy_to_user(addr as usize, bytes.as_ptr(), n) };
    if left != 0 { Err(EFAULT) } else { Ok(()) }
}
fn read_array<T: Copy>(addr: u64, n: usize) -> Result<Vec<T>, i32> {
    if n == 0 { return Ok(Vec::new()); }
    if addr == 0 { return Err(EINVAL); }
    let bytes = n.checked_mul(core::mem::size_of::<T>()).ok_or(EINVAL)?;
    let mut v: Vec<T> = Vec::with_capacity(n);
    if unsafe { crate::kenv::sched::uaccess::copy_from_user(v.as_mut_ptr() as *mut u8, addr as usize, bytes) } != 0 {
        return Err(EFAULT);
    }
    unsafe { v.set_len(n) };
    Ok(v)
}

// ── state ────────────────────────────────────────────────────────────────────

struct Bo {
    phys: u64,
    order: usize,
    size: u64,
    handles: u32,
    exports: u32,
    /// What was asked for (GEM_OP GET_GEM_CREATE_INFO) and where it ended up.
    create: GemCreateIn,
    in_vram: bool,
    tiling_flags: u64,
    meta_size: u32,
    meta: [u32; 64],
    dead: bool,
}

#[derive(Clone, Copy)]
struct Mapping { end: u64, obj: u32, offset: u64, flags: u32 }

struct Ctx { priority: i32, pstate: u32 }

struct Open {
    handles: BTreeMap<u32, u32>,
    ctxs: BTreeMap<u32, Ctx>,
    next_ctx: u32,
    bo_lists: BTreeMap<u32, Vec<(u32, u32)>>,
    next_list: u32,
    /// The per-file VM: start VA -> mapping (non-overlapping).
    va: BTreeMap<u64, Mapping>,
    /// Last sequence number per (ctx, ip_type, ip_instance, ring).
    seq: BTreeMap<(u32, u32, u32, u32), u64>,
    /// Fences of submissions the soft CP could not run to the end: (ctx, ip, inst, ring, seq) -> errno
    /// (Linux: the scheduler fence's `error`; the waits return it).
    failed: BTreeMap<(u32, u32, u32, u32, u64), i32>,
}

struct State {
    opens: BTreeMap<u32, Open>,
    bos: BTreeMap<u32, Bo>,
    next_obj: u32,
}

static STATE: KMutex<State> = KMutex::new(State { opens: BTreeMap::new(), bos: BTreeMap::new(), next_obj: OBJ_BASE });

/// Held while the soft CP runs a submission. Order: `RING`, then `STATE`.
static RING: KMutex<()> = KMutex::new(());

impl State {
    fn open(&mut self, open_id: u32) -> Result<&mut Open, i32> {
        if open_id == 0 { return Err(EINVAL); }
        Ok(self.opens.entry(open_id).or_insert_with(|| {
            ulog!(2, "open {}: first amdgpu ioctl", open_id);
            Open { handles: BTreeMap::new(), ctxs: BTreeMap::new(), next_ctx: 1, bo_lists: BTreeMap::new(), next_list: 1,
                   va: BTreeMap::new(), seq: BTreeMap::new(), failed: BTreeMap::new() }
        }))
    }

    /// The state of an open that already has one. For the end of a long operation: `open` would make a new one for a file
    /// that was closed meanwhile, and nothing would remove it.
    fn known(&mut self, open_id: u32) -> Result<&mut Open, i32> { self.opens.get_mut(&open_id).ok_or(EBADF) }

    fn obj_of(&mut self, open_id: u32, handle: u32) -> Result<u32, i32> {
        self.open(open_id)?.handles.get(&handle).copied().ok_or(ENOENT)
    }

    fn bo_unref(&mut self, obj: u32, handle: bool) {
        let Some(b) = self.bos.get_mut(&obj) else { return };
        if handle { b.handles = b.handles.saturating_sub(1); } else { b.exports = b.exports.saturating_sub(1); }
        if b.handles == 0 && b.exports == 0 && !b.dead {
            b.dead = true;
            let b = self.bos.remove(&obj).expect("bo");
            // No VM may keep a mapping of a freed object.
            for o in self.opens.values_mut() { o.va.retain(|_, m| m.obj != obj); }
            crate::kenv::drm::offset_release(b.phys);
            if b.in_vram { VRAM_USED.fetch_sub(b.size, Ordering::Relaxed); } else { GTT_USED.fetch_sub(b.size, Ordering::Relaxed); }
            crate::kenv::drm::pages_free(b.phys as usize, b.order);
            ulog!(2, "bo {} freed ({} KiB)", obj, b.size >> 10);
        }
    }
}

/// GEM handles are per open, lowest free number from 1 (Linux idr).
fn alloc_handle(o: &Open) -> u32 {
    let mut want = 1u32;
    for &h in o.handles.keys() {
        if h != want { break; }
        want += 1;
    }
    want
}

// ── AMDGPU_INFO ──────────────────────────────────────────────────────────────

/// `amdgpu_info_ioctl`. Results are copied with `min(size, return_size)` like Linux.
fn info(a: u64) -> Result<usize, i32> {
    let r: Info = read_user(a)?;
    let (out, max) = (r.return_pointer, r.return_size);
    if out == 0 { return Err(EINVAL); }
    let u = r.u;
    let vram_used = VRAM_USED.load(Ordering::Relaxed);
    let gtt_used = GTT_USED.load(Ordering::Relaxed);
    match r.query {
        AMDGPU_INFO_ACCEL_WORKING => put_user(out, max, &1u32.to_ne_bytes())?,
        AMDGPU_INFO_HW_IP_INFO => {
            // Linux: any type below AMDGPU_HW_IP_NUM; an absent IP answers a zeroed struct.
            if u[0] >= AMDGPU_HW_IP_NUM { return Err(EINVAL); }
            if u[1] != 0 { return Err(EINVAL); }
            put_user(out, max, as_bytes(&table::HW_IP_INFO[u[0] as usize]))?
        }
        AMDGPU_INFO_HW_IP_COUNT => {
            if u[0] >= AMDGPU_HW_IP_NUM { return Err(EINVAL); }
            let c = table::HW_IP_COUNT[u[0] as usize];
            if c < 0 { return Err(EINVAL); }
            put_user(out, max, &(c as u32).to_ne_bytes())?
        }
        AMDGPU_INFO_TIMESTAMP => {
            // The GPU clock counter at `gpu_counter_freq` (kHz), derived from the monotonic clock.
            let ticks = crate::kenv::now_ns() as u128 * table::DEV_INFO.gpu_counter_freq as u128 / 1_000_000;
            put_user(out, max, &(ticks as u64).to_ne_bytes())?
        }
        AMDGPU_INFO_FW_VERSION => {
            let (t, idx) = (u[0], u[2]);
            // Linux ignores `ip_instance` for the single-instance firmwares and keys the rest on `index`.
            let hit = table::FW_VERSION.iter().find(|e| e.0 == t && e.1 == idx).ok_or(EINVAL)?;
            put_user(out, max, as_bytes(&Firmware { ver: hit.2, feature: hit.3 }))?
        }
        AMDGPU_INFO_NUM_BYTES_MOVED | AMDGPU_INFO_NUM_EVICTIONS | AMDGPU_INFO_NUM_VRAM_CPU_PAGE_FAULTS => put_user(out, max, &0u64.to_ne_bytes())?,
        AMDGPU_INFO_VRAM_USAGE | AMDGPU_INFO_VIS_VRAM_USAGE => put_user(out, max, &vram_used.to_ne_bytes())?,
        AMDGPU_INFO_GTT_USAGE => put_user(out, max, &gtt_used.to_ne_bytes())?,
        AMDGPU_INFO_GDS_CONFIG => put_user(out, max, as_bytes(&table::GDS))?,
        AMDGPU_INFO_VRAM_GTT => put_user(out, max, as_bytes(&table::VRAM_GTT))?,
        AMDGPU_INFO_READ_MMR_REG => {
            let (off, count) = (u[0], u[1]);
            if count > 128 || (count as u64) * 4 > max as u64 { return Err(EINVAL); }
            let mut v: Vec<u8> = Vec::new();
            for i in 0..count {
                let reg = off.checked_add(i).ok_or(EINVAL)?;
                let val = table::MMR.iter().find(|e| e.0 == reg).ok_or(EINVAL)?.1;
                v.extend_from_slice(&val.to_ne_bytes());
            }
            put_user(out, max, &v)?
        }
        AMDGPU_INFO_DEV_INFO => put_user(out, max, as_bytes(&table::DEV_INFO))?,
        AMDGPU_INFO_MEMORY => {
            let m = MemoryInfo {
                vram: HeapInfo { total_heap_size: table::MEM_VRAM_TOTAL, usable_heap_size: table::MEM_VRAM_USABLE,
                                 heap_usage: vram_used, max_allocation: table::MEM_VRAM_MAX_ALLOC },
                cpu_accessible_vram: HeapInfo { total_heap_size: table::MEM_VIS_TOTAL, usable_heap_size: table::MEM_VIS_USABLE,
                                 heap_usage: vram_used, max_allocation: table::MEM_VIS_MAX_ALLOC },
                gtt: HeapInfo { total_heap_size: table::MEM_GTT_TOTAL, usable_heap_size: table::MEM_GTT_USABLE,
                                 heap_usage: gtt_used, max_allocation: table::MEM_GTT_MAX_ALLOC },
            };
            put_user(out, max, as_bytes(&m))?
        }
        AMDGPU_INFO_VBIOS => {
            if u[0] != AMDGPU_INFO_VBIOS_INFO { return Err(EINVAL); }
            let mut v = Vbios { name: [0; 64], vbios_pn: [0; 64], version: table::VBIOS_VERSION, pad: 0, vbios_ver_str: [0; 32], date: [0; 32] };
            v.name[..table::VBIOS_NAME.len()].copy_from_slice(table::VBIOS_NAME.as_bytes());
            v.vbios_pn[..table::VBIOS_PN.len()].copy_from_slice(table::VBIOS_PN.as_bytes());
            v.vbios_ver_str[..table::VBIOS_VER_STR.len()].copy_from_slice(table::VBIOS_VER_STR.as_bytes());
            v.date[..table::VBIOS_DATE.len()].copy_from_slice(table::VBIOS_DATE.as_bytes());
            put_user(out, max, as_bytes(&v))?
        }
        AMDGPU_INFO_SENSOR => {
            if u[0] == 0 || u[0] as usize > table::SENSORS.len() { return Err(EINVAL); }
            put_user(out, max, &table::SENSORS[u[0] as usize - 1].to_ne_bytes())?
        }
        AMDGPU_INFO_VRAM_LOST_COUNTER => put_user(out, max, &0u32.to_ne_bytes())?,
        AMDGPU_INFO_VIDEO_CAPS => {
            let t = match u[0] { 0 => &table::VIDEO_CAPS_DECODE, 1 => &table::VIDEO_CAPS_ENCODE, _ => return Err(EINVAL) };
            let mut c = VideoCaps::default();
            for (i, e) in t.iter().enumerate() {
                c.codec_info[i] = VideoCodecInfo { valid: e[0], max_width: e[1], max_height: e[2], max_pixels_per_frame: e[3], max_level: e[4], pad: e[5] };
            }
            put_user(out, max, as_bytes(&c))?
        }
        AMDGPU_INFO_MAX_IBS => put_user(out, max, &MAX_IBS.to_ne_bytes())?,
        AMDGPU_INFO_GPUVM_FAULT => put_user(out, max, as_bytes(&GpuvmFault::default()))?,
        // Captured as EINVAL on the real GPU (no UVD handles, no RAS on this APU, no VCE table,
        // no user queues): CRTC_FROM_ID is the KMS lane's.
        AMDGPU_INFO_NUM_HANDLES | AMDGPU_INFO_RAS_ENABLED_FEATURES | AMDGPU_INFO_VCE_CLOCK_TABLE
        | AMDGPU_INFO_UQ_FW_AREAS | AMDGPU_INFO_CRTC_FROM_ID => return Err(EINVAL),
        _ => return Err(EINVAL),
    }
    Ok(0)
}

// ── GEM ──────────────────────────────────────────────────────────────────────

/// A block of `1 << order` pages whose first `size` bytes (up to 1 GiB) are zero, cleared in steps. EINTR when the process
/// is killed meanwhile, ENOMEM also above the user's share. Given back with `pages_free`. The caller is in a `must_finish` section and holds no lock.
fn zeroed_block(order: usize, size: u64) -> Result<u64, i32> {
    let phys = crate::kenv::mm::buddy::alloc(order).ok_or(ENOMEM)? as u64;
    if !crate::kenv::drm::pages_charge(phys as usize, 1 << order) {
        crate::kenv::mm::buddy::free(phys as usize, order);
        return Err(ENOMEM);
    }
    for off in (0..size).step_by(1 << 20) {
        let n = (size - off).min(1 << 20);
        unsafe { core::ptr::write_bytes(crate::kenv::mm::phys_to_virt((phys + off) as usize) as *mut u8, 0, n as usize); }
        crate::kenv::sched::kthread::cond_resched();
        if crate::kenv::sched::signal::fatal_signal_pending_fast() {
            crate::kenv::drm::pages_free(phys as usize, order);
            return Err(EINTR);
        }
    }
    Ok(phys)
}

fn gem_create(a: u64, open_id: u32) -> Result<usize, i32> {
    let c: GemCreateIn = read_user(a)?;
    // amdgpu_gem_create_ioctl: unknown flag or domain bits, zero size.
    if c.domain_flags & !AMDGPU_GEM_CREATE_VALID != 0 || c.domains & !AMDGPU_GEM_DOMAIN_MASK != 0 { return Err(EINVAL); }
    if c.domains & (AMDGPU_GEM_DOMAIN_GDS | AMDGPU_GEM_DOMAIN_GWS | AMDGPU_GEM_DOMAIN_OA | AMDGPU_GEM_DOMAIN_DOORBELL) != 0 {
        // No GDS/GWS/OA on this ASIC for userspace (Mesa asks only on gfx8-); no doorbells without user queues.
        return Err(EINVAL);
    }
    if c.domains & (AMDGPU_GEM_DOMAIN_CPU | AMDGPU_GEM_DOMAIN_GTT | AMDGPU_GEM_DOMAIN_VRAM) == 0 { return Err(EINVAL); }
    if c.bo_size == 0 { return Err(EINVAL); }
    if c.domain_flags & AMDGPU_GEM_CREATE_CPU_ACCESS_REQUIRED != 0 && c.domain_flags & AMDGPU_GEM_CREATE_NO_CPU_ACCESS != 0 { return Err(EINVAL); }
    let size = c.bo_size.checked_add(4095).ok_or(EINVAL)? & !4095;
    if size > MAX_BO { return Err(ENOMEM); }
    // VRAM first when asked and it fits; else GTT if allowed; VRAM-only that does not fit fails.
    let want_vram = c.domains & AMDGPU_GEM_DOMAIN_VRAM != 0;
    let vram_fits = VRAM_USED.load(Ordering::Relaxed) + size <= table::MEM_VRAM_USABLE;
    let in_vram = want_vram && vram_fits;
    if want_vram && !vram_fits && c.domains & (AMDGPU_GEM_DOMAIN_GTT | AMDGPU_GEM_DOMAIN_CPU) == 0 { return Err(ENOMEM); }
    let order = (size / 4096).next_power_of_two().trailing_zeros() as usize;
    STATE.lock().open(open_id)?;
    // Between the allocation and the insert only this thread knows the block: a kill of the process must not take the
    // thread away while it is off the CPU.
    crate::kenv::sched::ksync::must_finish_begin();
    let r = zeroed_block(order, size).and_then(|phys| {
        let mut st = STATE.lock();
        // Another thread may have closed the file meanwhile.
        if st.known(open_id).is_err() {
            drop(st);
            crate::kenv::drm::pages_free(phys as usize, order);
            return Err(EBADF);
        }
        if in_vram { VRAM_USED.fetch_add(size, Ordering::Relaxed); } else { GTT_USED.fetch_add(size, Ordering::Relaxed); }
        let obj = st.next_obj;
        st.next_obj += 1;
        st.bos.insert(obj, Bo { phys, order, size, handles: 1, exports: 0, create: c, in_vram, tiling_flags: 0, meta_size: 0, meta: [0; 64], dead: false });
        let o = st.known(open_id)?;
        let h = alloc_handle(o);
        o.handles.insert(h, obj);
        Ok((phys, h))
    });
    crate::kenv::sched::ksync::must_finish_end();
    let (phys, h) = r?;
    write_user::<u32>(a, h)?;
    write_user::<u32>(a + 4, 0)?;
    ulog!(2, "open {}: GEM_CREATE {} KiB domains {:#x} flags {:#x} -> handle {} ({}, phys {:#x})", open_id, size >> 10, c.domains, c.domain_flags,
          h, if in_vram { "vram" } else { "gtt" }, phys);
    Ok(0)
}

fn gem_mmap(a: u64, open_id: u32) -> Result<usize, i32> {
    let m: GemMmapIn = read_user(a)?;
    let (phys, size) = {
        let mut st = STATE.lock();
        let obj = st.obj_of(open_id, m.handle)?;
        let b = st.bos.get(&obj).ok_or(ENOENT)?;
        // amdgpu_gem_mmap_ioctl: no CPU mapping of NO_CPU_ACCESS objects (Linux: EPERM for userptr, ENODEV via drm_gem_ttm_mmap).
        if b.create.domain_flags & AMDGPU_GEM_CREATE_NO_CPU_ACCESS != 0 { return Err(EPERM); }
        (b.phys, b.size)
    };
    let off = crate::kenv::drm::offset_for(phys, size).ok_or(EINVAL)?;
    write_user::<u64>(a, off)?;
    Ok(0)
}

fn gem_wait_idle(a: u64, open_id: u32) -> Result<usize, i32> {
    let w: GemWaitIdleIn = read_user(a)?;
    STATE.lock().obj_of(open_id, w.handle)?;
    // Nothing is ever in flight: idle (out.status 0, out.domain 0).
    write_user::<u64>(a, 0)?;
    Ok(0)
}

fn gem_op(a: u64, open_id: u32) -> Result<usize, i32> {
    let g: GemOp = read_user(a)?;
    let mut st = STATE.lock();
    let obj = st.obj_of(open_id, g.handle)?;
    let b = st.bos.get_mut(&obj).ok_or(ENOENT)?;
    match g.op {
        AMDGPU_GEM_OP_GET_GEM_CREATE_INFO => {
            let c = b.create;
            drop(st);
            put_user(g.value, core::mem::size_of::<GemCreateIn>() as u32, as_bytes(&c))?;
            Ok(0)
        }
        AMDGPU_GEM_OP_SET_PLACEMENT => {
            let d = g.value;
            if d & !AMDGPU_GEM_DOMAIN_MASK != 0 || d & (AMDGPU_GEM_DOMAIN_VRAM | AMDGPU_GEM_DOMAIN_GTT | AMDGPU_GEM_DOMAIN_CPU) == 0 { return Err(EINVAL); }
            b.create.domains = d;
            Ok(0)
        }
        _ => Err(EINVAL),
    }
}

fn gem_metadata(a: u64, open_id: u32) -> Result<usize, i32> {
    let mut m: GemMetadata = read_user(a)?;
    let mut st = STATE.lock();
    let obj = st.obj_of(open_id, m.handle)?;
    let b = st.bos.get_mut(&obj).ok_or(ENOENT)?;
    match m.op {
        AMDGPU_GEM_METADATA_OP_SET_METADATA => {
            if m.data.data_size_bytes > 256 { return Err(EINVAL); }
            b.tiling_flags = m.data.tiling_info;
            b.meta_size = m.data.data_size_bytes;
            b.meta = m.data.data;
            Ok(0)
        }
        AMDGPU_GEM_METADATA_OP_GET_METADATA => {
            m.data.tiling_info = b.tiling_flags;
            m.data.data_size_bytes = b.meta_size;
            m.data.data = b.meta;
            drop(st);
            write_user(a, m)?;
            Ok(0)
        }
        _ => Err(EINVAL),
    }
}

/// `amdgpu_gem_va_ioctl` + the argument checks of `amdgpu_vm_bo_map`/`_unmap`/`_clear_mappings`.
fn gem_va(a: u64, open_id: u32) -> Result<usize, i32> {
    let v: GemVa = read_user(a)?;
    let valid = AMDGPU_VM_DELAY_UPDATE | AMDGPU_VM_PAGE_READABLE | AMDGPU_VM_PAGE_WRITEABLE | AMDGPU_VM_PAGE_EXECUTABLE
        | AMDGPU_VM_PAGE_PRT | AMDGPU_VM_MTYPE_MASK | AMDGPU_VM_PAGE_NOALLOC;
    if v.flags & !valid != 0 { return Err(EINVAL); }
    let di = &table::DEV_INFO;
    let in_window = |s: u64, e: u64| {
        (s >= di.virtual_address_offset && e <= di.virtual_address_max)
            || (s >= di.high_va_offset && e <= di.high_va_max)
    };
    let mut st = STATE.lock();
    let obj = if matches!(v.operation, AMDGPU_VA_OP_MAP | AMDGPU_VA_OP_REPLACE) || (v.operation == AMDGPU_VA_OP_UNMAP && v.handle != 0) {
        Some(st.obj_of(open_id, v.handle)?)
    } else { None };
    let bo_size = obj.and_then(|o| st.bos.get(&o)).map(|b| b.size);
    let (s, size) = (v.va_address, v.map_size);
    let o = st.open(open_id)?;
    match v.operation {
        AMDGPU_VA_OP_MAP | AMDGPU_VA_OP_REPLACE => {
            let e = s.checked_add(size).ok_or(EINVAL)?;
            let oe = v.offset_in_bo.checked_add(size).ok_or(EINVAL)?;
            if size == 0 || (s | v.offset_in_bo | size) & 4095 != 0 || oe > bo_size.ok_or(EINVAL)? || !in_window(s, e) { return Err(EINVAL); }
            if v.operation == AMDGPU_VA_OP_REPLACE {
                clear_range(&mut o.va, s, e);
            } else if o.va.range(..e).next_back().map_or(false, |(_, m)| m.end > s) {
                return Err(EINVAL); // overlaps an existing mapping
            }
            o.va.insert(s, Mapping { end: e, obj: obj.unwrap(), offset: v.offset_in_bo, flags: v.flags });
        }
        AMDGPU_VA_OP_UNMAP => {
            // The mapping that starts exactly at va_address (amdgpu_vm_bo_unmap).
            if s & 4095 != 0 { return Err(EINVAL); }
            match o.va.get(&s) {
                Some(m) if obj.map_or(true, |x| x == m.obj) => { o.va.remove(&s); }
                _ => return Err(ENOENT),
            }
        }
        AMDGPU_VA_OP_CLEAR => {
            let e = s.checked_add(size).ok_or(EINVAL)?;
            if size == 0 || (s | size) & 4095 != 0 { return Err(EINVAL); }
            clear_range(&mut o.va, s, e);
        }
        _ => return Err(EINVAL),
    }
    Ok(0)
}

/// Remove [s, e) from the VM, trimming mappings that straddle the edges (`amdgpu_vm_bo_clear_mappings`).
fn clear_range(va: &mut BTreeMap<u64, Mapping>, s: u64, e: u64) {
    let hit: Vec<u64> = va.range(..e).filter(|(_, m)| m.end > s).map(|(&k, _)| k).collect();
    for k in hit {
        let m = va.remove(&k).unwrap();
        if k < s { va.insert(k, Mapping { end: s, ..m }); }
        if m.end > e { va.insert(e, Mapping { end: m.end, offset: m.offset + (e - k), ..m }); }
    }
}

// ── contexts and BO lists ────────────────────────────────────────────────────

fn ctx_ioctl(a: u64, open_id: u32) -> Result<usize, i32> {
    let c: CtxIn = read_user(a)?;
    let mut st = STATE.lock();
    let o = st.open(open_id)?;
    match c.op {
        AMDGPU_CTX_OP_ALLOC_CTX => {
            if c.flags != 0 { return Err(EINVAL); }
            // amdgpu_ctx_priority_permit/_priority_to_sched: UNSET behaves as NORMAL.
            if c.priority != AMDGPU_CTX_PRIORITY_UNSET && !(AMDGPU_CTX_PRIORITY_VERY_LOW..=AMDGPU_CTX_PRIORITY_VERY_HIGH).contains(&c.priority) { return Err(EINVAL); }
            if o.ctxs.len() >= MAX_CTX { return Err(ENOMEM); }
            let id = o.next_ctx;
            o.next_ctx += 1;
            o.ctxs.insert(id, Ctx { priority: c.priority, pstate: 0 });
            drop(st);
            write_user::<u32>(a, id)?;
            write_user::<u32>(a + 4, 0)?;
        }
        AMDGPU_CTX_OP_FREE_CTX => {
            o.ctxs.remove(&c.ctx_id).ok_or(EINVAL)?;
            o.seq.retain(|k, _| k.0 != c.ctx_id);
            o.failed.retain(|k, _| k.0 != c.ctx_id);
        }
        AMDGPU_CTX_OP_QUERY_STATE | AMDGPU_CTX_OP_QUERY_STATE2 => {
            if !o.ctxs.contains_key(&c.ctx_id) { return Err(EINVAL); }
            drop(st);
            // out.state: flags u64 (no reset, no vram lost), hangs u32, reset_status u32.
            write_user::<[u64; 2]>(a, [0, 0])?;
        }
        AMDGPU_CTX_OP_GET_STABLE_PSTATE => {
            let x = o.ctxs.get(&c.ctx_id).ok_or(EINVAL)?;
            let p = x.pstate;
            drop(st);
            write_user::<u64>(a, p as u64)?;
        }
        AMDGPU_CTX_OP_SET_STABLE_PSTATE => {
            let x = o.ctxs.get_mut(&c.ctx_id).ok_or(EINVAL)?;
            let f = c.flags & 0xf;
            if f > 4 || c.flags & !0xf != 0 { return Err(EINVAL); }
            x.pstate = f;
            let _ = x.priority;
        }
        _ => return Err(EINVAL),
    }
    Ok(0)
}

fn bo_list_ioctl(a: u64, open_id: u32) -> Result<usize, i32> {
    let l: BoListIn = read_user(a)?;
    let entries = |st: &mut State| -> Result<Vec<(u32, u32)>, i32> {
        if l.bo_number > MAX_BO_LIST || (l.bo_info_size as usize) < core::mem::size_of::<BoListEntry>() { return Err(EINVAL); }
        let mut v = Vec::with_capacity(l.bo_number as usize);
        for i in 0..l.bo_number as u64 {
            let e: BoListEntry = read_user(l.bo_info_ptr + i * l.bo_info_size as u64)?;
            st.obj_of(open_id, e.bo_handle)?;
            v.push((e.bo_handle, e.bo_priority));
        }
        Ok(v)
    };
    let mut st = STATE.lock();
    match l.operation {
        AMDGPU_BO_LIST_OP_CREATE => {
            let v = entries(&mut st)?;
            let o = st.open(open_id)?;
            let id = o.next_list;
            o.next_list += 1;
            o.bo_lists.insert(id, v);
            drop(st);
            write_user::<u32>(a, id)?;
            write_user::<u32>(a + 4, 0)?;
        }
        AMDGPU_BO_LIST_OP_DESTROY => { st.open(open_id)?.bo_lists.remove(&l.list_handle).ok_or(ENOENT)?; }
        AMDGPU_BO_LIST_OP_UPDATE => {
            if !st.open(open_id)?.bo_lists.contains_key(&l.list_handle) { return Err(ENOENT); }
            let v = entries(&mut st)?;
            st.open(open_id)?.bo_lists.insert(l.list_handle, v);
            drop(st);
            write_user::<u32>(a, l.list_handle)?;
            write_user::<u32>(a + 4, 0)?;
        }
        _ => return Err(EINVAL),
    }
    Ok(0)
}

// ── the soft CP's view of memory ─────────────────────────────────────────────

/// A context's VM as `softcp::GpuMem`: VA -> mapping -> BO -> physical page (the GEM objects are
/// contiguous system memory). Reads need PAGE_READABLE, writes PAGE_WRITEABLE, as the GPU's PTEs.
/// `STATE` is locked for one access at a time, so a long job stops nobody else. As on the GPU, a mapping removed
/// under a running job is a VM fault.
struct VmMem {
    open_id: u32,
    /// End of the submission (`JOB_TIMEOUT_NS`).
    deadline: u64,
    /// Bytes since the last look at the clock.
    spent: u32,
}

/// How long one submission may run, like a job under Linux `amdgpu.lockup_timeout`: then its fence gets -ETIME.
const JOB_TIMEOUT_NS: u64 = 10_000_000_000;
/// Bytes between two looks at the clock.
const RESCHED_BYTES: u32 = 64 << 10;

impl VmMem {
    fn new(open_id: u32) -> Self { VmMem { open_id, deadline: crate::kenv::sched::monotonic_ns() + JOB_TIMEOUT_NS, spent: 0 } }
    /// Visit the physical chunks of [va, va+len); false when part of it is unmapped or lacks `need`.
    fn walk(&self, mut va: u64, mut len: usize, need: u32, mut f: impl FnMut(*mut u8, usize, usize)) -> bool {
        let st = STATE.lock();
        let Some(o) = st.opens.get(&self.open_id) else { return false };
        let mut done = 0usize;
        while len > 0 {
            let Some((&s, m)) = o.va.range(..=va).next_back() else { return false };
            if m.end <= va || m.flags & need == 0 { return false; }
            let Some(b) = st.bos.get(&m.obj) else { return false };
            let off = m.offset + (va - s);
            let n = core::cmp::min(len as u64, m.end - va).min(b.size.saturating_sub(off)) as usize;
            if n == 0 { return false; }
            f(crate::kenv::mm::phys_to_virt((b.phys + off) as usize) as *mut u8, done, n);
            va += n as u64;
            done += n;
            len -= n;
        }
        true
    }
}

static UNKNOWN_SEEN: [AtomicU64; 8] = [const { AtomicU64::new(0) }; 8];

impl softcp::GpuMem for VmMem {
    fn read(&self, va: u64, out: &mut [u8]) -> bool {
        let dst = out.as_mut_ptr();
        self.walk(va, out.len(), AMDGPU_VM_PAGE_READABLE, |p, at, n| unsafe { core::ptr::copy_nonoverlapping(p as *const u8, dst.add(at), n) })
    }
    fn write(&mut self, va: u64, data: &[u8]) -> bool {
        let src = data.as_ptr();
        self.walk(va, data.len(), AMDGPU_VM_PAGE_WRITEABLE, |p, at, n| unsafe { core::ptr::copy_nonoverlapping(src.add(at), p, n) })
    }
    fn writable(&self, va: u64, len: usize) -> bool { self.walk(va, len, AMDGPU_VM_PAGE_WRITEABLE, |_, _, _| {}) }
    fn timestamp(&self) -> u64 {
        (crate::kenv::now_ns() as u128 * table::DEV_INFO.gpu_counter_freq as u128 / 1_000_000) as u64
    }
    fn relax(&mut self) { core::hint::spin_loop(); }
    fn go_on(&mut self, bytes: u32) -> bool {
        self.spent += bytes;
        if self.spent < RESCHED_BYTES { return true; }
        self.spent = 0;
        crate::kenv::sched::kthread::cond_resched();
        // A killed process does not wait for its job, and nobody waits for the job of a killed process.
        crate::kenv::sched::monotonic_ns() < self.deadline && !crate::kenv::sched::signal::fatal_signal_pending_fast()
    }
    /// Log each unknown PM4 opcode (0..255) or SDMA op (0x100 + op | sub << 8) once per boot.
    fn unknown(&mut self, sdma: bool, op: u32) {
        let bit = if sdma { 256 + (op as usize & 0xFF) } else { op as usize & 0xFF };
        let (w, m) = (bit / 64, 1u64 << (bit % 64));
        if UNKNOWN_SEEN[w].fetch_or(m, Ordering::Relaxed) & m == 0 {
            log(&alloc::format!("soft CP: {} {:#x} not executed (skipped by length / stopped)", if sdma { "SDMA op" } else { "PM4 opcode" }, op));
        }
    }
}

// ── command submission ───────────────────────────────────────────────────────

/// Rings of an IP type as a count: popcount of `available_rings` (instance 0 only).
fn ring_ok(ip: u32, inst: u32, ring: u32) -> bool {
    if ip >= AMDGPU_HW_IP_NUM || inst != 0 || table::HW_IP_COUNT[ip as usize] <= 0 { return false; }
    ring < table::HW_IP_INFO[ip as usize].available_rings.count_ones()
}

/// Wait for the pending fences of `sync` in-sync `h` (binary or at `point`); the fake has no
/// fences of its own to wait for, but a virtio/v3d one may be named.
fn wait_in_syncobj(h: u32, open_id: u32, point: u64) -> Result<(), i32> {
    match crate::kenv::drm::syncobj_in_fences(h, open_id, point) {
        Ok(p) if p.is_empty() => Ok(()),
        Ok(p) => {
            let deadline = crate::kenv::sched::monotonic_ns() + 10_000_000_000;
            crate::kenv::drm::wait_fences(&p, deadline).map_err(|_| EINVAL)
        }
        Err(DriverError::NotFound) => Err(ENOENT),
        Err(_) => Ok(()),
    }
}

fn cs(a: u64, open_id: u32) -> Result<usize, i32> {
    let c: CsIn = read_user(a)?;
    if c.num_chunks == 0 || c.num_chunks > MAX_CHUNKS { return Err(EINVAL); }
    let ptrs: Vec<u64> = read_array(c.chunks, c.num_chunks as usize)?;
    struct Ib { ip: u32, inst: u32, ring: u32, va: u64, bytes: u32 }
    let mut ibs: Vec<Ib> = Vec::new();
    let mut outs: Vec<(u32, u64)> = Vec::new();
    let mut ins: Vec<(u32, u64)> = Vec::new();
    for p in ptrs {
        let ch: CsChunk = read_user(p)?;
        let len = ch.length_dw as u64 * 4;
        match ch.chunk_id {
            AMDGPU_CHUNK_ID_IB => {
                if len as usize != core::mem::size_of::<CsChunkIb>() { return Err(EINVAL); }
                let ib: CsChunkIb = read_user(ch.chunk_data)?;
                if ib.flags & !0x7f != 0 { return Err(EINVAL); }
                ibs.push(Ib { ip: ib.ip_type, inst: ib.ip_instance, ring: ib.ring, va: ib.va_start, bytes: ib.ib_bytes });
            }
            AMDGPU_CHUNK_ID_FENCE => if len as usize != core::mem::size_of::<CsChunkFence>() { return Err(EINVAL) },
            AMDGPU_CHUNK_ID_DEPENDENCIES | AMDGPU_CHUNK_ID_SCHEDULED_DEPENDENCIES => {
                let n = len as usize / core::mem::size_of::<CsChunkDep>();
                if len as usize % core::mem::size_of::<CsChunkDep>() != 0 { return Err(EINVAL); }
                let _: Vec<CsChunkDep> = read_array(ch.chunk_data, n)?; // everything is already signalled
            }
            AMDGPU_CHUNK_ID_SYNCOBJ_IN | AMDGPU_CHUNK_ID_SYNCOBJ_OUT => {
                let v: Vec<CsChunkSem> = read_array(ch.chunk_data, ch.length_dw as usize)?;
                for s in v { if ch.chunk_id == AMDGPU_CHUNK_ID_SYNCOBJ_IN { ins.push((s.handle, 0)) } else { outs.push((s.handle, 0)) } }
            }
            AMDGPU_CHUNK_ID_SYNCOBJ_TIMELINE_WAIT | AMDGPU_CHUNK_ID_SYNCOBJ_TIMELINE_SIGNAL => {
                let n = len as usize / core::mem::size_of::<CsChunkSyncobj>();
                if len as usize % core::mem::size_of::<CsChunkSyncobj>() != 0 { return Err(EINVAL); }
                let v: Vec<CsChunkSyncobj> = read_array(ch.chunk_data, n)?;
                for s in v { if ch.chunk_id == AMDGPU_CHUNK_ID_SYNCOBJ_TIMELINE_WAIT { ins.push((s.handle, s.point)) } else { outs.push((s.handle, s.point)) } }
            }
            AMDGPU_CHUNK_ID_BO_HANDLES => {
                if len as usize != core::mem::size_of::<BoListIn>() { return Err(EINVAL); }
                let _: BoListIn = read_user(ch.chunk_data)?;
            }
            AMDGPU_CHUNK_ID_CP_GFX_SHADOW => if len as usize != core::mem::size_of::<CsChunkCpGfxShadow>() { return Err(EINVAL) },
            _ => return Err(EINVAL),
        }
    }
    // amdgpu_cs_pass1: a submission needs at least one IB; a gang is IBs of one context.
    if ibs.is_empty() { return Err(EINVAL); }
    let mut seq = 0;
    {
        let mut st = STATE.lock();
        let o = st.open(open_id)?;
        if !o.ctxs.contains_key(&c.ctx_id) { return Err(EINVAL); }
        if c.bo_list_handle != 0 && !o.bo_lists.contains_key(&c.bo_list_handle) { return Err(ENOENT); }
        for ib in &ibs {
            if !ring_ok(ib.ip, ib.inst, ib.ring) { return Err(EINVAL); }
            let hw = &table::HW_IP_INFO[ib.ip as usize];
            if ib.bytes == 0 || ib.bytes as u64 > 0x3f_ffff * 4 { return Err(EINVAL); }
            if ib.va & (hw.ib_start_alignment as u64 - 1) != 0 || ib.bytes & (hw.ib_size_alignment - 1) != 0 { return Err(EINVAL); }
            // amdgpu_cs_find_mapping: the IB must lie inside one mapping of this VM.
            let end = ib.va.checked_add(ib.bytes as u64).ok_or(EINVAL)?;
            match o.va.range(..=ib.va).next_back() {
                Some((_, m)) if m.end >= end => {}
                _ => return Err(EINVAL),
            }
        }
    }
    for (h, pt) in ins { wait_in_syncobj(h, open_id, pt)?; }
    for (h, _) in &outs { if !crate::kenv::drm::syncobj_exists(*h, open_id) { return Err(ENOENT); } }
    // The soft CP runs every IB to completion inside this ioctl, so a fence is signalled the moment
    // the walk returns. An IB it could not finish leaves its error on the fence (WAIT_CS returns it).
    // One submission at a time, like a ring; `STATE` stays free for everybody else.
    {
        // Up to JOB_TIMEOUT_NS for each submission ahead.
        let Some(_ring) = RING.lock_killable() else { return Err(EINTR) };
        let mut mem = VmMem::new(open_id);
        for (i, ib) in ibs.iter().enumerate() {
            let limit = 1 << 22;
            let r = match ib.ip {
                AMDGPU_HW_IP_GFX | AMDGPU_HW_IP_COMPUTE => softcp::run_pm4(&mut mem, ib.va, ib.bytes, limit),
                AMDGPU_HW_IP_DMA => softcp::run_sdma(&mut mem, ib.va, ib.bytes, limit),
                AMDGPU_HW_IP_VCN_DEC => softcp::run_vcn_dec(&mut mem, ib.va, ib.bytes, limit), // buffers checked, no picture
                _ => softcp::Outcome::Done(softcp::Stats::default()), // VCN encode, JPEG: complete, no pixels
            };
            // The sequence number appears with the end of the job: whoever finds it waits for a finished one.
            let key = (c.ctx_id, ib.ip, ib.inst, ib.ring);
            let s = {
                let mut st = STATE.lock();
                let o = st.known(open_id)?;
                let s = o.seq.entry(key).or_insert(0);
                *s += 1;
                let s = *s;
                if !r.is_done() {
                    if o.failed.len() >= 256 { let k = *o.failed.keys().next().unwrap(); o.failed.remove(&k); }
                    o.failed.insert((key.0, key.1, key.2, key.3, s), r.fence_error());
                }
                s
            };
            if crate::kenv::sched::signal::fatal_signal_pending_fast() { return Err(EINTR); }
            if i == 0 { seq = s; }
            if let softcp::Outcome::Done(stt) = r {
                ulog!(2, "open {}: soft CP ip {} ring {}: {} dwords, {} stores, {} fences, {} chains, {} skipped", open_id, ib.ip, ib.ring, stt.dwords, stt.stores, stt.fences, stt.chains, stt.skipped);
            } else {
                ulog!(1, "open {}: soft CP ip {} ring {} seq {}: {:?} -> fence error {}", open_id, ib.ip, ib.ring, s, r, r.fence_error());
            }
        }
    }
    for (h, pt) in outs { let _ = crate::kenv::drm::syncobj_install(h, open_id, pt, 0); }
    write_user::<u64>(a, seq)?;
    ulog!(2, "open {}: CS ctx {} {} IB(s) first {:#x}+{} -> seq {}", open_id, c.ctx_id, ibs.len(), ibs[0].va, ibs[0].bytes, seq);
    Ok(0)
}

/// Is `seq` of (ctx, ip, inst, ring) a submitted one? Linux: a future sequence number is EINVAL, an old one is signalled.
fn fence_valid(o: &Open, f: &Fence) -> Result<(), i32> {
    if !o.ctxs.contains_key(&f.ctx_id) || !ring_ok(f.ip_type, f.ip_instance, f.ring) { return Err(EINVAL); }
    if f.seq_no > o.seq.get(&(f.ctx_id, f.ip_type, f.ip_instance, f.ring)).copied().unwrap_or(0) { return Err(EINVAL); }
    Ok(())
}

fn wait_cs(a: u64, open_id: u32) -> Result<usize, i32> {
    let w: WaitCsIn = read_user(a)?;
    let f = Fence { ctx_id: w.ctx_id, ip_type: w.ip_type, ip_instance: w.ip_instance, ring: w.ring, seq_no: w.handle };
    {
        let mut st = STATE.lock();
        let o = st.open(open_id)?;
        fence_valid(o, &f)?;
        // amdgpu_cs_wait_ioctl: a signalled fence that carries an error returns it.
        if let Some(&e) = o.failed.get(&(f.ctx_id, f.ip_type, f.ip_instance, f.ring, f.seq_no)) { return Err(e); }
    }
    write_user::<u64>(a, 0)?; // out.status 0: signalled
    Ok(0)
}

/// `amdgpu_cs_fence_to_handle_ioctl`: a syncobj holding the CS fence. A fence is always signalled
/// by the time it exists here (the soft CP ran the IB inside CS), so the syncobj is minted
/// signalled. The fd flavours need the syscall layer's fd table (like PRIME and the syncobj fd
/// ioctls, see `syncobj_fd_stub`): ENOSYS.
fn fence_to_handle(a: u64, open_id: u32) -> Result<usize, i32> {
    let r: FenceToHandleIn = read_user(a)?;
    match r.what {
        AMDGPU_FENCE_TO_HANDLE_GET_SYNCOBJ => {}
        AMDGPU_FENCE_TO_HANDLE_GET_SYNCOBJ_FD | AMDGPU_FENCE_TO_HANDLE_GET_SYNC_FILE_FD => return Err(ENOSYS),
        _ => return Err(EINVAL),
    }
    fence_valid(STATE.lock().open(open_id)?, &r.fence)?;
    let h = crate::kenv::drm::syncobj_create(open_id, true).ok_or(ENOMEM)?;
    write_user::<u32>(a, h)?; // out.handle
    write_user::<u32>(a + 4, 0)?;
    Ok(0)
}

fn wait_fences(a: u64, open_id: u32) -> Result<usize, i32> {
    let w: WaitFencesIn = read_user(a)?;
    if w.fence_count == 0 || w.fence_count > 1024 { return Err(EINVAL); }
    let fences: Vec<Fence> = read_array(w.fences, w.fence_count as usize)?;
    {
        let mut st = STATE.lock();
        let o = st.open(open_id)?;
        for f in &fences { fence_valid(o, f)?; }
        for f in &fences {
            if let Some(&e) = o.failed.get(&(f.ctx_id, f.ip_type, f.ip_instance, f.ring, f.seq_no)) { return Err(e); }
        }
    }
    write_user::<[u32; 2]>(a, [1, 0])?; // status 1 = signalled, first_signaled 0
    Ok(0)
}

// ── dispatch ─────────────────────────────────────────────────────────────────

fn ioctl(cmd: u32, arg: usize, open_id: u32) -> Option<Result<usize, DriverError>> {
    let nr = cmd & 0xFF;
    if !(DRM_COMMAND_BASE..0xA0).contains(&nr) { return None; }
    let nr = nr - DRM_COMMAND_BASE;
    let size = ioc_size(cmd) as usize;
    let a = arg as u64;
    uwin::reset(crate::kenv::sched::current_pid);
    // Linux drm_ioctl(): a struct shorter than ours is zero-extended on the way
    // in and truncated on the way out, never refused.
    let held: core::cell::Cell<Option<uwin::Guard>> = core::cell::Cell::new(None);
    let need = |n: usize| {
        if a == 0 { return Err(EINVAL); }
        if size < n {
            match uwin::enter(crate::kenv::sched::current_pid(), a, size, n) {
                Some(g) => held.set(Some(g)),
                None => return Err(EINVAL),
            }
        }
        Ok(())
    };
    let r: Result<usize, i32> = match nr {
        NR_GEM_CREATE => need(GEM_CREATE_UNION_SIZE).and_then(|_| gem_create(a, open_id)),
        NR_GEM_MMAP => need(GEM_MMAP_UNION_SIZE).and_then(|_| gem_mmap(a, open_id)),
        NR_CTX => need(CTX_UNION_SIZE).and_then(|_| ctx_ioctl(a, open_id)),
        NR_BO_LIST => need(BO_LIST_UNION_SIZE).and_then(|_| bo_list_ioctl(a, open_id)),
        NR_CS => need(CS_UNION_SIZE).and_then(|_| cs(a, open_id)),
        NR_INFO => need(core::mem::size_of::<Info>()).and_then(|_| info(a)),
        NR_GEM_METADATA => need(core::mem::size_of::<GemMetadata>()).and_then(|_| gem_metadata(a, open_id)),
        NR_GEM_WAIT_IDLE => need(GEM_WAIT_IDLE_UNION_SIZE).and_then(|_| gem_wait_idle(a, open_id)),
        NR_GEM_VA => need(core::mem::size_of::<GemVa>()).and_then(|_| gem_va(a, open_id)),
        NR_WAIT_CS => need(WAIT_CS_UNION_SIZE).and_then(|_| wait_cs(a, open_id)),
        NR_GEM_OP => need(core::mem::size_of::<GemOp>()).and_then(|_| gem_op(a, open_id)),
        NR_GEM_USERPTR => Err(ENODEV),
        NR_WAIT_FENCES => need(WAIT_FENCES_UNION_SIZE).and_then(|_| wait_fences(a, open_id)),
        // RESERVE_VMID / UNRESERVE_VMID: nothing to reserve (out.flags 0).
        NR_VM => need(VM_UNION_SIZE).and_then(|_| {
            let op: u32 = read_user(a)?;
            if op != AMDGPU_VM_OP_RESERVE_VMID && op != AMDGPU_VM_OP_UNRESERVE_VMID { return Err(EINVAL); }
            write_user::<u64>(a, 0)?;
            Ok(0)
        }),
        NR_FENCE_TO_HANDLE => need(FENCE_TO_HANDLE_UNION_SIZE).and_then(|_| fence_to_handle(a, open_id)),
        NR_SCHED => need(core::mem::size_of::<SchedIn>()).and_then(|_| {
            let s: SchedIn = read_user(a)?;
            if s.op != 1 && s.op != 2 { return Err(EINVAL); }
            Ok(0)
        }),
        NR_USERQ | NR_USERQ_SIGNAL | NR_USERQ_WAIT => Err(ENODEV), // userq_ip_mask is 0
        _ => Err(EINVAL),
    };
    match r {
        Ok(v) => { ulog!(3, "open {}: ioctl nr {:#x} size {} -> {}", open_id, nr, size, v); Some(Ok(v)) }
        Err(e) => {
            // Probing answers (EINVAL/ENODEV/ENOENT) are routine.
            let lvl = if e == ENOMEM || e == EFAULT || e == EBUSY { 1 } else { 2 };
            ulog!(lvl, "open {}: ioctl nr {:#x} (size {}, cmd {:#x}) -> -{}", open_id, nr, size, cmd, e);
            Some(Err(err(e)))
        }
    }
}

// ── backend hooks ────────────────────────────────────────────────────────────

fn mmap(token: u64, open_id: u32) -> Option<(u64, bool)> {
    let st = STATE.lock();
    let o = st.opens.get(&open_id)?;
    let hit = o.handles.values().filter_map(|obj| st.bos.get(obj)).find(|b| b.phys == token);
    match hit {
        Some(b) => Some((token, b.create.domain_flags & AMDGPU_GEM_CREATE_CPU_GTT_USWC != 0)),
        None => {
            if MMAP_MISSES.fetch_add(1, Ordering::Relaxed) < 16 { ulog!(1, "mmap token {:#x} is not an amdgpu token", token); }
            None
        }
    }
}

/// sys_mmap's page pin: the range must lie inside one live object this open holds a handle on.
fn mmap_pin(token: usize, len: usize, open_id: u32) -> Option<Vec<usize>> {
    let st = STATE.lock();
    let t = token as u64;
    let (&obj, b) = st.bos.iter().find(|(_, b)| t >= b.phys && t - b.phys < b.size)?;
    let mine = open_id == 0 || st.opens.get(&open_id).map_or(false, |o| o.handles.values().any(|&h| h == obj));
    let pages = ((len as u64).checked_add(4095)? / 4096) as usize;
    let end = t.checked_add(pages as u64 * 4096)?;
    if b.dead || !mine || t & 0xFFF != 0 || len == 0 || end > b.phys + b.size { return Some(Vec::new()); }
    let v: Vec<usize> = (0..pages).map(|i| token + i * 4096).collect();
    crate::kenv::mm::pageref::inc_many(&v);
    Some(v)
}

fn gem_close(handle: u32, open_id: u32) -> Option<Result<usize, DriverError>> {
    let mut st = STATE.lock();
    let o = st.opens.get_mut(&open_id)?;
    let obj = o.handles.remove(&handle)?;
    // The mappings go with the handle (`amdgpu_gem_object_close`), also when somebody else keeps the object.
    o.va.retain(|_, m| m.obj != obj);
    st.bo_unref(obj, true);
    drop(st);
    ulog!(2, "open {}: GEM_CLOSE {}", open_id, handle);
    Some(Ok(0))
}

/// `amdgpu_gem_prime_export`: the dma-buf takes one reference on the object. An object that belongs to one VM for good is not
/// shared. Tiling and metadata are the object's, so an importer reads what the exporter set.
fn prime_export(handle: u32, open_id: u32) -> Option<UapiPrime> {
    let mut st = STATE.lock();
    let obj = *st.opens.get(&open_id)?.handles.get(&handle)?;
    let b = st.bos.get_mut(&obj)?;
    if b.create.domain_flags & AMDGPU_GEM_CREATE_VM_ALWAYS_VALID != 0 { return Some(UapiPrime::REFUSED); }
    b.exports += 1;
    ulog!(2, "open {}: PRIME export {} (obj {}, {} KiB)", open_id, handle, obj, b.size >> 10);
    // Without CPU access the dma-buf cannot be mapped either.
    let cpu = b.create.domain_flags & AMDGPU_GEM_CREATE_NO_CPU_ACCESS == 0;
    Some(UapiPrime { phys: if cpu { b.phys as usize } else { 0 }, order: 0, pages: if cpu { (b.size / 4096) as usize } else { 0 }, len: b.size as usize, obj })
}

/// The importer's own handle on the object, or the one it already has (`drm_gem_prime_fd_to_handle`). No wait for fences: a
/// submission has ended when its ioctl returns, so whoever finds an object finds finished work.
fn prime_import(obj: u32, open_id: u32) -> Option<u32> {
    let mut st = STATE.lock();
    if st.bos.get(&obj).map_or(true, |b| b.dead) { return None; }
    let o = st.open(open_id).ok()?;
    if let Some((&h, _)) = o.handles.iter().find(|(_, &v)| v == obj) { return Some(h); }
    let h = alloc_handle(o);
    o.handles.insert(h, obj);
    st.bos.get_mut(&obj)?.handles += 1;
    ulog!(2, "open {}: PRIME import obj {} -> handle {}", open_id, obj, h);
    Some(h)
}
fn bo_release(obj: u32) -> bool {
    let mut st = STATE.lock();
    if !st.bos.contains_key(&obj) { return false; }
    st.bo_unref(obj, false);
    true
}

/// Every fence this backend hands out is already signalled.
fn fence_done(_f: u64) -> bool { true }

fn release_open(open_id: u32) {
    let mut st = STATE.lock();
    let Some(o) = st.opens.remove(&open_id) else { return };
    let (nh, nc) = (o.handles.len(), o.ctxs.len());
    for (_, obj) in o.handles { st.bo_unref(obj, true); }
    let live = st.bos.len();
    drop(st);
    ulog!(2, "open {}: closed ({} handles, {} contexts; {} objects live)", open_id, nh, nc, live);
}

fn put(out: &mut [u8], s: &[u8]) -> usize {
    let n = s.len().min(out.len());
    out[..n].copy_from_slice(&s[..n]);
    n
}

/// PCI attributes libdrm's drmGetDevices2 and Mesa's amdgpu_winsys read (the slot is the staged 00:04.0).
fn sysfs_attr(attr: &[u8], out: &mut [u8]) -> Option<usize> {
    let s = match attr {
        b"vendor" => alloc::format!("0x{:04x}\n", PCI_VENDOR),
        b"device" => alloc::format!("0x{:04x}\n", PCI_DEVICE),
        b"subsystem_vendor" => alloc::format!("0x{:04x}\n", PCI_VENDOR),
        b"subsystem_device" => alloc::format!("0x{:04x}\n", PCI_DEVICE),
        b"revision" => alloc::format!("0x{:02x}\n", PCI_REVISION),
        b"class" => alloc::format!("0x{:06x}\n", PCI_CLASS),
        b"uevent" => alloc::format!(
            "DRIVER=amdgpu\nPCI_CLASS={:X}\nPCI_ID={:04X}:{:04X}\nPCI_SUBSYS_ID={:04X}:{:04X}\nPCI_SLOT_NAME=0000:00:04.0\nMODALIAS=pci:v{:08X}d{:08X}sv{:08X}sd{:08X}bc{:02X}sc{:02X}i{:02X}\n",
            PCI_CLASS, PCI_VENDOR, PCI_DEVICE, PCI_VENDOR, PCI_DEVICE,
            PCI_VENDOR, PCI_DEVICE, PCI_VENDOR, PCI_DEVICE, PCI_CLASS >> 16, (PCI_CLASS >> 8) & 0xff, PCI_CLASS & 0xff),
        b"config" => {
            let mut c = [0u8; 64];
            c[0..2].copy_from_slice(&PCI_VENDOR.to_le_bytes());
            c[2..4].copy_from_slice(&PCI_DEVICE.to_le_bytes());
            c[8] = PCI_REVISION;
            c[11] = 0x03;
            c[0x2c..0x2e].copy_from_slice(&PCI_VENDOR.to_le_bytes());
            c[0x2e..0x30].copy_from_slice(&PCI_DEVICE.to_le_bytes());
            return Some(put(out, &c));
        }
        _ => return None,
    };
    Some(put(out, s.as_bytes()))
}

static BACKEND: UapiBackend = UapiBackend {
    name: "amdgpu",
    version: VERSION,
    date: "0",
    desc: "AMD GPU",
    ioctl,
    user_args: true,
    gem_close,
    mmap,
    release_open,
    prime_export,
    prime_import,
    bo_release,
    fence_done,
    sysfs_attr,
};

/// Register the fake backend: card0/renderD128 answer `amdgpu` 3.64.0 from now on.
pub(super) fn register_fake() {
    if let Some(v) = super::opt("amdgpu.uapi_log") { LOG.store(v as u32, Ordering::Relaxed); }
    crate::kenv::uapi::register(&BACKEND);
    crate::kenv::uapi::set_mmap_pin(mmap_pin);
    log(&alloc::format!(
        "==== fake UAPI registered: /dev/dri/card0 + renderD128 answer 'amdgpu' {}.{}.{} for {:04x}:{:04x} rev {:02x} (GC 10.3.6, {} CUs, VRAM {} MiB, GTT {} MiB); \
         execution: soft CP (PM4 + SDMA walkers, softcp.rs) ====",
        VERSION.0, VERSION.1, VERSION.2, PCI_VENDOR, PCI_DEVICE, PCI_REVISION, table::DEV_INFO.cu_active_number,
        table::VRAM_GTT.vram_size >> 20, table::VRAM_GTT.gtt_size >> 20));
}
