//! The device tree of disks and USB devices below `/sys/devices`, as udev, udisks and lsblk expect it: the place of a device
//! says what it is connected to.
//!
//! ```text
//! devices/platform/usb<bus>/                           a USB controller's root hub
//! devices/platform/usb<bus>/<port>/                    a USB device
//! devices/platform/usb<bus>/<port>/<port>:1.<n>/       its mass-storage interface
//! .../<port>:1.<n>/block/sda/sda1                      the disk on it and a partition
//! devices/platform/mmc0/mmc0:<rca>/block/mmcblk0       the SD card (`mmc.rs`)
//! devices/platform/disks/block/<name>                  every other disk
//! devices/platform/<driver>.<slot>/                    a network card (`net.rs`)
//! devices/virtual/block/loop<n>                        loop devices
//! ```
//!
//! `class/block/<name>`, `dev/block/<maj>:<min>` and `bus/usb/devices/<port>` are links to these directories. A uevent carries
//! the same path as DEVPATH, and writing an action (`add`, `change`, ...) into a `uevent` file sends the event again
//! (`udevadm trigger`).
use alloc::format;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;

use fscore::synth::{uevent_action, DirProvider, Show, Spec, Store, Synth};
use fscore::{Cx, EINVAL};
use vfs_server::block;

use crate::{legacy, mmc, net, tree::provide, usb};

/// Refreshed when a disk or a USB device comes or goes.
pub const ROOTS: [&str; 2] = ["devices/platform", "devices/virtual/block"];

fn s(b: &[u8]) -> Option<&str> { core::str::from_utf8(b).ok() }

/// Target of a link in the directory `depth` levels below /sys to `to` (relative to /sys).
pub(crate) fn up(depth: usize, to: &str) -> Spec {
    let mut t = String::new();
    for _ in 0..depth { t.push_str("../"); }
    t.push_str(to);
    Spec::link(t.as_bytes())
}

type Lines = Arc<dyn Fn() -> Option<Vec<(&'static str, String)>> + Send + Sync>;

/// The `uevent` file of the device at `devpath` (from /sys, no leading slash).
pub(crate) fn uevent(subsystem: &'static str, devpath: String, lines: Lines) -> Spec {
    let l = lines.clone();
    let show: Show = Arc::new(move |o: &mut Vec<u8>| {
        for (k, v) in l().unwrap_or_default() { o.extend_from_slice(format!("{k}={v}\n").as_bytes()); }
    });
    let store: Store = Arc::new(move |d: &[u8], _cx: &Cx| {
        let (action, uuid) = uevent_action(d).ok_or(EINVAL)?;
        let Some(mut p) = lines() else { return Err(fscore::ENODEV) };
        p.insert(0, ("SUBSYSTEM", subsystem.into()));
        p.push(("SYNTH_UUID", uuid.into()));
        ipc::uevent::emit(action, &format!("/{devpath}"), &p);
        Ok(d.len())
    });
    Spec::attr_rw(show, store)
}

// ── Disks ────────────────────────────────────────────────────────────────────

/// Directory of disk or partition `name`; `path` is its place from /sys. The attributes are those of the block registry
/// ([`legacy`], which knows the device as `/sys/class/block/<name>`).
struct Node { name: String, path: String }

impl Node {
    fn spec(name: &str, path: String) -> Spec { Spec::dir_with(Arc::new(Node { name: name.into(), path })) }
    fn child(&self, name: &str) -> Option<String> {
        let p = block::sys_devpath(name.as_bytes())?;
        (p.strip_prefix(self.path.as_str())?.strip_prefix('/')? == name).then_some(p)
    }
}

impl DirProvider for Node {
    fn lookup(&self, name: &[u8]) -> Option<Spec> {
        let n = s(name)?;
        match n {
            "subsystem" => return Some(up(self.path.split('/').count(), "class/block")),
            "uevent" => {
                let me = self.name.clone();
                return Some(uevent("block", self.path.clone(), Arc::new(move || block::uevent_props(me.as_bytes()))));
            }
            "diskseq" => {
                let seq = block::diskseq(self.name.as_bytes()).filter(|_| self.path.ends_with(&format!("/block/{}", self.name)))?;
                return Some(Spec::text(&format!("{seq}\n")));
            }
            _ => {}
        }
        if let Some(p) = self.child(n) { return Some(Node::spec(n, p)); }
        legacy::node(&format!("/sys/class/block/{}/{n}", self.name))
    }
    fn entry(&self, idx: usize) -> Option<(Vec<u8>, Spec)> {
        const OWN: [&str; 3] = ["uevent", "subsystem", "diskseq"];
        let own = OWN.iter().map(|n| n.as_bytes().to_vec());
        let dir = format!("/sys/class/block/{}", self.name);
        let rest = (0..).map_while(|i| legacy::raw_entry(dir.as_bytes(), i));
        own.chain(rest).filter_map(|n| self.lookup(&n).map(|sp| (n, sp))).nth(idx)
    }
    fn token(&self, name: &[u8]) -> u64 {
        match s(name) { Some(n) => legacy::block_token(&if self.child(n).is_some() { n.into() } else { format!("{}/{n}", self.name) }), None => 0 }
    }
}

/// `<dir>/block`: the whole disks connected at `dir` (from /sys).
pub(crate) struct Disks { pub dir: String }

impl DirProvider for Disks {
    fn lookup(&self, name: &[u8]) -> Option<Spec> {
        let n = s(name)?;
        let p = block::sys_devpath(name)?;
        (p.strip_prefix(self.dir.as_str())?.strip_prefix("/block/")? == n).then(|| Node::spec(n, p.clone()))
    }
    fn entry(&self, idx: usize) -> Option<(Vec<u8>, Spec)> {
        (0..).map_while(|i| legacy::raw_entry(b"/sys/class/block", i)).filter_map(|n| self.lookup(&n).map(|sp| (n, sp))).nth(idx)
    }
    fn token(&self, name: &[u8]) -> u64 { s(name).map_or(0, legacy::block_token) }
}

/// `class/block`: a link per disk and partition.
struct Class;

impl DirProvider for Class {
    fn lookup(&self, name: &[u8]) -> Option<Spec> { Some(up(2, &block::sys_devpath(name)?)) }
    fn entry(&self, idx: usize) -> Option<(Vec<u8>, Spec)> {
        (0..).map_while(|i| legacy::raw_entry(b"/sys/class/block", i)).filter_map(|n| self.lookup(&n).map(|sp| (n, sp))).nth(idx)
    }
    fn token(&self, name: &[u8]) -> u64 { s(name).map_or(0, legacy::block_token) }
}

// ── USB ──────────────────────────────────────────────────────────────────────

/// Place of USB device `d` from /sys (`drivers/usb` sends its uevents with the same path).
pub fn usb_path(d: &usb::Dev) -> String {
    if d.is_root() { format!("devices/platform/usb{}", d.bus) } else { format!("devices/platform/usb{}/{}", d.bus, usb::name(d)) }
}

/// `devices/platform`: one directory per USB controller, then those of the network cards ([`net::Platform`]). A directory has one
/// provider, so this one asks for both.
struct Platform;

impl Platform {
    fn bus(name: &[u8]) -> Option<Spec> {
        let bus: u8 = s(name)?.strip_prefix("usb")?.parse().ok()?;
        (format!("usb{bus}").as_bytes() == name && usb::devices().iter().any(|d| d.bus == bus)).then(|| Spec::dir_with(Arc::new(Bus(bus))))
    }
}

impl DirProvider for Platform {
    fn lookup(&self, name: &[u8]) -> Option<Spec> {
        Platform::bus(name).or_else(|| mmc::host().filter(|h| h.0.as_bytes() == name).map(|h| h.1)).or_else(|| net::Platform::Devices.lookup(name))
    }
    fn entry(&self, idx: usize) -> Option<(Vec<u8>, Spec)> {
        let mut b: Vec<u8> = usb::devices().iter().map(|d| d.bus).collect();
        b.sort_unstable();
        b.dedup();
        match b.get(idx) {
            Some(&n) => Some((format!("usb{n}").into_bytes(), Spec::dir_with(Arc::new(Bus(n))))),
            None => match (mmc::host(), idx - b.len()) {
                (Some((n, sp)), 0) => Some((n.as_bytes().to_vec(), sp)),
                (h, i) => net::Platform::Devices.entry(i - h.is_some() as usize),
            },
        }
    }
}

struct Bus(u8);

impl DirProvider for Bus {
    fn lookup(&self, name: &[u8]) -> Option<Spec> {
        let all = usb::devices();
        if let Some(d) = all.iter().find(|d| d.bus == self.0 && !d.is_root() && usb::name(d).as_bytes() == name) { return Some(Spec::dir_with(Arc::new(UsbDev(d.clone())))); }
        let hub = all.into_iter().find(|d| d.bus == self.0 && d.is_root())?;
        UsbDev(hub).lookup(name)
    }
    fn entry(&self, idx: usize) -> Option<(Vec<u8>, Spec)> {
        let (hub, devs): (Vec<_>, Vec<_>) = usb::devices().into_iter().filter(|d| d.bus == self.0).partition(|d| d.is_root());
        // The files of the root hub, then the devices.
        let own = hub.into_iter().next().map(|h| UsbDev(h).items()).unwrap_or_default();
        let n = own.len();
        if idx < n { return own.into_iter().nth(idx).map(|(n, sp)| (n.into_bytes(), sp)); }
        let d = devs.into_iter().nth(idx - n)?;
        Some((usb::name(&d).into_bytes(), Spec::dir_with(Arc::new(UsbDev(d)))))
    }
    /// Another device at the same port is another directory.
    fn token(&self, name: &[u8]) -> u64 {
        usb::devices().iter().find(|d| d.bus == self.0 && usb::name(d).as_bytes() == name)
            .filter(|d| !d.is_root()).map_or(0, |d| 1 << 40 | (d.address as u64) << 32 | (d.vendor as u64) << 16 | d.product as u64)
    }
}

/// Directory of one USB device (a snapshot taken when it is looked up).
struct UsbDev(usb::Dev);

impl UsbDev {
    fn items(&self) -> Vec<(String, Spec)> {
        let d = &self.0;
        let mut v: Vec<(String, Spec)> = usb::attrs(d).into_iter().map(|(n, t)| (n.into(), Spec::text(&t))).collect();
        let props = usb::props(d);
        v.push(("uevent".into(), uevent("usb", usb_path(d), Arc::new(move || Some(props.clone())))));
        v.push(("subsystem".into(), up(if d.is_root() { 3 } else { 4 }, "bus/usb")));
        if d.is_root() { v.push(("descriptors".into(), Spec::bin(&usb::hub_descriptors(d), 0o444))); return v; }
        if !d.descriptors.is_empty() { v.push(("descriptors".into(), Spec::bin(&d.descriptors, 0o444))); }
        v.push(("remove".into(), usb::remove_attr(d)));
        if let Some(i) = d.storage {
            let name = format!("{}:1.{i}", usb::name(d));
            let path = format!("{}/{name}", usb_path(d));
            let id = format!("{:x}/{:x}/0", d.vendor, d.product);
            v.push((name, Spec::dir_with(Arc::new(StorageIf { path, id, n: i }))));
        }
        v
    }
}

impl DirProvider for UsbDev {
    fn lookup(&self, name: &[u8]) -> Option<Spec> { self.items().into_iter().find(|i| i.0.as_bytes() == name).map(|i| i.1) }
    fn entry(&self, idx: usize) -> Option<(Vec<u8>, Spec)> { self.items().into_iter().nth(idx).map(|(n, sp)| (n.into_bytes(), sp)) }
}

/// A mass-storage interface (SCSI commands, bulk-only transport: the only kind the storage driver takes).
struct StorageIf { path: String, id: String, n: u8 }

impl StorageIf {
    fn items(&self) -> [(&'static str, Spec); 8] {
        let id = self.id.clone();
        let lines: Lines = Arc::new(move || Some(alloc::vec![
            ("DEVTYPE", "usb_interface".into()), ("DRIVER", "usb-storage".into()), ("PRODUCT", id.clone()), ("INTERFACE", "8/6/80".into()),
        ]));
        [
            ("bInterfaceNumber", Spec::text(&format!("{:02x}\n", self.n))),
            ("bAlternateSetting", Spec::text(" 0\n")),
            ("bInterfaceClass", Spec::text("08\n")),
            ("bInterfaceSubClass", Spec::text("06\n")),
            ("bInterfaceProtocol", Spec::text("50\n")),
            ("uevent", uevent("usb", self.path.clone(), lines)),
            ("subsystem", up(5, "bus/usb")),
            ("block", Spec::dir_with(Arc::new(Disks { dir: self.path.clone() }))),
        ]
    }
}

impl DirProvider for StorageIf {
    fn lookup(&self, name: &[u8]) -> Option<Spec> { self.items().into_iter().find(|i| i.0.as_bytes() == name).map(|i| i.1) }
    fn entry(&self, idx: usize) -> Option<(Vec<u8>, Spec)> { self.items().into_iter().nth(idx).map(|(n, sp)| (n.as_bytes().to_vec(), sp)) }
}

pub fn build(t: &Arc<Synth>) {
    provide(t, "class/block", Arc::new(Class));
    for dir in ["devices/platform/disks", "devices/virtual"] {
        let _ = t.add_path(dir, Spec::dir(0o755));
        provide(t, &format!("{dir}/block"), Arc::new(Disks { dir: dir.into() }));
    }
    provide(t, "devices/platform", Arc::new(Platform));
}
