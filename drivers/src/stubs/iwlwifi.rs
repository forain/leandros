//! `CONFIG_IWLWIFI=n`: the entry points other code calls. `scan_lines` still
//! serves /proc/net/wifi for whichever other Wi-Fi backend is built.
use alloc::string::String;
pub fn kexec_stop() -> Option<String> { None }
pub fn scan_lines(_out: &mut String) {
    #[cfg(any(feature = "wifi-stack", feature = "wifi-stack-api"))]
    crate::wifi_class::scan_lines(_out);
}
