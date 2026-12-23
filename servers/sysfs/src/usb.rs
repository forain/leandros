//! `/sys/bus/usb/devices/<bus>-<port>[.<hubport>...]`: one per enumerated USB device with the attributes
//! `lsusb` and libusb's sysfs backend read first (`busnum`, `devnum`, `idVendor`, `idProduct`, `speed`, ...).
//!
//! The kernel registers the device list ([`set_source`]) and emits `sysfs_ev::USB` when it changes, so the
//! provider directory is rebuilt on the next request. The entries are links into `/sys/devices` (`devtree.rs`); the `descriptors` file is not served yet.
use alloc::format;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicUsize, Ordering};

use fscore::synth::{DirProvider, Kind, Spec, Store, Synth};
use crate::tree::provide;

/// One enumerated device.
pub struct Dev {
    pub bus: u8,
    pub port: u8,
    pub route: u32,
    pub address: u8,
    pub vendor: u16,
    pub product: u16,
    /// Linux `speed` text: "1.5", "12", "480", "5000", "10000".
    pub speed_mbps: &'static str,
    pub class: u8,
    pub manufacturer: String,
    pub product_name: String,
    /// Number of its bulk-only mass-storage interface.
    pub storage: Option<u8>,
}

pub type SourceFn = fn() -> Vec<Dev>;
static SOURCE: AtomicUsize = AtomicUsize::new(0);

/// Register the device list (last registration wins).
pub fn set_source(f: SourceFn) {
    SOURCE.store(f as usize, Ordering::Release);
    vfs_server::sysfs_ev::emit(vfs_server::sysfs_ev::USB);
}

/// Detach a device for good (`bus`, `port`, `route`, `address`); 0 or -errno, when it is done.
pub type RemoveFn = fn(u8, u8, u32, u8) -> i32;
static REMOVER: AtomicUsize = AtomicUsize::new(0);

/// Register what a write to a device's `remove` file does.
pub fn set_remover(f: RemoveFn) { REMOVER.store(f as usize, Ordering::Release); }

/// The `remove` file: whatever is written to it, the device leaves the system until it is plugged in again.
pub fn remove_attr(d: &Dev) -> Spec {
    let (bus, port, route, address) = (d.bus, d.port, d.route, d.address);
    let store: Store = Arc::new(move |data: &[u8], cx: &fscore::Cx| {
        // The host's root only, also when the open file was handed on.
        if cx.userns != 0 || cx.caps & (1u64 << 1) == 0 { return Err(fscore::EACCES); } // CAP_DAC_OVERRIDE
        let p = REMOVER.load(Ordering::Acquire);
        let there = devices().iter().any(|d| (d.bus, d.port, d.route, d.address) == (bus, port, route, address));
        if p == 0 || !there { return Err(fscore::Errno(19)); } // ENODEV
        // SAFETY: only `set_remover` stores here, with a `RemoveFn`.
        let r = (unsafe { core::mem::transmute::<usize, RemoveFn>(p) })(bus, port, route, address);
        if r < 0 { Err(fscore::Errno(-r)) } else { Ok(data.len()) }
    });
    Spec { kind: Kind::Attr { show: None, store: Some(store), size: 4096 }, mode: 0o200, uid: 0, gid: 0, gate: None, gate_wr: false, per_caller: false, mute: 0 }
}

pub fn devices() -> Vec<Dev> {
    let p = SOURCE.load(Ordering::Acquire);
    // SAFETY: only `set_source` stores here, with a `SourceFn`.
    if p == 0 { Vec::new() } else { (unsafe { core::mem::transmute::<usize, SourceFn>(p) })() }
}

/// Linux's name: `<bus>-<root port>` then `.<port>` per hub tier.
pub fn name(d: &Dev) -> String {
    let mut s = format!("{}-{}", d.bus, d.port);
    let mut r = d.route;
    while r & 0xF != 0 { s.push_str(&format!(".{}", r & 0xF)); r >>= 4; }
    s
}

fn devpath(d: &Dev) -> String { name(d).split_once('-').map(|x| x.1.into()).unwrap_or_default() }

pub fn attrs(d: &Dev) -> Vec<(&'static str, String)> {
    let mut v = alloc::vec![
        ("busnum", format!("{}\n", d.bus)),
        ("devnum", format!("{}\n", d.address)),
        ("devpath", format!("{}\n", devpath(d))),
        ("idVendor", format!("{:04x}\n", d.vendor)),
        ("idProduct", format!("{:04x}\n", d.product)),
        ("bDeviceClass", format!("{:02x}\n", d.class)),
        ("speed", format!("{}\n", d.speed_mbps)),
        ("dev", format!("189:{}\n", minor(d))),
    ];
    if !d.manufacturer.is_empty() { v.push(("manufacturer", format!("{}\n", d.manufacturer))); }
    if !d.product_name.is_empty() { v.push(("product", format!("{}\n", d.product_name))); }
    v
}

fn minor(d: &Dev) -> u32 { (d.bus as u32).saturating_sub(1) * 128 + (d.address as u32).saturating_sub(1) }

/// The lines of the device's `uevent` file; its events carry the same (`usb::uevent` in drivers/usb).
pub fn props(d: &Dev) -> Vec<(&'static str, String)> {
    alloc::vec![
        ("MAJOR", "189".into()), ("MINOR", format!("{}", minor(d))),
        ("DEVNAME", format!("bus/usb/{:03}/{:03}", d.bus, d.address)), ("DEVTYPE", "usb_device".into()), ("DEVMODE", "0600".into()),
        ("PRODUCT", format!("{:x}/{:x}/0", d.vendor, d.product)), ("TYPE", format!("{:x}/0/0", d.class)),
        ("BUSNUM", format!("{:03}", d.bus)), ("DEVNUM", format!("{:03}", d.address)),
    ]
}

/// A link per device to its directory (`devtree`).
struct Devices;
impl Devices {
    fn link(d: &Dev) -> Spec { Spec::link(format!("../../../{}", crate::devtree::usb_path(d)).as_bytes()) }
}
impl DirProvider for Devices {
    fn lookup(&self, n: &[u8]) -> Option<Spec> { devices().iter().find(|d| name(d).as_bytes() == n).map(Self::link) }
    fn entry(&self, i: usize) -> Option<(Vec<u8>, Spec)> { devices().get(i).map(|d| (name(d).into_bytes(), Self::link(d))) }
    /// One device-list snapshot per batch (not one per entry): a batch never skips or repeats a device.
    fn entries_from(&self, cursor: u64, max: usize, out: &mut Vec<(u64, Vec<u8>, Spec)>) {
        let mut c = cursor;
        for d in devices().iter().skip(cursor as usize) {
            if out.len() >= max { break; }
            c += 1;
            out.push((c, name(d).into_bytes(), Self::link(d)));
        }
    }
}

pub fn build(t: &Arc<Synth>) {
    let _ = t.add_path("bus/usb/drivers", Spec::dir(0o755));
    provide(t, "bus/usb/devices", Arc::new(Devices));
}
