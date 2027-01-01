//! `listenq.rs` on a real smoltcp interface, against hand-made peers.
use std::collections::VecDeque;

use crate::listenq::*;
use smoltcp::iface::{Config, Interface, SocketHandle, SocketSet};
use smoltcp::phy::{Device, DeviceCapabilities, Medium, RxToken, TxToken};
use smoltcp::socket::tcp;
use smoltcp::time::Instant;
use smoltcp::wire::{EthernetAddress, HardwareAddress, IpAddress, IpCidr, IpListenEndpoint};

const ME: [u8; 6] = [2, 0, 0, 0, 0, 1];
const PEER: [u8; 6] = [2, 0, 0, 0, 0, 2];
const PORT: u16 = 22;
const SYN: u8 = 2;
const RST: u8 = 4;
const ACK: u8 = 16;

/// What the interface sends: ARP requests are answered at once, TCP is noted.
#[derive(Default)]
struct Wire { rx: VecDeque<Vec<u8>>, tcp: Vec<Seg> }
#[derive(Clone, Copy, Debug)]
struct Seg { to: u8, port: u16, flags: u8, seq: u32 }

struct Rx(Vec<u8>);
struct Tx<'a>(&'a mut Wire);
impl RxToken for Rx {
    fn consume<R, F: FnOnce(&mut [u8]) -> R>(mut self, f: F) -> R { f(&mut self.0) }
}
impl TxToken for Tx<'_> {
    fn consume<R, F: FnOnce(&mut [u8]) -> R>(self, len: usize, f: F) -> R {
        let mut b = vec![0; len];
        let r = f(&mut b);
        if b[12..14] == [8, 6] && b[21] == 1 {
            let mut a = b[..42].to_vec();
            a[0..6].copy_from_slice(&ME); a[6..12].copy_from_slice(&PEER);
            a[21] = 2;
            a[22..28].copy_from_slice(&PEER); a[28..32].copy_from_slice(&b[38..42]);
            a[32..38].copy_from_slice(&ME); a[38..42].copy_from_slice(&b[28..32]);
            self.0.rx.push_back(a);
        } else if b[12..14] == [8, 0] && b[23] == 6 {
            self.0.tcp.push(Seg { to: b[33], port: u16::from_be_bytes([b[36], b[37]]), flags: b[47],
                                  seq: u32::from_be_bytes([b[38], b[39], b[40], b[41]]) });
        }
        r
    }
}
impl Device for Wire {
    type RxToken<'a> = Rx;
    type TxToken<'a> = Tx<'a>;
    fn receive(&mut self, _: Instant) -> Option<(Rx, Tx<'_>)> { let f = self.rx.pop_front()?; Some((Rx(f), Tx(self))) }
    fn transmit(&mut self, _: Instant) -> Option<Tx<'_>> { Some(Tx(self)) }
    fn capabilities(&self) -> DeviceCapabilities {
        let mut c = DeviceCapabilities::default();
        c.medium = Medium::Ethernet;
        c.max_transmission_unit = 1514;
        c.checksum = smoltcp::phy::ChecksumCapabilities::ignored();
        c
    }
}

#[derive(Default)]
struct H { seq: u64, no_memory: bool, cookies: u32, grown: Vec<SocketHandle> }
impl Host for H {
    fn arm(&mut self, set: &mut SocketSet<'static>, l: &Listen) -> Option<SocketHandle> {
        if self.no_memory { return None; }
        let mut s = tcp::Socket::new(tcp::SocketBuffer::new(vec![0; 512]), tcp::SocketBuffer::new(vec![0; 512]));
        s.listen(l.ep).unwrap();
        Some(set.add(s))
    }
    fn next_seq(&mut self) -> u64 { self.seq += 1; self.seq }
    fn syncookies(&mut self) -> u32 { self.cookies }
    fn grow(&mut self, _: &mut SocketSet<'static>, _: u32, h: SocketHandle) { self.grown.push(h); }
    fn gone(&mut self, _: &Listen, _: SocketHandle, _: &SocketSet<'static>) {}
}

struct Srv { i: Interface, w: Wire, set: SocketSet<'static>, l: Listen, h: H, dead: Vec<SocketHandle>, ms: i64 }

impl Srv {
    fn new(backlog: usize) -> Srv { Srv::sharing(backlog, Default::default()) }
    /// One more stack of the listener whose completed connections `total` counts.
    fn sharing(backlog: usize, total: std::sync::Arc<std::sync::atomic::AtomicUsize>) -> Srv {
        let mut w = Wire::default();
        let mut i = Interface::new(Config::new(HardwareAddress::Ethernet(EthernetAddress(ME))), &mut w, Instant::ZERO);
        i.update_ip_addrs(|a| { a.push(IpCidr::new(IpAddress::v4(10, 0, 0, 1), 24)).unwrap(); });
        let ep = IpListenEndpoint { addr: None, port: PORT };
        assert!(i.add_listening(ep, None));
        let l = Listen { lid: 1, ep, fam: None, share: Share::new(total), backlog, arm: None, queue: Vec::new(), seq: 0, cookies: true, cookies_until: 0 };
        let mut s = Srv { i, w, set: SocketSet::new(vec![]), l, h: H::default(), dead: Vec::new(), ms: 1000 };
        s.maintain();
        s
    }
    fn maintain(&mut self) -> bool { maintain_one(&mut self.set, &mut self.dead, &mut self.l, self.ms as u64 * 1_000_000, &mut self.h) }
    /// The daemon's pass: poll and maintain, one frame at a time (`SynGate`).
    fn pass(&mut self) -> bool {
        let mut moved = false;
        for _ in 0..3 {
            self.i.poll(Instant::from_millis(self.ms), &mut self.w, &mut self.set);
            moved |= self.maintain();
        }
        moved
    }
    /// A segment from 10.0.0.`from`:`port`; the segments sent since.
    fn seg(&mut self, from: u8, port: u16, flags: u8, seq: u32, ack: u32) -> Vec<Seg> {
        let mut f = vec![0u8; 54];
        f[0..6].copy_from_slice(&ME); f[6..12].copy_from_slice(&PEER); f[12] = 8;
        f[14] = 0x45; f[17] = 40; f[22] = 64; f[23] = 6;
        f[26..30].copy_from_slice(&[10, 0, 0, from]); f[30..34].copy_from_slice(&[10, 0, 0, 1]);
        f[34..36].copy_from_slice(&port.to_be_bytes()); f[36..38].copy_from_slice(&PORT.to_be_bytes());
        f[38..42].copy_from_slice(&seq.to_be_bytes()); f[42..46].copy_from_slice(&ack.to_be_bytes());
        f[46] = 5 << 4; f[47] = flags; f[48] = 16;
        self.w.tcp.clear();
        self.w.rx.push_back(f);
        self.ms += 1;
        self.pass();
        self.w.tcp.clone()
    }
    /// The SYN's answer, if it is a SYN-ACK.
    fn syn(&mut self, from: u8, port: u16) -> Option<u32> {
        let mut out = self.seg(from, port, SYN, 100, 0);
        // smoltcp asks for one hardware address a second, so the answer to a
        // new peer may have to wait for the next passes.
        for _ in 0..3 {
            if out.iter().any(|s| s.to == from && s.port == port) { break; }
            self.ms += 1100;
            self.pass();
            out = self.w.tcp.clone();
        }
        assert!(out.iter().all(|s| s.flags & RST == 0), "{out:?}");
        out.iter().find(|s| s.to == from && s.port == port && s.flags & (SYN | ACK) == SYN | ACK).map(|s| s.seq)
    }
    fn connect(&mut self, from: u8, port: u16) -> bool {
        let Some(s) = self.syn(from, port) else { return false };
        let out = self.seg(from, port, ACK, 101, s.wrapping_add(1));
        out.iter().all(|s| s.flags & RST == 0)
    }
    fn count(&self) -> (usize, usize) {
        let st = |p: &&Pending| self.set.get::<tcp::Socket>(p.h).state();
        (self.l.queue.iter().filter(|p| st(p) == tcp::State::SynReceived).count(), self.l.queue.iter().filter(|p| ready_state(st(p))).count())
    }
    fn accept(&mut self) -> Option<IpAddress> {
        let i = self.l.queue.iter().position(|p| ready_state(self.set.get::<tcp::Socket>(p.h).state()))?;
        let h = self.l.queue.remove(i).h;
        self.maintain();
        let a = self.set.get::<tcp::Socket>(h).remote_endpoint().unwrap().addr;
        crate::sockfree::remove(&mut self.set, &mut self.dead, h);
        Some(a)
    }
}

#[test]
fn backlog_values() {
    assert_eq!(backlog(0, 4096), 0);
    assert_eq!(backlog(64, 4096), 64);
    assert_eq!(backlog(64, 10), 10);
    assert_eq!(backlog(-1, 128), 128);
    assert_eq!(backlog(i32::MAX, 1 << 30), ACCEPT_MAX);
}

#[test]
fn the_busiest_sender_loses_its_oldest() {
    assert_eq!(victim(&[]), None);
    assert_eq!(victim(&[(1, 5), (2, 3), (2, 4), (3, 1)]), Some(1));
    assert_eq!(victim(&[(1, 5), (2, 3), (3, 1)]), Some(2));
}

#[test]
fn unfinished_handshakes_keep_nobody_away() {
    let mut s = Srv::new(16);
    for p in 0..200 { assert!(s.syn(66, 1000 + p).is_some(), "SYN {p}"); }
    assert_eq!(s.count(), (HALF_OPEN, 0));
    for from in 2..12 { assert!(s.connect(from, 4000), "peer {from}"); }
    for from in 2..12 { assert_eq!(s.accept(), Some(IpAddress::v4(10, 0, 0, from))); }
    assert_eq!(s.accept(), None);
    // Nothing of all that is left over, and no reset ends a late handshake.
    s.ms += SYN_RECV_TIMEOUT_NS as i64 / 1_000_000;
    s.w.tcp.clear();
    s.pass();
    assert!(s.w.tcp.iter().all(|x| x.flags & RST == 0), "{:?}", s.w.tcp);
    assert_eq!(s.count(), (0, 0));
    assert_eq!(s.set.iter().count(), 1);
}

#[test]
fn a_handshake_among_many_is_completed() {
    let mut s = Srv::new(16);
    let seq = s.syn(2, 4000).unwrap();
    for p in 0..200 { s.syn(66, 1000 + p); }
    let out = s.seg(2, 4000, ACK, 101, seq.wrapping_add(1));
    assert!(out.iter().all(|x| x.flags & RST == 0));
    assert_eq!(s.accept(), Some(IpAddress::v4(10, 0, 0, 2)));
}

#[test]
fn cookies_when_the_handshakes_are_full() {
    let _key = crate::seqno_tests::key_lock();
    let mut s = Srv::new(16);
    s.h.cookies = 1;
    s.maintain();
    let first = s.syn(2, 4000).unwrap();
    for p in 1..HALF_OPEN as u16 { assert!(s.syn(66, 1000 + p).is_some()); }
    assert_eq!(s.count(), (HALF_OPEN, 0));
    // The hardware addresses are known then: a cookie is sent once. One is asked for each second.
    for from in [3, 4] { s.ms += 1100; s.syn(from, 1); }
    // Answered, and nothing kept.
    let c = s.syn(3, 5000).unwrap();
    for p in 0..200 { assert!(s.syn(66, 2000 + p).is_some(), "SYN {p}"); }
    assert_eq!(s.count(), (HALF_OPEN, 0));
    // Not what was sent, or not to this one: a reset.
    for (from, port, seq, ack) in [(3, 5000, 101, c.wrapping_add(2)), (3, 5000, 102, c.wrapping_add(1)), (3, 5001, 101, c.wrapping_add(1)), (4, 5000, 101, c.wrapping_add(1))] {
        assert!(s.seg(from, port, ACK, seq, ack).iter().any(|x| x.flags & RST != 0), "{from}:{port} {seq} {ack}");
    }
    let out = s.seg(3, 5000, ACK, 101, c.wrapping_add(1));
    assert!(out.iter().all(|x| x.flags & RST == 0), "{out:?}");
    assert_eq!(s.count(), (HALF_OPEN, 1));
    // The first handshake was not pushed out.
    assert!(s.seg(2, 4000, ACK, 101, first.wrapping_add(1)).iter().all(|x| x.flags & RST == 0));
    assert_eq!(s.accept(), Some(IpAddress::v4(10, 0, 0, 2)));
    let h = s.l.queue.iter().find(|p| ready_state(s.set.get::<tcp::Socket>(p.h).state())).unwrap().h;
    let t = s.set.get_mut::<tcp::Socket>(h);
    assert_eq!(t.remote_endpoint().unwrap().port, 5000);
    // Data goes out right behind the cookie.
    t.send_slice(b"hello").unwrap();
    s.w.tcp.clear();
    s.pass();
    assert!(s.w.tcp.iter().any(|x| x.to == 3 && x.seq == c.wrapping_add(1)), "{:?}", s.w.tcp);
    assert_eq!(s.accept(), Some(IpAddress::v4(10, 0, 0, 3)));
}

/// The answer to a sender whose hardware address has to be asked for first leaves as soon as that is known.
#[test]
fn a_cookie_for_an_unknown_neighbour() {
    let _key = crate::seqno_tests::key_lock();
    let mut s = Srv::new(16);
    s.h.cookies = 2;
    s.maintain();
    let c = s.seg(7, 4000, SYN, 100, 0);
    assert!(c.len() == 1 && c[0].to == 7 && c[0].flags & (SYN | ACK | RST) == SYN | ACK, "{c:?}");
    assert_eq!(s.count(), (0, 0));
    assert!(s.seg(7, 4000, ACK, 101, c[0].seq.wrapping_add(1)).iter().all(|x| x.flags & RST == 0));
    assert_eq!(s.accept(), Some(IpAddress::v4(10, 0, 0, 7)));
    // It is sent once.
    s.ms += 5000;
    s.w.tcp.clear();
    s.pass();
    assert!(s.w.tcp.iter().all(|x| x.flags & SYN == 0), "{:?}", s.w.tcp);
}

#[test]
fn cookies_always_and_a_full_listener() {
    let _key = crate::seqno_tests::key_lock();
    let mut s = Srv::new(1);
    s.h.cookies = 2;
    s.maintain();
    for from in [2, 5] { s.syn(from, 1); }
    let c: Vec<u32> = (0..3).map(|p| s.syn(2, 4000 + p).unwrap()).collect();
    assert_eq!(s.count(), (0, 0));
    for p in 0..2 { s.seg(2, 4000 + p, ACK, 101, c[p as usize].wrapping_add(1)); }
    assert_eq!(s.count(), (0, 2));
    // Full: the ACK is dropped, and when it comes again there is room.
    assert_eq!(s.seg(2, 4002, ACK, 101, c[2].wrapping_add(1)).len(), 0);
    assert!(s.accept().is_some());
    s.seg(2, 4002, ACK, 101, c[2].wrapping_add(1));
    assert_eq!(s.count(), (0, 2));
    // Too late, and with cookies switched off none is sent.
    let old = s.l.queue.len();
    assert!(s.accept().is_some());
    let late = s.syn(5, 4000).unwrap();
    s.h.cookies = 0;
    s.ms += 121_000;
    s.maintain();
    assert!(s.seg(5, 4000, ACK, 101, late.wrapping_add(1)).iter().any(|x| x.flags & RST != 0));
    assert_eq!(s.l.queue.len(), old - 1);
    assert!(s.syn(5, 4001).is_some());
    assert_eq!(s.count().0, 1);
}

#[test]
fn listen_holds_the_backlog_and_drops_the_rest() {
    let mut s = Srv::new(64);
    for p in 0..65 { assert!(s.connect(2, 4000 + p), "connection {p}"); }
    assert_eq!(s.count(), (0, 65));
    // Full: no answer at all, and room again after one accept().
    assert_eq!(s.seg(3, 5000, SYN, 100, 0).len(), 0);
    assert!(s.accept().is_some());
    assert!(s.connect(3, 5000));
    assert_eq!(s.count(), (0, 65));
    // A larger backlog takes effect at once.
    s.l.backlog = 65;
    s.maintain();
    assert!(s.connect(3, 5001));
}

#[test]
fn a_connection_goes_back_to_its_place() {
    let mut s = Srv::new(2);
    for p in 0..3 { s.ms += 10; assert!(s.connect(2, 4000 + p)); }
    let order: Vec<u64> = s.l.queue.iter().map(|p| p.since).collect();
    let first = s.l.queue.remove(0);
    let (h, seq) = (first.h, s.l.seq);
    s.maintain(); // room: it listens again
    put_back(&mut s.l, first).unwrap();
    assert!(!s.maintain() && s.l.seq == seq, "it was told before");
    assert_eq!(s.l.queue.iter().map(|p| p.since).collect::<Vec<_>>(), order);
    assert_eq!(s.count(), (0, 3));
    assert!(s.set.get::<tcp::Socket>(h).may_send());
    assert_eq!(s.seg(3, 5000, SYN, 100, 0).len(), 0, "full again");
}

#[test]
fn each_connection_is_told_once() {
    let mut s = Srv::new(4);
    for p in 0..3 { assert!(s.connect(2, 4000 + p)); }
    assert_eq!(s.l.seq, 3);
    assert!(!s.maintain());
}

#[test]
fn each_connection_grows_once_and_no_listener_does() {
    let mut s = Srv::new(2);
    assert!(s.syn(2, 4009).is_some());
    for p in 0..2 { assert!(s.connect(2, 4000 + p)); }
    s.pass();
    let ready: Vec<_> = s.l.queue.iter().filter(|p| ready_state(s.set.get::<tcp::Socket>(p.h).state())).map(|p| p.h).collect();
    assert_eq!((ready.len(), &s.h.grown), (2, &ready));
}

#[test]
fn one_backlog_over_all_stacks() {
    let total = std::sync::Arc::<std::sync::atomic::AtomicUsize>::default();
    let (mut a, mut b) = (Srv::sharing(1, total.clone()), Srv::sharing(1, total.clone()));
    assert!(a.connect(2, 4000) && !b.l.stale());
    assert!(b.connect(2, 4001));
    // Two are complete, one on each: both are full once they have looked.
    assert!(a.l.stale());
    a.maintain();
    assert!(!a.l.stale() && !b.l.stale());
    for s in [&mut a, &mut b] { assert_eq!(s.seg(3, 5000, SYN, 100, 0).len(), 0); }
    assert_eq!((a.count(), b.count(), a.l.share.total()), ((0, 1), (0, 1), 2));
    // An accept() on one makes room on the other.
    assert!(a.accept().is_some() && b.l.stale());
    b.maintain();
    assert!(b.connect(3, 5000));
    a.maintain();
    assert_eq!(a.seg(3, 5001, SYN, 100, 0).len(), 0);
    // A stack that goes takes its share with it.
    drop(b);
    assert!(a.l.stale());
    a.maintain();
    assert!(a.connect(3, 5001));
}

#[test]
fn permits_are_counted() {
    static N: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    use smoltcp::storage::Permit;
    let a = Permit::take(&N, 2).unwrap();
    let b = Permit::take(&N, 2).unwrap();
    assert!(Permit::take(&N, 2).is_none());
    drop(a);
    let mut s = tcp::Socket::new(tcp::SocketBuffer::new(vec![0; 16]), tcp::SocketBuffer::new(vec![0; 16]));
    s.hold_permit(Permit::take(&N, 2).unwrap());
    assert!(Permit::take(&N, 2).is_none());
    drop(s);
    drop(b);
    assert_eq!(N.load(std::sync::atomic::Ordering::Relaxed), 0);
}

#[test]
fn without_memory_a_syn_is_dropped() {
    let mut s = Srv::new(4);
    s.h.no_memory = true;
    assert!(s.syn(2, 4000).is_some());
    assert_eq!(s.seg(2, 4001, SYN, 100, 0).len(), 0);
    s.h.no_memory = false;
    s.pass();
    assert!(s.connect(2, 4001));
    // Nobody listens on another port: that is a reset, as ever.
    s.i.remove_listening(s.l.ep, None);
    let a = s.l.arm.take().unwrap();
    crate::sockfree::remove(&mut s.set, &mut s.dead, a);
    s.l.backlog = 0;
    s.h.no_memory = true;
    assert!(s.seg(2, 4002, SYN, 100, 0).iter().any(|x| x.flags & RST != 0));
}
