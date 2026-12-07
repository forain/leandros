//! Synthetic x86 MADT/IVRS: two IOAPICs (shaped like an X670E board's
//! table), ISOs, NMI sources, GSI routing, IVHD parsing.
use boot::acpi::ivrs_for_each_iommu;
use boot::ioapic_map::*;

fn hdr(sig: &[u8; 4], len: usize) -> Vec<u8> {
    let mut t = vec![0u8; len];
    t[0..4].copy_from_slice(sig);
    t[4..8].copy_from_slice(&(len as u32).to_le_bytes());
    t
}
fn fix(t: &mut Vec<u8>) { let n = t.len() as u32; t[4..8].copy_from_slice(&n.to_le_bytes()); }

fn ioapic(id: u8, addr: u32, base: u32) -> Vec<u8> {
    let mut e = vec![0u8; 12];
    e[0] = 1; e[1] = 12; e[2] = id;
    e[4..8].copy_from_slice(&addr.to_le_bytes());
    e[8..12].copy_from_slice(&base.to_le_bytes());
    e
}
fn iso(bus: u8, src: u8, gsi: u32, flags: u16) -> Vec<u8> {
    let mut e = vec![0u8; 10];
    e[0] = 2; e[1] = 10; e[2] = bus; e[3] = src;
    e[4..8].copy_from_slice(&gsi.to_le_bytes());
    e[8..10].copy_from_slice(&flags.to_le_bytes());
    e
}
fn nmi(gsi: u32, flags: u16) -> Vec<u8> {
    let mut e = vec![0u8; 8];
    e[0] = 3; e[1] = 8;
    e[2..4].copy_from_slice(&flags.to_le_bytes());
    e[4..8].copy_from_slice(&gsi.to_le_bytes());
    e
}
fn lapic(id: u8) -> Vec<u8> { vec![0, 8, id, id, 1, 0, 0, 0] }

fn two_ioapic_madt() -> Vec<u8> {
    let mut t = hdr(b"APIC", 44);
    for i in 0..4 { t.extend(lapic(i)); }
    t.extend(ioapic(0x20, 0xFEC0_0000, 0));
    t.extend(ioapic(0x21, 0xFEC0_1000, 24));
    t.extend(iso(0, 0, 2, 0));
    t.extend(iso(0, 9, 9, 0x000F));
    t.extend(nmi(30, 0x5));
    fix(&mut t);
    t
}

#[test]
fn two_ioapics_isos_and_gsi_lookup() {
    let mut m = IoapicMap::new();
    m.parse_madt(&two_ioapic_madt());
    assert_eq!(m.n, 2);
    assert_eq!((m.ioapics[0].id, m.ioapics[0].addr, m.ioapics[0].gsi_base), (0x20, 0xFEC0_0000, 0));
    assert_eq!((m.ioapics[1].id, m.ioapics[1].addr, m.ioapics[1].gsi_base), (0x21, 0xFEC0_1000, 24));
    // Pin counts come from the version registers: 24 and 8.
    assert!(m.set_nr_pins(0, 24));
    assert!(m.set_nr_pins(1, 8));
    assert_eq!(m.gsi_to_pin(0), Some((0, 0)));
    assert_eq!(m.gsi_to_pin(23), Some((0, 23)));
    assert_eq!(m.gsi_to_pin(24), Some((1, 0)));
    assert_eq!(m.gsi_to_pin(31), Some((1, 7)));
    assert_eq!(m.gsi_to_pin(32), None);
    // ISA routing: IRQ0 -> GSI 2, IRQ9 -> GSI 9 active low level, IRQ1 identity.
    assert_eq!(m.isa_route(0), (2, 0));
    assert_eq!(m.isa_route(9), (9, 1 << 13 | 1 << 15));
    assert_eq!(m.isa_route(1), (1, 0));
    assert_eq!(m.isa_route(12), (12, 0));
    // NMI source on GSI 30 (second IOAPIC pin 6): active high edge flags 5.
    assert_eq!(m.nmi_sources(), &[NmiSrc { gsi: 30, flags: 5 }]);
    assert_eq!(m.gsi_to_pin(30), Some((1, 6)));
}

#[test]
fn qemu_single_ioapic_unchanged() {
    let mut t = hdr(b"APIC", 44);
    t.extend(lapic(0));
    t.extend(ioapic(0, 0xFEC0_0000, 0));
    t.extend(iso(0, 0, 2, 0));
    t.extend(iso(0, 5, 5, 0x000D));
    t.extend(iso(0, 9, 9, 0x000D));
    fix(&mut t);
    let mut m = IoapicMap::new();
    m.parse_madt(&t);
    assert_eq!(m.n, 1);
    m.set_nr_pins(0, 24);
    assert_eq!(m.isa_route(1), (1, 0));
    assert_eq!(m.isa_route(0), (2, 0));
    assert_eq!(m.isa_route(5), (5, 1 << 15));
    assert_eq!(m.gsi_to_pin(23), Some((0, 23)));
    assert_eq!(m.gsi_to_pin(24), None);
}

#[test]
fn rejects_duplicates_overlap_and_non_isa_bus() {
    let mut t = hdr(b"APIC", 44);
    t.extend(ioapic(0, 0xFEC0_0000, 0));
    t.extend(ioapic(1, 0xFEC0_0000, 24)); // duplicate address
    t.extend(ioapic(2, 0xFEC0_1000, 16)); // overlaps the first once pins are known
    t.extend(iso(1, 3, 7, 0)); // not bus 0
    t.extend(iso(0, 20, 7, 0)); // not an ISA IRQ
    fix(&mut t);
    let mut m = IoapicMap::new();
    m.parse_madt(&t);
    assert_eq!(m.n, 2);
    assert_eq!(m.dropped, 1);
    assert!(m.set_nr_pins(0, 24));
    assert!(!m.set_nr_pins(1, 8));
    assert_eq!(m.gsi_to_pin(20), Some((0, 20)));
    assert_eq!(m.isa_route(3), (3, 0));
}

#[test]
fn truncated_and_empty_madt() {
    let mut m = IoapicMap::new();
    m.parse_madt(&[]);
    m.parse_madt(&hdr(b"APIC", 44));
    assert_eq!(m.n, 0);
    let mut t = two_ioapic_madt();
    t.truncate(t.len() - 3); // cuts the NMI entry; header length still claims more
    m.parse_madt(&t);
    assert_eq!(m.n, 2);
    assert_eq!(m.n_nmi, 0);
}

#[test]
fn ivrs_iommu_bases() {
    let mut t = hdr(b"IVRS", 48);
    for base in [0xFD80_0000u64, 0xFD90_0000] {
        let mut e = vec![0u8; 24];
        e[0] = 0x11; e[2..4].copy_from_slice(&24u16.to_le_bytes());
        e[8..16].copy_from_slice(&base.to_le_bytes());
        t.extend(e);
    }
    let mut ivmd = vec![0u8; 32]; // memory definition block: skipped
    ivmd[0] = 0x20; ivmd[2..4].copy_from_slice(&32u16.to_le_bytes());
    t.extend(ivmd);
    fix(&mut t);
    let mut got = Vec::new();
    ivrs_for_each_iommu(&t, &mut |b, s| got.push((b, s)));
    assert_eq!(got, vec![(0xFD80_0000, 0), (0xFD90_0000, 0)]);
}
