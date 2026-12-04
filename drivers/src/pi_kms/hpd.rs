//! HDMI hot-plug detect policy for `pi_kms` (pure, host-tested): the `HDMI_HOTPLUG` CONNECTED bit
//! (`vc5_hdmi_hp_detect`) is polled, a change must hold for `DEBOUNCE_NS` before it counts, and a
//! port that flaps more than `STORM_MAX` times within `STORM_WINDOW_NS` stops raising uevents until
//! it has been quiet for a whole window (the state is still tracked).

pub const DEBOUNCE_NS: u64 = 200_000_000;
pub const POLL_NS: u64 = 100_000_000;
pub const STORM_WINDOW_NS: u64 = 10_000_000_000;
pub const STORM_MAX: usize = 6;
/// With the aon_intr IRQ live the poll only samples this often (a missed edge is caught here).
pub const FALLBACK_POLL_NS: u64 = 1_000_000_000;
/// IRQ storm gate: more than `IRQ_STORM_MAX` edges in one `IRQ_WINDOW_NS` window unmasks nothing more.
pub const IRQ_WINDOW_NS: u64 = 100_000_000;
pub const IRQ_STORM_MAX: u32 = 20;

/// How long the HPD thread waits for the next IRQ (or the sample): the 100 ms poll without a live
/// IRQ or while a change is still being debounced, the slow fallback otherwise.
pub fn next_wait_ns(irq_live: bool, settling: bool) -> u64 {
    if irq_live && !settling { FALLBACK_POLL_NS } else { POLL_NS }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GateOut { Ok, Storm }

/// Counts aon_intr edges per window; once tripped it stays tripped (the caller masks the sources
/// and goes back to the 100 ms poll).
#[derive(Clone, Copy, Debug)]
pub struct IrqGate { start: u64, count: u32, tripped: bool }

impl IrqGate {
    pub const fn new() -> IrqGate { IrqGate { start: 0, count: 0, tripped: false } }
    pub fn feed(&mut self, now: u64, edges: u32) -> GateOut {
        if self.tripped { return GateOut::Storm; }
        if now.wrapping_sub(self.start) >= IRQ_WINDOW_NS { self.start = now; self.count = 0; }
        self.count = self.count.saturating_add(edges);
        if self.count > IRQ_STORM_MAX { self.tripped = true; return GateOut::Storm; }
        GateOut::Ok
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Out {
    None,
    /// First sample of the port: the state to adopt silently (no uevent).
    Initial { connected: bool },
    /// A debounced change. `uevent`: tell userspace (false while the port is storming).
    Changed { connected: bool, uevent: bool },
}

#[derive(Clone, Copy, Debug)]
pub struct Hpd {
    stable: Option<bool>,
    cand: bool,
    cand_since: u64,
    changes: [u64; STORM_MAX],
    n: usize,
    pub storming: bool,
    pub suppressed: u32,
}

impl Hpd {
    pub const fn new() -> Hpd {
        Hpd { stable: None, cand: false, cand_since: 0, changes: [0; STORM_MAX], n: 0, storming: false, suppressed: 0 }
    }
    pub fn connected(&self) -> Option<bool> { self.stable }
    /// A change is being debounced (the sample cadence must stay fast).
    pub fn settling(&self) -> bool { self.stable.map_or(false, |s| self.cand != s) }

    fn recent(&self, now: u64) -> usize {
        self.changes[..self.n].iter().filter(|&&t| now.wrapping_sub(t) < STORM_WINDOW_NS).count()
    }

    pub fn feed(&mut self, raw: bool, now: u64) -> Out {
        let Some(stable) = self.stable else {
            self.stable = Some(raw);
            self.cand = raw;
            return Out::Initial { connected: raw };
        };
        // Quiet for a whole window: the storm is over.
        if self.storming && self.recent(now) == 0 { self.storming = false; self.n = 0; }
        if raw == stable { self.cand = stable; return Out::None; }
        if raw != self.cand { self.cand = raw; self.cand_since = now; return Out::None; }
        if now.wrapping_sub(self.cand_since) < DEBOUNCE_NS { return Out::None; }
        // A confirmed change.
        self.stable = Some(raw);
        let live: [u64; STORM_MAX] = {
            let mut a = [0u64; STORM_MAX];
            let mut k = 0;
            for &t in &self.changes[..self.n] { if now.wrapping_sub(t) < STORM_WINDOW_NS { a[k] = t; k += 1; } }
            self.n = k;
            a
        };
        self.changes = live;
        if self.n == STORM_MAX { self.changes.copy_within(1.., 0); self.n -= 1; }
        self.changes[self.n] = now;
        self.n += 1;
        if self.n >= STORM_MAX { self.storming = true; }
        let uevent = !self.storming;
        if !uevent { self.suppressed += 1; }
        Out::Changed { connected: raw, uevent }
    }
}

/// Which HDMI1 action a debounced event asks of the exerciser.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Port1 { Idle, BringUp, TearDown }

/// `up`: the port is currently scanning out; `armed`: the exerciser knob is on.
pub fn port1_action(out: Out, up: bool, armed: bool) -> Port1 {
    match out {
        Out::Changed { connected: true, .. } | Out::Initial { connected: true } if armed && !up => Port1::BringUp,
        Out::Changed { connected: false, .. } if up => Port1::TearDown,
        _ => Port1::Idle,
    }
}
