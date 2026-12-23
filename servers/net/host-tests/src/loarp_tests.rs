//! First datagrams on a loopback stack: no neighbour discovery, so no waiting.
//!
//! The loopback interface has an Ethernet medium. It used to ask itself by ARP for every 127.x.y.z
//! address; smoltcp sends one request a second and lets a socket wait a second for the answer, so the
//! first packet to a second loopback address was up to two seconds late. It showed with loopback
//! shards, where TCP no longer warms the neighbour cache of `lo` (nettest `raw_close_delivers`).

use std::collections::VecDeque;

use smoltcp::iface::{Config, Interface, SocketSet};
use smoltcp::phy::{ChecksumCapabilities, Device, DeviceCapabilities, Medium, RxToken, TxToken};
use smoltcp::socket::{icmp, udp};
use smoltcp::time::{Duration, Instant};
use smoltcp::wire::{EthernetAddress, HardwareAddress, IpAddress, IpCidr, IpEndpoint};

/// A device that receives every frame it sent, in order, and counts the ARP frames.
#[derive(Default)]
struct Lo { q: VecDeque<Vec<u8>>, arp: usize }
struct Rx(Vec<u8>);
struct Tx<'a>(&'a mut Lo);

impl RxToken for Rx {
    fn consume<R, F: FnOnce(&mut [u8]) -> R>(mut self, f: F) -> R { f(&mut self.0) }
}
impl TxToken for Tx<'_> {
    fn consume<R, F: FnOnce(&mut [u8]) -> R>(self, len: usize, f: F) -> R {
        let mut b = vec![0u8; len];
        let r = f(&mut b);
        self.0.arp += (b[12..14] == [0x08, 0x06]) as usize;
        self.0.q.push_back(b);
        r
    }
}
impl Device for Lo {
    type RxToken<'a> = Rx;
    type TxToken<'a> = Tx<'a>;
    fn receive(&mut self, _t: Instant) -> Option<(Rx, Tx<'_>)> {
        let f = self.q.pop_front()?;
        Some((Rx(f), Tx(self)))
    }
    fn transmit(&mut self, _t: Instant) -> Option<Tx<'_>> { Some(Tx(self)) }
    fn capabilities(&self) -> DeviceCapabilities {
        let mut c = DeviceCapabilities::default();
        c.medium = Medium::Ethernet;
        c.max_transmission_unit = 65535;
        c.checksum = ChecksumCapabilities::ignored();
        c
    }
}

fn lo(medium_ip: IpCidr) -> (Interface, Lo, SocketSet<'static>) {
    let mut dev = Lo::default();
    let mac = HardwareAddress::Ethernet(EthernetAddress([2, 0, 0, 0, 0, 1]));
    let mut iface = Interface::new(Config::new(mac), &mut dev, Instant::from_millis(0));
    iface.update_ip_addrs(|a| a.push(medium_ip).unwrap());
    (iface, dev, SocketSet::new(vec![]))
}

fn udp_sock(port: u16) -> udp::Socket<'static> {
    let b = || udp::PacketBuffer::new(vec![udp::PacketMetadata::EMPTY; 4], vec![0; 1024]);
    let mut s = udp::Socket::new(b(), b());
    s.bind(port).unwrap();
    s
}

/// Poll as the daemon does, at each deadline the interface names, until `done`; the time it took.
fn run(iface: &mut Interface, dev: &mut Lo, set: &mut SocketSet<'static>, now: &mut Instant,
       mut done: impl FnMut(&mut SocketSet<'static>) -> bool) -> Option<Duration> {
    let t0 = *now;
    for _ in 0..20 {
        iface.poll(*now, dev, set);
        if done(set) { return Some(*now - t0); }
        *now += iface.poll_delay(*now, set)?;
    }
    None
}

#[test]
fn first_echo_after_udp_to_another_loopback_address_is_immediate() {
    let (mut iface, mut dev, mut set) = lo(IpCidr::new(IpAddress::v4(127, 0, 0, 1), 8));
    let mut now = Instant::from_millis(5_000);
    let srv = set.add(udp_sock(7));
    let cli = set.add(udp_sock(8));
    set.get_mut::<udp::Socket>(cli).send_slice(b"hi", IpEndpoint::new(IpAddress::v4(127, 0, 0, 5), 7)).unwrap();
    let t = run(&mut iface, &mut dev, &mut set, &mut now, |s| s.get_mut::<udp::Socket>(srv).can_recv());
    assert_eq!(t, Some(Duration::ZERO), "udp to 127.0.0.5");

    let b = || icmp::PacketBuffer::new(vec![icmp::PacketMetadata::EMPTY; 4], vec![0; 1024]);
    let mut raw = icmp::Socket::new(b(), b());
    raw.bind(icmp::Endpoint::Raw).unwrap();
    // Echo request, ident 0x1234, sequence 1.
    let mut echo = [8u8, 0, 0, 0, 0x12, 0x34, 0, 1];
    let sum = !(0x0800u16 + 0x1234 + 1);
    echo[2..4].copy_from_slice(&sum.to_be_bytes());
    raw.send_slice(&echo, IpAddress::v4(127, 0, 0, 1)).unwrap();
    let raw = set.add(raw);
    let t = run(&mut iface, &mut dev, &mut set, &mut now, |s| {
        let r = s.get_mut::<icmp::Socket>(raw);
        while r.can_recv() { if r.recv().unwrap().0[0] == 0 { return true; } }
        false
    });
    assert_eq!(t, Some(Duration::ZERO), "echo to 127.0.0.1");
    assert_eq!(dev.arp, 0, "lo asks nobody for its own addresses");
}

/// Off the loopback block nothing changes: a neighbour on the link is still asked for.
#[test]
fn other_addresses_are_still_resolved() {
    let (mut iface, mut dev, mut set) = lo(IpCidr::new(IpAddress::v4(10, 0, 0, 1), 24));
    let cli = set.add(udp_sock(8));
    set.get_mut::<udp::Socket>(cli).send_slice(b"hi", IpEndpoint::new(IpAddress::v4(10, 0, 0, 2), 7)).unwrap();
    iface.poll(Instant::from_millis(5_000), &mut dev, &mut set);
    assert_eq!(dev.arp, 1);
}
