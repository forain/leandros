# Networking

[`servers/net`](../../servers/net) is the network server. It provides the socket families behind Linux's socket calls: **AF_INET and AF_INET6** (TCP, UDP, ICMP and raw sockets over [smoltcp](https://github.com/smoltcp-rs/smoltcp), with DHCP, SLAAC and routing), **AF_UNIX** (complete, because every Wayland and D-Bus connection uses it), **AF_PACKET** and **AF_NETLINK**. It also holds the virtual links, forwarding, NAT and the nftables engine that containers need. The reference for every behaviour is what Linux's `net/` code does; where this page says "not as on Linux", that is a known difference.

Interfaces and Wi-Fi are controlled through `/dev/netctl`, which has its own page: [netctl.md](netctl.md).

## Overview

| Piece | Summary |
|---|---|
| Sockets | Every socket is an ordinary descriptor at the lowest free number. One socket table per process, growing with use |
| Stacks | One smoltcp `Interface` with its own socket set per network interface: loopback, then one per interface of the registry in [`netdev.rs`](../../drivers/src/netdev.rs) |
| Interfaces | Wired NICs in probe order are `eth0`, `eth1`, … (virtio-net, Realtek r8169, Intel e1000e, Amazon ENA, the Pi 5's macb); Wi-Fi is `wifi0`. `lo` has ifindex 1 |
| Route metric | Wired 100 (+n), Wi-Fi 600; `net.metric.<if>=` at boot or `netctl metric` change it |
| IPv4 addresses | One DHCPv4 client per interface; DHCP restarts on link up |
| IPv6 addresses | Link-local, SLAAC and DHCPv6 ([IPv6](#ipv6)) |
| DNS | `/etc/resolv.conf` (`# from DHCP`) lists the servers of every lease, those of the default route first, then IPv6 ones |
| TCP buffers | 2 MiB receive window with window scaling, 256 KiB send buffer (smaller past 48 sockets) |
| UDP buffers | 512-slot receive ring, 512 KiB receive and 128 KiB send (what `SO_RCVBUF`/`SO_SNDBUF` report until they are set) |
| AF_UNIX | Connection pool that grows to 8192, 512 bound addresses, rings that grow from 4 KiB to 212 992 bytes |
| Daemon | `net_daemon` sleeps until smoltcp's next timer and is woken by sends, window reopening and the NICs' receive interrupts |
| smoltcp | 0.11.0, vendored in [`servers/net/vendor/smoltcp`](../../servers/net/vendor/smoltcp); every local change is listed in [LEANDROS-PATCH.md](../../servers/net/vendor/smoltcp/LEANDROS-PATCH.md) |

## Boot options

All are kernel command-line options, read once. [../kernel/boot.md](../kernel/boot.md) has the full table of the system.

| Option | Default | Meaning |
|---|---|---|
| `net.maxmem_mb=` | 0 (no limit) | The most memory the buffers of all sockets take together. At the limit a new socket gets smaller buffers, then `ENOMEM`, and an AF_UNIX stream with data stops growing |
| `net.metric.<if>=` | 100 / 600 | Route metric of one interface |
| `tcp.cc=none\|reno\|cubic` | `cubic` | Congestion control. `none` sends without a congestion window. An unknown value logs a warning and uses `cubic` |
| `tcp.sack=0\|1\|2` | 2 | 0 off, 1 accept SACK but do not send it, 2 full |
| `tcp.iw=`, `tcp.rto_min_ms=`, `tcp.sndbuf_kb=` | | Initial window (1 to 1000 segments), smallest retransmission timeout (1 to 5000 ms), send buffer (64 to 16384 KiB) |
| `net.cadence_us=` | | Time between daemon passes while frames flow (50 to 100000) |
| `net.lopoll=` | 1 | 0: the daemon polls loopback instead of the caller |
| `net.loshard=` | 4 | Number of loopback shard stacks, 0 = none, at most 16 ([Loopback](#loopback)) |
| `net.txresv=`, `net.rxresv=` | 4096 | Smallest TCP send or receive that is copied outside the stack lock; 0 turns it off, other values are at least 512 |
| `net.rxall=1` | off | Lets e1000e, r8169 and macb receive frames for other addresses, for MACVLAN links. Tested with e1000e in QEMU (suite `macvlannic`), not on hardware |
| `net.nl80211=1` | off | The read-only `nl80211` netlink family |
| `net.syndiag=1` | off | Traces SYN handling |
| `net.bcastnet=1` | off | Wakes every socket waiter at most every 100 ms while the stack is active, instead of each socket waking only its own waiters. For comparisons, and as a way out if a wake is ever missed |
| `netshape=` | off | [Link emulator](#netshape-link-emulator) |

In a running system `/proc/sys/net/core/loshard` changes the shard count, and the per-namespace `/proc/sys/net` entries (`ip_forward`, `ping_group_range`, `ip_unprivileged_port_start`, `tcp_syn_retries`, `tcp_retries2`, `tcp_syncookies`, the per-interface IPv6 files, `route.mtu_expires`) are honoured.

## Sockets in general

- **Tables.** Slot `i` of a process's table is handle `SOCK_FD_BASE + i` (`0x0100_0000 + i`), which the process reaches only through a `SockAlias` entry of its descriptor table ([vfs.md](vfs.md)).
- **A call holds its socket.** When threads share the descriptor table, a call holds its socket from the descriptor lookup to its end (`hold`/`unhold`, Linux's `fdget`). `close()` by another thread only marks the entry `closing`, and the last holder closes it, so a slot number is never reused under a running call. What threads killed inside a call still held is released by their killer (`drop_holds`).
- **Closing needs no memory.** `close()`, process exit and the AF_UNIX collector work when the heap refuses requests.
- **Argument errors.** `socket`, `socketpair`, `listen`, `accept4`, `getsockname`, `getpeername`, `bind`, `connect` and `setsockopt` look at their arguments in the order Linux does (nettest `socket_errnos` has the table). A socket call on a file or on an epoll descriptor is `ENOTSOCK`; on anything else `EBADF`.
- **`O_NONBLOCK`** belongs to the open file description: `F_SETFL` changes it for every descriptor of it, also for one that is in a message at the time.
- **`SO_RCVTIMEO` / `SO_SNDTIMEO`** bound every blocking wait on TCP, UDP and AF_UNIX sockets: `recv`, `send`, `accept` (receive timeout) and a TCP `connect` (send timeout). The wait ends with `EAGAIN` (a TCP connect: `EINPROGRESS`, the handshake goes on). `{0,0}` is no timeout, `tv_usec` outside `[0, 1e6)` is `EDOM`. A signal ends a wait that has a timeout with `EINTR` even under `SA_RESTART`. An accepted TCP socket inherits the listener's values, an accepted AF_UNIX one starts without.
- **`shutdown()`** wakes a `recv` or `accept` that is blocked in another thread, for every kind of socket. `close()` does not.
- **`sendmmsg` / `recvmmsg`** loop over `sendmsg`/`recvmsg`, with `MSG_WAITFORONE` and the timeout checked after each message.
- **`writev` / `readv` are one operation**: one frame on a tap or tun device, one record on a datagram or seqpacket socket.
- **Options without an implementation** get their answer from one table, [`lib/abi-noop`](../../lib/abi-noop). Hints (`SO_PRIORITY`, `SO_BUSY_POLL`, …) are accepted without effect. Options whose effect the caller relies on (`TCP_ULP`, the TLS level, `TCP_MD5SIG`, socket filters on inet sockets, IPsec policies, …) are refused as by a Linux built without them.
- **Memory cgroups.** With `memcg=1` the buffers of a cgroup's sockets count against its limit ([../kernel/memory.md](../kernel/memory.md)).

### Shared sockets

An inet socket has no reference count of its own. Every holder (the creator, a `dup`, a fork child, an `SCM_RIGHTS` receiver, a `pidfd_getfd` caller) keeps a copy of the table entry, and the **open file description** they share (`SockEntry::ofd`) ties the copies together:

- **The description's reference count is the socket's.** The holder whose put drops it to zero tears the smoltcp handles down (`inet_put`).
- **State changes reach every copy.** `bind`, `listen`, `connect` and its outcome, and the options are copied into every entry of the description and into a canonical row (`share_state`). A copy that travels in a message is refreshed from that row when it is received.
- **`accept` is race-safe.** A connection is taken out of its listener's queue under that stack's lock, so two holders never get the same one. A connection taken by a holder whose listener was closed meanwhile is reset.

Different for AF_UNIX: a socket shared by fork or `dup` *before* it is bound or connected does not share what happens next. The holder that binds or connects changes only its own copy.

### Readiness

`EPOLLET` works on every socket ([../kernel/event-loop.md](../kernel/event-loop.md#epoll-semantics)). The daemon compares each socket's readiness, and for TCP its queue lengths, before and after each poll of a stack; a difference is an edge and wakes that socket only. UDP and ICMP sockets get an edge for every datagram received or sent. A listener gets one edge for each connection that becomes established. Nothing fires while a socket is idle.

## Interfaces, addresses and routes

- **One interface, one socket set.** Loopback, each NIC and Wi-Fi are separate smoltcp interfaces, never a second address on a shared one. Two interfaces that share a socket set would let whichever is polled first claim a pending segment, so a loopback SYN could leave on the wire. Separate sets make the choice once, at `bind` or `connect`. The loopback stack always exists, and a NIC's stack exists from boot whether it has an address or not.
- **Routing** ([`iface.rs`](../../servers/net/src/iface.rs)). A new flow goes to `lo` for 127.0.0.0/8; else to the interface whose on-link subnet holds the destination (longest prefix, then lower metric); else to the default route with the lowest metric. Only interfaces with an address and a carrier count. A socket bound to an address lives on the interface that has it. Established flows stay on their interface.
- **Policy rules** (`ip rule`) and further routing tables work for IPv4 ([`rules.rs`](../../servers/net/src/rules.rs)), for the machine's own packets and for those a bridge forwards. A rule selects by `from`, `to`, `iif`, `oif` and `not`, and names a table (with `suppress_prefixlength`), `blackhole`, `unreachable` or `prohibit`. `EOPNOTSUPP`: marks, ports, protocols, user ids, `goto`, IPv6 rules, deleting the three fixed rules, and a route over a NIC by another gateway than its own.
- **Address lifetime.** A lease installs the address and a default route. Losing the lease, or the carrier for more than 4 s, removes both and resets every TCP connection on that interface, so new flows fail over at once. A shorter carrier loss, or a link that returns with the same lease (kept for up to 10 s while DHCP runs again), keeps the connections. Only QEMU's first virtio-net starts with the SLIRP address 10.0.2.15/24.
- **An interface that is set down** ([`nicdown.rs`](../../servers/net/src/nicdown.rs)) sends and receives nothing, but the timers of its sockets run, so a connection still ends with `ETIMEDOUT`. Connections over the address it had are reset, because the address goes at once. Linux keeps both.
- **A stack that is built late.** A Wi-Fi interface whose MAC is known late (Pi 5 `wifi0`) gets its stack seconds into boot. [`latestack.rs`](../../servers/net/src/latestack.rs) then adds the missing sockets of every wildcard listener, UDP server and raw ICMP socket (`[NET] wifi0: adopted N listener(s), M udp server(s)`). `/proc/net/listen` shows each listener per stack.
- **Sources from outside.** A packet from a NIC or a virtual link that names a loopback address or one of the receiver's own addresses as its source is dropped before the stack (`rxcheck::from_itself`, counted in `rx_drop`). IPv6 neighbour discovery is let through, for duplicate address detection.
- **The host's own addresses.** smoltcp alone would ask the network for the host's own address. `local_delivery()` answers such an ARP request inside the stack and queues a frame for an address of any local interface to that interface's stack, also across interfaces (an `eth0` socket to the `wifi0` address).
- **Neighbours.** A neighbour is asked three times, a second apart; if it does not answer, the connection attempts through it end with `EHOSTUNREACH`. A default router that does not answer is used only when there is no other.
- **`SO_BINDTODEVICE` / `SO_BINDTOIFINDEX`** ([`bounddev.rs`](../../servers/net/src/bounddev.rs)) hold a TCP, UDP or ICMP socket to the stack of one interface: it sends there or fails (`ENETUNREACH`, `ENODEV` when the interface is gone) and hears nothing else. Anybody may bind a socket; only `CAP_NET_RAW` takes it off its interface. The differences from Linux are under [Limits](#limits-and-differences-from-linux).

### Loopback

- `lo` owns all of 127.0.0.0/8 and sends to it without ARP. It takes further addresses of that block (`RTM_NEWADDR`, up to 64 a namespace); other addresses on `lo` are `EOPNOTSUPP`.
- No checksums are computed on `lo`. A TCP segment is copied once, from the sender's ring into the receiver's.
- `send` and `recv` poll the loopback stack themselves instead of waking the daemon (`net.lopoll`).
- With loopback shards (`net.loshard=K`, default 4, 0 = off) connected loopback pairs are placed on one of `K` stacks, so independent connections do not share one lock. A connection stays on `lo` while no other TCP connection there has moved data in the last 5 s, so a single one runs as without shards. A shard is built when it is first picked and never freed; `lo` and all its shards together give large buffers (2 MiB receive, 256 KiB send) to 48 connections, 108 MiB in total, and 256 KiB and 64 KiB to the others, so the number of shards does not change the total. A listening socket has small buffers and is not counted; they grow when a connection completes on it. The backlog of `listen()` is one limit for the listener on all stacks. A second live connection between the same two ports gets `EADDRNOTAVAIL`, whichever stack the first is on. `/proc/net/loshard` shows the placement, and in its `lo busy B open O large L` line the busy and open TCP sockets of `lo` and how many of the 48 large ones are in use.

### netshape link emulator

`netshape=<if>:<tx_kbit>:<rx_kbit>[:<txq>[:<rxq>[:<delay_ms>[:<loss_permille>]]]]` ([`drivers/src/netshape.rs`](../../drivers/src/netshape.rs)) puts a slow queued link between the net server and one interface, the shape of a Wi-Fi association. It is a test option.

| Field | Default | Meaning |
|---|---|---|
| `tx_kbit`, `rx_kbit` | | Rate of each direction; 0 leaves it unshaped |
| `txq` | 64 | Frames the send side holds before it pushes back |
| `rxq` | 256 | Receive queue, tail drop |
| `delay_ms` | 2 | One-way delay |
| `loss_permille` | 0 | Random loss |

`netshape=eth0:8000:8000:64:256:2:10` is 8 Mbit/s with 1 % loss. `/proc/net/nic` shows the counters (`shape:`).

## TCP

- **Binding.** Port 0 gets its port at `bind`. Ports below `ip_unprivileged_port_start` (1024) need privilege (`EACCES`). `bind` is `EADDRINUSE` for a port that another socket of the same protocol holds with an overlapping address, unless both set `SO_REUSEPORT` (same effective uid) or both set `SO_REUSEADDR` (for TCP, not over a listener). A second `bind` is `EINVAL`.
- **Listeners** ([`listen.rs`](../../servers/net/src/listen.rs), [`listenq.rs`](../../servers/net/src/listenq.rs)). smoltcp has no accept queue, so a listener is, on every stack it listens on, a LISTEN socket plus a queue: the socket that took a SYN joins the queue and a fresh LISTEN socket is armed. A wildcard listener is on every stack, a 127.0.0.0/8 one on loopback, any other address on every NIC stack with that address as filter, so listeners follow leases and roaming.
  - At most 64 handshakes are in progress on a listener and stack, and one connection more than the backlog of `listen(2)` (at most 256) waits for `accept`.
  - While the queue is full a SYN is dropped, not refused, so the client tries again. A handshake that does not complete in 60 s is aborted.
  - `accept` takes the oldest connection that is established or already closed by the peer, and `poll` reports both.
  - Two SYNs that arrive in one poll are both accepted: the daemon hands smoltcp one SYN per poll (`syngate::SynGate`) and polls again after the listener is armed.
  - `listen` on a socket that was never bound takes a free port on every address.
- **SYN cookies.** With 64 handshakes in progress, a SYN is answered with a keyed sequence number and nothing is kept; the ACK that brings it back makes the connection (`net.ipv4.tcp_syncookies`: 0 never, 1 then, 2 always; not on loopback). Such a connection has no window scaling and no SACK. Without cookies the oldest handshake of the busiest sender goes.
- **Initial sequence numbers** are a keyed hash of both endpoints plus a clock (RFC 6528), with a different key in each network namespace.
- **A peer that does not answer.** A connection attempt ends with `ETIMEDOUT` after the time of `tcp_syn_retries` (6: 127 s). A connection with unanswered data, FIN or closed window ends after that of `tcp_retries2` (15: 924.6 s), or after `TCP_USER_TIMEOUT`. Both settings are per network namespace ([`tcplimit.rs`](../../servers/net/src/tcplimit.rs)). An ICMP or ICMPv6 error that quotes the SYN ends the attempt at once with `ENETUNREACH`, `EHOSTUNREACH` or `ECONNREFUSED`.
- **Errors are reported once**, by whichever of `recv`, `send` and `SO_ERROR` asks first; `poll` shows `POLLERR` until then. Data that arrived before a reset is read first.
- **Resets.** An RST closes a connection only at the next expected sequence number (RFC 5961). Elsewhere in the window it is answered with a challenge ACK, at most one a second for each connection.
- **TIME_WAIT.** A closed connection's port is reserved for 60 s: `bind` to it is `EADDRINUSE` without `SO_REUSEADDR`. Only the reservation is modelled (64 slots; beyond them the port is free at once).
- **Half-close.** `shutdown(SHUT_WR)` delivers EOF to the peer while the reply still arrives, and `send` after it is `EPIPE`. `SHUT_RD` makes a `recv` with nothing queued return 0; on a listener it ends the listening. A closed socket that receives data answers with an RST.
- **`connect(AF_UNSPEC)`** aborts the connection and leaves the socket unconnected, and stops a listener (Linux's `tcp_disconnect`).
- **Peeking.** `MSG_PEEK` leaves data queued. `MSG_TRUNC` throws bytes away without copying, also with a NULL buffer. `SO_PEEK_OFF` is refused (`EOPNOTSUPP`). `pasta` needs the first two.
- **Loss recovery** (in the vendored smoltcp): the retransmission timer restarts on an ACK of new data (RFC 6298), the timeout is at least 200 ms, a fast retransmit sends one segment and follows NewReno, SACK is sent and used. `/proc/net/nic` shows the counters (`tcp_recovery:`).

### TCP congestion control

The vendored `tcp.rs` has Reno and CUBIC; the sender's window is `min(peer window, cwnd)`. CUBIC is the default (`tcp.cc=`). It grows only when the window limits the sender, uses integer arithmetic only, restarts at the initial window after an idle time longer than the timeout, and follows RFC 6582. `/proc/net/tcpsnd` has one line per sending socket (flight, cwnd, ssthresh, counters). Not done: fast-recovery inflation and fast convergence.

### TCP options

| Option | Behaviour |
|---|---|
| `TCP_NODELAY`, `TCP_CORK` | Take effect. A corked segment that is not full waits for more, for the option to go off, or 200 ms |
| `SO_KEEPALIVE`, `TCP_KEEPIDLE`, `TCP_KEEPINTVL`, `TCP_KEEPCNT` | Defaults 7200/75/9. A silent peer is dropped at Linux's deadline (`keepidle + keepintvl × keepcnt`), but probes repeat every `keepidle`, not every `keepintvl` |
| `TCP_USER_TIMEOUT` | Unanswered data for that long ends the connection with `ETIMEDOUT` |
| `SO_RCVBUF`, `SO_RCVBUFFORCE` | Doubled as on Linux, at most 8 MiB; half of it is the largest window the socket offers |
| `SO_LINGER` | With time 0 the last close resets the connection. With a time, `close(2)` waits until the peer has taken everything, the time is over or a signal comes; closing by `dup2`, `exec` or exit does not wait |
| `TCP_INFO` | The 104-byte prefix up to `tcpi_total_retrans`, with `pmtu` and `snd_mss` |

Options belong to the open file description. An accepted socket inherits its listener's. `getsockopt` of the TCP level on a UDP socket is `EOPNOTSUPP`, `setsockopt` is `ENOPROTOOPT`, as on Linux.

## UDP

- **Wildcard servers** ([`udpany.rs`](../../servers/net/src/udpany.rs)). A socket bound to `INADDR_ANY` gets a socket on every stack: `recv`, `poll` and `FIONREAD` look at all of them, and a reply leaves from the stack its destination routes through. An interface that comes later gets one too. A socket that is connected or bound to an address stays on one stack.
- **Unbound clients.** A client that sends to destinations behind different interfaces gets a socket per interface as well, so a resolver asks each server through that server's own network.
- **Demultiplexing.** Broadcast and multicast reach every socket bound to the port. Unicast goes to the best match (bound address, then connected peer), the most recently bound on a tie, and within a `SO_REUSEPORT` group to the socket a hash of the flow picks.
- **Connected UDP.** After `connect` only the peer's datagrams are accepted; datagrams queued before stay readable. `getsockname` then reports the route's source address (the probe that WebRTC and musl's address sorting make). `connect(AF_UNSPEC)` dissolves the association and gives up a port nobody chose. An IPv6 socket also takes a `sockaddr_in`.
- **ICMP errors.** A connected socket gets fatal ICMP errors as a pending error: the next call fails with it once (`ECONNREFUSED` for a closed port), `poll` reports `POLLERR`, `SO_ERROR` reads and clears it. With `IP_RECVERR` / `IPV6_RECVERR` every ICMP error about a flow of the socket is queued, and `recvmsg(MSG_ERRQUEUE)` returns the quoted payload, the failed destination and a `struct sock_extended_err` with the sender of the error.
- **Receiving.** `recv(MSG_TRUNC)` returns the datagram's real length. `FIONREAD` is the next datagram's size. `recvmsg` adds the control messages `IP_PKTINFO`, `IP_TTL` (`IP_RECVTTL`), `IP_TOS` (`IP_RECVTOS`) and `UDP_GRO`. `SO_RCVBUF` bounds what waits; a datagram that does not fit is dropped and counted.
- **Sending.** A full send queue is `EAGAIN`. A burst to a socket nobody reads is dropped at the receiver, never an error for the sender. A datagram that cannot be sent for 3 s (no neighbour) is dropped; later sends from that socket wait behind it meanwhile, which Linux does not do.
- **GSO and GRO.** `UDP_SEGMENT` (option or control message) splits one buffer into up to 64 datagrams. With `UDP_GRO` consecutive datagrams of one size from one source come back in one buffer, with the size in a control message. quinn uses both.
- **Broadcast.** Sending to a broadcast address without `SO_BROADCAST` is `EACCES`. The host gets a copy of its own broadcast.
- **Multicast** ([`mcast.rs`](../../servers/net/src/mcast.rs)). `IP_ADD_MEMBERSHIP` / `IP_DROP_MEMBERSHIP` (at most 20 per socket), `IP_MULTICAST_TTL`, `IP_MULTICAST_LOOP`, `IP_MULTICAST_IF`, `IP_MULTICAST_ALL`, `IP_MSFILTER` and `MCAST_MSFILTER` work. IGMPv3 reports are sent on NIC and virtual links. `/proc/net/igmp` lists the groups. This is how mDNS on 224.0.0.251:5353 is received.
- **Fragments and path MTU.** A datagram larger than the MTU leaves as fragments; arriving fragments are put together (16 datagrams per interface, 30 s). Each network namespace has a path-MTU cache fed by ICMP "fragmentation needed" and ICMPv6 "packet too big" (floors 552 and 1280, expiry `route.mtu_expires`, 600 s). `IP_MTU_DISCOVER` / `IPV6_MTU_DISCOVER` (default `WANT`; `DO` and `PROBE` fail an oversized send with `EMSGSIZE` and set DF), `IP_MTU`, `IPV6_MTU` and `IPV6_DONTFRAG` follow it, and so do TCP segment sizes.
- **`shutdown`** records directions: after `SHUT_RD` an empty queue reads 0, `SHUT_WR` makes `send` `EPIPE`, and blocked readers are woken. On an unconnected socket it is `ENOTCONN`.
- `IP_TOS` and `IP_TTL` set the bytes of each datagram sent.

## ICMP and ping

- Unprivileged `socket(AF_INET, SOCK_RAW)` is `EPERM`. [`userland/ping`](../../userland/ping) falls back to an `IPPROTO_ICMP` datagram socket, which `ping_group_range` allows. `ping` supports `-c`, `-W`, `-i` and `-6`.
- A ping socket sends whole echo requests; anything else is `EINVAL`.
- `bind` sets the source address; a ping socket takes its identifier from the port. `connect` ([`icmpconn.rs`](../../servers/net/src/icmpconn.rs)) gives the socket a peer, and a raw socket hears only that peer from then on.
- Raw ICMP and ICMPv6 sockets hear every stack of their network namespace, also stacks made after the socket.
- `ICMP6_FILTER` and the hop-limit, traffic-class and packet-info options work.

## IPv6

- **Sockets.** `AF_INET6` TCP, UDP, raw and ICMPv6 sockets work. `IPV6_V6ONLY` is honoured and the default is dual-stack: a `[::]` listener also takes IPv4 connections, shown as v4-mapped addresses (sshd listens this way). `sin6_scope_id` selects the interface for a link-local address and is filled in for such peers.
- **Addresses** ([`ip6.rs`](../../servers/net/src/ip6.rs)). A NIC gets an EUI-64 link-local address (`disable_ipv6` per interface turns IPv6 off). Global addresses come from SLAAC: up to three router solicitations when the link comes up, then the address, up to 8 on-link prefixes and the MTU from the router advertisement. Addresses run duplicate address detection (`accept_dad`, `dad_transmits`). An address past its preferred lifetime is deprecated (`IFA_F_DEPRECATED`): it stays until its valid lifetime ends but is not the source of a new flow while another one of the same scope exists.
- **Default routers** ([`rtrlist.rs`](../../servers/net/src/rtrlist.rs)). Up to four per interface, each with its own lifetime and preference (RFC 4191). The highest preference is used, and among equal ones the router in use stays. A router that does not renew itself is asked again 60 s before its lifetime ends, then at growing intervals up to an hour ([`rsolicit.rs`](../../servers/net/src/rsolicit.rs)). Without a default route a connect or a datagram to a global address fails with `ENETUNREACH`.
- **DNS.** RDNSS and DNSSL options of a router advertisement are written into `/etc/resolv.conf` after the IPv4 servers (three at most, plus a `search` line); a link-local server is written as `addr%ifname`.
- **Neighbours.** NDP resolves peers. A packet that misses the neighbour cache waits (three frames, 2 s) and is answered with ICMPv6 address-unreachable on timeout.
- **Multicast.** `IPV6_MULTICAST_IF`, `IPV6_MULTICAST_LOOP` and `/proc/net/igmp6`. MLDv2 reports are sent, and sent again when a link comes up; an MLDv1 query switches to MLDv1 for 260 s.
- **Fragments.** UDP datagrams over the path MTU get a Fragment header at the source, and arriving fragments are put together.
- **Forwarding.** Bridges route IPv6 between each other without NAT when `net.ipv6.conf.*.forwarding` is set ([`fwd6.rs`](../../servers/net/src/fwd6.rs)).
- **`IPV6_PKTINFO`** as a control message of `sendmsg` sets the source address and interface of one datagram ([`pktinfo6.rs`](../../servers/net/src/pktinfo6.rs)).
- **Test hook.** A root-only `SIOCDEVPRIVATE` (0x89f0) ioctl on any socket (`{u32 ifindex; u32 len; frame}`) hands a frame to a NIC's receive side, so a test can play the router, a DHCPv6 server or the owner of a duplicate address.

### DHCPv6

[`dhcp6.rs`](../../servers/net/src/dhcp6.rs) does what NetworkManager does with the flags of a router advertisement.

- **O flag:** a stateless Information-Request for DNS servers and the search list, refreshed after `INFORMATION_REFRESH_TIME` (default 86400 s, at least 600 s).
- **M flag:** Solicit, Advertise, Request, Reply for IA_NA `/128` addresses (up to 8 per NIC). The Solicit carries Rapid Commit. The lease is renewed in place at T1 and rebound at T2.
- **Repeats.** Unanswered messages are repeated at the growing intervals of RFC 8415, a Solicit without end. A Request unanswered ten times goes back to Solicit.
- **DUID.** One per host, in `/proc/sys/net/ipv6/dhcp6_duid` (hex, root may write it). Unset, the server derives a DUID-LL from the first NIC. At boot init runs `netctl duid`, which hands `/var/lib/dhcp6/duid` to the net server or saves the derived one there, so it survives reboots.
- State and counters are in `/proc/net/dhcp6`.

## AF_UNIX

- **Types.** `SOCK_STREAM`, `SOCK_DGRAM` and `SOCK_SEQPACKET`; pathname sockets as real `S_IFSOCK` nodes on tmpfs or a mounted file system; abstract addresses; `socketpair`.
- **`connect` checks permission**: search on every directory of the path and write on the socket node ([security.md](security.md#filesystem-permission-enforcement)).
- **Names.** `getsockname`, `getpeername` and `accept` name both ends of a connection.
- **`SCM_RIGHTS`.** Up to 253 descriptors per message, with `MSG_CTRUNC` and `MSG_CMSG_CLOEXEC`. Any descriptor travels, also a listening socket and a connection that is not accepted yet. A sender that would push a connection's descriptors in flight past 1024, or its user's past `RLIMIT_NOFILE`, gets `ETOOMANYREFS`. A `read()` without a control buffer stops at the boundary of a batch of descriptors and closes them.
- **Credentials.** `SO_PEERCRED` holds each end's credentials from `connect()`, `listen()` or `socketpair()`; D-Bus authentication and init's power-off authorisation depend on it. `SO_PEERPIDFD` gives a pidfd of that process. `SO_PASSCRED` / `SCM_CREDENTIALS` carry the sender's pid, uid and gid, translated into the receiver's namespaces.
- **A full send ring is `EAGAIN`, never 0.** libwayland cannot tell a 0 from an empty write. Rings grow on demand to Linux's default of 212 992 bytes and shrink when drained.
- **`shutdown` is a half-close per direction** and does not invalidate the descriptor: tokio issues `SHUT_WR` when a write half is dropped.
- **`listen`** follows Linux's order of checks: a type that cannot accept is `EOPNOTSUPP`, an unbound or connected socket `EINVAL`. Writes on a connection that is not accepted yet are buffered.
- **A listener can be duplicated and inherited**: bound addresses are counted, and the address lives until the last descriptor closes.
- **Garbage collection** (`unix_gc`, Linux's `net/unix/garbage.c`). A socket whose only references are its own copies in flight is collected, listeners with their waiting connections included. It works on tables reserved at boot.
- **Limits.** The connection pool (8192) and the bound addresses (512) are global. A COSMIC session holds about 110 connections, a terminal about 5. When the pool is empty the server prints `[NET] unix connection pool FULL` once.

## Packet sockets

[`packet.rs`](../../servers/net/src/packet.rs) has `socket(AF_PACKET, SOCK_RAW | SOCK_DGRAM, htons(proto))`: link-layer frames of the interfaces of the socket's network namespace. It needs `CAP_NET_RAW` in the user namespace that owns the network namespace.

- **Who gets what.** `ETH_P_ALL` sees both directions, also of bridge ports. Any other protocol sees arriving frames only. Each socket gets a copy, cut to the length its filter returns. A full queue (`SO_RCVBUF`) counts as a drop in `PACKET_STATISTICS`.
- **Cost.** While no socket of a namespace has a protocol, each tap point costs one load.
- **Filters.** `SO_ATTACH_FILTER` takes classic BPF programs; [`lib/sockfilter`](../../lib/sockfilter) checks and runs them.
- **Shares.** Any user can make a user namespace and with it packet sockets, so each user has a share: 256 sockets of 4096 (`ENOBUFS`), 65536 filter instructions (`ENOMEM`) and a quarter of the ring memory (`ENOMEM`). `CAP_SYS_ADMIN` or `CAP_SYS_RESOURCE` in the initial user namespace lifts it.
- **Sending** goes around the stack and nftables.
- **Receive ring** ([`pktring.rs`](../../servers/net/src/pktring.rs)): `PACKET_RX_RING` with `TPACKET_V2` or `TPACKET_V3`, mapped with `mmap`. A ring has at most 64 MB, all rings together an eighth of the memory.
- **Options:** `PACKET_ADD_MEMBERSHIP`, `PACKET_DROP_MEMBERSHIP`, `PACKET_STATISTICS`, `PACKET_AUXDATA`, `PACKET_IGNORE_OUTGOING`, `SO_TIMESTAMP`, `SO_TIMESTAMPNS`, `SO_LOCK_FILTER`.
- **Not as on Linux:** loopback frames show an Ethernet header of zeros. A packet between two of the host's own NIC addresses is not shown. There is no promiscuous mode (a membership is only kept), no `PACKET_FANOUT`, no `PACKET_TX_RING` and no `TPACKET_V1` ring.

`/proc/net/packet` lists the sockets of the reader's namespace.

## Netlink

| Protocol | Source | What it does |
|---|---|---|
| `NETLINK_ROUTE` | [`rtnetlink.rs`](../../servers/net/src/rtnetlink.rs) | Links, addresses, routes, rules and neighbours, with multicast groups for changes |
| `NETLINK_NETFILTER` | [`nfnl.rs`](../../servers/net/src/nfnl.rs) | The nf_tables control plane ([nftables](#nftables)) |
| `NETLINK_GENERIC` | [`nldiag.rs`](../../servers/net/src/nldiag.rs) | The controller `nlctrl`; `ethtool` (port, speed, duplex and state of a link, read only); `nl80211` with `net.nl80211=1` (read only: `iw dev`, `iw dev wifi0 link`, `iw dev wifi0 scan dump`). Another family is `ENOENT` |
| `NETLINK_SOCK_DIAG` | `nldiag.rs` | The TCP, UDP, raw ICMP and AF_UNIX sockets of the namespace, what `ss` reads, with `tcp_info` and unix peers. No filter programs, no `SOCK_DESTROY` |
| `NETLINK_KOBJECT_UEVENT` | [`nlsock.rs`](../../servers/net/src/nlsock.rs) | Events of the kernel, and messages between programs (sending needs `CAP_NET_ADMIN`) |

Any other protocol is `EPROTONOSUPPORT`.

- **rtnetlink requests.** Dumps of `RTM_GETLINK`, `GETADDR`, `GETROUTE`, `GETNEIGH` and the rules, for IPv4 and IPv6; `RTM_NEWLINK`/`SETLINK`/`DELLINK` (up, MTU, MAC, rename, `IFLA_MASTER`, and the [virtual links](#virtual-links)), `RTM_NEWADDR`/`DELADDR`, `RTM_NEWROUTE`/`DELROUTE`, with `NLM_F_ACK` replies. busybox `ip` and `ip -6` work. Adding a neighbour by hand is `EOPNOTSUPP`, and so is any other request.
- **Views.** Every answer shows the network namespace of the socket only.
- **Rights.** A change, and every nfnetlink request, needs `CAP_NET_ADMIN` over the socket's network namespace from the task that sends and, when the send names no destination, also from the one that opened the socket (`EPERM`).
- **Events.** `RTNLGRP_LINK`, `IPV4_IFADDR`, `IPV4_ROUTE`, `IPV6_IFADDR` and `IPV6_ROUTE` are sent from a comparison of the live tables, so every kind of change notifies through one path.
- **Buffers.** Unread answers count against `SO_RCVBUF`; what finds no room is lost and the next receive says `ENOBUFS`. `SO_SNDBUF` / `SO_SNDBUFFORCE` (up to 16 MiB) set how long one request may be, which `nft` uses for a large ruleset.
- **Interface ioctls.** `SIOCGIFNAME`, `SIOCGIFCONF` (every IPv4 address of a link), `SIOCGIFFLAGS`, `ADDR`, `BRDADDR`, `NETMASK`, `MTU`, `HWADDR`, `INDEX` and the `SIOCSIF*` changes work on any socket, in the namespace of the socket. `SIOCETHTOOL` and `SIOCGIWRATE` are `EOPNOTSUPP`.
- **Interface numbers.** `lo` is 1, the others are their registry id + 2.

## Network namespaces

`CLONE_NEWNET` gives a process its own interface table and its own stacks. The initial namespace keeps the NIC and loopback stacks; every other one is built from the pieces below, so a container is isolated, not shown a filtered view of the host. How podman uses this is in [../userland/containers.md](../userland/containers.md).

| Piece | Source | Summary |
|---|---|---|
| Interface table | [`vif.rs`](../../servers/net/src/vif.rs), [`vifsel.rs`](../../servers/net/src/vifsel.rs) | A `Vif` is a loopback, tap, tun, veth, bridge or one of the links below. Stacks come from a pool of 64 slots, 24 of them usable by the initial namespace |
| Loopback | | A real `lo` stack per namespace |
| `/dev/net/tun` | [`tundev.rs`](../../servers/net/src/tundev.rs), [`tunbe.rs`](../../servers/net/src/tunbe.rs) | Char device 10:200. `TUNSETIFF` with `IFF_TUN`, `IFF_TAP`, `IFF_NO_PI` and `%d` names; `TUNGETIFF`, `TUNGETFEATURES`, `TUNSETPERSIST`, `TUNSETOWNER`, `TUNSETGROUP`; poll. `IFF_VNET_HDR` and multi-queue are `EINVAL`. Needs `CAP_NET_ADMIN`, except to attach a persistent interface as its owner or a member of its group |
| veth | `tunbe.rs` | `RTM_NEWLINK kind=veth` with a peer in another namespace (`IFLA_NET_NS_FD` / `IFLA_NET_NS_PID`); `CAP_NET_ADMIN` is checked in both |
| Bridge | [`l2.rs`](../../servers/net/src/l2.rs) | A learning switch: ports attach with `IFLA_MASTER`, unknown unicast and broadcast are flooded. VLAN filtering and STP are stored and reported only |
| Forwarding and NAT | [`fwd.rs`](../../servers/net/src/fwd.rs) | From a bridge to a NIC when `ip_forward` is on: source NAT for TCP, UDP and ICMP echo, with connection tracking |

- **Sockets.** A socket holds a reference to the namespace it was made in; `accept` inherits the listener's.
- **IPv6 on virtual links.** Tap, veth and bridge addresses run duplicate address detection (`IFA_F_TENTATIVE`, `IFA_F_DADFAILED`, `IFA_F_NODAD`).
- **Teardown.** The links of a dead namespace are gone at once for everybody else. Its stacks live on until their TCP data has drained (2 s after the last progress, 30 s at most), as Linux keeps a socket alive past its owner's exit.
- **NAT table.** Flows are keyed on the bridge port they came in by, so one container cannot take another's replies. Source ports come from 61000-64999 and are reserved against the host's own `bind`. TCP entries follow the connection's states by sequence numbers ([`tcptrack.rs`](../../servers/net/src/tcptrack.rs)); UDP entries live 30 s (180 s once answered), ICMP 30 s.
- **Shares in the NAT table** ([`ctshare.rs`](../../servers/net/src/ctshare.rs)). 1024 translated flows: one container has at most half, all inbound flows together half, one outside address an eighth. Established TCP connections and UDP flows in use stay; the others give way. `/proc/net/nic` counts `ct_evict` and `ct_full`.
- **Published ports.** Answers and ICMP errors of a published port leave by the NIC the question came in on.

### Virtual links

| Kind | Command | Notes |
|---|---|---|
| dummy | `ip link add d0 type dummy` | Holds addresses, drops what is sent |
| VLAN | `ip link add link eth0 name eth0.10 type vlan id 10` | 802.1Q on a NIC, veth, tap, bridge or dummy. On a NIC the MTU is at most 1496. Not done: 802.1ad, a VLAN in a VLAN, a VLAN as a bridge port |
| MACVLAN | `ip link add link eth0 name mv0 type macvlan mode bridge` | Modes `private`, `vepa`, `bridge`. The NIC must hand over frames for other addresses: virtio-net does; e1000e, r8169 and macb with `net.rxall=1`; Wi-Fi and ENA refuse (`EOPNOTSUPP`). Not done: `passthru`, `source`, on a VLAN |
| VXLAN | `ip link add vx0 type vxlan id 42 remote 192.0.2.2 dstport 4789 dev eth0` | Frames in UDP datagrams ([`vxlan.rs`](../../servers/net/src/vxlan.rs)). The MTU is that of the interface below less 50. The UDP port belongs to the link (`EADDRINUSE` for a program). Not done: multicast groups, IPv6 between the machines, `external`, `bridge fdb` |

Options of a link that would do nothing are refused with `EOPNOTSUPP`. A MACVLAN or VXLAN link cannot be a bridge port.

### nftables

The vanilla `nft` binary works through `NETLINK_NETFILTER` ([`nfnl.rs`](../../servers/net/src/nfnl.rs)): tables, chains, rules, and named and anonymous sets per network namespace. This is what makes netavark's `firewall_driver = "nftables"` and `podman -p` work.

- **Batches.** A batch is applied to a copy and swapped in at its end; the first error discards it. A batch without an end (`nft -c`) is checked and discarded.
- **What is evaluated** ([`nfeval.rs`](../../servers/net/src/nfeval.rs)): the IP and transport headers; `meta` length, protocol, mark, iif, oif, iifname, oifname, nfproto and l4proto; `ct` state, direction and mark; setting both marks; `fib daddr type`; sets; `counter`; destination NAT (to one address, with a port or a range of ports), source NAT to the address of the outgoing NIC, and masquerade.
- **What is not evaluated is refused** with `EOPNOTSUPP` and a line on the console when the rule is added, so a gap is loud: any other expression or key, ranges of addresses in NAT, masquerading to given ports, maps, ranges over concatenated keys, and a base chain that drops in another family than inet, ip and ip6.
- **Limits of a namespace:** 65536 rules and set elements, 8192 chains, 4096 sets, 256 tables (`ENOSPC`), and 4 MiB (32 MiB in the initial namespace, `ENOMEM`). Chains that jump in a loop are `ELOOP`; a path of more than 16 chains is `EMLINK`. One packet costs at most 262144 operations at a hook (32768 outside the initial namespace), then it is dropped.
- **Hooks** ([`nfhook.rs`](../../servers/net/src/nfhook.rs)). What a stack receives passes prerouting and input, what it sends output and postrouting, in every namespace. A forwarded packet passes prerouting, forward and postrouting. `nat` chains see the first packet of a flow only. Committed rules are immutable, and packets are evaluated without a lock.
- **Connection tracking** ([`nftrack.rs`](../../servers/net/src/nftrack.rs)). Flows routed from bridge to bridge are tracked like Linux's conntrack, without sequence numbers: 32768 flows, at most 4096 begun by one container, with Linux's timeouts. A flow that no rule translates still gets an entry, so its replies match `ct state established` and its ICMP errors `ct state related`. The mark of a flow is kept, which netavark uses for published ports.
- **NAT.** Inbound, hairpin and host-local destination NAT for TCP and UDP, and masquerade. IPv4 fragments are put together before translation ([`defrag.rs`](../../servers/net/src/defrag.rs)). Protocols without ports (GRE, ESP, IP in IP, SCTP) leave with the host's address, one container at a time for each protocol and peer.
- **Not done.** IPv6 fragments and other IPv6 protocols are not translated. Outside the initial namespace `nat` chains translate destinations only. Between two bridges, protocols other than TCP, UDP and ICMP echo keep their source address where a rule asks for masquerading.

## /proc/net

`/proc/net` is a link to `self/net`, and `/proc/<pid>/net` has the files of that process's network namespace ([`procnet.rs`](../../servers/net/src/procnet.rs), [`procstat.rs`](../../servers/net/src/procstat.rs)).

| Files | Content |
|---|---|
| `route`, `ipv6_route`, `dev`, `arp`, `if_inet6`, `igmp`, `igmp6` | Linux formats: routes (the preferred one first), counters per interface, neighbours, addresses, groups |
| `tcp`, `tcp6`, `udp`, `udp6`, `raw`, `raw6`, `unix`, `packet` | Sockets. The `inode` column is the id of the open file description |
| `snmp`, `snmp6`, `netstat`, `sockstat` | Counters of the stacks of the namespace. ICMP types, discards and failed connections are not counted and stay 0 |
| `nic`, `wifi` | LeandrOS: one section per interface with driver counters, TCP recovery, NAT and shaper counters; Wi-Fi state |
| `tcpsnd`, `listen`, `loshard`, `dhcp6` | LeandrOS: sending TCP sockets, listeners per stack, shard placement, DHCPv6 state |

## /sys/class/net

[`servers/sysfs/src/net.rs`](../../servers/sysfs/src/net.rs) shows the links of the reader's network namespace. (On Linux the namespace is that of the process that mounted the sysfs.) An entry is a symbolic link to `/sys/devices/virtual/net/<name>` for a virtual link and to `/sys/devices/platform/<driver>.<slot>/net/<name>` for a NIC, because the tree does not know a NIC's PCI address.

- **Attributes** (read-only): `address`, `addr_len`, `addr_assign_type`, `broadcast`, `carrier`, `carrier_changes`, `dormant`, `duplex`, `flags`, `ifindex`, `iflink`, `link_mode`, `mtu`, `name_assign_type`, `operstate`, `speed`, `tx_queue_len`, `type`, `uevent`. As on Linux, `carrier`, `speed` and `duplex` of an interface that is down are `EINVAL`.
- **State.** A veth whose peer is down is `lowerlayerdown`. A bridge has a carrier while one of its ports has one.
- **`statistics/`**: bytes, packets and drops for NICs, tun/tap, veth and bridges, the same numbers as `/proc/net/dev`. The traffic of `lo` is not counted.
- A bridge has `bridge/`, `brif/` and `lower_*`; its ports have `brport/`, `master` and `upper_*`.
- **Missing:** writing, `queues/`, `power/`, `phy80211`, and change events for a poller.

## Limits and differences from Linux

- **Keep-alive** probes repeat every `keepidle` (see [TCP options](#tcp-options)).
- **UDP head of the queue:** a datagram to a silent on-link peer delays later sends from that socket by up to 3 s.
- **`IP_PKTINFO`** as a control message of `sendmsg` is ignored. `IPV6_PKTINFO` set with `setsockopt` is accepted and unused.
- **A connected IPv6 UDP socket** chooses its source address again at a second `connect`, and `connect` succeeds when the interface has no address for the peer.
- **Multicast** reaches a socket only on an interface where it has a socket: wildcard servers do, a socket bound to port 0 lives on one stack. `lo` sends no IGMP.
- **`SO_BINDTODEVICE`:** a packet that comes in on one interface for the address of another reaches the sockets of the interface with the address. A TCP connection cannot be moved (`EISCONN`). A bound socket without a route over its interface gets `ENETUNREACH`. A socket that has the address of one interface cannot be bound to another (`EADDRNOTAVAIL`).
- **AF_UNIX:** a stream socket that was bound and then connects gives its name back, and a connected one cannot be bound afterwards (`EINVAL`).
- **Raw ICMP:** a message with a wrong checksum is dropped before raw sockets see it. The IPv4 header of a received message is made up (TTL 64, TOS and id 0). A v4-mapped destination on an IPv6 ping socket is `EINVAL`.
- **Netlink:** a socket filter (`SO_ATTACH_FILTER`) on a netlink socket is accepted and not applied; libudev filters again what it reads.
- Some `IP_*` options answer `ENOPROTOOPT` to `getsockopt`; each is added when a real program needs it.

Driver faults are with the hardware: [../hardware/pc.md](../hardware/pc.md#ethernet-realtek-r8169) for r8169.

## Code and tests

Code:

- [`servers/net/src/lib.rs`](../../servers/net/src/lib.rs): sockets, the stacks, AF_UNIX, options. The other files of the directory are named where this page describes their part.
- [`kernel/src/syscall.rs`](../../kernel/src/syscall.rs): the socket system calls.
- [`drivers/src/netdev.rs`](../../drivers/src/netdev.rs): the interface registry. The NIC drivers are in [../hardware/drivers.md](../hardware/drivers.md).
- [`servers/net/host-tests`](../../servers/net/host-tests) and the unit tests of the vendored smoltcp (`cargo test --lib socket::tcp`) run on the host.

Tests in the guest (all in `regress` unless a suite is named):

| Test | Covers |
|---|---|
| `nettest` | ICMP, non-blocking and `poll`, DNS over UDP and TCP, half-close, TCP options, argument errors, names of sockets. Finds the gateway in `/proc/net/route`, so it needs internet access on the host |
| `udptest` (`--suite udp`) | UDP, ICMP errors, multicast, broadcast, GSO/GRO, timeouts, listeners. It passes on a Linux host too |
| `udpselftest` | Sends to the host's own addresses, and a silent on-link host |
| `ip6test` | IPv6 sockets, SLAAC, routers, DHCPv6, RDNSS, scope ids |
| `netlinktest` | `getifaddrs`, `if_nameindex`, `SIOCGIFCONF`, rules; runs Alpine's `ss` and `ethtool` |
| `brtest` | Namespaces, veth, bridges, NAT, nftables, `/sys/class/net` (`brtest sysfs_net` passes on Linux too) |
| `pkttest` (`--suite packet`) | Packet sockets |
| `scmtest` | `SCM_RIGHTS`, `SO_PEERCRED`, `SO_PEERPIDFD`, the collector |
| `sockrace` (`--suite sockrace`, `socknomem`, `sockbench`, `sockclosebench`, `sockbenchlo`) | A socket closed by one thread while another uses it; close and exit without memory; cost of send, receive and close; `sockrace -b lo` times 1, 4 and 8 loopback connections (to compare `net.loshard` values) |
| `loshardtest` (`--suite loshardtest`) | Loopback shards: placement, backlog, one connection per pair of ports, buffer sizes, raw sockets, `/proc/net`, close and exit, each compared with `net.loshard=0` where it applies |
| `epolltest`, `polltest`, `wakepolltest` | Readiness and edges |
| `syscalltest` (`inet_fork_shared`, `pidfd_getfd_inet`) | Shared sockets |

Tests from the host (`.claude/skills/run-leandros/`):

| Test | Covers |
|---|---|
| `udppeertest.py` (`--suite udppeer`; `--suite nichop`) | A second NIC wired to a Python peer that speaks raw Ethernet: fragments, IGMP, ICMP errors, broadcast; as a router, published ports |
| `v6injecttest.py` (`--suite v6inject`) | Router advertisements, duplicate addresses, MTU and MLD from a peer |
| `multinic.py` | Two wired NICs: leases, metrics, routing, failover |
| `netroamtest.py` (`--suite netroam`) | Wi-Fi roaming between two subnets on the simulated radio; sshd and a UDP server answer on every address |
| `netmetrictest.py`, `netwatchtest.py` | Route metrics; the `netwatch=` option |

`userland/netcheck` measures a real network (`net.test=1` runs it at boot): the NIC, link speed, the lease, DNS, a gateway ping, HTTP and download throughput. `netcheck --get URL [--par N] [--secs S] [--mb M]`, `--if NAME`, `--via HOST PORT [HOLD_S]` (which interface a new flow leaves by) and `--udp-echo PORT [SECS]` are for use by hand. It prints `NETCHECK <step>: PASS|FAIL` lines.

[`scripts/netpath-check.py`](../../scripts/netpath-check.py) measures why a page loads slowly, on LeandrOS and on Linux alike: lookups per name server, connections and pages per address family, lost frames, and with `--watch` the gaps between router advertisements. [`scripts/macvlan-hw-check.sh`](../../scripts/macvlan-hw-check.sh) checks a MACVLAN link on a real card.

## See also

- [netctl.md](netctl.md): the control protocol for interfaces and Wi-Fi.
- [vfs.md](vfs.md): socket nodes, open file descriptions.
- [security.md](security.md): `connect` permission, privileged ports, raw sockets.
- [../kernel/event-loop.md](../kernel/event-loop.md): `poll` and `epoll`.
- [../kernel/namespaces.md](../kernel/namespaces.md) and [../userland/containers.md](../userland/containers.md): namespaces and containers.
- [../getting-started/running.md](../getting-started/running.md): host network backends (SLIRP, vmnet).
