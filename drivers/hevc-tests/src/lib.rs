//! Host tests for the HEVC phase-1 command builder; the `rpi_hevc` files are included verbatim.
extern crate alloc;

#[path = "../../src/rpi_hevc/regs.rs"]
pub mod regs;
#[path = "../../src/rpi_hevc/sand.rs"]
pub mod sand;
#[path = "../../src/rpi_hevc/sand30.rs"]
pub mod sand30;
#[path = "../../src/rpi_hevc/sizing.rs"]
pub mod sizing;
#[path = "../../src/rpi_hevc/job.rs"]
pub mod job;
#[path = "../../src/rpi_hevc/ctrl.rs"]
pub mod ctrl;
#[cfg(test)]
mod ctrl_tests;

#[path = "../../src/rpi_hevc/front.rs"]
pub mod front;

/// What `dma_shutdown.rs` needs of the driver crate.
pub mod pci { pub fn serial_debug(_: &str) {} }
#[path = "../../src/dma_shutdown.rs"]
pub mod dma_shutdown;

#[cfg(test)]
mod front_ts_tests;
#[cfg(test)]
mod sand30_tests;

#[cfg(test)]
mod tests {
    use super::job::*;
    use super::sizing::{pu_coeff_sizes, round_up_size};
    use super::regs::*;

    #[test]
    fn the_self_test_goes_on_only_after_a_late_end() {
        use super::sizing::test_goes_on;
        assert!(test_goes_on(0, false) && test_goes_on(1, true));
        assert!(!test_goes_on(1, false));
    }

    #[test]
    fn frame_memory_is_counted_in_blocks_and_limited() {
        use super::sizing::{block_bytes, frame_limit, sand_frame_bytes, GUARD_MIN};
        assert_eq!(block_bytes(sand_frame_bytes(1920, 1080)), 4 << 20);
        assert_eq!(block_bytes(sand_frame_bytes(3840, 2160)), 16 << 20);
        assert_eq!(block_bytes((4 << 20) - GUARD_MIN), 4 << 20);
        assert_eq!(block_bytes((4 << 20) - GUARD_MIN + 1), 8 << 20);
        assert_eq!((frame_limit(2 << 30), frame_limit(4 << 30), frame_limit(16 << 30)), (512 << 20, 1 << 30, 1 << 30));
        // One stream of the largest usual picture always fits, with all its 17 frames.
        assert!(17 * block_bytes(sand_frame_bytes(3840, 2160)) <= frame_limit(2 << 30));
    }

    #[test]
    fn direct_capture_needs_reach_alignment_and_a_guard() {
        use super::sizing::{direct_guard, sand_frame_bytes, GUARD_MAX, GUARD_MIN};
        const LIM: usize = 1 << 32;
        let fb = sand_frame_bytes(1920, 1080);
        // 1080p in a 4 MiB block: room for the largest guard
        assert_eq!(direct_guard(0x4000_0000, 4 << 20, fb, LIM), Some(GUARD_MAX));
        assert_eq!(direct_guard(0x4000_0000, fb + GUARD_MIN, fb, LIM), Some(GUARD_MIN));
        assert_eq!(direct_guard(0x4000_0000, fb + GUARD_MIN - 1, fb, LIM), None);
        assert_eq!(direct_guard(0x4000_0000, fb - 1, fb, LIM), None);
        // the last block below 4 GiB, then the first one the core cannot reach
        assert_eq!(direct_guard(LIM - (4 << 20), 4 << 20, fb, LIM), Some(GUARD_MAX));
        assert_eq!(direct_guard(LIM, 4 << 20, fb, LIM), None);
        assert_eq!(direct_guard(LIM - 4096, 4 << 20, fb, LIM), None);
        assert_eq!(direct_guard(0, 4 << 20, fb, LIM), None);
        assert_eq!(direct_guard(0x4000_0040, 4 << 20, fb, LIM), None);
        assert_eq!(direct_guard(usize::MAX & !4095, 4 << 20, fb, LIM), None);
    }

    fn sps(w: u32, h: u32) -> Sps {
        Sps { chroma_format_idc: 1, width: w, height: h, log2_min_cb_minus3: 0, log2_diff_max_min_cb: 3,
              log2_min_tb_minus2: 0, log2_diff_max_min_tb: 3, max_th_depth_inter: 2, max_th_depth_intra: 2,
              pcm_bit_depth_luma_minus1: 7, pcm_bit_depth_chroma_minus1: 7, log2_min_pcm_cb_minus3: 0, ..Default::default() }
    }
    fn pps(cw: u32, ch: u32) -> Pps {
        let (c, r) = single_tile(cw, ch);
        Pps { col_bd: c, row_bd: r, ..Default::default() }
    }
    fn islice() -> Slice {
        Slice { slice_type: SLICE_I, data_byte_offset: 10, bit_size: 800, ..Default::default() }
    }

    #[test]
    fn round_up_sizes() {
        assert_eq!(round_up_size(1), 768);
        assert_eq!(round_up_size(1000), 1536);
        assert_eq!(round_up_size(3 << 20), 6 << 20);
        let (pu, co) = pu_coeff_sizes(1920, 1080);
        assert!(pu >= 1920 * 1080 / 4 && co >= 1920 * 1080);
    }

    #[test]
    fn intra_single_slice_stream() {
        let p = build_plan(&sps(208, 120), &pps(4, 2), &[], None, &[islice()], &[0x1000], 19, 1).unwrap();
        assert_eq!(p.ctb_height, 2);
        assert_eq!(p.framesize, (120 << 16) | 208);
        assert_eq!(p.config2 & 0xff, 8 | (8 << 4));
        assert_eq!((p.config2 >> 10) & 7, 6);
        let c = &p.cmds;
        assert_eq!(c[0], RpiCmd { addr: RPI_BFBASE, data: 0x1000 / 64 + 0 });
        // bitstream length excludes the slice header bytes
        assert_eq!(c[1], RpiCmd { addr: RPI_BFNUM, data: 100 - 10 });
        // probability table: 39 words at 0x1000.., then PROB_BACKUP
        assert!(c.iter().any(|x| x.addr == 0x1000));
        assert!(c.iter().any(|x| x.addr == RPI_TRANSFER && x.data == PROB_BACKUP));
        // last command: end of picture status
        let last = c.last().unwrap();
        assert_eq!(*last, RpiCmd { addr: RPI_STATUS, data: 1 | (3 << 5) | (1 << 18) });
        // the control write (CTB 0,0) is present
        assert!(c.iter().any(|x| x.addr == RPI_CONTROL && x.data == 0));
    }

    #[test]
    fn prob_values_in_range() {
        let p = build_plan(&sps(64, 64), &pps(1, 1), &[], None, &[islice()], &[0], 19, 1).unwrap();
        for c in p.cmds.iter().filter(|c| (0x1000..0x1000 + 160).contains(&c.addr)) {
            for b in c.data.to_le_bytes() { assert!(b <= 125, "{b}"); }
        }
        assert_eq!(p.cmds.iter().filter(|c| (0x1000..0x1000 + 160).contains(&c.addr)).count(), 39);
    }

    #[test]
    fn p_slice_refs_and_collocated() {
        let mut s = islice();
        s.slice_type = SLICE_P;
        s.num_ref_idx_active_minus1 = [1, 0];
        s.ref_idx[0][0] = 2;
        s.ref_idx[0][1] = 5;
        s.poc = 8;
        s.temporal_mvp = true;
        let mut sp = sps(64, 64);
        sp.temporal_mvp = true;
        let dpb: Vec<DpbEntry> = (0..8).map(|i| DpbEntry { poc: i, long_term: false }).collect();
        let p = build_plan(&sp, &pps(1, 1), &dpb, None, &[s], &[0], 1, 1).unwrap();
        assert_eq!(p.dpbno_col, Some(2));
        assert!(p.mk_aux && p.use_aux);
        // slice command list: count + slice index, then message words at 0x4000
        let n = p.cmds.iter().find(|c| c.addr == RPI_SLICECMDS).unwrap().data & 0xff;
        assert_eq!(n as usize, p.cmds.iter().filter(|c| (0x4000..0x4400).contains(&c.addr)).count());
        assert_eq!(p.currpoc, 8);
    }

    #[test]
    fn wpp_and_tiles_emit_end_status() {
        let mut pp = pps(4, 3);
        pp.entropy_coding_sync = true;
        let p = build_plan(&sps(256, 192), &pp, &[], None, &[islice()], &[0], 19, 1).unwrap();
        let last = p.cmds.last().unwrap();
        assert_eq!(last.addr, RPI_STATUS);
        assert_eq!(last.data, 1 | (3 << 5) | (2 << 18));
        let pauses = p.cmds.iter().filter(|c| c.addr == RPI_STATUS && c.data & 0x3f == 0x25).count();
        assert_eq!(pauses, 3);
        // two tile columns
        let mut pt = pps(4, 3);
        pt.col_bd = vec![0, 2, 4];
        let p = build_plan(&sps(256, 192), &pt, &[], None, &[islice()], &[0], 19, 1).unwrap();
        assert_eq!(p.cmds.iter().filter(|c| c.addr == RPI_TILESTART).count(), 2);
    }

    #[test]
    fn rejects_bad_input() {
        assert_eq!(build_plan(&sps(64, 64), &pps(1, 1), &[], None, &[], &[], 19, 1).unwrap_err(), JobError::BadParam);
        let mut s = sps(64, 64);
        s.bit_depth_luma_minus8 = 4;
        s.bit_depth_chroma_minus8 = 4;
        assert_eq!(build_plan(&s, &pps(1, 1), &[], None, &[islice()], &[0], 19, 1).unwrap_err(), JobError::Unsupported);
        // tile table not matching the picture
        assert_eq!(build_plan(&sps(64, 64), &pps(2, 2), &[], None, &[islice()], &[0], 19, 1).unwrap_err(), JobError::BadParam);
        // data offset beyond the slice
        let mut sl = islice();
        sl.data_byte_offset = 200;
        assert_eq!(build_plan(&sps(64, 64), &pps(1, 1), &[], None, &[sl], &[0], 19, 1).unwrap_err(), JobError::BadParam);
    }

    fn plan1(sp: &Sps, pp: &Pps, s: &[Slice]) -> Result<Plan, JobError> {
        let dpb = [DpbEntry::default(); 16];
        build_plan(sp, pp, &dpb, None, s, &vec![0; s.len()], 1, 1)
    }
    fn pslice() -> Slice { Slice { slice_type: SLICE_P, ..islice() } }

    /// Each case changes one field of a valid picture; the limit itself passes, the next value does not.
    #[test]
    fn parameter_ranges() {
        let bad = Err(JobError::BadParam);
        let run = |f: &dyn Fn(&mut Sps, &mut Pps, &mut Slice)| {
            let (mut sp, mut pp, mut s) = (sps(256, 192), pps(4, 3), pslice());
            f(&mut sp, &mut pp, &mut s);
            plan1(&sp, &pp, &[s]).map(|_| ())
        };
        assert_eq!(run(&|_, _, _| ()), Ok(()));
        // SPS
        assert_eq!(run(&|s, _, _| s.width = 252), bad);
        assert_eq!(run(&|s, _, _| s.log2_min_tb_minus2 = 1), bad);
        assert_eq!(run(&|s, _, _| s.log2_diff_max_min_tb = 4), bad);
        assert_eq!(run(&|s, _, _| s.max_th_depth_inter = 4), Ok(()));
        assert_eq!(run(&|s, _, _| s.max_th_depth_inter = 5), bad);
        assert_eq!(run(&|s, _, _| s.max_th_depth_intra = 5), bad);
        assert_eq!(run(&|s, _, _| s.separate_colour_plane = true), Err(JobError::Unsupported));
        assert_eq!(run(&|s, _, _| { s.pcm = true; s.log2_diff_max_min_pcm_cb = 2 }), Ok(()));
        assert_eq!(run(&|s, _, _| { s.pcm = true; s.log2_diff_max_min_pcm_cb = 3 }), bad);
        assert_eq!(run(&|s, _, _| { s.pcm = true; s.pcm_bit_depth_luma_minus1 = 8 }), bad);
        // PPS
        assert_eq!(run(&|_, p, _| p.diff_cu_qp_delta_depth = 3), Ok(()));
        assert_eq!(run(&|_, p, _| p.diff_cu_qp_delta_depth = 4), bad);
        assert_eq!(run(&|_, p, _| p.cb_qp_offset = 13), bad);
        assert_eq!(run(&|_, p, _| p.log2_parallel_merge_level_minus2 = 5), bad);
        assert_eq!(run(&|_, p, _| p.col_bd = vec![0, 1, 4]), Ok(()));
        assert_eq!(run(&|_, p, _| p.col_bd = vec![0, 9, 4]), bad);
        assert_eq!(run(&|_, p, _| p.row_bd = vec![0, 2, 2, 3]), bad);
        assert_eq!(run(&|_, p, _| { p.col_bd = vec![0, 1, 4]; p.entropy_coding_sync = true }), Err(JobError::Unsupported));
        // Slice
        assert_eq!(run(&|_, _, s| s.slice_type = 3), bad);
        assert_eq!(run(&|_, _, s| s.qp_delta = 25), Ok(()));
        assert_eq!(run(&|_, _, s| s.qp_delta = 26), bad);
        assert_eq!(run(&|_, _, s| s.qp_delta = -26), Ok(()));
        assert_eq!(run(&|_, _, s| s.qp_delta = -27), bad);
        assert_eq!(run(&|_, _, s| s.cr_qp_offset = -13), bad);
        assert_eq!(run(&|_, p, s| { p.cb_qp_offset = 6; s.cb_qp_offset = 6 }), Ok(()));
        assert_eq!(run(&|_, p, s| { p.cb_qp_offset = 6; s.cb_qp_offset = 7 }), bad);
        assert_eq!(run(&|_, p, s| { p.cr_qp_offset = -12; s.cr_qp_offset = -1 }), bad);
        assert_eq!(run(&|_, p, s| { p.cr_qp_offset = -12; s.cr_qp_offset = 12 }), Ok(()));
        assert_eq!(run(&|_, _, s| s.tc_offset_div2 = 7), bad);
        assert_eq!(run(&|_, _, s| s.num_ref_idx_active_minus1[0] = 14), Ok(()));
        assert_eq!(run(&|_, _, s| s.num_ref_idx_active_minus1[0] = 15), bad);
        assert_eq!(run(&|_, _, s| s.five_minus_max_num_merge_cand = 5), bad);
        assert_eq!(run(&|_, _, s| s.dependent = true), bad);
    }

    #[test]
    fn weight_denominators() {
        let run = |luma: u32, delta: i32, weighted: bool| {
            let mut pp = pps(1, 1);
            pp.weighted_pred = weighted;
            let mut s = pslice();
            s.weights.luma_log2_denom = luma;
            s.weights.delta_chroma_log2_denom = delta;
            plan1(&sps(64, 64), &pp, &[s]).is_ok()
        };
        assert!(run(7, 0, true) && run(7, -7, true) && run(0, 7, true));
        assert!(!run(8, 0, true) && !run(7, 1, true) && !run(0, -1, true) && !run(255, -128, true));
        // Not used without weighted prediction, so whatever it holds is fine.
        assert!(run(255, 100, false));
    }

    #[test]
    fn collocated_picture_must_be_an_active_reference() {
        let mut sp = sps(64, 64);
        sp.temporal_mvp = true;
        let run = |sp: &Sps, f: &dyn Fn(&mut Slice)| {
            let mut s = pslice();
            s.temporal_mvp = true;
            s.num_ref_idx_active_minus1 = [1, 0];
            f(&mut s);
            plan1(sp, &pps(1, 1), &[s]).map(|p| p.dpbno_col)
        };
        assert_eq!(run(&sp, &|s| s.collocated_ref_idx = 1), Ok(Some(0)));
        assert_eq!(run(&sp, &|s| s.collocated_ref_idx = 2), Err(JobError::BadParam));
        // List 1 of a B slice has one entry here.
        assert_eq!(run(&sp, &|s| { s.slice_type = SLICE_B; s.collocated_ref_idx = 1 }), Err(JobError::BadParam));
        assert_eq!(run(&sp, &|s| { s.slice_type = SLICE_B; s.collocated_ref_idx = 1; s.collocated_from_l0 = true }), Ok(Some(0)));
        // An intra picture may carry the flag; it has no collocated picture.
        assert_eq!(run(&sp, &|s| { s.slice_type = SLICE_I; s.collocated_ref_idx = 9 }), Ok(None));
        // The slice flag without the SPS flag.
        assert_eq!(run(&sps(64, 64), &|_| ()), Err(JobError::BadParam));
    }

    #[test]
    fn slices_come_in_decoding_order() {
        let at = |a: u32| Slice { segment_addr: a, ..islice() };
        let (sp, pp) = (sps(256, 192), pps(4, 3));
        assert!(plan1(&sp, &pp, &[at(0), at(3), at(8)]).is_ok());
        assert!(plan1(&sp, &pp, &[at(0), at(8), at(3)]).is_err());
        assert!(plan1(&sp, &pp, &[at(0), at(0)]).is_err());
        // With two tile columns CTB 4 (row 1, left tile) is decoded before CTB 2 (row 0, right tile).
        let mut pt = pps(4, 3);
        pt.col_bd = vec![0, 2, 4];
        assert!(plan1(&sp, &pt, &[at(0), at(4), at(2)]).is_ok());
        assert!(plan1(&sp, &pt, &[at(0), at(2), at(4)]).is_err());
    }

    #[test]
    fn negative_qp_of_a_10_bit_picture() {
        let mut sp = sps(64, 64);
        sp.bit_depth_luma_minus8 = 2;
        sp.bit_depth_chroma_minus8 = 2;
        let p = plan1(&sp, &pps(1, 1), &[Slice { qp_delta: -38, ..islice() }]).unwrap();
        assert_eq!(p.cmds.iter().find(|c| c.addr == RPI_QP).unwrap().data, 0);
        assert!(plan1(&sp, &pps(1, 1), &[Slice { qp_delta: -39, ..islice() }]).is_err());
    }

    #[test]
    fn checksum_sees_every_byte() {
        use super::sizing::checksum;
        let mut b = vec![0u8; 131];
        let zero = checksum(&b);
        for i in 0..b.len() {
            b[i] = 1;
            assert_ne!(checksum(&b), zero, "byte {}", i);
            b[i] = 0;
        }
        assert_eq!(checksum(&b), zero);
    }

    #[test]
    fn a_timed_out_job_ended_only_when_its_busy_bit_went_out_and_it_completed() {
        use super::regs::*;
        use super::sizing::job_ended;
        let en = IC_ACTIVE1_EN | IC_ACTIVE2_EN; // what an idle block reads (0x44 on a Pi 5)
        let one = |at, now| job_ended(IC_ACTIVE1_STATUS, IC_ACTIVE1_INT, at, now);
        let run = en | IC_ACTIVE1_STATUS;
        assert!(one(run, en | IC_ACTIVE1_INT), "0x4c -> 0x45");
        assert!(!one(run, en), "went out without a completion");
        assert!(!one(run, en | IC_ACTIVE2_INT), "the completion of the other phase");
        assert!(!one(run, run), "still running");
        assert!(!one(run, run | IC_ACTIVE1_INT), "completed and busy again");
        assert!(!one(en, en | IC_ACTIVE1_INT), "never seen running: nothing to tell by");
        assert!(!one(en | IC_ACTIVE2_STATUS, en | IC_ACTIVE1_INT), "the other phase");
        assert!(!one(run, u32::MAX), "the block does not answer");
        assert!(job_ended(IC_ACTIVE2_STATUS, IC_ACTIVE2_INT, en | IC_ACTIVE2_STATUS, en | IC_ACTIVE2_INT));
        assert!(!job_ended(IC_ACTIVE2_STATUS, IC_ACTIVE2_INT, en | IC_ACTIVE2_STATUS, en | IC_ACTIVE1_INT));
    }

    /// The hooks of a job that was given up: the kexec is refused, and the stop hook of a restart is asked apart from that.
    #[test]
    fn a_given_up_job_refuses_a_kexec_but_only_there() {
        use super::dma_shutdown::{has, register, run, Stage};
        assert_eq!(run(Stage::Before), (vec![], vec![]), "nothing refuses a kexec");
        register("hevc", Stage::Device, || false);
        assert_eq!(run(Stage::Before), (vec![], vec![]), "a stop hook refuses nothing");
        register("hevc-job", Stage::Before, || false);
        assert!(has("hevc-job"));
        assert_eq!(run(Stage::Before), (vec![], vec!["hevc-job"]));
        assert_eq!(run(Stage::Device), (vec![], vec!["hevc"]), "a restart does not ask the other one");
        assert_eq!(run(Stage::Bus), (vec![], vec![]));
    }

    #[test]
    fn scaling_expansion_layout() {
        let m = ScalingMatrix { l4: [[1; 16]; 6], l8: [[2; 64]; 6], l16: [[3; 64]; 6], dc16: [9; 6], l32: [[4; 64]; 6], dc32: [7; 6] };
        let f = scaling_factors(&m);
        assert_eq!(f[0x0000], 1);
        assert_eq!(f[0x0060], 2);
        assert_eq!(f[0x01E0], 9);
        assert_eq!(f[0x01E1], 3);
        assert_eq!(f[0x07E0], 7);
        assert_eq!(f[0x07E1], 4);
        assert_eq!(f[0x0BE0], 7);
    }
}
