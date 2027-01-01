# smoltcp 0.11.0, patched for LeandrOS

Vendored from crates.io (`smoltcp-0.11.0`), used through `[patch.crates-io]`
in the workspace `Cargo.toml`. `Cargo.toml` is the published one with the
examples, benches, dev-dependencies and profile removed (a workspace member
needs only the library). Every change in `src/` is marked `LEANDROS`: the TCP
loss recovery below (lane wifirx, 2026-10-17) and the UDP/ICMP/IPv4 changes
of lane udp2 (2026-10-18, second section).

Why: upstream 0.11 TCP recovers from loss by go-back-N. Over the laptop's
Wi-Fi (1 % air loss, RTT swinging 15-170 ms) one lost segment resent the whole
window in flight. In QEMU with `netshape=eth0:8000:8000:64:256:2:10` (8 Mbit/s,
1 % loss) a 4 MB transfer from the guest put 1.46x the payload on the wire
and ran at 0.51 MB/s instead of 0.90. Patched: 1.07x, 0.90 MB/s (the
link rate).

1. **RTO restart on ACK of new data** (RFC 6298 5.3). Upstream kept the
   retransmission timer armed from the first send while data stayed
   outstanding, so a long transfer over a queued link hit the RTO while ACKs
   were still arriving.
2. **RTO floor 200 ms** (Linux `TCP_RTO_MIN`; upstream 10 ms).
3. **Fast retransmit sends one segment** (RFC 5681 3.2) and then resumes at
   the highest sequence already sent; upstream rewound to SND.UNA. A partial
   ACK during the recovery retransmits the next hole at once (NewReno,
   RFC 6582, `recover_seq`). An RTO still goes back to SND.UNA.
   The timer, the recovery point and the counters change only once the
   segment is really out: under the iwlwifi/netshape TX backpressure the
   device often refuses a frame, and the attempt is simply repeated on the
   next poll. The recovery point is set when recovery starts and never moved
   by a retransmit inside it (else every later ACK looks partial). A fast
   retransmit clears the RTT sample (Karn) but does not inflate the RTT
   estimate the way an RTO does.
4. **A window update does not end a run of duplicate ACKs** (it is not
   counted either). Upstream reset the count, so a peer whose receive window
   moved during a loss never reached three.
5. `reset()` also clears the duplicate-ACK state.
6. `RECOVERY_STATS` (fast retransmits, RTOs, partial ACKs, duplicate ACKs),
   shown by the net server as the `tcp_recovery:` line of `/proc/net/nic`.

Tests: `test_fast_retransmit_after_triple_duplicate_ack` was rewritten for
the new behaviour (one segment, partial ACK retransmits the next hole),
`test_ack_of_new_data_restarts_rto` and `test_recovery_ends_at_recover_point`
are new, `test_rtt_estimator` expects the 200 ms floor and
`test_fast_retransmit_duplicate_detection_with_window_update` that a window
update keeps the count. To run them, copy the crate with the crates.io `Cargo.toml`
(dev-dependencies) and `cargo test --lib socket::tcp` on the host (582/582
pass).

Not done: SACK-based recovery.

## Lane pitcp / pitcp2 (2026-10-28): congestion control

`Cc` in `socket/tcp.rs` (`tcp.cc=none|reno|cubic`, default cubic; unknown values log a warning). After the review:

1. cwnd grows only when cwnd-limited (flight + MSS >= cwnd; slow start: 2*flight >= cwnd) and is clamped to max(peer window, send buffer). Loss uses the flight size for `w_max`/`ssthresh`.
2. CUBIC is integer-only (`icbrt`, ms units, i128); K is computed once per epoch. `w_max` changes only on loss; with no loss in the epoch K = 0. Reno-friendly region (`w_est`, alpha 0.53) added.
3. A repeated RTO (`rto_count > 0`) keeps ssthresh/w_max (RFC 5681 3.1). After an RTO `rto_recover` records the highest sent sequence so dupacks of the resend do not reduce again (RFC 6582).
4. Restart after idle > RTO: cwnd = IW and the CUBIC epoch is shifted by the idle time (RFC 5681 4.1).
5. `/proc/net/tcpsnd` `t_ms` is signed (negative when the timer is overdue).

Tests: `Cc` unit tests plus `test_dupacks_after_rto_do_not_reduce_again`; legacy tests that assume no CC pin `TEST_CC_MODE` to 0 (thread-local). Not done: fast-recovery inflation, fast convergence.

## Lane udp2 (2026-10-18): UDP demultiplexing, ICMP errors, IPv4 fragments

The net server enables `proto-igmp`, `proto-ipv4-fragmentation`,
`reassembly-buffer-count-16` and `iface-max-multicast-group-count-32`.

1. **UDP demultiplexing like Linux** (`process_udp`, `udp::Socket::score`).
   Broadcast and multicast go to *every* socket that accepts them (upstream:
   the first in slot order). Unicast goes to the best match (bound address
   +4, connected peer +8), the most recently bound on a tie, or within a
   SO_REUSEPORT group (`set_reuseport`) the one an FNV hash of the 4-tuple
   picks. A socket bound to an address no longer hears broadcast/multicast.
2. **Connected UDP** (`set_peer`): only the peer's datagrams are accepted, at
   demultiplexing time, so datagrams queued before a (re)connect stay.
   An IPv6 peer has a source address (`set_source`), fixed until the peer changes.
   `unbind_port` gives up the port but keeps the queue (connect(AF_UNSPEC)).
3. **UdpMetadata** carries, received: the destination address, TOS byte and
   TTL (IP_PKTINFO, IP_RECVTOS, IP_RECVTTL); sent: a source address and a TTL
   per datagram. Equality still compares only endpoint and packet meta.
   `PacketMeta::tos` sets the IPv4 TOS of a sent packet (also on fragments).
4. **ICMP errors reach sockets** (`icmpv4_error`): destination unreachable
   and time exceeded are mapped like Linux's icmp_err_convert. A connected
   UDP socket whose peer the quote names gets a *fatal* one as a pending
   error (`error`/`take_error`, wakes the reader); a TCP socket in SYN-SENT
   whose SYN (ports and sequence number) it names closes with the errno
   (`process_icmp_error`, `error`). `Icmpv4Repr::parse` no longer
   refuses a quoted packet whose total length exceeds the quote (every real
   error about a datagram longer than 8 bytes was dropped).
5. **Fragmentation**: every non-last fragment carries a multiple of 8 payload
   bytes (upstream used the whole MTU); the fragmenter buffer is a growing
   Vec (no 64 KiB array inside `Interface`); a packet being fragmented is not
   overwritten by the next one (the socket waits as for a full device), and
   all fragments go out in one poll. Reassembly refuses a datagram ending
   past 65535 bytes, drops the whole datagram on any fragment error, and
   frees a large buffer when its slot is reused or expires.
6. `Interface::ipv4_multicast_groups()` lists the joined groups
   (/proc/net/igmp).

Tests: `src/iface/interface/tests/leandros.rs` (9 tests: broadcast and
multicast to every socket, unicast best match, SO_REUSEPORT spreading,
ICMP port unreachable on connected/unconnected UDP, TCP SYN-SENT ended by
host unreachable, fragmented broadcast round trip, fragment offsets, TOS and
TTL per datagram, a port-unreachable round trip), plus `send_pending` (a closed socket waits for its queue). With the crates.io Cargo.toml: 591/591 pass.

## Lane sshlate (2026-10-19): neighbor cache entries no longer lapse under traffic

Upstream fills an ARP entry only from ARP and drops it 60 s later however
busy the peer is. The first packet to it after that is dropped and an ARP
request goes out instead (`NeighborPending`), and for 1 s (`SILENT_TIME`,
one limiter for the whole cache) every packet to any unresolved neighbor is
dropped too. On the laptop 1 Hz pings from the Mac lost exactly one reply
every 60 s (seq 43, 103, 163-165, 225, 285 of 300: 2.3 %), and a busy TCP
peer lost a segment a minute (an RTO stall, longer while the ARP exchange
itself is lost on a loaded Wi-Fi link).

1. **Refresh from traffic** (`Cache::refresh`, called by `process_ethernet`
   for every IPv4 frame): a unicast frame from hardware address M extends
   every entry that maps to M by `ENTRY_LIFETIME` (upstream 0.12's
   `reset_expiry_if_existing` covers on-link sources only; matching on M
   also keeps the router's entry alive for off-link traffic). Only ARP /
   NDISC replace a mapping.
2. **Stale entries stay usable** (Linux NUD_STALE): an IPv4 entry that
   expired less than `STALE_LIFETIME` (60 s) ago is still used by
   `lookup_hardware_addr` / `has_neighbor`, and a broadcast ARP request for
   it is queued (`want_probe`, at most one a second) and sent by
   `Interface::poll` (`neighbor_probe_egress`) with its own TX token. Past
   that, upstream's behaviour (drop + request). IPv6: see the last section.

Tests: `test_stale_neighbor_used_while_refreshing`,
`test_neighbor_refreshed_by_ipv4_traffic` (tests/ipv4.rs). With the
crates.io Cargo.toml: 593/593 pass.

## Lane netabi (2026-10-19): Linux keepalive, duplicate SYNs

1. **Keepalive like Linux** (`set_keep_alive_probes`, `keep_alive_intvl`,
   `keep_alive_cnt`, `keep_alive_probes`): the first probe goes out
   `keep_alive` after the peer last spoke (upstream: the moment keep-alive
   was switched on, then every `keep_alive`); later probes every
   `keep_alive_intvl` (TCP_KEEPINTVL); after `keep_alive_cnt` unanswered
   probes the connection is reset when the next would be due
   (TCP_KEEPCNT). Any segment from the peer restarts the count. A new idle
   time re-arms an armed timer (TCP_KEEPIDLE on a live socket).
2. **A segment goes to its connection before any LISTEN socket**
   (`process_tcp`): two passes, non-LISTEN sockets first. Upstream took the
   first socket in slot order, so a delayed duplicate SYN of a connection
   already out of LISTEN started a second handshake on a listener that sat
   in a lower slot.
3. **SYN in a synchronized state gets a challenge ACK** (RFC 5961 4.2,
   rate limited by the existing challenge-ACK timer) instead of being
   dropped silently; the connection is untouched.

Tests: `test_keep_alive_idle_interval_count`,
`test_keep_alive_answer_restarts_count`, `test_keep_alive_new_idle_rearms`,
`test_established_dup_syn_challenge_ack` (socket/tcp.rs),
`test_tcp_dup_syn_prefers_connection_over_listener` (tests/leandros.rs; fails
on the old `process_tcp`). With the crates.io Cargo.toml: 598/598 pass.

## SACK on active opens, ACK for too-many-holes segments, 3 SACK blocks (lane shapedl)

- `(SynSent, Syn)` (the SYN-ACK of our own connect) now records
  `remote_has_sack = repr.sack_permitted`. Only the passive open did, so
  every outbound connection offered `sackOK` and then never sent a SACK
  block; after a slow-start overshoot into a tail-dropping queue the sender
  (macOS) repaired one hole per RTO: 0.6 Mbit/s on a 20 Mbit/s netshape link,
  18.4 with the fix.
- A segment the assembler cannot hold (too many holes) is now answered with an
  immediate (duplicate) ACK instead of silently dropped (RFC 5681 4.2).
- `ack_reply` fills SACK blocks 2 and 3 with the next-lowest assembler ranges
  (RFC 2018: report as many blocks as fit), not only the first.
- `RX_STATS` counters (in-order, out-of-order, too-many-holes,
  out-of-window data segments), shown as `tcp_rx:` in `/proc/net/nic`.

## Receive-window autotuning (lane rxwin)

- `Socket::set_rx_autotune(Some(initial))` (opt-in; the net server passes
  64 KiB for every TCP socket): the advertised window is `min(free buffer,
  clamp - buffered)`, i.e. the right edge is at most `remote_seq_no + clamp`.
  `clamp` only grows, so the right edge never moves left (RFC 7323 2.4).
- Growth after Linux's dynamic right-sizing (`tcp_rcv_space_adjust`): once
  per receive RTT the octets the application read are measured; when that
  beats the best RTT so far, `clamp = min(cap, 2 * read + 16 * 1460)`.
  The receive RTT is the minimum time to receive one advertised window
  (`tcp_rcv_rtt_measure`); no growth before the first sample.
- The window scale is still negotiated from the full buffer capacity.
- `RX_AUTOTUNE_STATS` (grows, largest clamp, autotuned sockets), shown as
  `tcp_rxwin:` in `/proc/net/nic`. `reset()` returns the clamp to `initial`.

Why: the fixed 2 MiB window let a sender's slow start overshoot the 256-frame
netshape RX queue (20 Mbit/s): 694-726 of ~16 k frames dropped, queue at 256.
Autotuned: 0 dropped, queue max ~105, same throughput (18.2-18.7 Mbit/s);
unshaped bulk download still reaches the 2 MiB window (2.3-2.65 Gbit/s).

Tests: `test_rx_autotune_starts_small_and_grows_for_fast_reader`,
`test_rx_autotune_slow_link_keeps_window_small`,
`test_rx_autotune_slow_reader_does_not_grow`,
`test_rx_autotune_off_advertises_whole_buffer` (both assert the right edge
never moves left). With the crates.io Cargo.toml: 602/602 pass.

## IPv6 on loopback (lane ip6lo, design-ipv6 L1)

- `tcp::Socket::set_family` / `udp::Socket::set_family`: a wildcard-bound socket
  hears one IP family only (`None` = both). An AF_INET `0.0.0.0` listener must
  not accept a v6 SYN to `::1`.
- `lookup_hardware_addr`: an IPv6 packet to one of the interface's own
  addresses goes to its own MAC (`::1` on the Ethernet-medium loopback: smoltcp
  never answers a neighbor solicitation for it).
- `get_source_address_ipv6`: `::1` to `::1` uses `::1`; no candidate returns
  `None` instead of panicking on `unwrap()` (a loopback-only or v4-only
  interface reached by a v6 destination).

## Neighbor Advertisement cache key (lane ip6rest, 2026-11-15)

`process_ndisc` filled the neighbor cache under the NA's IPv6 *source* address.
RFC 4861 keys it by the NA *target*; the two differ when a proxy answers for
another address (pasta replies to every NS from its own link-local address),
so the solicited address never resolved. `src/iface/interface/ipv6.rs` now
uses `target_addr`.

## lane lo127 (2026-11-15)

- `has_ip_addr`: an interface holding any IPv4 address in 127.0.0.0/8 owns the
  whole block (Linux lo); `get_source_address_ipv4` returns a loopback
  destination as its own source.
- `lookup_hardware_addr`: a packet to that block goes to the interface's own
  MAC, without ARP. The request to itself did not count as progress in `poll`,
  so it lay in the loopback device until the socket's one-second timer, and a
  second address within a second waited for the request rate limit on top
  (nettest `raw_close_delivers` with loopback shards).
- `raw::Socket::send_pending` / `icmp::Socket::send_pending` (like udp), so the
  net server keeps a closed raw/ICMP socket as an orphan until its queued
  packet left.

## lane tcpperf2 (2026-12-07)

- `tcp::Socket::process`: the delayed-ACK timer is capped at 100 us when the
  remote address is loopback (a request/response pair still piggybacks the
  ACK; immediate ACKs slowed tcprr by 3 us). With the 10 ms delay a loopback sender
  stalled whenever its buffer filled on an odd segment, and half the CPU time
  of a loopback TCP stream was idle waiting for that timer.
- `socket::waker::WakerRegistration::wake` wakes by reference and keeps the
  registration (upstream takes it): the net server registers a datagram
  socket's waker once, not before every poll (`readiness_sigs`).

## lane lopollscale (2026-12-07)

`Interface::poll` no longer walks every socket; its cost is proportional to the
sockets that changed (loopback round trips used to grow ~90 ns per idle socket).

- `SocketSet` keeps a **dirty list** (slots that may have something to do:
  added, mutated through `get_mut` / `try_get_mut` / `socket_mut` / `iter_mut`,
  handed a packet, or still `PollAt::Now`), a **timer index** (binary heap of
  (poll_at in us, slot): the sockets with a future deadline, so TCP
  retransmit / keepalive / TIME_WAIT / delayed-ACK, DHCP and neighbor-silence
  timers still fire) and a **touched list** (sockets a poll processed or a
  packet reached: the only ones whose state can have changed).
  `try_reserve_slot` gives each list room for every slot and a hand-over keeps
  it, so closing a socket (which marks it) never allocates.
- `socket_egress` pops the due timers into the dirty list, then dispatches
  only the dirty sockets (slot order). After each one it re-files the socket
  from its `poll_at`: dirty again (`Now`), a timer (`Time`), or neither
  (`Ingress`). A full device leaves the rest of the pass dirty.
- `poll_at` is the earliest timer, min the `poll_at` of the dirty sockets
  (a handler's `recv` marks a socket dirty; it may owe nothing, so it is
  evaluated, not assumed `Now`).
- Ingress demux loops (`raw`, `udp`, `dns`, `dhcpv4`, `tcp`, `icmp` and the
  ICMP-error paths) report the sockets they hand a packet to through
  `InterfaceInner::hits`; `socket_ingress` moves them into the set after each
  frame (`typed_mut`). The demux walks themselves are unchanged.
- `InterfaceInner::epoch` is bumped by address, route, hardware-address,
  AnyIP, multicast-group and neighbor-cache changes; `poll` marks every socket
  dirty when it moved (a socket parked on a missing neighbor, a new source
  address), so nothing waits for a timer it no longer needs.
- The net server (`servers/net/src/lib.rs`, `Rdy`) keeps each stack's last
  readiness `Sig` per slot: `readiness_sigs` re-reads only the dirty slots
  (and registers the datagram wakers of newly added slots), `readiness_moved`
  compares only the touched ones. The UDP/ICMP waker data is the slot index.
- Tests: `iface/interface/tests/pollscale.rs` (dirty set, idle poll touches
  nothing, packet marks one socket, timer index, TCP SYN retransmit fires
  with no new data, epoch marks all). Run on a scratch copy with dev
  dependencies and `medium-ip` (the test device is an IP sink).

## Ring reserve/commit (lane ringresv, 2026-12-07)

API only, unused until the txresv/rxresv lanes: `RingBuffer::{reserve_tail,
commit_tail, reserve_head, commit_head}` (raw `RingSpan`s, the empty-ring
`read_at = 0` reset happens at reserve time) and `tcp::Socket::{send_reserve,
send_commit, recv_reserve, recv_commit, buf_gen, pins}`. `reset()` bumps the
generation; a commit with a stale generation, or a send commit when sending is
no longer allowed, drops the bytes. One writer and one reader reservation at a
time (`ReserveError::Busy`). `pins` counts outstanding reservations; the owner
must not free the socket while it is non-zero. No behaviour change.

## Merge note (lane txresv2, 2026-12-08)

The udpfast (waker registered once, stack-staged sends) and txresv/ringresv
(TCP reserve/commit) sections are both kept. In `handle_send_k` the TCP
reserve path is tried first (stream, no kdata, len >= TXRESV_MIN); every other
send uses udpfast's stack-staged buffer.

Lane lolock (2026-12-08): `socket::tcp::PROF_BEGIN/PROF_END` fn-pointer hooks around the rx payload copy
(`write_unallocated` in `process`); the net server installs them (profiling counter n15). Unset = no-op.

## Lane loanring (2026-12-08): loans (rx borrows the sender's tx bytes), unused so far

Support for the loopback fast path of `orch/designs/lop4.md` (lanes 3/5): a
receiver borrows bytes that still live in the sender's tx ring instead of
copying them. Nothing calls it yet; TCP behaviour is unchanged (the socket
only differs when a loan exists). `socket-tcp` now requires `alloc`
(`VecDeque`). Positions are absolute u64 stream positions, so they survive
ring movement.

`RingBuffer` (storage/ring_buffer.rs): `retained` = already-dequeued bytes
directly behind `read_at` that are still occupied. `window()` /
`contiguous_window` / `reserve_tail` / `enqueue_*` use
`capacity - len - retained`, and the empty-ring `read_at = 0` reset is skipped
while anything is retained. `retained()`, `dequeue_allocated_retain(n)`,
`release_retained(n)` (oldest first), `reset_keep_retained()` (length = 0,
`read_at` and the prefix stay), `held_spans(off, len)` (raw spans addressed
from the retained start) and `allocated_spans(off, len)`. A plain
`dequeue_allocated` on a ring with a retained prefix joins the prefix (no hole
may open behind it). `clear()` drops the prefix; `dequeue_one/many` assert no
prefix (rx rings never have one).

`tcp::Socket`, sender side: `tx_pos()` (position of the first unacked byte),
`lend(pos, len) -> loan_gen` (range check: not before the retained start, not
past the written bytes, not below what was already returned), `loan_spans(gen,
pos, len)` (peer resolves a loan; `None` on a stale generation or range),
`release_loans_to(gen, pos)` (cumulative; partial returns are fine; stale
generation ignored), `lent()`, `retained()`, `loan_gen()`, `drop_loans()`
(owner frees the socket: bumps `loan_gen`, frees the prefix). The ACK path
retains acked bytes only while a loan is outstanding (bytes already returned
are freed at once); with nothing lent the old `dequeue_allocated` runs.
`reset()` keeps lent bytes (still-unacked lent bytes move into the retained
prefix, the rest is dropped) and does NOT bump `loan_gen`; `buf_gen` still
bumps. With no loan it is the old `clear()`. A writer that finds no room
(`send_reserve` gives empty spans) while `retained() > 0` is the caller's cue
to materialise (copy the loan, `release_loans_to`).

Receiver side: `enqueue_loaned(src, src_gen, src_off, len)` (reserves rx
space, writes nothing; errors `Range`, `Full` at `MAX_LOANS` = 64, `NoSpace`,
`OutOfOrder` when the assembler holds data), `recv_reserve_loaned(max,
resolve)` (up to 4 spans: owned bytes and resolved loans; truncated at 4
spans or at a loan that no longer resolves, `Err(InvalidState)` if the first
one does not), `recv_commit` (as before; also trims consumed loans and queues
releases), `take_loan_release() -> LoanRelease{src, src_loan_gen, upto}` for
the owner to forward to the sender's `release_loans_to` (coalesced per
sender), `release_all_loans()`, `loan_count()`, `loans()`. `reset()` releases
all loans; if a receive reservation is active the releases wait for its
`recv_commit` (the reader may still be copying out of the sender's ring).
`recv`, `recv_slice`, `peek`, `peek_slice` return `InvalidState` while loans
exist (their bytes are not in the rx ring).

Tests (crates.io manifest in a scratch copy, `cargo test --lib`): 652/652,
of which 24 new: ring (`test_retained_*`, `test_reset_keep_retained`,
`test_held_spans_bounds`) and tcp (`test_loan_tx_*`, `test_loan_rx_*`:
generation and pin rules, wraparound, partial return, reset/close with loans
outstanding, buffer-full fallback, 64-loan bound, 4-span truncation).

The loan code is behind the `tcp-loan` cargo feature (off by default, not enabled by servers/net): with it off the hot paths are the pre-loan code (net-server and smoltcp assembly identical to the base apart from panic line numbers). Test with `--features tcp-loan` (661 tests; 637 without).

## SocketSet::try_reserve_slot (fallible growth)

`SocketSet::try_reserve_slot(&mut self) -> bool` (`src/iface/socket_set.rs`, `alloc` feature) makes room for one more socket without aborting when memory is short: it reserves the `added` list, every per-kind list, the work lists, the port index (one sorted list, so filing a socket under a port allocates nothing), and the owned socket vector when no slot is free. A true answer means the next `add` cannot allocate; false means no memory (a borrowed slice that is full also answers false). The daemon calls it before building and adding a socket and answers ENOMEM on false; `add` itself still grows infallibly and is only called after a successful reservation.

## Initial sequence numbers (RFC 6528)

`src/seqno.rs`: the initial sequence number of a connection, active or passive, is SipHash-2-4 of both endpoints and the network namespace (`Interface::set_net_ns`) under a 128-bit key plus a 64 ns clock, not the interface's generator. The net server calls `seqno::set_key` once at boot, before the first interface, with bytes of the kernel's random generator, and seeds `Config::random_seed` of every interface from there too. `seqno::keyed` gives other identifiers under the same key.

## Received packets are checked as on Linux

- Hop-by-hop options (`process_hopbyhop`): every option is looked at, also behind the first `IPV6_HBH_MAX_OPTIONS`; for a multicast destination an option of type `11` drops the packet without an answer; the Parameter Problem pointer is the place of the option. An unknown next header in a multicast packet gets no error.
- Fragments (`PacketAssembler::add_fragment`, IPv4 and IPv6): a repeated fragment is ignored, an overlapping one or one past the end drops the datagram, a datagram in one IPv6 fragment needs no reassembly slot. `PacketAssemblerSet::get_fair`: when all slots are used the sender with the most of them gives up its oldest.
- Neighbours (`Cache::expects`, `note_request`): an ARP reply or neighbour advertisement updates an entry or answers a request of the last 8 s, it adds none otherwise. A neighbour solicitation fills the cache only when it asks for an address of ours.
- `Routes::lookup`, `Cache::lookup` and `dispatch_ip` take any address: one that is no unicast address has no route.
- TCP: segments from or to an address that is not unicast are dropped; the peer's MSS counts as at least 48.
- TCP resets (RFC 5961 3.2): one at the next expected sequence number, or right behind the last data received out of order, closes the connection, one elsewhere in the window gets a challenge ACK (at most one a second for each connection), one outside is dropped. After the peer's FIN the number before it counts too (Linux tcp_reset_check).
- DHCPv4: a router and a server must be unicast addresses; T1 and T2 count only within the lease; a lease lasts at least 20 s and is renewed after 10 s at the earliest.
- A packet that leaves in fragments is written into a part of the fragment buffer as long as itself: behind a larger earlier one the checksum of a long echo reply covered old bytes.
- An ICMP socket bound to a UDP port looks only at the quoted port, an error may quote no more than 8 bytes.

Tests: `servers/net/host-tests/src/input_tests.rs`, among them a seeded run of changed packets. Upstream's `hop_by_hop_discard_*` (pointer), `unknown_proto_with_multicast_dst_address` (no answer) and `ndsic_neighbor_advertisement_*` (asked for first) were adapted; `test_established_rst_bad_seq` uses numbers inside the window. A scratch copy needs `Cargo.toml.orig` without its `[[example]]` sections.

## Interface addresses are checked, not asserted

- `Interface::set_hardware_addr` returns `Err(AddressError)` for an address that is not unicast or not of the device's medium, `Interface::update_ip_addrs` returns false when the closure leaves an address that is neither unicast nor unspecified. Both leave the interface as it was.
- Route and neighbor lookup answer "no route" / "rate limited" for a destination that is not unicast, a route whose router is not unicast is skipped, and a packet to the unspecified address is `NoRoute`.
- `udp::Socket::send*` returns `Unaddressable` when the socket is bound to an address of the other family; `dispatch` drops such a datagram.
- IGMP reports ignore a dispatch error.

## icmp::Socket: queued messages are checked (2026-12-23)

- `dispatch` opens a queued message with `new_checked` and drops one that is
  shorter than its header, as `raw::Socket` does.
- `endpoint()` returns what the socket is bound to; the net server writes a
  ping socket's identifier into its requests.
- Tests: `socket/icmp.rs`, `test_queued_messages`.

## Listening endpoints

`Interface::add_listening` / `remove_listening`: the net server tells the interface which endpoints have a listener. `process_tcp` drops a SYN for one of them that no socket took (the listener's queue is full or a new LISTEN socket could not be allocated) instead of answering RST.

## tcp::Socket: why a connection ended (2026-12-23)

- `error()` / `take_error()`: the errno Linux keeps in `sk_err`. A received RST
  sets ECONNREFUSED (SYN-SENT), EPIPE (CLOSE-WAIT) or ECONNRESET, unanswered
  keep-alive probes and the timeout set ETIMEDOUT, an ICMP error sets its own.
  It replaces `icmp_errno`. `abort()` sets none.
- `fin_received()`: the peer's FIN has arrived.
- Test: `socket/tcp.rs`, `test_rst_error`.

## tcp::Socket: abort without the buffers (2026-12-23)

- `abort_and_free()`: like `abort()`, and frees both buffers at once, for a
  socket without an owner that only waits for its RST to be sent.
- Test: `servers/net/host-tests/src/resetq_tests.rs`.

## icmp::Socket::set_peer (2026-12-23)

A socket with a peer accepts messages from that address only (a connected raw socket).

`set_local` (2026-12-25): a socket with a local address (bind) accepts only messages sent to it and sends from it. Test:
`a_local_address_is_heard_and_sent_from`.

## tcp::Socket: options of a program (2026-12-23)

- `set_user_timeout` (TCP_USER_TIMEOUT): the connection ends with ETIMEDOUT when what was sent, or waits for a closed
  window, isn't acknowledged for this long, counted from the first try, also when the frames can't leave. `set_timeout` is
  something else: it counts from the last packet of the peer and also ends a quiet connection with keep-alive.
- `set_cork` (TCP_CORK): a segment that isn't full waits, for 200 ms at most, and an ACK goes without it. Not one that is
  sent again, nor the FIN.
- `set_rx_limit` (SO_RCVBUF): the largest window to offer, in place of the autotuning. The right edge never moves back.
- `SenderSnapshot` has what TCP_INFO shows; the round trip time there is in microseconds and starts at the first sample.
- Tests: `test_user_timeout_*`, `test_cork_*`, `test_rx_limit`.

## Limits for a peer that doesn't answer (2026-12-23)

- `Interface::set_tcp_limits(syn, data)`: how long a connection attempt, and a connection with something unacknowledged, goes
  on without an answer (Linux' `tcp_syn_retries` and `tcp_retries2`, as times). Then the socket is closed with ETIMEDOUT;
  a connection attempt ends without a reset. Upstream sends again for ever. Without limits nothing changes.
- With a limit a closed window is probed when it holds data back: first after the retransmission timeout, then after twice the
  wait each time, 120 s at most. Upstream has no such probe. A peer that answers them keeps the connection.
- `Socket::give_up_at` has the rules, together with the user timeout.
- Tests: `test_limit_*`, `test_window_probes`.

## The retransmission timer after the peer's FIN (2026-12-23)

- An ACK in CLOSE-WAIT, CLOSING or LAST-ACK, and the FIN that leads to CLOSE-WAIT or CLOSING, stops the retransmission timer
  only when nothing is in flight any more, as in ESTABLISHED (`Timer::set_for_ack`). Upstream stopped it always, so a lost
  end of the stream, or a lost FIN, was never sent again.
- `test_fin_wait_1_fin_fin` expected the stopped timer; it now expects the running one.
- Tests: `test_lost_tail_after_fin`, `test_limit_after_fin`.

## SYN cookies (2026-12-23)

- `seqno::cookie` / `check_cookie`: the sequence number of a SYN-ACK as Linux makes it: a keyed hash of the two ends and the
  network namespace, the minute, and one of eight segment sizes. Good for one to two minutes.
- `tcp::Socket::set_cookies(send, take)` on a socket in LISTEN: a SYN gets such a SYN-ACK and leaves no state, without window
  scaling and SACK; an ACK that brings a cookie back makes the socket that connection. The caller decides when
  (`servers/net/src/listenq.rs`).
- `Interface::process_tcp`: an ACK with a cookie for a listener that takes no more is dropped, not reset.
- `held_syn_acks`: up to eight such SYN-ACKs wait up to a second for the hardware address of their peer.
- Tests: `test_cookie`, `cookies_*` in `servers/net/host-tests/src/listenq_tests.rs`.

## storage::Held: memory of all rings (2026-12-23)

- Every `RingBuffer` counts the size of its storage in one total (`Held::total()`) until it is dropped. The net server
  compares it with `net.maxmem_mb` before it makes a socket.
- `count_for(owner, count)` of the ring, the packet buffer and the TCP socket: the caller counts the bytes for an owner as well
  (the memory limit of a cgroup) and hears through `Held::on_release` when they go.
- `counted_for()` of the ring, the packet buffer and the UDP socket: that owner, for a further socket of the same program.
- `udp::Socket::take_rx()` and `append_rx()`: the datagrams waiting at a socket go to the one that takes its place.
- `udp::Socket::set_rx_limit()` (2026-12-25): SO_RCVBUF. Each waiting datagram counts about what its packet takes on Linux; one
  that would go over the limit is dropped, unless nothing waits. Test: `the_receive_limit_counts_packets`.

## Counters and the neighbour list

- `iface/stats.rs`: `Interface::stats()` / `take_stats()`, packets received,
  dropped, sent and resent under the names of `/proc/net/snmp`. Plain numbers
  in `InterfaceInner`, counted where the packet is dropped or handed on.
- `Interface::neighbors(now)`: the entries of the neighbour cache and the
  addresses asked for without an answer yet.

## Neighbours that do not answer (2026-12-25)

- `Cache::asked` counts the requests per address: a second between two for one neighbour, not for the whole cache.
- `Cache::give_up`: after three requests and three seconds the entry goes, `Interface::neighbor_dead()` is true until the
  address is heard from, and every TCP socket in SYN-SENT through it ends with EHOSTUNREACH (`fail_unreachable`).
- A stale IPv6 entry is used while a unicast solicitation goes to it, as for IPv4 (`neighbor_probe_egress`), and
  IPv6 frames from a neighbour keep its entries alive too.
- Tests: `test_hush_only_the_one_asked_for`, `test_give_up`, `test_tcp_connect_fails_with_its_neighbor`,
  `test_stale_ipv6_neighbor_used_while_refreshing`.

## Routes without a router (2026-12-30)

- `Route::ON_LINK` as the `via_router` of a route: its destinations are neighbours themselves, also outside the subnets of
  the interface. `Interface::route()` returns the destination, and the ARP answer of such a neighbour is taken.
- Tests: `test_on_link`, `test_arp_reply_on_link_route`.

## A more exact route inside a subnet of the interface (2026-12-30)

- `Interface::route()` sends a destination inside a subnet of the interface through the router of a route whose prefix is longer
  than the subnet's (`Routes::lookup_longer`), as Linux does. Its own addresses and the broadcast addresses stay direct.
- `ROUTE_CAPACITY` tells the user of the crate how many routes an interface holds. With `alloc` the entries are on the heap
  (`Table`): 64 of them in place made `init_nic`'s stack frame too large for the kernel stack.
- Test: `test_longer_than_the_subnet`.

## Buffers that grow (2027-01-01)

- `tcp::Socket::grow_buffers` moves an open socket to larger buffers, with its data in and out of order.
  `plan_rx_capacity` chooses the window scale for the later size, as the SYN fixes it: a listener waits with small buffers.
- `storage::Permit`: a place in a limited budget that a socket holds together with its large buffers (`hold_permit`).
- Tests: `test_grow_buffers`, `test_plan_rx_capacity`.
