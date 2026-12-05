//! `pi_kms` counters and the text appended to `/proc/leandros_hvs`.

use alloc::string::String;
use core::fmt::Write;
use core::sync::atomic::{AtomicU32, AtomicU64, Ordering::Relaxed};
use spin::Mutex;

pub static LEVEL: AtomicU32 = AtomicU32::new(0);
/// 0 not initialised, 1 adopted and live, 2 dead (fell back).
pub static LIVE: AtomicU32 = AtomicU32::new(0);
pub static FLIPS: AtomicU64 = AtomicU64::new(0);
/// Flips whose list was seen as latched by the HVS (DL.LACT == head).
pub static LATCHED: AtomicU64 = AtomicU64::new(0);
pub static EVENTS: AtomicU64 = AtomicU64::new(0);
pub static IRQS: AtomicU64 = AtomicU64::new(0);
/// Latches noticed by the safety poll rather than the interrupt.
pub static POLLED: AtomicU64 = AtomicU64::new(0);
pub static LATE: AtomicU64 = AtomicU64::new(0);
pub static COPY_FALLBACKS: AtomicU64 = AtomicU64::new(0);
pub static LAST_VBL_SEQ: AtomicU32 = AtomicU32::new(0);
pub static UPM_USED: AtomicU32 = AtomicU32::new(0);
/// Lists built for a plane change, overlay sets, cursor image loads / fast moves (POS0 only) / list rebuilds.
pub static PLANE_LISTS: AtomicU64 = AtomicU64::new(0);
pub static OVL_SETS: AtomicU64 = AtomicU64::new(0);
pub static CURSOR_SETS: AtomicU64 = AtomicU64::new(0);
pub static CURSOR_MOVES: AtomicU64 = AtomicU64::new(0);
pub static CURSOR_REBUILDS: AtomicU64 = AtomicU64::new(0);
/// Slot order (bottom first, digits) of the last overlay-bearing list built for CRTC A, and zpos changes that reordered it.
pub static LIST_ORDER: AtomicU32 = AtomicU32::new(0);
pub static ZPOS_REORDERS: AtomicU64 = AtomicU64::new(0);
pub static DLIST_USED: AtomicU32 = AtomicU32::new(0);
pub static DLIST_TOTAL: AtomicU32 = AtomicU32::new(0);
/// EDID mode list (names), modeset count, and whether NOTIFY_DISPLAY_DONE is sent before the first modeset.
pub static MODES: Mutex<String> = Mutex::new(String::new());
pub static MODESETS: AtomicU64 = AtomicU64::new(0);
/// `pi.kms.big=1`: modes above the wgpu clients' 2048 cap (and the boot mode) allowed.
pub static KNOB_BIG: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);
pub static KNOB_NOTIFY: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(true);
pub static LAST_ERR: Mutex<String> = Mutex::new(String::new());
pub static MODE: Mutex<String> = Mutex::new(String::new());

pub fn set_err(s: &str) { *LAST_ERR.lock() = String::from(s); }

pub fn text(out: &mut String) {
    let live = LIVE.load(Relaxed);
    if LEVEL.load(Relaxed) == 0 { out.push_str("pikms: off (pi.kms=1 enables the adopt path)\n"); return; }
    let _ = writeln!(out, "pikms: level={} state={} mode={}", LEVEL.load(Relaxed),
        match live { 1 => "live", 2 => "dead", _ => "not-adopted" }, MODE.lock().as_str());
    let _ = writeln!(out, "pikms: flips={} latched_by_hvs={} events={} irqs={} polled_latches={} late={} copy_fallbacks={} last_vbl_seq={}",
        FLIPS.load(Relaxed), LATCHED.load(Relaxed), EVENTS.load(Relaxed), IRQS.load(Relaxed), POLLED.load(Relaxed),
        LATE.load(Relaxed), COPY_FALLBACKS.load(Relaxed), LAST_VBL_SEQ.load(Relaxed));
    if LEVEL.load(Relaxed) >= 2 {
        let _ = writeln!(out, "pikms: modesets={} modes: {}", MODESETS.load(Relaxed), MODES.lock().as_str());
    }
    if LEVEL.load(Relaxed) >= 2 { super::hotplug::text(out); super::crtcb::text(out); }
    let _ = writeln!(out, "pikms: planes: lists={} overlay_sets={} cursor_sets={} cursor_moves_pos0={} cursor_rebuilds={} upm_units_used={}/{} list_order={:03} zpos_reorders={}",
        PLANE_LISTS.load(Relaxed), OVL_SETS.load(Relaxed), CURSOR_SETS.load(Relaxed), CURSOR_MOVES.load(Relaxed), CURSOR_REBUILDS.load(Relaxed), UPM_USED.load(Relaxed), 1024, LIST_ORDER.load(Relaxed), ZPOS_REORDERS.load(Relaxed));
    let _ = writeln!(out, "pikms: dlist_words_used={}/{} last_error={}", DLIST_USED.load(Relaxed), DLIST_TOTAL.load(Relaxed),
        match LAST_ERR.lock().as_str() { "" => "none", e => e });
}
