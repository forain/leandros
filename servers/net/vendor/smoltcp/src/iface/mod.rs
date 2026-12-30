/*! Network interface logic.

The `iface` module deals with the *network interfaces*. It filters incoming frames,
provides lookup and caching of hardware addresses, and handles management packets.
*/

mod fragmentation;
mod interface;
#[cfg(any(feature = "medium-ethernet", feature = "medium-ieee802154"))]
mod neighbor;
mod route;
#[cfg(feature = "proto-rpl")]
mod rpl;
mod socket_meta;
mod socket_set;
mod stats;

mod packet;

#[cfg(feature = "proto-igmp")]
pub use self::interface::MulticastError;
pub use self::interface::AddressError;
pub use self::interface::{IGMP_QUERY_HOOK, MLD_QUERY_HOOK};
pub use self::interface::{Config, Interface, InterfaceInner as Context};

pub use self::route::{Route, RouteTableFull, Routes, ROUTE_CAPACITY};
// LEANDROS: neighbor cache counters (/proc/net/nic `neighbor:` line).
#[cfg(any(feature = "medium-ethernet", feature = "medium-ieee802154"))]
pub use self::neighbor::{Neigh, NEIGHBOR_STATS};
// LEANDROS: counters of an interface (/proc/net/snmp, netstat).
pub use self::stats::{IpStat, Stats, TcpStat};
pub use self::socket_set::{SocketHandle, SocketSet, SocketStorage};
