//! USB mass storage as block devices: the glue between the xHCI driver's
//! bulk-only transports (`usb_hcd::mass_storage_devices`), the BOT/SCSI
//! class driver (`usb::msc::ScsiDisk`) and the block registry
//! (`blkdev::register`).
//!
//! [`init`] takes every bulk-only interface the xHCI driver configured, brings
//! the SCSI unit up (TEST UNIT READY / READ CAPACITY / MODE SENSE), and
//! registers it as `sdX`; the registry then scans its partition table, so a
//! stick shows up as `sda`, `sda1`, `sda2`… and `/dev/root` can resolve to it.
//!
//! [`init`] must run in task context after `blkdev::init()` and
//! `usb_hcd::init()`: `ScsiDisk::init` sleeps between TEST UNIT READY attempts
//! (up to ~10 s per LUN that never becomes ready).
//!
//! I/O runs in syscall/fault context (f2fs, the VFS block layer) with IRQs
//! masked, or in a kernel thread (the klog flusher). Two cases (lane fsio):
//!   * the caller may sleep (`sched::irqctx::can_sleep`: it holds only
//!     sleeping locks such as `F2FS_MOUNTS`): waiters for the disk park, and
//!     the xHCI poll hook (`usb_hcd::relax`) spins for a short budget and then
//!     parks between polls, so a long command (hundreds of milliseconds for a
//!     small write on a cheap stick) does not keep a CPU busy;
//!   * it may not (it holds a spinlock, a tracked lock, or has preemption
//!     off): the request runs inside an [`IoWindow`] (preemption disabled) and
//!     the poll hook spins with periodic `irq_window`s instead of yielding —
//!     the tick, tick hooks and poll deadlines stay alive, no lock is parked.
//!     This is the old contract (virtio-blk's spin wait, virtio-gpu's
//!     `SpinWindow`); yielding there deadlocked the first USB-root boot.
//!
//! Locking: `BlockDevice` methods take `&self` and may be called from several
//! CPUs; `ScsiDisk` needs `&mut`, so each disk sits behind its own sleeping
//! `KMutex`, held for one request's command sequence only.
//!
//! Reads first (lane nostall, reworked in lane readfirst): the disk lock has
//! two queue classes (`sched::ksync::LockClass`). A read queues AHEAD of every
//! queued write or flush (`LockClass::Prio`); writes queue in arrival order
//! among themselves (`Fifo`). A cheap stick needs 0.25-1.1 s for a write
//! that lands outside its open allocation units (nvrm-boot16: 152 writes of
//! >= 1 s, quantum ~1.07 s) and a few milliseconds per read, and the reads are
//! what somebody is waiting on — a page fault, a path lookup — while the
//! writes are background write-back (f2fs checkpoints, the klog flusher). So a
//! read waits for the one write command already on the wire (plus the reads
//! queued before it), never for the writes queued behind that one. The old
//! scheme (a writer parked before queueing while a read was waiting) could
//! not help a read that arrived after the writer had queued, and did nothing
//! for writers that may not sleep (nvrm-boot16's 3574 ms freeze: 2135 ms of
//! lock wait behind two queued 1 s writes).
//!
//!   * Starvation bound: a queued write lets at most `READ_BYPASS_MAX` reads
//!     overtake it; after that new reads queue behind it.
//!   * A sleepable write longer than one SCSI command (`MAX_CHUNK_BYTES`)
//!     hands the disk to waiting reads between its commands and re-queues
//!     ahead of the other writes (`LockClass::Resume`), so a read waits for at
//!     most one command, not one multi-command request.
//!   * Ordering: a read never overtakes a write to an overlapping LBA range.
//!     Every write registers its range before it queues (`pending`); a read
//!     whose range overlaps a registered write waits for that write to finish
//!     before it queues (a read issued after a write was issued sees it). Reads
//!     and writes of one task are synchronous, so they never reorder anyway;
//!     writes keep their order among themselves, and SYNCHRONIZE CACHE is a
//!     write-class request (it never overtakes a queued write).
//!   * Waiters that may not sleep queue too (they spin on their queue entry
//!     instead of parking), so they keep their place in the order.
//!   * `usbms.wryield=0` on the kernel command line turns all of this off
//!     (one FIFO queue, whole requests): the A/B knob for the PC.
//!
//! Errors: every class-driver failure becomes `BlkErr::Io` (after the class
//! driver's own retry ladder, reset recovery included), bad arguments become
//! `BadBuffer`/`OutOfRange`. Each USB transfer has a deadline (5 s, 30 s for
//! SYNCHRONIZE CACHE), so a dead or unplugged stick yields EIO, never a hang.
//!
//! Diagnostics: [`stats_report`] prints one `[usbms]` line per busy disk
//! (command counts, bytes, per-command latency avg/max and histogram, device
//! busy %, disk-lock waits split by reads and writes), plus the three tasks
//! that spent the longest blocked on a disk lock, every 5 s from the kernel's
//! I/O statistics thread. A single wait of `IOWAIT_REPORT_NS` (300 ms) or more
//! prints an `[IOWAIT]` line (rate-limited) naming the waiter, what was on
//! the wire when it started waiting and how many writes and reads went first.

use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicU8, AtomicUsize, Ordering};

use sched::ksync::{KMutex, KMutexGuard, KSpinLock, LockClass};
use usb::msc::{MscErr, ScsiDisk};

use crate::blkdev::{self, BlkErr, BlockDevice};
use crate::blockdev::{WRITE_FUA, WRITE_PREFLUSH};
use crate::pci::{serial_debug, serial_debug_dec as log_dec};
use crate::usb_hcd::{BulkTransport, XhciBulk};

/// Sleep for `ms` milliseconds without burning the CPU: park on the
/// scheduler's timed wait channel until the deadline (the same mechanism
/// `nanosleep` uses), re-checking the clock after every wake. A no-op with
/// preemption disabled (see below).
fn delay_ms(ms: u32) {
    // A request in an `IoWindow` (may not sleep, preemption off) must not
    // stretch its time on the CPU: no back-off there.
    if sched::preempt_disabled() { return; }
    sleep_until(sched::monotonic_ns().saturating_add(ms as u64 * 1_000_000));
}

pub use crate::kenv::sleep_until;

// ── Emulated device latency (QEMU benchmarking) ────────────────────────────
//
// QEMU's usb-storage answers a command in microseconds; the PC's stick
// (13fe:4300) needs on the order of a millisecond per read command and,
// judging by the ~575 ms quantum of the lock waits in nvrm-boot7.log, far
// longer for a small write. `usbms.delay_us=N` adds N us to every read
// command and `usbms.wdelay_us=N` to every write command (both 0 by
// default), with the disk held, as a slow device holds the bus. Kernel
// command line, read once at init (`set_cmdline`).
static RDELAY_US: AtomicU64 = AtomicU64::new(0);
static WDELAY_US: AtomicU64 = AtomicU64::new(0);

// Allocation-unit merge model (lane readfirst). nvrm-boot16's writes are
// bimodal: ~4500 under 16 ms, ~790 at 0.25-1.1 s, 152 at >= 1 s with a
// quantum of ~1.07 s — what a cheap stick's controller does when a write
// lands outside the few allocation units it keeps open and it has to merge
// (copy) one. `usbms.au_kib=K usbms.au_open=N usbms.merge_us=M`: the disk is
// cut into K KiB units; a write to one of the N most recently written units
// costs `usbms.au_hit_us` (default 4000 us), any other one costs M us and
// becomes the most recent unit. Off unless `au_kib` and `merge_us` are set.
// E.g. `usbms.delay_us=1500 usbms.au_kib=4096 usbms.au_open=2
// usbms.merge_us=1000000` reproduces the PC's pattern in QEMU.
static AU_KIB: AtomicU64 = AtomicU64::new(0);
static AU_OPEN: AtomicU64 = AtomicU64::new(2);
static AU_MERGE_US: AtomicU64 = AtomicU64::new(0);
static AU_HIT_US: AtomicU64 = AtomicU64::new(4000);
/// Most open units the model tracks.
const AU_MAX_OPEN: usize = 16;

// Stall fault knob (test only, lane usbladder). `usbms.stall_lba=L
// usbms.stall_ms=N`: the first read/write request covering sector L opens an
// N ms window in which every bulk transfer waits out its deadline and times
// out (`usb::xhci::FAULT_STALL_UNTIL_NS`), so the retry ladder runs in the
// guest the way it does for a stick that stopped answering. One shot.
static STALL_LBA: AtomicU64 = AtomicU64::new(u64::MAX);
static STALL_MS: AtomicU64 = AtomicU64::new(0);
/// `usbms.stall_dump=1`: while the stall window is open, dump every task's
/// state (`sched::dump_tasks`) from the stalled reader's poll loop every 4 s,
/// so a shell that stops answering shows where it is parked.
static STALL_DUMP: AtomicBool = AtomicBool::new(false);
static STALL_DUMP_NEXT_NS: AtomicU64 = AtomicU64::new(0);
static STALL_DUMPS: AtomicU32 = AtomicU32::new(0);

/// Called from the USB poll loop; a no-op unless `usbms.stall_dump=1` and the
/// stall window is open.
pub fn stall_dump_tick() {
    if !STALL_DUMP.load(Ordering::Relaxed) { return; }
    let until = usb::xhci::FAULT_STALL_UNTIL_NS.load(Ordering::Relaxed);
    if until == 0 { return; }
    let now = sched::monotonic_ns();
    if now >= until || STALL_DUMPS.load(Ordering::Relaxed) >= 5 { return; }
    let next = STALL_DUMP_NEXT_NS.load(Ordering::Relaxed);
    if now < next { return; }
    if STALL_DUMP_NEXT_NS.compare_exchange(next, now + 4_000_000_000, Ordering::AcqRel, Ordering::Relaxed).is_err() { return; }
    STALL_DUMPS.fetch_add(1, Ordering::Relaxed);
    sched::dump_tasks();
}

fn maybe_arm_stall(lba: u64, nsec: u64) {
    let l = STALL_LBA.load(Ordering::Relaxed);
    if l == u64::MAX || l < lba || l >= lba.saturating_add(nsec.max(1)) { return; }
    if STALL_LBA.compare_exchange(l, u64::MAX, Ordering::AcqRel, Ordering::Relaxed).is_err() { return; }
    let ms = STALL_MS.load(Ordering::Relaxed);
    let now = sched::monotonic_ns();
    usb::xhci::FAULT_STALL_UNTIL_NS.store(now.saturating_add(ms * 1_000_000), Ordering::Relaxed);
    let line = alloc::format!("[USB-MSC] fault: stalling every bulk transfer for {} ms (sector {}, atomic={})\n",
                              ms, l, !sched::irqctx::can_sleep());
    extern "C" { fn serial_print(s: *const u8, len: usize); }
    unsafe { serial_print(line.as_ptr(), line.len()) };
}

/// Parse `usbms.*` options from the kernel command line. Call before `init`.
pub fn set_cmdline(cmdline: &str) {
    for tok in cmdline.split_ascii_whitespace() {
        if let Some(v) = tok.strip_prefix("usbms.delay_us=") {
            if let Ok(n) = v.parse::<u64>() { RDELAY_US.store(n, Ordering::Relaxed); }
        } else if let Some(v) = tok.strip_prefix("usbms.wdelay_us=") {
            if let Ok(n) = v.parse::<u64>() { WDELAY_US.store(n, Ordering::Relaxed); }
        } else if let Some(v) = tok.strip_prefix("usbms.au_kib=") {
            if let Ok(n) = v.parse::<u64>() { AU_KIB.store(n, Ordering::Relaxed); }
        } else if let Some(v) = tok.strip_prefix("usbms.au_open=") {
            if let Ok(n) = v.parse::<u64>() { AU_OPEN.store(n.clamp(1, AU_MAX_OPEN as u64), Ordering::Relaxed); }
        } else if let Some(v) = tok.strip_prefix("usbms.merge_us=") {
            if let Ok(n) = v.parse::<u64>() { AU_MERGE_US.store(n, Ordering::Relaxed); }
        } else if let Some(v) = tok.strip_prefix("usbms.stall_lba=") {
            if let Ok(n) = v.parse::<u64>() { STALL_LBA.store(n, Ordering::Relaxed); }
        } else if tok == "usbms.stall_dump=1" {
            STALL_DUMP.store(true, Ordering::Relaxed);
        } else if let Some(v) = tok.strip_prefix("usbms.stall_ms=") {
            if let Ok(n) = v.parse::<u64>() { STALL_MS.store(n, Ordering::Relaxed); }
        } else if let Some(v) = tok.strip_prefix("usbms.notready_ms=") {
            if let Ok(n) = v.parse::<u64>() {
                NOTREADY_UNTIL_NS.store(sched::monotonic_ns().saturating_add(n.saturating_mul(1_000_000)), Ordering::Relaxed);
            }
        } else if let Some(v) = tok.strip_prefix("usbms.au_hit_us=") {
            if let Ok(n) = v.parse::<u64>() { AU_HIT_US.store(n, Ordering::Relaxed); }
        }
    }
}

/// Wait `us` microseconds: parked when the caller may sleep, else a spin that
/// keeps the tick alive (the caller is inside an [`IoWindow`]).
fn emulate_latency(us: u64, sleepable: bool) {
    if us == 0 { return; }
    let deadline = sched::monotonic_ns().saturating_add(us * 1000);
    // Same wait policy as a real command's poll loop (`usb_hcd::relax`):
    // spin for the first 300 us, then (if allowed) park for 1/8 of the time
    // waited so far, so the emulation charges what a real device would.
    let t0 = sched::monotonic_ns();
    let mut spins = 0u32;
    loop {
        let now = sched::monotonic_ns();
        if now >= deadline { return; }
        let waited = now - t0;
        if sleepable && waited > 300_000 {
            sleep_until(deadline.min(now + (waited / 8).clamp(100_000, 2_000_000)));
            continue;
        }
        spins = spins.wrapping_add(1);
        if spins % 256 == 0 && sched::preempt_disabled() { sched::irq_window(); }
        core::hint::spin_loop();
    }
}

// ── Per-disk command statistics (`[usbms]` summary line) ───────────────────

/// Latency histogram bucket upper bounds, in microseconds (last = rest).
const HIST_US: [u64; 7] = [1_000, 4_000, 16_000, 64_000, 256_000, 1_024_000, u64::MAX];
const HIST_NAMES: [&str; 7] = ["<1ms", "<4ms", "<16ms", "<64ms", "<256ms", "<1s", ">=1s"];

struct DirStats {
    cmds: AtomicU64,
    bytes: AtomicU64,
    ns: AtomicU64,
    max_ns: AtomicU64,
    hist: [AtomicU32; 7],
}

impl DirStats {
    const fn new() -> Self {
        Self { cmds: AtomicU64::new(0), bytes: AtomicU64::new(0), ns: AtomicU64::new(0),
               max_ns: AtomicU64::new(0), hist: [const { AtomicU32::new(0) }; 7] }
    }
    /// One request of `bytes` that took `ns` and was issued as `cmds` SCSI
    /// commands; each command is charged `ns / cmds`.
    fn record(&self, cmds: u64, bytes: u64, ns: u64) {
        let cmds = cmds.max(1);
        let per = ns / cmds;
        self.cmds.fetch_add(cmds, Ordering::Relaxed);
        self.bytes.fetch_add(bytes, Ordering::Relaxed);
        self.ns.fetch_add(ns, Ordering::Relaxed);
        self.max_ns.fetch_max(per, Ordering::Relaxed);
        let us = per / 1000;
        let b = HIST_US.iter().position(|&lim| us < lim).unwrap_or(HIST_US.len() - 1);
        self.hist[b].fetch_add(cmds as u32, Ordering::Relaxed);
    }
    /// (cmds, bytes, ns, max per-command ns, histogram) since the last take.
    fn take(&self) -> (u64, u64, u64, u64, [u32; 7]) {
        let mut h = [0u32; 7];
        for (i, c) in self.hist.iter().enumerate() { h[i] = c.swap(0, Ordering::Relaxed); }
        (self.cmds.swap(0, Ordering::Relaxed), self.bytes.swap(0, Ordering::Relaxed),
         self.ns.swap(0, Ordering::Relaxed), self.max_ns.swap(0, Ordering::Relaxed), h)
    }
}

struct UsbDisk {
    /// Sleeping: a request holds it for one command sequence, milliseconds for
    /// a read on a USB 2.0 stick and possibly hundreds of milliseconds for a
    /// small write on a cheap one. Waiters park instead of spinning.
    disk: KMutex<ScsiDisk<XhciBulk>>,
    sector_size: u32,
    sectors: u64,
    read_only: bool,
    /// INQUIRY RMB (`BlockDevice::removable`).
    removable: bool,
    /// One "write refused" log line per disk, not one per block.
    warned_ro: AtomicBool,
    /// WRITE commands may carry FUA (MODE SENSE DPOFUA, not refused since).
    fua_ok: AtomicBool,
    /// UNMAP geometry (`usb-storage.discard=1` and the device announces it), and that the device refused it since.
    unmap: Option<crate::blockdev::DiscardLimits>,
    no_unmap: AtomicBool,
    /// `ScsiDisk::has_volatile_cache`, readable without the disk lock: false
    /// once the device refused SYNCHRONIZE CACHE.
    volatile_cache: AtomicBool,
    index: usize,
    rd: DirStats,
    wr: DirStats,
    /// Waits for `disk` since the last summary, by direction (flushes count
    /// as writes): number of contended acquisitions, total and longest (ns).
    rd_wait: WaitStats,
    wr_wait: WaitStats,
    /// Most write commands a read waited behind (the one on the wire
    /// included) since the last summary: 1 is the design goal.
    rd_wait_wr_ahead_max: AtomicU32,
    /// Waits >= `IOWAIT_REPORT_NS` since the last summary, and how many of
    /// them were not printed (rate limit).
    iowaits: AtomicU32,
    iowaits_quiet: AtomicU32,
    iowait_next_ns: AtomicU64,
    /// Lock holds completed, by direction (write = write command or flush):
    /// running counters, a waiter takes the difference.
    rd_done: AtomicU64,
    wr_done: AtomicU64,
    /// Reads waiting for `disk` right now (a long write hands off to them).
    readers_waiting: AtomicU32,
    /// Reads that waited for an overlapping write first, write hand-offs
    /// to waiting reads, requests that ran in a context that could not sleep,
    /// since the last summary.
    overlap_waits: AtomicU32,
    handoffs: AtomicU32,
    nosleep: AtomicU32,
    /// Write ranges registered but not finished (reads must not overtake).
    pending: KSpinLock<Pending>,
    /// AU model: most recently written units first (`u64::MAX` = empty),
    /// touched only with `disk` held; merges since the last summary.
    au_lru: [AtomicU64; AU_MAX_OPEN],
    au_merges: AtomicU32,
    /// The request in flight (hung-task reports, lane loginhang): op
    /// (`OP_*`, 0 = idle), start time, LBA, length, issuing pid.
    inflight_op: AtomicU8,
    inflight_t0: AtomicU64,
    inflight_lba: AtomicU64,
    inflight_bytes: AtomicU32,
    inflight_pid: AtomicU32,
    /// Unplugged (lane usbunplug): every request fails at once. The object
    /// lives until the last request on it has returned.
    gone: AtomicBool,
    /// Registry index of the whole disk (`usize::MAX` before registration).
    blk_idx: AtomicUsize,
    /// (xHCI bus, root port) the device hangs off.
    bus: u8,
    /// xHCI slot id (unique per device, also behind hubs).
    slot: u8,
    /// `BlockDevice::sys_parent`: the interface's directory below /sys/devices (`sysfs_server::devtree`).
    sys_parent: alloc::string::String,
    vendor: alloc::string::String,
    model: alloc::string::String,
}

/// `usb-storage.fua=0` on the kernel command line disables FUA on every stick (write +
/// SYNCHRONIZE CACHE instead). Read once per probe.
fn fua_disabled() -> bool {
    crate::nvidia_probe::cmdline_opt("usb-storage.fua").map_or(false, |v| v == 0)
}

/// `usbms.wryield=0` on the kernel command line turns reads-first off (one
/// FIFO queue for the disk, whole requests, as before lane nostall): a
/// one-boot A/B on the PC (lane fwintegrity). Read once.
fn reads_first_enabled() -> bool {
    static STATE: AtomicU8 = AtomicU8::new(0); // 0 unknown, 1 on, 2 off
    match STATE.load(Ordering::Relaxed) {
        1 => true,
        2 => false,
        _ => {
            let on = crate::nvidia_probe::cmdline_opt("usbms.wryield").map_or(true, |v| v != 0);
            STATE.store(if on { 1 } else { 2 }, Ordering::Relaxed);
            on
        }
    }
}

/// Most reads that may overtake one queued write (`LockClass::Prio`):
/// a few milliseconds each, so a write is held back for ~0.1-0.3 s at most.
const READ_BYPASS_MAX: u16 = 64;

/// A disk-lock wait this long prints an `[IOWAIT]` line.
const IOWAIT_REPORT_NS: u64 = 300_000_000;
/// At most one `[IOWAIT]` line per disk per this long (each costs ~15 ms of
/// UART on the PC); the others are counted in the summary.
const IOWAIT_REPORT_GAP_NS: u64 = 1_000_000_000;

/// Contended lock acquisitions of one direction.
struct WaitStats { n: AtomicU32, ns: AtomicU64, max_ns: AtomicU64 }
impl WaitStats {
    const fn new() -> Self { Self { n: AtomicU32::new(0), ns: AtomicU64::new(0), max_ns: AtomicU64::new(0) } }
    fn record(&self, ns: u64) {
        self.n.fetch_add(1, Ordering::Relaxed);
        self.ns.fetch_add(ns, Ordering::Relaxed);
        self.max_ns.fetch_max(ns, Ordering::Relaxed);
    }
    /// (count, avg ms, max ms) since the last take.
    fn take(&self) -> (u32, u64, u64) {
        let n = self.n.swap(0, Ordering::Relaxed);
        let ns = self.ns.swap(0, Ordering::Relaxed);
        let max = self.max_ns.swap(0, Ordering::Relaxed);
        (n, ns / (n.max(1) as u64) / 1_000_000, max / 1_000_000)
    }
}

/// Write requests in progress: `[start, end)` LBA ranges. More than
/// `PENDING_SLOTS` at once count in `overflow`, which makes every read wait
/// as if it overlapped (correct, just conservative).
const PENDING_SLOTS: usize = 16;
struct Pending { start: [u64; PENDING_SLOTS], end: [u64; PENDING_SLOTS], used: u32, overflow: u32 }
impl Pending {
    const fn new() -> Self { Self { start: [0; PENDING_SLOTS], end: [0; PENDING_SLOTS], used: 0, overflow: 0 } }
    fn overlaps(&self, start: u64, end: u64) -> bool {
        if self.overflow != 0 { return true; }
        (0..PENDING_SLOTS).any(|i| self.used & (1 << i) != 0 && self.start[i] < end && start < self.end[i])
    }
}

/// What a long disk-lock wait saw, printed after the request (never with
/// the disk held: the UART is slow).
struct WaitNote {
    op: u8,
    lba: u64,
    bytes: usize,
    waited_ns: u64,
    wr_ahead: u64,
    rd_ahead: u64,
    /// The request on the wire when the wait began (op 0 = none).
    in_op: u8,
    in_lba: u64,
    in_bytes: u32,
    in_pid: u32,
    in_age_ns: u64,
}

/// ` (exe)` of `pid`, or ` (-)` when none is recorded (kernel threads,
/// init).
fn push_comm(s: &mut alloc::string::String, pid: u32) {
    let mut exe = [0u8; 64];
    let name = sched::task_brief(pid)
        .and_then(|b| sched::exe_path_try(b.tgid, &mut exe))
        .map(|n| core::str::from_utf8(&exe[..n]).unwrap_or("?"));
    let _ = core::fmt::Write::write_fmt(s, format_args!(" ({})", name.unwrap_or("-")));
}

fn op_name(op: u8) -> &'static str {
    match op { OP_READ => "READ", OP_WRITE => "WRITE", OP_FLUSH => "SYNCHRONIZE CACHE", OP_UNMAP => "UNMAP", _ => "none" }
}

const OP_READ: u8 = 1;
const OP_WRITE: u8 = 2;
const OP_FLUSH: u8 = 3;
const OP_UNMAP: u8 = 4;

/// One in-flight USB disk request, for the hung-task detector.
pub struct Inflight {
    pub disk: usize,
    pub op: &'static str,
    pub lba: u64,
    pub bytes: u32,
    pub age_ns: u64,
    pub pid: u32,
}

/// Every USB disk request in flight right now (lock-free snapshot).
pub fn inflight(now: u64) -> Vec<Inflight> {
    let mut v = Vec::new();
    let disks: Vec<Arc<UsbDisk>> = match DISKS.try_lock() { Some(d) => d.clone(), None => return v };
    for d in disks {
        let op = d.inflight_op.load(Ordering::Acquire);
        if op == 0 { continue; }
        v.push(Inflight {
            disk: d.index,
            op: op_name(op),
            lba: d.inflight_lba.load(Ordering::Relaxed),
            bytes: d.inflight_bytes.load(Ordering::Relaxed),
            age_ns: now.saturating_sub(d.inflight_t0.load(Ordering::Relaxed)),
            pid: d.inflight_pid.load(Ordering::Relaxed),
        });
    }
    v
}

/// `(disk, owner pid, waiters)` of every USB disk lock that is held.
pub fn lock_owners() -> Vec<(usize, u32, usize)> {
    let mut v = Vec::new();
    let disks: Vec<Arc<UsbDisk>> = match DISKS.try_lock() { Some(d) => d.clone(), None => return v };
    for d in disks {
        let o = d.disk.owner_raw();
        if o != 0 { v.push((d.index, o - 1, d.disk.waiters_snapshot().0)); }
    }
    v
}

// ── Per-task disk-lock wait (lane nostall) ─────────────────────────────────
//
// How long each task has waited for a USB disk lock in total, so a caller
// that holds a lock of its own across a block request (f2fs's `[F2FS] long
// hold` report) can tell "the device was slow" from "the request queued
// behind somebody else's command". Hashed by pid into a small table: a
// collision resets the slot, which only costs a report one sample.
const TASK_WAIT_SLOTS: usize = 64;
static TASK_WAIT_PID: [AtomicU32; TASK_WAIT_SLOTS] = [const { AtomicU32::new(0) }; TASK_WAIT_SLOTS];
static TASK_WAIT_NS: [AtomicU64; TASK_WAIT_SLOTS] = [const { AtomicU64::new(0) }; TASK_WAIT_SLOTS];

fn note_task_wait(ns: u64) {
    let pid = sched::current_pid();
    if pid == 0 { return; }
    let i = pid as usize % TASK_WAIT_SLOTS;
    if TASK_WAIT_PID[i].swap(pid, Ordering::Relaxed) != pid {
        TASK_WAIT_NS[i].store(0, Ordering::Relaxed);
    }
    TASK_WAIT_NS[i].fetch_add(ns, Ordering::Relaxed);
}

/// Total time task `pid` has waited for USB disk locks (a running counter:
/// callers take the difference of two readings).
pub fn task_disk_wait_ns(pid: u32) -> u64 {
    let i = pid as usize % TASK_WAIT_SLOTS;
    if pid == 0 || TASK_WAIT_PID[i].load(Ordering::Relaxed) != pid { return 0; }
    TASK_WAIT_NS[i].load(Ordering::Relaxed)
}

/// Every registered disk, for the periodic summary.
static DISKS: spin::Mutex<Vec<Arc<UsbDisk>>> = spin::Mutex::new(Vec::new());

/// Log (at most once per reason, and every 1024th time after) that a block
/// request reached the stick in a context that may not sleep: such a request
/// spins on the CPU for as long as the stick takes, retry ladder included.
fn note_atomic_io() {
    static N: AtomicU64 = AtomicU64::new(0);
    static LAST_REASON: AtomicU64 = AtomicU64::new(0);
    let reason = sched::irqctx::sleep_forbidden_reason().unwrap_or("?");
    let n = N.fetch_add(1, Ordering::Relaxed);
    let key = reason.as_ptr() as u64;
    if LAST_REASON.swap(key, Ordering::Relaxed) != key || n % 1024 == 0 {
        extern "C" { fn arch_serial_putc(c: u8); }
        let line = alloc::format!("[USB-MSC] block I/O in atomic context ({}), pid {}: it spins while the stick works (#{})\n",
                                  reason, sched::current_pid(), n + 1);
        for &b in line.as_bytes() { unsafe { arch_serial_putc(b) } }
    }
}

/// Preemption disabled for one block request when it runs with IRQs masked
/// in a context that may NOT sleep, so the `irq_window`s the poll loop opens
/// take the tick but never switch tasks. Released without a resched on every
/// exit; the deferred switch happens at the next tick or syscall return. A
/// caller that may sleep gets no window (see the module comment). At boot
/// (init task, IRQs on) it is a no-op and polls may yield.
struct IoWindow { open: bool, sleepable: bool }
impl IoWindow {
    fn new() -> Self {
        let masked = sched::irqs_masked() && sched::current_pid() != 0;
        let sleepable = masked && sched::irqctx::can_sleep();
        let open = masked && !sleepable;
        if open {
            note_atomic_io();
            sched::preempt_disable();
        }
        IoWindow { open, sleepable }
    }
}
impl Drop for IoWindow {
    fn drop(&mut self) {
        if self.open { sched::preempt_enable_no_resched(); }
    }
}

impl UsbDisk {
    /// Take the disk for one `op` (`OP_*`), queueing as `class` says (see
    /// the module comment); parks when the caller may sleep, otherwise spins
    /// on its queue entry. Taken BEFORE the [`IoWindow`]: a waiter with
    /// preemption disabled could not park. A wait of `IOWAIT_REPORT_NS` or
    /// more returns a note for [`Self::report_wait`], which the caller
    /// prints after dropping the disk.
    fn lock(&self, op: u8, lba: u64, bytes: usize, class: LockClass)
        -> (KMutexGuard<'_, ScsiDisk<XhciBulk>>, Option<WaitNote>)
    {
        if let Some(g) = self.disk.try_lock() { return (g, None); }
        let t0 = sched::monotonic_ns();
        let in_op = self.inflight_op.load(Ordering::Acquire);
        let (in_lba, in_bytes, in_pid, in_t0) = (
            self.inflight_lba.load(Ordering::Relaxed), self.inflight_bytes.load(Ordering::Relaxed),
            self.inflight_pid.load(Ordering::Relaxed), self.inflight_t0.load(Ordering::Relaxed));
        let rd0 = self.rd_done.load(Ordering::Relaxed);
        let wr0 = self.wr_done.load(Ordering::Relaxed);
        let g = self.disk.lock_class(class);
        let waited = sched::monotonic_ns().saturating_sub(t0);
        let wr_ahead = self.wr_done.load(Ordering::Relaxed).wrapping_sub(wr0);
        let rd_ahead = self.rd_done.load(Ordering::Relaxed).wrapping_sub(rd0);
        if op == OP_READ {
            self.rd_wait.record(waited);
            self.rd_wait_wr_ahead_max.fetch_max(wr_ahead.min(u32::MAX as u64) as u32, Ordering::Relaxed);
        } else {
            self.wr_wait.record(waited);
        }
        note_task_wait(waited);
        let note = if waited >= IOWAIT_REPORT_NS {
            Some(WaitNote { op, lba, bytes, waited_ns: waited, wr_ahead, rd_ahead, in_op, in_lba, in_bytes,
                            in_pid, in_age_ns: if in_op == 0 { 0 } else { t0.saturating_sub(in_t0) } })
        } else { None };
        (g, note)
    }

    /// Print a long wait (disk NOT held), at most one line per
    /// `IOWAIT_REPORT_GAP_NS`; the rest only count.
    fn report_wait(&self, note: Option<WaitNote>) {
        let n = match note { Some(n) => n, None => return };
        self.iowaits.fetch_add(1, Ordering::Relaxed);
        let now = sched::monotonic_ns();
        let next = self.iowait_next_ns.load(Ordering::Relaxed);
        if now < next || self.iowait_next_ns
            .compare_exchange(next, now + IOWAIT_REPORT_GAP_NS, Ordering::Relaxed, Ordering::Relaxed).is_err()
        {
            self.iowaits_quiet.fetch_add(1, Ordering::Relaxed);
            return;
        }
        let pid = sched::current_pid();
        let mut s = alloc::string::String::new();
        let _ = core::fmt::Write::write_fmt(&mut s, format_args!("[IOWAIT] disk{} pid {}", self.index, pid));
        push_comm(&mut s, pid);
        let _ = core::fmt::Write::write_fmt(&mut s, format_args!(
            " {} lba {} {} KiB waited {} ms behind {} wr + {} rd; on the wire then: {}",
            if n.op == OP_READ { 'R' } else if n.op == OP_FLUSH { 'F' } else { 'W' },
            n.lba, n.bytes / 1024, n.waited_ns / 1_000_000, n.wr_ahead, n.rd_ahead, op_name(n.in_op)));
        if n.in_op != 0 {
            let _ = core::fmt::Write::write_fmt(&mut s, format_args!(
                " lba {} {} KiB age {} ms pid {}", n.in_lba, n.in_bytes / 1024, n.in_age_ns / 1_000_000, n.in_pid));
            push_comm(&mut s, n.in_pid);
        }
        s.push('\n');
        serial_debug(&s);
    }

    /// Class a read queues in: ahead of queued writes unless reads-first is
    /// off.
    fn read_class() -> LockClass {
        if reads_first_enabled() { LockClass::Prio { max_bypass: READ_BYPASS_MAX } } else { LockClass::Fifo }
    }

    /// Register a write of `[lba, lba + n)` before it queues; returns the
    /// slot for [`Self::pending_del`] (`None`: counted in `overflow`).
    fn pending_add(&self, lba: u64, n: u64) -> Option<usize> {
        let mut p = self.pending.lock();
        let free = (!p.used).trailing_zeros() as usize;
        if free < PENDING_SLOTS {
            p.used |= 1 << free;
            p.start[free] = lba;
            p.end[free] = lba.saturating_add(n);
            Some(free)
        } else {
            p.overflow += 1;
            None
        }
    }

    fn pending_del(&self, slot: Option<usize>) {
        let mut p = self.pending.lock();
        match slot {
            Some(i) => p.used &= !(1 << i),
            None => p.overflow = p.overflow.saturating_sub(1),
        }
    }

    /// Before a read queues: wait until no registered write overlaps
    /// `[lba, lba + n)`, so the read cannot overtake it (see the module
    /// comment). Parks when the caller may sleep, else spins with interrupt
    /// windows.
    fn wait_overlapping_writes(&self, lba: u64, n: u64) {
        let end = lba.saturating_add(n);
        if !self.pending.lock().overlaps(lba, end) { return; }
        self.overlap_waits.fetch_add(1, Ordering::Relaxed);
        let sleepable = sched::irqctx::can_sleep() && sched::current_pid() != 0;
        let mut spins = 0u32;
        while self.pending.lock().overlaps(lba, end) {
            if sleepable {
                sleep_until(sched::monotonic_ns() + 200_000);
            } else {
                spins = spins.wrapping_add(1);
                if spins % 256 == 0 && sched::irqs_masked() {
                    sched::preempt_disable();
                    sched::irq_window();
                    sched::preempt_enable_no_resched();
                }
                core::hint::spin_loop();
            }
        }
    }

    /// Emulated cost of a write of `n` sectors at `lba` under the AU model
    /// (us; 0 when the model is off). Disk held.
    fn au_cost_us(&self, lba: u64, n: u64) -> u64 {
        let au_kib = AU_KIB.load(Ordering::Relaxed);
        let merge = AU_MERGE_US.load(Ordering::Relaxed);
        if au_kib == 0 || merge == 0 || n == 0 { return 0; }
        let open = (AU_OPEN.load(Ordering::Relaxed) as usize).clamp(1, AU_MAX_OPEN);
        let au_bytes = au_kib * 1024;
        let ss = self.sector_size as u64;
        let first = lba * ss / au_bytes;
        let last = ((lba + n) * ss - 1) / au_bytes;
        let mut cost = 0;
        let lru = &self.au_lru[..open];
        for au in first..=last {
            let hit = lru.iter().position(|e| e.load(Ordering::Relaxed) == au);
            // Move to the front (shift the more recent ones down by one).
            let from = match hit {
                Some(i) => { cost += AU_HIT_US.load(Ordering::Relaxed); i }
                None => { cost += merge; self.au_merges.fetch_add(1, Ordering::Relaxed); open - 1 }
            };
            for k in (1..=from).rev() {
                lru[k].store(lru[k - 1].load(Ordering::Relaxed), Ordering::Relaxed);
            }
            lru[0].store(au, Ordering::Relaxed);
        }
        cost
    }

    fn begin(&self, op: u8, lba: u64, bytes: usize) {
        maybe_arm_stall(lba, bytes as u64 / self.sector_size.max(1) as u64);
        self.inflight_lba.store(lba, Ordering::Relaxed);
        self.inflight_bytes.store(bytes as u32, Ordering::Relaxed);
        self.inflight_pid.store(sched::current_pid(), Ordering::Relaxed);
        self.inflight_t0.store(sched::monotonic_ns(), Ordering::Relaxed);
        self.inflight_op.store(op, Ordering::Release);
    }
    fn end(&self) {
        let op = self.inflight_op.swap(0, Ordering::Release);
        if op == OP_READ { self.rd_done.fetch_add(1, Ordering::Relaxed); } else { self.wr_done.fetch_add(1, Ordering::Relaxed); }
    }

    fn cmds_for(&self, len: usize) -> u64 {
        len.div_ceil(usb::msc::scsi::MAX_CHUNK_BYTES).max(1) as u64
    }
}

impl UsbDisk {
    /// `Err(NoDevice)` once the device was unplugged (checked before a
    /// request and again once it holds the disk: a request queued behind
    /// the one that saw the disconnect must not reach a reused slot).
    fn alive(&self) -> Result<(), BlkErr> {
        if self.gone.load(Ordering::Acquire) { Err(BlkErr::NoDevice) } else { Ok(()) }
    }
}

fn map_err(e: MscErr) -> BlkErr {
    match e {
        MscErr::InvalidArg => BlkErr::OutOfRange,
        _ => BlkErr::Io,
    }
}

fn log_err(what: &str, e: MscErr) {
    let mut s = alloc::string::String::new();
    let _ = core::fmt::Write::write_fmt(&mut s, format_args!("[USB-MSC] {}: {:?}\n", what, e));
    serial_debug(&s);
}

impl UsbDisk {
    fn write_inner(&self, lba: u64, buf: &[u8], fua: bool) -> Result<(), BlkErr> {
        self.alive()?;
        if buf.is_empty() || buf.len() % self.sector_size as usize != 0 {
            return Err(BlkErr::BadBuffer);
        }
        if self.read_only {
            if !self.warned_ro.swap(true, Ordering::Relaxed) {
                serial_debug("[USB-MSC] write refused: medium is write-protected\n");
            }
            return Err(BlkErr::Io);
        }
        let ss = self.sector_size as usize;
        let slot = self.pending_add(lba, (buf.len() / ss) as u64);
        // A sleepable writer goes one SCSI command at a time and lets the
        // reads queued meanwhile in between (module comment); a writer that
        // may not sleep keeps the disk for the whole request, as before.
        let split = reads_first_enabled() && sched::irqctx::can_sleep() && sched::current_pid() != 0;
        let step = if split { (usb::msc::scsi::MAX_CHUNK_BYTES / ss).max(1) * ss } else { buf.len() };
        let (mut g, mut note) = self.lock(OP_WRITE, lba, buf.len(), LockClass::Fifo);
        let mut off = 0usize;
        let mut res = Ok(());
        loop {
            let end = (off + step).min(buf.len());
            let clba = lba + (off / ss) as u64;
            let w = IoWindow::new();
            if w.open { self.nosleep.fetch_add(1, Ordering::Relaxed); }
            let cmds = self.cmds_for(end - off);
            let t0 = sched::monotonic_ns();
            self.begin(OP_WRITE, clba, end - off);
            let r = g.write_sectors_fua(clba, &buf[off..end], fua);
            if fua && !g.supports_fua() { self.fua_ok.store(false, Ordering::Relaxed); }
            let us = WDELAY_US.load(Ordering::Relaxed) * cmds + self.au_cost_us(clba, ((end - off) / ss) as u64);
            emulate_latency(us, w.sleepable);
            self.end();
            self.wr.record(cmds, (end - off) as u64, sched::monotonic_ns().saturating_sub(t0));
            drop(w);
            if let Err(e) = r { res = Err(e); break; }
            off = end;
            if off >= buf.len() { break; }
            if self.readers_waiting.load(Ordering::Acquire) != 0 {
                // Hand the disk to the waiting reads, then continue ahead of
                // the writes queued meanwhile.
                drop(g);
                self.report_wait(note.take());
                self.handoffs.fetch_add(1, Ordering::Relaxed);
                let (g2, n2) = self.lock(OP_WRITE, lba + (off / ss) as u64, buf.len() - off, LockClass::Resume);
                g = g2;
                note = n2;
            }
        }
        drop(g);
        self.pending_del(slot);
        self.report_wait(note);
        res.map_err(|e| {
            log_err("write failed", e);
            map_err(e)
        })
    }
}

impl BlockDevice for UsbDisk {
    fn sys_parent(&self) -> &str { &self.sys_parent }
    fn product(&self) -> (&str, &str) { (&self.vendor, &self.model) }
    fn sector_size(&self) -> u32 { self.sector_size }
    fn capacity_sectors(&self) -> u64 { self.sectors }

    fn read_sectors(&self, lba: u64, buf: &mut [u8]) -> Result<(), BlkErr> {
        self.alive()?;
        if buf.is_empty() || buf.len() % self.sector_size as usize != 0 {
            return Err(BlkErr::BadBuffer);
        }
        // One call per request: ScsiDisk issues it as READ(10)/(16) commands
        // of up to `usb::msc::scsi::MAX_CHUNK_BYTES` each.
        let nsec = (buf.len() / self.sector_size as usize) as u64;
        self.wait_overlapping_writes(lba, nsec);
        self.readers_waiting.fetch_add(1, Ordering::AcqRel);
        let (mut g, note) = self.lock(OP_READ, lba, buf.len(), Self::read_class());
        self.readers_waiting.fetch_sub(1, Ordering::AcqRel);
        self.alive()?;
        let w = IoWindow::new();
        if w.open { self.nosleep.fetch_add(1, Ordering::Relaxed); }
        let cmds = self.cmds_for(buf.len());
        let t0 = sched::monotonic_ns();
        self.begin(OP_READ, lba, buf.len());
        let r = g.read_sectors(lba, buf);
        emulate_latency(RDELAY_US.load(Ordering::Relaxed) * cmds, w.sleepable);
        self.end();
        self.rd.record(cmds, buf.len() as u64, sched::monotonic_ns().saturating_sub(t0));
        drop(w);
        drop(g);
        self.report_wait(note);
        r.map_err(|e| {
            log_err("read failed", e);
            map_err(e)
        })
    }

    fn write_sectors(&self, lba: u64, buf: &[u8]) -> Result<(), BlkErr> {
        self.write_inner(lba, buf, false)
    }

    fn supports_fua(&self) -> bool { self.fua_ok.load(Ordering::Relaxed) }

    fn has_volatile_cache(&self) -> bool { self.volatile_cache.load(Ordering::Relaxed) }

    /// FUA rides on the WRITE command when the device reported DPOFUA (no
    /// extra command); PREFLUSH is SYNCHRONIZE CACHE before the write. A
    /// device that refuses the FUA bit drops back to write + SYNCHRONIZE
    /// CACHE. One that refuses SYNCHRONIZE CACHE is a write-through device
    /// (`flush` says so once in the log): a completed write counts as
    /// durable, no flush is sent. Plain writes are untouched.
    fn write_sectors_flags(&self, lba: u64, buf: &[u8], flags: u32) -> Result<(), BlkErr> {
        if flags & WRITE_PREFLUSH != 0 && self.has_volatile_cache() { self.flush()?; }
        let fua = flags & WRITE_FUA != 0;
        self.write_inner(lba, buf, fua && self.supports_fua())?;
        if fua && !self.supports_fua() && self.has_volatile_cache() { self.flush()?; }
        Ok(())
    }

    /// Panic path: take the disk only if it is free right now, never spin on
    /// it, and skip the IoWindow (the panicking CPU is not preemptible
    /// anyway). If a request was in flight on another CPU the controller
    /// state is unknowable, so the write is refused.
    fn try_write_sectors(&self, lba: u64, buf: &[u8]) -> Result<(), BlkErr> {
        if buf.is_empty() || buf.len() % self.sector_size as usize != 0 || self.read_only {
            return Err(BlkErr::BadBuffer);
        }
        match self.disk.try_lock() {
            Some(mut g) => g.write_sectors(lba, buf).map_err(map_err),
            None => Err(BlkErr::Io),
        }
    }

    fn flush(&self) -> Result<(), BlkErr> {
        self.alive()?;
        if self.read_only { return Ok(()); }
        // Write class: it never overtakes a queued write.
        let (mut g, note) = self.lock(OP_FLUSH, 0, 0, LockClass::Fifo);
        self.alive()?;
        let w = IoWindow::new();
        if w.open { self.nosleep.fetch_add(1, Ordering::Relaxed); }
        self.begin(OP_FLUSH, 0, 0);
        let r = g.flush();
        self.end();
        let r = r.map_err(|e| {
            log_err("flush failed", e);
            map_err(e)
        });
        let refused = !g.has_volatile_cache() && self.volatile_cache.swap(false, Ordering::Relaxed);
        drop(w);
        drop(g);
        self.report_wait(note);
        if refused {
            log_line(format_args!("[USB-MSC] disk {} (bus {} slot {}): SYNCHRONIZE CACHE not usable; assuming drive cache: write through. \
                Data the device itself still caches is lost if it loses power\n", self.index, self.bus, self.slot));
        }
        r
    }

    fn discard_limits(&self) -> Option<crate::blockdev::DiscardLimits> {
        self.unmap.filter(|_| !self.read_only && !self.no_unmap.load(Ordering::Acquire))
    }

    fn discard(&self, lba: u64, nsect: u32) -> Result<(), BlkErr> {
        self.alive()?;
        if self.discard_limits().is_none() { return Err(BlkErr::Unsupported); }
        // Write class: it never overtakes a write queued before it.
        let (mut g, note) = self.lock(OP_UNMAP, lba, 0, LockClass::Fifo);
        self.alive()?;
        let w = IoWindow::new();
        if w.open { self.nosleep.fetch_add(1, Ordering::Relaxed); }
        self.begin(OP_UNMAP, lba, 0);
        let r = g.unmap_blocks(lba, nsect);
        self.end();
        drop(w);
        drop(g);
        self.report_wait(note);
        match r {
            Ok(true) => Ok(()),
            Ok(false) => {
                if !self.no_unmap.swap(true, Ordering::AcqRel) { serial_debug("[USB-MSC] the device refused UNMAP; discard is off\n"); }
                Err(BlkErr::Unsupported)
            }
            Err(e) => { log_err("unmap failed", e); Err(map_err(e)) }
        }
    }

    fn start_stop(&self, op: u8) -> Option<Result<bool, BlkErr>> {
        if let Err(e) = self.alive() { return Some(Err(e)); }
        // Write class: it never overtakes a queued write.
        let (mut g, note) = self.lock(OP_FLUSH, 0, 0, LockClass::Fifo);
        if let Err(e) = self.alive() { return Some(Err(e)); }
        self.begin(OP_FLUSH, 0, 0);
        let r = g.start_stop(op);
        self.end();
        drop(g);
        self.report_wait(note);
        Some(r.map_err(|e| {
            log_err("START STOP UNIT failed", e);
            map_err(e)
        }))
    }

    fn removable(&self) -> bool { self.removable }
    fn name_class(&self) -> &'static str { "sd" }
}

/// Per-slot `TASK_WAIT_NS` at the previous summary (top waiters).
static TASK_WAIT_PREV_PID: [AtomicU32; TASK_WAIT_SLOTS] = [const { AtomicU32::new(0) }; TASK_WAIT_SLOTS];
static TASK_WAIT_PREV_NS: [AtomicU64; TASK_WAIT_SLOTS] = [const { AtomicU64::new(0) }; TASK_WAIT_SLOTS];
/// Top waiters are printed when the worst one waited at least this long.
const TOP_WAIT_REPORT_NS: u64 = 100_000_000;

/// Print one `[usbms]` line per disk that saw I/O since the previous call,
/// covering `window_ns`, and the tasks that waited longest for a disk lock.
/// Task context, no lock held by the caller (printing costs ~90 us per byte
/// on the PC's 115200-baud UART).
///
///   [usbms] disk0 5000 ms: rd 120 cmds 3712 KiB avg 0.84 ms max 3.10 ms |
///     wr 4 cmds 16 KiB avg 575.00 ms max 590.00 ms | busy 64% |
///     lockwait rd 12 avg 40 max 600 ms (behind <= 1 wr) wr 3 avg 2 max 5 ms |
///     iowait>300ms 1 (0 unprinted) | handoffs 2 | lat <1ms:100 <4ms:20 ...
///   [usbms] blocked on disk 5000 ms: pid 123 (/bin/x) 1200 ms, pid 7 (kernel) 300 ms
///
/// "busy" = command time / window: near 100% means the device is the
/// bottleneck. "behind <= N wr": the most write commands any read waited
/// for (1 = only the one already on the wire, the design goal).
pub fn stats_report(window_ns: u64) {
    let disks: Vec<Arc<UsbDisk>> = DISKS.lock().clone();
    for d in disks {
        let (rc, rb, rns, rmax, rh) = d.rd.take();
        let (wc, wb, wns, wmax, wh) = d.wr.take();
        let (rwn, rwa, rwm) = d.rd_wait.take();
        let (wwn, wwa, wwm) = d.wr_wait.take();
        let ahead = d.rd_wait_wr_ahead_max.swap(0, Ordering::Relaxed);
        let iow = d.iowaits.swap(0, Ordering::Relaxed);
        let iowq = d.iowaits_quiet.swap(0, Ordering::Relaxed);
        let handoffs = d.handoffs.swap(0, Ordering::Relaxed);
        let overlaps = d.overlap_waits.swap(0, Ordering::Relaxed);
        let nosleep = d.nosleep.swap(0, Ordering::Relaxed);
        let merges = d.au_merges.swap(0, Ordering::Relaxed);
        if rc == 0 && wc == 0 { continue; }
        let ms2 = |ns: u64| -> (u64, u64) { (ns / 1_000_000, (ns / 10_000) % 100) };
        let (ra, raf) = ms2(rns / rc.max(1));
        let (rm, rmf) = ms2(rmax);
        let (wa, waf) = ms2(wns / wc.max(1));
        let (wm, wmf) = ms2(wmax);
        let busy = ((rns + wns) * 100 / window_ns.max(1)).min(100);
        let mut s = alloc::string::String::new();
        let _ = core::fmt::Write::write_fmt(&mut s, format_args!(
            "[usbms] disk{} {} ms: rd {} cmds {} KiB avg {}.{:02} ms max {}.{:02} ms | wr {} cmds {} KiB avg {}.{:02} ms max {}.{:02} ms | busy {}% | lockwait rd {} avg {} max {} ms (behind <= {} wr) wr {} avg {} max {} ms",
            d.index, window_ns / 1_000_000, rc, rb / 1024, ra, raf, rm, rmf,
            wc, wb / 1024, wa, waf, wm, wmf, busy, rwn, rwa, rwm, ahead, wwn, wwa, wwm));
        if iow != 0 { let _ = core::fmt::Write::write_fmt(&mut s, format_args!(" | iowait>300ms {} ({} unprinted)", iow, iowq)); }
        if handoffs != 0 { let _ = core::fmt::Write::write_fmt(&mut s, format_args!(" | handoffs {}", handoffs)); }
        if overlaps != 0 { let _ = core::fmt::Write::write_fmt(&mut s, format_args!(" | overlap waits {}", overlaps)); }
        if nosleep != 0 { let _ = core::fmt::Write::write_fmt(&mut s, format_args!(" | nosleep {}", nosleep)); }
        if merges != 0 { let _ = core::fmt::Write::write_fmt(&mut s, format_args!(" | au merges {}", merges)); }
        s.push_str(" | lat");
        for i in 0..7 {
            let c = rh[i] + wh[i];
            if c != 0 {
                let _ = core::fmt::Write::write_fmt(&mut s, format_args!(" {}:{}", HIST_NAMES[i], c));
            }
        }
        s.push('\n');
        serial_debug(&s);
    }
    // Top 3 tasks by time blocked on a disk lock in this window.
    let mut top: [(u64, u32); 3] = [(0, 0); 3];
    for i in 0..TASK_WAIT_SLOTS {
        let pid = TASK_WAIT_PID[i].load(Ordering::Relaxed);
        let ns = TASK_WAIT_NS[i].load(Ordering::Relaxed);
        let prev = if TASK_WAIT_PREV_PID[i].swap(pid, Ordering::Relaxed) == pid {
            TASK_WAIT_PREV_NS[i].load(Ordering::Relaxed)
        } else { 0 };
        TASK_WAIT_PREV_NS[i].store(ns, Ordering::Relaxed);
        let delta = ns.saturating_sub(prev);
        if pid == 0 || delta == 0 { continue; }
        if let Some(k) = top.iter().position(|t| delta > t.0) {
            for m in (k + 1..3).rev() { top[m] = top[m - 1]; }
            top[k] = (delta, pid);
        }
    }
    if top[0].0 >= TOP_WAIT_REPORT_NS {
        let mut s = alloc::string::String::new();
        let _ = core::fmt::Write::write_fmt(&mut s, format_args!("[usbms] blocked on disk {} ms:", window_ns / 1_000_000));
        for (k, &(ns, pid)) in top.iter().enumerate() {
            if ns == 0 { break; }
            let _ = core::fmt::Write::write_fmt(&mut s, format_args!("{} pid {}", if k == 0 { "" } else { "," }, pid));
            push_comm(&mut s, pid);
            let _ = core::fmt::Write::write_fmt(&mut s, format_args!(" {} ms", ns / 1_000_000));
        }
        s.push('\n');
        serial_debug(&s);
    }
}

/// Bring up every USB mass-storage interface found by `usb_hcd::init()` and
/// register it with the block layer. Returns the number of disks registered.
// ── Probe, background readiness, hot plug (lane usbunplug) ────────────────

/// `usbms.notready_ms=N`: every USB LUN answers TEST UNIT READY with NOT
/// READY / 04 for N ms after the command line is parsed (fault knob for the
/// background-readiness path; 0 = off).
static NOTREADY_UNTIL_NS: AtomicU64 = AtomicU64::new(0);
/// How long the boot probe waits for a LUN that is becoming ready before it
/// moves the device to the background poller (used to be 10 s per LUN,
/// serially, with the boot waiting).
const PROBE_READY_MS: u32 = 1000;
/// Background poll back-off for a not-ready device: 500 ms doubling to 4 s.
const BG_POLL_MIN_MS: u64 = 500;
const BG_POLL_MAX_MS: u64 = 4000;
/// Root-port scan period of the hot-plug thread.
const HOTPLUG_PERIOD_MS: u64 = 250;

/// A device whose LUNs were still becoming ready.
struct Waiting {
    disk: ScsiDisk<XhciBulk>,
    loc: (u8, u8),
    next_ns: u64,
    backoff_ms: u64,
    since_ns: u64,
}

fn new_scsi(t: XhciBulk) -> ScsiDisk<XhciBulk> {
    let (vid, pid) = t.vid_pid();
    let mut disk = ScsiDisk::new(t, delay_ms);
    disk.set_ids(vid, pid);
    disk.set_no_fua(fua_disabled() || usb::msc::scsi::broken_fua(vid, pid));
    disk.set_want_unmap(crate::nvidia_probe::cmdline_opt("usb-storage.discard").map_or(false, |v| v != 0));
    disk.set_atomic_probe(|| !sched::irqctx::can_sleep());
    disk.set_ready_timeout_ms(PROBE_READY_MS);
    let f = NOTREADY_UNTIL_NS.load(Ordering::Relaxed);
    if f != 0 { disk.set_fault_not_ready_until(f); }
    disk
}

fn log_line(args: core::fmt::Arguments) {
    let mut s = alloc::string::String::new();
    let _ = core::fmt::Write::write_fmt(&mut s, args);
    serial_debug(&s);
}

/// First probe of a new interface: publish it, or queue it when no LUN is
/// ready yet. Returns true when a disk was registered.
fn probe(t: XhciBulk, waiting: &mut Vec<Waiting>) -> bool {
    let loc = t.location();
    let mut disk = new_scsi(t);
    match disk.init() {
        Ok(()) => publish(disk, loc),
        Err(MscErr::NotReady) => {
            log_line(format_args!("[USB-MSC] bus {} slot {}: LUN not ready after {} ms, polling in the background\n",
                                  loc.0, loc.1, PROBE_READY_MS));
            let now = sched::monotonic_ns();
            waiting.push(Waiting { disk, loc, next_ns: now + BG_POLL_MIN_MS * 1_000_000,
                                   backoff_ms: BG_POLL_MIN_MS, since_ns: now });
            false
        }
        Err(e) => { log_err("no usable LUN", e); false }
    }
}

/// One round of the background readiness poll.
fn poll_waiting(waiting: &mut Vec<Waiting>) {
    let mut i = 0;
    while i < waiting.len() {
        let now = sched::monotonic_ns();
        if now < waiting[i].next_ns { i += 1; continue; }
        // One TEST UNIT READY per LUN per round; the back-off spaces them.
        waiting[i].disk.set_ready_timeout_ms(0);
        match waiting[i].disk.init() {
            Err(MscErr::NotReady) => {
                let w = &mut waiting[i];
                w.backoff_ms = (w.backoff_ms * 2).min(BG_POLL_MAX_MS);
                w.next_ns = sched::monotonic_ns() + w.backoff_ms * 1_000_000;
                i += 1;
            }
            r => {
                let w = waiting.swap_remove(i);
                let ms = sched::monotonic_ns().saturating_sub(w.since_ns) / 1_000_000;
                match r {
                    Ok(()) => {
                        log_line(format_args!("[USB-MSC] bus {} slot {}: LUN became ready after {} ms in the background\n",
                                              w.loc.0, w.loc.1, ms));
                        let mut d = w.disk;
                        d.set_ready_timeout_ms(PROBE_READY_MS);
                        publish(d, w.loc);
                    }
                    Err(e) => log_err("background probe gave up", e),
                }
            }
        }
    }
}

/// Take `d` out of the list; the old list entry goes after the lock.
fn forget_disk(d: &Arc<UsbDisk>) {
    let mut l = DISKS.lock();
    let old = l.iter().position(|x| Arc::ptr_eq(x, d)).map(|i| l.remove(i));
    drop(l);
    drop(old);
}

/// The device on (bus, slot) is gone: fail its disks, wait for the request
/// on the wire (it sees the disconnect and fails), drop the block entries.
/// The scan calls this before it announces the removal of the USB device.
fn retire_disks(bus: u8, slot: u8) {
    let disks: Vec<Arc<UsbDisk>> = DISKS.lock().iter()
        .filter(|d| d.bus == bus && d.slot == slot && !d.gone.load(Ordering::Acquire)).cloned().collect();
    for d in disks {
        d.gone.store(true, Ordering::Release);
        let t0 = sched::monotonic_ns();
        drop(d.disk.lock());
        let ms = sched::monotonic_ns().saturating_sub(t0) / 1_000_000;
        let idx = d.blk_idx.load(Ordering::Acquire);
        let k = if idx != usize::MAX { blkdev::remove_disk(idx) } else { 0 };
        log_line(format_args!("[USB-MSC] disk {} (bus {} slot {}) unplugged: {} block entries removed, in-flight request drained in {} ms\n",
                              d.index, bus, slot, k, ms));
        // The disk is freed with the last request that is still on its way out of it.
        forget_disk(&d);
    }
}

/// The device on (bus, slot) is gone: forget it and free the xHCI slot.
fn unplug(bus: u8, slot: u8, waiting: &mut Vec<Waiting>) {
    waiting.retain(|w| w.loc != (bus, slot));
    // A device that came and left within one scan was published after the scan had retired its disks.
    retire_disks(bus, slot);
    usb::release_slot(bus, slot);
}

fn hotplug_thread(mut waiting: Vec<Waiting>) {
    loop {
        sleep_until(sched::monotonic_ns() + HOTPLUG_PERIOD_MS * 1_000_000);
        for ev in usb::hotplug_scan() {
            match ev {
                usb::HotEvent::Gone { bus, slot } => unplug(bus, slot, &mut waiting),
                usb::HotEvent::Added(t) => { probe(t, &mut waiting); }
            }
        }
        poll_waiting(&mut waiting);
    }
}

pub fn init() -> usize {
    let mut n = 0;
    let mut waiting = Vec::new();
    for t in crate::usb_hcd::mass_storage_devices() {
        if probe(t, &mut waiting) { n += 1; }
    }
    // Every running controller is scanned, also one with nothing plugged
    // in at boot: its first device can only arrive by hot-plug.
    if usb::controller_count() > 0 || !waiting.is_empty() {
        usb::set_storage_gone(retire_disks);
        if sched::kthread::spawn("usb-hotplug", move || hotplug_thread(waiting)).is_none() {
            serial_debug("[USB-MSC] could not start the hot-plug thread\n");
        }
    }
    n
}

/// Log, wrap and register a ready disk. True on success.
fn publish(mut disk: ScsiDisk<XhciBulk>, loc: (u8, u8)) -> bool {
    let iface = disk.transport_mut().interface_number();
    {

        let fua_ok = disk.supports_fua();
        let unmap = disk.unmap().map(|u| crate::blockdev::DiscardLimits { granularity: u.granularity, alignment: u.alignment, max: u.max });
        let volatile_cache = disk.has_volatile_cache();
        let (ss, sectors, ro, lun) = (disk.sector_size(), disk.capacity_sectors(), disk.read_only(), disk.lun());
        serial_debug("[USB-MSC] interface ");
        log_dec(iface as u64);
        serial_debug(" LUN ");
        log_dec(lun as u64);
        serial_debug(": ");
        log_dec(sectors);
        serial_debug(" x ");
        log_dec(ss as u64);
        serial_debug(if ro { "-byte sectors, write-protected" } else { "-byte sectors" });
        serial_debug(if fua_ok { ", FUA" } else { "" });
        serial_debug(if unmap.is_some() { ", UNMAP\n" } else { "\n" });
        let removable = disk.removable();
        let index = { let l = DISKS.lock(); (0..).find(|i| l.iter().all(|d| d.index != *i)).unwrap_or(0) };
        let (sys_parent, vendor, model) = usb::disk_place(loc.0, loc.1, iface).unwrap_or_default();
        let dev = Arc::new(UsbDisk {
            disk: KMutex::new(disk),
            sector_size: ss,
            sectors,
            read_only: ro,
            removable,
            warned_ro: AtomicBool::new(false),
            fua_ok: AtomicBool::new(fua_ok),
            unmap,
            no_unmap: AtomicBool::new(false),
            volatile_cache: AtomicBool::new(volatile_cache),
            index,
            rd: DirStats::new(),
            wr: DirStats::new(),
            rd_wait: WaitStats::new(),
            wr_wait: WaitStats::new(),
            rd_wait_wr_ahead_max: AtomicU32::new(0),
            iowaits: AtomicU32::new(0),
            iowaits_quiet: AtomicU32::new(0),
            iowait_next_ns: AtomicU64::new(0),
            rd_done: AtomicU64::new(0),
            wr_done: AtomicU64::new(0),
            readers_waiting: AtomicU32::new(0),
            overlap_waits: AtomicU32::new(0),
            handoffs: AtomicU32::new(0),
            nosleep: AtomicU32::new(0),
            pending: KSpinLock::new(Pending::new()),
            au_lru: [const { AtomicU64::new(u64::MAX) }; AU_MAX_OPEN],
            au_merges: AtomicU32::new(0),
            inflight_op: AtomicU8::new(0),
            inflight_t0: AtomicU64::new(0),
            inflight_lba: AtomicU64::new(0),
            inflight_bytes: AtomicU32::new(0),
            inflight_pid: AtomicU32::new(0),
            gone: AtomicBool::new(false),
            blk_idx: AtomicUsize::new(usize::MAX),
            bus: loc.0,
            slot: loc.1,
            sys_parent,
            vendor,
            model,
        });
        DISKS.lock().push(dev.clone());
        match blkdev::register_plugged(dev.clone()) {
            Ok(idx) => { dev.blk_idx.store(idx, Ordering::Release); true }
            Err(e) => {
                log_line(format_args!("[USB-MSC] block registration failed: {:?}\n", e));
                forget_disk(&dev);
                false
            }
        }
    }
}

/// After an S3 resume: every USB disk answers TEST UNIT READY (unit attention
/// from the power-on reset is retried by the SCSI layer) and reports the same
/// capacity as before. A disk that does not is marked gone: no further I/O,
/// no writes (lane s3xhci).
pub fn pm_resume_check() -> Result<alloc::string::String, alloc::string::String> {
    let disks: Vec<Arc<UsbDisk>> = DISKS.lock().clone();
    let mut bad = alloc::string::String::new();
    let mut ok = 0;
    for d in disks {
        if d.gone.load(Ordering::Relaxed) { continue; }
        let mut g = d.disk.lock();
        let r = g.init();
        let same = r.is_ok() && g.sector_size() == d.sector_size && g.capacity_sectors() == d.sectors;
        drop(g);
        if same { ok += 1; continue; }
        d.gone.store(true, Ordering::Relaxed);
        let _ = core::fmt::Write::write_fmt(&mut bad, format_args!(
            "[S3] root/usb device changed across suspend: bus {} slot {} halted, no writes; ", d.bus, d.slot));
    }
    if bad.is_empty() { Ok(alloc::format!("{} usb disk(s) same capacity", ok)) } else { Err(bad) }
}
