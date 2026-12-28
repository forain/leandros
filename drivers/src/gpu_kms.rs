//! The KMS half of a GPU backend that lives in another crate: what lets the
//! single synthetic CRTC/plane of `drm_device_interface` scan out buffers the
//! backend owns (today the NVIDIA nouveau-UAPI layer, `nvidia_rm::uapi_kms`).
//!
//! WHY A SECOND SEAM. `gpu_uapi` is the render half (driver-private ioctls,
//! GEM handles, PRIME, fences). KMS is the DRM core's (ioctl nr < 0x40), and
//! the object model — one connector, one CRTC, one primary plane, atomic
//! properties, page-flip events, DRM master, the console hand-off — already
//! exists for virtio-gpu and the plain GOP framebuffer. What a backend adds is
//! narrow: wrap one of its GEM handles in a framebuffer (ADDFB/ADDFB2), put a
//! framebuffer on the screen (a copy-engine blit into the boot loader's
//! surface on NVIDIA: no modeset), forget a framebuffer (RMFB / its creator
//! closed). Kept apart from `UapiBackend` so the render half can change
//! without touching this one.
//!
//! UNREGISTERED (every QEMU build, and the PC when `nvrm.kms=0` or the copy
//! engine path could not be verified) every hook is one relaxed load and the
//! existing paths run exactly as before: dumb buffers keep their CPU copy into
//! the GOP surface, IN_FORMATS is not advertised, the cursor plane stays.
//!
//! CALLING RULES. Every hook runs in task context (the ioctl's thread, or the
//! closing process), with NO DRM lock held: the backend sleeps on its own
//! locks and on RM calls. `present` returns once the pixels are in the scanout
//! surface (the DRM layer then queues the flip event, which the 100 Hz tick
//! delivers — the synthetic vblank).
//!
//! TWO OPTIONAL HALVES (lane kmscursor), registered separately so a backend
//! that has neither (NVIDIA) is untouched:
//!   * `KmsFlip` — real-vblank flips. The atomic/PAGE_FLIP ioctl only QUEUES
//!     the flip (`queue`) and returns; the backend arms it once the render
//!     fence signalled and completes the commit's event itself, at the vblank
//!     that latched it, through `drm_device_interface::ext_event_complete`
//!     (any context). A commit while one is still pending gets EBUSY
//!     (nonblocking) or waits (blocking), as Linux. `present` stays the
//!     synchronous path for SETCRTC.
//!   * `KmsCursor` — a hardware cursor plane: the DRM cursor plane is exposed
//!     while a backend is registered only when this is.

use crate::fx16::Fx16;
use core::sync::atomic::{AtomicBool, AtomicPtr, Ordering};

use crate::DriverError;

/// What `fb_create` is asked to wrap (ADDFB2's plane 0).
#[derive(Clone, Copy, Debug)]
pub struct KmsFbReq {
    pub handle: u32,
    pub width: u32,
    pub height: u32,
    pub pitch: u32,
    pub offset: u32,
    pub fourcc: u32,
    /// `Some` when the caller passed DRM_MODE_FB_MODIFIERS.
    pub modifier: Option<u64>,
    /// ADDFB2's plane 1 (a CCS aux plane): handle, pitch, offset; 0 when absent.
    pub handle1: u32,
    pub pitch1: u32,
    pub offset1: u32,
}

pub struct KmsBackend {
    /// Short name for log lines ("nvidia-ce").
    pub name: &'static str,
    /// The one mode the scanout has: (width, height, refresh Hz). Any other
    /// mode is refused (there is no modeset).
    pub mode: fn() -> (u32, u32, u32),
    /// Modifiers IN_FORMATS advertises for every format (LINEAR first).
    pub modifiers: &'static [u64],
    /// ADDFB/ADDFB2 of a GEM handle. `None`: not one of the backend's handles
    /// (the DRM layer's own dumb/blob paths take it). `Some(Ok(token))`: a
    /// backend framebuffer, presented and destroyed through `token` (nonzero).
    pub fb_create: fn(req: &KmsFbReq, open_id: u32) -> Option<Result<u32, DriverError>>,
    /// The framebuffer went away (RMFB, or its creator closed).
    pub fb_destroy: fn(token: u32),
    /// Put `token` on screen: copy from (src_x, src_y) of the framebuffer to
    /// the top-left of the scanout, the whole visible area, or only `rects`
    /// (FB_DAMAGE_CLIPS: x1, y1, x2, y2 in framebuffer coordinates, half
    /// open) when given. Returns once the copy has completed.
    pub present: fn(token: u32, src_x: u32, src_y: u32, rects: Option<&[(i32, i32, i32, i32)]>) -> Result<(), DriverError>,
    /// For a backend that flips the plane to its own buffers (i915) rather
    /// than copying into the boot loader's surface: put the boot loader's
    /// surface back on screen because the console owns the scanout again.
    /// Must be lock-free (called from the panic path). `None`: the console's
    /// surface is always the one on screen (copy backends).
    pub console_restore: Option<fn()>,
    /// Byte size of the backend's own GEM object `handle` of `open_id` (no
    /// reference taken), `None` when it is not one of the backend's handles.
    /// What ADDFB2 checks every plane against (Linux `drm_gem_fb_size_check`).
    /// Handles the DRM layer's own dumb/blob BOs cover need no hook. A backend
    /// with `bo_size: None` cannot have multi-plane framebuffers on its handles:
    /// the DRM layer refuses them rather than skipping the check.
    pub bo_size: Option<fn(handle: u32, open_id: u32) -> Option<u64>>,
}

static KMS: AtomicPtr<KmsBackend> = AtomicPtr::new(core::ptr::null_mut());

/// Real-vblank flips (see the module note). Every hook: task context, no DRM
/// lock held, except `busy` (any context, lock-free).
pub struct KmsFlip {
    /// Queue `token` for scanout from (src_x, src_y); `ev` (nonzero) is the
    /// event cookie to complete when the flip has latched. Validation errors
    /// come back here; a flip whose fence never signals is dropped later
    /// (its event still completes).
    pub queue: fn(token: u32, src_x: u32, src_y: u32, ev: u32) -> Result<(), DriverError>,
    /// A commit that flipped nothing (cursor only, or no change): complete
    /// `ev` at the next vblank.
    pub event: fn(ev: u32),
    /// A flip or event is queued or armed and has not completed.
    pub busy: fn() -> bool,
    /// Wait (task context, bounded) until not `busy`. False on timeout.
    pub wait_idle: fn(timeout_ns: u64) -> bool,
    /// `queue` as an ASYNCHRONOUS flip (DRM_MODE_PAGE_FLIP_ASYNC): the new
    /// surface is scanned out at once, mid-frame (tearing allowed); `ev`
    /// still completes at the next vblank. `None`: not supported (EINVAL).
    pub queue_async: Option<fn(token: u32, src_x: u32, src_y: u32, ev: u32) -> Result<(), DriverError>>,
    /// The hardware vblank counter and the monotonic time of the latest
    /// vblank start (DRM_IOCTL_WAIT_VBLANK / CRTC_GET_SEQUENCE). `None`: the
    /// DRM layer's own 60 Hz synthetic counter answers.
    pub frame: Option<fn() -> (u32, u64)>,
    /// Task context: sleep until the counter reaches `target` (wrapping
    /// compare), at most `timeout_ns`; the (counter, time) seen, or `None`
    /// on timeout.
    pub wait_frame: Option<fn(target: u32, timeout_ns: u64) -> Option<(u32, u64)>>,
    /// Turn the pipe's vblank interrupt on / off (`drm_vblank` refcount 0 <-> 1;
    /// any context, lock-free of the DRM layer). Returns true when an interrupt
    /// drives `drm_vblank::vblank_handle` (the layer then only polls as a
    /// fallback); false = no interrupt, the layer's 60 Hz timer is the source.
    /// `None`: the same as always false.
    pub vblank_enable: Option<fn(on: bool) -> bool>,
    /// `queue` for a commit whose IN_FENCE_FD fences (`ids`, at most 8) are not
    /// signalled yet: returns at once; the backend's worker waits them, then
    /// arms the flip. The commit stays pending (the next nonblocking commit
    /// gets EBUSY) until the fences signal, as Linux; only a framebuffer
    /// teardown or the console hand-off cancels it. `None`: the DRM layer
    /// waits the fences in the ioctl.
    pub queue_fenced: Option<fn(token: u32, src_x: u32, src_y: u32, ev: u32, ids: &[u64]) -> Result<(), DriverError>>,
    /// Everything `queue` (`asyn`: `queue_async`) refuses about the framebuffer, without queueing:
    /// the core asks before it applies any part of a commit, so a multi-CRTC commit pipe A cannot
    /// take changes nothing (Linux `atomic_check`). `None`: nothing beyond the core's own checks.
    pub flip_check: Option<fn(token: u32, src_x: u32, src_y: u32, asyn: bool) -> Result<(), DriverError>>,
}

/// Where a cursor image comes from: a backend framebuffer (`token`), or the
/// DRM layer's own physically contiguous buffer (`phys`, a dumb buffer).
#[derive(Clone, Copy, Debug)]
pub struct KmsCursorSrc {
    pub token: u32,
    pub phys: u64,
    pub pitch: u32,
    pub width: u32,
    pub height: u32,
}

/// A hardware cursor plane (ARGB8888). Task context, no DRM lock held.
pub struct KmsCursor {
    /// DRM_CAP_CURSOR_WIDTH/HEIGHT: the (square) size `set` takes.
    pub size: u32,
    /// Load a new image and show it with its top-left at (x, y) (CRTC
    /// coordinates, may be negative). False: refused, nothing changed.
    pub set: fn(src: &KmsCursorSrc, x: i32, y: i32) -> bool,
    /// Same image, new position.
    pub move_to: fn(x: i32, y: i32),
    pub hide: fn(),
}

static FLIP: AtomicPtr<KmsFlip> = AtomicPtr::new(core::ptr::null_mut());
static CURSOR: AtomicPtr<KmsCursor> = AtomicPtr::new(core::ptr::null_mut());

/// Which plane a per-plane format query is about.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KmsPlaneKind { Primary, Overlay, Cursor }

/// A plane by role: its CRTC index (0 = the first pipe) and, for an overlay,
/// its index on that CRTC.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct KmsPlaneSel {
    pub kind: KmsPlaneKind,
    pub crtc: usize,
    pub index: usize,
}

/// Per-plane format tables (Linux `drm_universal_plane_init` formats +
/// `format_mod_supported`). Optional: with none registered every plane keeps
/// the legacy list (XR24/AR24, `KmsBackend::modifiers` for every format), so
/// the existing backends are unchanged. A backend that wants planes with
/// different formats (YUV on overlays, say) registers this next to `register`.
pub struct KmsPlaneFmts {
    /// The plane's formats and format x modifier table (`PlaneFmts`: bit i of a
    /// modifier's mask = formats[i]). `None`: the legacy list for that plane.
    pub table: fn(sel: KmsPlaneSel) -> Option<crate::drm_fmt::PlaneFmts>,
    /// Linux `drm_plane_funcs.format_mod_supported`: sees the full modifier
    /// (parameter bits included). `None`: answer from `table`.
    pub format_mod_supported: Option<fn(sel: KmsPlaneSel, fourcc: u32, modifier: u64) -> bool>,
}

static PLANE_FMTS: AtomicPtr<KmsPlaneFmts> = AtomicPtr::new(core::ptr::null_mut());

pub fn register_plane_fmts(f: &'static KmsPlaneFmts) {
    PLANE_FMTS.store(f as *const KmsPlaneFmts as *mut KmsPlaneFmts, Ordering::Release);
}

#[inline]
pub fn plane_fmts() -> Option<&'static KmsPlaneFmts> {
    let p = PLANE_FMTS.load(Ordering::Acquire);
    if p.is_null() { None } else { Some(unsafe { &*p }) }
}

/// Install the real-vblank flip half (before `register`).
pub fn register_flip(f: &'static KmsFlip) {
    FLIP.store(f as *const KmsFlip as *mut KmsFlip, Ordering::Release);
}

/// Install the hardware cursor half (before `register`).
pub fn register_cursor(c: &'static KmsCursor) {
    CURSOR.store(c as *const KmsCursor as *mut KmsCursor, Ordering::Release);
}

/// The flip half, while a backend is registered.
#[inline]
pub fn flip() -> Option<&'static KmsFlip> {
    if !active() { return None; }
    let p = FLIP.load(Ordering::Acquire);
    if p.is_null() { None } else { Some(unsafe { &*p }) }
}

/// The cursor half, while a backend is registered.
#[inline]
pub fn cursor() -> Option<&'static KmsCursor> {
    if !active() { return None; }
    let p = CURSOR.load(Ordering::Acquire);
    if p.is_null() { None } else { Some(unsafe { &*p }) }
}

/// Is the DRM cursor plane exposed? Always without a backend (virtio-gpu's
/// host cursor), only with a cursor half with one.
#[inline]
pub fn cursor_plane_exposed() -> bool {
    !active() || cursor().is_some()
}

/// Install the KMS backend. Called once, from the driver, when its scanout
/// path is verified.
pub fn register(b: &'static KmsBackend) {
    KMS.store(b as *const KmsBackend as *mut KmsBackend, Ordering::Release);
}

#[inline]
pub fn backend() -> Option<&'static KmsBackend> {
    let p = KMS.load(Ordering::Acquire);
    if p.is_null() { None } else { Some(unsafe { &*p }) }
}

#[inline]
pub fn active() -> bool {
    !KMS.load(Ordering::Relaxed).is_null()
}

/// The fixed scanout mode while a backend is registered.
pub fn fixed_mode() -> Option<(u32, u32, u32)> {
    backend().map(|b| (b.mode)())
}

/// May the CRTC be given a `w` x `h` mode? Always while no backend is
/// registered (the existing paths scale); only the scanout's own mode while
/// one is.
pub fn mode_allowed(w: u32, h: u32) -> bool {
    match fixed_mode() {
        Some((mw, mh, _)) => w == mw && h == mh,
        None => true,
    }
}

/// The console owns the scanout again: let a flipping backend put the boot
/// loader's surface back. Lock-free.
pub fn console_restore() {
    if let Some(f) = backend().and_then(|b| b.console_restore) { f(); }
    // Only the extra pipes' lock-free hooks here (panic path, kexec, VT revoke).
    for n in 1..=2 { if let Some(f) = pipe_x(n).and_then(|p| p.console_restore) { f(); } }
}

/// The extra pipes' share of the console hand-off for TASK-context callers: their
/// `console_restore`, else `disable` while lit (`mode`/`disable` may lock or sleep).
/// A no-op without extra pipes.
pub fn console_restore_extras() {
    for n in 1..=2 {
        if let Some(p) = pipe_x(n) {
            match p.console_restore {
                Some(f) => f(),
                None => if (p.mode)().is_some() { (p.disable)() },
            }
        }
    }
}

// ── Extra connectors (lane lapdisp) ─────────────────────────────────────────
//
// A backend with physical outputs beside its scanout (i915: the HDMI and
// DP/USB-C ports) lists them as extra connectors after connector 1. They have
// no CRTC yet (possible_crtcs 0, encoder unbound), so a compositor enumerates
// them with their true status and EDID modes but cannot light them: inert
// until a second-pipe modeset exists. Unregistered: nothing changes.

/// First extra connector id; extra encoder `i` is `EXT_ENC_BASE + i`. Clear of
/// the property ids (40..=70) and of the single CRTC/connector/encoder (1).
pub const EXT_CONN_BASE: u32 = 0x100;
pub const EXT_ENC_BASE: u32 = 0x180;
pub const EXT_MAX: usize = 8;

/// One timing, DRM units (kHz, pixels, lines; flags = DRM_MODE_FLAG_*).
#[derive(Clone, Copy, Default, Debug)]
pub struct KmsTiming {
    pub clock_khz: u32,
    pub h: [u16; 4],
    pub v: [u16; 4],
    pub flags: u32,
}

#[derive(Clone, Copy, Default, Debug)]
pub struct KmsConnInfo {
    /// DRM_MODE_CONNECTOR_* (10 DisplayPort, 11 HDMI-A).
    pub conn_type: u32,
    pub type_id: u32,
    /// DRM_MODE_ENCODER_* for its encoder (2 TMDS, as Linux i915 for DP/HDMI).
    pub enc_type: u32,
    pub connected: bool,
    pub mm_w: u32,
    pub mm_h: u32,
    pub modes: [KmsTiming; 32],
    pub nmodes: usize,
    /// EDID block 0 as read over DDC/AUX (`[[u8; 16]; 8]` = 128 bytes, kept
    /// nested so `Default` derives); `edid_len` 0 = none / invalid.
    pub edid: [[u8; 16]; 8],
    pub edid_len: usize,
    /// EDID extension blocks 1..=3 (up to 3 x 128 bytes, appended after block 0);
    /// `edid_ext_len` 0 = none. Only meaningful with `edid_len` 128.
    pub edid_ext: [[u8; 16]; 24],
    pub edid_ext_len: usize,
}

impl KmsConnInfo {
    /// Whether anything a compositor reads from GETCONNECTOR differs: state, size, EDID bytes or the
    /// mode list (Linux bumps `epoch_counter` on any of these, so swapping two monitors with the same
    /// mode count still sends a uevent).
    pub fn differs(&self, o: &KmsConnInfo) -> bool {
        if self.connected != o.connected || self.nmodes != o.nmodes || self.mm_w != o.mm_w || self.mm_h != o.mm_h
            || self.edid_len != o.edid_len || self.edid_ext_len != o.edid_ext_len || self.edid != o.edid
            || self.edid_ext[..] != o.edid_ext[..] { return true; }
        self.modes[..self.nmodes].iter().zip(&o.modes[..o.nmodes]).any(|(a, b)|
            a.clock_khz != b.clock_khz || a.h != b.h || a.v != b.v || a.flags != b.flags)
    }
    /// The raw EDID bytes (block 0 then any extension blocks), empty when the
    /// sink gave no valid one.
    pub fn edid_vec(&self) -> alloc::vec::Vec<u8> {
        if self.edid_len == 0 { return alloc::vec::Vec::new(); }
        let mut v: alloc::vec::Vec<u8> = self.edid.iter().flatten().copied().take(self.edid_len.min(128)).collect();
        if self.edid_len >= 128 {
            v.extend(self.edid_ext.iter().flatten().copied().take(self.edid_ext_len.min(384)));
        }
        v
    }
    /// Set every EDID block (128..=512 bytes, a multiple of 128; excess is dropped).
    pub fn set_edid_blocks(&mut self, e: &[u8]) {
        if e.len() < 128 { return; }
        let mut b0 = [0u8; 128];
        b0.copy_from_slice(&e[..128]);
        self.set_edid(&b0);
        let ext = &e[128..e.len().min(512)];
        let n = ext.len() / 128 * 128;
        for (k, c) in self.edid_ext.iter_mut().enumerate() {
            if k * 16 + 16 <= n { c.copy_from_slice(&ext[k * 16..k * 16 + 16]); } else { *c = [0; 16]; }
        }
        self.edid_ext_len = n;
    }
    pub fn set_edid(&mut self, e: &[u8; 128]) {
        for (k, c) in self.edid.iter_mut().enumerate() { c.copy_from_slice(&e[k * 16..k * 16 + 16]); }
        self.edid_len = 128;
        self.edid_ext_len = 0;
    }
}

pub struct KmsOutputs {
    pub count: fn() -> usize,
    /// Task context, no DRM lock held (GETCONNECTOR): may probe the port.
    pub info: fn(idx: usize) -> Option<KmsConnInfo>,
    /// Lock-free cached view (GETENCODER / GETRESOURCES, under the DRM lock).
    pub cached: fn(idx: usize) -> Option<KmsConnInfo>,
    /// Possible-CRTC bitmask of extra `idx` (0: no CRTC can drive it).
    pub crtc_mask: fn(idx: usize) -> u32,
}

static INTERNAL_PANEL: AtomicBool = AtomicBool::new(false);

/// The backend scans out an internal panel (eDP): connector 1 reports eDP.
pub fn set_internal_panel(v: bool) { INTERNAL_PANEL.store(v, Ordering::Release); }
pub fn internal_panel() -> bool { INTERNAL_PANEL.load(Ordering::Acquire) }

/// The internal panel's EDID read over its AUX channel, and its preferred
/// timing when that matches the native mode the pipe runs.
static PANEL_EDID: spin::Mutex<Option<alloc::vec::Vec<u8>>> = spin::Mutex::new(None);
static PANEL_TIMING: spin::Mutex<Option<KmsTiming>> = spin::Mutex::new(None);
pub fn set_panel_edid(e: alloc::vec::Vec<u8>, t: Option<KmsTiming>) { *PANEL_EDID.lock() = Some(e); *PANEL_TIMING.lock() = t; }
pub fn panel_edid() -> Option<alloc::vec::Vec<u8>> { PANEL_EDID.lock().clone() }
pub fn panel_timing() -> Option<KmsTiming> { *PANEL_TIMING.lock() }

/// Possible-CRTC mask of extra `idx`, 0 when no backend/CRTC.
pub fn ext_crtc_mask(idx: usize) -> u32 { outputs().map_or(0, |o| (o.crtc_mask)(idx)) | pipe2_mask(idx) }

static OUTPUTS: AtomicPtr<KmsOutputs> = AtomicPtr::new(core::ptr::null_mut());

/// Test hook behind DRM_DEBUG_FAKE_HPD with an argument (`ddi | event << 8`):
/// the driver's simulated sink plug / unplug / short pulse. 0 = none.
static FAKE_HPD_HOOK: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);
pub fn register_fake_hpd(f: fn(u32, u32)) { FAKE_HPD_HOOK.store(f as usize, Ordering::Release); }
/// The module build's hook (an `extern "C"` trampoline in the module; its module is pinned by the KMS registration).
static FAKE_HPD_HOOK_C: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);
pub fn register_fake_hpd_c(f: extern "C" fn(u32, u32)) { FAKE_HPD_HOOK_C.store(f as usize, Ordering::Release); }
/// Run the registered hook; false when the driver has none.
pub fn fake_hpd(ddi: u32, ev: u32) -> bool {
    let c = FAKE_HPD_HOOK_C.load(Ordering::Acquire);
    if c != 0 {
        // SAFETY: only `register_fake_hpd_c` stores here, always an `extern "C" fn(u32, u32)`.
        let f: extern "C" fn(u32, u32) = unsafe { core::mem::transmute(c) };
        f(ddi, ev);
        return true;
    }
    let h = FAKE_HPD_HOOK.load(Ordering::Acquire);
    if h == 0 { return false; }
    // SAFETY: only `register_fake_hpd` stores here, always a `fn(u32, u32)`.
    let f: fn(u32, u32) = unsafe { core::mem::transmute(h) };
    f(ddi, ev);
    true
}

pub fn register_outputs(o: &'static KmsOutputs) {
    OUTPUTS.store(o as *const KmsOutputs as *mut KmsOutputs, Ordering::Release);
}

pub fn outputs() -> Option<&'static KmsOutputs> {
    let p = OUTPUTS.load(Ordering::Acquire);
    if p.is_null() { None } else { Some(unsafe { &*p }) }
}

/// Number of extra connectors (0 when none registered).
pub fn ext_count() -> usize { outputs().map_or(0, |o| (o.count)().min(EXT_MAX)) }

/// `id` -> extra index when `id` is `base + i` for a registered extra.
pub fn ext_index(id: u32, base: u32) -> Option<usize> {
    let i = id.checked_sub(base)? as usize;
    if i < ext_count() { Some(i) } else { None }
}

// ── extra pipes (lane lapdisp C1, multicrtc) ────────────────────────────────

/// An extra CRTC's backend hooks (CRTC 2 = pipe B, CRTC 3 = pipe C). Pipe A's
/// `KmsBackend`/`KmsFlip` stay as they are; a backend with more pipes
/// registers one of these per extra pipe beside them. Every hook runs in task
/// context with no DRM lock held, except `busy` (any context, lock-free).
/// The optional hooks are appended (kmod ABI: size-gated).
pub struct KmsPipe {
    pub name: &'static str,
    /// Light extra connector `conn_idx` with `t`.
    pub modeset: fn(conn_idx: usize, t: &KmsTiming) -> Result<(), DriverError>,
    /// Turn the pipe off.
    pub disable: fn(),
    /// Queue `token` for scanout; `ev` (nonzero) completes when it latched.
    pub queue: fn(token: u32, src_x: u32, src_y: u32, ev: u32) -> Result<(), DriverError>,
    /// A commit that flipped nothing: complete `ev` at the next vblank.
    pub event: fn(ev: u32),
    pub busy: fn() -> bool,
    pub wait_idle: fn(timeout_ns: u64) -> bool,
    /// The cursor plane of the pipe (None: its cursor plane is not exposed).
    pub cursor: Option<&'static KmsCursor>,
    /// The current mode, `(w, h, refresh)`, while the pipe is on.
    pub mode: fn() -> Option<(u32, u32, u32)>,
    /// Accept plain dumb framebuffers (no backend token): the stub only.
    pub dumb_ok: bool,
    /// As `KmsFlip::queue_fenced`: NONBLOCK + IN_FENCE_FD returns at once.
    pub queue_fenced: Option<fn(token: u32, src_x: u32, src_y: u32, ev: u32, ids: &[u64]) -> Result<(), DriverError>>,
    /// As `KmsFlip::frame` for this pipe. `None`: WAIT_VBLANK on it is EINVAL.
    pub frame: Option<fn() -> (u32, u64)>,
    /// As `KmsFlip::wait_frame`.
    pub wait_frame: Option<fn(target: u32, timeout_ns: u64) -> Option<(u32, u64)>>,
    /// As `KmsFlip::vblank_enable`.
    pub vblank_enable: Option<fn(on: bool) -> bool>,
    /// The console owns the scanout again: turn the pipe off. Lock-free.
    pub console_restore: Option<fn()>,
    /// Pre-check of a flip `queue` would accept: an `Ok` here means `queue` with the same arguments
    /// cannot fail (the core calls it for every touched pipe before applying anything, TEST_ONLY
    /// included, so a multi-CRTC commit is all-or-nothing). `None`: nothing to check beyond what
    /// the core already does.
    pub flip_check: Option<fn(token: u32, src_x: u32, src_y: u32) -> Result<(), DriverError>>,
}

/// Historic name (the second pipe only).
pub type KmsPipe2 = KmsPipe;

static PIPES: [AtomicPtr<KmsPipe>; 2] = [AtomicPtr::new(core::ptr::null_mut()), AtomicPtr::new(core::ptr::null_mut())];

/// Register extra pipe `n` (1 = CRTC 2 / pipe B, 2 = CRTC 3 / pipe C).
pub fn register_pipe(n: usize, p: &'static KmsPipe) {
    if (1..=2).contains(&n) { PIPES[n - 1].store(p as *const KmsPipe as *mut KmsPipe, Ordering::Release); }
}

pub fn register_pipe2(p: &'static KmsPipe) { register_pipe(1, p) }

/// Extra pipe `n` (1 = B, 2 = C), while a backend is registered.
#[inline]
pub fn pipe_x(n: usize) -> Option<&'static KmsPipe> {
    if !active() || !(1..=2).contains(&n) { return None; }
    let p = PIPES[n - 1].load(Ordering::Acquire);
    if p.is_null() { None } else { Some(unsafe { &*p }) }
}

/// The second pipe's hooks, while a backend and a second pipe are registered.
#[inline]
pub fn pipe2() -> Option<&'static KmsPipe> { pipe_x(1) }

/// CRTCs beyond the first (0..=2): the highest registered extra pipe.
#[inline]
pub fn extra_crtcs() -> usize {
    if pipe_x(2).is_some() { 2 } else if pipe_x(1).is_some() { 1 } else { 0 }
}

/// Possible-CRTC bits of the registered extra pipes (0b010 B, 0b100 C).
#[inline]
pub fn pipe_mask_all() -> u32 {
    (pipe_x(1).is_some() as u32) << 1 | (pipe_x(2).is_some() as u32) << 2
}

/// `possible_crtcs` of extra connector `idx`'s encoder.
#[inline]
pub fn pipe2_mask(_idx: usize) -> u32 { pipe_mask_all() }

/// The desired state of the extra pipes: `[B, C]`, each `(connector idx, timing)`
/// or `None` = off.
pub type KmsPipeCfg = [Option<(usize, KmsTiming)>; 2];

/// One global modeset entry for the extra pipes (DDB, DPLLs, CDCLK are shared):
/// the DRM core hands over the whole desired state and the driver diffs it.
/// `check` backs TEST_ONLY and must predict `apply`. Task context, no DRM lock.
pub struct KmsPipes {
    pub check: fn(cfg: &KmsPipeCfg) -> Result<(), DriverError>,
    pub apply: fn(cfg: &KmsPipeCfg) -> Result<(), DriverError>,
}

static PIPES_ALL: AtomicPtr<KmsPipes> = AtomicPtr::new(core::ptr::null_mut());

pub fn register_pipes(p: &'static KmsPipes) { PIPES_ALL.store(p as *const KmsPipes as *mut KmsPipes, Ordering::Release); }

#[inline]
pub fn pipes() -> Option<&'static KmsPipes> {
    if !active() { return None; }
    let p = PIPES_ALL.load(Ordering::Acquire);
    if p.is_null() { None } else { Some(unsafe { &*p }) }
}

/// Optional output-side hooks, registered beside `KmsOutputs` (kept apart so
/// `KmsOutputs` constructors stay as they are).
pub struct KmsOutputsX {
    /// The DDI (port) extra connector `idx` hangs on: two connectors of one DDI
    /// (DP-n + HDMI-A-n) cannot both be bound. `None` = no constraint.
    pub ddi_of: fn(idx: usize) -> Option<u32>,
}

static OUTPUTS_X: AtomicPtr<KmsOutputsX> = AtomicPtr::new(core::ptr::null_mut());

pub fn register_outputs_x(o: &'static KmsOutputsX) { OUTPUTS_X.store(o as *const KmsOutputsX as *mut KmsOutputsX, Ordering::Release); }

pub fn ddi_of(idx: usize) -> Option<u32> {
    let p = OUTPUTS_X.load(Ordering::Acquire);
    if p.is_null() { None } else { (unsafe { &*p }.ddi_of)(idx) }
}

/// Connector `link-status` (DRM enum GOOD 0 / BAD 1): the driver marks a
/// connector's link BAD after a failed retrain; a modeset binding it (or
/// userspace writing GOOD) clears it.
static LINK_BAD: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);

/// `KmsOutputs::link_bad(idx)`: mark extra connector `idx`'s link BAD (any context).
pub fn link_bad(idx: usize) { if idx < 32 { LINK_BAD.fetch_or(1 << idx, Ordering::AcqRel); } }
pub fn link_good(idx: usize) { if idx < 32 { LINK_BAD.fetch_and(!(1 << idx), Ordering::AcqRel); } }
pub fn link_is_bad(idx: usize) -> bool { idx < 32 && LINK_BAD.load(Ordering::Acquire) & (1 << idx) != 0 }

/// Pipe A's modeset hook (a backend whose primary connector has real modes,
/// i915 eDP / Pi HDMI). Without it connector 1's single mode is fixed.
pub struct KmsModesetA {
    /// Program pipe A with `t`. Task context, no DRM lock held.
    pub modeset: fn(t: &KmsTiming) -> Result<(), DriverError>,
    /// Would `modeset(t)` succeed? (TEST_ONLY.)
    pub check: fn(t: &KmsTiming) -> Result<(), DriverError>,
}

static MODESET_A: AtomicPtr<KmsModesetA> = AtomicPtr::new(core::ptr::null_mut());

pub fn register_modeset_a(m: &'static KmsModesetA) { MODESET_A.store(m as *const KmsModesetA as *mut KmsModesetA, Ordering::Release); }

#[inline]
pub fn modeset_a() -> Option<&'static KmsModesetA> {
    if !active() { return None; }
    let p = MODESET_A.load(Ordering::Acquire);
    if p.is_null() { None } else { Some(unsafe { &*p }) }
}

/// Pipe A's own mode list (kernel-built-in backends only, not part of the module ABI): the sink's
/// modes, preferred first, written to `out`; returns how many. Without it connector 1 lists the
/// backend's single fixed mode. Only consulted while `modeset_a()` is registered.
pub type ModesAFn = fn(out: &mut [KmsTiming; 32]) -> usize;
static MODES_A: AtomicPtr<()> = AtomicPtr::new(core::ptr::null_mut());

pub fn register_modes_a(f: ModesAFn) { MODES_A.store(f as *const () as *mut (), Ordering::Release); }

/// The pipe A mode list from the driver, empty when none (or no `KmsModesetA`).
pub fn modes_a() -> ([KmsTiming; 32], usize) {
    let mut out = [KmsTiming { clock_khz: 0, h: [0; 4], v: [0; 4], flags: 0 }; 32];
    if modeset_a().is_none() { return (out, 0); }
    let p = MODES_A.load(Ordering::Acquire);
    if p.is_null() { return (out, 0); }
    let f: ModesAFn = unsafe { core::mem::transmute::<*mut (), ModesAFn>(p) };
    let n = f(&mut out).min(32);
    (out, n)
}

/// Whether pipe A's connector has a sink (kernel-built-in backends only). Without it connector 1 is
/// always reported connected.
pub type ConnAFn = fn() -> bool;
static CONN_A: AtomicPtr<()> = AtomicPtr::new(core::ptr::null_mut());

pub fn register_conn_a(f: ConnAFn) { CONN_A.store(f as *const () as *mut (), Ordering::Release); }

pub fn conn_a_connected() -> bool {
    if modeset_a().is_none() { return true; }
    let p = CONN_A.load(Ordering::Acquire);
    if p.is_null() { return true; }
    let f: ConnAFn = unsafe { core::mem::transmute::<*mut (), ConnAFn>(p) };
    f()
}

// ── Overlay planes (pikms-core) ─────────────────────────────────────────────

/// Maximum overlay planes per CRTC the core exposes.
pub const OVERLAY_MAX: usize = 4;

/// One overlay plane's requested state (CRTC rectangle in pixels, source rectangle x, y, w, h).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct KmsOverlayReq {
    pub token: u32,
    pub src: [Fx16; 4],
    pub crtc_x: i32,
    pub crtc_y: i32,
    pub crtc_w: u32,
    pub crtc_h: u32,
    pub zpos: u32,
    pub alpha: u16,
    /// 0 pre-multiplied, 1 coverage, 2 none (Linux values).
    pub blend: u8,
    /// `ROTATE_0` or `ROTATE_180` with `REFLECT_X` / `REFLECT_Y`; other than `ROTATE_0` only with `OVERLAY_ROTATION`.
    pub rotation: u8,
    /// COLOR_ENCODING (0 BT.601, 1 BT.709, 2 BT.2020) and COLOR_RANGE (0 limited, 1 full) of a YUV
    /// framebuffer; other than the default only with `OVERLAY_COLOR`.
    pub color_enc: u8,
    pub color_range: u8,
}

/// Bits of the DRM `rotation` property.
pub const ROTATE_0: u8 = 1 << 0;
pub const ROTATE_180: u8 = 1 << 2;
pub const REFLECT_X: u8 = 1 << 4;
pub const REFLECT_Y: u8 = 1 << 5;

/// Is `v` a value of the `rotation` property as overlays offer it: one of the two angles, any reflection?
pub fn rotation_ok(v: u64) -> bool {
    v & !((ROTATE_0 | ROTATE_180 | REFLECT_X | REFLECT_Y) as u64) == 0 && (v & (ROTATE_0 | ROTATE_180) as u64).count_ones() == 1
}

impl KmsOverlayReq {
    /// A hidden plane with every property at its default.
    pub const OFF: KmsOverlayReq = KmsOverlayReq {
        token: 0, src: [Fx16::ZERO; 4], crtc_x: 0, crtc_y: 0, crtc_w: 0, crtc_h: 0, zpos: 0, alpha: 0xffff, blend: 0,
        rotation: ROTATE_0, color_enc: 1, color_range: 0,
    };
    /// Mirrored left to right / top to bottom: 180 degrees is both.
    pub fn flip(&self) -> [bool; 2] {
        let half = self.rotation & ROTATE_180 != 0;
        [half ^ (self.rotation & REFLECT_X != 0), half ^ (self.rotation & REFLECT_Y != 0)]
    }
}

impl Default for KmsOverlayReq { fn default() -> Self { Self::OFF } }

/// Properties beyond the common ones the overlay planes have (built-in backends only: a module's request
/// structure does not carry them).
pub const OVERLAY_ROTATION: u32 = 1 << 0;
pub const OVERLAY_COLOR: u32 = 1 << 1;
static OVERLAY_PROPS: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
pub fn offer_overlay_props(bits: u32) { OVERLAY_PROPS.fetch_or(bits, Ordering::Release); }
pub fn overlay_props() -> u32 { OVERLAY_PROPS.load(Ordering::Acquire) }

/// Overlay planes beside the primary of each CRTC. `crtc` is 0 (A), 1 (B), 2 (C).
/// Task context, no DRM lock held.
pub struct KmsOverlay {
    /// Number of overlay planes of `crtc` (<= `OVERLAY_MAX`).
    pub count: fn(crtc: usize) -> usize,
    /// Show overlay `idx` of `crtc` (`req.token` 0 = hide). TEST_ONLY validates with `check`.
    pub set: fn(crtc: usize, idx: usize, req: &KmsOverlayReq) -> Result<(), DriverError>,
    pub check: fn(crtc: usize, idx: usize, req: &KmsOverlayReq) -> Result<(), DriverError>,
    /// Fixed zpos of overlay `idx` (immutable property).
    pub zpos: fn(crtc: usize, idx: usize) -> u32,
}

static OVERLAY: AtomicPtr<KmsOverlay> = AtomicPtr::new(core::ptr::null_mut());

/// Bit per CRTC whose overlay planes take a changeable zpos (default: all fixed).
static ZPOS_MUT: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
pub fn set_zpos_mutable(crtc: usize) { ZPOS_MUT.fetch_or(1 << crtc, Ordering::Release); }
pub fn zpos_mutable(crtc: usize) -> bool { ZPOS_MUT.load(Ordering::Acquire) & (1 << crtc) != 0 }
pub fn zpos_mutable_any() -> bool { ZPOS_MUT.load(Ordering::Acquire) != 0 }

pub fn register_overlay(o: &'static KmsOverlay) { OVERLAY.store(o as *const KmsOverlay as *mut KmsOverlay, Ordering::Release); }

#[inline]
pub fn overlay() -> Option<&'static KmsOverlay> {
    if !active() { return None; }
    let p = OVERLAY.load(Ordering::Acquire);
    if p.is_null() { None } else { Some(unsafe { &*p }) }
}

/// For a driver that shows primary and overlays with one hardware update: the core hands over every overlay
/// of a commit before the primary flips, so both change in the same frame. Without this table each overlay
/// is `set` after the flips. Task context, no DRM lock held.
pub struct KmsOverlayStage {
    /// Note what the commit asks of overlay `idx`; refuses what `KmsOverlay::set` would.
    pub stage: fn(crtc: usize, idx: usize, req: &KmsOverlayReq) -> Result<(), DriverError>,
    /// The flips are queued: show what is still staged (a commit without a flip on `crtc`).
    pub show: fn(crtc: usize) -> Result<(), DriverError>,
    /// The commit failed: forget what is staged.
    pub drop: fn(crtc: usize),
}

static OVERLAY_STAGE: AtomicPtr<KmsOverlayStage> = AtomicPtr::new(core::ptr::null_mut());
pub fn register_overlay_stage(o: &'static KmsOverlayStage) { OVERLAY_STAGE.store(o as *const KmsOverlayStage as *mut KmsOverlayStage, Ordering::Release); }
pub fn overlay_stage() -> Option<&'static KmsOverlayStage> {
    overlay()?;
    let p = OVERLAY_STAGE.load(Ordering::Acquire);
    if p.is_null() { None } else { Some(unsafe { &*p }) }
}

/// Overlay planes of `crtc` (0 when none).
pub fn overlay_count(crtc: usize) -> usize { overlay().map_or(0, |o| (o.count)(crtc).min(OVERLAY_MAX)) }
