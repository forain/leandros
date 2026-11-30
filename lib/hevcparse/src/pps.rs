//! Picture parameter set (7.3.2.3) and tile / CTB address derivations (6.5.1).
use crate::bits::BitReader;
use crate::scaling::ScalingList;
use crate::sps::Sps;
use crate::util::{rd, wr};
use crate::{Error, Result};

/// Maximum tile columns / rows accepted.
pub const MAX_TILE_COLS: usize = 20;
/// Maximum tile rows accepted.
pub const MAX_TILE_ROWS: usize = 22;

/// PPS range extension (parsed, as far as slice parsing needs).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PpsRangeExt {
    /// log2_max_transform_skip_block_size_minus2 + 2 (2 when absent).
    pub log2_max_transform_skip_size: u8,
    /// cross_component_prediction_enabled_flag.
    pub cross_component_prediction: bool,
    /// chroma_qp_offset_list_enabled_flag.
    pub chroma_qp_offset_list_enabled: bool,
    /// diff_cu_chroma_qp_offset_depth.
    pub diff_cu_chroma_qp_offset_depth: u8,
    /// chroma_qp_offset_list_len_minus1 + 1 (0 when disabled).
    pub chroma_qp_offset_list_len: u8,
    /// cb_qp_offset_list.
    pub cb_qp_offset_list: [i8; 6],
    /// cr_qp_offset_list.
    pub cr_qp_offset_list: [i8; 6],
    /// log2_sao_offset_scale_luma.
    pub log2_sao_offset_scale_luma: u8,
    /// log2_sao_offset_scale_chroma.
    pub log2_sao_offset_scale_chroma: u8,
}

/// Picture parameter set.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Pps {
    /// pps_pic_parameter_set_id.
    pub id: u8,
    /// pps_seq_parameter_set_id.
    pub sps_id: u8,
    /// dependent_slice_segments_enabled_flag.
    pub dependent_slice_segments_enabled: bool,
    /// output_flag_present_flag.
    pub output_flag_present: bool,
    /// num_extra_slice_header_bits.
    pub num_extra_slice_header_bits: u8,
    /// sign_data_hiding_enabled_flag.
    pub sign_data_hiding: bool,
    /// cabac_init_present_flag.
    pub cabac_init_present: bool,
    /// num_ref_idx_l0_default_active_minus1 + 1.
    pub num_ref_idx_default_active: [u8; 2],
    /// init_qp_minus26.
    pub init_qp_minus26: i32,
    /// constrained_intra_pred_flag.
    pub constrained_intra_pred: bool,
    /// transform_skip_enabled_flag.
    pub transform_skip_enabled: bool,
    /// cu_qp_delta_enabled_flag.
    pub cu_qp_delta_enabled: bool,
    /// diff_cu_qp_delta_depth.
    pub diff_cu_qp_delta_depth: u8,
    /// pps_cb_qp_offset.
    pub cb_qp_offset: i8,
    /// pps_cr_qp_offset.
    pub cr_qp_offset: i8,
    /// pps_slice_chroma_qp_offsets_present_flag.
    pub slice_chroma_qp_offsets_present: bool,
    /// weighted_pred_flag.
    pub weighted_pred: bool,
    /// weighted_bipred_flag.
    pub weighted_bipred: bool,
    /// transquant_bypass_enabled_flag.
    pub transquant_bypass_enabled: bool,
    /// tiles_enabled_flag.
    pub tiles_enabled: bool,
    /// entropy_coding_sync_enabled_flag (WPP).
    pub entropy_coding_sync_enabled: bool,
    /// num_tile_columns_minus1 + 1.
    pub num_tile_columns: u8,
    /// num_tile_rows_minus1 + 1.
    pub num_tile_rows: u8,
    /// uniform_spacing_flag (true when tiles are disabled: one tile).
    pub uniform_spacing: bool,
    /// column_width_minus1 + 1 for the first num_tile_columns-1 columns (explicit spacing).
    pub column_width: [u16; MAX_TILE_COLS],
    /// row_height_minus1 + 1 for the first num_tile_rows-1 rows (explicit spacing).
    pub row_height: [u16; MAX_TILE_ROWS],
    /// loop_filter_across_tiles_enabled_flag.
    pub loop_filter_across_tiles: bool,
    /// pps_loop_filter_across_slices_enabled_flag.
    pub loop_filter_across_slices: bool,
    /// deblocking_filter_control_present_flag.
    pub deblocking_filter_control_present: bool,
    /// deblocking_filter_override_enabled_flag.
    pub deblocking_filter_override_enabled: bool,
    /// pps_deblocking_filter_disabled_flag.
    pub deblocking_filter_disabled: bool,
    /// pps_beta_offset_div2.
    pub beta_offset_div2: i8,
    /// pps_tc_offset_div2.
    pub tc_offset_div2: i8,
    /// Explicit PPS scaling lists.
    pub scaling_list: Option<ScalingList>,
    /// lists_modification_present_flag.
    pub lists_modification_present: bool,
    /// Log2ParMrgLevel.
    pub log2_parallel_merge_level: u8,
    /// slice_segment_header_extension_present_flag.
    pub slice_segment_header_extension_present: bool,
    /// pps_extension_present flags: (range, multilayer, 3d, scc).
    pub extension_flags: [bool; 4],
    /// Range extension (valid when `extension_flags[0]`).
    pub range_ext: PpsRangeExt,
}

/// Tile column/row boundaries in CTBs (6-3, 6-4); entry `num` is the picture edge.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TileBounds {
    /// Number of tile columns.
    pub num_cols: usize,
    /// Number of tile rows.
    pub num_rows: usize,
    /// colBd.
    pub col_bd: [u32; MAX_TILE_COLS + 1],
    /// rowBd.
    pub row_bd: [u32; MAX_TILE_ROWS + 1],
}

impl TileBounds {
    /// Width in CTBs of tile column `i`.
    pub fn col_width(&self, i: usize) -> u32 {
        rd(&self.col_bd, i + 1).saturating_sub(rd(&self.col_bd, i))
    }
    /// Height in CTBs of tile row `j`.
    pub fn row_height(&self, j: usize) -> u32 {
        rd(&self.row_bd, j + 1).saturating_sub(rd(&self.row_bd, j))
    }
}

impl Pps {
    /// Parse a PPS RBSP (after the 2-byte NAL header). Independent of the SPS;
    /// cross checks happen in [`Pps::tile_bounds`] and the slice header parser.
    pub fn parse(rbsp: &[u8]) -> Result<Pps> {
        let mut r = BitReader::new(rbsp);
        let id = r.ue_max(63)? as u8;
        let sps_id = r.ue_max(15)? as u8;
        let dependent_slice_segments_enabled = r.flag()?;
        let output_flag_present = r.flag()?;
        let num_extra_slice_header_bits = r.u(3)? as u8;
        let sign_data_hiding = r.flag()?;
        let cabac_init_present = r.flag()?;
        let n0 = r.ue_max(14)? as u8 + 1;
        let n1 = r.ue_max(14)? as u8 + 1;
        let init_qp_minus26 = r.se_range(-(26 + 48), 25)?;
        let constrained_intra_pred = r.flag()?;
        let transform_skip_enabled = r.flag()?;
        let cu_qp_delta_enabled = r.flag()?;
        let diff_cu_qp_delta_depth = if cu_qp_delta_enabled {
            r.ue_max(3)? as u8
        } else {
            0
        };
        let cb_qp_offset = r.se_range(-12, 12)? as i8;
        let cr_qp_offset = r.se_range(-12, 12)? as i8;
        let slice_chroma_qp_offsets_present = r.flag()?;
        let weighted_pred = r.flag()?;
        let weighted_bipred = r.flag()?;
        let transquant_bypass_enabled = r.flag()?;
        let tiles_enabled = r.flag()?;
        let entropy_coding_sync_enabled = r.flag()?;
        let mut num_tile_columns = 1u8;
        let mut num_tile_rows = 1u8;
        let mut uniform_spacing = true;
        let mut column_width = [0u16; MAX_TILE_COLS];
        let mut row_height = [0u16; MAX_TILE_ROWS];
        let mut loop_filter_across_tiles = true;
        if tiles_enabled {
            let c = r.ue_max(MAX_TILE_COLS as u32 - 1)? as usize;
            let rw = r.ue_max(MAX_TILE_ROWS as u32 - 1)? as usize;
            if c == 0 && rw == 0 {
                return Err(Error::Invalid);
            }
            num_tile_columns = c as u8 + 1;
            num_tile_rows = rw as u8 + 1;
            uniform_spacing = r.flag()?;
            if !uniform_spacing {
                for i in 0..c {
                    wr(&mut column_width, i, r.ue_max(8191)? as u16 + 1);
                }
                for i in 0..rw {
                    wr(&mut row_height, i, r.ue_max(8191)? as u16 + 1);
                }
            }
            loop_filter_across_tiles = r.flag()?;
        }
        let loop_filter_across_slices = r.flag()?;
        let deblocking_filter_control_present = r.flag()?;
        let (mut deblocking_filter_override_enabled, mut deblocking_filter_disabled) =
            (false, false);
        let (mut beta_offset_div2, mut tc_offset_div2) = (0i8, 0i8);
        if deblocking_filter_control_present {
            deblocking_filter_override_enabled = r.flag()?;
            deblocking_filter_disabled = r.flag()?;
            if !deblocking_filter_disabled {
                beta_offset_div2 = r.se_range(-6, 6)? as i8;
                tc_offset_div2 = r.se_range(-6, 6)? as i8;
            }
        }
        let mut scaling_list = None;
        if r.flag()? {
            // chroma_format_idc is unknown here; the 4:4:4 chroma 32x32 derivation is
            // applied by `effective_scaling_list` on use.
            scaling_list = Some(ScalingList::parse(&mut r, 3)?);
        }
        let lists_modification_present = r.flag()?;
        let log2_parallel_merge_level = r.ue_max(4)? as u8 + 2;
        let slice_segment_header_extension_present = r.flag()?;
        let mut extension_flags = [false; 4];
        let mut range_ext = PpsRangeExt {
            log2_max_transform_skip_size: 2,
            ..PpsRangeExt::default()
        };
        if r.flag()? {
            for f in extension_flags.iter_mut() {
                *f = r.flag()?;
            }
            r.skip(4)?;
            if rd(&extension_flags, 0) {
                if transform_skip_enabled {
                    range_ext.log2_max_transform_skip_size = r.ue_max(3)? as u8 + 2;
                }
                range_ext.cross_component_prediction = r.flag()?;
                range_ext.chroma_qp_offset_list_enabled = r.flag()?;
                if range_ext.chroma_qp_offset_list_enabled {
                    range_ext.diff_cu_chroma_qp_offset_depth = r.ue_max(3)? as u8;
                    let len = r.ue_max(5)? as usize + 1;
                    range_ext.chroma_qp_offset_list_len = len as u8;
                    for i in 0..len {
                        wr(
                            &mut range_ext.cb_qp_offset_list,
                            i,
                            r.se_range(-12, 12)? as i8,
                        );
                        wr(
                            &mut range_ext.cr_qp_offset_list,
                            i,
                            r.se_range(-12, 12)? as i8,
                        );
                    }
                }
                range_ext.log2_sao_offset_scale_luma = r.ue_max(6)? as u8;
                range_ext.log2_sao_offset_scale_chroma = r.ue_max(6)? as u8;
            }
        }
        Ok(Pps {
            id,
            sps_id,
            dependent_slice_segments_enabled,
            output_flag_present,
            num_extra_slice_header_bits,
            sign_data_hiding,
            cabac_init_present,
            num_ref_idx_default_active: [n0, n1],
            init_qp_minus26,
            constrained_intra_pred,
            transform_skip_enabled,
            cu_qp_delta_enabled,
            diff_cu_qp_delta_depth,
            cb_qp_offset,
            cr_qp_offset,
            slice_chroma_qp_offsets_present,
            weighted_pred,
            weighted_bipred,
            transquant_bypass_enabled,
            tiles_enabled,
            entropy_coding_sync_enabled,
            num_tile_columns,
            num_tile_rows,
            uniform_spacing,
            column_width,
            row_height,
            loop_filter_across_tiles,
            loop_filter_across_slices,
            deblocking_filter_control_present,
            deblocking_filter_override_enabled,
            deblocking_filter_disabled,
            beta_offset_div2,
            tc_offset_div2,
            scaling_list,
            lists_modification_present,
            log2_parallel_merge_level,
            slice_segment_header_extension_present,
            extension_flags,
            range_ext,
        })
    }

    /// Cross-check against the active SPS (QP range, depths, tile layout).
    pub fn validate_with(&self, sps: &Sps) -> Result<()> {
        if self.init_qp_minus26 < -(26 + sps.qp_bd_offset_y()) {
            return Err(Error::Invalid);
        }
        if u32::from(self.diff_cu_qp_delta_depth) > u32::from(sps.log2_ctb - sps.log2_min_cb) {
            return Err(Error::Invalid);
        }
        if u32::from(self.log2_parallel_merge_level) > u32::from(sps.log2_ctb) {
            return Err(Error::Invalid);
        }
        self.tile_bounds(sps).map(|_| ())
    }

    /// Derive the tile column and row boundaries (6.5.1) for `sps`.
    pub fn tile_bounds(&self, sps: &Sps) -> Result<TileBounds> {
        let w = sps.pic_width_in_ctbs();
        let h = sps.pic_height_in_ctbs();
        let nc = usize::from(self.num_tile_columns);
        let nr = usize::from(self.num_tile_rows);
        if nc > MAX_TILE_COLS || nr > MAX_TILE_ROWS || nc as u32 > w || nr as u32 > h {
            return Err(Error::Invalid);
        }
        let mut t = TileBounds {
            num_cols: nc,
            num_rows: nr,
            col_bd: [0; MAX_TILE_COLS + 1],
            row_bd: [0; MAX_TILE_ROWS + 1],
        };
        if self.uniform_spacing {
            for i in 0..nc {
                let a = (i as u32 + 1) * w / nc as u32;
                let b = i as u32 * w / nc as u32;
                let v = rd(&t.col_bd, i) + (a - b);
                wr(&mut t.col_bd, i + 1, v);
            }
            for j in 0..nr {
                let a = (j as u32 + 1) * h / nr as u32;
                let b = j as u32 * h / nr as u32;
                let v = rd(&t.row_bd, j) + (a - b);
                wr(&mut t.row_bd, j + 1, v);
            }
        } else {
            let mut acc = 0u32;
            for i in 0..nc - 1 {
                acc += u32::from(rd(&self.column_width, i));
                wr(&mut t.col_bd, i + 1, acc);
            }
            if acc >= w {
                return Err(Error::Invalid);
            }
            wr(&mut t.col_bd, nc, w);
            let mut acc = 0u32;
            for j in 0..nr - 1 {
                acc += u32::from(rd(&self.row_height, j));
                wr(&mut t.row_bd, j + 1, acc);
            }
            if acc >= h {
                return Err(Error::Invalid);
            }
            wr(&mut t.row_bd, nr, h);
        }
        Ok(t)
    }

    /// CtbAddrRsToTs[rs] (6-5) computed on the fly; `None` if `rs` is out of range.
    pub fn ctb_addr_rs_to_ts(&self, sps: &Sps, tb: &TileBounds, rs: u32) -> Option<u32> {
        let w = sps.pic_width_in_ctbs();
        if rs >= sps.pic_size_in_ctbs() || w == 0 {
            return None;
        }
        let (tbx, tby) = (rs % w, rs / w);
        let mut tx = 0usize;
        for i in 0..tb.num_cols {
            if tbx >= rd(&tb.col_bd, i) {
                tx = i;
            }
        }
        let mut ty = 0usize;
        for j in 0..tb.num_rows {
            if tby >= rd(&tb.row_bd, j) {
                ty = j;
            }
        }
        let mut ts = 0u32;
        for i in 0..tx {
            ts += tb.row_height(ty) * tb.col_width(i);
        }
        for j in 0..ty {
            ts += w * tb.row_height(j);
        }
        ts += (tby - rd(&tb.row_bd, ty)) * tb.col_width(tx) + tbx - rd(&tb.col_bd, tx);
        Some(ts)
    }

    /// Fill CtbAddrRsToTs and CtbAddrTsToRs into caller storage (each at least
    /// PicSizeInCtbsY long).
    pub fn fill_ctb_tables(&self, sps: &Sps, rs2ts: &mut [u32], ts2rs: &mut [u32]) -> Result<()> {
        let tb = self.tile_bounds(sps)?;
        let n = sps.pic_size_in_ctbs() as usize;
        if rs2ts.len() < n || ts2rs.len() < n {
            return Err(Error::BufferTooSmall);
        }
        for rs in 0..n {
            let ts = self
                .ctb_addr_rs_to_ts(sps, &tb, rs as u32)
                .ok_or(Error::Invalid)?;
            wr(rs2ts, rs, ts);
            wr(ts2rs, ts as usize, rs as u32);
        }
        Ok(())
    }
}
