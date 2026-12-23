use kvm::x86::xsave::*;

#[test]
fn pack_unpack_roundtrip() {
    let mut fx = [0u8; FXSAVE_SIZE];
    for (i, b) in fx.iter_mut().enumerate() { *b = i as u8; }
    let mut ymm = [0u8; YMM_SIZE];
    for (i, b) in ymm.iter_mut().enumerate() { *b = 0x80 ^ i as u8; }
    let x = pack(&fx, &ymm, XFEATURE_FP | XFEATURE_SSE | XFEATURE_YMM);
    let (fx2, ymm2, bv) = unpack(&x).unwrap();
    assert_eq!(bv, 7);
    assert_eq!(fx2, fx);
    assert_eq!(ymm2, ymm);
}

#[test]
fn layout_offsets() {
    let fx = [1u8; FXSAVE_SIZE];
    let ymm = [2u8; YMM_SIZE];
    let x = pack(&fx, &ymm, 7);
    assert_eq!(x.region[0] & 0xff, 1);
    assert_eq!(x.region[512 / 4], 7);          // XSTATE_BV
    assert_eq!(x.region[576 / 4], 0x0202_0202); // YMM_Hi128
    assert_eq!(x.region[(576 + 256) / 4], 0);
}

#[test]
fn init_components_are_reset() {
    let fx = [0xffu8; FXSAVE_SIZE];
    let ymm = [0xeeu8; YMM_SIZE];
    // only SSE live: x87 returns to reset values, YMM_Hi is zeroed
    let x = pack(&fx, &ymm, XFEATURE_SSE);
    let (fx2, ymm2, _) = unpack(&x).unwrap();
    assert_eq!(u16::from_le_bytes([fx2[0], fx2[1]]), 0x37f);
    assert!(fx2[2..24].iter().all(|&b| b == 0));
    assert!(fx2[32..160].iter().all(|&b| b == 0));
    assert_eq!(fx2[160], 0xff);
    assert!(ymm2.iter().all(|&b| b == 0));
    // nothing live: MXCSR back to 0x1f80, XMM zero
    let x = pack(&fx, &ymm, 0);
    let (fx3, _, _) = unpack(&x).unwrap();
    assert_eq!(u32::from_le_bytes(fx3[24..28].try_into().unwrap()), 0x1f80);
    assert!(fx3[160..416].iter().all(|&b| b == 0));
}

#[test]
fn rejects_bad_headers() {
    let fx = [0u8; FXSAVE_SIZE];
    let ymm = [0u8; YMM_SIZE];
    let mut x = pack(&fx, &ymm, 7);
    x.region[512 / 4] = 7 | (1 << 5); // AVX-512 opmask: not supported yet
    assert_eq!(unpack(&x).unwrap_err(), XsaveErr::UnsupportedComponent);
    let mut x = pack(&fx, &ymm, 7);
    x.region[520 / 4 + 1] = 0x8000_0000; // XCOMP_BV bit 63: compacted
    assert_eq!(unpack(&x).unwrap_err(), XsaveErr::BadHeader);
    let mut x = pack(&fx, &ymm, 7);
    x.region[528 / 4] = 1; // reserved header byte
    assert_eq!(unpack(&x).unwrap_err(), XsaveErr::BadHeader);
}

#[test]
fn images_the_host_cannot_load() {
    use kvm::x86::cpuid::xcr0_valid;
    assert!(loadable(0x1f80, 7, 0xffff, 7));
    assert!(loadable(0x1fc0, 3, 0xffff, 0)); // DAZ
    assert!(!loadable(0x1fc0, 3, 0, 0)); // a CPU without DAZ
    assert!(!loadable(0x1_0000, 3, 0xffff, 7));
    assert!(!loadable(0x1f80, 7, 0xffff, 3)); // AVX state, host without AVX
    assert!(!loadable(0x1f80, 7, 0xffff, 0));
    for (v, host, ok) in [(1u64, 7u64, true), (3, 7, true), (7, 7, true), (7, 3, false), (5, 7, false), (2, 7, false), (0, 7, false), (0xe7, 0xe7, false)] {
        assert_eq!(xcr0_valid(v, host), ok, "{v:#x} on {host:#x}");
    }
}
