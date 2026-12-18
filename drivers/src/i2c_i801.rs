//! Intel i801 SMBus host as a built-in (`CONFIG_I2C_I801=y`): the hardware core is `i2c_i801_hw.rs` (shared with the
//! loadable module, `modules/i2c-i801`); this file registers it with the i2c core as a `protect` adapter (the
//! always-refused write ranges apply) and claims its I/O window so AML accesses are serialised with the driver.

use crate::i2c::bus::{self, Ops, SmbusData};
use crate::i2c_i801_hw as hw;
use alloc::boxed::Box;
use core::sync::atomic::{AtomicBool, Ordering};

struct I801;

impl Ops for I801 {
    fn functionality(&self) -> u32 { hw::functionality() }
    fn smbus_xfer(&self, addr: u16, _flags: u16, rw: u8, cmd: u8, size: u32, data: &mut SmbusData) -> i32 { hw::xfer(addr, rw, cmd, size, data) }
    fn quiesce(&self) { hw::quiesce(); }
}

static DONE: AtomicBool = AtomicBool::new(false);

/// Probe and register; a no-op without an SMBus host. Called once at boot after the PCI scan.
pub fn init(cmdline: &str) {
    if DONE.swap(true, Ordering::SeqCst) { return; }
    match hw::probe(cmdline) {
        Ok(msg) => {
            crate::kenv::serial_raw(&alloc::format!("[i2c-i801] {}\n", msg));
            match bus::register("SMBus I801 adapter", true, 0, Box::new(I801)) {
                Ok(nr) => {
                    if let Some(a) = bus::get(nr) { a.claim_io(hw::base(), hw::IO_LEN); }
                    crate::kenv::serial_raw(&alloc::format!("[i2c-i801] registered as i2c-{}\n", nr));
                }
                Err(e) => { crate::kenv::serial_raw(&alloc::format!("[i2c-i801] adapter registration failed ({})\n", e)); hw::quiesce(); }
            }
        }
        Err(_) => {}
    }
}

/// kexec / shutdown: leave the semaphore and HOSTC as found.
pub fn shutdown() { hw::quiesce(); }
