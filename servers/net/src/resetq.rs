//! Connections that end with a reset, until it has left.
//!
//! smoltcp sends the RST of an aborted socket on a later poll, and not at all
//! while the card's queue is full or the neighbour is unknown. So the socket
//! outlives its descriptor, but as little of it as possible: without its rings,
//! for a limited time, and only so many that cannot leave for each stack.

use alloc::vec::Vec;
use smoltcp::iface::{SocketHandle, SocketSet};
use smoltcp::socket::tcp;

/// Ticks (10 ms) that a reset may wait to be sent.
const WAIT: u64 = 3 * 100;
/// Ticks after which a reset that is still here counts as one that cannot leave.
const STUCK: u64 = 50;
/// Resets of that kind that one stack keeps; beyond, the oldest ones of the user
/// who has the most are given up, so that one user's cannot push out another's. The
/// newer ones need no limit of their own: each was an established connection,
/// with rings, a moment ago.
pub(crate) const MAX: usize = 128;

/// The sockets, when each was aborted and for which user, the oldest first.
pub(crate) struct ResetQ(Vec<(SocketHandle, u64, u32)>);

/// Abort the connection and free its rings. True if a reset is to be sent: not
/// for an attempt the peer has not answered, nor for a connection that has
/// already ended (Linux tcp_need_reset). If false, the socket can go at once.
pub(crate) fn abort(t: &mut tcp::Socket<'static>) -> bool {
    let sends = t.remote_endpoint().is_some()
        && !matches!(t.state(), tcp::State::Closed | tcp::State::Listen | tcp::State::SynSent | tcp::State::TimeWait);
    t.abort_and_free();
    sends
}

/// True once the reset of `h` has left (or the socket is gone).
pub(crate) fn sent(set: &SocketSet<'static>, h: SocketHandle) -> bool {
    // A socket that was aborted knows its peer until the RST is sent.
    set.try_get::<tcp::Socket>(h).map_or(true, |t| t.remote_endpoint().is_none())
}

impl ResetQ {
    pub const fn new() -> Self { ResetQ(Vec::new()) }

    #[cfg(test)]
    pub fn len(&self) -> usize { self.0.len() }

    /// Make room for `n` sockets in time, for the end of a process that has no
    /// memory left.
    pub fn reserve(&mut self, n: usize) {
        if self.0.capacity() < n { let _ = self.0.try_reserve((n | 63) + 1 - self.0.len()); }
    }

    /// Keep `h`, which was `uid`'s, until its reset is out. False if there is no memory for that.
    /// Nothing else is given up for it: no poll may have seen the others yet.
    #[must_use]
    pub fn push(&mut self, h: SocketHandle, now: u64, uid: u32) -> bool {
        if self.0.try_reserve(1).is_err() { return false; }
        self.0.push((h, now, uid));
        true
    }

    /// After a poll: `end(h, give_up)` frees `h` if its reset has left or
    /// `give_up` is set, and tells whether it did.
    pub fn polled(&mut self, now: u64, mut end: impl FnMut(SocketHandle, bool) -> bool) {
        self.0.retain(|&(h, since, _)| !end(h, now >= since + WAIT));
        let stuck = self.0.iter().take_while(|e| now >= e.1 + STUCK).count();
        let over = stuck.saturating_sub(MAX);
        if over == 0 { return; }
        // How many each user has and loses, in the order of their oldest ones.
        let mut users: Vec<(u32, usize, usize)> = Vec::new();
        for &(_, _, uid) in &self.0[..stuck] {
            if let Some(u) = users.iter_mut().find(|u| u.0 == uid) { u.1 += 1; continue; }
            if users.try_reserve(1).is_err() {
                // No memory to tell them apart: the oldest go.
                for (h, ..) in self.0.drain(..over) { end(h, true); }
                return;
            }
            users.push((uid, 1, 0));
        }
        for _ in 0..over {
            // The last maximum from the back: with equal numbers the one with the oldest reset.
            if let Some(u) = users.iter_mut().rev().max_by_key(|u| u.1) { u.1 -= 1; u.2 += 1; }
        }
        let mut left = over;
        self.0.retain(|&(h, _, uid)| {
            if left == 0 { return true; }
            let Some(u) = users.iter_mut().find(|u| u.0 == uid && u.2 != 0) else { return true };
            u.2 -= 1;
            left -= 1;
            end(h, true);
            false
        });
    }
}
