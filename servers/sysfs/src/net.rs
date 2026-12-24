//! `/sys/class/net` and the device directories behind it, for the network namespace of the reader.
//!
//! As on Linux an entry of `class/net` is a symbolic link: to `devices/virtual/net/<name>` for `lo`, tun/tap, veth and
//! bridge, and to `<device>/net/<name>` for a NIC. The tree doesn't know where on its bus a NIC sits, so its device is
//! `devices/platform/<driver>.<slot>`, with `driver` and `subsystem` links and an entry in `bus/platform`.
//!
//! Which names exist depends on the caller, so nothing is remembered between lookups (`per_caller`), and every node is
//! kept under the token of its namespace, the interface index and its generation ([`Id`]): `eth0` of two namespaces are
//! two directories, and one that is open stays itself whoever reads it. Every read asks the net server.
use alloc::borrow::ToOwned;
use alloc::format;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;

use fscore::errno::{Errno, EINVAL, ENODEV};
use fscore::synth::{DirProvider, Kind as Node, ShowTok, Spec, Synth};
use crate::tree::provide;
use vfs_server::sysnet::{links, Kind, Link};

const PLATFORM: &str = "devices/platform";

fn caller_netns() -> u16 { sched::ns::netns_of(sched::current_pid()) }

/// Names one link for as long as it exists.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Id { net: u64, index: u32, gen: u32 }

impl Id {
    fn of(net: u64, l: &Link) -> Id { Id { net, index: l.index, gen: l.gen } }
    fn is(&self, l: &Link) -> bool { self.index == l.index && self.gen == l.gen }
    /// Every link of the namespace; empty once that has ended.
    fn all(&self) -> Vec<Link> { sched::ns::by_token(2, self.net).map_or(Vec::new(), |ns| links(ns.id())) }
    fn get(&self) -> Option<Link> { self.all().into_iter().find(|l| self.is(l)) }
    fn key(&self) -> Vec<u8> {
        let mut k = self.net.to_le_bytes().to_vec();
        k.extend_from_slice(&self.index.to_le_bytes());
        k.extend_from_slice(&self.gen.to_le_bytes());
        k
    }
    fn parse(k: &[u8]) -> Option<Id> {
        if k.len() != 16 { return None; }
        Some(Id { net: u64::from_le_bytes(k[..8].try_into().ok()?), index: u32::from_le_bytes(k[8..12].try_into().ok()?),
                  gen: u32::from_le_bytes(k[12..].try_into().ok()?) })
    }
}

fn device_name(id: u8, driver: &str) -> String { format!("{driver}.{id}") }

/// A directory with one entry per link of the caller's namespace.
#[derive(Clone, Copy)]
enum Names {
    /// `class/net`: links to the directories.
    Class,
    /// `devices/virtual/net`.
    Virtual,
    /// `<device>/net` of the NIC in this slot.
    Nic(u8),
}

impl Names {
    fn spec(&self, net: u64, l: &Link) -> Option<Spec> {
        Some(match (self, l.kind) {
            (Names::Class, Kind::Nic { id, driver, .. }) => Spec::link(format!("../../{PLATFORM}/{}/net/{}", device_name(id, driver), l.name).as_bytes()),
            (Names::Class, _) => Spec::link(format!("../../devices/virtual/net/{}", l.name).as_bytes()),
            (Names::Nic(n), Kind::Nic { id, .. }) if *n == id => Spec::dir_with(Arc::new(LinkDir { id: Id::of(net, l), sub: Sub::Top })),
            (Names::Virtual, Kind::Nic { .. }) | (Names::Nic(_), _) => return None,
            (Names::Virtual, _) => Spec::dir_with(Arc::new(LinkDir { id: Id::of(net, l), sub: Sub::Top })),
        }.per_caller())
    }
}

impl DirProvider for Names {
    fn per_caller(&self) -> bool { true }
    fn lookup(&self, name: &[u8]) -> Option<Spec> {
        let ns = caller_netns();
        self.spec(sched::ns::token(ns), links(ns).iter().find(|l| l.name.as_bytes() == name)?)
    }
    fn key(&self, name: &[u8]) -> Option<Vec<u8>> {
        let ns = caller_netns();
        // No such link any more: a key that names none.
        Some(links(ns).iter().find(|l| l.name.as_bytes() == name).map_or(Vec::new(), |l| Id::of(sched::ns::token(ns), l).key()))
    }
    fn lookup_key(&self, key: &[u8]) -> Option<Spec> {
        let id = Id::parse(key)?;
        self.spec(id.net, &id.get()?)
    }
    fn entry(&self, idx: usize) -> Option<(Vec<u8>, Spec)> {
        let mut v = Vec::new();
        self.entries_from(idx as u64, 1, &mut v);
        v.pop().map(|e| (e.1, e.2))
    }
    fn entries_from(&self, cursor: u64, max: usize, out: &mut Vec<(u64, Vec<u8>, Spec)>) {
        let ns = caller_netns();
        let net = sched::ns::token(ns);
        // The cursor is the interface index, so a link that goes away in between moves no other.
        for l in links(ns).iter().filter(|l| l.index as u64 > cursor) {
            if out.len() >= max { break; }
            if let Some(s) = self.spec(net, l) { out.push((l.index as u64, l.name.as_bytes().to_vec(), s)); }
        }
    }
}

/// The directories of a link.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Sub { Top, Statistics, Bridge, Brif, Brport }

struct LinkDir { id: Id, sub: Sub }

/// Value of an attribute; an error is what read(2) answers.
type Val = Result<String, Errno>;

const TOP: &[&str] = &["addr_assign_type", "addr_len", "address", "broadcast", "carrier", "carrier_changes", "carrier_down_count", "carrier_up_count", "dev_id", "dev_port", "dormant", "duplex", "flags", "ifindex", "iflink",
    "link_mode", "mtu", "name_assign_type", "operstate", "speed", "tx_queue_len", "type", "uevent"];
const STATS: &[&str] = &["collisions", "multicast", "rx_bytes", "rx_compressed", "rx_crc_errors", "rx_dropped", "rx_errors", "rx_fifo_errors",
    "rx_frame_errors", "rx_length_errors", "rx_missed_errors", "rx_nohandler", "rx_over_errors", "rx_packets", "tx_aborted_errors", "tx_bytes",
    "tx_carrier_errors", "tx_compressed", "tx_dropped", "tx_errors", "tx_fifo_errors", "tx_heartbeat_errors", "tx_packets", "tx_window_errors"];
const BRIDGE: &[&str] = &["ageing_time", "bridge_id", "forward_delay", "hello_time", "max_age", "priority", "root_id", "root_path_cost", "root_port",
    "stp_state", "topology_change", "vlan_filtering"];
const BRPORT: &[&str] = &["designated_port", "path_cost", "port_id", "port_no", "priority", "state"];

fn mac_text(m: &[u8]) -> String {
    let mut s = String::with_capacity(18);
    for (i, b) in m.iter().enumerate() { if i > 0 { s.push(':'); } s.push_str(&format!("{b:02x}")); }
    s
}

fn top_value(l: &Link, name: &str) -> Val {
    let (lo, tun) = (l.kind == Kind::Lo, l.kind == Kind::Tun);
    let wifi = matches!(l.kind, Kind::Nic { wifi: true, .. });
    // Linux asks the driver for speed and duplex only while the interface is up; lo and Wi-Fi don't have them.
    let media = if lo || wifi || !l.up { Err(EINVAL) } else { Ok(()) };
    // A NIC without a link has neither.
    let no_link = matches!(l.kind, Kind::Nic { .. }) && !l.running;
    Ok(match name {
        "addr_assign_type" => format!("{}", l.addr_type),
        "addr_len" => if tun { "0".into() } else { "6".into() },
        "address" => if tun { String::new() } else { mac_text(&l.mac) },
        "broadcast" => if tun { String::new() } else { mac_text(&[if lo { 0 } else { 0xff }; 6]) },
        "carrier" => { if !l.up { return Err(EINVAL); } if l.running { "1".into() } else { "0".into() } }
        "carrier_changes" => format!("{}", l.carrier_changes[0].wrapping_add(l.carrier_changes[1])),
        "carrier_up_count" => format!("{}", l.carrier_changes[0]),
        "carrier_down_count" => format!("{}", l.carrier_changes[1]),
        "dev_id" => "0x0".into(),
        "dev_port" | "link_mode" => "0".into(),
        "dormant" => { if !l.up { return Err(EINVAL); } "0".into() }
        "duplex" => { media?; if no_link || matches!(l.kind, Kind::Bridge | Kind::Dummy | Kind::Vxlan) { "unknown".into() } else if l.full_duplex { "full".into() } else { "half".into() } }
        "flags" => format!("{:#x}", l.up as u32 | match l.kind {
            Kind::Lo => 0x8,          // LOOPBACK
            Kind::Tun => 0x1090,      // POINTOPOINT NOARP MULTICAST
            Kind::Dummy => 0x82,      // BROADCAST NOARP
            _ => 0x1002,              // BROADCAST MULTICAST
        } | if l.master != 0 { 0x300 } else { 0 }), // PROMISC ALLMULTI: a bridge port
        "ifindex" => format!("{}", l.index),
        "iflink" => format!("{}", if l.peer != 0 { l.peer } else { l.index }),
        "mtu" => format!("{}", l.mtu),
        "name_assign_type" => { if l.name_type == 0 { return Err(EINVAL); } format!("{}", l.name_type) }
        "operstate" => ["unknown", "notpresent", "down", "lowerlayerdown", "testing", "dormant", "up"].get(l.oper as usize).copied().unwrap_or("unknown").into(),
        "speed" => { media?; if no_link || l.speed == 0 { "-1".into() } else { format!("{}", l.speed) } }
        "tx_queue_len" => "1000".into(),
        "type" => (if lo { "772" } else if tun { "65534" } else { "1" }).into(),
        "uevent" => {
            let ty = if wifi { "DEVTYPE=wlan\n" } else if l.bridge.is_some() { "DEVTYPE=bridge\n" } else if l.kind == Kind::Vlan { "DEVTYPE=vlan\n" } else if l.kind == Kind::Macvlan { "DEVTYPE=macvlan\n" } else if l.kind == Kind::Vxlan { "DEVTYPE=vxlan\n" } else { "" };
            format!("{ty}INTERFACE={}\nIFINDEX={}", l.name, l.index)
        }
        _ => return Err(ENODEV),
    })
}

fn stat_value(l: &Link, name: &str) -> Val {
    Ok(format!("{}", match name {
        "rx_bytes" => l.rx[0], "rx_packets" => l.rx[1], "rx_dropped" => l.rx[2],
        "tx_bytes" => l.tx[0], "tx_packets" => l.tx[1], "tx_dropped" => l.tx[2],
        _ => 0,
    }))
}

/// STP doesn't run, so every bridge is its own root and every port that is up forwards.
fn bridge_value(l: &Link, name: &str) -> Val {
    let b = l.bridge.ok_or(ENODEV)?;
    Ok(match name {
        "ageing_time" => format!("{}", b.ageing),
        "forward_delay" => format!("{}", b.fwd_delay),
        "stp_state" => format!("{}", b.stp),
        "vlan_filtering" => format!("{}", b.vlan),
        "bridge_id" | "root_id" => { let mut s: String = "8000.".into(); for x in l.mac { s.push_str(&format!("{x:02x}")); } s }
        "hello_time" => "200".into(),
        "max_age" => "2000".into(),
        "priority" => "32768".into(),
        _ => "0".into(),
    })
}

fn port_value(l: &Link, name: &str) -> Val {
    if l.master == 0 { return Err(ENODEV); }
    Ok(match name {
        "path_cost" => "2".into(),
        "port_no" => format!("{:#x}", l.port_no),
        "port_id" => format!("{:#x}", 0x8000 | l.port_no as u32),
        "designated_port" => format!("{}", 0x8000 | l.port_no as u32),
        "priority" => "32".into(),
        _ => (if l.running { "3" } else { "0" }).into(), // forwarding, disabled
    })
}

/// The way from a link's directory up to `/sys`.
fn to_root(l: &Link) -> &'static str { if matches!(l.kind, Kind::Nic { .. }) { "../../../../.." } else { "../../../.." } }

impl LinkDir {
    fn attrs(&self) -> &'static [&'static str] {
        match self.sub { Sub::Top => TOP, Sub::Statistics => STATS, Sub::Bridge => BRIDGE, Sub::Brif => &[], Sub::Brport => BRPORT }
    }

    fn attr(&self, name: &'static str) -> Spec {
        let (id, sub) = (self.id, self.sub);
        let show: ShowTok = Arc::new(move |out: &mut Vec<u8>, _, _| {
            let l = id.get().ok_or(ENODEV)?;
            let v = match sub {
                Sub::Top => top_value(&l, name),
                Sub::Statistics => stat_value(&l, name),
                Sub::Bridge => bridge_value(&l, name),
                Sub::Brport => port_value(&l, name),
                Sub::Brif => Err(ENODEV),
            }?;
            out.extend_from_slice(v.as_bytes());
            out.push(b'\n');
            Ok(())
        });
        let mut s = Spec::attr_tok(show).per_caller();
        if let Node::AttrTok { size, .. } = &mut s.kind { *size = 4096; }
        s
    }

    /// Directories and links of this one, beside its attributes.
    fn others(&self) -> Vec<(String, Spec)> {
        let all = self.id.all();
        let Some(l) = all.iter().find(|l| self.id.is(l)) else { return Vec::new() };
        let dir = |sub| Spec::dir_with(Arc::new(LinkDir { id: self.id, sub }));
        let link = |t: String| Spec::link(t.as_bytes());
        let master = all.iter().find(|m| l.master != 0 && m.index == l.master);
        let ports = all.iter().filter(|p| p.master == l.index);
        let mut v: Vec<(String, Spec)> = Vec::new();
        match self.sub {
            Sub::Top => {
                v.push(("statistics".into(), dir(Sub::Statistics)));
                v.push(("subsystem".into(), link(format!("{}/class/net", to_root(l)))));
                if let Kind::Nic { id, wifi, driver } = l.kind {
                    v.push(("device".into(), link(format!("../../../{}", device_name(id, driver)))));
                    // Programs tell a Wi-Fi interface by this directory.
                    if wifi { v.push(("wireless".into(), Spec::dir(0o755))); }
                }
                if l.bridge.is_some() {
                    v.push(("bridge".into(), dir(Sub::Bridge)));
                    v.push(("brif".into(), dir(Sub::Brif)));
                    for p in ports { v.push((format!("lower_{}", p.name), link(format!("../{}", p.name)))); }
                }
                if let Some(m) = master {
                    v.push(("brport".into(), dir(Sub::Brport)));
                    v.push(("master".into(), link(format!("../{}", m.name))));
                    v.push((format!("upper_{}", m.name), link(format!("../{}", m.name))));
                }
            }
            Sub::Brif => for p in ports { v.push((p.name.to_owned(), link(format!("../../{}/brport", p.name)))); },
            Sub::Brport => if let Some(m) = master { v.push(("bridge".into(), link(format!("../../{}", m.name)))); },
            Sub::Statistics | Sub::Bridge => {}
        }
        for e in &mut v { e.1.per_caller = true; }
        v
    }
}

impl DirProvider for LinkDir {
    // Renames, ports and the link itself come and go without a notice.
    fn per_caller(&self) -> bool { true }
    fn lookup(&self, name: &[u8]) -> Option<Spec> {
        if let Some(a) = self.attrs().iter().find(|a| a.as_bytes() == name) {
            self.id.get()?;
            return Some(self.attr(a));
        }
        self.others().into_iter().find(|e| e.0.as_bytes() == name).map(|e| e.1)
    }
    fn entry(&self, idx: usize) -> Option<(Vec<u8>, Spec)> {
        let mut v = Vec::new();
        self.entries_from(idx as u64, 1, &mut v);
        v.pop().map(|e| (e.1, e.2))
    }
    fn entries_from(&self, cursor: u64, max: usize, out: &mut Vec<(u64, Vec<u8>, Spec)>) {
        let others = self.others();
        if others.is_empty() && self.id.get().is_none() { return; }
        let attrs = self.attrs().iter().map(|a| (a.as_bytes().to_vec(), self.attr(a)));
        let rest = others.into_iter().map(|(n, s)| (n.into_bytes(), s));
        for (i, (n, s)) in attrs.chain(rest).enumerate().skip(cursor as usize) {
            if out.len() >= max { break; }
            out.push((i as u64 + 1, n, s));
        }
    }
}

/// The NICs: slot and driver. They belong to the initial namespace, but their devices are seen from everywhere, as on Linux.
fn nics() -> Vec<(u8, &'static str)> {
    links(0).iter().filter_map(|l| match l.kind { Kind::Nic { id, driver, .. } => Some((id, driver)), _ => None }).collect()
}

#[derive(Clone, Copy)]
pub(crate) enum Platform {
    /// `devices/platform`
    Devices,
    /// `bus/platform/devices`
    BusDevices,
    /// `bus/platform/drivers`
    BusDrivers,
}

/// `devices/platform/<driver>.<slot>`.
struct Device { id: u8, driver: &'static str }
impl DirProvider for Device {
    fn lookup(&self, name: &[u8]) -> Option<Spec> { (0..4).filter_map(|i| self.entry(i)).find(|e| e.0 == name).map(|e| e.1) }
    fn entry(&self, idx: usize) -> Option<(Vec<u8>, Spec)> {
        let d = self.driver;
        let (n, s) = match idx {
            0 => ("driver", Spec::link(format!("../../../bus/platform/drivers/{d}").as_bytes())),
            1 => ("net", Spec::dir_with(Arc::new(Names::Nic(self.id)))),
            2 => ("subsystem", Spec::link(b"../../../bus/platform")),
            3 => ("uevent", Spec::text(&format!("DRIVER={d}\nMODALIAS=platform:{d}\n"))),
            _ => return None,
        };
        Some((n.as_bytes().to_vec(), s))
    }
}

/// `bus/platform/drivers/<driver>`: links to its devices.
struct Driver(&'static str);
impl DirProvider for Driver {
    fn lookup(&self, name: &[u8]) -> Option<Spec> { (0..).map_while(|i| self.entry(i)).find(|e| e.0 == name).map(|e| e.1) }
    fn entry(&self, idx: usize) -> Option<(Vec<u8>, Spec)> {
        let (id, d) = nics().into_iter().filter(|n| n.1 == self.0).nth(idx)?;
        let n = device_name(id, d);
        Some((n.clone().into_bytes(), Spec::link(format!("../../../../{PLATFORM}/{n}").as_bytes())))
    }
}

impl DirProvider for Platform {
    fn lookup(&self, name: &[u8]) -> Option<Spec> { (0..).map_while(|i| self.entry(i)).find(|e| e.0 == name).map(|e| e.1) }
    fn entry(&self, idx: usize) -> Option<(Vec<u8>, Spec)> {
        let mut all = nics();
        if matches!(self, Platform::BusDrivers) { all.sort_unstable_by_key(|n| n.1); all.dedup_by_key(|n| n.1); }
        let (id, driver) = all.into_iter().nth(idx)?;
        let n = device_name(id, driver);
        Some(match self {
            Platform::Devices => (n.into_bytes(), Spec::dir_with(Arc::new(Device { id, driver }))),
            Platform::BusDevices => (n.clone().into_bytes(), Spec::link(format!("../../../{PLATFORM}/{n}").as_bytes())),
            Platform::BusDrivers => (driver.as_bytes().to_vec(), Spec::dir_with(Arc::new(Driver(driver)))),
        })
    }
}

pub fn build(s: &Arc<Synth>) {
    provide(s, "class/net", Arc::new(Names::Class));
    provide(s, "devices/virtual/net", Arc::new(Names::Virtual));
    // `devtree` makes the directories in PLATFORM: the USB controllers are there too.
    provide(s, "bus/platform/devices", Arc::new(Platform::BusDevices));
    provide(s, "bus/platform/drivers", Arc::new(Platform::BusDrivers));
}
