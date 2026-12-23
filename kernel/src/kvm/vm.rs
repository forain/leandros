//! The VM object: stage 2, VMID, vCPU table, VM-fd ioctls.
use super::*;
use ::kvm::s2::{FrameAlloc, Stage2, BLOCK_PAGES, BLOCK_TAG};
use ::kvm::ioevent::IoEvent;
use ::kvm::memslot::SlotTable;

/// Stage-2 table frames from the buddy allocator (HHDM-addressed).
pub struct KFrames;

fn zero_frames(pa: usize, order: usize) {
    unsafe { core::ptr::write_bytes(kenv::phys_to_virt(pa) as *mut u8, 0, 4096usize << order); }
}

impl FrameAlloc for KFrames {
    fn alloc_zeroed(&mut self) -> Option<(u64, *mut u64)> { self.alloc_zeroed_pages(1) }
    fn free(&mut self, pa: u64) { kenv::buddy_free(pa as usize, 0); }
    fn ptr(&self, pa: u64) -> *mut u64 { kenv::phys_to_virt(pa as usize) as *mut u64 }
    fn alloc_zeroed_pages(&mut self, n: usize) -> Option<(u64, *mut u64)> {
        let order = n.trailing_zeros() as usize;
        let pa = kenv::buddy_alloc(order)?;
        zero_frames(pa, order);
        Some((pa as u64, kenv::phys_to_virt(pa) as *mut u64))
    }
    fn free_pages(&mut self, pa: u64, n: usize) { kenv::buddy_free(pa as usize, n.trailing_zeros() as usize); }
}

/// Give up what an unmap of stage 2 reported: a page, or the pages of a block ([`BLOCK_TAG`]).
fn unpin(pa: u64) {
    if pa & BLOCK_TAG != 0 { unpin_block((pa & !BLOCK_TAG) as usize); }
    else if !archm::is_gicv_pa(pa) { kenv::unpin_user_page(pa as usize); }
}
pub(super) fn unpin_block(pa: usize) { for k in 0..BLOCK_PAGES { kenv::unpin_user_page(pa + k * 4096); } }

pub struct Vm {
    pub id: u32,
    /// Thread group that created the VM; its ioctls from another group are EIO.
    pub tgid: u32,
    /// Page-table root of the creator's address space (the invalidate hook's key).
    pub as_root: usize,
    /// The same address space by its number, which is never used again.
    as_id: u64,
    pub ipa_bits: u32,
    pub slots: Mutex<SlotTable>,
    /// Serializes changes of the slot table and what belongs to it (dirty bitmap, MTE), like Linux `slots_lock`. It sleeps:
    /// its holders look at the address space, fault in memory and copy from and to the user. Order: slots_lock, then the
    /// address space, then `s2`, then `slots`; `vcpus` is taken for a moment and nothing but `arch`, `vgic` or the x86
    /// `routes` under it.
    pub slots_lock: sleeplock::SleepLock,
    /// Dirty bitmap per memslot id (`Some` while the slot has LOG_DIRTY_PAGES; `dirty.rs`).
    pub dirty: Mutex<[Option<Vec<u64>>; KVM_NR_MEMSLOTS as usize]>,
    /// KVM_CAP_MANUAL_DIRTY_LOG_PROTECT2 enabled: GET_DIRTY_LOG does not clear/protect.
    pub manual_protect: AtomicBool,
    /// Dirty ring size in bytes per vCPU (0 = KVM_CAP_DIRTY_LOG_RING off); set once, before any vCPU exists.
    pub ring_bytes: AtomicU32,
    /// KVM_CAP_DIRTY_LOG_RING_WITH_BITMAP: GET/CLEAR_DIRTY_LOG stay usable next to the ring.
    pub ring_bitmap: AtomicBool,
    pub dstats: dirty::Stats,
    /// `KVM_CAP_ARM_MTE` enabled (`mte.rs`).
    pub mte: AtomicBool,
    pub s2: Mutex<Stage2<KFrames, archm::S2Fmt>>,
    /// Architecture-specific VM state (aarch64: VMID, VTTBR, VTCR; x86: empty until the svm lanes).
    pub arch: archm::VmArch,
    pub vcpus: Mutex<[Option<Weak<Vcpu>>; KVM_MAX_VCPUS as usize]>,
    pub ioevents: Mutex<Vec<IoEvent>>,
    pub irqfds: Mutex<::kvm::irqfd::IrqfdTable>,
    /// KVM_SET_GSI_ROUTING table (empty = default GSI n -> SPI n).
    pub routes: Mutex<::kvm::irqfd::Routes>,
    /// Object id of the in-kernel irqchip device (0 = none).
    pub vgic_dev: AtomicU32,
    /// The in-kernel vGIC state machine (created by KVM_CREATE_DEVICE; `vgicdev.rs`).
    pub vgic: Mutex<Option<::kvm::vgic::Vgic>>,
}

impl Vm {
    pub fn has_vgic(&self) -> bool { self.vgic_dev.load(Ordering::Acquire) != 0 }
    pub fn vcpu(&self, i: usize) -> Option<Arc<Vcpu>> {
        self.vcpus.lock().get(i).and_then(|w| w.as_ref()).and_then(|w| w.upgrade())
    }

    /// Unmap `[ipa, ipa+len)` from stage 2: TLBI first, then unpin the frames and free the tables that became empty.
    pub fn unmap_ipa(&self, ipa: u64, len: u64) {
        // A small range without an allocation (`mm::vmm::HOOK_SMALL`): write-back comes here when memory is short.
        const SMALL: usize = 64;
        if ipa % 4096 == 0 && len <= SMALL as u64 * 4096 {
            let (mut pas, mut n) = ([0u64; SMALL], 0usize);
            let (_, tables) = self.s2.lock().unmap_keep(ipa, len, |pa| { pas[n] = pa; n += 1; });
            if n == 0 && tables.is_empty() { return; }
            self.tlb_range(ipa, len);
            if !tables.is_empty() { self.s2.lock().free_tables(tables); }
            for &pa in &pas[..n] { unpin(pa); }
            return;
        }
        let mut pas: Vec<u64> = Vec::new();
        let (_, tables) = self.s2.lock().unmap_keep(ipa, len, |pa| pas.push(pa));
        if pas.is_empty() && tables.is_empty() { return; }
        self.tlb_range(ipa, len);
        if !tables.is_empty() { self.s2.lock().free_tables(tables); }
        for pa in pas { unpin(pa); }
    }
}

pub(super) const GICV_SIZE: u64 = 0x1000;

impl Drop for Vm {
    fn drop(&mut self) {
        let mut pas: Vec<u64> = Vec::new();
        self.s2.get_mut().unmap_all(|pa| pas.push(pa));
        self.arch_release();
        for pa in pas { unpin(pa); }
        self.drop_ioevents();
        self.drop_irqfds();
        NVMS.fetch_sub(1, Ordering::AcqRel);
    }
}

/// A live VM (weak: the object table owns it). `seq` rises along the list and is never used again.
pub(super) struct Listed { seq: u64, as_root: usize, vm: Weak<Vm> }
/// Live VMs. The invalidate hook walks it, so nothing is allocated under this lock: an allocation may write pages back.
static VMS: Mutex<Vec<Listed>> = Mutex::new(Vec::new());
static VM_SEQ: AtomicU64 = AtomicU64::new(0);

/// Put `vm` on the list. False = no memory.
fn list_vm(vm: &Arc<Vm>) -> bool {
    let mut room: Vec<Listed> = Vec::new();
    loop {
        let want = {
            let mut v = VMS.lock();
            // Dropping a `Weak` can free the memory of a VM, never run its destructor.
            v.retain(|l| l.vm.strong_count() > 0);
            if v.len() == v.capacity() && room.capacity() > v.len() {
                room.append(&mut v);
                core::mem::swap(&mut *v, &mut room);
            }
            if v.len() < v.capacity() {
                let seq = VM_SEQ.fetch_add(1, Ordering::Relaxed);
                v.push(Listed { seq, as_root: vm.as_root, vm: Arc::downgrade(vm) });
                return true; // `v` goes first, then `room`, the old list
            }
            v.len() * 2 + 4
        };
        room = Vec::new();
        if room.try_reserve_exact(want).is_err() { return false; }
    }
}

/// Call `f` for every VM of the address space `as_root` (`None`: of all). No memory is needed, however many there are, and
/// the list is not locked meanwhile. A VM made after the call began may be left out.
pub(super) fn for_each_vm(as_root: Option<usize>, mut f: impl FnMut(&Arc<Vm>)) {
    let (mut from, end) = (0, VM_SEQ.load(Ordering::Acquire));
    while from < end {
        let next = VMS.lock().iter().filter(|l| l.seq >= from && l.seq < end && as_root.map_or(true, |r| r == l.as_root))
            .find_map(|l| l.vm.upgrade().map(|v| (l.seq, v)));
        let Some((seq, vm)) = next else { return };
        f(&vm);
        from = seq + 1;
    }
}
pub(super) static NVMS: AtomicUsize = AtomicUsize::new(0);

/// KVM_CREATE_VM: `arg` bits 7:0 = IPA size (0 = default 40).
pub(super) fn create(pid: u32, arg: usize) -> isize {
    if !archm::HAS_VM { return -19; } // ENODEV: no backend for this architecture yet
    let max = archm::ipa_max_bits();
    let want = match (arg & 0xff) as u32 { 0 => 40u32.min(max), b => b };
    if want < 32 || want > max { return -22; }
    // x86 with SMM: the second address space first, the VM owns it.
    #[cfg(target_arch = "x86_64")]
    let smm = if archm::smm::on() { match new_vm(pid, want, None) { Ok(v) => Some(v), Err(e) => return e } } else { None };
    #[cfg(not(target_arch = "x86_64"))]
    let smm = None;
    match new_vm(pid, want, smm) { Ok(vm) => install(pid, K_VM, vm.id, Obj::Vm(vm)), Err(e) => e }
}

/// A VM on the list, without an fd.
fn new_vm(pid: u32, want: u32, smm: Option<Arc<Vm>>) -> Result<Arc<Vm>, isize> {
    let (Some(as_root), Some(as_id)) = (kenv::as_root(), kenv::as_id()) else { return Err(-22) };
    let s2 = match Stage2::new(KFrames, want) { Ok(s) => s, Err((_, _)) => return Err(-12) };
    #[allow(unused_mut)]
    let mut arch = archm::VmArch::new(&s2);
    #[cfg(target_arch = "x86_64")]
    { arch.smm = smm; }
    #[cfg(not(target_arch = "x86_64"))]
    let _ = smm;
    let id = next_serial();
    let vm = Arc::new(Vm {
        id, tgid: kenv::tgid_of(pid), as_root, as_id, ipa_bits: want,
        slots: Mutex::new(SlotTable::new()), slots_lock: sleeplock::SleepLock::new(), dirty: Mutex::new([const { None }; KVM_NR_MEMSLOTS as usize]), manual_protect: AtomicBool::new(false), ring_bytes: AtomicU32::new(0), ring_bitmap: AtomicBool::new(false), dstats: dirty::Stats::default(), mte: AtomicBool::new(false), s2: Mutex::new(s2),
        arch, vcpus: Mutex::new([const { None }; KVM_MAX_VCPUS as usize]),
        ioevents: Mutex::new(Vec::new()), irqfds: super::irqfd::new_table(), routes: Mutex::new(::kvm::irqfd::Routes::new()), vgic_dev: AtomicU32::new(0), vgic: Mutex::new(None),
    });
    NVMS.fetch_add(1, Ordering::AcqRel);
    if !list_vm(&vm) { return Err(-12); }
    Ok(vm)
}

impl Vm {
    /// Is the caller the process that made the VM, still in the address space the memory slots are of (Linux: `kvm->mm`)?
    pub fn owned(&self, pid: u32) -> bool { kenv::tgid_of(pid) == self.tgid && kenv::as_id() == Some(self.as_id) }
}

pub(super) fn ioctl(vm: &Arc<Vm>, pid: u32, cmd: usize, arg: usize) -> isize {
    use ::kvm::abi::ioctl::*;
    if !vm.owned(pid) { return -5; } // EIO, as on Linux
    #[cfg(target_arch = "x86_64")]
    if let Some(r) = archm::vm_ioctl(vm, cmd, arg) { return r; }
    match cmd {
        KVM_CHECK_EXTENSION => check_extension(arg as u32, vgic().is_some()) as isize,
        KVM_SET_USER_MEMORY_REGION => match rd::<KvmUserspaceMemoryRegion>(arg) {
            Ok(r) => vm.set_memory_region(&r),
            Err(e) => e,
        },
        KVM_CREATE_VCPU => vcpu::create(vm, pid, arg),
        KVM_ARM_PREFERRED_TARGET => {
            let init = KvmVcpuInit { target: KVM_ARM_TARGET_GENERIC_V8, features: [0; 7] };
            wr(arg, &init)
        }
        KVM_IRQ_LINE => match rd::<KvmIrqLevel>(arg) { Ok(l) => irq_line(vm, &l), Err(e) => e },
        KVM_CREATE_DEVICE => device::create(vm, pid, arg),
        KVM_IOEVENTFD => match rd::<KvmIoeventfd>(arg) { Ok(a) => vm.ioeventfd(pid, &a), Err(e) => e },
        KVM_IRQFD => match rd::<KvmIrqfd>(arg) { Ok(a) => vm.irqfd(pid, &a), Err(e) => e },
        KVM_SIGNAL_MSI => match rd::<KvmMsi>(arg) { Ok(m) => signal_msi(vm, &m), Err(e) => e },
        KVM_SET_GSI_ROUTING => set_gsi_routing(vm, arg),
        KVM_GET_DIRTY_LOG => match rd::<KvmDirtyLog>(arg) { Ok(l) => vm.get_dirty_log(&l), Err(e) => e },
        KVM_CLEAR_DIRTY_LOG => match rd::<KvmClearDirtyLog>(arg) { Ok(l) => vm.clear_dirty_log(&l), Err(e) => e },
        KVM_ENABLE_CAP => match rd::<KvmEnableCap>(arg) { Ok(c) => vm.enable_cap(&c), Err(e) => e },
        KVM_ARM_MTE_COPY_TAGS => match rd::<KvmArmCopyMteTags>(arg) { Ok(c) => vm.mte_copy_tags(&c), Err(e) => e },
        KVM_RESET_DIRTY_RINGS => vm.reset_dirty_rings(),
        KVM_LEANDROS_DIRTY_STATS => wr(arg, &vm.dstats.snapshot()),
        KVM_GET_STATS_FD => -25, // ENOTTY, QEMU probes it and tolerates the failure
        _ => -25, // ENOTTY
    }
}

/// KVM_SIGNAL_MSI: 1 = delivered, 0 = no mapping / unmapped collection, -EBUSY = ITS or LPIs off, as on Linux.
fn signal_msi(vm: &Arc<Vm>, m: &KvmMsi) -> isize {
    if m.flags & !KVM_MSI_VALID_DEVID != 0 || m.flags & KVM_MSI_VALID_DEVID == 0 { return -22; }
    match (vm.has_vgic(), vgic()) {
        (true, Some(b)) => match b.msi(vm, m.devid, m.data) {
            Ok(()) => 1,
            Err(2) => 0,
            Err(e) => -(e as isize),
        },
        _ => -6,
    }
}

fn set_gsi_routing(vm: &Arc<Vm>, arg: usize) -> isize {
    let hdr = match rd::<KvmIrqRoutingHdr>(arg) { Ok(h) => h, Err(e) => return e };
    if hdr.flags != 0 || hdr.nr > KVM_MAX_IRQ_ROUTES || !vm.has_vgic() { return -22; }
    let mut ents = alloc::vec![KvmIrqRoutingEntry::default(); hdr.nr as usize];
    let n = ents.len() * core::mem::size_of::<KvmIrqRoutingEntry>();
    if n != 0 && unsafe { ua::copy_from_user(ents.as_mut_ptr() as *mut u8, arg + 8, n) } != 0 { return -14; }
    match vm.routes.lock().set(&ents) { Ok(()) => 0, Err(e) => -(e as isize) }
}

fn irq_line(vm: &Arc<Vm>, l: &KvmIrqLevel) -> isize {
    let (ty, vcpu_id, num) = irq_line_decode(l.irq);
    let level = l.level != 0;
    match ty {
        KVM_ARM_IRQ_TYPE_CPU => {
            let Some(v) = vm.vcpu(vcpu_id as usize) else { return -22 };
            let bit = match num { KVM_ARM_IRQ_CPU_IRQ => vcpu::IRQ_PENDING, KVM_ARM_IRQ_CPU_FIQ => vcpu::FIQ_PENDING, _ => return -22 };
            if level { v.irq_lines.fetch_or(bit, Ordering::AcqRel); } else { v.irq_lines.fetch_and(!bit, Ordering::AcqRel); }
            (kick_fn())(&v);
            0
        }
        KVM_ARM_IRQ_TYPE_SPI | KVM_ARM_IRQ_TYPE_PPI => match (vm.has_vgic(), vgic()) {
            (true, Some(b)) => match b.irq_line(vm, ty, vcpu_id, num, level) { Ok(()) => 0, Err(e) => -(e as isize) },
            _ => -6, // ENXIO: no in-kernel irqchip
        },
        _ => -22,
    }
}
