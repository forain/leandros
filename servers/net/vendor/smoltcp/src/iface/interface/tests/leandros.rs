//! LEANDROS: tests for the LeandrOS changes to UDP demultiplexing, ICMP
//! errors and IPv4 fragmentation (see LEANDROS-PATCH.md).

use super::*;
use crate::iface::SocketHandle;
use crate::socket::{tcp, udp};

fn udp_socket(cap: usize) -> udp::Socket<'static> {
    udp::Socket::new(
        udp::PacketBuffer::new(vec![udp::PacketMetadata::EMPTY; 64], vec![0; cap]),
        udp::PacketBuffer::new(vec![udp::PacketMetadata::EMPTY; 64], vec![0; cap]),
    )
}

#[test]
fn test_udp_port_unreachable_round_trip() {
    let (mut iface, mut sockets, mut device) = setup(Medium::Ethernet);
    let mut c = udp_socket(1024);
    c.bind(4000).unwrap();
    c.set_peer(Some(IpEndpoint::new(IpAddress::Ipv4(ME), 9)));
    let c = sockets.add(c);
    sockets
        .get_mut::<udp::Socket>(c)
        .send_slice(b"x", (IpAddress::Ipv4(ME), 9))
        .unwrap();
    for i in 0..10 {
        iface.poll(Instant::from_millis(i * 10), &mut device, &mut sockets);
    }
    assert_eq!(sockets.get_mut::<udp::Socket>(c).take_error(), 111);
}

const ME: Ipv4Address = Ipv4Address([192, 168, 1, 1]);
const PEER: Ipv4Address = Ipv4Address([192, 168, 1, 2]);

/// Hand `payload` from src:sport to dst:dport to the UDP demultiplexer.
fn deliver(
    iface: &mut Interface,
    sockets: &mut SocketSet,
    src: Ipv4Address,
    sport: u16,
    dst: Ipv4Address,
    dport: u16,
    payload: &[u8],
) {
    let udp_repr = UdpRepr {
        src_port: sport,
        dst_port: dport,
    };
    let ip_repr = IpRepr::Ipv4(Ipv4Repr {
        src_addr: src,
        dst_addr: dst,
        next_header: IpProtocol::Udp,
        payload_len: udp_repr.header_len() + payload.len(),
        hop_limit: 64,
    });
    let _ = iface.inner.process_udp(
        sockets,
        PacketMeta::default(),
        ip_repr,
        udp_repr,
        false,
        payload,
        &[],
    );
}

fn count(sockets: &mut SocketSet, h: SocketHandle) -> usize {
    let s = sockets.get_mut::<udp::Socket>(h);
    let mut n = 0;
    while s.recv().is_ok() {
        n += 1;
    }
    n
}

#[test]
fn test_udp_broadcast_and_multicast_reach_every_socket() {
    let (mut iface, mut sockets, _device) = setup(Medium::Ethernet);
    let mut a = udp_socket(256);
    a.bind(5000).unwrap();
    let a = sockets.add(a);
    let mut b = udp_socket(256);
    b.bind(5000).unwrap();
    let b = sockets.add(b);
    // Bound to the unicast address: hears neither (Linux).
    let mut c = udp_socket(256);
    c.bind((IpAddress::Ipv4(ME), 5000)).unwrap();
    let c = sockets.add(c);

    deliver(&mut iface, &mut sockets, PEER, 7, Ipv4Address::BROADCAST, 5000, b"bc");
    deliver(&mut iface, &mut sockets, PEER, 7, Ipv4Address([192, 168, 1, 255]), 5000, b"bc");
    deliver(&mut iface, &mut sockets, PEER, 7, Ipv4Address([224, 0, 0, 251]), 5000, b"mc");
    assert_eq!(count(&mut sockets, a), 3);
    assert_eq!(count(&mut sockets, b), 3);
    assert_eq!(count(&mut sockets, c), 0);
}

#[test]
fn test_udp_unicast_best_match() {
    let (mut iface, mut sockets, _device) = setup(Medium::Ethernet);
    let mut old = udp_socket(256);
    old.bind(5000).unwrap();
    let old = sockets.add(old);
    let mut new = udp_socket(256);
    new.bind(5000).unwrap();
    let new = sockets.add(new);
    // Newest bound of two equal matches (Linux puts it first in the chain).
    deliver(&mut iface, &mut sockets, PEER, 7, ME, 5000, b"u");
    assert_eq!((count(&mut sockets, old), count(&mut sockets, new)), (0, 1));
    // A socket bound to the address beats the wildcard ones.
    let mut spec = udp_socket(256);
    spec.bind((IpAddress::Ipv4(ME), 5000)).unwrap();
    let spec = sockets.add(spec);
    deliver(&mut iface, &mut sockets, PEER, 7, ME, 5000, b"u");
    assert_eq!(count(&mut sockets, spec), 1);
    // A connected one beats both for its peer, and only hears its peer.
    sockets
        .get_mut::<udp::Socket>(old)
        .set_peer(Some(IpEndpoint::new(IpAddress::Ipv4(PEER), 7)));
    deliver(&mut iface, &mut sockets, PEER, 7, ME, 5000, b"u");
    deliver(&mut iface, &mut sockets, PEER, 8, ME, 5000, b"u");
    assert_eq!(count(&mut sockets, old), 1);
    assert_eq!(count(&mut sockets, spec), 1);
    assert_eq!(count(&mut sockets, new), 0);
}

#[test]
fn test_udp_reuseport_spreads_flows() {
    let (mut iface, mut sockets, _device) = setup(Medium::Ethernet);
    let mut hs = vec![];
    for _ in 0..2 {
        let mut s = udp_socket(64 * 64);
        s.set_reuseport(true);
        s.bind(5000).unwrap();
        hs.push(sockets.add(s));
    }
    for sport in 1000..1032 {
        // Twice per flow: a flow always lands on the same socket.
        deliver(&mut iface, &mut sockets, PEER, sport, ME, 5000, b"r");
        deliver(&mut iface, &mut sockets, PEER, sport, ME, 5000, b"r");
    }
    let (n0, n1) = (count(&mut sockets, hs[0]), count(&mut sockets, hs[1]));
    assert_eq!(n0 + n1, 64);
    assert!(n0 > 0 && n1 > 0, "{n0} {n1}");
    assert!(n0 % 2 == 0 && n1 % 2 == 0);
}

/// An ICMPv4 error of `ty`/`code` about a packet ME -> PEER of `proto` whose
/// payload begins with `head`, processed by the interface.
fn icmp_error(
    iface: &mut Interface,
    sockets: &mut SocketSet,
    reason: Icmpv4DstUnreachable,
    proto: IpProtocol,
    head: &[u8],
) {
    let quoted = Ipv4Repr {
        src_addr: ME,
        dst_addr: PEER,
        next_header: proto,
        payload_len: 1000, // longer than the quote, as in real errors
        hop_limit: 64,
    };
    let repr = Icmpv4Repr::DstUnreachable {
        mtu: 0,
        reason,
        header: quoted,
        data: head,
    };
    let mut bytes = vec![0u8; repr.buffer_len()];
    repr.emit(
        &mut Icmpv4Packet::new_unchecked(&mut bytes[..]),
        &ChecksumCapabilities::default(),
    );
    let outer = IpRepr::Ipv4(Ipv4Repr {
        src_addr: PEER,
        dst_addr: ME,
        next_header: IpProtocol::Icmp,
        payload_len: bytes.len(),
        hop_limit: 64,
    });
    let _ = iface.inner.process_icmpv4(sockets, outer, &bytes);
}

#[test]
fn test_udp_port_unreachable_sets_error_on_connected_socket() {
    let (mut iface, mut sockets, _device) = setup(Medium::Ethernet);
    let mut conn = udp_socket(256);
    conn.bind(5000).unwrap();
    conn.set_peer(Some(IpEndpoint::new(IpAddress::Ipv4(PEER), 9)));
    let conn = sockets.add(conn);
    let mut unconn = udp_socket(256);
    unconn.bind(5001).unwrap();
    let unconn = sockets.add(unconn);
    let head = |sport: u16| {
        let mut h = [0u8; 8];
        h[0..2].copy_from_slice(&sport.to_be_bytes());
        h[2..4].copy_from_slice(&9u16.to_be_bytes());
        h
    };
    icmp_error(&mut iface, &mut sockets, Icmpv4DstUnreachable::PortUnreachable, IpProtocol::Udp, &head(5000));
    icmp_error(&mut iface, &mut sockets, Icmpv4DstUnreachable::PortUnreachable, IpProtocol::Udp, &head(5001));
    assert_eq!(sockets.get_mut::<udp::Socket>(conn).take_error(), 111);
    assert_eq!(sockets.get_mut::<udp::Socket>(conn).take_error(), 0);
    assert_eq!(sockets.get_mut::<udp::Socket>(unconn).error(), 0);
    // Not fatal for UDP (Linux): host unreachable leaves it alone.
    icmp_error(&mut iface, &mut sockets, Icmpv4DstUnreachable::HostUnreachable, IpProtocol::Udp, &head(5000));
    assert_eq!(sockets.get_mut::<udp::Socket>(conn).error(), 0);
}

#[test]
fn test_tcp_syn_sent_ends_on_icmp_unreachable() {
    let (mut iface, mut sockets, mut device) = setup(Medium::Ethernet);
    iface.inner.neighbor_cache.fill(
        IpAddress::Ipv4(PEER),
        HardwareAddress::Ethernet(EthernetAddress([2, 0, 0, 0, 0, 2])),
        Instant::ZERO,
    );
    let mut t = tcp::Socket::new(
        tcp::SocketBuffer::new(vec![0; 1024]),
        tcp::SocketBuffer::new(vec![0; 1024]),
    );
    t.connect(iface.context(), (IpAddress::Ipv4(PEER), 80), 49500)
        .unwrap();
    let h = sockets.add(t);
    let _ = iface.socket_egress(&mut device, &mut sockets);
    // The SYN as it left: Ethernet + IPv4 (20) + TCP.
    let (rx, _tx) = device.receive(Instant::ZERO).expect("a SYN");
    let syn: std::vec::Vec<u8> = rx.consume(|f| f.to_vec());
    let tcp_head = &syn[14 + 20..14 + 20 + 8];
    // An error naming another sequence number is ignored (Linux: out of window).
    let mut wrong = [0u8; 8];
    wrong.copy_from_slice(tcp_head);
    wrong[7] ^= 0x55;
    icmp_error(&mut iface, &mut sockets, Icmpv4DstUnreachable::HostUnreachable, IpProtocol::Tcp, &wrong);
    assert_eq!(sockets.get::<tcp::Socket>(h).state(), tcp::State::SynSent);
    icmp_error(&mut iface, &mut sockets, Icmpv4DstUnreachable::HostUnreachable, IpProtocol::Tcp, tcp_head);
    let t = sockets.get::<tcp::Socket>(h);
    assert_eq!(t.state(), tcp::State::Closed);
    assert_eq!(t.error(), 113);
}

#[test]
fn test_ipv4_fragmented_broadcast_round_trip() {
    let (mut iface, mut sockets, mut device) = setup(Medium::Ethernet);
    let mut tx = udp_socket(8192);
    tx.bind(4000).unwrap();
    let tx = sockets.add(tx);
    let mut a = udp_socket(8192);
    a.bind(5000).unwrap();
    let a = sockets.add(a);
    let mut b = udp_socket(8192);
    b.bind(5000).unwrap();
    let b = sockets.add(b);
    let data: std::vec::Vec<u8> = (0..4000).map(|i| (i % 251) as u8).collect();
    sockets
        .get_mut::<udp::Socket>(tx)
        .send_slice(&data, (IpAddress::v4(192, 168, 1, 255), 5000))
        .unwrap();
    for _ in 0..4 {
        iface.poll(Instant::ZERO, &mut device, &mut sockets);
    }
    for h in [a, b] {
        let s = sockets.get_mut::<udp::Socket>(h);
        let (p, m) = s.recv().expect("reassembled datagram");
        assert_eq!(p, &data[..]);
        assert_eq!(m.local_address, Some(IpAddress::v4(192, 168, 1, 255)));
        assert_eq!(m.hop_limit, Some(64));
    }
}

#[test]
fn test_ipv4_fragment_offsets_are_multiples_of_8() {
    let (mut iface, mut sockets, mut device) = setup(Medium::Ethernet);
    let mut tx = udp_socket(8192);
    tx.bind(4000).unwrap();
    let tx = sockets.add(tx);
    let data = vec![7u8; 3000];
    sockets
        .get_mut::<udp::Socket>(tx)
        .send_slice(&data, (IpAddress::v4(192, 168, 1, 255), 5000))
        .unwrap();
    // Egress only: take the frames out before the interface reads them back.
    let _ = iface.socket_egress(&mut device, &mut sockets);
    let mut total = 0;
    let mut n = 0;
    while let Some((rx, _)) = device.receive(Instant::ZERO) {
        rx.consume(|f| {
            assert!(f.len() <= 1514);
            let ip = Ipv4Packet::new_checked(&f[14..]).unwrap();
            assert_eq!(ip.frag_offset() as usize, total);
            let len = ip.payload().len();
            if ip.more_frags() {
                assert_eq!(len % 8, 0);
            }
            assert!(!ip.dont_frag());
            total += len;
            n += 1;
        });
    }
    assert_eq!(total, 3008);
    assert_eq!(n, 3);
}

#[test]
fn test_udp_tos_and_ttl_per_datagram() {
    let (mut iface, mut sockets, mut device) = setup(Medium::Ethernet);
    let mut tx = udp_socket(8192);
    tx.bind(4000).unwrap();
    let tx = sockets.add(tx);
    let mut rx = udp_socket(8192);
    rx.bind(5000).unwrap();
    let rx = sockets.add(rx);
    for len in [100usize, 3000] {
        let mut meta = udp::UdpMetadata::from((IpAddress::v4(192, 168, 1, 255), 5000));
        meta.meta.tos = 0xb8;
        meta.hop_limit = Some(7);
        sockets
            .get_mut::<udp::Socket>(tx)
            .send_slice(&vec![1u8; len], meta)
            .unwrap();
        for _ in 0..4 {
            iface.poll(Instant::ZERO, &mut device, &mut sockets);
        }
        let (p, m) = sockets.get_mut::<udp::Socket>(rx).recv().expect("datagram");
        assert_eq!(p.len(), len);
        assert_eq!(m.tos, 0xb8);
        assert_eq!(m.hop_limit, Some(7));
    }
}

/// Hand a TCP segment from PEER to ME to the TCP demultiplexer.
fn deliver_tcp(iface: &mut Interface, sockets: &mut SocketSet, repr: &TcpRepr) {
    let mut bytes = vec![0u8; repr.buffer_len()];
    repr.emit(
        &mut TcpPacket::new_unchecked(&mut bytes),
        &IpAddress::Ipv4(PEER),
        &IpAddress::Ipv4(ME),
        &ChecksumCapabilities::default(),
    );
    let ip_repr = IpRepr::Ipv4(Ipv4Repr {
        src_addr: PEER,
        dst_addr: ME,
        next_header: IpProtocol::Tcp,
        payload_len: repr.buffer_len(),
        hop_limit: 64,
    });
    let _ = iface.inner.process_tcp(sockets, ip_repr, &bytes);
}

fn tcp_socket() -> tcp::Socket<'static> {
    tcp::Socket::new(
        tcp::SocketBuffer::new(vec![0; 1024]),
        tcp::SocketBuffer::new(vec![0; 1024]),
    )
}

/// A delayed duplicate SYN of a connection that already left LISTEN reaches
/// that connection even when a fresh LISTEN socket for the port sits in a
/// lower slot; the listener stays in LISTEN (it used to take the SYN and
/// start a second handshake for the same 4-tuple).
#[test]
fn test_tcp_dup_syn_prefers_connection_over_listener() {
    let (mut iface, mut sockets, _device) = setup(Medium::Ethernet);
    // A placeholder in slot 0, so the connection lands in slot 1.
    let mut ph = tcp_socket();
    ph.listen(81).unwrap();
    let ph = sockets.add(ph);
    let mut c = tcp_socket();
    c.listen(80).unwrap();
    let c = sockets.add(c);
    let syn = TcpRepr {
        src_port: 5000,
        dst_port: 80,
        control: TcpControl::Syn,
        seq_number: TcpSeqNumber(1000),
        ack_number: None,
        window_len: 1024,
        window_scale: None,
        max_seg_size: None,
        sack_permitted: false,
        sack_ranges: [None, None, None],
        payload: &[],
    };
    deliver_tcp(&mut iface, &mut sockets, &syn);
    assert_eq!(sockets.get::<tcp::Socket>(c).state(), tcp::State::SynReceived);
    // The listener is re-armed in the freed slot 0, below the connection.
    sockets.remove(ph);
    let mut l = tcp_socket();
    l.listen(80).unwrap();
    let l = sockets.add(l);
    // LEANDROS: handles carry a slot generation (stale-handle hardening), so the reused
    // slot is a different handle; the slot index is what Display prints.
    assert_eq!(l.to_string(), ph.to_string());
    // The same SYN again.
    deliver_tcp(&mut iface, &mut sockets, &syn);
    assert_eq!(sockets.get::<tcp::Socket>(l).state(), tcp::State::Listen);
    assert_eq!(sockets.get::<tcp::Socket>(c).state(), tcp::State::SynReceived);
}

/// Hand a datagram for `dport` (from a fixed peer) to the demultiplexer.
pub(super) fn deliver_to(iface: &mut Interface, sockets: &mut SocketSet, dport: u16, payload: &[u8]) {
    deliver(iface, sockets, PEER, 7, ME, dport, payload);
}

const ME6: Ipv6Address = Ipv6Address::new(0x2001, 0xdb8, 0, 0, 0, 0, 0, 1);
const PEER6: Ipv6Address = Ipv6Address::new(0x2001, 0xdb8, 0, 0, 0, 0, 0, 2);

/// An interface with ME6/64 and nothing in its neighbor cache.
fn setup6<'a>() -> (Interface, SocketSet<'a>, crate::tests::TestingDevice) {
    let (mut iface, sockets, device) = setup(Medium::Ethernet);
    iface.update_ip_addrs(|v| {
        v.clear();
        v.push(IpCidr::new(ME6.into(), 64)).unwrap();
    });
    (iface, sockets, device)
}

fn know(iface: &mut Interface, a: Ipv6Address, now: Instant) {
    let mac = HardwareAddress::Ethernet(EthernetAddress([2, 0, 0, 0, 0, a.0[15]]));
    iface.inner.neighbor_cache.fill(a.into(), mac, now);
}

#[test]
fn test_tcp_syn_sent_ends_on_icmpv6_error() {
    let quoted = Ipv6Repr {
        src_addr: ME6,
        dst_addr: PEER6,
        next_header: IpProtocol::Tcp,
        payload_len: 1000,
        hop_limit: 64,
    };
    type Make = for<'a> fn(Ipv6Repr, &'a [u8]) -> Icmpv6Repr<'a>;
    let cases: [(Make, u8); 4] = [
        (|header, data| Icmpv6Repr::DstUnreachable { reason: Icmpv6DstUnreachable::NoRoute, header, data }, 101),
        (|header, data| Icmpv6Repr::DstUnreachable { reason: Icmpv6DstUnreachable::AddrUnreachable, header, data }, 113),
        (|header, data| Icmpv6Repr::DstUnreachable { reason: Icmpv6DstUnreachable::PortUnreachable, header, data }, 111),
        (|header, data| Icmpv6Repr::TimeExceeded { reason: Icmpv6TimeExceeded::HopLimitExceeded, header, data }, 113),
    ];
    for (make, errno) in cases {
        let (mut iface, mut sockets, mut device) = setup6();
        know(&mut iface, PEER6, Instant::ZERO);
        let mut t = tcp_socket();
        t.connect(iface.context(), (IpAddress::Ipv6(PEER6), 80), 49500).unwrap();
        let h = sockets.add(t);
        let _ = iface.socket_egress(&mut device, &mut sockets);
        let (rx, _tx) = device.receive(Instant::ZERO).expect("a SYN");
        let syn: std::vec::Vec<u8> = rx.consume(|f| f.to_vec());
        let head = &syn[14 + 40..14 + 40 + 8];
        let mut wrong = [0u8; 8];
        wrong.copy_from_slice(head);
        wrong[7] ^= 0x55;
        for (data, state, error) in [(&wrong[..], tcp::State::SynSent, 0), (head, tcp::State::Closed, errno)] {
            let repr = make(quoted, data);
            let mut bytes = vec![0u8; repr.buffer_len()];
            repr.emit(
                &PEER6.into(),
                &ME6.into(),
                &mut Icmpv6Packet::new_unchecked(&mut bytes[..]),
                &ChecksumCapabilities::default(),
            );
            let outer = IpRepr::Ipv6(Ipv6Repr {
                src_addr: PEER6,
                dst_addr: ME6,
                next_header: IpProtocol::Icmpv6,
                payload_len: bytes.len(),
                hop_limit: 64,
            });
            let _ = iface.inner.process_icmpv6(&mut sockets, outer, &bytes);
            let t = sockets.get::<tcp::Socket>(h);
            assert_eq!((t.state(), t.error()), (state, error));
        }
    }
}

/// An Ethernet device that keeps what was sent and receives nothing.
#[derive(Default)]
struct Wire(std::vec::Vec<std::vec::Vec<u8>>);
struct WireTx<'a>(&'a mut Wire);

impl crate::phy::TxToken for WireTx<'_> {
    fn consume<R, F: FnOnce(&mut [u8]) -> R>(self, len: usize, f: F) -> R {
        let mut b = vec![0; len];
        let r = f(&mut b);
        self.0 .0.push(b);
        r
    }
}

impl Device for Wire {
    type RxToken<'a> = crate::tests::RxToken;
    type TxToken<'a> = WireTx<'a>;

    fn capabilities(&self) -> DeviceCapabilities {
        DeviceCapabilities {
            medium: Medium::Ethernet,
            max_transmission_unit: 1514,
            ..DeviceCapabilities::default()
        }
    }
    fn receive(&mut self, _: Instant) -> Option<(Self::RxToken<'_>, Self::TxToken<'_>)> {
        None
    }
    fn transmit(&mut self, _: Instant) -> Option<Self::TxToken<'_>> {
        Some(WireTx(self))
    }
}

/// What a poll every 100 ms sent from `from` to `to` (ms), as (time, frame).
fn run(iface: &mut Interface, sockets: &mut SocketSet, from: i64, to: i64) -> std::vec::Vec<(i64, std::vec::Vec<u8>)> {
    let mut out = vec![];
    let mut t = from;
    while t < to {
        let mut wire = Wire::default();
        let _ = iface.poll(Instant::from_millis(t), &mut wire, sockets);
        out.extend(wire.0.into_iter().map(|f| (t, f)));
        t += 100;
    }
    out
}

/// The target and the Ethernet destination of a frame that is a Neighbor Solicitation.
fn solicited(f: &[u8]) -> Option<(Ipv6Address, [u8; 6])> {
    (f.len() >= 78 && f[12..14] == [0x86, 0xdd] && f[20] == 58 && f[54] == 135)
        .then(|| (Ipv6Address::from_bytes(&f[62..78]), f[..6].try_into().unwrap()))
}

fn connect(iface: &mut Interface, sockets: &mut SocketSet, to: impl Into<IpAddress>, port: u16) -> SocketHandle {
    let mut t = tcp_socket();
    t.connect(iface.context(), (to.into(), 80), port).unwrap();
    sockets.add(t)
}

fn state(sockets: &SocketSet, h: SocketHandle) -> (tcp::State, u8) {
    let t = sockets.get::<tcp::Socket>(h);
    (t.state(), t.error())
}

/// Every attempt through a next hop that does not answer ends with
/// EHOSTUNREACH after three requests a second apart; the others go on.
#[test]
fn test_tcp_connect_fails_with_its_neighbor() {
    const ROUTER6: Ipv6Address = Ipv6Address::new(0xfe80, 0, 0, 0, 0, 0, 0, 7);
    const FAR6: Ipv6Address = Ipv6Address::new(0x2001, 0xdb8, 9, 0, 0, 0, 0, 1);
    let (mut iface, mut sockets, _) = setup6();
    iface.update_ip_addrs(|v| {
        v.push(IpCidr::new(Ipv6Address::new(0xfe80, 0, 0, 0, 0, 0, 0, 1).into(), 64)).unwrap();
        v.push(IpCidr::new(IpAddress::Ipv4(ME), 24)).unwrap();
    });
    iface.routes_mut().add_default_ipv6_route(ROUTER6).unwrap();
    know(&mut iface, PEER6, Instant::ZERO);
    let a = connect(&mut iface, &mut sockets, FAR6, 49500);
    let b = connect(&mut iface, &mut sockets, FAR6, 49501);
    let v4 = connect(&mut iface, &mut sockets, PEER, 49502);
    let alive = connect(&mut iface, &mut sockets, PEER6, 49503);

    let sent = run(&mut iface, &mut sockets, 0, 2900);
    let asked: std::vec::Vec<i64> = sent.iter().filter(|(_, f)| solicited(f).is_some_and(|s| s.0 == ROUTER6)).map(|x| x.0).collect();
    assert_eq!(asked, [0, 1000, 2000]);
    // The other neighbors were asked for and written to at once.
    let arp: std::vec::Vec<i64> = sent.iter().filter(|(_, f)| f[12..14] == [8, 6]).map(|x| x.0).collect();
    assert_eq!(arp, [0, 1000, 2000]);
    assert!(sent.iter().any(|(t, f)| *t == 0 && f[12..14] == [0x86, 0xdd] && f[20] == 6));
    for h in [a, b, v4, alive] {
        assert_eq!(state(&sockets, h), (tcp::State::SynSent, 0));
    }
    assert!(!iface.neighbor_dead(ROUTER6.into()));

    run(&mut iface, &mut sockets, 2900, 3200);
    for h in [a, b, v4] {
        assert_eq!(state(&sockets, h), (tcp::State::Closed, 113));
    }
    assert_eq!(state(&sockets, alive), (tcp::State::SynSent, 0));
    assert!(iface.neighbor_dead(ROUTER6.into()));
    iface.neighbor_heard(ROUTER6.into());
    assert!(!iface.neighbor_dead(ROUTER6.into()));
}

/// An IPv6 entry past its lifetime is used while its neighbor is asked, at
/// the address it had; without an answer it goes.
#[test]
fn test_stale_ipv6_neighbor_used_while_refreshing() {
    let (mut iface, mut sockets, _) = setup6();
    know(&mut iface, PEER6, Instant::ZERO);
    let mac = [2, 0, 0, 0, 0, 2];
    let u = sockets.add(udp_socket(4096));
    let send = |sockets: &mut SocketSet| {
        let s = sockets.get_mut::<udp::Socket>(u);
        if !s.is_open() { s.bind(4000).unwrap(); }
        s.send_slice(b"x", (IpAddress::Ipv6(PEER6), 9)).unwrap();
    };
    let is_udp = |f: &[u8]| f[20] == 17;
    let mut all = vec![];
    for i in 0..5 {
        send(&mut sockets);
        let t = 60_500 + i * 1000;
        all.extend(run(&mut iface, &mut sockets, t, t + 1000));
    }
    let at = |want_udp: bool| -> std::vec::Vec<(i64, [u8; 6])> {
        all.iter().filter(|(_, f)| if want_udp { is_udp(f) } else { solicited(f).is_some() })
            .map(|(t, f)| (*t, f[..6].try_into().unwrap())).collect()
    };
    assert_eq!(at(true)[..3], [(60_500, mac), (61_500, mac), (62_500, mac)]);
    assert_eq!(at(true).len(), 3);
    // Three to the neighbor itself, then the question goes to all.
    assert_eq!(at(false)[..3], [(60_500, mac), (61_500, mac), (62_500, mac)]);
    assert_eq!(at(false)[3].1[..2], [0x33, 0x33]);
}

/// An open connection outlives a time without a default route (the router's lifetime was over and it was heard again
/// minutes later): what was written meanwhile goes out when the route is back.
#[test]
fn test_tcp_survives_a_time_without_default_route() {
    const ROUTER6: Ipv6Address = Ipv6Address::new(0xfe80, 0, 0, 0, 0, 0, 0, 7);
    const FAR6: Ipv6Address = Ipv6Address::new(0x2001, 0xdb8, 9, 0, 0, 0, 0, 1);
    let (mut iface, mut sockets, _) = setup6();
    iface.routes_mut().add_default_ipv6_route(ROUTER6).unwrap();
    know(&mut iface, ROUTER6, Instant::ZERO);
    let h = connect(&mut iface, &mut sockets, FAR6, 49500);
    let is_tcp = |f: &[u8]| f[12..14] == [0x86, 0xdd] && f[20] == 6;
    let sent = run(&mut iface, &mut sockets, 0, 200);
    let syn = &sent.iter().find(|(_, f)| is_tcp(f)).expect("a SYN").1;
    let iss = i32::from_be_bytes(syn[58..62].try_into().unwrap());
    let repr = TcpRepr {
        src_port: 80,
        dst_port: 49500,
        control: TcpControl::Syn,
        seq_number: TcpSeqNumber(1000),
        ack_number: Some(TcpSeqNumber(iss.wrapping_add(1))),
        window_len: 1024,
        window_scale: None,
        max_seg_size: None,
        sack_permitted: false,
        sack_ranges: [None, None, None],
        payload: &[],
    };
    let mut bytes = vec![0u8; repr.buffer_len()];
    repr.emit(&mut TcpPacket::new_unchecked(&mut bytes), &FAR6.into(), &ME6.into(), &ChecksumCapabilities::default());
    let ip = IpRepr::Ipv6(Ipv6Repr {
        src_addr: FAR6,
        dst_addr: ME6,
        next_header: IpProtocol::Tcp,
        payload_len: bytes.len(),
        hop_limit: 64,
    });
    let _ = iface.inner.process_tcp(&mut sockets, ip, &bytes);
    assert_eq!(state(&sockets, h), (tcp::State::Established, 0));
    run(&mut iface, &mut sockets, 200, 1000);

    iface.routes_mut().remove_default_ipv6_route();
    sockets.get_mut::<tcp::Socket>(h).send_slice(b"later").unwrap();
    let sent = run(&mut iface, &mut sockets, 1000, 400_000);
    assert!(!sent.iter().any(|(_, f)| is_tcp(f)));
    assert_eq!(state(&sockets, h), (tcp::State::Established, 0));

    iface.routes_mut().add_default_ipv6_route(ROUTER6).unwrap();
    know(&mut iface, ROUTER6, Instant::from_millis(400_000));
    let sent = run(&mut iface, &mut sockets, 400_000, 402_000);
    assert!(sent.iter().any(|(_, f)| is_tcp(f) && f.ends_with(b"later")));
}
