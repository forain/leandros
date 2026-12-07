//! softdog (lane piwdt): Linux `softdog` for machines without a hardware
//! watchdog behind /dev/watchdog (QEMU, or the Pi with `wdt.off=1`). Once
//! userspace has opened the device and misses its timeout, the machine is
//! restarted through the normal reboot path (klog flushed by the quiesce).
//! The Pi 5 PM watchdog needs no thread: its tick hook stops feeding instead.

fn sleep_until(deadline: u64) {
    while sched::monotonic_ns() < deadline {
        sched::block_on_poll_prepare_masked(deadline, sched::POLL_MASK_TIMED_ONLY);
        if sched::monotonic_ns() >= deadline { sched::block_on_poll_cancel(); } else { sched::block_on_poll_commit(); }
    }
}

fn task() -> ! {
    loop {
        sleep_until(sched::monotonic_ns() + 500_000_000);
        if sched::wdtdev::soft_expired() {
            crate::serial_print_str("[WDT] softdog: userspace did not feed /dev/watchdog in time: restarting\n");
            crate::klog::request_flush();
            crate::power::restart_now();
        }
    }
}

pub fn init() {
    if sched::spawn(task, 0).map(|p| sched::set_comm(p, b"softdog")).is_none() {
        crate::serial_print_str("[WDT] could not start the softdog task\n");
    }
}
