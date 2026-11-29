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
//! Not logged yet: kernel writes to guest memory (vGIC/ITS tables). `VmMem` has no write
//! path today; the one that adds it must call `mark_dirty` for every page it touches.
use super::*;
use ::kvm::memslot::Slot;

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
        if n != 0 { unsafe { arch_aarch64::kvm::tlb::tlbi_range(self.vttbr(), ipa, len); } }
    }

    /// Called by `fault` after a successful write fault at `ipa`.
    pub(super) fn mark_dirty(&self, ipa: u64) {
        let Some((id, s)) = self.slots.lock().find_gpa(ipa) else { return };
        if !s.logging() { return; }
        let pg = ((ipa - s.gpa) >> 12) as usize;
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

    pub(super) fn get_dirty_log(&self, l: &KvmDirtyLog) -> isize {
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
        let mut protect: Vec<u64> = Vec::new();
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
                while m != 0 {
                    let bit = m.trailing_zeros() as u64;
                    protect.push(s.gpa + ((first + i as u64 * 64 + bit) << 12));
                    m &= m - 1;
                }
            }
        }
        let mut n = 0;
        { let mut s2 = self.s2.lock(); for &p in &protect { n += s2.write_protect_range(p, 4096); } }
        if n != 0 { unsafe { arch_aarch64::kvm::tlb::tlbi_range(self.vttbr(), s.gpa + (first << 12), num << 12); } }
        0
    }

    /// KVM_ENABLE_CAP on the VM fd.
    pub(super) fn enable_cap(&self, c: &KvmEnableCap) -> isize {
        match c.cap {
            cap::KVM_CAP_MANUAL_DIRTY_LOG_PROTECT2 => {
                if c.flags != 0 || c.args[0] & !KVM_DIRTY_LOG_MANUAL_PROTECT_ENABLE != 0 { return -22; }
                self.manual_protect.store(c.args[0] != 0, Ordering::Release);
                0
            }
            _ => -22,
        }
    }
}
