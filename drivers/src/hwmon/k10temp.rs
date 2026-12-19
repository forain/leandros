//! AMD Zen k10temp hwmon provider (Linux `drivers/hwmon/k10temp.c`), lane k10temp, design lapthermal 3.5.
//! One source for `=y` (drivers crate) and `=m` (modules/k10temp, `kenv` over the kmod-kapi shim).
//! Reads Tctl and the CCD temperatures over SMN (`kenv::smn_read`) and registers one hwmon chip
//! `k10temp` (PCI parent) with the thermal core. Nothing is written to hardware.
use alloc::format;
use core::sync::atomic::{AtomicU32, AtomicUsize, Ordering};
use crate::kenv;
use super::k10temp_hw as hw;
use kmod_abi::thermal::{pad, KHwmonOps, HW_INPUT, HW_LABEL, HW_MAX, PARENT_PCI};

const ENODEV: i32 = -19;
const EAGAIN: i32 = -11;
const EINVAL: i32 = -22;
const EEXIST: i32 = -17;

/// SMN node 0: single socket.
const NODE: u32 = 0;

static CCD_OFF: AtomicU32 = AtomicU32::new(0);
static TCTL_OFF: AtomicUsize = AtomicUsize::new(0);
static CCD_MASK: AtomicU32 = AtomicU32::new(0);
static CHIP_ID: AtomicU32 = AtomicU32::new(u32::MAX);

#[cfg(target_arch = "x86_64")]
fn cpuid_id() -> (u32, u32, [u8; 48]) {
    use core::arch::x86_64::__cpuid;
    let (maxext, eax1) = (__cpuid(0x8000_0000).eax, __cpuid(1).eax);
    let (fam, model) = hw::family_model(eax1);
    let mut brand = [0u8; 48];
    if maxext >= 0x8000_0004 {
        for i in 0..3u32 {
            let r = __cpuid(0x8000_0002 + i);
            for (j, w) in [r.eax, r.ebx, r.ecx, r.edx].iter().enumerate() {
                brand[(i as usize) * 16 + j * 4..][..4].copy_from_slice(&w.to_le_bytes());
            }
        }
    }
    (fam, model, brand)
}
#[cfg(not(target_arch = "x86_64"))]
fn cpuid_id() -> (u32, u32, [u8; 48]) { (0, 0, [0; 48]) }

fn smn(addr: u32) -> Option<u32> { kenv::smn_read(NODE, addr) }

extern "C" fn attrs(_ctx: usize, chan: u32) -> u32 {
    if chan == hw::CHAN_TCTL { return HW_INPUT | HW_LABEL | HW_MAX; }
    match hw::chan_ccd(chan) {
        Some(x) if CCD_MASK.load(Ordering::Relaxed) & (1 << x) != 0 => HW_INPUT | HW_LABEL,
        _ => 0,
    }
}

extern "C" fn read(_ctx: usize, chan: u32, attr: u32, out: *mut i64) -> i32 {
    let v: i64 = if chan == hw::CHAN_TCTL {
        match attr {
            HW_INPUT => match smn(hw::ZEN_REPORTED_TEMP_CTRL_BASE) {
                Some(r) => hw::decode_tctl(r, TCTL_OFF.load(Ordering::Relaxed) as i32) as i64,
                None => return EAGAIN,
            },
            HW_MAX => hw::TCTL_MAX_MC,
            _ => return EINVAL,
        }
    } else if let (Some(x), HW_INPUT) = (hw::chan_ccd(chan), attr) {
        if CCD_MASK.load(Ordering::Relaxed) & (1 << x) == 0 { return EINVAL; }
        match smn(hw::ccd_addr(CCD_OFF.load(Ordering::Relaxed), x)).and_then(hw::decode_ccd) {
            Some(t) => t as i64,
            None => return EAGAIN,
        }
    } else {
        return EINVAL;
    };
    // SAFETY: the core passes a valid out pointer.
    unsafe { *out = v; }
    0
}

extern "C" fn label(_ctx: usize, chan: u32, buf: *mut u8, cap: usize) -> usize {
    let s = match hw::chan_ccd(chan) {
        _ if chan == hw::CHAN_TCTL => format!("Tctl"),
        Some(x) => format!("Tccd{}", x + 1),
        None => return 0,
    };
    let n = s.len().min(cap);
    // SAFETY: the core passes `buf` with room for `cap` bytes.
    unsafe { core::ptr::copy_nonoverlapping(s.as_ptr(), buf, n); }
    n
}

/// Probe and register. Returns 0, or -ENODEV (no supported device / SMN unreadable: nothing registered).
pub fn init() -> i32 {
    if CHIP_ID.load(Ordering::SeqCst) != u32::MAX { return EEXIST; }
    let Some(dev) = hw::DEVICES.iter().find_map(|&(v, d)| kenv::pci::find_device(v, d)) else { return ENODEV };
    let (fam, model, brand) = cpuid_id();
    if fam < 0x17 { return ENODEV; }
    let brand = core::str::from_utf8(&brand).unwrap_or("").trim_matches(|c: char| c == '\0' || c == ' ');
    let off = hw::ccd_offset(fam, model);
    // The reported-temperature register must be readable and plausible before we publish anything.
    let Some(tctl) = smn(hw::ZEN_REPORTED_TEMP_CTRL_BASE) else { return ENODEV };
    let mut mask = 0u32;
    for x in 0..hw::MAX_CCD {
        if smn(hw::ccd_addr(off, x)).and_then(hw::decode_ccd).is_some() { mask |= 1 << x; }
    }
    CCD_OFF.store(off, Ordering::Relaxed);
    TCTL_OFF.store(hw::tctl_offset_mc(brand) as usize, Ordering::Relaxed);
    CCD_MASK.store(mask, Ordering::Relaxed);
    let ops = KHwmonOps {
        size: core::mem::size_of::<KHwmonOps>() as u32,
        ctx: 0,
        name: pad("k10temp"),
        parent: PARENT_PCI,
        parent_id: pad(&format!("0000:{:02x}:{:02x}.{}", dev.bus, dev.dev, dev.func)),
        nchan: hw::nchan(mask),
        attrs,
        read,
        label,
    };
    let id = kenv::thermal::hwmon_register(&ops);
    if id < 0 { return id; }
    CHIP_ID.store(id as u32, Ordering::SeqCst);
    kenv::serial_raw(&format!(
        "[k10temp] family {:#x} model {:#x}, Tctl {} mC, {} CCD(s), hwmon id {}\n",
        fam, model, hw::decode_tctl(tctl, TCTL_OFF.load(Ordering::Relaxed) as i32), mask.count_ones(), id));
    0
}

/// Unregister (module unload). Safe when `init` never registered.
pub fn exit() {
    let id = CHIP_ID.swap(u32::MAX, Ordering::SeqCst);
    if id != u32::MAX { let _ = kenv::thermal::hwmon_unregister(id); }
}
