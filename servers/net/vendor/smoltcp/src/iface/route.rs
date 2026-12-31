#[cfg(not(feature = "alloc"))]
use heapless::Vec;

use crate::config::IFACE_MAX_ROUTE_COUNT;
use crate::time::Instant;
use crate::wire::{IpAddress, IpCidr};
#[cfg(feature = "proto-ipv4")]
use crate::wire::{Ipv4Address, Ipv4Cidr};
#[cfg(feature = "proto-ipv6")]
use crate::wire::{Ipv6Address, Ipv6Cidr};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub struct RouteTableFull;

impl core::fmt::Display for RouteTableFull {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "Route table full")
    }
}

#[cfg(feature = "std")]
impl std::error::Error for RouteTableFull {}

/// A prefix of addresses that should be routed via a router
#[derive(Debug, Clone, Copy)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub struct Route {
    pub cidr: IpCidr,
    pub via_router: IpAddress,
    /// `None` means "forever".
    pub preferred_until: Option<Instant>,
    /// `None` means "forever".
    pub expires_at: Option<Instant>,
}

#[cfg(feature = "proto-ipv4")]
const IPV4_DEFAULT: IpCidr = IpCidr::Ipv4(Ipv4Cidr::new(Ipv4Address::new(0, 0, 0, 0), 0));
#[cfg(feature = "proto-ipv6")]
const IPV6_DEFAULT: IpCidr =
    IpCidr::Ipv6(Ipv6Cidr::new(Ipv6Address::new(0, 0, 0, 0, 0, 0, 0, 0), 0));

impl Route {
    /// LEANDROS: the `via_router` of a route without a router: its destinations are neighbours themselves. The IPv6 unspecified
    /// address, which is no router of either family, so that no router a peer or a user names is taken for it.
    #[cfg(all(feature = "proto-ipv4", feature = "proto-ipv6"))]
    pub const ON_LINK: IpAddress = IpAddress::Ipv6(Ipv6Address::UNSPECIFIED);

    /// Returns a route to 0.0.0.0/0 via the `gateway`, with no expiry.
    #[cfg(feature = "proto-ipv4")]
    pub fn new_ipv4_gateway(gateway: Ipv4Address) -> Route {
        Route {
            cidr: IPV4_DEFAULT,
            via_router: gateway.into(),
            preferred_until: None,
            expires_at: None,
        }
    }

    /// Returns a route to ::/0 via the `gateway`, with no expiry.
    #[cfg(feature = "proto-ipv6")]
    pub fn new_ipv6_gateway(gateway: Ipv6Address) -> Route {
        Route {
            cidr: IPV6_DEFAULT,
            via_router: gateway.into(),
            preferred_until: None,
            expires_at: None,
        }
    }
}

/// LEANDROS: how many routes an interface holds.
pub const ROUTE_CAPACITY: usize = IFACE_MAX_ROUTE_COUNT;

/// The entries of a routing table, at most `ROUTE_CAPACITY`.
///
/// LEANDROS: with `alloc` they are on the heap. An interface is built and moved on a kernel stack, which 64 routes in place
/// outgrow.
#[cfg(feature = "alloc")]
#[derive(Debug, Default)]
pub struct Table(alloc::vec::Vec<Route>);
#[cfg(not(feature = "alloc"))]
pub type Table = Vec<Route, IFACE_MAX_ROUTE_COUNT>;

#[cfg(feature = "alloc")]
impl Table {
    /// Add `route`, or give it back when the table is full.
    pub fn push(&mut self, route: Route) -> Result<(), Route> {
        if self.0.len() >= ROUTE_CAPACITY {
            return Err(route);
        }
        self.0.push(route);
        Ok(())
    }

    pub fn remove(&mut self, index: usize) -> Route {
        self.0.remove(index)
    }

    pub fn retain<F: FnMut(&Route) -> bool>(&mut self, f: F) {
        self.0.retain(f)
    }

    pub fn clear(&mut self) {
        self.0.clear()
    }
}

#[cfg(feature = "alloc")]
impl core::ops::Deref for Table {
    type Target = [Route];
    fn deref(&self) -> &[Route] {
        &self.0
    }
}

/// A routing table.
#[derive(Debug)]
pub struct Routes {
    storage: Table,
}

impl Routes {
    /// Creates a new empty routing table.
    pub fn new() -> Self {
        Self {
            storage: Table::default(),
        }
    }

    /// Update the routes of this node.
    pub fn update<F: FnOnce(&mut Table)>(&mut self, f: F) {
        f(&mut self.storage);
    }

    /// Add a default ipv4 gateway (ie. "ip route add 0.0.0.0/0 via `gateway`").
    ///
    /// On success, returns the previous default route, if any.
    #[cfg(feature = "proto-ipv4")]
    pub fn add_default_ipv4_route(
        &mut self,
        gateway: Ipv4Address,
    ) -> Result<Option<Route>, RouteTableFull> {
        let old = self.remove_default_ipv4_route();
        self.storage
            .push(Route::new_ipv4_gateway(gateway))
            .map_err(|_| RouteTableFull)?;
        Ok(old)
    }

    /// Add a default ipv6 gateway (ie. "ip -6 route add ::/0 via `gateway`").
    ///
    /// On success, returns the previous default route, if any.
    #[cfg(feature = "proto-ipv6")]
    pub fn add_default_ipv6_route(
        &mut self,
        gateway: Ipv6Address,
    ) -> Result<Option<Route>, RouteTableFull> {
        let old = self.remove_default_ipv6_route();
        self.storage
            .push(Route::new_ipv6_gateway(gateway))
            .map_err(|_| RouteTableFull)?;
        Ok(old)
    }

    /// Remove the default ipv4 gateway
    ///
    /// On success, returns the previous default route, if any.
    #[cfg(feature = "proto-ipv4")]
    pub fn remove_default_ipv4_route(&mut self) -> Option<Route> {
        if let Some((i, _)) = self
            .storage
            .iter()
            .enumerate()
            .find(|(_, r)| r.cidr == IPV4_DEFAULT)
        {
            Some(self.storage.remove(i))
        } else {
            None
        }
    }

    /// Remove the default ipv6 gateway
    ///
    /// On success, returns the previous default route, if any.
    #[cfg(feature = "proto-ipv6")]
    pub fn remove_default_ipv6_route(&mut self) -> Option<Route> {
        if let Some((i, _)) = self
            .storage
            .iter()
            .enumerate()
            .find(|(_, r)| r.cidr == IPV6_DEFAULT)
        {
            Some(self.storage.remove(i))
        } else {
            None
        }
    }

    pub(crate) fn lookup(&self, addr: &IpAddress, timestamp: Instant) -> Option<IpAddress> {
        self.lookup_from(addr, 0, timestamp)
    }

    /// LEANDROS: `lookup` among the routes with a prefix longer than `than` bits, those that are more exact than a subnet
    /// of the interface.
    pub(crate) fn lookup_longer(&self, addr: &IpAddress, than: u8, timestamp: Instant) -> Option<IpAddress> {
        self.lookup_from(addr, than as u16 + 1, timestamp)
    }

    fn lookup_from(&self, addr: &IpAddress, shortest: u16, timestamp: Instant) -> Option<IpAddress> {
        if !addr.is_unicast() {
            return None;
        }

        self.storage
            .iter()
            // Keep only matching routes
            .filter(|route| {
                if let Some(expires_at) = route.expires_at {
                    if timestamp > expires_at {
                        return false;
                    }
                }
                route.cidr.prefix_len() as u16 >= shortest && route.cidr.contains_addr(addr)
            })
            // pick the most specific one (highest prefix_len)
            .max_by_key(|route| route.cidr.prefix_len())
            .map(|route| match (route.cidr, route.via_router) {
                // LEANDROS: a route without a router leads to the destination itself.
                #[cfg(all(feature = "proto-ipv4", feature = "proto-ipv6"))]
                (_, Route::ON_LINK) => *addr,
                (_, router) => router,
            })
            // LEANDROS: a router that is no unicast address is no route.
            .filter(|router| router.is_unicast())
    }
}

#[cfg(test)]
mod test {
    use super::*;
    #[cfg(feature = "proto-ipv6")]
    mod mock {
        use super::super::*;
        pub const ADDR_1A: Ipv6Address =
            Ipv6Address([0xfe, 0x80, 0, 0, 0, 0, 0, 2, 0, 0, 0, 0, 0, 0, 0, 1]);
        pub const ADDR_1B: Ipv6Address =
            Ipv6Address([0xfe, 0x80, 0, 0, 0, 0, 0, 2, 0, 0, 0, 0, 0, 0, 0, 13]);
        pub const ADDR_1C: Ipv6Address =
            Ipv6Address([0xfe, 0x80, 0, 0, 0, 0, 0, 2, 0, 0, 0, 0, 0, 0, 0, 42]);
        pub fn cidr_1() -> Ipv6Cidr {
            Ipv6Cidr::new(
                Ipv6Address([0xfe, 0x80, 0, 0, 0, 0, 0, 2, 0, 0, 0, 0, 0, 0, 0, 0]),
                64,
            )
        }

        pub const ADDR_2A: Ipv6Address =
            Ipv6Address([0xfe, 0x80, 0, 0, 0, 0, 51, 100, 0, 0, 0, 0, 0, 0, 0, 1]);
        pub const ADDR_2B: Ipv6Address =
            Ipv6Address([0xfe, 0x80, 0, 0, 0, 0, 51, 100, 0, 0, 0, 0, 0, 0, 0, 21]);
        pub fn cidr_2() -> Ipv6Cidr {
            Ipv6Cidr::new(
                Ipv6Address([0xfe, 0x80, 0, 0, 0, 0, 51, 100, 0, 0, 0, 0, 0, 0, 0, 0]),
                64,
            )
        }
    }

    #[cfg(all(feature = "proto-ipv4", not(feature = "proto-ipv6")))]
    mod mock {
        use super::super::*;
        pub const ADDR_1A: Ipv4Address = Ipv4Address([192, 0, 2, 1]);
        pub const ADDR_1B: Ipv4Address = Ipv4Address([192, 0, 2, 13]);
        pub const ADDR_1C: Ipv4Address = Ipv4Address([192, 0, 2, 42]);
        pub fn cidr_1() -> Ipv4Cidr {
            Ipv4Cidr::new(Ipv4Address([192, 0, 2, 0]), 24)
        }

        pub const ADDR_2A: Ipv4Address = Ipv4Address([198, 51, 100, 1]);
        pub const ADDR_2B: Ipv4Address = Ipv4Address([198, 51, 100, 21]);
        pub fn cidr_2() -> Ipv4Cidr {
            Ipv4Cidr::new(Ipv4Address([198, 51, 100, 0]), 24)
        }
    }

    use self::mock::*;

    #[test]
    fn test_fill() {
        let mut routes = Routes::new();

        assert_eq!(
            routes.lookup(&ADDR_1A.into(), Instant::from_millis(0)),
            None
        );
        assert_eq!(
            routes.lookup(&ADDR_1B.into(), Instant::from_millis(0)),
            None
        );
        assert_eq!(
            routes.lookup(&ADDR_1C.into(), Instant::from_millis(0)),
            None
        );
        assert_eq!(
            routes.lookup(&ADDR_2A.into(), Instant::from_millis(0)),
            None
        );
        assert_eq!(
            routes.lookup(&ADDR_2B.into(), Instant::from_millis(0)),
            None
        );

        let route = Route {
            cidr: cidr_1().into(),
            via_router: ADDR_1A.into(),
            preferred_until: None,
            expires_at: None,
        };
        routes.update(|storage| {
            storage.push(route).unwrap();
        });

        assert_eq!(
            routes.lookup(&ADDR_1A.into(), Instant::from_millis(0)),
            Some(ADDR_1A.into())
        );
        assert_eq!(
            routes.lookup(&ADDR_1B.into(), Instant::from_millis(0)),
            Some(ADDR_1A.into())
        );
        assert_eq!(
            routes.lookup(&ADDR_1C.into(), Instant::from_millis(0)),
            Some(ADDR_1A.into())
        );
        assert_eq!(
            routes.lookup(&ADDR_2A.into(), Instant::from_millis(0)),
            None
        );
        assert_eq!(
            routes.lookup(&ADDR_2B.into(), Instant::from_millis(0)),
            None
        );

        let route2 = Route {
            cidr: cidr_2().into(),
            via_router: ADDR_2A.into(),
            preferred_until: Some(Instant::from_millis(10)),
            expires_at: Some(Instant::from_millis(10)),
        };
        routes.update(|storage| {
            storage.push(route2).unwrap();
        });

        assert_eq!(
            routes.lookup(&ADDR_1A.into(), Instant::from_millis(0)),
            Some(ADDR_1A.into())
        );
        assert_eq!(
            routes.lookup(&ADDR_1B.into(), Instant::from_millis(0)),
            Some(ADDR_1A.into())
        );
        assert_eq!(
            routes.lookup(&ADDR_1C.into(), Instant::from_millis(0)),
            Some(ADDR_1A.into())
        );
        assert_eq!(
            routes.lookup(&ADDR_2A.into(), Instant::from_millis(0)),
            Some(ADDR_2A.into())
        );
        assert_eq!(
            routes.lookup(&ADDR_2B.into(), Instant::from_millis(0)),
            Some(ADDR_2A.into())
        );

        assert_eq!(
            routes.lookup(&ADDR_1A.into(), Instant::from_millis(10)),
            Some(ADDR_1A.into())
        );
        assert_eq!(
            routes.lookup(&ADDR_1B.into(), Instant::from_millis(10)),
            Some(ADDR_1A.into())
        );
        assert_eq!(
            routes.lookup(&ADDR_1C.into(), Instant::from_millis(10)),
            Some(ADDR_1A.into())
        );
        assert_eq!(
            routes.lookup(&ADDR_2A.into(), Instant::from_millis(10)),
            Some(ADDR_2A.into())
        );
        assert_eq!(
            routes.lookup(&ADDR_2B.into(), Instant::from_millis(10)),
            Some(ADDR_2A.into())
        );
    }

    /// LEANDROS: the longest prefix decides, whether it names a router or is on the link.
    #[test]
    #[cfg(all(feature = "proto-ipv4", feature = "proto-ipv6"))]
    fn test_on_link() {
        let v4 = |a, b, c, d| IpAddress::v4(a, b, c, d);
        let table = |of: &[(IpCidr, IpAddress)]| {
            let mut routes = Routes::new();
            routes.update(|t| {
                for &(cidr, via_router) in of {
                    t.push(Route { cidr, via_router, preferred_until: None, expires_at: None }).unwrap();
                }
            });
            move |a| routes.lookup(&a, Instant::from_millis(0))
        };
        let to = table(&[
            (IpCidr::new(v4(0, 0, 0, 0), 0), v4(192, 0, 2, 1)),
            (IpCidr::new(v4(198, 51, 100, 0), 24), Route::ON_LINK),
            (IpCidr::new(v4(198, 51, 100, 21), 32), v4(192, 0, 2, 13)),
        ]);
        assert_eq!(to(v4(198, 51, 100, 7)), Some(v4(198, 51, 100, 7)));
        assert_eq!(to(v4(198, 51, 100, 21)), Some(v4(192, 0, 2, 13)));
        assert_eq!(to(v4(203, 0, 113, 9)), Some(v4(192, 0, 2, 1)));
        assert_eq!(to(v4(255, 255, 255, 255)), None);
        // A router that is none, whoever named it, is not taken for the mark.
        let v6 = |last| IpAddress::v6(0xfd00, 0, 0, 0, 0, 0, 0, last);
        let to = table(&[
            (IpCidr::new(v4(198, 51, 100, 0), 24), v4(255, 255, 255, 255)),
            (IpCidr::new(v6(0), 8), Route::ON_LINK),
        ]);
        assert_eq!(to(v4(198, 51, 100, 7)), None);
        // An IPv6 route without a router.
        assert_eq!(to(v6(1)), Some(v6(1)));
    }

    /// LEANDROS: the table refuses the route after its last one.
    #[test]
    #[cfg(feature = "proto-ipv4")]
    fn test_capacity() {
        let mut routes = Routes::new();
        routes.update(|t| {
            let route = Route::new_ipv4_gateway(Ipv4Address::new(192, 0, 2, 1));
            for _ in 0..ROUTE_CAPACITY {
                t.push(route).unwrap();
            }
            assert!(t.push(route).is_err());
        });
    }

    /// LEANDROS: only a route more exact than the subnet takes a destination inside it.
    #[test]
    #[cfg(feature = "proto-ipv4")]
    fn test_longer_than_the_subnet() {
        let to = IpAddress::v4(198, 51, 100, 21);
        let router = IpAddress::v4(198, 51, 100, 2);
        let mut routes = Routes::new();
        let add = |routes: &mut Routes, prefix| routes.update(|t| {
            t.push(Route { cidr: IpCidr::new(to, prefix), via_router: router, preferred_until: None, expires_at: None }).unwrap();
        });
        add(&mut routes, 24);
        assert_eq!(routes.lookup_longer(&to, 24, Instant::from_millis(0)), None);
        add(&mut routes, 32);
        assert_eq!(routes.lookup_longer(&to, 24, Instant::from_millis(0)), Some(router));
    }
}
