//! EL2 / VHE host state (KVM lane `kvm-vhe`).
//!
//! Without the `kvm` cargo feature (Kconfig `KVM`, kernel feature `drv-kvm`)
//! every function here is a `const` "no": the kernel is dropped to EL1 by the
//! entry stubs exactly as before and nothing in this module changes behaviour.
//!
//! With `kvm`, entry (kernel/src/entry_aarch64.s and the AP stub in smp.rs)
//! keeps the CPU at EL2 with HCR_EL2.{E2H,TGE}=1 when the CPU has VHE
//! (ID_AA64MMFR1_EL1.VH), and falls back to the EL1 drop otherwise. Under E2H
//! the kernel's `*_EL1` register accesses are redirected to the EL2 registers.
//! The host tick moves from CNTV (PPI 27) to CNTHP (INTID 26); EL2 physical
//! timer accesses (`cntp_*_el0`) are redirected to CNTHP under E2H.

/// HCR_EL2 bits the host runs with: RW | TGE | E2H (+ API|APK when PAuth).
pub const HCR_RW: u64 = 1 << 31;
pub const HCR_TGE: u64 = 1 << 27;
pub const HCR_E2H: u64 = 1 << 34;
pub const HCR_APK: u64 = 1 << 40;
pub const HCR_API: u64 = 1 << 41;

/// Default CNTHP INTID (PPI 10) on QEMU virt and BCM2712.
pub const HYP_TIMER_INTID_DEFAULT: u32 = 26;

#[cfg(feature = "kvm")]
static GTDT_EL2: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);

/// True when this CPU executes at EL2 (always false without the `kvm` feature).
#[cfg(feature = "kvm")]
#[inline]
pub fn at_el2() -> bool {
    let el: u64;
    unsafe { core::arch::asm!("mrs {}, CurrentEL", out(reg) el, options(nomem, nostack)); }
    (el >> 2) & 3 == 2
}
#[cfg(not(feature = "kvm"))]
#[inline(always)]
pub const fn at_el2() -> bool { false }

/// True when running at EL2 with E2H set (VHE host).
#[cfg(feature = "kvm")]
#[inline]
pub fn vhe() -> bool {
    if !at_el2() { return false; }
    let h: u64;
    unsafe { core::arch::asm!("mrs {}, hcr_el2", out(reg) h, options(nomem, nostack)); }
    h & HCR_E2H != 0
}
#[cfg(not(feature = "kvm"))]
#[inline(always)]
pub const fn vhe() -> bool { false }

/// HCR_EL2 value of the running host (0 when not at EL2).
#[cfg(feature = "kvm")]
pub fn host_hcr() -> u64 {
    if !at_el2() { return 0; }
    let h: u64;
    unsafe { core::arch::asm!("mrs {}, hcr_el2", out(reg) h, options(nomem, nostack)); }
    h
}
#[cfg(not(feature = "kvm"))]
pub const fn host_hcr() -> u64 { 0 }

/// ACPI GTDT "EL2 timer GSIV" (0 = unknown, use the default).
#[cfg(feature = "kvm")]
pub fn note_gtdt_el2(gsiv: u32) {
    GTDT_EL2.store(gsiv, core::sync::atomic::Ordering::Relaxed);
}
#[cfg(not(feature = "kvm"))]
pub fn note_gtdt_el2(_gsiv: u32) {}

/// INTID of the host tick: CNTHP at EL2, else `fallback` (the CNTV PPI).
#[cfg(feature = "kvm")]
pub fn host_timer_intid(fallback: u32) -> u32 {
    if !at_el2() { return fallback; }
    match GTDT_EL2.load(core::sync::atomic::Ordering::Relaxed) {
        0 => HYP_TIMER_INTID_DEFAULT,
        g => g,
    }
}
#[cfg(not(feature = "kvm"))]
#[inline(always)]
pub const fn host_timer_intid(fallback: u32) -> u32 { fallback }

/// `CurrentEL` as 0..3 (the boot line and the ktest read this).
pub fn current_el() -> u64 {
    let el: u64;
    unsafe { core::arch::asm!("mrs {}, CurrentEL", out(reg) el, options(nomem, nostack)); }
    (el >> 2) & 3
}

// ── EL2 hypervisor stub (el2stub.s) ──────────────────────────────────────────
//
// A kernel that drops from EL2 to EL1 installs the stub as VBAR_EL2 so kexec
// can hand EL2 to the next kernel. Presence is boot-time knowledge only
// (recorded by the drop path); it is never probed. HVC is never executed
// without that proof: with no handler it would jump through a garbage VBAR_EL2.

#[cfg(target_arch = "aarch64")]
core::arch::global_asm!(include_str!("el2stub.s"));

#[cfg(target_arch = "aarch64")]
core::arch::global_asm!(r#"
    .section .text, "ax"
    .globl el2_hvc_call
el2_hvc_call:
    .globl el2_hvc_insn
el2_hvc_insn:
    hvc     #0
    ret
    .globl el2_hvc_trap
el2_hvc_trap:
    mov     x0, #-1                     // HVC was UNDEFINED (SCR_EL3.HCE = 0)
    ret
"#);

pub const HVC_SET_VECTORS: u64 = 0;
pub const HVC_SOFT_RESTART: u64 = 1;
pub const HVC_RESET_VECTORS: u64 = 2;
pub const HVC_LEANDROS_PING: u64 = 0x4c45_0001;
pub const HVC_PING_REPLY: u64 = 0x4c45_4c32;
/// Table offset of the copyable part of the stub vectors (`el2stub.s`).
pub const STUB_COPY_OFF: usize = 0x200;
pub const STUB_COPY_LEN: usize = 0x600;

/// Per-CPU "this CPU installed the stub at boot" flags for CPUs 1.. (the AP
/// entry stub stores x21 at index `ap_idx + 1` with the MMU on; CPU 0 uses
/// `el2_stub_present`, written by the BSP drop path).
#[no_mangle]
pub static EL2_STUB: [core::sync::atomic::AtomicU8; 16] = [const { core::sync::atomic::AtomicU8::new(0) }; 16];
static EL2_OFF: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);

#[cfg(target_arch = "aarch64")]
extern "C" {
    fn el2_hvc_call(fid: u64, a1: u64, a2: u64, a3: u64, a4: u64) -> u64;
    static el2_hvc_insn: u8;
    static el2_hvc_trap: u8;
    static el2_stub_present: u64;
    static el2_stub_vectors: u8;
}

/// True when CPU `cpu` (dense index) installed the stub at boot and nothing
/// since has proved it unusable. Never true for a VHE host (already at EL2).
pub fn stub_present(cpu: usize) -> bool {
    #[cfg(target_arch = "aarch64")]
    {
        if EL2_OFF.load(core::sync::atomic::Ordering::Relaxed) || vhe() || cpu >= 16 { return false; }
        if cpu == 0 { return unsafe { core::ptr::read_volatile(core::ptr::addr_of!(el2_stub_present)) } != 0; }
        EL2_STUB[cpu].load(core::sync::atomic::Ordering::Relaxed) != 0
    }
    #[cfg(not(target_arch = "aarch64"))]
    { let _ = cpu; false }
}

/// Forget the stub on every CPU (the ping failed or `kexec.el2=0`).
pub fn stub_disable() { EL2_OFF.store(true, core::sync::atomic::Ordering::Relaxed); }

/// Physical-equals-virtual-offset free view of the stub table in the kernel image.
pub fn stub_vectors_va() -> usize {
    #[cfg(target_arch = "aarch64")]
    { unsafe { core::ptr::addr_of!(el2_stub_vectors) as usize } }
    #[cfg(not(target_arch = "aarch64"))]
    { 0 }
}

/// Issue `hvc #0` to the stub. Only call when `stub_present(this cpu)`.
/// Returns `u64::MAX` when the HVC was UNDEFINED (see [`hvc_fixup`]).
pub fn hvc_stub(fid: u64, a1: u64, a2: u64, a3: u64, a4: u64) -> u64 {
    #[cfg(target_arch = "aarch64")]
    { unsafe { el2_hvc_call(fid, a1, a2, a3, a4) } }
    #[cfg(not(target_arch = "aarch64"))]
    { let _ = (fid, a1, a2, a3, a4); u64::MAX }
}

/// Liveness probe: true when the stub answers the LeandrOS ping.
pub fn ping() -> bool { hvc_stub(HVC_LEANDROS_PING, 0, 0, 0, 0) == HVC_PING_REPLY }

/// EL1 sync-exception fixup: an UNDEFINED `hvc` inside [`hvc_stub`] resumes
/// at its landing pad (returns -1) instead of faulting the kernel.
pub fn hvc_fixup(elr: usize) -> Option<usize> {
    #[cfg(target_arch = "aarch64")]
    unsafe {
        if elr == core::ptr::addr_of!(el2_hvc_insn) as usize { return Some(core::ptr::addr_of!(el2_hvc_trap) as usize); }
    }
    let _ = elr;
    None
}

/// VHE host about to kexec: put the EL2 state a guest may have left behind
/// (vGIC enable, counter offset, vPIDR/vMPIDR, stage-2 base) back to the
/// reset-like values the next kernel assumes, and point VBAR_EL2 at the
/// park-page stub copy so a stray EL2 exception hangs instead of jumping into
/// freed memory. Runs on every CPU in host context (after the park IPI took
/// it out of any vCPU). No-op unless this kernel runs as a VHE host.
pub fn kexec_reset_el2(vbar: u64) {
    if !vhe() { return; }
    #[cfg(target_arch = "aarch64")]
    unsafe {
        core::arch::asm!(
            "msr vttbr_el2, xzr",
            "msr cntvoff_el2, xzr",
            "msr hstr_el2, xzr",
            "mrs {t}, midr_el1",
            "msr vpidr_el2, {t}",
            "mrs {t}, mpidr_el1",
            "msr vmpidr_el2, {t}",
            "mrs {t}, id_aa64pfr0_el1",
            "ubfx {t}, {t}, #24, #4",
            "cbz {t}, 2f",
            "msr S3_4_C12_C11_0, xzr",   // ICH_HCR_EL2
            "2:",
            "msr vbar_el2, {v}",
            "isb",
            t = out(reg) _, v = in(reg) vbar,
            options(nostack)
        );
    }
    let _ = vbar;
}

/// Boot line the runtests suites grep for.
pub fn report() {
    if stub_present(0) {
        super::uart::serial_print_str("[el] running at EL1 (EL2 stub)\n");
        return;
    }
    report_kvm();
}

#[cfg(not(feature = "kvm"))]
fn report_kvm() {}
#[cfg(feature = "kvm")]
fn report_kvm() {
    let el = current_el();
    if vhe() {
        super::uart::serial_print_str("[el] running at EL2 (VHE)\n");
    } else if at_el2() {
        super::uart::serial_print_str("[el] running at EL2 (nVHE)\n");
    } else if el == 1 {
        super::uart::serial_print_str("[el] running at EL1\n");
    } else {
        super::uart::serial_print_str("[el] running at EL?\n");
    }
}
