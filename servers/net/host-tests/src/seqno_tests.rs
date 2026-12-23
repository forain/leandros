//! Initial TCP sequence numbers, as a peer sees them on the wire.
use smoltcp::iface::{Config, Interface, SocketSet};
use std::collections::VecDeque;
use smoltcp::phy::{Device, DeviceCapabilities, Medium, RxToken, TxToken};
use smoltcp::seqno::initial;
use smoltcp::socket::tcp;
use smoltcp::time::Instant;
use smoltcp::wire::{EthernetAddress, HardwareAddress, IpAddress, IpCidr, IpEndpoint};

fn ep(last: u8, port: u16) -> IpEndpoint { IpEndpoint::new(IpAddress::v4(10, 0, 0, last), port) }
fn ep6(last: u16, port: u16) -> IpEndpoint { IpEndpoint::new(IpAddress::v6(0xfd00, 0, 0, 0, 0, 0, 0, last), port) }

/// The key is global: held by whoever changes it and by whoever needs it to stay (a SYN cookie that comes back).
pub(crate) fn key_lock() -> std::sync::MutexGuard<'static, ()> {
    static KEY: std::sync::Mutex<()> = std::sync::Mutex::new(());
    KEY.lock().unwrap_or_else(|e| e.into_inner())
}

/// Everything that depends on the key's value is one test.
#[test]
fn numbers_depend_on_key_endpoints_and_clock() {
    let _key = key_lock();
    let at = |us| Instant::from_micros(us);
    let diff = |a: smoltcp::wire::TcpSeqNumber, b: smoltcp::wire::TcpSeqNumber| a.0.wrapping_sub(b.0);
    smoltcp::seqno::set_key([1, 2]);
    for (l, r, r2) in [(ep(1, 80), ep(2, 4000), ep(3, 4000)), (ep6(1, 80), ep6(2, 4000), ep6(3, 4000))] {
        let a = initial(0, l, r, at(5_000_000));
        // The same endpoints: the clock alone, 15.625 steps in a microsecond.
        assert_eq!(diff(initial(0, l, r, at(5_000_064)), a), 1000);
        assert_eq!(diff(initial(0, l, r, at(6_000_000)), a), 15_625_000);
        // Another port, another address, the ends exchanged: no fixed distance.
        let others = [initial(0, l, IpEndpoint::new(r.addr, 4001), at(5_000_000)), initial(0, l, r2, at(5_000_000)), initial(0, r, l, at(5_000_000))];
        for o in others { assert!(diff(o, a).unsigned_abs() > 1 << 12, "{o:?} {a:?}"); }
        // The same endpoints in another network namespace.
        assert!(diff(initial(7, l, r, at(5_000_000)), a).unsigned_abs() > 1 << 12);
        let d1 = diff(others[0], a);
        smoltcp::seqno::set_key([1, 3]);
        let b = initial(0, l, r, at(5_000_000));
        assert_ne!(a, b);
        assert_ne!(diff(initial(0, l, IpEndpoint::new(r.addr, 4001), at(5_000_000)), b), d1);
        smoltcp::seqno::set_key([1, 2]);
        assert_eq!(initial(0, l, r, at(5_000_000)), a);
    }

    // Both ends of real connections use it: the numbers in the SYN and the
    // SYN-ACK are those of the endpoints, whatever the generator's seed.
    let mut dev = Wire::default();
    let mut cfg = Config::new(HardwareAddress::Ethernet(EthernetAddress([2, 0, 0, 0, 0, 1])));
    cfg.random_seed = 1;
    let mut i = Interface::new(cfg, &mut dev, Instant::ZERO);
    i.update_ip_addrs(|a| { a.push(IpCidr::new(IpAddress::v4(10, 0, 0, 1), 24)).unwrap(); });
    let mut set = SocketSet::new(vec![]);
    let mk = || tcp::Socket::new(tcp::SocketBuffer::new(vec![0; 1024]), tcp::SocketBuffer::new(vec![0; 1024]));
    let (srv, cli) = (set.add(mk()), set.add(mk()));
    set.get_mut::<tcp::Socket>(srv).listen(80).unwrap();
    let now = at(7_000_000);
    i.poll(now, &mut dev, &mut set);
    set.get_mut::<tcp::Socket>(cli).connect(i.context(), ep(1, 80), 5000).unwrap();
    for _ in 0..12 { i.poll(now, &mut dev, &mut set); }
    assert!(set.get_mut::<tcp::Socket>(cli).may_send() && set.get_mut::<tcp::Socket>(srv).may_send());
    assert_eq!(dev.syns, [(5000, initial(0, ep(1, 5000), ep(1, 80), now).0 as u32), (80, initial(0, ep(1, 80), ep(1, 5000), now).0 as u32)]);
}

/// A loopback wire that notes (source port, sequence number) of each SYN.
#[derive(Default)]
struct Wire { q: VecDeque<Vec<u8>>, syns: Vec<(u16, u32)> }
struct Rx(Vec<u8>);
struct Tx<'a>(&'a mut Wire);
impl RxToken for Rx {
    fn consume<R, F: FnOnce(&mut [u8]) -> R>(mut self, f: F) -> R { f(&mut self.0) }
}
impl TxToken for Tx<'_> {
    fn consume<R, F: FnOnce(&mut [u8]) -> R>(self, len: usize, f: F) -> R {
        let mut b = vec![0; len];
        let r = f(&mut b);
        if b.len() >= 54 && b[12..14] == [8, 0] && b[23] == 6 && b[47] & 2 != 0 {
            self.0.syns.push((u16::from_be_bytes([b[34], b[35]]), u32::from_be_bytes([b[38], b[39], b[40], b[41]])));
        }
        self.0.q.push_back(b);
        r
    }
}
impl Device for Wire {
    type RxToken<'a> = Rx;
    type TxToken<'a> = Tx<'a>;
    fn receive(&mut self, _: Instant) -> Option<(Rx, Tx<'_>)> { let f = self.q.pop_front()?; Some((Rx(f), Tx(self))) }
    fn transmit(&mut self, _: Instant) -> Option<Tx<'_>> { Some(Tx(self)) }
    fn capabilities(&self) -> DeviceCapabilities {
        let mut c = DeviceCapabilities::default();
        c.medium = Medium::Ethernet;
        c.max_transmission_unit = 1514;
        c
    }
}
