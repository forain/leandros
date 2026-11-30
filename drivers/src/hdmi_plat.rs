//! HDMI audio at the kernel side of the platform registry (kmodpi H2): the boot-probe facts a
//! module reads, the announcement of `leandros,pi5-hdmi-audio`, and the built-in claimer. Kept apart
//! from `hdmi_audio/` because that file is also compiled into the module (modules/hdmi-audio).

/// Platform-registry compatible of the HDMI audio function; the boot announces it once the hdmi
/// probe is done. The built-in driver claims it ([`register`]); with `CONFIG_HDMI_AUDIO=m` the
/// module's `of:` alias loads instead.
pub const COMPATS: &[&str] = &["leandros,pi5-hdmi-audio"];

/// Built-in claimer (`CONFIG_HDMI_AUDIO=y`): the PipeWire backend probes the sink itself, so this
/// only marks the device as owned (no autoload).
#[cfg(feature = "hdmi-audio")]
pub fn register() {
    use core::sync::atomic::{AtomicBool, Ordering};
    static ONCE: AtomicBool = AtomicBool::new(false);
    if !ONCE.swap(true, Ordering::AcqRel) { crate::platform::register(COMPATS, |_, _| true); }
}

/// Announce the HDMI audio function through the platform registry once the boot probe is done.
/// True when a driver (built in or module) claimed it.
#[cfg(all(target_arch = "aarch64", feature = "rpi5"))]
pub fn announce() -> bool {
    #[cfg(feature = "hdmi-audio")] register();
    let d = crate::platform::PlatDev { base: 0x10_7c72_0000, size: 0x100, ..Default::default() };
    crate::platform::announce(COMPATS[0], d)
}

/// Boot-probe facts for hdmi0 as `(state, port_flags, pix_khz, edid_sink)`; all 0 off the rpi5 build.
/// Independent of the `hdmi-audio` feature: the probe is also what an out-of-tree audio module reads.
#[cfg(all(target_arch = "aarch64", feature = "rpi5"))]
pub fn sink_info() -> (u32, u32, u32, u32) {
    use crate::hdmi_probe as p;
    use core::sync::atomic::Ordering::Relaxed;
    (p::state(), p::PORT_FLAGS[0].load(Relaxed), p::PORT_PIX_KHZ[0].load(Relaxed), p::EDID_SINK.load(Relaxed))
}
#[cfg(not(all(target_arch = "aarch64", feature = "rpi5")))]
pub fn sink_info() -> (u32, u32, u32, u32) { (0, 0, 0, 0) }

/// True on a D0 (not C0) BCM2712; the audio FIFO threshold layout differs.
#[cfg(all(target_arch = "aarch64", feature = "rpi5"))]
pub fn is_d0() -> bool { crate::bcm2712_id::stepping().stepping != crate::bcm2712_id::Stepping::C0 }
#[cfg(not(all(target_arch = "aarch64", feature = "rpi5")))]
pub fn is_d0() -> bool { false }

/// Stepping as the sink record carries it: 0 = C0, 1 = D0, 2 = unknown (`is_d0` counts it as D0).
#[cfg(all(target_arch = "aarch64", feature = "rpi5"))]
pub fn stepping_code() -> u32 {
    use crate::bcm2712_id::Stepping;
    match crate::bcm2712_id::stepping().stepping { Stepping::C0 => 0, Stepping::D0 => 1, Stepping::Unknown => 2 }
}
#[cfg(not(all(target_arch = "aarch64", feature = "rpi5")))]
pub fn stepping_code() -> u32 { 0 }

// ---- display-state hook (pi_kms modeset, `pi.kms=2`) ----

use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};

/// The Pi 5 KMS driver is switching the hdmi0 mode: the audio backend must not touch the packet
/// RAM / MAI registers until `audio_resume`.
static AUDIO_PAUSED: AtomicBool = AtomicBool::new(false);
/// Bumped by every completed modeset; the audio backend re-reads the pixel clock when it changes.
static DISPLAY_GEN: AtomicU32 = AtomicU32::new(0);

/// Called before the pixelvalve is disabled (the disable drops all InfoFrames, the PHY/PLL
/// restart changes the audio clock). Waits a few ms so an audio update already in flight ends.
pub fn audio_pause() {
    AUDIO_PAUSED.store(true, Ordering::Release);
    let t0 = ::sched::monotonic_ns();
    while ::sched::monotonic_ns().wrapping_sub(t0) < 5_000_000 { core::hint::spin_loop(); }
}

/// Called once the new mode is up (`pix_khz` exact, 0 = unchanged): the audio backend recomputes
/// N/CTS from it and rewrites the audio InfoFrame at its next update.
pub fn audio_resume(pix_khz: u32) {
    #[cfg(all(target_arch = "aarch64", feature = "rpi5"))]
    if pix_khz != 0 { crate::hdmi_probe::PORT_PIX_KHZ[0].store(pix_khz, Ordering::Relaxed); }
    #[cfg(not(all(target_arch = "aarch64", feature = "rpi5")))]
    let _ = pix_khz;
    DISPLAY_GEN.fetch_add(1, Ordering::AcqRel);
    AUDIO_PAUSED.store(false, Ordering::Release);
}

pub fn audio_paused() -> bool { AUDIO_PAUSED.load(Ordering::Acquire) }
pub fn display_gen() -> u32 { DISPLAY_GEN.load(Ordering::Acquire) }
