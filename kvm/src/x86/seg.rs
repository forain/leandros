//! kvm_segment <-> VMCB segment register (APM Vol. 2 15.5.1, "VMCB State Save Area" attribute format).
use super::abi::KvmSegment;
use super::vmcb::VmcbSeg;

pub const ATTR_TYPE: u16 = 0xf;
pub const ATTR_S: u16 = 1 << 4;
pub const ATTR_DPL_SHIFT: u16 = 5;
pub const ATTR_P: u16 = 1 << 7;
pub const ATTR_AVL: u16 = 1 << 8;
pub const ATTR_L: u16 = 1 << 9;
pub const ATTR_DB: u16 = 1 << 10;
pub const ATTR_G: u16 = 1 << 11;

/// VMCB -> KVM_GET_SREGS form. `cpl` is the VMCB CPL byte: the SS descriptor DPL tracks it.
pub fn to_kvm(s: &VmcbSeg, is_ss: bool, cpl: u8) -> KvmSegment {
    let a = s.attrib;
    let present = a & ATTR_P != 0;
    KvmSegment {
        base: s.base,
        limit: s.limit,
        selector: s.selector,
        type_: (a & ATTR_TYPE) as u8,
        present: present as u8,
        dpl: if is_ss { cpl & 3 } else { ((a >> ATTR_DPL_SHIFT) & 3) as u8 },
        db: (a & ATTR_DB != 0) as u8,
        s: (a & ATTR_S != 0) as u8,
        l: (a & ATTR_L != 0) as u8,
        g: (a & ATTR_G != 0) as u8,
        avl: (a & ATTR_AVL != 0) as u8,
        unusable: !present as u8,
        padding: 0,
    }
}

/// KVM_SET_SREGS form -> VMCB. Returns the segment and, for SS, the CPL the DPL implies.
pub fn from_kvm(k: &KvmSegment) -> (VmcbSeg, u8) {
    let present = k.present != 0 && k.unusable == 0;
    let attrib = (k.type_ as u16 & ATTR_TYPE)
        | ((k.s as u16 & 1) << 4)
        | ((k.dpl as u16 & 3) << ATTR_DPL_SHIFT)
        | ((present as u16) << 7)
        | ((k.avl as u16 & 1) << 8)
        | ((k.l as u16 & 1) << 9)
        | ((k.db as u16 & 1) << 10)
        | ((k.g as u16 & 1) << 11);
    (VmcbSeg { selector: k.selector, attrib, limit: k.limit, base: k.base }, k.dpl & 3)
}
