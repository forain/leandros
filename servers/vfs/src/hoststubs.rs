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
#[unsafe(no_mangle)] extern "C" fn arch_core_of(cpu: usize) -> usize { cpu }
#[unsafe(no_mangle)] extern "C" fn arch_wedge_putc(_c: u8) {}
// The way back to user mode: no test goes there.
#[cfg(target_arch = "x86_64")] #[unsafe(no_mangle)] extern "C" fn iretq_to_user() -> ! { unreachable!() }
#[cfg(target_arch = "x86_64")] #[unsafe(no_mangle)] extern "C" fn restore_user_gs() { unreachable!() }
#[unsafe(no_mangle)] extern "C" fn arch_cpuidle_kick(_cpu: usize) {}
#[unsafe(no_mangle)] extern "C" fn arch_send_resched_ipi(_cpu: usize) {}
#[unsafe(no_mangle)] extern "C" fn arch_timer_check_alive() -> bool { true }
#[unsafe(no_mangle)] extern "C" fn arch_active_cpu_count() -> usize { 1 }
#[unsafe(no_mangle)] extern "C" fn fb_vt_scanout_owned() -> bool { false }
#[unsafe(no_mangle)] extern "C" fn kernel_vt_fb_write(_p: *const u8, _n: usize) {}

/// What the whole `handle_open` can reach (reports of `/proc`, the console, page tables): linked, not called by a test that
/// opens files of the pool. Each one answers 0.
macro_rules! none { ($($f:ident),*) => { $(#[unsafe(no_mangle)] extern "C" fn $f() -> usize { 0 })* } }
none!(
    arch_count_user_tables, arch_cpufreq_report, arch_cpu_id, arch_cpuidle_report, arch_free_user_page_tables,
    arch_fs_report, arch_get_current_root, arch_get_kernel_root, arch_kmod_buildid, arch_kmod_report, arch_leaf_pte,
    arch_map_page, arch_steal_ns, arch_thermal_report, arch_timer_arm_deadline, arch_timer_cpu_stats,
    arch_timer_rearm_stall, arch_timer_stats, arch_tlb_flush_local_page, arch_tlb_flush_poll, arch_tlb_flush_range_start,
    arch_tlb_flush_wait, arch_tlb_shootdown_kernel_start, arch_tsc_khz, arch_unmap_page, arch_unmap_range,
    drivers_irq_report, fb_dev_written, fb_flush, fb_vt_scroll_rows, kernel_console_winsize, kernel_drm_fence_hold_get,
    kernel_drm_fence_hold_set, kernel_drm_fence_stats, kernel_hvs_stats, kernel_hvs_stats_reset, kernel_pollfds_gpu,
    kernel_uart_rx_stats, kernel_uart_tx_drops, kernel_v3d_stats, serial_write_byte_direct
);

/// Give the calling thread the per-CPU block of CPU 0, which the scheduler finds by GS: for a test that wakes somebody. One
/// thread at a time.
#[cfg(target_arch = "x86_64")]
pub fn on_cpu0() {
    let block = alloc::boxed::Box::leak(alloc::boxed::Box::new([0u64; 4096]));
    let at = block.as_ptr() as u64;
    block[0] = at;
    let r: i64;
    // SAFETY: arch_prctl(ARCH_SET_GS); nothing in a host process uses GS.
    unsafe { core::arch::asm!("syscall", inout("rax") 158i64 => r, in("rdi") 0x1001u64, in("rsi") at, out("rcx") _, out("r11") _); }
    assert_eq!(r, 0);
}
