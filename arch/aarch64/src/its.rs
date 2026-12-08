//! GICv3 Interrupt Translation Service: LPIs and MSI/MSI-X delivery.
//!
//! A PCI function signals an MSI by writing its EventID to `GITS_TRANSLATER`
//! (ITS base + 0x10040). The ITS looks the (DeviceID, EventID) pair up in the
//! device's interrupt translation table (ITT), finds the LPI INTID and the
//! collection (= target redistributor) and sets the LPI pending there; the CPU
//! then takes it as an ordinary IRQ whose INTID is >= 8192.
//!
//! # Scope
//!
//! * One ITS (the first discovered), one collection (ICID 0) that targets the
//!   boot CPU's redistributor, so every LPI is delivered to the BSP. LPIs are
//!   enabled on that single redistributor; the other CPUs never see them.
//! * `LPI_COUNT` LPIs (8192..8192+LPI_COUNT) with a flat LPI configuration
//!   table of 8 KiB (IDbits = 13) and a 64 KiB pending table.
//! * Device table: flat, DeviceID range limited to 16 bits (`MAX_DEVID_BITS`);
//!   a larger DeviceID (e.g. an IORT output offset) is refused and the driver
//!   falls back to INTx / polling. Two-level (Indirect) device tables are not
//!   implemented. Collection table: one page.
//! * Commands are issued synchronously (CWRITER, then wait for CREADR), under
//!   a spin lock with IRQs masked. The queue is 4 KiB (128 commands).
//! * DeviceID = PCI RID (`bus << 8 | dev << 3 | func`) unless an IORT ID
//!   mapping was installed with [`set_rid_map`].
//! * The table memory is cleaned to the point of coherency after every CPU
//!   write, so an ITS that is not cache coherent also works.
//!
//! `gic.its=0` on the kernel command line leaves the ITS alone (INTx stays).
//! A kernel entered by kexec finds the previous kernel's ITS/LPI state;
//! [`quiesce`] turns it off on the way out and [`init`] refuses to proceed if
//! the redistributor still has LPIs enabled (the pre-existing tables cannot be
//! trusted), in which case drivers keep INTx.

use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use leandros_lib::mmio::{MmioRd, MmioWr};
use sched::ksync::KSpinLock;

use super::gic::{self, gicr_r32, gicr_r64, gicr_w32, gicr_w64};

const GITS_CTLR: usize = 0x0000;
const GITS_TYPER: usize = 0x0008;
const GITS_CBASER: usize = 0x0080;
const GITS_CWRITER: usize = 0x0088;
const GITS_CREADR: usize = 0x0090;
const GITS_BASER: usize = 0x0100;
/// Offset of GITS_TRANSLATER from the ITS base (frame 1 + 0x40).
const TRANSLATER: u64 = 0x1_0040;

const GICR_CTLR: usize = 0x000;
const GICR_PROPBASER: usize = 0x070;
const GICR_PENDBASER: usize = 0x078;

/// First LPI INTID.
pub const LPI_BASE: u32 = 8192;
/// LPIs this kernel hands out.
pub const LPI_COUNT: usize = 256;
/// GICR_PROPBASER.IDbits: INTIDs up to 2^(IDBITS+1)-1.
const IDBITS: u64 = 13;
const CONF_BYTES: usize = 8192; // 2^(IDBITS+1) - 8192
const PEND_ORDER: usize = 4; // 64 KiB, the PENDBASER alignment
const CMDQ_BYTES: usize = 65536; // Linux's size (ITS_CMD_QUEUE_SZ = 64K)
const MAX_DEVID_BITS: u32 = 16;
const MAX_DEVS: usize = 16;
/// EventIDs per device (the ITT is sized for this many).
const EVENTS_PER_DEV: u32 = 32;
const LPI_PRIORITY: u8 = 0xA0;
/// First sweep-diagnostic LPI (`drivers::irq::STRAY_BASE`).
const SWEEP_BASE: u32 = LPI_BASE + 1024;

const MAX_ITS: usize = 4;
const MAX_MAP: usize = 8;

static ACPI_BASES: [AtomicU64; MAX_ITS] = [const { AtomicU64::new(0) }; MAX_ITS];
static ACPI_IDS: [AtomicU32; MAX_ITS] = [const { AtomicU32::new(u32::MAX) }; MAX_ITS];
static IORT_ITS_ID: AtomicU32 = AtomicU32::new(u32::MAX);
static READY: AtomicBool = AtomicBool::new(false);
static TRANSLATER_PA: AtomicU64 = AtomicU64::new(0);
/// Virtual base of the redistributor with LPIs enabled (for `quiesce`).
static PEND_VA: AtomicUsize = AtomicUsize::new(0);
static LPI_RD: AtomicUsize = AtomicUsize::new(0);
/// ITS control frame VA (for `quiesce`).
static ITS_VA: AtomicUsize = AtomicUsize::new(0);
/// IORT ID mappings: (input base, count, output base).
static MAP: KSpinLock<([(u32, u32, u32); MAX_MAP], usize)> = KSpinLock::new(([(0, 0, 0); MAX_MAP], 0));

#[derive(Clone, Copy)]
struct Dev {
    devid: u32,
    used: bool,
    itt_phys: usize,
    /// Allocated EventIDs.
    events: u32,
}

struct State {
    base: usize,
    cmd: usize,
    cmd_phys: usize,
    wr: usize,
    conf: usize,
    /// Second LPI configuration table mirrored by `probe` (its.diag2 only; 0 = none).
    alt: usize,
    /// GICR_TYPER-derived RDbase field for MAPC / SYNC (collection 0, the BSP).
    rdbase: u64,
    /// GITS_TYPER.PTA: RDbase is a redistributor physical address (>> 16) rather than a processor number.
    pta: bool,
    /// Per CPU index: RDbase of its collection (ICID = cpu index) once `ensure_cpu` mapped it, with bit
    /// 63 set as the "mapped" mark; collection 0 is the BSP.
    coll: [u64; crate::smp::MAX_CPUS],
    /// LPI index -> ICID of its collection (for the SYNC after a DISCARD).
    lpi_icid: [u8; LPI_COUNT],
    itt_esz: usize,
    devid_max: u32,
    devs: [Dev; MAX_DEVS],
    lpis: [u64; LPI_COUNT / 64],
    /// LPI index -> (device slot, EventID).
    owner: [(u8, u8); LPI_COUNT],
}

/// LPIs the GIC supports above `LPI_BASE`: GICD_TYPER.num_LPIs (bits 15:11, 2^(n+1)) when non-zero,
/// else all of ours. Graviton (Nitro) reports 128; an LPI beyond that is never delivered.
static LPI_LIMIT: AtomicUsize = AtomicUsize::new(LPI_COUNT);

static ST: KSpinLock<Option<State>> = KSpinLock::new(None);

/// Record the ITS bases the firmware's MADT listed (ACPI path).
pub fn set_acpi_bases(b: &[u64], ids: &[u32]) {
    for (i, &v) in b.iter().take(MAX_ITS).enumerate() {
        ACPI_BASES[i].store(v, Ordering::Relaxed);
        ACPI_IDS[i].store(ids.get(i).copied().unwrap_or(u32::MAX), Ordering::Relaxed);
    }
}

/// ITS identifier the IORT ITS group of the PCI root complex names.
pub fn set_iort_its_id(id: u32) { IORT_ITS_ID.store(id, Ordering::Relaxed); }

/// The ITS frame the PCI root complex's IORT mapping points at (the MADT entry
/// whose `GIC ITS ID` matches the IORT ITS group), else the first one.
pub fn acpi_pick() -> u64 {
    let want = IORT_ITS_ID.load(Ordering::Relaxed);
    if want != u32::MAX {
        for i in 0..MAX_ITS {
            if ACPI_BASES[i].load(Ordering::Relaxed) != 0 && ACPI_IDS[i].load(Ordering::Relaxed) == want {
                return ACPI_BASES[i].load(Ordering::Relaxed);
            }
        }
    }
    acpi_base(0)
}

/// ITS frames recorded by [`set_acpi_bases`] (0 = unused slot).
pub fn acpi_base(i: usize) -> u64 {
    if i < MAX_ITS { ACPI_BASES[i].load(Ordering::Relaxed) } else { 0 }
}

/// Install an IORT PCI-RC ID mapping: RIDs `[input, input+count)` become
/// DeviceIDs `output + (rid - input)`. Without any mapping DeviceID = RID.
pub fn set_rid_map(input: u32, count: u32, output: u32) {
    let mut g = MAP.lock();
    let n = g.1;
    if n < MAX_MAP { g.0[n] = (input, count, output); g.1 = n + 1; }
}

fn devid_for_rid(rid: u32) -> u32 {
    let g = MAP.lock();
    if g.1 == 0 { return rid; }
    for i in 0..g.1 {
        let (inp, cnt, out) = g.0[i];
        if rid >= inp && rid - inp < cnt { return out + (rid - inp); }
    }
    u32::MAX
}

fn say(s: &str) { crate::uart::serial_print_str(s); }
fn hex(v: usize) { crate::uart::print_hex(v); }

/// Clean `len` bytes at `va` to the point of coherency.
unsafe fn clean(va: usize, len: usize) {
    let mut p = va & !63;
    let end = va + len;
    while p < end {
        core::arch::asm!("dc cvac, {}", in(reg) p, options(nostack));
        p += 64;
    }
    core::arch::asm!("dsb sy", options(nostack));
}

fn alloc_zeroed(order: usize) -> Option<(usize, usize)> {
    let pa = mm::buddy::alloc(order)?;
    let va = mm::phys_to_virt(pa);
    unsafe {
        core::ptr::write_bytes(va as *mut u8, 0, 4096 << order);
        clean(va, 4096 << order);
    }
    Some((pa, va))
}

fn order_for(bytes: usize) -> usize {
    let mut o = 0;
    while (4096usize << o) < bytes { o += 1; }
    o
}

unsafe fn r32(b: usize, off: usize) -> u32 { ((b + off) as *const u32).mmio_read() }
unsafe fn w32(b: usize, off: usize, v: u32) { ((b + off) as *mut u32).mmio_write(v) }
unsafe fn r64(b: usize, off: usize) -> u64 { ((b + off) as *const u64).mmio_read() }
unsafe fn w64(b: usize, off: usize, v: u64) { ((b + off) as *mut u64).mmio_write(v) }

/// Wait until GITS_CTLR.Quiescent.
unsafe fn wait_quiescent(b: usize) -> bool {
    for _ in 0..2_000_000 {
        if r32(b, GITS_CTLR) & (1 << 31) != 0 { return true; }
    }
    false
}

/// Two-level (GITS_BASER.Indirect) Device table state: L1 table VA, page size, entry size.
static DEV_L1: AtomicUsize = AtomicUsize::new(0);
static DEV_PSIZE: AtomicUsize = AtomicUsize::new(0);
static DEV_ESZ: AtomicUsize = AtomicUsize::new(0);

/// Indirect Device table: make sure the L2 page covering `devid` exists and is
/// linked from L1 (valid bit 63). No-op for a flat table.
unsafe fn ensure_l2(devid: u32) -> bool {
    let l1 = DEV_L1.load(Ordering::Acquire);
    if l1 == 0 { return true; }
    let (psize, esz) = (DEV_PSIZE.load(Ordering::Relaxed), DEV_ESZ.load(Ordering::Relaxed));
    let idx = devid as usize / (psize / esz);
    let ent = (l1 + idx * 8) as *mut u64;
    if ent.read_volatile() >> 63 != 0 { return true; }
    let Some((pa, _)) = alloc_zeroed(order_for(psize)) else { say("[ITS] L2 alloc failed\n"); return false; };
    ent.write_volatile((1u64 << 63) | (pa as u64 & 0x0000_FFFF_FFFF_F000));
    clean(ent as usize, 8);
    true
}

/// Program one GITS_BASER for `Devices` (type 1) or `Collections` (type 4).
unsafe fn setup_baser(b: usize, idx: usize, typer: u64, devbits: u32) -> bool {
    let off = GITS_BASER + idx * 8;
    let v = r64(b, off);
    let ty = (v >> 56) & 7;
    if ty != 1 && ty != 4 { return true; } // unused / vPE tables: leave alone
    let esz = (((v >> 48) & 0x1F) + 1) as usize;
    let bytes = if ty == 1 { esz << devbits } else { 4096 };
        w64(b, off, 0);
    // Linux asks for 64 KiB first and falls back to what sticks.
    w64(b, off, 2u64 << 8);
    let psz_code = (r64(b, off) >> 8) & 3;
    let psize: usize = match psz_code { 0 => 4096, 1 => 16384, _ => 65536 };
    // Collections: 64 KiB flat like Linux. Devices: indirect when the flat table
    // would exceed two pages and the ITS lets the Indirect bit stick (Linux).
    let mut bytes = if ty == 4 { 65536 } else { bytes };
    let mut indirect = false;
    if ty == 1 && bytes > 2 * psize && (v >> 62) & 1 == 0 {
        // Indirect is read-only 0 when unsupported; probe by writing it.
        w64(b, off, (psz_code << 8) | (1u64 << 62));
        indirect = (r64(b, off) >> 62) & 1 != 0;
        w64(b, off, psz_code << 8);
    } else if ty == 1 && (v >> 62) & 1 != 0 {
        indirect = bytes > 2 * psize;
    }
    if indirect {
        let nl1 = (bytes + psize - 1) / psize;
        bytes = nl1 * 8;
    }
    let order = order_for(bytes.max(psize));
    let pages = (4096usize << order) / psize;
    if pages > 256 { say("[ITS] table too large for BASER\n"); return false; }
    let Some((pa, va)) = alloc_zeroed(order) else { say("[ITS] table alloc failed\n"); return false; };
    let mut val = (1u64 << 63) | (7 << 59) | (1 << 10) | (psz_code << 8) | (pages as u64 - 1)
        | (pa as u64 & 0x0000_FFFF_FFFF_F000) | ((indirect as u64) << 62);
    w64(b, off, val);
    if indirect && (r64(b, off) >> 62) & 1 == 0 { say("[ITS] Indirect did not stick\n"); return false; }
    if indirect {
        DEV_PSIZE.store(psize, Ordering::Relaxed);
        DEV_ESZ.store(esz, Ordering::Relaxed);
        DEV_L1.store(va, Ordering::Release);
    }
    if (r64(b, off) >> 10) & 3 == 0 {
        // Non-shareable ITS: non-cacheable table attributes.
        val = (val & !(7 << 59) & !(3 << 10)) | (1 << 59);
        w64(b, off, val);
    }
    let _ = typer;
    say("[ITS] BASER"); hex(idx); say(" type="); hex(ty as usize); say(" esz="); hex(esz);
    say(" psz="); hex(psize); say(" bytes="); hex(bytes); say(" indirect="); hex(indirect as usize);
    say(" -> "); hex(r64(b, off) as usize); say("\n");
    r64(b, off) >> 63 != 0
}

/// Bring up the ITS at physical `its_pa` and enable LPIs on this CPU's
/// redistributor. Run once, on the boot CPU, after the allocator and the
/// kernel VA window exist. Returns true when MSI delivery is usable.
pub fn init(its_pa: u64) -> bool {
    if its_pa == 0 { return false; }
    unsafe { init_inner(its_pa) }
}

unsafe fn init_inner(its_pa: u64) -> bool {
    if !gic::is_v3() { return false; }
    let Some(b) = mm::kva::ioremap(its_pa, 0x2_0000, mm::kva::CacheMode::Uncached) else {
        say("[ITS] ioremap failed\n");
        return false;
    };
    let typer = r64(b, GITS_TYPER);
    let itt_esz = (((typer >> 4) & 0xF) + 1) as usize;
    let devbits = (((typer >> 13) & 0x1F) + 1) as u32;
    let pta = typer & (1 << 19) != 0;
    say("[ITS] base="); hex(its_pa as usize);
    say(" typer="); hex(typer as usize);
    say(" devbits="); hex(devbits as usize);
    say(" itt_esz="); hex(itt_esz);
    say(if pta { " pta=1\n" } else { " pta=0\n" });
    let devbits = devbits.min(MAX_DEVID_BITS);
    let numlpis = 1usize << (((gic::gicd_r32(0x4) >> 11) & 0x1F) + 1);
    let numlpis = if (gic::gicd_r32(0x4) >> 11) & 0x1F != 0 { numlpis } else { LPI_COUNT };
    LPI_LIMIT.store(numlpis.min(LPI_COUNT), Ordering::Relaxed);
    say("[ITS] GICD_TYPER num_LPIs="); hex(numlpis); say(" usable LPIs="); hex(LPI_LIMIT.load(Ordering::Relaxed)); say("\n");

    // Redistributor of this CPU: LPIs off before we start.
    let Some(rd) = gic::own_redistributor() else { say("[ITS] no redistributor\n"); return false; };
    if gicr_r32(rd, GICR_CTLR) & 1 != 0 {
        gicr_w32(rd, GICR_CTLR, gicr_r32(rd, GICR_CTLR) & !1);
        gic::gicr_wait_rwp(rd);
        if gicr_r32(rd, GICR_CTLR) & 1 != 0 {
            say("[ITS] LPIs already enabled by a previous kernel; ITS not used\n");
            return false;
        }
    }

    // ITS off while its tables move.
    if r32(b, GITS_CTLR) & 1 != 0 {
        w32(b, GITS_CTLR, r32(b, GITS_CTLR) & !1);
    }
    if !wait_quiescent(b) { say("[ITS] never quiescent\n"); return false; }
    for i in 0..8 {
        if !setup_baser(b, i, typer, devbits) { return false; }
    }

    // Command queue.
    let Some((cq_pa, cq_va)) = alloc_zeroed(order_for(CMDQ_BYTES)) else { return false; };
    let mut cb = (1u64 << 63) | (7 << 59) | (1 << 10) | (cq_pa as u64 & 0x000F_FFFF_FFFF_F000) | ((CMDQ_BYTES / 4096) as u64 - 1);
    say("[ITS] cmdq bytes="); hex(CMDQ_BYTES); say("\n");
    w64(b, GITS_CBASER, cb);
    if (r64(b, GITS_CBASER) >> 10) & 3 == 0 {
        cb = (cb & !(7 << 59) & !(3 << 10)) | (1 << 59);
        w64(b, GITS_CBASER, cb);
    }
    w64(b, GITS_CWRITER, 0);
    say("[ITS] CBASER="); hex(r64(b, GITS_CBASER) as usize); say("\n");

    // LPI tables for this redistributor.
    let Some((conf_pa, conf_va)) = alloc_zeroed(order_for(CONF_BYTES)) else { return false; };
    let Some((pend_pa, _)) = alloc_zeroed(PEND_ORDER) else { return false; };
    for i in 0..LPI_COUNT {
        ((conf_va + i) as *mut u8).write_volatile((LPI_PRIORITY & 0xFC) | 2); // disabled, RES1 bit
    }
    clean(conf_va, CONF_BYTES);
    let mut prop = (conf_pa as u64 & 0x000F_FFFF_FFFF_F000) | IDBITS | (7 << 7) | (1 << 10);
    gicr_w64(rd, GICR_PROPBASER, prop);
    if (gicr_r64(rd, GICR_PROPBASER) >> 10) & 3 == 0 {
        prop = (prop & !(7 << 7) & !(3 << 10)) | (1 << 7);
        gicr_w64(rd, GICR_PROPBASER, prop);
    }
    let mut pend = (pend_pa as u64 & 0x000F_FFFF_FFFF_0000) | (7 << 7) | (1 << 10) | (1 << 62);
    gicr_w64(rd, GICR_PENDBASER, pend);
    if (gicr_r64(rd, GICR_PENDBASER) >> 10) & 3 == 0 {
        pend = (pend & !(7 << 7) & !(3 << 10)) | (1 << 7);
        gicr_w64(rd, GICR_PENDBASER, pend);
    }
    say("[ITS] PROPBASER="); hex(gicr_r64(rd, GICR_PROPBASER) as usize);
    say(" PENDBASER="); hex(gicr_r64(rd, GICR_PENDBASER) as usize);
    say(" GICR_TYPER="); hex(gicr_r64(rd, 0x008) as usize); say("\n");
    gicr_w32(rd, GICR_CTLR, gicr_r32(rd, GICR_CTLR) | 1);
    gic::gicr_wait_rwp(rd);
    say("[ITS] GICR_CTLR="); hex(gicr_r32(rd, GICR_CTLR) as usize);
    say(" GICD_CTLR="); hex(gic::gicd_ctlr_for_log() as usize); say("\n");
    LPI_RD.store(rd, Ordering::Release);
    PEND_VA.store(mm::phys_to_virt(pend_pa), Ordering::Release);

    // RDbase field of MAPC / SYNC.
    let rdbase = if pta {
        (mm::virt_to_phys(rd) as u64) >> 16
    } else {
        (gicr_r64(rd, 0x008) >> 8) & 0xFFFF
    };

    w32(b, GITS_CTLR, r32(b, GITS_CTLR) | 1);

    let mut st = State {
        base: b, cmd: cq_va, cmd_phys: cq_pa, wr: 0, conf: conf_va, alt: 0, rdbase, pta, coll: [0; crate::smp::MAX_CPUS], lpi_icid: [0; LPI_COUNT], itt_esz,
        devid_max: (1u32 << devbits) - 1,
        devs: [Dev { devid: 0, used: false, itt_phys: 0, events: 0 }; MAX_DEVS],
        lpis: [0; LPI_COUNT / 64],
        owner: [(0, 0); LPI_COUNT],
    };
    let ok = cmd_mapc(&mut st, 0, true) && cmd_sync(&mut st);
    if !ok {
        say("[ITS] collection map failed; ITS not used\n");
        w32(b, GITS_CTLR, r32(b, GITS_CTLR) & !1);
        return false;
    }
    ITS_VA.store(b, Ordering::Release);
    TRANSLATER_PA.store(its_pa + TRANSLATER, Ordering::Release);
    let _ = st.cmd_phys;
    *ST.lock() = Some(st);
    READY.store(true, Ordering::Release);
    say("[ITS] ready: LPIs "); hex(LPI_BASE as usize); say("+"); hex(LPI_COUNT);
    say(" collection 0 -> redistributor RDbase="); hex(rdbase as usize); say("\n");
    let ok = selftest();
    SELFTEST_OK.store(ok, Ordering::Relaxed);
    if !ok && !DIAG.load(Ordering::Relaxed) {
        say("[ITS] selftest failed: ITS not used (interrupts would never arrive; drivers poll). gic.its.force=1 keeps it\n");
        quiesce();
        return false;
    }
    true
}

/// Diagnostic mode (`its.lab=1`, `its.sweep=1`, `gic.its.force=1`): keep the ITS
/// enabled even when its INT selftest fails.
static DIAG: AtomicBool = AtomicBool::new(false);
static SELFTEST_OK: AtomicBool = AtomicBool::new(false);

/// After the diagnostics (which need a live ITS): a failed selftest still turns
/// the ITS off, unless `force` (`gic.its.force=1`), so drivers poll instead of
/// waiting for interrupts that never arrive.
pub fn gate(force: bool) {
    if available() && !force && !SELFTEST_OK.load(Ordering::Relaxed) {
        say("[ITS] selftest failed: ITS not used (interrupts would never arrive; drivers poll)\\n");
        quiesce();
    }
}
pub fn set_diag(on: bool) { DIAG.store(on, Ordering::Relaxed); }

/// Diagnostic (`its.sweep=1`): map EventIDs 0 and 1 of DeviceIDs
/// `first..first+n` to LPIs `STRAY_BASE + (devid-first)*2 + event` (counted by
/// `drivers::irq`, owned by no driver). If a device's MSI arrives under a
/// DeviceID other than the one the IORT says, one of these fires.
pub fn sweep(first: u32, n: u32) {
    let mut g = ST.lock();
    let Some(st) = g.as_mut() else { return };
    let mut done = 0u32;
    for d in first..first + n {
        if d > st.devid_max { break; }
        let Some((itt_pa, _)) = alloc_zeroed(0) else { break };
        let mut ok = unsafe { cmd_mapd(st, d, itt_pa, 4, true) };
        for ev in 0..2u32 {
            let lpi = SWEEP_BASE + (d - first) * 2 + ev;
            if !ok { break; }
            ok = unsafe { cmd_mapti(st, d, ev, lpi) };
            if ok {
                unsafe {
                    let c = st.conf + (lpi - LPI_BASE) as usize;
                    (c as *mut u8).write_volatile((LPI_PRIORITY & 0xFC) | 2 | 1);
                    clean(c, 1);
                    ok = cmd_inv(st, d, ev);
                }
            }
        }
        if !ok { break; }
        done += 1;
    }
    let _ = unsafe { cmd_sync(st) };
    say("[ITS] sweep: devids "); hex(first as usize); say("+"); hex(done as usize);
    say(" mapped, LPIs "); hex(SWEEP_BASE as usize); say("..\n");
}

/// ICC_HPPIR1_EL1: highest priority pending Group 1 INTID.
unsafe fn hppir1() -> u32 {
    let v: u64;
    core::arch::asm!("mrs {}, S3_0_C12_C12_2", out(reg) v, options(nomem, nostack));
    (v & 0xFF_FFFF) as u32
}

/// Park / restore this redistributor's SGI+PPI enables (the virtual timer PPI
/// is usually pending and outranks a test LPI in HPPIR).
unsafe fn park_ppis() -> u32 {
    let rd = LPI_RD.load(Ordering::Acquire);
    let sgi = rd + 0x1_0000;
    let en0 = gicr_r32(sgi, 0x100);
    gicr_w32(sgi, 0x180, 0xFFFF_FFFF);
    gic::gicr_wait_rwp(rd);
    en0
}
unsafe fn unpark_ppis(en0: u32) {
    let rd = LPI_RD.load(Ordering::Acquire);
    gicr_w32(rd + 0x1_0000, 0x100, en0);
    gic::gicr_wait_rwp(rd);
}

/// One INT probe: map (devid, event) -> `lpi` in collection `icid` (MAPTI, or
/// MAPI with event == lpi when `mapi`), enable the LPI with `prio`, invalidate
/// (`inv`: 0 = INV, 1 = INVALL, 2 = nothing), raise it with the INT command and
/// report whether it arrived: `irq` false = visible in ICC_HPPIR1_EL1 with IRQs
/// masked, true = taken as a real interrupt (IRQs unmasked, counted by
/// `drivers::irq` for LPIs in the sweep range). PPIs must be parked by the caller.
unsafe fn probe(st: &mut State, devid: u32, event: u32, lpi: u32, prio: u8, inv: u8, icid: u64,
                spins: u32, irq: bool, ittbits: u64, mapi: bool) -> bool {
    let bytes = ((1usize << (ittbits + 1)) * st.itt_esz).max(256);
    let Some((itt_pa, _)) = alloc_zeroed(order_for(bytes)) else { return false };
    let idx = (lpi - LPI_BASE) as usize;
    if icid != 0 { let rd = st.rdbase; let _ = submit(st, [0x09, 0, icid | (rd << 16) | (1u64 << 63), 0]); }
    let mut ok = cmd_mapd(st, devid, itt_pa, ittbits, true) && cmd_sync(st)
        && if mapi { submit(st, [0x0B | ((devid as u64) << 32), event as u64, icid, 0]) }
           else { submit(st, [0x0A | ((devid as u64) << 32), event as u64 | ((lpi as u64) << 32), icid, 0]) };
    let c = st.conf + idx;
    (c as *mut u8).write_volatile((prio & 0xFC) | 2 | 1);
    clean(c, 1);
    if st.alt != 0 { let a = st.alt + idx; (a as *mut u8).write_volatile((prio & 0xFC) | 2 | 1); clean(a, 1); }
    if ok {
        ok = match inv {
            0 => cmd_inv(st, devid, event),
            1 => submit(st, [0x0D, 0, icid, 0]),
            _ => true,
        } && cmd_sync(st);
    }
    let mut got = false;
    if ok {
        let before = drivers::irq::stray_count(lpi);
        if irq { core::arch::asm!("msr daifclr, #2", options(nomem, nostack)); }
        ok = submit(st, [0x03 | ((devid as u64) << 32), event as u64, 0, 0]) && cmd_sync(st);
        for _ in 0..spins {
            core::arch::asm!("isb", options(nomem, nostack));
            if irq { if drivers::irq::stray_count(lpi) != before { got = true; break; } }
            else if hppir1() == lpi { got = true; break; }
        }
        if irq { core::arch::asm!("msr daifset, #2", options(nomem, nostack)); }
    }
    let _ = submit(st, [0x04 | ((devid as u64) << 32), event as u64, 0, 0]); // CLEAR
    (c as *mut u8).write_volatile((prio & 0xFC) | 2);
    clean(c, 1);
    if st.alt != 0 { let a = st.alt + idx; (a as *mut u8).write_volatile((prio & 0xFC) | 2); clean(a, 1); }
    let _ = cmd_inv(st, devid, event);
    let _ = cmd_discard(st, devid, event);
    let _ = cmd_mapd(st, devid, itt_pa, ittbits, false);
    if icid != 0 { let rd = st.rdbase; let _ = submit(st, [0x09, 0, icid | (rd << 16), 0]); }
    let _ = cmd_sync(st);
    mm::buddy::free(itt_pa, order_for(bytes));
    ok && got
}

/// LPI the selftest / lab raise as a real interrupt (inside the sweep range so
/// `drivers::irq` counts it without a handler).
const TEST_LPI: u32 = SWEEP_BASE + 4000;

/// ITS selftest: raise a scratch LPI with the INT command (no PCI device
/// involved) and see whether the CPU interface reports it. Separates
/// "ITS -> redistributor -> CPU" (this test) from "device -> ITS" (DeviceID,
/// doorbell address). Returns true when the LPI arrived.
fn selftest() -> bool {
    let mut g = ST.lock();
    let Some(st) = g.as_mut() else { return false };
    // A real DeviceID (the ENA's 0x28, as Linux uses), not the top of the range.
    let devid = 0x28u32.min(st.devid_max);
    let (mut hp, mut ir) = (false, false);
    let daif: u64;
    unsafe {
        core::arch::asm!("mrs {}, daif", out(reg) daif, options(nomem, nostack));
        core::arch::asm!("msr daifset, #2", options(nomem, nostack));
        let en0 = park_ppis();
        hp = probe(st, devid, 0, LPI_BASE + (LPI_LIMIT.load(Ordering::Relaxed) - 1) as u32, LPI_PRIORITY, 0, 0, 4_000_000, false, 4, false);
        ir = probe(st, devid, 0, TEST_LPI, LPI_PRIORITY, 0, 0, 4_000_000, true, 4, false);
        unpark_ppis(en0);
        say("[ITS] selftest: INT devid="); hex(devid as usize);
        say(" hppir="); hex(hp as usize); say(" irq="); hex(ir as usize);
        say(if hp || ir { " -> ITS selftest: LPI delivered\n" } else { " -> ITS selftest: LPI NOT delivered\n" });
        if daif & 0x80 == 0 { core::arch::asm!("msr daifclr, #2", options(nomem, nostack)); }
    }
    hp || ir
}

/// Diagnostic matrix (`its.lab=1`): INT probes over DeviceID, EventID, LPI,
/// priority, invalidation style and collection, one line per variant. Used to
/// find which parameter the emulated ITS on Graviton honours.
pub fn lab() {
    let mut g = ST.lock();
    let Some(st) = g.as_mut() else { return };
    unsafe {
        let (pmr, bpr, igrpen, ctlr, rpr, sre): (u64, u64, u64, u64, u64, u64);
        core::arch::asm!("mrs {}, S3_0_C4_C6_0", out(reg) pmr, options(nomem, nostack));
        core::arch::asm!("mrs {}, S3_0_C12_C12_3", out(reg) bpr, options(nomem, nostack));
        core::arch::asm!("mrs {}, S3_0_C12_C12_7", out(reg) igrpen, options(nomem, nostack));
        core::arch::asm!("mrs {}, S3_0_C12_C12_4", out(reg) ctlr, options(nomem, nostack));
        core::arch::asm!("mrs {}, S3_0_C12_C11_3", out(reg) rpr, options(nomem, nostack));
        core::arch::asm!("mrs {}, S3_0_C12_C12_5", out(reg) sre, options(nomem, nostack));
        say("[ITS] lab: ICC PMR="); hex(pmr as usize); say(" BPR1="); hex(bpr as usize);
        say(" IGRPEN1="); hex(igrpen as usize); say(" CTLR="); hex(ctlr as usize);
        say(" RPR="); hex(rpr as usize); say(" SRE="); hex(sre as usize); say("\n");
    }
    let daif: u64;
    unsafe {
        core::arch::asm!("mrs {}, daif", out(reg) daif, options(nomem, nostack));
        core::arch::asm!("msr daifset, #2", options(nomem, nostack));
        let en0 = park_ppis();
        let mut n = 0u32; let mut hit = 0u32;
        let mut run = |st: &mut State, d: u32, ev: u32, lpi: u32, prio: u8, inv: u8, icid: u64, irq: bool, bits: u64, mapi: bool| {
            let ok = probe(st, d, ev, lpi, prio, inv, icid, if irq { 2_000_000 } else { 200_000 }, irq, bits, mapi);
            n += 1; if ok { hit += 1; }
            say("[ITS] lab: dev="); hex(d as usize); say(" ev="); hex(ev as usize);
            say(" prio="); hex(prio as usize); say(" inv="); hex(inv as usize); say(" icid="); hex(icid as usize);
            say(" irq="); hex(irq as usize); say(" bits="); hex(bits as usize); say(" mapi="); hex(mapi as usize);
            say(if ok { " -> delivered\n" } else { " -> no\n" });
        };
        for &d in &[0x28u32, 0, 0xFFFF] {
            for &irq in &[false, true] {
                let lpi = if irq { TEST_LPI } else { LPI_BASE };
                run(st, d, 0, lpi, 0xA0, 0, 0, irq, 4, false);
                run(st, d, 1, lpi, 0xA0, 1, 0, irq, 4, false);
                run(st, d, 0, lpi, 0xA0, 2, 0, irq, 4, false);
                run(st, d, 0, lpi, 0x00, 0, 0, irq, 4, false);
                run(st, d, 0, lpi, 0xA0, 0, 1, irq, 4, false);
                run(st, d, 0, lpi, 0xA0, 0, 0, irq, 7, false);
                run(st, d, 0, lpi, 0xA0, 0, 0, irq, 10, false);
            }
        }
        run(st, 0x28, TEST_LPI, TEST_LPI, 0xA0, 0, 0, true, 13, true);
        unpark_ppis(en0);
        say("[ITS] lab: "); hex(hit as usize); say("/"); hex(n as usize); say(" variants delivered\n");
        if daif & 0x80 == 0 { core::arch::asm!("msr daifclr, #2", options(nomem, nostack)); }
    }
}

/// Leave the ITS and the redistributor as a fresh boot would find them
/// (kexec): ITS disabled, LPIs off if the redistributor lets us.
pub fn quiesce() {
    if !READY.load(Ordering::Acquire) { return; }
    unsafe {
        let b = ITS_VA.load(Ordering::Acquire);
        if b != 0 {
            w32(b, GITS_CTLR, r32(b, GITS_CTLR) & !1);
            let _ = wait_quiescent(b);
        }
        let rd = LPI_RD.load(Ordering::Acquire);
        if rd != 0 {
            gicr_w32(rd, GICR_CTLR, gicr_r32(rd, GICR_CTLR) & !1);
        }
        for e in PEND_VAS.iter() {
            let r = e.swap(0, Ordering::AcqRel);
            if r != 0 { gicr_w32(r, GICR_CTLR, gicr_r32(r, GICR_CTLR) & !1); }
        }
    }
    READY.store(false, Ordering::Release);
}

/// True once [`init`] succeeded.
pub fn available() -> bool { READY.load(Ordering::Acquire) }

// ── commands ───────────────────────────────────────────────────────────────

unsafe fn submit(st: &mut State, c: [u64; 4]) -> bool {
    let slot = st.cmd + st.wr;
    for (i, v) in c.iter().enumerate() { ((slot + i * 8) as *mut u64).write_volatile(*v); }
    clean(slot, 32);
    st.wr = (st.wr + 32) % CMDQ_BYTES;
    w64(st.base, GITS_CWRITER, st.wr as u64);
    for _ in 0..4_000_000 {
        let rd = r64(st.base, GITS_CREADR);
        if rd & 1 != 0 { say("[ITS] command queue stalled\n"); return false; }
        if (rd & 0xF_FFE0) as usize == st.wr { return true; }
    }
    say("[ITS] command timeout\n");
    false
}

unsafe fn cmd_mapc(st: &mut State, icid: u64, valid: bool) -> bool {
    let rd = st.rdbase;
    submit(st, [0x09, 0, icid | (rd << 16) | ((valid as u64) << 63), 0])
}
unsafe fn cmd_sync(st: &mut State) -> bool {
    let rd = st.rdbase;
    submit(st, [0x05, 0, rd << 16, 0])
}
/// SYNC against the redistributor of collection `icid`.
unsafe fn cmd_sync_icid(st: &mut State, icid: u64) -> bool {
    let rd = if icid == 0 { st.rdbase } else { st.coll[icid as usize] & !(1u64 << 63) };
    submit(st, [0x05, 0, rd << 16, 0])
}
unsafe fn cmd_mapd(st: &mut State, devid: u32, itt_pa: usize, size_bits: u64, valid: bool) -> bool {
    if valid && !ensure_l2(devid) { return false; }
    submit(st, [0x08 | ((devid as u64) << 32), size_bits,
        (itt_pa as u64 & 0x000F_FFFF_FFFF_FF00) | ((valid as u64) << 63), 0])
}
unsafe fn cmd_mapti(st: &mut State, devid: u32, event: u32, lpi: u32) -> bool { cmd_mapti_icid(st, devid, event, lpi, 0) }
unsafe fn cmd_mapti_icid(st: &mut State, devid: u32, event: u32, lpi: u32, icid: u64) -> bool {
    submit(st, [0x0A | ((devid as u64) << 32), event as u64 | ((lpi as u64) << 32), icid, 0])
}

/// Make collection `cpu` (ICID = CPU index) exist and be able to receive LPIs: the CPU's redistributor
/// gets LPIs enabled with the same configuration table as the BSP's and a pending table of its own, then
/// MAPC points the collection at it. CPU 0 is collection 0, mapped at init. Needs the CPU to be up
/// (its redistributor awake, which `gic::init_cpu_interface` does) and a redistributor frame whose
/// GICR_TYPER affinity matches its MPIDR. Idempotent; false = LPIs cannot be delivered to that CPU.
unsafe fn ensure_cpu(st: &mut State, cpu: usize) -> bool {
    if cpu == 0 { return true; }
    if cpu >= crate::smp::MAX_CPUS || cpu > 255 { return false; }
    if st.coll[cpu] & (1u64 << 63) != 0 { return true; }
    let Some(mpidr) = super::smp::mpidr_of(cpu) else { return false; };
    let Some((rd, typer)) = gic::redistributor_of(mpidr) else { return false; };
    // The target must be awake (an AP that has not run init_cpu_interface yet is not).
    if gicr_r32(rd, 0x14) & (1 << 2) != 0 || gicr_r32(rd, 0x14) & (1 << 1) != 0 { return false; }
    let bsp = LPI_RD.load(Ordering::Acquire);
    if bsp == 0 { return false; }
    if gicr_r32(rd, GICR_CTLR) & 1 != 0 {
        gicr_w32(rd, GICR_CTLR, gicr_r32(rd, GICR_CTLR) & !1);
        gic::gicr_wait_rwp(rd);
        if gicr_r32(rd, GICR_CTLR) & 1 != 0 { return false; }
    }
    let Some((pend_pa, _)) = alloc_zeroed(PEND_ORDER) else { return false; };
    gicr_w64(rd, GICR_PROPBASER, gicr_r64(bsp, GICR_PROPBASER));
    // Same attributes the BSP ended up with, zeroed pending table (PTZ).
    let bp = gicr_r64(bsp, GICR_PENDBASER) & !0x000F_FFFF_FFFF_0000 & !(1 << 62);
    gicr_w64(rd, GICR_PENDBASER, bp | (pend_pa as u64 & 0x000F_FFFF_FFFF_0000) | (1 << 62));
    gicr_w32(rd, GICR_CTLR, gicr_r32(rd, GICR_CTLR) | 1);
    gic::gicr_wait_rwp(rd);
    if gicr_r32(rd, GICR_CTLR) & 1 == 0 { return false; }
    let rdbase = if st.pta { (mm::virt_to_phys(rd) as u64) >> 16 } else { (typer >> 8) & 0xFFFF };
    st.coll[cpu] = rdbase | (1u64 << 63);
    let ok = submit(st, [0x09, 0, cpu as u64 | (rdbase << 16) | (1u64 << 63), 0]) && cmd_sync_icid(st, cpu as u64);
    if !ok {
        st.coll[cpu] = 0;
        gicr_w32(rd, GICR_CTLR, gicr_r32(rd, GICR_CTLR) & !1);
        return false;
    }
    PEND_VAS[cpu].store(rd, Ordering::Release);
    say("[ITS] collection "); hex(cpu); say(" -> redistributor RDbase="); hex(rdbase as usize); say(", LPIs enabled\n");
    true
}

/// Redistributor VAs `ensure_cpu` enabled LPIs on (for `quiesce`); 0 = none.
static PEND_VAS: [AtomicUsize; crate::smp::MAX_CPUS] = [const { AtomicUsize::new(0) }; crate::smp::MAX_CPUS];
unsafe fn cmd_inv(st: &mut State, devid: u32, event: u32) -> bool {
    submit(st, [0x0C | ((devid as u64) << 32), event as u64, 0, 0])
}
unsafe fn cmd_discard(st: &mut State, devid: u32, event: u32) -> bool {
    submit(st, [0x0F | ((devid as u64) << 32), event as u64, 0, 0])
}

// ── MSI allocation ─────────────────────────────────────────────────────────

/// One MSI message: `(address, data, lpi)`.
pub struct Msi { pub addr: u64, pub data: u32, pub lpi: u32 }

/// Allocate an LPI for the PCI function with requester ID `rid`, map it in
/// the ITS and enable it. The caller programs `addr`/`data` into the device.
pub fn alloc_msi(rid: u32) -> Option<Msi> { alloc_msi_cpu(rid, 0) }

/// [`alloc_msi`] whose LPI is delivered to CPU index `cpu` (collection = cpu); None if that CPU cannot take LPIs.
pub fn alloc_msi_cpu(rid: u32, cpu: usize) -> Option<Msi> {
    if !available() { return None; }
    let devid = devid_for_rid(rid);
    let mut g = ST.lock();
    let st = g.as_mut()?;
    if !unsafe { ensure_cpu(st, cpu) } { return None; }
    if devid > st.devid_max { return None; }
    // Device slot (MAPD on first use).
    let mut slot = MAX_DEVS;
    for i in 0..MAX_DEVS { if st.devs[i].used && st.devs[i].devid == devid { slot = i; break; } }
    if slot == MAX_DEVS {
        let free = (0..MAX_DEVS).find(|&i| !st.devs[i].used)?;
        let bytes = (EVENTS_PER_DEV as usize * st.itt_esz).max(256);
        let (itt_pa, _) = alloc_zeroed(order_for(bytes))?;
        let bits = EVENTS_PER_DEV.trailing_zeros() as u64; // 2^bits events -> Size = bits - 1
        if !unsafe { cmd_mapd(st, devid, itt_pa, bits - 1, true) } || !unsafe { cmd_sync(st) } {
            mm::buddy::free(itt_pa, order_for(bytes));
            return None;
        }
        st.devs[free] = Dev { devid, used: true, itt_phys: itt_pa, events: 0 };
        slot = free;
    }
    let ev = (0..EVENTS_PER_DEV).find(|&e| st.devs[slot].events & (1 << e) == 0)?;
    let idx = (0..LPI_LIMIT.load(Ordering::Relaxed)).find(|&i| st.lpis[i / 64] & (1 << (i % 64)) == 0)?;
    let lpi = LPI_BASE + idx as u32;
    unsafe {
        if !cmd_mapti_icid(st, devid, ev, lpi, cpu as u64) { return None; }
        let c = st.conf + idx;
        (c as *mut u8).write_volatile((LPI_PRIORITY & 0xFC) | 2 | 1);
        clean(c, 1);
        if !cmd_inv(st, devid, ev) || !cmd_sync_icid(st, cpu as u64) { return None; }
    }
    st.lpi_icid[idx] = cpu as u8;
    st.devs[slot].events |= 1 << ev;
    st.lpis[idx / 64] |= 1 << (idx % 64);
    st.owner[idx] = (slot as u8, ev as u8);
    unsafe {
        say("[ITS] msi rid="); hex(rid as usize); say(" devid="); hex(devid as usize);
        say(" event="); hex(ev as usize); say(" lpi="); hex(lpi as usize);
        say(" doorbell="); hex(TRANSLATER_PA.load(Ordering::Acquire) as usize);
        say(" GITS_CTLR="); hex(r32(st.base, GITS_CTLR) as usize);
        say(" CREADR="); hex(r64(st.base, GITS_CREADR) as usize);
        say(" CWRITER="); hex(r64(st.base, GITS_CWRITER) as usize);
        say(" idmap="); hex(MAP.lock().1); say("\n");
    }
    Some(Msi { addr: TRANSLATER_PA.load(Ordering::Acquire), data: ev, lpi })
}

/// Release an LPI from [`alloc_msi`]: unmap it and disable it.
pub fn free_msi(lpi: u32) {
    if !available() || lpi < LPI_BASE || (lpi - LPI_BASE) as usize >= LPI_COUNT { return; }
    let idx = (lpi - LPI_BASE) as usize;
    let mut g = ST.lock();
    let Some(st) = g.as_mut() else { return };
    if st.lpis[idx / 64] & (1 << (idx % 64)) == 0 { return; }
    let (slot, ev) = st.owner[idx];
    let devid = st.devs[slot as usize].devid;
    unsafe {
        let c = st.conf + idx;
        (c as *mut u8).write_volatile((LPI_PRIORITY & 0xFC) | 2);
        clean(c, 1);
        let _ = cmd_discard(st, devid, ev as u32);
        let ic = st.lpi_icid[idx] as u64;
        let _ = cmd_sync_icid(st, ic);
    }
    st.devs[slot as usize].events &= !(1 << ev);
    st.lpis[idx / 64] &= !(1 << (idx % 64));
}

// ── C ABI for `drivers::irq` ───────────────────────────────────────────────

#[no_mangle]
pub extern "C" fn arch_its_available() -> bool { available() }

/// Allocate an MSI for requester ID `rid`; on success fills `addr`, `data`,
/// `lpi` and returns true.
#[no_mangle]
pub unsafe extern "C" fn arch_its_alloc_msi(rid: u32, addr: *mut u64, data: *mut u32, lpi: *mut u32) -> bool {
    match alloc_msi(rid) {
        Some(m) => { *addr = m.addr; *data = m.data; *lpi = m.lpi; true }
        None => false,
    }
}

#[no_mangle]
pub unsafe extern "C" fn arch_its_alloc_msi_cpu(rid: u32, cpu: u32, addr: *mut u64, data: *mut u32, lpi: *mut u32) -> bool {
    match alloc_msi_cpu(rid, cpu as usize) {
        Some(m) => { *addr = m.addr; *data = m.data; *lpi = m.lpi; true }
        None => false,
    }
}

#[no_mangle]
pub extern "C" fn arch_its_free_msi(lpi: u32) { free_msi(lpi) }

// ── its.diag2: single-boot staged experiment (lane ec2its2) ────────────────
//
// S0 register dump, C0 SPI control, S1 baseline, S2 PROPBASER.IDbits =
// GICD_TYPER.IDbits through RD1, S3 Linux order on RD1 (ITS enabled before
// EnableLPIs, MAPC + INVALL) observed on the AP, S4 both redistributors
// LPI-enabled. Each stage prints one `ITS diag2 Sx: delivered|NO` line.

static D2_ARM: AtomicBool = AtomicBool::new(false);
/// 0 idle, 1 AP waiting, 2 enable LPIs, 3 enabled, 4 poll, 5 delivered, 6 not, 9 done.
static D2_STATE: AtomicU32 = AtomicU32::new(0);
static D2_PROP: AtomicU64 = AtomicU64::new(0);
static D2_PEND: AtomicU64 = AtomicU64::new(0);
static D2_LPI: AtomicU32 = AtomicU32::new(0);
static D2_CTLR: AtomicU32 = AtomicU32::new(0);

pub fn diag2_arm(on: bool) { D2_ARM.store(on, Ordering::Release); }
pub fn diag2_done() { D2_STATE.store(9, Ordering::Release); }

fn ticks() -> u64 {
    let t: u64;
    unsafe { core::arch::asm!("isb; mrs {}, cntvct_el0", out(reg) t, options(nomem, nostack)); }
    t
}
fn tick_hz() -> u64 {
    let f: u64;
    unsafe { core::arch::asm!("mrs {}, cntfrq_el0", out(reg) f, options(nomem, nostack)); }
    f.max(1)
}
fn d2_wait(want: &[u32], secs: u64) -> u32 {
    let end = ticks() + secs * tick_hz();
    loop {
        let s = D2_STATE.load(Ordering::Acquire);
        if want.contains(&s) || ticks() > end { return s; }
        core::hint::spin_loop();
    }
}
fn d2_line(stage: &str, ok: bool, note: &str) {
    say("ITS diag2 "); say(stage); say(if ok { ": delivered" } else { ": NO" });
    if !note.is_empty() { say(" ("); say(note); say(")"); }
    say("\n");
}
fn kv(k: &str, v: usize) { say(" "); say(k); say("="); hex(v); }

/// AP side (runs on the first secondary CPU, IRQs masked, before the scheduler).
pub fn diag2_ap() {
    if !D2_ARM.load(Ordering::Acquire) { return; }
    if D2_STATE.compare_exchange(0, 1, Ordering::AcqRel, Ordering::Acquire).is_err() { return; }
    unsafe {
        let Some(rd) = gic::own_redistributor() else { return; };
        let end = ticks() + 60 * tick_hz();
        loop {
            match D2_STATE.load(Ordering::Acquire) {
                2 => {
                    gicr_w64(rd, GICR_PROPBASER, D2_PROP.load(Ordering::Acquire));
                    gicr_w64(rd, GICR_PENDBASER, D2_PEND.load(Ordering::Acquire));
                    gicr_w32(rd, GICR_CTLR, gicr_r32(rd, GICR_CTLR) | 1);
                    gic::gicr_wait_rwp(rd);
                    D2_CTLR.store(gicr_r32(rd, GICR_CTLR), Ordering::Release);
                    D2_STATE.store(3, Ordering::Release);
                }
                4 => {
                    let sgi = rd + 0x1_0000;
                    let en0 = gicr_r32(sgi, 0x100);
                    gicr_w32(sgi, 0x180, 0xFFFF_FFFF);
                    gic::gicr_wait_rwp(rd);
                    let lpi = D2_LPI.load(Ordering::Acquire);
                    let stop = ticks() + 2 * tick_hz();
                    let mut got = false;
                    while ticks() < stop {
                        if hppir1() == lpi { got = true; break; }
                    }
                    gicr_w32(sgi, 0x100, en0);
                    D2_STATE.store(if got { 5 } else { 6 }, Ordering::Release);
                }
                9 => return,
                _ => {}
            }
            if ticks() > end { return; }
            core::hint::spin_loop();
        }
    }
}

/// S0: register readbacks before any ITS / redistributor write of ours.
pub fn diag2_s0(its_pa: u64) {
    unsafe {
        let Some(b) = mm::kva::ioremap(its_pa, 0x2_0000, mm::kva::CacheMode::Uncached) else { return; };
        say("[ITS2] S0"); kv("GITS_IIDR", r32(b, 0x4) as usize); kv("GITS_TYPER", r64(b, GITS_TYPER) as usize);
        kv("GICD_IIDR", gic::gicd_r32(0x8) as usize); kv("GICD_TYPER", gic::gicd_r32(0x4) as usize);
        kv("GICD_TYPER2", gic::gicd_r32(0xC) as usize); say("\n");
        for i in 0..2 {
            let Some(rd) = gic::gicr_virt(i) else { break; };
            say("[ITS2] S0 rd"); hex(i);
            kv("IIDR", gicr_r32(rd, 0x4) as usize); kv("TYPER", gicr_r64(rd, 0x8) as usize);
            kv("CTLR", gicr_r32(rd, GICR_CTLR) as usize); kv("PROPBASER", gicr_r64(rd, GICR_PROPBASER) as usize);
            kv("PENDBASER", gicr_r64(rd, GICR_PENDBASER) as usize); kv("WAKER", gicr_r32(rd, 0x14) as usize);
            say("\n");
        }
    }
}

/// Write a PROPBASER with the cacheability fallback `init` uses.
unsafe fn write_prop(rd: usize, mut prop: u64) -> u64 {
    gicr_w64(rd, GICR_PROPBASER, prop);
    if (gicr_r64(rd, GICR_PROPBASER) >> 10) & 3 == 0 {
        prop = (prop & !(7 << 7) & !(3 << 10)) | (1 << 7);
        gicr_w64(rd, GICR_PROPBASER, prop);
    }
    prop
}

/// C0, S1..S4 (after `init` brought the ITS up; the selftest result is S1).
pub fn diag2_run() {
    // C0: SPI control.
    unsafe {
        let id = (gic::num_irqs_implemented() - 1).min(gic::NUM_IRQS as u32 - 1);
        let ok = if id >= 64 {
            let daif: u64;
            core::arch::asm!("mrs {}, daif", out(reg) daif, options(nomem, nostack));
            core::arch::asm!("msr daifset, #2", options(nomem, nostack));
            let en0 = park_ppis();
            gic::enable_spi_edge(id);
            gic::gicd_w32(0x200 + (id as usize / 32) * 4, 1 << (id % 32));
            let mut got = false;
            for _ in 0..4_000_000 {
                core::arch::asm!("isb", options(nomem, nostack));
                if hppir1() == id { got = true; break; }
            }
            gic::gicd_w32(0x280 + (id as usize / 32) * 4, 1 << (id % 32));
            gic::disable_spi(id);
            unpark_ppis(en0);
            if daif & 0x80 == 0 { core::arch::asm!("msr daifclr, #2", options(nomem, nostack)); }
            got
        } else { false };
        say("[ITS2] C0 spi="); hex(id as usize); say("\n");
        d2_line("C0", ok, "SPI control");
    }
    d2_line("S1", SELFTEST_OK.load(Ordering::Relaxed), "baseline");

    unsafe {
        let Some(rd0) = gic::gicr_virt(0) else { return; };
        let rd1 = gic::gicr_virt(1);
        let idbits = (((gic::gicd_r32(0x4) >> 19) & 0x1F) as u64).min(15);

        // S2: IDbits = GICD_TYPER.IDbits through RD1 (its LPIs are off).
        let (conf_pa, conf_va, prop2) = match (alloc_zeroed(4), rd1) {
            (Some((pa, va)), Some(r1)) => {
                for i in 0..65536usize { ((va + i) as *mut u8).write_volatile((LPI_PRIORITY & 0xFC) | 2); }
                clean(va, 65536);
                let before = gicr_r64(rd0, GICR_PROPBASER);
                let p = write_prop(r1, (pa as u64 & 0x000F_FFFF_FFFF_F000) | idbits | (7 << 7) | (1 << 10));
                let (a0, a1) = (gicr_r64(rd0, GICR_PROPBASER), gicr_r64(r1, GICR_PROPBASER));
                say("[ITS2] S2 idbits="); hex(idbits as usize); kv("rd0.prop", a0 as usize); kv("rd1.prop", a1 as usize);
                kv("global", (a0 != before) as usize); say("\n");
                (pa, va, Some((p, a0 != before)))
            }
            _ => (0, 0, None),
        };
        let Some((prop2, global)) = prop2 else {
            d2_line("S2", false, "no second redistributor");
            d2_line("S3", false, "no second redistributor");
            d2_line("S4", false, "no second redistributor");
            return;
        };
        let old_conf = { let mut g = ST.lock(); let st = g.as_mut().unwrap(); let o = st.conf; st.alt = if global { 0 } else { o }; st.conf = conf_va; o };
        let ok2 = selftest();
        d2_line("S2", ok2, if global { "IDbits 15, PROPBASER global" } else { "PROPBASER is per redistributor: RD0 kept IDbits 13, tables mirrored, IDbits 15 untested on RD0" });

        // S3: Linux order on RD1, observed on the AP.
        let r1 = rd1.unwrap();
        let ok3 = 'one: {
            if d2_wait(&[1, 9], 5) != 1 { say("[ITS2] S3 no AP\n"); break 'one false; }
            let Some((pend_pa, _)) = alloc_zeroed(PEND_ORDER) else { break 'one false; };
            D2_PROP.store(prop2, Ordering::Release);
            D2_PEND.store((pend_pa as u64 & 0x000F_FFFF_FFFF_0000) | (7 << 7) | (1 << 10) | (1 << 62), Ordering::Release);
            D2_STATE.store(2, Ordering::Release);
            if d2_wait(&[3], 3) != 3 { say("[ITS2] S3 AP never enabled LPIs\n"); break 'one false; }
            let mut g = ST.lock();
            let Some(st) = g.as_mut() else { break 'one false; };
            let typer = r64(st.base, GITS_TYPER);
            let rdb1 = if typer & (1 << 19) != 0 { (mm::virt_to_phys(r1) as u64) >> 16 } else { (gicr_r64(r1, 0x8) >> 8) & 0xFFFF };
            say("[ITS2] S3 rd1 ctlr="); hex(D2_CTLR.load(Ordering::Acquire) as usize);
            kv("its.ctlr", r32(st.base, GITS_CTLR) as usize); kv("rdbase", rdb1 as usize); say("\n");
            let lpi = LPI_BASE + (LPI_LIMIT.load(Ordering::Relaxed) - 1) as u32;
            let devid = st.devid_max;
            let Some((itt_pa, _)) = alloc_zeroed(order_for(256 * 8)) else { break 'one false; };
            let mut ok = submit(st, [0x09, 0, 1 | (rdb1 << 16) | (1u64 << 63), 0])
                && submit(st, [0x0D, 0, 1, 0]) && submit(st, [0x05, 0, rdb1 << 16, 0])
                && cmd_mapd(st, devid, itt_pa, 4, true) && cmd_sync(st)
                && submit(st, [0x0A | ((devid as u64) << 32), (lpi as u64) << 32, 1, 0]);
            let c = st.conf + (lpi - LPI_BASE) as usize;
            (c as *mut u8).write_volatile((LPI_PRIORITY & 0xFC) | 2 | 1);
            clean(c, 1);
            if ok { ok = cmd_inv(st, devid, 0) && submit(st, [0x0D, 0, 1, 0]) && submit(st, [0x05, 0, rdb1 << 16, 0]); }
            if !ok { say("[ITS2] S3 command failed\n"); break 'one false; }
            D2_LPI.store(lpi, Ordering::Release);
            D2_STATE.store(4, Ordering::Release);
            ok = submit(st, [0x03 | ((devid as u64) << 32), 0, 0, 0]) && submit(st, [0x05, 0, rdb1 << 16, 0]);
            let s = d2_wait(&[5, 6], 4);
            let _ = submit(st, [0x04 | ((devid as u64) << 32), 0, 0, 0]);
            (c as *mut u8).write_volatile((LPI_PRIORITY & 0xFC) | 2);
            clean(c, 1);
            let _ = cmd_inv(st, devid, 0);
            let _ = cmd_discard(st, devid, 0);
            let _ = cmd_mapd(st, devid, itt_pa, 4, false);
            let _ = submit(st, [0x09, 0, 1 | (rdb1 << 16), 0]);
            let _ = cmd_sync(st);
            ok && s == 5
        };
        d2_line("S3", ok3, "RD1 Linux order, IDbits 15, MAPC+INVALL, seen on cpu1");

        // S4: both redistributors LPI-enabled, collection 0 re-mapped + INVALL.
        { let mut g = ST.lock();
          if let Some(st) = g.as_mut() { let _ = cmd_mapc(st, 0, true); let _ = submit(st, [0x0D, 0, 0, 0]); let _ = cmd_sync(st); } }
        let ok4 = selftest();
        d2_line("S4", ok4, "all redistributors LPI-enabled, MAPC+INVALL");
        let _ = conf_pa;
        // Leave RD0 with the table it really uses.
        { let mut g = ST.lock();
          if let Some(st) = g.as_mut() { if !global { st.conf = old_conf; } st.alt = 0; } }
    }
}
