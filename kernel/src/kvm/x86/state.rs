//! x86 vCPU state: the VMCB, the guest registers outside it, CPUID/MSR tables, FP areas, event state.
//! Everything the KVM_RUN loop (`run.rs`) and the vCPU ioctls (`ioctl.rs`) share lives here.
use super::*;
use ::kvm::x86::abi::*;
use ::kvm::x86::cpuid::{self, Entry};
use ::kvm::x86::msr::{self, HostMsrs, MsrFeatures, MsrFile};
use ::kvm::x86::vmcb::{self, int_ctl, w3, w4, Vmcb, VmcbSeg};
use super::super::kenv::x86::svm;

pub const EINTR: isize = 4;
pub const ENOMEM: isize = 12;
pub const EFAULT: isize = 14;
pub const EINVAL: isize = 22;
pub const ENOTTY: isize = 25;

/// One in-flight userspace exit that the next KVM_RUN completes.
#[derive(Clone, Copy)]
pub enum Pending {
    None,
    /// IN: the data page holds the value; merge `size` bytes into RAX.
    PioIn { size: u8 },
    /// MMIO / string-PIO access served by userspace: feed (reads) or just continue (writes) the emulator.
    Emul { emul: ::kvm::x86::emul::Emul, read: bool, pio: bool, size: u8 },
    /// HLT exit: nothing to complete (RIP already advanced).
    Done,
}

/// Page-backed buffer (physical frame, HHDM-addressed).
pub struct Page { pub pa: usize }
impl Page {
    pub fn new(order: usize, fill: u8) -> Option<Page> {
        let pa = kenv::buddy_alloc(order)?;
        unsafe { core::ptr::write_bytes(kenv::phys_to_virt(pa) as *mut u8, fill, 4096usize << order); }
        Some(Page { pa })
    }
    pub fn va(&self) -> *mut u8 { kenv::phys_to_virt(self.pa) as *mut u8 }
}

pub struct Hw(pub svm::HwVcpu);
unsafe impl Send for Hw {}

pub struct XState {
    pub vmcb: Page,
    pub iopm: Page,
    pub msrpm: Page,
    pub fp_guest: Page,
    pub fp_host: Page,
    pub hw: Hw,
    pub cpuid: Vec<Entry>,
    pub msrs: MsrFile,
    pub mf: MsrFeatures,
    /// Guest-visible EFER (the VMCB copy additionally has SVME).
    pub efer: u64,
    pub apic_base: u64,
    pub xcr0: u64,
    /// The debug register intercepts are off for the next entry (the guest accessed one): DR0-3 are read back after it.
    pub dr_open: bool,
    pub tsc_khz: u32,
    /// IA32_TSC_ADJUST (the TSC offset itself lives in the VMCB).
    pub tsc_adjust: u64,
    /// kvmclock: MSR_KVM_SYSTEM_TIME value as written (bit 0 = enabled), the version counter of the page, the host TSC
    /// of the last publish, the VM clock generation it matches, and whether the record must be rewritten on next entry.
    pub pv_time: u64,
    pub pv_ver: u32,
    pub pv_stamp: u64,
    pub pv_gen: u32,
    /// Host CPU the record was made on: without a common TSC it is worth nothing on another one.
    pub pv_cpu: usize,
    pub pv_dirty: bool,
    /// KVM_KVMCLOCK_CTRL: report PVCLOCK_GUEST_STOPPED in the next record.
    pub guest_stopped: bool,
    /// MSR_KVM_WALL_CLOCK value (guest physical address of the wall-clock record) and a pending (re)write of it.
    pub wall_gpa: u64,
    pub wall_dirty: bool,
    /// Event state: injected parts come from EXITINTINFO / SET_VCPU_EVENTS, applied on the next entry.
    pub ev: KvmVcpuEvents,
    pub nmi_pending: u32,
    pub nmi_masked: bool,
    pub irq_pending: Option<u8>,
    pub pending: Pending,
    pub mce_cap: u64,
    /// Log lines this vCPU has caused, a budget for each kind.
    pub unknown_msr_logged: u32,
    pub invalid_logged: u32,
    pub emul_logged: u32,
    pub mp_state: u32,
    pub fault_once: bool,
    /// The CPU saves the next RIP on instruction intercepts (NRIPS).
    pub nrips: bool,
    /// vCPU index (LAPIC lookup).
    pub id: u32,
    /// HLT executed with an in-kernel LAPIC: the run loop blocks until an event.
    pub halted: bool,
    /// A level-triggered vector was EOI'd and userspace's IOAPIC has to see it (KVM_EXIT_IOAPIC_EOI).
    pub eoi_exit: Option<u8>,
    /// System management mode (`smm.rs`): in it, an SMI waits, where the handler and the save area are, and whether NMIs were
    /// masked before.
    pub smm: bool,
    pub smi_pending: bool,
    pub smbase: u32,
    pub smm_in_nmi: bool,
}

pub const FP_MASK_ALL: u64 = 7;
/// Pause-loop exiting: PAUSEs the guest may execute before the VMEXIT (host yields to the sibling vCPUs).
pub const PAUSE_FILTER_COUNT: u16 = 3000;

pub fn host_cpuid(f: u32, i: u32) -> [u32; 4] {
    let r = core::arch::x86_64::__cpuid_count(f, i);
    [r.eax, r.ebx, r.ecx, r.edx]
}

pub fn xgetbv0() -> u64 {
    let (lo, hi): (u32, u32);
    unsafe { core::arch::asm!("xgetbv", in("ecx") 0u32, out("eax") lo, out("edx") hi, options(nomem, nostack, preserves_flags)); }
    ((hi as u64) << 32) | lo as u64
}
pub fn host_osxsave() -> bool {
    let cr4: u64;
    unsafe { core::arch::asm!("mov {}, cr4", out(reg) cr4, options(nomem, nostack, preserves_flags)); }
    cr4 & (1 << 18) != 0
}
/// The XCR0 bits a guest may enable: what the host itself runs with (without XSAVE: x87 and SSE, stored only).
pub fn host_xcr0() -> u64 { if host_osxsave() { xgetbv0() } else { 3 } }
/// Mask of the XSAVE components the FP swap covers (x87, SSE, YMM_Hi128 where the host enabled AVX); 0 = FXSAVE only.
pub fn fp_mask() -> u64 { if host_osxsave() { xgetbv0() & FP_MASK_ALL } else { 0 } }

pub unsafe fn fp_save(buf: *mut u8) {
    let m = fp_mask();
    if m != 0 { core::arch::asm!("xsave64 [{}]", in(reg) buf, in("eax") m as u32, in("edx") 0u32, options(nostack)); }
    else { core::arch::asm!("fxsave64 [{}]", in(reg) buf, options(nostack)); }
}
pub unsafe fn fp_load(buf: *const u8) {
    let m = fp_mask();
    if m != 0 { core::arch::asm!("xrstor64 [{}]", in(reg) buf, in("eax") m as u32, in("edx") 0u32, options(nostack)); }
    else { core::arch::asm!("fxrstor64 [{}]", in(reg) buf, options(nostack)); }
}

/// The CPU's MXCSR_MASK (0 on CPUs from before DAZ).
pub fn mxcsr_mask() -> u32 {
    // 512 bytes at a multiple of 16, found at run time: the kernel stack does not promise the alignment of a local variable.
    let mut b = [0u32; 128 + 3];
    let at = ((b.as_ptr() as usize).wrapping_neg() & 15) / 4;
    unsafe { core::arch::asm!("fxsave64 [{}]", in(reg) b.as_mut_ptr().add(at), options(nostack)); }
    b[at + 7]
}

pub fn rdtsc() -> u64 { unsafe { core::arch::x86_64::_rdtsc() } }

impl XState {
    pub fn new(vm: &Vm, id: u32) -> Result<Box<XState>, isize> {
        let vmcb = Page::new(0, 0).ok_or(-ENOMEM)?;
        let iopm = Page::new(2, 0xff).ok_or(-ENOMEM)?;
        let msrpm = Page::new(1, 0xff).ok_or(-ENOMEM)?;
        let fp_guest = Page::new(0, 0).ok_or(-ENOMEM)?;
        let fp_host = Page::new(0, 0).ok_or(-ENOMEM)?;
        let hw = svm::HwVcpu::new(vmcb.va(), vmcb.pa as u64, ((vm.id as u64) << 8) | 1);
        let mut st = Box::new(XState {
            vmcb, iopm, msrpm, fp_guest, fp_host, hw: Hw(hw), cpuid: Vec::new(), msrs: MsrFile::new(&HostMsrs::default()),
            mf: MsrFeatures::default(), efer: 0, apic_base: 0xfee0_0900 | if id == 0 { 0 } else { 0 }, xcr0: 1, dr_open: false,
            tsc_khz: 0, tsc_adjust: 0, pv_time: 0, pv_ver: 0, pv_stamp: 0, pv_gen: 0, pv_cpu: 0, pv_dirty: false, guest_stopped: false, wall_gpa: 0, wall_dirty: false, ev: KvmVcpuEvents::default(), nmi_pending: 0, nmi_masked: false, irq_pending: None,
            pending: Pending::None, mce_cap: msr::MCG_CTL_P | msr::DEFAULT_MCE_BANKS, unknown_msr_logged: 0, invalid_logged: 0, emul_logged: 0,
            mp_state: KVM_MP_STATE_RUNNABLE, fault_once: false, nrips: true, id, halted: false, eoi_exit: None,
            smm: false, smi_pending: false, smbase: ::kvm::x86::smm::SMBASE_RESET, smm_in_nmi: false,
        });
        if let Some(c) = kenv::x86::caps() {
            st.nrips = c.nrips;
            st.hw.0.switch_tsc_aux = c.rdtscp;
            st.hw.0.xcr0 = if c.xsave && host_osxsave() { 1 } else { 0 };
        }
        // Init-state FP area: FCW 0x37f, MXCSR 0x1f80, nothing in XSTATE_BV.
        unsafe {
            let p = st.fp_guest.va();
            (p as *mut u16).write(0x37f);
            (p.add(24) as *mut u32).write(0x1f80);
        }
        st.reset_vmcb(vm.s2.lock().root_pa());
        // What a vCPU that had this number left there.
        vm.arch.in_smm[id as usize].store(false, Ordering::Relaxed);
        time::init_vcpu(vm, &mut st);
        if let Some(b) = apic::with(vm, id as usize, |l| l.base()) {
            st.apic_base = b;
            // Linux: with an in-kernel LAPIC only the BSP starts runnable, the APs wait for INIT/SIPI.
            if id != 0 { st.mp_state = KVM_MP_STATE_UNINITIALIZED; }
        }
        Ok(st)
    }

    /// MSRPM bits of IA32_SPEC_CTRL (MSR 0x48): 2 bits per MSR, read then write, from byte 0.
    fn spec_passthrough(&mut self, on: bool) {
        const BYTE: usize = 0x48 * 2 / 8;
        let p = (self.msrpm.va() as *mut u8).wrapping_add(BYTE);
        // SAFETY: the MSRPM is an 8 KiB page of ours; this byte holds MSRs 0x48..0x4b.
        unsafe { let b = p.read_volatile(); p.write_volatile(if on { b & !0b11 } else { b | 0b11 }); }
        self.hw.0.spec_pass = on;
    }

    pub fn vmcb(&self) -> &mut Vmcb { unsafe { &mut *(self.vmcb.va() as *mut Vmcb) } }

    /// Power-on state and intercept setup (VMCB init/reset). `npt_root` = nested CR3.
    pub fn reset_vmcb(&mut self, npt_root: u64) {
        let (iopm, msrpm) = (self.iopm.pa as u64, self.msrpm.pa as u64);
        let v = self.vmcb();
        let tsc_offset = v.control.tsc_offset;
        unsafe { core::ptr::write_bytes(v as *mut Vmcb as *mut u8, 0, core::mem::size_of::<Vmcb>()); }
        let c = &mut v.control;
        c.tsc_offset = tsc_offset;
        c.intercepts[vmcb::W_EXC] = (1 << 1) | (1 << 17) | (1 << 18); // #DB #AC #MC
        c.intercepts[vmcb::W3] = w3::INTR | w3::NMI | w3::CPUID | w3::HLT | w3::IOIO_PROT | w3::MSR_PROT | w3::SHUTDOWN
            | w3::INVD | w3::PAUSE | w3::RDPMC | w3::INVLPGA;
        if smm::on() { c.intercepts[vmcb::W3] |= w3::RSM; }
        c.intercepts[vmcb::W_DR] = !0;
        c.intercepts[vmcb::W4] = w4::VMRUN | w4::VMMCALL | w4::VMLOAD | w4::VMSAVE | w4::STGI | w4::CLGI | w4::SKINIT
            | w4::XSETBV | w4::WBINVD | w4::MONITOR | w4::MWAIT | w4::MWAIT_COND | w4::RDPRU;
        // A guest must never MONITOR/MWAIT on host hardware (cpuidle L6a): both intercepts stay on.
        assert!(c.intercepts[vmcb::W4] & (w4::MONITOR | w4::MWAIT) == (w4::MONITOR | w4::MWAIT));
        if kenv::x86::caps().map_or(false, |k| k.pause_filter) { c.pause_filter_count = PAUSE_FILTER_COUNT; }
        c.iopm_base_pa = iopm;
        c.msrpm_base_pa = msrpm;
        c.int_ctl = int_ctl::V_INTR_MASKING;
        c.nested_ctl = vmcb::NESTED_CTL_NP_ENABLE;
        c.nested_cr3 = npt_root;
        let s = &mut v.save;
        let seg = |attr: u16| VmcbSeg { selector: 0, attrib: attr, limit: 0xffff, base: 0 };
        s.es = seg(0x93); s.ss = seg(0x93); s.ds = seg(0x93); s.fs = seg(0x93); s.gs = seg(0x93);
        s.cs = VmcbSeg { selector: 0xf000, attrib: 0x9b, limit: 0xffff, base: 0xffff_0000 };
        s.gdtr = VmcbSeg { selector: 0, attrib: 0, limit: 0xffff, base: 0 };
        s.idtr = s.gdtr;
        s.ldtr = seg(0x82);
        s.tr = seg(0x8b);
        s.efer = vmcb::EFER_SVME;
        s.cr0 = 0x6000_0010;
        s.rflags = 2;
        s.rip = 0xfff0;
        s.dr6 = 0xffff_0ff0;
        s.dr7 = 0x400;
        s.g_pat = msr::PAT_RESET;
        self.efer = 0;
        self.xcr0 = 1;
        self.hw.0.gpr = [0; 14];
        self.hw.0.spec_ctrl = 0;
        self.hw.0.virt_ssbd = false;
        self.spec_passthrough(false);
        self.hw.0.tsc_aux = 0;
        self.hw.0.dr = [0; 4];
        self.dr_open = false;
        self.hw.0.flush = true;
        self.ev = KvmVcpuEvents::default();
        self.nmi_pending = 0;
        self.nmi_masked = false;
        self.smi_pending = false;
        self.smm_in_nmi = false;
        self.irq_pending = None;
        self.pending = Pending::None;
    }

    // ---- the guest's TSC -----------------------------------------------------------------------
    /// Host TSC `host` in ticks of the guest, before the offset.
    pub fn scaled_tsc(&self, host: u64) -> u64 { match self.hw.0.tsc_ratio { 0 => host, r => ::kvm::x86::pvclock::scale_tsc(host, r) } }
    /// What the guest reads at host TSC `host`.
    pub fn guest_tsc(&self, host: u64) -> u64 { self.scaled_tsc(host).wrapping_add(self.vmcb().control.tsc_offset) }
    /// The rate the guest's TSC really runs at.
    pub fn rate_khz(&self) -> u32 { if self.hw.0.tsc_ratio != 0 { self.tsc_khz } else { ioctl::host_tsc_khz() } }
    pub fn now(&self) -> ::kvm::x86::lapic::Now { ::kvm::x86::lapic::Now { ns: kenv::monotonic_ns(), tsc: self.guest_tsc(rdtsc()) } }

    // ---- registers --------------------------------------------------------------------------
    pub fn gpr(&self, i: usize) -> u64 {
        let v = self.vmcb();
        match i {
            0 => v.save.rax, 4 => v.save.rsp,
            1 => self.hw.0.gpr[1], 2 => self.hw.0.gpr[2], 3 => self.hw.0.gpr[0], 5 => self.hw.0.gpr[5],
            6 => self.hw.0.gpr[3], 7 => self.hw.0.gpr[4],
            n => self.hw.0.gpr[n - 2],
        }
    }
    pub fn set_gpr(&mut self, i: usize, val: u64) {
        match i {
            0 => self.vmcb().save.rax = val, 4 => self.vmcb().save.rsp = val,
            1 => self.hw.0.gpr[1] = val, 2 => self.hw.0.gpr[2] = val, 3 => self.hw.0.gpr[0] = val, 5 => self.hw.0.gpr[5] = val,
            6 => self.hw.0.gpr[3] = val, 7 => self.hw.0.gpr[4] = val,
            n => self.hw.0.gpr[n - 2] = val,
        }
    }

    pub fn get_regs(&self) -> KvmRegs {
        let s = &self.vmcb().save;
        let g = |i| self.gpr(i);
        KvmRegs { rax: g(0), rbx: g(3), rcx: g(1), rdx: g(2), rsi: g(6), rdi: g(7), rsp: s.rsp, rbp: g(5),
                  r8: g(8), r9: g(9), r10: g(10), r11: g(11), r12: g(12), r13: g(13), r14: g(14), r15: g(15),
                  rip: s.rip, rflags: s.rflags }
    }
    pub fn set_regs(&mut self, r: &KvmRegs) {
        let a = [r.rax, r.rcx, r.rdx, r.rbx, r.rsp, r.rbp, r.rsi, r.rdi, r.r8, r.r9, r.r10, r.r11, r.r12, r.r13, r.r14, r.r15];
        for (i, v) in a.iter().enumerate() { self.set_gpr(i, *v); }
        let s = &mut self.vmcb().save;
        s.rip = r.rip;
        s.rflags = r.rflags | 2;
        self.pending = Pending::None;
    }

    pub fn get_sregs(&self) -> KvmSregs {
        let s = &self.vmcb().save;
        let cpl = s.cpl;
        let dt = |g: &VmcbSeg| KvmDtable { base: g.base, limit: g.limit as u16, padding: [0; 3] };
        let tr = ::kvm::x86::seg::to_kvm(&s.tr, false, cpl);
        KvmSregs {
            cs: ::kvm::x86::seg::to_kvm(&s.cs, false, cpl), ds: ::kvm::x86::seg::to_kvm(&s.ds, false, cpl),
            es: ::kvm::x86::seg::to_kvm(&s.es, false, cpl), fs: ::kvm::x86::seg::to_kvm(&s.fs, false, cpl),
            gs: ::kvm::x86::seg::to_kvm(&s.gs, false, cpl), ss: ::kvm::x86::seg::to_kvm(&s.ss, true, cpl),
            tr, ldt: ::kvm::x86::seg::to_kvm(&s.ldtr, false, cpl),
            gdt: dt(&s.gdtr), idt: dt(&s.idtr),
            cr0: s.cr0, cr2: s.cr2, cr3: s.cr3, cr4: s.cr4, cr8: (self.vmcb().control.int_ctl & int_ctl::V_TPR_MASK) as u64,
            efer: self.efer, apic_base: self.apic_base, interrupt_bitmap: [0; 4],
        }
    }
    pub fn set_sregs(&mut self, k: &KvmSregs) {
        use ::kvm::x86::seg::from_kvm;
        self.efer = k.efer & vmcb::EFER_VALID & !vmcb::EFER_SVME;
        let efer = self.efer;
        let s = &mut self.vmcb().save;
        let (cs, _) = from_kvm(&k.cs);
        let (ss, ss_dpl) = from_kvm(&k.ss);
        s.cs = cs; s.ss = ss; s.cpl = ss_dpl;
        s.ds = from_kvm(&k.ds).0; s.es = from_kvm(&k.es).0; s.fs = from_kvm(&k.fs).0; s.gs = from_kvm(&k.gs).0;
        s.tr = from_kvm(&k.tr).0; s.ldtr = from_kvm(&k.ldt).0;
        s.gdtr = VmcbSeg { selector: 0, attrib: 0, limit: k.gdt.limit as u32, base: k.gdt.base };
        s.idtr = VmcbSeg { selector: 0, attrib: 0, limit: k.idt.limit as u32, base: k.idt.base };
        s.cr0 = k.cr0; s.cr2 = k.cr2; s.cr3 = k.cr3; s.cr4 = k.cr4;
        s.efer = efer | vmcb::EFER_SVME;
        self.apic_base = k.apic_base;
        let c = &mut self.vmcb().control;
        c.int_ctl = (c.int_ctl & !int_ctl::V_TPR_MASK) | (k.cr8 as u32 & 0xf);
        // A set bit in interrupt_bitmap is an interrupt userspace already injected: queue it.
        for (w, bits) in k.interrupt_bitmap.iter().enumerate() {
            if *bits != 0 { self.irq_pending = Some((w * 64) as u8 + bits.trailing_zeros() as u8); break; }
        }
        self.hw.0.flush = true;
    }

    /// The paging/CPU mode view the emulator and walker need.
    pub fn walk_cfg(&self, maxphys: u8) -> ::kvm::x86::walk::WalkCfg {
        let s = &self.vmcb().save;
        ::kvm::x86::walk::WalkCfg { cr0: s.cr0, cr3: s.cr3, cr4: s.cr4, efer: self.efer, maxphys, cpl: s.cpl, ac: s.rflags & (1 << 18) != 0 }
    }
    pub fn maxphys(&self) -> u8 {
        self.cpuid.iter().find(|e| e.function == 0x8000_0008).map_or(48, |e| (e.eax & 0xff) as u8)
    }

    pub fn emul_regs(&self) -> ::kvm::x86::emul::Regs {
        use ::kvm::x86::emul::{CpuMode, Regs, SegLimit};
        let s = &self.vmcb().save;
        let mode = if s.cr0 & 1 == 0 || s.rflags & (1 << 17) != 0 { CpuMode::Real } // virtual-8086 too
            else if self.efer & vmcb::EFER_LMA != 0 && s.cs.attrib & ::kvm::x86::seg::ATTR_L != 0 { CpuMode::Long }
            else if s.cs.attrib & ::kvm::x86::seg::ATTR_DB != 0 { CpuMode::Prot32 } else { CpuMode::Prot16 };
        let mut r = Regs::new(mode);
        for i in 0..16 { r.gpr[i] = self.gpr(i); }
        r.rip = s.rip;
        r.rflags = s.rflags;
        r.seg_base = [s.es.base, s.cs.base, s.ss.base, s.ds.base, s.fs.base, s.gs.base];
        r.seg = [&s.es, &s.cs, &s.ss, &s.ds, &s.fs, &s.gs].map(|g| SegLimit { limit: g.limit, attr: g.attrib });
        r
    }
    pub fn apply_emul_regs(&mut self, r: &::kvm::x86::emul::Regs) {
        for i in 0..16 { if i != 4 { self.set_gpr(i, r.gpr[i]); } }
        let s = &mut self.vmcb().save;
        s.rsp = r.gpr[4];
        s.rip = r.rip;
        s.rflags = r.rflags | 2;
    }

    // ---- MSRs --------------------------------------------------------------------------------
    /// Reads of the LAPIC's MSRs (APIC base, TSC deadline, x2APIC range) with an in-kernel irqchip.
    fn apic_msr(idx: u32) -> bool {
        idx == ::kvm::x86::lapic::MSR_APIC_BASE || idx == ::kvm::x86::lapic::MSR_TSC_DEADLINE
            || (::kvm::x86::lapic::MSR_X2APIC_BASE..=::kvm::x86::lapic::MSR_X2APIC_LAST).contains(&idx)
    }

    pub fn msr_read(&mut self, vm: &Vm, idx: u32, host: bool) -> Result<u64, ()> {
        use ::kvm::x86::msr::{MsrErr, Route};
        if Self::apic_msr(idx) && apic::on(vm) {
            let n = self.now();
            return apic::with(vm, self.id as usize, |l| l.msr_read(idx, n)).unwrap().map_err(|_| ());
        }
        if idx == uapi::MSR_SMBASE && host && smm::on() { return Ok(self.smbase as u64); }
        match if host { self.msrs.read_host(idx, &self.mf) } else { self.msrs.read(idx, &self.mf) } {
            // Under passthrough the MSR store is stale: the live value is the one read back at the last exit.
            Ok(_) if idx == msr::MSR_SPEC_CTRL && self.hw.0.spec_pass => return Ok(self.hw.0.spec_ctrl),
            Ok(v) => return Ok(v),
            Err(MsrErr::Gp) => return Err(()),
            Err(MsrErr::Elsewhere(_)) => {}
        }
        let s = &self.vmcb().save;
        Ok(match msr::route(idx) {
            Some(Route::Efer) => self.efer,
            Some(Route::Pat) => s.g_pat,
            Some(Route::ApicBase) => self.apic_base,
            Some(Route::Tsc) => self.guest_tsc(rdtsc()),
            Some(Route::TscAdjust) => self.tsc_adjust,
            Some(Route::PvClock) => match idx { msr::MSR_KVM_WALL_CLOCK | msr::MSR_KVM_WALL_CLOCK_NEW => self.wall_gpa, _ => self.pv_time },
            Some(Route::Vmcb) => match idx {
                msr::MSR_STAR => s.star, msr::MSR_LSTAR => s.lstar, msr::MSR_CSTAR => s.cstar, msr::MSR_SFMASK => s.sfmask,
                msr::MSR_FS_BASE => s.fs.base, msr::MSR_GS_BASE => s.gs.base, msr::MSR_KERNEL_GS_BASE => s.kernel_gs_base,
                msr::MSR_TSC_AUX => self.hw.0.tsc_aux,
                msr::MSR_SYSENTER_CS => s.sysenter_cs, msr::MSR_SYSENTER_ESP => s.sysenter_esp, msr::MSR_SYSENTER_EIP => s.sysenter_eip,
                msr::MSR_DEBUGCTL => s.dbgctl,
                _ => return Err(()),
            },
            // No in-kernel LAPIC / PV clock in M1: x2APIC, TSC_DEADLINE and the kvmclock MSRs #GP (not in the index list).
            _ => return Err(()),
        })
    }

    pub fn msr_write(&mut self, vm: &Vm, idx: u32, val: u64, host: bool) -> Result<(), ()> {
        use ::kvm::x86::msr::{Effect, MsrErr, Route};
        if Self::apic_msr(idx) && apic::on(vm) {
            let n = self.now();
            let id = self.id as usize;
            let r = if host && idx == ::kvm::x86::lapic::MSR_APIC_BASE {
                apic::with(vm, id, |l| { l.set_base_host(val); Ok(la_effect_none()) }).unwrap()
            } else { apic::with(vm, id, |l| l.msr_write(idx, val, n)).unwrap() };
            return match r {
                Ok(e) => { self.apic_base = apic::with(vm, id, |l| l.base()).unwrap(); self.apic_effect(vm, e); Ok(()) }
                Err(_) => Err(()),
            };
        }
        if idx == uapi::MSR_SMBASE && host && smm::on() { self.smbase = val as u32; return Ok(()); }
        match self.msrs.write(idx, val, host, &self.mf) {
            Ok(Effect::Ibpb) => { if kenv::x86::caps().map_or(false, |c| c.ibpb) { unsafe { core::arch::asm!("wrmsr", in("ecx") 0x49u32, in("eax") 1u32, in("edx") 0u32, options(nomem, nostack)); } } return Ok(()); }
            Ok(Effect::None) => {
                if idx == msr::MSR_SPEC_CTRL {
                    self.hw.0.spec_ctrl = val;
                    // After the guest's first non-zero write it owns the MSR: no more exits for it (the world switch
                    // saves and restores it around VMRUN).
                    if val != 0 && !host && !self.hw.0.spec_pass && kenv::x86::caps().map_or(false, |c| c.spec_ctrl) { self.spec_passthrough(true); }
                } else if idx == msr::MSR_VIRT_SPEC_CTRL {
                    self.hw.0.virt_ssbd = val & 4 != 0;
                }
                return Ok(());
            }
            Err(MsrErr::Gp) => return Err(()),
            Err(MsrErr::Elsewhere(_)) => {}
        }
        match msr::route(idx) {
            Some(Route::Efer) => {
                let pg = self.vmcb().save.cr0 & vmcb::CR0_PG != 0;
                let Some(n) = msr::validate_efer(val, self.efer, pg, host, &self.mf) else { return Err(()) };
                self.efer = n;
                self.vmcb().save.efer = n | vmcb::EFER_SVME;
            }
            Some(Route::Pat) => { if !msr::validate_pat(val) { return Err(()); } self.vmcb().save.g_pat = val; }
            Some(Route::ApicBase) => self.apic_base = val,
            Some(Route::Tsc) => time::tsc_write(vm, self, val, host),
            Some(Route::TscAdjust) => time::tsc_adjust_write(vm, self, val, host),
            Some(Route::PvClock) => time::pv_msr_write(self, idx, val),
            Some(Route::Vmcb) => {
                let canon = |v: u64| ((v << 16) as i64 >> 16) as u64 == v;
                let s = &mut self.vmcb().save;
                match idx {
                    msr::MSR_STAR => s.star = val,
                    msr::MSR_LSTAR => { if !canon(val) { return Err(()); } s.lstar = val }
                    msr::MSR_CSTAR => { if !canon(val) { return Err(()); } s.cstar = val }
                    msr::MSR_SFMASK => s.sfmask = val,
                    msr::MSR_FS_BASE => { if !canon(val) { return Err(()); } s.fs.base = val }
                    msr::MSR_GS_BASE => { if !canon(val) { return Err(()); } s.gs.base = val }
                    msr::MSR_KERNEL_GS_BASE => { if !canon(val) { return Err(()); } s.kernel_gs_base = val }
                    // AMD has no upper half: a write drops it (Linux too).
                    msr::MSR_TSC_AUX => self.hw.0.tsc_aux = val as u32 as u64,
                    msr::MSR_SYSENTER_CS => s.sysenter_cs = val,
                    msr::MSR_SYSENTER_ESP => s.sysenter_esp = val,
                    msr::MSR_SYSENTER_EIP => s.sysenter_eip = val,
                    msr::MSR_DEBUGCTL => s.dbgctl = val & 0x3f,
                    _ => return Err(()),
                }
            }
            _ => return Err(()),
        }
        Ok(())
    }

    /// Route the side effect of a LAPIC register write: an IPI to its destinations, a level EOI to the IOAPIC consumers.
    pub fn apic_effect(&mut self, vm: &Vm, e: ::kvm::x86::lapic::Effect) {
        use ::kvm::x86::lapic::Effect;
        match e {
            Effect::None => {}
            Effect::Ipi(i) => { apic::send_ipi(vm, Some(self.id as usize), &i); }
            Effect::IoapicEoi(v) => { if apic::eoi(vm, v) { self.eoi_exit = Some(v); } }
            Effect::EdgeEoi(v) => apic::ioapic_eoi(vm, v, false),
        }
    }

    // ---- events ------------------------------------------------------------------------------
    pub fn queue_exception(&mut self, nr: u8, err: Option<u32>) {
        // Real mode has no error codes (Linux clears it at injection too).
        let err = err.filter(|_| self.vmcb().save.cr0 & 1 != 0);
        self.ev.exception.injected = 1;
        self.ev.exception.nr = nr;
        self.ev.exception.has_error_code = err.is_some() as u8;
        self.ev.exception.error_code = err.unwrap_or(0);
    }

    pub fn dyn_cpuid(&self, vcpu_id: u32) -> cpuid::Dyn {
        cpuid::Dyn { apic_id: vcpu_id, cr4_osxsave: self.vmcb().save.cr4 & (1 << 18) != 0,
                     apic_enabled: self.apic_base & (1 << 11) != 0, xcr0: self.xcr0 }
    }
}

fn la_effect_none() -> ::kvm::x86::lapic::Effect { ::kvm::x86::lapic::Effect::None }
