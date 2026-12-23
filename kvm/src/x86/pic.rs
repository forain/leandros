//! The pair of 8259A interrupt controllers with the ELCR of the PIIX/ICH, pure logic.
//! Sources: Intel 8259A data sheet; the register set of KVM_GET/SET_IRQCHIP is Linux's `kvm_pic_state`.
//! IRQs are numbered 0..16; the second chip hangs on IRQ 2 of the first one.

pub const STATE_SIZE: usize = 16;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Half {
    last_irr: u8,
    irr: u8,
    imr: u8,
    isr: u8,
    /// The IRQ with the highest priority (rotation).
    prio: u8,
    base: u8,
    read_isr: bool,
    poll: bool,
    special_mask: bool,
    /// Next initialisation word: 0 none, 1 ICW2, 2 ICW3, 3 ICW4.
    init: u8,
    auto_eoi: bool,
    rotate_auto: bool,
    sfnm: bool,
    init4: bool,
    elcr: u8,
}

/// Bits of the ELCR that exist: IRQ 0, 1, 2, 8 and 13 are always edge-triggered.
const ELCR_MASK: [u8; 2] = [0xf8, 0xde];

impl Half {
    /// Place of the first set bit of `m`, counted from the IRQ with the highest priority; 8 = none.
    fn place(&self, m: u8) -> u8 { m.rotate_right(self.prio as u32 & 7).trailing_zeros().min(8) as u8 }

    fn set_irq(&mut self, irq: u8, level: bool) -> i32 {
        let m = 1u8 << irq;
        let mut new = true;
        if self.elcr & m != 0 {
            if level { new = self.irr & m == 0; self.irr |= m; self.last_irr |= m; } else { self.irr &= !m; self.last_irr &= !m; }
        } else if level {
            if self.last_irr & m == 0 { new = self.irr & m == 0; self.irr |= m; }
            self.last_irr |= m;
        } else { self.last_irr &= !m; }
        if self.imr & m != 0 { -1 } else { new as i32 }
    }

    /// The IRQ to announce: the highest request above everything in service.
    fn pending(&self, first: bool) -> Option<u8> {
        let p = self.place(self.irr & !self.imr);
        if p == 8 { return None; }
        let mut m = self.isr;
        if self.special_mask { m &= !self.imr; }
        if self.sfnm && first { m &= !4; }
        if p < self.place(m) { Some((p + self.prio) & 7) } else { None }
    }

    /// Acknowledge `irq`; the return value has the ISR bits that went away (automatic EOI).
    fn ack(&mut self, irq: u8) -> u8 {
        let m = 1u8 << irq;
        if self.elcr & m == 0 { self.irr &= !m; }
        if !self.auto_eoi { self.isr |= m; return 0; }
        if self.rotate_auto { self.prio = (irq + 1) & 7; }
        m
    }

    fn eoi(&mut self, irq: u8) -> u8 { let m = self.isr & 1 << irq; self.isr &= !m; m }

    fn write_cmd(&mut self, val: u8) -> u8 {
        if val & 0x10 != 0 {
            let gone = self.isr;
            *self = Half { irr: self.irr & self.elcr, base: self.base, elcr: self.elcr, init: 1, init4: val & 1 != 0,
                auto_eoi: self.auto_eoi && val & 1 != 0, sfnm: self.sfnm && val & 1 != 0, rotate_auto: self.rotate_auto, ..Half::default() };
            return gone;
        }
        if val & 8 != 0 {
            if val & 4 != 0 { self.poll = true; }
            if val & 2 != 0 { self.read_isr = val & 1 != 0; }
            if val & 0x40 != 0 { self.special_mask = val & 0x20 != 0; }
            return 0;
        }
        let irq = val & 7;
        match val >> 5 {
            c @ (0 | 4) => { self.rotate_auto = c == 4; 0 }
            c @ (1 | 5) => {
                let p = self.place(self.isr);
                if p == 8 { return 0; }
                let irq = (p + self.prio) & 7;
                if c == 5 { self.prio = (irq + 1) & 7; }
                self.eoi(irq)
            }
            3 => self.eoi(irq),
            6 => { self.prio = (irq + 1) & 7; 0 }
            7 => { self.prio = (irq + 1) & 7; self.eoi(irq) }
            _ => 0,
        }
    }

    fn write_data(&mut self, val: u8) {
        match self.init {
            0 => self.imr = val,
            1 => { self.base = val & 0xf8; self.init = 2; }
            2 => self.init = if self.init4 { 3 } else { 0 },
            _ => { self.sfnm = val & 0x10 != 0; self.auto_eoi = val & 2 != 0; self.init = 0; }
        }
    }

    fn get(&self, elcr_mask: u8) -> [u8; STATE_SIZE] {
        [self.last_irr, self.irr, self.imr, self.isr, self.prio, self.base, self.read_isr as u8, self.poll as u8, self.special_mask as u8,
         self.init, self.auto_eoi as u8, self.rotate_auto as u8, self.sfnm as u8, self.init4 as u8, self.elcr, elcr_mask]
    }
    fn set(b: &[u8; STATE_SIZE], elcr_mask: u8) -> Half {
        Half { last_irr: b[0], irr: b[1], imr: b[2], isr: b[3], prio: b[4] & 7, base: b[5] & 0xf8, read_isr: b[6] != 0, poll: b[7] != 0,
            special_mask: b[8] != 0, init: b[9] & 3, auto_eoi: b[10] != 0, rotate_auto: b[11] != 0, sfnm: b[12] != 0, init4: b[13] != 0,
            elcr: b[14] & elcr_mask }
    }
}

#[derive(Clone, Debug, Default)]
pub struct Pic {
    h: [Half; 2],
    /// IRQs whose service ended since [`Pic::take_acked`].
    acked: u16,
}

impl Pic {
    pub fn new() -> Pic { Pic::default() }

    /// The second chip's output is an edge on IRQ 2 of the first one.
    fn cascade(&mut self) {
        if self.h[1].pending(false).is_some() { self.h[0].set_irq(2, true); self.h[0].set_irq(2, false); }
    }

    /// Drive a line. 1 = a new request or no edge, 0 = an edge into a request that still waits, -1 = masked (as Linux).
    pub fn set_irq(&mut self, irq: u8, level: bool) -> i32 {
        if irq > 15 { return -1; }
        let r = self.h[irq as usize >> 3].set_irq(irq & 7, level);
        self.cascade();
        r
    }

    /// INTR of the first chip.
    pub fn output(&self) -> bool { self.h[0].pending(true).is_some() }

    /// Interrupt acknowledge cycle: the vector. Without a request it is the spurious IRQ 7 (or 15).
    pub fn ack(&mut self) -> u8 {
        let Some(irq) = self.h[0].pending(true) else { return self.h[0].base + 7 };
        self.acked |= self.h[0].ack(irq) as u16;
        let v = if irq == 2 {
            let irq2 = match self.h[1].pending(false) { Some(i) => { self.acked |= (self.h[1].ack(i) as u16) << 8; i } None => 7 };
            self.h[1].base + irq2
        } else { self.h[0].base + irq };
        self.cascade();
        v
    }

    pub fn take_acked(&mut self) -> u16 { core::mem::take(&mut self.acked) }
    pub fn masked(&self, irq: u8) -> bool { irq > 15 || self.h[irq as usize >> 3].imr & 1 << (irq & 7) != 0 }

    pub fn has_port(port: u16) -> bool { matches!(port, 0x20 | 0x21 | 0xa0 | 0xa1 | 0x4d0 | 0x4d1) }

    pub fn write(&mut self, port: u16, val: u8) {
        let i = (port >> 7 & 1) as usize;
        match port {
            0x4d0 | 0x4d1 => { let i = port as usize & 1; self.h[i].elcr = val & ELCR_MASK[i]; }
            0x20 | 0xa0 => { let gone = self.h[i].write_cmd(val) as u16; self.acked |= gone << (8 * i); }
            0x21 | 0xa1 => self.h[i].write_data(val),
            _ => return,
        }
        self.cascade();
    }

    pub fn read(&mut self, port: u16) -> u8 {
        let i = (port >> 7 & 1) as usize;
        match port {
            0x4d0 | 0x4d1 => self.h[port as usize & 1].elcr,
            0x20 | 0xa0 | 0x21 | 0xa1 => {
                if core::mem::take(&mut self.h[i].poll) {
                    // The read is the acknowledge cycle.
                    let Some(irq) = self.h[i].pending(i == 0) else { return 0 };
                    let gone = self.h[i].ack(irq) as u16;
                    self.acked |= gone << (8 * i);
                    self.cascade();
                    return 0x80 | irq;
                }
                let h = &self.h[i];
                if port & 1 != 0 { h.imr } else if h.read_isr { h.isr } else { h.irr }
            }
            _ => 0xff,
        }
    }

    /// KVM_GET_IRQCHIP, chip 0 or 1.
    pub fn get_state(&self, chip: usize) -> [u8; STATE_SIZE] { let i = chip & 1; self.h[i].get(ELCR_MASK[i]) }
    /// KVM_SET_IRQCHIP: any bytes give a valid chip.
    pub fn set_state(&mut self, chip: usize, b: &[u8; STATE_SIZE]) { let i = chip & 1; self.h[i] = Half::set(b, ELCR_MASK[i]); self.cascade(); }
}
