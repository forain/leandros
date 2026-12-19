//! Thermal seam glue (lane thermcore): points the sysfs server's `systherm` hook table at
//! `drivers::thermal_shim` and turns registry changes into `sysfs_ev::THERMAL` events.
use drivers::thermal_shim as shim;
use vfs_server::systherm::{self, Ops, NAME_LEN};

fn attr_name(kind: u32, id: u32, idx: u32, out: &mut [u8; NAME_LEN]) -> Option<usize> { shim::attr_name(kind, id, idx, &mut out[..]) }

static OPS: Ops = Ops { list: shim::list, attr_name, attr_mode: shim::attr_mode, show: shim::show, store: shim::store, gen: shim::gen };

fn changed() { vfs_server::sysfs_ev::emit(vfs_server::sysfs_ev::THERMAL); }

pub fn init() {
    shim::set_change_hook(changed);
    #[cfg(target_arch = "x86_64")] drivers::powercap_shim::set_change_hook(|| vfs_server::sysfs_ev::emit(vfs_server::sysfs_ev::POWERCAP));
    shim::set_hwprot_hook(crate::power::hw_protection_poweroff);
    systherm::set_ops(&OPS);
}
