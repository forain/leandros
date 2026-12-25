//! KVM paravirtual clock (kvmclock) math and wire layout, plus the TSC offset-sync rule (svm.md lane 11).
//!
//! Layout and the version protocol come from the Linux KVM pvclock ABI (Documentation/virt/kvm/x86/msr.rst,
//! `struct pvclock_vcpu_time_info`, `struct pvclock_wall_clock`); the scaling is written from the formula the guest
//! evaluates: `ns = system_time + (((tsc - tsc_timestamp) << shift) * tsc_to_system_mul) >> 32` (shift < 0 shifts right).
//! No code is taken from Linux. Everything here is integer arithmetic on u128, host-tested.

/// `struct pvclock_vcpu_time_info`, 32 bytes, little endian on the wire.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PvClockTimeInfo {
    pub version: u32,
    pub tsc_timestamp: u64,
    pub system_time: u64,
    pub tsc_to_system_mul: u32,
    pub tsc_shift: i8,
    pub flags: u8,
}

pub const TIME_INFO_SIZE: usize = 32;
pub const WALL_CLOCK_SIZE: usize = 12;
/// flags bit 0: the guest may use the TSC of every vCPU as one clock (masterclock, offsets synchronised).
pub const PVCLOCK_TSC_STABLE_BIT: u8 = 1;
/// flags bit 1: the guest was paused (KVM_KVMCLOCK_CTRL); the guest clears it after taking note.
pub const PVCLOCK_GUEST_STOPPED: u8 = 2;

pub const OFF_VERSION: usize = 0;
pub const OFF_TSC_TIMESTAMP: usize = 8;
pub const OFF_SYSTEM_TIME: usize = 16;
pub const OFF_MUL: usize = 24;
pub const OFF_SHIFT: usize = 28;
pub const OFF_FLAGS: usize = 29;

impl PvClockTimeInfo {
    pub fn to_bytes(&self) -> [u8; TIME_INFO_SIZE] {
        let mut b = [0u8; TIME_INFO_SIZE];
        b[OFF_VERSION..OFF_VERSION + 4].copy_from_slice(&self.version.to_le_bytes());
        b[OFF_TSC_TIMESTAMP..OFF_TSC_TIMESTAMP + 8].copy_from_slice(&self.tsc_timestamp.to_le_bytes());
        b[OFF_SYSTEM_TIME..OFF_SYSTEM_TIME + 8].copy_from_slice(&self.system_time.to_le_bytes());
        b[OFF_MUL..OFF_MUL + 4].copy_from_slice(&self.tsc_to_system_mul.to_le_bytes());
        b[OFF_SHIFT] = self.tsc_shift as u8;
        b[OFF_FLAGS] = self.flags;
        b
    }
    pub fn from_bytes(b: &[u8; TIME_INFO_SIZE]) -> Self {
        PvClockTimeInfo {
            version: u32::from_le_bytes(b[0..4].try_into().unwrap()),
            tsc_timestamp: u64::from_le_bytes(b[8..16].try_into().unwrap()),
            system_time: u64::from_le_bytes(b[16..24].try_into().unwrap()),
            tsc_to_system_mul: u32::from_le_bytes(b[24..28].try_into().unwrap()),
            tsc_shift: b[28] as i8,
            flags: b[29],
        }
    }
    /// What the guest computes from this record at guest TSC `tsc` (the reader side of the ABI).
    pub fn read_ns(&self, tsc: u64) -> u64 {
        self.system_time.wrapping_add(scale_delta(tsc.wrapping_sub(self.tsc_timestamp), self.tsc_to_system_mul, self.tsc_shift))
    }
}

/// `struct pvclock_wall_clock`: version, sec, nsec (12 bytes). The wall time is the real time at kvmclock = 0.
pub fn wall_clock_bytes(version: u32, sec: u32, nsec: u32) -> [u8; WALL_CLOCK_SIZE] {
    let mut b = [0u8; WALL_CLOCK_SIZE];
    b[0..4].copy_from_slice(&version.to_le_bytes());
    b[4..8].copy_from_slice(&sec.to_le_bytes());
    b[8..12].copy_from_slice(&nsec.to_le_bytes());
    b
}

/// Version published before the body is rewritten: odd = update in progress (a guest reader retries).
pub fn version_begin(v: u32) -> u32 { if v & 1 == 0 { v.wrapping_add(1) } else { v.wrapping_add(2) } }
/// Version published after the body is complete: even, and different from what a reader saw before the update.
pub fn version_end(begun: u32) -> u32 { begun.wrapping_add(1) }

/// (mul, shift) with `mul` normalised to [2^31, 2^32) such that `(delta << shift) * mul >> 32` = delta * 10^6 / khz
/// (the nanoseconds of `delta` TSC ticks at `khz`). None for khz = 0.
pub fn scale_for_khz(khz: u32) -> Option<(u32, i8)> {
    if khz == 0 { return None; }
    // mul = 10^6 * 2^(32 - shift) / khz; walk the shift until mul has its top bit at bit 31.
    let mut shift: i32 = -32;
    while shift <= 32 {
        let e = 32 - shift;
        let num: u128 = 1_000_000u128 << e.max(0) as u32;
        let num = if e < 0 { 1_000_000u128 >> (-e) as u32 } else { num };
        let m = num / khz as u128;
        if m >= 1 << 31 && m < 1 << 32 { return Some((m as u32, shift as i8)); }
        shift += 1;
    }
    None
}

/// The guest's evaluation of a TSC delta.
pub fn scale_delta(delta: u64, mul: u32, shift: i8) -> u64 {
    let d = delta as u128;
    let d = if shift >= 0 { d << shift as u32 } else { d >> (-(shift as i32)) as u32 };
    ((d * mul as u128) >> 32) as u64
}

/// Exact nanoseconds of `delta` ticks at `khz` (what the masterclock holds; the pvclock record approximates it to 2^-31).
pub fn ticks_to_ns(delta: u64, khz: u32) -> u64 {
    if khz == 0 { return 0; }
    ((delta as u128 * 1_000_000) / khz as u128) as u64
}

/// The VM-wide clock where the host's TSCs are not one clock: nanoseconds of the host's monotonic clock.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MonoBase { pub mono0: u64 }

impl MonoBase {
    pub fn set(&mut self, ns: u64, mono: u64) { self.mono0 = mono.wrapping_sub(ns); }
    /// A TSC line that is good on this CPU, from now on: `host_tsc` and `mono` are read together on it.
    pub fn line(&self, host_tsc: u64, mono: u64, khz: u32) -> Master { Master { tsc0: host_tsc, ns0: mono.wrapping_sub(self.mono0), khz } }
}

/// The VM-wide clock: a linear TSC to nanosecond base. `kvmclock(tsc) = ns0 + ticks_to_ns(tsc - tsc0)`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Master { pub tsc0: u64, pub ns0: u64, pub khz: u32 }

impl Master {
    pub fn ns_at(&self, host_tsc: u64) -> u64 { self.ns0.wrapping_add(ticks_to_ns(host_tsc.wrapping_sub(self.tsc0), self.khz)) }
    /// KVM_SET_CLOCK: the clock reads `ns` at host TSC `host_tsc`.
    pub fn set(&mut self, ns: u64, host_tsc: u64) { self.ns0 = ns; self.tsc0 = host_tsc; }
    /// The record a vCPU publishes at host TSC `host_tsc`, whose guest TSC is host + `tsc_off`.
    pub fn record(&self, host_tsc: u64, tsc_off: u64, flags: u8, version: u32) -> Option<PvClockTimeInfo> {
        self.record_scaled(host_tsc, host_tsc.wrapping_add(tsc_off), self.khz, flags, version)
    }
    /// The same for a vCPU whose TSC reads `guest_tsc` now and runs at `khz`.
    pub fn record_scaled(&self, host_tsc: u64, guest_tsc: u64, khz: u32, flags: u8, version: u32) -> Option<PvClockTimeInfo> {
        let (mul, shift) = scale_for_khz(khz)?;
        Some(PvClockTimeInfo { version, tsc_timestamp: guest_tsc, system_time: self.ns_at(host_tsc), tsc_to_system_mul: mul, tsc_shift: shift, flags })
    }
}

/// TSC write synchronisation: writes to different vCPUs of one VM that land within a second of each other and
/// that agree on the guest TSC value (within a second of ticks, allowing for the elapsed time) share one offset,
/// so every vCPU reads the same guest TSC.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TscSync { pub last_ns: u64, pub last_val: u64, pub last_off: u64, pub last_khz: u32, pub valid: bool }

pub const SYNC_WINDOW_NS: u64 = 1_000_000_000;

impl TscSync {
    /// A write of guest TSC `val` at host monotonic time `now_ns` and host TSC `host_tsc`, in ticks of the guest, whose TSC
    /// runs at `khz`; only vCPUs of one rate share an offset. Returns the TSC offset to use
    /// and whether it was matched to the previous write.
    pub fn write(&mut self, val: u64, now_ns: u64, host_tsc: u64, khz: u32) -> (u64, bool) {
        if self.valid && self.last_khz == khz {
            let el = now_ns.wrapping_sub(self.last_ns);
            if el < SYNC_WINDOW_NS {
                let expect = self.last_val.wrapping_add(el * khz as u64 / 1_000_000);
                let diff = val.wrapping_sub(expect) as i64;
                if ticks_to_ns(diff.unsigned_abs(), khz) < SYNC_WINDOW_NS { return (self.last_off, true); }
            }
        }
        let off = val.wrapping_sub(host_tsc);
        *self = TscSync { last_ns: now_ns, last_val: val, last_off: off, last_khz: khz, valid: true };
        (off, false)
    }
}

/// The guest may take the TSCs of its vCPUs (those with a rate, `khz` not 0) for one clock only while they have the same
/// rate and the same offset: Linux's matched TSCs. Offsets of absent vCPUs do not count.
pub fn one_clock(khz: &[u32], off: &[u64]) -> bool {
    let mut it = khz.iter().zip(off.iter()).filter(|(k, _)| **k != 0);
    match it.next() { None => true, Some(first) => it.all(|x| x == first) }
}

/// The ratio 1.0 of the TSC_RATIO MSR: 8 bits before and 32 after the binary point.
pub const RATIO_ONE: u64 = 1 << 32;
/// TSC_RATIO that makes a guest TSC of `want` kHz on a host of `host` kHz. None: not possible.
pub fn tsc_ratio(want: u32, host: u32) -> Option<u64> {
    if host == 0 { return None; }
    Some(((want as u64) << 32) / host as u64).filter(|r| *r != 0 && r >> 40 == 0)
}
/// `tsc` through a TSC_RATIO, as the CPU does it before it adds the offset.
pub fn scale_tsc(tsc: u64, ratio: u64) -> u64 { ((tsc as u128 * ratio as u128) >> 32) as u64 }

/// KVM_SET_TSC_KHZ without scaling: the host rate within 250 ppm.
pub fn tsc_khz_ok(want: u32, host: u32) -> bool {
    if host == 0 || want == 0 { return false; }
    let d = if want > host { want - host } else { host - want };
    (d as u64) * 1_000_000 <= (host as u64) * 250
}
