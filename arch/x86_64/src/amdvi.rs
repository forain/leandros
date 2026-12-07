//! AMD-Vi (AMD IOMMU) detection.
//!
//! Reads each IOMMU's MMIO base from the IVRS table's IVHD blocks and the
//! 64-bit control register at offset 0x18 (Linux drivers/iommu/amd/amd_iommu_types.h
//! `MMIO_CONTROL_OFFSET`). If translation is enabled (`CONTROL_IOMMU_EN`,
//! bit 0) a warning is logged: the kernel does no DMA remapping, so a
//! firmware-enabled IOMMU with a live device table can fault DMA.
//!
//! Default: detect and log only. `amdvi.off=1` on the command line clears the
//! enable bits the way Linux's `iommu_disable()`
//! (drivers/iommu/amd/init.c) does: command buffer, event interrupt, event
//! log, GA log + interrupt, PPR log, then `CONTROL_IOMMU_EN`, then
//! `CONTROL_IRTCACHEDIS`.

use crate::{cpus::{log, log_dec}, paging};

const MMIO_CONTROL_OFFSET: usize = 0x18;
const CONTROL_IOMMU_EN: u64 = 1 << 0;
const CONTROL_EVT_LOG_EN: u64 = 1 << 2;
const CONTROL_EVT_INT_EN: u64 = 1 << 3;
const CONTROL_CMDBUF_EN: u64 = 1 << 12;
const CONTROL_PPRLOG_EN: u64 = 1 << 13;
const CONTROL_PPRINT_EN: u64 = 1 << 14;
const CONTROL_PPR_EN: u64 = 1 << 15;
const CONTROL_GALOG_EN: u64 = 1 << 28;
const CONTROL_GAINT_EN: u64 = 1 << 29;
const CONTROL_IRTCACHEDIS: u64 = 1 << 59;

/// The control-register bits cleared, in Linux `iommu_disable()` order, as
/// successive values starting from `ctl`.
pub fn disable_steps(ctl: u64) -> [u64; 8] {
    let order = [
        CONTROL_CMDBUF_EN,
        CONTROL_EVT_INT_EN,
        CONTROL_EVT_LOG_EN,
        CONTROL_GALOG_EN | CONTROL_GAINT_EN,
        CONTROL_PPRLOG_EN | CONTROL_PPRINT_EN | CONTROL_PPR_EN,
        CONTROL_IOMMU_EN,
        CONTROL_IRTCACHEDIS,
        0,
    ];
    let mut out = [0u64; 8];
    let mut v = ctl;
    for (i, m) in order.iter().enumerate() { v &= !m; out[i] = v; }
    out
}

fn off_requested(cmdline: Option<&str>) -> bool {
    cmdline.map_or(false, |c| c.split_ascii_whitespace().any(|t| t == "amdvi.off=1"))
}

fn hex(v: u64) {
    const H: &[u8; 16] = b"0123456789abcdef";
    log("0x");
    let mut started = false;
    for sh in (0..16).rev() {
        let d = ((v >> (sh * 4)) & 0xF) as usize;
        if d != 0 || started || sh == 0 { started = true; log(core::str::from_utf8(&H[d..d + 1]).unwrap_or("?")); }
    }
}

/// Detect AMD-Vi IOMMUs through the IVRS table and log their state.
pub unsafe fn init(hhdm_offset: u64, pt_root: usize, rsdp_phys: u64, cmdline: Option<&str>) {
    if rsdp_phys == 0 { return; }
    let Some(t) = boot::acpi::find_table(rsdp_phys, hhdm_offset, b"IVRS") else { return; };
    let len = u32::from_le_bytes([*t.add(4), *t.add(5), *t.add(6), *t.add(7)]) as usize;
    if !(48..=1 << 20).contains(&len) { return; }
    let ivrs = core::slice::from_raw_parts(t, len);
    let off = off_requested(cmdline);
    let mut n = 0u32;
    boot::acpi::ivrs_for_each_iommu(ivrs, &mut |base, seg| {
        if base == 0 || base & 0xFFF != 0 { return; }
        n += 1;
        let virt = base as usize + hhdm_offset as usize;
        // The control register sits in the first page of the 16 KiB+ MMIO window.
        paging::map_4k(pt_root, virt, base as usize,
            paging::PageTableFlags::PRESENT | paging::PageTableFlags::WRITABLE | paging::PageTableFlags::NO_CACHE);
        core::arch::asm!("mov rax, cr3", "mov cr3, rax", out("rax") _);
        let ctl_p = (virt + MMIO_CONTROL_OFFSET) as *mut u64;
        let ctl = ctl_p.read_volatile();
        log("[AMDVI] IOMMU at "); hex(base); log(" seg "); log_dec(seg as u64);
        log(" control "); hex(ctl);
        if ctl & CONTROL_IOMMU_EN == 0 {
            log(": translation off\n");
            return;
        }
        log(": TRANSLATION ENABLED by firmware (this kernel does no DMA remapping)\n");
        if off {
            for v in disable_steps(ctl) { ctl_p.write_volatile(v); }
            log("[AMDVI] amdvi.off=1: cleared enables, control now "); hex(ctl_p.read_volatile()); log("\n");
        } else {
            log("[AMDVI] warning: boot with amdvi.off=1 to disable it (default: detect and log only)\n");
        }
    });
    if n > 0 { log("[AMDVI] "); log_dec(n as u64); log(" IOMMU(s)\n"); }
}
