//! Neighbours and counters of a network namespace: `/proc/net/arp`, `snmp`,
//! `snmp6`, `netstat`, `sockstat` and `sockstat6`, and the list behind
//! `RTM_GETNEIGH`.
//!
//! Every stack counts for itself (`smoltcp::iface::Stats`, plain numbers under
//! the stack's lock); a file adds up the stacks of the reader's namespace.
//! What the stacks of the initial namespace counted before they went is kept
//! in [`GONE`]. The columns of `snmp` are all of Linux's, since some tools
//! read them by place; one that nothing counts here is 0.

use super::*;
use super::nldiag::{Proto, Sockets};
use super::rtnetlink::Neigh;
use alloc::vec::Vec;
use core::fmt::Write;
use smoltcp::iface::{IpStat, Stats, TcpStat};
use smoltcp::wire::{HardwareAddress, IpAddress};

static GONE: Mutex<Stats> = Mutex::new(Stats::new());

/// The stack `s` leaves namespace `ns`: its counts stay there.
pub(crate) fn leave(ns: u16, s: &mut NetStack) {
    let st = s.interface.take_stats();
    if ns == 0 { GONE.lock().add(&st); }
}

fn sum(ns: u16) -> Stats {
    let mut t = if ns == 0 { *GONE.lock() } else { Stats::new() };
    for sid in 0..MAX_STACKS as Sid {
        if vif::rule_if(sid).map(|v| v.0) != Some(ns) { continue; }
        if let Some(s) = stack_for(sid).as_ref() { t.add(s.interface.stats()); }
    }
    t
}

/// The neighbours the stacks of `ns` know or ask for, and in the initial namespace those the
/// forwarding path knows. None without memory for the list.
pub(crate) fn neighbours(ns: u16) -> Option<Vec<Neigh>> {
    /// More than a stack's cache holds.
    const ROOM: usize = 64;
    let mut out: Vec<Neigh> = Vec::new();
    let now = stack_now();
    for sid in LO + 1..iface::SHARD_BASE as Sid {
        let Some((_, ifc)) = vif::rule_if(sid).filter(|v| v.0 == ns && v.1 != nfnl::Ifc::LO) else { continue };
        // A tun or dummy device has no neighbours; its stack makes them up.
        if vif::VIFS.lock()[sid as usize].as_ref().is_some_and(|v| matches!(v.kind, vifsel::VifKind::Tun | vifsel::VifKind::Dummy)) { continue; }
        out.try_reserve(ROOM).ok()?;
        if let Some(s) = stack_for(sid).as_ref() {
            for n in s.interface.neighbors(now).take(ROOM) {
                let mac = match n.hardware_addr { Some(HardwareAddress::Ethernet(m)) => Some(m.0), _ => None };
                let (v6, addr) = match n.addr {
                    IpAddress::Ipv4(a) => { let mut w = [0; 16]; w[..4].copy_from_slice(&a.0); (false, w) }
                    IpAddress::Ipv6(a) => (true, a.0),
                };
                out.push(Neigh { index: ifc.idx, v6, addr, mac, fresh: n.fresh });
            }
        }
    }
    if ns == 0 { fwd::neighbours(&mut out)?; }
    Some(out)
}

pub(crate) fn arp(w: &mut dyn Write, ns: u16) -> Option<()> {
    let _ = w.write_str("IP address       HW type     Flags       HW address            Mask     Device\n");
    for n in neighbours(ns)?.iter().filter(|n| !n.v6) {
        let Some(name) = name_of(ns, n.index) else { continue };
        let m = n.mac.unwrap_or([0; 6]);
        let ip = alloc::format!("{}.{}.{}.{}", n.addr[0], n.addr[1], n.addr[2], n.addr[3]);
        let _ = writeln!(w, "{:<16} 0x{:<10x}0x{:<10x}{:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}     *        {}",
                         ip, 1, if n.mac.is_some() { 2 } else { 0 }, m[0], m[1], m[2], m[3], m[4], m[5], name);
    }
    Some(())
}

/// The name of interface `index` of `ns`.
fn name_of(ns: u16, index: u32) -> Option<alloc::string::String> {
    let (_, i) = (0..iface::SHARD_BASE as Sid).filter_map(vif::rule_if).find(|v| v.0 == ns && v.1.idx == index)?;
    let n = i.name.iter().position(|&c| c == 0).unwrap_or(16);
    core::str::from_utf8(&i.name[..n]).ok().map(alloc::string::String::from)
}

/// A header line and its values.
fn table(w: &mut dyn Write, name: &str, cols: &[(&str, u64)]) {
    let _ = write!(w, "{}:", name);
    for c in cols { let _ = write!(w, " {}", c.0); }
    let _ = write!(w, "\n{}:", name);
    for c in cols { let _ = write!(w, " {}", c.1); }
    let _ = w.write_str("\n");
}

/// TCP connections (both families) that `st` picks by state and inode.
fn tcp_count(ns: u16, st: impl Fn(u8, u32) -> bool) -> Option<u64> {
    let of = procnet::SocketsOf(ns);
    let mut n = 0;
    for v6 in [false, true] { n += of.inet(Proto::Tcp, v6, false)?.iter().filter(|r| st(r.st, r.inode)).count() as u64; }
    Some(n)
}

pub(crate) fn snmp(w: &mut dyn Write, ns: u16) -> Option<()> {
    let established = tcp_count(ns, |st, _| matches!(st, 1 | 8))?;
    let s = sum(ns);
    let ip = |i| s.ip(false, i);
    let fwd_out = if ns == 0 { fwd::STAT[fwd::S_EMIT].load(Ordering::Relaxed) as u64 } else { 0 };
    let on = sched::ns::forwarding(ns, b"all");
    table(w, "Ip", &[("Forwarding", if on { 1 } else { 2 }), ("DefaultTTL", 64), ("InReceives", ip(IpStat::InReceives)),
        ("InHdrErrors", ip(IpStat::InHdrErrors)), ("InAddrErrors", ip(IpStat::InAddrErrors)), ("ForwDatagrams", fwd_out),
        ("InUnknownProtos", ip(IpStat::InUnknownProtos)), ("InDiscards", 0), ("InDelivers", ip(IpStat::InDelivers)),
        ("OutRequests", ip(IpStat::OutRequests)), ("OutDiscards", 0), ("OutNoRoutes", ip(IpStat::OutNoRoutes)), ("ReasmTimeout", 0),
        ("ReasmReqds", ip(IpStat::ReasmReqds)), ("ReasmOKs", ip(IpStat::ReasmOks)), ("ReasmFails", ip(IpStat::ReasmFails)),
        ("FragOKs", 0), ("FragFails", 0), ("FragCreates", 0)]);
    let mut icmp: Vec<(&str, u64)> = Vec::new();
    icmp.try_reserve_exact(32).ok()?;
    icmp.extend([("InMsgs", ip(IpStat::IcmpInMsgs)), ("InErrors", ip(IpStat::IcmpInErrors)), ("InCsumErrors", 0)]);
    icmp.extend(["InDestUnreachs", "InTimeExcds", "InParmProbs", "InSrcQuenchs", "InRedirects", "InEchos", "InEchoReps",
                 "InTimestamps", "InTimestampReps", "InAddrMasks", "InAddrMaskReps"].map(|n| (n, 0)));
    icmp.push(("OutMsgs", ip(IpStat::IcmpOutMsgs)));
    icmp.extend(["OutErrors", "OutRateLimitGlobal", "OutRateLimitHost", "OutDestUnreachs", "OutTimeExcds", "OutParmProbs",
                 "OutSrcQuenchs", "OutRedirects", "OutEchos", "OutEchoReps", "OutTimestamps", "OutTimestampReps", "OutAddrMasks",
                 "OutAddrMaskReps"].map(|n| (n, 0)));
    table(w, "Icmp", &icmp);
    let t = |i| s.tcp(i);
    // MaxConn is -1 on Linux: no limit that is known.
    let _ = write!(w, "Tcp: RtoAlgorithm RtoMin RtoMax MaxConn ActiveOpens PassiveOpens AttemptFails EstabResets CurrEstab InSegs OutSegs RetransSegs InErrs OutRsts InCsumErrors\n\
                       Tcp: 1 200 120000 -1 {} {} 0 0 {} {} {} {} {} {} 0\n",
                   t(TcpStat::ActiveOpens), t(TcpStat::PassiveOpens), established, t(TcpStat::InSegs),
                   t(TcpStat::OutSegs).saturating_sub(t(TcpStat::RetransSegs)), t(TcpStat::RetransSegs), t(TcpStat::InErrs), t(TcpStat::OutRsts));
    for (name, on) in [("Udp", true), ("UdpLite", false)] {
        let u = |i| if on { ip(i) } else { 0 };
        table(w, name, &[("InDatagrams", u(IpStat::UdpInDatagrams)), ("NoPorts", u(IpStat::UdpNoPorts)), ("InErrors", u(IpStat::UdpInErrors)),
            ("OutDatagrams", u(IpStat::UdpOutDatagrams)), ("RcvbufErrors", u(IpStat::UdpRcvbufErrors)), ("SndbufErrors", 0),
            ("InCsumErrors", 0), ("IgnoredMulti", 0), ("MemErrors", 0)]);
    }
    Some(())
}

pub(crate) fn snmp6(w: &mut dyn Write, ns: u16) {
    let s = sum(ns);
    use IpStat::*;
    for (n, i) in [("Ip6InReceives", InReceives), ("Ip6InHdrErrors", InHdrErrors), ("Ip6InAddrErrors", InAddrErrors), ("Ip6InUnknownProtos", InUnknownProtos),
                   ("Ip6InDelivers", InDelivers), ("Ip6OutRequests", OutRequests), ("Ip6OutNoRoutes", OutNoRoutes),
                   ("Ip6ReasmReqds", ReasmReqds), ("Ip6ReasmOKs", ReasmOks), ("Ip6ReasmFails", ReasmFails),
                   ("Icmp6InMsgs", IcmpInMsgs), ("Icmp6InErrors", IcmpInErrors), ("Icmp6OutMsgs", IcmpOutMsgs),
                   ("Udp6InDatagrams", UdpInDatagrams), ("Udp6NoPorts", UdpNoPorts), ("Udp6InErrors", UdpInErrors),
                   ("Udp6OutDatagrams", UdpOutDatagrams), ("Udp6RcvbufErrors", UdpRcvbufErrors)] {
        let _ = writeln!(w, "{:<32}\t{}", n, s.ip(true, i));
    }
}

/// Only what is counted: this file is read by name.
pub(crate) fn netstat(w: &mut dyn Write, ns: u16) {
    let s = sum(ns);
    let drops = s.tcp(TcpStat::ListenDrops);
    table(w, "TcpExt", &[("ListenOverflows", drops), ("ListenDrops", drops), ("TCPFastRetrans", s.tcp(TcpStat::FastRetrans)), ("TCPTimeouts", s.tcp(TcpStat::Timeouts))]);
}

pub(crate) fn sockstat(w: &mut dyn Write, ns: u16, v6: bool) -> Option<()> {
    let of = procnet::SocketsOf(ns);
    let (tcp, udp, raw) = (of.inet(Proto::Tcp, v6, false)?, of.inet(Proto::Udp, v6, false)?.len(), of.inet(Proto::Raw, v6, false)?.len());
    // As on Linux an orphan is one nobody holds, and a connection in TIME-WAIT is neither that nor in use.
    let tw = tcp.iter().filter(|r| r.st == 6).count();
    let orphan = tcp.iter().filter(|r| r.st != 6 && r.inode == 0).count();
    if v6 {
        let _ = write!(w, "TCP6: inuse {}\nUDP6: inuse {}\nUDPLITE6: inuse 0\nRAW6: inuse {}\nFRAG6: inuse 0 memory 0\n", tcp.len() - tw, udp, raw);
        return Some(());
    }
    let others = of.inet(Proto::Tcp, true, false)?.iter().filter(|r| r.inode != 0).count() + of.inet(Proto::Udp, true, false)?.len() + of.inet(Proto::Raw, true, false)?.len() + of.unix()?.len();
    let held = tcp.iter().filter(|r| r.inode != 0).count();
    let _ = write!(w, "sockets: used {}\nTCP: inuse {} orphan {} tw {} alloc {} mem 0\nUDP: inuse {} mem 0\nUDPLITE: inuse 0\nRAW: inuse {}\nFRAG: inuse 0 memory 0\n",
                   held + udp + raw + others, tcp.len() - tw, orphan, tw, tcp.len() - tw, udp, raw);
    Some(())
}
