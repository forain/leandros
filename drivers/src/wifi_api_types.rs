//! The Wi-Fi control seam's types: commands, events, secrets and the backend trait (no registry
//! statics), so the kernel's `wifi_api` and the `wifi_stack` module share one definition.
use alloc::vec::Vec;
use netctl_abi::{NcBss, NcScanInfo, NcSsid, NcWifiSignal, NcWifiState, SECRET_MAX};

/// Interface index as `/dev/netctl` reports it.
pub type IfIndex = u32;

/// Most Wi-Fi interfaces the seam tracks.
pub const MAX_WIFI: usize = 2;

/// A Wi-Fi secret (passphrase, 64-hex PSK or SAE password). Wiped on drop,
/// redacted in `Debug`.
#[derive(Clone)]
pub struct Secret {
    len: u16,
    bytes: [u8; SECRET_MAX],
}

impl Secret {
    pub const fn empty() -> Self { Secret { len: 0, bytes: [0; SECRET_MAX] } }
    /// `None` when longer than `SECRET_MAX`.
    pub fn new(s: &[u8]) -> Option<Self> {
        if s.len() > SECRET_MAX { return None; }
        let mut v = Self::empty();
        v.bytes[..s.len()].copy_from_slice(s);
        v.len = s.len() as u16;
        Some(v)
    }
    pub fn as_bytes(&self) -> &[u8] { &self.bytes[..self.len as usize] }
    pub fn is_empty(&self) -> bool { self.len == 0 }
}

impl Drop for Secret {
    fn drop(&mut self) {
        for b in self.bytes.iter_mut() {
            // SAFETY: plain byte store; volatile so it is not elided.
            unsafe { core::ptr::write_volatile(b, 0) };
        }
    }
}

impl core::fmt::Debug for Secret {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "Secret(<{} bytes>)", self.len)
    }
}

/// A fully resolved connect request (netctl already looked up the profile
/// for `NETCTL_CONNECT` by uuid, or took the inline fields).
#[derive(Clone, Debug)]
pub struct ConnectParams {
    /// Attempt id to put in every `NcWifiState` of this attempt (non-zero).
    pub attempt: u32,
    /// Profile label (all-zero for an unlabelled inline connect).
    pub profile_uuid: [u8; 16],
    pub ssid: NcSsid,
    /// Join exactly this BSS.
    pub bssid: Option<[u8; 6]>,
    /// `netctl_abi::akm`.
    pub akm: u8,
    /// `netctl_abi::pmf`.
    pub pmf: u8,
    /// Probe for the SSID directly.
    pub hidden: bool,
    pub secret: Secret,
}

/// Commands netctl submits.
#[derive(Clone, Debug)]
pub enum WifiCmd {
    /// Scan (wildcard plus up to `SCAN_MAX_SSIDS` directed probes).
    Scan { ssids: Vec<NcSsid>, force: bool },
    /// Connect; preempts autoconnect and any attempt in progress (the old
    /// one ends FAILED/SUPERSEDED).
    Connect(ConnectParams),
    /// Leave the network; `block_autoconnect` suppresses autoconnect until
    /// the next Connect or ProfilesChanged.
    Disconnect { block_autoconnect: bool },
    /// Soft radio on/off.
    SetRadio(bool),
    /// [`set_profiles`] published a new list: re-evaluate autoconnect, clear
    /// wrong-key blocks and the disconnect block.
    ProfilesChanged,
}

/// Changes a backend reports.
#[derive(Clone, Copy, Debug)]
pub enum WifiEvent {
    State(NcWifiState),
    Signal(NcWifiSignal),
    ScanStarted(NcScanInfo),
    ScanDone(NcScanInfo),
    Bss(NcBss),
    BssGone(NcBss),
}

/// One Wi-Fi backend (one interface).
pub trait WifiBackend: Sync {
    /// Driver name for `NcIface.driver` ("iwlwifi", "wifi_sim").
    fn driver(&self) -> &'static str;
    /// `netctl_abi::wifi_caps` bits.
    fn caps(&self) -> u32;
    /// Current MAC, `None` before the firmware reported it.
    fn mac(&self) -> Option<[u8; 6]>;
    /// Queue a command. Must not block. `Err(errno)` (positive errno:
    /// ENETDOWN radio off / not ready, EOPNOTSUPP unsupported AKM, EINVAL).
    fn submit(&self, cmd: WifiCmd) -> Result<(), i32>;
    /// Current link state (ifindex filled in).
    fn state(&self) -> NcWifiState;
    /// Append every cached BSS to `out`.
    fn bss_snapshot(&self, out: &mut Vec<NcBss>);
    /// The last completed scan, `None` before the first.
    fn last_scan(&self) -> Option<NcScanInfo>;
}

