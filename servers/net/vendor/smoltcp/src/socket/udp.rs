use core::cmp::min;
#[cfg(feature = "async")]
use core::task::Waker;

use crate::iface::{Context, IpStat};
use crate::phy::PacketMeta;
use crate::socket::PollAt;
use crate::time::Instant;
#[cfg(feature = "async")]
use crate::socket::WakerRegistration;
use crate::storage::Empty;
use crate::wire::{IpAddress, IpEndpoint, IpListenEndpoint, IpProtocol, IpRepr, IpVersion, UdpRepr};

/// LEANDROS: source of `Socket::bind_seq` (bind order, for Linux's "newest
/// bound socket wins" unicast demultiplexing).
static BIND_SEQ: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(1);

/// LEANDROS: multicast source filter hook (IP_ADD_SOURCE_MEMBERSHIP & co):
/// a `fn(owner: u32, group: [u8; 16], src: [u8; 16]) -> bool` (IPv4 as ::ffff:a.b.c.d) stored as usize
/// (0 = none), set by the net server. Called under the stack lock, so it
/// may only take leaf locks.
pub static MCAST_SRC_FILTER: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);

/// Metadata for a sent or received UDP packet.
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
#[derive(Debug, Clone, Copy)]
pub struct UdpMetadata {
    pub endpoint: IpEndpoint,
    pub meta: PacketMeta,
    /// LEANDROS: received: the datagram's destination address (IP_PKTINFO's
    /// ipi_addr). Sent: the source address to use instead of the bound or
    /// routed one (IP_PKTINFO's ipi_spec_dst on sendmsg).
    pub local_address: Option<IpAddress>,
    /// LEANDROS: received: the IPv4 TOS byte (IP_RECVTOS). Unused on send.
    pub tos: u8,
    /// LEANDROS: received: the TTL (IP_RECVTTL). Sent: the TTL for this
    /// datagram (IP_TTL, IP_MULTICAST_TTL), else the socket's hop limit.
    pub hop_limit: Option<u8>,
}

/// LEANDROS: equal when endpoint and packet meta are (what upstream
/// compared); the received-packet details are not part of the identity.
impl PartialEq for UdpMetadata {
    fn eq(&self, other: &Self) -> bool {
        self.endpoint == other.endpoint && self.meta == other.meta
    }
}

impl Eq for UdpMetadata {}

impl<T: Into<IpEndpoint>> From<T> for UdpMetadata {
    fn from(value: T) -> Self {
        Self {
            endpoint: value.into(),
            meta: PacketMeta::default(),
            local_address: None,
            tos: 0,
            hop_limit: None,
        }
    }
}

impl core::fmt::Display for UdpMetadata {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        #[cfg(feature = "packetmeta-id")]
        return write!(f, "{}, PacketID: {:?}", self.endpoint, self.meta);

        #[cfg(not(feature = "packetmeta-id"))]
        write!(f, "{}", self.endpoint)
    }
}

/// A UDP packet metadata.
pub type PacketMetadata = crate::storage::PacketMetadata<UdpMetadata>;

/// A UDP packet ring buffer.
pub type PacketBuffer<'a> = crate::storage::PacketBuffer<'a, UdpMetadata>;

/// LEANDROS: one entry of the socket error queue (Linux sock_exterr_skb).
#[derive(Debug, Clone)]
pub struct ErrEntry {
    pub errno: u8,
    /// SO_EE_ORIGIN_LOCAL 1, _ICMP 2, _ICMP6 3.
    pub origin: u8,
    pub ty: u8,
    pub code: u8,
    /// ee_info: the MTU for "fragmentation needed" / "packet too big".
    pub info: u32,
    /// The ICMP sender (SO_EE_OFFENDER); unspecified for a local error.
    pub offender: IpAddress,
    /// The destination of the datagram that failed (msg_name).
    pub dst: IpEndpoint,
    /// What the ICMP error quoted after the UDP header.
    pub payload: alloc::vec::Vec<u8>,
}

pub const ERRQ_MAX: usize = 32;

/// Error returned by [`Socket::bind`]
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub enum BindError {
    InvalidState,
    Unaddressable,
}

impl core::fmt::Display for BindError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            BindError::InvalidState => write!(f, "invalid state"),
            BindError::Unaddressable => write!(f, "unaddressable"),
        }
    }
}

#[cfg(feature = "std")]
impl std::error::Error for BindError {}

/// Error returned by [`Socket::send`]
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub enum SendError {
    Unaddressable,
    BufferFull,
}

impl core::fmt::Display for SendError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            SendError::Unaddressable => write!(f, "unaddressable"),
            SendError::BufferFull => write!(f, "buffer full"),
        }
    }
}

#[cfg(feature = "std")]
impl std::error::Error for SendError {}

/// Error returned by [`Socket::recv`]
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub enum RecvError {
    Exhausted,
    Truncated,
}

impl core::fmt::Display for RecvError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            RecvError::Exhausted => write!(f, "exhausted"),
            RecvError::Truncated => write!(f, "truncated"),
        }
    }
}

#[cfg(feature = "std")]
impl std::error::Error for RecvError {}

/// LEANDROS: how long a datagram may wait for its next hop (ms).
const TX_STALL_MS: u64 = 3000;

/// A User Datagram Protocol socket.
///
/// A UDP socket is bound to a specific endpoint, and owns transmit and receive
/// packet buffers.
#[derive(Debug)]
pub struct Socket<'a> {
    endpoint: IpListenEndpoint,
    /// LEANDROS: restrict a wildcard bind to one IP family (`None` = both).
    family: Option<IpVersion>,
    rx_buffer: PacketBuffer<'a>,
    tx_buffer: PacketBuffer<'a>,
    /// LEANDROS: what the waiting datagrams count together (`rx_charge`), and the most they may (`None` = the buffer's size).
    rx_charged: usize,
    rx_limit: Option<usize>,
    /// The time-to-live (IPv4) or hop limit (IPv6) value used in outgoing packets.
    hop_limit: Option<u8>,
    /// LEANDROS: the connected peer. Only its datagrams are accepted (Linux's
    /// 4-tuple lookup), so a socket connected after datagrams from others
    /// were queued keeps them, as Linux does.
    peer: Option<IpEndpoint>,
    /// LEANDROS: the IPv6 source address chosen for `peer` at connect(), which a socket without an address keeps for as long as
    /// it is connected (Linux's inet6_sk saddr).
    source: Option<crate::wire::Ipv6Address>,
    /// LEANDROS: SO_REUSEPORT: unicast to a group of such sockets sharing a
    /// port is spread over them by a hash of the flow.
    reuseport: bool,
    /// LEANDROS: the owner token (open file description) handed to
    /// `MCAST_SRC_FILTER`.
    owner: Option<u32>,
    /// LEANDROS: when the socket was bound (`BIND_SEQ`).
    bind_seq: u64,
    /// LEANDROS: a pending socket error (errno, 0 = none) from an ICMP
    /// error about a datagram this connected socket sent (sk_err).
    error: u8,
    /// LEANDROS: IP_RECVERR / IPV6_RECVERR: errors are queued on `errq`.
    recverr: bool,
    /// LEANDROS: the socket error queue (MSG_ERRQUEUE), oldest first.
    errq: alloc::collections::VecDeque<ErrEntry>,
    /// LEANDROS: since when the head datagram has failed to dispatch (its
    /// next hop unresolved). Dropped after `TX_STALL_MS`, so one
    /// unreachable on-link peer cannot block every later send (Linux drops
    /// a datagram queued on an unresolved neighbour after ~3 s).
    tx_stall_since: Option<Instant>,
    #[cfg(feature = "async")]
    rx_waker: WakerRegistration,
    #[cfg(feature = "async")]
    tx_waker: WakerRegistration,
}

impl<'a> Socket<'a> {
    /// Create an UDP socket with the given buffers.
    pub fn new(rx_buffer: PacketBuffer<'a>, tx_buffer: PacketBuffer<'a>) -> Socket<'a> {
        Socket {
            endpoint: IpListenEndpoint::default(),
            family: None,
            rx_buffer,
            tx_buffer,
            rx_charged: 0,
            rx_limit: None,
            hop_limit: None,
            peer: None,
            source: None,
            reuseport: false,
            owner: None,
            bind_seq: 0,
            error: 0,
            recverr: false,
            errq: alloc::collections::VecDeque::new(),
            tx_stall_since: None,
            #[cfg(feature = "async")]
            rx_waker: WakerRegistration::new(),
            #[cfg(feature = "async")]
            tx_waker: WakerRegistration::new(),
        }
    }

    /// Register a waker for receive operations.
    ///
    /// The waker is woken on state changes that might affect the return value
    /// of `recv` method calls, such as receiving data, or the socket closing.
    ///
    /// Notes:
    ///
    /// - Only one waker can be registered at a time. If another waker was previously registered,
    ///   it is overwritten and will no longer be woken.
    /// - The Waker is woken only once. Once woken, you must register it again to receive more wakes.
    /// - "Spurious wakes" are allowed: a wake doesn't guarantee the result of `recv` has
    ///   necessarily changed.
    #[cfg(feature = "async")]
    pub fn register_recv_waker(&mut self, waker: &Waker) {
        self.rx_waker.register(waker)
    }

    /// Register a waker for send operations.
    ///
    /// The waker is woken on state changes that might affect the return value
    /// of `send` method calls, such as space becoming available in the transmit
    /// buffer, or the socket closing.
    ///
    /// Notes:
    ///
    /// - Only one waker can be registered at a time. If another waker was previously registered,
    ///   it is overwritten and will no longer be woken.
    /// - The Waker is woken only once. Once woken, you must register it again to receive more wakes.
    /// - "Spurious wakes" are allowed: a wake doesn't guarantee the result of `send` has
    ///   necessarily changed.
    #[cfg(feature = "async")]
    pub fn register_send_waker(&mut self, waker: &Waker) {
        self.tx_waker.register(waker)
    }

    /// Return the bound endpoint.
    #[inline]
    pub fn endpoint(&self) -> IpListenEndpoint {
        self.endpoint
    }

    /// Return the time-to-live (IPv4) or hop limit (IPv6) value used in outgoing packets.
    ///
    /// See also the [set_hop_limit](#method.set_hop_limit) method
    pub fn hop_limit(&self) -> Option<u8> {
        self.hop_limit
    }

    /// Set the time-to-live (IPv4) or hop limit (IPv6) value used in outgoing packets.
    ///
    /// A socket without an explicitly set hop limit value uses the default [IANA recommended]
    /// value (64).
    ///
    /// # Panics
    ///
    /// This function panics if a hop limit value of 0 is given. See [RFC 1122 § 3.2.1.7].
    ///
    /// [IANA recommended]: https://www.iana.org/assignments/ip-parameters/ip-parameters.xhtml
    /// [RFC 1122 § 3.2.1.7]: https://tools.ietf.org/html/rfc1122#section-3.2.1.7
    pub fn set_hop_limit(&mut self, hop_limit: Option<u8>) {
        // A host MUST NOT send a datagram with a hop limit value of 0
        if let Some(0) = hop_limit {
            panic!("the time-to-live value of a packet must not be zero")
        }

        self.hop_limit = hop_limit
    }

    /// Bind the socket to the given endpoint.
    ///
    /// This function returns `Err(Error::Illegal)` if the socket was open
    /// (see [is_open](#method.is_open)), and `Err(Error::Unaddressable)`
    /// if the port in the given endpoint is zero.
    pub fn bind<T: Into<IpListenEndpoint>>(&mut self, endpoint: T) -> Result<(), BindError> {
        let endpoint = endpoint.into();
        if endpoint.port == 0 {
            return Err(BindError::Unaddressable);
        }

        if self.is_open() {
            return Err(BindError::InvalidState);
        }

        self.endpoint = endpoint;
        self.bind_seq = BIND_SEQ.fetch_add(1, core::sync::atomic::Ordering::Relaxed);

        #[cfg(feature = "async")]
        {
            self.rx_waker.wake();
            self.tx_waker.wake();
        }

        Ok(())
    }

    /// LEANDROS: give up the bound port (keeping a bound address and the
    /// queued datagrams), and the peer: Linux's udp_disconnect of a socket
    /// whose port was picked automatically. `bind` may be called again.
    pub fn unbind_port(&mut self) {
        self.endpoint.port = 0;
        self.set_peer(None);
    }

    /// LEANDROS: datagrams are still queued to be sent (a closed socket is
    /// kept until they are out: Linux sends at sendto time).
    pub fn send_pending(&self) -> bool {
        !self.tx_buffer.is_empty()
    }

    /// LEANDROS: a socket bound to an address sends to that family only.
    fn same_family(&self, meta: &UdpMetadata) -> bool {
        meta.local_address
            .or(self.endpoint.addr)
            .map_or(true, |a| a.version() == meta.endpoint.addr.version())
    }

    /// LEANDROS: the connected peer (see `peer`).
    pub fn peer(&self) -> Option<IpEndpoint> {
        self.peer
    }

    /// LEANDROS: set or clear the connected peer; the source address chosen for the last one goes.
    pub fn set_peer(&mut self, peer: Option<IpEndpoint>) {
        self.peer = peer;
        self.source = None;
    }

    /// LEANDROS: the source address of a connection (see `source`).
    pub fn source(&self) -> Option<crate::wire::Ipv6Address> {
        self.source
    }

    /// LEANDROS: after `set_peer`.
    pub fn set_source(&mut self, source: Option<crate::wire::Ipv6Address>) {
        self.source = source;
    }

    /// LEANDROS: for whom the buffers count (`Held::counted_for`).
    pub fn counted_for(&self) -> u16 { self.rx_buffer.counted_for() }

    /// LEANDROS: what is queued to be read, for `append_rx` of the socket that takes this one's place. Nothing is received
    /// afterwards.
    pub fn take_rx(&mut self) -> PacketBuffer<'a> {
        self.rx_charged = 0;
        core::mem::replace(&mut self.rx_buffer, PacketBuffer::new(alloc::vec::Vec::new(), alloc::vec::Vec::new()))
    }

    /// LEANDROS: queue the datagrams of `old` behind the ones here, as many as there is room for.
    pub fn append_rx(&mut self, old: &mut PacketBuffer<'_>) {
        while let Ok((meta, data)) = old.dequeue() {
            let Ok(to) = self.rx_buffer.enqueue(data.len(), meta) else { break };
            to.copy_from_slice(data);
            self.rx_charged += Self::rx_charge(data.len());
        }
        #[cfg(feature = "async")]
        self.rx_waker.wake();
    }

    /// LEANDROS: what a waiting datagram of `len` bytes counts: on Linux the memory of its packet, headers included.
    fn rx_charge(len: usize) -> usize {
        256 + (len + 380).next_power_of_two().max(704)
    }

    /// LEANDROS: SO_RCVBUF: a datagram that would take what waits over `limit` is dropped, unless nothing waits. What waits
    /// already stays. The buffer doesn't grow for a larger limit.
    pub fn set_rx_limit(&mut self, limit: Option<usize>) {
        self.rx_limit = limit;
    }

    /// LEANDROS: owner token for the multicast source filter.
    pub fn set_owner(&mut self, owner: u32) {
        self.owner = Some(owner);
    }

    /// LEANDROS: SO_REUSEPORT.
    pub fn set_reuseport(&mut self, on: bool) {
        self.reuseport = on;
    }

    /// LEANDROS: SO_REUSEPORT.
    pub fn reuseport(&self) -> bool {
        self.reuseport
    }

    /// LEANDROS: the order of binds (larger = bound later).
    pub fn bind_seq(&self) -> u64 {
        self.bind_seq
    }

    /// LEANDROS: IP_RECVERR on / off.
    pub fn set_recverr(&mut self, on: bool) {
        self.recverr = on;
    }

    pub fn recverr(&self) -> bool {
        self.recverr
    }

    /// LEANDROS: queue a socket error (at most `ERRQ_MAX`; Linux drops past
    /// SO_RCVBUF) and wake the reader. Linux ip_local_error / ip_icmp_error.
    pub fn push_err(&mut self, e: ErrEntry) {
        if self.errq.len() < ERRQ_MAX {
            self.errq.push_back(e);
        }
        #[cfg(feature = "async")]
        self.rx_waker.wake();
    }

    pub fn errq_len(&self) -> usize {
        self.errq.len()
    }

    /// LEANDROS: the oldest queued error; `take` dequeues it. Dequeuing
    /// re-arms `sk_err` from the next entry, or clears it when the queue
    /// runs dry (sock_dequeue_err_skb).
    pub fn recv_err(&mut self, take: bool) -> Option<ErrEntry> {
        if !take {
            return self.errq.front().cloned();
        }
        let e = self.errq.pop_front()?;
        self.error = match self.errq.front() {
            Some(n) if n.origin >= 2 => n.errno,
            _ => 0,
        };
        Some(e)
    }

    /// LEANDROS: the pending socket error (errno; 0 = none).
    pub fn error(&self) -> u8 {
        self.error
    }

    /// LEANDROS: read and clear the pending socket error (errno; 0 = none).
    pub fn take_error(&mut self) -> u8 {
        core::mem::replace(&mut self.error, 0)
    }

    /// LEANDROS: record an ICMP error for this socket and wake the reader.
    pub(crate) fn set_error(&mut self, errno: u8) {
        self.error = errno;
        #[cfg(feature = "async")]
        self.rx_waker.wake();
    }

    /// Close the socket.
    pub fn close(&mut self) {
        // Clear the bound endpoint of the socket.
        self.endpoint = IpListenEndpoint::default();
        self.set_peer(None);
        self.reuseport = false;
        self.error = 0;

        // Reset the RX and TX buffers of the socket.
        self.tx_buffer.reset();
        self.rx_buffer.reset();
        self.rx_charged = 0;

        #[cfg(feature = "async")]
        {
            self.rx_waker.wake();
            self.tx_waker.wake();
        }
    }

    /// Check whether the socket is open.
    #[inline]
    pub fn is_open(&self) -> bool {
        self.endpoint.port != 0
    }

    /// Check whether the transmit buffer is full.
    #[inline]
    pub fn can_send(&self) -> bool {
        !self.tx_buffer.is_full()
    }

    /// Check whether the receive buffer is not empty.
    #[inline]
    pub fn can_recv(&self) -> bool {
        !self.rx_buffer.is_empty()
    }

    /// Return the maximum number packets the socket can receive.
    #[inline]
    pub fn packet_recv_capacity(&self) -> usize {
        self.rx_buffer.packet_capacity()
    }

    /// Return the maximum number packets the socket can transmit.
    #[inline]
    pub fn packet_send_capacity(&self) -> usize {
        self.tx_buffer.packet_capacity()
    }

    /// Return the maximum number of bytes inside the recv buffer.
    #[inline]
    pub fn payload_recv_capacity(&self) -> usize {
        self.rx_buffer.payload_capacity()
    }

    /// Return the maximum number of bytes inside the transmit buffer.
    #[inline]
    pub fn payload_send_capacity(&self) -> usize {
        self.tx_buffer.payload_capacity()
    }

    /// Enqueue a packet to be sent to a given remote endpoint, and return a pointer
    /// to its payload.
    ///
    /// This function returns `Err(Error::Exhausted)` if the transmit buffer is full,
    /// `Err(Error::Unaddressable)` if local or remote port, or remote address are unspecified,
    /// and `Err(Error::Truncated)` if there is not enough transmit buffer capacity
    /// to ever send this packet.
    pub fn send(
        &mut self,
        size: usize,
        meta: impl Into<UdpMetadata>,
    ) -> Result<&mut [u8], SendError> {
        let meta = meta.into();
        if self.endpoint.port == 0 {
            return Err(SendError::Unaddressable);
        }
        if meta.endpoint.addr.is_unspecified() {
            return Err(SendError::Unaddressable);
        }
        if meta.endpoint.port == 0 {
            return Err(SendError::Unaddressable);
        }
        if !self.same_family(&meta) {
            return Err(SendError::Unaddressable);
        }

        let payload_buf = self
            .tx_buffer
            .enqueue(size, meta)
            .map_err(|_| SendError::BufferFull)?;

        net_trace!(
            "udp:{}:{}: buffer to send {} octets",
            self.endpoint,
            meta.endpoint,
            size
        );
        Ok(payload_buf)
    }

    /// Enqueue a packet to be send to a given remote endpoint and pass the buffer
    /// to the provided closure. The closure then returns the size of the data written
    /// into the buffer.
    ///
    /// Also see [send](#method.send).
    pub fn send_with<F>(
        &mut self,
        max_size: usize,
        meta: impl Into<UdpMetadata>,
        f: F,
    ) -> Result<usize, SendError>
    where
        F: FnOnce(&mut [u8]) -> usize,
    {
        let meta = meta.into();
        if self.endpoint.port == 0 {
            return Err(SendError::Unaddressable);
        }
        if meta.endpoint.addr.is_unspecified() {
            return Err(SendError::Unaddressable);
        }
        if meta.endpoint.port == 0 {
            return Err(SendError::Unaddressable);
        }
        if !self.same_family(&meta) {
            return Err(SendError::Unaddressable);
        }

        let size = self
            .tx_buffer
            .enqueue_with_infallible(max_size, meta, f)
            .map_err(|_| SendError::BufferFull)?;

        net_trace!(
            "udp:{}:{}: buffer to send {} octets",
            self.endpoint,
            meta.endpoint,
            size
        );
        Ok(size)
    }

    /// Enqueue a packet to be sent to a given remote endpoint, and fill it from a slice.
    ///
    /// See also [send](#method.send).
    pub fn send_slice(
        &mut self,
        data: &[u8],
        meta: impl Into<UdpMetadata>,
    ) -> Result<(), SendError> {
        self.send(data.len(), meta)?.copy_from_slice(data);
        Ok(())
    }

    /// Dequeue a packet received from a remote endpoint, and return the endpoint as well
    /// as a pointer to the payload.
    ///
    /// This function returns `Err(Error::Exhausted)` if the receive buffer is empty.
    pub fn recv(&mut self) -> Result<(&[u8], UdpMetadata), RecvError> {
        let (remote_endpoint, payload_buf) =
            self.rx_buffer.dequeue().map_err(|_| RecvError::Exhausted)?;
        self.rx_charged = self.rx_charged.saturating_sub(Self::rx_charge(payload_buf.len()));

        net_trace!(
            "udp:{}:{}: receive {} buffered octets",
            self.endpoint,
            remote_endpoint.endpoint,
            payload_buf.len()
        );
        Ok((payload_buf, remote_endpoint))
    }

    /// Dequeue a packet received from a remote endpoint, copy the payload into the given slice,
    /// and return the amount of octets copied as well as the endpoint.
    ///
    /// **Note**: when the size of the provided buffer is smaller than the size of the payload,
    /// the packet is dropped and a `RecvError::Truncated` error is returned.
    ///
    /// See also [recv](#method.recv).
    pub fn recv_slice(&mut self, data: &mut [u8]) -> Result<(usize, UdpMetadata), RecvError> {
        let (buffer, endpoint) = self.recv().map_err(|_| RecvError::Exhausted)?;

        if data.len() < buffer.len() {
            return Err(RecvError::Truncated);
        }

        let length = min(data.len(), buffer.len());
        data[..length].copy_from_slice(&buffer[..length]);
        Ok((length, endpoint))
    }

    /// Peek at a packet received from a remote endpoint, and return the endpoint as well
    /// as a pointer to the payload without removing the packet from the receive buffer.
    /// This function otherwise behaves identically to [recv](#method.recv).
    ///
    /// It returns `Err(Error::Exhausted)` if the receive buffer is empty.
    pub fn peek(&mut self) -> Result<(&[u8], &UdpMetadata), RecvError> {
        let endpoint = self.endpoint;
        self.rx_buffer.peek().map_err(|_| RecvError::Exhausted).map(
            |(remote_endpoint, payload_buf)| {
                net_trace!(
                    "udp:{}:{}: peek {} buffered octets",
                    endpoint,
                    remote_endpoint.endpoint,
                    payload_buf.len()
                );
                (payload_buf, remote_endpoint)
            },
        )
    }

    /// Peek at a packet received from a remote endpoint, copy the payload into the given slice,
    /// and return the amount of octets copied as well as the endpoint without removing the
    /// packet from the receive buffer.
    /// This function otherwise behaves identically to [recv_slice](#method.recv_slice).
    ///
    /// **Note**: when the size of the provided buffer is smaller than the size of the payload,
    /// no data is copied into the provided buffer and a `RecvError::Truncated` error is returned.
    ///
    /// See also [peek](#method.peek).
    pub fn peek_slice(&mut self, data: &mut [u8]) -> Result<(usize, &UdpMetadata), RecvError> {
        let (buffer, endpoint) = self.peek()?;

        if data.len() < buffer.len() {
            return Err(RecvError::Truncated);
        }

        let length = min(data.len(), buffer.len());
        data[..length].copy_from_slice(&buffer[..length]);
        Ok((length, endpoint))
    }

    /// LEANDROS: restrict a wildcard-bound socket to one IP family.
    pub fn set_family(&mut self, family: Option<IpVersion>) {
        self.family = family;
    }

    /// LEANDROS: the family the socket is held to (`set_family`).
    pub fn family(&self) -> Option<IpVersion> {
        self.family
    }

    pub(crate) fn accepts(&self, cx: &mut Context, ip_repr: &IpRepr, repr: &UdpRepr) -> bool {
        self.score(cx, ip_repr, repr).is_some()
    }

    /// LEANDROS: Linux's compute_score (net/ipv4/udp.c): `None` when the
    /// socket must not see the datagram, else how specific its match is. A
    /// socket bound to an address only hears datagrams sent to that address
    /// (not broadcast or multicast, as on Linux); a connected one only its
    /// peer's.
    /// LEANDROS: the local port `score` matches on (0: none).
    pub(crate) fn demux_port(&self) -> u16 {
        self.endpoint.port
    }

    pub(crate) fn score(&self, _cx: &mut Context, ip_repr: &IpRepr, repr: &UdpRepr) -> Option<u32> {
        if self.endpoint.port == 0 || self.endpoint.port != repr.dst_port {
            return None;
        }
        let mut score = 1;
        if let Some(addr) = self.endpoint.addr {
            if addr != ip_repr.dst_addr() {
                return None;
            }
            score += 4;
        } else if let Some(f) = self.family {
            if ip_repr.dst_addr().version() != f {
                return None;
            }
        }
        if let Some(peer) = self.peer {
            if peer.addr != ip_repr.src_addr() || peer.port != repr.src_port {
                return None;
            }
            score += 8;
        }
        if let Some(owner) = self.owner {
            let (dst, src) = (ip_repr.dst_addr(), ip_repr.src_addr());
            let f = MCAST_SRC_FILTER.load(core::sync::atomic::Ordering::Relaxed);
            if dst.is_multicast() && f != 0 {
                let m = |a: IpAddress| -> [u8; 16] {
                    match a {
                        IpAddress::Ipv4(a) => {
                            let mut b = [0u8; 16];
                            b[10] = 0xff;
                            b[11] = 0xff;
                            b[12..].copy_from_slice(&a.0);
                            b
                        }
                        IpAddress::Ipv6(a) => a.0,
                    }
                };
                // SAFETY: only ever stored from a `fn(u32, [u8; 16], [u8; 16]) -> bool`.
                #[allow(unsafe_code)]
                let f: fn(u32, [u8; 16], [u8; 16]) -> bool = unsafe { core::mem::transmute(f) };
                if !f(owner, m(dst), m(src)) {
                    return None;
                }
            }
        }
        Some(score)
    }

    pub(crate) fn process(
        &mut self,
        cx: &mut Context,
        meta: PacketMeta,
        ip_repr: &IpRepr,
        repr: &UdpRepr,
        payload: &[u8],
    ) {
        debug_assert!(self.accepts(cx, ip_repr, repr));

        let size = payload.len();

        let remote_endpoint = IpEndpoint {
            addr: ip_repr.src_addr(),
            port: repr.src_port,
        };

        net_trace!(
            "udp:{}:{}: receiving {} octets",
            self.endpoint,
            remote_endpoint,
            size
        );

        let metadata = UdpMetadata {
            endpoint: remote_endpoint,
            meta,
            local_address: Some(ip_repr.dst_addr()),
            tos: cx.rx_tos,
            hop_limit: Some(ip_repr.hop_limit()),
        };

        let v6 = ip_repr.version() == crate::wire::IpVersion::Ipv6;
        let charged = self.rx_charged + Self::rx_charge(size);
        let room = self.rx_buffer.is_empty() || self.rx_limit.map_or(true, |l| charged <= l);
        match room.then(|| self.rx_buffer.enqueue(size, metadata)) {
            Some(Ok(buf)) => {
                buf.copy_from_slice(payload);
                self.rx_charged = charged;
                cx.stats.count_ip(v6, IpStat::UdpInDatagrams);
            }
            _ => {
                cx.stats.count_ip(v6, IpStat::UdpInErrors);
                cx.stats.count_ip(v6, IpStat::UdpRcvbufErrors);
                net_trace!(
                    "udp:{}:{}: buffer full, dropped incoming packet",
                    self.endpoint,
                    remote_endpoint
                );
            }
        }

        #[cfg(feature = "async")]
        self.rx_waker.wake();
    }

    pub(crate) fn dispatch<F, E>(&mut self, cx: &mut Context, emit: F) -> Result<(), E>
    where
        F: FnOnce(&mut Context, PacketMeta, (IpRepr, UdpRepr, &[u8])) -> Result<(), E>,
    {
        let endpoint = self.endpoint;
        let source = self.source;
        let sock_hop_limit = self.hop_limit.unwrap_or(64);

        let res = self.tx_buffer.dequeue_with(|packet_meta, payload_buf| {
            let hop_limit = packet_meta.hop_limit.filter(|&h| h != 0).unwrap_or(sock_hop_limit);
            // LEANDROS: `source`, for an IPv6 destination.
            let fixed = match (packet_meta.local_address.or(endpoint.addr), packet_meta.endpoint.addr) {
                (None, IpAddress::Ipv6(_)) => source.map(IpAddress::Ipv6),
                (a, _) => a,
            };
            let src_addr = match fixed {
                Some(addr) => addr,
                None => match cx.get_source_address(&packet_meta.endpoint.addr) {
                    Some(addr) => addr,
                    None => {
                        net_trace!(
                            "udp:{}:{}: cannot find suitable source address, dropping.",
                            endpoint,
                            packet_meta.endpoint
                        );
                        return Ok(());
                    }
                },
            };

            net_trace!(
                "udp:{}:{}: sending {} octets",
                endpoint,
                packet_meta.endpoint,
                payload_buf.len()
            );

            // LEANDROS: no packet has two address families.
            if src_addr.version() != packet_meta.endpoint.addr.version() {
                return Ok(());
            }

            let repr = UdpRepr {
                src_port: endpoint.port,
                dst_port: packet_meta.endpoint.port,
            };
            let ip_repr = IpRepr::new(
                src_addr,
                packet_meta.endpoint.addr,
                IpProtocol::Udp,
                repr.header_len() + payload_buf.len(),
                hop_limit,
            );

            emit(cx, packet_meta.meta, (ip_repr, repr, payload_buf))
        });
        match res {
            Err(Empty) => Ok(()),
            Ok(Err(e)) => {
                // LEANDROS: see `tx_stall_since`.
                let now = cx.now();
                match self.tx_stall_since {
                    None => self.tx_stall_since = Some(now),
                    Some(t0) if now - t0 >= crate::time::Duration::from_millis(TX_STALL_MS) => {
                        let _ = self.tx_buffer.dequeue();
                        self.tx_stall_since = None;
                        #[cfg(feature = "async")]
                        self.tx_waker.wake();
                    }
                    Some(_) => {}
                }
                Err(e)
            }
            Ok(Ok(())) => {
                self.tx_stall_since = None;
                #[cfg(feature = "async")]
                self.tx_waker.wake();
                Ok(())
            }
        }
    }

    pub(crate) fn poll_at(&self, _cx: &mut Context) -> PollAt {
        if self.tx_buffer.is_empty() {
            PollAt::Ingress
        } else {
            PollAt::Now
        }
    }
}

#[cfg(test)]
mod test {
    use super::*;
    use crate::wire::{IpRepr, UdpRepr};

    use crate::phy::Medium;
    use crate::tests::setup;
    use rstest::*;

    fn buffer(packets: usize) -> PacketBuffer<'static> {
        PacketBuffer::new(
            (0..packets)
                .map(|_| PacketMetadata::EMPTY)
                .collect::<Vec<_>>(),
            vec![0; 16 * packets],
        )
    }

    fn socket(
        rx_buffer: PacketBuffer<'static>,
        tx_buffer: PacketBuffer<'static>,
    ) -> Socket<'static> {
        Socket::new(rx_buffer, tx_buffer)
    }

    const LOCAL_PORT: u16 = 53;
    const REMOTE_PORT: u16 = 49500;

    cfg_if::cfg_if! {
        if #[cfg(feature = "proto-ipv4")] {
            use crate::wire::Ipv4Address as IpvXAddress;
            use crate::wire::Ipv4Repr as IpvXRepr;
            use IpRepr::Ipv4 as IpReprIpvX;

            const LOCAL_ADDR: IpvXAddress = IpvXAddress([192, 168, 1, 1]);
            const REMOTE_ADDR: IpvXAddress = IpvXAddress([192, 168, 1, 2]);
            const OTHER_ADDR: IpvXAddress = IpvXAddress([192, 168, 1, 3]);
        } else {
            use crate::wire::Ipv6Address as IpvXAddress;
            use crate::wire::Ipv6Repr as IpvXRepr;
            use IpRepr::Ipv6 as IpReprIpvX;

            const LOCAL_ADDR: IpvXAddress = IpvXAddress([
                0xfe, 0x80, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
            ]);
            const REMOTE_ADDR: IpvXAddress = IpvXAddress([
                0xfe, 0x80, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2,
            ]);
            const OTHER_ADDR: IpvXAddress = IpvXAddress([
                0xfe, 0x80, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 3,
            ]);
        }
    }

    /// LEANDROS: `take_rx` and `append_rx`: order and addresses stay, what has no room is left out, the old socket gets nothing more.
    #[test]
    fn queued_datagrams_move_to_another_socket() {
        let meta = |port| UdpMetadata::from(IpEndpoint { port, ..REMOTE_END });
        let mut old = socket(buffer(4), buffer(1));
        let mut new = socket(buffer(3), buffer(1));
        new.rx_buffer.enqueue(1, meta(1)).unwrap().copy_from_slice(b"a");
        for (port, data) in [(2, b"bb"), (3, b"cc"), (4, b"dd")] {
            old.rx_buffer.enqueue(2, meta(port)).unwrap().copy_from_slice(data);
        }
        let mut queued = old.take_rx();
        assert!(!old.can_recv() && old.rx_buffer.enqueue(1, meta(5)).is_err());
        new.append_rx(&mut queued);
        for (port, data) in [(1, &b"a"[..]), (2, b"bb"), (3, b"cc")] {
            assert_eq!(new.recv(), Ok((data, meta(port))));
        }
        assert!(!new.can_recv());
    }

    pub const LOCAL_END: IpEndpoint = IpEndpoint {
        addr: LOCAL_ADDR.into_address(),
        port: LOCAL_PORT,
    };
    pub const REMOTE_END: IpEndpoint = IpEndpoint {
        addr: REMOTE_ADDR.into_address(),
        port: REMOTE_PORT,
    };

    pub const LOCAL_IP_REPR: IpRepr = IpReprIpvX(IpvXRepr {
        src_addr: LOCAL_ADDR,
        dst_addr: REMOTE_ADDR,
        next_header: IpProtocol::Udp,
        payload_len: 8 + 6,
        hop_limit: 64,
    });

    pub const REMOTE_IP_REPR: IpRepr = IpReprIpvX(IpvXRepr {
        src_addr: REMOTE_ADDR,
        dst_addr: LOCAL_ADDR,
        next_header: IpProtocol::Udp,
        payload_len: 8 + 6,
        hop_limit: 64,
    });

    pub const BAD_IP_REPR: IpRepr = IpReprIpvX(IpvXRepr {
        src_addr: REMOTE_ADDR,
        dst_addr: OTHER_ADDR,
        next_header: IpProtocol::Udp,
        payload_len: 8 + 6,
        hop_limit: 64,
    });

    const LOCAL_UDP_REPR: UdpRepr = UdpRepr {
        src_port: LOCAL_PORT,
        dst_port: REMOTE_PORT,
    };

    const REMOTE_UDP_REPR: UdpRepr = UdpRepr {
        src_port: REMOTE_PORT,
        dst_port: LOCAL_PORT,
    };

    const PAYLOAD: &[u8] = b"abcdef";

    #[test]
    fn test_bind_unaddressable() {
        let mut socket = socket(buffer(0), buffer(0));
        assert_eq!(socket.bind(0), Err(BindError::Unaddressable));
    }

    #[test]
    fn test_bind_twice() {
        let mut socket = socket(buffer(0), buffer(0));
        assert_eq!(socket.bind(1), Ok(()));
        assert_eq!(socket.bind(2), Err(BindError::InvalidState));
    }

    #[test]
    #[should_panic(expected = "the time-to-live value of a packet must not be zero")]
    fn test_set_hop_limit_zero() {
        let mut s = socket(buffer(0), buffer(1));
        s.set_hop_limit(Some(0));
    }

    #[test]
    fn test_send_unaddressable() {
        let mut socket = socket(buffer(0), buffer(1));

        assert_eq!(
            socket.send_slice(b"abcdef", REMOTE_END),
            Err(SendError::Unaddressable)
        );
        assert_eq!(socket.bind(LOCAL_PORT), Ok(()));
        assert_eq!(
            socket.send_slice(
                b"abcdef",
                IpEndpoint {
                    addr: IpvXAddress::UNSPECIFIED.into(),
                    ..REMOTE_END
                }
            ),
            Err(SendError::Unaddressable)
        );
        assert_eq!(
            socket.send_slice(
                b"abcdef",
                IpEndpoint {
                    port: 0,
                    ..REMOTE_END
                }
            ),
            Err(SendError::Unaddressable)
        );
        assert_eq!(socket.send_slice(b"abcdef", REMOTE_END), Ok(()));
    }

    #[rstest]
    #[case::ip(Medium::Ip)]
    #[cfg(feature = "medium-ip")]
    #[case::ethernet(Medium::Ethernet)]
    #[cfg(feature = "medium-ethernet")]
    #[case::ieee802154(Medium::Ieee802154)]
    #[cfg(feature = "medium-ieee802154")]
    fn test_send_dispatch(#[case] medium: Medium) {
        let (mut iface, _, _) = setup(medium);
        let cx = iface.context();
        let mut socket = socket(buffer(0), buffer(1));

        assert_eq!(socket.bind(LOCAL_END), Ok(()));

        assert!(socket.can_send());
        assert_eq!(
            socket.dispatch(cx, |_, _, _| unreachable!()),
            Ok::<_, ()>(())
        );

        assert_eq!(socket.send_slice(b"abcdef", REMOTE_END), Ok(()));
        assert_eq!(
            socket.send_slice(b"123456", REMOTE_END),
            Err(SendError::BufferFull)
        );
        assert!(!socket.can_send());

        assert_eq!(
            socket.dispatch(cx, |_, _, (ip_repr, udp_repr, payload)| {
                assert_eq!(ip_repr, LOCAL_IP_REPR);
                assert_eq!(udp_repr, LOCAL_UDP_REPR);
                assert_eq!(payload, PAYLOAD);
                Err(())
            }),
            Err(())
        );
        assert!(!socket.can_send());

        assert_eq!(
            socket.dispatch(cx, |_, _, (ip_repr, udp_repr, payload)| {
                assert_eq!(ip_repr, LOCAL_IP_REPR);
                assert_eq!(udp_repr, LOCAL_UDP_REPR);
                assert_eq!(payload, PAYLOAD);
                Ok::<_, ()>(())
            }),
            Ok(())
        );
        assert!(socket.can_send());
    }

    #[rstest]
    #[case::ip(Medium::Ip)]
    #[cfg(feature = "medium-ip")]
    #[case::ethernet(Medium::Ethernet)]
    #[cfg(feature = "medium-ethernet")]
    #[case::ieee802154(Medium::Ieee802154)]
    #[cfg(feature = "medium-ieee802154")]
    fn test_recv_process(#[case] medium: Medium) {
        let (mut iface, _, _) = setup(medium);
        let cx = iface.context();

        let mut socket = socket(buffer(1), buffer(0));

        assert_eq!(socket.bind(LOCAL_PORT), Ok(()));

        assert!(!socket.can_recv());
        assert_eq!(socket.recv(), Err(RecvError::Exhausted));

        assert!(socket.accepts(cx, &REMOTE_IP_REPR, &REMOTE_UDP_REPR));
        socket.process(
            cx,
            PacketMeta::default(),
            &REMOTE_IP_REPR,
            &REMOTE_UDP_REPR,
            PAYLOAD,
        );
        assert!(socket.can_recv());

        assert!(socket.accepts(cx, &REMOTE_IP_REPR, &REMOTE_UDP_REPR));
        socket.process(
            cx,
            PacketMeta::default(),
            &REMOTE_IP_REPR,
            &REMOTE_UDP_REPR,
            PAYLOAD,
        );

        assert_eq!(socket.recv(), Ok((&b"abcdef"[..], REMOTE_END.into())));
        assert!(!socket.can_recv());
    }

    #[rstest]
    #[case::ip(Medium::Ip)]
    #[cfg(feature = "medium-ip")]
    #[case::ethernet(Medium::Ethernet)]
    #[cfg(feature = "medium-ethernet")]
    #[case::ieee802154(Medium::Ieee802154)]
    #[cfg(feature = "medium-ieee802154")]
    fn test_peek_process(#[case] medium: Medium) {
        let (mut iface, _, _) = setup(medium);
        let cx = iface.context();

        let mut socket = socket(buffer(1), buffer(0));

        assert_eq!(socket.bind(LOCAL_PORT), Ok(()));

        assert_eq!(socket.peek(), Err(RecvError::Exhausted));

        socket.process(
            cx,
            PacketMeta::default(),
            &REMOTE_IP_REPR,
            &REMOTE_UDP_REPR,
            PAYLOAD,
        );
        assert_eq!(socket.peek(), Ok((&b"abcdef"[..], &REMOTE_END.into(),)));
        assert_eq!(socket.recv(), Ok((&b"abcdef"[..], REMOTE_END.into(),)));
        assert_eq!(socket.peek(), Err(RecvError::Exhausted));
    }

    #[rstest]
    #[case::ip(Medium::Ip)]
    #[cfg(feature = "medium-ip")]
    #[case::ethernet(Medium::Ethernet)]
    #[cfg(feature = "medium-ethernet")]
    #[case::ieee802154(Medium::Ieee802154)]
    #[cfg(feature = "medium-ieee802154")]
    fn test_recv_truncated_slice(#[case] medium: Medium) {
        let (mut iface, _, _) = setup(medium);
        let cx = iface.context();

        let mut socket = socket(buffer(1), buffer(0));

        assert_eq!(socket.bind(LOCAL_PORT), Ok(()));

        assert!(socket.accepts(cx, &REMOTE_IP_REPR, &REMOTE_UDP_REPR));
        socket.process(
            cx,
            PacketMeta::default(),
            &REMOTE_IP_REPR,
            &REMOTE_UDP_REPR,
            PAYLOAD,
        );

        let mut slice = [0; 4];
        assert_eq!(socket.recv_slice(&mut slice[..]), Err(RecvError::Truncated));
    }

    #[rstest]
    #[case::ip(Medium::Ip)]
    #[cfg(feature = "medium-ip")]
    #[case::ethernet(Medium::Ethernet)]
    #[cfg(feature = "medium-ethernet")]
    #[case::ieee802154(Medium::Ieee802154)]
    #[cfg(feature = "medium-ieee802154")]
    fn test_peek_truncated_slice(#[case] medium: Medium) {
        let (mut iface, _, _) = setup(medium);
        let cx = iface.context();

        let mut socket = socket(buffer(1), buffer(0));

        assert_eq!(socket.bind(LOCAL_PORT), Ok(()));

        socket.process(
            cx,
            PacketMeta::default(),
            &REMOTE_IP_REPR,
            &REMOTE_UDP_REPR,
            PAYLOAD,
        );

        let mut slice = [0; 4];
        assert_eq!(socket.peek_slice(&mut slice[..]), Err(RecvError::Truncated));
        assert_eq!(socket.recv_slice(&mut slice[..]), Err(RecvError::Truncated));
        assert_eq!(socket.peek_slice(&mut slice[..]), Err(RecvError::Exhausted));
    }

    #[rstest]
    #[case::ip(Medium::Ip)]
    #[cfg(feature = "medium-ip")]
    #[case::ethernet(Medium::Ethernet)]
    #[cfg(feature = "medium-ethernet")]
    #[case::ieee802154(Medium::Ieee802154)]
    #[cfg(feature = "medium-ieee802154")]
    fn test_set_hop_limit(#[case] medium: Medium) {
        let (mut iface, _, _) = setup(medium);
        let cx = iface.context();

        let mut s = socket(buffer(0), buffer(1));

        assert_eq!(s.bind(LOCAL_END), Ok(()));

        s.set_hop_limit(Some(0x2a));
        assert_eq!(s.send_slice(b"abcdef", REMOTE_END), Ok(()));
        assert_eq!(
            s.dispatch(cx, |_, _, (ip_repr, _, _)| {
                assert_eq!(
                    ip_repr,
                    IpReprIpvX(IpvXRepr {
                        src_addr: LOCAL_ADDR,
                        dst_addr: REMOTE_ADDR,
                        next_header: IpProtocol::Udp,
                        payload_len: 8 + 6,
                        hop_limit: 0x2a,
                    })
                );
                Ok::<_, ()>(())
            }),
            Ok(())
        );
    }

    #[rstest]
    #[case::ip(Medium::Ip)]
    #[cfg(feature = "medium-ip")]
    #[case::ethernet(Medium::Ethernet)]
    #[cfg(feature = "medium-ethernet")]
    #[case::ieee802154(Medium::Ieee802154)]
    #[cfg(feature = "medium-ieee802154")]
    fn test_doesnt_accept_wrong_port(#[case] medium: Medium) {
        let (mut iface, _, _) = setup(medium);
        let cx = iface.context();

        let mut socket = socket(buffer(1), buffer(0));

        assert_eq!(socket.bind(LOCAL_PORT), Ok(()));

        let mut udp_repr = REMOTE_UDP_REPR;
        assert!(socket.accepts(cx, &REMOTE_IP_REPR, &udp_repr));
        udp_repr.dst_port += 1;
        assert!(!socket.accepts(cx, &REMOTE_IP_REPR, &udp_repr));
    }

    #[rstest]
    #[case::ip(Medium::Ip)]
    #[cfg(feature = "medium-ip")]
    #[case::ethernet(Medium::Ethernet)]
    #[cfg(feature = "medium-ethernet")]
    #[case::ieee802154(Medium::Ieee802154)]
    #[cfg(feature = "medium-ieee802154")]
    fn test_doesnt_accept_wrong_ip(#[case] medium: Medium) {
        let (mut iface, _, _) = setup(medium);
        let cx = iface.context();

        let mut port_bound_socket = socket(buffer(1), buffer(0));
        assert_eq!(port_bound_socket.bind(LOCAL_PORT), Ok(()));
        assert!(port_bound_socket.accepts(cx, &BAD_IP_REPR, &REMOTE_UDP_REPR));

        let mut ip_bound_socket = socket(buffer(1), buffer(0));
        assert_eq!(ip_bound_socket.bind(LOCAL_END), Ok(()));
        assert!(!ip_bound_socket.accepts(cx, &BAD_IP_REPR, &REMOTE_UDP_REPR));
    }

    #[test]
    fn test_send_large_packet() {
        // buffer(4) creates a payload buffer of size 16*4
        let mut socket = socket(buffer(0), buffer(4));
        assert_eq!(socket.bind(LOCAL_END), Ok(()));

        let too_large = b"0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdefx";
        assert_eq!(
            socket.send_slice(too_large, REMOTE_END),
            Err(SendError::BufferFull)
        );
        assert_eq!(socket.send_slice(&too_large[..16 * 4], REMOTE_END), Ok(()));
    }

    #[rstest]
    #[case::ip(Medium::Ip)]
    #[cfg(feature = "medium-ip")]
    #[case::ethernet(Medium::Ethernet)]
    #[cfg(feature = "medium-ethernet")]
    #[case::ieee802154(Medium::Ieee802154)]
    #[cfg(feature = "medium-ieee802154")]
    fn test_process_empty_payload(#[case] medium: Medium) {
        let meta = Box::leak(Box::new([PacketMetadata::EMPTY]));
        let recv_buffer = PacketBuffer::new(&mut meta[..], vec![]);
        let mut socket = socket(recv_buffer, buffer(0));

        let (mut iface, _, _) = setup(medium);
        let cx = iface.context();

        assert_eq!(socket.bind(LOCAL_PORT), Ok(()));

        let repr = UdpRepr {
            src_port: REMOTE_PORT,
            dst_port: LOCAL_PORT,
        };
        socket.process(cx, PacketMeta::default(), &REMOTE_IP_REPR, &repr, &[]);
        assert_eq!(socket.recv(), Ok((&[][..], REMOTE_END.into())));
    }

    /// LEANDROS: `set_rx_limit`: as many datagrams as Linux 7.3 keeps with a receive buffer of 8192, one of any size, and room again
    /// after a read. Without a limit the buffer decides.
    #[rstest]
    #[case::ethernet(Medium::Ethernet)]
    #[cfg(feature = "medium-ethernet")]
    fn the_receive_limit_counts_packets(#[case] medium: Medium) {
        let (mut iface, _, _) = setup(medium);
        let repr = UdpRepr { src_port: REMOTE_PORT, dst_port: LOCAL_PORT };
        let data = [7u8; 8000];
        for (limit, len, kept) in [(Some(8192), 1, 8), (Some(8192), 100, 8), (Some(8192), 1000, 3), (Some(8192), 3000, 1), (Some(8192), 8000, 1), (Some(2304), 1, 2), (None, 100, 20)] {
            let rx = PacketBuffer::new(vec![PacketMetadata::EMPTY; 20], vec![0; 160_000]);
            let mut socket = socket(rx, buffer(0));
            assert_eq!(socket.bind(LOCAL_PORT), Ok(()));
            socket.set_rx_limit(limit);
            let mut fill = |s: &mut Socket<'static>| for _ in 0..30 {
                s.process(iface.context(), PacketMeta::default(), &REMOTE_IP_REPR, &repr, &data[..len]);
            };
            fill(&mut socket);
            assert!(socket.recv().is_ok());
            fill(&mut socket);
            let mut n = 0;
            while socket.recv().is_ok_and(|(d, _)| d.len() == len) { n += 1; }
            assert_eq!(n, kept, "{limit:?}, {len} bytes");
            assert_eq!(socket.rx_charged, 0);
        }
    }

    #[test]
    fn test_closing() {
        let meta = Box::leak(Box::new([PacketMetadata::EMPTY]));
        let recv_buffer = PacketBuffer::new(&mut meta[..], vec![]);
        let mut socket = socket(recv_buffer, buffer(0));
        assert_eq!(socket.bind(LOCAL_PORT), Ok(()));

        assert!(socket.is_open());
        socket.close();
        assert!(!socket.is_open());
    }
}
