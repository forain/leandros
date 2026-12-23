//! Guest time (svm.md lane 11): TSC offset sync, TSC_ADJUST, the kvmclock masterclock, the wall clock, KVM_GET/SET_CLOCK and
//! KVM_KVMCLOCK_CTRL. No TSC scaling (TSC_RATIO #GPs under nesting): the guest TSC runs at the host rate, offset only.
//!
//! The masterclock is `kvm::x86::pvclock::Master`: a linear host-TSC -> nanosecond base of our own (not `monotonic_ns`), so
//! every vCPU's record derives from the same line and a record published at any time agrees with every other one. The
//! records carry PVCLOCK_TSC_STABLE_BIT: the offsets are synchronised (`TscSync`), the host TSC is one clock.
//!
//! Where the host's TSCs are not one clock (no invariant TSC, no pvclock alignment) the time comes from the host's monotonic
//! clock instead, each record is good on the host CPU it was made on, and the stable flags are not set (Linux: no masterclock).
use super::ioctl::host_tsc_khz;
use super::run::VmMem;
use super::state::*;
use super::*;
use ::kvm::x86::abi::KvmClockData;
use ::kvm::x86::msr;
use ::kvm::x86::pvclock::*;
use ::kvm::x86::walk::GuestPhys;

/// VM-wide clock state (`VmArch::time`).
pub struct VmTime {
    pub master: Master,
    pub sync: TscSync,
    /// The host's TSCs are one clock: `master` counts. Otherwise `mono` does.
    pub stable: bool,
    pub mono: MonoBase,
}

impl VmTime {
    pub fn new() -> VmTime {
        // The guest TSC reads 0 here and kvmclock reads 0 here, on every vCPU.
        VmTime { master: Master { tsc0: rdtsc(), ns0: 0, khz: host_tsc_khz() }, sync: TscSync::default(),
                 stable: kenv::x86::tsc_coherent(), mono: MonoBase { mono0: kenv::monotonic_ns() } }
    }
    /// The clock as a TSC line for this CPU, at host TSC `now`.
    fn line(&self, now: u64) -> Master {
        if self.stable { self.master } else { self.mono.line(now, kenv::monotonic_ns(), self.master.khz) }
    }
}

/// KVM_CLOCK_* flags of `struct kvm_clock_data`.
pub const KVM_CLOCK_TSC_STABLE: u32 = 2;
pub const KVM_CLOCK_REALTIME: u32 = 4;
pub const KVM_CLOCK_HOST_TSC: u32 = 8;

/// A new vCPU: guest TSC 0 at VM creation, the same offset on every vCPU of the VM (synchronised).
pub fn init_vcpu(vm: &Vm, st: &mut XState) {
    let t = vm.arch.time.lock();
    st.vmcb().control.tsc_offset = 0u64.wrapping_sub(t.master.tsc0);
    st.tsc_adjust = 0;
    st.pv_gen = vm.arch.time_gen.load(Ordering::Relaxed);
}

/// WRMSR / KVM_SET_MSRS of IA32_TSC. Writes that agree with the previous write of any vCPU within a second share its offset.
pub fn tsc_write(vm: &Vm, st: &mut XState, val: u64, host: bool) {
    let now = kenv::monotonic_ns();
    let host_tsc = rdtsc();
    let khz = host_tsc_khz();
    let (off, _) = vm.arch.time.lock().sync.write(val, now, host_tsc, khz);
    let old = st.vmcb().control.tsc_offset;
    st.vmcb().control.tsc_offset = off;
    // A guest write moves TSC_ADJUST by the same amount; userspace restoring state sets TSC_ADJUST itself.
    if !host { st.tsc_adjust = st.tsc_adjust.wrapping_add(off.wrapping_sub(old)); }
    st.pv_dirty = true;
}

/// WRMSR / KVM_SET_MSRS of IA32_TSC_ADJUST: a guest write adds the difference to the offset (the TSC moves), a host write
/// only restores the value.
pub fn tsc_adjust_write(st: &mut XState, val: u64, host: bool) {
    if !host {
        let c = &mut st.vmcb().control;
        c.tsc_offset = c.tsc_offset.wrapping_add(val.wrapping_sub(st.tsc_adjust));
        st.pv_dirty = true;
    }
    st.tsc_adjust = val;
}

/// MSR_KVM_SYSTEM_TIME(_NEW) and MSR_KVM_WALL_CLOCK(_NEW). The records are written on the next entry (`pv_update`).
pub fn pv_msr_write(st: &mut XState, idx: u32, val: u64) {
    match idx {
        msr::MSR_KVM_WALL_CLOCK | msr::MSR_KVM_WALL_CLOCK_NEW => { st.wall_gpa = val; st.wall_dirty = true; }
        _ => {
            // A record must lie within one page; one that does not leaves the clock disabled.
            let gpa = val & !1;
            st.pv_time = if val & 1 != 0 && (gpa & 0xfff) as usize + TIME_INFO_SIZE <= 4096 { val } else { gpa };
            st.pv_dirty = true;
        }
    }
}

/// Publish the pvclock records that changed (called before every entry, on the vCPU's own thread, VMM address space).
pub fn pv_update(vm: &Arc<Vm>, v: &Vcpu, st: &mut XState) {
    // Writing the record may fault and come back on another CPU: then once more, for that one.
    loop {
        publish(vm, v, st);
        if st.pv_time & 1 == 0 || st.pv_cpu == unsafe { kenv::cpu_id() } { return; }
    }
}

fn publish(vm: &Arc<Vm>, v: &Vcpu, st: &mut XState) {
    if st.wall_dirty {
        st.wall_dirty = false;
        write_wall_clock(vm, v, st);
    }
    if st.pv_time & 1 == 0 { st.pv_dirty = false; return; }
    let gen = vm.arch.time_gen.load(Ordering::Acquire);
    let now = rdtsc();
    let khz = host_tsc_khz() as u64;
    // Refresh about every 2 s of TSC too: the record is exact to 2^-31 per tick, a fresh base keeps that error tiny.
    let stale = now.wrapping_sub(st.pv_stamp) > khz * 2000;
    let cpu = unsafe { kenv::cpu_id() };
    let moved = st.pv_cpu != cpu;
    if !st.pv_dirty && st.pv_gen == gen && !stale && !moved { return; }
    let (master, stable) = { let t = vm.arch.time.lock(); (t.line(now), t.stable) };
    st.pv_cpu = cpu;
    // With one TSC for all CPUs the record is as good here as it was there.
    if stable && !st.pv_dirty && st.pv_gen == gen && !stale { return; }
    let mut flags = if stable { PVCLOCK_TSC_STABLE_BIT } else { 0 };
    let off = st.vmcb().control.tsc_offset;
    let begun = version_begin(st.pv_ver);
    let gpa = st.pv_time & !1;
    let mut mem = VmMem { vm, v };
    // The guest clears PVCLOCK_GUEST_STOPPED once it has seen it (as on Linux): a record that replaces one it hasn't read
    // yet, because the vCPU changed CPU, must carry it again.
    let mut old = [0u8; 1];
    if st.guest_stopped || (mem.read(gpa + OFF_FLAGS as u64, &mut old) && old[0] & PVCLOCK_GUEST_STOPPED != 0) { flags |= PVCLOCK_GUEST_STOPPED; }
    // Until the record is complete it stays due: a failed write is tried again on the next entry.
    st.pv_dirty = true;
    let Some(rec) = master.record(now, off, flags, begun) else { return };
    // Odd version + body, then the even version: a reader that raced with this retries.
    if !mem.write(gpa, &rec.to_bytes()) { return; }
    let end = version_end(begun);
    if !mem.write(gpa, &end.to_le_bytes()) { return; }
    st.pv_ver = end;
    st.pv_stamp = now;
    st.pv_gen = gen;
    st.pv_dirty = false;
    st.guest_stopped = false;
}

/// pvclock_wall_clock: the real time at kvmclock = 0 (boot time of the guest clock), under the odd/even version protocol.
fn write_wall_clock(vm: &Arc<Vm>, v: &Vcpu, st: &mut XState) {
    let gpa = st.wall_gpa;
    if gpa == 0 || (gpa & 0xfff) as usize + WALL_CLOCK_SIZE > 4096 { return; }
    let boot = { let now = rdtsc(); kenv::realtime_ns().wrapping_sub(vm.arch.time.lock().line(now).ns_at(now)) };
    let mut mem = VmMem { vm, v };
    let mut vb = [0u8; 4];
    let ver = if mem.read(gpa, &mut vb) { u32::from_le_bytes(vb) } else { 0 };
    let begun = version_begin(ver);
    if !mem.write(gpa, &wall_clock_bytes(begun, (boot / 1_000_000_000) as u32, (boot % 1_000_000_000) as u32)) { return; }
    let _ = mem.write(gpa, &version_end(begun).to_le_bytes());
}

/// KVM_GET_CLOCK.
pub fn get_clock(vm: &Vm) -> KvmClockData {
    let host_tsc = rdtsc();
    let (ns, stable) = { let t = vm.arch.time.lock(); (t.line(host_tsc).ns_at(host_tsc), t.stable) };
    // As on Linux, the real time and the host TSC go only with a clock that is tied to the TSC.
    if !stable { return KvmClockData { clock: ns, flags: 0, pad0: 0, realtime: 0, host_tsc: 0, pad: [0; 4] }; }
    KvmClockData { clock: ns, flags: KVM_CLOCK_TSC_STABLE | KVM_CLOCK_REALTIME | KVM_CLOCK_HOST_TSC, pad0: 0,
                   realtime: kenv::realtime_ns(), host_tsc, pad: [0; 4] }
}

/// KVM_SET_CLOCK: the clock reads `c.clock` now; every vCPU republishes on its next entry.
pub fn set_clock(vm: &Vm, c: &KvmClockData) -> isize {
    if c.flags & !(KVM_CLOCK_TSC_STABLE | KVM_CLOCK_REALTIME | KVM_CLOCK_HOST_TSC) != 0 { return -EINVAL; }
    {
        let mut t = vm.arch.time.lock();
        t.master.set(c.clock, rdtsc());
        t.mono.set(c.clock, kenv::monotonic_ns());
    }
    vm.arch.time_gen.fetch_add(1, Ordering::AcqRel);
    0
}

/// KVM_KVMCLOCK_CTRL: the guest was paused by the host; its next record carries PVCLOCK_GUEST_STOPPED. EINVAL while the guest
/// has not enabled kvmclock.
pub fn kvmclock_ctrl(st: &mut XState) -> isize {
    if st.pv_time & 1 == 0 { return -EINVAL; }
    st.guest_stopped = true;
    st.pv_dirty = true;
    0
}
