use kvm::x86::abi::KvmSegment;
use kvm::x86::seg::*;
use kvm::x86::vmcb::VmcbSeg;

#[test]
fn flat_code_segment_roundtrip() {
    // 64-bit code: type 0xb, S, DPL0, P, L, G.
    let v = VmcbSeg { selector: 8, attrib: 0xb | ATTR_S | ATTR_P | ATTR_L | ATTR_G, limit: 0xffff_ffff, base: 0 };
    let k = to_kvm(&v, false, 0);
    assert_eq!((k.type_, k.s, k.present, k.l, k.g, k.db, k.dpl, k.unusable), (0xb, 1, 1, 1, 1, 0, 0, 0));
    assert_eq!(k.selector, 8);
    let (back, _) = from_kvm(&k);
    assert_eq!(back, v);
}

#[test]
fn ss_dpl_comes_from_cpl() {
    let v = VmcbSeg { selector: 0x10, attrib: 3 | ATTR_S | ATTR_P | ATTR_DB | (0 << 5), limit: 0xfffff, base: 0 };
    assert_eq!(to_kvm(&v, true, 3).dpl, 3);
    assert_eq!(to_kvm(&v, false, 3).dpl, 0);
    let k = KvmSegment { type_: 3, s: 1, present: 1, dpl: 2, db: 1, ..Default::default() };
    assert_eq!(from_kvm(&k).1, 2);
}

#[test]
fn unusable_maps_to_not_present() {
    let k = KvmSegment { type_: 3, s: 1, present: 1, unusable: 1, ..Default::default() };
    let (v, _) = from_kvm(&k);
    assert_eq!(v.attrib & ATTR_P, 0);
    let back = to_kvm(&v, false, 0);
    assert_eq!((back.present, back.unusable), (0, 1));
}

#[test]
fn every_attrib_bit_roundtrips() {
    for a in 0u16..0x1000 {
        let v = VmcbSeg { selector: 0, attrib: a, limit: 0, base: 0 };
        let (b, _) = from_kvm(&to_kvm(&v, false, 0));
        // a not-present descriptor loses nothing but P (it was clear already).
        assert_eq!(b.attrib, a, "attrib {a:#x}");
    }
}
