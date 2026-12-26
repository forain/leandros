//! VirtIO block device driver (PCI transport).
//!
//! [`probe_all`] enumerates every VirtIO block PCI device and returns each as
//! a `VirtioDisk` implementing `blkdev::BlockDevice` (512-byte sectors, its
//! own queue with one lane each for reads, writes, flushes and atomic callers); the runtime registry in `blkdev.rs` owns indices, names and the
//! 4096-byte block façade the rest of the kernel uses.

#[allow(unused_imports)]
use leandros_lib::mmio::{MmioRd, MmioWr};
use core::sync::atomic::{AtomicBool, AtomicU16, AtomicU32, AtomicU64, Ordering};
use crate::kenv::pci::{PciDevice, find_all_devices, pci_read_config_8, pci_read_config_16, pci_read_config_32, pci_write_config_16};
use crate::kenv::{mm, pm, sched, IrqWait};
use leandros_lib::virtio_state::{self, VirtioState};

const VIRTIO_PCI_VENDOR: u16 = 0x1af4;
const VIRTIO_PCI_DEVICE_BLK_MODERN: u16 = 0x1042;
const VIRTIO_PCI_DEVICE_BLK_LEGACY: u16 = 0x1001;

const VIRTIO_PCI_CAP_COMMON_CFG: u8 = 1;
const VIRTIO_PCI_CAP_NOTIFY_CFG: u8 = 2;
const VIRTIO_PCI_CAP_ISR_CFG: u8 = 3;
const VIRTIO_PCI_CAP_DEVICE_CFG: u8 = 4;

const VIRTIO_STATUS_ACKNOWLEDGE: u8 = 1;
const VIRTIO_STATUS_DRIVER: u8 = 2;
const VIRTIO_STATUS_FEATURES_OK: u8 = 8;
const VIRTIO_STATUS_DRIVER_OK: u8 = 4;
const VIRTIO_STATUS_NEEDS_RESET: u8 = 0x40;
const VIRTIO_STATUS_FAILED: u8 = 0x80;

/// A request still unanswered after this long is reported as slow (and again
/// at 2x, 4x, ...). It is never abandoned for being slow: like Linux
/// virtio-blk (no request timeout), we keep waiting, and only a device that
/// reports NEEDS_RESET/FAILED (or reads all-ones: gone) is declared dead.
/// Until 2026-10-25 a 30 s stall marked the disk dead for good; a loaded
/// host running x86_64 TCG hit that, f2fs went read-only and the root shell
/// died on its next page-in (openbugs L12 #50).
const IO_TIMEOUT_NS: u64 = 30_000_000_000;

/// Test knobs (kernel command line), read once the command line is known:
/// `virtio_blk.inject_delay=N:MS` holds back the doorbell of the N-th request
/// since boot (all virtio-blk disks, counted from 1) for MS milliseconds,
/// i.e. a device that answers MS late; `virtio_blk.slow_ms=MS` replaces the
/// 30 s slow-request threshold.
struct Knobs { delay_n: u64, delay_ns: u64, slow_ns: u64, every_k: u64, every_ns: u64 }
static KNOBS_STATE: core::sync::atomic::AtomicU8 = core::sync::atomic::AtomicU8::new(0);
static mut KNOBS: Knobs = Knobs { delay_n: 0, delay_ns: 0, slow_ns: IO_TIMEOUT_NS, every_k: 0, every_ns: 0 };
static REQ_SEQ: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

fn knobs() -> &'static Knobs {
    use core::sync::atomic::Ordering;
    if KNOBS_STATE.load(Ordering::Acquire) == 0 && crate::kenv::cmdline_known() {
        let mut k = Knobs { delay_n: 0, delay_ns: 0, slow_ns: IO_TIMEOUT_NS, every_k: 0, every_ns: 0 };
        if let Some((n, ms)) = crate::kenv::cmdline_word("virtio_blk.inject_delay")
            .and_then(|w| w.split_once(':'))
            .and_then(|(a, b)| Some((a.parse::<u64>().ok()?, b.parse::<u64>().ok()?))) {
            k.delay_n = n; k.delay_ns = ms * 1_000_000;
        }
        // `inject_every=K:MS`: every K-th request (from #K on) is answered MS late, like a
        // lock holder the host keeps descheduling (lane f2fswatchdog).
        if let Some((n, ms)) = crate::kenv::cmdline_word("virtio_blk.inject_every")
            .and_then(|w| w.split_once(':'))
            .and_then(|(a, b)| Some((a.parse::<u64>().ok()?, b.parse::<u64>().ok()?))) {
            k.every_k = n; k.every_ns = ms * 1_000_000;
        }
        if let Some(ms) = crate::kenv::cmdline_opt("virtio_blk.slow_ms") {
            if ms > 0 { k.slow_ns = ms * 1_000_000; }
        }
        // Two requests racing here write the same values.
        unsafe { KNOBS = k; }
        KNOBS_STATE.store(1, Ordering::Release);
    }
    unsafe { &*core::ptr::addr_of!(KNOBS) }
}

/// One step of a bounded busy-wait: on a syscall or page-fault path with
/// IRQs masked, open an IRQ window so the tick still runs (never switching
/// tasks while the caller holds the device lock). Boot-time requests (pid 0,
/// before the scheduler) stay fully masked, as in nvme's IoWindow.
fn irq_window_if_masked() {
    if sched::irqs_masked() && sched::current_pid() != 0 {
        sched::preempt_disable();
        sched::irq_window();
        sched::preempt_enable_no_resched();
    }
}

/// Why a request never completed (`device_status` at the time).
#[derive(Clone, Copy)]
enum WaitErr { Status(u8) }

const VIRTIO_BLK_T_IN:  u32 = 0; // read from device
const VIRTIO_BLK_T_OUT: u32 = 1; // write to device
/// Commit the device's own volatile write cache. Carries no data buffer —
/// header and status descriptors only.
const VIRTIO_BLK_T_FLUSH: u32 = 4;
/// Feature bit 9: the device has a writeback cache and supports T_FLUSH.
const VIRTIO_BLK_F_FLUSH: u32 = 1 << 9;
/// The device is write-protected: it fails every write.
const VIRTIO_BLK_F_RO: u32 = 1 << 5;
const VIRTIO_BLK_F_BLK_SIZE: u32 = 1 << 6;
/// T_DISCARD: the data is one segment, `le64 sector, le32 sectors, le32 flags` (flags 0).
const VIRTIO_BLK_F_DISCARD: u32 = 1 << 13;
const VIRTIO_BLK_T_DISCARD: u32 = 11;
const DISCARD_SEG: usize = 16;
/// The device does not know the request type.
const VIRTIO_BLK_S_UNSUPP: u8 = 2;
// Byte offsets in the device configuration, valid with the feature bit of the field.
const CFG_BLK_SIZE: usize = 20;
const CFG_MAX_DISCARD_SECTORS: usize = 36;
const CFG_MAX_DISCARD_SEG: usize = 40;
const CFG_DISCARD_ALIGN: usize = 44;

const VIRTQ_DESC_F_NEXT:  u16 = 1;
const VIRTQ_DESC_F_WRITE: u16 = 2;

const SECTOR: usize = 512;
const BLOCK_SIZE: usize = 4096;

/// Largest number of 4096-byte blocks a single request may carry.  The DMA
/// data buffer is one order-6 buddy allocation (64 pages = 256 KiB); a
/// multi-block read costs the same submit/notify/poll round trip as a
/// single-block one, so batching contiguous reads through this buffer cuts
/// per-block device overhead by up to 64x (large sequential file reads).
pub const MAX_IO_BLOCKS: usize = 64;
const DATA_BUF_ORDER: usize = 6; // 2^6 pages = MAX_IO_BLOCKS

/// Largest single request in bytes (the size of the DMA bounce buffer).
const MAX_IO_BYTES: usize = MAX_IO_BLOCKS * BLOCK_SIZE;

/// Virtio disks probed at boot. Was 8, which silently dropped the 9th and
/// later disks (openbugs #83: 3 default disks + 8 data volumes left the last
/// three unmounted). Each disk only costs its leaked queue + bounce buffer.
const MAX_BLK_DEVICES: usize = 32;

// ── On-device register layout ────────────────────────────────────────────────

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

// ── Virtqueue ────────────────────────────────────────────────────────────────

#[repr(C, packed)]
struct VirtqDesc { addr: u64, len: u32, flags: u16, next: u16 }

#[repr(C, packed)]
struct VirtqAvail { flags: u16, idx: u16, ring: [u16; 32] }

#[repr(C, packed)]
struct VirtqUsedElem { id: u32, len: u32 }

#[repr(C, packed)]
struct VirtqUsed { flags: u16, idx: u16, ring: [VirtqUsedElem; 32] }

struct VirtQueue {
    size: u16,
    notify_off: u16,
    last_used_idx: u16,
    desc: *mut VirtqDesc,
    avail: *mut VirtqAvail,
    used: *mut VirtqUsed,
}

unsafe impl Send for VirtQueue {}
unsafe impl Sync for VirtQueue {}

impl VirtQueue {
    unsafe fn alloc(id: u16, cfg: *mut VirtioPciCommonCfg) -> Option<Self> {
        core::ptr::addr_of_mut!((*cfg).queue_select).mmio_write(id);
        let reported = core::ptr::addr_of!((*cfg).queue_size).mmio_read();
        if reported == 0 { return None; }

        // The descriptor table, avail ring and used ring each live in a single
        // 4096-byte page.  A VirtqDesc is 16 bytes, so one page holds at most 256
        // descriptors.  If the device reports a larger max (or a bogus 0xFFFF,
        // which is what an unmapped BAR reads back), cap the queue and tell the
        // device via queue_size — otherwise the init loop below overruns the
        // page by up to ~1 MiB and corrupts adjacent allocations (page tables,
        // other queues), which manifests as spurious MMIO faults and QEMU
        // "Desc next is N" errors.
        const MAX_QUEUE: u16 = 256;
        let size = if reported > MAX_QUEUE { MAX_QUEUE } else { reported };
        if size != reported {
            core::ptr::addr_of_mut!((*cfg).queue_size).mmio_write(size);
        }
        let raw_notify_off = core::ptr::addr_of!((*cfg).queue_notify_off).mmio_read();
        // 0xFFFF is QEMU's signal that legacy I/O-port notification should be
        // used (not available on AArch64).  Treat it as 0: queue N's doorbell
        // is at the start of the NOTIFY_CFG region, which QEMU processes as a
        // valid queue notification for all transitional virtio-blk devices.
        let notify_off = if raw_notify_off == 0xFFFF { 0 } else { raw_notify_off };

        let desc_phys = mm::buddy::alloc(0)?;
        let avail_phys = mm::buddy::alloc(0)?;
        let used_phys  = mm::buddy::alloc(0)?;

        let desc = mm::phys_to_virt(desc_phys) as *mut VirtqDesc;
        let avail = mm::phys_to_virt(avail_phys) as *mut VirtqAvail;
        let used  = mm::phys_to_virt(used_phys) as *mut VirtqUsed;

        core::ptr::write_bytes(desc  as *mut u8, 0, 4096);
        core::ptr::write_bytes(avail as *mut u8, 0, 4096);
        core::ptr::write_bytes(used  as *mut u8, 0, 4096);

        core::ptr::addr_of_mut!((*cfg).queue_desc).mmio_write(desc_phys as u64);
        core::ptr::addr_of_mut!((*cfg).queue_driver).mmio_write(avail_phys as u64);
        core::ptr::addr_of_mut!((*cfg).queue_device).mmio_write(used_phys as u64);
        core::ptr::addr_of_mut!((*cfg).queue_enable).mmio_write(1u16);

        Some(Self { size, notify_off, last_used_idx: 0, desc, avail, used })
    }

    unsafe fn submit(&mut self, head: u16) {
        let a = self.avail;
        let idx_ptr = core::ptr::addr_of_mut!((*a).idx);
        let cur_idx = idx_ptr.mmio_read();
        let ring_slot = cur_idx as usize % self.size as usize;
        // Use manual offset to avoid out-of-bounds on the 32-element ring array
        let ring_ptr = (a as usize + 4) as *mut u16;
        ring_ptr.add(ring_slot).write_volatile(head);

        core::sync::atomic::fence(core::sync::atomic::Ordering::SeqCst);
        idx_ptr.mmio_write(cur_idx.wrapping_add(1));
        core::sync::atomic::fence(core::sync::atomic::Ordering::SeqCst);
    }

    /// Take the next entry off the used ring: the head descriptor of a finished request.
    unsafe fn pop_used(&mut self) -> Option<u32> {
        if self.last_used_idx == core::ptr::addr_of!((*self.used).idx).read_volatile() { return None; }
        core::sync::atomic::fence(Ordering::SeqCst);
        // Manual offset: the declared ring array is shorter than the queue.
        let elem = (self.used as usize + 4 + (self.last_used_idx % self.size) as usize * 8) as *const u32;
        self.last_used_idx = self.last_used_idx.wrapping_add(1);
        Some(elem.read_volatile())
    }
}

// ── Completion interrupt ─────────────────────────────────────────────────────
//
// A request waiter first parks its CPU (`wfi` / `hlt`) instead of spinning on the
// used ring; the completion interrupt (MSI-X on x86_64, the shared INTx SPI on
// aarch64) wakes it. The interrupt may land on another CPU, so the handler
// sends a reschedule IPI to every CPU with a parked waiter. The 100 Hz tick
// still wakes a parked CPU, so a lost interrupt costs one tick, never a hang.
// Callers that cannot sleep park the same way: the sequence opens its own
// interrupt window. A caller that may sleep gives its CPU away once the request
// has run for `SLEEP_AFTER_NS` (`SLEEPERS`). Boot-time requests (pid 0) spin.

/// CPUs with a parked request waiter (bit per CPU id).
static WAITING_CPUS: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
/// Tasks asleep on a slow request, and how many there are: the handler skips the
/// wake-up when nobody sleeps. A sleeper re-checks the ring every `SLEEP_SLICE_MS`,
/// so a lost interrupt costs one slice, never a hang.
static SLEEPERS: IrqWait = IrqWait::new();
static SLEEPING: AtomicU32 = AtomicU32::new(0);
/// A request older than this puts a waiter that may sleep to sleep.
const SLEEP_AFTER_NS: u64 = 1_000_000;
const SLEEP_SLICE_MS: u64 = 10;
/// Completion interrupts taken (diagnostic).
static BLK_IRQS: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
/// Per-disk ISR status byte and INTx INTID (0 = none), for the shared-line
/// handler; slot = arming order.
static BLK_ISR: [core::sync::atomic::AtomicUsize; MAX_BLK_DEVICES] =
    [const { core::sync::atomic::AtomicUsize::new(0) }; MAX_BLK_DEVICES];
static BLK_INTID: [core::sync::atomic::AtomicU32; MAX_BLK_DEVICES] =
    [const { core::sync::atomic::AtomicU32::new(0) }; MAX_BLK_DEVICES];
#[cfg(target_arch = "aarch64")]
static BLK_ARMED: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);

/// Set when completions keep arriving with no interrupt (line masked by the
/// storm guard, or routing broken): waiters go back to spinning for good.
static BLK_IRQ_DEAD: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);
static BLK_IRQ_MISSES: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
const IRQ_MISS_LIMIT: u32 = 64;

/// Record whether a parked wait saw its completion interrupt.
fn irq_health(saw_irq: bool) {
    use core::sync::atomic::Ordering::Relaxed;
    if saw_irq { BLK_IRQ_MISSES.store(0, Relaxed); return; }
    if BLK_IRQ_MISSES.fetch_add(1, Relaxed) + 1 == IRQ_MISS_LIMIT {
        BLK_IRQ_DEAD.store(true, Relaxed);
        crate::kenv::pci::serial_debug("[VIRTIO-BLK] completions arrive without interrupts; back to polling\n");
    }
}

/// `virtio_blk.irq=0` on the kernel command line forces the spin wait. Read on
/// the first task-context wait: the command line is not available at probe time.
fn irq_knob_on() -> bool {
    use core::sync::atomic::Ordering::Relaxed;
    static KNOB: core::sync::atomic::AtomicU8 = core::sync::atomic::AtomicU8::new(0);
    match KNOB.load(Relaxed) {
        1 => true,
        2 => false,
        _ => {
            let on = crate::kenv::cmdline_word("virtio_blk.irq") != Some("0");
            KNOB.store(if on { 1 } else { 2 }, Relaxed);
            if !on { crate::kenv::pci::serial_debug("[VIRTIO-BLK] virtio_blk.irq=0: completion interrupt off, spinning\n"); }
            on
        }
    }
}

/// `virtio_blk.spin_us=N`: a waiter polls the used ring this long before it
/// parks on the completion interrupt (default 50). Read lazily like `irq`.
fn spin_window_ns() -> u64 {
    use core::sync::atomic::Ordering::Relaxed;
    static NS: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(u64::MAX);
    let v = NS.load(Relaxed);
    if v != u64::MAX { return v; }
    let us = crate::kenv::cmdline_word("virtio_blk.spin_us")
        .and_then(|w| w.parse::<u64>().ok()).unwrap_or(50).min(100_000);
    NS.store(us * 1000, Relaxed);
    us * 1000
}

/// Preemption off for the lifetime of the value; reschedules on drop.
struct PreemptOff;
impl PreemptOff {
    fn new() -> Self { sched::preempt_disable(); PreemptOff }
}
impl Drop for PreemptOff {
    fn drop(&mut self) { sched::preempt_enable(); }
}

/// Park the CPU until an interrupt arrives unless `done()` already holds. The
/// check and the park are atomic against the completion interrupt (aarch64
/// `wfi` wakes on a pending masked interrupt; x86_64 `sti; hlt` recognises it
/// at the `hlt`). IRQ state is preserved: a masked caller gets an explicit
/// window (preemption off, so the tick cannot switch tasks under the device
/// lock); an unmasked one has IRQs re-enabled on return.
fn park_until_irq(done: impl Fn() -> bool) -> bool {
    let mut halted = false;
    use core::sync::atomic::Ordering::SeqCst;
    // The completion IRQ kick finds this CPU through its WAITING_CPUS bit, set
    // for this park only (IRQs off, the holder has preemption off, so it
    // cannot migrate) and cleared before IRQs come back on. A CPU halted on
    // the device is not locked up: start a fresh soft-lockup section per park.
    fn my_bit() -> u64 {
        let cpu = crate::kenv::ipi::cpu_id();
        if cpu < 64 { 1u64 << cpu } else { 0 }
    }
    unsafe {
        if sched::irqs_masked() {
            sched::preempt_disable();
            let bit = my_bit();
            WAITING_CPUS.fetch_or(bit, SeqCst);
            sched::softlockup_touch();
            if !done() {
                halted = true;
                #[cfg(target_arch = "aarch64")]
                core::arch::asm!("wfi", options(nomem, nostack));
                #[cfg(target_arch = "x86_64")]
                core::arch::asm!("sti; hlt; cli", options(nomem, nostack));
            }
            WAITING_CPUS.fetch_and(!bit, SeqCst);
            sched::irq_window();
            sched::preempt_enable_no_resched();
        } else {
            #[cfg(target_arch = "aarch64")]
            {
                core::arch::asm!("msr daifset, #2", options(nomem, nostack));
                let bit = my_bit();
                WAITING_CPUS.fetch_or(bit, SeqCst);
                sched::softlockup_touch();
                if !done() { halted = true; core::arch::asm!("wfi", options(nomem, nostack)); }
                WAITING_CPUS.fetch_and(!bit, SeqCst);
                core::arch::asm!("msr daifclr, #2", options(nomem, nostack));
            }
            #[cfg(target_arch = "x86_64")]
            {
                core::arch::asm!("cli", options(nomem, nostack));
                let bit = my_bit();
                WAITING_CPUS.fetch_or(bit, SeqCst);
                sched::softlockup_touch();
                if !done() {
                    halted = true;
                    core::arch::asm!("sti; hlt; cli", options(nomem, nostack));
                }
                WAITING_CPUS.fetch_and(!bit, SeqCst);
                core::arch::asm!("sti", options(nomem, nostack));
            }
        }
    }
    halted
}

/// Wait statistics (`/proc/interrupts` "virtio-blk wait:" line): why each
/// park ended, to tell a lost or late wakeup from a timely IRQ.
static ST_WAITS: AtomicU64 = AtomicU64::new(0);
static ST_SPIN_HIT: AtomicU64 = AtomicU64::new(0);
static ST_PARK: AtomicU64 = AtomicU64::new(0);
static ST_RECHECK_HIT: AtomicU64 = AtomicU64::new(0);
static ST_HLT: AtomicU64 = AtomicU64::new(0);
static ST_WAKE_IRQ: AtomicU64 = AtomicU64::new(0);
static ST_WAKE_OTHER: AtomicU64 = AtomicU64::new(0);
static ST_WAKE_OTHER_DONE: AtomicU64 = AtomicU64::new(0);
static ST_WAKE_OTHER_NS: AtomicU64 = AtomicU64::new(0);
static ST_WAKE_IRQ_NS: AtomicU64 = AtomicU64::new(0);
static ST_SLEEP: AtomicU64 = AtomicU64::new(0);

/// Append the wait statistics line to `/proc/interrupts`.
pub fn wait_stats(w: &mut dyn core::fmt::Write) {
    use core::sync::atomic::Ordering::Relaxed;
    let _ = writeln!(w,
        "virtio-blk wait: waits={} spin_hit={} park={} recheck_hit={} hlt={} wake_irq={} wake_other={} wake_other_done={} wake_irq_us={} wake_other_us={} irqs={} sleeps={}",
        ST_WAITS.load(Relaxed), ST_SPIN_HIT.load(Relaxed), ST_PARK.load(Relaxed), ST_RECHECK_HIT.load(Relaxed),
        ST_HLT.load(Relaxed), ST_WAKE_IRQ.load(Relaxed), ST_WAKE_OTHER.load(Relaxed), ST_WAKE_OTHER_DONE.load(Relaxed),
        ST_WAKE_IRQ_NS.load(Relaxed) / 1000, ST_WAKE_OTHER_NS.load(Relaxed) / 1000, BLK_IRQS.load(Relaxed), ST_SLEEP.load(Relaxed));
}

/// Completion handler. `ctx` is 0 for a private MSI-X vector, else the INTID of
/// a shared INTx line (aarch64): every disk on that line has its ISR status
/// byte read, which deasserts the level line; a line none of them owns is
/// `None` for the other sharers.
extern "C" fn virtio_blk_irq(ctx: usize) -> crate::kenv::irq::IrqReturn {
    use core::sync::atomic::Ordering::{Acquire, Relaxed, SeqCst};
    if ctx != 0 {
        let mut ours = false;
        for i in 0..MAX_BLK_DEVICES {
            if BLK_INTID[i].load(Acquire) as usize != ctx { continue; }
            let p = BLK_ISR[i].load(Acquire) as *const u8;
            if !p.is_null() && unsafe { p.mmio_read() } & 1 != 0 { ours = true; }
        }
        if !ours { return crate::kenv::irq::IrqReturn::None; }
    }
    let nirq = BLK_IRQS.fetch_add(1, Relaxed);
    if nirq == 0 {
        crate::kenv::pci::serial_debug("[VIRTIO-BLK] first completion interrupt\n");
    }
    // Debug knob `dbg.irqprint=N` (default off): print a short line from this ISR every N IRQs.
    {
        static DBG_N: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(u64::MAX);
        let mut n = DBG_N.load(Relaxed);
        if n == u64::MAX && crate::kenv::cmdline_known() {
            n = crate::kenv::cmdline_opt("dbg.irqprint").unwrap_or(0);
            DBG_N.store(n, Relaxed);
        }
        if n != 0 && n != u64::MAX && nirq % n == 0 {
            crate::kenv::pci::serial_line(format_args!("[dbg.irqprint] blk irq #{}", nirq));
        }
    }
    let m = WAITING_CPUS.load(SeqCst);
    if m != 0 { crate::kenv::ipi::kick_cpus(m); }
    if SLEEPING.load(SeqCst) != 0 { SLEEPERS.notify(); }
    crate::kenv::irq::IrqReturn::Handled
}

impl VirtioBlkDevice {
    /// Arm the queue's completion interrupt; any failure leaves the disk on the
    /// spin path (the pre-existing, always-working fallback).
    unsafe fn arm_irq(&mut self) {
        #[allow(unused_imports)]
        use core::sync::atomic::Ordering::{Acquire, Release};
        let pci = &self._pci;
        #[allow(unused_variables)]
        let func = pci.function();
        #[cfg(target_arch = "x86_64")]
        if let Ok(tab) = crate::kenv::irq::MsixTable::enable(func) {
            const NO_VECTOR: u16 = 0xFFFF;
            if let Ok(h) = tab.request(0, virtio_blk_irq, 0) {
                let cfg = self.common_cfg;
                core::ptr::addr_of_mut!((*cfg).config_msix_vector).mmio_write(NO_VECTOR);
                core::ptr::addr_of_mut!((*cfg).queue_select).mmio_write(0);
                core::ptr::addr_of_mut!((*cfg).queue_msix_vector).mmio_write(0);
                if core::ptr::addr_of!((*cfg).queue_msix_vector).mmio_read() == 0 {
                    self.irq_armed = true;
                    crate::kenv::pci::serial_debug("[VIRTIO-BLK] MSI-X armed: vector ");
                    crate::kenv::pci::serial_debug_hex(h.vector().unwrap_or(0) as u32);
                    crate::kenv::pci::serial_debug("\n");
                }
            }
            return;
        }
        #[cfg(target_arch = "aarch64")]
        {
            let Some(isr) = self.isr_cfg else { return };
            let Some(intid) = func.intx_line() else { return };
            let slot = BLK_ARMED.load(Acquire);
            if slot >= MAX_BLK_DEVICES { return; }
            // Publish the ISR pointer, drain stale state, make sure the line has
            // a handler (one per INTID, shared by all disks on it), only then lift
            // INTx Disable.
            let _ = isr.mmio_read();
            BLK_ISR[slot].store(isr as usize, Release);
            BLK_INTID[slot].store(intid, Release);
            let have = (0..slot).any(|i| BLK_INTID[i].load(Acquire) == intid);
            if !have {
                match crate::kenv::irq::request_irq(crate::kenv::irq::IrqSource::Line(intid), virtio_blk_irq, intid as usize) {
                    Ok(h) => core::mem::forget(h),
                    Err(_) => {
                        BLK_INTID[slot].store(0, Release);
                        BLK_ISR[slot].store(0, Release);
                        crate::kenv::pci::serial_debug("[VIRTIO-BLK] INTx: line registration refused; polling only\n");
                        return;
                    }
                }
            }
            BLK_ARMED.store(slot + 1, Release);
            let cmd = pci_read_config_16(pci.bus, pci.dev, pci.func, 0x04);
            pci_write_config_16(pci.bus, pci.dev, pci.func, 0x04, cmd & !crate::kenv::pci::PCI_CMD_INTX_DISABLE);
            let _ = isr.mmio_read();
            self.irq_armed = true;
            crate::kenv::pci::serial_debug("[VIRTIO-BLK] INTx armed: INTID ");
            crate::kenv::pci::serial_debug_hex(intid);
            crate::kenv::pci::serial_debug("\n");
        }
    }
}

// ── VirtIO block request header ──────────────────────────────────────────────

#[repr(C, packed)]
struct VirtioBlkReqHdr { type_: u32, reserved: u32, sector: u64 }

// ── Per-device state ─────────────────────────────────────────────────────────

/// Fixed once probed; everything a request changes is in `VirtioDisk`.
struct VirtioBlkDevice {
    _pci: PciDevice,
    common_cfg: *mut VirtioPciCommonCfg,
    notify_cfg: *mut u32,
    notify_off_multiplier: u32,
    /// Doorbell offset of queue 0 (`VirtQueue::notify_off`).
    queue_notify_off: u16,
    /// Device capacity in 512-byte sectors, from VIRTIO_PCI_CAP_DEVICE_CFG.
    /// 0 if the device-config capability wasn't found (capacity unknown).
    capacity_sectors: u64,
    /// VIRTIO_BLK_F_FLUSH negotiated: the host caches writes and T_FLUSH commits them.
    /// False = write-through: completed writes are durable, flush is a no-op.
    has_flush: bool,
    /// VIRTIO_BLK_F_RO: writes are refused before the device sees them.
    read_only: bool,
    /// VIRTIO_BLK_F_DISCARD negotiated, with the limits of the device configuration.
    discard: Option<crate::blockdev::DiscardLimits>,
    /// A completion interrupt is armed (MSI-X on x86_64, shared INTx SPI on
    /// aarch64): a waiter parks the CPU instead of spinning the used ring.
    irq_armed: bool,
    #[cfg_attr(not(target_arch = "aarch64"), allow(dead_code))] // the INTx path
    isr_cfg: Option<*const u8>,
}

unsafe impl Send for VirtioBlkDevice {}
unsafe impl Sync for VirtioBlkDevice {}

// ── Cap walk helpers ──────────────────────────────────────────────────────────

/// Enable PCI Memory Space (bit 1) and Bus Master (bit 2) for `pci`.
///
/// Without these the device's BARs do not decode (MMIO reads return all-ones)
/// and it performs no virtqueue DMA.  UEFI firmware normally sets them, but it
/// does not reliably cover every device (e.g. the third virtio-blk device on
/// the aarch64 `virt` machine), so the driver must enable them itself.
unsafe fn enable_pci_mmio(pci: &PciDevice) {
    let cmd = pci_read_config_16(pci.bus, pci.dev, pci.func, 0x04);
    // Memory Space + Bus Master on; INTx Disable (bit 10) on: this driver
    // polls and never reads its ISR status, so an asserted INTx would stay
    // asserted forever and, on the virt board's shared PCIe lines, storm the
    // GPU's completion interrupt (`virtio_gpu::enable_intx`).
    pci_write_config_16(pci.bus, pci.dev, pci.func, 0x04, (cmd | 0x0006) | crate::kenv::pci::PCI_CMD_INTX_DISABLE);
}

/// Resolve a BAR index to its 64-bit MMIO base address, or 0 if I/O space.
fn bar64(pci: &PciDevice, bar_idx: usize) -> u64 {
    let raw = pci.bars[bar_idx];
    if raw & 1 != 0 { return 0; } // I/O space
    if (raw >> 1) & 3 == 2 && bar_idx + 1 < 6 {
        (raw & !0xF) as u64 | ((pci.bars[bar_idx + 1] as u64) << 32)
    } else {
        (raw & !0xF) as u64
    }
}

/// Walk the PCI cap list, map each VirtIO MMIO region, and return pointers to
/// COMMON_CFG and NOTIFY_CFG together with the notify_off_multiplier.
unsafe fn walk_caps(
    pci: &PciDevice,
) -> (Option<*mut VirtioPciCommonCfg>, Option<*mut u32>, u32, Option<*const u64>, Option<*const u8>) {
    let mut common_cfg: Option<*mut VirtioPciCommonCfg> = None;
    let mut notify_cfg: Option<*mut u32> = None;
    let mut notify_off_multiplier = 0u32;
    let mut device_cfg: Option<*const u64> = None;
    let mut isr_cfg: Option<*const u8> = None;

    let mut cap_ptr = pci_read_config_8(pci.bus, pci.dev, pci.func, 0x34);
    while cap_ptr != 0 {
        let cap_id = pci_read_config_8(pci.bus, pci.dev, pci.func, cap_ptr);
        if cap_id == 0x09 {
            let cfg_type = pci_read_config_8(pci.bus, pci.dev, pci.func, cap_ptr + 3);
            let bar_idx  = pci_read_config_8(pci.bus, pci.dev, pci.func, cap_ptr + 4) as usize;
            let offset   = pci_read_config_32(pci.bus, pci.dev, pci.func, cap_ptr + 8);
            let length   = pci_read_config_32(pci.bus, pci.dev, pci.func, cap_ptr + 12);

            if bar_idx < 6 {
                let base = bar64(pci, bar_idx);
                if base != 0 {
                    let phys = base as usize + offset as usize;
                    let virt = mm::paging::map_kernel_device(
                        phys, length as usize,
                        mm::paging::PageFlags::PRESENT
                            | mm::paging::PageFlags::WRITABLE
                            | mm::paging::PageFlags::MMIO,
                    ).unwrap_or_else(|| mm::phys_to_virt(phys));

                    match cfg_type {
                        VIRTIO_PCI_CAP_COMMON_CFG => {
                            common_cfg = Some(virt as *mut VirtioPciCommonCfg);
                        }
                        VIRTIO_PCI_CAP_NOTIFY_CFG => {
                            notify_off_multiplier =
                                pci_read_config_32(pci.bus, pci.dev, pci.func, cap_ptr + 16);
                            notify_cfg = Some(virt as *mut u32);
                        }
                        VIRTIO_PCI_CAP_DEVICE_CFG => {
                            // struct virtio_blk_config's first field is `capacity`
                            // (u64, in 512-byte sectors) at offset 0.
                            device_cfg = Some(virt as *const u64);
                        }
                        VIRTIO_PCI_CAP_ISR_CFG => { isr_cfg = Some(virt as *const u8); }
                        _ => {}
                    }
                }
            }
        }
        cap_ptr = pci_read_config_8(pci.bus, pci.dev, pci.func, cap_ptr + 1);
    }

    (common_cfg, notify_cfg, notify_off_multiplier, device_cfg, isr_cfg)
}

/// Write device_status=0 to reset `pci` without touching its virtqueues.
///
/// Called in a first pass before any queue setup to avoid the QEMU
/// blk_drain() re-entrancy deadlock: after two devices have queue_enable=1,
/// writing device_status=0 to a third triggers blk_drain() from inside an
/// MMIO write handler, where aio_poll() cannot run — causing a deadlock.
/// Resetting all devices first means blk_drain() sees no pending I/O.
unsafe fn pre_reset_device(pci: &PciDevice) {
    enable_pci_mmio(pci);
    let (common_cfg, _, _, _, _) = walk_caps(pci);
    if let Some(cfg) = common_cfg {
        core::ptr::addr_of_mut!((*cfg).device_status).mmio_write(0u8);
    }
}

impl VirtioBlkDevice {
    /// Initialize a VirtIO block device.
    ///
    /// `reset_done`: if true, device_status=0 was already written in a prior
    /// pass and this function starts from ACKNOWLEDGE.
    unsafe fn new(pci: PciDevice, reset_done: bool) -> Option<(Self, VirtQueue)> {
        enable_pci_mmio(&pci);
        let (common_cfg, notify_cfg, notify_off_multiplier, device_cfg, isr_cfg) = walk_caps(&pci);
        let common_cfg = common_cfg?;
        let notify_cfg = notify_cfg?;
        let capacity_sectors = device_cfg.map_or(0, |p| p.mmio_read());

        let ds = core::ptr::addr_of_mut!((*common_cfg).device_status);

        if !reset_done {
            ds.mmio_write(0u8);
        }
        ds.mmio_write(VIRTIO_STATUS_ACKNOWLEDGE);
        ds.mmio_write(VIRTIO_STATUS_ACKNOWLEDGE | VIRTIO_STATUS_DRIVER);

        // Feature bits 0-31. VIRTIO_BLK_F_FLUSH (bit 9): offered = the host backend
        // has a volatile (writeback) cache and honours T_FLUSH. Not offered = write-through:
        // a completed write is durable and flush is a documented no-op (Linux virtio_blk
        // does the same: no F_FLUSH -> no flush requests are ever sent).
        // VIRTIO_BLK_F_CONFIG_WCE (bit 11) is deliberately not negotiated: we leave the
        // host's chosen cache mode alone and always flush when F_FLUSH is on.
        core::ptr::addr_of_mut!((*common_cfg).device_feature_select).mmio_write(0u32);
        let dev_feat_lo = core::ptr::addr_of!((*common_cfg).device_feature).mmio_read();
        let has_flush = dev_feat_lo & VIRTIO_BLK_F_FLUSH != 0;
        let read_only = dev_feat_lo & VIRTIO_BLK_F_RO != 0;
        // Discard only with the limits the device names; without them the feature is left off.
        let cfg32 = |off: usize| device_cfg.map_or(0, |p| ((p as usize + off) as *const u32).mmio_read());
        let blk_size = dev_feat_lo & VIRTIO_BLK_F_BLK_SIZE;
        let discard = if dev_feat_lo & VIRTIO_BLK_F_DISCARD != 0 && device_cfg.is_some() {
            crate::discard::virtio_limits(cfg32(CFG_MAX_DISCARD_SECTORS), cfg32(CFG_MAX_DISCARD_SEG), cfg32(CFG_DISCARD_ALIGN),
                                          (blk_size != 0).then(|| cfg32(CFG_BLK_SIZE)))
        } else { None };
        core::ptr::addr_of_mut!((*common_cfg).driver_feature_select).mmio_write(0u32);
        core::ptr::addr_of_mut!((*common_cfg).driver_feature).mmio_write(
            if has_flush { VIRTIO_BLK_F_FLUSH } else { 0 }
            | dev_feat_lo & VIRTIO_BLK_F_RO
            | if discard.is_some() { VIRTIO_BLK_F_DISCARD | blk_size } else { 0 });
        if let Some(l) = discard {
            crate::kenv::pci::serial_debug(&alloc::format!(
                "[VIRTIO-BLK] F_DISCARD negotiated: units of {} sectors, at most {} per request\n", l.granularity, l.max));
        }
        crate::kenv::pci::serial_debug(if has_flush {
            "[VIRTIO-BLK] F_FLUSH negotiated: writeback cache, flush sends T_FLUSH\n"
        } else {
            "[VIRTIO-BLK] no F_FLUSH: write-through device, flush is a no-op\n"
        });

        // Feature bit 32 = VIRTIO_F_VERSION_1: mandatory for the modern PCI
        // transport.  Without it, transitional devices (0x1001) stay in legacy
        // mode and return queue_notify_off=0xFFFF to signal "use I/O-port
        // notification" — which doesn't exist on AArch64 — producing a wildly
        // wrong doorbell address.
        core::ptr::addr_of_mut!((*common_cfg).device_feature_select).mmio_write(1u32);
        let dev_feat_hi = core::ptr::addr_of!((*common_cfg).device_feature).mmio_read();
        const VIRTIO_F_VERSION_1: u32 = 1 << 0; // bit 32 of the full feature set
        if dev_feat_hi & VIRTIO_F_VERSION_1 != 0 {
            core::ptr::addr_of_mut!((*common_cfg).driver_feature_select).mmio_write(1u32);
            core::ptr::addr_of_mut!((*common_cfg).driver_feature).mmio_write(VIRTIO_F_VERSION_1);
        }

        ds.mmio_write(
            VIRTIO_STATUS_ACKNOWLEDGE | VIRTIO_STATUS_DRIVER | VIRTIO_STATUS_FEATURES_OK,
        );
        // Verify FEATURES_OK was accepted; if not, features negotiation failed.
        if ds.mmio_read() & VIRTIO_STATUS_FEATURES_OK == 0 {
            return None;
        }

        let queue = VirtQueue::alloc(0, common_cfg)?;

        ds.mmio_write(
            VIRTIO_STATUS_ACKNOWLEDGE
                | VIRTIO_STATUS_DRIVER
                | VIRTIO_STATUS_FEATURES_OK
                | VIRTIO_STATUS_DRIVER_OK,
        );

        let queue_notify_off = queue.notify_off;
        Some((Self {
            _pci: pci,
            common_cfg,
            notify_cfg,
            notify_off_multiplier,
            queue_notify_off,
            capacity_sectors,
            has_flush,
            read_only,
            discard,
            irq_armed: false,
            isr_cfg,
        }, queue))
    }

    fn notify(&self) {
        unsafe {
            let notify_addr = (self.notify_cfg as usize
                + self.queue_notify_off as usize * self.notify_off_multiplier as usize)
                as *mut u16;
            leandros_lib::mmio::write(notify_addr, 0);
        }
    }
}

// ── Lanes ─────────────────────────────────────────────────────────────────────
//
// The queue takes many requests at once, so no lock covers the whole disk while
// it works. Each kind of request has its own lane: a header page, a bounce
// buffer and three descriptors behind a sleeping FIFO mutex, held for one
// request. A reader therefore waits for other readers only, never for a flush
// or a throttled write that keeps the host busy for seconds. The ring itself is
// behind a spinlock held for a few instructions per submit and per reap.
//
// Callers that cannot sleep share `LANE_ATOMIC`. Its holder keeps preemption off
// and never sleeps, so on one CPU a spinning waiter always waits for a holder
// that makes progress. The holders of the other lanes may sleep: only tasks that
// sleep as well wait for them.

const LANE_ATOMIC: usize = 0;
const LANE_READ: usize = 1;
const LANE_WRITE: usize = 2;
const LANE_FLUSH: usize = 3;
const LANES: usize = 4;
/// `[IOLOCK]`/`[LOCKHOLD]`/`[LOCKWAIT]` names, by lane.
const LANE_NAMES: [&str; LANES] = ["VIRTIO_BLK_ATOMIC", "VIRTIO_BLK_RD", "VIRTIO_BLK_WR", "VIRTIO_BLK_FLUSH"];
/// Descriptors of one lane: header, status, data. Lane `i` owns `3i..3i+3`.
const LANE_DESCS: usize = 3;

/// DMA memory of one lane, owned by the holder of its mutex.
struct Slot {
    /// 4096-byte page: [VirtioBlkReqHdr (16B)] [status (1B)]
    req_phys: usize,
    /// Bounce buffer of `MAX_IO_BYTES`; 0 on the flush lane.
    data_phys: usize,
}

struct Lane {
    slot: sched::iolock::IoMutex<Slot>,
    /// The request in flight has completed (set by whoever reaps the used ring).
    done: AtomicBool,
}

/// All lanes, or just the first one when memory or the queue is too small: then
/// every request goes through it. `None` = not even that.
fn alloc_lanes(queue_size: u16) -> Option<alloc::vec::Vec<Lane>> {
    if (queue_size as usize) < LANE_DESCS { return None; }
    let want = if queue_size as usize / LANE_DESCS < LANES { 1 } else { LANES };
    let mut mem: [Option<(usize, usize)>; LANES] = [None; LANES];
    for (i, m) in mem.iter_mut().enumerate().take(want) {
        let Some(req) = mm::buddy::alloc(0) else { break };
        let data = if i == LANE_FLUSH { Some(0) } else { mm::buddy::alloc(DATA_BUF_ORDER) };
        let Some(data) = data else { mm::buddy::free(req, 0); break };
        unsafe {
            core::ptr::write_bytes(mm::phys_to_virt(req) as *mut u8, 0, 4096);
            if data != 0 { core::ptr::write_bytes(mm::phys_to_virt(data) as *mut u8, 0, MAX_IO_BYTES); }
        }
        *m = Some((req, data));
    }
    if mem.iter().any(|m| m.is_none()) {
        for (req, data) in mem[1..].iter_mut().filter_map(|m| m.take()) {
            mm::buddy::free(req, 0);
            if data != 0 { mm::buddy::free(data, DATA_BUF_ORDER); }
        }
        crate::kenv::pci::serial_debug("[VIRTIO-BLK] small queue or no memory: one request at a time\n");
    }
    mem[0]?;
    Some(mem.into_iter().zip(LANE_NAMES).filter_map(|(m, name)| {
        let (req_phys, data_phys) = m?;
        Some(Lane { slot: sched::iolock::IoMutex::new(0, name, Slot { req_phys, data_phys }), done: AtomicBool::new(false) })
    }).collect())
}

// ── BlockDevice adapter ───────────────────────────────────────────────────────

/// One probed virtio-blk disk as registered with `crate::blkdev`.
pub struct VirtioDisk {
    hw: VirtioBlkDevice,
    ring: sched::ksync::KSpinLock<VirtQueue>,
    /// The used ring and the driver's position in it, for a check without the ring lock.
    used: *const VirtqUsed,
    last_used: AtomicU16,
    /// `LANES` of them, or one shared by everybody (`alloc_lanes`).
    lanes: alloc::vec::Vec<Lane>,
    /// Set when the device failed a request in flight; every later request
    /// fails fast with `BlkErr::Io`.
    dead: AtomicBool,
    /// The device answered a discard with S_UNSUPP: none is sent again.
    no_discard: AtomicBool,
    /// Flushes started, and the highest start number that succeeded: a caller queued
    /// behind a flush that started after it asked needs none of its own.
    flush_started: AtomicU64,
    flush_done: AtomicU64,
    capacity_sectors: u64,
    /// The device's setup from before a sleep.
    asleep: spin::Mutex<Option<VirtioState>>,
}

unsafe impl Send for VirtioDisk {}
unsafe impl Sync for VirtioDisk {}

impl VirtioDisk {
    /// Something is on the used ring that nobody has reaped yet.
    fn unreaped(&self) -> bool {
        unsafe { core::ptr::addr_of!((*self.used).idx).read_volatile() != self.last_used.load(Ordering::Acquire) }
    }

    /// File every completion on the used ring with its lane. Skipped while
    /// another waiter is at it.
    fn reap(&self, me: usize) {
        if !self.unreaped() { return; }
        let mut others = false;
        {
            let Some(mut q) = self.ring.try_lock() else { return };
            while let Some(id) = unsafe { q.pop_used() } {
                let lane = id as usize / LANE_DESCS;
                if let Some(l) = self.lanes.get(lane) { l.done.store(true, Ordering::Release); }
                others |= lane != me;
            }
            self.last_used.store(q.last_used_idx, Ordering::Release);
        }
        // Its own interrupt woke the other waiter already, unless it was lost.
        if others && SLEEPING.load(Ordering::SeqCst) != 0 { SLEEPERS.notify(); }
    }

    /// `device_status` check and slow-request report of a waiting request. Returns the time since `t0`.
    fn check_device(&self, t0: u64, warn_at: &mut u64, slow: &mut bool, type_: u32, sector: u64) -> Result<u64, WaitErr> {
        let st = unsafe { core::ptr::addr_of!((*self.hw.common_cfg).device_status).mmio_read() };
        if st == 0xFF || st & (VIRTIO_STATUS_NEEDS_RESET | VIRTIO_STATUS_FAILED) != 0 {
            return Err(WaitErr::Status(st));
        }
        let el = sched::monotonic_ns().saturating_sub(t0);
        if el > *warn_at {
            while *warn_at <= el && *warn_at != u64::MAX { *warn_at = warn_at.saturating_mul(2); }
            *slow = true;
            // Tells whether the device still owes the request, and from one line to the next whether it answers others.
            let ring = self.ring.try_lock().map(|q| unsafe {
                (core::ptr::addr_of!((*q.avail).idx).mmio_read(), core::ptr::addr_of!((*q.used).idx).read_volatile(), q.last_used_idx)
            });
            let ring = ring.map_or(alloc::string::String::from("ring busy"),
                |(asked, answered, seen)| alloc::format!("ring: asked {asked}, answered {answered}, seen {seen}"));
            crate::kenv::pci::serial_debug(&alloc::format!(
                "[VIRTIO-BLK] slow request: type {} sector {} unanswered for {} ms (device_status {:#04x}); still waiting; disk of {} sectors, {}, {} interrupts\n",
                type_, sector, el / 1_000_000, st, self.capacity_sectors, ring, BLK_IRQS.load(Ordering::Relaxed)));
        }
        Ok(el)
    }

    /// Wait for the request in flight on lane `me`.
    ///
    /// The driver reads the used ring itself, so a lost IRQ cannot strand a
    /// request. Most requests finish within microseconds, and a wfi/IPI wake
    /// costs far more than that: spin first, then park the CPU, and once the
    /// request is `SLEEP_AFTER_NS` old and the caller may sleep, let the CPU run
    /// other tasks. `device_status` is read on the way: all-ones (gone) or
    /// NEEDS_RESET/FAILED fails at once. A request that is merely slow (a host
    /// too loaded to schedule QEMU's block backend) is waited for, with a
    /// warning at `slow_ns` and each doubling after. Returns whether it was
    /// slow. On failure the request is still owned by the device, so the
    /// caller must not touch the lane's DMA pages again.
    fn wait_for_completion(&self, me: usize, t0: u64, slow_ns: u64, type_: u32, sector: u64, sleepable: bool) -> Result<bool, WaitErr> {
        use Ordering::Relaxed;
        let done = &self.lanes[me].done;
        let armed = self.hw.irq_armed && sched::current_pid() != 0 && irq_knob_on() && !BLK_IRQ_DEAD.load(Relaxed);
        let irq0 = BLK_IRQS.load(Relaxed);
        let mut warn_at = slow_ns;
        let mut slow = false;
        ST_WAITS.fetch_add(1, Relaxed);
        {
            // No task switch while spinning or parked: the completion IPI finds this CPU by its bit.
            let _p = PreemptOff::new();
            if armed {
                let win = spin_window_ns();
                let s0 = sched::monotonic_ns();
                let mut n = 0u32;
                loop {
                    self.reap(me);
                    if done.load(Ordering::Acquire) { ST_SPIN_HIT.fetch_add(1, Relaxed); return Ok(false); }
                    core::hint::spin_loop();
                    n = n.wrapping_add(1);
                    if n % 16 == 0 && sched::monotonic_ns().saturating_sub(s0) >= win { break; }
                }
            }
            let mut spins: u32 = 0;
            loop {
                self.reap(me);
                if done.load(Ordering::Acquire) {
                    if armed { irq_health(BLK_IRQS.load(Relaxed) != irq0); }
                    return Ok(slow);
                }
                spins = spins.wrapping_add(1);
                if armed {
                    ST_PARK.fetch_add(1, Relaxed);
                    let i0 = BLK_IRQS.load(Relaxed);
                    let p0 = sched::monotonic_ns();
                    if park_until_irq(|| done.load(Ordering::Acquire) || self.unreaped()) {
                        ST_HLT.fetch_add(1, Relaxed);
                        let dt = sched::monotonic_ns().saturating_sub(p0);
                        if BLK_IRQS.load(Relaxed) != i0 {
                            ST_WAKE_IRQ.fetch_add(1, Relaxed);
                            ST_WAKE_IRQ_NS.fetch_add(dt, Relaxed);
                        } else {
                            ST_WAKE_OTHER.fetch_add(1, Relaxed);
                            ST_WAKE_OTHER_NS.fetch_add(dt, Relaxed);
                            if done.load(Relaxed) || self.unreaped() { ST_WAKE_OTHER_DONE.fetch_add(1, Relaxed); }
                        }
                    } else {
                        ST_RECHECK_HIT.fetch_add(1, Relaxed);
                    }
                } else {
                    core::hint::spin_loop();
                }
                if armed || spins % 256 == 0 {
                    // A syscall (aarch64 reads run IRQ-masked with preemption
                    // enabled) or a page fault: take the tick.
                    irq_window_if_masked();
                    self.reap(me);
                    if done.load(Ordering::Acquire) { continue; }
                    let el = self.check_device(t0, &mut warn_at, &mut slow, type_, sector)?;
                    if sleepable && el >= SLEEP_AFTER_NS { break; }
                }
            }
        }
        SLEEPING.fetch_add(1, Ordering::SeqCst);
        let r = loop {
            // Sampled before the ring: a completion after this look ends the wait at once.
            let mut seen = SLEEPERS.seen();
            self.reap(me);
            // Somebody else had the ring lock for a moment, perhaps to submit: nobody files what is there, and no
            // other interrupt announces it. Look again, and if the lock is still taken, soon.
            let mut missed = !done.load(Ordering::Acquire) && self.unreaped();
            if missed {
                core::hint::spin_loop();
                self.reap(me);
                missed = self.unreaped();
            }
            if done.load(Ordering::Acquire) { break Ok(slow); }
            if let Err(e) = self.check_device(t0, &mut warn_at, &mut slow, type_, sector) { break Err(e); }
            ST_SLEEP.fetch_add(1, Relaxed);
            SLEEPERS.wait(&mut seen, if armed && !missed { SLEEP_SLICE_MS } else { 1 });
        };
        SLEEPING.fetch_sub(1, Ordering::SeqCst);
        if armed && r.is_ok() { irq_health(BLK_IRQS.load(Relaxed) != irq0); }
        r
    }

    /// Run one request on lane `me`, whose mutex the caller holds (`slot`).
    /// Returns true on success (VIRTIO_BLK_S_OK == 0).
    /// `span` must be a non-zero multiple of 512 no larger than MAX_IO_BYTES;
    /// `buf` covers `span` bytes. `sector` is in 512-byte units.
    /// `nowait` (panic path): fail instead of waiting for the ring lock.
    fn do_io(&self, me: usize, slot: &Slot, type_: u32, sector: u64, buf: *mut u8, span: usize, sleepable: bool, nowait: bool) -> bool {
        // FLUSH is the one request type with no data buffer: header + status
        // only. Everything else must name at least one sector.
        let is_flush = type_ == VIRTIO_BLK_T_FLUSH;
        let unit = if type_ == VIRTIO_BLK_T_DISCARD { DISCARD_SEG } else { SECTOR };
        if !is_flush && (span == 0 || span % unit != 0 || span > MAX_IO_BYTES || slot.data_phys == 0) { return false; }
        if self.dead.load(Ordering::Acquire) { return false; }
        let lane = &self.lanes[me];
        unsafe {
            // Fill request header
            let hdr = mm::phys_to_virt(slot.req_phys) as *mut VirtioBlkReqHdr;
            (*hdr).type_ = type_;
            (*hdr).reserved = 0;
            (*hdr).sector = sector;
            // Status byte at offset 16 of the request page
            let status_phys = slot.req_phys + 16;
            let status_ptr = mm::phys_to_virt(status_phys) as *mut u8;
            status_ptr.write_volatile(0xFF); // sentinel; device overwrites with 0=ok

            if type_ == VIRTIO_BLK_T_OUT || type_ == VIRTIO_BLK_T_DISCARD {
                // Copy caller data into DMA buffer before write
                core::ptr::copy_nonoverlapping(buf, mm::phys_to_virt(slot.data_phys) as *mut u8, span);
            }

            let t0 = sched::monotonic_ns();
            let k = knobs();
            let seq = REQ_SEQ.fetch_add(1, Ordering::Relaxed) + 1;
            let every = k.every_k != 0 && seq % k.every_k == 0;
            let injected = (k.delay_n != 0 && seq == k.delay_n) || every;
            if injected {
                let delay_ns = if every { k.every_ns } else { k.delay_ns };
                // Injected slow device: the request reaches the ring
                // delay_ns late. The wait below counts from t0.
                crate::kenv::pci::serial_debug(&alloc::format!(
                    "[VIRTIO-BLK] inject: request #{} (type {} sector {}) delayed {} ms\n",
                    seq, type_, sector, delay_ns / 1_000_000));
                while sched::monotonic_ns().saturating_sub(t0) < delay_ns {
                    irq_window_if_masked();
                    for _ in 0..256 { core::hint::spin_loop(); }
                }
            }

            let head = (me * LANE_DESCS) as u16;
            {
                let mut q = if nowait {
                    match self.ring.try_lock() { Some(q) => q, None => return false }
                } else { self.ring.lock() };
                // Under the ring lock: a resume ends the requests that are on the ring, never one that is not yet.
                lane.done.store(false, Ordering::Relaxed);
                let put = |i: u16, addr: usize, len: usize, flags: u16, next: u16| {
                    let d = q.desc.add(i as usize);
                    (*d).addr = addr as u64; (*d).len = len as u32; (*d).flags = flags; (*d).next = next;
                };
                // No data descriptor on a FLUSH: one that carries it is a spec
                // violation and QEMU rejects the whole request.
                put(head, slot.req_phys, 16, VIRTQ_DESC_F_NEXT, if is_flush { head + 1 } else { head + 2 });
                put(head + 1, status_phys, 1, VIRTQ_DESC_F_WRITE, 0);
                if !is_flush {
                    let dir = if type_ == VIRTIO_BLK_T_IN { VIRTQ_DESC_F_WRITE } else { 0 };
                    put(head + 2, slot.data_phys, span, VIRTQ_DESC_F_NEXT | dir, head + 1);
                }
                q.submit(head);
            }
            self.hw.notify();
            match self.wait_for_completion(me, t0, k.slow_ns, type_, sector, sleepable) {
                Ok(slow) => {
                    // An injected delay is spent before the wait starts, so a
                    // fast host answers inside the spin window and the wait
                    // reports Ok(false): judge those by the total time.
                    let el = if slow || injected { sched::monotonic_ns().saturating_sub(t0) } else { 0 };
                    if slow || (injected && el > k.slow_ns) {
                        crate::kenv::pci::serial_debug(&alloc::format!(
                            "[VIRTIO-BLK] slow request: type {} sector {} completed after {} ms (status {})\n",
                            type_, sector, el / 1_000_000, status_ptr.read_volatile()));
                    }
                }
                Err(WaitErr::Status(st)) => {
                    // The descriptors and DMA pages stay with the device
                    // forever: it may still complete (and DMA) later, so
                    // never reuse them.
                    self.dead.store(true, Ordering::Release);
                    crate::kenv::pci::serial_debug(&alloc::format!(
                        "[VIRTIO-BLK] request type {} sector {} device failed (device_status {:#04x}); disk marked dead\n",
                        type_, sector, st));
                    return false;
                }
            }
            let ok = status_ptr.read_volatile() == 0;
            if type_ == VIRTIO_BLK_T_DISCARD && status_ptr.read_volatile() == VIRTIO_BLK_S_UNSUPP { self.no_discard.store(true, Ordering::Release); }
            if ok && type_ == VIRTIO_BLK_T_IN {
                // Copy DMA buffer into caller buffer after read
                core::ptr::copy_nonoverlapping(mm::phys_to_virt(slot.data_phys) as *const u8, buf, span);
            }
            ok
        }
    }

    /// One request of at most `MAX_IO_BYTES` on the lane of its kind.
    /// `nowait`: fail with `Io` instead of waiting for a lane (panic path).
    /// `flushed_before`: for a flush, `flush_started` when it was asked for.
    fn request(&self, type_: u32, sector: u64, buf: *mut u8, span: usize, nowait: bool, flushed_before: u64) -> Result<(), crate::blockdev::BlkErr> {
        use crate::blockdev::BlkErr;
        let sleepable = !nowait && self.lanes.len() == LANES && sched::current_pid() != 0 && sched::irqctx::can_sleep();
        let me = match type_ {
            _ if !sleepable => LANE_ATOMIC,
            VIRTIO_BLK_T_IN => LANE_READ,
            VIRTIO_BLK_T_OUT | VIRTIO_BLK_T_DISCARD => LANE_WRITE,
            _ => LANE_FLUSH,
        };
        let lock = &self.lanes[me].slot;
        let Some(slot) = (if nowait { lock.try_lock_nowait() } else { lock.lock_bounded() }) else { return Err(BlkErr::Io) };
        // The holder of the atomic lane must not be preempted: on -smp 1 its
        // non-sleeping waiters would spin with nobody left to finish the request.
        // The preempt-off includes the long completion park (`park_until_irq`
        // restarts the soft-lockup section per park, so a slow device is not
        // reported as a lockup). It ends after the lane is released.
        let _p = if sleepable { None } else { Some(PreemptOff::new()) };
        let slot = slot; // dropped before `_p`
        if type_ != VIRTIO_BLK_T_FLUSH {
            return if self.do_io(me, &slot, type_, sector, buf, span, sleepable, nowait) { Ok(()) } else { Err(BlkErr::Io) };
        }
        if self.flush_done.load(Ordering::SeqCst) > flushed_before { return Ok(()); }
        let mine = self.flush_started.fetch_add(1, Ordering::SeqCst) + 1;
        if !self.do_io(me, &slot, type_, 0, buf, 0, sleepable, nowait) { return Err(BlkErr::Io); }
        self.flush_done.fetch_max(mine, Ordering::SeqCst);
        Ok(())
    }

    fn rw(&self, type_: u32, lba: u64, buf: *mut u8, len: usize, nowait: bool) -> Result<(), crate::blockdev::BlkErr> {
        use crate::blockdev::BlkErr;
        if len == 0 || len % SECTOR != 0 { return Err(BlkErr::BadBuffer); }
        if self.capacity_sectors != 0 && lba + (len / SECTOR) as u64 > self.capacity_sectors {
            return Err(BlkErr::OutOfRange);
        }
        // The lane is dropped and re-taken between MAX_IO_BYTES chunks (FIFO
        // hand-off to the next waiter), so a long request never starves a queued one.
        let mut done = 0usize;
        while done < len {
            let n = (len - done).min(MAX_IO_BYTES);
            self.request(type_, lba + (done / SECTOR) as u64, unsafe { buf.add(done) }, n, nowait, 0)?;
            done += n;
        }
        Ok(())
    }
}

impl crate::blockdev::BlockDevice for VirtioDisk {
    fn sector_size(&self) -> u32 { SECTOR as u32 }
    fn capacity_sectors(&self) -> u64 { self.capacity_sectors }
    fn read_sectors(&self, lba: u64, buf: &mut [u8]) -> Result<(), crate::blockdev::BlkErr> {
        self.rw(VIRTIO_BLK_T_IN, lba, buf.as_mut_ptr(), buf.len(), false)
    }
    fn write_sectors(&self, lba: u64, buf: &[u8]) -> Result<(), crate::blockdev::BlkErr> {
        // do_io only reads from `buf` for T_OUT (copies it into the DMA page).
        self.rw(VIRTIO_BLK_T_OUT, lba, buf.as_ptr() as *mut u8, buf.len(), false)
    }
    /// Panic-path write: never waits for a lane (nor its internal spinlock) or the ring lock. The
    /// request itself still parks for its completion IRQ like any other.
    fn try_write_sectors(&self, lba: u64, buf: &[u8]) -> Result<(), crate::blockdev::BlkErr> {
        self.rw(VIRTIO_BLK_T_OUT, lba, buf.as_ptr() as *mut u8, buf.len(), true)
    }
    /// Commit the device's volatile write cache to stable storage.
    ///
    /// A completed write request is not the same as the data being durable:
    /// the backend may still hold it in a writeback cache. Without this an
    /// `fsync` that flushed every kernel-side buffer would still be making a
    /// promise it could not keep.
    fn flush(&self) -> Result<(), crate::blockdev::BlkErr> {
        // Without F_FLUSH the device is write-through (and sending T_FLUSH would be a spec violation).
        if !self.hw.has_flush { return Ok(()); }
        // A flush that starts from here on covers every write that has completed by now.
        let before = self.flush_started.load(Ordering::SeqCst);
        self.request(VIRTIO_BLK_T_FLUSH, 0, core::ptr::null_mut(), 0, false, before)
    }
    fn has_volatile_cache(&self) -> bool { self.hw.has_flush }
    fn read_only(&self) -> bool { self.hw.read_only }
    fn discard_limits(&self) -> Option<crate::blockdev::DiscardLimits> {
        self.hw.discard.filter(|_| !self.hw.read_only && !self.no_discard.load(Ordering::Acquire))
    }
    fn discard(&self, lba: u64, nsect: u32) -> Result<(), crate::blockdev::BlkErr> {
        use crate::blockdev::BlkErr;
        let l = self.discard_limits().ok_or(BlkErr::Unsupported)?;
        if nsect == 0 || nsect > l.max { return Err(BlkErr::BadBuffer); }
        if lba.checked_add(nsect as u64).map_or(true, |end| end > self.capacity_sectors) { return Err(BlkErr::OutOfRange); }
        let mut seg = [0u8; DISCARD_SEG];
        seg[..8].copy_from_slice(&lba.to_le_bytes());
        seg[8..12].copy_from_slice(&nsect.to_le_bytes());
        // The header's sector is reserved for this type (0).
        let r = self.request(VIRTIO_BLK_T_DISCARD, 0, seg.as_mut_ptr(), DISCARD_SEG, false, 0);
        if r.is_err() && self.no_discard.load(Ordering::Acquire) { return Err(BlkErr::Unsupported); }
        r
    }
    // virtio-blk has no FUA: the default write + flush emulation applies.
    fn removable(&self) -> bool { false }
    fn name_class(&self) -> &'static str { "vd" }
}

// ── Probe ─────────────────────────────────────────────────────────────────────

/// Probe every virtio-blk PCI function, in PCI scan order (modern IDs first,
/// then transitional — the order the old fixed table used, so QEMU's
/// vda/vdb/vdc keep their indices). Each device is leaked: disks are never
/// unplugged, and the registry holds `&'static` references.
pub fn probe_all() -> alloc::vec::Vec<&'static VirtioDisk> {
    // Pass 1: reset all devices before any queue setup.  This ensures that
    // when QEMU's blk_drain() runs for each reset it finds no pending I/O and
    // returns immediately, avoiding the aio_poll() re-entrancy deadlock that
    // occurs when device_status=0 is written after other queues are enabled.
    for device_id in [VIRTIO_PCI_DEVICE_BLK_MODERN, VIRTIO_PCI_DEVICE_BLK_LEGACY] {
        for pci in find_all_devices(VIRTIO_PCI_VENDOR, device_id) {
            unsafe { pre_reset_device(&pci); }
        }
    }

    // Pass 2: full initialization (reset already done).
    let mut out = alloc::vec::Vec::new();
    for device_id in [VIRTIO_PCI_DEVICE_BLK_MODERN, VIRTIO_PCI_DEVICE_BLK_LEGACY] {
        for pci in find_all_devices(VIRTIO_PCI_VENDOR, device_id) {
            if out.len() >= MAX_BLK_DEVICES {
                crate::kenv::pci::serial_debug("[VIRTIO-BLK] device limit reached (");
                crate::kenv::pci::serial_debug_dec(MAX_BLK_DEVICES as u64);
                crate::kenv::pci::serial_debug("); skipping a virtio-blk PCI function\n");
                continue;
            }
            if let Some((mut hw, queue)) = unsafe { VirtioBlkDevice::new(pci, true) } {
                let Some(lanes) = alloc_lanes(queue.size) else { continue };
                // The kernel command line is not handed over yet at probe time,
                // so `virtio_blk.irq=0` is checked per wait (`irq_knob_on`).
                unsafe { hw.arm_irq(); }
                let disk: &'static VirtioDisk = alloc::boxed::Box::leak(alloc::boxed::Box::new(VirtioDisk {
                    capacity_sectors: hw.capacity_sectors,
                    used: queue.used,
                    last_used: AtomicU16::new(queue.last_used_idx),
                    ring: sched::ksync::KSpinLock::new(queue),
                    hw, lanes,
                    dead: AtomicBool::new(false),
                    no_discard: AtomicBool::new(false),
                    flush_started: AtomicU64::new(0),
                    flush_done: AtomicU64::new(0),
                    asleep: spin::Mutex::new(None),
                }));
                out.push(disk);
            }
        }
    }
    if !out.is_empty() {
        *DISKS.lock() = out.clone();
        pm::register_sleep(&SLEEP);
    }
    out
}

// ── Sleep ─────────────────────────────────────────────────────────────────────
//
// The block layer's gate is closed around both hooks, so the lanes are idle. A request that got past the gate all the
// same is ended with an error (its status byte still holds the sentinel): the reset device has forgotten it.

static DISKS: spin::Mutex<alloc::vec::Vec<&'static VirtioDisk>> = spin::Mutex::new(alloc::vec::Vec::new());
static SLEEP: pm::SleepOps = pm::SleepOps { name: "virtio-blk", phase: pm::pm_phase::BLOCK, suspend, resume };

fn suspend() -> Result<&'static str, &'static str> {
    for d in DISKS.lock().iter() {
        let mut a = d.asleep.lock();
        if a.is_none() { *a = Some(unsafe { VirtioState::save(d.hw.common_cfg as usize) }); }
    }
    Ok("quiet")
}

impl VirtioDisk {
    /// Program the reset device as before the sleep, with empty rings.
    fn set_up_again(&self, s: &VirtioState) -> bool {
        let cfg = self.hw.common_cfg as usize;
        let mut q = self.ring.lock();
        unsafe {
            if !s.restore(cfg) { return false; }
            virtio_state::ring_restart(q.avail as *mut u8, q.used as *mut u8, 0);
            q.last_used_idx = 0;
            self.last_used.store(0, Ordering::Release);
            for l in &self.lanes { l.done.store(true, Ordering::Release); }
            virtio_state::start(cfg);
        }
        true
    }
}

fn resume() -> Result<&'static str, &'static str> {
    let disks = DISKS.lock();
    let lost: alloc::vec::Vec<&'static VirtioDisk> =
        disks.iter().filter(|d| unsafe { virtio_state::lost(d.hw.common_cfg as usize) }).copied().collect();
    // All of them are reset before one is set up, as in `probe_all`.
    let mut bad = false;
    for d in &lost { bad |= unsafe { !virtio_state::reset(d.hw.common_cfg as usize) }; }
    for d in disks.iter() {
        let Some(s) = d.asleep.lock().take() else { continue };
        if !lost.iter().any(|l| core::ptr::eq(*l, *d)) { continue; }
        if !d.set_up_again(&s) {
            // Its requests fail at once instead of waiting for ever.
            d.dead.store(true, Ordering::Release);
            for l in &d.lanes { l.done.store(true, Ordering::Release); }
            bad = true;
        }
    }
    if SLEEPING.load(Ordering::SeqCst) != 0 { SLEEPERS.notify(); }
    if bad { Err("a disk does not take its setup back; it is out of use") }
    else if !lost.is_empty() { Ok("set up again after a reset") } else { Ok("state kept") }
}
