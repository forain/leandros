//! The I/O APIC (82093AA register set, 24 pins, version 0x11 without an EOI register), pure logic. The layout of
//! KVM_GET/SET_IRQCHIP is Linux's `kvm_ioapic_state`.
use super::lapic::Ipi;

pub const PINS: usize = 24;
pub const STATE_SIZE: usize = 24 + PINS * 8;
pub const DEFAULT_BASE: u64 = 0xFEC0_0000;
const LEN: u64 = 0x100;

const REMOTE_IRR: u64 = 1 << 14;
const LEVEL: u64 = 1 << 15;
const MASKED: u64 = 1 << 16;
/// Delivery status and remote IRR are the chip's.
const RO: u64 = 1 << 12 | REMOTE_IRR;
/// Vector, modes, polarity, trigger mode, mask and the 8-bit destination.
const VALID: u64 = 0xff00_0000_0001_ffff;

/// Messages to deliver, by pin. After the delivery the caller reports the pins that reached nobody with
/// [`IoApic::undelivered`].
pub type Msgs = [Option<Ipi>; PINS];
pub const NO_MSGS: Msgs = [None; PINS];

#[derive(Clone, Debug)]
pub struct IoApic {
    base: u64,
    sel: u32,
    id: u32,
    /// Level of each pin.
    lines: u32,
    /// Rising edges that came while the pin was masked and is still up.
    missed: u32,
    redir: [u64; PINS],
}
impl Default for IoApic { fn default() -> Self { IoApic::new() } }

impl IoApic {
    pub fn new() -> IoApic { IoApic { base: DEFAULT_BASE, sel: 0, id: 0, lines: 0, missed: 0, redir: [MASKED; PINS] } }

    /// Send the message of `pin`.
    fn send(&mut self, pin: usize, out: &mut Msgs) {
        let e = self.redir[pin];
        if e & LEVEL != 0 { self.redir[pin] |= REMOTE_IRR; }
        out[pin] = Some(Ipi { vector: e as u8, mode: (e >> 8 & 7) as u8, logical: e & 1 << 11 != 0, assert: true, level_trigger: e & LEVEL != 0,
            shorthand: 0, dest: (e >> 56) as u32, x2apic: false });
    }
    /// Send what is due on `pin`: a level that is up and not in service, or an edge that was missed.
    fn service(&mut self, pin: usize, out: &mut Msgs) {
        let (e, m) = (self.redir[pin], 1 << pin);
        if e & MASKED != 0 { return; }
        let missed = self.missed & m != 0;
        self.missed &= !m;
        let due = if e & LEVEL != 0 { self.lines & m != 0 && e & REMOTE_IRR == 0 } else { missed };
        if due { self.send(pin, out); }
    }

    /// Drive a pin. False = nothing new: masked, in service or up already.
    pub fn set_irq(&mut self, pin: usize, level: bool, out: &mut Msgs) -> bool {
        if pin >= PINS { return false; }
        let m = 1u32 << pin;
        let was = self.lines & m != 0;
        if !level { self.lines &= !m; self.missed &= !m; return true; }
        self.lines |= m;
        if self.redir[pin] & LEVEL == 0 && !was { self.missed |= m; }
        self.service(pin, out);
        out[pin].is_some()
    }

    /// The level message of `pin` reached no LAPIC: nobody will send an EOI for it.
    pub fn undelivered(&mut self, pin: usize) { if pin < PINS { self.redir[pin] &= !REMOTE_IRR; } }

    /// Pins that wait for (level) or use (edge) the EOI of `vector`.
    pub fn pins_of(&self, vector: u8, level: bool) -> u32 {
        (0..PINS).filter(|&p| { let e = self.redir[p]; e as u8 == vector && if level { e & (LEVEL | REMOTE_IRR) == LEVEL | REMOTE_IRR } else { e & LEVEL == 0 } })
            .fold(0, |a, p| a | 1 << p)
    }
    /// End the service of the level pins `pins`; those that are still up are sent again.
    pub fn eoi(&mut self, pins: u32, out: &mut Msgs) {
        for p in (0..PINS).filter(|p| pins & 1 << p != 0) { self.redir[p] &= !REMOTE_IRR; self.service(p, out); }
    }

    pub fn contains(&self, addr: u64) -> bool { addr.wrapping_sub(self.base) < LEN }
    pub fn masked(&self, pin: usize) -> bool { pin >= PINS || self.redir[pin] & MASKED != 0 }

    pub fn read(&self, addr: u64) -> u32 {
        match addr.wrapping_sub(self.base) & 0xf0 {
            0 => self.sel,
            0x10 => match self.sel {
                0 | 2 => (self.id & 0xf) << 24,
                1 => (PINS as u32 - 1) << 16 | 0x11,
                s => match (s.wrapping_sub(0x10) >> 1) as usize {
                    p if p < PINS => if s & 1 != 0 { (self.redir[p] >> 32) as u32 } else { self.redir[p] as u32 },
                    _ => !0,
                },
            },
            _ => 0,
        }
    }
    pub fn write(&mut self, addr: u64, val: u32, out: &mut Msgs) {
        match addr.wrapping_sub(self.base) & 0xf0 {
            0 => self.sel = val & 0xff,
            0x10 => match self.sel {
                0 => self.id = val >> 24 & 0xf,
                1 | 2 => {}
                s => {
                    let p = (s.wrapping_sub(0x10) >> 1) as usize;
                    if p >= PINS { return; }
                    let old = self.redir[p];
                    let new = if s & 1 != 0 { old & 0xffff_ffff | (val as u64) << 32 } else { old & !0xffff_ffff | val as u64 };
                    let mut new = new & VALID & !RO | old & RO;
                    // Linux guests end a stuck level interrupt by switching the pin to edge and back.
                    if new & LEVEL == 0 { new &= !REMOTE_IRR; }
                    self.redir[p] = new;
                    self.service(p, out);
                }
            },
            _ => {}
        }
    }

    pub fn get_state(&self) -> [u8; STATE_SIZE] {
        let mut b = [0u8; STATE_SIZE];
        // A delivered edge is not pending, although its line may still be up.
        let irr = (0..PINS).filter(|&p| if self.redir[p] & LEVEL != 0 { self.lines } else { self.missed } & 1 << p != 0).fold(0u32, |a, p| a | 1 << p);
        b[0..8].copy_from_slice(&self.base.to_le_bytes());
        b[8..12].copy_from_slice(&self.sel.to_le_bytes());
        b[12..16].copy_from_slice(&self.id.to_le_bytes());
        b[16..20].copy_from_slice(&irr.to_le_bytes());
        for (p, r) in self.redir.iter().enumerate() { b[24 + p * 8..32 + p * 8].copy_from_slice(&r.to_le_bytes()); }
        b
    }
    /// Any bytes give a valid chip. What was pending is sent.
    pub fn set_state(&mut self, b: &[u8; STATE_SIZE], out: &mut Msgs) {
        let d = |o: usize| u32::from_le_bytes([b[o], b[o + 1], b[o + 2], b[o + 3]]);
        self.base = d(0) as u64 | (d(4) as u64) << 32;
        self.sel = d(8) & 0xff;
        self.id = d(12) & 0xf;
        self.lines = d(16) & ((1 << PINS) - 1);
        self.missed = self.lines;
        for p in 0..PINS {
            let mut r = (d(24 + p * 8) as u64 | (d(28 + p * 8) as u64) << 32) & (VALID | RO);
            if r & LEVEL == 0 { r &= !REMOTE_IRR; } else { self.missed &= !(1 << p); }
            self.redir[p] = r;
        }
        for p in 0..PINS { self.service(p, out); }
    }
}
