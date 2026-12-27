//! nettest — IPv4 networking basics through the net server, with the results Linux gives. The same program builds for a
//! Linux host (`cargo run -p nettest`, in `userland/`) and for LeandrOS, so the two outputs can be compared.
//!
//!   nettest [-g GATEWAY] [-d DNS_SERVER] [-n NAME] [-t IP:PORT]
//!
//!   -g  ICMP echo target (default: the default route's gateway from /proc/net/route, the way `route -n` finds it —
//!       10.0.2.2 on QEMU user-net, 192.168.105.1 on a Mac running socket_vmnet; 10.0.2.2 if the file has no default
//!       route)
//!   -d  DNS server for the raw UDP and TCP queries (default: the first nameserver in /etc/resolv.conf)
//!   -n  name to resolve (default example.com)
//!   -t  optional HTTP server for a TCP GET (e.g. a host `python3 -m http.server`); the case is SKIPped without it
//!
//! Cases:
//!   icmp_raw / icmp_dgram   4 echo requests to the gateway over SOCK_RAW (root only; EPERM for others) and over the
//!                           unprivileged SOCK_DGRAM ping socket, each reply awaited with poll(); 4/4 replies required
//!   icmp_nonblock           MSG_DONTWAIT recvfrom on an idle ICMP socket is EAGAIN at once
//!   icmp_poll_timeout       poll() for a reply that never comes (TEST-NET-1; echo replies with another seq are strays,
//!                           ignored) returns 0 after its timeout, not early, not never
//!   icmp_recv_eintr         a blocking recvfrom with nothing to read is ended by SIGALRM with EINTR (handler without
//!                           SA_RESTART)
//!   icmp_peek               MSG_PEEK on a ping socket leaves the reply queued: two peeks and the real read return the
//!                           same bytes, poll stays POLLIN and FIONREAD (if supported) is the reply's length until the
//!                           read, then 0
//!   icmp_recvmsg            recvmsg scatters ONE reply over two iovecs and fills msg_name with the gateway's address
//!   udp_dns_raw             hand-built DNS A query over UDP, answer matched by id with QR set and RCODE 0
//!   udp_getaddrinfo         libc resolver (musl: UDP via /etc/resolv.conf)
//!   tcp_dns                 the same query over TCP port 53 (2-byte length)
//!   tcp_http                GET / from -t, expects an "HTTP/1." status line
//!   tcp_shutdown            over 127.0.0.1: SHUT_WR on the client is EOF for the server while the server's reply still
//!                           reaches the client; shutdown() of an unconnected socket is ENOTCONN, of a
//!                           listener it ends the listening
//!   udp_any_two_links       a server on every interface gets a loopback burst whole and the network's datagram in turn
//!   icmp_sockopt            SO_TYPE/SO_PROTOCOL of a ping socket are SOCK_DGRAM/IPPROTO_ICMP
//!   icmp_bind_dgram/raw     bind() on ping and raw sockets: the source address, the identifier, and what is heard; with IPv6
//!   icmp_connect_dgram/raw  connect() on ping and raw sockets: send without an address, both names, AF_UNSPEC,
//!                           a raw socket hears its peer only
//!   tcp_nodelay             TCP_NODELAY reads back what was set (int, optlen 4) before and after connect, an accepted
//!                           socket inherits it and SO_KEEPALIVE from the listener, and the TCP level is on
//!                           UDP ENOPROTOOPT to set and EOPNOTSUPP to get, EOPNOTSUPP both on AF_UNIX, as on Linux
//!   tcp_nodelay_latency     informational (SKIP): write-write-read round time over 127.0.0.1 and the packet count of a
//!                           small-write burst to the DNS server, Nagle vs NODELAY
//!   tcp_keepalive           SO_KEEPALIVE and TCP_KEEPIDLE/INTVL/CNT: Linux defaults (0, 7200, 75, 9), set/get round
//!                           trip, EINVAL out of range, SO_KEEPALIVE on UDP and AF_UNIX; then a 127.0.0.1 connection
//!                           with idle=1 intvl=1 cnt=2 (dead after 3 s without an answer) sits idle 6 s and still
//!                           carries data both ways: the deadline does not kill a peer that answers its probes
//!   tcp_keepalive_probes    an idle connection to the DNS server sends >= 3 more packets in 4 s with a 1 s keepalive
//!                           than without one
//!   socket_errnos           error numbers of the socket calls for arguments and sockets that don't fit, as on Linux
//!   accept_no_descriptor    accept() without a free descriptor is EMFILE and the connection waits for the next one
//!   socket_bad_addresses    pointers to nowhere for the calls on netlink and ICMPv6 sockets are EFAULT
//!   empty_read              read() of 0 bytes takes no datagram and does not wait, recv() of 0 bytes takes one
//!   pktinfo_index           IP_PKTINFO names lo and tun links of a new network namespace by their numbers there
//!   new_netns_empty         a new network namespace has no link of one that just ended with something still to send
//!   unix_names              getsockname, getpeername and accept name both ends of an AF_UNIX connection, also without the listener
//!   unix_bind_twice         two binds of one AF_UNIX socket at once: one wins, the other is EINVAL and leaves no node
//!   tun_close_and_move      a tun link closed while it moves to another network namespace is in neither afterwards
//!   listener_end_and_device a listener that leaves its link while another thread ends it is on no link afterwards
//!   udp_link_gone           a UDP socket whose link closes during its sends goes on through another link
//!   udp_spread_link_gone    a UDP socket that sent through two links loses the first: answers through the other arrive, and
//!                           with none there recv is EAGAIN
//!   udp_later_link          a wildcard UDP server hears on links that come after its bind, also after it lost all it had
//!   udp_link_replaced       a wildcard UDP server that ends after its link was replaced leaves nothing on the new one
//!   udp_unbound_device      a wildcard UDP server bound to an interface and unbound again hears on the next link
//!   icmp_raw_link_gone      a raw ICMP or ICMPv6 socket loses the link it was made on: it still hears the echoes on lo
//!   tcp_syn_cookies         a wrong cookie opens nothing, a right one a working connection, also behind 70 unfinished
//!                           handshakes
//!   tcp_retry_limits        tcp_syn_retries and tcp_retries2 end what gets no answer with ETIMEDOUT; a peer that answers
//!                           the probes of its closed window keeps the connection (about 20 s)
//!   tcp_lost_tail           data, and a FIN, lost after the peer has closed its direction is sent again
//!   bind_to_device          with two links into one network a socket bound to one (UDP, TCP, raw ICMP) sends and hears
//!                           there only; who may change it (EPERM); ENODEV when the link is gone
//!   tcp_cork                a corked partial segment waits for the uncork, or about 200 ms
//!   tcp_user_timeout        an idle connection stays, one with a closed window ends with ETIMEDOUT
//!   so_rcvbuf               doubled and bounded when read back, inherited on accept, bounds what waits unread
//!   so_linger_wait          close() waits for a peer that takes nothing until the time is over, not for one that does
//!   tcp_info_live           TCP_INFO has the round trip time, window and segment size of the connection
//!   udp6_source             getsockname, /proc/net/udp6 and sock_diag name the source address of a connected IPv6 socket, and
//!   udp6_source_lo          the datagrams have it: on-link, off-link, link-local, loopback, mapped, in a namespace as podman's
//!   udp6_pktinfo            IPV6_PKTINFO with sendmsg gives one datagram its source address and interface, or an error
//!   ping_tool               /bin/ping -c 2 GATEWAY gets 2 replies and writes nothing to stderr (its SOCK_RAW reads carry
//!                           the IPv4 header; the libc startup prints no debug)
//!   proc_net_route          /proc/net/route has an UP|GATEWAY default route
//!   proc_net_dev            the default route's interface is in /proc/net/dev and its tx_packets grew across the ICMP
//!                           cases
//!   proc_net_tcp            a 127.0.0.1 listener (st 0A) and both ends of a connection to it (st 01) appear with our euid
//!   proc_net_udp            a bound UDP socket appears (st 07)
//!   proc_net_unix           a listening AF_UNIX path appears with __SO_ACCEPTCON
//!
//! Output: "<name>: PASS|FAIL ...|SKIP ..." per case and a summary "nettest: N passed, M failed, K skipped". Exit
//! status = failures (capped).

mod icmp;
mod opts;
mod proc;
mod races;
mod small;
mod src6;
mod sys;
mod tcp;
mod udp;
mod wire;

use sys::*;

/// NETTEST_ONLY=name,name: run just those groups (a bisection aid); unset runs all.
fn want(name: &str) -> bool { std::env::var("NETTEST_ONLY").map_or(true, |o| o.contains(name)) }

fn usage() -> ! {
    eprintln!("usage: nettest [-g gateway] [-d dns] [-n name] [-t ip:port]");
    std::process::exit(2)
}

fn main() {
    // std ignores SIGPIPE and catches SIGSEGV; the cases (and /bin/ping) want both as a C program has them.
    unsafe { libc::signal(libc::SIGPIPE, libc::SIG_DFL); libc::signal(libc::SIGSEGV, libc::SIG_DFL); }
    let (mut gw, mut dns, mut name, mut http) = (None, None, "example.com".to_string(), None);
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        // "-g X" and "-gX", like getopt
        let Some((o, rest)) = a.strip_prefix('-').and_then(|a| Some((a.chars().next()?, a.get(1..)?.to_string()))) else { break };
        if !"gdnt".contains(o) { usage(); }
        let v = if rest.is_empty() { args.next().unwrap_or_else(|| usage()) } else { rest };
        match o { 'g' => gw = Some(v), 'd' => dns = Some(v), 'n' => name = v, _ => http = Some(v) }
    }
    let route = proc::default_route();
    let gw = gw.or_else(|| route.as_ref().map(|r| r.0.clone())).unwrap_or_else(|| "10.0.2.2".into());
    let dns = dns.or_else(proc::first_nameserver).unwrap_or_else(|| gw.clone());
    let (gw, dns, name) = (gw.as_str(), dns.as_str(), name.as_str());
    println!("nettest: uid {}, gateway {gw}, dns {dns}, name {name}", euid());

    let ifn = route.as_ref().map_or("", |r| r.1.as_str());
    proc::route(route.as_ref());
    let tx0 = if route.is_some() { proc::dev_tx_packets(ifn) } else { None };
    if want("icmp_echo_case_icmp_raw") { icmp::echo("icmp_raw", libc::SOCK_RAW, gw); }
    if want("icmp_echo_case_icmp_dgram") { icmp::echo("icmp_dgram", libc::SOCK_DGRAM, gw); }
    if want("icmp_timeout_cases") { icmp::timeouts(); }
    if want("icmp_peek_cases") { icmp::peek(gw); }
    if want("ping_tool") { icmp::ping_tool(gw); }
    if want("udp_dns_raw") { udp::dns_raw(dns, name); }
    if want("udp_getaddrinfo") { udp::getaddrinfo(name); }
    if want("tcp_dns") { tcp::dns(dns, name); }
    if want("tcp_http") { tcp::http(http.as_deref()); }
    if want("tcp_shutdown") { tcp::shutdown(); }
    if want("tcp_kill_closes") { tcp::kill_closes(); }
    if want("lo_slash8") { tcp::lo_slash8(); }
    if want("udp6_connect_v4") { udp::v6_connect_v4(); }
    if want("udp6_source") { src6::source(); }
    if want("udp6_pktinfo") { src6::sendmsg_pktinfo(); }
    if want("udp_any_two_links") { udp::any_two_links(dns, name); }
    if want("raw_close_delivers") { icmp::raw_close_delivers(); }
    if want("icmp_sockopt") { icmp::sockopt(); }
    if want("icmp_connect") { icmp::connected(); }
    if want("icmp_bind") { icmp::bound(); }
    if want("tcp_nodelay") { tcp::nodelay(); }
    if want("tcp_nodelay_latency") { tcp::nodelay_latency(dns, ifn); }
    if want("tcp_keepalive") { tcp::keepalive(); }
    if want("socket_errnos") { opts::errnos(); }
    if want("accept_no_descriptor") { opts::accept_no_descriptor(); }
    if want("socket_bad_addresses") { small::bad_addresses(); }
    if want("empty_read") { small::empty_read(); }
    if want("pktinfo_index") { small::pktinfo_index(); }
    if want("new_netns_empty") { small::new_netns_empty(); }
    if want("unix_names") { opts::unix_names(); }
    if want("unix_bind_twice") { races::unix_bind_twice(); }
    if want("tun_close_and_move") { races::tun_close_and_move(); }
    if want("listener_end_and_device") { races::listener_end_and_device(); }
    if want("udp_link_gone") { races::udp_link_gone(); }
    if want("udp_spread_link_gone") { races::udp_spread_link_gone(); }
    if want("udp_later_link") { races::udp_later_link(); }
    if want("udp_link_replaced") { races::udp_link_replaced(); }
    if want("udp_unbound_device") { races::udp_unbound_device(); }
    if want("icmp_raw_link_gone") { races::icmp_raw_link_gone(); }
    if want("tcp_syn_cookies") { wire::syn_cookies(); }
    if want("tcp_retry_limits") { wire::retry_limits(); }
    if want("tcp_lost_tail") { wire::lost_tail(); }
    if want("bind_to_device") { wire::bind_to_link(); }
    if want("tcp_cork") { opts::cork(); }
    if want("tcp_user_timeout") { opts::user_timeout(); }
    if want("so_rcvbuf") { opts::rcvbuf(); }
    if want("so_linger_wait") { opts::lingering(); }
    if want("tcp_info_live") { opts::info(); }
    if want("tcp_keepalive_probes") { tcp::keepalive_probes(dns, ifn); }
    if want("proc_net_dev") { proc::dev(ifn, tx0); }
    if want("proc_net_tcp") { proc::tcp(); }
    if want("proc_net_udp") { proc::udp(); }
    if want("proc_net_unix") { proc::unix(); }
    if want("connect_unspec") { udp::connect_unspec(); }

    let (p, f, s) = totals();
    println!("nettest: {p} passed, {f} failed, {s} skipped");
    std::process::exit(f.min(100) as i32);
}
