//! x86 ioctls: /dev/kvm system fd, VM fd and vCPU fd (svm-A.md 2.1).
use super::state::*;
use super::uapi::*;
use super::*;
use ::kvm::x86::abi::*;
use ::kvm::x86::cpuid::{self, Entry};
use ::kvm::x86::{msr, pit};
use ::kvm::abi::ioctl::{KVM_SET_GSI_ROUTING, KVM_SIGNAL_MSI, KVM_ENABLE_CAP, KVM_GET_MP_STATE, KVM_GET_STATS_FD, KVM_SET_MP_STATE, KVM_SET_SIGNAL_MASK, KVM_SET_USER_MEMORY_REGION, KVM_GET_DIRTY_LOG, KVM_CLEAR_DIRTY_LOG};
use ::kvm::abi::cap;

fn host_msrs() -> msr::HostMsrs { msr::HostMsrs::default() }

fn to_k(v: &[Entry]) -> Vec<KvmCpuidEntry2> {
    v.iter().map(|e| KvmCpuidEntry2 { function: e.function, index: e.index, flags: e.flags, eax: e.eax, ebx: e.ebx, ecx: e.ecx, edx: e.edx, padding: [0; 3] }).collect()
}

/// struct kvm_cpuid2 { u32 nent; u32 padding; entries[] }: E2BIG protocol (nent is written back).
fn cpuid_out(arg: usize, list: &[Entry]) -> isize {
    let nent: u32 = match rd::<u32>(arg) { Ok(n) => n, Err(e) => return e };
    let n = list.len() as u32;
    if wr(arg, &n) != 0 { return -EFAULT; }
    if nent < n { return -7; }
    let k = to_k(list);
    if n != 0 && unsafe { ua::copy_to_user(arg + 8, k.as_ptr() as *const u8, k.len() * core::mem::size_of::<KvmCpuidEntry2>()) } != 0 { return -EFAULT; }
    0
}

fn u32_list_out(arg: usize, list: &[u32]) -> isize {
    let n: u32 = match rd::<u32>(arg) { Ok(n) => n, Err(e) => return e };
    let c = list.len() as u32;
    if wr(arg, &c) != 0 { return -EFAULT; }
    if n < c { return -7; }
    if unsafe { ua::copy_to_user(arg + 4, list.as_ptr() as *const u8, list.len() * 4) } != 0 { -EFAULT } else { 0 }
}

/// System-fd ioctls. None = not an x86 system ioctl.
pub fn dev_ioctl(cmd: usize, arg: usize) -> Option<isize> {
    Some(match cmd {
        KVM_GET_SUPPORTED_CPUID => cpuid_out(arg, &cpuid::supported_cpuid(&host_cpuid, &cpuid::Opts { lapic_in_kernel: true })),
        KVM_GET_EMULATED_CPUID => cpuid_out(arg, &cpuid::emulated_cpuid()),
        KVM_GET_MSR_INDEX_LIST => {
            let mut l = msr::msr_index_list(&msr::IndexOpts { lapic_in_kernel: true, virt_ssbd: kenv::x86::caps().map_or(false, |c| c.ssbd) });
            if smm::on() { l.push(MSR_SMBASE); }
            u32_list_out(arg, &l)
        }
        KVM_GET_MSR_FEATURE_INDEX_LIST => u32_list_out(arg, &msr::msr_feature_list()),
        KVM_X86_GET_MCE_CAP_SUPPORTED => wr(arg, &msr::MsrFile::mce_cap_supported()),
        KVM_GET_MSRS => msrs_io(None, arg),
        _ => return None,
    })
}

/// KVM_GET_MSRS / KVM_SET_MSRS: struct kvm_msrs { u32 nmsrs; u32 pad; entries[] }; returns the count processed.
fn msrs_io(v: Option<(&Vm, &mut XState, bool)>, arg: usize) -> isize {
    let n: u32 = match rd::<u32>(arg) { Ok(n) => n, Err(e) => return e };
    if n > 256 { return -EINVAL; }
    let mut ents = alloc::vec![KvmMsrEntry::default(); n as usize];
    if n != 0 && unsafe { ua::copy_from_user(ents.as_mut_ptr() as *mut u8, arg + 8, n as usize * 16) } != 0 { return -EFAULT; }
    let mut done = 0usize;
    match v {
        None => {
            for e in ents.iter_mut() {
                match msr::feature_msr(e.index, &host_msrs()) { Some(x) => e.data = x, None => break }
                done += 1;
            }
        }
        Some((vm, st, set)) => {
            for e in ents.iter_mut() {
                if set { if st.msr_write(vm, e.index, e.data, true).is_err() { break; } }
                else { match st.msr_read(vm, e.index, true) { Ok(x) => e.data = x, Err(()) => break } }
                done += 1;
            }
        }
    }
    if done != 0 && unsafe { ua::copy_to_user(arg + 8, ents.as_ptr() as *const u8, n as usize * 16) } != 0 { return -EFAULT; }
    done as isize
}

/// VM-fd ioctls. None = not an x86 VM ioctl.
pub fn vm_ioctl(vm: &Arc<Vm>, cmd: usize, arg: usize) -> Option<isize> {
    Some(match cmd {
        KVM_SET_TSS_ADDR | KVM_SET_IDENTITY_MAP_ADDR => 0,
        // ENOTTY without `kvm.irqchip=on`.
        KVM_CREATE_IRQCHIP | KVM_GET_IRQCHIP | KVM_SET_IRQCHIP | KVM_CREATE_PIT | KVM_CREATE_PIT2 | KVM_GET_PIT | KVM_GET_PIT2
        | KVM_SET_PIT | KVM_SET_PIT2 | KVM_REINJECT_CONTROL if !apic::offered() => return None,
        KVM_ENABLE_CAP => match rd::<KvmEnableCap>(arg) {
            Ok(c) if c.cap as usize == KVM_CAP_SPLIT_IRQCHIP => if c.flags != 0 { -EINVAL } else { apic::enable_split(vm, c.args[0]) },
            Ok(c) if c.cap as usize == KVM_CAP_X2APIC_API => {
                if c.flags != 0 || c.args[0] & !(apic::X2APIC_API_VALID as u64) != 0 { -EINVAL }
                else { vm.arch.apic.x2api.store(c.args[0] as u32, Ordering::Relaxed); 0 }
            }
            // The entries of a dirty ring are made for one address space.
            Ok(c) if vm.arch.smm.is_some() && matches!(c.cap, cap::KVM_CAP_DIRTY_LOG_RING | cap::KVM_CAP_DIRTY_LOG_RING_ACQ_REL) => -EINVAL,
            Ok(_) => return None,
            Err(e) => e,
        },
        // Bits 31:16 of a slot are its address space: 1 is that of SMM.
        KVM_SET_USER_MEMORY_REGION | KVM_GET_DIRTY_LOG | KVM_CLEAR_DIRTY_LOG => {
            let slot = match rd::<u32>(arg) { Ok(s) => s, Err(e) => return Some(e) };
            let Some(s) = vm.arch.smm.as_ref().filter(|_| slot >> 16 == 1) else { return None };
            s.manual_protect.store(vm.manual_protect.load(Ordering::Acquire), Ordering::Release);
            match cmd {
                KVM_SET_USER_MEMORY_REGION => match rd::<KvmUserspaceMemoryRegion>(arg) { Ok(mut r) => { r.slot &= 0xffff; s.set_memory_region(&r) } Err(e) => e },
                KVM_GET_DIRTY_LOG => match rd::<KvmDirtyLog>(arg) { Ok(mut l) => { l.slot &= 0xffff; s.get_dirty_log(&l) } Err(e) => e },
                _ => match rd::<KvmClearDirtyLog>(arg) { Ok(mut l) => { l.slot &= 0xffff; s.clear_dirty_log(&l) } Err(e) => e },
            }
        }
        KVM_CREATE_IRQCHIP => apic::create_irqchip(vm),
        KVM_GET_IRQCHIP => apic::get_irqchip(vm, arg),
        KVM_SET_IRQCHIP => apic::set_irqchip(vm, arg),
        KVM_CREATE_PIT => apic::create_pit(vm, false),
        // struct kvm_pit_config { u32 flags; u32 pad[15] }, flag 1 = KVM_PIT_SPEAKER_DUMMY.
        KVM_CREATE_PIT2 => match rd::<[u32; 16]>(arg) { Ok(c) => apic::create_pit(vm, c[0] & 1 != 0), Err(e) => e },
        KVM_GET_PIT | KVM_GET_PIT2 => match apic::pit_state(vm) {
            Some(b) if cmd == KVM_GET_PIT2 => wr(arg, &b),
            Some(b) => { let mut old = [0u8; pit::STATE_SIZE]; old.copy_from_slice(&b[..pit::STATE_SIZE]); wr(arg, &old) }
            None => -6,
        },
        KVM_SET_PIT => match rd::<[u8; pit::STATE_SIZE]>(arg) { Ok(b) => apic::set_pit_state(vm, &b, None), Err(e) => e },
        KVM_SET_PIT2 => match rd::<[u8; pit::STATE2_SIZE]>(arg) {
            Ok(b) => {
                let mut ch = [0u8; pit::STATE_SIZE];
                ch.copy_from_slice(&b[..pit::STATE_SIZE]);
                apic::set_pit_state(vm, &ch, Some(u32::from_le_bytes([b[72], b[73], b[74], b[75]])))
            }
            Err(e) => e,
        },
        KVM_REINJECT_CONTROL => match rd::<[u8; 32]>(arg) { Ok(c) => apic::set_reinject(vm, c[0] != 0), Err(e) => e },
        KVM_SET_GSI_ROUTING => apic::set_routing(vm, arg),
        KVM_SIGNAL_MSI => match rd::<KvmMsi>(arg) {
            Ok(m) if m.flags & !KVM_MSI_VALID_DEVID != 0 => -EINVAL,
            Ok(_) if !apic::on(vm) => -6,
            Ok(m) => apic::signal_msi(vm, m.address_lo as u64 | (m.address_hi as u64) << 32, m.data),
            Err(e) => e,
        },
        KVM_IRQ_LINE | KVM_IRQ_LINE_STATUS => match rd::<KvmIrqLevel>(arg) {
            Ok(_) if !apic::on(vm) => -6,
            Ok(l) => {
                let status = apic::route_gsi(vm, l.irq, l.level != 0, apic::SRC_USER);
                if cmd == KVM_IRQ_LINE_STATUS { wr(arg, &KvmIrqLevel { irq: status as u32, level: l.level }) } else { 0 }
            }
            Err(e) => e,
        },
        KVM_GET_CLOCK => wr(arg, &time::get_clock(vm)),
        KVM_SET_CLOCK => match rd::<KvmClockData>(arg) { Ok(c) => time::set_clock(vm, &c), Err(e) => e },
        _ => return None,
    })
}

fn st_of<'a>(g: &'a mut RunState, vm: &Vm, id: u32) -> Result<&'a mut XState, isize> {
    if g.st.is_none() { g.st = Some(XState::new(vm, id)?); }
    Ok(g.st.as_mut().unwrap())
}

fn fpu_get(st: &XState) -> KvmFpu {
    let b = unsafe { core::slice::from_raw_parts(st.fp_guest.va(), 512) };
    let mut f = KvmFpu { fpr: [[0; 16]; 8], fcw: 0, fsw: 0, ftwx: 0, pad1: 0, last_opcode: 0, last_ip: 0, last_dp: 0, xmm: [[0; 16]; 16], mxcsr: 0, pad2: 0 };
    f.fcw = u16::from_le_bytes([b[0], b[1]]);
    f.fsw = u16::from_le_bytes([b[2], b[3]]);
    f.ftwx = b[4];
    f.last_opcode = u16::from_le_bytes([b[6], b[7]]);
    f.last_ip = u64::from_le_bytes(b[8..16].try_into().unwrap());
    f.last_dp = u64::from_le_bytes(b[16..24].try_into().unwrap());
    f.mxcsr = u32::from_le_bytes(b[24..28].try_into().unwrap());
    for i in 0..8 { f.fpr[i].copy_from_slice(&b[32 + i * 16..48 + i * 16]); }
    for i in 0..16 { f.xmm[i].copy_from_slice(&b[160 + i * 16..176 + i * 16]); }
    f
}
fn fpu_set(st: &XState, f: &KvmFpu) {
    let b = unsafe { core::slice::from_raw_parts_mut(st.fp_guest.va(), 512) };
    b[0..2].copy_from_slice(&f.fcw.to_le_bytes());
    b[2..4].copy_from_slice(&f.fsw.to_le_bytes());
    b[4] = f.ftwx;
    b[6..8].copy_from_slice(&f.last_opcode.to_le_bytes());
    b[8..16].copy_from_slice(&f.last_ip.to_le_bytes());
    b[16..24].copy_from_slice(&f.last_dp.to_le_bytes());
    b[24..28].copy_from_slice(&(f.mxcsr & ::kvm::x86::xsave::mxcsr_mask_or_default(mxcsr_mask())).to_le_bytes());
    for i in 0..8 { b[32 + i * 16..48 + i * 16].copy_from_slice(&f.fpr[i]); }
    for i in 0..16 { b[160 + i * 16..176 + i * 16].copy_from_slice(&f.xmm[i]); }
    // x87 and SSE state is now live in the area.
    let bv = unsafe { &mut *(st.fp_guest.va().add(512) as *mut u64) };
    *bv |= 3;
}

/// vCPU-fd ioctls. None = not an x86 vCPU ioctl (the common code handles it).
pub fn vcpu_ioctl(v: &Arc<Vcpu>, cmd: usize, arg: usize) -> Option<isize> {
    let mut g = match v.run.lock(|| (kick_fn())(v)) { Ok(g) => g, Err(e) => return Some(e) };
    if cmd == ::kvm::abi::ioctl::KVM_LEANDROS_VCPU_EXITS { return Some(wr(arg, &g.total_exits)); }
    let st = match st_of(&mut g, &v.vm, v.id) { Ok(s) => s, Err(e) => return Some(e) };
    Some(match cmd {
        KVM_GET_REGS => wr(arg, &st.get_regs()),
        KVM_SET_REGS => match rd::<KvmRegs>(arg) { Ok(r) => { st.set_regs(&r); 0 } Err(e) => e },
        KVM_GET_SREGS => {
            let mut s = st.get_sregs();
            if let Some(b) = apic::with(&v.vm, v.id as usize, |l| l.base()) { s.apic_base = b; }
            wr(arg, &s)
        }
        KVM_SET_SREGS => match rd::<KvmSregs>(arg) {
            Ok(s) => {
                st.set_sregs(&s);
                apic::with(&v.vm, v.id as usize, |l| { l.set_base_host(s.apic_base); if l.cr8() != s.cr8 as u8 & 0xf { l.set_cr8(s.cr8 as u8); } });
                0
            }
            Err(e) => e,
        },
        KVM_GET_LAPIC => match apic::get_lapic(&v.vm, v.id as usize, st.now()) { Some(b) => wr(arg, &b), None => -6 },
        KVM_SET_LAPIC => {
            let mut b = [0u8; ::kvm::x86::lapic::STATE_SIZE];
            if !apic::on(&v.vm) { return Some(-6); }
            if unsafe { ua::copy_from_user(b.as_mut_ptr(), arg, b.len()) } != 0 { return Some(-EFAULT); }
            apic::set_lapic(&v.vm, v.id as usize, st.now(), &mut b);
            0
        }
        KVM_GET_FPU => wr(arg, &fpu_get(st)),
        KVM_SET_FPU => match rd::<KvmFpu>(arg) { Ok(f) => { fpu_set(st, &f); 0 } Err(e) => e },
        KVM_GET_XSAVE => {
            let n = 4096;
            if unsafe { ua::copy_to_user(arg, st.fp_guest.va(), n) } != 0 { -EFAULT } else { 0 }
        }
        KVM_SET_XSAVE => {
            let mut buf = [0u8; 4096];
            if unsafe { ua::copy_from_user(buf.as_mut_ptr(), arg, 4096) } != 0 { return Some(-EFAULT); }
            let bv = u64::from_le_bytes(buf[512..520].try_into().unwrap());
            let mxcsr = u32::from_le_bytes(buf[24..28].try_into().unwrap());
            if !::kvm::x86::xsave::loadable(mxcsr, bv, mxcsr_mask(), fp_mask()) { return Some(-EINVAL); }
            buf[520..576].fill(0); // XCOMP_BV and the reserved header: standard format only
            unsafe { core::ptr::copy_nonoverlapping(buf.as_ptr(), st.fp_guest.va(), 4096); }
            0
        }
        KVM_GET_XCRS => {
            let mut x = KvmXcrs { nr_xcrs: 1, flags: 0, xcrs: [KvmXcr::default(); 16], padding: [0; 16] };
            x.xcrs[0] = KvmXcr { xcr: 0, reserved: 0, value: st.xcr0 };
            wr(arg, &x)
        }
        KVM_SET_XCRS => match rd::<KvmXcrs>(arg) {
            Ok(x) => {
                for e in x.xcrs.iter().take(x.nr_xcrs.min(16) as usize) {
                    if e.xcr != 0 || !cpuid::xcr0_valid(e.value, host_xcr0()) { return Some(-EINVAL); }
                    st.xcr0 = e.value;
                    if st.hw.0.xcr0 != 0 { st.hw.0.xcr0 = e.value; }
                }
                0
            }
            Err(e) => e,
        },
        KVM_GET_MSRS => msrs_io(Some((&v.vm, st, false)), arg),
        KVM_SET_MSRS => msrs_io(Some((&v.vm, st, true)), arg),
        KVM_SET_CPUID2 => {
            let n: u32 = match rd::<u32>(arg) { Ok(n) => n, Err(e) => return Some(e) };
            if n > 256 { return Some(-EINVAL); }
            let mut k = alloc::vec![KvmCpuidEntry2::default(); n as usize];
            if n != 0 && unsafe { ua::copy_from_user(k.as_mut_ptr() as *mut u8, arg + 8, n as usize * core::mem::size_of::<KvmCpuidEntry2>()) } != 0 { return Some(-EFAULT); }
            let t: Vec<Entry> = k.iter().map(|e| Entry { function: e.function, index: e.index, flags: e.flags, eax: e.eax, ebx: e.ebx, ecx: e.ecx, edx: e.edx }).collect();
            st.mf = msr::MsrFeatures::from_cpuid(&t);
            // Without SPEC_CTRL in the host the value is only stored, any combination is harmless.
            if kenv::x86::caps().map_or(false, |c| c.spec_ctrl) {
                let ebx = if host_cpuid(0x8000_0000, 0)[0] >= 0x8000_0008 { host_cpuid(0x8000_0008, 0)[1] } else { 0 };
                st.mf.limit_to_host(ebx);
            }
            st.cpuid = t;
            0
        }
        KVM_GET_CPUID2 => cpuid_out(arg, &st.cpuid),
        KVM_GET_DEBUGREGS => {
            let s = &st.vmcb().save;
            wr(arg, &KvmDebugregs { db: st.hw.0.dr, dr6: s.dr6, dr7: s.dr7, flags: 0, reserved: [0; 9] })
        }
        KVM_SET_DEBUGREGS => match rd::<KvmDebugregs>(arg) {
            Ok(d) => {
                if d.flags != 0 || d.dr6 >> 32 != 0 || d.dr7 >> 32 != 0 { return Some(-EINVAL); }
                st.hw.0.dr = d.db; let s = &mut st.vmcb().save; s.dr6 = d.dr6; s.dr7 = d.dr7; 0 }
            Err(e) => e,
        },
        KVM_GET_VCPU_EVENTS => {
            // NMIs the in-kernel LAPIC holds are part of the state userspace saves.
            let queued = apic::with(&v.vm, v.id as usize, |l| { let mut k = 0; while l.take_nmi() { k += 1; } k }).unwrap_or(0);
            st.nmi_pending = (st.nmi_pending + queued).min(2);
            let mut e = st.ev;
            let c = &st.vmcb().control;
            e.interrupt.shadow = (c.int_state & 1) as u8;
            e.nmi.pending = (st.nmi_pending != 0) as u8;
            e.nmi.masked = st.nmi_masked as u8;
            e.flags = KVM_VCPUEVENT_VALID_NMI_PENDING | KVM_VCPUEVENT_VALID_SHADOW;
            if smm::on() {
                let (smi, init) = apic::with(&v.vm, v.id as usize, |l| (l.take_smi(), l.init_latched())).unwrap_or((false, false));
                st.smi_pending |= smi;
                e.flags |= KVM_VCPUEVENT_VALID_SMM;
                e.smi = KvmSmiEv { smm: st.smm as u8, pending: st.smi_pending as u8, smm_inside_nmi: st.smm_in_nmi as u8, latched_init: (st.smm && init) as u8 };
            }
            wr(arg, &e)
        }
        KVM_SET_VCPU_EVENTS => match rd::<KvmVcpuEvents>(arg) {
            Ok(e) => {
                let known = KVM_VCPUEVENT_VALID_NMI_PENDING | KVM_VCPUEVENT_VALID_SIPI_VECTOR | KVM_VCPUEVENT_VALID_SHADOW
                    | if smm::on() { KVM_VCPUEVENT_VALID_SMM } else { 0 };
                if e.flags & !known != 0 { return Some(-EINVAL); }
                // Vectors above 31 and the NMI are no exceptions: VMRUN refuses them.
                if e.exception.injected != 0 && (e.exception.nr > 31 || e.exception.nr == 2) { return Some(-EINVAL); }
                st.ev.exception = e.exception;
                st.ev.interrupt = e.interrupt;
                st.ev.nmi.injected = e.nmi.injected;
                if e.flags & KVM_VCPUEVENT_VALID_NMI_PENDING != 0 {
                    st.nmi_pending = (e.nmi.pending != 0) as u32;
                    apic::with(&v.vm, v.id as usize, |l| while l.take_nmi() {});
                }
                st.nmi_masked = e.nmi.masked != 0;
                if e.flags & KVM_VCPUEVENT_VALID_SHADOW != 0 {
                    let c = &mut st.vmcb().control;
                    c.int_state = (c.int_state & !1) | (e.interrupt.shadow & 1) as u32;
                }
                if e.flags & KVM_VCPUEVENT_VALID_SMM != 0 {
                    if st.smm != (e.smi.smm != 0) { smm::switch(&v.vm, st, e.smi.smm != 0); }
                    st.smi_pending = e.smi.pending != 0;
                    st.smm_in_nmi = st.smm && e.smi.smm_inside_nmi != 0;
                    if st.smm { apic::with(&v.vm, v.id as usize, |l| { l.take_smi(); l.set_init_latched(e.smi.latched_init != 0) }); }
                }
                0
            }
            Err(e) => e,
        },
        KVM_GET_MP_STATE => wr(arg, &KvmMpState { mp_state: st.mp_state }),
        KVM_SET_MP_STATE => match rd::<KvmMpState>(arg) {
            Ok(s) if s.mp_state <= 4 => {
                use ::kvm::x86::lapic::MpState;
                st.mp_state = s.mp_state;
                st.halted = s.mp_state == KVM_MP_STATE_HALTED;
                apic::with(&v.vm, v.id as usize, |l| l.set_mp_state(match s.mp_state {
                    KVM_MP_STATE_UNINITIALIZED => MpState::Uninitialized, KVM_MP_STATE_INIT_RECEIVED => MpState::InitReceived,
                    KVM_MP_STATE_HALTED => MpState::Halted, _ => MpState::Runnable }));
                0
            }
            Ok(_) => -EINVAL,
            Err(e) => e,
        },
        KVM_INTERRUPT => match rd::<u32>(arg) {
            // The in-kernel PIC is the only source of external interrupts.
            Ok(_) if apic::full(&v.vm) => -6,
            Ok(irq) if irq < 256 => { if st.irq_pending.is_some() { -11 } else { st.irq_pending = Some(irq as u8); 0 } }
            Ok(_) => -EINVAL,
            Err(e) => e,
        },
        // QEMU's kvmvapic hands the guest-patching TPR page over; TPR is synced through CR8/V_TPR, the page is not used.
        KVM_SET_VAPIC_ADDR => if apic::on(&v.vm) { 0 } else { -EINVAL },
        KVM_NMI => { st.nmi_pending = (st.nmi_pending + 1).min(2); 0 }
        KVM_SMI => { if smm::on() { st.smi_pending = true; 0 } else { -ENOTTY } }
        KVM_X86_SETUP_MCE => match rd::<u64>(arg) {
            Ok(c) => if st.msrs.setup_mce(c).is_ok() { st.mce_cap = c; 0 } else { -EINVAL },
            Err(e) => e,
        },
        KVM_X86_SET_MCE => -EINVAL,
        KVM_GET_TSC_KHZ => {
            let k = if st.tsc_khz != 0 { st.tsc_khz } else { host_tsc_khz() };
            k as isize
        }
        KVM_SET_TSC_KHZ => {
            let want = arg as u32;
            time::set_khz(&v.vm, st, want)
        }
        KVM_KVMCLOCK_CTRL => time::kvmclock_ctrl(st),
        KVM_SET_SIGNAL_MASK => 0,
        KVM_GET_STATS_FD => -ENOTTY,
        KVM_ENABLE_CAP => -EINVAL,
        _ => return None,
    })
}

/// Host TSC frequency in kHz: CPUID 0x15 where present, else a 2 ms calibration against the monotonic clock.
pub fn host_tsc_khz() -> u32 {
    static CACHE: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
    let c = CACHE.load(Ordering::Relaxed);
    if c != 0 { return c; }
    let t0 = rdtsc(); let n0 = kenv::monotonic_raw_ns();
    while kenv::monotonic_raw_ns() - n0 < 5_000_000 { core::hint::spin_loop(); }
    let (t1, n1) = (rdtsc(), kenv::monotonic_raw_ns());
    let khz = ((t1 - t0) as u128 * 1_000_000 / (n1 - n0) as u128) as u32;
    // Round to the nearest 10 kHz: a kHz-exact value from a noisy calibration would only be a coin flip.
    let khz = (khz + 5) / 10 * 10;
    CACHE.store(khz, Ordering::Relaxed);
    khz
}
