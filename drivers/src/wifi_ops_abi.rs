//! ABI between the kernel and the `wifi_stack` module (CONFIG_WIFI_STACK=m): repr(C) tables and records
//! only, no Rust `dyn`/`Vec` crosses the boundary. Compiled into both sides from this one file.
//!
//! * `KWifiClassOps`: what the module hands the kernel (`kapi_wifi_class_register`): the radio class
//!   entry points the kernel forwards `kapi_wifi_register`, the netif attach/detach and `/proc/net/wifi` to.
//! * `KWifiBackendOps` / `KWifiCmd`: one netctl backend (a `wifi_mgr::Mgr`) as the module registers it
//!   (`kapi_wifi_backend_register`); the kernel wraps it in a `WifiBackend` adapter for netctl.
//! * events go back through `kapi_wifi_emit` (kind + a pointer to the `netctl_abi` record, which is
//!   repr(C)), profiles through `kapi_wifi_profiles` as encoded slot entries.
use netctl_abi::{NcBss, NcScanInfo, NcSsid, NcWifiState};

pub const CMD_SCAN: u32 = 0;
pub const CMD_CONNECT: u32 = 1;
pub const CMD_DISCONNECT: u32 = 2;
pub const CMD_SET_RADIO: u32 = 3;
pub const CMD_PROFILES_CHANGED: u32 = 4;

pub const EV_STATE: u32 = 0;
pub const EV_SIGNAL: u32 = 1;
pub const EV_SCAN_STARTED: u32 = 2;
pub const EV_SCAN_DONE: u32 = 3;
pub const EV_BSS: u32 = 4;
pub const EV_BSS_GONE: u32 = 5;

/// `WifiCmd` as a plain record. `flag`: scan `force` / disconnect `block_autoconnect` / radio `on`.
#[repr(C)]
pub struct KWifiCmd {
    pub kind: u32,
    pub flag: u32,
    pub nssids: usize,
    pub ssids: *const NcSsid,
    pub attempt: u32,
    pub hidden: u8,
    pub akm: u8,
    pub pmf: u8,
    pub has_bssid: u8,
    pub profile_uuid: [u8; 16],
    pub bssid: [u8; 6],
    pub _pad: [u8; 2],
    pub ssid: NcSsid,
    pub secret: *const u8,
    pub secret_len: usize,
}

pub type BssSink = extern "C" fn(usize, *const NcBss);

/// One Wi-Fi backend (one interface), `WifiBackend` as callbacks over `ctx`.
#[repr(C)]
pub struct KWifiBackendOps {
    pub size: usize,
    pub ctx: usize,
    /// NUL-padded driver name (`NcIface.driver`).
    pub driver: [u8; 16],
    pub caps: extern "C" fn(usize) -> u32,
    pub mac: extern "C" fn(usize, *mut u8) -> bool,
    /// 0 or a positive errno.
    pub submit: extern "C" fn(usize, *const KWifiCmd) -> i32,
    pub state: extern "C" fn(usize, *mut NcWifiState),
    pub bss_snapshot: extern "C" fn(usize, BssSink, usize),
    pub last_scan: extern "C" fn(usize, *mut NcScanInfo) -> bool,
}

pub type LineSink = extern "C" fn(usize, *const u8, usize);

/// The radio class the module provides (`ops`/`legacy` are the `wifi_radio` tables, passed through untyped).
#[repr(C)]
pub struct KWifiClassOps {
    pub size: usize,
    pub register_raw: extern "C" fn(*const u8, usize, *const u8) -> i32,
    pub attach: extern "C" fn(*const u8, usize, u32, *const u8, usize) -> bool,
    pub detach: extern "C" fn(u32),
    pub scan_lines: extern "C" fn(LineSink, usize),
}
