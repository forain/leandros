use kvm::bhb::*;

const A76: u64 = 0x414f_d0b1; // r4p1 Cortex-A76 (Pi 5)
fn midr(part: u64) -> u64 { 0x4100_0000 | (part << 4) }

#[test]
fn a76_loop_24() {
    assert_eq!(select(A76, 0, 0, 0, false), Mitigation::Loop(24));
    assert_eq!(select(A76, 0, 0, 0, true), Mitigation::Loop(24));
}

#[test]
fn per_midr_k() {
    for (part, k) in [(0xd0c, 24), (0xd0d, 32), (0xd41, 32), (0xd44, 32), (0xd47, 32), (0xd48, 32), (0xd40, 32)] {
        assert_eq!(select(midr(part), 0, 0, 0, false), Mitigation::Loop(k), "part {part:#x}");
    }
}

#[test]
fn linux_k38_k132_and_extras() {
    for (part, k) in [(0xd4d, 38), (0xd81, 38), (0xd89, 38), (0xd4e, 132), (0xd4f, 132), (0xd49, 32), (0xd0e, 24)] {
        assert_eq!(select(midr(part), 0, 0, 0, false), Mitigation::Loop(k), "part {part:#x}");
    }
}

#[test]
fn non_arm_is_unknown() {
    assert_eq!(loop_k(0x5100_0000 | (0xd0b << 4)), None);
}

#[test]
fn clrbhb_beats_loop() {
    assert_eq!(select(A76, 1 << 28, 0, 0, true), Mitigation::Clrbhb);
}

#[test]
fn smc_when_loop_unknown() {
    assert_eq!(select(midr(0xd05), 0, 0, 0, true), Mitigation::Smc);
    assert_eq!(select(midr(0xd05), 0, 0, 0, false), Mitigation::Unmitigated);
}

#[test]
fn nothing_when_not_affected() {
    assert_eq!(select(A76, 1 << 28, 3 << 56, 0, true), Mitigation::None);
    assert_eq!(select(A76, 0, 0, 1 << 60, true), Mitigation::None);
    assert_eq!(select(A76, 0, 2 << 56, 0, false), Mitigation::Loop(24)); // CSV2 = 2 is not enough
}

#[test]
fn modes() {
    assert_eq!(Mitigation::Loop(32).mode(), MODE_LOOP);
    assert_eq!(Mitigation::Loop(32).loop_k(), 32);
    assert_eq!(Mitigation::Clrbhb.mode(), MODE_CLRBHB);
    assert_eq!(Mitigation::Smc.mode(), MODE_SMC);
    assert_eq!(Mitigation::None.mode(), MODE_NONE);
}

#[test]
fn pack_roundtrip() {
    for m in [Mitigation::None, Mitigation::Unmitigated, Mitigation::Clrbhb, Mitigation::Smc,
              Mitigation::Loop(24), Mitigation::Loop(132)] {
        assert_eq!(unpack(pack(m)), m);
    }
    assert_eq!(pack(Mitigation::Loop(132)) & 0xff, MODE_LOOP);
    assert_ne!(pack(Mitigation::None), WORD_UNINIT);
}

#[test]
fn per_cpu_choice_big_little() {
    // cpu0 = A76 (loop 24), cpu1 = a CLRBHB core, cpu2 = X3 (loop 132): each keeps its own.
    let t: PerCpu<4> = PerCpu::new();
    let cores = [select(A76, 0, 0, 0, false), select(A76, 1 << 28, 0, 0, false),
                 select(midr(0xd4e), 0, 0, 0, false)];
    for (cpu, m) in cores.iter().enumerate() {
        assert_eq!(t.get(cpu, || *m), (*m, true));
    }
    assert_eq!(t.get(0, || panic!("reselected")), (Mitigation::Loop(24), false));
    assert_eq!(t.get(1, || panic!("reselected")), (Mitigation::Clrbhb, false));
    assert_eq!(t.get(2, || panic!("reselected")), (Mitigation::Loop(132), false));
}

#[test]
fn per_cpu_out_of_range_not_cached() {
    let t: PerCpu<2> = PerCpu::new();
    assert_eq!(t.get(5, || Mitigation::Smc), (Mitigation::Smc, false));
    assert_eq!(t.get(5, || Mitigation::Clrbhb), (Mitigation::Clrbhb, false));
}
