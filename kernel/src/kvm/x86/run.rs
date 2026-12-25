//! KVM_RUN for x86 (SVM): entry preparation, the exit set of svm-A.md 2.2, userspace-irqchip event injection.
use super::state::*;
use super::*;
use ::kvm::abi::exit as kx;
use ::kvm::x86::emul::{self, CpuMode, Emul, KernelBudget, Outcome, WalkEnv};
use ::kvm::x86::events;
use ::kvm::x86::vmcb::{self, exit as xc, int_ctl, w3, VmcbSeg};
use ::kvm::x86::walk::GuestPhys;

const KVM_EXIT_IO_IN: u8 = 0;
const KVM_EXIT_IO_OUT: u8 = 1;
const PIO_OFF: u64 = 4096;
const KVM_ENOSYS: u64 = 1000;
const SUBERR_EMULATION: u32 = 1;

enum Flow { Resume, User(isize) }

fn run_ptr(v: &Vcpu) -> *mut KvmRun { v.run_ptr() }
fn pio_page(v: &Vcpu) -> *mut u8 { kenv::phys_to_virt(v.pio_pa) as *mut u8 }

unsafe fn set_exit(run: *mut KvmRun, reason: u32) { (*run).exit_reason = reason; }
unsafe fn exit_u8(run: *mut KvmRun, off: usize, v: u8) { ((run as *mut u8).add(32 + off)).write_volatile(v); }
unsafe fn exit_u16(run: *mut KvmRun, off: usize, v: u16) { ((run as *mut u8).add(32 + off) as *mut u16).write_volatile(v); }
unsafe fn exit_u32(run: *mut KvmRun, off: usize, v: u32) { ((run as *mut u8).add(32 + off) as *mut u32).write_volatile(v); }
unsafe fn exit_u64(run: *mut KvmRun, off: usize, v: u64) { ((run as *mut u8).add(32 + off) as *mut u64).write_volatile(v); }

fn internal_error(run: *mut KvmRun, sub: u32, data: &[u64]) -> Flow {
    let mut ev = KvmRunSystemEvent { type_: sub, ndata: data.len().min(16) as u32, data: [0; 16] };
    ev.data[..data.len().min(16)].copy_from_slice(&data[..data.len().min(16)]);
    unsafe { (*run).exit.system_event = ev; set_exit(run, kx::KVM_EXIT_INTERNAL_ERROR); }
    Flow::User(0)
}

/// Guest physical memory through the memslots (the VMM's address space is current).
pub(super) struct VmMem<'a> { pub(super) vm: &'a Vm, pub(super) v: &'a Vcpu }
impl GuestPhys for VmMem<'_> {
    fn read(&mut self, gpa: u64, buf: &mut [u8]) -> bool {
        let Some((hva, _)) = self.vm.slots.lock().gpa_to_hva(gpa) else { return false };
        unsafe { ua::copy_from_user(buf.as_mut_ptr(), hva as usize, buf.len()) == 0 }
    }
    fn write(&mut self, gpa: u64, buf: &[u8]) -> bool {
        let Some((hva, slot)) = self.vm.slots.lock().gpa_to_hva(gpa) else { return false };
        if slot.readonly() { return false; }
        let ok = unsafe { ua::copy_to_user(hva as usize, buf.as_ptr(), buf.len()) == 0 };
        if ok { self.vm.mark_dirty_in(Some(self.v), gpa); }
        ok
    }
}

fn is_mmio(vm: &Vm, gpa: u64) -> bool {
    match vm.slots.lock().gpa_to_hva(gpa) { Some((_, s)) => s.readonly(), None => true }
}

/// KVM_RUN.
pub(super) fn run(vm: &Arc<Vm>, v: &Arc<Vcpu>) -> isize {
    let run = run_ptr(v);
    let mut guard = match v.run.lock_for_run() { Ok(g) => g, Err(e) => return e };
    let RunState { total_exits, st } = &mut *guard;
    if st.is_none() {
        match XState::new(vm, v.id) { Ok(s) => *st = Some(s), Err(e) => return e }
    }
    let st = st.as_mut().unwrap();
    if let Some(r) = complete_pending(vm, v, st, run) { return r; }
    unsafe {
        if (*run).immediate_exit != 0 { set_exit(run, kx::KVM_EXIT_INTR); return -EINTR; }
        fp_save(st.fp_host.va());
        fp_load(st.fp_guest.va());
    }
    let r = run_loop(vm, v, st, run, total_exits);
    unsafe {
        fp_save(st.fp_guest.va());
        fp_load(st.fp_host.va());
    }
    post_save(st, run);
    r
}

fn post_save(st: &mut XState, run: *mut KvmRun) {
    let c = &st.vmcb().control;
    let s = &st.vmcb().save;
    let ready = s.rflags & (1 << 9) != 0 && c.int_state & 1 == 0 && st.irq_pending.is_none()
        && st.ev.exception.injected == 0 && st.ev.interrupt.injected == 0 && st.ev.nmi.injected == 0;
    unsafe {
        (*run).ready_for_interrupt_injection = ready as u8;
        (*run).if_flag = (s.rflags >> 9 & 1) as u8;
        (*run).cr8 = (c.int_ctl & int_ctl::V_TPR_MASK) as u64;
        (*run).apic_base = st.apic_base;
        (*run).flags = if st.smm { super::uapi::KVM_RUN_X86_SMM } else { 0 };
    }
}

/// IN: the data goes to AL, AX or EAX.
fn set_in_data(st: &mut XState, size: u8, d: u64) {
    let old = st.gpr(0);
    st.set_gpr(0, match size { 1 => (old & !0xff) | (d & 0xff), 2 => (old & !0xffff) | (d & 0xffff), _ => d & 0xffff_ffff });
}

/// Finish the userspace exit of the previous KVM_RUN. Some(r) = return to userspace again.
fn complete_pending(vm: &Arc<Vm>, v: &Arc<Vcpu>, st: &mut XState, run: *mut KvmRun) -> Option<isize> {
    let p = core::mem::replace(&mut st.pending, Pending::None);
    match p {
        Pending::PioIn { size } => {
            let mut b = [0u8; 4];
            unsafe { core::ptr::copy_nonoverlapping(pio_page(v), b.as_mut_ptr(), size as usize); }
            set_in_data(st, size, u32::from_le_bytes(b) as u64);
            None
        }
        Pending::Emul { mut emul, read, pio, size } => {
            let data = if !read { 0 } else if pio {
                let mut b = [0u8; 8];
                unsafe { core::ptr::copy_nonoverlapping(pio_page(v), b.as_mut_ptr(), (size as usize).min(8)); }
                u64::from_le_bytes(b)
            } else { unsafe { u64::from_le_bytes((*run).exit.mmio.data) } };
            let mut regs = st.emul_regs();
            let cfg = st.walk_cfg(st.maxphys());
            let mut mem = VmMem { vm: smm::space(vm, v.id), v };
            let isio = |gpa: u64| is_mmio(smm::space(vm, v.id), gpa);
            let mut env = WalkEnv { mem: &mut mem, cfg, is_mmio: &isio };
            let o = emul.resume(&mut regs, &mut env, data);
            match finish_emul(vm, st, run, v, emul, regs, o) { Flow::Resume => None, Flow::User(r) => Some(r) }
        }
        Pending::None | Pending::Done => None,
    }
}

fn finish_emul(vm: &Arc<Vm>, st: &mut XState, run: *mut KvmRun, v: &Arc<Vcpu>, mut emul: Emul, mut regs: emul::Regs, mut o: Outcome) -> Flow {
    // Over the budget the guest goes on from the registers reached so far: the run loop sees signals and reschedules.
    let mut budget = KernelBudget::default();
    let mut served = 0;
    loop {
        if matches!(&o, Outcome::Io(req) if budget.stop_before(req)) { o = Outcome::Restart; }
        match o {
            Outcome::Done | Outcome::Restart => { st.apply_emul_regs(&regs); return Flow::Resume; }
            Outcome::Exception(e) => {
                st.apply_emul_regs(&regs);
                if e.vector == 14 { st.vmcb().save.cr2 = e.cr2; }
                st.queue_exception(e.vector, if e.has_err { Some(e.err) } else { None });
                return Flow::Resume;
            }
            Outcome::Io(req) if req.write && vm.try_ioeventfd_bus(req.pio, req.addr, req.size as u32, req.data) => {
                let cfg = st.walk_cfg(st.maxphys());
                let mut mem = VmMem { vm: smm::space(vm, v.id), v };
                let isio = |gpa: u64| is_mmio(smm::space(vm, v.id), gpa);
                let mut env = WalkEnv { mem: &mut mem, cfg, is_mmio: &isio };
                o = emul.resume(&mut regs, &mut env, 0);
                budget.served(&req);
            }
            Outcome::Io(req) if !req.pio && apic_mmio(vm, st, req.addr) => {
                let data = apic_mmio_access(vm, st, &req);
                let cfg = st.walk_cfg(st.maxphys());
                let mut mem = VmMem { vm: smm::space(vm, v.id), v };
                let isio = |gpa: u64| is_mmio(smm::space(vm, v.id), gpa);
                let mut env = WalkEnv { mem: &mut mem, cfg, is_mmio: &isio };
                o = emul.resume(&mut regs, &mut env, data);
                budget.served(&req);
            }
            Outcome::Io(req) if chip_access(vm, st, &req).map(|d| served = d).is_some() => {
                let cfg = st.walk_cfg(st.maxphys());
                let mut mem = VmMem { vm: smm::space(vm, v.id), v };
                let isio = |gpa: u64| is_mmio(smm::space(vm, v.id), gpa);
                let mut env = WalkEnv { mem: &mut mem, cfg, is_mmio: &isio };
                o = emul.resume(&mut regs, &mut env, served);
                budget.served(&req);
            }
            Outcome::Io(req) => {
                st.apply_emul_regs(&regs);
                unsafe {
                    if req.pio {
                        let b = req.data.to_le_bytes();
                        if req.write { core::ptr::copy_nonoverlapping(b.as_ptr(), pio_page(v), 8); }
                        exit_u8(run, 0, if req.write { KVM_EXIT_IO_OUT } else { KVM_EXIT_IO_IN });
                        exit_u8(run, 1, req.size);
                        exit_u16(run, 2, req.addr as u16);
                        exit_u32(run, 4, 1);
                        exit_u64(run, 8, PIO_OFF);
                        set_exit(run, kx::KVM_EXIT_IO);
                    } else {
                        (*run).exit.mmio = KvmRunMmio { phys_addr: req.addr, data: req.data.to_le_bytes(), len: req.size as u32, is_write: req.write as u8 };
                        set_exit(run, kx::KVM_EXIT_MMIO);
                    }
                }
                st.pending = Pending::Emul { emul, read: !req.write, pio: req.pio, size: req.size };
                return Flow::User(0);
            }
        }
    }
}

/// A port or register access that the in-kernel PIC, PIT or IOAPIC answers: the data of a read.
fn chip_access(vm: &Vm, st: &XState, req: &emul::IoReq) -> Option<u64> {
    if req.pio { apic::pio(vm, st.id as usize, req.addr as u16, req.size, req.write, req.data) } else { apic::ioapic_mmio(vm, req.addr, req.size, req.write, req.data) }
}

/// An access to the in-kernel xAPIC register page.
fn apic_mmio(vm: &Vm, st: &XState, addr: u64) -> bool {
    apic::with(vm, st.id as usize, |l| l.mode() == ::kvm::x86::lapic::ApicMode::XApic && l.mmio_addr() == addr & !0xfff).unwrap_or(false)
}

/// Serve a dword access to the xAPIC page; a read returns the value to feed the emulator. Other sizes are ignored (reads 0).
fn apic_mmio_access(vm: &Vm, st: &mut XState, req: &emul::IoReq) -> u64 {
    let off = (req.addr & 0xfff) as u32;
    let id = st.id as usize;
    let n = st.now();
    if req.write {
        if req.size == 4 {
            if let Some(Ok(e)) = apic::with(vm, id, |l| l.mmio_write(off, req.data as u32, n)) { st.apic_effect(vm, e); }
        }
        0
    } else if req.size == 4 {
        apic::with(vm, id, |l| l.mmio_read(off, n)).and_then(|r| r.ok()).unwrap_or(0) as u64
    } else { 0 }
}

fn advance(st: &mut XState) {
    let c = &st.vmcb().control;
    let n = c.next_rip;
    st.vmcb().save.rip = n;
    // The emulated instruction retired: the STI / MOV SS shadow that covered it ends (a HLT right after STI would
    // otherwise keep the interrupt window closed forever).
    st.vmcb().control.int_state &= !1;
}

/// The interrupt the in-kernel controllers have for vCPU `id`, and whether it is the PIC's: that one goes first, and its vector
/// is known only at the acknowledge.
fn next_irq(vm: &Vm, id: usize) -> Option<(u8, bool)> {
    if apic::pic_pending(vm, id) { return Some((0, true)); }
    apic::with(vm, id, |l| l.pending_vector()).flatten().map(|v| (v, false))
}

/// Event injection and interrupt windows (userspace irqchip): see svm-A.md 2.2 "Event delivery".
fn prepare_entry(vm: &Vm, st: &mut XState, run: *mut KvmRun) {
    let want_window = unsafe { (*run).request_interrupt_window != 0 };
    let split = apic::on(vm);
    let id = st.id as usize;
    // CR8 -> V_TPR.
    {
        let c = &mut st.vmcb().control;
        let cr8 = if split { apic::with(vm, id, |l| l.cr8()).unwrap_or(0) as u32 } else { (unsafe { (*run).cr8 }) as u32 };
        c.int_ctl = (c.int_ctl & !int_ctl::V_TPR_MASK) | (cr8 & 0xf);
        c.int_ctl &= !(int_ctl::V_IRQ | int_ctl::V_IGN_TPR);
        c.intercepts[vmcb::W3] &= !w3::VINTR;
    }
    let (rflags, shadow) = { let s = &st.vmcb().save; (s.rflags, st.vmcb().control.int_state & 1 != 0) };
    let none_inj = st.ev.exception.injected == 0 && st.ev.interrupt.injected == 0 && st.ev.nmi.injected == 0;
    if none_inj && st.nmi_pending > 0 && !st.nmi_masked && !shadow {
        st.nmi_pending -= 1;
        st.nmi_masked = true;
        st.ev.nmi.injected = 1;
    } else if none_inj && !st.nmi_masked && st.nmi_pending > 0 && shadow {
        // NMI waits for the shadow to end: nothing to arm without vNMI, the next exit re-evaluates.
    }
    let none_inj = st.ev.exception.injected == 0 && st.ev.interrupt.injected == 0 && st.ev.nmi.injected == 0;
    let if_set = rflags & (1 << 9) != 0;
    if let Some(vec) = st.irq_pending {
        if none_inj && if_set && !shadow {
            st.irq_pending = None;
            st.ev.interrupt.injected = 1;
            st.ev.interrupt.nr = vec;
            st.ev.interrupt.soft = 0;
        } else {
            let c = &mut st.vmcb().control;
            c.int_ctl |= int_ctl::V_IRQ | int_ctl::V_IGN_TPR;
            c.int_vector = vec as u32;
            c.intercepts[vmcb::W3] |= w3::VINTR;
        }
    } else if let Some((pv, pic)) = if split { next_irq(vm, id) } else { None } {
        if none_inj && if_set && !shadow {
            if let Some(vec) = if pic { apic::pic_ack(vm) } else { apic::with(vm, id, |l| l.ack()).flatten() } {
                st.ev.interrupt.injected = 1;
                st.ev.interrupt.nr = vec;
                st.ev.interrupt.soft = 0;
            }
        } else {
            let c = &mut st.vmcb().control;
            c.int_ctl |= int_ctl::V_IRQ | int_ctl::V_IGN_TPR;
            c.int_vector = pv as u32;
            c.intercepts[vmcb::W3] |= w3::VINTR;
        }
    } else if let Some(pv) = if split { apic::with(vm, id, |l| l.tpr_held_vector()).flatten() } else { None } {
        // Held back by the TPR only: a virtual interrupt of that priority exits when the guest's CR8 write lets it through.
        let c = &mut st.vmcb().control;
        c.int_ctl = (c.int_ctl & !int_ctl::V_INTR_PRIO_MASK) | int_ctl::V_IRQ | ((pv as u32 >> 4) << int_ctl::V_INTR_PRIO_SHIFT);
        c.int_vector = pv as u32;
        c.intercepts[vmcb::W3] |= w3::VINTR;
    } else if want_window {
        let c = &mut st.vmcb().control;
        c.int_ctl |= int_ctl::V_IRQ | int_ctl::V_IGN_TPR;
        c.int_vector = 0;
        c.intercepts[vmcb::W3] |= w3::VINTR;
    }
    // IRET intercept tracks NMI masking (no vNMI): the exit unmasks.
    {
        let c = &mut st.vmcb().control;
        if st.nmi_masked { c.intercepts[vmcb::W3] |= w3::IRET; } else { c.intercepts[vmcb::W3] &= !w3::IRET; }
    }
    // DR0-3: loaded while the guest has a breakpoint enabled or may access them; otherwise the first access exits.
    {
        let v = st.vmcb();
        let (open, bp) = (st.dr_open, v.save.dr7 & 0xff != 0);
        v.control.intercepts[vmcb::W_DR] = if open { 0 } else { !0 };
        st.hw.0.dr_load = open || bp;
        st.hw.0.dr_save = open;
    }
    // One event per VMRUN.
    match events::events_to_inject(&st.ev) {
        Some(e) => { let (w, err) = events::encode(&e); let c = &mut st.vmcb().control; c.event_inj = w; c.event_inj_err = err; }
        None => { let c = &mut st.vmcb().control; c.event_inj = 0; c.event_inj_err = 0; }
    }
}

/// KVM_RUN has to return -EINTR: a signal, a stop or the end of the process, or a waiter of `RunLock` with a signal.
fn must_leave(v: &Vcpu) -> bool { v.run.asked_to_leave() || kenv::signal_pending() }

fn run_loop(vm: &Arc<Vm>, v: &Arc<Vcpu>, st: &mut XState, run: *mut KvmRun, total: &mut u64) -> isize {
    loop {
        kenv::preempt_check();
        if unsafe { (*run).immediate_exit } != 0 || must_leave(v) {
            unsafe { set_exit(run, kx::KVM_EXIT_INTR); }
            return -EINTR;
        }
        v.req.swap(0, Ordering::SeqCst);
        let mut deadline = None;
        if apic::on(vm) {
            match apic_prepare(vm, v, st) {
                Prep::Go(d) => deadline = d,
                Prep::Block(d) => { block_until(v, d, run); continue; }
            }
        }
        if st.smi_pending && !st.smm {
            if st.ev.exception.injected == 0 && st.ev.interrupt.injected == 0 && st.ev.nmi.injected == 0 {
                if !smm::enter(vm, v, st) { return shutdown(vm, st, run); }
            } else {
                // First the event that is on its way: out of the guest again right behind it.
                deadline = Some(kenv::monotonic_ns());
            }
        }
        super::time::pv_update(vm, v, st);
        prepare_entry(vm, st, run);
        v.guest_cpu.store(unsafe { kenv::cpu_id() }, Ordering::Relaxed);
        v.in_guest.store(true, Ordering::SeqCst);
        kenv::set_vcpu_in_guest(true);
        core::sync::atomic::fence(Ordering::SeqCst);
        let abort_now = || v.req.load(Ordering::SeqCst) != 0 || unsafe { (*run).immediate_exit } != 0 || must_leave(v);
        let mut ran = false;
        let mut err = None;
        if !abort_now() {
            let space = smm::space(vm, v.id);
            if space.flush_enter(v.id as usize) { st.hw.0.flush = true; }
            // LAPIC timer: a host one-shot at the guest deadline forces the VMEXIT (INTR) that lets the loop deliver it.
            if let Some(d) = deadline { kenv::x86::arm_deadline(d); }
            // The same check runs again inside svm::run after CLGI: a kick IPI landing after the check above is either seen
            // there or stays pending behind GIF and exits the guest at once (no wait for the next host tick).
            match unsafe { kenv::x86::run(&mut st.hw.0, false, Some(&abort_now)) } { Ok(o) => ran = !o.aborted, Err(e) => err = Some(e) }
            space.flush_exit(v.id as usize);
        }
        kenv::set_vcpu_in_guest(false);
        v.in_guest.store(false, Ordering::SeqCst);
        if let Some(e) = err {
            let _ = e;
            return internal_error_ret(run, &[0xdead_0000, 0]);
        }
        if !ran { continue; }
        st.dr_open = false;
        *total += 1;
        // Whatever was injected has been consumed; EXITINTINFO says what is still undelivered.
        st.ev.exception.injected = 0; st.ev.interrupt.injected = 0; st.ev.nmi.injected = 0;
        let (info, ierr) = { let c = &st.vmcb().control; (c.exit_int_info, c.exit_int_info_err) };
        if info & events::VALID != 0 { events::exit_int_info_to_events(info, ierr, &mut st.ev); }
        st.vmcb().control.event_inj = 0;
        if apic::on(vm) {
            // Guest CR8 writes live in V_TPR: fold them back into the LAPIC's TPR.
            let t = (st.vmcb().control.int_ctl & int_ctl::V_TPR_MASK) as u8;
            apic::with(vm, v.id as usize, |l| if l.cr8() != t { l.set_cr8(t) });
        }
        // EFER.LMA/LME follow the guest's CR0.PG/CR4 sequences in hardware: the shadow (walker, emulator mode, GET_SREGS) re-reads it.
        st.efer = st.vmcb().save.efer & vmcb::EFER_VALID & !vmcb::EFER_SVME;
        let r = handle_exit(vm, v, st, run);
        if let Some(vec) = st.eoi_exit.take() {
            unsafe { exit_u8(run, 0, vec); set_exit(run, super::uapi::KVM_EXIT_IOAPIC_EOI); }
            return 0;
        }
        match r {
            Flow::Resume => {}
            Flow::User(r) => return r,
        }
    }
}

enum Prep { Go(Option<u64>), Block(u64) }

/// In-kernel LAPIC bookkeeping before each entry: timer expiry, INIT/SIPI, NMI, and the HLT/wait-for-SIPI blocking decision.
fn apic_prepare(vm: &Arc<Vm>, v: &Arc<Vcpu>, st: &mut XState) -> Prep {
    let id = v.id as usize;
    let n = st.now();
    let tick = apic::pit_poll(vm, id, n.ns);
    let smm = st.smm;
    let (init, sipi, nmis, smi, dl) = apic::with(vm, id, |l| {
        l.poll_timer(n);
        // In SMM an INIT waits for RSM.
        let init = !smm && l.take_init();
        let sipi = l.take_sipi();
        let mut nm = 0u32;
        while l.take_nmi() { nm += 1; }
        (init, sipi, nm, l.take_smi(), l.timer_deadline())
    }).unwrap();
    if init {
        smm::reset(vm, st);
        st.mp_state = KVM_MP_STATE_INIT_RECEIVED;
        st.halted = false;
        st.apic_base = apic::with(vm, id, |l| l.base()).unwrap();
    }
    if let Some(vec) = sipi {
        let s = &mut st.vmcb().save;
        s.cs = VmcbSeg { selector: (vec as u16) << 8, attrib: 0x9b, limit: 0xffff, base: (vec as u64) << 12 };
        s.rip = 0;
        st.mp_state = KVM_MP_STATE_RUNNABLE;
        st.halted = false;
        st.hw.0.flush = true;
    }
    st.nmi_pending = (st.nmi_pending + nmis).min(2);
    st.smi_pending |= smi && smm::on();
    if matches!(st.mp_state, KVM_MP_STATE_UNINITIALIZED | KVM_MP_STATE_INIT_RECEIVED) { return Prep::Block(tick.unwrap_or(u64::MAX)); }
    let dl_ns = dl.map(|d| apic::deadline_ns(d, n, st.rate_khz())).into_iter().chain(tick).min();
    if st.halted {
        let (rflags, shadow) = { let s = &st.vmcb().save; (s.rflags, st.vmcb().control.int_state & 1 != 0) };
        let can_irq = rflags & (1 << 9) != 0 && !shadow;
        let pend = next_irq(vm, id).is_some() || st.irq_pending.is_some();
        if (st.nmi_pending > 0 && !st.nmi_masked) || (st.smi_pending && !st.smm) || (pend && can_irq) { st.halted = false; } else { return Prep::Block(dl_ns.unwrap_or(u64::MAX)); }
    }
    Prep::Go(dl_ns)
}

/// Sleep this vCPU's thread until `deadline_ns` (monotonic, u64::MAX = none), a kick, a signal or immediate_exit.
fn block_until(v: &Vcpu, deadline_ns: u64, run: *mut KvmRun) {
    kenv::block_on_poll_prepare_masked(deadline_ns.min(kenv::monotonic_ns().saturating_add(super::super::MAX_BLOCK_NS)), v.wait_tag);
    // Re-check after publishing "blocked": a kick that raced us is not lost.
    if v.req.load(Ordering::SeqCst) != 0 || must_leave(v) || unsafe { (*run).immediate_exit } != 0 {
        kenv::block_on_poll_cancel();
        return;
    }
    kenv::block_on_poll_commit();
}

fn internal_error_ret(run: *mut KvmRun, d: &[u64]) -> isize { match internal_error(run, 0, d) { Flow::User(r) => r, Flow::Resume => 0 } }

/// Length of the intercepted instructions that need NRIP (CPUID, HLT, RDMSR/WRMSR, XSETBV, VMMCALL, WBINVD, INVD, PAUSE).
fn simple_len(b: &[u8]) -> Option<u64> {
    let mut i = 0;
    while i < b.len() && matches!(b[i], 0x66 | 0x67 | 0xf2 | 0xf3 | 0x2e | 0x36 | 0x3e | 0x26 | 0x64 | 0x65 | 0xf0) { i += 1; }
    if i < b.len() && b[i] & 0xf0 == 0x40 { i += 1; }
    Some(match *b.get(i)? {
        0xf4 | 0x90 => i + 1,
        0x0f => match *b.get(i + 1)? {
            0xa2 | 0x30 | 0x32 | 0x09 | 0x08 | 0x31 => i + 2,
            0x01 => { match *b.get(i + 2)? { 0xd1 | 0xd9 | 0xd0 | 0xf9 => i + 3, _ => return None } }
            _ => return None,
        },
        _ => return None,
    } as u64)
}

/// Without NRIP save (TCG): compute NEXT_RIP for the instruction that caused the intercept.
fn fix_next_rip(vm: &Arc<Vm>, v: &Vcpu, st: &mut XState) {
    let regs = st.emul_regs();
    let cfg = st.walk_cfg(st.maxphys());
    let lin = if regs.mode == CpuMode::Long { regs.rip } else { regs.seg_base[1].wrapping_add(regs.rip) & 0xffff_ffff };
    let mut mem = VmMem { vm: smm::space(vm, v.id), v };
    let mut buf = [0u8; 15];
    let mut have = 0;
    while have < 15 {
        let a = lin.wrapping_add(have as u64);
        let Ok(t) = ::kvm::x86::walk::walk(&mut mem, &cfg, a, ::kvm::x86::walk::Access::FETCH) else { break };
        let n = (15 - have).min(0x1000 - (t.gpa & 0xfff) as usize);
        if !mem.read(t.gpa, &mut buf[have..have + n]) { break; }
        have += n;
        if simple_len(&buf[..have]).is_some() { break; }
    }
    let len = simple_len(&buf[..have]).unwrap_or(1);
    let rip = st.vmcb().save.rip;
    st.vmcb().control.next_rip = rip.wrapping_add(len);
}

fn handle_exit(vm: &Arc<Vm>, v: &Arc<Vcpu>, st: &mut XState, run: *mut KvmRun) -> Flow {
    let (code, i1, i2) = { let c = &st.vmcb().control; (c.exit_code, c.exit_info_1, c.exit_info_2) };
    if !st.nrips && matches!(code, xc::CPUID | xc::HLT | xc::MSR | xc::XSETBV | xc::VMMCALL | xc::WBINVD | xc::INVD | xc::PAUSE) { fix_next_rip(vm, v, st); }
    match code {
        xc::INTR | xc::NMI | 0x52 => Flow::Resume,
        xc::CPUID => {
            let (f, i) = (st.gpr(0) as u32, st.gpr(1) as u32);
            let d = st.dyn_cpuid(v.id);
            let r = ::kvm::x86::cpuid::GuestCpuid { table: &st.cpuid }.exec(f, i, &d);
            st.set_gpr(0, r[0] as u64); st.set_gpr(3, r[1] as u64); st.set_gpr(1, r[2] as u64); st.set_gpr(2, r[3] as u64);
            advance(st);
            Flow::Resume
        }
        xc::HLT => {
            advance(st);
            if apic::on(vm) { st.halted = true; return Flow::Resume; }
            unsafe { set_exit(run, kx::KVM_EXIT_HLT); }
            Flow::User(0)
        }
        xc::IOIO => handle_io(vm, v, st, run, i1, i2),
        xc::MSR => {
            let idx = st.gpr(1) as u32;
            if i1 & 1 == 0 {
                match st.msr_read(vm, idx, false) {
                    Ok(x) => { st.set_gpr(0, x & 0xffff_ffff); st.set_gpr(2, x >> 32); advance(st); }
                    Err(()) => msr_gp(st, idx, false),
                }
            } else {
                let val = (st.gpr(2) << 32) | (st.gpr(0) & 0xffff_ffff);
                match st.msr_write(vm, idx, val, false) { Ok(()) => advance(st), Err(()) => msr_gp(st, idx, true) }
            }
            Flow::Resume
        }
        xc::NPF => match smm::space(vm, v.id).npf(Some(v), i1, i2) {
            Ok(()) => Flow::Resume,
            Err(memslot::FaultErr::NoSlot) | Err(memslot::FaultErr::ReadOnly) => emulate(vm, v, st, run),
            Err(_) => internal_error(run, SUBERR_EMULATION, &[code, i1, i2, 0xbad]),
        },
        xc::VINTR => {
            let c = &mut st.vmcb().control;
            c.int_ctl &= !(int_ctl::V_IRQ | int_ctl::V_IGN_TPR);
            c.intercepts[vmcb::W3] &= !w3::VINTR;
            if unsafe { (*run).request_interrupt_window } != 0 && st.irq_pending.is_none() {
                unsafe { set_exit(run, kx::KVM_EXIT_IRQ_WINDOW_OPEN); }
                return Flow::User(0);
            }
            Flow::Resume
        }
        xc::IRET => { st.nmi_masked = false; st.vmcb().control.intercepts[vmcb::W3] &= !w3::IRET; Flow::Resume }
        xc::XSETBV => {
            let val = (st.gpr(2) << 32) | (st.gpr(0) & 0xffff_ffff);
            // The intercept comes before the CPL check.
            if st.vmcb().save.cpl != 0 || st.gpr(1) as u32 != 0 || !::kvm::x86::cpuid::xcr0_valid(val, host_xcr0()) {
                st.queue_exception(13, Some(0));
            } else {
                st.xcr0 = val;
                if st.hw.0.xcr0 != 0 { st.hw.0.xcr0 = val; }
                advance(st);
            }
            Flow::Resume
        }
        xc::SHUTDOWN => Flow::User(shutdown(vm, st, run)),
        // Only intercepted with SMM on. Outside of it the instruction does not exist.
        xc::RSM => {
            if !st.smm { st.queue_exception(6, None); return Flow::Resume; }
            if smm::leave(vm, v, st) { Flow::Resume } else { Flow::User(shutdown(vm, st, run)) }
        }
        xc::VMMCALL => { st.set_gpr(0, 0u64.wrapping_sub(KVM_ENOSYS)); advance(st); Flow::Resume }
        xc::PAUSE => {
            advance(st);
            if kenv::x86::caps().map_or(false, |k| k.pause_filter) { st.vmcb().control.pause_filter_count = PAUSE_FILTER_COUNT; }
            kenv::yield_now("kvm_pause");
            Flow::Resume
        }
        xc::WBINVD | xc::INVD => { advance(st); Flow::Resume }
        xc::MONITOR | xc::MWAIT | xc::VMRUN | xc::VMLOAD | xc::VMSAVE | xc::STGI | xc::CLGI | xc::SKINIT | xc::RDPRU | xc::INVLPGA => {
            st.queue_exception(6, None);
            Flow::Resume
        }
        // A debug register access: let the guest do it itself for one entry.
        0x20..=0x3f => { st.dr_open = true; Flow::Resume }
        // The PMU is the host's (the guest has none); INVLPGA is an SVM instruction, and SVM is hidden.
        xc::RDPMC => { st.queue_exception(13, Some(0)); Flow::Resume }
        0x41 => { st.queue_exception(1, None); Flow::Resume }          // #DB: reflect
        0x51 => { st.queue_exception(17, Some(0)); Flow::Resume }      // #AC: reflect
        xc::INVALID => {
            if st.invalid_logged < 4 {
                st.invalid_logged += 1;
                let chk = *st.vmcb();
                serial_print_str(&alloc::format!("[KVM] VMEXIT_INVALID: {:?}\n", vmcb::check(&chk, st.maxphys() as u32, 8)));
            }
            unsafe { exit_u64(run, 0, 0xffff_ffff); exit_u32(run, 8, kenv::cpu_id() as u32); set_exit(run, kx::KVM_EXIT_FAIL_ENTRY); }
            Flow::User(0)
        }
        _ => internal_error(run, SUBERR_EMULATION, &[code, i1, i2, st.vmcb().save.rip]),
    }
}

fn shutdown(vm: &Arc<Vm>, st: &mut XState, run: *mut KvmRun) -> isize {
    smm::reset(vm, st);
    unsafe { set_exit(run, kx::KVM_EXIT_SHUTDOWN); }
    0
}

fn msr_gp(st: &mut XState, idx: u32, write: bool) {
    if st.unknown_msr_logged < 8 {
        st.unknown_msr_logged += 1;
        serial_print_str(&alloc::format!("[KVM] unhandled MSR {} {:#x} -> #GP\n", if write { "write" } else { "read" }, idx));
    }
    st.queue_exception(13, Some(0));
}

fn handle_io(vm: &Arc<Vm>, v: &Arc<Vcpu>, st: &mut XState, run: *mut KvmRun, i1: u64, i2: u64) -> Flow {
    let is_in = i1 & 1 != 0;
    let string = i1 & (1 << 2) != 0;
    let port = (i1 >> 16) as u16;
    let size: u8 = if i1 & 0x10 != 0 { 1 } else if i1 & 0x20 != 0 { 2 } else { 4 };
    if string { return emulate(vm, v, st, run); }
    if !is_in && vm.try_ioeventfd_bus(true, port as u64, size as u32, st.gpr(0) & (u64::MAX >> (64 - 8 * size as u32))) { st.vmcb().save.rip = i2; return Flow::Resume; }
    if let Some(d) = apic::pio(vm, v.id as usize, port, size, !is_in, st.gpr(0)) {
        if is_in { set_in_data(st, size, d); }
        st.vmcb().save.rip = i2;
        st.vmcb().control.int_state &= !1; // the instruction is done
        return Flow::Resume;
    }
    st.vmcb().save.rip = i2;
    unsafe {
        if !is_in {
            let b = (st.gpr(0) as u32).to_le_bytes();
            core::ptr::copy_nonoverlapping(b.as_ptr(), pio_page(v), 4);
        } else { st.pending = Pending::PioIn { size }; }
        exit_u8(run, 0, if is_in { KVM_EXIT_IO_IN } else { KVM_EXIT_IO_OUT });
        exit_u8(run, 1, size);
        exit_u16(run, 2, port);
        exit_u32(run, 4, 1);
        exit_u64(run, 8, PIO_OFF);
        set_exit(run, kx::KVM_EXIT_IO);
    }
    Flow::User(0)
}

/// MMIO and string PIO: decode the instruction (assist bytes or a guest-walker fetch) and emulate it.
fn emulate(vm: &Arc<Vm>, v: &Arc<Vcpu>, st: &mut XState, run: *mut KvmRun) -> Flow {
    let regs = st.emul_regs();
    let cfg = st.walk_cfg(st.maxphys());
    let mut mem = VmMem { vm: smm::space(vm, v.id), v };
    let assist: Option<[u8; 15]> = {
        let c = &st.vmcb().control;
        if c.insn_len > 0 && c.insn_len <= 15 && kenv::x86::caps().map_or(false, |c| c.decode_assists) { Some(c.insn_bytes) } else { None }
    };
    let n = st.vmcb().control.insn_len as usize;
    let mut em = match emul::fetch_decode(&mut mem, &cfg, &regs, assist.as_ref().map(|a| &a[..n.min(15)])) {
        Ok(e) => e,
        Err(emul::FetchErr::Exc(x)) => {
            if x.vector == 14 { st.vmcb().save.cr2 = x.cr2; }
            st.queue_exception(x.vector, if x.has_err { Some(x.err) } else { None });
            return Flow::Resume;
        }
        Err(e) => {
            let rip = st.vmcb().save.rip;
            if st.emul_logged < 8 {
                st.emul_logged += 1;
                serial_print_str(&alloc::format!("[KVM] emulation failed at rip {:#x}: {:?}\n", rip, e));
            }
            return internal_error(run, SUBERR_EMULATION, &[rip, 1]);
        }
    };
    let mut regs = regs;
    let isio = |gpa: u64| is_mmio(smm::space(vm, v.id), gpa);
    let mut env = WalkEnv { mem: &mut mem, cfg, is_mmio: &isio };
    // Restart (a batch of a long REP is done) goes back into the guest, not round here.
    let o = em.run(&mut regs, &mut env);
    finish_emul(vm, st, run, v, em, regs, o)
}

/// Kick: wake a blocked vCPU, or knock a running one out of the guest (IPI vector 0xFC).
pub fn kick(v: &Arc<Vcpu>) {
    v.req.fetch_or(1, Ordering::SeqCst);
    if v.in_guest.load(Ordering::SeqCst) { kenv::x86::kick(v.guest_cpu.load(Ordering::Relaxed)); }
    kenv::wake_poll_tagged(v.wait_tag);
}
pub fn kick_cpu(cpu: usize) { kenv::x86::kick(cpu); }
