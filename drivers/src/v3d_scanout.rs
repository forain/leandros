//! `pi-scanout`: the Raspberry Pi 5 `gpu_kms::KmsBackend` for v3d buffers.
//!
//! Mesa's v3d is a single-device driver: a GBM scanout surface is a v3d BO whose GEM handle goes
//! straight to ADDFB2. This backend wraps such a handle in a framebuffer (holding a reference on
//! the BO until RMFB or the creator's close) and puts it on screen through a pluggable `Sink`:
//!
//!   * `Headless` (opt-in, `v3d.headless=WxH`): a RAM surface. A present copies the BO into it;
//!     the frame count and a CRC are logged and read back from `/proc/v3d_headless`, the surface
//!     itself from `/proc/v3d_headless_fb` (raw XRGB8888, `W*4` pitch). No monitor is needed, so
//!     the compositor can run on the real GPU and be checked over SSH.
//!   * `FwCopy`: `kms_v3d::present`, a stride copy into the firmware framebuffer (needs a monitor
//!     at power-on for the mailbox to grant one).
//!   * `HvsPlane` (`hvs_plane`, the default when firmware channel 0 runs a matching one-plane list;
//!     `hvs.plane=0` opts out): the BO is scanned out directly, vblank paced, no copy. A frame it
//!     cannot show goes through `FwCopy`.
//!
//! Nothing registers when no sink exists, so ADDFB2 of a v3d BO fails instead of looking usable.
//! A present first waits for the BO's last job: the GPU is not coherent with the copy.

use alloc::collections::BTreeMap;
use core::sync::atomic::{AtomicPtr, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use spin::Mutex;

use crate::drm_device_interface as dri;
use crate::gpu_kms::{self, KmsBackend, KmsFbReq};
use crate::drm_fmt as fmt;
use crate::{kms_v3d, DriverError};

/// Where presented pixels go. `present` gets the visible window of the BO (physical address of its
/// first visible pixel, size, pitch); the BO is idle and CPU-visible.
pub struct Sink {
    pub name: &'static str,
    pub mode: fn() -> (u32, u32, u32),
    pub present: fn(src_phys: u64, w: u32, h: u32, pitch: u32) -> Result<(), DriverError>,
    /// Zero-copy scanout of the BO (`obj`, window at `phys`). `Err`: this frame cannot be shown
    /// that way; the backend then puts it on screen with `FWCOPY`.
    pub flip: Option<fn(obj: u32, phys: u64, w: u32, h: u32, pitch: u32) -> Result<(), DriverError>>,
}

struct Fb {
    obj: u32,
    phys: u64,
    w: u32,
    h: u32,
    pitch: u32,
    argb: bool,
    /// A 2-plane YUV framebuffer: only an overlay plane of `pi_kms` shows it (`pi.kms.yuv=1`).
    yuv: Option<crate::pi_kms::yuv::Fb>,
    /// Bytes from `phys` to write back from the CPU caches before the HVS reads them (0: a GPU buffer).
    clean: usize,
}

/// The RGB framebuffer `token` for a path that scans out or copies one pixel plane.
fn rgb_fb(g: &BTreeMap<u32, Fb>, token: u32) -> Result<&Fb, DriverError> {
    let fb = g.get(&token).ok_or(DriverError::NotFound)?;
    if fb.yuv.is_some() { return Err(DriverError::InvalidParameter); }
    Ok(fb)
}

static FBS: Mutex<BTreeMap<u32, Fb>> = Mutex::new(BTreeMap::new());

/// A reference on a framebuffer's BO for a caller that waits for the BO or
/// copies it after it let go of `FBS`. A kill of the process waits for it.
struct Held(u32);

impl Held {
    /// None: the BO is gone (object ids are never reused).
    fn get(obj: u32) -> Option<Held> {
        sched::ksync::must_finish_begin();
        if dri::v3d_scanout_ref_obj(obj) { return Some(Held(obj)); }
        sched::ksync::must_finish_end();
        None
    }
}
impl Drop for Held {
    fn drop(&mut self) {
        dri::v3d_scanout_unref(self.0);
        sched::ksync::must_finish_end();
    }
}
static NEXT_TOKEN: AtomicU32 = AtomicU32::new(1);
static SINK: AtomicPtr<Sink> = AtomicPtr::new(core::ptr::null_mut());
static WAIT_TIMEOUTS: AtomicU64 = AtomicU64::new(0);

fn sink() -> Option<&'static Sink> {
    let p = SINK.load(Ordering::Acquire);
    if p.is_null() { None } else { Some(unsafe { &*p }) }
}

fn log(s: &str) { crate::pci::serial_debug(s); }

// ---- Headless sink ------------------------------------------------------------------------

static H_PHYS: AtomicUsize = AtomicUsize::new(0);
static H_W: AtomicU32 = AtomicU32::new(0);
static H_H: AtomicU32 = AtomicU32::new(0);
static H_FRAMES: AtomicU64 = AtomicU64::new(0);

fn headless_surface() -> Option<&'static [u8]> {
    let phys = H_PHYS.load(Ordering::Acquire);
    if phys == 0 { return None; }
    let len = H_W.load(Ordering::Relaxed) as usize * H_H.load(Ordering::Relaxed) as usize * 4;
    Some(unsafe { core::slice::from_raw_parts(mm::phys_to_virt(phys) as *const u8, len) })
}

fn headless_init(w: u32, h: u32) -> bool {
    let bytes = w as usize * h as usize * 4;
    let order = (bytes.div_ceil(4096)).next_power_of_two().trailing_zeros() as usize;
    let Some(phys) = mm::buddy::alloc(order) else { return false };
    unsafe { core::ptr::write_bytes(mm::phys_to_virt(phys) as *mut u8, 0, bytes) };
    H_W.store(w, Ordering::Relaxed);
    H_H.store(h, Ordering::Relaxed);
    H_PHYS.store(phys, Ordering::Release);
    true
}

fn headless_mode() -> (u32, u32, u32) {
    (H_W.load(Ordering::Relaxed), H_H.load(Ordering::Relaxed), 60)
}

fn headless_present(src_phys: u64, w: u32, h: u32, pitch: u32) -> Result<(), DriverError> {
    let (sw, sh, _) = headless_mode();
    let phys = H_PHYS.load(Ordering::Acquire);
    if phys == 0 || src_phys == 0 { return Err(DriverError::NotFound); }
    let (cw, ch) = kms_v3d::clip(w, h, sw, sh);
    let row = cw as usize * 4;
    let src_len = (ch as usize).saturating_sub(1) * pitch as usize + row;
    let dst_pitch = sw as usize * 4;
    let dst_len = sh as usize * dst_pitch;
    let src_va = mm::phys_to_virt(src_phys as usize) as usize;
    kms_v3d::dc_range(src_va, src_len, false);
    unsafe {
        let src = core::slice::from_raw_parts(src_va as *const u8, src_len);
        let dst = core::slice::from_raw_parts_mut(mm::phys_to_virt(phys) as *mut u8, dst_len);
        kms_v3d::stride_copy(src, pitch as usize, dst, dst_pitch, row, ch as usize);
    }
    let n = H_FRAMES.fetch_add(1, Ordering::Relaxed) + 1;
    if kms_v3d::flip_log_due(n) {
        let crc = headless_surface().map_or(0, |s| kms_v3d::crc32(0, s));
        log(&alloc::format!("[kms] pi-scanout headless frame {} {}x{} pitch={} crc={:08x}\n", n, w, h, pitch, crc));
    }
    Ok(())
}

static HEADLESS: Sink = Sink { name: "headless", mode: headless_mode, present: headless_present, flip: None };

// ---- FwCopy sink --------------------------------------------------------------------------

fn fw_mode() -> (u32, u32, u32) {
    crate::framebuffer::get_hardware_fb_info().map_or((0, 0, 60), |(_, w, h, _)| (w, h, 60))
}

static FWCOPY: Sink = Sink { name: "fwcopy", mode: fw_mode, present: kms_v3d::present, flip: None };

// ---- HvsPlane sink ------------------------------------------------------------------------

fn hvs_never_copy(_src_phys: u64, _w: u32, _h: u32, _pitch: u32) -> Result<(), DriverError> { Err(DriverError::Unsupported) }

static HVS: Sink = Sink { name: "hvs", mode: fw_mode, present: hvs_never_copy, flip: Some(crate::hvs_plane::flip) };

fn f_queue(token: u32, src_x: u32, src_y: u32, ev: u32) -> Result<(), DriverError> {
    let (obj, phys, w, h, pitch) = {
        let g = FBS.lock();
        let fb = rgb_fb(&g, token)?;
        (fb.obj, fb.phys, fb.w, fb.h, fb.pitch)
    };
    if src_x >= w || src_y >= h { return Err(DriverError::InvalidParameter); }
    let _held = Held::get(obj).ok_or(DriverError::NotFound)?;
    let (t0, v0) = (sched::monotonic_ns(), crate::hvs_plane::ksync_now());
    let waited = dri::v3d_scanout_wait(obj, 200_000_000);
    crate::hvs_plane::stats::record_fence_wait(sched::monotonic_ns().wrapping_sub(t0));
    crate::hvs_plane::stats::KSYNC.fetch_add(crate::hvs_plane::ksync_now().wrapping_sub(v0), Ordering::Relaxed);
    if !waited {
        let n = WAIT_TIMEOUTS.fetch_add(1, Ordering::Relaxed) + 1;
        if kms_v3d::flip_log_due(n) { log("[kms] pi-scanout: BO job wait timed out, presenting anyway\n"); }
    }
    let off = src_y as u64 * pitch as u64 + src_x as u64 * 4;
    if queue_hw(obj, phys + off, w - src_x, h - src_y, pitch, ev).is_ok() { return Ok(()); }
    // Cannot scan out directly: firmware framebuffer back, copy, and finish the event now.
    restore();
    let r = (FWCOPY.present)(phys + off, w - src_x, h - src_y, pitch);
    // The firmware framebuffer has no overlay planes; the next list shows the commit's.
    if r.is_ok() && pk() { crate::pi_kms::overlay_keep(); }
    // A refused flip leaves its event with the caller, who takes it back or delivers it.
    if ev != 0 && r.is_ok() { dri::ext_event_complete(ev, 0, sched::monotonic_ns()); }
    r
}

/// What `f_queue` refuses: a dead token, a YUV framebuffer (overlay planes only), a source offset outside the framebuffer.
fn f_flip_check(token: u32, src_x: u32, src_y: u32, _asyn: bool) -> Result<(), DriverError> {
    let g = FBS.lock();
    let fb = rgb_fb(&g, token)?;
    if src_x >= fb.w || src_y >= fb.h { return Err(DriverError::InvalidParameter); }
    Ok(())
}

fn f_event(ev: u32) { if pk() { crate::pi_kms::event(ev) } else { crate::hvs_plane::event(ev) } }
fn f_busy() -> bool {
    let b = if pk() { crate::pi_kms::busy() } else { crate::hvs_plane::busy() };
    if b { crate::hvs_plane::stats::BUSY_REFUSED.fetch_add(1, Ordering::Relaxed); }
    b
}
fn f_wait(timeout_ns: u64) -> bool { if pk() { crate::pi_kms::wait_idle(timeout_ns) } else { crate::hvs_plane::wait_idle(timeout_ns) } }

/// `pi.kms=1` took over: flips go through `pi_kms` instead of `hvs_plane`.
static PIKMS_ON: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);
fn pk() -> bool { PIKMS_ON.load(Ordering::Acquire) }
fn restore() { if pk() { crate::pi_kms::restore() } else { crate::hvs_plane::restore() } }
fn queue_hw(obj: u32, phys: u64, w: u32, h: u32, pitch: u32, ev: u32) -> Result<(), DriverError> {
    if pk() {
        let r = crate::pi_kms::queue(obj, phys, w, h, pitch, ev);
        if r.is_err() { crate::pi_kms::proc::COPY_FALLBACKS.fetch_add(1, Ordering::Relaxed); }
        r
    } else { crate::hvs_plane::queue(obj, phys, w, h, pitch, ev) }
}
fn pk_flip(obj: u32, phys: u64, w: u32, h: u32, pitch: u32) -> Result<(), DriverError> { queue_hw(obj, phys, w, h, pitch, 0) }
fn pk_mode() -> (u32, u32, u32) { crate::pi_kms::mode() }
fn pk_frame() -> (u32, u64) { crate::pi_kms::frame() }
fn pk_vbl(on: bool) -> bool { crate::pi_kms::vblank_enable(on) }

static PIKMS: Sink = Sink { name: "pikms", mode: pk_mode, present: hvs_never_copy, flip: Some(pk_flip) };
static PIKMS_FLIP: gpu_kms::KmsFlip = gpu_kms::KmsFlip { queue: f_queue, event: f_event, busy: f_busy, wait_idle: f_wait, queue_async: None, frame: Some(pk_frame), wait_frame: None, vblank_enable: Some(pk_vbl), queue_fenced: None, flip_check: Some(f_flip_check) };

static HVS_FLIP: gpu_kms::KmsFlip = gpu_kms::KmsFlip { queue: f_queue, event: f_event, busy: f_busy, wait_idle: f_wait, queue_async: None, frame: None, wait_frame: None, vblank_enable: None, queue_fenced: None, flip_check: Some(f_flip_check) };

// ---- pi_kms planes (overlays + cursor) ----------------------------------------------------------

fn pk_plane_req(r: &gpu_kms::KmsOverlayReq) -> Option<(u32, crate::pi_kms::plane::Req)> {
    let g = FBS.lock();
    let fb = g.get(&r.token)?;
    let (enc, range) = (crate::pi_kms::yuv::Encoding::from_drm(r.color_enc)?, crate::pi_kms::yuv::Range::from_drm(r.color_range)?);
    Some((fb.obj, crate::pi_kms::plane::Req {
        fb: crate::pi_kms::plane::Fb { phys: fb.phys, pitch: fb.pitch, w: fb.w, h: fb.h, argb: fb.argb, yuv: fb.yuv },
        src: r.src, x: r.crtc_x, y: r.crtc_y, w: r.crtc_w, h: r.crtc_h, alpha: r.alpha, blend: r.blend,
        flip: r.flip(), enc, range,
    }))
}
/// Overlay planes per CRTC: 0 = A (HDMI0), 1 = B (HDMI1).
fn pk_ov_count(crtc: usize) -> usize {
    match crtc { 0 => crate::pi_kms::overlay_count(), 1 => crate::pi_kms::crtcb::overlay_count(), _ => 0 }
}
fn pk_ov_check(crtc: usize, idx: usize, r: &gpu_kms::KmsOverlayReq) -> Result<(), DriverError> {
    if crtc > 1 { return Err(DriverError::InvalidParameter); }
    if r.token == 0 { return Ok(()); }
    let (_, q) = pk_plane_req(r).ok_or(DriverError::InvalidParameter)?;
    if crtc == 1 { crate::pi_kms::crtcb::overlay_check(idx, &q) } else { crate::pi_kms::overlay_check(idx, &q) }
}
fn pk_ov_stage(crtc: usize, idx: usize, r: &gpu_kms::KmsOverlayReq) -> Result<(), DriverError> {
    if crtc > 1 { return Err(DriverError::InvalidParameter); }
    let plane = if r.token == 0 { None } else {
        let (obj, q) = pk_plane_req(r).ok_or(DriverError::InvalidParameter)?;
        pk_ov_check(crtc, idx, r)?;
        // The GPU wrote the BO: its last job retires before the HVS reads it.
        if !dri::v3d_scanout_wait(obj, 200_000_000) { log("[kms] pi-scanout: overlay BO job wait timed out, showing anyway\n"); }
        let clean = FBS.lock().get(&r.token).filter(|f| f.obj == obj).map_or(0, |f| f.clean);
        if clean != 0 { kms_v3d::dc_range(mm::phys_to_virt(q.fb.phys as usize) as usize, clean, true); }
        Some((obj, q))
    };
    if crtc == 1 { return crate::pi_kms::crtcb::overlay_stage(idx, plane, None); }
    crate::pi_kms::overlay_stage(idx, plane, Some(r.zpos).filter(|&z| z != 0 || r.token != 0))
}
fn pk_ov_show(crtc: usize) -> Result<(), DriverError> {
    match crtc { 0 => crate::pi_kms::overlay_show(), 1 => crate::pi_kms::crtcb::overlay_show(), _ => Err(DriverError::InvalidParameter) }
}
fn pk_ov_drop(crtc: usize) {
    match crtc { 0 => crate::pi_kms::overlay_drop(), 1 => crate::pi_kms::crtcb::overlay_drop(), _ => {} }
}
fn pk_ov_set(crtc: usize, idx: usize, r: &gpu_kms::KmsOverlayReq) -> Result<(), DriverError> {
    pk_ov_stage(crtc, idx, r)?;
    pk_ov_show(crtc)
}
fn pk_ov_zpos(crtc: usize, idx: usize) -> u32 { if crtc == 0 { crate::pi_kms::overlay_zpos_get(idx) } else { 1 + idx as u32 } }
static PIKMS_OVL: gpu_kms::KmsOverlay = gpu_kms::KmsOverlay { count: pk_ov_count, set: pk_ov_set, check: pk_ov_check, zpos: pk_ov_zpos };
static PIKMS_OVL_STAGE: gpu_kms::KmsOverlayStage = gpu_kms::KmsOverlayStage { stage: pk_ov_stage, show: pk_ov_show, drop: pk_ov_drop };

/// (phys, pitch, width, height) of a cursor image source, and what keeps it until it is copied; the GPU's last job on its BO retires first.
fn pk_cur_img(src: &gpu_kms::KmsCursorSrc) -> Option<(u64, u32, u32, u32, Option<Held>)> {
    if src.token != 0 {
        let (obj, phys, pitch, w, h) = {
            let g = FBS.lock();
            let fb = rgb_fb(&g, src.token).ok()?;
            (fb.obj, fb.phys, fb.pitch, fb.w, fb.h)
        };
        let held = Held::get(obj)?;
        if !dri::v3d_scanout_wait(obj, 50_000_000) { return None; }
        Some((phys, pitch, w, h, Some(held)))
    } else { Some((src.phys, src.pitch, src.width, src.height, None)) }
}
fn pk_cur_set(src: &gpu_kms::KmsCursorSrc, x: i32, y: i32) -> bool {
    let Some((phys, pitch, w, h, _held)) = pk_cur_img(src) else { return false };
    w == h && crate::pi_kms::cursor_set(phys, pitch, w, x, y)
}
fn pkb_cur_set(src: &gpu_kms::KmsCursorSrc, x: i32, y: i32) -> bool {
    let Some((phys, pitch, w, h, _held)) = pk_cur_img(src) else { return false };
    w == h && crate::pi_kms::crtcb::cursor_set(phys, pitch, w, x, y)
}
fn pkb_cur_move(x: i32, y: i32) { crate::pi_kms::crtcb::cursor_move(x, y) }
fn pkb_cur_hide() { crate::pi_kms::crtcb::cursor_hide() }
static PIKMS_CURSOR_B: gpu_kms::KmsCursor = gpu_kms::KmsCursor { size: crate::pi_kms::CURSOR_SIZE, set: pkb_cur_set, move_to: pkb_cur_move, hide: pkb_cur_hide };
fn pk_cur_move(x: i32, y: i32) { crate::pi_kms::cursor_move(x, y) }
fn pk_cur_hide() { crate::pi_kms::cursor_hide() }
static PIKMS_CURSOR: gpu_kms::KmsCursor = gpu_kms::KmsCursor { size: crate::pi_kms::CURSOR_SIZE, set: pk_cur_set, move_to: pk_cur_move, hide: pk_cur_hide };

// ---- pi_kms CRTC A: the pipe-A modeset hook (`pi.kms=2`), modes = the EDID list of HDMI-A-1 ------

fn pa_mode(t: &gpu_kms::KmsTiming) -> Result<crate::pi_kms::timing::Mode, DriverError> {
    crate::pi_kms::bpolicy::match_drm(&crate::pi_kms::modes(), t.clock_khz, t.h, t.v, t.flags).ok_or(DriverError::InvalidParameter)
}
fn pa_check(t: &gpu_kms::KmsTiming) -> Result<(), DriverError> {
    let m = pa_mode(t)?;
    if crate::pi_kms::refuse_bigger_than_boot(&m) { return Err(DriverError::InvalidParameter); }
    Ok(())
}
fn pa_modeset(t: &gpu_kms::KmsTiming) -> Result<(), DriverError> {
    let m = pa_mode(t)?;
    crate::pi_kms::set_mode(&m).map_err(|_| DriverError::InvalidParameter)
}
/// The EDID modes, the preferred (first DTD / the sink's native) mode first.
fn pa_modes(out: &mut [gpu_kms::KmsTiming; 32]) -> usize {
    let ms = crate::pi_kms::modes();
    let mut n = 0;
    let boot = crate::pi_kms::boot_mode();
    let big = crate::pi_kms::big_allowed();
    for m in ms.iter().take(32) {
        // A mode the pipe would refuse is not offered either (the wgpu clients cannot run on it).
        if let Some(b) = boot { if crate::pi_kms::bpolicy::refused_big(m, &b, big) { continue; } }
        let (clock_khz, h, v, flags) = crate::pi_kms::bpolicy::to_drm(m);
        out[n] = gpu_kms::KmsTiming { clock_khz, h, v, flags };
        n += 1;
    }
    n
}
static PIKMS_MODESET_A: gpu_kms::KmsModesetA = gpu_kms::KmsModesetA { modeset: pa_modeset, check: pa_check };

// ---- pi_kms CRTC B: HDMI-A-2 on HVS channel 1 / PV1 (`pi.kms=2`) ----------------------------------

fn pb_timing(t: &gpu_kms::KmsTiming) -> Result<crate::pi_kms::timing::Mode, DriverError> {
    crate::pi_kms::bpolicy::from_drm(t.clock_khz, t.h, t.v, t.flags).map_err(|_| DriverError::InvalidParameter)
}
fn pb_modeset(conn_idx: usize, t: &gpu_kms::KmsTiming) -> Result<(), DriverError> {
    if conn_idx != 0 { return Err(DriverError::InvalidParameter); }
    crate::pi_kms::crtcb::modeset(&pb_timing(t)?)
}
fn pb_disable() { crate::pi_kms::crtcb::disable() }
fn pb_queue(token: u32, src_x: u32, src_y: u32, ev: u32) -> Result<(), DriverError> {
    let (obj, phys, w, h, pitch) = {
        let g = FBS.lock();
        let fb = rgb_fb(&g, token)?;
        (fb.obj, fb.phys, fb.w, fb.h, fb.pitch)
    };
    if src_x >= w || src_y >= h { return Err(DriverError::InvalidParameter); }
    let _ = dri::v3d_scanout_wait(obj, 200_000_000);
    let off = src_y as u64 * pitch as u64 + src_x as u64 * 4;
    crate::pi_kms::crtcb::queue(obj, phys + off, w - src_x, h - src_y, pitch, ev)
}
fn pb_mode() -> Option<(u32, u32, u32)> { crate::pi_kms::crtcb::mode() }
fn pb_frame() -> (u32, u64) { crate::pi_kms::crtcb::frame() }
fn pb_restore() { crate::pi_kms::crtcb::restore() }
fn pb_queue_fenced(token: u32, src_x: u32, src_y: u32, ev: u32, ids: &[u64]) -> Result<(), DriverError> {
    let (obj, phys, w, h, pitch) = {
        let g = FBS.lock();
        let fb = rgb_fb(&g, token)?;
        (fb.obj, fb.phys, fb.w, fb.h, fb.pitch)
    };
    if src_x >= w || src_y >= h { return Err(DriverError::InvalidParameter); }
    let off = src_y as u64 * pitch as u64 + src_x as u64 * 4;
    crate::pi_kms::crtcb::queue_fenced(obj, phys + off, w - src_x, h - src_y, pitch, ev, ids)
}

macro_rules! pikms_b {
    ($name:ident, $cur:expr) => {
static $name: gpu_kms::KmsPipe = gpu_kms::KmsPipe {
    name: "pikms-b", modeset: pb_modeset, disable: pb_disable, queue: pb_queue, event: crate::pi_kms::crtcb::event,
    busy: crate::pi_kms::crtcb::busy, wait_idle: crate::pi_kms::crtcb::wait_idle, cursor: $cur, mode: pb_mode, dumb_ok: false,
    queue_fenced: Some(pb_queue_fenced), frame: Some(pb_frame), wait_frame: None, vblank_enable: Some(crate::pi_kms::crtcb::vblank_enable), console_restore: Some(pb_restore),
    flip_check: Some(pb_flip_check),
};
    };
}
pikms_b!(PIKMS_B, None);
pikms_b!(PIKMS_B_CUR, Some(&PIKMS_CURSOR_B));

/// What `pb_queue` refuses before it touches the hardware: a dead token, a source offset outside
/// the framebuffer, a framebuffer the pipe cannot scan out.
fn pb_flip_check(token: u32, src_x: u32, src_y: u32) -> Result<(), DriverError> {
    let (phys, w, h, pitch) = {
        let g = FBS.lock();
        let fb = rgb_fb(&g, token)?;
        (fb.phys, fb.w, fb.h, fb.pitch)
    };
    if src_x >= w || src_y >= h { return Err(DriverError::InvalidParameter); }
    crate::pi_kms::crtcb::precheck(phys, w, h, pitch)
}

fn pb_check(cfg: &gpu_kms::KmsPipeCfg) -> Result<(), DriverError> {
    if cfg[1].is_some() { return Err(DriverError::InvalidParameter); }
    match cfg[0] {
        Some((0, t)) => crate::pi_kms::crtcb::check(&pb_timing(&t)?).map(|_| ()),
        Some(_) => Err(DriverError::InvalidParameter),
        None => Ok(()),
    }
}
fn pb_apply(cfg: &gpu_kms::KmsPipeCfg) -> Result<(), DriverError> {
    pb_check(cfg)?;
    match cfg[0] {
        Some((i, t)) => pb_modeset(i, &t),
        None => { if pb_mode().is_some() { pb_disable(); } Ok(()) }
    }
}
static PIKMS_PIPES: gpu_kms::KmsPipes = gpu_kms::KmsPipes { check: pb_check, apply: pb_apply };

fn po_count() -> usize { crate::pi_kms::crtcb::available() as usize }
fn po_info(idx: usize) -> Option<gpu_kms::KmsConnInfo> {
    if idx != 0 || !crate::pi_kms::crtcb::available() { return None; }
    let c = crate::pi_kms::crtcb::conn();
    let mut inf = gpu_kms::KmsConnInfo { conn_type: 11, type_id: 2, enc_type: 2, connected: c.connected, mm_w: c.mm.0, mm_h: c.mm.1, ..Default::default() };
    for (k, m) in c.modes[..c.nmodes].iter().enumerate() {
        let (clock_khz, h, v, flags) = crate::pi_kms::bpolicy::to_drm(m);
        inf.modes[k] = gpu_kms::KmsTiming { clock_khz, h, v, flags };
    }
    inf.nmodes = c.nmodes;
    if c.connected { inf.set_edid_blocks(&c.edid); }
    Some(inf)
}
fn po_crtc_mask(_idx: usize) -> u32 { 0b010 }
static PIKMS_OUTPUTS: gpu_kms::KmsOutputs = gpu_kms::KmsOutputs { count: po_count, info: po_info, cached: po_info, crtc_mask: po_crtc_mask };

// ---- The KmsBackend -----------------------------------------------------------------------

const MOD_LINEAR: u64 = 0;
const MOD_INVALID: u64 = 0x00ff_ffff_ffff_ffff;

/// Formats of the overlay planes with `pi.kms.yuv=1` (Linux `vc4_plane_format_mod_supported`: NV12
/// linear or SAND128, P030 SAND128 only; the column height travels in the modifier).
static YUV_OVL_FMTS: fmt::PlaneFmts = fmt::PlaneFmts {
    formats: &[fmt::XR24, fmt::AR24, fmt::NV12, fmt::P030],
    mods: &[(fmt::MOD_LINEAR, 0b0111), (fmt::MOD_SAND128, 0b1100)],
};
fn yuv_overlay(sel: gpu_kms::KmsPlaneSel) -> bool { sel.kind == gpu_kms::KmsPlaneKind::Overlay && sel.crtc < 2 && crate::pi_kms::yuv_planes() }
fn pk_fmt_table(sel: gpu_kms::KmsPlaneSel) -> Option<fmt::PlaneFmts> { if yuv_overlay(sel) { Some(YUV_OVL_FMTS) } else { None } }
fn pk_fmt_ok(sel: gpu_kms::KmsPlaneSel, fourcc: u32, modifier: u64) -> bool {
    if yuv_overlay(sel) {
        let m = if fmt::is_broadcom_sand(modifier) { fmt::broadcom_base(modifier) } else { modifier };
        return YUV_OVL_FMTS.supports(fourcc, m);
    }
    modifier == MOD_LINEAR && (fourcc == fmt::AR24 || (fourcc == fmt::XR24 && sel.kind != gpu_kms::KmsPlaneKind::Cursor))
}
static PIKMS_FMTS: gpu_kms::KmsPlaneFmts = gpu_kms::KmsPlaneFmts { table: pk_fmt_table, format_mod_supported: Some(pk_fmt_ok) };

/// A 2-plane YUV framebuffer. The core has checked formats, pitches and that both planes fit their
/// buffer (`addfb2_multiplane`). Both planes must be in one buffer, as decoders lay them out.
fn yuv_fb_create(req: &KmsFbReq, open_id: u32) -> Option<Result<u32, DriverError>> {
    use crate::pi_kms::yuv;
    let bad = Some(Err(DriverError::InvalidParameter));
    if !crate::pi_kms::yuv_planes() { return bad; }
    let layout = match req.modifier.unwrap_or(MOD_LINEAR) {
        MOD_LINEAR => yuv::Layout::Linear,
        m if fmt::broadcom_base(m) == fmt::MOD_SAND128 && fmt::sand_param(m) <= yuv::TILE_HEIGHT_MAX as u64 => yuv::Layout::Sand128 { param: fmt::sand_param(m) as u32 },
        _ => return bad,
    };
    let bo = dri::video_scanout_ref(req.handle, open_id)?;
    let second = dri::video_scanout_ref(req.handle1, open_id);
    let same = second.as_ref().map_or(false, |s| s.obj == bo.obj);
    if let Some(s) = second { dri::v3d_scanout_unref(s.obj); }
    if !same {
        dri::v3d_scanout_unref(bo.obj);
        return bad;
    }
    let y = yuv::Fb {
        fmt: if req.fourcc == fmt::P030 { yuv::Format::P030 } else { yuv::Format::Nv12 }, layout,
        phys: [bo.phys + req.offset as u64, bo.phys + req.offset1 as u64], pitch: [req.pitch, req.pitch1], w: req.width, h: req.height,
    };
    let token = NEXT_TOKEN.fetch_add(1, Ordering::Relaxed);
    FBS.lock().insert(token, Fb { obj: bo.obj, phys: y.phys[0], w: req.width, h: req.height, pitch: req.pitch, argb: false, yuv: Some(y),
        clean: if bo.dumb { (bo.size - (req.offset as u64).min(bo.size)) as usize } else { 0 } });
    Some(Ok(token))
}

fn fb_create(req: &KmsFbReq, open_id: u32) -> Option<Result<u32, DriverError>> {
    if matches!(req.fourcc, fmt::NV12 | fmt::P030) { return yuv_fb_create(req, open_id); }
    let bo = dri::v3d_scanout_ref(req.handle, open_id)?;
    let mod_ok = req.modifier.map_or(true, |m| m == MOD_LINEAR || m == MOD_INVALID);
    if !mod_ok || !kms_v3d::fb_acceptable(req.fourcc, req.width, req.height, req.pitch, req.offset, bo.size) {
        dri::v3d_scanout_unref(bo.obj);
        return Some(Err(DriverError::InvalidParameter));
    }
    let token = NEXT_TOKEN.fetch_add(1, Ordering::Relaxed);
    FBS.lock().insert(token, Fb { obj: bo.obj, phys: bo.phys, w: req.width, h: req.height, pitch: req.pitch, argb: req.fourcc == kms_v3d::FOURCC_AR24, yuv: None, clean: 0 });
    Some(Ok(token))
}

fn fb_destroy(token: u32) {
    let fb = FBS.lock().remove(&token);
    if let Some(fb) = fb { dri::v3d_scanout_unref(fb.obj); }
}

fn present(token: u32, src_x: u32, src_y: u32, _rects: Option<&[(i32, i32, i32, i32)]>) -> Result<(), DriverError> {
    let (obj, phys, w, h, pitch) = {
        let g = FBS.lock();
        let fb = rgb_fb(&g, token)?;
        (fb.obj, fb.phys, fb.w, fb.h, fb.pitch)
    };
    let sink = sink().ok_or(DriverError::NotFound)?;
    if src_x >= w || src_y >= h { return Err(DriverError::InvalidParameter); }
    let _held = Held::get(obj).ok_or(DriverError::NotFound)?;
    // The GPU writes the BO behind the CPU's back: copy only once its last job retired.
    let (t0, v0) = (sched::monotonic_ns(), crate::hvs_plane::ksync_now());
    let waited = dri::v3d_scanout_wait(obj, 200_000_000);
    crate::hvs_plane::stats::record_fence_wait(sched::monotonic_ns().wrapping_sub(t0));
    crate::hvs_plane::stats::KSYNC.fetch_add(crate::hvs_plane::ksync_now().wrapping_sub(v0), Ordering::Relaxed);
    if !waited {
        let n = WAIT_TIMEOUTS.fetch_add(1, Ordering::Relaxed) + 1;
        if kms_v3d::flip_log_due(n) { log("[kms] pi-scanout: BO job wait timed out, presenting anyway\n"); }
    }
    let off = src_y as u64 * pitch as u64 + src_x as u64 * 4;
    if let Some(flip) = sink.flip {
        if flip(obj, phys + off, w - src_x, h - src_y, pitch).is_ok() { return Ok(()); }
        // This frame (or the HVS) cannot scan out directly: show the firmware framebuffer again
        // and copy into it.
        restore();
        return (FWCOPY.present)(phys + off, w - src_x, h - src_y, pitch);
    }
    (sink.present)(phys + off, w - src_x, h - src_y, pitch)
}

fn mode() -> (u32, u32, u32) {
    sink().map_or((0, 0, 60), |s| (s.mode)())
}

static BACKEND: KmsBackend = KmsBackend {
    name: "pi-scanout",
    mode,
    modifiers: &[MOD_LINEAR],
    fb_create,
    fb_destroy,
    present,
    console_restore: Some(restore),
    // Its BOs are the DRM layer's blob BOs, which the core sizes itself.
    bo_size: None,
};

/// Choose a sink and register the backend. Called once, when the v3d probe armed the GPU.
pub fn register(cmdline: &str, serror_check: fn() -> Option<u64>) {
    let chosen: Option<&'static Sink> = if let Some((w, h)) = kms_v3d::parse_headless(cmdline) {
        if headless_init(w, h) { Some(&HEADLESS) } else { None }
    } else if crate::pi_kms::init(cmdline, serror_check).is_some() {
        PIKMS_ON.store(true, Ordering::Release);
        Some(&PIKMS)
    } else if crate::hvs_plane::init(cmdline, serror_check).is_some() {
        Some(&HVS)
    } else if crate::framebuffer::get_hardware_fb_info().is_some() {
        Some(&FWCOPY)
    } else {
        None
    };
    let Some(s) = chosen else {
        log("[kms] pi-scanout: no sink (no firmware framebuffer, no v3d.headless=WxH): KMS not registered\n");
        return;
    };
    SINK.store(s as *const Sink as *mut Sink, Ordering::Release);
    if core::ptr::eq(s, &HVS) { gpu_kms::register_flip(&HVS_FLIP); }
    if core::ptr::eq(s, &PIKMS) {
        gpu_kms::register_flip(&PIKMS_FLIP);
        if crate::pi_kms::overlay_count() != 0 { gpu_kms::register_overlay(&PIKMS_OVL); gpu_kms::register_overlay_stage(&PIKMS_OVL_STAGE); gpu_kms::set_zpos_mutable(0); }
        if crate::pi_kms::scaled_planes() { gpu_kms::offer_overlay_props(gpu_kms::OVERLAY_ROTATION); }
        if crate::pi_kms::yuv_planes() { gpu_kms::offer_overlay_props(gpu_kms::OVERLAY_COLOR); }
        if crate::pi_kms::yuv_planes() { gpu_kms::register_plane_fmts(&PIKMS_FMTS); }
        if crate::pi_kms::cursor_available() { gpu_kms::register_cursor(&PIKMS_CURSOR); }
        if crate::pi_kms::modeset_ready() {
            gpu_kms::register_modeset_a(&PIKMS_MODESET_A);
            gpu_kms::register_modes_a(pa_modes);
            gpu_kms::register_conn_a(crate::pi_kms::conn_a_connected);
        }
        if crate::pi_kms::crtcb::available() {
            gpu_kms::register_outputs(&PIKMS_OUTPUTS);
            gpu_kms::register_pipe(1, if crate::pi_kms::crtcb::cursor_available() { &PIKMS_B_CUR } else { &PIKMS_B });
            gpu_kms::register_pipes(&PIKMS_PIPES);
        }
    }
    gpu_kms::register(&BACKEND);
    let (w, h, hz) = (s.mode)();
    log(&alloc::format!("[kms] pi-scanout registered sink={} {}x{}@{}\n", s.name, w, h, hz));
}

/// `/proc/v3d_headless` (`dump` false: `frames= crc=` line) and `/proc/v3d_headless_fb` (`dump`
/// true: the raw surface), handed to `put` (false: no memory for it). False unless the Headless sink is the active one.
pub fn proc_headless(dump: bool, put: &mut dyn FnMut(&[u8]) -> bool) -> bool {
    let Some(s) = headless_surface() else { return false };
    if dump { put(s); return true; }
    let (w, h, _) = headless_mode();
    let line = alloc::format!("sink=headless {}x{} frames={} crc={:08x}\n",
        w, h, H_FRAMES.load(Ordering::Relaxed), kms_v3d::crc32(0, s));
    put(line.as_bytes());
    true
}
