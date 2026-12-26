//! IPV6_PKTINFO with sendmsg: the source address and the interface of one datagram (Linux `ip6_datagram_send_ctl`, for an
//! IPv4-mapped destination `ip_cmsg_send`).
//!
//! The interface binds for a multicast or link-local destination and for a datagram without a source address: ENETUNREACH when it
//! has no way there, or the socket (connected, or bound to an address) lives on another one. Else it is a preference, as on Linux:
//! servers send back what they received a request with, and the route may be another by then.
//!
//! Not here: IPV6_PKTINFO set with setsockopt, and raw and ping sockets.

use super::*;

const EINVAL: i32 = -22;
const IPV6_2292PKTINFO: i32 = 2;

/// `struct in6_pktinfo`.
#[derive(Clone, Copy)]
pub(crate) struct PktInfo { addr: [u8; 16], pub(crate) ifindex: u32 }

/// What it means for one destination.
#[derive(Clone, Copy, Default)]
pub(crate) struct Way {
    pub(crate) src: Option<IpAddress>,
    pub(crate) sid: Option<Sid>,
    /// It leaves through `sid` or not at all.
    pub(crate) strict: bool,
}

/// The last one of a control buffer.
pub(crate) fn parse(ctrl: &[u8]) -> Result<Option<PktInfo>, i32> {
    let mut found = None;
    for m in msgvec::cmsgs(ctrl) {
        let (level, ty, d) = m.map_err(|_| EINVAL)?;
        if level != IPPROTO_IPV6 as i32 || (ty != IPV6_PKTINFO as i32 && ty != IPV6_2292PKTINFO) { continue; }
        let (Some(a), Some(i)) = (d.first_chunk::<16>(), d.get(16..20)) else { return Err(EINVAL) };
        found = Some(PktInfo { addr: *a, ifindex: u32::from_ne_bytes([i[0], i[1], i[2], i[3]]) });
    }
    Ok(found)
}

impl PktInfo {
    /// Checked against the namespace `ns` of the socket, for a datagram to `dest`. `oif`: the interface already named, by
    /// SO_BINDTODEVICE or the scope of the destination; 0 without one. Takes stack locks.
    pub(crate) fn way(&self, ns: u16, oif: u32, dest: IpAddress) -> Result<Way, i32> {
        if self.ifindex != 0 && oif != 0 && self.ifindex != oif { return Err(EINVAL); }
        let on = |i: u32| i32::try_from(i).ok().and_then(|i| iface::sid_in_ns(ns, i)).ok_or(-19);
        let sid = match self.ifindex { 0 => None, i => Some(on(i)?) };
        let a = smoltcp::wire::Ipv6Address(self.addr);
        let src = match dest {
            IpAddress::Ipv4(_) => match self.addr {
                [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0xff, 0xff, a, b, c, d] => IpAddress::v4(a, b, c, d),
                _ => return Err(EINVAL),
            },
            IpAddress::Ipv6(_) => IpAddress::Ipv6(a),
        };
        let src = Some(src).filter(|s| !s.is_unspecified());
        if let Some(s) = src {
            // A link-local address, and ::1, is one of its interface; any other one may be on any.
            let here = matches!(s, IpAddress::Ipv6(a) if a.is_link_local() || a.is_loopback());
            let own = match if self.ifindex != 0 { self.ifindex } else { oif } {
                0 if ip6::needs_scope(s) => false,
                i if i != 0 && here => bounddev::holds(on(i)?, s),
                _ => iface::sid_of_addr(ns, s).is_some(),
            };
            // For IPv4 it is the route that is not found.
            if !own { return Err(if matches!(s, IpAddress::Ipv4(_)) { -101 } else { EINVAL }); }
        }
        let strict = src.is_none() || dest.is_multicast() || ip6::needs_scope(dest);
        let sid = match sid {
            Some(s) if bounddev::reaches(ns, s, [0; 4], dest) || (s == LO && matches!(dest, IpAddress::Ipv6(d) if d.is_multicast())) => Some(s),
            Some(_) if strict => return Err(-101),
            _ => None,
        };
        Ok(Way { src, sid, strict })
    }
}
