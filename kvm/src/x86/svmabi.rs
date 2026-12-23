//! Plain data types the AMD SVM host side (`arch_x86_64::kvm::svm`) and the KVM body share (modsplit2 K5): they live in this
//! pure crate so the loadable `kvm` module and the kernel agree on one definition (the module reaches the world switch
//! through `kapi_kvm_x86_*` with pointers to these).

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
    /// TSC_RATIO MSR present AND accepts a write (an outer hypervisor may refuse it).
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

/// What a vCPU needs: (asid, generation, cpu it belongs to).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AsidSlot { pub asid: u32, pub gen: u64, pub cpu: usize }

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
    /// Guest DR0-3. VMRUN switches only DR6 and DR7: `dr_load` writes these four before the entry, `dr_save` reads them
    /// back after the exit (the run loop lets the guest access debug registers for that entry).
    pub dr: [u64; 4],
    pub dr_load: bool,
    pub dr_save: bool,
    /// TSC_RATIO for this vCPU, 0 = 1.0. Only with `HostCaps::tsc_rate`, and below 1 << 40.
    pub tsc_ratio: u64,
}
impl HwVcpu {
    pub fn new(vmcb: *mut u8, vmcb_pa: u64, vm_id: u64) -> HwVcpu {
        HwVcpu { vmcb, vmcb_pa, vm_id, gpr: [0; 14], xcr0: 0, switch_tsc_aux: false, tsc_aux: 0, spec_ctrl: 0, spec_pass: false, virt_ssbd: false, flush: false,
                 asid: AsidSlot::default(), dr: [0; 4], dr_load: false, dr_save: false, tsc_ratio: 0 }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RunErr { Enable(EnableErr), NoSvm }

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

/// Raw SVM probe inputs of the BSP.
#[derive(Clone, Copy, Debug, Default)]
pub struct Raw { pub max_ext_leaf: u32, pub ext1_ecx: u32, pub eax: u32, pub ebx: u32, pub edx: u32, pub vm_cr: u64 }

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EnableErr { NoSvm, DisabledByFirmware, NoMemory, HsaveRejected, EferRejected }
