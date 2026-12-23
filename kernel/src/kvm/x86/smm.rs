//! System management mode (`kvm.smm=on`): SMI entry, RSM, and the second guest address space (KVM_CAP_MULTI_ADDRESS_SPACE),
//! in which only a vCPU in SMM lives. The VMM puts the SMRAM there and keeps it out of the normal one.
//!
//! That address space is a [`Vm`] of its own behind the VM (`VmArch::smm`): slots, nested tables, dirty log and flush protocol
//! are the same code, and the hook that follows the VMM's memory finds it in the list like any other. It has no fd, no
//! interrupt controllers and no vCPUs; its `vcpus` table names those of the VM, for the kicks of a flush.
use super::state::*;
use super::*;
use ::kvm::x86::smm::{self, State, AREA, SIZE};
use ::kvm::x86::vmcb;
use ::kvm::x86::walk::GuestPhys;

static ON: AtomicBool = AtomicBool::new(false);
/// `kvm.smm=on|off` (default off).
pub fn on() -> bool { ON.load(Ordering::Relaxed) }
pub(super) fn knob() {
    if !opt_on("kvm.smm=") { return; }
    ON.store(true, Ordering::Relaxed);
    serial_print_str("[KVM] kvm.smm=on: guests have system management mode\n");
}

/// The address space vCPU `id` runs in now.
pub fn space(vm: &Arc<Vm>, id: u32) -> &Arc<Vm> {
    match &vm.arch.smm { Some(s) if vm.arch.in_smm[id as usize].load(Ordering::Relaxed) => s, _ => vm }
}

/// Move the vCPU to the address space of SMM, or back. Its next entry starts with an empty TLB: both have the same ASID.
/// Only the holder of the vCPU's `RunLock` does this.
pub fn switch(vm: &Arc<Vm>, st: &mut XState, smm: bool) {
    let smm = smm && vm.arch.smm.is_some();
    vm.arch.in_smm[st.id as usize].store(smm, Ordering::Relaxed);
    st.smm = smm;
    let root = space(vm, st.id).s2.lock().root_pa();
    st.vmcb().control.nested_cr3 = root;
    st.hw.0.flush = true;
}

/// INIT and shutdown: the state after a reset, in the normal address space. SMBASE stays.
pub fn reset(vm: &Arc<Vm>, st: &mut XState) {
    let root = vm.s2.lock().root_pa();
    st.reset_vmcb(root);
    switch(vm, st, false);
}

fn state(st: &XState) -> State {
    let v = st.vmcb();
    let s = &v.save;
    State {
        gpr: core::array::from_fn(|i| st.gpr(i)), rip: s.rip, rflags: s.rflags, dr6: s.dr6, dr7: s.dr7, cr0: s.cr0, cr3: s.cr3, cr4: s.cr4,
        efer: st.efer, seg: [s.es, s.cs, s.ss, s.ds, s.fs, s.gs], gdtr: s.gdtr, ldtr: s.ldtr, idtr: s.idtr, tr: s.tr, cpl: s.cpl,
        smbase: st.smbase, shadow: v.control.int_state & 1 != 0,
    }
}
fn set_state(st: &mut XState, n: &State) {
    for (i, r) in n.gpr.iter().enumerate() { st.set_gpr(i, *r); }
    let v = st.vmcb();
    let s = &mut v.save;
    (s.rip, s.rflags, s.dr6, s.dr7) = (n.rip, n.rflags, n.dr6, n.dr7);
    (s.cr0, s.cr3, s.cr4, s.efer) = (n.cr0, n.cr3, n.cr4, n.efer | vmcb::EFER_SVME);
    [s.es, s.cs, s.ss, s.ds, s.fs, s.gs] = n.seg;
    (s.gdtr, s.ldtr, s.idtr, s.tr, s.cpl) = (n.gdtr, n.ldtr, n.idtr, n.tr, n.cpl);
    v.control.int_state = (v.control.int_state & !1) | n.shadow as u32;
    st.efer = n.efer;
    st.smbase = n.smbase;
    st.hw.0.flush = true;
}

/// Pieces of the save area at `smbase`, each inside one page: (guest address, offset in the area, length).
fn pieces(smbase: u32) -> impl Iterator<Item = (u64, usize, usize)> {
    let base = smbase as u64 + AREA;
    let mut at = 0;
    core::iter::from_fn(move || {
        if at == SIZE { return None; }
        let gpa = base + at as u64;
        let n = (SIZE - at).min(0x1000 - (gpa & 0xfff) as usize);
        at += n;
        Some((gpa, at - n, n))
    })
}

/// Take the pending SMI: nothing may be under injection. False: the save area is not writable memory, which is a shutdown.
pub fn enter(vm: &Arc<Vm>, v: &Vcpu, st: &mut XState) -> bool {
    st.smi_pending = false;
    let old = state(st);
    let area = smm::save(&old, st.nmi_masked);
    switch(vm, st, true);
    let mut mem = run::VmMem { vm: space(vm, st.id), v };
    if !pieces(old.smbase).all(|(gpa, o, n)| mem.write(gpa, &area[o..o + n])) { return false; }
    set_state(st, &smm::enter(&old));
    st.smm_in_nmi = st.nmi_masked;
    st.nmi_masked = true;
    st.halted = false;
    true
}

/// RSM in SMM. False: a shutdown, because the save area cannot be read or describes no CPU state.
pub fn leave(vm: &Arc<Vm>, v: &Vcpu, st: &mut XState) -> bool {
    let mut area = [0u8; SIZE];
    let mut mem = run::VmMem { vm: space(vm, st.id), v };
    if !pieces(st.smbase).all(|(gpa, o, n)| mem.read(gpa, &mut area[o..o + n])) { return false; }
    let Some(n) = smm::load(&area, st.maxphys()) else { return false };
    switch(vm, st, false);
    set_state(st, &n);
    st.nmi_masked = st.smm_in_nmi;
    st.smm_in_nmi = false;
    true
}
