//! USB subsystem.
//!
//! Architecture:
//!   platform   — clock / yield / log hooks installed by the kernel
//!   dma        — `DmaBuf`, the only memory ever handed to a controller
//!   transport  — `BulkTransport` + `UsbErr`, the seam to the class driver
//!   xhci       — xHCI host controller driver (polled, root ports only)
//!   selftest   — raw BOT self-test over any `BulkTransport`
//!   hid        — boot-protocol keyboard / mouse class driver, polled from
//!                the timer tick through xHCI interrupt pipes
//!   descriptor, endpoint, device, transfer, hub, hcd — protocol types and
//!                the older (not yet wired) hub/HCD model
//!
//! Entry points for the kernel: [`probe_xhci`] once per controller, then
//! [`mass_storage_devices`] to take the bulk-only transports and
//! [`devices`] for `lsusb`.

#![no_std]

extern crate alloc;

pub mod platform;
mod devreset;
pub use devreset::{reset_function, ResetErr};
pub mod dma;
pub mod transport;
pub mod selftest;
pub mod descriptor;
pub mod device;
pub mod endpoint;
pub mod hcd;
pub mod hid;
pub mod hub;
pub mod hubproto;
pub mod msc;
pub mod transfer;
pub mod xhci;
#[cfg(feature = "uvc")]
pub mod uvc;
#[cfg(feature = "uvc")]
pub mod uvcenv;
pub mod isocdesc;
pub mod cfgdesc;
pub mod binding;
pub mod class;

pub use descriptor::*;
pub use device::UsbDevice;
pub use endpoint::{Endpoint, TransferType, Direction};
pub use hcd::HostControllerDriver;
pub use transfer::{Urb, UrbStatus, TransferFlags};
pub use transport::{BulkTransport, UsbErr};
pub use xhci::XhciBulk;

use alloc::string::String;
use alloc::format;
use alloc::sync::Arc;
use alloc::vec::Vec;
use spin::Mutex;

/// One enumerated device (for `lsusb` and logs).
#[derive(Clone, Debug)]
pub struct UsbDeviceInfo {
    /// Controller number, 1-based.
    pub bus: u8,
    /// Root-hub port, 1-based.
    pub port: u8,
    /// Route string below the root port (0 = on it; one nibble per hub tier).
    pub route: u32,
    pub slot: u8,
    /// Device number on the bus: the address the controller assigned, plus 1 (the root hub is device 1).
    pub address: u8,
    pub vendor: u16,
    pub product: u16,
    /// Port speed ID (xhci::context::SPEED_*).
    pub speed: u8,
    /// bDeviceClass, or the first interface's class when that is 0.
    pub class: u8,
    pub manufacturer: String,
    pub product_name: String,
    /// A bulk-only mass-storage interface was configured.
    pub mass_storage: bool,
    pub interface: u8,
    /// The bulk-only mass-storage interface in the descriptors, whoever drives it: with the storage driver as a module
    /// `mass_storage` stays false, and `/sys` still needs the interface's directory, where the module puts its disks.
    pub storage_iface: Option<u8>,
    /// HID roles configured (`hid::ROLE_*` bits; 0 = not a HID device).
    pub hid: u8,
    /// The device descriptor and the checked first configuration, as `/sys` and usbfs show them.
    pub descriptors: Arc<Vec<u8>>,
}

type Controller = Arc<Mutex<xhci::Xhci>>;

static CONTROLLERS: Mutex<Vec<Controller>> = Mutex::new(Vec::new());
static DEVICES: Mutex<Vec<UsbDeviceInfo>> = Mutex::new(Vec::new());
static MASS_STORAGE: Mutex<Vec<XhciBulk>> = Mutex::new(Vec::new());

/// Called (task context) whenever the device list changed: a device was enumerated or went away.
static CHANGE_HOOK: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);

/// Register the device-list change callback (last registration wins).
pub fn set_change_hook(f: fn()) { CHANGE_HOOK.store(f as usize, core::sync::atomic::Ordering::Release); }

fn devices_changed() {
    let p = CHANGE_HOOK.load(core::sync::atomic::Ordering::Acquire);
    if p != 0 { (unsafe { core::mem::transmute::<usize, fn()>(p) })(); }
}

/// Bring up the xHCI controller whose BAR is mapped at `base` (`len`
/// bytes), enumerate its root ports, print one lsusb-style line per device,
/// run the BOT self-test if enabled, and register the results. Returns the
/// number of devices found.
///
/// # Safety
/// `base..base+len` must be the controller's BAR mapped as device memory,
/// with PCI memory decoding and bus mastering enabled.
pub unsafe fn probe_xhci(base: usize, len: usize) -> Result<usize, &'static str> {
    let bus = (CONTROLLERS.lock().len() + 1) as u8;
    let (hc, found) = xhci::probe(base, len, bus)?;
    let mut n = found.len();
    let mut bulks = Vec::new();
    for e in found {
        if let Some(b) = adopt(bus, e, false) { bulks.push(b); }
    }
    CONTROLLERS.lock().push(hc.clone());
    devices_changed(); // its root hub
    // Devices behind hubs found at boot (nested hubs come up in the same pass).
    let mut ev = Vec::new();
    n += scan_hubs(bus, &hc, &mut ev);
    for e in ev {
        if let HotEvent::Added(b) = e { bulks.push(b); }
    }
    for mut b in bulks {
        if platform::selftest() {
            let (bus, slot) = b.location();
            let mut label = String::new();
            let _ = core::fmt::Write::write_fmt(&mut label, format_args!("bus {} slot {}", bus, slot));
            selftest::run(&mut b, &label);
        }
        MASS_STORAGE.lock().push(b);
    }
    Ok(n)
}

/// Linux sysfs name of a device: "1-3" on a root port, "1-3.1.2" behind hubs.
pub fn sys_name(bus: u8, port: u8, route: u32) -> String {
    let mut s = format!("{}-{}", bus, port);
    let mut r = route;
    while r & 0xF != 0 {
        s.push_str(&format!(".{}", r & 0xF));
        r >>= 4;
    }
    s
}

/// Directory of a device below /sys/devices/platform (the tree is built in `servers/sysfs/src/devtree.rs`).
pub fn sys_path(i: &UsbDeviceInfo) -> String { format!("usb{}/{}", i.bus, sys_name(i.bus, i.port, i.route)) }

/// For a disk on interface `iface` of the device on (`bus`, `slot`): the interface's directory below /sys/devices, and the device's
/// vendor and model strings. None when the device already left.
pub fn disk_place(bus: u8, slot: u8, iface: u8) -> Option<(String, String, String)> {
    let d = DEVICES.lock().iter().find(|d| d.bus == bus && d.slot == slot).cloned()?;
    Some((format!("platform/{}/{}:1.{}", sys_path(&d), sys_name(d.bus, d.port, d.route), iface), d.manufacturer, d.product_name))
}

/// NETLINK_KOBJECT_UEVENT add/remove for a USB device (the usb_device kobject).
fn uevent(action: &str, i: &UsbDeviceInfo) {
    let path = format!("/devices/platform/{}", sys_path(i));
    let minor = (i.bus as u32).saturating_sub(1) * 128 + (i.address as u32).saturating_sub(1);
    ipc::uevent::emit(action, &path, &[
        ("SUBSYSTEM", String::from("usb")),
        ("MAJOR", String::from("189")),
        ("MINOR", format!("{}", minor)),
        ("DEVNAME", format!("bus/usb/{:03}/{:03}", i.bus, i.address)),
        ("DEVTYPE", String::from("usb_device")),
        ("DEVMODE", String::from("0600")), // the node is root's: raw access to every device on the bus
        ("PRODUCT", format!("{:x}/{:x}/0", i.vendor, i.product)),
        ("TYPE", format!("{:x}/0/0", i.class)),
        ("BUSNUM", format!("{:03}", i.bus)),
        ("DEVNUM", format!("{:03}", i.address)),
    ]);
}

/// "port 3", or "port 3.1.2" behind hubs (Linux's sysfs port path).
fn loc_name(port: u8, route: u32) -> String {
    let mut s = String::new();
    let _ = core::fmt::Write::write_fmt(&mut s, format_args!("port {}", port));
    let mut r = route;
    while r & 0xF != 0 {
        let _ = core::fmt::Write::write_fmt(&mut s, format_args!(".{}", r & 0xF));
        r >>= 4;
    }
    s
}

/// Register a freshly enumerated device: log it, record it, hand its HID
/// pipes to the HID poll and its hub ports to the hot-plug scan. Returns its
/// mass-storage transport.
fn adopt(bus: u8, e: xhci::Enumerated, hot: bool) -> Option<XhciBulk> {
    let xhci::Enumerated { info: i, bulk, hid: pipes, hub, audio } = e;
    let hid_role = hid::role_name(i.hid);
    usb_log!("[USB] Bus {:03} Device {:03}: ID {:04x}:{:04x} {} {} [{}{}, {}, class {:02x}{}{}{}]\n",
             i.bus, i.address, i.vendor, i.product,
             if i.manufacturer.is_empty() { "?" } else { &i.manufacturer },
             if i.product_name.is_empty() { "?" } else { &i.product_name },
             if hot { "connected on " } else { "" }, loc_name(i.port, i.route),
             xhci::context::speed_name(i.speed), i.class,
             if i.mass_storage { ", bulk-only mass storage" } else { "" },
             if hid_role.is_empty() { "" } else { ", " }, hid_role);
    if let Some(h) = hub {
        usb_log!("[USB] Bus {:03} Device {:03}: hub with {} ports\n", i.bus, i.address, h.nports);
        HUBS.lock().push((bus, h));
    }
    if !pipes.is_empty() {
        let name = if i.product_name.is_empty() { "USB HID device" } else { i.product_name.as_str() };
        hid::register(pipes, name, hid::initial_leds(), i.vendor, i.product);
    }
    let is_bt = i.class == 0xE0;
    let (vid, pid) = (i.vendor, i.product);
    // The event comes last: who gets it looks the device up in /sys.
    DEVICES.lock().push(i.clone());
    devices_changed();
    uevent("add", &i);
    let audio = match audio {
        Some(f) if is_bt && !cfg!(feature = "bt-module") => {
            usb_log!("[USB] bus {} slot {}: Bluetooth HCI function\n", bus, f.slot);
            xhci::btusb::register(f);
            None
        }
        a => a,
    };
    // Class drivers (video, and any registered at run time) get the function first.
    let audio = match audio {
        Some(f) => match class::offer(f, bus, vid, pid) {
            class::Offer::Claimed | class::Offer::Kept => None,
            // CONFIG_BT=m with no module loaded: leave the controller unclaimed (not an audio function).
            class::Offer::NoMatch(_) if is_bt => None,
            class::Offer::NoMatch(f) => Some(f),
        },
        None => None,
    };
    if let Some(f) = audio { builtin_audio(bus, f); }
    bulk
}

/// A function that no class driver wants goes to the built-in audio driver, if it streams.
fn builtin_audio(bus: u8, f: xhci::isoch::UsbFunction) {
    if !xhci::isoch::has_audio_streaming(&f.cfg) { return; }
    usb_log!("[USB] bus {} slot {}: audio function, {} isochronous endpoint(s)\n",
             bus, f.slot, f.isoch_endpoints().len());
    xhci::isoch::register_audio(f);
}

/// A change seen by [`hotplug_scan`].
pub enum HotEvent {
    /// The mass-storage device on (bus, slot) is gone. Its slot is still
    /// allocated (transfers on it already fail) and its disks are retired
    /// ([`set_storage_gone`]): the class driver calls [`release_slot`].
    Gone { bus: u8, slot: u8 },
    /// A new device came up with a bulk-only mass-storage interface.
    Added(XhciBulk),
}

/// Called by the scan for a mass-storage device (bus, slot) that left, before its removal is announced.
static STORAGE_GONE: Mutex<Option<fn(u8, u8)>> = Mutex::new(None);

/// `f` retires the disks of the mass-storage device on (bus, slot). It runs in the thread of [`hotplug_scan`] with no
/// lock held; the slot stays allocated until [`release_slot`].
pub fn set_storage_gone(f: fn(u8, u8)) { *STORAGE_GONE.lock() = Some(f); }

/// Configured hubs (bus, ports), polled by [`hotplug_scan`].
static HUBS: Mutex<Vec<(u8, xhci::HubPorts)>> = Mutex::new(Vec::new());

/// `usb.tbxhci=0` (set by the kernel from the command line): skip the
/// controller-gone guard in [`hotplug_scan`].
pub static TBXHCI_GUARD_OFF: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);
/// Buses whose controller was seen reading all-ones.
static GONE: Mutex<Vec<u8>> = Mutex::new(Vec::new());
/// (bus, root port, route) whose device failed to enumerate or was removed
/// on request: left alone until the port reports a disconnect or a
/// connection change.
static HOT_FAILED: Mutex<Vec<(u8, u8, u32)>> = Mutex::new(Vec::new());

/// Whether `route` is `at` or a port below it (same root port).
fn under(route: u32, at: u32) -> bool {
    let tiers = (0..5).take_while(|i| (at >> (4 * i)) & 0xF != 0).count() as u32;
    let mask = if tiers == 0 { 0 } else { (1u32 << (4 * tiers)) - 1 };
    route & mask == at
}

/// The device at (bus, root port, route) and everything behind it left: their
/// slots are marked gone (transfers fail at once), HID pipes detached and
/// their slots freed, hubs dropped from the scan, and mass storage reported
/// to its driver. A device's removal is announced after its drivers have let
/// go, so after the removal of its disks and input devices, as on Linux.
fn detach(bus: u8, hc: &Controller, port: u8, route: u32, ev: &mut Vec<HotEvent>) {
    let mut gone: Vec<UsbDeviceInfo> = {
        let mut d = DEVICES.lock();
        let (g, keep): (Vec<_>, Vec<_>) = d.drain(..)
            .partition(|x| x.bus == bus && x.port == port && under(x.route, route));
        *d = keep;
        g
    };
    HUBS.lock().retain(|(b, h)| !(*b == bus && h.root_port == port && under(h.route, route)));
    HOT_FAILED.lock().retain(|&(b, p, r)| !(b == bus && p == port && under(r, route)));
    devreset::forget(bus, port, route);
    if !gone.is_empty() { devices_changed(); }
    // All of them stop answering first, then they leave one by one: devices before the hub they are on, as Linux reports it.
    for i in &gone { xhci::mark_slot_gone(hc, i.slot); }
    gone.sort_unstable_by_key(|i| hubproto::removal_key(i.route));
    for i in &gone {
        usb_log!("[USB] Bus {:03} Device {:03}: disconnected from {}\n", bus, i.address, loc_name(port, i.route));
        if i.mass_storage {
            let hook = *STORAGE_GONE.lock();
            if let Some(f) = hook { f(bus, i.slot); }
            uevent("remove", i);
            ev.push(HotEvent::Gone { bus, slot: i.slot });
        } else {
            if i.hid != 0 { hid::detach_where(|p| p.pipe.slot() == i.slot && p.pipe.on(hc)); }
            xhci::isoch::detach(hc, i.slot);
            class::detach(hc, i.slot);
            xhci::release_slot(hc, i.slot);
            usb_log!("[USB] bus {} slot {}: released\n", bus, i.slot);
            uevent("remove", i);
        }
    }
}

/// One port (root port, or hub port at `route`): `ccs` = connected now,
/// `changed` = its connect-change latch was set (and has been cleared).
fn scan_one(bus: u8, hc: &Controller, port: u8, route: u32, ccs: bool, changed: bool,
            ev: &mut Vec<HotEvent>, enumerate: impl FnOnce() -> Result<xhci::Enumerated, &'static str>) -> bool {
    let changed = devreset::take_failed(bus, port, route) || changed;
    let known = DEVICES.lock().iter().any(|d| d.bus == bus && d.port == port && d.route == route);
    if known {
        if ccs && !changed { return false; }
        if ccs {
            usb_log!("[USB] bus {} {}: connection changed since the last scan (re-plugged)\n", bus, loc_name(port, route));
        }
        detach(bus, hc, port, route, ev);
    }
    if changed || !ccs { HOT_FAILED.lock().retain(|&f| f != (bus, port, route)); }
    if !ccs || HOT_FAILED.lock().contains(&(bus, port, route)) { return false; }
    match enumerate() {
        Ok(e) => {
            if let Some(b) = adopt(bus, e, true) { ev.push(HotEvent::Added(b)); }
            true
        }
        Err(why) => {
            usb_log!("[USB] bus {} {}: hot-plug enumeration failed: {}\n", bus, loc_name(port, route), why);
            HOT_FAILED.lock().push((bus, port, route));
            false
        }
    }
}

/// Poll every hub port of `bus` (GET_STATUS). A hub enumerated during the
/// pass is scanned in the same pass. Returns the number of devices added.
fn scan_hubs(bus: u8, hc: &Controller, ev: &mut Vec<HotEvent>) -> usize {
    let mut done: Vec<u32> = Vec::new();
    let mut added = 0;
    loop {
        let next = HUBS.lock().iter().find(|(b, h)| *b == bus && !done.contains(&h.serial)).map(|x| x.1);
        let Some(h) = next else { break };
        done.push(h.serial);
        for p in 1..=h.nports {
            if !HUBS.lock().iter().any(|(b, x)| *b == bus && x.serial == h.serial) { break; }
            // A device on this root port is being reset: the reset talks to the hub too. Next time.
            let Some(_port) = devreset::ScanPort::enter(bus, h.root_port) else { break };
            let Some((st, ch)) = xhci::hub_port_status(hc, &h, p) else { break };
            let changed = ch & xhci::HUB_PC_CONNECTION != 0;
            if changed { xhci::hub_clear_port_feature(hc, &h, p, xhci::HUB_FEAT_C_CONNECTION); }
            let ccs = st & xhci::HUB_PS_CONNECTION != 0;
            if scan_one(bus, hc, h.root_port, h.child_route(p), ccs, changed, ev,
                        || xhci::enumerate_hub_port(hc, &h, p)) {
                added += 1;
            }
        }
    }
    added
}

/// A device that is to leave the system although it stays plugged in ([`request_remove`]).
#[derive(Clone, Copy, PartialEq, Eq)]
struct Removal { bus: u8, port: u8, route: u32, address: u8, detached: bool }
static REMOVALS: Mutex<[Option<Removal>; 8]> = Mutex::new([None; 8]);

/// Linux's `remove` attribute of a USB device: detach the device at (bus, root port, route) and everything behind it. The
/// next [`hotplug_scan`] does it; the port is left alone until its connection changes. False: too many requests are
/// waiting, try again. Success with a device that is not there any more: nothing to do.
pub fn request_remove(bus: u8, port: u8, route: u32, address: u8) -> bool {
    let mut r = REMOVALS.lock();
    if r.iter().flatten().any(|x| (x.bus, x.port, x.route, x.address) == (bus, port, route, address)) { return true; }
    let Some(free) = r.iter_mut().find(|x| x.is_none()) else { return false };
    *free = Some(Removal { bus, port, route, address, detached: false });
    true
}

/// True while a requested removal is not finished: the class drivers have let go of the device when it is.
pub fn remove_pending(bus: u8, port: u8, route: u32, address: u8) -> bool {
    REMOVALS.lock().iter().flatten().any(|x| (x.bus, x.port, x.route, x.address) == (bus, port, route, address))
}

/// Carry out the requested removals.
fn scan_removals(ctrls: &[Controller], ev: &mut Vec<HotEvent>) {
    let todo = *REMOVALS.lock();
    for r in todo.into_iter().flatten().filter(|r| !r.detached) {
        let Some(_port) = devreset::ScanPort::enter(r.bus, r.port) else { continue };
        let there = DEVICES.lock().iter().any(|d| (d.bus, d.port, d.route, d.address) == (r.bus, r.port, r.route, r.address));
        if let (true, Some(hc)) = (there, ctrls.get((r.bus as usize).wrapping_sub(1))) {
            usb_log!("[USB] bus {} {}: removed on request\n", r.bus, loc_name(r.port, r.route));
            detach(r.bus, hc, r.port, r.route, ev);
            HOT_FAILED.lock().push((r.bus, r.port, r.route));
        }
        for x in REMOVALS.lock().iter_mut().flatten().filter(|x| **x == r) { x.detached = true; }
    }
}

/// Compare every root port and hub port with the device list (lanes
/// usbunplug, usbhot2): a port whose connection dropped, or whose
/// connect-change latch (PORTSC.CSC, hub C_PORT_CONNECTION) shows a
/// disconnect + re-connect since the last scan, loses its device and
/// everything behind it; a newly connected port is enumerated.
/// Sleeps (port reset, enumeration): task context only.
pub fn hotplug_scan() -> Vec<HotEvent> {
    // The caller has worked through the events of the last scan: the removals in it are finished.
    for x in REMOVALS.lock().iter_mut().filter(|x| x.is_some_and(|r| r.detached)) { *x = None; }
    if PM_ACTIVE.load(core::sync::atomic::Ordering::Acquire) { return Vec::new(); }
    // Functions whose modules have been loaded since the last scan.
    for (bus, f) in class::settle() { builtin_audio(bus, f); }
    let ctrls: Vec<Controller> = CONTROLLERS.lock().clone();
    let mut ev = Vec::new();
    scan_removals(&ctrls, &mut ev);
    for (i, hc) in ctrls.iter().enumerate() {
        let bus = (i + 1) as u8;
        if !TBXHCI_GUARD_OFF.load(core::sync::atomic::Ordering::Relaxed) {
            // Reads all-ones, or the driver halted it after a fatal error:
            // nothing on it answers any more, so its devices leave.
            let dead = xhci::controller_dead(hc);
            if dead || xhci::controller_gone(hc) {
                let mut g = GONE.lock();
                if !g.contains(&bus) {
                    g.push(bus);
                    drop(g);
                    usb_log!("[USB] bus {} controller {}; devices detached, scan paused\n", bus,
                             if dead { "failed" } else { "gone (reads all-ones)" });
                    let (ports, _) = xhci::root_hub_shape(hc);
                    for port in 1..=ports { detach(bus, hc, port, 0, &mut ev); }
                }
                continue;
            }
            let mut g = GONE.lock();
            if g.contains(&bus) {
                g.retain(|&b| b != bus);
                usb_log!("[USB] bus {} controller back (not re-probed)\n", bus);
            }
        }
        for port in 1..=xhci::root_ports(hc) {
            // What a reset in progress does to the port is no unplug. A real one shows in the next scan.
            let Some(_port) = devreset::ScanPort::enter(bus, port) else { continue };
            let changed = xhci::root_port_take_csc(hc, port);
            let ccs = xhci::root_port_connected(hc, port);
            scan_one(bus, hc, port, 0, ccs, changed, &mut ev, || xhci::enumerate_hotplug(hc, port));
        }
        scan_hubs(bus, hc, &mut ev);
    }
    ev
}

/// Free the slot of a device reported by [`HotEvent::Gone`].
pub fn release_slot(bus: u8, slot: u8) {
    let hc = CONTROLLERS.lock().get(bus as usize - 1).cloned();
    if let Some(hc) = hc {
        if xhci::release_slot(&hc, slot) {
            usb_log!("[USB] bus {} slot {}: released\n", bus, slot);
        }
    }
}

/// Controllers brought up by [`probe_xhci`], with or without devices.
pub fn controller_count() -> usize {
    CONTROLLERS.lock().len()
}

/// Root-hub shape of controller `index` (0-based): (ports, has USB 3 ports).
pub fn controller_ports(index: usize) -> Option<(u8, bool)> {
    let hc = CONTROLLERS.lock().get(index).cloned()?;
    Some(xhci::root_hub_shape(&hc))
}

pub fn device_count() -> usize { DEVICES.lock().len() }

pub fn devices() -> Vec<UsbDeviceInfo> {
    DEVICES.lock().clone()
}

/// Number of bulk-only mass-storage transports not yet taken.
pub fn mass_storage_count() -> usize {
    MASS_STORAGE.lock().len()
}

/// Take the transports of every enumerated bulk-only mass-storage
/// interface. Each transport owns its endpoints, so they are handed out
/// once: a second call returns only interfaces enumerated since.
pub fn mass_storage_devices() -> Vec<XhciBulk> {
    core::mem::take(&mut *MASS_STORAGE.lock())
}

// ── System sleep (lane s3xhci) ─────────────────────────────────────────────

/// Set from S3 suspend until the controllers are back: the hot-plug scan stays out.
static PM_ACTIVE: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);
/// `pm.s3_xhci`: 0 auto (restore, else reinit), 1 restore only, 2 reinit only.
pub static PM_XHCI_MODE: core::sync::atomic::AtomicU8 = core::sync::atomic::AtomicU8::new(0);

/// Halt every xHCI controller and save its state (S3).
pub fn pm_suspend_all() -> Result<String, String> {
    PM_ACTIVE.store(true, core::sync::atomic::Ordering::Release);
    let ctrls: Vec<Controller> = CONTROLLERS.lock().clone();
    let mut out = String::new();
    for hc in ctrls.iter() {
        match xhci::pm::suspend(hc) {
            Ok(s) => { out.push_str(&s); out.push_str("; "); }
            Err(e) => { PM_ACTIVE.store(false, core::sync::atomic::Ordering::Release); return Err(e); }
        }
    }
    Ok(out)
}

/// Restore or re-initialise every xHCI controller after S3 and re-address
/// the persisted devices in place.
pub fn pm_resume_all() -> Result<String, String> {
    let ctrls: Vec<Controller> = CONTROLLERS.lock().clone();
    let mode = PM_XHCI_MODE.load(core::sync::atomic::Ordering::Relaxed);
    let mut out = String::new();
    let mut err = None;
    for hc in ctrls.iter() {
        match xhci::pm::resume(hc, mode) {
            Ok(s) => { out.push_str(&s); out.push_str("; "); }
            Err(e) => { err = Some(e); }
        }
    }
    PM_ACTIVE.store(false, core::sync::atomic::Ordering::Release);
    match err { Some(e) => Err(e), None => Ok(out) }
}

/// USB device address of the device on (`bus`, `slot`) (usbfs node numbering), if it is enumerated.
pub fn device_address(bus: u8, slot: u8) -> Option<u8> {
    DEVICES.lock().iter().find(|d| d.bus == bus && d.slot == slot).map(|d| d.address)
}
