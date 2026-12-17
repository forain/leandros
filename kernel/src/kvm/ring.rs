//! Per-vCPU dirty ring (Linux virt/kvm/dirty_ring.c). The kernel produces entries on a stage-2
//! write fault of a logged page and publishes each with a release store of `flags = DIRTY`;
//! userspace harvests DIRTY entries, sets `flags = RESET` (release) and calls
//! KVM_RESET_DIRTY_RINGS, which consumes the RESET entries in order (acquire), clears them and
//! write-protects the pages again. The ring pages are mapped from the vCPU fd at
//! `KVM_DIRTY_LOG_PAGE_OFFSET`.
use super::*;
use ::kvm::dirtyring::soft_limit;

pub struct DirtyRing {
    /// One kernel frame per 4 KiB of ring (the vCPU fd mapping takes its own reference on each).
    pages: Vec<usize>,
    entries: u32,
    /// Producer index (entries ever pushed) and consumer index (entries reset).
    dirty: AtomicU32,
    reset: AtomicU32,
    lock: Mutex<()>,
}

impl DirtyRing {
    pub fn new(bytes: usize) -> Option<DirtyRing> {
        let mut pages = Vec::new();
        for _ in 0..bytes / 4096 {
            match kenv::buddy_alloc(0) {
                Some(pa) => { unsafe { core::ptr::write_bytes(kenv::phys_to_virt(pa) as *mut u8, 0, 4096); } pages.push(pa); }
                None => { for pa in pages { kenv::pageref_unref_or_free(pa); } return None; }
            }
        }
        Some(DirtyRing { pages, entries: (bytes / 16) as u32, dirty: AtomicU32::new(0), reset: AtomicU32::new(0), lock: Mutex::new(()) })
    }

    pub fn pages(&self) -> &[usize] { &self.pages }

    fn entry(&self, idx: u32) -> *mut KvmDirtyGfn {
        let i = (idx & (self.entries - 1)) as usize;
        let pa = self.pages[i * 16 / 4096];
        (kenv::phys_to_virt(pa) + (i * 16) % 4096) as *mut KvmDirtyGfn
    }

    fn flags(&self, idx: u32) -> &AtomicU32 { unsafe { AtomicU32::from_ptr(self.entry(idx) as *mut u32) } }

    /// Entries pushed and not yet reset.
    pub fn used(&self) -> u32 { self.dirty.load(Ordering::Acquire).wrapping_sub(self.reset.load(Ordering::Acquire)) }

    /// Linux `kvm_dirty_ring_soft_full`: the vCPU leaves KVM_RUN until userspace resets the ring.
    pub fn soft_full(&self) -> bool { self.used() >= soft_limit(self.entries) }

    /// Publish `(slot, offset)`. False when the ring is completely full (the caller falls back to the bitmap).
    pub fn push(&self, slot: u32, offset: u64) -> bool {
        let _g = self.lock.lock();
        let d = self.dirty.load(Ordering::Relaxed);
        if d.wrapping_sub(self.reset.load(Ordering::Acquire)) >= self.entries { return false; }
        let e = self.entry(d);
        unsafe {
            core::ptr::addr_of_mut!((*e).slot).write_volatile(slot);
            core::ptr::addr_of_mut!((*e).offset).write_volatile(offset);
        }
        self.flags(d).store(KVM_DIRTY_GFN_F_DIRTY, Ordering::Release);
        self.dirty.store(d.wrapping_add(1), Ordering::Release);
        true
    }

    /// KVM_RESET_DIRTY_RINGS for this ring: consume entries userspace marked RESET, in order,
    /// stopping at the first one that is not. Returns how many were consumed.
    pub fn collect_reset(&self, out: &mut Vec<(u32, u64)>) -> u32 {
        let _g = self.lock.lock();
        let end = self.dirty.load(Ordering::Acquire);
        let mut r = self.reset.load(Ordering::Relaxed);
        let mut n = 0;
        while r != end {
            let f = self.flags(r);
            if f.load(Ordering::Acquire) & KVM_DIRTY_GFN_F_RESET == 0 { break; }
            let e = self.entry(r);
            let (slot, off) = unsafe { (core::ptr::addr_of!((*e).slot).read_volatile(), core::ptr::addr_of!((*e).offset).read_volatile()) };
            f.store(0, Ordering::Release);
            out.push((slot, off));
            r = r.wrapping_add(1);
            n += 1;
        }
        self.reset.store(r, Ordering::Release);
        n
    }
}

impl Drop for DirtyRing {
    fn drop(&mut self) {
        // A user mapping holds its own reference on every frame.
        for &pa in &self.pages { kenv::pageref_unref_or_free(pa); }
    }
}
