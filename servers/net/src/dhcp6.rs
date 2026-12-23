//! DHCPv6 client of the NIC stacks (RFC 8415), the part of NetworkManager / systemd-networkd that
//! acts on a router advertisement's flags: the O flag starts a stateless Information-Request
//! (DNS servers and search list only), the M flag a stateful Solicit / Advertise / Request / Reply
//! exchange for an IA_NA address (/128, valid lifetime enforced; Renew to the server at T1, Rebind
//! to any server at T2, the lease is kept while it is valid and is solicited again only when it
//! ends or a server answers NoBinding). The stateless answer is refreshed after
//! OPTION_INFORMATION_REFRESH_TIME (default 86400 s, at least 600 s). Unanswered messages are repeated
//! with the RFC's growing intervals and never given up for good (`dhcp6time`), so a server that is
//! down for a while is found when it is back. The client DUID is one per host
//! (`client_duid`): set by userland through `/proc/sys/net/ipv6/dhcp6_duid` (`netctl duid` restores
//! `/var/lib/dhcp6/duid` at boot), else a DUID-LL of the first NIC by name, persisted by `netctl duid`. Servers and domains join the RDNSS/DNSSL ones in
//! `/etc/resolv.conf` (`ip6::dns_publish`). The client talks UDP 546 -> [ff02::1:2]:547 through a
//! smoltcp UDP socket of the stack. State is in `/proc/net/dhcp6`.

use alloc::vec::Vec;
use core::fmt::Write;
use smoltcp::iface::SocketHandle;
use smoltcp::socket::udp;
use smoltcp::wire::{IpAddress, IpCidr, IpEndpoint, Ipv6Address};
use spin::Mutex;
use drivers::netdev::{self, MAX_NETIF};
use crate::iface;
use crate::dhcp6time::{self, refresh_time};

const SEC: u64 = 1_000_000_000;
const MODE_NONE: u8 = 0;
const MODE_INFO: u8 = 1;
const MODE_FULL: u8 = 2;
// States.
const IDLE: u8 = 0;
const INFO_SENT: u8 = 1;
const SOLICIT: u8 = 2;
const REQUEST: u8 = 3;
const DONE: u8 = 4;
const RENEW: u8 = 5;
const REBIND: u8 = 6;
/// IA_NA addresses kept per NIC.
const ADDR_MAX: usize = 8;

#[derive(Clone)]
struct D6 {
    mode: u8,
    st: u8,
    xid: [u8; 3],
    tries: u8,
    /// Next (re)transmission, and when the first one of the exchange was.
    next: u64,
    began: u64,
    /// Server identifier option body picked from the Advertise.
    server: Vec<u8>,
    /// Address offered / bound and its valid-lifetime end (`ONE_SHOT` = infinite).
    offer: Vec<([u8; 16], u32, u32)>,
    bound: Vec<([u8; 16], u64)>,
    dns: Vec<[u8; 16]>,
    dom: Vec<Vec<u8>>,
    replies: u32,
    /// T1 / T2 of the bound lease and the refresh time of the stateless answer (absolute ns, MAX = never).
    t1_at: u64,
    t2_at: u64,
    refresh_at: u64,
    /// Messages sent, for /proc/net/dhcp6: solicits, renews, rebinds, information-requests.
    sent: [u32; 4],
}
impl D6 {
    const fn new() -> D6 {
        D6 { mode: MODE_NONE, st: IDLE, xid: [0; 3], tries: 0, next: 0, began: 0, server: Vec::new(), offer: Vec::new(), bound: Vec::new(),
             dns: Vec::new(), dom: Vec::new(), replies: 0,
             t1_at: u64::MAX, t2_at: u64::MAX, refresh_at: u64::MAX, sent: [0; 4] }
    }
    /// A server answered with a failure or without an address: start over, but not at once.
    fn refused(&mut self, now: u64) {
        self.st = IDLE;
        self.tries = 0;
        self.next = now + dhcp6time::REFUSED_WAIT;
    }
}
static ST: Mutex<Vec<D6>> = Mutex::new(Vec::new());
static SOCK: Mutex<[Option<SocketHandle>; MAX_NETIF]> = Mutex::new([None; MAX_NETIF]);

fn with<R>(id: usize, f: impl FnOnce(&mut D6) -> R) -> R {
    let mut t = ST.lock();
    while t.len() <= id { t.push(D6::new()); }
    f(&mut t[id])
}

/// Add the DHCPv6 client socket to a fresh NIC stack.
pub(crate) fn attach(id: u8, set: &mut smoltcp::iface::SocketSet<'static>) {
    let rx = udp::PacketBuffer::new(alloc::vec![udp::PacketMetadata::EMPTY; 4], alloc::vec![0u8; 4096]);
    let tx = udp::PacketBuffer::new(alloc::vec![udp::PacketMetadata::EMPTY; 2], alloc::vec![0u8; 1024]);
    // No slot to be had: the NIC runs without the DHCPv6 client rather than abort.
    if !set.try_reserve_slot() { return; }
    let mut s = udp::Socket::new(rx, tx);
    let _ = s.bind(546);
    SOCK.lock()[id as usize] = Some(set.add(s));
    with(id as usize, |d| *d = D6::new());
    let _ = client_duid();
}

/// The RA's M/O flag byte (`icmp[5]`): M selects the stateful exchange, O the stateless one. The
/// first RA that asks starts the exchange; a mode that is already running is left alone.
pub(crate) fn ra_flags(id: usize, flags: u8, now: u64) {
    let want = if flags & 0x80 != 0 { MODE_FULL } else if flags & 0x40 != 0 { MODE_INFO } else { MODE_NONE };
    with(id, |d| {
        if want == MODE_NONE || want <= d.mode { return; }
        d.mode = want;
        d.st = IDLE;
        d.tries = 0;
        d.next = now;
    });
}

/// Netif `id` was removed: its socket handle went with the stack.
pub(crate) fn detach(id: usize) { SOCK.lock()[id] = None; }

/// Forget everything of `id` (link down, accept_ra off): the address, the servers.
pub(crate) fn reset(id: usize, s: &mut crate::NetStack) {
    let (had_addr, had_dns) = with(id, |d| {
        let r = (d.bound.iter().map(|b| b.0).collect::<Vec<_>>(), !d.dns.is_empty() || !d.dom.is_empty());
        *d = D6::new();
        r
    });
    for a in &had_addr { remove_addr(s, *a); }
    if !had_addr.is_empty() { iface::notify(id as u8); }
    if had_dns { crate::ip6::dns_publish(); }
}

fn remove_addr(s: &mut crate::NetStack, a: [u8; 16]) {
    s.interface.update_ip_addrs(|v| {
        let keep: Vec<IpCidr> = v.iter().copied().filter(|c| c.address() != IpAddress::Ipv6(Ipv6Address(a))).collect();
        v.clear();
        for c in keep { let _ = v.push(c); }
    });
}

/// The DHCPv6 addresses of netif `id`.
pub(crate) fn addrs_of(id: u8) -> Vec<[u8; 16]> {
    ST.lock().get(id as usize).map(|d| d.bound.iter().map(|b| b.0).collect()).unwrap_or_default()
}

/// Every DHCPv6 name server, with its netif.
pub(crate) fn servers() -> Vec<(usize, [u8; 16])> {
    let mut v = Vec::new();
    for (i, d) in ST.lock().iter().enumerate() { for a in &d.dns { v.push((i, *a)); } }
    v
}
pub(crate) fn domains() -> Vec<Vec<u8>> {
    let mut v = Vec::new();
    for d in ST.lock().iter() { for x in &d.dom { v.push(x.clone()); } }
    v
}

fn opt(v: &mut Vec<u8>, code: u16, body: &[u8]) {
    v.extend_from_slice(&code.to_be_bytes());
    v.extend_from_slice(&(body.len() as u16).to_be_bytes());
    v.extend_from_slice(body);
}

/// Options of a DHCPv6 message body (after the 4-byte header) or of an IA option.
fn opts(mut b: &[u8]) -> Vec<(u16, &[u8])> {
    let mut v = Vec::new();
    while b.len() >= 4 {
        let c = u16::from_be_bytes([b[0], b[1]]);
        let l = u16::from_be_bytes([b[2], b[3]]) as usize;
        if 4 + l > b.len() { break; }
        v.push((c, &b[4..4 + l]));
        b = &b[4 + l..];
    }
    v
}

/// Domain search list option (RFC 1035 labels, no compression).
fn parse_domains(mut b: &[u8]) -> Vec<Vec<u8>> {
    let mut out = Vec::new();
    while !b.is_empty() {
        let mut name = Vec::new();
        loop {
            let Some(&l) = b.first() else { return out };
            let l = l as usize;
            if l == 0 { b = &b[1..]; break; }
            if l > 63 || 1 + l > b.len() { return out; }
            if !name.is_empty() { name.push(b'.'); }
            name.extend_from_slice(&b[1..1 + l]);
            b = &b[1 + l..];
        }
        if !name.is_empty() { out.push(name); }
    }
    out
}

/// The client DUID in force: the one userland set through `/proc/sys/net/ipv6/dhcp6_duid`
/// (`netctl duid` restores it from `/var/lib/dhcp6/duid` at boot), else a DUID-LL (type 3,
/// hardware type 1) of the first NIC by name that has a MAC, stored so userland can persist it.
pub(crate) fn client_duid() -> Vec<u8> {
    let (b, n) = sched::ns::dhcp6_duid();
    if n != 0 { return b[..n].to_vec(); }
    let mut best: Option<(alloc::string::String, [u8; 6])> = None;
    for nif in netdev::iter() {
        let Some(m) = nif.mac() else { continue };
        if m == [0; 6] { continue; }
        let nm = alloc::string::String::from(nif.name());
        if best.as_ref().map_or(true, |(n0, _)| nm < *n0) { best = Some((nm, m)); }
    }
    let Some((_, m)) = best else { return Vec::new() };
    let mut d = alloc::vec![0u8, 3, 0, 1];
    d.extend_from_slice(&m);
    sched::ns::dhcp6_duid_default(&d);
    let (b, n) = sched::ns::dhcp6_duid();
    b[..n].to_vec()
}

fn build(msg: u8, d: &D6, duid: &[u8], iaid: u32, now: u64) -> Vec<u8> {
    let mut p = alloc::vec![msg, d.xid[0], d.xid[1], d.xid[2]];
    opt(&mut p, 1, duid);
    if !d.server.is_empty() && dhcp6time::names_server(msg) { opt(&mut p, 2, &d.server); }
    if msg != 11 {
        let mut ia = Vec::new();
        ia.extend_from_slice(&iaid.to_be_bytes());
        ia.extend_from_slice(&[0u8; 8]);
        if matches!(msg, 3 | 5 | 6) {
            for &(a, pref, valid) in &d.offer {
                let mut ad = a.to_vec();
                ad.extend_from_slice(&pref.to_be_bytes());
                ad.extend_from_slice(&valid.to_be_bytes());
                opt(&mut ia, 5, &ad);
            }
        }
        opt(&mut p, 3, &ia);
    }
    opt(&mut p, 6, &[0, 23, 0, 24]);
    opt(&mut p, 8, &dhcp6time::elapsed(d.began, now).to_be_bytes());
    // Rapid Commit (RFC 8415 option 14): ask for a two-message exchange.
    if msg == 1 { opt(&mut p, 14, &[]); }
    p
}

fn fresh_xid(id: usize, now: u64) -> [u8; 3] {
    let mut x = now ^ ((id as u64 + 1) << 40) ^ 0x9e37_79b9_7f4a_7c15;
    x ^= x >> 29; x = x.wrapping_mul(0xbf58_476d_1ce4_e5b9); x ^= x >> 32;
    [x as u8, (x >> 8) as u8, (x >> 16) as u8]
}

fn valid_addr(a: &[u8; 16]) -> bool { a[0] != 0xff && *a != [0; 16] && !(a[0] == 0xfe && a[1] & 0xc0 == 0x80) }

/// One step of netif `nif`'s client (its stack lock held): replies, state changes, sends, lease end.
/// Returns the ns until the next timed event.
pub(crate) fn pass(nif: netdev::Netif, s: &mut crate::NetStack, now: u64) -> Option<u64> {
    let id = nif.id as usize;
    let h = SOCK.lock()[id]?;
    nif.mac()?;
    let duid = client_duid();
    if duid.is_empty() { return None; }
    let mut dgrams: Vec<Vec<u8>> = Vec::new();
    {
        let sock = s.socket_set.get_mut::<udp::Socket>(h);
        let mut b = [0u8; 1500];
        while sock.can_recv() { match sock.recv_slice(&mut b) { Ok((n, _)) => dgrams.push(b[..n].to_vec()), Err(_) => break } }
    }
    let iaid = nif.id as u32 + 2;
    let mut dns_changed = false;
    let mut install: Vec<([u8; 16], u64)> = Vec::new();
    let mut drop_addrs: Vec<[u8; 16]> = Vec::new();
    for g in &dgrams {
        if g.len() < 4 { continue; }
        let (ty, xid) = (g[0], [g[1], g[2], g[3]]);
        let o = opts(&g[4..]);
        with(id, |d| {
            if d.xid != xid || d.st == IDLE || d.st == DONE { return; }
            // Our own client identifier must be echoed (RFC 8415 16.x).
            if let Some((_, c)) = o.iter().find(|x| x.0 == 1) { if **c != duid[..] { return; } }
            let status_bad = o.iter().any(|x| x.0 == 13 && x.1.len() >= 2 && (x.1[0] != 0 || x.1[1] != 0));
            // Every usable IA Address of every IA_NA (valid lifetime 0 = the server withdraws it).
            let mut ia_addrs: Vec<([u8; 16], u32, u32)> = Vec::new();
            for x in o.iter().filter(|x| x.0 == 3 && x.1.len() >= 12) {
                for y in opts(&x.1[12..]).into_iter().filter(|y| y.0 == 5 && y.1.len() >= 24) {
                    let a: [u8; 16] = y.1[..16].try_into().unwrap();
                    let e = (a, u32::from_be_bytes(y.1[16..20].try_into().unwrap()), u32::from_be_bytes(y.1[20..24].try_into().unwrap()));
                    if valid_addr(&e.0) && e.2 != 0 && !ia_addrs.iter().any(|z| z.0 == e.0) && ia_addrs.len() < ADDR_MAX { ia_addrs.push(e); }
                }
            }
            let rapid = o.iter().any(|x| x.0 == 14);
            match (d.st, ty) {
                // A Reply to a Solicit counts only with Rapid Commit (RFC 8415 18.2.1); otherwise it is stray.
                (SOLICIT, 7) if !rapid => {}
                (SOLICIT, 2) if !status_bad => {
                    let Some((_, sid)) = o.iter().find(|x| x.0 == 2) else { return };
                    if ia_addrs.is_empty() { return; }
                    d.server = sid.to_vec();
                    d.offer = ia_addrs.clone();
                    d.st = REQUEST;
                    d.tries = 0;
                    d.xid = fresh_xid(id, now ^ 1);
                    d.next = now;
                }
                (RENEW, 7) | (REBIND, 7) if status_bad || ia_addrs.is_empty() => {
                    // NoBinding & co: the server forgot the lease, start over; the address stays until it expires.
                    d.replies += 1;
                    d.st = IDLE;
                    d.tries = 0;
                    d.next = now;
                }
                (INFO_SENT, 7) | (REQUEST, 7) | (SOLICIT, 7) | (RENEW, 7) | (REBIND, 7) => {
                    d.replies += 1;
                    if status_bad { d.refused(now); return; }
                    if let Some((_, sid)) = o.iter().find(|x| x.0 == 2) { d.server = sid.to_vec(); }
                    for x in &o {
                        if x.0 == 23 { d.dns = x.1.chunks_exact(16).map(|c| c.try_into().unwrap()).collect(); dns_changed = true; }
                        if x.0 == 24 { d.dom = parse_domains(x.1); dns_changed = true; }
                    }
                    if d.mode == MODE_FULL {
                        if ia_addrs.is_empty() { d.refused(now); return; }
                        // Each address keeps its own valid-lifetime end; the earliest preferred
                        // lifetime drives T1/T2.
                        let key = |e: &([u8; 16], u32, u32)| if e.1 != 0 && e.1 != u32::MAX { e.1 as u64 } else { e.2 as u64 };
                        let a = *ia_addrs.iter().min_by_key(|e| key(e)).unwrap();
                        let all_inf = ia_addrs.iter().all(|e| e.2 == u32::MAX);
                        let end_of = |e: &([u8; 16], u32, u32)| if e.2 == u32::MAX { u64::MAX } else { now.saturating_add(e.2 as u64 * SEC) };
                        for old in &d.bound { if !ia_addrs.iter().any(|e| e.0 == old.0) { drop_addrs.push(old.0); } }
                        d.bound = ia_addrs.iter().map(|e| (e.0, end_of(e))).collect();
                        d.offer = ia_addrs.clone();
                        // T1/T2 from the IA_NA header; 0 = the client picks 0.5 / 0.8 of the preferred
                        // lifetime (valid when that is 0), infinity = never renew.
                        let ia_t = o.iter().find(|x| x.0 == 3 && x.1.len() >= 12)
                            .map(|x| (u32::from_be_bytes(x.1[4..8].try_into().unwrap()), u32::from_be_bytes(x.1[8..12].try_into().unwrap())))
                            .unwrap_or((0, 0));
                        let base = if a.1 != 0 && a.1 != u32::MAX { a.1 as u64 } else { a.2 as u64 };
                        let (mut t1, mut t2) = (ia_t.0 as u64, ia_t.1 as u64);
                        if t1 == 0 { t1 = base / 2; }
                        if t2 == 0 { t2 = base * 4 / 5; }
                        if t2 < t1 { t2 = t1; }
                        let at = |t: u64, inf: bool| if inf || all_inf { u64::MAX } else { now.saturating_add(t * SEC) };
                        d.t1_at = at(t1, ia_t.0 == u32::MAX);
                        d.t2_at = at(t2, ia_t.1 == u32::MAX);
                        install = d.bound.clone();
                    }
                    if d.mode == MODE_INFO {
                        d.refresh_at = refresh_time(o.iter().find(|x| x.0 == 32 && x.1.len() == 4)
                            .map(|x| u32::from_be_bytes(x.1[..4].try_into().unwrap())), now);
                    }
                    d.st = DONE;
                    crate::iface::serial(&[b"[NET] dhcp6: reply on ", nif.name().as_bytes(), b"\r\n"]);
                }
                _ => {}
            }
        });
    }
    for a in &drop_addrs { remove_addr(s, *a); }
    for &(a, _) in &install {
        s.interface.update_ip_addrs(|v| {
            if !v.iter().any(|c| c.address() == IpAddress::Ipv6(Ipv6Address(a))) {
                let _ = v.push(IpCidr::new(IpAddress::Ipv6(Ipv6Address(a)), 128));
            }
        });
    }
    if !install.is_empty() || !drop_addrs.is_empty() { iface::notify(nif.id); }
    // Lease end, per address; when the last one ends, solicit again.
    let expired = with(id, |d| {
        let gone: Vec<[u8; 16]> = d.bound.iter().filter(|b| b.1 <= now).map(|b| b.0).collect();
        if !gone.is_empty() {
            d.bound.retain(|b| b.1 > now);
            if d.bound.is_empty() { d.st = IDLE; d.tries = 0; d.next = now; }
        }
        gone
    });
    for a in &expired { remove_addr(s, *a); }
    if !expired.is_empty() { iface::notify(nif.id); }
    if dns_changed { crate::ip6::dns_publish(); }

    // Timers: T1 -> Renew, T2 -> Rebind, refresh time -> a new Information-Request.
    with(id, |d| {
        if d.mode == MODE_FULL && !d.bound.is_empty() {
            if matches!(d.st, DONE | RENEW) && now >= d.t2_at {
                d.st = REBIND; d.xid = fresh_xid(id, now ^ 3); d.tries = 0; d.next = now;
            } else if d.st == DONE && now >= d.t1_at {
                d.st = RENEW; d.xid = fresh_xid(id, now ^ 2); d.tries = 0; d.next = now;
            }
        } else if d.mode == MODE_INFO && d.st == DONE && now >= d.refresh_at {
            d.st = IDLE; d.tries = 0; d.next = now; d.refresh_at = u64::MAX;
        }
    });

    // Transmission.
    let go = with(id, |d| {
        if d.mode == MODE_NONE || d.st == DONE || now < d.next { return None; }
        // The server that advertised does not answer the Request: look for a server again.
        if d.st == REQUEST && dhcp6time::exhausted(dhcp6time::REQUEST, d.tries) { d.st = IDLE; }
        if d.st == IDLE {
            d.xid = fresh_xid(id, now);
            d.st = if d.mode == MODE_FULL { SOLICIT } else { INFO_SENT };
            d.tries = 0;
        }
        let msg = match d.st {
            SOLICIT => dhcp6time::SOLICIT, REQUEST => dhcp6time::REQUEST, RENEW => dhcp6time::RENEW,
            REBIND => dhcp6time::REBIND, _ => dhcp6time::INFO_REQUEST,
        };
        d.sent[match msg { 1 | 3 => 0, 5 => 1, 6 => 2, _ => 3 }] += (msg != 3) as u32;
        if d.tries == 0 { d.began = now; }
        let p = build(msg, d, &duid, iaid, now);
        d.tries = d.tries.saturating_add(1);
        d.next = now + dhcp6time::spread(dhcp6time::rexmit_after(msg, d.tries), fresh_xid(id, now ^ 4)[0], msg, d.tries);
        Some(p)
    });
    if let Some(p) = go {
        let dst = IpEndpoint::new(IpAddress::Ipv6(Ipv6Address([0xff, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1, 0, 2])), 547);
        let sock = s.socket_set.get_mut::<udp::Socket>(h);
        if sock.send_slice(&p, dst).is_err() { with(id, |d| { d.tries -= 1; d.next = now + 100_000_000; }); }
    }
    with(id, |d| {
        if d.mode == MODE_NONE { return None; }
        let mut next = if d.st == DONE { u64::MAX } else { d.next };
        for b in &d.bound { next = next.min(b.1); }
        if d.st == DONE { next = next.min(d.t1_at).min(d.t2_at).min(d.refresh_at); }
        if d.st == RENEW { next = next.min(d.t2_at); }
        if next == u64::MAX { None } else { Some(next.saturating_sub(now).max(1_000_000)) }
    })
}

/// `/proc/net/dhcp6`: `ifname mode state xid tries replies address dns...`.
pub(crate) fn proc_dhcp6(out: &mut impl Write) {
    let t = ST.lock();
    for nif in netdev::iter() {
        let Some(d) = t.get(nif.id as usize) else { continue };
        let mode = ["none", "info", "stateful"][d.mode as usize];
        let st = ["idle", "info-sent", "solicit", "request", "done", "renew", "rebind"][d.st as usize];
        let _ = write!(out, "{} {} {} {:02x}{:02x}{:02x} {} {} ", nif.name(), mode, st, d.xid[0], d.xid[1], d.xid[2], d.tries, d.replies);
        match d.bound.first() { Some((a, _)) => { for b in a { let _ = write!(out, "{:02x}", b); } } None => { let _ = write!(out, "-"); } }
        for a in &d.dns { let _ = write!(out, " "); for b in a { let _ = write!(out, "{:02x}", b); } }
        let _ = writeln!(out);
        // Detail line (the leading '#' keeps it out of the per-interface parse): lease timers in
        // seconds from now (-1 = none), message counters, the client DUID.
        let secs = |at: u64| if at == u64::MAX { -1i64 } else { (at.saturating_sub(sched::monotonic_ns()) / SEC) as i64 };
        let _ = write!(out, "# {} t1={} t2={} refresh={} solicits={} renews={} rebinds={} inforeqs={} addrs=", nif.name(),
            secs(d.t1_at), secs(d.t2_at), secs(d.refresh_at), d.sent[0], d.sent[1], d.sent[2], d.sent[3]);
        if d.bound.is_empty() { let _ = write!(out, "-"); }
        for (i, (a, _)) in d.bound.iter().enumerate() {
            if i > 0 { let _ = write!(out, ","); }
            for b in a { let _ = write!(out, "{:02x}", b); }
        }
        let _ = write!(out, " duid=");
        for b in client_duid() { let _ = write!(out, "{:02x}", b); }
        let _ = writeln!(out);
    }
}
