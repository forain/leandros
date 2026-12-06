//! aarch64 per-VM state: VMID allocation, VTTBR/VTCR, stage-2 TLB maintenance.
use super::*;
use ::kvm::s2::Stage2;
use ::kvm::vmid::{VmidAlloc, VmidSlot};

/// 8-bit VMIDs: valid on every CPU (ID_AA64MMFR1_EL1.VMIDBits >= 8).
static VMIDS: Mutex<VmidAlloc> = Mutex::new(VmidAlloc::new(8));

pub struct VmArch {
    pub vmid: Mutex<VmidSlot>,
    pub vttbr: AtomicU64,
    /// VTCR_EL2 for this VM (8-bit VMIDs, so VS=0), loaded on every entry.
    pub vtcr: u64,
}

impl VmArch {
    pub(in super::super) fn new(s2: &Stage2<vm::KFrames, S2Fmt>) -> VmArch {
        // Linux: no VMID is taken at creation. Each vCPU entry takes one from the current
        // generation (`vmid_enter`); running out rolls the generation over with a full TLB
        // flush, so any number of VMs can exist.
        VmArch { vmid: Mutex::new(VmidSlot::default()), vttbr: AtomicU64::new(s2.vttbr(0)), vtcr: s2.vtcr_with(parange(), false) }
    }
}

impl Vm {
    pub fn vttbr(&self) -> u64 { self.arch.vttbr.load(Ordering::Acquire) }
    /// VTTBR for a stage-2 TLBI after table writes: order the writes before the VMID read
    /// (as Linux __kvm_tlb_flush_vmid_ipa), so a concurrent vmid_enter cannot hand us a stale VMID.
    pub fn vttbr_fenced(&self) -> u64 {
        core::sync::atomic::fence(Ordering::SeqCst);
        self.arch.vttbr.load(Ordering::SeqCst)
    }

    /// A vCPU is about to enter the guest: make sure the VM owns a VMID of the current
    /// generation (rolling over with a TLB flush when the space is full), mark it running
    /// and return it with the VTTBR value to load. Pair with `vmid_exit`.
    pub fn vmid_enter(&self) -> (u16, u64) {
        let mut al = VMIDS.lock();
        let mut slot = self.arch.vmid.lock();
        let (vmid, flush) = al.get(&mut slot).expect("kvm: every VMID is running");
        al.enter(vmid);
        // The flush runs under the allocator lock: no vCPU can use a new VMID before it.
        if flush { unsafe { arch_aarch64::kvm::tlb::tlbi_all(); } }
        let vt = (self.arch.vttbr.load(Ordering::Relaxed) & !(0xffffu64 << 48)) | (vmid as u64) << 48;
        self.arch.vttbr.store(vt, Ordering::Release);
        (vmid, vt)
    }

    pub fn vmid_exit(&self, vmid: u16) { VMIDS.lock().exit(vmid); }

    /// Stage-2 TLB invalidation of one page / a range after table writes.
    pub(in super::super) fn tlb_ipa(&self, page: u64) {
        unsafe { arch_aarch64::kvm::tlb::tlbi_ipa(self.vttbr_fenced(), page); }
    }
    pub(in super::super) fn tlb_range(&self, ipa: u64, len: u64) {
        unsafe { arch_aarch64::kvm::tlb::tlbi_range(self.vttbr_fenced(), ipa, len); }
    }
    /// Last step of `Drop for Vm`: invalidate the whole VMID and give it back.
    pub(in super::super) fn arch_release(&mut self) {
        unsafe { arch_aarch64::kvm::tlb::tlbi_vmid(self.arch.vttbr.load(Ordering::Relaxed)); }
        VMIDS.lock().release(self.arch.vmid.get_mut());
    }
}
