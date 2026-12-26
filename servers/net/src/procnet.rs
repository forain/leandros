//! `/proc/net/*` in the Linux formats, so stock tools can read the network
//! state: `route` (busybox/net-tools `route -n`, `netstat -r`, and anything
//! that looks for the default gateway the way those do), `dev` (per-interface
//! counters: `ifconfig`, `netstat -i`, bottom's network graph), `tcp`, `udp`,
//! `unix` (`netstat`, `ss` without netlink) plus header-only `tcp6`, `udp6`,
//! `raw`, `raw6` so a tool that reads the whole family finds every file.
//!
//! The VFS calls [`generate`] (registered with `vfs::set_proc_net_gen`) on
//! every open and parks the bytes in an ephemeral snapshot, like the rest of
//! /proc. The files are those of `/proc/<pid>/net`, so they show the network
//! namespace the VFS asks for, whoever reads. Nothing here holds a VFS lock. Lock order is the net server's own:
//! SOCK_TABLES alone (snapshotted, then released), then BOUND_PATHS alone,
//! then one stack at a time.
//!
//! Field notes (all as Linux prints them on a little-endian machine):
//! - IPv4 addresses are `%08X` of the network-order word, i.e. the four octets
//!   read as a little-endian u32: 10.0.2.2 is `0202000A`. Ports are host order.
//! - `inode` is the socket's open-file-description id (shared by dup/fork
//!   copies, like an inode), not a real inode number: there is no sockfs.
//! - `uid` is the effective uid of the process whose table holds the socket.

use alloc::vec::Vec;
use vfs::Text;
use core::fmt::Write;
use core::sync::atomic::Ordering;

use smoltcp::socket::{tcp, udp, AnySocket};
use smoltcp::wire::{IpAddress, IpEndpoint};

use super::*;
use super::iface;
use super::nldiag::{once, BssRow, EthLink, InetRow, Proto, UnixRow, WifiLink};

/// Net daemon counters (`netd:` line of /proc/net/nic): passes, the most
/// frames one pass took from the NICs, targeted vs broadcast readiness wakes.
pub(crate) static NETD_PASSES: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
/// Why daemon passes started: a kick was pending, a NIC asked for another
/// pass at rearm, smoltcp's timer cut the sleep short. `NETD_LAST_SLEEP_US`:
/// the last sleep chosen.
pub(crate) static NETD_KICK_PASSES: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
pub(crate) static NETD_REARM_PASSES: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
pub(crate) static NETD_TIMER_SLEEPS: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
pub(crate) static NETD_LAST_SLEEP_US: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
/// Parks that ended before their deadline with no kick pending: a wake from
/// someone else (a broadcast, or a bit-only wake on NETD_TAG's bit).
/// `NETD_EARLY_SITE`: that waker's call site when `sched.wakestat=1`.
/// Sleeps at the 1 kHz cadence of a polled NIC that saw traffic recently.
/// Passes that smoltcp asked for at once (`poll_delay` 0): back-to-back
/// re-polls plus the 200 us anti-spin sleeps after a streak.
/// Timer-limited sleeps that actually ran to their deadline (no kick ended
/// them): the passes smoltcp's timers themselves cost.
pub(crate) static NETD_TIMER_EXPIRED: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
/// Passes where smoltcp wanted to send at once but the driver queue was full:
/// slept until the drain kick instead of re-polling.
pub(crate) static NETD_TX_HELD_SLEEPS: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
pub(crate) static NETD_IMMEDIATE: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
/// Timer-limited sleeps by length: <100 us, <1 ms, <10 ms, >= 10 ms.
pub(crate) static NETD_SLEEP_HIST: [core::sync::atomic::AtomicU64; 4] = [const { core::sync::atomic::AtomicU64::new(0) }; 4];
/// Frames sent / received per pass: 0, 1, 2-7, 8-63, 64+.
pub(crate) static NETD_TX_HIST: [core::sync::atomic::AtomicU64; 5] = [const { core::sync::atomic::AtomicU64::new(0) }; 5];
pub(crate) static NETD_RX_HIST: [core::sync::atomic::AtomicU64; 5] = [const { core::sync::atomic::AtomicU64::new(0) }; 5];
pub(crate) static NETD_ACTIVE_SLEEPS: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
pub(crate) static NETD_EARLY_WAKES: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
pub(crate) static NETD_EARLY_SITE: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
pub(crate) static NETD_MAX_RX: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
pub(crate) static NETD_TAG_WAKES: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
pub(crate) static NETD_BCAST_WAKES: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
/// Receive buffer of the last TCP socket created (its advertised window).
pub(crate) static TCP_RXBUF_LAST: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

fn ip4(o: [u8; 4]) -> alloc::string::String { alloc::format!("{}.{}.{}.{}", o[0], o[1], o[2], o[3]) }

/// /proc/net/nic (LeandrOS-specific): one section per netif, headed by an
/// `[ifname]` line, in registry order (wired NICs first, so `eth0`'s keys are
/// the first match for a reader that ignores sections): the driver's
/// `key: value` facts, then the interface's routing, DHCP and traffic state.
/// Then the daemon's counters. `driver: none` without a NIC.
fn nic(w: &mut Out) {
    if drivers::netdev::count() == 0 {
        let _ = w.write_str("driver: none\nrealtek: none\nintel: none\n");
    }
    let def = iface::snapshot().iter().find(|i| i.default_route).map(|i| i.id);
    for nif in drivers::netdev::iter() {
        let id = nif.id as usize;
        let _ = writeln!(w, "[{}]", nif.name());
        let mut s = alloc::string::String::new();
        nif.info_lines(&mut s);
        let _ = w.write_str(&s);
        let _ = writeln!(w, "ifname: {}", nif.name());
        let r = iface::rt(nif.id);
        let _ = writeln!(w, "kind: {}", match nif.kind { drivers::netdev::Kind::Wired => "wired", drivers::netdev::Kind::Wifi => "wifi" });
        let _ = writeln!(w, "ifindex: {}", nif.ifindex());
        let _ = writeln!(w, "carrier: {}", if r.carrier { "up" } else { "down" });
        let _ = writeln!(w, "metric: {}", r.metric);
        match r.cfg {
            Some(c) => { let _ = writeln!(w, "ipv4: {}/{}", ip4(c.addr), c.prefix); }
            None => { let _ = writeln!(w, "ipv4: -"); }
        }
        let _ = writeln!(w, "default_route: {}", if def == Some(nif.id) { "yes" } else { "no" });
        let d = iface::DHCP[id].lock();
        match &d.lease {
            Some((a, p, r, dns, t)) => {
                let _ = writeln!(w, "dhcp: bound");
                let _ = writeln!(w, "address: {}/{}", ip4(*a), p);
                let _ = writeln!(w, "gateway: {}", r.map(ip4).unwrap_or_else(|| alloc::string::String::from("-")));
                let list: alloc::vec::Vec<alloc::string::String> = dns.iter().map(|x| ip4(*x)).collect();
                let _ = writeln!(w, "dns: {}", if list.is_empty() { alloc::string::String::from("-") } else { list.join(" ") });
                let _ = writeln!(w, "lease_age_s: {}", sched::ticks().saturating_sub(*t) / 100);
            }
            None => {
                let _ = writeln!(w, "dhcp: searching");
            }
        }
        let _ = writeln!(w, "dhcp_restarts: {} leases: {} lost: {}", d.restarts, d.leases, d.lost);
        drop(d);
        let st = &iface::STATS[id];
        let _ = writeln!(w, "stack_rx: {} packets {} bytes {} dropped {} weak_host", st.rx_pkts.load(Ordering::Relaxed),
                         st.rx_bytes.load(Ordering::Relaxed), st.rx_drop.load(Ordering::Relaxed),
                         st.rx_weak_host.load(Ordering::Relaxed));
        let _ = writeln!(w, "stack_tx: {} packets {} bytes {} dropped {} held", st.tx_pkts.load(Ordering::Relaxed),
                         st.tx_bytes.load(Ordering::Relaxed), st.tx_drop.load(Ordering::Relaxed),
                         st.tx_held.load(Ordering::Relaxed));
    }
    let _ = write!(w, "netd_why: kicked {} rearm {} timer_sleeps {} last_sleep_us {} early {} active {}",
                   NETD_KICK_PASSES.load(Ordering::Relaxed), NETD_REARM_PASSES.load(Ordering::Relaxed),
                   NETD_TIMER_SLEEPS.load(Ordering::Relaxed), NETD_LAST_SLEEP_US.load(Ordering::Relaxed),
                   NETD_EARLY_WAKES.load(Ordering::Relaxed), NETD_ACTIVE_SLEEPS.load(Ordering::Relaxed));
    let _ = write!(w, " rearm_capped {} nostack_drop {}", crate::REARM_CAPS.load(Ordering::Relaxed),
                   crate::RX_NO_STACK_DROPS.load(Ordering::Relaxed));
    let _ = write!(w, " immediate {} tx_held {} timer_expired {} timer_hist {}/{}/{}/{}", NETD_IMMEDIATE.load(Ordering::Relaxed),
                   NETD_TX_HELD_SLEEPS.load(Ordering::Relaxed), NETD_TIMER_EXPIRED.load(Ordering::Relaxed),
                   NETD_SLEEP_HIST[0].load(Ordering::Relaxed), NETD_SLEEP_HIST[1].load(Ordering::Relaxed),
                   NETD_SLEEP_HIST[2].load(Ordering::Relaxed), NETD_SLEEP_HIST[3].load(Ordering::Relaxed));
    match NETD_EARLY_SITE.load(Ordering::Relaxed) {
        0 => {}
        site => sched::gdwake::site_name(site, &mut |f, l| { let _ = write!(w, " early_site {}:{}", f, l); }),
    }
    let _ = writeln!(w);
    let _ = write!(w, "netd_kick:");
    drivers::netdev::kick_sites(&mut |f, l, n, pid| {
        let f = f.rsplit('/').next().unwrap_or(f);
        let _ = write!(w, " {}:{}={}@{}", f, l, n, pid);
    });
    let _ = writeln!(w);
    let _ = writeln!(w, "fwd: conntrack {}", super::fwd::ct_len());
    super::fwd::dump_stats(w);
    {
        let mut ports = alloc::vec::Vec::new();
        super::fwd::live_tcp_nat_ports(&mut ports);
        let _ = write!(w, "fwd_nat_tcp:");
        for p in ports { let _ = write!(w, " {}", p); }
        let _ = writeln!(w);
        super::fwd::dump_tcp_ct(w);
    }
    let _ = writeln!(w, "netd: passes {} max_rx_per_pass {} wakes tagged {} broadcast {} rx_irq {} virtio_rx_irqs {} tcp_rx_buf {} netctl_wakes {}",
                     NETD_PASSES.load(Ordering::Relaxed), NETD_MAX_RX.load(Ordering::Relaxed),
                     NETD_TAG_WAKES.load(Ordering::Relaxed), NETD_BCAST_WAKES.load(Ordering::Relaxed),
                     if drivers::netdev::iter().any(|n| n.rx_irq_driven()) { "on" } else { "off" },
                     (0..4).map(drivers::virtio_net::rx_irq_count).sum::<u64>(),
                     TCP_RXBUF_LAST.load(Ordering::Relaxed),
                     crate::netctl::WAKES.load(Ordering::Relaxed));
    let _ = write!(w, "netd_pass_hist: tx");
    for h in NETD_TX_HIST.iter() { let _ = write!(w, " {}", h.load(Ordering::Relaxed)); }
    let _ = write!(w, " rx");
    for h in NETD_RX_HIST.iter() { let _ = write!(w, " {}", h.load(Ordering::Relaxed)); }
    let _ = writeln!(w, " (0/1/2-7/8-63/64+)");
    let r = &smoltcp::socket::tcp::RECOVERY_STATS;
    let _ = writeln!(w, "tcp_recovery: fast_retransmit {} rto {} partial_ack {} dup_acks {}",
                     r[0].load(Ordering::Relaxed), r[1].load(Ordering::Relaxed),
                     r[2].load(Ordering::Relaxed), r[3].load(Ordering::Relaxed));
    let x = &smoltcp::socket::tcp::RX_STATS;
    let _ = writeln!(w, "tcp_rx: in_order {} out_of_order {} too_many_holes {} out_of_window {}",
                     x[0].load(Ordering::Relaxed), x[1].load(Ordering::Relaxed),
                     x[2].load(Ordering::Relaxed), x[3].load(Ordering::Relaxed));
    let a = &smoltcp::socket::tcp::RX_AUTOTUNE_STATS;
    let _ = writeln!(w, "tcp_rxwin: autotuned {} grows {} max_window {}",
                     a[2].load(Ordering::Relaxed), a[0].load(Ordering::Relaxed),
                     a[1].load(Ordering::Relaxed));
    let (held, max) = crate::sockmem();
    let _ = writeln!(w, "sockmem: bytes {} max {}", held, max);
    let n = &smoltcp::iface::NEIGHBOR_STATS;
    let _ = writeln!(w, "neighbor: unresolved {} stale_sends {} refresh_requests {} refreshed_by_traffic {}",
                     n[0].load(Ordering::Relaxed), n[1].load(Ordering::Relaxed),
                     n[2].load(Ordering::Relaxed), n[3].load(Ordering::Relaxed));
}

/// The file `name` of `/proc/<pid>/net` as network namespace `ns` has it. The
/// caller holds the namespace. The NICs, their DHCP and the loopback shards
/// belong to namespace 0: elsewhere those files are empty.
pub fn generate(ns: u16, name: &[u8], out: &mut Text) {
    let mut w = Out(out);
    match name {
        b"dhcp6" | b"nic" | b"loshard" | b"wifi" if ns != 0 => {}
        b"fib_trie" => { let _ = w.write_str("Main:\n  +-- 0.0.0.0/0\n"); }
        b"route" => route(&mut w, ns),
        b"dev"   => dev(&mut w, ns),
        b"tcp"   => inet(&mut w, true, ns),
        b"udp"   => inet(&mut w, false, ns),
        b"unix"  => unix(&mut w, ns),
        b"if_inet6" => crate::ip6::proc_if_inet6(&mut w, ns),
        b"dhcp6" => crate::dhcp6::proc_dhcp6(&mut w),
        b"ipv6_route" => crate::ip6::proc_ipv6_route(&mut w, ns),
        b"nic"   => nic(&mut w),
        b"tcpsnd" => tcpsnd(&mut w, ns),
        b"listen" => super::listen::proc_listen(&mut w, ns),
        b"loshard" => crate::shard::proc_loshard(&mut w),
        b"igmp"  => crate::mcast::proc_igmp(&mut w, ns),
        b"igmp6" => crate::mcast::proc_igmp6(&mut w, ns),
        b"wifi"  => {
            let mut t = alloc::string::String::new();
            drivers::iwlwifi::scan_lines(&mut t);
            let _ = w.write_str(&t);
            // Wi-Fi netifs of a driver with no radio (yet): their `mt7921:` hardware line (chip, rev, firmware, MAC).
            for nif in drivers::netdev::iter() {
                if nif.kind == drivers::netdev::Kind::Wifi && nif.driver() == "mt7921" {
                    let mut l = alloc::string::String::new();
                    nif.info_lines(&mut l);
                    for line in l.lines().filter(|x| x.starts_with("mt7921:")) {
                        let _ = writeln!(w, "{}", line);
                    }
                }
            }
        }
        b"tcp6" => inet6(&mut w, true, ns),
        b"udp6" => inet6(&mut w, false, ns),
        b"raw" => raw(&mut w, ns),
        b"raw6" => raw6(&mut w, ns),
        b"arp" | b"snmp" | b"sockstat" | b"sockstat6" => {
            let ok = match name {
                b"arp" => crate::procstat::arp(&mut w, ns),
                b"snmp" => crate::procstat::snmp(&mut w, ns),
                _ => crate::procstat::sockstat(&mut w, ns, name == b"sockstat6"),
            };
            if ok.is_none() { w.0.set_oom(); }
        }
        b"snmp6" => crate::procstat::snmp6(&mut w, ns),
        b"netstat" => crate::procstat::netstat(&mut w, ns),
        b"packet" => crate::packet::proc_packet(&mut w, ns),
        _ => {}
    }
}

/// The stacks of namespace `ns`. (Those of one that has ended stay for a while, and its number may be another's by then: the
/// namespace's own list tells.) Takes the interface table's lock: not under a stack's.
pub(crate) fn sids(ns: u16) -> Vec<Sid> {
    let mut v = Vec::new();
    if ns == 0 {
        v.push(LO);
        v.extend(iface::nic_sids());
        v.extend(crate::shard::built_sids());
    }
    v.extend(crate::vif::ns_sids_dyn(ns));
    v
}

/// The owner of a socket as the reader's user namespace calls it.
fn uid_of(pid: u32) -> u32 { sched::ns::view_id(0, sched::euid_of(pid)) }

struct Out<'a>(&'a mut Text);

impl Write for Out<'_> {
    fn write_str(&mut self, s: &str) -> core::fmt::Result {
        self.0.extend_from_slice(s.as_bytes());
        Ok(())
    }
}

impl Out<'_> {
    /// Pad the current line to `width` columns and end it, like seq_pad().
    fn pad_line(&mut self, line_start: usize, width: usize) {
        let len = self.0.len() - line_start;
        for _ in len..width { self.0.push(b' '); }
        self.0.push(b'\n');
    }
}

fn hex_ip(o: [u8; 4]) -> u32 { u32::from_le_bytes(o) }

fn mask_of(prefix: u8) -> [u8; 4] {
    let m: u32 = if prefix == 0 { 0 } else { u32::MAX << (32 - prefix.min(32) as u32) };
    m.to_be_bytes()
}

/// /proc/net/route: the main table, which is each interface's default route
/// plus its lease's on-link subnet (the loopback stack's 127/8 is in Linux's
/// local table, not here), then the routes of its tun, veth and bridge links.
fn route(w: &mut Out, ns: u16) {
    let start = w.0.len();
    let _ = w.write_str("Iface\tDestination\tGateway \tFlags\tRefCnt\tUse\tMetric\tMask\t\tMTU\tWindow\tIRTT");
    w.pad_line(start, 127);
    const RTF_UP: u32 = 0x1;
    const RTF_GATEWAY: u32 = 0x2;
    // Lowest metric first, so a reader taking the first default route (as
    // `nettest` and most scripts do) gets the one new flows use. A netif
    // without carrier is listed last: it takes no new flows.
    let mut nifs: Vec<_> = drivers::netdev::iter().filter(|_| ns == 0).map(|n| (n, iface::rt(n.id))).collect();
    nifs.sort_by_key(|(n, r)| (!r.carrier, r.metric, n.id));
    for (nif, r) in nifs {
        let cfg = match r.cfg { Some(c) => c, None => continue };
        let name = nif.name();
        let metric = r.metric;
        if let Some(gw) = cfg.gateway {
            let start = w.0.len();
            let _ = write!(w, "{}\t{:08X}\t{:08X}\t{:04X}\t0\t0\t{}\t{:08X}\t0\t0\t0",
                           name, 0, hex_ip(gw), RTF_UP | RTF_GATEWAY, metric, 0);
            w.pad_line(start, 127);
        }
        let mask = mask_of(cfg.prefix);
        let mut net = cfg.addr;
        for i in 0..4 { net[i] &= mask[i]; }
        let start = w.0.len();
        let _ = write!(w, "{}\t{:08X}\t{:08X}\t{:04X}\t0\t0\t{}\t{:08X}\t0\t0\t0",
                       name, hex_ip(net), 0, RTF_UP, metric, hex_ip(mask));
        w.pad_line(start, 127);
    }
    let links = crate::sysnet::links(ns);
    for r in crate::tunbe::routes(ns).into_iter().filter(|r| r.table == crate::rules::TABLE_MAIN) {
        let Some(l) = links.iter().find(|l| l.index == r.oif) else { continue };
        let start = w.0.len();
        let _ = write!(w, "{}\t{:08X}\t{:08X}\t{:04X}\t0\t0\t0\t{:08X}\t0\t0\t0",
                       l.name, hex_ip(r.dst), hex_ip(r.gw.unwrap_or([0; 4])), RTF_UP | if r.gw.is_some() { RTF_GATEWAY } else { 0 },
                       hex_ip(mask_of(r.prefix)));
        w.pad_line(start, 127);
    }
}

/// /proc/net/dev. lo's traffic never leaves smoltcp's Loopback phy and is not
/// counted; a netif counts frames at the driver boundary, a tun/tap, veth or
/// bridge at its queues (`sysnet::links`).
fn dev(w: &mut Out, ns: u16) {
    let _ = w.write_str("Inter-|   Receive                                                |  Transmit\n");
    let _ = w.write_str(" face |bytes    packets errs drop fifo frame compressed multicast|bytes    packets errs drop fifo colls carrier compressed\n");
    let mut line = |name: &str, rb: u64, rp: u64, rd: u64, tb: u64, tp: u64, td: u64| {
        let _ = write!(w, "{:>6}: {:7} {:7} {:4} {:4} {:4} {:5} {:10} {:9} {:8} {:7} {:4} {:4} {:4} {:5} {:7} {:10}\n",
                       name, rb, rp, 0, rd, 0, 0, 0, 0, tb, tp, 0, td, 0, 0, 0, 0);
    };
    for l in crate::sysnet::links(ns) {
        line(&l.name, l.rx[0], l.rx[1], l.rx[2], l.tx[0], l.tx[1], l.tx[2]);
    }
}

/// One socket-table entry, copied out so no table lock is held while the
/// stacks are consulted.
#[derive(Clone, Copy)]
struct Snap { pid: u32, state: SockState, sock_type: u8, domain: u8, bound_port: u16, ofd: u32, at: u32 }

/// Every live entry of `domain` in network namespace `ns`, one per open file description (a socket
/// shared by fork or dup appears once, under the first table holding it).
///
/// None: no memory for the list. It is filled under the socket table lock, where nothing may wait for memory.
/// Entries of the same description are taken out whenever the list has doubled, so it stays short and the work n log n.
fn snapshot(domain: usize, ns: u16) -> Option<Vec<Snap>> {
    let mut v: Vec<Snap> = Vec::new();
    let (mut at, mut full) = (0, 1024);
    let tbls = SOCK_TABLES.lock();
    for t in tbls.iter() {
        if !t.in_use { continue; }
        for e in t.socks.iter() {
            if !e.in_use || e.domain as usize != domain { continue; }
            if e.netns() != ns { continue; }
            if v.len() >= full { once(&mut v, |s| (s.ofd, s.at)); full = (v.len() * 2).max(1024); }
            v.try_reserve(1).ok()?;
            at += 1;
            v.push(Snap { pid: t.pid, state: e.state, sock_type: e.sock_type,
                          domain: e.domain, bound_port: e.bound_port, ofd: e.ofd, at });
        }
    }
    drop(tbls);
    once(&mut v, |s| (s.ofd, s.at));
    v.sort_unstable_by_key(|s| s.at);
    Some(v)
}

/// Ask now and then in a loop over sockets whether the caller was killed.
fn stopped(i: usize) -> bool { i % 64 == 63 && sched::signal::fatal_signal_pending_fast() }

/// Linux's TCP_* state numbers.
fn tcp_st(s: tcp::State) -> u8 {
    use tcp::State::*;
    match s {
        Established => 0x01, SynSent => 0x02, SynReceived => 0x03, FinWait1 => 0x04,
        FinWait2 => 0x05, TimeWait => 0x06, Closed => 0x07, CloseWait => 0x08,
        LastAck => 0x09, Listen => 0x0A, Closing => 0x0B,
    }
}

/// `(state, local, remote, send_queue, recv_queue)` of the TCP socket behind
/// `h`, None if that is stale.
fn tcp_info(sid: Sid, h: SocketHandle) -> Option<(tcp::State, Option<IpEndpoint>, Option<IpEndpoint>, usize, usize)> {
    let stack = stack_for(sid);
    let s = stack.as_ref()?;
    let t = s.socket_set.try_get::<tcp::Socket>(h)?;
    Some((t.state(), t.local_endpoint(), t.remote_endpoint(), t.send_queue(), t.recv_queue()))
}

/// `peer`: that of an AF_INET6 socket, whose row has the source address of the connection, as getsockname says it.
fn udp_local(sid: Sid, h: SocketHandle, peer: Option<IpAddress>) -> Option<([u8; 16], u16)> {
    let stack = stack_for(sid);
    let s = stack.as_ref()?;
    let u = s.socket_set.try_get::<udp::Socket>(h)?;
    let ep = u.endpoint();
    Some((crate::udp_src(s, sid, u, peer).map(a16).unwrap_or([0; 16]), ep.port))
}

fn ep4(e: Option<IpEndpoint>) -> ([u8; 16], u16) {
    e.map(|e| (a16(e.addr), e.port)).unwrap_or(([0; 16], 0))
}

/// An address as 16 bytes: v6 as is, v4 in its v4-mapped form (the v4 tables print the last four).
fn a16(a: IpAddress) -> [u8; 16] {
    let mut o = [0u8; 16];
    match a {
        IpAddress::Ipv4(x) => { o[10] = 0xff; o[11] = 0xff; o[12..].copy_from_slice(&x.0); }
        IpAddress::Ipv6(x) => o = x.0,
    }
    o
}

/// /proc/net/tcp6 and udp6.
fn inet6(w: &mut Out, tcp_wanted: bool, ns: u16) { inet_fam(w, tcp_wanted, true, ns) }

/// Format an address for the v4 (`v6` false) or v6 table.
fn fa(a: &([u8; 16], u16), v6: bool) -> alloc::string::String {
    let b = a.0;
    if !v6 { return alloc::format!("{:08X}:{:04X}", u32::from_le_bytes([b[12], b[13], b[14], b[15]]), a.1); }
    alloc::format!("{:08X}{:08X}{:08X}{:08X}:{:04X}", u32::from_le_bytes([b[0], b[1], b[2], b[3]]), u32::from_le_bytes([b[4], b[5], b[6], b[7]]),
                   u32::from_le_bytes([b[8], b[9], b[10], b[11]]), u32::from_le_bytes([b[12], b[13], b[14], b[15]]), a.1)
}

/// /proc/net/tcpsnd (LeandrOS-specific): the sender state of every TCP socket
/// that has data in flight or queued (see `SenderSnapshot`).
fn tcpsnd(w: &mut Out, ns: u16) {
    let _ = writeln!(w, "local-remote una nxt flight wnd ws mss q nagle timer t_ms delay srtt rttvar rto rc dup rec cwnd ssth sent rtx acks dupacks rtofired fast partial bytes_acked");
    let now = crate::stack_now();
    for sid in sids(ns) {
        let stack = stack_for(sid);
        let Some(s) = stack.as_ref() else { continue };
        for (_, sock) in s.socket_set.iter() {
            let Some(t) = tcp::Socket::downcast(sock) else { continue };
            if t.state() != tcp::State::Established && t.state() != tcp::State::CloseWait { continue; }
            let (Some(l), Some(r)) = (t.local_endpoint(), t.remote_endpoint()) else { continue };
            let n = t.sender_snapshot(now);
            if n.sent == 0 && n.tx_queued == 0 { continue; }
            let _ = writeln!(w, "{}-{} {} {} {} {} {} {} {} {} {} {} {} {} {} {} {} {} {} {} {} {} {} {} {} {} {} {} {}",
                l, r, n.snd_una, n.snd_nxt, n.snd_nxt.wrapping_sub(n.snd_una), n.snd_wnd, n.wscale, n.mss, n.tx_queued,
                n.nagle as u8, n.timer, n.timer_in_ms, n.timer_delay_ms, n.srtt_ms, n.rttvar_ms, n.rto_ms, n.rto_count,
                n.dup_acks, n.recover, n.cwnd, n.ssthresh, n.sent, n.rtx, n.acks, n.dupacks, n.rto_fired, n.fast, n.partial, n.bytes_acked);
        }
    }
}

/// /proc/net/tcp (`tcp`) or /proc/net/udp.
fn inet(w: &mut Out, tcp_wanted: bool, ns: u16) { inet_fam(w, tcp_wanted, false, ns) }

fn inet_fam(w: &mut Out, tcp_wanted: bool, v6: bool, ns: u16) {
    let start = w.0.len();
    if v6 {
        let _ = w.write_str(if tcp_wanted {
            "  sl  local_address                         remote_address                        st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode"
        } else {
            "  sl  local_address                         remote_address                        st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode ref pointer drops"
        });
        w.pad_line(start, if tcp_wanted { 149 } else { 149 });
    } else if tcp_wanted {
        let _ = w.write_str("  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode");
        w.pad_line(start, 149);
    } else {
        let _ = w.write_str("   sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode ref pointer drops");
        w.pad_line(start, 127);
    }
    let Some(rows) = inet_rows(tcp_wanted, v6, ns, false) else { w.0.set_oom(); return };
    for (sl, r) in rows.iter().enumerate() {
        let start = w.0.len();
        if tcp_wanted {
            let _ = write!(w, "{:4}: {} {} {:02X} {:08X}:{:08X} 00:00000000 00000000 {:5} {:8} {} 1 0000000000000000 100 0 0 10 0",
                           sl, fa(&r.local, v6), fa(&r.remote, v6), r.st,
                           r.txq, r.rxq, r.uid, 0, r.inode);
            w.pad_line(start, 149);
        } else {
            let _ = write!(w, "{:5}: {} {} {:02X} {:08X}:{:08X} 00:00000000 00000000 {:5} {:8} {} 2 0000000000000000 0",
                           sl, fa(&r.local, v6), fa(&r.remote, v6), r.st,
                           r.txq, r.rxq, r.uid, 0, r.inode);
            w.pad_line(start, 127);
        }
    }
}

/// The TCP or UDP sockets of network namespace `ns`, their owners as the reader sees them; `info`: with `struct tcp_info`. None without memory for the list.
fn inet_rows(tcp_wanted: bool, v6: bool, ns: u16, info: bool) -> Option<Vec<InetRow>> {
    let want_type = if tcp_wanted { SOCK_STREAM } else { SOCK_DGRAM } as u8;
    let mut rows: Vec<InetRow> = Vec::new();
    for (i, s) in snapshot(if v6 { AF_INET6 } else { AF_INET }, ns)?.into_iter().enumerate() {
        if stopped(i) { return None; }
        if s.sock_type != want_type { continue; }
        let uid = uid_of(s.pid);
        let row = match s.state {
            // rx_queue of a listener: connections waiting for accept(), as
            // on Linux.
            SockState::InetListening { lid, local } if tcp_wanted => Some(InetRow {
                local: (a16(local.addr), local.port), remote: ([0; 16], 0), st: 0x0A,
                txq: 0, rxq: crate::listen::backlog(lid).1, uid, inode: s.ofd, info: None }),
            SockState::InetConnected { socket_handle, sid, .. } if tcp_wanted => {
                tcp_info(sid, socket_handle).map(|(st, l, r, tx, rx)| InetRow {
                    local: ep4(l), remote: ep4(r), st: tcp_st(st), txq: tx, rxq: rx, uid, inode: s.ofd, info: None })
            }
            SockState::InetBound { local_endpoint, .. } if !tcp_wanted => Some(InetRow {
                local: (a16(local_endpoint.addr), local_endpoint.port), remote: ([0; 16], 0),
                st: 0x07, txq: 0, rxq: 0, uid, inode: s.ofd, info: None }),
            SockState::InetConnected { socket_handle, remote_endpoint, sid } if !tcp_wanted => {
                let local = udp_local(sid, socket_handle, remote_endpoint.filter(|_| v6).map(|r| r.addr)).unwrap_or(([0; 16], s.bound_port));
                Some(InetRow { local, remote: ep4(remote_endpoint),
                               st: if remote_endpoint.is_some() { 0x01 } else { 0x07 },
                               txq: 0, rxq: 0, uid, inode: s.ofd, info: None })
            }
            _ => None,
        };
        if let Some(mut r) = row {
            if info && tcp_wanted { r.info = Some(crate::try_copy(&crate::tcp_info(&s.state))?); }
            rows.try_reserve(1).ok()?;
            rows.push(r);
        }
    }
    if tcp_wanted {
        // Connections whose fd is closed but which are still shutting down
        // (FIN_WAIT, LAST_ACK, ...): Linux lists them too, owned by nobody.
        // Whether the socket was a v4 or a v6 one is gone with the fd; the
        // addresses tell which table shows it.
        let root = sched::ns::view_id(0, 0);
        for sid in sids(ns) {
            let mut handles: Vec<SocketHandle> = Vec::new();
            match stack_for(sid).as_ref() {
                Some(s) if handles.try_reserve_exact(s.orphans.len()).is_ok() => handles.extend(s.orphans.iter().map(|&(h, ..)| h)),
                Some(_) => return None,
                None => continue,
            }
            for (i, h) in handles.into_iter().enumerate() {
                if stopped(i) { return None; }
                if let Some((st, l, r, tx, rx)) = tcp_info(sid, h) {
                    if l.or(r).is_some_and(|e| matches!(e.addr, IpAddress::Ipv6(_))) != v6 { continue; }
                    rows.try_reserve(1).ok()?;
                    rows.push(InetRow { local: ep4(l), remote: ep4(r), st: tcp_st(st),
                                        txq: tx, rxq: rx, uid: root, inode: 0, info: None });
                }
            }
        }
    }
    Some(rows)
}

/// The sockets of one network namespace, for NETLINK_SOCK_DIAG.
pub(crate) struct SocketsOf(pub(crate) u16);

impl super::nldiag::Sockets for SocketsOf {
    fn inet(&self, proto: Proto, v6: bool, info: bool) -> Option<Vec<InetRow>> {
        let mut rows = if proto == Proto::Raw { Vec::new() } else { inet_rows(proto == Proto::Tcp, v6, self.0, info)? };
        if proto == Proto::Raw {
            for s in snapshot(if v6 { AF_INET6 } else { AF_INET }, self.0)? {
                let Some(r) = raw_row(&s, v6) else { continue };
                rows.try_reserve(1).ok()?;
                rows.push(r);
            }
        }
        Some(rows)
    }

    fn stop(&self) -> bool { sched::signal::fatal_signal_pending_fast() }

    fn unix(&self) -> Option<Vec<UnixRow>> {
        let mut rows = Vec::new();
        let socks = snapshot(AF_UNIX, self.0)?;
        // The connected ends, to find the other one of each.
        let mut ends: Vec<(usize, bool, u32)> = Vec::new();
        ends.try_reserve_exact(socks.len()).ok()?;
        ends.extend(socks.iter().filter_map(|s| match s.state { SockState::UnixConnected { conn_idx, is_a } => Some((conn_idx, is_a, s.ofd)), _ => None }));
        ends.sort_unstable();
        for (i, s) in socks.into_iter().enumerate() {
            if stopped(i) { return None; }
            let (st, at) = match s.state {
                SockState::UnixListening { bound_idx } => (0x0A, Some(bound_idx)),
                SockState::UnixConnected { .. } => (0x01, None),
                SockState::UnixPendingAccept { .. } => (0x02, None),
                _ => (0x07, None),
            };
            let peer = match s.state {
                SockState::UnixConnected { conn_idx, is_a } => {
                    let i = ends.partition_point(|e| (e.0, e.1) < (conn_idx, !is_a));
                    ends.get(i).filter(|e| (e.0, e.1) == (conn_idx, !is_a)).map_or(0, |e| e.2)
                }
                _ => 0,
            };
            let mut name = Vec::new();
            if let Some(b) = at.and_then(|i| BOUND_PATHS.lock().get(i).filter(|b| b.in_use).map(|b| (b.path, b.path_len, b.is_abstract))) {
                let n = b.1.min(PATH_MAX);
                let end = if b.2 { n } else { b.0[..n].iter().position(|&c| c == 0).unwrap_or(n) };
                name.try_reserve_exact(end).ok()?;
                name.extend_from_slice(&b.0[..end]);
            }
            rows.try_reserve(1).ok()?;
            rows.push(UnixRow { ty: s.sock_type, st, inode: s.ofd, uid: uid_of(s.pid), name, peer });
        }
        Some(rows)
    }
}

/// The links of one network namespace, for the generic netlink families. Wi-Fi only in the initial one, and with `net.nl80211=1`.
pub(crate) struct LinksOf(pub(crate) u16);

fn vec_of<T>(n: usize) -> Option<Vec<T>> { let mut v = Vec::new(); v.try_reserve_exact(n).ok()?; Some(v) }

impl super::nldiag::Links for LinksOf {
    fn eth(&self) -> Option<Vec<EthLink>> {
        let links = super::rtnetlink::current_links(self.0);
        let mut v = vec_of(links.len())?;
        for l in links {
            // Only a NIC has a speed.
            let nic = if self.0 == 0 { drivers::netdev::iter().find(|n| n.ifindex() == l.index) } else { None };
            let (_, speed, full) = nic.map_or((false, 0, false), |n| n.link());
            v.push(EthLink { index: l.index, name: crate::try_copy(l.name.as_bytes())?, up: l.running, speed, full });
        }
        Some(v)
    }

    fn has_wifi(&self) -> bool { self.0 == 0 && drivers::nvidia_probe::cmdline_opt("net.nl80211") == Some(1) }

    fn wifi(&self) -> Option<Vec<WifiLink>> {
        let mut v = vec_of(drivers::netdev::count())?;
        for n in drivers::netdev::iter() {
            let Some(b) = drivers::wifi_api::backend(n.ifindex()) else { continue };
            let s = b.state();
            let on = s.state == netctl_abi::wifi_state::CONNECTED;
            v.push(WifiLink { index: n.ifindex(), name: crate::try_copy(n.name().as_bytes())?, mac: b.mac().unwrap_or([0; 6]), bssid: on.then_some(s.bssid),
                              ssid: crate::try_copy(s.ssid())?, freq: s.freq_mhz as u32, dbm: s.signal_dbm, kbps: s.tx_rate_kbps });
        }
        Some(v)
    }

    fn seen(&self) -> Option<Vec<BssRow>> {
        let mut v = Vec::new();
        for n in drivers::netdev::iter() {
            let Some(b) = drivers::wifi_api::backend(n.ifindex()) else { continue };
            let mut l = Vec::new();
            b.bss_snapshot(&mut l);
            v.try_reserve(l.len()).ok()?;
            for x in &l { v.push(BssRow { index: n.ifindex(), bssid: x.bssid, ssid: crate::try_copy(x.ssid())?, freq: x.freq_mhz as u32, dbm: x.signal_dbm as i16 }); }
        }
        Some(v)
    }
}

/// A SOCK_RAW socket. The only raw protocol is ICMP (ICMPv6), so its number is the local "port", as on Linux; state 7
/// (TCP_CLOSE), or 1 with the peer after a connect.
fn raw_row(s: &Snap, v6: bool) -> Option<InetRow> {
    if s.sock_type != SOCK_RAW as u8 || !matches!(s.state, SockState::IcmpUnbound | SockState::IcmpBound { .. }) { return None; }
    let src = icmpconn::src(s.ofd).map_or([0; 16], a16);
    let (remote, st) = icmpconn::of(s.ofd).map_or((([0; 16], 0), 7), |p| ((a16(p.ip), p.port), 1));
    Some(InetRow { local: (src, if v6 { 58 } else { 1 }), remote, st, txq: 0, rxq: 0, uid: uid_of(s.pid), inode: s.ofd, info: None })
}

/// /proc/net/raw: the AF_INET SOCK_RAW sockets.
fn raw(w: &mut Out, ns: u16) {
    let _ = w.write_str("  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode ref pointer drops\n");
    let mut sl = 0;
    for s in snapshot(AF_INET, ns).unwrap_or_else(|| { w.0.set_oom(); Vec::new() }) {
        let Some(r) = raw_row(&s, false) else { continue };
        let _ = writeln!(w, "{:4}: {} {} {:02X} 00000000:00000000 00:00000000 00000000 {:5} {:8} {} 2 0000000000000000 0",
                         sl, fa(&r.local, false), fa(&r.remote, false), r.st, r.uid, 0, r.inode);
        sl += 1;
    }
}

/// /proc/net/raw6: the AF_INET6 ICMPv6 sockets (local "port" is IPPROTO_ICMPV6, 58).
fn raw6(w: &mut Out, ns: u16) {
    let _ = w.write_str("  sl  local_address                         remote_address                        st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode ref pointer drops\n");
    let mut sl = 0;
    for s in snapshot(AF_INET6, ns).unwrap_or_else(|| { w.0.set_oom(); Vec::new() }) {
        let Some(r) = raw_row(&s, true) else { continue };
        let _ = writeln!(w, "{:4}: {} {} {:02X} 00000000:00000000 00:00000000 00000000 {:5} {:8} {} 2 0000000000000000 0",
                         sl, fa(&r.local, true), fa(&r.remote, true), r.st, r.uid, 0, r.inode);
        sl += 1;
    }
}

/// /proc/net/unix. Path is the bound address of a listener (`@name` for the
/// abstract namespace); connected ends show none, since which listener
/// accepted them is not recorded per end.
fn unix(w: &mut Out, ns: u16) {
    let _ = w.write_str("Num       RefCount Protocol Flags    Type St Inode Path\n");
    const SS_UNCONNECTED: u8 = 1;
    const SS_CONNECTING: u8 = 2;
    const SS_CONNECTED: u8 = 3;
    const SO_ACCEPTCON: u32 = 0x0001_0000;
    let Some(snaps) = snapshot(AF_UNIX, ns) else { w.0.set_oom(); return };
    let mut rows: Vec<(u32, u16, u8, u32, Option<usize>)> = Vec::new(); // flags, type, st, inode, bound_idx
    if rows.try_reserve_exact(snaps.len()).is_err() { w.0.set_oom(); return; }
    for s in snaps.iter() {
        let ty = s.sock_type as u16;
        let row = match s.state {
            SockState::UnixListening { bound_idx } => (if unix_listening(bound_idx) { SO_ACCEPTCON } else { 0 }, ty, SS_UNCONNECTED, s.ofd, Some(bound_idx)),
            SockState::UnixConnected { .. } => (0, ty, SS_CONNECTED, s.ofd, None),
            SockState::UnixPendingAccept { .. } => (0, ty, SS_CONNECTING, s.ofd, None),
            _ => (0, if ty == 0 { s.domain as u16 } else { ty }, SS_UNCONNECTED, s.ofd, None),
        };
        rows.push(row);
    }
    let bound = BOUND_PATHS.lock();
    for (flags, ty, st, inode, bidx) in rows {
        let _ = write!(w, "0000000000000000: {:08X} {:08X} {:08X} {:04X} {:02X} {:5}", 2, 0, flags, ty, st, inode);
        if let Some(b) = bidx.and_then(|i| bound.get(i)).filter(|b| b.in_use) {
            let n = b.path_len.min(PATH_MAX);
            let _ = w.write_str(" ");
            if b.is_abstract {
                w.0.push(b'@');
                // Abstract names are length-delimited; drop the leading NUL.
                let body = if n > 0 && b.path[0] == 0 { &b.path[1..n] } else { &b.path[..n] };
                for &c in body { w.0.push(if c == 0 { b'@' } else { c }); }
            } else {
                let end = b.path[..n].iter().position(|&c| c == 0).unwrap_or(n);
                w.0.extend_from_slice(&b.path[..end]);
            }
        }
        w.0.push(b'\n');
    }
}
