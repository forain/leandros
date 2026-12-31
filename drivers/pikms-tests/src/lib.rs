//! Host tests for `pi_kms`. The kernel modules are included verbatim (`pi_kms::{regs,dlist,pv,hvs,console}`
//! use only `core`), so these exercise exactly the code the kernel runs.

#[path = "../../src/pi_kms/regs.rs"] pub mod regs;
#[path = "../../src/pi_kms/dlist.rs"] pub mod dlist;
#[path = "../../src/pi_kms/pv.rs"] pub mod pv;
#[path = "../../src/pi_kms/hvs.rs"] pub mod hvs;
#[path = "../../src/pi_kms/console.rs"] pub mod console;


#[cfg(test)]
mod tests;
#[path = "../../src/pi_kms/timing.rs"] pub mod timing;
#[path = "../../src/pi_kms/hdmi_phy.rs"] pub mod hdmi_phy;
#[path = "../../src/pi_kms/edid.rs"] pub mod edid;
#[path = "../../src/pi_kms/clk.rs"] pub mod clk;
#[path = "../../src/hdmi_probe/decode.rs"] pub mod probe_decode;
#[path = "../../src/pi_kms/ddc.rs"] pub mod ddc;
#[path = "../../src/fx16.rs"] pub mod fx16;
#[path = "../../src/pi_kms/plane.rs"] pub mod plane;
#[path = "../../src/pi_kms/hpd.rs"] pub mod hpd;
#[path = "../../src/pi_kms/bpolicy.rs"] pub mod bpolicy;
#[path = "../../src/pi_kms/yuv.rs"] pub mod yuv;
#[path = "../../src/pi_kms/scaler.rs"] pub mod scaler;
#[path = "../../src/pi_kms/pattern.rs"] pub mod pattern;
