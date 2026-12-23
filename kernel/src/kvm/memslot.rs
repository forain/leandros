//! Memslots and the stage-2 fault path (kvm-plan D4).
//!
//! Locking: address space (AS busy) -> `Vm::s2`. The range-invalidate hook runs
//! with the AS busy and never takes the AS lock; `slots` is never held across
//! either, so it is taken, read, and dropped first.
use super::*;
use ::kvm::memslot::Change;
use super::vm::{NVMS, VMS};
use ::kvm::s2::{Attr, Perm, S2Err};

#[derive(Debug, PartialEq, Eq)]
pub enum FaultErr {
    /// No memslot covers the IPA: MMIO (kvm-run exits to userspace).
    NoSlot,
    /// A write to a KVM_MEM_READONLY slot: MMIO exit as well.
    ReadOnly,
    /// A stage-1 table walk needs write on a KVM_MEM_READONLY slot whose page is already mapped (a permission
    /// fault: the hardware AF/dirty update): Linux injects a data abort into the guest.
    RoS1ptw,
    /// The slot's host range cannot be pinned (unmapped / no access / device).
    Bad,
}

impl Vm {
    /// KVM_SET_USER_MEMORY_REGION. No mapping happens here; stage 2 fills lazily.
    pub(super) fn set_memory_region(&self, r: &KvmUserspaceMemoryRegion) -> isize {
        // Linux `slots_lock`: the slot update and the dirty-bitmap update are one critical section.
        let _g = self.slots_lock.lock();
        // Linux kvm_arch_prepare_memory_region: an MTE VM needs MTE-capable backing (anonymous / shmem).
        if self.mte() && r.memory_size != 0 && !Self::range_mte_ok(r.userspace_addr, r.memory_size) { return -22; }
        let change = self.slots.lock().set(r, 1u64 << self.ipa_bits);
        let id = (r.slot & 0xffff) as usize;
        match change {
            Err(e) => -(e as isize),
            Ok(Change::Deleted(old)) | Ok(Change::Moved(old)) => {
                self.unmap_ipa(old.gpa, old.size);
                let cur = self.slots.lock().get(id);
                self.sync_dirty_bitmap(id, cur);
                0
            }
            Ok(Change::Flags(old)) => {
                let cur = self.slots.lock().get(id);
                self.sync_dirty_bitmap(id, cur);
                // Logging just turned on: every page must fault on its next write.
                if let Some(s) = cur { if s.logging() && !old.logging() { self.write_protect(s.gpa, s.size); } }
                0
            }
            Ok(Change::Created) => { let cur = self.slots.lock().get(id); self.sync_dirty_bitmap(id, cur); 0 }
            Ok(Change::Nothing) => 0,
        }
    }

    /// Map the page of `ipa` into stage 2 (called by kvm-run on a stage-2 abort
    /// with the vCPU thread inside the VM's address space). `exec` = instruction abort.
    /// `s1ptw` = Some(translation_fault) when the abort happened during a stage-1 walk (ESR.S1PTW).
    pub fn fault(&self, v: Option<&Vcpu>, ipa: u64, write: bool, exec: bool, s1ptw: Option<bool>) -> Result<(), FaultErr> {
        let mut write = write;
        let r = self.fault_inner(ipa, &mut write, exec, s1ptw);
        // Mapped writable, then marked: GET_DIRTY_LOG protects before it snapshots (dirty.rs).
        // A vCPU's write goes to its dirty ring when one is enabled.
        if r.is_ok() && write { self.mark_dirty_in(v, ipa); }
        r
    }

    fn fault_inner(&self, ipa: u64, write_: &mut bool, exec: bool, s1ptw: Option<bool>) -> Result<(), FaultErr> {
        let page = ipa & !0xfff;
        let (hva, slot) = self.slots.lock().gpa_to_hva(page).ok_or(FaultErr::NoSlot)?;
        // Linux: a walk that translation-faults on a read-only slot only reads the table, so map it read-only;
        // a permission fault (the AF/dirty write-back) is the guest's own table being read-only: abort it.
        if *write_ && slot.readonly() {
            match s1ptw {
                Some(true) => *write_ = false,
                Some(false) => return Err(FaultErr::RoS1ptw),
                None => return Err(FaultErr::ReadOnly),
            }
        }
        let write = *write_;
        let cur = self.s2.lock().walk(page);
        if let Some((_, perm)) = cur {
            let (need_w, need_x) = (write && !perm.write, exec && !perm.exec);
            if !need_w && !need_x { return Ok(()); } // raced with another vCPU
            if !need_w {
                archm::sync_icache();
                let mut s2 = self.s2.lock();
                if s2.protect(page, Perm { read: true, write: perm.write, exec: true }) {
                    self.tlb_ipa(page);
                }
                return Ok(());
            }
            // Dirty logging write-protected a leaf that was writable (Linux: relax the permission of the
            // existing mapping, `kvm_pgtable_stage2_relax_perms`): same pinned frame, no unmap, no re-pin.
            if self.s2.lock().relax_write(page) {
                self.tlb_ipa(page);
                self.dstats.wp_upgrades.fetch_add(1, Ordering::Relaxed);
                return Ok(());
            }
            // Read-only mapping, write fault: the frame may be shared (CoW), so drop it and re-pin for write.
            self.dstats.repins.fetch_add(1, Ordering::Relaxed);
            self.unmap_ipa(page, 4096);
        }
        for attempt in 0..2 {
            let mut c = PinCtx { vm: self, page, write, exec };
            let done = kenv::pin_user_page_with(hva as usize, write, self.mte(), pin_map_cb, &mut c as *mut PinCtx as *mut u8);
            match done {
                Some(r) => return if r == kenv::PIN_OK { Ok(()) } else { Err(FaultErr::Bad) },
                _ => {}
            }
            // Absent page (file-backed): fault it in with the AS unlocked, then retry once.
            if attempt == 0 { kenv::prefault_user_page(hva as usize); }
        }
        Err(FaultErr::Bad)
    }
}

struct PinCtx<'a> { vm: &'a Vm, page: u64, write: bool, exec: bool }

/// Runs under the address-space lock with the page pinned (`kenv::pin_user_page_with`): map it into stage 2.
///
/// The frame is cleaned and the instruction caches of all CPUs are invalidated before the entry that lets the guest execute it
/// is written, never after (Arm ARM, "Synchronization and coherency issues between data and instruction accesses"; Linux
/// `invalidate_icache_guest_page` before `kvm_pgtable_stage2_map`): another vCPU may use the entry at once.
unsafe fn pin_map_cb(ctx: *mut u8, pa: usize) -> u8 {
    let c = unsafe { &*(ctx as *const PinCtx) };
    let (this, page, write, exec) = (c.vm, c.page, c.write, c.exec);
    // MTE VM: strip stale allocation tags before the guest can see the frame (`mte.rs`).
    if this.mte() && !this.mte_prepare(pa as u64) {
        kenv::unpin_user_page(pa);
        return kenv::PIN_BAD;
    }
    let mut s2 = this.s2.lock();
    if let Some((old, operm)) = s2.walk(page) {
        // Another vCPU mapped it between our walk and the pin: keep one pin only.
        kenv::unpin_user_page(pa);
        if old == pa as u64 {
            let np = Perm { read: true, write: operm.write || write, exec: operm.exec || exec };
            if np.exec && !operm.exec { archm::sync_icache(); }
            if np != operm && s2.protect(page, np) {
                this.tlb_ipa(page);
            }
        }
        return kenv::PIN_OK;
    }
    archm::clean_to_poc(pa);
    if exec { archm::sync_icache(); }
    match s2.map(page, pa as u64, Perm { read: true, write, exec }, Attr::Normal) {
        Ok(()) => kenv::PIN_OK,
        Err(S2Err::Exists) => { kenv::unpin_user_page(pa); kenv::PIN_OK }
        Err(_) => { kenv::unpin_user_page(pa); kenv::PIN_BAD }
    }
}

/// mm range-invalidate hook (`as_id` = page-table root): unmap the stage-2
/// ranges backed by host `[va, va+len)` of every VM bound to that address space.
pub(super) fn invalidate(as_id: usize, va: usize, len: usize) {
    if NVMS.load(Ordering::Acquire) == 0 { return; }
    let vms: Vec<Arc<Vm>> = VMS.lock().iter().filter_map(|w| w.upgrade()).filter(|v| v.as_root == as_id).collect();
    for vm in vms {
        let mut out = [(0u64, 0u64); KVM_NR_MEMSLOTS as usize];
        let n = vm.slots.lock().ranges_for_hva(va as u64, len as u64, &mut out);
        for &(ipa, l) in &out[..n] { vm.unmap_ipa(ipa, l); }
    }
}
