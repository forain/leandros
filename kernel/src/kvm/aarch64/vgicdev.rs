//! In-kernel vGIC backend: KVM_CREATE_DEVICE (GICv3 / GICv2), device attributes, KVM_IRQ_LINE.
//! The state machine is `kvm::vgic::Vgic` (pure, host-tested); `run.rs` syncs it with the
//! ICH_* registers around every guest entry.
use super::*;
use ::kvm::abi::vgic::*;
use ::kvm::vgic::{ItsOps, Version, Vgic, VgicCell};

const EINTR: i32 = 4;
const ENODEV: i32 = 19;

pub struct Dev { vm: Arc<Vm> }

/// The VM's vGIC for the operations that also need guest memory (`ItsOps`): the spin lock is held for one step at a time.
/// The caller holds `VmArch::its_lock`.
pub(super) struct VmVgic<'a>(&'a Vm);
impl<'a> VmVgic<'a> {
    /// `None` without a vGIC. Once created it stays as long as the VM.
    pub(super) fn new(vm: &'a Vm) -> Option<Self> { vm.vgic.lock().is_some().then(|| VmVgic(vm)) }
    /// End of a pass: note whether work is left and take the vCPUs to kick.
    pub(super) fn finish(&mut self) -> u64 {
        let vm = self.0;
        self.with(|g| { vm.arch.its_more.store(g.its_work(), Ordering::Relaxed); g.take_kicks() })
    }
}
impl VgicCell for VmVgic<'_> {
    fn with<R>(&mut self, f: impl FnOnce(&mut Vgic) -> R) -> R { f(self.0.vgic.lock().as_mut().expect("kvm: the vGIC is never removed")) }
}

/// Guest memory as the ITS sees it (command queue, LPI property table): the memslot's host mapping,
/// read from the calling vCPU/VMM thread, which runs in the VMM's address space. An access can fault and sleep.
/// It fails when the process is dying, so that a kill does not wait for the end of a large table.
pub(super) struct VmMem<'a>(&'a Vm, Option<&'a Vcpu>, u32);
impl<'a> VmMem<'a> {
    pub(super) fn new(vm: &'a Vm, v: Option<&'a Vcpu>) -> Self { VmMem(vm, v, 0) }
    /// Before every access: the tables can have millions of entries. The look for a kill may take the run queue lock (always
    /// for a thread with KVM_SET_SIGNAL_MASK), so only one access in 64 has it.
    fn may_go_on(&mut self) -> bool {
        kenv::preempt_check();
        self.2 = self.2.wrapping_add(1);
        self.2 % 64 != 1 || !kenv::fatal_signal_pending()
    }
}
impl ::kvm::vgic::its::GuestMem for VmMem<'_> {
    fn read(&mut self, mut gpa: u64, buf: &mut [u8]) -> bool {
        if !self.may_go_on() { return false; }
        let mut done = 0;
        while done < buf.len() {
            let n = (4096 - (gpa as usize & 0xfff)).min(buf.len() - done);
            let Some((hva, _)) = self.0.slots.lock().gpa_to_hva(gpa) else { return false };
            if unsafe { ua::copy_from_user(buf[done..].as_mut_ptr(), hva as usize, n) } != 0 { return false; }
            gpa += n as u64;
            done += n;
        }
        true
    }
    fn write(&mut self, mut gpa: u64, buf: &[u8]) -> bool {
        if !self.may_go_on() { return false; }
        let mut done = 0;
        while done < buf.len() {
            let n = (4096 - (gpa as usize & 0xfff)).min(buf.len() - done);
            let Some((hva, slot)) = self.0.slots.lock().gpa_to_hva(gpa) else { return false };
            if slot.readonly() { return false; } // KVM_MEM_READONLY: kvm_write_guest refuses
            if unsafe { ua::copy_to_user(hva as usize, buf[done..].as_ptr(), n) } != 0 { return false; }
            self.0.mark_dirty_in(self.1, gpa); // Linux kvm_write_guest -> mark_page_dirty (vCPU context: that vCPU's ring)
            gpa += n as u64;
            done += n;
        }
        true
    }
}

/// KVM_DEV_TYPE_ARM_VGIC_ITS: its state lives in the vGIC (`Vgic::its`).
pub struct ItsDev { vm: Arc<Vm> }

impl DeviceOps for ItsDev {
    fn attr(&self, op: AttrOp, a: &mut KvmDeviceAttr) -> Result<(), i32> {
        if op == AttrOp::Has { return Vgic::its_attr_has(a.group, a.attr); }
        let sz = match a.group {
            GRP_CTRL => 0,
            GRP_ADDR => 8,
            _ if matches!(a.attr, 0x8 | 0x80 | 0x88 | 0x90 | 0x100..=0x138) => 8,
            _ => 4,
        };
        let mut val = 0u64;
        if op == AttrOp::Set && sz != 0 {
            let mut b = [0u8; 8];
            if unsafe { ua::copy_from_user(b.as_mut_ptr(), a.addr as usize, sz) } != 0 { return Err(14); }
            val = u64::from_le_bytes(b);
        }
        // A register read changes nothing and needs no ITS lock (Linux reads GITS_CREADR without one too).
        let _its = if op == AttrOp::Set { Some(self.vm.arch.its_lock.lock_killable().ok_or(EINTR)?) } else { None };
        let mut cell = VmVgic::new(&self.vm).ok_or(ENODEV)?;
        let mut mem = VmMem::new(&self.vm, None);
        let r = cell.its_attr_access(a.group, a.attr, &mut val, op == AttrOp::Set, &mut mem);
        if op == AttrOp::Set {
            kick::kick_mask(&self.vm, cell.finish());
            r?;
            // As on Linux the queue is empty when the ioctl returns, unless a signal ends the work early: then the
            // next KVM_RUN goes on with it.
            while self.vm.arch.its_more.load(Ordering::Relaxed) && !kenv::signal_pending() {
                kenv::preempt_check();
                cell.lpi_pending_sync(&mut mem);
                cell.its_step(&mut mem);
                kick::kick_mask(&self.vm, cell.finish());
            }
        } else { r?; }
        if op == AttrOp::Get && sz != 0 {
            let b = val.to_le_bytes();
            if unsafe { ua::copy_to_user(a.addr as usize, b.as_ptr(), sz) } != 0 { return Err(14); }
        }
        Ok(())
    }
}

/// Bytes the user buffer behind a device attribute holds.
fn val_size(group: u32, attr: u64) -> usize {
    match group {
        GRP_CTRL => 0,
        GRP_ADDR | GRP_CPU_SYSREGS => 8,
        // GICv3 IROUTER<n> (offset 0x6100..0x8000) is a 64-bit register.
        GRP_DIST_REGS if (0x6100..0x8000).contains(&(attr & 0xffff_ffff)) => 8,
        _ => 4,
    }
}

impl Dev {
    /// KVM_DEV_ARM_VGIC_SAVE_PENDING_TABLES.
    fn save_pending(&self) -> Result<(), i32> {
        let _its = self.vm.arch.its_lock.lock_killable().ok_or(EINTR)?;
        let mut cell = VmVgic::new(&self.vm).ok_or(ENODEV)?;
        cell.with(|g| g.attr_has(GRP_CTRL, CTRL_SAVE_PENDING_TABLES).and_then(|()| if g.inited { Ok(()) } else { Err(16) }))?;
        cell.save_pending_tables(&mut VmMem::new(&self.vm, None))
    }

    /// GRP_CPU_SYSREGS (GICv3) / GRP_CPU_REGS (GICv2): the guest's CPU interface lives in the vCPU's
    /// ICH_VMCR/AP0R/AP1R (GICH_VMCR/APR), not in the vGIC state (Linux vgic-sys-reg-v3.c, vgic_v2_get_vmcr).
    fn cpu_iface(&self, op: AttrOp, a: &mut KvmDeviceAttr) -> Result<(), i32> {
        let v3 = self.vm.vgic.lock().as_ref().ok_or(ENODEV)?.version == Version::V3;
        if v3 != (a.group == GRP_CPU_SYSREGS) { return Err(6); }
        let vcpu = self.vm.vcpu((a.attr >> 32 & 0xff) as usize).ok_or(22)?;
        let sz = val_size(a.group, a.attr);
        let write = op == AttrOp::Set;
        let mut val = 0u64;
        if write {
            let mut b = [0u8; 8];
            if unsafe { ua::copy_from_user(b.as_mut_ptr(), a.addr as usize, sz) } != 0 { return Err(14); }
            val = u64::from_le_bytes(b);
        }
        {
            let mut arch = vcpu.arch.lock();
            let hw = arch.hw_mut().ok_or(22)?;
            if v3 {
                ::kvm::vgic::cpuif::v3_sysreg(&mut hw.ich, kenv::a64::v3_vtr(), a.attr & 0xffff, write, &mut val)?;
            } else {
                ::kvm::vgic::cpuif::v2_cpu(&mut hw.ich, a.attr & 0xffff_ffff, write, &mut val)?;
            }
        }
        if !write {
            let b = val.to_le_bytes();
            if unsafe { ua::copy_to_user(a.addr as usize, b.as_ptr(), sz) } != 0 { return Err(14); }
        }
        Ok(())
    }
}

impl DeviceOps for Dev {
    fn attr(&self, op: AttrOp, a: &mut KvmDeviceAttr) -> Result<(), i32> {
        if op != AttrOp::Has && matches!(a.group, GRP_CPU_SYSREGS | GRP_CPU_REGS) { return self.cpu_iface(op, a); }
        let sz = val_size(a.group, a.attr);
        let mut val = 0u64;
        if op == AttrOp::Set && sz != 0 {
            let mut b = [0u8; 8];
            if unsafe { ua::copy_from_user(b.as_mut_ptr(), a.addr as usize, sz) } != 0 { return Err(14); }
            val = u64::from_le_bytes(b);
        }
        if op == AttrOp::Set && a.group == GRP_CTRL && a.attr == CTRL_SAVE_PENDING_TABLES { return self.save_pending(); }
        // Held until the attribute is set: KVM_CREATE_VCPU checks `inited` under it, so no vCPU appears after INIT sized the vGIC.
        let vcpus = self.vm.vcpus.lock();
        // Highest id + 1, not the count: the vGIC indexes by vCPU id.
        let n = vcpus.iter().rposition(|w| w.as_ref().map_or(false, |w| w.strong_count() > 0)).map_or(0, |i| i + 1);
        let mut guard = self.vm.vgic.lock();
        let g = guard.as_mut().ok_or(ENODEV)?;
        if op == AttrOp::Has { return g.attr_has(a.group, a.attr); }
        if op == AttrOp::Set && a.group == GRP_CTRL && a.attr == CTRL_INIT {
            // QEMU creates every vCPU before INIT: size the redistributor table to them.
            g.set_nr_vcpus(n);
        }
        if op == AttrOp::Set { g.attr_set(a.group, a.attr, &mut val)?; } else { g.attr_get(a.group, a.attr, &mut val)?; }
        if op == AttrOp::Set && g.version == Version::V2 && g.ready {
            if let Some(cpu) = g.cpu_base { map_gicv(&self.vm, cpu)?; }
        }
        let sync = op == AttrOp::Set && g.its_work();
        drop(guard);
        drop(vcpus);
        // GICR_CTLR.EnableLPIs was set: read the pending tables, with none of the spin locks held.
        if sync {
            let _its = self.vm.arch.its_lock.lock_killable().ok_or(EINTR)?;
            let mut cell = VmVgic::new(&self.vm).ok_or(ENODEV)?;
            cell.lpi_pending_sync(&mut VmMem::new(&self.vm, None));
            kick::kick_mask(&self.vm, cell.finish());
        }
        if op == AttrOp::Get && sz != 0 {
            let b = val.to_le_bytes();
            if unsafe { ua::copy_to_user(a.addr as usize, b.as_ptr(), sz) } != 0 { return Err(14); }
        }
        Ok(())
    }
}

/// GICv2: the guest's GICC at `cpu` is the host's GICV frame (Device memory in stage 2), as Linux
/// maps `vgic_v2_cpu_base` at KVM_VGIC_V2_ADDR_TYPE_CPU. Idempotent.
fn map_gicv(vm: &Arc<Vm>, cpu: u64) -> Result<(), i32> {
    use ::kvm::s2::{Attr, Perm};
    let v = kenv::a64::gic_gicv_base() as u64;
    if v == 0 || cpu & 0xfff != 0 { return Err(22); }
    let mut s2 = vm.s2.lock();
    for off in (0..super::super::vm::GICV_SIZE).step_by(4096) {
        match s2.map(cpu + off, v + off, Perm { read: true, write: true, exec: false }, Attr::Device) {
            Ok(()) => {}
            Err(_) => return Err(16),
        }
    }
    Ok(())
}

pub struct Backend;
impl VgicBackend for Backend {
    fn supports(&self, ty: u32) -> bool {
        match ty {
            KVM_DEV_TYPE_ARM_VGIC_V3 => kenv::a64::gic_is_v3(),
            KVM_DEV_TYPE_ARM_VGIC_ITS => kenv::a64::gic_is_v3(),
            KVM_DEV_TYPE_ARM_VGIC_V2 => !kenv::a64::gic_is_v3() && kenv::a64::gich_va() != 0,
            _ => false,
        }
    }

    fn create(&self, vm: &Arc<Vm>, ty: u32) -> Result<Box<dyn DeviceOps>, i32> {
        if ty == KVM_DEV_TYPE_ARM_VGIC_ITS {
            let mut guard = vm.vgic.lock();
            let g = guard.as_mut().ok_or(ENODEV)?;
            if g.version != Version::V3 { return Err(ENODEV); }
            if g.has_its() { return Err(17); }
            g.its = Some(::kvm::vgic::its::Its::new());
            return Ok(Box::new(ItsDev { vm: vm.clone() }));
        }
        let ver = if ty == KVM_DEV_TYPE_ARM_VGIC_V3 { Version::V3 } else { Version::V2 };
        let mut g = vm.vgic.lock();
        if g.is_some() { return Err(17); }
        *g = Some(Vgic::new(ver, 96, KVM_MAX_VCPUS as usize));
        Ok(Box::new(Dev { vm: vm.clone() }))
    }

    fn irq_line(&self, vm: &Arc<Vm>, ty: u32, vcpu: u32, num: u32, level: bool) -> Result<(), i32> {
        let irq = ty << KVM_ARM_IRQ_TYPE_SHIFT | vcpu << KVM_ARM_IRQ_VCPU_SHIFT | (num & KVM_ARM_IRQ_NUM_MASK);
        let kicks = {
            let mut g = vm.vgic.lock();
            g.as_mut().ok_or(6)?.irq_line(irq, level as u32)?
        };
        kick::kick_mask(vm, kicks);
        Ok(())
    }
    fn msi(&self, vm: &Arc<Vm>, devid: u32, eventid: u32) -> Result<(), i32> {
        let kicks = {
            let mut g = vm.vgic.lock();
            g.as_mut().ok_or(6)?.its_msi(devid, eventid)?
        };
        kick::kick_mask(vm, kicks);
        Ok(())
    }
    // irqfd lives in `irqfd.rs` (it needs the caller's fd table), not in this trait.
}
pub(super) static BACKEND: Backend = Backend;
