//! udptest's cases against the frame-level peer of .claude/skills/run-leandros/udppeertest.py (the guest's second NIC,
//! eth1):
//!
//!   udptest peer <peer_ip> <local_ip> [-x NAME]...
//!
//! The peer (10.9.0.1) echoes on UDP 7, answers UDP 9 and TCP SYNs to 81/82/83 with ICMP errors, tracks IGMP, and takes
//! ASCII commands on UDP 7000 (MCAST / IGMP / FRAGS / TOS / STATS; see udppeertest.py).
//!
//! Cases:
//!   peer_frag_echo   4000-, 20000- and 65507-byte datagrams echo back whole (IP fragmentation out, reassembly in); the
//!                    peer saw >= 3 fragmented datagrams, frames <= 1514, fragment payloads a multiple of 8, DF clear,
//!                    no overlaps
//!   peer_df          IP_MTU_DISCOVER DONT/WANT datagrams leave with DF clear, DO/PROBE with DF set
//!   peer_frag_rx     3000-byte datagram sent as shuffled fragments (one twice) arrives once and whole; an incomplete
//!                    set and a ping of death deliver nothing
//!   peer_mdns        two SO_REUSEADDR sockets on 0.0.0.0:5353 join 224.0.0.251 (ip_mreq / ip_mreqn): IGMP report
//!                    seen, both receive the peer's multicast, IP_PKTINFO is right, leaving works
//!   peer_refused     ICMP port unreachable -> ECONNREFUSED on a connected UDP socket (recv, POLLERR, SO_ERROR),
//!                    ignored when unconnected
//!   peer_tcp_icmp    connect() fails EHOSTUNREACH / ECONNREFUSED / (non-blocking) EHOSTUNREACH on ICMP host / port /
//!                    admin-prohibited
//!   peer_bcast       EACCES for broadcast sendto without SO_BROADCAST; with it the broadcast echo reaches two
//!                    SO_REUSEADDR sockets
//!   peer_tos         IP_RECVTOS / IP_RECVTTL cmsgs carry the packet's TOS/TTL
//!   peer_weakhost    a datagram for the OTHER interface's address (eth0's, found with a connected UDP socket's
//!                    getsockname) that arrives on this link reaches a 0.0.0.0 socket, with IP_PKTINFO naming that
//!                    address (Linux weak host)
//!
//! Output as udptest: "<name>: PASS|FAIL|SKIP ..." and a summary line "udptest peer: N passed, M failed, K skipped";
//! exit status = failures.

use crate::base::IP_MTU_DISCOVER;
use crate::sys::*;
use libc::{AF_INET, EAGAIN, ECONNREFUSED, EHOSTUNREACH, IPPROTO_IP, MSG_DONTWAIT, POLLIN, SOCK_DGRAM, SOL_SOCKET, SO_REUSEADDR};
use std::sync::atomic::{AtomicI32, AtomicUsize, Ordering::SeqCst};
use std::sync::OnceLock;

static PEER: OnceLock<String> = OnceLock::new();
static LOCAL: OnceLock<String> = OnceLock::new();
fn pc_peer() -> &'static str { PEER.get().map_or("", |s| s.as_str()) }
fn pc_local() -> &'static str { LOCAL.get().map_or("", |s| s.as_str()) }

/// Watchdog: a case that blocks for 40 s is interrupted (EINTR) by SIGALRM; if it is still stuck 10 s later the
/// process exits, so a kernel bug in one case cannot hang the whole run.
static ALARMS: AtomicI32 = AtomicI32::new(0);
static CASE_PTR: AtomicUsize = AtomicUsize::new(0);
static CASE_LEN: AtomicUsize = AtomicUsize::new(0);

extern "C" fn peer_alarm(_: c_int) {
    let mut m = [0u8; 160];
    let mut n = 0;
    let (p, l) = (CASE_PTR.load(SeqCst) as *const u8, CASE_LEN.load(SeqCst));
    let case = if p.is_null() { &[][..] } else { unsafe { std::slice::from_raw_parts(p, l.min(60)) } };
    let text: &[u8] = if ALARMS.load(SeqCst) != 0 { b"exit: still blocked after EINTR" } else { b"interrupted a blocked call" };
    for part in [case, b": watchdog ", text, b"\n"] { m[n..n + part.len()].copy_from_slice(part); n += part.len(); }
    unsafe { libc::write(1, m.as_ptr().cast(), n) };
    if ALARMS.fetch_add(1, SeqCst) != 0 { unsafe { libc::_exit(99) }; }
    unsafe { libc::alarm(10) };
}

fn peer_begin(name: &'static str) {
    CASE_PTR.store(name.as_ptr() as usize, SeqCst);
    CASE_LEN.store(name.len(), SeqCst);
    ALARMS.store(0, SeqCst);
    unsafe { libc::alarm(40) };
}

/// One command to the peer's control port (UDP 7000) from a fresh socket, up to 3 times if no reply comes; the reply
/// text, or None.
fn peer_ctl(cmd: &str) -> Option<String> {
    let fd = socket(AF_INET, SOCK_DGRAM, 0);
    if fd < 0 { return None; }
    let to = sin4(pc_peer(), 7000);
    let mut k = None;
    let mut tries = 0;
    while tries < 3 && k.is_none() {
        tries += 1;
        if send_to(fd, cmd.as_bytes(), &to) < 0 { msleep(300); continue; }
        if wait_ev(fd, POLLIN, 1000) & POLLIN != 0 {
            let mut r = vec![0u8; 2047];
            let x = recv(fd, &mut r, MSG_DONTWAIT);
            if x >= 0 { k = Some(String::from_utf8_lossy(&r[..x as usize]).into_owned()); }
        }
    }
    close(fd);
    k
}

/// Number following "key": in a flat JSON object; true/false are 1/0.
fn peer_json(j: &str, key: &str, dflt: i64) -> i64 {
    let pat = format!("\"{key}\":");
    let Some(i) = j.find(&pat) else { return dflt };
    let p = j[i + pat.len()..].trim_start_matches(' ');
    match p.as_bytes().first() {
        Some(b't') => 1,
        Some(b'f') => 0,
        _ => {
            let end = p.char_indices().find(|&(i, c)| !(c.is_ascii_digit() || (i == 0 && (c == '-' || c == '+')))).map_or(p.len(), |(i, _)| i);
            p[..end].parse().unwrap_or(0)
        }
    }
}

fn peer_fill(b: &mut [u8]) { for (i, x) in b.iter_mut().enumerate() { *x = (i % 251) as u8; } }

/// recvfrom on a nonblocking-after-poll socket until a datagram from `from_ip` (network order; 0 = anyone) arrives, up
/// to ms. Length or -1.
fn peer_recv_from(fd: c_int, b: &mut [u8], from_ip: u32, ms: i64, src: Option<&mut sockaddr_in>) -> isize {
    let end = now_ms() + ms;
    let mut src = src;
    loop {
        let left = end - now_ms();
        if left <= 0 { return -1; }
        if wait_ev(fd, POLLIN, left as c_int) & POLLIN == 0 { return -1; }
        let (mut a, mut l): (sockaddr_in, socklen_t) = (zeroed(), SIN);
        let k = unsafe { libc::recvfrom(fd, b.as_mut_ptr().cast(), b.len(), MSG_DONTWAIT, spm(&mut a), &mut l) };
        if k < 0 { continue; }
        if from_ip != 0 && a.sin_addr.s_addr != from_ip { continue; }
        if let Some(s) = src.as_deref_mut() { *s = a; }
        return k;
    }
}

/// recv() with a timeout: poll, then a non-blocking recv (EAGAIN on timeout). Written before LeandrOS implemented
/// SO_RCVTIMEO.
fn peer_recv_ms(fd: c_int, b: &mut [u8], ms: c_int) -> isize {
    wait_ev(fd, POLLIN, ms);
    recv(fd, b, MSG_DONTWAIT)
}

// ── fragmentation out and reassembly in ──────────────────────────────────────

fn peer_frag_echo() {
    let n = "peer_frag_echo";
    if skipped(n) { return; }
    peer_begin("peer_frag_echo");
    let mut d = vec![0u8; 65507];
    let mut g = vec![0u8; 70000];
    peer_fill(&mut d);
    let sizes = [4000usize, 20000, 65507];
    let echo = sin4(pc_peer(), 7);
    let s = udp_bound("0.0.0.0", 0, None);
    if s < 0 { fail!(n, "socket: {}", strerror(errno())); return; }
    let (mut bad, mut why) = (-1i64, 0); // why: 1 send error, 2 no echo, 3 wrong echo
    let mut last = 0isize;
    let mut serr = 0;
    for &sz in &sizes {
        if bad >= 0 { break; }
        let mut got = false;
        let mut attempt = 0;
        while attempt < 3 && !got {
            attempt += 1;
            drain(s);
            if send_to(s, &d[..sz], &echo) != sz as isize { serr = errno(); why = 1; continue; }
            let k = peer_recv_from(s, &mut g, 0, 3000, None);
            last = k;
            if k < 0 { why = 2; continue; }
            if k as usize != sz || g[..sz] != d[..sz] { why = 3; continue; }
            got = true;
        }
        if !got { bad = sz as i64; }
    }
    close(s);
    if bad >= 0 {
        if why == 1 { fail!(n, "send of {} bytes: {}", bad, strerror(serr)); }
        else if why == 2 { fail!(n, "no echo of the {}-byte datagram in 3 tries", bad); }
        else { fail!(n, "echo of {} bytes came back as {} bytes or corrupt", bad, last); }
        return;
    }
    let Some(r) = peer_ctl("STATS") else { fail!(n, "no STATS reply from the peer"); return; };
    let (fd_n, mf) = (peer_json(&r, "frag_datagrams", -1), peer_json(&r, "max_frame", -1));
    let (al, dfc, ov) = (peer_json(&r, "frag_aligned", 0), peer_json(&r, "df_clear", 0), peer_json(&r, "overlap", 1));
    println!("peer_frag_echo: peer saw {fd_n} fragmented datagrams, max frame {mf}");
    if fd_n < 3 { fail!(n, "peer reassembled {} fragmented datagrams, want >= 3", fd_n); }
    else if mf > 1514 { fail!(n, "a frame of {} bytes left the NIC (max 1514)", mf); }
    else if al == 0 { fail!(n, "a non-last fragment's payload was not a multiple of 8"); }
    else if dfc == 0 { fail!(n, "a fragment had DF set"); }
    else if ov != 0 { fail!(n, "overlapping fragments"); }
    else { pass(n); }
}

fn head(b: &[u8], n: usize) -> String { cs(&b[..b.len().min(n)]) }

fn peer_frag_rx() {
    let n = "peer_frag_rx";
    if skipped(n) { return; }
    peer_begin("peer_frag_rx");
    let mut a = zeroed();
    let s = udp_bound("0.0.0.0", 0, Some(&mut a));
    if s < 0 { fail!(n, "socket: {}", strerror(errno())); return; }
    let cmd = format!("FRAGS {}", port_of(&a));
    let Some(r) = peer_ctl(&cmd) else { close(s); fail!(n, "no reply to FRAGS"); return; };
    let mut g = vec![0u8; 8192];
    let mut from: sockaddr_in = zeroed();
    let k = peer_recv_from(s, &mut g, 0, 4000, Some(&mut from));
    let mut extra = 0;
    let mut k2 = -1;
    if k >= 0 {
        let end = now_ms() + 2000;
        while now_ms() < end {
            let mut x = vec![0u8; 8192];
            let y = peer_recv_from(s, &mut x, 0, end - now_ms(), None);
            if y >= 0 { extra += 1; k2 = y; }
        }
    }
    close(s);
    let mut content = k == 3000 && &g[..8] == b"complete";
    let mut i = 8;
    while content && i < 3000 { if g[i] != (i % 251) as u8 { content = false; } i += 1; }
    if k < 0 { fail!(n, "the complete fragmented datagram never arrived (reply '{}')", r); }
    else if k != 3000 { fail!(n, "got {} bytes starting '{}', want 3000 starting 'complete'", k, head(&g, 10)); }
    else if &g[..8] != b"complete" { fail!(n, "got the wrong datagram: starts '{}'", head(&g, 10)); }
    else if !content { fail!(n, "3000-byte datagram reassembled with wrong content"); }
    else if from.sin_addr.s_addr != pton(pc_peer()) || port_of(&from) != 7001 { fail!(n, "datagram from {}:{}, want {}:7001", ntoa(from.sin_addr.s_addr), port_of(&from), pc_peer()); }
    else if extra != 0 { fail!(n, "{} more datagram(s) arrived (last {} bytes): duplicate, incomplete set or ping of death delivered", extra, k2); }
    else { pass(n); }
}

// ── multicast ────────────────────────────────────────────────────────────────

/// recvmsg with IP_PKTINFO: (length or -1, pktinfo, have it).
fn peer_recv_pktinfo(fd: c_int, b: &mut [u8], ms: c_int, src: &mut sockaddr_in) -> (isize, libc::in_pktinfo, bool) {
    let mut pi: libc::in_pktinfo = zeroed();
    if wait_ev(fd, POLLIN, ms) & POLLIN == 0 { return (-1, pi, false); }
    let mut cb = [0u64; 32];
    let mut iov = libc::iovec { iov_base: b.as_mut_ptr().cast(), iov_len: b.len() };
    let mut m: libc::msghdr = zeroed();
    m.msg_name = (src as *mut sockaddr_in).cast(); m.msg_namelen = SIN;
    m.msg_iov = &mut iov; m.msg_iovlen = 1;
    m.msg_control = cb.as_mut_ptr().cast(); m.msg_controllen = 256;
    let k = unsafe { libc::recvmsg(fd, &mut m, MSG_DONTWAIT) };
    if k < 0 { return (-1, pi, false); }
    let mut have = false;
    unsafe {
        let mut c = libc::CMSG_FIRSTHDR(&m);
        while !c.is_null() {
            if (*c).cmsg_level == IPPROTO_IP && (*c).cmsg_type == libc::IP_PKTINFO && (*c).cmsg_len as usize >= libc::CMSG_LEN(std::mem::size_of::<libc::in_pktinfo>() as u32) as usize {
                pi = std::ptr::read_unaligned(libc::CMSG_DATA(c).cast::<libc::in_pktinfo>());
                have = true;
            }
            c = libc::CMSG_NXTHDR(&m, c);
        }
    }
    (k, pi, have)
}

fn peer_igmp_state(grp: &str, want: &str, ms: i64) -> bool {
    let cmd = format!("IGMP {grp}");
    let end = now_ms() + ms;
    loop {
        if peer_ctl(&cmd).as_deref() == Some(want) { return true; }
        if now_ms() >= end { return false; }
        msleep(300);
    }
}

fn peer_mdns() {
    let n = "peer_mdns";
    if skipped(n) { return; }
    peer_begin("peer_mdns");
    let grp = "224.0.0.251";
    let a = socket(AF_INET, SOCK_DGRAM, 0);
    let b = socket(AF_INET, SOCK_DGRAM, 0);
    if a < 0 || b < 0 { fail!(n, "socket: {}", strerror(errno())); return; }
    seti(a, SOL_SOCKET, SO_REUSEADDR, 1);
    seti(b, SOL_SOCKET, SO_REUSEADDR, 1);
    let any = sin4("0.0.0.0", 5353);
    let ba = bind_in(a, &any); let ea = errno();
    let bb = bind_in(b, &any); let eb = errno();
    let ma: [u32; 2] = [pton(grp), pton(pc_local())]; // struct ip_mreq
    let mb: [u32; 3] = [pton(grp), pton(pc_local()), 0]; // struct ip_mreqn
    let ja = setopt(a, IPPROTO_IP, libc::IP_ADD_MEMBERSHIP, &ma); let eja = errno();
    let jb = setopt(b, IPPROTO_IP, libc::IP_ADD_MEMBERSHIP, &mb); let ejb = errno();
    let pk = seti(a, IPPROTO_IP, libc::IP_PKTINFO, 1); let epk = errno();
    let err: Option<String> = 'out: {
        if ba != 0 || bb != 0 { break 'out Some(format!("bind 0.0.0.0:5353 twice with SO_REUSEADDR: {} / {}", if ba != 0 { strerror(ea) } else { "ok".into() }, if bb != 0 { strerror(eb) } else { "ok".into() })); }
        if ja != 0 { break 'out Some(format!("IP_ADD_MEMBERSHIP (ip_mreq): {}", strerror(eja))); }
        if jb != 0 { break 'out Some(format!("IP_ADD_MEMBERSHIP (ip_mreqn): {}", strerror(ejb))); }
        if pk != 0 { break 'out Some(format!("IP_PKTINFO: {}", strerror(epk))); }
        if !peer_igmp_state(grp, "JOINED", 4000) { break 'out Some("the peer saw no IGMP membership report for 224.0.0.251".into()); }
        let cmd = format!("MCAST {grp} 5353 3");
        let Some(r) = peer_ctl(&cmd) else { break 'out Some("no reply to MCAST".into()); };
        if !r.starts_with("OK") { break 'out Some(format!("MCAST refused: '{}'", r)); }
        let (want_grp, want_local) = (pton(grp), pton(pc_local()));
        for i in 0..3 {
            let exp = format!("mdns-{i}");
            let mut g = [0u8; 64];
            let mut src: sockaddr_in = zeroed();
            let (x, pi, have) = peer_recv_pktinfo(a, &mut g[..63], 3000, &mut src);
            if x < 0 { break 'out Some(format!("socket A (ip_mreq) never got '{}'", exp)); }
            g[x as usize] = 0;
            if cs(&g) != exp || src.sin_addr.s_addr != pton(pc_peer()) || port_of(&src) != 5353 {
                break 'out Some(format!("socket A got '{}' from {}:{}, want '{}' from {}:5353", cs(&g), ntoa(src.sin_addr.s_addr), port_of(&src), exp, pc_peer()));
            }
            if !have { break 'out Some("socket A: no IP_PKTINFO cmsg".into()); }
            if pi.ipi_addr.s_addr != want_grp || pi.ipi_spec_dst.s_addr != want_local || pi.ipi_ifindex <= 1 {
                break 'out Some(format!("IP_PKTINFO addr {} spec_dst {} ifindex {} (want {}, {}, > 1)", ntoa(pi.ipi_addr.s_addr), ntoa(pi.ipi_spec_dst.s_addr), pi.ipi_ifindex, grp, pc_local()));
            }
            let x = peer_recv_from(b, &mut g[..63], 0, 3000, Some(&mut src));
            if x < 0 { break 'out Some(format!("socket B (ip_mreqn) never got '{}'", exp)); }
            g[x as usize] = 0;
            if cs(&g) != exp { break 'out Some(format!("socket B got '{}', want '{}'", cs(&g), exp)); }
        }
        // Leave on both: the peer sees the leave; further multicast is not sent or not received.
        if setopt(a, IPPROTO_IP, libc::IP_DROP_MEMBERSHIP, &ma) != 0 { break 'out Some(format!("IP_DROP_MEMBERSHIP (ip_mreq): {}", strerror(errno()))); }
        if setopt(b, IPPROTO_IP, libc::IP_DROP_MEMBERSHIP, &mb) != 0 { break 'out Some(format!("IP_DROP_MEMBERSHIP (ip_mreqn): {}", strerror(errno()))); }
        if !peer_igmp_state(grp, "LEFT", 2000) { break 'out Some("the peer saw no IGMP leave within 2 s".into()); }
        drain(a); drain(b);
        let Some(r) = peer_ctl(&cmd) else { break 'out Some("no reply to the second MCAST".into()); };
        if !r.starts_with("NOJOIN") {
            let mut g = [0u8; 64];
            if peer_recv_from(a, &mut g, 0, 1500, None) >= 0 || peer_recv_from(b, &mut g, 0, 1500, None) >= 0 {
                break 'out Some("multicast still delivered after IP_DROP_MEMBERSHIP".into());
            }
        }
        None
    };
    close(a); close(b);
    match err { Some(e) => fail!(n, "{}", e), None => pass(n) }
}

// ── ICMP errors ──────────────────────────────────────────────────────────────

fn k_text(k: isize, e: i32) -> String { if k < 0 { strerror(e) } else { String::new() } }

fn peer_refused() {
    let n = "peer_refused";
    if skipped(n) { return; }
    peer_begin("peer_refused");
    let to = sin4(pc_peer(), 9);
    let c = socket(AF_INET, SOCK_DGRAM, 0);
    if c < 0 { fail!(n, "socket: {}", strerror(errno())); return; }
    let mut b = [0u8; 16];
    let err: Option<String> = 'out: {
        if connect_in(c, &to) < 0 { break 'out Some(format!("connect: {}", strerror(errno()))); }
        if send(c, b"x", 0) != 1 { break 'out Some(format!("send: {}", strerror(errno()))); }
        let t0 = now_ms();
        let k = peer_recv_ms(c, &mut b, 2000);
        let e = errno();
        if k >= 0 || e != ECONNREFUSED {
            break 'out Some(format!("blocking recv after ICMP port unreachable: {} {} after {} ms (want ECONNREFUSED)", k, k_text(k, e), now_ms() - t0));
        }
        let k = peer_recv_ms(c, &mut b, 600);
        let e = errno();
        if k >= 0 || e != EAGAIN { break 'out Some(format!("second recv: {} {} (want EAGAIN: the error is consumed)", k, k_text(k, e))); }
        if send(c, b"x", 0) != 1 { break 'out Some(format!("second send: {}", strerror(errno()))); }
        msleep(300);
        let ev = wait_ev(c, POLLIN, 1000);
        let so = geti(c, SOL_SOCKET, libc::SO_ERROR).1;
        let so2 = geti(c, SOL_SOCKET, libc::SO_ERROR).1;
        if ev & libc::POLLERR == 0 { break 'out Some(format!("poll revents {:#x} after the ICMP error, want POLLERR", ev)); }
        if so != ECONNREFUSED { break 'out Some(format!("SO_ERROR {} ({}), want ECONNREFUSED", so, strerror(so))); }
        if so2 != 0 { break 'out Some(format!("second SO_ERROR {} ({}), want 0", so2, strerror(so2))); }
        // Unconnected: Linux ignores ICMP errors without IP_RECVERR.
        let u = socket(AF_INET, SOCK_DGRAM, 0);
        let s = send_to(u, b"y", &to);
        let se = errno();
        let k = peer_recv_ms(u, &mut b, 1000);
        let e = errno();
        let uev = wait_ev(u, POLLIN, 0);
        let uso = geti(u, SOL_SOCKET, libc::SO_ERROR).1;
        close(u);
        if s != 1 { Some(format!("unconnected sendto: {} {}", s, strerror(se))) }
        else if k >= 0 || e != EAGAIN { Some(format!("unconnected recv: {} {} (want a timeout, no error)", k, k_text(k, e))) }
        else if uev & libc::POLLERR != 0 || uso != 0 { Some(format!("unconnected socket saw the ICMP error (revents {:#x} SO_ERROR {})", uev, uso)) }
        else { None }
    };
    close(c);
    match err { Some(e) => fail!(n, "{}", e), None => pass(n) }
}

fn peer_tcp_icmp() {
    let n = "peer_tcp_icmp";
    if skipped(n) { return; }
    peer_begin("peer_tcp_icmp");
    let t = [(81u16, EHOSTUNREACH, "EHOSTUNREACH"), (82, ECONNREFUSED, "ECONNREFUSED")];
    let mut err: Option<String> = None;
    for (port, want, what) in t {
        if err.is_some() { break; }
        let to = sin4(pc_peer(), port);
        let c = socket(AF_INET, libc::SOCK_STREAM, 0);
        let tv = libc::timeval { tv_sec: 3, tv_usec: 0 };
        setopt(c, SOL_SOCKET, libc::SO_SNDTIMEO, &tv);
        let t0 = now_ms();
        let rc = connect_in(c, &to);
        let e = errno();
        let dt = now_ms() - t0;
        close(c);
        if rc == 0 { err = Some(format!("connect to {}:{} succeeded", pc_peer(), port)); }
        else if e != want { err = Some(format!("connect to :{}: {} after {} ms, want {}", port, strerror(e), dt, what)); }
        else if dt > 3000 { err = Some(format!("connect to :{} took {} ms (> 3 s)", port, dt)); }
    }
    if err.is_none() {
        let to = sin4(pc_peer(), 83);
        let c = socket(AF_INET, libc::SOCK_STREAM | libc::SOCK_NONBLOCK, 0);
        let rc = connect_in(c, &to);
        let e = errno();
        if rc == 0 || e != libc::EINPROGRESS { err = Some(format!("non-blocking connect to :83: {} {} (want EINPROGRESS)", rc, strerror(e))); }
        else {
            let ev = wait_ev(c, libc::POLLOUT, 3000);
            let so = geti(c, SOL_SOCKET, libc::SO_ERROR).1;
            if ev & (libc::POLLOUT | libc::POLLERR) == 0 { err = Some("non-blocking connect to :83: no POLLOUT/POLLERR in 3 s".into()); }
            else if so != EHOSTUNREACH { err = Some(format!("non-blocking connect to :83: SO_ERROR {} ({}), want EHOSTUNREACH (revents {:#x})", so, strerror(so), ev)); }
        }
        close(c);
    }
    match err { Some(e) => fail!(n, "{}", e), None => pass(n) }
}

// ── broadcast ────────────────────────────────────────────────────────────────

fn peer_bcast() {
    let n = "peer_bcast";
    if skipped(n) { return; }
    peer_begin("peer_bcast");
    let q = 20123u16;
    let s = socket(AF_INET, SOCK_DGRAM, 0);
    let r = socket(AF_INET, SOCK_DGRAM, 0);
    if s < 0 || r < 0 { fail!(n, "socket: {}", strerror(errno())); return; }
    seti(s, SOL_SOCKET, SO_REUSEADDR, 1);
    seti(r, SOL_SOCKET, SO_REUSEADDR, 1);
    let any = sin4("0.0.0.0", q);
    let bs = bind_in(s, &any); let es = errno();
    let br = bind_in(r, &any); let er = errno();
    let (mut bufs, mut bufr) = ([0u8; 64], [0u8; 64]);
    let (b1, b2) = (sin4("10.9.0.255", 7), sin4("255.255.255.255", 7));
    let err: Option<String> = 'out: {
        if bs != 0 || br != 0 { break 'out Some(format!("bind 0.0.0.0:{} twice with SO_REUSEADDR: {} / {}", q, if bs != 0 { strerror(es) } else { "ok".into() }, if br != 0 { strerror(er) } else { "ok".into() })); }
        let x1 = send_to(s, b"nobcast", &b1); let e1 = errno();
        let x2 = send_to(s, b"nobcast", &b2); let e2 = errno();
        if x1 >= 0 || e1 != libc::EACCES { break 'out Some(format!("sendto 10.9.0.255 without SO_BROADCAST: {} {} (want EACCES)", x1, if x1 < 0 { strerror(e1) } else { "ok".into() })); }
        if x2 >= 0 || e2 != libc::EACCES { break 'out Some(format!("sendto 255.255.255.255 without SO_BROADCAST: {} {} (want EACCES)", x2, if x2 < 0 { strerror(e2) } else { "ok".into() })); }
        if seti(s, SOL_SOCKET, libc::SO_BROADCAST, 1) != 0 { break 'out Some(format!("SO_BROADCAST: {}", strerror(errno()))); }
        drain(s); drain(r);
        let x1 = send_to(s, b"bcast-echo", &b1);
        if x1 != 10 { break 'out Some(format!("sendto 10.9.0.255 with SO_BROADCAST: {} {}", x1, strerror(errno()))); }
        // Linux also loops our own broadcast back to local sockets: only the peer's echo counts.
        let pip = pton(pc_peer());
        let (mut fs, mut fr): (sockaddr_in, sockaddr_in) = (zeroed(), zeroed());
        let ks = peer_recv_from(s, &mut bufs, pip, 3000, Some(&mut fs));
        let kr = peer_recv_from(r, &mut bufr, pip, 3000, Some(&mut fr));
        let _ = fr;
        if ks < 0 { Some("socket S (sender) never got the peer's broadcast echo".into()) }
        else if kr < 0 { Some("socket R (second SO_REUSEADDR socket) never got the peer's broadcast echo".into()) }
        else if ks != 10 || kr != 10 || &bufs[..10] != b"bcast-echo" || &bufr[..10] != b"bcast-echo" { Some("the broadcast echo payload differs".into()) }
        else if port_of(&fs) != 7 { Some("the echo did not come from port 7".into()) }
        else { None }
    };
    close(s); close(r);
    match err { Some(e) => fail!(n, "{}", e), None => pass(n) }
}

// ── TOS / TTL ────────────────────────────────────────────────────────────────

fn peer_tos() {
    let n = "peer_tos";
    if skipped(n) { return; }
    peer_begin("peer_tos");
    let mut a = zeroed();
    let s = udp_bound("0.0.0.0", 0, Some(&mut a));
    if s < 0 { fail!(n, "socket: {}", strerror(errno())); return; }
    let r1 = seti(s, IPPROTO_IP, crate::sys::IP_RECVTOS, 1); let e1 = errno();
    let r2 = seti(s, IPPROTO_IP, libc::IP_RECVTTL, 1); let e2 = errno();
    let err: Option<String> = 'out: {
        if r1 != 0 || r2 != 0 { break 'out Some(format!("IP_RECVTOS {} IP_RECVTTL {}", if r1 != 0 { strerror(e1) } else { "ok".into() }, if r2 != 0 { strerror(e2) } else { "ok".into() })); }
        let cmd = format!("TOS {} 184 77", port_of(&a));
        if peer_ctl(&cmd).is_none() { break 'out Some("no reply to TOS".into()); }
        if wait_ev(s, POLLIN, 3000) & POLLIN == 0 { break 'out Some("the TOS datagram never arrived".into()); }
        let mut g = [0u8; 16];
        let mut cb = [0u64; 16];
        let mut iov = libc::iovec { iov_base: g.as_mut_ptr().cast(), iov_len: g.len() };
        let mut m: libc::msghdr = zeroed();
        m.msg_iov = &mut iov; m.msg_iovlen = 1;
        m.msg_control = cb.as_mut_ptr().cast(); m.msg_controllen = 128;
        let k = unsafe { libc::recvmsg(s, &mut m, MSG_DONTWAIT) };
        if k != 3 || &g[..3] != b"tos" { break 'out Some(format!("recvmsg: {} bytes, want 'tos'", k)); }
        let (mut tos, mut ttl, mut tos_len) = (-1i32, -1i32, 0usize);
        unsafe {
            let mut c = libc::CMSG_FIRSTHDR(&m);
            while !c.is_null() {
                if (*c).cmsg_level == IPPROTO_IP {
                    if (*c).cmsg_type == libc::IP_TOS { tos_len = (*c).cmsg_len as usize - libc::CMSG_LEN(0) as usize; tos = *libc::CMSG_DATA(c) as i32; }
                    else if (*c).cmsg_type == libc::IP_TTL && (*c).cmsg_len as usize >= libc::CMSG_LEN(4) as usize { ttl = std::ptr::read_unaligned(libc::CMSG_DATA(c).cast::<i32>()); }
                }
                c = libc::CMSG_NXTHDR(&m, c);
            }
        }
        if tos != 184 { Some(format!("IP_TOS cmsg {} (data {} bytes), want 184 in 1 byte", tos, tos_len)) }
        else if tos_len != 1 { Some(format!("IP_TOS cmsg has {} data bytes, want 1", tos_len)) }
        else if ttl != 77 { Some(format!("IP_TTL cmsg {}, want 77", ttl)) }
        else { None }
    };
    close(s);
    match err { Some(e) => fail!(n, "{}", e), None => pass(n) }
}

/// IP_MTU_DISCOVER on the wire: DONT and WANT datagrams leave with DF clear (the stack may fragment them), DO and
/// PROBE with DF set (Linux ip_dont_fragment / ip_sk_ignore_df). The peer reports the DF bit of the last datagram it
/// saw from a source port.
fn peer_df() {
    let n = "peer_df";
    if skipped(n) { return; }
    peer_begin("peer_df");
    let nm = ["DONT", "WANT", "DO", "PROBE"];
    let echo = sin4(pc_peer(), 7);
    let mut why = String::new();
    for mode in 0..4 {
        if !why.is_empty() { break; }
        let mut a = zeroed();
        let s = udp_bound("0.0.0.0", 0, Some(&mut a));
        if s < 0 { why = format!("socket: {}", strerror(errno())); break; }
        if seti(s, IPPROTO_IP, IP_MTU_DISCOVER, mode) != 0 { why = format!("{}: {}", nm[mode as usize], strerror(errno())); }
        else if send_to(s, b"df", &echo) != 2 { why = format!("{}: send {}", nm[mode as usize], strerror(errno())); }
        else if wait_ev(s, POLLIN, 3000) & POLLIN == 0 { why = format!("{}: no echo", nm[mode as usize]); }
        else {
            let cmd = format!("DFQ {}", port_of(&a));
            let want = (mode >= 2) as i32;
            match peer_ctl(&cmd) {
                None => why = format!("{}: no DFQ reply", nm[mode as usize]),
                Some(rep) => {
                    let v = rep.get(3..).map_or(0, |t| { let t = t.trim_start(); let e = t.char_indices().find(|&(i, c)| !(c.is_ascii_digit() || (i == 0 && c == '-'))).map_or(t.len(), |(i, _)| i); t[..e].parse::<i32>().unwrap_or(0) });
                    if !rep.starts_with("DF ") || v != want { why = format!("IP_PMTUDISC_{} left with DF={} (want {})", nm[mode as usize], rep, want); }
                }
            }
        }
        close(s);
    }
    if !why.is_empty() { fail!(n, "{}", why); } else { pass(n); }
}

// ── weak host ────────────────────────────────────────────────────────────────

fn peer_weakhost() {
    let n = "peer_weakhost";
    if skipped(n) { return; }
    peer_begin("peer_weakhost");
    // The other interface's address: what a flow to the default route uses.
    let c = socket(AF_INET, SOCK_DGRAM, 0);
    let cr = connect_in(c, &sin4("192.0.2.1", 9));
    let me = if cr != 0 { zeroed() } else { sockname(c) };
    close(c);
    if cr != 0 || me.sin_addr.s_addr == 0 || me.sin_addr.s_addr == pton(pc_local()) {
        skip(n, "no second interface address");
        return;
    }
    let other = ntoa(me.sin_addr.s_addr);
    let mut a = zeroed();
    let s = udp_bound("0.0.0.0", 0, Some(&mut a));
    if s < 0 { fail!(n, "socket: {}", strerror(errno())); return; }
    seti(s, IPPROTO_IP, libc::IP_PKTINFO, 1);
    let err: Option<String> = 'out: {
        let cmd = format!("WEAK {} {}", other, port_of(&a));
        match peer_ctl(&cmd) { Some(r) if r.starts_with("OK") => {} _ => break 'out Some("no OK to WEAK (old peer?)".into()) }
        let mut b = [0u8; 16];
        let mut src: sockaddr_in = zeroed();
        let (k, pi, have) = peer_recv_pktinfo(s, &mut b, 3000, &mut src);
        if k < 0 { Some(format!("the datagram to {} (sent on the peer link) never arrived", other)) }
        else if k != 4 || &b[..4] != b"weak" { Some(format!("got {} bytes, want 'weak'", k)) }
        else if src.sin_addr.s_addr != pton(pc_peer()) { Some(format!("from {}, want {}", ntoa(src.sin_addr.s_addr), pc_peer())) }
        else if !have || pi.ipi_addr.s_addr != me.sin_addr.s_addr {
            Some(format!("IP_PKTINFO {}, want destination {}", if have { ntoa(pi.ipi_addr.s_addr) } else { "missing".into() }, other))
        } else { None }
    };
    close(s);
    match err { Some(e) => fail!(n, "{}", e), None => pass(n) }
}

/// `args`: "peer", the peer's address, ours, then -x NAME pairs. The exit status.
pub fn peer_main(args: &[String]) -> i32 {
    if args.len() < 3 { eprintln!("usage: udptest peer <peer_ip> <local_ip> [-x case]..."); return 2; }
    PEER.set(args[1].clone()).ok();
    LOCAL.set(args[2].clone()).ok();
    let mut sa: libc::sigaction = zeroed();
    sa.sa_sigaction = peer_alarm as *const () as usize;
    unsafe { libc::sigaction(libc::SIGALRM, &sa, std::ptr::null_mut()) };
    let mut i = 3;
    while i + 1 < args.len() {
        if args[i] == "-x" {
            i += 1;
            let mut s = SKIPS.lock().unwrap();
            if s.len() < 32 { s.push(args[i].clone()); }
        }
        i += 1;
    }
    println!("udptest peer: peer {} local {} uid {}", pc_peer(), pc_local(), euid());
    if peer_ctl("STATS").is_none() {
        fail!("peer_ctl", "no reply from the peer's control port {}:7000", pc_peer());
        let (p, f, s) = totals();
        println!("udptest peer: {p} passed, {f} failed, {s} skipped");
        return 1;
    }
    peer_frag_echo();
    peer_frag_rx();
    peer_tos();
    peer_df();
    peer_refused();
    peer_tcp_icmp();
    peer_bcast();
    peer_mdns();
    peer_weakhost();
    let (p, f, s) = totals();
    println!("udptest peer: {p} passed, {f} failed, {s} skipped");
    f.min(100) as i32
}
