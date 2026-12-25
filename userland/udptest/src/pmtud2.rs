//! Path-MTU discovery gaps: ENOTCONN, per-namespace cache, fragmenting at the learned path, TCP segment clamp, IPv6
//! (lanes pmtud2, udppmtu, udp6frag).

use crate::base::{IP_MTU, IP_MTU_DISCOVER};
use crate::sys::*;
use libc::{AF_INET, AF_INET6, IPPROTO_IPV6, MSG_DONTWAIT, SOCK_DGRAM, SOCK_RAW, SOCK_STREAM};

const IPV6_MTU_DISCOVER: c_int = 23;
const IPV6_MTU: c_int = 24;
const CLONE_NEWNET: c_int = 0x40000000;
const IPV6_DONTFRAG: c_int = 62;

/// Send an ICMP frag-needed (mtu) about a UDP/TCP datagram from loopback to `dst` (network order), as the stack sees
/// it on 127.0.0.1. proto 17 or 6.
fn pmtu_inject4(dst: u32, proto: u8, mtu: u16) -> i32 {
    let raw = socket(AF_INET, SOCK_RAW, libc::IPPROTO_ICMP);
    if raw < 0 { return -1; }
    let mut m = [0u8; 8 + 20 + 8];
    m[0] = 3; m[1] = 4; m[6] = (mtu >> 8) as u8; m[7] = (mtu & 255) as u8;
    {
        let ip = &mut m[8..];
        ip[0] = 0x45; ip[3] = (1500 & 255) as u8; ip[2] = (1500 >> 8) as u8; ip[6] = 0x40; ip[8] = 64; ip[9] = proto;
        ip[12..16].copy_from_slice(&pton("127.0.0.1").to_ne_bytes());
        ip[16..20].copy_from_slice(&dst.to_ne_bytes());
        let c = csum(&ip[..20]); ip[10] = (c >> 8) as u8; ip[11] = (c & 255) as u8;
        ip[20] = 0x30; ip[21] = 0x39; ip[22] = 0x30; ip[23] = 0x3a; // ports, unmatched
    }
    let c = csum(&m); m[2] = (c >> 8) as u8; m[3] = (c & 255) as u8;
    let mut to: sockaddr_in = zeroed();
    to.sin_family = AF_INET as _; to.sin_addr.s_addr = 0x7f000001u32.to_be();
    let r = if send_to(raw, &m, &to) == m.len() as isize { 0 } else { -1 };
    msleep(200); // the stack sends on its next poll; closing first drops the queued packet
    close(raw);
    r
}

pub fn udp_pmtud_notconn() {
    let n = "udp_pmtud_notconn";
    if skipped(n) { return; }
    let s = socket(AF_INET, SOCK_DGRAM, 0);
    set_errno(0);
    let (r, _) = geti_from(s, libc::IPPROTO_IP, IP_MTU, 0);
    let e = errno();
    close(s);
    if r == 0 || e != libc::ENOTCONN { fail!(n, "IP_MTU on an unconnected socket: r={} errno={}, want ENOTCONN", r, strerror(e)); }
    else { pass(n); }
}

/// What one namespace learns, another does not see.
pub fn udp_pmtud_netns() {
    let n = "udp_pmtud_netns";
    if skipped(n) { return; }
    let dst = pton("127.0.0.1");
    let (Some(up), Some(dn)) = (pipe(), pipe()) else { fail!(n, "pipe"); return; };
    let c = unsafe { libc::fork() };
    if c == 0 {
        let out: i32;
        let mut go = [0u8; 1];
        if unsafe { libc::unshare(CLONE_NEWNET) } == 0 {
            // a new namespace's lo starts down, as on Linux
            let u = socket(AF_INET, SOCK_DGRAM, 0);
            let mut ifr = Ifr::new("lo");
            ifr.set_flags((libc::IFF_UP | libc::IFF_RUNNING) as i16);
            ifr.ioctl(u, libc::SIOCSIFFLAGS as u64); close(u);
            write_fd(up[1], &go); // namespace exists
            read_fd(dn[0], &mut go); // parent has learned its path
            let s = socket(AF_INET, SOCK_DGRAM, 0);
            let a = sin4("127.0.0.1", 9);
            if connect_in(s, &a) == 0 {
                let (r, v) = geti_from(s, libc::IPPROTO_IP, IP_MTU, 0);
                out = if r == 0 { v } else { -errno() };
            } else { out = -errno(); }
        } else { write_fd(up[1], &[0u8]); out = -1000 - errno(); }
        write_fd(up[1], &out.to_ne_bytes());
        unsafe { libc::_exit(0) };
    }
    let mut g = [0u8; 1];
    read_fd(up[0], &mut g);
    // the parent namespace learns 1000 towards 127.0.0.1 while the child's namespace exists (a global cache would
    // hand it to the child)
    pmtu_inject4(dst, 17, 1000);
    let s = socket(AF_INET, SOCK_DGRAM, 0);
    connect_in(s, &sin4("127.0.0.1", 9));
    let (_, v) = geti_from(s, libc::IPPROTO_IP, IP_MTU, 0);
    close(s);
    write_fd(dn[1], &g);
    let mut cb = [0u8; 4];
    read_fd(up[0], &mut cb);
    let child = i32::from_ne_bytes(cb);
    waitpid(c);
    for fd in [up[0], up[1], dn[0], dn[1]] { close(fd); }
    if v != 1000 { fail!(n, "parent namespace IP_MTU {}, want 1000 (child {})", v, child); }
    else if child != 65536 { fail!(n, "child namespace IP_MTU {}, want 65536 (cache leaked across namespaces)", child); }
    else { pass(n); }
}

/// TCP segments shrink to the learned path: TCP_INFO reports it and a bulk transfer still completes.
pub fn tcp_pmtud_clamp() {
    let n = "tcp_pmtud_clamp";
    if skipped(n) { return; }
    let mut why = String::new();
    let l = socket(AF_INET, SOCK_STREAM, 0);
    let mut la = sin4("127.0.0.1", 0);
    bind_in(l, &la); listen(l, 1);
    la = sockname(l);
    let c = socket(AF_INET, SOCK_STREAM, 0);
    if connect_in(c, &la) != 0 { why = format!("connect: {}", strerror(errno())); }
    let a = if !why.is_empty() { -1 } else { accept(l) };
    let tcp_info = |fd: c_int| -> [u8; 104] {
        let mut info = [0u8; 104];
        let mut il = info.len() as socklen_t;
        unsafe { libc::getsockopt(fd, libc::IPPROTO_TCP, 11, info.as_mut_ptr().cast(), &mut il) };
        info
    };
    let u32at = |b: &[u8; 104], o: usize| u32::from_ne_bytes([b[o], b[o + 1], b[o + 2], b[o + 3]]);
    if why.is_empty() {
        let mss0 = u32at(&tcp_info(c), 16);
        pmtu_inject4(la.sin_addr.s_addr, 6, 900);
        let i1 = tcp_info(c);
        let (mss1, pm1) = (u32at(&i1, 16), u32at(&i1, 60));
        if pm1 != 900 { why = format!("TCP_INFO pmtu {}, want 900", pm1); }
        else if mss1 > 848 || mss1 >= mss0 { why = format!("snd_mss {} (was {}), want <= 848", mss1, mss0); }
    }
    if why.is_empty() {
        let d = vec![5u8; 30000];
        let mut g = vec![0u8; 30000];
        let (mut sent, mut got, mut spins) = (0usize, 0usize, 0);
        while got < d.len() {
            if sent < d.len() { let k = send(c, &d[sent..], MSG_DONTWAIT); if k > 0 { sent += k as usize; } }
            let k = recv(a, &mut g[got..], MSG_DONTWAIT);
            if k > 0 { got += k as usize; } else { msleep(5); }
            spins += 1;
            if spins > 4000 { why = format!("transfer stalled at {}", got); break; }
        }
    }
    if a >= 0 { close(a); }
    close(c); close(l);
    if !why.is_empty() { fail!(n, "{}", why); } else { pass(n); }
}

pub fn csum6(s: &[u8; 16], d: &[u8; 16], p: &[u8]) -> u16 {
    let mut sum: u32 = 0;
    for i in (0..16).step_by(2) { sum += (s[i] as u32) << 8 | s[i + 1] as u32; }
    for i in (0..16).step_by(2) { sum += (d[i] as u32) << 8 | d[i + 1] as u32; }
    sum += p.len() as u32; sum += 58;
    let mut i = 0;
    while i + 1 < p.len() { sum += (p[i] as u32) << 8 | p[i + 1] as u32; i += 2; }
    if p.len() & 1 != 0 { sum += (p[p.len() - 1] as u32) << 8; }
    while sum >> 16 != 0 { sum = (sum & 0xffff) + (sum >> 16); }
    !sum as u16
}

const LO6: [u8; 16] = [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1];

/// An ICMPv6 packet-too-big (mtu 1300) quoting a UDP datagram from `la` to `ra`, for a raw ICMPv6 socket on ::1.
fn ptb_message(la: &libc::sockaddr_in6, ra: &libc::sockaddr_in6) -> [u8; 56] {
    let mut m = [0u8; 8 + 40 + 8];
    m[0] = 2; // packet too big
    m[4..8].copy_from_slice(&1300u32.to_be_bytes());
    let ip = &mut m[8..];
    ip[0] = 0x60; ip[4] = (1300 >> 8) as u8; ip[5] = (1300 & 255) as u8; ip[6] = 17; ip[7] = 64;
    ip[8..24].copy_from_slice(&LO6); ip[24..40].copy_from_slice(&ra.sin6_addr.s6_addr);
    ip[40..42].copy_from_slice(&la.sin6_port.to_ne_bytes()); ip[42..44].copy_from_slice(&ra.sin6_port.to_ne_bytes());
    let c = csum6(&LO6, &LO6, &m); m[2] = (c >> 8) as u8; m[3] = (c & 255) as u8;
    m
}

pub fn udp6_pmtud() {
    let n = "udp6_pmtud";
    if skipped(n) { return; }
    let mut why = String::new();
    let d = [3u8; 4000];
    let r = socket(AF_INET6, SOCK_DGRAM, 0);
    let s = socket(AF_INET6, SOCK_DGRAM, 0);
    if r < 0 || s < 0 { fail!(n, "AF_INET6 socket: {}", strerror(errno())); return; }
    let mut ra = sin6("::1", 0);
    if bind6(r, &ra) != 0 { fail!(n, "bind ::1: {}", strerror(errno())); return; }
    ra = sockname6(r);
    set_errno(0);
    let (rc, _) = geti_from(s, IPPROTO_IPV6, IPV6_MTU, -1);
    if rc == 0 || errno() != libc::ENOTCONN { why = format!("IPV6_MTU unconnected: errno {}, want ENOTCONN", strerror(errno())); }
    let (rc, v) = geti_from(s, IPPROTO_IPV6, IPV6_MTU_DISCOVER, -1);
    if why.is_empty() && (rc != 0 || v != 1) { why = format!("default IPV6_MTU_DISCOVER {} ({}), want 1", v, strerror(errno())); }
    set_errno(0);
    if why.is_empty() && (seti(s, IPPROTO_IPV6, IPV6_MTU_DISCOVER, 9) == 0 || errno() != libc::EINVAL) { why = "IPV6_MTU_DISCOVER=9 not EINVAL".into(); }
    if why.is_empty() && seti(s, IPPROTO_IPV6, IPV6_MTU_DISCOVER, 2) != 0 { why = format!("set IPV6_MTU_DISCOVER=DO: {}", strerror(errno())); }
    if why.is_empty() && connect6(s, &ra) != 0 { why = format!("connect: {}", strerror(errno())); }
    let (rc, v) = geti_from(s, IPPROTO_IPV6, IPV6_MTU, 0);
    if why.is_empty() && (rc != 0 || v != 65536) { why = format!("IPV6_MTU before PTB: {} ({}), want 65536", v, strerror(errno())); }
    if why.is_empty() && send(s, &d[..3000], 0) != 3000 { why = format!("3000-byte DO send: {}", strerror(errno())); }
    let la = sockname6(s);
    if why.is_empty() {
        let raw = socket(AF_INET6, SOCK_RAW, libc::IPPROTO_ICMPV6);
        if raw < 0 { why = format!("raw icmpv6 socket: {}", strerror(errno())); }
        else {
            let m = ptb_message(&la, &ra);
            let to = sin6("::1", 0);
            seti(raw, IPPROTO_IPV6, libc::IPV6_CHECKSUM, 2);
            if sendto6(raw, &m, &to) != m.len() as isize { why = format!("inject packet-too-big: {}", strerror(errno())); }
            msleep(200); // send before close: a closed socket drops its queued packet
            close(raw);
        }
    }
    if why.is_empty() {
        set_errno(0);
        let big = send(s, &d[..1400], 0); let be = errno();
        let small = send(s, &d[..1000], 0);
        let (rc, v) = geti_from(s, IPPROTO_IPV6, IPV6_MTU, 0);
        if big != -1 || be != libc::EMSGSIZE { why = format!("1400-byte send over a 1300 path: {} {}, want EMSGSIZE", big, strerror(be)); }
        else if small != 1000 { why = format!("1000-byte send: {} {}", small, strerror(errno())); }
        else if rc != 0 || v != 1300 { why = format!("IPV6_MTU after PTB {}, want 1300", v); }
    }
    close(r); close(s);
    if !why.is_empty() { fail!(n, "{}", why); } else { pass(n); }
}

/// The cached v6 path MTU expires after net.ipv6.route.mtu_expires (default 600 s, so the test shortens it to 2 s and
/// restores it).
fn sysctl_write(path: &str, val: &str) -> i32 {
    let f = open(path, libc::O_WRONLY);
    if f < 0 { return -1; }
    let r = if write_fd(f, val.as_bytes()) == val.len() as isize { 0 } else { -1 };
    close(f);
    r
}
pub fn udp6_pmtud_expiry() {
    let n = "udp6_pmtud_expiry";
    if skipped(n) { return; }
    let mut why = String::new();
    let d = [3u8; 2000];
    let f = open("/proc/sys/net/ipv6/route/mtu_expires", libc::O_RDONLY);
    let mut cur = [0u8; 32];
    let k = if f >= 0 { read_fd(f, &mut cur[..31]) } else { -1 };
    if f >= 0 { close(f); }
    if k <= 0 || &cur[..4] != b"600\n" {
        fail!(n, "mtu_expires default {}, want 600", String::from_utf8_lossy(&cur[..if k > 0 { k as usize } else { 0 }]));
        return;
    }
    if sysctl_write("/proc/sys/net/ipv6/route/mtu_expires", "2") != 0 || sysctl_write("/proc/sys/net/ipv4/route/mtu_expires", "2") != 0 {
        fail!(n, "cannot shorten mtu_expires: {}", strerror(errno()));
        return;
    }
    let r = socket(AF_INET6, SOCK_DGRAM, 0);
    let s = socket(AF_INET6, SOCK_DGRAM, 0);
    let mut ra = sin6("::1", 0);
    'restore: {
        if r < 0 || s < 0 || bind6(r, &ra) != 0 { fail!(n, "socket/bind: {}", strerror(errno())); break 'restore; }
        ra = sockname6(r);
        'out: {
            if connect6(s, &ra) != 0 { why = format!("connect: {}", strerror(errno())); break 'out; }
            let la = sockname6(s);
            let raw = socket(AF_INET6, SOCK_RAW, libc::IPPROTO_ICMPV6);
            if raw < 0 { why = format!("raw icmpv6 socket: {}", strerror(errno())); break 'out; }
            let m = ptb_message(&la, &ra);
            let to = sin6("::1", 0);
            seti(raw, IPPROTO_IPV6, libc::IPV6_CHECKSUM, 2);
            if sendto6(raw, &m, &to) != m.len() as isize { why = format!("inject packet-too-big: {}", strerror(errno())); }
            msleep(200);
            close(raw);
            let (rc, v) = geti_from(s, IPPROTO_IPV6, IPV6_MTU, 0);
            if why.is_empty() && (rc != 0 || v != 1300) { why = format!("IPV6_MTU after PTB {}, want 1300", v); }
            if why.is_empty() {
                msleep(3000); // past the shortened 2 s lifetime
                let (rc, v) = geti_from(s, IPPROTO_IPV6, IPV6_MTU, 0);
                if rc != 0 || v != 65536 { why = format!("IPV6_MTU after expiry {}, want 65536", v); }
                else if send(s, &d[..1400], 0) != 1400 { why = format!("1400-byte send after expiry: {}", strerror(errno())); }
            }
        }
        close(r); close(s);
        if !why.is_empty() { fail!(n, "{}", why); } else { pass(n); }
    }
    sysctl_write("/proc/sys/net/ipv6/route/mtu_expires", "600");
    sysctl_write("/proc/sys/net/ipv4/route/mtu_expires", "600");
}

// A WANT-mode (default) datagram larger than the cached path MTU leaves the host as IP fragments cut to that MTU (DF
// clear, MF on all but the last, one ident, offsets contiguous), read off an IFF_TUN wire in a private namespace; DO
// refuses it with EMSGSIZE and puts nothing on the wire; IP_MTU reports the cached value.
const IFF_TUN: i16 = 1;
const IFF_NO_PI: i16 = 0x1000;
const TUNSETIFF: u64 = 0x400454ca;

fn pmtud_want_child(tun: c_int) -> String {
    let pmtu: u16 = 1000;
    let (me, peer) = (pton("10.77.0.1"), pton("10.77.0.2"));
    let s = socket(AF_INET, SOCK_DGRAM, 0);
    let pa = sin4("10.77.0.2", 9000);
    let mut d = [0u8; 4000];
    let mut pk = [0u8; 2048];
    for i in 0..4000 { d[i] = i as u8; }
    let why = (|| -> String {
        if connect_in(s, &pa) != 0 { return format!("connect: {}", strerror(errno())); }
        let la = sockname(s);
        // ICMP frag-needed from the peer, quoting our UDP datagram, written onto the wire
        let mut m = [0u8; 20 + 8 + 20 + 8];
        m[0] = 0x45; m[2] = 0; m[3] = m.len() as u8; m[8] = 64; m[9] = 1;
        m[12..16].copy_from_slice(&peer.to_ne_bytes()); m[16..20].copy_from_slice(&me.to_ne_bytes());
        let c = csum(&m[..20]); m[10] = (c >> 8) as u8; m[11] = (c & 255) as u8;
        {
            let ic = &mut m[20..];
            ic[0] = 3; ic[1] = 4; ic[6] = (pmtu >> 8) as u8; ic[7] = (pmtu & 255) as u8;
            let q = &mut ic[8..];
            q[0] = 0x45; q[2] = ((20 + 8 + 3000) >> 8) as u8; q[3] = ((20 + 8 + 3000) & 255) as u8;
            q[6] = 0x40; q[8] = 63; q[9] = 17; q[12..16].copy_from_slice(&me.to_ne_bytes()); q[16..20].copy_from_slice(&peer.to_ne_bytes());
            let c = csum(&q[..20]); q[10] = (c >> 8) as u8; q[11] = (c & 255) as u8;
            q[20..22].copy_from_slice(&la.sin_port.to_ne_bytes()); q[22..24].copy_from_slice(&pa.sin_port.to_ne_bytes());
            let c = csum(&ic[..8 + 28]); ic[2] = (c >> 8) as u8; ic[3] = (c & 255) as u8;
        }
        if write_fd(tun, &m) != m.len() as isize { return format!("inject: {}", strerror(errno())); }
        // the stack consumes the injected packet on its next poll; a loaded host can delay that, so wait for the
        // cache to update rather than a fixed nap
        for _ in 0..200 {
            msleep(50);
            let (r, v) = geti_from(s, libc::IPPROTO_IP, IP_MTU, 0);
            if r == 0 && v == pmtu as i32 { break; }
        }
        let (r, v) = geti_from(s, libc::IPPROTO_IP, IP_MTU, 0);
        if r != 0 || v != pmtu as i32 { return format!("IP_MTU {} ({}), want {}", v, strerror(errno()), pmtu); }
        while read_fd(tun, &mut pk) > 0 {} // drop anything queued so far
        if send(s, &d[..3000], 0) != 3000 { return format!("WANT send of 3000: {}", strerror(errno())); }
        let (mut nfr, mut total, mut next, mut ident) = (0, 0i32, 0i32, -1i32);
        loop {
            // wait for each fragment (up to 10 s of silence) instead of one fixed nap
            if !poll1(tun, 10000) { break; }
            let k = read_fd(tun, &mut pk);
            if k <= 0 { break; }
            if pk[0] >> 4 != 4 || pk[9] != 17 { continue; }
            let len = (pk[2] as i32) << 8 | pk[3] as i32;
            let fo = ((((pk[6] & 0x1f) as i32) << 8) | pk[7] as i32) * 8;
            let mf = pk[6] & 0x20 != 0;
            let df = pk[6] & 0x40 != 0;
            let id = (pk[4] as i32) << 8 | pk[5] as i32;
            let pay = len - 20;
            if len > pmtu as i32 { return format!("fragment {} is {} bytes, over the {} path", nfr, len, pmtu); }
            if df { return "DF set on a WANT fragment".into(); }
            if ident >= 0 && id != ident { return format!("ident changed {} -> {}", ident, id); }
            ident = id;
            if fo != next { return format!("fragment {} offset {}, want {}", nfr, fo, next); }
            if mf && pay & 7 != 0 { return format!("non-last fragment payload {} not a multiple of 8", pay); }
            next += pay; total += pay; nfr += 1;
            if !mf { break; }
        }
        if nfr < 4 || total != 3008 { return format!("{} fragments carrying {} bytes, want >=4 carrying 3008", nfr, total); }
        seti(s, libc::IPPROTO_IP, IP_MTU_DISCOVER, 2);
        set_errno(0);
        if send(s, &d[..3000], 0) != -1 || errno() != libc::EMSGSIZE { return format!("DO send of 3000: {}, want EMSGSIZE", strerror(errno())); }
        msleep(100);
        // the tun also carries the namespace's own IPv6 chatter (MLD reports, router solicitations): only a UDP
        // datagram from this socket's port to the peer's port 9000 counts as the refused send reaching the wire
        loop {
            let k = read_fd(tun, &mut pk);
            if k <= 0 { break; }
            if k >= 28 && pk[0] >> 4 == 4 && pk[9] == 17 && pk[20..22] == la.sin_port.to_ne_bytes() && pk[22..24] == pa.sin_port.to_ne_bytes() {
                return "DO refused send still put a packet on the wire".into();
            }
        }
        String::new()
    })();
    close(s);
    why
}

/// Child of a forked case: a new network namespace with a tun link "<pfx>%d" at `addr`/24; the name of the link, or
/// the text to report ("SKIP ...") and the pipe it goes to.
pub fn child_tun(wfd: c_int, pfx: &str, addr: &str) -> Option<(c_int, String)> {
    if unsafe { libc::unshare(CLONE_NEWNET) } != 0 {
        write_fd(wfd, format!("SKIP unshare: {}\0", strerror(errno())).as_bytes());
        return None;
    }
    let tun = open("/dev/net/tun", libc::O_RDWR | libc::O_NONBLOCK);
    let mut ifr = Ifr::new(&format!("{pfx}%d"));
    ifr.set_flags(IFF_TUN | IFF_NO_PI);
    if tun < 0 || ifr.ioctl(tun, TUNSETIFF) < 0 {
        write_fd(wfd, format!("SKIP tun: {}\0", strerror(errno())).as_bytes());
        return None;
    }
    let u = socket(AF_INET, SOCK_DGRAM, 0);
    ifr.set_addr(addr); ifr.ioctl(u, libc::SIOCSIFADDR as u64);
    ifr.set_addr("255.255.255.0"); ifr.ioctl(u, libc::SIOCSIFNETMASK as u64);
    ifr.ioctl(u, libc::SIOCGIFFLAGS as u64); let f = ifr.flags(); ifr.set_flags(f | libc::IFF_UP as i16); ifr.ioctl(u, libc::SIOCSIFFLAGS as u64); close(u);
    Some((tun, ifr.name()))
}

/// The text a forked case wrote (empty if it wrote nothing), None if it died.
pub fn child_report(p: [c_int; 2], c: libc::pid_t) -> Option<String> {
    let mut b = [0u8; 220];
    let k = read_fd(p[0], &mut b[..219]);
    waitpid(c);
    close(p[0]); close(p[1]);
    (k > 0).then(|| cs(&b))
}

pub fn udp_pmtud_want_frag() {
    let n = "udp_pmtud_want_frag";
    if skipped(n) { return; }
    let Some(p) = pipe() else { fail!(n, "pipe"); return; };
    let c = unsafe { libc::fork() };
    if c == 0 {
        if let Some((tun, _)) = child_tun(p[1], "pmt", "10.77.0.1") {
            let why = pmtud_want_child(tun);
            write_fd(p[1], format!("{why}\0").as_bytes());
        }
        unsafe { libc::_exit(0) };
    }
    match child_report(p, c) {
        None => fail!(n, "child died"),
        Some(w) if !w.is_empty() => fail!(n, "{}", w),
        Some(_) => pass(n),
    }
}

// IPv6 source fragmentation. A datagram over the cached path MTU (ICMPv6 packet-too-big, 1280) leaves as
// Fragment-header packets cut to it (one ident, offsets contiguous, M on all but the last, each <= 1280); looped back
// through the wire they reassemble (in order and reversed); IPV6_DONTFRAG makes the same send EMSGSIZE with nothing
// on the wire.
fn tun6_addr(ifn: &str, ip: &str, plen: u8) -> i32 {
    let a = ip.parse::<std::net::Ipv6Addr>().map_or([0; 16], |a| a.octets());
    let mut m = Vec::with_capacity(64);
    m.extend_from_slice(&64u32.to_ne_bytes());
    m.extend_from_slice(&(libc::RTM_NEWADDR).to_ne_bytes());
    m.extend_from_slice(&((libc::NLM_F_REQUEST | libc::NLM_F_CREATE | libc::NLM_F_EXCL | libc::NLM_F_ACK) as u16).to_ne_bytes());
    m.extend_from_slice(&[0u8; 8]); // seq, pid
    let idx = unsafe { libc::if_nametoindex(std::ffi::CString::new(ifn).unwrap().as_ptr()) };
    m.extend_from_slice(&[AF_INET6 as u8, plen, 0, 0]);
    m.extend_from_slice(&idx.to_ne_bytes());
    for ty in [2u16 /* IFA_LOCAL */, 1 /* IFA_ADDRESS */] {
        m.extend_from_slice(&20u16.to_ne_bytes()); m.extend_from_slice(&ty.to_ne_bytes()); m.extend_from_slice(&a);
    }
    let s = socket(libc::AF_NETLINK, SOCK_RAW, libc::NETLINK_ROUTE);
    if s < 0 { return -1; }
    let mut rb = [0u8; 512];
    let mut r = -1;
    if send(s, &m, 0) == m.len() as isize {
        let k = recv(s, &mut rb, 0);
        if k >= 16 && u16::from_ne_bytes([rb[4], rb[5]]) == 2 /* NLMSG_ERROR */ {
            r = -i32::from_ne_bytes([rb[16], rb[17], rb[18], rb[19]]);
        }
    }
    close(s);
    r
}

/// Read the fragments of one datagram off the wire into fr (raw packets); their count, or the reason.
fn pmtud6_collect(tun: c_int, fr: &mut Vec<Vec<u8>>, max: usize, pmtu: i32, paylen: i32) -> Result<usize, String> {
    let (mut nfr, mut total, mut next, mut ident) = (0usize, 0i32, 0i32, 0u32);
    let mut pk = [0u8; 2048];
    for _ in 0..40 {
        let k = read_fd(tun, &mut pk);
        if k <= 0 { msleep(50); continue; }
        if pk[0] >> 4 != 6 || pk[6] != 44 { continue; } // only Fragment-header packets
        let plen = (pk[4] as i32) << 8 | pk[5] as i32;
        let len = 40 + plen;
        let h = &pk[40..];
        let fo = (((h[2] as i32) << 8) | h[3] as i32) & 0xfff8;
        let mf = h[3] & 1 != 0;
        let pay = plen - 8;
        let id = u32::from_be_bytes([h[4], h[5], h[6], h[7]]);
        if len > pmtu { return Err(format!("fragment {} is {} bytes, over the {} path", nfr, len, pmtu)); }
        if h[0] != 17 { return Err(format!("fragment header next header {}, want 17", h[0])); }
        if nfr != 0 && id != ident { return Err(format!("ident changed {} -> {}", ident, id)); }
        ident = id;
        if fo != next { return Err(format!("fragment {} offset {}, want {}", nfr, fo, next)); }
        if mf && pay & 7 != 0 { return Err(format!("non-last fragment payload {} not a multiple of 8", pay)); }
        if nfr >= max { return Err("too many fragments".into()); }
        fr[nfr] = pk[..len as usize].to_vec();
        next += pay; total += pay; nfr += 1;
        if !mf { break; }
    }
    if nfr < 3 || total != paylen + 8 { return Err(format!("{} fragments carrying {} bytes, want >=3 carrying {}", nfr, total, paylen + 8)); }
    Ok(nfr)
}

fn swap_addrs(p: &mut [u8]) { let (a, b) = p.split_at_mut(24); a[8..24].swap_with_slice(&mut b[..16]); }

fn pmtud6_child(tun: c_int, ifn: &str) -> String {
    let pmtu: u16 = 1280;
    let (me, peer) = (sin6("fd00:77::1", 0).sin6_addr.s6_addr, sin6("fd00:77::2", 0).sin6_addr.s6_addr);
    let mut d = [0u8; 4000];
    let mut g = [0u8; 4000];
    let mut fr: Vec<Vec<u8>> = vec![Vec::new(); 8];
    let mut scratch = [0u8; 1600];
    for i in 0..4000 { d[i] = (i as u32).wrapping_mul(7) as u8; }
    if tun6_addr(ifn, "fd00:77::1", 64) != 0 { return format!("add v6 address: {}", strerror(errno())); }
    let s = socket(AF_INET6, SOCK_DGRAM, 0);
    let r = socket(AF_INET6, SOCK_DGRAM, 0);
    let pa = sin6("fd00:77::2", 9000);
    let ra = sin6("::", 9000);
    if bind6(r, &ra) != 0 { return format!("bind r: {}", strerror(errno())); }
    if connect6(s, &pa) != 0 { return format!("connect: {}", strerror(errno())); }
    let la = sockname6(s);
    // ICMPv6 packet-too-big from the peer quoting our datagram, onto the wire
    let mut m = [0u8; 40 + 8 + 40 + 8];
    m[0] = 0x60; m[5] = (m.len() - 40) as u8; m[6] = 58; m[7] = 64;
    m[8..24].copy_from_slice(&peer); m[24..40].copy_from_slice(&me);
    {
        let ic = &mut m[40..];
        ic[0] = 2; ic[6] = (pmtu >> 8) as u8; ic[7] = (pmtu & 255) as u8;
        let q = &mut ic[8..];
        q[0] = 0x60; q[4] = ((8 + 3000) >> 8) as u8; q[5] = ((8 + 3000) & 255) as u8; q[6] = 17; q[7] = 63;
        q[8..24].copy_from_slice(&me); q[24..40].copy_from_slice(&peer);
        q[40..42].copy_from_slice(&la.sin6_port.to_ne_bytes()); q[42..44].copy_from_slice(&pa.sin6_port.to_ne_bytes());
        let c = csum6(&peer, &me, &ic[..8 + 48]); ic[2] = (c >> 8) as u8; ic[3] = (c & 255) as u8;
    }
    if write_fd(tun, &m) != m.len() as isize { return format!("inject: {}", strerror(errno())); }
    msleep(200);
    let (rc, v) = geti_from(s, IPPROTO_IPV6, IPV6_MTU, 0);
    if rc != 0 || v != pmtu as i32 { return format!("IPV6_MTU {} ({}), want {}", v, strerror(errno()), pmtu); }
    while read_fd(tun, &mut scratch) > 0 {}
    if send(s, &d[..3000], 0) != 3000 { return format!("default send of 3000: {}", strerror(errno())); }
    msleep(200);
    let mut nfr = match pmtud6_collect(tun, &mut fr, 8, pmtu as i32, 3000) { Ok(k) => k, Err(e) => return e };
    // control: one UNfragmented datagram reflected the same way must reach r (separates rx path from reassembly)
    {
        while read_fd(tun, &mut scratch) > 0 {}
        if send(s, &d[..600], 0) != 600 { return format!("send of 600: {}", strerror(errno())); }
        msleep(200);
        let mut pn = -1;
        for _ in 0..20 { if pn > 0 { break; } pn = read_fd(tun, &mut scratch); if pn <= 0 { msleep(50); } }
        if pn < 48 || scratch[6] != 17 { return format!("plain reflect: no UDP packet on the wire ({})", pn); }
        swap_addrs(&mut scratch);
        if write_fd(tun, &scratch[..pn as usize]) != pn { return format!("plain reflect write: {}", strerror(errno())); }
        let got = if poll1(r, 3000) { recv(r, &mut g, 0) } else { -1 };
        if got != 600 { return format!("plain (unfragmented) reflect: received {} bytes: rx path, not reassembly", got); }
    }
    // loop the fragments back (addresses swapped: the UDP checksum is unchanged), in order then reversed
    for round in 0..2 {
        if round != 0 {
            while read_fd(tun, &mut scratch) > 0 {}
            if send(s, &d[..3000], 0) != 3000 { return format!("second send: {}", strerror(errno())); }
            msleep(200);
            nfr = match pmtud6_collect(tun, &mut fr, 8, pmtu as i32, 3000) { Ok(k) => k, Err(e) => return e };
        }
        for i in 0..nfr {
            let k = if round != 0 { nfr - 1 - i } else { i };
            swap_addrs(&mut fr[k]);
            if write_fd(tun, &fr[k]) != fr[k].len() as isize { return format!("loopback write: {}", strerror(errno())); }
        }
        let got = if poll1(r, 3000) { recv(r, &mut g, 0) } else { -1 };
        if got != 3000 || g[..3000] != d[..3000] {
            return format!("reassembly round {}: received {} bytes ({}), want the 3000 sent", round, got, if got < 0 { "none" } else { "content or size differs" });
        }
    }
    if seti(s, IPPROTO_IPV6, IPV6_DONTFRAG, 1) != 0 { return format!("set IPV6_DONTFRAG: {}", strerror(errno())); }
    let (rc, v) = geti_from(s, IPPROTO_IPV6, IPV6_DONTFRAG, 0);
    if rc != 0 || v != 1 { return format!("IPV6_DONTFRAG reads {}, want 1", v); }
    while read_fd(tun, &mut scratch) > 0 {}
    set_errno(0);
    if send(s, &d[..3000], 0) != -1 || errno() != libc::EMSGSIZE { return format!("DONTFRAG send of 3000: {}, want EMSGSIZE", strerror(errno())); }
    msleep(100);
    for _ in 0..5 {
        let k = read_fd(tun, &mut scratch);
        if k > 0 && scratch[0] >> 4 == 6 && (scratch[6] == 44 || scratch[6] == 17) { return "DONTFRAG refused send still put a packet on the wire".into(); }
    }
    if send(s, &d[..1000], 0) != 1000 { return format!("DONTFRAG send of 1000: {}", strerror(errno())); }
    String::new()
}

pub fn udp6_pmtud_want_frag() {
    let n = "udp6_pmtud_want_frag";
    if skipped(n) { return; }
    let Some(p) = pipe() else { fail!(n, "pipe"); return; };
    let c = unsafe { libc::fork() };
    if c == 0 {
        if let Some((tun, name)) = child_tun(p[1], "pm6", "10.78.0.1") {
            let why = pmtud6_child(tun, &name);
            write_fd(p[1], format!("{why}\0").as_bytes());
        }
        unsafe { libc::_exit(0) };
    }
    match child_report(p, c) {
        None => fail!(n, "child died"),
        Some(w) if !w.is_empty() => fail!(n, "{}", w),
        Some(_) => pass(n),
    }
}
