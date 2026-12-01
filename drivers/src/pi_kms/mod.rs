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
//! `timing`, `hdmi_phy`, `edid`, `clk`, `ddc`.
//!
//! TODO(multicrtc): once the multi-CRTC DRM hooks merge, register CRTC B (ch1 / PV1 / HDMI1) here
//! through `KmsPipe2` (`vblank_enable`, `frame`, `queue_fenced`), give `drm_vblank::vblank_handle`
//! the real CRTC index in `isr`, and add the second port to `State`; the pure `hvs::assess` and
//! `dlist::DlistAlloc` already handle any channel.

pub mod clk;
pub mod console;
pub mod ddc;
pub mod dlist;
pub mod edid;
pub mod hdmi;
pub mod hdmi_phy;
pub mod hvs;
mod modeset;
pub mod proc;
pub mod pv;
pub mod regs;
pub mod timing;

pub use modeset::{boot_mode, current as current_mode, find as find_mode, modes, set_mode};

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

struct State {
    port: hvs::Port,
    phase: Phase,
    alloc: dlist::DlistAlloc<16>,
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
    /// (event, frame count when queued): no-pixel commits waiting for a vblank.
    extra: Vec<(u32, u32)>,
    issued_ns: u64,
    /// Lists that left the screen: (head, frame count then); freed two vblanks later.
    stale: Vec<(usize, u32)>,
    /// BOs that left the screen: (obj, frame count then).
    retire: Vec<(u32, u32)>,
    frames: u32,
    last_hd: u32,
    flips: u64,
}

static STATE: Mutex<Option<State>> = Mutex::new(None);
type Guard = spin::MutexGuard<'static, Option<State>>;
static QUEUING: AtomicBool = AtomicBool::new(false);
struct QueueTurn;
impl QueueTurn {
    fn take() -> QueueTurn {
        while QUEUING.compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed).is_err() {
            sched::kthread::sleep_ns(500_000);
        }
        QueueTurn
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
    for at in 2048..hi.saturating_sub(LIST_WORDS) {
        if live.iter().any(|&l| l <= at + LIST_WORDS && at <= l + LIST_WORDS) { continue; }
        let w: [u32; LIST_WORDS] = core::array::from_fn(|i| dl_word(at + i));
        if dlist::is_our_list(&w) {
            for i in 0..LIST_WORDS { wr(DLIST_OFF + (at + i) * 4, DLIST_FREE); }
            reclaimed += 1;
        }
    }
    if reclaimed != 0 { log(&format!("[pikms] reclaimed {} stale display lists left by an earlier kernel\n", reclaimed)); }
    let mut alloc = dlist::DlistAlloc::<16>::new(2048, hi);
    // Confirm room exists before committing.
    let probe = alloc.alloc(LIST_WORDS, |at, len| dlist::region_free(&core::array::from_fn::<u32, LIST_WORDS, _>(|i| if i < len { dl_word(at + i) } else { 0 })));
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
    *STATE.lock() = Some(State {
        port, phase: Phase::Adopted, alloc, cur: 0, pend: 0, pending: false, cur_obj: 0, pend_obj: 0, ev: 0,
        cur_phys: 0, cur_pitch: 0, cur_w: 0, cur_h: 0, pend_phys: 0, pend_pitch: 0, pend_w: 0, pend_h: 0,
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
        proc::KNOB_NOTIFY.store(!cmdline.split_ascii_whitespace().any(|t| t == "pi.kms.notify=0"), Ordering::Relaxed);
        modeset::init(cmdline, hd, timing, pv::infer_ppc(c0.width, timing.hactive));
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
                if s.cur != 0 { s.stale.push((s.cur, s.frames)); }
                if s.cur_obj != 0 { s.retire.push((s.cur_obj, s.frames)); }
                s.cur = s.pend;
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
    for (h, at) in core::mem::take(&mut s.stale) {
        if frames.wrapping_sub(at) >= 2 && h != on_screen && h != (lact as usize) {
            // Back to the firmware's free pattern, so the space passes `region_free` when reused.
            for i in 0..LIST_WORDS { wr(DLIST_OFF + (h + i) * 4, DLIST_FREE); }
            s.alloc.free(h);
        } else { keep.push((h, at)); }
    }
    s.stale = keep;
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
    crate::drm_vblank::vblank_handle(0, seq, now); // TODO(multicrtc): per-CRTC index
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
    else if !s.stale.is_empty() || !s.retire.is_empty() { arm(now + 20_000_000); }
    drop(g);
    update_inten();
}

/// kexec stop hook: the firmware list back on screen, then (once it has surely latched) our
/// lists refilled with the firmware's free-space pattern; the pixelvalve interrupt mask restored.
fn quiesce() -> bool {
    modeset::restore_boot();
    let was = ACTIVE.load(Ordering::Acquire);
    restore();
    if PV_VA[0].load(Ordering::Relaxed) != 0 { pv_wr(PV_INTEN, FW_INTEN.load(Ordering::Relaxed)); }
    if !was { return true; }
    let lists: Vec<usize> = match STATE.try_lock() {
        Some(g) => g.as_ref().map_or(Vec::new(), |s| { let mut v: Vec<usize> = s.stale.iter().map(|x| x.0).collect(); v.push(s.cur); v.push(s.pend); v }),
        None => return true,
    };
    let fw_lact = FW_LPTRS.load(Ordering::Relaxed) & 0xfff;
    let t0 = sched::monotonic_ns();
    while (rd(ch(0, CH_DL)) & 0xfff) != fw_lact && sched::monotonic_ns().wrapping_sub(t0) < 50_000_000 { core::hint::spin_loop(); }
    let t1 = sched::monotonic_ns();
    while sched::monotonic_ns().wrapping_sub(t1) < 20_000_000 { core::hint::spin_loop(); }
    if (rd(ch(0, CH_DL)) & 0xfff) == fw_lact {
        for off in lists.into_iter().filter(|&o| o != 0) { for i in 0..LIST_WORDS { wr(DLIST_OFF + (off + i) * 4, DLIST_FREE); } }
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
    if !dri::v3d_scanout_ref_obj(obj) { return Err(DriverError::NotFound); }
    let Some(head) = s.alloc.alloc(LIST_WORDS, |at, len| (0..len).all(|i| { let x = dl_word(at + i); x == DLIST_FREE || x == 0 })) else {
        dri::v3d_scanout_unref(obj);
        proc::set_err("no free dlist RAM");
        return Err(DriverError::Io);
    };
    let list = dlist::build_primary_sized(&s.port.fw_words, phys, pitch, w, h);
    for (i, wd) in list.iter().enumerate() { wr(DLIST_OFF + (head + i) * 4, *wd); }
    unsafe { core::arch::asm!("dsb sy", options(nostack, preserves_flags)); }
    let now = sched::monotonic_ns();
    s.pend = head;
    s.pend_obj = obj;
    (s.pend_phys, s.pend_pitch, s.pend_w, s.pend_h) = (phys, pitch, w, h);
    s.pending = true;
    s.ev = ev;
    s.issued_ns = now;
    s.flips += 1;
    s.phase = console::next(s.phase, Event::Flip);
    PENDING.store(true, Ordering::Release);
    ACTIVE.store(true, Ordering::Release);
    wr(ch(0, CH_LPTRS), head as u32);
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
