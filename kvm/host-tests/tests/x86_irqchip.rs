//! PIC, IOAPIC and PIT models.
use kvm::x86::ioapic::{self, IoApic, NO_MSGS};
use kvm::x86::lapic::{self as la, Effect, Lapic, Now};
use kvm::x86::pic::{self, Pic};
use kvm::x86::pit::{self, Pit};

fn none() -> ioapic::Msgs { NO_MSGS }

/// The initialisation Linux does: vectors 0x30 and 0x38, everything unmasked.
fn pic() -> Pic {
    let mut p = Pic::new();
    for (port, v) in [(0x20, 0x11), (0x21, 0x30), (0x21, 4), (0x21, 1), (0xa0, 0x11), (0xa1, 0x38), (0xa1, 2), (0xa1, 1), (0x21, 0), (0xa1, 0)] { p.write(port, v); }
    p
}

#[test]
fn pic_edge_priority_and_eoi() {
    let mut p = pic();
    assert!(!p.output());
    assert_eq!(p.set_irq(4, true), 1);
    assert_eq!(p.set_irq(4, true), 1, "no edge: nothing was lost, as Linux counts");
    p.set_irq(4, false);
    assert_eq!(p.set_irq(4, true), 0, "an edge into a request that still waits");
    assert_eq!(p.set_irq(1, true), 1);
    assert_eq!(p.ack(), 0x31);
    assert!(!p.output(), "IRQ 4 waits for the EOI of IRQ 1");
    p.write(0x20, 0x20);
    assert_eq!(p.take_acked(), 2);
    assert_eq!(p.ack(), 0x34);
    p.write(0x20, 0x64); // specific EOI
    assert_eq!(p.take_acked(), 0x10);
    assert!(!p.output(), "the line is still up, but it is an edge");
    p.set_irq(4, false);
    p.set_irq(4, true);
    assert!(p.output());
}

#[test]
fn pic_cascade_level_and_mask() {
    let mut p = pic();
    p.write(0x4d1, 0xff);
    assert_eq!(p.read(0x4d1), 0xde, "IRQ 8 and 13 stay edges");
    p.set_irq(10, true);
    assert_eq!(p.ack(), 0x3a);
    p.write(0xa0, 0x20);
    p.write(0x20, 0x20);
    assert_eq!(p.take_acked(), 1 << 10 | 1 << 2);
    assert!(p.output(), "a level that is up comes again");
    p.set_irq(10, false);
    assert!(p.ack() == 0x3f || !p.output(), "gone: at most a spurious interrupt");
    p.write(0xa1, 0xff);
    assert_eq!(p.set_irq(12, true), -1);
    assert!(p.masked(12) && !p.masked(3));
    assert_eq!(p.set_irq(16, true), -1);
}

#[test]
fn pic_auto_eoi_reports_the_acknowledge() {
    let mut p = Pic::new();
    for (port, v) in [(0x20, 0x11), (0x21, 0x40), (0x21, 4), (0x21, 3), (0x21, 0)] { p.write(port, v); }
    p.set_irq(0, true);
    assert_eq!(p.ack(), 0x40);
    assert_eq!(p.take_acked(), 1);
}

#[test]
fn models_take_any_state() {
    let mut seed = 0x1234_5678_9abc_def1u64;
    let mut rnd = || { seed ^= seed << 13; seed ^= seed >> 7; seed ^= seed << 17; seed };
    for round in 0..3000u64 {
        let mut p = Pic::new();
        for chip in 0..2 { let mut b = [0u8; pic::STATE_SIZE]; b.fill_with(|| rnd() as u8); p.set_state(chip, &b); }
        for _ in 0..40 {
            let port = [0x20, 0x21, 0xa0, 0xa1, 0x4d0, 0x4d1][rnd() as usize % 6];
            p.write(port, rnd() as u8); p.read(port); p.set_irq(rnd() as u8 % 20, rnd() & 1 != 0);
            if p.output() { p.ack(); }
        }
        let mut b = [0u8; ioapic::STATE_SIZE]; b.fill_with(|| rnd() as u8);
        let mut a = IoApic::new();
        a.set_state(&b, &mut none());
        let base = u64::from_le_bytes(b[..8].try_into().unwrap());
        for _ in 0..40 {
            a.write(base, rnd() as u32, &mut none()); a.write(base.wrapping_add(16), rnd() as u32, &mut none()); a.read(base.wrapping_add(16));
            a.set_irq(rnd() as usize % 30, rnd() & 1 != 0, &mut none());
            let v = rnd() as u8; let pins = a.pins_of(v, true); a.eoi(pins, &mut none());
        }
        let mut b = [0u8; pit::STATE_SIZE]; b.fill_with(|| rnd() as u8);
        let mut now = if round & 1 == 0 { 5 } else { u64::MAX - 1000 };
        let mut t = Pit::new(true, now);
        t.set_state(&b, Some(rnd() as u32), now);
        for _ in 0..60 {
            let port = [0x40, 0x41, 0x42, 0x43, 0x61][rnd() as usize % 5];
            t.write(port, rnd() as u8, now); t.read(port, now); t.poll(now);
            now = now.saturating_add(rnd() % 100_000_000);
        }
    }
}

fn redir(a: &mut IoApic, pin: u32, v: u64) -> ioapic::Msgs {
    let mut out = NO_MSGS;
    a.write(ioapic::DEFAULT_BASE, 0x11 + pin * 2, &mut out); a.write(ioapic::DEFAULT_BASE + 16, (v >> 32) as u32, &mut out);
    a.write(ioapic::DEFAULT_BASE, 0x10 + pin * 2, &mut out); a.write(ioapic::DEFAULT_BASE + 16, v as u32, &mut out);
    out
}
fn set(a: &mut IoApic, pin: usize, l: bool) -> ioapic::Msgs { let mut out = NO_MSGS; a.set_irq(pin, l, &mut out); out }

#[test]
fn ioapic_registers() {
    let mut a = IoApic::new();
    let b = ioapic::DEFAULT_BASE;
    a.write(b, 1, &mut none());
    assert_eq!(a.read(b + 16), 0x0017_0011);
    a.write(b, 0, &mut none()); a.write(b + 16, 0xffff_ffff, &mut none());
    assert_eq!(a.read(b + 16), 0x0f00_0000);
    redir(&mut a, 5, 0x0300_0000_0001_f0ff | 1 << 14);
    a.write(b, 0x1a, &mut none());
    assert_eq!(a.read(b + 16), 0x0001_a0ff, "delivery status and remote IRR are read-only");
    a.write(b, 0x40, &mut none());
    assert_eq!(a.read(b + 16), !0);
    assert!(a.contains(b + 0xff) && !a.contains(b + 0x100) && !a.contains(b - 1));
}

#[test]
fn ioapic_level_waits_for_the_eoi() {
    let mut a = IoApic::new();
    redir(&mut a, 9, 0x0200_0000_0000_8051);
    let m = set(&mut a, 9, true)[9].unwrap();
    assert_eq!((m.vector, m.dest, m.level_trigger, m.logical), (0x51, 2, true, false));
    assert_eq!(set(&mut a, 9, true), NO_MSGS);
    assert_eq!(a.pins_of(0x51, true), 1 << 9);
    let mut out = NO_MSGS;
    a.eoi(1 << 9, &mut out);
    assert!(out[9].is_some(), "still up: sent again");
    set(&mut a, 9, false);
    let mut out = NO_MSGS;
    a.eoi(1 << 9, &mut out);
    assert_eq!(out, NO_MSGS);
    assert_eq!(a.pins_of(0x51, true), 0);
    // Nobody took it: the next assertion tries again.
    assert!(set(&mut a, 9, true)[9].is_some());
    a.undelivered(9);
    assert!(set(&mut a, 9, true)[9].is_some());
}

#[test]
fn ioapic_edges() {
    let mut a = IoApic::new();
    assert_eq!(set(&mut a, 2, true), NO_MSGS);
    assert!(redir(&mut a, 2, 0x30)[2].is_some(), "an edge from the masked time whose line is still up");
    assert_eq!(set(&mut a, 2, true), NO_MSGS);
    set(&mut a, 2, false);
    assert!(set(&mut a, 2, true)[2].is_some());
    assert_eq!((a.pins_of(0x30, false), a.pins_of(0x30, true)), (4, 0));
    // The state says "not pending" for the delivered edge: nothing is sent twice after a migration.
    let s = a.get_state();
    let mut out = NO_MSGS;
    IoApic::new().set_state(&s, &mut out);
    assert_eq!(out, NO_MSGS);
}

#[test]
fn lapic_with_a_kernel_ioapic() {
    let n = Now::default();
    let mut l = Lapic::new(0, true);
    l.set_kernel_ioapic();
    assert_eq!(l.mmio_read(la::VERSION, n), Ok(0x0005_0014), "no directed EOI");
    l.mmio_write(la::SVR, 0x11ff, n).unwrap();
    assert_eq!(l.mmio_read(la::SVR, n), Ok(0x1ff));
    l.deliver(la::DM_FIXED, 0x40, false, true); l.ack();
    assert_eq!(l.mmio_write(la::EOI, 0, n), Ok(Effect::EdgeEoi(0x40)));
    l.deliver(la::DM_FIXED, 0x41, true, true); l.ack();
    assert_eq!(l.mmio_write(la::EOI, 0, n), Ok(Effect::IoapicEoi(0x41)));
    assert_eq!(l.mmio_write(la::EOI, 0, n), Ok(Effect::None));
    l.reset(true);
    assert_eq!(l.mmio_read(la::VERSION, n), Ok(0x0005_0014));
}

const MS: u64 = 1_000_000;
/// Channel 0, mode 2, 1000 Hz.
fn tick(now: u64) -> Pit {
    let mut t = Pit::new(true, now);
    for (p, v) in [(0x43, 0x34), (0x40, 0xa9), (0x40, 0x04)] { t.write(p, v, now); }
    t
}

#[test]
fn pit_ticks_and_makes_up_for_lost_ones() {
    let mut t = tick(0);
    assert!(!t.poll(MS / 2));
    assert!(t.deadline().unwrap() > MS / 2);
    assert!(t.poll(10 * MS + MS / 2), "ten periods");
    assert!(!t.poll(10 * MS + MS / 2), "the guest has not taken the first one");
    let mut n = 1;
    while { t.ack(); t.deadline() == Some(0) } { assert!(t.poll(10 * MS + MS / 2)); n += 1; }
    assert_eq!(n, 10);
    // Without re-injection lost ticks are lost.
    let mut t = tick(0);
    t.reinject = false;
    assert!(t.poll(10 * MS + MS / 2) && !t.poll(10 * MS + MS / 2));
    assert!(t.poll(11 * MS + MS / 2));
}

#[test]
fn pit_counters() {
    let mut t = tick(0);
    t.write(0x43, 0, MS / 2); // latch
    let v = t.read(0x40, 9 * MS) as u32 | (t.read(0x40, 9 * MS) as u32) << 8;
    assert!((590..=600).contains(&v), "{v}");
    // Channel 2 as Linux uses it for the TSC: mode 0, gate through port 0x61, OUT goes up at the end.
    t.write(0x61, 1, 0);
    for (p, v) in [(0x43, 0xb0), (0x42, 0xff), (0x42, 0xff)] { t.write(p, v, 0); }
    assert_eq!(t.read(0x61, 10 * MS) & 0x20, 0);
    assert_eq!(t.read(0x61, 60 * MS) & 0x20, 0x20);
    // The shortest period does not keep the host busy.
    let mut t = Pit::new(false, 0);
    for (p, v) in [(0x43, 0x14), (0x40, 1)] { t.write(p, v, 0); }
    assert_eq!(t.deadline(), Some(pit::MIN_PERIOD_NS));
    assert!(!t.has_port(0x61) && t.has_port(0x43));
}

#[test]
fn pit_state_and_hpet() {
    let t = tick(5);
    let s = t.get_state();
    let mut u = Pit::new(true, 0);
    u.set_state(s[..pit::STATE_SIZE].try_into().unwrap(), Some(0), 5);
    assert_eq!(u.deadline(), t.deadline());
    assert_eq!(u.get_state(), s);
    u.set_state(s[..pit::STATE_SIZE].try_into().unwrap(), Some(pit::FLAG_HPET_LEGACY), 5);
    assert_eq!(u.deadline(), None, "the HPET has the tick");
}
