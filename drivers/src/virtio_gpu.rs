#[allow(unused_imports)]
use leandros_lib::mmio::{MmioRd, MmioWr};
use leandros_lib::virtio_state::{self, VirtioState};
use alloc::vec::Vec;
use crate::kenv::pm;
use crate::vgpu_replay::{Replay, Sent};
use crate::kenv::pci::{PciDevice, find_device, pci_read_config_8, pci_read_config_16, pci_read_config_32, pci_write_config_16};

const VIRTIO_PCI_VENDOR: u16 = 0x1af4;
const VIRTIO_PCI_DEVICE_GPU: u16 = 0x1050;

#[repr(C, packed)]
struct VirtioPciCommonCfg {
    device_feature_select: u32,
    device_feature: u32,
    driver_feature_select: u32,
    driver_feature: u32,
    config_msix_vector: u16,
    num_queues: u16,
    device_status: u8,
    config_generation: u8,
    queue_select: u16,
    queue_size: u16,
    queue_msix_vector: u16,
    queue_enable: u16,
    queue_notify_off: u16,
    queue_desc: u64,
    queue_driver: u64,
    queue_device: u64,
}

#[repr(C, packed)]
struct VirtqDesc {
    addr: u64,
    len: u32,
    flags: u16,
    next: u16,
}

const VIRTQ_DESC_F_NEXT: u16 = 1;
const VIRTQ_DESC_F_WRITE: u16 = 2;

// The avail/used rings are variable length (one entry per queue slot), sized
// at runtime from the negotiated queue_size.  The `ring` field is a flexible
// array: it carries no entries in the struct itself, and the ring is always
// accessed through an explicit byte offset past the 4-byte header so the entry
// count is bounded by the queue size rather than a hardcoded array length.
#[repr(C, packed)]
struct VirtqAvail {
    flags: u16,
    idx: u16,
    ring: [u16; 0],
}

#[repr(C, packed)]
struct VirtqUsed {
    flags: u16,
    idx: u16,
    ring: [VirtqUsedElem; 0],
}

#[repr(C, packed)]
struct VirtqUsedElem {
    id: u32,
    len: u32,
}

/// A `VIRTIO_PCI_CAP_SHARED_MEMORY_CFG` window: a host-owned BAR region that
/// host-visible blob resources are mapped into by `RESOURCE_MAP_BLOB`.
///
/// This is a fundamentally different mechanism from `RESOURCE_ATTACH_BACKING`,
/// which the rest of this driver uses: attach-backing hands the host guest-RAM
/// pages the *guest* allocated, whereas a shared-memory region is *host* memory
/// the guest maps a window onto.  The region is deliberately **not** mapped into
/// kernel VA at probe time: QEMU's `hostmem=` is routinely gigabytes, and eagerly
/// mapping it would exhaust the kernel page tables.  Only the sub-ranges that
/// `RESOURCE_MAP_BLOB` actually hands out get mapped, on demand.

pub use crate::vgpu_abi::*;

pub struct VirtioGpuDevice {
    _pci_dev: PciDevice,
    common_cfg: *mut VirtioPciCommonCfg,
    notify_cfg: *mut u32,
    notify_off_multiplier: u32,
    _device_cfg: *mut u8,
    /// Feature bits actually negotiated with the host (bit N = feature N).
    /// Bit 32+ live in `features_hi`.
    features: u32,
    features_hi: u32,
    /// The host-visible blob window, if the device exposed one.
    shmem: Option<SharedMemRegion>,
    /// MSI-X: config-space offset of the capability and the mapped vector
    /// table, when the device has one and this arch can take the interrupt.
    /// `None` leaves completion to the tick poller alone.
    msix: Option<(u8, *mut u32)>,
    /// The ISR status byte (`VIRTIO_PCI_CAP_ISR_CFG`). Reading it returns and
    /// clears the queue/config interrupt bits and deasserts INTx; null when
    /// the device did not expose one.
    #[cfg_attr(not(target_arch = "aarch64"), allow(dead_code))] // the INTx path
    isr_cfg: *mut u8,
    /// GIC INTID the device's INTx pin is armed on (aarch64), `None` when
    /// completion is left to the tick poller.
    #[cfg_attr(not(target_arch = "aarch64"), allow(dead_code))] // the INTx path
    intx: Option<u32>,
    /// Monotonically increasing fence id.  Never reused, never zero: the host
    /// treats fence_id 0 as "no fence" on some paths.
    next_fence_id: u64,
    /// Every fence id `<= fence_floor` has retired. Fences that retired ahead
    /// of a lower unretired one (a Venus ring finishing before an older
    /// submission on another ring) wait in `fences_ahead` until the floor
    /// reaches them, so `fence_retired` is exact rather than a watermark that
    /// would declare an unfinished fence done because a later one finished.
    fence_floor: u64,
    /// Per-(context, ring) fence timelines (Linux's per-ring fence contexts). A
    /// ring-indexed fenced command of context `c` ring `r` is numbered
    /// `(c*64+r) << FENCE_TL_SHIFT | seq` on its own timeline, `seq` from
    /// `TL_NEXT_SEQ` (never reused, never 0), and its retirement is tracked
    /// by `TL_FLOOR` (every seq `<=` it has retired). Timeline 0 is the
    /// legacy global one (`next_fence_id`/`fence_floor`): unringed commands,
    /// which the host retires in global submission order. One stalled context
    /// therefore holds back only its own timeline.
    /// Hold window (test knob): the first fenced ids submitted after the hold
    /// began; only these are parked.
    hold_win: [u64; 16],
    hold_win_n: usize,
    /// Mode 6: the swallowed chain head (`usize::MAX` = none).
    hold_stash: usize,
    /// Retired fence ids above `fence_floor`; 0 marks a free slot. Sized to the
    /// control queue, which bounds how many fences can be outstanding at all.
    fences_ahead: Vec<u64>,
    /// Retire time (us) of each `fences_ahead` slot, for the head-of-line histogram.
    fences_ahead_t: Vec<u64>,
    /// Retirements parked by the fence-hold test knob (`FENCE_HOLD_UNTIL_US`).
    held: [u64; FENCE_HELD_MAX],
    /// When each `held` entry was parked (us), for the watchdog.
    held_t: [u64; FENCE_HELD_MAX],
    held_n: usize,
    /// Occupied `fences_ahead` slots.
    ahead_n: usize,
    /// Control-queue commands the host has not answered yet, indexed by the
    /// head descriptor of their chain. See `Inflight`.
    inflight: Vec<Option<Inflight>>,
    /// Pages whose command has completed but which were reaped in tick context,
    /// where the buddy allocator must not be entered. Drained by the next
    /// `submit`/`submit_async` from task context. Capacity reserved at init so
    /// a push never allocates.
    deferred_free: Vec<(usize, usize)>,
    /// Context ids in use (bit n = id n, ids below `CTX_ID_POOL`).
    ctx_ids_used: [u64; (CTX_ID_POOL / 64) as usize],
    /// Ids whose destroyed context left a chain parked host-side.
    ctx_ids_parked: [u64; (CTX_ID_POOL / 64) as usize],
    /// Next resource id for 3D/blob resources.  1 is the console scanout and 2
    /// is the cursor, so 3D allocation starts above them.
    next_3d_resource_id: u32,
    current_resource_id: u32,
    scanout_w: u32,
    scanout_h: u32,

    queues: [Option<VirtioQueue>; 2],

    /// Backing store for the 64x64 cursor image (resource `CURSOR_RESOURCE_ID`).
    /// Physically contiguous — `attach_backing` emits a single mem entry.
    cursor_phys: u64,
    cursor_virt: usize,
    /// Resource created + backed + a first image uploaded.
    cursor_ready: bool,
    /// Last position pushed to the host, to suppress redundant MOVE_CURSORs.
    cursor_pos: (u32, u32),
    /// `false` once the cursor has been hidden with `resource_id = 0`.
    cursor_visible: bool,
    /// Hotspot of the image shown, to show it again after a sleep.
    cursor_hot: (u32, u32),

    /// The device's setup from before a sleep (`sleep_suspend`).
    asleep: Option<VirtioState>,
    /// The commands that make the resources with pages of the guest behind them, in order: a sleep makes the host
    /// forget its resources. Kept only where a suspend to RAM is possible (`replay_mode`).
    replay: Replay,
    replay_mode: ReplayMode,
    /// Contexts from before a sleep (bit n = id n): the host does not know them any more.
    ctx_ids_gone: [u64; (CTX_ID_POOL / 64) as usize],
}

/// `Undecided` until the kernel command line is known: the commands are kept.
#[derive(Clone, Copy, PartialEq, Eq)]
enum ReplayMode { Undecided, On, Off }

unsafe impl Send for VirtioGpuDevice {}
unsafe impl Sync for VirtioGpuDevice {}

struct VirtioQueue {
    _id: u16,
    size: u16,
    notify_off: u16,
    last_used_idx: u16,
    free_head: u16,
    num_free: u16,
    
    desc: *mut VirtqDesc,
    avail: *mut VirtqAvail,
    used: *mut VirtqUsed,
}

unsafe impl Send for VirtioQueue {}
unsafe impl Sync for VirtioQueue {}

impl VirtioQueue {
    unsafe fn add_desc(&mut self, addr: u64, len: u32, flags: u16) -> u16 {
        if self.num_free == 0 {
            panic!("[GPU] VirtIO Queue descriptor overflow!");
        }
        let id = self.free_head;
        if id == 0xFFFF {
            panic!("[GPU] VirtIO Queue free list corruption!");
        }
        let d = self.desc.add(id as usize);
        self.free_head = (*d).next;
        self.num_free -= 1;
        
        (*d).addr = addr;
        (*d).len = len;
        (*d).flags = flags;
        (*d).next = 0;
        id
    }

    unsafe fn free_chain(&mut self, mut head: u16) {
        while head != 0xFFFF {
            let d = self.desc.add(head as usize);
            let flags = (*d).flags;
            let next = (*d).next;
            
            // Push back to free list
            (*d).next = self.free_head;
            self.free_head = head;
            self.num_free += 1;
            
            if (flags & VIRTQ_DESC_F_NEXT) != 0 {
                head = next;
            } else {
                break;
            }
        }
    }

    unsafe fn submit(&mut self, head: u16) {
        let a = self.avail;
        let ring_idx = (*a).idx as usize % self.size as usize;
        // The avail ring is a flexible array starting 4 bytes in (past flags +
        // idx); index it explicitly, bounded by the negotiated queue size.
        let ring_ptr = (a as usize + 4) as *mut u16;
        ring_ptr.add(ring_idx).write_volatile(head);
        
        core::sync::atomic::fence(core::sync::atomic::Ordering::SeqCst);
        (*a).idx = (*a).idx.wrapping_add(1);
    }
}

#[repr(C, packed)]
#[derive(Copy, Clone)]
pub struct VirtioGpuCtrlHdr {
    pub type_: u32,
    pub flags: u32,
    pub fence_id: u64,
    pub ctx_id: u32,
    pub padding: u32,
}

/// virtio-gpu control commands.
///
/// These numbers are the authoritative ones from the Linux uAPI header
/// `include/uapi/linux/virtio_gpu.h` (byte-identical to QEMU's vendored copy in
/// `include/standard-headers/linux/virtio_gpu.h`).  The host demultiplexes the
/// control queue purely on `hdr.type_`, so a value that disagrees with the host
/// does not fail loudly — it silently executes a *different* command, or is
/// rejected as unknown.  2D commands live in `0x01xx`, 3D/context commands in
/// `0x02xx`, cursor commands in `0x03xx`.
///
/// Note `ResourceCreateBlob` is `0x010c`, i.e. in the 2D block, not the 3D one —
/// blob resources are not a 3D-only feature upstream.
#[derive(Copy, Clone, PartialEq, Eq)]
pub enum VirtioGpuCmd {
    // ── 2D commands ──
    GetDisplayInfo = 0x0100,
    ResourceCreate2d = 0x0101,
    ResourceUnref = 0x0102,
    SetScanout = 0x0103,
    ResourceFlush = 0x0104,
    TransferToHost2d = 0x0105,
    ResourceAttachBacking = 0x0106,
    ResourceDetachBacking = 0x0107,
    GetCapsetInfo = 0x0108,
    GetCapset = 0x0109,
    GetEdid = 0x010a,
    ResourceAssignUuid = 0x010b,
    ResourceCreateBlob = 0x010c,
    SetScanoutBlob = 0x010d,

    // ── 3D / context commands ──
    CtxCreate = 0x0200,
    CtxDestroy = 0x0201,
    CtxAttachResource = 0x0202,
    CtxDetachResource = 0x0203,
    ResourceCreate3d = 0x0204,
    TransferToHost3d = 0x0205,
    TransferFromHost3d = 0x0206,
    Submit3d = 0x0207,
    ResourceMapBlob = 0x0208,
    ResourceUnmapBlob = 0x0209,

    // Cursor-queue commands (queue 1).  These take no response descriptor.
    UpdateCursor = 0x0300,
    MoveCursor = 0x0301,
}

// ── Response codes (virtio_gpu_ctrl_type) ────────────────────────────────────
pub const VIRTIO_GPU_RESP_OK_NODATA: u32 = 0x1100;
pub const VIRTIO_GPU_RESP_OK_DISPLAY_INFO: u32 = 0x1101;
pub const VIRTIO_GPU_RESP_OK_CAPSET_INFO: u32 = 0x1102;
pub const VIRTIO_GPU_RESP_OK_CAPSET: u32 = 0x1103;
pub const VIRTIO_GPU_RESP_OK_MAP_INFO: u32 = 0x1106;

/// Set once the first SUBMIT_3D reply is seen not to echo the fence we asked
/// for, so the diagnosis is stated once instead of once per frame.
// ── Control-queue census ─────────────────────────────────────────────────────
//
// Presents, transfers and SUBMIT_3D are submitted asynchronously (`submit_async`)
// and cost the vCPU only the enqueue; commands whose reply is needed (`submit`)
// still spin the vCPU for a host round trip, with the tick let in. Under Venus
// the host has real GPU work behind a fenced round trip, where softpipe had a
// memcpy — which is why the split matters.
//
// The cursor queue is deliberately NOT counted here: it is fire-and-forget (a
// single read-only descriptor, no response), so cursor motion cannot stall.
// That asymmetry is itself diagnostic — if a freeze correlates with input that
// moves only the cursor, this is not where it is.
//
// `ctrlq_n` counts every command kicked. `ctrlq_us` is the vCPU time spent
// waiting — synchronous round trips plus ring-full waits — against
// `ctrlq_sync` for the mean; `ctrlq_max` catches the outlier a mean hides.
// `ctrlq_to` counts the bounded-wait bail-out, which also prints
// `[GPU] control-queue TIMEOUT` on its own.
pub static CTRLQ_CMDS: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
pub static CTRLQ_SPIN_US: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
pub static CTRLQ_SPIN_MAX_US: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
pub static CTRLQ_TIMEOUTS: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
/// Commands submitted without waiting (`submit_async`) / with a spin (`submit`).
/// `ctrlq_us` above now counts only the spinning half plus ring-full waits —
/// the vCPU time the queue actually costs — while `ctrlq_lat_us` is how long
/// the asynchronous commands took the host to answer, which nobody waited for.
pub static CTRLQ_ASYNC: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
pub static CTRLQ_SYNC: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
pub static CTRLQ_ASYNC_LAT_US: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
pub static CTRLQ_ASYNC_LAT_MAX_US: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
/// Times a submit found the ring full and had to wait for the host.
pub static CTRLQ_ROOM_WAITS: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
/// Asynchronous commands the host answered with an error (nobody else sees it).
pub static CTRLQ_ASYNC_REFUSED: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
/// Pages a tick-context reap could neither free nor defer. Should stay 0.
pub static CTRLQ_LEAKED_PAGES: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

static SUBMIT3D_FENCE_ECHO_WARNED: core::sync::atomic::AtomicBool =
    core::sync::atomic::AtomicBool::new(false);

/// Set in `hdr.flags` to ask the host to signal `hdr.fence_id` on completion.
pub const VIRTIO_GPU_FLAG_FENCE: u32 = 1 << 0;
/// Set in `hdr.flags` to declare that `hdr.ring_idx` (the first byte of what
/// this driver calls `padding`, matching `struct virtio_gpu_ctrl_hdr`) names the
/// per-context ring the fence belongs to. Without it the host creates a plain
/// context-wide fence, which is what every submission got before ring plumbing.
pub const VIRTIO_GPU_FLAG_INFO_RING_IDX: u32 = 1 << 1;

// ── Feature bits ─────────────────────────────────────────────────────────────
/// Transport feature: bit 32, i.e. bit 0 of feature-select word 1.
pub const VIRTIO_F_VERSION_1: u32 = 32;

// ── Capset ids (virtio_gpu.h) ────────────────────────────────────────────────
pub const VIRTIO_GPU_CAPSET_VIRGL: u32 = 1;
pub const VIRTIO_GPU_CAPSET_VIRGL2: u32 = 2;
pub const VIRTIO_GPU_CAPSET_VENUS: u32 = 4;

/// `context_init` low byte selects the context type; see
/// `VIRTIO_GPU_CONTEXT_INIT_CAPSET_ID_MASK`.
pub const VIRTIO_GPU_CONTEXT_INIT_CAPSET_ID_MASK: u32 = 0x0000_00ff;


/// Position payload shared by UPDATE_CURSOR and MOVE_CURSOR (16 bytes).
#[repr(C, packed)]
#[derive(Copy, Clone)]
struct VirtioGpuCursorPos {
    scanout_id: u32,
    x: u32,
    y: u32,
    padding: u32,
}

/// `struct virtio_gpu_update_cursor` — 24 + 16 + 16 = 56 bytes.
#[repr(C, packed)]
#[derive(Copy, Clone)]
struct VirtioGpuUpdateCursor {
    hdr: VirtioGpuCtrlHdr,
    pos: VirtioGpuCursorPos,
    resource_id: u32,
    hot_x: u32,
    hot_y: u32,
    padding: u32,
}

/// The host requires cursor images to be exactly this size; QEMU silently drops
/// uploads of any other geometry (hw/display/virtio-gpu.c).
/// Resource 1 is the scanout framebuffer, so the cursor image lives in 2.
pub const CURSOR_RESOURCE_ID: u32 = 2;

/// Set to `true` to drive a kernel-owned cursor straight from pointer state, as
/// a standalone check of the cursor queue and the host overlay path.  Ships
/// `false`: the compositor owns the cursor via the atomic cursor plane.
pub const CURSOR_DEBUG: bool = false;

/// Cursor-path tracing.  Goes straight to the UART (not gated on RENDER_DEBUG,
/// which is compiled out) so the Stage-0 gate is observable in the serial log.
#[inline(always)]
fn cdebug(msg: &str) {
    if CURSOR_DEBUG {
        crate::kenv::pci::serial_debug(msg);
    }
}

const VIRTIO_PCI_CAP_COMMON_CFG: u8 = 1;
const VIRTIO_PCI_CAP_NOTIFY_CFG: u8 = 2;
const VIRTIO_PCI_CAP_ISR_CFG:    u8 = 3;
const VIRTIO_PCI_CAP_DEVICE_CFG: u8 = 4;
/// `struct virtio_pci_cap64` — carries a host-memory window (`shmid` at cap+5,
/// 64-bit offset/length split across cap+8/+12 and cap+16/+20).
const VIRTIO_PCI_CAP_SHARED_MEMORY_CFG: u8 = 8;

const VIRTIO_STATUS_ACKNOWLEDGE: u8 = 1;
const VIRTIO_STATUS_DRIVER:      u8 = 2;
const VIRTIO_STATUS_DRIVER_OK:   u8 = 4;
const VIRTIO_STATUS_FEATURES_OK: u8 = 8;

#[repr(C, packed)]
struct VirtioGpuResourceCreate2d {
    hdr: VirtioGpuCtrlHdr,
    resource_id: u32,
    format: u32,
    width: u32,
    height: u32,
}

#[repr(C, packed)]
#[derive(Copy, Clone)]
pub struct VirtioGpuRect {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

#[repr(C, packed)]
struct VirtioGpuSetScanout {
    hdr: VirtioGpuCtrlHdr,
    r: VirtioGpuRect,
    scanout_id: u32,
    resource_id: u32,
}

#[repr(C, packed)]
struct VirtioGpuTransferToHost2d {
    hdr: VirtioGpuCtrlHdr,
    r: VirtioGpuRect,
    offset: u64,
    resource_id: u32,
    padding: u32,
}

#[repr(C, packed)]
struct VirtioGpuResourceFlush {
    hdr: VirtioGpuCtrlHdr,
    r: VirtioGpuRect,
    resource_id: u32,
    padding: u32,
}

#[repr(C, packed)]
struct VirtioGpuResourceCreate3d {
    hdr: VirtioGpuCtrlHdr,
    resource_id: u32,
    target: u32,
    format: u32,
    bind: u32,
    width: u32,
    height: u32,
    depth: u32,
    array_size: u32,
    last_level: u32,
    nr_samples: u32,
    flags: u32,
    padding: u32,
}

#[repr(C, packed)]
#[derive(Copy, Clone)]
struct VirtioGpuBox {
    x: u32,
    y: u32,
    z: u32,
    w: u32,
    h: u32,
    d: u32,
}

#[repr(C, packed)]
struct VirtioGpuTransferToHost3d {
    hdr: VirtioGpuCtrlHdr,
    box_: VirtioGpuBox,
    offset: u64,
    resource_id: u32,
    level: u32,
    stride: u32,
    layer_stride: u32,
}

/// DMA pages for a control-queue chain. In hard-IRQ context the buddy free list (a plain lock held with
/// IRQs on) must not be entered: order-0 buffers come from `crate::kenv::mm::atomic_pool` (4 KiB class, page aligned,
/// zeroed here). Larger orders in IRQ context fail like an allocation failure.
fn chain_alloc(order: usize) -> Option<usize> {
    if crate::kenv::sched::irqctx::in_interrupt() {
        if order != 0 { return None; }
        let p = crate::kenv::mm::atomic_pool::alloc(4096, 4096)?;
        unsafe { core::ptr::write_bytes(p, 0, 4096); }
        return crate::kenv::mm::virt_to_phys_range(p as usize, 4096);
    }
    crate::kenv::mm::buddy::alloc(order)
}

/// Counterpart of `chain_alloc`: pool pages return to the pool from any context.
fn chain_free(phys: usize, order: usize) {
    let v = crate::kenv::mm::phys_to_virt(phys) as *mut u8;
    if crate::kenv::mm::atomic_pool::owns(v) { crate::kenv::mm::atomic_pool::free(v); } else { crate::kenv::mm::buddy::free(phys, order); }
}

/// Smallest buddy order whose allocation covers `bytes` (a contiguous run of
/// `1 << order` pages).  `bytes == 0` still yields one page.
pub fn order_for_bytes(bytes: usize) -> usize {
    let pages = ((bytes + 4095) >> 12).max(1);
    if pages == 1 {
        0
    } else {
        (usize::BITS - (pages - 1).leading_zeros()) as usize
    }
}

/// One control-queue chain the host has not answered yet. Indexed by its
/// head descriptor in `VirtioGpuDevice::inflight`. `Copy` so a reap can lift it
/// out before mutating the device.
#[derive(Clone, Copy)]
struct Inflight {
    req_phys: usize, req_order: usize,
    /// 0 when the command carried no payload descriptor.
    pay_phys: usize, pay_order: usize,
    resp_phys: usize, resp_order: usize, resp_capacity: usize,
    /// 0 = unfenced.
    fence_id: u64,
    hdr_type: u32,
    /// `monotonic_us` at kick, for the completion-latency census.
    submitted_us: u64,
    /// A `submit` caller is spinning on `done`; the reaper must not free the
    /// buffers, the caller reads the reply out of them.
    sync: bool,
    done: bool,
    resp_type: u32,
    /// Its fence was written off by the whole-host-silent watchdog. The chain is still the host's.
    abandoned: bool,
    /// Its context was destroyed with the command unanswered. The fence is
    /// NOT written off: it stays pending (fence_id kept) until the host
    /// answers it, like a Linux `virtio_gpu_fence` outliving its context.
    orphaned: bool,
}

/// Bound on any control-queue wait, in spin iterations (each ≤ one
/// `irq_window` in 256). The device answering nothing for this long is wedged.
const CTRLQ_WAIT_ITERS: u64 = 100_000_000;

/// Hard wall-clock bound on one control-queue wait, spinning or parked. A dead
/// host used to hold the device lock (and so every other CPU) for the iteration
/// bound, which is minutes; this caps it.
const CTRLQ_WAIT_MAX_US: u64 = 2_000_000;
/// After a wait times out the device counts as dead for this long: synchronous
/// submits fail at once (EIO upstream) instead of each burning the full bound
/// behind the lock. The next one after the window is a probe.
const CTRLQ_DEAD_WINDOW_US: u64 = 3_000_000;
/// `monotonic_us` until which the device is considered dead; 0 = alive.
static CTRLQ_DEAD_UNTIL_US: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

/// From a suspend to the end of the resume the address of the common configuration, else 0. In between the device may
/// be the running one from before, or one that was reset and must get no command.
static ASLEEP_CFG: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);
fn sleep_lost() -> bool {
    let cfg = ASLEEP_CFG.load(core::sync::atomic::Ordering::Relaxed);
    cfg != 0 && unsafe { virtio_state::lost(cfg) }
}

fn ctrlq_dead() -> bool {
    if sleep_lost() { return true; }
    let u = CTRLQ_DEAD_UNTIL_US.load(core::sync::atomic::Ordering::Relaxed);
    u != 0 && crate::kenv::sched::monotonic_us() < u
}

/// Fence id of the most recent present (`send_present_async`), 0 before the
/// first. Written under `VIRTIO_GPU`; read by the DRM layer right after the
/// present it just issued, on the same task, so it names that present.

/// All fence ids `<= GPU_FENCE_FLOOR` have retired. Lock-free mirror of
/// `VirtioGpuDevice::fence_floor` for the DRM layer's out-fence service, which
/// runs from the tick and must not take `VIRTIO_GPU`.

/// Number of fence timelines: 0 = legacy global, 1..FENCE_TLS = per context id
/// (`ctx_id < CTX_ID_POOL`). A fence id is `tl << FENCE_TL_SHIFT | seq`; the
/// legacy ids are plain small numbers, so a host that compares ids (QEMU's
/// legacy `fence_id <= retired`) never retires a ring fence by a legacy one.
pub const FENCE_CTXS: usize = CTX_ID_POOL as usize;
/// Rings per context (`VIRTGPU_CONTEXT_PARAM_NUM_RINGS` cap, Linux's 64).
pub const FENCE_RINGS: usize = 64;
pub const FENCE_TLS: usize = FENCE_CTXS * FENCE_RINGS;
pub const FENCE_TL_SHIFT: u32 = 40;
/// Timeline index of `(ctx, ring)`: `ctx << 6 | ring` (ctx 0 is legacy-only).
const fn fence_tl_of(ctx: usize, ring: usize) -> usize { ctx * FENCE_RINGS + ring }
/// Next seq of each timeline (never reused, never 0), under `VIRTIO_GPU`.
static TL_NEXT_SEQ: [core::sync::atomic::AtomicU64; FENCE_TLS] =
    [const { core::sync::atomic::AtomicU64::new(1) }; FENCE_TLS];
/// When the host last answered a fence of each timeline (us), for the
/// per-timeline watchdog.
static TL_LAST_ANSWER_US: [core::sync::atomic::AtomicU64; FENCE_TLS] =
    [const { core::sync::atomic::AtomicU64::new(0) }; FENCE_TLS];
const FENCE_SEQ_MASK: u64 = (1u64 << FENCE_TL_SHIFT) - 1;
/// Per-timeline floors (seq space), lock-free mirror of `tl_floor`; entry 0 is
/// the legacy floor (== `GPU_FENCE_FLOOR`).
static TL_FLOOR: [core::sync::atomic::AtomicU64; FENCE_TLS] =
    [const { core::sync::atomic::AtomicU64::new(0) }; FENCE_TLS];
/// Bumped on every floor movement of any timeline (syncobj wake hash).
/// Fenced submissions on a per-context timeline (stats).
static TL_FENCES: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

/// Lock-free mirror of `VirtioGpuDevice::fences_ahead` (fences retired ahead
/// of an older unretired one), slot for slot. Lets the DRM layer retire an
/// out-of-order fence without waiting for the global floor (design venusasync
/// part C). Segmented so it can grow without ever moving: chunk 0 is static,
/// later chunks of `AHEAD_CHUNK` slots are allocated in task context by
/// `ahead_reserve` (under the device lock, from `enqueue`) and never freed or
/// moved, so a lock-free reader (tick, ISR) only ever sees a null or a final
/// pointer. A slot is written only after its chunk exists; slots without a
/// mirror just make that fence wait for the floor.
const AHEAD_CHUNK: usize = 1024;
/// Hard ceiling on fences retired ahead of a stalled one (effectively
/// unreachable): beyond it fenced work is answered EAGAIN.
const AHEAD_MAX: usize = 65536;
static AHEAD_PUB: [core::sync::atomic::AtomicU64; AHEAD_CHUNK] =
    [const { core::sync::atomic::AtomicU64::new(0) }; AHEAD_CHUNK];
static AHEAD_EXTRA: [core::sync::atomic::AtomicPtr<core::sync::atomic::AtomicU64>; AHEAD_MAX / AHEAD_CHUNK] =
    [const { core::sync::atomic::AtomicPtr::new(core::ptr::null_mut()) }; AHEAD_MAX / AHEAD_CHUNK];

/// The mirror slot for table index `i`, if its chunk exists.
fn ahead_pub_slot(i: usize) -> Option<&'static core::sync::atomic::AtomicU64> {
    use core::sync::atomic::Ordering::Acquire;
    let c = i / AHEAD_CHUNK;
    if c == 0 { return Some(&AHEAD_PUB[i]); }
    let p = AHEAD_EXTRA.get(c - 1)?.load(Acquire);
    if p.is_null() { return None; }
    // SAFETY: a published chunk is AHEAD_CHUNK slots, leaked, never freed.
    Some(unsafe { &*p.add(i % AHEAD_CHUNK) })
}

/// Occupied retired-ahead slots (mirror of `VirtioGpuDevice::ahead_n`).
static AHEAD_COUNT: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
/// Capacity of `fences_ahead` and the queue size it tracks (stats).
static AHEAD_CAP: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
static AHEAD_QSIZE: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
/// Peak of `ahead_n`, and how many times the table was grown.
static AHEAD_PEAK: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
static AHEAD_GROWTHS: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
/// Fenced submissions refused at the hard ceiling `AHEAD_MAX` (EAGAIN).
static FENCE_SUBMIT_REFUSED: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
/// Retirements that found no slot: an invariant violation (`ahead_reserve`
/// keeps `ahead_n + qsize` slots free), counted rather than jumping the floor.
static FENCE_AHEAD_DROPPED: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

/// Why `enqueue` refused: `Busy` = the retired-ahead ceiling (retry later,
/// EAGAIN), `Other` = out of ring/memory (EIO as before).
#[derive(Clone, Copy, PartialEq, Eq)]
enum EnqErr { Busy, Other }

/// `submit_3d` failure: `Busy` = retired-ahead fence ceiling (answer EAGAIN),
/// `Other` = anything else (EIO). Decided under the device lock.

/// True while fenced work is refused for want of retired-ahead slots (the
/// ceiling). Callers turn a `submit_3d` failure into EAGAIN on this.
pub fn fence_table_at_ceiling() -> bool {
    AHEAD_COUNT.load(core::sync::atomic::Ordering::Relaxed) as usize
        + AHEAD_QSIZE.load(core::sync::atomic::Ordering::Relaxed) as usize > AHEAD_MAX
}

/// Whether fence `id` has retired, without `VIRTIO_GPU`: `id <= floor` or
/// published retired-ahead. The floor only rises, so a hit on it is final and
/// the slot scan is skipped when no fence is ahead. A slot is cleared (and the
/// count lowered) only after the floor covering it was stored, so a miss in
/// the slots followed by the floor re-check never loses a retirement.
pub fn fence_done_lockfree(id: u64) -> bool {
    use core::sync::atomic::Ordering::{Acquire, SeqCst};
    if id == 0 { return true; }
    let tl = ((id >> FENCE_TL_SHIFT) as usize).min(FENCE_TLS - 1);
    let seq = id & FENCE_SEQ_MASK;
    if seq <= TL_FLOOR[tl].load(Acquire) { return true; }
    if AHEAD_COUNT.load(Acquire) != 0 {
        for c in 0..=AHEAD_EXTRA.len() {
            if c == 0 {
                for a in AHEAD_PUB.iter() { if a.load(Acquire) == id { return true; } }
            } else {
                let p = AHEAD_EXTRA[c - 1].load(Acquire);
                if p.is_null() { break; }
                for k in 0..AHEAD_CHUNK {
                    if unsafe { &*p.add(k) }.load(Acquire) == id { return true; }
                }
            }
        }
    }
    core::sync::atomic::fence(SeqCst);
    seq <= TL_FLOOR[tl].load(Acquire)
}

/// Fence watchdog (`VirtioGpuDevice::fence_watchdog`): fenced work pending
/// with no fence answered for this long means the host GPU is hung or lost.
/// Linux's DRM scheduler job timeout is the same 10 s.
const FENCE_HANG_US: u64 = 10_000_000;
/// Once hung, how long a newer fence may stay unanswered before it is written
/// off too (the host may have recovered; give it a moment to say so).
const FENCE_HUNG_US: u64 = 1_000_000;
/// Write-off limit of a stuck timeline while OTHER timelines are still being
/// answered (the host is alive, so this one may be a legitimately long job):
/// a late retirement after the write-off would be a use-after-free, so wait
/// much longer than for the whole-host-silent case. Test knob mode 4 shortens it.
const FENCE_ALIVE_US_DEFAULT: u64 = 60_000_000;
static FENCE_ALIVE_US: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(FENCE_ALIVE_US_DEFAULT);
/// Guilty-context marking: a context one of whose timelines is stuck while the
/// host still answers OTHER timelines is LOST: its ringed submits fail ECANCELED
/// (`ctx_lost`). Its pending fences are NOT signalled: like Linux virtio-gpu, a
/// fence signals only when the host answers (or the device is reset). An early
/// signal would let `vkWaitForFences` succeed (sync_file poll is POLLIN for any
/// signalled fence, error or not) while the host still uses the BO. A LOST
/// timeline takes no new submits, so it adds nothing to the retired-ahead table
/// beyond what is already in flight. Cleared in `ctx_free_id`.
static CTX_LOST: [core::sync::atomic::AtomicBool; CTX_ID_POOL as usize] =
    [const { core::sync::atomic::AtomicBool::new(false) }; CTX_ID_POOL as usize];
/// Contexts marked LOST by the watchdog (stat).
pub static CTXS_LOST_TOTAL: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
/// Mark the context of fence `id` LOST (ringed timelines only); true if newly marked.
/// The WHOLE-HOST-SILENT write-off never calls this: a host-wide stall that
/// recovers (the host Metal/HVF watchdog) must not kill COSMIC/Firefox.
fn ctx_mark_lost(id: u64) -> bool {
    use core::sync::atomic::Ordering::{Relaxed, AcqRel};
    let tl = (id >> FENCE_TL_SHIFT) as usize;
    if tl == 0 || tl >= FENCE_TLS { return false; }
    let was = CTX_LOST[tl / FENCE_RINGS].swap(true, AcqRel);
    if !was { CTXS_LOST_TOTAL.fetch_add(1, Relaxed); }
    !was
}
/// Has the watchdog declared this context lost (ringed submits get ECANCELED)?
pub fn ctx_lost(ctx: u32) -> bool {
    (ctx as usize) < CTX_ID_POOL as usize && CTX_LOST[ctx as usize].load(core::sync::atomic::Ordering::Acquire)
}
static HOST_GPU_HUNG: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);
/// Log quota for newly LOST contexts (separate from the hang-episode count).
static CTX_LOST_LOGS: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
static HOST_HANGS: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
/// Fences retired by the watchdog rather than by the host.
pub static FENCES_WRITTEN_OFF: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
static LAST_FENCE_ANSWER_US: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

/// True while the fence watchdog considers the host GPU hung.
pub fn host_gpu_hung() -> bool {
    HOST_GPU_HUNG.load(core::sync::atomic::Ordering::Relaxed)
}

/// The host answered a fenced command: it is alive.
fn host_fence_answered(id: u64) {
    use core::sync::atomic::Ordering::{Relaxed, Acquire};
    if FENCE_HOLD_SILENT.load(Relaxed) && FENCE_HOLD_UNTIL_US.load(Acquire) != 0 { return; }
    let now = crate::kenv::sched::monotonic_us();
    LAST_FENCE_ANSWER_US.store(now, Relaxed);
    TL_LAST_ANSWER_US[((id >> FENCE_TL_SHIFT) as usize).min(FENCE_TLS - 1)].store(now, Relaxed);
    if HOST_GPU_HUNG.swap(false, Relaxed) {
        crate::kenv::pci::serial_debug("[GPU] host answers fences again; GPU hang state cleared\n");
    }
}

/// Fences of destroyed contexts retired in the accounting because the host
/// never will (the whole-host-silent write-off in `fence_watchdog`). Each one also leaves a
/// control-queue chain parked host-side.
pub static CTX_FENCES_ABANDONED: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
/// Abandoned chains the host answered after all (see `ctx_alloc_id`), and
/// how many are parked host-side right now.
pub static CTX_CHAINS_RECLAIMED: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
pub static CTX_CHAINS_PARKED: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

/// Fences of destroyed contexts left pending (orphaned) until the host
/// answers: total ever, and how many are orphaned right now.
pub static CTX_FENCES_ORPHANED: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
pub static CTX_ORPHANS_NOW: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

/// Context ids `1..CTX_ID_POOL` are recycled (lowest free first, like Linux's
/// ida); above that they are handed out monotonically.
pub const CTX_ID_POOL: u32 = 320;

/// A reap retired at least one fence and the DRM layer has not been told yet.
/// Set under `VIRTIO_GPU` (any context), consumed by `ctrlq_tick`.

// ── Fence completion-path telemetry (lane venusae, design venusasync part A) ──
//
// Read-only counters answering "is completion tick-paced?" and "does the
// single global floor hold an out-of-order fence back?": rendered by
// `fence_stats_text` for /proc/drm/fence_stats.

/// A completion interrupt ran `ctrlq_tick` and lost `VIRTIO_GPU.try_lock`:
/// its completions are left for a task-context reap or the 100 Hz tick.
pub static CTRLQ_ISR_LOCK_LOST: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
/// Task-context reaps (submit backpressure, spin waits, `fence_retired_now`)
/// that retired fences and set `FENCE_EVENT_PENDING`: only the next IRQ or
/// tick pays the DRM layer for them.
static TASK_REAP_EVENTS: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
/// Fences that retired ahead of an older unretired one (head-of-line cases).
static FENCES_RETIRED_AHEAD: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
/// Time of the oldest retirement the fence hook has not paid yet (0 = none).
static FIRST_RETIRE_US: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
/// Fence-hold test knob (`/proc/drm/fence_hold`): while `monotonic_us()` is
/// below this, host fence retirements are parked instead of applied. 0 = off.
/// Hold mode 7: the host also looks silent to the watchdog (answers that arrive
/// during the hold, e.g. the console flush of an unrelated kernel print, do
/// not count as host liveness), so the whole-host-silent path is deterministic.
static FENCE_HOLD_SILENT: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);
static FENCE_HOLD_UNTIL_US: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
/// Auto-release after this long, so a crashed test cannot wedge the desktop.
const FENCE_HOLD_MAX_US: u64 = 2_000_000;
/// Fence ids parked by the hold at most; beyond it retirements apply normally.
const FENCE_HELD_MAX: usize = 64;
/// Test knob mode 3: park only the first retiring fence.
static FENCE_HOLD_ONE: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);
/// Mode 4: the hold window is the first PER-CONTEXT-timeline fence only.
/// Test knob mode 5: the host "never answers" the first ringed fence (its reply is dropped before the reap retires it; the chain stays in flight).
static FENCE_HOLD_DROP: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);
/// Mode 6: like 5, but the swallowed head is stashed; mode 0 replays it through the normal answered path.
static FENCE_HOLD_STASH: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);
static FENCE_HOLD_RING_ONLY: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);
static FENCE_HOLDS: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
static FENCE_HELD_TOTAL: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
static FENCE_HOLD_AUTO_RELEASES: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

/// Latency histogram in microseconds: bucket i counts `< LAT_BOUNDS_US[i]`,
/// the last bucket everything above.
const LAT_BOUNDS_US: [u64; 9] = [50, 100, 250, 500, 1000, 2000, 5000, 10000, 20000];
struct LatHist {
    b: [core::sync::atomic::AtomicU64; 10],
    n: core::sync::atomic::AtomicU64,
    max: core::sync::atomic::AtomicU64,
}
impl LatHist {
    const fn new() -> Self {
        const Z: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
        LatHist { b: [Z; 10], n: Z, max: Z }
    }
    fn record(&self, us: u64) {
        use core::sync::atomic::Ordering::Relaxed;
        let i = LAT_BOUNDS_US.iter().position(|&l| us < l).unwrap_or(9);
        self.b[i].fetch_add(1, Relaxed);
        self.n.fetch_add(1, Relaxed);
        self.max.fetch_max(us, Relaxed);
    }
    /// Upper bound (us) of the bucket holding quantile `permille`/1000; 0 if empty.
    fn quantile_ub(&self, permille: u64) -> u64 {
        use core::sync::atomic::Ordering::Relaxed;
        let n = self.n.load(Relaxed);
        if n == 0 { return 0; }
        let want = (n * permille).div_ceil(1000).max(1);
        let mut acc = 0;
        for i in 0..10 {
            acc += self.b[i].load(Relaxed);
            if acc >= want { return if i < 9 { LAT_BOUNDS_US[i] } else { self.max.load(Relaxed) }; }
        }
        self.max.load(Relaxed)
    }
}
/// Retire (`fence_complete`) to fence-hook-run latency.
static HOOK_LAT: LatHist = LatHist::new();
/// Out-of-order retire to floor-reached latency (head-of-line hold).
static HOL_LAT: LatHist = LatHist::new();

/// A task-context reap retired fences: remember it for the DRM layer.
#[inline]
fn task_reap_event() {
    TASK_REAP_EVENTS.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
    crate::kenv::vgpu_shared().fence_event_pending.store(true, core::sync::atomic::Ordering::Release);
}

/// Fence-hold test knob. `mode` 1: park every retirement (up to 64); 3: park
/// only the first one (so thousands may retire behind it; 20 s limit); 2:
/// release every parked fence but the lowest id, keeping the hold; 7: like 4 and no
/// answer counts as host liveness while it lasts (whole-host-silent write-off); 0: end the hold and
/// apply every parked retirement, re-arming the fence event. Task context.
pub fn fence_hold_set(mode: u32) {
    use core::sync::atomic::Ordering::{Relaxed, Release};
    match mode {
        1 | 3 | 4 | 5 | 6 | 7 => {
            FENCE_HOLDS.fetch_add(1, Relaxed);
            if let Some(g) = VIRTIO_GPU.lock().as_mut() { g.hold_win_n = 0; }
            FENCE_HOLD_ONE.store(mode >= 3, Relaxed);
            FENCE_HOLD_SILENT.store(mode == 7, Relaxed);
            FENCE_HOLD_DROP.store(mode == 5 || mode == 6, Relaxed);
            FENCE_HOLD_STASH.store(mode == 6, Relaxed);
            FENCE_ALIVE_US.store(if mode >= 4 { 10_000_000 } else { FENCE_ALIVE_US_DEFAULT }, Relaxed);
            FENCE_HOLD_RING_ONLY.store(mode >= 4, Relaxed);
            // Modes 4/5 (phase 7f) get a long auto-release so slow TCG cannot expire the hold mid-test.
            let lim = if mode >= 4 { 40_000_000 } else if mode == 3 { 20_000_000 } else { FENCE_HOLD_MAX_US };
            FENCE_HOLD_UNTIL_US.store((crate::kenv::sched::monotonic_us() + lim).max(1), Release);
        }
        2 => {
            if let Some(gpu) = VIRTIO_GPU.lock().as_mut() { gpu.hold_release_newer(); }
            crate::kenv::vgpu_shared().fence_event_pending.store(true, Release);
        }
        _ => {
            FENCE_HOLD_DROP.store(false, Relaxed);
            FENCE_HOLD_STASH.store(false, Relaxed);
            FENCE_HOLD_SILENT.store(false, Relaxed);
            FENCE_HOLD_UNTIL_US.store(0, Release);
            if let Some(gpu) = VIRTIO_GPU.lock().as_mut() { gpu.hold_release(); }
            crate::kenv::vgpu_shared().fence_event_pending.store(true, Release);
        }
    }
}

/// True while the fence-hold knob is active (not yet expired).
pub fn fence_hold_active() -> bool {
    let u = FENCE_HOLD_UNTIL_US.load(core::sync::atomic::Ordering::Acquire);
    u != 0 && crate::kenv::sched::monotonic_us() < u
}

/// Text for /proc/drm/fence_stats.
pub fn fence_stats_text(s: &mut alloc::string::String) {
    use core::fmt::Write;
    use core::sync::atomic::Ordering::Relaxed;
    let _ = writeln!(s, "irqs={} isr_lock_lost={} task_reap_events={} retired_ahead={}",
        CTRLQ_IRQS.load(Relaxed), CTRLQ_ISR_LOCK_LOST.load(Relaxed),
        TASK_REAP_EVENTS.load(Relaxed), FENCES_RETIRED_AHEAD.load(Relaxed));
    let _ = writeln!(s, "unlock_drains={} ahead_n={} ahead_peak={} ahead_growths={} ahead_cap={} ahead_qsize={} submit_refused={} ahead_dropped={}",
        CTRLQ_UNLOCK_DRAINS.load(Relaxed), AHEAD_COUNT.load(Relaxed), AHEAD_PEAK.load(Relaxed), AHEAD_GROWTHS.load(Relaxed),
        AHEAD_CAP.load(Relaxed), AHEAD_QSIZE.load(Relaxed), FENCE_SUBMIT_REFUSED.load(Relaxed), FENCE_AHEAD_DROPPED.load(Relaxed));
    let _ = writeln!(s, "tl_fences={}", TL_FENCES.load(Relaxed));
    let _ = writeln!(s, "ctx_orphans={} ctx_orphaned_total={} chains_reclaimed={}",
        CTX_ORPHANS_NOW.load(Relaxed), CTX_FENCES_ORPHANED.load(Relaxed), CTX_CHAINS_RECLAIMED.load(Relaxed));
    let _ = writeln!(s, "watchdog written_off={} ctx_lost={} hangs={} hung_now={}",
        FENCES_WRITTEN_OFF.load(Relaxed), CTXS_LOST_TOTAL.load(Relaxed), HOST_HANGS.load(Relaxed), host_gpu_hung() as u8);
    let _ = writeln!(s, "hook_lat_us n={} p50<={} p99<={} max={}",
        HOOK_LAT.n.load(Relaxed), HOOK_LAT.quantile_ub(500), HOOK_LAT.quantile_ub(990), HOOK_LAT.max.load(Relaxed));
    let _ = writeln!(s, "hol_us n={} p50<={} p99<={} max={}",
        HOL_LAT.n.load(Relaxed), HOL_LAT.quantile_ub(500), HOL_LAT.quantile_ub(990), HOL_LAT.max.load(Relaxed));
    let _ = write!(s, "hook_hist_us");
    for i in 0..10 { let _ = write!(s, " {}", HOOK_LAT.b[i].load(Relaxed)); }
    let _ = write!(s, "\nhol_hist_us");
    for i in 0..10 { let _ = write!(s, " {}", HOL_LAT.b[i].load(Relaxed)); }
    let _ = writeln!(s, "\nbounds_us {:?} +inf", LAT_BOUNDS_US);
    let _ = writeln!(s, "hold active={} holds={} held_total={} auto_releases={}",
        fence_hold_active() as u8, FENCE_HOLDS.load(Relaxed), FENCE_HELD_TOTAL.load(Relaxed),
        FENCE_HOLD_AUTO_RELEASES.load(Relaxed));
    crate::kenv::drm::v3d_va_stats_text(s);
}

/// Called by `ctrlq_tick` after fences retired: the DRM layer's out-fence and
/// VIRTGPU_WAIT service. Returns false if it could not finish (a try_lock
/// lost) and wants to be called again next tick. Installed by the DRM layer.
static FENCE_EVENT_HOOK: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);

static CTRLQ_CORRUPT_WARNED: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);

/// IDT vector the control queue's MSI-X message carries, allocated from
/// `crate::kenv::irq` when MSI-X is armed (0 = none). It used to be hardwired to
/// 0x41; the allocator's first vector is 0x41 and this is its first user, so
/// in practice it still is. The message (BSP, APIC id 0, fixed, edge) comes
/// from `irq::msi_message`, the same address/data this driver always wrote.
pub static MSIX_VECTOR_CTRLQ: core::sync::atomic::AtomicU8 = core::sync::atomic::AtomicU8::new(0);
/// Set once `enable_msix` succeeded; the interrupt census below is only
/// meaningful then.
pub static CTRLQ_IRQ_ARMED: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);
/// Control-queue interrupts taken.
pub static CTRLQ_IRQS: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

/// The control-queue MSI-X handler, entered from `arch_x86_64::idt` (vector
/// `MSIX_VECTOR_CTRLQ`) after the LAPIC EOI. IRQ context: it is exactly the
/// tick poller's body — try_lock the device, reap, pay the fence notification
/// with try-wakes — and nothing else. No allocation, no blocking lock.
#[no_mangle]
pub extern "C" fn virtio_gpu_msix_isr() {
    CTRLQ_IRQS.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
    if !ctrlq_tick_isr() { CTRLQ_ISR_LOCK_LOST.fetch_add(1, core::sync::atomic::Ordering::Relaxed); kick_waiting_cpus(); }
}

/// `crate::kenv::irq` handler shape around [`virtio_gpu_msix_isr`].
extern "C" fn virtio_gpu_msix_handler(_ctx: usize) -> crate::kenv::irq::IrqReturn {
    virtio_gpu_msix_isr();
    crate::kenv::irq::IrqReturn::Handled
}

/// QEMU virt wires the PCIe host bridge's four INTx lines to SPIs 3..6, i.e.
/// INTIDs 35..38, swizzled per slot: line = (slot + pin) % 4 with INTA = 0
/// (`hw/arm/virt.c` VIRT_PCIE, `pci_swizzle_map_irq_fn`).
#[cfg(target_arch = "aarch64")]
const VIRT_PCIE_INTX_BASE_INTID: u32 = 32 + 3;
/// Deliveries on the armed INTx line that found no GPU condition (`isr == 0`):
/// another function on the same line. Diagnostic only: the storm guard for a
/// line held asserted by nobody lives in `crate::kenv::irq::dispatch_line`, which
/// sees every sharer's verdict (this handler's included).
pub static INTX_SPURIOUS: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
/// INTID the line is armed on, 0 when it is not, for `irq_armed` and the
/// `[DRMSTAT]` line.
static INTX_INTID: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
/// The ISR status byte, published for the handler, which must reach it without
/// the device lock (the lock holder is often the very task it interrupted).
#[cfg(target_arch = "aarch64")]
static INTX_ISR_PTR: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);

/// The INTx handler: a `crate::kenv::irq` line sharer (the PCIe INTx SPIs are
/// shared with virtio-net and virtio-input), entered in hard-IRQ context
/// before EOI. Reading the ISR status byte is what deasserts the level line,
/// so it comes first and unconditionally; then the same body as the MSI-X
/// handler. Bit 0 is a queue interrupt (control or cursor queue — the cursor
/// queue's avail flags ask for none), bit 1 a config change (display-info),
/// which nobody consumes yet but which is still this device's interrupt.
#[cfg(target_arch = "aarch64")]
extern "C" fn virtio_gpu_intx_isr(_ctx: usize) -> crate::kenv::irq::IrqReturn {
    use core::sync::atomic::Ordering::Relaxed;
    let p = INTX_ISR_PTR.load(core::sync::atomic::Ordering::Acquire) as *mut u8;
    if p.is_null() { return crate::kenv::irq::IrqReturn::None; }
    let isr = unsafe { p.mmio_read() };
    if isr == 0 {
        INTX_SPURIOUS.fetch_add(1, Relaxed);
        return crate::kenv::irq::IrqReturn::None;
    }
    if isr & 1 != 0 {
        if CTRLQ_IRQS.fetch_add(1, Relaxed) == 0 {
            crate::kenv::pci::serial_debug("[GPU] INTx: first control-queue completion interrupt\n");
        }
        if !ctrlq_tick_isr() { CTRLQ_ISR_LOCK_LOST.fetch_add(1, core::sync::atomic::Ordering::Relaxed); kick_waiting_cpus(); }
    }
    crate::kenv::irq::IrqReturn::Handled
}

/// True when a completion interrupt is armed on this device (MSI-X on x86_64,
/// INTx on aarch64): a waiter may park the CPU instead of spinning, because
/// the host's answer will wake it.
#[inline]
pub fn irq_armed() -> bool {
    if !CTRLQ_IRQ_ARMED.load(core::sync::atomic::Ordering::Acquire) { return false; }
    // The shared line's storm guard may have masked it: then nothing will
    // wake a parked waiter but the poller, so do not park.
    let id = INTX_INTID.load(core::sync::atomic::Ordering::Relaxed);
    id == 0 || !crate::kenv::irq::line_masked(id)
}

/// Park the CPU until the next interrupt, IRQs masked at entry and exit, and
/// let that interrupt run. On aarch64 `wfi` wakes on a pending interrupt
/// whether or not PSTATE.I masks it, so the sequence is race-free: a
/// completion that lands between the caller's check and the `wfi` is pending
/// and returns immediately. On x86_64 `hlt` needs IF=1 to wake at all; the
/// `sti` shadow delays recognition to the `hlt` itself, which gives the same
/// atomicity. Either way the handler that ran could not take the device lock
/// the caller holds; the caller reaps after this returns.
#[inline]
fn park_until_irq() {
    unsafe {
        #[cfg(target_arch = "aarch64")]
        core::arch::asm!("wfi", options(nomem, nostack));
        #[cfg(target_arch = "x86_64")]
        core::arch::asm!("sti; hlt; cli", options(nomem, nostack));
    }
    crate::kenv::sched::irq_window();
}

/// Register the fence-event service (`fn() -> bool`). One hook; the last
/// registration wins.
pub fn set_fence_event_hook(f: fn() -> bool) {
    FENCE_EVENT_HOOK.store(f as usize, core::sync::atomic::Ordering::Release);
}

/// Tick-hook entry: reap the control queue if the device is free, then pay any
/// pending fence notification. Never blocks — `try_lock` on the device and
/// no allocation or free inside — so it is safe from the 100 Hz tick on any CPU.
/// Called from `drm_device_interface::drm_tick`. Returns false when the device
/// lock was busy and nothing could be reaped: the completion interrupt then
/// kicks every waiting CPU so each reaps for itself (`kick_waiting_cpus`).
/// Completion-ISR entry: announce "a reap is owed" before the try_lock, so a
/// holder releasing after our failed try_lock finishes the job (`GpuGuard::drop`).
pub fn ctrlq_tick_isr() -> bool {
    use core::sync::atomic::{fence, Ordering::SeqCst};
    CTRLQ_IRQ_DEFERRED.swap(true, SeqCst);
    // Store-buffer pairing with `GpuGuard::drop` (lock release, then flag read):
    // either the releaser sees the flag or our try_lock sees the lock free.
    fence(SeqCst);
    ctrlq_tick()
}

/// One non-blocking reap attempt. The guard is released with draining off, so
/// the caller's loop (not drop recursion) pays what arrived meanwhile.
fn ctrlq_tick_once() -> bool {
    use core::sync::atomic::Ordering::Release;
    let mut reaped = false;
    if let Some(mut g) = VIRTIO_GPU.try_lock() {
        g.nodrain = true;
        reaped = true;
        CTRLQ_IRQ_DEFERRED.store(false, core::sync::atomic::Ordering::SeqCst);
        if let Some(gpu) = g.as_mut() {
            if gpu.ctrlq_reap(false) { crate::kenv::vgpu_shared().fence_event_pending.store(true, Release); }
            if gpu.hold_poll(crate::kenv::sched::monotonic_us()) { crate::kenv::vgpu_shared().fence_event_pending.store(true, Release); }
            if gpu.fence_watchdog(crate::kenv::sched::monotonic_us()) > 0 {
                crate::kenv::vgpu_shared().fence_event_pending.store(true, Release);
            }
        }
    }
    core::sync::atomic::fence(core::sync::atomic::Ordering::SeqCst);
    fence_event_run();
    reaped
}

/// After the lock was released: pay a deferred completion interrupt or a
/// pending fence event. A failed try_lock leaves the flag SET, so whoever holds
/// the lock drains it on its own release. Loops (no recursion) while IRQs keep
/// landing inside the reaps.
fn ctrlq_drain() {
    use core::sync::atomic::Ordering::{Relaxed, SeqCst};
    loop {
        if CTRLQ_IRQ_DEFERRED.load(SeqCst) {
            CTRLQ_UNLOCK_DRAINS.fetch_add(1, Relaxed);
            if !ctrlq_tick_once() { return; }
        } else {
            if crate::kenv::vgpu_shared().fence_event_pending.load(Relaxed) {
                CTRLQ_UNLOCK_DRAINS.fetch_add(1, Relaxed);
                fence_event_run();
            }
            return;
        }
    }
}

pub fn ctrlq_tick() -> bool {
    let reaped = ctrlq_tick_once();
    ctrlq_drain();
    reaped
}

/// Pay a pending fence notification (the DRM layer's hook). No device lock.
fn fence_event_run() {
    use core::sync::atomic::Ordering::{AcqRel, Acquire, Release};
    if crate::kenv::vgpu_shared().fence_event_pending.swap(false, AcqRel) {
        let p = FENCE_EVENT_HOOK.load(Acquire);
        if p != 0 {
            // SAFETY: only ever written by `set_fence_event_hook` from a `fn() -> bool`.
            let f: fn() -> bool = unsafe { core::mem::transmute::<usize, fn() -> bool>(p) };
            let t0 = FIRST_RETIRE_US.load(core::sync::atomic::Ordering::Relaxed);
            let t1 = crate::kenv::sched::monotonic_us();
            if !f() { crate::kenv::vgpu_shared().fence_event_pending.store(true, Release); }
            else if t0 != 0 && FIRST_RETIRE_US.compare_exchange(t0, 0, core::sync::atomic::Ordering::Relaxed, core::sync::atomic::Ordering::Relaxed).is_ok() {
                HOOK_LAT.record(t1.saturating_sub(t0));
            }
        }
    }
}


/// Release the preempt-disable taken for a spin window on EVERY exit from
/// the wait — timeout, panic unwind, or any future `?`. Leaking the count
/// would wedge preemption on this CPU for good.
///
/// Why a window at all: syscalls run with IRQs masked, so a spin here would
/// otherwise park the vCPU at IF=0 for the whole host round trip and stop
/// the tick — poll deadlines unmet, `nanosleep` overslept, the audio pump
/// starved, no page-flip deliveries. `irq_window()` lets the tick in. But
/// the tick's `preempt_check` would then `yield_now()` while the caller
/// still holds `VIRTIO_GPU` (and often the DRM device mutex above it); the
/// next task to touch the GPU spins at IF=0 forever on that mutex and the
/// holder never runs again — a deterministic hang on one vCPU. So the
/// window runs with preemption disabled: tick yes, switch no. The count is
/// released without a resched (`PREEMPT_NEEDED` stays set, so the switch
/// happens at the next `preempt_check`, where no GPU lock is held).
///
/// Gated on IRQs being masked at entry: the boot console reaches this code
/// before `timer::init`, with interrupts *enabled*, and `irq_window()` ends
/// by masking — running it there would hand back a CPU with them off.
struct SpinWindow { open: bool }
impl SpinWindow {
    fn new() -> Self {
        let open = crate::kenv::sched::irqs_masked() && crate::kenv::sched::current_pid() != 0;
        if open { crate::kenv::sched::preempt_disable(); }
        SpinWindow { open }
    }
    /// One iteration in 256, not every one: `sti; pause; cli` forces a TCG
    /// exit and costs two to three orders of magnitude more than a bare
    /// `spin_loop`, and the bail-out below is an iteration count.
    #[inline]
    fn pulse(&self, iter: u64) {
        if self.open && iter & 0xFF == 0 { crate::kenv::sched::irq_window(); }
    }
}
impl Drop for SpinWindow {
    fn drop(&mut self) {
        if self.open { crate::kenv::sched::preempt_enable_no_resched(); }
    }
}

/// Synchronous control-queue waits: a reply-needing command (`submit`, the
/// ~0.5 % of traffic that is not `submit_async`) or a full ring
/// (`ensure_ctrlq_room`).
///
/// Where the wait runs. A command submitted through a `GpuLocked` handle
/// (`lock_gpu`, every DRM-ioctl path) is enqueued under `VIRTIO_GPU`, then the
/// lock is RELEASED for the wait (`wait_sync_unlocked`) and retaken to collect
/// the reply. Completion is published per chain (`SYNC_DONE`) by whichever reap
/// retires it — the completion interrupt, the tick, another submitter, or the
/// waiter itself — so a slow host round trip no longer serializes every other
/// GPU user behind it. Only the init/console paths, which hold a bare
/// `&mut VirtioGpuDevice`, and ring-full waits still wait under the lock.
///
/// How it waits. When a completion interrupt is armed, after
/// `CTRLQ_SPIN_BEFORE_PARK_US` of spinning each step parks the CPU in
/// `wfi`/`hlt` until an interrupt and re-checks on return. Without an
/// interrupt the wake would be the tick, up to 10 ms away, so the unarmed case
/// keeps the spin. Bounded in ticks rather than iterations because each parked
/// step is at least one interrupt long.
///
/// `CTRLQ_PARKED` counts waits that actually parked the CPU at least once
/// (before 2026-09-24 it counted waits that were merely allowed to).
pub static CTRLQ_PARKED: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
const CTRLQ_PARK_TIMEOUT_TICKS: u64 = 200; // 2 s at 100 Hz: the device is wedged
const NO_PARKED_CPU: usize = usize::MAX;
/// IPIs sent to wake a parked waiter on another CPU.
pub static CTRLQ_PARK_KICKS: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
/// Synchronous waits that ran with `VIRTIO_GPU` released.
pub static CTRLQ_UNLOCKED_WAITS: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
/// Parked unlocked waits that woke to find the host's answer sitting in the
/// used ring, unreaped, and had to reap it themselves: nobody who took the
/// interrupt had reaped it for them. `ctrlq_lost_wake` is the subset whose
/// park spanned a tick, i.e. that were most likely woken by their own tick
/// rather than by the completion — the lost-wake signature.
pub static CTRLQ_PARK_STRANDED: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
pub static CTRLQ_LOST_WAKES: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

/// Upper bound on the control queue (`setup_queue` caps it at 256 entries).
const CTRLQ_MAX: usize = 256;
/// Per-chain completion flag for synchronous commands, indexed by head
/// descriptor. Cleared at enqueue, set by the reap that retires the chain; the
/// waiter polls it without the device lock.
static SYNC_DONE: [core::sync::atomic::AtomicBool; CTRLQ_MAX] =
    [const { core::sync::atomic::AtomicBool::new(false) }; CTRLQ_MAX];
/// The CPU parked on each synchronous chain, `NO_PARKED_CPU` when none: the
/// reap that marks the chain done IPIs it. Set before the waiter's last
/// `SYNC_DONE` check and read after the reaper's store (both SeqCst), so one
/// of the two always sees the other and the wake cannot be lost.
static SYNC_WAITER: [core::sync::atomic::AtomicUsize; CTRLQ_MAX] =
    [const { core::sync::atomic::AtomicUsize::new(NO_PARKED_CPU) }; CTRLQ_MAX];
/// CPUs (bit = CPU id) with a waiter allowed to park. The completion interrupt
/// is routed to one CPU (MSI-X destination APIC 0; the GIC's routing on
/// aarch64); when its handler cannot take `VIRTIO_GPU` it cannot reap, so it
/// kicks every CPU here and each re-checks — reaping itself when it can —
/// instead of sleeping to its own tick. One waiter per CPU: a wait runs with
/// preemption disabled.
static SYNC_WAITING_CPUS: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
/// `DRM_STATS` only: when each synchronous chain was reaped and on which CPU,
/// for the slow-wait line (`[CTRLQ-SLOW]`).
static SYNC_DONE_US: [core::sync::atomic::AtomicU64; CTRLQ_MAX] =
    [const { core::sync::atomic::AtomicU64::new(0) }; CTRLQ_MAX];
static SYNC_DONE_CPU: [core::sync::atomic::AtomicUsize; CTRLQ_MAX] =
    [const { core::sync::atomic::AtomicUsize::new(0) }; CTRLQ_MAX];

/// Address of the control queue's used-ring `idx` and the reaper's mirror of
/// `last_used_idx`: a lock-free "has the host answered something nobody has
/// reaped yet".
static CTRLQ_USED_IDX_PTR: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);
static CTRLQ_LAST_USED: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);

#[inline]
fn ctrlq_unreaped() -> bool {
    use core::sync::atomic::Ordering::{Acquire, SeqCst};
    let p = CTRLQ_USED_IDX_PTR.load(Acquire) as *const u16;
    if p.is_null() { return false; }
    core::sync::atomic::fence(SeqCst);
    let idx = unsafe { p.mmio_read() };
    idx != CTRLQ_LAST_USED.load(Acquire) as u16
}

/// From the completion handler, when it could not take the device lock: wake
/// every CPU with a parked waiter so it re-checks for itself.
#[inline]
fn kick_waiting_cpus() {
    let me = unsafe { crate::kenv::sched::cpu_id() };
    let mut m = SYNC_WAITING_CPUS.load(core::sync::atomic::Ordering::SeqCst);
    if me < 64 { m &= !(1u64 << me); }
    while m != 0 {
        let c = m.trailing_zeros() as usize;
        m &= m - 1;
        CTRLQ_PARK_KICKS.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
        crate::kenv::ipi::kick_cpu(c);
    }
}

/// From a reap that just retired synchronous chain `head`: publish it and wake
/// its waiter if that is parked on another CPU.
#[inline]
fn sync_chain_done(head: usize) {
    use core::sync::atomic::Ordering::SeqCst;
    if head >= CTRLQ_MAX { return; }
    if crate::kenv::drm::DRM_STATS {
        SYNC_DONE_US[head].store(crate::kenv::sched::monotonic_us(), core::sync::atomic::Ordering::Relaxed);
        SYNC_DONE_CPU[head].store(unsafe { crate::kenv::sched::cpu_id() }, core::sync::atomic::Ordering::Relaxed);
    }
    SYNC_DONE[head].store(true, SeqCst);
    let c = SYNC_WAITER[head].load(SeqCst);
    if c != NO_PARKED_CPU && c != unsafe { crate::kenv::sched::cpu_id() } {
        CTRLQ_PARK_KICKS.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
        crate::kenv::ipi::kick_cpu(c);
    }
}

/// How long a wait spins before it parks, in microseconds. Most
/// reply-needing commands come back well inside this (x86_64/KVM Zink
/// session start: mean 55 us spinning), and a spun wait sees the reply the
/// moment it lands. Parking from the first step measured mean 55 -> 330-370 us
/// per reply-needing command and max 2.5 -> 8.8-9.5 ms against spinning
/// (x86_64/KVM, Zink session start, ~130 commands, lock held across the wait);
/// spinning 200 us first: 50-64 us, 2.8 ms. Parking is kept for the slow tail,
/// where an idle vCPU is worth a wake-up's latency. Adjustable through
/// LeandrOS ioctl 0x1009 so drmsmoke can force the parked path.
static CTRLQ_SPIN_BEFORE_PARK_US: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(200);
const CTRLQ_SPIN_BEFORE_PARK_MAX_US: u64 = 100_000;

/// Set the spin-before-park interval (clamped to 100 ms); returns the old one.
pub fn set_park_spin_us(us: u64) -> u64 {
    CTRLQ_SPIN_BEFORE_PARK_US.swap(us.min(CTRLQ_SPIN_BEFORE_PARK_MAX_US), core::sync::atomic::Ordering::Relaxed)
}

/// Wait-time histogram of synchronous control-queue waits (`DRM_STATS`
/// only): < 50 us, < 200 us, < 1 ms, < 5 ms, >= 5 ms.
pub static CTRLQ_WAIT_HIST: [core::sync::atomic::AtomicU64; 5] = [
    core::sync::atomic::AtomicU64::new(0), core::sync::atomic::AtomicU64::new(0),
    core::sync::atomic::AtomicU64::new(0), core::sync::atomic::AtomicU64::new(0),
    core::sync::atomic::AtomicU64::new(0),
];

struct CtrlqWait {
    park: bool,
    deadline: u64,
    t0: u64,
    spin_us: u64,
    /// Head of the synchronous chain waited on; `usize::MAX` for a room wait.
    head: usize,
    cpu: usize,
    parking: core::cell::Cell<bool>,
    /// Parks taken (`DRM_STATS` diagnostics).
    parks: core::cell::Cell<u32>,
    /// The last step parked; the tick count when it began.
    parked_at: core::cell::Cell<Option<u64>>,
}
impl CtrlqWait {
    fn new(window: &SpinWindow, head: Option<u16>) -> Self {
        use core::sync::atomic::Ordering::SeqCst;
        let cpu = unsafe { crate::kenv::sched::cpu_id() };
        let park = window.open && irq_armed() && cpu < 64;
        let head = head.map(|h| h as usize).filter(|&h| h < CTRLQ_MAX).unwrap_or(usize::MAX);
        if park {
            if head != usize::MAX { SYNC_WAITER[head].store(cpu, SeqCst); }
            SYNC_WAITING_CPUS.fetch_or(1u64 << cpu, SeqCst);
        }
        CtrlqWait {
            park,
            deadline: crate::kenv::sched::ticks().wrapping_add(CTRLQ_PARK_TIMEOUT_TICKS),
            t0: crate::kenv::sched::monotonic_us(),
            spin_us: CTRLQ_SPIN_BEFORE_PARK_US.load(core::sync::atomic::Ordering::Relaxed),
            head,
            cpu,
            parking: core::cell::Cell::new(false),
            parks: core::cell::Cell::new(0),
            parked_at: core::cell::Cell::new(None),
        }
    }
    /// One wait step; false when the parked wait has run out of time.
    #[inline]
    fn step(&self, window: &SpinWindow, iter: u64) -> bool {
        self.parked_at.set(None);
        if (iter & 0x3FF == 0 || self.park)
            && crate::kenv::sched::monotonic_us().wrapping_sub(self.t0) >= CTRLQ_WAIT_MAX_US
        {
            return false;
        }
        if self.park && (self.parking.get()
            || crate::kenv::sched::monotonic_us().wrapping_sub(self.t0) >= self.spin_us)
        {
            if !self.parking.replace(true) {
                CTRLQ_PARKED.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
            }
            // Never sleep over an answer already in the used ring: whoever
            // took its interrupt may have been unable to reap it, and nobody
            // else is coming. Spin until it is reaped instead.
            if ctrlq_unreaped() {
                window.pulse(0);
                core::hint::spin_loop();
            } else {
                let t = crate::kenv::sched::ticks();
                park_until_irq();
                self.parks.set(self.parks.get().wrapping_add(1));
                self.parked_at.set(Some(t));
            }
            (crate::kenv::sched::ticks().wrapping_sub(self.deadline) as i64) < 0
        } else {
            window.pulse(iter);
            core::hint::spin_loop();
            true
        }
    }
}
impl Drop for CtrlqWait {
    fn drop(&mut self) {
        use core::sync::atomic::Ordering::SeqCst;
        if self.park {
            if self.head != usize::MAX { SYNC_WAITER[self.head].store(NO_PARKED_CPU, SeqCst); }
            SYNC_WAITING_CPUS.fetch_and(!(1u64 << self.cpu), SeqCst);
        }
        if crate::kenv::drm::DRM_STATS {
            let dt = crate::kenv::sched::monotonic_us().wrapping_sub(self.t0);
            let b = if dt < 50 { 0 } else if dt < 200 { 1 } else if dt < 1000 { 2 } else if dt < 5000 { 3 } else { 4 };
            CTRLQ_WAIT_HIST[b].fetch_add(1, core::sync::atomic::Ordering::Relaxed);
        }
    }
}

/// Wait for synchronous chain `head` with `VIRTIO_GPU` released; true once it
/// completed. The caller enqueued it under the lock and retakes the lock to
/// collect the reply (`GpuLocked::submit`).
fn wait_sync_unlocked(head: u16, hdr_type: u32) -> bool {
    let stat = crate::kenv::drm::DRM_STATS;
    let (irq0, kick0, tick0) = if stat {
        (CTRLQ_IRQS.load(core::sync::atomic::Ordering::Relaxed),
         CTRLQ_PARK_KICKS.load(core::sync::atomic::Ordering::Relaxed), crate::kenv::sched::ticks())
    } else { (0, 0, 0) };
    let mut self_reaped = false;
    let mut parks = 0u32;
    let t0 = crate::kenv::sched::monotonic_us();
    let done = wait_sync_unlocked_inner(head, &mut self_reaped, &mut parks);
    if stat {
        let now = crate::kenv::sched::monotonic_us();
        let dt = now.wrapping_sub(t0);
        if dt >= 1000 {
            use core::sync::atomic::Ordering::Relaxed;
            let h = head as usize;
            crate::kenv::mm::gap2::s("[CTRLQ-SLOW] cmd="); crate::kenv::mm::gap2::h(hdr_type as usize);
            crate::kenv::mm::gap2::kv(" dt_us=", dt as usize);
            crate::kenv::mm::gap2::kv(" done=", done as usize);
            crate::kenv::mm::gap2::kv(" parks=", parks as usize);
            crate::kenv::mm::gap2::kv(" ticks=", crate::kenv::sched::ticks().wrapping_sub(tick0) as usize);
            crate::kenv::mm::gap2::kv(" irqs=", CTRLQ_IRQS.load(Relaxed).wrapping_sub(irq0) as usize);
            crate::kenv::mm::gap2::kv(" kicks=", CTRLQ_PARK_KICKS.load(Relaxed).wrapping_sub(kick0) as usize);
            crate::kenv::mm::gap2::kv(" self_reap=", self_reaped as usize);
            crate::kenv::mm::gap2::kv(" reap_to_seen_us=", now.wrapping_sub(SYNC_DONE_US[h].load(Relaxed)) as usize);
            crate::kenv::mm::gap2::kv(" cpu=", unsafe { crate::kenv::sched::cpu_id() });
            crate::kenv::mm::gap2::kv(" reaper_cpu=", SYNC_DONE_CPU[h].load(Relaxed));
            crate::kenv::mm::gap2::nl();
        }
    }
    done
}

fn wait_sync_unlocked_inner(head: u16, self_reaped: &mut bool, parks: &mut u32) -> bool {
    use core::sync::atomic::Ordering::{Relaxed, SeqCst};
    let h = head as usize;
    if h >= CTRLQ_MAX { return false; }
    let window = SpinWindow::new();
    let wait = CtrlqWait::new(&window, Some(head));
    let mut iter = 0u64;
    let done = loop {
        if SYNC_DONE[h].load(SeqCst) { break true; }
        if ctrlq_unreaped() && (iter & 0xF == 0 || wait.parked_at.get().is_some()) {
            let woke_at = wait.parked_at.get();
            if let Some(mut g) = VIRTIO_GPU.try_lock() {
                if let Some(gpu) = g.as_mut() {
                    if gpu.ctrlq_reap(true) { task_reap_event(); }
                }
                drop(g);
                if SYNC_DONE[h].load(SeqCst) {
                    *self_reaped = true;
                    if let Some(t) = woke_at {
                        CTRLQ_PARK_STRANDED.fetch_add(1, Relaxed);
                        if crate::kenv::sched::ticks() != t { CTRLQ_LOST_WAKES.fetch_add(1, Relaxed); }
                    }
                    break true;
                }
            }
        }
        if iter >= CTRLQ_WAIT_ITERS || !wait.step(&window, iter) { break false; }
        iter += 1;
    };
    *parks = wait.parks.get();
    done
}


impl VirtioGpuDevice {
    pub fn new() -> Option<Self> {
        let dev = find_device(VIRTIO_PCI_VENDOR, VIRTIO_PCI_DEVICE_GPU)?;
        crate::kenv::pci::rdebug("[GPU] Found VirtIO GPU device\n");

        // Enable PCI Memory Space (bit 1) and Bus Master (bit 2) in the command
        // register.  Without these the device decodes no MMIO BAR accesses and
        // performs no virtqueue DMA, so every command times out.  UEFI firmware
        // normally sets them, but on direct (-kernel) boot there is no firmware,
        // so the driver must enable them itself.
        unsafe {
            let cmd = pci_read_config_16(dev.bus, dev.dev, dev.func, 0x04);
            pci_write_config_16(dev.bus, dev.dev, dev.func, 0x04, cmd | 0x0006);
        }

        let mut common_cfg = core::ptr::null_mut();
        let mut notify_cfg = core::ptr::null_mut();
        let mut notify_off_multiplier = 0;
        let mut device_cfg = core::ptr::null_mut();
        let mut isr_cfg: *mut u8 = core::ptr::null_mut();
        let mut shmem: Option<SharedMemRegion> = None;
        let mut msix: Option<(u8, *mut u32)> = None;

        unsafe {
            let mut cap_ptr = pci_read_config_8(dev.bus, dev.dev, dev.func, 0x34);
            while cap_ptr != 0 {
                let cap_id = pci_read_config_8(dev.bus, dev.dev, dev.func, cap_ptr);
                if cap_id == 0x11 && cfg!(target_arch = "x86_64") {
                    // MSI-X capability: Message Control @2 (table size - 1 in
                    // the low 11 bits), Table Offset/BIR @4 (BIR in bits 0..2).
                    // Map the vector table so `enable_msix` can program entry 0
                    // for the control queue. Delivery is a LAPIC message, so no
                    // IOAPIC routing or INTx pin swizzle is involved.
                    let ctrl = pci_read_config_16(dev.bus, dev.dev, dev.func, cap_ptr + 2);
                    let entries = (ctrl & 0x7FF) as usize + 1;
                    let tbl = pci_read_config_32(dev.bus, dev.dev, dev.func, cap_ptr + 4);
                    let bir = (tbl & 7) as usize;
                    let toff = (tbl & !7) as usize;
                    if bir < 6 && dev.bars[bir] & 1 == 0 {
                        let raw = dev.bars[bir];
                        let base: u64 = if (raw >> 1) & 3 == 2 && bir + 1 < 6 {
                            ((raw & !0xF) as u64) | ((dev.bars[bir + 1] as u64) << 32)
                        } else {
                            (raw & !0xF) as u64
                        };
                        if base != 0 {
                            let virt = crate::kenv::mm::paging::map_kernel_device(
                                base as usize + toff,
                                entries * 16,
                                crate::kenv::mm::paging::PageFlags::PRESENT | crate::kenv::mm::paging::PageFlags::WRITABLE | crate::kenv::mm::paging::PageFlags::MMIO,
                            ).unwrap_or_else(|| crate::kenv::mm::phys_to_virt(base as usize + toff));
                            crate::kenv::pci::serial_debug("[GPU] MSI-X table: entries=");
                            crate::kenv::pci::serial_debug_hex(entries as u32);
                            crate::kenv::pci::serial_debug(" bar=");
                            crate::kenv::pci::serial_debug_hex(bir as u32);
                            crate::kenv::pci::serial_debug(" off=");
                            crate::kenv::pci::serial_debug_hex(toff as u32);
                            crate::kenv::pci::serial_debug("\n");
                            msix = Some((cap_ptr, virt as *mut u32));
                        }
                    }
                }
                if cap_id == 0x09 { // VIRTIO_PCI_CAP_VENDOR_CFG
                    let cfg_type = pci_read_config_8(dev.bus, dev.dev, dev.func, cap_ptr + 3);
                    let bar_idx = pci_read_config_8(dev.bus, dev.dev, dev.func, cap_ptr + 4);
                    let offset = pci_read_config_32(dev.bus, dev.dev, dev.func, cap_ptr + 8);
                    let length = pci_read_config_32(dev.bus, dev.dev, dev.func, cap_ptr + 12);
                    
                    if (bar_idx as usize) < 6 {
                        let raw_bar = dev.bars[bar_idx as usize];
                        if raw_bar & 1 == 0 {
                            let bar64: u64 = if (raw_bar >> 1) & 3 == 2 && (bar_idx as usize) + 1 < 6 {
                                let lo = (raw_bar & !0xF) as u64;
                                let hi = dev.bars[bar_idx as usize + 1] as u64;
                                lo | (hi << 32)
                            } else {
                                (raw_bar & !0xF) as u64
                            };

                            if bar64 != 0 && cfg_type == VIRTIO_PCI_CAP_SHARED_MEMORY_CFG {
                                // Host-visible blob window.  Record it only —
                                // mapping it here would try to build page tables
                                // for the whole `hostmem=` region (gigabytes).
                                let shmid = pci_read_config_8(dev.bus, dev.dev, dev.func, cap_ptr + 5);
                                let off_hi = pci_read_config_32(dev.bus, dev.dev, dev.func, cap_ptr + 16);
                                let len_hi = pci_read_config_32(dev.bus, dev.dev, dev.func, cap_ptr + 20);
                                let off64 = (offset as u64) | ((off_hi as u64) << 32);
                                let len64 = (length as u64) | ((len_hi as u64) << 32);
                                crate::kenv::pci::serial_debug("[GPU] SHARED_MEMORY_CFG shmid=");
                                crate::kenv::pci::serial_debug_hex(shmid as u32);
                                crate::kenv::pci::serial_debug(" phys=");
                                crate::kenv::pci::serial_debug_hex(((bar64 + off64) >> 32) as u32);
                                crate::kenv::pci::serial_debug_hex((bar64 + off64) as u32);
                                crate::kenv::pci::serial_debug(" len=");
                                crate::kenv::pci::serial_debug_hex((len64 >> 32) as u32);
                                crate::kenv::pci::serial_debug_hex(len64 as u32);
                                crate::kenv::pci::serial_debug("\n");
                                // virtio_gpu.h: SHM_ID_UNDEFINED = 0,
                                // SHM_ID_HOST_VISIBLE = 1.  Prefer the
                                // host-visible region; accept the first seen
                                // otherwise.
                                if shmem.is_none() || shmid == VIRTIO_GPU_SHM_ID_HOST_VISIBLE {
                                    shmem = Some(SharedMemRegion {
                                        id: shmid,
                                        phys: bar64 + off64,
                                        len: len64,
                                    });
                                }
                            } else if bar64 != 0 {
                                crate::kenv::pci::rdebug("[GPU] Mapping BAR ");
                                crate::kenv::pci::rdebug_hex(bar_idx as u32);
                                crate::kenv::pci::rdebug(" at ");
                                crate::kenv::pci::rdebug_hex((bar64 >> 32) as u32);
                                crate::kenv::pci::rdebug_hex(bar64 as u32);
                                crate::kenv::pci::rdebug("\n");

                                let virt = crate::kenv::mm::paging::map_kernel_device(
                                    bar64 as usize + offset as usize,
                                    length as usize,
                                    crate::kenv::mm::paging::PageFlags::PRESENT | crate::kenv::mm::paging::PageFlags::WRITABLE | crate::kenv::mm::paging::PageFlags::MMIO,
                                ).unwrap_or_else(|| crate::kenv::mm::phys_to_virt(bar64 as usize + offset as usize));
                                    
                                match cfg_type {
                                    VIRTIO_PCI_CAP_COMMON_CFG => {
                                        crate::kenv::pci::rdebug("[GPU] Found COMMON_CFG\n");
                                        common_cfg = virt as *mut VirtioPciCommonCfg;
                                    },
                                    VIRTIO_PCI_CAP_NOTIFY_CFG => {
                                        crate::kenv::pci::rdebug("[GPU] Found NOTIFY_CFG\n");
                                        notify_off_multiplier = pci_read_config_32(dev.bus, dev.dev, dev.func, cap_ptr + 16);
                                        notify_cfg = virt as *mut u32;
                                    },
                                    VIRTIO_PCI_CAP_ISR_CFG => isr_cfg = virt as *mut u8,
                                    VIRTIO_PCI_CAP_DEVICE_CFG => {
                                        crate::kenv::pci::rdebug("[GPU] Found DEVICE_CFG\n");
                                        device_cfg = virt as *mut u8;
                                    },
                                    _ => {}
                                }
                            }
                        }
                    }
                }
                cap_ptr = pci_read_config_8(dev.bus, dev.dev, dev.func, cap_ptr + 1);
            }
        }

        if common_cfg.is_null() || notify_cfg.is_null() || device_cfg.is_null() {
            crate::kenv::pci::rdebug("[GPU] Missing required VirtIO capabilities\n");
            return None;
        }

        let mut gpu = Self {
            _pci_dev: dev,
            common_cfg,
            notify_cfg,
            notify_off_multiplier,
            _device_cfg: device_cfg,
            features: 0,
            features_hi: 0,
            shmem,
            msix,
            isr_cfg,
            intx: None,
            next_fence_id: 1,
            fence_floor: 0,
            hold_win: [0; 16],
            hold_win_n: 0,
            hold_stash: usize::MAX,
            fences_ahead: Vec::new(),
            fences_ahead_t: Vec::new(),
            held: [0; FENCE_HELD_MAX],
            held_t: [0; FENCE_HELD_MAX],
            ahead_n: 0,
            held_n: 0,
            inflight: Vec::new(),
            deferred_free: Vec::new(),
            ctx_ids_used: { let mut a = [0u64; (CTX_ID_POOL / 64) as usize]; a[0] = 1; a }, // id 0 is never handed out
            ctx_ids_parked: [0; (CTX_ID_POOL / 64) as usize],
            next_3d_resource_id: 16,
            current_resource_id: 0,
            scanout_w: 1280,
            scanout_h: 800,
            queues: [None, None],
            cursor_phys: 0,
            cursor_virt: 0,
            cursor_ready: false,
            cursor_pos: (0, 0),
            cursor_visible: false,
            cursor_hot: (0, 0),
            asleep: None,
            replay: Replay::new(),
            replay_mode: if cfg!(target_arch = "x86_64") { ReplayMode::Undecided } else { ReplayMode::Off },
            ctx_ids_gone: [0; (CTX_ID_POOL / 64) as usize],
        };

        gpu.init_device();
        
        Some(gpu)
    }

    fn init_device(&mut self) {
        unsafe {
            let cfg = self.common_cfg;
            let status = core::ptr::addr_of_mut!((*cfg).device_status);
            // 1. Reset device
            status.mmio_write(0);
            // 2. Set ACKNOWLEDGE status bit
            status.mmio_write(status.mmio_read() | VIRTIO_STATUS_ACKNOWLEDGE);
            // 3. Set DRIVER status bit
            status.mmio_write(status.mmio_read() | VIRTIO_STATUS_DRIVER);

            // 4. Negotiate features.
            //
            // Feature bits 0..=31 live in feature-select word 0 and bits 32..=63
            // in word 1.  The transport bit VIRTIO_F_VERSION_1 is bit 32, so a
            // driver that only ever touches word 0 — as this one used to, writing
            // a flat `driver_feature = 0` — never acks VERSION_1 and never gets
            // VIRGL / RESOURCE_BLOB / CONTEXT_INIT either.  Nothing about that
            // failure is visible: the 2D console keeps working and every 3D
            // command is quietly dropped by the host.
            let fsel = core::ptr::addr_of_mut!((*cfg).device_feature_select);
            let fval = core::ptr::addr_of!((*cfg).device_feature);
            fsel.mmio_write(0);
            let dev_lo = fval.mmio_read();
            fsel.mmio_write(1);
            let dev_hi = fval.mmio_read();

            crate::kenv::pci::serial_debug("[GPU] device features hi=");
            crate::kenv::pci::serial_debug_hex(dev_hi);
            crate::kenv::pci::serial_debug(" lo=");
            crate::kenv::pci::serial_debug_hex(dev_lo);
            crate::kenv::pci::serial_debug("\n");

            // Everything this driver can drive.  Bits the host does not offer are
            // dropped from the ack — acking an unoffered bit makes the device
            // refuse FEATURES_OK outright — but each omission is reported.
            let want_lo: u32 = (1 << VIRTIO_GPU_F_VIRGL)
                | (1 << VIRTIO_GPU_F_EDID)
                | (1 << VIRTIO_GPU_F_RESOURCE_UUID)
                | (1 << VIRTIO_GPU_F_RESOURCE_BLOB)
                | (1 << VIRTIO_GPU_F_CONTEXT_INIT);
            let want_hi: u32 = 1 << (VIRTIO_F_VERSION_1 - 32);

            let ack_lo = dev_lo & want_lo;
            let ack_hi = dev_hi & want_hi;

            // Report every Venus prerequisite the host withheld.  The driver
            // stays up (the 2D console must keep working on plain `virtio-gpu-pci`,
            // which offers none of these), but `venus_available()` goes false and
            // every 3D entry point below refuses with a diagnostic instead of
            // issuing commands the host will silently drop.
            let checks: [(u32, &str); 3] = [
                (VIRTIO_GPU_F_VIRGL, "VIRGL"),
                (VIRTIO_GPU_F_RESOURCE_BLOB, "RESOURCE_BLOB"),
                (VIRTIO_GPU_F_CONTEXT_INIT, "CONTEXT_INIT"),
            ];
            VIRGL_NEGOTIATED.store(dev_lo & (1 << VIRTIO_GPU_F_VIRGL) != 0,
                                   core::sync::atomic::Ordering::Relaxed);
            for &(bit, name) in checks.iter() {
                if dev_lo & (1 << bit) == 0 {
                    crate::kenv::pci::serial_debug("[GPU] *** host does NOT offer VIRTIO_GPU_F_");
                    crate::kenv::pci::serial_debug(name);
                    crate::kenv::pci::serial_debug(" -- 3D/Venus unavailable ***\n");
                }
            }
            if ack_hi & (1 << (VIRTIO_F_VERSION_1 - 32)) == 0 {
                crate::kenv::pci::serial_debug("[GPU] *** host does NOT offer VIRTIO_F_VERSION_1 ***\n");
            }

            let dsel = core::ptr::addr_of_mut!((*cfg).driver_feature_select);
            let dval = core::ptr::addr_of_mut!((*cfg).driver_feature);
            dsel.mmio_write(0);
            dval.mmio_write(ack_lo);
            dsel.mmio_write(1);
            dval.mmio_write(ack_hi);

            self.features = ack_lo;
            self.features_hi = ack_hi;

            crate::kenv::pci::serial_debug("[GPU] acked features hi=");
            crate::kenv::pci::serial_debug_hex(ack_hi);
            crate::kenv::pci::serial_debug(" lo=");
            crate::kenv::pci::serial_debug_hex(ack_lo);
            crate::kenv::pci::serial_debug("\n");

            // 5. Set FEATURES_OK, then read it back — the device clears the bit
            //    if it cannot accept the subset we acked, and continuing past
            //    that point produces undefined behaviour per the spec.
            status.mmio_write(status.mmio_read() | VIRTIO_STATUS_FEATURES_OK);
            if status.mmio_read() & VIRTIO_STATUS_FEATURES_OK == 0 {
                crate::kenv::pci::serial_debug("[GPU] *** device REJECTED the acked feature set ***\n");
                self.features = 0;
                self.features_hi = 0;
            }

            // 6. Setup queues: 0 = controlq, 1 = cursorq.  virtio-gpu always
            //    exposes both, but stay defensive — the cursor path checks for
            //    `None` and degrades to the software cursor.
            self.queues[0] = self.setup_queue(0);
            self.queues[1] = self.setup_queue(1);
            if self.queues[1].is_none() {
                cdebug("[GPU] no cursor queue; hardware cursor disabled\n");
            }
            // In-flight bookkeeping for the control queue, sized once from the
            // negotiated ring: one slot per descriptor (a chain's head can be
            // any of them), one pending-fence slot per descriptor (every fence
            // rides exactly one chain), and room to defer every buffer of every
            // chain so a tick-context reap never allocates.
            let qsize = self.queues[0].as_ref().map(|q| q.size as usize).unwrap_or(0);
            self.inflight = alloc::vec![None; qsize];
            if let Some(q) = self.queues[0].as_ref() {
                CTRLQ_LAST_USED.store(q.last_used_idx as u32, core::sync::atomic::Ordering::Release);
                CTRLQ_USED_IDX_PTR.store(
                    core::ptr::addr_of!((*q.used).idx) as usize,
                    core::sync::atomic::Ordering::Release,
                );
            }
            // Initial cap = 4 x queue; `ahead_reserve` (task context, from
            // `enqueue`) grows it so a free slot always exists for every chain
            // that can still retire (the floor is never jumped).
            self.fences_ahead = alloc::vec![0u64; (qsize * 4).max(1)];
            self.fences_ahead_t = alloc::vec![0u64; (qsize * 4).max(1)];
            AHEAD_CAP.store((qsize * 4).max(1) as u64, core::sync::atomic::Ordering::Relaxed);
            AHEAD_QSIZE.store(qsize as u64, core::sync::atomic::Ordering::Relaxed);
            self.deferred_free = Vec::with_capacity(qsize * 3 + 8);

            // 6b. Control-queue completion interrupt (MSI-X vector 0), before
            //     DRIVER_OK as the spec orders it. Failure leaves the poller.
            self.enable_msix();
            self.enable_intx();

            // 7. Set DRIVER_OK status bit
            status.mmio_write(status.mmio_read() | VIRTIO_STATUS_DRIVER_OK);
        }
        crate::kenv::pci::rdebug("[GPU] VirtIO GPU initialized\n");
    }

    /// Route control-queue completions to a LAPIC interrupt through MSI-X.
    ///
    /// Entry 0 of the vector table is programmed for `MSIX_VECTOR_CTRLQ` on
    /// APIC id 0 (the BSP under QEMU; the IDT is shared, so any CPU could take
    /// it), the function is enabled masked, the control queue is bound to
    /// vector 0 in `common_cfg` and the binding read back — the device answers
    /// `NO_VECTOR` if it could not take it — and only then is the mask lifted.
    /// The config-change vector stays unassigned. The handler is
    /// `virtio_gpu_msix_isr`, reached from `arch_x86_64::idt` by symbol.
    ///
    /// The 100 Hz poller (`ctrlq_tick`) keeps running regardless: an
    /// interrupt can be lost or unavailable (no MSI-X on the device, another
    /// arch, a host that never delivers), and the poller costs one try_lock
    /// per tick when nothing is in flight.
    unsafe fn enable_msix(&mut self) {
        let (cap, table) = match self.msix { Some(m) => m, None => return };
        const NO_VECTOR: u16 = 0xFFFF;
        let dev = &self._pci_dev;
        // A vector from the allocator, its handler installed before the entry
        // can ever fire (the entry stays masked until the very end).
        let vector = match crate::kenv::irq::alloc_vector() {
            Some(v) => v,
            None => {
                crate::kenv::pci::serial_debug("[GPU] MSI-X: no free IDT vector; polling only\n");
                self.msix = None;
                return;
            }
        };
        let (msg_addr, msg_data) = match crate::kenv::irq::msi_message(vector) {
            Some(m) => m,
            None => { crate::kenv::irq::free_vector(vector); self.msix = None; return; }
        };
        if crate::kenv::irq::request_irq(crate::kenv::irq::IrqSource::Vector(vector), virtio_gpu_msix_handler, 0).is_err() {
            crate::kenv::irq::free_vector(vector);
            self.msix = None;
            return;
        }
        MSIX_VECTOR_CTRLQ.store(vector, core::sync::atomic::Ordering::Release);
        // Entry 0, masked while it is being written.
        table.add(3).mmio_write(1);
        table.add(0).mmio_write(msg_addr as u32);
        table.add(1).mmio_write((msg_addr >> 32) as u32);
        table.add(2).mmio_write(msg_data);
        // MSI-X Enable (bit 15) with Function Mask (bit 14) set.
        let ctrl = pci_read_config_16(dev.bus, dev.dev, dev.func, cap + 2);
        pci_write_config_16(dev.bus, dev.dev, dev.func, cap + 2, ctrl | 0xC000);
        let cfg = self.common_cfg;
        core::ptr::addr_of_mut!((*cfg).config_msix_vector).mmio_write(NO_VECTOR);
        core::ptr::addr_of_mut!((*cfg).queue_select).mmio_write(0);
        core::ptr::addr_of_mut!((*cfg).queue_msix_vector).mmio_write(0);
        let got = core::ptr::addr_of!((*cfg).queue_msix_vector).mmio_read();
        if got != 0 {
            crate::kenv::pci::serial_debug("[GPU] MSI-X: device refused vector 0 for the control queue; polling only\n");
            pci_write_config_16(dev.bus, dev.dev, dev.func, cap + 2, ctrl & !0x8000);
            crate::kenv::irq::free_vector(vector);
            MSIX_VECTOR_CTRLQ.store(0, core::sync::atomic::Ordering::Release);
            self.msix = None;
            return;
        }
        // Lift the function mask and the entry mask.
        pci_write_config_16(dev.bus, dev.dev, dev.func, cap + 2, (ctrl | 0x8000) & !0x4000);
        table.add(3).mmio_write(0);
        CTRLQ_IRQ_ARMED.store(true, core::sync::atomic::Ordering::Release);
        crate::kenv::pci::serial_debug("[GPU] MSI-X armed: control queue -> vector ");
        crate::kenv::pci::serial_debug_hex(vector as u32);
        crate::kenv::pci::serial_debug("\n");
    }

    /// Route control-queue completions to a GIC SPI through the device's INTx
    /// pin (aarch64, QEMU virt). The transport is virtio-gpu-pci behind the
    /// virt board's PCIe host bridge, whose INTA..D are SPIs 3..6; the line a
    /// function lands on is the standard swizzle of its slot and pin. INTx is
    /// level-triggered: the handler reads the ISR status byte, which is what
    /// deasserts it, before the common dispatcher EOIs.
    ///
    /// The line is shared (virtio-net and virtio-input arm INTx on the same
    /// SPIs), so the handler is a `crate::kenv::irq` line sharer: one dispatcher
    /// asks every sharer and one storm guard judges the line on all their
    /// verdicts. Polled functions set their INTx-disable bit (PCI command
    /// bit 10) and never hold the line asserted.
    ///
    /// The 100 Hz poller keeps running regardless, exactly as with MSI-X.
    #[cfg(not(target_arch = "aarch64"))]
    unsafe fn enable_intx(&mut self) {}

    #[cfg(target_arch = "aarch64")]
    unsafe fn enable_intx(&mut self) {
        if self.msix.is_some() || self.isr_cfg.is_null() { return; }
        let dev = &self._pci_dev;
        let pin = pci_read_config_8(dev.bus, dev.dev, dev.func, 0x3D);
        if pin == 0 || pin > 4 {
            crate::kenv::pci::serial_debug("[GPU] INTx: device has no interrupt pin; polling only\n");
            return;
        }
        let intid = VIRT_PCIE_INTX_BASE_INTID + ((dev.dev as u32 + (pin as u32 - 1)) % 4);
        // INTx enabled (command bit 10 clear); MSI-X stays off, so the queue
        // and config vectors in common_cfg are irrelevant.
        let cmd = pci_read_config_16(dev.bus, dev.dev, dev.func, 0x04);
        pci_write_config_16(dev.bus, dev.dev, dev.func, 0x04, cmd & !0x0400);
        // Any stale condition from before the handler existed would be
        // delivered the instant the SPI is enabled; clear it first.
        let _ = self.isr_cfg.mmio_read();
        INTX_ISR_PTR.store(self.isr_cfg as usize, core::sync::atomic::Ordering::Release);
        INTX_INTID.store(intid, core::sync::atomic::Ordering::Release);
        match crate::kenv::irq::request_irq(crate::kenv::irq::IrqSource::Line(intid), virtio_gpu_intx_isr, 0) {
            // Never freed: the device lives as long as the kernel.
            Ok(h) => core::mem::forget(h),
            Err(_) => {
                INTX_INTID.store(0, core::sync::atomic::Ordering::Release);
                crate::kenv::pci::serial_debug("[GPU] INTx: line registration refused for INTID ");
                crate::kenv::pci::serial_debug_hex(intid);
                crate::kenv::pci::serial_debug("; polling only\n");
                return;
            }
        }
        self.intx = Some(intid);
        CTRLQ_IRQ_ARMED.store(true, core::sync::atomic::Ordering::Release);
        crate::kenv::pci::serial_debug("[GPU] INTx armed: slot ");
        crate::kenv::pci::serial_debug_hex(dev.dev as u32);
        crate::kenv::pci::serial_debug(" pin ");
        crate::kenv::pci::serial_debug_hex(pin as u32);
        crate::kenv::pci::serial_debug(" -> INTID ");
        crate::kenv::pci::serial_debug_hex(intid);
        crate::kenv::pci::serial_debug("\n");
    }

    unsafe fn setup_queue(&mut self, id: u16) -> Option<VirtioQueue> {
        let cfg = self.common_cfg;
        core::ptr::addr_of_mut!((*cfg).queue_select).mmio_write(id);
        let max_size = core::ptr::addr_of!((*cfg).queue_size).mmio_read();
        if max_size == 0 { return None; } // 0 ⇒ queue unavailable

        // Each ring lives in a single 4 KiB page allocated below.  The binding
        // constraint is the descriptor table at 16 bytes/entry → 256 entries
        // per page (the avail ring fits ≤2045, the used ring ≤511).  A device
        // is free to advertise a larger queue, so cap to what fits and round
        // down to a power of two (queue_size must be a power of two), then
        // negotiate the reduced size back to the device.  The in-flight table
        // (`inflight`) is sized from the result, so up to a ring's worth of
        // chains can be outstanding at once.
        const MAX_FIT: u16 = (4096 / core::mem::size_of::<VirtqDesc>()) as u16; // 256
        let capped = max_size.min(MAX_FIT);
        // floor to a power of two; `capped` is in [1, 256] here.
        let size = 1u16 << (15 - capped.leading_zeros() as u16);
        if size < 2 { return None; } // need ≥2 descriptors per command chain
        if size != max_size {
            // The driver may reduce queue_size before enabling the queue.
            core::ptr::addr_of_mut!((*cfg).queue_size).mmio_write(size);
        }

        let notify_off = core::ptr::addr_of!((*cfg).queue_notify_off).mmio_read();

        // Allocate descriptors, avail ring, and used ring
        let desc_phys = crate::kenv::mm::buddy::alloc(0)?;
        let avail_phys = crate::kenv::mm::buddy::alloc(0)?;
        let used_phys = crate::kenv::mm::buddy::alloc(0)?;

        let desc = crate::kenv::mm::phys_to_virt(desc_phys) as *mut VirtqDesc;
        let avail = crate::kenv::mm::phys_to_virt(avail_phys) as *mut VirtqAvail;
        let used = crate::kenv::mm::phys_to_virt(used_phys) as *mut VirtqUsed;

        core::ptr::write_bytes(desc as *mut u8, 0, 4096);
        core::ptr::write_bytes(avail as *mut u8, 0, 4096);
        core::ptr::write_bytes(used as *mut u8, 0, 4096);

        // Link all descriptors into a free list chain
        for i in 0..(size - 1) {
            (*desc.add(i as usize)).next = i + 1;
        }
        (*desc.add((size - 1) as usize)).next = 0xFFFF; // Mark end of chain

        // The cursor queue is reaped lazily on the next cursor command and
        // nobody waits on it, so ask the device not to interrupt for it: on a
        // shared INTx line every cursor completion would otherwise enter the
        // control-queue handler for nothing. Advisory per the spec; QEMU
        // honours it.
        if id == 1 {
            core::ptr::addr_of_mut!((*avail).flags).write_volatile(1); // VIRTQ_AVAIL_F_NO_INTERRUPT
        }

        core::ptr::addr_of_mut!((*cfg).queue_desc).mmio_write(desc_phys as u64);
        core::ptr::addr_of_mut!((*cfg).queue_driver).mmio_write(avail_phys as u64);
        core::ptr::addr_of_mut!((*cfg).queue_device).mmio_write(used_phys as u64);
        core::ptr::addr_of_mut!((*cfg).queue_enable).mmio_write(1u16);

        Some(VirtioQueue {
            _id: id,
            size,
            notify_off,
            last_used_idx: 0,
            free_head: 0,
            num_free: size,
            desc,
            avail,
            used,
        })
    }

    // ---------------------------------------------------------------------
    // Control queue (queue 0): asynchronous submission
    //
    // A command is a descriptor chain — request, optional payload, response —
    // and until the host writes the chain's head into the used ring, all three
    // buffers are the device's. `Inflight` remembers them, indexed by that
    // head descriptor, so the used ring can be drained in whatever order the
    // host answers: unfenced commands complete in issue order, but a fenced
    // one (every SUBMIT_3D) is only answered once the GPU work behind it has
    // finished, and QEMU parks it aside meanwhile. Nothing here assumes the
    // next used entry is the last thing submitted.
    //
    // Two kinds of caller share one enqueue path:
    //   * `submit_async` — presents, transfers, SUBMIT_3D — returns as soon as
    //     the chain is kicked. Completion is reaped later, from the next submit
    //     or from the tick (`ctrlq_tick`), which frees the buffers, retires the
    //     fence and flags the DRM layer to signal whoever waits on it.
    //   * `submit` — anything whose reply is needed now (GET_CAPSET,
    //     RESOURCE_MAP_BLOB, CTX_CREATE, RESOURCE_CREATE_*, the teardown
    //     commands that release guest pages) — still spins, with the 100 Hz
    //     tick let through, but the spin also reaps everything else that
    //     completes meanwhile.
    //
    // The callers hold `VIRTIO_GPU` throughout, which is why `submit` cannot
    // simply sleep: yielding under that spinlock deadlocks every other GPU user
    // (see `SpinWindow`). Making the reply-needing commands sleep would require
    // the wait to happen with the lock dropped, i.e. at the call sites, and the
    // census (`ctrlq_sync_n`) says how much that would buy before it is built.
    // ---------------------------------------------------------------------

    /// Give back every page a tick-context reap could not. Task context only.
    fn drain_deferred_frees(&mut self) {
        // The buddy free list is a plain lock held with IRQs on: never enter it from a hard IRQ
        // (a present/flush reaching here from one); the next task-context caller drains.
        if crate::kenv::sched::irqctx::in_interrupt() { return; }
        while let Some((phys, order)) = self.deferred_free.pop() {
            crate::kenv::mm::buddy::free(phys, order);
        }
    }

    /// Free (or defer freeing) the three buffers of a completed chain.
    fn release_buffers(&mut self, e: &Inflight, task_ctx: bool) {
        let mut bufs = [(e.req_phys, e.req_order), (e.resp_phys, e.resp_order), (e.pay_phys, e.pay_order)];
        if e.pay_phys == 0 { bufs[2].0 = 0; }
        for &(phys, order) in bufs.iter() {
            if phys == 0 { continue; }
            if crate::kenv::mm::atomic_pool::owns(crate::kenv::mm::phys_to_virt(phys) as *mut u8) {
                chain_free(phys, order);
            } else if task_ctx && !crate::kenv::sched::irqctx::in_interrupt() {
                crate::kenv::mm::buddy::free(phys, order);
            } else if self.deferred_free.len() < self.deferred_free.capacity() {
                self.deferred_free.push((phys, order));
            } else {
                // Cannot happen — capacity covers every buffer of every slot —
                // but a leaked page beats an allocation in tick context.
                CTRLQ_LEAKED_PAGES.fetch_add(1 << order, core::sync::atomic::Ordering::Relaxed);
            }
        }
    }

    /// Record that the host retired `id`. Exact, not a watermark: the floor
    /// only advances over ids that have actually completed.
    fn fence_complete(&mut self, id: u64) {
        use core::sync::atomic::Ordering::{Relaxed, Release};
        if id == 0 { return; }
        let tl = ((id >> FENCE_TL_SHIFT) as usize).min(FENCE_TLS - 1);
        let seq = id & FENCE_SEQ_MASK;
        let base = id & !FENCE_SEQ_MASK;
        if seq <= TL_FLOOR[tl].load(Relaxed) { return; }
        let now = crate::kenv::sched::monotonic_us();
        if seq == TL_FLOOR[tl].load(Relaxed) + 1 {
            TL_FLOOR[tl].store(seq, Release);
            // Fold in everything that had finished ahead of this timeline's floor.
            while self.ahead_n != 0 {
                let next = TL_FLOOR[tl].load(Relaxed) + 1;
                match self.fences_ahead.iter().position(|&f| f == (base | next)) {
                    Some(i) => {
                        self.fences_ahead[i] = 0;
                        self.ahead_n -= 1;
                        // Floor first, mirror slot cleared after (see `fence_done_lockfree`).
                        TL_FLOOR[tl].store(next, Release);
                        if let Some(m) = ahead_pub_slot(i) { m.store(0, Release); }
                        AHEAD_COUNT.store(self.ahead_n as u64, Release);
                        if let Some(&t) = self.fences_ahead_t.get(i) { HOL_LAT.record(now.saturating_sub(t)); }
                    }
                    None => break,
                }
            }
            if tl == 0 { self.fence_floor = TL_FLOOR[0].load(Relaxed); }
        } else if let Some(i) = self.fences_ahead.iter().position(|&f| f == 0) {
            self.fences_ahead[i] = id;
            self.ahead_n += 1;
            AHEAD_COUNT.store(self.ahead_n as u64, Release);
            AHEAD_PEAK.fetch_max(self.ahead_n as u64, Relaxed);
            if let Some(m) = ahead_pub_slot(i) { m.store(id, Release); }
            if let Some(t) = self.fences_ahead_t.get_mut(i) { *t = now; }
            FENCES_RETIRED_AHEAD.fetch_add(1, Relaxed);
        } else {
            // No slot. `ahead_reserve` keeps ahead_n + qsize slots free, so this
            // cannot happen (the counter would show it). NEVER
            // advance the floor here: that would signal an older unretired
            // fence (its syncobjs, out-fences, buffers) before the GPU is done.
            // The retirement is lost instead (the watchdog reports a hang).
            FENCE_AHEAD_DROPPED.fetch_add(1, Relaxed);
        }
        crate::kenv::vgpu_shared().gpu_fence_floor.store(TL_FLOOR[0].load(Relaxed), Release);
        crate::kenv::vgpu_shared().fence_floor_epoch.fetch_add(1, Release);
        let _ = FIRST_RETIRE_US.compare_exchange(0, now.max(1), Relaxed, Relaxed);
    }

    /// A fence the host answered: `fence_complete`, unless the fence-hold test
    /// knob is parking retirements. Fixed-size list, no allocation (IRQ context).
    fn fence_retire_host(&mut self, id: u64) {
        let u = FENCE_HOLD_UNTIL_US.load(core::sync::atomic::Ordering::Acquire);
        // Park only the 16 ids submitted right after the hold began: a busy
        // compositor would otherwise fill the parking list and end the hold.
        let in_win = self.hold_win[..self.hold_win_n].contains(&id);
        if u != 0 && !in_win {
            self.fence_complete(id);
            return;
        }
        if u != 0 {
            // One-shot mode: only the first fence is parked, the rest retire.
            if FENCE_HOLD_ONE.load(core::sync::atomic::Ordering::Relaxed) && self.held_n >= 1
                && crate::kenv::sched::monotonic_us() < u
            {
                self.fence_complete(id);
                return;
            }
            if crate::kenv::sched::monotonic_us() < u && self.held_n < FENCE_HELD_MAX {
                self.held[self.held_n] = id;
                self.held_t[self.held_n] = crate::kenv::sched::monotonic_us();
                self.held_n += 1;
                FENCE_HELD_TOTAL.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
                return;
            }
            self.hold_release();
        }
        self.fence_complete(id);
    }

    /// Apply every parked retirement and clear the hold. Cheap no-op when idle.
    /// Test knob mode 2: release every parked fence except the lowest id,
    /// keeping the hold (so the rest retire AHEAD of the held one).
    fn hold_release_newer(&mut self) {
        if self.held_n < 2 { return; }
        let mut lo = 0;
        for i in 1..self.held_n { if self.held[i] < self.held[lo] { lo = i; } }
        let keep = self.held[lo];
        let keep_t = self.held_t[lo];
        let n = self.held_n;
        let all = self.held;
        self.held_n = 1;
        self.held[0] = keep;
        self.held_t[0] = keep_t;
        for i in 0..n { if all[i] != keep { self.fence_complete(all[i]); } }
    }

    fn hold_release(&mut self) {
        FENCE_ALIVE_US.store(FENCE_ALIVE_US_DEFAULT, core::sync::atomic::Ordering::Relaxed);
        FENCE_HOLD_ONE.store(false, core::sync::atomic::Ordering::Relaxed);
        FENCE_HOLD_UNTIL_US.store(0, core::sync::atomic::Ordering::Release);
        let n = self.held_n;
        self.held_n = 0;
        for i in 0..n { let id = self.held[i]; self.fence_complete(id); }
        self.hold_replay_stash();
    }

    /// Mode 6 replay: the stashed head's reply is processed now, through the
    /// normal answered path (fence retire, reclaim stats, free the chain).
    fn hold_replay_stash(&mut self) {
        let head = self.hold_stash;
        if head == usize::MAX { return; }
        self.hold_stash = usize::MAX;
        let e = match self.inflight.get(head).copied().flatten() { Some(e) => e, None => return };
        if e.fence_id != 0 {
            self.fence_retire_host(e.fence_id);
            host_fence_answered(e.fence_id);
            crate::kenv::vgpu_shared().fence_event_pending.store(true, core::sync::atomic::Ordering::Release);
        }
        self.note_reclaimed(&e);
        if let Some(q) = self.queues[0].as_mut() { unsafe { q.free_chain(head as u16); } }
        self.inflight[head] = None;
        // Tick or task context unknown here: defer the buffers to the safe list.
        self.release_buffers(&e, false);
    }

    /// An abandoned or orphaned chain the host answered: reclaim statistics.
    fn note_reclaimed(&mut self, e: &Inflight) {
        use core::sync::atomic::Ordering::Relaxed;
        if e.orphaned {
            let _ = CTX_ORPHANS_NOW.fetch_update(Relaxed, Relaxed, |v| v.checked_sub(1));
        } else if e.abandoned {
            let _ = CTX_CHAINS_PARKED.fetch_update(Relaxed, Relaxed, |v| v.checked_sub(1));
        } else { return; }
        let n = CTX_CHAINS_RECLAIMED.fetch_add(1, Relaxed);
        if n < 8 {
            crate::kenv::pci::serial_debug(if e.orphaned { "[GPU] orphaned chain answered, reclaimed: ctx " }
                else { "[GPU] abandoned chain answered, reclaimed: ctx " });
            crate::kenv::pci::serial_debug_hex(Self::inflight_ctx(e));
            crate::kenv::pci::serial_debug(" parked now ");
            crate::kenv::pci::serial_debug_hex(CTX_CHAINS_PARKED.load(Relaxed) as u32);
            crate::kenv::pci::serial_debug("\n");
        }
    }

    /// Tick/IRQ: end an expired hold. True if it released parked fences.
    fn hold_poll(&mut self, now: u64) -> bool {
        let u = FENCE_HOLD_UNTIL_US.load(core::sync::atomic::Ordering::Acquire);
        if u == 0 || now < u { return false; }
        FENCE_HOLD_AUTO_RELEASES.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
        let had = self.held_n != 0;
        self.hold_release();
        had
    }

    /// Drain the used ring. Every completed chain is either handed to its
    /// spinning `submit` caller (`sync`: marked done, buffers kept for it) or
    /// finished here (`async`: fence retired, buffers released). Returns true
    /// if any fence retired, so the caller can notify the DRM layer.
    ///
    /// `task_ctx` says whether the buddy allocator may be entered. The tick
    /// hook passes false; it must not take a lock a preempted task may hold.
    /// No allocation happens on either path.
    fn ctrlq_reap(&mut self, task_ctx: bool) -> bool {
        let mut retired = false;
        let (size, used) = match self.queues[0].as_ref() {
            Some(q) => (q.size as usize, q.used),
            None => return false,
        };
        let stat = crate::kenv::drm::DRM_STATS;
        loop {
            core::sync::atomic::fence(core::sync::atomic::Ordering::SeqCst);
            let (last, idx) = {
                let q = match self.queues[0].as_ref() { Some(q) => q, None => break };
                (q.last_used_idx, unsafe { core::ptr::addr_of!((*used).idx).read_volatile() })
            };
            if last == idx { break; }
            let head = unsafe {
                let ring = (used as usize + 4) as *const VirtqUsedElem;
                let slot = ring.add(last as usize % size);
                (slot as *const u32).read_volatile() as usize
            };
            let entry = if head < size { self.inflight[head] } else { None };
            let e = match entry {
                Some(e) => e,
                None => {
                    // A used id naming no chain of ours: the ring is out of
                    // step with the device. Resync to its index rather than
                    // free pages by a corrupt id. Reported once.
                    if !CTRLQ_CORRUPT_WARNED.swap(true, core::sync::atomic::Ordering::Relaxed) {
                        crate::kenv::pci::serial_debug("[GPU] ctrlq used ring named unknown chain head=");
                        crate::kenv::pci::serial_debug_hex(head as u32);
                        crate::kenv::pci::serial_debug("; resyncing\n");
                    }
                    if let Some(q) = self.queues[0].as_mut() { q.last_used_idx = idx; }
                    CTRLQ_LAST_USED.store(idx as u32, core::sync::atomic::Ordering::Release);
                    break;
                }
            };
            // The response header: type @0, flags @4, fence_id @8.
            let (resp_type, resp_flags, resp_fence) = unsafe {
                let r = crate::kenv::mm::phys_to_virt(e.resp_phys) as *const u8;
                ((r as *const u32).mmio_read(),
                 (r.add(4) as *const u32).mmio_read(),
                 (r.add(8) as *const u64).read_unaligned())
            };
            if let Some(q) = self.queues[0].as_mut() {
                q.last_used_idx = q.last_used_idx.wrapping_add(1);
                CTRLQ_LAST_USED.store(q.last_used_idx as u32, core::sync::atomic::Ordering::Release);
            }
            if e.fence_id != 0 && !e.sync
                && FENCE_HOLD_DROP.load(core::sync::atomic::Ordering::Relaxed)
                && FENCE_HOLD_UNTIL_US.load(core::sync::atomic::Ordering::Acquire) != 0
                && self.hold_win[..self.hold_win_n].contains(&e.fence_id)
            {
                // Test knob: the reply is swallowed; chain and fence stay in flight.
                if FENCE_HOLD_STASH.load(core::sync::atomic::Ordering::Relaxed) && self.hold_stash == usize::MAX {
                    self.hold_stash = head;
                }
                continue;
            }
            if e.fence_id != 0 {
                self.fence_retire_host(e.fence_id);
                retired = true;
                host_fence_answered(e.fence_id);
                // The one independent liveness signal for SUBMIT_3D: a reply
                // that does not echo the fence came from somewhere other than
                // the fence path, and the stream was very likely not executed.
                // Reported once per boot.
                if e.hdr_type == VirtioGpuCmd::Submit3d as u32
                    && ((resp_flags & VIRTIO_GPU_FLAG_FENCE) == 0 || resp_fence != e.fence_id)
                    && !SUBMIT3D_FENCE_ECHO_WARNED.swap(true, core::sync::atomic::Ordering::Relaxed)
                {
                    crate::kenv::pci::serial_debug("[GPU] SUBMIT_3D reply did not echo our fence: sent=");
                    crate::kenv::pci::serial_debug_hex_64(e.fence_id);
                    crate::kenv::pci::serial_debug(" got=");
                    crate::kenv::pci::serial_debug_hex_64(resp_fence);
                    crate::kenv::pci::serial_debug(" flags=");
                    crate::kenv::pci::serial_debug_hex(resp_flags);
                    crate::kenv::pci::serial_debug(" (reported once per boot)\n");
                }
            }
            if e.sync {
                // The submitter is spinning on this slot; it copies the reply
                // and releases the chain itself.
                if let Some(slot) = self.inflight.get_mut(head) {
                    if let Some(s) = slot.as_mut() { s.done = true; s.resp_type = resp_type; }
                }
                sync_chain_done(head);
                continue;
            }
            // Asynchronous: nobody reads the reply, so a refusal is only ever
            // visible here. Same as upstream, which attaches no callback to
            // these commands — but say so, bounded, because a refused present
            // is a black screen with no other symptom.
            if resp_type >= 0x1200 {
                use core::sync::atomic::Ordering::Relaxed;
                let n = CTRLQ_ASYNC_REFUSED.fetch_add(1, Relaxed);
                if n < 8 {
                    crate::kenv::pci::serial_debug("[GPU] async cmd ");
                    crate::kenv::pci::serial_debug_hex(e.hdr_type);
                    crate::kenv::pci::serial_debug(" refused by host, resp=");
                    crate::kenv::pci::serial_debug_hex(resp_type);
                    crate::kenv::pci::serial_debug("\n");
                }
            }
            if stat {
                use core::sync::atomic::Ordering::Relaxed;
                let lat = crate::kenv::sched::monotonic_us().wrapping_sub(e.submitted_us);
                CTRLQ_ASYNC_LAT_US.fetch_add(lat, Relaxed);
                CTRLQ_ASYNC_LAT_MAX_US.fetch_max(lat, Relaxed);
            }
            self.note_reclaimed(&e);
            if let Some(q) = self.queues[0].as_mut() { unsafe { q.free_chain(head as u16); } }
            self.inflight[head] = None;
            self.release_buffers(&e, task_ctx);
        }
        retired
    }

    /// A context id for CTX_CREATE. Ids are recycled, lowest free first, and
    /// an id whose destroyed context left a chain parked host-side is
    /// preferred: QEMU retires a context-ring fence when that (ctx id, ring)
    /// signals any fence at or above it, so the next context created under
    /// the id answers the parked command with its first fence on that ring,
    /// and the reap frees the chain. With ids never reused (as before) a
    /// parked chain held its descriptors and buffers until reboot.
    fn ctx_alloc_id(&mut self) -> Option<u32> {
        let words = self.ctx_ids_used.len();
        for pass in 0..2 {
            for w in 0..words {
                let mut cand = !self.ctx_ids_used[w];
                if pass == 0 { cand &= self.ctx_ids_parked[w]; }
                if cand != 0 {
                    let b = cand.trailing_zeros();
                    self.ctx_ids_used[w] |= 1u64 << b;
                    return Some(w as u32 * 64 + b);
                }
            }
        }
        // Pool exhausted: no id beyond it (its fences would have no timeline of
        // their own, the early-retire hazard). Linux refuses the same way.
        None
    }

    fn ctx_free_id(&mut self, id: u32) {
        if id != 0 && id < CTX_ID_POOL {
            // The id may be recycled: forget the guilty marking (the parked
            // chains stay parked, see `ctx_ids_parked`).
            CTX_LOST[id as usize].store(false, core::sync::atomic::Ordering::Release);
            self.ctx_ids_used[(id / 64) as usize] &= !(1u64 << (id % 64));
            // Still parked? Keep preferring it until its chains come back.
            let parked = self.inflight.iter().flatten()
                .any(|e| (e.abandoned || e.orphaned) && Self::inflight_ctx(e) == id);
            let bit = 1u64 << (id % 64);
            if parked { self.ctx_ids_parked[(id / 64) as usize] |= bit; }
            else { self.ctx_ids_parked[(id / 64) as usize] &= !bit; }
        }
    }

    /// Make sure the retired-ahead table has `ahead_n + qsize` free slots, so
    /// every fenced chain that can still retire has a slot waiting (the ISR
    /// never allocates and the floor never jumps past an unretired fence).
    /// Grows in task context under the device lock: the table `Vec`s are only
    /// touched under that lock, and the lock-free mirror grows by whole chunks
    /// that never move. Refuses (`Busy`) only at `AHEAD_MAX`.
    fn ahead_reserve(&mut self) -> Result<(), EnqErr> {
        use core::sync::atomic::Ordering::{Relaxed, Release};
        let q = AHEAD_QSIZE.load(Relaxed) as usize;
        let need = self.ahead_n + q;
        if need <= self.fences_ahead.len() { return Ok(()); }
        if need > AHEAD_MAX {
            FENCE_SUBMIT_REFUSED.fetch_add(1, Relaxed);
            return Err(EnqErr::Busy);
        }
        let cur = self.fences_ahead.len();
        let new_len = (cur * 2).max(need).div_ceil(AHEAD_CHUNK) * AHEAD_CHUNK;
        let new_len = new_len.min(AHEAD_MAX.max(need));
        let add = new_len - cur;
        if self.fences_ahead.try_reserve_exact(add).is_err()
            || self.fences_ahead_t.try_reserve_exact(add).is_err()
        {
            return Err(EnqErr::Other);
        }
        self.fences_ahead.resize(new_len, 0);
        self.fences_ahead_t.resize(new_len, 0);
        // Mirror chunks, best effort (an unmirrored slot only delays that fence
        // to the floor). Chunk 0 is static.
        let mut c = 1;
        while c * AHEAD_CHUNK < new_len && c <= AHEAD_EXTRA.len() {
            if AHEAD_EXTRA[c - 1].load(Relaxed).is_null() {
                let mut v: Vec<core::sync::atomic::AtomicU64> = Vec::new();
                if v.try_reserve_exact(AHEAD_CHUNK).is_err() { break; }
                for _ in 0..AHEAD_CHUNK { v.push(core::sync::atomic::AtomicU64::new(0)); }
                let p = alloc::boxed::Box::leak(v.into_boxed_slice()).as_mut_ptr();
                AHEAD_EXTRA[c - 1].store(p, Release);
            }
            c += 1;
        }
        AHEAD_CAP.store(new_len as u64, Relaxed);
        AHEAD_GROWTHS.fetch_add(1, Relaxed);
        Ok(())
    }

    /// Build, record and kick one control-queue chain. The caller has already
    /// checked there is room. Returns the head descriptor and the fence id
    /// (0 if unfenced).
    fn enqueue(
        &mut self,
        head: &[u8],
        payload: &[u8],
        resp_capacity: usize,
        fenced: bool,
        sync: bool,
    ) -> Result<(u16, u64), EnqErr> {
        let hdr_type = u32::from_le_bytes(head[0..4].try_into().unwrap_or([0; 4]));
        if fenced { self.ahead_reserve()?; }
        let fence_id = if fenced {
            let hflags = u32::from_le_bytes(head[4..8].try_into().unwrap_or([0; 4]));
            let hctx = u32::from_le_bytes(head[16..20].try_into().unwrap_or([0; 4])) as usize;
            let ringed = hflags & VIRTIO_GPU_FLAG_INFO_RING_IDX != 0 && hctx >= 1;
            let hring = head.get(20).copied().unwrap_or(0) as usize;
            // A ringed command of a context or ring beyond the timeline space
            // must not fall back to the legacy timeline (early retire): refuse.
            if ringed && (hctx >= FENCE_CTXS || hring >= FENCE_RINGS) { return Err(EnqErr::Other); }
            let f = if ringed {
                let tl = fence_tl_of(hctx, hring);
                let q = TL_NEXT_SEQ[tl].load(core::sync::atomic::Ordering::Relaxed);
                let nq = (q + 1) & FENCE_SEQ_MASK;
                TL_NEXT_SEQ[tl].store(if nq == 0 { 1 } else { nq }, core::sync::atomic::Ordering::Relaxed);
                TL_FENCES.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
                ((tl as u64) << FENCE_TL_SHIFT) | q
            } else {
                let f = self.next_fence_id;
                self.next_fence_id = (self.next_fence_id.wrapping_add(1) & FENCE_SEQ_MASK).max(1);
                f
            };
            // Hold window: the first ids after the hold began (mode 4: the
            // first per-context one only).
            let hu = FENCE_HOLD_UNTIL_US.load(core::sync::atomic::Ordering::Acquire);
            let ring_only = FENCE_HOLD_RING_ONLY.load(core::sync::atomic::Ordering::Relaxed);
            let cap = if ring_only { 1 } else { self.hold_win.len() };
            if hu != 0 && self.hold_win_n < cap && (!ring_only || f >> FENCE_TL_SHIFT != 0) {
                self.hold_win[self.hold_win_n] = f;
                self.hold_win_n += 1;
            }
            f
        } else {
            0
        };

        let req_order = order_for_bytes(head.len());
        let resp_order = order_for_bytes(resp_capacity);
        let pay_order = order_for_bytes(payload.len().max(1));

        let req_phys = chain_alloc(req_order).ok_or(EnqErr::Other)?;
        let resp_phys = match chain_alloc(resp_order) {
            Some(p) => p,
            None => {
                chain_free(req_phys, req_order);
                return Err(EnqErr::Other);
            }
        };
        let pay_phys = if payload.is_empty() {
            0
        } else {
            match chain_alloc(pay_order) {
                Some(p) => p,
                None => {
                    chain_free(req_phys, req_order);
                    chain_free(resp_phys, resp_order);
                    return Err(EnqErr::Other);
                }
            }
        };

        let notify_cfg = self.notify_cfg;
        let mult = self.notify_off_multiplier;
        let stat = crate::kenv::drm::DRM_STATS;
        // Always stamped: the fence watchdog (`fence_watchdog`) ages fenced
        // chains by it, not only the DRM_STATS latency census.
        let _ = stat;
        let submitted_us = crate::kenv::sched::monotonic_us();

        unsafe {
            let req_virt = crate::kenv::mm::phys_to_virt(req_phys) as *mut u8;
            core::ptr::copy_nonoverlapping(head.as_ptr(), req_virt, head.len());
            if fenced {
                // VirtioGpuCtrlHdr: flags @4, fence_id @8.
                let flags = (req_virt.add(4) as *mut u32).read_unaligned();
                (req_virt.add(4) as *mut u32).write_unaligned(flags | VIRTIO_GPU_FLAG_FENCE);
                (req_virt.add(8) as *mut u64).write_unaligned(fence_id);
            }
            if !payload.is_empty() {
                core::ptr::copy_nonoverlapping(
                    payload.as_ptr(),
                    crate::kenv::mm::phys_to_virt(pay_phys) as *mut u8,
                    payload.len(),
                );
            }
            core::ptr::write_bytes(crate::kenv::mm::phys_to_virt(resp_phys) as *mut u8, 0, resp_capacity);

            let q = self.queues[0].as_mut().ok_or(EnqErr::Other)?;
            let head_idx = q.add_desc(req_phys as u64, head.len() as u32, VIRTQ_DESC_F_NEXT);
            let mut last = head_idx;
            if !payload.is_empty() {
                let d = q.add_desc(pay_phys as u64, payload.len() as u32, VIRTQ_DESC_F_NEXT);
                (*q.desc.add(last as usize)).next = d;
                last = d;
            }
            let resp_idx = q.add_desc(resp_phys as u64, resp_capacity as u32, VIRTQ_DESC_F_WRITE);
            (*q.desc.add(last as usize)).next = resp_idx;

            if sync && (head_idx as usize) < CTRLQ_MAX {
                SYNC_DONE[head_idx as usize].store(false, core::sync::atomic::Ordering::SeqCst);
            }
            self.inflight[head_idx as usize] = Some(Inflight {
                req_phys, req_order, pay_phys, pay_order, resp_phys, resp_order, resp_capacity,
                fence_id, hdr_type, submitted_us, sync, done: false, resp_type: 0,
                abandoned: false,
                orphaned: false,
            });

            let q = self.queues[0].as_mut().ok_or(EnqErr::Other)?;
            q.submit(head_idx);
            let notify_addr =
                (notify_cfg as usize + q.notify_off as usize * mult as usize) as *mut u16;
            notify_addr.mmio_write(0);
            CTRLQ_CMDS.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
            if self.replay_mode != ReplayMode::Off { self.note_replay(hdr_type, head, payload); }
            Ok((head_idx, fence_id))
        }
    }

    /// Remember a command that makes a resource (`vgpu_replay`), where a suspend to RAM is possible.
    fn note_replay(&mut self, hdr_type: u32, head: &[u8], payload: &[u8]) {
        if !Replay::makes(hdr_type) { return; }
        if self.replay_mode == ReplayMode::Undecided && crate::kenv::cmdline_known() {
            let on = crate::kenv::cmdline_word("pm.s3") == Some("1");
            self.replay_mode = if on { ReplayMode::On } else { ReplayMode::Off };
            if !on { self.replay = Replay::new(); return; }
        }
        self.replay.note(head, payload);
    }

    /// The command `e` that makes a resource failed for its caller, who gives the pages back.
    fn forget_failed(&mut self, e: &Inflight) {
        if self.replay_mode == ReplayMode::Off || !Replay::makes(e.hdr_type) { return; }
        // The request is at least the header and the resource id long.
        let head = unsafe { core::slice::from_raw_parts(crate::kenv::mm::phys_to_virt(e.req_phys) as *const u8, 28) };
        self.replay.forget(Replay::resource_of(head));
    }

    fn ctx_gone(&self, id: u32) -> bool {
        id < CTX_ID_POOL && self.ctx_ids_gone[(id / 64) as usize] & (1u64 << (id % 64)) != 0
    }

    /// The device was reset by a sleep: program it as before, end the commands it has forgotten, make the resources
    /// again and show what was shown. Contexts cannot come back: they are lost to their owners (ECANCELED), as after
    /// a hang of the host's GPU.
    ///
    /// Err: the device does not take its setup. Ok(false): not every resource is back.
    fn set_up_again(&mut self, s: &VirtioState) -> Result<bool, ()> {
        use core::sync::atomic::Ordering::{Relaxed, Release};
        let cfg = self.common_cfg as usize;
        if unsafe { !virtio_state::reset(cfg) || !s.restore(cfg) } { return Err(()); }

        // What the host had answered before the sleep still counts.
        self.ctrlq_reap(true);
        self.cursor_reap();
        self.hold_release();
        self.hold_stash = usize::MAX;
        for head in 0..self.inflight.len() {
            let Some(e) = self.inflight[head] else { continue };
            // Its submitter, who waits without the device lock, will be told that it failed.
            if e.sync && !(e.done && e.resp_type == VIRTIO_GPU_RESP_OK_NODATA) { self.forget_failed(&e); }
            // Answered before the sleep: its submitter still has to fetch the reply.
            if e.sync && e.done { continue; }
            if e.fence_id != 0 {
                if e.orphaned { let _ = CTX_ORPHANS_NOW.fetch_update(Relaxed, Relaxed, |v| v.checked_sub(1)); }
                self.fence_complete(e.fence_id);
            }
            if e.sync {
                // Its reply stays all zeros, which no caller takes for a success; the caller frees the chain.
                if let Some(x) = self.inflight[head].as_mut() { x.fence_id = 0; x.done = true; x.resp_type = 0; }
                sync_chain_done(head);
                continue;
            }
            if let Some(q) = self.queues[0].as_mut() { unsafe { q.free_chain(head as u16); } }
            self.inflight[head] = None;
            self.release_buffers(&e, true);
        }
        if let Some(q) = self.queues[1].as_mut() {
            // Cursor commands the host never took: one descriptor and one page each.
            unsafe {
                while q.last_used_idx != (*q.avail).idx {
                    let slot = q.last_used_idx as usize % q.size as usize;
                    let head = ((q.avail as usize + 4) as *const u16).add(slot).read_volatile();
                    let phys = (*q.desc.add(head as usize)).addr;
                    q.free_chain(head);
                    crate::kenv::mm::buddy::free(phys as usize, 0);
                    q.last_used_idx = q.last_used_idx.wrapping_add(1);
                }
            }
        }
        for q in self.queues.iter_mut().flatten() {
            unsafe { virtio_state::ring_restart(q.avail as *mut u8, q.used as *mut u8, 0); }
            q.last_used_idx = 0;
        }
        CTRLQ_LAST_USED.store(0, Release);
        self.ctx_ids_parked = [0; (CTX_ID_POOL / 64) as usize];
        for id in 1..CTX_ID_POOL {
            let bit = 1u64 << (id % 64);
            if self.ctx_ids_used[(id / 64) as usize] & bit == 0 { continue; }
            self.ctx_ids_gone[(id / 64) as usize] |= bit;
            CTX_LOST[id as usize].store(true, Release);
        }
        CTRLQ_DEAD_UNTIL_US.store(0, Relaxed);
        HOST_GPU_HUNG.store(false, Relaxed);
        unsafe { virtio_state::start(cfg); }
        ASLEEP_CFG.store(0, Release);
        task_reap_event();

        // `cursor_init` makes this one again.
        self.replay.forget(CURSOR_RESOURCE_ID);
        // Not recorded a second time while they are sent. The lock is held throughout, so none can go meanwhile.
        let mode = core::mem::replace(&mut self.replay_mode, ReplayMode::Off);
        let mut list = core::mem::take(&mut self.replay);
        let mut ok = list.resend(|r| {
            let payload = if r.payload.is_empty() { None } else { Some(&r.payload[..]) };
            match self.submit_checked(&r.head, payload, 64, false, VIRTIO_GPU_RESP_OK_NODATA) {
                Ok(_) => Sent::Done,
                Err(()) if ctrlq_dead() => Sent::TimedOut,
                Err(()) => Sent::Refused,
            }
        });
        self.replay = list;
        self.replay_mode = mode;
        // A 2D surface is complete in the guest's memory. Any other is bound again by the next frame.
        let (id, w, h) = (core::mem::replace(&mut self.current_resource_id, 0), self.scanout_w, self.scanout_h);
        if !ctrlq_dead() && self.replay.is_2d(id) { ok &= self.flush(id, 0, 0, w, h); }
        if core::mem::replace(&mut self.cursor_ready, false) && self.cursor_visible && !ctrlq_dead() {
            let ((hx, hy), (x, y)) = (self.cursor_hot, self.cursor_pos);
            ok &= self.cursor_init() && self.cursor_present(hx, hy, x, y);
        }
        Ok(ok)
    }

    /// Make room for a chain of `need` descriptors: reap what has completed,
    /// and if the ring is still full wait — spinning with the tick let in —
    /// for the host to finish something. False after the bounded wait, which
    /// means the device has stopped answering.
    fn ensure_ctrlq_room(&mut self, need: u16) -> bool {
        self.drain_deferred_frees();
        if self.ctrlq_reap(true) { task_reap_event(); }
        if self.queues[0].as_ref().map(|q| q.num_free >= need).unwrap_or(false) { return true; }
        // The host stopped answering fences (see `fence_watchdog`): the ring
        // is full of chains it will never hand back. Fail now rather than
        // spin out the full bound on every submission.
        if host_gpu_hung() {
            CTRLQ_TIMEOUTS.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
            return false;
        }

        let stat = crate::kenv::drm::DRM_STATS;
        let t0 = if stat { crate::kenv::sched::monotonic_us() } else { 0 };
        CTRLQ_ROOM_WAITS.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
        let window = SpinWindow::new();
        let wait = CtrlqWait::new(&window, None);
        let mut iter = 0u64;
        let mut ok = false;
        while iter < CTRLQ_WAIT_ITERS {
            if self.ctrlq_reap(true) { task_reap_event(); }
            if self.queues[0].as_ref().map(|q| q.num_free >= need).unwrap_or(false) { ok = true; break; }
            if !wait.step(&window, iter) { break; }
            iter += 1;
        }
        drop(window);
        if stat { Self::account_spin(t0); }
        if !ok {
            CTRLQ_TIMEOUTS.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
            crate::kenv::pci::serial_debug("[GPU] control-queue TIMEOUT waiting for ring room\n");
        }
        ok
    }

    fn account_spin(t0: u64) {
        use core::sync::atomic::Ordering::Relaxed;
        let dt = crate::kenv::sched::monotonic_us().wrapping_sub(t0);
        CTRLQ_SPIN_US.fetch_add(dt, Relaxed);
        CTRLQ_SPIN_MAX_US.fetch_max(dt, Relaxed);
    }

    /// Submit one control-queue command and return without waiting for the
    /// host. Use for commands whose reply nobody reads: presents (SET_SCANOUT,
    /// SET_SCANOUT_BLOB, RESOURCE_FLUSH), TRANSFER_TO_HOST_*, SUBMIT_3D,
    /// CTX_{ATTACH,DETACH}_RESOURCE. NOT for anything that hands guest pages
    /// back afterwards (DETACH_BACKING, RESOURCE_UNREF), reads the reply, or
    /// must be ordered against the cursor queue.
    ///
    /// With `fenced`, returns the fence id; it retires when the host answers
    /// (`fence_retired`), and the DRM layer is told through `ctrlq_tick`.
    /// Ring full → bounded wait for the host, then Err.
    fn submit_async(&mut self, head: &[u8], payload: Option<&[u8]>, fenced: bool) -> Result<u64, ()> {
        self.submit_async_e(head, payload, fenced).map_err(|_| ())
    }

    /// `submit_async` that keeps the enqueue error kind, so a caller can tell a
    /// retired-ahead ceiling refusal (Busy) from a hard failure while it still
    /// holds the device lock.
    fn submit_async_e(&mut self, head: &[u8], payload: Option<&[u8]>, fenced: bool) -> Result<u64, EnqErr> {
        const HDR_LEN: usize = core::mem::size_of::<VirtioGpuCtrlHdr>();
        if head.len() < HDR_LEN { return Err(EnqErr::Other); }
        if ctrlq_dead() {
            CTRLQ_TIMEOUTS.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
            return Err(EnqErr::Other);
        }
        let payload = payload.unwrap_or(&[]);
        let need = if payload.is_empty() { 2 } else { 3 };
        if !self.ensure_ctrlq_room(need) { return Err(EnqErr::Other); }
        let (_, fence) = self.enqueue(head, payload, HDR_LEN, fenced, false)?;
        CTRLQ_ASYNC.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
        Ok(fence)
    }

    /// Enqueue one reply-needing control-queue command; the first half of a
    /// synchronous `submit`. Returns the chain's head descriptor and the
    /// command type.
    ///
    /// `head` is the command struct (always beginning with a `VirtioGpuCtrlHdr`).
    /// `payload` is optional trailing data that upstream places in a descriptor
    /// of its own rather than inline — RESOURCE_CREATE_BLOB's
    /// `virtio_gpu_mem_entry` array works this way. `resp_capacity` sizes the
    /// device-writable response buffer. None of the three buffers is capped at
    /// one page: each is a physically contiguous buddy run sized to its content.
    fn submit_begin(
        &mut self,
        head: &[u8],
        payload: Option<&[u8]>,
        resp_capacity: usize,
        fenced: bool,
    ) -> Result<(u16, u32), ()> {
        const HDR_LEN: usize = core::mem::size_of::<VirtioGpuCtrlHdr>();
        if head.len() < HDR_LEN || sleep_lost() { return Err(()); }
        let payload = payload.unwrap_or(&[]);
        let resp_capacity = resp_capacity.max(HDR_LEN);
        let need = if payload.is_empty() { 2 } else { 3 };
        if !self.ensure_ctrlq_room(need) { return Err(()); }
        let hdr_type = u32::from_le_bytes(head[0..4].try_into().unwrap_or([0; 4]));
        let (head_idx, _fence) = self.enqueue(head, payload, resp_capacity, fenced, true).map_err(|_| ())?;
        CTRLQ_SYNC.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
        Ok((head_idx, hdr_type))
    }

    /// Second half of a synchronous `submit`: account the wait that began at
    /// `t0`, then hand back the reply and release the chain — or, if it never
    /// completed, leave it in flight re-tagged asynchronous (the host may still
    /// DMA into it; if it ever answers, the reaper returns descriptors and
    /// pages).
    fn submit_finish(&mut self, head_idx: u16, done: bool, hdr_type: u32, t0: u64) -> Result<Vec<u8>, ()> {
        // A completion that landed between the wait giving up and this call.
        let done = done || self.inflight.get(head_idx as usize)
            .and_then(|e| e.as_ref()).map(|e| e.sync && e.done).unwrap_or(false);
        if crate::kenv::drm::DRM_STATS {
            use core::sync::atomic::Ordering::Relaxed;
            let dt = crate::kenv::sched::monotonic_us().wrapping_sub(t0);
            CTRLQ_SPIN_US.fetch_add(dt, Relaxed);
            CTRLQ_SPIN_MAX_US.fetch_max(dt, Relaxed);
            // Name every synchronous round trip over 20 ms, with the calling
            // task and the age of the last input event.
            if dt > 20_000 {
                let now = crate::kenv::sched::monotonic_us();
                crate::kenv::mm::gap2::s("[SUBMIT] cmd="); crate::kenv::mm::gap2::h(hdr_type as usize);
                crate::kenv::mm::gap2::kv(" dt_us=", dt as usize);
                crate::kenv::mm::gap2::kv(" pid=", crate::kenv::sched::current_pid() as usize);
                crate::kenv::mm::gap2::kv(" inp_age_us=", now.wrapping_sub(crate::kenv::input::last_push_us()) as usize);
                crate::kenv::mm::gap2::kv(" t_us=", now as usize);
                crate::kenv::mm::gap2::nl();
            }
        }

        if !done {
            CTRLQ_TIMEOUTS.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
            CTRLQ_DEAD_UNTIL_US.store(crate::kenv::sched::monotonic_us().wrapping_add(CTRLQ_DEAD_WINDOW_US),
                                      core::sync::atomic::Ordering::Relaxed);
            crate::kenv::pci::serial_debug("[GPU] control-queue TIMEOUT, cmd=");
            crate::kenv::pci::serial_debug_hex(hdr_type);
            crate::kenv::pci::serial_debug("\n");
            // Leave the chain to the reaper: the host may still DMA into it.
            if let Some(e) = self.inflight[head_idx as usize].as_mut() { e.sync = false; }
            if let Some(e) = self.inflight[head_idx as usize] { self.forget_failed(&e); }
            return Err(());
        }

        let e = match self.inflight[head_idx as usize].take() {
            Some(e) => e,
            None => return Err(()),
        };
        if e.resp_type != VIRTIO_GPU_RESP_OK_NODATA { self.forget_failed(&e); }
        let out = unsafe {
            let resp_virt = crate::kenv::mm::phys_to_virt(e.resp_phys) as *const u8;
            core::slice::from_raw_parts(resp_virt, e.resp_capacity).to_vec()
        };
        if let Some(q) = self.queues[0].as_mut() { unsafe { q.free_chain(head_idx); } }
        self.release_buffers(&e, true);
        Ok(out)
    }

    /// Submit one control-queue command and wait for the host's reply with
    /// `VIRTIO_GPU` HELD — for callers that only have `&mut self` (device
    /// init, the boot console, the cursor). Everything reached through a DRM
    /// ioctl goes through `GpuLocked::submit` instead, which drops the lock
    /// for the wait. `GpuSync::submit` on a bare device lands here.
    ///
    /// The wait is a spin with the tick let through (`SpinWindow`), then a
    /// park when an interrupt is armed (`CtrlqWait`), bounded by
    /// `CTRLQ_WAIT_ITERS`; other chains completing meanwhile are reaped along
    /// the way.
    fn submit_locked(
        &mut self,
        head: &[u8],
        payload: Option<&[u8]>,
        resp_capacity: usize,
        fenced: bool,
    ) -> Result<Vec<u8>, ()> {
        let (head_idx, hdr_type) = self.submit_begin(head, payload, resp_capacity, fenced)?;
        let t0 = crate::kenv::sched::monotonic_us();
        let window = SpinWindow::new();
        let wait = CtrlqWait::new(&window, Some(head_idx));
        let mut iter = 0u64;
        let mut done = false;
        while iter < CTRLQ_WAIT_ITERS {
            if self.ctrlq_reap(true) { task_reap_event(); }
            if self.inflight[head_idx as usize].map(|e| e.done).unwrap_or(false) { done = true; break; }
            if !wait.step(&window, iter) { break; }
            iter += 1;
        }
        let parks = wait.parks.get();
        drop(wait);
        drop(window);
        if crate::kenv::drm::DRM_STATS {
            let dt = crate::kenv::sched::monotonic_us().wrapping_sub(t0);
            if dt >= 1000 {
                crate::kenv::mm::gap2::s("[CTRLQ-SLOW] locked cmd="); crate::kenv::mm::gap2::h(hdr_type as usize);
                crate::kenv::mm::gap2::kv(" dt_us=", dt as usize);
                crate::kenv::mm::gap2::kv(" parks=", parks as usize);
                crate::kenv::mm::gap2::kv(" pid=", crate::kenv::sched::current_pid() as usize);
                crate::kenv::mm::gap2::nl();
            }
        }
        self.submit_finish(head_idx, done, hdr_type, t0)
    }



    /// Fire-and-forget counterpart of `send_command_raw`: true once the chain
    /// is kicked. A host refusal surfaces in `ctrlq_reap`'s log, not here.
    fn send_command_async(&mut self, cmd_data: &[u8]) -> bool {
        self.submit_async(cmd_data, None, false).is_ok()
    }

    /// The last command of a present (RESOURCE_FLUSH, SET_SCANOUT_BLOB),
    /// fenced, with the fence id published in `LAST_PRESENT_FENCE` so the DRM
    /// layer can hang the flip-complete event on the host actually having
    /// shown the frame (`drm_device_interface::queue_flip_event`) rather
    /// than on the next tick.
    fn send_present_async(&mut self, cmd_data: &[u8]) -> bool {
        match self.submit_async(cmd_data, None, true) {
            Ok(f) => { crate::kenv::vgpu_shared().last_present_fence.store(f, core::sync::atomic::Ordering::Release); true }
            Err(()) => false,
        }
    }

    // ---------------------------------------------------------------------
    // Cursor queue (queue 1)
    //
    // The cursor queue carries only UPDATE_CURSOR and MOVE_CURSOR.  Unlike the
    // control queue these take a single read-only descriptor and produce no
    // response: the host consumes the command and completes the chain.  The
    // request page is therefore reclaimed lazily, from the used ring, on the
    // next call — never in the submit path, so a command the host has not yet
    // consumed can never have its buffer freed underneath it.
    // ---------------------------------------------------------------------

    /// Reclaim descriptors and request pages the host has finished with.
    fn cursor_reap(&mut self) {
        let q = match self.queues[1].as_mut() {
            Some(q) => q,
            None => return,
        };
        unsafe {
            core::sync::atomic::fence(core::sync::atomic::Ordering::SeqCst);
            while q.last_used_idx != (*q.used).idx {
                // The used ring is a flexible array 4 bytes past the header.
                let ring = (q.used as usize + 4) as *const VirtqUsedElem;
                let slot = ring.add(q.last_used_idx as usize % q.size as usize);
                let head = (slot as *const u32).read_volatile() as u16;
                if head as usize >= q.size as usize {
                    // Corrupt used entry — resync rather than free a bad page.
                    q.last_used_idx = (*q.used).idx;
                    break;
                }
                let phys = (*q.desc.add(head as usize)).addr;
                q.free_chain(head);
                q.last_used_idx = q.last_used_idx.wrapping_add(1);
                if phys != 0 {
                    crate::kenv::mm::buddy::free(phys as usize, 0);
                }
            }
        }
    }

    /// Submit one cursor command.  Returns `false` if the queue is absent or
    /// has no free descriptor.  Does not wait for completion.
    fn send_cursor_command(&mut self, cmd: &VirtioGpuUpdateCursor) -> bool {
        self.cursor_reap();
        if sleep_lost() { return false; }

        let notify_cfg = self.notify_cfg;
        let mult = self.notify_off_multiplier;
        let q = match self.queues[1].as_mut() {
            Some(q) => q,
            None => return false,
        };
        if q.num_free < 1 {
            return false;
        }

        let req_phys = match crate::kenv::mm::buddy::alloc(0) {
            Some(p) => p,
            None => return false,
        };
        let req_virt = crate::kenv::mm::phys_to_virt(req_phys) as *mut u8;
        let len = core::mem::size_of::<VirtioGpuUpdateCursor>();
        unsafe {
            core::ptr::copy_nonoverlapping(cmd as *const _ as *const u8, req_virt, len);

            // Single read-only descriptor: no NEXT, no WRITE.
            let head = q.add_desc(req_phys as u64, len as u32, 0);
            q.submit(head);

            let notify_addr =
                (notify_cfg as usize + q.notify_off as usize * mult as usize) as *mut u16;
            notify_addr.mmio_write(0);
        }
        true
    }

    /// Create and back the 64x64 cursor resource.  Idempotent.
    pub fn cursor_init(&mut self) -> bool {
        if self.cursor_ready {
            return true;
        }
        if self.queues[1].is_none() {
            return false;
        }
        if self.cursor_phys == 0 {
            // 64*64*4 = 16 KiB = order 2, physically contiguous as
            // `attach_backing` emits exactly one mem entry.
            let phys = match crate::kenv::mm::buddy::alloc(2) {
                Some(p) => p,
                None => return false,
            };
            self.cursor_phys = phys as u64;
            self.cursor_virt = crate::kenv::mm::phys_to_virt(phys);
            unsafe {
                core::ptr::write_bytes(
                    self.cursor_virt as *mut u8,
                    0,
                    (CURSOR_W * CURSOR_H * 4) as usize,
                );
            }
        }
        if !self.create_resource_2d(CURSOR_RESOURCE_ID, CURSOR_W, CURSOR_H) {
            cdebug("[GPU] cursor create_resource_2d failed\n");
            return false;
        }
        if !self.attach_backing(
            CURSOR_RESOURCE_ID,
            self.cursor_phys,
            CURSOR_W * CURSOR_H * 4,
        ) {
            cdebug("[GPU] cursor attach_backing failed\n");
            return false;
        }
        self.cursor_ready = true;
        cdebug("[GPU] cursor queue + resource ready\n");
        true
    }

    /// Copy a 64x64 BGRA image into the cursor resource and hand it to the host
    /// at `(x, y)` with hotspot `(hot_x, hot_y)`.  `pixels` shorter than
    /// 64*64*4 bytes is zero-padded; longer is truncated.
    pub fn cursor_update(
        &mut self,
        pixels: &[u8],
        hot_x: u32,
        hot_y: u32,
        x: u32,
        y: u32,
    ) -> bool {
        if !self.cursor_init() {
            return false;
        }
        let bytes = (CURSOR_W * CURSOR_H * 4) as usize;
        unsafe {
            let dst = self.cursor_virt as *mut u8;
            let n = pixels.len().min(bytes);
            core::ptr::copy_nonoverlapping(pixels.as_ptr(), dst, n);
            if n < bytes {
                core::ptr::write_bytes(dst.add(n), 0, bytes - n);
            }
        }
        self.cursor_present(hot_x, hot_y, x, y)
    }

    /// Publish whatever is already in the cursor backing: transfer it to the
    /// host and issue UPDATE_CURSOR.  Callers that wrote the backing directly
    /// use this instead of `cursor_update` to avoid a redundant copy.
    pub fn cursor_present(&mut self, hot_x: u32, hot_y: u32, x: u32, y: u32) -> bool {
        if !self.cursor_ready {
            return false;
        }
        // The image upload is a control-queue command; only UPDATE/MOVE_CURSOR
        // ride the cursor queue.
        let transfer = VirtioGpuTransferToHost2d {
            hdr: VirtioGpuCtrlHdr {
                type_: VirtioGpuCmd::TransferToHost2d as u32,
                flags: 0,
                fence_id: 0,
                ctx_id: 0,
                padding: 0,
            },
            r: VirtioGpuRect { x: 0, y: 0, width: CURSOR_W, height: CURSOR_H },
            offset: 0,
            resource_id: CURSOR_RESOURCE_ID,
            padding: 0,
        };
        let data = unsafe {
            core::slice::from_raw_parts(
                &transfer as *const _ as *const u8,
                core::mem::size_of::<VirtioGpuTransferToHost2d>(),
            )
        };
        if self.send_command_raw(data).is_err() {
            return false;
        }

        let cmd = VirtioGpuUpdateCursor {
            hdr: VirtioGpuCtrlHdr {
                type_: VirtioGpuCmd::UpdateCursor as u32,
                flags: 0,
                fence_id: 0,
                ctx_id: 0,
                padding: 0,
            },
            pos: VirtioGpuCursorPos { scanout_id: 0, x, y, padding: 0 },
            resource_id: CURSOR_RESOURCE_ID,
            hot_x,
            hot_y,
            padding: 0,
        };
        self.cursor_pos = (x, y);
        self.cursor_hot = (hot_x, hot_y);
        self.cursor_visible = true;
        self.send_cursor_command(&cmd)
    }

    /// Reposition the cursor.  No pixel traffic at all.
    pub fn cursor_move(&mut self, x: u32, y: u32) -> bool {
        if !self.cursor_ready || !self.cursor_visible {
            return false;
        }
        if self.cursor_pos == (x, y) {
            return true;
        }
        self.cursor_pos = (x, y);
        let cmd = VirtioGpuUpdateCursor {
            hdr: VirtioGpuCtrlHdr {
                type_: VirtioGpuCmd::MoveCursor as u32,
                flags: 0,
                fence_id: 0,
                ctx_id: 0,
                padding: 0,
            },
            pos: VirtioGpuCursorPos { scanout_id: 0, x, y, padding: 0 },
            // Must stay nonzero: resource_id 0 means "hide" to the host.
            resource_id: CURSOR_RESOURCE_ID,
            hot_x: 0,
            hot_y: 0,
            padding: 0,
        };
        self.send_cursor_command(&cmd)
    }

    /// Hide the hardware cursor (`resource_id = 0`).
    pub fn cursor_hide(&mut self) -> bool {
        if !self.cursor_ready || !self.cursor_visible {
            return false;
        }
        self.cursor_visible = false;
        let cmd = VirtioGpuUpdateCursor {
            hdr: VirtioGpuCtrlHdr {
                type_: VirtioGpuCmd::UpdateCursor as u32,
                flags: 0,
                fence_id: 0,
                ctx_id: 0,
                padding: 0,
            },
            pos: VirtioGpuCursorPos { scanout_id: 0, x: 0, y: 0, padding: 0 },
            resource_id: 0,
            hot_x: 0,
            hot_y: 0,
            padding: 0,
        };
        self.send_cursor_command(&cmd)
    }

    /// Has the host consumed everything we submitted on the cursor queue?
    /// Used only by the Stage 0 gate check.
    pub fn cursor_queue_drained(&mut self) -> bool {
        self.cursor_reap();
        match self.queues[1].as_ref() {
            Some(q) => q.num_free == q.size,
            None => false,
        }
    }





    pub fn set_scanout(&mut self, resource_id: u32, width: u32, height: u32) -> bool {
        self.scanout_w = width;
        self.scanout_h = height;
        let cmd = VirtioGpuSetScanout {
            hdr: VirtioGpuCtrlHdr {
                type_: VirtioGpuCmd::SetScanout as u32,
                flags: 0, fence_id: 0, ctx_id: 0, padding: 0,
            },
            r: VirtioGpuRect { x: 0, y: 0, width, height },
            scanout_id: 0,
            resource_id,
        };
        let data = unsafe { core::slice::from_raw_parts(&cmd as *const _ as *const u8, core::mem::size_of::<VirtioGpuSetScanout>()) };
        self.send_command_async(data)
    }

    /// Point scanout 0 at `resource_id` (a whole `width`x`height` surface) and
    /// record it as current — the virgl 3D counterpart of `set_scanout_blob`.
    pub fn set_scanout_resource(&mut self, resource_id: u32, width: u32, height: u32) -> bool {
        if !self.set_scanout(resource_id, width, height) { return false; }
        self.current_resource_id = resource_id;
        true
    }

    pub fn flush(&mut self, resource_id: u32, x: u32, y: u32, width: u32, height: u32) -> bool {
        // Switch scanout if needed
        if self.current_resource_id != resource_id {
            if !self.set_scanout(resource_id, width, height) { return false; }
            self.current_resource_id = resource_id;
        }

        // A virgl 3D resource (VIRTGPU_RESOURCE_CREATE) is rendered BY THE HOST:
        // its pixels already live in the host texture, and its guest backing is
        // only the staging area for explicit TRANSFER_*_3D. A 2D transfer here
        // would upload that stale guest memory OVER the rendered frame — on UTM
        // (virgl over ANGLE/Metal) the greeter scanned out as noise. Present it
        // the way upstream's virtio_gpu_primary_plane_update does for a 3D BO:
        // RESOURCE_FLUSH only.
        if is_host_rendered(resource_id) {
            return self.resource_flush(resource_id, x, y, width, height);
        }

        // Byte offset of (x, y) within the resource backing.  The device uses the
        // resource's own width as the stride, so a partial-rect transfer must
        // point `offset` at the rect origin rather than the start of the buffer.
        let offset = (y as u64 * self.scanout_w as u64 + x as u64) * 4;
        let transfer = VirtioGpuTransferToHost2d {
            hdr: VirtioGpuCtrlHdr {
                type_: VirtioGpuCmd::TransferToHost2d as u32,
                flags: 0, fence_id: 0, ctx_id: 0, padding: 0,
            },
            r: VirtioGpuRect { x, y, width, height },
            offset,
            resource_id,
            padding: 0,
        };
        
        let transfer_data = unsafe {
            core::slice::from_raw_parts(&transfer as *const _ as *const u8, core::mem::size_of::<VirtioGpuTransferToHost2d>())
        };
        
        if !self.send_command_async(transfer_data) { return false; }
        
        let flush = VirtioGpuResourceFlush {
            hdr: VirtioGpuCtrlHdr {
                type_: VirtioGpuCmd::ResourceFlush as u32,
                flags: 0, fence_id: 0, ctx_id: 0, padding: 0,
            },
            r: VirtioGpuRect { x, y, width, height },
            resource_id,
            padding: 0,
        };
        
        let flush_data = unsafe {
            core::slice::from_raw_parts(&flush as *const _ as *const u8, core::mem::size_of::<VirtioGpuResourceFlush>())
        };
        
        self.send_present_async(flush_data)
    }

    /// SET_SCANOUT_BLOB: point scanout 0 at a **blob** resource, described the
    /// way the guest's ADDFB2 described it (format, stride, offset).
    ///
    /// This is how a buffer that lives in host memory is displayed at all.
    /// `set_scanout` + `flush` assume a 2D resource with guest backing the
    /// device can TRANSFER_TO_HOST_2D out of; a HOST3D blob — every image
    /// Venus allocates, hence every GBM buffer Zink renders — has no guest
    /// pages, so there is nothing to transfer and nothing to CPU-copy into the
    /// console's resource 1. Upstream's `virtio_gpu_primary_plane_update`
    /// makes exactly this split: `host3d_blob || guest_blob` → SET_SCANOUT_BLOB,
    /// otherwise SET_SCANOUT. On the host QEMU exports the blob as a dmabuf and
    /// hands it to the display backend (`dpy_gl_scanout_dmabuf`), which is the
    /// zero-copy path a GPU-rendered desktop is supposed to take.
    ///
    /// `struct virtio_gpu_set_scanout_blob { hdr; rect r; le32 scanout_id;
    /// le32 resource_id; le32 width; le32 height; le32 format; le32 padding;
    /// le32 strides[4]; le32 offsets[4]; }` — `width`/`height` are the
    /// framebuffer's, `r` is the visible rectangle. Single-plane only here,
    /// which is every format this KMS advertises.
    pub fn set_scanout_blob(
        &mut self,
        resource_id: u32,
        width: u32,
        height: u32,
        format: u32,
        stride: u32,
        offset: u32,
    ) -> bool {
        if !self.has_feature(VIRTIO_GPU_F_RESOURCE_BLOB) {
            crate::kenv::pci::serial_debug("[GPU] set_scanout_blob refused: no RESOURCE_BLOB\n");
            return false;
        }
        #[repr(C, packed)]
        struct SetScanoutBlob {
            hdr: VirtioGpuCtrlHdr,
            r: VirtioGpuRect,
            scanout_id: u32,
            resource_id: u32,
            width: u32,
            height: u32,
            format: u32,
            padding: u32,
            strides: [u32; 4],
            offsets: [u32; 4],
        }
        let cmd = SetScanoutBlob {
            hdr: self.hdr_for(VirtioGpuCmd::SetScanoutBlob, 0),
            r: VirtioGpuRect { x: 0, y: 0, width, height },
            scanout_id: 0,
            resource_id,
            width,
            height,
            format,
            padding: 0,
            strides: [stride, 0, 0, 0],
            offsets: [offset, 0, 0, 0],
        };
        let data = unsafe {
            core::slice::from_raw_parts(
                &cmd as *const _ as *const u8,
                core::mem::size_of::<SetScanoutBlob>(),
            )
        };
        let ok = self.send_present_async(data);
        if ok {
            // Same bookkeeping `flush` keeps for a 2D scanout, so the console's
            // next `flush(1, ..)` knows it has to re-point the scanout at
            // resource 1 rather than assuming it still owns it.
            self.scanout_w = width;
            self.scanout_h = height;
            self.current_resource_id = resource_id;
        }
        ok
    }

    /// RESOURCE_FLUSH alone — no TRANSFER_TO_HOST_2D, no scanout switch. For a
    /// blob resource the host already holds the pixels; this only tells it
    /// which rectangle of the scanout to repaint.
    pub fn resource_flush(&mut self, resource_id: u32, x: u32, y: u32, width: u32, height: u32) -> bool {
        let flush = VirtioGpuResourceFlush {
            hdr: VirtioGpuCtrlHdr {
                type_: VirtioGpuCmd::ResourceFlush as u32,
                flags: 0, fence_id: 0, ctx_id: 0, padding: 0,
            },
            r: VirtioGpuRect { x, y, width, height },
            resource_id,
            padding: 0,
        };
        let data = unsafe {
            core::slice::from_raw_parts(
                &flush as *const _ as *const u8,
                core::mem::size_of::<VirtioGpuResourceFlush>(),
            )
        };
        self.send_present_async(data)
    }

    /// The scanout resource currently bound on this device (0 = none yet).
    pub fn current_scanout(&self) -> u32 {
        self.current_resource_id
    }

    /// SET_SCANOUT with resource 0: the virtio-gpu way to disable scanout 0
    /// (upstream `virtio_gpu_primary_plane_update` sends exactly this when the
    /// plane loses its framebuffer). Used when the framebuffer being scanned
    /// out is removed, so the scanout never names a resource that is about to
    /// be unreferenced. `current_resource_id` becomes 0, so the next present —
    /// the compositor's, or the console's `flush(1, ..)` on reclaim — re-points
    /// the scanout instead of assuming it is still bound.
    pub fn disable_scanout(&mut self) -> bool {
        let (w, h) = (self.scanout_w, self.scanout_h);
        self.current_resource_id = 0;
        self.set_scanout(0, w, h)
    }

    pub fn transfer_to_host_3d(&mut self, resource_id: u32, x: u32, y: u32, width: u32, height: u32) -> bool {
        let transfer = VirtioGpuTransferToHost3d {
            hdr: VirtioGpuCtrlHdr {
                type_: VirtioGpuCmd::TransferToHost3d as u32,
                flags: 0, fence_id: 0, ctx_id: 0, padding: 0,
            },
            box_: VirtioGpuBox { x, y, z: 0, w: width, h: height, d: 1 },
            offset: 0,
            resource_id,
            level: 0,
            stride: width * 4,
            layer_stride: 0,
        };
        
        let transfer_data = unsafe {
            core::slice::from_raw_parts(&transfer as *const _ as *const u8, core::mem::size_of::<VirtioGpuTransferToHost3d>())
        };
        
        self.send_command_async(transfer_data)
    }

    /// TRANSFER_TO_HOST_3D / TRANSFER_FROM_HOST_3D for a 3D context's
    /// resource, fenced, exactly as the guest's DRM_IOCTL_VIRTGPU_TRANSFER_*
    /// asks for it: `bx` is (x, y, z, w, h, d). Returns the fence, which the
    /// caller attaches to the BO so a later VIRTGPU_WAIT covers the copy.
    pub fn transfer_3d(&mut self, to_host: bool, ctx_id: u32, resource_id: u32,
                       bx: [u32; 6], offset: u64, level: u32, stride: u32,
                       layer_stride: u32) -> Result<u64, ()> {
        let cmd = if to_host { VirtioGpuCmd::TransferToHost3d } else { VirtioGpuCmd::TransferFromHost3d };
        // TRANSFER_FROM_HOST_3D has the same layout as TO_HOST_3D.
        let transfer = VirtioGpuTransferToHost3d {
            hdr: self.hdr_for(cmd, ctx_id),
            box_: VirtioGpuBox { x: bx[0], y: bx[1], z: bx[2], w: bx[3], h: bx[4], d: bx[5] },
            offset,
            resource_id,
            level,
            stride,
            layer_stride,
        };
        let bytes = unsafe {
            core::slice::from_raw_parts(&transfer as *const _ as *const u8,
                                        core::mem::size_of::<VirtioGpuTransferToHost3d>())
        };
        self.submit_async(bytes, None, true)
    }

    pub fn scale_blit(&mut self, resource_id: u32, _scanout_id: u32, src: (u32, u32, u32, u32), _dst: (u32, u32, u32, u32)) -> bool {
        // Switch scanout if needed (use SOURCE dimensions for scaling)
        if self.current_resource_id != resource_id {
            if !self.set_scanout(resource_id, src.2, src.3) { return false; }
            self.current_resource_id = resource_id;
        }

        // 1. Transfer to host (using source region)
        let transfer = VirtioGpuTransferToHost2d {
            hdr: VirtioGpuCtrlHdr {
                type_: VirtioGpuCmd::TransferToHost2d as u32,
                flags: 0, fence_id: 0, ctx_id: 0, padding: 0,
            },
            r: VirtioGpuRect { x: src.0, y: src.1, width: src.2, height: src.3 },
            offset: 0,
            resource_id,
            padding: 0,
        };
        let transfer_data = unsafe { core::slice::from_raw_parts(&transfer as *const _ as *const u8, core::mem::size_of::<VirtioGpuTransferToHost2d>()) };
        if !self.send_command_async(transfer_data) { return false; }
        
        // 2. Flush resource (using SOURCE region - host handles scaling to scanout)
        let flush = VirtioGpuResourceFlush {
            hdr: VirtioGpuCtrlHdr {
                type_: VirtioGpuCmd::ResourceFlush as u32,
                flags: 0, fence_id: 0, ctx_id: 0, padding: 0,
            },
            r: VirtioGpuRect { x: src.0, y: src.1, width: src.2, height: src.3 },
            resource_id,
            padding: 0,
        };
        let flush_data = unsafe { core::slice::from_raw_parts(&flush as *const _ as *const u8, core::mem::size_of::<VirtioGpuResourceFlush>()) };
        
        self.send_command_async(flush_data)
    }

    /// True once a scanout resource has been bound on this device, e.g. by the
    /// early boot console in [`setup_console_framebuffer`].  The DRM/KMS handoff
    /// checks this to reuse the existing RAM-backed surface instead of resetting
    /// the device and re-creating resource 1 — a rebuild the host rejects
    /// (resource already exists) that leaves the control queue wedged.
    pub fn scanout_configured(&self) -> bool {
        self.current_resource_id != 0
    }

    pub fn send_command(&mut self, cmd: VirtioGpuCmd, data: &[u8]) -> Result<Vec<u8>, ()> {
        let hdr = VirtioGpuCtrlHdr {
            type_: cmd as u32,
            flags: 0,
            fence_id: 0,
            ctx_id: 0,
            padding: 0,
        };
        let head = unsafe {
            core::slice::from_raw_parts(
                &hdr as *const _ as *const u8,
                core::mem::size_of::<VirtioGpuCtrlHdr>(),
            )
        };
        let payload = if data.is_empty() { None } else { Some(data) };
        self.submit(head, payload, 4096, false)
    }

    // ─────────────────────────────────────────────────────────────────────────
    // 3D / context / blob surface (Venus transport)
    // ─────────────────────────────────────────────────────────────────────────

    /// Was feature bit `bit` (0..=31) actually negotiated with the host?
    pub fn has_feature(&self, bit: u32) -> bool {
        bit < 32 && self.features & (1 << bit) != 0
    }

    /// Every prerequisite for creating a Venus context is present.  This is the
    /// single gate the 3D entry points check, so a host that did not offer the
    /// features produces an explicit refusal rather than commands it will drop.
    pub fn venus_available(&self) -> bool {
        self.has_feature(VIRTIO_GPU_F_VIRGL)
            && self.has_feature(VIRTIO_GPU_F_RESOURCE_BLOB)
            && self.has_feature(VIRTIO_GPU_F_CONTEXT_INIT)
    }

    pub fn shared_mem_region(&self) -> Option<SharedMemRegion> {
        self.shmem
    }

    /// `virtio_gpu_config.num_capsets` (device config offset 12).
    pub fn num_capsets(&self) -> u32 {
        if self._device_cfg.is_null() {
            return 0;
        }
        unsafe { (self._device_cfg.add(12) as *const u32).mmio_read() }
    }

    /// Allocate a fresh resource id for 3D/blob use.
    pub fn alloc_resource_id(&mut self) -> u32 {
        let id = self.next_3d_resource_id;
        self.next_3d_resource_id += 1;
        id
    }

    /// Has the host retired fence `id`?  Submission is synchronous, so any fence
    /// this driver ever handed out is retired by the time the submitting call
    /// returned; the counter exists so VIRTGPU_WAIT can answer truthfully rather
    /// than unconditionally reporting success.
    /// Has the host retired fence `id`? Exact (see `fence_floor`); reads only
    /// device state, so it says nothing about a fence still in flight beyond
    /// "not yet" — reap first if the answer must be fresh.
    /// `(in flight, of which abandoned)` control-queue entries (gpuqtest).
    pub fn inflight_census(&self) -> (u32, u32) {
        let mut n = 0; let mut a = 0;
        for e in self.inflight.iter().flatten() { n += 1; if e.abandoned || e.orphaned { a += 1; } }
        (n, a)
    }

    pub fn fence_retired(&self, id: u64) -> bool {
        id != 0 && ((id & FENCE_SEQ_MASK) <= TL_FLOOR[((id >> FENCE_TL_SHIFT) as usize).min(FENCE_TLS - 1)].load(core::sync::atomic::Ordering::Relaxed)
            || self.fences_ahead.iter().any(|&f| f == id))
    }

    /// `fence_retired` after draining the used ring, for a waiter that needs
    /// the current truth rather than the last reap's. Task context.
    pub fn fence_retired_now(&mut self, id: u64) -> bool {
        if self.fence_retired(id) { return true; }
        self.drain_deferred_frees();
        if self.ctrlq_reap(true) { task_reap_event(); }
        self.fence_retired(id)
    }

    /// The context a queued chain was submitted on (`VirtioGpuCtrlHdr::ctx_id`,
    /// read back from the request buffer, which the chain owns until reaped).
    fn inflight_ctx(e: &Inflight) -> u32 {
        unsafe { ((crate::kenv::mm::phys_to_virt(e.req_phys) as *const u8).add(16) as *const u32).read_unaligned() }
    }

    /// Fenced commands of `ctx_id` the host has not answered, after draining
    /// the used ring. Task context.
    pub fn ctx_fences_outstanding_now(&mut self, ctx_id: u32) -> usize {
        self.drain_deferred_frees();
        if self.ctrlq_reap(true) { task_reap_event(); }
        self.inflight.iter().flatten()
            .filter(|e| e.fence_id != 0 && !e.sync && Self::inflight_ctx(e) == ctx_id)
            .count()
    }

    /// The fence watchdog, run from `ctrlq_tick`. A host whose GPU context is
    /// lost (macOS: the Metal GPU watchdog killed a command buffer twice and
    /// IOGPU refuses the process; stock virglrenderer then drops every fence
    /// it cannot create a sync object for) never answers a fenced command
    /// again. Every guest wait on such a fence — out-fence fds, VIRTGPU_WAIT,
    /// page-flip events — would block forever and the control queue fills
    /// with chains the host keeps. Linux's DRM scheduler handles the same
    /// situation with a job timeout (10 s by default) that signals the hung
    /// job's fence with an error.
    ///
    /// Here: when fenced work is pending and no fence has retired for
    /// `FENCE_HANG_US`, the host is declared hung. Every pending fence is
    /// written off (retired in the accounting, the chain left to the device), waits return,
    /// and submissions fail fast instead of waiting for ring room. While hung,
    /// newer fences are written off after `FENCE_HUNG_US`. The first real
    /// fence the host answers clears the state. Returns how many fences were
    /// written off. Tick context: no allocation, no lock beyond the device's.
    pub fn fence_watchdog(&mut self, now: u64) -> usize {
        use core::sync::atomic::Ordering::Relaxed;
        // Per timeline, not per device: a fence is stuck when it has been
        // pending for the limit AND nothing on ITS timeline has been answered
        // for that long. Answers of other contexts say nothing about it (one
        // context's lost fence must not hide behind another's traffic, nor its
        // later fences fill the retired-ahead table). The shorter post-hang
        // limit applies only while the whole host has been silent.
        let last_any = LAST_FENCE_ANSWER_US.load(Relaxed);
        let silent = now.saturating_sub(last_any) >= FENCE_HANG_US;
        let hung = host_gpu_hung() && silent;
        let limit = if hung { FENCE_HUNG_US }
            else if silent { FENCE_HANG_US }
            else { FENCE_ALIVE_US.load(Relaxed) };
        let stuck = |id: u64, t: u64| -> bool {
            let tl = ((id >> FENCE_TL_SHIFT) as usize).min(FENCE_TLS - 1);
            let since = t.max(TL_LAST_ANSWER_US[tl].load(Relaxed));
            // The legacy timeline (tl 0: 2D/unringed fences) keeps the plain
            // 10 s Linux job timeout; only ringed timelines get the long
            // "host is alive, may be a legitimately long job" limit.
            // While the host answers other timelines only a ringed timeline
            // can be guilty, once (a LOST context is not re-flagged); the
            // legacy timeline is shared by everyone and never blamed.
            if !silent && (tl == 0 || CTX_LOST[tl / FENCE_RINGS].load(Relaxed)) { return false; }
            now.saturating_sub(since) >= limit
        };
        // Cheap exit: anything pending at all?
        let mut any = self.held_n != 0;
        if !any {
            for e in self.inflight.iter().flatten() {
                if e.fence_id != 0 && !e.sync { any = true; break; }
            }
        }
        if !any { return 0; }
        let mut total = 0usize;
        let mut chains = 0usize;
        let mut lost_n = 0usize;
        let mut real_n = 0usize; // written off, orphans excluded
        let mut first_id = 0u64;
        // Parked by the fence-hold test knob: the simulated "host never
        // retires it" case (answered, but not applied); same rule.
        let mut hi = 0;
        while hi < self.held_n {
            let id = self.held[hi];
            if stuck(id, self.held_t[hi]) {
                if !silent { // host alive: context LOST, the fence stays parked
                    if ctx_mark_lost(id) { lost_n += 1; }
                    hi += 1;
                    continue;
                }
                self.held_n -= 1;
                self.held[hi] = self.held[self.held_n];
                self.held_t[hi] = self.held_t[self.held_n];
                if first_id == 0 { first_id = id; }
                real_n += 1;
                // Ending the hold-one mode: nothing else is parked behind it.
                FENCE_HOLD_ONE.store(false, Relaxed);
                self.fence_complete(id);
                total += 1;
            } else { hi += 1; }
        }
        loop {
            let mut ids = [0u64; 16];
            let mut n = 0usize;
            for slot in self.inflight.iter_mut() {
                if n == ids.len() { break; }
                if let Some(e) = slot.as_mut() {
                    if e.fence_id == 0 || e.sync || !stuck(e.fence_id, e.submitted_us) { continue; }
                    if !silent { // host alive: context LOST, the fence stays pending
                        // An orphan's context is gone; its id may belong to an
                        // innocent new tenant, never blame it.
                        if !e.orphaned && ctx_mark_lost(e.fence_id) { lost_n += 1; }
                        continue;
                    }
                    ids[n] = e.fence_id;
                    n += 1;
                    e.fence_id = 0;
                    if e.orphaned {
                        // Whole host silent: orphans are written off like any pending fence,
                        // but an orphan alone is no evidence of a hung host.
                        e.orphaned = false;
                        let _ = CTX_ORPHANS_NOW.fetch_update(Relaxed, Relaxed, |v| v.checked_sub(1));
                    } else {
                        real_n += 1;
                    }
                    e.abandoned = true;
                }
            }
            if n == 0 { break; }
            if first_id == 0 { first_id = ids[0]; }
            for &id in &ids[..n] { self.fence_complete(id); }
            total += n;
            chains += n;
        }
        if lost_n != 0 {
            let k = CTX_LOST_LOGS.fetch_add(1, Relaxed);
            if k < 8 {
                crate::kenv::pci::serial_debug("[GPU] host context HUNG: a stuck timeline's context is LOST \
                    (submits ECANCELED); its fences stay pending until the host answers\n");
            }
        }
        if total == 0 { return 0; }
        CTX_CHAINS_PARKED.fetch_add(chains as u64, Relaxed);
        FENCES_WRITTEN_OFF.fetch_add(total as u64, Relaxed);
        let tl = ((first_id >> FENCE_TL_SHIFT) as usize).min(FENCE_TLS - 1);
        // Orphan-only write-offs stay quiet: no hang state, no count, no log.
        if real_n == 0 { return total; }
        let whole_host = silent;
        // One count and one log line per hang episode (the first pass only).
        let first_pass = !host_gpu_hung();
        if whole_host && first_pass { HOST_GPU_HUNG.store(true, Relaxed); }
        let k = if first_pass { HOST_HANGS.fetch_add(1, Relaxed) } else { 8 };
        if k < 8 {
            if whole_host {
                crate::kenv::pci::serial_debug("[GPU] HOST GPU HUNG: no fence answered for ");
                crate::kenv::pci::serial_debug_dec(now.saturating_sub(last_any) / 1000);
                crate::kenv::pci::serial_debug(" ms; wrote off ");
                crate::kenv::pci::serial_debug_dec(total as u64);
                crate::kenv::pci::serial_debug(" pending fences (host GL context lost? check QEMU's stderr). \
                    GPU waits now return; rendering will be missing until the host answers again\n");
            } else {
                crate::kenv::pci::serial_debug("[GPU] host context HUNG: ctx ");
                crate::kenv::pci::serial_debug_dec((tl / FENCE_RINGS) as u64);
                crate::kenv::pci::serial_debug(" ring ");
                crate::kenv::pci::serial_debug_dec((tl % FENCE_RINGS) as u64);
                crate::kenv::pci::serial_debug(" fence unanswered; wrote off ");
                crate::kenv::pci::serial_debug_dec(total as u64);
                crate::kenv::pci::serial_debug(" fences of stuck timelines, others unaffected\n");
            }
        }
        total
    }

    /// `ctx_id` is being destroyed: every fenced command of it still in flight
    /// becomes an orphan. Like a Linux `virtio_gpu_fence`, the fence outlives
    /// its context and signals only when the host answers it (QEMU answers a
    /// queued fence of the same (ctx id, ring) when that fence or a later one
    /// is signalled, so reuse of the id under a continuing timeline heals it).
    /// Nothing is retired here: the chain and `fence_id` stay in `inflight`,
    /// the reap retires the fence when the answer arrives, and only the
    /// whole-host-silent write-off or a device reset ends one early.
    /// Must run before `ctx_free_id`. Returns how many were orphaned.
    pub fn ctx_orphan_fences(&mut self, ctx_id: u32) -> usize {
        let mut total = 0usize;
        for slot in self.inflight.iter_mut() {
            if let Some(e) = slot.as_mut() {
                if e.fence_id == 0 || e.sync || e.orphaned || Self::inflight_ctx(e) != ctx_id { continue; }
                e.orphaned = true;
                total += 1;
            }
        }
        if total != 0 {
            use core::sync::atomic::Ordering::Relaxed;
            CTX_ORPHANS_NOW.fetch_add(total as u64, Relaxed);
            if ctx_id != 0 && ctx_id < CTX_ID_POOL {
                self.ctx_ids_parked[(ctx_id / 64) as usize] |= 1u64 << (ctx_id % 64);
            }
            let k = CTX_FENCES_ORPHANED.fetch_add(total as u64, Relaxed);
            if k < 8 {
                crate::kenv::pci::serial_debug("[GPU] ctx ");
                crate::kenv::pci::serial_debug_hex(ctx_id);
                crate::kenv::pci::serial_debug(" destroyed with unanswered fences: orphaned ");
                crate::kenv::pci::serial_debug_hex(total as u32);
                crate::kenv::pci::serial_debug(" (pending until the host answers)\n");
            }
        }
        total
    }

    fn hdr_for(&self, cmd: VirtioGpuCmd, ctx_id: u32) -> VirtioGpuCtrlHdr {
        VirtioGpuCtrlHdr {
            type_: cmd as u32,
            flags: 0,
            fence_id: 0,
            ctx_id,
            padding: 0,
        }
    }






    fn ctx_resource(&mut self, cmd: VirtioGpuCmd, ctx_id: u32, resource_id: u32) -> bool {
        #[repr(C, packed)]
        struct CtxResource {
            hdr: VirtioGpuCtrlHdr,
            resource_id: u32,
            padding: u32,
        }
        let c = CtxResource {
            hdr: self.hdr_for(cmd, ctx_id),
            resource_id,
            padding: 0,
        };
        let bytes = unsafe {
            core::slice::from_raw_parts(
                &c as *const _ as *const u8,
                core::mem::size_of::<CtxResource>(),
            )
        };
        // Asynchronous: virglrenderer registers a blob at RESOURCE_CREATE_BLOB
        // time and this is bookkeeping ordered behind it on the same queue.
        self.submit_async(bytes, None, false).is_ok()
    }

    pub fn ctx_attach_resource(&mut self, ctx_id: u32, resource_id: u32) -> bool {
        self.ctx_resource(VirtioGpuCmd::CtxAttachResource, ctx_id, resource_id)
    }

    pub fn ctx_detach_resource(&mut self, ctx_id: u32, resource_id: u32) -> bool {
        self.ctx_resource(VirtioGpuCmd::CtxDetachResource, ctx_id, resource_id)
    }





    /// SUBMIT_3D: hand `cmds` (an opaque, context-type-specific command stream —
    /// for a Venus context, Venus wire-protocol bytes) to the host.
    ///
    /// The stream travels in its own descriptor, so it is bounded by the buddy
    /// allocator rather than by a page.  Fenced, so the returned fence id can be
    /// waited on; returns that id.  `ring_idx` names the per-context ring the
    /// completion fence belongs to, or `None` for an unringed submission.
    ///
    /// ── WHAT "Ok" DOES AND DOES NOT MEAN ────────────────────────────────────
    ///
    /// It does NOT mean the host executed the command stream. QEMU's
    /// `virgl_cmd_submit_3d()` calls `virgl_renderer_submit_cmd()` and then
    /// **discards its return value**; whatever the renderer thought of the
    /// stream — malformed, rejected, or dropped because the render worker is
    /// dead — never reaches the wire. The guest's only answer is the generic
    /// success the device sends anyway. This is a limitation of the host we run
    /// against, not something this driver can fix, and it is the reason a dead
    /// renderer once looked like a working one for a whole session.
    ///
    /// What we CAN check, and now do, is narrower but real. A fenced command is
    /// answered by QEMU's *fence* path, not by its inline reply path: the reply
    /// is written only when the renderer retires the fence we asked for, and it
    /// echoes our `fence_id` back with VIRTIO_GPU_FLAG_FENCE set. So:
    ///   * a reply whose fence_id matches proves the renderer was alive enough
    ///     to reach and retire this fence — it says nothing about whether the
    ///     commands inside were accepted;
    ///   * a reply that does NOT echo the fence means the response came from
    ///     somewhere other than the fence path (a non-3D device answering
    ///     inline, or a host that never armed the fence) and the submission was
    ///     almost certainly not executed at all;
    ///   * a renderer that is truly wedged never retires the fence, so the
    ///     control queue times out and `submit` reports that loudly instead of
    ///     returning a fake success.
    /// The mismatch is reported, not turned into an error: it is a diagnosis of
    /// the host, and failing the ioctl on it would break clients on hosts that
    /// answer differently but work.
    pub fn submit_3d(&mut self, ctx_id: u32, cmds: &[u8], ring_idx: Option<u8>) -> Result<u64, Submit3dErr> {
        // SUBMIT_3D carries an opaque, context-type-specific command stream —
        // Venus protocol for a capset-4 context, virgl commands for a virgl
        // one. The command is the same either way and needs only VIRGL; the
        // blob/context-init requirements belong to Venus's *resources*, not to
        // submission. Gating here on `venus_available()` let a virgl context be
        // created and then refused at its first draw, which surfaces as Mesa's
        // "got error from kernel - expect bad rendering" and a compositor that
        // dies with "Backend initialized without output".
        if !self.has_feature(VIRTIO_GPU_F_VIRGL) {
            crate::kenv::pci::serial_debug("[GPU] submit_3d refused: host lacks VIRTIO_GPU_F_VIRGL\n");
            return Err(Submit3dErr::Other);
        }
        if cmds.is_empty() {
            return Err(Submit3dErr::Other);
        }
        if self.ctx_gone(ctx_id) { return Err(Submit3dErr::Canceled); }
        // A ringed submit needs its own timeline: refuse what has none.
        if let Some(r) = ring_idx {
            if ctx_id as usize >= FENCE_CTXS || r as usize >= FENCE_RINGS { return Err(Submit3dErr::BadRing); }
            if ctx_lost(ctx_id) { return Err(Submit3dErr::Canceled); }
        }
        #[repr(C, packed)]
        struct CmdSubmit {
            hdr: VirtioGpuCtrlHdr,
            size: u32,
            padding: u32,
        }
        let mut hdr = self.hdr_for(VirtioGpuCmd::Submit3d, ctx_id);
        if let Some(r) = ring_idx {
            // `virtio_gpu_ctrl_hdr` ends in `u8 ring_idx; u8 padding[3]`, which
            // this driver models as one little-endian `u32 padding` — so the
            // ring index is its low byte on both target arches.
            hdr.flags |= VIRTIO_GPU_FLAG_INFO_RING_IDX;
            hdr.padding = r as u32;
        }
        let cmd = CmdSubmit {
            hdr,
            size: cmds.len() as u32,
            padding: 0,
        };
        let bytes = unsafe {
            core::slice::from_raw_parts(
                &cmd as *const _ as *const u8,
                core::mem::size_of::<CmdSubmit>(),
            )
        };
        // Asynchronous: the Venus reply travels through the shared-memory ring,
        // not this response, and the fence is what a waiter consults — so the
        // caller has nothing to wait for here. The fence-echo liveness check
        // that used to run on the reply now runs in `ctrlq_reap`.
        self.submit_async_e(bytes, Some(cmds), true).map_err(|e| if e == EnqErr::Busy { Submit3dErr::Busy } else { Submit3dErr::Other })
    }

    /// Query the host for the preferred display mode via GET_DISPLAY_INFO.
    ///
    /// Returns `(width, height)` of the first enabled scanout, or `None` if the
    /// command fails or no scanout is enabled.  The response is a
    /// `virtio_gpu_resp_display_info`: a 24-byte control header followed by
    /// `VIRTIO_GPU_MAX_SCANOUTS` (16) `virtio_gpu_display_one` entries, each 24
    /// bytes — `rect { x, y, width, height }` (16) + `enabled` (4) + `flags` (4).
    pub fn get_display_info(&mut self) -> Option<(u32, u32)> {
        const VIRTIO_GPU_RESP_OK_DISPLAY_INFO: u32 = 0x1101;
        const HDR_LEN: usize = 24;
        const ENTRY_LEN: usize = 24;
        const MAX_SCANOUTS: usize = 16;

        let resp = self.send_command(VirtioGpuCmd::GetDisplayInfo, &[]).ok()?;
        let resp_type = u32::from_le_bytes(resp.get(0..4)?.try_into().ok()?);
        if resp_type != VIRTIO_GPU_RESP_OK_DISPLAY_INFO {
            return None;
        }

        for i in 0..MAX_SCANOUTS {
            let base = HDR_LEN + i * ENTRY_LEN;
            // rect: x@0 y@4 width@8 height@12 ; enabled@16
            let width   = u32::from_le_bytes(resp.get(base + 8..base + 12)?.try_into().ok()?);
            let height  = u32::from_le_bytes(resp.get(base + 12..base + 16)?.try_into().ok()?);
            let enabled = u32::from_le_bytes(resp.get(base + 16..base + 20)?.try_into().ok()?);
            if enabled != 0 && width > 0 && height > 0 {
                return Some((width, height));
            }
        }
        None
    }

    /// VIRTIO_GPU_CMD_GET_EDID for `scanout`: the host's EDID block(s), or
    /// `None` without VIRTIO_GPU_F_EDID / on a failed or empty reply.
    /// Request: header + `scanout` u32 + padding u32. Reply: header +
    /// `size` u32 + padding u32 + `edid[1024]`.
    pub fn get_edid(&mut self, scanout: u32) -> Option<Vec<u8>> {
        const VIRTIO_GPU_RESP_OK_EDID: u32 = 0x1104;
        if !self.has_feature(VIRTIO_GPU_F_EDID) { return None; }
        let mut req = [0u8; 8];
        req[..4].copy_from_slice(&scanout.to_le_bytes());
        let resp = self.send_command(VirtioGpuCmd::GetEdid, &req).ok()?;
        if u32::from_le_bytes(resp.get(0..4)?.try_into().ok()?) != VIRTIO_GPU_RESP_OK_EDID { return None; }
        let size = u32::from_le_bytes(resp.get(24..28)?.try_into().ok()?) as usize;
        let e = resp.get(32..32 + size.min(1024))?;
        // Only the real blocks (base + extensions), not the zero padding of the
        // 1024-byte response field, as Linux's edid blob and sysfs `edid`.
        let n = crate::edid_len::edid_total_len(e)?;
        Some(e[..n].to_vec())
    }
}

/// EDID of scanout 0, fetched once at console setup (sysfs `edid` and the
/// connector's `EDID` property blob read this).
static PRIMARY_EDID: spin::Mutex<Option<Vec<u8>>> = spin::Mutex::new(None);

/// GET_EDID attempts the host answered without a usable EDID; `EDID_TRIES` of them end the asking.
static EDID_FAILS: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
const EDID_TRIES: u32 = 3;

/// Lazy: on x86_64 Limine hands over a GOP framebuffer, so
/// `setup_console_framebuffer` never runs; fetch on first use instead.
/// Asked again after a use before the device was up or after a failed round trip (a host busy
/// with other work): one bad moment must not leave the connector without an EDID until reboot.
pub fn primary_edid() -> Option<Vec<u8>> {
    use core::sync::atomic::Ordering::Relaxed;
    if let Some(e) = PRIMARY_EDID.lock().clone() { return Some(e); }
    if EDID_FAILS.load(Relaxed) >= EDID_TRIES { return None; }
    let mut guard = VIRTIO_GPU.lock();
    // Another task fetched it, or used up the tries, while this one waited for the device.
    if let Some(e) = PRIMARY_EDID.lock().clone() { return Some(e); }
    if EDID_FAILS.load(Relaxed) >= EDID_TRIES { return None; }
    let gpu = guard.as_mut()?;
    match gpu.get_edid(0) {
        Some(e) => { *PRIMARY_EDID.lock() = Some(e.clone()); Some(e) }
        None => {
            let n = if gpu.has_feature(VIRTIO_GPU_F_EDID) { EDID_FAILS.fetch_add(1, Relaxed) + 1 } else { EDID_FAILS.store(EDID_TRIES, Relaxed); 0 };
            drop(guard);
            if n != 0 { crate::kenv::pci::serial_debug("[GPU] GET_EDID failed\n"); }
            None
        }
    }
}

/// The reply-needing (synchronous) control-queue commands, written once for
/// two ways of holding the device:
///
/// * a bare `&mut VirtioGpuDevice` (init, boot console, cursor) waits with
///   `VIRTIO_GPU` held (`submit_locked`), as it always did;
/// * a `GpuLocked` handle (`lock_gpu`, every DRM-ioctl path) enqueues under the
///   lock, RELEASES it for the host round trip, and retakes it to collect the
///   reply, so one slow command no longer stalls every other GPU user.
///
/// Callers of the second kind must not rely on the device staying untouched
/// across one of these calls: other tasks may submit in between. Per-call
/// state that must be unique (a context id) is reserved before the wait.
pub trait GpuSync {
    fn dev(&mut self) -> &mut VirtioGpuDevice;
    /// Submit one command and wait for its reply.
    fn submit(&mut self, head: &[u8], payload: Option<&[u8]>, resp_capacity: usize, fenced: bool)
        -> Result<Vec<u8>, ()>;

    /// `submit` + check that the host answered with a success response type.
    /// Returns the full response bytes so callers can read result payloads.
    fn submit_checked(
        &mut self,
        head: &[u8],
        payload: Option<&[u8]>,
        resp_capacity: usize,
        fenced: bool,
        expect: u32,
    ) -> Result<Vec<u8>, ()> {
        let resp = self.submit(head, payload, resp_capacity, fenced)?;
        let ty = u32::from_le_bytes(resp.get(0..4).ok_or(())?.try_into().map_err(|_| ())?);
        if ty != expect && ty != VIRTIO_GPU_RESP_OK_NODATA {
            let cmd = u32::from_le_bytes(head[0..4].try_into().unwrap_or([0; 4]));
            crate::kenv::pci::serial_debug("[GPU] cmd ");
            crate::kenv::pci::serial_debug_hex(cmd);
            crate::kenv::pci::serial_debug(" failed, resp=");
            crate::kenv::pci::serial_debug_hex(ty);
            crate::kenv::pci::serial_debug("\n");
            return Err(());
        }
        Ok(resp)
    }

    fn send_command_raw(&mut self, cmd_data: &[u8]) -> Result<(), ()> {
        let resp = self.submit(cmd_data, None, 4096, false)?;
        let ty = u32::from_le_bytes(resp.get(0..4).ok_or(())?.try_into().map_err(|_| ())?);
        if ty != VIRTIO_GPU_RESP_OK_NODATA && ty != VIRTIO_GPU_RESP_OK_DISPLAY_INFO {
            crate::kenv::pci::rdebug("[GPU] Command failed with resp ");
            crate::kenv::pci::rdebug_hex(ty);
            crate::kenv::pci::rdebug("\n");
            return Err(());
        }
        Ok(())
    }

    fn create_resource_2d(&mut self, resource_id: u32, width: u32, height: u32) -> bool {
        let cmd = VirtioGpuResourceCreate2d {
            hdr: VirtioGpuCtrlHdr {
                type_: VirtioGpuCmd::ResourceCreate2d as u32,
                flags: 0, fence_id: 0, ctx_id: 0, padding: 0,
            },
            resource_id,
            format: 1, // VIRTIO_GPU_FORMAT_B8G8R8A8_UNORM
            width,
            height,
        };
        let data = unsafe { core::slice::from_raw_parts(&cmd as *const _ as *const u8, core::mem::size_of::<VirtioGpuResourceCreate2d>()) };
        let ok = self.send_command_raw(data).is_ok();
        if ok { res_census_create(resource_id, width as u64 * height as u64 * 4); }
        ok
    }

    fn create_resource_3d(&mut self, resource_id: u32, width: u32, height: u32, format: u32) -> bool {
        // Back-compat shim for callers with only 2D geometry to offer.
        self.create_resource_3d_full(resource_id, 2, format, 1, width, height, 1, 1, 0, 0, 0)
    }

    /// RESOURCE_CREATE_3D with the caller's **actual** pipe parameters.
    ///
    /// The old entry point hardcoded `target=PIPE_TEXTURE_2D`, `bind=RENDER_TARGET`,
    /// `depth=1`, `array_size=1` and dropped `last_level`/`nr_samples`/`flags`
    /// on the floor. virglrenderer builds the host-side resource from exactly
    /// these fields, so a Mesa allocation asking for anything else — a
    /// non-render-target bind, a mip chain, an array texture — got a host
    /// resource that did not match the guest's idea of it.
    #[allow(clippy::too_many_arguments)]
    fn create_resource_3d_full(
        &mut self, resource_id: u32, target: u32, format: u32, bind: u32,
        width: u32, height: u32, depth: u32, array_size: u32,
        last_level: u32, nr_samples: u32, flags: u32,
    ) -> bool {
        let cmd = VirtioGpuResourceCreate3d {
            hdr: VirtioGpuCtrlHdr {
                type_: VirtioGpuCmd::ResourceCreate3d as u32,
                flags: 0, fence_id: 0, ctx_id: 0, padding: 0,
            },
            resource_id,
            target,
            format,
            bind,
            width, height, depth, array_size,
            last_level, nr_samples, flags, padding: 0,
        };
        let data = unsafe { core::slice::from_raw_parts(&cmd as *const _ as *const u8, core::mem::size_of::<VirtioGpuResourceCreate3d>()) };
        let ok = self.send_command_raw(data).is_ok();
        if ok {
            // Estimate only (4 bytes/texel, mips and samples ignored): the
            // census tracks growth, not exact host bytes.
            let b = width.max(1) as u64 * height.max(1) as u64 * depth.max(1) as u64
                * array_size.max(1) as u64 * 4;
            res_census_create(resource_id, b);
        }
        ok
    }

    /// ATTACH_BACKING with a scatter list of (guest phys, byte length) entries.
    /// The command head is copied into a buddy block sized for its length, so
    /// there is no fixed entry limit beyond the host's own.
    fn attach_backing_sg(&mut self, resource_id: u32, ents: &[(u64, u32)]) -> bool {
        // hdr (24) + resource_id (4) + nr_entries (4), then per entry
        // { addr (8), length (4), padding (4) }.
        let mut buf = alloc::vec![0u8; 32 + 16 * ents.len()];
        let hdr = VirtioGpuCtrlHdr {
            type_: VirtioGpuCmd::ResourceAttachBacking as u32,
            flags: 0, fence_id: 0, ctx_id: 0, padding: 0,
        };
        unsafe {
            core::ptr::write_unaligned(buf.as_mut_ptr() as *mut VirtioGpuCtrlHdr, hdr);
            core::ptr::write_unaligned(buf.as_mut_ptr().add(24) as *mut u32, resource_id);
            core::ptr::write_unaligned(buf.as_mut_ptr().add(28) as *mut u32, ents.len() as u32);
            for (i, &(a, l)) in ents.iter().enumerate() {
                let o = 32 + 16 * i;
                core::ptr::write_unaligned(buf.as_mut_ptr().add(o) as *mut u64, a);
                core::ptr::write_unaligned(buf.as_mut_ptr().add(o + 8) as *mut u32, l);
            }
        }
        self.send_command_raw(&buf).is_ok()
    }

    fn attach_backing(&mut self, resource_id: u32, phys_addr: u64, size: u32) -> bool {
        self.attach_backing_sg(resource_id, &[(phys_addr, size)])
    }

    /// GET_CAPSET_INFO for `capset_index`.  Returns
    /// `(capset_id, capset_max_version, capset_max_size)`.
    ///
    /// This is a *different command* from GET_CAPSET (0x0108 vs 0x0109); the two
    /// were previously conflated under a single wrong opcode.  The index is a
    /// slot number in `[0, num_capsets)`, not a capset id — the id is what comes
    /// back in the response.
    fn get_capset_info(&mut self, capset_index: u32) -> Result<(u32, u32, u32), ()> {
        #[repr(C, packed)]
        struct GetCapsetInfo {
            hdr: VirtioGpuCtrlHdr,
            capset_index: u32,
            padding: u32,
        }
        let cmd = GetCapsetInfo {
            hdr: self.dev().hdr_for(VirtioGpuCmd::GetCapsetInfo, 0),
            capset_index,
            padding: 0,
        };
        let bytes = unsafe {
            core::slice::from_raw_parts(
                &cmd as *const _ as *const u8,
                core::mem::size_of::<GetCapsetInfo>(),
            )
        };
        // virtio_gpu_resp_capset_info: hdr(24) + id + max_version + max_size + pad.
        let resp = self.submit_checked(bytes, None, 64, false, VIRTIO_GPU_RESP_OK_CAPSET_INFO)?;
        let rd = |o: usize| -> Result<u32, ()> {
            Ok(u32::from_le_bytes(
                resp.get(o..o + 4).ok_or(())?.try_into().map_err(|_| ())?,
            ))
        };
        Ok((rd(24)?, rd(28)?, rd(32)?))
    }

    /// GET_CAPSET: fetch the host's capability blob for `capset_id`.
    ///
    /// The response is `virtio_gpu_resp_capset` — a 24-byte header followed by
    /// `max_size` bytes of opaque capset data.  `max_size` comes from
    /// GET_CAPSET_INFO and is routinely far larger than one page, which is why
    /// the response buffer here is sized rather than fixed.
    fn get_capset(&mut self, capset_id: u32, capset_version: u32, max_size: usize) -> Result<Vec<u8>, ()> {
        #[repr(C, packed)]
        struct GetCapset {
            hdr: VirtioGpuCtrlHdr,
            capset_id: u32,
            capset_version: u32,
        }
        let cmd = GetCapset {
            hdr: self.dev().hdr_for(VirtioGpuCmd::GetCapset, 0),
            capset_id,
            capset_version,
        };
        let bytes = unsafe {
            core::slice::from_raw_parts(
                &cmd as *const _ as *const u8,
                core::mem::size_of::<GetCapset>(),
            )
        };
        let cap = 24 + max_size;
        let resp = self.submit_checked(bytes, None, cap, false, VIRTIO_GPU_RESP_OK_CAPSET)?;
        Ok(resp.get(24..24 + max_size).ok_or(())?.to_vec())
    }

    /// CTX_CREATE with an explicit `context_init` (the capset id in its low
    /// byte) — this is what selects Venus rather than the default virgl context.
    /// Returns the new context id.
    fn ctx_create(&mut self, capset_id: u32, debug_name: &str) -> Result<u32, ()> {
        // Gate on what a context of THIS capset actually needs, not on the
        // Venus superset. Classic virgl (capset 1/2) needs neither host-visible
        // blob resources nor, for the default context, CONTEXT_INIT — and
        // `virtio-vga-gl` offers exactly VIRGL + CONTEXT_INIT with
        // RESOURCE_BLOB=0. Gating all of 3D on `venus_available()` refused
        // every context on that device, so a host advertising working virgl
        // (SUPPORTED_CAPSET_IDs = 0b110) could never be used at all.
        // Blob remains gated where it belongs, in `resource_create_blob`.
        if !self.dev().has_feature(VIRTIO_GPU_F_VIRGL) {
            crate::kenv::pci::serial_debug("[GPU] ctx_create refused: host lacks VIRTIO_GPU_F_VIRGL\n");
            return Err(());
        }
        // context_init carries the capset selector; without the feature the
        // host ignores the field and hands back its default (virgl) context,
        // so asking for a *specific* capset is the only case that needs it.
        if capset_id != 0 && !self.dev().has_feature(VIRTIO_GPU_F_CONTEXT_INIT) {
            crate::kenv::pci::serial_debug("[GPU] ctx_create refused: capset requested but no CONTEXT_INIT\n");
            return Err(());
        }
        #[repr(C, packed)]
        struct CtxCreate {
            hdr: VirtioGpuCtrlHdr,
            nlen: u32,
            context_init: u32,
            debug_name: [u8; 64],
        }
        // Reserved before the round trip: a `GpuLocked` wait releases the
        // device lock, and a concurrent create must not pick the same id. A
        // failed create leaks the id, which is harmless.
        let Some(ctx_id) = self.dev().ctx_alloc_id() else {
            crate::kenv::pci::serial_debug("[GPU] ctx_create refused: context id pool exhausted\n");
            return Err(());
        };
        let mut name = [0u8; 64];
        let n = debug_name.len().min(63);
        name[..n].copy_from_slice(&debug_name.as_bytes()[..n]);

        let cmd = CtxCreate {
            hdr: self.dev().hdr_for(VirtioGpuCmd::CtxCreate, ctx_id),
            nlen: n as u32,
            context_init: capset_id & VIRTIO_GPU_CONTEXT_INIT_CAPSET_ID_MASK,
            debug_name: name,
        };
        let bytes = unsafe {
            core::slice::from_raw_parts(
                &cmd as *const _ as *const u8,
                core::mem::size_of::<CtxCreate>(),
            )
        };
        if self.submit_checked(bytes, None, 64, false, VIRTIO_GPU_RESP_OK_NODATA).is_err() {
            self.dev().ctx_free_id(ctx_id);
            return Err(());
        }
        Ok(ctx_id)
    }

    fn ctx_destroy(&mut self, ctx_id: u32) -> bool {
        // Fences the context still has in flight stay pending (orphaned) until
        // the host answers them; mark them before the id is freed so it counts
        // as parked.
        self.dev().ctx_orphan_fences(ctx_id);
        if self.dev().ctx_gone(ctx_id) {
            // The host forgot it in a sleep: only the id is left.
            self.dev().ctx_ids_gone[(ctx_id / 64) as usize] &= !(1u64 << (ctx_id % 64));
            self.dev().ctx_free_id(ctx_id);
            return true;
        }
        let hdr = self.dev().hdr_for(VirtioGpuCmd::CtxDestroy, ctx_id);
        let bytes = unsafe {
            core::slice::from_raw_parts(
                &hdr as *const _ as *const u8,
                core::mem::size_of::<VirtioGpuCtrlHdr>(),
            )
        };
        let ok = self.submit_checked(bytes, None, 64, false, VIRTIO_GPU_RESP_OK_NODATA)
            .is_ok();
        // The host has answered the destroy (the ctrlq is processed in
        // order), so the id is free for the next CTX_CREATE.
        if ok { self.dev().ctx_free_id(ctx_id); }
        ok
    }

    /// RESOURCE_CREATE_BLOB.
    ///
    /// For `VIRTIO_GPU_BLOB_MEM_GUEST` (and HOST3D_GUEST) the guest supplies the
    /// backing pages inline as a `virtio_gpu_mem_entry` array appended to the
    /// command; `guest_backing` is `(phys, len)`.  For `VIRTIO_GPU_BLOB_MEM_HOST3D`
    /// the storage is host-side and the array is empty — the guest reaches it
    /// through RESOURCE_MAP_BLOB into the shared-memory BAR window instead.
    fn resource_create_blob(
        &mut self,
        ctx_id: u32,
        resource_id: u32,
        blob_mem: u32,
        blob_flags: u32,
        blob_id: u64,
        size: u64,
        guest_backing: Option<(u64, u32)>,
    ) -> Result<(), ()> {
        if !self.dev().has_feature(VIRTIO_GPU_F_RESOURCE_BLOB) {
            crate::kenv::pci::serial_debug("[GPU] resource_create_blob refused: no RESOURCE_BLOB\n");
            return Err(());
        }
        #[repr(C, packed)]
        struct CreateBlob {
            hdr: VirtioGpuCtrlHdr,
            resource_id: u32,
            blob_mem: u32,
            blob_flags: u32,
            nr_entries: u32,
            blob_id: u64,
            size: u64,
        }
        #[repr(C, packed)]
        struct MemEntry {
            addr: u64,
            length: u32,
            padding: u32,
        }

        let (nr_entries, entries): (u32, Vec<u8>) = match guest_backing {
            Some((phys, len)) => {
                let e = MemEntry { addr: phys, length: len, padding: 0 };
                let b = unsafe {
                    core::slice::from_raw_parts(
                        &e as *const _ as *const u8,
                        core::mem::size_of::<MemEntry>(),
                    )
                }
                .to_vec();
                (1, b)
            }
            None => (0, Vec::new()),
        };

        let cmd = CreateBlob {
            hdr: self.dev().hdr_for(VirtioGpuCmd::ResourceCreateBlob, ctx_id),
            resource_id,
            blob_mem,
            blob_flags,
            nr_entries,
            blob_id,
            size,
        };
        let bytes = unsafe {
            core::slice::from_raw_parts(
                &cmd as *const _ as *const u8,
                core::mem::size_of::<CreateBlob>(),
            )
        };
        let payload = if entries.is_empty() { None } else { Some(&entries[..]) };
        self.submit_checked(bytes, payload, 64, false, VIRTIO_GPU_RESP_OK_NODATA)?;
        res_census_create(resource_id, size);
        Ok(())
    }

    /// RESOURCE_MAP_BLOB: ask the host to expose `resource_id` at `offset` inside
    /// the shared-memory BAR window.  Returns the response's `map_info` (cache
    /// type, `VIRTIO_GPU_MAP_CACHE_*`).  Only meaningful for host-side blob
    /// memory.
    ///
    /// `struct virtio_gpu_resource_map_blob { hdr; le32 resource_id; le32 padding;
    /// le64 offset; }` and `struct virtio_gpu_resp_map_info { hdr; le32 map_info;
    /// le32 padding; }` — the header carries no context id (upstream's
    /// `virtio_gpu_cmd_map` leaves it zero), so the resource is named globally.
    ///
    /// The response type is checked STRICTLY against OK_MAP_INFO rather than
    /// through `submit_checked` alone: that helper also accepts OK_NODATA (many
    /// commands legitimately answer with it), and an OK_NODATA here would leave
    /// `map_info` reading the response buffer's zero fill — i.e. a host that
    /// answered the wrong shape would look like a successful map with cache type
    /// NONE.  This is the one command whose entire value is in its payload.
    fn resource_map_blob(&mut self, resource_id: u32, offset: u64) -> Result<u32, ()> {
        // A map has nowhere to land without the window the host advertises it in.
        let window = match self.dev().shmem {
            Some(r) if r.len != 0 => r,
            _ => {
                crate::kenv::pci::serial_debug(
                    "[GPU] resource_map_blob refused: no host-visible shmem region\n",
                );
                return Err(());
            }
        };
        if offset >= window.len {
            crate::kenv::pci::serial_debug("[GPU] resource_map_blob refused: offset past window\n");
            return Err(());
        }
        #[repr(C, packed)]
        struct MapBlob {
            hdr: VirtioGpuCtrlHdr,
            resource_id: u32,
            padding: u32,
            offset: u64,
        }
        let cmd = MapBlob {
            hdr: self.dev().hdr_for(VirtioGpuCmd::ResourceMapBlob, 0),
            resource_id,
            padding: 0,
            offset,
        };
        let bytes = unsafe {
            core::slice::from_raw_parts(
                &cmd as *const _ as *const u8,
                core::mem::size_of::<MapBlob>(),
            )
        };
        let resp = self.submit_checked(bytes, None, 64, false, VIRTIO_GPU_RESP_OK_MAP_INFO)?;
        let ty = u32::from_le_bytes(resp.get(0..4).ok_or(())?.try_into().map_err(|_| ())?);
        if ty != VIRTIO_GPU_RESP_OK_MAP_INFO {
            crate::kenv::pci::serial_debug("[GPU] MAP_BLOB: wrong response type resp=");
            crate::kenv::pci::serial_debug_hex(ty);
            crate::kenv::pci::serial_debug("\n");
            return Err(());
        }
        Ok(u32::from_le_bytes(
            resp.get(24..28).ok_or(())?.try_into().map_err(|_| ())?,
        ))
    }

    /// RESOURCE_UNREF — drop a host-side resource of any kind.
    fn resource_unref(&mut self, resource_id: u32) -> bool {
        #[repr(C, packed)]
        struct Unref {
            hdr: VirtioGpuCtrlHdr,
            resource_id: u32,
            padding: u32,
        }
        let cmd = Unref {
            hdr: self.dev().hdr_for(VirtioGpuCmd::ResourceUnref, 0),
            resource_id,
            padding: 0,
        };
        res_census_unref(resource_id);
        // Before the command and whatever becomes of it: the caller frees the pages next, and a device that was reset
        // by a sleep and is not set up again yet refuses it.
        self.dev().replay.forget(resource_id);
        let bytes = unsafe {
            core::slice::from_raw_parts(
                &cmd as *const _ as *const u8,
                core::mem::size_of::<Unref>(),
            )
        };
        self.submit_checked(bytes, None, 64, false, VIRTIO_GPU_RESP_OK_NODATA)
            .is_ok()
    }

    /// RESOURCE_UNMAP_BLOB — retract a host-visible blob from the shared-memory
    /// window.  `struct virtio_gpu_resource_unmap_blob { hdr; le32 resource_id;
    /// le32 padding; }`, answered with a plain OK_NODATA.  Must precede
    /// RESOURCE_UNREF for a mapped blob, and must precede any re-map of the same
    /// resource: the host tracks one window sub-region per resource and refuses a
    /// second map of an already-mapped one.
    fn resource_unmap_blob(&mut self, resource_id: u32) -> bool {
        #[repr(C, packed)]
        struct UnmapBlob {
            hdr: VirtioGpuCtrlHdr,
            resource_id: u32,
            padding: u32,
        }
        let cmd = UnmapBlob {
            hdr: self.dev().hdr_for(VirtioGpuCmd::ResourceUnmapBlob, 0),
            resource_id,
            padding: 0,
        };
        let bytes = unsafe {
            core::slice::from_raw_parts(
                &cmd as *const _ as *const u8,
                core::mem::size_of::<UnmapBlob>(),
            )
        };
        self.submit_checked(bytes, None, 64, false, VIRTIO_GPU_RESP_OK_NODATA)
            .is_ok()
    }
    /// Walk the host's capset table looking for `capset_id`, returning
    /// `(max_version, max_size)`.
    ///
    /// The table is indexed by slot, not by id, so finding Venus means issuing
    /// GET_CAPSET_INFO for each of `num_capsets` slots and comparing the id that
    /// comes back.  A `None` here is itself the answer to "does the host's
    /// virglrenderer expose Venus at all".
    fn find_capset(&mut self, capset_id: u32) -> Option<(u32, u32)> {
        let n = self.dev().num_capsets();
        for i in 0..n.min(16) {
            if let Ok((id, max_version, max_size)) = self.get_capset_info(i) {
                if id == capset_id {
                    return Some((max_version, max_size));
                }
            }
        }
        None
    }

}

impl GpuSync for VirtioGpuDevice {
    #[inline]
    fn dev(&mut self) -> &mut VirtioGpuDevice { self }
    fn submit(&mut self, head: &[u8], payload: Option<&[u8]>, resp_capacity: usize, fenced: bool)
        -> Result<Vec<u8>, ()>
    {
        self.submit_locked(head, payload, resp_capacity, fenced)
    }
}

/// `VIRTIO_GPU`, held — except across the host round trip of a synchronous
/// command, which it waits out with the lock released (`GpuSync`). Derefs to
/// the device for everything else. Obtain with `lock_gpu`, which returns
/// `None` when there is no device.
pub struct GpuLocked {
    guard: Option<GpuGuard>,
}

/// Lock the device for a caller that may issue synchronous commands; see
/// `GpuLocked`.
#[track_caller]
pub fn lock_gpu() -> Option<GpuLocked> {
    let g = VIRTIO_GPU.lock();
    if g.is_none() { return None; }
    Some(GpuLocked { guard: Some(g) })
}

impl core::ops::Deref for GpuLocked {
    type Target = VirtioGpuDevice;
    #[inline]
    fn deref(&self) -> &VirtioGpuDevice {
        // Only `GpuSync::submit` empties `guard`, and refills it before return.
        self.guard.as_ref().and_then(|g| g.as_ref()).expect("GpuLocked: device lock not held")
    }
}
impl core::ops::DerefMut for GpuLocked {
    #[inline]
    fn deref_mut(&mut self) -> &mut VirtioGpuDevice {
        self.guard.as_mut().and_then(|g| g.as_mut()).expect("GpuLocked: device lock not held")
    }
}

impl GpuSync for GpuLocked {
    #[inline]
    fn dev(&mut self) -> &mut VirtioGpuDevice { self }
    fn submit(&mut self, head: &[u8], payload: Option<&[u8]>, resp_capacity: usize, fenced: bool)
        -> Result<Vec<u8>, ()>
    {
        let (head_idx, hdr_type) = self.dev().submit_begin(head, payload, resp_capacity, fenced)?;
        let t0 = crate::kenv::sched::monotonic_us();
        CTRLQ_UNLOCKED_WAITS.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
        // No reference into the device survives this: `self` is borrowed
        // mutably for the whole call, so dropping the guard is sound.
        self.guard = None;
        let done = wait_sync_unlocked(head_idx, hdr_type);
        self.guard = Some(VIRTIO_GPU.lock());
        self.dev().submit_finish(head_idx, done, hdr_type, t0)
    }
}

pub static VIRTIO_GPU: GpuMutex =
    GpuMutex(crate::kenv::sched::lockwatch::TrackedMutex::new(crate::kenv::sched::lockwatch::L_VIRTIO_GPU, None));

/// `VIRTIO_GPU`: a `TrackedMutex` whose guard, once the lock is RELEASED,
/// finishes the completion work an interrupt could not (design venusasync
/// part B; Linux's `dequeue_ctrlq` takes the lock in process context so a
/// completion is never lost, here the unlocking task plays that part).
pub struct GpuMutex(crate::kenv::sched::lockwatch::TrackedMutex<Option<VirtioGpuDevice>>);

pub struct GpuGuard {
    g: core::mem::ManuallyDrop<crate::kenv::sched::lockwatch::TrackedGuard<'static, Option<VirtioGpuDevice>>>,
    /// Set by `ctrlq_tick_once`, whose caller drains in a loop.
    nodrain: bool,
}

/// Set (SeqCst RMW) by the completion ISR BEFORE it tries the lock; cleared
/// by whoever then reaps. A holder that releases after the ISR's failed
/// try_lock therefore sees it in `GpuGuard::drop`.
static CTRLQ_IRQ_DEFERRED: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);
/// Completions paid by an unlocking task instead of the 100 Hz tick.
pub static CTRLQ_UNLOCK_DRAINS: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

impl GpuMutex {
    #[track_caller]
    #[inline]
    pub fn lock(&'static self) -> GpuGuard {
        GpuGuard { g: core::mem::ManuallyDrop::new(self.0.lock()), nodrain: false }
    }
    #[inline]
    #[track_caller]
    pub fn try_lock(&'static self) -> Option<GpuGuard> {
        self.0.try_lock().map(|g| GpuGuard { g: core::mem::ManuallyDrop::new(g), nodrain: false })
    }
}

impl core::ops::Deref for GpuGuard {
    type Target = Option<VirtioGpuDevice>;
    #[inline]
    fn deref(&self) -> &Self::Target { &**self.g }
}
impl core::ops::DerefMut for GpuGuard {
    #[inline]
    fn deref_mut(&mut self) -> &mut Self::Target { &mut **self.g }
}

impl Drop for GpuGuard {
    fn drop(&mut self) {
        // SAFETY: dropped exactly once, here.
        unsafe { core::mem::ManuallyDrop::drop(&mut self.g); }
        // Lock released. Order the release before the flag read (store-buffer
        // pattern against `ctrlq_tick_isr`'s flag set before its try_lock).
        core::sync::atomic::fence(core::sync::atomic::Ordering::SeqCst);
        if !self.nodrain { ctrlq_drain(); }
    }
}

/// Whether the host negotiated `VIRTIO_GPU_F_VIRGL`, readable without taking
/// [`VIRTIO_GPU`].
///
/// Exists for `DRM_IOCTL_VERSION`, which must answer with a *different driver
/// name* depending on it: Mesa's DRI loader picks the gallium driver by that
/// string, so `virtio_gpu` routes it to virgl and anything else falls through
/// to the software backend. Reporting `virtio_gpu` unconditionally would send
/// GBM/EGL down the virgl path on a plain `virtio-vga` with no 3D at all,
/// breaking the software desktop that is otherwise fine — so the identity has
/// to track the device we actually got.
pub static VIRGL_NEGOTIATED: core::sync::atomic::AtomicBool =
    core::sync::atomic::AtomicBool::new(false);

/// True when this guest's virtio-gpu negotiated virgl, i.e. host 3D is real.
pub fn virgl_negotiated() -> bool {
    VIRGL_NEGOTIATED.load(core::sync::atomic::Ordering::Relaxed)
}

/// Host resource ids whose content the HOST renders (virgl 3D resources), so a
/// present must never TRANSFER_TO_HOST_2D over them. Small and leaf-locked:
/// taken inside `flush()` with VIRTIO_GPU already held, never the other way.
// ── Host resource census (diagnostic) ────────────────────────────────────────
// Every resource the host was asked to create and not yet asked to unref, with
// an estimated size, so a guest-side leak of host GPU memory shows up as a
// `[GPURES]` line on the serial console at every new high-water mark that is a
// multiple of 256 live resources (a steady desktop + 1080p video sits at
// ~200-250). `RES_CENSUS_PERIODIC` adds one line per 10 s while resources are
// being created, for watching churn.
const RES_CENSUS_PERIODIC: bool = false;
static RES_CENSUS: spin::Mutex<alloc::collections::BTreeMap<u32, u64>> =
    spin::Mutex::new(alloc::collections::BTreeMap::new());
static RES_CREATED: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
static RES_UNREFD: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
static RES_BYTES: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
static RES_PEAK: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
static RES_LAST_LOG_US: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

/// Live host resources and their estimated bytes.
pub fn res_census() -> (u64, u64, u64, u64) {
    use core::sync::atomic::Ordering::Relaxed;
    let live = RES_CENSUS.lock().len() as u64;
    (live, RES_BYTES.load(Relaxed), RES_CREATED.load(Relaxed), RES_UNREFD.load(Relaxed))
}

fn res_census_create(id: u32, bytes: u64) {
    use core::sync::atomic::Ordering::Relaxed;
    let live = {
        let mut m = RES_CENSUS.lock();
        if let Some(old) = m.insert(id, bytes) { RES_BYTES.fetch_sub(old, Relaxed); }
        m.len() as u64
    };
    RES_BYTES.fetch_add(bytes, Relaxed);
    RES_CREATED.fetch_add(1, Relaxed);
    let peak_mark = live > RES_PEAK.load(Relaxed) && live % 256 == 0;
    if live > RES_PEAK.load(Relaxed) { RES_PEAK.store(live, Relaxed); }
    let now = crate::kenv::sched::monotonic_us();
    let last = RES_LAST_LOG_US.load(Relaxed);
    if peak_mark || (RES_CENSUS_PERIODIC && now.saturating_sub(last) >= 10_000_000) {
        RES_LAST_LOG_US.store(now, Relaxed);
        res_census_log();
    }
}

fn res_census_unref(id: u32) {
    use core::sync::atomic::Ordering::Relaxed;
    if let Some(b) = RES_CENSUS.lock().remove(&id) { RES_BYTES.fetch_sub(b, Relaxed); }
    RES_UNREFD.fetch_add(1, Relaxed);
}

pub fn res_census_log() {
    let (live, bytes, created, unrefd) = res_census();
    crate::kenv::pci::serial_debug("[GPURES] live=");
    crate::kenv::pci::serial_debug_dec(live);
    crate::kenv::pci::serial_debug(" est_mib=");
    crate::kenv::pci::serial_debug_dec(bytes >> 20);
    crate::kenv::pci::serial_debug(" created=");
    crate::kenv::pci::serial_debug_dec(created);
    crate::kenv::pci::serial_debug(" unref=");
    crate::kenv::pci::serial_debug_dec(unrefd);
    crate::kenv::pci::serial_debug("\n");
}

// IRQ-safe: read from the flip/fence service that runs in the tick (and from the
// panic flush when the panic is raised in IRQ context).
static HOST_RENDERED: crate::kenv::sched::ksync::KSpinLock<Vec<u32>> = crate::kenv::sched::ksync::KSpinLock::new(Vec::new());

pub fn mark_host_rendered(res_id: u32) {
    let mut v = HOST_RENDERED.lock();
    if !v.contains(&res_id) { v.push(res_id); }
}

pub fn unmark_host_rendered(res_id: u32) {
    HOST_RENDERED.lock().retain(|r| *r != res_id);
}

pub fn is_host_rendered(res_id: u32) -> bool {
    HOST_RENDERED.lock().contains(&res_id)
}

/// True when a virtio-gpu device was probed (false on boards whose KMS is
/// another driver, e.g. the Pi 5 with v3d/pi_kms).
pub fn present() -> bool {
    VIRTIO_GPU.lock().is_some()
}

static SLEEP: pm::SleepOps =
    pm::SleepOps { name: "virtio-gpu", phase: pm::pm_phase::GPU, suspend: sleep_suspend, resume: sleep_resume };

/// Give the host half a second to answer what it has; the setup is saved either way.
fn sleep_suspend() -> Result<&'static str, &'static str> {
    let end = crate::kenv::sched::monotonic_us() + 500_000;
    loop {
        let mut g = VIRTIO_GPU.lock();
        let Some(gpu) = g.as_mut() else { return Ok("no device") };
        if gpu.ctrlq_reap(true) { task_reap_event(); }
        let busy = gpu.inflight.iter().any(|e| e.is_some());
        if !busy || crate::kenv::sched::monotonic_us() >= end {
            let cfg = gpu.common_cfg as usize;
            if gpu.asleep.is_none() { gpu.asleep = Some(unsafe { VirtioState::save(cfg) }); }
            ASLEEP_CFG.store(cfg, core::sync::atomic::Ordering::Release);
            return Ok(if busy { "commands in flight" } else { "quiet" });
        }
        drop(g);
        crate::kenv::sched::kthread::msleep(1);
    }
}

fn sleep_resume() -> Result<&'static str, &'static str> {
    let mut g = VIRTIO_GPU.lock();
    let Some(gpu) = g.as_mut() else { return Ok("no device") };
    let Some(s) = gpu.asleep else { return Ok("was not asleep") };
    if !sleep_lost() {
        gpu.asleep = None;
        ASLEEP_CFG.store(0, core::sync::atomic::Ordering::Release);
        return Ok("state kept");
    }
    // On an error the commands go on failing at once: `ASLEEP_CFG` stays.
    let Ok(all) = gpu.set_up_again(&s) else { return Err("the device does not take its setup back") };
    gpu.asleep = None;
    if all { Ok("set up again after a reset") } else { Err("running again, but not every resource could be made again") }
}

pub fn init() {
    // CONFIG_VIRTIO_GPU=n: never probe; VIRTIO_GPU stays None and the DRM /
    // KMS layers fall back as on a machine without the device.
    if !(cfg!(feature = "virtio-gpu") || crate::kenv::IN_KMOD) { return; }
    let mut gpu = VIRTIO_GPU.lock();
    // Idempotent: only probe/reset the device the first time.  A second
    // `VirtioGpuDevice::new()` would write `device_status = 0` (a full device
    // reset) on a GPU that the early boot console has already configured,
    // destroying its resources and scanout and wedging the control queue.
    if gpu.is_none() {
        *gpu = VirtioGpuDevice::new();
        if gpu.is_some() { pm::register_sleep(&SLEEP); }
    }
}

/// Upload a 64x64 BGRA cursor image and show it at `(x, y)`.
pub fn cursor_update(pixels: &[u8], hot_x: u32, hot_y: u32, x: u32, y: u32) -> bool {
    let mut guard = VIRTIO_GPU.lock();
    match guard.as_mut() {
        Some(gpu) => gpu.cursor_update(pixels, hot_x, hot_y, x, y),
        None => false,
    }
}

/// Reposition the hardware cursor.  Costs no pixel traffic.
pub fn cursor_move(x: u32, y: u32) -> bool {
    let mut guard = VIRTIO_GPU.lock();
    match guard.as_mut() {
        Some(gpu) => gpu.cursor_move(x, y),
        None => false,
    }
}

/// Hide the hardware cursor.
pub fn cursor_hide() -> bool {
    let mut guard = VIRTIO_GPU.lock();
    match guard.as_mut() {
        Some(gpu) => gpu.cursor_hide(),
        None => false,
    }
}

/// Stage-0 gate: prove the cursor queue exists, accepts an UPDATE_CURSOR with a
/// real image and a MOVE_CURSOR, and that the host consumes both.  Draws a
/// magenta-bordered arrow-ish block so it is unmistakable on screen.
///
/// Reports the outcome on the serial console and returns whether the queue
/// drained.  Only called when `CURSOR_DEBUG` is set.
pub fn cursor_selftest() -> bool {
    // Run once: the console-framebuffer path (AArch64 boot) and KMS/DRM init
    // (both arches, when a compositor opens the card) both call this.
    static RAN: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);
    if RAN.swap(true, core::sync::atomic::Ordering::SeqCst) {
        return true;
    }

    // Build the image straight into the cursor backing — a 16 KiB array would
    // not fit comfortably on the kernel stack.
    let mut guard = VIRTIO_GPU.lock();
    let ok_init = match guard.as_mut() {
        Some(gpu) => {
            if gpu.cursor_init() {
                unsafe {
                    let p = gpu.cursor_virt as *mut u8;
                    for row in 0..CURSOR_H as usize {
                        for col in 0..CURSOR_W as usize {
                            // Filled right triangle: opaque magenta, else clear.
                            let inside = col <= row && col < 40 && row < 56;
                            let i = (row * CURSOR_W as usize + col) * 4;
                            let px = if inside { [0xFFu8, 0x00, 0xFF, 0xFF] } else { [0; 4] };
                            core::ptr::copy_nonoverlapping(px.as_ptr(), p.add(i), 4);
                        }
                    }
                }
                true
            } else {
                false
            }
        }
        None => false,
    };
    drop(guard);
    if !ok_init {
        cdebug("[GPU] cursor selftest init=FAIL\n");
        return false;
    }

    // The pattern is already in the backing, so present it in place rather
    // than copying it through a staging buffer.
    let ok_update = {
        let mut guard = VIRTIO_GPU.lock();
        match guard.as_mut() {
            Some(gpu) => gpu.cursor_present(0, 0, 200, 200),
            None => false,
        }
    };
    let ok_move = cursor_move(320, 240);

    let mut guard = VIRTIO_GPU.lock();
    let drained = match guard.as_mut() {
        Some(gpu) => {
            // Give the host a moment to consume the two commands.
            let mut spins = 2_000_000u32;
            while !gpu.cursor_queue_drained() && spins > 0 {
                core::hint::spin_loop();
                spins -= 1;
            }
            gpu.cursor_queue_drained()
        }
        None => false,
    };
    drop(guard);

    cdebug("[GPU] cursor selftest update=");
    cdebug(if ok_update { "ok" } else { "FAIL" });
    cdebug(" move=");
    cdebug(if ok_move { "ok" } else { "FAIL" });
    cdebug(" drained=");
    cdebug(if drained { "ok" } else { "FAIL" });
    cdebug("\n");
    ok_update && ok_move && drained
}

/// KMS console bind (moved from `kms.rs`): reuse or create the RAM-backed
/// console scanout on resource 1. Returns whether a device was present; the
/// mode is written through `out_w`/`out_h` when the bind changed it.
pub fn console_bind(out_w: &mut u32, out_h: &mut u32) -> bool {
    let mut found = false;
    if let Some(gpu) = &mut *VIRTIO_GPU.lock() {
        found = true;
        crate::kenv::pci::rdebug("[KMS] VirtIO GPU available\n");

        if gpu.scanout_configured() {
            // The early boot console (direct-boot path) already brought up
            // the VirtIO GPU and bound a RAM-backed surface to resource 1 as
            // scanout 0.  BOOT_FB and the kernel console already target that
            // surface, so re-creating resource 1 here is both unnecessary and
            // harmful: the host rejects the duplicate resource and the device
            // reset wedges the control queue.  Reuse the existing scanout and
            // only report its mode.
            if let Some((_phys, width, height, _pitch)) = crate::kenv::fb::get_hardware_fb_info() {
                *out_w = width;
                *out_h = height;
            }
            crate::kenv::pci::rdebug("[KMS] Reusing existing VirtIO GPU console scanout\n");
        } else if let Some((limine_phys, width, height, _pitch)) = crate::kenv::fb::get_hardware_fb_info() {
            crate::kenv::pci::rdebug("[KMS] Limine FB at phys=");
            crate::kenv::pci::rdebug_hex(limine_phys as u32);
            crate::kenv::pci::rdebug(" ");
            crate::kenv::pci::rdebug_hex(width);
            crate::kenv::pci::rdebug("x");
            crate::kenv::pci::rdebug_hex(height);
            crate::kenv::pci::rdebug("\n");

            let fb_bytes = (width as usize) * (height as usize) * 4;

            // VirtIO GPU RESOURCE_ATTACH_BACKING requires guest physical pages in
            // regular RAM — it cannot DMA from device MMIO/VRAM.  With virtio-vga,
            // OVMF's GOP framebuffer often lives in the VirtIO VGA VRAM BAR, so
            // directly backing resource 1 with that address causes TRANSFER_TO_HOST_2D
            // to read zeroes and the scanout goes black the instant SET_SCANOUT fires.
            //
            // Allocate a fresh RAM buffer instead.  Copy existing Limine FB content
            // so the boot console history is preserved across the DRM handoff.
            let pages  = (fb_bytes + 4095) >> 12;
            let order  = (usize::BITS - pages.leading_zeros()) as usize; // ceil_log2
            let order  = order.min(crate::kenv::mm::buddy::MAX_ORDER - 1);

            if let Some(ram_phys) = crate::kenv::mm::buddy::alloc(order) {
                let ram_virt = crate::kenv::mm::phys_to_virt(ram_phys) as *mut u8;

                // Copy Limine FB → new RAM buffer (preserves pre-DRM console text)
                unsafe {
                    let src = crate::kenv::mm::phys_to_virt(limine_phys as usize) as *const u8;
                    core::ptr::copy_nonoverlapping(src, ram_virt, fb_bytes);
                }

                crate::kenv::pci::rdebug("[KMS] RAM-backed FB at phys=");
                crate::kenv::pci::rdebug_hex(ram_phys as u32);
                crate::kenv::pci::rdebug("\n");

                // Back resource 1 with the new RAM buffer and set it as the scanout
                gpu.create_resource_2d(1, width, height);
                gpu.attach_backing(1, ram_phys as u64, fb_bytes as u32);
                gpu.set_scanout(1, width, height);
                gpu.flush(1, 0, 0, width, height);

                // Redirect BOOT_FB and the kernel console to the RAM buffer so that
                // perform_software_scaling() and fb_flush() both target the same surface
                // that VirtIO GPU is reading.
                // And the VFS with it, or /dev/fb0 and the DRM mmap token keep
                // naming the bootloader's framebuffer — the surface nothing
                // writes to any more. On x86_64 that made reads of /dev/fb0
                // return a frozen snapshot of the boot console forever.
                crate::kenv::fb::attach_console(ram_phys as u64, ram_virt as usize, width, height);

                *out_w = width;
                *out_h = height;
                crate::kenv::pci::rdebug("[KMS] Resource 1 configured with RAM backing\n");
            } else {
                // Out of contiguous RAM — fall back to Limine FB address.
                // May produce a black scanout on virtio-vga but won't crash.
                crate::kenv::pci::rdebug("[KMS] RAM alloc failed, falling back to Limine FB\n");
                gpu.create_resource_2d(1, width, height);
                gpu.attach_backing(1, limine_phys, fb_bytes as u32);
                gpu.set_scanout(1, width, height);
                gpu.flush(1, 0, 0, width, height);
                *out_w = width;
                *out_h = height;
            }
        } else {
            crate::kenv::pci::rdebug("[KMS] No Limine FB — running without console surface\n");
        }
    }
    found
}

/// Bring up the VirtIO GPU and create a scanout-backed framebuffer in guest RAM.
///
/// Used when the bootloader does not hand the kernel a linear framebuffer.  On
/// AArch64 QEMU uses `virtio-gpu-pci`, which — unlike x86 `virtio-vga` — exposes
/// no VGA/GOP-compatible linear framebuffer, so Limine reports no framebuffer at
/// all and the early console has no surface to draw on.
///
/// We allocate a guest-RAM surface, attach it to resource 1, and set it as
/// scanout 0.  Resource 1 is the same id `fb_flush()` transfers/flushes on every
/// console character, so once this succeeds the kernel console renders on the
/// host display.
///
/// The mode is taken from the host's preferred scanout (GET_DISPLAY_INFO);
/// `default_width`/`default_height` are used only if that query fails.
///
/// Returns `(phys, virt, width, height, pitch_bytes)` of the new framebuffer, or
/// `None` if no VirtIO GPU is present or device setup fails.  The width/height
/// reflect the mode actually programmed, which may differ from the defaults.
pub fn setup_console_framebuffer(default_width: u32, default_height: u32) -> Option<(u64, usize, u32, u32, u32)> {
    init();

    let mut guard = VIRTIO_GPU.lock();
    let gpu = guard.as_mut()?;

    if let Some(e) = gpu.get_edid(0) { *PRIMARY_EDID.lock() = Some(e); }

    // Prefer the display's reported mode; fall back to the caller's default.
    let (width, height) = match gpu.get_display_info() {
        Some((w, h)) => {
            crate::kenv::pci::rdebug("[GPU] Preferred display mode ");
            crate::kenv::pci::rdebug_hex(w);
            crate::kenv::pci::rdebug("x");
            crate::kenv::pci::rdebug_hex(h);
            crate::kenv::pci::rdebug("\n");
            (w, h)
        }
        None => {
            crate::kenv::pci::rdebug("[GPU] GET_DISPLAY_INFO unavailable; using default mode\n");
            (default_width, default_height)
        }
    };

    let pitch = width * 4;
    let fb_bytes = pitch as usize * height as usize;

    // Smallest buddy order that covers the surface (ceil_log2 of the page count).
    let pages = (fb_bytes + 4095) >> 12;
    let order = (usize::BITS - pages.leading_zeros()) as usize;
    let order = order.min(crate::kenv::mm::buddy::MAX_ORDER - 1);

    let phys = crate::kenv::mm::buddy::alloc(order)?;
    let virt = crate::kenv::mm::phys_to_virt(phys);

    // Start on a clean (black) surface.
    unsafe { core::ptr::write_bytes(virt as *mut u8, 0, fb_bytes); }

    if !gpu.create_resource_2d(1, width, height) {
        crate::kenv::pci::rdebug("[GPU] create_resource_2d failed\n");
        return None;
    }
    if !gpu.attach_backing(1, phys as u64, fb_bytes as u32) {
        crate::kenv::pci::rdebug("[GPU] attach_backing failed\n");
        return None;
    }
    if !gpu.set_scanout(1, width, height) {
        crate::kenv::pci::rdebug("[GPU] set_scanout failed\n");
        return None;
    }
    gpu.flush(1, 0, 0, width, height);
    drop(guard);

    // Stage-0 gate for the hardware cursor.  Takes the device lock itself, so
    // it must run after the guard above is released.
    if CURSOR_DEBUG {
        cursor_selftest();
    }

    Some((phys as u64, virt, width, height, pitch))
}

/// Count of fences ever retired ahead of an older one: part of the DRM tick
/// backstop's change detector, so a retired-ahead fence whose wake failed is
/// re-woken even while the floor is stalled.
pub fn fences_retired_ahead() -> u64 {
    FENCES_RETIRED_AHEAD.load(core::sync::atomic::Ordering::Relaxed)
}
