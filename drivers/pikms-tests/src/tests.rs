use crate::console::*;
use crate::dlist::*;
use crate::hvs::{self, Adopt, Regs};
use crate::pv::*;
use crate::regs::*;
use std::collections::HashMap;

/// The measured firmware plane (channel 0, 1920x1080 XRGB8888 at 0x3f400000, pitch 7680).
const FW: [u32; PLANE_WORDS] = [0x6000_c007, 0, 0x4000_fff0, 0x0437_077f, 0x8000_01f1, 0, 0x3f40_0000, 0x1e00];

/// Firmware dlist RAM image: the plane entry (NEXT=32 as the firmware writes it), filler, END.
fn fw_ram(head: usize) -> HashMap<usize, u32> {
    let mut m = HashMap::new();
    for (i, w) in FW.iter().enumerate() { m.insert(head + i, *w); }
    for i in PLANE_WORDS..32 { m.insert(head + i, 0xb0b0_b0b0); }
    m.insert(head + 32, CTL0_END);
    m
}

struct Mock(HashMap<usize, u32>);
impl Regs for Mock { fn rd(&self, off: usize) -> u32 { *self.0.get(&off).unwrap_or(&0) } }

fn hvs_regs() -> Mock {
    let mut m = HashMap::new();
    m.insert(ch(0, CH_CTRL0), 0x877f_0437);
    m.insert(ch(0, CH_STATUS), 0x00ba_4124);
    m.insert(ch(0, CH_LPTRS), 672);
    m.insert(ch(0, CH_DL), 672);
    Mock(m)
}

fn t1080() -> PvTiming { PvTiming { hactive: 1920, hfp: 88, hsync: 44, hbp: 148, vactive: 1080, vfp: 4, vsync: 5, vbp: 36 } }

#[test]
fn knob_parse() {
    assert_eq!(kms_level("quiet pi.kms=1 x"), 1);
    assert_eq!(kms_level("quiet"), 0);
    assert_eq!(kms_level("pi.kms=0"), 0);
    assert_eq!(kms_level("pi.kms=9"), 2);
    assert_eq!(kms_level("pi.kms=junk"), 0);
    assert_eq!(kms_level("xpi.kms=1"), 0);
}

#[test]
fn walks_the_measured_firmware_list() {
    let ram = fw_ram(672);
    let snap: Vec<u32> = (0..64).map(|i| *ram.get(&(672 + i)).unwrap_or(&0)).collect();
    let li = walk(&snap).unwrap();
    assert_eq!((li.n, li.total), (1, 33));
    let p = primary_of(&li).unwrap();
    assert_eq!((p.src_w, p.src_h, p.pitch, p.phys, p.words), (1920, 1080, 7680, 0x3f40_0000, 32));
    assert!(p.unity && p.linear);
}

#[test]
fn walks_the_list_measured_on_the_first_pi() {
    // ch0 @672 on a booted Pi 5: plane (NEXT 32), padding, then a not-valid 0x20000000 entry.
    let mut l = vec![0xb0b0_b0b0u32; 96];
    l[..8].copy_from_slice(&[0x600c_c007, 0, 0x0000_fff0, 0x0437_077f, 0x8000_002d, 0, 0x3f40_0000, 0x1e00]);
    l[32] = 0x2000_0000;
    l[64] = 0x2000_0000;
    let li = walk(&l).unwrap();
    assert_eq!((li.n, li.total), (1, 32));
    let p = primary_of(&li).unwrap();
    assert_eq!((p.src_w, p.src_h, p.phys, p.pitch), (1920, 1080, 0x3f40_0000, 7680));
    // ch1 @0: END first (filter table follows), then a real list at 32: the head decides.
    let c1 = [0x8000_0000u32, 0x07eb_fc00, 0x07e3_edf8];
    assert_eq!(walk(&c1).unwrap().n, 0);
}

#[test]
fn walk_rejects_bad_lists() {
    assert_eq!(walk(&[0x6000_c007]), Err(WalkError::BadNext));
    assert_eq!(walk(&[0x0000_0000; 4]), Err(WalkError::Invalid));
    let mut l = [0u32; 40];
    l[0] = CTL0_VALID | 8 << 24 | 0x8000;
    for i in 0..5 { l[i * 8] = CTL0_VALID | 8 << 24 | 0x8000; }
    assert_eq!(walk(&l), Err(WalkError::BadNext)); // no room left for an END word
    // zero NEXT never advances
    assert_eq!(walk(&[CTL0_VALID, 0, 0, 0, 0, 0, 0, 0, CTL0_END]), Err(WalkError::BadNext));
}

#[test]
fn first_of_several_planes_is_the_primary() {
    let mut l = vec![0u32; 40];
    l[..8].copy_from_slice(&FW);
    l[0] = (l[0] & !CTL0_NEXT_MASK) | 8 << 24;
    l[8..16].copy_from_slice(&FW);
    l[8] = (l[8] & !CTL0_NEXT_MASK) | 8 << 24;
    l[16] = CTL0_END;
    let li = walk(&l).unwrap();
    assert_eq!(li.n, 2);
    // the first entry is the primary; later ones are not carried over
    assert_eq!(primary_of(&li).unwrap().at, 0);
}

#[test]
fn build_changes_only_next_context_pointer_pitch_end() {
    let l = build_primary(&FW, 0x2_1234_5000, 7680);
    assert_eq!(l[0], 0x0800_c007 | CTL0_VALID);
    assert_eq!((l[1], l[2], l[3]), (FW[1], FW[2], FW[3]));
    assert_eq!(l[4], POS3_CONTEXT);
    assert_eq!((l[5], l[6], l[7], l[8]), (2, 0x1234_5000, 7680, CTL0_END));
    // The built list walks back as one plane with the new address.
    let li = walk(&l).unwrap();
    let p = primary_of(&li).unwrap();
    assert_eq!((p.phys, p.pitch, p.words, li.total), (0x2_1234_5000, 7680, 8, 9));
}

#[test]
fn bo_acceptance() {
    let ram = fw_ram(0);
    let snap: Vec<u32> = (0..64).map(|i| *ram.get(&i).unwrap_or(&0)).collect();
    let p = primary_of(&walk(&snap).unwrap()).unwrap();
    assert!(bo_matches(&p, 1920, 1080, 0x1_0000_0000, 7680));
    assert!(!bo_matches(&p, 1280, 720, 0x1_0000_0000, 5120));
    assert!(!bo_matches(&p, 1920, 1080, 0x1_0000_0008, 7680));
    assert!(!bo_matches(&p, 1920, 1080, 1 << 40, 7680));
    assert!(!bo_matches(&p, 1920, 1080, 0x1000, 7000));
    assert!(!bo_matches(&p, 1920, 1080, 0x1000, 1 << 17));
}

#[test]
fn alloc_first_fit_free_and_reuse() {
    let mut a = DlistAlloc::<4>::new(2048, 4096);
    let used_ram = |at: usize, _len: usize| at != 2048; // RAM at 2048 is occupied by someone else
    let x = a.alloc(9, used_ram).unwrap();
    assert_eq!(x, 2056);
    let y = a.alloc(9, used_ram).unwrap();
    assert_eq!(y, 2072); // 2056+9 rounded to 8
    a.free(x);
    assert_eq!(a.alloc(9, used_ram), Some(2056));
    assert!(a.is_allocated(2056) && a.is_allocated(2072));
    assert_eq!(a.used_words(), 18);
}

#[test]
fn alloc_exhaustion_and_slots() {
    let mut a = DlistAlloc::<2>::new(0, 64);
    assert!(a.alloc(9, |_, _| true).is_some());
    assert!(a.alloc(9, |_, _| true).is_some());
    assert!(a.alloc(9, |_, _| true).is_none()); // no slot left
    let mut b = DlistAlloc::<4>::new(0, 20);
    assert_eq!(b.alloc(9, |_, _| true), Some(0));
    assert_eq!(b.alloc(9, |_, _| true), None); // 16+9 > 20
    assert!(b.alloc(9, |_, _| false).is_none());
}

#[test]
fn region_free_pattern() {
    assert!(region_free(&[DLIST_FREE, 0, DLIST_FREE]));
    assert!(!region_free(&[DLIST_FREE, 0x6000_c007]));
}

#[test]
fn pv_roundtrip_and_refresh() {
    let t = t1080();
    let (a, b, c, d) = encode(&t);
    assert_eq!(decode(a, b, c, d), t);
    assert_eq!((t.htotal(), t.vtotal()), (2200, 1125));
    assert_eq!(t.refresh_mhz(148_500), 60_000);
    assert_eq!(t.refresh_mhz(148_352), 59_940);
    assert_eq!(t.refresh_mhz(0), 0);
    assert_eq!(t.clock_for_refresh(60_000), 148_500);
    assert_eq!(a, 148 << 16 | 44);
    assert_eq!(b, 88 << 16 | 1920);
    assert_eq!(c, 36 << 16 | 5);
    assert_eq!(d, 4 << 16 | 1080);
}

#[test]
fn pv_irq_decisions() {
    assert_eq!(irq_action(PV_INT_VFP_START), IrqAction { ack: PV_INT_VFP_START, vblank: true });
    assert_eq!(irq_action(1 << 3), IrqAction { ack: 0, vblank: false });
    assert_eq!(irq_action(PV_INT_VFP_START | 1 << 3).ack, PV_INT_VFP_START);
    assert_eq!(inten_on(0x4), 0x84);
    assert_eq!(inten_off(0x4), 0x4);
    assert!(pv_running(1, 1) && !pv_running(1, 0) && !pv_running(0, 1));
    assert_eq!(frames_between(0xffff_fffe, 1), 3);
}

#[test]
fn assess_firmware_channel() {
    let ram = fw_ram(672);
    let h = hvs_regs();
    let c = hvs::read_channel(&h, 0);
    assert_eq!((c.width, c.lines, c.head(), c.lact(), c.frcnt()), (1920, 1080, 672, 672, 0x3a));
    assert!(c.running());
    let dl = |w: usize| *ram.get(&w).unwrap_or(&0xb0b0_b0b0);
    let p = hvs::assess(&c, 1, 1, true, t1080(), 4096, dl).unwrap();
    assert_eq!(p.primary.phys, 0x3f40_0000);
    assert_eq!(p.fw_words, FW);
    assert_eq!(hvs::assess(&c, 0, 1, true, t1080(), 4096, dl), Err(Adopt::PvStopped));
    assert_eq!(hvs::assess(&c, 1, 0, true, t1080(), 4096, dl), Err(Adopt::PvStopped));
    assert_eq!(hvs::assess(&c, 1, 1, false, t1080(), 4096, dl), Err(Adopt::HdmiInactive));
    assert_eq!(hvs::assess(&c, 1, 1, true, t1080(), 600, dl), Err(Adopt::ListOutOfRange));
    let off = hvs::read_channel(&Mock(HashMap::new()), 1);
    assert_eq!(hvs::assess(&off, 1, 1, true, t1080(), 4096, dl), Err(Adopt::ChannelStopped));
    // a channel whose size differs from its plane
    let mut c2 = c; c2.width = 1280;
    assert_eq!(hvs::assess(&c2, 1, 1, true, t1080(), 4096, dl), Err(Adopt::SizeMismatch));
    // a corrupt list
    assert_eq!(hvs::assess(&c, 1, 1, true, t1080(), 4096, |_| 0), Err(Adopt::ListInvalid));
}

#[test]
fn latch_check_100ms() {
    assert_eq!(latch_check(0x2a0, 0x2a0, 0), Latch::Latched);
    assert_eq!(latch_check(0xf2a0, 0x2a0, 0), Latch::Latched); // upper bits ignored
    assert_eq!(latch_check(0x100, 0x2a0, 99_999_999), Latch::Waiting);
    assert_eq!(latch_check(0x100, 0x2a0, 100_000_000), Latch::Waiting);
    assert_eq!(latch_check(0x100, 0x2a0, 100_000_001), Latch::TimedOut);
    assert_eq!(latch_check(0x2a0, 0x2a0, 500_000_000), Latch::Latched); // late but latched
}

#[test]
fn takeover_state_machine() {
    let mut p = Phase::Adopted;
    p = next(p, Event::Flip); assert_eq!(p, Phase::Proving);
    p = next(p, Event::Flip); assert_eq!(p, Phase::Proving);
    p = next(p, Event::Latched); assert_eq!(p, Phase::Owned);
    p = next(p, Event::Flip); assert_eq!(p, Phase::Owned);
    p = next(p, Event::Restore); assert_eq!(p, Phase::Restored);
    p = next(p, Event::Flip); assert_eq!(p, Phase::Proving); // re-take proves again
    assert_eq!(next(p, Event::LatchTimeout), Phase::Dead);
    assert_eq!(next(Phase::Owned, Event::LatchTimeout), Phase::Dead);
    assert_eq!(next(Phase::Dead, Event::Flip), Phase::Dead);
    assert_eq!(next(Phase::Dead, Event::Restore), Phase::Dead);
    assert!(!flip_allowed(Phase::Dead) && flip_allowed(Phase::Owned));
    assert!(needs_fw_list(Phase::Owned) && !needs_fw_list(Phase::Adopted));
}

#[test]
fn ppc_inference_measured() {
    // measured on the first Pi: ch0 1920x1080, PV0 hactive 960 total 1100x1125; ch1 640x480, PV1 hactive 320
    assert_eq!(infer_ppc(1920, 960), Some(2));
    assert_eq!(infer_ppc(640, 320), Some(2));
    assert_eq!(infer_ppc(1920, 1920), Some(1));
    assert_eq!(infer_ppc(1920, 700), None);
    assert_eq!(infer_ppc(1920, 0), None);
    let t = PvTiming { hactive: 960, hfp: 44, hsync: 22, hbp: 74, vactive: 1080, vfp: 4, vsync: 5, vbp: 36 };
    let full = t.in_pixels(2);
    assert_eq!((full.hactive, full.htotal(), full.vtotal()), (1920, 2200, 1125));
    assert_eq!(full.refresh_mhz(148_352), 59_940);
}

#[test]
fn our_lists_are_recognised_the_firmware_plane_is_not() {
    let l = build_primary(&FW, 0x1_0000_0000, 7680);
    assert!(is_our_list(&l));
    let mut scanned = l; scanned[4] = 0x8000_0437; // the HVS rewrites the context word
    assert!(is_our_list(&scanned));
    let mut fw9 = [0u32; PLANE_WORDS + 1];
    fw9[..8].copy_from_slice(&[0x600c_c007, 0, 0x0000_fff0, 0x0437_077f, 0x8000_002d, 0, 0x3f40_0000, 0x1e00]);
    fw9[8] = 0xb0b0_b0b0;
    assert!(!is_our_list(&fw9));
    let mut bad = l; bad[8] = 0;
    assert!(!is_our_list(&bad));
    assert!(!is_our_list(&[DLIST_FREE; 9]));
}
