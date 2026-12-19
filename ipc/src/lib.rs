//! IPC subsystem — the backbone of the microkernel.
//!
//! Drivers and servers are isolated user-space processes that talk to each
//! other (and to the kernel) exclusively through typed message passing,
//! inspired by L4/seL4 and Linux's socket/pipe model.

#![no_std]

#[cfg(feature = "kernel")]
pub mod port;
pub mod message;
pub mod uevent;
#[cfg(feature = "kernel")]
pub mod channel;

#[cfg(feature = "kernel")]
pub use port::{Port, SendError};
pub use message::{Message, MESSAGE_INLINE_BYTES};
#[cfg(feature = "kernel")]
pub use channel::Channel;

/// Initialise the IPC subsystem. Called once from `kernel_main`.
#[cfg(feature = "kernel")]
pub fn init() {
    port::init();
    // Register cleanup callback so the scheduler can release ports when a
    // task exits, without creating a sched→ipc dependency cycle.
    sched::register_task_exit_hook(port::release_by_owner);
}
