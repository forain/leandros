//! /proc/net: routes, devices, sockets.

use std::fs::read_to_string;
use std::os::unix::net::UnixListener;

use crate::sys::*;

/// The default route as `route -n` reads it: Destination 0, flags UP|GATEWAY. (gateway, interface)
pub fn default_route() -> Option<(String, String)> {
    read_to_string("/proc/net/route").ok()?.lines().skip(1).find_map(|l| {
        let f: Vec<&str> = l.split_whitespace().collect();
        let hex = |i: usize| f.get(i).and_then(|x| u32::from_str_radix(x, 16).ok());
        if hex(1)? != 0 || hex(3)? & 3 != 3 { return None; }
        // the file holds the network-order word
        Some((std::net::Ipv4Addr::from(u32::from_be(hex(2)?)).to_string(), f[0].to_string()))
    })
}

pub fn first_nameserver() -> Option<String> {
    read_to_string("/etc/resolv.conf").ok()?.lines()
        .find_map(|l| Some(l.trim_start().strip_prefix("nameserver")?.split_whitespace().next()?.to_string()))
}

/// tx_packets of `ifname` from /proc/net/dev.
pub fn dev_tx_packets(ifname: &str) -> Option<i64> {
    let t = read_to_string("/proc/net/dev").ok()?;
    let (_, v) = t.lines().filter_map(|l| l.split_once(':')).find(|(n, _)| n.trim_start() == ifname)?;
    v.split_whitespace().nth(9)?.parse().ok()
}

/// Find a /proc/net/{tcp,udp} row: local 127.0.0.1:lport, remote port rport, state st. The row's uid or -1.
fn inet_row(file: &str, lport: u16, rport: u16, st: &str) -> i32 {
    let local = format!("0100007F:{lport:04X}");
    let rport = format!(":{rport:04X}");
    read_to_string(file).unwrap_or_default().lines().skip(1).find_map(|l| {
        let f: Vec<&str> = l.split_whitespace().collect();
        if *f.get(1)? != local || !f.get(2)?.ends_with(&rport) || *f.get(3)? != st { return None; }
        f.get(7)?.parse().ok()
    }).unwrap_or(-1)
}

pub fn route(r: Option<&(String, String)>) {
    const N: &str = "proc_net_route";
    match r {
        None => fail(N, "no UP|GATEWAY default route in /proc/net/route"),
        Some((gw, ifn)) => { println!("{N}: default via {gw} dev {ifn}"); pass(N); }
    }
}

pub fn dev(ifn: &str, before: Option<i64>) {
    const N: &str = "proc_net_dev";
    if ifn.is_empty() { return skip(N, "(no default route)"); }
    let (Some(before), Some(after)) = (before, dev_tx_packets(ifn)) else { return fail(N, format!("{ifn} not in /proc/net/dev")) };
    if after <= before { return fail(N, format!("{ifn} tx_packets {before} -> {after} across the ICMP cases")); }
    println!("{N}: {ifn} tx_packets {before} -> {after}");
    pass(N);
}

pub fn tcp() {
    const N: &str = "proc_net_tcp";
    let l = match listen_on("127.0.0.1") { Ok(l) => l, Err(e) => return fail(N, format!("listener: {e}")) };
    let (port, me) = (l.local_port(), euid());
    let u = inet_row("/proc/net/tcp", port, 0, "0A");
    if u != me { return fail(N, format!("listener 127.0.0.1:{port} st 0A: uid {u} (want {me})")); }
    let c = match Sock::tcp() { Ok(c) => c, Err(e) => return fail(N, format!("connect: {}", strerror(e))) };
    if c.connect(&sin4("127.0.0.1", port)) < 0 { return fail(N, format!("connect: {}", last())); }
    l.poll(libc::POLLIN, 2000);
    let s = l.accept();
    let cport = c.local_port();
    // Established rows can lag the handshake by a stack poll: retry briefly.
    let (mut us, mut uc) = (-1, -1);
    for _ in 0..20 {
        us = inet_row("/proc/net/tcp", port, cport, "01");
        uc = inet_row("/proc/net/tcp", cport, port, "01");
        if us == me && uc == me { break; }
        sleep_ms(50);
    }
    if let Err(e) = s { return fail(N, format!("accept: {}", strerror(e))); }
    if us != me || uc != me { return fail(N, format!("established rows {port}<->{cport}: server uid {us}, client uid {uc} (want {me})")); }
    println!("{N}: listen 127.0.0.1:{port}, established {port}<->{cport}");
    pass(N);
}

pub fn udp() {
    const N: &str = "proc_net_udp";
    let u = match Sock::udp() { Ok(u) => u, Err(e) => return fail(N, format!("bind: {}", strerror(e))) };
    if u.bind(&sin4("127.0.0.1", 0)) < 0 { return fail(N, format!("bind: {}", last())); }
    let port = u.local_port();
    let uid = inet_row("/proc/net/udp", port, 0, "07");
    if uid != euid() { return fail(N, format!("127.0.0.1:{port} st 07: uid {uid} (want {})", euid())); }
    println!("{N}: 127.0.0.1:{port}");
    pass(N);
}

pub fn unix() {
    const N: &str = "proc_net_unix";
    let path = format!("/tmp/nettest-{}.sock", pid());
    let _ = std::fs::remove_file(&path);
    let l = match UnixListener::bind(&path) { Ok(l) => l, Err(e) => return fail(N, format!("listener: {e}")) };
    // Num RefCount Protocol Flags Type St Inode Path
    let found = read_to_string("/proc/net/unix").unwrap_or_default().lines().any(|r| {
        let f: Vec<&str> = r.split_whitespace().collect();
        f.len() == 8 && f[7] == path && u32::from_str_radix(f[3], 16).map_or(false, |x| x & 0x10000 != 0)
            && u32::from_str_radix(f[4], 16) == Ok(1)
    });
    if found { println!("{N}: {path} listening"); pass(N); } else { fail(N, format!("{path} not listed as a listening stream socket")); }
    drop(l);
    let _ = std::fs::remove_file(&path);
}
