use kvm::x86::smm::*;
use kvm::x86::vmcb::VmcbSeg;

const LONG: (u64, u64, u64) = (0x8005_0033, 0x20, 0x500);

fn state() -> State {
    let d = |n: u16, attrib| VmcbSeg { selector: 8 * n, attrib, limit: 0xffff_ffff, base: 0x1_0000 * n as u64 };
    State {
        gpr: core::array::from_fn(|i| 0x1111_0000_0000_0000 + i as u64), rip: 0xffff_8000_1234_5678, rflags: 0x202, dr6: 0xffff_0ff0, dr7: 0x400,
        cr0: LONG.0, cr3: 0x7654_3000, cr4: LONG.1, efer: LONG.2,
        seg: [d(1, 0xc93), d(2, 0xa9b), d(3, 0xcf3), d(4, 0xc93), d(5, 0xc93), d(6, 0xc93)],
        gdtr: VmcbSeg { limit: 0x7f, base: 0x9000, ..Default::default() }, idtr: VmcbSeg { limit: 0xfff, base: 0xa000, ..Default::default() },
        ldtr: d(7, 0x82), tr: d(8, 0x8b), cpl: 3, smbase: 0x7ff0_0000, shadow: true,
    }
}
fn u32_at(b: &[u8; SIZE], at: u64) -> u32 { let o = (at - AREA) as usize; u32::from_le_bytes(b[o..o + 4].try_into().unwrap()) }
fn poke(b: &mut [u8; SIZE], at: u64, v: u64) { let o = (at - AREA) as usize; b[o..o + 8].copy_from_slice(&v.to_le_bytes()); }

#[test]
fn round_trip_and_layout() {
    let s = state();
    let b = save(&s, true);
    assert_eq!(load(&b, 40), Some(s));
    // Offsets of the APM's table.
    assert_eq!(u32_at(&b, 0xfe10), 16 | 0xa9b << 16); // CS
    assert_eq!(u32_at(&b, 0xfe94), 0xffff_ffff); // TR limit
    assert_eq!((b[0xca], b[0xcb]), (1, 1));
    assert_eq!(u32_at(&b, 0xfed0), 0x500); // EFER
    assert_eq!(u32_at(&b, 0xfefc), REVISION);
    assert_eq!(u32_at(&b, 0xff00), 0x7ff0_0000);
    assert_eq!((u32_at(&b, 0xff48), u32_at(&b, 0xff50), u32_at(&b, 0xff58)), (0x20, 0x7654_3000, 0x8005_0033));
    assert_eq!((u32_at(&b, 0xff80), u32_at(&b, 0xfff8)), (15, 0)); // R15, RAX
    assert_eq!(u32_at(&b, 0xffd8), 4); // RSP
}

#[test]
fn the_handler_starts_in_real_mode_at_smbase() {
    let n = enter(&state());
    assert_eq!((n.rip, n.rflags, n.efer, n.cr4, n.cpl), (0x8000, 2, 0, 0, 0));
    assert_eq!(n.cr0, LONG.0 & !0x8000_000d);
    assert_eq!((n.seg[1].base, n.seg[1].selector), (0x7ff0_0000, 0));
    assert_eq!((n.seg[3].base, n.seg[3].limit, n.seg[3].attrib), (0, u32::MAX, 0x893));
    assert_eq!((n.gpr, n.cr3, n.smbase), (state().gpr, state().cr3, state().smbase));
    // An SMI in the handler's own state goes round too.
    assert_eq!(load(&save(&n, false), 40), Some(n));
}

#[test]
fn a_state_no_cpu_has_is_refused() {
    let good = save(&state(), false);
    let with = |at, v| { let mut b = good; poke(&mut b, at, v); load(&b, 40) };
    assert_eq!(with(0xff58, LONG.0 & !1), None, "paging without protection");
    assert_eq!(with(0xff58, LONG.0 | 1 << 29), None, "NW without CD");
    assert_eq!(with(0xff58, LONG.0 | 1 << 32), None);
    assert_eq!(with(0xff48, 0), None, "long mode without PAE");
    assert_eq!(with(0xff48, 1 << 32 | 0x20), None);
    assert_eq!(with(0xff50, 1 << 40), None, "CR3 beyond the address width");
    assert_eq!(with(0xff60, 1 << 32), None);
    assert_eq!(with(0xff68, 1 << 32), None);
    assert_eq!(with(0xfed0, 0x500 | 1 << 12), None, "SVME is the host's");
    assert_eq!(with(0xfed0, 1 << 63), None);
    let mut b = good;
    b[0x13] |= 0x4; // CS.D next to CS.L
    assert_eq!(load(&b, 40), None);
}

#[test]
fn derived_bits_do_not_come_from_the_area() {
    let good = save(&state(), false);
    let mut b = good;
    poke(&mut b, 0xfed0, 0x100); // LME without LMA
    assert_eq!(load(&b, 40).unwrap().efer, 0x500);
    poke(&mut b, 0xff58, 0x11); // paging off, LMA set
    poke(&mut b, 0xfed0, 0x500);
    let s = load(&b, 40).unwrap();
    assert_eq!((s.efer, s.rip), (0x100, 0x1234_5678));
    poke(&mut b, 0xff70, u64::MAX);
    assert_eq!(load(&b, 40).unwrap().rflags, 0x3f_7fd7);
    assert_eq!(load(&b, 40).unwrap().cpl, 3, "virtual-8086 mode");
    poke(&mut b, 0xff58, 0x10);
    assert_eq!(load(&b, 40).unwrap().cpl, 0, "real mode");
}
