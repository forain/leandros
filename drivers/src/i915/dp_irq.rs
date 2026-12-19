//! DP short-pulse (IRQ_HPD) policy, pure so it has host tests (lane hpddp).
//! Mirrors Linux `intel_dp_short_pulse` / `intel_dp_detect_dpcd`: read DPCD
//! 0x200..0x205, ack the service IRQ vector, and decide whether the pulse is
//! (a) a hidden unplug/plug behind a branch device (SINK_COUNT changed: treat
//! as a long pulse, full detect + uevent), (b) a link loss (retrain) or (c)
//! nothing to do.

/// DPCD address of SINK_COUNT; the service block is 0x200..0x205.
pub const SERVICE_ADDR: u32 = 0x200;
pub const SERVICE_LEN: usize = 6;
/// DEVICE_SERVICE_IRQ_VECTOR (write-1-to-clear).
pub const IRQ_VECTOR_ADDR: u32 = 0x201;

/// SINK_COUNT from DPCD 0x200: bits 5:0 plus bit 7 as bit 6.
pub fn sink_count(b0: u8) -> u8 { (b0 & 0x3f) | ((b0 & 0x80) >> 1) }

/// A DP branch device (dongle/hub) with no sink behind it is a disconnected
/// connector: DPCD 0x005 DOWNSTREAMPORT_PRESENT set and SINK_COUNT 0.
pub fn branch_disconnected(dpcd5: u8, sink_count_byte: u8) -> bool {
    dpcd5 & 1 != 0 && sink_count(sink_count_byte) == 0
}

/// Lane status 0x202..0x203 (CR | EQ | SYMBOL_LOCKED per lane) and 0x204
/// (INTERLANE_ALIGN_DONE) say the `lanes`-lane link is still trained.
pub fn link_ok(st: &[u8; SERVICE_LEN], lanes: u32) -> bool {
    if lanes == 0 { return true; }
    for i in 0..lanes.min(4) as usize {
        let nib = (st[2 + i / 2] >> (4 * (i % 2))) & 7;
        if nib != 7 { return false; }
    }
    st[4] & 1 != 0
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Pulse {
    /// Nothing the driver acts on.
    Ignore,
    /// Link status says the trained link broke: retrain.
    Retrain,
    /// SINK_COUNT changed: full detect + uevent, as a long pulse.
    FullDetect,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Decision {
    pub pulse: Pulse,
    /// Bits to write back to 0x201 (acks the vector); 0 = no write.
    pub ack: u8,
    /// The SINK_COUNT now seen (store it as the new previous value).
    pub sink_count: u8,
}

/// `prev` is the SINK_COUNT stored at the last detect (None: never probed, so
/// no change can be claimed). `lanes` is the lit link width, 0 when the link
/// is not up (then link status is not judged).
pub fn short_pulse(prev: Option<u8>, st: &[u8; SERVICE_LEN], lanes: u32) -> Decision {
    let sc = sink_count(st[0]);
    let ack = st[1];
    let pulse = if prev.map_or(false, |p| p != sc) { Pulse::FullDetect }
        else if !link_ok(st, lanes) { Pulse::Retrain }
        else { Pulse::Ignore };
    Decision { pulse, ack, sink_count: sc }
}
