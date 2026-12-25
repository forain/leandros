use kvm::x86::lapic::*;

fn t(ns: u64) -> Now { Now { ns, tsc: ns * 3 } }
fn xapic(id: u32) -> Lapic {
    let mut l = Lapic::new(id, id == 0);
    l.mmio_write(SVR, 0x1FF, t(0)).unwrap();
    l
}
fn x2apic(id: u32) -> Lapic {
    let mut l = xapic(id);
    l.set_base(l.base() | BASE_EXTD).unwrap();
    l
}
fn rd(l: &Lapic, off: u32) -> u32 { l.mmio_read(off, t(0)).unwrap() }
fn wr(l: &mut Lapic, off: u32, v: u32) { l.mmio_write(off, v, t(0)).unwrap(); }

#[test]
fn reset_values() {
    let l = Lapic::new(3, false);
    assert_eq!(l.base(), 0xFEE0_0800);
    assert_eq!(Lapic::new(0, true).base(), 0xFEE0_0900);
    assert_eq!(rd(&l, ID), 3 << 24);
    assert_eq!(rd(&l, VERSION), 0x0105_0014);
    assert_eq!(rd(&l, TPR), 0);
    assert_eq!(rd(&l, DFR), 0xFFFF_FFFF);
    assert_eq!(rd(&l, SVR), 0xFF);
    assert_eq!(rd(&l, LDR), 0);
    assert_eq!(rd(&l, PPR), 0);
    assert_eq!(rd(&l, ESR), 0);
    for lvt in [LVT_TIMER, LVT_THERMAL, LVT_PERF, LVT_LINT0, LVT_LINT1, LVT_ERROR] {
        assert_eq!(rd(&l, lvt), 0x10000, "{lvt:#x}");
    }
    for r in (0..8).map(|i| i * 0x10) {
        assert_eq!(rd(&l, ISR + r), 0);
        assert_eq!(rd(&l, TMR + r), 0);
        assert_eq!(rd(&l, IRR + r), 0);
    }
    assert_eq!(rd(&l, TMICT), 0);
    assert_eq!(rd(&l, TMCCT), 0);
    assert_eq!(rd(&l, TDCR), 0);
    assert!(!l.sw_enabled());
    assert_eq!(l.mp_state(), MpState::Uninitialized);
    assert_eq!(Lapic::new(0, true).mp_state(), MpState::Runnable);
}

#[test]
fn xapic_register_access_rules() {
    let mut l = xapic(5);
    // write-only / read-only / reserved
    assert!(l.mmio_read(EOI, t(0)).is_err());
    assert!(l.mmio_read(SELF_IPI, t(0)).is_err());
    assert!(l.mmio_read(0x40, t(0)).is_err());
    assert!(l.mmio_read(0x24, t(0)).is_err()); // unaligned
    for ro in [VERSION, APR, PPR, RRD, TMCCT, SELF_IPI] {
        assert!(l.mmio_write(ro, 1, t(0)).is_err(), "{ro:#x}");
    }
    assert!(l.mmio_write(IRR, 1, t(0)).is_err());
    assert!(l.mmio_write(0x40, 1, t(0)).is_err());
    // ID, TPR, LDR, DFR, SVR, ESR, ICR2, TMICT, TDCR
    wr(&mut l, ID, 9 << 24);
    assert_eq!(rd(&l, ID), 9 << 24);
    assert_eq!(l.id(), 9);
    wr(&mut l, TPR, 0x1234);
    assert_eq!(rd(&l, TPR), 0x34);
    wr(&mut l, LDR, 0xAB00_00FF);
    assert_eq!(rd(&l, LDR), 0xAB00_0000);
    wr(&mut l, DFR, 0x0FFF_FFFF);
    assert_eq!(rd(&l, DFR), 0x0FFF_FFFF);
    wr(&mut l, SVR, 0xFFFF_FFFF);
    assert_eq!(rd(&l, SVR), 0x13FF);
    wr(&mut l, ICR_HI, 0x0300_0001);
    assert_eq!(rd(&l, ICR_HI), 0x0300_0000);
    wr(&mut l, TDCR, 0xFF);
    assert_eq!(rd(&l, TDCR), 0xB);
    wr(&mut l, TMICT, 77);
    assert_eq!(rd(&l, TMICT), 77);
    // ESR clears on write
    l.deliver(DM_FIXED, 3, false, true);
    assert_eq!(rd(&l, ESR), ESR_RECV_ILLEGAL_VECTOR);
    wr(&mut l, ESR, 0);
    assert_eq!(rd(&l, ESR), 0);
}

#[test]
fn lvt_write_masks() {
    let mut l = xapic(0);
    wr(&mut l, LVT_TIMER, 0xFFFF_FFFF);
    assert_eq!(rd(&l, LVT_TIMER), 0x7_00FF);
    wr(&mut l, LVT_LINT0, 0xFFFF_FFFF);
    assert_eq!(rd(&l, LVT_LINT0), 0x1_A7FF);
    wr(&mut l, LVT_LINT1, 0xFFFF_FFFF);
    assert_eq!(rd(&l, LVT_LINT1), 0x1_A7FF);
    wr(&mut l, LVT_ERROR, 0xFFFF_FFFF);
    assert_eq!(rd(&l, LVT_ERROR), 0x1_00FF);
    for o in [LVT_THERMAL, LVT_PERF] {
        wr(&mut l, o, 0xFFFF_FFFF);
        assert_eq!(rd(&l, o), 0x1_07FF, "{o:#x}");
    }
    // software disable forces masks, and writes while disabled stay masked
    wr(&mut l, LVT_THERMAL, 0x41);
    assert_eq!(rd(&l, LVT_THERMAL), 0x41);
    wr(&mut l, SVR, 0xFF);
    assert_eq!(rd(&l, LVT_THERMAL), 0x41 | 0x10000);
    wr(&mut l, LVT_PERF, 0x42);
    assert_eq!(rd(&l, LVT_PERF), 0x42 | 0x10000);
}

#[test]
fn tpr_held_vector_is_the_one_cr8_would_release() {
    let mut l = xapic(0);
    assert!(l.deliver(DM_FIXED, 0x51, false, true));
    assert_eq!(l.tpr_held_vector(), None); // deliverable, not held
    wr(&mut l, TPR, 0x50);
    assert_eq!(l.pending_vector(), None);
    assert_eq!(l.tpr_held_vector(), Some(0x51));
    wr(&mut l, TPR, 0x40);
    assert_eq!(l.tpr_held_vector(), None);
    // Held by an in-service vector, not by the TPR: CR8 does not release it.
    wr(&mut l, TPR, 0);
    assert_eq!(l.ack(), Some(0x51));
    l.deliver(DM_FIXED, 0x55, false, true);
    wr(&mut l, TPR, 0x20);
    assert_eq!(l.tpr_held_vector(), None);
}

#[test]
fn irr_isr_priority_and_ppr() {
    let mut l = xapic(0);
    assert!(l.deliver(DM_FIXED, 0x31, false, true));
    assert!(l.deliver(DM_FIXED, 0x51, false, true));
    assert!(l.deliver(DM_FIXED, 0x22, false, true));
    assert_eq!(l.highest_irr(), Some(0x51));
    assert_eq!(rd(&l, IRR + 0x10), 1 << (0x31 - 32) | 1 << (0x22 - 32));
    assert_eq!(rd(&l, IRR + 0x20), 1 << (0x51 - 64));
    // TPR masks equal-or-lower classes
    wr(&mut l, TPR, 0x50);
    assert_eq!(l.pending_vector(), None);
    wr(&mut l, TPR, 0x4F);
    assert_eq!(l.pending_vector(), Some(0x51));
    wr(&mut l, TPR, 0);
    assert_eq!(l.ack(), Some(0x51));
    assert_eq!(l.ppr(), 0x50);
    assert_eq!(rd(&l, PPR), 0x50);
    assert!(l.isr(0x51) && !l.irr(0x51));
    // lower class blocked while 0x51 in service; same class blocked too
    assert_eq!(l.pending_vector(), None);
    l.deliver(DM_FIXED, 0x5F, false, true);
    assert_eq!(l.pending_vector(), None);
    l.deliver(DM_FIXED, 0x61, false, true);
    assert_eq!(l.ack(), Some(0x61));
    assert_eq!(l.ppr(), 0x60);
    // TPR above ISR class wins
    wr(&mut l, TPR, 0x77);
    assert_eq!(l.ppr(), 0x77);
    wr(&mut l, TPR, 0);
    // EOI retires highest first
    assert_eq!(l.eoi(), None);
    assert!(!l.isr(0x61) && l.isr(0x51));
    assert_eq!(l.ppr(), 0x50);
    assert_eq!(l.eoi(), None);
    assert_eq!(l.ppr(), 0);
    assert_eq!(l.ack(), Some(0x5F));
    assert_eq!(l.pending_vector(), None); // 0x31/0x22 blocked by 0x5F in service
    l.eoi();
    assert_eq!(l.ack(), Some(0x31));
    assert_eq!(l.pending_vector(), None);
    l.eoi();
    assert_eq!(l.ack(), Some(0x22));
}

#[test]
fn cr8_and_tpr() {
    let mut l = xapic(0);
    l.set_cr8(0xF);
    assert_eq!(l.tpr(), 0xF0);
    l.set_cr8(0x1F);
    assert_eq!(l.cr8(), 0xF);
    wr(&mut l, TPR, 0x37);
    assert_eq!(l.cr8(), 3);
}

#[test]
fn level_trigger_eoi_broadcast() {
    let mut l = xapic(0);
    l.deliver(DM_FIXED, 0x40, true, true);
    assert!(l.tmr(0x40));
    assert_eq!(rd(&l, TMR + 0x20), 1);
    l.ack();
    assert_eq!(l.mmio_write(EOI, 0, t(0)), Ok(Effect::IoapicEoi(0x40)));
    l.deliver(DM_FIXED, 0x40, false, true);
    assert!(!l.tmr(0x40));
    l.ack();
    assert_eq!(l.mmio_write(EOI, 0, t(0)), Ok(Effect::None));
    // EOI with nothing in service is a no-op
    assert_eq!(l.mmio_write(EOI, 0, t(0)), Ok(Effect::None));
}

#[test]
fn delivery_rules() {
    let mut l = xapic(0);
    // illegal vectors
    assert!(!l.deliver(DM_FIXED, 15, false, true));
    assert_eq!(rd(&l, ESR), ESR_RECV_ILLEGAL_VECTOR);
    // lowest priority behaves as fixed
    assert!(l.deliver(DM_LOWEST, 0x44, false, true));
    assert!(l.irr(0x44));
    // NMI queues up to 2
    for _ in 0..5 { assert!(l.deliver(DM_NMI, 0, false, true)); }
    assert_eq!(l.nmi_pending(), 2);
    assert!(l.take_nmi() && l.take_nmi() && !l.take_nmi());
    assert!(l.deliver(DM_SMI, 0, false, true));
    assert!(l.take_smi() && !l.take_smi());
    // software disable drops fixed but not NMI
    wr(&mut l, SVR, 0xFF);
    assert!(!l.deliver(DM_FIXED, 0x50, false, true));
    assert_eq!(l.pending_vector(), None);
    assert!(l.deliver(DM_NMI, 0, false, true));
    // hardware disable drops everything
    let mut d = xapic(1);
    d.set_base(0).unwrap();
    assert!(!d.deliver(DM_NMI, 0, false, true));
    assert!(!d.deliver(DM_FIXED, 0x50, false, true));
}

#[test]
fn init_sipi_sequence() {
    let mut l = xapic(1);
    assert_eq!(l.mp_state(), MpState::Uninitialized);
    // SIPI before INIT is ignored
    assert!(!l.deliver(DM_SIPI, 0x9A, false, true));
    assert_eq!(l.take_sipi(), None);
    // INIT level de-assert does nothing
    assert!(l.deliver(DM_INIT, 0, true, false));
    assert!(!l.take_init());
    l.deliver(DM_FIXED, 0x50, false, true);
    wr(&mut l, TPR, 0x10);
    assert!(l.deliver(DM_INIT, 0, true, true));
    assert!(l.take_init());
    assert_eq!(l.mp_state(), MpState::InitReceived);
    assert_eq!(l.id(), 1);
    assert_eq!(l.highest_irr(), None);
    assert_eq!(rd(&l, TPR), 0);
    assert_eq!(rd(&l, SVR), 0xFF);
    assert_eq!(rd(&l, LVT_LINT0), 0x10000);
    assert_eq!(l.take_sipi(), None);
    assert!(l.deliver(DM_SIPI, 0x9A, false, true));
    assert_eq!(l.take_sipi(), Some(0x9A));
    assert_eq!(l.mp_state(), MpState::Runnable);
    assert!(!l.deliver(DM_SIPI, 0x10, false, true));
    // INIT immediately followed by SIPI keeps the SIPI
    let mut m = xapic(2);
    m.deliver(DM_INIT, 0, false, true);
    assert!(m.deliver(DM_SIPI, 0x08, false, true));
    assert!(m.take_init());
    assert_eq!(m.take_sipi(), Some(8));
}

#[test]
fn extint_and_lint() {
    assert!(xapic(0).accepts_extint()); // the BSP resets with LINT0 = unmasked ExtINT (Linux)
    let mut l = xapic(1);
    assert!(!l.accepts_extint()); // enabled, LINT0 masked
    wr(&mut l, LVT_LINT0, 0x700);
    assert!(l.accepts_extint());
    wr(&mut l, LVT_LINT0, 0x10_700);
    assert!(!l.accepts_extint());
    wr(&mut l, LVT_LINT0, 0x400); // NMI mode
    assert!(!l.accepts_extint());
    // APIC off: PIC talks straight to the CPU
    l.set_base(0).unwrap();
    assert!(l.accepts_extint());
    l.set_base(BASE_EN | 0xFEE0_0000).unwrap();
    l.set_extint(true);
    assert!(l.extint_pending());
    l.set_extint(false);
    assert!(l.deliver(DM_EXTINT, 0, false, true) && l.extint_pending());
    // LINT1 as NMI
    wr(&mut l, LVT_LINT1, 0x400);
    assert!(l.lvt_fire(LVT_LINT1));
    assert!(l.take_nmi());
    wr(&mut l, LVT_LINT1, 0x10400);
    assert!(!l.lvt_fire(LVT_LINT1));
    // LVT fixed with illegal vector
    wr(&mut l, LVT_THERMAL, 5);
    assert!(!l.lvt_fire(LVT_THERMAL));
    assert_eq!(rd(&l, ESR), ESR_SEND_ILLEGAL_VECTOR);
}

#[test]
fn icr_xapic_and_msi() {
    let mut l = xapic(0);
    wr(&mut l, ICR_HI, 0x0200_0000);
    let e = l.mmio_write(ICR_LO, 0x0000_4521, t(0)).unwrap();
    assert_eq!(e, Effect::Ipi(Ipi { vector: 0x21, mode: 5, logical: false, assert: true, level_trigger: false,
        shorthand: 0, dest: 2, x2apic: false }));
    // ICR reads back without delivery status
    assert_eq!(rd(&l, ICR_LO), 0x4521);
    let e = l.mmio_write(ICR_LO, 0x000C_08FD, t(0)).unwrap();
    let Effect::Ipi(i) = e else { panic!() };
    assert_eq!((i.vector, i.mode, i.logical, i.shorthand), (0xFD, 0, true, 3));
    let m = Ipi::from_msi(0xFEE0_3008, 0xC041);
    assert_eq!((m.vector, m.mode, m.logical, m.dest, m.assert, m.level_trigger), (0x41, 0, true, 3, true, true));
    let m = Ipi::from_msi(0x0000_0001_FEE0_5000, 0x0000_0742 | (1 << 8));
    assert_eq!((m.dest, m.mode), (0x105, 7));
}

#[test]
fn dest_matching() {
    let mut a = xapic(3);
    // physical
    assert!(a.dest_match(3, false, false));
    assert!(!a.dest_match(4, false, false));
    assert!(a.dest_match(0xFF, false, false));
    // flat logical
    wr(&mut a, LDR, 0x08 << 24);
    assert!(a.dest_match(0x09, true, false));
    assert!(!a.dest_match(0x06, true, false));
    // cluster logical
    wr(&mut a, DFR, 0x0FFF_FFFF);
    wr(&mut a, LDR, 0x21 << 24);
    assert!(a.dest_match(0x23, true, false));
    assert!(!a.dest_match(0x33, true, false));
    assert!(!a.dest_match(0x22, true, false));
    // x2APIC: cluster = id >> 4, bit = 1 << (id & 15)
    let x = x2apic(0x12);
    assert_eq!(x2apic_ldr(0x12), 0x0001_0004);
    assert!(x.dest_match(0x0001_0004, true, true));
    assert!(x.dest_match(0x0001_00FF, true, true));
    assert!(!x.dest_match(0x0002_0004, true, true));
    assert!(!x.dest_match(0x0001_0001, true, true));
    assert!(x.dest_match(0x12, false, true));
    assert!(x.dest_match(0xFFFF_FFFF, false, true));
    assert!(!x.dest_match(0xFF, false, true));
    assert!(x.dest_match(0xFF, false, false));
    let mut off = xapic(0);
    off.set_base(0).unwrap();
    assert!(!off.dest_match(0, false, false));
}

#[test]
fn base_msr_transitions() {
    let mut l = Lapic::new(0, true);
    let x = BASE_DEFAULT_ADDR | BASE_EN;
    assert_eq!(l.mode(), ApicMode::XApic);
    assert!(l.set_base(x | BASE_EXTD | BASE_BSP).is_ok());
    assert_eq!(l.mode(), ApicMode::X2Apic);
    assert_eq!(l.base() & BASE_BSP, BASE_BSP);
    assert!(l.set_base(x).is_err()); // x2 -> xapic
    assert!(l.set_base(BASE_EXTD).is_err()); // EXTD without EN
    assert!(l.set_base(0).is_ok()); // x2 -> disabled
    assert!(l.set_base(x | BASE_EXTD).is_err()); // disabled -> x2
    assert!(l.set_base(x | 1).is_err()); // reserved
    assert!(l.set_base(x | 1 << 9).is_err());
    assert!(l.set_base(x | 1 << 60).is_err());
    assert!(l.set_base(x).is_ok());
    // BSP bit not guest-writable
    let mut a = Lapic::new(1, false);
    a.set_base(x | BASE_BSP).unwrap();
    assert_eq!(a.base() & BASE_BSP, 0);
    // MMIO is dead outside xAPIC mode
    a.set_base(x | BASE_EXTD).unwrap();
    assert!(a.mmio_read(ID, t(0)).is_err());
    assert_eq!(a.msr_read(MSR_APIC_BASE, t(0)), Ok(a.base()));
}

#[test]
fn x2apic_msrs() {
    let mut l = x2apic(0x105);
    let n = t(0);
    assert_eq!(l.msr_read(msr_of(ID), n), Ok(0x105));
    assert_eq!(l.msr_read(msr_of(VERSION), n), Ok(0x1050014));
    assert_eq!(l.msr_read(msr_of(LDR), n), Ok(x2apic_ldr(0x105) as u64));
    // not readable: APR, RRD, DFR, ICR2, EOI, SELF_IPI
    for o in [APR, RRD, DFR, ICR_HI, EOI, SELF_IPI, 0x40] {
        assert!(l.msr_read(msr_of(o), n).is_err(), "{o:#x}");
    }
    // not writable
    for o in [ID, VERSION, PPR, LDR, DFR, ICR_HI, APR, RRD, TMCCT, IRR, ISR, TMR] {
        assert!(l.msr_write(msr_of(o), 0, n).is_err(), "{o:#x}");
    }
    // 64-bit values only for ICR
    assert!(l.msr_write(msr_of(TPR), 1 << 32, n).is_err());
    assert!(l.msr_write(msr_of(TPR), 0x40, n).is_ok());
    assert_eq!(l.msr_read(msr_of(TPR), n), Ok(0x40));
    // EOI / ESR must be written with 0
    assert!(l.msr_write(msr_of(EOI), 1, n).is_err());
    assert!(l.msr_write(msr_of(ESR), 1, n).is_err());
    assert!(l.msr_write(msr_of(ESR), 0, n).is_ok());
    // 64-bit ICR
    let v = (0x1234_5678u64 << 32) | 0x4_0000 | 0x4000 | 0x30;
    let e = l.msr_write(msr_of(ICR_LO), v, n).unwrap();
    let Effect::Ipi(i) = e else { panic!() };
    assert_eq!((i.vector, i.dest, i.shorthand, i.x2apic), (0x30, 0x1234_5678, 1, true));
    assert_eq!(l.msr_read(msr_of(ICR_LO), n), Ok(v));
    // self IPI
    l.msr_write(msr_of(SELF_IPI), 0x77, n).unwrap();
    assert!(l.irr(0x77));
    // EOI works
    assert_eq!(l.ack(), Some(0x77));
    assert_eq!(l.msr_write(msr_of(EOI), 0, n), Ok(Effect::None));
    // isr/irr windows
    l.deliver(DM_FIXED, 0xE0, false, true);
    assert_eq!(l.msr_read(msr_of(IRR + 0x70), n), Ok(1));
    // xAPIC mode rejects MSR window and self-IPI MMIO
    let mut x = xapic(0);
    assert!(x.msr_read(msr_of(ID), n).is_err());
    assert!(x.msr_write(msr_of(TPR), 0, n).is_err());
    assert!(x.mmio_write(SELF_IPI, 1, n).is_err());
}

#[test]
fn timer_oneshot() {
    let mut l = xapic(0);
    wr(&mut l, LVT_TIMER, 0xEF);
    wr(&mut l, TDCR, 0x3); // /16
    assert_eq!(divider(3), 16);
    l.mmio_write(TMICT, 1000, t(100)).unwrap();
    assert_eq!(l.timer_deadline(), Some(TimerDeadline::Ns(100 + 16_000)));
    assert_eq!(l.mmio_read(TMCCT, t(100)), Ok(1000));
    assert_eq!(l.mmio_read(TMCCT, t(8_100)), Ok(500));
    assert!(!l.poll_timer(t(16_099)));
    assert!(!l.irr(0xEF));
    assert!(l.poll_timer(t(16_100)));
    assert!(l.irr(0xEF));
    assert_eq!(l.timer_deadline(), None);
    assert_eq!(l.mmio_read(TMCCT, t(99_999)), Ok(0));
    assert!(!l.poll_timer(t(200_000)));
    // ICR 0 stops a running timer
    l.mmio_write(TMICT, 10, t(0)).unwrap();
    l.mmio_write(TMICT, 0, t(1)).unwrap();
    assert_eq!(l.timer_deadline(), None);
}

#[test]
fn timer_divider_table() {
    let exp = [(0, 2), (1, 4), (2, 8), (3, 16), (8, 32), (9, 64), (10, 128), (11, 1)];
    for (v, d) in exp { assert_eq!(divider(v), d, "{v}"); }
}

#[test]
fn timer_masked_does_not_inject() {
    let mut l = xapic(0);
    wr(&mut l, LVT_TIMER, 0x1_00EF);
    wr(&mut l, TDCR, 0xB);
    l.mmio_write(TMICT, 50, t(0)).unwrap();
    assert!(l.poll_timer(t(50)));
    assert!(!l.irr(0xEF));
}

#[test]
fn timer_periodic_rearms_from_expiry() {
    let mut l = xapic(0);
    wr(&mut l, LVT_TIMER, 0x2_00EF);
    wr(&mut l, TDCR, 0xB); // /1
    l.mmio_write(TMICT, 1000, t(0)).unwrap();
    assert_eq!(l.timer_deadline(), Some(TimerDeadline::Ns(1000)));
    // serviced late: the next expiry is anchored on the previous expiry, not on `now`
    assert!(l.poll_timer(t(1300)));
    assert_eq!(l.timer_deadline(), Some(TimerDeadline::Ns(2000)));
    assert!(l.irr(0xEF));
    l.ack();
    l.eoi();
    // ccr wraps within the period
    assert_eq!(l.mmio_read(TMCCT, t(1300)), Ok(700));
    // several periods missed: coalesced to one interrupt, deadline back in the future
    assert!(l.poll_timer(t(5500)));
    assert_eq!(l.timer_deadline(), Some(TimerDeadline::Ns(6000)));
    assert!(l.irr(0xEF));
    // ccr when the host has not polled yet
    assert_eq!(l.mmio_read(TMCCT, t(6250)), Ok(750));
    // DCR change rescales the period from the next arm
    l.mmio_write(TDCR, 0, t(6250)).unwrap(); // /2
    assert!(l.poll_timer(t(6000)));
    assert_eq!(l.timer_deadline(), Some(TimerDeadline::Ns(8000)));
}

#[test]
fn timer_tsc_deadline() {
    let mut l = xapic(0);
    // outside the mode the MSR is ignored
    l.set_tsc_deadline(1000);
    assert_eq!(l.tsc_deadline(), 0);
    wr(&mut l, LVT_TIMER, 0x4_00EF);
    assert_eq!(l.timer_mode(), TIMER_TSCDEADLINE);
    l.set_tsc_deadline(1000);
    assert_eq!(l.timer_deadline(), Some(TimerDeadline::Tsc(1000)));
    // TMICT writes are ignored in this mode and CCR reads 0
    l.mmio_write(TMICT, 5, t(0)).unwrap();
    assert_eq!(l.mmio_read(TMCCT, t(0)), Ok(0));
    assert_eq!(l.timer_deadline(), Some(TimerDeadline::Tsc(1000)));
    assert!(!l.poll_timer(Now { ns: 0, tsc: 999 }));
    assert!(l.poll_timer(Now { ns: 0, tsc: 1000 }));
    assert!(l.irr(0xEF));
    // one-shot semantic: the hardware clears the deadline
    assert_eq!(l.tsc_deadline(), 0);
    assert_eq!(l.timer_deadline(), None);
    // deadline in the past fires immediately; 0 disarms
    l.set_tsc_deadline(10);
    assert!(l.poll_timer(Now { ns: 0, tsc: 500 }));
    l.set_tsc_deadline(10);
    l.set_tsc_deadline(0);
    assert!(!l.poll_timer(Now { ns: 0, tsc: 500 }));
    // MSR route
    l.msr_write(MSR_TSC_DEADLINE, 777, t(0)).unwrap();
    assert_eq!(l.msr_read(MSR_TSC_DEADLINE, t(0)), Ok(777));
}

#[test]
fn timer_mode_switch_disarms() {
    let mut l = xapic(0);
    wr(&mut l, LVT_TIMER, 0x2_00EF);
    wr(&mut l, TDCR, 0xB);
    l.mmio_write(TMICT, 100, t(0)).unwrap();
    assert!(l.timer_deadline().is_some());
    wr(&mut l, LVT_TIMER, 0x4_00EF);
    assert_eq!(l.timer_deadline(), None);
    l.set_tsc_deadline(5);
    wr(&mut l, LVT_TIMER, 0x0_00EF);
    assert_eq!(l.tsc_deadline(), 0);
    // reprogramming the vector in the same mode keeps the timer
    l.mmio_write(TMICT, 100, t(0)).unwrap();
    wr(&mut l, LVT_TIMER, 0x0_00EE);
    assert_eq!(l.timer_deadline(), Some(TimerDeadline::Ns(100)));
}

#[test]
fn get_set_layout_and_roundtrip() {
    let mut l = x2apic(0x1234);
    let n = t(10_000);
    l.msr_write(msr_of(TPR), 0x20, n).unwrap();
    l.msr_write(msr_of(LVT_TIMER), 0x2_00EF, n).unwrap();
    l.msr_write(msr_of(TDCR), 0xB, n).unwrap();
    l.msr_write(msr_of(TMICT), 1000, n).unwrap();
    l.msr_write(msr_of(LVT_LINT0), 0x700, n).unwrap();
    l.msr_write(msr_of(LVT_ERROR), 0xFE, n).unwrap();
    l.deliver(DM_FIXED, 0x41, true, true);
    l.deliver(DM_FIXED, 0xD2, false, true);
    l.ack(); // 0xD2 -> ISR
    l.deliver(DM_FIXED, 0xF0, false, true);
    let st = l.get_state(t(10_250));
    let w = |off: usize| u32::from_le_bytes(st[off..off + 4].try_into().unwrap());
    // Linux layout: one dword at each 16-byte register slot, padding zero
    assert_eq!(w(0x20), 0x1234); // x2APIC mode: full ID
    assert_eq!(w(0x30), 0x1050014);
    assert_eq!(w(0x80), 0x20);
    assert_eq!(w(0xA0), 0xD0); // PPR from ISR 0xD2
    assert_eq!(w(0xD0), x2apic_ldr(0x1234));
    assert_eq!(w(0xF0), 0x1FF);
    assert_eq!(w(0x100 + 0x60), 1 << (0xD2 - 0xC0)); // ISR word 6
    assert_eq!(w(0x180 + 0x20), 1 << 1); // TMR: level-triggered 0x41
    assert_eq!(w(0x200 + 0x20), 1 << 1); // IRR word 2: 0x41
    assert_eq!(w(0x200 + 0x70), 1 << (0xF0 - 0xE0));
    assert_eq!(w(0x320), 0x2_00EF);
    assert_eq!(w(0x350), 0x700);
    assert_eq!(w(0x370), 0xFE);
    assert_eq!(w(0x380), 1000);
    assert_eq!(w(0x390), 750);
    assert_eq!(w(0x3E0), 0xB);
    for slot in 0..64usize {
        for b in 4..16 { assert_eq!(st[slot * 16 + b], 0, "pad {slot}:{b}"); }
    }
    // round trip into a fresh vCPU in the same mode, resuming at a different clock
    let mut m = Lapic::new(0, false);
    m.set_base_host(l.base());
    m.set_state(&st, t(500_000));
    assert_eq!(m.id(), 0x1234);
    assert_eq!(m.get_state(t(500_000)), st);
    assert_eq!(m.timer_deadline(), Some(TimerDeadline::Ns(500_750)));
    assert_eq!(m.ppr(), 0xD0);
    assert!(m.irr(0x41) && m.isr(0xD2) && m.irr(0xF0));
    // periodic re-arm still works with the restored period
    assert!(m.poll_timer(t(500_750)));
    assert_eq!(m.timer_deadline(), Some(TimerDeadline::Ns(501_750)));
    // xAPIC mode: ID in bits 31:24, LDR as programmed
    let mut x = xapic(7);
    x.mmio_write(LDR, 0x80 << 24, n).unwrap();
    let s = x.get_state(n);
    assert_eq!(u32::from_le_bytes(s[0x20..0x24].try_into().unwrap()), 7 << 24);
    assert_eq!(u32::from_le_bytes(s[0xD0..0xD4].try_into().unwrap()), 0x80 << 24);
    let mut y = Lapic::new(0, false);
    y.set_state(&s, n);
    assert_eq!(y.id(), 7);
    assert_eq!(y.get_state(n), s);
}

#[test]
fn set_state_oneshot_idle_and_one_shot_resume() {
    let mut l = xapic(0);
    wr(&mut l, LVT_TIMER, 0xEF);
    wr(&mut l, TDCR, 0xB);
    l.mmio_write(TMICT, 400, t(0)).unwrap();
    let st = l.get_state(t(100)); // 300 left
    let mut m = Lapic::new(0, true);
    m.set_state(&st, t(1000));
    assert_eq!(m.timer_deadline(), Some(TimerDeadline::Ns(1300)));
    // fired one-shot (CCR == 0) restores idle
    assert!(l.poll_timer(t(400)));
    let st = l.get_state(t(500));
    let mut m = Lapic::new(0, true);
    m.set_state(&st, t(1000));
    assert_eq!(m.timer_deadline(), None);
}

// ---- GET/SET_LAPIC layout against real Linux KVM dumps (tests/golden/kvm-x86/zen4/lapic) ----
fn golden_page(name: &str) -> [u8; STATE_SIZE] {
    let p = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/golden/kvm-x86/zen4/lapic").join(name);
    let mut out = [0u8; STATE_SIZE];
    for line in std::fs::read_to_string(p).unwrap().lines().filter(|l| !l.starts_with('#')) {
        let (off, hex) = line.split_once(' ').unwrap();
        let off = usize::from_str_radix(off, 16).unwrap();
        for i in 0..16 { out[off + i] = u8::from_str_radix(&hex[i * 2..i * 2 + 2], 16).unwrap(); }
    }
    out
}
fn dw(p: &[u8; STATE_SIZE], off: u32) -> u32 { u32::from_le_bytes(p[off as usize..off as usize + 4].try_into().unwrap()) }

/// Registers whose model value legitimately differs from Linux's page: none (VERSION includes bit 24 like Linux).
const GOLD_SKIP: [u32; 0] = [];

#[test]
fn golden_linux_get_lapic_roundtrip() {
    for name in ["get_lapic-bsp-running.txt", "get_lapic-bsp-reset.txt", "get_lapic-ap1-reset.txt"] {
        let g = golden_page(name);
        let mut l = Lapic::new(0, false);
        l.set_state(&g, t(1_000_000));
        let o = l.get_state(t(1_000_000));
        for i in 0..64u32 {
            let off = i * 16;
            if GOLD_SKIP.contains(&off) { continue; }
            assert_eq!(dw(&o, off), dw(&g, off), "{name}: register {off:#x}");
        }
        // Everything between the 16-byte strided registers is zero in Linux's page too.
        for (i, b) in g.iter().enumerate() { if i % 16 >= 4 { assert_eq!(*b, 0, "{name}: byte {i:#x}"); } }
        for (i, b) in o.iter().enumerate() { if i % 16 >= 4 { assert_eq!(*b, 0, "{name}: ours byte {i:#x}"); } }
    }
}

#[test]
fn golden_linux_running_bsp_decodes() {
    let g = golden_page("get_lapic-bsp-running.txt");
    let mut l = Lapic::new(0, true);
    l.set_state(&g, t(5_000_000));
    // Periodic timer, vector 0x20, divide-by-16 (TDCR 0xb), initial count 0x989680; the remaining count resumes from the page.
    assert_eq!(l.timer_mode(), TIMER_PERIODIC);
    assert!(l.sw_enabled());
    assert_eq!(l.ccr(t(5_000_000)), dw(&g, TMCCT));
    assert!(l.timer_deadline().is_some());
    // The page's version dword is the Linux one.
    assert_eq!(dw(&g, VERSION) & 0xFFFF, 0x14);
    assert_eq!((dw(&g, VERSION) >> 16) & 0xFF, 5);
}

#[test]
fn directed_eoi_suppresses_broadcast() {
    let mut l = xapic(0);
    assert!(l.deliver(DM_FIXED, 0x41, true, true));
    assert_eq!(l.ack(), Some(0x41));
    assert_eq!(l.eoi(), Some(0x41)); // broadcast: forwarded to the IOAPIC
    assert!(l.deliver(DM_FIXED, 0x41, true, true));
    l.ack();
    wr(&mut l, SVR, 0x1FF | SVR_EOI_SUPPRESS);
    assert_eq!(l.eoi(), None); // directed EOI: the guest writes the IOAPIC itself
    assert!(!l.isr(0x41));
}

#[test]
fn esr_error_fires_error_lvt() {
    let mut l = xapic(0);
    wr(&mut l, LVT_ERROR, 0x00FE); // unmasked, fixed, vector 0xFE
    assert!(!l.deliver(DM_FIXED, 3, false, true)); // illegal receive vector
    assert_eq!(rd(&l, ESR) & ESR_RECV_ILLEGAL_VECTOR, ESR_RECV_ILLEGAL_VECTOR);
    assert!(l.irr(0xFE));
    // Same error again: no new bit, no second interrupt.
    assert_eq!(l.ack(), Some(0xFE));
    l.eoi();
    assert!(!l.deliver(DM_FIXED, 3, false, true));
    assert!(!l.irr(0xFE));
    // After ESR is cleared the error is new again.
    wr(&mut l, ESR, 0);
    assert!(!l.deliver(DM_FIXED, 3, false, true));
    assert!(l.irr(0xFE));
    // Masked error LVT: ESR only.
    let mut m = xapic(1);
    assert!(!m.deliver(DM_FIXED, 3, false, true));
    assert_eq!(m.highest_irr(), None);
}

#[test]
fn lowest_priority_arbitration() {
    assert_eq!(pick_lowest(&[], 0), None);
    assert_eq!(pick_lowest(&[(0, 0x50), (1, 0x20), (2, 0x30)], 0), Some(1));
    // Equal classes (low nibble ignored): rotate from the cursor, wrapping.
    let c = [(0, 0x20), (1, 0x2F), (2, 0x20), (3, 0x70)];
    assert_eq!(pick_lowest(&c, 0), Some(0));
    assert_eq!(pick_lowest(&c, 1), Some(1));
    assert_eq!(pick_lowest(&c, 3), Some(0));
    assert_eq!(pick_lowest(&c, 9), Some(0));
}
