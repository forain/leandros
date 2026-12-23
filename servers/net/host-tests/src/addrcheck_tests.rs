//! Addresses an interface may be given, in the request checks and in smoltcp.
use crate::addrcheck::*;
use smoltcp::iface::{Config, Interface, Route, SocketSet};
use smoltcp::phy::{Loopback, Medium};
use smoltcp::socket::udp;
use smoltcp::time::Instant;
use smoltcp::wire::{EthernetAddress, HardwareAddress, IpAddress, IpCidr, IpEndpoint, Ipv4Address};

const MAC: [u8; 6] = [2, 0, 0, 0, 0, 1];

fn stack() -> (Loopback, Interface) {
    let mut dev = Loopback::new(Medium::Ethernet);
    let mut i = Interface::new(Config::new(HardwareAddress::Ethernet(EthernetAddress(MAC))), &mut dev, Instant::ZERO);
    assert!(i.update_ip_addrs(|a| a.push(IpCidr::new(IpAddress::v4(10, 0, 0, 1), 24)).unwrap()));
    (dev, i)
}

#[test]
fn link_addresses() {
    assert_eq!(link_mac(None), Ok(None));
    assert_eq!(link_mac(Some(&MAC)), Ok(Some(MAC)));
    assert_eq!(link_mac(Some(&[0xfe, 0xff, 0xff, 0xff, 0xff, 0xff])), Ok(Some([0xfe, 0xff, 0xff, 0xff, 0xff, 0xff])));
    for bad in [[0u8; 6], [0xff; 6], [1, 0, 0x5e, 0, 0, 1], [3, 0, 0, 0, 0, 1]] { assert_eq!(link_mac(Some(&bad)), Err(99)); }
    for len in [0, 5, 7] { assert_eq!(link_mac(Some(&[2u8; 8][..len])), Err(22)); }
}

#[test]
fn ipv4_addresses_and_gateways() {
    for ok in [[10, 0, 0, 1], [223, 255, 255, 255], [240, 0, 0, 1], [0, 0, 0, 0]] { assert_eq!(v4_addr(ok), Ok(ok)); }
    for bad in [[224, 0, 0, 1], [239, 255, 255, 255], [255; 4]] {
        assert_eq!(v4_addr(bad), Err(22));
        assert_eq!(v4_gateway(Some(bad)), Err(22));
    }
    assert_eq!(v4_gateway(Some([0; 4])), Ok(None));
    assert_eq!(v4_gateway(Some([10, 0, 0, 2])), Ok(Some([10, 0, 0, 2])));
    let mut g = [0u8; 16];
    assert_eq!(v6_gateway(Some(g)), Err(22));
    g[0] = 0xff; g[15] = 2;
    assert_eq!(v6_gateway(Some(g)), Err(22));
    g[0] = 0xfe; g[1] = 0x80;
    assert_eq!(v6_gateway(Some(g)), Ok(Some(g)));
}

#[test]
fn netmasks() {
    for p in 0..=32u32 { assert_eq!(v4_mask((((!0u64) << (32 - p)) as u32).to_be_bytes()), Ok(p as u8)); }
    for bad in [[255, 0, 255, 0], [0, 0, 0, 1], [0, 255, 255, 255]] { assert_eq!(v4_mask(bad), Err(22)); }
}

/// What the checks let through is taken by the stack; the rest is refused
/// there too, and nothing has changed then.
#[test]
fn the_stack_refuses_and_keeps_what_it_has() {
    let (_, mut i) = stack();
    let before = i.ip_addrs().to_vec();
    for bad in [IpAddress::v4(224, 0, 0, 1), IpAddress::v4(255, 255, 255, 255), IpAddress::v6(0xff02, 0, 0, 0, 0, 0, 0, 1)] {
        assert!(!i.update_ip_addrs(|a| { a.clear(); a.push(IpCidr::new(bad, 24)).unwrap(); }));
        assert_eq!(i.ip_addrs(), &before[..]);
    }
    for bad in [[0xff; 6], [1, 0, 0, 0, 0, 0]] {
        assert!(i.set_hardware_addr(HardwareAddress::Ethernet(EthernetAddress(bad))).is_err());
        assert_eq!(i.hardware_addr(), HardwareAddress::Ethernet(EthernetAddress(MAC)));
    }
    assert!(i.set_hardware_addr(HardwareAddress::Ethernet(EthernetAddress([2, 0, 0, 0, 0, 9]))).is_ok());
}

/// Sends through a router that is no single station, and to the other address
/// family: dropped or refused, the stack goes on.
#[test]
fn sends_without_a_next_hop_are_dropped() {
    let (mut dev, mut i) = stack();
    i.routes_mut().update(|t| t.push(Route {
        cidr: IpCidr::new(IpAddress::v4(192, 0, 2, 0), 24), via_router: IpAddress::v4(224, 0, 0, 9),
        preferred_until: None, expires_at: None,
    }).unwrap());
    let mut set = SocketSet::new(vec![]);
    let mk = || udp::Socket::new(udp::PacketBuffer::new(vec![udp::PacketMetadata::EMPTY; 4], vec![0; 256]),
                                 udp::PacketBuffer::new(vec![udp::PacketMetadata::EMPTY; 4], vec![0; 256]));
    let h = set.add(mk());
    let s = set.get_mut::<udp::Socket>(h);
    s.bind(IpEndpoint::new(IpAddress::Ipv4(Ipv4Address::new(10, 0, 0, 1)), 1000)).unwrap();
    s.send_slice(b"a", IpEndpoint::new(IpAddress::v4(192, 0, 2, 7), 9)).unwrap();
    assert_eq!(s.send_slice(b"b", IpEndpoint::new(IpAddress::v6(0xfd00, 0, 0, 0, 0, 0, 0, 1), 9)), Err(udp::SendError::Unaddressable));
    for ms in 0..5 { i.poll(Instant::from_millis(ms * 2000), &mut dev, &mut set); }
    // The interface still sends and receives.
    let h2 = set.add(mk());
    let s = set.get_mut::<udp::Socket>(h2);
    s.bind(1001).unwrap();
    s.send_slice(b"c", IpEndpoint::new(IpAddress::v4(255, 255, 255, 255), 1001)).unwrap();
    for ms in 0..5 { i.poll(Instant::from_millis(20_000 + ms), &mut dev, &mut set); }
    assert!(set.get_mut::<udp::Socket>(h2).can_recv());
}
