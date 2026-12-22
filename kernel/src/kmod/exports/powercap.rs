//! kapi exports: the powercap (RAPL) provider (lane thermdrv2). The kernel only forwards to `drivers::powercap_shim`; the
//! registration is recorded against the owner (`RegKind::POWERCAP`) and withdrawn on unload or failed init.
use super::*;
#[cfg(target_arch = "x86_64")]
use kmod_abi::powercap::KPowercapOps;

/// Register the provider table (copied). 0, -17 taken, -22 short table, -38 off x86_64.
#[no_mangle]
pub extern "C" fn kapi_powercap_register(owner: KmodId, ops: *const u8, size: usize) -> i32 {
    #[cfg(target_arch = "x86_64")]
    {
        if ops.is_null() || size < core::mem::size_of::<KPowercapOps>() { return -22; }
        let r = drivers::powercap_shim::register(unsafe { &*(ops as *const KPowercapOps) });
        if r == 0 { crate::kmod::registry::note_registration(owner, RegKind::POWERCAP, 0); }
        r
    }
    #[cfg(not(target_arch = "x86_64"))]
    { let _ = (owner, ops, size); -38 }
}

#[no_mangle]
pub extern "C" fn kapi_powercap_unregister(owner: KmodId) -> i32 {
    #[cfg(target_arch = "x86_64")]
    {
        let r = drivers::powercap_shim::unregister();
        if r == 0 { crate::kmod::registry::drop_registration(owner, RegKind::POWERCAP, 0); }
        r
    }
    #[cfg(not(target_arch = "x86_64"))]
    { let _ = owner; -38 }
}

/// Unload / failed-init release (`RegKind::POWERCAP`): withdraw the table (already gone after a normal `exit`).
pub fn powercap_release(_handle: u64) -> bool {
    #[cfg(target_arch = "x86_64")]
    { let r = drivers::powercap_shim::unregister(); r == 0 || r == -2 }
    #[cfg(not(target_arch = "x86_64"))]
    { true }
}
