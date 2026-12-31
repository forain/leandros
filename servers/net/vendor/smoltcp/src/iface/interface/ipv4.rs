use super::*;

#[cfg(feature = "socket-dhcpv4")]
use crate::socket::dhcpv4;
#[cfg(feature = "socket-icmp")]
use crate::socket::icmp;
#[cfg(feature = "socket-tcp")]
use crate::socket::tcp;
#[cfg(feature = "socket-udp")]
use crate::socket::udp;

use crate::phy::{Medium, TxToken};
use crate::time::Instant;
use crate::wire::*;

impl InterfaceInner {
    pub(super) fn process_ipv4<'a>(
        &mut self,
        sockets: &mut SocketSet,
        meta: PacketMeta,
        ipv4_packet: &Ipv4Packet<&'a [u8]>,
        frag: &'a mut FragmentsBuffer,
    ) -> Option<Packet<'a>> {
        self.stats.count_ip(false, IpStat::InReceives);
        let ipv4_repr = check!(Ipv4Repr::parse(ipv4_packet, &self.caps.checksum), self, false, InHdrErrors);
        // LEANDROS: the TOS byte, for IP_RECVTOS (see udp::Socket::process).
        self.rx_tos = (ipv4_packet.dscp() << 2) | ipv4_packet.ecn();
        if !self.is_unicast_v4(ipv4_repr.src_addr) && !ipv4_repr.src_addr.is_unspecified() {
            // Discard packets with non-unicast source addresses but allow unspecified
            net_debug!("non-unicast or unspecified source address");
            self.stats.count_ip(false, IpStat::InAddrErrors);
            return None;
        }

        #[cfg(feature = "proto-ipv4-fragmentation")]
        let ip_payload = {
            if ipv4_packet.more_frags() || ipv4_packet.frag_offset() != 0 {
                let key = FragKey::Ipv4(ipv4_packet.get_key());

                self.stats.count_ip(false, IpStat::ReasmReqds);
                let expires_at = self.now + frag.reassembly_timeout;
                let f = match frag.assembler.get_fair(&key, expires_at, FragKey::same_source) {
                    Ok(f) => f,
                    Err(_) => {
                        net_debug!("No available packet assembler for fragmented packet");
                        self.stats.count_ip(false, IpStat::ReasmFails);
                        return None;
                    }
                };

                let last = !ipv4_packet.more_frags();
                let mut data = ipv4_packet.payload();
                if !last {
                    // LEANDROS: all but the last carry a multiple of 8 bytes.
                    data = &data[..data.len() & !7];
                }
                if let Err(e) = f.add_fragment(
                    data,
                    ipv4_packet.frag_offset() as usize,
                    last,
                    crate::iface::fragmentation::MAX_IPV4_REASSEMBLED,
                ) {
                    net_debug!("fragmentation error: {:?}", e);
                    // LEANDROS: the whole datagram goes (Linux ip_frag_queue
                    // kills the queue), not just this fragment.
                    f.reset();
                    self.stats.count_ip(false, IpStat::ReasmFails);
                    return None;
                }

                // NOTE: according to the standard, the total length needs to be
                // recomputed, as well as the checksum. However, we don't really use
                // the IPv4 header after the packet is reassembled.
                match f.assemble() {
                    Some(payload) => {
                        self.stats.count_ip(false, IpStat::ReasmOks);
                        payload
                    }
                    None => return None,
                }
            } else {
                ipv4_packet.payload()
            }
        };

        #[cfg(not(feature = "proto-ipv4-fragmentation"))]
        let ip_payload = ipv4_packet.payload();

        let ip_repr = IpRepr::Ipv4(ipv4_repr);

        #[cfg(feature = "socket-raw")]
        let handled_by_raw_socket = self.raw_socket_filter(sockets, &ip_repr, ip_payload);
        #[cfg(not(feature = "socket-raw"))]
        let handled_by_raw_socket = false;

        #[cfg(feature = "socket-dhcpv4")]
        {
            if ipv4_repr.next_header == IpProtocol::Udp
                && matches!(self.caps.medium, Medium::Ethernet)
            {
                let udp_packet = check!(UdpPacket::new_checked(ip_payload));
                if let Some((hid, dhcp_socket)) = sockets
                    .kind_at(Kind::Dhcp, 0)
                    .and_then(|h| sockets.typed_at::<dhcpv4::Socket>(h).map(|s| (h, s)))
                {
                    // First check for source and dest ports, then do `UdpRepr::parse` if they match.
                    // This way we avoid validating the UDP checksum twice for all non-DHCP UDP packets (one here, one in `process_udp`)
                    if udp_packet.src_port() == dhcp_socket.server_port
                        && udp_packet.dst_port() == dhcp_socket.client_port
                    {
                        let (src_addr, dst_addr) = (ip_repr.src_addr(), ip_repr.dst_addr());
                        let udp_repr = check!(UdpRepr::parse(
                            &udp_packet,
                            &src_addr,
                            &dst_addr,
                            &self.caps.checksum
                        ));
                        let udp_payload = udp_packet.payload();

                        dhcp_socket.process(self, &ipv4_repr, &udp_repr, udp_payload);
                        self.hits.push(hid);
                        return None;
                    }
                }
            }
        }

        if !self.has_ip_addr(ipv4_repr.dst_addr)
            && !self.has_multicast_group(ipv4_repr.dst_addr)
            && !self.is_broadcast_v4(ipv4_repr.dst_addr)
        {
            // Ignore IP packets not directed at us, or broadcast, or any of the multicast groups.
            // If AnyIP is enabled, also check if the packet is routed locally.
            if !self.any_ip
                || !ipv4_repr.dst_addr.is_unicast()
                || self
                    .routes
                    .lookup(&IpAddress::Ipv4(ipv4_repr.dst_addr), self.now)
                    .map_or(true, |router_addr| !self.has_ip_addr(router_addr))
            {
                self.stats.count_ip(false, IpStat::InAddrErrors);
                return None;
            }
        }
        self.stats.count_ip(false, IpStat::InDelivers);

        match ipv4_repr.next_header {
            IpProtocol::Icmp => self.process_icmpv4(sockets, ip_repr, ip_payload),

            #[cfg(feature = "proto-igmp")]
            IpProtocol::Igmp => self.process_igmp(ipv4_repr, ip_payload),

            #[cfg(any(feature = "socket-udp", feature = "socket-dns"))]
            IpProtocol::Udp => {
                let udp_packet = check!(UdpPacket::new_checked(ip_payload), self, false, UdpInErrors);
                let udp_repr = check!(UdpRepr::parse(
                    &udp_packet,
                    &ipv4_repr.src_addr.into(),
                    &ipv4_repr.dst_addr.into(),
                    &self.checksum_caps(),
                ), self, false, UdpInErrors);

                self.process_udp(
                    sockets,
                    meta,
                    ip_repr,
                    udp_repr,
                    handled_by_raw_socket,
                    udp_packet.payload(),
                    ip_payload,
                )
            }

            #[cfg(feature = "socket-tcp")]
            IpProtocol::Tcp => self.process_tcp(sockets, ip_repr, ip_payload),

            _ if handled_by_raw_socket => None,

            _ => {
                self.stats.count_ip(false, IpStat::InUnknownProtos);
                // Send back as much of the original payload as we can.
                let payload_len =
                    icmp_reply_payload_len(ip_payload.len(), IPV4_MIN_MTU, ipv4_repr.buffer_len());
                let icmp_reply_repr = Icmpv4Repr::DstUnreachable {
                    mtu: 0,
                    reason: Icmpv4DstUnreachable::ProtoUnreachable,
                    header: ipv4_repr,
                    data: &ip_payload[0..payload_len],
                };
                self.icmpv4_reply(ipv4_repr, icmp_reply_repr)
            }
        }
    }

    #[cfg(feature = "medium-ethernet")]
    pub(super) fn process_arp<'frame>(
        &mut self,
        timestamp: Instant,
        eth_frame: &EthernetFrame<&'frame [u8]>,
    ) -> Option<EthernetPacket<'frame>> {
        let arp_packet = check!(ArpPacket::new_checked(eth_frame.payload()));
        let arp_repr = check!(ArpRepr::parse(&arp_packet));

        match arp_repr {
            ArpRepr::EthernetIpv4 {
                operation,
                source_hardware_addr,
                source_protocol_addr,
                target_protocol_addr,
                ..
            } => {
                // Only process ARP packets for us.
                if !self.has_ip_addr(target_protocol_addr) {
                    return None;
                }

                // Only process REQUEST and RESPONSE.
                if let ArpOperation::Unknown(_) = operation {
                    net_debug!("arp: unknown operation code");
                    return None;
                }

                // Discard packets with non-unicast source addresses.
                if !source_protocol_addr.is_unicast() || !source_hardware_addr.is_unicast() {
                    net_debug!("arp: non-unicast source address");
                    return None;
                }

                // LEANDROS: a neighbour is also what a route without a router leads to (`Route::ON_LINK`). One in a subnet of
                // ours stays a neighbour when our own packets to it take a more exact route through a router.
                let source = IpAddress::Ipv4(source_protocol_addr);
                if !self.ip_addrs.iter().any(|c| c.contains_addr(&source)) && self.route(&source, self.now) != Some(source) {
                    net_debug!("arp: source IP address not in same network as us");
                    return None;
                }

                // Fill the ARP cache from any ARP packet aimed at us (both request or response).
                // We fill from requests too because if someone is requesting our address they
                // are probably going to talk to us, so we avoid having to request their address
                // when we later reply to them.
                // LEANDROS: a reply nobody asked for adds no entry, it only
                // updates one (Linux arp_process with arp_accept 0).
                let wanted = operation == ArpOperation::Request
                    || self
                        .neighbor_cache
                        .expects(&source_protocol_addr.into(), timestamp);
                if wanted
                    && self.neighbor_cache.fill(
                        source_protocol_addr.into(),
                        source_hardware_addr.into(),
                        timestamp,
                    )
                {
                    self.epoch = self.epoch.wrapping_add(1);
                }

                if operation == ArpOperation::Request {
                    let src_hardware_addr = self.hardware_addr.ethernet_or_panic();

                    Some(EthernetPacket::Arp(ArpRepr::EthernetIpv4 {
                        operation: ArpOperation::Reply,
                        source_hardware_addr: src_hardware_addr,
                        source_protocol_addr: target_protocol_addr,
                        target_hardware_addr: source_hardware_addr,
                        target_protocol_addr: source_protocol_addr,
                    }))
                } else {
                    None
                }
            }
        }
    }

    pub(super) fn process_icmpv4<'frame>(
        &mut self,
        _sockets: &mut SocketSet,
        ip_repr: IpRepr,
        ip_payload: &'frame [u8],
    ) -> Option<Packet<'frame>> {
        self.stats.count_ip(false, IpStat::IcmpInMsgs);
        let icmp_packet = check!(Icmpv4Packet::new_checked(ip_payload), self, false, IcmpInErrors);
        let icmp_repr = check!(Icmpv4Repr::parse(&icmp_packet, &self.caps.checksum), self, false, IcmpInErrors);

        #[cfg(feature = "socket-icmp")]
        let mut handled_by_icmp_socket = false;

        #[cfg(all(feature = "socket-icmp", feature = "proto-ipv4"))]
        let mut k = 0;
        while let Some(hid) = _sockets.kind_at(Kind::Icmp, k) {
            k += 1;
            let Some(icmp_socket) = _sockets.typed_at::<icmp::Socket>(hid) else { continue };
            if icmp_socket.accepts(self, &ip_repr, &icmp_repr.into()) {
                icmp_socket.process(self, &ip_repr, &icmp_repr.into());
                self.hits.push(hid);
                handled_by_icmp_socket = true;
            }
        }

        match icmp_repr {
            // Respond to echo requests.
            #[cfg(feature = "proto-ipv4")]
            Icmpv4Repr::EchoRequest {
                ident,
                seq_no,
                data,
            } => {
                let icmp_reply_repr = Icmpv4Repr::EchoReply {
                    ident,
                    seq_no,
                    data,
                };
                match ip_repr {
                    IpRepr::Ipv4(ipv4_repr) => self.icmpv4_reply(ipv4_repr, icmp_reply_repr),
                    #[allow(unreachable_patterns)]
                    _ => unreachable!(),
                }
            }

            // Ignore any echo replies.
            Icmpv4Repr::EchoReply { .. } => None,

            // LEANDROS: errors about a datagram or segment we sent reach the
            // socket that sent it (see `icmpv4_error`).
            Icmpv4Repr::DstUnreachable {
                reason,
                mtu,
                header,
                data,
            } => {
                let code: u8 = reason.into();
                let src = ip_repr.src_addr();
                if code == 4 {
                    self.icmpv4_error_q(_sockets, 90, 3, 4, mtu as u32, src, &header, data);
                    crate::pmtu::update(self.pmtu_scope, crate::pmtu::v4(header.dst_addr.0), mtu, crate::pmtu::MIN_PMTU, self.now.total_millis() as u64);
                }
                // Linux icmp_err_convert: (errno, fatal). Code 4 (fragmentation
                // needed) is path-MTU discovery, which a socket never sees.
                const TABLE: [(u8, bool); 16] = [
                    (101, false), // net unreachable: ENETUNREACH
                    (113, false), // host unreachable: EHOSTUNREACH
                    (92, true),   // protocol unreachable: ENOPROTOOPT
                    (111, true),  // port unreachable: ECONNREFUSED
                    (90, false),  // fragmentation needed: EMSGSIZE
                    (95, false),  // source route failed: EOPNOTSUPP
                    (101, true),  // net unknown: ENETUNREACH
                    (112, true),  // host unknown: EHOSTDOWN
                    (64, true),   // host isolated: ENONET
                    (101, true),  // net prohibited: ENETUNREACH
                    (113, true),  // host prohibited: EHOSTUNREACH
                    (101, false), // net unreachable for TOS: ENETUNREACH
                    (113, false), // host unreachable for TOS: EHOSTUNREACH
                    (113, true),  // communication prohibited: EHOSTUNREACH
                    (113, true),  // host precedence violation: EHOSTUNREACH
                    (113, true),  // precedence cutoff: EHOSTUNREACH
                ];
                if let Some(&(errno, fatal)) = TABLE.get(code as usize) {
                    if code != 4 {
                        self.icmpv4_error_q(_sockets, errno, 3, code, 0, src, &header, data);
                        self.icmpv4_error(_sockets, errno, fatal, &header, data);
                    }
                }
                None
            }
            Icmpv4Repr::TimeExceeded { header, data, reason, .. } => {
                self.icmpv4_error_q(_sockets, 113, 11, reason.into(), 0, ip_repr.src_addr(), &header, data);
                // EHOSTUNREACH, not fatal (Linux): only a connection attempt
                // ends on it.
                self.icmpv4_error(_sockets, 113, false, &header, data);
                None
            }

            // Don't report an error if a packet with unknown type
            // has been handled by an ICMP socket
            // (LEANDROS: Icmpv4Repr has no other variants left.)
            #[cfg(feature = "socket-icmp")]
            #[allow(unreachable_patterns)]
            _ if handled_by_icmp_socket => None,

            // FIXME: do something correct here?
            #[allow(unreachable_patterns)]
            _ => None,
        }
    }

    /// LEANDROS: hand an ICMP error (`errno`; `fatal` per Linux's
    /// icmp_err_convert) about the datagram or segment quoted in `header` +
    /// `data` to the socket that sent it. A connected UDP socket whose peer
    /// it names gets a fatal one as its pending error (Linux __udp4_lib_err
    /// without IP_RECVERR; unconnected sockets never see one). A TCP socket
    /// whose SYN it names ends its connection attempt with it
    /// (tcp_v4_err in SYN-SENT).
    #[allow(unused_variables)]
    fn icmpv4_error(
        &mut self,
        sockets: &mut SocketSet,
        errno: u8,
        fatal: bool,
        header: &Ipv4Repr,
        data: &[u8],
    ) {
        if data.len() < 8 {
            return;
        }
        let sport = u16::from_be_bytes([data[0], data[1]]);
        let dport = u16::from_be_bytes([data[2], data[3]]);
        let local = IpEndpoint::new(IpAddress::Ipv4(header.src_addr), sport);
        let remote = IpEndpoint::new(IpAddress::Ipv4(header.dst_addr), dport);
        match header.next_header {
            #[cfg(feature = "socket-udp")]
            IpProtocol::Udp if fatal => {
                for (hid, u) in sockets.typed_mut::<udp::Socket>() {
                    let ep = u.endpoint();
                    if ep.port == sport
                        && ep.addr.map_or(true, |a| a == local.addr)
                        && u.peer() == Some(remote)
                    {
                        u.set_error(errno);
                self.hits.push(hid);
                    }
                }
            }
            #[cfg(feature = "socket-tcp")]
            IpProtocol::Tcp => {
                let seq = TcpSeqNumber(i32::from_be_bytes([data[4], data[5], data[6], data[7]]));
                for (hid, t) in sockets.typed_mut::<tcp::Socket>() {
                    if t.process_icmp_error(local, remote, seq, errno) {
                        self.hits.push(hid);
                        break;
                    }
                }
            }
            _ => {}
        }
    }

    /// LEANDROS: IP_RECVERR: queue the ICMP error on every UDP socket with
    /// the flag whose flow it quotes (Linux __udp4_lib_err -> ip_icmp_error)
    /// and arm its pending error (sk_err) for any ICMP error, fatal or not.
    #[cfg(feature = "socket-udp")]
    fn icmpv4_error_q(
        &mut self,
        sockets: &mut SocketSet,
        errno: u8,
        ty: u8,
        code: u8,
        info: u32,
        offender: IpAddress,
        header: &Ipv4Repr,
        data: &[u8],
    ) {
        if data.len() < 8 || header.next_header != IpProtocol::Udp {
            return;
        }
        let sport = u16::from_be_bytes([data[0], data[1]]);
        let dport = u16::from_be_bytes([data[2], data[3]]);
        let local = IpAddress::Ipv4(header.src_addr);
        let remote = IpEndpoint::new(IpAddress::Ipv4(header.dst_addr), dport);
        for (hid, u) in sockets.typed_mut::<udp::Socket>() {
            let ep = u.endpoint();
            if u.recverr()
                && ep.port == sport
                && ep.addr.map_or(true, |a| a == local)
                && u.peer().map_or(true, |p| p == remote)
            {
                u.push_err(udp::ErrEntry {
                    errno,
                    origin: 2,
                    ty,
                    code,
                    info,
                    offender,
                    dst: remote,
                    payload: data[8..].to_vec(),
                });
                u.set_error(errno);
                self.hits.push(hid);
            }
        }
    }
    #[cfg(not(feature = "socket-udp"))]
    fn icmpv4_error_q(&mut self, _: &mut SocketSet, _: u8, _: u8, _: u8, _: u32, _: IpAddress, _: &Ipv4Repr, _: &[u8]) {}

    pub(super) fn icmpv4_reply<'frame, 'icmp: 'frame>(
        &self,
        ipv4_repr: Ipv4Repr,
        icmp_repr: Icmpv4Repr<'icmp>,
    ) -> Option<Packet<'frame>> {
        if !self.is_unicast_v4(ipv4_repr.src_addr) {
            // Do not send ICMP replies to non-unicast sources
            None
        } else if self.is_unicast_v4(ipv4_repr.dst_addr) {
            // Reply as normal when src_addr and dst_addr are both unicast
            let ipv4_reply_repr = Ipv4Repr {
                src_addr: ipv4_repr.dst_addr,
                dst_addr: ipv4_repr.src_addr,
                next_header: IpProtocol::Icmp,
                payload_len: icmp_repr.buffer_len(),
                hop_limit: 64,
            };
            Some(Packet::new_ipv4(
                ipv4_reply_repr,
                IpPayload::Icmpv4(icmp_repr),
            ))
        } else if self.is_broadcast_v4(ipv4_repr.dst_addr) {
            // Only reply to broadcasts for echo replies and not other ICMP messages
            match icmp_repr {
                Icmpv4Repr::EchoReply { .. } => match self.ipv4_addr() {
                    Some(src_addr) => {
                        let ipv4_reply_repr = Ipv4Repr {
                            src_addr,
                            dst_addr: ipv4_repr.src_addr,
                            next_header: IpProtocol::Icmp,
                            payload_len: icmp_repr.buffer_len(),
                            hop_limit: 64,
                        };
                        Some(Packet::new_ipv4(
                            ipv4_reply_repr,
                            IpPayload::Icmpv4(icmp_repr),
                        ))
                    }
                    None => None,
                },
                _ => None,
            }
        } else {
            None
        }
    }

    #[cfg(feature = "proto-ipv4-fragmentation")]
    pub(super) fn dispatch_ipv4_frag<Tx: TxToken>(&mut self, tx_token: Tx, frag: &mut Fragmenter) {
        let caps = self.caps.clone();

        let mtu_max = if frag.ipv4.mtu != 0 { frag.ipv4.mtu } else { self.ip_mtu() };
        let hdr_len = frag.ipv4.repr.buffer_len();
        // LEANDROS: every fragment but the last carries a multiple of 8
        // payload bytes (RFC 791).
        let left = frag.packet_len - frag.sent_bytes;
        let payload_len = if left + hdr_len <= mtu_max {
            left
        } else {
            (mtu_max - hdr_len) & !7
        };
        let ip_len = hdr_len + payload_len;

        let more_frags = (frag.packet_len - frag.sent_bytes) != payload_len;
        frag.ipv4.repr.payload_len = payload_len;
        frag.sent_bytes += payload_len;

        let mut tx_len = ip_len;
        #[cfg(feature = "medium-ethernet")]
        if matches!(caps.medium, Medium::Ethernet) {
            tx_len += EthernetFrame::<&[u8]>::header_len();
        }

        // Emit function for the Ethernet header.
        #[cfg(feature = "medium-ethernet")]
        let emit_ethernet = |repr: &IpRepr, tx_buffer: &mut [u8]| {
            let mut frame = EthernetFrame::new_unchecked(tx_buffer);

            let src_addr = self.hardware_addr.ethernet_or_panic();
            frame.set_src_addr(src_addr);
            frame.set_dst_addr(frag.ipv4.dst_hardware_addr);

            match repr.version() {
                #[cfg(feature = "proto-ipv4")]
                IpVersion::Ipv4 => frame.set_ethertype(EthernetProtocol::Ipv4),
                #[cfg(feature = "proto-ipv6")]
                IpVersion::Ipv6 => frame.set_ethertype(EthernetProtocol::Ipv6),
            }
        };

        tx_token.consume(tx_len, |mut tx_buffer| {
            #[cfg(feature = "medium-ethernet")]
            if matches!(self.caps.medium, Medium::Ethernet) {
                emit_ethernet(&IpRepr::Ipv4(frag.ipv4.repr), tx_buffer);
                tx_buffer = &mut tx_buffer[EthernetFrame::<&[u8]>::header_len()..];
            }

            let mut packet =
                Ipv4Packet::new_unchecked(&mut tx_buffer[..frag.ipv4.repr.buffer_len()]);
            frag.ipv4.repr.emit(&mut packet, &caps.checksum);
            packet.set_ident(frag.ipv4.ident);
            packet.set_more_frags(more_frags);
            packet.set_dont_frag(false);
            packet.set_frag_offset(frag.ipv4.frag_offset);
            // LEANDROS: IP_TOS.
            packet.set_dscp(frag.ipv4.tos >> 2);
            packet.set_ecn(frag.ipv4.tos & 3);

            if caps.checksum.ipv4.tx() {
                packet.fill_checksum();
            }

            tx_buffer[frag.ipv4.repr.buffer_len()..][..payload_len].copy_from_slice(
                &frag.buffer[frag.ipv4.frag_offset as usize + frag.ipv4.repr.buffer_len()..]
                    [..payload_len],
            );

            // Update the frag offset for the next fragment.
            frag.ipv4.frag_offset += payload_len as u16;
        })
    }

    #[cfg(feature = "proto-igmp")]
    pub(super) fn igmp_report_packet<'any>(
        &self,
        version: IgmpVersion,
        group_addr: Ipv4Address,
    ) -> Option<Packet<'any>> {
        let iface_addr = self.ipv4_addr()?;
        let igmp_repr = IgmpRepr::MembershipReport {
            group_addr,
            version,
        };
        let pkt = Packet::new_ipv4(
            Ipv4Repr {
                src_addr: iface_addr,
                // Send to the group being reported
                dst_addr: group_addr,
                next_header: IpProtocol::Igmp,
                payload_len: igmp_repr.buffer_len(),
                hop_limit: 1,
                // [#183](https://github.com/m-labs/smoltcp/issues/183).
            },
            IpPayload::Igmp(igmp_repr),
        );
        Some(pkt)
    }

    #[cfg(feature = "proto-igmp")]
    pub(super) fn igmp_leave_packet<'any>(&self, group_addr: Ipv4Address) -> Option<Packet<'any>> {
        self.ipv4_addr().map(|iface_addr| {
            let igmp_repr = IgmpRepr::LeaveGroup { group_addr };
            Packet::new_ipv4(
                Ipv4Repr {
                    src_addr: iface_addr,
                    dst_addr: Ipv4Address::MULTICAST_ALL_ROUTERS,
                    next_header: IpProtocol::Igmp,
                    payload_len: igmp_repr.buffer_len(),
                    hop_limit: 1,
                },
                IpPayload::Igmp(igmp_repr),
            )
        })
    }
}
