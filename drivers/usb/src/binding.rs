//! Who still refers to a device: two small state machines without any
//! controller or kernel state, also built by the host tests.

/// Device slot ids that must not go to another device yet: their slot was
/// disabled in the controller, but the device list and the drivers still
/// name the old device by the id.
pub struct HeldSlots([u64; 4]);

impl HeldSlots {
    pub const fn new() -> Self { HeldSlots([0; 4]) }
    pub fn set(&mut self, slot: u8, held: bool) {
        let (w, b) = (slot as usize / 64, 1u64 << (slot % 64));
        if held { self.0[w] |= b } else { self.0[w] &= !b }
    }
    pub fn has(&self, slot: u8) -> bool { self.0[slot as usize / 64] >> (slot % 64) & 1 != 0 }
}

/// Where a function is between its driver's `probe` and `detach`. The two can
/// run on different threads: a module that is being loaded probes the devices
/// that are there while the hot-plug scan sees one of them leave. `detach`
/// must run exactly once, and after the probe.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Bind { Probing, LeftInProbe, Bound, Detached }

impl Bind {
    /// The device left. True: the caller runs `detach` now. False: the probe
    /// is still at work and does it afterwards, or it was done already.
    pub fn leave(&mut self) -> bool {
        match *self {
            Bind::Probing => { *self = Bind::LeftInProbe; false }
            Bind::Bound => { *self = Bind::Detached; true }
            Bind::LeftInProbe | Bind::Detached => false,
        }
    }

    /// The probe succeeded; `connected`: the device is still there. True: it
    /// left meanwhile, the caller runs `detach` now.
    pub fn probed(&mut self, connected: bool) -> bool {
        let left = *self == Bind::LeftInProbe || !connected;
        *self = if left { Bind::Detached } else { Bind::Bound };
        left
    }
}
