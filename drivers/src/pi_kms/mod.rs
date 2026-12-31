//! `pi_kms`: Raspberry Pi 5 display driver, phase A "adopt" (`pi.kms=1`, default off).
//!
//! The firmware's timing, PHY, pixelvalve and clocks stay exactly as booted (no PHY/clock write:
//! the monitor cannot lose sync). We take over only the HVS display list of channel 0 (CRTC A =
//! ch0 / PV0 / HDMI0) and its pixelvalve vblank interrupt: a flip writes a fresh list for the BO
//! (zero copy), points `LPTRS` at it, and completes its event when `DL.LACT` shows the list
//! latched. The firmware's own list words are never overwritten, so `LPTRS := fw head` is always
//! a valid lock-free way back (panic, VT switch, kexec, failure). The first list must latch within
//! 100 ms or KMS marks itself dead and `v3d_scanout` falls back to the copy path.
//!
//! Phase B (`pi.kms=2`, `modeset.rs`): HDMI0 modesets (EDID over DDC, firmware clocks, PHY, pixelvalve,
//! HVS channel re-init), the boot mode restored on kexec, HDMI audio paused around a modeset.
//!
//! Pure parts (host-tested in `drivers/pikms-tests`): `regs`, `dlist`, `pv`, `hvs`, `console`,
//! `timing`, `hdmi_phy`, `edid`, `clk`, `ddc`, `plane`.
//!
//! Planes (`plane.rs`, knobs `pi.kms.cursor=0` / `pi.kms.overlays=0`): two overlay planes (zpos 1, 2) and a
//! cursor plane (top) on CRTC A, linear XRGB/ARGB8888 entries after the primary in the same list, unity but for
//! overlays with `pi.kms.scale=1` (`scaler.rs`). The
//! cursor image is copied into one of two driver buffers; a cursor move rewrites only POS0 of the live
//! list (as Linux `vc4_plane_atomic_async_update`), a geometry change (edge clip, image, show/hide) builds
//! a new list. A commit that touches planes after the primary replaces the not yet latched list.
//!
//! CRTC A is registered with the DRM core through `gpu_kms::KmsModesetA` (+ the EDID mode list) in
//! `v3d_scanout`, CRTC B through `KmsPipe` (`crtcb.rs`).

pub mod clk;
pub mod console;
pub mod ddc;
pub mod dlist;
pub mod edid;
pub mod hdmi;
pub mod hdmi_phy;
pub mod pattern;
mod hotplug;
pub mod bpolicy;
pub mod crtcb;
pub mod hpd;
pub mod hvs;
mod modeset;
pub mod plane;
mod planetest;
pub mod proc;
pub mod pv;
pub mod regs;
pub mod scaler;
pub mod timing;
pub mod yuv;

pub use hotplug::conn_a_connected;
pub use modeset::{big_allowed, boot_mode, current as current_mode, find as find_mode, modes, ready as modeset_ready, set_mode, refuse_bigger_than_boot};

use crate::fx16::Fx16;
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicPtr, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use leandros_lib::mmio::{Mmio, MmioRd};
use mm::kva::{ioremap, CacheMode};
use spin::Mutex;

use crate::drm_device_interface as dri;
use crate::pci::serial_debug;
use crate::DriverError;
use console::{Event, Latch, Phase};
use regs::*;

static HVS_VA: AtomicUsize = AtomicUsize::new(0);
static PV_VA: [AtomicUsize; 2] = [AtomicUsize::new(0), AtomicUsize::new(0)];
static HD_VA: AtomicUsize = AtomicUsize::new(0);
static FW_LPTRS: AtomicU32 = AtomicU32::new(0);
static FW_INTEN: AtomicU32 = AtomicU32::new(0);
/// Our list is (or may be) on screen; false after `restore`.
static ACTIVE: AtomicBool = AtomicBool::new(false);
static DEAD: AtomicBool = AtomicBool::new(false);
static PENDING: AtomicBool = AtomicBool::new(false);
static WANT_IRQ: AtomicBool = AtomicBool::new(false);
static VBL_WANT: AtomicBool = AtomicBool::new(false);
static IRQ_OK: AtomicBool = AtomicBool::new(false);
static LAST_VBL_NS: AtomicU64 = AtomicU64::new(0);
static TIMER: AtomicPtr<sched::hrtimer::HrTimer> = AtomicPtr::new(core::ptr::null_mut());

struct Map(usize);
impl hvs::Regs for Map {
    fn rd(&self, off: usize) -> u32 { unsafe { ((self.0 + off) as *const u32).mmio_read() } }
}
fn hvs_map() -> Map { Map(HVS_VA.load(Ordering::Relaxed)) }
fn rd(off: usize) -> u32 { hvs::Regs::rd(&hvs_map(), off) }
fn wr(off: usize, v: u32) { unsafe { <u32 as Mmio>::mmio_write((HVS_VA.load(Ordering::Relaxed) + off) as *mut u32, v) } }
fn pv_rd(off: usize) -> u32 { unsafe { ((PV_VA[0].load(Ordering::Relaxed) + off) as *const u32).mmio_read() } }
fn pv_wr(off: usize, v: u32) { unsafe { <u32 as Mmio>::mmio_write((PV_VA[0].load(Ordering::Relaxed) + off) as *mut u32, v) } }
fn hd_count() -> u32 { unsafe { ((HD_VA.load(Ordering::Relaxed) + HD_FRAME_COUNT[0]) as *const u32).mmio_read() } }
fn dl_word(w: usize) -> u32 { rd(DLIST_OFF + w * 4) }

const LIST_WORDS: usize = dlist::PLANE_WORDS + 1;
const CURSOR_BYTES: usize = 256 * 256 * 4;
static CURSOR_KNOB: AtomicBool = AtomicBool::new(false);
static OVL_KNOB: AtomicBool = AtomicBool::new(true);
/// `pi.kms.yuv=1` and the filter kernel is loaded: the overlays take NV12 / P030 buffers.
static YUV_ON: AtomicBool = AtomicBool::new(false);
pub fn yuv_planes() -> bool { YUV_ON.load(Ordering::Relaxed) && OVL_KNOB.load(Ordering::Relaxed) }
/// `pi.kms.scale=1` and the filter kernel is loaded: the overlays may be scaled and mirrored.
static SCALE_ON: AtomicBool = AtomicBool::new(false);
pub fn scaled_planes() -> bool { SCALE_ON.load(Ordering::Relaxed) && OVL_KNOB.load(Ordering::Relaxed) }
/// Phys of the two cursor image buffers (CURSOR_BYTES each); 0 when none.
static CURSOR_BUF: AtomicU64 = AtomicU64::new(0);
static CURSOR_ACTIVE: AtomicUsize = AtomicUsize::new(0);

/// Clean the data cache over a kernel VA range (the HVS reads memory, not our cache).
fn dc_clean(va: usize, len: usize) {
    let mut p = va & !63;
    while p < va + len {
        unsafe { core::arch::asm!("dc cvac, {}", in(reg) p, options(nostack, preserves_flags)); }
        p += 64;
    }
    unsafe { core::arch::asm!("dsb sy", options(nostack, preserves_flags)); }
}

struct State {
    port: hvs::Port,
    phase: Phase,
    alloc: dlist::DlistAlloc<32>,
    /// List on screen (0: the firmware's).
    cur: usize,
    /// List written and not yet seen latched.
    pend: usize,
    pending: bool,
    cur_obj: u32,
    pend_obj: u32,
    /// Window of the BO on screen / waiting: (phys, pitch, w, h); a modeset rebuilds the list from it.
    cur_phys: u64, cur_pitch: u32, cur_w: u32, cur_h: u32,
    pend_phys: u64, pend_pitch: u32, pend_w: u32, pend_h: u32,
    ev: u32,
    /// Overlay/cursor planes (index `plane::CURSOR` is the cursor; an object of 0 is the driver's own
    /// cursor buffer) and the UPM/LBM allocator every CRTC's planes draw from.
    slots: plane::SlotSet,
    /// Overlay planes of the commit being applied: the next `queue` or `overlay_show` takes them.
    staged: plane::Staged,
    upm: plane::UpmAlloc,
    /// UPM / LBM blocks released by a hidden plane: (base, handle, frame count then).
    upm_stale: Vec<(u32, u32, u32)>,
    /// The primary the newest list shows (None before the first flip).
    last_prim: Option<Prim>,
    /// Word counts of the lists on screen / pending, their slot BOs (one reference each) and the cursor entry
    /// (absolute dlist word of its CTL0, placement).
    cur_len: usize, pend_len: usize,
    cur_ov: [u32; plane::SLOTS], pend_ov: [u32; plane::SLOTS],
    cur_cursor: Option<(usize, plane::Placed)>, pend_cursor: Option<(usize, plane::Placed)>,
    /// (event, frame count when queued): no-pixel commits waiting for a vblank.
    extra: Vec<(u32, u32)>,
    issued_ns: u64,
    /// Lists that left the screen: (head, frame count then); freed two vblanks later.
    stale: Vec<(usize, u32, usize)>,
    /// BOs that left the screen: (obj, frame count then).
    retire: Vec<(u32, u32)>,
    frames: u32,
    last_hd: u32,
    flips: u64,
}

#[derive(Clone, Copy)]
struct Prim { obj: u32, phys: u64, pitch: u32, w: u32, h: u32 }

static STATE: Mutex<Option<State>> = Mutex::new(None);
type Guard = spin::MutexGuard<'static, Option<State>>;
static QUEUING: AtomicBool = AtomicBool::new(false);
/// The next caller waits for its end, which comes by itself (`LATCH_TIMEOUT_NS`): also when the process is killed.
struct QueueTurn(#[allow(dead_code)] sched::ksync::MustFinish);
impl QueueTurn {
    fn take() -> QueueTurn {
        let stay = sched::ksync::must_finish();
        while QUEUING.compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed).is_err() {
            sched::kthread::sleep_ns(500_000);
        }
        QueueTurn(stay)
    }
}
impl Drop for QueueTurn { fn drop(&mut self) { QUEUING.store(false, Ordering::Release); } }

pub fn is_live() -> bool { HVS_VA.load(Ordering::Relaxed) != 0 && !DEAD.load(Ordering::Relaxed) }

fn log(s: &str) { serial_debug(s); }

/// Map the blocks, read and log the firmware display state, adopt channel 0. `None`: the old
/// sinks are used (the reason is logged once).
pub fn init(cmdline: &str, serror_check: fn() -> Option<u64>) -> Option<(u32, u32)> {
    let level = kms_level(cmdline);
    proc::LEVEL.store(level, Ordering::Relaxed);
    if level == 0 { return None; }
    if crate::bcm2712_id::stepping().stepping != crate::bcm2712_id::Stepping::D0 { log("[pikms] adopt refused: not a D0 stepping\n"); return None; }
    let fail = |why: &str| -> Option<(u32, u32)> {
        proc::set_err(why);
        log(&format!("[pikms] adopt failed: {}\n", why));
        HVS_VA.store(0, Ordering::Relaxed);
        None
    };
    let Some(va) = ioremap(HVS_PHYS, HVS_LEN, CacheMode::Uncached) else { return fail("ioremap hvs") };
    HVS_VA.store(va, Ordering::Relaxed);
    let version = rd(HVS_VERSION);
    if let Some(syn) = serror_check() { return fail(&format!("serror {:#x} on VERSION", syn)); }
    if version & 0xff != HVS_VERSION_D0 { return fail(&format!("hvs version {:#x} is not the D0 layout", version)); }
    for i in 0..2 {
        let Some(p) = ioremap(PV_PHYS[i], PV_LEN, CacheMode::Uncached) else { return fail("ioremap pv") };
        PV_VA[i].store(p, Ordering::Relaxed);
    }
    let Some(hd) = ioremap(HD_PHYS, HD_LEN, CacheMode::Uncached) else { return fail("ioremap hd") };
    HD_VA.store(hd, Ordering::Relaxed);
    let hdmi: [usize; 2] = {
        let mut a = [0usize; 2];
        for i in 0..2 { a[i] = ioremap(HDMI_PHYS[i], HDMI_LEN, CacheMode::Uncached).unwrap_or(0); }
        a
    };
    let rd_at = |base: usize, off: usize| -> u32 { if base == 0 { 0 } else { unsafe { ((base + off) as *const u32).mmio_read() } } };

    // ---- the firmware-state dump (confirms the design's constants) ----
    let (cxm, lbm, ubm, coba, cob) = (rd(HVS_CXM_SIZE), rd(HVS_LBM_SIZE), rd(HVS_UBM_SIZE), rd(HVS_COBA_SIZE), rd(HVS_COB_SIZE));
    log(&format!("[pikms] fw hvs version={:#x} cxm_size={:#x}({} words) lbm_size={:#x} ubm_size={:#x} coba_size={:#x} cob_size={:#x} control={:#010x}\n",
        version, cxm, cxm, lbm, ubm, coba, cob, rd(HVS_CONTROL)));
    let hd0 = [hd_count(), unsafe { ((hd + HD_FRAME_COUNT[1]) as *const u32).mmio_read() }];
    let chs: [hvs::ChannelState; 2] = [hvs::read_channel(&hvs_map(), 0), hvs::read_channel(&hvs_map(), 1)];
    let t0 = sched::monotonic_ns();
    while sched::monotonic_ns().wrapping_sub(t0) < 20_000_000 { core::hint::spin_loop(); }
    let hd1 = [hd_count(), unsafe { ((hd + HD_FRAME_COUNT[1]) as *const u32).mmio_read() }];
    let dl_words = (cxm as usize).clamp(0, DLIST_ADDR_WORDS);
    for n in 0..2usize {
        let c = &chs[n];
        let pvm = Map(PV_VA[n].load(Ordering::Relaxed));
        let (pc, pvc) = (hvs::Regs::rd(&pvm, PV_CONTROL), hvs::Regs::rd(&pvm, PV_V_CONTROL));
        let t = hvs::read_pv_timing(&pvm);
        let sched_ctl = rd_at(hdmi[n], HDMI_SCHEDULER_CONTROL);
        log(&format!("[pikms] fw ch{} ctrl0={:#010x} ctrl1={:#010x} lptrs={:#x} cob={:#010x} status={:#010x} dl={:#x} running={} {}x{} frcnt={}\n",
            n, c.ctrl0, c.ctrl1, c.lptrs, c.cob, c.status, c.dl, c.running() as u8, c.width, c.lines, c.frcnt()));
        log(&format!("[pikms] fw pv{} control={:#x} vcontrol={:#x} inten={:#x} intstat={:#x} stat={:#x} h={}+{}+{}+{} v={}+{}+{}+{} total={}x{} ppc={:?} hd_frames {}->{}(+{}/20ms) hdmi_sched={:#x} hdmi_active={}\n",
            n, pc, pvc, hvs::Regs::rd(&pvm, PV_INTEN), hvs::Regs::rd(&pvm, PV_INTSTAT), hvs::Regs::rd(&pvm, PV_STAT),
            t.hactive, t.hfp, t.hsync, t.hbp, t.vactive, t.vfp, t.vsync, t.vbp, t.htotal(), t.vtotal(), pv::infer_ppc(c.width, t.hactive),
            hd0[n], hd1[n], hd1[n].wrapping_sub(hd0[n]), sched_ctl, (sched_ctl & HDMI_ACTIVE != 0) as u8));
        if c.enabled && c.head() + 40 <= DLIST_ADDR_WORDS {
            let mut raw = [0u32; dlist::MAX_WORDS];
            let nw = dlist::MAX_WORDS.min(DLIST_ADDR_WORDS - c.head());
            for (i, x) in raw.iter_mut().enumerate().take(nw) { *x = dl_word(c.head() + i); }
            for (r, row) in raw[..nw.min(72)].chunks(8).enumerate() {
                log(&format!("[pikms] fw ch{} dl[{}..]: {}\n", n, c.head() + r * 8, row.iter().map(|x| format!("{:08x}", x)).collect::<Vec<_>>().join(" ")));
            }
            match dlist::walk(&raw[..nw]) {
                Ok(li) => for (i, p) in li.planes[..li.n].iter().enumerate() {
                    log(&format!("[pikms] fw ch{} plane{} at={} words={} ctl0={:#010x} unity={} linear={} src={}x{} phys={:#x} pitch={} upm base={} handle={} size={}\n",
                        n, i, p.at, p.words, p.ctl0, p.unity as u8, p.linear as u8, p.src_w, p.src_h, p.phys, p.pitch, p.upm_base, p.upm_handle, p.upm_size)); },
                Err(e) => log(&format!("[pikms] fw ch{} list head={} does not walk: {:?}\n", n, c.head(), e)),
            }
        }
    }
    if let Some(syn) = serror_check() { return fail(&format!("serror {:#x} in the firmware-state read", syn)); }

    // ---- adopt channel 0 / PV0 / HDMI0 ----
    let pvm = Map(PV_VA[0].load(Ordering::Relaxed));
    let c0 = chs[0];
    let timing = hvs::read_pv_timing(&pvm);
    let hdmi_active = rd_at(hdmi[0], HDMI_SCHEDULER_CONTROL) & HDMI_ACTIVE != 0;
    let port = match hvs::assess(&c0, hvs::Regs::rd(&pvm, PV_CONTROL), hvs::Regs::rd(&pvm, PV_V_CONTROL), hdmi_active, timing, dl_words, dl_word) {
        Ok(p) => p,
        Err(why) => return fail(&format!("ch0 not adoptable: {}", why.text())),
    };
    if let Some((fb, w, h, pitch)) = crate::framebuffer::get_hardware_fb_info() {
        if port.primary.phys != fb || port.primary.src_w != w || port.primary.src_h != h || port.primary.pitch != pitch {
            return fail("firmware plane differs from the firmware framebuffer");
        }
    }
    FW_LPTRS.store(c0.lptrs, Ordering::Relaxed);
    FW_INTEN.store(hvs::Regs::rd(&pvm, PV_INTEN), Ordering::Relaxed);
    let hi = dl_words.min(DLIST_ADDR_WORDS);
    // Lists an earlier kernel left behind (never refilled): reclaim them, except any a channel runs.
    let live: [usize; 4] = [chs[0].head(), chs[0].lact(), chs[1].head(), chs[1].lact()];
    let mut reclaimed = 0u32;
    {
        let ram: Vec<u32> = (2048..hi).map(dl_word).collect();
        let mut i = 0usize;
        while i < ram.len() {
            let at = 2048 + i;
            if let Some(len) = plane::our_list_len(&ram[i..(i + plane::LIST_MAX).min(ram.len())]) {
                if !live.iter().any(|&l| l < at + len && at <= l + plane::LIST_MAX) {
                    for k in 0..len { wr(DLIST_OFF + (at + k) * 4, DLIST_FREE); }
                    reclaimed += 1;
                    i += len;
                    continue;
                }
            }
            i += 1;
        }
    }
    if reclaimed != 0 { log(&format!("[pikms] reclaimed {} stale display lists left by an earlier kernel\n", reclaimed)); }
    let mut alloc = dlist::DlistAlloc::<32>::new(2048, hi);
    // Confirm room exists before committing.
    let probe = alloc.alloc(plane::LIST_MAX, |at, len| (0..len).all(|i| { let x = dl_word(at + i); x == DLIST_FREE || x == 0 }));
    let Some(p0) = probe else {
        let (mut free, mut zero, mut other) = (0u32, 0u32, 0u32);
        let mut first_other = [0usize; 4];
        for w in 2048..hi {
            match dl_word(w) { DLIST_FREE => free += 1, 0 => zero += 1, _ => { if (other as usize) < 4 { first_other[other as usize] = w; } other += 1; } }
        }
        log(&format!("[pikms] dlist RAM {}..{}: free={} zero={} other={} first_other_at={:?} words@2048={:08x} {:08x}\n", 2048, hi, free, zero, other, first_other, dl_word(2048), dl_word(2049)));
        let row = |a: usize| (0..10).map(|i| format!("{:08x}", dl_word(a + i))).collect::<Vec<_>>().join(" ");
        log(&format!("[pikms] dlist@2048: {}\n[pikms] dlist@2058: {}\n[pikms] dlist@2068: {}\n", row(2048), row(2058), row(2068)));
        return fail("no free dlist RAM");
    };
    alloc.free(p0);
    proc::DLIST_TOTAL.store(hi as u32, Ordering::Relaxed);
    // UPM: what the firmware's planes (both channels) occupy stays reserved; ours come from the rest.
    let mut upm = plane::UpmAlloc::new();
    {
        let p = &port.primary;
        upm.reserve(p.upm_base, plane::upm_units(p.pitch, p.upm_size), p.upm_handle);
        if chs[1].enabled && chs[1].head() + 40 <= DLIST_ADDR_WORDS {
            let mut raw = [0u32; dlist::MAX_WORDS];
            let nw = dlist::MAX_WORDS.min(DLIST_ADDR_WORDS - chs[1].head());
            for (i, x) in raw.iter_mut().enumerate().take(nw) { *x = dl_word(chs[1].head() + i); }
            if let Ok(li) = dlist::walk(&raw[..nw]) {
                for q in li.planes[..li.n].iter().filter(|q| q.unity && q.pitch != 0) {
                    upm.reserve(q.upm_base, plane::upm_units(q.pitch, q.upm_size), q.upm_handle);
                }
            }
        }
    }
    let asked = |k: &str| cmdline.split_ascii_whitespace().any(|t| t == k);
    let (yuv, scale) = (asked("pi.kms.yuv=1"), asked("pi.kms.scale=1"));
    if yuv || scale {
        // A scaled firmware plane on channel 1 would use line buffers we do not know about.
        let fw_scales = chs[1].enabled && {
            let head = chs[1].head();
            let n = dlist::MAX_WORDS.min(DLIST_ADDR_WORDS.saturating_sub(head));
            let raw: Vec<u32> = (0..n).map(|i| dl_word(head + i)).collect();
            dlist::walk(&raw).map_or(true, |li| li.planes[..li.n].iter().any(|q| !q.unity))
        };
        upm.kernel = if fw_scales { None } else { load_kernel(&mut alloc, hi) };
        upm.scale = scale && upm.kernel.is_some();
        SCALE_ON.store(upm.scale, Ordering::Relaxed);
        YUV_ON.store(yuv && upm.kernel.is_some(), Ordering::Relaxed);
        let on = |v: bool| if v && upm.kernel.is_some() { "on" } else { "off" };
        log(&format!("[pikms] yuv overlays: {}, scaled overlays: {} (kernel at {:?}, fw_scales={})\n", on(yuv), on(scale), upm.kernel, fw_scales as u8));
    }
    let knob = |k: &str| !cmdline.split_ascii_whitespace().any(|t| t == k);
    CURSOR_KNOB.store(knob("pi.kms.cursor=0"), Ordering::Relaxed);
    OVL_KNOB.store(knob("pi.kms.overlays=0"), Ordering::Relaxed);
    if CURSOR_KNOB.load(Ordering::Relaxed) {
        if let Some(phys) = mm::buddy::alloc(7) {
            unsafe { core::ptr::write_bytes(mm::phys_to_virt(phys) as *mut u8, 0, 2 * CURSOR_BYTES); }
            dc_clean(mm::phys_to_virt(phys), 2 * CURSOR_BYTES);
            CURSOR_BUF.store(phys as u64, Ordering::Release);
        } else { log("[pikms] no memory for the cursor buffers: no hardware cursor\n"); CURSOR_KNOB.store(false, Ordering::Relaxed); }
    }
    *STATE.lock() = Some(State {
        port, phase: Phase::Adopted, alloc, cur: 0, pend: 0, pending: false, cur_obj: 0, pend_obj: 0, ev: 0,
        cur_phys: 0, cur_pitch: 0, cur_w: 0, cur_h: 0, pend_phys: 0, pend_pitch: 0, pend_w: 0, pend_h: 0,
        slots: plane::SlotSet::new(), staged: plane::Staged::new(), upm, upm_stale: Vec::new(), last_prim: None,
        cur_len: 0, pend_len: 0, cur_ov: [0; plane::SLOTS], pend_ov: [0; plane::SLOTS], cur_cursor: None, pend_cursor: None,
        extra: Vec::new(), issued_ns: 0, stale: Vec::new(), retire: Vec::new(), frames: 0, last_hd: hd_count(), flips: 0,
    });
    let tm = alloc::boxed::Box::into_raw(sched::hrtimer::HrTimer::new(tick, 0, sched::hrtimer::TimerMode::Worker));
    TIMER.store(tm, Ordering::Release);
    match crate::irq::request_irq(crate::irq::IrqSource::Line(crate::bcm2712_gpio::spi_intid(PV_SPI[0])), isr, 0) {
        Ok(h) => { core::mem::forget(h); IRQ_OK.store(true, Ordering::Relaxed); }
        Err(e) => log(&format!("[pikms] pv0 irq unavailable ({:?}); the 2 ms safety poll completes flips\n", e)),
    }
    crate::kenv::dma_quiesce_register("pi-kms", quiesce);
    *proc::MODE.lock() = format!("{}x{} ({}x{} total)", c0.width, c0.lines, timing.htotal(), timing.vtotal());
    proc::LIVE.store(1, Ordering::Relaxed);
    if level >= 2 {
        proc::KNOB_BIG.store(cmdline.split_ascii_whitespace().any(|t| t == "pi.kms.big=1"), Ordering::Relaxed);
        proc::KNOB_NOTIFY.store(!cmdline.split_ascii_whitespace().any(|t| t == "pi.kms.notify=0"), Ordering::Relaxed);
        modeset::init(cmdline, hd, timing, pv::infer_ppc(c0.width, timing.hactive));
        hotplug::start(cmdline, hd);
        crtcb::init(cmdline);
    }
    if let Some(v) = cmdline.split_ascii_whitespace().find_map(|t| t.strip_prefix("pi.kms.planetest=")) {
        let delay: u64 = v.parse().unwrap_or(40);
        if sched::kthread::spawn("pikms-planetest", move || planetest::run(delay)).is_none() { log("[pikms] planetest thread did not start\n"); }
    }
    log(&format!("[pikms] adopt ch0 {}x{} fw plane ptr={:#x} pitch={} lptrs={:#x} lact={:#x} irq={}\n",
        c0.width, c0.lines, port.primary.phys, port.primary.pitch, c0.lptrs, c0.dl, IRQ_OK.load(Ordering::Relaxed) as u8));
    Some((c0.width, c0.lines))
}

pub fn mode() -> (u32, u32, u32) {
    match STATE.try_lock() {
        Some(g) => g.as_ref().map_or((0, 0, 60), |s| {
            let hz = modeset::current().map_or(60, |m| (m.refresh_mhz() + 500) / 1000);
            (s.port.ch.width, s.port.ch.lines, hz)
        }),
        None => (0, 0, 60),
    }
}

/// Put the firmware list back. Lock-free (panic path, VT switch, kexec stop hook).
pub fn restore() {
    if !ACTIVE.swap(false, Ordering::AcqRel) { return; }
    wr(ch(0, CH_LPTRS), FW_LPTRS.load(Ordering::Relaxed));
}

fn update_inten() {
    let want = PENDING.load(Ordering::Acquire) || VBL_WANT.load(Ordering::Acquire);
    WANT_IRQ.store(want, Ordering::Release);
    if PV_VA[0].load(Ordering::Relaxed) == 0 || !IRQ_OK.load(Ordering::Relaxed) { return; }
    let fw = FW_INTEN.load(Ordering::Relaxed);
    pv_wr(PV_INTEN, if want { pv::inten_on(fw) } else { pv::inten_off(fw) });
}

fn give_up(why: &str) {
    DEAD.store(true, Ordering::Release);
    restore();
    let fw = FW_INTEN.load(Ordering::Relaxed);
    if PV_VA[0].load(Ordering::Relaxed) != 0 { pv_wr(PV_INTEN, fw); }
    proc::LIVE.store(2, Ordering::Relaxed);
    proc::set_err(why);
    log(&format!("[pikms] dead, falling back to the copy sink: {}\n", why));
}

fn complete(ev: u32, seq: u32, now: u64) {
    if ev != 0 {
        dri::ext_event_complete(ev, seq, now);
        proc::EVENTS.fetch_add(1, Ordering::Relaxed);
    }
}

/// Advance frame counting, notice a latch, complete events, free what left the screen. Any
/// context that holds the state lock; `from_irq` marks a vblank interrupt.
fn service(s: &mut State, now: u64, from_irq: bool) {
    let hd = hd_count();
    s.frames = s.frames.wrapping_add(pv::frames_between(s.last_hd, hd));
    s.last_hd = hd;
    let lact = rd(ch(0, CH_DL)) & DL_LACT_MASK;
    if s.pending {
        let screen_fw = !ACTIVE.load(Ordering::Acquire);
        match console::latch_check(lact, s.pend as u32, now.wrapping_sub(s.issued_ns)) {
            Latch::Latched => {
                if s.cur != 0 { s.stale.push((s.cur, s.frames, s.cur_len)); }
                if s.cur_obj != 0 { s.retire.push((s.cur_obj, s.frames)); }
                for o in core::mem::take(&mut s.cur_ov) { if o != 0 { s.retire.push((o, s.frames)); } }
                s.cur = s.pend;
                s.cur_len = s.pend_len;
                s.cur_cursor = s.pend_cursor;
                s.cur_ov = s.pend_ov;
                s.cur_obj = s.pend_obj;
                (s.cur_phys, s.cur_pitch, s.cur_w, s.cur_h) = (s.pend_phys, s.pend_pitch, s.pend_w, s.pend_h);
                s.pending = false;
                s.phase = console::next(s.phase, Event::Latched);
                proc::LATCHED.fetch_add(1, Ordering::Relaxed);
                if !from_irq { proc::POLLED.fetch_add(1, Ordering::Relaxed); }
                if now.wrapping_sub(s.issued_ns) > 40_000_000 { proc::LATE.fetch_add(1, Ordering::Relaxed); }
                let ev = core::mem::take(&mut s.ev);
                complete(ev, s.frames, now);
            }
            Latch::TimedOut => {
                s.phase = console::next(s.phase, Event::LatchTimeout);
                s.pending = false;
                let ev = core::mem::take(&mut s.ev);
                give_up(&format!("list at {} never became active (lact={:#x})", s.pend, lact));
                complete(ev, s.frames, now);
            }
            Latch::Waiting if screen_fw => {
                // The firmware list was restored while a flip was in flight: nothing will latch.
                s.pending = false;
                let ev = core::mem::take(&mut s.ev);
                complete(ev, s.frames, now);
            }
            Latch::Waiting => {}
        }
    }
    if !s.pending {
        let frames = s.frames;
        let (done, keep): (Vec<_>, Vec<_>) = core::mem::take(&mut s.extra).into_iter().partition(|(_, at)| frames != *at);
        s.extra = keep;
        for (e, _) in done { complete(e, frames, now); }
    }
    let frames = s.frames;
    let on_screen = s.cur;
    let mut keep = Vec::new();
    for (h, at, len) in core::mem::take(&mut s.stale) {
        if frames.wrapping_sub(at) >= 2 && h != on_screen && h != (lact as usize) {
            // Back to the firmware's free pattern, so the space passes `region_free` when reused.
            for i in 0..len { wr(DLIST_OFF + (h + i) * 4, DLIST_FREE); }
            s.alloc.free(h);
        } else { keep.push((h, at, len)); }
    }
    s.stale = keep;
    let mut keep = Vec::new();
    for (b, h, at) in core::mem::take(&mut s.upm_stale) {
        if frames.wrapping_sub(at) >= 2 { s.upm.free(b, h); } else { keep.push((b, h, at)); }
    }
    s.upm_stale = keep;
    proc::UPM_USED.store(s.upm.used_units(), Ordering::Relaxed);
    let mut keep = Vec::new();
    for (o, at) in core::mem::take(&mut s.retire) {
        if frames.wrapping_sub(at) >= 2 { dri::v3d_scanout_unref(o); } else { keep.push((o, at)); }
    }
    s.retire = keep;
    PENDING.store(s.pending || !s.extra.is_empty(), Ordering::Release);
    proc::DLIST_USED.store(s.alloc.used_words() as u32, Ordering::Relaxed);
}

extern "C" fn isr(_ctx: usize) -> crate::irq::IrqReturn {
    use crate::irq::IrqReturn;
    let stat = pv_rd(PV_INTSTAT);
    let a = pv::irq_action(stat);
    if !a.vblank { return IrqReturn::None; }
    pv_wr(PV_INTSTAT, a.ack);
    let now = sched::monotonic_ns();
    LAST_VBL_NS.store(now, Ordering::Relaxed);
    proc::IRQS.fetch_add(1, Ordering::Relaxed);
    let seq = hd_count();
    proc::LAST_VBL_SEQ.store(seq, Ordering::Relaxed);
    crate::drm_vblank::vblank_handle(0, seq, now); // CRTC A (B has its own isr in crtcb.rs)
    if !DEAD.load(Ordering::Relaxed) {
        if let Some(mut g) = STATE.try_lock() {
            if let Some(s) = g.as_mut() { service(s, now, true); }
        }
        update_inten();
    }
    IrqReturn::Handled
}

fn arm(at: u64) {
    let p = TIMER.load(Ordering::Acquire);
    if p.is_null() { return; }
    let t = unsafe { &*p };
    t.cancel();
    t.start_at(at, 0);
}

extern "C" fn tick(_ctx: usize) {
    if DEAD.load(Ordering::Relaxed) { return; }
    let now = sched::monotonic_ns();
    let Some(mut g) = STATE.try_lock() else { arm(now + 500_000); return };
    let Some(s) = g.as_mut() else { return };
    service(s, now, false);
    if s.pending || !s.extra.is_empty() { arm(now + 2_000_000); }
    else if !s.stale.is_empty() || !s.retire.is_empty() || !s.upm_stale.is_empty() { arm(now + 20_000_000); }
    drop(g);
    update_inten();
}

/// kexec stop hook: the firmware list back on screen, then (once it has surely latched) our
/// lists refilled with the firmware's free-space pattern; the pixelvalve interrupt mask restored.
fn quiesce() -> bool {
    hotplug::stop_for_kexec();
    modeset::restore_boot();
    let was = ACTIVE.load(Ordering::Acquire);
    restore();
    if PV_VA[0].load(Ordering::Relaxed) != 0 { pv_wr(PV_INTEN, FW_INTEN.load(Ordering::Relaxed)); }
    if !was { return true; }
    let lists: Vec<(usize, usize)> = match STATE.try_lock() {
        Some(g) => g.as_ref().map_or(Vec::new(), |s| { let mut v: Vec<(usize, usize)> = s.stale.iter().map(|x| (x.0, x.2)).collect(); v.push((s.cur, s.cur_len)); v.push((s.pend, s.pend_len)); v }),
        None => return true,
    };
    let fw_lact = FW_LPTRS.load(Ordering::Relaxed) & 0xfff;
    let t0 = sched::monotonic_ns();
    while (rd(ch(0, CH_DL)) & 0xfff) != fw_lact && sched::monotonic_ns().wrapping_sub(t0) < 50_000_000 { core::hint::spin_loop(); }
    let t1 = sched::monotonic_ns();
    while sched::monotonic_ns().wrapping_sub(t1) < 20_000_000 { core::hint::spin_loop(); }
    if (rd(ch(0, CH_DL)) & 0xfff) == fw_lact {
        for (off, len) in lists.into_iter().filter(|&(o, _)| o != 0) { for i in 0..len { wr(DLIST_OFF + (off + i) * 4, DLIST_FREE); } }
    }
    true
}

pub fn busy() -> bool { PENDING.load(Ordering::Acquire) }

pub fn wait_idle(timeout_ns: u64) -> bool {
    let t0 = sched::monotonic_ns();
    while busy() {
        if sched::monotonic_ns().wrapping_sub(t0) > timeout_ns { return false; }
        sched::kthread::sleep_ns(500_000);
    }
    true
}

/// Complete `ev` at the next vblank without changing the picture.
pub fn event(ev: u32) {
    let mut g = STATE.lock();
    let Some(s) = g.as_mut() else { complete(ev, 0, sched::monotonic_ns()); return };
    s.extra.push((ev, s.frames));
    PENDING.store(true, Ordering::Release);
    drop(g);
    update_inten();
    arm(sched::monotonic_ns() + 2_000_000);
}

pub fn vblank_enable(on: bool) -> bool {
    VBL_WANT.store(on, Ordering::Release);
    update_inten();
    IRQ_OK.load(Ordering::Relaxed)
}

/// Hardware vblank counter (HD FRAME_COUNT) and the monotonic time of the latest vblank.
pub fn frame() -> (u32, u64) {
    let t = LAST_VBL_NS.load(Ordering::Relaxed);
    (hd_count(), if t == 0 { sched::monotonic_ns() } else { t })
}

/// Sleep (releasing the state lock) until the list at `head` is the one the HVS runs.
fn wait_latch(mut g: Guard, head: usize, issued: u64) -> (Guard, bool) {
    loop {
        let now = sched::monotonic_ns();
        match console::latch_check(rd(ch(0, CH_DL)), head as u32, now.wrapping_sub(issued)) {
            Latch::Latched => return (g, true),
            Latch::TimedOut => return (g, false),
            Latch::Waiting => {}
        }
        drop(g);
        sched::kthread::sleep_ns(1_000_000);
        g = STATE.lock();
        match g.as_ref() { Some(s) if s.pending && s.pend == head => {} _ => return (g, true) }
    }
}

pub fn flip(obj: u32, phys: u64, w: u32, h: u32, pitch: u32) -> Result<(), DriverError> { queue(obj, phys, w, h, pitch, 0) }

/// Queue the BO window on channel 0 and return at once; `ev` (nonzero) completes at the latch.
pub fn queue(obj: u32, phys: u64, w: u32, h: u32, pitch: u32, ev: u32) -> Result<(), DriverError> {
    if DEAD.load(Ordering::Relaxed) { return Err(DriverError::NotFound); }
    let _turn = QueueTurn::take();
    let mut g = STATE.lock();
    {
        let s = g.as_mut().ok_or(DriverError::NotFound)?;
        if !console::flip_allowed(s.phase) { return Err(DriverError::NotFound); }
        let ok = if proc::LEVEL.load(Ordering::Relaxed) >= 2 { dlist::bo_fits(w, h, phys, pitch) } else { dlist::bo_matches(&s.port.primary, w, h, phys, pitch) };
        if !ok { return Err(DriverError::InvalidParameter); }
    }
    service(g.as_mut().unwrap(), sched::monotonic_ns(), false);
    if g.as_ref().unwrap().pending {
        let (head, issued) = { let s = g.as_ref().unwrap(); (s.pend, s.issued_ns) };
        let (g2, ok) = wait_latch(g, head, issued);
        g = g2;
        if !ok {
            let s = g.as_mut().unwrap();
            s.phase = console::next(s.phase, Event::LatchTimeout);
            give_up(&format!("list at {} never became active", head));
            return Err(DriverError::Io);
        }
        service(g.as_mut().unwrap(), sched::monotonic_ns(), false);
    }
    let s = g.as_mut().ok_or(DriverError::NotFound)?;
    let prim = Prim { obj, phys, pitch, w, h };
    // The commit's overlay planes go into the same list as its primary.
    let (old, _) = apply_staged(s);
    let comp = match compose(s, &prim) { Ok(c) => c, Err(e) => { s.slots.undo(&old); return Err(e); } };
    s.staged = plane::Staged::new();
    let head = comp.head;
    let now = sched::monotonic_ns();
    install(s, comp, &prim, now, false);
    s.ev = ev;
    s.flips += 1;
    s.phase = console::next(s.phase, Event::Flip);
    proc::FLIPS.fetch_add(1, Ordering::Relaxed);
    let first = s.phase == Phase::Proving;
    let nflips = s.flips;
    if first {
        // Prove the takeover before trusting it: the list must latch within 100 ms.
        let (g2, ok) = wait_latch(g, head, now);
        g = g2;
        let Some(s) = g.as_mut() else { return Err(DriverError::NotFound) };
        if !ok {
            s.phase = console::next(s.phase, Event::LatchTimeout);
            give_up("first list never latched");
            s.pending = false;
            return Err(DriverError::Io);
        }
        service(s, sched::monotonic_ns(), false);
        log(&format!("[pikms] takeover proven: list {} latched, zero-copy scanout ptr={:#x} pitch={} irq={}\n", head, phys, pitch, IRQ_OK.load(Ordering::Relaxed) as u8));
    }
    drop(g);
    update_inten();
    arm(sched::monotonic_ns() + 2_000_000);
    if crate::kms_v3d::flip_log_due(nflips) {
        log(&format!("[pikms] flip {} list={} ptr={:#x} pitch={} lact={:#x} irqs={}\n", nflips, head, phys, pitch,
            rd(ch(0, CH_DL)) & 0xfff, proc::IRQS.load(Ordering::Relaxed)));
    }
    Ok(())
}

/// Put the PPF filter kernel of the YUV and scaled planes in dlist RAM, once: a copy an earlier kernel left
/// there (it stays across a kexec) is used again. Returns its word offset.
fn load_kernel(alloc: &mut dlist::DlistAlloc<32>, hi: usize) -> Option<u32> {
    let k = yuv::kernel_words();
    let same = |at: usize| k.iter().enumerate().all(|(i, &w)| dl_word(at + i) == w);
    // `DlistAlloc` hands out 8-word aligned blocks, so a copy of ours is on such a boundary.
    if (2048..hi.saturating_sub(k.len())).step_by(8).any(same) {
        if let Some(at) = alloc.alloc(k.len(), |at, _| same(at)) { return Some(at as u32); }
    }
    let at = alloc.alloc(k.len(), |at, n| (0..n).all(|i| { let x = dl_word(at + i); x == DLIST_FREE || x == 0 }))?;
    for (i, w) in k.iter().enumerate() { wr(DLIST_OFF + (at + i) * 4, *w); }
    unsafe { core::arch::asm!("dsb sy", options(nostack, preserves_flags)); }
    Some(at as u32)
}

// ---- list composition: primary + overlay/cursor planes -------------------------------------------

/// A composed list written to dlist RAM, not yet pointed at.
struct Comp {
    head: usize,
    len: usize,
    ov: [u32; plane::SLOTS],
    cursor: Option<(usize, plane::Placed)>,
}

fn unref_all(prim: u32, ov: &[u32; plane::SLOTS]) {
    if prim != 0 { dri::v3d_scanout_unref(prim); }
    for &o in ov { if o != 0 { dri::v3d_scanout_unref(o); } }
}

/// Hide slot `i`; its HVS memory is freed once the HVS has surely left it.
fn hide_slot(s: &mut State, i: usize) {
    let State { slots, upm_stale, frames, .. } = s;
    slots.hide(i, &mut |b, h| upm_stale.push((b, h, *frames)));
}

/// Write a list showing `prim` plus every visible slot; takes one BO reference per plane.
fn compose(s: &mut State, p: &Prim) -> Result<Comp, DriverError> {
    if p.obj != 0 && !dri::v3d_scanout_ref_obj(p.obj) { return Err(DriverError::NotFound); }
    let (cw, chh) = (s.port.ch.width, s.port.ch.lines);
    let prim_list = dlist::build_primary_sized(&s.port.fw_words, p.phys, p.pitch, p.w, p.h);
    let mut prim_words = [0u32; plane::WORDS];
    prim_words.copy_from_slice(&prim_list[..plane::WORDS]);
    let State { slots, upm, upm_stale, frames, .. } = s;
    let c = slots.compose(&prim_words, cw, chh, upm, &mut |b, h| upm_stale.push((b, h, *frames)), &mut |_, o| dri::v3d_scanout_ref_obj(o));
    if c.no_mem { proc::set_err("no HVS memory for a plane"); }
    let plane::Composed { out, len, offs, ov, cursor, .. } = c;
    {
        let o = plane::stack_order(&s.slots.zpos);
        let code = (o[0] * 100 + o[1] * 10 + o[2]) as u32;
        if proc::LIST_ORDER.swap(code, Ordering::Relaxed) != code && offs[0].is_some() && offs[1].is_some() { proc::ZPOS_REORDERS.fetch_add(1, Ordering::Relaxed); }
    }
    let Some(head) = s.alloc.alloc(len, |at, n| (0..n).all(|i| { let x = dl_word(at + i); x == DLIST_FREE || x == 0 })) else {
        unref_all(p.obj, &ov);
        proc::set_err("no free dlist RAM");
        return Err(DriverError::Io);
    };
    for (i, wd) in out[..len].iter().enumerate() { wr(DLIST_OFF + (head + i) * 4, *wd); }
    unsafe { core::arch::asm!("dsb sy", options(nostack, preserves_flags)); }
    Ok(Comp { head, len, ov, cursor: cursor.map(|(o, pl)| (head + o, pl)) })
}

/// Point the channel at a composed list. `replace`: a list still waiting to latch is dropped in favour of
/// this one (its event stays queued and completes when this one latches).
fn install(s: &mut State, c: Comp, p: &Prim, now: u64, replace: bool) {
    if replace && s.pending {
        s.stale.push((s.pend, s.frames, s.pend_len));
        if s.pend_obj != 0 { s.retire.push((s.pend_obj, s.frames)); }
        for o in core::mem::take(&mut s.pend_ov) { if o != 0 { s.retire.push((o, s.frames)); } }
    }
    s.pend = c.head;
    s.pend_len = c.len;
    s.pend_obj = p.obj;
    s.pend_ov = c.ov;
    s.pend_cursor = c.cursor;
    (s.pend_phys, s.pend_pitch, s.pend_w, s.pend_h) = (p.phys, p.pitch, p.w, p.h);
    s.last_prim = Some(*p);
    s.pending = true;
    s.issued_ns = now;
    PENDING.store(true, Ordering::Release);
    ACTIVE.store(true, Ordering::Release);
    wr(ch(0, CH_LPTRS), c.head as u32);
}

/// Show the current planes again (a slot changed): a fresh list for the primary that is up, replacing a
/// pending one. Nothing to do before the first BO flip (the slots are picked up by it).
fn rebuild() -> Result<(), DriverError> {
    if DEAD.load(Ordering::Relaxed) { return Err(DriverError::NotFound); }
    let _turn = QueueTurn::take();
    let mut g = STATE.lock();
    let s = g.as_mut().ok_or(DriverError::NotFound)?;
    if !console::flip_allowed(s.phase) { return Err(DriverError::NotFound); }
    let Some(p) = s.last_prim else { return Ok(()) };
    if s.phase == Phase::Proving { return Ok(()); }
    let now = sched::monotonic_ns();
    let comp = compose(s, &p)?;
    install(s, comp, &p, now, true);
    proc::PLANE_LISTS.fetch_add(1, Ordering::Relaxed);
    drop(g);
    update_inten();
    arm(sched::monotonic_ns() + 2_000_000);
    Ok(())
}

// ---- overlay planes -----------------------------------------------------------------------------

/// Overlay planes of CRTC A.
pub fn overlay_count() -> usize {
    if is_live() && OVL_KNOB.load(Ordering::Relaxed) && proc::LIVE.load(Ordering::Relaxed) == 1 { plane::OVERLAYS } else { 0 }
}

/// Atomic check (TEST_ONLY and real commits): the plane clips, is unity unless scaling is on, its HVS memory and a list fit.
pub fn overlay_check(idx: usize, r: &plane::Req) -> Result<(), DriverError> {
    if idx >= plane::OVERLAYS { return Err(DriverError::InvalidParameter); }
    let mut g = STATE.lock();
    let s = g.as_mut().ok_or(DriverError::NotFound)?;
    s.slots.check(idx, r, s.port.ch.width, s.port.ch.lines, &s.upm).map_err(|e| {
        match e {
            plane::PlaneErr::NoUpm => proc::set_err("overlay check: no UPM space"),
            plane::PlaneErr::NoLbm => proc::set_err("overlay check: no line-buffer space"),
            _ => {}
        }
        DriverError::InvalidParameter
    })?;
    if plane::place_with(r, s.port.ch.width, s.port.ch.lines, s.upm.scale).ok().flatten().is_none() { return Ok(()); }
    match s.alloc.alloc(plane::LIST_MAX, |at, n| (0..n).all(|i| { let x = dl_word(at + i); x == DLIST_FREE || x == 0 })) {
        Some(at) => { s.alloc.free(at); Ok(()) }
        None => { proc::set_err("overlay check: no free dlist RAM"); Err(DriverError::InvalidParameter) }
    }
}

/// Set overlay `idx`'s stacking value; takes effect with the next list.
pub fn overlay_zpos(idx: usize, z: u32) -> Result<(), DriverError> {
    if idx >= plane::OVERLAYS { return Err(DriverError::InvalidParameter); }
    let mut g = STATE.lock();
    let s = g.as_mut().ok_or(DriverError::NotFound)?;
    s.slots.zpos[idx] = z.min(plane::CURSOR_ZPOS - 1);
    Ok(())
}

/// Current stacking value of overlay `idx`.
pub fn overlay_zpos_get(idx: usize) -> u32 {
    STATE.lock().as_ref().map_or(1 + idx as u32, |s| s.slots.zpos[idx.min(plane::OVERLAYS - 1)])
}

/// Note what the commit being applied asks of overlay `idx`: show (`Some((obj, req))`) or hide it. On screen
/// with the commit's flip (`queue`), or without one by `overlay_show`.
pub fn overlay_stage(idx: usize, plane_req: Option<(u32, plane::Req)>, zpos: Option<u32>) -> Result<(), DriverError> {
    if idx >= plane::OVERLAYS { return Err(DriverError::InvalidParameter); }
    let mut g = STATE.lock();
    let s = g.as_mut().ok_or(DriverError::NotFound)?;
    s.staged.set(idx, plane_req, zpos);
    proc::OVL_SETS.fetch_add(1, Ordering::Relaxed);
    Ok(())
}

/// The commit failed before anything of it was shown.
pub fn overlay_drop() {
    if let Some(s) = STATE.lock().as_mut() { s.staged = plane::Staged::new(); }
}

fn apply_staged(s: &mut State) -> (plane::Saved, bool) {
    let State { slots, staged, upm_stale, frames, .. } = s;
    slots.apply(staged, &mut |b, h| upm_stale.push((b, h, *frames)))
}

/// The staged planes become the current ones without a list: the next list has them.
pub fn overlay_keep() {
    if let Some(s) = STATE.lock().as_mut() { apply_staged(s); s.staged = plane::Staged::new(); }
}

/// Show the staged planes with the primary that is up; nothing to do when the commit's flip took them.
pub fn overlay_show() -> Result<(), DriverError> {
    let old = {
        let mut g = STATE.lock();
        let s = g.as_mut().ok_or(DriverError::NotFound)?;
        if s.staged.is_empty() { return Ok(()); }
        let (old, changed) = apply_staged(s);
        s.staged = plane::Staged::new();
        if !changed { return Ok(()); }
        old
    };
    rebuild().map_err(|e| { if let Some(s) = STATE.lock().as_mut() { s.slots.undo(&old); } e })
}

/// Show or hide overlay `idx` now, without a flip.
pub fn overlay_set(idx: usize, plane_req: Option<(u32, plane::Req)>) -> Result<(), DriverError> {
    overlay_stage(idx, plane_req, None)?;
    overlay_show()
}

// ---- cursor plane -------------------------------------------------------------------------------

/// Largest cursor image (DRM_CAP_CURSOR_WIDTH/HEIGHT).
pub const CURSOR_SIZE: u32 = 256;

pub fn cursor_available() -> bool { CURSOR_KNOB.load(Ordering::Relaxed) && CURSOR_BUF.load(Ordering::Acquire) != 0 && is_live() }

/// Load a `size` x `size` ARGB8888 image from `src_phys` (`pitch` bytes per row) and show it at (x, y).
pub fn cursor_set(src_phys: u64, pitch: u32, size: u32, x: i32, y: i32) -> bool {
    let buf = CURSOR_BUF.load(Ordering::Acquire);
    if !cursor_available() || src_phys == 0 || !matches!(size, 64 | 128 | 256) || pitch < size * 4 { return false; }
    // The buffer written next is not on screen once the list that used it has latched.
    let _ = wait_idle(50_000_000);
    let next = 1 - CURSOR_ACTIVE.load(Ordering::Relaxed);
    let dst_phys = buf + (next * CURSOR_BYTES) as u64;
    let row = size as usize * 4;
    let (dst, src) = (mm::phys_to_virt(dst_phys as usize) as *mut u8, mm::phys_to_virt(src_phys as usize) as *const u8);
    unsafe { for r in 0..size as usize { core::ptr::copy_nonoverlapping(src.add(r * pitch as usize), dst.add(r * row), row); } }
    dc_clean(dst as usize, row * size as usize);
    CURSOR_ACTIVE.store(next, Ordering::Relaxed);
    {
        let mut g = STATE.lock();
        let Some(s) = g.as_mut() else { return false };
        s.slots.req[plane::CURSOR] = Some(plane::Req {
            fb: plane::Fb { phys: dst_phys, pitch: size * 4, w: size, h: size, argb: true, yuv: None },
            src: [Fx16::ZERO, Fx16::ZERO, Fx16::px(size), Fx16::px(size)], x, y, w: size, h: size, alpha: 0xffff, blend: 0, ..Default::default()
        });
        s.slots.obj[plane::CURSOR] = 0;
    }
    proc::CURSOR_SETS.fetch_add(1, Ordering::Relaxed);
    rebuild().is_ok()
}

/// Same image, new position: POS0 of the live list when only the position changed, else a new list.
pub fn cursor_move(x: i32, y: i32) {
    {
        let mut g = STATE.lock();
        let Some(s) = g.as_mut() else { return };
        let Some(mut req) = s.slots.req[plane::CURSOR] else { return };
        req.x = x;
        req.y = y;
        s.slots.req[plane::CURSOR] = Some(req);
        let now = plane::place(&req, s.port.ch.width, s.port.ch.lines).ok().flatten();
        let newest = if s.pending { s.pend_cursor } else { s.cur_cursor };
        if let (Some(n), Some((_, old))) = (now, newest) {
            if n.w == old.w && n.h == old.h && n.phys == old.phys {
                let word = plane::pos0(n.x, n.y);
                for c in [s.pend_cursor.as_mut().filter(|_| s.pending), s.cur_cursor.as_mut()].into_iter().flatten() {
                    wr(DLIST_OFF + (c.0 + 1) * 4, word);
                    c.1.x = n.x;
                    c.1.y = n.y;
                }
                proc::CURSOR_MOVES.fetch_add(1, Ordering::Relaxed);
                return;
            }
        } else if now.is_none() && newest.is_none() {
            return; // off screen before and after
        }
    }
    proc::CURSOR_REBUILDS.fetch_add(1, Ordering::Relaxed);
    let _ = rebuild();
}

pub fn cursor_hide() {
    {
        let mut g = STATE.lock();
        let Some(s) = g.as_mut() else { return };
        if s.slots.req[plane::CURSOR].is_none() { return; }
        hide_slot(s, plane::CURSOR);
    }
    let _ = rebuild();
}
