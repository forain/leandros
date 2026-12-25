//! Guest time (svm.md lane 11): TSC offset sync, TSC_ADJUST, the kvmclock masterclock, the wall clock, KVM_GET/SET_CLOCK and
//! KVM_KVMCLOCK_CTRL. The guest TSC is the host's plus an offset; KVM_SET_TSC_KHZ gives it another rate where the CPU has
//! TSC_RATIO and `kvm.tsc_scaling=on` is given.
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

static SCALING: AtomicBool = AtomicBool::new(false);
/// `kvm.tsc_scaling=on|off` (default off), and the CPU has TSC_RATIO.
pub fn scaling() -> bool { SCALING.load(Ordering::Relaxed) && kenv::x86::caps().map_or(false, |c| c.tsc_rate) }
pub(super) fn knob() {
    if !opt_on("kvm.tsc_scaling=") { return; }
    SCALING.store(true, Ordering::Relaxed);
    serial_print_str(if scaling() { "[KVM] kvm.tsc_scaling=on: guest TSCs may have a rate of their own\n" }
                     else { "[KVM] kvm.tsc_scaling=on, but the CPU has no usable TSC_RATIO\n" });
}

/// VM-wide clock state (`VmArch::time`).
pub struct VmTime {
    pub master: Master,
    pub sync: TscSync,
    /// The host's TSCs are one clock: `master` counts. Otherwise `mono` does.
    pub stable: bool,
    pub mono: MonoBase,
    /// Host TSC when the VM was made: there every guest TSC is 0, whatever its rate.
    born: u64,
    /// TSC rate of each vCPU, 0 = not there. The guest may take all TSCs for one clock only while they are the same.
    khz: [u32; KVM_MAX_VCPUS as usize],
    /// TSC offset of each vCPU (valid where `khz` is not 0). The stable flag needs all of them equal: the guest reads one TSC.
    off: [u64; KVM_MAX_VCPUS as usize],
}

impl VmTime {
    pub fn new() -> VmTime {
        // The guest TSC reads 0 here and kvmclock reads 0 here, on every vCPU.
        let khz = host_tsc_khz();
        let born = rdtsc();
        VmTime { master: Master { tsc0: born, ns0: 0, khz }, sync: TscSync::default(),
                 stable: kenv::x86::tsc_coherent(), mono: MonoBase { mono0: kenv::monotonic_ns() }, born, khz: [0; KVM_MAX_VCPUS as usize], off: [0; KVM_MAX_VCPUS as usize] }
    }
    fn one_rate(&self) -> bool {
        one_clock(&self.khz, &self.off)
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
    let khz = host_tsc_khz();
    let mut t = vm.arch.time.lock();
    st.vmcb().control.tsc_offset = 0u64.wrapping_sub(t.born);
    note_rate(vm, &mut t, st.id, khz, st.vmcb().control.tsc_offset);
    st.tsc_adjust = 0;
    st.pv_gen = vm.arch.time_gen.load(Ordering::Relaxed);
}

/// vCPU `id` runs at `khz` with TSC offset `off` now. When that changes whether the TSCs are one clock (same rate and same
/// offset on every vCPU, as Linux's matched TSCs), every vCPU publishes its record again.
fn note_rate(vm: &Vm, t: &mut VmTime, id: u32, khz: u32, off: u64) {
    let was = t.one_rate();
    if let Some(k) = t.khz.get_mut(id as usize) { *k = khz; }
    if let Some(o) = t.off.get_mut(id as usize) { *o = off; }
    if t.one_rate() != was { vm.arch.time_gen.fetch_add(1, Ordering::AcqRel); }
}

/// KVM_SET_TSC_KHZ. Within 250 ppm of the host's rate the guest TSC just runs at that one, and kvmclock is computed from the
/// real rate, so it stays exact. Any other rate needs `scaling()`. 0 is the host's rate, as on Linux. The guest TSC then counts from the birth of the VM at the new
/// rate, so vCPUs that get the same one stay in step; a VMM that wants a value writes the TSC afterwards.
pub fn set_khz(vm: &Vm, st: &mut XState, want: u32) -> isize {
    let host = host_tsc_khz();
    let want = if want == 0 { host } else { want };
    let ratio = if tsc_khz_ok(want, host) { 0 }
        else if !scaling() { return -EINVAL; }
        else { match tsc_ratio(want, host) { Some(r) => r, None => return -EINVAL } };
    let mut t = vm.arch.time.lock();
    let there = st.guest_tsc(t.born);
    st.tsc_khz = want;
    st.hw.0.tsc_ratio = ratio;
    st.vmcb().control.tsc_offset = there.wrapping_sub(st.scaled_tsc(t.born));
    st.pv_dirty = true;
    note_rate(vm, &mut t, st.id, st.rate_khz(), st.vmcb().control.tsc_offset);
    0
}

/// WRMSR / KVM_SET_MSRS of IA32_TSC. Writes that agree with the previous write of any vCPU within a second share its offset.
pub fn tsc_write(vm: &Vm, st: &mut XState, val: u64, host: bool) {
    let now = kenv::monotonic_ns();
    let host_tsc = st.scaled_tsc(rdtsc());
    let khz = st.rate_khz();
    let mut t = vm.arch.time.lock();
    let (off, _) = t.sync.write(val, now, host_tsc, khz);
    let old = st.vmcb().control.tsc_offset;
    st.vmcb().control.tsc_offset = off;
    note_rate(vm, &mut t, st.id, khz, off);
    drop(t);
    // A guest write moves TSC_ADJUST by the same amount; userspace restoring state sets TSC_ADJUST itself.
    if !host { st.tsc_adjust = st.tsc_adjust.wrapping_add(off.wrapping_sub(old)); }
    st.pv_dirty = true;
}

/// WRMSR / KVM_SET_MSRS of IA32_TSC_ADJUST: a guest write adds the difference to the offset (the TSC moves), a host write
/// only restores the value.
pub fn tsc_adjust_write(vm: &Vm, st: &mut XState, val: u64, host: bool) {
    if !host {
        let c = &mut st.vmcb().control;
        c.tsc_offset = c.tsc_offset.wrapping_add(val.wrapping_sub(st.tsc_adjust));
        let off = c.tsc_offset;
        st.pv_dirty = true;
        let mut t = vm.arch.time.lock();
        note_rate(vm, &mut t, st.id, st.rate_khz(), off);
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
    let (master, stable, one) = { let t = vm.arch.time.lock(); (t.line(now), t.stable, t.one_rate()) };
    st.pv_cpu = cpu;
    // With one TSC for all CPUs the record is as good here as it was there.
    if stable && !st.pv_dirty && st.pv_gen == gen && !stale { return; }
    let mut flags = if stable && one { PVCLOCK_TSC_STABLE_BIT } else { 0 };
    let begun = version_begin(st.pv_ver);
    let gpa = st.pv_time & !1;
    let mut mem = VmMem { vm, v };
    // The guest clears PVCLOCK_GUEST_STOPPED once it has seen it (as on Linux): a record that replaces one it hasn't read
    // yet, because the vCPU changed CPU, must carry it again.
    let mut old = [0u8; 1];
    if st.guest_stopped || (mem.read(gpa + OFF_FLAGS as u64, &mut old) && old[0] & PVCLOCK_GUEST_STOPPED != 0) { flags |= PVCLOCK_GUEST_STOPPED; }
    // Until the record is complete it stays due: a failed write is tried again on the next entry.
    st.pv_dirty = true;
    let Some(rec) = master.record_scaled(now, st.guest_tsc(now), st.rate_khz(), flags, begun) else { return };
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
