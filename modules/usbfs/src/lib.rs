//! usbfs as a loadable module (CONFIG_USB_DEVIO=m): `/dev/bus/usb/BBB/DDD` with the USBDEVFS_*
//! ioctls libusb needs, for devices no specific class driver wants. The logic is `devio.rs`, shared
//! with the built-in (`=y`) build, which includes it from the kernel crate.
#![no_std]

extern crate alloc;

macro_rules! ulog { ($($a:tt)*) => { kmod_rt::kinfo!($($a)*) } }

mod kenv { pub use kmod_fs::abi::sys_fsk; pub use kmod_kapi::{owner, sched, sys_common, usb}; }
#[path = "devio.rs"]
mod devio;

fn init() -> i32 { devio::init() }
fn exit() { devio::exit() }

kmod_rt::module! {
    name: "usbfs",
    init: init,
    exit: exit,
    ids: [kmod_rt::usb(0xffff, 0xffff, 0, 0)],
}
