//! thermal_sim as a loadable module (CONFIG_THERMAL_SIM=m, tests only): the same source as the built-in
//! (`drivers/src/thermal/sim.rs`). Autoloads by the `leandros,thermal-sim` announcement (`thermal.sim=1`)
//! or `kmodctl load thermal_sim`; `rmmod` unregisters the zone and the chip.
#![no_std]
extern crate alloc;

pub mod kenv {
    pub use kmod_kapi::{cmdline, sched, serial_raw, thermal};
}

#[path = "../../../drivers/src/thermal/sim.rs"]
pub mod sim;

kmod_rt::module! { name: "thermal_sim", init: init, exit: exit, of: ["leandros,thermal-sim"] }

fn init() -> i32 { sim::init() }
fn exit() { sim::exit() }
