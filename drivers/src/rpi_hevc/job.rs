//! HEVC decode job and phase-1 command-stream builder for the BCM2712 HEVC core.
//!
//! Pure logic (no MMIO, host-testable). The hardware does the CABAC/bitstream parse itself
//! (phase 1) from a CPU-built list of `(register, value)` commands plus the slice data, and
//! then reconstructs the picture (phase 2). The command sequence below is an independent
//! Rust statement of what Linux rpi-6.12.y `hevc_dec/hevc_d_h265.c` programs (GPL-2.0-or-later
//! reference; field layout mirrors the `v4l2_ctrl_hevc_*` structs so a V4L2 front-end maps 1:1).
use super::regs::*;
use alloc::vec::Vec;

pub const MAX_REFS: usize = 16;
pub const NUM_SCALING_FACTORS: usize = 4064;
pub const SLICE_B: u32 = 0;
pub const SLICE_P: u32 = 1;
pub const SLICE_I: u32 = 2;

pub const PROB_BACKUP: u32 = (20 << 12) + (20 << 6);
pub const PROB_RELOAD: u32 = (20 << 12) + 20;
const PAUSE_MODE_WPP: u32 = 1;
const PAUSE_MODE_TILE: u32 = 0xffff;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JobError {
    Unsupported,
    BadParam,
}

/// One command word pair for the command FIFO (`struct rpi_cmd`: 32-bit address, 32-bit data).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(C)]
pub struct RpiCmd {
    pub addr: u32,
    pub data: u32,
}

#[derive(Debug, Clone, Default)]
pub struct Sps {
    pub chroma_format_idc: u32,
    pub width: u32,
    pub height: u32,
    pub bit_depth_luma_minus8: u32,
    pub bit_depth_chroma_minus8: u32,
    pub log2_min_cb_minus3: u32,
    pub log2_diff_max_min_cb: u32,
    pub log2_min_tb_minus2: u32,
    pub log2_diff_max_min_tb: u32,
    pub max_th_depth_inter: u32,
    pub max_th_depth_intra: u32,
    pub pcm_bit_depth_luma_minus1: u32,
    pub pcm_bit_depth_chroma_minus1: u32,
    pub log2_min_pcm_cb_minus3: u32,
    pub log2_diff_max_min_pcm_cb: u32,
    pub max_sub_layers_minus1: u32,
    pub separate_colour_plane: bool,
    pub amp: bool,
    pub pcm: bool,
    pub pcm_loop_filter_disabled: bool,
    pub scaling_list_enabled: bool,
    pub strong_intra_smoothing: bool,
    pub temporal_mvp: bool,
}

#[derive(Debug, Clone, Default)]
pub struct Pps {
    pub diff_cu_qp_delta_depth: u32,
    pub init_qp_minus26: i32,
    pub cb_qp_offset: i32,
    pub cr_qp_offset: i32,
    pub log2_parallel_merge_level_minus2: u32,
    pub cu_qp_delta: bool,
    pub transquant_bypass: bool,
    pub transform_skip: bool,
    pub sign_data_hiding: bool,
    pub constrained_intra_pred: bool,
    pub weighted_pred: bool,
    pub weighted_bipred: bool,
    pub loop_filter_across_tiles: bool,
    pub entropy_coding_sync: bool,
    /// Tile column / row boundaries in CTBs, `col_bd[0] == 0`, last == picture width in CTBs.
    /// A single tile is `[0, ctb_width]`.
    pub col_bd: Vec<u32>,
    pub row_bd: Vec<u32>,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct DpbEntry {
    pub poc: i32,
    pub long_term: bool,
}

#[derive(Debug, Clone, Default)]
pub struct PredWeights {
    pub luma_log2_denom: u32,
    pub delta_chroma_log2_denom: i32,
    pub delta_luma_weight: [[i32; MAX_REFS]; 2],
    pub luma_offset: [[i32; MAX_REFS]; 2],
    pub delta_chroma_weight: [[[i32; 2]; MAX_REFS]; 2],
    pub chroma_offset: [[[i32; 2]; MAX_REFS]; 2],
}

#[derive(Debug, Clone, Default)]
pub struct Slice {
    pub slice_type: u32,
    pub segment_addr: u32,
    pub num_ref_idx_active_minus1: [u32; 2],
    pub ref_idx: [[u8; MAX_REFS]; 2],
    pub five_minus_max_num_merge_cand: u32,
    pub qp_delta: i32,
    pub cb_qp_offset: i32,
    pub cr_qp_offset: i32,
    pub beta_offset_div2: i32,
    pub tc_offset_div2: i32,
    pub collocated_ref_idx: u32,
    pub poc: i32,
    pub cabac_init: bool,
    pub sao_luma: bool,
    pub sao_chroma: bool,
    pub mvd_l1_zero: bool,
    pub temporal_mvp: bool,
    pub collocated_from_l0: bool,
    pub deblocking_disabled: bool,
    pub loop_filter_across_slices: bool,
    pub dependent: bool,
    /// Slice data starts at this byte of the NAL (header bytes incl. emulation prevention, as in the stream).
    pub data_byte_offset: u32,
    /// Total size of the slice NAL payload in bits (the hardware is fed the bytes including emulation prevention).
    pub bit_size: u32,
    pub weights: PredWeights,
}

/// Scaling lists as parsed (4x4 [16], 8x8 [64], 16x16 [64] + dc, 32x32 [64] + dc).
#[derive(Debug, Clone)]
pub struct ScalingMatrix {
    pub l4: [[u8; 16]; 6],
    pub l8: [[u8; 64]; 6],
    pub l16: [[u8; 64]; 6],
    pub dc16: [u8; 6],
    pub l32: [[u8; 64]; 6],
    pub dc32: [u8; 6],
}

#[derive(Debug, Clone, Default)]
pub struct Plan {
    pub cmds: Vec<RpiCmd>,
    pub config2: u32,
    pub framesize: u32,
    pub currpoc: u32,
    /// DPB index of the collocated picture (when temporal MVP is on in a P/B slice).
    pub dpbno_col: Option<usize>,
    /// The picture writes its motion vectors for later collocated use.
    pub mk_aux: bool,
    pub use_aux: bool,
    pub ctb_height: u32,
}

#[derive(Debug, Clone, Copy, Default)]
struct Entry {
    ctb_x: u32,
    ctb_y: u32,
    tile_x: u32,
    tile_y: u32,
    qp: u32,
    slice: u32,
}

struct Builder<'a> {
    sps: &'a Sps,
    pps: &'a Pps,
    dpb: &'a [DpbEntry],
    scaling: Option<&'a ScalingMatrix>,
    log2_ctb: u32,
    ctb_w: u32,
    ctb_h: u32,
    tile_w: u32,
    tile_h: u32,
    cmds: Vec<RpiCmd>,
    msgs: Vec<u16>,
    entry: Entry,
    reg_slicestart: u32,
    dpbno_col: Option<usize>,
    slice_temporal_mvp: bool,
    // per-slice
    slice_idx: u32,
    start_ts: u32,
    start_ctb_x: u32,
    start_ctb_y: u32,
    prev_ctb_x: u32,
    prev_ctb_y: u32,
    slice_qp: i32,
    max_merge: u32,
    nb_refs: [u32; 2],
    rs_to_ts: Vec<u32>,
    ts_to_rs: Vec<u32>,
}

fn clip(x: i32, lo: i32, hi: i32) -> i32 { if x < lo { lo } else if x > hi { hi } else { x } }

/// Expand one scaling list to the hardware's per-size layout (`size_id` 0..3).
fn expand_scaling_list(size_id: usize, dst: &mut [u8], src: &[u8], dc: u8) {
    match size_id {
        0 => { for (d, s) in dst.iter_mut().zip(src.iter()).take(16) { *d = *s; } }
        1 => { for (d, s) in dst.iter_mut().zip(src.iter()).take(64) { *d = *s; } }
        2 | _ => {
            let (rows, rep) = if size_id == 2 { (16usize, 2usize) } else { (32, 4) };
            let shift = if size_id == 2 { 1 } else { 2 };
            let mut o = 0usize;
            for y in 0..rows {
                let sy = (y >> shift) * 8;
                for x in 0..8usize {
                    let v = src.get(sy + x).copied().unwrap_or(0);
                    for _ in 0..rep {
                        if let Some(d) = dst.get_mut(o) { *d = v; }
                        o += 1;
                    }
                }
            }
            if let Some(d) = dst.get_mut(0) { *d = dc; }
        }
    }
}

pub fn scaling_factors(sl: &ScalingMatrix) -> [u8; NUM_SCALING_FACTORS] {
    const OFFS: [[usize; 6]; 4] = [
        [0x0000, 0x0010, 0x0020, 0x0030, 0x0040, 0x0050],
        [0x0060, 0x00A0, 0x00E0, 0x0120, 0x0160, 0x01A0],
        [0x01E0, 0x02E0, 0x03E0, 0x04E0, 0x05E0, 0x06E0],
        [0x07E0, 0x0BE0, 0, 0, 0, 0],
    ];
    let mut f = [0u8; NUM_SCALING_FACTORS];
    for m in 0..6 {
        if let Some(d) = f.get_mut(OFFS[0][m]..) { expand_scaling_list(0, d, &sl.l4[m], 0); }
        if let Some(d) = f.get_mut(OFFS[1][m]..) { expand_scaling_list(1, d, &sl.l8[m], 0); }
        if let Some(d) = f.get_mut(OFFS[2][m]..) { expand_scaling_list(2, d, &sl.l16[m], sl.dc16[m]); }
    }
    for m in 0..2 {
        if let Some(d) = f.get_mut(OFFS[3][m]..) { expand_scaling_list(3, d, &sl.l32[m], sl.dc32[m]); }
    }
    f
}

impl<'a> Builder<'a> {
    fn w(&mut self, addr: u32, data: u32) { self.cmds.push(RpiCmd { addr, data }); }

    fn col(&self, i: u32) -> u32 { self.pps.col_bd.get(i as usize).copied().unwrap_or(0) }
    fn row(&self, i: u32) -> u32 { self.pps.row_bd.get(i as usize).copied().unwrap_or(0) }

    fn ctb_to_tile(bd: &[u32], ctb: u32) -> u32 {
        let mut i = 1usize;
        while i < bd.len() && ctb >= bd[i] { i += 1; }
        (i - 1) as u32
    }
    fn tile_x(&self, ctb: u32) -> u32 { Self::ctb_to_tile(&self.pps.col_bd, ctb).min(self.tile_w - 1) }
    fn tile_y(&self, ctb: u32) -> u32 { Self::ctb_to_tile(&self.pps.row_bd, ctb).min(self.tile_h - 1) }

    fn fill_rs_to_ts(&mut self) {
        let n = (self.ctb_w * self.ctb_h) as usize;
        self.rs_to_ts = alloc::vec![0; n];
        self.ts_to_rs = alloc::vec![0; n];
        let (mut ts, mut tr_rs) = (0u32, 0u32);
        for ty in 0..self.tile_h {
            let th = self.row(ty + 1) - self.row(ty);
            let mut tc_rs = tr_rs;
            for tx in 0..self.tile_w {
                let tw = self.col(tx + 1) - self.col(tx);
                let mut rs = tc_rs;
                for _ in 0..th {
                    for x in 0..tw {
                        if let Some(e) = self.rs_to_ts.get_mut((rs + x) as usize) { *e = ts; }
                        if let Some(e) = self.ts_to_rs.get_mut(ts as usize) { *e = rs + x; }
                        ts += 1;
                    }
                    rs += self.ctb_w;
                }
                tc_rs += tw;
            }
            tr_rs += th * self.ctb_w;
        }
    }

    fn write_prob(&mut self, sh: &Slice) {
        let init_type = if sh.cabac_init && sh.slice_type != SLICE_I { sh.slice_type + 1 } else { 2 - sh.slice_type.min(2) };
        let q = clip(self.slice_qp, 0, 51);
        let table = &PROB_INIT[(init_type as usize).min(2)];
        let mut dst = [0u8; 156];
        for i in 0..154usize {
            let iv = table[i] as i32;
            let m = (iv >> 4) * 5 - 45;
            let n = ((iv & 15) << 3) - 16;
            let mut pre = 2 * (((m * q) >> 4) + n) - 127;
            pre ^= pre >> 31;
            if pre > 124 { pre = 124 + (pre & 1); }
            dst[i] = pre as u8;
        }
        for i in (0..156usize).step_by(4) {
            let v = dst[i] as u32 | (dst[i + 1] as u32) << 8 | (dst[i + 2] as u32) << 16 | (dst[i + 3] as u32) << 24;
            self.w(0x1000 + i as u32, v);
        }
        self.w(RPI_TRANSFER, PROB_BACKUP);
    }

    fn write_bitstream(&mut self, sh: &Slice, src_addr: u64) {
        let rpi_use_emu = 1u32;
        let off = sh.data_byte_offset;
        let len = (sh.bit_size + 7) / 8 - off;
        let addr = src_addr + off as u64;
        let o = (addr & 63) as u32;
        self.w(RPI_BFBASE, (addr >> 6) as u32);
        self.w(RPI_BFNUM, len);
        self.w(RPI_BFCONTROL, o + (1 << 7));
        self.w(RPI_BFCONTROL, o + (rpi_use_emu << 6));
    }

    fn slice_reg_const(&self, sh: &Slice) -> u32 {
        let mut x = self.max_merge | (self.nb_refs[0] << 4) | (self.nb_refs[1] << 8) | (sh.slice_type << 12);
        if sh.sao_luma { x |= 1 << 14; }
        if sh.sao_chroma { x |= 1 << 15; }
        if sh.slice_type == SLICE_B && sh.mvd_l1_zero { x |= 1 << 16; }
        x
    }

    fn new_slice_segment(&mut self, sh: &Slice, factors: Option<&[u8; NUM_SCALING_FACTORS]>) {
        let sps = self.sps;
        let pps = self.pps;
        let sps0 = (sps.log2_min_cb_minus3 + 3)
            | (self.log2_ctb << 4)
            | ((sps.log2_min_tb_minus2 + 2) << 8)
            | ((sps.log2_min_tb_minus2 + 2 + sps.log2_diff_max_min_tb) << 12)
            | ((sps.bit_depth_luma_minus8 + 8) << 16)
            | ((sps.bit_depth_chroma_minus8 + 8) << 20)
            | (sps.max_th_depth_intra << 24)
            | (sps.max_th_depth_inter << 28);
        self.w(RPI_SPS0, sps0);
        let sps1 = (sps.pcm_bit_depth_luma_minus1 + 1)
            | ((sps.pcm_bit_depth_chroma_minus1 + 1) << 4)
            | ((sps.log2_min_pcm_cb_minus3 + 3) << 8)
            | ((sps.log2_min_pcm_cb_minus3 + 3 + sps.log2_diff_max_min_pcm_cb) << 12)
            | ((if sps.separate_colour_plane { 0 } else { sps.chroma_format_idc }) << 16)
            | ((sps.amp as u32) << 18)
            | ((sps.pcm as u32) << 19)
            | ((sps.scaling_list_enabled as u32) << 20)
            | ((sps.strong_intra_smoothing as u32) << 21);
        self.w(RPI_SPS1, sps1);
        let pps0 = (self.log2_ctb - pps.diff_cu_qp_delta_depth)
            | ((pps.cu_qp_delta as u32) << 4)
            | ((pps.transquant_bypass as u32) << 5)
            | ((pps.transform_skip as u32) << 6)
            | ((pps.sign_data_hiding as u32) << 7)
            | (((pps.cb_qp_offset + sh.cb_qp_offset) as u32 & 255) << 8)
            | (((pps.cr_qp_offset + sh.cr_qp_offset) as u32 & 255) << 16)
            | ((pps.constrained_intra_pred as u32) << 24);
        self.w(RPI_PPS, pps0);
        if self.start_ts == 0 && sps.scaling_list_enabled {
            if let Some(f) = factors {
                for i in (0..NUM_SCALING_FACTORS).step_by(4) {
                    let v = f[i] as u32 | (f[i + 1] as u32) << 8 | (f[i + 2] as u32) << 16 | (f[i + 3] as u32) << 24;
                    self.w(0x2000 + i as u32, v);
                }
            }
        }
        if !sh.dependent {
            let col = sh.segment_addr % self.ctb_w;
            let row = sh.segment_addr / self.ctb_w;
            self.reg_slicestart = col + (row << 16);
        }
        self.w(RPI_SLICESTART, self.reg_slicestart);
    }

    fn has_backward(&self, idx: &[u8; MAX_REFS], n: u32, cur_poc: i32) -> bool {
        (0..n as usize).all(|i| cur_poc >= self.dpb.get(idx[i] as usize).map_or(0, |d| d.poc))
    }

    fn weights_msgs(&mut self, sh: &Slice, l: usize, idx: usize, weighted: bool) {
        let dpb_no = sh.ref_idx[l][idx] as usize;
        let d = self.dpb.get(dpb_no).copied().unwrap_or_default();
        self.msgs.push((dpb_no as u16) | if d.long_term { 1 << 4 } else { 0 } | if weighted { 3 << 5 } else { 0 });
        self.msgs.push((d.poc & 0xffff) as u16);
        if weighted {
            let w = &sh.weights;
            let lden = 1i32 << w.luma_log2_denom;
            let clog = (w.luma_log2_denom as i32 + w.delta_chroma_log2_denom) as u32;
            let cden = 1i32 << clog;
            self.msgs.push((w.luma_log2_denom | ((((w.delta_luma_weight[l][idx] + lden) as u32) & 0x1ff) << 3)) as u16);
            self.msgs.push((w.luma_offset[l][idx] & 0xff) as u16);
            for c in 0..2 {
                self.msgs.push((clog | ((((w.delta_chroma_weight[l][idx][c] + cden) as u32) & 0x1ff) << 3)) as u16);
                self.msgs.push((w.chroma_offset[l][idx][c] & 0xff) as u16);
            }
        }
    }

    fn pre_slice_decode(&mut self, sh: &Slice) {
        self.msgs.clear();
        let mut cmd_slice: u32 = match sh.slice_type { SLICE_I => 1, SLICE_P => 2, _ => 3 };
        cmd_slice |= (self.nb_refs[0] << 2) | (self.nb_refs[1] << 6) | (self.max_merge << 11);
        let col_from_l0 = !self.slice_temporal_mvp || sh.slice_type != SLICE_B || sh.collocated_from_l0;
        cmd_slice |= (col_from_l0 as u32) << 14;
        if sh.slice_type == SLICE_P || sh.slice_type == SLICE_B {
            let nb = self.has_backward(&sh.ref_idx[0], self.nb_refs[0], sh.poc)
                && self.has_backward(&sh.ref_idx[1], self.nb_refs[1], sh.poc);
            cmd_slice |= (nb as u32) << 10;
            self.msgs.push(cmd_slice as u16);
            if self.slice_temporal_mvp {
                let rpl = if col_from_l0 { &sh.ref_idx[0] } else { &sh.ref_idx[1] };
                self.dpbno_col = rpl.get(sh.collocated_ref_idx as usize).map(|v| *v as usize);
            }
            let weighted = if sh.slice_type == SLICE_P { self.pps.weighted_pred } else { self.pps.weighted_bipred };
            for l in 0..2usize {
                for idx in 0..self.nb_refs[l] as usize { self.weights_msgs(sh, l, idx, weighted); }
            }
        } else {
            self.msgs.push(cmd_slice as u16);
        }
        let m = (sh.beta_offset_div2 & 15) as u16
            | (((sh.tc_offset_div2 & 15) as u16) << 4)
            | if sh.deblocking_disabled { 1 << 8 } else { 0 }
            | if sh.loop_filter_across_slices { 1 << 9 } else { 0 }
            | if self.pps.loop_filter_across_tiles { 1 << 10 } else { 0 };
        self.msgs.push(m);
        self.msgs.push((((sh.cr_qp_offset & 31) << 5) + (sh.cb_qp_offset & 31)) as u16);
    }

    fn program_slicecmds(&mut self) {
        let n = self.msgs.len() as u32;
        self.w(RPI_SLICECMDS, n + (self.slice_idx << 8));
        for i in 0..self.msgs.len() {
            let v = self.msgs[i] as u32;
            self.w(0x4000 + 4 * i as u32, v);
        }
    }

    fn write_slice(&mut self, slice_const: u32, ctb_col: u32, ctb_row: u32) {
        let cs = 1u32 << self.log2_ctb;
        let w_last = self.sps.width & (cs - 1);
        let h_last = self.sps.height & (cs - 1);
        let v = slice_const
            | ((if ctb_col + 1 < self.ctb_w || w_last == 0 { cs } else { w_last }) << 17)
            | ((if ctb_row + 1 < self.ctb_h || h_last == 0 { cs } else { h_last }) << 24);
        self.w(RPI_SLICE, v);
    }

    #[allow(clippy::too_many_arguments)]
    fn new_entry_point(&mut self, do_bte: bool, reset_qp_y: bool, pause_mode: u32, tile_x: u32, tile_y: u32,
                       ctb_col: u32, ctb_row: u32, slice_qp: u32, slice_const: u32) {
        let endx = self.col(tile_x + 1).wrapping_sub(1);
        let endy = if pause_mode == PAUSE_MODE_WPP { ctb_row } else { self.row(tile_y + 1).wrapping_sub(1) };
        self.w(RPI_TILESTART, self.col(tile_x) | (self.row(tile_y) << 16));
        self.w(RPI_TILEEND, endx | (endy << 16));
        if do_bte { self.w(RPI_BEGINTILEEND, endx | (endy << 16)); }
        self.write_slice(slice_const, endx, endy);
        if reset_qp_y {
            let off = 6 * self.sps.bit_depth_luma_minus8;
            // A 10-bit picture may have a negative slice QP.
            self.w(RPI_QP, off.wrapping_add(slice_qp));
        }
        self.w(RPI_MODE, pause_mode | (((endx == self.ctb_w - 1) as u32) << 17) | (((endy == self.ctb_h - 1) as u32) << 18));
        self.w(RPI_CONTROL, ctb_col | (ctb_row << 16));
        self.entry = Entry { tile_x, tile_y, ctb_x: ctb_col, ctb_y: ctb_row, qp: slice_qp, slice: slice_const };
    }

    fn wpp_pause(&mut self, ctb_row: u32) {
        self.w(RPI_STATUS, (ctb_row << 18) | 0x25);
        self.w(RPI_TRANSFER, PROB_BACKUP);
        self.w(RPI_MODE, if ctb_row == self.ctb_h - 1 { 0x70000 } else { 0x30000 });
        self.w(RPI_CONTROL, (ctb_row << 16) + 2);
    }

    fn wpp_entry_fill(&mut self, last_y: u32) {
        let last_x = self.ctb_w - 1;
        while self.entry.ctb_y < last_y {
            if self.ctb_w > 2 { self.wpp_pause(self.entry.ctb_y); }
            self.w(RPI_STATUS, (self.entry.ctb_y << 18) | (last_x << 5) | 2);
            self.w(RPI_TRANSFER, if self.ctb_w == 2 { PROB_BACKUP } else { PROB_RELOAD });
            let (qp, sl, y) = (self.entry.qp, self.entry.slice, self.entry.ctb_y);
            self.new_entry_point(false, true, PAUSE_MODE_WPP, 0, 0, 0, y + 1, qp, sl);
        }
    }

    fn wpp_end_previous_slice(&mut self) {
        self.wpp_entry_fill(self.prev_ctb_y);
        if self.entry.ctb_x < 2 && (self.entry.ctb_y < self.start_ctb_y || self.start_ctb_x > 2) && self.ctb_w > 2 {
            self.wpp_pause(self.prev_ctb_y);
        }
        self.w(RPI_STATUS, 1 | (self.prev_ctb_x << 5) | (self.prev_ctb_y << 18));
        if self.start_ctb_x == 2 || (self.ctb_w == 2 && self.entry.ctb_y < self.start_ctb_y) {
            self.w(RPI_TRANSFER, PROB_BACKUP);
        }
    }

    fn wpp_decode_slice(&mut self, sh: &Slice, src: u64, f: Option<&[u8; NUM_SCALING_FACTORS]>, last: bool) {
        let mut reset_qp_y = true;
        let indep = !sh.dependent;
        if self.start_ts != 0 { self.wpp_end_previous_slice(); }
        self.pre_slice_decode(sh);
        self.write_bitstream(sh, src);
        if self.start_ts == 0 || indep || self.ctb_w == 1 { self.write_prob(sh); }
        else if self.start_ctb_x == 0 { self.w(RPI_TRANSFER, PROB_RELOAD); }
        else { reset_qp_y = false; }
        self.program_slicecmds();
        self.new_slice_segment(sh, f);
        let c = self.slice_reg_const(sh);
        self.new_entry_point(indep, reset_qp_y, PAUSE_MODE_WPP, 0, 0, self.start_ctb_x, self.start_ctb_y, self.slice_qp as u32, c);
        if last {
            self.wpp_entry_fill(self.ctb_h - 1);
            if self.entry.ctb_x < 2 && self.ctb_w > 2 { self.wpp_pause(self.ctb_h - 1); }
            self.w(RPI_STATUS, 1 | ((self.ctb_w - 1) << 5) | ((self.ctb_h - 1) << 18));
        }
    }

    fn tile_entry_fill(&mut self, last_tx: u32, last_ty: u32) {
        while self.entry.tile_y < last_ty || (self.entry.tile_y == last_ty && self.entry.tile_x < last_tx) {
            let (mut tx, mut ty) = (self.entry.tile_x, self.entry.tile_y);
            let last_x = self.col(tx + 1).wrapping_sub(1);
            let last_y = self.row(ty + 1).wrapping_sub(1);
            self.w(RPI_STATUS, 2 | (last_x << 5) | (last_y << 18));
            self.w(RPI_TRANSFER, PROB_RELOAD);
            tx += 1;
            if tx >= self.tile_w { tx = 0; ty += 1; }
            let (qp, sl) = (self.entry.qp, self.entry.slice);
            self.new_entry_point(false, true, PAUSE_MODE_TILE, tx, ty, self.col(tx), self.row(ty), qp, sl);
        }
    }

    fn decode_slice(&mut self, sh: &Slice, src: u64, f: Option<&[u8; NUM_SCALING_FACTORS]>, last: bool) {
        let tx = self.tile_x(self.start_ctb_x);
        let ty = self.tile_y(self.start_ctb_y);
        if self.start_ts != 0 {
            let (px, py) = (self.tile_x(self.prev_ctb_x), self.tile_y(self.prev_ctb_y));
            self.tile_entry_fill(px, py);
            self.w(RPI_STATUS, 1 | (self.prev_ctb_x << 5) | (self.prev_ctb_y << 18));
        }
        self.pre_slice_decode(sh);
        self.write_bitstream(sh, src);
        let reset_qp_y = self.start_ts == 0 || !sh.dependent
            || tx != self.tile_x(self.prev_ctb_x) || ty != self.tile_y(self.prev_ctb_y);
        if reset_qp_y { self.write_prob(sh); }
        self.program_slicecmds();
        self.new_slice_segment(sh, f);
        let c = self.slice_reg_const(sh);
        self.new_entry_point(!sh.dependent, reset_qp_y, PAUSE_MODE_TILE, tx, ty, self.start_ctb_x, self.start_ctb_y, self.slice_qp as u32, c);
        if last {
            self.tile_entry_fill(self.tile_w - 1, self.tile_h - 1);
            self.w(RPI_STATUS, 1 | ((self.ctb_w - 1) << 5) | ((self.ctb_h - 1) << 18));
        }
    }
}

/// Is every parameter in the range H.265 gives it and in the width of its register field? The callers pass on
/// what a client or a stream says; the core parses the bitstream with these values and has no checks of its own.
fn check_params(sps: &Sps, pps: &Pps, log2_ctb: u32) -> Result<(), JobError> {
    let ok = |c: bool| if c { Ok(()) } else { Err(JobError::BadParam) };
    let min_cb = sps.log2_min_cb_minus3 + 3;
    let cb_mask = (1u32 << min_cb) - 1;
    ok(sps.width & cb_mask == 0 && sps.height & cb_mask == 0 && sps.width <= 0xffff && sps.height <= 0xffff)?;
    let min_tb = sps.log2_min_tb_minus2.saturating_add(2);
    let max_tb = min_tb.saturating_add(sps.log2_diff_max_min_tb);
    ok(min_tb < min_cb && max_tb <= log2_ctb.min(5))?;
    ok(sps.max_th_depth_inter <= log2_ctb - min_tb && sps.max_th_depth_intra <= log2_ctb - min_tb)?;
    if sps.pcm {
        let min_pcm = sps.log2_min_pcm_cb_minus3.saturating_add(3);
        ok(sps.pcm_bit_depth_luma_minus1 < sps.bit_depth_luma_minus8 + 8 && sps.pcm_bit_depth_chroma_minus1 < sps.bit_depth_chroma_minus8 + 8)?;
        ok(min_pcm.saturating_add(sps.log2_diff_max_min_pcm_cb) <= log2_ctb.min(5))?;
    }
    ok(pps.diff_cu_qp_delta_depth <= sps.log2_diff_max_min_cb)?;
    ok((-12..=12).contains(&pps.cb_qp_offset) && (-12..=12).contains(&pps.cr_qp_offset))?;
    ok(pps.log2_parallel_merge_level_minus2.saturating_add(2) <= log2_ctb)?;
    // No profile the core decodes combines the two, and the command list describes one or the other.
    if pps.entropy_coding_sync && (pps.col_bd.len() > 2 || pps.row_bd.len() > 2) { return Err(JobError::Unsupported); }
    // Every tile has a width and a height.
    for bd in [&pps.col_bd, &pps.row_bd] { ok(bd.first() == Some(&0) && bd.windows(2).all(|w| w[0] < w[1]))?; }
    Ok(())
}

/// The same for one slice segment; `temporal_mvp` is the picture's flag (that of its first slice).
fn check_slice(sps: &Sps, pps: &Pps, sh: &Slice, temporal_mvp: bool) -> Result<(), JobError> {
    let ok = |c: bool| if c { Ok(()) } else { Err(JobError::BadParam) };
    ok(sh.slice_type <= SLICE_I)?;
    let qp = 26i32.saturating_add(pps.init_qp_minus26).saturating_add(sh.qp_delta);
    ok((-6 * sps.bit_depth_luma_minus8 as i32..=51).contains(&qp))?;
    // The slice's own offset and its sum with the picture's (H.265 7.4.7.1).
    for (slice, pic) in [(sh.cb_qp_offset, pps.cb_qp_offset), (sh.cr_qp_offset, pps.cr_qp_offset)] {
        ok((-12..=12).contains(&slice) && (-12..=12).contains(&slice.saturating_add(pic)))?;
    }
    ok((-6..=6).contains(&sh.beta_offset_div2) && (-6..=6).contains(&sh.tc_offset_div2))?;
    if sh.slice_type == SLICE_I { return Ok(()); }
    let nlists = if sh.slice_type == SLICE_B { 2 } else { 1 };
    ok(sh.num_ref_idx_active_minus1[..nlists].iter().all(|&n| n < MAX_REFS as u32 - 1))?;
    ok(sh.five_minus_max_num_merge_cand <= 4)?;
    if temporal_mvp {
        let l = if sh.slice_type == SLICE_B && !sh.collocated_from_l0 { 1 } else { 0 };
        ok(sh.collocated_ref_idx <= sh.num_ref_idx_active_minus1[l])?;
    }
    if if sh.slice_type == SLICE_P { pps.weighted_pred } else { pps.weighted_bipred } {
        let w = &sh.weights;
        ok(w.luma_log2_denom <= 7 && (0..=7).contains(&(w.luma_log2_denom as i32).saturating_add(w.delta_chroma_log2_denom)))?;
    }
    Ok(())
}

/// Phase-2 `RPI_CONFIG2` word.
fn mk_config2(sps: &Sps, pps: &Pps, log2_ctb: u32, mk_aux: bool, temporal_mvp: bool, cb: i32, cr: i32) -> u32 {
    let mut c = (sps.bit_depth_luma_minus8 + 8) | ((sps.bit_depth_chroma_minus8 + 8) << 4);
    if sps.bit_depth_luma_minus8 != 0 { c |= 1 << 8; }
    if sps.bit_depth_chroma_minus8 != 0 { c |= 1 << 9; }
    c |= log2_ctb << 10;
    if pps.constrained_intra_pred { c |= 1 << 13; }
    if sps.strong_intra_smoothing { c |= 1 << 14; }
    if mk_aux { c |= 1 << 15; }
    c |= (pps.log2_parallel_merge_level_minus2 + 2) << 16;
    if temporal_mvp { c |= 1 << 19; }
    if sps.pcm_loop_filter_disabled { c |= 1 << 20; }
    c |= (cb as u32 & 31) << 21;
    c |= (cr as u32 & 31) << 26;
    c
}

/// Single tile covering the picture for `ctb_w` x `ctb_h` CTBs.
pub fn single_tile(ctb_w: u32, ctb_h: u32) -> (Vec<u32>, Vec<u32>) {
    (alloc::vec![0, ctb_w], alloc::vec![0, ctb_h])
}

/// Build the phase-1 command list and the phase-2 constants for one picture.
///
/// `slices` are the picture's slice segments in decode order; `src_addr` is the bus address
/// of the first byte of the slice NAL(s) buffer (each slice's `data_byte_offset` is relative to
/// `src_addrs[i]`).
pub fn build_plan(sps: &Sps, pps: &Pps, dpb: &[DpbEntry], scaling: Option<&ScalingMatrix>,
                  slices: &[Slice], src_addrs: &[u64], nal_unit_type: u32, temporal_id_plus1: u32) -> Result<Plan, JobError> {
    if slices.is_empty() || slices.len() != src_addrs.len() { return Err(JobError::BadParam); }
    if sps.bit_depth_luma_minus8 != sps.bit_depth_chroma_minus8 || sps.bit_depth_luma_minus8 > 2 { return Err(JobError::Unsupported); }
    if sps.chroma_format_idc != 1 || sps.separate_colour_plane { return Err(JobError::Unsupported); }
    let log2_ctb = sps.log2_min_cb_minus3.saturating_add(3).saturating_add(sps.log2_diff_max_min_cb);
    if !(4..=6).contains(&log2_ctb) || sps.width == 0 || sps.height == 0 { return Err(JobError::BadParam); }
    let ctb_w = (sps.width + (1 << log2_ctb) - 1) >> log2_ctb;
    let ctb_h = (sps.height + (1 << log2_ctb) - 1) >> log2_ctb;
    let tile_w = (pps.col_bd.len() as u32).saturating_sub(1);
    let tile_h = (pps.row_bd.len() as u32).saturating_sub(1);
    if tile_w == 0 || tile_h == 0 || pps.col_bd.last() != Some(&ctb_w) || pps.row_bd.last() != Some(&ctb_h) { return Err(JobError::BadParam); }
    let sh0 = &slices[0];
    check_params(sps, pps, log2_ctb)?;
    if sh0.segment_addr != 0 || sh0.dependent || (sh0.temporal_mvp && !sps.temporal_mvp) { return Err(JobError::BadParam); }
    let mut b = Builder {
        sps, pps, dpb, scaling, log2_ctb, ctb_w, ctb_h, tile_w, tile_h,
        cmds: Vec::with_capacity(8192), msgs: Vec::new(), entry: Entry::default(), reg_slicestart: 0,
        dpbno_col: None, slice_temporal_mvp: sh0.temporal_mvp,
        slice_idx: 0, start_ts: 0, start_ctb_x: 0, start_ctb_y: 0, prev_ctb_x: 0, prev_ctb_y: 0,
        slice_qp: 0, max_merge: 0, nb_refs: [0; 2], rs_to_ts: Vec::new(), ts_to_rs: Vec::new(),
    };
    b.fill_rs_to_ts();
    let factors = match (sps.scaling_list_enabled, b.scaling) {
        (true, Some(sl)) => Some(scaling_factors(sl)),
        _ => None,
    };
    let use_aux = sps.temporal_mvp;
    let is_ref = (nal_unit_type & !0xe) != 0;
    let mk_aux = use_aux && (sps.max_sub_layers_minus1 >= temporal_id_plus1 || is_ref);
    for (i, sh) in slices.iter().enumerate() {
        let last = i + 1 == slices.len();
        if sh.segment_addr >= ctb_w * ctb_h || sh.bit_size / 8 <= sh.data_byte_offset { return Err(JobError::BadParam); }
        check_slice(sps, pps, sh, sh0.temporal_mvp)?;
        // The list says for each slice where the one before it ended: they come in decoding order.
        let start_ts = b.rs_to_ts[sh.segment_addr as usize];
        if i > 0 && start_ts <= b.start_ts { return Err(JobError::BadParam); }
        b.slice_qp = 26 + pps.init_qp_minus26 + sh.qp_delta;
        b.max_merge = if sh.slice_type == SLICE_I { 0 } else { 5u32.saturating_sub(sh.five_minus_max_num_merge_cand) };
        b.nb_refs[0] = if sh.slice_type == SLICE_I { 0 } else { sh.num_ref_idx_active_minus1[0] + 1 };
        b.nb_refs[1] = if sh.slice_type != SLICE_B { 0 } else { sh.num_ref_idx_active_minus1[1] + 1 };
        b.start_ts = start_ts;
        b.start_ctb_x = sh.segment_addr % ctb_w;
        b.start_ctb_y = sh.segment_addr / ctb_w;
        let prev_rs = if b.start_ts == 0 { 0 } else { b.ts_to_rs[(b.start_ts - 1) as usize] };
        b.prev_ctb_x = prev_rs % ctb_w;
        b.prev_ctb_y = prev_rs / ctb_w;
        b.slice_idx = i as u32;
        if pps.entropy_coding_sync { b.wpp_decode_slice(sh, src_addrs[i], factors.as_ref(), last); }
        else { b.decode_slice(sh, src_addrs[i], factors.as_ref(), last); }
    }
    let temporal = sh0.temporal_mvp;
    Ok(Plan {
        config2: mk_config2(sps, pps, log2_ctb, mk_aux, temporal, pps.cb_qp_offset, pps.cr_qp_offset),
        framesize: (sps.height << 16) | sps.width,
        currpoc: sh0.poc as u32,
        dpbno_col: b.dpbno_col,
        mk_aux, use_aux, ctb_height: ctb_h,
        cmds: b.cmds,
    })
}

pub fn sizing_colmv(w: u32, h: u32) -> usize { super::sizing::colmv_picsize(w, h) }

include!("prob_table.in");
