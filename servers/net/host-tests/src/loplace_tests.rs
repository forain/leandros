//! lane loplace: lo TCP data segments carry a reference into the sender's tx ring instead of a payload copy.
//!
//! A host model of `syngate::LoopDev` (every frame sent is received back, in order) under the real
//! vendored smoltcp. Frame buffers are filled with 0xEE, so any path that used the frame's payload
//! room instead of the span would show.

use std::collections::VecDeque;

use smoltcp::iface::{Config, Interface, SocketHandle, SocketSet};
use smoltcp::phy::{Device, DeviceCapabilities, Medium, PlacedSpan, RxToken, TxToken};
use smoltcp::socket::tcp;
use smoltcp::time::Instant;
use smoltcp::wire::{EthernetAddress, HardwareAddress, IpAddress, IpCidr, IpEndpoint, IpListenEndpoint};

use crate::sockfree;

#[derive(Default)]
struct Lo {
    q: VecDeque<(Vec<u8>, Option<PlacedSpan>)>,
    /// `NetStack::lo_plain` as the stack sets it before each poll.
    ok: bool,
    /// Receive nothing (frames stay queued).
    hold: bool,
    /// Reject placed segments as `syngate::SynGate` does: an empty frame with the span.
    reject: bool,
    placed_sent: usize,
}
struct Rx(Vec<u8>, Option<PlacedSpan>);
struct Tx<'a> { q: &'a mut VecDeque<(Vec<u8>, Option<PlacedSpan>)>, ok: bool, n: &'a mut usize }

impl RxToken for Rx {
    fn consume<R, F: FnOnce(&mut [u8]) -> R>(mut self, f: F) -> R { f(&mut self.0) }
    fn placed(&self) -> Option<PlacedSpan> { self.1 }
}
impl<'a> TxToken for Tx<'a> {
    fn consume<R, F: FnOnce(&mut [u8]) -> R>(self, len: usize, f: F) -> R {
        let mut b = vec![0xEEu8; len]; let r = f(&mut b); self.q.push_back((b, None)); r
    }
    fn placed_ok(&self) -> bool { self.ok }
    fn consume_placed<R, F: FnOnce(&mut [u8]) -> R>(self, len: usize, span: PlacedSpan, f: F) -> R {
        let mut b = vec![0xEEu8; len]; let r = f(&mut b); self.q.push_back((b, Some(span))); *self.n += 1; r
    }
}
impl Device for Lo {
    type RxToken<'a> = Rx;
    type TxToken<'a> = Tx<'a>;
    fn receive(&mut self, _t: Instant) -> Option<(Rx, Tx<'_>)> {
        if self.hold { return None; }
        let (mut b, mut p) = self.q.pop_front()?;
        if self.reject && p.is_some() { b.clear(); }
        if let Some(s) = p.as_mut() { s.materialize = !self.ok; }
        Some((Rx(b, p), Tx { q: &mut self.q, ok: self.ok, n: &mut self.placed_sent }))
    }
    fn transmit(&mut self, _t: Instant) -> Option<Tx<'_>> { Some(Tx { q: &mut self.q, ok: self.ok, n: &mut self.placed_sent }) }
    fn capabilities(&self) -> DeviceCapabilities {
        let mut c = DeviceCapabilities::default();
        c.medium = Medium::Ethernet; c.max_transmission_unit = 65535;
        c.checksum = smoltcp::phy::ChecksumCapabilities::ignored();
        c
    }
}

struct Net { iface: Interface, dev: Lo, set: SocketSet<'static>, now: u64, dead: Vec<SocketHandle>, c: SocketHandle, s: SocketHandle, v6: bool }

fn sock(cap: usize) -> tcp::Socket<'static> {
    tcp::Socket::new(tcp::SocketBuffer::new(vec![0; cap]), tcp::SocketBuffer::new(vec![0; cap]))
}

impl Net {
    fn poll(&mut self) { self.now += 1; self.iface.poll(Instant::from_millis(self.now as i64), &mut self.dev, &mut self.set); }
    fn pump(&mut self) { for _ in 0..20 { self.poll(); } }
    fn cl(&mut self) -> &mut tcp::Socket<'static> { self.set.get_mut(self.c) }
    fn sv(&mut self) -> &mut tcp::Socket<'static> { self.set.get_mut(self.s) }
}

fn net(v6: bool, ok: bool, ccap: usize, scap: usize) -> Net {
    let mut dev = Lo { ok, ..Default::default() };
    let mut cfg = Config::new(HardwareAddress::Ethernet(EthernetAddress([2, 0, 0, 0, 0, 1])));
    cfg.random_seed = 9;
    let mut iface = Interface::new(cfg, &mut dev, Instant::from_millis(0));
    let (addr, cidr) = if v6 {
        (IpAddress::v6(0, 0, 0, 0, 0, 0, 0, 1), IpCidr::new(IpAddress::v6(0, 0, 0, 0, 0, 0, 0, 1), 128))
    } else {
        (IpAddress::v4(127, 0, 0, 1), IpCidr::new(IpAddress::v4(127, 0, 0, 1), 8))
    };
    iface.update_ip_addrs(|a| { a.push(cidr).unwrap(); });
    let mut set = SocketSet::new(vec![]);
    let mut srv = sock(scap);
    srv.listen(IpListenEndpoint { addr: None, port: 80 }).unwrap();
    let s = set.add(srv);
    let c = set.add(sock(ccap));
    let mut n = Net { iface, dev, set, now: 0, dead: vec![], c, s, v6 };
    {
        let cx = n.iface.context();
        let cs: &mut tcp::Socket = n.set.get_mut(c);
        cs.connect(cx, IpEndpoint::new(addr, 80), IpEndpoint::new(addr, 40000)).unwrap();
    }
    n.pump();
    assert_eq!(n.cl().state(), tcp::State::Established);
    assert_eq!(n.sv().state(), tcp::State::Established);
    n
}

fn pattern(i: usize) -> u8 { (i.wrapping_mul(131) ^ (i >> 7)) as u8 }

/// Send `total` bytes client -> server, reading as it goes; returns the received bytes.
fn transfer(n: &mut Net, total: usize, chunk: usize) -> Vec<u8> {
    let (mut sent, mut got) = (0usize, Vec::with_capacity(total));
    let mut spins = 0;
    while got.len() < total {
        if sent < total {
            let want = chunk.min(total - sent);
            let buf: Vec<u8> = (sent..sent + want).map(pattern).collect();
            let w = n.cl().send_slice(&buf).unwrap_or(0);
            sent += w;
        }
        n.poll();
        let mut tmp = [0u8; 70000];
        while n.sv().can_recv() {
            let r = n.sv().recv_slice(&mut tmp).unwrap();
            got.extend_from_slice(&tmp[..r]);
        }
        spins += 1;
        assert!(spins < 200000, "transfer stalled at {} of {}", got.len(), total);
    }
    got
}

fn check_exact(got: &[u8]) {
    for (i, b) in got.iter().enumerate() { assert_eq!(*b, pattern(i), "byte {i}"); }
}

#[test]
fn bulk_transfer_is_placed_and_byte_exact_v4() {
    let mut n = net(false, true, 262144, 262144);
    let got = transfer(&mut n, 3 << 20, 65536);
    assert_eq!(got.len(), 3 << 20);
    check_exact(&got);
    assert!(n.dev.placed_sent > 10, "placed segments used: {}", n.dev.placed_sent);
    n.pump();
    assert_eq!(n.cl().pins(), 0);
    assert_eq!(n.sv().pins(), 0);
}

#[test]
fn bulk_transfer_is_placed_and_byte_exact_v6() {
    let mut n = net(true, true, 262144, 262144);
    let got = transfer(&mut n, 1 << 20, 50000);
    check_exact(&got);
    assert!(n.dev.placed_sent > 5);
    n.pump();
    assert_eq!(n.cl().pins(), 0);
}

#[test]
fn small_segments_are_copied() {
    let mut n = net(false, true, 65536, 65536);
    let got = transfer(&mut n, 1000, 100);
    check_exact(&got);
    assert_eq!(n.dev.placed_sent, 0, "payloads under 1 KiB travel in the frame");
}

#[test]
fn observer_present_means_copies() {
    let mut n = net(false, false, 262144, 262144);
    let got = transfer(&mut n, 1 << 20, 65536);
    check_exact(&got);
    assert_eq!(n.dev.placed_sent, 0);
}

/// An observer appears (the stack flips `ok` off) while placed frames are queued: the interface
/// copies the span into the frame; nothing is lost or corrupted, and the pin is released.
#[test]
fn observer_appears_with_frames_queued() {
    let mut n = net(false, true, 262144, 262144);
    let data: Vec<u8> = (0..200000).map(pattern).collect();
    n.cl().send_slice(&data).unwrap();
    n.dev.hold = true;
    n.poll();
    assert!(n.dev.placed_sent > 0 && n.cl().pins() > 0, "frames queued, sender pinned");
    n.dev.ok = false;
    n.dev.hold = false;
    n.pump();
    let mut got = vec![0u8; 262144];
    let r = n.sv().recv_slice(&mut got).unwrap();
    assert_eq!(r, 200000);
    check_exact(&got[..r]);
    assert_eq!(n.cl().pins(), 0);
}

/// The sender is reset with placed frames queued: a stale frame is dropped, never delivered
/// (its ring bytes are no longer the segment's), and the pin does not leak.
#[test]
fn sender_reset_with_frames_in_flight_drops_them() {
    let mut n = net(false, true, 262144, 262144);
    let data: Vec<u8> = (0..150000).map(pattern).collect();
    n.cl().send_slice(&data).unwrap();
    n.dev.hold = true;
    n.poll();
    assert!(n.dev.placed_sent > 0);
    let pins = n.cl().pins();
    assert!(pins as usize >= n.dev.placed_sent);
    // Reset: ring generation bumps, the pins stay (frames are queued).
    n.cl().abort();
    assert_ne!(n.cl().pins(), 0);
    // Garbage the reused ring would hold.
    n.dev.hold = false;
    n.pump();
    assert_eq!(n.cl().pins(), 0, "every queued span unpinned at ingress");
    // The server must not have received stale bytes: either an RST arrived, or nothing.
    let mut got = vec![0u8; 262144];
    let r = n.sv().recv_slice(&mut got).unwrap_or(0);
    check_exact(&got[..r]);
    assert!(r < 150000, "the reset connection delivered {r} bytes");
}

/// A sender freed (through `sockfree`) with placed frames queued is parked, aborted, and freed
/// only after its frames were received.
#[test]
fn sender_freed_while_in_flight_is_parked_until_ingress() {
    let mut n = net(false, true, 262144, 262144);
    let data: Vec<u8> = (0..100000).map(pattern).collect();
    n.cl().send_slice(&data).unwrap();
    n.dev.hold = true;
    n.poll();
    assert!(n.cl().pins() > 0);
    let c = n.c;
    sockfree::remove(&mut n.set, &mut n.dead, c);
    assert!(n.set.contains(c), "pinned: parked, not freed");
    assert_eq!(n.dead.len(), 1);
    sockfree::reap(&mut n.set, &mut n.dead);
    assert!(n.set.contains(c));
    n.dev.hold = false;
    n.pump();
    sockfree::reap(&mut n.set, &mut n.dead);
    assert!(!n.set.contains(c), "freed once the last placed frame was received");
}

/// A frame naming a stale ring generation is dropped (and unpins), whatever the sender state.
#[test]
fn generation_mismatch_drops_the_frame() {
    let mut n = net(false, true, 262144, 262144);
    let data: Vec<u8> = (0..70000).map(pattern).collect();
    n.cl().send_slice(&data).unwrap();
    n.dev.hold = true;
    n.poll();
    let mut hit = 0;
    for (_, p) in n.dev.q.iter_mut() { if let Some(s) = p { s.gen = s.gen.wrapping_add(1); hit += 1; } }
    assert!(hit > 0);
    n.dev.hold = false;
    n.poll();
    assert_eq!(n.cl().pins(), 0);
    assert!(!n.sv().can_recv(), "nothing delivered from a stale span");
}

/// The receiver is reset or closed while placed frames are queued toward it: the sender gets the
/// RST, nothing is left pinned.
#[test]
fn receiver_closed_with_frames_in_flight() {
    let mut n = net(false, true, 262144, 262144);
    let data: Vec<u8> = (0..200000).map(pattern).collect();
    n.cl().send_slice(&data).unwrap();
    n.dev.hold = true;
    n.poll();
    n.sv().abort();
    n.dev.hold = false;
    n.pump();
    assert_eq!(n.cl().pins(), 0);
    assert_eq!(n.cl().state(), tcp::State::Closed);
}

/// A slow reader (zero window, probes, retransmits) over a small receive ring stays byte-exact.
#[test]
fn slow_reader_and_retransmits_stay_exact() {
    let mut n = net(false, true, 262144, 8192);
    let total = 400000usize;
    let (mut sent, mut got) = (0usize, Vec::new());
    let mut iter = 0u64;
    while got.len() < total {
        if sent < total {
            let want = 65536.min(total - sent);
            let buf: Vec<u8> = (sent..sent + want).map(pattern).collect();
            sent += n.cl().send_slice(&buf).unwrap_or(0);
        }
        // Time jumps trigger the retransmit and persist timers while the reader is idle.
        n.now += if iter % 3 == 0 { 700 } else { 1 };
        n.poll();
        if iter % 5 == 0 {
            let mut tmp = [0u8; 1500];
            if n.sv().can_recv() { let r = n.sv().recv_slice(&mut tmp).unwrap(); got.extend_from_slice(&tmp[..r]); }
        }
        iter += 1;
        assert!(iter < 2_000_000, "stalled at {}", got.len());
    }
    check_exact(&got);
    n.pump();
    assert_eq!(n.cl().pins(), 0);
}

/// FIN with placed data in flight: the reader gets every byte, then EOF.
#[test]
fn close_after_placed_data_delivers_everything_then_eof() {
    let mut n = net(false, true, 262144, 262144);
    let data: Vec<u8> = (0..120000).map(pattern).collect();
    n.cl().send_slice(&data).unwrap();
    n.cl().close();
    n.pump();
    let mut got = vec![0u8; 200000];
    let r = n.sv().recv_slice(&mut got).unwrap();
    assert_eq!(r, 120000);
    check_exact(&got[..r]);
    assert!(n.sv().recv_slice(&mut got).is_err() || !n.sv().may_recv());
    assert!(n.dev.placed_sent > 0);
    assert_eq!(n.cl().pins(), 0);
    let _ = n.v6;
}

/// Dirty-socket polling (lopoll3) with placed segments: after the one user call that queued
/// data, the interface alone (no `get_mut`, so nothing is marked dirty by the test) must
/// deliver the placed span to the receiver and release the sender's pin, because the
/// receiver is hit by the packet and the sender is marked at ingress when unpinned.
#[test]
fn placed_delivery_and_unpin_need_no_user_dirtying() {
    let mut n = net(false, true, 65536, 65536);
    let data: Vec<u8> = (0..40000).map(pattern).collect();
    assert_eq!(n.cl().send_slice(&data).unwrap(), data.len());
    for _ in 0..200 {
        n.now += 1;
        n.iface.poll(Instant::from_millis(n.now as i64), &mut n.dev, &mut n.set);
    }
    assert!(n.dev.placed_sent > 0, "segments were placed");
    let (mut can_recv, mut pins, mut recv_q, mut send_q) = (false, u32::MAX, 0, usize::MAX);
    for (h, sk) in n.set.iter() {
        if let smoltcp::socket::Socket::Tcp(t) = sk {
            if h == n.s { can_recv = t.can_recv(); recv_q = t.recv_queue(); }
            if h == n.c { pins = t.pins(); send_q = t.send_queue(); }
        }
    }
    assert!(can_recv, "receiver was polled and holds the placed bytes");
    assert_eq!(recv_q, data.len());
    assert_eq!(pins, 0, "sender unpinned at ingress");
    assert_eq!(send_q, 0, "sender's ring freed by the ACK");
}

/// A rejected segment is lost like one on a wire: the sender's ring is let go,
/// nothing arrives, and the data comes again once it may pass.
#[test]
fn a_rejected_segment_lets_go_of_the_ring() {
    for (v6, ok) in [(false, true), (true, true), (false, false)] {
        let mut n = net(v6, true, 65536, 65536);
        n.dev.reject = true;
        let data: Vec<u8> = (0..8000).map(pattern).collect();
        assert_eq!(n.cl().send_slice(&data), Ok(8000));
        n.dev.hold = true;
        n.poll();
        assert!(n.dev.placed_sent > 0 && n.cl().pins() > 0);
        n.dev.hold = false;
        n.dev.ok = ok; // not: an observer came, and the span would be copied in
        n.poll();
        assert_eq!((n.cl().pins(), n.sv().can_recv()), (0, false));
        n.dev.reject = false;
        let mut got = vec![];
        for _ in 0..5000 {
            n.poll();
            let mut b = [0u8; 8000];
            if n.sv().can_recv() { let r = n.sv().recv_slice(&mut b).unwrap(); got.extend_from_slice(&b[..r]); }
        }
        assert_eq!(got, data);
        assert_eq!(n.cl().pins(), 0);
    }
}
