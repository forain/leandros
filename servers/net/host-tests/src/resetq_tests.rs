//! Connections that end with a reset: it is sent, and until then they cost little.

use crate::{resetq, sockfree};
use smoltcp::iface::{Config, Interface, SocketHandle, SocketSet};
use smoltcp::phy::{Device, DeviceCapabilities, Medium, RxToken, TxToken};
use smoltcp::socket::tcp;
use smoltcp::time::Instant;
use smoltcp::wire::{HardwareAddress, IpAddress, IpCidr, IpEndpoint};
use std::collections::VecDeque;

/// Every frame comes back; while `full`, none can be sent.
#[derive(Default)]
struct Card { q: VecDeque<Vec<u8>>, full: bool }
struct Rx(Vec<u8>);
struct Tx<'a>(&'a mut VecDeque<Vec<u8>>);
impl RxToken for Rx { fn consume<R, F: FnOnce(&mut [u8]) -> R>(mut self, f: F) -> R { f(&mut self.0) } }
impl TxToken for Tx<'_> {
    fn consume<R, F: FnOnce(&mut [u8]) -> R>(self, len: usize, f: F) -> R { let mut b = vec![0; len]; let r = f(&mut b); self.0.push_back(b); r }
}
impl Device for Card {
    type RxToken<'a> = Rx;
    type TxToken<'a> = Tx<'a>;
    fn receive(&mut self, _: Instant) -> Option<(Rx, Tx<'_>)> {
        if self.full { return None; }
        let b = self.q.pop_front()?;
        Some((Rx(b), Tx(&mut self.q)))
    }
    fn transmit(&mut self, _: Instant) -> Option<Tx<'_>> { if self.full { None } else { Some(Tx(&mut self.q)) } }
    fn capabilities(&self) -> DeviceCapabilities {
        let mut c = DeviceCapabilities::default();
        c.medium = Medium::Ip;
        c.max_transmission_unit = 1500;
        c
    }
}

const ME: IpAddress = IpAddress::v4(127, 0, 0, 1);
const CAP: usize = 4096;

/// What `NetStack` does with its sockets.
struct Net { iface: Interface, card: Card, set: SocketSet<'static>, dead: Vec<SocketHandle>, resets: resetq::ResetQ, ms: i64 }

impl Net {
    fn new() -> Net {
        let mut card = Card::default();
        let mut iface = Interface::new(Config::new(HardwareAddress::Ip), &mut card, Instant::from_millis(0));
        iface.update_ip_addrs(|a| a.push(IpCidr::new(ME, 8)).unwrap());
        Net { iface, card, set: SocketSet::new(vec![]), dead: vec![], resets: resetq::ResetQ::new(), ms: 0 }
    }
    fn tick(&self) -> u64 { self.ms as u64 / 10 }
    fn poll(&mut self) {
        self.ms += 1;
        self.iface.poll(Instant::from_millis(self.ms), &mut self.card, &mut self.set);
        let now = self.tick();
        let (set, dead) = (&mut self.set, &mut self.dead);
        self.resets.polled(now, |h, give_up| {
            let end = give_up || resetq::sent(set, h);
            if end { sockfree::remove(set, dead, h); }
            end
        });
        self.resets.reserve(self.set.slot_count());
    }
    fn sock(&mut self) -> SocketHandle {
        self.set.add(tcp::Socket::new(tcp::SocketBuffer::new(vec![0; CAP]), tcp::SocketBuffer::new(vec![0; CAP])))
    }
    fn connect(&mut self, port: u16) -> SocketHandle {
        let c = self.sock();
        self.set.get_mut::<tcp::Socket>(c).connect(self.iface.context(), IpEndpoint::new(ME, port), IpEndpoint::new(ME, port + 20_000)).unwrap();
        c
    }
    /// A connection: the connecting and the accepting end.
    fn pair(&mut self, port: u16) -> (SocketHandle, SocketHandle) {
        let s = self.sock();
        self.set.get_mut::<tcp::Socket>(s).listen(port).unwrap();
        let c = self.connect(port);
        for _ in 0..5 { self.poll(); }
        assert_eq!((self.state(c), self.state(s)), (tcp::State::Established, tcp::State::Established));
        (c, s)
    }
    fn state(&self, h: SocketHandle) -> tcp::State { self.set.get::<tcp::Socket>(h).state() }
    /// `NetStack::reset_socket`.
    fn reset(&mut self, h: SocketHandle) { self.reset_by(h, 0) }
    fn reset_by(&mut self, h: SocketHandle, uid: u32) {
        let sends = self.set.try_get_mut::<tcp::Socket>(h).is_some_and(resetq::abort);
        let now = self.tick();
        if !sends || !self.resets.push(h, now, uid) { sockfree::remove(&mut self.set, &mut self.dead, h); }
    }
    /// Bytes in the rings of all sockets, and how many sockets there are.
    fn cost(&self) -> (usize, usize) {
        self.set.iter().filter_map(|(h, _)| self.set.try_get::<tcp::Socket>(h))
            .fold((0, 0), |(b, n), t| (b + t.recv_capacity() + t.send_capacity(), n + 1))
    }
}

#[test]
fn the_peer_hears_of_it() {
    for (full, data) in [(false, false), (true, false), (false, true), (true, true)] {
        let mut n = Net::new();
        let (c, s) = n.pair(80);
        if data {
            // Both ways: unread at the end that resets, unread at its peer.
            n.set.get_mut::<tcp::Socket>(s).send_slice(&[1; 700]).unwrap();
            n.set.get_mut::<tcp::Socket>(c).send_slice(&[2; 300]).unwrap();
            for _ in 0..30 { n.poll(); }
            n.set.get_mut::<tcp::Socket>(c).send_slice(&[3; 300]).unwrap(); // not sent yet
        }
        n.card.full = full;
        n.reset(c);
        n.poll();
        if full {
            for _ in 0..500 { n.poll(); }
            assert!(n.set.contains(c), "it waits for the card");
            assert_eq!(n.state(s), tcp::State::Established);
            n.card.full = false;
        }
        for _ in 0..5 { n.poll(); }
        assert!(!n.set.contains(c) && n.resets.len() == 0, "{full} {data}");
        assert_eq!((n.state(s), n.set.get::<tcp::Socket>(s).error()), (tcp::State::Closed, 104), "{full} {data}");
    }
}

#[test]
fn no_answer_no_reset() {
    let mut n = Net::new();
    n.card.full = true;
    for i in 0..1000 {
        let c = n.connect(1000 + i);
        n.poll();
        assert_eq!(n.state(c), tcp::State::SynSent);
        n.reset(c);
        assert_eq!((n.cost(), n.resets.len()), ((0, 0), 0), "round {i}");
    }
}

/// Many at once, before any poll: every peer hears of it, and nothing stays.
#[test]
fn a_thousand_at_once() {
    let mut n = Net::new();
    let ends: Vec<_> = (0..1000).map(|i| n.pair(1000 + i)).collect();
    for &(c, _) in &ends { n.reset(c); }
    assert_eq!(n.resets.len(), 1000);
    for _ in 0..3 { n.poll(); }
    assert_eq!((n.resets.len(), n.cost().1), (0, 1000));
    for &(_, s) in &ends {
        assert_eq!((n.state(s), n.set.get::<tcp::Socket>(s).error()), (tcp::State::Closed, 104));
    }
}

/// A card that is full for a moment loses none of them.
#[test]
fn a_thousand_and_a_busy_card() {
    let mut n = Net::new();
    let ends: Vec<_> = (0..1000).map(|i| n.pair(1000 + i)).collect();
    n.card.full = true;
    for &(c, _) in &ends { n.reset(c); }
    for _ in 0..400 { n.poll(); }
    n.card.full = false;
    for _ in 0..3 { n.poll(); }
    assert_eq!(n.resets.len(), 0);
    for &(_, s) in &ends { assert_eq!(n.set.get::<tcp::Socket>(s).error(), 104); }
}

/// A thousand resets that cannot leave: sockets without buffers, a fixed
/// number of them after a moment, and none after the time is over.
#[test]
fn a_thousand_waiting() {
    let mut n = Net::new();
    let ends: Vec<_> = (0..1000).map(|i| n.pair(1000 + i)).collect();
    let (all, _) = n.cost();
    assert_eq!(all, 2000 * 2 * CAP);
    n.card.full = true;
    for (i, &(c, _)) in ends.iter().enumerate() {
        n.reset(c);
        assert_eq!(n.cost(), (all - (i + 1) * 2 * CAP, 2000));
    }
    n.poll();
    assert_eq!(n.resets.len(), 1000);
    n.ms += 600;
    n.poll();
    assert_eq!((n.resets.len(), n.cost().1), (resetq::MAX, 1000 + resetq::MAX));
    n.ms += 3_000;
    n.poll();
    assert_eq!((n.resets.len(), n.cost().1), (0, 1000));

    // The same, sent as they come: nothing stays.
    n.card.full = false;
    for &(_, s) in &ends { n.reset(s); for _ in 0..3 { n.poll(); } assert_eq!(n.resets.len(), 0); }
    assert_eq!(n.cost(), (0, 0));
}

/// One user's many resets that cannot leave don't push out another's older ones.
#[test]
fn each_user_keeps_some() {
    let mut n = Net::new();
    let ends: Vec<_> = (0..600).map(|i| n.pair(1000 + i)).collect();
    n.card.full = true;
    let few: Vec<_> = ends[..20].iter().map(|e| e.0).collect();
    for &h in &few { n.reset_by(h, 1000); }
    n.poll();
    n.ms += 100;
    for e in &ends[20..] { n.reset_by(e.0, 1001); }
    n.poll();
    n.ms += 600;
    n.poll();
    assert_eq!(n.resets.len(), resetq::MAX);
    assert!(few.iter().all(|&h| n.set.contains(h)));
    // The many lost their oldest.
    assert!(n.set.contains(ends[599].0) && !n.set.contains(ends[20].0));

    // Two with too many each: they share.
    let mut n = Net::new();
    let ends: Vec<_> = (0..600).map(|i| n.pair(1000 + i)).collect();
    n.card.full = true;
    for (i, e) in ends.iter().enumerate() { n.reset_by(e.0, if i < 300 { 1 } else { 2 }); }
    n.poll();
    n.ms += 600;
    n.poll();
    let kept = |r: core::ops::Range<usize>| ends[r].iter().filter(|e| n.set.contains(e.0)).count();
    assert_eq!((kept(0..300), kept(300..600)), (resetq::MAX / 2, resetq::MAX / 2));
}

/// A copy that is running keeps the buffers it points into.
#[test]
fn a_pinned_ring_stays() {
    let mut n = Net::new();
    let (c, _) = n.pair(80);
    let t = n.set.get_mut::<tcp::Socket>(c);
    let r = t.send_reserve(100);
    assert!(r.is_ok() && t.pins() == 1);
    assert!(resetq::abort(t));
    assert_eq!(t.send_capacity(), CAP);
}
