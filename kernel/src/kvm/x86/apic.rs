//! In-kernel LAPIC glue for the split irqchip (svm.md lane 12): per-VM routing state, IPI/MSI delivery to the
//! `kvm::x86::lapic::Lapic` models, GSI routing table (MSI only), IOAPIC EOI bookkeeping, GET/SET_LAPIC helpers.
//! The LAPIC models live outside the vCPU's `run` mutex so any thread may deliver to any vCPU; the target is kicked
//! after the register state changed (the vCPU re-reads its LAPIC at the top of every run-loop iteration).
use super::*;
use ::kvm::x86::lapic::{self as la, Ipi, Lapic, Now};
use super::state::{EFAULT, EINVAL};

pub struct XRoute { pub gsi: u32, pub addr: u64, pub data: u32 }

pub struct VmApic {
    /// KVM_CAP_SPLIT_IRQCHIP enabled: every vCPU has an in-kernel LAPIC.
    pub split: AtomicBool,
    pub pins: AtomicU32,
    /// KVM_CAP_X2APIC_API flags.
    pub x2api: AtomicU32,
    pub lapics: [Mutex<Option<Lapic>>; KVM_MAX_VCPUS as usize],
    pub routes: Mutex<Vec<XRoute>>,
    /// Round-robin cursor for lowest-priority arbitration.
    pub rr: AtomicUsize,
}
impl VmApic {
    pub fn new() -> VmApic {
        VmApic { split: AtomicBool::new(false), pins: AtomicU32::new(0), x2api: AtomicU32::new(0),
                 lapics: [const { Mutex::new(None) }; KVM_MAX_VCPUS as usize], routes: Mutex::new(Vec::new()), rr: AtomicUsize::new(0) }
    }
}

pub const X2APIC_API_USE_32BIT_IDS: u32 = 1;
pub const X2APIC_API_DISABLE_BROADCAST_QUIRK: u32 = 2;
pub const X2APIC_API_VALID: u32 = 3;
pub const MAX_IOAPIC_PINS: u64 = 24;

pub fn on(vm: &Vm) -> bool { vm.arch.apic.split.load(Ordering::Acquire) }

/// Run `f` on vCPU `id`'s LAPIC (created on first use); None when the VM has no in-kernel irqchip.
pub fn with<R>(vm: &Vm, id: usize, f: impl FnOnce(&mut Lapic) -> R) -> Option<R> {
    if !on(vm) || id >= KVM_MAX_VCPUS as usize { return None; }
    let mut g = vm.arch.apic.lapics[id].lock();
    let l = g.get_or_insert_with(|| Lapic::new(id as u32, id == 0));
    Some(f(l))
}

pub fn now(tsc_offset: u64) -> Now { Now { ns: sched::monotonic_ns(), tsc: state::rdtsc().wrapping_add(tsc_offset) } }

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

/// Deliver `ipi` from vCPU `src` (None = MSI / userspace) to its destination set. Returns the number of LAPICs that accepted it.
pub fn send_ipi(vm: &Vm, src: Option<usize>, ipi: &Ipi) -> usize {
    let n = KVM_MAX_VCPUS as usize;
    let exists = |i: usize| vm.vcpu(i).is_some();
    let mut targets: Vec<usize> = Vec::new();
    match ipi.shorthand {
        1 => { if let Some(s) = src { targets.push(s); } }
        2 => targets.extend((0..n).filter(|&i| exists(i))),
        3 => targets.extend((0..n).filter(|&i| exists(i) && Some(i) != src)),
        _ => {
            for i in (0..n).filter(|&i| exists(i)) {
                if with(vm, i, |l| l.dest_match(ipi.dest, ipi.logical, ipi.x2apic)) == Some(true) { targets.push(i); }
            }
            if ipi.mode == la::DM_LOWEST && targets.len() > 1 {
                let c: Vec<(usize, u8)> = targets.iter().filter_map(|&i| with(vm, i, |l| (i, l.ppr()))).collect();
                let rr = vm.arch.apic.rr.load(Ordering::Relaxed);
                if let Some(p) = la::pick_lowest(&c, rr) { vm.arch.apic.rr.store(p + 1, Ordering::Relaxed); targets = alloc::vec![p]; }
            }
        }
    }
    let mut ok = 0;
    for i in targets {
        if with(vm, i, |l| l.deliver_ipi(ipi)) == Some(true) { ok += 1; }
        kick_vcpu(vm, i);
    }
    ok
}

/// KVM_SIGNAL_MSI / an MSI route: the number of vCPUs the message reached.
pub fn signal_msi(vm: &Vm, addr: u64, data: u32) -> isize {
    send_ipi(vm, None, &Ipi::from_msi(addr, data)) as isize
}

fn route_of(vm: &Vm, gsi: u32) -> Option<(u64, u32)> {
    vm.arch.apic.routes.lock().iter().find(|r| r.gsi == gsi).map(|r| (r.addr, r.data))
}

/// KVM_IRQ_LINE(_STATUS) and irqfd: drive `gsi` through the routing table. Deassertion does nothing (split mode: userspace
/// owns the line state). -1 = no route / deassert, as `kvm_set_irq` on Linux.
pub fn route_gsi(vm: &Vm, gsi: u32, level: bool) -> isize {
    let Some((a, d)) = route_of(vm, gsi) else { return -1 };
    if !level { return -1; }
    signal_msi(vm, a, d)
}

impl Vm {
    /// irqfd trigger on x86: the GSI's MSI route.
    pub fn irqfd_fire(&self, gsi: u32) { route_gsi(self, gsi, true); }
    pub fn arch_irq_enabled(&self) -> bool { on(self) }
}

/// KVM_SET_GSI_ROUTING for the split irqchip: MSI entries only (an IRQCHIP route is EINVAL without an in-kernel PIC/IOAPIC).
pub fn set_routing(vm: &Vm, arg: usize) -> isize {
    use ::kvm::abi::*;
    if !on(vm) { return -EINVAL; }
    let hdr = match rd::<KvmIrqRoutingHdr>(arg) { Ok(h) => h, Err(e) => return e };
    if hdr.flags != 0 || hdr.nr > KVM_MAX_IRQ_ROUTES { return -EINVAL; }
    let mut ents = alloc::vec![KvmIrqRoutingEntry::default(); hdr.nr as usize];
    let n = ents.len() * core::mem::size_of::<KvmIrqRoutingEntry>();
    if n != 0 && unsafe { ua::copy_from_user(ents.as_mut_ptr() as *mut u8, arg + 8, n) } != 0 { return -EFAULT; }
    let mut out = Vec::with_capacity(ents.len());
    for e in &ents {
        if e.gsi >= KVM_MAX_IRQ_ROUTES || e.type_ != KVM_IRQ_ROUTING_MSI || e.flags & !KVM_MSI_VALID_DEVID != 0 { return -EINVAL; }
        out.push(XRoute { gsi: e.gsi, addr: e.u[0] as u64 | (e.u[1] as u64) << 32, data: e.u[2] });
    }
    *vm.arch.apic.routes.lock() = out;
    0
}

/// A level-triggered vector was EOI'd on a LAPIC: signal the resamplefds of irqfds whose MSI route carries that vector, and
/// report whether userspace's IOAPIC has to see it (KVM_EXIT_IOAPIC_EOI): some MSI route with this vector is level-triggered.
pub fn eoi(vm: &Vm, vector: u8) -> bool {
    let routes = vm.arch.apic.routes.lock();
    let level_route = |gsi: u32| routes.iter().find(|r| r.gsi == gsi).map_or(false, |r| r.data as u8 == vector && r.data & (1 << 15) != 0);
    let resample: Vec<usize> = vm.irqfds.lock().all().iter().filter(|e| level_route(e.gsi)).filter_map(|e| e.resample).collect();
    let user = routes.iter().any(|r| r.data as u8 == vector && r.data & (1 << 15) != 0);
    drop(routes);
    for s in resample { vfs::eventfd_slot_signal(s); }
    user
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
