//! G4a: KMS on the pipe the firmware (GOP) left lit — no modeset.
//!
//! The boot loader's GOP leaves eDP on pipe A, plane 1A, XRGB8888 linear at
//! GGTT 0 (stolen memory), PIPESRC = the GOP mode, the pipe scaler stretching
//! it to the panel. We keep all of that (pipe, transcoder, DDI, PLL, scaler,
//! watermarks, DDB) and only re-point the plane: a framebuffer's GEM object is
//! bound into a private GGTT window and a flip writes PLANE_STRIDE/OFFSET and
//! then PLANE_SURF, which the hardware latches at the next vblank
//! (PLANE_SURFLIVE says when). The connector/CRTC/plane objects, atomic
//! properties, page-flip events (the 100 Hz synthetic vblank) and DRM master
//! are the DRM core's (`drm_device_interface` through `gpu_kms`), exactly as
//! for the NVIDIA copy-engine backend.
//!
//! Coherency: the display engine does not snoop the LLC, and every object is
//! mapped LLC-cached for the CPU and the GPU (G3), so a flip first waits for
//! the object's last request (implicit sync) and clflushes the scanned-out
//! rows (Linux does the same for a non-WT display object).
//!
//! Console hand-off: when the scanout goes back to the console (card0 master
//! closed, VT switch, panic) `console_restore` re-points the plane at the GOP
//! surface — lock-free, MMIO writes only, so the panic path may call it.
//!
//! Native resolution (`i915.native`, default 1): the GOP mode is usually
//! not the panel's (KBL laptop: plane 1A 1024x768, PS_CTRL1 upscaling to the
//! transcoder's 1920x1080). The mode reported is then the ACTIVE transcoder
//! timings (pixel clock from the DPLL link rate and LINK_M/N), and the first
//! flip "fastsets" pipe A to it inside one vblank window: PIPESRC = native,
//! pipe scaler off (PS_CTRL/WIN_POS/WIN_SZ = 0, WIN_SZ arms), PLANE_SIZE/
//! POS/STRIDE/OFFSET/WM, PLANE_SURF last — no pipe disable, no link retrain.
//! `console_restore` puts the GOP state (PIPESRC, saved PS_*, plane size and
//! watermarks, GOP surface) back the same way. The DDB (PLANE_BUF_CFG) is
//! re-split for the whole pipe (`ddb_setup`, Linux skl_allocate_plane_ddb:
//! one active pipe owns all 892 blocks, the cursor its fixed 32 at the top,
//! plane 1A the rest; `i915.ddb=0` keeps the firmware's allocation) and the
//! watermarks are recomputed against it (`i915.native_wm=0`: keep the GOP's),
//! levels that do not fit the DDB off.
//! `i915.native=0`: the old behaviour (GOP mode, scaler kept).
//!
//! Only with `i915.kms=1` (and execution ready on hardware: GPU rendering
//! only). On the fake device (`i915.fake=2 i915.kms=1`, QEMU) the registers
//! are RAM: the whole ioctl path runs, nothing reaches a screen.

use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};

use crate::kenv::kms::{KmsBackend, KmsFbReq};
use crate::DriverError;

use super::flipq::{async_check, Geom};
use super::hw::{self, reg};
use super::uapi_abi::{EINVAL, ENOSPC, ETIME};
use super::{ilog, log, opt, uapi, BootEnv, Device, Mmio};

/// Plane 1A's registers (pipe A, plane 0).
const PIPE: u32 = 0;
const PL: u32 = 0;
pub(super) const PLANE_SURFLIVE_1_A: u32 = 0x701AC;
/// eDP PSR (transcoder EDP, HSW..TGL offsets) and PSR2 control.
static EDP_ON: AtomicBool = AtomicBool::new(false);
const EDP_PSR_CTL: u32 = 0x64800;
const EDP_PSR_STATUS: u32 = 0x64840;
const EDP_PSR_DEBUG: u32 = 0x64860;
const EDP_PSR2_CTL: u32 = 0x6F900;
const EDP_PSR_ENABLE: u32 = 1 << 31;
/// Frame-buffer compression control (gen5..gen9), bit 31 = enable.
const ILK_DPFC_CONTROL: u32 = 0x43208;
/// gen8+ display-engine pipe A interrupt registers; bit 31 = FIFO underrun.
const DE_PIPE_A_IMR: u32 = 0x44404;
const DE_PIPE_A_IIR: u32 = 0x44408;
const DE_PIPE_A_IER: u32 = 0x4440C;
const PIPE_FIFO_UNDERRUN: u32 = 1 << 31;
/// PLANE_WM_1_A level 0 (levels 1..7 follow at +4), PLANE_WM_TRANS_1_A,
/// PLANE_BUF_CFG_1_A.
pub(super) const PLANE_WM_1_A: u32 = 0x70240;
const PLANE_WM_TRANS_1_A: u32 = 0x70268;
pub(super) const PLANE_BUF_CFG_1_A: u32 = 0x7027C;

/// Gen9 (SKL/KBL) display buffer: 896 blocks, 4 kept for the bypass path
/// (Linux intel_get_ddb_size, display version < 11).
pub(super) const DDB_SIZE: u32 = 892;
/// The whole-pipe plan (lane i915ddb): plane 1A's PLANE_BUF_CFG, written
/// right before the next PLANE_SURF (which arms it with the plane's
/// watermarks), and its size in blocks (0: no plan, firmware allocation).
static DDB_PLANE: AtomicU32 = AtomicU32::new(0);
static DDB_PENDING: AtomicBool = AtomicBool::new(false);
static DDB_PLANE_BLOCKS: AtomicU32 = AtomicU32::new(0);
const PIPECONF_A: u32 = 0x70008;

// The DDB arithmetic is pure and host-tested (`ddb.rs`).
pub(super) use super::ddb::{ddb_entry, skl_ddb_plan};

/// Plan the whole-pipe DDB for pipe A (plane 1A + cursor). Only when pipe A
/// is the only lit pipe and plane 1A its only enabled universal plane: a
/// re-split otherwise reprograms pipes/planes we do not drive. The plan is
/// also refused when the firmware's plane 1A range reaches into the new
/// cursor range (the cursor may show before the first flip re-arms 1A).
fn ddb_setup(m: &Mmio, w: u32) {
    if opt("i915.ddb") == Some(0) {
        log("kms: ddb: i915.ddb=0: keeping the firmware's plane 1A allocation (cursor takes free blocks)");
        return;
    }
    let fw = m.r(preg(PLANE_BUF_CFG_1_A));
    // Pipe A's slice is proportional to the lit pipes' hdisplay (Linux
    // skl_ddb_get_pipe_allocation_limits); another lit pipe's own plane
    // allocation (firmware's, we do not drive it) must stay clear of it.
    let mut widths = [0u32; 3];
    widths[0] = w;
    for p in 1..3u32 {
        if m.r(PIPECONF_A + 0x1000 * p) >> 31 != 0 {
            widths[p as usize] = (m.r(reg::pipe(reg::PIPESRC_A, p)) >> 16 & 0x1FFF) + 1;
        }
    }
    for pl in 1..3u32 {
        if m.r(reg::plane(reg::PLANE_CTL_1_A, PIPE, pl)) >> 31 != 0 {
            ilog!("kms: ddb: plane {}A is enabled: keeping the firmware allocation", pl + 1);
            return;
        }
    }
    let Some(((ps, pe), (cs, ce))) = skl_ddb_plan(DDB_SIZE, &widths, 0, 0) else { return };
    for p in 1..3usize {
        if widths[p] == 0 { continue; }
        let other = m.r(reg::plane(reg::PLANE_BUF_CFG_1_A, p as u32, 0));
        let r = ((other & 0x7FF), ((other >> 16) & 0x7FF) + 1);
        if other != 0 && super::ddb::overlaps(r, (ps, ce)) {
            ilog!("kms: ddb: pipe {} is lit (width {}) and its plane 1 allocation {}..{} overlaps pipe A's new range {}..{}: keeping the firmware allocation",
                  (b'A' + p as u8) as char, widths[p], r.0, r.1, ps, ce);
            return;
        }
    }
    if fw != 0 && (fw >> 16) & 0x7FF >= cs {
        ilog!("kms: ddb: firmware plane 1A BUF_CFG 0x{:08x} overlaps the cursor range {}..{}: keeping the firmware allocation", fw, cs, ce);
        return;
    }
    DDB_PLANE.store(ddb_entry(ps, pe), Ordering::Relaxed);
    DDB_PLANE_BLOCKS.store(pe - ps, Ordering::Relaxed);
    DDB_PENDING.store(true, Ordering::Release);
    super::cursor::set_ddb(ddb_entry(cs, ce));
    ilog!("kms: ddb: whole-pipe allocation (skl_allocate_plane_ddb, {} blocks, {} pipe(s) lit): plane 1A {}..{} PLANE_BUF_CFG 0x{:08x} (firmware 0x{:08x}), cursor {}..{} CUR_BUF_CFG 0x{:08x}; armed with the next flip; i915.ddb=0 keeps the firmware's",
          DDB_SIZE, widths.iter().filter(|&&x| x != 0).count(), ps, pe, ddb_entry(ps, pe), fw, cs, ce, ddb_entry(cs, ce));
}

/// Live PLANE_BUF_CFG_1_A / CUR_BUF_CFG_A, for /proc/i915.
pub(super) fn ddb_regs() -> Option<(u32, u32)> {
    let m = mmio();
    if m.va == 0 { return None; }
    Some((m.r(preg(PLANE_BUF_CFG_1_A)), m.r(0x7017C)))
}

/// `i915.ddb_test=1`: the C2 transition risk, tested on the panel alone.
/// Shrinks pipe A's plane 1A to the half a lit pipe B would leave it
/// ([0,446) minus the 8-block cursor slice), with watermarks recomputed for
/// it, holds that for 10 s counting pipe A FIFO underruns, then writes the
/// previous allocation and watermarks back. Both steps are armed by a
/// PLANE_SURF rewrite of the live address inside a vblank-evaded window
/// (the shrink only ever takes blocks away from the plane; the cursor is
/// off, so no live plane's old range overlaps another's new one). Runs from
/// the `pipeb` thread right after init, before any client can flip: a flip
/// that mode-switches meanwhile would write watermarks sized for the old DDB.
pub(super) fn ddb_test() {
    let m = mmio();
    if m.va == 0 || FAKE.load(Ordering::Relaxed) { log("kms: ddb test: skipped (fake device)"); return; }
    if FLIPS.load(Ordering::Relaxed) != 0 { log("kms: ddb test: skipped (a client already flipped)"); return; }
    let edp_on = m.r(reg::TRANSCONF_EDP) >> 31 != 0 && m.r(reg::TRANS_DDI_FUNC_CTL_EDP) >> 31 != 0;
    let tbase = if edp_on { reg::TRANS_HTOTAL_EDP } else if m.r(reg::TRANSCONF_A) >> 31 != 0 { reg::TRANS_HTOTAL_A } else {
        log("kms: ddb test: no enabled transcoder feeds pipe A"); return;
    };
    let (_, htot) = hw::timing_pair(m.r(tbase));
    let clk = PIX_KHZ.load(Ordering::Relaxed) as u64;
    let pw = (m.r(preg(reg::PLANE_SIZE_1_A)) & 0x1FFF) + 1;
    let Some(lat) = skl_wm_latency(&m) else { log("kms: ddb test: no pcode watermark latencies"); return };
    if clk == 0 { log("kms: ddb test: pixel clock unknown"); return; }
    let Some(((ps, pe), (_, ce))) = skl_ddb_plan(DDB_SIZE, &[pw, pw], 0, 0) else { log("kms: ddb test: no plan"); return };
    let wm = skl_plane_wm_scanout(&lat, clk, htot, pw, pe - ps);
    if wm[0] == 0 { ilog!("kms: ddb test: level-0 watermark does not fit {} blocks", pe - ps); return; }
    let old_buf = m.r(preg(PLANE_BUF_CFG_1_A));
    let mut old_wm = [0u32; 9];
    for i in 0..WM_LEVELS { old_wm[i] = m.r(preg(PLANE_WM_1_A) + 4 * i as u32); }
    old_wm[8] = m.r(preg(PLANE_WM_TRANS_1_A));
    let arm = |buf: u32, w: &[u32; 9]| -> bool {
        let surf = m.r(preg(reg::PLANE_SURF_1_A));
        let f = evade_and_cli();
        m.w(preg(PLANE_BUF_CFG_1_A), buf);
        for i in 0..WM_LEVELS { m.w(preg(PLANE_WM_1_A) + 4 * i as u32, w[i]); }
        m.w(preg(PLANE_WM_TRANS_1_A), w[8]);
        m.w(preg(reg::PLANE_SURF_1_A), surf);
        irq_restore(f);
        let t0 = super::now_ns();
        while super::now_ns().wrapping_sub(t0) < 50_000_000 {
            if m.r(preg(PLANE_SURFLIVE_1_A)) & !0xFFF == surf & !0xFFF { return true; }
            crate::kenv::sched::kthread::msleep(1);
        }
        false
    };
    let u0 = underruns();
    ilog!("kms: ddb test: pipe A plane 1A {:#010x} -> {:#010x} ([{},{}) of A's [0,{})), WM {:08x?} -> {:08x?}",
          old_buf, ddb_entry(ps, pe), ps, pe, ce, &old_wm[..WM_LEVELS], &wm[..WM_LEVELS]);
    let latched = arm(ddb_entry(ps, pe), &wm);
    let t0 = super::now_ns();
    while super::now_ns().wrapping_sub(t0) < 10_000_000_000 { crate::kenv::sched::kthread::msleep(100); let _ = underruns(); }
    let u1 = underruns();
    let live = m.r(preg(PLANE_BUF_CFG_1_A));
    let back = arm(old_buf, &old_wm);
    let u2 = underruns();
    ilog!("kms: ddb test A [0,{}) 10 s underruns {} (latched {} live {:#010x}), restored {:#010x} (latched {}, +{} during restore)",
          ce, u1 - u0, latched, live, m.r(preg(PLANE_BUF_CFG_1_A)), back, u2 - u1);
}

/// Pipe A's (hdisplay, pixel clock kHz, htotal), None when it is not lit.
fn a_geom(m: &Mmio) -> Option<(u32, u32, u32)> {
    let edp_on = m.r(reg::TRANSCONF_EDP) >> 31 != 0 && m.r(reg::TRANS_DDI_FUNC_CTL_EDP) >> 31 != 0;
    let tbase = if edp_on { reg::TRANS_HTOTAL_EDP } else if m.r(reg::TRANSCONF_A) >> 31 != 0 { reg::TRANS_HTOTAL_A } else { return None };
    let (_, htot) = hw::timing_pair(m.r(tbase));
    let clk = PIX_KHZ.load(Ordering::Relaxed);
    if clk == 0 { return None; }
    Some(((m.r(preg(reg::PLANE_SIZE_1_A)) & 0x1FFF) + 1, clk, htot))
}

/// Pipe A's plane-1 width for the extra-pipe DDB split (0: not lit).
pub(super) fn a_width() -> u32 {
    let m = mmio();
    if m.va == 0 || FAKE.load(Ordering::Relaxed) { return 0; }
    // Read at plan time. PIPESRC follows a fastset first, the plane size later: take the wider of the two
    // so a late plug never plans the DDB split for the stale 1024 wide GOP surface.
    let src = (m.r(reg::PIPESRC_A) >> 16 & 0x1FFF) + 1;
    a_geom(&m).map_or(0, |g| g.0.max(src))
}

/// Watermarks of plane 1A against `blocks` DDB blocks (None: level 0 does
/// not fit, or the pcode latencies cannot be read).
pub(super) fn a_wm(blocks: u32) -> Option<[u32; 9]> {
    let m = mmio();
    if m.va == 0 || FAKE.load(Ordering::Relaxed) { return None; }
    let (w, clk, htot) = a_geom(&m)?;
    let lat = skl_wm_latency(&m)?;
    let wm = skl_plane_wm_scanout(&lat, clk as u64, htot, w, blocks);
    (wm[0] != 0).then_some(wm)
}

/// lapmulti: move pipe A's plane-1 and cursor DDB ranges for a second/third
/// pipe (the productised `ddb_test` mechanism). The cursor's levels are
/// recomputed against its new range and trimmed to the plane's common
/// levels; everything is written inside one vblank-evaded window and armed
/// by rewriting PLANE_SURF (and CURBASE) with their live values. Later pipe-A
/// flips keep the new values (`DDB_PLANE`, `NAT_WM`, the cursor plan).
/// Returns once PLANE_SURFLIVE shows the arm (<= 50 ms).
pub(super) fn ddb_reconfigure(plane: (u32, u32), cursor: (u32, u32), wm: Option<[u32; 9]>) -> bool {
    let m = mmio();
    if m.va == 0 || FAKE.load(Ordering::Relaxed) { return false; }
    let Some(mut wm) = wm else { return false };
    let mut cur: Option<[u32; 9]> = None;
    if let (Some((_, clk, htot)), Some(lat)) = (a_geom(&m), skl_wm_latency(&m)) {
        super::cursor::set_timing(clk as u64, htot);
        for (i, &l) in lat.iter().enumerate() { WM_LAT[i].store(l, Ordering::Relaxed); }
        let c = skl_plane_wm(&lat, clk as u64, htot, 64, cursor.1 - cursor.0);
        let n = |w: &[u32; 9]| (0..8).take_while(|&i| w[i] >> 31 != 0).count();
        let top = n(&wm).min(n(&c));
        if top == 0 { return false; }
        let mut c = c;
        for i in top..8 { wm[i] = 0; c[i] = 0; }
        cur = Some(c);
    }
    DDB_PLANE.store(ddb_entry(plane.0, plane.1), Ordering::Relaxed);
    DDB_PLANE_BLOCKS.store(plane.1 - plane.0, Ordering::Relaxed);
    DDB_PENDING.store(false, Ordering::Release);
    if NAT_WM_SET.load(Ordering::Relaxed) { for i in 0..9 { NAT_WM[i].store(wm[i], Ordering::Relaxed); } }
    let mut surf = 0u32;
    super::cursor::with_cur(|| {
        super::cursor::set_ddb(ddb_entry(cursor.0, cursor.1));
        if let Some(c) = &cur { super::cursor::set_wm(c); }
        let f = evade_and_cli();
        // vblank::STATE against a concurrent pipe-A flip (flipq / the vblank ISR
        // arm PLANE_SURF under it): the live surface is read and re-armed inside it.
        let _st = super::vblank::state_guard();
        surf = m.r(preg(reg::PLANE_SURF_1_A));
        let curbase = m.r(0x70084);
        m.w(preg(PLANE_BUF_CFG_1_A), ddb_entry(plane.0, plane.1));
        for i in 0..WM_LEVELS { m.w(preg(PLANE_WM_1_A) + 4 * i as u32, wm[i]); }
        m.w(preg(PLANE_WM_TRANS_1_A), wm[8]);
        m.w(0x7017C, ddb_entry(cursor.0, cursor.1));
        if let Some(c) = &cur { for i in 0..8 { m.w(0x70140 + 4 * i as u32, c[i]); } m.w(0x70168, c[8]); }
        if curbase != 0 { m.w(0x70084, curbase); }
        m.w(preg(reg::PLANE_SURF_1_A), surf);
        drop(_st);
        irq_restore(f);
    });
    let t0 = super::now_ns();
    while super::now_ns().wrapping_sub(t0) < 50_000_000 {
        if m.r(preg(PLANE_SURFLIVE_1_A)) & !0xFFF == surf & !0xFFF && m.r(preg(PLANE_BUF_CFG_1_A)) == ddb_entry(plane.0, plane.1) { return true; }
        crate::kenv::sched::kthread::msleep(1);
    }
    false
}

/// SAGV off for two or more active pipes (Linux intel_can_enable_sagv on
/// display < 11). true = we turned it off and `sagv_restore` re-enables it;
/// false = it was already off (skl_sagv_check) or pcode refused.
pub(super) fn sagv_off() -> bool {
    let m = mmio();
    if m.va == 0 || SAGV_OFF.load(Ordering::Relaxed) || opt("i915.sagv") == Some(1) { return false; }
    pcode(&m, GEN9_PCODE_SAGV_CONTROL, 0).is_some()
}
pub(super) fn sagv_restore() { let m = mmio(); if m.va != 0 { let _ = pcode(&m, GEN9_PCODE_SAGV_CONTROL, 3); } }
/// Set when `skl_sagv_check` left SAGV disabled.
static SAGV_OFF: AtomicBool = AtomicBool::new(false);

/// GGTT address of the scanout slot reserved for the extra-pipe self-test
/// (the last one), and whether no client holds it.
pub(super) fn selftest_slot() -> Option<u64> {
    if FBS.lock()[NSLOT - 1].is_some() { return None; }
    Some(WIN_BASE + (NSLOT as u64 - 1) * SLOT)
}
pub(super) const SLOT_BYTES: u64 = SLOT;

/// The scanout GGTT window: 16 slots of 32 MiB from 1 GiB (clear of the GOP
/// surface at 0, the CPU aperture, exec's LRC slots and the G2 window at
/// the top of the GGTT). 32 MiB slots are 256 KiB aligned (gen9 linear).
const WIN_BASE: u64 = 1 << 30;
const SLOT: u64 = 32 << 20;
const NSLOT: usize = 16;
/// The hardware cursor's two image buffers (`cursor.rs`): right above the
/// scanout window.
pub(super) const CURSOR_GGTT: u64 = WIN_BASE + NSLOT as u64 * SLOT;
/// GGTT bytes the scanout slots and the cursor images reach (checked in `init`).
const GGTT_NEEDED: u64 = CURSOR_GGTT + 2 * super::cursor::BYTES as u64;

const WM_LEVELS: usize = 8;

const FOURCC_XR24: u32 = 0x3432_5258;
const FOURCC_AR24: u32 = 0x3432_5241;

static MMIO: AtomicUsize = AtomicUsize::new(0);
static GSM_VA: AtomicUsize = AtomicUsize::new(0);
static GSM_ENTRIES: AtomicUsize = AtomicUsize::new(0);
pub(super) static FAKE: AtomicBool = AtomicBool::new(false);
static MODE_W: AtomicU32 = AtomicU32::new(0);
static MODE_H: AtomicU32 = AtomicU32::new(0);
/// The GOP's plane state, put back by `console_restore`.
static ORIG_CTL: AtomicU32 = AtomicU32::new(0);
static ORIG_STRIDE: AtomicU32 = AtomicU32::new(0);
static ORIG_OFFSET: AtomicU32 = AtomicU32::new(0);
static ORIG_SURF: AtomicU32 = AtomicU32::new(0);
/// Token on screen (0: the console's GOP surface).
static ON_SCREEN: AtomicU32 = AtomicU32::new(0);
/// GOP pipe/scaler/plane-geometry state (restored by `console_restore`).
static ORIG_PIPESRC: AtomicU32 = AtomicU32::new(0);
static ORIG_PS_CTRL: AtomicU32 = AtomicU32::new(0);
static ORIG_PS_POS: AtomicU32 = AtomicU32::new(0);
static ORIG_PS_SZ: AtomicU32 = AtomicU32::new(0);
static ORIG_PSIZE: AtomicU32 = AtomicU32::new(0);
static ORIG_PPOS: AtomicU32 = AtomicU32::new(0);
static ORIG_WM: [AtomicU32; 9] = [const { AtomicU32::new(0) }; 9];
/// Native-mode watermarks (levels 0..7, then WM_TRANS).
static NAT_WM: [AtomicU32; 9] = [const { AtomicU32::new(0) }; 9];
static NAT_WM_SET: AtomicBool = AtomicBool::new(false);
/// Native mode (0: off — scan out at the GOP mode, scaler kept).
static NATIVE_W: AtomicU32 = AtomicU32::new(0);
static NATIVE_H: AtomicU32 = AtomicU32::new(0);
static REFRESH: AtomicU32 = AtomicU32::new(60);
/// Pixel clock (kHz) of the native timings (0: unknown), for `ddb_test`.
static PIX_KHZ: AtomicU32 = AtomicU32::new(0);
/// Vblank start line and the evasion margin (lines) of the active timings.
pub(super) static VBL_START: AtomicU32 = AtomicU32::new(0);
/// Transcoder vertical total and line time (ns) of the active timings:
/// the vblank timestamp is corrected by the lines since vblank start.
pub(super) static VTOTAL: AtomicU32 = AtomicU32::new(0);
pub(super) static LINE_NS: AtomicU32 = AtomicU32::new(0);
static VBL_MARGIN: AtomicU32 = AtomicU32::new(16);
/// Pipe A currently fastset to the native mode.
static NATIVE_ON: AtomicBool = AtomicBool::new(false);
static FASTSETS: AtomicU32 = AtomicU32::new(0);
static FLIPS: AtomicU32 = AtomicU32::new(0);
static LATE: AtomicU32 = AtomicU32::new(0);
/// `i915.kmsdebug=1`: rate-limited per-flip / per-fb lines and pipe A
/// FIFO-underrun counting (IMR bit 31 unmasked, IER untouched: the IIR
/// latches, no interrupt is raised).
static DEBUG: AtomicBool = AtomicBool::new(false);
pub(super) static UNDERRUNS: AtomicU32 = AtomicU32::new(0);
/// Flips that clflushed the scanned-out rows (`flush`).
pub(super) static FLUSHED_FLIPS: AtomicU32 = AtomicU32::new(0);
static RESTORES: AtomicU32 = AtomicU32::new(0);
static DBG_LINES: AtomicU32 = AtomicU32::new(0);
/// `i915.kmsdump=N` / `i915.kmsdump2=M`: the scanout fb of flips N, N+1
/// (and M, M+1) goes into the log as a base64 PPM, box-downscaled by
/// `i915.kmsdump_div` (default 4). Read through the CPU (LLC-coherent view,
/// no flush: the dump does not change what the display reads).
static DUMP_AT: [AtomicU32; 2] = [const { AtomicU32::new(0) }; 2];
static DUMP_DIV: AtomicU32 = AtomicU32::new(4);

/// `i915.kmscrc=1` (hardware only): after every flip, enable the pipe A CRC
/// (source `i915.kmscrc_src`, bits 30:28 of PIPE_CRC_CTL, default 0 = plane
/// 1), wait three frames and log the five result registers, so a tiled and a
/// linear framebuffer of the same image can be compared by their CRC.
static CRC_ON: AtomicBool = AtomicBool::new(false);
static CRC_SRC: AtomicU32 = AtomicU32::new(0);
const PIPE_CRC_CTL_A: u32 = 0x60050;
const PIPE_CRC_RES_A: u32 = 0x60060;

/// Pipe B/C (`pipe` 1/2) CRC after a flip of the `xtb` test framebuffers
/// (3840x2168, or 2176 for Y tiles, taller than any mode, so the compositor's are never logged).
pub(super) fn crc_log_ext(pipe: u32, token: u32, tiled: hw::Tiling, w: u32, h: u32, pitch: u32) {
    if !CRC_ON.load(Ordering::Relaxed) { return; }
    if w != 3840 || (h != 2168 && h != 2176) { crc_real(pipe, token, tiled, w, h, pitch); return; }
    let m = mmio();
    let o = 0x1000 * pipe;
    m.w(PIPE_CRC_CTL_A + o, 1 << 31 | (CRC_SRC.load(Ordering::Relaxed) & 7) << 28);
    crate::kenv::sched::kthread::msleep(80);
    let v: [u32; 6] = core::array::from_fn(|i| m.r(PIPE_CRC_RES_A + o + 4 * i as u32));
    ilog!("kms: crc pipe {} fb {} tiling={:?} {}x{} pitch {}: CTL 0x{:08x} RES {:08x?}",
          ['A', 'B', 'C'][pipe as usize], token, tiled, w, h, pitch, m.r(PIPE_CRC_CTL_A + o), v);
}

/// Rate-limited CRC of a real (compositor) framebuffer: measured at most once
/// per second per pipe (the 60 ms wait must not slow the flips), logged when
/// the CRC changed since the last measurement or every 10th measurement, so a
/// static scene shows one stable value and the log stays bounded.
fn crc_real(pipe: u32, token: u32, tiled: hw::Tiling, w: u32, h: u32, pitch: u32) {
    static LAST_NS: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];
    static LAST_CRC: [AtomicU32; 3] = [const { AtomicU32::new(0) }; 3];
    static COUNT: [AtomicU32; 3] = [const { AtomicU32::new(0) }; 3];
    let pi = (pipe as usize).min(2);
    let now = super::now_ns();
    if now.wrapping_sub(LAST_NS[pi].load(Ordering::Relaxed)) < 1_000_000_000 { return; }
    LAST_NS[pi].store(now, Ordering::Relaxed);
    let m = mmio();
    let o = 0x1000 * pipe;
    m.w(PIPE_CRC_CTL_A + o, 1 << 31 | (CRC_SRC.load(Ordering::Relaxed) & 7) << 28);
    crate::kenv::sched::kthread::msleep(60);
    let v: [u32; 6] = core::array::from_fn(|i| m.r(PIPE_CRC_RES_A + o + 4 * i as u32));
    let n = COUNT[pi].fetch_add(1, Ordering::Relaxed);
    let fold = v.iter().fold(0u32, |a, &x| a.rotate_left(5) ^ x); // the CRC lands in a different RES word per pipe/source
    let changed = LAST_CRC[pi].swap(fold, Ordering::Relaxed) != fold;
    if changed || n % 10 == 0 {
        ilog!("kms: crc real pipe {} fb {} tiling={:?} {}x{} pitch {} {}: RES {:08x?}",
              ['A', 'B', 'C'][pipe as usize], token, tiled, w, h, pitch, if changed { "changed" } else { "stable" }, v);
    }
}

fn crc_log(r: &FlipRegs) {
    let m = mmio();
    m.w(reg::pipe(PIPE_CRC_CTL_A, PIPE), 1 << 31 | (CRC_SRC.load(Ordering::Relaxed) & 7) << 28);
    crate::kenv::sched::kthread::msleep(60);
    let v: [u32; 6] = core::array::from_fn(|i| m.r(reg::pipe(PIPE_CRC_RES_A, PIPE) + 4 * i as u32));
    ilog!("kms: crc fb {} tiling={:?} {}x{} pitch {} ctl 0x{:08x} stride 0x{:x}: CTL 0x{:08x} RES {:08x?} underruns {}",
          r.token, r.fb.tiling, r.fb.width, r.fb.height, r.fb.pitch, r.ctl, r.stride, m.r(reg::pipe(PIPE_CRC_CTL_A, PIPE)), v, underruns());
}

pub(super) fn debug() -> bool { DEBUG.load(Ordering::Relaxed) }

/// Rate limit for debug lines: the first 64, then one in 256.
fn dbg_ok() -> bool {
    let n = DBG_LINES.fetch_add(1, Ordering::Relaxed);
    n < 64 || n % 256 == 0
}

/// Pipe A FIFO underruns latched since the last call (kmsdebug only).
/// Pipe A FIFO underruns so far. The underrun bit is kept unmasked in IMR
/// (IER stays off unless `i915.kmsdebug=1`), so IIR latches it without
/// interrupting; the display IRQ handler (vblank.rs) and this poll count and
/// clear it. One count per latch: underruns between two polls/vblank IRQs
/// coalesce, so this counts frames that underran, not underrun events.
pub(super) fn underruns() -> u32 {
    if FAKE.load(Ordering::Relaxed) || MMIO.load(Ordering::Acquire) == 0 { return UNDERRUNS.load(Ordering::Relaxed); }
    let m = mmio();
    let imr = m.r(DE_PIPE_A_IMR);
    if imr & PIPE_FIFO_UNDERRUN != 0 { m.w(DE_PIPE_A_IMR, imr & !PIPE_FIFO_UNDERRUN); }
    if m.r(DE_PIPE_A_IIR) & PIPE_FIFO_UNDERRUN == 0 { return UNDERRUNS.load(Ordering::Relaxed); }
    m.w(DE_PIPE_A_IIR, PIPE_FIFO_UNDERRUN);
    UNDERRUNS.fetch_add(1, Ordering::Relaxed) + 1
}

#[derive(Clone, Copy)]
struct Fb { obj: u32, phys: u64, pages: u64, pitch: u32, offset: u32, width: u32, height: u32, tiled: bool, tiling: hw::Tiling, aux_off: u32, aux_pitch: u32 }

static FBS: spin::Mutex<[Option<Fb>; NSLOT]> = spin::Mutex::new([None; NSLOT]);

pub(super) fn fake() -> bool { FAKE.load(Ordering::Relaxed) }
pub(super) fn mmio() -> Mmio { Mmio { va: MMIO.load(Ordering::Acquire) } }
pub(super) fn preg(a: u32) -> u32 { reg::plane(a, PIPE, PL) }

pub(super) fn gsm_write(idx: u64, pte: u64) {
    let va = GSM_VA.load(Ordering::Acquire);
    if va == 0 || idx >= GSM_ENTRIES.load(Ordering::Relaxed) as u64 { return; }
    unsafe { core::ptr::write_volatile((va + idx as usize * 8) as *mut u64, pte) }
}

fn ggtt_of(slot: usize) -> u64 { WIN_BASE + slot as u64 * SLOT }

/// Write back the CPU/GPU LLC lines of `[phys, phys + len)` so the display
/// engine (which does not snoop the LLC) reads what was rendered.
/// CLFLUSHOPT where the CPU has it (Skylake+: the flushes overlap instead of
/// serialising; ~4x faster on a 3 MiB frame), fenced by the MFENCE.
pub(super) fn flush_for_display(phys: u64, len: u64) {
    #[cfg(target_arch = "x86_64")]
    unsafe {
        static OPT: AtomicU32 = AtomicU32::new(2);
        let mut has = OPT.load(Ordering::Relaxed);
        if has == 2 {
            has = (core::arch::x86_64::__cpuid_count(7, 0).ebx >> 23) & 1; // CPUID.7.0:EBX.CLFLUSHOPT
            OPT.store(has, Ordering::Relaxed);
        }
        let va = crate::kenv::mm::phys_to_virt(phys as usize);
        let mut p = va & !63;
        let end = va + len as usize;
        if has == 1 {
            while p < end {
                // clflushopt = 66 0F AE /7
                core::arch::asm!(".byte 0x66", "clflush [{0}]", in(reg) p, options(nostack, preserves_flags));
                p += 64;
            }
        } else {
            while p < end {
                core::arch::asm!("clflush [{0}]", in(reg) p, options(nostack, preserves_flags));
                p += 64;
            }
        }
        core::arch::asm!("mfence", options(nostack, preserves_flags));
    }
    // The fake device on aarch64: a write-combined user mapping does not see the caches there, and a dirty line of the
    // kernel's zeroing, written back later, would land on what was stored through it.
    #[cfg(target_arch = "aarch64")]
    unsafe {
        let ctr: usize;
        core::arch::asm!("mrs {}, ctr_el0", out(reg) ctr, options(nomem, nostack, preserves_flags));
        let line = 4usize << ((ctr >> 16) & 0xF);
        let va = crate::kenv::mm::phys_to_virt(phys as usize);
        let mut p = va & !(line - 1);
        while p < va + len as usize {
            core::arch::asm!("dc civac, {}", in(reg) p, options(nostack, preserves_flags));
            p += line;
        }
        core::arch::asm!("dsb sy", options(nostack, preserves_flags));
    }
}

/// Program plane 1A and arm the flip (PLANE_SURF last: it latches the rest at
/// the next vblank). With `wait`, return once PLANE_SURFLIVE shows it (or
/// after 50 ms).
///
/// `native`: the pipe state to be in (native mode / GOP mode). When it
/// differs from the current one the transition (PIPESRC, pipe scaler, plane
/// size/position/watermarks) is written in the same vblank-evaded window,
/// before PLANE_SURF.
fn program(ctl: u32, stride: u32, offset: u32, surf: u32, aux: u32, wait: bool, native: bool) -> bool {
    let m = mmio();
    if m.va == 0 { return true; }
    let ccs = ctl & hw::PLANE_CTL_RENDER_DECOMP != 0;
    if ccs { super::dispdbg::step(|| alloc::format!("ccstrace: plane program CCS pre-SURF ctl 0x{:08x} stride 0x{:x} offset 0x{:x} aux 0x{:08x} surf 0x{:08x} native {}", ctl, stride, offset, aux, surf, native)); }
    let switch = NATIVE_ON.load(Ordering::Acquire) != native && NATIVE_W.load(Ordering::Relaxed) != 0;
    let flags = if switch { evade_and_cli() } else { 0 };
    if switch {
        NATIVE_ON.store(native, Ordering::Release);
        if native {
            let (w, h) = (NATIVE_W.load(Ordering::Relaxed), NATIVE_H.load(Ordering::Relaxed));
            m.w(reg::pipe(reg::PIPESRC_A, PIPE), (w - 1) << 16 | (h - 1));
            m.w(reg::PS_CTRL_1A, 0);
            m.w(reg::PS_WIN_POS_1A, 0);
            m.w(reg::PS_WIN_SZ_1A, 0); // arms the scaler update
            m.w(preg(reg::PLANE_POS_1_A), 0);
            m.w(preg(reg::PLANE_SIZE_1_A), (h - 1) << 16 | (w - 1));
            if NAT_WM_SET.load(Ordering::Relaxed) { write_wm(&NAT_WM); }
        } else {
            m.w(reg::pipe(reg::PIPESRC_A, PIPE), ORIG_PIPESRC.load(Ordering::Relaxed));
            m.w(reg::PS_CTRL_1A, ORIG_PS_CTRL.load(Ordering::Relaxed));
            m.w(reg::PS_WIN_POS_1A, ORIG_PS_POS.load(Ordering::Relaxed));
            m.w(reg::PS_WIN_SZ_1A, ORIG_PS_SZ.load(Ordering::Relaxed));
            m.w(preg(reg::PLANE_POS_1_A), ORIG_PPOS.load(Ordering::Relaxed));
            m.w(preg(reg::PLANE_SIZE_1_A), ORIG_PSIZE.load(Ordering::Relaxed));
            if NAT_WM_SET.load(Ordering::Relaxed) { write_wm(&ORIG_WM); }
        }
    }
    m.w(preg(reg::PLANE_STRIDE_1_A), stride);
    m.w(preg(reg::PLANE_OFFSET_1_A), offset);
    m.w(preg(hw::PLANE_AUX_DIST_1_A), aux);
    m.w(preg(hw::PLANE_AUX_OFFSET_1_A), 0);
    // Whole-pipe DDB: double-buffered, armed by this PLANE_SURF together with
    // the watermarks computed against it (the cursor's range never moves and
    // the new plane range only grows into blocks no live plane uses).
    if DDB_PENDING.swap(false, Ordering::AcqRel) { m.w(preg(PLANE_BUF_CFG_1_A), DDB_PLANE.load(Ordering::Relaxed)); }
    // PLANE_CTL (tiling, render decompression) last before PLANE_SURF, as Linux.
    m.w(preg(reg::PLANE_CTL_1_A), ctl);
    m.w(preg(reg::PLANE_SURF_1_A), surf);
    if switch {
        irq_restore(flags);
        FASTSETS.fetch_add(1, Ordering::Relaxed);
    }
    if ccs { super::dispdbg::step(|| alloc::format!("ccstrace: plane program CCS post-SURF (surf 0x{:08x} written)", surf)); }
    if !wait || FAKE.load(Ordering::Relaxed) { return true; }
    // Bounded by time, not by iterations: msleep(1) may sleep a whole tick.
    let t0 = super::now_ns();
    while super::now_ns().wrapping_sub(t0) < 50_000_000 {
        if m.r(preg(PLANE_SURFLIVE_1_A)) & !0xFFF == surf & !0xFFF { return true; }
        crate::kenv::sched::kthread::msleep(1);
    }
    if LATE.fetch_add(1, Ordering::Relaxed) < 4 {
        ilog!("kms: flip to GGTT 0x{:08x} not latched after 50 ms (SURFLIVE=0x{:08x})", surf, m.r(preg(PLANE_SURFLIVE_1_A)));
    }
    false
}

fn write_wm(v: &[AtomicU32; 9]) {
    let m = mmio();
    for i in 0..WM_LEVELS { m.w(preg(PLANE_WM_1_A) + 4 * i as u32, v[i].load(Ordering::Relaxed)); }
    m.w(preg(PLANE_WM_TRANS_1_A), v[8].load(Ordering::Relaxed));
}

#[cfg(target_arch = "x86_64")]
fn irq_save() -> u64 {
    let f: u64;
    unsafe { core::arch::asm!("pushfq; pop {0}; cli", out(reg) f, options(nomem, preserves_flags)) }
    f
}
#[cfg(target_arch = "x86_64")]
fn irq_restore(f: u64) {
    if f & 1 << 9 != 0 { unsafe { core::arch::asm!("sti", options(nomem, nostack)) } }
}
#[cfg(not(target_arch = "x86_64"))]
fn irq_save() -> u64 { 0 }
#[cfg(not(target_arch = "x86_64"))]
fn irq_restore(_f: u64) {}

/// Vblank evasion (as Linux's intel_pipe_update_start): wait until pipe A's
/// scan line is clear of the last `VBL_MARGIN` lines before vblank start,
/// then return with interrupts off so the double-buffered writes all land
/// in one frame. Bounded (2 frames' worth of 50 ms); the fake device and
/// the panic path (interrupts already off) skip the wait.
fn evade_and_cli() -> u64 {
    let m = mmio();
    let vs = VBL_START.load(Ordering::Relaxed);
    if FAKE.load(Ordering::Relaxed) || vs == 0 { return irq_save(); }
    let lo = vs.saturating_sub(VBL_MARGIN.load(Ordering::Relaxed));
    let t0 = super::now_ns();
    loop {
        let f = irq_save();
        let dsl = m.r(reg::PIPEDSL_A) & 0x1FFF;
        if dsl < lo || super::now_ns().wrapping_sub(t0) > 50_000_000 { return f; }
        irq_restore(f);
        core::hint::spin_loop();
    }
}

/// Scanout back to the GOP surface (the console's). Lock-free: MMIO writes
/// only, safe from the panic path.
pub fn console_restore() {
    // A queued real-vblank flip must not land on the console afterwards,
    // and the hardware cursor goes with the compositor (both lock-free).
    super::vblank::console_gen_bump();
    super::cursor::console_hide();
    if ON_SCREEN.swap(0, Ordering::AcqRel) == 0 { return; }
    // A counter only (lock-free, panic-safe); kmsdebug's flip lines report it.
    RESTORES.fetch_add(1, Ordering::Relaxed);
    let _ = program(ORIG_CTL.load(Ordering::Relaxed), ORIG_STRIDE.load(Ordering::Relaxed),
            ORIG_OFFSET.load(Ordering::Relaxed), ORIG_SURF.load(Ordering::Relaxed), 0, false, false);
}

pub(super) fn mode() -> (u32, u32, u32) { (MODE_W.load(Ordering::Acquire), MODE_H.load(Ordering::Acquire), REFRESH.load(Ordering::Relaxed)) }

fn bo_size(handle: u32, open_id: u32) -> Option<u64> { uapi::kms_bo_size(open_id, handle) }

fn err(e: i32) -> DriverError { DriverError::Errno(e) }

fn fb_create(req: &KmsFbReq, open_id: u32) -> Option<Result<u32, DriverError>> {
    let bo = uapi::kms_bo_get(open_id, req.handle)?;
    let r = fb_create_inner(req, &bo);
    if let Err(e) = r {
        uapi::kms_bo_put(bo.obj);
        ilog!("kms: open {} ADDFB handle {} {}x{} pitch {} fourcc 0x{:08x} mod {:?} refused (errno {})",
              open_id, req.handle, req.width, req.height, req.pitch, req.fourcc, req.modifier, e);
    }
    Some(r.map_err(err))
}

fn fb_create_inner(req: &KmsFbReq, bo: &uapi::KmsBo) -> Result<u32, i32> {
    if req.fourcc != FOURCC_XR24 && req.fourcc != FOURCC_AR24 { return Err(EINVAL); }
    // As Linux's intel_framebuffer_init: an explicit modifier wins; without
    // one the object's GEM tiling decides (X or none; Y is not offered).
    let t = match req.modifier {
        Some(0) => hw::Tiling::Linear,
        Some(MOD_X_TILED) => hw::Tiling::X,
        Some(MOD_Y_TILED) => hw::Tiling::Y,
        Some(MOD_Y_TILED_CCS) if hw::ccs_offered(opt("i915.ccs")) => hw::Tiling::YCcs,
        None if bo.tiling == 0 => hw::Tiling::Linear,
        None if bo.tiling == 1 => hw::Tiling::X,
        _ => return Err(EINVAL), // IN_FORMATS offers LINEAR, X_TILED and Y_TILED; a Y GEM tiling needs the explicit modifier
    };
    let tiled = t != hw::Tiling::Linear;
    // Smaller than the mode is fine (a cursor image); a flip checks that the
    // framebuffer covers the mode.
    if req.width == 0 || req.height == 0 || req.width > 8192 || req.height > 8192 { return Err(EINVAL); }
    // gen9: stride in 64-byte (linear) or 512-byte (X-tiled) units, at most
    // 32 KiB; the surface offset is 4 KiB aligned (a whole tile).
    if req.pitch < req.width * 4 || hw::plane_stride_reg(req.pitch, t).is_none() || req.pitch > 32768 || req.offset % hw::plane_offset_align(t) != 0 { return Err(EINVAL); }
    let mut need = req.offset as u64 + hw::fb_bytes(req.pitch, req.height, t);
    let (mut aux_off, mut aux_pitch) = (0, 0);
    if t == hw::Tiling::YCcs {
        // The aux plane (ADDFB2 plane 1) lives in the same object, after the main surface.
        if req.handle1 != req.handle || req.fourcc != FOURCC_XR24 && req.fourcc != FOURCC_AR24 { return Err(EINVAL); }
        if let Err(why) = hw::ccs_check_layout(req.width, req.height, req.pitch, req.offset, req.pitch1, req.offset1) {
            ilog!("kms: addfb Y_TILED_CCS refused: {}", why);
            return Err(EINVAL);
        }
        if hw::plane_aux_dist(req.offset, req.offset1, req.pitch1).is_none() { return Err(EINVAL); }
        (aux_off, aux_pitch) = (req.offset1, req.pitch1);
        need = need.max(aux_off as u64 + hw::ccs_aux_bytes(aux_pitch, req.height));
    } else if req.handle1 != 0 || req.pitch1 != 0 || req.offset1 != 0 {
        return Err(EINVAL); // a second plane only means a CCS aux surface
    }
    if need > bo.size || need > SLOT { return Err(EINVAL); }
    let pages = (need + 4095) / 4096;
    if t == hw::Tiling::YCcs {
        super::dispdbg::step(|| alloc::format!("ccstrace: addfb Y_TILED_CCS {}x{} pitch {} offset {} pitch1 {} offset1 {} bo.size {} need {} pages {}",
            req.width, req.height, req.pitch, req.offset, req.pitch1, req.offset1, bo.size, need, pages));
    }
    let mut fbs = FBS.lock();
    let slot = fbs.iter().position(|f| f.is_none()).ok_or(ENOSPC)?;
    let base = ggtt_of(slot) / 4096;
    for i in 0..pages { gsm_write(base + i, hw::ggtt_pte(bo.phys + i * 4096)); }
    mmio().w(reg::GFX_FLSH_CNTL_GEN6, 1);
    if debug() && dbg_ok() {
        let va = GSM_VA.load(Ordering::Acquire);
        let pte0 = if va == 0 { 0 } else { unsafe { core::ptr::read_volatile((va + base as usize * 8) as *const u64) } };
        ilog!("kms: ADDFB fb {} obj {} phys 0x{:x} {}x{} pitch {} -> GGTT 0x{:08x} ({} pages, PTE0 0x{:x})",
              slot + 1, bo.obj, bo.phys, req.width, req.height, req.pitch, ggtt_of(slot), pages, pte0);
    }
    static FB_LOGS: AtomicU32 = AtomicU32::new(0);
    if (req.width >= 640 || tiled) && FB_LOGS.fetch_add(1, Ordering::Relaxed) < 24 {
        ilog!("kms: addfb fb {} {}x{} pitch {} modifier {}", slot + 1, req.width, req.height, req.pitch, match t { hw::Tiling::X => "X_TILED", hw::Tiling::Y => "Y_TILED", hw::Tiling::YCcs => "Y_TILED_CCS", _ => "LINEAR" });
    }
    fbs[slot] = Some(Fb { obj: bo.obj, phys: bo.phys, pages, pitch: req.pitch, offset: req.offset, width: req.width, height: req.height, tiled, tiling: t, aux_off, aux_pitch });
    Ok(slot as u32 + 1)
}

fn fb_destroy(token: u32) {
    let slot = token.wrapping_sub(1) as usize;
    if slot >= NSLOT { return; }
    // A real-vblank flip of (or away from) it still in flight: dropped if
    // not armed yet, waited out if armed (the plane may still read it).
    super::vblank::quiesce(token);
    super::pipeb::real_fb_destroy(token);
    if ON_SCREEN.load(Ordering::Acquire) == token {
        // Never unbind what the plane is reading: back to the GOP surface,
        // and wait for that flip to latch.
        ON_SCREEN.store(0, Ordering::Release);
        if debug() { ilog!("kms: RMFB of the on-screen fb {}: back to the GOP surface", token); }
        let _ = program(ORIG_CTL.load(Ordering::Relaxed), ORIG_STRIDE.load(Ordering::Relaxed),
                ORIG_OFFSET.load(Ordering::Relaxed), ORIG_SURF.load(Ordering::Relaxed), 0, true, false);
    }
    let fb = FBS.lock()[slot].take();
    let Some(fb) = fb else { return };
    if debug() && dbg_ok() { ilog!("kms: RMFB fb {} obj {}", token, fb.obj); }
    let base = ggtt_of(slot) / 4096;
    for i in 0..fb.pages { gsm_write(base + i, 0); }
    mmio().w(reg::GFX_FLSH_CNTL_GEN6, 1);
    uapi::kms_bo_put(fb.obj);
}

/// A flip, validated and computed: everything `arm` writes, and what the
/// fence wait / clflush before it need.
#[derive(Clone, Copy)]
pub(super) struct FlipRegs {
    pub token: u32,
    pub obj: u32,
    pub fb: FbInfo,
    pub src_x: u32,
    pub src_y: u32,
    pub ctl: u32,
    pub stride: u32,
    pub offset: u32,
    pub surf: u32,
    /// PLANE_AUX_DIST (0: no aux surface).
    pub aux: u32,
}

#[derive(Clone, Copy)]
pub(super) struct FbInfo { pub phys: u64, pub pitch: u32, pub offset: u32, pub width: u32, pub height: u32, pub tiled: bool, pub tiling: hw::Tiling }

/// A backend framebuffer to read from (the cursor's image source): phys of
/// its byte 0, pitch, size, and a reference that keeps the pages meanwhile.
pub(super) fn fb_hold(token: u32) -> Option<(FbInfo, uapi::BoHold)> {
    let slot = token.wrapping_sub(1) as usize;
    let fb = FBS.lock().get(slot).copied().flatten()?;
    let hold = uapi::BoHold::of_obj(fb.obj)?;
    Some((FbInfo { phys: fb.phys, pitch: fb.pitch, offset: fb.offset, width: fb.width, height: fb.height, tiled: fb.tiled, tiling: fb.tiling }, hold))
}

/// Validate a flip of `token` from (src_x, src_y) and compute its registers.
pub(super) fn prepare(token: u32, src_x: u32, src_y: u32) -> Result<FlipRegs, DriverError> {
    let slot = token.wrapping_sub(1) as usize;
    let fb = FBS.lock().get(slot).copied().flatten().ok_or(err(EINVAL))?;
    let (mw, mh, _) = mode();
    if src_x + mw > fb.width || src_y + mh > fb.height { return Err(err(EINVAL)); }
    let t = fb.tiling;
    // Render decompression: no panning (the aux surface is addressed from the main surface's origin).
    if t == hw::Tiling::YCcs && (src_x != 0 || src_y != 0 || !hw::skl_plane_has_ccs(0, 0)) { return Err(err(EINVAL)); }
    let aux = if t == hw::Tiling::YCcs { hw::plane_aux_dist(fb.offset, fb.aux_off, fb.aux_pitch).ok_or(err(EINVAL))? } else { 0 };
    let ctl = (ORIG_CTL.load(Ordering::Relaxed) & !(0xF << 24 | hw::PLANE_CTL_TILING_MASK)) | 1 << 31 | 0x4 << 24 | hw::plane_ctl_tiling_bits(t); // RGB 8888
    let surf = (ggtt_of(slot) + fb.offset as u64) as u32;
    Ok(FlipRegs {
        token, obj: fb.obj,
        fb: FbInfo { phys: fb.phys, pitch: fb.pitch, offset: fb.offset, width: fb.width, height: fb.height, tiled: fb.tiled, tiling: fb.tiling },
        src_x, src_y, ctl, stride: hw::plane_stride_reg(fb.pitch, t).ok_or(err(EINVAL))?, offset: hw::plane_offset_reg(src_x, src_y), surf, aux,
    })
}

/// A client framebuffer scanned out by an external pipe: (PLANE_SURF GGTT address,
/// pitch, width, height, tiling, PLANE_AUX_DIST).
pub(super) fn ext_fb_regs(token: u32) -> Option<(u32, u32, u32, u32, hw::Tiling, u32)> {
    let slot = token.wrapping_sub(1) as usize;
    let fb = FBS.lock().get(slot).copied().flatten()?;
    Some(((ggtt_of(slot) + fb.offset as u64) as u32, fb.pitch, fb.width, fb.height, fb.tiling,
        if fb.tiling == hw::Tiling::YCcs { hw::plane_aux_dist(fb.offset, fb.aux_off, fb.aux_pitch)? } else { 0 }))
}

/// Is the rendering into framebuffer `token` finished (implicit sync), without waiting? A
/// framebuffer that is gone is ready: the flip itself refuses it.
pub(super) fn ext_fb_ready(token: u32) -> bool {
    let fb = FBS.lock().get(token.wrapping_sub(1) as usize).copied().flatten();
    fb.map_or(true, |fb| uapi::kms_bo_wait(fb.obj, 0))
}

/// Flush the dirty rows of a framebuffer an external pipe is about to scan out.
pub(super) fn ext_flip_flush(token: u32) {
    let Some(fb) = FBS.lock().get(token.wrapping_sub(1) as usize).copied().flatten() else { return };
    if uapi::kms_bo_needs_clflush(fb.obj) {
        uapi::kms_bo_take_dirty(fb.obj);
        flush_for_display(fb.phys + fb.offset as u64, hw::fb_bytes(fb.pitch, fb.height, fb.tiling));
        if fb.tiling == hw::Tiling::YCcs { flush_for_display(fb.phys + fb.aux_off as u64, hw::ccs_aux_bytes(fb.aux_pitch, fb.height)); }
    }
}

/// PLANE_CTL async-flip bit (skl..kbl, bit 9).
const PLANE_CTL_ASYNC_FLIP: u32 = 1 << 9;

/// Make `r` an asynchronous flip. As Linux's intel_async_flip_check: only a
/// buffer with the same format/stride/tiling as the one on screen (the
/// hardware latches PLANE_SURF alone; CTL/STRIDE changes need a vblank).
pub(super) fn make_async(r: &mut FlipRegs) -> Result<(), DriverError> {
    let cur = if ON_SCREEN.load(Ordering::Acquire) == 0 { None } else { Geom::unpack(ON_GEOM.load(Ordering::Acquire)) };
    let new = Geom { pitch: r.fb.pitch | geom_tiling_bits(r.fb.tiling), width: r.fb.width, height: r.fb.height };
    // PLANE_AUX_DIST is armed by a synchronous flip only.
    if r.aux != 0 { return Err(err(EINVAL)); }
    if !async_check(cur, new) { return Err(err(EINVAL)); }
    r.ctl |= PLANE_CTL_ASYNC_FLIP;
    Ok(())
}

/// Pitch and size of the framebuffer the last armed flip put on screen
/// (`flipq::Geom::pack`), kept so an async flip does not depend on a
/// framebuffer id RMFB may have retired.
static ON_GEOM: AtomicU64 = AtomicU64::new(0);

/// Has the frame's rendering finished (implicit sync), without waiting?
pub(super) fn fence_ready(r: &FlipRegs) -> bool { uapi::kms_bo_wait(r.obj, 0) }

/// Wait (bounded) for the frame's rendering. False on timeout.
pub(super) fn fence_wait(r: &FlipRegs, timeout_ns: u64) -> bool { uapi::kms_bo_wait(r.obj, timeout_ns) }

pub(super) fn needs_flush(r: &FlipRegs) -> bool { uapi::kms_bo_needs_clflush(r.obj) }

/// clflush the rows the plane will scan out.
pub(super) fn flush(r: &FlipRegs) {
    uapi::kms_bo_take_dirty(r.obj);
    FLUSHED_FLIPS.fetch_add(1, Ordering::Relaxed);
    let (_, mh, _) = mode();
    if r.fb.tiled {
        // Tiles are not row-contiguous: flush every tile row the plane reads.
        let tr = hw::tile_rows(r.fb.tiling);
        let rows = (r.src_y + mh + tr - 1) / tr * tr;
        flush_for_display(r.fb.phys + r.fb.offset as u64, rows as u64 * r.fb.pitch as u64);
        if r.fb.tiling == hw::Tiling::YCcs {
            let fb = FBS.lock().get(r.token.wrapping_sub(1) as usize).copied().flatten();
            if let Some(fb) = fb { flush_for_display(fb.phys + fb.aux_off as u64, hw::ccs_aux_bytes(fb.aux_pitch, fb.height)); }
        }
        return;
    }
    let first = r.fb.offset as u64 + r.src_y as u64 * r.fb.pitch as u64;
    flush_for_display(r.fb.phys + first, mh as u64 * r.fb.pitch as u64);
}

/// What `arm` saw, for `after_arm`'s log lines.
#[derive(Clone, Copy)]
pub(super) struct Armed { pub prev: u32, pub was_native: bool, pub latched: bool }

/// Write the flip (PLANE_SURF last; the first one fastsets to the native
/// mode). With `wait`, return once PLANE_SURFLIVE shows it. No logging: the
/// real-vblank path calls this under its IRQ-safe lock.
pub(super) fn arm(r: &FlipRegs, wait: bool) -> Armed {
    let prev = ON_SCREEN.swap(r.token, Ordering::AcqRel);
    let native = NATIVE_W.load(Ordering::Relaxed) != 0;
    let was_native = NATIVE_ON.load(Ordering::Acquire);
    let ccs = r.fb.tiling == hw::Tiling::YCcs;
    if ccs { super::dispdbg::step(|| alloc::format!("ccstrace: flip arm token {} (CCS)", r.token)); }
    let latched = program(r.ctl, r.stride, r.offset, r.surf, r.aux, wait, native);
    if ccs { super::dispdbg::armed(&mmio()); }
    ON_GEOM.store(Geom { pitch: r.fb.pitch | geom_tiling_bits(r.fb.tiling), width: r.fb.width, height: r.fb.height }.pack(), Ordering::Release);
    Armed { prev, was_native, latched }
}

/// The log lines (and kmsdump) of a flip, outside any lock. `t` = (fence
/// waited from, fence done, flushed) for the kmsdebug timing line.
pub(super) fn after_arm(r: &FlipRegs, a: &Armed, t: (u64, u64, u64)) {
    let (mw, mh, _) = mode();
    let native = NATIVE_W.load(Ordering::Relaxed) != 0;
    if native && !a.was_native {
        let m = mmio();
        ilog!("kms: fastset to native {}x{} (fastset #{}): PIPESRC 0x{:08x} PS_CTRL1 0x{:08x} PS_WIN_SZ1 0x{:08x} PLANE_SIZE 0x{:08x} latched={} underruns {}",
              mw, mh, FASTSETS.load(Ordering::Relaxed), m.r(reg::pipe(reg::PIPESRC_A, PIPE)), m.r(reg::PS_CTRL_1A),
              m.r(reg::PS_WIN_SZ_1A), m.r(preg(reg::PLANE_SIZE_1_A)), a.latched, underruns());
    }
    super::rps::flip_stat(t.0, t.1, t.2, super::now_ns(), a.latched);
    // Only the xtilescan test's 2560x1600 framebuffers (the msleep must not slow the compositor's flips).
    if CRC_ON.load(Ordering::Relaxed) && !FAKE.load(Ordering::Relaxed) {
        if r.fb.width == 2560 && r.fb.height == 1600 { crc_log(r); }
        else { crc_real(PIPE, r.token, r.fb.tiling, r.fb.width, r.fb.height, r.fb.pitch); }
    }
    if debug() {
        let t3 = super::now_ns();
        let ur = underruns();
        let slow = t.1 - t.0 > 20_000_000 || !a.latched || a.prev == 0;
        if slow || ur != 0 || dbg_ok() {
            let m = mmio();
            let (pres, perr, vtr) = crate::kenv::drm::ext_present_stats();
            ilog!("kms: flip #{} fb {} (prev {}) fence {} us flush {} us latch {} us{} FRMCOUNT {} underruns {} console-restores {} presents/errors/VT-repaints {}/{}/{} PSR_STATUS 0x{:08x}",
                  FLIPS.load(Ordering::Relaxed) + 1, r.token, a.prev, (t.1 - t.0) / 1000, (t.2 - t.1) / 1000, t3.saturating_sub(t.2) / 1000,
                  if a.latched { "" } else { " NOT LATCHED" }, m.r(reg::pipe(reg::PIPE_FRMCOUNT_A, PIPE)),
                  UNDERRUNS.load(Ordering::Relaxed), RESTORES.load(Ordering::Relaxed), pres, perr, vtr, m.r(EDP_PSR_STATUS));
        }
    }
    let n = FLIPS.fetch_add(1, Ordering::Relaxed) + 1;
    if DUMP_AT.iter().any(|d| { let d = d.load(Ordering::Relaxed); d != 0 && (n == d || n == d + 1) }) {
        let slot = r.token.wrapping_sub(1) as usize;
        if let Some(fb) = FBS.lock().get(slot).copied().flatten() { dump(n, r.token, &fb, r.src_x, r.src_y, mw, mh); }
    }
    if n == 1 {
        ilog!("kms: first flip: fb {} ({}x{} pitch {}) at GGTT 0x{:08x}", r.token, r.fb.width, r.fb.height, r.fb.pitch, r.surf);
    }
}

/// The synchronous present (SETCRTC, and every flip with `i915.vblank=0`):
/// fence wait, clflush, flip, wait for the latch — all inside the ioctl.
fn present(token: u32, src_x: u32, src_y: u32, _rects: Option<&[(i32, i32, i32, i32)]>) -> Result<(), DriverError> {
    let r = prepare(token, src_x, src_y)?;
    // Never overtake a real-vblank flip still in flight.
    super::vblank::wait_idle_quiet(250_000_000);
    // Implicit sync: the frame's rendering must be done (bounded: a hung
    // context is reset by hangcheck long before this gives up).
    let t0 = super::now_ns();
    if !fence_wait(&r, 1_000_000_000) { return Err(err(ETIME)); }
    let t1 = super::now_ns();
    if needs_flush(&r) { flush(&r); }
    let t2 = super::now_ns();
    let a = arm(&r, true);
    after_arm(&r, &a, (t0, t1, t2));
    Ok(())
}

/// `i915.kmsdump`: flip `n`'s scanout as a binary PPM (P6), base64, between
/// `kmsdump begin`/`kmsdump end` lines (`scripts/kmsdump-extract.py`).
fn dump(n: u32, token: u32, fb: &Fb, src_x: u32, src_y: u32, mw: u32, mh: u32) {
    if fb.tiled { ilog!("kmsdump: flip {} fb {} is tiled: no CPU linear view, skipped", n, token); return; }
    let div = DUMP_DIV.load(Ordering::Relaxed).clamp(1, 16);
    let (ow, oh) = (mw / div, mh / div);
    let hdr = alloc::format!("P6\n{} {}\n255\n", ow, oh);
    let mut img = alloc::vec::Vec::with_capacity(hdr.len() + (ow * oh * 3) as usize);
    img.extend_from_slice(hdr.as_bytes());
    let base = crate::kenv::mm::phys_to_virt(fb.phys as usize) + fb.offset as usize + src_y as usize * fb.pitch as usize + src_x as usize * 4;
    let mut row = alloc::vec![[0u32; 3]; ow as usize];
    for oy in 0..oh {
        for a in row.iter_mut() { *a = [0; 3]; }
        for dy in 0..div {
            let line = base + ((oy * div + dy) * fb.pitch) as usize;
            for x in 0..ow * div {
                let px = unsafe { core::ptr::read_volatile((line + x as usize * 4) as *const u32) };
                let a = &mut row[(x / div) as usize];
                a[0] += px >> 16 & 0xFF; a[1] += px >> 8 & 0xFF; a[2] += px & 0xFF;
            }
        }
        for a in row.iter() { for c in a { img.push((c / (div * div)) as u8); } }
    }
    ilog!("kmsdump begin flip {} fb {} obj {} phys 0x{:x} {}x{} /{} -> {}x{} PPM, {} bytes base64 (CPU view)",
          n, token, fb.obj, fb.phys, mw, mh, div, ow, oh, img.len());
    // The log partition on hardware; also the serial console on the fake
    // device (QEMU), where there is no log partition to read it from.
    super::probe::b64_to(&img, FAKE.load(Ordering::Relaxed));
    ilog!("kmsdump end flip {}", n);
}

/// I915_FORMAT_MOD_X_TILED (fourcc_mod_code(INTEL, 1)).
const MOD_X_TILED: u64 = 0x0100_0000_0000_0001;

/// I915_FORMAT_MOD_Y_TILED (fourcc_mod_code(INTEL, 2)).
const MOD_Y_TILED: u64 = 0x0100_0000_0000_0002;

/// I915_FORMAT_MOD_Y_TILED_CCS (fourcc_mod_code(INTEL, 4)): Y tiles + a CCS aux plane.
const MOD_Y_TILED_CCS: u64 = hw::MOD_Y_TILED_CCS;

/// Geom pitch tag: bit 31 X-tiled, bit 30 Y-tiled (pitch is at most 32 KiB).
fn geom_tiling_bits(t: hw::Tiling) -> u32 { match t { hw::Tiling::X => 1 << 31, hw::Tiling::Y => 1 << 30, hw::Tiling::YCcs => 1 << 29, _ => 0 } }

static MODIFIERS: [u64; 4] = [0 /* DRM_FORMAT_MOD_LINEAR */, MOD_X_TILED, MOD_Y_TILED, MOD_Y_TILED_CCS];

static MODIFIERS_NOCCS: [u64; 3] = [0, MOD_X_TILED, MOD_Y_TILED];

static BACKEND: KmsBackend = KmsBackend {
    name: "i915-plane",
    mode,
    modifiers: &MODIFIERS,
    fb_create,
    fb_destroy,
    present,
    console_restore: Some(console_restore),
    bo_size: Some(bo_size),
};

/// Default (CCS is opt-in with `i915.ccs=1`): no I915_FORMAT_MOD_Y_TILED_CCS in IN_FORMATS.
static BACKEND_NOCCS: KmsBackend = KmsBackend {
    name: "i915-plane",
    mode,
    modifiers: &MODIFIERS_NOCCS,
    fb_create,
    fb_destroy,
    present,
    console_restore: Some(console_restore),
    bo_size: Some(bo_size),
};

/// Derive the native mode from the transcoder feeding pipe A; store the
/// timings, refresh and native watermarks. `None`: stay at the GOP mode.
fn native_setup(m: &Mmio, gw: u32, gh: u32) -> Option<(u32, u32)> {
    // The transcoder feeding pipe A: eDP when enabled with input pipe A,
    // else transcoder A.
    let edp = m.r(reg::TRANS_DDI_FUNC_CTL_EDP);
    let edp_on = m.r(reg::TRANSCONF_EDP) >> 31 != 0 && edp >> 31 != 0 && matches!((edp >> 12) & 7, 0 | 4);
    crate::kenv::kms::set_internal_panel(edp_on);
    EDP_ON.store(edp_on, Ordering::Relaxed);
    let (tbase, ddi, name) = if edp_on {
        (reg::TRANS_HTOTAL_EDP, edp, "eDP")
    } else if m.r(reg::TRANSCONF_A) >> 31 != 0 {
        (reg::TRANS_HTOTAL_A, m.r(reg::TRANS_DDI_FUNC_CTL_A), "A")
    } else {
        log("kms: native: no enabled transcoder feeds pipe A; staying at the GOP mode");
        return None;
    };
    let (hact, htot) = hw::timing_pair(m.r(tbase));
    let (vact, vtot) = hw::timing_pair(m.r(tbase + 0xC));
    let (vbs, _) = hw::timing_pair(m.r(tbase + 0x10));
    // Pixel clock: DP port clock (DPLL link rate of the DDI's PLL) * LINK_M / LINK_N.
    let port = (ddi >> 28) & 7;
    let c2 = m.r(reg::DPLL_CTRL2);
    let pll = if c2 & 1 << (port * 3) != 0 { (c2 >> (port * 3 + 1)) & 3 } else { 0 };
    let rate = (m.r(reg::DPLL_CTRL1) >> (pll * 6 + 1)) & 7;
    let port_khz: u64 = match rate { 0 => 540_000, 1 => 270_000, 2 => 162_000, 3 => 324_000, 4 => 216_000, 5 => 432_000, _ => 0 };
    let lm = (m.r(tbase + 0x40) & 0xFF_FFFF) as u64;
    let ln = (m.r(tbase + 0x44) & 0xFF_FFFF) as u64;
    let clk = if ln != 0 && (ddi >> 24) & 7 == 2 { port_khz * lm / ln } else { 0 }; // DP SST only
    let tot = htot as u64 * vtot as u64;
    let refresh = if clk != 0 { ((clk * 1000 + tot / 2) / tot) as u32 } else { 60 };
    let refresh = if (20..=240).contains(&refresh) { refresh } else { 60 };
    REFRESH.store(refresh, Ordering::Relaxed);
    PIX_KHZ.store(clk as u32, Ordering::Relaxed);
    VBL_START.store(vbs.min(vtot), Ordering::Relaxed);
    VTOTAL.store(vtot, Ordering::Relaxed);
    let line_ns = if clk != 0 { htot as u64 * 1_000_000 / clk } else { 1_000_000_000 / (refresh as u64 * vtot.max(1) as u64) };
    LINE_NS.store(line_ns.min(1_000_000) as u32, Ordering::Relaxed);
    // 100 us of lines (Linux's evasion window), at least 8.
    let margin = if clk != 0 { (100 * clk / (htot as u64 * 1000)) as u32 + 1 } else { 16 };
    VBL_MARGIN.store(margin.max(8), Ordering::Relaxed);
    let ps = m.r(reg::PS_CTRL_1A);
    let buf = m.r(preg(PLANE_BUF_CFG_1_A));
    let fw_ddb = if buf == 0 { 0 } else { ((buf >> 16) & 0x7FF).saturating_sub(buf & 0x7FF) + 1 };
    let ddb = match DDB_PLANE_BLOCKS.load(Ordering::Relaxed) { 0 => fw_ddb, n => n };
    ilog!("kms: native: transcoder {} active {}x{} total {}x{} vblank start {} (evasion {} lines); DDI port {} DPLL{} rate {} port clock {} kHz LINK M/N {}/{} -> pixel clock {} kHz, {} Hz; GOP {}x{} PS_CTRL1 0x{:08x} WIN_POS 0x{:08x} WIN_SZ 0x{:08x}; plane 1A DDB {} blocks",
          name, hact, vact, htot, vtot, vbs, VBL_MARGIN.load(Ordering::Relaxed), (b'A' + port as u8) as char, pll, rate, port_khz, lm, ln, clk, refresh,
          gw, gh, ps, m.r(reg::PS_WIN_POS_1A), m.r(reg::PS_WIN_SZ_1A), ddb);
    if opt("i915.native") == Some(0) { log("kms: native: i915.native=0: staying at the GOP mode (scaled)"); return None; }
    if (hact, vact) == (gw, gh) { return None; }
    if hact < 640 || vact < 480 || hact > 4096 || vact > 4096 || htot <= hact || vtot <= vact {
        ilog!("kms: native: implausible timings {}x{} (total {}x{}); staying at the GOP mode", hact, vact, htot, vtot);
        return None;
    }
    if ps >> 31 == 0 {
        ilog!("kms: native: GOP mode {}x{} != transcoder {}x{} but pipe scaler 1 is off; staying at the GOP mode", gw, gh, hact, vact);
        return None;
    }
    // Watermarks: Linux's skl_compute_wm from the pcode memory latencies
    // when they can be read (`i915.native_wm=2` forces the old scaling).
    let lat = if FAKE_PROBE.load(Ordering::Relaxed) || opt("i915.native_wm") == Some(2) { None } else { skl_wm_latency(m) };
    if let Some(lat) = lat {
        let mut nat = skl_plane_wm_scanout(&lat, clk, htot, hact, ddb);
        super::cursor::set_timing(clk, htot);
        // The cursor's own levels against its fixed DDB (64 px ARGB, linear);
        // Linux enables a level for the pipe only if every plane fits it, so
        // both stop at the lower of the two counts.
        if let Some(cb) = super::cursor::ddb_blocks() {
            let mut cur = skl_plane_wm(&lat, clk, htot, 64, cb);
            let n = |w: &[u32; 9]| (0..8).take_while(|&i| w[i] >> 31 != 0).count();
            let top = n(&nat).min(n(&cur));
            for i in top..8 { nat[i] = 0; cur[i] = 0; }
            if cur[0] != 0 { super::cursor::set_wm(&cur); }
            ilog!("kms: native: cursor 64x64 WM against {} DDB blocks -> {:08x?}; common levels {}", cb, &cur[..8], top);
        }
        ilog!("kms: native: pcode WM latencies {:?} us; skl_compute_wm for {}x{} linear|Y-tiled XRGB8888, {} kHz, htotal {}, DDB {} blocks -> levels {:08x?}",
              lat, hact, vact, clk, htot, ddb, nat);
        if nat[0] != 0 && clk != 0 {
            let keep_wm = opt("i915.native_wm") == Some(0);
            for i in 0..9 { NAT_WM[i].store(nat[i], Ordering::Relaxed); }
            NAT_WM_SET.store(!keep_wm, Ordering::Relaxed);
            for (i, &l) in lat.iter().enumerate() { WM_LAT[i].store(l, Ordering::Relaxed); }
            skl_sagv_check(m, &lat, &nat);
            NATIVE_W.store(hact, Ordering::Relaxed);
            NATIVE_H.store(vact, Ordering::Relaxed);
            return Some((hact, vact));
        }
        log("kms: native: skl_compute_wm found no level 0 (or no pixel clock); falling back to the scaled GOP watermarks");
    }
    // Fallback: the GOP's, scaled by linear blocks-per-line (512-byte
    // blocks, 4 bytes/pixel); a level that no longer fits the DDB is
    // disabled with every level above it (Linux: levels are monotonic).
    let bpl_old = ((gw * 4 + 511) / 512).max(1);
    let bpl_new = (hact * 4 + 511) / 512;
    let mut off = false;
    let mut nat = [0u32; 9];
    for i in 0..9 {
        let v = ORIG_WM[i].load(Ordering::Relaxed);
        let blocks = v & 0x3FF;
        let mut nb = (blocks * bpl_new + bpl_old - 1) / bpl_old;
        if i == 0 && (v >> 31 == 0 || blocks == 0) { nb = 2 * bpl_new + 1; }
        let lines = ((v >> 14) & 0x1F).max(if i == 0 { 2 } else { 0 });
        let en = (i == 0 || v >> 31 != 0) && !(i < 8 && off);
        if !en || nb > ddb || nb > 0x3FF { if i < 8 { off = true; } continue; }
        nat[i] = 1 << 31 | (v & 1 << 30) | lines << 14 | nb;
    }
    if nat[0] == 0 {
        ilog!("kms: native: level-0 watermark ({} blocks/line) does not fit the {}-block DDB; staying at the GOP mode", bpl_new, ddb);
        return None;
    }
    let keep_wm = opt("i915.native_wm") == Some(0);
    for i in 0..9 { NAT_WM[i].store(nat[i], Ordering::Relaxed); }
    NAT_WM_SET.store(!keep_wm, Ordering::Relaxed);
    let orig: alloc::vec::Vec<u32> = ORIG_WM.iter().map(|a| a.load(Ordering::Relaxed)).collect();
    ilog!("kms: native: plane 1A watermarks GOP {:08x?} -> native {:08x?} (blocks/line {} -> {}){}",
          orig, nat, bpl_old, bpl_new, if keep_wm { "; i915.native_wm=0: keeping the GOP's" } else { "" });
    NATIVE_W.store(hact, Ordering::Relaxed);
    NATIVE_H.store(vact, Ordering::Relaxed);
    Some((hact, vact))
}

/// Set by `init` for the fake device (RAM registers: no pcode).
static FAKE_PROBE: AtomicBool = AtomicBool::new(false);
/// The pcode WM latencies (us) in use, for /proc/i915 and the log.
pub(super) static WM_LAT: [AtomicU32; 8] = [const { AtomicU32::new(0) }; 8];

const GEN6_PCODE_MAILBOX: u32 = 0x138124;
const GEN6_PCODE_DATA: u32 = 0x138128;
const GEN6_PCODE_DATA1: u32 = 0x13812C;
const GEN6_PCODE_READY: u32 = 1 << 31;
const GEN9_PCODE_READ_MEM_LATENCY: u32 = 0x6;
const GEN9_PCODE_SAGV_CONTROL: u32 = 0x21;

/// sandybridge_pcode_read/write: one mailbox transaction, 10 ms bound.
fn pcode(m: &Mmio, mbox: u32, val: u32) -> Option<u32> {
    if m.r(GEN6_PCODE_MAILBOX) & GEN6_PCODE_READY != 0 { return None; }
    m.w(GEN6_PCODE_DATA, val);
    m.w(GEN6_PCODE_DATA1, 0);
    m.w(GEN6_PCODE_MAILBOX, GEN6_PCODE_READY | mbox);
    let t0 = super::now_ns();
    loop {
        let v = m.r(GEN6_PCODE_MAILBOX);
        if v & GEN6_PCODE_READY == 0 {
            // gen7_check_mailbox_status: error code in the low byte.
            return if v & 0xFF != 0 { None } else { Some(m.r(GEN6_PCODE_DATA)) };
        }
        if super::now_ns() - t0 > 10_000_000 { return None; }
        core::hint::spin_loop();
    }
}

/// skl_read_wm_latency: levels 0..3 then 4..7, one byte each; a zero level
/// above 0 disables it and every level above; WaWmMemoryReadLatency adds
/// 2 us to every level when level 0 reads 0.
pub(super) fn skl_wm_latency(m: &Mmio) -> Option<[u32; 8]> {
    let a = pcode(m, GEN9_PCODE_READ_MEM_LATENCY, 0)?;
    let b = pcode(m, GEN9_PCODE_READ_MEM_LATENCY, 1)?;
    let mut w = [0u32; 8];
    for i in 0..4 { w[i] = (a >> (8 * i)) & 0xFF; w[4 + i] = (b >> (8 * i)) & 0xFF; }
    if let Some(z) = (1..8).find(|&i| w[i] == 0) { for v in w[z..].iter_mut() { *v = 0; } }
    if w[0] == 0 { for i in 0..8 { if i > 0 && w[i] == 0 { break; } w[i] += 2; } }
    if w.iter().all(|&v| v == 0) { return None; }
    Some(w)
}

pub(super) use super::ddb::{skl_plane_wm, skl_plane_wm_scanout};

/// skl_can_enable_sagv (display version 9): SAGV may stay on only if the
/// highest enabled level's latency covers the 30 us SAGV block time; else
/// Linux disables it through pcode (GEN9_SAGV_DISABLE) to avoid underruns.
/// `i915.sagv=1` leaves it alone.
fn skl_sagv_check(m: &Mmio, lat: &[u32; 8], nat: &[u32; 9]) {
    let top = (0..8).rev().find(|&i| nat[i] >> 31 != 0).unwrap_or(0);
    if lat[top] >= 30 {
        ilog!("kms: native: SAGV: top enabled WM level {} latency {} us >= 30 us block time: SAGV may stay as firmware left it", top, lat[top]);
        return;
    }
    if opt("i915.sagv") == Some(1) {
        ilog!("kms: native: SAGV: top level {} latency {} us < 30 us but i915.sagv=1: left alone (underrun risk)", top, lat[top]);
        return;
    }
    let r = pcode(m, GEN9_PCODE_SAGV_CONTROL, 0);
    if r.is_some() { SAGV_OFF.store(true, Ordering::Relaxed); }
    ilog!("kms: native: SAGV: top level {} latency {} us < 30 us block time: disabled via pcode ({})", top, lat[top],
          if r.is_some() { "ok" } else { "pcode refused or not supported" });
}

/// After the UAPI registered: verify the GOP-left plane and register the
/// KMS seam. Only with `i915.kms=1`.
pub(super) fn init(d: &Device, env: &BootEnv) {
    if opt("i915.kms") != Some(1) { return; }
    FAKE_PROBE.store(d.fake, Ordering::Relaxed);
    let g = match d.gsm { Some(g) => g, None => { log("kms: no GGTT mapping; KMS not registered"); return; } };
    // The whole window: NSLOT scanout slots plus the two cursor images above them.
    if d.gmch.ggtt_size < GGTT_NEEDED {
        ilog!("kms: GGTT {} MiB < the {} MiB the {} scanout slots + cursor images need; KMS not registered", d.gmch.ggtt_size >> 20, GGTT_NEEDED >> 20, NSLOT);
        return;
    }
    ilog!("kms: GGTT {} MiB, scanout window needs {} MiB ({} slots)", d.gmch.ggtt_size >> 20, GGTT_NEEDED >> 20, NSLOT);
    let m = &d.mmio;
    // Linux's gen9 display clock-gating workarounds, before anything scans out (wa #0390 and friends).
    super::dispdbg::apply(d);
    let (w, h) = (env.fb_width, env.fb_height);
    if d.fake {
        // RAM registers: pretend the GOP left plane 1A on the boot framebuffer.
        m.w(preg(reg::PLANE_CTL_1_A), 0x8400_0000);
        m.w(preg(reg::PLANE_STRIDE_1_A), env.fb_pitch / 64);
    } else {
        let ctl = m.r(preg(reg::PLANE_CTL_1_A));
        let (sw, sh) = hw::pipe_src(m.r(reg::pipe(reg::PIPESRC_A, PIPE)));
        let surf = m.r(preg(reg::PLANE_SURF_1_A));
        if ctl & 1 << 31 == 0 || (sw, sh) != (w, h) || d.fb_ggtt != Some(surf as u64 & !0xFFF) || w == 0 || h == 0 {
            ilog!("kms: plane 1A / pipe A not as the GOP left them for the boot framebuffer (CTL 0x{:08x}, PIPESRC {}x{}, SURF 0x{:08x}, fb {}x{} at GGTT {:?}); KMS not registered",
                  ctl, sw, sh, surf, w, h, d.fb_ggtt);
            return;
        }
        if !super::exec::ready() { log("kms: hardware execution is off (i915.exec=1 failed or absent); KMS not registered (GPU rendering only)"); return; }
    }
    if !d.fake {
        let wm: alloc::vec::Vec<u32> = (0..8).map(|i| m.r(preg(PLANE_WM_1_A) + 4 * i)).collect();
        ilog!("kms: eDP PSR_CTL=0x{:08x} PSR_STATUS=0x{:08x} PSR_DEBUG=0x{:08x} PSR2_CTL=0x{:08x}; plane 1A BUF_CFG=0x{:08x} WM={:08x?} WM_TRANS=0x{:08x}; DE pipe A IMR=0x{:08x} IIR=0x{:08x} IER=0x{:08x}",
              m.r(EDP_PSR_CTL), m.r(EDP_PSR_STATUS), m.r(EDP_PSR_DEBUG), m.r(EDP_PSR2_CTL),
              m.r(preg(PLANE_BUF_CFG_1_A)), wm, m.r(preg(PLANE_WM_TRANS_1_A)),
              m.r(DE_PIPE_A_IMR), m.r(DE_PIPE_A_IIR), m.r(DE_PIPE_A_IER));
        // Panel self refresh left on by the firmware: our flips would rely on
        // the hardware tracking alone to leave self refresh (Linux also
        // forces an exit on every frontbuffer flush). Turn it off, as
        // `i915.enable_psr=0` does, unless `i915.kms_psr=1`.
        if opt("i915.kms_psr") != Some(1) {
            for (r, what) in [(EDP_PSR2_CTL, "PSR2"), (EDP_PSR_CTL, "PSR1")] {
                let v = m.r(r);
                if v & EDP_PSR_ENABLE == 0 { continue; }
                m.w(r, v & !EDP_PSR_ENABLE);
                let t0 = super::now_ns();
                while m.r(EDP_PSR_STATUS) >> 29 != 0 && super::now_ns().wrapping_sub(t0) < 50_000_000 {}
                ilog!("kms: {} was left enabled by the firmware: disabled (PSR_STATUS now 0x{:08x}; i915.kms_psr=1 keeps it)",
                      what, m.r(EDP_PSR_STATUS));
            }
        }
        // FBC compresses the plane's frame into stolen memory and only
        // re-reads what its own tracking notices; with raw SURF flips that is
        // stale-content risk. Off unless `i915.kms_fbc=1`.
        let fbc = m.r(ILK_DPFC_CONTROL);
        ilog!("kms: FBC ILK_DPFC_CONTROL=0x{:08x} (enabled={})", fbc, fbc >> 31);
        if fbc & 1 << 31 != 0 && opt("i915.kms_fbc") != Some(1) {
            m.w(ILK_DPFC_CONTROL, fbc & !(1 << 31));
            ilog!("kms: FBC was left enabled by the firmware: disabled (i915.kms_fbc=1 keeps it)");
        }
        if opt("i915.kmsdebug") == Some(1) && m.r(DE_PIPE_A_IER) & PIPE_FIFO_UNDERRUN == 0 {
            m.w(DE_PIPE_A_IIR, PIPE_FIFO_UNDERRUN);
            m.w(DE_PIPE_A_IMR, m.r(DE_PIPE_A_IMR) & !PIPE_FIFO_UNDERRUN);
        }
    }
    DEBUG.store(opt("i915.kmsdebug") == Some(1), Ordering::Relaxed);
    CRC_ON.store(opt("i915.kmscrc") == Some(1), Ordering::Relaxed);
    CRC_SRC.store(opt("i915.kmscrc_src").unwrap_or(0) as u32, Ordering::Relaxed);
    MMIO.store(m.va, Ordering::Release);
    GSM_VA.store(g.va, Ordering::Release);
    GSM_ENTRIES.store(g.entries as usize, Ordering::Release);
    FAKE.store(d.fake, Ordering::Relaxed);
    ORIG_CTL.store(m.r(preg(reg::PLANE_CTL_1_A)), Ordering::Relaxed);
    ORIG_STRIDE.store(m.r(preg(reg::PLANE_STRIDE_1_A)), Ordering::Relaxed);
    ORIG_OFFSET.store(m.r(preg(reg::PLANE_OFFSET_1_A)), Ordering::Relaxed);
    ORIG_SURF.store(m.r(preg(reg::PLANE_SURF_1_A)), Ordering::Relaxed);
    ORIG_PIPESRC.store(m.r(reg::pipe(reg::PIPESRC_A, PIPE)), Ordering::Relaxed);
    ORIG_PS_CTRL.store(m.r(reg::PS_CTRL_1A), Ordering::Relaxed);
    ORIG_PS_POS.store(m.r(reg::PS_WIN_POS_1A), Ordering::Relaxed);
    ORIG_PS_SZ.store(m.r(reg::PS_WIN_SZ_1A), Ordering::Relaxed);
    ORIG_PSIZE.store(m.r(preg(reg::PLANE_SIZE_1_A)), Ordering::Relaxed);
    ORIG_PPOS.store(m.r(preg(reg::PLANE_POS_1_A)), Ordering::Relaxed);
    for i in 0..WM_LEVELS { ORIG_WM[i].store(m.r(preg(PLANE_WM_1_A) + 4 * i as u32), Ordering::Relaxed); }
    ORIG_WM[8].store(m.r(preg(PLANE_WM_TRANS_1_A)), Ordering::Relaxed);
    let (mut mw, mut mh) = (w, h);
    // A fake device without a firmware framebuffer (aarch64 QEMU has no GOP) still gets a pipe A mode,
    // so the hardware cursor is visible and the DDB plan can be checked there as on x86_64.
    if d.fake && (mw == 0 || mh == 0) { mw = 1920; mh = 1080; }
    ddb_setup(m, mw);
    if !d.fake {
        if let Some((nw, nh)) = native_setup(m, w, h) { mw = nw; mh = nh; }
    }
    MODE_W.store(mw, Ordering::Release);
    MODE_H.store(mh, Ordering::Release);
    for (i, k) in ["i915.kmsdump", "i915.kmsdump2"].iter().enumerate() {
        DUMP_AT[i].store(opt(k).unwrap_or(0) as u32, Ordering::Relaxed);
    }
    if let Some(v) = opt("i915.kmsdump_div") { DUMP_DIV.store(v as u32, Ordering::Relaxed); }
    // The halves registered before the backend itself, so the DRM layer
    // never sees the backend without them (lane kmscursor).
    let vbl = super::vblank::init(d);
    let cur = super::cursor::init(d);
    super::outputs::init(d);
    if EDP_ON.load(Ordering::Relaxed) {
        match super::outputs::read_edp_edid(d) {
            Some(e) => {
                let t = super::edid::panel_preferred(&e, mw, mh).map(|m| crate::kenv::kms::KmsTiming { clock_khz: m.clock_khz, h: m.h, v: m.v, flags: m.flags });
                ilog!("kms: eDP EDID {} bytes over AUX; preferred timing {}", e.len(),
                      match &t { Some(t) => alloc::format!("{}x{} {} kHz (used for the mode list)", t.h[0], t.v[0], t.clock_khz), None => alloc::string::String::from("does not match the native mode; keeping the transcoder mode") });
                crate::kenv::kms::set_panel_edid(e, t);
            }
            None => log("kms: eDP EDID unreadable over AUX; keeping the GOP/transcoder mode"),
        }
    }
    super::pipeb_stub::init(d);
    super::pipeb::init(d);
    super::dispdbg::init(d);
    crate::kenv::kms::register(if super::hw::ccs_offered(opt("i915.ccs")) { &BACKEND } else { &BACKEND_NOCCS });
    ilog!("kms: flips {}; hardware cursor {}",
          if vbl { "on real vblank (queued, armed after the render fence, event at the latching vblank; i915.vblank=0: synchronous + 60 Hz synthetic events)" }
          else { "synchronous, events on the 60 Hz synthetic vblank" },
          if cur { "on pipe A (64x64 ARGB8888; i915.hwcursor=0: composited)" } else { "off (composited by the compositor)" });
    if (mw, mh) != (w, h) {
        ilog!("kms: reporting the panel's native {}x{}@{} (GOP mode {}x{}): the first flip fastsets pipe A (PIPESRC, scaler off); console_restore returns to the GOP state (i915.native=0 keeps the GOP mode)",
              mw, mh, REFRESH.load(Ordering::Relaxed), w, h);
    }
    ilog!("==== G4a KMS registered: card0 scans out {}x{} on pipe A plane 1A (the GOP mode, no modeset; the pipe scaler keeps the panel mode) by PLANE_SURF flips from a {}x{} MiB GGTT window at 0x{:x}; modifiers LINEAR+X_TILED+Y_TILED+Y_TILED_CCS{}; kms_uncached={} kms_clflush={} ppat_cached={} kms_psr={} kmsdebug={} kmsdump={}/{} ====",
          w, h, NSLOT, SLOT >> 20, WIN_BASE, if d.fake { " (fake device: nothing reaches a screen)" } else { "" },
          opt("i915.kms_uncached").unwrap_or(1), opt("i915.kms_clflush").unwrap_or(2), opt("i915.ppat_cached").unwrap_or(4),
          opt("i915.kms_psr").unwrap_or(0), debug() as u8,
          DUMP_AT[0].load(Ordering::Relaxed), DUMP_AT[1].load(Ordering::Relaxed));
}

/// PLANE_CTL of plane 1A saved across a system-sleep cycle (bit 31 = it was on).
static PM_CTL: AtomicU32 = AtomicU32::new(0);

/// System-sleep suspend hook: plane 1A off (no scanout DMA from memory);
/// pipe, port and panel stay up (freeze semantics; S3 will need the full
/// modeset restore).
pub(super) fn pm_plane_off() -> Result<alloc::string::String, alloc::string::String> {
    if FAKE.load(Ordering::Relaxed) || MMIO.load(Ordering::Acquire) == 0 { return Ok(alloc::string::String::from("no KMS display")); }
    let m = mmio();
    let ctl = m.r(preg(reg::PLANE_CTL_1_A));
    PM_CTL.store(ctl, Ordering::SeqCst);
    if ctl >> 31 == 0 { return Ok(alloc::string::String::from("plane 1A already off")); }
    let surf = m.r(preg(reg::PLANE_SURF_1_A));
    m.w(preg(reg::PLANE_CTL_1_A), ctl & !(1 << 31));
    m.w(preg(reg::PLANE_SURF_1_A), surf);
    Ok(alloc::format!("plane 1A off (CTL {:08x} SURF {:08x})", ctl, surf))
}

/// System-sleep resume hook: plane 1A back with its saved control word on
/// the surface it has now; waits (<= 100 ms) until the hardware scans it out.
pub(super) fn pm_plane_on() -> Result<alloc::string::String, alloc::string::String> {
    let ctl = PM_CTL.swap(0, Ordering::SeqCst);
    if ctl >> 31 == 0 { return Ok(alloc::string::String::from("plane 1A was off; left off")); }
    let m = mmio();
    let surf = m.r(preg(reg::PLANE_SURF_1_A));
    m.w(preg(reg::PLANE_CTL_1_A), ctl);
    m.w(preg(reg::PLANE_SURF_1_A), surf);
    let t = crate::kenv::sched::monotonic_ns();
    loop {
        let live = m.r(preg(PLANE_SURFLIVE_1_A));
        let on = m.r(preg(reg::PLANE_CTL_1_A)) >> 31 != 0;
        if on && live & !0xFFF == surf & !0xFFF {
            return Ok(alloc::format!("plane 1A on, scanning out {:08x} after {} us", live, (crate::kenv::sched::monotonic_ns() - t) / 1000));
        }
        if crate::kenv::sched::monotonic_ns() - t > 100_000_000 {
            return Err(alloc::format!("plane 1A: SURFLIVE {:08x} != SURF {:08x} after 100 ms (CTL on={})", live, surf, on));
        }
        crate::kenv::sched::kthread::msleep(1);
    }
}
