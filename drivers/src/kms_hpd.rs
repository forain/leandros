//! Hot-plug detect policy, pure and arch-neutral (host-tested in `drivers/i915-tests`).
//!
//! The i915 `i915-hpd` thread is a thin MMIO shell around this: it feeds in the decoded pulses and
//! the live line level with a monotonic clock, and acts on the verdicts. The rules follow Linux:
//! SPT per-port pulse decode (`spt_port_hotplug_long_detect`), debounce then sample the live bit,
//! an unplug is reported at once unless we modeset that port ourselves a moment ago (the sink
//! then drops HPD while it resyncs), and `intel_hpd_irq_storm_detect` for runaway pins.
//! `epoch_changed` is `drm_connector.epoch_counter`: any change of presence, EDID, modes or DP rate.

/// One decoded pulse on a port.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Pulse { None, Short, Long }

/// Decode a SHOTPLUG_CTL status word: port B = [1:0], C = [9:8], D = [17:16]; bit 1 = long, bit 0 = short.
/// Returns indexed by `ddi - 1` (B, C, D). A long pulse wins when both bits are set.
pub fn decode(status: u32) -> [Pulse; 3] {
    let f = |shift: u32| match (status >> shift) & 3 {
        0 => Pulse::None,
        1 => Pulse::Short,
        _ => Pulse::Long,
    };
    [f(0), f(8), f(16)]
}

/// Port E lives in SHOTPLUG_CTL2 [1:0] with the same encoding.
pub fn decode_e(status2: u32) -> Pulse { decode(status2)[0] }

/// Tunables (cmdline knobs `i915.hpd_debounce_ms`, `i915.hpd_settle_ms`).
#[derive(Clone, Copy, Debug)]
pub struct Params {
    pub debounce_ms: u64,
    /// Flap window after our own modeset of that port: a low that returns high within it is the
    /// sink resyncing (absorbed); a low that persists past it is a real unplug, reported at once.
    /// Kept short so an unplug is still reported within ~500 ms of the debounce.
    pub settle_ms: u64,
    /// A modeset counts as "recent" for this long.
    pub modeset_recent_ms: u64,
    /// More than this many pulses on a pin within `storm_window_ms` masks the pin.
    pub storm_max: u32,
    pub storm_window_ms: u64,
    pub storm_rearm_ms: u64,
    /// Full detect cadence for a storm-masked pin.
    pub poll_ms: u64,
}

impl Params {
    pub const DEFAULT: Params = Params {
        debounce_ms: 100, settle_ms: 200, modeset_recent_ms: 10_000,
        storm_max: 50, storm_window_ms: 1000, storm_rearm_ms: 120_000, poll_ms: 10_000,
    };
}

/// What to do after the debounce for a port that saw a long pulse or a live-bit change.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Verdict {
    /// Reprobe now (plug or genuine unplug).
    Reprobe,
    /// Line is low right after our own modeset: wait `ms`, then call `verdict` again with `after_settle`.
    Settle { ms: u64 },
    /// Dropped and came back during the settle: not an unplug.
    Absorbed,
}

#[derive(Clone, Copy, Default)]
struct Pin {
    last_modeset_ms: Option<u64>,
    win_start_ms: u64,
    win_count: u32,
    masked_since_ms: Option<u64>,
    next_poll_ms: u64,
    storms: u32,
}

/// Per-pin policy state for DDI B, C, D.
pub struct Hpd { p: Params, pins: [Pin; 3] }

/// A storm verdict for one pulse.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Storm { No, /** The pin just got masked. */ Masked, /** Already masked: pulse ignored. */ Ignored }

impl Hpd {
    pub const fn new(p: Params) -> Hpd {
        const P: Pin = Pin { last_modeset_ms: None, win_start_ms: 0, win_count: 0, masked_since_ms: None, next_poll_ms: 0, storms: 0 };
        Hpd { p, pins: [P; 3] }
    }

    pub fn params(&self) -> Params { self.p }

    fn pin(&mut self, ddi: u32) -> Option<&mut Pin> { self.pins.get_mut((ddi as usize).wrapping_sub(1)) }

    /// We lit or retrained `ddi` at `now_ms`.
    pub fn note_modeset(&mut self, ddi: u32, now_ms: u64) {
        if let Some(p) = self.pin(ddi) { p.last_modeset_ms = Some(now_ms); }
    }

    /// Count a pulse on `ddi`; returns whether the pin must be masked (storm).
    pub fn pulse(&mut self, ddi: u32, now_ms: u64) -> Storm { self.pulse_n(ddi, 1, now_ms) }

    /// Count `n` raw IRQ pulses seen on `ddi` since the last call (the thread wakes once per
    /// debounce, so merged status words would hide a storm).
    pub fn pulse_n(&mut self, ddi: u32, n: u32, now_ms: u64) -> Storm {
        let (max, win, poll) = (self.p.storm_max, self.p.storm_window_ms, self.p.poll_ms);
        let Some(p) = self.pin(ddi) else { return Storm::No };
        if p.masked_since_ms.is_some() { return Storm::Ignored; }
        if p.win_count == 0 || now_ms.saturating_sub(p.win_start_ms) > win {
            p.win_start_ms = now_ms;
            p.win_count = 0;
        }
        p.win_count = p.win_count.saturating_add(n);
        if p.win_count > max {
            p.masked_since_ms = Some(now_ms);
            p.next_poll_ms = now_ms + poll;
            p.storms += 1;
            p.win_count = 0;
            return Storm::Masked;
        }
        Storm::No
    }

    pub fn masked(&self, ddi: u32) -> bool {
        self.pins.get((ddi as usize).wrapping_sub(1)).map_or(false, |p| p.masked_since_ms.is_some())
    }

    pub fn storms(&self, ddi: u32) -> u32 {
        self.pins.get((ddi as usize).wrapping_sub(1)).map_or(0, |p| p.storms)
    }

    /// Re-arm masked pins whose delay elapsed; returns the DDI mask (bit per ddi) to unmask.
    pub fn rearm_due(&mut self, now_ms: u64) -> u32 {
        let d = self.p.storm_rearm_ms;
        let mut m = 0;
        for (i, p) in self.pins.iter_mut().enumerate() {
            if let Some(t) = p.masked_since_ms {
                if now_ms.saturating_sub(t) >= d { p.masked_since_ms = None; m |= 2 << i; }
            }
        }
        m
    }

    /// Masked pins due for a full detect now (no trustworthy pulses); bit per ddi.
    pub fn poll_due(&mut self, now_ms: u64) -> u32 {
        let d = self.p.poll_ms;
        let mut m = 0;
        for (i, p) in self.pins.iter_mut().enumerate() {
            if p.masked_since_ms.is_some() && now_ms >= p.next_poll_ms { p.next_poll_ms = now_ms + d; m |= 2 << i; }
        }
        m
    }

    /// After the debounce, with the sampled live level of `ddi`. `after_settle` is true when the
    /// caller already waited the settle time (the level is the one after it).
    pub fn verdict(&mut self, ddi: u32, live: bool, was_live: bool, now_ms: u64, after_settle: bool) -> Verdict {
        let (settle, recent) = (self.p.settle_ms, self.p.modeset_recent_ms);
        let Some(p) = self.pin(ddi) else { return Verdict::Reprobe };
        if after_settle {
            return if live && !was_live { Verdict::Reprobe } else if live { Verdict::Absorbed } else { Verdict::Reprobe };
        }
        let ours = p.last_modeset_ms.map_or(false, |t| now_ms.saturating_sub(t) <= recent);
        if !live && was_live && ours { Verdict::Settle { ms: settle } } else { Verdict::Reprobe }
    }
}

/// Fingerprint of what a connector reported; a uevent is due iff it changed (Linux epoch counter).
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct ConnSig { pub connected: bool, pub edid_hash: u32, pub nmodes: u32, pub dp_khz: u32 }

pub fn epoch_changed(old: &ConnSig, new: &ConnSig) -> bool { old != new }

/// Probe attempts per connector (the first plus four retries) before a failed EDID read is believed.
pub const PROBE_ATTEMPTS: u8 = 5;

/// Delay before the next EDID retry after `fails` consecutive unclean probes (1-based): 100/200/400/800 ms.
pub fn edid_retry_delay_ms(fails: u8) -> u64 { 100u64 << (fails.clamp(1, 4) - 1) }

/// Linux i915 behaviour: HPD still high but the EDID/DDC read failed, on a connector that was
/// connected. Keep the previous state (no epoch change, no uevent) while retries remain.
/// `fails` counts this failed probe too.
pub fn keep_previous(hpd: bool, clean: bool, was_connected: bool, fails: u8) -> bool {
    hpd && !clean && was_connected && fails < PROBE_ATTEMPTS
}

/// FNV-1a over the EDID bytes (0 for no EDID).
pub fn fnv1a(data: &[u8]) -> u32 {
    if data.is_empty() { return 0; }
    let mut h = 0x811c_9dc5u32;
    for &b in data { h ^= b as u32; h = h.wrapping_mul(0x0100_0193); }
    h
}
