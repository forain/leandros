//! KVM_IRQFD bookkeeping (pure). An irqfd binds an eventfd (by its name) to a GSI. On arm64 the
//! default routing maps GSI n to SPI n (INTID n + 32). With `KVM_IRQFD_FLAG_RESAMPLE` the guest
//! EOI of the (level) interrupt de-asserts the line and signals `resample`.
use crate::abi::*;
use alloc::collections::BTreeMap;
use alloc::vec::Vec;

pub const EINVAL: i32 = 22;
pub const EEXIST: i32 = 17;
pub const ENOENT: i32 = 2;
pub const EBUSY: i32 = 16;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Irqfd {
    /// The eventfd that triggers the interrupt, by its whole 64-bit name (two names may differ in any bit).
    pub slot: usize,
    pub gsi: u32,
    /// Eventfd slot signalled after the guest EOI (level interrupts), if any.
    pub resample: Option<usize>,
}

#[derive(Default)]
pub struct IrqfdTable { list: Vec<Irqfd> }

pub fn deassign(a: &KvmIrqfd) -> bool { a.flags & KVM_IRQFD_FLAG_DEASSIGN != 0 }
pub fn wants_resample(a: &KvmIrqfd) -> bool { a.flags & KVM_IRQFD_FLAG_RESAMPLE != 0 }

/// Validate the flags of a KVM_IRQFD argument.
pub fn check(a: &KvmIrqfd) -> Result<(), i32> {
    if a.flags & !(KVM_IRQFD_FLAG_DEASSIGN | KVM_IRQFD_FLAG_RESAMPLE) != 0 { return Err(EINVAL); }
    Ok(())
}

/// The SPI INTID a GSI maps to under the default routing.
pub fn gsi_to_intid(gsi: u32) -> u32 { gsi + 32 }

impl IrqfdTable {
    pub fn new() -> Self { IrqfdTable { list: Vec::new() } }
    pub fn len(&self) -> usize { self.list.len() }
    pub fn is_empty(&self) -> bool { self.list.is_empty() }

    /// Register; one eventfd can feed only one GSI (Linux: EBUSY on a duplicate fd+gsi).
    pub fn assign(&mut self, e: Irqfd) -> Result<(), i32> {
        if self.list.iter().any(|x| x.slot == e.slot && x.gsi == e.gsi) { return Err(EBUSY); }
        self.list.push(e);
        Ok(())
    }

    /// Remove the registration of (`slot`, `gsi`); returns it so the caller can drop its references.
    pub fn deassign(&mut self, slot: usize, gsi: u32) -> Option<Irqfd> {
        let i = self.list.iter().position(|x| x.slot == slot && x.gsi == gsi)?;
        Some(self.list.remove(i))
    }

    /// GSIs raised by a write to eventfd `slot`.
    pub fn gsis_for(&self, slot: usize) -> Vec<u32> {
        self.list.iter().filter(|x| x.slot == slot).map(|x| x.gsi).collect()
    }

    /// Does a resampling registration drive `gsi`?
    pub fn resamples(&self, gsi: u32) -> bool { self.list.iter().any(|x| x.gsi == gsi && x.resample.is_some()) }

    /// The first resampling registration from place `from` on whose GSI fits: its place and the eventfd to signal.
    pub fn next_resample(&self, from: usize, fits: impl Fn(u32) -> bool) -> Option<(usize, usize)> {
        self.list.iter().enumerate().skip(from).find_map(|(i, x)| x.resample.filter(|_| fits(x.gsi)).map(|r| (i, r)))
    }

    /// Every registration (x86 EOI matching).
    pub fn all(&self) -> Vec<Irqfd> { self.list.clone() }

    /// Does any registration trigger on `slot`?
    pub fn has_slot(&self, slot: usize) -> bool { self.list.iter().any(|x| x.slot == slot) }

    /// Resample registrations (gsi, resample slot) for the guest EOI of INTID `intid`.
    pub fn resample_for(&self, intid: u32) -> Vec<(u32, usize)> { self.resample_routed(intid, &Routes::new()) }

    /// Like `resample_for`, but a GSI follows the routing table: only an SPI route whose
    /// INTID is `intid` matches (an MSI-routed GSI never resamples, as on Linux).
    pub fn resample_routed(&self, intid: u32, routes: &Routes) -> Vec<(u32, usize)> {
        self.list.iter()
            .filter(|x| matches!(routes.resolve(x.gsi), Dest::Spi(p) if gsi_to_intid(p) == intid))
            .filter_map(|x| x.resample.map(|r| (x.gsi, r)))
            .collect()
    }

    /// Take every registration (VM teardown).
    pub fn take_all(&mut self) -> Vec<Irqfd> { core::mem::take(&mut self.list) }
}

/// Where a GSI goes (KVM_SET_GSI_ROUTING).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Dest {
    /// IRQCHIP route: the vGIC SPI `pin + 32`.
    Spi(u32),
    /// MSI route: (device id, event id) into the ITS.
    Msi { devid: u32, eventid: u32 },
}

/// The VM's GSI routing table. A GSI with no entry keeps the arm64 default (SPI n + 32).
#[derive(Default)]
pub struct Routes { list: Vec<(u32, Dest)>, index: BTreeMap<u32, Dest> }

impl Routes {
    pub fn new() -> Self { Routes { list: Vec::new(), index: BTreeMap::new() } }
    pub fn len(&self) -> usize { self.list.len() }
    pub fn is_empty(&self) -> bool { self.list.is_empty() }

    /// Replace the table with `entries` (validated: IRQCHIP is irqchip 0, pin < 988, MSI only
    /// with a device id; Linux needs KVM_MSI_VALID_DEVID on an ITS machine).
    pub fn set(&mut self, entries: &[KvmIrqRoutingEntry]) -> Result<(), i32> {
        if entries.len() as u32 > KVM_MAX_IRQ_ROUTES { return Err(EINVAL); }
        let mut list = Vec::with_capacity(entries.len());
        for e in entries {
            if e.gsi >= KVM_MAX_IRQ_ROUTES { return Err(EINVAL); }
            let d = match e.type_ {
                KVM_IRQ_ROUTING_IRQCHIP => {
                    if e.u[0] != 0 || e.u[1] >= 988 { return Err(EINVAL); }
                    Dest::Spi(e.u[1])
                }
                KVM_IRQ_ROUTING_MSI => {
                    if e.flags & !KVM_MSI_VALID_DEVID != 0 { return Err(EINVAL); }
                    Dest::Msi { devid: if e.flags & KVM_MSI_VALID_DEVID != 0 { e.u[3] } else { 0 }, eventid: e.u[2] }
                }
                _ => return Err(EINVAL),
            };
            list.push((e.gsi, d));
        }
        let mut index = BTreeMap::new();
        for &(g, d) in &list { index.entry(g).or_insert(d); } // the first entry per GSI wins
        self.list = list;
        self.index = index;
        Ok(())
    }

    /// The explicit route of `gsi`, if any.
    pub fn get(&self, gsi: u32) -> Option<Dest> { self.index.get(&gsi).copied() }

    /// Resolve `gsi`: its route, or the default SPI mapping.
    pub fn resolve(&self, gsi: u32) -> Dest {
        // Several entries may share a GSI; the first one is used.
        self.index.get(&gsi).copied().unwrap_or(Dest::Spi(gsi))
    }
}
