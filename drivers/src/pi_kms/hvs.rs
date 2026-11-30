//! Firmware display state: what the VideoCore left running on each HVS channel / pixelvalve
//! (pure over a `Regs` trait so host tests feed measured register images).

use super::dlist::{self, ListInfo};
use super::pv::{self, PvTiming};
use super::regs::*;

pub trait Regs {
    fn rd(&self, off: usize) -> u32;
}

/// One HVS channel as the firmware left it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ChannelState {
    pub n: usize,
    pub ctrl0: u32,
    pub ctrl1: u32,
    pub lptrs: u32,
    pub cob: u32,
    pub status: u32,
    pub dl: u32,
    pub enabled: bool,
    pub mode: u32,
    pub width: u32,
    pub lines: u32,
}

pub fn read_channel(hvs: &impl Regs, n: usize) -> ChannelState {
    let ctrl0 = hvs.rd(ch(n, CH_CTRL0));
    let status = hvs.rd(ch(n, CH_STATUS));
    ChannelState {
        n, ctrl0, ctrl1: hvs.rd(ch(n, CH_CTRL1)), lptrs: hvs.rd(ch(n, CH_LPTRS)), cob: hvs.rd(ch(n, CH_COB)),
        status, dl: hvs.rd(ch(n, CH_DL)),
        enabled: ctrl0 & CTRL0_ENB != 0,
        mode: (status >> STATUS_MODE_SHIFT) & 3,
        width: ((ctrl0 >> 16) & 0x1fff) + 1,
        lines: (ctrl0 & 0x1fff) + 1,
    }
}

impl ChannelState {
    pub fn head(&self) -> usize { (self.lptrs & LPTRS_HEAD_MASK) as usize }
    pub fn lact(&self) -> usize { (self.dl & DL_LACT_MASK) as usize }
    pub fn running(&self) -> bool { self.enabled && self.mode == MODE_RUN }
    pub fn frcnt(&self) -> u32 { (self.status >> 16) & 0x3f }
}

pub fn read_pv_timing(pv: &impl Regs) -> PvTiming {
    pv::decode(pv.rd(PV_HORZA), pv.rd(PV_HORZB), pv.rd(PV_VERTA), pv.rd(PV_VERTB))
}

/// Why a channel is (not) adoptable.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Adopt {
    Yes,
    ChannelStopped,
    PvStopped,
    HdmiInactive,
    ListOutOfRange,
    ListInvalid,
    NotOnePlane,
    SizeMismatch,
}

impl Adopt {
    pub fn text(self) -> &'static str {
        match self {
            Adopt::Yes => "yes",
            Adopt::ChannelStopped => "channel not enabled/running",
            Adopt::PvStopped => "pixelvalve not running video",
            Adopt::HdmiInactive => "hdmi port inactive",
            Adopt::ListOutOfRange => "list head outside dlist RAM",
            Adopt::ListInvalid => "list does not walk",
            Adopt::NotOnePlane => "not a single unity linear plane",
            Adopt::SizeMismatch => "plane size differs from channel size",
        }
    }
}

/// Everything learned about one adoptable port.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Port {
    pub ch: ChannelState,
    pub timing: PvTiming,
    pub list: ListInfo,
    pub primary: dlist::PlaneInfo,
    /// The firmware's plane words (for `dlist::build_primary`).
    pub fw_words: [u32; dlist::PLANE_WORDS],
}

/// Decide whether the channel can be adopted, reading the firmware list through `dl(word)`.
/// `dlist_words` is the dlist RAM size (SCALER6D_CXM_SIZE).
pub fn assess(chan: &ChannelState, pv_control: u32, pv_vcontrol: u32, hdmi_active: bool, timing: PvTiming,
              dlist_words: usize, dl: impl Fn(usize) -> u32) -> Result<Port, Adopt> {
    if !chan.running() { return Err(Adopt::ChannelStopped); }
    if !pv::pv_running(pv_control, pv_vcontrol) { return Err(Adopt::PvStopped); }
    if !hdmi_active { return Err(Adopt::HdmiInactive); }
    let head = chan.head();
    let lim = dlist_words.min(DLIST_ADDR_WORDS);
    if head + dlist::PLANE_WORDS + 1 > lim { return Err(Adopt::ListOutOfRange); }
    let n = dlist::MAX_WORDS.min(lim - head);
    let mut snap = [0u32; dlist::MAX_WORDS];
    for (i, w) in snap.iter_mut().enumerate().take(n) { *w = dl(head + i); }
    let li = dlist::walk(&snap[..n]).map_err(|_| Adopt::ListInvalid)?;
    let primary = dlist::primary_of(&li).ok_or(Adopt::NotOnePlane)?;
    if primary.src_w != chan.width || primary.src_h != chan.lines { return Err(Adopt::SizeMismatch); }
    let mut fw_words = [0u32; dlist::PLANE_WORDS];
    fw_words.copy_from_slice(&snap[primary.at..primary.at + dlist::PLANE_WORDS]);
    Ok(Port { ch: *chan, timing, list: li, primary, fw_words })
}
