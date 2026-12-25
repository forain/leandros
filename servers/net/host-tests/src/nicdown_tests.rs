//! Connections on a network card that is set down still reach their time limits (servers/net/src/nicdown.rs).

use smoltcp::iface::{Config, Interface, SocketHandle, SocketSet};
use smoltcp::phy::{Loopback, Medium};
use smoltcp::socket::{dhcpv4, tcp};
use smoltcp::time::{Duration, Instant};
use smoltcp::wire::{EthernetAddress, HardwareAddress, IpAddress, IpCidr};

use crate::nicdown;

/// A stack with a DHCP client and a connection attempt, whose card goes down (with or without its address).
fn stack(keep_addr: bool) -> (Interface, SocketSet<'static>, SocketHandle) {
    let cfg = Config::new(HardwareAddress::Ethernet(EthernetAddress([2, 0, 0, 0, 0, 9])));
    let mut i = Interface::new(cfg, &mut Loopback::new(Medium::Ethernet), Instant::from_millis(0));
    i.update_ip_addrs(|a| { let _ = a.push(IpCidr::new(IpAddress::v4(192, 0, 2, 9), 24)); });
    i.set_tcp_limits(Some(Duration::from_secs(3)), Some(Duration::from_secs(10)));
    let mut set = SocketSet::new(vec![]);
    set.add(dhcpv4::Socket::new());
    let buf = || tcp::SocketBuffer::new(vec![0; 4096]);
    let h = set.add(tcp::Socket::new(buf(), buf()));
    set.get_mut::<tcp::Socket>(h).connect(i.context(), (IpAddress::v4(192, 0, 2, 1), 80), 40000).unwrap();
    if !keep_addr { i.update_ip_addrs(|a| a.clear()); }
    (i, set, h)
}

/// Runs passes as the daemon does until `end` ms; returns how many, and when the connection was given up.
fn run(i: &mut Interface, set: &mut SocketSet<'static>, h: SocketHandle, end: i64) -> (u32, Option<i64>) {
    let (mut ms, mut n, mut gone) = (0, 0, None);
    while ms < end {
        nicdown::pass(i, set, Instant::from_millis(ms));
        n += 1;
        if gone.is_none() && set.get::<tcp::Socket>(h).state() == tcp::State::Closed { gone = Some(ms); }
        let d = nicdown::next(i, set, Instant::from_millis(ms)).map_or(1000, |d| d.total_millis() as i64);
        assert!(d >= 100, "a pass at once");
        ms += d.min(1000);
    }
    (n, gone)
}

#[test]
fn an_attempt_ends_while_the_card_is_down() {
    for keep in [true, false] {
        let (mut i, mut set, h) = stack(keep);
        let (n, gone) = run(&mut i, &mut set, h, 20_000);
        let at = gone.expect("the attempt never ended");
        assert!((3_000..=7_000).contains(&at), "ended at {at} ms (address kept: {keep})");
        assert!(n < 200, "{n} passes in 20 s");
    }
}
