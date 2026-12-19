//! kapi export: read-only AMD SMN access (lane k10temp). Address allow-list and the index/data lock live in
//! `drivers::amd_smn`; this only forwards.
use super::*;

/// Read the 32-bit SMN register `addr` of `node` (0 only) into `*out`. 0, -19 (no AMD root complex), -22.
#[no_mangle]
pub extern "C" fn kapi_amd_smn_read(node: u32, addr: u32, out: *mut u32) -> i32 {
    if out.is_null() { return -22; }
    #[cfg(target_arch = "x86_64")]
    {
        if node != 0 || !drivers::amd_smn::allowed(addr) { return -22; }
        match drivers::amd_smn::read(node, addr) {
            Some(v) => { unsafe { *out = v; } 0 }
            None => -19,
        }
    }
    #[cfg(not(target_arch = "x86_64"))]
    { let _ = (node, addr); -19 }
}
