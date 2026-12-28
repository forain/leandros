//! Firmware clocks a Pi 5 HDMI modeset needs (pure rate policy, host-tested). There is no pixel
//! clock on the BCM2712: the TMDS clock comes from the PHY PLL + rate manager, and the firmware
//! provides the HDMI state machine clock (HSM, id 13, "M2MC") and the pixel bridge clock (BVB,
//! id 14). The calls themselves (`SET_CLOCK_RATE` 0x00038002 with {id, hz, skip_turbo}, ...) go
//! through the mailbox in `hdmi.rs`; tag numbers are in `rpi_mailbox.rs`.

use super::timing;

pub const CLK_HSM: u32 = 13;
pub const CLK_BVB: u32 = 14;
/// HVS "core" and "disp" clocks (`vc4-kms-v3d-pi5` overlay).
pub const CLK_HVS_CORE: u32 = 4;
pub const CLK_HVS_DISP: u32 = 16;

/// What to ask the firmware for one TMDS rate.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Plan { pub hsm_hz: u64, pub bvb_hz: u64 }

pub fn plan(tmds_hz: u64) -> Plan { Plan { hsm_hz: timing::hsm_rate_hz(tmds_hz), bvb_hz: timing::bvb_rate_hz(tmds_hz) } }

/// The rates that serve a port at `tmds_hz` and the other one at `other_hz` (0 = it is off): both share HSM and BVB, and
/// Linux gives such a clock the highest of the minimum rates its users ask for.
pub fn plan_both(tmds_hz: u64, other_hz: u64) -> Plan { plan(tmds_hz.max(other_hz)) }

/// Value words of `SET_CLOCK_RATE`: {id, rate, skip_turbo}. The rate is a 32-bit Hz value.
pub fn set_rate_vals(id: u32, hz: u64) -> [u32; 3] { [id, hz.min(u32::MAX as u64) as u32, 0] }
/// Value words of `SET_CLOCK_STATE`: {id, state}; bit 0 on, bit 1 = clock may be missing.
pub fn set_state_vals(id: u32, on: bool) -> [u32; 3] { [id, if on { 1 } else { 0 }, 0] }

/// Clamp a wanted rate to what the firmware reports (`max_hz` 0 = unknown, no clamp).
pub fn clamp(want_hz: u64, max_hz: u64) -> u64 { if max_hz == 0 { want_hz } else { want_hz.min(max_hz) } }

/// Raise-only policy: HSM is only ever raised, so a modeset to a smaller mode never drops it below
/// what the audio or the boot mode (still being scanned until the switch) needs. Returns the rate
/// to request, or None when the current rate already serves.
pub fn hsm_request(current_hz: u64, want_hz: u64) -> Option<u64> {
    if current_hz != 0 && current_hz >= want_hz { None } else { Some(want_hz) }
}

/// Lowering policy: after a modeset to a smaller mode has been verified, HSM goes back down to what
/// that mode needs (`want_hz`) so it does not stay at the boot rate. Only when the current rate is more
/// than 2 % above the want (the firmware reports 150 MHz for the 149.985 MHz of 1080p60, which is
/// not worth a request) and the current rate is known.
pub fn hsm_lower(current_hz: u64, want_hz: u64) -> Option<u64> {
    if current_hz != 0 && current_hz > want_hz + want_hz / 50 { Some(want_hz) } else { None }
}
