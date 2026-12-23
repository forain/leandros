//! What the kernel answers to an option of setsockopt, prctl, madvise and
//! fcntl that it does not implement.
//!
//! The implemented options are handled where they always were; only the last
//! arm of each call asks here. An option in the tables is `Ignored` (accepted
//! without effect, with the reason why that is harmless) or gets the errno a
//! Linux without the feature gives. A number that is in no table is unknown:
//! it gets Linux's errno for an unknown option when [`set_strict`] is on, and
//! is accepted otherwise.
//!
//! Every answer given here is counted; `/proc/kmemstat` prints the counters,
//! so a run of a program shows which options it really sets.

#![cfg_attr(not(test), no_std)]

use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering::Relaxed};

pub const ENOENT: i32 = -2;
pub const EINVAL: i32 = -22;
pub const ENOPROTOOPT: i32 = -92;
pub const EOPNOTSUPP: i32 = -95;

pub const SOL_IP: usize = 0;
pub const SOL_SOCKET: usize = 1;
pub const SOL_TCP: usize = 6;
pub const SOL_UDP: usize = 17;
pub const SOL_IPV6: usize = 41;
pub const SOL_RAW: usize = 255;
pub const SOL_NETLINK: usize = 270;
pub const SOL_TLS: usize = 282;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Verdict {
    /// Implemented by the call itself. It comes here only for an object the
    /// implementation does not cover, and is accepted then.
    Real,
    /// Accepted without effect, and why that is harmless.
    Ignored(&'static str),
    /// Refused with this (negative) errno.
    Errno(i32),
}
use Verdict::{Errno, Ignored, Real};

struct Opt { level: usize, num: usize, name: &'static str, verdict: Verdict }
const fn o(level: usize, num: usize, name: &'static str, verdict: Verdict) -> Opt { Opt { level, num, name, verdict } }

/// setsockopt options by level.
const SOCK: &[Opt] = &[
    o(SOL_SOCKET, 1, "SO_DEBUG", Ignored("a debug hint")),
    o(SOL_SOCKET, 2, "SO_REUSEADDR", Real),
    o(SOL_SOCKET, 3, "SO_TYPE", Errno(ENOPROTOOPT)), // read only
    o(SOL_SOCKET, 4, "SO_ERROR", Errno(ENOPROTOOPT)), // read only
    o(SOL_SOCKET, 5, "SO_DONTROUTE", Errno(ENOPROTOOPT)), // the routing table is always used
    o(SOL_SOCKET, 6, "SO_BROADCAST", Real),
    o(SOL_SOCKET, 7, "SO_SNDBUF", Real),
    o(SOL_SOCKET, 8, "SO_RCVBUF", Ignored("the receive buffers have a fixed size")),
    o(SOL_SOCKET, 9, "SO_KEEPALIVE", Real),
    o(SOL_SOCKET, 10, "SO_OOBINLINE", Ignored("urgent data always arrives in line")),
    o(SOL_SOCKET, 11, "SO_NO_CHECK", Ignored("checksums are always sent")),
    o(SOL_SOCKET, 12, "SO_PRIORITY", Ignored("there is one transmit queue")),
    o(SOL_SOCKET, 13, "SO_LINGER", Ignored("close never waits and never resets")),
    o(SOL_SOCKET, 14, "SO_BSDCOMPAT", Ignored("Linux ignores it too")),
    o(SOL_SOCKET, 15, "SO_REUSEPORT", Real),
    o(SOL_SOCKET, 16, "SO_PASSCRED", Real),
    o(SOL_SOCKET, 17, "SO_PEERCRED", Errno(ENOPROTOOPT)), // read only
    o(SOL_SOCKET, 18, "SO_RCVLOWAT", Ignored("a read returns with the first byte")),
    o(SOL_SOCKET, 19, "SO_SNDLOWAT", Errno(ENOPROTOOPT)), // Linux refuses it too
    o(SOL_SOCKET, 20, "SO_RCVTIMEO_OLD", Real),
    o(SOL_SOCKET, 21, "SO_SNDTIMEO_OLD", Real),
    o(SOL_SOCKET, 22, "SO_SECURITY_AUTHENTICATION", Errno(ENOPROTOOPT)),
    o(SOL_SOCKET, 23, "SO_SECURITY_ENCRYPTION_TRANSPORT", Errno(ENOPROTOOPT)),
    o(SOL_SOCKET, 24, "SO_SECURITY_ENCRYPTION_NETWORK", Errno(ENOPROTOOPT)),
    o(SOL_SOCKET, 25, "SO_BINDTODEVICE", Errno(ENOPROTOOPT)),
    o(SOL_SOCKET, 26, "SO_ATTACH_FILTER", Errno(ENOPROTOOPT)),
    o(SOL_SOCKET, 27, "SO_DETACH_FILTER", Errno(ENOENT)), // no filter is ever attached
    o(SOL_SOCKET, 28, "SO_PEERNAME", Errno(ENOPROTOOPT)), // read only
    o(SOL_SOCKET, 29, "SO_TIMESTAMP_OLD", Ignored("the control message is missing, which a reader sees")),
    o(SOL_SOCKET, 30, "SO_ACCEPTCONN", Errno(ENOPROTOOPT)), // read only
    o(SOL_SOCKET, 31, "SO_PEERSEC", Errno(ENOPROTOOPT)), // read only
    o(SOL_SOCKET, 32, "SO_SNDBUFFORCE", Ignored("the send buffers keep their size")),
    o(SOL_SOCKET, 33, "SO_RCVBUFFORCE", Ignored("the receive buffers have a fixed size")),
    o(SOL_SOCKET, 34, "SO_PASSSEC", Ignored("there are no security labels")),
    o(SOL_SOCKET, 35, "SO_TIMESTAMPNS_OLD", Ignored("the control message is missing, which a reader sees")),
    o(SOL_SOCKET, 36, "SO_MARK", Ignored("nothing reads marks; the caller's right is checked first")),
    o(SOL_SOCKET, 37, "SO_TIMESTAMPING_OLD", Errno(ENOPROTOOPT)),
    o(SOL_SOCKET, 38, "SO_PROTOCOL", Errno(ENOPROTOOPT)), // read only
    o(SOL_SOCKET, 39, "SO_DOMAIN", Errno(ENOPROTOOPT)), // read only
    o(SOL_SOCKET, 40, "SO_RXQ_OVFL", Ignored("the control message is missing, which a reader sees")),
    o(SOL_SOCKET, 41, "SO_WIFI_STATUS", Errno(ENOPROTOOPT)),
    o(SOL_SOCKET, 42, "SO_PEEK_OFF", Errno(EOPNOTSUPP)),
    o(SOL_SOCKET, 43, "SO_NOFCS", Errno(ENOPROTOOPT)),
    o(SOL_SOCKET, 44, "SO_LOCK_FILTER", Errno(ENOPROTOOPT)),
    o(SOL_SOCKET, 45, "SO_SELECT_ERR_QUEUE", Ignored("poll reports the error queue as POLLERR")),
    o(SOL_SOCKET, 46, "SO_BUSY_POLL", Ignored("a latency hint")),
    o(SOL_SOCKET, 47, "SO_MAX_PACING_RATE", Ignored("sends are not paced")),
    o(SOL_SOCKET, 48, "SO_BPF_EXTENSIONS", Errno(ENOPROTOOPT)), // read only
    o(SOL_SOCKET, 49, "SO_INCOMING_CPU", Ignored("a placement hint")),
    o(SOL_SOCKET, 50, "SO_ATTACH_BPF", Errno(ENOPROTOOPT)),
    o(SOL_SOCKET, 51, "SO_ATTACH_REUSEPORT_CBPF", Errno(ENOPROTOOPT)),
    o(SOL_SOCKET, 52, "SO_ATTACH_REUSEPORT_EBPF", Errno(ENOPROTOOPT)),
    o(SOL_SOCKET, 53, "SO_CNX_ADVICE", Ignored("a routing hint")),
    o(SOL_SOCKET, 54, "SCM_TIMESTAMPING_OPT_STATS", Errno(ENOPROTOOPT)),
    o(SOL_SOCKET, 55, "SO_MEMINFO", Errno(ENOPROTOOPT)), // read only
    o(SOL_SOCKET, 56, "SO_INCOMING_NAPI_ID", Errno(ENOPROTOOPT)), // read only
    o(SOL_SOCKET, 57, "SO_COOKIE", Errno(ENOPROTOOPT)), // read only
    o(SOL_SOCKET, 58, "SCM_TIMESTAMPING_PKTINFO", Errno(ENOPROTOOPT)),
    o(SOL_SOCKET, 59, "SO_PEERGROUPS", Errno(ENOPROTOOPT)), // read only
    o(SOL_SOCKET, 60, "SO_ZEROCOPY", Errno(ENOPROTOOPT)),
    o(SOL_SOCKET, 61, "SO_TXTIME", Errno(ENOPROTOOPT)),
    o(SOL_SOCKET, 62, "SO_BINDTOIFINDEX", Errno(ENOPROTOOPT)),
    o(SOL_SOCKET, 63, "SO_TIMESTAMP_NEW", Ignored("the control message is missing, which a reader sees")),
    o(SOL_SOCKET, 64, "SO_TIMESTAMPNS_NEW", Ignored("the control message is missing, which a reader sees")),
    o(SOL_SOCKET, 65, "SO_TIMESTAMPING_NEW", Errno(ENOPROTOOPT)),
    o(SOL_SOCKET, 66, "SO_RCVTIMEO_NEW", Real),
    o(SOL_SOCKET, 67, "SO_SNDTIMEO_NEW", Real),
    o(SOL_SOCKET, 68, "SO_DETACH_REUSEPORT_BPF", Errno(ENOENT)), // no program is ever attached
    o(SOL_SOCKET, 69, "SO_PREFER_BUSY_POLL", Ignored("a latency hint")),
    o(SOL_SOCKET, 70, "SO_BUSY_POLL_BUDGET", Ignored("a latency hint")),
    o(SOL_SOCKET, 71, "SO_NETNS_COOKIE", Errno(ENOPROTOOPT)), // read only
    o(SOL_SOCKET, 72, "SO_BUF_LOCK", Ignored("the buffers are never resized")),
    o(SOL_SOCKET, 73, "SO_RESERVE_MEM", Errno(ENOPROTOOPT)),
    o(SOL_SOCKET, 74, "SO_TXREHASH", Ignored("there is one transmit queue")),
    o(SOL_SOCKET, 75, "SO_RCVMARK", Errno(ENOPROTOOPT)),
    o(SOL_SOCKET, 76, "SO_PASSPIDFD", Errno(ENOPROTOOPT)),
    o(SOL_SOCKET, 77, "SO_PEERPIDFD", Errno(ENOPROTOOPT)), // read only
    o(SOL_SOCKET, 78, "SO_DEVMEM_LINEAR", Errno(ENOPROTOOPT)),
    o(SOL_SOCKET, 79, "SO_DEVMEM_DMABUF", Errno(ENOPROTOOPT)),
    o(SOL_SOCKET, 80, "SO_DEVMEM_DONTNEED", Errno(ENOPROTOOPT)),
    o(SOL_SOCKET, 81, "SCM_TS_OPT_ID", Errno(ENOPROTOOPT)),
    o(SOL_SOCKET, 82, "SO_RCVPRIORITY", Errno(ENOPROTOOPT)),
    o(SOL_SOCKET, 83, "SO_PASSRIGHTS", Errno(ENOPROTOOPT)),
    o(SOL_SOCKET, 84, "SO_INQ", Errno(ENOPROTOOPT)),
    o(SOL_SOCKET, 85, "SO_RIGHTS_NOTRUNC", Errno(ENOPROTOOPT)),
    o(SOL_IP, 1, "IP_TOS", Real),
    o(SOL_IP, 2, "IP_TTL", Real),
    o(SOL_IP, 3, "IP_HDRINCL", Errno(ENOPROTOOPT)),
    o(SOL_IP, 4, "IP_OPTIONS", Errno(ENOPROTOOPT)),
    o(SOL_IP, 5, "IP_ROUTER_ALERT", Errno(ENOPROTOOPT)),
    o(SOL_IP, 6, "IP_RECVOPTS", Ignored("the control message is missing, which a reader sees")),
    o(SOL_IP, 7, "IP_RETOPTS", Ignored("the control message is missing, which a reader sees")),
    o(SOL_IP, 8, "IP_PKTINFO", Real),
    o(SOL_IP, 9, "IP_PKTOPTIONS", Errno(ENOPROTOOPT)), // read only
    o(SOL_IP, 10, "IP_MTU_DISCOVER", Real),
    o(SOL_IP, 11, "IP_RECVERR", Real),
    o(SOL_IP, 12, "IP_RECVTTL", Real),
    o(SOL_IP, 13, "IP_RECVTOS", Real),
    o(SOL_IP, 14, "IP_MTU", Errno(ENOPROTOOPT)), // read only
    o(SOL_IP, 15, "IP_FREEBIND", Ignored("bind still refuses an address that is not here")),
    o(SOL_IP, 16, "IP_IPSEC_POLICY", Errno(ENOPROTOOPT)),
    o(SOL_IP, 17, "IP_XFRM_POLICY", Errno(ENOPROTOOPT)),
    o(SOL_IP, 18, "IP_PASSSEC", Ignored("there are no security labels")),
    o(SOL_IP, 19, "IP_TRANSPARENT", Errno(ENOPROTOOPT)),
    o(SOL_IP, 20, "IP_RECVORIGDSTADDR", Errno(ENOPROTOOPT)),
    o(SOL_IP, 21, "IP_MINTTL", Errno(ENOPROTOOPT)),
    o(SOL_IP, 22, "IP_NODEFRAG", Errno(ENOPROTOOPT)),
    o(SOL_IP, 23, "IP_CHECKSUM", Ignored("the control message is missing, which a reader sees")),
    o(SOL_IP, 24, "IP_BIND_ADDRESS_NO_PORT", Ignored("the port is taken at bind instead of connect")),
    o(SOL_IP, 25, "IP_RECVFRAGSIZE", Ignored("the control message is missing, which a reader sees")),
    o(SOL_IP, 26, "IP_RECVERR_RFC4884", Errno(ENOPROTOOPT)),
    o(SOL_IP, 32, "IP_MULTICAST_IF", Real),
    o(SOL_IP, 33, "IP_MULTICAST_TTL", Real),
    o(SOL_IP, 34, "IP_MULTICAST_LOOP", Real),
    o(SOL_IP, 35, "IP_ADD_MEMBERSHIP", Real),
    o(SOL_IP, 36, "IP_DROP_MEMBERSHIP", Real),
    o(SOL_IP, 37, "IP_UNBLOCK_SOURCE", Real),
    o(SOL_IP, 38, "IP_BLOCK_SOURCE", Real),
    o(SOL_IP, 39, "IP_ADD_SOURCE_MEMBERSHIP", Real),
    o(SOL_IP, 40, "IP_DROP_SOURCE_MEMBERSHIP", Real),
    o(SOL_IP, 41, "IP_MSFILTER", Real),
    o(SOL_IP, 42, "MCAST_JOIN_GROUP", Real),
    o(SOL_IP, 43, "MCAST_BLOCK_SOURCE", Real),
    o(SOL_IP, 44, "MCAST_UNBLOCK_SOURCE", Real),
    o(SOL_IP, 45, "MCAST_LEAVE_GROUP", Real),
    o(SOL_IP, 46, "MCAST_JOIN_SOURCE_GROUP", Real),
    o(SOL_IP, 47, "MCAST_LEAVE_SOURCE_GROUP", Real),
    o(SOL_IP, 48, "MCAST_MSFILTER", Real),
    o(SOL_IP, 49, "IP_MULTICAST_ALL", Real),
    o(SOL_IP, 50, "IP_UNICAST_IF", Errno(ENOPROTOOPT)),
    o(SOL_IP, 51, "IP_LOCAL_PORT_RANGE", Errno(ENOPROTOOPT)),
    o(SOL_IP, 52, "IP_PROTOCOL", Errno(ENOPROTOOPT)), // read only
    o(SOL_IP, 64, "IPT_SO_SET_REPLACE", Errno(ENOPROTOOPT)),
    o(SOL_IP, 65, "IPT_SO_SET_ADD_COUNTERS", Errno(ENOPROTOOPT)),
    o(SOL_IP, 96, "ARPT_SO_SET_REPLACE", Errno(ENOPROTOOPT)),
    o(SOL_IP, 97, "ARPT_SO_SET_ADD_COUNTERS", Errno(ENOPROTOOPT)),
    o(SOL_IP, 128, "EBT_SO_SET_ENTRIES", Errno(ENOPROTOOPT)),
    o(SOL_IP, 129, "EBT_SO_SET_COUNTERS", Errno(ENOPROTOOPT)),
    o(SOL_TCP, 1, "TCP_NODELAY", Real),
    o(SOL_TCP, 2, "TCP_MAXSEG", Ignored("the segment size follows the path MTU")),
    o(SOL_TCP, 3, "TCP_CORK", Ignored("a partial segment is sent at once")),
    o(SOL_TCP, 4, "TCP_KEEPIDLE", Real),
    o(SOL_TCP, 5, "TCP_KEEPINTVL", Real),
    o(SOL_TCP, 6, "TCP_KEEPCNT", Real),
    o(SOL_TCP, 7, "TCP_SYNCNT", Ignored("the number of connect attempts is fixed")),
    o(SOL_TCP, 8, "TCP_LINGER2", Ignored("the time in FIN-WAIT-2 is fixed")),
    o(SOL_TCP, 9, "TCP_DEFER_ACCEPT", Ignored("accept returns before the first data, which it may")),
    o(SOL_TCP, 10, "TCP_WINDOW_CLAMP", Ignored("the window has a fixed limit")),
    o(SOL_TCP, 11, "TCP_INFO", Errno(ENOPROTOOPT)), // read only
    o(SOL_TCP, 12, "TCP_QUICKACK", Ignored("an acknowledgement hint")),
    o(SOL_TCP, 13, "TCP_CONGESTION", Errno(ENOENT)), // there is one algorithm without a name
    o(SOL_TCP, 14, "TCP_MD5SIG", Errno(ENOPROTOOPT)),
    o(SOL_TCP, 15, "TCP_COOKIE_TRANSACTIONS", Errno(ENOPROTOOPT)),
    o(SOL_TCP, 16, "TCP_THIN_LINEAR_TIMEOUTS", Ignored("a retransmission hint")),
    o(SOL_TCP, 17, "TCP_THIN_DUPACK", Ignored("a retransmission hint")),
    o(SOL_TCP, 18, "TCP_USER_TIMEOUT", Ignored("the time until a silent peer is given up is fixed")),
    o(SOL_TCP, 19, "TCP_REPAIR", Errno(ENOPROTOOPT)),
    o(SOL_TCP, 20, "TCP_REPAIR_QUEUE", Errno(ENOPROTOOPT)),
    o(SOL_TCP, 21, "TCP_QUEUE_SEQ", Errno(ENOPROTOOPT)),
    o(SOL_TCP, 22, "TCP_REPAIR_OPTIONS", Errno(ENOPROTOOPT)),
    o(SOL_TCP, 23, "TCP_FASTOPEN", Ignored("connections open with the normal handshake")),
    o(SOL_TCP, 24, "TCP_TIMESTAMP", Errno(ENOPROTOOPT)),
    o(SOL_TCP, 25, "TCP_NOTSENT_LOWAT", Ignored("a buffering hint")),
    o(SOL_TCP, 26, "TCP_CC_INFO", Errno(ENOPROTOOPT)), // read only
    o(SOL_TCP, 27, "TCP_SAVE_SYN", Errno(ENOPROTOOPT)),
    o(SOL_TCP, 28, "TCP_SAVED_SYN", Errno(ENOPROTOOPT)), // read only
    o(SOL_TCP, 29, "TCP_REPAIR_WINDOW", Errno(ENOPROTOOPT)),
    o(SOL_TCP, 30, "TCP_FASTOPEN_CONNECT", Ignored("connections open with the normal handshake")),
    o(SOL_TCP, 31, "TCP_ULP", Errno(ENOENT)), // no protocol is registered
    o(SOL_TCP, 32, "TCP_MD5SIG_EXT", Errno(ENOPROTOOPT)),
    o(SOL_TCP, 33, "TCP_FASTOPEN_KEY", Errno(ENOPROTOOPT)),
    o(SOL_TCP, 34, "TCP_FASTOPEN_NO_COOKIE", Ignored("connections open with the normal handshake")),
    o(SOL_TCP, 35, "TCP_ZEROCOPY_RECEIVE", Errno(ENOPROTOOPT)),
    o(SOL_TCP, 36, "TCP_INQ", Errno(ENOPROTOOPT)),
    o(SOL_TCP, 37, "TCP_TX_DELAY", Errno(ENOPROTOOPT)),
    o(SOL_TCP, 38, "TCP_AO_ADD_KEY", Errno(ENOPROTOOPT)),
    o(SOL_TCP, 39, "TCP_AO_DEL_KEY", Errno(ENOPROTOOPT)),
    o(SOL_TCP, 40, "TCP_AO_INFO", Errno(ENOPROTOOPT)),
    o(SOL_TCP, 41, "TCP_AO_GET_KEYS", Errno(ENOPROTOOPT)),
    o(SOL_TCP, 42, "TCP_AO_REPAIR", Errno(ENOPROTOOPT)),
    o(SOL_TCP, 43, "TCP_IS_MPTCP", Errno(ENOPROTOOPT)), // read only
    o(SOL_TCP, 44, "TCP_RTO_MAX_MS", Errno(ENOPROTOOPT)),
    o(SOL_TCP, 45, "TCP_RTO_MIN_US", Errno(ENOPROTOOPT)),
    o(SOL_TCP, 46, "TCP_DELACK_MAX_US", Errno(ENOPROTOOPT)),
    o(SOL_UDP, 1, "UDP_CORK", Errno(ENOPROTOOPT)),
    o(SOL_UDP, 10, "UDPLITE_SEND_CSCOV", Errno(ENOPROTOOPT)),
    o(SOL_UDP, 11, "UDPLITE_RECV_CSCOV", Errno(ENOPROTOOPT)),
    o(SOL_UDP, 100, "UDP_ENCAP", Errno(ENOPROTOOPT)),
    o(SOL_UDP, 101, "UDP_NO_CHECK6_TX", Ignored("checksums are always sent")),
    o(SOL_UDP, 102, "UDP_NO_CHECK6_RX", Errno(ENOPROTOOPT)),
    o(SOL_UDP, 103, "UDP_SEGMENT", Real),
    o(SOL_UDP, 104, "UDP_GRO", Real),
    o(SOL_IPV6, 1, "IPV6_ADDRFORM", Errno(ENOPROTOOPT)),
    o(SOL_IPV6, 2, "IPV6_2292PKTINFO", Errno(ENOPROTOOPT)),
    o(SOL_IPV6, 3, "IPV6_2292HOPOPTS", Errno(ENOPROTOOPT)),
    o(SOL_IPV6, 4, "IPV6_2292DSTOPTS", Errno(ENOPROTOOPT)),
    o(SOL_IPV6, 5, "IPV6_2292RTHDR", Errno(ENOPROTOOPT)),
    o(SOL_IPV6, 6, "IPV6_2292PKTOPTIONS", Errno(ENOPROTOOPT)),
    o(SOL_IPV6, 7, "IPV6_CHECKSUM", Errno(EINVAL)), // as Linux on a raw ICMPv6 socket
    o(SOL_IPV6, 8, "IPV6_2292HOPLIMIT", Errno(ENOPROTOOPT)),
    o(SOL_IPV6, 9, "IPV6_NEXTHOP", Errno(ENOPROTOOPT)),
    o(SOL_IPV6, 10, "IPV6_AUTHHDR", Errno(ENOPROTOOPT)),
    o(SOL_IPV6, 11, "IPV6_FLOWINFO", Errno(ENOPROTOOPT)),
    o(SOL_IPV6, 16, "IPV6_UNICAST_HOPS", Real),
    o(SOL_IPV6, 17, "IPV6_MULTICAST_IF", Real),
    o(SOL_IPV6, 18, "IPV6_MULTICAST_HOPS", Real),
    o(SOL_IPV6, 19, "IPV6_MULTICAST_LOOP", Real),
    o(SOL_IPV6, 20, "IPV6_ADD_MEMBERSHIP", Real),
    o(SOL_IPV6, 21, "IPV6_DROP_MEMBERSHIP", Real),
    o(SOL_IPV6, 22, "IPV6_ROUTER_ALERT", Errno(ENOPROTOOPT)),
    o(SOL_IPV6, 23, "IPV6_MTU_DISCOVER", Real),
    o(SOL_IPV6, 24, "IPV6_MTU", Ignored("the path MTU is used")),
    o(SOL_IPV6, 25, "IPV6_RECVERR", Real),
    o(SOL_IPV6, 26, "IPV6_V6ONLY", Real),
    o(SOL_IPV6, 27, "IPV6_JOIN_ANYCAST", Errno(ENOPROTOOPT)),
    o(SOL_IPV6, 28, "IPV6_LEAVE_ANYCAST", Errno(ENOPROTOOPT)),
    o(SOL_IPV6, 29, "IPV6_MULTICAST_ALL", Real),
    o(SOL_IPV6, 30, "IPV6_ROUTER_ALERT_ISOLATE", Errno(ENOPROTOOPT)),
    o(SOL_IPV6, 31, "IPV6_RECVERR_RFC4884", Errno(ENOPROTOOPT)),
    o(SOL_IPV6, 32, "IPV6_FLOWLABEL_MGR", Errno(ENOPROTOOPT)),
    o(SOL_IPV6, 33, "IPV6_FLOWINFO_SEND", Ignored("the flow label is zero")),
    o(SOL_IPV6, 34, "IPV6_IPSEC_POLICY", Errno(ENOPROTOOPT)),
    o(SOL_IPV6, 35, "IPV6_XFRM_POLICY", Errno(ENOPROTOOPT)),
    o(SOL_IPV6, 36, "IPV6_HDRINCL", Errno(ENOPROTOOPT)),
    o(SOL_IPV6, 42, "MCAST_JOIN_GROUP", Real),
    o(SOL_IPV6, 43, "MCAST_BLOCK_SOURCE", Real),
    o(SOL_IPV6, 44, "MCAST_UNBLOCK_SOURCE", Real),
    o(SOL_IPV6, 45, "MCAST_LEAVE_GROUP", Real),
    o(SOL_IPV6, 46, "MCAST_JOIN_SOURCE_GROUP", Real),
    o(SOL_IPV6, 47, "MCAST_LEAVE_SOURCE_GROUP", Real),
    o(SOL_IPV6, 48, "MCAST_MSFILTER", Real),
    o(SOL_IPV6, 49, "IPV6_RECVPKTINFO", Real),
    o(SOL_IPV6, 50, "IPV6_PKTINFO", Real),
    o(SOL_IPV6, 51, "IPV6_RECVHOPLIMIT", Real),
    o(SOL_IPV6, 52, "IPV6_HOPLIMIT", Errno(ENOPROTOOPT)),
    o(SOL_IPV6, 53, "IPV6_RECVHOPOPTS", Ignored("the control message is missing, which a reader sees")),
    o(SOL_IPV6, 54, "IPV6_HOPOPTS", Errno(ENOPROTOOPT)),
    o(SOL_IPV6, 55, "IPV6_RTHDRDSTOPTS", Errno(ENOPROTOOPT)),
    o(SOL_IPV6, 56, "IPV6_RECVRTHDR", Ignored("the control message is missing, which a reader sees")),
    o(SOL_IPV6, 57, "IPV6_RTHDR", Errno(ENOPROTOOPT)),
    o(SOL_IPV6, 58, "IPV6_RECVDSTOPTS", Ignored("the control message is missing, which a reader sees")),
    o(SOL_IPV6, 59, "IPV6_DSTOPTS", Errno(ENOPROTOOPT)),
    o(SOL_IPV6, 60, "IPV6_RECVPATHMTU", Ignored("the control message is missing, which a reader sees")),
    o(SOL_IPV6, 61, "IPV6_PATHMTU", Errno(ENOPROTOOPT)), // read only
    o(SOL_IPV6, 62, "IPV6_DONTFRAG", Real),
    o(SOL_IPV6, 64, "IP6T_SO_SET_REPLACE", Errno(ENOPROTOOPT)),
    o(SOL_IPV6, 65, "IP6T_SO_SET_ADD_COUNTERS", Errno(ENOPROTOOPT)),
    o(SOL_IPV6, 66, "IPV6_RECVTCLASS", Real),
    o(SOL_IPV6, 67, "IPV6_TCLASS", Real),
    o(SOL_IPV6, 70, "IPV6_AUTOFLOWLABEL", Ignored("the flow label is zero")),
    o(SOL_IPV6, 72, "IPV6_ADDR_PREFERENCES", Ignored("a hint for the source address")),
    o(SOL_IPV6, 73, "IPV6_MINHOPCOUNT", Errno(ENOPROTOOPT)),
    o(SOL_IPV6, 74, "IPV6_RECVORIGDSTADDR", Errno(ENOPROTOOPT)),
    o(SOL_IPV6, 75, "IPV6_TRANSPARENT", Errno(ENOPROTOOPT)),
    o(SOL_IPV6, 76, "IPV6_UNICAST_IF", Errno(ENOPROTOOPT)),
    o(SOL_IPV6, 77, "IPV6_RECVFRAGSIZE", Ignored("the control message is missing, which a reader sees")),
    o(SOL_IPV6, 78, "IPV6_FREEBIND", Ignored("bind still refuses an address that is not here")),
    o(SOL_RAW, 1, "ICMP_FILTER", Ignored("the reader gets more messages and looks at the type itself")),
    o(SOL_RAW, 7, "IPV6_CHECKSUM", Ignored("the checksum of ICMPv6 is always filled in")),
    o(SOL_NETLINK, 1, "NETLINK_ADD_MEMBERSHIP", Real),
    o(SOL_NETLINK, 2, "NETLINK_DROP_MEMBERSHIP", Real),
    o(SOL_NETLINK, 3, "NETLINK_PKTINFO", Ignored("the control message is missing, which a reader sees")),
    o(SOL_NETLINK, 4, "NETLINK_BROADCAST_ERROR", Ignored("an overrun is reported to the reader in any case")),
    o(SOL_NETLINK, 5, "NETLINK_NO_ENOBUFS", Ignored("an overrun is still reported")),
    o(SOL_NETLINK, 6, "NETLINK_RX_RING", Errno(ENOPROTOOPT)),
    o(SOL_NETLINK, 7, "NETLINK_TX_RING", Errno(ENOPROTOOPT)),
    o(SOL_NETLINK, 8, "NETLINK_LISTEN_ALL_NSID", Ignored("only the own namespace is heard")),
    o(SOL_NETLINK, 9, "NETLINK_LIST_MEMBERSHIPS", Errno(ENOPROTOOPT)), // read only
    o(SOL_NETLINK, 10, "NETLINK_CAP_ACK", Ignored("an error always carries the whole request")),
    o(SOL_NETLINK, 11, "NETLINK_EXT_ACK", Ignored("the attributes are missing, which a reader sees")),
    o(SOL_NETLINK, 12, "NETLINK_GET_STRICT_CHK", Ignored("programs look at each entry of a dump themselves")),
    o(SOL_TLS, 1, "TLS_TX", Errno(ENOPROTOOPT)),
    o(SOL_TLS, 2, "TLS_RX", Errno(ENOPROTOOPT)),
    o(SOL_TLS, 3, "TLS_TX_ZEROCOPY_RO", Errno(ENOPROTOOPT)),
    o(SOL_TLS, 4, "TLS_RX_EXPECT_NO_PAD", Errno(ENOPROTOOPT)),
];

/// prctl options.
const PRCTL: &[Opt] = &[
    o(0, 1, "PR_SET_PDEATHSIG", Real),
    o(0, 2, "PR_GET_PDEATHSIG", Real),
    o(0, 3, "PR_GET_DUMPABLE", Real),
    o(0, 4, "PR_SET_DUMPABLE", Real),
    o(0, 5, "PR_GET_UNALIGN", Errno(EINVAL)),
    o(0, 6, "PR_SET_UNALIGN", Errno(EINVAL)),
    o(0, 7, "PR_GET_KEEPCAPS", Real),
    o(0, 8, "PR_SET_KEEPCAPS", Real),
    o(0, 9, "PR_GET_FPEMU", Errno(EINVAL)),
    o(0, 10, "PR_SET_FPEMU", Errno(EINVAL)),
    o(0, 11, "PR_GET_FPEXC", Errno(EINVAL)),
    o(0, 12, "PR_SET_FPEXC", Errno(EINVAL)),
    o(0, 13, "PR_GET_TIMING", Real),
    o(0, 14, "PR_SET_TIMING", Real),
    o(0, 15, "PR_SET_NAME", Real),
    o(0, 16, "PR_GET_NAME", Real),
    o(0, 19, "PR_GET_ENDIAN", Errno(EINVAL)),
    o(0, 20, "PR_SET_ENDIAN", Errno(EINVAL)),
    o(0, 21, "PR_GET_SECCOMP", Real),
    o(0, 22, "PR_SET_SECCOMP", Real),
    o(0, 23, "PR_CAPBSET_READ", Real),
    o(0, 24, "PR_CAPBSET_DROP", Real),
    o(0, 25, "PR_GET_TSC", Errno(EINVAL)),
    o(0, 26, "PR_SET_TSC", Errno(EINVAL)),
    o(0, 27, "PR_GET_SECUREBITS", Real),
    o(0, 28, "PR_SET_SECUREBITS", Real),
    o(0, 29, "PR_SET_TIMERSLACK", Ignored("timers have no slack")),
    o(0, 30, "PR_GET_TIMERSLACK", Real),
    o(0, 31, "PR_TASK_PERF_EVENTS_DISABLE", Ignored("there are no perf events")),
    o(0, 32, "PR_TASK_PERF_EVENTS_ENABLE", Ignored("there are no perf events")),
    o(0, 33, "PR_MCE_KILL", Ignored("memory errors are not reported to programs")),
    o(0, 34, "PR_MCE_KILL_GET", Real),
    o(0, 35, "PR_SET_MM", Real),
    o(0, 36, "PR_SET_CHILD_SUBREAPER", Real),
    o(0, 37, "PR_GET_CHILD_SUBREAPER", Real),
    o(0, 38, "PR_SET_NO_NEW_PRIVS", Real),
    o(0, 39, "PR_GET_NO_NEW_PRIVS", Real),
    o(0, 40, "PR_GET_TID_ADDRESS", Errno(EINVAL)),
    o(0, 41, "PR_SET_THP_DISABLE", Ignored("there are no huge pages")),
    o(0, 42, "PR_GET_THP_DISABLE", Real),
    o(0, 43, "PR_MPX_ENABLE_MANAGEMENT", Errno(EINVAL)),
    o(0, 44, "PR_MPX_DISABLE_MANAGEMENT", Errno(EINVAL)),
    o(0, 45, "PR_SET_FP_MODE", Errno(EINVAL)),
    o(0, 46, "PR_GET_FP_MODE", Errno(EINVAL)),
    o(0, 47, "PR_CAP_AMBIENT", Real),
    o(0, 50, "PR_SVE_SET_VL", Errno(EINVAL)),
    o(0, 51, "PR_SVE_GET_VL", Errno(EINVAL)),
    o(0, 52, "PR_GET_SPECULATION_CTRL", Errno(EINVAL)),
    o(0, 53, "PR_SET_SPECULATION_CTRL", Errno(EINVAL)),
    o(0, 54, "PR_PAC_RESET_KEYS", Errno(EINVAL)),
    o(0, 55, "PR_SET_TAGGED_ADDR_CTRL", Errno(EINVAL)),
    o(0, 56, "PR_GET_TAGGED_ADDR_CTRL", Errno(EINVAL)),
    o(0, 57, "PR_SET_IO_FLUSHER", Errno(EINVAL)),
    o(0, 58, "PR_GET_IO_FLUSHER", Errno(EINVAL)),
    o(0, 59, "PR_SET_SYSCALL_USER_DISPATCH", Errno(EINVAL)),
    o(0, 60, "PR_PAC_SET_ENABLED_KEYS", Errno(EINVAL)),
    o(0, 61, "PR_PAC_GET_ENABLED_KEYS", Errno(EINVAL)),
    o(0, 62, "PR_SCHED_CORE", Errno(EINVAL)),
    o(0, 63, "PR_SME_SET_VL", Errno(EINVAL)),
    o(0, 64, "PR_SME_GET_VL", Errno(EINVAL)),
    o(0, 65, "PR_SET_MDWE", Errno(EINVAL)),
    o(0, 66, "PR_GET_MDWE", Errno(EINVAL)),
    o(0, 67, "PR_SET_MEMORY_MERGE", Errno(EINVAL)),
    o(0, 68, "PR_GET_MEMORY_MERGE", Errno(EINVAL)),
    o(0, 69, "PR_RISCV_V_SET_CONTROL", Errno(EINVAL)),
    o(0, 70, "PR_RISCV_V_GET_CONTROL", Errno(EINVAL)),
    o(0, 71, "PR_RISCV_SET_ICACHE_FLUSH_CTX", Errno(EINVAL)),
    o(0, 72, "PR_PPC_GET_DEXCR", Errno(EINVAL)),
    o(0, 73, "PR_PPC_SET_DEXCR", Errno(EINVAL)),
    o(0, 74, "PR_GET_SHADOW_STACK_STATUS", Errno(EINVAL)),
    o(0, 75, "PR_SET_SHADOW_STACK_STATUS", Errno(EINVAL)),
    o(0, 76, "PR_LOCK_SHADOW_STACK_STATUS", Errno(EINVAL)),
    o(0, 77, "PR_TIMER_CREATE_RESTORE_IDS", Errno(EINVAL)),
    o(0, 78, "PR_FUTEX_HASH", Errno(EINVAL)),
    o(0, 79, "PR_RSEQ_SLICE_EXTENSION", Errno(EINVAL)),
    o(0, 80, "PR_GET_CFI", Errno(EINVAL)),
    o(0, 81, "PR_SET_CFI", Errno(EINVAL)),
    o(0, 0x41555856, "PR_GET_AUXV", Real),
    o(0, 0x53564d41, "PR_SET_VMA", Errno(EINVAL)),
    o(0, 0x59616d61, "PR_SET_PTRACER", Ignored("nothing can attach to another program yet")),
];

/// madvise advice.
const MADVISE: &[Opt] = &[
    o(0, 0, "MADV_NORMAL", Real),
    o(0, 1, "MADV_RANDOM", Real),
    o(0, 2, "MADV_SEQUENTIAL", Real),
    o(0, 3, "MADV_WILLNEED", Ignored("a read-ahead hint")),
    o(0, 4, "MADV_DONTNEED", Real),
    o(0, 8, "MADV_FREE", Ignored("the pages may stay until memory is short")),
    o(0, 9, "MADV_REMOVE", Errno(EINVAL)),
    o(0, 10, "MADV_DONTFORK", Real),
    o(0, 11, "MADV_DOFORK", Real),
    o(0, 12, "MADV_MERGEABLE", Ignored("a hint; pages are never merged")),
    o(0, 13, "MADV_UNMERGEABLE", Ignored("a hint; pages are never merged")),
    o(0, 14, "MADV_HUGEPAGE", Ignored("a hint; there are no huge pages")),
    o(0, 15, "MADV_NOHUGEPAGE", Ignored("a hint; there are no huge pages")),
    o(0, 16, "MADV_DONTDUMP", Ignored("there are no core dumps")),
    o(0, 17, "MADV_DODUMP", Ignored("there are no core dumps")),
    o(0, 18, "MADV_WIPEONFORK", Errno(EINVAL)),
    o(0, 19, "MADV_KEEPONFORK", Errno(EINVAL)),
    o(0, 20, "MADV_COLD", Ignored("a reclaim hint")),
    o(0, 21, "MADV_PAGEOUT", Ignored("a reclaim hint")),
    o(0, 22, "MADV_POPULATE_READ", Errno(EINVAL)),
    o(0, 23, "MADV_POPULATE_WRITE", Errno(EINVAL)),
    o(0, 24, "MADV_DONTNEED_LOCKED", Errno(EINVAL)),
    o(0, 25, "MADV_COLLAPSE", Errno(EINVAL)),
    o(0, 100, "MADV_HWPOISON", Errno(EINVAL)),
    o(0, 101, "MADV_SOFT_OFFLINE", Errno(EINVAL)),
    o(0, 102, "MADV_GUARD_INSTALL", Errno(EINVAL)),
    o(0, 103, "MADV_GUARD_REMOVE", Errno(EINVAL)),
];

/// fcntl commands.
const FCNTL: &[Opt] = &[
    o(0, 0, "F_DUPFD", Real),
    o(0, 1, "F_GETFD", Real),
    o(0, 2, "F_SETFD", Real),
    o(0, 3, "F_GETFL", Real),
    o(0, 4, "F_SETFL", Real),
    o(0, 5, "F_GETLK", Real),
    o(0, 6, "F_SETLK", Real),
    o(0, 7, "F_SETLKW", Real),
    o(0, 8, "F_SETOWN", Ignored("no signal is sent for input or output")),
    o(0, 9, "F_GETOWN", Ignored("no signal is sent for input or output")),
    o(0, 10, "F_SETSIG", Ignored("no signal is sent for input or output")),
    o(0, 11, "F_GETSIG", Ignored("no signal is sent for input or output")),
    o(0, 15, "F_SETOWN_EX", Errno(EINVAL)),
    o(0, 16, "F_GETOWN_EX", Errno(EINVAL)),
    o(0, 17, "F_GETOWNER_UIDS", Errno(EINVAL)),
    o(0, 36, "F_OFD_GETLK", Real),
    o(0, 37, "F_OFD_SETLK", Real),
    o(0, 38, "F_OFD_SETLKW", Real),
    o(0, 1024, "F_SETLEASE", Errno(EINVAL)),
    o(0, 1025, "F_GETLEASE", Real),
    o(0, 1026, "F_NOTIFY", Errno(EINVAL)),
    o(0, 1027, "F_DUPFD_QUERY", Errno(EINVAL)),
    o(0, 1028, "F_CREATED_QUERY", Errno(EINVAL)),
    o(0, 1029, "F_CANCELLK", Errno(EINVAL)),
    o(0, 1030, "F_DUPFD_CLOEXEC", Real),
    o(0, 1031, "F_SETPIPE_SZ", Real),
    o(0, 1032, "F_GETPIPE_SZ", Real),
    o(0, 1033, "F_ADD_SEALS", Real),
    o(0, 1034, "F_GET_SEALS", Real),
    o(0, 1035, "F_GET_RW_HINT", Errno(EINVAL)),
    o(0, 1036, "F_SET_RW_HINT", Errno(EINVAL)),
    o(0, 1037, "F_GET_FILE_RW_HINT", Errno(EINVAL)),
    o(0, 1038, "F_SET_FILE_RW_HINT", Errno(EINVAL)),
    o(0, 1039, "F_GETDELEG", Errno(EINVAL)),
    o(0, 1040, "F_SETDELEG", Errno(EINVAL)),
];

static STRICT: AtomicBool = AtomicBool::new(false);

/// Boot option `abi.strict`: refuse unknown numbers with Linux's errno.
pub fn set_strict(on: bool) { STRICT.store(on, Relaxed); }

const ZERO: AtomicU32 = AtomicU32::new(0);
static SOCK_N: [AtomicU32; SOCK.len()] = [ZERO; SOCK.len()];
static PRCTL_N: [AtomicU32; PRCTL.len()] = [ZERO; PRCTL.len()];
static MADVISE_N: [AtomicU32; MADVISE.len()] = [ZERO; MADVISE.len()];
static FCNTL_N: [AtomicU32; FCNTL.len()] = [ZERO; FCNTL.len()];

/// Unknown numbers seen: call + 1 in the top byte, level (24 bits), number.
/// The first ones since boot are kept.
const UNKNOWN: usize = 32;
const NO_KEY: AtomicU64 = AtomicU64::new(0);
static UNKNOWN_KEY: [AtomicU64; UNKNOWN] = [NO_KEY; UNKNOWN];
static UNKNOWN_N: [AtomicU32; UNKNOWN] = [ZERO; UNKNOWN];

struct Table { call: &'static str, opts: &'static [Opt], hits: &'static [AtomicU32], unknown: i32 }
static TABLES: [Table; 4] = [
    Table { call: "setsockopt", opts: SOCK, hits: &SOCK_N, unknown: ENOPROTOOPT },
    Table { call: "prctl", opts: PRCTL, hits: &PRCTL_N, unknown: EINVAL },
    Table { call: "madvise", opts: MADVISE, hits: &MADVISE_N, unknown: EINVAL },
    Table { call: "fcntl", opts: FCNTL, hits: &FCNTL_N, unknown: EINVAL },
];

fn note_unknown(call: usize, level: usize, num: usize) {
    let key = (call as u64 + 1) << 56 | (level as u64 & 0xff_ffff) << 32 | (num as u64 & 0xffff_ffff);
    for (k, n) in UNKNOWN_KEY.iter().zip(&UNKNOWN_N) {
        let have = match k.compare_exchange(0, key, Relaxed, Relaxed) { Ok(_) => key, Err(h) => h };
        if have == key { n.fetch_add(1, Relaxed); return; }
    }
}

/// The answer (0 or a negative errno) of call number `call` in `TABLES`.
fn answer(call: usize, level: usize, num: usize) -> i32 {
    let t = &TABLES[call];
    if let Some(i) = t.opts.iter().position(|x| x.num == num && x.level == level) {
        t.hits[i].fetch_add(1, Relaxed);
        return match t.opts[i].verdict { Errno(e) => e, Real | Ignored(_) => 0 };
    }
    note_unknown(call, level, num);
    if STRICT.load(Relaxed) { t.unknown } else { 0 }
}

/// setsockopt at `level`. For a level the socket does not have, see [`sockopt_level`].
pub fn sockopt(level: usize, name: usize) -> i32 { answer(0, level, name) }

/// setsockopt at a protocol level that a socket of this family does not have:
/// `errno` (EOPNOTSUPP for AF_UNIX, else ENOPROTOOPT) for an option that is
/// refused anyway and, when strict, for all.
pub fn sockopt_level(level: usize, name: usize, errno: i32) -> i32 {
    if answer(0, level, name) != 0 || STRICT.load(Relaxed) { errno } else { 0 }
}

pub fn prctl(option: usize) -> i32 { answer(1, 0, option) }
pub fn madvise(advice: usize) -> i32 { answer(2, 0, advice) }
pub fn fcntl(cmd: usize) -> i32 { answer(3, 0, cmd) }

/// Each counter that is not zero: `(call, name, level, number, count)`, with
/// an empty name for an unknown number.
pub fn counts(f: &mut dyn FnMut(&'static str, &'static str, usize, usize, u32)) {
    for t in &TABLES {
        for (x, n) in t.opts.iter().zip(t.hits) {
            let n = n.load(Relaxed);
            if n != 0 { f(t.call, x.name, x.level, x.num, n); }
        }
    }
    for (k, n) in UNKNOWN_KEY.iter().zip(&UNKNOWN_N) {
        let k = k.load(Relaxed);
        if k == 0 { break; }
        f(TABLES[(k >> 56) as usize - 1].call, "", (k >> 32) as usize & 0xff_ffff, k as u32 as usize, n.load(Relaxed));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_number_or_name_twice() {
        for t in &TABLES {
            for (i, a) in t.opts.iter().enumerate() {
                for b in &t.opts[..i] {
                    assert!((a.level, a.num) != (b.level, b.num), "{} {} and {}", t.call, a.name, b.name);
                    assert!((a.level, a.name) != (b.level, b.name), "{} {}", t.call, a.name);
                }
            }
        }
    }

    #[test]
    fn verdicts_are_well_formed() {
        for t in &TABLES {
            for x in t.opts {
                match x.verdict {
                    Real => {}
                    Ignored(why) => assert!(!why.is_empty(), "{}", x.name),
                    Errno(e) => assert!((-4095..0).contains(&e), "{}", x.name),
                }
            }
        }
    }

    /// The numbers of Linux's uapi headers: a gap in the tables is an option nobody decided about.
    #[test]
    fn linux_numbers_have_a_verdict() {
        let has = |t: usize, level: usize, n: usize| TABLES[t].opts.iter().any(|x| x.level == level && x.num == n);
        for n in 1..=85 { assert!(has(0, SOL_SOCKET, n), "SOL_SOCKET {n}"); }
        for n in 1..=46 { assert!(has(0, SOL_TCP, n), "SOL_TCP {n}"); }
        for n in (1..=26).chain(32..=52) { assert!(has(0, SOL_IP, n), "SOL_IP {n}"); }
        for n in (1..=81).filter(|n| !matches!(n, 17 | 18 | 48 | 49)) { assert!(has(1, 0, n), "prctl {n}"); }
        for n in (0..=4).chain(8..=25).chain(100..=103) { assert!(has(2, 0, n), "madvise {n}"); }
        for n in (0..=11).chain(15..=17).chain(36..=38).chain(1024..=1040) { assert!(has(3, 0, n), "fcntl {n}"); }
    }

    #[test]
    fn answers() {
        // One test for everything that touches the strict switch: tests run in parallel.
        assert_eq!(sockopt(SOL_TCP, 31), ENOENT);
        assert_eq!(sockopt(SOL_TLS, 1), ENOPROTOOPT);
        assert_eq!(sockopt(SOL_SOCKET, 12), 0);
        assert_eq!(sockopt_level(SOL_TLS, 1, EOPNOTSUPP), EOPNOTSUPP);
        assert_eq!(sockopt_level(SOL_IP, 1, EOPNOTSUPP), 0);
        assert_eq!((sockopt(SOL_SOCKET, 9999), prctl(9999), madvise(9999), fcntl(9999)), (0, 0, 0, 0));
        set_strict(true);
        assert_eq!((sockopt(SOL_SOCKET, 9999), prctl(9999), madvise(9999), fcntl(9999)), (ENOPROTOOPT, EINVAL, EINVAL, EINVAL));
        assert_eq!(sockopt_level(SOL_IP, 1, EOPNOTSUPP), EOPNOTSUPP);
        assert_eq!((madvise(14), prctl(29), fcntl(8)), (0, 0, 0));
        set_strict(false);
        let mut seen = 0;
        counts(&mut |call, name, level, num, n| {
            if (call, name, level, num) == ("fcntl", "", 0, 9999) { assert_eq!(n, 2); seen += 1; }
            if (call, name) == ("madvise", "MADV_HUGEPAGE") { assert_eq!(n, 1); seen += 1; }
        });
        assert_eq!(seen, 2);
    }
}
