//! AArch64 Memory Management Unit (MMU) initialization.

use boot::BootInfo;

/// MAIR_EL1 attribute byte for Normal memory, Inner and Outer Non-cacheable —
/// arm64's write-combining mapping, and what Linux calls MT_NORMAL_NC.
/// Installed at index 2, which `PageDescFlags::ATTR_NORMAL_NC` selects.
const MAIR_ATTR_NORMAL_NC: u64 = 0x44;

/// Which MAIR_EL1 attribute index `MAIR_ATTR_NORMAL_NC` is installed at.
const MAIR_IDX_NORMAL_NC: u32 = 2;

/// Minimal initialization: enable FPU/SIMD, ensure correct stack selection, and
/// install the one memory attribute we cannot inherit.
///
/// We otherwise keep the bootloader's MMU configuration (TCR, MAIR, TTBR1) for
/// stability.
pub unsafe fn enable_identity(_boot_info: &BootInfo) {
    // 1. Enable FP/SIMD access (CPACR_EL1.FPEN = 0b11)
    let mut cpacr: u64;
    core::arch::asm!("mrs {}, cpacr_el1", out(reg) cpacr);
    cpacr |= 3 << 20;
    core::arch::asm!("msr cpacr_el1, {}", "isb", in(reg) cpacr);

    // 2. Ensure we are using SP_EL1 for the kernel
    core::arch::asm!("msr SPSel, #1", "isb");

    // 3. Install Normal Non-cacheable at MAIR index 2.
    //
    // Every other MAIR attribute is inherited, and that is fine — but there is
    // no non-cached *Normal* attribute to inherit. Limine 11.4.1's BOOTAA64.EFI
    // writes MAIR_EL1 = 0xFF | (dev << 8), and our own direct-boot path
    // (kernel/src/entry_aarch64.s) writes 0x04FF; attributes 2..7 are zero in
    // both, and a zero attribute byte is Device-nGnRnE. Device memory cannot
    // back a buffer userspace memcpys through — it faults on the first
    // unaligned access — so a host-visible virtio-gpu blob the host asked to be
    // WC had nothing correct to be mapped with, and was mapped write-back
    // instead. See `mm::paging::PageFlags::WRITECOMBINE`.
    //
    // Read-modify-write, so attributes 0 and 1 stay exactly as the loader left
    // them: every mapping the loader made uses them, and this runs with its
    // page tables live. Index 2 is the safe one to claim — the flag that named
    // it (`PageDescFlags::ATTR_STRICT`) had no users anywhere in the tree, so
    // no live translation can be reinterpreted by this write. The TLB
    // invalidate is belt-and-braces for the same reason.
    //
    // Placed here rather than anywhere later because `arch::init` maps the
    // UART, the GIC and the framebuffer immediately after this returns, and
    // `smp::smp_init` snapshots MAIR_EL1 from the BSP for every AP — both must
    // see the finished value.
    let mut mair: u64;
    core::arch::asm!("mrs {}, mair_el1", out(reg) mair, options(nomem, nostack));
    MAIR_BEFORE = mair;
    let shift = MAIR_IDX_NORMAL_NC * 8;
    mair = (mair & !(0xFFu64 << shift)) | (MAIR_ATTR_NORMAL_NC << shift);
    // FEAT_MTE (ID_AA64PFR1_EL1.MTE >= 2): Normal Tagged at index 4 (`PageDescFlags::ATTR_TAGGED`), the attribute
    // the KVM allocation-tag clearing alias maps with. Nothing selects it otherwise; index 4 was zero (Device).
    let pfr1: u64;
    core::arch::asm!("mrs {}, S3_0_C0_C4_1", out(reg) pfr1, options(nomem, nostack));
    if (pfr1 >> 8) & 0xf >= 2 {
        mair = (mair & !(0xFFu64 << 32)) | (0xF0u64 << 32);
    }
    core::arch::asm!(
        "msr mair_el1, {}",
        "dsb ish",
        "tlbi vmalle1is",
        "dsb ish",
        "isb",
        in(reg) mair,
        options(nostack)
    );
    let mut readback: u64;
    core::arch::asm!("mrs {}, mair_el1", out(reg) readback, options(nomem, nostack));
    MAIR_AFTER = readback;

    // 4. EL0 access to the cache-maintenance interface, as Linux grants it
    //    (arch/arm64 INIT_SCTLR_EL1_MMU_ON sets UCT, DZE and UCI).
    //
    //    UCT (bit 15): EL0 may read CTR_EL0, the cache-type register. Every
    //      JIT reads it to learn the I/D cache line sizes before flushing
    //      (libgcc's __clear_cache, SpiderMonkey, LLVM, V8); with UCT clear
    //      the MRS traps as EC 0x18 and the process takes SIGILL. It is a
    //      read-only identification register, so granting it exposes nothing.
    //    UCI (bit 26): EL0 may execute DC CVAU/CVAC/CIVAC/CVAP and IC IVAU —
    //      the cache cleaning a JIT must do between writing code and running
    //      it. They operate by VA with the caller's own read permission (an
    //      unmapped or unreadable address faults like a load; see the CM
    //      handling in exception.rs), so they reach nothing the process
    //      could not already read. Invalidation-only DC IVAC stays EL1-only
    //      architecturally regardless of UCI.
    //    DZE (bit 14): EL0 may execute DC ZVA (zero a DCZID_EL0-sized block),
    //      which DCZID_EL0.DZP then advertises as allowed. It is a store with
    //      the caller's own write permission and faults like one, so it is
    //      no wider than memset; optimized memset/memclr (glibc, LLVM's
    //      libc, Rust's compiler-builtins on some targets) use it.
    //
    //    EIS (bit 22), EOS (bit 11): exception entry and return are context
    //      synchronization events, which the entry and exit paths rely on.
    //      Without FEAT_ExS both are RES1; with it the bootloader's value
    //      would decide.
    //
    //    Set on the BSP here; `smp::smp_init` snapshots SCTLR_EL1 from the BSP
    //    for every AP, so all CPUs agree.
    let mut sctlr: u64;
    core::arch::asm!("mrs {}, sctlr_el1", out(reg) sctlr, options(nomem, nostack));
    sctlr |= (1 << 15) | (1 << 14) | (1 << 26) | (1 << 22) | (1 << 11);
    core::arch::asm!("msr sctlr_el1, {}", "isb", in(reg) sctlr, options(nostack));
}

/// MAIR_EL1 as the bootloader left it, and as this function leaves it.
///
/// Recorded rather than printed because the UART is not mapped yet when
/// `enable_identity` runs; `arch::init` prints both as soon as it is. The
/// "before" value is the evidence for the claim this whole flag rests on —
/// that attributes 2..7 are zero on the Limine path, so MAIR index 3 (the old
/// `ATTR_NOCACHE`) is Device-nGnRnE and not Normal-NC.
pub static mut MAIR_BEFORE: u64 = 0;
pub static mut MAIR_AFTER: u64 = 0;

/// Does this CPU implement FEAT_PAN (ID_AA64MMFR1_EL1.PAN, bits [23:20])?
pub fn has_pan() -> bool {
    let mmfr1: u64;
    unsafe { core::arch::asm!("mrs {}, id_aa64mmfr1_el1", out(reg) mmfr1, options(nomem, nostack)); }
    (mmfr1 >> 20) & 0xF != 0
}

/// Privileged Access Never on this CPU, if `sched::uaccess::PAN_MODE` asks
/// for it: SCTLR_EL1.SPAN cleared, so every exception taken to EL1 (syscall,
/// IRQ, fault) sets PSTATE.PAN and the kernel cannot load from or store to
/// an EL0-accessible page except through `sched::uaccess` (which clears PAN
/// for the copy) or an explicit `UserAccess` window. PSTATE.PAN is set now
/// as well, for the code that runs before this CPU's first exception.
///
/// The BSP runs this before `smp_init` snapshots its SCTLR_EL1 for the APs,
/// so they inherit SPAN = 0; each AP sets its own PSTATE.PAN on entry.
pub fn pan_enable_this_cpu() {
    if sched::uaccess::pan_mode() == 0 { return; }
    unsafe {
        let mut sctlr: u64;
        core::arch::asm!("mrs {}, sctlr_el1", out(reg) sctlr, options(nomem, nostack));
        sctlr &= !(1u64 << 23); // SPAN = 0: PAN set on exception entry
        core::arch::asm!("msr sctlr_el1, {}", "isb", ".inst 0xd500419f", // msr pan, #1
                         in(reg) sctlr, options(nostack));
    }
}
