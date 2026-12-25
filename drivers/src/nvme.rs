//! NVMe (PCI class 01:08:02) block driver: admin queue, Identify, per-CPU I/O
//! queue pairs with many commands in flight, PRP lists, flush, and an orderly CC.SHN
//! shutdown on power-off/restart. Every active namespace is registered with
//! the block registry as `nvme<C>n<NSID>`; the registry then scans its
//! partition table (`nvme0n1p1`, `nvme0n1p2`, ...).
//!
//! # Read-only unless `nvme.rw=1`
//!
//! The first target is a laptop whose SSD holds another OS. Without
//! `nvme.rw=1` on the kernel command line the driver never sends a command
//! that can change stored data: no Write, Write Zeroes, Dataset Management,
//! Format, Sanitize, Firmware Commit, Namespace Management, and not even a
//! Flush. The only admin commands it issues are Identify, Get Log Page
//! (SMART / health, read-only), Get/Set Features for the volatile Number of
//! Queues, Autonomous Power State Transition and Power Management settings
//! (none saved: SV is never set), and Create/Delete I/O queue. Every
//! namespace reports `read_only()`, so the block layer refuses writes with
//! EROFS before they reach this file, and `write_sectors` refuses them again
//! here (one log line per controller).
//!
//! # Runtime write enable
//!
//! `set_writable(disk)` clears the read-only flag of the controller that owns
//! the named whole disk (`nvme0n1`) for the rest of this boot only; nothing
//! persists. The VFS reaches it through `BLKROSET(0)` on the whole-disk node,
//! which it allows for euid 0 only (the installer uses this to write its
//! target disk). The flag is per controller, so every namespace of that
//! controller becomes writable.
//!
//! # Bring-up (Linux `nvme_pci_configure_admin_queue` + `nvme_init_ctrl`)
//!
//! 1. Memory decode + bus master on, INTx disabled (MSI-X or polling; nothing
//!    may assert a line), every interrupt vector masked in INTMS.
//! 2. The controller may be in whatever state the firmware left it: if
//!    CC.EN=1 but CSTS.RDY=0 we first wait for RDY=1 (changing EN mid
//!    transition is undefined), then clear EN and wait for RDY=0. All waits
//!    are bounded by CAP.TO (500 ms units).
//! 3. Admin queues, CC (MPS = CAP.MPSMIN, IOSQES 6, IOCQES 4, NVM command
//!    set), EN=1, wait RDY=1. CSTS.CFS at any point fails the controller.
//! 4. Identify Controller, Set Features Number of Queues, Create I/O
//!    CQ then SQ for each pair (interrupts on the CQ with MSI-X), Identify active namespace
//!    list (or 1..=NN on a 1.0 controller), Identify Namespace for each.
//! 5. APST (Samsung PM9xx-class drives have a history of falling off the bus
//!    from their deepest idle states, Linux NVME_QUIRK_NO_DEEPEST_PS /
//!    NO_APST): if the controller supports APST and it is enabled, it is
//!    turned off (volatile, `nvme.apst=keep` leaves it alone) and the power
//!    state is moved to PS0 if it was not there. We never enable APST.
//!
//! # I/O
//!
//! Many commands in flight (see the I/O queue section below). Up to `MAX_IOQ` queue pairs per
//! controller, as many as it grants (`nvme.queues=N`); a request runs on the queue of the CPU that
//! made it. Each queue has `MAX_SLOTS` command slots: the slot index is the command id, and a
//! slot owns a 64 KiB physically contiguous bounce buffer plus its PRP list, so a command never
//! needs more than PRP1 + PRP2 (or one list). A request larger than the largest command
//! (min(64 KiB, MDTS)) is split and all its commands are queued under one doorbell; with no free
//! slot the caller parks until one frees (queue-full backpressure). `BlockDevice::submit_batch`
//! queues several requests together the same way.
//!
//! Completion: the first 200 us of a command spin; then a caller that may sleep parks on its own
//! slot (interrupt wake-up with MSI-X, timed sleeps when polled), else it keeps spinning with
//! interrupt windows (the `usb_storage` contract). Any waiter reaps the CQ and files every completion
//! into its slot, so commands finish in any order. MSI-X (x86_64, and aarch64 with the ITS) is on
//! unless `nvme.msix=0`: vector 0 serves the admin queue, vectors 1.. the I/O CQs (shared when the
//! table is small); the handler only reaps and wakes, and a sleeping waiter still re-checks the CQ
//! every 2 ms, so a lost interrupt costs 2 ms, never a hang. `nvme.serial=1` runs one request at a
//! time per controller (the old behaviour).
//!
//! A command that gets no completion for the I/O timeout (30 s, 300 s on Amazon) is aborted
//! (admin Abort) and given 10 s more; then, like a controller fatal status (CSTS.CFS), it
//! triggers a controller reset like Linux's `nvme_reset_ctrl`: new commands wait, CC.EN = 0, wait
//! CSTS.RDY = 0, every command in flight is thrown away (its owner resubmits it), the admin queue
//! is re-initialised, the controller enabled and all I/O queue pairs re-created. A command gets
//! `MAX_RESETS` resets; when they are spent, or a reset itself fails, the controller is marked dead
//! and every later request fails with EIO. A Flush is queued once the writes the caller saw complete
//! are done; `write_sectors_fua` sets the FUA bit on a controller with a volatile write cache.
//!
//! # Diagnostics
//!
//! Everything a first boot on unknown hardware needs is printed with an
//! `[NVME]` prefix: PCI ids and BAR, CAP/VS/CC/CSTS as found, every bring-up
//! step with its time, Identify (model, serial, firmware, MDTS, NN, ONCS, VWC,
//! APSTA, power states), SMART health, each namespace's size and format, the
//! partition table with type names and the filesystem found in each
//! partition, and the shutdown result.

use alloc::boxed::Box;
use alloc::string::String;
use alloc::vec::Vec;
use core::fmt::Write as _;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicU8, AtomicUsize, Ordering};

use crate::kenv::{mm, sched};
use crate::kenv::sched::ksync::KMutex;
use crate::kenv::irq::{IrqHandler, IrqReturn, MsixTable};
use crate::kenv::IrqWait;
use crate::kenv::pm;

use crate::blkdev::{self, BlkBuf, BlkErr, BlkReq, BlockDevice};
use crate::partscan;
use crate::kenv::pci::{serial_debug, PciDevice, PciFunction};

// ── Registers ────────────────────────────────────────────────────────────────

const REG_CAP: usize = 0x00;
const REG_VS: usize = 0x08;
const REG_INTMS: usize = 0x0C;
const REG_CC: usize = 0x14;
const REG_CSTS: usize = 0x1C;
const REG_AQA: usize = 0x24;
const REG_ASQ: usize = 0x28;
const REG_ACQ: usize = 0x30;
const DOORBELL_BASE: usize = 0x1000;

const CC_EN: u32 = 1 << 0;
const CC_SHN_MASK: u32 = 3 << 14;
const CC_SHN_NORMAL: u32 = 1 << 14;
const CSTS_RDY: u32 = 1 << 0;
const CSTS_CFS: u32 = 1 << 1;
const CSTS_SHST_MASK: u32 = 3 << 2;
const CSTS_SHST_DONE: u32 = 2 << 2;

// ── Opcodes (the complete list this driver can send) ─────────────────────────

const ADM_DELETE_SQ: u8 = 0x00;
const ADM_CREATE_SQ: u8 = 0x01;
const ADM_GET_LOG: u8 = 0x02;
const ADM_DELETE_CQ: u8 = 0x04;
const ADM_CREATE_CQ: u8 = 0x05;
const ADM_IDENTIFY: u8 = 0x06;
const ADM_SET_FEATURES: u8 = 0x09;
const ADM_GET_FEATURES: u8 = 0x0A;
const ADM_ABORT: u8 = 0x0C;
/// PCI command register, bus master enable.
const PCI_CMD_BUS_MASTER: u16 = 1 << 2;

const IO_FLUSH: u8 = 0x00;
const IO_WRITE: u8 = 0x01;
const IO_READ: u8 = 0x02;
/// Dataset Management (ONCS bit 2); sent for a discard only.
const IO_DSM: u8 = 0x09;

const FEAT_POWER_MGMT: u32 = 0x02;
const FEAT_NUM_QUEUES: u32 = 0x07;
const FEAT_APST: u32 = 0x0C;

// ── Sizes and limits ─────────────────────────────────────────────────────────

const ADMIN_QDEPTH: u16 = 32;
const IO_QDEPTH: u16 = 64;
/// Commands in flight per I/O queue (one slot each); at most 64 (bit mask), below `IO_QDEPTH`.
const MAX_SLOTS: usize = 32;
/// Bounce buffer per slot = largest command.
const SLOT_BYTES: usize = 64 * 1024;
/// PRP list bytes per slot inside the queue's list page.
const PRP_LIST_STRIDE: usize = 128;
/// Zero-copy: largest command (pages straight from the caller), bounded by MDTS.
const ZC_BYTES: usize = 512 * 1024;
/// PRP list bytes per slot for a zero-copy command: 127 entries after PRP1 (1016 bytes).
const ZC_LIST_STRIDE: usize = 1024;
/// I/O queue pairs per controller at most (per-CPU, modulo).
const MAX_IOQ: usize = 4;
/// After an Abort, how long the command gets to complete before the controller is reset.
const ABORT_GRACE_NS: u64 = 10_000_000_000;
/// How long the admin Abort command itself may take.
const ABORT_CMD_NS: u64 = 2_000_000_000;
/// Bounce buffer: 2^6 pages = 256 KiB, physically contiguous.
const ADMIN_TIMEOUT_NS: u64 = 10_000_000_000;
const IO_TIMEOUT_NS: u64 = 30_000_000_000;
/// Controller resets one command may trigger before the controller is dead.
const MAX_RESETS: u32 = 3;
/// EBS volumes can stall an I/O for minutes; AWS recommends an effectively
/// infinite `nvme_core.io_timeout`. A stall is logged at `IO_WARN_NS` and the
/// controller reset only after this long (or at once on CSTS.CFS).
const AMZN_IO_TIMEOUT_NS: u64 = 300_000_000_000;
const IO_WARN_NS: u64 = 30_000_000_000;
/// Linux `NVME_QUIRK_DMA_ADDRESS_BITS_48` for the Amazon controllers.
const AMZN_DMA_LIMIT: u64 = 1 << 48;
const MAX_CTRLS: usize = 8;

// ── Command line ─────────────────────────────────────────────────────────────

static RW: AtomicBool = AtomicBool::new(false);
static APST_KEEP: AtomicBool = AtomicBool::new(false);
static SHUTDOWN_ON: AtomicBool = AtomicBool::new(true);
static DISABLED: AtomicBool = AtomicBool::new(false);
/// Namespaces that made it into the block registry (a module init fails when this stays 0).
pub static NS_REGISTERED: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);
/// `nvme.quirks=amzn`: apply the Amazon quirks to every controller (QEMU
/// test hook; real Amazon controllers are recognised by PCI id).
static QUIRK_AMZN: AtomicBool = AtomicBool::new(false);
/// `nvme.rw=0` was given explicitly: keeps even an Amazon root disk read-only.
static RW_FORCED_RO: AtomicBool = AtomicBool::new(false);
/// `nvme.msix=`: 0 = polled, 1 or 2 (unset) = MSI-X wherever the platform has it (x86_64, aarch64 with an ITS).
static MSIX_MODE: AtomicU8 = AtomicU8::new(2);
/// `nvme.queues=<n>`: I/O queue pairs to ask for (1..=MAX_IOQ).
static WANT_QUEUES: AtomicU8 = AtomicU8::new(MAX_IOQ as u8);
/// `nvme.spin=N`: ns an I/O waiter on an interrupt-driven queue spins before it parks (default 0: the completion
/// interrupt wakes it; spinning on a CPU that has other runnable threads delays the very thread whose I/O finished).
static SPIN_IRQ_NS: AtomicU64 = AtomicU64::new(0);
/// `nvme.dbbuf=0`: never use shadow doorbells even when the controller offers them.
static DBBUF_OK: AtomicBool = AtomicBool::new(true);
/// `nvme.irqaff=1`: vector v (I/O queue v-1) interrupts CPU v-1 instead of the boot CPU. Off by default:
/// measured on a 2-vCPU KVM guest it lifts randwrite j16 20 % but costs the 128k rows 15-25 %.
static AFFINITY: AtomicBool = AtomicBool::new(false);
/// `nvme.lat=1`: log2 latency histograms (submit to CQE reaped, CQE reaped to waiter running) in `/proc/nvme`. Off by
/// default: the hot path then pays one relaxed load per command.
static LAT_ON: AtomicBool = AtomicBool::new(false);
/// `nvme.park=timed` (default): I/O waiters on MSI-X queues park with the 2 ms slice and no watchdog thread is started.
/// `nvme.park=untimed` (opt-in): untimed park, the per-controller watchdog (`wd_thread`) recovers a lost interrupt.
static PARK_TIMED: AtomicBool = AtomicBool::new(true);
/// `nvme.dropirq=N` (test only): the I/O MSI-X handler skips its reap on every Nth interrupt, as if it were lost.
static DROP_IRQ_N: AtomicU64 = AtomicU64::new(0);
static DROP_IRQ_CNT: AtomicU64 = AtomicU64::new(0);
/// Watchdog state per controller: parked (no I/O in flight, thread asleep untimed) and its wake source.
static WD_PARKED: [AtomicBool; MAX_CTRLS] = [const { AtomicBool::new(false) }; MAX_CTRLS];
static WD_EV: [IrqWait; MAX_CTRLS] = [const { IrqWait::new() }; MAX_CTRLS];
static WD_ON: [AtomicBool; MAX_CTRLS] = [const { AtomicBool::new(false) }; MAX_CTRLS];
/// Watchdog thread lifetime (module unload): `WD_STOP` asks it to exit, `WD_DONE` is set as its last act.
static WD_STOP: [AtomicBool; MAX_CTRLS] = [const { AtomicBool::new(false) }; MAX_CTRLS];
static WD_DONE: [AtomicBool; MAX_CTRLS] = [const { AtomicBool::new(true) }; MAX_CTRLS];
/// Completions the watchdog found that the interrupt had not delivered, and ticks run.
static WD_RESCUES: AtomicU64 = AtomicU64::new(0);
static WD_TICKS: AtomicU64 = AtomicU64::new(0);
/// Watchdog period, and the tick count after which it also wakes every parked waiter to re-check timeouts/CSTS.
const WD_PERIOD_NS: u64 = 2_000_000;
const WD_SWEEP_TICKS: u64 = 64;
/// Buckets: 0 = under 1 us, b = [2^(b-1), 2^b) us, the last one is 32 ms and up.
const LAT_B: usize = 17;
/// [0] submit to reaped, [1] reaped to the waiter running.
static LAT: [[AtomicU64; LAT_B]; 2] = [const { [const { AtomicU64::new(0) }; LAT_B] }; 2];
fn lat_add(h: usize, ns: u64) {
    let us = ns / 1000;
    let b = ((64 - us.leading_zeros()) as usize).min(LAT_B - 1);
    LAT[h][b].fetch_add(1, Ordering::Relaxed);
}
/// `nvme.zc=0`: no zero-copy DMA to pinned user pages (always bounce through the slot buffers).
static ZC_OK: AtomicBool = AtomicBool::new(true);
/// `nvme.serial=1`: one request at a time per controller (the pre-queueing behaviour; A/B baseline and escape hatch).
static SERIAL: AtomicBool = AtomicBool::new(false);
/// `nvme.io_timeout=<seconds>`: I/O command timeout override (0 = default).
static IO_TIMEOUT_S: AtomicU64 = AtomicU64::new(0);
/// `nvme.noreset=<controller>` (test only): a reset of that controller counts as failed although it stopped, so it is
/// given up as one that hangs would be.
static NO_RESET: AtomicU64 = AtomicU64::new(u64::MAX);

fn parse_cmdline(cmdline: &str) {
    for tok in cmdline.split_ascii_whitespace() {
        match tok {
            "nvme.rw=1" => RW.store(true, Ordering::Relaxed),
            "nvme.rw=0" => { RW.store(false, Ordering::Relaxed); RW_FORCED_RO.store(true, Ordering::Relaxed) }
            "nvme.quirks=amzn" => QUIRK_AMZN.store(true, Ordering::Relaxed),
            t if t.starts_with("nvme.io_timeout=") => {
                if let Ok(v) = t[16..].parse::<u64>() { IO_TIMEOUT_S.store(v, Ordering::Relaxed); }
            }
            t if t.starts_with("nvme.noreset=") => {
                if let Ok(v) = t[13..].parse::<u64>() { NO_RESET.store(v, Ordering::Relaxed); }
            }
            // `blk.rw=` makes the controller writable; the block registry then
            // confines writes to the listed partitions (see blkdev::policy_ro).
            t if t.starts_with("blk.rw=") && t.len() > 7 => RW.store(true, Ordering::Relaxed),
            "nvme.msix=0" => MSIX_MODE.store(0, Ordering::Relaxed),
            "nvme.msix=1" => MSIX_MODE.store(1, Ordering::Relaxed),
            t if t.starts_with("nvme.queues=") => {
                if let Ok(v) = t[12..].parse::<u8>() { WANT_QUEUES.store(v.clamp(1, MAX_IOQ as u8), Ordering::Relaxed); }
            }
            w if w.starts_with("nvme.spin=") => { if let Ok(v) = w[10..].parse::<u64>() { SPIN_IRQ_NS.store(v, Ordering::Relaxed); } }
            "nvme.irqaff=1" => AFFINITY.store(true, Ordering::Relaxed),
            "nvme.irqaff=0" => AFFINITY.store(false, Ordering::Relaxed),
            "nvme.lat=1" => LAT_ON.store(true, Ordering::Relaxed),
            "nvme.park=timed" => PARK_TIMED.store(true, Ordering::Relaxed),
            "nvme.park=untimed" => PARK_TIMED.store(false, Ordering::Relaxed),
            w if w.starts_with("nvme.dropirq=") => { if let Ok(v) = w[13..].parse::<u64>() { DROP_IRQ_N.store(v, Ordering::Relaxed); } }
            "nvme.zc=0" => ZC_OK.store(false, Ordering::Relaxed),
            "nvme.dbbuf=0" => DBBUF_OK.store(false, Ordering::Relaxed),
            "nvme.serial=1" => SERIAL.store(true, Ordering::Relaxed),
            "nvme.apst=keep" => APST_KEEP.store(true, Ordering::Relaxed),
            "nvme.shutdown=0" => SHUTDOWN_ON.store(false, Ordering::Relaxed),
            "nvme.disable=1" | "nvme=off" => DISABLED.store(true, Ordering::Relaxed),
            _ => {}
        }
    }
}

/// True when `nvme.rw=1` was given (writes allowed).
pub fn writes_allowed() -> bool { RW.load(Ordering::Relaxed) }

// ── Logging ──────────────────────────────────────────────────────────────────

macro_rules! nlog {
    ($($arg:tt)*) => {{
        let mut s = String::new();
        let _ = write!(s, "[NVME] ");
        let _ = write!(s, $($arg)*);
        s.push('\n');
        serial_debug(&s);
    }};
}

fn us_since(t0: u64) -> u64 { sched::monotonic_ns().saturating_sub(t0) / 1000 }

/// Printable text of an Identify string field (space padded, ASCII).
fn id_str(b: &[u8]) -> String {
    let mut s: String = b.iter().map(|&c| if (0x20..0x7F).contains(&c) { c as char } else { '?' }).collect();
    while s.ends_with(' ') { s.pop(); }
    while s.starts_with(' ') { s.remove(0); }
    s
}

fn le16(b: &[u8], o: usize) -> u16 { u16::from_le_bytes([b[o], b[o + 1]]) }
fn le32(b: &[u8], o: usize) -> u32 { u32::from_le_bytes(b[o..o + 4].try_into().unwrap()) }
fn le64(b: &[u8], o: usize) -> u64 { u64::from_le_bytes(b[o..o + 8].try_into().unwrap()) }

/// `12.3 GiB`-style size.
fn human(bytes: u64) -> String {
    let mut s = String::new();
    const U: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut v = bytes as u128 * 10;
    let mut i = 0;
    while v >= 10240 && i < U.len() - 1 { v /= 1024; i += 1; }
    let _ = write!(s, "{}.{} {}", v / 10, v % 10, U[i]);
    s
}

// ── Barriers ─────────────────────────────────────────────────────────────────

/// Make queue-memory stores visible to the device before a doorbell write.
#[inline(always)]
fn wmb() {
    #[cfg(target_arch = "aarch64")]
    unsafe { core::arch::asm!("dsb st", options(nostack, preserves_flags)); }
    core::sync::atomic::fence(Ordering::SeqCst);
}

/// Full barrier (Linux `mb()`): a store before it is visible before a load after it. On aarch64
/// `fence(SeqCst)` is only `dmb ish`, which does not order the shadow-doorbell store against the
/// EventIdx load for a device observing through the interconnect: use `dsb sy`.
#[inline(always)]
fn mb() {
    #[cfg(target_arch = "aarch64")]
    unsafe { core::arch::asm!("dsb sy", options(nostack, preserves_flags)); }
    core::sync::atomic::fence(Ordering::SeqCst);
}

/// Order a completion's phase-bit read before reading the rest of it.
#[inline(always)]
fn rmb() {
    #[cfg(target_arch = "aarch64")]
    unsafe { core::arch::asm!("dsb ld", options(nostack, preserves_flags)); }
    core::sync::atomic::fence(Ordering::SeqCst);
}

// ── MMIO ─────────────────────────────────────────────────────────────────────
//
// Register access through explicit single-register `ldr`/`str` on aarch64:
// a `read_volatile` may compile to a pre/post-indexed (writeback) form, whose
// data abort carries no syndrome (ISV = 0), and QEMU's HVF backend aborts on
// it (`Assertion failed: (isv)`), as in hda.rs.

#[inline(always)]
fn mmio_rd32(a: usize) -> u32 {
    #[cfg(target_arch = "aarch64")]
    unsafe { let v: u32; core::arch::asm!("ldr {v:w}, [{a}]", a = in(reg) a, v = out(reg) v, options(nostack, readonly)); v }
    #[cfg(not(target_arch = "aarch64"))]
    unsafe { core::ptr::read_volatile(a as *const u32) }
}

#[inline(always)]
fn mmio_wr32(a: usize, v: u32) {
    #[cfg(target_arch = "aarch64")]
    unsafe { core::arch::asm!("str {v:w}, [{a}]", a = in(reg) a, v = in(reg) v, options(nostack)); }
    #[cfg(not(target_arch = "aarch64"))]
    unsafe { core::ptr::write_volatile(a as *mut u32, v) }
}

// ── Queues ───────────────────────────────────────────────────────────────────

// ── MSI-X wake-up (one vector per controller, shared by admin and I/O CQ) ──

static IRQ_WAIT: [IrqWait; MAX_CTRLS] = [const { IrqWait::new() }; MAX_CTRLS];
static IRQ_COUNT: [AtomicU64; MAX_CTRLS] = [const { AtomicU64::new(0) }; MAX_CTRLS];
/// Longest a sleeping waiter goes without re-checking the CQ.
const IRQ_SLICE_MS: u64 = 2;

/// Queue table the interrupt handler walks: [controller][queue index].
static QTAB: [[AtomicUsize; MAX_IOQ]; MAX_CTRLS] = [const { [const { AtomicUsize::new(0) }; MAX_IOQ] }; MAX_CTRLS];

/// MSI-X handler; ctx = controller index << 8 | table entry. Reaps the I/O CQs on that
/// entry (each completion wakes its own waiter) and wakes the admin waiter on entry 0.
extern "C" fn nvme_irq(ctx: usize) -> IrqReturn {
    let (ci, vec) = (ctx >> 8, ctx & 0xFF);
    if ci >= MAX_CTRLS { return IrqReturn::None; }
    if IRQ_COUNT[ci].fetch_add(1, Ordering::Relaxed) == 0 { serial_debug("[NVME] first MSI-X interrupt\n"); }
    for qi in 0..MAX_IOQ {
        let p = QTAB[ci][qi].load(Ordering::Acquire);
        if p == 0 { continue; }
        let q = unsafe { &*(p as *const IoQ) };
        if q.iv as usize == vec {
            q.irqs.fetch_add(1, Ordering::Relaxed);
            let n = DROP_IRQ_N.load(Ordering::Relaxed);
            if n != 0 && DROP_IRQ_CNT.fetch_add(1, Ordering::Relaxed) % n == n - 1 { continue; }
            q.reap();
        }
    }
    if vec == 0 { IRQ_WAIT[ci].notify(); }
    IrqReturn::Handled
}

struct Queue {
    qid: u16,
    depth: u16,
    sq_phys: usize,
    cq_phys: usize,
    sq: *mut u32,
    cq: *const u32,
    sq_tail: u16,
    cq_head: u16,
    phase: bool,
}

impl Queue {
    /// Allocate and zero an SQ (64-byte entries) and CQ (16-byte entries);
    /// both are aligned to the controller page (buddy blocks of order
    /// `min_order` or more are naturally aligned to their size).
    fn new(qid: u16, depth: u16, min_order: usize) -> Option<Queue> {
        let sq_bytes = depth as usize * 64;
        let cq_bytes = depth as usize * 16;
        let order = |b: usize| -> usize { let mut o = min_order; while (4096usize << o) < b { o += 1; } o };
        let sq_phys = mm::buddy::alloc(order(sq_bytes))?;
        let cq_phys = mm::buddy::alloc(order(cq_bytes))?;
        let sq = mm::phys_to_virt(sq_phys) as *mut u32;
        let cq = mm::phys_to_virt(cq_phys) as *mut u32;
        unsafe {
            core::ptr::write_bytes(sq as *mut u8, 0, 4096 << order(sq_bytes));
            core::ptr::write_bytes(cq as *mut u8, 0, 4096 << order(cq_bytes));
        }
        Some(Queue { qid, depth, sq_phys, cq_phys, sq, cq: cq as *const u32, sq_tail: 0, cq_head: 0, phase: true })
    }

    /// Back to the just-created state (after a controller reset).
    fn reset_ring(&mut self) {
        unsafe {
            core::ptr::write_bytes(self.sq as *mut u8, 0, self.depth as usize * 64);
            core::ptr::write_bytes(self.cq as *mut u8, 0, self.depth as usize * 16);
        }
        wmb();
        self.sq_tail = 0;
        self.cq_head = 0;
        self.phase = true;
    }

    /// Place `cmd` in the next SQ slot, ring the doorbell and poll the CQ
    /// for completion `cid`.
    fn run(&mut self, regs: usize, sq_db: usize, cq_db: usize, cmd: &Cmd, cid: u16, timeout_ns: u64, irq: Option<usize>) -> Result<u32, CmdErr> {
        unsafe {
            let slot = self.sq.add(self.sq_tail as usize * 16);
            for (i, &d) in cmd.0.iter().enumerate() { slot.add(i).write_volatile(d); }
        }
        self.sq_tail = (self.sq_tail + 1) % self.depth;
        wmb();
        mmio_wr32(regs + sq_db, self.sq_tail as u32);

        let w = IoWindow::new();
        let t0 = sched::monotonic_ns();
        let mut spins = 0u32;
        let mut warned = false;
        let mut seen = 0u64;
        loop {
            let e = unsafe { self.cq.add(self.cq_head as usize * 4) };
            let dw3 = unsafe { e.add(3).read_volatile() };
            if ((dw3 >> 16) & 1 != 0) == self.phase {
                rmb();
                let dw0 = unsafe { e.read_volatile() };
                let dw3 = unsafe { e.add(3).read_volatile() };
                self.cq_head += 1;
                if self.cq_head == self.depth { self.cq_head = 0; self.phase = !self.phase; }
                mmio_wr32(regs + cq_db, self.cq_head as u32);
                let got = dw3 as u16;
                if got != cid {
                    // A stale completion (should be impossible with one
                    // command in flight): note it and keep waiting for ours.
                    nlog!("unexpected completion cid {} (waiting for {}) on queue {}", got, cid, self.qid);
                    continue;
                }
                let status = (dw3 >> 17) & 0x7FFF;
                drop(w);
                if status == 0 { return Ok(dw0); }
                return Err(CmdErr::Status {
                    sct: ((status >> 8) & 7) as u8,
                    sc: (status & 0xFF) as u8,
                    dnr: status & (1 << 14) != 0,
                });
            }
            let now = sched::monotonic_ns();
            let waited = now.saturating_sub(t0);
            if !warned && timeout_ns > IO_WARN_NS && waited > IO_WARN_NS {
                warned = true;
                nlog!("command opcode {:#04x} cid {} on queue {} still pending after {} s (reset at {} s)",
                    cmd.0[0] & 0xFF, cid, self.qid, waited / 1_000_000_000, timeout_ns / 1_000_000_000);
            }
            if waited > timeout_ns {
                drop(w);
                let csts = mmio_rd32(regs + REG_CSTS);
                nlog!("command opcode {:#04x} cid {} on queue {} TIMED OUT after {} ms (CSTS {:#x})",
                    cmd.0[0] & 0xFF, cid, self.qid, waited / 1_000_000, csts);
                return Err(CmdErr::Timeout);
            }
            if w.sleepable && waited > 200_000 {
                if let Some(ix) = irq {
                    // Interrupt-driven: park until the CQ interrupt (or the safety slice).
                    IRQ_WAIT[ix].wait(&mut seen, IRQ_SLICE_MS);
                    continue;
                }
                crate::kenv::sleep_until(now + (waited / 8).clamp(50_000, 1_000_000));
                continue;
            }
            spins = spins.wrapping_add(1);
            if spins % 256 == 0 {
                if sched::preempt_disabled() && sched::irqs_masked() { sched::irq_window(); }
                // A dead controller reads all-ones; do not wait 30 s for it.
                let csts = mmio_rd32(regs + REG_CSTS);
                if csts == 0xFFFF_FFFF || csts & CSTS_CFS != 0 {
                    drop(w);
                    nlog!("controller fatal status while waiting (CSTS {:#x})", csts);
                    return Err(CmdErr::Dead);
                }
            }
            core::hint::spin_loop();
        }
    }
}

// ── I/O queues: many commands in flight ──────────────────────────────────────
//
// Every I/O queue pair owns `MAX_SLOTS` command slots. A slot is a command id
// (the slot index), a 64 KiB bounce buffer with its PRP list, and a completion
// record. A submitter claims a slot, fills it, writes the SQ entry under the
// short SQ lock and rings the doorbell. Whoever polls the CQ (a waiter, or the
// MSI-X handler) writes each completion into the slot named by its command id,
// so completions arrive in any order. The CQ lock is only ever *tried* by the
// handler and by waiters; the holder re-checks the phase bit after unlocking, so
// a completion posted while somebody else reaps is never missed.

/// Spin lock for the short queue sections: preemption off while held, never
/// slept under. The interrupt handler only `try_lock`s it.
struct PLock<T> { l: AtomicBool, d: core::cell::UnsafeCell<T> }
unsafe impl<T: Send> Sync for PLock<T> {}
unsafe impl<T: Send> Send for PLock<T> {}
struct PGuard<'a, T> { m: &'a PLock<T> }
impl<T> PLock<T> {
    const fn new(v: T) -> Self { PLock { l: AtomicBool::new(false), d: core::cell::UnsafeCell::new(v) } }
    fn lock(&self) -> PGuard<'_, T> {
        sched::preempt_disable();
        while self.l.compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed).is_err() { core::hint::spin_loop(); }
        PGuard { m: self }
    }
    fn try_lock(&self) -> Option<PGuard<'_, T>> {
        sched::preempt_disable();
        if self.l.compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed).is_ok() { Some(PGuard { m: self }) }
        else { sched::preempt_enable_no_resched(); None }
    }
}
impl<T> core::ops::Deref for PGuard<'_, T> {
    type Target = T;
    fn deref(&self) -> &T { unsafe { &*self.m.d.get() } }
}
impl<T> core::ops::DerefMut for PGuard<'_, T> {
    fn deref_mut(&mut self) -> &mut T { unsafe { &mut *self.m.d.get() } }
}
impl<T> Drop for PGuard<'_, T> {
    fn drop(&mut self) { self.m.l.store(false, Ordering::Release); sched::preempt_enable_no_resched(); }
}

/// Doorbell Buffer Config (admin opcode 0x7C, OACS bit 8).
const ADM_DBBUF: u8 = 0x7C;

/// Shadow doorbell rule (NVMe base spec, Doorbell Buffer Config): a doorbell moved from `old` to `new`
/// needs a real register write only if the controller's EventIdx lies in `[old, new)`, in modulo-2^16
/// arithmetic: the controller promised to look at the shadow again by itself until it reaches EventIdx.
#[inline]
fn need_event(ei: u16, new: u16, old: u16) -> bool { new.wrapping_sub(ei).wrapping_sub(1) < new.wrapping_sub(old) }

/// One queue doorbell (an SQ tail or a CQ head). The owner stores the value it wants the controller to
/// see in `val` (under its own queue lock), then calls [`Db::ring`] after dropping that lock, so the
/// register write, a trapped VM exit of tens of microseconds on an emulated controller, never stalls
/// another CPU that only wants to queue or reap. Writers are serialised by `st` and always publish the
/// newest `val`, so the controller never sees a value go backwards; a ringer that finds the lock
/// busy leaves; the holder re-checks `val` after it unlocks and rings again if it moved.
///
/// With shadow doorbells (`shadow`/`ei` non-zero: virtual addresses of this doorbell's dword in the
/// shadow and EventIdx buffers) the value is stored to memory and the register is written only when
/// the controller's EventIdx asks for it.
struct Db {
    mmio: usize,
    val: AtomicU32,
    /// Value last published (register or shadow); the lock also serialises the writers.
    st: PLock<u16>,
    shadow: AtomicUsize,
    ei: AtomicUsize,
    /// Rings that reached the register.
    mmio_writes: AtomicU64,
    /// Rings that moved the value (register or shadow).
    rings: AtomicU64,
}

impl Db {
    fn new(mmio: usize) -> Db {
        Db { mmio, val: AtomicU32::new(0), st: PLock::new(0), shadow: AtomicUsize::new(0), ei: AtomicUsize::new(0),
             mmio_writes: AtomicU64::new(0), rings: AtomicU64::new(0) }
    }

    /// Publish `val`. `force` (the panic path) never gives up on a busy lock: after a bounded wait it
    /// writes the register directly.
    fn ring(&self, force: bool) {
        loop {
            let g = if force {
                let mut n = 0u32;
                loop {
                    if let Some(g) = self.st.try_lock() { break Some(g); }
                    n += 1;
                    if n > 2_000_000 { break None; }
                    core::hint::spin_loop();
                }
            } else { self.st.try_lock() };
            let Some(mut g) = g else {
                if force { wmb(); mmio_wr32(self.mmio, self.val.load(Ordering::SeqCst)); }
                return;
            };
            // Queue entries first, then the doorbell.
            wmb();
            let v = self.val.load(Ordering::SeqCst) as u16;
            let old = *g;
            if v != old {
                *g = v;
                self.rings.fetch_add(1, Ordering::Relaxed);
                let sh = self.shadow.load(Ordering::Acquire);
                let need = if sh != 0 {
                    unsafe { (sh as *mut u32).write_volatile(v as u32); }
                    // The shadow store must be visible before the EventIdx is read (full barrier).
                    mb();
                    let ei = unsafe { (self.ei.load(Ordering::Acquire) as *const u32).read_volatile() } as u16;
                    need_event(ei, v, old)
                } else { true };
                if need { mmio_wr32(self.mmio, v as u32); self.mmio_writes.fetch_add(1, Ordering::Relaxed); }
            }
            drop(g);
            core::sync::atomic::fence(Ordering::SeqCst);
            if self.val.load(Ordering::SeqCst) as u16 == v { return; }
        }
    }

    /// Back to a fresh queue (controller reset): value 0, shadow off until `enable` runs again.
    fn reset(&self) {
        let mut g = self.st.lock();
        self.shadow.store(0, Ordering::Release);
        self.ei.store(0, Ordering::Release);
        self.val.store(0, Ordering::SeqCst);
        *g = 0;
    }

    /// Switch to shadow doorbells (the buffers are zero and the controller has accepted them).
    fn enable(&self, shadow: usize, ei: usize) {
        let _g = self.st.lock();
        self.ei.store(ei, Ordering::Release);
        self.shadow.store(shadow, Ordering::Release);
    }
}

const SLOT_FREE: u32 = 0;
const SLOT_INFLIGHT: u32 = 1;
const SLOT_DONE: u32 = 2;
/// A controller reset threw the command away; the owner resubmits it.
const SLOT_ABORTED: u32 = 3;

/// Controller-wide flags shared by the queues and the control path.
struct Core {
    /// A controller reset is running: nothing may be queued.
    resetting: AtomicBool,
    /// The controller is gone for good (resets exhausted or failed).
    dead: AtomicBool,
    /// Bumped by every completed reset.
    gen: AtomicU32,
    /// Bumped each time the controller is known to have stopped: a reset saw CC.EN = 0 take effect
    /// (CSTS.RDY clear), or a dead controller lost bus mastering (`CtrlState::fence`). No command
    /// queued before can still be DMAing afterwards.
    disabled: AtomicU64,
    /// Shutdown started: new I/O is refused, in-flight I/O drains.
    closing: AtomicBool,
    /// CC.SHN done.
    shut_down: AtomicBool,
}

struct Slot {
    data: *mut u8,
    data_phys: usize,
    /// PRP list for pages 1..N of `data`.
    prp_phys: usize,
    /// PRP list for a zero-copy command (pages 1..N of the caller's buffer).
    zc_list_phys: usize,
    state: AtomicU32,
    status: AtomicU32,
    dw0: AtomicU32,
    wait: IrqWait,
    /// `nvme.lat=1` stamps: submitted, CQE reaped (monotonic ns).
    t_sub: AtomicU64,
    t_reap: AtomicU64,
}

struct SqState { tail: u16 }

struct IoQ {
    qid: u16,
    /// MSI-X table entry of the completion queue.
    iv: u16,
    depth: u16,
    irq: AtomicBool,
    sq_phys: usize,
    cq_phys: usize,
    sq: *mut u32,
    cq: *const u32,
    /// The two doorbells.
    sqdb: Db,
    cqdb: Db,
    /// Free command slots (bit per slot); claimed and released without a lock.
    free: AtomicU64,
    sqs: PLock<SqState>,
    cqs: PLock<()>,
    /// CQ head in bits 15:0, expected phase in bit 16.
    head: AtomicU32,
    slots: Vec<Slot>,
    freewait: IrqWait,
    free_waiters: AtomicU32,
    inflight: AtomicU32,
    /// Completions that named no in-flight command.
    stale: AtomicU32,
    /// Interrupt handler runs.
    irqs: AtomicU64,
    /// Commands queued.
    cmds: AtomicU64,
}
unsafe impl Send for IoQ {}
unsafe impl Sync for IoQ {}

impl IoQ {
    /// Allocate rings, slots and PRP lists; `limit` is the DMA ceiling (all of it below).
    fn new(qid: u16, iv: u16, depth: u16, page: usize, page_order: usize, regs: usize, stride: usize, limit: u64) -> Option<IoQ> {
        let order = |b: usize| -> usize { let mut o = page_order; while (4096usize << o) < b { o += 1; } o };
        let ok = |p: usize, n: usize| (p + n) as u64 <= limit;
        let (sq_b, cq_b) = (depth as usize * 64, depth as usize * 16);
        let sq_phys = mm::buddy::alloc(order(sq_b))?;
        let cq_phys = mm::buddy::alloc(order(cq_b))?;
        if !ok(sq_phys, sq_b) || !ok(cq_phys, cq_b) { return None; }
        let sq = mm::phys_to_virt(sq_phys) as *mut u32;
        let cq = mm::phys_to_virt(cq_phys) as *mut u32;
        unsafe {
            core::ptr::write_bytes(sq as *mut u8, 0, 4096 << order(sq_b));
            core::ptr::write_bytes(cq as *mut u8, 0, 4096 << order(cq_b));
        }
        let prp_phys = mm::buddy::alloc(page_order)?;
        if !ok(prp_phys, page) { return None; }
        let zc_bytes = MAX_SLOTS * ZC_LIST_STRIDE;
        let zc_phys = mm::buddy::alloc(order(zc_bytes))?;
        if !ok(zc_phys, zc_bytes) { return None; }
        unsafe { core::ptr::write_bytes(mm::phys_to_virt(zc_phys) as *mut u8, 0, zc_bytes); }
        unsafe { core::ptr::write_bytes(mm::phys_to_virt(prp_phys) as *mut u8, 0, page); }
        let mut slots = Vec::with_capacity(MAX_SLOTS);
        let slot_pages = SLOT_BYTES / page;
        for i in 0..MAX_SLOTS {
            let data_phys = mm::buddy::alloc(order(SLOT_BYTES))?;
            if !ok(data_phys, SLOT_BYTES) { return None; }
            let list_phys = prp_phys + i * PRP_LIST_STRIDE;
            unsafe {
                let l = mm::phys_to_virt(list_phys) as *mut u64;
                for j in 1..slot_pages { l.add(j - 1).write_volatile((data_phys + j * page) as u64); }
            }
            slots.push(Slot {
                data: mm::phys_to_virt(data_phys) as *mut u8,
                data_phys,
                prp_phys: list_phys,
                zc_list_phys: zc_phys + i * ZC_LIST_STRIDE,
                state: AtomicU32::new(SLOT_FREE),
                status: AtomicU32::new(0),
                dw0: AtomicU32::new(0),
                wait: IrqWait::new(),
                t_sub: AtomicU64::new(0),
                t_reap: AtomicU64::new(0),
            });
        }
        Some(IoQ {
            qid, iv, depth,
            irq: AtomicBool::new(false),
            sq_phys, cq_phys, sq, cq: cq as *const u32,
            sqdb: Db::new(regs + DOORBELL_BASE + (2 * qid as usize) * stride),
            cqdb: Db::new(regs + DOORBELL_BASE + (2 * qid as usize + 1) * stride),
            free: AtomicU64::new((1u64 << MAX_SLOTS) - 1),
            sqs: PLock::new(SqState { tail: 0 }),
            cqs: PLock::new(()),
            head: AtomicU32::new(1 << 16),
            slots,
            freewait: IrqWait::new(),
            free_waiters: AtomicU32::new(0),
            inflight: AtomicU32::new(0),
            stale: AtomicU32::new(0),
            irqs: AtomicU64::new(0),
            cmds: AtomicU64::new(0),
        })
    }

    fn is_irq(&self) -> bool { self.irq.load(Ordering::Relaxed) }

    /// `q1 sqdb N cqdb N irq N`: doorbell register writes (and doorbell updates, `/N`) and interrupts.
    fn db_line(&self) -> String {
        alloc::format!("q{} sqdb {}/{} cqdb {}/{} irq {}{}", self.qid,
            self.sqdb.mmio_writes.load(Ordering::Relaxed), self.sqdb.rings.load(Ordering::Relaxed),
            self.cqdb.mmio_writes.load(Ordering::Relaxed), self.cqdb.rings.load(Ordering::Relaxed),
            self.irqs.load(Ordering::Relaxed), if self.sqdb.shadow.load(Ordering::Relaxed) != 0 { " shadow" } else { "" })
    }

    /// Take a free slot (its bounce buffer is now the caller's). Lock-free; never waits.
    fn claim(&self, _nowait: bool) -> Option<usize> {
        let mut f = self.free.load(Ordering::Acquire);
        loop {
            if f == 0 { return None; }
            let s = f.trailing_zeros() as usize;
            match self.free.compare_exchange_weak(f, f & !(1u64 << s), Ordering::AcqRel, Ordering::Acquire) {
                Ok(_) => { self.inflight.fetch_add(1, Ordering::SeqCst); return Some(s); }
                Err(x) => f = x,
            }
        }
    }

    fn has_free(&self) -> bool { self.free.load(Ordering::Acquire) != 0 }

    fn release(&self, s: usize) {
        self.slots[s].state.store(SLOT_FREE, Ordering::Release);
        self.inflight.fetch_sub(1, Ordering::Relaxed);
        self.free.fetch_or(1u64 << s, Ordering::AcqRel);
        if self.free_waiters.load(Ordering::Relaxed) != 0 { self.freewait.notify(); }
    }

    /// Put `cmd` (command id = slot) in the SQ and record the new tail; [`IoQ::ring`] tells the
    /// controller. False when a reset is running or the controller is dead (or, with `nowait`, the
    /// lock is busy): nothing was queued.
    fn queue(&self, core: &Core, s: usize, mut cmd: Cmd, nowait: bool) -> bool {
        let mut g = if nowait { match self.sqs.try_lock() { Some(g) => g, None => return false } } else { self.sqs.lock() };
        if core.resetting.load(Ordering::SeqCst) || core.dead.load(Ordering::SeqCst) { return false; }
        cmd.0[0] = (cmd.0[0] & 0xFFFF) | (s as u32) << 16;
        if LAT_ON.load(Ordering::Relaxed) { self.slots[s].t_sub.store(sched::monotonic_ns(), Ordering::Relaxed); }
        self.cmds.fetch_add(1, Ordering::Relaxed);
        self.slots[s].state.store(SLOT_INFLIGHT, Ordering::Release);
        unsafe {
            let e = self.sq.add(g.tail as usize * 16);
            for (i, &d) in cmd.0.iter().enumerate() { e.add(i).write_volatile(d); }
        }
        g.tail = (g.tail + 1) % self.depth;
        self.sqdb.val.store(g.tail as u32, Ordering::SeqCst);
        true
    }

    /// Doorbell for everything queued so far; takes no queue lock.
    fn ring(&self, force: bool) { self.sqdb.ring(force); }

    /// True when the CQ holds an entry nobody consumed yet.
    fn pending(&self) -> bool {
        let h = self.head.load(Ordering::Acquire);
        let dw3 = unsafe { self.cq.add((h & 0xFFFF) as usize * 4 + 3).read_volatile() };
        ((dw3 >> 16) & 1 != 0) == ((h >> 16) & 1 != 0)
    }

    /// Consume every visible completion once (no-op when another CPU holds the CQ).
    fn reap_once(&self) -> u32 {
        let Some(g) = self.cqs.try_lock() else { return 0 };
        let h = self.head.load(Ordering::Relaxed);
        let mut head = (h & 0xFFFF) as u16;
        let mut phase = (h >> 16) & 1 != 0;
        let mut n = 0u32;
        loop {
            let e = unsafe { self.cq.add(head as usize * 4) };
            let dw3 = unsafe { e.add(3).read_volatile() };
            if ((dw3 >> 16) & 1 != 0) != phase { break; }
            rmb();
            let dw0 = unsafe { e.read_volatile() };
            let cid = (dw3 & 0xFFFF) as usize;
            head += 1;
            if head == self.depth { head = 0; phase = !phase; }
            n += 1;
            match self.slots.get(cid) {
                Some(slot) if slot.state.load(Ordering::Acquire) == SLOT_INFLIGHT => {
                    slot.dw0.store(dw0, Ordering::Relaxed);
                    slot.status.store((dw3 >> 17) & 0x7FFF, Ordering::Relaxed);
                    if LAT_ON.load(Ordering::Relaxed) {
                        let now = sched::monotonic_ns();
                        lat_add(0, now.saturating_sub(slot.t_sub.load(Ordering::Relaxed)));
                        slot.t_reap.store(now, Ordering::Relaxed);
                    }
                    slot.state.store(SLOT_DONE, Ordering::Release);
                    slot.wait.notify();
                }
                _ => { self.stale.fetch_add(1, Ordering::Relaxed); }
            }
        }
        if n != 0 {
            self.head.store(head as u32 | (phase as u32) << 16, Ordering::Release);
            self.cqdb.val.store(head as u32, Ordering::SeqCst);
        }
        drop(g);
        // One CQ doorbell per batch, written without the CQ lock held.
        if n != 0 { self.cqdb.ring(false); }
        n
    }

    /// Reap, then look once more after the lock is gone (see the section comment).
    fn reap(&self) {
        for _ in 0..8 {
            self.reap_once();
            if !self.pending() { break; }
        }
    }

    /// A controller reset (hardware disabled): forget the rings and abort every
    /// command that was in flight; finished-but-unclaimed results stay.
    fn quiesce(&self) {
        let mut s = self.sqs.lock();
        let _c = self.cqs.lock();
        unsafe {
            core::ptr::write_bytes(self.sq as *mut u8, 0, self.depth as usize * 64);
            core::ptr::write_bytes(self.cq as *mut u8, 0, self.depth as usize * 16);
        }
        wmb();
        s.tail = 0;
        self.sqdb.reset();
        self.cqdb.reset();
        self.head.store(1 << 16, Ordering::Release);
        for slot in &self.slots {
            if slot.state.compare_exchange(SLOT_INFLIGHT, SLOT_ABORTED, Ordering::AcqRel, Ordering::Relaxed).is_ok() {
                slot.wait.notify();
            }
        }
        self.freewait.notify();
    }
}

/// Why a command failed.
#[derive(Clone, Copy, Debug)]
enum CmdErr {
    /// Completion status: (status code type, status code, do-not-retry).
    Status { sct: u8, sc: u8, dnr: bool },
    Timeout,
    /// The controller is marked dead (earlier timeout or fatal status).
    Dead,
}

impl core::fmt::Display for CmdErr {
    fn fmt(&self, f: &mut core::fmt::Formatter) -> core::fmt::Result {
        match self {
            CmdErr::Status { sct, sc, dnr } => write!(f, "status SCT {:#x} SC {:#04x}{}", sct, sc, if *dnr { " DNR" } else { "" }),
            CmdErr::Timeout => write!(f, "TIMEOUT"),
            CmdErr::Dead => write!(f, "controller dead"),
        }
    }
}

/// A 64-byte submission entry.
#[derive(Clone, Copy)]
struct Cmd([u32; 16]);

impl Cmd {
    fn new(opcode: u8, nsid: u32) -> Cmd {
        let mut c = [0u32; 16];
        c[0] = opcode as u32;
        c[1] = nsid;
        Cmd(c)
    }
    fn prp(mut self, prp1: u64, prp2: u64) -> Cmd {
        self.0[6] = prp1 as u32;
        self.0[7] = (prp1 >> 32) as u32;
        self.0[8] = prp2 as u32;
        self.0[9] = (prp2 >> 32) as u32;
        self
    }
    fn dw(mut self, i: usize, v: u32) -> Cmd { self.0[i] = v; self }
}

/// Wait policy for one command (see the module docs). Preemption is off for
/// the command when the caller runs with IRQs masked and may not sleep, so
/// the interrupt windows the poll opens take the tick but never switch tasks.
struct IoWindow { open: bool, sleepable: bool }
impl IoWindow {
    fn new() -> Self {
        let masked = sched::irqs_masked() && sched::current_pid() != 0;
        let sleepable = masked && sched::irqctx::can_sleep();
        let open = masked && !sleepable;
        if open { sched::preempt_disable(); }
        IoWindow { open, sleepable }
    }
}
impl Drop for IoWindow {
    fn drop(&mut self) { if self.open { sched::preempt_enable_no_resched(); } }
}

// ── Controller ───────────────────────────────────────────────────────────────

/// Mutable controller state: only touched with `Ctrl::st` held.
struct CtrlState {
    pci: PciFunction,
    regs: usize,
    stride: usize,
    admin: Queue,
    /// The I/O queue pairs (qid 1..=n) and the flags they share with the control path.
    ioqs: &'static [IoQ],
    core: &'static Core,
    /// Set Features Number of Queues argument, replayed by a reset.
    nq_dw11: u32,
    cid: u16,
    /// The admin path timed out or hit a fatal status; a reset may revive it.
    dead: bool,
    /// One page for Identify / log data.
    scratch_phys: usize,
    /// Bring-up parameters a reset replays.
    index: usize,
    to_ms: u64,
    mpsmin: u32,
    /// Resets are allowed only once bring-up finished and before shutdown.
    can_reset: bool,
    /// Controller resets since boot.
    resets: u32,
    /// APST was turned off at bring-up; a reset restores the firmware
    /// default, so it is turned off again.
    apst_off: bool,
    /// Index into `IRQ_WAIT` when the controller runs on MSI-X (admin queue).
    irq: Option<usize>,
    /// Physical pages of the shadow doorbell and EventIdx buffers (zeroed, one controller page each)
    /// when the controller advertises Doorbell Buffer Config and `nvme.dbbuf=0` was not given.
    dbbuf: Option<(usize, usize)>,
    /// The controller accepted them (the I/O queues use shadow doorbells).
    dbbuf_on: bool,
    /// Shut down by the suspend hook, not yet set up again.
    asleep: bool,
}

unsafe impl Send for CtrlState {}

/// Controller identity for by-id links and sysfs (`Identify Controller`).
#[derive(Clone, Copy)]
pub struct Ident {
    pub model: [u8; 40],
    pub mlen: u8,
    pub serial: [u8; 20],
    pub slen: u8,
    /// Amazon vendor-specific device name (`/dev/xvda`), bytes 3072..3103.
    pub ebs: [u8; 32],
    pub elen: u8,
    pub amzn: bool,
}

/// True for the PCI ids of Amazon's NVMe controllers (EBS, instance store).
pub fn is_amazon_id(vendor: u16, device: u16) -> bool {
    vendor == 0x1d0f && matches!(device, 0x0061 | 0x8061 | 0xcd00 | 0xcd01 | 0xcd02)
}

fn fill(dst: &mut [u8], src: &str) -> u8 {
    let n = src.len().min(dst.len());
    dst[..n].copy_from_slice(&src.as_bytes()[..n]);
    n as u8
}

/// Identity of NVMe disk `name` (`nvme<C>n<NSID>`) and its namespace id.
pub fn ident(name: &str) -> Option<(Ident, u32)> {
    let rest = name.strip_prefix("nvme")?;
    let (c, n) = rest.split_once('n')?;
    let (c, n) = (c.parse::<usize>().ok()?, n.parse::<u32>().ok()?);
    let ctrl = CTRLS.lock().iter().find(|k| k.index == c).copied()?;
    Some((ctrl.ident, n))
}

/// Writable-root policy for Amazon controllers: the disk holding the booted
/// root (`is_boot(disk name)`) is made writable without `nvme.rw=1`, unless
/// `nvme.rw=0` was given. Other NVMe disks and every non-Amazon controller
/// (the laptop dual-boot case) keep the read-only default.
pub fn amazon_root_writable(is_boot: &dyn Fn(&str) -> bool) {
    if RW_FORCED_RO.load(Ordering::Relaxed) { return; }
    let ctrls: Vec<&'static Ctrl> = CTRLS.lock().clone();
    for c in ctrls {
        if !c.amzn || !c.read_only.load(Ordering::Relaxed) { continue; }
        let mut n = 1u32;
        while n <= 64 {
            let mut name = String::new();
            let _ = write!(name, "nvme{}n{}", c.index, n);
            if is_boot(&name) {
                c.read_only.store(false, Ordering::SeqCst);
                nlog!("nvme{}: Amazon controller holds the booted root; writes enabled (nvme.rw=0 opts out)", c.index);
                break;
            }
            n += 1;
        }
    }
}

struct Ctrl {
    st: KMutex<CtrlState>,
    core: &'static Core,
    ioqs: &'static [IoQ],
    regs: usize,
    page: usize,
    /// Held across a whole request with `nvme.serial=1`.
    serial: KMutex<()>,
    /// Most commands seen in flight on one queue.
    max_inflight: AtomicU64,
    index: usize,
    pci: PciFunction,
    /// Largest data transfer per command, bytes.
    max_xfer: usize,
    /// Largest zero-copy command, bytes (0: zero-copy off).
    max_zc: usize,
    /// DMA ceiling for the caller's pages.
    dma_limit: u64,
    rtd3e_us: u32,
    timeout_ms: u64,
    vwc: bool,
    /// Dataset Management supported (ONCS bit 2).
    dsm: bool,
    /// Amazon (EBS / instance-store) controller.
    amzn: bool,
    /// I/O command timeout before a controller reset.
    io_timeout_ns: u64,
    ident: Ident,
    read_only: AtomicBool,
    warned_ro: AtomicBool,
    // Statistics, printed at shutdown.
    rd_cmds: AtomicU64,
    rd_bytes: AtomicU64,
    wr_cmds: AtomicU64,
    wr_bytes: AtomicU64,
    flushes: AtomicU64,
    fua_logged: AtomicBool,
    flush_logged: AtomicBool,
    max_ns: AtomicU64,
    errors: AtomicU64,
    /// The controller runs on MSI-X (statistics line).
    msix_on: AtomicBool,
}

impl CtrlState {
    fn r32(&self, off: usize) -> u32 { mmio_rd32(self.regs + off) }
    fn w32(&self, off: usize, v: u32) { mmio_wr32(self.regs + off, v) }
    fn w64(&self, off: usize, v: u64) { self.w32(off, v as u32); self.w32(off + 4, (v >> 32) as u32); }

    fn sq_doorbell(&self, qid: u16) -> usize { DOORBELL_BASE + (2 * qid as usize) * self.stride }
    fn cq_doorbell(&self, qid: u16) -> usize { DOORBELL_BASE + (2 * qid as usize + 1) * self.stride }

    /// Submit `cmd` on the admin queue (`io == false`) or the I/O queue and
    /// poll for its completion. Returns completion DW0. A timeout or a fatal
    /// controller status marks the controller dead.
    fn exec(&mut self, cmd: Cmd, timeout_ns: u64) -> Result<u32, CmdErr> {
        let mut attempt = 0u32;
        loop {
            let r = self.submit(cmd, timeout_ns);
            if !matches!(r, Err(CmdErr::Timeout) | Err(CmdErr::Dead)) || !self.can_reset || self.asleep { return r; }
            // `submit` marked the controller dead; a reset may revive it.
            if attempt >= MAX_RESETS {
                nlog!("nvme{}: command opcode {:#04x} failed after {} controller resets; controller marked dead",
                    self.index, cmd.0[0] & 0xFF, attempt);
                self.kill();
                return r;
            }
            attempt += 1;
            self.resets += 1;
            nlog!("nvme{}: controller reset (attempt {}/{}, {} since boot)", self.index, attempt, MAX_RESETS, self.resets);
            let t = sched::monotonic_ns();
            match self.reset() {
                Ok(()) => {
                    self.dead = false;
                    nlog!("nvme{}: controller reset done in {} us; re-submitting opcode {:#04x}",
                        self.index, us_since(t), cmd.0[0] & 0xFF);
                }
                Err(why) => {
                    nlog!("nvme{}: controller reset failed: {}; controller marked dead", self.index, why);
                    return r;
                }
            }
        }
    }

    /// The controller is gone: cut its DMA off, refuse everything and fail whatever waits. In this
    /// order: a waiter that sees `dead` or an aborted slot must already find the fence counted.
    fn kill(&mut self) {
        self.dead = true;
        self.can_reset = false;
        if !self.fence() {
            nlog!("nvme{}: bus mastering cannot be turned off; the pages of commands in flight stay pinned", self.index);
        }
        self.core.dead.store(true, Ordering::SeqCst);
        for q in self.ioqs { q.quiesce(); }
    }

    /// Stop the DMA of a controller that did not answer a reset: clear Bus Master Enable, as Linux does
    /// with `pci_disable_device` when it gives a controller up. The read back is not answered before the
    /// memory writes the function sent earlier have arrived. A function that no longer answers at all
    /// (configuration space and registers read all-ones) is off the bus. True, and counted in
    /// `Core::disabled`, when the controller can reach memory no more.
    fn fence(&mut self) -> bool {
        if self.pci.command() != 0xFFFF { self.pci.set_bus_master(false); }
        let c = self.pci.command();
        let stopped = if c == 0xFFFF { self.r32(REG_CSTS) == 0xFFFF_FFFF } else { c & PCI_CMD_BUS_MASTER == 0 };
        if stopped { self.core.disabled.fetch_add(1, Ordering::SeqCst); }
        stopped
    }

    /// Controller reset: refuse new commands, disable, forget every in-flight one
    /// (their owners resubmit), re-initialise the admin queue, enable, re-create the
    /// I/O queue pairs on their existing (zeroed) memory. Admin commands here go
    /// through `submit`, so a failure never recurses. A failed reset kills the controller, before any
    /// owner of a command in flight is woken.
    fn reset(&mut self) -> Result<(), &'static str> {
        self.core.resetting.store(true, Ordering::SeqCst);
        let r = self.reset_hw();
        if r.is_err() { self.kill(); }
        self.core.gen.fetch_add(1, Ordering::SeqCst);
        self.core.resetting.store(false, Ordering::SeqCst);
        for q in self.ioqs { q.freewait.notify(); }
        r
    }

    fn reset_hw(&mut self) -> Result<(), &'static str> {
        self.dead = true; // until the I/O queues are back
        let cc = self.r32(REG_CC);
        if cc == 0xFFFF_FFFF { return Err("registers read all-ones"); }
        self.w32(REG_CC, cc & !CC_EN & !CC_SHN_MASK);
        if self.wait_ready(false, self.to_ms).is_err() { return Err("CSTS.RDY did not clear within CAP.TO"); }
        if NO_RESET.load(Ordering::Relaxed) == self.index as u64 { return Err("failure injected (nvme.noreset)"); }
        self.core.disabled.fetch_add(1, Ordering::SeqCst);
        self.admin.reset_ring();
        for q in self.ioqs { q.quiesce(); }
        let ad = self.admin.depth as u32;
        self.w32(REG_INTMS, 0xFFFF_FFFF);
        self.w32(REG_AQA, ((ad - 1) << 16) | (ad - 1));
        self.w64(REG_ASQ, self.admin.sq_phys as u64);
        self.w64(REG_ACQ, self.admin.cq_phys as u64);
        self.w32(REG_CC, CC_EN | (self.mpsmin << 7) | (6 << 16) | (4 << 20));
        if self.wait_ready(true, self.to_ms).is_err() { return Err("controller did not become ready within CAP.TO"); }
        self.dead = false;
        if self.ioqs.is_empty() { return Err("no I/O queue to re-create"); }
        if self.apst_off {
            unsafe { core::ptr::write_bytes(mm::phys_to_virt(self.scratch_phys) as *mut u8, 0, 4096); }
            let _ = self.submit(Cmd::new(ADM_SET_FEATURES, 0).dw(10, FEAT_APST).dw(11, 0).prp(self.scratch_phys as u64, 0), ADMIN_TIMEOUT_NS);
        }
        let _ = self.submit(Cmd::new(ADM_SET_FEATURES, 0).dw(10, FEAT_NUM_QUEUES).dw(11, self.nq_dw11), ADMIN_TIMEOUT_NS);
        let ioqs = self.ioqs;
        for q in ioqs {
            if self.create_queue(q).is_err() { self.dead = true; return Err("re-creating an I/O queue pair failed"); }
        }
        self.setup_dbbuf();
        Ok(())
    }

    /// Orderly shutdown: delete the I/O queues, CC.SHN = normal, wait for CSTS.SHST = complete (bounded by RTD3E, at
    /// least 5 s and at most 20 s, like Linux's `shutdown_timeout`). Returns the last CSTS. `sleep`: the wait may block.
    fn shut(&mut self, rtd3e_us: u32, sleep: bool) -> u32 {
        let t = sched::monotonic_ns();
        for q in self.ioqs.iter().rev() {
            let _ = self.submit(Cmd::new(ADM_DELETE_SQ, 0).dw(10, q.qid as u32), ADMIN_TIMEOUT_NS);
            let _ = self.submit(Cmd::new(ADM_DELETE_CQ, 0).dw(10, q.qid as u32), ADMIN_TIMEOUT_NS);
        }
        let cc = self.r32(REG_CC);
        self.w32(REG_CC, (cc & !CC_SHN_MASK) | CC_SHN_NORMAL);
        let limit_ms = (rtd3e_us as u64 / 1000).clamp(5_000, 20_000);
        loop {
            let csts = self.r32(REG_CSTS);
            if csts & CSTS_SHST_MASK == CSTS_SHST_DONE || csts == 0xFFFF_FFFF { return csts; }
            if sched::monotonic_ns().saturating_sub(t) > limit_ms * 1_000_000 { return csts; }
            if sleep { crate::kenv::sleep_until(sched::monotonic_ns() + 1_000_000); } else { core::hint::spin_loop(); }
        }
    }

    /// Create the CQ then the SQ of `q` (interrupts on the CQ when the queue runs on MSI-X).
    fn create_queue(&mut self, q: &IoQ) -> Result<(), CmdErr> {
        let qsz = ((q.depth as u32 - 1) << 16) | q.qid as u32;
        let ien = if q.is_irq() { 3 } else { 1 };
        self.submit(Cmd::new(ADM_CREATE_CQ, 0).prp(q.cq_phys as u64, 0).dw(10, qsz).dw(11, (q.iv as u32) << 16 | ien), ADMIN_TIMEOUT_NS)?;
        self.submit(Cmd::new(ADM_CREATE_SQ, 0).prp(q.sq_phys as u64, 0).dw(10, qsz).dw(11, (q.qid as u32) << 16 | 1), ADMIN_TIMEOUT_NS)?;
        Ok(())
    }

    /// One admin submission, no reset: a timeout or fatal status marks the
    /// admin path dead.
    fn submit(&mut self, mut cmd: Cmd, timeout_ns: u64) -> Result<u32, CmdErr> {
        if self.dead { return Err(CmdErr::Dead); }
        self.cid = self.cid.wrapping_add(1);
        let cid = self.cid;
        cmd.0[0] = (cmd.0[0] & 0xFFFF) | (cid as u32) << 16;
        let (regs, sq_db, cq_db) = (self.regs, self.sq_doorbell(0), self.cq_doorbell(0));
        let irq = self.irq;
        let r = self.admin.run(regs, sq_db, cq_db, &cmd, cid, timeout_ns, irq);
        if matches!(r, Err(CmdErr::Timeout) | Err(CmdErr::Dead)) { self.dead = true; }
        r
    }

    fn admin(&mut self, cmd: Cmd) -> Result<u32, CmdErr> { self.exec(cmd, ADMIN_TIMEOUT_NS) }

    /// Hand the controller the shadow doorbell and EventIdx buffers (Doorbell Buffer Config) and, once it
    /// accepts, switch every I/O queue to them. Both pages are zeroed first, matching queues that start
    /// empty. The configuration lives only until the controller is disabled, so a reset calls this again.
    /// Any failure leaves the plain doorbells in use. Admin queue doorbells always stay registers.
    fn setup_dbbuf(&mut self) {
        let Some((sp, ep)) = self.dbbuf else { return };
        self.dbbuf_on = false;
        let (sv, ev) = (mm::phys_to_virt(sp), mm::phys_to_virt(ep));
        unsafe {
            core::ptr::write_bytes(sv as *mut u8, 0, 4096);
            core::ptr::write_bytes(ev as *mut u8, 0, 4096);
        }
        wmb();
        match self.submit(Cmd::new(ADM_DBBUF, 0).prp(sp as u64, ep as u64), ADMIN_TIMEOUT_NS) {
            Ok(_) => {
                for q in self.ioqs {
                    let (so, co) = ((2 * q.qid as usize) * self.stride, (2 * q.qid as usize + 1) * self.stride);
                    q.sqdb.enable(sv + so, ev + so);
                    q.cqdb.enable(sv + co, ev + co);
                }
                self.dbbuf_on = true;
                nlog!("nvme{}: shadow doorbells on (Doorbell Buffer Config)", self.index);
            }
            Err(e) => nlog!("nvme{}: Doorbell Buffer Config failed: {}; register doorbells", self.index, e),
        }
    }

    /// Identify with CNS `cns` into the scratch page; returns a copy.
    fn identify(&mut self, cns: u32, nsid: u32) -> Result<Vec<u8>, CmdErr> {
        unsafe { core::ptr::write_bytes(mm::phys_to_virt(self.scratch_phys) as *mut u8, 0, 4096); }
        let c = Cmd::new(ADM_IDENTIFY, nsid).prp(self.scratch_phys as u64, 0).dw(10, cns);
        self.admin(c)?;
        Ok(self.scratch_copy(4096))
    }

    fn scratch_copy(&self, n: usize) -> Vec<u8> {
        let mut v = alloc::vec![0u8; n];
        unsafe { core::ptr::copy_nonoverlapping(mm::phys_to_virt(self.scratch_phys) as *const u8, v.as_mut_ptr(), n); }
        v
    }

    /// Wait for CSTS.RDY == `want`, bounded by `timeout_ms`.
    fn wait_ready(&self, want: bool, timeout_ms: u64) -> Result<u64, u32> {
        let t0 = sched::monotonic_ns();
        loop {
            let csts = self.r32(REG_CSTS);
            if csts == 0xFFFF_FFFF { return Err(csts); }
            if (csts & CSTS_RDY != 0) == want { return Ok(us_since(t0)); }
            if want && csts & CSTS_CFS != 0 { return Err(csts); }
            if sched::monotonic_ns().saturating_sub(t0) > timeout_ms * 1_000_000 { return Err(csts); }
            if sched::irqctx::can_sleep() && sched::current_pid() != 0 {
                crate::kenv::sleep_until(sched::monotonic_ns() + 1_000_000);
            } else {
                core::hint::spin_loop();
            }
        }
    }
}

// ── Controller I/O: submit, wait, retry, recover ─────────────────────────────

/// One request: a read, write or flush of `len` bytes at `lba` through `ptr`.
/// `pages` (non-null) names `len / 4096` pinned pages by physical address: the data goes there with no bounce copy.
struct Req { op: u8, lba: u64, ptr: *mut u8, len: usize, fua: bool, pages: *const u64, err: Option<CmdErr>,
             /// Zero-copy only: `Core::disabled` when a command was queued that never ended.
             hung: Option<u64>,
             /// Merged write: `nsegs` `(ptr, len)` pairs in order replace `ptr` (null/0 otherwise).
             segs: *const (*const u8, usize), nsegs: usize }

/// Copy `len` bytes at byte offset `off` of a merged write's segments to `dst`.
unsafe fn copy_segs(segs: *const (*const u8, usize), nsegs: usize, mut off: usize, mut dst: *mut u8, mut len: usize) {
    for i in 0..nsegs {
        let (p, l) = *segs.add(i);
        if off >= l { off -= l; continue; }
        let n = (l - off).min(len);
        core::ptr::copy_nonoverlapping(p.add(off), dst, n);
        dst = dst.add(n);
        len -= n;
        off = 0;
        if len == 0 { return; }
    }
}

/// One command's worth of a request.
/// `sent`: `Core::disabled` just after the command was queued, until its completion is seen.
#[derive(Clone, Copy)]
struct Chunk { r: usize, off: usize, len: usize, slot: usize, gen: u32, tries: u32, t0: u64, limit: u64, aborted: bool, done: bool, sent: Option<u64> }

/// Commands whose table is on the stack: a submit of no more needs no memory, and a longer one without memory for its
/// table goes this many at a time. 512 bytes.
const FEW_CHUNKS: usize = 8;

const NO_SLOT: usize = usize::MAX;

enum Wait { Done(u32), Aborted, Timeout, Fatal }

impl Ctrl {
    /// The I/O queue of the CPU running this code (queues are per CPU, modulo their number).
    fn pick_queue(&self) -> &IoQ {
        &self.ioqs[crate::kenv::ipi::cpu_id() % self.ioqs.len()]
    }

    /// Wait for slot `s` of `q` to complete. Any waiter reaps the CQ, so
    /// completions of other commands are filed on the way.
    fn wait_slot(&self, q: &IoQ, s: usize, t0: u64, limit_ns: u64) -> Wait {
        let slot = &q.slots[s];
        let w = IoWindow::new();
        let mut spins = 0u32;
        // The slot's event count is cumulative: start from it, or the first park returns at once.
        let mut seen = slot.wait.seen();
        let mut warned = false;
        let mut last_csts = t0;
        loop {
            match slot.state.load(Ordering::Acquire) {
                SLOT_DONE => {
                    if LAT_ON.load(Ordering::Relaxed) { lat_add(1, sched::monotonic_ns().saturating_sub(slot.t_reap.load(Ordering::Relaxed))); }
                    return Wait::Done(slot.status.load(Ordering::Relaxed));
                }
                SLOT_ABORTED => return Wait::Aborted,
                _ => {}
            }
            q.reap();
            if slot.state.load(Ordering::Acquire) != SLOT_INFLIGHT { continue; }
            let now = sched::monotonic_ns();
            let waited = now.saturating_sub(t0);
            if !warned && limit_ns > IO_WARN_NS && waited > IO_WARN_NS {
                warned = true;
                nlog!("nvme{}: command cid {} on queue {} still pending after {} s (abort at {} s)",
                    self.index, s, q.qid, waited / 1_000_000_000, limit_ns / 1_000_000_000);
            }
            if waited > limit_ns {
                let csts = mmio_rd32(self.regs + REG_CSTS);
                nlog!("nvme{}: command cid {} on queue {} TIMED OUT after {} ms (CSTS {:#x})", self.index, s, q.qid, waited / 1_000_000, csts);
                return Wait::Timeout;
            }
            if w.sleepable && waited > if q.is_irq() { SPIN_IRQ_NS.load(Ordering::Relaxed) } else { 200_000 } {
                if now.saturating_sub(last_csts) > 100_000_000 {
                    last_csts = now;
                    let csts = mmio_rd32(self.regs + REG_CSTS);
                    if csts == 0xFFFF_FFFF || csts & CSTS_CFS != 0 {
                        nlog!("nvme{}: controller fatal status while waiting (CSTS {:#x})", self.index, csts);
                        return Wait::Fatal;
                    }
                }
                if q.is_irq() {
                    if PARK_TIMED.load(Ordering::Relaxed) || !WD_ON[self.index].load(Ordering::Relaxed) {
                        slot.wait.wait(&mut seen, IRQ_SLICE_MS);
                    } else {
                        // No timer per park: the interrupt or the controller watchdog (`wd_thread`) wakes this slot.
                        slot.wait.wait_untimed(&mut seen);
                    }
                } else {
                    crate::kenv::sleep_until(now + (waited / 8).clamp(50_000, 1_000_000));
                }
                continue;
            }
            spins = spins.wrapping_add(1);
            if spins % 256 == 0 {
                if sched::preempt_disabled() && sched::irqs_masked() { sched::irq_window(); }
                // A dead controller reads all-ones; do not wait 30 s for it.
                let csts = mmio_rd32(self.regs + REG_CSTS);
                if csts == 0xFFFF_FFFF || csts & CSTS_CFS != 0 {
                    nlog!("nvme{}: controller fatal status while waiting (CSTS {:#x})", self.index, csts);
                    return Wait::Fatal;
                }
            }
            core::hint::spin_loop();
        }
    }

    /// Wake the watchdog if it is parked idle. Called after the slot was claimed (`inflight` > 0, SeqCst) and
    /// before the doorbell: the watchdog parks, then re-checks `inflight`, so one side always sees the other.
    #[inline]
    fn wd_arm(&self) {
        if WD_PARKED[self.index].load(Ordering::SeqCst) { WD_EV[self.index].notify(); }
    }

    fn any_inflight(&self) -> bool { self.ioqs.iter().any(|q| q.inflight.load(Ordering::SeqCst) != 0) }

    /// The controller watchdog: while any command is in flight, every 2 ms reap every queue (a lost MSI-X costs at most
    /// one period) and notify the slots that are DONE (their waiter may be parked untimed). Every `WD_SWEEP_TICKS` it
    /// also wakes every non-free slot so waiters re-check the I/O timeout and CSTS. Idle: parks untimed until `wd_arm`.
    fn wd_thread(&'static self) {
        let ix = self.index;
        let mut seen = WD_EV[ix].seen();
        let mut idle_ticks = 0u32;
        let mut tick = 0u64;
        loop {
            if WD_STOP[ix].load(Ordering::SeqCst) || sched::kthread::should_stop() { break; }
            if !self.any_inflight() {
                idle_ticks += 1;
                if idle_ticks > 2 {
                    WD_PARKED[ix].store(true, Ordering::SeqCst);
                    if !self.any_inflight() { WD_EV[ix].wait_untimed(&mut seen); }
                    WD_PARKED[ix].store(false, Ordering::SeqCst);
                    idle_ticks = 0;
                    if WD_STOP[ix].load(Ordering::SeqCst) { break; }
                    continue;
                }
            } else {
                idle_ticks = 0;
            }
            crate::kenv::sleep_until(sched::monotonic_ns() + WD_PERIOD_NS);
            if WD_STOP[ix].load(Ordering::SeqCst) { break; }
            WD_TICKS.fetch_add(1, Ordering::Relaxed);
            tick += 1;
            let sweep = tick % WD_SWEEP_TICKS == 0;
            for q in self.ioqs {
                if !q.is_irq() { continue; }
                let mut n = 0;
                for _ in 0..8 { let k = q.reap_once(); n += k; if k == 0 && !q.pending() { break; } }
                if n != 0 { WD_RESCUES.fetch_add(n as u64, Ordering::Relaxed); }
                for sl in &q.slots {
                    let st = sl.state.load(Ordering::Acquire);
                    if st == SLOT_DONE || (sweep && st != SLOT_FREE) { sl.wait.notify(); }
                }
            }
        }
        WD_DONE[ix].store(true, Ordering::SeqCst);
    }

    /// No slot to claim (all in use by other threads) or a reset is running:
    /// park until one frees up (queue-full backpressure).
    fn wait_idle(&self, q: &IoQ) {
        let w = IoWindow::new();
        q.free_waiters.fetch_add(1, Ordering::SeqCst);
        let t0 = sched::monotonic_ns();
        let mut seen = 0u64;
        let mut spins = 0u32;
        loop {
            q.reap();
            if (q.has_free() && !self.core.resetting.load(Ordering::Acquire)) || self.core.dead.load(Ordering::Acquire) { break; }
            let now = sched::monotonic_ns();
            if now.saturating_sub(t0) > 10_000_000 { break; }
            if w.sleepable {
                if q.is_irq() { q.freewait.wait(&mut seen, 1); } else { crate::kenv::sleep_until(now + 100_000); }
            } else {
                spins = spins.wrapping_add(1);
                if spins % 256 == 0 && sched::preempt_disabled() && sched::irqs_masked() { sched::irq_window(); }
                core::hint::spin_loop();
            }
        }
        q.free_waiters.fetch_sub(1, Ordering::SeqCst);
    }

    /// Reset the controller unless another thread already did since `gen`.
    fn recover(&self, gen: u32) {
        let mut st = self.st.lock();
        self.recover_locked(&mut st, gen);
    }

    fn recover_locked(&self, st: &mut CtrlState, gen: u32) {
        if self.core.gen.load(Ordering::SeqCst) != gen || self.core.dead.load(Ordering::SeqCst) { return; }
        if !st.can_reset { st.kill(); return; }
        st.resets += 1;
        nlog!("nvme{}: controller reset ({} since boot) with I/O in flight", self.index, st.resets);
        let t = sched::monotonic_ns();
        match st.reset() {
            Ok(()) => nlog!("nvme{}: controller reset done in {} us; aborted commands are resubmitted", self.index, us_since(t)),
            Err(why) => {
                nlog!("nvme{}: controller reset failed: {}; controller marked dead", self.index, why);
            }
        }
    }

    /// Run every request of `reqs`, many commands at once: requests split into
    /// commands of at most `max_xfer`, each queued as soon as a slot is free, all
    /// completions collected in any order. Commands aborted by a controller reset
    /// are resubmitted, a command that times out is aborted and then the controller
    /// reset. Each request's `err` carries its first failure. Needs no memory.
    fn exec_reqs(&self, nsid: u32, ss: usize, reqs: &mut [Req], nowait: bool) {
        let _serial = if SERIAL.load(Ordering::Relaxed) { Some(self.serial.lock()) } else { None };
        let q = self.pick_queue();
        let t_all = sched::monotonic_ns();
        // (bytes per command, commands) of a request.
        let split = |r: &Req| {
            let mx = if r.pages.is_null() { self.max_xfer } else { self.max_zc };
            (mx, if r.op == IO_FLUSH || r.op == IO_DSM || r.len == 0 { 1 } else { r.len.div_ceil(mx) })
        };
        let idle = Chunk { r: 0, off: 0, len: 0, slot: NO_SLOT, gen: 0, tries: 0, t0: 0, limit: self.io_timeout_ns, aborted: false, done: false, sent: None };
        let total: usize = reqs.iter().map(|r| split(r).1).sum();
        let (mut few, mut many) = ([idle; FEW_CHUNKS], Vec::new());
        let ch: &mut [Chunk] = if total <= FEW_CHUNKS || many.try_reserve_exact(total).is_err() { &mut few } else { many.resize(total, idle); &mut many };
        let (mut i, mut k) = (0usize, 0usize);
        loop {
            let mut n = 0usize;
            while n < ch.len() && i < reqs.len() {
                let r = &reqs[i];
                let (mx, cnt) = split(r);
                let off = k * mx;
                ch[n] = Chunk { r: i, off, len: if r.op == IO_FLUSH || r.op == IO_DSM { 0 } else { (r.len - off).min(mx) }, ..idle };
                n += 1;
                k += 1;
                if k == cnt { i += 1; k = 0; }
            }
            if n == 0 { break; }
            self.exec_chunks(q, nsid, ss, reqs, &mut ch[..n], nowait);
        }
        self.max_ns.fetch_max(sched::monotonic_ns().saturating_sub(t_all), Ordering::Relaxed);
    }

    /// Run the commands `ch` of `reqs` until each has completed or failed.
    fn exec_chunks(&self, q: &IoQ, nsid: u32, ss: usize, reqs: &mut [Req], ch: &mut [Chunk], nowait: bool) {
        let page = self.page;
        let mut left = ch.len();
        let fail = |reqs: &mut [Req], c: &mut Chunk, e: CmdErr, left: &mut usize| {
            if reqs[c.r].err.is_none() { reqs[c.r].err = Some(e); }
            // Kept apart from `err`: another command of the request may have failed first, with a status.
            if let Some(d) = c.sent {
                if self.core.disabled.load(Ordering::SeqCst) == d { reqs[c.r].hung = Some(d); }
            }
            c.done = true;
            *left -= 1;
        };
        while left > 0 {
            if self.core.dead.load(Ordering::Acquire) {
                for c in ch.iter_mut().filter(|c| !c.done) { fail(reqs, c, CmdErr::Dead, &mut left); }
                break;
            }
            if self.core.closing.load(Ordering::Acquire) || self.core.shut_down.load(Ordering::Acquire) {
                for c in ch.iter_mut().filter(|c| !c.done && c.slot == NO_SLOT) { fail(reqs, c, CmdErr::Dead, &mut left); }
                if left == 0 { break; }
            }
            // 1. Queue as many commands as there are free slots; one doorbell.
            let mut queued = false;
            let mut blocked = false;
            if !self.core.resetting.load(Ordering::Acquire) {
                for c in ch.iter_mut() {
                    if c.done || c.slot != NO_SLOT { continue; }
                    if self.core.closing.load(Ordering::Acquire) { break; }
                    let Some(s) = q.claim(nowait) else { blocked = true; break };
                    let slot = &q.slots[s];
                    let r = &reqs[c.r];
                    let cmd = if r.op == IO_FLUSH {
                        Cmd::new(IO_FLUSH, nsid)
                    } else if r.op == IO_DSM {
                        // One range (attributes 0, blocks, first block) in the slot's buffer; CDW10 = ranges - 1,
                        // CDW11 bit 2 = deallocate.
                        unsafe {
                            let d = slot.data as *mut u32;
                            d.write_volatile(0);
                            d.add(1).write_volatile((r.len / ss) as u32);
                            d.add(2).write_volatile(r.lba as u32);
                            d.add(3).write_volatile((r.lba >> 32) as u32);
                        }
                        Cmd::new(IO_DSM, nsid).prp(slot.data_phys as u64, 0).dw(10, 0).dw(11, 1 << 2)
                    } else {
                        let (prp1, p2) = if r.pages.is_null() {
                            if r.op == IO_WRITE {
                                unsafe { if r.nsegs != 0 { copy_segs(r.segs, r.nsegs, c.off, slot.data, c.len); } else { core::ptr::copy_nonoverlapping(r.ptr.add(c.off), slot.data, c.len); } }
                            }
                            (slot.data_phys as u64, match c.len.div_ceil(page) {
                                0 | 1 => 0,
                                2 => (slot.data_phys + page) as u64,
                                _ => slot.prp_phys as u64,
                            })
                        } else {
                            // Zero-copy: PRP1 = first page, PRP2 = second page or the list of the rest.
                            let np = c.len / 4096;
                            let pg = unsafe { core::slice::from_raw_parts(r.pages.add(c.off / 4096), np) };
                            let p2 = match np {
                                0 | 1 => 0,
                                2 => pg[1],
                                _ => unsafe {
                                    let l = mm::phys_to_virt(slot.zc_list_phys) as *mut u64;
                                    for (j, &p) in pg[1..].iter().enumerate() { l.add(j).write_volatile(p); }
                                    slot.zc_list_phys as u64
                                },
                            };
                            (pg[0], p2)
                        };
                        let slba = r.lba + (c.off / ss) as u64;
                        let nlb = (c.len / ss) as u32;
                        Cmd::new(r.op, nsid)
                            .prp(prp1, p2)
                            .dw(10, slba as u32)
                            .dw(11, (slba >> 32) as u32)
                            .dw(12, (nlb - 1) | if r.fua { 1 << 30 } else { 0 })
                    };
                    c.gen = self.core.gen.load(Ordering::Acquire);
                    if q.queue(&self.core, s, cmd, nowait) {
                        c.slot = s;
                        // Read after queueing: a stop counted in between only makes this too careful.
                        c.sent = Some(self.core.disabled.load(Ordering::SeqCst));
                        c.t0 = sched::monotonic_ns();
                        c.limit = self.io_timeout_ns;
                        c.aborted = false;
                        queued = true;
                    } else {
                        q.release(s);
                        blocked = true;
                        break;
                    }
                }
                if queued {
                    self.wd_arm();
                    q.ring(nowait);
                    self.max_inflight.fetch_max(q.inflight.load(Ordering::Relaxed) as u64, Ordering::Relaxed);
                }
            } else {
                blocked = true;
            }
            // 2. Collect.
            let mut waited_any = false;
            for c in ch.iter_mut() {
                if c.slot == NO_SLOT { continue; }
                waited_any = true;
                let s = c.slot;
                match self.wait_slot(q, s, c.t0, c.limit) {
                    Wait::Done(status) => {
                        let (op, ptr) = (reqs[c.r].op, reqs[c.r].ptr);
                        if status == 0 && op == IO_READ && !reqs[c.r].pages.is_null() {
                            // Zero-copy: the data is already in the caller's pages.
                        } else if status == 0 && op == IO_READ {
                            unsafe { core::ptr::copy_nonoverlapping(q.slots[s].data, ptr.add(c.off), c.len); }
                        }
                        q.release(s);
                        c.slot = NO_SLOT;
                        c.sent = None;
                        if status == 0 {
                            match op {
                                IO_READ => { self.rd_cmds.fetch_add(1, Ordering::Relaxed); self.rd_bytes.fetch_add(c.len as u64, Ordering::Relaxed); }
                                IO_WRITE => { self.wr_cmds.fetch_add(1, Ordering::Relaxed); self.wr_bytes.fetch_add(c.len as u64, Ordering::Relaxed); }
                                IO_DSM => {}
                                _ => { self.flushes.fetch_add(1, Ordering::Relaxed); }
                            }
                            c.done = true;
                            left -= 1;
                        } else {
                            let (sct, sc, dnr) = (((status >> 8) & 7) as u8, (status & 0xFF) as u8, status & (1 << 14) != 0);
                            // Command Abort Requested / Aborted due to SQ deletion: not the
                            // command's fault, run it again.
                            if sct == 0 && (sc == 0x07 || sc == 0x08) && !dnr && c.tries < MAX_RESETS {
                                c.tries += 1;
                            } else {
                                fail(reqs, c, CmdErr::Status { sct, sc, dnr }, &mut left);
                            }
                        }
                    }
                    Wait::Aborted => {
                        q.release(s);
                        c.slot = NO_SLOT;
                        c.tries += 1;
                        if c.tries > MAX_RESETS { fail(reqs, c, CmdErr::Timeout, &mut left); }
                    }
                    Wait::Timeout => {
                        if !c.aborted {
                            // Ask the controller to abort it, then give it a grace period.
                            c.aborted = true;
                            c.t0 = sched::monotonic_ns();
                            c.limit = ABORT_GRACE_NS;
                            // The Abort is advisory: a controller that cannot answer it in
                            // a couple of seconds is reset right away.
                            let mut st = self.st.lock();
                            let r = st.submit(Cmd::new(ADM_ABORT, 0).dw(10, (s as u32) << 16 | q.qid as u32), ABORT_CMD_NS);
                            if matches!(r, Err(CmdErr::Timeout) | Err(CmdErr::Dead)) && !st.asleep { st.dead = false; self.recover_locked(&mut st, c.gen); }
                        } else {
                            self.recover(c.gen);
                        }
                    }
                    Wait::Fatal => self.recover(c.gen),
                }
            }
            // 3. Nothing of ours in flight and nothing to queue: backpressure.
            if !waited_any && blocked && left > 0 {
                // The panic path never waits for a lock or a slot.
                if nowait {
                    for c in ch.iter_mut().filter(|c| !c.done) { fail(reqs, c, CmdErr::Dead, &mut left); }
                    break;
                }
                self.wait_idle(q);
            }
        }
    }
}

/// One namespace as the block registry sees it.
struct Ns {
    ctrl: &'static Ctrl,
    nsid: u32,
    lba_shift: u32,
    sectors: u64,
    name: &'static str,
}

impl Ns {
    fn ss(&self) -> usize { 1usize << self.lba_shift }

    fn check(&self, lba: u64, len: usize) -> Result<(), BlkErr> {
        let ss = self.ss();
        if len == 0 || len % ss != 0 { return Err(BlkErr::BadBuffer); }
        let n = (len / ss) as u64;
        if lba.checked_add(n).map_or(true, |e| e > self.sectors) { return Err(BlkErr::OutOfRange); }
        Ok(())
    }

    fn log_fail(&self, r: &Req) {
        let op = match r.op { IO_WRITE => "WRITE", IO_READ => "READ", IO_DSM => "DISCARD", _ => "FLUSH" };
        if let Some(e) = r.err {
            self.ctrl.errors.fetch_add(1, Ordering::Relaxed);
            nlog!("{}: {} lba {} x {} failed: {}", self.name, op, r.lba, r.len / self.ss(), e);
        }
    }

    /// Read or write `len` bytes at `lba` through the slot bounce buffers, in
    /// commands of at most `max_xfer` bytes, all in flight together.
    fn rw(&self, write: bool, fua: bool, lba: u64, ptr: *mut u8, len: usize, nowait: bool) -> Result<(), BlkErr> {
        self.check(lba, len)?;
        let c = self.ctrl;
        let mut r = [Req { op: if write { IO_WRITE } else { IO_READ }, lba, ptr, len, fua, pages: core::ptr::null(), err: None, hung: None, segs: core::ptr::null(), nsegs: 0 }];
        c.exec_reqs(self.nsid, self.ss(), &mut r, nowait);
        if r[0].err.is_some() { self.log_fail(&r[0]); return Err(BlkErr::Io); }
        Ok(())
    }

    fn refuse_write(&self) -> BlkErr {
        if !self.ctrl.warned_ro.swap(true, Ordering::Relaxed) {
            nlog!("{}: write refused: NVMe is read-only (boot with nvme.rw=1 to allow writes)", self.name);
        }
        BlkErr::ReadOnly
    }
}

impl BlockDevice for Ns {
    fn sector_size(&self) -> u32 { self.ss() as u32 }
    fn capacity_sectors(&self) -> u64 { self.sectors }
    fn read_sectors(&self, lba: u64, buf: &mut [u8]) -> Result<(), BlkErr> {
        self.rw(false, false, lba, buf.as_mut_ptr(), buf.len(), false)
    }
    fn write_sectors(&self, lba: u64, buf: &[u8]) -> Result<(), BlkErr> {
        if self.ctrl.read_only.load(Ordering::Relaxed) { return Err(self.refuse_write()); }
        // `exec_reqs` only reads from the pointer for a write.
        self.rw(true, false, lba, buf.as_ptr() as *mut u8, buf.len(), false)
    }
    /// VWC=0: a completed write is already on media (flush is not sent).
    fn has_volatile_cache(&self) -> bool { self.ctrl.vwc }
    /// Zero-copy: the controller DMAs to/from the caller's pinned pages (PRP list from their physical
    /// addresses), up to `max_zc` per command (MDTS-bounded, larger requests are split).
    fn dma_epoch(&self) -> u64 { self.ctrl.core.disabled.load(Ordering::SeqCst) }
    fn rw_pages(&self, write: bool, lba: u64, pages: &[u64]) -> Option<Result<(), BlkErr>> {
        let c = self.ctrl;
        if c.max_zc == 0 || pages.is_empty() || self.ss() > 4096 { return None; }
        if pages.iter().any(|&p| p & 4095 != 0 || p.saturating_add(4096) > c.dma_limit) { return None; }
        if write && c.read_only.load(Ordering::Relaxed) { return Some(Err(self.refuse_write())); }
        let len = pages.len() * 4096;
        if let Err(e) = self.check(lba, len) { return Some(Err(e)); }
        let mut r = [Req { op: if write { IO_WRITE } else { IO_READ }, lba, ptr: core::ptr::null_mut(), len, fua: false, pages: pages.as_ptr(), err: None, hung: None, segs: core::ptr::null(), nsegs: 0 }];
        c.exec_reqs(self.nsid, self.ss(), &mut r, false);
        if r[0].err.is_some() {
            self.log_fail(&r[0]);
            // One of the commands had no completion, and the controller is not known to have stopped since
            // that command was queued (again): it may still be writing into the caller's pages.
            if r[0].hung == Some(c.core.disabled.load(Ordering::SeqCst)) { return Some(Err(BlkErr::Hung)); }
            return Some(Err(BlkErr::Io));
        }
        Some(Ok(()))
    }
    /// FUA only matters with a volatile cache; Linux likewise uses it iff VWC is present.
    fn supports_fua(&self) -> bool { self.ctrl.vwc }
    /// REQ_PREFLUSH: Flush first (every write that COMPLETED before this call is a finished
    /// command, so the Flush that follows covers it); REQ_FUA: the FUA bit on this write.
    /// With VWC=0 a completed write is durable and both are no-ops.
    fn write_sectors_flags(&self, lba: u64, buf: &[u8], flags: u32) -> Result<(), BlkErr> {
        if self.ctrl.read_only.load(Ordering::Relaxed) { return Err(self.refuse_write()); }
        let vwc = self.ctrl.vwc;
        if flags & crate::blockdev::WRITE_PREFLUSH != 0 && vwc { self.flush()?; }
        let fua = vwc && flags & crate::blockdev::WRITE_FUA != 0;
        if fua && !self.ctrl.fua_logged.swap(true, Ordering::Relaxed) {
            nlog!("{}: first FUA write (CDW12 bit 30 set; VWC=1)", self.name);
        }
        self.rw(true, fua, lba, buf.as_ptr() as *mut u8, buf.len(), false)
    }
    /// Panic path: never wait for a queue lock.
    fn try_write_sectors(&self, lba: u64, buf: &[u8]) -> Result<(), BlkErr> {
        if self.ctrl.read_only.load(Ordering::Relaxed) { return Err(BlkErr::ReadOnly); }
        let c = self.ctrl;
        if c.core.resetting.load(Ordering::Relaxed) || c.core.dead.load(Ordering::Relaxed) { return Err(BlkErr::Io); }
        self.rw(true, false, lba, buf.as_ptr() as *mut u8, buf.len(), true)
    }
    /// Every request of the batch is queued at once (up to the free slots) and the
    /// completions come back in any order.
    fn submit_batch(&self, reqs: &mut [BlkReq<'_>]) -> alloc::vec::Vec<Result<(), BlkErr>> {
        let mut out: alloc::vec::Vec<Result<(), BlkErr>> = alloc::vec::Vec::with_capacity(reqs.len());
        let mut rq: alloc::vec::Vec<Req> = alloc::vec::Vec::with_capacity(reqs.len());
        let mut idx: alloc::vec::Vec<usize> = alloc::vec::Vec::with_capacity(reqs.len());
        // Segment tables of merged writes; they must outlive `exec_reqs` (Vec heap buffers do not move).
        let mut tabs: alloc::vec::Vec<alloc::vec::Vec<(*const u8, usize)>> = alloc::vec::Vec::new();
        for (i, r) in reqs.iter_mut().enumerate() {
            let ro = self.ctrl.read_only.load(Ordering::Relaxed);
            let write = r.buf.is_write();
            let len = r.buf.len();
            let pre = if write && ro { Err(self.refuse_write()) } else { self.check(r.lba, len) };
            out.push(pre);
            if pre.is_ok() {
                let (ptr, segs, nsegs) = match &mut r.buf {
                    BlkBuf::Read(b) => (b.as_mut_ptr(), core::ptr::null(), 0),
                    BlkBuf::Write(b) => (b.as_ptr() as *mut u8, core::ptr::null(), 0),
                    BlkBuf::WriteV(v) => {
                        tabs.push(v.iter().map(|s| (s.as_ptr(), s.len())).collect());
                        let t = tabs.last().unwrap();
                        (core::ptr::null_mut(), t.as_ptr(), t.len())
                    }
                };
                rq.push(Req { op: if write { IO_WRITE } else { IO_READ }, lba: r.lba, ptr, len, fua: false, pages: core::ptr::null(), err: None, hung: None, segs, nsegs });
                idx.push(i);
            }
        }
        if !rq.is_empty() {
            self.ctrl.exec_reqs(self.nsid, self.ss(), &mut rq, false);
            for (k, r) in rq.iter().enumerate() {
                if r.err.is_some() { self.log_fail(r); out[idx[k]] = Err(BlkErr::Io); }
            }
        }
        out
    }
    fn discard(&self, lba: u64, nsect: u32) -> Result<(), BlkErr> {
        let c = self.ctrl;
        if c.read_only.load(Ordering::Relaxed) { return Err(self.refuse_write()); }
        if !c.dsm { return Err(BlkErr::Unsupported); }
        let len = nsect as usize * self.ss();
        self.check(lba, len)?;
        let mut r = [Req { op: IO_DSM, lba, ptr: core::ptr::null_mut(), len, fua: false, pages: core::ptr::null(), err: None, hung: None, segs: core::ptr::null(), nsegs: 0 }];
        c.exec_reqs(self.nsid, self.ss(), &mut r, false);
        if r[0].err.is_some() { self.log_fail(&r[0]); return Err(BlkErr::Io); }
        Ok(())
    }
    /// Deallocate is defined for every single block; a namespace's preferred granularity is only a hint.
    fn discard_limits(&self) -> Option<crate::blockdev::DiscardLimits> {
        self.ctrl.dsm.then_some(crate::blockdev::DiscardLimits { granularity: 1, alignment: 0, max: u32::MAX })
    }
    /// The controller's per-command limit (MDTS-bounded; grows with PRP lists).
    fn max_transfer(&self) -> usize { self.ctrl.max_xfer }
    fn queued(&self) -> bool { true }
    fn flush(&self) -> Result<(), BlkErr> {
        // Read-only: nothing was written, and Flush is on the never-send list.
        let c = self.ctrl;
        match crate::flush_logic::nvme_flush_plan(c.read_only.load(Ordering::Relaxed), c.vwc, c.core.shut_down.load(Ordering::Acquire)) {
            crate::flush_logic::NvmeFlushPlan::Send => {}
            // CC.SHN already committed the cache (shutdown_all in the prepare phase).
            _ => return Ok(()),
        }
        if !c.flush_logged.swap(true, Ordering::Relaxed) { nlog!("{}: first Flush command sent (VWC=1)", self.name); }
        let mut r = [Req { op: IO_FLUSH, lba: 0, ptr: core::ptr::null_mut(), len: 0, fua: false, pages: core::ptr::null(), err: None, hung: None, segs: core::ptr::null(), nsegs: 0 }];
        c.exec_reqs(self.nsid, self.ss(), &mut r, false);
        if r[0].err.is_some() { self.log_fail(&r[0]); return Err(BlkErr::Io); }
        Ok(())
    }
    fn removable(&self) -> bool { false }
    fn name_class(&self) -> &'static str { "nvme" }
    fn read_only(&self) -> bool { self.ctrl.read_only.load(Ordering::Relaxed) }
    fn disk_name(&self) -> Option<&'static str> { Some(self.name) }
}

static CTRLS: spin::Mutex<Vec<&'static Ctrl>> = spin::Mutex::new(Vec::new());

// ── Probe ────────────────────────────────────────────────────────────────────

fn known_model(vendor: u16, device: u16) -> &'static str {
    match (vendor, device) {
        (0x144d, 0xa808) => " (Samsung SM981/PM981/PM983 / 970 EVO)",
        (0x144d, 0xa804) => " (Samsung SM961/PM961 / 960 EVO)",
        (0x144d, 0xa809) => " (Samsung PM991)",
        (0x144d, 0xa80a) => " (Samsung PM9A1 / 980 PRO)",
        (0x1b36, 0x0010) => " (QEMU NVMe)",
        _ => "",
    }
}

fn bar0(dev: &PciDevice) -> Option<(usize, u64, u64)> {
    let f = dev.function();
    let s = f.size_bars();
    let b = s.bars.iter().find(|b| b.index == 0 && !b.io)?;
    if b.base == 0 || b.size == 0 { return None; }
    let va = mm::kva::ioremap(b.base, b.size.max(0x2000) as usize, mm::kva::CacheMode::Uncached)?;
    Some((va, b.base, b.size))
}

/// Bring up controller `dev`; register its namespaces. Errors are logged.
fn probe(dev: &PciDevice, index: usize) {
    let t_all = sched::monotonic_ns();
    let f = dev.function();
    nlog!("nvme{}: PCI {:02x}:{:02x}.{} {:04x}:{:04x}{} class {:02x}{:02x}{:02x}",
        index, dev.bus, dev.dev, dev.func, dev.vendor_id, dev.device_id,
        known_model(dev.vendor_id, dev.device_id), dev.class, dev.subclass, dev.prog_if);

    // Memory decode + bus master, INTx off (polled driver).
    let cmd0 = f.command();
    f.set_command(cmd0 | crate::kenv::pci::CMD_MEMORY | crate::kenv::pci::CMD_BUS_MASTER | crate::kenv::pci::PCI_CMD_INTX_DISABLE);
    let (regs, bar_phys, bar_size) = match bar0(dev) {
        Some(b) => b,
        None => { nlog!("nvme{}: BAR0 missing or unassigned; skipped", index); return; }
    };
    let msix = f.find_capability(crate::kenv::pci::cap::MSIX).map(|c| (f.read16(c + 2) & 0x7FF) + 1);
    let msi = f.find_capability(crate::kenv::pci::cap::MSI).is_some();
    nlog!("nvme{}: BAR0 {:#x} size {} KiB; PCI command {:#06x} -> {:#06x}; MSI-X {}, MSI {}; interrupt mode: polled (INTx disabled, all vectors masked)",
        index, bar_phys, bar_size / 1024, cmd0, f.command(),
        match msix { Some(n) => alloc::format!("{} vectors", n), None => String::from("absent") },
        if msi { "present" } else { "absent" });
    if let Some(pm) = f.find_capability(crate::kenv::pci::cap::PM) {
        let pmcsr = f.read16(pm + 4);
        if pmcsr & 3 != 0 {
            nlog!("nvme{}: PCI power state D{}; moving to D0", index, pmcsr & 3);
            f.write16(pm + 4, pmcsr & !3);
            crate::kenv::sleep_until(sched::monotonic_ns() + 10_000_000);
        }
    }

    let rd32 = |o: usize| mmio_rd32(regs + o);
    let cap = rd32(REG_CAP) as u64 | (rd32(REG_CAP + 4) as u64) << 32;
    if cap == u64::MAX {
        nlog!("nvme{}: CAP reads all-ones (device not responding); skipped", index);
        return;
    }
    let vs = rd32(REG_VS);
    let cc0 = rd32(REG_CC);
    let csts0 = rd32(REG_CSTS);
    let mqes = (cap & 0xFFFF) as u32 + 1;
    let to_ms = ((cap >> 24) & 0xFF).max(1) * 500;
    let dstrd = ((cap >> 32) & 0xF) as u32;
    let css = (cap >> 37) & 0xFF;
    let mpsmin = ((cap >> 48) & 0xF) as u32;
    let mpsmax = ((cap >> 52) & 0xF) as u32;
    nlog!("nvme{}: CAP {:#018x}: MQES {} CQR {} AMS {:#x} TO {} ms DSTRD {} (stride {} B) NSSRS {} CSS {:#x} BPS {} MPSMIN {} KiB MPSMAX {} KiB CMBS {} PMRS {}",
        index, cap, mqes, (cap >> 16) & 1, (cap >> 17) & 3, to_ms, dstrd, 4u32 << dstrd, (cap >> 36) & 1, css,
        (cap >> 45) & 1, 4u32 << mpsmin, 4u32 << mpsmax, (cap >> 57) & 1, (cap >> 56) & 1);
    nlog!("nvme{}: VS {}.{}.{}; as found: CC {:#x} (EN {} SHN {} MPS {} IOSQES {} IOCQES {}) CSTS {:#x} (RDY {} CFS {} SHST {} PP {})",
        index, vs >> 16, (vs >> 8) & 0xFF, vs & 0xFF,
        cc0, cc0 & 1, (cc0 >> 14) & 3, (cc0 >> 7) & 0xF, (cc0 >> 16) & 0xF, (cc0 >> 20) & 0xF,
        csts0, csts0 & 1, (csts0 >> 1) & 1, (csts0 >> 2) & 3, (csts0 >> 5) & 1);
    if css & 1 == 0 {
        nlog!("nvme{}: NVM command set not supported (CSS {:#x}); skipped", index, css);
        return;
    }
    let page = 4096usize << mpsmin;
    if page > 65536 {
        nlog!("nvme{}: minimum page size {} too large; skipped", index, page);
        return;
    }

    let amzn = is_amazon_id(dev.vendor_id, dev.device_id) || QUIRK_AMZN.load(Ordering::Relaxed);
    let io_override = IO_TIMEOUT_S.load(Ordering::Relaxed);
    let io_timeout_ns = if io_override != 0 { io_override * 1_000_000_000 }
        else if amzn { AMZN_IO_TIMEOUT_NS } else { IO_TIMEOUT_NS };
    if amzn {
        nlog!("nvme{}: Amazon quirks: DMA addresses limited to 48 bits, I/O timeout {} s (warn at {} s)",
            index, io_timeout_ns / 1_000_000_000, IO_WARN_NS / 1_000_000_000);
    }

    // DMA memory: admin queues, scratch page, bounce buffer, PRP list.
    let admin_depth = (ADMIN_QDEPTH as u32).min(mqes) as u16;
    let io_depth = (IO_QDEPTH as u32).min(mqes) as u16;
    let page_order = { let mut o = 0; while (4096usize << o) < page { o += 1; } o };
    let alloc = || -> Option<(Queue, usize)> {
        let admin = Queue::new(0, admin_depth, page_order)?;
        let scratch = mm::buddy::alloc(page_order)?;
        Some((admin, scratch))
    };
    let (admin, scratch_phys) = match alloc() {
        Some(a) => a,
        None => { nlog!("nvme{}: out of memory for queues; skipped", index); return; }
    };
    if amzn {
        let end = |p: usize, n: usize| (p + n) as u64;
        if end(scratch_phys, page) > AMZN_DMA_LIMIT || admin.sq_phys as u64 >= AMZN_DMA_LIMIT
            || admin.cq_phys as u64 >= AMZN_DMA_LIMIT {
            nlog!("nvme{}: DMA buffer above the 48-bit limit of Amazon controllers; skipped", index);
            return;
        }
    }
    let core: &'static Core = Box::leak(Box::new(Core {
        resetting: AtomicBool::new(false),
        dead: AtomicBool::new(false),
        gen: AtomicU32::new(0),
        disabled: AtomicU64::new(0),
        closing: AtomicBool::new(false),
        shut_down: AtomicBool::new(false),
    }));
    let mut st = CtrlState {
        pci: f,
        regs,
        stride: 4usize << dstrd,
        admin,
        ioqs: &[],
        core,
        nq_dw11: 0,
        cid: 0,
        dead: false,
        scratch_phys,
        index,
        to_ms,
        mpsmin,
        can_reset: false,
        resets: 0,
        apst_off: false,
        irq: None,
        dbbuf: None,
        dbbuf_on: false,
        asleep: false,
    };

    // Mask every vector (pin-based / single MSI): we poll.
    st.w32(REG_INTMS, 0xFFFF_FFFF);

    // ── Disable (the firmware may have left it enabled, or mid-transition).
    let t = sched::monotonic_ns();
    let cc = st.r32(REG_CC);
    if cc & CC_EN != 0 && st.r32(REG_CSTS) & CSTS_RDY == 0 {
        match st.wait_ready(true, to_ms) {
            Ok(us) => nlog!("nvme{}: enable left in progress by firmware; RDY=1 after {} us", index, us),
            Err(c) => nlog!("nvme{}: enable left in progress by firmware never completed (CSTS {:#x}); resetting anyway", index, c),
        }
    }
    if cc & CC_EN != 0 || st.r32(REG_CSTS) & CSTS_RDY != 0 {
        st.w32(REG_CC, cc & !CC_EN & !CC_SHN_MASK);
        match st.wait_ready(false, to_ms) {
            Ok(us) => nlog!("nvme{}: controller disabled (CC.EN 1 -> 0) in {} us", index, us),
            Err(c) => {
                nlog!("nvme{}: controller did not clear CSTS.RDY within CAP.TO {} ms (CSTS {:#x}); skipped", index, to_ms, c);
                return;
            }
        }
    } else {
        nlog!("nvme{}: controller already disabled ({} us)", index, us_since(t));
    }

    // ── Admin queue + enable.
    st.w32(REG_AQA, ((admin_depth as u32 - 1) << 16) | (admin_depth as u32 - 1));
    st.w64(REG_ASQ, st.admin.sq_phys as u64);
    st.w64(REG_ACQ, st.admin.cq_phys as u64);
    let cc_new = CC_EN | (mpsmin << 7) | (6 << 16) | (4 << 20); // CSS 0 (NVM), AMS 0 (RR)
    st.w32(REG_CC, cc_new);
    match st.wait_ready(true, to_ms) {
        Ok(us) => nlog!("nvme{}: controller enabled (CC {:#x}) in {} us; admin queue depth {}", index, cc_new, us, admin_depth),
        Err(c) => {
            nlog!("nvme{}: controller did not become ready within {} ms (CSTS {:#x}); skipped", index, to_ms, c);
            return;
        }
    }

    // ── Identify Controller.
    let t = sched::monotonic_ns();
    let idc = match st.identify(1, 0) {
        Ok(b) => b,
        Err(e) => { nlog!("nvme{}: Identify Controller failed: {}; skipped", index, e); disable(&st, to_ms); return; }
    };
    let model = id_str(&idc[24..64]);
    let serial = id_str(&idc[4..24]);
    let fw = id_str(&idc[64..72]);
    let mdts = idc[77];
    let ver = le32(&idc, 80);
    let rtd3r = le32(&idc, 84);
    let rtd3e = le32(&idc, 88);
    let oacs = le16(&idc, 256);
    let frmw = idc[260];
    let lpa = idc[261];
    let npss = idc[263];
    let apsta = idc[265] & 1;
    let wctemp = le16(&idc, 266);
    let cctemp = le16(&idc, 268);
    let sqes = idc[512];
    let cqes = idc[513];
    let nn = le32(&idc, 516);
    let oncs = le16(&idc, 520);
    let vwc = idc[525] & 1 != 0;
    let sgls = le32(&idc, 536);
    nlog!("nvme{}: Identify ({} us): model \"{}\" serial \"{}\" firmware \"{}\" VID {:04x} SSVID {:04x} CNTLID {} ver {}.{}.{}",
        index, us_since(t), model, serial, fw, le16(&idc, 0), le16(&idc, 2), le16(&idc, 78),
        ver >> 16, (ver >> 8) & 0xFF, ver & 0xFF);
    let mdts_bytes = if mdts == 0 { usize::MAX } else { page.saturating_mul(1usize << mdts.min(20)) };
    let max_xfer = SLOT_BYTES.min(mdts_bytes).max(page);
    let max_zc = if page == 4096 && ZC_OK.load(Ordering::Relaxed) { (ZC_BYTES.min(mdts_bytes) & !4095).max(4096) } else { 0 };
    nlog!("nvme{}: MDTS {} ({}) -> {} KiB per command; NN {} OACS {:#x} ONCS {:#x} VWC {} FRMW {:#x} LPA {:#x} SQES {:#x} CQES {:#x} SGLS {:#x}",
        index, mdts, if mdts == 0 { String::from("unlimited") } else { human(mdts_bytes as u64) },
        max_xfer / 1024, nn, oacs, oncs, vwc as u8, frmw, lpa, sqes, cqes, sgls);
    let k2c = |k: u16| -> i32 { k as i32 - 273 };
    nlog!("nvme{}: RTD3 resume {} us entry {} us; WCTEMP {} C CCTEMP {} C; APSTA {}; {} power states",
        index, rtd3r, rtd3e, k2c(wctemp), k2c(cctemp), apsta, npss as u32 + 1);
    for ps in 0..=npss.min(31) as usize {
        let d = &idc[2048 + 32 * ps..2048 + 32 * ps + 32];
        let mp = le16(d, 0) as u32;
        let mxps = d[3] & 1 != 0;
        let nops = d[3] & 2 != 0;
        let mw = if mxps { mp / 10 } else { mp * 10 }; // milliwatts
        nlog!("nvme{}:   PS{}: max {}.{:03} W{} entry {} us exit {} us",
            index, ps, mw / 1000, mw % 1000, if nops { " non-operational" } else { "" },
            le32(d, 4), le32(d, 8));
    }
    if (sqes & 0xF) > 6 || (cqes & 0xF) > 4 {
        nlog!("nvme{}: required queue entry sizes SQ 2^{} CQ 2^{} unsupported; skipped", index, sqes & 0xF, cqes & 0xF);
        disable(&st, to_ms);
        return;
    }

    // ── Power: APST off, PS0.
    if apsta != 0 {
        match st.admin(Cmd::new(ADM_GET_FEATURES, 0).dw(10, FEAT_APST).prp(st.scratch_phys as u64, 0)) {
            Ok(dw0) => {
                let on = dw0 & 1 != 0;
                if on && !APST_KEEP.load(Ordering::Relaxed) {
                    // APSTE = 0 with an all-zero transition table, as Linux
                    // sends to turn APST off.
                    unsafe { core::ptr::write_bytes(mm::phys_to_virt(st.scratch_phys) as *mut u8, 0, 4096); }
                    match st.admin(Cmd::new(ADM_SET_FEATURES, 0).dw(10, FEAT_APST).dw(11, 0).prp(st.scratch_phys as u64, 0)) {
                        Ok(_) => {
                            st.apst_off = true;
                            nlog!("nvme{}: APST was enabled by firmware; disabled (volatile; nvme.apst=keep to leave it)", index);
                        }
                        Err(e) => nlog!("nvme{}: APST was enabled; disabling it failed: {}", index, e),
                    }
                } else {
                    nlog!("nvme{}: APST {}", index, if on { "enabled (kept: nvme.apst=keep)" } else { "disabled" });
                }
            }
            Err(e) => nlog!("nvme{}: Get Features APST failed: {}", index, e),
        }
    }
    match st.admin(Cmd::new(ADM_GET_FEATURES, 0).dw(10, FEAT_POWER_MGMT)) {
        Ok(dw0) => {
            let ps = dw0 & 0x1F;
            if ps != 0 {
                match st.admin(Cmd::new(ADM_SET_FEATURES, 0).dw(10, FEAT_POWER_MGMT).dw(11, 0)) {
                    Ok(_) => nlog!("nvme{}: power state was PS{}; set PS0", index, ps),
                    Err(e) => nlog!("nvme{}: power state PS{}; setting PS0 failed: {}", index, ps, e),
                }
            } else {
                nlog!("nvme{}: power state PS0", index);
            }
        }
        Err(e) => nlog!("nvme{}: Get Features Power Management failed: {}", index, e),
    }

    // ── SMART / health log (read-only).
    let smart = Cmd::new(ADM_GET_LOG, 0xFFFF_FFFF).prp(st.scratch_phys as u64, 0).dw(10, (127 << 16) | 0x02);
    match st.admin(smart) {
        Ok(_) => {
            let l = st.scratch_copy(512);
            let u128_lo = |o: usize| le64(&l, o); // the high halves are 0 on any real drive
            let du = |o: usize| human(u128_lo(o).saturating_mul(512_000));
            nlog!("nvme{}: SMART: critical warning {:#x}, temperature {} C, spare {}% (threshold {}%), used {}%, read {}, written {}, power cycles {}, power-on hours {}, unsafe shutdowns {}, media errors {}, error log entries {}",
                index, l[0], k2c(le16(&l, 1)), l[3], l[4], l[5], du(32), du(48),
                u128_lo(112), u128_lo(128), u128_lo(144), u128_lo(160), u128_lo(176));
        }
        Err(e) => nlog!("nvme{}: SMART log unavailable: {}", index, e),
    }

    // ── I/O queue pairs.
    let t = sched::monotonic_ns();
    let want_q = (WANT_QUEUES.load(Ordering::Relaxed) as usize).clamp(1, MAX_IOQ);
    let dw11 = ((want_q as u32 - 1) << 16) | (want_q as u32 - 1);
    let mut nq = 1usize;
    match st.admin(Cmd::new(ADM_SET_FEATURES, 0).dw(10, FEAT_NUM_QUEUES).dw(11, dw11)) {
        Ok(dw0) => {
            let (nsq, ncq) = ((dw0 & 0xFFFF) as usize + 1, (dw0 >> 16) as usize + 1);
            nq = want_q.min(nsq).min(ncq);
            nlog!("nvme{}: Number of Queues: asked {}, {} SQ / {} CQ allocated -> {} I/O queue pair(s)", index, want_q, nsq, ncq, nq);
        }
        Err(e) => nlog!("nvme{}: Set Features Number of Queues failed: {} (continuing with 1)", index, e),
    }
    st.nq_dw11 = dw11;
    // MSI-X table entries: 0 = admin, 1.. = I/O CQs (they share when the table is small).
    let want_msix = MSIX_MODE.load(Ordering::Relaxed) != 0;
    let nvec = if want_msix && crate::irq::msi_supported() && index < MAX_CTRLS {
        msix.map_or(0usize, |e| (e as usize).min(nq + 1))
    } else { 0 };
    let dma_limit = if amzn { AMZN_DMA_LIMIT } else { u64::MAX };
    let mut ioqs: Vec<IoQ> = Vec::with_capacity(nq);
    for qi in 0..nq {
        let iv = if nvec >= 2 { 1 + (qi % (nvec - 1)) as u16 } else { 0 };
        match IoQ::new(qi as u16 + 1, iv, io_depth, page, page_order, regs, st.stride, dma_limit) {
            Some(q) => ioqs.push(q),
            None => break,
        }
    }
    if ioqs.is_empty() {
        nlog!("nvme{}: out of memory (or above the DMA limit) for the I/O queues; skipped", index);
        disable(&st, to_ms);
        return;
    }
    let nq = ioqs.len();
    let ioqs: &'static [IoQ] = Box::leak(ioqs.into_boxed_slice());
    if index < MAX_CTRLS {
        for e in &QTAB[index] { e.store(0, Ordering::Release); }
        for (qi, q) in ioqs.iter().enumerate() { QTAB[index][qi].store(q as *const IoQ as usize, Ordering::Release); }
    }
    // MSI-X (x86_64 IDT vector / aarch64 ITS LPI).
    if nvec > 0 && msix.is_some() {
        match MsixTable::enable(f) {
            Ok(tab) => {
                let mut all = true;
                for v in 0..nvec {
                    // Vector v serves queue v-1 (shared vectors: the first of its queues): aim it at the
                    // CPU that queue serves, so the completion lands where its submitter and waiter run.
                    // No CPU hotplug in this kernel, so the placement is fixed for the boot. Vector 0 (admin) stays on the BSP.
                    let ncpu = crate::kenv::ipi::cpu_count();
                    let cpu = if v == 0 || !AFFINITY.load(Ordering::Relaxed) { 0 } else { (v - 1) % ncpu };
                    let req = match tab.request_on(v as u16, nvme_irq as IrqHandler, index << 8 | v, cpu) {
                        Err(_) if cpu != 0 => tab.request(v as u16, nvme_irq as IrqHandler, index << 8 | v),
                        r => r,
                    };
                    match req {
                        Ok(h) => {
                            if v == 0 { nlog!("nvme{}: MSI-X vector 0 -> {} {:#x} (admin{})", index, if h.lpi().is_some() { "LPI" } else { "IDT vector" }, h.vector().map(|v| v as u32).or(h.lpi()).unwrap_or(0), if nvec < 2 { " + I/O CQs" } else { "" }); }
                        }
                        Err(_) => { nlog!("nvme{}: MSI-X vector {} request refused; polled", index, v); all = false; break; }
                    }
                }
                if all {
                    st.irq = Some(index);
                    for q in ioqs { q.irq.store(true, Ordering::Release); }
                    nlog!("nvme{}: {} MSI-X vector(s): admin on 0, {} I/O queue(s) on {}", index, nvec, nq,
                        if nvec < 2 { String::from("0") } else { alloc::format!("1..{}", nvec - 1) });
                }
            }
            Err(_) => nlog!("nvme{}: MSI-X enable failed; polled", index),
        }
    } else if want_msix {
        nlog!("nvme{}: MSI-X not available here; polled", index);
    }
    st.ioqs = ioqs;
    for q in ioqs {
        if let Err(e) = st.create_queue(q) {
            nlog!("nvme{}: Create I/O queue {} failed: {}; skipped", index, q.qid, e);
            disable(&st, to_ms);
            return;
        }
    }
    // Shadow doorbells: Doorbell Buffer Config, advertised in OACS bit 8. Plain register doorbells otherwise.
    if oacs & (1 << 8) != 0 && DBBUF_OK.load(Ordering::Relaxed) && (2 * nq + 2) * st.stride <= 4096 && page == 4096 {
        let (a, b) = (mm::buddy::alloc(page_order), mm::buddy::alloc(page_order));
        match (a, b) {
            (Some(a), Some(b)) if (a + page) as u64 <= dma_limit && (b + page) as u64 <= dma_limit => st.dbbuf = Some((a, b)),
            (a, b) => {
                if let Some(a) = a { mm::buddy::free(a, page_order); }
                if let Some(b) = b { mm::buddy::free(b, page_order); }
            }
        }
        st.setup_dbbuf();
    }
    st.can_reset = true;
    nlog!("nvme{}: {} I/O queue pair(s) created (depth {}, {} commands in flight each, {}) in {} us", index, nq, io_depth, MAX_SLOTS,
        if st.irq.is_some() { "MSI-X" } else { "polled" }, us_since(t));

    // ── Namespaces.
    let mut nsids: Vec<u32> = Vec::new();
    if vs >= 0x0001_0100 {
        match st.identify(2, 0) {
            Ok(b) => {
                for i in 0..1024 {
                    let id = le32(&b, i * 4);
                    if id == 0 { break; }
                    nsids.push(id);
                }
            }
            Err(e) => nlog!("nvme{}: active namespace list failed: {}; probing 1..=NN", index, e),
        }
    }
    if nsids.is_empty() {
        for id in 1..=nn.min(32) { nsids.push(id); }
    }
    let mut found: Vec<(u32, u32, u64)> = Vec::new();
    for &nsid in &nsids {
        let b = match st.identify(0, nsid) {
            Ok(b) => b,
            Err(e) => { nlog!("nvme{}: Identify Namespace {} failed: {}", index, nsid, e); continue; }
        };
        let nsze = le64(&b, 0);
        if nsze == 0 { continue; }
        let ncap = le64(&b, 8);
        let nuse = le64(&b, 16);
        let nlbaf = b[25] as usize + 1;
        let flbas = b[26];
        let fmt = (flbas & 0xF) as usize;
        let lbaf = le32(&b, 128 + 4 * fmt);
        let ms = lbaf & 0xFFFF;
        let lbads = (lbaf >> 16) & 0xFF;
        let mut formats = String::new();
        for i in 0..nlbaf.min(16) {
            let f = le32(&b, 128 + 4 * i);
            let _ = write!(formats, "{}{}{}B+{}", if i == 0 { "" } else { "," }, if i == fmt { "*" } else { "" },
                1u64 << ((f >> 16) & 0xFF).min(63), f & 0xFFFF);
        }
        let ss = 1u64 << lbads.min(63);
        nlog!("nvme{}n{}: {} sectors x {} B = {} (capacity {}, in use {}); LBA formats [{}]; EUI64 {:02x?}",
            index, nsid, nsze, ss, human(nsze.saturating_mul(ss)), human(ncap.saturating_mul(ss)),
            human(nuse.saturating_mul(ss)), formats, &b[120..128]);
        if ms != 0 {
            nlog!("nvme{}n{}: metadata {} bytes per sector is not supported; namespace skipped", index, nsid, ms);
            continue;
        }
        if !(9..=12).contains(&lbads) {
            nlog!("nvme{}n{}: sector size {} not supported; namespace skipped", index, nsid, ss);
            continue;
        }
        found.push((nsid, lbads, nsze));
    }

    let read_only = !writes_allowed();
    let mut ident = Ident { model: [0; 40], mlen: 0, serial: [0; 20], slen: 0, ebs: [0; 32], elen: 0, amzn };
    ident.mlen = fill(&mut ident.model, &model);
    ident.slen = fill(&mut ident.serial, &serial);
    if amzn {
        let e = id_str(&idc[3072..3104]);
        ident.elen = fill(&mut ident.ebs, &e);
        nlog!("nvme{}: Amazon device name \"{}\", volume \"{}\"", index, id_str(&idc[3072..3104]), serial);
    }
    let msix_on = st.irq.is_some();
    let ctrl: &'static Ctrl = Box::leak(Box::new(Ctrl {
        st: KMutex::new(st),
        core,
        ioqs,
        regs,
        page,
        serial: KMutex::new(()),
        max_inflight: AtomicU64::new(0),
        index,
        pci: f,
        max_xfer,
        max_zc,
        dma_limit,
        rtd3e_us: rtd3e,
        timeout_ms: to_ms,
        vwc,
        dsm: oncs & 4 != 0,
        amzn,
        io_timeout_ns,
        ident,
        read_only: AtomicBool::new(read_only),
        warned_ro: AtomicBool::new(false),
        msix_on: AtomicBool::new(msix_on),
        rd_cmds: AtomicU64::new(0),
        rd_bytes: AtomicU64::new(0),
        wr_cmds: AtomicU64::new(0),
        wr_bytes: AtomicU64::new(0),
        flushes: AtomicU64::new(0),
        fua_logged: AtomicBool::new(false),
        flush_logged: AtomicBool::new(false),
        max_ns: AtomicU64::new(0),
        errors: AtomicU64::new(0),
    }));
    CTRLS.lock().push(ctrl);
    if msix_on && !PARK_TIMED.load(Ordering::Relaxed) && ctrl.ioqs.iter().any(|q| q.is_irq()) {
        WD_ON[index].store(true, Ordering::SeqCst);
        WD_STOP[index].store(false, Ordering::SeqCst);
        WD_DONE[index].store(false, Ordering::SeqCst);
        match sched::kthread::spawn("nvme-wd", move || ctrl.wd_thread()) {
            Some(t) => core::mem::forget(t),
            None => { WD_ON[index].store(false, Ordering::SeqCst); WD_DONE[index].store(true, Ordering::SeqCst); nlog!("nvme{}: watchdog thread failed; timed park", index); }
        }
    }
    nlog!("nvme{}: ready in {} ms, {} namespace(s), {}", index, us_since(t_all) / 1000, found.len(),
        if read_only { "READ-ONLY (no write/flush/format commands are ever sent; nvme.rw=1 allows writes)" }
        else { "READ-WRITE (nvme.rw=1)" });

    for (nsid, lbads, nsze) in found {
        let mut name = String::new();
        let _ = write!(name, "nvme{}n{}", index, nsid);
        let ns: &'static Ns = Box::leak(Box::new(Ns {
            ctrl,
            nsid,
            lba_shift: lbads,
            sectors: nsze,
            name: Box::leak(name.into_boxed_str()),
        }));
        let t = sched::monotonic_ns();
        match blkdev::register(ns) {
            Ok(idx) => {
                NS_REGISTERED.fetch_add(1, Ordering::Relaxed);
                nlog!("{}: registered as block device {} (partition scan {} us)", ns.name, idx, us_since(t));
                report_partitions(ns);
            }
            Err(e) => nlog!("{}: block registration failed: {:?}", ns.name, e),
        }
    }
}

/// Best-effort CC.EN = 0 after a failed bring-up.
fn disable(st: &CtrlState, to_ms: u64) {
    let cc = st.r32(REG_CC);
    st.w32(REG_CC, cc & !CC_EN);
    let _ = st.wait_ready(false, to_ms);
}

// ── Partition report (diagnostics only; the registry has its own scan) ──────

fn gpt_type_name(g: &[u8; 16]) -> &'static str {
    // On-disk (mixed-endian) byte order.
    const T: [([u8; 16], &str); 12] = [
        ([0x28, 0x73, 0x2A, 0xC1, 0x1F, 0xF8, 0xD2, 0x11, 0xBA, 0x4B, 0x00, 0xA0, 0xC9, 0x3E, 0xC9, 0x3B], "EFI System"),
        ([0xA2, 0xA0, 0xD0, 0xEB, 0xE5, 0xB9, 0x33, 0x44, 0x87, 0xC0, 0x68, 0xB6, 0xB7, 0x26, 0x99, 0xC7], "Microsoft basic data"),
        ([0x16, 0xE3, 0xC9, 0xE3, 0x5C, 0x0B, 0xB8, 0x4D, 0x81, 0x7D, 0xF9, 0x2D, 0xF0, 0x02, 0x15, 0xAE], "Microsoft reserved"),
        ([0xA4, 0xBB, 0x94, 0xDE, 0xD1, 0x06, 0x40, 0x4D, 0xA1, 0x6A, 0xBF, 0xD5, 0x01, 0x79, 0xD6, 0xAC], "Windows recovery"),
        (partscan::LINUX_FS_GUID, "Linux filesystem"),
        ([0x6D, 0xFD, 0x57, 0x06, 0xAB, 0xA4, 0xC4, 0x43, 0x84, 0xE5, 0x09, 0x33, 0xC8, 0x4B, 0x4F, 0x4F], "Linux swap"),
        ([0x79, 0xD3, 0xD6, 0xE6, 0x07, 0xF5, 0xC2, 0x44, 0xA2, 0x3C, 0x23, 0x8F, 0x2A, 0x3D, 0xF9, 0x28], "Linux LVM"),
        ([0xE3, 0xBC, 0x68, 0x4F, 0xCD, 0xE8, 0xB1, 0x4D, 0x96, 0xE7, 0xFB, 0xCA, 0xF9, 0x84, 0xB7, 0x09], "Linux root (x86-64)"),
        ([0x45, 0xB0, 0x21, 0xB9, 0xF0, 0x1D, 0xC3, 0x41, 0xAF, 0x44, 0x4C, 0x6F, 0x28, 0x0D, 0x3F, 0xAE], "Linux root (aarch64)"),
        ([0xE1, 0xC7, 0x3A, 0x93, 0xB4, 0x2E, 0x13, 0x4F, 0xB8, 0x44, 0x0E, 0x14, 0xE2, 0xAE, 0xF9, 0x15], "Linux home"),
        ([0x48, 0x61, 0x68, 0x21, 0x49, 0x64, 0x6F, 0x6E, 0x74, 0x4E, 0x65, 0x65, 0x64, 0x45, 0x46, 0x49], "BIOS boot"),
        (partscan::LOG_GPT_GUID, "LEANDROS-LOG"),
    ];
    T.iter().find(|(t, _)| t == g).map_or("unknown type", |(_, n)| *n)
}

/// What filesystem signature the first 4 KiB of a partition carries.
fn fs_signature(b: &[u8]) -> &'static str {
    if crate::blockdev::is_f2fs_block0(b) { return "f2fs"; }
    if &b[3..11] == b"NTFS    " { return "ntfs"; }
    if &b[3..11] == b"EXFAT   " { return "exfat"; }
    if b.len() >= 1082 && le16(b, 1080) == 0xEF53 { return "ext2/3/4"; }
    if &b[82..90] == b"FAT32   " || &b[54..59] == b"FAT16" || &b[54..59] == b"FAT12" { return "vfat"; }
    if &b[0..4] == b"XFSB" { return "xfs"; }
    if &b[4086..4096] == b"SWAPSPACE2" { return "swap"; }
    if &b[0..6] == b"-FVE-F" || &b[3..11] == b"-FVE-FS-" { return "bitlocker"; }
    if b.iter().all(|&x| x == 0) { return "empty (zeros)"; }
    "unknown"
}

fn report_partitions(ns: &'static Ns) {
    let ss = ns.ss() as u32;
    let res = partscan::scan(ss, ns.sectors, |lba, buf| ns.read_sectors(lba, buf).is_ok());
    match res.table {
        partscan::Table::None => { nlog!("{}: no partition table", ns.name); return; }
        partscan::Table::Mbr { disk_sig } => nlog!("{}: MBR, disk signature {:08x}, {} partition(s)", ns.name, disk_sig, res.parts.len()),
        partscan::Table::Gpt { disk_guid, backup } => {
            let mut t = [0u8; 36];
            let n = partscan::PartUuid::Gpt(disk_guid).format(&mut t);
            nlog!("{}: GPT{}, disk GUID {}, {} partition(s)", ns.name, if backup { " (BACKUP header)" } else { "" },
                core::str::from_utf8(&t[..n]).unwrap_or("?"), res.parts.len());
        }
    }
    let mut buf = alloc::vec![0u8; 4096];
    for p in &res.parts {
        let ty = match p.ptype {
            partscan::PartType::Gpt(g) => String::from(gpt_type_name(&g)),
            partscan::PartType::Mbr(t) => alloc::format!("MBR type {:#04x}", t),
        };
        let mut u = [0u8; 36];
        let un = p.uuid.format(&mut u);
        let fs = if ns.read_sectors(p.start_lba, &mut buf).is_ok() { fs_signature(&buf) } else { "unreadable" };
        nlog!("{}p{}: start {} size {} ({}), {}, PARTUUID {}, filesystem {}",
            ns.name, p.pno, p.start_lba, human(p.num_lbas * ss as u64), p.num_lbas, ty,
            core::str::from_utf8(&u[..un]).unwrap_or("?"), fs);
    }
}

/// Make the controller behind whole disk `name` (`nvme<C>n<NSID>`) writable
/// until the next boot. Returns false when no such NVMe disk exists.
pub fn set_writable(name: &str) -> bool {
    let rest = match name.strip_prefix("nvme") { Some(r) => r, None => return false };
    let (c, n) = match rest.split_once('n') { Some(x) => x, None => return false };
    let (c, n) = match (c.parse::<usize>(), n.parse::<u32>()) { (Ok(c), Ok(n)) if n > 0 => (c, n), _ => return false };
    let _ = n;
    let ctrl = match CTRLS.lock().iter().find(|k| k.index == c) { Some(k) => *k, None => return false };
    if ctrl.read_only.swap(false, Ordering::SeqCst) {
        nlog!("nvme{}: writes enabled at runtime", c);
    }
    true
}

/// Undo `set_writable`: the controller behind `name` is read-only again
/// (the installer restores the state it found). False when no such disk.
pub fn set_read_only(name: &str) -> bool {
    let rest = match name.strip_prefix("nvme") { Some(r) => r, None => return false };
    let (c, n) = match rest.split_once('n') { Some(x) => x, None => return false };
    let c = match (c.parse::<usize>(), n.parse::<u32>()) { (Ok(c), Ok(n)) if n > 0 => c, _ => return false };
    let ctrl = match CTRLS.lock().iter().find(|k| k.index == c) { Some(k) => *k, None => return false };
    if !ctrl.read_only.swap(true, Ordering::SeqCst) {
        nlog!("nvme{}: read-only again", c);
    }
    true
}

// ── Public entry points ──────────────────────────────────────────────────────

/// Probe every NVMe controller and register its namespaces. Task context,
/// after `blkdev::init()` (the registry) — runs in the init task, before
/// `klog::init`, so these lines reach the stick's log partition.
pub fn init(cmdline: &str) -> usize {
    parse_cmdline(cmdline);
    let devs = crate::kenv::pci::find_by_class(0x01, 0x08, 0x02);
    if devs.is_empty() { return 0; }
    if DISABLED.load(Ordering::Relaxed) {
        nlog!("{} controller(s) present; driver disabled by nvme.disable=1", devs.len());
        return 0;
    }
    nlog!("{} controller(s); mode {}", devs.len(),
        if writes_allowed() { "read-write (nvme.rw=1)" } else { "read-only (default)" });
    for (i, d) in devs.iter().enumerate().take(MAX_CTRLS) {
        probe(d, i);
    }
    let n = CTRLS.lock().len();
    if n != 0 { pm::register_sleep(&SLEEP); }
    n
}

// ── Sleep ─────────────────────────────────────────────────────────────────────
//
// The block layer's gate is closed around both hooks and the write caches are flushed. The controller is shut down before
// the sleep, as the drive may lose its power, and reset after it: a sleep, or only the shutdown, made it forget its queues.
// In between `Core::resetting` stays set: a request that got past the gate waits for the resume.

/// How long commands that are still in flight may take before the suspend is refused.
const SLEEP_DRAIN_NS: u64 = 5_000_000_000;

static SLEEP: pm::SleepOps = pm::SleepOps { name: "nvme", phase: pm::pm_phase::BLOCK, suspend, resume };

impl Ctrl {
    /// False: commands are still in flight, and the controller runs on.
    fn sleep(&self) -> bool {
        let mut st = self.st.lock();
        if st.asleep || self.core.dead.load(Ordering::SeqCst) || self.core.shut_down.load(Ordering::SeqCst) { return true; }
        self.core.resetting.store(true, Ordering::SeqCst);
        // `IoQ::queue` checks the flag under this lock: after it nobody queues any more.
        for q in self.ioqs { drop(q.sqs.lock()); }
        let busy = |q: &IoQ| { q.reap(); q.slots.iter().any(|s| s.state.load(Ordering::Acquire) == SLOT_INFLIGHT) };
        let t = sched::monotonic_ns();
        while self.ioqs.iter().any(busy) {
            if sched::monotonic_ns().saturating_sub(t) > SLEEP_DRAIN_NS {
                self.core.resetting.store(false, Ordering::SeqCst);
                for q in self.ioqs { q.freewait.notify(); }
                return false;
            }
            crate::kenv::sleep_until(sched::monotonic_ns() + 1_000_000);
        }
        let t = sched::monotonic_ns();
        if SHUTDOWN_ON.load(Ordering::Relaxed) {
            let csts = st.shut(self.rtd3e_us, true);
            nlog!("nvme{}: shutdown for the sleep {} after {} us (CSTS {:#x})", self.index,
                if csts != 0xFFFF_FFFF && csts & CSTS_SHST_MASK == CSTS_SHST_DONE { "complete" } else { "NOT confirmed" }, us_since(t), csts);
        } else {
            disable(&st, self.timeout_ms);
        }
        // A waiter that timed out before its command was collected above must not reset the sleeping controller.
        self.core.gen.fetch_add(1, Ordering::SeqCst);
        st.dead = true;
        st.asleep = true;
        true
    }

    /// Set the controller up again. `None`: it was not asleep; false: it is given up, and its requests fail at once.
    fn wake(&self) -> Option<bool> {
        let mut st = self.st.lock();
        if !core::mem::take(&mut st.asleep) { return None; }
        let t = sched::monotonic_ns();
        let r = st.reset();
        match r {
            Ok(()) => nlog!("nvme{}: set up again after the sleep in {} us", self.index, us_since(t)),
            Err(why) => nlog!("nvme{}: not usable after the sleep: {}; controller marked dead", self.index, why),
        }
        Some(r.is_ok())
    }
}

fn suspend() -> Result<&'static str, &'static str> {
    let ctrls: Vec<&'static Ctrl> = CTRLS.lock().clone();
    for c in &ctrls {
        if c.sleep() { continue; }
        // The caller does not run the resume hook of a driver that refused.
        for c in &ctrls { let _ = c.wake(); }
        return Err("commands still in flight");
    }
    Ok("shut down")
}

fn resume() -> Result<&'static str, &'static str> {
    let ctrls: Vec<&'static Ctrl> = CTRLS.lock().clone();
    let (mut woken, mut bad) = (false, false);
    for c in ctrls { if let Some(ok) = c.wake() { woken = true; bad |= !ok; } }
    if bad { Err("a controller does not start again; it is out of use") }
    else if woken { Ok("set up again") } else { Ok("nothing was asleep") }
}

/// kexec only, after `shutdown_all` and the last disk write: clear CC.EN
/// and wait for CSTS.RDY = 0 (bounded by CAP.TO, at most 2 s), so the next
/// kernel finds every controller disabled, its admin queue forgotten and no
/// DMA pointing into memory it is about to reuse (Linux `nvme_disable_ctrl`
/// after `nvme_shutdown_ctrl`). `try_lock` only; IRQ-safe. One line per
/// controller.
pub fn kexec_disable() -> Vec<alloc::string::String> {
    let mut out = Vec::new();
    let ctrls: Vec<&'static Ctrl> = match CTRLS.try_lock() { Some(c) => c.clone(), None => return out };
    for c in ctrls {
        let Some(st) = c.st.try_lock() else {
            out.push(alloc::format!("nvme{}: busy; left to the PCI reset", c.index));
            continue;
        };
        let t = sched::monotonic_ns();
        let cc = st.r32(REG_CC);
        if cc == 0xFFFF_FFFF { out.push(alloc::format!("nvme{}: registers read all-ones; skipped", c.index)); continue; }
        st.w32(REG_CC, cc & !CC_EN);
        let limit = c.timeout_ms.clamp(500, 2_000) * 1_000_000;
        let mut csts;
        loop {
            csts = st.r32(REG_CSTS);
            if csts & CSTS_RDY == 0 || csts == 0xFFFF_FFFF { break; }
            if sched::monotonic_ns().saturating_sub(t) > limit { break; }
            core::hint::spin_loop();
        }
        out.push(alloc::format!("nvme{}: CC.EN=0, {} in {} us (CSTS {:#x}, CC.SHN {})", c.index,
            if csts & CSTS_RDY == 0 { "RDY cleared" } else { "RDY STILL SET" }, us_since(t), csts,
            if c.core.shut_down.load(Ordering::Relaxed) { "done before" } else { "not done" }));
    }
    out
}

/// `/proc/nvme` body: per controller one line, per queue one line, then (with `nvme.lat=1`) the histograms.
/// `irq_wakes`/`timer_wakes` are the I/O waiters' parks woken by a completion interrupt or by the 2 ms slice.
pub fn proc_text() -> Option<String> {
    let ctrls: Vec<&'static Ctrl> = CTRLS.lock().clone();
    if ctrls.is_empty() { return None; }
    let mut s = String::new();
    for c in ctrls {
        let (mut iw, mut tw) = (0u64, 0u64);
        for q in c.ioqs { for sl in q.slots.iter() {
            iw += sl.wait.irq_wakes.load(Ordering::Relaxed);
            tw += sl.wait.timer_wakes.load(Ordering::Relaxed);
        } }
        let _ = writeln!(s, "nvme{} reads {} writes {} flushes {} errors {} max_ns {} max_inflight {} queues {} irqs {} msix {} dbbuf {} irqaff {} lat {} irq_wakes {} timer_wakes {} resets {}",
            c.index, c.rd_cmds.load(Ordering::Relaxed), c.wr_cmds.load(Ordering::Relaxed), c.flushes.load(Ordering::Relaxed),
            c.errors.load(Ordering::Relaxed), c.max_ns.load(Ordering::Relaxed), c.max_inflight.load(Ordering::Relaxed), c.ioqs.len(),
            IRQ_COUNT[c.index].load(Ordering::Relaxed), c.msix_on.load(Ordering::Relaxed) as u8,
            DBBUF_OK.load(Ordering::Relaxed) as u8, AFFINITY.load(Ordering::Relaxed) as u8, LAT_ON.load(Ordering::Relaxed) as u8,
            iw, tw, c.core.gen.load(Ordering::Relaxed));
        let _ = writeln!(s, "nvme{} wd on {} park {} ticks {} rescues {} dropirq {}", c.index, WD_ON[c.index].load(Ordering::Relaxed) as u8,
            if PARK_TIMED.load(Ordering::Relaxed) { "timed" } else { "untimed" }, WD_TICKS.load(Ordering::Relaxed),
            WD_RESCUES.load(Ordering::Relaxed), DROP_IRQ_N.load(Ordering::Relaxed));
        for q in c.ioqs {
            let _ = writeln!(s, "nvme{} q{} cmds {} inflight {} stale {} {}", c.index, q.qid, q.cmds.load(Ordering::Relaxed),
                q.inflight.load(Ordering::Relaxed), q.stale.load(Ordering::Relaxed), q.db_line());
        }
    }
    if LAT_ON.load(Ordering::Relaxed) {
        for (h, n) in [(0usize, "lat_submit_to_reap_us"), (1, "lat_reap_to_run_us")] {
            let _ = write!(s, "{} (log2: b0 <1us, bN = 2^(N-1)..2^N us, b{} = >= 32 ms)", n, LAT_B - 1);
            for b in 0..LAT_B { let _ = write!(s, " {}", LAT[h][b].load(Ordering::Relaxed)); }
            s.push('\n');
        }
    }
    Some(s)
}

/// Orderly shutdown of every controller (power-off and restart): delete the
/// I/O queues, CC.SHN = normal, wait for CSTS.SHST = complete (bounded by
/// RTD3E, at least 5 s and at most 20 s, like Linux's `shutdown_timeout`).
/// The drive's own write cache is committed by the shutdown itself.
/// `nvme.shutdown=0` skips it.
pub fn shutdown_all() {
    let ctrls: Vec<&'static Ctrl> = match CTRLS.try_lock() { Some(c) => c.clone(), None => return };
    for c in ctrls {
        let mib = |b: u64| b / (1024 * 1024);
        if c.msix_on.load(Ordering::Relaxed) { nlog!("nvme{}: MSI-X interrupts since boot: {}", c.index, IRQ_COUNT[c.index].load(Ordering::Relaxed)); }
        nlog!("nvme{}: I/O since boot: {} reads ({} MiB), {} writes ({} MiB), {} flushes, {} errors, slowest request {} us, most commands in flight on a queue {}, {} queue pair(s), {} controller resets",
            c.index, c.rd_cmds.load(Ordering::Relaxed), mib(c.rd_bytes.load(Ordering::Relaxed)),
            c.wr_cmds.load(Ordering::Relaxed), mib(c.wr_bytes.load(Ordering::Relaxed)),
            c.flushes.load(Ordering::Relaxed), c.errors.load(Ordering::Relaxed),
            c.max_ns.load(Ordering::Relaxed) / 1000, c.max_inflight.load(Ordering::Relaxed), c.ioqs.len(),
            c.core.gen.load(Ordering::Relaxed));
        if c.msix_on.load(Ordering::Relaxed) {
            for q in c.ioqs { nlog!("nvme{}: queue {} on vector {}: {} interrupts, {} stale completions", c.index, q.qid, q.iv, q.irqs.load(Ordering::Relaxed), q.stale.load(Ordering::Relaxed)); }
        }
        for q in c.ioqs { nlog!("nvme{}: {}", c.index, q.db_line()); }
        if !SHUTDOWN_ON.load(Ordering::Relaxed) { continue; }
        // Refuse new I/O, then up to 2 s for the commands in flight to finish.
        c.core.closing.store(true, Ordering::SeqCst);
        let deadline = sched::monotonic_ns() + 2_000_000_000;
        while c.ioqs.iter().any(|q| q.inflight.load(Ordering::Acquire) != 0) && sched::monotonic_ns() < deadline {
            for q in c.ioqs { q.reap(); }
            core::hint::spin_loop();
        }
        let mut g = loop {
            if let Some(g) = c.st.try_lock() { break Some(g); }
            if sched::monotonic_ns() > deadline { break None; }
            core::hint::spin_loop();
        };
        let st = match g.as_mut() {
            Some(s) => s,
            None => { nlog!("nvme{}: busy; shutting down without waiting for the queue", c.index); continue; }
        };
        if c.core.shut_down.load(Ordering::Acquire) { continue; }
        st.can_reset = false;
        let t = sched::monotonic_ns();
        let csts = st.shut(c.rtd3e_us, false);
        c.core.shut_down.store(true, Ordering::SeqCst);
        if csts & CSTS_SHST_MASK == CSTS_SHST_DONE {
            nlog!("nvme{}: shutdown complete in {} us (CC.SHN normal, CSTS {:#x})", c.index, us_since(t), csts);
        } else {
            nlog!("nvme{}: shutdown NOT confirmed after {} ms (CSTS {:#x})", c.index, us_since(t) / 1000, csts);
        }
        let _ = (c.pci, c.timeout_ms);
    }
}

/// Stop every controller's watchdog thread (bounded wait, 3 s each) so none runs, or sits inside a kernel call, once the
/// module text goes away. Called by the module's unload quiesce (before the lower gate drains) and again by `unload`.
pub fn stop_watchdogs() {
    for ix in 0..MAX_CTRLS {
        WD_STOP[ix].store(true, Ordering::SeqCst);
        WD_EV[ix].notify();
    }
    for ix in 0..MAX_CTRLS {
        let mut waited = 0u32;
        while !WD_DONE[ix].load(Ordering::SeqCst) && waited < 3000 {
            WD_EV[ix].notify();
            sched::kthread::msleep(1);
            waited += 1;
        }
        if !WD_DONE[ix].load(Ordering::SeqCst) { nlog!("nvme{}: watchdog thread still running after 3 s", ix); }
        WD_ON[ix].store(false, Ordering::SeqCst);
        WD_PARKED[ix].store(false, Ordering::SeqCst);
    }
}

/// Module unload: shut every controller down (queues deleted, CC.SHN, then CC.EN = 0 so no DMA
/// is left pointing at memory the module owned) and forget them, so a reload probes from scratch.
/// The disks themselves were already taken back by the registry (`remove_disk`) before this runs.
/// Leaves the per-controller allocations (queues, namespace records) leaked, like a failed init.
pub fn unload() {
    NS_REGISTERED.store(0, Ordering::Relaxed);
    shutdown_all();
    stop_watchdogs();
    let ctrls: Vec<&'static Ctrl> = CTRLS.lock().drain(..).collect();
    for c in ctrls {
        let st = c.st.lock();
        disable(&st, c.timeout_ms.clamp(500, 2_000));
    }
}
