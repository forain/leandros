//! The Ethernet frame device behind a dynamic vif's smoltcp stack (tap, tun
//! and veth ends alike).
//!
//! `rx` was drained from the vif's queue before the stack lock was taken;
//! `tx` is handed on after it is dropped: to the tundev reader for a tap/tun,
//! to the peer end's `rxq` for a veth (see `tunbe::poll_all`).

use super::*;
use alloc::collections::VecDeque;
use alloc::vec::Vec;
use syngate::{Frames, GateRx};

/// The vif as a smoltcp device for one poll: `rx` was drained from the vif's
/// queue before the stack lock was taken, `tx` is delivered after it is dropped.
/// The first `local` frames of `rx` are what this stack sent to itself.
pub(crate) struct FrameDev { rx: VecDeque<Vec<u8>>, pub tx: Vec<Vec<u8>>, mtu: usize, local: usize, was_local: bool }
impl FrameDev {
    pub(crate) fn new(rx: VecDeque<Vec<u8>>, local: usize, mtu: usize) -> Self { Self { rx, tx: Vec::new(), mtu, local, was_local: false } }
}
pub struct FrameTx<'a>(&'a mut Vec<Vec<u8>>);

/// Let `f` write a frame of `len` bytes that will not be sent (no memory for it): smoltcp's transmit token has no way
/// to refuse a frame once taken.
pub(crate) fn into_scratch<R>(len: usize, f: impl FnOnce(&mut [u8]) -> R) -> R {
    static SCRATCH: spin::Mutex<[u8; 65535 + 14 + 64]> = spin::Mutex::new([0; 65535 + 14 + 64]);
    let mut sc = SCRATCH.lock();
    let n = len.min(sc.len());
    f(&mut sc[..n])
}

impl<'a> smoltcp::phy::TxToken for FrameTx<'a> {
    fn consume<R, F>(self, len: usize, f: F) -> R where F: FnOnce(&mut [u8]) -> R {
        let mut buf = alloc::vec::Vec::new();
        if buf.try_reserve_exact(len).is_err() || self.0.try_reserve(1).is_err() {
            return into_scratch(len, f); // no memory: packet loss
        }
        buf.resize(len, 0);
        let r = f(&mut buf);
        self.0.push(buf);
        r
    }
}

impl smoltcp::phy::Device for FrameDev {
    type RxToken<'a> = GateRx;
    type TxToken<'a> = FrameTx<'a>;

    fn receive(&mut self, _ts: Instant) -> Option<(Self::RxToken<'_>, Self::TxToken<'_>)> {
        let f = self.rx.pop_front()?;
        self.was_local = self.local > 0;
        self.local = self.local.saturating_sub(1);
        Some((GateRx(f, None), FrameTx(&mut self.tx)))
    }
    fn transmit(&mut self, _ts: Instant) -> Option<Self::TxToken<'_>> {
        if self.tx.len() >= 256 { None } else { Some(FrameTx(&mut self.tx)) }
    }
    fn capabilities(&self) -> smoltcp::phy::DeviceCapabilities {
        let mut caps = smoltcp::phy::DeviceCapabilities::default();
        caps.max_transmission_unit = self.mtu + 14;
        caps.medium = smoltcp::phy::Medium::Ethernet;
        caps
    }
}

impl Frames for FrameDev {
    fn frame<'a>(mut rx: GateRx) -> Vec<u8> where Self: 'a { core::mem::take(&mut rx.0) }
    fn token(&mut self) -> FrameTx<'_> { FrameTx(&mut self.tx) }
    fn via(&self) -> Option<Sid> { self.was_local.then_some(LO) }
}

