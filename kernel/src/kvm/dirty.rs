//! Dirty-page logging (Linux ABI: KVM_MEM_LOG_DIRTY_PAGES, KVM_GET_DIRTY_LOG,
//! KVM_CLEAR_DIRTY_LOG, KVM_CAP_MANUAL_DIRTY_LOG_PROTECT2).
//!
//! A logging slot keeps one bit per page in `Vm::dirty`. Enabling logging (and every
//! GET_DIRTY_LOG without manual protect) write-protects the slot's stage-2 leaves; the
//! next guest write takes a permission fault, `Vm::fault` maps the page writable and
//! sets the bit (`mark_dirty`). GET_DIRTY_LOG follows Linux `kvm_get_dirty_log_protect`:
//! snapshot+clear the bitmap under the dirty lock, THEN write-protect, TLBI, copy to user.
//! (Protecting first would lose a page: a vCPU write between protect and snapshot maps the
//! page writable and sets the bit, the snapshot clears it, and the page stays writable so
//! later writes never fault.) A page written after the snapshot but before the protect is in
//! this round's snapshot, and userspace copies page contents only after the ioctl returns.
//! Writes the kernel makes to guest memory itself (vGIC/ITS tables) go through `VmMem::write`,
//! which calls `mark_dirty` for every page it touches.
//!
//! Dirty ring (KVM_CAP_DIRTY_LOG_RING[_ACQ_REL], `ring.rs`): a vCPU's write fault pushes
//! `(slot, page)` to that vCPU's ring instead of setting the bitmap bit; KVM_RESET_DIRTY_RINGS
//! consumes the entries userspace marked RESET and write-protects those pages again, in
//! coalesced runs. Writes the kernel makes without a vCPU (`mark_dirty`) still go to the
//! bitmap, which userspace reads with GET_DIRTY_LOG once WITH_BITMAP is enabled (Linux: ENXIO
//! otherwise). Stage 2 has no block mappings, so "splitting huge pages" has nothing to do;
//! the batching is the table walk (`Stage2::write_protect_range`: an unmapped 2 MiB costs one
//! descriptor read) and one TLBI per batch.
use super::*;
use ::kvm::memslot::Slot;

/// Dirty-logging counters (`KVM_LEANDROS_DIRTY_STATS`).
#[derive(Default)]
pub struct Stats {
    pub wp_upgrades: AtomicU64,
    pub repins: AtomicU64,
    pub ring_pushes: AtomicU64,
    pub ring_resets: AtomicU64,
    pub wp_pages: AtomicU64,
    pub wp_batches: AtomicU64,
}
impl Stats {
    pub fn snapshot(&self) -> KvmDirtyStats {
        let g = |a: &AtomicU64| a.load(Ordering::Relaxed);
        KvmDirtyStats { wp_upgrades: g(&self.wp_upgrades), repins: g(&self.repins), ring_pushes: g(&self.ring_pushes),
                        ring_resets: g(&self.ring_resets), wp_pages: g(&self.wp_pages), wp_batches: g(&self.wp_batches) }
    }
}

/// Bitmap words for a slot of `pages` pages.
fn words(pages: u64) -> usize { ((pages + 63) / 64) as usize }

impl Vm {
    /// Make `dirty[id]` match the slot's LOG_DIRTY_PAGES flag.
    pub(super) fn sync_dirty_bitmap(&self, id: usize, slot: Option<Slot>) {
        let mut d = self.dirty.lock();
        match slot {
            Some(s) if s.logging() => if d[id].as_ref().map_or(true, |b| b.len() != words(s.pages())) { d[id] = Some(alloc::vec![0u64; words(s.pages())]); },
            _ => d[id] = None,
        }
    }

    /// Write-protect `[ipa, ipa+len)` and invalidate the TLB (DSB inside the tlbi helpers).
    pub(super) fn write_protect(&self, ipa: u64, len: u64) {
        let n = self.s2.lock().write_protect_range(ipa, len);
        self.dstats.wp_batches.fetch_add(1, Ordering::Relaxed);
        self.dstats.wp_pages.fetch_add(n as u64, Ordering::Relaxed);
        if n != 0 { unsafe { arch_aarch64::kvm::tlb::tlbi_range(self.vttbr_fenced(), ipa, len); } }
    }

    /// Called by `fault` after a successful write fault at `ipa`.
    pub(super) fn mark_dirty(&self, ipa: u64) { self.mark_dirty_in(None, ipa) }

    /// `v` = the vCPU whose write this is (its ring takes the entry); None = the bitmap.
    pub(super) fn mark_dirty_in(&self, v: Option<&Vcpu>, ipa: u64) {
        let Some((id, s)) = self.slots.lock().find_gpa(ipa) else { return };
        if !s.logging() { return; }
        let pg = ((ipa - s.gpa) >> 12) as usize;
        if let Some(r) = v.and_then(|v| v.ring.as_ref()) {
            // as_id 0: slot = id (Linux `(as_id << 16) | id`). A completely full ring (userspace ignored
            // KVM_EXIT_DIRTY_RING_FULL) falls back to the bitmap rather than losing the page.
            if r.push(id as u32, pg as u64) { self.dstats.ring_pushes.fetch_add(1, Ordering::Relaxed); return; }
        }
        if let Some(w) = self.dirty.lock()[id].as_mut().and_then(|b| b.get_mut(pg / 64)) { *w |= 1u64 << (pg % 64); }
    }

    fn logging_slot(&self, slot: u32) -> Result<(usize, Slot), isize> {
        if slot >> 16 != 0 { return Err(-22); }
        let id = (slot & 0xffff) as usize;
        if id >= KVM_NR_MEMSLOTS as usize { return Err(-22); }
        match self.slots.lock().get(id) {
            None => Err(-2), // ENOENT: no memslot (Linux: !memslot || !dirty_bitmap)
            Some(s) if !s.logging() => Err(-2), // ENOENT: no dirty bitmap
            Some(s) => Ok((id, s)),
        }
    }

    /// Linux `kvm_use_dirty_bitmap`: with a ring the bitmap ioctls need WITH_BITMAP (ENXIO).
    fn bitmap_usable(&self) -> bool { self.ring_bytes.load(Ordering::Acquire) == 0 || self.ring_bitmap.load(Ordering::Acquire) }

    pub(super) fn get_dirty_log(&self, l: &KvmDirtyLog) -> isize {
        if !self.bitmap_usable() { return -6; }
        let (id, s) = match self.logging_slot(l.slot) { Ok(x) => x, Err(e) => return e };
        let manual = self.manual_protect.load(Ordering::Acquire);
        let nw = words(s.pages());
        // (a) snapshot and clear under the dirty lock, (b) protect, (c) TLBI (inside write_protect), (d) copy.
        let snap: Vec<u64> = {
            let mut d = self.dirty.lock();
            let Some(b) = d[id].as_mut() else { return -2 };
            if b.len() != nw { return -22; }
            let c = b[..nw].to_vec();
            if !manual { b.iter_mut().for_each(|w| *w = 0); }
            c
        };
        if !manual { self.write_protect(s.gpa, s.size); }
        if unsafe { ua::copy_to_user(l.dirty_bitmap as usize, snap.as_ptr() as *const u8, snap.len() * 8) } != 0 {
            // Put the bits back so a retry still sees them.
            if !manual { if let Some(b) = self.dirty.lock()[id].as_mut() { for (w, o) in b.iter_mut().zip(&snap) { *w |= *o; } } }
            return -14;
        }
        0
    }

    pub(super) fn clear_dirty_log(&self, l: &KvmClearDirtyLog) -> isize {
        if !self.bitmap_usable() { return -6; }
        if !self.manual_protect.load(Ordering::Acquire) { return -22; }
        let (id, s) = match self.logging_slot(l.slot) { Ok(x) => x, Err(e) => return e };
        let npages = s.pages();
        let (first, num) = (l.first_page, l.num_pages as u64);
        if first & 63 != 0 || first > npages || num > npages - first || (num < npages - first && num & 63 != 0) {
            return -22;
        }
        let nw = words(num);
        let mut user = alloc::vec![0u64; nw];
        if nw != 0 && unsafe { ua::copy_from_user(user.as_mut_ptr() as *mut u8, l.dirty_bitmap as usize, nw * 8) } != 0 { return -14; }
        // Cleared bits become runs of consecutive pages: one stage-2 walk per run, one TLBI for the range.
        let mut runs: Vec<(u64, u64)> = Vec::new(); // (first page, count)
        {
            let mut d = self.dirty.lock();
            let Some(b) = d[id].as_mut() else { return -2 };
            if b.len() != words(npages) { return -22; }
            for (i, w) in user.iter().enumerate() {
                let mut m = *w;
                let rem = num - (i as u64) * 64;
                if rem < 64 { m &= (1u64 << rem) - 1; }
                let Some(bw) = b.get_mut(first as usize / 64 + i) else { return -22 };
                *bw &= !m;
                let mut pos = 0u64;
                while m != 0 {
                    let skip = m.trailing_zeros() as u64;
                    m >>= skip;
                    pos += skip;
                    let ones = (!m).trailing_zeros() as u64; // 64 when all remaining bits are set
                    let pg = first + i as u64 * 64 + pos;
                    match runs.last_mut() { Some(r) if r.0 + r.1 == pg => r.1 += ones, _ => runs.push((pg, ones)) }
                    m = if ones >= 64 { 0 } else { m >> ones };
                    pos += ones;
                }
            }
        }
        let mut n = 0;
        {
            let mut s2 = self.s2.lock();
            for &(pg, cnt) in &runs { n += s2.write_protect_range(s.gpa + (pg << 12), cnt << 12); }
        }
        self.dstats.wp_batches.fetch_add(runs.len() as u64, Ordering::Relaxed);
        self.dstats.wp_pages.fetch_add(n as u64, Ordering::Relaxed);
        if n != 0 { unsafe { arch_aarch64::kvm::tlb::tlbi_range(self.vttbr_fenced(), s.gpa + (first << 12), num << 12); } }
        0
    }

    /// KVM_RESET_DIRTY_RINGS (Linux `kvm_vm_ioctl_reset_dirty_pages`): consume every vCPU's RESET
    /// entries and write-protect those pages again. Returns the number of entries consumed.
    pub(super) fn reset_dirty_rings(&self) -> isize {
        if self.ring_bytes.load(Ordering::Acquire) == 0 { return -6; } // ENXIO
        let _g = self.slots_lock.lock();
        let mut ents: Vec<(u32, u64)> = Vec::new();
        let mut cleared = 0isize;
        for i in 0..KVM_MAX_VCPUS as usize {
            if let Some(v) = self.vcpu(i) { if let Some(r) = v.ring.as_ref() { cleared += r.collect_reset(&mut ents) as isize; } }
        }
        // Resolve the runs to IPA ranges first: the slot table is never taken under `s2`.
        // A stale entry (slot gone, no longer logging, or beyond the slot) is dropped, as Linux.
        let mut ranges: Vec<(u64, u64)> = Vec::new();
        for (slot, first, cnt) in ::kvm::dirtyring::coalesce(&mut ents) {
            if slot >> 16 != 0 || slot as usize >= KVM_NR_MEMSLOTS as usize { continue; }
            let Some(sl) = self.slots.lock().get(slot as usize) else { continue };
            if !sl.logging() || first >= sl.pages() { continue; }
            ranges.push((sl.gpa + (first << 12), cnt.min(sl.pages() - first) << 12));
        }
        let mut n = 0;
        let (mut lo, mut hi) = (u64::MAX, 0u64);
        {
            let mut s2 = self.s2.lock();
            for &(a, len) in &ranges {
                n += s2.write_protect_range(a, len);
                lo = lo.min(a);
                hi = hi.max(a + len);
            }
        }
        self.dstats.wp_batches.fetch_add(ranges.len() as u64, Ordering::Relaxed);
        self.dstats.wp_pages.fetch_add(n as u64, Ordering::Relaxed);
        self.dstats.ring_resets.fetch_add(cleared as u64, Ordering::Relaxed);
        if n != 0 { unsafe { arch_aarch64::kvm::tlb::tlbi_range(self.vttbr_fenced(), lo, hi - lo); } }
        cleared
    }

    /// KVM_ENABLE_CAP on the VM fd.
    pub(super) fn enable_cap(&self, c: &KvmEnableCap) -> isize {
        match c.cap {
            cap::KVM_CAP_MANUAL_DIRTY_LOG_PROTECT2 => {
                if c.flags != 0 || c.args[0] & !KVM_DIRTY_LOG_MANUAL_PROTECT_ENABLE != 0 { return -22; }
                self.manual_protect.store(c.args[0] != 0, Ordering::Release);
                0
            }
            cap::KVM_CAP_DIRTY_LOG_RING | cap::KVM_CAP_DIRTY_LOG_RING_ACQ_REL => {
                // Linux kvm_vm_ioctl_enable_dirty_log_ring: size rules, once, before any vCPU.
                if c.flags != 0 || !::kvm::dirtyring::valid_ring_bytes(c.args[0]) { return -22; }
                if self.ring_bytes.load(Ordering::Acquire) != 0 { return -22; }
                if (0..KVM_MAX_VCPUS as usize).any(|i| self.vcpu(i).is_some()) { return -22; }
                self.ring_bytes.store(c.args[0] as u32, Ordering::Release);
                0
            }
            cap::KVM_CAP_DIRTY_LOG_RING_WITH_BITMAP => {
                if c.flags != 0 || c.args[0] != 0 { return -22; }
                // Linux: only while there is no memslot, so every logging slot has its bitmap.
                let g = self.slots_lock.lock();
                if (0..KVM_NR_MEMSLOTS as usize).any(|i| self.slots.lock().get(i).is_some()) { return -22; }
                self.ring_bitmap.store(true, Ordering::Release);
                drop(g);
                0
            }
            cap::KVM_CAP_ARM_MTE => self.enable_mte(c),
            _ => -22,
        }
    }
}
