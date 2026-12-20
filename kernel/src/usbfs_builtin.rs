//! CONFIG_USB_DEVIO=y: usbfs built into the kernel. The code is `modules/usbfs/src/devio.rs`, the same
//! file the loadable module builds; `kenv` points it at `kmod-kapi`, whose `kapi_*` imports resolve to the
//! kernel's own exports (owner 0 = no module gate).
macro_rules! ulog { ($($a:tt)*) => { drivers::pci::serial_debug(&alloc::format!("[usbfs] {}\n", format_args!($($a)*))) } }

mod kenv { pub use kmod_fs::abi::sys_fsk; pub use kmod_kapi::{owner, sched, sys_common, usb}; }
#[path = "../../modules/usbfs/src/devio.rs"]
mod devio;

pub fn init() { let _ = devio::init(); }
