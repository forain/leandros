//! The queue rules of a TCP listener on one stack (`listen.rs` has the rest).
//! A listener has a queue on every stack it is on; the completed connections of
//! all of them count together ([`Share`]), so the backlog holds for the listener.
//!
//! Handshakes in progress and completed connections are counted apart:
//!
//! * completed connections wait for accept(): one more than the backlog of
//!   listen(2), as on Linux, with a backlog of [`ACCEPT_MAX`] at most (each
//!   holds its buffers). Only new handshakes stop there; those in progress may
//!   still complete, so up to [`HALF_OPEN`] more can wait;
//! * at most [`HALF_OPEN`] handshakes are in progress. With as many, a SYN is
//!   answered with a cookie (Linux `net.ipv4.tcp_syncookies`): nothing is kept,
//!   and the ACK that brings the cookie back makes the connection. Invented
//!   senders then take no place from real ones;
//! * without cookies (sysctl 0, loopback) one more pushes out the oldest of the
//!   sender with the most of them, without a reset.
//!
//! A socket in LISTEN has small buffers; the connection gets large ones when it
//! completes (`Host::grow`).
//!
//! While nothing can be taken the listener has no socket in LISTEN, and the
//! interface drops a SYN for its port (`Interface::add_listening`): the client
//! sends it again and is served once there is room.
//!
//! No kernel dependency: the host tests run it on smoltcp interfaces.

use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicUsize, Ordering};
use smoltcp::iface::{SocketHandle, SocketSet};
use smoltcp::socket::tcp;
use smoltcp::wire::{IpAddress, IpListenEndpoint, IpVersion};

/// Handshakes in progress per listener and stack.
pub(crate) const HALF_OPEN: usize = 64;
/// Upper limit of the backlog, whatever listen(2) and somaxconn say.
pub(crate) const ACCEPT_MAX: usize = 256;
/// A handshake (SYN-RECEIVED) older than this is given up (Linux: five
/// SYN-ACK retries, about a minute).
pub(crate) const SYN_RECV_TIMEOUT_NS: u64 = 60_000_000_000;

/// The backlog a listener gets: `asked` as listen(2) got it (a negative one is
/// a huge one), held to somaxconn.
pub(crate) fn backlog(asked: i32, somaxconn: u32) -> usize {
    ((asked as u32).min(somaxconn) as usize).min(ACCEPT_MAX)
}

/// A connection that took the listener's SYN.
pub struct Pending {
    pub h: SocketHandle,
    /// `monotonic_ns` when it left LISTEN.
    pub since: u64,
    /// Whose it is ([`sender`]).
    pub from: u128,
    /// It is complete and its acceptor was told (`Listen::seq`).
    pub told: bool,
}

/// How many completed connections a listener has on all stacks, and how many of them on this one.
pub struct Share { total: Arc<AtomicUsize>, mine: usize }

impl Share {
    pub fn new(total: Arc<AtomicUsize>) -> Share { Share { total, mine: 0 } }
    fn set(&mut self, n: usize) {
        if n == self.mine { return; }
        self.total.fetch_add(n.wrapping_sub(self.mine), Ordering::Relaxed);
        self.mine = n;
    }
    pub fn total(&self) -> usize { self.total.load(Ordering::Relaxed) }
}

impl Drop for Share {
    fn drop(&mut self) { self.set(0); }
}

impl Listen {
    /// No new handshake is taken.
    fn full(&self) -> bool { self.share.total() > self.backlog }
    /// Connections came or went on another stack since the last [`maintain_one`]: it has to run before a SYN is looked at.
    pub(crate) fn stale(&self) -> bool { self.full() == self.arm.is_some() }
}

/// One listener on one stack (see `listen.rs`).
pub struct Listen {
    pub lid: u32,
    pub ep: IpListenEndpoint,
    /// The family a wildcard listener is restricted to (None: both).
    pub fam: Option<IpVersion>,
    /// See [`backlog`].
    pub backlog: usize,
    /// The completed connections of the listener.
    pub share: Share,
    pub arm: Option<SocketHandle>,
    /// Oldest first.
    pub queue: Vec<Pending>,
    /// EPOLLET edge-seq: a new value each time a queued connection becomes
    /// ready for accept() (0: none ever did). An EPOLLET acceptor is owed one
    /// edge per new connection, also while older ones wait (Linux wakes the
    /// listener for each), and none in between.
    pub seq: u64,
    /// This stack may answer with SYN cookies: every one but loopback.
    pub cookies: bool,
    /// Until when (`monotonic_ns`) a cookie sent for this listener can come back.
    pub cookies_until: u64,
}

/// What the rules need from the server.
pub(crate) trait Host {
    /// A fresh LISTEN socket for `l`, None without memory.
    fn arm(&mut self, set: &mut SocketSet<'static>, l: &Listen) -> Option<SocketHandle>;
    /// The connection `h` of listener `lid` is complete: give it large buffers if there is room for them.
    fn grow(&mut self, set: &mut SocketSet<'static>, lid: u32, h: SocketHandle);
    fn next_seq(&mut self) -> u64;
    /// `net.ipv4.tcp_syncookies`: 0 never, 1 when the handshakes are full, 2 always.
    fn syncookies(&mut self) -> u32;
    /// A queued connection or the arm is gone (diagnostics).
    fn gone(&mut self, l: &Listen, h: SocketHandle, set: &SocketSet<'static>);
}

pub(crate) fn ready_state(st: tcp::State) -> bool { matches!(st, tcp::State::Established | tcp::State::CloseWait) }

/// The sender a handshake is charged to: an IPv4 address, or the /64 an IPv6
/// address is from (a host has all addresses of its /64).
fn sender(a: Option<IpAddress>) -> u128 {
    match a {
        Some(IpAddress::Ipv4(a)) => u32::from_be_bytes(a.0) as u128,
        Some(IpAddress::Ipv6(a)) => u128::from_be_bytes(a.0) >> 64 << 64 | 1 << 32,
        None => 0,
    }
}

/// Which of the handshakes `half` (sender, start) goes when there is one too
/// many: the oldest of the sender that has the most, the oldest of all when
/// every sender has as many.
pub(crate) fn victim(half: &[(u128, u64)]) -> Option<usize> {
    let count = |of: u128| half.iter().filter(|e| e.0 == of).count();
    (0..half.len()).min_by_key(|&i| (core::cmp::Reverse(count(half[i].0)), half[i].1))
}

/// A connection taken off the queue goes back to its place by age. Err: no memory.
pub(crate) fn put_back(l: &mut Listen, p: Pending) -> Result<(), SocketHandle> {
    if l.queue.try_reserve(1).is_err() { return Err(p.h); }
    let at = l.queue.iter().position(|q| q.since > p.since).unwrap_or(l.queue.len());
    l.queue.insert(at, p);
    Ok(())
}

/// Bring one listener up to date after a poll (see `listen.rs`). True when its
/// edge-seq moved, i.e. a queued connection became ready for accept(): the
/// caller must then wake the listener's pollers. This is the only way the
/// listener's poll answer turns readable (a connection only becomes ready in a
/// stack poll, and every stack poll is followed by this), so the seq and the
/// wake are produced by one condition and cannot diverge.
pub(crate) fn maintain_one(set: &mut SocketSet<'static>, dead: &mut Vec<SocketHandle>, l: &mut Listen, now: u64, host: &mut dyn Host) -> bool {
    // The arm took a SYN (or was reset or aborted): it joins the queue.
    if let Some(a) = l.arm {
        let t = set.get::<tcp::Socket>(a);
        match t.state() {
            tcp::State::Listen => {}
            // No memory to queue it: it goes like a lost SYN.
            st if st == tcp::State::Closed || l.queue.try_reserve(1).is_err() => {
                host.gone(l, a, set);
                crate::sockfree::remove(set, dead, a);
                l.arm = None;
            }
            _ => {
                let from = sender(t.remote_endpoint().map(|e| e.addr));
                l.queue.push(Pending { h: a, since: now, from, told: false });
                l.arm = None;
            }
        }
    }
    let (mut half, mut ready) = (0, 0);
    let mut i = 0;
    while i < l.queue.len() {
        let (h, since) = (l.queue[i].h, l.queue[i].since);
        match set.get::<tcp::Socket>(h).state() {
            // An RST during the handshake puts a smoltcp socket back into
            // LISTEN: it is an arm again (or a spare one, dropped).
            tcp::State::Listen if l.arm.is_none() => {
                l.queue.remove(i);
                l.arm = Some(h);
                continue;
            }
            // A spare arm; reset by the peer or aborted by us; a handshake
            // that did not complete in time (no reset: the peer may be back).
            st if matches!(st, tcp::State::Listen | tcp::State::Closed | tcp::State::TimeWait)
                || (st == tcp::State::SynReceived && now.saturating_sub(since) >= SYN_RECV_TIMEOUT_NS) =>
            {
                host.gone(l, h, set);
                crate::sockfree::remove(set, dead, h);
                l.queue.remove(i);
                continue;
            }
            tcp::State::SynReceived => half += 1,
            st if ready_state(st) => ready += 1,
            _ => {}
        }
        i += 1;
    }
    while half > HALF_OPEN {
        let mut at = [0usize; HALF_OPEN + 2];
        let mut of = [(0u128, 0u64); HALF_OPEN + 2];
        let mut n = 0;
        for (i, p) in l.queue.iter().enumerate() {
            if n < at.len() && set.get::<tcp::Socket>(p.h).state() == tcp::State::SynReceived {
                (at[n], of[n]) = (i, (p.from, p.since));
                n += 1;
            }
        }
        let Some(v) = victim(&of[..n]) else { break };
        let p = l.queue.remove(at[v]);
        host.gone(l, p.h, set);
        crate::sockfree::remove(set, dead, p.h);
        half -= 1;
    }
    l.share.set(ready);
    if l.full() {
        // Full: the interface drops SYNs until accept() takes one. Handshakes
        // that are in progress still complete, HALF_OPEN of them at most.
        if let Some(a) = l.arm.take() { crate::sockfree::remove(set, dead, a); }
    } else if l.arm.is_none() {
        // A failed re-arm (no memory) is retried by the next call; the
        // interface drops the SYNs that come in meanwhile.
        l.arm = host.arm(set, l);
    }
    // The arm must come after every queued socket in slot order. Precondition
    // of the swap (loshard depends on it): neither socket has an outstanding
    // pin, since pins (placed frames, reservations) name a socket by handle.
    if let Some(a) = l.arm {
        if let Some(q) = l.queue.iter_mut().max_by_key(|p| p.h).filter(|p| p.h > a) {
            debug_assert!(set.get::<tcp::Socket>(a).pins() == 0 && set.get::<tcp::Socket>(q.h).pins() == 0);
            // The handles keep their slots, the sockets trade places.
            set.swap_sockets(a, q.h);
            l.arm = Some(core::mem::replace(&mut q.h, a));
        }
    }
    if l.cookies {
        let mode = host.syncookies();
        let send = mode == 2 || mode == 1 && half >= HALF_OPEN;
        if send { l.cookies_until = now + smoltcp::seqno::COOKIE_LIFE_MS * 1_000_000; }
        if let Some(a) = l.arm { set.get_mut::<tcp::Socket>(a).set_cookies(send, now < l.cookies_until); }
    }
    // Edges: each queued connection that became ready since the last look.
    let mut moved = false;
    for p in l.queue.iter_mut() {
        if !p.told && ready_state(set.get::<tcp::Socket>(p.h).state()) {
            p.told = true;
            host.grow(set, l.lid, p.h);
            l.seq = host.next_seq();
            moved = true;
        }
    }
    moved
}
