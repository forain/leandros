//! Serial heartbeat (lane pireset, 2026-11-29): `[hb] uptime Ns cpus=N tick-age ...`
//! every 5 minutes, so a console log brackets the moment of a silent reset or
//! hang. Default on for rpi5 builds; `hb=1`/`hb=0` forces it, `hb.secs=N` sets
//! the period (10..=86400).

use alloc::string::String;
use core::fmt::Write;

fn knob(name: &str) -> Option<&'static str> {
    crate::boot_cmdline()?.split_ascii_whitespace().find_map(|t| t.strip_prefix(name)?.strip_prefix('='))
}

fn sleep_until(deadline: u64) {
    while sched::monotonic_ns() < deadline {
        sched::block_on_poll_prepare_masked(deadline, sched::POLL_MASK_TIMED_ONLY);
        if sched::monotonic_ns() >= deadline { sched::block_on_poll_cancel(); } else { sched::block_on_poll_commit(); }
    }
}

fn task() -> ! {
    let secs = knob("hb.secs").and_then(|v| v.parse::<u64>().ok()).unwrap_or(300).clamp(10, 86_400);
    loop {
        sleep_until(sched::monotonic_ns() + secs * 1_000_000_000);
        let mut s = String::new();
        let _ = write!(s, "[hb] uptime {}s cpus={} tick-age(s):", sched::monotonic_ns() / 1_000_000_000, sched::active_cpu_count());
        for c in 0..sched::active_cpu_count() { let _ = write!(s, " {}", sched::wdog_tick_age_secs(c)); }
        s.push('\n');
        crate::serial_print_str(&s);
    }
}

pub fn init() {
    let on = match knob("hb") { Some("0") => false, Some(_) => true, None => cfg!(feature = "rpi5") };
    if !on { return; }
    if sched::spawn(task, 0).map(|p| sched::set_comm(p, b"khbd")).is_none() {
        crate::serial_print_str("[hb] could not start the heartbeat task\n");
    }
}
