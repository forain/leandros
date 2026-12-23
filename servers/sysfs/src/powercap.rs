//! `/sys/class/powercap/intel-rapl:*` (Linux layout) from the powercap provider (`drivers::powercap_shim`, lane thermdrv2):
//! package-0 with core and uncore below it, psys beside it. A provider is built in or loaded as a module, so the
//! directory is a provider-backed dir refreshed on `sysfs_ev::POWERCAP`; with no provider (QEMU, most VMs, non-Intel
//! CPUs) it is empty. Files: `name`, `max_energy_range_uj` (read only), `energy_uj` (read only, root only as on Linux) and, where the CPU has a limit,
//! `constraint_0_name` + `constraint_0_power_limit_uw` (writable, CAP_SYS_ADMIN only).
use alloc::format;
use alloc::sync::Arc;
use alloc::vec::Vec;

use fscore::synth::{DirProvider, Spec, Synth};
use crate::tree::provide;
#[cfg(target_arch = "x86_64")]
use fscore::{synth::{Show, Store}, Errno, EACCES, EINVAL};

#[cfg(target_arch = "x86_64")]
extern "C" {
    /// Bitmask of RAPL domains (bit 0 package, 1 core, 2 uncore, 3 psys); 0 = no provider / no RAPL.
    fn arch_powercap_domains() -> u32;
    /// Energy of domain `i` in microjoules (u64::MAX = unreadable).
    fn arch_powercap_energy_uj(i: usize) -> u64;
    /// Wrap range of the energy counters in microjoules.
    fn arch_powercap_max_range_uj() -> u64;
    /// Long-term power limit of domain `i` in microwatts (u64::MAX = none).
    fn arch_powercap_limit_uw(i: usize) -> u64;
    /// Set it (caps already checked): 0 or -errno.
    fn arch_powercap_set_limit_uw(i: usize, uw: u64) -> i64;
}

/// (domain index, name, directory name).
const DOMS: [(usize, &str, &str); 4] = [
    (0, "package-0", "intel-rapl:0"), (1, "core", "intel-rapl:0:0"), (2, "uncore", "intel-rapl:0:1"), (3, "psys", "intel-rapl:1"),
];

#[cfg(target_arch = "x86_64")]
fn mask() -> u32 { let m = unsafe { arch_powercap_domains() }; if m & 1 == 0 { 0 } else { m } }
#[cfg(not(target_arch = "x86_64"))]
fn mask() -> u32 { 0 }

#[cfg(target_arch = "x86_64")]
const CAP_SYS_ADMIN: u64 = 1 << 21;
#[cfg(target_arch = "x86_64")]
fn is_admin(cx: &fscore::Cx) -> bool { cx.userns == 0 && cx.caps & CAP_SYS_ADMIN != 0 }

#[cfg(target_arch = "x86_64")]
fn attr(i: usize, name: &str) -> Option<Spec> {
    let show: Show = match name {
        "name" => Arc::new(move |o: &mut Vec<u8>| o.extend_from_slice(format!("{}\n", DOMS[i].1).as_bytes())),
        "energy_uj" => Arc::new(move |o: &mut Vec<u8>| {
            // SAFETY: plain provider call; the shim serializes against unload.
            let v = unsafe { arch_powercap_energy_uj(i) };
            if v != u64::MAX { o.extend_from_slice(format!("{v}\n").as_bytes()); }
        }),
        "max_energy_range_uj" => Arc::new(|o: &mut Vec<u8>| {
            o.extend_from_slice(format!("{}\n", unsafe { arch_powercap_max_range_uj() }).as_bytes());
        }),
        "constraint_0_name" => {
            if unsafe { arch_powercap_limit_uw(i) } == u64::MAX { return None; }
            Arc::new(|o: &mut Vec<u8>| o.extend_from_slice(b"long_term\n"))
        }
        "constraint_0_power_limit_uw" => {
            if unsafe { arch_powercap_limit_uw(i) } == u64::MAX { return None; }
            let show: Show = Arc::new(move |o: &mut Vec<u8>| {
                let v = unsafe { arch_powercap_limit_uw(i) };
                if v != u64::MAX { o.extend_from_slice(format!("{v}\n").as_bytes()); }
            });
            let store: Store = Arc::new(move |data: &[u8], cx: &fscore::Cx| {
                if !is_admin(cx) { return Err(EACCES); }
                let t = core::str::from_utf8(data).map_err(|_| EINVAL)?.trim();
                let uw: u64 = t.parse().map_err(|_| EINVAL)?;
                let r = unsafe { arch_powercap_set_limit_uw(i, uw) };
                if r < 0 { Err(Errno((-r) as i32)) } else { Ok(data.len()) }
            });
            return Some(Spec::attr_rw(show, store).with_mode(0o644));
        }
        _ => return None,
    };
    // How much energy goes when tells about the work of other processes: Linux has it 0400 since 5.10.
    Some(Spec::attr(show).with_mode(if name == "energy_uj" { 0o400 } else { 0o444 }))
}
#[cfg(not(target_arch = "x86_64"))]
fn attr(_i: usize, _name: &str) -> Option<Spec> { None }

const FILES: [&str; 5] = ["name", "energy_uj", "max_energy_range_uj", "constraint_0_name", "constraint_0_power_limit_uw"];

/// One domain directory; the package one also holds the core / uncore sub-directories.
struct DomDir(usize);
impl DirProvider for DomDir {
    fn lookup(&self, name: &[u8]) -> Option<Spec> {
        let n = core::str::from_utf8(name).ok()?;
        if mask() & (1 << self.0) == 0 { return None; }
        if self.0 == 0 {
            for (i, _, d) in &DOMS[1..3] { if *d == n && mask() & (1 << i) != 0 { return Some(Spec::dir_with(Arc::new(DomDir(*i)))); } }
        }
        attr(self.0, n)
    }
    fn entry(&self, idx: usize) -> Option<(Vec<u8>, Spec)> {
        let mut all: Vec<&str> = FILES.to_vec();
        if self.0 == 0 { all.extend([DOMS[1].2, DOMS[2].2]); }
        let mut k = 0;
        for n in all {
            if let Some(sp) = self.lookup(n.as_bytes()) { if k == idx { return Some((n.as_bytes().to_vec(), sp)); } k += 1; }
        }
        None
    }
}

/// `class/powercap`: the top-level domains as directories, the core / uncore ones as links (Linux's class symlinks).
struct ClassDir;
impl DirProvider for ClassDir {
    fn lookup(&self, name: &[u8]) -> Option<Spec> {
        let n = core::str::from_utf8(name).ok()?;
        let m = mask();
        let (i, _, d) = DOMS.iter().find(|(_, _, d)| *d == n)?;
        if m & (1 << i) == 0 { return None; }
        Some(match i { 0 | 3 => Spec::dir_with(Arc::new(DomDir(*i))), _ => Spec::link(format!("intel-rapl:0/{d}").as_bytes()) })
    }
    fn entry(&self, idx: usize) -> Option<(Vec<u8>, Spec)> {
        let mut k = 0;
        for (_, _, d) in DOMS.iter() {
            if let Some(sp) = self.lookup(d.as_bytes()) { if k == idx { return Some((d.as_bytes().to_vec(), sp)); } k += 1; }
        }
        None
    }
}

pub fn build(s: &Arc<Synth>) {
    provide(s, "class/powercap", Arc::new(ClassDir));
}
