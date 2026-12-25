//! The stack of a network card that is set down: the timers of its connections go on, and nothing leaves the card.
//!
//! As on Linux, a program that waits on such a card gets its time-out, and a closed connection goes away. Multicast
//! reports are not made here: those that wait go out when the card is up again.

use smoltcp::iface::{Interface, SocketSet};
use smoltcp::phy::{Device, DeviceCapabilities, Medium};
use smoltcp::time::{Duration, Instant};

/// The least time between two passes over a card that is down. Work that only a card that is up can finish (a report,
/// a held answer) would ask for the next pass at once.
pub(crate) const PASS_MIN: Duration = Duration::from_millis(100);

/// Receives nothing and loses what it is given.
struct DownDev;
struct NoRx;
struct Lost;

impl smoltcp::phy::RxToken for NoRx {
    fn consume<R, F: FnOnce(&mut [u8]) -> R>(self, f: F) -> R { f(&mut []) }
}
impl smoltcp::phy::TxToken for Lost {
    fn consume<R, F: FnOnce(&mut [u8]) -> R>(self, len: usize, f: F) -> R { crate::framedev::into_scratch(len, f) }
}
impl Device for DownDev {
    type RxToken<'a> = NoRx;
    type TxToken<'a> = Lost;
    fn receive(&mut self, _: Instant) -> Option<(NoRx, Lost)> { None }
    fn transmit(&mut self, _: Instant) -> Option<Lost> { Some(Lost) }
    fn capabilities(&self) -> DeviceCapabilities {
        let mut c = DeviceCapabilities::default();
        c.max_transmission_unit = 1514;
        c.medium = Medium::Ethernet;
        c
    }
}

/// One pass. Returns whether something was sent (and lost).
pub(crate) fn pass(i: &mut Interface, sockets: &mut SocketSet<'_>, now: Instant) -> bool {
    i.poll_timers(now, &mut DownDev, sockets)
}

/// When the next pass is due.
pub(crate) fn next(i: &mut Interface, sockets: &SocketSet<'_>, now: Instant) -> Option<Duration> {
    i.poll_delay(now, sockets).map(|d| d.max(PASS_MIN))
}
