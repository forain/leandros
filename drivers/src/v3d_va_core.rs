//! First-fit placement for the V3D GPU virtual address window, with no kernel dependency.
//! `drm_device_interface` owns the lock and the counters; this decides only where a span goes.
//! Host-tested in drivers/uapi-tests, which includes this file verbatim.
//!
//! There is deliberately NO limit on the number of live spans: the only limit is the window
//! (`top`). A count cap here once made the 1025th live BO of all clients fail, and the failure
//! reached libdrm as EINTR, which it retries forever (cosmic-comp spinning at 4K on the Pi 5).

use alloc::collections::BTreeMap;

/// Round `bytes` up to `grain` (a power of two). `None` for zero or overflow.
pub fn round_up(bytes: u64, grain: u64) -> Option<u64> {
    if bytes == 0 { return None; }
    Some(bytes.checked_add(grain - 1)? & !(grain - 1))
}

/// Lowest address in `[base, top)` where `need` bytes fit between the `spans` (offset -> length).
pub fn first_fit(spans: &BTreeMap<u64, u64>, need: u64, base: u64, top: u64) -> Option<u64> {
    let mut cursor = base;
    for (&off, &len) in spans.iter() {
        if off.saturating_sub(cursor) >= need { break; }
        cursor = cursor.max(off.checked_add(len)?);
    }
    if cursor.checked_add(need)? > top { return None; }
    Some(cursor)
}
