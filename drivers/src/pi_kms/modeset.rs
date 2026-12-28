//! Phase B (`pi.kms=2`): HDMI0 modesets on CRTC A (ch0 / PV0 / HDMI0). A modeset is the Linux
//! `vc4_crtc_atomic_disable` + `atomic_enable` sequence (see `hdmi.rs`) around a fresh HVS channel
//! init; the picture is whatever display list the channel points at (the BO on screen, or the
//! firmware's console list, which the smaller or larger channel simply clips). A failed modeset is
//! reverted to the previous mode and then to the boot mode; the boot mode is also restored by the
//! kexec stop hook so the next kernel finds the firmware's timing.

use super::*;
use super::timing::Mode;

pub struct Ms {
    port: hdmi::Port,
    ppc: u32,
    boot: Option<Mode>,
    cur: Mode,
    edid: edid::Edid,
    sink_hdmi: bool,
    /// The firmware's PV_CONTROL, the template of every modeset.
    pv_ctl: u32,
    notified: bool,
    count: u32,
}

static MS: Mutex<Option<Ms>> = Mutex::new(None);
/// Serialises every modeset-class operation (HDMI0 `set_mode`, HDMI1 bring-up / teardown): the HSM
/// and BVB firmware clocks are shared by both ports.
pub(super) static SERIAL: Mutex<()> = Mutex::new(());

/// What the HDMI1 path copies from the HDMI0 modeset state.
#[derive(Clone, Copy)]
pub(super) struct Snap { pub ppc: u32, pub pv_ctl: u32, pub cur: Mode }
pub(super) fn snapshot() -> Option<Snap> { MS.try_lock().and_then(|g| g.as_ref().map(|m| Snap { ppc: m.ppc, pv_ctl: m.pv_ctl, cur: m.cur })) }

fn opt<'a>(cmdline: &'a str, key: &str) -> Option<&'a str> {
    cmdline.split_ascii_whitespace().find_map(|t| t.strip_prefix(key)?.strip_prefix('='))
}

pub(super) fn fmt_mode(m: &Mode) -> String { let mut b = edid::alloc_free::Buf::new(); b.mode(m); String::from(b.s()) }

/// The mode the firmware booted, from the pixelvalve timing (in clocks of `ppc` pixels).
fn boot_mode_of(t: &pv::PvTiming, ppc: u32, pix_khz: u32) -> Option<Mode> {
    let px = t.in_pixels(ppc);
    let (ht, vt) = (px.htotal(), px.vtotal());
    let hit = timing::CEA.iter().chain(timing::DMT.iter())
        .find(|m| m.hdisplay == px.hactive && m.vdisplay == px.vactive && m.htotal == ht && m.vtotal == vt).copied();
    let mut m = hit.or_else(|| {
        if pix_khz == 0 { return None; }
        Some(Mode { clock_khz: pix_khz, hdisplay: px.hactive, hsync_start: px.hactive + px.hfp, hsync_end: px.hactive + px.hfp + px.hsync, htotal: ht,
            vdisplay: px.vactive, vsync_start: px.vactive + px.vfp, vsync_end: px.vactive + px.vfp + px.vsync, vtotal: vt, flags: timing::FLAG_PHSYNC | timing::FLAG_PVSYNC, vic: 0 })
    })?;
    // 59.94 Hz family: the boot probe's measured clock decides.
    if pix_khz != 0 {
        let n = timing::ntsc(&m);
        if (pix_khz as i64 - n.clock_khz as i64).abs() < (pix_khz as i64 - m.clock_khz as i64).abs() { m.clock_khz = n.clock_khz; }
    }
    Some(m)
}

/// Called from `init` once channel 0 is adopted. Maps HDMI0, reads the EDID over DDC, works out
/// the boot mode and mode list. Never fails the adopt: without modeset support `set_mode` errs.
pub fn init(cmdline: &str, hd: usize, boot_t: pv::PvTiming, ppc_hint: Option<u32>) {
    let ppc = ppc_hint.unwrap_or(2);
    let Some(port) = hdmi::map_port(0, hd) else { log("[pikms] modeset: ioremap of the hdmi0 blocks failed\n"); return };
    log(&format!("[pikms] modeset fw hdmi0: {}\n", port.summary()));
    log(&format!("[pikms] modeset fw pv0: control={:#x} vcontrol={:#x} horza={:#x} horzb={:#x} verta={:#x} vertb={:#x} mux={:#x} hact_act={:#x} pipe_init={:#x} stat={:#x} ppc={}\n",
        pv_rd(PV_CONTROL), pv_rd(PV_V_CONTROL), pv_rd(0x0c), pv_rd(0x10), pv_rd(0x14), pv_rd(0x18), pv_rd(0x34), pv_rd(0x30), pv_rd(0x94), pv_rd(0x2c), ppc));
    let pix = crate::hdmi_probe::PORT_PIX_KHZ[0].load(Ordering::Relaxed);
    let boot = boot_mode_of(&boot_t, ppc, pix);
    let raw = hdmi::read_edid(0);
    let boot_hdmi = port.sched() & 1 != 0;
    let (e, how) = match raw {
        Some(r) => {
            let blocks: Vec<&[u8]> = (0..r.blocks).map(|i| &r.data[i * 128..(i + 1) * 128]).collect();
            let e = edid::parse(&blocks, ppc);
            if e.n == 0 { (edid::fallback(ppc), "empty edid, fallback list") } else { (e, "ddc") }
        }
        None => (edid::fallback(ppc), "no ddc edid, fallback list"),
    };
    let mut e = e;
    // `pi.kms.mode=WxH[@Hz]`: that listed mode becomes the preferred one (index 0, DRM_MODE_TYPE_PREFERRED),
    // so a compositor with no saved output config picks it instead of the EDID's own preference.
    let mut forced = "";
    if let Some(v) = opt(cmdline, "pi.kms.mode") {
        match edid::parse_mode_knob(&v) {
            Some((w, h, hz)) => match edid::force_preferred(&mut e, w, h, hz) {
                Some(m) => { forced = "forced"; log(&format!("[pikms] preferred mode forced to {} by pi.kms.mode\n", fmt_mode(&m))); }
                None => log(&format!("[pikms] pi.kms.mode={}: not in the EDID mode list, preferred mode unchanged\n", v)),
            },
            None => log(&format!("[pikms] pi.kms.mode={}: not WxH[@Hz], ignored\n", v)),
        }
    }
    let sink_hdmi = if e.valid { e.hdmi } else { boot_hdmi };
    let names: Vec<String> = e.modes().iter().map(fmt_mode).collect();
    log(&format!("[pikms] edid ({}): valid={} ext={} sink={} modes={}: {}\n", how, e.valid as u8, e.extensions,
        if sink_hdmi { "hdmi" } else { "dvi" }, e.n, names.join(" ")));
    match &boot { Some(b) => log(&format!("[pikms] boot mode {} clock={} kHz vic={}\n", fmt_mode(b), b.clock_khz, b.vic)),
        None => log("[pikms] boot mode not recognised: no way back to it, modesets limited to the EDID list\n") }
    let cur = boot.unwrap_or_else(|| e.modes.first().copied().unwrap_or_default());
    let mut names_s = names.join(" ");
    if !forced.is_empty() { names_s.push_str(" forced=1"); }
    *proc::MODES.lock() = names_s;
    *MS.lock() = Some(Ms { port, ppc, boot, cur, edid: e, sink_hdmi, pv_ctl: pv_rd(PV_CONTROL), notified: false, count: 0 });
    if let Some(list) = opt(cmdline, "pi.kms.modetest") {
        let seq: Vec<(u32, u32)> = list.split(',').filter_map(|t| { let (w, h) = t.split_once('x')?; Some((w.parse().ok()?, h.parse().ok()?)) }).collect();
        let delay: u64 = opt(cmdline, "pi.kms.modetest.delay").and_then(|v| v.parse().ok()).unwrap_or(40);
        let hold: u64 = opt(cmdline, "pi.kms.modetest.hold").and_then(|v| v.parse().ok()).unwrap_or(8);
        let keep = cmdline.split_ascii_whitespace().any(|t| t == "pi.kms.modetest.keep=1");
        if sched::kthread::spawn("pikms-modetest", move || modetest(&seq, delay, hold, keep)).is_none() { log("[pikms] modetest thread did not start\n"); }
    }
}

pub fn modes() -> Vec<Mode> { MS.lock().as_ref().map_or(Vec::new(), |m| m.edid.modes().to_vec()) }
/// Modeset support is up (`pi.kms=2`, adopt done): `set_mode` can run and `modes()` is the sink's list.
pub fn ready() -> bool { proc::LEVEL.load(Ordering::Relaxed) >= 2 && !DEAD.load(Ordering::Relaxed) && MS.lock().as_ref().map_or(false, |m| m.edid.n > 0) }
pub fn current() -> Option<Mode> { MS.try_lock().and_then(|g| g.as_ref().map(|m| m.cur)) }
pub fn boot_mode() -> Option<Mode> { MS.lock().as_ref().and_then(|m| m.boot) }

/// Find the EDID-list mode of `w`x`h` closest to 60 Hz.
pub fn find(w: u32, h: u32) -> Option<Mode> {
    MS.lock().as_ref()?.edid.modes().iter().filter(|m| m.hdisplay == w && m.vdisplay == h)
        .min_by_key(|m| (m.refresh_mhz() as i64 - 60_000).abs()).copied()
}

/// `keep`: leave the last mode set (the kexec stop hook must then restore the boot mode).
fn modetest(seq: &[(u32, u32)], delay_s: u64, hold_s: u64, keep: bool) {
    sched::kthread::sleep_ns(delay_s * 1_000_000_000);
    let boot = boot_mode();
    let mut steps: Vec<Option<Mode>> = seq.iter().map(|&(w, h)| find(w, h)).collect();
    if !keep { steps.push(boot); }
    for (i, m) in steps.into_iter().enumerate() {
        let Some(m) = m else { log(&format!("[pikms] modetest step {}: no such mode in the EDID list\n", i)); continue };
        let f0 = frames_of_flips();
        let t0 = sched::monotonic_ns();
        let r = set_mode(&m);
        log(&format!("[pikms] modetest step {} -> {} clock={}: {:?} in {} ms\n", i, fmt_mode(&m), m.clock_khz, r, sched::monotonic_ns().wrapping_sub(t0) / 1_000_000));
        sched::kthread::sleep_ns(hold_s * 1_000_000_000);
        let before = proc::LATCHED.load(Ordering::Relaxed);
        let reflip = reflip();
        sched::kthread::sleep_ns(150_000_000);
        log(&format!("[pikms] modetest step {} re-flip of the BO on screen: {:?}, latched {}->{}\n", i, reflip, before, proc::LATCHED.load(Ordering::Relaxed)));
        log(&format!("[pikms] modetest step {} regs: {}\n", i, regs_line()));
        let (fl, lat) = (proc::FLIPS.load(Ordering::Relaxed), proc::LATCHED.load(Ordering::Relaxed));
        log(&format!("[pikms] modetest step {} held {} s: flips {}->{} latched={} irqs={} {}\n", i, hold_s, f0, fl, lat, proc::IRQS.load(Ordering::Relaxed), audio_line()));
    }
    log("[pikms] modetest done\n");
}

/// Flip the BO that is on screen again (what a compositor does on its next frame).
fn reflip() -> Result<(), DriverError> {
    let (obj, phys, pitch, w, h) = {
        let g = STATE.lock();
        let s = g.as_ref().ok_or(DriverError::NotFound)?;
        (s.cur_obj, s.cur_phys, s.cur_pitch, s.cur_w, s.cur_h)
    };
    if obj == 0 { return Err(DriverError::NotFound); }
    queue(obj, phys, w, h, pitch, 0)
}

fn regs_line() -> String {
    let g = MS.try_lock();
    let Some(ms) = g.as_ref().and_then(|g| g.as_ref()) else { return String::new() };
    format!("hdmi0 {} | pv0 control={:#x} vcontrol={:#x} horza={:#x} horzb={:#x} verta={:#x} vertb={:#x} stat={:#x} hvs status={:#x} dl={:#x}",
        ms.port.summary(), pv_rd(PV_CONTROL), pv_rd(PV_V_CONTROL), pv_rd(0x0c), pv_rd(0x10), pv_rd(0x14), pv_rd(0x18), pv_rd(0x2c),
        rd(ch(0, CH_STATUS)), rd(ch(0, CH_DL)))
}

fn frames_of_flips() -> u64 { proc::FLIPS.load(Ordering::Relaxed) }

/// One line about the audio registers (data flowing = MAI busy, not in error; N / CTS rewritten).
fn audio_line() -> String {
    let g = MS.try_lock();
    let Some(ms) = g.as_ref().and_then(|g| g.as_ref()) else { return String::new() };
    let hd = HD_VA.load(Ordering::Relaxed);
    let rdhd = |o: usize| unsafe { ((hd + o) as *const u32).mmio_read() };
    let mai = rdhd(0x10);
    let _ = ms;
    format!("audio: mai_ctl={:#x}(enabled={} busy={} empty={} full={} err={})", mai, mai >> 3 & 1, mai >> 14 & 1, mai >> 10 & 1, mai >> 11 & 1, mai >> 1 & 3)
}

// ---- hardware sequence ----

fn hw_modeset(ms: &Ms, m: &Mode, head: usize) -> Result<(), &'static str> {
    let p = &ms.port;
    let pv = PV_VA[0].load(Ordering::Relaxed);
    let c0 = ch(0, CH_CTRL0);
    hdmi::disable_pre_hvs(p, pv);
    wr(c0, rd(c0) | 1 << 30); // RESET
    wr(c0, rd(c0) & !CTRL0_ENB);
    let t0 = sched::monotonic_ns();
    while (rd(ch(0, CH_STATUS)) >> STATUS_MODE_SHIFT) & 3 != 0 && sched::monotonic_ns().wrapping_sub(t0) < 10_000_000 { core::hint::spin_loop(); }
    hdmi::powerdown(p);
    wr(ch(0, CH_LPTRS), head as u32);
    unsafe { core::arch::asm!("dsb sy", options(nostack, preserves_flags)); }
    // vc6_hvs_init_channel
    wr(c0, 1 << 30);
    wr(ch(0, CH_CTRL1), rd(ch(0, CH_CTRL1)) & !1);
    wr(c0, CTRL0_ENB | (((m.hdisplay - 1) & 0x1fff) << 16) | ((m.vdisplay - 1) & 0x1fff));
    hdmi::enable(p, pv, m, ms.ppc, ms.sink_hdmi, m.tmds_hz(), super::hotplug::port1_tmds(), ms.pv_ctl)?;
    // verify: the channel runs this list, frames advance, the scheduler is active
    let f0 = p.frames();
    let t0 = sched::monotonic_ns();
    loop {
        let run = (rd(ch(0, CH_STATUS)) >> STATUS_MODE_SHIFT) & 3 == MODE_RUN;
        let latched = (rd(ch(0, CH_DL)) & DL_LACT_MASK) as usize == head;
        let moving = p.frames().wrapping_sub(f0) >= 3;
        if run && latched && moving && (!ms.sink_hdmi || p.active()) { return Ok(()); }
        if sched::monotonic_ns().wrapping_sub(t0) > 400_000_000 {
            log(&format!("[pikms] modeset verify failed: run={} latched={} moving={} active={} status={:#x} dl={:#x} pv_stat={:#x}; {}\n",
                run as u8, latched as u8, moving as u8, p.active() as u8, rd(ch(0, CH_STATUS)), rd(ch(0, CH_DL)), pv_rd(0x2c), p.summary()));
            return Err("the new mode did not come up");
        }
        core::hint::spin_loop();
    }
}

/// Head of the list to show after a modeset: the BO list built for the new channel size, or the
/// firmware's list while no BO is on screen.
fn show_list(s: &mut State) -> Result<(usize, bool), &'static str> {
    if s.cur_obj == 0 { return Ok((FW_LPTRS.load(Ordering::Relaxed) as usize & LPTRS_HEAD_MASK as usize, false)); }
    let head = s.alloc.alloc(LIST_WORDS, |at, len| (0..len).all(|i| { let x = dl_word(at + i); x == DLIST_FREE || x == 0 }))
        .ok_or("no free dlist RAM for the modeset list")?;
    let list = dlist::build_primary_sized(&s.port.fw_words, s.cur_phys, s.cur_pitch, s.cur_w, s.cur_h);
    for (i, w) in list.iter().enumerate() { wr(DLIST_OFF + (head + i) * 4, *w); }
    unsafe { core::arch::asm!("dsb sy", options(nostack, preserves_flags)); }
    Ok((head, true))
}

/// `pi.kms.big=1` was given.
pub fn big_allowed() -> bool { proc::KNOB_BIG.load(Ordering::Relaxed) }

/// True (and logs once) when `m` is beyond what the wgpu clients can configure (`bpolicy::CLIENT_MAX_DIM`)
/// and larger than the boot mode: refused as an unlisted timing (pibigmode).
pub fn refuse_bigger_than_boot(m: &Mode) -> bool {
    static LOGGED: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);
    let Some(boot) = boot_mode() else { return false };
    if !bpolicy::refused_big(m, &boot, proc::KNOB_BIG.load(Ordering::Relaxed)) { return false; }
    if !LOGGED.swap(true, Ordering::Relaxed) {
        log(&format!("[pikms] mode {}x{} refused: above {} and larger than boot mode {}x{} (wgpu clients cap, pi.kms.big=1 overrides)\n", m.hdisplay, m.vdisplay, bpolicy::CLIENT_MAX_DIM, boot.hdisplay, boot.vdisplay));
    }
    true
}

/// Switch HDMI0 to `m`. Waits out a flip in flight, pauses the HDMI audio, reverts to the previous
/// mode and then the boot mode if the new one does not come up.
pub fn set_mode(m: &Mode) -> Result<(), String> {
    if proc::LEVEL.load(Ordering::Relaxed) < 2 { return Err(String::from("pi.kms=2 is not set")); }
    if DEAD.load(Ordering::Relaxed) { return Err(String::from("pi_kms is dead")); }
    if refuse_bigger_than_boot(m) { return Err(String::from("mode larger than boot mode")); }
    let _serial = SERIAL.lock();
    let mut msg = MS.lock();
    let ms = msg.as_mut().ok_or_else(|| String::from("no modeset support (init failed)"))?;
    if let Some(why) = timing::unsupported(m, ms.ppc) { return Err(format!("mode refused: {}", why)); }
    if *m == ms.cur { return Ok(()); }
    let _turn = QueueTurn::take();
    if !wait_idle(300_000_000) { return Err(String::from("a flip is still in flight")); }
    let mut g = STATE.lock();
    let s = g.as_mut().ok_or_else(|| String::from("no adopted state"))?;
    service(s, sched::monotonic_ns(), false);
    let (head, is_bo) = show_list(s).map_err(String::from)?;
    crate::hdmi_plat::audio_pause();
    if !ms.notified {
        ms.notified = true;
        if proc::KNOB_NOTIFY.load(Ordering::Relaxed) {
            let ok = hdmi::fw_notify_display_done();
            log(&format!("[pikms] NOTIFY_DISPLAY_DONE sent: firmware answered {}\n", if ok { "ok" } else { "no (ignored)" }));
        }
    }
    let t0 = sched::monotonic_ns();
    let mut result = hw_modeset(ms, m, head);
    let mut shown = *m;
    if let Err(why) = result {
        log(&format!("[pikms] modeset to {} failed ({}); reverting to {}\n", fmt_mode(m), why, fmt_mode(&ms.cur)));
        let prev = ms.cur;
        result = hw_modeset(ms, &prev, head).or_else(|_| match ms.boot { Some(b) if b != prev => { shown = b; hw_modeset(ms, &b, head) } _ => Err("revert failed") });
        if result.is_ok() { shown = if shown == *m { prev } else { shown }; }
        else { give_up("modeset failed and the previous modes did not come back"); }
        ms.cur = shown;
        finish_state(s, head, is_bo, &shown);
        crate::hdmi_plat::audio_resume(shown.clock_khz);
        return Err(format!("{}", why));
    }
    ms.cur = shown;
    ms.count += 1;
    log_pixel_clock(ms);
    finish_state(s, head, is_bo, &shown);
    drop(g);
    // HSM only went up so far: bring it back down to what this mode needs, unless HDMI1 runs on it too.
    if !super::hotplug::drm_is_up() { hdmi::lower_hsm(&clk::plan(shown.clock_khz as u64 * 1000)); }
    crate::hdmi_plat::audio_resume(shown.clock_khz);
    update_inten();
    proc::MODESETS.fetch_add(1, Ordering::Relaxed);
    *proc::MODE.lock() = format!("{} ({}x{} total)", fmt_mode(&shown), shown.htotal, shown.vtotal);
    log(&format!("[pikms] modeset #{} to {} ok in {} ms (list {} bo={})\n", ms.count, fmt_mode(&shown), sched::monotonic_ns().wrapping_sub(t0) / 1_000_000, head, is_bo as u8));
    Ok(())
}

/// Log the pixel clock the PHY PLL really runs at (from the `HDMI_RM_OFFSET` readback) against the
/// mode's clock: `exact` when within 1 ppm.
fn log_pixel_clock(ms: &Ms) {
    let want = ms.cur.tmds_hz();
    let reg = ms.port.rm_offset_reg();
    let (got, ppb) = hdmi_phy::rm_reg_tmds(reg, want);
    log(&format!("[pikms] pixel clock {}: want {} kHz, PHY PLL {} Hz (rm={:#x}, {:+} ppb) {}\n", fmt_mode(&ms.cur), ms.cur.clock_khz, got, reg, ppb,
        if ppb.abs() <= 1000 { "exact" } else { "OFF" }));
}

/// Book-keeping after a modeset: the BO list (if any) is the live one, the old one goes stale, the
/// hardware frame counter restarted, the channel size changed.
fn finish_state(s: &mut State, head: usize, is_bo: bool, m: &Mode) {
    if is_bo {
        if s.cur != 0 && s.cur != head { s.stale.push((s.cur, s.frames, s.cur_len)); }
        s.cur = head;
        s.cur_len = LIST_WORDS;
        s.cur_cursor = None;
        ACTIVE.store(true, Ordering::Release);
    }
    s.last_hd = hd_count();
    s.port.ch.width = m.hdisplay;
    s.port.ch.lines = m.vdisplay;
}

/// kexec stop hook: the firmware's boot mode back before the next kernel looks at the display.
pub fn restore_boot() {
    let Some(mut g) = MS.try_lock() else { return };
    let Some(ms) = g.as_mut() else { return };
    let Some(b) = ms.boot else { return };
    if ms.cur == b { return; }
    let head = FW_LPTRS.load(Ordering::Relaxed) as usize & LPTRS_HEAD_MASK as usize;
    match hw_modeset(ms, &b, head) {
        Ok(()) => {
            ms.cur = b;
            log("[pikms] boot mode restored for kexec\n");
            // HSM went up for a bigger mode: give it back before the next kernel inherits it.
            if !super::hotplug::drm_is_up() { hdmi::lower_hsm(&clk::plan(b.clock_khz as u64 * 1000)); }
        }
        Err(e) => log(&format!("[pikms] boot mode could not be restored for kexec: {}\n", e)),
    }
}
