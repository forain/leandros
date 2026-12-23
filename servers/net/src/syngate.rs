//! At most one connection-opening SYN per `Interface::poll`.
//!
//! A listener has one LISTEN socket per stack (`listen.rs`, the "arm"), and
//! `listen::maintain` re-arms it only between polls. smoltcp's poll takes
//! every queued frame before returning, so when two SYNs for one listener
//! arrived in the same poll the first turned the arm into a handshake and
//! the second found no LISTEN socket and was answered with an RST
//! ("Connection refused"). On loopback that is every pair of connects issued
//! before the daemon's next pass: both SYNs leave in one egress and come back
//! in the same ingress.
//!
//! [`SynGate`] wraps a stack's device for one daemon pass. It hands smoltcp
//! the first pure SYN (SYN without ACK or RST) of a poll and holds the next
//! one back, ending that poll's ingress; the daemon then runs `maintain`
//! (which re-arms) and polls again with the held frame first. A SYN for a
//! port nobody listens on is held the same way; it costs one more poll and
//! changes nothing else.

use super::*;

/// A device whose received frames can be taken out as an owned buffer.
pub(crate) trait Frames: smoltcp::phy::Device {
    fn frame<'a>(rx: Self::RxToken<'a>) -> alloc::vec::Vec<u8> where Self: 'a;
    /// The frame and the placed span it carries (loopback only).
    fn frame_placed<'a>(rx: Self::RxToken<'a>) -> (alloc::vec::Vec<u8>, Option<smoltcp::phy::PlacedSpan>) where Self: 'a {
        (Self::frame(rx), None)
    }
    /// A token to send with, also while the device holds frames back (an answer to a frame it gave out).
    fn token(&mut self) -> Self::TxToken<'_>;
    /// How the frame received last came here: None through this stack's interface, `LO` from this host itself, else through
    /// the interface of that stack.
    fn via(&self) -> Option<Sid> { None }
}

impl Frames for NicDevice {
    fn frame<'a>(rx: RxToken) -> alloc::vec::Vec<u8> where Self: 'a { rx.buf }
    fn token(&mut self) -> TxToken { TxToken { netif: self.netif } }
    fn via(&self) -> Option<Sid> { self.via }
}

/// Loopback frame buffers recycled through a small per-size-class free list: one malloc and
/// one free per segment (64 KiB data segments, tiny ACKs) used to run under the stack lock.
mod frame_pool {
    use alloc::vec::Vec;
    use spin::Mutex;

    const CLASS_CAP: [usize; 4] = [256, 2048, 16 * 1024, 65535 + 14 + 64];
    const KEEP: [usize; 4] = [64, 64, 32, 32];

    struct Pool { free: [Vec<Vec<u8>>; 4] }
    static POOL: Mutex<Pool> = Mutex::new(Pool { free: [Vec::new(), Vec::new(), Vec::new(), Vec::new()] });

    /// A buffer of exactly `len` bytes with unspecified contents (callers fill all of it).
    /// None when memory for a new buffer cannot be had.
    pub(super) fn take(len: usize) -> Option<Vec<u8>> {
        let mut v = match CLASS_CAP.iter().position(|&cap| len <= cap) {
            Some(c) => match POOL.lock().free[c].pop() {
                Some(v) => v,
                None => { let mut v = Vec::new(); v.try_reserve_exact(CLASS_CAP[c]).ok()?; v }
            },
            None => { let mut v = Vec::new(); v.try_reserve_exact(len).ok()?; v }
        };
        // SAFETY: u8 has no invalid bit patterns; the capacity covers `len`; callers fill all len bytes.
        unsafe { v.set_len(len); }
        Some(v)
    }

    /// Return a frame buffer; buffers whose capacity matches no class (or a full class) are freed.
    pub(super) fn give(mut v: Vec<u8>) {
        let cap = v.capacity();
        let Some(c) = CLASS_CAP.iter().position(|&k| k == cap) else { return };
        v.clear();
        let mut p = POOL.lock();
        if p.free[c].len() < KEEP[c] && p.free[c].try_reserve(1).is_ok() { p.free[c].push(v); }
    }
}

/// The loopback stack's device: smoltcp's `phy::Loopback` (every frame
/// transmitted is received back, in order, Ethernet medium, MTU 65535), with
/// its frames reachable as owned buffers, so the gate needs no copy.
pub struct LoopDev {
    queue: alloc::collections::VecDeque<LoFrame>,
    /// Placed segments allowed (lane loplace): no observer sees lo frames
    /// (`NetStack::lo_plain`), refreshed by the stack before every poll.
    placed_ok: bool,
    /// The network namespace, and whether its packet sockets see the frames (refreshed like `placed_ok`).
    ns: u16,
    tap: bool,
}

/// A queued loopback frame; `placed` set: its TCP payload is the span in the sender's tx ring.
pub(crate) struct LoFrame {
    buf: alloc::vec::Vec<u8>,
    placed: Option<smoltcp::phy::PlacedSpan>,
}

impl LoopDev {
    pub(crate) fn new() -> Self { Self { queue: alloc::collections::VecDeque::new(), placed_ok: false, ns: 0, tap: false } }
    /// Queue a received frame (the local copy of a multicast datagram).
    /// Dropped when the queue cannot grow.
    pub(crate) fn push(&mut self, f: alloc::vec::Vec<u8>) {
        if self.queue.try_reserve(1).is_ok() { self.queue.push_back(LoFrame { buf: f, placed: None }); }
    }
    /// Allow or forbid placed segments for frames sent from now on; frames already queued
    /// are copied in by the interface when they are received while this is false.
    pub(crate) fn set_placed_ok(&mut self, ok: bool) { self.placed_ok = ok; }
    pub(crate) fn set_tap(&mut self, on: bool) { self.tap = on; }
    pub(crate) fn set_ns(&mut self, ns: u16) { self.ns = ns; }
    pub(crate) fn ns(&self) -> u16 { self.ns }
    fn tx(&mut self) -> LoopTx<'_> { LoopTx { queue: &mut self.queue, placed_ok: self.placed_ok, tap: self.tap.then_some(self.ns) } }
    pub(crate) fn queued(&self) -> usize { self.queue.len() }
}

pub struct LoopTx<'a> {
    queue: &'a mut alloc::collections::VecDeque<LoFrame>,
    placed_ok: bool,
    /// Show the frame to the packet sockets of this namespace.
    tap: Option<u16>,
}

impl<'a> LoopTx<'a> {
    fn emit<R, F>(self, len: usize, placed: Option<smoltcp::phy::PlacedSpan>, f: F) -> R where F: FnOnce(&mut [u8]) -> R {
        // smoltcp's emit writes the whole frame (a placed segment's payload room stays
        // unwritten): no zeroing.
        let room = self.queue.len() < self.queue.capacity() || self.queue.try_reserve(1).is_ok();
        let Some(mut buf) = room.then(|| frame_pool::take(len)).flatten() else {
            // No memory for a frame: the segment is written into a static scratch frame and dropped,
            // which the sender sees as packet loss (it retransmits once memory is back).
            return crate::framedev::into_scratch(len, f);
        };
        let pt = if sched::prof::on() { sched::prof::cyc() } else { 0 };
        let r = f(&mut buf);
        if pt != 0 { sched::prof::nadd(14, sched::prof::cyc().wrapping_sub(pt)); }
        sched::prof::nadd(10, 1);
        sched::prof::nadd(11, len as u64);
        if let Some(ns) = self.tap { crate::packet::tap_lo(ns, &buf); }
        self.queue.push_back(LoFrame { buf, placed });
        r
    }
}

impl<'a> smoltcp::phy::TxToken for LoopTx<'a> {
    fn consume<R, F>(self, len: usize, f: F) -> R where F: FnOnce(&mut [u8]) -> R { self.emit(len, None, f) }
    fn placed_ok(&self) -> bool { self.placed_ok }
    fn consume_placed<R, F>(self, len: usize, span: smoltcp::phy::PlacedSpan, f: F) -> R where F: FnOnce(&mut [u8]) -> R {
        self.emit(len, Some(span), f)
    }
}

impl smoltcp::phy::Device for LoopDev {
    type RxToken<'a> = GateRx;
    type TxToken<'a> = LoopTx<'a>;

    fn receive(&mut self, _ts: Instant) -> Option<(Self::RxToken<'_>, Self::TxToken<'_>)> {
        let LoFrame { buf, mut placed } = self.queue.pop_front()?;
        // An observer appeared after the frame was queued: the interface copies the span in.
        if let Some(p) = placed.as_mut() { p.materialize = !self.placed_ok; }
        Some((GateRx(buf, placed), self.tx()))
    }

    fn transmit(&mut self, _ts: Instant) -> Option<Self::TxToken<'_>> { Some(self.tx()) }

    fn capabilities(&self) -> smoltcp::phy::DeviceCapabilities {
        let mut caps = smoltcp::phy::DeviceCapabilities::default();
        caps.max_transmission_unit = 65535;
        // Loopback frames never leave memory: no checksum to fill or verify (Linux's lo does the same).
        caps.checksum = smoltcp::phy::ChecksumCapabilities::ignored();
        caps.medium = smoltcp::phy::Medium::Ethernet;
        caps
    }
}

impl Frames for LoopDev {
    fn frame<'a>(mut rx: GateRx) -> alloc::vec::Vec<u8> where Self: 'a { core::mem::take(&mut rx.0) }
    fn frame_placed<'a>(mut rx: GateRx) -> (alloc::vec::Vec<u8>, Option<smoltcp::phy::PlacedSpan>) where Self: 'a {
        (core::mem::take(&mut rx.0), rx.1)
    }
    fn token(&mut self) -> LoopTx<'_> { self.tx() }
}

/// Re-polls one stack may take in a daemon pass for held SYNs. A SYN still
/// held after that is dropped, which the peer sees as a lost segment and
/// retransmits — never an RST.
pub(crate) const MAX_REPOLLS: u32 = 64;

pub(crate) struct SynGate<'d, D: Frames> {
    dev: &'d mut D,
    /// A pure SYN went to smoltcp during the current poll.
    syn_taken: bool,
    /// The SYN held back for the next poll.
    held: Option<(alloc::vec::Vec<u8>, Option<smoltcp::phy::PlacedSpan>)>,
    /// The packet filter, when the namespace has rules for this stack's packets.
    nf: Option<nfhook::Gate>,
    /// Network namespace of the stack, for its cookies.
    ns: u16,
}

impl<'d, D: Frames> SynGate<'d, D> {
    pub(crate) fn new(dev: &'d mut D, nf: Option<nfhook::Gate>, ns: u16) -> Self { Self { dev, syn_taken: false, held: None, nf, ns } }

    /// Whether a SYN is waiting for another poll; readies the gate for it.
    pub(crate) fn again(&mut self) -> bool {
        self.syn_taken = false;
        self.held.is_some()
    }
}

/// An Ethernet frame carrying an IPv4 or IPv6 TCP segment with SYN set and neither
/// ACK nor RST: the first segment of a connection.
fn pure_syn(f: &[u8]) -> bool {
    const ETH: usize = 14;
    // IPv6: fixed 40-byte header, TCP as the next header (no extension headers).
    if f.len() >= ETH + 40 + 20 && f[12] == 0x86 && f[13] == 0xdd {
        if f[ETH] >> 4 != 6 || f[ETH + 6] != 6 { return false; }
        return f[ETH + 40 + 13] & 0x16 == 0x02;
    }
    if f.len() < ETH + 20 || f[12] != 0x08 || f[13] != 0x00 { return false; }
    if f[ETH] >> 4 != 4 || f[ETH + 9] != 6 { return false; }
    // A later fragment carries no TCP header.
    if u16::from_be_bytes([f[ETH + 6], f[ETH + 7]]) & 0x1fff != 0 { return false; }
    let tcp = ETH + ((f[ETH] & 0x0f) as usize) * 4;
    let Some(&flags) = f.get(tcp + 13) else { return false };
    flags & 0x16 == 0x02
}

/// An Ethernet frame whose TCP segment brings a SYN cookie back: like a SYN it takes a listener's one LISTEN socket.
fn cookie_ack(f: &[u8], ns: u16, now: Instant) -> bool {
    use smoltcp::wire::{IpAddress, IpEndpoint, Ipv4Address, Ipv6Address, TcpSeqNumber};
    const ETH: usize = 14;
    if !smoltcp::seqno::cookies_out(now) || f.len() < ETH + 40 { return false; }
    let four = |o: usize| [f[o], f[o + 1], f[o + 2], f[o + 3]];
    let (src, dst, tcp) = match (f[12], f[13], f[ETH] >> 4) {
        (0x08, 0x00, 4) if f[ETH + 9] == 6 && u16::from_be_bytes([f[ETH + 6], f[ETH + 7]]) & 0x1fff == 0 =>
            (IpAddress::Ipv4(Ipv4Address(four(ETH + 12))), IpAddress::Ipv4(Ipv4Address(four(ETH + 16))), ETH + (f[ETH] & 0x0f) as usize * 4),
        (0x86, 0xdd, 6) if f[ETH + 6] == 6 => {
            let addr = |o: usize| { let mut a = [0u8; 16]; a.copy_from_slice(&f[o..o + 16]); IpAddress::Ipv6(Ipv6Address(a)) };
            (addr(ETH + 8), addr(ETH + 24), ETH + 40)
        }
        _ => return false,
    };
    // ACK without SYN and RST.
    if f.len() < tcp + 20 || f[tcp + 13] & 0x16 != 0x10 { return false; }
    let seq = |o: usize| TcpSeqNumber(u32::from_be_bytes(four(tcp + o)).wrapping_sub(1) as i32);
    let port = |o: usize| u16::from_be_bytes([f[tcp + o], f[tcp + o + 1]]);
    smoltcp::seqno::check_cookie(ns, IpEndpoint::new(dst, port(2)), IpEndpoint::new(src, port(0)), seq(4), seq(8), now).is_some()
}

pub struct GateRx(pub(crate) alloc::vec::Vec<u8>, pub(crate) Option<smoltcp::phy::PlacedSpan>);

impl Drop for GateRx {
    fn drop(&mut self) { frame_pool::give(core::mem::take(&mut self.0)); }
}

impl smoltcp::phy::RxToken for GateRx {
    fn consume<R, F>(mut self, f: F) -> R where F: FnOnce(&mut [u8]) -> R { f(&mut self.0) }
    fn placed(&self) -> Option<smoltcp::phy::PlacedSpan> { self.1 }
}

/// The device's token behind the packet filter: a frame is built first and
/// handed to the device when the rules accept it.
pub(crate) struct GateTx<'b, T> { tx: T, nf: Option<&'b mut nfhook::Gate> }

impl<T: smoltcp::phy::TxToken> smoltcp::phy::TxToken for GateTx<'_, T> {
    #[inline]
    fn consume<R, F>(self, len: usize, f: F) -> R where F: FnOnce(&mut [u8]) -> R {
        let Some(nf) = self.nf else { return self.tx.consume(len, f) };
        let Some(mut buf) = frame_pool::take(len) else {
            // No memory: written into a static scratch frame and dropped (packet loss).
            static SCRATCH: spin::Mutex<[u8; 65535 + 14 + 64]> = spin::Mutex::new([0; 65535 + 14 + 64]);
            let mut sc = SCRATCH.lock();
            let n = len.min(sc.len());
            return f(&mut sc[..n]);
        };
        buf.fill(0);
        let r = f(&mut buf);
        if nf.tx(&mut buf) { self.tx.consume(len, |b| b.copy_from_slice(&buf)); }
        frame_pool::give(buf);
        r
    }
    // The rules look at frames that are complete.
    #[inline]
    fn placed_ok(&self) -> bool { self.nf.is_none() && self.tx.placed_ok() }
    #[inline]
    fn consume_placed<R, F>(self, len: usize, span: smoltcp::phy::PlacedSpan, f: F) -> R where F: FnOnce(&mut [u8]) -> R {
        if self.nf.is_some() { return self.consume(len, f); }
        self.tx.consume_placed(len, span, f)
    }
    #[inline]
    fn set_meta(&mut self, meta: smoltcp::phy::PacketMeta) { self.tx.set_meta(meta) }
}

impl<'d, D: Frames> smoltcp::phy::Device for SynGate<'d, D> {
    type RxToken<'b> = GateRx where Self: 'b;
    type TxToken<'b> = GateTx<'b, D::TxToken<'b>> where Self: 'b;

    fn receive(&mut self, ts: Instant) -> Option<(Self::RxToken<'_>, Self::TxToken<'_>)> {
        if self.held.is_some() {
            if self.syn_taken { return None; }
            let tx = self.dev.transmit(ts)?;
            self.syn_taken = true;
            if let Some((f, _)) = self.held.as_ref() { diag::rx(f, true); }
            let nf = self.nf.as_mut();
            return self.held.take().map(|(f, p)| (GateRx(f, p), GateTx { tx, nf }));
        }
        let (f, p) = loop {
            let (rx, _) = self.dev.receive(ts)?;
            let (mut f, p) = D::frame_placed(rx);
            let via = self.dev.via();
            if self.nf.as_mut().map_or(true, |nf| nf.rx(&mut f, via.and_then(vif::rule_if).map(|v| v.1))) { break (f, p); }
            frame_pool::give(f);
            // Its payload is still in the sender's ring: smoltcp gets an empty
            // frame with the span and lets go of the ring.
            if p.is_some() { break (alloc::vec::Vec::new(), p); }
        };
        if p.is_none() && (pure_syn(&f) || cookie_ack(&f, self.ns, ts)) {
            if self.syn_taken {
                self.held = Some((f, p));
                return None;
            }
            self.syn_taken = true;
        }
        diag::rx(&f, false);
        Some((GateRx(f, p), GateTx { tx: self.dev.token(), nf: self.nf.as_mut() }))
    }

    fn transmit(&mut self, ts: Instant) -> Option<Self::TxToken<'_>> { Some(GateTx { tx: self.dev.transmit(ts)?, nf: self.nf.as_mut() }) }

    fn capabilities(&self) -> smoltcp::phy::DeviceCapabilities { self.dev.capabilities() }
}


/// Port-22 SYN/RST trace, off unless `net.syndiag=1` on the kernel command line.
pub(crate) mod diag {
    use alloc::vec::Vec;
    static SYNS: spin::Mutex<Vec<u16>> = spin::Mutex::new(Vec::new());
    static ON: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);
    pub(crate) fn enabled() -> bool { ON.load(core::sync::atomic::Ordering::Relaxed) }
    /// Called once from the net knob reader.
    pub(crate) fn init(on: bool) {
        ON.store(on, core::sync::atomic::Ordering::Relaxed);
        smoltcp::socket::tcp::SYN_SYNC_ON.store(on, core::sync::atomic::Ordering::Relaxed);
    }
    static TAIL: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);
    /// Print the SYNs smoltcp saw on synchronized sockets since the last call.
    fn drain_sync() {
        use core::sync::atomic::Ordering::*;
        use smoltcp::socket::tcp::{SYN_HEAD, SYN_RING};
        let head = SYN_HEAD.load(Acquire);
        let mut t = TAIL.load(Relaxed);
        if head.wrapping_sub(t) > 32 { t = head - 32; }
        while t != head {
            let e = &SYN_RING[t % 32];
            let (m, d, age, idle) = (e[0].load(Relaxed), e[1].load(Relaxed), e[2].load(Relaxed) as i64, e[3].load(Relaxed) as i64);
            let delta = d as u32 as i32;
            let kind = if delta > 0 { "NEW-INCARNATION" } else { "in-window/retransmit" };
            out(&alloc::format!("[SYNDIAG] SYN on synchronized sock st={} {}<-{} {} seq_delta={} age_ms={} idle_ms={} unread={}\n", m & 0xff, (m >> 8) & 0xffff, (m >> 24) & 0xffff, kind, delta, age, idle, d >> 32));
            t += 1;
        }
        TAIL.store(t, Relaxed);
    }
    pub(crate) fn out(m: &str) {
        if !enabled() { return; }
        sched::conline::puts(m);
    }
    /// IPv4 TCP segments to or from port 22: SYNs are remembered, RSTs printed.
    pub(crate) fn rx(f: &[u8], held: bool) {
        if !enabled() { return; }
        const ETH: usize = 14;
        if f.len() < ETH + 20 || f[12] != 0x08 || f[13] != 0x00 || f[ETH + 9] != 6 { return; }
        let t = ETH + ((f[ETH] & 0x0f) as usize) * 4;
        if f.len() < t + 14 { return; }
        let sp = u16::from_be_bytes([f[t], f[t + 1]]);
        let dp = u16::from_be_bytes([f[t + 2], f[t + 3]]);
        if dp != 22 && sp != 22 { return; }
        let fl = f[t + 13];
        if fl & 0x16 == 0x02 && dp == 22 { SYNS.lock().push(sp); out(&alloc::format!("[SYNDIAG] first-or-any SYN {}->22 t={}\n", sp, sched::monotonic_ns() / 1_000_000)); if held { out(&alloc::format!("[SYNDIAG] held SYN {}->22\n", sp)); } }
        if fl & 0x04 != 0 {
            out(&alloc::format!("[SYNDIAG] rx RST {}->{} flags={:#x} t={}\n", sp, dp, fl, sched::monotonic_ns() / 1_000_000));
        }
    }
    /// After a poll: every SYN seen for port 22 must have exactly one handshake socket.
    pub(crate) fn check(set: &smoltcp::iface::SocketSet<'static>) {
        if !enabled() { return; }
        drain_sync();
        let v = core::mem::take(&mut *SYNS.lock());
        for sp in v {
            let mut st: Vec<smoltcp::socket::tcp::State> = Vec::new();
            for (_, sk) in set.iter() {
                if let smoltcp::socket::Socket::Tcp(t) = sk {
                    let lp = t.local_endpoint().map(|e| e.port);
                    let rp = t.remote_endpoint().map(|e| e.port);
                    if lp == Some(22) && rp == Some(sp) { st.push(t.state()); }
                }
            }
            if st.len() != 1 || st[0] != smoltcp::socket::tcp::State::SynReceived {
                out(&alloc::format!("[SYNDIAG] SYN {}->22 sockets={:?} t={}\n", sp, st, sched::monotonic_ns() / 1_000_000));
            }
        }
    }
}
