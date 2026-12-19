//! Pi 5 AVS thermal zone `cpu-thermal` as a loadable module: the SAME provider source as the built-in
//! (`drivers/src/thermal/bcm2711.rs`), with `kenv` pointing at the kmod-kapi shim. It maps the AVS monitor
//! itself (read-only; the built-in `rpi_misc` reader of the same status register is unaffected) and has no
//! firmware fallback: no valid reading -> -ENODEV.
#![no_std]

mod kenv {
    pub use kmod_kapi::thermal;
}

#[path = "../../../drivers/src/rpi_misc_logic.rs"]
mod rpi_misc_logic;
#[path = "../../../drivers/src/thermal/bcm2711.rs"]
mod bcm2711;

use core::sync::atomic::{AtomicUsize, Ordering};
use kmod_kapi::mm::kva::{ioremap, CacheMode};

const AVS_PHYS: u64 = 0x10_7D54_2000;
static AVS_VIRT: AtomicUsize = AtomicUsize::new(0);

fn read_mc() -> Option<i32> {
    let v = AVS_VIRT.load(Ordering::Acquire);
    if v == 0 { return None; }
    let raw = unsafe { core::ptr::read_volatile((v + rpi_misc_logic::avs::TEMP_STATUS) as *const u32) };
    rpi_misc_logic::avs::millicelsius(raw)
}

kmod_rt::module! {
    name: "bcm2711_thermal",
    init: init,
    exit: exit,
    of: ["brcm,bcm2711-thermal"]
}

fn init() -> i32 {
    let Some(v) = ioremap(AVS_PHYS, 0x1000, CacheMode::Uncached) else { return -19 };
    AVS_VIRT.store(v, Ordering::Release);
    if read_mc().is_none() { return -19; }
    let id = bcm2711::register(read_mc);
    if id < 0 { return id; }
    kmod_rt::kinfo!("cpu-thermal zone {}", id);
    0
}

fn exit() {
    bcm2711::unregister();
}
