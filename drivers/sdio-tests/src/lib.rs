//! Host tests for the SDIO host core. `bus.rs` and `sdio_host.rs` are included
//! verbatim (the `rpi5` hardware half is compiled out), so these exercise the
//! exact CMD52/CMD53 code the kernel runs, against `mock::MockHost`.

/// The kernel names `sdio_host.rs` uses outside its hardware half.
pub mod kenv {
    pub mod sched {
        pub mod wedge {
            /// Lets a parked CPU go; nothing to do on the host.
            pub fn park_check() {}
        }
    }
}

#[path = "../../src/brcmf/bus.rs"]
pub mod bus;
#[path = "../../src/brcmf/sdio_host.rs"]
pub mod sdio_host;

#[path = "../../src/bcm2712_id.rs"]
pub mod bcm2712_id;

pub mod mock;

#[cfg(test)]
mod tests;
