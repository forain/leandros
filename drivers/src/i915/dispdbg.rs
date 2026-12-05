//! Display workaround replay (`dispwa.rs`) and the CCS hang trace (`i915.ccstrace=1`).
use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};

use super::dispwa;
use super::{ilog, Device, Mmio};

/// Apply the KBL display workarounds (Linux `gen9_init_clock_gating`), read-modify-write,
/// and log the values read back. Gen9.5 only; `i915.dispwa=0` skips.
pub(super) fn apply(d: &Device) {
    if !d.platform.family.is_gen95() { return; }
    if !dispwa::dispwa_enabled(super::opt("i915.dispwa")) {
        ilog!("kms: display workarounds skipped (i915.dispwa=0)");
        return;
    }
    let m: &Mmio = &d.mmio;
    let mut was = [0u32; 3];
    let mut now = [0u32; 3];
    for (i, w) in dispwa::KBL_DISPLAY_WAS.iter().enumerate() {
        was[i] = m.r(w.reg);
        m.w(w.reg, w.value(was[i]));
        now[i] = m.r(w.reg);
    }
    ilog!("kms: display WAs (gen9_init_clock_gating): CHICKEN_PAR1_1 0x{:08x}->0x{:08x} (WA #0390 hash bit15, Wa#828 bit3), CHICKEN_DCPR_1 0x{:08x}->0x{:08x} (MASK_WAKEMEM bit13), DISP_ARB_CTL 0x{:08x}->0x{:08x} (bits 31/15); readback {}",
          was[0], now[0], was[1], now[1], was[2], now[2], if dispwa::all_hold(now) { "ok" } else { "MISMATCH" });
}

// ── CCS trace ───────────────────────────────────────────────────────────────

static ON: AtomicBool = AtomicBool::new(false);
/// PIPE_FRMCOUNT_A at the last flip arm; `u32::MAX` = no flip waiting for its first vblank.
static ARM_FRM: AtomicU32 = AtomicU32::new(u32::MAX);

pub(super) fn trace_on() -> bool { ON.load(Ordering::Relaxed) }

/// One klog line, synchronously flushed to disk, when the context may sleep
/// (ioctl, flip worker, heartbeat). Skipped in IRQ/locked contexts.
pub(super) fn step(msg: impl FnOnce() -> alloc::string::String) {
    // IRQ / spin-locked contexts (the vblank IRQ arms flips): no allocation, no disk, no line;
    // the heartbeat still sees the flip.
    if !trace_on() || !crate::kenv::can_flush() { return; }
    super::dump(&msg());
    crate::kenv::klog_flush_sync();
}

/// The flip was armed: the next vblank is "the first after the flip".
pub(super) fn armed(m: &Mmio) {
    if trace_on() { ARM_FRM.store(m.r(super::hw::reg::PIPE_FRMCOUNT_A), Ordering::Relaxed); }
}

fn heartbeat(m: Mmio) {
    use super::hw::reg;
    let mut n = 0u32;
    loop {
        crate::kenv::sched::kthread::msleep(dispwa::HEARTBEAT_MS);
        n = n.wrapping_add(1);
        let fa = m.r(reg::PIPE_FRMCOUNT_A);
        let a = ARM_FRM.load(Ordering::Relaxed);
        if a != u32::MAX && fa != a {
            ARM_FRM.store(u32::MAX, Ordering::Relaxed);
            super::dump(&alloc::format!("ccstrace: first vblank after the flip (FRMCOUNT_A {} -> {})", a, fa));
        }
        super::dump(&alloc::format!(
            "ccstrace: hb {} FRM A/B {}/{} DSL A/B {}/{} SURFLIVE A 0x{:08x} DE_PIPE_IIR A/B 0x{:08x}/0x{:08x} CHICKEN_PAR1_1 0x{:08x}",
            n, fa, m.r(reg::PIPE_FRMCOUNT_A + 0x1000), m.r(reg::PIPEDSL_A) & 0x1FFF, m.r(reg::PIPEDSL_A + 0x1000) & 0x1FFF,
            m.r(super::kms::preg(super::kms::PLANE_SURFLIVE_1_A)), m.r(0x44408), m.r(0x44418),
            m.r(dispwa::CHICKEN_PAR1_1)));
        crate::kenv::klog_flush_sync();
    }
}

/// `i915.ccstrace=1`: arm the step trace and start the 250 ms heartbeat.
pub(super) fn init(d: &Device) {
    if !dispwa::ccstrace_enabled(super::opt("i915.ccstrace")) { return; }
    ON.store(true, Ordering::Relaxed);
    let m = d.mmio;
    let ok = crate::kenv::sched::kthread::spawn("i915-ccstrace", move || heartbeat(m)).is_some();
    ilog!("kms: i915.ccstrace=1: a klog line + synchronous flush per CCS step (addfb, plane programming, flip arm, first vblank), heartbeat every {} ms ({})",
          dispwa::HEARTBEAT_MS, if ok { "started" } else { "kthread failed" });
}
