//! Host tests for `pi_kms`. The kernel modules are included verbatim (`pi_kms::{regs,dlist,pv,hvs,console}`
//! use only `core`), so these exercise exactly the code the kernel runs.

#[path = "../../src/pi_kms/regs.rs"] pub mod regs;
#[path = "../../src/pi_kms/dlist.rs"] pub mod dlist;
#[path = "../../src/pi_kms/pv.rs"] pub mod pv;
#[path = "../../src/pi_kms/hvs.rs"] pub mod hvs;
#[path = "../../src/pi_kms/console.rs"] pub mod console;


#[cfg(test)]
mod tests;
