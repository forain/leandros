//! I/O APIC driver.
//!
//! Every IOAPIC the MADT lists (Linux: acpi_parse_ioapic -> mp_register_ioapic),
//! GSI -> (ioapic, pin) routing, Interrupt Source Overrides and NMI sources.
//! The topology parsing lives in `boot::ioapic_map` (host-tested).

use crate::paging;
use boot::ioapic_map::{IoapicMap, MAX_IOAPICS, DEFAULT_IOAPIC_ADDR};
pub use boot::ioapic_map::isa_redirection;

/// Redirection entries handled per IOAPIC (register index stays a u8).
const MAX_PINS: u32 = 120;
const MASKED: u32 = 1 << 16;

static mut MAP: IoapicMap = IoapicMap::new();
static mut VIRT: [usize; MAX_IOAPICS] = [0; MAX_IOAPICS];

fn map() -> &'static IoapicMap { unsafe { &*core::ptr::addr_of!(MAP) } }

unsafe fn read(i: usize, reg: u8) -> u32 {
    let base = VIRT[i] as *mut u32;
    base.write_volatile(reg as u32);
    base.add(4).read_volatile()
}

unsafe fn write(i: usize, reg: u8, val: u32) {
    let base = VIRT[i] as *mut u32;
    base.write_volatile(reg as u32);
    base.add(4).write_volatile(val);
}

fn nr_pins(i: usize) -> u32 { map().ioapics[i].nr_pins.min(MAX_PINS) }

/// Initialise every IOAPIC the MADT lists (the one at 0xFEC00000 when there
/// is no MADT or it lists none): map it, read its pin count from the version
/// register, mask every pin, program the NMI sources (masked), and load the
/// ISA overrides.
pub unsafe fn init(hhdm_offset: u64, pt_root: usize, rsdp_phys: u64) {
    let m = &mut *core::ptr::addr_of_mut!(MAP);
    *m = IoapicMap::new();
    if rsdp_phys != 0 {
        if let Some(t) = boot::acpi::find_table(rsdp_phys, hhdm_offset, b"APIC") {
            let len = u32::from_le_bytes([*t.add(4), *t.add(5), *t.add(6), *t.add(7)]) as usize;
            if (44..=1 << 20).contains(&len) {
                m.parse_madt(core::slice::from_raw_parts(t, len));
            }
        }
    }
    if m.n == 0 { m.add_ioapic(0, DEFAULT_IOAPIC_ADDR, 0); }

    for i in 0..m.n {
        let phys = m.ioapics[i].addr as usize;
        VIRT[i] = phys + hhdm_offset as usize;
        paging::map_4k(
            pt_root, VIRT[i], phys,
            paging::PageTableFlags::PRESENT | paging::PageTableFlags::WRITABLE | paging::PageTableFlags::NO_CACHE,
        );
    }
    // Flush TLB
    core::arch::asm!("mov rax, cr3", "mov cr3, rax", out("rax") _);

    for i in 0..m.n {
        let ver = read(i, 0x01);
        let pins = if ver == u32::MAX { 0 } else { ((ver >> 16) & 0xFF) + 1 };
        let d = m.ioapics[i];
        if !m.set_nr_pins(i, pins) {
            cpus_log("[IOAPIC] ignoring IOAPIC at ");
            log_hex(d.addr as u64);
            cpus_log(" (no register file or GSI overlap)\n");
            continue;
        }
        for pin in 0..pins.min(MAX_PINS) as u8 {
            write(i, 0x11 + pin * 2, 0);
            write(i, 0x10 + pin * 2, MASKED);
        }
        cpus_log("[IOAPIC] id ");
        log_hex((read(i, 0x00) >> 24) as u64);
        cpus_log(" at ");
        log_hex(d.addr as u64);
        cpus_log(" GSI ");
        crate::cpus::log_dec(d.gsi_base as u64);
        cpus_log("..");
        crate::cpus::log_dec((d.gsi_base + pins - 1) as u64);
        cpus_log("\n");
    }
    // NMI sources: delivery mode NMI (100b), polarity/trigger from the MPS
    // flags, left masked (this kernel handles NMIs from the LAPIC LVT).
    for k in 0..m.n_nmi {
        let n = m.nmi[k];
        if let Some((i, pin)) = m.gsi_to_pin(n.gsi) {
            if (pin as u32) < MAX_PINS {
                write(i, 0x10 + pin * 2, MASKED | (0b100 << 8) | boot::ioapic_map::flags_bits(n.flags));
            }
        }
    }
    cpus_log("[IOAPIC] ");
    crate::cpus::log_dec(m.n as u64);
    cpus_log(" IOAPIC(s), ");
    crate::cpus::log_dec(m.n_nmi as u64);
    cpus_log(" NMI source(s)\n");
}

fn cpus_log(s: &str) { crate::cpus::log(s); }

fn log_hex(v: u64) {
    const H: &[u8; 16] = b"0123456789abcdef";
    cpus_log("0x");
    let mut started = false;
    for sh in (0..16).rev() {
        let d = ((v >> (sh * 4)) & 0xF) as usize;
        if d != 0 || started || sh == 0 { started = true; crate::cpus::log(core::str::from_utf8(&H[d..d + 1]).unwrap()); }
    }
}

/// ISA IRQ -> (GSI, redirection-entry polarity/trigger bits) through the
/// MADT overrides.
pub fn isa_route(irq: u8) -> (u32, u32) { map().isa_route(irq) }

/// Route ISA IRQ `irq` through the MADT overrides (GSI, polarity, trigger).
pub unsafe fn set_isa_irq(irq: u8, apic_id: u8, vector: u8) {
    let (gsi, bits) = isa_route(irq);
    route_gsi(gsi, apic_id, vector, bits);
}

unsafe fn route_gsi(gsi: u32, apic_id: u8, vector: u8, bits: u32) {
    let Some((i, pin)) = map().gsi_to_pin(gsi) else { return; };
    if pin as u32 >= MAX_PINS { return; }
    write(i, 0x11 + pin * 2, (apic_id as u32) << 24);
    write(i, 0x10 + pin * 2, vector as u32 | bits);
}

/// Mask ISA IRQ `irq`'s redirection entry (through the overrides).
pub unsafe fn mask_isa_irq(irq: u8, vector: u8) {
    let (gsi, _) = isa_route(irq);
    mask_irq(gsi, vector);
}

/// Route a Global System Interrupt (GSI) to a specific LAPIC with a given
/// vector: active high, edge triggered, unmasked, fixed delivery.
pub unsafe fn set_irq(gsi: u32, apic_id: u8, vector: u8) {
    route_gsi(gsi, apic_id, vector, 0);
}

/// Mask a GSI's redirection entry (vector kept, delivery off).
pub unsafe fn mask_irq(gsi: u32, vector: u8) {
    let Some((i, pin)) = map().gsi_to_pin(gsi) else { return; };
    if pin as u32 >= MAX_PINS { return; }
    write(i, 0x10 + pin * 2, MASKED | vector as u32);
}

/// kexec: mask every redirection entry of every IOAPIC (vector kept), so no
/// stale route fires into the next kernel before its own `set_irq` calls.
/// No locks.
pub unsafe fn mask_all() {
    let m = map();
    for i in 0..m.n {
        for pin in 0..nr_pins(i) as u8 {
            let lo = read(i, 0x10 + pin * 2);
            write(i, 0x10 + pin * 2, lo | MASKED);
        }
    }
}

/// Saved IOAPIC state for S3 (ID register + every redirection entry of
/// every IOAPIC).
pub struct PmState { n: usize, id: [u32; MAX_IOAPICS], pins: [u8; MAX_IOAPICS], rte: [[u64; MAX_PINS as usize]; MAX_IOAPICS] }

pub unsafe fn pm_save() -> Option<PmState> {
    let m = map();
    if m.n == 0 { return None; }
    let mut s = PmState { n: m.n, id: [0; MAX_IOAPICS], pins: [0; MAX_IOAPICS], rte: [[0; MAX_PINS as usize]; MAX_IOAPICS] };
    for i in 0..m.n {
        let n = nr_pins(i) as u8;
        s.id[i] = read(i, 0x00);
        s.pins[i] = n;
        for p in 0..n {
            s.rte[i][p as usize] = (read(i, 0x10 + p * 2) as u64) | ((read(i, 0x11 + p * 2) as u64) << 32);
        }
    }
    Some(s)
}

/// Write each IOAPIC's ID, then every entry masked, then the saved values
/// (Linux order).
pub unsafe fn pm_restore(s: &PmState) {
    for i in 0..s.n.min(map().n) {
        write(i, 0x00, s.id[i]);
        for p in 0..s.pins[i] {
            let v = s.rte[i][p as usize];
            write(i, 0x10 + p * 2, (v as u32) | MASKED);
            write(i, 0x11 + p * 2, (v >> 32) as u32);
        }
        for p in 0..s.pins[i] {
            write(i, 0x10 + p * 2, s.rte[i][p as usize] as u32);
        }
    }
}
