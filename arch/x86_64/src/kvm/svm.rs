//! AMD SVM host side, part 2 (lane svmhost of orch/designs/svm.md): host capabilities, per-CPU
//! enable/disable across the power paths, per-CPU ASID generations, the kick vector and the world
//! switch (`run`, around `vmrun.s`) with the structural speculation mitigations of design D6.
//!
//! The world switch, per entry, on the calling CPU with preemption off:
//!   cli; CLGI; XCR0 / TSC_AUX / guest SPEC_CTRL in; VMSAVE host; VMLOAD guest; VMRUN; VMSAVE guest;
//!   VMLOAD host; SPEC_CTRL out; RSB fill; guest GPR clear; (Rust) TSC_AUX / XCR0 out; STGI; IF back.
//! Nothing between CLGI and STGI touches per-CPU (GS-relative) data except after the host VMLOAD.
//! Interrupts and NMIs that arrived during the guest are held by GIF and taken at STGI.
//!
//! Enabled state is lazy: the first `run` on a CPU enables SVME (+ AutoIBRS) and keeps it. kexec, the
//! reboot and power-off paths and the panic stop go through `emergency_disable` (the NMI divert and
//! `power::restart`); S3 calls `suspend_prepare` and `resume_note` (the firmware drops EFER and
//! VM_HSAVE_PA on every CPU, an epoch counter makes each CPU re-enable on its next entry).
use core::arch::asm;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};

use crate::cpufreq::{rdmsr_safe, wrmsr_safe};
use crate::cpus::MAX_CPUS;

const MSR_EFER: u32 = 0xC000_0080;
const MSR_SPEC_CTRL: u32 = 0x48;
const MSR_PRED_CMD: u32 = 0x49;
const MSR_TSC_AUX: u32 = 0xC000_0103;
const MSR_TSC_RATIO: u32 = 0xC001_0104;
const EFER_SVME: u64 = 1 << 12;
const EFER_AIBRSE: u64 = 1 << 21;

/// Vector of the vCPU kick IPI (design D3): forces a guest out through the INTR intercept.
pub const KICK_VECTOR: u32 = 0xFC;

core::arch::global_asm!(include_str!("vmrun.s"));
extern "C" {
    fn svm_vmrun_asm(ctx: *mut VmrunCtx);
    fn svm_vmrun_canary(ctx: *mut VmrunCtx) -> u64;
}

// VMCB control/save offsets this module writes (the full layout is kvm::x86::vmcb, host-tested).
const VMCB_ASID: usize = 0x58;
const VMCB_TLB_CTL: usize = 0x5C;
const VMCB_CLEAN: usize = 0xC0;
/// With V_SPEC_CTRL the guest value is the VMCB save-area field at this offset (hardware swaps it).
pub const VMCB_SPEC_CTRL: usize = 0x400 + 0x2E0;
const TLB_FLUSH_ALL_ASID: u8 = 1;
const TLB_FLUSH_ASID: u8 = 3;

// ── Host capabilities ────────────────────────────────────────────────────────

/// What this host CPU (the BSP's CPUID, all CPUs are assumed alike) offers the world switch.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct HostCaps {
    pub nasid: u32,
    pub npt: bool,
    pub nrips: bool,
    pub vmcb_clean: bool,
    pub flush_by_asid: bool,
    pub decode_assists: bool,
    pub pause_filter: bool,
    /// TSC_RATIO MSR present AND accepts a write: false under nesting (L1 #GPs), so TscRate is off.
    pub tsc_rate: bool,
    /// Hardware swaps SPEC_CTRL through the VMCB save area (V_SPEC_CTRL); else it is swapped by MSR.
    pub v_spec_ctrl: bool,
    pub spec_ctrl: bool,
    pub ibpb: bool,
    /// SPEC_CTRL.SSBD exists on the host (Fn8000_0008 EBX[24]): VIRT_SSBD is emulated through it.
    pub ssbd: bool,
    pub auto_ibrs: bool,
    pub rdtscp: bool,
    pub xsave: bool,
}

static CAPS_STATE: AtomicU32 = AtomicU32::new(0); // 0 = not probed, 1 = probing, 2 = done
static CAPS_BITS: AtomicU32 = AtomicU32::new(0);
static CAPS_NASID: AtomicU32 = AtomicU32::new(0);

const B_NPT: u32 = 1; const B_NRIPS: u32 = 2; const B_CLEAN: u32 = 4; const B_FBA: u32 = 8;
const B_DA: u32 = 16; const B_PF: u32 = 32; const B_TSCR: u32 = 64; const B_VSPEC: u32 = 128;
const B_SPEC: u32 = 256; const B_IBPB: u32 = 512; const B_AIBRS: u32 = 1024; const B_RDTSCP: u32 = 2048;
const B_XSAVE: u32 = 4096; const B_SSBD: u32 = 8192; const B_OK: u32 = 1 << 31;

fn cpuid(leaf: u32, sub: u32) -> (u32, u32, u32, u32) {
    let r = unsafe { core::arch::x86_64::__cpuid_count(leaf, sub) };
    (r.eax, r.ebx, r.ecx, r.edx)
}

/// Pure decode of the CPUID words (host-independent so it can be reasoned about): leaf 0x8000000A
/// EAX/EBX/EDX, 0x80000001 EDX, 0x80000008 EBX, 0x80000021 EAX, leaf 7 EDX, leaf 1 ECX.
pub fn decode_caps(svm_eax: u32, svm_ebx: u32, svm_edx: u32, ext1_edx: u32, ext8_ebx: u32, ext21_eax: u32,
                   l7_edx: u32, l1_ecx: u32, tsc_rate_msr_ok: bool) -> HostCaps {
    let ibrs = (l7_edx >> 26) & 1 != 0 || (ext8_ebx >> 14) & 1 != 0;
    HostCaps {
        nasid: svm_ebx,
        npt: svm_edx & 1 != 0,
        nrips: svm_edx & (1 << 3) != 0,
        vmcb_clean: svm_edx & (1 << 5) != 0,
        flush_by_asid: svm_edx & (1 << 6) != 0,
        decode_assists: svm_edx & (1 << 7) != 0,
        pause_filter: svm_edx & (1 << 10) != 0,
        tsc_rate: svm_edx & (1 << 4) != 0 && tsc_rate_msr_ok,
        v_spec_ctrl: svm_edx & (1 << 20) != 0 && ibrs,
        spec_ctrl: ibrs,
        ibpb: (ext8_ebx >> 12) & 1 != 0 || (l7_edx >> 26) & 1 != 0,
        ssbd: ibrs && (ext8_ebx >> 24) & 1 != 0,
        auto_ibrs: ext21_eax & (1 << 8) != 0,
        rdtscp: ext1_edx & (1 << 27) != 0,
        xsave: l1_ecx & (1 << 26) != 0 && svm_eax != u32::MAX,
    }
}

/// Probe (once) and return the host capabilities, or None without usable SVM. The TSC_RATIO check
/// is a #GP-safe read and write of the default ratio 1.0; it fails under nesting (L1 of QEMU/KVM).
pub fn caps() -> Option<HostCaps> {
    if CAPS_STATE.load(Ordering::Acquire) != 2 {
        if CAPS_STATE.compare_exchange(0, 1, Ordering::AcqRel, Ordering::Acquire).is_ok() {
            let r = crate::svm::raw();
            let ok = r.ext1_ecx & (1 << 2) != 0 && r.max_ext_leaf >= 0x8000_000A && r.eax != 0;
            let mut bits = 0;
            let mut nasid = 0;
            if ok {
                let (_, _, _, ext1_edx) = cpuid(0x8000_0001, 0);
                let ext8_ebx = if r.max_ext_leaf >= 0x8000_0008 { cpuid(0x8000_0008, 0).1 } else { 0 };
                let ext21_eax = if r.max_ext_leaf >= 0x8000_0021 { cpuid(0x8000_0021, 0).0 } else { 0 };
                let l7_edx = if cpuid(0, 0).0 >= 7 { cpuid(7, 0).3 } else { 0 };
                let l1_ecx = cpuid(1, 0).2;
                let tsc_rate_ok = r.edx & (1 << 4) != 0
                    && rdmsr_safe(MSR_TSC_RATIO).is_some() && wrmsr_safe(MSR_TSC_RATIO, 1 << 32);
                let c = decode_caps(r.eax, r.ebx, r.edx, ext1_edx, ext8_ebx, ext21_eax, l7_edx, l1_ecx, tsc_rate_ok);
                nasid = c.nasid;
                for (f, b) in [(c.npt, B_NPT), (c.nrips, B_NRIPS), (c.vmcb_clean, B_CLEAN), (c.flush_by_asid, B_FBA),
                               (c.decode_assists, B_DA), (c.pause_filter, B_PF), (c.tsc_rate, B_TSCR),
                               (c.v_spec_ctrl, B_VSPEC), (c.spec_ctrl, B_SPEC), (c.ibpb, B_IBPB),
                               (c.auto_ibrs, B_AIBRS), (c.rdtscp, B_RDTSCP), (c.xsave, B_XSAVE), (c.ssbd, B_SSBD)] {
                    if f { bits |= b; }
                }
                bits |= B_OK;
            }
            CAPS_NASID.store(nasid, Ordering::Relaxed);
            CAPS_BITS.store(bits, Ordering::Relaxed);
            CAPS_STATE.store(2, Ordering::Release);
        } else {
            while CAPS_STATE.load(Ordering::Acquire) != 2 { core::hint::spin_loop(); }
        }
    }
    let b = CAPS_BITS.load(Ordering::Relaxed);
    if b & B_OK == 0 { return None; }
    Some(HostCaps {
        nasid: CAPS_NASID.load(Ordering::Relaxed),
        npt: b & B_NPT != 0, nrips: b & B_NRIPS != 0, vmcb_clean: b & B_CLEAN != 0,
        flush_by_asid: b & B_FBA != 0, decode_assists: b & B_DA != 0, pause_filter: b & B_PF != 0,
        tsc_rate: b & B_TSCR != 0, v_spec_ctrl: b & B_VSPEC != 0, spec_ctrl: b & B_SPEC != 0,
        ibpb: b & B_IBPB != 0, ssbd: b & B_SSBD != 0, auto_ibrs: b & B_AIBRS != 0, rdtscp: b & B_RDTSCP != 0, xsave: b & B_XSAVE != 0,
    })
}

// ── Per-CPU enable / disable ─────────────────────────────────────────────────

static EPOCH: AtomicU64 = AtomicU64::new(1);
static EPOCH_SEEN: [AtomicU64; MAX_CPUS] = [const { AtomicU64::new(0) }; MAX_CPUS];
/// Physical address of each CPU's VMSAVE/VMLOAD host page (separate from VM_HSAVE_PA).
static HOST_PAGE: [AtomicU64; MAX_CPUS] = [const { AtomicU64::new(0) }; MAX_CPUS];

fn rdmsr_raw(msr: u32) -> u64 {
    let (lo, hi): (u32, u32);
    unsafe { asm!("rdmsr", in("ecx") msr, out("eax") lo, out("edx") hi, options(nomem, nostack, preserves_flags)); }
    ((hi as u64) << 32) | lo as u64
}
fn wrmsr_raw(msr: u32, v: u64) {
    unsafe { asm!("wrmsr", in("ecx") msr, in("eax") v as u32, in("edx") (v >> 32) as u32, options(nomem, nostack, preserves_flags)); }
}

/// Make sure SVM is enabled on this CPU (idempotent, one comparison on the fast path). The caller
/// has preemption off. Also turns AutoIBRS on where the CPU has it.
pub fn ensure_enabled(cpu: usize) -> Result<(), crate::svm::EnableErr> {
    let cpu = cpu.min(MAX_CPUS - 1);
    let ep = EPOCH.load(Ordering::Acquire);
    if crate::svm::enabled(cpu) && EPOCH_SEEN[cpu].load(Ordering::Relaxed) == ep { return Ok(()); }
    crate::svm::enable_this_cpu(cpu)?;
    if HOST_PAGE[cpu].load(Ordering::Relaxed) == 0 {
        let p = mm::buddy::alloc(0).ok_or(crate::svm::EnableErr::NoMemory)?;
        unsafe { core::ptr::write_bytes(mm::phys_to_virt(p) as *mut u8, 0, 4096); }
        HOST_PAGE[cpu].store(p as u64, Ordering::Relaxed);
    }
    if caps().map_or(false, |c| c.auto_ibrs) {
        let e = rdmsr_raw(MSR_EFER);
        if e & EFER_AIBRSE == 0 { wrmsr_raw(MSR_EFER, e | EFER_AIBRSE); }
    }
    EPOCH_SEEN[cpu].store(ep, Ordering::Relaxed);
    Ok(())
}

/// Switch SVM off on this CPU for good (kexec, reboot, power-off, panic): STGI first (a CPU that
/// diverted out of a CLGI window must not keep GIF clear), then EFER.SVME off. Safe to call
/// repeatedly and on CPUs without SVM; uses only plain MSR access.
pub fn emergency_disable() {
    if crate::svm::raw().ext1_ecx & (1 << 2) == 0 { return; }
    if let Some(e) = rdmsr_safe(MSR_EFER) {
        if e & EFER_SVME != 0 {
            unsafe { asm!("stgi", options(nomem, nostack)); }
            let _ = wrmsr_safe(MSR_EFER, e & !EFER_SVME);
        }
    }
    let cpu = unsafe { crate::smp::arch_cpu_id() }.min(MAX_CPUS - 1);
    EPOCH_SEEN[cpu].store(0, Ordering::Relaxed);
    crate::svm::disable_this_cpu(cpu);
}

/// S3 entry on the suspending CPU, before EFER is captured: SVM off here, and every CPU must
/// re-enable (VM_HSAVE_PA and EFER are lost on the way down).
pub fn suspend_prepare() {
    emergency_disable();
    EPOCH.fetch_add(1, Ordering::AcqRel);
}

/// S3 exit: the firmware reset every CPU, so no CPU is enabled any more.
pub fn resume_note() { EPOCH.fetch_add(1, Ordering::AcqRel); }

// ── Kick vector and NMI accounting ───────────────────────────────────────────

static KICKS: [AtomicU64; MAX_CPUS] = [const { AtomicU64::new(0) }; MAX_CPUS];
static NMIS: [AtomicU64; MAX_CPUS] = [const { AtomicU64::new(0) }; MAX_CPUS];
static NMI_CAPTURE: AtomicBool = AtomicBool::new(false);

/// Send the kick IPI (vector 0xFC) to logical CPU `cpu`; if it is in a guest, the INTR intercept
/// exits it, otherwise the handler is a no-op the run loop's flag check makes visible.
pub fn kick(cpu: usize) {
    let dest = crate::cpus::apic_id_of(cpu);
    if dest == crate::cpus::NO_APIC { return; }
    unsafe { crate::apic::send_ipi(dest, crate::apic::ICR_ASSERT | KICK_VECTOR); }
}
/// Kicks received by `cpu`.
pub fn kick_count(cpu: usize) -> u64 { KICKS[cpu.min(MAX_CPUS - 1)].load(Ordering::Relaxed) }
/// Called by the 0xFC handler.
pub(crate) fn kick_note(cpu: usize) { KICKS[cpu.min(MAX_CPUS - 1)].fetch_add(1, Ordering::Relaxed); }

/// While on, host NMIs are counted and swallowed (the svmswitch test sends its own).
pub fn nmi_capture(on: bool) { NMI_CAPTURE.store(on, Ordering::Release); }
pub fn nmi_count(cpu: usize) -> u64 { NMIS[cpu.min(MAX_CPUS - 1)].load(Ordering::Relaxed) }
/// Called first in the NMI handler: true = consumed.
pub(crate) fn nmi_hook(cpu: usize) -> bool {
    if !NMI_CAPTURE.load(Ordering::Acquire) { return false; }
    NMIS[cpu.min(MAX_CPUS - 1)].fetch_add(1, Ordering::Relaxed);
    true
}

// ── ASIDs: per-CPU generations ───────────────────────────────────────────────

/// Per-CPU ASID allocator state. ASID 0 is the host; guests get 1..nasid-1 handed out in order. When
/// they run out the generation advances and the next entry flushes every ASID of that CPU.
pub struct AsidCpu { gen: AtomicU64, next: AtomicU32 }
impl AsidCpu { pub const fn new() -> AsidCpu { AsidCpu { gen: AtomicU64::new(1), next: AtomicU32::new(1) } } }
static ASIDS: [AsidCpu; MAX_CPUS] = [const { AsidCpu::new() }; MAX_CPUS];

/// What a vCPU needs: (asid, generation, cpu it belongs to).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AsidSlot { pub asid: u32, pub gen: u64, pub cpu: usize }

/// Pure allocation step on one CPU's state. Returns the slot to use and the TLB_CTL value:
/// 0 nothing, 1 flush all ASIDs (new generation), `flush_asid` when `force_flush` asks for just this one.
pub fn asid_assign(state: &AsidCpu, cpu: usize, slot: AsidSlot, nasid: u32, flush_by_asid: bool, force_flush: bool)
    -> (AsidSlot, u8)
{
    let g = state.gen.load(Ordering::Relaxed);
    if slot.asid != 0 && slot.cpu == cpu && slot.gen == g {
        return (slot, if force_flush { if flush_by_asid { TLB_FLUSH_ASID } else { TLB_FLUSH_ALL_ASID } } else { 0 });
    }
    let mut n = state.next.load(Ordering::Relaxed);
    let mut gen = g;
    let mut tlb = 0;
    if n >= nasid.max(2) {
        gen += 1; n = 1; tlb = TLB_FLUSH_ALL_ASID;
        state.gen.store(gen, Ordering::Relaxed);
    }
    state.next.store(n + 1, Ordering::Relaxed);
    (AsidSlot { asid: n, gen, cpu }, tlb)
}

// ── The world switch ─────────────────────────────────────────────────────────

/// Register block shared with `vmrun.s` (offsets are fixed there).
#[repr(C)]
pub struct VmrunCtx {
    pub vmcb_pa: u64,
    pub host_vmcb_pa: u64,
    /// rbx rcx rdx rsi rdi rbp r8..r15 (rax lives in the VMCB).
    pub gpr: [u64; 14],
    pub spec_swap: u64,
    pub guest_spec: u64,
    pub host_spec: u64,
    /// Nonzero: IBPB right after the exit (kvm.srso=ibpb_exit), before any host branch runs.
    pub ibpb_exit: u64,
}
const _: () = assert!(core::mem::offset_of!(VmrunCtx, spec_swap) == 128 && core::mem::offset_of!(VmrunCtx, host_spec) == 144
    && core::mem::offset_of!(VmrunCtx, ibpb_exit) == 152);

/// One vCPU's hardware-facing state for `run`.
pub struct HwVcpu {
    /// Kernel virtual address of the VMCB page and its physical address.
    pub vmcb: *mut u8,
    pub vmcb_pa: u64,
    /// VM identity for the IBPB-on-switch rule (nonzero).
    pub vm_id: u64,
    pub gpr: [u64; 14],
    /// Guest XCR0 (0 = leave the host's).
    pub xcr0: u64,
    pub switch_tsc_aux: bool,
    pub tsc_aux: u64,
    /// Guest SPEC_CTRL for the MSR-swap mode (with V_SPEC_CTRL it lives in the VMCB save area).
    pub spec_ctrl: u64,
    /// The guest owns SPEC_CTRL directly (MSRPM bit clear): its value is live in the MSR / VMCB and read back after each exit.
    pub spec_pass: bool,
    /// Guest VIRT_SPEC_CTRL.SSBD: ORed into the SPEC_CTRL the guest runs with (never visible in `spec_ctrl`).
    pub virt_ssbd: bool,
    /// Ask for a TLB flush of this vCPU's ASID on the next entry (NPT change, flush protocol).
    pub flush: bool,
    pub asid: AsidSlot,
}
impl HwVcpu {
    pub fn new(vmcb: *mut u8, vmcb_pa: u64, vm_id: u64) -> HwVcpu {
        HwVcpu { vmcb, vmcb_pa, vm_id, gpr: [0; 14], xcr0: 0, switch_tsc_aux: false, tsc_aux: 0, spec_ctrl: 0, spec_pass: false, virt_ssbd: false, flush: false,
                 asid: AsidSlot::default() }
    }
}

/// Host state that must survive a guest entry unchanged on the same CPU.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct HostSnap {
    pub cr0: u64, pub cr3: u64, pub cr4: u64, pub efer: u64,
    pub fs_base: u64, pub gs_base: u64, pub kgs_base: u64,
    pub star: u64, pub lstar: u64, pub cstar: u64, pub sfmask: u64,
    pub sysenter_cs: u64, pub sysenter_esp: u64, pub sysenter_eip: u64,
    pub tsc_aux: u64, pub xcr0: u64, pub spec_ctrl: u64,
    pub gdtr: [u8; 10], pub idtr: [u8; 10], pub tr: u16, pub cs: u16, pub ss: u16, pub ds: u16, pub es: u16,
}

fn xgetbv0() -> u64 {
    let (lo, hi): (u32, u32);
    unsafe { asm!("xgetbv", in("ecx") 0u32, out("eax") lo, out("edx") hi, options(nomem, nostack, preserves_flags)); }
    ((hi as u64) << 32) | lo as u64
}
fn xsetbv0(v: u64) {
    unsafe { asm!("xsetbv", in("ecx") 0u32, in("eax") v as u32, in("edx") (v >> 32) as u32, options(nomem, nostack, preserves_flags)); }
}

/// Snapshot of the host state `run` promises to preserve (for the test and `run`'s own check mode).
pub fn host_snapshot(c: &HostCaps) -> HostSnap {
    let mut s = HostSnap::default();
    unsafe {
        asm!("mov {}, cr0", out(reg) s.cr0, options(nomem, nostack, preserves_flags));
        asm!("mov {}, cr3", out(reg) s.cr3, options(nomem, nostack, preserves_flags));
        asm!("mov {}, cr4", out(reg) s.cr4, options(nomem, nostack, preserves_flags));
        asm!("sgdt [{}]", in(reg) s.gdtr.as_mut_ptr(), options(nostack, preserves_flags));
        asm!("sidt [{}]", in(reg) s.idtr.as_mut_ptr(), options(nostack, preserves_flags));
        asm!("str {0:x}", out(reg) s.tr, options(nomem, nostack, preserves_flags));
        asm!("mov {0:x}, cs", out(reg) s.cs, options(nomem, nostack, preserves_flags));
        asm!("mov {0:x}, ss", out(reg) s.ss, options(nomem, nostack, preserves_flags));
        asm!("mov {0:x}, ds", out(reg) s.ds, options(nomem, nostack, preserves_flags));
        asm!("mov {0:x}, es", out(reg) s.es, options(nomem, nostack, preserves_flags));
    }
    s.efer = rdmsr_raw(MSR_EFER);
    s.fs_base = rdmsr_raw(0xC000_0100); s.gs_base = rdmsr_raw(0xC000_0101); s.kgs_base = rdmsr_raw(0xC000_0102);
    s.star = rdmsr_raw(0xC000_0081); s.lstar = rdmsr_raw(0xC000_0082); s.cstar = rdmsr_raw(0xC000_0083);
    s.sfmask = rdmsr_raw(0xC000_0084);
    s.sysenter_cs = rdmsr_raw(0x174); s.sysenter_esp = rdmsr_raw(0x175); s.sysenter_eip = rdmsr_raw(0x176);
    if c.rdtscp { s.tsc_aux = rdmsr_raw(MSR_TSC_AUX); }
    if s.cr4 & (1 << 18) != 0 { s.xcr0 = xgetbv0(); }
    if c.spec_ctrl { s.spec_ctrl = rdmsr_raw(MSR_SPEC_CTRL); }
    s
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RunErr { Enable(crate::svm::EnableErr), NoSvm }

#[derive(Clone, Copy, Debug)]
pub struct RunOut {
    /// CPU the entry ran on.
    pub cpu: usize,
    /// check mode: bit0 caller-saved register leaked a guest value, bits1..6 callee-saved clobbered.
    pub abi_bad: u64,
    /// check mode: host state differed after the exit.
    pub state_changed: bool,
    /// The abort check inside the CLGI window fired: no guest code ran, the VMCB is untouched.
    pub aborted: bool,
}

/// kvm.srso: IBPB on every #VMEXIT (default; protects the host from guest-trained predictors, SRSO included).
/// Off assumes trusted guests. Set once at boot by the kernel from the command line.
static IBPB_EXIT: AtomicBool = AtomicBool::new(true);
pub fn set_ibpb_exit(on: bool) { IBPB_EXIT.store(on, Ordering::Relaxed); }
pub fn ibpb_exit() -> bool { IBPB_EXIT.load(Ordering::Relaxed) }
static IBPB_EXITS: [AtomicU64; MAX_CPUS] = [const { AtomicU64::new(0) }; MAX_CPUS];
/// IBPBs issued on the exit path since boot (all CPUs).
pub fn ibpb_exit_count() -> u64 { IBPB_EXITS.iter().map(|a| a.load(Ordering::Relaxed)).sum() }
/// Host SPEC_CTRL as first seen (u64::MAX = not read yet); the kernel never writes it, so the swap is skipped while both sides are 0.
static HOST_SPEC: AtomicU64 = AtomicU64::new(u64::MAX);
static LAST_VM: [AtomicU64; MAX_CPUS] = [const { AtomicU64::new(0) }; MAX_CPUS];
static LAST_VMCB: [AtomicU64; MAX_CPUS] = [const { AtomicU64::new(0) }; MAX_CPUS];

/// Enter the guest once and return at the next #VMEXIT (exit code and info are in the VMCB). The
/// caller has filled the VMCB (intercepts incl. VMRUN, INTR and NMI, V_INTR_MASKING, guest state).
/// `check` adds the ABI canary and the host-state comparison. `abort` is evaluated once more with interrupts and GIF off
/// (after the caller's own pre-entry check): true = return `aborted` without entering. Preemption is off for the entry and
/// restored (with a possible reschedule) on return; the vCPU may be on another CPU next time.
///
/// # Safety
/// `hw.vmcb` is a valid VMCB page that no other CPU is running; ring 0.
pub unsafe fn run(hw: &mut HwVcpu, check: bool, abort: Option<&dyn Fn() -> bool>) -> Result<RunOut, RunErr> {
    let c = caps().ok_or(RunErr::NoSvm)?;
    sched::preempt_disable();
    let cpu = crate::smp::arch_cpu_id().min(MAX_CPUS - 1);
    if let Err(e) = ensure_enabled(cpu) { sched::preempt_enable(); return Err(RunErr::Enable(e)); }

    // Close the window first: a kick IPI sent after the caller's pre-entry check stays pending behind IF=0/GIF=0 and makes
    // the guest exit the moment VMRUN sets GIF; the abort check below sees every request published before the IPI.
    let mut flags: u64;
    asm!("pushfq", "pop {}", "cli", out(reg) flags);
    asm!("clgi", options(nomem, nostack));
    if let Some(a) = abort {
        if a() {
            asm!("stgi", "sti", "nop", "nop", "cli", options(nomem, nostack));
            if flags & (1 << 9) != 0 { asm!("sti", options(nomem, nostack)); }
            sched::preempt_enable();
            return Ok(RunOut { cpu, abi_bad: 0, state_changed: false, aborted: true });
        }
    }

    // ASID generation and TLB control, VMCB clean bits, IBPB on a switch to another VM.
    let (slot, tlb) = asid_assign(&ASIDS[cpu], cpu, hw.asid, c.nasid, c.flush_by_asid, hw.flush);
    let moved_vmcb = LAST_VMCB[cpu].load(Ordering::Relaxed) != hw.vmcb_pa;
    let moved = hw.asid.cpu != cpu || hw.asid.asid == 0 || LAST_VMCB[cpu].load(Ordering::Relaxed) != hw.vmcb_pa;
    hw.asid = slot;
    hw.flush = false;
    (hw.vmcb.add(VMCB_ASID) as *mut u32).write_volatile(slot.asid);
    hw.vmcb.add(VMCB_TLB_CTL).write_volatile(tlb);
    if moved && c.vmcb_clean { (hw.vmcb.add(VMCB_CLEAN) as *mut u32).write_volatile(0); }
    LAST_VMCB[cpu].store(hw.vmcb_pa, Ordering::Relaxed);
    // A different VMCB (another vCPU or VM) on this CPU: the previous guest's predictions must not steer this one. With
    // ibpb_exit the barrier already ran at the previous exit, so it is not repeated here.
    let switched = LAST_VM[cpu].swap(hw.vm_id, Ordering::Relaxed) != hw.vm_id || moved_vmcb;
    let ibpb_exit = c.ibpb && IBPB_EXIT.load(Ordering::Relaxed);
    if switched && c.ibpb && !ibpb_exit { wrmsr_raw(MSR_PRED_CMD, 1); }

    // Guest SPEC_CTRL as it must be while the guest runs: its own value plus VIRT_SSBD's bit.
    let virt = if hw.virt_ssbd && c.ssbd { 4u64 } else { 0 };
    let eff = hw.spec_ctrl | virt;
    if c.spec_ctrl && HOST_SPEC.load(Ordering::Relaxed) == u64::MAX { HOST_SPEC.store(rdmsr_raw(MSR_SPEC_CTRL), Ordering::Relaxed); }
    let host_nz = c.spec_ctrl && HOST_SPEC.load(Ordering::Relaxed) != 0;
    // MSR swap only while the guest or the host has something in SPEC_CTRL; with V_SPEC_CTRL the hardware swaps it.
    let swap = c.spec_ctrl && !c.v_spec_ctrl && (hw.spec_pass || eff != 0 || host_nz);
    if c.v_spec_ctrl { (hw.vmcb.add(VMCB_SPEC_CTRL) as *mut u64).write_volatile(eff); }
    let mut ctx = VmrunCtx { vmcb_pa: hw.vmcb_pa, host_vmcb_pa: HOST_PAGE[cpu].load(Ordering::Relaxed), gpr: hw.gpr,
                             spec_swap: swap as u64, guest_spec: eff, host_spec: 0, ibpb_exit: ibpb_exit as u64 };
    let before = if check { Some(host_snapshot(&c)) } else { None };
    let host_xcr0 = if hw.xcr0 != 0 && c.xsave { let h = xgetbv0(); if h != hw.xcr0 { xsetbv0(hw.xcr0); } h } else { 0 };
    let host_aux = if hw.switch_tsc_aux && c.rdtscp { let h = rdmsr_raw(MSR_TSC_AUX); wrmsr_raw(MSR_TSC_AUX, hw.tsc_aux); h } else { 0 };
    if swap {
        ctx.host_spec = rdmsr_raw(MSR_SPEC_CTRL);
        if ctx.host_spec != eff { wrmsr_raw(MSR_SPEC_CTRL, eff); }
    }

    let abi_bad = if check { svm_vmrun_canary(&mut ctx) } else { svm_vmrun_asm(&mut ctx); 0 };

    if hw.switch_tsc_aux && c.rdtscp { wrmsr_raw(MSR_TSC_AUX, host_aux); }
    if hw.xcr0 != 0 && c.xsave && host_xcr0 != 0 && host_xcr0 != hw.xcr0 { xsetbv0(host_xcr0); }
    let state_changed = match before { Some(b) => host_snapshot(&c) != b, None => false };
    hw.gpr = ctx.gpr;
    if ibpb_exit { IBPB_EXITS[cpu].fetch_add(1, Ordering::Relaxed); }
    // Read the guest's value back only when it can have changed it itself (direct access); else the intercept path owns it.
    if hw.spec_pass {
        let v = if c.v_spec_ctrl { (hw.vmcb.add(VMCB_SPEC_CTRL) as *const u64).read_volatile() } else if swap { ctx.guest_spec } else { hw.spec_ctrl | virt };
        hw.spec_ctrl = v & !virt;
    }
    // STGI, then always one interrupt window (also for a caller that runs with IF=0): whatever made
    // the guest exit through INTR is pending and must be taken now, or the next entry exits again.
    asm!("stgi", "sti", "nop", "nop", "cli", options(nomem, nostack));
    if flags & (1 << 9) != 0 { asm!("sti", options(nomem, nostack)); }
    sched::preempt_enable();
    Ok(RunOut { cpu, abi_bad, state_changed, aborted: false })
}
