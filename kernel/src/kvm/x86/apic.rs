//! In-kernel interrupt controllers: per-VM routing state, IPI/MSI delivery to the `kvm::x86::lapic::Lapic` models, the GSI
//! routing table, IOAPIC EOI bookkeeping, GET/SET_LAPIC helpers, and with KVM_CREATE_IRQCHIP the PIC, the IOAPIC and the PIT.
//! The LAPIC models live outside the vCPU's `run` mutex so any thread may deliver to any vCPU; the target is kicked
//! after the register state changed (the vCPU re-reads its LAPIC at the top of every run-loop iteration).
use super::*;
use ::kvm::x86::lapic::{self as la, Ipi, Lapic, Now};
use ::kvm::x86::{ioapic, pic, pit};
use super::state::EINVAL;

/// Where a GSI goes: a message, or a pin of the in-kernel controllers (0..16 the PIC, then the IOAPIC).
#[derive(Clone, Copy)]
pub enum Dest { Msi { addr: u64, data: u32 }, Pin(u8) }
pub struct XRoute { pub gsi: u32, pub to: Dest }

/// A GSI can go to both PICs and the IOAPIC at once.
const MAX_DEST: usize = 3;
const PIC_PINS: usize = 16;
const NO_GSI: u16 = u16::MAX;
const IRQCHIP_SIZE: usize = 520;

/// The GSI routing table, sorted by GSI.
pub struct Routes {
    list: Vec<XRoute>,
    /// The GSI of each pin, for the acknowledge.
    gsi_of: [u16; PIC_PINS + ioapic::PINS],
}
impl Routes {
    const fn empty() -> Routes { Routes { list: Vec::new(), gsi_of: [NO_GSI; PIC_PINS + ioapic::PINS] } }
    /// The GSIs are below `KVM_MAX_IRQ_ROUTES`, the pins exist.
    fn new(mut list: Vec<XRoute>) -> Routes {
        list.sort_unstable_by_key(|r| r.gsi);
        let mut r = Routes { list, ..Routes::empty() };
        for x in &r.list { if let Dest::Pin(p) = x.to { r.gsi_of[p as usize] = x.gsi as u16; } }
        r
    }
}

/// Who holds a line up. Its level is that of all of them together.
pub const SRC_USER: u8 = 1;
pub const SRC_PIT: u8 = 2;
pub const SRC_RESAMPLE: u8 = 4;

/// PIC, IOAPIC and PIT of KVM_CREATE_IRQCHIP / KVM_CREATE_PIT2. Nothing is delivered and no other lock taken under its lock.
pub struct Chip {
    pic: pic::Pic,
    ioapic: ioapic::IoApic,
    pit: Option<pit::Pit>,
    src: [u8; PIC_PINS + ioapic::PINS],
}

pub struct VmApic {
    /// Every vCPU has an in-kernel LAPIC: KVM_CAP_SPLIT_IRQCHIP or KVM_CREATE_IRQCHIP.
    pub split: AtomicBool,
    /// KVM_CREATE_IRQCHIP: the PIC and the IOAPIC are here too. Set before `split`.
    pub full: AtomicBool,
    pub chip: Mutex<Chip>,
    pub pins: AtomicU32,
    /// KVM_CAP_X2APIC_API flags.
    pub x2api: AtomicU32,
    pub lapics: [Mutex<Option<Lapic>>; KVM_MAX_VCPUS as usize],
    pub routes: Mutex<Routes>,
    /// Round-robin cursor for lowest-priority arbitration.
    pub rr: AtomicUsize,
}
impl VmApic {
    pub fn new() -> VmApic {
        VmApic { split: AtomicBool::new(false), full: AtomicBool::new(false),
                 chip: Mutex::new(Chip { pic: pic::Pic::new(), ioapic: ioapic::IoApic::new(), pit: None, src: [0; PIC_PINS + ioapic::PINS] }),
                 pins: AtomicU32::new(0), x2api: AtomicU32::new(0),
                 lapics: [const { Mutex::new(None) }; KVM_MAX_VCPUS as usize], routes: Mutex::new(Routes::empty()), rr: AtomicUsize::new(0) }
    }
}

pub const X2APIC_API_USE_32BIT_IDS: u32 = 1;
pub const X2APIC_API_DISABLE_BROADCAST_QUIRK: u32 = 2;
pub const X2APIC_API_VALID: u32 = 3;
pub const MAX_IOAPIC_PINS: u64 = 24;

static OFFERED: AtomicBool = AtomicBool::new(false);
/// `kvm.irqchip=on|off` (default off): VMs may have the PIC, the IOAPIC and the PIT in the kernel. Split mode needs no option.
pub fn offered() -> bool { OFFERED.load(Ordering::Relaxed) }
pub(super) fn knob() {
    if !opt_on("kvm.irqchip=") { return; }
    OFFERED.store(true, Ordering::Relaxed);
    serial_print_str("[KVM] kvm.irqchip=on: PIC, IOAPIC and PIT in the kernel for VMs that ask for them\n");
}

pub fn on(vm: &Vm) -> bool { vm.arch.apic.split.load(Ordering::Acquire) }
/// The PIC and the IOAPIC are in the kernel too.
pub fn full(vm: &Vm) -> bool { vm.arch.apic.full.load(Ordering::Acquire) }

/// Run `f` on vCPU `id`'s LAPIC (created on first use); None when the VM has no in-kernel irqchip.
pub fn with<R>(vm: &Vm, id: usize, f: impl FnOnce(&mut Lapic) -> R) -> Option<R> {
    if !on(vm) || id >= KVM_MAX_VCPUS as usize { return None; }
    let mut g = vm.arch.apic.lapics[id].lock();
    let l = g.get_or_insert_with(|| {
        let mut l = Lapic::new(id as u32, id == 0);
        if full(vm) { l.set_kernel_ioapic(); }
        l
    });
    Some(f(l))
}

pub fn now(tsc_offset: u64) -> Now { Now { ns: kenv::monotonic_ns(), tsc: state::rdtsc().wrapping_add(tsc_offset) } }

/// Absolute monotonic ns of a LAPIC timer deadline (TSC-deadline values converted at the host rate).
pub fn deadline_ns(d: la::TimerDeadline, n: Now) -> u64 {
    match d {
        la::TimerDeadline::Ns(ns) => ns,
        la::TimerDeadline::Tsc(t) => {
            let khz = ioctl::host_tsc_khz().max(1) as u128;
            let dt = t.wrapping_sub(n.tsc);
            if dt > u64::MAX / 2 { n.ns } else { n.ns.saturating_add((dt as u128 * 1_000_000 / khz).min(u64::MAX as u128 / 4) as u64) }
        }
    }
}

fn kick_vcpu(vm: &Vm, i: usize) { if let Some(v) = vm.vcpu(i) { (kick_fn())(&v); } }

/// Deliver `ipi` from vCPU `src` (None = MSI / IOAPIC / userspace) to its destination set. Returns the number of LAPICs that accepted it.
pub fn send_ipi(vm: &Vm, src: Option<usize>, ipi: &Ipi) -> usize {
    const N: usize = KVM_MAX_VCPUS as usize;
    let mut to = [false; N];
    for i in (0..N).filter(|&i| ipi.shorthand == 1 || vm.vcpu(i).is_some()) {
        to[i] = match ipi.shorthand {
            1 => Some(i) == src,
            2 => true,
            3 => Some(i) != src,
            _ => with(vm, i, |l| l.dest_match(ipi.dest, ipi.logical, ipi.x2apic)) == Some(true),
        };
    }
    if ipi.shorthand == 0 && ipi.mode == la::DM_LOWEST && to.iter().filter(|t| **t).count() > 1 {
        let (mut c, mut n) = ([(0usize, 0u8); N], 0);
        for i in (0..N).filter(|&i| to[i]) { c[n] = (i, with(vm, i, |l| l.ppr()).unwrap_or(0)); n += 1; }
        let rr = vm.arch.apic.rr.load(Ordering::Relaxed);
        if let Some(p) = la::pick_lowest(&c[..n], rr) { vm.arch.apic.rr.store(p + 1, Ordering::Relaxed); to = [false; N]; to[p] = true; }
    }
    let mut ok = 0;
    for i in (0..N).filter(|&i| to[i]) {
        if with(vm, i, |l| l.deliver_ipi(ipi)) == Some(true) { ok += 1; }
        kick_vcpu(vm, i);
    }
    ok
}

/// KVM_SIGNAL_MSI / an MSI route: the number of vCPUs the message reached.
pub fn signal_msi(vm: &Vm, addr: u64, data: u32) -> isize {
    send_ipi(vm, None, &Ipi::from_msi(addr, data)) as isize
}

fn route_of(vm: &Vm, gsi: u32) -> [Option<Dest>; MAX_DEST] {
    let r = vm.arch.apic.routes.lock();
    let at = r.list.partition_point(|x| x.gsi < gsi);
    core::array::from_fn(|i| r.list.get(at + i).filter(|x| x.gsi == gsi).map(|x| x.to))
}

/// Drive `gsi` for the source `src` ([`SRC_USER`]...) through the routing table. An MSI is sent by a rising level only.
/// Like `kvm_set_irq` on Linux: -1 = no route or masked, 0 = it was up already, else the number of interrupts.
pub fn route_gsi(vm: &Vm, gsi: u32, level: bool, src: u8) -> isize {
    let mut ret = -1isize;
    for d in route_of(vm, gsi).into_iter().flatten() {
        let r = match d {
            Dest::Msi { addr, data } => if level { signal_msi(vm, addr, data) } else { -1 },
            Dest::Pin(p) => set_pin(vm, p as usize, level, src),
        };
        if r >= 0 { ret = r + ret.max(0); }
    }
    ret
}

/// Drive a pin of the in-kernel controllers: 0..16 the PIC, from [`PIC_PINS`] on the IOAPIC. Its level is that of all sources together.
fn set_pin(vm: &Vm, pin: usize, level: bool, src: u8) -> isize {
    let mut out = ioapic::NO_MSGS;
    let mut g = vm.arch.apic.chip.lock();
    let c = &mut *g;
    if level { c.src[pin] |= src; } else { c.src[pin] &= !src; }
    let up = c.src[pin] != 0;
    if pin < PIC_PINS {
        let r = c.pic.set_irq(pin as u8, up);
        let intr = c.pic.output();
        drop(g);
        if intr && up { kick_pic(vm, None); }
        return r as isize;
    }
    let p = pin - PIC_PINS;
    let new = c.ioapic.set_irq(p, up, &mut out);
    let masked = c.ioapic.masked(p);
    drop(g);
    if !up { return 1; }
    if new { deliver(vm, &out) as isize } else if masked { -1 } else { 0 }
}

/// Deliver what the IOAPIC sent. Not under its lock.
fn deliver(vm: &Vm, msgs: &ioapic::Msgs) -> usize {
    let mut n = 0;
    for (pin, m) in msgs.iter().enumerate() {
        let Some(m) = m else { continue };
        let k = send_ipi(vm, None, m);
        if k == 0 && m.level_trigger { vm.arch.apic.chip.lock().ioapic.undelivered(pin); }
        n += k;
    }
    n
}

/// The PIC has a request: wake the vCPUs that take it through LINT0. `me` looks at it by itself.
fn kick_pic(vm: &Vm, me: Option<usize>) {
    for i in (0..KVM_MAX_VCPUS as usize).filter(|&i| Some(i) != me && vm.vcpu(i).is_some()) {
        if with(vm, i, |l| l.accepts_extint()) == Some(true) { kick_vcpu(vm, i); }
    }
}
/// The PIC has an interrupt for vCPU `id`.
pub fn pic_pending(vm: &Vm, id: usize) -> bool {
    if !full(vm) { return false; }
    let out = vm.arch.apic.chip.lock().pic.output();
    out && with(vm, id, |l| l.accepts_extint()) == Some(true)
}
/// Interrupt acknowledge cycle: the vector to inject. `None` = another vCPU was faster.
pub fn pic_ack(vm: &Vm) -> Option<u8> {
    let (v, acked) = {
        let mut c = vm.arch.apic.chip.lock();
        if !c.pic.output() { return None; }
        (c.pic.ack(), c.pic.take_acked())
    };
    acked_pins(vm, 0, acked as u32);
    Some(v)
}

/// The guest is done with the interrupts of `pins`, counted from `first`: the next lost tick of the PIT, and the line of a
/// resampling irqfd goes down until the device raises it again.
fn acked_pins(vm: &Vm, first: usize, pins: u32) {
    if pins == 0 { return; }
    let gsis = vm.arch.apic.routes.lock().gsi_of;
    for p in (0..32).filter(|p| pins >> p & 1 != 0) {
        let Some(&gsi) = gsis.get(first + p) else { return };
        if gsi == NO_GSI { continue; }
        if gsi == 0 {
            let due = vm.arch.apic.chip.lock().pit.as_mut().map_or(false, |t| { t.ack(); t.deadline() == Some(0) });
            if due { kick_pit(vm, None); }
        }
        if vm.irqfds.lock().resamples(gsi as u32) {
            route_gsi(vm, gsi as u32, false, SRC_RESAMPLE);
            signal_resample(vm, |g| g == gsi as u32);
        }
    }
}

/// Signal the resamplefds of the irqfds whose GSI fits. No memory needed.
fn signal_resample(vm: &Vm, fits: impl Fn(u32) -> bool) {
    let mut at = 0;
    loop {
        let hit = vm.irqfds.lock().next_resample(at, &fits);
        let Some((i, slot)) = hit else { return };
        vfs::eventfd_slot_signal(slot);
        at = i + 1;
    }
}

/// The vCPU that runs the PIT: the one with the lowest number.
fn pit_vcpu(vm: &Vm) -> Option<usize> { (0..KVM_MAX_VCPUS as usize).find(|&i| vm.vcpu(i).is_some()) }
fn kick_pit(vm: &Vm, me: Option<usize>) { if let Some(i) = pit_vcpu(vm).filter(|&i| Some(i) != me) { kick_vcpu(vm, i); } }

/// The tick, from the run loop of vCPU `id`. Returns when it has to be called again.
pub fn pit_poll(vm: &Vm, id: usize, now_ns: u64) -> Option<u64> {
    if !full(vm) || pit_vcpu(vm) != Some(id) { return None; }
    let fire = vm.arch.apic.chip.lock().pit.as_mut()?.poll(now_ns);
    if fire { route_gsi(vm, 0, true, SRC_PIT); route_gsi(vm, 0, false, SRC_PIT); }
    vm.arch.apic.chip.lock().pit.as_ref()?.deadline()
}

/// The pins GSI 0 (the PIT) arrives at are masked.
fn tick_masked(c: &Chip, d: &[Option<Dest>; MAX_DEST]) -> [bool; MAX_DEST] {
    d.map(|d| match d { Some(Dest::Pin(p)) if (p as usize) < PIC_PINS => c.pic.masked(p), Some(Dest::Pin(p)) => c.ioapic.masked(p as usize - PIC_PINS), _ => false })
}
/// After a register write: when the tick was unmasked, the ticks lost until then are forgotten.
fn tick_unmasked(c: &mut Chip, d: &[Option<Dest>; MAX_DEST], before: [bool; MAX_DEST]) {
    let now = tick_masked(c, d);
    if before.iter().zip(now).any(|(b, n)| *b && !n) { if let Some(t) = c.pit.as_mut() { t.reset_reinject(); } }
}

/// A port access of vCPU `id`. `None` = not a port of the in-kernel controllers; a read returns the data.
pub fn pio(vm: &Vm, id: usize, port: u16, size: u8, write: bool, data: u64) -> Option<u64> {
    if !full(vm) { return None; }
    if pic::Pic::has_port(port) {
        // Linux takes bytes only; anything else goes nowhere.
        if size != 1 { return Some(0); }
        let tick = route_of(vm, 0);
        let mut c = vm.arch.apic.chip.lock();
        let before = tick_masked(&c, &tick);
        let r = if write { c.pic.write(port, data as u8); 0 } else { c.pic.read(port) as u64 };
        tick_unmasked(&mut c, &tick, before);
        let (intr, acked) = (c.pic.output(), c.pic.take_acked());
        drop(c);
        acked_pins(vm, 0, acked as u32);
        if intr { kick_pic(vm, Some(id)); }
        return Some(r);
    }
    let now = kenv::monotonic_ns();
    let mut c = vm.arch.apic.chip.lock();
    let t = c.pit.as_mut().filter(|t| t.has_port(port))?;
    if !write { return Some(t.read(port, now) as u64); }
    t.write(port, data as u8, now);
    drop(c);
    kick_pit(vm, Some(id));
    Some(0)
}

/// An access to the registers of the in-kernel IOAPIC. `None` = not there.
pub fn ioapic_mmio(vm: &Vm, addr: u64, size: u8, write: bool, data: u64) -> Option<u64> {
    if !full(vm) || !vm.arch.apic.chip.lock().ioapic.contains(addr) { return None; }
    if !write { return Some(vm.arch.apic.chip.lock().ioapic.read(addr) as u64); }
    let v = match size { 1 => data as u8 as u32, 2 => data as u16 as u32, _ => data as u32 };
    let tick = route_of(vm, 0);
    let mut out = ioapic::NO_MSGS;
    {
        let mut c = vm.arch.apic.chip.lock();
        let before = tick_masked(&c, &tick);
        c.ioapic.write(addr, v, &mut out);
        tick_unmasked(&mut c, &tick, before);
    }
    deliver(vm, &out);
    Some(0)
}

/// EOI of `vector` for the in-kernel IOAPIC.
pub fn ioapic_eoi(vm: &Vm, vector: u8, level: bool) {
    let pins = vm.arch.apic.chip.lock().ioapic.pins_of(vector, level);
    acked_pins(vm, PIC_PINS, pins);
    if !level || pins == 0 { return; }
    let mut out = ioapic::NO_MSGS;
    vm.arch.apic.chip.lock().ioapic.eoi(pins, &mut out);
    deliver(vm, &out);
}

impl Vm {
    /// irqfd trigger on x86. An irqfd with a resamplefd keeps the line up until the guest's EOI.
    pub fn irqfd_fire(&self, gsi: u32) {
        if !full(self) { route_gsi(self, gsi, true, SRC_USER); return; }
        let resample = self.irqfds.lock().resamples(gsi);
        if resample { route_gsi(self, gsi, true, SRC_RESAMPLE); return; }
        route_gsi(self, gsi, true, SRC_USER);
        route_gsi(self, gsi, false, SRC_USER);
    }
    /// An irqfd was taken away: nobody lowers its line any more.
    pub fn irqfd_gone(&self, e: &::kvm::irqfd::Irqfd) {
        if e.resample.is_some() && full(self) && !self.irqfds.lock().resamples(e.gsi) { route_gsi(self, e.gsi, false, SRC_RESAMPLE); }
    }
    pub fn arch_irq_enabled(&self) -> bool { on(self) }
}

const ENOMEM: isize = 12;
const EEXIST: isize = 17;
const ENOENT: isize = 2;
const ENXIO: isize = 6;

/// Run `f` while the VM has no vCPU and none can be added (`vcpu::create` enters it under the same lock); EINVAL when it has one.
/// So all vCPUs of a VM see the same interrupt controllers.
fn before_vcpus(vm: &Vm, f: impl FnOnce() -> isize) -> isize {
    let t = vm.vcpus.lock();
    if t.iter().flatten().any(|w| w.strong_count() > 0) { return -EINVAL; }
    f()
}

/// KVM_CAP_SPLIT_IRQCHIP: once, before any vCPU, at most 24 reserved IOAPIC pins.
pub fn enable_split(vm: &Vm, pins: u64) -> isize {
    if pins > MAX_IOAPIC_PINS { return -EINVAL; }
    before_vcpus(vm, || {
        if on(vm) { return -EINVAL; }
        vm.arch.apic.pins.store(pins as u32, Ordering::Relaxed);
        vm.arch.apic.split.store(true, Ordering::Release);
        0
    })
}

/// KVM_CREATE_IRQCHIP: LAPIC, IOAPIC and PIC in the kernel, GSI n on pin n of both.
pub fn create_irqchip(vm: &Vm) -> isize {
    if on(vm) { return -EEXIST; }
    let mut list = Vec::new();
    if list.try_reserve_exact(PIC_PINS + ioapic::PINS).is_err() { return -ENOMEM; }
    for gsi in 0..ioapic::PINS {
        if gsi < PIC_PINS { list.push(XRoute { gsi: gsi as u32, to: Dest::Pin(gsi as u8) }); }
        list.push(XRoute { gsi: gsi as u32, to: Dest::Pin((PIC_PINS + gsi) as u8) });
    }
    let mut r = Routes::new(list);
    before_vcpus(vm, || {
        if on(vm) { return -EEXIST; }
        core::mem::swap(&mut *vm.arch.apic.routes.lock(), &mut r); // the old table is freed after the unlock
        vm.arch.apic.full.store(true, Ordering::Release);
        vm.arch.apic.split.store(true, Ordering::Release);
        0
    })
}

/// KVM_CREATE_PIT / KVM_CREATE_PIT2.
pub fn create_pit(vm: &Vm, speaker: bool) -> isize {
    if !full(vm) { return -ENOENT; }
    let now = kenv::monotonic_ns();
    let mut c = vm.arch.apic.chip.lock();
    if c.pit.is_some() { return -EEXIST; }
    c.pit = Some(pit::Pit::new(speaker, now));
    0
}
pub fn pit_state(vm: &Vm) -> Option<[u8; pit::STATE2_SIZE]> { vm.arch.apic.chip.lock().pit.as_ref().map(|t| t.get_state()) }
/// `flags` = None: KVM_SET_PIT, which has none.
pub fn set_pit_state(vm: &Vm, b: &[u8; pit::STATE_SIZE], flags: Option<u32>) -> isize {
    let now = kenv::monotonic_ns();
    match vm.arch.apic.chip.lock().pit.as_mut() { Some(t) => t.set_state(b, flags, now), None => return -ENXIO }
    kick_pit(vm, None);
    0
}
pub fn set_reinject(vm: &Vm, on: bool) -> isize {
    match vm.arch.apic.chip.lock().pit.as_mut() { Some(t) => { t.reset_reinject(); t.reinject = on; 0 } None => -ENXIO }
}

/// KVM_GET_IRQCHIP: struct kvm_irqchip { u32 chip_id; u32 pad; u8 state[512] }.
pub fn get_irqchip(vm: &Vm, arg: usize) -> isize {
    if !full(vm) { return -ENXIO; }
    let mut b = [0u8; IRQCHIP_SIZE];
    let id = match rd::<u32>(arg) { Ok(i) => i, Err(e) => return e };
    b[..4].copy_from_slice(&id.to_le_bytes());
    {
        let c = vm.arch.apic.chip.lock();
        match id {
            0 | 1 => b[8..8 + pic::STATE_SIZE].copy_from_slice(&c.pic.get_state(id as usize)),
            2 => b[8..8 + ioapic::STATE_SIZE].copy_from_slice(&c.ioapic.get_state()),
            _ => return -EINVAL,
        }
    }
    wr(arg, &b)
}
/// KVM_SET_IRQCHIP. What is pending in the new state is delivered.
pub fn set_irqchip(vm: &Vm, arg: usize) -> isize {
    if !full(vm) { return -ENXIO; }
    let b = match rd::<[u8; IRQCHIP_SIZE]>(arg) { Ok(b) => b, Err(e) => return e };
    let id = u32::from_le_bytes([b[0], b[1], b[2], b[3]]);
    match id {
        0 | 1 => {
            let mut s = [0u8; pic::STATE_SIZE];
            s.copy_from_slice(&b[8..8 + pic::STATE_SIZE]);
            let intr = { let mut c = vm.arch.apic.chip.lock(); c.pic.set_state(id as usize, &s); c.pic.output() };
            if intr { kick_pic(vm, None); }
        }
        2 => {
            let mut s = [0u8; ioapic::STATE_SIZE];
            s.copy_from_slice(&b[8..8 + ioapic::STATE_SIZE]);
            let mut out = ioapic::NO_MSGS;
            vm.arch.apic.chip.lock().ioapic.set_state(&s, &mut out);
            deliver(vm, &out);
        }
        _ => return -EINVAL,
    }
    0
}

/// KVM_SET_GSI_ROUTING. Pins of the PIC and the IOAPIC exist only with KVM_CREATE_IRQCHIP (EINVAL else). As on Linux a GSI has
/// one MSI, or at most one pin of each controller.
pub fn set_routing(vm: &Vm, arg: usize) -> isize {
    use ::kvm::abi::*;
    if !on(vm) { return -EINVAL; }
    let hdr = match rd::<KvmIrqRoutingHdr>(arg) { Ok(h) => h, Err(e) => return e };
    if hdr.flags != 0 || hdr.nr > KVM_MAX_IRQ_ROUTES { return -EINVAL; }
    let (mut list, size) = (Vec::new(), core::mem::size_of::<KvmIrqRoutingEntry>());
    if list.try_reserve_exact(hdr.nr as usize).is_err() { return -ENOMEM; }
    for i in 0..hdr.nr as usize {
        let e = match rd::<KvmIrqRoutingEntry>(arg + 8 + i * size) { Ok(e) => e, Err(e) => return e };
        if e.gsi >= KVM_MAX_IRQ_ROUTES { return -EINVAL; }
        let to = match e.type_ {
            KVM_IRQ_ROUTING_MSI if e.flags & !KVM_MSI_VALID_DEVID == 0 => Dest::Msi { addr: e.u[0] as u64 | (e.u[1] as u64) << 32, data: e.u[2] },
            KVM_IRQ_ROUTING_IRQCHIP if full(vm) && e.flags == 0 => match (e.u[0], e.u[1]) {
                (c @ (0 | 1), p) if p < 8 => Dest::Pin((c * 8 + p) as u8),
                (2, p) if p < ioapic::PINS as u32 => Dest::Pin((PIC_PINS as u32 + p) as u8),
                _ => return -EINVAL,
            },
            _ => return -EINVAL,
        };
        list.push(XRoute { gsi: e.gsi, to });
    }
    let new = Routes::new(list);
    // The first or second PIC and the IOAPIC count as three controllers.
    let chip = |d: Dest| match d { Dest::Msi { .. } => 3, Dest::Pin(p) => (p >> 3).min(2) };
    for (i, a) in new.list.iter().enumerate() {
        for b in new.list[i + 1..].iter().take_while(|b| b.gsi == a.gsi) {
            if chip(a.to) == 3 || chip(b.to) == 3 || chip(a.to) == chip(b.to) { return -EINVAL; }
        }
    }
    let old = core::mem::replace(&mut *vm.arch.apic.routes.lock(), new);
    drop(old); // not under the lock
    0
}

/// A level-triggered vector was EOI'd on a LAPIC. With the IOAPIC in the kernel it goes there. In split mode: signal the
/// resamplefds of irqfds whose MSI route carries that vector, and report whether userspace's IOAPIC has to see it
/// (KVM_EXIT_IOAPIC_EOI): some MSI route with this vector is level-triggered.
pub fn eoi(vm: &Vm, vector: u8) -> bool {
    if full(vm) { ioapic_eoi(vm, vector, true); return false; }
    let level = |d: Dest| matches!(d, Dest::Msi { data, .. } if data as u8 == vector && data & (1 << 15) != 0);
    if !vm.arch.apic.routes.lock().list.iter().any(|r| level(r.to)) { return false; }
    signal_resample(vm, |gsi| route_of(vm, gsi)[0].map_or(false, level));
    true
}

/// KVM_GET_LAPIC: with X2APIC_API 32-bit IDs off, the x2APIC-mode ID dword is in xAPIC format (id << 24) like Linux's.
pub fn get_lapic(vm: &Vm, id: usize, tsc_offset: u64) -> Option<[u8; la::STATE_SIZE]> {
    let flags = vm.arch.apic.x2api.load(Ordering::Relaxed);
    with(vm, id, |l| {
        let mut b = l.get_state(now(tsc_offset));
        if l.mode() == la::ApicMode::X2Apic && flags & X2APIC_API_USE_32BIT_IDS == 0 {
            let v = l.id() << 24;
            b[0x20..0x24].copy_from_slice(&v.to_le_bytes());
        }
        b
    })
}
pub fn set_lapic(vm: &Vm, id: usize, tsc_offset: u64, st: &mut [u8; la::STATE_SIZE]) -> bool {
    let flags = vm.arch.apic.x2api.load(Ordering::Relaxed);
    with(vm, id, |l| {
        if l.mode() == la::ApicMode::X2Apic && flags & X2APIC_API_USE_32BIT_IDS == 0 {
            let v = u32::from_le_bytes(st[0x20..0x24].try_into().unwrap()) >> 24;
            st[0x20..0x24].copy_from_slice(&v.to_le_bytes());
        }
        l.set_state(st, now(tsc_offset));
    }).is_some()
}
