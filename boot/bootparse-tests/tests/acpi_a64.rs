//! Synthetic aarch64 ACPI tables (QEMU-virt-shaped and Graviton-shaped).
use boot::acpi_a64::*;

fn hdr(sig: &[u8; 4], len: usize) -> Vec<u8> {
    let mut t = vec![0u8; len];
    t[0..4].copy_from_slice(sig);
    t[4..8].copy_from_slice(&(len as u32).to_le_bytes());
    t
}
fn put64(t: &mut [u8], o: usize, v: u64) { t[o..o + 8].copy_from_slice(&v.to_le_bytes()); }
fn put32(t: &mut [u8], o: usize, v: u32) { t[o..o + 4].copy_from_slice(&v.to_le_bytes()); }

fn madt() -> Vec<u8> {
    let mut t = hdr(b"APIC", 44);
    for cpu in 0..4u32 {
        let mut e = vec![0u8; 80];
        e[0] = 0x0B; e[1] = 80;
        put32(&mut e, 12, 1);
        put64(&mut e, 68, cpu as u64);
        t.extend(e);
    }
    let mut d = vec![0u8; 24];
    d[0] = 0x0C; d[1] = 24; put64(&mut d, 8, 0x3FFF_0000); d[20] = 3;
    t.extend(d);
    for (b, l) in [(0x4000_0000u64, 0x20_0000u32), (0x5000_0000, 0x10_0000)] {
        let mut r = vec![0u8; 16];
        r[0] = 0x0E; r[1] = 16; put64(&mut r, 4, b); put32(&mut r, 12, l);
        t.extend(r);
    }
    let mut i = vec![0u8; 20];
    i[0] = 0x0F; i[1] = 20; put64(&mut i, 8, 0x3FFE_0000);
    t.extend(i);
    let n = t.len() as u32;
    put32(&mut t, 4, n);
    t
}

#[test]
fn madt_gic_ranges_its_cpus() {
    let m = parse_madt(&madt()).unwrap();
    assert_eq!((m.gicd_base, m.gic_version, m.cpus), (0x3FFF_0000, 3, 4));
    assert_eq!(m.gicr_n, 2);
    assert_eq!(m.gicr[0], (0x4000_0000, 0x20_0000));
    assert_eq!(m.gicr[1], (0x5000_0000, 0x10_0000));
    assert_eq!((m.its_n, m.its[0]), (1, 0x3FFE_0000));
    assert!(parse_madt(&hdr(b"XXXX", 60)).is_none());
}

fn spcr(iface: u8, access: u8, base: u64) -> Vec<u8> {
    let mut t = hdr(b"SPCR", 80);
    t[36] = iface; t[41] = 32; t[43] = access;
    put64(&mut t, 44, base);
    t[52] = 0x08; put32(&mut t, 54, 33); t[58] = 7;
    t
}

#[test]
fn spcr_pl011_and_16550() {
    let p = parse_spcr(&spcr(0x12, 3, 0x1_0000_0000)).unwrap();
    assert_eq!((p.kind, p.reg_shift, p.access_bytes, p.gsi), (UartKind::Ns16550, 2, 4, 33));
    let b = parse_spcr(&spcr(0x00, 1, 0x2000)).unwrap();
    assert_eq!((b.kind, b.reg_shift, b.access_bytes), (UartKind::Ns16550, 0, 1));
    let q = parse_spcr(&spcr(0x03, 0, 0x0900_0000)).unwrap();
    assert_eq!((q.kind, q.base, q.baud_code), (UartKind::Pl011, 0x0900_0000, 7));
    assert!(parse_spcr(&spcr(0x7F, 1, 0x1000)).is_none());
    assert!(parse_spcr(&spcr(0x00, 1, 0)).is_none());
}

#[test]
fn gtdt_mcfg_fadt() {
    let mut g = hdr(b"GTDT", 104);
    put32(&mut g, 48, 29); put32(&mut g, 56, 30); put32(&mut g, 64, 27); put32(&mut g, 72, 26);
    assert_eq!(parse_gtdt(&g).unwrap(), Gtdt { secure_el1: 29, ns_el1: 30, virt: 27, el2: 26 });

    let mut m = hdr(b"MCFG", 44 + 32);
    put64(&mut m, 44, 0x40_1000_0000); m[44 + 10] = 0; m[44 + 11] = 0xFF;
    put64(&mut m, 60, 0x50_0000_0000); m[60 + 8] = 1; m[60 + 10] = 0; m[60 + 11] = 0x7F;
    let mut out = [EcamRegion::default(); MAX_ECAM];
    assert_eq!(parse_mcfg(&m, &mut out), 2);
    assert_eq!((out[1].segment, out[1].base, out[1].end_bus), (1, 0x50_0000_0000, 0x7F));

    let mut f = hdr(b"FACP", 276);
    assert_eq!(parse_fadt_psci(&f), Psci::None);
    f[129] = 1; assert_eq!(parse_fadt_psci(&f), Psci::Smc);
    f[129] = 3; assert_eq!(parse_fadt_psci(&f), Psci::Hvc);
}

#[test]
fn ns16550_register_mapping() {
    assert_eq!(fr_from_lsr(0x60), FR_RXFE);            // THRE|TEMT, no data
    assert_eq!(fr_from_lsr(0x01), FR_TXFF);            // data ready, THR busy
    assert_eq!(fr_from_lsr(0x21), 0);
    assert_eq!(ns_off(NS_LSR, 2), 0x14);
    assert_eq!(ns_off(NS_LSR, 0), 5);
}

/// GICv2 GICC entry (QEMU virt gic-version=2,virtualization=on): GICC @32, GICV @40, GICH @48, maintenance GSIV @56.
#[test]
fn madt_gicv2_virtualization_frames() {
    let mut t = hdr(b"APIC", 44);
    let mut e = vec![0u8; 80];
    e[0] = 0x0B; e[1] = 80;
    put32(&mut e, 12, 1);
    put64(&mut e, 32, 0x0801_0000);
    put64(&mut e, 40, 0x0804_0000);
    put64(&mut e, 48, 0x0803_0000);
    put32(&mut e, 56, 25);
    t.extend(e);
    let n = t.len() as u32;
    put32(&mut t, 4, n);
    let m = parse_madt(&t).unwrap();
    assert_eq!((m.gicc_base, m.gicv_base, m.gich_base, m.vgic_maint), (0x0801_0000, 0x0804_0000, 0x0803_0000, 25));
}

fn mcfg(recs: &[(u64, u16, u8, u8)]) -> Vec<u8> {
    let mut t = hdr(b"MCFG", 44);
    for &(base, seg, s, e) in recs {
        let mut r = vec![0u8; 16];
        put64(&mut r, 0, base);
        r[8..10].copy_from_slice(&seg.to_le_bytes());
        r[10] = s; r[11] = e;
        t.extend(r);
    }
    let n = t.len() as u32;
    put32(&mut t, 4, n);
    t
}

fn regions(t: &[u8]) -> Vec<EcamRegion> {
    let mut out = [EcamRegion::default(); MAX_ECAM];
    let n = parse_mcfg(t, &mut out);
    out[..n].to_vec()
}

#[test]
fn mcfg_split_segment0_uses_per_record_bus_offset() {
    // Segment 0 split in two windows; the second one starts at bus 0x40 and
    // its base is the address of bus 0x40, not of bus 0.
    let r = regions(&mcfg(&[(0xB000_0000, 0, 0, 0x3F), (0xC000_0000, 0, 0x40, 0x7F)]));
    assert_eq!(r.len(), 2);
    assert_eq!(ecam_config_phys(&r, 0, 0x05, 0x10), Some(0xB000_0000 + (5 << 20) + (0x10 << 12)));
    assert_eq!(ecam_config_phys(&r, 0, 0x41, 0x08), Some(0xC000_0000 + (1 << 20) + (0x08 << 12)));
    assert_eq!(ecam_config_phys(&r, 0, 0x80, 0), None);
    assert_eq!(segment0_end_bus(&r), Some(0x7F));
    assert_eq!(segment0_base(&r), 0xB000_0000);
}

#[test]
fn mcfg_other_segments_never_alias_segment0() {
    let r = regions(&mcfg(&[(0xB000_0000, 0, 0, 0x1F), (0xD000_0000, 1, 0, 0xFF)]));
    assert_eq!(r.len(), 2);
    assert_eq!(ecam_config_phys(&r, 0, 0x20, 0), None);
    assert_eq!(ecam_config_phys(&r, 1, 0x20, 0), Some(0xD000_0000 + (0x20 << 20)));
    assert_eq!(segment0_end_bus(&r), Some(0x1F));
}

#[test]
fn mcfg_segment0_not_listed_first_and_no_segment0() {
    let r = regions(&mcfg(&[(0xD000_0000, 1, 0, 0xFF), (0xB000_0000, 0, 0, 0x7F)]));
    assert_eq!(segment0_base(&r), 0xB000_0000);
    assert_eq!(segment0_end_bus(&r), Some(0x7F));
    let only1 = regions(&mcfg(&[(0xD000_0000, 1, 0, 0xFF)]));
    assert_eq!(segment0_base(&only1), 0);
    assert_eq!(segment0_end_bus(&only1), None);
}

#[test]
fn mcfg_segment0_starting_above_bus0() {
    let r = regions(&mcfg(&[(0xE000_0000, 0, 0x10, 0x1F)]));
    assert_eq!(ecam_config_phys(&r, 0, 0x0F, 0), None);
    assert_eq!(ecam_config_phys(&r, 0, 0x10, 0), Some(0xE000_0000));
    assert_eq!(segment0_base(&r), 0xE000_0000);
}

#[test]
fn mcfg_drops_bad_records() {
    // inverted range, null base: dropped like Linux; the good one stays.
    let r = regions(&mcfg(&[(0xB000_0000, 0, 0x20, 0x10), (0, 0, 0, 0xFF), (0xC000_0000, 0, 0, 0xFF)]));
    assert_eq!(r.len(), 1);
    assert_eq!(r[0].base, 0xC000_0000);
}

#[test]
fn mcfg_truncated_table_is_safe() {
    let mut t = mcfg(&[(0xB000_0000, 0, 0, 0xFF), (0xC000_0000, 1, 0, 0xFF)]);
    t.truncate(44 + 16 + 7);
    assert_eq!(regions(&t).len(), 1);
}

#[test]
fn mcfg_two_extra_segments_enumerate_and_address_per_segment() {
    let r = regions(&mcfg(&[
        (0xB000_0000, 0, 0, 0x1F),
        (0xD000_0000, 1, 0x00, 0x7F),
        (0xE000_0000, 2, 0x10, 0x1F),
        (0xF000_0000, 1, 0x80, 0xFF),
    ]));
    let extra: Vec<_> = extra_segment_regions(&r).map(|x| (x.segment, x.start_bus, x.end_bus)).collect();
    assert_eq!(extra, vec![(1, 0, 0x7F), (2, 0x10, 0x1F), (1, 0x80, 0xFF)]);
    // Same bus/devfn, three segments: three different config pages.
    assert_eq!(ecam_config_phys(&r, 0, 0x10, 0x08), Some(0xB000_0000 + (0x10 << 20) + (0x08 << 12)));
    assert_eq!(ecam_config_phys(&r, 1, 0x10, 0x08), Some(0xD000_0000 + (0x10 << 20) + (0x08 << 12)));
    assert_eq!(ecam_config_phys(&r, 2, 0x10, 0x08), Some(0xE000_0000 + (0x08 << 12)));
    // Split segment 1: the second record's offset is relative to its start bus.
    assert_eq!(ecam_config_phys(&r, 1, 0x81, 0x01), Some(0xF000_0000 + (1 << 20) + (1 << 12)));
    assert_eq!(ecam_config_phys(&r, 2, 0x20, 0), None);
    assert_eq!(ecam_config_phys(&r, 3, 0x10, 0), None);
    // Keys never collide across segments.
    assert_ne!(function_key(0, 0x10, 0x08), function_key(1, 0x10, 0x08));
    assert_eq!(function_key(1, 0x10, 0x08), 0x0001_1008);
    assert_eq!(function_key(0, 0x10, 0x08), 0x1008);
}

/// The x86 PCI scan looks for `_BBN` (an ACPI root bus other than bus 0) in the raw AML.
#[test]
fn aml_name_search() {
    use boot::acpi::aml_names;
    // Device (PC80) { Name (_BBN, 0x80) } as QEMU's expander bridge has it
    assert!(aml_names(b"\x5b\x82\x0cPC80\x08_BBN\x0a\x80", b"_BBN"));
    assert!(!aml_names(b"\x5b\x82\x0cPCI0\x08_UID\x00", b"_BBN"));
    assert!(!aml_names(b"_BB", b"_BBN"));
}

/// RSDP at 0x10, RSDT, FADT, DSDT and SSDTs in one buffer; the tables' "physical" addresses are offsets into it.
fn aml_image(dsdt: &[u8], ssdts: &[&[u8]]) -> Vec<u8> {
    let mut m = vec![0u8; 0x40];
    let mut add = |t: &[u8]| { let at = m.len() as u32; m.extend(t); while m.len() % 16 != 0 { m.push(0); } at };
    let mut fadt = hdr(b"FACP", 116);
    let d = if dsdt.is_empty() { 0 } else { add(dsdt) };
    put32(&mut fadt, 40, d);
    let mut tables = vec![add(&fadt), add(&hdr(b"APIC", 44))];
    tables.extend(ssdts.iter().map(|t| add(t)));
    let mut root = hdr(b"RSDT", 36 + 4 * tables.len());
    for (i, t) in tables.iter().enumerate() { put32(&mut root, 36 + 4 * i, *t); }
    let r = add(&root);
    m[0x10..0x18].copy_from_slice(b"RSD PTR ");
    put32(&mut m, 0x20, r);
    m
}

/// How many tables the walk passed on, and whether it says that these were all.
fn aml_walk(m: &[u8]) -> (usize, bool) {
    let mut n = 0;
    // SAFETY: every address in the image is an offset into it.
    let all = unsafe { boot::acpi::for_each_aml_table(0x10, m.as_ptr() as u64, &mut |_| n += 1) };
    (n, all)
}

#[test]
fn aml_walk_says_when_a_table_was_left_out() {
    let (dsdt, ssdt) = (hdr(b"DSDT", 60), hdr(b"SSDT", 50));
    assert_eq!(aml_walk(&aml_image(&dsdt, &[&ssdt, &ssdt])), (3, true));
    // Without a body there is nothing to look at.
    assert_eq!(aml_walk(&aml_image(&dsdt, &[&hdr(b"SSDT", 36), &ssdt])), (2, true));
    // 4 MiB and more, or shorter than its own header. The table after it is still passed on.
    for len in [4u32 << 20, u32::MAX, 35, 0] {
        let mut bad = ssdt.clone();
        put32(&mut bad, 4, len);
        assert_eq!(aml_walk(&aml_image(&dsdt, &[&bad, &ssdt])), (2, false), "SSDT of {len} bytes");
        let mut bad = dsdt.clone();
        put32(&mut bad, 4, len);
        assert_eq!(aml_walk(&aml_image(&bad, &[&ssdt])), (1, false), "DSDT of {len} bytes");
    }
    assert_eq!(aml_walk(&aml_image(&[], &[&ssdt])), (1, false));
    assert_eq!(unsafe { boot::acpi::for_each_aml_table(0, 0, &mut |_| ()) }, false);
}
