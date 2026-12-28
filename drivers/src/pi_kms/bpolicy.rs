//! CRTC B / HDMI-A-2 policy for `pi.kms=2` (pure, host-tested): which modes the connector offers,
//! what the atomic check accepts, and DRM <-> `Mode` timing conversion.
//!
//! HDMI0 and HDMI1 share the HSM and BVB firmware clocks, which are never retuned under a live
//! HDMI0 (a retune would blank it). So CRTC B only runs a mode the sink lists whose pixel clock is
//! the one HDMI0 runs now; every other mode is refused by the atomic check and not offered.

use super::timing::{self, Mode, FLAG_PHSYNC, FLAG_PVSYNC};

pub const DRM_PHSYNC: u32 = 1 << 0;
pub const DRM_NHSYNC: u32 = 1 << 1;
pub const DRM_PVSYNC: u32 = 1 << 2;
pub const DRM_NVSYNC: u32 = 1 << 3;
/// Offered at most this many modes (`KmsConnInfo::modes`).
pub const OFFER_MAX: usize = 4;
/// UPM units reserved for the primary plane of CRTC B: pitch up to 16384 bytes (4096 pixels).
pub const UPM_PITCH_MAX: u32 = 16384;

/// A DRM timing (kHz, h/v = [active, sync_start, sync_end, total], DRM_MODE_FLAG_*) as a `Mode`.
/// Interlace, double scan, clock divide and any flag besides the four sync bits are refused.
pub fn from_drm(clock_khz: u32, h: [u16; 4], v: [u16; 4], flags: u32) -> Result<Mode, &'static str> {
    if flags & !(DRM_PHSYNC | DRM_NHSYNC | DRM_PVSYNC | DRM_NVSYNC) != 0 { return Err("interlaced / doublescan / other mode flags"); }
    Ok(Mode {
        clock_khz, hdisplay: h[0] as u32, hsync_start: h[1] as u32, hsync_end: h[2] as u32, htotal: h[3] as u32,
        vdisplay: v[0] as u32, vsync_start: v[1] as u32, vsync_end: v[2] as u32, vtotal: v[3] as u32,
        flags: if flags & DRM_PHSYNC != 0 { FLAG_PHSYNC } else { 0 } | if flags & DRM_PVSYNC != 0 { FLAG_PVSYNC } else { 0 }, vic: 0,
    })
}

/// `(clock_khz, h, v, DRM flags)` of a mode.
pub fn to_drm(m: &Mode) -> (u32, [u16; 4], [u16; 4], u32) {
    (m.clock_khz,
     [m.hdisplay as u16, m.hsync_start as u16, m.hsync_end as u16, m.htotal as u16],
     [m.vdisplay as u16, m.vsync_start as u16, m.vsync_end as u16, m.vtotal as u16],
     if m.flags & FLAG_PHSYNC != 0 { DRM_PHSYNC } else { DRM_NHSYNC } | if m.flags & FLAG_PVSYNC != 0 { DRM_PVSYNC } else { DRM_NVSYNC })
}

/// Same raster and clock (the VIC does not matter).
pub fn same_timing(a: &Mode, b: &Mode) -> bool { Mode { vic: 0, ..*a } == Mode { vic: 0, ..*b } }

/// Can `cand` run beside the live HDMI0 mode without retuning the shared clocks?
pub fn clock_compatible(live: &Mode, cand: &Mode) -> bool { live.clock_khz != 0 && live.clock_khz == cand.clock_khz }

/// The atomic check of a CRTC B mode: the matching entry of the sink's list (it carries the VIC), or why not.
pub fn check(connected: bool, live: Option<&Mode>, sink: &[Mode], cand: &Mode, ppc: u32) -> Result<Mode, &'static str> {
    if !connected { return Err("hdmi1 has no sink"); }
    let Some(live) = live else { return Err("hdmi0 mode unknown") };
    let Some(m) = sink.iter().find(|s| same_timing(s, cand)) else { return Err("the sink does not list the mode") };
    if !clock_compatible(live, m) { return Err("the pixel clock differs from hdmi0's (shared HSM/BVB clocks stay as they are)"); }
    if let Some(why) = timing::unsupported(m, ppc) { return Err(why); }
    Ok(*m)
}

/// The modes the connector reports: the sink's compatible ones, the one HDMI0 runs first, then by
/// area (largest first), at most `OFFER_MAX`.
pub fn offered(sink: &[Mode], live: Option<&Mode>, ppc: u32) -> ([Mode; OFFER_MAX], usize) {
    let mut out = [Mode::default(); OFFER_MAX];
    let Some(live) = live else { return (out, 0) };
    let mut ok: [Mode; 24] = [Mode::default(); 24];
    let mut n = 0;
    for m in sink {
        if n < ok.len() && clock_compatible(live, m) && timing::unsupported(m, ppc).is_none() && !ok[..n].iter().any(|o| same_timing(o, m)) { ok[n] = *m; n += 1; }
    }
    let key = |m: &Mode| (!same_timing(m, live) as u32, u32::MAX - m.hdisplay * m.vdisplay);
    ok[..n].sort_unstable_by_key(key);
    let k = n.min(OFFER_MAX);
    out[..k].copy_from_slice(&ok[..k]);
    (out, k)
}

/// May a framebuffer window be the primary of CRTC B? (`dlist::bo_fits` rules plus the UPM reservation.)
pub fn fb_ok(w: u32, h: u32, phys: u64, pitch: u32) -> bool {
    super::dlist::bo_fits(w, h, phys, pitch) && pitch <= UPM_PITCH_MAX
}

/// Physical size in mm from EDID block 0 (bytes 21/22 are cm; 0 = unknown / projector).
pub fn edid_size_mm(e: &[u8]) -> (u32, u32) {
    if e.len() < 128 { return (0, 0); }
    (e[21] as u32 * 10, e[22] as u32 * 10)
}

/// The EDID-list mode a DRM timing from our own connector mode list names: exact clock, h and v
/// timings and sync polarities (a mode we did not list is refused).
pub fn match_drm(modes: &[Mode], clock_khz: u32, h: [u16; 4], v: [u16; 4], flags: u32) -> Option<Mode> {
    modes.iter().find(|m| to_drm(m) == (clock_khz, h, v, flags)).copied()
}

/// True when `m` is larger than the boot (adopted) mode in either dimension.
pub fn larger_than_boot(m: &Mode, boot: &Mode) -> bool { m.hdisplay > boot.hdisplay || m.vdisplay > boot.vdisplay }

/// Largest surface dimension the COSMIC wgpu clients (greeter, panel, applets) can configure on the
/// V3D Vulkan driver. Root cause of the old "bigger than boot" guard (lane pibigmode): Mesa 25.3.6
/// v3dv reported `maxImageDimension2D` 4096, below wgpu's `Limits::default()` (8192), so iced_wgpu's
/// device request fell back to `Limits::downlevel_defaults()` (2048) and `Surface::configure` for a
/// bigger surface was a fatal validation error. Lane v3d7680 (ports/mesa patch 0004 + gpu-env
/// `V3D_WEBGPU_OVERRIDE=1`) makes v3dv report 8192 and render up to 7680 on V3D 7.1, so the cap is
/// the V3D 7.1 framebuffer limit.
pub const CLIENT_MAX_DIM: u32 = 7680;

/// A mode the HDMI0 pipe must not switch to: it exceeds `CLIENT_MAX_DIM` in a dimension AND is larger
/// than the boot mode (a boot mode that already exceeds it is kept, it exists anyway). `allow_big`
/// (`pi.kms.big=1`) disables the refusal for stacks whose clients do not hit the cap.
pub fn refused_big(m: &Mode, boot: &Mode, allow_big: bool) -> bool {
    !allow_big && (m.hdisplay > CLIENT_MAX_DIM || m.vdisplay > CLIENT_MAX_DIM) && larger_than_boot(m, boot)
}

// ---- IN_FENCE_FD fast path (`queue_fenced`) and the console hand-off ----

/// Most in-fences one commit may carry (`KmsPipe::queue_fenced`).
pub const MAX_IN_FENCES: usize = 8;
/// How long the worker waits the fences of one flip before it arms the flip anyway.
pub const FENCE_TIMEOUT_NS: u64 = 5_000_000_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FenceErr { Inval, Busy, NoDev }

/// May a fenced commit be taken? `fenced`: one already waits; `flipping`: a list is still latching.
pub fn fence_admit(nids: usize, fenced: bool, flipping: bool, up: bool) -> Result<(), FenceErr> {
    if nids == 0 || nids > MAX_IN_FENCES { return Err(FenceErr::Inval); }
    if !up { return Err(FenceErr::NoDev); }
    if fenced || flipping { return Err(FenceErr::Busy); }
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FenceWait { Signalled, TimedOut, Interrupted }

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FenceAct { Arm, ArmLate, Rewait, Drop }

/// What the worker does once its fence wait returned. `live`: the commit is still the pending one
/// (the pipe was not disabled / unplugged / restored meanwhile).
pub fn fence_outcome(live: bool, w: FenceWait) -> FenceAct {
    if !live { return FenceAct::Drop; }
    match w { FenceWait::Signalled => FenceAct::Arm, FenceWait::TimedOut => FenceAct::ArmLate, FenceWait::Interrupted => FenceAct::Rewait }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Restore { Nothing, Blank, Skip }

/// `console_restore` on CRTC B: blank a lit pipe; with a lock held by the interrupted context skip.
pub fn restore_plan(up: bool, locks_free: bool) -> Restore {
    if !up { Restore::Nothing } else if locks_free { Restore::Blank } else { Restore::Skip }
}

/// Whether HDMI-A-1 is reported connected. An empty port 0 is reported so only while HDMI-A-2 has a
/// usable sink: a machine without any monitor keeps one display, and an unread port counts as connected.
pub fn conn_a(known: bool, connected: bool, b_usable: bool) -> bool { !known || connected || !b_usable }
