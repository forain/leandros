//! udptest — UDP (and the ICMP / TCP-listener edges next to it) through the net server, with the results Linux gives.
//! The same program builds for a Linux host (`cargo run -p udptest`, in `userland/`) and for LeandrOS.
//!
//!   udptest [-x NAME]...      skip case NAME
//!   udptest [-o PREFIX]       run only the cases whose name starts with PREFIX
//!   udptest [-n N]            run udp_pmtud_want_frag N times
//!   udptest bench             the time of a datagram over loopback (bench.rs)
//!   udptest peer IP0 IP1      the cases against the frame-level peer of udppeertest.py (peer.rs)
//!
//! Everything runs over 127.0.0.1 except the cases that need a default route (/proc/net/route); they are skipped
//! without one. The cases are described at their functions.
//!
//! Output: "<name>: PASS|FAIL ...|SKIP ..." per case and a summary "udptest: N passed, M failed, K skipped". Exit
//! status = failures (capped).

macro_rules! fail { ($n:expr, $($a:tt)*) => { $crate::sys::fail_($n, format_args!($($a)*)) } }

mod anytag;
mod base;
mod bench;
mod igmp3;
mod mcastsrc;
mod mld2;
mod netabi;
mod peer;
mod pmtud2;
mod recverr;
mod sotimeo;
mod sys;
mod udp2;

use sys::*;

fn main() {
    // std ignores SIGPIPE; a case that wants EPIPE sends with MSG_NOSIGNAL, the others want it ignored as well.
    unsafe { libc::signal(libc::SIGPIPE, libc::SIG_IGN); }
    let all: Vec<String> = std::env::args().skip(1).collect();
    if all.first().map(|s| s.as_str()) == Some("bench") { std::process::exit(bench::main()); }
    if all.first().map(|s| s.as_str()) == Some("peer") { std::process::exit(peer::peer_main(&all)); }
    let mut args = all.into_iter();
    while let Some(a) = args.next() {
        let Some((o, rest)) = a.strip_prefix('-').and_then(|a| Some((a.chars().next()?, a.get(1..)?.to_string()))) else { break };
        let usage = || -> ! { eprintln!("usage: udptest [-x case]... [-o prefix] [-n repeats of udp_pmtud_want_frag]"); std::process::exit(2) };
        if !"xon".contains(o) { usage(); }
        let v = if rest.is_empty() { args.next().unwrap_or_else(|| usage()) } else { rest };
        match o {
            'x' => { let mut s = SKIPS.lock().unwrap(); if s.len() < 32 { s.push(v); } }
            'o' => *ONLY.lock().unwrap() = Some(v),
            _ => REPEAT_N.store(v.parse().unwrap_or(0), std::sync::atomic::Ordering::Relaxed),
        }
    }
    println!("udptest: uid {}", euid());
    base::udp_et_edges();
    base::icmp_et_edges();
    base::listen_et_edges();
    base::udp_connect_filter();
    base::udp_send_unconnected();
    base::udp_peek_trunc();
    base::udp_zero_len();
    base::udp_fionread();
    base::udp_nonblock();
    base::udp_getsockname();
    base::udp_bind_conflict();
    base::tcp_bind_conflict();
    base::udp_shutdown();
    base::udp_sockopts();
    base::udp_burst();
    base::udp_large();
    base::udp_huge();
    base::udp_pmtud();
    pmtud2::udp_pmtud_notconn();
    pmtud2::udp_pmtud_netns();
    for _ in 0..REPEAT_N.load(std::sync::atomic::Ordering::Relaxed) { pmtud2::udp_pmtud_want_frag(); }
    pmtud2::tcp_pmtud_clamp();
    pmtud2::udp6_pmtud();
    pmtud2::udp6_pmtud_expiry();
    pmtud2::udp6_pmtud_want_frag();
    recverr::udp_recverr_refused();
    recverr::udp_recverr_recvvariants();
    recverr::udp_recverr_emsgsize();
    recverr::udp6_recverr_dstunreach();
    recverr::udp6_icmp6_refused_plain();
    base::udp_gso();
    base::udp_mmsg();
    base::udp_dup();
    base::udp_wildcard_connect();
    udp2::udp_icmp_refused();
    udp2::udp_mcast_loop();
    udp2::udp_mcast_ssm();
    mcastsrc::udp_mcast_msfilter();
    mcastsrc::udp_mcast_all();
    mcastsrc::udp_mcast_group_req();
    mcastsrc::udp6_mcast_req();
    mcastsrc::udp6_mcast_deliver();
    igmp3::igmp3_cases();
    mld2::mld2_cases();
    mcastsrc::udp_mcast_msfilter4();
    udp2::udp_broadcast();
    udp2::udp_reuse_unicast();
    udp2::udp_cmsgs();
    udp2::udp_gro();
    udp2::udp_disconnect_port();
    udp2::tcp_disconnect();
    anytag::udp_any_poll_tag();
    sotimeo::so_timeo_cases();
    netabi::netabi_cases();
    let (p, f, s) = totals();
    println!("udptest: {p} passed, {f} failed, {s} skipped");
    std::process::exit(f.min(100) as i32);
}
