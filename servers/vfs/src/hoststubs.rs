//! The platform's functions that the crates below call, for `cargo test` on the host: one CPU, a clock that ticks when it is
//! read, no console. An optimised build drops the callers and links without them, a plain `cargo test` does not.

use core::sync::atomic::{AtomicU64, Ordering};

#[unsafe(no_mangle)] extern "C" fn arch_monotonic_ns() -> u64 { static N: AtomicU64 = AtomicU64::new(1_000_000_000); N.fetch_add(1000, Ordering::Relaxed) }
#[unsafe(no_mangle)] extern "C" fn arch_serial_putc(_c: u8) {}
#[unsafe(no_mangle)] extern "C" fn arch_serial_write(_p: *const u8, _n: usize) {}
#[unsafe(no_mangle)] extern "C" fn arch_irqs_enabled() -> bool { true }
#[unsafe(no_mangle)] extern "C" fn arch_interrupt_save() -> usize { 0 }
#[unsafe(no_mangle)] extern "C" fn arch_interrupt_restore(_flags: usize) {}
#[unsafe(no_mangle)] extern "C" fn arch_tlb_service_pending() {}
