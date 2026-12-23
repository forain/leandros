//! The KVM_RUN loop (kvm-plan D5, lane kvm-run).
//!
//! One vCPU = one normal task: the QEMU vCPU thread calls KVM_RUN and this loop runs
//! on its stack. Guest FP/SIMD state is swapped once per KVM_RUN (the kernel is
//! softfloat and every context switch saves q0-q31 as the thread's own, so a
//! preemption inside the loop carries the guest's registers along). IRQs are masked
//! only around `enter()`; after every exit they are opened for one instruction so a
//! pending host interrupt (tick, kick SGI, maintenance, the guest-timer PPI) is
//! taken before the exit is handled.
//!
//! Locking: `Vcpu::arch` (a spin lock) is held while the iteration prepares the entry and
//! not across `enter()` or `handle_exit` (which can sleep or yield); the loop runs on a stack
//! copy that is stored back after every exit. Other vCPUs (PSCI CPU_ON) only touch
//! `Vcpu::boot` and kick.
use super::*;
use ::kvm::abi::exit::*;
use ::kvm::esr::{self, DataAbort, Exit, FaultClass, InstAbort};
use ::kvm::hw::{self as khw, RawExit, VcpuHw, GUEST_HCR, HCR_ATA, HCR_TVM, HCR_VF, HCR_VI, HCR_VSE};
use ::kvm::psci::{self, CpuState, PsciOut, PsciVm};
use ::kvm::sysreg::{self, TrapResult};
use ::kvm::vgic::lr::{VgicHw, V2Codec, V3Codec, HCR_EN};
use ::kvm::vgic::{ItsOps, Version};
use kenv::a64::{self as vgic_hw, V2Hw, V3Hw};

const EINTR: isize = 4;
const ENOSYS_: isize = 38;

#[derive(Clone, Copy)]
struct PendingRead { rt: u8, sse: bool, sf: bool, sas: u8 }

/// Per-vCPU loop state (locked only by the vCPU's own thread).
#[derive(Default)]
pub struct RunState {
    /// An MMIO read that went to userspace: finish it on the next KVM_RUN.
    pending_read: Option<PendingRead>,
    /// The guest executed WFI (or PSCI CPU_SUSPEND) and no interrupt was pending yet.
    wfi: bool,
    /// Inject a virtual SError on the next entry.
    vse: bool,
    /// The guest's memory has to be cleaned from the caches from here on (`flush_guest_memory`) before the next entry.
    flush: Option<(usize, u64)>,
    /// `device_irq_level` last given to userspace (kernel-irqchip=off).
    last_dev_level: u64,
    /// Timer lines last pushed into the in-kernel vGIC (PPI 27 / PPI 30).
    vt_line: bool,
    pt_line: bool,
    /// Hang diagnostics (`dump_state`): next dump time, exits since the last dump, last exit ESR / kind.
    next_dump_ns: u64,
    exits: u64,
    /// Exits since the vCPU was created (`KVM_LEANDROS_VCPU_EXITS`).
    pub total_exits: u64,
    last_esr: u64,
    last_kind: u8,
}

/// Interval of the L1-side vtimer/vGIC state line per vCPU (`[KVM] dump`), the evidence for a guest
/// that stops making progress (restored VM with a lost timer or a stuck interrupt).
const DUMP_NS: u64 = 20_000_000_000;

/// Off-by-default debug knobs from the boot command line: `kvm.debug_dump=1` enables the periodic
/// `[KVM] dump`, `kvm.wfi_cap_ms=N` caps a blocking WFI at N ms (0 / absent = no cap, behavior as before).
fn knob(key: &str) -> u64 {
    static CACHE: [core::sync::atomic::AtomicU64; 2] = [core::sync::atomic::AtomicU64::new(u64::MAX), core::sync::atomic::AtomicU64::new(u64::MAX)];
    let i = if key == "kvm.debug_dump" { 0 } else { 1 };
    let c = CACHE[i].load(core::sync::atomic::Ordering::Relaxed);
    if c != u64::MAX { return c; }
    let v = kenv::boot_cmdline().and_then(|l| l.split_ascii_whitespace()
        .filter_map(|t| t.strip_prefix(key).and_then(|r| r.strip_prefix('=')))
        .last().and_then(|r| r.parse::<u64>().ok())).unwrap_or(0);
    CACHE[i].store(v, core::sync::atomic::Ordering::Relaxed);
    v
}

fn dump_state(vm: &Vm, v: &Vcpu, hw: &VcpuHw, why: &str) {
    let now = super::timer::cntpct();
    let (vt, pt) = (super::timer::vtimer_level(hw), super::timer::ptimer_level(hw));
    let (st, rs_vt, exits, esr, kind) = {
        let rs = v.run.lock();
        let st = vm.vgic.lock().as_ref().map(|g| (g.dbg_irq(v.id as usize, 27), g.dbg_irq(v.id as usize, 30), g.dist_enabled));
        (st, rs.vt_line, rs.exits, rs.last_esr, rs.last_kind)
    };
    serial_print_str(&alloc::format!(
        "[KVM] dump {} vcpu{}: pc={:#x} pstate={:#x} cntv ctl={:#x} cval={:#x} off={:#x} now={:#x} left={} vt={} pt={} rs_vt={} ppi27(en,latch,line,act,edge)={:?} ppi30={:?} gicd_en={} hcr={:#x} vmcr={:#x} elrsr={:#x} lr0-3={:#x},{:#x},{:#x},{:#x} exits={} last(kind={},esr={:#x}) wfi={}\n",
        why, v.id, hw.pc, hw.pstate, hw.el1.cntv_ctl, hw.el1.cntv_cval, hw.cntvoff, now,
        hw.el1.cntv_cval as i64 - now.wrapping_sub(hw.cntvoff) as i64, vt, pt, rs_vt,
        st.map(|x| x.0), st.map(|x| x.1), st.map_or(false, |x| x.2),
        hw.ich.hcr, hw.ich.vmcr, hw.ich.elrsr, hw.ich.lr[0], hw.ich.lr[1], hw.ich.lr[2], hw.ich.lr[3],
        exits, kind, esr, v.run.lock().wfi));
}

/// Dump every `DUMP_NS` of this vCPU's run loop.
fn maybe_dump(vm: &Vm, v: &Vcpu, hw: &VcpuHw, why: &str) {
    if knob("kvm.debug_dump") == 0 { return; }
    let now = kenv::monotonic_ns();
    let due = { let mut rs = v.run.lock(); if rs.next_dump_ns == 0 { rs.next_dump_ns = now + DUMP_NS; false } else if now >= rs.next_dump_ns { rs.next_dump_ns = now + DUMP_NS; true } else { false } };
    if due { dump_state(vm, v, hw, why); v.run.lock().exits = 0; }
}

use kenv::a64::{fpsimd_load_live, fpsimd_save_live};
#[repr(C, align(16))]
struct FpBuf([u8; 528]);

enum Flow { Resume, User(isize) }

fn set_exit(run: *mut KvmRun, reason: u32) { unsafe { (*run).exit_reason = reason; } }

fn internal_error(run: *mut KvmRun, sub: u32, data: &[u64]) -> Flow {
    let mut ev = KvmRunSystemEvent { type_: sub, ndata: data.len().min(16) as u32, data: [0; 16] };
    ev.data[..data.len().min(16)].copy_from_slice(&data[..data.len().min(16)]);
    unsafe { (*run).exit.system_event = ev; }
    set_exit(run, KVM_EXIT_INTERNAL_ERROR);
    Flow::User(0)
}

/// KVM_RUN.
pub(super) fn run(vm: &Arc<Vm>, v: &Arc<Vcpu>) -> isize {
    let run = v.run_ptr();
    // Finish an MMIO read userspace has now served (before immediate_exit, as Linux).
    {
        let pr = v.run.lock().pending_read.take();
        if let Some(p) = pr {
            let data = unsafe { u64::from_le_bytes((*run).exit.mmio.data) };
            let mut g = v.arch.lock();
            if let Some(hw) = g.hw_mut() { ::kvm::mmio::finish_read(hw, p.rt, p.sse, p.sf, p.sas, data); }
        }
    }
    unsafe {
        if (*run).immediate_exit != 0 { (*run).exit_reason = KVM_EXIT_INTR; return -EINTR; }
    }
    // An in-kernel vGIC that never got its base addresses cannot run (Linux: kvm_vgic_map_resources -> ENXIO).
    if vm.has_vgic() && !vm.vgic.lock().as_ref().map_or(false, |g| g.ready) { return -6; }
    let gfp: *mut u8 = {
        let mut g = v.arch.lock();
        match g.hw_mut() {
            // q0-q31, fpsr, fpcr: the layout of `fpsimd_{save,load}_live` (El1Regs::vregs is followed by fpsr/fpcr).
            Some(h) => &mut h.el1.vregs as *mut _ as *mut u8,
            None => return -ENOSYS_,
        }
    };
    let mut host_fp = FpBuf([0; 528]);
    unsafe { fpsimd_save_live(host_fp.0.as_mut_ptr()); fpsimd_load_live(gfp); }
    let r = run_loop(vm, v, run, gfp);
    unsafe { fpsimd_save_live(gfp); fpsimd_load_live(host_fp.0.as_ptr()); }
    publish_levels(vm, v, run);
    r
}

fn timer_lines(hw: &VcpuHw) -> u64 {
    super::timer::vtimer_level(hw) as u64 | (super::timer::ptimer_level(hw) as u64) << 1
}

/// Every return to userspace tells it the timer output levels (kernel-irqchip=off).
fn publish_levels(vm: &Arc<Vm>, v: &Arc<Vcpu>, run: *mut KvmRun) {
    if vm.has_vgic() { return; }
    let mut g = v.arch.lock();
    let Some(hw) = g.hw_mut() else { return };
    let lvl = timer_lines(hw);
    unsafe { (*run).s[0] = lvl; }
    v.run.lock().last_dev_level = lvl;
}

fn vcpu_irq_pending(vm: &Vm, v: &Vcpu) -> bool {
    if v.irq_lines.load(Ordering::Acquire) != 0 { return true; }
    match vm.vgic.lock().as_ref() { Some(g) => g.pending(v.id as usize), None => false }
}

/// Clean and invalidate every page of the guest's memory slots that stage 2 maps (Linux `stage2_flush_vm`), from `at` (slot,
/// address) on. A page mapped later is cleaned when it is mapped. `Some` = a signal is waiting: go on from there before the
/// guest runs again. It must not hold up a signal.
fn flush_guest_memory(vm: &Vm, at: (usize, u64)) -> Option<(usize, u64)> {
    let mut pas = [0u64; 64];
    for i in at.0..KVM_NR_MEMSLOTS as usize {
        let Some(s) = vm.slots.lock().get(i) else { continue };
        let (mut ipa, end) = (if i == at.0 { at.1.max(s.gpa) } else { s.gpa }, s.gpa + s.size);
        while ipa < end {
            let (n, next) = vm.s2.lock().leaves(ipa, end, &mut pas);
            // Outside the lock: a page that is unmapped and freed meanwhile is still ordinary memory, cleaning it is harmless.
            for &pa in &pas[..n] { clean_to_poc(pa as usize); }
            ipa = next;
            kenv::preempt_check();
            if kenv::signal_pending() { return Some((i, ipa)); }
        }
    }
    None
}

fn run_loop(vm: &Arc<Vm>, v: &Arc<Vcpu>, run: *mut KvmRun, gfp: *mut u8) -> isize {
    loop {
        kenv::preempt_check();
        if unsafe { (*run).immediate_exit } != 0 || kenv::signal_pending() {
            set_exit(run, KVM_EXIT_INTR);
            return -EINTR;
        }
        let flush = v.run.lock().flush;
        if let Some(at) = flush {
            let rest = flush_guest_memory(vm, at);
            v.run.lock().flush = rest;
            continue;
        }
        // The guest queued more ITS commands than one pass runs, or switched LPIs on: go on with it.
        if vm.arch.its_more.load(Ordering::Relaxed) && its_pass(vm, v) { continue; }
        // Dirty ring at its soft limit: userspace must harvest and KVM_RESET_DIRTY_RINGS (Linux
        // kvm_dirty_ring_check_request; it stays requested while the ring is still soft full).
        if v.ring.as_ref().map_or(false, |r| r.soft_full()) {
            set_exit(run, KVM_EXIT_DIRTY_RING_FULL);
            return 0;
        }
        // Clear the request bit, then evaluate everything: a kick after this point is seen
        // by the re-check with IRQs masked right before the entry.
        v.req.swap(0, Ordering::SeqCst);

        if v.mp_state.load(Ordering::Acquire) == KVM_MP_STATE_STOPPED {
            let boot = v.boot.lock().take();
            match boot {
                Some((entry, ctx)) => {
                    v.arch.lock().power_on(entry, ctx);
                    unsafe { fpsimd_load_live(gfp); }
                    v.run.lock().wfi = false;
                    v.mp_state.store(KVM_MP_STATE_RUNNABLE, Ordering::Release);
                }
                None => { v.block_until(u64::MAX); continue; }
            }
        }

        let mut g = v.arch.lock();
        let hw = g.hw_mut().unwrap();
        let has_vgic = vm.has_vgic();
        maybe_dump(vm, v, hw, "run");
        let (vt, pt) = (super::timer::vtimer_level(hw), super::timer::ptimer_level(hw));
        let mut kicks = 0u64;
        {
            let mut rs = v.run.lock();
            if has_vgic {
                if let Some(vg) = vm.vgic.lock().as_mut() {
                    if vt != rs.vt_line { rs.vt_line = vt; kicks |= vg.set_line(27, v.id as usize, vt); }
                    if pt != rs.pt_line { rs.pt_line = pt; kicks |= vg.set_line(30, v.id as usize, pt); }
                }
            } else {
                // kernel-irqchip=off: userspace owns the interrupt line, tell it on change.
                let lvl = vt as u64 | (pt as u64) << 1;
                unsafe { (*run).s[0] = lvl; }
                if lvl != rs.last_dev_level {
                    rs.last_dev_level = lvl;
                    set_exit(run, KVM_EXIT_INTR);
                    return -EINTR;
                }
            }
        }
        if kicks != 0 { super::kick::kick_mask(vm, kicks & !(1u64 << v.id)); }

        // WFI: sleep until an interrupt, a kick, a signal, or the timer deadline.
        let want_wfi = v.run.lock().wfi;
        if want_wfi {
            // An asserted timer output wakes a WFI even when nothing was injected
            // (architecturally WFI wakes on a pending interrupt regardless of PSTATE masks).
            if !vcpu_irq_pending(vm, v) && !vt && !pt {
                let mut dl = super::timer::wfi_deadline_ns(hw);
                let cap = knob("kvm.wfi_cap_ms");
                if cap != 0 { dl = dl.min(kenv::monotonic_ns().saturating_add(cap.saturating_mul(1_000_000))); }
                drop(g);
                v.block_until(dl);
                continue;
            }
            v.run.lock().wfi = false;
        }

        // ---- enter -------------------------------------------------------------------
        let lines = v.irq_lines.load(Ordering::Acquire);
        let vse = core::mem::take(&mut v.run.lock().vse);
        let (vmid, vttbr) = vm.vmid_enter();
        hw.vttbr = vttbr;
        hw.vtcr = vm.arch.vtcr;
        hw.hcr = GUEST_HCR
            | if lines & vcpu::IRQ_PENDING != 0 { HCR_VI } else { 0 }
            | if lines & vcpu::FIQ_PENDING != 0 { HCR_VF } else { 0 }
            | if vse { HCR_VSE } else { 0 }
            | if hw.mte.en != 0 { HCR_ATA } else { 0 }
            | hw.hcr & HCR_TVM; // `sysreg::trap` sets and clears it
        let forced = vt;
        // Run on a stack copy: `v.arch` is a spin lock and handle_exit can sleep
        // (stage-2 fault -> prefault_user_page) or yield, so it is not held across
        // the entry. The copy is stored back before handle_exit's result is used.
        let mut local = *hw;
        drop(g);
        let hw = &mut local;
        // Per-CPU guest state (list registers, timer) is loaded with IRQs off, so a
        // preemption cannot move the vCPU between the load and the entry. An abort
        // below still runs timer::save and vgic_leave, which undo both loads.
        let flags = kenv::irq_save();
        vm.vcpu_ran_here(v.id, vttbr);
        vgic_enter(vm, v, hw);
        super::timer::load(hw, forced);
        v.guest_cpu.store(unsafe { kenv::cpu_id() }, Ordering::Relaxed);
        v.in_guest.store(true, Ordering::SeqCst);
        kenv::set_vcpu_in_guest(true);
        // Pairs with the fence in post_signal_thread: a signal posted after this store
        // sees IN_GUEST (and kicks); one posted before is seen by the check below.
        core::sync::atomic::fence(Ordering::SeqCst);
        let abort = v.req.load(Ordering::SeqCst) != 0
            || unsafe { (*run).immediate_exit } != 0
            || kenv::signal_pending();
        let raw = if abort { None } else { Some(unsafe { kenv::a64::enter(hw) }) };
        vm.vmid_exit(vmid);
        // A virtual SError stays pending until the guest takes it (hardware clears HCR.VSE
        // then), as Linux KVM: an aborted entry or a still-set VSE re-arms it.
        if if raw.is_some() { hw.hcr & HCR_VSE != 0 } else { vse } { v.run.lock().vse = true; }
        kenv::set_vcpu_in_guest(false);
        v.in_guest.store(false, Ordering::SeqCst);
        super::timer::save(hw, forced);
        let (k, eoi) = vgic_leave(vm, v, hw);
        // Let a pending host interrupt in before the exit is handled.
        unsafe { core::arch::asm!("msr daifclr, #2", "isb", "msr daifset, #2", options(nomem, nostack)); }
        kenv::irq_restore(flags);
        if k != 0 { super::kick::kick_mask(vm, k & !(1u64 << v.id)); }
        // Guest EOI of level SPIs: de-assert and signal the irqfd resamplefds.
        if !eoi.is_empty() { vm.resample(&eoi); }
        let Some(raw) = raw else { store_hw(v, hw); continue };
        { let mut rs = v.run.lock(); rs.exits += 1; rs.total_exits += 1; rs.last_esr = raw.esr; rs.last_kind = raw.kind; }

        let flow = handle_exit(vm, v, hw, run, &raw);
        store_hw(v, hw);
        match flow {
            Flow::Resume => {}
            Flow::User(r) => return r,
        }
    }
}

/// One pass over the ITS command queue on behalf of the run loop. False = another thread is at it: run the guest
/// meanwhile, it sees the progress in GITS_CREADR (as on Linux, where only the writer of GITS_CWRITER waits).
fn its_pass(vm: &Vm, v: &Vcpu) -> bool {
    let Some(_its) = vm.arch.its_lock.try_lock() else { return false };
    let Some(mut cell) = super::vgicdev::VmVgic::new(vm) else { return false };
    let mut mem = super::vgicdev::VmMem::new(vm, Some(v));
    cell.lpi_pending_sync(&mut mem);
    cell.its_step(&mut mem);
    super::kick::kick_mask(vm, cell.finish() & !(1u64 << v.id));
    true
}

/// Publish the run loop's working copy of the vCPU state back into `Vcpu::arch`.
fn store_hw(v: &Vcpu, hw: &VcpuHw) {
    if let Some(h) = v.arch.lock().hw_mut() { *h = *hw; }
}

// ---- vGIC <-> hardware ------------------------------------------------------------------

fn vgic_enter(vm: &Vm, v: &Vcpu, hw: &VcpuHw) {
    let mut guard = vm.vgic.lock();
    let Some(g) = guard.as_mut() else { return };
    if !g.ready { return; }
    let id = v.id as usize;
    match g.version {
        Version::V3 => {
            vgic_hw::enable_v3_guest_access();
            vgic_hw::restore_v3(&hw.ich);
            let mut h = V3Hw::new();
            g.sync_in(id, &mut h, &V3Codec);
            let c = h.hcr(); h.set_hcr(c | HCR_EN);
        }
        Version::V2 => {
            let mut h = unsafe { V2Hw::new(vgic_hw::gich_va()) };
            h.restore(&hw.ich);
            g.sync_in(id, &mut h, &V2Codec);
            let c = h.hcr(); h.set_hcr(c | HCR_EN);
        }
    }
}

/// Fold the list registers back; returns the vCPU kick mask the fold produced.
fn vgic_leave(vm: &Vm, v: &Vcpu, hw: &mut VcpuHw) -> (u64, Vec<u32>) {
    let mut guard = vm.vgic.lock();
    let Some(g) = guard.as_mut() else { return (0, Vec::new()) };
    if !g.ready { return (0, Vec::new()); }
    let id = v.id as usize;
    match g.version {
        Version::V3 => {
            vgic_hw::save_v3(&mut hw.ich);
            let mut h = V3Hw::new();
            g.sync_out(id, &mut h, &V3Codec);
        }
        Version::V2 => {
            let mut h = unsafe { V2Hw::new(vgic_hw::gich_va()) };
            h.save(&mut hw.ich);
            g.sync_out(id, &mut h, &V2Codec);
        }
    }
    (g.take_kicks(), g.take_resample())
}

// ---- exits ----------------------------------------------------------------------------

struct VmPsci<'a>(&'a Vm);
impl PsciVm for VmPsci<'_> {
    fn nr_vcpus(&self) -> u32 {
        let t = self.0.vcpus.lock();
        t.iter().rposition(|w| w.as_ref().map_or(false, |w| w.strong_count() > 0)).map_or(0, |i| i as u32 + 1)
    }
    fn vcpu_mpidr(&self, vcpu: u32) -> u64 { 0x8000_0000 | vcpu as u64 }
    fn vcpu_state(&self, vcpu: u32) -> CpuState {
        match self.0.vcpu(vcpu as usize) {
            Some(v) if v.mp_state.load(Ordering::Acquire) == KVM_MP_STATE_RUNNABLE => CpuState::On,
            Some(v) if v.boot.lock().is_some() => CpuState::OnPending,
            _ => CpuState::Off,
        }
    }
    fn cpu_on(&self, target: u32, entry: u64, ctx: u64) -> Result<(), i64> {
        let v = self.0.vcpu(target as usize).ok_or(psci::INVALID_PARAMS)?;
        if v.mp_state.load(Ordering::Acquire) == KVM_MP_STATE_RUNNABLE { return Err(psci::ALREADY_ON); }
        {
            let mut b = v.boot.lock();
            if b.is_some() { return Err(psci::ON_PENDING); }
            *b = Some((entry, ctx));
        }
        super::kick::kick(&v);
        Ok(())
    }
}

fn advance(hw: &mut VcpuHw, esr_val: u64) { ::kvm::mmio::advance_pc(hw, esr::insn_len(esr_val)); }

/// Take a synchronous exception to guest EL1 (Linux `enter_exception64`): PAN from SCTLR.SPAN,
/// SSBS from SCTLR.DSSBS, DIT kept.
fn inject_sync(hw: &mut VcpuHw, esr: u64) {
    use ::kvm::inject as inj;
    let off = inj::sync_vector_offset(hw.pstate);
    hw.el1.elr_el1 = hw.pc;
    hw.el1.spsr[0] = hw.pstate;
    hw.el1.esr = esr;
    hw.pstate = inj::exception_pstate_mte(hw.pstate, hw.el1.sctlr, hw.mte.en != 0);
    hw.pc = (hw.el1.vbar & !0x7ff) + off;
}

/// UNDEFINED (trapped system register the VM does not implement).
fn inject_undef(hw: &mut VcpuHw) { inject_sync(hw, ::kvm::inject::ESR_IL); } // EC=0 (unknown), IL=1

/// Prefetch abort (external abort) for an instruction fetch outside any memslot, FAR = address.
/// Data abort (external abort) for a stage-1 walk onto a read-only table page, FAR = the walked address.
fn inject_dabt(hw: &mut VcpuHw, far: u64) {
    let esr = ::kvm::inject::dabt_esr(hw.pstate);
    hw.el1.far = far;
    inject_sync(hw, esr);
}

fn inject_pabt(hw: &mut VcpuHw, far: u64) {
    let esr = ::kvm::inject::iabt_esr(hw.pstate);
    hw.el1.far = far;
    inject_sync(hw, esr);
}

fn handle_exit(vm: &Arc<Vm>, v: &Arc<Vcpu>, hw: &mut VcpuHw, run: *mut KvmRun, raw: &RawExit) -> Flow {
    // switch.s could not resolve the fault IPA (stage 1 changed under its AT): retake the fault.
    if raw.kind == khw::EXIT_SYNC && raw.hpfar == u64::MAX { return Flow::Resume; }
    match esr::decode_raw(raw) {
        Exit::Irq | Exit::Fiq => Flow::Resume,
        Exit::SError => { v.run.lock().vse = true; Flow::Resume }
        Exit::Wfx { is_wfe } => {
            advance(hw, raw.esr);
            if is_wfe { kenv::yield_now("kvm_wfe"); } else { v.run.lock().wfi = true; }
            Flow::Resume
        }
        Exit::Hvc { .. } | Exit::Smc { .. } => {
            let is_smc = matches!(esr::decode_raw(raw), Exit::Smc { .. });
            let mut x = [hw.gp[0], hw.gp[1], hw.gp[2], hw.gp[3]];
            let out = psci::handle(&VmPsci(vm), v.id, &mut x);
            hw.gp[..4].copy_from_slice(&x);
            if is_smc { advance(hw, raw.esr); }
            match out {
                PsciOut::Resume => Flow::Resume,
                PsciOut::Wfi => { v.run.lock().wfi = true; Flow::Resume }
                PsciOut::CpuOff => {
                    v.run.lock().wfi = false;
                    v.mp_state.store(KVM_MP_STATE_STOPPED, Ordering::Release);
                    Flow::Resume
                }
                PsciOut::SystemOff | PsciOut::SystemReset => {
                    let ty = if out == PsciOut::SystemOff { KVM_SYSTEM_EVENT_SHUTDOWN } else { KVM_SYSTEM_EVENT_RESET };
                    unsafe { (*run).exit.system_event = KvmRunSystemEvent { type_: ty, ndata: 0, data: [0; 16] }; }
                    set_exit(run, KVM_EXIT_SYSTEM_EVENT);
                    Flow::User(0)
                }
            }
        }
        Exit::SysReg(t) => {
            // GICv3 SGI generation traps (HCR_EL2.IMO): ICC_SGI1R/ASGI1R/SGI0R.
            if t.is_sgi_write() {
                let val = if t.rt == 31 { 0 } else { hw.gp[t.rt as usize] };
                let kicks = vm.vgic.lock().as_mut().map(|g| g.inject_sgi(v.id as usize, val));
                match kicks {
                    Some(k) => { advance(hw, raw.esr); super::kick::kick_mask(vm, k & !(1u64 << v.id)); }
                    None => inject_undef(hw),
                }
                return Flow::Resume;
            }
            match sysreg::trap(hw, esr::iss(raw.esr)) {
                TrapResult::Handled => {}
                TrapResult::FlushMemory => v.run.lock().flush = Some((0, 0)),
                TrapResult::Undef => inject_undef(hw),
            }
            Flow::Resume
        }
        Exit::DataAbort(DataAbort { dfsc: fsc, .. }) | Exit::InstAbort(InstAbort { ifsc: fsc, .. })
            if esr::fault_class(fsc) != FaultClass::Stage2 => {
            // Linux kvm_handle_guest_abort: an external abort belongs to the guest, other causes end the run.
            if esr::fault_class(fsc) == FaultClass::Unsupported { return internal_error(run, KVM_INTERNAL_ERROR_EMULATION, &[raw.esr, raw.far, raw.hpfar]); }
            if esr::ec(raw.esr) == esr::EC_IABT_LOW { inject_pabt(hw, raw.far) } else { inject_dabt(hw, raw.far) }
            Flow::Resume
        }
        Exit::DataAbort(da) => {
            let (fw, fx) = ::kvm::esr::fault_access(&Exit::DataAbort(da));
            let s1 = if da.s1ptw { Some(da.dfsc & 0x3c == 0x04) } else { None };
            match vm.fault(Some(&**v), da.ipa, fw, fx, s1) {
                Ok(()) => return Flow::Resume,
                Err(FaultErr::RoS1ptw) => { inject_dabt(hw, raw.far); return Flow::Resume; }
                Err(FaultErr::Bad) => return internal_error(run, KVM_INTERNAL_ERROR_EMULATION, &[raw.esr, raw.far, da.ipa]),
                Err(_) => {} // no memslot / read-only slot: MMIO
            }
            if da.cm { advance(hw, raw.esr); return Flow::Resume; }
            if !da.isv { return internal_error(run, KVM_INTERNAL_ERROR_EMULATION, &[raw.esr, raw.far, da.ipa]); }
            let len = da.size as usize;
            let mask = if len >= 8 { u64::MAX } else { (1u64 << (8 * len)) - 1 };
            let mut val = if da.write && da.srt < 31 { hw.gp[da.srt as usize] & mask } else { 0 };
            if da.write && vm.try_ioeventfd(da.ipa, len as u32, val) {
                advance(hw, raw.esr);
                return Flow::Resume;
            }
            // A write to the ITS reads its command queue and tables, which can sleep: under the ITS lock, the vGIC lock only
            // in between. A signal ends the wait for it; the guest then executes the instruction again.
            let its = da.write && vm.vgic.lock().as_ref().map_or(false, |g| g.its_frame(da.ipa));
            let vg = if its {
                let Some(_its) = vm.arch.its_lock.lock_intr() else { return Flow::Resume };
                super::vgicdev::VmVgic::new(vm).map(|mut cell| {
                    cell.its_mmio_write(da.ipa, len, val, &mut super::vgicdev::VmMem::new(vm, Some(v)));
                    cell.finish()
                })
            } else {
                vm.vgic.lock().as_mut().and_then(|g| {
                    if !g.mmio_state(v.id as usize, da.ipa, len, da.write, &mut val) { return None; }
                    if g.its_work() { vm.arch.its_more.store(true, Ordering::Relaxed); }
                    Some(g.take_kicks())
                })
            };
            if let Some(k) = vg {
                if !da.write { ::kvm::mmio::finish_read(hw, da.srt, da.sse, da.sf, da.sas, val); }
                advance(hw, raw.esr);
                super::kick::kick_mask(vm, k & !(1u64 << v.id));
                return Flow::Resume;
            }
            // To userspace: the write data now, the read completed on the next KVM_RUN.
            unsafe {
                (*run).exit.mmio = KvmRunMmio {
                    phys_addr: da.ipa, data: val.to_le_bytes(), len: len as u32, is_write: da.write as u8,
                };
            }
            set_exit(run, KVM_EXIT_MMIO);
            v.run.lock().pending_read = if da.write { None } else {
                Some(PendingRead { rt: da.srt, sse: da.sse, sf: da.sf, sas: da.sas })
            };
            advance(hw, raw.esr);
            Flow::User(0)
        }
        Exit::InstAbort(ia) => match { let (fw, fx) = ::kvm::esr::fault_access(&Exit::InstAbort(ia)); vm.fault(Some(&**v), ia.ipa, fw, fx, if ia.s1ptw { Some(ia.ifsc & 0x3c == 0x04) } else { None }) } {
            Ok(()) => Flow::Resume,
            Err(FaultErr::RoS1ptw) => { inject_dabt(hw, raw.far); Flow::Resume }
            Err(FaultErr::Bad) => internal_error(run, KVM_INTERNAL_ERROR_EMULATION, &[raw.esr, raw.far, ia.ipa]),
            // No memslot (or MMIO/read-only slot): the guest took a fetch from non-memory.
            Err(_) => { inject_pabt(hw, raw.far); Flow::Resume }
        },
        // SVE, SME, PAuth, LD64B, ...: features the ID registers hide. Linux kvm_handle_unknown_ec: UNDEFINED in the
        // guest.
        Exit::Unknown { .. } => { inject_undef(hw); Flow::Resume }
    }
}

#[allow(dead_code)]
const _: u64 = khw::RESET_PSTATE;
