//! NPT flush protocol: generation + kick + wait, before the frames of an unmapped page are unpinned.
//!
//! SVM has no remote TLB shootdown for nested translations: after a table write that removes or
//! downgrades a mapping, every vCPU that may still hold the old translation (it is inside the guest,
//! or entered it before the write) must drop it. The writer
//!   1. bumps the VM generation ([`FlushGen::request`]),
//!   2. kicks every vCPU that is in the guest with a stale generation (physical IPI, vector 0xFC:
//!      the interrupt forces a #VMEXIT, and every VMRUN re-checks the generation),
//!   3. waits until none of them is still running on the old generation,
//! and only then unpins the frames.
//!
//! A vCPU calls [`VcpuFlush::enter`] right before VMRUN (interrupts masked, GIF clear); a `true`
//! result means "set VMCB TLB_CONTROL to flush this guest's translations" (ASID flush, 0x3 on
//! hardware with FlushByAsid, else a new ASID). [`VcpuFlush::exit`] runs after #VMEXIT. All
//! orderings are SeqCst: this is a store-buffer pattern (writer: bump gen, read in_guest; vCPU:
//! set in_guest, read gen) so at least one side sees the other.
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering::SeqCst};

/// Per-VM flush generation. Starts at 0 (nothing to flush).
#[derive(Default)]
pub struct FlushGen { gen: AtomicU64 }

impl FlushGen {
    pub const fn new() -> FlushGen { FlushGen { gen: AtomicU64::new(0) } }
    /// Start a flush: returns the generation every vCPU must reach before the caller may unpin.
    pub fn request(&self) -> u64 { self.gen.fetch_add(1, SeqCst) + 1 }
    pub fn current(&self) -> u64 { self.gen.load(SeqCst) }
}

/// Per-vCPU flush state.
#[derive(Default)]
pub struct VcpuFlush {
    in_guest: AtomicBool,
    /// Last generation this vCPU flushed up to (set at entry, before the guest runs).
    seen: AtomicU64,
}

impl VcpuFlush {
    pub const fn new() -> VcpuFlush { VcpuFlush { in_guest: AtomicBool::new(false), seen: AtomicU64::new(0) } }

    /// Before VMRUN. True: the VMCB must flush this guest's TLB entries on this entry.
    pub fn enter(&self, g: &FlushGen) -> bool {
        self.in_guest.store(true, SeqCst);
        let cur = g.current();
        self.seen.swap(cur, SeqCst) < cur
    }

    /// After #VMEXIT (also when VMRUN was never executed).
    pub fn exit(&self) { self.in_guest.store(false, SeqCst); }

    /// The writer must kick this vCPU for generation `gen`.
    pub fn needs_kick(&self, gen: u64) -> bool { !self.done(gen) }

    /// This vCPU holds no translation older than `gen`.
    pub fn done(&self, gen: u64) -> bool { !self.in_guest.load(SeqCst) || self.seen.load(SeqCst) >= gen }
}

/// Run the whole protocol: bump the generation, `kick(i)` every vCPU that may hold stale
/// translations (once), `relax()` while waiting. Returns the generation. The caller unpins
/// afterwards. A vCPU that is not in the guest costs nothing (its next `enter` flushes).
pub fn flush_all(g: &FlushGen, vcpus: &[&VcpuFlush], mut kick: impl FnMut(usize), mut relax: impl FnMut()) -> u64 {
    let gen = g.request();
    for (i, v) in vcpus.iter().enumerate() {
        if v.needs_kick(gen) { kick(i); }
    }
    for v in vcpus {
        while !v.done(gen) { relax(); }
    }
    gen
}
