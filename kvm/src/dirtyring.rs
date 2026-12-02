//! Dirty-ring helpers (pure, host-tested): ring size validation and the batching of harvested
//! entries into runs, as Linux `kvm_dirty_ring_reset` coalesces them into 64-page masks.
use crate::abi::{KVM_DIRTY_RING_MAX_ENTRIES, KVM_DIRTY_RING_RSVD_ENTRIES};
use alloc::vec::Vec;

/// Linux `kvm_vm_ioctl_enable_dirty_log_ring` size rules (bytes): a power of two, at least a page
/// and at least the reserved entries, at most `KVM_DIRTY_RING_MAX_ENTRIES` entries.
pub fn valid_ring_bytes(size: u64) -> bool {
    size.is_power_of_two()
        && size >= 4096
        && size >= KVM_DIRTY_RING_RSVD_ENTRIES as u64 * 16
        && size <= KVM_DIRTY_RING_MAX_ENTRIES as u64 * 16
}

/// Entries at which a vCPU must leave KVM_RUN with KVM_EXIT_DIRTY_RING_FULL.
pub fn soft_limit(entries: u32) -> u32 { entries - KVM_DIRTY_RING_RSVD_ENTRIES }

/// Sort harvested `(slot, page offset)` pairs and merge neighbours into `(slot, first, count)` runs.
pub fn coalesce(ents: &mut Vec<(u32, u64)>) -> Vec<(u32, u64, u64)> {
    ents.sort_unstable();
    ents.dedup();
    let mut out: Vec<(u32, u64, u64)> = Vec::new();
    for &(s, o) in ents.iter() {
        match out.last_mut() {
            Some(r) if r.0 == s && r.1 + r.2 == o => r.2 += 1,
            _ => out.push((s, o, 1)),
        }
    }
    out
}
