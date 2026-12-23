//! Connections that end with a reset, until it has left.
//!
//! smoltcp sends the RST of an aborted socket on a later poll, and not at all
//! while the card's queue is full or the neighbour is unknown. So the socket
//! outlives its descriptor, but as little of it as possible: without its rings,
//! for a limited time, and only so many of them for each stack.

use alloc::vec::Vec;
use smoltcp::iface::{SocketHandle, SocketSet};
use smoltcp::socket::tcp;

/// Ticks (10 ms) that a reset may wait to be sent.
const WAIT: u64 = 3 * 100;
/// Resets that may wait in one stack. One more, and the oldest is given up.
pub(crate) const MAX: usize = 128;

pub(crate) struct ResetQ(Vec<(SocketHandle, u64)>);

/// Abort the connection and free its rings. True if a reset is to be sent: not
/// for an attempt the peer has not answered, nor for a connection that has
/// already ended (Linux tcp_need_reset). If false, the socket can go at once.
pub(crate) fn abort(t: &mut tcp::Socket<'static>) -> bool {
    let sends = t.remote_endpoint().is_some()
        && !matches!(t.state(), tcp::State::Closed | tcp::State::Listen | tcp::State::SynSent | tcp::State::TimeWait);
    t.abort_and_free();
    sends
}

impl ResetQ {
    pub const fn new() -> Self { ResetQ(Vec::new()) }

    #[cfg(test)]
    pub fn len(&self) -> usize { self.0.len() }

    /// Keep `h` until its reset is out. The answer is a socket to free instead:
    /// the oldest one here, or `h` itself if there is no memory.
    #[must_use]
    pub fn push(&mut self, h: SocketHandle, now: u64) -> Option<SocketHandle> {
        let oldest = if self.0.len() >= MAX { Some(self.0.remove(0).0) } else { None };
        if self.0.try_reserve(1).is_err() { return Some(h); }
        self.0.push((h, now + WAIT));
        oldest
    }

    /// Take out a socket whose reset has left, or has waited too long.
    pub fn next_done(&mut self, set: &SocketSet<'static>, now: u64) -> Option<SocketHandle> {
        // A socket that was aborted knows its peer until the RST is sent.
        let i = self.0.iter().position(|&(h, until)| now >= until
            || set.try_get::<tcp::Socket>(h).map_or(true, |t| t.remote_endpoint().is_none()))?;
        Some(self.0.remove(i).0)
    }
}
