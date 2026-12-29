//! kapi exports: Wi-Fi radio class
use super::*;

/// Register a Wi-Fi radio. The kernel owns the connection manager and runs it on its own kthread;
/// the table (`drivers::wifi_radio::KWifiRadioOps`) names the radio and carries its callbacks.
/// `legacy` may be null. Returns the registry index, or -errno (-22 bad table, -17 name taken,
/// -12 no thread, -19 no Wi-Fi stack in this kernel).
#[cfg(feature = "drv-wifi-stack")]
#[no_mangle]
pub extern "C" fn kapi_wifi_register(_owner: KmodId, ops: *const drivers::wifi_radio::KWifiRadioOps, ctx: usize,
                                     legacy: *const drivers::wifi_radio::KLegacy) -> i32 {
    // The module cannot reach the manager's `wifi.*` knobs; the built-in driver applies them in its init.
    drivers::wifi_pref::set_knobs(crate::boot_cmdline().unwrap_or(""));
    drivers::wifi_class::register_raw(ops, ctx, legacy)
}

#[cfg(all(feature = "mod-wifi-stack", not(feature = "drv-wifi-stack")))]
#[no_mangle]
pub extern "C" fn kapi_wifi_register(_owner: KmodId, ops: *const u8, ctx: usize, legacy: *const u8) -> i32 {
    drivers::wifi_class::register_raw(ops, ctx, legacy)
}

#[cfg(not(any(feature = "drv-wifi-stack", feature = "mod-wifi-stack")))]
#[no_mangle]
pub extern "C" fn kapi_wifi_register(_owner: KmodId, _ops: *const u8, _ctx: usize, _legacy: *const u8) -> i32 { -19 }

/// The `wifi_stack` module hands over its `KWifiClassOps` (permanent: no `exit`). -22 short table,
/// -17 already registered, -19 unless CONFIG_WIFI_STACK=m.
#[cfg(all(feature = "mod-wifi-stack", not(feature = "drv-wifi-stack")))]
#[no_mangle]
pub extern "C" fn kapi_wifi_class_register(owner: KmodId, ops: *const u8, size: usize) -> i32 {
    if ops.is_null() || size < core::mem::size_of::<drivers::wifi_ops_abi::KWifiClassOps>() { return -22; }
    let r = drivers::wifi_shim::wifi_class::register(crate::kmod::gate::owner(owner).0, unsafe { &*(ops as *const drivers::wifi_ops_abi::KWifiClassOps) });
    if r == 0 { crate::kmod::registry::note_registration(owner, RegKind::WIFI_STACK, 0); }
    r
}

#[cfg(not(all(feature = "mod-wifi-stack", not(feature = "drv-wifi-stack"))))]
#[no_mangle]
pub extern "C" fn kapi_wifi_class_register(_owner: KmodId, _ops: *const u8, _size: usize) -> i32 { -19 }

/// Register a netctl backend (a module-side `Mgr`) for `ifindex`: 0 ok, -22 bad table, -17 refused.
#[cfg(all(feature = "mod-wifi-stack", not(feature = "drv-wifi-stack")))]
#[no_mangle]
pub extern "C" fn kapi_wifi_backend_register(_owner: KmodId, ifindex: u32, ops: *const u8) -> i32 {
    match drivers::wifi_shim::KBackend::new(ops as *const drivers::wifi_ops_abi::KWifiBackendOps) {
        Some(b) => if drivers::wifi_api::register(ifindex, b) { 0 } else { -17 },
        None => -22,
    }
}

#[cfg(not(all(feature = "mod-wifi-stack", not(feature = "drv-wifi-stack"))))]
#[no_mangle]
pub extern "C" fn kapi_wifi_backend_register(_owner: KmodId, _ifindex: u32, _ops: *const u8) -> i32 { -19 }

#[cfg(all(feature = "mod-wifi-stack", not(feature = "drv-wifi-stack")))]
#[no_mangle]
pub extern "C" fn kapi_wifi_backend_unregister(_owner: KmodId, ifindex: u32) -> bool { drivers::wifi_api::unregister(ifindex) }

#[cfg(not(all(feature = "mod-wifi-stack", not(feature = "drv-wifi-stack"))))]
#[no_mangle]
pub extern "C" fn kapi_wifi_backend_unregister(_owner: KmodId, _ifindex: u32) -> bool { false }

/// Report a backend event: `kind` is `wifi_ops_abi::EV_*`, `rec` points at the matching `netctl_abi` record.
#[cfg(all(feature = "mod-wifi-stack", not(feature = "drv-wifi-stack")))]
#[no_mangle]
pub extern "C" fn kapi_wifi_emit(ifindex: u32, kind: u32, rec: *const u8) { drivers::wifi_shim::emit_raw(ifindex, kind, rec) }

#[cfg(not(all(feature = "mod-wifi-stack", not(feature = "drv-wifi-stack"))))]
#[no_mangle]
pub extern "C" fn kapi_wifi_emit(_ifindex: u32, _kind: u32, _rec: *const u8) {}

/// Copy out the netctl profile list as encoded slot entries (`ENTRY_SIZE` each, at most `cap`); returns
/// the total count, `*gen` the list generation.
#[cfg(all(feature = "mod-wifi-stack", not(feature = "drv-wifi-stack")))]
#[no_mangle]
pub extern "C" fn kapi_wifi_profiles(gen: *mut u32, buf: *mut u8, cap: usize) -> usize { drivers::wifi_shim::profiles_raw(gen, buf, cap) }

#[cfg(not(all(feature = "mod-wifi-stack", not(feature = "drv-wifi-stack"))))]
#[no_mangle]
pub extern "C" fn kapi_wifi_profiles(_gen: *mut u32, _buf: *mut u8, _cap: usize) -> usize { 0 }
