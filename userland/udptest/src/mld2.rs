//! MLDv2 listener reports (RFC 3810), the IPv6 twin of igmp3.rs, read off an IFF_TUN wire in a fresh netns:
//! ICMPv6 type 143 to ff02::16, hop limit 1, Router Alert hop-by-hop, one record per (group, interface) from the union
//! of the per-socket filters; MODE_IS_* answers to general / group / group-and-source queries; MLDv1 compatibility
//! after a v1 query; the solicited-node group in /proc/net/igmp6. And the local copy of IPv6 multicast on lo.

use crate::mcastsrc::{g6req, mf6, nic6, v6rx, T_MCAST_BLOCK_SOURCE, T_MCAST_JOIN_SOURCE_GROUP, T_MCAST_UNBLOCK_SOURCE};
use crate::pmtud2::{child_report, child_tun};
use crate::sys::*;
use crate::udp2::got;
use libc::{AF_INET6, IPPROTO_IPV6, SOCK_DGRAM};

#[derive(Clone, Copy, Default)]
struct Rec { ty: i32, group: [u8; 16], n: i32, src: [[u8; 16]; 4] }
#[derive(Clone, Copy, Default)]
struct V1 { ty: i32, group: [u8; 16] }
#[derive(Default)]
struct Seen { nrep: i32, nrec: usize, nv1: usize, r: Vec<Rec>, v1: Vec<V1>, bad: String }

const ALLR: [u8; 16] = [0xff, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2];
const RA_HBH: [u8; 8] = [0x3a, 0, 5, 2, 0, 0, 1, 0];

fn ip6b(s: &str) -> [u8; 16] { sin6(s, 0).sin6_addr.s6_addr }

/// The ICMPv6 checksum of message `m` (with the pseudo-header of `addrs`, the 32 bytes source + destination).
fn icmp6_sum(addrs: &[u8], m: &[u8]) -> u16 {
    let mut ps = vec![0u8; 40 + m.len()];
    ps[..32].copy_from_slice(addrs);
    ps[34] = (m.len() >> 8) as u8; ps[35] = (m.len() & 255) as u8; ps[39] = 58;
    ps[40..].copy_from_slice(m);
    csum(&ps)
}

/// Read the wire for `ms`, parsing every MLD packet into `o`.
fn m6_collect(tun: c_int, o: &mut Seen, ms: i32) {
    let mut pk = [0u8; 2048];
    *o = Seen { r: vec![Rec::default(); 32], v1: vec![V1::default(); 16], ..Default::default() };
    let mut t = 0;
    while t < ms {
        loop {
            let n = read_fd(tun, &mut pk);
            if n <= 0 { break; }
            let n = n as usize;
            if pk[0] >> 4 != 6 || n < 48 || pk[6] != 0 || pk[40] != 58 { continue; } // hop-by-hop -> ICMPv6
            let m = &pk[48..n];
            let ilen = n - 48;
            if m[0] != 143 && m[0] != 131 && m[0] != 132 { continue; }
            let ra = pk[40..48] == RA_HBH;
            let sum = icmp6_sum(&pk[8..40], m);
            if pk[7] != 1 || !ra || sum != 0 {
                o.bad = format!("malformed MLD type {}: hop {} router-alert {} csum {:04x}", m[0], pk[7], ra as i32, sum);
                continue;
            }
            if m[0] != 143 {
                // v1: Report goes to the group, Done to ff02::2
                let done = m[0] == 132;
                if pk[24..40] != if done { ALLR } else { let mut g = [0u8; 16]; g.copy_from_slice(&m[8..24]); g } {
                    o.bad = format!("MLDv1 type {} to the wrong address", m[0]);
                    continue;
                }
                if o.nv1 < 16 { o.v1[o.nv1].ty = m[0] as i32; o.v1[o.nv1].group.copy_from_slice(&m[8..24]); o.nv1 += 1; }
                continue;
            }
            if pk[24..40] != [0xff, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x16] {
                o.bad = "MLDv2 report not to ff02::16".into();
                continue;
            }
            let nr = (m[6] as usize) << 8 | m[7] as usize;
            let mut off = 8;
            o.nrep += 1;
            let mut i = 0;
            while i < nr && off + 20 <= ilen && o.nrec < 32 {
                let mut r = Rec { ty: m[off] as i32, n: ((m[off + 2] as i32) << 8) | m[off + 3] as i32, ..Default::default() };
                r.group.copy_from_slice(&m[off + 4..off + 20]);
                let mut k = 0;
                while k < r.n && k < 4 { let o2 = off + 20 + 16 * k as usize; r.src[k as usize].copy_from_slice(&m[o2..o2 + 16]); k += 1; }
                off += 20 + 16 * r.n as usize;
                o.r[o.nrec] = r;
                o.nrec += 1;
                i += 1;
            }
        }
        msleep(20);
        t += 20;
    }
}

fn m6_count(o: &Seen, ty: i32, group: &str, nsrc: i32, src0: Option<&str>) -> i32 {
    let g = ip6b(group);
    let mut c = 0;
    for r in &o.r[..o.nrec] {
        if r.ty != ty || r.group != g || r.n != nsrc { continue; }
        if let Some(s) = src0 { if r.src[0] != ip6b(s) { continue; } }
        c += 1;
    }
    c
}

fn m6_any(o: &Seen, group: &str) -> i32 {
    let g = ip6b(group);
    (o.r[..o.nrec].iter().filter(|r| r.group == g).count() + o.v1[..o.nv1].iter().filter(|r| r.group == g).count()) as i32
}

fn m6_v1count(o: &Seen, ty: i32, group: &str) -> i32 {
    let g = ip6b(group);
    o.v1[..o.nv1].iter().filter(|r| r.ty == ty && r.group == g).count() as i32
}

/// A listener query into the tun: v2 (nsrc >= 0) or the 24-byte v1 (nsrc < 0), to ff02::1 (general, group None) or to
/// the group. Source fe80::beef.
fn m6_query(tun: c_int, group: Option<&str>, maxresp_ms: u16, nsrc: i32, srcs: &[&str]) {
    let mut p = [0u8; 512];
    let len = if nsrc < 0 { 24 } else { 28 + 16 * nsrc as usize };
    let tot = 40 + 8 + len;
    p[0] = 0x60; p[4] = ((8 + len) >> 8) as u8; p[5] = ((8 + len) & 255) as u8; p[6] = 0; p[7] = 1;
    p[8..24].copy_from_slice(&ip6b("fe80::beef"));
    p[24..40].copy_from_slice(&ip6b(group.unwrap_or("ff02::1")));
    p[40..48].copy_from_slice(&RA_HBH);
    {
        let m = &mut p[48..];
        m[0] = 130; m[4] = (maxresp_ms >> 8) as u8; m[5] = (maxresp_ms & 255) as u8;
        if let Some(g) = group { m[8..24].copy_from_slice(&ip6b(g)); }
        if nsrc >= 0 {
            m[24] = 2; m[25] = 125; m[26] = (nsrc >> 8) as u8; m[27] = (nsrc & 255) as u8;
            for i in 0..nsrc as usize { m[28 + 16 * i..44 + 16 * i].copy_from_slice(&ip6b(srcs[i])); }
        }
    }
    let c = icmp6_sum(&p[8..40], &p[48..48 + len]);
    p[48 + 2] = (c >> 8) as u8; p[48 + 3] = (c & 255) as u8;
    if write_fd(tun, &p[..tot]) != tot as isize { println!("# mld2: tun write failed: {}", strerror(errno())); }
}

fn m6_join(ifx: i32, g: &str) -> c_int {
    let s = socket(AF_INET6, SOCK_DGRAM, 0);
    let mut m: libc::ipv6_mreq = zeroed();
    m.ipv6mr_multiaddr.s6_addr = ip6b(g); m.ipv6mr_interface = ifx as _;
    if s < 0 || setopt(s, IPPROTO_IPV6, libc::IPV6_ADD_MEMBERSHIP, &m) != 0 { if s >= 0 { close(s); } return -1; }
    s
}

macro_rules! want { ($c:expr, $($a:tt)*) => { if !($c) { return Err(format!($($a)*)); } } }
const DRAIN: i32 = 1300;

fn m6_reports_child(tun: c_int) -> Result<(), String> {
    let mut o = Seen::default();
    let (g1, g2, g3, g4) = ("ff15::78:1", "ff15::78:2", "ff15::78:3", "ff15::78:4");
    let (gn, ga) = ("ff01::78:99", "ff02::1");
    let (s7, s8, s9) = ("2001:db8::7", "2001:db8::8", "2001:db8::9");
    let ifx = unsafe { libc::if_nametoindex(c"igm0".as_ptr()) } as i32;
    // the two groups MLD never reports, joined first: no record for them
    let sn = m6_join(ifx, gn);
    let sa = m6_join(ifx, ga);
    want!(sn >= 0 && sa >= 0, "join of an unreported group: {}", strerror(errno()));
    // any-source join: CHANGE_TO_EXCLUDE({}) sent twice
    let s1 = m6_join(ifx, g1);
    want!(s1 >= 0, "join G1: {}", strerror(errno()));
    m6_collect(tun, &mut o, DRAIN + 500);
    want!(o.bad.is_empty(), "{}", o.bad);
    // RFC 3810 9.1 / 3376 8.1: Robustness Variable 2; the state-change report is sent once and retransmitted RV-1 more
    // times (RFC 3810 6.1), so 2. Linux sends one more (3 on 7.x, measured, also without other joins), so RV..=RV+1 is
    // accepted: anything else (none, one, or a flood) is a fault.
    want!((2..=3).contains(&m6_count(&o, 4, g1, 0, None)), "join: TO_EX({{}}) x{} (want 2 or 3), reports {}", m6_count(&o, 4, g1, 0, None), o.nrep);
    want!(m6_any(&o, gn) == 0 && m6_any(&o, ga) == 0, "a node-local group or ff02::1 was reported");
    want!(o.nv1 == 0, "{} MLDv1 messages on a v2 interface", o.nv1);
    // source join on a fresh group: ALLOW_NEW(S9)
    let s2 = socket(AF_INET6, SOCK_DGRAM, 0);
    want!(g6req(s2, T_MCAST_JOIN_SOURCE_GROUP, g2, Some(s9), ifx) == 0, "JOIN_SOURCE_GROUP: {}", strerror(errno()));
    m6_collect(tun, &mut o, DRAIN);
    want!(m6_count(&o, 5, g2, 1, Some(s9)) >= 1, "JOIN_SOURCE_GROUP: no ALLOW_NEW(G2,{{S9}}) (records {})", o.nrec);
    // block a source on the any-source group: BLOCK_OLD(S8)
    want!(g6req(s1, T_MCAST_BLOCK_SOURCE, g1, Some(s8), ifx) == 0, "BLOCK_SOURCE: {}", strerror(errno()));
    m6_collect(tun, &mut o, DRAIN);
    want!(m6_count(&o, 6, g1, 1, Some(s8)) >= 1, "BLOCK_SOURCE: no BLOCK_OLD(G1,{{S8}}) (records {})", o.nrec);
    // unblock: ALLOW_NEW(S8)
    want!(g6req(s1, T_MCAST_UNBLOCK_SOURCE, g1, Some(s8), ifx) == 0, "UNBLOCK_SOURCE: {}", strerror(errno()));
    m6_collect(tun, &mut o, DRAIN);
    want!(m6_count(&o, 5, g1, 1, Some(s8)) >= 1, "UNBLOCK_SOURCE: no ALLOW_NEW(G1,{{S8}}) (records {})", o.nrec);
    // MCAST_MSFILTER to INCLUDE({S7}): exclude -> include = CHANGE_TO_INCLUDE({S7})
    let mut dummy = 0u32;
    want!(mf6(s1, true, g1, ifx, 1, 1, &[s7], &mut dummy) == 0, "MCAST_MSFILTER: {}", strerror(errno()));
    m6_collect(tun, &mut o, DRAIN);
    want!(m6_count(&o, 3, g1, 1, Some(s7)) >= 1, "MSFILTER include: no TO_IN(G1,{{S7}}) (records {})", o.nrec);
    // leave: BLOCK_OLD of the sources it still had
    close(s1);
    m6_collect(tun, &mut o, DRAIN);
    want!(m6_count(&o, 6, g1, 1, Some(s7)) >= 1, "leave include group: no BLOCK_OLD(G1,{{S7}}) (records {})", o.nrec);
    close(s2);
    m6_collect(tun, &mut o, DRAIN);
    want!(m6_count(&o, 6, g2, 1, Some(s9)) >= 1, "leave: no BLOCK_OLD(G2,{{S9}}) (records {})", o.nrec);
    // any-source leave: CHANGE_TO_INCLUDE({})
    let s3 = m6_join(ifx, g3);
    want!(s3 >= 0, "join G3");
    m6_collect(tun, &mut o, DRAIN + 400);
    close(s3);
    m6_collect(tun, &mut o, DRAIN);
    want!(m6_count(&o, 3, g3, 0, None) >= 1, "any-source leave: no TO_IN({{}}) (records {})", o.nrec);
    // union of two sockets: include {S7} then include {S8} reports only the new source, an any-source member then
    // turns the group to EXCLUDE({})
    let a = socket(AF_INET6, SOCK_DGRAM, 0);
    let b = socket(AF_INET6, SOCK_DGRAM, 0);
    want!(g6req(a, T_MCAST_JOIN_SOURCE_GROUP, g4, Some(s7), ifx) == 0, "G4 add S7");
    m6_collect(tun, &mut o, DRAIN + 400);
    want!(g6req(b, T_MCAST_JOIN_SOURCE_GROUP, g4, Some(s8), ifx) == 0, "G4 add S8");
    m6_collect(tun, &mut o, DRAIN);
    want!(m6_count(&o, 5, g4, 1, Some(s8)) >= 1 && m6_count(&o, 5, g4, 1, Some(s7)) == 0, "union: want ALLOW_NEW({{S8}}) only (S8 {}, S7 {})", m6_count(&o, 5, g4, 1, Some(s8)), m6_count(&o, 5, g4, 1, Some(s7)));
    let c = m6_join(ifx, g4);
    want!(c >= 0, "G4 any-source join");
    m6_collect(tun, &mut o, DRAIN);
    want!(m6_count(&o, 4, g4, 0, None) >= 1, "union: any-source member did not make TO_EX({{}}) (records {})", o.nrec);
    close(a); close(b); close(c); close(sn); close(sa);
    Ok(())
}

fn m6_query_child(tun: c_int) -> Result<(), String> {
    let mut o = Seen::default();
    let (g1, g2, s1, sx) = ("ff15::78:11", "ff15::78:12", "2001:db8::5", "2001:db8::6");
    let ifx = unsafe { libc::if_nametoindex(c"igm0".as_ptr()) } as i32;
    let a = m6_join(ifx, g1);
    want!(a >= 0, "join G1: {}", strerror(errno()));
    let b = socket(AF_INET6, SOCK_DGRAM, 0);
    want!(g6req(b, T_MCAST_JOIN_SOURCE_GROUP, g2, Some(s1), ifx) == 0, "JOIN_SOURCE_GROUP: {}", strerror(errno()));
    m6_collect(tun, &mut o, 2200);
    want!(o.nv1 == 0, "{} MLDv1 messages", o.nv1);
    // general query, max response 1 s
    m6_query(tun, None, 1000, 0, &[]);
    m6_collect(tun, &mut o, 1500);
    want!(o.bad.is_empty(), "{}", o.bad);
    want!(m6_count(&o, 2, g1, 0, None) == 1 && m6_count(&o, 1, g2, 1, Some(s1)) == 1,
          "general query: want IS_EX(G1,{{}}) and IS_IN(G2,{{S1}}), got {} records over {} reports", o.nrec, o.nrep);
    // group-specific
    m6_query(tun, Some(g2), 1000, 0, &[]);
    m6_collect(tun, &mut o, 1500);
    want!(m6_count(&o, 1, g2, 1, Some(s1)) == 1 && m6_any(&o, g1) == 0, "group query: want IS_IN(G2,{{S1}}) only, got {} records (G1 {})", o.nrec, m6_any(&o, g1));
    // group-and-source-specific: only the sources asked about that are forwarded
    m6_query(tun, Some(g2), 1000, 2, &[s1, sx]);
    m6_collect(tun, &mut o, 1500);
    want!(m6_count(&o, 1, g2, 1, Some(s1)) == 1, "group+source query: want IS_IN(G2,{{S1}}), got {} records", o.nrec);
    m6_query(tun, Some(g2), 1000, 1, &[sx]);
    m6_collect(tun, &mut o, 1500);
    want!(o.nrec == 0, "group+source query for an unforwarded source answered with {} records", o.nrec);
    // a query for a group we are not in: silence
    m6_query(tun, Some("ff15::78:99"), 1000, 0, &[]);
    m6_collect(tun, &mut o, 1200);
    want!(o.nrec == 0 && o.nv1 == 0, "query for a foreign group answered");
    // an MLDv1 query puts the interface in v1 compatibility: v1 reports to the group, no v2
    m6_query(tun, None, 1000, -1, &[]);
    m6_collect(tun, &mut o, 1800);
    want!(o.bad.is_empty(), "{}", o.bad);
    want!(m6_v1count(&o, 131, g1) == 1 && m6_v1count(&o, 131, g2) == 1, "v1 query: want one MLDv1 report for G1 and G2, got {} messages (G1 {}, G2 {})", o.nv1, m6_v1count(&o, 131, g1), m6_v1count(&o, 131, g2));
    want!(o.nrec == 0, "v1 query: {} v2 records in v1 mode", o.nrec);
    // in v1 mode a leave is an MLDv1 Done to ff02::2
    close(a);
    m6_collect(tun, &mut o, DRAIN + 400);
    want!(o.bad.is_empty(), "{}", o.bad);
    want!(m6_v1count(&o, 132, g1) >= 1 && o.nrec == 0, "v1 mode leave: want MLDv1 Done(G1), got {} v1 messages, {} v2 records", o.nv1, o.nrec);
    close(b);
    Ok(())
}

fn mld2_run(n: &str, body: fn(c_int) -> Result<(), String>) {
    if skipped(n) { return; }
    let Some(p) = pipe() else { fail!(n, "pipe"); return; };
    let c = unsafe { libc::fork() };
    if c == 0 {
        if let Some((tun, _)) = child_tun(p[1], "igm", "10.78.0.1") {
            // The C program's {I3,M6}_WANT returned from the case body before the line that copies the reason
            // out, so a failed expectation was never reported. Here the Err text goes to the parent.
            let why = body(tun).err().unwrap_or_default();
            let why = why.chars().take(199).collect::<String>();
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

/// /proc/net/igmp6 lists the solicited-node group of the NIC's link-local address, in Linux's line format (index,
/// device, 32 hex digits, users, flags, timer).
fn mld2_proc() {
    let n = "mld2_proc";
    if skipped(n) { return; }
    let Some((me, ifx)) = nic6() else { skip(n, "no NIC link-local address"); return; };
    let a = ip6b(&me);
    let want = format!("ff0200000000000000000001ff{:02x}{:02x}{:02x}", a[13], a[14], a[15]);
    let Ok(t) = std::fs::read_to_string("/proc/net/igmp6") else { fail!(n, "no /proc/net/igmp6"); return; };
    let (mut lines, mut bad, mut found) = (0, 0, 0);
    for line in t.lines() {
        lines += 1;
        let f: Vec<&str> = line.split_whitespace().collect();
        let ok = f.len() >= 6 && f[0].parse::<i32>().is_ok() && f[2].len() == 32
            && f[3].parse::<i32>().is_ok() && u32::from_str_radix(f[4], 16).is_ok() && f[5].parse::<i32>().is_ok();
        if !ok { bad += 1; continue; }
        if f[0].parse::<i32>().unwrap() == ifx && f[2] == want { found += 1; }
    }
    if bad != 0 { fail!(n, "{} of {} /proc/net/igmp6 lines are not in Linux's format", bad, lines); }
    else if found != 1 { fail!(n, "solicited-node group {} of {} not listed once ({})", want, me, found); }
    else { pass(n); }
}

/// A socket that joins a group on lo, with IPV6_MULTICAST_LOOP on (the default), hears its own multicast; with the
/// option off it does not.
fn mcast6_lo_loop() {
    let n = "mcast6_lo_loop";
    if skipped(n) { return; }
    let lo = unsafe { libc::if_nametoindex(c"lo".as_ptr()) } as i32;
    let g = "ff12::4a02";
    let port = 27051;
    let a = v6rx(g, port, lo, 0);
    let s = socket(AF_INET6, SOCK_DGRAM, 0);
    if a < 0 || s < 0 { fail!(n, "setup: {}", strerror(errno())); return; }
    let sif = seti(s, IPPROTO_IPV6, libc::IPV6_MULTICAST_IF, lo);
    let sife = errno();
    let mut to = sin6(g, port);
    to.sin6_scope_id = lo as u32;
    let s1 = sendto6(s, b"lo1", &to);
    let s1e = errno();
    let r1 = got(a, "lo1", 1000);
    seti(s, IPPROTO_IPV6, libc::IPV6_MULTICAST_LOOP, 0);
    sendto6(s, b"lo2", &to);
    let r2 = got(a, "lo2", 400);
    seti(s, IPPROTO_IPV6, libc::IPV6_MULTICAST_LOOP, 1);
    sendto6(s, b"lo3", &to);
    let r3 = got(a, "lo3", 1000);
    // a group nobody joined on lo is not delivered
    to.sin6_addr.s6_addr = ip6b("ff12::4a03");
    sendto6(s, b"lo4", &to);
    let r4 = got(a, "lo4", 300);
    close(a); close(s);
    if sif != 0 { fail!(n, "IPV6_MULTICAST_IF lo: {}", strerror(sife)); }
    else if s1 != 3 { fail!(n, "sendto the group on lo: {} {}", s1, strerror(s1e)); }
    else if r1 != 1 { fail!(n, "member did not hear its own multicast on lo: {}", r1); }
    else if r2 != 0 { fail!(n, "IPV6_MULTICAST_LOOP=0 still delivered on lo"); }
    else if r3 != 1 { fail!(n, "loop back on: heard {}, want 1", r3); }
    else if r4 != 0 { fail!(n, "a group not joined on lo was delivered"); }
    else { pass(n); }
}

pub fn mld2_cases() {
    mld2_proc();
    mld2_run("mld2_reports", m6_reports_child);
    mld2_run("mld2_query", m6_query_child);
    mcast6_lo_loop();
}
