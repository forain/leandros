//! SoC temperature, for fan curves and reporting. On the Raspberry Pi 5 it is
//! the BCM2712 AVS monitor (firmware GET_TEMPERATURE as fallback,
//! `rpi_misc.rs`); elsewhere there is no sensor yet and the API answers None.
//!
//! `/proc/thermal` and the aarch64 `/proc/cpufreq` are built by the VFS server
//! through the `arch_thermal_report` / `arch_cpufreq_report` hooks below.

#[cfg(feature = "thermal-sim")]
pub mod sim;
/// ACPI thermal zone decode (pure; also `#[path]`-included by `modules/acpi-thermal`).
pub mod acpi;
/// Pi 5 AVS monitor as a thermal-core provider (`cpu-thermal`); one source for `=y` and the `bcm2711_thermal` module.
pub mod bcm2711;
/// PCH thermal sensor (CONFIG_INTEL_PCH_THERMAL): register decode (always built, pure) and the driver.
pub mod pch_hw;
#[cfg(feature = "intel-pch-thermal")]
pub mod pch;

/// SoC temperature in millidegrees Celsius, if the board has a sensor.
pub fn soc_millicelsius() -> Option<i32> {
    #[cfg(all(target_arch = "aarch64", feature = "rpi5"))]
    { crate::rpi_misc::soc_millicelsius() }
    #[cfg(not(all(target_arch = "aarch64", feature = "rpi5")))]
    { None }
}

/// `/proc/thermal`: one `<zone>: <temp_mC>` line (Linux `thermal_zone0/temp` units).
#[no_mangle]
pub extern "C" fn arch_thermal_report(buf: *mut u8, cap: usize) -> usize {
    if buf.is_null() || cap == 0 { return 0; }
    let out = unsafe { core::slice::from_raw_parts_mut(buf, cap) };
    let mut b = crate::rpi_misc_logic::Buf::new(out);
    let mut zones = [0u8; 1024];
    let nz = crate::thermal_shim::proc_report(&mut zones);
    match soc_millicelsius() {
        Some(t) => { b.s("soc: ").i(t as i64).s(" (").mc(t).s(" C)\n"); }
        None => { if nz == 0 { b.s("thermal: no sensor\n"); } }
    }
    // Zones registered with the thermal core (one `zone<N> <type>: <mC>` line each).
    {
        for &c in &zones[..nz] { if b.n < b.b.len() { b.b[b.n] = c; b.n += 1; } }
    }
    #[cfg(all(target_arch = "aarch64", feature = "rpi5"))]
    if let Some(st) = crate::rp1_fan::state() {
        b.s("fan: state=").i(st as i64).s(" level=").i(crate::rp1_hw::FAN_LEVELS[st] as i64).s("/255 rpm=")
            .i(crate::rp1_fan::rpm().unwrap_or(0) as i64).s(if crate::rp1_fan::auto() { " mode=auto\n" } else { " mode=fixed\n" });
    }
    #[cfg(all(target_arch = "aarch64", feature = "rpi5"))]
    crate::rpi_misc::uvolt_report(&mut b);
    b.n
}

/// `/proc/cpuidle` on aarch64: idle is `wfi` only.
#[cfg(target_arch = "aarch64")]
#[no_mangle]
pub extern "C" fn arch_cpuidle_report(buf: *mut u8, cap: usize) -> usize {
    let m = b"driver: wfi\n";
    if buf.is_null() || cap < m.len() { return 0; }
    unsafe { core::ptr::copy_nonoverlapping(m.as_ptr(), buf, m.len()); }
    m.len()
}

/// `/proc/cpufreq` on aarch64 (x86_64 has its own in `arch_x86_64::cpufreq`).
#[cfg(target_arch = "aarch64")]
#[no_mangle]
pub extern "C" fn arch_cpufreq_report(buf: *mut u8, cap: usize) -> usize {
    if buf.is_null() || cap == 0 { return 0; }
    let out = unsafe { core::slice::from_raw_parts_mut(buf, cap) };
    #[cfg(feature = "rpi5")]
    { crate::rpi_misc::cpufreq_report(out) }
    #[cfg(not(feature = "rpi5"))]
    {
        let mut b = crate::rpi_misc_logic::Buf::new(out);
        b.s("cpufreq: no driver\n");
        b.n
    }
}
