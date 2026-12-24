//! The network links of a namespace for `/sys/class/net`: the net server registers the source,
//! `servers/sysfs/src/net.rs` renders the tree.
use alloc::string::String;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicUsize, Ordering};

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Lo,
    /// A NIC: registry slot `id`, driven by `driver`.
    Nic { id: u8, wifi: bool, driver: &'static str },
    Tap,
    Tun,
    Veth,
    Bridge,
    Dummy,
    Vlan,
    Macvlan,
    Vxlan,
}

/// Bridge parameters (times in 1/100 s).
#[derive(Clone, Copy)]
pub struct Bridge { pub ageing: u32, pub fwd_delay: u32, pub stp: u32, pub vlan: u8 }

pub struct Link {
    pub index: u32,
    /// Changes when a slot (and with it `index`) is given to another device.
    pub gen: u32,
    pub name: String,
    pub kind: Kind,
    pub mac: [u8; 6],
    pub mtu: u32,
    pub up: bool,
    /// Up, and there is a carrier.
    pub running: bool,
    /// Operational state (IF_OPER_*).
    pub oper: u8,
    /// Where the name comes from (NET_NAME_*, 0 = not told) and the address (NET_ADDR_*).
    pub name_type: u8,
    pub addr_type: u8,
    /// How often the carrier came and went.
    pub carrier_changes: [u32; 2],
    /// The number of this port in its bridge, else 0.
    pub port_no: u8,
    /// Mbit/s; 0 = the driver doesn't say.
    pub speed: u32,
    pub full_duplex: bool,
    /// The index of the other end of a veth, else 0.
    pub peer: u32,
    /// The index of the bridge this link is a port of, else 0.
    pub master: u32,
    pub bridge: Option<Bridge>,
    /// Bytes, packets, dropped.
    pub rx: [u64; 3],
    pub tx: [u64; 3],
}

/// The links of network namespace `ns`, in index order. Called with no VFS lock held.
pub type SourceFn = fn(ns: u16) -> Vec<Link>;
static SOURCE: AtomicUsize = AtomicUsize::new(0);

/// Register the source (last registration wins).
pub fn set_source(f: SourceFn) { SOURCE.store(f as usize, Ordering::Release); }

pub fn links(ns: u16) -> Vec<Link> {
    let p = SOURCE.load(Ordering::Acquire);
    // SAFETY: only `set_source` stores here, with a `SourceFn`.
    if p == 0 { Vec::new() } else { (unsafe { core::mem::transmute::<usize, SourceFn>(p) })(ns) }
}
