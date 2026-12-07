//! I/O APIC topology from the MADT: every IOAPIC (address, ID, GSI base),
//! Interrupt Source Overrides, NMI sources, and the GSI -> (ioapic, pin)
//! lookup. Pure data and byte parsing (no MMIO), so host tests can feed it
//! synthetic tables; the arch driver does the register access.
//!
//! Follows Linux: arch/x86/kernel/acpi/boot.c `acpi_parse_ioapic`,
//! `acpi_parse_int_src_ovr`, `acpi_parse_nmi_src`, and
//! arch/x86/kernel/apic/io_apic.c `mp_register_ioapic` (duplicate-address and
//! GSI-range-overlap rejection) / `mp_find_ioapic` (GSI -> IOAPIC lookup).

/// IOAPICs kept (real boards have 1-3).
pub const MAX_IOAPICS: usize = 4;
const MAX_NMI: usize = 8;

/// MADT entry types.
pub const MADT_IOAPIC: u8 = 0x01;
pub const MADT_ISO: u8 = 0x02;
pub const MADT_NMI_SRC: u8 = 0x03;

/// Default single IOAPIC when the MADT has none (and QEMU's address).
pub const DEFAULT_IOAPIC_ADDR: u32 = 0xFEC0_0000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IoapicDesc {
    pub id: u8,
    pub addr: u32,
    pub gsi_base: u32,
    /// Redirection entries, from the version register (0 until
    /// [`IoapicMap::set_nr_pins`]; stays 0 when rejected).
    pub nr_pins: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NmiSrc { pub gsi: u32, pub flags: u16 }

#[derive(Clone, Copy)]
pub struct IoapicMap {
    pub ioapics: [IoapicDesc; MAX_IOAPICS],
    pub n: usize,
    /// ISA IRQ 0-15 overrides: (gsi, MPS INTI flags).
    pub iso: [Option<(u32, u16)>; 16],
    pub nmi: [NmiSrc; MAX_NMI],
    pub n_nmi: usize,
    /// IOAPIC entries ignored (table full or duplicate address).
    pub dropped: u32,
}

fn le16(b: &[u8], o: usize) -> u16 { u16::from_le_bytes([b[o], b[o + 1]]) }
fn le32(b: &[u8], o: usize) -> u32 { u32::from_le_bytes([b[o], b[o + 1], b[o + 2], b[o + 3]]) }

/// Redirection-entry polarity/trigger bits from MPS INTI flags: polarity
/// bits 0-1 (11 = active low -> bit 13), trigger bits 2-3 (11 = level ->
/// bit 15); 00 ("conforms") keeps the ISA defaults (active high, edge).
pub fn flags_bits(flags: u16) -> u32 {
    let mut bits = 0;
    if flags & 0x3 == 0x3 { bits |= 1 << 13; }
    if (flags >> 2) & 0x3 == 0x3 { bits |= 1 << 15; }
    bits
}

/// ISA IRQ -> (GSI, polarity/trigger bits) under an optional override.
pub fn isa_redirection(irq: u8, iso: Option<(u32, u16)>) -> (u32, u32) {
    match iso {
        None => (irq as u32, 0),
        Some((gsi, flags)) => (gsi, flags_bits(flags)),
    }
}

impl IoapicMap {
    pub const fn new() -> Self {
        IoapicMap {
            ioapics: [IoapicDesc { id: 0, addr: 0, gsi_base: 0, nr_pins: 0 }; MAX_IOAPICS],
            n: 0,
            iso: [None; 16],
            nmi: [NmiSrc { gsi: 0, flags: 0 }; MAX_NMI],
            n_nmi: 0,
            dropped: 0,
        }
    }

    /// Register one IOAPIC; rejects address 0 and a duplicate address.
    pub fn add_ioapic(&mut self, id: u8, addr: u32, gsi_base: u32) -> bool {
        if addr == 0 || self.ioapics[..self.n].iter().any(|d| d.addr == addr) || self.n == MAX_IOAPICS {
            self.dropped += 1;
            return false;
        }
        self.ioapics[self.n] = IoapicDesc { id, addr, gsi_base, nr_pins: 0 };
        self.n += 1;
        true
    }

    /// Parse a whole MADT (header included): IOAPIC, ISO (bus 0, ISA IRQ
    /// < 16; a later entry for the same IRQ wins) and NMI source entries.
    pub fn parse_madt(&mut self, madt: &[u8]) {
        if madt.len() < 44 || &madt[0..4] != b"APIC" { return; }
        let len = (le32(madt, 4) as usize).min(madt.len());
        let mut off = 44;
        while off + 2 <= len {
            let elen = madt[off + 1] as usize;
            if elen < 2 || off + elen > len { break; }
            let e = &madt[off..off + elen];
            match e[0] {
                MADT_IOAPIC if elen >= 12 => { self.add_ioapic(e[2], le32(e, 4), le32(e, 8)); }
                MADT_ISO if elen >= 10 && e[2] == 0 => {
                    let (src, gsi, flags) = (e[3], le32(e, 4), le16(e, 8));
                    if src < 16 && gsi < 0x1_0000 { self.iso[src as usize] = Some((gsi, flags & 0xF)); }
                }
                MADT_NMI_SRC if elen >= 8 && self.n_nmi < MAX_NMI => {
                    self.nmi[self.n_nmi] = NmiSrc { gsi: le32(e, 4), flags: le16(e, 2) & 0xF };
                    self.n_nmi += 1;
                }
                _ => {}
            }
            off += elen;
        }
    }

    /// Record IOAPIC `idx`'s pin count (version register). A GSI range that
    /// overlaps an earlier IOAPIC's is rejected like Linux's
    /// `mp_register_ioapic` ("GSI range conflicts"): returns false and
    /// leaves `nr_pins` 0, so the IOAPIC is never looked up.
    pub fn set_nr_pins(&mut self, idx: usize, pins: u32) -> bool {
        if idx >= self.n || pins == 0 { return false; }
        let base = self.ioapics[idx].gsi_base;
        for (i, d) in self.ioapics[..self.n].iter().enumerate() {
            if i != idx && d.nr_pins != 0 && base < d.gsi_base + d.nr_pins && d.gsi_base < base + pins {
                return false;
            }
        }
        self.ioapics[idx].nr_pins = pins;
        true
    }

    /// GSI -> (ioapic index, pin) (Linux `mp_find_ioapic` + `mp_find_ioapic_pin`).
    pub fn gsi_to_pin(&self, gsi: u32) -> Option<(usize, u8)> {
        for (i, d) in self.ioapics[..self.n].iter().enumerate() {
            if d.nr_pins != 0 && gsi >= d.gsi_base && gsi - d.gsi_base < d.nr_pins {
                return Some((i, (gsi - d.gsi_base) as u8));
            }
        }
        None
    }

    /// ISA IRQ -> (GSI, polarity/trigger bits) through the overrides.
    pub fn isa_route(&self, irq: u8) -> (u32, u32) {
        let iso = if irq < 16 { self.iso[irq as usize] } else { None };
        isa_redirection(irq, iso)
    }

    pub fn nmi_sources(&self) -> &[NmiSrc] { &self.nmi[..self.n_nmi] }
}
