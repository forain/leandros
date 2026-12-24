use kvm::abi::*;
use kvm::irqfd::*;

fn a(flags: u32) -> KvmIrqfd { KvmIrqfd { fd: 3, gsi: 5, flags, resamplefd: 0, pad: [0; 16] } }

#[test]
fn flags_validated() {
    assert!(check(&a(0)).is_ok());
    assert!(check(&a(KVM_IRQFD_FLAG_RESAMPLE)).is_ok());
    assert_eq!(check(&a(0x80)), Err(EINVAL));
    assert!(deassign(&a(KVM_IRQFD_FLAG_DEASSIGN)));
    assert!(wants_resample(&a(KVM_IRQFD_FLAG_RESAMPLE)));
}

#[test]
fn assign_lookup_deassign() {
    let mut t = IrqfdTable::new();
    t.assign(Irqfd { slot: 7, gsi: 5, resample: None }).unwrap();
    assert_eq!(t.assign(Irqfd { slot: 7, gsi: 5, resample: None }), Err(EBUSY));
    t.assign(Irqfd { slot: 7, gsi: 6, resample: None }).unwrap();
    assert_eq!(t.gsis_for(7), vec![5, 6]);
    assert!(t.gsis_for(8).is_empty());
    assert!(t.has_slot(7));
    assert_eq!(t.deassign(7, 5).unwrap().gsi, 5);
    assert!(t.deassign(7, 5).is_none());
    assert_eq!(t.gsis_for(7), vec![6]);
    assert_eq!(t.take_all().len(), 1);
    assert!(t.is_empty());
}

#[test]
fn resample_maps_gsi_to_spi() {
    let mut t = IrqfdTable::new();
    t.assign(Irqfd { slot: 1, gsi: 0, resample: Some(9) }).unwrap();
    t.assign(Irqfd { slot: 2, gsi: 3, resample: None }).unwrap();
    assert_eq!(t.resample_for(32), vec![(0, 9)]);
    assert!(t.resample_for(35).is_empty());
    assert!(t.resample_for(33).is_empty());
}

#[test]
fn routes_default_irqchip_and_msi() {
    use kvm::abi::*;
    use kvm::irqfd::{Dest, Routes};
    let mut r = Routes::new();
    assert_eq!(r.resolve(5), Dest::Spi(5));
    let mut e = [KvmIrqRoutingEntry::default(); 2];
    e[0] = KvmIrqRoutingEntry { gsi: 9, type_: KVM_IRQ_ROUTING_IRQCHIP, u: [0, 40, 0, 0, 0, 0, 0, 0], ..Default::default() };
    e[1] = KvmIrqRoutingEntry { gsi: 10, type_: KVM_IRQ_ROUTING_MSI, flags: KVM_MSI_VALID_DEVID, u: [0, 0, 3, 0x18, 0, 0, 0, 0], ..Default::default() };
    r.set(&e).unwrap();
    assert_eq!(r.resolve(9), Dest::Spi(40));
    assert_eq!(r.resolve(10), Dest::Msi { devid: 0x18, eventid: 3 });
    assert_eq!(r.resolve(11), Dest::Spi(11));
    e[0].u[0] = 1; // irqchip 1 does not exist
    assert!(r.set(&e).is_err());
    assert_eq!(r.resolve(10), Dest::Msi { devid: 0x18, eventid: 3 }); // failed set keeps the old table
    e[0].u = [0, 1000, 0, 0, 0, 0, 0, 0];
    assert!(r.set(&e).is_err());
    e[0].type_ = 7;
    assert!(r.set(&e).is_err());
    assert!(r.set(&[]).is_ok() && r.is_empty());
}

#[test]
fn resample_follows_routes_and_index_first_entry_wins() {
    use kvm::abi::*;
    use kvm::irqfd::{Dest, Routes};
    let mut t = IrqfdTable::new();
    t.assign(Irqfd { slot: 1, gsi: 4, resample: Some(9) }).unwrap(); // MSI-routed
    t.assign(Irqfd { slot: 2, gsi: 6, resample: Some(8) }).unwrap(); // re-routed to SPI pin 20
    let mut r = Routes::new();
    assert_eq!(t.resample_routed(36, &r), vec![(4, 9)]); // default routing
    let mut e = [KvmIrqRoutingEntry::default(); 3];
    e[0] = KvmIrqRoutingEntry { gsi: 4, type_: KVM_IRQ_ROUTING_MSI, flags: KVM_MSI_VALID_DEVID, u: [0, 0, 3, 0x18, 0, 0, 0, 0], ..Default::default() };
    e[1] = KvmIrqRoutingEntry { gsi: 6, type_: KVM_IRQ_ROUTING_IRQCHIP, u: [0, 20, 0, 0, 0, 0, 0, 0], ..Default::default() };
    e[2] = KvmIrqRoutingEntry { gsi: 6, type_: KVM_IRQ_ROUTING_IRQCHIP, u: [0, 21, 0, 0, 0, 0, 0, 0], ..Default::default() };
    r.set(&e).unwrap();
    assert!(t.resample_routed(36, &r).is_empty(), "MSI GSI 4 must not resample on SPI 36");
    assert!(t.resample_routed(38, &r).is_empty(), "GSI 6 left its default SPI");
    assert_eq!(t.resample_routed(52, &r), vec![(6, 8)]);
    assert_eq!(r.resolve(6), Dest::Spi(20), "first entry per GSI wins");
    assert_eq!(r.get(6), Some(Dest::Spi(20)));
}

/// An eventfd's name has 64 bits: names with the same slot number, or the same low 32 bits, are two eventfds.
#[test]
fn eventfds_are_told_apart_by_their_whole_name() {
    let (a, b, c) = (1usize << 18 | 7, 2usize << 18 | 7, 1usize << 50 | 1 << 18 | 7);
    let mut t = IrqfdTable::new();
    for (i, s) in [a, b, c].into_iter().enumerate() { t.assign(Irqfd { slot: s, gsi: i as u32, resample: Some(s + 1) }).unwrap(); }
    for (i, s) in [a, b, c].into_iter().enumerate() {
        assert_eq!(t.gsis_for(s), vec![i as u32]);
        assert_eq!(t.resample_for(gsi_to_intid(i as u32)), vec![(i as u32, s + 1)]);
        assert_eq!(t.next_resample(0, |g| g == i as u32), Some((i, s + 1)));
    }
    assert!(!t.has_slot(7));
    assert_eq!(t.deassign(c, 2).map(|e| e.slot), Some(c));
    assert!(t.has_slot(a) && !t.has_slot(c));
}
