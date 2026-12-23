//! softdog (lane piwdt): Linux `softdog` for machines without a hardware
//! watchdog behind /dev/watchdog (QEMU, or the Pi with `wdt.off=1`). Once
//! userspace has opened the device and misses its timeout, the machine is
//! restarted through the normal reboot path (klog flushed by the quiesce). A
//! shutdown that hangs is cut off by a reset without a sync: 60 s after the
//! softdog asked for it, 5 minutes if someone else did while the device was armed.
//! The Pi 5 PM watchdog needs no thread: its tick hook stops feeding instead.

fn sleep_until(deadline: u64) {
    while sched::monotonic_ns() < deadline {
        sched::block_on_poll_prepare_masked(deadline, sched::POLL_MASK_TIMED_ONLY);
        if sched::monotonic_ns() >= deadline { sched::block_on_poll_cancel(); } else { sched::block_on_poll_commit(); }
    }
}

/// The restart runs in its own task: its sync can sleep for ever on the storage
/// whose failure stopped the feeder, and the softdog has to outlive that.
fn restart_task() -> ! { crate::power::restart_now() }

fn task() -> ! {
    loop {
        sleep_until(sched::monotonic_ns() + 500_000_000);
        if !sched::wdtdev::soft_expired() { continue; }
        if sched::wdtdev::shutdown_bounded() {
            crate::power::emergency_restart("[WDT] softdog: the shutdown did not finish in time: reset without sync\n");
        }
        crate::serial_print_str("[WDT] softdog: userspace did not feed /dev/watchdog in time: restarting\n");
        crate::klog::request_flush();
        sched::wdtdev::softdog_fired();
        if sched::spawn(restart_task, 0).map(|p| sched::set_comm(p, b"softdog-reboot")).is_none() {
            crate::power::emergency_restart("[WDT] softdog: no task for the restart: reset without sync\n");
        }
    }
}

pub fn init() {
    if sched::spawn(task, 0).map(|p| sched::set_comm(p, b"softdog")).is_none() {
        crate::serial_print_str("[WDT] could not start the softdog task\n");
    }
}
