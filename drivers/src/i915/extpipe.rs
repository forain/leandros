//! Extra-pipe (B/C) sequencer for the HP laptop's external ports (lane
//! lapmulti-hdmi, design artifacts lapmulti-design.md §1/§3/§6.1).
//!
//! Hardware-independent: everything goes through `DispHw` (real MMIO,
//! `sim::SimHw`, host tests).

use alloc::vec::Vec;
use core::sync::atomic::{AtomicU32, Ordering};

use super::disphw::DispHw;

/// Why an extra-pipe operation failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExtErr {
    Inval, Busy, NoPll, Power, PllLock, TransState, DdiIdle, Wm, NoDdb, Timeout, Tripped, Unsupported,
}

impl ExtErr {
    /// The errno the DRM glue returns.
    pub fn errno(self) -> i32 {
        match self {
            ExtErr::Inval | ExtErr::Wm | ExtErr::NoDdb | ExtErr::Unsupported => 22,
            ExtErr::Busy => 16,
            _ => 5,
        }
    }
}

/// Link state of a lit port, as `PortDriver::check_link` reports it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LinkState { Good, Bad, Gone }

/// One per output type (HDMI here, DP in lane lapmulti-dp). The manager calls
/// the stages in Linux's order: pre_enable (PLL, clocks, timings, DDI mode),
/// DDB move, enable (plane, transcoder, DDI buffer), later disable
/// (plane, transcoder) and post_disable (DDI buffer, clocks, PLL).
pub trait PortDriver {
    fn pre_enable(&mut self, h: &dyn DispHw) -> Result<(), ExtErr>;
    fn enable(&mut self, h: &dyn DispHw) -> Result<(), ExtErr>;
    fn disable(&mut self, h: &dyn DispHw);
    fn post_disable(&mut self, h: &dyn DispHw);
    /// A DP short pulse (or a long pulse with the sink present). HDMI: Good.
    fn check_link(&mut self, h: &dyn DispHw) -> LinkState;
}

static HPD_EVENTS: AtomicU32 = AtomicU32::new(0);
static HPD_LAST: AtomicU32 = AtomicU32::new(0);

/// outputs.rs's `hpd_thread` calls this after every reprobe of an external
/// DDI (`ddi` 1 = B, 2 = C). HDMI: bookkeeping only. The DP branch
/// (retrain / link BAD) is lane lapmulti-dp's.
pub fn hpd_event(ddi: u32, long_pulse: bool, connected: bool) {
    HPD_EVENTS.fetch_add(1, Ordering::Relaxed);
    HPD_LAST.store(ddi | (long_pulse as u32) << 8 | (connected as u32) << 9, Ordering::Relaxed);
}

/// (events seen, last packed event) for /proc/i915 and tests.
pub fn hpd_stats() -> (u32, u32) { (HPD_EVENTS.load(Ordering::Relaxed), HPD_LAST.load(Ordering::Relaxed)) }

#[allow(dead_code)]
fn _keep(_: Vec<u8>) {}
