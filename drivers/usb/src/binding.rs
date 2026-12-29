//! Who still refers to a device: small state machines without any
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

/// A device that left, as the class drivers are told. Slot ids are used again,
/// so a report that may come late also names the device.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Left {
    /// Address of the controller.
    pub hc: usize,
    pub slot: u8,
    /// `Slot::serial` of the device. None: whatever has the slot; only while
    /// the slot cannot go to another device.
    pub serial: Option<u32>,
}

impl Left {
    /// Whether a function of the device `serial` on (`hc`, `slot`) left.
    pub fn is(&self, hc: usize, slot: u8, serial: u32) -> bool {
        self.hc == hc && self.slot == slot && self.serial.is_none_or(|s| s == serial)
    }
}

/// Where a function is between its driver's `probe` and `detach`. The two can
/// run on different threads: a module that is being loaded probes the devices
/// that are there while the hot-plug scan sees one of them leave. `detach`
/// must run exactly once, and after the probe.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Bind { Probing, LeftInProbe, Bound, Detached }

/// What the unload of the driver's module does with a function.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Unload {
    /// Run `detach` and give the function back: its device is there.
    Detach,
    /// Run `detach`; the device left.
    DetachLeft,
    /// Another thread is between two steps (the end of a probe, or a
    /// `detach` that is done or gets parked): look again.
    Wait,
}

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

    /// The module is being unloaded and none of its probes and detaches runs
    /// or can start. `parked`: the device left, but the module refused the
    /// `detach` because its unload had begun.
    pub fn unload(&mut self, parked: bool) -> Unload {
        match *self {
            Bind::Bound => { *self = Bind::Detached; Unload::Detach }
            Bind::Detached if parked => Unload::DetachLeft,
            _ => Unload::Wait,
        }
    }
}
