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

// ---- phase B: modeset math ----
mod modeset {
    use crate::clk;
    use crate::ddc::{self, Bsc};
    use crate::edid;
    use crate::hdmi_phy as phy;
    use crate::probe_decode::decode_timing;
    use crate::pv;
    use crate::timing::{self, Mode};

    fn all() -> Vec<Mode> { timing::CEA.iter().chain(timing::DMT.iter()).copied().collect() }

    #[test]
    fn rm_readback_reproduces_the_pixel_clock() {
        // The firmware's own HDMI_RM_OFFSET at 148.5 MHz reads back exactly 148.5 MHz.
        let (t, ppb) = phy::rm_reg_tmds(0x9810_0000, 148_500_000);
        assert_eq!(t, 148_500_000, "ppb {}", ppb);
        for m in all() {
            let hz = m.tmds_hz();
            let (got, ppb) = phy::rm_reg_tmds(phy::rm_offset_reg(phy::vco_freq(hz).0), hz);
            assert!(ppb.abs() <= 1000, "{}x{}@{} kHz: {} Hz ({} ppb)", m.hdisplay, m.vdisplay, m.clock_khz, got, ppb);
        }
    }

    #[test]
    fn refresh_rates() {
        let c = |vic| timing::CEA.iter().find(|m| m.vic == vic).unwrap().refresh_mhz();
        assert_eq!(c(16), 60_000);
        assert_eq!(c(4), 60_000);
        assert_eq!(c(95), 30_000);
        assert_eq!(c(31), 50_000);
        assert_eq!(c(19), 50_000);
        assert_eq!(timing::ntsc(&timing::CEA.iter().find(|m| m.vic == 16).unwrap()).clock_khz, 148_352);
    }

    #[test]
    fn hdmi_timing_roundtrips_through_the_probe_decoder() {
        for m in all() {
            let t = timing::hdmi_timing(&m);
            let d = decode_timing(t.horza, t.horzb, t.verta, t.vertb_even);
            assert_eq!((d.hactive, d.htotal, d.vactive, d.vtotal), (m.hdisplay, m.htotal, m.vdisplay, m.vtotal), "{:?}", m);
            assert_eq!((d.hsync_pos, d.vsync_pos), (m.phsync(), m.pvsync()));
            assert_eq!(t.vertb_odd >> 16, m.htotal / 2);
            assert_eq!(t.vertb_odd & 0x1ff, t.vertb_even);
        }
    }

    #[test]
    fn pv_registers_for_two_pixels_per_clock() {
        // Measured on the first Pi: 1080p60 PV hactive 960, total 1100 x 1125.
        let m = timing::CEA.iter().find(|m| m.vic == 16).unwrap();
        let t = timing::pv_timing(m, 2);
        assert_eq!((t.hactive, t.htotal(), t.vactive, t.vtotal()), (960, 1100, 1080, 1125));
        assert_eq!(pv::infer_ppc(1920, t.hactive), Some(2));
        let (ha, hb, va, vb) = pv::encode(&t);
        assert_eq!(pv::decode(ha, hb, va, vb), t);
        assert_eq!(hb & 0xffff, 960);
        assert_eq!(timing::pv_v_control(2), 2);
        assert_eq!(timing::pv_v_control(1), 2 | 1 << 29);
        // every table mode with even horizontal fields is accepted at 2 ppc up to 340 MHz
        for m in all() {
            let why = timing::unsupported(&m, 2);
            if m.hdisplay % 2 == 0 && m.hfp() % 2 == 0 && m.hsw() % 2 == 0 && m.hbp() % 2 == 0 { assert!(why.is_none(), "{:?} {:?}", m, why); }
        }
    }

    #[test]
    fn pv_control_keeps_the_firmware_value() {
        // Measured firmware PV0_CONTROL 0x07174001: EN cleared, FIFO_CLR set, everything else kept.
        let c = timing::pv_control(0x0717_4001);
        assert_eq!(c, 0x0717_4002);
        assert_eq!((c >> 15) & 0x3f, 46, "FIFO level 46");
        assert_eq!((c >> 2) & 3, 0, "CLK_SELECT 0");
    }

    #[test]
    fn clock_policy() {
        assert_eq!(timing::hsm_rate_hz(148_500_000), 149_985_000);
        assert_eq!(timing::hsm_rate_hz(25_175_000), 120_000_000);
        assert_eq!(timing::bvb_rate_hz(74_250_000), 75_000_000);
        assert_eq!(timing::bvb_rate_hz(148_500_000), 75_000_000);
        assert_eq!(timing::bvb_rate_hz(297_000_000), 150_000_000);
        assert_eq!(timing::bvb_rate_hz(340_000_000), 300_000_000);
        let p = clk::plan(297_000_000);
        assert_eq!((p.hsm_hz, p.bvb_hz), (299_970_000, 150_000_000));
        assert_eq!(clk::hsm_request(150_000_000, 120_000_000), None);
        assert_eq!(clk::hsm_request(0, 120_000_000), Some(120_000_000));
        assert_eq!(clk::set_rate_vals(13, 150_000_000), [13, 150_000_000, 0]);
    }

    #[test]
    fn both_ports_share_the_faster_ones_clocks() {
        let r = |a, b| { let p = clk::plan_both(a, b); (p.hsm_hz, p.bvb_hz) };
        // 1080p60 beside 4K30, whichever port starts last: the clocks of 4K30.
        assert_eq!(r(148_500_000, 297_000_000), (299_970_000, 150_000_000));
        assert_eq!(r(297_000_000, 148_500_000), (299_970_000, 150_000_000));
        // The other port is off: this one's clocks alone.
        assert_eq!(r(148_500_000, 0), (149_985_000, 75_000_000));
    }

    #[test]
    fn hsm_is_lowered_after_a_smaller_mode() {
        // 1080p60 booted at 150 MHz: 720p60 wants 74.25 MHz * 1.01 -> floor 120 MHz.
        let want = clk::plan(74_250_000).hsm_hz;
        assert_eq!(want, 120_000_000);
        assert_eq!(clk::hsm_lower(150_000_000, want), Some(120_000_000));
        // Same mode again: the firmware's 150 MHz vs 149.985 MHz is not worth a request.
        assert_eq!(clk::hsm_lower(150_000_000, clk::plan(148_500_000).hsm_hz), None);
        // Unknown current rate, equal and lower rates: nothing to lower.
        assert_eq!(clk::hsm_lower(0, want), None);
        assert_eq!(clk::hsm_lower(120_000_000, want), None);
        assert_eq!(clk::hsm_lower(100_000_000, want), None);
        // Raise-only request and lowering never both fire for one pair.
        for (cur, w) in [(150_000_000u64, 120_000_000u64), (120_000_000, 300_000_000), (300_000_000, 150_000_000)] {
            assert!(!(clk::hsm_request(cur, w).is_some() && clk::hsm_lower(cur, w).is_some()));
        }
    }

    #[test]
    fn pipe_a_mode_matches_only_listed_timings() {
        use crate::bpolicy;
        let m720 = timing::Mode { clock_khz: 74_250, hdisplay: 1280, hsync_start: 1390, hsync_end: 1430, htotal: 1650,
            vdisplay: 720, vsync_start: 725, vsync_end: 730, vtotal: 750, flags: timing::FLAG_PHSYNC | timing::FLAG_PVSYNC, vic: 4 };
        let m720_59 = timing::Mode { clock_khz: 74_176, vic: 0, ..m720 };
        let list = [m720_59, m720];
        let (c, h, v, f) = bpolicy::to_drm(&m720);
        assert_eq!(bpolicy::match_drm(&list, c, h, v, f), Some(m720));
        let (c, h, v, f) = bpolicy::to_drm(&m720_59);
        assert_eq!(bpolicy::match_drm(&list, c, h, v, f), Some(m720_59));
        // A synthesized 60 Hz timing, or a flag change, is not a listed mode.
        assert_eq!(bpolicy::match_drm(&list, 74_000, h, v, f), None);
        assert_eq!(bpolicy::match_drm(&list, c, h, v, f ^ 0b11), None);
        assert_eq!(bpolicy::match_drm(&[], c, h, v, f), None);
    }

    #[test]
    fn phy_vco_and_rate_manager() {
        // Computed independently from vc6_phy_get_vco_freq / phy_get_rm_offset (54 MHz crystal).
        for (t, vco, div, off) in [
            (25_175_000u64, 9_818_250_000u64, 39u32, 0x16ba38e3u32),
            (74_250_000, 9_652_500_000, 13, 0x1658_0000),
            (148_500_000, 10_395_000_000, 7, 0x1810_0000),
            (297_000_000, 8_910_000_000, 3, 0x14a0_0000),
        ] {
            assert_eq!(phy::vco_freq(t), (vco, div));
            assert!(vco >= phy::VCO_MIN_HZ && vco <= phy::VCO_MAX_HZ);
            assert_eq!(phy::rm_offset(vco), off);
            assert_eq!(phy::rm_offset_reg(vco), 1 << 31 | off);
        }
    }

    #[test]
    fn phy_lane_settings_by_rate() {
        // Linux vc6_hdmi_phy_settings: <= 222 MHz, <= 297 MHz, <= 597 MHz.
        assert_eq!(phy::lane_words(148_500_000), [0x80828700; 4]);
        assert_eq!(phy::lane_words(222_000_000), [0x80828700; 4]);
        assert_eq!(phy::lane_words(222_000_001), [0xc0870000, 0xc0870000, 0xc0870000, 0xc0870800]);
        assert_eq!(phy::lane_words(297_000_000)[0], 0xc0870000);
        assert_eq!(phy::lane_words(297_000_001)[3], 0x849f8f00);
        assert_eq!(phy::lane_words(900_000_000), phy::lane_words(597_000_000));
        // decode the first entry back into the C fields
        let w = phy::lane_words(74_250_000)[0];
        assert_eq!(w >> 28, 8, "ext_current_ctl 200 mA");
        assert_eq!((w >> 23) & 3, 1, "ldmos_bias_ctl 0.85 V");
        assert_eq!((w >> 17) & 1, 1, "ext_current_src_en");
        assert_eq!((w >> 12) & 0xf, 8, "int_current_ctl");
        assert_eq!((w >> 8) & 7, 7, "main_tap_current_select 17.6 mA");
    }

    #[test]
    fn phy_write_order() {
        let mut img = [(phy::Block::Phy, 0usize, 0u32); 40];
        let n = phy::phy_writes(148_500_000, &mut img);
        assert_eq!(n, 25);
        assert_eq!(img[0], (phy::Block::Phy, phy::PHY_RESET_CTL, 0));
        assert_eq!(img[2], (phy::Block::Phy, phy::PHY_PLL_POST_KDIV, phy::KDIV_BYPASS_EN));
        assert_eq!(img[3].2, 0x810c6000);
        assert_eq!(img[11], (phy::Block::Phy, phy::PHY_PLL_MISC_0 + 32, 0xf80f8000));
        assert_eq!(img[12], (phy::Block::Phy, phy::PHY_PLL_REFCLK, 1 << 13 | 54));
        assert_eq!(img[13], (phy::Block::Phy, phy::PHY_RESET_CTL, 0x7f));
        assert_eq!(img[14], (phy::Block::Rm, phy::RM_OFFSET, 1 << 31 | 0x1810_0000));
        assert_eq!(img[15], (phy::Block::Phy, phy::PHY_PLL_VCOCLK_DIV, 1 << 10 | 7));
        assert_eq!(img[17], (phy::Block::Phy, phy::PHY_PLL_POST_KDIV, 2 << 2 | 1));
        assert_eq!(img[22], (phy::Block::Phy, phy::PHY_TMDS_CLK_WORD_SEL, 0));
        assert_eq!(img[n - 1], (phy::Block::Phy, phy::PHY_PLL_POWERUP_CTL, 1));
        let mut hi = [(phy::Block::Phy, 0usize, 0u32); 40];
        let _ = phy::phy_writes(594_000_000, &mut hi);
        assert_eq!(hi[22], (phy::Block::Phy, phy::PHY_TMDS_CLK_WORD_SEL, 3));
    }

    #[test]
    fn avi_infoframe_and_csc() {
        for m in all() {
            let f = timing::avi_infoframe(&m);
            assert_eq!(f.iter().fold(0u8, |a, x| a.wrapping_add(*x)), 0, "checksum {:?}", m);
            assert_eq!(f[7], m.vic);
        }
        let hd = timing::CEA.iter().find(|m| m.vic == 16).unwrap();
        let f = timing::avi_infoframe(hd);
        assert_eq!(f[5] >> 4 & 3, 2, "16:9");
        assert_eq!(f[6] >> 2 & 3, 1, "limited RGB for a CEA mode");
        assert_eq!(timing::csc_rgb(false), [0x2000, 0, 0x2000_0000, 0, 0, 0x2000]);
        assert_eq!(timing::csc_rgb(true)[0], 0x1b80);
        assert_eq!(timing::csc_rgb(true)[1], 0x0400_0000);
        assert!(!timing::limited_range(timing::CEA.iter().find(|m| m.vic == 1).unwrap()));
    }

    fn sum_fix(b: &mut [u8; 128]) { b[127] = 0; b[127] = 0u8.wrapping_sub(b.iter().fold(0u8, |a, x| a.wrapping_add(*x))); }

    fn dtd(m: &Mode) -> [u8; 18] {
        let mut d = [0u8; 18];
        let c = (m.clock_khz / 10) as u16;
        d[0] = c as u8; d[1] = (c >> 8) as u8;
        let (hb, vb) = (m.htotal - m.hdisplay, m.vtotal - m.vdisplay);
        d[2] = m.hdisplay as u8; d[3] = hb as u8; d[4] = ((m.hdisplay >> 4) & 0xf0 | (hb >> 8)) as u8;
        d[5] = m.vdisplay as u8; d[6] = vb as u8; d[7] = ((m.vdisplay >> 4) & 0xf0 | (vb >> 8)) as u8;
        d[8] = m.hfp() as u8; d[9] = m.hsw() as u8; d[10] = ((m.vfp() & 0xf) << 4 | (m.vsw() & 0xf)) as u8;
        d[11] = ((m.hfp() >> 8) << 6 | (m.hsw() >> 8) << 4 | (m.vfp() >> 4) << 2 | (m.vsw() >> 4)) as u8;
        d[17] = 0x18 | if m.pvsync() { 4 } else { 0 } | if m.phsync() { 2 } else { 0 };
        d
    }

    /// A monitor-like EDID: preferred 1080p60 DTD, established 640x480/800x600/1024x768, a CEA
    /// block with SVDs for 1080p60, 720p60, 4K30 (+ a 4K60 VIC 97 this driver does not offer), and
    /// an HDMI vendor block.
    fn sample(hdmi: bool) -> Vec<[u8; 128]> {
        let hd = *timing::CEA.iter().find(|m| m.vic == 16).unwrap();
        let mut b0 = [0u8; 128];
        b0[..8].copy_from_slice(&edid::HEADER);
        b0[35] = 0x21; b0[36] = 0x08;
        for k in 0..8 { b0[38 + k * 2] = 1; b0[39 + k * 2] = 1; }
        b0[54..72].copy_from_slice(&dtd(&hd));
        b0[126] = 1;
        sum_fix(&mut b0);
        let mut b1 = [0u8; 128];
        b1[0] = 0x02; b1[1] = 3;
        let mut p = 4;
        let svds = [0x90u8, 4, 0x80 | 95, 97];
        b1[p] = 2 << 5 | svds.len() as u8; p += 1;
        for s in svds { b1[p] = s; p += 1; }
        if hdmi { b1[p] = 3 << 5 | 5; b1[p + 1..p + 6].copy_from_slice(&[0x03, 0x0c, 0x00, 0x10, 0x00]); p += 6; }
        b1[2] = p as u8;
        sum_fix(&mut b1);
        vec![b0, b1]
    }

    #[test]
    fn edid_modes_and_sink() {
        let blocks = sample(true);
        let refs: Vec<&[u8]> = blocks.iter().map(|b| &b[..]).collect();
        let e = edid::parse(&refs, 2);
        assert!(e.valid && e.hdmi && e.extensions == 1);
        let has = |w, h, mhz| e.modes().iter().any(|m| m.hdisplay == w && m.vdisplay == h && m.refresh_mhz() == mhz);
        assert!(has(1920, 1080, 60_000), "1080p60");
        assert!(has(1280, 720, 60_000), "720p60");
        assert!(has(3840, 2160, 30_000), "4K30 (297 MHz)");
        assert!(has(640, 480, 59_940) || has(640, 480, 60_000));
        assert!(has(1024, 768, 60_004) || e.modes().iter().any(|m| m.hdisplay == 1024));
        assert!(e.modes().iter().all(|m| m.tmds_hz() <= timing::MAX_TMDS_HZ), "nothing above 340 MHz");
        assert_eq!(e.preferred, Some(0));
        assert_eq!((e.modes[0].hdisplay, e.modes[0].vdisplay), (1920, 1080));
        assert!(e.modes().iter().any(|m| m.hdisplay == 1920 && m.clock_khz == 148_352), "1080p59.94");
        // no duplicates
        for (i, a) in e.modes().iter().enumerate() { for b in &e.modes()[i + 1..] { assert!(!(a.hdisplay == b.hdisplay && a.vdisplay == b.vdisplay && a.clock_khz == b.clock_khz && a.htotal == b.htotal)); } }
        let dvi = sample(false);
        let refs: Vec<&[u8]> = dvi.iter().map(|b| &b[..]).collect();
        assert!(!edid::parse(&refs, 2).hdmi, "no vendor block = DVI");
    }

    #[test]
    fn edid_rejects_junk_and_falls_back() {
        let bad = [0u8; 128];
        assert!(!edid::parse(&[&bad[..]], 2).valid);
        let mut b = sample(true)[0];
        b[10] ^= 1;
        assert!(!edid::parse(&[&b[..]], 2).valid, "checksum");
        let f = edid::fallback(2);
        assert_eq!((f.modes[0].hdisplay, f.modes[0].vdisplay), (1920, 1080));
        assert!(!f.hdmi);
        // odd horizontal fields are dropped at 2 ppc
        let mut odd = timing::CEA[2];
        odd.hsync_start += 1;
        assert!(timing::unsupported(&odd, 2).is_some());
        assert!(timing::unsupported(&odd, 1).is_none());
    }

    /// A fake brcmstb BSC: write then read transfers against a 256-byte EDID image.
    struct Fake { regs: [u32; 0x58 / 4], image: Vec<u8>, ptr: usize, t: u64, log: Vec<(usize, u32)> }
    impl Bsc for Fake {
        fn rd(&mut self, off: usize) -> u32 { self.regs[off / 4] }
        fn wr(&mut self, off: usize, v: u32) {
            self.log.push((off, v));
            if off == ddc::REG_IIC_ENABLE {
                if v & 1 != 0 {
                    let addr = self.regs[ddc::REG_CHIP_ADDRESS / 4];
                    let cnt = (self.regs[ddc::REG_CNT / 4] & 0x3f) as usize;
                    let read = addr & 1 != 0;
                    if !read && addr >> 1 == 0x50 && cnt == 1 { self.ptr = (self.regs[ddc::REG_DATA_IN / 4] & 0xff) as usize; }
                    if read {
                        for i in 0..cnt { let b = self.image[self.ptr + i]; let w = &mut self.regs[ddc::REG_DATA_OUT / 4 + i / 4]; if i % 4 == 0 { *w = 0; } *w |= (b as u32) << (8 * (i % 4)); }
                        self.ptr += cnt;
                    }
                    self.regs[ddc::REG_IIC_ENABLE / 4] = v | 2; // INTRP: done
                } else { self.regs[ddc::REG_IIC_ENABLE / 4] = v; }
            } else { self.regs[off / 4] = v; }
        }
        fn now_ns(&mut self) -> u64 { self.t += 1000; self.t }
    }

    #[test]
    fn ddc_reads_a_block() {
        let blocks = sample(true);
        let mut image = Vec::new();
        for b in &blocks { image.extend_from_slice(b); }
        let mut f = Fake { regs: [0; 0x58 / 4], image: image.clone(), ptr: 0, t: 0, log: vec![] };
        ddc::init(&mut f);
        assert_eq!(f.regs[ddc::REG_CTLHI / 4] & 0x40, 0x40, "4-byte data registers");
        let mut out = [0u8; 128];
        ddc::read_block(&mut f, 0, &mut out).unwrap();
        assert_eq!(&out[..], &image[..128]);
        ddc::read_block(&mut f, 1, &mut out).unwrap();
        assert_eq!(&out[..], &image[128..256]);
        // the last chunk of the read ends with a STOP: none of NOSTART / NOSTOP / RESTART set before the final enable
        let last = f.log.iter().rev().find(|(o, v)| *o == ddc::REG_IIC_ENABLE && v & 1 != 0).unwrap().1;
        assert_eq!(last & 0x70, 0x20, "final chunk: NOSTART only (stop generated)");
    }
}

// ---- planes (overlay + cursor) ----

mod planes {
    use crate::fx16::Fx16;
    use crate::plane::*;
    use crate::regs::*;

    fn fb(w: u32, h: u32, argb: bool) -> Fb { Fb { phys: 0x1_2000_0000, pitch: w * 4, w, h, argb, yuv: None } }
    fn req(f: Fb, x: i32, y: i32, w: u32, h: u32) -> Req {
        Req { fb: f, src: [Fx16::ZERO, Fx16::ZERO, Fx16::px(w), Fx16::px(h)], x, y, w, h, alpha: 0xffff, blend: 0, ..Default::default() }
    }

    #[test]
    fn cursor_unity_words_match_linux_gen6d() {
        let r = req(fb(64, 64, true), 100, 50, 64, 64);
        let p = place(&r, 1920, 1080).unwrap().unwrap();
        assert_eq!((p.x, p.y, p.w, p.h, p.phys), (100, 50, 64, 64, 0x1_2000_0000));
        let w = encode(&r, &p, 5, 3);
        // VALID | UNITY | NEXT 8 | ORDER ARGB | RGBA8888, premultiplied alpha, alpha mask NONE (ARGB)
        assert_eq!(w[0], 0x4000_0000 | (8 << 24) | (1 << 15) | (2 << 13) | 7);
        assert_eq!(w[1], (50 << 16) | 100);
        assert_eq!(w[2], (1 << 29) | (0xfff << 4));
        assert_eq!(w[3], (63 << 16) | 63);
        assert_eq!(w[4], 0xc0c0_c0c0);
        assert_eq!(w[5], (5 << 16) | (3 << 10) | 1);
        assert_eq!(w[6], 0x2000_0000);
        assert_eq!(w[7], 256);
    }

    #[test]
    fn xrgb_uses_fixed_alpha_mask_and_plane_alpha_mixes_only_with_alpha() {
        let r = req(fb(16, 16, false), 0, 0, 16, 16);
        let p = place(&r, 640, 480).unwrap().unwrap();
        assert_eq!(encode(&r, &p, 0, 0)[0] >> 18 & 3, 3);
        let mut a = req(fb(16, 16, true), 0, 0, 16, 16);
        a.alpha = 0x8000;
        assert_eq!(encode(&a, &p, 0, 0)[2] & (1 << 28), 1 << 28);
        let mut x = req(fb(16, 16, false), 0, 0, 16, 16);
        x.alpha = 0x8000;
        assert_eq!(encode(&x, &p, 0, 0)[2] & (1 << 28), 0);
        assert_eq!(encode(&x, &p, 0, 0)[2] >> 4 & 0xfff, 0x800);
        assert_eq!(encode(&x, &p, 0, 0)[2] >> 30, 1);
        a.blend = 2; // pixel blend none -> fixed alpha mask
        assert_eq!(encode(&a, &p, 0, 0)[0] >> 18 & 3, 3);
        a.blend = 1; // coverage: no premult
        assert_eq!(encode(&a, &p, 0, 0)[2] & (1 << 29), 0);
    }

    #[test]
    fn clipping_moves_the_first_pixel_and_trims() {
        let r = req(fb(64, 64, true), -10, -5, 64, 64);
        let p = place(&r, 1920, 1080).unwrap().unwrap();
        assert_eq!((p.x, p.y, p.w, p.h), (0, 0, 54, 59));
        assert_eq!(p.phys, 0x1_2000_0000 + 5 * 256 + 10 * 4);
        let r = req(fb(64, 64, true), 1900, 1070, 64, 64);
        let p = place(&r, 1920, 1080).unwrap().unwrap();
        assert_eq!((p.x, p.y, p.w, p.h, p.phys), (1900, 1070, 20, 10, 0x1_2000_0000));
        assert_eq!(place(&req(fb(64, 64, true), 1920, 0, 64, 64), 1920, 1080), Ok(None));
        assert_eq!(place(&req(fb(64, 64, true), -64, 0, 64, 64), 1920, 1080), Ok(None));
    }

    #[test]
    fn src_window_and_refusals() {
        let mut r = req(fb(128, 128, false), 10, 10, 32, 16);
        r.src = [Fx16::px(8), Fx16::px(4), Fx16::px(32), Fx16::px(16)];
        let p = place(&r, 640, 480).unwrap().unwrap();
        assert_eq!(p.phys, 0x1_2000_0000 + 4 * 512 + 8 * 4);
        r.src[2] = Fx16::px(16); // 16 -> 32 wide: scaled
        assert_eq!(place(&r, 640, 480), Err(PlaneErr::Scaled));
        r.src = [Fx16::from_prop(0x8000).unwrap(), Fx16::ZERO, Fx16::px(32), Fx16::px(16)];
        assert_eq!(place(&r, 640, 480), Err(PlaneErr::Fractional));
        r.src = [Fx16::px(120), Fx16::ZERO, Fx16::px(32), Fx16::px(16)];
        assert_eq!(place(&r, 640, 480), Err(PlaneErr::OutsideFb));
        let mut b = req(fb(16, 16, false), 0, 0, 16, 16);
        b.fb.phys = 0x1_0000_0002;
        assert_eq!(place(&b, 640, 480), Err(PlaneErr::BadAddress));
        b.fb.phys = 1 << 40;
        assert_eq!(place(&b, 640, 480), Err(PlaneErr::BadAddress));
    }

    /// The way of an atomic commit: property values in 16.16 go to the driver unchanged.
    #[test]
    fn source_rectangle_from_property_values() {
        let at = |v: [u64; 4]| {
            let mut r = req(fb(1920, 1080, true), 100, 50, 640, 360);
            r.src = v.map(|v| Fx16::from_prop(v).unwrap());
            place(&r, 1920, 1080)
        };
        let p = at([64 << 16, 32 << 16, 640 << 16, 360 << 16]).unwrap().unwrap();
        assert_eq!((p.x, p.y, p.w, p.h), (100, 50, 640, 360));
        assert_eq!(p.phys, 0x1_2000_0000 + 32 * 1920 * 4 + 64 * 4);
        // whole pixels taken for 16.16 are a fraction of a pixel, never a plane
        assert_eq!(at([0, 0, 640, 360]), Err(PlaneErr::Fractional));
        assert_eq!(at([0x8000, 0, 640 << 16, 360 << 16]), Err(PlaneErr::Fractional));
        assert_eq!(at([0, 0, 320 << 16, 360 << 16]), Err(PlaneErr::Scaled));
    }

    #[test]
    fn fixed_point_conversions() {
        assert_eq!(Fx16::from_prop(1920 << 16), Some(Fx16::px(1920)));
        assert_eq!(Fx16::from_prop(1 << 32), None);
        assert_eq!((Fx16::px(7).whole(), Fx16::px(7).trunc()), (Some(7), 7));
        let half = Fx16::from_prop((7 << 16) | 0x8000).unwrap();
        assert_eq!((half.whole(), half.trunc()), (None, 7));
        assert_eq!(Fx16::from_prop(u32::MAX as u64).unwrap().trunc(), 0xffff);
    }

    #[test]
    fn list_composition_and_reclaim_walk() {
        let prim = [0x4800_8000u32 | 0x07, 0, 0, 0, 0xc0c0_c0c0, 0, 0, 0];
        let r = req(fb(64, 64, true), 1, 2, 64, 64);
        let e = encode(&r, &place(&r, 1920, 1080).unwrap().unwrap(), 0, 1);
        let mut out = [0u32; LIST_MAX];
        let (n, offs) = build_list(&mut out, &prim, &[None, Some(e), Some(e)]);
        assert_eq!(n, 8 * 3 + 1);
        assert_eq!(offs, [None, Some(8), Some(16)]);
        assert_eq!(out[n - 1], CTL0_END);
        assert_eq!(&out[8..16], &e);
        // the primary here is not unity: it does not look like ours; fix it and walk
        let mut p2 = prim;
        p2[0] = e[0];
        let (n2, _) = build_list(&mut out, &p2, &[None, Some(e), Some(e)]);
        assert_eq!(our_list_len(&out[..n2]), Some(n2));
        assert_eq!(our_list_len(&out[..n2 - 1]), None);
        let (n3, _) = build_list(&mut out, &p2, &[None, None, None]);
        assert_eq!(our_list_len(&out[..n3]), Some(9));
        // a firmware-style 32-word entry is not ours
        let mut fw = [0u32; 40];
        fw[0] = 0x4000_0000 | (32 << 24) | (1 << 15);
        assert_eq!(our_list_len(&fw), None);
    }

    #[test]
    fn upm_sizes_match_linux_formula() {
        // 1920x1080 XRGB, 2 lines: ((7680 + 62) / 32) * 32 = 7712; * 2 = 15424 -> 61 units
        assert_eq!(upm_units(7680, 0), 61);
        // 64x64 cursor: 288 * 2 = 576 -> 3 units
        assert_eq!(upm_units(256, 0), 3);
        assert_eq!(upm_units(7680, 3), 7712 * 16 / 256);
    }

    #[test]
    fn upm_allocator_first_fit_handles_and_free() {
        let mut u = UpmAlloc::new();
        assert!(u.reserve(0, 100, 7));
        let (a, ha) = u.alloc(61).unwrap();
        assert_eq!((a, ha), (100, 0));
        let (b, hb) = u.alloc(3).unwrap();
        assert_eq!((b, hb), (161, 1));
        u.free(a, ha);
        assert_eq!(u.alloc(10), Some((100, 0)));
        assert_eq!(u.alloc(UPM_UNITS), None);
        // handle 7 stays reserved
        let mut v = UpmAlloc::new();
        v.reserve(0, 1, 0);
        for h in 1..32u32 { assert_eq!(v.alloc(1).unwrap().1, h); }
        assert_eq!(v.alloc(1), None);
        // exhaustion by space
        let mut w = UpmAlloc::new();
        assert!(w.alloc(1000).is_some());
        assert!(w.alloc(25).is_none());
        assert!(w.alloc(24).is_some());
    }
}

#[cfg(test)]
mod hpd_tests {
    use crate::hpd::*;
    const MS: u64 = 1_000_000;

    #[test]
    fn first_sample_is_silent_and_disconnected_stays_quiet() {
        let mut h = Hpd::new();
        assert_eq!(h.feed(false, 0), Out::Initial { connected: false });
        for i in 1..200u64 { assert_eq!(h.feed(false, i * 100 * MS), Out::None); }
        assert_eq!(h.connected(), Some(false));
    }

    #[test]
    fn glitch_shorter_than_debounce_is_ignored() {
        let mut h = Hpd::new();
        h.feed(true, 0);
        assert_eq!(h.feed(false, 100 * MS), Out::None);
        assert_eq!(h.feed(false, 200 * MS), Out::None); // only 100 ms old
        assert_eq!(h.feed(true, 300 * MS), Out::None);
        assert_eq!(h.connected(), Some(true));
    }

    #[test]
    fn change_must_hold_then_fires_once_with_uevent() {
        let mut h = Hpd::new();
        h.feed(false, 0);
        assert_eq!(h.feed(true, 1000 * MS), Out::None);
        assert_eq!(h.feed(true, 1100 * MS), Out::None);
        assert_eq!(h.feed(true, 1200 * MS), Out::Changed { connected: true, uevent: true });
        assert_eq!(h.feed(true, 1300 * MS), Out::None);
        assert_eq!(h.feed(false, 5000 * MS), Out::None);
        assert_eq!(h.feed(false, 5200 * MS), Out::Changed { connected: false, uevent: true });
    }

    #[test]
    fn flapping_port_is_storm_limited_then_recovers() {
        let mut h = Hpd::new();
        h.feed(false, 0);
        let mut t = 0u64;
        let mut uev = 0;
        let mut ch = 0;
        let mut level = false;
        for _ in 0..20 {
            level = !level;
            for _ in 0..3 { // 300 ms per state: each flip confirms
                t += 100 * MS;
                if let Out::Changed { uevent, .. } = h.feed(level, t) { ch += 1; if uevent { uev += 1; } }
            }
        }
        assert!(ch >= 10);
        assert!(uev < ch && uev <= STORM_MAX - 1, "uevents {} changes {}", uev, ch);
        assert!(h.storming && h.suppressed > 0);
        // quiet for a whole window: no longer storming, next real change raises its uevent
        t += STORM_WINDOW_NS + 1;
        h.feed(level, t);
        assert!(!h.storming);
        level = !level;
        let mut got = None;
        for _ in 0..4 { t += 100 * MS; if let Out::Changed { uevent, .. } = h.feed(level, t) { got = Some(uevent); } }
        assert_eq!(got, Some(true));
    }

    #[test]
    fn port1_exerciser_actions() {
        let c = Out::Changed { connected: true, uevent: true };
        let d = Out::Changed { connected: false, uevent: true };
        assert_eq!(port1_action(c, false, true), Port1::BringUp);
        assert_eq!(port1_action(c, false, false), Port1::Idle);
        assert_eq!(port1_action(c, true, true), Port1::Idle);
        assert_eq!(port1_action(d, true, true), Port1::TearDown);
        assert_eq!(port1_action(d, false, true), Port1::Idle);
        assert_eq!(port1_action(Out::Initial { connected: false }, false, true), Port1::Idle);
        assert_eq!(port1_action(Out::Initial { connected: true }, false, true), Port1::BringUp);
        assert_eq!(port1_action(Out::None, true, true), Port1::Idle);
    }
}

mod crtcb {
    use crate::bpolicy::*;
    use crate::timing::{Mode, CEA};

    fn cea(vic: u8) -> Mode { *CEA.iter().find(|m| m.vic == vic).unwrap() }

    #[test]
    fn modes_larger_than_boot_are_refused() {
        let boot = cea(16); // 1920x1080
        assert!(!larger_than_boot(&cea(16), &boot));
        assert!(!larger_than_boot(&cea(4), &boot)); // 1280x720
        assert!(!larger_than_boot(&cea(1), &boot)); // 640x480
        assert!(larger_than_boot(&cea(95), &boot)); // 3840x2160@30
        // one dimension larger is enough
        let mut wide = boot; wide.hdisplay = 2560;
        assert!(larger_than_boot(&wide, &boot));
        let mut tall = boot; tall.vdisplay = 1200;
        assert!(larger_than_boot(&tall, &boot));
    }

    #[test]
    fn big_modes_refused_only_above_client_cap() {
        let boot = cea(16); // 1920x1080
        assert!(!refused_big(&cea(95), &boot, false)); // 3840x2160@30 fits the 7680 cap
        let mut qhd = boot; qhd.hdisplay = 2560; qhd.vdisplay = 1440;
        assert!(!refused_big(&qhd, &boot, false));
        let mut huge = boot; huge.hdisplay = 7681; huge.vdisplay = 4320;
        assert!(refused_big(&huge, &boot, false));
        assert!(!refused_big(&huge, &boot, true)); // pi.kms.big=1
        // smaller or equal: never refused
        assert!(!refused_big(&cea(4), &boot, false));
        assert!(!refused_big(&boot, &boot, false));
        // larger than a 720p boot but inside the cap: allowed (the old guard refused 1080p here)
        let hd = cea(4);
        assert!(larger_than_boot(&boot, &hd));
        assert!(!refused_big(&boot, &hd, false));
        let mut wide = boot; wide.hdisplay = 7680;
        assert!(!refused_big(&wide, &hd, false));
        wide.hdisplay = 7681;
        assert!(refused_big(&wide, &hd, false));
        // a boot mode that already exceeds the cap stays reachable
        assert!(!refused_big(&huge, &huge, false));
    }

    #[test]
    fn drm_round_trip() {
        let m = cea(16);
        let (c, h, v, f) = to_drm(&m);
        assert_eq!(f, DRM_PHSYNC | DRM_PVSYNC);
        let back = from_drm(c, h, v, f).unwrap();
        assert!(same_timing(&back, &m));
        let n = cea(1);
        assert_eq!(to_drm(&n).3, DRM_NHSYNC | DRM_NVSYNC);
        assert_eq!(from_drm(c, h, v, f | 1 << 4), Err("interlaced / doublescan / other mode flags"));
        assert_eq!(from_drm(c, h, v, f | 1 << 12).is_err(), true);
    }

    #[test]
    fn check_needs_sink_and_live_clock() {
        let live = cea(16);
        let sink = [cea(16), cea(4), cea(32), cea(1)];
        // the live mode: fine, and the sink entry (with its VIC) comes back
        assert_eq!(check(true, Some(&live), &sink, &from_drm(148_500, [1920, 2008, 2052, 2200], [1080, 1084, 1089, 1125], DRM_PHSYNC | DRM_PVSYNC).unwrap(), 2).unwrap().vic, 16);
        // same clock, other raster the sink lists (1080p50 at 148.5): accepted
        assert!(check(true, Some(&live), &sink, &cea(31), 2).is_err()); // not in this sink list
        let sink2 = [cea(16), cea(31)];
        assert!(check(true, Some(&live), &sink2, &cea(31), 2).is_ok());
        // different clock: refused
        assert!(check(true, Some(&live), &sink, &cea(4), 2).unwrap_err().contains("clock"));
        // unknown to the sink
        assert!(check(true, Some(&live), &[cea(4)], &cea(16), 2).unwrap_err().contains("does not list"));
        // no sink / no live mode
        assert_eq!(check(false, Some(&live), &sink, &live, 2), Err("hdmi1 has no sink"));
        assert_eq!(check(true, None, &sink, &live, 2), Err("hdmi0 mode unknown"));
    }

    #[test]
    fn empty_hdmi0_is_disconnected_only_beside_a_usable_hdmi1() {
        assert!(!conn_a(true, false, true));
        assert!(conn_a(true, false, false)); // no monitor at all: one display stays
        assert!(conn_a(false, false, true)); // not read yet
        assert!(conn_a(true, true, true));
        assert!(conn_a(true, true, false));
    }

    #[test]
    fn offered_lists_compatible_modes_live_first() {
        let live = cea(16);
        let sink = [cea(4), cea(31), cea(16), cea(32), cea(16)];
        let (m, n) = offered(&sink, Some(&live), 2);
        assert_eq!(n, 2);
        assert!(same_timing(&m[0], &live));
        assert_eq!(m[1].vic, 31);
        // nothing when HDMI0's mode is unknown or nothing matches
        assert_eq!(offered(&sink, None, 2).1, 0);
        assert_eq!(offered(&[cea(4)], Some(&live), 2).1, 0);
        // at most four
        let many = [cea(16), cea(31), Mode { hdisplay: 1280, hsync_start: 1328, hsync_end: 1360, htotal: 1440, vdisplay: 720, vsync_start: 723, vsync_end: 728, vtotal: 741, ..cea(16) },
            Mode { hdisplay: 1024, hsync_start: 1072, hsync_end: 1104, htotal: 1184, vdisplay: 768, vsync_start: 771, vsync_end: 777, vtotal: 790, ..cea(16) },
            Mode { hdisplay: 800, hsync_start: 848, hsync_end: 880, htotal: 960, vdisplay: 600, vsync_start: 603, vsync_end: 607, vtotal: 620, ..cea(16) }];
        assert_eq!(offered(&many, Some(&live), 2).1, 4);
    }

    #[test]
    fn fb_and_edid_limits() {
        assert!(fb_ok(1920, 1080, 0x3f40_0000, 7680));
        assert!(!fb_ok(4096 + 8, 100, 0x3f40_0000, (4096 + 8) * 4)); // pitch beyond the UPM reservation
        assert!(!fb_ok(1920, 1080, 0x3f40_0004, 7680));
        let mut e = [0u8; 128];
        e[21] = 52; e[22] = 29;
        assert_eq!(edid_size_mm(&e), (520, 290));
        assert_eq!(edid_size_mm(&e[..10]), (0, 0));
    }
}

#[cfg(test)]
mod crtcb_misc {
    use crate::bpolicy::*;

    #[test]
    fn fenced_flip_admission() {
        assert_eq!(fence_admit(1, false, false, true), Ok(()));
        assert_eq!(fence_admit(MAX_IN_FENCES, false, false, true), Ok(()));
        assert_eq!(fence_admit(MAX_IN_FENCES + 1, false, false, true), Err(FenceErr::Inval));
        assert_eq!(fence_admit(0, false, false, true), Err(FenceErr::Inval));
        // a fenced commit already waits, or a list is still latching: EBUSY, as Linux
        assert_eq!(fence_admit(1, true, false, true), Err(FenceErr::Busy));
        assert_eq!(fence_admit(1, false, true, true), Err(FenceErr::Busy));
        // a CRTC that is off has nothing to flip
        assert_eq!(fence_admit(1, false, false, false), Err(FenceErr::NoDev));
    }

    #[test]
    fn fence_wait_outcomes() {
        // signalled: arm the flip
        assert_eq!(fence_outcome(true, FenceWait::Signalled), FenceAct::Arm);
        // the wait timed out: arm anyway (a stuck producer must not freeze the screen), flagged late
        assert_eq!(fence_outcome(true, FenceWait::TimedOut), FenceAct::ArmLate);
        // a signal woke the worker: wait again
        assert_eq!(fence_outcome(true, FenceWait::Interrupted), FenceAct::Rewait);
        // the pipe went down / the commit was cancelled meanwhile: drop it whatever the fences say
        for w in [FenceWait::Signalled, FenceWait::TimedOut, FenceWait::Interrupted] {
            assert_eq!(fence_outcome(false, w), FenceAct::Drop);
        }
    }

    #[test]
    fn console_restore_blanks_a_lit_pipe_only() {
        assert_eq!(restore_plan(true, true), Restore::Blank);
        assert_eq!(restore_plan(false, true), Restore::Nothing);
        assert_eq!(restore_plan(false, false), Restore::Nothing);
        // a lock held by the interrupted context (panic path): skip, never spin
        assert_eq!(restore_plan(true, false), Restore::Skip);
    }
}

#[cfg(test)]
mod hpd_irq {
    use crate::hpd::*;
    const MS: u64 = 1_000_000;

    #[test]
    fn irq_mode_slows_the_poll_to_a_fallback_but_settles_fast() {
        // no IRQ: the 100 ms poll
        assert_eq!(next_wait_ns(false, false), POLL_NS);
        assert_eq!(next_wait_ns(false, true), POLL_NS);
        // IRQ live and nothing in flight: the slow fallback sample
        assert_eq!(next_wait_ns(true, false), FALLBACK_POLL_NS);
        assert!(FALLBACK_POLL_NS >= 10 * POLL_NS);
        // a change being debounced still needs the fast cadence
        assert_eq!(next_wait_ns(true, true), POLL_NS);
    }

    #[test]
    fn settling_tracks_the_debounce_candidate() {
        let mut h = Hpd::new();
        assert!(!h.settling());
        h.feed(true, 0);
        assert!(!h.settling());
        h.feed(false, 100 * MS);
        assert!(h.settling());
        h.feed(false, 400 * MS);
        assert!(!h.settling());
    }

    #[test]
    fn irq_gate_passes_a_plug_and_trips_on_a_storm() {
        let mut g = IrqGate::new();
        // a plug: a couple of edges
        assert_eq!(g.feed(0, 2), GateOut::Ok);
        assert_eq!(g.feed(500 * MS, 1), GateOut::Ok);
        // a stuck line: hundreds within one window
        let mut g = IrqGate::new();
        assert_eq!(g.feed(10 * MS, IRQ_STORM_MAX), GateOut::Ok);
        assert_eq!(g.feed(20 * MS, 1), GateOut::Storm);
        // once tripped it stays tripped
        assert_eq!(g.feed(10_000 * MS, 0), GateOut::Storm);
    }

    #[test]
    fn irq_gate_window_rolls_over() {
        let mut g = IrqGate::new();
        for i in 0..50u64 { assert_eq!(g.feed(i * IRQ_WINDOW_NS, IRQ_STORM_MAX), GateOut::Ok); }
    }
}

// ---- plane sets: planes on both CRTCs (lane crtcbplanes) ----

#[cfg(test)]
mod plane_sets {
    use crate::fx16::Fx16;
    use crate::plane::*;
    use crate::regs::*;

    fn fb(w: u32, h: u32, argb: bool) -> Fb { Fb { phys: 0x1_2000_0000, pitch: w * 4, w, h, argb, yuv: None } }
    fn req(f: Fb, x: i32, y: i32, w: u32, h: u32) -> Req {
        Req { fb: f, src: [Fx16::ZERO, Fx16::ZERO, Fx16::px(w), Fx16::px(h)], x, y, w, h, alpha: 0xffff, blend: 0, ..Default::default() }
    }
    const PRIM: [u32; WORDS] = [CTL0_VALID | CTL0_UNITY | ((WORDS as u32) << CTL0_NEXT_SHIFT), 0, 0, 0, 0, 0, 0, 0];

    #[test]
    fn composing_a_set_matches_build_list_and_reports_the_cursor() {
        let mut upm = UpmAlloc::new();
        let mut s = SlotSet::new();
        s.req[0] = Some(req(fb(64, 64, true), 1, 2, 64, 64));
        s.req[CURSOR] = Some(req(fb(64, 64, true), 10, 20, 64, 64));
        let mut gone = Vec::new();
        let c = s.compose(&PRIM, 1920, 1080, &mut upm, &mut |b, h| gone.push((b, h)), &mut |_, _| true);
        assert_eq!(c.len, WORDS * 3 + 1);
        assert_eq!(c.offs, [Some(8), None, Some(16)]);
        assert_eq!(c.out[c.len - 1], CTL0_END);
        let (_, pl) = c.cursor.unwrap();
        assert_eq!((c.cursor.unwrap().0, pl.x, pl.y), (16, 10, 20));
        assert!(s.upm[0].is_some() && s.upm[CURSOR].is_some() && s.upm[1].is_none());
        assert!(gone.is_empty());
    }

    #[test]
    fn two_crtcs_share_the_upm_without_overlap_and_free_independently() {
        let mut upm = UpmAlloc::new();
        let (mut a, mut b) = (SlotSet::new(), SlotSet::new());
        a.req[0] = Some(req(fb(1920, 1080, false), 0, 0, 1920, 1080));
        b.req[0] = Some(req(fb(1280, 720, false), 0, 0, 1280, 720));
        b.req[CURSOR] = Some(req(fb(64, 64, true), 0, 0, 64, 64));
        let mut nop = |_: u32, _: u32| {};
        a.compose(&PRIM, 1920, 1080, &mut upm, &mut nop, &mut |_, _| true);
        b.compose(&PRIM, 1280, 720, &mut upm, &mut nop, &mut |_, _| true);
        let (ua, ub, uc) = (a.upm[0].unwrap(), b.upm[0].unwrap(), b.upm[CURSOR].unwrap());
        let ranges = [(ua.0, ua.1), (ub.0, ub.1), (uc.0, uc.1)];
        for i in 0..3 { for j in i + 1..3 { assert!(ranges[i].0 + ranges[i].1 <= ranges[j].0 || ranges[j].0 + ranges[j].1 <= ranges[i].0, "{:?}", ranges); } }
        let handles = [ua.2, ub.2, uc.2];
        assert!(handles[0] != handles[1] && handles[1] != handles[2] && handles[0] != handles[2]);
        // hiding B's cursor retires only that block
        let mut gone = Vec::new();
        b.hide(CURSOR, &mut |bs, h| gone.push((bs, h)));
        assert_eq!(gone, vec![(uc.0, uc.2)]);
        assert!(a.upm[0].is_some() && b.upm[0].is_some() && b.upm[CURSOR].is_none());
    }

    #[test]
    fn a_bigger_pitch_retires_the_old_block_and_a_smaller_one_keeps_it() {
        let mut upm = UpmAlloc::new();
        let mut s = SlotSet::new();
        let mut gone = Vec::new();
        s.req[1] = Some(req(fb(256, 256, true), 0, 0, 256, 256));
        s.compose(&PRIM, 800, 600, &mut upm, &mut |b, h| gone.push((b, h)), &mut |_, _| true);
        let first = s.upm[1].unwrap();
        s.req[1] = Some(req(fb(128, 128, true), 0, 0, 128, 128));
        s.compose(&PRIM, 800, 600, &mut upm, &mut |b, h| gone.push((b, h)), &mut |_, _| true);
        assert_eq!(s.upm[1], Some(first));
        assert!(gone.is_empty());
        s.req[1] = Some(req(fb(512, 512, true), 0, 0, 512, 512));
        s.compose(&PRIM, 800, 600, &mut upm, &mut |b, h| gone.push((b, h)), &mut |_, _| true);
        assert_eq!(gone, vec![(first.0, first.2)]);
        assert!(s.upm[1].unwrap().1 > first.1);
    }

    #[test]
    fn an_offscreen_or_refused_plane_gets_no_entry() {
        let mut upm = UpmAlloc::new();
        let mut s = SlotSet::new();
        s.req[0] = Some(req(fb(64, 64, true), 5000, 5000, 64, 64));
        s.req[1] = Some(req(fb(64, 64, true), 0, 0, 64, 64));
        s.obj[1] = 77;
        let mut nop = |_: u32, _: u32| {};
        let c = s.compose(&PRIM, 1280, 720, &mut upm, &mut nop, &mut |i, o| { assert_eq!((i, o), (1, 77)); false });
        assert_eq!(c.len, WORDS + 1);
        assert_eq!(c.offs, [None, None, None]);
        assert_eq!(c.ov, [0, 0, 0]);
    }

    #[test]
    fn taken_objects_are_reported_per_slot() {
        let mut upm = UpmAlloc::new();
        let mut s = SlotSet::new();
        s.req[0] = Some(req(fb(64, 64, true), 0, 0, 64, 64));
        s.obj[0] = 5;
        s.req[CURSOR] = Some(req(fb(64, 64, true), 0, 0, 64, 64));
        let mut nop = |_: u32, _: u32| {};
        let c = s.compose(&PRIM, 1280, 720, &mut upm, &mut nop, &mut |_, _| true);
        assert_eq!(c.ov, [5, 0, 0]);
    }

    #[test]
    fn check_refuses_scaling_and_a_full_upm_and_never_commits_the_allocation() {
        let mut upm = UpmAlloc::new();
        let s = SlotSet::new();
        let ok = req(fb(256, 256, true), 0, 0, 256, 256);
        assert!(s.check(0, &ok, 1280, 720, &upm).is_ok());
        assert_eq!(upm.used_units(), 0);
        let mut scaled = ok;
        scaled.w = 512;
        assert_eq!(s.check(0, &scaled, 1280, 720, &upm), Err(PlaneErr::Scaled));
        // fully off screen needs nothing
        let mut off = ok;
        off.x = 9000;
        upm.alloc(UPM_UNITS - 1);
        assert!(s.check(0, &off, 1280, 720, &upm).is_ok());
        assert_eq!(s.check(0, &ok, 1280, 720, &upm), Err(PlaneErr::NoUpm));
    }

    #[test]
    fn plane_masks_follow_linux_possible_crtcs() {
        // overlay / cursor planes of CRTC index n are possible on that CRTC only
        assert_eq!(plane_possible_crtcs(0), 0b001);
        assert_eq!(plane_possible_crtcs(1), 0b010);
    }
}

// ---- overlay zpos: a plane's stacking order is changeable (lane piplanes2) ----

#[cfg(test)]
mod zpos_order {
    use crate::fx16::Fx16;
    use crate::plane::*;
    use crate::regs::*;

    fn fb() -> Fb { Fb { phys: 0x1_2000_0000, pitch: 64 * 4, w: 64, h: 64, argb: true, yuv: None } }
    fn req(x: i32) -> Req { Req { fb: fb(), src: [Fx16::ZERO, Fx16::ZERO, Fx16::px(64), Fx16::px(64)], x, y: 0, w: 64, h: 64, alpha: 0xffff, blend: 0, ..Default::default() } }
    const PRIM: [u32; WORDS] = [CTL0_VALID | CTL0_UNITY | ((WORDS as u32) << CTL0_NEXT_SHIFT), 0, 0, 0, 0, 0, 0, 0];

    #[test]
    fn default_zpos_is_overlay_index_and_cursor_on_top() {
        assert_eq!(SlotSet::new().zpos, [1, 2, CURSOR_ZPOS]);
        assert_eq!(stack_order(&[1, 2, CURSOR_ZPOS]), [0, 1, CURSOR]);
    }

    #[test]
    fn higher_zpos_is_later_in_the_list_ties_by_index_cursor_always_last() {
        assert_eq!(stack_order(&[2, 1, 0]), [1, 0, CURSOR]);
        assert_eq!(stack_order(&[5, 5, 0]), [0, 1, CURSOR]);
        assert_eq!(stack_order(&[0, 255, 0]), [0, 1, CURSOR]);
    }

    #[test]
    fn compose_follows_zpos_and_offs_stay_per_slot() {
        let mut upm = UpmAlloc::new();
        let mut s = SlotSet::new();
        s.req[0] = Some(req(1));
        s.req[1] = Some(req(2));
        s.req[CURSOR] = Some(req(3));
        s.zpos = [2, 1, CURSOR_ZPOS];
        let mut nop = |_: u32, _: u32| {};
        let c = s.compose(&PRIM, 1920, 1080, &mut upm, &mut nop, &mut |_, _| true);
        assert_eq!(c.offs, [Some(16), Some(8), Some(24)]);
        assert_eq!(c.out[16 + 1] & 0x1fff, 1);
        assert_eq!(c.out[8 + 1] & 0x1fff, 2);
        assert_eq!(c.cursor.unwrap().0, 24);
    }
}


#[cfg(test)]
mod mode_knob {
    use crate::edid;

    #[test]
    fn parses_mode_knob() {
        assert_eq!(edid::parse_mode_knob("2560x1440@60"), Some((2560, 1440, Some(60))));
        assert_eq!(edid::parse_mode_knob("3840x2160"), Some((3840, 2160, None)));
        for bad in ["", "1920", "1920x", "x1080", "0x1080", "1920x1080@", "1920x1080@0", "axb", "1920x1080@x"] {
            assert_eq!(edid::parse_mode_knob(bad), None, "{bad}");
        }
    }

    #[test]
    fn forces_preferred_mode() {
        let mut e = edid::fallback(2);
        let n = e.n;
        assert_eq!((e.modes[0].hdisplay, e.modes[0].vdisplay), (1920, 1080));
        let m = edid::force_preferred(&mut e, 1280, 720, Some(60)).expect("720p listed");
        assert_eq!((m.hdisplay, m.vdisplay), (1280, 720));
        assert_eq!((e.modes[0].hdisplay, e.modes[0].vdisplay), (1280, 720));
        assert_eq!(e.preferred, Some(0));
        assert_eq!(e.n, n);
        assert_eq!(e.modes().iter().filter(|x| x.hdisplay == 1920).count(), 1, "nothing lost");
        assert!(edid::force_preferred(&mut e, 2560, 1440, None).is_none());
        assert_eq!((e.modes[0].hdisplay, e.modes[0].vdisplay), (1280, 720), "untouched on miss");
    }
}

// ---- yuv.rs: golden words computed independently from Linux vc6_plane_mode_set / vc4_write_ppf ----
mod yuv_tests {
    use crate::scaler::Axis;
    use crate::yuv::*;

    const Y: u64 = 0x1_2000_0000;

    fn req(fb: Fb, sx: u32, sy: u32, w: u32, h: u32, x: u32, y: u32, enc: Encoding, range: Range) -> Req {
        Req { fb, xs: Axis::unity(sx, w), ys: Axis::unity(sy, h), x, y, flip: [false; 2], alpha: 0xffff, blend: 0, enc, range, plane_end: false }
    }

    fn sand(fmt: Format, param: u32, pitch: u32, w: u32, h: u32, ch: u64) -> Fb {
        Fb { fmt, layout: Layout::Sand128 { param }, phys: [Y, Y + ch], pitch: [pitch, pitch], w, h }
    }

    #[test]
    fn nv12_sand_1920x1080_col1632_src_x100() {
        let fb = sand(Format::Nv12, 1632, 0, 1920, 1080, 1632 * 128 * 15);
        let e = encode(&req(fb, 100, 0, 1820, 1080, 0, 0, Encoding::Bt709, Range::Limited), &Alloc::default()).unwrap();
        assert_eq!(e.as_slice(), &[
            0x531c8009, 0x0, 0x2018fff0, 0x437071b, 0xc0c0c0c0,
            0x1, 0x20000064, 0x380660, 0x1, 0x202fd064, 0x380660,
            0x0, 0x40800070, 0x40800070, 0xc0c0c0c0, 0, 0, 0, 0]);
        assert_eq!(e.ptr0, [5, 8]);
        assert_eq!(e.lbm, 11);
    }

    #[test]
    fn nv12_sand_src_x0_with_allocs() {
        let fb = sand(Format::Nv12, 1632, 0, 1920, 1080, 1632 * 128 * 15);
        let a = Alloc { upm_base: [10, 10], upm_handle: [3, 3], upm_lines: 0, lbm_base: 0x40, kernel: 0x120 };
        let e = encode(&req(fb, 0, 0, 1920, 1080, 0, 0, Encoding::Bt709, Range::Limited), &a).unwrap();
        assert_eq!(e.as_slice(), &[
            0x531c8009, 0x0, 0x2018fff0, 0x437077f, 0xc0c0c0c0,
            0xa0c01, 0x20000000, 0x3b0660, 0xa0c01, 0x202fd000, 0x3b0660,
            0x40, 0x40800070, 0x40800070, 0xc0c0c0c0, 0x120, 0x120, 0x120, 0x120]);
    }

    #[test]
    fn p030_sand_src_x50_offset() {
        // x_off = (50/24)*32 + 50%24 = 66 = 0x42; fetch count = (1000+2+23)/24 = 42
        let fb = sand(Format::P030, 1632, 0, 1920, 1080, 1632 * 128 * 20);
        let a = Alloc { upm_base: [0, 0], upm_handle: [1, 1], ..Alloc::default() };
        let e = encode(&req(fb, 50, 8, 1000, 500, 16, 4, Encoding::Bt2020, Range::Full), &a).unwrap();
        assert_eq!(e.as_slice(), &[
            0x531c8011, 0x40010, 0x2058fff0, 0x1f303e7, 0xc0c0c0c0,
            0x401, 0x20000442, 0x290660, 0x401, 0x203fc242, 0x290660,
            0x0, 0x40800070, 0x40800070, 0xc0c0c0c0, 0, 0, 0, 0]);
    }

    #[test]
    fn nv12_linear_odd_width_and_odd_origin() {
        let fb = Fb { fmt: Format::Nv12, layout: Layout::Linear, phys: [0x3000_0000, 0x3000_0000 + 1280 * 720],
                      pitch: [1280, 1280], w: 1279, h: 719 };
        let e = encode(&req(fb, 3, 5, 1275, 711, 7, 9, Encoding::Bt601, Range::Limited), &Alloc::default()).unwrap();
        // chroma phase for an odd origin is +16 (even: -16 & 0x7f = 0x70)
        assert_eq!(e.as_slice(), &[
            0x530c8009, 0x90007, 0x2008fff0, 0x2c604fa, 0xc0c0c0c0,
            0x0, 0x30001903, 0x500, 0x0, 0x300e1a02, 0x500,
            0x0, 0x40800010, 0x40800010, 0xc0c0c0c0, 0, 0, 0, 0]);
    }

    #[test]
    fn nv12_sand_param0_uses_pitches_odd_size() {
        // src_x 130 -> tile 1 (pitch 1700 * 128), x_off 2; chroma x_off 2; fetch (301+2+31)/32 = 10
        let fb = Fb { fmt: Format::Nv12, layout: Layout::Sand128 { param: 0 }, phys: [0x4000_0000, 0x4000_0000 + 0x10_0000],
                      pitch: [1700, 1700], w: 1000, h: 400 };
        let r = req(fb, 130, 3, 301, 200, 0, 0, Encoding::Bt601, Range::Full);
        let e = encode(&r, &Alloc::default()).unwrap();
        assert_eq!(e.as_slice(), &[
            0x531c8009, 0x0, 0x2038fff0, 0xc7012c, 0xc0c0c0c0,
            0x0, 0x40035382, 0x906a4, 0x0, 0x40135282, 0x906a4,
            0x0, 0x40800070, 0x40800010, 0xc0c0c0c0, 0, 0, 0, 0]);
    }

    #[test]
    fn csc_words_cover_all_modes() {
        let want = [(Encoding::Bt601, Range::Limited, 0), (Encoding::Bt709, Range::Limited, 1), (Encoding::Bt2020, Range::Limited, 2),
                    (Encoding::Bt601, Range::Full, 3), (Encoding::Bt709, Range::Full, 4), (Encoding::Bt2020, Range::Full, 5)];
        for (e, r, v) in want { assert_eq!(csc_word(e, r), (1 << 19) | (v << 20)); }
    }

    #[test]
    fn plane_end_counts_in_next() {
        let fb = sand(Format::Nv12, 1632, 0, 1920, 1080, 1632 * 128 * 15);
        let mut r = req(fb, 0, 0, 1920, 1080, 0, 0, Encoding::Bt709, Range::Limited);
        r.plane_end = true;
        let e = encode(&r, &Alloc::default()).unwrap();
        assert_eq!(e.len, 20);
        assert_eq!(e.words[19], 1 << 31);
        assert_eq!((e.words[0] >> 24) & 0x3f, 20);
    }

    #[test]
    fn refusals() {
        let fb = sand(Format::Nv12, TILE_HEIGHT_MAX + 1, 0, 1920, 1080, 1 << 20);
        assert!(encode(&req(fb, 0, 0, 64, 64, 0, 0, Encoding::Bt601, Range::Limited), &Alloc::default()).is_err());
        let fb = sand(Format::Nv12, 1632, 0, 1920, 1080, 1 << 20);
        assert!(encode(&req(fb, 1900, 0, 64, 64, 0, 0, Encoding::Bt601, Range::Limited), &Alloc::default()).is_err());
        let lin = Fb { fmt: Format::P030, layout: Layout::Linear, phys: [Y, Y + 4096], pitch: [4096, 4096], w: 64, h: 64 };
        assert!(encode(&req(lin, 0, 0, 64, 64, 0, 0, Encoding::Bt601, Range::Limited), &Alloc::default()).is_err());
    }

    #[test]
    fn upm_and_lbm_sizes() {
        let fb = sand(Format::Nv12, 1632, 0, 1920, 1080, 0);
        // stride 1920 -> (1920+62)/32*32 = 1952, x2 lines = 3904 -> 16 units
        assert_eq!(upm_units(&fb, 0, 0), 16);
        let p = sand(Format::P030, 1632, 0, 1920, 1080, 0);
        // stride (1920*4)/3 = 2560 -> 2592 * 2 = 5184 -> 21 units
        assert_eq!(upm_units(&p, 0, 0), 21);
        // __vc6_lbm_size: chroma 960 px * 4 words * 2 components / 64 words per line
        assert_eq!(lbm_lines(1920), 120);
        assert_eq!(lbm_lines(3840), 240);
        assert_eq!(lbm_lines(2), 1);
    }

    #[test]
    fn filter_kernel_words() {
        // vc4_hvs.c mitchell_netravali_1_3_1_3_kernel: 6 packed words, then the first 5 mirrored
        let k = kernel_words();
        assert_eq!(k[0], 0 | (0x1fe << 9) | (0x1fa << 18));
        assert_eq!(k[1], 0x1f8 | (0x1f6 << 9) | (0x1f8 << 18));
        assert_eq!(k[4], 155 | (187 << 9) | (213 << 18));
        assert_eq!(k[5], 227 | (227 << 9));
        for i in 0..5 { assert_eq!(k[10 - i], k[i]); }
    }
}

// ---- YUV overlays in a composed list ----
mod yuv_overlay {
    use crate::fx16::Fx16;
    use crate::plane::*;
    use crate::regs::*;
    use crate::yuv;

    const PRIM: [u32; WORDS] = [CTL0_VALID | CTL0_UNITY | ((WORDS as u32) << CTL0_NEXT_SHIFT), 0, 0, 0, 0, 0, 0, 0];

    fn nv12(w: u32, h: u32) -> Fb {
        let y = yuv::Fb { fmt: yuv::Format::Nv12, layout: yuv::Layout::Sand128 { param: 1632 }, phys: [0x1_2000_0000, 0x1_2002_0000], pitch: [w, w], w, h };
        Fb { phys: y.phys[0], pitch: 0, w, h, argb: false, yuv: Some(y) }
    }
    fn rgb(w: u32, h: u32) -> Fb { Fb { phys: 0x1_3000_0000, pitch: w * 4, w, h, argb: true, yuv: None } }
    fn req(f: Fb, x: i32, y: i32) -> Req {
        Req { fb: f, src: [Fx16::ZERO, Fx16::ZERO, Fx16::px(f.w), Fx16::px(f.h)], x, y, w: f.w, h: f.h, alpha: 0xffff, blend: 0, ..Default::default() }
    }
    fn mem() -> UpmAlloc { let mut a = UpmAlloc::new(); a.kernel = Some(0x810); a }
    fn scaling() -> UpmAlloc { let mut a = mem(); a.scale = true; a }

    #[test]
    fn a_yuv_overlay_sits_between_primary_and_cursor() {
        let (mut m, mut s) = (mem(), SlotSet::new());
        s.req[0] = Some(req(nv12(1920, 1080), 0, 0));
        s.req[CURSOR] = Some(req(rgb(64, 64), 5, 6));
        assert!(s.check(0, &s.req[0].unwrap(), 1920, 1080, &m).is_ok());
        assert_eq!((m.used_units(), m.used_lbm()), (0, 0), "a check allocates nothing");
        let c = s.compose(&PRIM, 1920, 1080, &mut m, &mut |_, _| panic!("nothing to retire"), &mut |_, _| true);
        assert!(!c.no_mem);
        assert_eq!(c.offs, [Some(8), None, Some(27)]);
        assert_eq!((c.len, c.cursor.unwrap().0), (8 + 19 + 8 + 1, 27));
        assert_eq!((c.out[8] >> 24) & 0x3f, 19);
        assert_eq!(c.out[c.len - 1], CTL0_END);
        // two UPM blocks with different handles, the kernel offset in the last four words
        let (y, uv) = (c.out[8 + 5], c.out[8 + 8]);
        assert_ne!(y & PTR0_UPM_HANDLE_MASK, uv & PTR0_UPM_HANDLE_MASK);
        assert_ne!(y & PTR0_UPM_BASE_MASK, uv & PTR0_UPM_BASE_MASK);
        assert_eq!(&c.out[23..27], &[0x810; 4]);
        assert_eq!(m.used_lbm(), 120);
        assert_eq!(our_list_len(&c.out[..c.len]), Some(c.len));
    }

    #[test]
    fn hiding_or_switching_to_rgb_returns_every_block() {
        let (mut m, mut s) = (mem(), SlotSet::new());
        let mut gone = Vec::new();
        s.req[0] = Some(req(nv12(1280, 720), 0, 0));
        s.compose(&PRIM, 1920, 1080, &mut m, &mut |b, h| gone.push((b, h)), &mut |_, _| true);
        assert_eq!(s.blocks().count(), 3);
        s.req[0] = Some(req(rgb(256, 256), 0, 0));
        s.compose(&PRIM, 1920, 1080, &mut m, &mut |b, h| gone.push((b, h)), &mut |_, _| true);
        assert_eq!((gone.len(), s.blocks().count()), (2, 1));
        s.hide(0, &mut |b, h| gone.push((b, h)));
        for (b, h) in gone { m.free(b, h); }
        assert_eq!((m.used_units(), m.used_lbm(), s.blocks().count()), (0, 0, 0));
    }

    #[test]
    fn a_commit_s_planes_wait_for_its_list() {
        let (mut m, mut s) = (mem(), SlotSet::new());
        let (old, new) = (req(rgb(256, 256), 10, 10), req(rgb(320, 200), 40, 50));
        s.req[0] = Some(old);
        s.obj[0] = 7;
        s.req[CURSOR] = Some(req(rgb(64, 64), 5, 6));
        let mut st = Staged::new();
        assert!(st.is_empty());
        st.set(0, Some((8, new)), Some(2));
        st.set(1, None, Some(1));
        assert!(!st.is_empty());
        // A list written meanwhile (a cursor image) still has the old overlay.
        let c = s.compose(&PRIM, 1920, 1080, &mut m, &mut |_, _| {}, &mut |_, _| true);
        assert_eq!(c.ov[0], 7);
        let (before, changed) = s.apply(&st, &mut |_, _| panic!("nothing to free"));
        assert!(changed);
        let c = s.compose(&PRIM, 1920, 1080, &mut m, &mut |_, _| {}, &mut |_, _| true);
        assert_eq!((c.ov[0], s.req[0], &s.zpos[..2]), (8, Some(new), &[2u32, 1][..]));
        // The list could not be written: the overlays as before, the cursor untouched.
        s.req[CURSOR] = None;
        s.undo(&before);
        assert_eq!((s.req[0], s.obj[0], s.zpos, s.req[CURSOR]), (Some(old), 7, [1, 2, CURSOR_ZPOS], None));
    }

    #[test]
    fn staging_what_is_already_so_changes_no_picture() {
        let (mut m, mut s) = (mem(), SlotSet::new());
        let mut st = Staged::new();
        st.set(0, None, Some(1));
        assert!(!s.apply(&st, &mut |_, _| ()).1);
        // Hiding a visible plane frees its blocks; undone, the next list obtains them again.
        s.req[1] = Some(req(nv12(1280, 720), 0, 0));
        s.compose(&PRIM, 1920, 1080, &mut m, &mut |_, _| (), &mut |_, _| true);
        let mut st = Staged::new();
        st.set(1, None, None);
        let mut gone = Vec::new();
        let (before, changed) = s.apply(&st, &mut |b, h| gone.push((b, h)));
        assert!(changed && gone.len() == 3 && s.blocks().count() == 0);
        s.undo(&before);
        for (b, h) in gone { m.free(b, h); }
        let c = s.compose(&PRIM, 1920, 1080, &mut m, &mut |_, _| (), &mut |_, _| true);
        assert!(!c.no_mem && c.offs[1].is_some() && s.blocks().count() == 3);
    }

    #[test]
    fn refused_without_a_kernel_scaled_or_out_of_line_buffers() {
        let s = SlotSet::new();
        let r = req(nv12(1920, 1080), 0, 0);
        assert_eq!(s.check(0, &r, 1920, 1080, &UpmAlloc::new()), Err(PlaneErr::NoLbm));
        assert!(s.check(CURSOR, &r, 1920, 1080, &mem()).is_err());
        let mut z = r;
        z.w = 960;
        assert_eq!(s.check(0, &z, 1920, 1080, &mem()), Err(PlaneErr::Scaled));
        let mut m = mem();
        assert!(m.alloc_lbm(LBM_LINES - 119).is_some());
        assert_eq!(s.check(0, &r, 1920, 1080, &m), Err(PlaneErr::NoLbm));
        let mut s2 = SlotSet::new();
        s2.req[1] = Some(r);
        let c = s2.compose(&PRIM, 1920, 1080, &mut m, &mut |_, _| {}, &mut |_, _| panic!("no reference on a plane left out"));
        assert!(c.no_mem && c.len == WORDS + 1);
    }

    #[test]
    fn two_yuv_overlays_and_the_cursor_fit_the_longest_list() {
        let (mut m, mut s) = (mem(), SlotSet::new());
        s.req = [Some(req(nv12(640, 480), 0, 0)), Some(req(nv12(640, 480), 700, 0)), Some(req(rgb(64, 64), 0, 0))];
        let c = s.compose(&PRIM, 1920, 1080, &mut m, &mut |_, _| {}, &mut |_, _| true);
        assert_eq!(c.len, WORDS + 2 * yuv::BODY_WORDS + WORDS + 1);
        assert!(c.len <= LIST_MAX);
        assert_eq!(our_list_len(&c.out), Some(c.len));
    }

    #[test]
    fn two_scaled_yuv_overlays_make_the_longest_list() {
        let (mut m, mut s) = (scaling(), SlotSet::new());
        // Luma shrunk with the trapezoidal filter both ways, CbCr with one filter of each kind.
        let r = Req { w: 960, h: 300, ..req(nv12(1920, 1080), 0, 0) };
        s.req = [Some(r), Some(Req { y: 400, ..r }), Some(req(rgb(64, 64), 0, 0))];
        assert!(s.check(0, &r, 1920, 1080, &m).is_ok());
        let c = s.compose(&PRIM, 1920, 1080, &mut m, &mut |_, _| {}, &mut |_, _| true);
        assert!(!c.no_mem);
        assert_eq!(c.len, LIST_MAX);
        assert_eq!(our_list_len(&c.out), Some(LIST_MAX));
    }

    #[test]
    fn a_plane_partly_off_the_left_edge_starts_inside_the_buffer() {
        let r = req(nv12(1920, 1080), -130, -10);
        let p = place(&r, 1920, 1080).unwrap().unwrap();
        assert_eq!((p.x, p.y, p.w, p.h, p.src_x, p.src_y), (0, 0, 1790, 1070, 130, 10));
    }
}

// ---- scaled and mirrored overlays: filter words computed independently from Linux vc4_write_ppf / vc4_write_tpz ----
mod scaled_overlay {
    use crate::fx16::Fx16;
    use crate::plane::*;
    use crate::regs::*;
    use crate::scaler::{self, Axis, Mode};
    use crate::yuv;

    const PRIM: [u32; WORDS] = [CTL0_VALID | CTL0_UNITY | ((WORDS as u32) << CTL0_NEXT_SHIFT), 0, 0, 0, 0, 0, 0, 0];
    const P: u64 = 0x1_3000_0000;
    const CTX: u32 = 0xc0c0_c0c0;

    fn rgb(w: u32, h: u32) -> Fb { Fb { phys: P, pitch: w * 4, w, h, argb: true, yuv: None } }
    fn nv12(w: u32, h: u32) -> Fb {
        let y = yuv::Fb { fmt: yuv::Format::Nv12, layout: yuv::Layout::Linear, phys: [P, P + (w * h) as u64], pitch: [w, w], w, h };
        Fb { phys: P, pitch: 0, w, h, argb: false, yuv: Some(y) }
    }
    fn req(fb: Fb, x: i32, y: i32, w: u32, h: u32) -> Req {
        Req { fb, src: [Fx16::ZERO, Fx16::ZERO, Fx16::px(fb.w), Fx16::px(fb.h)], x, y, w, h, alpha: 0xffff, ..Default::default() }
    }
    fn mem() -> UpmAlloc { let mut a = UpmAlloc::new(); a.kernel = Some(0x810); a.scale = true; a }
    /// The words of overlay 0 showing `r` alone.
    fn entry(r: Req) -> Vec<u32> {
        let (mut m, mut s) = (mem(), SlotSet::new());
        s.req[0] = Some(r);
        s.check(0, &r, 1920, 1080, &m).unwrap();
        let c = s.compose(&PRIM, 1920, 1080, &mut m, &mut |_, _| {}, &mut |_, _| true);
        assert!(!c.no_mem);
        assert_eq!(our_list_len(&c.out[..c.len]), Some(c.len), "the next kernel knows the list as ours");
        let e = c.out[WORDS..c.len - 1].to_vec();
        assert_eq!((e[0] >> 24 & 0x3f) as usize, e.len());
        e
    }

    #[test]
    fn rgb_enlarged_goes_through_the_ppf() {
        let e = entry(req(rgb(400, 300), 100, 50, 800, 600));
        assert_eq!(e[0] & (CTL0_UNITY | 0x7e0), 0, "both scalers PPF both ways");
        assert_eq!(e[3], (599 << 16) | 799, "size on screen");
        assert_eq!(e[4], (299 << 16) | 399, "size of the source");
        assert_eq!(e[5], POS3_CONTEXT);
        assert_eq!(e[7], P as u32);
        assert_eq!(&e[9..], &[0, 0x40800060, 0x40800060, CTX, 0x810, 0x810, 0x810, 0x810]);
    }

    #[test]
    fn rgb_shrunk_goes_through_the_tpz_without_kernel_words() {
        let e = entry(req(rgb(400, 300), 0, 0, 100, 75));
        assert_eq!((e[0] >> 5 & 7, e[0] >> 8 & 7), (3, 3));
        assert_eq!(&e[9..], &[0, 0x4000000, 0x3fff, 0x4000000, 0x3fff, CTX]);
        // only one way: the other has no words
        let e = entry(req(rgb(1920, 1080), 0, 0, 1920, 540));
        assert_eq!((e[0] >> 5 & 7, e[0] >> 8 & 7), (6, 6));
        assert_eq!(&e[9..], &[0, 0x2000000, 0x7fff, CTX]);
        // only the width: no line buffer either
        let e = entry(req(rgb(400, 300), 0, 0, 800, 300));
        assert_eq!((e[0] >> 5 & 7, e.len()), (4, 9 + 1 + 4));
    }

    #[test]
    fn yuv_scales_both_channels_chroma_first() {
        let e = entry(req(nv12(1280, 720), 0, 0, 1920, 1080));
        assert_eq!(e[0] & (CTL0_UNITY | 0x7e0), 0);
        assert_eq!((e[3], e[4]), ((1079 << 16) | 1919, (719 << 16) | 1279));
        assert_eq!(&e[13..], &[0x40555570, 0x40555570, CTX, 0x40aaaa60, 0x40aaaa60, CTX, 0x810, 0x810, 0x810, 0x810]);
        let e = entry(req(nv12(3840, 2160), 0, 0, 1280, 1080));
        assert_eq!((e[0] >> 5 & 7, e[0] >> 8 & 7), (0, 3));
        assert_eq!(&e[13..], &[0x41800070, 0x41000070, CTX, 0x3000000, 0x5555, 0x2000000, 0x7fff, CTX, 0x810, 0x810, 0x810, 0x810]);
    }

    #[test]
    fn a_mirrored_plane_keeps_its_size_and_starts_with_the_last_line() {
        let mut r = req(rgb(64, 32), 10, 20, 64, 32);
        r.flip = [true, true];
        let e = entry(r);
        assert_eq!(e.len(), WORDS);
        assert_eq!(e[1], (20 << 16) | POS0_HFLIP | 10);
        assert_eq!(e[5] & PTR0_VFLIP, PTR0_VFLIP);
        assert_eq!(e[6], P as u32 + 31 * 256);
        let mut y = req(nv12(1280, 720), 0, 0, 1280, 720);
        y.flip = [false, true];
        let e = entry(y);
        assert_eq!((e[5] & PTR0_VFLIP, e[8] & PTR0_VFLIP), (PTR0_VFLIP, PTR0_VFLIP));
        assert_eq!((e[6], e[9]), (P as u32 + 719 * 1280, P as u32 + 1280 * 720 + 359 * 1280));
    }

    #[test]
    fn colour_space_reaches_the_entry() {
        let mut r = req(nv12(1280, 720), 0, 0, 1280, 720);
        assert_eq!(entry(r)[2] >> 19 & 0xf, 1 | 1 << 1, "BT.709 limited unless asked otherwise");
        (r.enc, r.range) = (yuv::Encoding::Bt2020, yuv::Range::Full);
        assert_eq!(entry(r)[2] >> 19 & 0xf, 1 | 5 << 1);
        assert_eq!((yuv::Encoding::from_drm(3), yuv::Range::from_drm(2)), (None, None));
    }

    #[test]
    fn clipping_cuts_the_source_in_proportion() {
        // 100 source pixels on 200, 50 of them left of the screen
        assert_eq!(scaler::clip(0, 100 << 16, -50, 200, 1920, false), Some((25 << 16, 75 << 16, 0, 150)));
        // mirrored, the left of the screen shows the end of the source
        assert_eq!(scaler::clip(0, 100 << 16, -50, 200, 1920, true), Some((0, 75 << 16, 0, 150)));
        assert_eq!(scaler::clip(0, 100 << 16, 1820, 200, 1920, false), Some((0, 50 << 16, 1820, 100)));
        assert_eq!(scaler::clip(0, 100 << 16, 1820, 200, 1920, true), Some((50 << 16, 50 << 16, 1820, 100)));
        assert_eq!(scaler::clip(0, 100 << 16, 1920, 200, 1920, false), None);
        assert_eq!(scaler::clip(0, 100 << 16, i32::MIN, u32::MAX, 1920, false).map(|c| (c.2, c.3)), Some((0, 1920)));
        assert_eq!(scaler::clip(0, 100 << 16, 0, 0, 1920, false), None);
        // enlarging stays enlarging, shrinking stays shrinking
        for cut in 1..300 {
            let (_, n, _, d) = scaler::clip(0, 299 << 16, -cut, 300, 1920, false).unwrap();
            assert!(n <= d << 16);
            let Some((_, n, _, d)) = scaler::clip(0, 301 << 16, -cut, 300, 1920, false) else { unreachable!() };
            assert!(n >= d << 16);
            if cut == 299 { break; }
        }
    }

    #[test]
    fn fractions_count_for_a_filter_only_and_never_leave_the_buffer() {
        let half = 0x8000;
        let a = Axis::new((10 << 16) | half, 20 << 16, 40).unwrap();
        assert_eq!((a.first(), a.pixels(), a.mode()), (10, 21, Mode::Ppf));
        let a = Axis::new((10 << 16) | half, (20 << 16) | half, 20).unwrap();
        assert_eq!((a.first(), a.pixels(), a.mode()), (10, 20, Mode::None));
        // up to the last pixel of a 64-pixel buffer, in every position and size
        for (pos, len) in (0..64u32 << 16).step_by(0x3331).flat_map(|p| [half, 1 << 16, 0x3_4000].map(|l| (p, l))) {
            if pos + len > 64 << 16 { continue; }
            for dst in [1, 2, 3, 7, 100] {
                let a = Axis::new(pos, len, dst).unwrap();
                assert!(a.pixels() >= 1 && a.first() + a.pixels() <= 64, "{pos:#x} {len:#x} {dst}");
            }
        }
        // more than the shrinking register can say
        assert!(Axis::new(0, 4096 << 16, 64).is_none() && Axis::new(0, 0, 64).is_none());
    }

    #[test]
    fn line_buffers_come_and_go_with_vertical_scaling() {
        let (mut m, mut s) = (mem(), SlotSet::new());
        let mut gone = Vec::new();
        let unity = req(rgb(400, 300), 0, 0, 400, 300);
        let mut show = |s: &mut SlotSet, r: Req, m: &mut UpmAlloc| {
            s.req[0] = Some(r);
            assert!(!s.compose(&PRIM, 1920, 1080, m, &mut |b, h| gone.push((b, h)), &mut |_, _| true).no_mem);
            for (b, h) in gone.drain(..) { m.free(b, h); }
        };
        show(&mut s, unity, &mut m);
        assert_eq!(m.used_lbm(), 0);
        // 400 pixels x 4 words x 4 components / 128
        show(&mut s, Req { w: 800, h: 600, ..unity }, &mut m);
        assert_eq!(m.used_lbm(), 50);
        show(&mut s, Req { w: 800, ..unity }, &mut m);
        assert_eq!(m.used_lbm(), 0);
        // two 2560-pixel planes fit, a third does not
        let wide = req(rgb(2560, 1080), 0, 0, 2560, 1200);
        assert!(s.check(1, &wide, 2560, 1440, &m).is_ok());
        assert!(m.alloc_lbm(LBM_LINES - 319).is_some());
        assert_eq!(s.check(1, &wide, 2560, 1440, &m), Err(PlaneErr::NoLbm));
    }

    #[test]
    fn off_without_the_option_and_never_for_the_cursor() {
        let s = SlotSet::new();
        let r = req(rgb(400, 300), 0, 0, 800, 600);
        let mut m = mem();
        assert_eq!(s.check(CURSOR, &r, 1920, 1080, &m), Err(PlaneErr::Scaled));
        m.scale = false;
        assert_eq!(s.check(0, &r, 1920, 1080, &m), Err(PlaneErr::Scaled));
        let flipped = Req { flip: [true, false], ..req(rgb(64, 64), 0, 0, 64, 64) };
        assert_eq!(s.check(0, &flipped, 1920, 1080, &m), Err(PlaneErr::Scaled));
    }
}

#[test]
fn planetest_picture_colours_and_layout() {
    use crate::pattern::*;
    // BT.709 limited range, the values of the standard's colour bars.
    assert_eq!(ycbcr709(0xffffff), (235, 128, 128));
    assert_eq!(ycbcr709(0x000000), (16, 128, 128));
    assert_eq!(ycbcr709(0xff0000), (63, 102, 240));
    assert_eq!(ycbcr709(0x00ff00), (173, 42, 26));
    assert_eq!(ycbcr709(0x0000ff), (32, 240, 118));
    // Bars on top, the grey ramp below, and a mark that no mirroring leaves in place.
    assert_eq!(rgb(5 * W / 8 + 4, 100), 0xff0000);
    assert_eq!(rgb(0, H - 1), 0);
    assert_eq!(rgb(W - 1, H - 1), 0xffffff);
    assert_eq!(rgb(14, 20), 0);
    assert_eq!(rgb(W - 1 - 14, 20), 0x000000); // the black bar
    assert_eq!(rgb(14, H - 1 - 20), 0x000000); // the dark end of the ramp
    assert_eq!(rgb(40, 40), 0xffffff);
    // NV12: luma per pixel, one Cb, Cr pair per 2x2 block.
    let x = 5 * W / 8 + 4;
    assert_eq!(nv12((100 * W + x) as usize), 63);
    let c = (W * H + 50 * W + x) as usize;
    assert_eq!((nv12(c), nv12(c + 1)), (102, 240));
    assert_eq!(NV12_BYTES, (W * H + W * H / 2) as usize);
}
