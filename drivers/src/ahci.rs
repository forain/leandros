//! AHCI 1.x SATA host driver (PCI class 01:06:01): HBA reset, port start, device detection and
//! IDENTIFY, 48-bit LBA DMA read/write (NCQ where the HBA and the disk have it), FLUSH CACHE, TRIM,
//! error recovery by port reset, and orderly stop on power-off, sleep and kexec. Every ATA disk
//! is registered with the block registry in the `sd` class (`sda`, `sdb`, ... in port order, as USB
//! storage is); an ATAPI drive with a medium is `sr<N>`, read-only, with the partitions of the disc's GPT.
//!
//! # Bring-up
//!
//! 1. Memory decode and bus master on, INTx off until a handler exists. ABAR (BAR5) mapped; the
//!    ports the HBA names (PI) are cut to those whose registers lie inside the BAR.
//! 2. GHC.AE, BIOS/OS handoff (BOHC) when CAP2.BOH, HBA reset (GHC.HR, at most 1 s), GHC.AE again and
//!    the firmware's CAP / PI written back (they are write-once after a reset).
//! 3. Every port: command engine and FIS receive off, one page for the command list, the received
//!    FIS and the command tables, spin-up (SUD, POD), FIS receive on. Ports with no device after
//!    300 ms (all ports wait together) are switched off again. A device is waited for until BSY and
//!    DRQ are clear (`ahci.ready_ms`, default 10 s), then the engine starts.
//! 4. IDENTIFY DEVICE (or IDENTIFY PACKET DEVICE). What the device reports is checked before it is
//!    used: LBA48 and DMA are required, the logical sector must be 512 or 4096 bytes, a capacity of 0
//!    or a queue depth below the driver's needs turns the disk or NCQ off.
//! 5. One MSI vector per HBA, else the INTx line where its routing is known (QEMU `virt`), else
//!    polling. The handler takes no lock and allocates nothing: it moves the ports' interrupt status
//!    into an atomic word, acknowledges it and wakes the waiters.
//!
//! # I/O
//!
//! A port has four lanes (as virtio-blk): one for callers that cannot sleep, one each for reads and
//! writes, one for everything else (flush, TRIM, IDENTIFY, standby). A lane is a command slot with
//! its command table and its own bounce buffer (128 KiB, one PRD entry) behind a sleeping FIFO lock;
//! larger requests are split. With NCQ the read, write and atomic lanes run READ / WRITE FPDMA
//! QUEUED side by side (tag = slot); commands that are not queued (all of them without NCQ) are
//! issued only when the port has nothing outstanding, and a waiting non-queued command keeps new
//! queued ones back. Any waiter collects the completions of all lanes, so a caller that cannot
//! sleep never depends on a sleeping task to run.
//!
//! Waiting: a short spin, then a caller that may sleep parks on the port's wait queue (woken by the
//! interrupt, re-checked every few ms, so a lost interrupt costs one slice); others spin with
//! interrupt windows.
//!
//! # Errors
//!
//! A task-file or interface error (PxIS.TFES / IFS / HBDS / HBFS), a lost link or a command without
//! completion after `ahci.io_timeout` seconds (default 30) makes one waiter recover the port while the
//! others wait: engine off; COMRESET unless a single non-queued command failed and the device is idle
//! again; error state cleared; engine on. Every command that was outstanding is given back to its owner,
//! which runs it again alone and not queued, so a failing command fails by itself; after `MAX_TRIES`
//! attempts the request ends with EIO. A port whose reset fails is dead: its requests fail at once.
//!
//! After a COMRESET, and after a sleep, a disk must still be the one of the probe (serial number
//! and model in a fresh IDENTIFY); another one makes the port dead, so nothing is written to it. A link
//! that dropped while the port was idle is seen at the next command and takes the same way.
//!
//! A flush that the drive itself failed is run again (the drive goes on after the bad sector) but always
//! ends with EIO, for every caller that waited for it: the data of the bad sector is lost.
//!
//! # Panic path
//!
//! `try_write_sectors` waits for no lock, wakes nobody and allocates nothing. The other CPUs stand still
//! then: it collects their commands itself, for a bounded time, and gives the port up for good after that.
//!
//! # Not done
//!
//! Hot plug (a pulled disk fails its requests, but stays in the registry; a new one is not seen), port
//! multipliers, FIS-based switching, link power management (ICC stays active),
//! devices without LBA48, native FUA (FUA is write + flush), zero-copy transfers, use of
//! a new medium in an ATAPI drive: a drive without a medium at probe time is reported and not registered, and
//! once the medium was taken out or changed every read fails until the next boot.

use alloc::boxed::Box;
use alloc::string::String;
use alloc::vec::Vec;
use core::fmt::Write as _;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};

use crate::blkdev::{self, BlkErr, BlockDevice};
use crate::blockdev::DiscardLimits;
use crate::kenv::irq::{self, IrqReturn};
use crate::kenv::pci::{serial_debug, PciDevice, PciFunction};
use crate::kenv::sched::iolock::IoMutex;
use crate::kenv::sched::ksync::KSpinLock;
use crate::kenv::{mm, pm, sched, IrqWait};

// ── Registers ────────────────────────────────────────────────────────────────

const HBA_CAP: usize = 0x00;
const HBA_GHC: usize = 0x04;
const HBA_IS: usize = 0x08;
const HBA_PI: usize = 0x0C;
const HBA_VS: usize = 0x10;
const HBA_CAP2: usize = 0x24;
const HBA_BOHC: usize = 0x28;

const GHC_HR: u32 = 1 << 0;
const GHC_IE: u32 = 1 << 1;
const GHC_AE: u32 = 1 << 31;

const CAP_SSS: u32 = 1 << 27;
const CAP_SNCQ: u32 = 1 << 30;
const CAP_S64A: u32 = 1 << 31;
const CAP_SPM: u32 = 1 << 17;

const PORT_BASE: usize = 0x100;
const PORT_SIZE: usize = 0x80;
const PX_CLB: usize = 0x00;
const PX_CLBU: usize = 0x04;
const PX_FB: usize = 0x08;
const PX_FBU: usize = 0x0C;
const PX_IS: usize = 0x10;
const PX_IE: usize = 0x14;
const PX_CMD: usize = 0x18;
const PX_TFD: usize = 0x20;
const PX_SIG: usize = 0x24;
const PX_SSTS: usize = 0x28;
const PX_SCTL: usize = 0x2C;
const PX_SERR: usize = 0x30;
const PX_SACT: usize = 0x34;
const PX_CI: usize = 0x38;

const CMD_ST: u32 = 1 << 0;
const CMD_SUD: u32 = 1 << 1;
const CMD_POD: u32 = 1 << 2;
const CMD_FRE: u32 = 1 << 4;
const CMD_FR: u32 = 1 << 14;
const CMD_CR: u32 = 1 << 15;
const CMD_ATAPI: u32 = 1 << 24;
const CMD_ICC_MASK: u32 = 0xF << 28;
const CMD_ICC_ACTIVE: u32 = 1 << 28;

const IS_DHRS: u32 = 1 << 0;
const IS_PSS: u32 = 1 << 1;
const IS_DSS: u32 = 1 << 2;
const IS_SDBS: u32 = 1 << 3;
/// Link changes (they mirror PxSERR.DIAG.X and .N and go away with those).
const IS_PCS: u32 = 1 << 6;
const IS_PRCS: u32 = 1 << 22;
const IS_IFS: u32 = 1 << 27;
const IS_HBDS: u32 = 1 << 28;
const IS_HBFS: u32 = 1 << 29;
const IS_TFES: u32 = 1 << 30;
/// The causes that stop the port: its commands in flight are lost.
const IS_ERRORS: u32 = IS_TFES | IS_HBFS | IS_HBDS | IS_IFS;
const IE_WANTED: u32 = IS_DHRS | IS_PSS | IS_DSS | IS_SDBS | IS_ERRORS;

/// PxSERR: PhyRdy changed (N), COMINIT received (X).
const SERR_LINK: u32 = 1 << 16 | 1 << 26;
/// PxSCTL.DET, and IPM = 3: the device may not put the link into partial or slumber.
const SCTL_DET: u32 = 0xF;
const SCTL_IPM: u32 = 0xF << 8;
const SCTL_NO_PM: u32 = 3 << 8;

const TFD_DRQ: u32 = 1 << 3;
const TFD_BSY: u32 = 1 << 7;

const SIG_ATA: u32 = 0x0000_0101;
const SIG_ATAPI: u32 = 0xEB14_0101;
const SIG_SEMB: u32 = 0xC33C_0101;
const SIG_PM: u32 = 0x9669_0101;

// ── ATA commands (the complete list this driver sends) ───────────────────────

const ATA_READ_DMA_EXT: u8 = 0x25;
const ATA_WRITE_DMA_EXT: u8 = 0x35;
const ATA_READ_FPDMA: u8 = 0x60;
const ATA_WRITE_FPDMA: u8 = 0x61;
const ATA_FLUSH: u8 = 0xE7;
const ATA_FLUSH_EXT: u8 = 0xEA;
const ATA_IDENTIFY: u8 = 0xEC;
const ATA_IDENTIFY_PACKET: u8 = 0xA1;
const ATA_PACKET: u8 = 0xA0;
const ATA_DSM: u8 = 0x06;
const ATA_STANDBY_IMMEDIATE: u8 = 0xE0;
/// Device register of a command that carries an LBA.
const DEV_LBA: u8 = 0x40;

// ── Sizes and limits ─────────────────────────────────────────────────────────

const MAX_HBAS: usize = 4;
const MAX_PORTS: usize = 32;

const LANE_ATOMIC: usize = 0;
const LANE_READ: usize = 1;
const LANE_WRITE: usize = 2;
const LANE_MISC: usize = 3;
const LANES: usize = 4;
const LANE_NAMES: [&str; LANES] = ["AHCI_ATOMIC", "AHCI_RD", "AHCI_WR", "AHCI_MISC"];

/// Largest single command in bytes: the size of a lane's bounce buffer.
const MAX_IO_BYTES: usize = 128 * 1024;
const BUF_ORDER: usize = 5;
/// The port page: command list (32 headers), received FIS, one command table per lane, and the
/// 512-byte buffer of the misc lane. The recovery's own IDENTIFY has a table and a buffer in the gaps.
const FIS_OFF: usize = 0x400;
const ID_TBL_OFF: usize = 0x500;
const TBL_OFF: usize = 0x800;
const TBL_SIZE: usize = 0x100;
const MISC_BUF_OFF: usize = 0xC00;
const MISC_BUF_BYTES: usize = 512;
const ID_BUF_OFF: usize = 0xE00;

const IO_TIMEOUT_NS: u64 = 30_000_000_000;
/// A command gets this many attempts (each failure is a port recovery in between).
const MAX_TRIES: u32 = 3;
/// Panic path: time for one command, its attempts, and for the other CPUs' commands to drain.
const PANIC_TIMEOUT_NS: u64 = 5_000_000_000;
const PANIC_TRIES: u32 = 2;
const PANIC_DRAIN_NS: u64 = 2_000_000_000;
/// IDENTIFY after a reset.
const IDENT_MS: u64 = 5000;
/// How long a lost link or a stopping engine is waited for.
const ENGINE_MS: u64 = 500;
const LINK_MS: u64 = 1500;
/// Ports with no device signal after this long are empty.
const DETECT_MS: u64 = 300;
/// Spin this long before a waiter that may sleep does.
const SPIN_IRQ_NS: u64 = 100_000;
const SPIN_POLL_NS: u64 = 500_000;
/// Longest a sleeping waiter goes without looking at the port itself.
const SLICE_IRQ_MS: u64 = 5;
const SLICE_POLL_MS: u64 = 1;

// ── Command line ─────────────────────────────────────────────────────────────

static DISABLED: AtomicBool = AtomicBool::new(false);
static NCQ_OK: AtomicBool = AtomicBool::new(true);
static IRQ_OK: AtomicBool = AtomicBool::new(true);
static TRIM_OK: AtomicBool = AtomicBool::new(true);
static READ_ONLY: AtomicBool = AtomicBool::new(false);
static IO_TIMEOUT_S: AtomicU64 = AtomicU64::new(0);
static READY_MS: AtomicU64 = AtomicU64::new(10_000);
/// Test knob `ahci.testerr=N`: the first attempt of every N-th read or write names a sector far
/// past the end of the disk, so the device answers with an error and the recovery runs.
static TEST_ERR: AtomicU64 = AtomicU64::new(0);
static RW_SEQ: AtomicU64 = AtomicU64::new(0);

/// Disks that reached the block registry (the module's init fails when there is none).
pub static DISKS_REGISTERED: AtomicUsize = AtomicUsize::new(0);
static ATAPI_SEQ: AtomicU32 = AtomicU32::new(0);

fn parse_cmdline(cmdline: &str) {
    for tok in cmdline.split_ascii_whitespace() {
        match tok {
            "ahci.disable=1" | "ahci=off" => DISABLED.store(true, Ordering::Relaxed),
            "ahci.ncq=0" => NCQ_OK.store(false, Ordering::Relaxed),
            "ahci.irq=0" => IRQ_OK.store(false, Ordering::Relaxed),
            "ahci.trim=0" => TRIM_OK.store(false, Ordering::Relaxed),
            "ahci.ro=1" => READ_ONLY.store(true, Ordering::Relaxed),
            t if t.starts_with("ahci.io_timeout=") => {
                if let Ok(v) = t[16..].parse::<u64>() { IO_TIMEOUT_S.store(v.min(3600), Ordering::Relaxed); }
            }
            t if t.starts_with("ahci.ready_ms=") => {
                if let Ok(v) = t[14..].parse::<u64>() { READY_MS.store(v.clamp(100, 120_000), Ordering::Relaxed); }
            }
            t if t.starts_with("ahci.testerr=") => {
                if let Ok(v) = t[13..].parse::<u64>() { TEST_ERR.store(v, Ordering::Relaxed); }
            }
            _ => {}
        }
    }
}

fn io_timeout_ns() -> u64 {
    match IO_TIMEOUT_S.load(Ordering::Relaxed) { 0 => IO_TIMEOUT_NS, s => s * 1_000_000_000 }
}

// ── Logging ──────────────────────────────────────────────────────────────────

macro_rules! alog {
    ($($arg:tt)*) => {{
        let mut s = String::new();
        let _ = write!(s, "[AHCI] ");
        let _ = write!(s, $($arg)*);
        s.push('\n');
        serial_debug(&s);
    }};
}

fn now() -> u64 { sched::monotonic_ns() }
fn ms_since(t0: u64) -> u64 { now().saturating_sub(t0) / 1_000_000 }

// ── Barriers ─────────────────────────────────────────────────────────────────

/// The command structures and the data are in memory before the register write that starts the DMA. On
/// aarch64 `fence(SeqCst)` is only a `dmb ish`, which does not order them for a device (as in nvme.rs).
#[inline(always)]
fn wmb() {
    #[cfg(target_arch = "aarch64")]
    unsafe { core::arch::asm!("dsb st", options(nostack, preserves_flags)); }
    core::sync::atomic::fence(Ordering::SeqCst);
}

/// The register read that shows a completion comes before the reads of the data.
#[inline(always)]
fn rmb() {
    #[cfg(target_arch = "aarch64")]
    unsafe { core::arch::asm!("dsb ld", options(nostack, preserves_flags)); }
    core::sync::atomic::fence(Ordering::SeqCst);
}

// ── MMIO ─────────────────────────────────────────────────────────────────────
//
// Explicit single-register `ldr`/`str` on aarch64, as in nvme.rs: a `read_volatile` may compile to
// a writeback form whose data abort carries no syndrome, which QEMU's HVF backend cannot emulate.

#[inline(always)]
fn rd(a: usize) -> u32 {
    #[cfg(target_arch = "aarch64")]
    unsafe { let v: u32; core::arch::asm!("ldr {v:w}, [{a}]", a = in(reg) a, v = out(reg) v, options(nostack, readonly)); v }
    #[cfg(not(target_arch = "aarch64"))]
    unsafe { core::ptr::read_volatile(a as *const u32) }
}

#[inline(always)]
fn wr(a: usize, v: u32) {
    #[cfg(target_arch = "aarch64")]
    unsafe { core::arch::asm!("str {v:w}, [{a}]", a = in(reg) a, v = in(reg) v, options(nostack)); }
    #[cfg(not(target_arch = "aarch64"))]
    unsafe { core::ptr::write_volatile(a as *mut u32, v) }
}

// ── Waiting ──────────────────────────────────────────────────────────────────

/// How the caller of a command may wait.
#[derive(Clone, Copy)]
struct Ctx {
    /// It may give its CPU away.
    sleepable: bool,
    /// Panic path: fail instead of waiting for a lock.
    nowait: bool,
}

impl Ctx {
    fn here(nowait: bool) -> Ctx {
        Ctx { sleepable: !nowait && sched::current_pid() != 0 && sched::irqctx::can_sleep(), nowait }
    }
    /// Paths that neither sleep nor open an interrupt window whatever the caller is (power-off, kexec).
    const SPIN: Ctx = Ctx { sleepable: false, nowait: true };
}

/// One step of a bounded busy-wait: with IRQs masked in a task, open an interrupt window so the
/// tick still runs (preemption off, so it cannot switch tasks under a lock the caller holds).
fn irq_window_if_masked() {
    if sched::irqs_masked() && sched::current_pid() != 0 {
        sched::preempt_disable();
        sched::irq_window();
        sched::preempt_enable_no_resched();
    }
}

/// Wait until `cond` holds, at most `ms`. True: it holds.
fn wait_for(cx: Ctx, ms: u64, cond: impl Fn() -> bool) -> bool {
    let t0 = now();
    let mut spins = 0u32;
    loop {
        if cond() { return true; }
        if now().saturating_sub(t0) > ms * 1_000_000 { return cond(); }
        if cx.sleepable {
            crate::kenv::sleep_until(now() + 1_000_000);
        } else {
            spins = spins.wrapping_add(1);
            if spins % 256 == 0 && !cx.nowait { irq_window_if_masked(); }
            core::hint::spin_loop();
        }
    }
}

fn delay_ms(cx: Ctx, ms: u64) { let _ = wait_for(cx, ms, || false); }

/// Preemption off for the lifetime of the value; reschedules on drop.
struct PreemptOff;
impl PreemptOff {
    fn new() -> Self { sched::preempt_disable(); PreemptOff }
}
impl Drop for PreemptOff {
    fn drop(&mut self) { sched::preempt_enable(); }
}

// ── HBA and port state ───────────────────────────────────────────────────────

struct Hba {
    index: usize,
    func: PciFunction,
    regs: usize,
    cap: u32,
    /// What the firmware had set before the first reset; written back after a sleep.
    fw: FwRegs,
    /// Implemented ports whose registers lie inside the BAR.
    pi: u32,
    /// `Port` of each port number with a device (0 = none); read by the interrupt handler.
    ports: [AtomicUsize; MAX_PORTS],
    irqs: AtomicU64,
    irq_mode: spin::Mutex<&'static str>,
    irq_handle: spin::Mutex<Option<irq::IrqHandle>>,
    /// An interrupt handler is installed and GHC.IE is set.
    irq_on: AtomicBool,
}

unsafe impl Send for Hba {}
unsafe impl Sync for Hba {}

/// The HBAs the interrupt handler may look at, by its `ctx`.
static IRQ_TAB: [AtomicUsize; MAX_HBAS] = [const { AtomicUsize::new(0) }; MAX_HBAS];
static HBAS: spin::Mutex<Vec<&'static Hba>> = spin::Mutex::new(Vec::new());
static DISKS: spin::Mutex<Vec<&'static Disk>> = spin::Mutex::new(Vec::new());

const L_IDLE: u32 = 0;
/// Issued to the HBA.
const L_OUT: u32 = 1;
const L_DONE: u32 = 2;
/// Thrown away by a port recovery; its owner runs it again.
const L_ABORTED: u32 = 3;
/// As `L_ABORTED`, and it was this command that the device failed.
const L_FAILED: u32 = 4;

/// DMA memory of one lane, owned by the holder of its lock.
struct LaneMem {
    buf_phys: usize,
    cap: usize,
}

struct Lane {
    mem: IoMutex<LaneMem>,
    state: AtomicU32,
    /// The device itself failed an attempt of the lane's last command (for the lane's holder).
    dev_err: AtomicBool,
    /// Where the lane's holder sleeps (one waiter each: the module build's wait queue serves one).
    wait: IrqWait,
}

/// What is outstanding on a port; behind `Port::st`, held for a few instructions.
struct PortSt {
    /// Lanes issued and not yet collected (bit = lane = command slot).
    out: u32,
    /// They are queued commands (others may join).
    out_ncq: bool,
    /// Non-queued commands waiting for the port to drain.
    excl_want: u32,
    /// A recovery runs: nothing is issued or collected.
    resetting: bool,
}

struct Port {
    hba: &'static Hba,
    num: usize,
    regs: usize,
    /// The port page (command list, received FIS, command tables).
    page_phys: usize,
    /// `LANES` of them, or one that everybody shares when memory was short.
    lanes: Vec<Lane>,
    st: KSpinLock<PortSt>,
    /// PxIS as collected by the interrupt handler and the waiters since the port was last idle.
    is_acc: AtomicU32,
    /// An error cause was seen with commands outstanding: a waiter must recover the port.
    err: AtomicBool,
    dead: AtomicBool,
    /// Fingerprint of the disk's IDENTIFY; 0 while unknown and for ATAPI drives.
    ident: AtomicU64,
    /// Engine stopped for a sleep, the power-off or an unload: requests wait (sleep) or fail.
    stopped: AtomicBool,
    resets: AtomicU64,
    cmds: AtomicU64,
    errors: AtomicU64,
}

unsafe impl Send for Port {}
unsafe impl Sync for Port {}

/// One ATA or ATAPI command.
#[derive(Clone, Copy)]
struct Cmd {
    cmd: u8,
    feat: u16,
    lba: u64,
    count: u16,
    dev: u8,
    /// Data goes to the device.
    write: bool,
    /// Bytes of data in the lane's buffer (0: none).
    len: usize,
    /// Run as READ / WRITE FPDMA QUEUED on the first attempt (`cmd` is the non-queued form).
    ncq: bool,
    cdb: Option<[u8; 12]>,
    timeout_ns: u64,
    tries: u32,
    /// `ahci.testerr`: the first attempt goes past the end of the disk.
    bad_first: bool,
    /// Do not log a device error (probing commands that may fail).
    quiet: bool,
}

impl Cmd {
    fn new(cmd: u8) -> Cmd {
        Cmd { cmd, feat: 0, lba: 0, count: 0, dev: 0, write: false, len: 0, ncq: false, cdb: None,
              timeout_ns: io_timeout_ns(), tries: MAX_TRIES, bad_first: false, quiet: false }
    }
}

enum Issue { Done, Wait, Fail }
enum Outcome { Done, Aborted, Failed }
#[derive(Clone, Copy, PartialEq)]
enum Why { Error, Late, Link }

impl Port {
    fn r(&self, off: usize) -> u32 { rd(self.regs + off) }
    fn w(&self, off: usize, v: u32) { wr(self.regs + off, v) }

    fn irq_on(&self) -> bool { self.hba.irq_on.load(Ordering::Relaxed) }

    /// Wake every lane's waiter. Any context.
    fn notify_all(&self) { for l in self.lanes.iter() { l.wait.notify(); } }

    /// Write the command table of lane `li`, whose holder is the only writer. Returns the first word of
    /// the command header, which `try_issue` writes.
    fn fill(&self, li: usize, mem: &LaneMem, c: &Cmd, ncq: bool, lba: u64) -> u32 {
        let page = mm::phys_to_virt(self.page_phys);
        let tbl = page + TBL_OFF + li * TBL_SIZE;
        let mut fis = [0u8; 20];
        fis[0] = 0x27; // host to device
        fis[1] = 0x80; // command
        if ncq {
            fis[2] = if c.write { ATA_WRITE_FPDMA } else { ATA_READ_FPDMA };
            fis[3] = c.count as u8;
            fis[11] = (c.count >> 8) as u8;
            fis[12] = (li as u8) << 3;
            fis[7] = DEV_LBA;
        } else {
            fis[2] = c.cmd;
            fis[3] = c.feat as u8;
            fis[11] = (c.feat >> 8) as u8;
            fis[12] = c.count as u8;
            fis[13] = (c.count >> 8) as u8;
            fis[7] = c.dev;
        }
        fis[4] = lba as u8;
        fis[5] = (lba >> 8) as u8;
        fis[6] = (lba >> 16) as u8;
        fis[8] = (lba >> 24) as u8;
        fis[9] = (lba >> 32) as u8;
        fis[10] = (lba >> 40) as u8;
        unsafe {
            core::ptr::write_bytes(tbl as *mut u8, 0, TBL_SIZE);
            core::ptr::copy_nonoverlapping(fis.as_ptr(), tbl as *mut u8, fis.len());
            if let Some(cdb) = &c.cdb { core::ptr::copy_nonoverlapping(cdb.as_ptr(), (tbl + 0x40) as *mut u8, cdb.len()); }
            let prdtl = if c.len != 0 {
                let prd = (tbl + 0x80) as *mut u32;
                prd.write_volatile(mem.buf_phys as u32);
                prd.add(1).write_volatile((mem.buf_phys as u64 >> 32) as u32);
                prd.add(2).write_volatile(0);
                prd.add(3).write_volatile(c.len as u32 - 1);
                1u32
            } else { 0 };
            let mut dw0 = 5 | prdtl << 16; // CFL: 5 dwords
            if c.write { dw0 |= 1 << 6; }
            if c.cdb.is_some() { dw0 |= 1 << 5; }
            dw0
        }
    }

    /// Move PxIS into `is_acc` and acknowledge it. Any context; the interrupt handler does the same.
    fn collect_is(&self) -> u32 {
        let is = self.r(PX_IS);
        if is != 0 && is != u32::MAX {
            self.is_acc.fetch_or(is, Ordering::SeqCst);
            self.w(PX_IS, is);
        }
        self.is_acc.load(Ordering::SeqCst)
    }

    /// File every finished command with its lane. Skipped while another waiter is at it.
    fn reap(&self, cx: Ctx) {
        let Some(mut st) = self.st.try_lock() else { return };
        // A stopped engine has cleared PxCI: nothing may be read from it then.
        if st.out == 0 || st.resetting || self.stopped.load(Ordering::Acquire) || self.dead.load(Ordering::Acquire) { return; }
        // The issue registers first, the causes after: a command that ended with an error is then
        // never taken for one that ended well.
        let busy = self.r(PX_CI) | self.r(PX_SACT);
        let acc = self.collect_is();
        if acc & IS_ERRORS != 0 || busy == u32::MAX {
            self.err.store(true, Ordering::SeqCst);
            return;
        }
        let done = st.out & !busy;
        if done == 0 { return; }
        rmb();
        for (i, l) in self.lanes.iter().enumerate() {
            if done & (1 << i) != 0 { l.state.store(L_DONE, Ordering::Release); }
        }
        st.out &= !done;
        drop(st);
        if !cx.nowait { self.notify_all(); } // the panic path polls, and a wake-up takes locks
    }

    /// Hand lane `li`'s prepared command to the HBA if the port can take it now.
    fn try_issue(&self, li: usize, dw0: u32, ncq: bool, want: &mut bool, cx: Ctx) -> Issue {
        let mut st = if cx.nowait {
            match self.st.try_lock() { Some(s) => s, None => return Issue::Wait }
        } else { self.st.lock() };
        if self.dead.load(Ordering::Acquire) {
            if *want { st.excl_want -= 1; *want = false; }
            return Issue::Fail;
        }
        let free = !st.resetting && !self.err.load(Ordering::SeqCst) && !self.stopped.load(Ordering::Acquire)
            && if ncq { (st.out == 0 || st.out_ncq) && st.excl_want == 0 } else { st.out == 0 };
        if !free {
            if !ncq && !*want && !cx.nowait { st.excl_want += 1; *want = true; }
            return Issue::Wait;
        }
        if *want { st.excl_want -= 1; *want = false; }
        if st.out == 0 {
            // Causes left over from an idle port say nothing about this command.
            let is = self.r(PX_IS);
            if is != 0 { self.w(PX_IS, is); }
            let is = is | self.is_acc.swap(0, Ordering::SeqCst);
            st.out_ncq = ncq;
            if is != u32::MAX && is & (IS_PCS | IS_PRCS) != 0 {
                // The link dropped while nobody looked: the disk may be another one. The command is not
                // sent; its owner recovers the port, which checks the disk.
                self.is_acc.store(is, Ordering::SeqCst);
                self.lanes[li].state.store(L_OUT, Ordering::Release);
                st.out |= 1 << li;
                self.err.store(true, Ordering::SeqCst);
                return Issue::Done;
            }
        }
        let bit = 1u32 << li;
        st.out |= bit;
        self.lanes[li].state.store(L_OUT, Ordering::Release);
        // The command header only now, under the lock: a recovery uses the one of slot 0 for its own
        // IDENTIFY, also while the owner of lane 0 waits here with its command prepared.
        let tbl = (self.page_phys + TBL_OFF + li * TBL_SIZE) as u64;
        let h = (mm::phys_to_virt(self.page_phys) + li * 32) as *mut u32;
        for (i, v) in [dw0, 0, tbl as u32, (tbl >> 32) as u32, 0, 0, 0, 0].into_iter().enumerate() {
            unsafe { h.add(i).write_volatile(v); }
        }
        wmb();
        if ncq { self.w(PX_SACT, bit); }
        self.w(PX_CI, bit);
        Issue::Done
    }

    /// One step of a waiter: spin for a short while, then sleep on the port (if the caller may) or
    /// keep spinning with interrupt windows. True: some time went by, a look at the link is due.
    fn pause(&self, li: usize, cx: Ctx, t0: u64, seen: &mut u64, spins: &mut u32) -> bool {
        let irq = self.irq_on();
        if cx.sleepable && now().saturating_sub(t0) > if irq { SPIN_IRQ_NS } else { SPIN_POLL_NS } {
            self.lanes[li].wait.wait(seen, if irq { SLICE_IRQ_MS } else { SLICE_POLL_MS });
            return true;
        }
        *spins = spins.wrapping_add(1);
        if *spins % 256 == 0 && !cx.nowait { irq_window_if_masked(); }
        core::hint::spin_loop();
        *spins % 1024 == 0
    }

    /// Wait for lane `li`'s command, recovering the port when it fails or does not answer.
    fn wait_done(&self, li: usize, c: &Cmd, cx: Ctx) -> Outcome {
        let lane = &self.lanes[li];
        let t0 = now();
        let (mut spins, mut look) = (0u32, false);
        loop {
            // Sampled before the look at the port: a completion after it ends the sleep at once.
            let mut seen = lane.wait.seen();
            self.reap(cx);
            match lane.state.load(Ordering::Acquire) {
                L_DONE => return Outcome::Done,
                L_ABORTED => return Outcome::Aborted,
                L_FAILED => return Outcome::Failed,
                _ => {}
            }
            let waited = now().saturating_sub(t0);
            let why = if self.err.load(Ordering::SeqCst) { Some(Why::Error) }
                else if waited > c.timeout_ns { Some(Why::Late) }
                else if look && !self.link_up() { Some(Why::Link) }
                else { None };
            if let Some(why) = why {
                if self.recover(why, c.quiet, cx) { continue; }
                if cx.nowait && waited > c.timeout_ns + PANIC_DRAIN_NS {
                    // Panic path: a CPU that stands still holds the port or was recovering it.
                    self.dead.store(true, Ordering::Release);
                    return Outcome::Aborted;
                }
            }
            look = self.pause(li, cx, t0, &mut seen, &mut spins);
        }
    }

    /// Run one command on lane `li`, whose lock the caller holds (`mem`), with the data of a write
    /// already in the lane's buffer.
    fn run(&self, li: usize, mem: &LaneMem, c: &Cmd, cx: Ctx) -> Result<(), BlkErr> {
        if c.len > mem.cap || (c.len != 0 && c.len % 2 != 0) { return Err(BlkErr::BadBuffer); }
        let mut tries = 0u32;
        let mut forced = false;
        self.lanes[li].dev_err.store(false, Ordering::Relaxed);
        loop {
            if self.dead.load(Ordering::Acquire) { return Err(BlkErr::Io); }
            // A command that was thrown away runs alone the next time: if it fails again, it is the one.
            let ncq = c.ncq && tries == 0;
            let lba = if c.bad_first && tries == 0 { c.lba | 1 << 46 } else { c.lba };
            let dw0 = self.fill(li, mem, c, ncq, lba);
            let mut t0 = now();
            let (mut want, mut spins) = (false, 0u32);
            loop {
                let mut seen = self.lanes[li].wait.seen();
                self.reap(cx);
                match self.try_issue(li, dw0, ncq, &mut want, cx) {
                    Issue::Done => break,
                    Issue::Fail => return Err(BlkErr::Io),
                    Issue::Wait => {}
                }
                if cx.nowait {
                    // Panic path: the owners of the commands in flight stand still. Collect them here for a
                    // while, then reset the port once.
                    let late = now().saturating_sub(t0) > PANIC_DRAIN_NS;
                    if self.stopped.load(Ordering::Acquire) || (late && forced) {
                        self.dead.store(true, Ordering::Release);
                        return Err(BlkErr::Io);
                    }
                    if late { forced = true; }
                    if late || self.err.load(Ordering::SeqCst) {
                        // (The clock starts again once only when nothing came of it.)
                        if self.recover(if late { Why::Late } else { Why::Error }, true, cx) || late { t0 = now(); }
                    }
                    let _ = self.pause(li, cx, t0, &mut seen, &mut spins);
                    continue;
                }
                // Somebody else's command holds the port; it is recovered by its own waiter. A port that
                // sleeps takes requests again when it wakes.
                if !self.stopped.load(Ordering::Acquire) && now().saturating_sub(t0) > c.timeout_ns.saturating_mul(4) {
                    if want { self.st.lock().excl_want -= 1; }
                    self.errors.fetch_add(1, Ordering::Relaxed);
                    return Err(BlkErr::Io);
                }
                let _ = self.pause(li, cx, t0, &mut seen, &mut spins);
            }
            self.cmds.fetch_add(1, Ordering::Relaxed);
            match self.wait_done(li, c, cx) {
                Outcome::Done => { self.lanes[li].state.store(L_IDLE, Ordering::Release); return Ok(()); }
                o => {
                    if let Outcome::Failed = o { self.lanes[li].dev_err.store(true, Ordering::Relaxed); }
                    self.lanes[li].state.store(L_IDLE, Ordering::Release);
                    tries += 1;
                    if tries >= c.tries {
                        self.errors.fetch_add(1, Ordering::Relaxed);
                        return Err(BlkErr::Io);
                    }
                }
            }
        }
    }

    // ── Engine control and recovery ─────────────────────────────────────────

    /// PxCMD.ST = 0 and wait for the engine to stop. False: it runs on.
    fn stop_engine(&self, cx: Ctx) -> bool {
        let cmd = self.r(PX_CMD);
        if cmd == u32::MAX { return false; }
        if cmd & (CMD_ST | CMD_CR) == 0 { return true; }
        self.w(PX_CMD, cmd & !CMD_ST);
        wait_for(cx, ENGINE_MS, || self.r(PX_CMD) & CMD_CR == 0)
    }

    /// FIS receive off (after the engine). False: it runs on.
    fn stop_fis(&self, cx: Ctx) -> bool {
        let cmd = self.r(PX_CMD);
        if cmd == u32::MAX { return false; }
        if cmd & (CMD_FRE | CMD_FR) == 0 { return true; }
        self.w(PX_CMD, cmd & !CMD_FRE);
        wait_for(cx, ENGINE_MS, || self.r(PX_CMD) & CMD_FR == 0)
    }

    fn link_up(&self) -> bool { self.r(PX_SSTS) & 0xF == 3 }

    /// COMRESET with the engine stopped. True: the link is up again.
    fn comreset(&self, cx: Ctx) -> bool {
        comreset_start(self.regs, cx);
        let up = wait_for(cx, LINK_MS, || self.link_up());
        self.w(PX_SERR, u32::MAX);
        up
    }

    /// Bring the failed port back to an idle, running engine. `hard`: with a COMRESET.
    fn restart(&self, mut hard: bool, cx: Ctx) -> Restart {
        let stopped = || self.stopped.load(Ordering::Acquire);
        if !self.stop_engine(cx) { hard = true; }
        if self.r(PX_TFD) & (TFD_BSY | TFD_DRQ) != 0 || self.r(PX_CI) | self.r(PX_SACT) != 0 || self.r(PX_SERR) & SERR_LINK != 0 { hard = true; }
        loop {
            if stopped() { return Restart::Stopped; }
            if hard && !self.comreset(cx) { return Restart::Failed("no link"); }
            self.w(PX_SERR, u32::MAX);
            self.w(PX_IS, u32::MAX);
            let idle = || { let t = self.r(PX_TFD); t != u32::MAX && t & (TFD_BSY | TFD_DRQ) == 0 };
            let _ = wait_for(cx, if hard { READY_MS.load(Ordering::Relaxed) } else { 1000 }, || idle() || stopped());
            if stopped() { return Restart::Stopped; }
            if idle() { break; }
            if hard { return Restart::Failed("device stays busy"); }
            hard = true;
        }
        // An engine that did not stop before the COMRESET must have done so by now: it may not be started,
        // and its slots not used again, before CR is clear.
        if !self.stop_engine(cx) { return Restart::Failed("engine does not stop"); }
        self.w(PX_SERR, u32::MAX);
        self.w(PX_IS, u32::MAX);
        // Under the lock that orders this with `halt`: a stopped port is not started again.
        {
            let Some(_st) = (if cx.nowait { self.st.try_lock() } else { Some(self.st.lock()) }) else { return Restart::Failed("lock") };
            if stopped() { return Restart::Stopped; }
            self.start_engine(0);
        }
        if hard { if let Err(why) = self.same_disk(cx) { return if stopped() { Restart::Stopped } else { Restart::Failed(why) }; } }
        Restart::Ok
    }

    /// FIS receive on, then the engine. The device is idle and the engine is stopped.
    fn start_engine(&self, more: u32) {
        self.w(PX_CMD, self.r(PX_CMD) | CMD_FRE);
        self.w(PX_CMD, self.r(PX_CMD) | CMD_ST | more);
    }

    /// Ask the device who it is and compare with the probe. Only while nothing else is issued (a recovery or
    /// the resume runs): it takes slot 0, whose header is written again at every issue, with a table
    /// and a buffer of its own. Polled, no lock, no allocation. On an error the engine is stopped.
    fn same_disk(&self, cx: Ctx) -> Result<(), &'static str> {
        let want = self.ident.load(Ordering::Acquire);
        if want == 0 { return Ok(()); }
        let page = mm::phys_to_virt(self.page_phys);
        let (tbl, buf) = ((self.page_phys + ID_TBL_OFF) as u64, (self.page_phys + ID_BUF_OFF) as u64);
        unsafe {
            let t = (page + ID_TBL_OFF) as *mut u32;
            for i in 0..TBL_SIZE / 4 { t.add(i).write_volatile(0); }
            t.write_volatile(u32::from_le_bytes([0x27, 0x80, ATA_IDENTIFY, 0]));
            for (i, v) in [buf as u32, (buf >> 32) as u32, 0, 511].into_iter().enumerate() { t.add(0x20 + i).write_volatile(v); }
            let h = page as *mut u32;
            for (i, v) in [5 | 1 << 16, 0, tbl as u32, (tbl >> 32) as u32, 0, 0, 0, 0].into_iter().enumerate() { h.add(i).write_volatile(v); }
        }
        wmb();
        self.w(PX_CI, 1);
        // The resume calls this with the port still marked stopped; only a stop that comes now cuts it short.
        let was = self.stopped.load(Ordering::Acquire);
        let stopped = || !was && self.stopped.load(Ordering::Acquire);
        let _ = wait_for(cx, IDENT_MS, || self.r(PX_CI) & 1 == 0 || self.r(PX_TFD) & 1 != 0 || !self.link_up() || stopped());
        let ok = self.r(PX_CI) & 1 == 0 && self.r(PX_TFD) & (TFD_BSY | TFD_DRQ | 1) == 0;
        rmb();
        let res = if !ok { Err("no answer to IDENTIFY") } else {
            let id = unsafe { &*((page + ID_BUF_OFF) as *const [u8; 512]) };
            if ident_hash(id) == want { Ok(()) } else { Err("another disk answers") }
        };
        self.w(PX_IS, u32::MAX);
        if res.is_err() { let _ = self.stop_engine(cx); }
        res
    }

    /// Recover the port after an error or a timeout. False: somebody else does it (or the lock was
    /// not to be had on the panic path); the caller keeps waiting.
    fn recover(&self, why: Why, quiet: bool, cx: Ctx) -> bool {
        let timeout = why == Why::Late;
        let was_ncq;
        {
            let mut st = if cx.nowait { match self.st.try_lock() { Some(s) => s, None => return false } } else { self.st.lock() };
            if st.resetting || self.dead.load(Ordering::Acquire) || self.stopped.load(Ordering::Acquire) || st.out == 0 { return false; }
            st.resetting = true;
            was_ncq = st.out_ncq;
        }
        // The one command of a port without queued ones, ended by the device's error status.
        let failed = why == Why::Error && !was_ncq && self.is_acc.load(Ordering::SeqCst) & (IS_ERRORS | IS_PCS | IS_PRCS) == IS_TFES;
        let (tfd, serr, is, ci, sact) = (self.r(PX_TFD), self.r(PX_SERR), self.is_acc.load(Ordering::SeqCst), self.r(PX_CI), self.r(PX_SACT));
        let n = self.resets.fetch_add(1, Ordering::Relaxed) + 1;
        if (!quiet || timeout) && !cx.nowait {
            alog!("ahci{} port {}: {} (PxIS {:#x} TFD {:#x} SERR {:#x} CI {:#x} SACT {:#x}); recovery {}",
                self.hba.index, self.num, match why { Why::Late => "command TIMED OUT", Why::Error => "device or interface error", Why::Link => "link lost" }, is, tfd, serr, ci, sact, n);
        }
        let t = now();
        // After a failed queued command a drive takes nothing but the read of its error log, or a reset:
        // it gets the reset.
        let res = self.restart(why != Why::Error || was_ncq || is & (IS_PCS | IS_PRCS) != 0, cx);
        let ok = !matches!(res, Restart::Failed(_));
        let mut st = if cx.nowait {
            match self.st.try_lock() {
                Some(s) => s,
                None => {
                    // Panic path, and the lock's holder will not run again: give the port up.
                    for l in self.lanes.iter() { l.state.store(L_ABORTED, Ordering::Release); }
                    self.dead.store(true, Ordering::Release);
                    return true;
                }
            }
        } else { self.st.lock() };
        for (i, l) in self.lanes.iter().enumerate() {
            if st.out & (1 << i) != 0 { l.state.store(if failed { L_FAILED } else { L_ABORTED }, Ordering::Release); }
        }
        st.out = 0;
        st.out_ncq = false;
        self.is_acc.store(0, Ordering::SeqCst);
        self.err.store(false, Ordering::SeqCst);
        if !ok { self.dead.store(true, Ordering::Release); }
        st.resetting = false;
        drop(st);
        // Panic path: no allocation, so no line; nobody to wake.
        if cx.nowait { return true; }
        if let Restart::Failed(what) = res {
            alog!("ahci{} port {}: reset FAILED after {} ms: {} (SSTS {:#x} TFD {:#x}); port marked dead", self.hba.index, self.num, ms_since(t), what, self.r(PX_SSTS), self.r(PX_TFD));
        } else if matches!(res, Restart::Ok) && (!quiet || timeout) {
            alog!("ahci{} port {}: port reset done in {} ms", self.hba.index, self.num, ms_since(t));
        }
        self.notify_all();
        true
    }

    /// Stop the port: no DMA afterwards. `for_good`: its requests fail from now on; otherwise (a sleep) they
    /// wait for the resume. Commands still outstanding are given back to their owners first, so nobody reads
    /// the issue registers of a stopped engine. `irqsafe` (kexec): spins only, `try_lock` only.
    fn halt(&self, for_good: bool, irqsafe: bool) -> bool {
        self.stopped.store(true, Ordering::Release);
        if for_good { self.dead.store(true, Ordering::Release); }
        if let Some(mut st) = if irqsafe { self.st.try_lock() } else { Some(self.st.lock()) } {
            for (i, l) in self.lanes.iter().enumerate() {
                if st.out & (1 << i) != 0 { l.state.store(L_ABORTED, Ordering::Release); }
            }
            st.out = 0;
            st.out_ncq = false;
        }
        // A recovery that runs sees `stopped` and does not start the engine; its register writes end first.
        if !irqsafe { let _ = wait_for(Ctx::here(false), LINK_MS + 4 * ENGINE_MS, || !self.st.lock().resetting); }
        self.w(PX_IE, 0);
        let ok = self.stop_engine(Ctx::SPIN) & self.stop_fis(Ctx::SPIN);
        if !irqsafe { self.notify_all(); }
        ok
    }

    /// The HBA is gone or not usable any more: every request fails from now on.
    fn give_up(&self) {
        self.dead.store(true, Ordering::Release);
        let mut st = self.st.lock();
        for (i, l) in self.lanes.iter().enumerate() {
            if st.out & (1 << i) != 0 { l.state.store(L_ABORTED, Ordering::Release); }
        }
        st.out = 0;
        drop(st);
        self.stopped.store(false, Ordering::Release);
        self.notify_all();
    }
}

enum Restart { Ok, Stopped, Failed(&'static str) }

/// COMRESET on port `regs`, link power management off. The caller waits for the link.
fn comreset_start(regs: usize, cx: Ctx) {
    let sctl = rd(regs + PX_SCTL) & !(SCTL_DET | SCTL_IPM) | SCTL_NO_PM;
    wr(regs + PX_SCTL, sctl | 1);
    delay_ms(cx, 2);
    wr(regs + PX_SCTL, sctl);
}

/// Fingerprint (FNV-1a) of the serial number and the model in an IDENTIFY DEVICE answer; never 0.
fn ident_hash(id: &[u8; 512]) -> u64 {
    let mut h = 0xcbf2_9ce4_8422_2325u64;
    for b in id[20..40].iter().chain(&id[54..94]) { h = (h ^ *b as u64).wrapping_mul(0x100_0000_01b3); }
    h | 1
}

// ── Interrupt ────────────────────────────────────────────────────────────────

/// `ctx` = HBA index. No lock, no allocation: read the causes of each port into its atomic word,
/// acknowledge them (port first, then the HBA's summary bit) and wake the port's waiters.
extern "C" fn ahci_irq(ctx: usize) -> IrqReturn {
    let Some(slot) = IRQ_TAB.get(ctx) else { return IrqReturn::None };
    let p = slot.load(Ordering::Acquire);
    if p == 0 { return IrqReturn::None; }
    let h = unsafe { &*(p as *const Hba) };
    let is = rd(h.regs + HBA_IS);
    if is == 0 || is == u32::MAX { return IrqReturn::None; }
    let mut m = is & h.pi;
    while m != 0 {
        let n = m.trailing_zeros() as usize;
        m &= m - 1;
        let pr = h.regs + PORT_BASE + n * PORT_SIZE;
        let pis = rd(pr + PX_IS);
        let pp = h.ports[n].load(Ordering::Acquire);
        if pp != 0 {
            let port = unsafe { &*(pp as *const Port) };
            port.is_acc.fetch_or(pis, Ordering::SeqCst);
            wr(pr + PX_IS, pis);
            port.notify_all();
        } else {
            wr(pr + PX_IS, pis);
        }
    }
    wr(h.regs + HBA_IS, is);
    h.irqs.fetch_add(1, Ordering::Relaxed);
    IrqReturn::Handled
}

// ── Disk ─────────────────────────────────────────────────────────────────────

struct Disk {
    port: &'static Port,
    atapi: bool,
    ss: u32,
    sectors: u64,
    ncq: bool,
    /// FLUSH CACHE (EXT), or 0 when the device has none.
    flush_cmd: u8,
    /// The write cache is on (or its state is unknown): a flush has work to do.
    wcache: bool,
    trim: Option<DiscardLimits>,
    read_only: bool,
    /// ATAPI: READ needs the DMADIR bit.
    dmadir: bool,
    name: Option<&'static str>,
    model: String,
    /// Flushes started, and the highest start number that succeeded: a caller queued behind a
    /// flush that started after it asked needs none of its own.
    flush_started: AtomicU64,
    flush_done: AtomicU64,
    /// Flushes the drive failed: a caller that sees the number change has lost data.
    flush_errs: AtomicU64,
    no_trim: AtomicBool,
    /// ATAPI: the medium of the probe has left the drive. Size and partitions are those of the old one.
    gone: AtomicBool,
}

impl Disk {
    /// Take the lane for a request of this kind and run `f` with it.
    fn with_lane<T>(&self, kind: usize, nowait: bool, f: impl FnOnce(usize, &LaneMem, Ctx) -> Result<T, BlkErr>) -> Result<T, BlkErr> {
        let p = self.port;
        let cx = Ctx::here(nowait);
        let li = if !cx.sleepable || p.lanes.len() != LANES { LANE_ATOMIC } else { kind };
        let lock = &p.lanes[li].mem;
        let Some(mem) = (if nowait { lock.try_lock_nowait() } else { lock.lock_bounded() }) else { return Err(BlkErr::Io) };
        // The holder of the atomic lane must not be preempted: its waiters spin and, on one CPU,
        // nobody would be left to finish the request. Ends after the lane is released.
        let _p = if cx.sleepable { None } else { Some(PreemptOff::new()) };
        let mem = mem; // dropped before `_p`
        // The atomic lane serves every kind when it is the only one; its buffer is the large one.
        f(li, &*mem, cx)
    }

    fn check(&self, lba: u64, len: usize) -> Result<u64, BlkErr> {
        let ss = self.ss as usize;
        if len == 0 || len % ss != 0 { return Err(BlkErr::BadBuffer); }
        let n = (len / ss) as u64;
        if lba.checked_add(n).map_or(true, |end| end > self.sectors) { return Err(BlkErr::OutOfRange); }
        Ok(n)
    }

    fn rw_cmd(&self, write: bool, lba: u64, bytes: usize) -> Cmd {
        let n = (bytes / self.ss as usize) as u16;
        if self.atapi {
            let mut cdb = [0u8; 12];
            cdb[0] = 0x28; // READ(10)
            cdb[2..6].copy_from_slice(&(lba as u32).to_be_bytes());
            cdb[7..9].copy_from_slice(&n.to_be_bytes());
            return self.packet(cdb, bytes);
        }
        let k = TEST_ERR.load(Ordering::Relaxed);
        let bad_first = k != 0 && RW_SEQ.fetch_add(1, Ordering::Relaxed) % k == k - 1;
        Cmd { lba, count: n, dev: DEV_LBA, write, len: bytes, ncq: self.ncq, bad_first,
              ..Cmd::new(if write { ATA_WRITE_DMA_EXT } else { ATA_READ_DMA_EXT }) }
    }

    /// A PACKET command that reads `bytes` (0: no data).
    fn packet(&self, cdb: [u8; 12], bytes: usize) -> Cmd {
        // Features: DMA, and the direction where the drive wants it. The byte count limit is for PIO only.
        let feat = if bytes != 0 { 1 | if self.dmadir { 4 } else { 0 } } else { 0 };
        Cmd { feat, lba: 0xFFFF << 8, len: bytes, cdb: Some(cdb), ..Cmd::new(ATA_PACKET) }
    }

    /// One READ of an ATAPI drive, in the lane the caller holds. After an error the drive is asked for the reason before
    /// the next attempt: the first command after a medium change fails, and the next would read the other disc.
    fn read_disc(&self, li: usize, mem: &LaneMem, c: &Cmd, cx: Ctx) -> Result<(), BlkErr> {
        for _ in 0..c.tries {
            if self.gone.load(Ordering::Acquire) { return Err(BlkErr::Io); }
            if self.port.run(li, mem, &Cmd { tries: 1, ..*c }, cx).is_ok() { return Ok(()); }
            if !self.port.lanes[li].dev_err.load(Ordering::Relaxed) { continue; }
            // REQUEST SENSE, fixed format: additional sense code in byte 12.
            const SENSE: usize = 18;
            let mut cdb = [0u8; 12];
            cdb[0] = 0x03;
            cdb[4] = SENSE as u8;
            if self.port.run(li, mem, &Cmd { tries: 1, ..self.packet(cdb, SENSE) }, cx).is_err() { continue; }
            let asc = unsafe { (mm::phys_to_virt(mem.buf_phys) as *const u8).add(12).read_volatile() };
            // "Not ready to ready change, medium may have changed", "medium not present".
            if matches!(asc, 0x28 | 0x3A) && !self.gone.swap(true, Ordering::AcqRel) {
                alog!("ahci{} port {}: the disc was taken out or changed; reads fail until the next boot", self.port.hba.index, self.port.num);
            }
        }
        Err(BlkErr::Io)
    }

    fn rw(&self, write: bool, lba: u64, ptr: *mut u8, len: usize, nowait: bool) -> Result<(), BlkErr> {
        self.check(lba, len)?;
        if write && self.read_only { return Err(BlkErr::ReadOnly); }
        let ss = self.ss as usize;
        // The lane is released between chunks (FIFO hand-off), so a long request does not starve a queued one.
        let mut done = 0usize;
        while done < len {
            let n = (len - done).min(MAX_IO_BYTES);
            let at = lba + (done / ss) as u64;
            let mut c = self.rw_cmd(write, at, n);
            if nowait { c.timeout_ns = c.timeout_ns.min(PANIC_TIMEOUT_NS); c.tries = PANIC_TRIES; }
            self.with_lane(if write { LANE_WRITE } else { LANE_READ }, nowait, |li, mem, cx| {
                if n > mem.cap { return Err(BlkErr::Io); }
                let buf = mm::phys_to_virt(mem.buf_phys) as *mut u8;
                if write { unsafe { core::ptr::copy_nonoverlapping(ptr.add(done), buf, n); } }
                let r = if self.atapi { self.read_disc(li, mem, &c, cx) } else { self.port.run(li, mem, &c, cx) };
                if r.is_ok() && !write { unsafe { core::ptr::copy_nonoverlapping(buf, ptr.add(done), n); } }
                r
            }).map_err(|e| {
                // Not on the panic path: a line allocates. A disc that is gone was reported once.
                if !nowait && !self.gone.load(Ordering::Relaxed) { alog!("ahci{} port {}: {} of {} sectors at {} failed", self.port.hba.index, self.port.num, if write { "write" } else { "read" }, n / ss, at); }
                e
            })?;
            done += n;
        }
        Ok(())
    }

    /// A command without data on the misc lane.
    fn simple(&self, c: Cmd) -> Result<(), BlkErr> {
        self.with_lane(LANE_MISC, false, |li, mem, cx| self.port.run(li, mem, &c, cx))
    }
}

impl BlockDevice for Disk {
    fn sector_size(&self) -> u32 { self.ss }
    fn capacity_sectors(&self) -> u64 { self.sectors }
    fn read_sectors(&self, lba: u64, buf: &mut [u8]) -> Result<(), BlkErr> { self.rw(false, lba, buf.as_mut_ptr(), buf.len(), false) }
    fn write_sectors(&self, lba: u64, buf: &[u8]) -> Result<(), BlkErr> { self.rw(true, lba, buf.as_ptr() as *mut u8, buf.len(), false) }
    /// Panic-path write: never waits for a lane or the port lock.
    fn try_write_sectors(&self, lba: u64, buf: &[u8]) -> Result<(), BlkErr> { self.rw(true, lba, buf.as_ptr() as *mut u8, buf.len(), true) }
    fn max_transfer(&self) -> usize { MAX_IO_BYTES }
    fn flush(&self) -> Result<(), BlkErr> {
        if self.flush_cmd == 0 || !self.wcache || self.read_only { return Ok(()); }
        // A flush that starts from here on covers every write that has completed by now.
        let errs = self.flush_errs.load(Ordering::SeqCst);
        let before = self.flush_started.load(Ordering::SeqCst);
        self.with_lane(LANE_MISC, false, |li, mem, cx| {
            if self.flush_done.load(Ordering::SeqCst) > before { return if self.flush_errs.load(Ordering::SeqCst) == errs { Ok(()) } else { Err(BlkErr::Io) }; }
            let mine = self.flush_started.fetch_add(1, Ordering::SeqCst) + 1;
            // A drive may take long to empty its cache.
            let c = Cmd { timeout_ns: io_timeout_ns().saturating_mul(2), ..Cmd::new(self.flush_cmd) };
            let r = self.port.run(li, mem, &c, cx);
            // The drive names a sector it could not write and goes on with the rest at the next flush: a
            // later success does not bring that sector back.
            if r.is_err() || self.port.lanes[li].dev_err.load(Ordering::Relaxed) { self.flush_errs.fetch_add(1, Ordering::SeqCst); }
            r?;
            self.flush_done.fetch_max(mine, Ordering::SeqCst);
            if self.flush_errs.load(Ordering::SeqCst) == errs { Ok(()) } else { Err(BlkErr::Io) }
        })
    }
    fn has_volatile_cache(&self) -> bool { self.flush_cmd != 0 && self.wcache }
    fn discard_limits(&self) -> Option<DiscardLimits> {
        self.trim.filter(|_| !self.read_only && !self.no_trim.load(Ordering::Acquire))
    }
    fn discard(&self, lba: u64, nsect: u32) -> Result<(), BlkErr> {
        let l = self.discard_limits().ok_or(BlkErr::Unsupported)?;
        if nsect == 0 || nsect > l.max { return Err(BlkErr::BadBuffer); }
        if lba.checked_add(nsect as u64).map_or(true, |end| end > self.sectors) { return Err(BlkErr::OutOfRange); }
        // DATA SET MANAGEMENT / TRIM: one 512-byte block of ranges, each 48 bits of LBA and 16 bits of length.
        let c = Cmd { feat: 1, count: 1, dev: DEV_LBA, write: true, len: MISC_BUF_BYTES, ..Cmd::new(ATA_DSM) };
        let (mut refused, mut silent) = (false, false);
        let r = self.with_lane(LANE_MISC, false, |li, mem, cx| {
            if mem.cap < MISC_BUF_BYTES { return Err(BlkErr::Io); }
            let buf = unsafe { core::slice::from_raw_parts_mut(mm::phys_to_virt(mem.buf_phys) as *mut u8, MISC_BUF_BYTES) };
            buf.fill(0);
            let (mut at, mut left) = (lba, nsect as u64);
            for e in buf.chunks_exact_mut(8) {
                if left == 0 { break; }
                let n = left.min(0xFFFF);
                e.copy_from_slice(&(at & 0xFFFF_FFFF_FFFF | n << 48).to_le_bytes());
                at += n;
                left -= n;
            }
            let t = now();
            let r = self.port.run(li, mem, &Cmd { tries: 1, ..c }, cx);
            silent = r.is_err() && now().saturating_sub(t) > c.timeout_ns;
            refused = self.port.lanes[li].dev_err.load(Ordering::Relaxed);
            r
        });
        if refused || silent {
            // A drive that names TRIM and refuses it, or hangs on it: none is sent again.
            self.no_trim.store(true, Ordering::Release);
            alog!("ahci{} port {}: TRIM {}; not used any more", self.port.hba.index, self.port.num, if refused { "refused by the device" } else { "not answered in time" });
            return Err(BlkErr::Unsupported);
        }
        r
    }
    fn removable(&self) -> bool { self.atapi }
    fn name_class(&self) -> &'static str { if self.atapi { "sr" } else { "sd" } }
    fn read_only(&self) -> bool { self.read_only }
    fn disk_name(&self) -> Option<&'static str> { self.name }
    fn product(&self) -> (&str, &str) { ("ATA", &self.model) }
}

// ── IDENTIFY ─────────────────────────────────────────────────────────────────

/// An ATA string: byte-swapped words, space padded. Only printable ASCII is kept.
fn ata_str(id: &[u8], first_word: usize, words: usize) -> String {
    let mut s = String::new();
    for w in first_word..first_word + words {
        for b in [id[2 * w + 1], id[2 * w]] {
            s.push(if (0x20..0x7F).contains(&b) { b as char } else { ' ' });
        }
    }
    String::from(s.trim())
}

fn human(bytes: u64) -> String {
    let mut s = String::new();
    if bytes >= 10 << 30 { let _ = write!(s, "{} GiB", bytes >> 30); } else { let _ = write!(s, "{} MiB", bytes >> 20); }
    s
}

/// What IDENTIFY DEVICE says, checked.
struct AtaInfo { ss: u32, sectors: u64, depth: u32, ncq: bool, flush_cmd: u8, wcache: bool, trim: Option<DiscardLimits>, model: String, serial: String, fw: String, ssd: bool }

fn parse_identify(id: &[u8]) -> Result<AtaInfo, &'static str> {
    let w = |i: usize| u16::from_le_bytes([id[2 * i], id[2 * i + 1]]);
    let valid = |v: u16| v & 0xC000 == 0x4000;
    if w(0) & 0x8000 != 0 { return Err("not an ATA device"); }
    if w(49) & (1 << 9) == 0 || w(49) & (1 << 8) == 0 { return Err("no LBA or no DMA"); }
    if !valid(w(83)) || w(83) & (1 << 10) == 0 { return Err("no 48-bit LBA (not supported)"); }
    let sectors = w(100) as u64 | (w(101) as u64) << 16 | (w(102) as u64) << 32 | (w(103) as u64) << 48;
    if sectors == 0 { return Err("capacity 0"); }
    if sectors >= 1 << 46 { return Err("capacity beyond 48-bit LBA"); }
    let (mut ss, mut per_phys) = (512u32, 1u32);
    if valid(w(106)) {
        if w(106) & (1 << 12) != 0 {
            let words = w(117) as u32 | (w(118) as u32) << 16;
            ss = words.saturating_mul(2);
        }
        if w(106) & (1 << 13) != 0 { per_phys = 1 << (w(106) & 0xF); }
    }
    if ss != 512 && ss != 4096 { return Err("logical sector size is neither 512 nor 4096 bytes"); }
    let flush_cmd = if w(83) & (1 << 13) != 0 { ATA_FLUSH_EXT } else if w(83) & (1 << 12) != 0 { ATA_FLUSH } else { 0 };
    // Word 85 (enabled features) is valid with word 87; without it the cache counts as on.
    let wcache = if valid(w(87)) { w(85) & (1 << 5) != 0 } else { w(82) & (1 << 5) != 0 || flush_cmd != 0 };
    let sata = w(76);
    let ncq = sata != 0 && sata != 0xFFFF && sata & (1 << 8) != 0;
    let depth = (w(75) & 0x1F) as u32 + 1;
    let trim = if w(169) & 1 != 0 {
        // A unit of several logical sectors only when it is a sane power of two; the first whole unit from word 209.
        let gran = if per_phys <= 4096 / 512 * 8 { per_phys } else { 1 };
        let off = if valid(w(209)) { (w(209) & 0x3FFF) as u32 % gran } else { 0 };
        Some(DiscardLimits { granularity: gran, alignment: (gran - off) % gran, max: 64 * 0xFFFF / gran * gran })
    } else { None };
    Ok(AtaInfo { ss, sectors, depth, ncq, flush_cmd, wcache, trim, model: ata_str(id, 27, 20), serial: ata_str(id, 10, 10),
                 fw: ata_str(id, 23, 4), ssd: w(217) == 1 })
}

// ── Probe ────────────────────────────────────────────────────────────────────

fn alloc_dma(order: usize, below_4g: bool) -> Option<usize> {
    let p = if below_4g { mm::buddy::alloc_below(order, 1 << 32)? } else { mm::buddy::alloc(order)? };
    unsafe { core::ptr::write_bytes(mm::phys_to_virt(p) as *mut u8, 0, 4096 << order); }
    Some(p)
}

/// The lanes of a port: all four, or one that serves everything when memory is short.
fn alloc_lanes(page_phys: usize, below_4g: bool) -> Option<Vec<Lane>> {
    let mut bufs: [Option<usize>; 3] = [None; 3];
    for b in bufs.iter_mut() {
        *b = alloc_dma(BUF_ORDER, below_4g);
        if b.is_none() { break; }
    }
    let lane = |i: usize, buf_phys: usize, cap: usize| Lane {
        mem: IoMutex::new(0, LANE_NAMES[i], LaneMem { buf_phys, cap }), state: AtomicU32::new(L_IDLE),
        dev_err: AtomicBool::new(false), wait: IrqWait::new(),
    };
    // In the module build a lock and a wait queue get their kernel object on first use: that is now, in task
    // context, never in the interrupt handler or on the panic path.
    let touch = |v: Vec<Lane>| { for l in v.iter() { drop(l.mem.try_lock_nowait()); l.wait.notify(); } v };
    if bufs.iter().all(|b| b.is_some()) {
        let mut v: Vec<Lane> = bufs.iter().enumerate().map(|(i, b)| lane(i, b.unwrap_or(0), MAX_IO_BYTES)).collect();
        v.push(lane(LANE_MISC, page_phys + MISC_BUF_OFF, MISC_BUF_BYTES));
        return Some(touch(v));
    }
    for b in bufs[1..].iter().flatten() { mm::buddy::free(*b, BUF_ORDER); }
    let first = bufs[0]?;
    serial_debug("[AHCI] no memory for all lanes: one request at a time\n");
    Some(touch(alloc::vec![lane(LANE_ATOMIC, first, MAX_IO_BYTES)]))
}

/// Bring up the device on `port` and register it. The engine runs.
fn probe_device(port: &'static Port, sig: u32) {
    let (hi, pn) = (port.hba.index, port.num);
    let cx = Ctx::here(false);
    let atapi = sig == SIG_ATAPI;
    let misc = port.lanes.len() - 1;
    // IDENTIFY through the last lane (the misc one, or the only one): 512 bytes, PIO data-in.
    let ident = |quiet: bool| -> Result<[u8; 512], BlkErr> {
        let c = Cmd { len: 512, tries: 2, quiet, ..Cmd::new(if atapi { ATA_IDENTIFY_PACKET } else { ATA_IDENTIFY }) };
        let mem = port.lanes[misc].mem.lock_bounded().ok_or(BlkErr::Io)?;
        port.run(misc, &*mem, &c, cx)?;
        let mut id = [0u8; 512];
        unsafe { core::ptr::copy_nonoverlapping(mm::phys_to_virt(mem.buf_phys) as *const u8, id.as_mut_ptr(), 512); }
        Ok(id)
    };
    let id = match ident(false) {
        Ok(id) => id,
        Err(_) => { alog!("ahci{} port {}: IDENTIFY failed; device not used", hi, pn); return; }
    };
    let ncq_hba = port.hba.cap & CAP_SNCQ != 0;
    let disk = if atapi {
        let w = |i: usize| u16::from_le_bytes([id[2 * i], id[2 * i + 1]]);
        let model = ata_str(&id, 27, 20);
        alog!("ahci{} port {}: ATAPI device \"{}\" firmware \"{}\", type {:#x}, DMA {}", hi, pn, model, ata_str(&id, 23, 4),
            (w(0) >> 8) & 0x1F, if w(49) & (1 << 8) != 0 { "yes" } else { "NO" });
        if w(0) & 0xC000 != 0x8000 || w(49) & (1 << 8) == 0 {
            alog!("ahci{} port {}: not a packet device with DMA; not used", hi, pn);
            return;
        }
        port.w(PX_CMD, port.r(PX_CMD) | CMD_ATAPI);
        let mut d = Disk { port, atapi: true, ss: 2048, sectors: 0, ncq: false, flush_cmd: 0, wcache: false, trim: None, read_only: true,
            dmadir: w(62) & 0x8000 != 0, name: None, model, flush_started: AtomicU64::new(0), flush_done: AtomicU64::new(0), flush_errs: AtomicU64::new(0),
            no_trim: AtomicBool::new(false), gone: AtomicBool::new(false) };
        // TEST UNIT READY: the first answers after a reset are unit attentions.
        let mut ready = false;
        for _ in 0..4 {
            let c = Cmd { tries: 1, quiet: true, ..d.packet([0u8; 12], 0) };
            if d.simple(c).is_ok() { ready = true; break; }
            if port.dead.load(Ordering::Acquire) { break; }
        }
        if !ready {
            alog!("ahci{} port {}: ATAPI drive without a medium (or not ready); not registered. A medium put in later is not seen", hi, pn);
            return;
        }
        // READ CAPACITY(10): last block and block length, big endian.
        let mut cdb = [0u8; 12];
        cdb[0] = 0x25;
        let c = Cmd { tries: 2, ..d.packet(cdb, 8) };
        let cap = d.with_lane(LANE_READ, false, |li, mem, cx| {
            port.run(li, mem, &c, cx)?;
            let mut b = [0u8; 8];
            unsafe { core::ptr::copy_nonoverlapping(mm::phys_to_virt(mem.buf_phys) as *const u8, b.as_mut_ptr(), 8); }
            Ok(b)
        });
        let Ok(b) = cap else { alog!("ahci{} port {}: READ CAPACITY failed; not registered", hi, pn); return };
        let last = u32::from_be_bytes([b[0], b[1], b[2], b[3]]);
        let bl = u32::from_be_bytes([b[4], b[5], b[6], b[7]]);
        if !(bl == 512 || bl == 1024 || bl == 2048 || bl == 4096) || last == u32::MAX {
            alog!("ahci{} port {}: medium with {} blocks of {} bytes not usable; not registered", hi, pn, last as u64 + 1, bl);
            return;
        }
        d.ss = bl;
        d.sectors = last as u64 + 1;
        let mut name = String::new();
        let _ = write!(name, "sr{}", ATAPI_SEQ.fetch_add(1, Ordering::Relaxed));
        d.name = Some(Box::leak(name.into_boxed_str()));
        alog!("ahci{} port {}: medium of {} blocks of {} bytes ({}), read-only", hi, pn, d.sectors, bl, human(d.sectors * bl as u64));
        d
    } else {
        let info = match parse_identify(&id) {
            Ok(i) => i,
            Err(why) => { alog!("ahci{} port {}: \"{}\": {}; device not used", hi, pn, ata_str(&id, 27, 20), why); return; }
        };
        // Queued commands need a tag for every lane.
        let ncq = NCQ_OK.load(Ordering::Relaxed) && ncq_hba && info.ncq && info.depth as usize >= LANES && port.lanes.len() == LANES;
        let trim = info.trim.filter(|l| TRIM_OK.load(Ordering::Relaxed) && l.max != 0 && port.lanes.len() == LANES);
        let ro = READ_ONLY.load(Ordering::Relaxed);
        alog!("ahci{} port {}: \"{}\" serial \"{}\" firmware \"{}\": {} sectors of {} bytes ({}), {}, NCQ {} (depth {}), write cache {}, flush {}, TRIM {}{}",
            hi, pn, info.model, info.serial, info.fw, info.sectors, info.ss, human(info.sectors.saturating_mul(info.ss as u64)),
            if info.ssd { "SSD" } else { "rotating or unknown" },
            if ncq { "on" } else if info.ncq && ncq_hba { "off" } else { "not supported" }, info.depth,
            if info.wcache { "on" } else { "off" },
            match info.flush_cmd { ATA_FLUSH_EXT => "FLUSH CACHE EXT", ATA_FLUSH => "FLUSH CACHE", _ => "none" },
            match trim { Some(l) => alloc::format!("yes (units of {} sectors, at most {} per command)", l.granularity, l.max), None => String::from("no") },
            if ro { ", READ-ONLY (ahci.ro=1)" } else { "" });
        Disk { port, atapi: false, ss: info.ss, sectors: info.sectors, ncq, flush_cmd: info.flush_cmd, wcache: info.wcache, trim, read_only: ro,
            dmadir: false, name: None, model: info.model, flush_started: AtomicU64::new(0), flush_done: AtomicU64::new(0), flush_errs: AtomicU64::new(0),
            no_trim: AtomicBool::new(false), gone: AtomicBool::new(false) }
    };
    if !atapi { port.ident.store(ident_hash(&id), Ordering::Release); }
    let disk: &'static Disk = Box::leak(Box::new(disk));
    DISKS.lock().push(disk);
    match blkdev::register(disk) {
        Ok(idx) => {
            DISKS_REGISTERED.fetch_add(1, Ordering::Relaxed);
            alog!("ahci{} port {}: registered as block device {}", hi, pn, idx);
        }
        Err(e) => alog!("ahci{} port {}: block registration failed: {:?}", hi, pn, e),
    }
}

/// Stop whatever the firmware left running on port `regs` and give it its memory.
fn port_prepare(regs: usize, page_phys: usize, cx: Ctx) -> bool {
    let cmd = rd(regs + PX_CMD);
    if cmd & (CMD_ST | CMD_CR) != 0 {
        wr(regs + PX_CMD, cmd & !CMD_ST);
        if !wait_for(cx, ENGINE_MS, || rd(regs + PX_CMD) & CMD_CR == 0) { return false; }
    }
    let cmd = rd(regs + PX_CMD);
    if cmd & (CMD_FRE | CMD_FR) != 0 {
        wr(regs + PX_CMD, cmd & !CMD_FRE);
        if !wait_for(cx, ENGINE_MS, || rd(regs + PX_CMD) & CMD_FR == 0) { return false; }
    }
    wr(regs + PX_IE, 0);
    wr(regs + PX_CLB, page_phys as u32);
    wr(regs + PX_CLBU, (page_phys as u64 >> 32) as u32);
    wr(regs + PX_FB, (page_phys + FIS_OFF) as u32);
    wr(regs + PX_FBU, ((page_phys + FIS_OFF) as u64 >> 32) as u32);
    wr(regs + PX_SCTL, rd(regs + PX_SCTL) & !(SCTL_DET | SCTL_IPM) | SCTL_NO_PM);
    wr(regs + PX_SERR, u32::MAX);
    wr(regs + PX_IS, u32::MAX);
    // Spin-up and power on (no-ops where the HBA has neither), interface active, then FIS receive.
    let cmd = rd(regs + PX_CMD) & !CMD_ICC_MASK;
    wr(regs + PX_CMD, cmd | CMD_SUD | CMD_POD | CMD_ICC_ACTIVE);
    wr(regs + PX_CMD, rd(regs + PX_CMD) | CMD_FRE);
    true
}

/// A port the driver does not use: FIS receive off again, and its page back once the HBA no longer writes to it.
fn port_off(regs: usize, page: usize, cx: Ctx) {
    wr(regs + PX_CMD, rd(regs + PX_CMD) & !CMD_FRE);
    if wait_for(cx, ENGINE_MS, || rd(regs + PX_CMD) & CMD_FR == 0) { mm::buddy::free(page, 0); }
}

/// The registers of the HBA that only the firmware knows how to set.
#[derive(Clone, Copy)]
struct FwRegs { cap: u32, pi: u32, cap2: Option<u32> }
impl FwRegs {
    fn read(regs: usize) -> FwRegs {
        FwRegs { cap: rd(regs + HBA_CAP), pi: rd(regs + HBA_PI), cap2: if rd(regs + HBA_VS) >= 0x0001_0200 { Some(rd(regs + HBA_CAP2)) } else { None } }
    }
}

/// (Re)initialise the HBA: AHCI mode, reset, AHCI mode again, and the firmware's CAP / CAP2 / PI written back
/// (write-once after a reset; they say which ports are wired).
fn hba_reset(regs: usize, fw: &FwRegs, cx: Ctx) -> Result<(), &'static str> {
    wr(regs + HBA_GHC, rd(regs + HBA_GHC) | GHC_AE);
    wr(regs + HBA_GHC, rd(regs + HBA_GHC) | GHC_HR);
    if !wait_for(cx, 1000, || rd(regs + HBA_GHC) & GHC_HR == 0) { return Err("HBA reset did not complete in 1 s"); }
    wr(regs + HBA_GHC, rd(regs + HBA_GHC) | GHC_AE);
    wr(regs + HBA_CAP, fw.cap);
    if let Some(c) = fw.cap2 { wr(regs + HBA_CAP2, c); }
    wr(regs + HBA_PI, fw.pi);
    Ok(())
}

fn probe_hba(dev: &PciDevice, index: usize) {
    let t_all = now();
    let cx = Ctx::here(false);
    let f = dev.function();
    alog!("ahci{}: PCI {:02x}:{:02x}.{} {:04x}:{:04x}", index, dev.bus, dev.dev, dev.func, dev.vendor_id, dev.device_id);
    let cmd0 = f.command();
    f.set_command(cmd0 | crate::kenv::pci::CMD_MEMORY | crate::kenv::pci::CMD_BUS_MASTER | crate::kenv::pci::PCI_CMD_INTX_DISABLE);
    if let Some(pmc) = f.find_capability(crate::kenv::pci::cap::PM) {
        let pmcsr = f.read16(pmc + 4);
        if pmcsr & 3 != 0 {
            alog!("ahci{}: PCI power state D{}; moving to D0", index, pmcsr & 3);
            f.write16(pmc + 4, pmcsr & !3);
            delay_ms(cx, 10);
        }
    }
    let Some((regs, bar_size)) = f.map_bar(5, mm::kva::CacheMode::Uncached) else {
        alog!("ahci{}: BAR5 (ABAR) missing or unassigned; skipped", index);
        return;
    };
    if (bar_size as usize) < PORT_BASE + PORT_SIZE {
        alog!("ahci{}: BAR5 of {} bytes is too small for one port; skipped", index, bar_size);
        return;
    }
    let cap0 = rd(regs + HBA_CAP);
    if cap0 == u32::MAX {
        alog!("ahci{}: CAP reads all-ones (device not responding); skipped", index);
        return;
    }
    let vs = rd(regs + HBA_VS);
    wr(regs + HBA_GHC, rd(regs + HBA_GHC) | GHC_AE);
    // BIOS/OS handoff.
    let cap2 = if vs >= 0x0001_0200 { rd(regs + HBA_CAP2) } else { 0 };
    if cap2 & 1 != 0 {
        let bohc = rd(regs + HBA_BOHC);
        if bohc & 1 != 0 {
            wr(regs + HBA_BOHC, bohc | 2);
            let _ = wait_for(cx, 25, || rd(regs + HBA_BOHC) & 1 == 0);
            if rd(regs + HBA_BOHC) & (1 << 4) != 0 { let _ = wait_for(cx, 2000, || rd(regs + HBA_BOHC) & 1 == 0); }
            alog!("ahci{}: taken over from the firmware (BOHC {:#x})", index, rd(regs + HBA_BOHC));
        }
    }
    let fw = FwRegs::read(regs);
    if let Err(why) = hba_reset(regs, &fw, cx) {
        alog!("ahci{}: {}; skipped", index, why);
        return;
    }
    let cap = rd(regs + HBA_CAP);
    let np = (cap & 0x1F) as usize + 1;
    let ncs = ((cap >> 8) & 0x1F) as usize + 1;
    let mut pi = rd(regs + HBA_PI);
    if pi == 0 { pi = if np >= 32 { u32::MAX } else { (1u32 << np) - 1 }; }
    // Only ports whose registers the BAR holds.
    let in_bar = ((bar_size as usize - PORT_BASE) / PORT_SIZE).min(MAX_PORTS);
    let pi_ok = if in_bar >= 32 { pi } else { pi & ((1u32 << in_bar) - 1) };
    alog!("ahci{}: AHCI {}.{}.{}, CAP {:#010x}: {} port(s), {} command slots, {}, 64-bit DMA {}, staggered spin-up {}, port multipliers {}; ports implemented {:#x}{}",
        index, vs >> 16, (vs >> 8) & 0xFF, vs & 0xFF, cap, np, ncs, if cap & CAP_SNCQ != 0 { "NCQ" } else { "no NCQ" },
        if cap & CAP_S64A != 0 { "yes" } else { "no" }, if cap & CAP_SSS != 0 { "yes" } else { "no" },
        if cap & CAP_SPM != 0 { "present, not used" } else { "none" }, pi,
        if pi_ok != pi { alloc::format!(" (cut to {:#x}: BAR5 holds {} port(s))", pi_ok, in_bar) } else { String::new() });
    if ncs < LANES {
        alog!("ahci{}: {} command slot(s) are fewer than the {} this driver needs; skipped", index, ncs, LANES);
        return;
    }
    let below_4g = cap & CAP_S64A == 0;
    let hba: &'static Hba = Box::leak(Box::new(Hba {
        index, func: f, regs, cap, fw, pi: pi_ok, ports: [const { AtomicUsize::new(0) }; MAX_PORTS], irqs: AtomicU64::new(0),
        irq_mode: spin::Mutex::new("polled"), irq_handle: spin::Mutex::new(None), irq_on: AtomicBool::new(false),
    }));
    wr(regs + HBA_GHC, rd(regs + HBA_GHC) & !GHC_IE);

    // All ports start together; one wait covers the empty ones.
    let mut started: Vec<(usize, usize)> = Vec::new();
    for n in 0..MAX_PORTS {
        if pi_ok & (1 << n) == 0 { continue; }
        let pr = regs + PORT_BASE + n * PORT_SIZE;
        let Some(page) = alloc_dma(0, below_4g) else { alog!("ahci{} port {}: no memory; skipped", index, n); continue };
        if !port_prepare(pr, page, cx) {
            alog!("ahci{} port {}: engine does not stop (PxCMD {:#x}); skipped", index, n, rd(pr + PX_CMD));
            // The HBA may still write received FISes into the page: it stays allocated.
            continue;
        }
        started.push((n, page));
    }
    let t0 = now();
    let mut found = 0usize;
    for (n, page) in started {
        let pr = regs + PORT_BASE + n * PORT_SIZE;
        let det = || rd(pr + PX_SSTS) & 0xF;
        let left = DETECT_MS.saturating_sub(ms_since(t0));
        let _ = wait_for(cx, left, || det() != 0);
        let mut up = det() == 3 || (det() != 0 && wait_for(cx, LINK_MS, || det() == 3));
        if !up && det() != 0 {
            // A device that is there without a link: one COMRESET.
            comreset_start(pr, cx);
            up = wait_for(cx, LINK_MS, || det() == 3);
        }
        if !up {
            port_off(pr, page, cx);
            continue;
        }
        wr(pr + PX_SERR, u32::MAX);
        let ready_ms = READY_MS.load(Ordering::Relaxed);
        let t = now();
        if !wait_for(cx, ready_ms, || { let v = rd(pr + PX_TFD); v != u32::MAX && v & (TFD_BSY | TFD_DRQ) == 0 }) {
            alog!("ahci{} port {}: device stays busy for {} ms (TFD {:#x}, SSTS {:#x}); skipped", index, n, ms_since(t), rd(pr + PX_TFD), rd(pr + PX_SSTS));
            port_off(pr, page, cx);
            continue;
        }
        let sig = rd(pr + PX_SIG);
        let ssts = rd(pr + PX_SSTS);
        let kind = match sig { SIG_ATA => "ATA disk", SIG_ATAPI => "ATAPI device", SIG_SEMB => "enclosure bridge (not supported)",
                               SIG_PM => "port multiplier (not supported)", _ => "unknown device" };
        alog!("ahci{} port {}: link up at generation {} (SSTS {:#x}), signature {:#010x}: {}", index, n, (ssts >> 4) & 0xF, ssts, sig, kind);
        if sig != SIG_ATA && sig != SIG_ATAPI { port_off(pr, page, cx); continue; }
        let Some(lanes) = alloc_lanes(page, below_4g) else {
            alog!("ahci{} port {}: no memory for a buffer; skipped", index, n);
            port_off(pr, page, cx);
            continue;
        };
        let port: &'static Port = Box::leak(Box::new(Port {
            hba, num: n, regs: pr, page_phys: page, lanes,
            st: KSpinLock::new(PortSt { out: 0, out_ncq: false, excl_want: 0, resetting: false }),
            is_acc: AtomicU32::new(0), err: AtomicBool::new(false), dead: AtomicBool::new(false), ident: AtomicU64::new(0), stopped: AtomicBool::new(false),
            resets: AtomicU64::new(0), cmds: AtomicU64::new(0), errors: AtomicU64::new(0),
        }));
        // Again: the link's coming up may have been noted after the first time.
        wr(pr + PX_SERR, u32::MAX);
        wr(pr + PX_IS, u32::MAX);
        wr(pr + PX_CMD, rd(pr + PX_CMD) | CMD_ST);
        hba.ports[n].store(port as *const Port as usize, Ordering::Release);
        found += 1;
    }
    HBAS.lock().push(hba);
    arm_irq(hba);
    let ports: Vec<&'static Port> = (0..MAX_PORTS).filter_map(|n| {
        let p = hba.ports[n].load(Ordering::Acquire);
        if p == 0 { None } else { Some(unsafe { &*(p as *const Port) }) }
    }).collect();
    for p in ports {
        if hba.irq_on.load(Ordering::Relaxed) { p.w(PX_IE, IE_WANTED); }
        probe_device(p, p.r(PX_SIG));
    }
    alog!("ahci{}: ready in {} ms, {} device(s), interrupt: {}", index, ms_since(t_all), found, *hba.irq_mode.lock());
}

/// One MSI vector, else the INTx line where its routing is known, else polling.
fn arm_irq(hba: &'static Hba) {
    if !IRQ_OK.load(Ordering::Relaxed) || hba.index >= MAX_HBAS {
        *hba.irq_mode.lock() = "polled (ahci.irq=0)";
        return;
    }
    IRQ_TAB[hba.index].store(hba as *const Hba as usize, Ordering::Release);
    // Nothing may be pending when the handler goes live.
    wr(hba.regs + HBA_IS, u32::MAX);
    let f = hba.func;
    let (h, mode) = match irq::request_msi(f, ahci_irq, hba.index) {
        Ok(h) => (Some(h), "MSI"),
        Err(_) => match f.intx_line() {
            Some(line) => match irq::request_irq(irq::IrqSource::Line(line), ahci_irq, hba.index) {
                Ok(h) => {
                    f.write16(0x04, f.read16(0x04) & !crate::kenv::pci::PCI_CMD_INTX_DISABLE);
                    (Some(h), "INTx")
                }
                Err(_) => (None, "polled (no MSI, INTx line refused)"),
            },
            None => (None, "polled (no MSI, INTx routing unknown)"),
        },
    };
    *hba.irq_mode.lock() = mode;
    if let Some(h) = h {
        *hba.irq_handle.lock() = Some(h);
        hba.irq_on.store(true, Ordering::Release);
        wr(hba.regs + HBA_GHC, rd(hba.regs + HBA_GHC) | GHC_IE);
    } else {
        IRQ_TAB[hba.index].store(0, Ordering::Release);
    }
}

// ── Public entry points ──────────────────────────────────────────────────────

/// Probe every AHCI HBA and register its disks; returns the number of HBAs in use. Task context,
/// after the block registry is up.
pub fn init(cmdline: &str) -> usize {
    parse_cmdline(cmdline);
    let devs = crate::kenv::pci::find_by_class(0x01, 0x06, 0x01);
    if devs.is_empty() { return 0; }
    if DISABLED.load(Ordering::Relaxed) {
        alog!("{} HBA(s) present; driver disabled by ahci.disable=1", devs.len());
        return 0;
    }
    for (i, d) in devs.iter().enumerate().take(MAX_HBAS) { probe_hba(d, i); }
    if devs.len() > MAX_HBAS { alog!("{} HBA(s) beyond the first {} are not used", devs.len() - MAX_HBAS, MAX_HBAS); }
    let n = HBAS.lock().len();
    if n != 0 { pm::register_sleep(&SLEEP); }
    n
}

fn ports_of(hba: &Hba) -> Vec<&'static Port> {
    (0..MAX_PORTS).filter_map(|n| {
        let p = hba.ports[n].load(Ordering::Acquire);
        if p == 0 { None } else { Some(unsafe { &*(p as *const Port) }) }
    }).collect()
}

// ── Sleep ─────────────────────────────────────────────────────────────────────
//
// The block layer's gate is closed around both hooks and the write caches are flushed. Before the
// sleep every disk gets STANDBY IMMEDIATE (heads parked, cache empty: the drive may lose power) and
// every port is stopped; after it the HBA is reset and set up as at boot, without a new IDENTIFY.
// In between `Port::stopped` is set: a request that got past the gate waits for the resume.

static SLEEP: pm::SleepOps = pm::SleepOps { name: "ahci", phase: pm::pm_phase::BLOCK, suspend, resume };
static ASLEEP: AtomicBool = AtomicBool::new(false);

/// Flush (when the cache is on) and STANDBY IMMEDIATE on every ATA disk.
fn spin_down(why: &str) {
    let disks: Vec<&'static Disk> = match DISKS.try_lock() { Some(d) => d.clone(), None => return };
    for d in disks {
        if d.atapi || d.port.dead.load(Ordering::Acquire) || d.port.stopped.load(Ordering::Acquire) { continue; }
        let f = d.flush();
        let s = d.simple(Cmd { tries: 1, timeout_ns: 10_000_000_000, ..Cmd::new(ATA_STANDBY_IMMEDIATE) });
        alog!("ahci{} port {}: {}: flush {}, standby {}; {} commands, {} errors, {} port resets since boot", d.port.hba.index, d.port.num, why,
            if f.is_ok() { "ok" } else { "FAILED" }, if s.is_ok() { "ok" } else { "FAILED" },
            d.port.cmds.load(Ordering::Relaxed), d.port.errors.load(Ordering::Relaxed), d.port.resets.load(Ordering::Relaxed));
    }
}

/// Stop every port and the HBA's interrupt ([`Port::halt`]).
fn halt_all(for_good: bool, irqsafe: bool) -> Vec<String> {
    let mut out = Vec::new();
    let hbas: Vec<&'static Hba> = match HBAS.try_lock() { Some(h) => h.clone(), None => return out };
    for h in hbas {
        let t = now();
        let ghc = rd(h.regs + HBA_GHC);
        if ghc == u32::MAX {
            // Gone from the bus. (Not at kexec: that takes no lock.)
            if !irqsafe { for p in ports_of(h) { p.give_up(); } }
            out.push(alloc::format!("ahci{}: registers read all-ones; skipped", h.index));
            continue;
        }
        wr(h.regs + HBA_GHC, ghc & !GHC_IE);
        let (mut n, mut bad) = (0, 0);
        for p in ports_of(h) {
            n += 1;
            if !p.halt(for_good, irqsafe) { bad += 1; }
        }
        out.push(alloc::format!("ahci{}: {} port(s) stopped in {} us{}", h.index, n, now().saturating_sub(t) / 1000,
            if bad != 0 { alloc::format!(", {} STILL RUNNING", bad) } else { String::new() }));
    }
    out
}

fn suspend() -> Result<&'static str, &'static str> {
    if ASLEEP.swap(true, Ordering::SeqCst) { return Ok("asleep already"); }
    spin_down("sleep");
    for l in halt_all(false, false) { alog!("{}", l); }
    Ok("ports stopped")
}

fn resume() -> Result<&'static str, &'static str> {
    if !ASLEEP.swap(false, Ordering::SeqCst) { return Ok("nothing was asleep"); }
    let cx = Ctx::here(false);
    let hbas: Vec<&'static Hba> = HBAS.lock().clone();
    let mut bad = false;
    for h in hbas {
        let t = now();
        let ports = ports_of(h);
        if let Err(why) = hba_reset(h.regs, &h.fw, cx) {
            alog!("ahci{}: after the sleep: {}; its disks are out of use", h.index, why);
            for p in ports { p.give_up(); }
            bad = true;
            continue;
        }
        for p in &ports {
            if p.dead.load(Ordering::Acquire) { p.give_up(); continue; }
            let ok = port_prepare(p.regs, p.page_phys, cx)
                && wait_for(cx, LINK_MS, || p.link_up())
                && { p.w(PX_SERR, u32::MAX); wait_for(cx, READY_MS.load(Ordering::Relaxed), || { let v = p.r(PX_TFD); v != u32::MAX && v & (TFD_BSY | TFD_DRQ) == 0 }) };
            let mut why = "no device";
            let ok = ok && {
                p.w(PX_SERR, u32::MAX);
                p.w(PX_IS, u32::MAX);
                let atapi = DISKS.lock().iter().any(|d| core::ptr::eq(d.port, *p) && d.atapi);
                p.start_engine(if atapi { CMD_ATAPI } else { 0 });
                p.same_disk(cx).map_err(|w| why = w).is_ok()
            };
            if ok {
                if h.irq_on.load(Ordering::Relaxed) { p.w(PX_IE, IE_WANTED); }
            } else {
                alog!("ahci{} port {}: {} after the sleep (SSTS {:#x} TFD {:#x}); port marked dead", h.index, p.num, why, p.r(PX_SSTS), p.r(PX_TFD));
                p.dead.store(true, Ordering::Release);
                bad = true;
            }
            p.is_acc.store(0, Ordering::SeqCst);
            p.err.store(false, Ordering::SeqCst);
            p.stopped.store(false, Ordering::Release);
            p.notify_all();
        }
        wr(h.regs + HBA_IS, u32::MAX);
        if h.irq_on.load(Ordering::Relaxed) { wr(h.regs + HBA_GHC, rd(h.regs + HBA_GHC) | GHC_IE); }
        alog!("ahci{}: set up again after the sleep in {} ms", h.index, ms_since(t));
    }
    if bad { Err("a disk does not come back; it is out of use") } else { Ok("set up again") }
}

/// Power-off and restart, after the file systems are synced: empty the drives' caches, park them
/// (STANDBY IMMEDIATE) and stop the ports.
pub fn shutdown_all() {
    if HBAS.try_lock().map_or(true, |h| h.is_empty()) { return; }
    if ASLEEP.load(Ordering::SeqCst) { return; }
    spin_down("shutdown");
    for l in halt_all(true, false) { alog!("{}", l); }
}

/// kexec only, after the last disk write, interrupts off: every port's engine and FIS receive
/// stopped and the HBA's interrupt off, so the next kernel finds no DMA into memory it reuses.
/// `try_lock` only. One line per HBA.
pub fn kexec_disable() -> Vec<String> { halt_all(true, true) }

/// Module unload (the disks were taken back by the registry before): ports stopped, the interrupt
/// given back, the DMA memory freed, everything forgotten so that a reload probes from scratch.
pub fn unload() {
    DISKS_REGISTERED.store(0, Ordering::Relaxed);
    let _ = halt_all(true, false);
    let hbas: Vec<&'static Hba> = HBAS.lock().drain(..).collect();
    DISKS.lock().clear();
    for h in hbas {
        if h.index < MAX_HBAS { IRQ_TAB[h.index].store(0, Ordering::Release); }
        if let Some(ih) = h.irq_handle.lock().take() { irq::free_irq(ih); }
        h.irq_on.store(false, Ordering::Release);
        for p in ports_of(h) {
            h.ports[p.num].store(0, Ordering::Release);
            // Memory goes back only when the HBA no longer uses it.
            if p.r(PX_CMD) & (CMD_ST | CMD_CR | CMD_FRE | CMD_FR) != 0 { continue; }
            for l in p.lanes.iter().take(LANES - 1) {
                if let Some(m) = l.mem.try_lock_nowait() {
                    if m.cap == MAX_IO_BYTES { mm::buddy::free(m.buf_phys, BUF_ORDER); }
                }
            }
            mm::buddy::free(p.page_phys, 0);
        }
    }
}
