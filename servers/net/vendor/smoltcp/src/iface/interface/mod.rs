// Heads up! Before working on this file you should read the parts
// of RFC 1122 that discuss Ethernet, ARP and IP for any IPv4 work
// and RFCs 8200 and 4861 for any IPv6 and NDISC work.

#[cfg(test)]
mod tests;

#[cfg(feature = "medium-ethernet")]
mod ethernet;
#[cfg(feature = "medium-ieee802154")]
mod ieee802154;

#[cfg(feature = "proto-ipv4")]
mod ipv4;
#[cfg(feature = "proto-ipv6")]
mod ipv6;
#[cfg(feature = "proto-sixlowpan")]
mod sixlowpan;

#[cfg(feature = "proto-igmp")]
mod igmp;

#[cfg(feature = "proto-igmp")]
pub use igmp::{MulticastError, IGMP_QUERY_HOOK, MLD_QUERY_HOOK};

use super::packet::*;

use core::result::Result;
use heapless::{LinearMap, Vec};

#[cfg(feature = "_proto-fragmentation")]
use super::fragmentation::FragKey;
#[cfg(feature = "proto-ipv6")]
use super::fragmentation::Ipv6FragKey;
#[cfg(any(feature = "proto-ipv4", feature = "proto-sixlowpan"))]
use super::fragmentation::PacketAssemblerSet;
use super::fragmentation::{Fragmenter, FragmentsBuffer};

#[cfg(any(feature = "medium-ethernet", feature = "medium-ieee802154"))]
use super::neighbor::{Answer as NeighborAnswer, Cache as NeighborCache};
#[cfg(any(feature = "medium-ethernet", feature = "medium-ieee802154"))]
use super::stats::{IpStat, Stats, TcpStat};
use super::neighbor::{neighbor_stat, NS_PENDING, NS_PROBE, NS_STALE};
use super::socket_set::{Kind, SocketSet};
#[cfg(feature = "proto-sixlowpan")]
use crate::config::IFACE_MAX_SIXLOWPAN_ADDRESS_CONTEXT_COUNT;
use crate::config::{IFACE_MAX_ADDR_COUNT, IFACE_MAX_MULTICAST_GROUP_COUNT};
use crate::iface::Routes;
use crate::phy::PacketMeta;
use crate::phy::{ChecksumCapabilities, Device, DeviceCapabilities, Medium, RxToken, TxToken};
use crate::rand::Rand;
#[cfg(feature = "socket-dns")]
use crate::socket::dns;
use crate::socket::*;
use crate::time::{Duration, Instant};

use crate::wire::*;

macro_rules! check {
    // LEANDROS: counted as `$stat` when it is malformed.
    ($e:expr, $self:ident, $v6:expr, $stat:ident) => {
        match $e {
            Ok(x) => x,
            Err(_) => {
                $self.stats.count_ip($v6, IpStat::$stat);
                return Default::default();
            }
        }
    };
    ($e:expr) => {
        match $e {
            Ok(x) => x,
            Err(_) => {
                // concat!/stringify! doesn't work with defmt macros
                #[cfg(not(feature = "defmt"))]
                net_trace!(concat!("iface: malformed ", stringify!($e)));
                #[cfg(feature = "defmt")]
                net_trace!("iface: malformed");
                return Default::default();
            }
        }
    };
}
use check;

/// LEANDROS: `set_hardware_addr` was given an address no interface can have.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub struct AddressError;

impl core::fmt::Display for AddressError {
    fn fmt(&self, f: &mut core::fmt::Formatter) -> core::fmt::Result {
        write!(f, "not a unicast address of this medium")
    }
}

#[cfg(feature = "std")]
impl std::error::Error for AddressError {}

/// A  network interface.
///
/// The network interface logically owns a number of other data structures; to avoid
/// a dependency on heap allocation, it instead owns a `BorrowMut<[T]>`, which can be
/// a `&mut [T]`, or `Vec<T>` if a heap is available.
pub struct Interface {
    pub(crate) inner: InterfaceInner,
    fragments: FragmentsBuffer,
    fragmenter: Fragmenter,
    /// LEANDROS: scratch list of the slots one egress pass works through.
    egress_work: alloc::vec::Vec<u32>,
    /// LEANDROS: the `InterfaceInner::epoch` the socket set was last
    /// fully marked dirty for.
    seen_epoch: u32,
}

/// LEANDROS: see `InterfaceInner::held_syn_acks`.
#[cfg(feature = "socket-tcp")]
const HELD_SYN_ACKS: usize = 8;

/// The device independent part of an Ethernet network interface.
///
/// Separating the device from the data required for processing and dispatching makes
/// it possible to borrow them independently. For example, the tx and rx tokens borrow
/// the `device` mutably until they're used, which makes it impossible to call other
/// methods on the `Interface` in this time (since its `device` field is borrowed
/// exclusively). However, it is still possible to call methods on its `inner` field.
pub struct InterfaceInner {
    /// LEANDROS (loplace): a TCP socket's dispatch offers its payload (addr, len, ring gen)
    /// to be handed over without a copy; consumed by `dispatch_ip`.
    pub(crate) placed_tx: Option<(usize, usize, u32)>,
    /// Handle of the socket being dispatched (set by `socket_egress` for TCP).
    pub(crate) placed_src: Option<crate::iface::SocketHandle>,
    /// `dispatch_ip` queued a placed segment; `socket_egress` pins the sender.
    pub(crate) placed_sent: bool,
    /// The payload of the TCP segment being processed (`socket_ingress`).
    pub(crate) placed_rx: Option<(usize, usize)>,
    /// LEANDROS: slots of the sockets the packet being processed was handed
    /// to; moved into the socket set's change set after each packet.
    pub(crate) hits: alloc::vec::Vec<u32>,
    /// LEANDROS: what the server listens on (`Interface::add_listening`).
    listening: alloc::vec::Vec<(crate::wire::IpListenEndpoint, Option<IpVersion>)>,
    /// LEANDROS: bumped by anything that changes what every socket may send
    /// (addresses, routes, hardware address, multicast groups, neighbors).
    /// `poll` marks all sockets dirty when it moved.
    pub(crate) epoch: u32,
    /// LEANDROS: what came, went and was dropped.
    pub(crate) stats: Stats,
    /// LEANDROS: SYN-ACKs with a cookie for peers whose hardware address is being asked for, and since when. No socket
    /// has them, so nothing else sends them again (`held_syn_ack_egress`).
    #[cfg(feature = "socket-tcp")]
    held_syn_acks: [Option<(IpRepr, TcpRepr<'static>, Instant)>; HELD_SYN_ACKS],
    #[cfg(feature = "socket-tcp")]
    held_next: usize,
    caps: DeviceCapabilities,
    now: Instant,
    rand: Rand,

    #[cfg(any(feature = "medium-ethernet", feature = "medium-ieee802154"))]
    neighbor_cache: NeighborCache,
    /// LEANDROS: next hops just given up (`NeighborCache::give_up`): the
    /// connection attempts through them end (`fail_unreachable`).
    #[cfg(any(feature = "medium-ethernet", feature = "medium-ieee802154"))]
    unreachable: alloc::vec::Vec<IpAddress>,
    hardware_addr: HardwareAddress,
    #[cfg(feature = "medium-ieee802154")]
    sequence_no: u8,
    #[cfg(feature = "medium-ieee802154")]
    pan_id: Option<Ieee802154Pan>,
    #[cfg(feature = "proto-ipv4-fragmentation")]
    ipv4_id: u16,
    /// LEANDROS: the next IPv6 Fragment-header identification.
    #[cfg(feature = "proto-ipv6")]
    ipv6_id: u32,
    #[cfg(feature = "proto-sixlowpan")]
    sixlowpan_address_context:
        Vec<SixlowpanAddressContext, IFACE_MAX_SIXLOWPAN_ADDRESS_CONTEXT_COUNT>,
    #[cfg(feature = "proto-sixlowpan-fragmentation")]
    tag: u16,
    ip_addrs: Vec<IpCidr, IFACE_MAX_ADDR_COUNT>,
    /// LEANDROS: those of `ip_addrs` whose preferred lifetime is over (`Interface::set_deprecated`).
    #[cfg(feature = "proto-ipv6")]
    deprecated: alloc::vec::Vec<Ipv6Address>,
    #[cfg(feature = "proto-ipv4")]
    any_ip: bool,
    /// LEANDROS: the path-MTU cache scope (the stack / network namespace).
    pmtu_scope: u16,
    /// LEANDROS: how long a connection attempt, and a connection, waits for a peer that doesn't answer
    /// (`Interface::set_tcp_limits`).
    pub(crate) tcp_syn_limit: Option<Duration>,
    pub(crate) tcp_data_limit: Option<Duration>,
    /// LEANDROS: the network namespace, for `seqno::initial`.
    net_ns: u16,
    routes: Routes,
    #[cfg(feature = "proto-igmp")]
    ipv4_multicast_groups: LinearMap<Ipv4Address, (), IFACE_MAX_MULTICAST_GROUP_COUNT>,
    /// LEANDROS: IPv6 groups joined by sockets (no MLD reports on the wire).
    #[cfg(feature = "proto-ipv6")]
    ipv6_multicast_groups: LinearMap<Ipv6Address, (), IFACE_MAX_MULTICAST_GROUP_COUNT>,
    /// When to report for (all or) the next multicast group membership via IGMP
    #[cfg(feature = "proto-igmp")]
    igmp_report_state: IgmpReportState,
    /// LEANDROS: IGMPv3 is spoken by the net server (`mcast.rs`): no v2
    /// report or leave is sent from here and v3 queries go to its hook,
    /// unless a v1/v2 querier was heard (`igmp_compat`).
    #[cfg(feature = "proto-igmp")]
    igmp_v3: bool,
    #[cfg(feature = "proto-igmp")]
    igmp_compat: Option<(IgmpVersion, Instant)>,
    /// LEANDROS: the TOS byte of the IPv4 packet being processed (handed to
    /// UDP sockets for IP_RECVTOS).
    pub(crate) rx_tos: u8,
}

/// Configuration structure used for creating a network interface.
#[non_exhaustive]
pub struct Config {
    /// Random seed.
    ///
    /// It is strongly recommended that the random seed is different on each boot,
    /// to avoid problems with TCP port/sequence collisions.
    ///
    /// The seed doesn't have to be cryptographically secure.
    pub random_seed: u64,

    /// Set the Hardware address the interface will use.
    ///
    /// # Panics
    /// Creating the interface panics if the address is not unicast.
    pub hardware_addr: HardwareAddress,

    /// Set the IEEE802.15.4 PAN ID the interface will use.
    ///
    /// **NOTE**: we use the same PAN ID for destination and source.
    #[cfg(feature = "medium-ieee802154")]
    pub pan_id: Option<Ieee802154Pan>,
}

impl Config {
    pub fn new(hardware_addr: HardwareAddress) -> Self {
        Config {
            random_seed: 0,
            hardware_addr,
            #[cfg(feature = "medium-ieee802154")]
            pan_id: None,
        }
    }
}

impl Interface {
    /// Create a network interface using the previously provided configuration.
    ///
    /// # Panics
    /// This function panics if the [`Config::hardware_address`] does not match
    /// the medium of the device.
    pub fn new<D>(config: Config, device: &mut D, now: Instant) -> Self
    where
        D: Device + ?Sized,
    {
        let caps = device.capabilities();
        assert_eq!(
            config.hardware_addr.medium(),
            caps.medium,
            "The hardware address does not match the medium of the interface."
        );

        let mut rand = Rand::new(config.random_seed);

        #[cfg(feature = "medium-ieee802154")]
        let mut sequence_no;
        #[cfg(feature = "medium-ieee802154")]
        loop {
            sequence_no = (rand.rand_u32() & 0xff) as u8;
            if sequence_no != 0 {
                break;
            }
        }

        #[cfg(feature = "proto-sixlowpan")]
        let mut tag;

        #[cfg(feature = "proto-sixlowpan")]
        loop {
            tag = rand.rand_u16();
            if tag != 0 {
                break;
            }
        }

        #[cfg(feature = "proto-ipv4")]
        let mut ipv4_id;

        #[cfg(feature = "proto-ipv4")]
        loop {
            ipv4_id = rand.rand_u16();
            if ipv4_id != 0 {
                break;
            }
        }

        Interface {
            fragments: FragmentsBuffer {
                #[cfg(feature = "proto-sixlowpan")]
                decompress_buf: [0u8; sixlowpan::MAX_DECOMPRESSED_LEN],

                #[cfg(feature = "_proto-fragmentation")]
                assembler: PacketAssemblerSet::new(),
                #[cfg(feature = "_proto-fragmentation")]
                reassembly_timeout: Duration::from_secs(60),
            },
            fragmenter: Fragmenter::new(),
            egress_work: alloc::vec::Vec::new(),
            seen_epoch: 0,
            inner: InterfaceInner {
                placed_tx: None,
                placed_src: None,
                placed_sent: false,
                placed_rx: None,
                hits: alloc::vec::Vec::new(),
                epoch: 0,
                now,
                caps,
                hardware_addr: config.hardware_addr,
                ip_addrs: Vec::new(),
                #[cfg(feature = "proto-ipv6")]
                deprecated: alloc::vec::Vec::new(),
                #[cfg(feature = "proto-ipv4")]
                any_ip: false,
                pmtu_scope: 0,
                routes: Routes::new(),
                #[cfg(any(feature = "medium-ethernet", feature = "medium-ieee802154"))]
                neighbor_cache: NeighborCache::new(),
                #[cfg(any(feature = "medium-ethernet", feature = "medium-ieee802154"))]
                unreachable: alloc::vec::Vec::new(),
                stats: Stats::new(),
                #[cfg(feature = "socket-tcp")]
                held_syn_acks: [const { None }; HELD_SYN_ACKS],
                #[cfg(feature = "socket-tcp")]
                held_next: 0,
                #[cfg(feature = "proto-igmp")]
                ipv4_multicast_groups: LinearMap::new(),
                #[cfg(feature = "proto-ipv6")]
                ipv6_multicast_groups: LinearMap::new(),
                #[cfg(feature = "proto-igmp")]
                igmp_report_state: IgmpReportState::Inactive,
                #[cfg(feature = "proto-igmp")]
                igmp_v3: false,
                #[cfg(feature = "proto-igmp")]
                igmp_compat: None,
                #[cfg(feature = "medium-ieee802154")]
                sequence_no,
                #[cfg(feature = "medium-ieee802154")]
                pan_id: config.pan_id,
                #[cfg(feature = "proto-sixlowpan-fragmentation")]
                tag,
                #[cfg(feature = "proto-ipv4-fragmentation")]
                ipv4_id,
                #[cfg(feature = "proto-ipv6")]
                ipv6_id: 1,
                #[cfg(feature = "proto-sixlowpan")]
                sixlowpan_address_context: Vec::new(),
                rand,
                tcp_syn_limit: None,
                tcp_data_limit: None,
                net_ns: 0,
                listening: alloc::vec::Vec::new(),
                rx_tos: 0,
            },
        }
    }

    /// LEANDROS: end a connection attempt that got no answer for `syn` after its first SYN, and a connection whose
    /// retransmissions or window probes got none for `data`, with ETIMEDOUT. Without `data` a closed window isn't probed.
    /// Counts for the sockets there are, too.
    pub fn set_tcp_limits(&mut self, syn: Option<Duration>, data: Option<Duration>) {
        self.inner.tcp_syn_limit = syn;
        self.inner.tcp_data_limit = data;
    }

    /// LEANDROS: what it counted since it was made.
    pub fn stats(&self) -> &Stats { &self.inner.stats }
    /// LEANDROS: the same, and it starts again at 0.
    pub fn take_stats(&mut self) -> Stats { core::mem::replace(&mut self.inner.stats, Stats::new()) }

    /// LEANDROS: the neighbors it knows or is asking for.
    #[cfg(any(feature = "medium-ethernet", feature = "medium-ieee802154"))]
    pub fn neighbors(&self, now: Instant) -> impl Iterator<Item = super::Neigh> + '_ { self.inner.neighbor_cache.entries(now) }

    /// LEANDROS: `addr` did not answer a whole round of requests (three, a
    /// second apart) and was not heard from since.
    #[cfg(any(feature = "medium-ethernet", feature = "medium-ieee802154"))]
    pub fn neighbor_dead(&self, addr: IpAddress) -> bool { self.inner.neighbor_cache.is_dead(&addr) }

    /// LEANDROS: `addr` was heard from by other means than an answer.
    #[cfg(any(feature = "medium-ethernet", feature = "medium-ieee802154"))]
    pub fn neighbor_heard(&mut self, addr: IpAddress) { self.inner.neighbor_cache.heard(&addr) }

    /// LEANDROS: the network namespace the interface is in (0 = the first).
    pub fn set_net_ns(&mut self, ns: u16) {
        self.inner.net_ns = ns;
    }

    /// LEANDROS: what `set_net_ns` set.
    pub fn net_ns(&self) -> u16 {
        self.inner.net_ns
    }

    /// LEANDROS: `ep` (of family `fam` only, if given) has a listener. A SYN
    /// for it that no socket takes, because the listener's queue is full, is
    /// dropped and not answered with a reset. False without memory.
    pub fn add_listening(&mut self, ep: crate::wire::IpListenEndpoint, fam: Option<IpVersion>) -> bool {
        let v = &mut self.inner.listening;
        if v.try_reserve(1).is_err() {
            return false;
        }
        v.push((ep, fam));
        true
    }

    /// LEANDROS: take one [`Self::add_listening`] back.
    pub fn remove_listening(&mut self, ep: crate::wire::IpListenEndpoint, fam: Option<IpVersion>) {
        let v = &mut self.inner.listening;
        if let Some(i) = v.iter().position(|e| *e == (ep, fam)) {
            v.swap_remove(i);
        }
    }

    /// Get the socket context.
    ///
    /// The context is needed for some socket methods.
    pub fn context(&mut self) -> &mut InterfaceInner {
        &mut self.inner
    }

    /// Get the HardwareAddress address of the interface.
    ///
    /// # Panics
    /// This function panics if the medium is not Ethernet or Ieee802154.
    #[cfg(any(feature = "medium-ethernet", feature = "medium-ieee802154"))]
    pub fn hardware_addr(&self) -> HardwareAddress {
        #[cfg(all(feature = "medium-ethernet", not(feature = "medium-ieee802154")))]
        assert!(self.inner.caps.medium == Medium::Ethernet);
        #[cfg(all(feature = "medium-ieee802154", not(feature = "medium-ethernet")))]
        assert!(self.inner.caps.medium == Medium::Ieee802154);

        #[cfg(all(feature = "medium-ieee802154", feature = "medium-ethernet"))]
        assert!(
            self.inner.caps.medium == Medium::Ethernet
                || self.inner.caps.medium == Medium::Ieee802154
        );

        self.inner.hardware_addr
    }

    /// Set the HardwareAddress address of the interface.
    ///
    /// LEANDROS: an address that is not unicast or not of the device's medium
    /// is an error, and the interface keeps the one it has.
    #[cfg(any(feature = "medium-ethernet", feature = "medium-ieee802154"))]
    pub fn set_hardware_addr(&mut self, addr: HardwareAddress) -> Result<(), AddressError> {
        if addr.medium() != self.inner.caps.medium || !addr.is_unicast() {
            return Err(AddressError);
        }
        self.inner.epoch = self.inner.epoch.wrapping_add(1);
        self.inner.hardware_addr = addr;
        Ok(())
    }

    /// Get the IP addresses of the interface.
    pub fn ip_addrs(&self) -> &[IpCidr] {
        self.inner.ip_addrs.as_ref()
    }

    /// Get the first IPv4 address if present.
    #[cfg(feature = "proto-ipv4")]
    pub fn ipv4_addr(&self) -> Option<Ipv4Address> {
        self.inner.ipv4_addr()
    }

    /// Get the first IPv6 address if present.
    #[cfg(feature = "proto-ipv6")]
    pub fn ipv6_addr(&self) -> Option<Ipv6Address> {
        self.inner.ipv6_addr()
    }

    /// Get an address from the interface that could be used as source address. For IPv4, this is
    /// the first IPv4 address from the list of addresses. For IPv6, the address is based on the
    /// destination address and uses RFC6724 for selecting the source address.
    pub fn get_source_address(&self, dst_addr: &IpAddress) -> Option<IpAddress> {
        self.inner.get_source_address(dst_addr)
    }

    /// Get an address from the interface that could be used as source address. This is the first
    /// IPv4 address from the list of addresses in the interface.
    #[cfg(feature = "proto-ipv4")]
    pub fn get_source_address_ipv4(&self, dst_addr: &Ipv4Address) -> Option<Ipv4Address> {
        self.inner.get_source_address_ipv4(dst_addr)
    }

    /// Get an address from the interface that could be used as source address. The selection is
    /// based on RFC6724.
    #[cfg(feature = "proto-ipv6")]
    pub fn get_source_address_ipv6(&self, dst_addr: &Ipv6Address) -> Option<Ipv6Address> {
        self.inner.get_source_address_ipv6(dst_addr)
    }

    /// Update the IP addresses of the interface.
    ///
    /// LEANDROS: false if `f` left an address that is neither unicast nor
    /// unspecified; the interface keeps the addresses it had.
    pub fn update_ip_addrs<F: FnOnce(&mut Vec<IpCidr, IFACE_MAX_ADDR_COUNT>)>(&mut self, f: F) -> bool {
        let mut addrs = self.inner.ip_addrs.clone();
        f(&mut addrs);
        if !InterfaceInner::check_ip_addrs(&addrs) {
            return false;
        }
        self.inner.epoch = self.inner.epoch.wrapping_add(1);
        self.inner.ip_addrs = addrs;
        InterfaceInner::flush_cache(&mut self.inner);
        true
    }

    /// LEANDROS: the addresses whose preferred lifetime is over (RFC 4862
    /// 5.5.4): still ours, but a new flow takes another one if it can.
    #[cfg(feature = "proto-ipv6")]
    pub fn set_deprecated(&mut self, addrs: alloc::vec::Vec<Ipv6Address>) {
        self.inner.deprecated = addrs;
    }

    /// Check whether the interface has the given IP address assigned.
    pub fn has_ip_addr<T: Into<IpAddress>>(&self, addr: T) -> bool {
        self.inner.has_ip_addr(addr)
    }

    pub fn routes(&self) -> &Routes {
        &self.inner.routes
    }

    pub fn routes_mut(&mut self) -> &mut Routes {
        self.inner.epoch = self.inner.epoch.wrapping_add(1);
        &mut self.inner.routes
    }

    /// Enable or disable the AnyIP capability.
    ///
    /// AnyIP allowins packets to be received
    /// locally on IPv4 addresses other than the interface's configured [ip_addrs].
    /// When AnyIP is enabled and a route prefix in [`routes`](Self::routes) specifies one of
    /// the interface's [`ip_addrs`](Self::ip_addrs) as its gateway, the interface will accept
    /// packets addressed to that prefix.
    ///
    /// # IPv6
    ///
    /// This option is not available or required for IPv6 as packets sent to
    /// the interface are not filtered by IPv6 address.
    #[cfg(feature = "proto-ipv4")]
    /// LEANDROS: tag this interface's path-MTU cache entries.
    pub fn set_pmtu_scope(&mut self, scope: u16) {
        self.inner.pmtu_scope = scope;
    }

    pub fn set_any_ip(&mut self, any_ip: bool) {
        self.inner.epoch = self.inner.epoch.wrapping_add(1);
        self.inner.any_ip = any_ip;
    }

    /// Get whether AnyIP is enabled.
    ///
    /// See [`set_any_ip`](Self::set_any_ip) for details on AnyIP
    #[cfg(feature = "proto-ipv4")]
    pub fn any_ip(&self) -> bool {
        self.inner.any_ip
    }

    /// Get the 6LoWPAN address contexts.
    #[cfg(feature = "proto-sixlowpan")]
    pub fn sixlowpan_address_context(
        &self,
    ) -> &Vec<SixlowpanAddressContext, IFACE_MAX_SIXLOWPAN_ADDRESS_CONTEXT_COUNT> {
        &self.inner.sixlowpan_address_context
    }

    /// Get a mutable reference to the 6LoWPAN address contexts.
    #[cfg(feature = "proto-sixlowpan")]
    pub fn sixlowpan_address_context_mut(
        &mut self,
    ) -> &mut Vec<SixlowpanAddressContext, IFACE_MAX_SIXLOWPAN_ADDRESS_CONTEXT_COUNT> {
        &mut self.inner.sixlowpan_address_context
    }

    /// LEANDROS: the IPv6 multicast groups joined (`join_multicast_group`).
    #[cfg(feature = "proto-ipv6")]
    pub fn ipv6_multicast_groups(&self) -> impl Iterator<Item = Ipv6Address> + '_ {
        self.inner.ipv6_multicast_groups.iter().map(|(a, _)| *a)
    }

    /// LEANDROS: the IPv4 multicast groups joined (`join_multicast_group`).
    #[cfg(feature = "proto-igmp")]
    pub fn ipv4_multicast_groups(&self) -> impl Iterator<Item = Ipv4Address> + '_ {
        self.inner.ipv4_multicast_groups.iter().map(|(a, _)| *a)
    }

    /// Get the packet reassembly timeout.
    #[cfg(feature = "_proto-fragmentation")]
    pub fn reassembly_timeout(&self) -> Duration {
        self.fragments.reassembly_timeout
    }

    /// Set the packet reassembly timeout.
    #[cfg(feature = "_proto-fragmentation")]
    pub fn set_reassembly_timeout(&mut self, timeout: Duration) {
        if timeout > Duration::from_secs(60) {
            net_debug!("RFC 4944 specifies that the reassembly timeout MUST be set to a maximum of 60 seconds");
        }
        self.fragments.reassembly_timeout = timeout;
    }

    /// Transmit packets queued in the given sockets, and receive packets queued
    /// in the device.
    ///
    /// This function returns a boolean value indicating whether any packets were
    /// processed or emitted, and thus, whether the readiness of any socket might
    /// have changed.
    pub fn poll<D>(
        &mut self,
        timestamp: Instant,
        device: &mut D,
        sockets: &mut SocketSet<'_>,
    ) -> bool
    where
        D: Device + ?Sized,
    {
        self.inner.now = timestamp;
        // LEANDROS: packets handed to sockets outside `socket_ingress`.
        while let Some(i) = self.inner.hits.pop() {
            sockets.hit(i as usize);
        }
        // LEANDROS: an interface-wide change may unblock any socket.
        if self.seen_epoch != self.inner.epoch {
            self.seen_epoch = self.inner.epoch;
            sockets.mark_all();
        }

        #[cfg(feature = "_proto-fragmentation")]
        self.fragments.assembler.remove_expired(timestamp);

        match self.inner.caps.medium {
            #[cfg(feature = "medium-ieee802154")]
            Medium::Ieee802154 =>
            {
                #[cfg(feature = "proto-sixlowpan-fragmentation")]
                if self.sixlowpan_egress(device) {
                    return true;
                }
            }
            #[cfg(any(feature = "medium-ethernet", feature = "medium-ip"))]
            _ =>
            {
                // LEANDROS: `ipv4_egress` sends every fragment the device
                // takes; return early only while some are still left.
                #[cfg(feature = "proto-ipv4-fragmentation")]
                if self.ipv4_egress(device) && !self.fragmenter.is_empty() {
                    return true;
                }
            }
        }

        let mut readiness_may_have_changed = false;

        loop {
            let mut did_something = false;
            did_something |= self.socket_ingress(device, sockets);
            did_something |= self.socket_egress(device, sockets);

            #[cfg(feature = "socket-tcp")]
            {
                did_something |= self.held_syn_ack_egress(device);
            }

            #[cfg(feature = "proto-igmp")]
            {
                did_something |= self.igmp_egress(device);
            }

            #[cfg(all(feature = "medium-ethernet", feature = "proto-ipv4"))]
            {
                did_something |= self.neighbor_probe_egress(device);
            }

            if did_something {
                readiness_may_have_changed = true;
            } else {
                break;
            }
        }

        readiness_may_have_changed
    }

    /// LEANDROS: send the SYN-ACKs whose peer's hardware address is known now (Linux queues packets for a neighbor it is
    /// looking for). After a second the peer sends its SYN again.
    #[cfg(feature = "socket-tcp")]
    fn held_syn_ack_egress<D>(&mut self, device: &mut D) -> bool
    where
        D: Device + ?Sized,
    {
        let mut sent = false;
        for i in 0..HELD_SYN_ACKS {
            let Some((ip, tcp, since)) = self.inner.held_syn_acks[i].take() else { continue };
            if self.inner.now >= since + Duration::from_secs(1) {
                continue;
            }
            let token = if self.inner.has_neighbor(&ip.dst_addr()) { device.transmit(self.inner.now) } else { None };
            let Some(token) = token else {
                self.inner.held_syn_acks[i] = Some((ip, tcp, since));
                continue;
            };
            let packet = Packet::new(ip, IpPayload::Tcp(tcp));
            sent |= self.inner.dispatch_ip(token, PacketMeta::default(), packet, &mut self.fragmenter).is_ok();
        }
        sent
    }

    /// LEANDROS: send the refresh request a stale neighbor entry asked for
    /// (Cache::want_probe). True when one went out.
    #[cfg(all(feature = "medium-ethernet", feature = "proto-ipv4"))]
    fn neighbor_probe_egress<D>(&mut self, device: &mut D) -> bool
    where
        D: Device + ?Sized,
    {
        if !matches!(self.inner.caps.medium, Medium::Ethernet) {
            return false;
        }
        let now = self.inner.now;
        let probe = match self.inner.neighbor_cache.take_probe(now) {
            Some(p) => p,
            None => return false,
        };
        let tx_token = match device.transmit(now) {
            Some(t) => t,
            None => {
                self.inner.neighbor_cache.return_probe(probe);
                return false;
            }
        };
        self.inner.neighbor_cache.note_request(probe.1, now);
        neighbor_stat(NS_PROBE);
        #[allow(irrefutable_let_patterns)]
        let (src, dst) = match probe {
            (IpAddress::Ipv4(s), IpAddress::Ipv4(d)) => (s, d),
            // To the neighbor itself, at the address it had (RFC 4861 7.3.3).
            #[cfg(feature = "proto-ipv6")]
            (IpAddress::Ipv6(src_addr), IpAddress::Ipv6(dst_addr)) => {
                let solicit = Icmpv6Repr::Ndisc(NdiscRepr::NeighborSolicit {
                    target_addr: dst_addr,
                    lladdr: Some(self.inner.hardware_addr.into()),
                });
                let ip = Ipv6Repr {
                    src_addr,
                    dst_addr,
                    next_header: IpProtocol::Icmpv6,
                    payload_len: solicit.buffer_len(),
                    hop_limit: 0xff,
                };
                let packet = Packet::new_ipv6(ip, IpPayload::Icmpv6(solicit));
                let _ = self.inner.dispatch_ip(
                    tx_token,
                    PacketMeta::default(),
                    packet,
                    &mut self.fragmenter,
                );
                return true;
            }
            #[allow(unreachable_patterns)]
            _ => return false,
        };
        let arp_repr = ArpRepr::EthernetIpv4 {
            operation: ArpOperation::Request,
            source_hardware_addr: self.inner.hardware_addr.ethernet_or_panic(),
            source_protocol_addr: src,
            target_hardware_addr: EthernetAddress::BROADCAST,
            target_protocol_addr: dst,
        };
        net_debug!("refreshing stale neighbor {}", dst);
        let _ = self
            .inner
            .dispatch_ethernet(tx_token, arp_repr.buffer_len(), |mut frame| {
                frame.set_dst_addr(EthernetAddress::BROADCAST);
                frame.set_ethertype(EthernetProtocol::Arp);
                arp_repr.emit(&mut ArpPacket::new_unchecked(frame.payload_mut()))
            });
        true
    }

    /// Return a _soft deadline_ for calling [poll] the next time.
    /// The [Instant] returned is the time at which you should call [poll] next.
    /// It is harmless (but wastes energy) to call it before the [Instant], and
    /// potentially harmful (impacting quality of service) to call it after the
    /// [Instant]
    ///
    /// [poll]: #method.poll
    /// [Instant]: struct.Instant.html
    pub fn poll_at(&mut self, timestamp: Instant, sockets: &SocketSet<'_>) -> Option<Instant> {
        self.inner.now = timestamp;

        #[cfg(feature = "_proto-fragmentation")]
        if !self.fragmenter.is_empty() {
            return Some(Instant::from_millis(0));
        }

        // LEANDROS: an address/route/neighbor change or a packet handed to a
        // socket since the last poll: poll now, do not wait for an old timer.
        if self.seen_epoch != self.inner.epoch || !self.inner.hits.is_empty() {
            return Some(Instant::from_millis(0));
        }

        let inner = &mut self.inner;

        // LEANDROS: the earliest timer, and the sockets marked since the last
        // poll (evaluated one by one: a mutated socket may have nothing to do).
        let mut best = sockets.first_timer();
        for &i in sockets.dirty_slots() {
            if let Some(item) = sockets.item_ref(i as usize) {
                let socket_poll_at = item.socket.poll_at(inner);
                let at = match item
                    .meta
                    .poll_at(socket_poll_at, |ip_addr| inner.has_neighbor(&ip_addr))
                {
                    PollAt::Ingress => None,
                    PollAt::Time(instant) => Some(instant),
                    PollAt::Now => Some(Instant::from_millis(0)),
                };
                best = match (best, at) {
                    (Some(a), Some(b)) => Some(a.min(b)),
                    (a, None) => a,
                    (None, b) => b,
                };
            }
        }
        best
    }

    /// Return an _advisory wait time_ for calling [poll] the next time.
    /// The [Duration] returned is the time left to wait before calling [poll] next.
    /// It is harmless (but wastes energy) to call it before the [Duration] has passed,
    /// and potentially harmful (impacting quality of service) to call it after the
    /// [Duration] has passed.
    ///
    /// [poll]: #method.poll
    /// [Duration]: struct.Duration.html
    pub fn poll_delay(&mut self, timestamp: Instant, sockets: &SocketSet<'_>) -> Option<Duration> {
        match self.poll_at(timestamp, sockets) {
            Some(poll_at) if timestamp < poll_at => Some(poll_at - timestamp),
            Some(_) => Some(Duration::from_millis(0)),
            _ => None,
        }
    }

    /// LEANDROS: only the sockets' own work and timers: no ingress, no multicast reports. For an interface that is
    /// set down, with a device that loses what it is given.
    pub fn poll_timers<D>(&mut self, timestamp: Instant, device: &mut D, sockets: &mut SocketSet<'_>) -> bool
    where
        D: Device + ?Sized,
    {
        self.inner.now = timestamp;
        // The rest of a datagram that was being sent would hold up every socket.
        #[cfg(feature = "proto-ipv4-fragmentation")]
        self.ipv4_egress(device);
        self.socket_egress(device, sockets)
    }

    fn socket_ingress<D>(&mut self, device: &mut D, sockets: &mut SocketSet<'_>) -> bool
    where
        D: Device + ?Sized,
    {
        let mut processed_any = false;

        while let Some((rx_token, tx_token)) = device.receive(self.inner.now) {
            let rx_meta = rx_token.meta();
            // LEANDROS (loplace): a placed segment. The sender must still be the
            // socket (and ring generation) that emitted it; else the frame is lost
            // (as on a wire, the sender was reset). The pin is released here.
            let mut placed_rx = None;
            let mut materialize = None;
            if let Some(sp) = rx_token.placed() {
                let mut live = false;
                #[cfg(feature = "socket-tcp")]
                if let Some(s) = sockets.try_get_mut::<crate::socket::tcp::Socket>(sp.src) {
                    live = s.buf_gen() == sp.gen && s.placed_span_live(sp.addr, sp.len);
                    s.placed_unpin();
                }
                if !live {
                    processed_any = true;
                    continue;
                }
                if sp.materialize { materialize = Some(sp); } else { placed_rx = Some((sp.addr, sp.len)); }
            }
            self.inner.placed_rx = placed_rx;
            rx_token.consume(|frame| {
                if frame.is_empty() {
                    return;
                }
                if let Some(sp) = materialize {
                    // SAFETY: the sender's ring generation matched and its pin was held
                    // until now; the span is in its allocated (unwritable) region.
                    #[allow(unsafe_code)]
                    let src = unsafe { core::slice::from_raw_parts(sp.addr as *const u8, sp.len) };
                    let n = frame.len();
                    frame[n - sp.len..].copy_from_slice(src);
                }

                match self.inner.caps.medium {
                    #[cfg(feature = "medium-ethernet")]
                    Medium::Ethernet => {
                        if let Some(packet) = self.inner.process_ethernet(
                            sockets,
                            rx_meta,
                            frame,
                            &mut self.fragments,
                        ) {
                            if let Err(err) =
                                self.inner.dispatch(tx_token, packet, &mut self.fragmenter)
                            {
                                net_debug!("Failed to send response: {:?}", err);
                            }
                        }
                    }
                    #[cfg(feature = "medium-ip")]
                    Medium::Ip => {
                        if let Some(packet) =
                            self.inner
                                .process_ip(sockets, rx_meta, frame, &mut self.fragments)
                        {
                            if let Err(err) = self.inner.dispatch_ip(
                                tx_token,
                                PacketMeta::default(),
                                packet,
                                &mut self.fragmenter,
                            ) {
                                net_debug!("Failed to send response: {:?}", err);
                            }
                        }
                    }
                    #[cfg(feature = "medium-ieee802154")]
                    Medium::Ieee802154 => {
                        if let Some(packet) = self.inner.process_ieee802154(
                            sockets,
                            rx_meta,
                            frame,
                            &mut self.fragments,
                        ) {
                            if let Err(err) = self.inner.dispatch_ip(
                                tx_token,
                                PacketMeta::default(),
                                packet,
                                &mut self.fragmenter,
                            ) {
                                net_debug!("Failed to send response: {:?}", err);
                            }
                        }
                    }
                }
                processed_any = true;
            });
            self.inner.placed_rx = None;
            // LEANDROS: the sockets that packet reached change state.
            while let Some(i) = self.inner.hits.pop() {
                sockets.hit(i as usize);
            }
        }

        processed_any
    }

    /// LEANDROS: file the socket in slot `idx` where its next deadline says:
    /// the dirty list (`PollAt::Now`), the timer index, or nowhere.
    fn reschedule(inner: &mut InterfaceInner, sockets: &mut SocketSet<'_>, idx: usize) {
        let at = match sockets.item_mut(idx) {
            Some(item) => {
                let socket_poll_at = item.socket.poll_at(inner);
                item.meta
                    .poll_at(socket_poll_at, |ip_addr| inner.has_neighbor(&ip_addr))
            }
            None => return,
        };
        match at {
            PollAt::Now => {
                sockets.schedule(idx, None);
                sockets.mark_idx(idx);
            }
            PollAt::Time(t) => sockets.schedule(idx, Some(t)),
            PollAt::Ingress => sockets.schedule(idx, None),
        }
    }

    fn socket_egress<D>(&mut self, device: &mut D, sockets: &mut SocketSet<'_>) -> bool
    where
        D: Device + ?Sized,
    {
        let _caps = device.capabilities();

        enum EgressError {
            Exhausted,
            #[allow(dead_code)] // only logged, and the log macros are off
            Dispatch(DispatchError),
        }

        let mut emitted_any = false;
        // LEANDROS: an ARP/NDP reply handled by this very poll may have
        // unblocked a socket that waits for its neighbor.
        while let Some(i) = self.inner.hits.pop() {
            sockets.hit(i as usize);
        }
        if self.seen_epoch != self.inner.epoch {
            self.seen_epoch = self.inner.epoch;
            sockets.mark_all();
        }
        // LEANDROS: only the sockets marked dirty and those with a due timer.
        sockets.pop_due(self.inner.now);
        let mut work = core::mem::take(&mut self.egress_work);
        sockets.take_dirty(&mut work);
        let mut k = 0;
        while k < work.len() {
            let idx = work[k] as usize;
            k += 1;
            let item = match sockets.item_mut(idx) {
                Some(item) => item,
                None => continue,
            };
            if !item
                .meta
                .egress_permitted(self.inner.now, |ip_addr| self.inner.has_neighbor(&ip_addr))
            {
                sockets.touch(idx);
                Self::reschedule(&mut self.inner, sockets, idx);
                continue;
            }

            let mut neighbor_addr = None;
            let mut respond = |inner: &mut InterfaceInner, meta: PacketMeta, response: Packet| {
                neighbor_addr = Some(response.ip_repr().dst_addr());
                // LEANDROS: one fragmented packet at a time: while the
                // fragmenter still holds one, a second (which would overwrite
                // it) waits in its socket, as for a full device.
                #[cfg(feature = "proto-ipv4-fragmentation")]
                if !self.fragmenter.finished() {
                    return Err(EgressError::Exhausted);
                }
                let t = device.transmit(inner.now).ok_or_else(|| {
                    net_debug!("failed to transmit IP: device exhausted");
                    EgressError::Exhausted
                })?;

                inner
                    .dispatch_ip(t, meta, response, &mut self.fragmenter)
                    .map_err(EgressError::Dispatch)?;

                // LEANDROS: the other fragments follow at once.
                #[cfg(feature = "proto-ipv4-fragmentation")]
                {
                    while self.fragmenter.packet_len > self.fragmenter.sent_bytes {
                        match device.transmit(inner.now) {
                            Some(t) => inner.dispatch_frag(t, &mut self.fragmenter),
                            None => break,
                        }
                    }
                    if self.fragmenter.finished() {
                        self.fragmenter.reset();
                    }
                }

                emitted_any = true;

                Ok(())
            };

            let result = match &mut item.socket {
                #[cfg(feature = "socket-raw")]
                Socket::Raw(socket) => socket.dispatch(&mut self.inner, |inner, (ip, raw)| {
                    respond(
                        inner,
                        PacketMeta::default(),
                        Packet::new(ip, IpPayload::Raw(raw)),
                    )
                }),
                #[cfg(feature = "socket-icmp")]
                Socket::Icmp(socket) => {
                    socket.dispatch(&mut self.inner, |inner, response| match response {
                        #[cfg(feature = "proto-ipv4")]
                        (IpRepr::Ipv4(ipv4_repr), IcmpRepr::Ipv4(icmpv4_repr)) => respond(
                            inner,
                            PacketMeta::default(),
                            Packet::new_ipv4(ipv4_repr, IpPayload::Icmpv4(icmpv4_repr)),
                        ),
                        #[cfg(feature = "proto-ipv6")]
                        (IpRepr::Ipv6(ipv6_repr), IcmpRepr::Ipv6(icmpv6_repr)) => respond(
                            inner,
                            PacketMeta::default(),
                            Packet::new_ipv6(ipv6_repr, IpPayload::Icmpv6(icmpv6_repr)),
                        ),
                        #[allow(unreachable_patterns)]
                        _ => unreachable!(),
                    })
                }
                #[cfg(feature = "socket-udp")]
                Socket::Udp(socket) => {
                    socket.dispatch(&mut self.inner, |inner, meta, (ip, udp, payload)| {
                        respond(inner, meta, Packet::new(ip, IpPayload::Udp(udp, payload)))
                    })
                }
                #[cfg(feature = "socket-tcp")]
                Socket::Tcp(socket) => {
                    self.inner.placed_src = Some(item.meta.handle);
                    self.inner.placed_tx = None;
                    let r = socket.dispatch(&mut self.inner, |inner, (ip, tcp)| {
                        respond(
                            inner,
                            PacketMeta::default(),
                            Packet::new(ip, IpPayload::Tcp(tcp)),
                        )
                    });
                    self.inner.placed_tx = None;
                    // LEANDROS (loplace): a placed segment is in flight: the sender's
                    // ring must outlive it (released at ingress).
                    if core::mem::take(&mut self.inner.placed_sent) {
                        socket.placed_pin();
                    }
                    r
                }
                #[cfg(feature = "socket-dhcpv4")]
                Socket::Dhcpv4(socket) => {
                    socket.dispatch(&mut self.inner, |inner, (ip, udp, dhcp)| {
                        respond(
                            inner,
                            PacketMeta::default(),
                            Packet::new_ipv4(ip, IpPayload::Dhcpv4(udp, dhcp)),
                        )
                    })
                }
                #[cfg(feature = "socket-dns")]
                Socket::Dns(socket) => socket.dispatch(&mut self.inner, |inner, (ip, udp, dns)| {
                    respond(
                        inner,
                        PacketMeta::default(),
                        Packet::new(ip, IpPayload::Udp(udp, dns)),
                    )
                }),
            };

            match result {
                Err(EgressError::Exhausted) => {
                    // Device buffer full: this socket and the rest of the
                    // pass stay dirty for the next one.
                    k -= 1;
                    for &i in &work[k..] {
                        sockets.mark_idx(i as usize);
                    }
                    break;
                }
                Err(EgressError::Dispatch(_)) => {
                    // `NeighborCache` already takes care of rate limiting the neighbor discovery
                    // requests from the socket. However, without an additional rate limiting
                    // mechanism, we would spin on every socket that has yet to discover its
                    // neighbor.
                    item.meta.neighbor_missing(
                        self.inner.now,
                        neighbor_addr.expect("non-IP response packet"),
                    );
                }
                Ok(()) => {}
            }
            sockets.touch(idx);
            Self::reschedule(&mut self.inner, sockets, idx);
        }
        work.clear();
        self.egress_work = work;
        #[cfg(any(feature = "medium-ethernet", feature = "medium-ieee802154"))]
        if !self.inner.unreachable.is_empty() {
            self.inner.fail_unreachable(sockets);
            // The hits are marked at the start of the next pass.
            emitted_any = true;
        }
        emitted_any
    }

    /// Process fragments that still need to be sent for IPv4 packets.
    ///
    /// This function returns a boolean value indicating whether any packets were
    /// processed or emitted, and thus, whether the readiness of any socket might
    /// have changed.
    #[cfg(feature = "proto-ipv4-fragmentation")]
    fn ipv4_egress<D>(&mut self, device: &mut D) -> bool
    where
        D: Device + ?Sized,
    {
        // Reset the buffer when we transmitted everything.
        if self.fragmenter.finished() {
            self.fragmenter.reset();
        }

        if self.fragmenter.is_empty() {
            return false;
        }

        // LEANDROS: send every fragment the device takes now (upstream sent
        // one per poll).
        let mut sent = false;
        while self.fragmenter.packet_len > self.fragmenter.sent_bytes {
            match device.transmit(self.inner.now) {
                Some(tx_token) => {
                    self.inner
                        .dispatch_frag(tx_token, &mut self.fragmenter);
                    sent = true;
                }
                None => break,
            }
        }
        if self.fragmenter.finished() {
            self.fragmenter.reset();
        }
        sent
    }

    /// Process fragments that still need to be sent for 6LoWPAN packets.
    ///
    /// This function returns a boolean value indicating whether any packets were
    /// processed or emitted, and thus, whether the readiness of any socket might
    /// have changed.
    #[cfg(feature = "proto-sixlowpan-fragmentation")]
    fn sixlowpan_egress<D>(&mut self, device: &mut D) -> bool
    where
        D: Device + ?Sized,
    {
        // Reset the buffer when we transmitted everything.
        if self.fragmenter.finished() {
            self.fragmenter.reset();
        }

        if self.fragmenter.is_empty() {
            return false;
        }

        let pkt = &self.fragmenter;
        if pkt.packet_len > pkt.sent_bytes {
            if let Some(tx_token) = device.transmit(self.inner.now) {
                self.inner
                    .dispatch_ieee802154_frag(tx_token, &mut self.fragmenter);
                return true;
            }
        }
        false
    }
}

impl InterfaceInner {
    #[allow(unused)] // unused depending on which sockets are enabled
    pub(crate) fn now(&self) -> Instant {
        self.now
    }

    #[cfg(any(feature = "medium-ethernet", feature = "medium-ieee802154"))]
    #[allow(unused)] // unused depending on which sockets are enabled
    pub(crate) fn hardware_addr(&self) -> HardwareAddress {
        self.hardware_addr
    }

    #[allow(unused)] // unused depending on which sockets are enabled
    pub(crate) fn checksum_caps(&self) -> ChecksumCapabilities {
        self.caps.checksum.clone()
    }

    #[allow(unused)] // unused depending on which sockets are enabled
    pub(crate) fn ip_mtu(&self) -> usize {
        self.caps.ip_mtu()
    }

    /// LEANDROS: the next fragment of the packet the fragmenter holds.
    #[cfg(feature = "proto-ipv4-fragmentation")]
    fn dispatch_frag<Tx: TxToken>(&mut self, tx_token: Tx, frag: &mut Fragmenter) {
        #[cfg(feature = "proto-ipv6")]
        if frag.is_v6 {
            return self.dispatch_ipv6_frag(tx_token, frag);
        }
        self.dispatch_ipv4_frag(tx_token, frag)
    }

    /// LEANDROS: the IP MTU towards `dst`: the link's, or a smaller one an
    /// ICMP "fragmentation needed" / "packet too big" taught the cache.
    #[allow(unused)]
    pub(crate) fn path_ip_mtu(&self, dst: &IpAddress) -> usize {
        let key = match dst {
            #[cfg(feature = "proto-ipv4")]
            IpAddress::Ipv4(a) => crate::pmtu::v4(a.0),
            #[cfg(feature = "proto-ipv6")]
            IpAddress::Ipv6(a) => a.0,
        };
        let link = self.caps.ip_mtu();
        match crate::pmtu::lookup(self.pmtu_scope, key, self.now.total_millis() as u64) {
            Some(m) => link.min(m as usize),
            None => link,
        }
    }

    #[allow(unused)] // unused depending on which sockets are enabled, and in tests
    pub(crate) fn net_ns(&self) -> u16 {
        self.net_ns
    }

    #[allow(unused)] // unused depending on which sockets are enabled
    pub(crate) fn rand(&mut self) -> &mut Rand {
        &mut self.rand
    }

    #[allow(unused)] // unused depending on which sockets are enabled
    pub(crate) fn get_source_address(&self, dst_addr: &IpAddress) -> Option<IpAddress> {
        match dst_addr {
            #[cfg(feature = "proto-ipv4")]
            IpAddress::Ipv4(addr) => self.get_source_address_ipv4(addr).map(|a| a.into()),
            #[cfg(feature = "proto-ipv6")]
            IpAddress::Ipv6(addr) => self.get_source_address_ipv6(addr).map(|a| a.into()),
        }
    }

    #[cfg(feature = "proto-ipv4")]
    #[allow(unused)]
    pub(crate) fn get_source_address_ipv4(&self, _dst_addr: &Ipv4Address) -> Option<Ipv4Address> {
        // LEANDROS: a loopback destination is its own source (Linux lo).
        if _dst_addr.is_loopback() && self.has_ip_addr(*_dst_addr) {
            return Some(*_dst_addr);
        }
        for cidr in self.ip_addrs.iter() {
            #[allow(irrefutable_let_patterns)] // if only ipv4 is enabled
            if let IpCidr::Ipv4(cidr) = cidr {
                return Some(cidr.address());
            }
        }
        None
    }

    #[cfg(feature = "proto-ipv6")]
    #[allow(unused)]
    pub(crate) fn get_source_address_ipv6(&self, dst_addr: &Ipv6Address) -> Option<Ipv6Address> {
        // RFC 6724 describes how to select the correct source address depending on the destination
        // address.

        // See RFC 6724 Section 4: Candidate source address
        fn is_candidate_source_address(dst_addr: &Ipv6Address, src_addr: &Ipv6Address) -> bool {
            // For all multicast and link-local destination addresses, the candidate address MUST
            // only be an address from the same link.
            if dst_addr.is_link_local() && !src_addr.is_link_local() {
                return false;
            }

            if dst_addr.is_multicast()
                && matches!(dst_addr.scope(), Ipv6AddressScope::LinkLocal)
                && src_addr.is_multicast()
                && !matches!(src_addr.scope(), Ipv6AddressScope::LinkLocal)
            {
                return false;
            }

            // Loopback addresses and multicast address can not be in the candidate source address
            // list. Except when the destination multicast address has a link-local scope, then the
            // source address can also be link-local multicast.
            if src_addr.is_loopback() || src_addr.is_multicast() {
                return false;
            }

            true
        }

        // See RFC 6724 Section 2.2: Common Prefix Length
        fn common_prefix_length(dst_addr: &Ipv6Cidr, src_addr: &Ipv6Address) -> usize {
            let addr = dst_addr.address();
            let mut bits = 0;
            for (l, r) in addr.as_bytes().iter().zip(src_addr.as_bytes().iter()) {
                if l == r {
                    bits += 8;
                } else {
                    bits += (l ^ r).leading_zeros();
                    break;
                }
            }

            bits = bits.min(dst_addr.prefix_len() as u32);

            bits as usize
        }

        // LEANDROS: ::1 talks to itself from ::1 (RFC 6724 excludes loopback
        // from the candidates, which left a loopback-only interface with none
        // and panicked on the unwrap below).
        if dst_addr.is_loopback() && self.has_ip_addr(*dst_addr) {
            return Some(*dst_addr);
        }

        // Get the first address that is a candidate address. None (no IPv6
        // address on this interface) is an unaddressable destination, not a
        // panic.
        let mut candidate = self
            .ip_addrs
            .iter()
            .filter_map(|a| match a {
                #[cfg(feature = "proto-ipv4")]
                IpCidr::Ipv4(_) => None,
                #[cfg(feature = "proto-ipv6")]
                IpCidr::Ipv6(a) => Some(a),
            })
            .find(|a| is_candidate_source_address(dst_addr, &a.address()))?;

        for addr in self.ip_addrs.iter().filter_map(|a| match a {
            #[cfg(feature = "proto-ipv4")]
            IpCidr::Ipv4(_) => None,
            #[cfg(feature = "proto-ipv6")]
            IpCidr::Ipv6(a) => Some(a),
        }) {
            if !is_candidate_source_address(dst_addr, &addr.address()) {
                continue;
            }

            // Rule 1: prefer the address that is the same as the output destination address.
            if candidate.address() != *dst_addr && addr.address() == *dst_addr {
                candidate = addr;
            }

            // Rule 3: avoid deprecated addresses (LEANDROS). Checked here for
            // two addresses of one scope, which rule 2 does not tell apart.
            if candidate.address() != *dst_addr
                && candidate.address().scope() as u8 == addr.address().scope() as u8
            {
                let old = |a: &Ipv6Cidr| self.deprecated.contains(&a.address());
                match (old(candidate), old(addr)) {
                    (true, false) => {
                        candidate = addr;
                        continue;
                    }
                    (false, true) => continue,
                    _ => {}
                }
            }

            // Rule 2: prefer appropriate scope.
            if (candidate.address().scope() as u8) < (addr.address().scope() as u8) {
                if (candidate.address().scope() as u8) < (dst_addr.scope() as u8) {
                    candidate = addr;
                }
            } else if (addr.address().scope() as u8) > (dst_addr.scope() as u8) {
                candidate = addr;
            }

            // Rule 4: prefer home addresses (TODO)
            // Rule 5: prefer outgoing interfaces (TODO)
            // Rule 5.5: prefer addresses in a prefix advertises by the next-hop (TODO).
            // Rule 6: prefer matching label (TODO)
            // Rule 7: prefer temporary addresses (TODO)
            // Rule 8: use longest matching prefix
            if common_prefix_length(candidate, dst_addr) < common_prefix_length(addr, dst_addr) {
                candidate = addr;
            }
        }

        Some(candidate.address())
    }

    #[cfg(test)]
    #[allow(unused)] // unused depending on which sockets are enabled
    pub(crate) fn set_now(&mut self, now: Instant) {
        self.now = now
    }

    fn check_ip_addrs(addrs: &[IpCidr]) -> bool {
        addrs
            .iter()
            .all(|cidr| cidr.address().is_unicast() || cidr.address().is_unspecified())
    }

    #[cfg(feature = "medium-ieee802154")]
    fn get_sequence_number(&mut self) -> u8 {
        let no = self.sequence_no;
        self.sequence_no = self.sequence_no.wrapping_add(1);
        no
    }

    #[cfg(feature = "proto-ipv4-fragmentation")]
    fn get_ipv4_ident(&mut self) -> u16 {
        let ipv4_id = self.ipv4_id;
        self.ipv4_id = self.ipv4_id.wrapping_add(1);
        ipv4_id
    }

    #[cfg(feature = "proto-ipv6")]
    fn get_ipv6_ident(&mut self) -> u32 {
        if self.ipv6_id == 1 {
            // first use: start somewhere unpredictable (RFC 7739 spirit)
            self.ipv6_id = self.rand.rand_u32() | 1;
        }
        self.ipv6_id = self.ipv6_id.wrapping_add(1);
        if self.ipv6_id == 0 { self.ipv6_id = 1; }
        self.ipv6_id
    }

    #[cfg(feature = "proto-sixlowpan-fragmentation")]
    fn get_sixlowpan_fragment_tag(&mut self) -> u16 {
        let tag = self.tag;
        self.tag = self.tag.wrapping_add(1);
        tag
    }

    /// Determine if the given `Ipv6Address` is the solicited node
    /// multicast address for a IPv6 addresses assigned to the interface.
    /// See [RFC 4291 § 2.7.1] for more details.
    ///
    /// [RFC 4291 § 2.7.1]: https://tools.ietf.org/html/rfc4291#section-2.7.1
    #[cfg(feature = "proto-ipv6")]
    pub fn has_solicited_node(&self, addr: Ipv6Address) -> bool {
        self.ip_addrs.iter().any(|cidr| {
            match *cidr {
                IpCidr::Ipv6(cidr) if cidr.address() != Ipv6Address::LOOPBACK => {
                    // Take the lower order 24 bits of the IPv6 address and
                    // append those bits to FF02:0:0:0:0:1:FF00::/104.
                    addr.as_bytes()[14..] == cidr.address().as_bytes()[14..]
                }
                _ => false,
            }
        })
    }

    /// Check whether the interface has the given IP address assigned.
    fn has_ip_addr<T: Into<IpAddress>>(&self, addr: T) -> bool {
        let addr = addr.into();
        // LEANDROS: an interface holding an IPv4 address in 127.0.0.0/8 owns
        // the whole block, as Linux's lo does (127.0.0.3 is local).
        #[cfg(feature = "proto-ipv4")]
        if let IpAddress::Ipv4(a) = addr {
            if a.is_loopback()
                && self.ip_addrs.iter().any(|p| matches!(p.address(), IpAddress::Ipv4(q) if q.is_loopback()))
            {
                return true;
            }
        }
        self.ip_addrs.iter().any(|probe| probe.address() == addr)
    }

    /// Get the first IPv4 address of the interface.
    #[cfg(feature = "proto-ipv4")]
    pub fn ipv4_addr(&self) -> Option<Ipv4Address> {
        self.ip_addrs.iter().find_map(|addr| match *addr {
            IpCidr::Ipv4(cidr) => Some(cidr.address()),
            #[allow(unreachable_patterns)]
            _ => None,
        })
    }

    /// Get the first IPv6 address if present.
    #[cfg(feature = "proto-ipv6")]
    pub fn ipv6_addr(&self) -> Option<Ipv6Address> {
        self.ip_addrs.iter().find_map(|addr| match *addr {
            IpCidr::Ipv6(cidr) => Some(cidr.address()),
            #[allow(unreachable_patterns)]
            _ => None,
        })
    }

    /// Check whether the interface listens to given destination multicast IP address.
    ///
    /// If built without feature `proto-igmp` this function will
    /// always return `false` when using IPv4.
    fn has_multicast_group<T: Into<IpAddress>>(&self, addr: T) -> bool {
        match addr.into() {
            #[cfg(feature = "proto-igmp")]
            IpAddress::Ipv4(key) => {
                key == Ipv4Address::MULTICAST_ALL_SYSTEMS
                    || self.ipv4_multicast_groups.get(&key).is_some()
            }
            #[cfg(feature = "proto-ipv6")]
            IpAddress::Ipv6(Ipv6Address::LINK_LOCAL_ALL_NODES) => true,
            #[cfg(feature = "proto-rpl")]
            IpAddress::Ipv6(Ipv6Address::LINK_LOCAL_ALL_RPL_NODES) => true,
            #[cfg(feature = "proto-ipv6")]
            IpAddress::Ipv6(addr) => self.ipv6_multicast_groups.get(&addr).is_some() || self.has_solicited_node(addr),
            #[allow(unreachable_patterns)]
            _ => false,
        }
    }

    #[cfg(feature = "medium-ip")]
    fn process_ip<'frame>(
        &mut self,
        sockets: &mut SocketSet,
        meta: PacketMeta,
        ip_payload: &'frame [u8],
        frag: &'frame mut FragmentsBuffer,
    ) -> Option<Packet<'frame>> {
        match IpVersion::of_packet(ip_payload) {
            #[cfg(feature = "proto-ipv4")]
            Ok(IpVersion::Ipv4) => {
                let ipv4_packet = check!(Ipv4Packet::new_checked(ip_payload));

                self.process_ipv4(sockets, meta, &ipv4_packet, frag)
            }
            #[cfg(feature = "proto-ipv6")]
            Ok(IpVersion::Ipv6) => {
                let ipv6_packet = check!(Ipv6Packet::new_checked(ip_payload));
                self.process_ipv6(sockets, meta, &ipv6_packet, frag)
            }
            // Drop all other traffic.
            _ => None,
        }
    }

    #[cfg(feature = "socket-raw")]
    fn raw_socket_filter(
        &mut self,
        sockets: &mut SocketSet,
        ip_repr: &IpRepr,
        ip_payload: &[u8],
    ) -> bool {
        let mut handled_by_raw_socket = false;

        // Pass every IP packet to all raw sockets we have registered.
        let mut k = 0;
        while let Some(hid) = sockets.kind_at(Kind::Raw, k) {
            k += 1;
            let Some(raw_socket) = sockets.typed_at::<raw::Socket>(hid) else { continue };
            if raw_socket.accepts(ip_repr) {
                raw_socket.process(self, ip_repr, ip_payload);
                self.hits.push(hid);
                handled_by_raw_socket = true;
            }
        }
        handled_by_raw_socket
    }

    /// Checks if an address is broadcast, taking into account ipv4 subnet-local
    /// broadcast addresses.
    pub(crate) fn is_broadcast(&self, address: &IpAddress) -> bool {
        match address {
            #[cfg(feature = "proto-ipv4")]
            IpAddress::Ipv4(address) => self.is_broadcast_v4(*address),
            #[cfg(feature = "proto-ipv6")]
            IpAddress::Ipv6(_) => false,
        }
    }

    /// Checks if an address is broadcast, taking into account ipv4 subnet-local
    /// broadcast addresses.
    #[cfg(feature = "proto-ipv4")]
    pub(crate) fn is_broadcast_v4(&self, address: Ipv4Address) -> bool {
        if address.is_broadcast() {
            return true;
        }

        self.ip_addrs
            .iter()
            .filter_map(|own_cidr| match own_cidr {
                IpCidr::Ipv4(own_ip) => Some(own_ip.broadcast()?),
                #[cfg(feature = "proto-ipv6")]
                IpCidr::Ipv6(_) => None,
            })
            .any(|broadcast_address| address == broadcast_address)
    }

    /// Checks if an ipv4 address is unicast, taking into account subnet broadcast addresses
    #[cfg(feature = "proto-ipv4")]
    fn is_unicast_v4(&self, address: Ipv4Address) -> bool {
        address.is_unicast() && !self.is_broadcast_v4(address)
    }

    #[cfg(any(feature = "socket-udp", feature = "socket-dns"))]
    #[allow(clippy::too_many_arguments)]
    fn process_udp<'frame>(
        &mut self,
        sockets: &mut SocketSet,
        meta: PacketMeta,
        ip_repr: IpRepr,
        udp_repr: UdpRepr,
        handled_by_raw_socket: bool,
        udp_payload: &'frame [u8],
        ip_payload: &'frame [u8],
    ) -> Option<Packet<'frame>> {
        // LEANDROS: Linux's UDP demultiplexing (net/ipv4/udp.c). Broadcast
        // and multicast go to every socket that accepts them
        // (__udp4_lib_mcast_deliver); unicast to the one best match
        // (compute_score: bound address, connected peer), the most recently
        // bound on a tie, or within a SO_REUSEPORT group the one a hash of
        // the flow picks. Upstream handed everything to the first socket in
        // slot order that matched the port.
        #[cfg(feature = "socket-udp")]
        {
            let dst = ip_repr.dst_addr();
            if dst.is_multicast() || self.is_broadcast(&dst) {
                let mut delivered = false;
                for (hid, udp_socket) in sockets.typed_mut::<udp::Socket>() {
                    if udp_socket.accepts(self, &ip_repr, &udp_repr) {
                        udp_socket.process(self, meta, &ip_repr, &udp_repr, udp_payload);
                        self.hits.push(hid);
                        delivered = true;
                    }
                }
                if delivered {
                    return None;
                }
            } else {
                let (mut best, mut best_seq, mut best_rp, mut n_rp) = (0u32, 0u64, false, 0usize);
                sockets.refresh_ports();
                let nb = sockets.bucket_len(udp_repr.dst_port);
                for k in 0..nb {
                    let Some(udp_socket) = sockets
                        .bucket_at(udp_repr.dst_port, k)
                        .and_then(|i| sockets.item_ref(i as usize))
                        .and_then(|it| udp::Socket::downcast(&it.socket))
                    else {
                        continue;
                    };
                    if let Some(sc) = udp_socket.score(self, &ip_repr, &udp_repr) {
                        if sc > best {
                            n_rp = 0;
                        }
                        if sc > best || (sc == best && udp_socket.bind_seq() > best_seq) {
                            best = sc;
                            best_seq = udp_socket.bind_seq();
                            best_rp = udp_socket.reuseport();
                        }
                        if sc == best && udp_socket.reuseport() {
                            n_rp += 1;
                        }
                    }
                }
                if best > 0 {
                    let pick = if best_rp && n_rp > 1 {
                        let mut h: u32 = 0x811c_9dc5;
                        let mut mix = |b: u8| h = (h ^ b as u32).wrapping_mul(0x0100_0193);
                        for &b in ip_repr.src_addr().as_bytes() {
                            mix(b);
                        }
                        for &b in ip_repr.dst_addr().as_bytes() {
                            mix(b);
                        }
                        for b in udp_repr.src_port.to_be_bytes() {
                            mix(b);
                        }
                        for b in udp_repr.dst_port.to_be_bytes() {
                            mix(b);
                        }
                        Some(h as usize % n_rp)
                    } else {
                        None
                    };
                    let mut k = 0usize;
                    for bk in 0..nb {
                        let Some(hid) = sockets.bucket_at(udp_repr.dst_port, bk) else { continue };
                        let Some(udp_socket) = sockets.typed_at::<udp::Socket>(hid) else { continue };
                        if udp_socket.score(self, &ip_repr, &udp_repr) != Some(best) {
                            continue;
                        }
                        let chosen = match pick {
                            Some(p) if udp_socket.reuseport() => {
                                k += 1;
                                k - 1 == p
                            }
                            Some(_) => false,
                            None => udp_socket.bind_seq() == best_seq,
                        };
                        if chosen {
                            udp_socket.process(self, meta, &ip_repr, &udp_repr, udp_payload);
                            self.hits.push(hid);
                            return None;
                        }
                    }
                }
            }
        }

        #[cfg(feature = "socket-dns")]
        {
        let mut k = 0;
        while let Some(hid) = sockets.kind_at(Kind::Dns, k) {
            k += 1;
            let Some(dns_socket) = sockets.typed_at::<dns::Socket>(hid) else { continue };
            if dns_socket.accepts(&ip_repr, &udp_repr) {
                dns_socket.process(self, &ip_repr, &udp_repr, udp_payload);
                self.hits.push(hid);
                return None;
            }
        }
        }

        if !handled_by_raw_socket {
            self.stats.count_ip(ip_repr.version() == IpVersion::Ipv6, IpStat::UdpNoPorts);
        }
        // The packet wasn't handled by a socket, send an ICMP port unreachable packet.
        match ip_repr {
            #[cfg(feature = "proto-ipv4")]
            IpRepr::Ipv4(_) if handled_by_raw_socket => None,
            #[cfg(feature = "proto-ipv6")]
            IpRepr::Ipv6(_) if handled_by_raw_socket => None,
            #[cfg(feature = "proto-ipv4")]
            IpRepr::Ipv4(ipv4_repr) => {
                let payload_len =
                    icmp_reply_payload_len(ip_payload.len(), IPV4_MIN_MTU, ipv4_repr.buffer_len());
                let icmpv4_reply_repr = Icmpv4Repr::DstUnreachable {
                    mtu: 0,
                    reason: Icmpv4DstUnreachable::PortUnreachable,
                    header: ipv4_repr,
                    data: &ip_payload[0..payload_len],
                };
                self.icmpv4_reply(ipv4_repr, icmpv4_reply_repr)
            }
            #[cfg(feature = "proto-ipv6")]
            IpRepr::Ipv6(ipv6_repr) => {
                let payload_len =
                    icmp_reply_payload_len(ip_payload.len(), IPV6_MIN_MTU, ipv6_repr.buffer_len());
                let icmpv6_reply_repr = Icmpv6Repr::DstUnreachable {
                    reason: Icmpv6DstUnreachable::PortUnreachable,
                    header: ipv6_repr,
                    data: &ip_payload[0..payload_len],
                };
                self.icmpv6_reply(ipv6_repr, icmpv6_reply_repr)
            }
        }
    }

    #[cfg(feature = "socket-tcp")]
    pub(crate) fn process_tcp<'frame>(
        &mut self,
        sockets: &mut SocketSet,
        ip_repr: IpRepr,
        ip_payload: &'frame [u8],
    ) -> Option<Packet<'frame>> {
        let (src_addr, dst_addr) = (ip_repr.src_addr(), ip_repr.dst_addr());
        // LEANDROS: a connection has two unicast ends (Linux tcp_v4_rcv,
        // tcp_v4_conn_request, tcp_v6_conn_request).
        if !src_addr.is_unicast()
            || !dst_addr.is_unicast()
            || self.is_broadcast(&src_addr)
            || self.is_broadcast(&dst_addr)
        {
            return None;
        }
        self.stats.count_tcp(TcpStat::InSegs);
        let tcp_packet = TcpPacket::new_checked(ip_payload);
        let tcp_repr = tcp_packet
            .as_ref()
            .map_err(|_| ())
            .and_then(|p| TcpRepr::parse(p, &src_addr, &dst_addr, &self.caps.checksum).map_err(|_| ()));
        let Ok(tcp_repr) = tcp_repr else {
            self.stats.count_tcp(TcpStat::InErrs);
            return None;
        };

        // LEANDROS: a socket of this very connection (its 4-tuple) first, a
        // LISTEN socket only after. Upstream took the first socket in slot
        // order that accepted the segment, and a LISTEN socket accepts any
        // SYN for its port: a delayed duplicate SYN of a connection already
        // established started a second, conflicting handshake on a listener
        // that happened to sit in a lower slot, instead of reaching the
        // connection (which answers it with a challenge ACK, RFC 5961).
        sockets.refresh_ports();
        let nb = sockets.bucket_len(tcp_repr.dst_port);
        for listening in [false, true] {
            for bk in 0..nb {
                let Some(hid) = sockets.bucket_at(tcp_repr.dst_port, bk) else { continue };
                let Some(tcp_socket) = sockets.typed_at::<tcp::Socket>(hid) else { continue };
                if (tcp_socket.state() == tcp::State::Listen) != listening {
                    continue;
                }
                if tcp_socket.accepts(self, &ip_repr, &tcp_repr) {
                    let reply = tcp_socket.process(self, &ip_repr, &tcp_repr);
                    // LEANDROS: the listener keeps nothing of a SYN that it answers with a cookie.
                    if let (true, Some((ip, tcp))) = (listening && tcp_socket.state() == tcp::State::Listen, &reply) {
                        if tcp.control == TcpControl::Syn && !self.has_neighbor(&ip.dst_addr()) {
                            self.held_syn_acks[self.held_next] = Some((ip.clone(), *tcp, self.now));
                            self.held_next = (self.held_next + 1) % HELD_SYN_ACKS;
                        }
                    }
                    let reply = reply.map(|(ip, tcp)| Packet::new(ip, IpPayload::Tcp(tcp)));
                    self.hits.push(hid);
                    return reply;
                }
            }
        }

        if tcp_repr.control == TcpControl::Rst
            || ip_repr.dst_addr().is_unspecified()
            || ip_repr.src_addr().is_unspecified()
        {
            // Never reply to a TCP RST packet with another TCP RST packet. We also never want to
            // send a TCP RST packet with unspecified addresses.
            None
        } else if (tcp_repr.control == TcpControl::Syn && tcp_repr.ack_number.is_none()
            || tcp::Socket::cookie_of(self, &ip_repr, &tcp_repr).is_some())
            && self.listening.iter().any(|(ep, fam)| {
                ep.port == tcp_repr.dst_port
                    && ep.addr.map_or(true, |a| a == dst_addr)
                    && fam.map_or(true, |f| f == dst_addr.version())
            })
        {
            // LEANDROS: the listener takes no more for now; the peer retries (with a cookie of ours: when it sends data).
            self.stats.count_tcp(TcpStat::ListenDrops);
            None
        } else {
            // The packet wasn't handled by a socket, send a TCP RST packet.
            let (ip, tcp) = tcp::Socket::rst_reply(&ip_repr, &tcp_repr);
            Some(Packet::new(ip, IpPayload::Tcp(tcp)))
        }
    }

    #[cfg(feature = "medium-ethernet")]
    fn dispatch<Tx>(
        &mut self,
        tx_token: Tx,
        packet: EthernetPacket,
        frag: &mut Fragmenter,
    ) -> Result<(), DispatchError>
    where
        Tx: TxToken,
    {
        match packet {
            #[cfg(feature = "proto-ipv4")]
            EthernetPacket::Arp(arp_repr) => {
                let dst_hardware_addr = match arp_repr {
                    ArpRepr::EthernetIpv4 {
                        target_hardware_addr,
                        ..
                    } => target_hardware_addr,
                };

                self.dispatch_ethernet(tx_token, arp_repr.buffer_len(), |mut frame| {
                    frame.set_dst_addr(dst_hardware_addr);
                    frame.set_ethertype(EthernetProtocol::Arp);

                    let mut packet = ArpPacket::new_unchecked(frame.payload_mut());
                    arp_repr.emit(&mut packet);
                })
            }
            EthernetPacket::Ip(packet) => {
                self.dispatch_ip(tx_token, PacketMeta::default(), packet, frag)
            }
        }
    }

    fn route(&self, addr: &IpAddress, timestamp: Instant) -> Option<IpAddress> {
        // Send directly.
        if addr.is_broadcast() {
            return Some(*addr);
        }

        // LEANDROS: inside a subnet of the interface a more exact route through a router wins, as on Linux.
        let subnet = self.ip_addrs.iter().filter(|c| c.contains_addr(addr)).map(|c| c.prefix_len()).max();
        if let Some(subnet) = subnet {
            if self.has_ip_addr(*addr) || self.is_broadcast(addr) {
                return Some(*addr);
            }
            return Some(self.routes.lookup_longer(addr, subnet, timestamp).unwrap_or(*addr));
        }

        // Route via a router.
        self.routes.lookup(addr, timestamp)
    }

    fn has_neighbor(&self, addr: &IpAddress) -> bool {
        match self.route(addr, self.now) {
            Some(_routed_addr) => match self.caps.medium {
                #[cfg(feature = "medium-ethernet")]
                Medium::Ethernet => {
                    self.neighbor_cache.lookup(&_routed_addr, self.now).found()
                        // LEANDROS: a stale entry is usable (lookup_hardware_addr).
                        || self.neighbor_cache.lookup_stale(&_routed_addr, self.now).is_some()
                }
                #[cfg(feature = "medium-ieee802154")]
                Medium::Ieee802154 => self.neighbor_cache.lookup(&_routed_addr, self.now).found(),
                #[cfg(feature = "medium-ip")]
                Medium::Ip => true,
            },
            None => false,
        }
    }

    #[cfg(any(feature = "medium-ethernet", feature = "medium-ieee802154"))]
    fn lookup_hardware_addr<Tx>(
        &mut self,
        tx_token: Tx,
        src_addr: &IpAddress,
        dst_addr: &IpAddress,
        fragmenter: &mut Fragmenter,
    ) -> Result<(HardwareAddress, Tx), DispatchError>
    where
        Tx: TxToken,
    {
        if self.is_broadcast(dst_addr) {
            let hardware_addr = match self.caps.medium {
                #[cfg(feature = "medium-ethernet")]
                Medium::Ethernet => HardwareAddress::Ethernet(EthernetAddress::BROADCAST),
                #[cfg(feature = "medium-ieee802154")]
                Medium::Ieee802154 => HardwareAddress::Ieee802154(Ieee802154Address::BROADCAST),
                #[cfg(feature = "medium-ip")]
                Medium::Ip => unreachable!(),
            };

            return Ok((hardware_addr, tx_token));
        }

        if dst_addr.is_multicast() {
            let b = dst_addr.as_bytes();
            let hardware_addr = match *dst_addr {
                #[cfg(feature = "proto-ipv4")]
                IpAddress::Ipv4(_addr) => match self.caps.medium {
                    #[cfg(feature = "medium-ethernet")]
                    Medium::Ethernet => HardwareAddress::Ethernet(EthernetAddress::from_bytes(&[
                        0x01,
                        0x00,
                        0x5e,
                        b[1] & 0x7F,
                        b[2],
                        b[3],
                    ])),
                    #[cfg(feature = "medium-ieee802154")]
                    Medium::Ieee802154 => unreachable!(),
                    #[cfg(feature = "medium-ip")]
                    Medium::Ip => unreachable!(),
                },
                #[cfg(feature = "proto-ipv6")]
                IpAddress::Ipv6(_addr) => match self.caps.medium {
                    #[cfg(feature = "medium-ethernet")]
                    Medium::Ethernet => HardwareAddress::Ethernet(EthernetAddress::from_bytes(&[
                        0x33, 0x33, b[12], b[13], b[14], b[15],
                    ])),
                    #[cfg(feature = "medium-ieee802154")]
                    Medium::Ieee802154 => {
                        // Not sure if this is correct
                        HardwareAddress::Ieee802154(Ieee802154Address::BROADCAST)
                    }
                    #[cfg(feature = "medium-ip")]
                    Medium::Ip => unreachable!(),
                },
            };

            return Ok((hardware_addr, tx_token));
        }

        // LEANDROS: an IPv6 packet to one of this interface's own addresses
        // (::1 on the Ethernet-medium loopback; smoltcp never answers an NS
        // for ::1) needs no neighbor discovery: it goes to our own MAC.
        // The same for 127.0.0.0/8 on the interface that owns it. Asking
        // itself by ARP cost the first packet to each such address a poll
        // that never came (the request does not count as progress) and, with
        // one request a second per interface, up to two seconds.
        #[cfg(feature = "medium-ethernet")]
        if matches!(self.caps.medium, Medium::Ethernet)
            && match dst_addr {
                #[cfg(feature = "proto-ipv4")]
                IpAddress::Ipv4(a) => a.is_loopback(),
                #[cfg(feature = "proto-ipv6")]
                IpAddress::Ipv6(_) => true,
            }
            && self.has_ip_addr(*dst_addr)
        {
            return Ok((self.hardware_addr, tx_token));
        }

        let dst_addr = self
            .route(dst_addr, self.now)
            .ok_or(DispatchError::NoRoute)?;

        let answer = self.neighbor_cache.lookup(&dst_addr, self.now);
        if let NeighborAnswer::Found(hardware_addr) = answer {
            return Ok((hardware_addr, tx_token));
        }
        // LEANDROS: three requests without an answer: whoever waits for it
        // is told (`fail_unreachable`).
        if self.neighbor_cache.give_up(&dst_addr, self.now) {
            if self.unreachable.len() < 16 {
                self.unreachable.push(dst_addr);
            }
            neighbor_stat(NS_PENDING);
            return Err(DispatchError::NeighborPending);
        }
        // LEANDROS: an entry that just expired is still used while a
        // refresh request goes out on the next poll (Linux's NUD_STALE);
        // upstream dropped this packet (see Cache::STALE_LIFETIME).
        #[cfg(all(feature = "medium-ethernet", feature = "proto-ipv4"))]
        if matches!(self.caps.medium, Medium::Ethernet) {
            if let Some(hardware_addr) = self.neighbor_cache.lookup_stale(&dst_addr, self.now) {
                neighbor_stat(NS_STALE);
                self.neighbor_cache.want_probe(*src_addr, dst_addr, self.now);
                return Ok((hardware_addr, tx_token));
            }
        }
        if let NeighborAnswer::RateLimited = answer {
            neighbor_stat(NS_PENDING);
            return Err(DispatchError::NeighborPending);
        }

        match (src_addr, dst_addr) {
            #[cfg(all(feature = "medium-ethernet", feature = "proto-ipv4"))]
            (&IpAddress::Ipv4(src_addr), IpAddress::Ipv4(dst_addr))
                if matches!(self.caps.medium, Medium::Ethernet) =>
            {
                net_debug!(
                    "address {} not in neighbor cache, sending ARP request",
                    dst_addr
                );
                let src_hardware_addr = self.hardware_addr.ethernet_or_panic();

                let arp_repr = ArpRepr::EthernetIpv4 {
                    operation: ArpOperation::Request,
                    source_hardware_addr: src_hardware_addr,
                    source_protocol_addr: src_addr,
                    target_hardware_addr: EthernetAddress::BROADCAST,
                    target_protocol_addr: dst_addr,
                };

                if let Err(e) =
                    self.dispatch_ethernet(tx_token, arp_repr.buffer_len(), |mut frame| {
                        frame.set_dst_addr(EthernetAddress::BROADCAST);
                        frame.set_ethertype(EthernetProtocol::Arp);

                        arp_repr.emit(&mut ArpPacket::new_unchecked(frame.payload_mut()))
                    })
                {
                    net_debug!("Failed to dispatch ARP request: {:?}", e);
                    return Err(DispatchError::NeighborPending);
                }
            }

            #[cfg(feature = "proto-ipv6")]
            (&IpAddress::Ipv6(src_addr), IpAddress::Ipv6(dst_addr)) => {
                net_debug!(
                    "address {} not in neighbor cache, sending Neighbor Solicitation",
                    dst_addr
                );

                let solicit = Icmpv6Repr::Ndisc(NdiscRepr::NeighborSolicit {
                    target_addr: dst_addr,
                    lladdr: Some(self.hardware_addr.into()),
                });

                let packet = Packet::new_ipv6(
                    Ipv6Repr {
                        src_addr,
                        dst_addr: dst_addr.solicited_node(),
                        next_header: IpProtocol::Icmpv6,
                        payload_len: solicit.buffer_len(),
                        hop_limit: 0xff,
                    },
                    IpPayload::Icmpv6(solicit),
                );

                if let Err(e) =
                    self.dispatch_ip(tx_token, PacketMeta::default(), packet, fragmenter)
                {
                    net_debug!("Failed to dispatch NDISC solicit: {:?}", e);
                    return Err(DispatchError::NeighborPending);
                }
            }

            #[allow(unreachable_patterns)]
            _ => (),
        }

        // The request got dispatched, limit the rate on the cache.
        self.neighbor_cache.note_request(dst_addr, self.now);
        neighbor_stat(NS_PENDING);
        Err(DispatchError::NeighborPending)
    }

    /// LEANDROS: end the connection attempts whose next hop was given up with
    /// EHOSTUNREACH, as Linux does (arp_error_report, ndisc_error_report).
    /// An established connection goes on trying.
    #[cfg(any(feature = "medium-ethernet", feature = "medium-ieee802154"))]
    fn fail_unreachable(&mut self, sockets: &mut SocketSet) {
        while let Some(_hop) = self.unreachable.pop() {
            #[cfg(feature = "socket-tcp")]
            for (hid, t) in sockets.typed_mut::<tcp::Socket>() {
                let Some(remote) = t.remote_endpoint() else { continue };
                if self.route(&remote.addr, self.now) == Some(_hop) && t.fail_connect(113) {
                    self.hits.push(hid);
                }
            }
        }
    }

    fn flush_cache(&mut self) {
        #[cfg(any(feature = "medium-ethernet", feature = "medium-ieee802154"))]
        self.neighbor_cache.flush()
    }

    fn dispatch_ip<Tx: TxToken>(
        &mut self,
        // NOTE(unused_mut): tx_token isn't always mutated, depending on
        // the feature set that is used.
        #[allow(unused_mut)] mut tx_token: Tx,
        meta: PacketMeta,
        packet: Packet,
        frag: &mut Fragmenter,
    ) -> Result<(), DispatchError> {
        let mut ip_repr = packet.ip_repr();
        if ip_repr.dst_addr().is_unspecified() {
            return Err(DispatchError::NoRoute);
        }

        // Dispatch IEEE802.15.4:

        #[cfg(feature = "medium-ieee802154")]
        if matches!(self.caps.medium, Medium::Ieee802154) {
            let (addr, tx_token) = self.lookup_hardware_addr(
                tx_token,
                &ip_repr.src_addr(),
                &ip_repr.dst_addr(),
                frag,
            )?;
            let addr = addr.ieee802154_or_panic();

            self.dispatch_ieee802154(addr, tx_token, meta, packet, frag);
            return Ok(());
        }

        // LEANDROS: read before the packet is taken apart.
        let v6 = ip_repr.version() == IpVersion::Ipv6;
        let (counted, rst) = match packet.payload() {
            #[cfg(feature = "socket-tcp")]
            IpPayload::Tcp(t) => (None, Some(t.control == TcpControl::Rst)),
            #[cfg(any(feature = "socket-udp", feature = "socket-dns"))]
            IpPayload::Udp(..) => (Some(IpStat::UdpOutDatagrams), None),
            #[cfg(feature = "proto-ipv4")]
            IpPayload::Icmpv4(_) => (Some(IpStat::IcmpOutMsgs), None),
            #[cfg(feature = "proto-ipv6")]
            IpPayload::Icmpv6(_) => (Some(IpStat::IcmpOutMsgs), None),
            #[allow(unreachable_patterns)]
            _ => (None, None),
        };

        // Dispatch IP/Ethernet:

        let caps = self.caps.clone();

        #[cfg(feature = "proto-ipv4-fragmentation")]
        let ipv4_id = self.get_ipv4_ident();
        #[cfg(feature = "proto-ipv6")]
        let ipv6_id = self.get_ipv6_ident();

        // First we calculate the total length that we will have to emit.
        let mut total_len = ip_repr.buffer_len();

        // Add the size of the Ethernet header if the medium is Ethernet.
        #[cfg(feature = "medium-ethernet")]
        if matches!(self.caps.medium, Medium::Ethernet) {
            total_len = EthernetFrame::<&[u8]>::buffer_len(total_len);
        }

        // If the medium is Ethernet, then we need to retrieve the destination hardware address.
        #[cfg(feature = "medium-ethernet")]
        let (dst_hardware_addr, mut tx_token) = match self.caps.medium {
            Medium::Ethernet => {
                match self.lookup_hardware_addr(
                    tx_token,
                    &ip_repr.src_addr(),
                    &ip_repr.dst_addr(),
                    frag,
                ) {
                    Ok((HardwareAddress::Ethernet(addr), tx_token)) => (addr, tx_token),
                    Ok((_, _)) => unreachable!(),
                    Err(e) => {
                        if let DispatchError::NoRoute = e { self.stats.count_ip(v6, IpStat::OutNoRoutes); }
                        return Err(e);
                    }
                }
            }
            _ => (EthernetAddress([0; 6]), tx_token),
        };
        self.stats.count_ip(v6, IpStat::OutRequests);
        if let Some(c) = counted { self.stats.count_ip(v6, c); }
        if let Some(rst) = rst {
            self.stats.count_tcp(TcpStat::OutSegs);
            if rst { self.stats.count_tcp(TcpStat::OutRsts); }
        }

        // Emit function for the Ethernet header.
        #[cfg(feature = "medium-ethernet")]
        let emit_ethernet = |repr: &IpRepr, tx_buffer: &mut [u8]| {
            let mut frame = EthernetFrame::new_unchecked(tx_buffer);

            let src_addr = self.hardware_addr.ethernet_or_panic();
            frame.set_src_addr(src_addr);
            frame.set_dst_addr(dst_hardware_addr);

            match repr.version() {
                #[cfg(feature = "proto-ipv4")]
                IpVersion::Ipv4 => frame.set_ethertype(EthernetProtocol::Ipv4),
                #[cfg(feature = "proto-ipv6")]
                IpVersion::Ipv6 => frame.set_ethertype(EthernetProtocol::Ipv6),
            }

            Ok(())
        };

        // LEANDROS (loplace): a TCP data segment offered for placement, if the
        // device takes it and the packet is exactly the offered span.
        let placed_span = match self.placed_tx.take() {
            Some((addr, len, gen)) if tx_token.placed_ok() => match (packet.payload(), self.placed_src) {
                #[cfg(feature = "socket-tcp")]
                (IpPayload::Tcp(t), Some(src)) if t.payload.as_ptr() as usize == addr && t.payload.len() == len => {
                    Some(crate::phy::PlacedSpan { addr, len, gen, src, materialize: false })
                }
                _ => None,
            },
            _ => None,
        };

        // Emit function for the IP header and payload (`skip`: the TCP payload is placed).
        let emit_ip = |repr: &IpRepr, mut tx_buffer: &mut [u8], skip: bool| {
            repr.emit(&mut tx_buffer, &self.caps.checksum);

            let payload = &mut tx_buffer[repr.header_len()..];
            packet.emit_payload(repr, payload, &caps, skip)
        };

        let total_ip_len = ip_repr.buffer_len();

        match &mut ip_repr {
            #[cfg(feature = "proto-ipv4")]
            IpRepr::Ipv4(repr) => {
                // If we have an IPv4 packet, then we need to check if we need to fragment it.
                let path_mtu = self.path_ip_mtu(&IpAddress::Ipv4(repr.dst_addr));
                if total_ip_len > self.caps.max_transmission_unit - (self.caps.ip_mtu() - path_mtu) {
                    #[cfg(feature = "proto-ipv4-fragmentation")]
                    {
                        net_debug!("start fragmentation");

                        let ip_header_len = repr.buffer_len();
                        // LEANDROS: every fragment but the last carries a
                        // multiple of 8 payload bytes (RFC 791); upstream
                        // used the whole IP MTU.
                        let first_frag_ip_len =
                            ip_header_len + ((path_mtu - ip_header_len) & !7);

                        // Calculate how much we will send now (including the Ethernet header).
                        #[allow(unused_mut)]
                        let mut tx_len = first_frag_ip_len;
                        #[cfg(feature = "medium-ethernet")]
                        if matches!(self.caps.medium, Medium::Ethernet) {
                            tx_len += EthernetFrame::<&[u8]>::header_len();
                        }

                        // LEANDROS: a packet still being fragmented is not
                        // overwritten (callers that can wait check first).
                        if !frag.finished() {
                            net_debug!("fragmenter busy, dropping");
                            return Ok(());
                        }
                        // LEANDROS: the buffer is a Vec that grows to the
                        // largest packet (up to 64 KiB) instead of a fixed
                        // FRAGMENTATION_BUFFER_SIZE array inside Interface.
                        #[cfg(feature = "alloc")]
                        if frag.buffer.len() < total_ip_len {
                            frag.buffer.resize(total_ip_len, 0);
                        }
                        if frag.buffer.len() < total_ip_len {
                            net_debug!(
                                "Fragmentation buffer is too small, at least {} needed. Dropping",
                                total_ip_len
                            );
                            return Ok(());
                        }

                        #[cfg(feature = "medium-ethernet")]
                        {
                            frag.ipv4.dst_hardware_addr = dst_hardware_addr;
                        }

                        // Save the total packet len (without the Ethernet header, but with the first
                        // IP header).
                        frag.packet_len = total_ip_len;

                        // Save the IP header for other fragments.
                        frag.ipv4.repr = *repr;

                        // Save how much bytes we will send now.
                        frag.sent_bytes = first_frag_ip_len;

                        // Modify the IP header
                        repr.payload_len = first_frag_ip_len - repr.buffer_len();

                        // Emit the IP header to the buffer.
                        // LEANDROS: only as long as the packet; the buffer may
                        // still have the length of a larger one.
                        emit_ip(&ip_repr, &mut frag.buffer[..total_ip_len], false);

                        let mut ipv4_packet = Ipv4Packet::new_unchecked(&mut frag.buffer[..]);
                        frag.ipv4.ident = ipv4_id;
                        ipv4_packet.set_ident(ipv4_id);
                        ipv4_packet.set_more_frags(true);
                        ipv4_packet.set_dont_frag(false);
                        ipv4_packet.set_frag_offset(0);
                        // LEANDROS: IP_TOS, on every fragment.
                        ipv4_packet.set_dscp(meta.tos >> 2);
                        ipv4_packet.set_ecn(meta.tos & 3);
                        frag.ipv4.tos = meta.tos;
                        frag.ipv4.mtu = path_mtu;

                        if caps.checksum.ipv4.tx() {
                            ipv4_packet.fill_checksum();
                        }

                        // Transmit the first packet.
                        tx_token.consume(tx_len, |mut tx_buffer| {
                            #[cfg(feature = "medium-ethernet")]
                            if matches!(self.caps.medium, Medium::Ethernet) {
                                emit_ethernet(&ip_repr, tx_buffer)?;
                                tx_buffer = &mut tx_buffer[EthernetFrame::<&[u8]>::header_len()..];
                            }

                            // Change the offset for the next packet.
                            frag.ipv4.frag_offset = (first_frag_ip_len - ip_header_len) as u16;

                            // Copy the IP header and the payload.
                            tx_buffer[..first_frag_ip_len]
                                .copy_from_slice(&frag.buffer[..first_frag_ip_len]);

                            Ok(())
                        })
                    }

                    #[cfg(not(feature = "proto-ipv4-fragmentation"))]
                    {
                        net_debug!("Enable the `proto-ipv4-fragmentation` feature for fragmentation support.");
                        Ok(())
                    }
                } else {
                    tx_token.set_meta(meta);

                    // No fragmentation is required.
                    let skip = placed_span.is_some();
                    let f = |mut tx_buffer: &mut [u8]| -> Result<(), DispatchError> {
                        #[cfg(feature = "medium-ethernet")]
                        if matches!(self.caps.medium, Medium::Ethernet) {
                            emit_ethernet(&ip_repr, tx_buffer)?;
                            tx_buffer = &mut tx_buffer[EthernetFrame::<&[u8]>::header_len()..];
                        }

                        emit_ip(&ip_repr, tx_buffer, skip);
                        // LEANDROS: IP_TOS.
                        if meta.tos != 0 || meta.nodf {
                            let mut p = Ipv4Packet::new_unchecked(&mut tx_buffer[..]);
                            p.set_dscp(meta.tos >> 2);
                            p.set_ecn(meta.tos & 3);
                            if meta.nodf { p.set_dont_frag(false); }
                            if caps.checksum.ipv4.tx() {
                                p.fill_checksum();
                            }
                        }
                        Ok(())
                    };
                    match placed_span {
                        Some(sp) => {
                            self.placed_sent = true;
                            tx_token.consume_placed(total_len, sp, f)
                        }
                        None => tx_token.consume(total_len, f),
                    }
                }
            }
            #[cfg(feature = "proto-ipv6")]
            IpRepr::Ipv6(repr) => {
                // LEANDROS: a packet over the path MTU leaves as fragments
                // (RFC 8200 4.5), as a Linux source does; ICMPv6 PTB taught
                // the cache, minimum 1280.
                let path_mtu = self.path_ip_mtu(&IpAddress::Ipv6(repr.dst_addr));
                if total_ip_len > path_mtu {
                    #[cfg(feature = "proto-ipv4-fragmentation")]
                    {
                        let ident = ipv6_id;
                        // fragmentable part per fragment: a multiple of 8
                        let first = (path_mtu - 40 - 8) & !7;
                        let mut tx_len = 40 + 8 + first;
                        #[cfg(feature = "medium-ethernet")]
                        if matches!(self.caps.medium, Medium::Ethernet) {
                            tx_len += EthernetFrame::<&[u8]>::header_len();
                        }
                        if !frag.finished() {
                            net_debug!("fragmenter busy, dropping");
                            return Ok(());
                        }
                        #[cfg(feature = "alloc")]
                        if frag.buffer.len() < total_ip_len {
                            frag.buffer.resize(total_ip_len, 0);
                        }
                        if frag.buffer.len() < total_ip_len {
                            return Ok(());
                        }
                        #[cfg(feature = "medium-ethernet")]
                        {
                            frag.ipv6.dst_hardware_addr = dst_hardware_addr;
                        }
                        // The whole packet: header, then payload.
                        // LEANDROS: only as long as the packet; the buffer may
                        // still have the length of a larger one.
                        emit_ip(&ip_repr, &mut frag.buffer[..total_ip_len], false);
                        let repr = match &ip_repr { IpRepr::Ipv6(r) => *r, _ => unreachable!() };
                        frag.is_v6 = true;
                        frag.packet_len = total_ip_len;
                        frag.sent_bytes = 40 + first;
                        frag.ipv6.repr = repr;
                        frag.ipv6.ident = ident;
                        frag.ipv6.tclass = meta.tos;
                        frag.ipv6.mtu = path_mtu;
                        tx_token.consume(tx_len, |mut tx_buffer| {
                            #[cfg(feature = "medium-ethernet")]
                            if matches!(self.caps.medium, Medium::Ethernet) {
                                emit_ethernet(&ip_repr, tx_buffer)?;
                                tx_buffer = &mut tx_buffer[EthernetFrame::<&[u8]>::header_len()..];
                            }
                            emit_ipv6_fragment(&repr, &mut tx_buffer[..], ident, 0, true, meta.tos, &frag.buffer[40..40 + first]);
                            Ok(())
                        })
                    }
                    #[cfg(not(feature = "proto-ipv4-fragmentation"))]
                    {
                        Ok(())
                    }
                } else {
                    let skip = placed_span.is_some();
                    let f = |mut tx_buffer: &mut [u8]| -> Result<(), DispatchError> {
                        #[cfg(feature = "medium-ethernet")]
                        if matches!(self.caps.medium, Medium::Ethernet) {
                            emit_ethernet(&ip_repr, tx_buffer)?;
                            tx_buffer = &mut tx_buffer[EthernetFrame::<&[u8]>::header_len()..];
                        }

                        emit_ip(&ip_repr, tx_buffer, skip);
                        // LEANDROS: IPV6_TCLASS.
                        if meta.tos != 0 {
                            Ipv6Packet::new_unchecked(&mut tx_buffer[..]).set_traffic_class(meta.tos);
                        }
                        Ok(())
                    };
                    match placed_span {
                        Some(sp) => {
                            self.placed_sent = true;
                            tx_token.consume_placed(total_len, sp, f)
                        }
                        None => tx_token.consume(total_len, f),
                    }
                }
            }
        }
    }
}

/// LEANDROS: one IPv6 fragment into `out`: the base header (next header
/// Fragment), the Fragment header and `data`. `offset` is in bytes.
#[cfg(all(feature = "proto-ipv6", feature = "proto-ipv4-fragmentation"))]
pub(crate) fn emit_ipv6_fragment(
    repr: &Ipv6Repr,
    out: &mut [u8],
    ident: u32,
    offset: usize,
    more: bool,
    tclass: u8,
    data: &[u8],
) {
    let mut h = *repr;
    h.next_header = IpProtocol::Ipv6Frag;
    h.payload_len = 8 + data.len();
    {
        let mut p = Ipv6Packet::new_unchecked(&mut out[..]);
        h.emit(&mut p);
        if tclass != 0 {
            p.set_traffic_class(tclass);
        }
    }
    let fr = Ipv6FragmentRepr { frag_offset: (offset / 8) as u16, more_frags: more, ident };
    {
        let mut fh = Ipv6FragmentHeader::new_unchecked(&mut out[42..48]);
        fr.emit(&mut fh);
        // smoltcp's header starts after the next-header and reserved bytes
    }
    out[41] = 0;
    out[40] = u8::from(repr.next_header);
    out[48..48 + data.len()].copy_from_slice(data);
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
enum DispatchError {
    /// No route to dispatch this packet. Retrying won't help unless
    /// configuration is changed.
    NoRoute,
    /// We do have a route to dispatch this packet, but we haven't discovered
    /// the neighbor for it yet. Discovery has been initiated, dispatch
    /// should be retried later.
    NeighborPending,
}
