//! Loopback observer gate (lane lotap). No behaviour change: this only
//! records whether anything besides smoltcp's own sockets can see a frame on a
//! loopback stack, so a later fast path that hands TCP payload over without
//! building a frame (`placed` segments) knows when it must not.
//!
//! Observers today: raw ICMP sockets (`icmp::Endpoint::Raw`, the only raw
//! sockets user space can open; they sit in the stack's socket set and are
//! offered every ICMP packet). nftables runs in `NicDevice`, never on
//! `LoopDev`; `LoopDev::push` (the multicast local copy and injected test
//! frames) queues ready-made frames and is not a TCP data path. A future
//! raw-TCP/ALL socket or packet tap must register here too.
//!
//! The record is the set of observer handles itself (not a bare count), so a
//! double close or a reused handle cannot drive it negative or leave it stuck.

extern crate alloc;

use smoltcp::iface::SocketHandle;
use core::sync::atomic::{AtomicU32, Ordering};

/// Observers sitting on loopback stacks, across all of them (`NetStack::add_raw` / `remove_socket`).
static LO_OBSERVERS: AtomicU32 = AtomicU32::new(0);
pub fn obs_add() { LO_OBSERVERS.fetch_add(1, Ordering::AcqRel); }
pub fn obs_sub() { LO_OBSERVERS.fetch_sub(1, Ordering::AcqRel); }
/// Something observes loopback frames: new loopback flows stay on `LO` (never in a shard).
pub fn lo_observed() -> bool { LO_OBSERVERS.load(Ordering::Acquire) != 0 }

#[derive(Default)]
pub struct Tap {
    raw: alloc::vec::Vec<SocketHandle>,
}

impl Tap {
    pub const fn new() -> Self { Self { raw: alloc::vec::Vec::new() } }
    /// A raw observer socket `h` was added to this stack.
    pub fn note_open(&mut self, h: SocketHandle) { if !self.raw.contains(&h) { self.raw.push(h); } }
    /// Socket `h` left this stack (any kind); true if it was an observer.
    pub fn note_close(&mut self, h: SocketHandle) -> bool {
        match self.raw.iter().position(|&x| x == h) { Some(i) => { self.raw.swap_remove(i); true } None => false }
    }
    pub fn observers(&self) -> usize { self.raw.len() }
    /// No raw socket or tap sees this stack's frames.
    pub fn lo_plain(&self) -> bool { self.raw.is_empty() }
}
