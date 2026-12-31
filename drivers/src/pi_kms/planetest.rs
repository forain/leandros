//! `pi.kms.planetest=<delay s>`: boot-time overlay + cursor plane exercise on the live channel (the
//! compositor keeps flipping underneath). Logs `[pikms] planetest ...` lines and one PASS/FAIL verdict.
//! First it shows the picture of `pattern.rs` for a person to judge, on HDMI0 and, when the
//! compositor has lit it, on HDMI1: `[pikms] planetest look:` lines say what should be on screen.

use crate::fx16::Fx16;
use super::*;

/// How long each picture stays up for the person looking.
const LOOK_NS: u64 = 5_000_000_000;

/// The two buffers of the picture: ARGB8888 and NV12.
fn pictures() -> Option<(u64, u64)> {
    use super::pattern::{self as pat, H, W};
    let argb = contiguous(7, (W * H * 4) as usize)?;
    fill_argb(argb, W, H, pat::argb);
    let nv = contiguous(6, pat::NV12_BYTES)?;
    let p = mm::phys_to_virt(nv as usize) as *mut u8;
    for i in 0..pat::NV12_BYTES { unsafe { p.add(i).write(pat::nv12(i)); } }
    dc_clean(p as usize, pat::NV12_BYTES);
    Some((argb, nv))
}

/// Show the picture on one output through `set` (overlay index, request or `None` to hide it):
/// overlay 0 is ARGB, overlay 1 is NV12 (with `pi.kms.yuv=1`). `sw` x `sh` is the mode.
fn look(name: &str, (sw, sh): (u32, u32), (argb, nv): (u64, u64), fail: &mut Vec<String>,
        set: &dyn Fn(usize, Option<(u32, plane::Req)>) -> Result<(), DriverError>) {
    use super::pattern::{H, W};
    let yuv_on = yuv_planes();
    let fbs = [
        plane::Fb { phys: argb, pitch: W * 4, w: W, h: H, argb: true, yuv: None },
        plane::Fb { phys: nv, pitch: W, w: W, h: H, argb: false, yuv: Some(yuv::Fb { fmt: yuv::Format::Nv12, layout: yuv::Layout::Linear,
            phys: [nv, nv + (W * H) as u64], pitch: [W, W], w: W, h: H }) },
    ];
    // (what should be seen, width, height, mirrored)
    let mut steps: Vec<(&str, u32, u32, [bool; 2])> = Vec::new();
    steps.push(("bars with an F top left", W, H, [false, false]));
    if scaled_planes() {
        steps.push(("mirrored left to right: F top right, facing left", W, H, [true, false]));
        steps.push(("mirrored top to bottom: F bottom left, upside down", W, H, [false, true]));
        steps.push(("turned by 180 degrees: F bottom right", W, H, [true, true]));
        let (bw, bh) = ((W * 2).min(sw / 2 - 16), (H * 2).min(sh - 96));
        steps.push(("enlarged, sharp bar edges, no stripes or shifted colours", bw, bh, [false, false]));
        steps.push(("reduced to a quarter", W / 4, H / 4, [false, false]));
    } else {
        log(&format!("[pikms] planetest look: {}: no scaled or mirrored pictures without pi.kms.scale=1\n", name));
    }
    if !yuv_on { log(&format!("[pikms] planetest look: {}: no NV12 picture without pi.kms.yuv=1\n", name)); }
    for (what, w, h, flip) in steps {
        let mut ok = true;
        for (i, fb) in fbs.iter().enumerate() {
            if i == 1 && !yuv_on { continue; }
            let x = 16 + i as u32 * (w + 16);
            let req = plane::Req {
                fb: *fb, src: [Fx16::ZERO, Fx16::ZERO, Fx16::px(W), Fx16::px(H)], x: x as i32, y: 64, w, h, alpha: 0xffff, blend: 0,
                flip, ..Default::default()
            };
            let r = set(i, Some((0, req)));
            if r.is_err() { fail.push(format!("{} {} overlay {} {:?}", name, what, i, r)); ok = false; }
        }
        log(&format!("[pikms] planetest look: {}: {}{}{}\n", name, what,
            if yuv_on { " (left ARGB, right NV12: the same colours)" } else { "" }, if ok { "" } else { " REFUSED" }));
        sched::kthread::sleep_ns(LOOK_NS);
    }
    let _ = set(0, None);
    let _ = set(1, None);
}

fn contiguous(order: usize, bytes: usize) -> Option<u64> {
    let phys = mm::buddy::alloc(order)? as u64;
    unsafe { core::ptr::write_bytes(mm::phys_to_virt(phys as usize) as *mut u8, 0, bytes); }
    Some(phys)
}

fn fill_argb(phys: u64, w: u32, h: u32, f: impl Fn(u32, u32) -> u32) {
    let p = mm::phys_to_virt(phys as usize) as *mut u32;
    for y in 0..h { for x in 0..w { unsafe { p.add((y * w + x) as usize).write(f(x, y)); } } }
    dc_clean(p as usize, (w * h * 4) as usize);
}

fn stat() -> String {
    format!("ch0.status={:#010x} dl={:#x} pv_stat={:#x} flips={} latched={} late={} irqs={} lists={} moves={} rebuilds={} upm={} dlist={}/{}",
        rd(ch(0, CH_STATUS)), rd(ch(0, CH_DL)), pv_rd(PV_STAT), proc::FLIPS.load(Ordering::Relaxed), proc::LATCHED.load(Ordering::Relaxed),
        proc::LATE.load(Ordering::Relaxed), proc::IRQS.load(Ordering::Relaxed), proc::PLANE_LISTS.load(Ordering::Relaxed),
        proc::CURSOR_MOVES.load(Ordering::Relaxed), proc::CURSOR_REBUILDS.load(Ordering::Relaxed), proc::UPM_USED.load(Ordering::Relaxed),
        proc::DLIST_USED.load(Ordering::Relaxed), proc::DLIST_TOTAL.load(Ordering::Relaxed))
}

pub fn run(delay_s: u64) {
    sched::kthread::sleep_ns(delay_s * 1_000_000_000);
    let mut fail: Vec<String> = Vec::new();
    let (w, h) = { let g = STATE.lock(); match g.as_ref() { Some(s) => (s.port.ch.width, s.port.ch.lines), None => return } };
    log(&format!("[pikms] planetest start {}x{}: {}\n", w, h, stat()));
    // A primary must be up: flip an own gradient when the compositor has not.
    let have = STATE.lock().as_ref().map_or(false, |s| s.last_prim.is_some());
    if !have {
        let bytes = (w * h * 4) as usize;
        let Some(ph) = contiguous(12, bytes.max(1)) else { log("[pikms] planetest FAIL no memory\n"); return };
        fill_argb(ph, w, h, |x, y| 0xff00_0000 | ((x * 255 / w) << 16) | ((y * 255 / h) << 8) | 0x40);
        log(&format!("[pikms] planetest own primary flip: {:?}\n", queue(0, ph, w, h, w * 4, 0)));
        sched::kthread::sleep_ns(200_000_000);
    }
    match pictures() {
        Some(bufs) => {
            look("hdmi0", (w, h), bufs, &mut fail, &|i, r| {
                if let Some((_, q)) = &r { overlay_check(i, q)?; }
                overlay_set(i, r)
            });
            match crtcb::mode() {
                Some((bw, bh, _)) => look("hdmi1", (bw, bh), bufs, &mut fail,
                    &|i, r| {
                        if let Some((_, q)) = &r { crtcb::overlay_check(i, q)?; }
                        crtcb::overlay_stage(i, r, None).and_then(|_| crtcb::overlay_show())
                    }),
                None => log("[pikms] planetest look: hdmi1: not lit, no pictures there\n"),
            }
        }
        None => fail.push(String::from("no memory for the pictures")),
    }
    let (ow, oh) = (400u32, 300u32);
    let Some(ovp) = contiguous(8, (ow * oh * 4) as usize) else { log("[pikms] planetest FAIL no memory\n"); return };
    fill_argb(ovp, ow, oh, |x, y| if x < 8 || y < 8 || x >= ow - 8 || y >= oh - 8 { 0xffff_ffff } else { 0x80ff_0000 });
    let Some(cup) = contiguous(4, 64 * 64 * 4) else { log("[pikms] planetest FAIL no memory\n"); return };
    fill_argb(cup, 64, 64, |x, y| if x + y < 64 && x < 40 { if x < 3 || y < 3 || x + y > 61 { 0xff00_0000 } else { 0xffff_ffff } } else { 0 });
    let req = plane::Req {
        fb: plane::Fb { phys: ovp, pitch: ow * 4, w: ow, h: oh, argb: true, yuv: None },
        src: [Fx16::ZERO, Fx16::ZERO, Fx16::px(ow), Fx16::px(oh)], x: 100, y: 100, w: ow, h: oh, alpha: 0xffff, blend: 0, ..Default::default()
    };
    let chk = overlay_check(0, &req);
    let set = overlay_set(0, Some((0, req)));
    log(&format!("[pikms] planetest overlay0 check={:?} set={:?}\n", chk, set));
    if chk.is_err() || set.is_err() { fail.push(format!("overlay check/set {:?}/{:?}", chk, set)); }
    // zpos: a second overlay overlapping the first, then swap the stacking, then back.
    {
        let mut r1 = req; r1.x = 200; r1.y = 160; r1.alpha = 0x8000;
        let s1 = overlay_set(1, Some((0, r1)));
        sched::kthread::sleep_ns(200_000_000);
        let o_def = proc::LIST_ORDER.load(Ordering::Relaxed);
        let z_a = overlay_zpos(0, 2).and_then(|_| overlay_zpos(1, 1)).and_then(|_| overlay_set(1, Some((0, r1))));
        sched::kthread::sleep_ns(200_000_000);
        let o_swap = proc::LIST_ORDER.load(Ordering::Relaxed);
        let z_b = overlay_zpos(0, 1).and_then(|_| overlay_zpos(1, 2)).and_then(|_| overlay_set(1, Some((0, r1))));
        sched::kthread::sleep_ns(200_000_000);
        let o_back = proc::LIST_ORDER.load(Ordering::Relaxed);
        log(&format!("[pikms] planetest zpos set1={:?} swap={:?} back={:?} order default={:03} swapped={:03} back={:03} reorders={}\n",
            s1, z_a, z_b, o_def, o_swap, o_back, proc::ZPOS_REORDERS.load(Ordering::Relaxed)));
        if s1.is_err() || z_a.is_err() || z_b.is_err() { fail.push(String::from("zpos sets failed")); }
        if o_def != 12 || o_swap != 102 || o_back != 12 { fail.push(format!("zpos order default/swapped/back {:03}/{:03}/{:03}", o_def, o_swap, o_back)); }
        let _ = overlay_set(1, None);
    }
    // A scaled one is refused, or shown at twice its size, upside down, then small.
    let mut sc = req; sc.w = 800;
    if !scaled_planes() {
        if overlay_check(0, &sc).is_ok() { fail.push(String::from("scaled overlay accepted")); }
    } else {
        sc.h = 600;
        let big = overlay_set(0, Some((0, sc)));
        sched::kthread::sleep_ns(2_000_000_000);
        let turned = overlay_set(0, Some((0, plane::Req { flip: [false, true], ..sc })));
        sched::kthread::sleep_ns(2_000_000_000);
        let small = overlay_set(0, Some((0, plane::Req { w: 100, h: 75, ..req })));
        sched::kthread::sleep_ns(2_000_000_000);
        let back = overlay_set(0, Some((0, req)));
        log(&format!("[pikms] planetest scaled: twice={:?} turned={:?} quarter={:?} back={:?}\n", big, turned, small, back));
        if big.is_err() || turned.is_err() || small.is_err() || back.is_err() { fail.push(String::from("scaled overlay refused")); }
    }
    sched::kthread::sleep_ns(300_000_000);
    let shown = cursor_set(cup, 256, 64, 10, 10);
    log(&format!("[pikms] planetest cursor_set={}\n", shown));
    if !shown { fail.push(String::from("cursor_set refused")); }
    sched::kthread::sleep_ns(100_000_000);
    let before = (proc::PLANE_LISTS.load(Ordering::Relaxed), proc::CURSOR_MOVES.load(Ordering::Relaxed), proc::CURSOR_REBUILDS.load(Ordering::Relaxed),
        proc::LATCHED.load(Ordering::Relaxed), proc::LATE.load(Ordering::Relaxed));
    log(&format!("[pikms] planetest before moves: {}\n", stat()));
    // 300 interior moves (POS0 only), then walk off the right edge and back (list rebuilds on clip changes).
    for i in 0..300i32 { cursor_move(20 + i * 5, 20 + i * 2); sched::kthread::sleep_ns(8_000_000); }
    let mid = (proc::PLANE_LISTS.load(Ordering::Relaxed), proc::CURSOR_MOVES.load(Ordering::Relaxed));
    log(&format!("[pikms] planetest after interior moves: {}\n", stat()));
    for i in 0..40i32 { cursor_move(w as i32 - 32 + i * 2 - 40, 400); sched::kthread::sleep_ns(16_000_000); }
    sched::kthread::sleep_ns(200_000_000);
    let moves = mid.1 - before.1;
    if moves < 290 { fail.push(format!("only {} of 300 interior moves were POS0 writes", moves)); }
    // The compositor's own cursor commits (image switch, its position writes) also build lists; 300 moves of ours must not.
    if mid.0 - before.0 > 15 { fail.push(format!("{} lists built during interior moves (full redraws)", mid.0 - before.0)); }
    log(&format!("[pikms] planetest after edge walk: {}\n", stat()));
    cursor_hide();
    let _ = overlay_set(0, None);
    sched::kthread::sleep_ns(300_000_000);
    let late = proc::LATE.load(Ordering::Relaxed) - before.4;
    if late > 2 { fail.push(format!("{} late latches", late)); }
    if proc::LAST_ERR.lock().as_str() != "" && proc::LAST_ERR.lock().as_str().contains("no ") { fail.push(format!("last error {}", proc::LAST_ERR.lock().as_str())); }
    if proc::LIVE.load(Ordering::Relaxed) != 1 { fail.push(String::from("pikms died")); }
    log(&format!("[pikms] planetest end: {}\n", stat()));
    if fail.is_empty() { log("[pikms] planetest PASS\n"); } else { log(&format!("[pikms] planetest FAIL: {}\n", fail.join("; "))); }
}
