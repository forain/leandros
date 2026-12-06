//! x86_64 backend stub. The svm lanes (orch/designs/svm.md) fill this in; until then the host is
//! never "ready", so /dev/kvm is not registered (open = ENOENT) and KVM_CREATE_VM can not be reached
//! (it answers ENODEV if it ever is). Nothing here runs at boot on x86.
use super::*;
use ::kvm::s2::Stage2;

/// Per-VM architecture state (filled in by the svm lanes).
pub struct VmArch;
impl VmArch {
    pub(super) fn new(_s2: &Stage2<vm::KFrames>) -> VmArch { VmArch }
}

/// Per-vCPU run-loop state (filled in by the svm lanes).
#[derive(Default)]
pub struct RunState { pub total_exits: u64 }

/// This backend cannot create VMs yet: KVM_CREATE_VM answers ENODEV.
pub(super) const HAS_VM: bool = false;

/// Boot report of the SVM probe (arch_x86_64::svm ran on every CPU already): the parsed capabilities of
/// the BSP and the per-CPU enable self-test result. Silent without SVM (Intel, TCG).
pub(super) fn early() {
    use ::kvm::x86::caps::{SvmCaps, SvmRaw, SvmUnavail};
    let r = arch_x86_64::svm::raw();
    if r.ext1_ecx & (1 << 2) == 0 { return; }
    let raw = SvmRaw { max_ext_leaf: r.max_ext_leaf, ext1_ecx: r.ext1_ecx, eax: r.eax, ebx: r.ebx, edx: r.edx, vm_cr: r.vm_cr };
    match SvmCaps::parse(&raw) {
        Ok(c) => {
            let mut s = alloc::string::String::new();
            for n in c.names() { s.push(' '); s.push_str(n); }
            let (ok, bad) = arch_x86_64::svm::selftest_counts();
            serial_print_str(&alloc::format!(
                "[KVM] SVM rev {} asids {} (guest 1..{}) features {:#010x}:{}\n[KVM] SVM per-CPU enable: {} ok, {} failed\n",
                c.revision, c.nasid, c.max_guest_asid(), c.features, s, ok, bad));
        }
        Err(SvmUnavail::DisabledByFirmware { locked }) =>
            serial_print_str(&alloc::format!("[KVM] SVM disabled by firmware (VM_CR.SVMDIS, locked={})\n", locked)),
        Err(e) => serial_print_str(&alloc::format!("[KVM] SVM unusable: {:?}\n", e)),
    }
}

pub(super) fn host_ready() -> bool { false }
pub(super) fn install_backends() {}
pub(super) fn post_init() {}
pub(super) fn ipa_max_bits() -> u32 { 48 }
pub(super) fn check_extension(_c: u32) -> Option<i32> { None }
pub(super) fn clean_to_poc(_pa: usize) {}
pub(super) fn sync_icache() {}
pub(super) fn is_gicv_pa(_pa: u64) -> bool { false }

impl Vm {
    pub(super) fn tlb_ipa(&self, _page: u64) {}
    pub(super) fn tlb_range(&self, _ipa: u64, _len: u64) {}
    pub(super) fn arch_release(&mut self) {}
    // MTE is an arm64 feature: never enabled here.
    pub fn mte(&self) -> bool { false }
    pub(super) fn mte_copy_tags(&self, _c: &KvmArmCopyMteTags) -> isize { -25 }
    pub(super) fn enable_mte(&self, _c: &KvmEnableCap) -> isize { -22 }
    pub(super) fn slots_mte_ok(&self) -> bool { true }
    pub(super) fn range_mte_ok(_hva: u64, _len: u64) -> bool { true }
    pub(super) fn mte_prepare(&self, _pa: u64) -> bool { true }
}
