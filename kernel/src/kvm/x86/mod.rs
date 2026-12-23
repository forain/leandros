//! x86_64 backend stub. The svm lanes (orch/designs/svm.md) fill this in; until then the host is
//! never "ready", so /dev/kvm is not registered (open = ENOENT) and KVM_CREATE_VM can not be reached
//! (it answers ENODEV if it ever is). Nothing here runs at boot on x86.
use super::*;
use ::kvm::s2::{Npf, Npt4, Stage2};
use ::kvm::x86::flush::{flush_all, FlushGen, VcpuFlush};

pub(super) mod apic;
mod ioctl;
mod run;
pub(super) mod smm;
mod state;
mod time;
pub(super) mod uapi;

pub(super) use state::XState;

/// Nested page table format of this backend: x86-64 4-level, 4 KiB leaves and 2 MiB blocks, GPAs capped at 48 bits.
pub type S2Fmt = Npt4;

/// Per-VM architecture state (filled in by the svm lanes).
pub struct VmArch {
    /// NPT flush generation (`kvm::x86::flush`): bumped by every table write that removes or
    /// downgrades a mapping; the run loop calls `flush_enter`/`flush_exit` around VMRUN.
    pub flush_gen: FlushGen,
    /// Indexed by vCPU id.
    pub flush: [VcpuFlush; KVM_MAX_VCPUS as usize],
    /// Masterclock and TSC write sync (`time.rs`); `time_gen` is bumped by KVM_SET_CLOCK so every vCPU republishes its kvmclock record.
    pub time: Mutex<time::VmTime>,
    pub time_gen: AtomicU32,
    /// The in-kernel interrupt controllers (`apic.rs`).
    pub apic: apic::VmApic,
    /// The address space of SMM (`smm.rs`), and the vCPUs that are in it.
    pub smm: Option<Arc<Vm>>,
    pub in_smm: [AtomicBool; KVM_MAX_VCPUS as usize],
}
impl VmArch {
    pub(super) fn new(_s2: &Stage2<vm::KFrames, S2Fmt>) -> VmArch {
        VmArch { flush_gen: FlushGen::new(), flush: [const { VcpuFlush::new() }; KVM_MAX_VCPUS as usize],
                time: Mutex::new(time::VmTime::new()), time_gen: AtomicU32::new(0), apic: apic::VmApic::new(),
                smm: None, in_smm: [const { AtomicBool::new(false) }; KVM_MAX_VCPUS as usize] }
    }
}

/// Per-vCPU state: the whole x86 vCPU (VMCB, registers, tables) behind the `Vcpu::run` mutex, which KVM_RUN holds
/// for its whole duration like Linux's vcpu->mutex.
#[derive(Default)]
pub struct RunState { pub total_exits: u64, pub st: Option<Box<XState>> }

/// The lock of [`RunState`]. It sleeps, like Linux's `vcpu->mutex`, and does not count as a held spin lock: KVM_RUN keeps it
/// while the guest runs. Its users are inside `Finish`, so a killed holder still drops the guard.
///
/// Not fair: a waiter polls every millisecond, and a thread that calls KVM_RUN in a loop can take the lock again each time
/// before it looks. Linux's mutex would hand it over. A VMM uses a vCPU from its own thread, and one that wants the state
/// from another one kicks that thread out of KVM_RUN first, so nothing is queued here.
pub struct RunLock {
    held: AtomicBool,
    /// Waiters with a signal: KVM_RUN returns -EINTR and stays out until they had their turn.
    leave: AtomicU32,
    v: core::cell::UnsafeCell<RunState>,
}
unsafe impl Sync for RunLock where RunState: Send {}
pub struct RunGuard<'a>(&'a RunLock, core::marker::PhantomData<*mut ()>);
impl RunLock {
    pub fn new(v: RunState) -> Self { RunLock { held: AtomicBool::new(false), leave: AtomicU32::new(0), v: core::cell::UnsafeCell::new(v) } }
    fn try_lock(&self) -> Option<RunGuard<'_>> {
        self.held.compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed).ok().map(|_| RunGuard(self, core::marker::PhantomData))
    }
    fn nap() {
        kenv::block_on_poll_prepare_masked(kenv::monotonic_ns() + 1_000_000, 0);
        kenv::block_on_poll_commit();
    }
    /// For the state ioctls: like Linux `mutex_lock_killable`, -EINTR only when the process is dying, since a VMM does not
    /// expect EINTR from KVM_GET_REGS. Any other signal has to wait for the end of the ioctl, and a SIGSTOP that only this
    /// thread has got stops the group (and so ends the holder's KVM_RUN) only when this thread takes it on its way to user
    /// space. So the waiter then asks the holder to leave: `kick` gets it out of the guest or its sleep.
    pub fn lock(&self, kick: impl Fn()) -> Result<RunGuard<'_>, isize> {
        let mut asked = false;
        let r = loop {
            if let Some(g) = self.try_lock() { break Ok(g); }
            if kenv::fatal_signal_pending() { break Err(-state::EINTR); }
            if !asked && kenv::signal_pending() {
                asked = true;
                self.leave.fetch_add(1, Ordering::SeqCst); // before the kick, see `asked_to_leave`
                kick();
            }
            Self::nap();
        };
        if asked { self.leave.fetch_sub(1, Ordering::SeqCst); }
        r
    }
    /// For KVM_RUN, which may return -EINTR for every signal and for a group stop.
    pub fn lock_for_run(&self) -> Result<RunGuard<'_>, isize> {
        loop {
            if !self.asked_to_leave() { if let Some(g) = self.try_lock() { return Ok(g); } }
            if kenv::signal_pending() { return Err(-state::EINTR); }
            Self::nap();
        }
    }
    /// The run loop checks this wherever it checks for a signal, also after `in_guest` is set.
    pub fn asked_to_leave(&self) -> bool { self.leave.load(Ordering::SeqCst) != 0 }
}
impl core::ops::Deref for RunGuard<'_> { type Target = RunState; fn deref(&self) -> &RunState { unsafe { &*self.0.v.get() } } }
impl core::ops::DerefMut for RunGuard<'_> { fn deref_mut(&mut self) -> &mut RunState { unsafe { &mut *self.0.v.get() } } }
impl Drop for RunGuard<'_> { fn drop(&mut self) { self.0.held.store(false, Ordering::Release); } }

pub(super) const HAS_VM: bool = true;

/// Boot report of the SVM probe (arch_x86_64::svm ran on every CPU already): the parsed capabilities of
/// the BSP and the per-CPU enable self-test result. Silent without SVM (Intel, TCG).
pub(super) fn early() {
    use ::kvm::x86::caps::{SvmCaps, SvmRaw, SvmUnavail};
    let r = kenv::x86::svm_raw();
    if r.ext1_ecx & (1 << 2) == 0 { return; }
    let raw = SvmRaw { max_ext_leaf: r.max_ext_leaf, ext1_ecx: r.ext1_ecx, eax: r.eax, ebx: r.ebx, edx: r.edx, vm_cr: r.vm_cr };
    match SvmCaps::parse(&raw) {
        Ok(c) => {
            let mut s = alloc::string::String::new();
            for n in c.names() { s.push(' '); s.push_str(n); }
            let (ok, bad) = kenv::x86::svm_selftest_counts();
            serial_print_str(&alloc::format!(
                "[KVM] SVM rev {} asids {} (guest 1..{}) features {:#010x}:{}\n[KVM] SVM per-CPU enable: {} ok, {} failed\n",
                c.revision, c.nasid, c.max_guest_asid(), c.features, s, ok, bad));
        }
        Err(SvmUnavail::DisabledByFirmware { locked }) =>
            serial_print_str(&alloc::format!("[KVM] SVM disabled by firmware (VM_CR.SVMDIS, locked={})\n", locked)),
        Err(e) => serial_print_str(&alloc::format!("[KVM] SVM unusable: {:?}\n", e)),
    }
}

/// An `on|off` option of the kernel command line, default off. `opt` ends with the `=`.
fn opt_on(opt: &str) -> bool {
    match kenv::boot_cmdline().and_then(|l| l.split_ascii_whitespace().filter_map(|t| t.strip_prefix(opt)).last()) {
        None | Some("off") => false,
        Some("on") => true,
        Some(_) => {
            serial_print_str("[KVM] ");
            serial_print_str(opt);
            serial_print_str(" unknown value, using off (valid: on, off)\n");
            false
        }
    }
}

/// /dev/kvm exists on a host whose SVM probe found NPT. Without NRIP save (TCG) the run loop decodes instruction lengths itself.
pub(super) fn host_ready() -> bool {
    kenv::x86::caps().map_or(false, |c| c.npt)
}
/// `kvm.srso=ibpb_exit|off` (default ibpb_exit): IBPB on every #VMEXIT. `off` is for hosts that only run trusted guests.
fn srso_knob() {
    let v = kenv::boot_cmdline().and_then(|l| l.split_ascii_whitespace().filter_map(|t| t.strip_prefix("kvm.srso=")).last());
    let on = match v { None | Some("ibpb_exit") => true, Some("off") => false, Some(_) => {
        serial_print_str("[KVM] kvm.srso: unknown value, using ibpb_exit (valid: ibpb_exit, off)\n"); true } };
    kenv::x86::set_ibpb_exit(on);
    if kenv::x86::caps().map_or(false, |c| !c.ibpb) && on {
        serial_print_str("[KVM] kvm.srso=ibpb_exit but the CPU has no IBPB: nothing to issue\n");
    } else {
        serial_print_str(if on { "[KVM] kvm.srso=ibpb_exit: IBPB on every VM exit (guests are untrusted)\n" }
                         else { "[KVM] kvm.srso=off: no IBPB on VM exit (trusted guests only)\n" });
    }
}
/// `kvm.large_pages=on|off` (default off): guest memory in 2 MiB entries where the VMM's memory allows it.
static LARGE: AtomicBool = AtomicBool::new(false);
/// Such entries made since boot (`CAP_LEANDROS_BLOCKS`).
pub(super) static BLOCKS: AtomicU32 = AtomicU32::new(0);
pub(super) fn large_pages() -> bool { LARGE.load(Ordering::Relaxed) }
fn large_knob() {
    if !opt_on("kvm.large_pages=") { return; }
    LARGE.store(true, Ordering::Relaxed);
    serial_print_str("[KVM] kvm.large_pages=on: guest memory in 2 MiB entries where possible\n");
}
pub(super) fn install_backends() {
    time::knob();
    apic::knob();
    srso_knob();
    large_knob();
    smm::knob();
    set_run_fn(run::run);
    set_kick_fn(run::kick);
    kenv::set_kick_hook(run::kick_cpu);
}
pub(super) fn post_init() {}
pub(super) fn ipa_max_bits() -> u32 { 48 }
pub(super) fn mmap_size() -> usize { 8192 }
pub const CAP_LEANDROS_SRSO: usize = 0x7ff0_0001;
pub const CAP_LEANDROS_IBPB_EXITS: usize = 0x7ff0_0002;
pub const CAP_LEANDROS_VMS: usize = 0x7ff0_0003;
/// 0: `kvm.large_pages` is off. Else 1 + the 2 MiB entries made since boot.
pub const CAP_LEANDROS_BLOCKS: usize = 0x7ff0_0004;
/// KVM_CHECK_EXTENSION on x86 (svm-A.md 2.1 "Caps nonzero in M1"); everything not listed answers 0.
pub(super) fn check_extension(c: u32) -> Option<i32> {
    use uapi::*;
    use ::kvm::abi::cap::*;
    let c = c as usize;
    Some(match c {
        x if x == KVM_CAP_USER_MEMORY as usize || x == KVM_CAP_IOEVENTFD as usize || x == KVM_CAP_IMMEDIATE_EXIT as usize
            || x == KVM_CAP_READONLY_MEM as usize || x == KVM_CAP_INTERNAL_ERROR_DATA as usize || x == KVM_CAP_MP_STATE as usize
            || x == KVM_CAP_DESTROY_MEMORY_REGION_WORKS as usize || x == KVM_CAP_JOIN_MEMORY_REGIONS_WORKS as usize
            || x == KVM_CAP_ENABLE_CAP_VM as usize || x == KVM_CAP_MANUAL_DIRTY_LOG_PROTECT2 as usize
            || x == KVM_CAP_IOEVENTFD_ANY_LENGTH as usize || x == KVM_CAP_VCPU_EVENTS as usize
            || x == KVM_CAP_IRQCHIP as usize || x == KVM_CAP_IRQFD as usize || x == KVM_CAP_SIGNAL_MSI as usize => 1,
        x if x == KVM_CAP_IRQ_ROUTING as usize => KVM_MAX_IRQ_ROUTES as i32,
        KVM_CAP_PIT | KVM_CAP_PIT2 | KVM_CAP_PIT_STATE2 | KVM_CAP_REINJECT_CONTROL => apic::offered() as i32,
        KVM_CAP_IRQ_INJECT_STATUS | KVM_CAP_IRQFD_RESAMPLE | KVM_CAP_SPLIT_IRQCHIP | KVM_CAP_TSC_DEADLINE_TIMER => 1,
        KVM_CAP_X2APIC_API => apic::X2APIC_API_VALID as i32,
        x if x == KVM_CAP_NR_VCPUS as usize || x == KVM_CAP_MAX_VCPUS as usize || x == KVM_CAP_MAX_VCPU_ID => KVM_MAX_VCPUS as i32,
        x if x == KVM_CAP_NR_MEMSLOTS as usize => KVM_NR_MEMSLOTS as i32,
        KVM_CAP_EXT_CPUID | KVM_CAP_SET_TSS_ADDR | KVM_CAP_SET_IDENTITY_MAP_ADDR | KVM_CAP_ADJUST_CLOCK | KVM_CAP_DEBUGREGS
        | KVM_CAP_XSAVE | KVM_CAP_XCRS | KVM_CAP_GET_TSC_KHZ | KVM_CAP_KVMCLOCK_CTRL | KVM_CAP_GET_MSR_FEATURES | KVM_CAP_NOP_IO_DELAY
        | KVM_CAP_USER_NMI | KVM_CAP_X86_ROBUST_SINGLESTEP => 1,
        KVM_CAP_MCE => ::kvm::x86::msr::MsrFile::mce_cap_supported() as i32,
        KVM_CAP_VM_TYPES => 1,
        KVM_CAP_X86_SMM => smm::on() as i32,
        KVM_CAP_MULTI_ADDRESS_SPACE => if smm::on() { 2 } else { 0 },
        KVM_CAP_TSC_CONTROL => time::scaling() as i32,
        // LeandrOS private, read-only: 1 = IBPB on every exit (kvm.srso=ibpb_exit), 0 = off; and the exit-IBPB count (low 31 bits).
        CAP_LEANDROS_SRSO => kenv::x86::ibpb_exit() as i32,
        CAP_LEANDROS_IBPB_EXITS => (kenv::x86::ibpb_exit_count() & 0x7fff_ffff) as i32,
        CAP_LEANDROS_BLOCKS => if large_pages() { 1 + (BLOCKS.load(Ordering::Relaxed) & 0x3fff_ffff) as i32 } else { 0 },
        // Private too: VMs of all users that exist now, for the leak tests; 0 for everybody but root.
        CAP_LEANDROS_VMS => if kenv::host_admin() { super::vm::NVMS.load(Ordering::Acquire) as i32 } else { 0 },
        _ => 0,
    })
}
pub(super) fn clean_to_poc(_pa: usize) {}
pub(super) fn sync_icache() {}
pub(super) fn is_gicv_pa(_pa: u64) -> bool { false }

pub(super) fn dev_ioctl(cmd: usize, arg: usize) -> Option<isize> { ioctl::dev_ioctl(cmd, arg) }
pub(super) fn vm_ioctl(vm: &Arc<Vm>, cmd: usize, arg: usize) -> Option<isize> { ioctl::vm_ioctl(vm, cmd, arg) }
pub(super) fn vcpu_ioctl(v: &Arc<Vcpu>, cmd: usize, arg: usize) -> Option<isize> { ioctl::vcpu_ioctl(v, cmd, arg) }

impl Vm {
    /// Right before VMRUN of vCPU `id` (interrupts off): true = set the VMCB TLB_CONTROL flush
    /// (the guest's ASID) for this entry.
    pub fn flush_enter(&self, id: usize) -> bool { self.arch.flush[id].enter(&self.arch.flush_gen) }
    /// After #VMEXIT of vCPU `id`.
    pub fn flush_exit(&self, id: usize) { self.arch.flush[id].exit(); }

    /// NPT flush after table writes that removed or downgraded mappings: generation + kick + wait.
    /// Returns once no vCPU can still use an old translation, so the caller may unpin frames.
    /// A nested translation is cached by (ASID, GPA): the whole guest is flushed on the next entry
    /// (no per-GPA INVLPGA for nested entries), which is also why range and page share this.
    fn npt_flush(&self) {
        // No allocation: write-back gets here when memory is short.
        let vcpus: [Option<Arc<Vcpu>>; KVM_MAX_VCPUS as usize] = core::array::from_fn(|i| self.vcpu(i));
        let flush: [&VcpuFlush; KVM_MAX_VCPUS as usize] = self.arch.flush.each_ref();
        flush_all(&self.arch.flush_gen, &flush, |i| { if let Some(v) = &vcpus[i] { (kick_fn())(v); } }, core::hint::spin_loop);
    }
    pub(super) fn tlb_ipa(&self, _page: u64) { self.npt_flush(); }
    pub(super) fn tlb_range(&self, _ipa: u64, _len: u64) { self.npt_flush(); }

    /// #NPF (exit 0x400): EXITINFO1/EXITINFO2 -> the shared fault path (memslots, read-only slots,
    /// dirty logging, pinning). `Err(NoSlot | ReadOnly)` = MMIO exit to userspace.
    pub fn npf(&self, v: Option<&Vcpu>, info1: u64, info2: u64) -> Result<(), memslot::FaultErr> {
        let n = Npf::decode(info1, info2);
        self.fault(v, n.gpa, n.write, n.exec, n.s1ptw())
    }
    pub(super) fn arch_release(&mut self) {}
    // MTE is an arm64 feature: never enabled here.
    pub fn mte(&self) -> bool { false }
    pub(super) fn mte_copy_tags(&self, _c: &KvmArmCopyMteTags) -> isize { -25 }
    pub(super) fn enable_mte(&self, _c: &KvmEnableCap) -> isize { -22 }
    pub(super) fn slots_mte_ok(&self) -> bool { true }
    pub(super) fn range_mte_ok(_hva: u64, _len: u64) -> bool { true }
    pub(super) fn mte_prepare(&self, _pa: u64) -> bool { true }
}
