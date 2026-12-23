//! Memslots and the stage-2 fault path (kvm-plan D4).
//!
//! Locking: address space (AS busy) -> `Vm::s2`. The range-invalidate hook runs
//! with the AS busy and never takes the AS lock; `slots` is never held across
//! either: it is taken, read, and dropped first, or taken for a lookup with `s2`
//! held (`pin_map_cb`).
use super::*;
use ::kvm::memslot::Change;
use super::vm::NVMS;
use ::kvm::s2::{Attr, Perm, S2Err};
#[cfg(target_arch = "x86_64")]
use ::kvm::s2::BLOCK_SIZE;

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
        let Some(_g) = self.slots_lock.lock_killable() else { return -4 };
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
        let write = *write_;
        // More than once: the wait for a page may take seconds, and meanwhile the slot may be another one, or another
        // thread may drop or share the page. So every round starts from the slot table.
        for _ in 0..4 {
            *write_ = write;
            if self.fault_once(ipa, write_, exec, s1ptw)? { return Ok(()); }
        }
        Err(FaultErr::Bad)
    }

    /// One round of [`fault`](Self::fault): true = the page is mapped, false = look again from the start.
    fn fault_once(&self, ipa: u64, write_: &mut bool, exec: bool, s1ptw: Option<bool>) -> Result<bool, FaultErr> {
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
            if !need_w && !need_x { return Ok(true); } // raced with another vCPU
            if !need_w {
                archm::sync_icache();
                let mut s2 = self.s2.lock();
                if s2.protect(page, Perm { read: true, write: perm.write, exec: true }) {
                    self.tlb_ipa(page);
                }
                return Ok(true);
            }
            // Dirty logging write-protected a leaf that was writable (Linux: relax the permission of the
            // existing mapping, `kvm_pgtable_stage2_relax_perms`): same pinned frame, no unmap, no re-pin.
            if self.s2.lock().relax_write(page) {
                self.tlb_ipa(page);
                self.dstats.wp_upgrades.fetch_add(1, Ordering::Relaxed);
                return Ok(true);
            }
            // Read-only mapping, write fault: the frame may be shared (CoW), so drop it and re-pin for write.
            self.dstats.repins.fetch_add(1, Ordering::Relaxed);
            self.unmap_ipa(page, 4096);
        }
        #[cfg(target_arch = "x86_64")]
        if archm::large_pages() && self.fault_block(page, hva, slot) { return Ok(true); }
        let mut c = PinCtx { vm: self, page, hva, write, exec };
        match kenv::pin_user_page_with(hva as usize, write, self.mte(), pin_map_cb, &mut c as *mut PinCtx as *mut u8) {
            Some(kenv::PIN_OK) => return Ok(true),
            Some(PIN_STALE) => return Ok(false),
            Some(_) => return Err(FaultErr::Bad),
            None => {}
        }
        // Absent page (file-backed), or no memory for the private copy a write needs: fault it in with the AS unlocked, as
        // the guest's own access would (it waits, or the OOM policy decides).
        if kenv::prefault_user_page(hva as usize, write) || !self.backs(page, hva, write) { return Ok(false); }
        Err(FaultErr::Bad)
    }

    /// Map the 2 MiB around `page` with one entry (`kvm.large_pages=on`). False: not possible here, take the page alone.
    /// The entry gives every right, so a slot that is read-only or keeps a dirty log has none.
    #[cfg(target_arch = "x86_64")]
    fn fault_block(&self, page: u64, hva: u64, slot: ::kvm::memslot::Slot) -> bool {
        let off = page & (BLOCK_SIZE - 1);
        if hva & (BLOCK_SIZE - 1) != off || !block_in(&slot, page - off) { return false; }
        // Look before 512 pages are pinned for nothing; `map_block` checks once more.
        if !self.s2.lock().block_free(page) { return false; }
        let mut c = PinCtx { vm: self, page: page - off, hva: hva - off, write: true, exec: true };
        kenv::pin_user_block_with(c.hva as usize, pin_block_cb, &mut c as *mut PinCtx as *mut u8) == Some(kenv::PIN_OK)
    }

    /// Does a memslot still map guest page `page` to host address `hva` (writable, for `write`)?
    fn backs(&self, page: u64, hva: u64, write: bool) -> bool {
        matches!(self.slots.lock().gpa_to_hva(page), Some((h, s)) if h == hva && !(write && s.readonly()))
    }
}

struct PinCtx<'a> { vm: &'a Vm, page: u64, hva: u64, write: bool, exec: bool }

/// `pin_map_cb`: the slot is no longer the one the address came from (next to `kenv::PIN_OK`, `PIN_BAD`).
const PIN_STALE: u8 = 2;

/// Runs under the address-space lock with the page pinned (`kenv::pin_user_page_with`): map it into stage 2.
///
/// The frame is cleaned and the instruction caches of all CPUs are invalidated before the entry that lets the guest execute it
/// is written, never after (Arm ARM, "Synchronization and coherency issues between data and instruction accesses"; Linux
/// `invalidate_icache_guest_page` before `kvm_pgtable_stage2_map`): another vCPU may use the entry at once.
unsafe fn pin_map_cb(ctx: *mut u8, pa: usize) -> u8 {
    let c = unsafe { &*(ctx as *const PinCtx) };
    let (this, page, write, exec) = (c.vm, c.page, c.write, c.exec);
    // MTE VM: strip stale allocation tags before the guest can see the frame (`mte.rs`).
    if this.mte() {
        // Not those of memory that is no longer the guest's.
        let stale = !this.backs(page, c.hva, write);
        if stale || !this.mte_prepare(pa as u64) {
            kenv::unpin_user_page(pa);
            return if stale { PIN_STALE } else { kenv::PIN_BAD };
        }
    }
    let mut s2 = this.s2.lock();
    // A slot change writes the table first, then unmaps the range under `s2`. So either it shows here, or its unmap comes
    // after this mapping and removes it.
    if !this.backs(page, c.hva, write) {
        drop(s2);
        kenv::unpin_user_page(pa);
        return PIN_STALE;
    }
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

#[cfg(target_arch = "x86_64")]
fn block_in(s: &::kvm::memslot::Slot, base: u64) -> bool {
    !s.readonly() && !s.logging() && base >= s.gpa && s.gpa_end() - base >= BLOCK_SIZE
}

/// [`pin_map_cb`] for a block: every page of it is pinned.
#[cfg(target_arch = "x86_64")]
unsafe fn pin_block_cb(ctx: *mut u8, pa: usize) -> u8 {
    let c = unsafe { &*(ctx as *const PinCtx) };
    let mut s2 = c.vm.s2.lock();
    // As there: a slot change, the start of a dirty log included, shows here or comes after this mapping.
    let there = matches!(c.vm.slots.lock().gpa_to_hva(c.page), Some((h, s)) if h == c.hva && block_in(&s, c.page));
    let r = there && s2.map_block(c.page, pa as u64, Perm { read: true, write: true, exec: true }).is_ok();
    drop(s2);
    if !r { super::vm::unpin_block(pa); return kenv::PIN_BAD; }
    archm::BLOCKS.fetch_add(1, Ordering::Relaxed);
    kenv::PIN_OK
}

/// mm range-invalidate hook (`as_id` = page-table root): unmap the stage-2
/// ranges backed by host `[va, va+len)` of every VM bound to that address space.
pub(super) fn invalidate(as_id: usize, va: usize, len: usize) {
    if NVMS.load(Ordering::Acquire) == 0 { return; }
    // Write-back calls this when memory is short. A VM made from now on maps nothing of the range: that takes the lock of
    // the address space, which is held here.
    super::vm::for_each_vm(Some(as_id), |vm| {
        let mut out = [(0u64, 0u64); KVM_NR_MEMSLOTS as usize];
        let n = vm.slots.lock().ranges_for_hva(va as u64, len as u64, &mut out);
        for &(ipa, l) in &out[..n] { vm.unmap_ipa(ipa, l); }
    });
}
